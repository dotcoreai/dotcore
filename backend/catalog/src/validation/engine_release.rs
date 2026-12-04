//! Engine release and typed parameter schema validation.
//!
//! Each engine artifact is an OCI image or a Nix flake package, providing a native executable or a
//! Docker image, with selectors naming the targets it runs on. Each selector names one concrete
//! platform and the accelerator vendors the artifact uses there, for example linux/arm64 with nvidia
//! and a minimum driver major of 580, or darwin/arm64 with apple for a native Nix package.

use std::collections::BTreeSet;

use dotcore_domain::{Accelerator, valid_id};
use dotcore_proto::dotcore::catalog::v1::{
    EngineArtifact, EngineParameterSchema, EngineRelease, MemoryPool, ParameterDefinition,
    Selector, engine_artifact::Kind as EngineArtifactKind, parameter_definition::ParameterType,
};

use super::common::{valid_selector_memory_architecture, validate_oci_reference};
use super::nix::{AcceptedProvides, nix_systems, validate_nix_artifact};
use super::storage::{StorageOwner, validate_storage_bindings};
use crate::{
    OciArtifactPolicy,
    context_behavior::ContextBehavior,
    parameter_groups::validate_parameter_groups,
    selector::selector_relation,
    shared_parameters::{is_shared_parameter, validate_shared_parameters},
    typed_parameters::{
        is_memory_unit, validate_parameter_definition as validate_typed_definition,
    },
};

pub fn validate_engine_release_with_policy(
    engine: &EngineRelease,
    oci_artifact_policy: OciArtifactPolicy,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    if !valid_id(&engine.engine_release_id) {
        errors.push(anyhow::anyhow!(
            "engine release id {:?} must match [a-z][a-z0-9-]{{0,62}}",
            engine.engine_release_id
        ));
    }
    if engine.version.is_empty() {
        errors.push(anyhow::anyhow!("engine release version must not be empty"));
    }
    if !valid_release_date(&engine.released_on) {
        errors.push(anyhow::anyhow!(
            "engine release date {:?} must be a calendar date as YYYY-MM-DD",
            engine.released_on
        ));
    }
    if engine.artifacts.is_empty() {
        errors.push(anyhow::anyhow!(
            "engine release must contain at least one artifact"
        ));
    }
    let mut ids = BTreeSet::new();
    for artifact in &engine.artifacts {
        validate_engine_artifact(artifact, oci_artifact_policy, &mut ids, &mut errors);
    }
    if let Some((first, second)) = overlapping_artifacts(&engine.artifacts) {
        errors.push(anyhow::anyhow!(
            "engine release artifacts {first:?} and {second:?} have selectors that can match the same target"
        ));
    }
    validate_parameter_schema(engine.parameter_schema.as_ref(), &mut errors);
    validate_engine_storage(engine, &mut errors);
    errors
}

/// Whether a release date is a real calendar date written as YYYY-MM-DD, the one form clients
/// show and order by.
fn valid_release_date(value: &str) -> bool {
    let Ok(format) = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]") else {
        return false;
    };
    // Formatting the parsed date back refuses forms the parser also accepts, such as a signed year.
    time::Date::parse(value, &format)
        .ok()
        .and_then(|date| date.format(&format).ok())
        .is_some_and(|formatted| formatted == value)
}

/// Returns the first two artifacts whose selectors can match the same target. Artifact selection
/// requires exactly one match, so even nested selectors conflict.
fn overlapping_artifacts(artifacts: &[EngineArtifact]) -> Option<(&str, &str)> {
    artifacts.iter().enumerate().find_map(|(index, first)| {
        artifacts[index + 1..].iter().find_map(|second| {
            first
                .selectors
                .iter()
                .any(|left| {
                    second
                        .selectors
                        .iter()
                        .any(|right| selector_relation(left, right).can_match_same_target())
                })
                .then_some((first.artifact_id.as_str(), second.artifact_id.as_str()))
        })
    })
}

/// Validates an engine release's storage bindings. The runtime attaches storage only to container
/// workloads, so a release with bindings holds only OCI images or Docker-delivered Nix packages.
fn validate_engine_storage(engine: &EngineRelease, errors: &mut Vec<anyhow::Error>) {
    if engine.storage_bindings.is_empty() {
        return;
    }
    validate_storage_bindings(
        &engine.storage_bindings,
        StorageOwner::EngineRelease,
        &format!("engine release {:?}", engine.engine_release_id),
        &mut BTreeSet::new(),
        &mut BTreeSet::new(),
        errors,
    );
    for artifact in &engine.artifacts {
        let container = match artifact.kind.as_ref() {
            Some(EngineArtifactKind::Oci(_)) => true,
            Some(EngineArtifactKind::Nix(nix)) => dotcore_domain::nix::provides_docker_image(nix),
            None => true,
        };
        if !container {
            errors.push(anyhow::anyhow!(
                "engine release {:?} declares storage bindings, so engine artifact {:?} must be a container image",
                engine.engine_release_id,
                artifact.artifact_id
            ));
        }
    }
}

fn validate_engine_artifact(
    artifact: &EngineArtifact,
    policy: OciArtifactPolicy,
    ids: &mut BTreeSet<String>,
    errors: &mut Vec<anyhow::Error>,
) {
    if !ids.insert(artifact.artifact_id.clone()) || !valid_id(&artifact.artifact_id) {
        errors.push(anyhow::anyhow!(
            "engine artifact id {:?} must be unique and valid",
            artifact.artifact_id
        ));
    }
    let Some(kind) = artifact.kind.as_ref() else {
        errors.push(anyhow::anyhow!(
            "engine artifact {:?} requires an OCI or Nix artifact",
            artifact.artifact_id
        ));
        return;
    };
    if artifact.selectors.is_empty() {
        errors.push(anyhow::anyhow!(
            "engine artifact {:?} requires at least one selector",
            artifact.artifact_id
        ));
    }
    let mut platforms = BTreeSet::new();
    for selector in &artifact.selectors {
        if let Err(error) = validate_selector(selector, kind, &mut platforms) {
            errors.push(anyhow::anyhow!(
                "engine artifact {:?} has an invalid selector: {error}",
                artifact.artifact_id
            ));
        }
    }
    match kind {
        EngineArtifactKind::Oci(oci) => {
            if let Err(error) = validate_oci_reference(oci, policy) {
                errors.push(anyhow::anyhow!(
                    "engine artifact {:?} has an invalid OCI artifact: {error}",
                    artifact.artifact_id
                ));
            }
        }
        EngineArtifactKind::Nix(nix) => {
            let systems = nix_systems(nix, platforms.iter().copied());
            if let Err(error) = validate_nix_artifact(nix, &systems, AcceptedProvides::Any) {
                errors.push(anyhow::anyhow!(
                    "engine artifact {:?} has an invalid Nix artifact: {error}",
                    artifact.artifact_id
                ));
            }
        }
    }
}

/// Validates one engine artifact selector: a unique concrete platform the artifact kind can
/// target, known accelerator vendors that each run there, a driver minimum exactly when nvidia
/// is listed, and no device models, which only hardware classes match on. OCI images and Docker-delivered Nix packages target Linux only; native Nix packages
/// target Linux or darwin/arm64.
fn validate_selector<'a>(
    selector: &'a Selector,
    kind: &EngineArtifactKind,
    platforms: &mut BTreeSet<(&'a str, &'a str)>,
) -> Result<(), &'static str> {
    let platform = selector
        .platform
        .as_ref()
        .ok_or("selector requires a platform")?;
    let concrete = (
        platform.operating_system.as_str(),
        platform.architecture.as_str(),
    );
    let linux = matches!(concrete, ("linux", "amd64" | "arm64"));
    let darwin = concrete == ("darwin", "arm64");
    match kind {
        EngineArtifactKind::Oci(_) if !linux || platform.variant.is_some() => {
            return Err(
                "OCI artifacts support only linux/amd64 or linux/arm64 platforms without variants",
            );
        }
        EngineArtifactKind::Nix(nix)
            if dotcore_domain::nix::provides_docker_image(nix)
                && (!linux || platform.variant.is_some()) =>
        {
            return Err(
                "Docker-delivered Nix artifacts support only linux/amd64 or linux/arm64 platforms without variants",
            );
        }
        EngineArtifactKind::Nix(_) if !(linux || darwin) || platform.variant.is_some() => {
            return Err(
                "Nix artifacts support only linux/amd64, linux/arm64, or darwin/arm64 platforms without variants",
            );
        }
        EngineArtifactKind::Oci(_) | EngineArtifactKind::Nix(_) => {}
    }
    if !platforms.insert(concrete) {
        return Err("each platform may appear in only one selector");
    }
    if !selector.device_models.is_empty() {
        return Err("device models belong to hardware classes, not engine artifact selectors");
    }
    if selector.accelerators.is_empty() {
        return Err("selector requires at least one accelerator");
    }
    let mut names = BTreeSet::new();
    for name in &selector.accelerators {
        if !names.insert(name.as_str()) {
            return Err("each accelerator may appear only once in a selector");
        }
        match Accelerator::from_catalog_name(name) {
            Some(Accelerator::Nvidia) if !linux => return Err("nvidia requires a Linux platform"),
            Some(Accelerator::Apple) if !darwin => {
                return Err("apple requires the darwin/arm64 platform");
            }
            Some(_) => {}
            None => return Err("accelerators must be nvidia or apple"),
        }
    }
    if !valid_selector_memory_architecture(selector) {
        return Err("memory architecture must be unified, dedicated or unspecified");
    }
    let nvidia = names.contains(Accelerator::Nvidia.catalog_name());
    match (nvidia, selector.minimum_nvidia_driver_major_version) {
        (true, 0) => Err("nvidia requires a minimum NVIDIA driver major version"),
        (false, minimum) if minimum != 0 => {
            Err("selectors without nvidia take no minimum NVIDIA driver major version")
        }
        _ => Ok(()),
    }
}

fn validate_parameter_schema(
    schema: Option<&EngineParameterSchema>,
    errors: &mut Vec<anyhow::Error>,
) {
    let Some(schema) = schema else {
        errors.push(anyhow::anyhow!(
            "engine release requires a typed parameter schema"
        ));
        return;
    };
    if schema.parameters.is_empty() {
        errors.push(anyhow::anyhow!(
            "engine release requires a non-empty typed parameter schema"
        ));
    }
    let mut ids = BTreeSet::new();
    for definition in &schema.parameters {
        validate_parameter_definition(definition, &mut ids, errors);
    }
    errors.extend(validate_shared_parameters(schema));
    errors.extend(validate_parameter_groups(
        "engine",
        &schema.parameters,
        &schema.parameter_groups,
    ));
    validate_engine_parameter_groups(schema, errors);
    validate_context_behavior(schema, errors);
    validate_engine_sized_parameters(schema, errors);
}

/// Checks that the schema declares a complete context behavior whose host cache, when it names
/// one, is one of the schema's host-memory integer parameters.
fn validate_context_behavior(schema: &EngineParameterSchema, errors: &mut Vec<anyhow::Error>) {
    let behavior = match ContextBehavior::from_schema(schema) {
        Ok(behavior) => behavior,
        Err(error) => {
            errors.push(
                anyhow::Error::new(error)
                    .context("engine parameter schema has an invalid context behavior"),
            );
            return;
        }
    };
    let Some(parameter_id) = behavior.host_cache_parameter_id() else {
        return;
    };
    let host_memory_integer = schema
        .parameters
        .iter()
        .find(|definition| definition.parameter_id == parameter_id)
        .and_then(|definition| match definition.parameter_type.as_ref() {
            Some(ParameterType::UnsignedInteger(range)) => range.memory_pool,
            _ => None,
        })
        == Some(MemoryPool::Host as i32);
    if !host_memory_integer {
        errors.push(anyhow::anyhow!(
            "context behavior of the engine parameter schema names host cache {parameter_id:?}, which must be one of its host-memory integer parameters"
        ));
    }
}

/// Checks that every parameter the schema lists as sized by the engine is one of its integer
/// parameters in a memory unit without a default, listed once, so launches where the engine sizes
/// itself can leave it unset.
fn validate_engine_sized_parameters(
    schema: &EngineParameterSchema,
    errors: &mut Vec<anyhow::Error>,
) {
    let mut listed = BTreeSet::new();
    for parameter_id in &schema.engine_sized_parameter_ids {
        if !listed.insert(parameter_id) {
            errors.push(anyhow::anyhow!(
                "engine parameter schema lists engine-sized parameter {parameter_id:?} more than once"
            ));
            continue;
        }
        let range = schema
            .parameters
            .iter()
            .find(|definition| &definition.parameter_id == parameter_id)
            .and_then(|definition| match definition.parameter_type.as_ref() {
                Some(ParameterType::UnsignedInteger(range)) => Some(range),
                _ => None,
            });
        match range.filter(|range| is_memory_unit(&range.unit)) {
            None => errors.push(anyhow::anyhow!(
                "engine parameter schema lists engine-sized parameter {parameter_id:?}, which must be one of its integer parameters in bytes, MiB or GiB"
            )),
            Some(range) if range.default_value.is_some() => errors.push(anyhow::anyhow!(
                "engine parameter schema lists engine-sized parameter {parameter_id:?}, which must have no default"
            )),
            Some(_) => {}
        }
    }
}

/// Validates the engine owner rules on groups and conditions: plain groups only, no enabling
/// parameters, and no group for a shared parameter, which the console places itself.
fn validate_engine_parameter_groups(
    schema: &EngineParameterSchema,
    errors: &mut Vec<anyhow::Error>,
) {
    for group in &schema.parameter_groups {
        if group.switch_parameter_id.is_some() {
            errors.push(anyhow::anyhow!(
                "engine parameter group {:?} must not have a switch",
                group.group_id
            ));
        }
    }
    for definition in &schema.parameters {
        let id = &definition.parameter_id;
        if definition.enabled_by_parameter_id.is_some() {
            errors.push(anyhow::anyhow!(
                "engine parameter {id:?} must not be enabled by another parameter"
            ));
        }
        if definition.group_id.is_some() && is_shared_parameter(id) {
            errors.push(anyhow::anyhow!(
                "engine parameter {id:?} is shared by every engine release, so it takes no group"
            ));
        }
    }
}

/// Validates one engine parameter definition: the shared definition rules, a unique id, and the
/// engine owner rule that parameters are booleans, unsigned integers with a unit, or secrets.
fn validate_parameter_definition(
    definition: &ParameterDefinition,
    ids: &mut BTreeSet<String>,
    errors: &mut Vec<anyhow::Error>,
) {
    let id = &definition.parameter_id;
    if !ids.insert(id.clone()) {
        errors.push(anyhow::anyhow!("duplicate engine parameter {id:?}"));
    }
    errors.extend(validate_typed_definition(definition));
    match definition.parameter_type.as_ref() {
        Some(ParameterType::UnsignedInteger(schema)) if schema.unit.trim().is_empty() => {
            errors.push(anyhow::anyhow!("engine parameter {id:?} requires a unit"));
        }
        Some(ParameterType::UnsignedInteger(schema))
            if schema.memory_pool.is_some_and(|pool| {
                !matches!(
                    MemoryPool::try_from(pool),
                    Ok(MemoryPool::Accelerator | MemoryPool::Host)
                )
            }) =>
        {
            errors.push(anyhow::anyhow!(
                "engine parameter {id:?} memory pool must be accelerator or host"
            ));
        }
        Some(ParameterType::UnsignedInteger(schema))
            if schema.memory_pool.is_some() && !is_memory_unit(&schema.unit) =>
        {
            errors.push(anyhow::anyhow!(
                "engine parameter {id:?} declares a memory pool, so its unit must be bytes, MiB or GiB"
            ));
        }
        Some(ParameterType::StringEnum(_) | ParameterType::Text(_)) => {
            errors.push(anyhow::anyhow!(
                "engine parameter {id:?} must be a boolean, an unsigned integer or a secret"
            ))
        }
        Some(
            ParameterType::Boolean(_)
            | ParameterType::UnsignedInteger(_)
            | ParameterType::Secret(_),
        )
        | None => {}
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{
        catalog::v1::{
            NixArtifact, NixDockerImage, ParameterGroup, ParameterVisibility, StorageBinding,
            StorageKind, StoragePlacement, nix_artifact::Provides,
        },
        observation::v1::AcceleratorMemoryArchitecture,
    };

    use super::*;

    #[test]
    fn a_release_requires_its_date_as_a_calendar_date() {
        let errors = |released_on: &str| {
            let engine = EngineRelease {
                engine_release_id: "fixture".to_owned(),
                released_on: released_on.to_owned(),
                ..Default::default()
            };
            validate_engine_release_with_policy(&engine, OciArtifactPolicy::default())
                .iter()
                .map(|error| format!("{error:#}"))
                .filter(|error| error.starts_with("engine release date"))
                .collect::<Vec<_>>()
        };

        assert_eq!(errors("2026-11-26"), Vec::<String>::new());
        for invalid in [
            "",
            "2026-02-30",
            "2026-1-5",
            "+2026-11-26",
            "2026-11-26T00:00:00Z",
        ] {
            assert_eq!(
                errors(invalid),
                [format!(
                    "engine release date {invalid:?} must be a calendar date as YYYY-MM-DD"
                )]
            );
        }
    }

    #[test]
    fn release_artifacts_overlap_when_any_selectors_can_match_one_target() {
        let linux = |architecture: &str, accelerators: &[&str]| Selector {
            platform: Some(dotcore_proto::dotcore::catalog::v1::OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: architecture.to_owned(),
                variant: None,
            }),
            accelerators: accelerators
                .iter()
                .map(|&vendor| vendor.to_owned())
                .collect(),
            minimum_nvidia_driver_major_version: 580,
            ..Default::default()
        };
        let artifact = |artifact_id: &str, selectors: Vec<Selector>| EngineArtifact {
            artifact_id: artifact_id.to_owned(),
            selectors,
            ..Default::default()
        };
        let amd64 = artifact("amd64", vec![linux("amd64", &["nvidia"])]);
        let arm64 = artifact("arm64", vec![linux("arm64", &["nvidia"])]);
        let equal = artifact("equal", vec![linux("amd64", &["nvidia"])]);
        let nested = artifact("nested", vec![linux("arm64", &["nvidia", "apple"])]);
        let any_platform = artifact(
            "any-platform",
            vec![Selector {
                platform: None,
                ..linux("amd64", &["apple"])
            }],
        );

        assert_eq!(overlapping_artifacts(&[amd64.clone(), arm64.clone()]), None);
        assert_eq!(
            overlapping_artifacts(&[amd64.clone(), arm64.clone(), equal]),
            Some(("amd64", "equal"))
        );
        assert_eq!(
            overlapping_artifacts(&[amd64.clone(), arm64, nested.clone()]),
            Some(("arm64", "nested"))
        );
        assert_eq!(overlapping_artifacts(&[amd64, any_platform.clone()]), None);
        assert_eq!(
            overlapping_artifacts(&[nested, any_platform]),
            Some(("nested", "any-platform"))
        );
    }

    #[test]
    fn selectors_reject_declared_variants_for_oci_and_nix_artifacts() {
        let selector = |variant: Option<&str>| Selector {
            platform: Some(dotcore_proto::dotcore::catalog::v1::OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "arm64".to_owned(),
                variant: variant.map(str::to_owned),
            }),
            accelerators: vec!["nvidia".to_owned()],
            minimum_nvidia_driver_major_version: 580,
            ..Default::default()
        };
        let oci = EngineArtifactKind::Oci(Default::default());
        let nix = EngineArtifactKind::Nix(nix("self"));

        for kind in [&oci, &nix] {
            assert_eq!(
                validate_selector(&selector(None), kind, &mut BTreeSet::new()),
                Ok(())
            );
        }
        assert_eq!(
            validate_selector(&selector(Some("v8")), &oci, &mut BTreeSet::new()),
            Err("OCI artifacts support only linux/amd64 or linux/arm64 platforms without variants")
        );
        assert_eq!(
            validate_selector(&selector(Some("v8")), &nix, &mut BTreeSet::new()),
            Err(
                "Nix artifacts support only linux/amd64, linux/arm64, or darwin/arm64 platforms without variants"
            )
        );
    }

    #[test]
    fn docker_image_selectors_support_only_linux_platforms() {
        let selector = |operating_system: &str, accelerator: &str| Selector {
            platform: Some(dotcore_proto::dotcore::catalog::v1::OciPlatform {
                operating_system: operating_system.to_owned(),
                architecture: "arm64".to_owned(),
                variant: None,
            }),
            accelerators: vec![accelerator.to_owned()],
            minimum_nvidia_driver_major_version: if accelerator == "nvidia" { 580 } else { 0 },
            ..Default::default()
        };
        let mut image = nix("self");
        image.provides = Some(Provides::DockerImage(NixDockerImage {}));
        let image = EngineArtifactKind::Nix(image);

        assert_eq!(
            validate_selector(&selector("linux", "nvidia"), &image, &mut BTreeSet::new()),
            Ok(())
        );
        assert_eq!(
            validate_selector(&selector("darwin", "apple"), &image, &mut BTreeSet::new()),
            Err(
                "Docker-delivered Nix artifacts support only linux/amd64 or linux/arm64 platforms without variants"
            )
        );
        assert_eq!(
            validate_selector(
                &selector("darwin", "apple"),
                &EngineArtifactKind::Nix(nix("self")),
                &mut BTreeSet::new()
            ),
            Ok(())
        );
    }

    #[test]
    fn selectors_reject_an_unknown_memory_architecture() {
        let selector = |memory_architecture: i32| Selector {
            platform: Some(dotcore_proto::dotcore::catalog::v1::OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "arm64".to_owned(),
                variant: None,
            }),
            accelerators: vec!["nvidia".to_owned()],
            minimum_nvidia_driver_major_version: 580,
            memory_architecture,
            device_models: Vec::new(),
        };
        let oci = EngineArtifactKind::Oci(Default::default());

        for known in [
            AcceleratorMemoryArchitecture::Unspecified,
            AcceleratorMemoryArchitecture::Unified,
            AcceleratorMemoryArchitecture::Dedicated,
        ] {
            assert_eq!(
                validate_selector(&selector(known as i32), &oci, &mut BTreeSet::new()),
                Ok(()),
                "{known:?}"
            );
        }
        assert_eq!(
            validate_selector(&selector(99), &oci, &mut BTreeSet::new()),
            Err("memory architecture must be unified, dedicated or unspecified")
        );
    }

    #[test]
    fn selectors_reject_device_models() {
        let selector = Selector {
            platform: Some(dotcore_proto::dotcore::catalog::v1::OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "amd64".to_owned(),
                variant: None,
            }),
            accelerators: vec!["nvidia".to_owned()],
            minimum_nvidia_driver_major_version: 580,
            device_models: vec!["GPU A".to_owned()],
            ..Default::default()
        };

        assert_eq!(
            validate_selector(
                &selector,
                &EngineArtifactKind::Oci(Default::default()),
                &mut BTreeSet::new()
            ),
            Err("device models belong to hardware classes, not engine artifact selectors")
        );
    }

    #[test]
    fn parameter_schemas_reject_an_out_of_range_default_and_a_missing_shared_parameter() {
        let unsigned = |parameter_id: &str, display_name: &str, unit: &str, default_value| {
            ParameterDefinition {
                summary: "Summary.".into(),
                parameter_id: parameter_id.to_owned(),
                display_name: display_name.to_owned(),
                parameter_type: Some(ParameterType::UnsignedInteger(
                    dotcore_proto::dotcore::catalog::v1::UnsignedIntegerParameterSchema {
                        minimum: 1024,
                        maximum: Some(65_536),
                        unit: unit.to_owned(),
                        default_value,
                        memory_pool: None,
                    },
                )),
                visibility: ParameterVisibility::Basic as i32,
                description: String::new(),
                enabled_by_parameter_id: None,
                group_id: None,
            }
        };
        let schema = EngineParameterSchema {
            parameters: vec![
                unsigned("total-context", "Total context", "tokens", None),
                unsigned(
                    "context-per-request",
                    "Context per request",
                    "tokens",
                    Some(131_072),
                ),
            ],
            parameter_groups: Vec::new(),
            context_behavior: Some(dotcore_domain::test_support::model::shared_context_behavior()),
            engine_sized_parameter_ids: Vec::new(),
        };
        let mut errors = Vec::new();

        validate_parameter_schema(Some(&schema), &mut errors);

        assert_eq!(
            errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "parameter \"context-per-request\" default is invalid: 131072 is outside 1024..=65536",
                "engine parameter schema must declare the shared parameter \"parallel-requests\"",
            ]
        );
    }

    #[test]
    fn engine_parameters_are_booleans_unsigned_integers_with_a_unit_or_secrets() {
        let definition = |parameter_type| ParameterDefinition {
            summary: "Summary.".into(),
            parameter_id: "feature".to_owned(),
            display_name: "Feature".to_owned(),
            description: String::new(),
            visibility: ParameterVisibility::Advanced as i32,
            parameter_type: Some(parameter_type),
            enabled_by_parameter_id: None,
            group_id: None,
        };
        let errors = |definition: &ParameterDefinition| {
            let mut errors = Vec::new();
            validate_parameter_definition(definition, &mut BTreeSet::new(), &mut errors);
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        let unsigned = |unit: &str| {
            ParameterType::UnsignedInteger(
                dotcore_proto::dotcore::catalog::v1::UnsignedIntegerParameterSchema {
                    minimum: 0,
                    maximum: Some(8),
                    unit: unit.to_owned(),
                    default_value: Some(4),
                    memory_pool: None,
                },
            )
        };
        let boolean = ParameterType::Boolean(
            dotcore_proto::dotcore::catalog::v1::BooleanParameterSchema {
                default_value: Some(true),
            },
        );

        assert_eq!(errors(&definition(boolean.clone())), Vec::<String>::new());
        assert_eq!(errors(&definition(unsigned("MiB"))), Vec::<String>::new());
        assert_eq!(
            errors(&definition(unsigned(" "))),
            ["engine parameter \"feature\" requires a unit"]
        );
        let pooled = |unit: &str| {
            ParameterType::UnsignedInteger(
                dotcore_proto::dotcore::catalog::v1::UnsignedIntegerParameterSchema {
                    minimum: 0,
                    maximum: Some(8),
                    unit: unit.to_owned(),
                    default_value: Some(4),
                    memory_pool: Some(dotcore_proto::dotcore::catalog::v1::MemoryPool::Host as i32),
                },
            )
        };
        assert_eq!(errors(&definition(pooled("MiB"))), Vec::<String>::new());
        assert_eq!(
            errors(&definition(pooled("tokens"))),
            [
                "engine parameter \"feature\" declares a memory pool, so its unit must be bytes, MiB or GiB"
            ]
        );
        assert_eq!(
            errors(&definition(ParameterType::StringEnum(
                dotcore_proto::dotcore::catalog::v1::StringEnumParameterSchema {
                    values: vec!["on".to_owned()],
                    default_value: Some("on".to_owned()),
                },
            ))),
            ["engine parameter \"feature\" must be a boolean, an unsigned integer or a secret"]
        );
        assert_eq!(
            errors(&definition(ParameterType::Text(
                dotcore_proto::dotcore::catalog::v1::TextParameterSchema {
                    minimum_length: 0,
                    maximum_length: Some(8),
                    default_value: Some("on".to_owned()),
                    format: None,
                },
            ))),
            ["engine parameter \"feature\" must be a boolean, an unsigned integer or a secret"]
        );
        assert_eq!(
            errors(&definition(ParameterType::Secret(
                dotcore_proto::dotcore::catalog::v1::SecretParameterSchema {
                    generated_length: 32,
                    minimum_length: 12,
                    maximum_length: None,
                },
            ))),
            Vec::<String>::new()
        );
        let mut basic = definition(boolean.clone());
        basic.visibility = ParameterVisibility::Basic as i32;
        assert_eq!(errors(&basic), Vec::<String>::new());
        let mut unplaced = definition(boolean);
        unplaced.visibility = ParameterVisibility::Unspecified as i32;
        assert_eq!(
            errors(&unplaced),
            ["parameter \"feature\" requires a basic, advanced or hidden visibility"]
        );
    }

    #[test]
    fn engine_schemas_take_plain_groups_only_and_no_group_for_shared_parameters() {
        let unsigned =
            |parameter_id: &str, unit: &str, default_value: Option<u64>| ParameterDefinition {
                summary: "Summary.".into(),
                parameter_id: parameter_id.to_owned(),
                display_name: parameter_id.to_owned(),
                description: String::new(),
                visibility: ParameterVisibility::Advanced as i32,
                group_id: None,
                enabled_by_parameter_id: None,
                parameter_type: Some(ParameterType::UnsignedInteger(
                    dotcore_proto::dotcore::catalog::v1::UnsignedIntegerParameterSchema {
                        minimum: 512,
                        maximum: Some(65_536),
                        unit: unit.to_owned(),
                        default_value,
                        memory_pool: None,
                    },
                )),
            };
        let shared = |parameter_id: &str,
                      display_name: &str,
                      visibility: ParameterVisibility,
                      unit: &str,
                      default_value: Option<u64>| ParameterDefinition {
            display_name: display_name.to_owned(),
            visibility: visibility as i32,
            ..unsigned(parameter_id, unit, default_value)
        };
        let offload = ParameterDefinition {
            group_id: Some("host-memory".to_owned()),
            ..unsigned("offload-mib", "MiB", Some(1024))
        };
        let schema =
            |parameters: Vec<ParameterDefinition>, group: ParameterGroup| EngineParameterSchema {
                parameters: [
                    vec![
                        shared(
                            "total-context",
                            "Total context",
                            ParameterVisibility::Basic,
                            "tokens",
                            None,
                        ),
                        shared(
                            "context-per-request",
                            "Context per request",
                            ParameterVisibility::Basic,
                            "tokens",
                            Some(4096),
                        ),
                        shared(
                            "parallel-requests",
                            "Parallel requests",
                            ParameterVisibility::Basic,
                            "requests",
                            Some(512),
                        ),
                    ],
                    parameters,
                ]
                .concat(),
                parameter_groups: vec![group],
                context_behavior: Some(
                    dotcore_domain::test_support::model::shared_context_behavior(),
                ),
                engine_sized_parameter_ids: Vec::new(),
            };
        let plain = ParameterGroup {
            summary: "Summary.".into(),
            group_id: "host-memory".to_owned(),
            display_name: "Host memory".to_owned(),
            description: "Memory the engine takes from the host.".to_owned(),
            switch_parameter_id: None,
        };
        let errors = |schema: &EngineParameterSchema| {
            let mut errors = Vec::new();
            validate_parameter_schema(Some(schema), &mut errors);
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        };

        assert_eq!(
            errors(&schema(vec![offload.clone()], plain.clone())),
            Vec::<String>::new()
        );

        let mut grouped_shared = schema(vec![offload.clone()], plain.clone());
        grouped_shared.parameters[2].group_id = Some("host-memory".to_owned());
        grouped_shared.parameters.swap(2, 3);
        assert_eq!(
            errors(&grouped_shared),
            [
                "engine parameter \"parallel-requests\" is shared by every engine release, so it takes no group"
            ]
        );

        let switch = ParameterDefinition {
            group_id: Some("host-memory".to_owned()),
            parameter_type: Some(ParameterType::Boolean(
                dotcore_proto::dotcore::catalog::v1::BooleanParameterSchema {
                    default_value: Some(false),
                },
            )),
            ..unsigned("offload", "MiB", None)
        };
        let switched = ParameterGroup {
            summary: String::new(),
            display_name: String::new(),
            description: String::new(),
            switch_parameter_id: Some("offload".to_owned()),
            ..plain.clone()
        };
        assert_eq!(
            errors(&schema(vec![switch.clone(), offload.clone()], switched)),
            ["engine parameter group \"host-memory\" must not have a switch"]
        );

        let condition = ParameterDefinition {
            enabled_by_parameter_id: Some("offload".to_owned()),
            ..offload
        };
        assert_eq!(
            errors(&schema(vec![switch, condition], plain)),
            ["engine parameter \"offload-mib\" must not be enabled by another parameter"]
        );
    }

    #[test]
    fn engine_storage_requires_engine_placements_cache_kind_and_container_artifacts() {
        let mut image = nix("self");
        image.provides = Some(Provides::DockerImage(NixDockerImage {}));
        let artifact = |artifact_id: &str, kind| EngineArtifact {
            artifact_id: artifact_id.to_owned(),
            kind: Some(kind),
            ..Default::default()
        };
        let binding =
            |binding_name: &str, kind: StorageKind, placement: StoragePlacement| StorageBinding {
                binding_name: binding_name.to_owned(),
                display_name: String::new(),
                description: String::new(),
                mount_path: format!("/cache/{binding_name}"),
                kind: kind as i32,
                placements: vec![placement as i32],
                environment: Vec::new(),
            };
        let mut engine = EngineRelease {
            engine_release_id: "fixture".to_owned(),
            artifacts: vec![
                artifact("oci", EngineArtifactKind::Oci(Default::default())),
                artifact("image", EngineArtifactKind::Nix(image)),
            ],
            storage_bindings: vec![
                binding(
                    "compile",
                    StorageKind::Cache,
                    StoragePlacement::EngineArtifact,
                ),
                binding("scratch", StorageKind::Cache, StoragePlacement::Deployment),
            ],
            ..Default::default()
        };
        let errors = |engine: &EngineRelease| {
            let mut errors = Vec::new();
            validate_engine_storage(engine, &mut errors);
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        };

        assert_eq!(errors(&engine), Vec::<String>::new());

        engine
            .artifacts
            .push(artifact("native", EngineArtifactKind::Nix(nix("self"))));
        engine.storage_bindings.extend([
            binding("data", StorageKind::Data, StoragePlacement::Deployment),
            binding("shared", StorageKind::Cache, StoragePlacement::Application),
        ]);

        assert_eq!(
            errors(&engine),
            [
                "engine release \"fixture\" storage binding \"data\" cannot use kind STORAGE_KIND_DATA",
                "engine release \"fixture\" storage binding \"shared\" cannot use placement STORAGE_PLACEMENT_APPLICATION",
                "engine release \"fixture\" declares storage bindings, so engine artifact \"native\" must be a container image",
            ]
        );
    }

    fn nix(flake: &str) -> NixArtifact {
        NixArtifact {
            flake: flake.to_owned(),
            package: Some("engines.llama-cpp.native".to_owned()),
            provides: Some(Provides::Executable("llama-server".to_owned())),
            ..Default::default()
        }
    }

    #[test]
    fn a_schema_requires_a_complete_context_behavior_with_a_host_memory_cache() {
        use dotcore_proto::dotcore::catalog::v1::{
            ContextAboveDerivedTotal, ContextBehavior as ContextBehaviorDeclaration,
            ContextHostCache, ContextPoolFull, SharedContextPool, UnsignedIntegerParameterSchema,
            context_behavior::Pool,
        };

        let cache = |memory_pool: Option<MemoryPool>| ParameterDefinition {
            parameter_id: "cache-mib".to_owned(),
            parameter_type: Some(ParameterType::UnsignedInteger(
                UnsignedIntegerParameterSchema {
                    unit: "MiB".to_owned(),
                    memory_pool: memory_pool.map(|pool| pool as i32),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let schema = |behavior: Option<ContextBehaviorDeclaration>,
                      parameters: Vec<ParameterDefinition>| {
            EngineParameterSchema {
                parameters,
                parameter_groups: Vec::new(),
                context_behavior: behavior,
                engine_sized_parameter_ids: Vec::new(),
            }
        };
        let shared = |above: ContextAboveDerivedTotal, host_cache: Option<&str>| {
            Some(ContextBehaviorDeclaration {
                pool: Some(Pool::Shared(SharedContextPool {
                    above_derived_total: above as i32,
                    when_full: ContextPoolFull::ActiveRequestsFail as i32,
                    host_cache: host_cache.map(|parameter_id| ContextHostCache {
                        parameter_id: parameter_id.to_owned(),
                        when_full: None,
                    }),
                })),
            })
        };
        let errors = |schema: &EngineParameterSchema| {
            let mut errors = Vec::new();
            validate_context_behavior(schema, &mut errors);
            errors
                .iter()
                .map(|error| format!("{error:#}"))
                .collect::<Vec<_>>()
        };
        let host_cache = |memory_pool| {
            schema(
                shared(ContextAboveDerivedTotal::Unused, Some("cache-mib")),
                vec![cache(memory_pool)],
            )
        };

        assert_eq!(
            errors(&host_cache(Some(MemoryPool::Host))),
            Vec::<String>::new()
        );
        assert_eq!(
            errors(&schema(None, Vec::new())),
            [
                "engine parameter schema has an invalid context behavior: the parameter schema declares no context behavior"
            ]
        );
        assert_eq!(
            errors(&schema(
                shared(ContextAboveDerivedTotal::Unspecified, None),
                Vec::new()
            )),
            [
                "engine parameter schema has an invalid context behavior: the context behavior leaves aboveDerivedTotal unanswered"
            ]
        );
        let not_host_memory = "context behavior of the engine parameter schema names host cache \"cache-mib\", which must be one of its host-memory integer parameters";
        assert_eq!(
            errors(&host_cache(Some(MemoryPool::Accelerator))),
            [not_host_memory]
        );
        assert_eq!(errors(&host_cache(None)), [not_host_memory]);
        assert_eq!(
            errors(&schema(
                shared(ContextAboveDerivedTotal::Unused, Some("cache-mib")),
                Vec::new()
            )),
            [not_host_memory]
        );
    }

    #[test]
    fn engine_sized_parameters_are_memory_sizes_without_a_default_listed_once() {
        let unsigned =
            |parameter_id: &str, unit: &str, memory_pool: Option<MemoryPool>, default_value| {
                ParameterDefinition {
                    parameter_id: parameter_id.to_owned(),
                    parameter_type: Some(ParameterType::UnsignedInteger(
                        dotcore_proto::dotcore::catalog::v1::UnsignedIntegerParameterSchema {
                            unit: unit.to_owned(),
                            memory_pool: memory_pool.map(|pool| pool as i32),
                            default_value,
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }
            };
        let errors = |listed: &[&str]| {
            let schema = EngineParameterSchema {
                parameters: vec![
                    unsigned("cache-bytes", "bytes", None, None),
                    unsigned("host-mib", "MiB", Some(MemoryPool::Host), None),
                    unsigned(
                        "defaulted-bytes",
                        "bytes",
                        Some(MemoryPool::Accelerator),
                        Some(1),
                    ),
                    unsigned("slots", "slots", None, None),
                ],
                engine_sized_parameter_ids: listed.iter().map(|id| (*id).to_owned()).collect(),
                ..Default::default()
            };
            let mut errors = Vec::new();
            validate_engine_sized_parameters(&schema, &mut errors);
            errors
                .iter()
                .map(|error| format!("{error:#}"))
                .collect::<Vec<_>>()
        };

        assert_eq!(errors(&["cache-bytes", "host-mib"]), Vec::<String>::new());
        assert_eq!(
            errors(&["cache-bytes", "cache-bytes"]),
            ["engine parameter schema lists engine-sized parameter \"cache-bytes\" more than once"]
        );
        assert_eq!(
            errors(&["slots", "undeclared-bytes"]),
            [
                "engine parameter schema lists engine-sized parameter \"slots\", which must be one of its integer parameters in bytes, MiB or GiB",
                "engine parameter schema lists engine-sized parameter \"undeclared-bytes\", which must be one of its integer parameters in bytes, MiB or GiB",
            ]
        );
        assert_eq!(
            errors(&["defaulted-bytes"]),
            [
                "engine parameter schema lists engine-sized parameter \"defaulted-bytes\", which must have no default"
            ]
        );
    }
}
