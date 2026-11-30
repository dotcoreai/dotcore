//! Public behavior contracts for loading and resolving catalog declarations.
//!
//! Repository coverage applies generic invariants to every declaration, and one
//! recorded table pins the engine build each repository profile resolves to.
//! Focused validation and service contracts use the smallest available fixture
//! instead of duplicating the contents of committed catalog YAML.

use std::{collections::BTreeSet, path::Path, sync::Arc};

use dotcore::model::{
    IdleMachine,
    resolution::{
        EngineArtifactSelection, EngineLaunchIdentity, ModelLaunchResolutionError,
        resolve_local_launch, resolve_upstream_snapshot, select_engine_artifact,
    },
    resolved::{ResolvedEngineSource, ResolvedModelLaunch},
};
use dotcore_catalog::{
    Catalog, CatalogBuilder, CatalogModelId,
    launch_rejection::{LaunchRejection, LaunchRejectionKind},
    service::CatalogService,
    test_support::{
        ACCEPT_ENGINE_DECLARATIONS, SIZING_ENGINE_CACHE_DEFAULT, create_empty_catalog_source,
        temporary_catalog_root, vendor_hardware_class, write_sizing_engine,
        write_sizing_model_with,
    },
};
use dotcore_domain::{ExecutionPlatform, MemoryArchitecture, timing::Timing};
use dotcore_proto::dotcore::catalog::v1::catalog_service_server::CatalogService as CatalogServiceContract;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineArtifactReference, EngineRelease, HardwareSupport, HuggingFaceSnapshotArtifact,
        HuggingFaceSnapshotFile, IntelligenceScore, License, ListEngineReleasesRequest,
        ListModelsRequest, ListUpstreamModelTemplatesRequest, Model, NixSystemStorePath,
        OciPlatform, ParameterValue, ParameterVisibility, Selector, UpstreamModelTemplate,
        UpstreamWireProtocol, engine_artifact::Kind as EngineArtifactKind,
        hugging_face_artifact_source::Content as HuggingFaceContent, parameter_value,
    },
    deployment::v1::ArtifactPreparationPolicy,
    engine::v1::EngineKind,
    model::v1::{
        LocalModelDeploymentConfiguration, ModelDeploymentSnapshot,
        ResolvedLocalModelDeploymentSnapshot,
        model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
        portable_model_launch_argument_token::Value as PortableArgument,
    },
    site::v1::ExecutionTarget,
};
use dotcore_site::node::target_inventory::{
    NodeAcceleratorFacts, NodeAcceleratorObservation, RuntimePlatformObservation,
    TargetCapabilityInventory, TargetCapabilityReconciler,
};
use tonic::Request;

/// Engines whose model configurations each approve one Linux platform only; a model's configurations
/// of such an engine together cover all of its platforms. Every other repository model configuration
/// that declares a Linux platform must resolve on both linux/amd64 and linux/arm64.
const SINGLE_PLATFORM_ENGINES: [SinglePlatformEngine; 2] = [
    SinglePlatformEngine {
        engine_kind: EngineKind::Ninfer,
        platforms: &[ExecutionPlatform::linux_amd64()],
        reason: "ninfer compiles only for sm_120a (RTX 5090), and no arm64 RTX 5090 host exists",
    },
    SinglePlatformEngine {
        engine_kind: EngineKind::Strata,
        platforms: &[
            ExecutionPlatform::linux_amd64(),
            ExecutionPlatform::linux_arm64(),
        ],
        reason: "each Strata build carries kernels for its own GPUs, so each configuration pairs one \
                 build with the hardware class it runs on",
    },
];

/// Host memory pool of a 32 GiB unified-memory node, used by the GB10 and Docker Desktop targets.
const HOST_POOL_BYTES: u64 = 34_190_917_632;

/// Placeholder local image ID standing in for the node-local identity of a tag-only engine image.
const PLACEHOLDER_IMAGE_ID: &str =
    "sha256:0000000000000000000000000000000000000000000000000000000000000001";

/// Placeholder store path standing in for the precomputed store path of a locked Nix engine
/// artifact.
const PLACEHOLDER_STORE_PATH: &str = "/nix/store/00000000000000000000000000000001-placeholder";

/// Locked GitHub flake reference used by synthetic Nix artifacts.
const LOCKED_FLAKE: &str = "github:dotcoreai/dotcore/0123456789abcdef0123456789abcdef01234567";

#[test]
fn repository_catalog_profiles_resolve_their_declared_defaults() {
    let catalog = repository_catalog();
    let models = catalog.list_model_releases();
    assert!(
        !models.is_empty(),
        "repository catalog must declare at least one model"
    );
    let releases = catalog.list_engine_releases();
    for entry in &SINGLE_PLATFORM_ENGINES {
        assert!(
            releases
                .iter()
                .any(|release| release.engine_kind == entry.engine_kind as i32),
            "single-platform allowlist entry {:?} names no repository engine",
            entry.engine_kind
        );
    }
    let mut resolved_profile_count = 0;

    for platform in [
        ExecutionPlatform::linux_amd64(),
        ExecutionPlatform::linux_arm64(),
        ExecutionPlatform::darwin_arm64(),
    ] {
        let targets = platform_targets(&platform);
        for model in &models {
            let model_id = CatalogModelId(model.model_id.clone());
            let mut resolved_configuration_ids = BTreeSet::new();

            for profile in catalog.profiles_for_model(&model_id) {
                let (binding_id, defaults) = catalog
                    .local_defaults_for(&model_id, &profile.profile_id)
                    .expect("validated profile defaults");
                assert_eq!(binding_id, profile.default_model_artifact_binding_id);
                let deployment_configuration = LocalModelDeploymentConfiguration {
                    model_artifact_binding_id: binding_id.clone(),
                    engine_parameter_values: Some(defaults.clone()),
                    ..Default::default()
                };

                // A profile must not resolve on a platform its approved artifacts do not declare.
                if !configuration_platforms(&releases, model, &profile.configuration_ids)
                    .contains(&platform)
                {
                    assert!(
                        targets
                            .iter()
                            .all(|(target, inventory)| select_engine_artifact(
                                &catalog,
                                &model_id,
                                &profile.profile_id,
                                &deployment_configuration,
                                target,
                                inventory,
                            )
                            .is_err()),
                        "profile {:?} of {:?} resolves on {platform:?}, which its approved artifacts do not declare",
                        profile.profile_id,
                        model.model_id,
                    );
                    continue;
                }

                resolved_profile_count += 1;
                // A profile resolves on at least one target of each platform it declares; a
                // configuration supporting only a narrower class resolves on its hardware alone.
                let resolutions = targets
                    .iter()
                    .map(|(target, inventory)| {
                        resolve_local_launch_with_placeholder_identity(
                            &catalog,
                            &model_id,
                            &profile.profile_id,
                            &deployment_configuration,
                            target,
                            inventory,
                        )
                    })
                    .collect::<Vec<_>>();
                let Some(local) = resolutions
                    .iter()
                    .find_map(|resolution| resolution.as_ref().ok())
                else {
                    panic!(
                        "profile {:?} of {:?} resolves on no {platform:?} target: {resolutions:?}",
                        profile.profile_id, model.model_id
                    );
                };

                resolved_configuration_ids.insert(local.configuration_id.clone());
                assert_eq!(local.model_id, model.model_id);
                assert!(profile.configuration_ids.contains(&local.configuration_id));
                assert_eq!(local.profile_id, profile.profile_id);
                assert_eq!(
                    local
                        .model_artifact
                        .as_ref()
                        .map(|artifact| artifact.artifact_id.as_str()),
                    Some(binding_id.as_str())
                );
                // Resolved values are the profile defaults plus the values sizing derived.
                let derived_ids = local
                    .sizing
                    .as_ref()
                    .map(|sizing| sizing.derived_engine_parameter_ids.clone())
                    .unwrap_or_default();
                let resolved_values = local
                    .engine_parameter_values
                    .clone()
                    .expect("resolved engine parameter values")
                    .values;
                assert!(
                    derived_ids.iter().all(|id| {
                        !defaults
                            .values
                            .iter()
                            .any(|value| &value.parameter_id == id)
                            && resolved_values
                                .iter()
                                .any(|value| &value.parameter_id == id)
                    }),
                    "derived parameters are exactly the resolved values the profile omits"
                );
                assert_eq!(
                    resolved_values
                        .into_iter()
                        .filter(|value| !derived_ids.contains(&value.parameter_id))
                        .collect::<Vec<_>>(),
                    defaults.values
                );
            }

            assert_eq!(
                resolved_configuration_ids,
                model
                    .configurations
                    .iter()
                    .filter(|configuration| {
                        configuration_platforms(
                            &releases,
                            model,
                            std::slice::from_ref(&configuration.configuration_id),
                        )
                        .contains(&platform)
                    })
                    .map(|configuration| configuration.configuration_id.clone())
                    .collect(),
                "every committed local configuration must resolve on each platform it declares, here {platform:?}",
            );
        }
    }

    for model in &models {
        for configuration in &model.configurations {
            let platforms = configuration_platforms(
                &releases,
                model,
                std::slice::from_ref(&configuration.configuration_id),
            );
            let linux = platforms
                .iter()
                .filter(|platform| platform.is_linux())
                .cloned()
                .collect::<BTreeSet<_>>();
            if linux.is_empty() {
                continue;
            }
            match single_platform_engine(&releases, model, &configuration.configuration_id) {
                Some(entry) => assert!(
                    linux.len() == 1 && linux.is_subset(&entry.platform_set()),
                    "configuration {:?} of {:?} uses allowlisted {:?}, which must support one of {:?} only, not {linux:?} ({})",
                    configuration.configuration_id,
                    model.model_id,
                    entry.engine_kind,
                    entry.platforms,
                    entry.reason,
                ),
                None => assert_eq!(
                    linux,
                    BTreeSet::from([
                        ExecutionPlatform::linux_amd64(),
                        ExecutionPlatform::linux_arm64(),
                    ]),
                    "configuration {:?} of {:?} must support both Linux platforms",
                    configuration.configuration_id,
                    model.model_id,
                ),
            }
        }

        for entry in &SINGLE_PLATFORM_ENGINES {
            let covered = model
                .configurations
                .iter()
                .filter(|configuration| {
                    single_platform_engine(&releases, model, &configuration.configuration_id)
                        .is_some_and(|found| found.engine_kind == entry.engine_kind)
                })
                .flat_map(|configuration| {
                    configuration_platforms(
                        &releases,
                        model,
                        std::slice::from_ref(&configuration.configuration_id),
                    )
                })
                .filter(|platform| platform.is_linux())
                .collect::<BTreeSet<_>>();
            assert!(
                covered.is_empty() || covered == entry.platform_set(),
                "configurations of {:?} using allowlisted {:?} must together support {:?}, not {covered:?} ({})",
                model.model_id,
                entry.engine_kind,
                entry.platforms,
                entry.reason,
            );
        }
    }

    assert!(
        resolved_profile_count > 0,
        "repository catalog must expose at least one model profile"
    );
}

#[test]
fn repository_catalog_sizing_is_linear_in_the_total_context() {
    assert_eq!(
        dotcore_catalog::test_support::sizing_not_linear_in_total_context(&repository_catalog()),
        Vec::<String>::new()
    );
}

#[test]
fn repository_catalog_memory_parameters_never_shrink_their_declared_estimate() {
    assert_eq!(
        dotcore_catalog::test_support::memory_estimates_decreasing(&repository_catalog()),
        Vec::<String>::new()
    );
}

/// Every repository profile's largest fit on each GPU target of each simulated hardware choice
/// (each named GPU alone on the simulated host, and each named machine), idle, fills
/// the target's free memory less the headroom: both verdicts read "fits" there, and the
/// free-memory verdict reads "exceeds" one step later (1024 tokens, per parallel request when each
/// request holds its own share), unless the engine's range or a derived
/// value stops the total first. A profile without a largest fit exceeds at its lowest total
/// context, on the hardware's total or on its free memory. Machines run as their rendered
/// readings through the site's reconciliation, so no hardware is needed. A configuration without sizing has no estimate to fit and is skipped.
#[test]
fn repository_largest_fits_fill_free_memory_on_every_simulated_choice() {
    use dotcore::{model::sizing_scenario::SizingScenario, testing::profile_compatibility};
    use dotcore_node_hardware::MachineDescription;
    use dotcore_proto::dotcore::{
        deployment::v1::MemoryFit,
        model::v1::{ModelCompatibilityStatus, SizingScenarioUnsupportedReason},
    };

    const STEP_TOKENS: u64 = 1024;
    let catalog = repository_catalog();
    let mut checked = 0;
    let mut clamped = Vec::new();
    let mut nothing_fits = Vec::new();

    for (machine, gpu) in MachineDescription::simulated_choices()
        .into_iter()
        .flat_map(|choice| {
            let gpus = simulated_alone(choice.name).gpu_ids().count();
            (0..gpus).map(move |gpu| (choice.name, gpu))
        })
    {
        let (target, inventory) = simulated_target(machine, gpu);
        let targets = [target];
        for model in catalog.list_model_releases() {
            let models = [model];
            let read = |scenario: Option<&SizingScenario>| {
                profile_compatibility(&catalog, &models, &targets, scenario, &inventory)
            };
            for entry in read(None).entries {
                let label = format!(
                    "{} {} on {machine} GPU {gpu}",
                    models[0].model_id, entry.profile_id
                );
                if entry.status() != ModelCompatibilityStatus::Runs {
                    continue;
                }
                let (lowest, context_per_request) =
                    lowest_total_context(&catalog, &models[0], &entry.profile_id);
                let verdict = |total_context: u64| {
                    let scenario =
                        SizingScenario::new(Some(total_context), context_per_request, None)
                            .unwrap_or_else(|error| panic!("{label}: scenario: {error}"));
                    let response = read(Some(&scenario));
                    let sizing = response
                        .profiles
                        .iter()
                        .find(|sizing| sizing.profile_id == entry.profile_id)
                        .map(|sizing| sizing.unsupported_reason())
                        .unwrap_or_else(|| panic!("{label}: no sizing"));
                    let fit = response
                        .entries
                        .iter()
                        .find(|other| other.profile_id == entry.profile_id)
                        .unwrap_or_else(|| panic!("{label}: no entry"));
                    let reason = match sizing {
                        SizingScenarioUnsupportedReason::Unspecified => fit.unsupported_reason(),
                        reason => reason,
                    };
                    (fit.free_memory_fit(), fit.memory_fit(), reason)
                };
                let Some(largest) = entry.largest_total_context_tokens else {
                    let why = match verdict(lowest) {
                        // A configuration without sizing has no estimate to fit against.
                        (
                            MemoryFit::Unknown,
                            MemoryFit::Unknown,
                            SizingScenarioUnsupportedReason::Unspecified,
                        ) => continue,
                        (
                            MemoryFit::Exceeds,
                            MemoryFit::Exceeds,
                            SizingScenarioUnsupportedReason::Unspecified,
                        ) => "exceeds the total",
                        (
                            MemoryFit::Exceeds,
                            MemoryFit::Fits,
                            SizingScenarioUnsupportedReason::Unspecified,
                        ) => "exceeds free memory",
                        other => panic!(
                            "{label}: no largest fit, yet {other:?} at the lowest total of {lowest} tokens"
                        ),
                    };
                    nothing_fits.push(format!("{label}: {why} at {lowest} tokens"));
                    continue;
                };

                assert_eq!(
                    verdict(largest),
                    (
                        MemoryFit::Fits,
                        MemoryFit::Fits,
                        SizingScenarioUnsupportedReason::Unspecified
                    ),
                    "{label}: largest fit of {largest} tokens"
                );
                let step = largest_fit_step(&catalog, &models[0], &entry.profile_id, STEP_TOKENS);
                match verdict(largest + step) {
                    (on_free, _, SizingScenarioUnsupportedReason::Unspecified) => assert_eq!(
                        on_free,
                        MemoryFit::Exceeds,
                        "{label}: {largest} tokens leave room for {step} more"
                    ),
                    (_, _, reason) => {
                        clamped.push(format!("{label}: {largest} tokens, next {reason:?}"))
                    }
                }
                checked += 1;
            }
        }
    }

    println!("checked {checked} profile and machine pairs");
    println!("clamped by the engine range: {clamped:#?}");
    println!("nothing fits at idle: {nothing_fits:#?}");
    assert!(checked > 0, "no repository profile has a largest fit");
}

/// Every repository profile's context answers on each GPU target of each simulated hardware choice
/// hold to what launch does: the starting values and every answered bound launch, the largest fits
/// are whole 1024-token steps unless at their floor, overcommitted holds exactly when the total is
/// below the derived total, a context per request above its hard bound is rejected, and so is one
/// above a total the operator set. Every profile also launches in full GPU, leaving the context
/// values it isn't given to the engine, except a ninfer context per request, and rejects a total
/// context there.
#[test]
fn repository_context_answers_launch_and_round_on_every_simulated_choice() {
    use dotcore::testing::{estimate_on_target, profile_compatibility};
    use dotcore_node_hardware::MachineDescription;
    use dotcore_proto::dotcore::model::v1::{
        ByContextMemoryMode, ContextBoundReason, DeploymentMemoryMode,
        EstimateLocalModelResourcesResponse, FullGpuMemoryMode, LaunchRejection,
        LaunchRejectionReason, LocalModelDeploymentConfiguration, ModelCompatibilityStatus,
        deployment_memory_mode::Mode,
    };

    const STEP_TOKENS: u64 = 1024;
    let catalog = repository_catalog();
    let mut checked = 0;
    let mut overcommitted = 0;
    let mut full_gpu = 0;
    let mut required_full_gpu = std::collections::BTreeSet::new();

    for (machine, gpu) in MachineDescription::simulated_choices()
        .into_iter()
        .flat_map(|choice| {
            let gpus = simulated_alone(choice.name).gpu_ids().count();
            (0..gpus).map(move |gpu| (choice.name, gpu))
        })
    {
        let (target, inventory) = simulated_target(machine, gpu);
        let targets = [target.clone()];
        for model in catalog.list_model_releases() {
            let models = [model];
            for entry in
                profile_compatibility(&catalog, &models, &targets, None, &inventory).entries
            {
                if entry.status() != ModelCompatibilityStatus::Runs {
                    continue;
                }
                let label = format!(
                    "{} {} on {machine} GPU {gpu}",
                    models[0].model_id, entry.profile_id
                );
                let (floor, _) = lowest_total_context(&catalog, &models[0], &entry.profile_id);
                let estimate_in = |mode: Mode,
                                   values: &[(&str, u64)]|
                 -> Option<EstimateLocalModelResourcesResponse> {
                    estimate_on_target(
                        &catalog,
                        &models[0].model_id,
                        &entry.profile_id,
                        &LocalModelDeploymentConfiguration {
                            engine_parameter_values: Some(unsigned_values(values)),
                            memory_mode: Some(DeploymentMemoryMode { mode: Some(mode) }),
                            ..Default::default()
                        },
                        &target,
                        &inventory,
                    )
                    .ok()
                };
                let estimate = |values: &[(&str, u64)]| {
                    estimate_in(Mode::ByContext(ByContextMemoryMode {}), values)
                };
                let launches = |values: &[(&str, u64)], what: &str| {
                    let response = estimate(values)
                        .unwrap_or_else(|| panic!("{label}: {what} {values:?} doesn't resolve"));
                    assert_eq!(
                        response.hardware_class_estimates[0].launch_rejection, None,
                        "{label}: {what} {values:?}"
                    );
                    response
                };
                let rejects = |values: &[(&str, u64)]| {
                    estimate(values).is_none_or(|response| {
                        response.hardware_class_estimates[0]
                            .launch_rejection
                            .is_some()
                    })
                };

                // Largest fits are whole steps, unless at their floor.
                for fit in [
                    entry.largest_total_context_tokens,
                    entry.all_at_once_context_tokens_per_request,
                ]
                .into_iter()
                .flatten()
                {
                    assert!(
                        fit % STEP_TOKENS == 0 || fit <= floor,
                        "{label}: fit of {fit} tokens"
                    );
                }

                // Full GPU launches the defaults with no context value derived and keeps a
                // supplied context per request, from which only an engine splitting its total into
                // request shares derives that total; it rejects a total context.
                let full_gpu_values = |values: &[(&str, u64)]| {
                    let response = estimate_in(Mode::FullGpu(FullGpuMemoryMode {}), values)
                        .unwrap_or_else(|| panic!("{label}: full GPU {values:?} doesn't resolve"));
                    let estimate = &response.hardware_class_estimates[0];
                    assert_eq!(
                        estimate.launch_rejection, None,
                        "{label}: full GPU {values:?}"
                    );
                    let derived = estimate
                        .derived_engine_parameter_values
                        .clone()
                        .unwrap_or_default()
                        .values
                        .into_iter()
                        .filter_map(|value| match (value.parameter_id.as_str(), value.value) {
                            (
                                "total-context" | "context-per-request",
                                Some(dotcore_proto::dotcore::catalog::v1::parameter_value::Value::UnsignedInteger(tokens)),
                            ) => Some((value.parameter_id, tokens)),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    (derived, response.derived_total_context_tokens)
                };
                // ninfer and oMLX can't pick each request's context themselves, so their full GPU
                // launch needs one; every other engine launches the defaults with none.
                let needs_context_per_request = models[0]
                    .profiles
                    .iter()
                    .filter(|profile| profile.profile_id == entry.profile_id)
                    .flat_map(|profile| &profile.configuration_ids)
                    .filter_map(|id| {
                        models[0]
                            .configurations
                            .iter()
                            .find(|configuration| &configuration.configuration_id == id)
                    })
                    .find_map(|configuration| {
                        configuration
                            .engine_configuration
                            .as_ref()
                            .map(|engine| engine.engine_kind())
                            .filter(|kind| matches!(kind, EngineKind::Ninfer | EngineKind::Omlx))
                    });
                if let Some(engine_kind) = needs_context_per_request {
                    let rejection = estimate_in(Mode::FullGpu(FullGpuMemoryMode {}), &[])
                        .unwrap_or_else(|| panic!("{label}: full GPU preview doesn't resolve"))
                        .hardware_class_estimates[0]
                        .launch_rejection
                        .clone();
                    assert_eq!(
                        rejection,
                        Some(LaunchRejection {
                            parameter_id: "context-per-request".to_owned(),
                            reason: LaunchRejectionReason::Required as i32,
                            value: 0,
                            limit: 0,
                        }),
                        "{label}: full GPU without a context per request"
                    );
                    required_full_gpu.insert(engine_kind.as_str_name());
                } else {
                    assert_eq!(full_gpu_values(&[]).0, [], "{label}: full GPU");
                }
                let (derived, derived_total) = full_gpu_values(&[("context-per-request", floor)]);
                assert!(
                    derived.is_empty()
                        || derived_total
                            .is_some_and(|total| derived == [("total-context".to_owned(), total)]),
                    "{label}: full GPU with a context per request derives {derived:?}"
                );
                assert!(
                    estimate_in(
                        Mode::FullGpu(FullGpuMemoryMode {}),
                        &[("total-context", floor)]
                    )
                    .is_none(),
                    "{label}: full GPU takes a total context"
                );
                full_gpu += 1;

                // The starting values launch, and are overcommitted exactly when the total is
                // below their derived total. A start keeps the defaults' context per request
                // unless it is lowered, and sends it with the total, as a deployment does.
                let Some(starting_total) = entry.starting_total_context_tokens else {
                    continue;
                };
                let following =
                    estimate(&[]).unwrap_or_else(|| panic!("{label}: the defaults don't resolve"));
                let default_per_request = following.hardware_class_estimates[0]
                    .derived_engine_parameter_values
                    .as_ref()
                    .and_then(|values| {
                        values
                            .values
                            .iter()
                            .find(|value| value.parameter_id == "context-per-request")
                    })
                    .and_then(|value| match value.value {
                        Some(dotcore_proto::dotcore::catalog::v1::parameter_value::Value::UnsignedInteger(
                            tokens,
                        )) => Some(tokens),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("{label}: no default context per request"));
                let starting_per_request = entry
                    .starting_context_tokens_per_request
                    .unwrap_or(default_per_request);
                let started = launches(
                    &[
                        ("total-context", starting_total),
                        ("context-per-request", starting_per_request),
                    ],
                    "starting values",
                );
                let derived = started
                    .derived_total_context_tokens
                    .unwrap_or_else(|| panic!("{label}: no derived total"));
                assert_eq!(
                    started.overcommit.is_some(),
                    starting_total < derived,
                    "{label}: {starting_total} tokens against a derived {derived}"
                );
                assert_eq!(
                    entry.starting_overcommit, started.overcommit,
                    "{label}: the compatibility read's overcommit"
                );
                overcommitted += usize::from(started.overcommit.is_some());

                // With the total following, each answered bound launches, and a context per
                // request above a model or engine maximum doesn't.
                if let Some(bound) = following.total_context_bound.as_ref() {
                    launches(&[("total-context", bound.tokens)], "total context bound");
                }
                let bound = following
                    .context_per_request_bound
                    .as_ref()
                    .unwrap_or_else(|| panic!("{label}: no context per request bound"));
                launches(
                    &[("context-per-request", bound.tokens)],
                    "context per request bound",
                );
                assert!(
                    bound.tokens >= starting_per_request,
                    "{label}: a bound of {} tokens below the start's {starting_per_request}",
                    bound.tokens
                );
                if matches!(
                    bound.reason(),
                    ContextBoundReason::ModelMaximum | ContextBoundReason::EngineMaximum
                ) {
                    assert!(
                        rejects(&[("context-per-request", bound.tokens + 1)]),
                        "{label}: a context per request above its bound of {} tokens launches",
                        bound.tokens
                    );
                }

                // With the total set, a context per request above it is rejected rather than
                // bounded, since the console raises the total instead.
                assert!(
                    rejects(&[
                        ("total-context", starting_total),
                        ("context-per-request", starting_total + 1),
                    ]),
                    "{label}: a context per request above the total of {starting_total} launches"
                );
                checked += 1;
            }
        }
    }

    println!(
        "checked {checked} profile and machine pairs, {overcommitted} starting overcommitted, \
         {full_gpu} in full GPU"
    );
    assert!(checked > 0, "no repository profile has context answers");
    assert!(
        full_gpu >= checked,
        "a profile with context answers skipped full GPU"
    );
    assert!(overcommitted > 0, "no repository start is overcommitted");
    assert_eq!(
        required_full_gpu,
        ["ENGINE_KIND_NINFER", "ENGINE_KIND_OMLX"].into(),
        "engines whose profiles ran full GPU without a context per request"
    );
}

/// Every recommendation entry of the repository catalog runs on an idle machine of its list's
/// class: an entry with a minimum on one with exactly that minimum, an entry without one on the
/// smallest simulated machine of the class that can run it.
#[test]
fn repository_recommendation_entries_fit_idle_machines_of_their_class() {
    let failures = recommendation_entry_failures(&repository_catalog());

    assert_eq!(failures, Vec::<String>::new());
}

/// ninfer leads coding on each card of the GB202 chip it is built for, and is never
/// offered on another dedicated GPU, even one with more memory.
#[test]
fn repository_ninfer_leads_coding_on_gb202_cards_only() {
    use dotcore_proto::dotcore::catalog::v1::UseCase;

    let catalog = repository_catalog();
    let coding = |machine: &dotcore_node_hardware::MachineDescription| {
        IdleMachine::new(machine, Timing::test().node_control)
            .expect("idle simulated machine")
            .recommend(&catalog, &[UseCase::Coding])
            .into_iter()
            .flat_map(|recommendations| recommendations.rows)
            .map(|row| (row.model_id, row.profile_id))
            .collect::<Vec<_>>()
    };
    let ninfer = ("qwen3-8-27b".to_owned(), "ninfer-nvfp4".to_owned());

    for card in ["rtx-5090", "rtx-pro-6000"] {
        assert_eq!(
            coding(&simulated_alone(card)).first(),
            Some(&ninfer),
            "{card}"
        );
    }

    // An RTX 4090 given the RTX PRO 6000's memory gets no ninfer entry, so Inkling, which needs a
    // 32 GB card, leads its list.
    let machines = simulated_class_machines(&catalog);
    let rtx_4090 = machines
        .iter()
        .find(|machine| machine.choice == "rtx-4090")
        .expect("rtx-4090 machine");
    let large_4090 = rtx_4090.resized(Memory {
        system: None,
        device: Some(97_887 * 1024 * 1024),
    });
    assert_eq!(
        coding(&large_4090),
        [
            ("inkling-2-mini".to_owned(), "nvfp4".to_owned()),
            ("qwen3-8-27b".to_owned(), "q3-xl-q8-kv".to_owned()),
            ("gemma-4-12b-it-qat".to_owned(), "gpu".to_owned()),
            ("qwen3-5-4b".to_owned(), "q3-xl".to_owned()),
        ]
    );
}

/// A minimum set below what the entry needs fails with a message naming the list, use case and
/// entry, while the same lists with a sufficient minimum pass.
#[test]
fn recommendation_entry_checks_fail_on_a_minimum_set_too_low() {
    let lists = |minimum: &str| {
        format!(
            r#"hardwareClassId: "nvidia-dedicated"
useCases:
  - useCase: "USE_CASE_CODING"
    entries:
      - {{ modelId: "big", profileId: "q4", hardwareRequirements: {{ minimumMemoryBytesPerDevice: "{minimum}" }} }}
      - {{ modelId: "small", profileId: "q4" }}
"#
        )
    };
    let catalog_with = |minimum: &str| {
        let root = tempfile::tempdir().expect("catalog root");
        copy_directory(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/recommendation-catalog"),
            root.path(),
        );
        dotcore_catalog::test_support::write_recommendations(
            root.path(),
            "nvidia-dedicated",
            &lists(minimum),
        );
        Catalog::load_with_policy(
            root.path(),
            dotcore_catalog::OciArtifactPolicy::Development,
            dotcore::model::engine::declaration_validator(),
        )
        .expect("synthetic recommendation catalog")
    };

    assert_eq!(
        recommendation_entry_failures(&catalog_with("24000000000")),
        Vec::<String>::new()
    );
    assert_eq!(
        recommendation_entry_failures(&catalog_with("8000000000")),
        [
            "recommendations/nvidia-dedicated.yaml, USE_CASE_CODING, big/q4: \
             not recommended on idle simulated hardware rtx-4080, rtx-4090, rtx-5090, rtx-pro-6000 \
             resized to its minimum of 8000000000 bytes"
        ]
    );
}

/// Every repository profile resolves to one engine build per platform and hardware class: the
/// table of each profile's engine version and artifact on every target it runs on. It names no
/// engine release or package, so it stays the same when releases merge or move between engine
/// lines, and changes only when a build a profile resolves to does.
#[test]
fn repository_profiles_resolve_one_engine_build_per_platform_and_hardware_class() {
    let catalog = repository_catalog();
    let targets = resolution_table_targets();
    let mut table = std::collections::BTreeMap::new();

    for model in catalog.list_model_releases() {
        let model_id = CatalogModelId(model.model_id.clone());
        for profile in catalog.profiles_for_model(&model_id) {
            let (binding_id, defaults) = catalog
                .local_defaults_for(&model_id, &profile.profile_id)
                .expect("validated profile defaults");
            let deployment = LocalModelDeploymentConfiguration {
                model_artifact_binding_id: binding_id,
                engine_parameter_values: Some(defaults),
                ..Default::default()
            };
            for (target, inventory) in &targets {
                let Ok(local) = resolve_local_launch_with_placeholder_identity(
                    &catalog,
                    &model_id,
                    &profile.profile_id,
                    &deployment,
                    target,
                    inventory,
                ) else {
                    continue;
                };
                let engine = local.engine_artifact.expect("engine artifact");
                let platform = engine.platform.expect("matched platform");
                let key = format!(
                    "{}/{} {}/{} {}",
                    model.model_id,
                    profile.profile_id,
                    platform.operating_system,
                    platform.architecture,
                    local
                        .hardware_support
                        .expect("hardware support")
                        .hardware_class_id,
                );
                let build = format!(
                    "{} {}",
                    engine.engine_version,
                    engine.artifact.expect("artifact").artifact_id
                );
                // Targets of one platform and class resolve a profile to the same build.
                if let Some(other) = table.insert(key.clone(), build.clone()) {
                    assert_eq!(other, build, "{key}");
                }
            }
        }
    }

    let table = table
        .into_iter()
        .map(|(key, build)| format!("{key}: {build}"))
        .collect::<Vec<_>>();
    assert_eq!(table, RESOLUTION_TABLE);
}

/// Declared sizing equations resolve into the snapshot's estimates: accelerator memory grows
/// linearly with context and counts the prompt cache, and host memory follows its own equation.
#[test]
fn catalog_sizing_resolves_estimates_into_the_deployment_snapshot() {
    let catalog = synthetic_sizing_catalog();
    let model_id = CatalogModelId("fixture-model".to_owned());
    let (target, inventory) = target_capabilities(ExecutionPlatform::linux_amd64());
    let resolve = |parameters: &[(&str, u64)]| {
        let (binding_id, mut defaults) = catalog
            .local_defaults_for(&model_id, "balanced")
            .expect("profile defaults");
        // Resolution derives the context values the defaults leave out, so a given one is added.
        for (parameter_id, value) in parameters {
            defaults
                .values
                .retain(|default| default.parameter_id != *parameter_id);
            defaults.values.push(ParameterValue {
                parameter_id: (*parameter_id).to_owned(),
                value: Some(parameter_value::Value::UnsignedInteger(*value)),
            });
        }
        resolve_local_launch_with_placeholder_identity(
            &catalog,
            &model_id,
            "balanced",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: binding_id,
                engine_parameter_values: Some(defaults),
                ..Default::default()
            },
            &target,
            &inventory,
        )
        .expect("resolved profile")
        .sizing
        .expect("resolved sizing")
    };

    // base 1000 + 10 per total context token + prompt cache MiB; the fixture default cache is
    // 0 MiB.
    for (total_context, expected) in [(40_000, 401_000), (80_000, 801_000), (120_000, 1_201_000)] {
        assert_eq!(
            resolve(&[("total-context", total_context)]).accelerator_memory_bytes,
            Some(expected),
            "total context {total_context}"
        );
    }
    assert_eq!(
        resolve(&[("total-context", 40_000), ("prompt-cache-memory-mib", 2048)])
            .accelerator_memory_bytes,
        Some(401_000 + 2048 * 1_048_576)
    );
    // One MiB of host memory per parallel request.
    for requests in [1, 4] {
        assert_eq!(
            resolve(&[("parallel-requests", requests)]).host_memory_bytes,
            Some(requests * 1_048_576),
            "{requests} parallel requests"
        );
    }
}

/// Qwen3.8 IQ2_XS on Strata derives its default expert host memory, and its host memory estimate
/// is that budget, whatever value the deployment sets.
#[test]
fn repository_strata_host_memory_follows_the_expert_host_memory() {
    let catalog = repository_catalog();
    let selection = (
        "qwen3-8-flash-next",
        "strata-nvidia-cuda",
        "nvidia-gb202",
        "iq2-xs",
    );
    let context = [
        ("total-context", 32_768),
        ("context-per-request", 32_768),
        ("parallel-requests", 1),
    ];
    let derived = catalog
        .derive_local_parameters(
            selection.0,
            selection.1,
            selection.2,
            selection.3,
            &unsigned_values(&context),
            &[],
        )
        .expect("derived parameters");
    assert_eq!(
        derived,
        [
            ("expert-host-memory-mib".to_owned(), 29_988),
            ("expert-vram-mib".to_owned(), 18_432),
        ]
    );

    for host_mib in [29_988, 8_192, 0] {
        let mut values = context.to_vec();
        values.extend([
            ("expert-vram-mib", 18_432),
            ("expert-host-memory-mib", host_mib),
        ]);
        let estimates = catalog
            .evaluate_local_sizing_inputs(
                selection.0,
                selection.1,
                selection.2,
                selection.3,
                Some("iq2-xs"),
                &["draft-layer".to_owned()],
                &unsigned_values(&values),
                &[],
            )
            .expect("estimates");
        let host = estimates
            .iter()
            .find(|estimate| estimate.resource == "hostMemory")
            .map(|estimate| estimate.value);
        assert_eq!(host, Some(host_mib * 1_048_576), "{host_mib} MiB");
    }
}

/// A llama.cpp sizing equation counts each parallel request's own state once per request, so the
/// estimate moves by exactly that state per request added or removed.
#[test]
fn llama_cpp_request_state_scales_the_estimate_with_the_parallel_requests() {
    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    write_sizing_engine(&root);
    write_sizing_model_with(
        &root,
        r#"    sizing:
      bindingParameters: ["baseAccelBytes"]
      parameters:
        slotStateBytes: 1000
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseAccelBytes} + 10 * ${total-context} + ${parallel-requests} * ${slotStateBytes}"
"#,
        r#"        evidence: { level: FITTED }
        bindingSizing:
          - bindingId: "sized"
            parameters: { baseAccelBytes: 5000 }
          - bindingId: "second"
            parameters: { baseAccelBytes: 5000 }
"#,
        &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
    );
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        dotcore::model::engine::declaration_validator(),
    )
    .expect("parallel request sizing catalog");
    std::fs::remove_dir_all(root).expect("remove fixture catalog");
    let model_id = CatalogModelId("fixture-model".to_owned());
    let (target, inventory) = target_capabilities(ExecutionPlatform::linux_amd64());
    let estimate = |requests: u64| {
        resolve_local_launch(
            &catalog,
            &model_id,
            "balanced",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "sized".to_owned(),
                engine_parameter_values: Some(unsigned_values(&[
                    ("total-context", 30_000),
                    ("prompt-cache-memory-mib", 0),
                    ("parallel-requests", requests),
                ])),
                ..Default::default()
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("resolved parallel requests")
        .sizing
        .expect("resolved sizing")
        .accelerator_memory_bytes
        .expect("accelerator estimate")
    };

    // The default 4 requests keep the 4-request measurement: 5000 + 4 * 1000 + 10 * 30000.
    assert_eq!(estimate(4), 309_000);
    assert_eq!(estimate(8), 309_000 + 4 * 1000);
    assert_eq!(estimate(2), 309_000 - 2 * 1000);
}

#[tokio::test]
async fn catalog_service_lists_engine_releases_in_identity_order_without_changing_them() {
    let release = synthetic_engine_release();
    let mut later = release.clone();
    later.engine_release_id = "z-release".to_owned();
    let mut earlier = release;
    earlier.engine_release_id = "a-release".to_owned();
    let service = CatalogService::new(Arc::new(
        catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("later.yaml", later.clone())
            .engine_release("earlier.yaml", earlier.clone())
            .build()
            .expect("engine release catalog"),
    ));

    let response = CatalogServiceContract::list_engine_releases(
        &service,
        Request::new(ListEngineReleasesRequest {}),
    )
    .await
    .expect("engine release catalog response")
    .into_inner();

    assert_eq!(response.engine_releases, [earlier, later]);
}

#[tokio::test]
async fn catalog_service_lists_loaded_upstream_model_templates_without_changing_them() {
    let template = upstream_model_template();
    let service = CatalogService::new(Arc::new(
        catalog_builder()
            .upstream_model_template("template.yaml", template.clone())
            .build()
            .expect("upstream model template catalog"),
    ));

    let response = CatalogServiceContract::list_upstream_model_templates(
        &service,
        Request::new(ListUpstreamModelTemplatesRequest {}),
    )
    .await
    .expect("upstream model template catalog response")
    .into_inner();

    assert_eq!(response.upstream_model_templates, [template]);
}

#[test]
fn upstream_model_template_snapshots_remain_complete_after_catalog_removal() {
    let template = upstream_model_template();
    let catalog = catalog_builder()
        .upstream_model_template("template.yaml", template.clone())
        .build()
        .expect("upstream model template catalog");
    let first = resolve_upstream_snapshot(&catalog, &template.upstream_model_template_id)
        .expect("first independent upstream model template snapshot");
    let second = resolve_upstream_snapshot(&catalog, &template.upstream_model_template_id)
        .expect("second independent upstream model template snapshot");
    let removed_catalog = catalog_builder()
        .build()
        .expect("Catalog without the selected template");

    assert_eq!(first, second);
    assert!(
        resolve_upstream_snapshot(&removed_catalog, &template.upstream_model_template_id).is_none()
    );
    assert_eq!(first_upstream_model_template(&first), template);
    assert_eq!(first_upstream_model_template(&second), template);

    let retained_template = first_upstream_model_template(&first);
    let catalog_from_retained_template = catalog_builder()
        .upstream_model_template("retained-template.yaml", retained_template)
        .build()
        .expect("retained embedded template remains a valid catalog declaration");
    assert_eq!(
        resolve_upstream_snapshot(
            &catalog_from_retained_template,
            &template.upstream_model_template_id,
        )
        .expect("retained template remains usable independently"),
        first
    );
}

#[tokio::test]
async fn catalog_lists_a_valid_intelligence_score_and_loads_models_without_one() {
    let score = IntelligenceScore { overall: 34.0 };
    let mut scored = synthetic_model();
    scored.intelligence = Some(score);
    let mut unscored = synthetic_model();
    unscored.model_id = "unscored-model".to_owned();
    let service = CatalogService::new(Arc::new(
        catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("scored.yaml", scored)
            .model("unscored.yaml", unscored)
            .build()
            .expect("Catalog with and without a score"),
    ));

    let models = CatalogServiceContract::list_models(&service, Request::new(ListModelsRequest {}))
        .await
        .expect("model catalog response")
        .into_inner()
        .models;

    let by_id = |id: &str| {
        models
            .iter()
            .find(|model| model.model_id == id)
            .unwrap_or_else(|| panic!("{id} must be listed"))
    };
    assert_eq!(by_id("fixture-model").intelligence, Some(score));
    assert_eq!(by_id("unscored-model").intelligence, None);
}

#[test]
fn catalog_rejects_invalid_intelligence_scores() {
    let cases = [
        (
            f64::NAN,
            "intelligence score NaN must be finite and within 0 to 100",
        ),
        (
            -0.5,
            "intelligence score -0.5 must be finite and within 0 to 100",
        ),
        (
            100.5,
            "intelligence score 100.5 must be finite and within 0 to 100",
        ),
    ];

    for (overall, expected) in cases {
        let mut model = synthetic_model();
        model.intelligence = Some(IntelligenceScore { overall });
        let error = catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("model.yaml", model)
            .build()
            .expect_err(expected)
            .to_string();
        assert!(error.contains(expected), "{overall}: {error}");
    }
}

#[test]
fn catalog_accepts_intelligence_score_bounds() {
    for overall in [0.0, 100.0] {
        let mut model = synthetic_model();
        model.intelligence = Some(IntelligenceScore { overall });
        catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("model.yaml", model)
            .build()
            .unwrap_or_else(|error| panic!("score {overall} must load: {error}"));
    }
}

#[test]
fn catalog_rejects_a_model_without_a_maximum_context() {
    let mut model = synthetic_model();
    model.maximum_context_tokens = 0;

    let error = catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", model)
        .build()
        .expect_err("model without a maximum context")
        .to_string();

    assert!(
        error.contains("model \"fixture-model\" requires a positive maximum context"),
        "unexpected validation error: {error}"
    );
}

#[test]
fn catalog_rejects_a_configuration_maximum_context_above_the_model_maximum() {
    let load = |maximum_context_tokens| {
        let mut model = synthetic_model();
        model.configurations[0].maximum_context_tokens = Some(maximum_context_tokens);
        catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("model.yaml", model)
            .build()
    };

    let error = load(262_145)
        .expect_err("configuration maximum above the model maximum")
        .to_string();
    assert!(
        error.contains(
            "configuration \"local\" maximum context of 262145 tokens is above the model's maximum context of 262144 tokens; a configuration may only lower it"
        ),
        "unexpected validation error: {error}"
    );
    let error = load(0).expect_err("zero configuration maximum").to_string();
    assert!(
        error.contains(
            "configuration \"local\" maximum context of 0 tokens is below the context per request of at least 512 tokens its engine release accepts"
        ),
        "unexpected validation error: {error}"
    );
    load(262_144).expect("configuration maximum at the model maximum");
    load(131_072).expect("configuration maximum below the model maximum");
}

#[tokio::test]
async fn catalog_lists_a_valid_license_and_loads_models_without_one() {
    let license = License {
        id: "Apache-2.0".to_owned(),
        terms_url: "https://www.apache.org/licenses/LICENSE-2.0".to_owned(),
    };
    let mut licensed = synthetic_model();
    licensed.license = Some(license.clone());
    let mut unlicensed = synthetic_model();
    unlicensed.model_id = "unlicensed-model".to_owned();
    let service = CatalogService::new(Arc::new(
        catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("licensed.yaml", licensed)
            .model("unlicensed.yaml", unlicensed)
            .build()
            .expect("Catalog with and without a licence"),
    ));

    let models = CatalogServiceContract::list_models(&service, Request::new(ListModelsRequest {}))
        .await
        .expect("model catalog response")
        .into_inner()
        .models;

    let by_id = |id: &str| {
        models
            .iter()
            .find(|model| model.model_id == id)
            .unwrap_or_else(|| panic!("{id} must be listed"))
    };
    assert_eq!(by_id("fixture-model").license, Some(license));
    assert_eq!(by_id("unlicensed-model").license, None);
}

#[test]
fn catalog_rejects_invalid_licenses() {
    let identifier = "an SPDX-style identifier (letters and digits separated by single '.', '-' or '+') or \"custom\"";
    let cases = [
        ("", "", format!("model \"fixture-model\" license id \"\" must be {identifier}")),
        (
            "Apache 2.0",
            "",
            format!("model \"fixture-model\" license id \"Apache 2.0\" must be {identifier}"),
        ),
        (
            "MIT OR Apache-2.0",
            "",
            format!("model \"fixture-model\" license id \"MIT OR Apache-2.0\" must be {identifier}"),
        ),
        (
            "Apache--2.0",
            "",
            format!("model \"fixture-model\" license id \"Apache--2.0\" must be {identifier}"),
        ),
        (
            "MIT-",
            "",
            format!("model \"fixture-model\" license id \"MIT-\" must be {identifier}"),
        ),
        (
            "Custom",
            "https://example.test/terms",
            "model \"fixture-model\" license id \"Custom\" must be spelled \"custom\" in lowercase"
                .to_owned(),
        ),
        (
            "CUSTOM",
            "https://example.test/terms",
            "model \"fixture-model\" license id \"CUSTOM\" must be spelled \"custom\" in lowercase"
                .to_owned(),
        ),
        (
            "custom",
            "",
            "model \"fixture-model\" license id \"custom\" requires a terms URL".to_owned(),
        ),
        (
            "LicenseRef-OpenMDW-1.1",
            "",
            "model \"fixture-model\" license id \"LicenseRef-OpenMDW-1.1\" requires a terms URL"
                .to_owned(),
        ),
        (
            "MIT",
            "https://",
            "model \"fixture-model\" license terms URL \"https://\" must be an http(s) URL with a host"
                .to_owned(),
        ),
        (
            "MIT",
            "ftp://example.test/mit",
            "model \"fixture-model\" license terms URL \"ftp://example.test/mit\" must be an http(s) URL with a host"
                .to_owned(),
        ),
        (
            "MIT",
            "example.test/mit",
            "model \"fixture-model\" license terms URL \"example.test/mit\" must be an http(s) URL with a host"
                .to_owned(),
        ),
    ];

    for (id, terms_url, expected) in cases {
        let mut model = synthetic_model();
        model.license = Some(License {
            id: id.to_owned(),
            terms_url: terms_url.to_owned(),
        });
        let error = catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("model.yaml", model)
            .build()
            .expect_err(&expected)
            .to_string();
        assert!(error.contains(&expected), "{id} {terms_url}: {error}");
    }
}

#[test]
fn catalog_accepts_valid_licenses() {
    let cases = [
        ("Apache-2.0", ""),
        ("MIT", "http://example.test/mit"),
        ("BSD-3-Clause", ""),
        ("LicenseRef-OpenMDW-1.1", "https://openmdw.ai/license"),
        ("custom", "https://example.test/terms"),
    ];

    for (id, terms_url) in cases {
        let mut model = synthetic_model();
        model.license = Some(License {
            id: id.to_owned(),
            terms_url: terms_url.to_owned(),
        });
        catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("model.yaml", model)
            .build()
            .unwrap_or_else(|error| panic!("licence {id} {terms_url} must load: {error}"));
    }
}

#[test]
fn catalog_preserves_profile_presentation() {
    let mut model = synthetic_model();
    model.profiles[0].display_name = "Balanced".to_owned();
    model.profiles[0].description = "Balances quality and resource use.".to_owned();
    let catalog = catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", model)
        .build()
        .expect("Catalog with profile presentation");

    let models = catalog.list_model_releases();
    let profile = &models[0].profiles[0];
    assert_eq!(profile.display_name, "Balanced");
    assert_eq!(profile.description, "Balances quality and resource use.");
}

#[test]
fn catalog_accepts_omitted_profile_presentation() {
    let mut model = synthetic_model();
    model.profiles[0].display_name.clear();
    model.profiles[0].description.clear();

    catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", model)
        .build()
        .expect("Catalog accepts omitted profile presentation");
}

#[test]
fn catalog_accepts_multi_platform_artifacts_and_non_overlapping_approved_alternatives() {
    let mut release = synthetic_engine_release();
    let mut amd64 = release.artifacts[0].clone();
    amd64.artifact_id = "linux-amd64".to_owned();
    amd64.selectors = vec![nvidia_selector("linux", "amd64", None)];
    let mut unapproved = amd64.clone();
    unapproved.artifact_id = "unapproved-amd64".to_owned();
    let mut arm64 = release.artifacts[0].clone();
    arm64.artifact_id = "linux-arm64".to_owned();
    arm64.selectors = vec![nvidia_selector("linux", "arm64", None)];
    release.artifacts = vec![amd64, arm64, unapproved];

    let mut model = synthetic_model();
    model.configurations[0].engine_artifacts = vec![
        EngineArtifactReference {
            engine_release_id: "fixture-engine".to_owned(),
            engine_artifact_id: "linux-amd64".to_owned(),
        },
        EngineArtifactReference {
            engine_release_id: "fixture-engine".to_owned(),
            engine_artifact_id: "linux-arm64".to_owned(),
        },
    ];

    catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", release)
        .model("model.yaml", model)
        .build()
        .expect("non-overlapping approved artifact alternatives");

    catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", synthetic_model())
        .build()
        .expect("one approved multi-platform artifact");
}

#[test]
fn catalog_rejects_invalid_platform_driver_and_approved_artifact_sets() {
    let mut cases = Vec::new();

    for (label, selectors, expected) in [
        (
            "missing selectors",
            Vec::new(),
            "requires at least one selector",
        ),
        (
            "duplicate platforms",
            vec![
                nvidia_selector("linux", "amd64", None),
                nvidia_selector("linux", "amd64", None),
            ],
            "each platform may appear in only one selector",
        ),
        (
            "unsupported architecture",
            vec![nvidia_selector("linux", "any", None)],
            "support only linux/amd64 or linux/arm64",
        ),
        (
            "unsupported variant",
            vec![nvidia_selector("linux", "arm64", Some("v8"))],
            "support only linux/amd64 or linux/arm64",
        ),
        (
            "darwin OCI platform",
            vec![apple_selector()],
            "support only linux/amd64 or linux/arm64",
        ),
        (
            "apple on linux",
            vec![Selector {
                accelerators: vec!["apple".to_owned()],
                minimum_nvidia_driver_major_version: 0,
                ..nvidia_selector("linux", "arm64", None)
            }],
            "apple requires the darwin/arm64 platform",
        ),
        (
            "unknown accelerator",
            vec![Selector {
                accelerators: vec!["amd".to_owned()],
                ..nvidia_selector("linux", "amd64", None)
            }],
            "accelerators must be nvidia or apple",
        ),
        (
            "invalid driver minimum",
            vec![Selector {
                minimum_nvidia_driver_major_version: 0,
                ..nvidia_selector("linux", "amd64", None)
            }],
            "nvidia requires a minimum NVIDIA driver major version",
        ),
    ] {
        let mut release = synthetic_engine_release();
        release.artifacts[0].selectors = selectors;
        cases.push((label, release, synthetic_model(), expected));
    }

    let mut empty = synthetic_model();
    empty.configurations[0].engine_artifacts.clear();
    cases.push((
        "empty approved set",
        synthetic_engine_release(),
        empty,
        "requires at least one approved",
    ));

    let mut duplicate = synthetic_model();
    let duplicate_reference = duplicate.configurations[0].engine_artifacts[0].clone();
    duplicate.configurations[0]
        .engine_artifacts
        .push(duplicate_reference);
    cases.push((
        "duplicate artifact id",
        synthetic_engine_release(),
        duplicate,
        "invalid or duplicate approved",
    ));

    let mut invalid = synthetic_model();
    invalid.configurations[0].engine_artifacts[0]
        .engine_artifact_id
        .clear();
    cases.push((
        "empty artifact id",
        synthetic_engine_release(),
        invalid,
        "invalid or duplicate approved",
    ));

    let mut unknown = synthetic_model();
    unknown.configurations[0].engine_artifacts[0].engine_artifact_id = "missing".to_owned();
    cases.push((
        "unknown artifact id",
        synthetic_engine_release(),
        unknown,
        "references a missing engine artifact",
    ));

    let mut missing_release = synthetic_model();
    missing_release.configurations[0]
        .engine_artifacts
        .push(EngineArtifactReference {
            engine_release_id: "another-release".to_owned(),
            engine_artifact_id: "linux-amd64".to_owned(),
        });
    cases.push((
        "missing engine release",
        synthetic_engine_release(),
        missing_release,
        "configuration \"local\" references a missing engine release \"another-release\"",
    ));

    let mut overlapping_release = synthetic_engine_release();
    let mut overlapping_artifact = overlapping_release.artifacts[0].clone();
    overlapping_artifact.artifact_id = "overlap".to_owned();
    overlapping_release.artifacts.push(overlapping_artifact);
    let mut overlapping_model = synthetic_model();
    overlapping_model.configurations[0]
        .engine_artifacts
        .push(EngineArtifactReference {
            engine_release_id: "fixture-engine".to_owned(),
            engine_artifact_id: "overlap".to_owned(),
        });
    cases.push((
        "overlapping artifact selectors",
        overlapping_release,
        overlapping_model,
        "configuration \"local\" approves engine artifacts \"linux-amd64\" and \"overlap\" whose selectors can match the same target",
    ));

    for (label, release, model, expected) in cases {
        let error = catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", release)
            .model("model.yaml", model)
            .build()
            .expect_err(label)
            .to_string();
        assert!(error.contains(expected), "{label}: {error}");
    }
}

#[test]
fn catalog_validates_nix_artifacts_and_rejects_invalid_flake_references() {
    let catalog = macos_catalog(synthetic_macos_engine_release());
    let release = catalog
        .list_engine_releases()
        .into_iter()
        .find(|release| release.engine_release_id == "fixture-engine-macos")
        .expect("Nix engine release");
    assert!(matches!(
        release.artifacts[0].kind.as_ref(),
        Some(EngineArtifactKind::Nix(nix)) if nix.flake == "self"
    ));

    for (label, flake, expected) in [
        (
            "unlocked github",
            "github:dotcoreai/dotcore",
            "Nix GitHub flake reference must pin a revision",
        ),
        (
            "branch revision",
            "github:dotcoreai/dotcore/main",
            "revision must be 40 lowercase hexadecimal characters",
        ),
        (
            "path reference",
            "path:/src/dotcore",
            "must be a locked github:<owner>/<repository>/<revision> or self reference",
        ),
        (
            "absolute path",
            "/src/dotcore",
            "must be a locked github:<owner>/<repository>/<revision> or self reference",
        ),
        (
            "subdirectory flake",
            "self?dir=engines/fixture",
            "must not carry query parameters or a fragment",
        ),
    ] {
        let mut release = synthetic_macos_engine_release();
        nix_artifact_mut(&mut release).flake = flake.to_owned();
        let error = try_macos_catalog(release).expect_err(label).to_string();
        assert!(
            error.contains("engine artifact \"metal\" has an invalid Nix artifact")
                && error.contains(expected),
            "{label}: {error}"
        );
    }

    let mut precomputed_self = synthetic_macos_engine_release();
    nix_artifact_mut(&mut precomputed_self).store_paths = vec![darwin_store_path()];
    let mut linux_nvidia = synthetic_macos_engine_release();
    linux_nvidia.artifacts[0].selectors = vec![nvidia_selector("linux", "arm64", Some("v8"))];
    let mut without_executable = synthetic_macos_engine_release();
    nix_artifact_mut(&mut without_executable).provides = None;
    let mut locked_without_store_paths = synthetic_macos_engine_release();
    nix_artifact_mut(&mut locked_without_store_paths).flake = LOCKED_FLAKE.to_owned();
    let mut locked_missing_a_system = synthetic_macos_engine_release();
    let nix = nix_artifact_mut(&mut locked_missing_a_system);
    nix.flake = LOCKED_FLAKE.to_owned();
    nix.store_paths = vec![darwin_store_path()];
    locked_missing_a_system.artifacts[0]
        .selectors
        .push(nvidia_selector("linux", "arm64", None));
    for (label, release, expected) in [
        (
            "precomputed self",
            precomputed_self,
            "store paths require a locked flake reference",
        ),
        (
            "missing executable",
            without_executable,
            "must name what its package provides",
        ),
        (
            "locked without store paths",
            locked_without_store_paths,
            "aarch64-darwin has none",
        ),
        (
            "locked missing a system",
            locked_missing_a_system,
            "aarch64-linux has none",
        ),
        (
            "platform variant",
            linux_nvidia,
            "Nix artifacts support only linux/amd64, linux/arm64, or darwin/arm64",
        ),
    ] {
        let error = try_macos_catalog(release).expect_err(label).to_string();
        assert!(error.contains(expected), "{label}: {error}");
    }
}

#[test]
fn site_catalog_accepts_a_locked_revision_of_another_repository() {
    const OTHER_FLAKE: &str = "github:example/engines/0123456789abcdef0123456789abcdef01234567";
    let site_root = temporary_catalog_root();
    create_empty_catalog_source(&site_root);
    let mut release = synthetic_macos_engine_release();
    let nix = nix_artifact_mut(&mut release);
    nix.flake = OTHER_FLAKE.to_owned();
    nix.store_paths = vec![darwin_store_path()];
    std::fs::write(
        site_root.join("engines/fixture-engine-macos.yaml"),
        dotcore_proto::yaml::to_string(&release).expect("site engine release"),
    )
    .expect("write site engine release");

    let catalog = Catalog::load_sources_with_policy(
        &repository_catalog_root(),
        &site_root,
        dotcore_catalog::OciArtifactPolicy::Development,
        dotcore::model::engine::declaration_validator(),
    );
    std::fs::remove_dir_all(site_root).expect("remove site catalog");

    let release = catalog
        .expect("site catalog")
        .list_engine_releases()
        .into_iter()
        .find(|release| release.engine_release_id == "fixture-engine-macos")
        .expect("site engine release");
    assert!(matches!(
        release.artifacts[0].kind.as_ref(),
        Some(EngineArtifactKind::Nix(nix))
            if nix.flake == OTHER_FLAKE && nix.store_paths == [darwin_store_path()]
    ));
}

#[test]
fn two_releases_of_one_engine_kind_validate_together_and_each_configuration_resolves_its_own() {
    let catalog = macos_catalog(synthetic_macos_engine_release());
    let model_id = CatalogModelId("fixture-model".to_owned());
    let releases = catalog.list_engine_releases();
    assert_eq!(
        releases
            .iter()
            .map(|release| (release.engine_release_id.as_str(), release.engine_kind))
            .collect::<Vec<_>>(),
        [
            ("fixture-engine", EngineKind::LlamaCpp as i32),
            ("fixture-engine-macos", EngineKind::LlamaCpp as i32),
        ]
    );
    let (linux, linux_inventory) = target_capabilities(ExecutionPlatform::linux_arm64());
    let (darwin, darwin_inventory) = target_capabilities(ExecutionPlatform::darwin_arm64());

    let linux_local = resolve_local_launch_with_placeholder_identity(
        &catalog,
        &model_id,
        "balanced",
        &default_configuration(&catalog, "balanced"),
        &linux,
        &linux_inventory,
    )
    .expect("Linux profile on a Linux Docker target");
    let darwin_local = resolve_local_launch_with_placeholder_identity(
        &catalog,
        &model_id,
        "metal",
        &default_configuration(&catalog, "metal"),
        &darwin,
        &darwin_inventory,
    )
    .expect("macOS profile on a darwin target");

    let engine = |local: &ResolvedLocalModelDeploymentSnapshot| {
        let engine = local.engine_artifact.clone().expect("engine artifact");
        (
            engine.engine_release_id,
            engine.artifact.expect("artifact").artifact_id,
            local.engine_parameter_schema_id.clone(),
        )
    };
    assert_eq!(
        engine(&linux_local),
        (
            "fixture-engine".to_owned(),
            "linux-amd64".to_owned(),
            "fixture-shared".to_owned()
        )
    );
    assert_eq!(
        engine(&darwin_local),
        (
            "fixture-engine-macos".to_owned(),
            "metal".to_owned(),
            "fixture-shared".to_owned()
        )
    );
    for (profile_id, target, inventory) in [
        ("balanced", &darwin, &darwin_inventory),
        ("metal", &linux, &linux_inventory),
    ] {
        assert!(
            matches!(
                select_engine_artifact(
                    &catalog,
                    &model_id,
                    profile_id,
                    &default_configuration(&catalog, profile_id),
                    target,
                    inventory
                ),
                Err(ModelLaunchResolutionError::EngineArtifactSelection(_))
            ),
            "{profile_id} must not resolve on the other release's platform"
        );
    }
}

#[test]
fn one_configuration_approving_two_releases_pins_the_selected_artifacts_own_release() {
    let mut model = synthetic_model();
    let configuration = &mut model.configurations[0];
    configuration
        .engine_artifacts
        .push(EngineArtifactReference {
            engine_release_id: "fixture-engine-macos".to_owned(),
            engine_artifact_id: "metal".to_owned(),
        });
    configuration.hardware_support.push(HardwareSupport {
        hardware_class_id: "apple".to_owned(),
        hardware_requirements: None,
    });
    let catalog = catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .engine_release("engine-macos.yaml", synthetic_macos_engine_release())
        .model("model.yaml", model)
        .build()
        .expect("one configuration approving both releases");
    let model_id = CatalogModelId("fixture-model".to_owned());
    let (linux, linux_inventory) = target_capabilities(ExecutionPlatform::linux_amd64());
    let (native, native_inventory) = macos_native_target_capabilities();

    let resolved =
        [(&linux, &linux_inventory), (&native, &native_inventory)].map(|(target, inventory)| {
            let local = resolve_local_launch_with_placeholder_identity(
                &catalog,
                &model_id,
                "balanced",
                &default_configuration(&catalog, "balanced"),
                target,
                inventory,
            )
            .expect("profile resolves on the target");
            let engine = local.engine_artifact.expect("engine artifact");
            (
                engine.engine_release_id,
                engine.engine_version,
                engine.artifact.expect("artifact").artifact_id,
                local.engine_parameter_schema_id,
                local
                    .hardware_support
                    .expect("hardware support")
                    .hardware_class_id,
            )
        });

    assert_eq!(
        resolved,
        [
            (
                "fixture-engine".to_owned(),
                "fixture".to_owned(),
                "linux-amd64".to_owned(),
                "fixture-shared".to_owned(),
                "nvidia".to_owned(),
            ),
            (
                "fixture-engine-macos".to_owned(),
                "fixture-macos".to_owned(),
                "metal".to_owned(),
                "fixture-shared".to_owned(),
                "apple".to_owned(),
            ),
        ]
    );
}

#[test]
fn locked_nix_deployment_retains_its_catalog_store_paths_for_the_hosting_node_across_catalog_edits()
{
    const EDITED_STORE_PATH: &str = "/nix/store/00000000000000000000000000000003-edited";
    let model_id = CatalogModelId("fixture-model".to_owned());
    let (darwin, inventory) = target_capabilities(ExecutionPlatform::darwin_arm64());
    let precomputed = |flake: &str, store_path: &str| {
        let mut release = synthetic_macos_engine_release();
        let nix = nix_artifact_mut(&mut release);
        nix.flake = flake.to_owned();
        nix.store_paths = vec![NixSystemStorePath {
            store_path: store_path.to_owned(),
            ..darwin_store_path()
        }];
        macos_catalog(release)
    };
    let resolve = |catalog: &Catalog, identity: Option<&EngineLaunchIdentity>| {
        resolve_local_launch(
            catalog,
            &model_id,
            "metal",
            &default_configuration(catalog, "metal"),
            &darwin,
            &inventory,
            identity,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
    };

    let catalog = precomputed(LOCKED_FLAKE, PLACEHOLDER_STORE_PATH);
    assert_eq!(
        select_engine_artifact(
            &catalog,
            &model_id,
            "metal",
            &default_configuration(&catalog, "metal"),
            &darwin,
            &inventory
        )
        .expect("selection"),
        EngineArtifactSelection::Nix(dotcore::model::resolution::NixEngineSelection {
            flake: LOCKED_FLAKE.to_owned(),
            package: "engines.llama-cpp.native".to_owned(),
        })
    );
    let local = resolve(&catalog, None).expect("precomputed locked snapshot");
    let engine = local.engine_artifact.as_ref().expect("engine artifact");
    assert_eq!(
        (
            engine.preparation_policy(),
            engine.launch_identity.as_str(),
            retained_store_paths(engine),
        ),
        (
            ArtifactPreparationPolicy::ImmutableRemote,
            "",
            vec![NixSystemStorePath {
                store_path: PLACEHOLDER_STORE_PATH.to_owned(),
                ..darwin_store_path()
            }],
        )
    );

    // The hosting node pins its own system's catalog store path; every launch applies it.
    let mut pinned = local.clone();
    pinned
        .engine_artifact
        .as_mut()
        .expect("engine artifact")
        .launch_identity = PLACEHOLDER_STORE_PATH.to_owned();
    let snapshot = ModelDeploymentSnapshot {
        source: Some(ModelDeploymentSnapshotSource::Local(pinned)),
    };
    let retained = retained_nix_engine(&snapshot);
    assert_eq!(
        retained,
        (
            ArtifactPreparationPolicy::ImmutableRemote,
            PLACEHOLDER_STORE_PATH.to_owned(),
            ResolvedEngineSource::Nix {
                flake: LOCKED_FLAKE.to_owned(),
                package: "engines.llama-cpp.native".to_owned(),
                executable: "fixture-server".to_owned(),
            },
            ("darwin".to_owned(), "arm64".to_owned()),
        )
    );

    // A later catalog edit selects a new revision for new deployments only.
    let edited_flake = LOCKED_FLAKE.replace("0123456789", "abcdef0123");
    let edited = precomputed(&edited_flake, EDITED_STORE_PATH);
    let edited_local = resolve(&edited, None).expect("edited catalog snapshot");
    assert_eq!(
        retained_store_paths(
            edited_local
                .engine_artifact
                .as_ref()
                .expect("engine artifact")
        ),
        [NixSystemStorePath {
            store_path: EDITED_STORE_PATH.to_owned(),
            ..darwin_store_path()
        }]
    );
    assert_eq!(retained_nix_engine(&snapshot), retained);

    // A pin outside the retained store paths never launches.
    let mut foreign = snapshot.clone();
    let Some(ModelDeploymentSnapshotSource::Local(local)) = foreign.source.as_mut() else {
        unreachable!("local snapshot");
    };
    local
        .engine_artifact
        .as_mut()
        .expect("engine artifact")
        .launch_identity = EDITED_STORE_PATH.to_owned();
    assert!(ResolvedModelLaunch::from_snapshot(&foreign).is_err());

    assert!(matches!(
        resolve(&catalog, Some(&placeholder_image_identity(LOCKED_FLAKE))),
        Err(ModelLaunchResolutionError::EngineIdentityUnexpected { reference })
            if reference == LOCKED_FLAKE
    ));
}

#[test]
fn development_source_nix_deployment_leaves_its_store_path_for_the_hosting_node() {
    let catalog = macos_catalog(synthetic_macos_engine_release());
    let model_id = CatalogModelId("fixture-model".to_owned());
    let (darwin, inventory) = target_capabilities(ExecutionPlatform::darwin_arm64());
    let resolve = |identity: Option<&EngineLaunchIdentity>| {
        resolve_local_launch(
            &catalog,
            &model_id,
            "metal",
            &default_configuration(&catalog, "metal"),
            &darwin,
            &inventory,
            identity,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
    };

    let local = resolve(None).expect("development-source snapshot");
    let engine = local.engine_artifact.clone().expect("engine artifact");
    assert_eq!(
        (
            engine.preparation_policy(),
            engine.launch_identity.as_str(),
            engine.artifact.and_then(|artifact| artifact.kind),
        ),
        (
            ArtifactPreparationPolicy::DevelopmentSource,
            "",
            Some(EngineArtifactKind::Nix(
                dotcore_proto::dotcore::catalog::v1::NixArtifact {
                    flake: "self".to_owned(),
                    package: Some("engines.llama-cpp.native".to_owned()),
                    provides: Some(
                        dotcore_proto::dotcore::catalog::v1::nix_artifact::Provides::Executable(
                            "fixture-server".to_owned()
                        )
                    ),
                    store_paths: Vec::new(),
                }
            )),
        )
    );
    // Until the hosting SiteNode's pin is applied, the snapshot never launches.
    assert!(
        ResolvedModelLaunch::from_snapshot(&ModelDeploymentSnapshot {
            source: Some(ModelDeploymentSnapshotSource::Local(local)),
        })
        .is_err()
    );
    assert!(matches!(
        resolve(Some(&placeholder_image_identity("self"))),
        Err(ModelLaunchResolutionError::EngineIdentityUnexpected { reference })
            if reference == "self"
    ));
}

#[test]
fn catalog_resolves_hardware_support_against_the_shared_classes() {
    let build = |hardware_class_id: &str| {
        let mut model = synthetic_model();
        model.configurations[0].hardware_support = vec![HardwareSupport {
            hardware_class_id: hardware_class_id.to_owned(),
            hardware_requirements: None,
        }];
        catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("model.yaml", model)
            .build()
            .map(|_| ())
            .map_err(|error| error.to_string())
    };

    assert_eq!(build("nvidia"), Ok(()));
    assert_eq!(
        build("apple"),
        Err(
            "Catalog diagnostics: model.yaml: model \"fixture-model\" configuration \"local\" approves engine artifact \"linux-amd64\", which no supported hardware class [\"apple\"] describes\nmodel.yaml: model \"fixture-model\" configuration \"local\" supports hardware class \"apple\", which no approved engine artifact [\"linux-amd64\"] can run on"
                .to_owned()
        )
    );
    assert_eq!(
        build("tpu"),
        Err(
            "Catalog diagnostics: model.yaml: model \"fixture-model\" configuration \"local\" references unknown hardware class \"tpu\""
                .to_owned()
        )
    );
}

#[test]
fn catalog_accepts_a_model_artifact_with_an_omitted_digest() {
    let mut model = synthetic_model();
    let source = model.artifacts[0]
        .source
        .as_mut()
        .expect("Hugging Face source");
    let HuggingFaceContent::File(file) = source.content.as_mut().expect("source content") else {
        panic!("file source");
    };
    file.provenance_digest.clear();

    catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", model)
        .build()
        .expect("Catalog accepts an omitted artifact digest");
}

#[test]
fn catalog_rejects_unsafe_or_ambiguous_hugging_face_sources() {
    let invalid_manifests = [
        Vec::new(),
        vec![snapshot_file("../weights.safetensors", '2')],
        vec![snapshot_file("nested\\weights.safetensors", '2')],
        vec![snapshot_file("bad\npath", '2')],
        vec![
            snapshot_file("config.json", '2'),
            snapshot_file("config.json", '3'),
        ],
        vec![
            snapshot_file("tokenizer", '2'),
            snapshot_file("tokenizer/config.json", '3'),
        ],
    ];

    for files in invalid_manifests {
        let mut model = synthetic_model();
        model.artifacts[0]
            .source
            .as_mut()
            .expect("Hugging Face source")
            .content = Some(HuggingFaceContent::Snapshot(HuggingFaceSnapshotArtifact {
            files,
        }));

        let error = catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("model.yaml", model)
            .build()
            .expect_err("invalid Hugging Face snapshot source")
            .to_string();

        assert!(
            error.contains("model artifact \"weights\" is invalid"),
            "unexpected validation error: {error}"
        );
    }

    let mut missing_content = synthetic_model();
    missing_content.artifacts[0]
        .source
        .as_mut()
        .expect("Hugging Face source")
        .content = None;
    let error = catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", missing_content)
        .build()
        .expect_err("missing Hugging Face source content")
        .to_string();
    assert!(
        error.contains("model artifact \"weights\" is invalid"),
        "unexpected validation error: {error}"
    );
}

#[test]
fn catalog_resolves_file_artifacts_in_repository_subdirectories() {
    let mut model = synthetic_model();
    set_file_path(
        model.artifacts[0].source.as_mut(),
        "UD-Q4_K_XL/weights.gguf",
    );
    set_file_path(
        model.auxiliary_artifacts[0].source.as_mut(),
        "MTP/projector.gguf",
    );
    let catalog = catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", model)
        .build()
        .expect("catalog accepts nested file paths");
    let (target, inventory) = target_capabilities(ExecutionPlatform::linux_amd64());

    let resolved = resolve_local_launch(
        &catalog,
        &CatalogModelId("fixture-model".to_owned()),
        "balanced",
        &default_configuration(&catalog, "balanced"),
        &target,
        &inventory,
        None,
    )
    .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
    .and_then(|resolution| resolution.into_snapshot())
    .expect("resolved nested file artifacts");

    let file_path =
        |source: Option<&dotcore_proto::dotcore::catalog::v1::HuggingFaceArtifactSource>| {
            match source.and_then(|source| source.content.as_ref()) {
                Some(HuggingFaceContent::File(file)) => file.path.clone(),
                _ => panic!("file source"),
            }
        };
    assert_eq!(
        file_path(
            resolved
                .model_artifact
                .as_ref()
                .and_then(|artifact| artifact.source.as_ref())
        ),
        "UD-Q4_K_XL/weights.gguf"
    );
    assert_eq!(
        resolved
            .auxiliary_artifacts
            .iter()
            .map(|artifact| file_path(artifact.source.as_ref()))
            .collect::<Vec<_>>(),
        ["MTP/projector.gguf"]
    );
}

#[test]
fn catalog_rejects_unsafe_file_artifact_paths() {
    for path in [
        "../weights.gguf",
        "./weights.gguf",
        "/weights.gguf",
        "nested//weights.gguf",
        "nested/",
        "nested\\weights.gguf",
    ] {
        let mut model_path = synthetic_model();
        set_file_path(model_path.artifacts[0].source.as_mut(), path);
        let mut auxiliary_path = synthetic_model();
        set_file_path(auxiliary_path.auxiliary_artifacts[0].source.as_mut(), path);

        for (model, expected) in [
            (model_path, "model artifact \"weights\" is invalid"),
            (
                auxiliary_path,
                "auxiliary artifact \"projector\" is invalid",
            ),
        ] {
            let error = catalog_builder()
                .engine_validator(dotcore::model::engine::declaration_validator())
                .engine_release("engine.yaml", synthetic_engine_release())
                .model("model.yaml", model)
                .build()
                .expect_err("unsafe file path")
                .to_string();

            assert!(error.contains(expected), "{path:?}: {error}");
        }
    }
}

#[test]
fn catalog_loads_a_split_gguf_snapshot_model_artifact_for_llama_cpp() {
    let mut model = synthetic_model();
    model.artifacts[0]
        .source
        .as_mut()
        .expect("Hugging Face source")
        .content = Some(HuggingFaceContent::Snapshot(HuggingFaceSnapshotArtifact {
        files: vec![
            snapshot_file("UD-Q2_K_XL/model-UD-Q2_K_XL-00002-of-00002.gguf", '2'),
            snapshot_file("UD-Q2_K_XL/model-UD-Q2_K_XL-00001-of-00002.gguf", '3'),
        ],
    }));

    let catalog = catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", model.clone())
        .build()
        .expect("catalog accepts a split GGUF snapshot");

    assert_eq!(catalog.list_model_releases(), [model]);
}

#[test]
fn catalog_rejects_a_llama_cpp_snapshot_that_is_not_a_split_gguf_set() {
    let mut model = synthetic_model();
    model.artifacts[0]
        .source
        .as_mut()
        .expect("Hugging Face source")
        .content = Some(HuggingFaceContent::Snapshot(HuggingFaceSnapshotArtifact {
        files: vec![
            snapshot_file("config.json", '2'),
            snapshot_file("model.safetensors", '3'),
        ],
    }));

    let error = catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", model)
        .build()
        .expect_err("non-split llama.cpp snapshot")
        .to_string();

    assert!(
        error.contains(
            "configuration \"local\" binds model artifact \"weights\", which is not a valid split \
             GGUF set"
        ),
        "unexpected validation error: {error}"
    );
}

#[test]
fn catalog_rejects_bindings_missing_or_duplicating_fixed_auxiliaries() {
    let model = synthetic_model();

    for (auxiliary_artifact_ids, expected_error) in [
        (Vec::new(), "has invalid fixed llama.cpp auxiliary settings"),
        (
            vec!["projector".to_owned(), "projector".to_owned()],
            "has an invalid artifact binding",
        ),
    ] {
        let mut invalid = model.clone();
        invalid.configurations[0].artifact_bindings[0].auxiliary_artifact_ids =
            auxiliary_artifact_ids;
        let error = catalog_builder()
            .engine_validator(dotcore::model::engine::declaration_validator())
            .engine_release("engine.yaml", synthetic_engine_release())
            .model("model.yaml", invalid)
            .build()
            .expect_err("invalid fixed auxiliary binding")
            .to_string();

        assert!(
            error.contains(expected_error),
            "unexpected validation error: {error}"
        );
    }
}

#[test]
fn catalog_rejects_invalid_parameters_and_unsupported_bindings() {
    let catalog = synthetic_local_catalog();
    let model_id = CatalogModelId("fixture-model".to_owned());
    let (target, inventory) = target_capabilities(ExecutionPlatform::linux_amd64());
    let invalid = dotcore_proto::dotcore::catalog::v1::ParameterValues {
        values: vec![dotcore_proto::dotcore::catalog::v1::ParameterValue {
            parameter_id: "total-context".to_owned(),
            value: Some(
                dotcore_proto::dotcore::catalog::v1::parameter_value::Value::UnsignedInteger(
                    16_777_217,
                ),
            ),
        }],
    };

    let invalid_configuration = LocalModelDeploymentConfiguration {
        model_artifact_binding_id: "default".to_owned(),
        engine_parameter_values: Some(invalid.clone()),
        ..Default::default()
    };
    assert_eq!(
        dotcore::model::resolution::resolve_local_launch(
            &catalog,
            &model_id,
            "balanced",
            &invalid_configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect_err("out-of-range parameter")
        .to_string(),
        "invalid engine parameter values: profile \"balanced\" engine parameter \"total-context\" value 16777217 is outside its range 512..=16777216"
    );
    assert_eq!(
        dotcore::model::resolution::resolve_local_launch(
            &catalog,
            &model_id,
            "balanced",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "missing".to_owned(),
                engine_parameter_values: Some(invalid),
                ..Default::default()
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect_err("unsupported binding")
        .to_string(),
        "could not resolve catalog model: Invalid catalog: selected model artifact binding is not supported by any profile configuration"
    );
}

/// A llama.cpp launch caps each request at its context per request, filled from the model's
/// 262144-token maximum when omitted, so a 1048576-token total context resolves 262144 tokens per
/// request and caps each slot there. A supplied context per request above the maximum or above
/// the total context is rejected.
#[test]
fn llama_cpp_launch_rejects_a_context_per_request_above_the_model_maximum() {
    let catalog = synthetic_local_catalog();
    let model_id = CatalogModelId("fixture-model".to_owned());
    let (target, inventory) = target_capabilities(ExecutionPlatform::linux_amd64());
    let launch = |values: &[(&str, u64)]| {
        resolve_local_launch(
            &catalog,
            &model_id,
            "balanced",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "default".to_owned(),
                engine_parameter_values: Some(unsigned_values(values)),
                ..Default::default()
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
    };

    let filled = launch(&[
        ("total-context", 1_048_576),
        ("prompt-cache-memory-mib", 0),
        ("parallel-requests", 4),
    ])
    .expect("an omitted context per request fills to the maximum");
    assert_eq!(
        filled
            .engine_parameter_values
            .as_ref()
            .and_then(|values| {
                values
                    .values
                    .iter()
                    .find(|value| value.parameter_id == "context-per-request")
            })
            .and_then(|value| value.value.clone()),
        Some(parameter_value::Value::UnsignedInteger(262_144))
    );
    let arguments = filled
        .desired_launch_plan
        .as_ref()
        .expect("desired launch plan")
        .arguments
        .iter()
        .filter_map(|argument| match argument.value.as_ref() {
            Some(PortableArgument::Literal(literal)) => Some(literal.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["--kv-unified-per-slot", "262144"]),
        "{arguments:?}"
    );

    let error = launch(&[
        ("total-context", 1_048_576),
        ("context-per-request", 262_145),
        ("prompt-cache-memory-mib", 0),
        ("parallel-requests", 4),
    ])
    .expect_err("context per request above the maximum");
    assert!(
        matches!(
            &error,
            ModelLaunchResolutionError::LaunchRejected(LaunchRejection {
                parameter_id,
                kind: LaunchRejectionKind::AboveModelMaximum {
                    value: 262_145,
                    maximum: 262_144,
                },
            }) if parameter_id == "context-per-request"
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "engine parameter values can't launch: context per request of 262145 tokens is above the model's maximum context of 262144 tokens; lower it"
    );
    assert_eq!(
        launch(&[
            ("total-context", 32_768),
            ("context-per-request", 65_536),
            ("prompt-cache-memory-mib", 0),
            ("parallel-requests", 4),
        ])
        .expect_err("context per request above the total context")
        .to_string(),
        "engine parameter values can't launch: context per request of 65536 tokens is above the 32768 tokens one request can use of the total context; lower the context per request or raise the total context"
    );
}

/// A configuration maximum of 65536 tokens lowers the fixture's 262144-token model maximum, so an
/// omitted context per request fills to 65536 tokens and a larger one is rejected.
#[test]
fn llama_cpp_launch_rejects_a_context_per_request_above_the_configuration_maximum() {
    let mut model = synthetic_model();
    model.configurations[0].maximum_context_tokens = Some(65_536);
    let catalog = catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", model)
        .build()
        .expect("catalog with a configuration maximum");
    let model_id = CatalogModelId("fixture-model".to_owned());
    let (target, inventory) = target_capabilities(ExecutionPlatform::linux_amd64());
    let launch = |context_per_request: Option<u64>| {
        let mut values = vec![
            ("total-context", 262_144),
            ("prompt-cache-memory-mib", 0),
            ("parallel-requests", 4),
        ];
        values.extend(context_per_request.map(|value| ("context-per-request", value)));
        resolve_local_launch(
            &catalog,
            &model_id,
            "balanced",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "default".to_owned(),
                engine_parameter_values: Some(unsigned_values(&values)),
                ..Default::default()
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
    };

    let error =
        launch(Some(65_537)).expect_err("context per request above the configuration maximum");
    assert!(
        matches!(
            &error,
            ModelLaunchResolutionError::LaunchRejected(LaunchRejection {
                kind: LaunchRejectionKind::AboveModelMaximum {
                    value: 65_537,
                    maximum: 65_536,
                },
                ..
            })
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "engine parameter values can't launch: context per request of 65537 tokens is above the model's maximum context of 65536 tokens; lower it"
    );
    launch(Some(65_536)).expect("context per request at the configuration maximum");
    launch(None).expect("an omitted context per request fills to the configuration maximum");
}

#[test]
fn vllm_launch_rejects_a_context_per_request_above_the_model_maximum() {
    // The fixture site catalog holds only the model; its engine release is in the master catalog.
    let site_root = temporary_catalog_root();
    create_empty_catalog_source(&site_root);
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../fixtures/vllm-nvidia-site/catalog/models/qwen35-08b-qualification.yaml"),
        site_root.join("models/qwen35-08b-qualification.yaml"),
    )
    .expect("copy vLLM fixture model");
    let catalog = Catalog::load_sources_with_policy(
        &repository_catalog_root(),
        &site_root,
        dotcore_catalog::OciArtifactPolicy::Development,
        dotcore::model::engine::declaration_validator(),
    )
    .expect("vLLM fixture catalog");
    std::fs::remove_dir_all(site_root).expect("remove fixture catalog");
    let model_id = CatalogModelId("qwen35-08b-qualification".to_owned());
    let (target, inventory) = target_capabilities(ExecutionPlatform::linux_amd64());
    // The total context holds one request at the context per request.
    let launch = |context_per_request: u64| {
        let (binding_id, mut values) = catalog
            .local_defaults_for(&model_id, "small-text")
            .expect("profile defaults");
        values
            .values
            .retain(|value| value.parameter_id != "total-context");
        values.values.extend(
            unsigned_values(&[
                ("total-context", context_per_request),
                ("context-per-request", context_per_request),
            ])
            .values,
        );
        resolve_local_launch(
            &catalog,
            &model_id,
            "small-text",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: binding_id,
                engine_parameter_values: Some(values),
                ..Default::default()
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
    };

    assert_eq!(
        launch(262_145)
            .expect_err("context per request above the maximum")
            .to_string(),
        "engine parameter values can't launch: context per request of 262145 tokens is above the model's maximum context of 262144 tokens; lower it"
    );
    launch(4096).expect("context per request within the maximum");
}

/// An oMLX launch on a Mac holds the context per request for each parallel request: resolution
/// derives whichever context value is left out, and the plan's memory ceiling is the whole
/// estimate over oMLX's overshoot. A total context other than their product is refused.
#[test]
fn omlx_launch_holds_the_context_per_request_for_each_parallel_request_on_a_mac() {
    let catalog = omlx_catalog();
    let model_id = CatalogModelId("fixture-omlx-model".to_owned());
    let (target, inventory) = macos_native_target_capabilities();
    let launch = |values: &[(&str, u64)]| {
        resolve_local_launch(
            &catalog,
            &model_id,
            "omlx-4bit",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "fixture-mlx-4bit".to_owned(),
                engine_parameter_values: Some(unsigned_values(values)),
                ..Default::default()
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
    };
    let literals = |snapshot: &ResolvedLocalModelDeploymentSnapshot| {
        snapshot
            .desired_launch_plan
            .as_ref()
            .expect("desired launch plan")
            .arguments
            .iter()
            .filter_map(|argument| match argument.value.as_ref() {
                Some(PortableArgument::Literal(literal)) => Some(literal.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    let derived_total = launch(&[
        ("context-per-request", 16_384),
        ("parallel-requests", 3),
        ("prompt-cache-memory-mib", 2_048),
    ])
    .expect("a left-out total context");
    assert_eq!(
        derived_total
            .sizing
            .as_ref()
            .map(|sizing| (sizing.accelerator_memory_bytes, sizing.host_memory_bytes)),
        Some((
            Some(3_000_000_000 + 1_000 * 49_152),
            Some(2_048 * 1_048_576)
        ))
    );
    // (3,049,152,000 + 2 GiB) / 1.07 = 4.5232 GiB, rounded down.
    assert_eq!(
        literals(&derived_total),
        [
            "--snapshot",
            "--served-id",
            "fixture-omlx-model",
            "--port",
            "--context-per-request",
            "16384",
            "--parallel-requests",
            "3",
            "--memory-ceiling-gb",
            "4.523",
            "--prompt-cache-gb",
            "2",
        ]
    );

    let filled = launch(&[
        ("total-context", 65_536),
        ("parallel-requests", 2),
        ("prompt-cache-memory-mib", 0),
    ])
    .expect("a left-out context per request");
    assert_eq!(
        literals(&filled)[4..],
        [
            "--context-per-request",
            "32768",
            "--parallel-requests",
            "2",
            "--memory-ceiling-gb",
            "2.668",
            "--prompt-cache-gb",
            "0",
        ]
    );

    assert_eq!(
        launch(&[
            ("total-context", 32_768),
            ("context-per-request", 32_768),
            ("parallel-requests", 2),
            ("prompt-cache-memory-mib", 0),
        ])
        .expect_err("a total context below the product")
        .to_string(),
        "engine parameter values can't launch: context per request of 32768 tokens is above the 16384 tokens one request can use of the total context; lower the context per request or raise the total context"
    );
}

#[test]
fn catalog_retains_boolean_engine_parameters_and_their_schema() {
    let catalog = synthetic_boolean_catalog(synthetic_boolean_model());
    let model_id = CatalogModelId("fixture-model".to_owned());
    let (target, inventory) = target_capabilities(ExecutionPlatform::linux_amd64());
    let (_, defaults) = catalog
        .local_defaults_for(&model_id, "balanced")
        .expect("validated boolean defaults");

    let snapshot = dotcore::model::resolution::resolve_local_launch(
        &catalog,
        &model_id,
        "balanced",
        &LocalModelDeploymentConfiguration {
            model_artifact_binding_id: "default".to_owned(),
            engine_parameter_values: Some(defaults),
            ..Default::default()
        },
        &target,
        &inventory,
        None,
    )
    .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
    .and_then(|resolution| resolution.into_snapshot())
    .expect("boolean parameter resolves");

    assert_eq!(
        snapshot
            .engine_parameter_values
            .as_ref()
            .expect("resolved values")
            .values
            .iter()
            .find(|value| value.parameter_id == "feature-enabled")
            .and_then(|value| value.value.as_ref()),
        Some(&dotcore_proto::dotcore::catalog::v1::parameter_value::Value::Boolean(false))
    );
    assert_eq!(
        snapshot
            .engine_parameter_schema
            .as_ref()
            .expect("retained schema"),
        synthetic_boolean_engine_release()
            .parameter_schema
            .as_ref()
            .expect("fixture schema")
    );
}

#[test]
fn catalog_rejects_mismatched_boolean_values_and_invalid_visibility_overrides() {
    let mut mismatched = synthetic_boolean_model();
    mismatched.profiles[0]
        .engine_parameter_defaults
        .as_mut()
        .expect("defaults")
        .values
        .iter_mut()
        .find(|value| value.parameter_id == "feature-enabled")
        .expect("feature-enabled default")
        .value =
        Some(dotcore_proto::dotcore::catalog::v1::parameter_value::Value::UnsignedInteger(1));
    let error = catalog_builder()
        .engine_validator(&ACCEPT_ENGINE_DECLARATIONS)
        .engine_release("engine.yaml", synthetic_boolean_engine_release())
        .model("model.yaml", mismatched)
        .build()
        .expect_err("mismatched boolean value")
        .to_string();
    assert!(
        error.contains(
            "profile \"balanced\" engine parameter \"feature-enabled\" has a value of the wrong type"
        ),
        "unexpected validation error: {error}"
    );

    use ParameterVisibility::{Advanced, Basic, Hidden};

    for (overrides, expected) in [
        (
            vec![("missing", Hidden)],
            "profile \"balanced\" overrides the visibility of engine parameter \"missing\", which is not a parameter of the configuration's engine release",
        ),
        (
            vec![("feature-enabled", Hidden), ("feature-enabled", Advanced)],
            "profile \"balanced\" overrides the visibility of engine parameter \"feature-enabled\" more than once",
        ),
        (
            vec![("total-context", Advanced)],
            "profile \"balanced\" engine parameter \"total-context\" may be hidden but not advanced",
        ),
        (
            vec![("context-per-request", Advanced)],
            "profile \"balanced\" engine parameter \"context-per-request\" may be hidden but not advanced",
        ),
    ] {
        let mut invalid = synthetic_boolean_model();
        invalid.profiles[0].engine_parameter_visibility_overrides =
            visibility_overrides(&overrides);
        let error = catalog_builder()
            .engine_validator(&ACCEPT_ENGINE_DECLARATIONS)
            .engine_release("engine.yaml", synthetic_boolean_engine_release())
            .model("model.yaml", invalid)
            .build()
            .expect_err("invalid visibility override")
            .to_string();
        assert!(
            error.contains(expected),
            "unexpected validation error: {error}"
        );
    }

    // A profile may hide the contexts, which the engine and resolution fill, and a parameter it
    // defaults.
    let mut valid = synthetic_boolean_model();
    valid.profiles[0].engine_parameter_visibility_overrides = visibility_overrides(&[
        ("total-context", Hidden),
        ("context-per-request", Hidden),
        ("feature-enabled", Hidden),
    ]);
    synthetic_boolean_catalog(valid);

    // A profile may show any other parameter in the main view.
    let mut promoted = synthetic_boolean_model();
    promoted.profiles[0].engine_parameter_visibility_overrides =
        visibility_overrides(&[("feature-enabled", Basic)]);
    synthetic_boolean_catalog(promoted);
}

/// Returns a fresh target of the production runtime kind for `platform`: Docker with an NVIDIA
/// driver on Linux, and a simulated stand-in for the native runtime with Apple facts on darwin.
fn target_capabilities(
    platform: ExecutionPlatform,
) -> (ExecutionTarget, TargetCapabilityInventory) {
    use dotcore_proto::dotcore::site::v1::{
        ModelRuntimeBinding, execution_target::RuntimeBinding, model_runtime_binding::Adapter,
    };

    let linux = platform.is_linux();
    let adapter = if linux {
        Adapter::DockerRuntime(Default::default())
    } else {
        Adapter::SimulatedRuntime(Default::default())
    };
    let target = ExecutionTarget {
        execution_target_id: "fixture-target".to_owned(),
        display_name: "fixture-target".to_owned(),
        site_node_id: "fixture-node".to_owned(),
        accelerator_device_ids: vec!["0".to_owned()],
        platform: Some(platform.to_oci_platform()),
        runtime_binding: Some(RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
            adapter: Some(adapter),
        })),
    };
    let accelerator = if linux {
        NodeAcceleratorObservation::nvidia("fixture-node", "580").with_device_memory(
            "GPU-0",
            Some(34_190_917_632),
            None,
        )
    } else {
        NodeAcceleratorObservation::available("fixture-node", NodeAcceleratorFacts::apple())
            .with_host_memory(34_190_917_632, 34_190_917_632)
    };
    let inventory = TargetCapabilityReconciler::reconcile_now(
        [&target],
        [RuntimePlatformObservation::available(
            "fixture-target",
            platform,
        )],
        [accelerator],
    );
    (target, inventory)
}

/// Returns the lowest total context a profile's largest fit considers, with the context per
/// request its defaults supply: the engine's smallest total context, raised to that context per
/// request.
fn lowest_total_context(catalog: &Catalog, model: &Model, profile_id: &str) -> (u64, Option<u64>) {
    use dotcore_catalog::shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, TOTAL_CONTEXT_PARAMETER_ID,
    };
    use dotcore_proto::dotcore::catalog::v1::parameter_definition::ParameterType;

    let (profile, schema) = profile_engine_schema(catalog, model, profile_id);
    let smallest_total = schema
        .parameters
        .into_iter()
        .find(|parameter| parameter.parameter_id == TOTAL_CONTEXT_PARAMETER_ID)
        .and_then(|parameter| match parameter.parameter_type {
            Some(ParameterType::UnsignedInteger(range)) => Some(range.minimum),
            _ => None,
        })
        .expect("the engine's total context range");
    let context_per_request = profile
        .engine_parameter_defaults
        .iter()
        .flat_map(|defaults| &defaults.values)
        .find(|value| value.parameter_id == CONTEXT_PER_REQUEST_PARAMETER_ID)
        .and_then(|value| match value.value {
            Some(parameter_value::Value::UnsignedInteger(tokens)) => Some(tokens),
            _ => None,
        });
    let lowest = context_per_request.map_or(smallest_total, |tokens| tokens.max(smallest_total));
    (lowest, context_per_request)
}

/// Returns the tokens between two total contexts a profile's largest fit can land on: one step
/// for a shared pool, one step per parallel request when each request holds its own share.
fn largest_fit_step(catalog: &Catalog, model: &Model, profile_id: &str, step: u64) -> u64 {
    use dotcore_catalog::context_behavior::{ContextBehavior, ContextValues};

    let (profile, schema) = profile_engine_schema(catalog, model, profile_id);
    let behavior = ContextBehavior::from_schema(&schema).expect("the engine's context behavior");
    if behavior.can_be_overcommitted() {
        return step;
    }
    let defaults = profile
        .engine_parameter_defaults
        .clone()
        .unwrap_or_default();
    step * ContextValues::read(&schema, &defaults).parallel_requests
}

/// Returns a profile with the parameter schema of its first configuration's engine release.
fn profile_engine_schema<'a>(
    catalog: &Catalog,
    model: &'a Model,
    profile_id: &str,
) -> (
    &'a dotcore_proto::dotcore::catalog::v1::ModelProfile,
    dotcore_proto::dotcore::catalog::v1::EngineParameterSchema,
) {
    let profile = model
        .profiles
        .iter()
        .find(|profile| profile.profile_id == profile_id)
        .expect("the profile");
    let release_id = model
        .configurations
        .iter()
        .find(|configuration| {
            profile
                .configuration_ids
                .contains(&configuration.configuration_id)
        })
        .and_then(|configuration| configuration.engine_artifacts.first())
        .map(|artifact| artifact.engine_release_id.clone())
        .expect("the profile's engine release");
    let schema = catalog
        .list_engine_releases()
        .into_iter()
        .find(|release| release.engine_release_id == release_id)
        .and_then(|release| release.parameter_schema)
        .expect("the engine release's parameter schema");
    (profile, schema)
}

/// Returns the targets of `platform` a profile may resolve on: the fixture target, then each GPU
/// target of each simulated hardware choice on that platform.
fn platform_targets(
    platform: &ExecutionPlatform,
) -> Vec<(ExecutionTarget, TargetCapabilityInventory)> {
    let mut targets = vec![target_capabilities(platform.clone())];
    for choice in dotcore_node_hardware::MachineDescription::simulated_choices() {
        let description = simulated_alone(choice.name);
        if description.platform() != platform {
            continue;
        }
        let gpus = description.gpu_ids().count();
        targets.extend((0..gpus).map(|gpu| simulated_target(choice.name, gpu)));
    }
    targets
}

/// Returns the targets of the resolution table: each simulated GPU on Linux on both
/// architectures, each simulated machine, NVIDIA targets of each memory architecture without a
/// device model on both, macOS native, and macOS Docker Desktop's Linux VM.
fn resolution_table_targets() -> Vec<(ExecutionTarget, TargetCapabilityInventory)> {
    use dotcore_proto::dotcore::site::v1::model_runtime_binding::Adapter;

    let mut descriptions = Vec::new();
    for choice in dotcore_node_hardware::MachineDescription::simulated_choices() {
        // A whole machine keeps its own platform, whatever the host architecture.
        let architectures: &[&str] = if choice.whole_machine {
            &["amd64"]
        } else {
            &["amd64", "arm64"]
        };
        for architecture in architectures {
            descriptions.push(
                dotcore_node_hardware::MachineDescription::simulated(
                    &[choice.name.to_owned()],
                    architecture,
                )
                .expect("simulated hardware"),
            );
        }
    }
    let mut targets = descriptions
        .iter()
        .flat_map(|description| {
            (0..description.gpu_ids().count()).map(|gpu| described_target(description, gpu))
        })
        .collect::<Vec<_>>();

    for platform in [
        ExecutionPlatform::linux_amd64(),
        ExecutionPlatform::linux_arm64(),
    ] {
        targets.push(accelerator_target(
            Adapter::DockerRuntime(Default::default()),
            platform.clone(),
            NodeAcceleratorFacts::nvidia("580"),
            None,
        ));
        targets.push(accelerator_target(
            Adapter::DockerRuntime(Default::default()),
            platform,
            NodeAcceleratorFacts::nvidia("580").with_host_memory(HOST_POOL_BYTES, HOST_POOL_BYTES),
            Some(MemoryArchitecture::Unified),
        ));
    }
    targets.push(macos_native_target_capabilities());
    targets.push(accelerator_target(
        Adapter::DockerRuntime(Default::default()),
        ExecutionPlatform::linux_arm64(),
        NodeAcceleratorFacts::apple().with_host_memory(HOST_POOL_BYTES, HOST_POOL_BYTES),
        None,
    ));
    targets
}

/// Returns a failure for each recommendation entry of `catalog` that does not run on an idle
/// machine of its list's class. The machines are the simulated hardware choices that read the
/// list, those that run the entry at all (when memory is plentiful) being the ones judged: an
/// entry with minimums on each resized to exactly them, one without on the smallest.
fn recommendation_entry_failures(catalog: &Catalog) -> Vec<String> {
    use dotcore_catalog::{SelectorRelation, selector_relation};

    const PLENTIFUL_BYTES: u64 = 1 << 40;

    let classes = catalog.list_hardware_classes();
    let lists = catalog.list_hardware_class_recommendations();
    let machines = simulated_class_machines(catalog);
    let selector_of = |class_id: &str| {
        classes
            .iter()
            .find(|class| class.hardware_class_id == class_id)
            .and_then(|class| class.selector.clone())
            .unwrap_or_default()
    };
    let mut failures = Vec::new();

    for list in &lists {
        let list_selector = selector_of(&list.hardware_class_id);
        for use_case_list in &list.use_cases {
            let use_case = use_case_list.use_case();
            // Machines whose class the list covers and no narrower list for the use case does.
            let readers = machines
                .iter()
                .filter(|machine| {
                    let covers = |selector: &Selector| {
                        matches!(
                            selector_relation(&machine.selector, selector),
                            SelectorRelation::Equal | SelectorRelation::Narrower
                        )
                    };
                    covers(&list_selector)
                        && !lists.iter().any(|other| {
                            let other_selector = selector_of(&other.hardware_class_id);
                            other.hardware_class_id != list.hardware_class_id
                                && other
                                    .use_cases
                                    .iter()
                                    .any(|other_list| other_list.use_case() == use_case)
                                && covers(&other_selector)
                                && selector_relation(&other_selector, &list_selector)
                                    == SelectorRelation::Narrower
                        })
                })
                .collect::<Vec<_>>();

            for entry in &use_case_list.entries {
                let label = format!(
                    "recommendations/{}.yaml, {}, {}/{}",
                    list.hardware_class_id,
                    use_case.as_str_name(),
                    entry.model_id,
                    entry.profile_id,
                );
                let runs = |machine: &SimulatedClassMachine, memory: Memory| {
                    let described = machine.resized(memory);
                    let idle = IdleMachine::new(&described, Timing::test().node_control)
                        .expect("idle simulated machine");
                    idle.recommend(catalog, &[use_case])
                        .iter()
                        .flat_map(|recommendations| &recommendations.rows)
                        .any(|row| {
                            row.model_id == entry.model_id
                                && row.profile_id == entry.profile_id
                                && !row.targets.is_empty()
                        })
                };
                let capable = readers
                    .iter()
                    .filter(|machine| runs(machine, Memory::both(PLENTIFUL_BYTES)))
                    .collect::<Vec<_>>();
                if capable.is_empty() {
                    failures.push(format!(
                        "{label}: runs on no simulated hardware of its class, even with plentiful memory"
                    ));
                    continue;
                }

                let requirements = entry.hardware_requirements.unwrap_or_default();
                if requirements.minimum_system_memory_bytes == 0
                    && requirements.minimum_memory_bytes_per_device == 0
                {
                    let smallest = capable
                        .iter()
                        .min_by_key(|machine| machine.pool_bytes)
                        .expect("a capable machine");
                    if !runs(smallest, Memory::unchanged()) {
                        failures.push(format!(
                            "{label}: not recommended on the smallest simulated hardware of its class, {}, idle",
                            smallest.choice
                        ));
                    }
                    continue;
                }
                let memory = Memory {
                    system: Some(requirements.minimum_system_memory_bytes).filter(|&b| b > 0),
                    device: Some(requirements.minimum_memory_bytes_per_device).filter(|&b| b > 0),
                };
                let failing = capable
                    .iter()
                    .filter(|machine| !runs(machine, memory))
                    .map(|machine| machine.choice)
                    .collect::<Vec<_>>();
                if !failing.is_empty() {
                    failures.push(format!(
                        "{label}: not recommended on idle simulated hardware {} resized to its minimum of {} bytes",
                        failing.join(", "),
                        memory.system.max(memory.device).unwrap_or_default(),
                    ));
                }
            }
        }
    }
    failures
}

/// A simulated hardware choice alone, with the hardware class selector of its model target.
struct SimulatedClassMachine {
    choice: &'static str,
    selector: Selector,
    description: serde_yaml_ng::Value,

    /// Total bytes of the memory pool models load into: the GPU's, or the host's when unified.
    pool_bytes: u64,
}

/// Memory totals to give a machine: the host's (`system`) and the GPU's own (`device`), each left
/// as it is when absent. A unified machine has one pool, so the larger of the two sets it.
#[derive(Clone, Copy)]
struct Memory {
    system: Option<u64>,
    device: Option<u64>,
}

impl Memory {
    fn unchanged() -> Self {
        Self {
            system: None,
            device: None,
        }
    }

    fn both(bytes: u64) -> Self {
        Self {
            system: Some(bytes),
            device: Some(bytes),
        }
    }
}

impl SimulatedClassMachine {
    /// Returns the machine with its memory totals set, its idle use and Metal working set limit
    /// scaled with the host total.
    fn resized(&self, memory: Memory) -> dotcore_node_hardware::MachineDescription {
        let mut value = self.description.clone();
        let unified = value["gpus"][0]["memory"].get("totalBytes").is_none();
        let host = if unified {
            memory.system.max(memory.device)
        } else {
            memory.system
        };
        if let Some(total) = host {
            let old = value["hostMemory"]["totalBytes"]
                .as_u64()
                .expect("host total");
            let scale =
                |bytes: u64| (u128::from(bytes) * u128::from(total) / u128::from(old)) as u64;
            let idle = scale(
                value["hostMemory"]["idleUsedBytes"]
                    .as_u64()
                    .expect("idle use"),
            );
            value["hostMemory"]["totalBytes"] = total.into();
            value["hostMemory"]["idleUsedBytes"] = idle.into();
            if let Some(limit) = value["gpus"][0]["workingSetLimitBytes"].as_u64() {
                value["gpus"][0]["workingSetLimitBytes"] = scale(limit).into();
            }
        }
        if let (false, Some(total)) = (unified, memory.device) {
            value["gpus"][0]["memory"]["totalBytes"] = total.into();
        }
        dotcore_node_hardware::MachineDescription::from_yaml(
            self.choice,
            &serde_yaml_ng::to_string(&value).expect("machine YAML"),
        )
        .expect("resized machine")
    }
}

/// Returns each simulated hardware choice alone that has a model target of a hardware class of
/// `catalog`.
fn simulated_class_machines(catalog: &Catalog) -> Vec<SimulatedClassMachine> {
    dotcore_node_hardware::MachineDescription::simulated_choices()
        .into_iter()
        .filter_map(|choice| {
            let described = simulated_alone(choice.name);
            let idle = IdleMachine::new(&described, Timing::test().node_control)
                .expect("idle simulated machine");
            let class = idle
                .hardware_classes(catalog)
                .into_iter()
                .find_map(|(_, class)| class)?;
            let description: serde_yaml_ng::Value =
                serde_yaml_ng::from_str(&described.to_yaml().expect("machine YAML"))
                    .expect("machine YAML value");
            let pool_bytes = description["gpus"][0]["memory"]["totalBytes"]
                .as_u64()
                .or_else(|| description["hostMemory"]["totalBytes"].as_u64())
                .expect("pool total");
            Some(SimulatedClassMachine {
                choice: choice.name,
                selector: class.selector.unwrap_or_default(),
                description,
                pool_bytes,
            })
        })
        .collect()
}

/// Copies the directory `from` and everything in it to the existing directory `to`.
fn copy_directory(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).expect("fixture directory") {
        let entry = entry.expect("fixture entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("fixture entry type").is_dir() {
            std::fs::create_dir(&target).expect("copied directory");
            copy_directory(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copied file");
        }
    }
}

/// Returns the simulated hardware `choice` alone: one named GPU on the simulated host, or one named
/// machine.
fn simulated_alone(choice: &str) -> dotcore_node_hardware::MachineDescription {
    dotcore_node_hardware::MachineDescription::simulated(&[choice.to_owned()], "amd64")
        .expect("simulated hardware")
}

/// Returns the model target on GPU `gpu` of simulated hardware `machine` and the inventory its
/// idle reading reconciles to: a Docker target on Linux, a native one on macOS.
fn simulated_target(machine: &str, gpu: usize) -> (ExecutionTarget, TargetCapabilityInventory) {
    described_target(&simulated_alone(machine), gpu)
}

/// Returns the model target on GPU `gpu` of `description` and the inventory its idle reading
/// reconciles to: a Docker target on Linux, a native one on macOS.
fn described_target(
    description: &dotcore_node_hardware::MachineDescription,
    gpu: usize,
) -> (ExecutionTarget, TargetCapabilityInventory) {
    use dotcore_proto::dotcore::site::v1::{
        ModelRuntimeBinding, execution_target::RuntimeBinding, model_runtime_binding::Adapter,
    };

    let platform = description.platform().clone();
    let adapter = if platform.operating_system() == "darwin" {
        Adapter::NativeRuntime(Default::default())
    } else {
        Adapter::DockerRuntime(Default::default())
    };
    let target = ExecutionTarget {
        execution_target_id: "machine-target".to_owned(),
        display_name: "machine-target".to_owned(),
        site_node_id: "machine-node".to_owned(),
        accelerator_device_ids: vec![description.gpu_ids().nth(gpu).expect("the GPU").to_owned()],
        platform: Some(platform.to_oci_platform()),
        runtime_binding: Some(RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
            adapter: Some(adapter),
        })),
    };
    let snapshot = description
        .render(&[], std::time::SystemTime::now())
        .expect("rendered snapshot");
    let inventory = TargetCapabilityReconciler::reconcile_now(
        [&target],
        [RuntimePlatformObservation::available(
            "machine-target",
            platform,
        )],
        [NodeAcceleratorObservation::from_hardware_snapshot(
            "machine-node",
            &snapshot,
            false,
        )],
    );
    (target, inventory)
}

/// Returns a fresh target of the given runtime adapter and platform whose node reports `facts`,
/// optionally overriding the observed memory architecture.
fn accelerator_target(
    adapter: dotcore_proto::dotcore::site::v1::model_runtime_binding::Adapter,
    platform: ExecutionPlatform,
    facts: NodeAcceleratorFacts,
    memory_architecture: Option<MemoryArchitecture>,
) -> (ExecutionTarget, TargetCapabilityInventory) {
    use dotcore_proto::dotcore::site::v1::{ModelRuntimeBinding, execution_target::RuntimeBinding};

    let target = ExecutionTarget {
        execution_target_id: "facts-target".to_owned(),
        display_name: "facts-target".to_owned(),
        site_node_id: "facts-node".to_owned(),
        accelerator_device_ids: vec!["0".to_owned()],
        platform: Some(platform.to_oci_platform()),
        runtime_binding: Some(RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
            adapter: Some(adapter),
        })),
    };
    let mut accelerator = NodeAcceleratorObservation::available("facts-node", facts);
    if memory_architecture.is_some() {
        accelerator = accelerator.with_memory_architecture(memory_architecture);
    }
    let inventory = TargetCapabilityReconciler::reconcile_now(
        [&target],
        [RuntimePlatformObservation::available(
            "facts-target",
            platform,
        )],
        [accelerator],
    );
    (target, inventory)
}

/// Returns a fresh darwin/arm64 native runtime target with Apple accelerator facts.
fn macos_native_target_capabilities() -> (ExecutionTarget, TargetCapabilityInventory) {
    use dotcore_proto::dotcore::site::v1::{
        ModelRuntimeBinding, execution_target::RuntimeBinding, model_runtime_binding::Adapter,
    };

    let platform = ExecutionPlatform::darwin_arm64();
    let target = ExecutionTarget {
        execution_target_id: "native-target".to_owned(),
        display_name: "native-target".to_owned(),
        site_node_id: "mac-node".to_owned(),
        accelerator_device_ids: vec!["0".to_owned()],
        platform: Some(platform.to_oci_platform()),
        runtime_binding: Some(RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
            adapter: Some(Adapter::NativeRuntime(Default::default())),
        })),
    };
    let inventory = TargetCapabilityReconciler::reconcile_now(
        [&target],
        [RuntimePlatformObservation::available(
            "native-target",
            platform,
        )],
        [
            NodeAcceleratorObservation::available("mac-node", NodeAcceleratorFacts::apple())
                .with_host_memory(34_190_917_632, 34_190_917_632),
        ],
    );
    (target, inventory)
}

/// Returns the platforms the approved artifacts of a profile's configurations declare in the
/// artifact kind and accelerator the platform's production runtime launches: OCI with NVIDIA on
/// Linux and Nix with Apple on darwin.
fn configuration_platforms(
    releases: &[EngineRelease],
    model: &Model,
    configuration_ids: &[String],
) -> BTreeSet<ExecutionPlatform> {
    model
        .configurations
        .iter()
        .filter(|configuration| configuration_ids.contains(&configuration.configuration_id))
        .flat_map(|configuration| &configuration.engine_artifacts)
        .filter_map(|reference| {
            releases
                .iter()
                .find(|release| release.engine_release_id == reference.engine_release_id)?
                .artifacts
                .iter()
                .find(|artifact| artifact.artifact_id == reference.engine_artifact_id)
        })
        .flat_map(|artifact| {
            artifact.selectors.iter().filter_map(|selector| {
                let platform = selector.platform.as_ref()?;
                let platform = ExecutionPlatform::normalize(
                    &platform.operating_system,
                    &platform.architecture,
                )
                .ok()?;
                // Images run in Docker on NVIDIA Linux hosts; native packages on Apple hosts.
                let production = match artifact.kind.as_ref()? {
                    EngineArtifactKind::Oci(_) => {
                        platform.is_linux() && selector.accelerators == ["nvidia"]
                    }
                    EngineArtifactKind::Nix(nix)
                        if dotcore_domain::nix::provides_docker_image(nix) =>
                    {
                        platform.is_linux() && selector.accelerators == ["nvidia"]
                    }
                    EngineArtifactKind::Nix(_) => {
                        !platform.is_linux() && selector.accelerators == ["apple"]
                    }
                };
                production.then_some(platform)
            })
        })
        .collect()
}

fn repository_catalog() -> Catalog {
    Catalog::load_with_policy(
        &repository_catalog_root(),
        dotcore_catalog::OciArtifactPolicy::Development,
        dotcore::model::engine::declaration_validator(),
    )
    .expect("repository catalog")
}

fn repository_catalog_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("catalog")
}

/// Builds unsigned engine parameter values from parameter id and value pairs.
fn unsigned_values(values: &[(&str, u64)]) -> dotcore_proto::dotcore::catalog::v1::ParameterValues {
    dotcore_proto::dotcore::catalog::v1::ParameterValues {
        values: values
            .iter()
            .map(
                |(parameter_id, value)| dotcore_proto::dotcore::catalog::v1::ParameterValue {
                    parameter_id: (*parameter_id).to_owned(),
                    value: Some(parameter_value::Value::UnsignedInteger(*value)),
                },
            )
            .collect(),
    }
}

/// Single-platform allowlist entry: the engine, the Linux platforms its configurations approve one at
/// a time, and why.
struct SinglePlatformEngine {
    engine_kind: EngineKind,
    platforms: &'static [ExecutionPlatform],
    reason: &'static str,
}

impl SinglePlatformEngine {
    fn platform_set(&self) -> BTreeSet<ExecutionPlatform> {
        self.platforms.iter().cloned().collect()
    }
}

/// Returns the allowlist entry of the engine whose releases a model configuration approves, if any.
fn single_platform_engine(
    releases: &[EngineRelease],
    model: &Model,
    configuration_id: &str,
) -> Option<&'static SinglePlatformEngine> {
    let configuration = model
        .configurations
        .iter()
        .find(|configuration| configuration.configuration_id == configuration_id)
        .expect("profile configuration");
    SINGLE_PLATFORM_ENGINES.iter().find(|entry| {
        configuration.engine_artifacts.iter().any(|reference| {
            releases.iter().any(|release| {
                release.engine_release_id == reference.engine_release_id
                    && release.engine_kind == entry.engine_kind as i32
            })
        })
    })
}

/// Resolves a local launch the way deployment acceptance does, standing in a placeholder image ID
/// for the node-local identity a tag-only engine image needs.
fn resolve_local_launch_with_placeholder_identity(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    target: &ExecutionTarget,
    inventory: &TargetCapabilityInventory,
) -> Result<ResolvedLocalModelDeploymentSnapshot, ModelLaunchResolutionError> {
    let selection = select_engine_artifact(
        catalog,
        model_id,
        profile_id,
        configuration,
        target,
        inventory,
    )?;
    // Nix engine artifacts never take an identity: a locked one is precomputed, and the hosting
    // node pins a development-source one.
    let identity = match selection {
        EngineArtifactSelection::OciImage {
            reference,
            tag_only: true,
        } => Some(placeholder_image_identity(&reference)),
        EngineArtifactSelection::OciImage { .. } | EngineArtifactSelection::Nix(_) => None,
    };
    resolve_local_launch(
        catalog,
        model_id,
        profile_id,
        configuration,
        target,
        inventory,
        identity.as_ref(),
    )
    .and_then(|resolution| resolution.generate_missing_secrets(&dotcore::RandomSecretGenerator))
    .and_then(|resolution| resolution.into_snapshot())
}

/// Stands in for the local image ID a tag-only engine image `reference` resolves to on a node.
fn placeholder_image_identity(reference: &str) -> EngineLaunchIdentity {
    EngineLaunchIdentity {
        reference: reference.to_owned(),
        image_id: PLACEHOLDER_IMAGE_ID.to_owned(),
    }
}

fn synthetic_local_catalog() -> Catalog {
    catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .model("model.yaml", synthetic_model())
        .build()
        .expect("synthetic local catalog")
}

/// Loads a fixture catalog whose one configuration declares accelerator and host memory equations.
fn synthetic_sizing_catalog() -> Catalog {
    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    write_sizing_engine(&root);
    write_sizing_model_with(
        &root,
        r#"    sizing:
      bindingParameters: ["base"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${base} + 10 * ${total-context} + ${prompt-cache-memory-mib} * MiB"
        hostMemory:
          unit: bytes
          equation: "${parallel-requests} * MiB"
"#,
        r#"        evidence: { level: FITTED }
        bindingSizing:
          - bindingId: "sized"
            parameters: { base: 1000 }
          - bindingId: "second"
            parameters: { base: 1000 }
"#,
        &format!(
            r#"      values:
{SIZING_ENGINE_CACHE_DEFAULT}    engineParameterVisibilityOverrides:
      - {{ parameterId: "prompt-cache-memory-mib", visibility: "PARAMETER_VISIBILITY_ADVANCED" }}
"#
        ),
    );
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        dotcore::model::engine::declaration_validator(),
    )
    .expect("synthetic sizing catalog");
    std::fs::remove_dir_all(root).expect("remove fixture catalog");
    catalog
}

fn synthetic_boolean_catalog(model: Model) -> Catalog {
    catalog_builder()
        .engine_validator(&ACCEPT_ENGINE_DECLARATIONS)
        .engine_release("engine.yaml", synthetic_boolean_engine_release())
        .model("model.yaml", model)
        .build()
        .expect("synthetic boolean catalog")
}

fn synthetic_boolean_engine_release() -> EngineRelease {
    let mut engine = synthetic_engine_release();
    engine
        .parameter_schema
        .as_mut()
        .expect("fixture schema")
        .parameters
        .push(dotcore_proto::dotcore::catalog::v1::ParameterDefinition {
            summary: "Summary.".into(),
            parameter_id: "feature-enabled".to_owned(),
            display_name: "Feature enabled".to_owned(),
            parameter_type: Some(
                dotcore_proto::dotcore::catalog::v1::parameter_definition::ParameterType::Boolean(
                    dotcore_proto::dotcore::catalog::v1::BooleanParameterSchema::default(),
                ),
            ),
            visibility: ParameterVisibility::Advanced as i32,
            description: "Enables the synthetic feature.".to_owned(),
            enabled_by_parameter_id: None,
            group_id: None,
        });
    engine
}

fn synthetic_boolean_model() -> Model {
    let mut model = synthetic_model();
    let profile = &mut model.profiles[0];
    profile
        .engine_parameter_defaults
        .as_mut()
        .expect("fixture defaults")
        .values
        .push(dotcore_proto::dotcore::catalog::v1::ParameterValue {
            parameter_id: "feature-enabled".to_owned(),
            value: Some(
                dotcore_proto::dotcore::catalog::v1::parameter_value::Value::Boolean(false),
            ),
        });
    model
}

/// Builds profile visibility overrides from parameter id and visibility pairs.
fn visibility_overrides(
    overrides: &[(&str, ParameterVisibility)],
) -> Vec<dotcore_proto::dotcore::catalog::v1::ParameterVisibilityOverride> {
    overrides
        .iter()
        .map(|(parameter_id, visibility)| {
            dotcore_proto::dotcore::catalog::v1::ParameterVisibilityOverride {
                parameter_id: (*parameter_id).to_owned(),
                visibility: *visibility as i32,
            }
        })
        .collect()
}

fn synthetic_engine_release() -> EngineRelease {
    dotcore_proto::yaml::from_str(
        r#"engineReleaseId: "fixture-engine"
engineKind: "ENGINE_KIND_LLAMA_CPP"
version: "fixture"
parameterSchema:
  schemaId: "fixture-shared"
  contextBehavior:
    shared:
      aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_UNUSED"
      whenFull: "CONTEXT_POOL_FULL_ACTIVE_REQUESTS_FAIL"
  parameters:
    - parameterId: "total-context"
      displayName: "Total context"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger:
        minimum: "512"
        maximum: "16777216"
        unit: "tokens"
      summary: "Summary."
    - parameterId: "context-per-request"
      displayName: "Context per request"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger:
        minimum: "512"
        maximum: "16777216"
        unit: "tokens"
        defaultValue: "8192"
      summary: "Summary."
    - parameterId: "parallel-requests"
      displayName: "Parallel requests"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger:
        minimum: "1"
        maximum: "64"
        unit: "requests"
        defaultValue: "4"
      summary: "Summary."
    - parameterId: "prompt-cache-memory-mib"
      displayName: "Prompt cache memory"
      visibility: "PARAMETER_VISIBILITY_HIDDEN"
      unsignedInteger:
        minimum: "0"
        maximum: "65536"
        unit: "MiB"
      summary: "Summary."
artifacts:
  - artifactId: "linux-amd64"
    oci:
      repository:
        registry:
          host: "example.invalid"
        name: "fixture/engine"
      digest:
        algorithm: "sha256"
        encoded: "1111111111111111111111111111111111111111111111111111111111111111"
    selectors:
      - platform: { operatingSystem: "linux", architecture: "amd64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
      - platform: { operatingSystem: "linux", architecture: "arm64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
"#,
    )
    .expect("synthetic engine release")
}

/// Builds a catalog holding the synthetic Linux release, `macos_release`, and a model with one
/// configuration and profile per release.
fn macos_catalog(macos_release: EngineRelease) -> Catalog {
    try_macos_catalog(macos_release).expect("synthetic macOS catalog")
}

fn try_macos_catalog(
    macos_release: EngineRelease,
) -> Result<Catalog, dotcore_catalog::CatalogError> {
    catalog_builder()
        .engine_validator(dotcore::model::engine::declaration_validator())
        .engine_release("engine.yaml", synthetic_engine_release())
        .engine_release("engine-macos.yaml", macos_release)
        .model("model.yaml", synthetic_two_release_model())
        .build()
}

/// A second llama.cpp release for darwin/arm64 whose one artifact is a development-source Nix
/// package; it shares the Linux release's parameter schema.
fn synthetic_macos_engine_release() -> EngineRelease {
    let mut release = synthetic_engine_release();
    release.engine_release_id = "fixture-engine-macos".to_owned();
    release.version = "fixture-macos".to_owned();
    release.artifacts = vec![
        dotcore_proto::yaml::from_str(
            r#"artifactId: "metal"
nix:
  flake: "self"
  package: "engines.llama-cpp.native"
  executable: "fixture-server"
selectors:
  - platform: { operatingSystem: "darwin", architecture: "arm64" }
    accelerators: ["apple"]
"#,
        )
        .expect("synthetic Nix engine artifact"),
    ];
    release
}

/// The synthetic model with a second configuration and profile approving the macOS release on the
/// `apple` hardware class.
fn synthetic_two_release_model() -> Model {
    let mut model = synthetic_model();
    let mut configuration = model.configurations[0].clone();
    configuration.configuration_id = "metal".to_owned();
    configuration.engine_artifacts = vec![EngineArtifactReference {
        engine_release_id: "fixture-engine-macos".to_owned(),
        engine_artifact_id: "metal".to_owned(),
    }];
    configuration.hardware_support = vec![HardwareSupport {
        hardware_class_id: "apple".to_owned(),
        hardware_requirements: None,
    }];
    let mut profile = model.profiles[0].clone();
    profile.profile_id = "metal".to_owned();
    profile.configuration_ids = vec!["metal".to_owned()];
    model.configurations.push(configuration);
    model.profiles.push(profile);
    model
}

/// Returns the catalog store paths a snapshot engine's Nix artifact retains.
fn retained_store_paths(
    engine: &dotcore_proto::dotcore::model::v1::ResolvedEngineArtifact,
) -> Vec<NixSystemStorePath> {
    match engine
        .artifact
        .as_ref()
        .and_then(|artifact| artifact.kind.as_ref())
    {
        Some(EngineArtifactKind::Nix(nix)) => nix.store_paths.clone(),
        _ => panic!("snapshot engine has no Nix artifact"),
    }
}

fn nix_artifact_mut(
    release: &mut EngineRelease,
) -> &mut dotcore_proto::dotcore::catalog::v1::NixArtifact {
    match release.artifacts[0].kind.as_mut() {
        Some(EngineArtifactKind::Nix(nix)) => nix,
        _ => panic!("synthetic macOS release has no Nix artifact"),
    }
}

fn darwin_store_path() -> NixSystemStorePath {
    NixSystemStorePath {
        system: "aarch64-darwin".to_owned(),
        store_path: PLACEHOLDER_STORE_PATH.to_owned(),
    }
}

fn default_configuration(catalog: &Catalog, profile_id: &str) -> LocalModelDeploymentConfiguration {
    let (binding_id, defaults) = catalog
        .local_defaults_for(&CatalogModelId("fixture-model".to_owned()), profile_id)
        .expect("profile defaults");
    LocalModelDeploymentConfiguration {
        model_artifact_binding_id: binding_id,
        engine_parameter_values: Some(defaults),
        ..Default::default()
    }
}

/// Reads the retained Nix engine back from a snapshot without the catalog: policy, store path,
/// source provenance, and platform.
fn retained_nix_engine(
    snapshot: &ModelDeploymentSnapshot,
) -> (
    ArtifactPreparationPolicy,
    String,
    ResolvedEngineSource,
    (String, String),
) {
    let engine = ResolvedModelLaunch::from_snapshot(snapshot)
        .expect("self-contained snapshot")
        .engine;
    (
        engine.preparation_policy,
        engine.launch_identity,
        engine.source,
        (
            engine.platform.operating_system,
            engine.platform.architecture,
        ),
    )
}

fn nvidia_selector(operating_system: &str, architecture: &str, variant: Option<&str>) -> Selector {
    Selector {
        platform: Some(OciPlatform {
            operating_system: operating_system.to_owned(),
            architecture: architecture.to_owned(),
            variant: variant.map(str::to_owned),
        }),
        accelerators: vec!["nvidia".to_owned()],
        minimum_nvidia_driver_major_version: 580,
        ..Default::default()
    }
}

fn apple_selector() -> Selector {
    Selector {
        platform: Some(OciPlatform {
            operating_system: "darwin".to_owned(),
            architecture: "arm64".to_owned(),
            variant: None,
        }),
        accelerators: vec!["apple".to_owned()],
        minimum_nvidia_driver_major_version: 0,
        ..Default::default()
    }
}

fn synthetic_model() -> Model {
    dotcore_proto::yaml::from_str(
        r#"modelId: "fixture-model"
displayName: "Fixture model"
version: "fixture"
maximumContextTokens: 262144
artifacts:
  - artifactId: "weights"
    weightQuantization: "FIXTURE"
    source:
      repository: "fixture/model"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "weights.gguf"
        provenanceDigest: "2222222222222222222222222222222222222222222222222222222222222222"
auxiliaryArtifacts:
  - auxiliaryArtifactId: "projector"
    source:
      repository: "fixture/model"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "projector.gguf"
        provenanceDigest: "3333333333333333333333333333333333333333333333333333333333333333"
configurations:
  - configurationId: "local"
    engineArtifacts:
      - engineReleaseId: "fixture-engine"
        engineArtifactId: "linux-amd64"
    artifactBindings:
      - bindingId: "default"
        modelArtifactId: "weights"
        auxiliaryArtifactIds: ["projector"]
    hardwareSupport:
      - hardwareClassId: "nvidia"
    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp:
        fixedSettings:
          gpuLayers: 1
          flashAttention: true
          visionProjector:
            auxiliaryArtifactId: "projector"
    executionCapabilities:
      supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"]
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT", "MODEL_INPUT_MODALITY_IMAGE"]
      imageInputCapacity: {}
profiles:
  - profileId: "balanced"
    configurationIds: ["local"]
    defaultModelArtifactBindingId: "default"
    engineParameterDefaults:
      values:
        - parameterId: "prompt-cache-memory-mib"
          unsignedInteger: "0"
"#,
    )
    .expect("synthetic model")
}

fn snapshot_file(path: &str, digest_character: char) -> HuggingFaceSnapshotFile {
    HuggingFaceSnapshotFile {
        path: path.to_owned(),
        provenance_digest: std::iter::repeat_n(digest_character, 64).collect(),
    }
}
fn set_file_path(
    source: Option<&mut dotcore_proto::dotcore::catalog::v1::HuggingFaceArtifactSource>,
    path: &str,
) {
    let Some(HuggingFaceContent::File(file)) =
        source.expect("Hugging Face source").content.as_mut()
    else {
        panic!("file source");
    };
    file.path = path.to_owned();
}

fn upstream_model_template() -> UpstreamModelTemplate {
    UpstreamModelTemplate {
        upstream_model_template_id: "openai-compatible".to_owned(),
        display_name: "OpenAI-compatible".to_owned(),
        wire_protocol: UpstreamWireProtocol::OpenaiCompatible as i32,
    }
}

fn first_upstream_model_template(snapshot: &ModelDeploymentSnapshot) -> UpstreamModelTemplate {
    match snapshot.source.as_ref() {
        Some(ModelDeploymentSnapshotSource::Upstream(upstream)) => upstream
            .upstream_model_template
            .clone()
            .expect("complete embedded upstream model template"),
        Some(ModelDeploymentSnapshotSource::Local(_)) | None => {
            panic!("upstream model snapshot")
        }
    }
}

/// Catalog builder with the shared `nvidia` and `apple` hardware classes synthetic models
/// reference.
fn catalog_builder() -> CatalogBuilder {
    CatalogBuilder::new()
        .hardware_class(
            "hardware-classes/nvidia.yaml",
            vendor_hardware_class("nvidia"),
        )
        .hardware_class(
            "hardware-classes/apple.yaml",
            vendor_hardware_class("apple"),
        )
}

/// Loads a synthetic oMLX release and a profile-shaped model sized from its total context and
/// prompt cache, with the shared hardware classes.
fn omlx_catalog() -> Catalog {
    const ENGINE: &str = r#"
engineReleaseId: "fixture-omlx"
engineKind: "ENGINE_KIND_OMLX"
version: "0.8.4"
parameterSchema:
  schemaId: "fixture-omlx-v1"
  contextBehavior: { requestShares: {} }
  parameters:
    - { parameterId: "total-context", summary: "Summary.", displayName: "Total context", visibility: "PARAMETER_VISIBILITY_BASIC", description: "total-context", unsignedInteger: { minimum: "512", unit: "tokens" } }
    - { parameterId: "context-per-request", summary: "Summary.", displayName: "Context per request", visibility: "PARAMETER_VISIBILITY_BASIC", description: "context-per-request", unsignedInteger: { minimum: "512", unit: "tokens", defaultValue: "32768" } }
    - { parameterId: "parallel-requests", summary: "Summary.", displayName: "Parallel requests", visibility: "PARAMETER_VISIBILITY_BASIC", description: "parallel-requests", unsignedInteger: { minimum: "1", unit: "requests", defaultValue: "2" } }
    - { parameterId: "prompt-cache-memory-mib", summary: "Summary.", displayName: "Prompt cache memory", visibility: "PARAMETER_VISIBILITY_ADVANCED", description: "prompt-cache-memory-mib", unsignedInteger: { minimum: "0", unit: "MiB", memoryPool: "MEMORY_POOL_HOST" } }
artifacts:
  - artifactId: "metal"
    nix: { flake: "self", package: "engines.omlx.native", executable: "omlx-launcher" }
    selectors:
      - platform: { operatingSystem: "darwin", architecture: "arm64" }
        accelerators: ["apple"]
"#;
    const MODEL: &str = r#"
modelId: "fixture-omlx-model"
displayName: "Fixture oMLX model"
version: "1"
maximumContextTokens: 262144
artifacts:
  - artifactId: "fixture-mlx-4bit"
    weightQuantization: "4bit"
    source:
      repository: "dotcore/fixture-mlx-4bit"
      revision: "0123456789abcdef0123456789abcdef01234567"
      snapshot:
        files:
          - { path: "config.json", provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82" }
          - { path: "model.safetensors", provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82" }
          - { path: "tokenizer.json", provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82" }
configurations:
  - configurationId: "omlx-apple"
    engineArtifacts: [{ engineReleaseId: "fixture-omlx", engineArtifactId: "metal" }]
    artifactBindings: [{ bindingId: "fixture-mlx-4bit", modelArtifactId: "fixture-mlx-4bit" }]
    sizing:
      parameters: { baseBytes: 3000000000, bytesPerKvToken: 1000 }
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + ${bytesPerKvToken} * ${total-context}"
        hostMemory:
          unit: bytes
          equation: "${prompt-cache-memory-mib} * MiB"
    hardwareSupport:
      - hardwareClassId: "apple"
        hardwareRequirements: { minimumSystemMemoryBytes: "16000000000" }
        evidence:
          level: FITTED
        bindingSizing: [{ bindingId: "fixture-mlx-4bit" }]
    engineConfiguration:
      engineKind: "ENGINE_KIND_OMLX"
      omlx: { fixedSettings: { promptCacheMibParameterId: "prompt-cache-memory-mib" } }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ["INFERENCE_REQUEST_KIND_CHAT"]
    inputCapabilities: { supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }
profiles:
  - profileId: "omlx-4bit"
    displayName: "4-bit oMLX"
    description: "Runs the fixture through oMLX."
    configurationIds: ["omlx-apple"]
    defaultModelArtifactBindingId: "fixture-mlx-4bit"
    engineParameterDefaults:
      values: [{ parameterId: "prompt-cache-memory-mib", unsignedInteger: "2048" }]
"#;

    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    std::fs::write(root.join("engines/omlx.yaml"), ENGINE).expect("oMLX engine release");
    std::fs::write(root.join("models/omlx.yaml"), MODEL).expect("oMLX model");
    dotcore_catalog::test_support::write_hardware_classes(&root);
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        dotcore::model::engine::declaration_validator(),
    )
    .expect("oMLX catalog");
    std::fs::remove_dir_all(&root).expect("catalog root cleanup");
    catalog
}

/// Each repository profile's engine build on each platform and hardware class it resolves on:
/// `<model>/<profile> <platform> <class>: <engine version> <engine artifact>`.
const RESOLUTION_TABLE: &[&str] = &[
    "bonsai-2-5-27b/q2 darwin/arm64 apple: b12359 metal",
    "bonsai-2-5-27b/q2 linux/amd64 nvidia-dedicated: b12359 cuda13",
    "bonsai-2-5-27b/q2 linux/amd64 nvidia-unified: b12359 cuda13",
    "bonsai-2-5-27b/q2 linux/arm64 nvidia-dedicated: b12359 cuda13",
    "bonsai-2-5-27b/q2 linux/arm64 nvidia-unified: b12359 cuda13",
    "clef-flash/q4-k-m darwin/arm64 apple: b12359 metal",
    "clef-flash/q4-k-m linux/amd64 nvidia-dedicated: b12359 cuda13",
    "clef-flash/q4-k-m linux/amd64 nvidia-unified: b12359 cuda13",
    "clef-flash/q4-k-m linux/arm64 nvidia-dedicated: b12359 cuda13",
    "clef-flash/q4-k-m linux/arm64 nvidia-unified: b12359 cuda13",
    "clef-flash/q8-0 darwin/arm64 apple: b12359 metal",
    "clef-flash/q8-0 linux/amd64 nvidia-dedicated: b12359 cuda13",
    "clef-flash/q8-0 linux/amd64 nvidia-unified: b12359 cuda13",
    "clef-flash/q8-0 linux/arm64 nvidia-dedicated: b12359 cuda13",
    "clef-flash/q8-0 linux/arm64 nvidia-unified: b12359 cuda13",
    "daisy-rose-27b/nvfp4 linux/amd64 nvidia-dedicated: v0.34.0 linux-amd64-cuda",
    "daisy-rose-27b/nvfp4 linux/amd64 nvidia-unified: v0.34.0 linux-amd64-cuda",
    "daisy-rose-27b/nvfp4 linux/arm64 nvidia-dedicated: v0.34.0 linux-arm64-cuda",
    "daisy-rose-27b/nvfp4 linux/arm64 nvidia-unified: v0.34.0 linux-arm64-cuda",
    "gemma-4-12b-it-qat/gpu darwin/arm64 apple: b12774 metal",
    "gemma-4-12b-it-qat/gpu linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-12b-it-qat/gpu linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-12b-it-qat/gpu linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-12b-it-qat/gpu linux/arm64 nvidia-unified: b12774 cuda13",
    "gemma-4-26b-a4b-it/nvfp4 linux/amd64 nvidia: v0.34.0 linux-amd64-cuda",
    "gemma-4-26b-a4b-it/nvfp4 linux/arm64 nvidia: v0.34.0 linux-arm64-cuda",
    "gemma-4-26b-a4b-it/q3-xl darwin/arm64 apple: b12774 metal",
    "gemma-4-26b-a4b-it/q3-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-26b-a4b-it/q3-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-26b-a4b-it/q3-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-26b-a4b-it/q3-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "gemma-4-26b-a4b-it/q4-xl darwin/arm64 apple: b12774 metal",
    "gemma-4-26b-a4b-it/q4-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-26b-a4b-it/q4-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-26b-a4b-it/q4-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-26b-a4b-it/q4-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "gemma-4-26b-a4b-it/q5-xl darwin/arm64 apple: b12774 metal",
    "gemma-4-26b-a4b-it/q5-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-26b-a4b-it/q5-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-26b-a4b-it/q5-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-26b-a4b-it/q5-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "gemma-4-31b-it/nvfp4 linux/amd64 nvidia: v0.34.0 linux-amd64-cuda",
    "gemma-4-31b-it/nvfp4 linux/arm64 nvidia: v0.34.0 linux-arm64-cuda",
    "gemma-4-31b-it/q3-xl darwin/arm64 apple: b12774 metal",
    "gemma-4-31b-it/q3-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-31b-it/q3-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-31b-it/q3-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-31b-it/q3-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "gemma-4-31b-it/q4-xl darwin/arm64 apple: b12774 metal",
    "gemma-4-31b-it/q4-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-31b-it/q4-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-31b-it/q4-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-31b-it/q4-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "gemma-4-31b-it/q5-xl darwin/arm64 apple: b12774 metal",
    "gemma-4-31b-it/q5-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-31b-it/q5-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-31b-it/q5-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-31b-it/q5-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "gemma-4-e2b/fast-start darwin/arm64 apple: b12774 metal",
    "gemma-4-e2b/fast-start linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-e2b/fast-start linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-e2b/fast-start linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-e2b/fast-start linux/arm64 nvidia-unified: b12774 cuda13",
    "gemma-4-e2b/higher-precision darwin/arm64 apple: b12774 metal",
    "gemma-4-e2b/higher-precision linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-e2b/higher-precision linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-e2b/higher-precision linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-e2b/higher-precision linux/arm64 nvidia-unified: b12774 cuda13",
    "gemma-4-e4b-it-qat/gpu darwin/arm64 apple: b12774 metal",
    "gemma-4-e4b-it-qat/gpu linux/amd64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-e4b-it-qat/gpu linux/amd64 nvidia-unified: b12774 cuda13",
    "gemma-4-e4b-it-qat/gpu linux/arm64 nvidia-dedicated: b12774 cuda13",
    "gemma-4-e4b-it-qat/gpu linux/arm64 nvidia-unified: b12774 cuda13",
    "inkling-2-mini/nvfp4 linux/amd64 nvidia: 0.34.1rc1.dev100+gc2cc003c5 linux-amd64-cuda",
    "inkling-2-mini/nvfp4 linux/arm64 nvidia: 0.34.1rc1.dev100+gc2cc003c5 linux-arm64-cuda",
    "inkling-2-mini/strata-sq-10 linux/amd64 nvidia-gb202: 0.2.23 linux-amd64-cuda",
    "inkling-2-mini/strata-sq-10 linux/arm64 nvidia-gb10: 0.2.23 linux-arm64-cuda",
    "inkling-2-mini/strata-sq-15 linux/amd64 nvidia-gb202: 0.2.23 linux-amd64-cuda",
    "inkling-2-mini/strata-sq-15 linux/arm64 nvidia-gb10: 0.2.23 linux-arm64-cuda",
    "inkling-2-mini/strata-sq-20 linux/amd64 nvidia-gb202: 0.2.23 linux-amd64-cuda",
    "inkling-2-mini/strata-sq-20 linux/arm64 nvidia-gb10: 0.2.23 linux-arm64-cuda",
    "muse-glimmer-30b/q3-xl darwin/arm64 apple: b12774 metal",
    "muse-glimmer-30b/q3-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "muse-glimmer-30b/q3-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "muse-glimmer-30b/q3-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "muse-glimmer-30b/q3-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "muse-glimmer-30b/q4-xl darwin/arm64 apple: b12774 metal",
    "muse-glimmer-30b/q4-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "muse-glimmer-30b/q4-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "muse-glimmer-30b/q4-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "muse-glimmer-30b/q4-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "muse-glimmer-30b/q5-xl darwin/arm64 apple: b12774 metal",
    "muse-glimmer-30b/q5-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "muse-glimmer-30b/q5-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "muse-glimmer-30b/q5-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "muse-glimmer-30b/q5-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q3-iq3-s linux/amd64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q3-iq3-s linux/amd64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q3-iq3-s linux/arm64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q3-iq3-s linux/arm64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q4-k-m linux/amd64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q4-k-m linux/amd64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q4-k-m linux/arm64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q4-k-m linux/arm64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q5-k-m linux/amd64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q5-k-m linux/amd64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q5-k-m linux/arm64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q5-k-m linux/arm64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q6-k linux/amd64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q6-k linux/amd64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q6-k linux/arm64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q6-k linux/arm64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q8-0 linux/amd64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q8-0 linux/amd64 nvidia-unified: b12774 cuda13",
    "nanbeige-4-3-33b/q8-0 linux/arm64 nvidia-dedicated: b12774 cuda13",
    "nanbeige-4-3-33b/q8-0 linux/arm64 nvidia-unified: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q3-xl darwin/arm64 apple: b12774 metal",
    "nemotron-3-5-lightning-30b-a3b/q3-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q3-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q3-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q3-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q4-xl darwin/arm64 apple: b12774 metal",
    "nemotron-3-5-lightning-30b-a3b/q4-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q4-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q4-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q4-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q5-xl darwin/arm64 apple: b12774 metal",
    "nemotron-3-5-lightning-30b-a3b/q5-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q5-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q5-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "nemotron-3-5-lightning-30b-a3b/q5-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "ornith-1-5-35b-a3b/fp8 linux/amd64 nvidia: v0.34.0 linux-amd64-cuda",
    "ornith-1-5-35b-a3b/fp8 linux/arm64 nvidia: v0.34.0 linux-arm64-cuda",
    "ornith-1-5-35b-a3b/nvfp4 linux/amd64 nvidia: v0.34.0 linux-amd64-cuda",
    "ornith-1-5-35b-a3b/nvfp4 linux/arm64 nvidia: v0.34.0 linux-arm64-cuda",
    "ornith-1-5-35b-a3b/q4-k-m darwin/arm64 apple: b12774 metal",
    "ornith-1-5-35b-a3b/q4-k-m linux/amd64 nvidia-dedicated: b12774 cuda13",
    "ornith-1-5-35b-a3b/q4-k-m linux/amd64 nvidia-unified: b12774 cuda13",
    "ornith-1-5-35b-a3b/q4-k-m linux/arm64 nvidia-dedicated: b12774 cuda13",
    "ornith-1-5-35b-a3b/q4-k-m linux/arm64 nvidia-unified: b12774 cuda13",
    "ornith-1-5-35b-a3b/q5-k-m darwin/arm64 apple: b12774 metal",
    "ornith-1-5-35b-a3b/q5-k-m linux/amd64 nvidia-dedicated: b12774 cuda13",
    "ornith-1-5-35b-a3b/q5-k-m linux/amd64 nvidia-unified: b12774 cuda13",
    "ornith-1-5-35b-a3b/q5-k-m linux/arm64 nvidia-dedicated: b12774 cuda13",
    "ornith-1-5-35b-a3b/q5-k-m linux/arm64 nvidia-unified: b12774 cuda13",
    "ornith-1-5-35b-a3b/q6-k darwin/arm64 apple: b12774 metal",
    "ornith-1-5-35b-a3b/q6-k linux/amd64 nvidia-dedicated: b12774 cuda13",
    "ornith-1-5-35b-a3b/q6-k linux/amd64 nvidia-unified: b12774 cuda13",
    "ornith-1-5-35b-a3b/q6-k linux/arm64 nvidia-dedicated: b12774 cuda13",
    "ornith-1-5-35b-a3b/q6-k linux/arm64 nvidia-unified: b12774 cuda13",
    "ornith-1-5-35b-a3b/q8-0 darwin/arm64 apple: b12774 metal",
    "ornith-1-5-35b-a3b/q8-0 linux/amd64 nvidia-dedicated: b12774 cuda13",
    "ornith-1-5-35b-a3b/q8-0 linux/amd64 nvidia-unified: b12774 cuda13",
    "ornith-1-5-35b-a3b/q8-0 linux/arm64 nvidia-dedicated: b12774 cuda13",
    "ornith-1-5-35b-a3b/q8-0 linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-5-4b/q3-xl darwin/arm64 apple: b12774 metal",
    "qwen3-5-4b/q3-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-4b/q3-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-5-4b/q3-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-4b/q3-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-5-4b/q4-xl darwin/arm64 apple: b12774 metal",
    "qwen3-5-4b/q4-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-4b/q4-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-5-4b/q4-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-4b/q4-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-5-4b/q5-xl darwin/arm64 apple: b12774 metal",
    "qwen3-5-4b/q5-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-4b/q5-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-5-4b/q5-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-4b/q5-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-5-9b/omlx-4bit darwin/arm64 apple: 0.8.4 metal",
    "qwen3-5-9b/q3-xl darwin/arm64 apple: b12774 metal",
    "qwen3-5-9b/q3-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-9b/q3-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-5-9b/q3-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-9b/q3-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-5-9b/q4-xl darwin/arm64 apple: b12774 metal",
    "qwen3-5-9b/q4-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-9b/q4-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-5-9b/q4-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-9b/q4-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-5-9b/q5-xl darwin/arm64 apple: b12774 metal",
    "qwen3-5-9b/q5-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-9b/q5-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-5-9b/q5-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-5-9b/q5-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-6-35b-a3b/nvfp4 linux/amd64 nvidia: v0.34.0 linux-amd64-cuda",
    "qwen3-6-35b-a3b/nvfp4 linux/arm64 nvidia: v0.34.0 linux-arm64-cuda",
    "qwen3-6-35b-a3b/omlx-4bit darwin/arm64 apple: 0.8.4 metal",
    "qwen3-6-35b-a3b/q3-xl darwin/arm64 apple: b12774 metal",
    "qwen3-6-35b-a3b/q3-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-6-35b-a3b/q3-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-6-35b-a3b/q3-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-6-35b-a3b/q3-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-6-35b-a3b/q4-xl darwin/arm64 apple: b12774 metal",
    "qwen3-6-35b-a3b/q4-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-6-35b-a3b/q4-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-6-35b-a3b/q4-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-6-35b-a3b/q4-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-6-35b-a3b/q5-xl darwin/arm64 apple: b12774 metal",
    "qwen3-6-35b-a3b/q5-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-6-35b-a3b/q5-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-6-35b-a3b/q5-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-6-35b-a3b/q5-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-6-35b-a3b/strata-q4-xl linux/amd64 nvidia-gb202: 0.2.23 linux-amd64-cuda",
    "qwen3-6-35b-a3b/strata-q4-xl linux/arm64 nvidia-gb10: 0.2.23 linux-arm64-cuda",
    "qwen3-6-35b-a3b/strata-q6-xl linux/amd64 nvidia-gb202: 0.2.23 linux-amd64-cuda",
    "qwen3-6-35b-a3b/strata-q6-xl linux/arm64 nvidia-gb10: 0.2.23 linux-arm64-cuda",
    "qwen3-6-35b-a3b/strata-q8 linux/amd64 nvidia-gb202: 0.2.23 linux-amd64-cuda",
    "qwen3-6-35b-a3b/strata-q8 linux/arm64 nvidia-gb10: 0.2.23 linux-arm64-cuda",
    "qwen3-8-27b/ninfer-nvfp4 linux/amd64 nvidia-gb202: 40dec5f linux-amd64-cuda",
    "qwen3-8-27b/nvfp4 linux/amd64 nvidia: v0.34.0 linux-amd64-cuda",
    "qwen3-8-27b/nvfp4 linux/arm64 nvidia: v0.34.0 linux-arm64-cuda",
    "qwen3-8-27b/q3-xl darwin/arm64 apple: b12774 metal",
    "qwen3-8-27b/q3-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-8-27b/q3-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-8-27b/q3-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-8-27b/q3-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-8-27b/q3-xl-q8-kv darwin/arm64 apple: b12774 metal",
    "qwen3-8-27b/q3-xl-q8-kv linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-8-27b/q3-xl-q8-kv linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-8-27b/q3-xl-q8-kv linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-8-27b/q3-xl-q8-kv linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-8-27b/q4-xl darwin/arm64 apple: b12774 metal",
    "qwen3-8-27b/q4-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-8-27b/q4-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-8-27b/q4-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-8-27b/q4-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-8-27b/q5-xl darwin/arm64 apple: b12774 metal",
    "qwen3-8-27b/q5-xl linux/amd64 nvidia-dedicated: b12774 cuda13",
    "qwen3-8-27b/q5-xl linux/amd64 nvidia-unified: b12774 cuda13",
    "qwen3-8-27b/q5-xl linux/arm64 nvidia-dedicated: b12774 cuda13",
    "qwen3-8-27b/q5-xl linux/arm64 nvidia-unified: b12774 cuda13",
    "qwen3-8-flash-next/iq2-xs linux/amd64 nvidia-gb202: 0.2.23 linux-amd64-cuda",
    "qwen3-8-flash-next/iq3-s linux/amd64 nvidia-gb202: 0.2.23 linux-amd64-cuda",
    "qwen3-8-flash-next/iq3-s linux/arm64 nvidia-gb10: 0.2.23 linux-arm64-cuda",
    "qwen3-8-flash-next/nvfp4 linux/amd64 nvidia-gb202: 0.2.23 linux-amd64-cuda",
    "qwen3-8-flash-next/nvfp4 linux/arm64 nvidia-gb10: 0.2.23 linux-arm64-cuda",
];
