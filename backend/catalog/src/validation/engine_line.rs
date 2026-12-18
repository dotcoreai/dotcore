//! Engine lines: which release each model configuration runs, and the rules that keep a line's
//! releases interchangeable for the configurations that name it.
//!
//! A configuration names a line and runs the line's default, or the pinned release it names. It is
//! validated against every release it can resolve to without an override: the default, the
//! candidate and its own pin; the line's other pins are checked before an operator may pick them.
//! A deprecated model's pinned configuration is held on its pin: it is validated and runs there
//! alone, so engine bumps leave it on the release it last ran.
//! The releases of a line may differ in bounds, defaults and new
//! parameters, but share their engine kind and each shared parameter's type, unit and memory pool.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_domain::valid_id;
use dotcore_proto::dotcore::catalog::v1::{
    EngineLine, EngineRelease, Model, ModelEngineConfiguration, ParameterDefinition,
    ParameterValues, parameter_definition::ParameterType,
};

use super::{CatalogDiagnostic, common::is_calendar_date};

/// The catalog's engine releases and the lines that give each its role, for resolving the releases
/// a configuration runs.
#[derive(Clone, Copy)]
pub(crate) struct EngineCatalog<'a> {
    pub(crate) releases: &'a BTreeMap<String, EngineRelease>,
    pub(crate) lines: &'a BTreeMap<String, EngineLine>,
}

impl<'a> EngineCatalog<'a> {
    /// The line a configuration names, when the catalog holds it.
    pub(crate) fn line(&self, configuration: &ModelEngineConfiguration) -> Option<&'a EngineLine> {
        self.lines.get(&configuration.engine_line_id)
    }

    /// The release a configuration runs without an override: its pin, else its line's default.
    pub(crate) fn resolved_release(
        &self,
        configuration: &ModelEngineConfiguration,
    ) -> Option<&'a EngineRelease> {
        let line = self.line(configuration)?;
        let release_id = configuration
            .pinned_engine_release_id
            .as_ref()
            .unwrap_or(&line.default);
        self.releases.get(release_id)
    }

    /// Every release a configuration of `model` can resolve to without an override, the resolved
    /// one first: its pin or the line's default, then the default when it pins another, then the
    /// candidate. A configuration held on its pin resolves to the pin alone. Empty when its line or
    /// its resolved release is unknown.
    pub(crate) fn resolvable_releases(
        &self,
        model: &Model,
        configuration: &ModelEngineConfiguration,
    ) -> Vec<&'a EngineRelease> {
        let (Some(line), Some(resolved)) = (
            self.line(configuration),
            self.resolved_release(configuration),
        ) else {
            return Vec::new();
        };
        let mut releases = vec![resolved];
        if held_release(model, configuration).is_some() {
            return releases;
        }
        for release_id in std::iter::once(&line.default).chain(&line.candidate) {
            if let Some(release) = self.releases.get(release_id)
                && !releases
                    .iter()
                    .any(|known| known.engine_release_id == release.engine_release_id)
            {
                releases.push(release);
            }
        }
        releases
    }

    /// Whether a configuration of `model` can run `release_id` in place of the release it resolves
    /// to: its line holds the release, and a held configuration takes its own pin alone.
    pub(crate) fn runs_in_place(
        &self,
        model: &Model,
        configuration: &ModelEngineConfiguration,
        release_id: &str,
    ) -> bool {
        self.line(configuration)
            .is_some_and(|line| holds_release(line, release_id))
            && held_release(model, configuration).is_none_or(|held| held == release_id)
    }
}

/// The release a configuration of `model` is held on: its pin, when the model is deprecated. A held
/// configuration is validated on that release alone and runs nothing else, neither the line's
/// default, its candidate, another pin nor a development override naming another release.
pub(crate) fn held_release<'c>(
    model: &Model,
    configuration: &'c ModelEngineConfiguration,
) -> Option<&'c str> {
    configuration
        .pinned_engine_release_id
        .as_deref()
        .filter(|_| model.deprecated)
}

/// Validates one line on its own: its identity, that its default, candidate and pinned releases
/// are catalog releases of one engine kind whose shared parameters agree, that its names are
/// distinct, that retired names have no release, and that each same-sizing pair names the line.
pub(super) fn validate_engine_line(
    line: &EngineLine,
    releases: &BTreeMap<String, EngineRelease>,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    if !valid_id(&line.engine_line_id) {
        errors.push(anyhow::anyhow!("engine line requires a valid identifier"));
    }
    if line.default.is_empty() {
        errors.push(anyhow::anyhow!("engine line requires a default release"));
    }

    let mut names = BTreeSet::new();
    for name in line_names(line) {
        if !names.insert(name) {
            errors.push(anyhow::anyhow!(
                "engine line names release {name:?} more than once"
            ));
        }
    }

    let mut members = Vec::new();
    for release_id in member_names(line) {
        match releases.get(release_id) {
            Some(release) => members.push(release),
            None => errors.push(anyhow::anyhow!(
                "engine line names release {release_id:?}, which the catalog doesn't hold; a past release goes under retired"
            )),
        }
    }
    for release_id in &line.retired {
        if !valid_id(release_id) {
            errors.push(anyhow::anyhow!(
                "engine line retires an invalid release name {release_id:?}"
            ));
        } else if releases.contains_key(release_id) {
            errors.push(anyhow::anyhow!(
                "engine line retires release {release_id:?}, which the catalog still holds; retire it once its declaration is deleted"
            ));
        }
    }

    if let Some(first) = members.first() {
        for release in &members[1..] {
            if release.engine_kind != first.engine_kind {
                errors.push(anyhow::anyhow!(
                    "engine line releases {:?} and {:?} are releases of different engines",
                    first.engine_release_id,
                    release.engine_release_id
                ));
            }
        }
    }
    for (index, left) in members.iter().enumerate() {
        for right in &members[index + 1..] {
            for parameter_id in disagreeing_parameters(left, right) {
                errors.push(anyhow::anyhow!(
                    "engine line releases {:?} and {:?} declare parameter {parameter_id:?} with a different type, unit or memory pool; a release that changes them starts a new line",
                    left.engine_release_id,
                    right.engine_release_id
                ));
            }
        }
    }

    for same in &line.same_sizing {
        for name in [&same.release, &same.r#as] {
            if !names.contains(name.as_str()) {
                errors.push(anyhow::anyhow!(
                    "engine line same-sizing entry names release {name:?}, which is not a name of the line"
                ));
            }
        }
        if same.release == same.r#as {
            errors.push(anyhow::anyhow!(
                "engine line same-sizing entry pairs release {:?} with itself",
                same.release
            ));
        }
        if !is_calendar_date(&same.date) {
            errors.push(anyhow::anyhow!(
                "engine line same-sizing entry for release {:?} has date {:?}, which must be a calendar date as YYYY-MM-DD",
                same.release,
                same.date
            ));
        }
    }
    errors
}

/// Reports each catalog release that no line, or more than one, names as its default, candidate
/// or a pinned release: every release has exactly one role.
pub(super) fn report_release_membership(
    releases: &BTreeMap<String, EngineRelease>,
    lines: &[(String, EngineLine)],
    diagnostics: &mut Vec<CatalogDiagnostic>,
) {
    for release_id in releases.keys() {
        let owners = lines
            .iter()
            .filter(|(_, line)| member_names(line).any(|name| name == release_id))
            .map(|(_, line)| line.engine_line_id.as_str())
            .collect::<Vec<_>>();
        let problem = match owners.as_slice() {
            [_] => continue,
            [] => "belongs to no engine line; name it as a line's default, candidate or pinned release"
                .to_owned(),
            owners => format!("belongs to more than one engine line: {owners:?}"),
        };
        diagnostics.push(CatalogDiagnostic::new(
            format!("engine release {release_id:?}"),
            anyhow::anyhow!("engine release {release_id:?} {problem}"),
        ));
    }
}

/// Checks the rules joining lines to the configurations that name them: each pinned release is
/// pinned by a configuration, each same-sizing exception names a configuration of the line, and a
/// configuration pinned to the release an entry shares sizing with is among its exceptions.
pub(super) fn validate_line_configurations<'a>(
    lines: &BTreeMap<String, EngineLine>,
    models: impl Iterator<Item = &'a Model> + Clone,
    diagnostics: &mut Vec<CatalogDiagnostic>,
) {
    for line in lines.values() {
        let location = format!("engine line {:?}", line.engine_line_id);
        let configurations = models
            .clone()
            .flat_map(|model| {
                model
                    .configurations
                    .iter()
                    .map(move |configuration| (model.model_id.as_str(), configuration))
            })
            .filter(|(_, configuration)| configuration.engine_line_id == line.engine_line_id)
            .collect::<Vec<_>>();

        for pinned in &line.pinned {
            if !configurations.iter().any(|(_, configuration)| {
                configuration.pinned_engine_release_id.as_ref() == Some(pinned)
            }) {
                diagnostics.push(CatalogDiagnostic::new(
                    &location,
                    anyhow::anyhow!(
                        "engine line pins release {pinned:?}, which no configuration pins; retire it or make it the default"
                    ),
                ));
            }
        }

        for same in &line.same_sizing {
            for exception in &same.except {
                if !configurations.iter().any(|(model_id, configuration)| {
                    *model_id == exception.model_id
                        && configuration.configuration_id == exception.configuration_id
                }) {
                    diagnostics.push(CatalogDiagnostic::new(
                        &location,
                        anyhow::anyhow!(
                            "same-sizing entry for release {:?} excepts model {:?} configuration {:?}, which is not a configuration of the line",
                            same.release,
                            exception.model_id,
                            exception.configuration_id
                        ),
                    ));
                }
            }
            for (model_id, configuration) in configurations.iter().filter(|(_, configuration)| {
                configuration.pinned_engine_release_id.as_ref() == Some(&same.r#as)
            }) {
                if !same.except.iter().any(|exception| {
                    exception.model_id == *model_id
                        && exception.configuration_id == configuration.configuration_id
                }) {
                    diagnostics.push(CatalogDiagnostic::new(
                        &location,
                        anyhow::anyhow!(
                            "model {model_id:?} configuration {:?} pins release {:?}, which the same-sizing entry for release {:?} names, so the entry must except it",
                            configuration.configuration_id,
                            same.r#as,
                            same.release
                        ),
                    ));
                }
            }
        }
    }
}

/// Checks that a configuration names a known line and, when it pins a release, one the line
/// pins, then returns the releases it can resolve to, the resolved one first. None when either
/// check fails.
pub(super) fn validate_configuration_line<'a>(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    engines: EngineCatalog<'a>,
    errors: &mut Vec<anyhow::Error>,
) -> Option<Vec<&'a EngineRelease>> {
    let Some(line) = engines.line(configuration) else {
        errors.push(anyhow::anyhow!(
            "configuration {:?} references a missing engine line {:?}",
            configuration.configuration_id,
            configuration.engine_line_id
        ));
        return None;
    };
    if let Some(pinned) = &configuration.pinned_engine_release_id
        && !line.pinned.contains(pinned)
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} pins release {pinned:?}, which is not a pinned release of engine line {:?}",
            configuration.configuration_id,
            line.engine_line_id
        ));
        return None;
    }
    let releases = engines.resolvable_releases(model, configuration);
    (!releases.is_empty()).then_some(releases)
}

/// Runs one check against every release a configuration can resolve to. The resolved release's
/// problems read as they are; another release's name it, and a problem the resolved release shares
/// is reported once.
pub(super) fn check_resolvable_releases(
    releases: &[&EngineRelease],
    mut check: impl FnMut(&EngineRelease) -> Vec<anyhow::Error>,
) -> Vec<anyhow::Error> {
    let Some((resolved, others)) = releases.split_first() else {
        return Vec::new();
    };
    let mut errors = check(resolved);
    let reported = errors
        .iter()
        .map(|error| format!("{error:#}"))
        .collect::<BTreeSet<_>>();
    for release in others {
        errors.extend(
            check(release)
                .into_iter()
                .filter(|error| !reported.contains(&format!("{error:#}")))
                .map(|error| {
                    anyhow::anyhow!(
                        "on engine release {:?}, which it can also run: {error:#}",
                        release.engine_release_id
                    )
                }),
        );
    }
    errors
}

/// The values that apply on one release: a parameter it doesn't declare but another of the
/// configuration's releases does is left out, since a profile value applies only where declared.
/// A parameter none of them declares is kept, for validation to report.
pub(crate) fn values_applying_to(
    values: &ParameterValues,
    release: &EngineRelease,
    releases: &[&EngineRelease],
) -> ParameterValues {
    ParameterValues {
        values: values
            .values
            .iter()
            .filter(|value| {
                declares(release, &value.parameter_id)
                    || !releases
                        .iter()
                        .any(|other| declares(other, &value.parameter_id))
            })
            .cloned()
            .collect(),
    }
}

/// Why a model can't run a release in place of the one it resolves to: its configurations on a
/// line holding the release are held on their pin, or no line its configurations name holds the
/// release as its default, candidate or a pinned release.
pub(crate) fn release_outside_model_lines(
    engines: EngineCatalog<'_>,
    model: &Model,
    release_id: &str,
) -> anyhow::Error {
    if let Some(pin) = model
        .configurations
        .iter()
        .filter(|configuration| {
            engines
                .line(configuration)
                .is_some_and(|line| holds_release(line, release_id))
        })
        .find_map(|configuration| held_release(model, configuration))
    {
        return anyhow::anyhow!(
            "model {:?} is deprecated and stays on its pinned engine release {pin:?}",
            model.model_id
        );
    }
    let model_lines = model
        .configurations
        .iter()
        .filter_map(|configuration| engines.line(configuration))
        .collect::<Vec<_>>();
    if let Some(line) = model_lines
        .iter()
        .find(|line| line.retired.iter().any(|retired| retired == release_id))
    {
        return anyhow::anyhow!(
            "engine release {release_id:?} is retired from engine line {:?}; run its default, candidate or a pinned release",
            line.engine_line_id
        );
    }
    match engines
        .lines
        .values()
        .find(|line| holds_release(line, release_id))
    {
        Some(line) => anyhow::anyhow!(
            "engine release {release_id:?} belongs to engine line {:?}, which no configuration of model {:?} runs",
            line.engine_line_id,
            model.model_id
        ),
        None => anyhow::anyhow!("engine release {release_id:?} is not in the catalog"),
    }
}

/// Whether the line holds a release as its default, candidate or a pinned release.
pub(crate) fn holds_release(line: &EngineLine, release_id: &str) -> bool {
    member_names(line).any(|name| name == release_id)
}

/// Whether a release name is one of the line's: its default, candidate, a pinned or a retired
/// release.
pub(super) fn is_line_name(line: &EngineLine, release_id: &str) -> bool {
    line_names(line).any(|name| name == release_id)
}

/// Whether a release declares a parameter.
pub(super) fn declares(release: &EngineRelease, parameter_id: &str) -> bool {
    parameters(release).any(|definition| definition.parameter_id == parameter_id)
}

/// The releases the line holds: its default, candidate and pinned releases.
fn member_names(line: &EngineLine) -> impl Iterator<Item = &str> {
    std::iter::once(line.default.as_str())
        .filter(|name| !name.is_empty())
        .chain(line.candidate.as_deref())
        .chain(line.pinned.iter().map(String::as_str))
}

/// Every release name of the line, retired ones included.
fn line_names(line: &EngineLine) -> impl Iterator<Item = &str> {
    member_names(line).chain(line.retired.iter().map(String::as_str))
}

/// Parameter ids both releases declare with a different type, unit or memory pool, in the left
/// release's order.
fn disagreeing_parameters<'a>(left: &'a EngineRelease, right: &EngineRelease) -> Vec<&'a str> {
    parameters(left)
        .filter(|definition| {
            parameters(right)
                .find(|other| other.parameter_id == definition.parameter_id)
                .is_some_and(|other| parameter_shape(definition) != parameter_shape(other))
        })
        .map(|definition| definition.parameter_id.as_str())
        .collect()
}

fn parameters(release: &EngineRelease) -> impl Iterator<Item = &ParameterDefinition> {
    release
        .parameter_schema
        .iter()
        .flat_map(|schema| &schema.parameters)
}

/// What two releases of a line must agree on for one parameter: its type, and an integer's unit
/// and memory pool.
fn parameter_shape(definition: &ParameterDefinition) -> (u8, Option<(&str, Option<i32>)>) {
    match definition.parameter_type.as_ref() {
        None => (0, None),
        Some(ParameterType::Boolean(_)) => (1, None),
        Some(ParameterType::UnsignedInteger(range)) => {
            (2, Some((range.unit.as_str(), range.memory_pool)))
        }
        Some(ParameterType::StringEnum(_)) => (3, None),
        Some(ParameterType::Text(_)) => (4, None),
        Some(ParameterType::Secret(_)) => (5, None),
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::catalog::v1::{
        BooleanParameterSchema, EngineLineSameSizing, HardwareClass, MemoryPool, Model,
        ModelConfigurationReference, ModelEngineConfiguration, OciPlatform, ParameterValue,
        ParameterVisibility, UnsignedIntegerParameterSchema, parameter_value,
    };

    use super::*;
    use crate::{
        Catalog, CatalogBuilder, CatalogModelId, EngineDeclarationValidator, OciArtifactPolicy,
        test_support::vendor_hardware_class,
    };

    #[test]
    fn every_release_belongs_to_exactly_one_line_and_a_retired_name_has_none() {
        let unlined = build(
            &[line("fixture-line", "default-engine", &[])],
            &[release("default-engine"), release("other-engine")],
            &[model(None)],
        )
        .map(|_| ());
        assert_eq!(
            unlined,
            Err(vec![
                "engine release \"other-engine\": engine release \"other-engine\" belongs to no engine line; name it as a line's default, candidate or pinned release".to_owned()
            ])
        );

        let shared = build(
            &[
                line("fixture-line", "default-engine", &[]),
                line("other-line", "default-engine", &[]),
            ],
            &[release("default-engine")],
            &[model(None)],
        )
        .map(|_| ());
        assert_eq!(
            shared,
            Err(vec![
                "engine release \"default-engine\": engine release \"default-engine\" belongs to more than one engine line: [\"fixture-line\", \"other-line\"]".to_owned()
            ])
        );

        let mut retired = line("fixture-line", "default-engine", &[]);
        retired.retired = vec!["past-engine".to_owned(), "default-engine".to_owned()];
        assert_eq!(
            build(&[retired], &[release("default-engine")], &[model(None)]).map(|_| ()),
            Err(vec![
                "engine-lines/fixture-line.yaml: engine line names release \"default-engine\" more than once".to_owned(),
                "engine-lines/fixture-line.yaml: engine line retires release \"default-engine\", which the catalog still holds; retire it once its declaration is deleted".to_owned(),
                MISSING_LINE.to_owned(),
            ])
        );
    }

    #[test]
    fn a_lines_releases_share_their_engine_kind() {
        let mut vllm = release("candidate-engine");
        vllm.engine_kind = dotcore_proto::dotcore::engine::v1::EngineKind::Vllm as i32;
        assert_eq!(
            build(
                &[with_candidate(line("fixture-line", "default-engine", &[]))],
                &[release("default-engine"), vllm],
                &[model(None)],
            )
            .map(|_| ()),
            Err(vec![
                "engine-lines/fixture-line.yaml: engine line releases \"default-engine\" and \"candidate-engine\" are releases of different engines".to_owned(),
                MISSING_LINE.to_owned(),
            ])
        );
    }

    #[test]
    fn a_candidate_adding_a_defaulted_parameter_loads_with_no_model_change() {
        let mut candidate = release("candidate-engine");
        schema(&mut candidate).parameters.push(ParameterDefinition {
            parameter_id: "flash-attention".to_owned(),
            display_name: "Flash attention".to_owned(),
            description: "Uses the fused attention kernel.".to_owned(),
            summary: "Summary.".to_owned(),
            visibility: ParameterVisibility::Advanced as i32,
            parameter_type: Some(ParameterType::Boolean(BooleanParameterSchema {
                default_value: Some(true),
            })),
            ..Default::default()
        });

        let catalog = build(
            &[with_candidate(line("fixture-line", "default-engine", &[]))],
            &[release("default-engine"), candidate],
            &[model(None)],
        )
        .expect("a candidate adding a defaulted parameter");

        // The configuration still runs the default, without the candidate's parameter.
        let declarations = catalog
            .local_model_declarations(
                &CatalogModelId("fixture-model".to_owned()),
                "balanced",
                "weights",
                &crate::EngineReleasePick::default(),
            )
            .expect("local declarations")
            .remove(0);
        assert_eq!(
            declarations.engine_release.engine_release_id,
            "default-engine"
        );
        assert!(!declares(&declarations.engine_release, "flash-attention"));
    }

    #[test]
    fn a_candidate_retyping_or_reunitting_a_shared_parameter_is_rejected() {
        let mut retyped = release("candidate-engine");
        cache_parameter(&mut retyped).parameter_type =
            Some(ParameterType::Boolean(BooleanParameterSchema::default()));
        let mut reunitted = release("candidate-engine");
        cache_range(&mut reunitted).unit = "GiB".to_owned();
        let mut repooled = release("candidate-engine");
        cache_range(&mut repooled).memory_pool = Some(MemoryPool::Accelerator as i32);

        for (label, candidate) in [
            ("retyped", retyped),
            ("another unit", reunitted),
            ("another memory pool", repooled),
        ] {
            let errors = build(
                &[with_candidate(line("fixture-line", "default-engine", &[]))],
                &[release("default-engine"), candidate],
                &[model(None)],
            )
            .expect_err(label);
            assert!(
                errors.contains(&"engine-lines/fixture-line.yaml: engine line releases \"default-engine\" and \"candidate-engine\" declare parameter \"cache-mib\" with a different type, unit or memory pool; a release that changes them starts a new line".to_owned()),
                "{label}: {errors:?}"
            );
        }
    }

    #[test]
    fn a_configuration_validates_against_the_default_the_candidate_and_its_pin() {
        let narrow = |id: &str| {
            let mut narrow = release(id);
            cache_range(&mut narrow).maximum = Some(0);
            narrow
        };
        let out_of_range = |release_id: &str| {
            format!(
                "models/fixture-model.yaml: on engine release {release_id:?}, which it can also run: profile \"balanced\" engine parameter \"cache-mib\" value 1 is outside its range 0..=0"
            )
        };

        assert_eq!(
            build(
                &[with_candidate(line("fixture-line", "default-engine", &[]))],
                &[release("default-engine"), narrow("candidate-engine")],
                &[model(None)],
            )
            .map(|_| ()),
            Err(vec![out_of_range("candidate-engine")])
        );

        // A pinned configuration runs its pin and still validates against the default.
        assert_eq!(
            build(
                &[line("fixture-line", "default-engine", &["pinned-engine"])],
                &[narrow("default-engine"), release("pinned-engine")],
                &[model(Some("pinned-engine"))],
            )
            .map(|_| ()),
            Err(vec![out_of_range("default-engine")])
        );

        // Engine validators see every release too.
        let errors = CatalogBuilder::new()
            .engine_validator(&REJECT_CANDIDATE_CONFIGURATIONS)
            .oci_artifact_policy(OciArtifactPolicy::Development)
            .hardware_class("hardware-classes/nvidia.yaml", nvidia())
            .engine_line(
                "engine-lines/fixture-line.yaml",
                with_candidate(line("fixture-line", "default-engine", &[])),
            )
            .engine_release("engines/default-engine.yaml", release("default-engine"))
            .engine_release("engines/candidate-engine.yaml", release("candidate-engine"))
            .model("models/fixture-model.yaml", model(None))
            .build()
            .expect_err("the engine validator rejects the candidate")
            .to_string();
        assert_eq!(
            errors,
            "Catalog diagnostics: models/fixture-model.yaml: on engine release \"candidate-engine\", which it can also run: candidate rejected"
        );
    }

    #[test]
    fn a_deprecated_pinned_configuration_validates_on_its_pin_alone() {
        /// Rejects a configuration on a release that doesn't declare `flash-attention`, as an
        /// engine validator rejects a launch reading a parameter its release lacks.
        struct RequireFlashAttention;

        impl EngineDeclarationValidator for RequireFlashAttention {
            fn validate_engine_release(&self, _engine: &EngineRelease) -> Vec<anyhow::Error> {
                Vec::new()
            }

            fn validate_model_configuration(
                &self,
                _model: &Model,
                configuration: &ModelEngineConfiguration,
                _hardware_classes: &[&HardwareClass],
                engine: &EngineRelease,
            ) -> Vec<anyhow::Error> {
                (!declares(engine, "flash-attention"))
                    .then(|| {
                        anyhow::anyhow!(
                            "configuration {:?} needs flash-attention",
                            configuration.configuration_id
                        )
                    })
                    .into_iter()
                    .collect()
            }
        }

        static REQUIRE_FLASH_ATTENTION: RequireFlashAttention = RequireFlashAttention;

        let mut pinned = release("pinned-engine");
        schema(&mut pinned).parameters.push(ParameterDefinition {
            parameter_id: "flash-attention".to_owned(),
            display_name: "Flash attention".to_owned(),
            description: "Uses the fused attention kernel.".to_owned(),
            summary: "Summary.".to_owned(),
            visibility: ParameterVisibility::Advanced as i32,
            parameter_type: Some(ParameterType::Boolean(BooleanParameterSchema {
                default_value: Some(true),
            })),
            ..Default::default()
        });
        let validate = |pin: Option<&str>, deprecated: bool| {
            let mut model = model(pin);
            model.deprecated = deprecated;
            let mut parked = model.clone();
            parked.model_id = "parked-model".to_owned();
            parked.configurations[0].pinned_engine_release_id = Some("pinned-engine".to_owned());
            parked.deprecated = true;
            build_validated_by(
                &REQUIRE_FLASH_ATTENTION,
                &[with_candidate(line(
                    "fixture-line",
                    "default-engine",
                    &["pinned-engine"],
                ))],
                &[
                    release("default-engine"),
                    release("candidate-engine"),
                    pinned.clone(),
                ],
                &[model, parked],
            )
            .map(|_| ())
        };
        let lacking = |prefix: &str| {
            format!(
                "models/fixture-model.yaml: {prefix}configuration \"local\" needs flash-attention"
            )
        };
        let also_on = |release_id: &str| {
            lacking(&format!(
                "on engine release {release_id:?}, which it can also run: "
            ))
        };

        // Held on its pin, a deprecated model passes though the default and the candidate lack the
        // parameter; the same model, current, is validated on them too.
        assert_eq!(validate(Some("pinned-engine"), true), Ok(()));
        assert_eq!(
            validate(Some("pinned-engine"), false),
            Err(vec![also_on("candidate-engine"), also_on("default-engine")])
        );

        // An unpinned deprecated model still runs and is validated on the default; the
        // candidate's identical problem is reported once.
        assert_eq!(validate(None, true), Err(vec![lacking("")]));
    }

    #[test]
    fn each_resolvable_release_runs_on_every_supported_class() {
        let mut arm64 = release("candidate-engine");
        arm64.artifacts[0].selectors[0]
            .platform
            .as_mut()
            .expect("artifact platform")
            .architecture = "arm64".to_owned();
        let mut amd64_only = model(None);
        amd64_only.configurations[0].hardware_support[0].hardware_class_id =
            "nvidia-amd64".to_owned();
        assert_eq!(
            build(
                &[with_candidate(line("fixture-line", "default-engine", &[]))],
                &[release("default-engine"), arm64],
                &[amd64_only],
            )
            .map(|_| ()),
            Err(vec![
                "models/fixture-model.yaml: on engine release \"candidate-engine\", which it can also run: model \"fixture-model\" configuration \"local\" supports hardware class \"nvidia-amd64\", which no artifact of engine release \"candidate-engine\" can run on".to_owned()
            ])
        );
    }

    #[test]
    fn a_pinned_release_is_pinned_by_a_configuration_and_a_pin_is_a_pinned_release() {
        assert_eq!(
            build(
                &[line("fixture-line", "default-engine", &["pinned-engine"])],
                &[release("default-engine"), release("pinned-engine")],
                &[model(None)],
            )
            .map(|_| ()),
            Err(vec![
                "engine line \"fixture-line\": engine line pins release \"pinned-engine\", which no configuration pins; retire it or make it the default".to_owned()
            ])
        );

        assert_eq!(
            build(
                &[line("fixture-line", "default-engine", &[])],
                &[release("default-engine")],
                &[model(Some("default-engine"))],
            )
            .map(|_| ()),
            Err(vec![
                "models/fixture-model.yaml: configuration \"local\" pins release \"default-engine\", which is not a pinned release of engine line \"fixture-line\"".to_owned()
            ])
        );
    }

    #[test]
    fn same_sizing_names_the_line_and_excepts_its_pinned_configurations() {
        let entry = |release: &str, r#as: &str, except: &[(&str, &str)]| EngineLineSameSizing {
            release: release.to_owned(),
            r#as: r#as.to_owned(),
            date: "2026-11-26".to_owned(),
            except: except
                .iter()
                .map(|(model_id, configuration_id)| ModelConfigurationReference {
                    model_id: (*model_id).to_owned(),
                    configuration_id: (*configuration_id).to_owned(),
                })
                .collect(),
        };
        let build_with = |same_sizing: EngineLineSameSizing| {
            let mut line = line("fixture-line", "default-engine", &["pinned-engine"]);
            line.retired = vec!["past-engine".to_owned()];
            line.same_sizing = vec![same_sizing];
            build(
                &[line],
                &[release("default-engine"), release("pinned-engine")],
                &[model(Some("pinned-engine"))],
            )
            .map(|_| ())
        };

        assert_eq!(
            build_with(entry("default-engine", "past-engine", &[])),
            Ok(())
        );
        assert_eq!(
            build_with(entry(
                "default-engine",
                "pinned-engine",
                &[("fixture-model", "local")]
            )),
            Ok(())
        );
        assert_eq!(
            build_with(entry("default-engine", "unknown-engine", &[])),
            Err(vec![
                "engine-lines/fixture-line.yaml: engine line same-sizing entry names release \"unknown-engine\", which is not a name of the line".to_owned(),
                MISSING_LINE.to_owned(),
            ])
        );
        assert_eq!(
            build_with(entry(
                "default-engine",
                "past-engine",
                &[("fixture-model", "missing")]
            )),
            Err(vec![
                "engine line \"fixture-line\": same-sizing entry for release \"default-engine\" excepts model \"fixture-model\" configuration \"missing\", which is not a configuration of the line".to_owned()
            ])
        );
        assert_eq!(
            build_with(entry("default-engine", "pinned-engine", &[])),
            Err(vec![
                "engine line \"fixture-line\": model \"fixture-model\" configuration \"local\" pins release \"pinned-engine\", which the same-sizing entry for release \"default-engine\" names, so the entry must except it".to_owned()
            ])
        );
        for date in ["", "2026-02-30"] {
            assert_eq!(
                build_with(EngineLineSameSizing {
                    date: date.to_owned(),
                    ..entry("default-engine", "past-engine", &[])
                }),
                Err(vec![
                    format!(
                        "engine-lines/fixture-line.yaml: engine line same-sizing entry for release \"default-engine\" has date {date:?}, which must be a calendar date as YYYY-MM-DD"
                    ),
                    MISSING_LINE.to_owned(),
                ])
            );
        }
    }

    #[test]
    fn each_resolvable_release_keeps_the_host_cache_its_context_behavior_reads() {
        let mut candidate = release("candidate-engine");
        if let Some(dotcore_proto::dotcore::catalog::v1::context_behavior::Pool::Shared(pool)) =
            schema(&mut candidate)
                .context_behavior
                .as_mut()
                .and_then(|behavior| behavior.pool.as_mut())
        {
            pool.host_cache = Some(dotcore_proto::dotcore::catalog::v1::ContextHostCache {
                parameter_id: "cache-mib".to_owned(),
                when_full: None,
            });
        }
        let mut excluding = model(None);
        excluding.configurations[0].excluded_engine_parameter_ids = vec!["cache-mib".to_owned()];
        excluding.profiles[0].engine_parameter_defaults = Some(ParameterValues::default());

        // The default has no host cache, so only the candidate keeps the configuration from
        // excluding it.
        assert_eq!(
            build(
                &[line("fixture-line", "default-engine", &[])],
                &[release("default-engine")],
                std::slice::from_ref(&excluding),
            )
            .map(|_| ()),
            Ok(())
        );
        assert_eq!(
            build(
                &[with_candidate(line("fixture-line", "default-engine", &[]))],
                &[release("default-engine"), candidate],
                &[excluding],
            )
            .map(|_| ()),
            Err(vec![
                "models/fixture-model.yaml: configuration \"local\" excludes engine parameter \"cache-mib\" which engine release \"candidate-engine\" names as its host cache in its context behavior".to_owned()
            ])
        );
    }

    #[test]
    fn profile_values_and_engine_defaults_apply_only_on_the_release_that_declares_them() {
        let mut candidate = release("candidate-engine");
        for (parameter_id, default_value) in [("batch-size", 512), ("micro-batch-size", 256)] {
            schema(&mut candidate).parameters.push(ParameterDefinition {
                parameter_id: parameter_id.to_owned(),
                display_name: "Batch size".to_owned(),
                description: "Tokens processed per step.".to_owned(),
                summary: "Summary.".to_owned(),
                visibility: ParameterVisibility::Advanced as i32,
                parameter_type: Some(ParameterType::UnsignedInteger(
                    UnsignedIntegerParameterSchema {
                        minimum: 1,
                        unit: "tokens".to_owned(),
                        default_value: Some(default_value),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            });
        }
        let mut profiled = model(None);
        profiled.profiles[0]
            .engine_parameter_defaults
            .as_mut()
            .expect("profile defaults")
            .values
            .push(ParameterValue {
                parameter_id: "batch-size".to_owned(),
                value: Some(parameter_value::Value::UnsignedInteger(1024)),
            });
        let catalog = build(
            &[with_candidate(line("fixture-line", "default-engine", &[]))],
            &[release("default-engine"), candidate],
            &[profiled],
        )
        .expect("a profile value only the candidate declares");
        let model_id = CatalogModelId("fixture-model".to_owned());
        let batch_values = |picked: &crate::EngineReleasePick| {
            let (_, defaults) = catalog
                .local_defaults_for(&model_id, "balanced", picked)
                .expect("profile defaults");
            defaults
                .values
                .into_iter()
                .filter(|value| value.parameter_id.contains("batch-size"))
                .map(|value| (value.parameter_id, value.value))
                .collect::<Vec<_>>()
        };

        // The default release declares neither batch parameter.
        assert_eq!(batch_values(&crate::EngineReleasePick::default()), []);

        // On the candidate picked in its place, the profile value and the candidate's own engine
        // default apply.
        let picked = catalog
            .pick_engine_release(&model_id, "balanced", "candidate-engine")
            .expect("the line's candidate");
        assert_ne!(picked, crate::EngineReleasePick::default());
        assert_eq!(
            batch_values(&picked),
            [
                (
                    "batch-size".to_owned(),
                    Some(parameter_value::Value::UnsignedInteger(1024))
                ),
                (
                    "micro-batch-size".to_owned(),
                    Some(parameter_value::Value::UnsignedInteger(256))
                ),
            ]
        );
    }

    /// The model diagnostic a line that fails validation leaves behind.
    const MISSING_LINE: &str = "models/fixture-model.yaml: configuration \"local\" references a missing engine line \"fixture-line\"";

    /// Rejects the configurations validated on release `candidate-engine`.
    struct RejectCandidateConfigurations;

    impl EngineDeclarationValidator for RejectCandidateConfigurations {
        fn validate_engine_release(&self, _engine: &EngineRelease) -> Vec<anyhow::Error> {
            Vec::new()
        }

        fn validate_model_configuration(
            &self,
            _model: &Model,
            _configuration: &ModelEngineConfiguration,
            _hardware_classes: &[&HardwareClass],
            engine: &EngineRelease,
        ) -> Vec<anyhow::Error> {
            if engine.engine_release_id == "candidate-engine" {
                vec![anyhow::anyhow!("candidate rejected")]
            } else {
                Vec::new()
            }
        }
    }

    static REJECT_CANDIDATE_CONFIGURATIONS: RejectCandidateConfigurations =
        RejectCandidateConfigurations;

    /// Builds a catalog of the `nvidia` and `nvidia-amd64` classes and the given declarations, each at a location
    /// named after it, returning its diagnostics on failure.
    fn build(
        lines: &[EngineLine],
        releases: &[EngineRelease],
        models: &[Model],
    ) -> Result<Catalog, Vec<String>> {
        build_validated_by(
            &crate::test_support::ACCEPT_ENGINE_DECLARATIONS,
            lines,
            releases,
            models,
        )
    }

    /// [`build`] with `engine_validator` validating engine payloads.
    fn build_validated_by(
        engine_validator: &'static dyn EngineDeclarationValidator,
        lines: &[EngineLine],
        releases: &[EngineRelease],
        models: &[Model],
    ) -> Result<Catalog, Vec<String>> {
        let mut builder = CatalogBuilder::new()
            .engine_validator(engine_validator)
            .oci_artifact_policy(OciArtifactPolicy::Development)
            .hardware_class("hardware-classes/nvidia.yaml", nvidia())
            .hardware_class("hardware-classes/nvidia-amd64.yaml", nvidia_amd64());
        for line in lines {
            builder = builder.engine_line(
                format!("engine-lines/{}.yaml", line.engine_line_id),
                line.clone(),
            );
        }
        for release in releases {
            builder = builder.engine_release(
                format!("engines/{}.yaml", release.engine_release_id),
                release.clone(),
            );
        }
        for model in models {
            builder = builder.model(format!("models/{}.yaml", model.model_id), model.clone());
        }
        builder.build().map_err(|error| match error {
            crate::CatalogError::Diagnostics(error) => error
                .downcast_ref::<crate::CatalogDiagnostics>()
                .expect("catalog diagnostics")
                .iter()
                .map(ToString::to_string)
                .collect(),
            other => vec![other.to_string()],
        })
    }

    fn line(engine_line_id: &str, default: &str, pinned: &[&str]) -> EngineLine {
        EngineLine {
            engine_line_id: engine_line_id.to_owned(),
            default: default.to_owned(),
            pinned: pinned.iter().map(|&release| release.to_owned()).collect(),
            ..Default::default()
        }
    }

    fn with_candidate(mut line: EngineLine) -> EngineLine {
        line.candidate = Some("candidate-engine".to_owned());
        line
    }

    fn nvidia() -> HardwareClass {
        vendor_hardware_class("nvidia")
    }

    /// NVIDIA on linux/amd64 only, nested in `nvidia`.
    fn nvidia_amd64() -> HardwareClass {
        let mut class = vendor_hardware_class("nvidia");
        class.hardware_class_id = "nvidia-amd64".to_owned();
        if let Some(selector) = class.selector.as_mut() {
            selector.platform = Some(OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "amd64".to_owned(),
                variant: None,
            });
        }
        class
    }

    /// A llama.cpp release with one Linux NVIDIA artifact, the shared parameters and a host-memory
    /// cache in MiB.
    fn release(engine_release_id: &str) -> EngineRelease {
        dotcore_proto::yaml::from_str(&format!(
            r#"engineReleaseId: "{engine_release_id}"
engineKind: "ENGINE_KIND_LLAMA_CPP"
version: "{engine_release_id}"
releasedOn: "2026-11-01"
parameterSchema:
  contextBehavior:
    shared:
      aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_UNUSED"
      whenFull: "CONTEXT_POOL_FULL_ACTIVE_REQUESTS_FAIL"
  parameters:
    - parameterId: "total-context"
      displayName: "Total context"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger: {{ minimum: "512", maximum: "131072", unit: "tokens" }}
      summary: "Summary."
    - parameterId: "context-per-request"
      displayName: "Context per request"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger: {{ minimum: "512", maximum: "131072", unit: "tokens", defaultValue: "8192" }}
      summary: "Summary."
    - parameterId: "parallel-requests"
      displayName: "Parallel requests"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger: {{ minimum: "1", maximum: "64", unit: "requests", defaultValue: "4" }}
      summary: "Summary."
    - parameterId: "cache-mib"
      displayName: "Cache"
      visibility: "PARAMETER_VISIBILITY_HIDDEN"
      unsignedInteger: {{ minimum: "0", maximum: "65536", unit: "MiB", memoryPool: "MEMORY_POOL_HOST" }}
      summary: "Summary."
artifacts:
  - artifactId: "linux-amd64"
    oci:
      repository: {{ name: "fixture/engine" }}
      tag: "fixture"
    selectors:
      - platform: {{ operatingSystem: "linux", architecture: "amd64" }}
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
"#
        ))
        .expect("synthetic engine release")
    }

    /// Model `fixture-model` whose configuration `local` runs line `fixture-line` on the `nvidia`
    /// class, pinned to `pin` when given; profile `balanced` defaults the cache to 1 MiB.
    fn model(pin: Option<&str>) -> Model {
        let mut model: Model = dotcore_proto::yaml::from_str(
            r#"modelId: "fixture-model"
displayName: "Fixture model"
version: "fixture"
maximumContextTokens: 131072
artifacts:
  - artifactId: "weights"
    weightQuantization: "FIXTURE"
    source:
      repository: "fixture/model"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "weights.gguf"
        provenanceDigest: "2222222222222222222222222222222222222222222222222222222222222222"
configurations:
  - configurationId: "local"
    engineLineId: "fixture-line"
    artifactBindings:
      - bindingId: "weights"
        modelArtifactId: "weights"
    hardwareSupport:
      - hardwareClassId: "nvidia"
    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp:
        fixedSettings:
          gpuLayers: 1
    executionCapabilities:
      supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"]
    requestKinds: ["INFERENCE_REQUEST_KIND_CHAT"]
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
profiles:
  - profileId: "balanced"
    configurationIds: ["local"]
    defaultModelArtifactBindingId: "weights"
    engineParameterDefaults:
      values:
        - parameterId: "cache-mib"
          unsignedInteger: "1"
"#,
        )
        .expect("synthetic model");
        model.configurations[0].pinned_engine_release_id = pin.map(str::to_owned);
        model
    }

    fn schema(
        release: &mut EngineRelease,
    ) -> &mut dotcore_proto::dotcore::catalog::v1::EngineParameterSchema {
        release.parameter_schema.as_mut().expect("parameter schema")
    }

    fn cache_parameter(release: &mut EngineRelease) -> &mut ParameterDefinition {
        schema(release)
            .parameters
            .iter_mut()
            .find(|parameter| parameter.parameter_id == "cache-mib")
            .expect("cache parameter")
    }

    fn cache_range(release: &mut EngineRelease) -> &mut UnsignedIntegerParameterSchema {
        match cache_parameter(release).parameter_type.as_mut() {
            Some(ParameterType::UnsignedInteger(range)) => range,
            _ => panic!("cache parameter is an unsigned integer"),
        }
    }
}
