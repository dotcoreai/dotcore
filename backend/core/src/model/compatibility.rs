//! Reports which catalog model profiles can run on which configured model execution targets, so
//! the console can filter and explain profile choices before anything is deployed.
//!
//! Each profile is resolved with its defaults through the same launch resolution that deployment
//! admission uses, so the answer agrees with what admission would accept at that moment. The
//! result is advisory: it admits, reserves, and places nothing, and a target without fresh
//! observations reads as unknown rather than judged on its configuration alone. Each profile is
//! also sized for an optional sizing scenario, and each profile that runs gets a memory fit, the
//! largest total context that fits, and the total context a deployment of it starts from. Memory
//! that deployments still starting on a node are expected to take counts as taken there, so a
//! second read right after a deploy doesn't offer the same memory again.

use std::{collections::BTreeMap, time::SystemTime};

use dotcore_catalog::{Catalog, CatalogModelId, EngineReleasePick};
use dotcore_domain::MemoryArchitecture;
use dotcore_domain::WorkloadArtifactKind;
use dotcore_proto::dotcore::{
    catalog::v1::{HardwareRequirements, Model, ModelProfile, OciPlatform, Selector},
    deployment::v1::{ExactPlacement, accelerator_memory_observation},
    model::v1::{
        ListModelProfileCompatibilityResponse, LocalModelDeploymentAdvisory,
        LocalModelDeploymentConfiguration, ModelCompatibilityReason, ModelCompatibilityReasonCode,
        ModelCompatibilityStatus, ModelProfileCompatibility, StartingTotalContextSource,
        TargetCompatibility, model_deployment_snapshot,
    },
    site::v1::ExecutionTarget,
};
use dotcore_site::node::target_inventory::TargetCapabilityInventory;
use tracing::{debug, warn};

use crate::{
    capacity::{
        Estimate, NodeWorkloads, StartingTotalContext, Workload, WorkloadKey, WorkloadPhase,
    },
    hardware::selection::{
        HardwareClassSelectionError, SelectedTargetCapabilities, TargetCapabilitySelectionError,
        select_last_observed_target_capabilities, select_target_capabilities,
    },
    model::{
        advisory::local_deployment_advisories,
        engine::{
            EngineIntegrationRegistry, engine_artifact_kinds, started_context::overcommit_message,
        },
        engine_artifact_selection::{EngineArtifactSelectionError, engine_artifact_kind},
        memory_evidence::ProjectedDeployment,
        resolution::{
            ModelLaunchResolutionError, apply_profile_defaults,
            resolve_local_launch_on_selected_target, select_profile_configuration,
        },
        sizing_scenario::{
            ProfileSizing, SizingScenario, TargetMemoryFit, size_profile, target_memory_fit,
        },
    },
};

/// Evaluates every profile of `models` on every target in `targets`, which must be configured
/// model execution targets, and sizes each profile for `scenario`, or its defaults without one.
/// `inventory` is the current target observation, or none when it couldn't be read, which makes
/// every target unknown; `workloads` holds what the deployments of each node hold of its memory.
/// Targets are ordered by node then target identifier, profile sizings by catalog model then
/// profile declaration order, and entries by profile then target.
pub(crate) fn evaluate_profile_compatibility(
    catalog: &Catalog,
    models: &[Model],
    targets: &[ExecutionTarget],
    scenario: Option<&SizingScenario>,
    inventory: Option<&TargetCapabilityInventory>,
    workloads: &NodeWorkloads,
) -> ListModelProfileCompatibilityResponse {
    let checked = check_targets(targets, inventory, workloads, StaleTargets::Fail);
    let mut response = ListModelProfileCompatibilityResponse {
        targets: checked.iter().map(target_compatibility).collect(),
        ..Default::default()
    };

    let registry = EngineIntegrationRegistry::production();
    for model in models {
        let model_id = CatalogModelId(model.model_id.clone());
        for profile in &model.profiles {
            let sizing = size_profile(catalog, model, profile, scenario);
            for checked in &checked {
                let Ok(selected) = &checked.check else {
                    continue;
                };
                let request = ProfileRequest {
                    model_id: &model_id,
                    profile,
                    sizing: &sizing,
                    extra_minimums: None,
                };
                let evaluation =
                    evaluate_profile(catalog, &registry, &request, checked.target, selected);
                let configuration_id = match &evaluation {
                    ProfileEvaluation::Runs(running) => running.configuration_id.clone(),
                    ProfileEvaluation::Fails(_) => {
                        picked_configuration_id(catalog, &model_id, profile, selected)
                    }
                };
                response.entries.push(profile_compatibility(
                    &model_id,
                    profile,
                    checked.target,
                    evaluation,
                    configuration_id,
                ));
            }
            response.profiles.push(sizing.sizing);
        }
    }
    response
}

/// One configured model execution target after the checks every profile on it shares.
pub(crate) struct CheckedTarget<'a> {
    pub(crate) target: &'a ExecutionTarget,

    /// The target's fresh capabilities, with what its node's workloads hold of its memory, or the
    /// status and reason that keep every profile from being judged there.
    pub(crate) check: Result<SelectedTargetCapabilities, Failure>,

    /// Whether the target stopped reporting and its check used its last observations instead.
    pub(crate) unreachable: bool,

    /// When the target's runtime last reported its platform.
    observed_at: Option<SystemTime>,
}

/// A status other than runs, with the typed reason for it.
pub(crate) type Failure = (ModelCompatibilityStatus, ModelCompatibilityReason);

/// What target checks do with a target whose platform or accelerator observations are stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StaleTargets {
    /// The target fails its check, as admission would.
    Fail,

    /// The target is checked on its last observations and marked unreachable.
    UseLastObserved,
}

/// Confirms each target's capabilities from `inventory` and counts in its pools what
/// `workloads` hold of its node's memory, ordered by node then target identifier. A missing
/// inventory leaves every target unknown; `stale` says what happens to a target that stopped
/// reporting.
pub(crate) fn check_targets<'a>(
    targets: &'a [ExecutionTarget],
    inventory: Option<&TargetCapabilityInventory>,
    workloads: &NodeWorkloads,
    stale: StaleTargets,
) -> Vec<CheckedTarget<'a>> {
    let mut targets = targets.iter().collect::<Vec<_>>();
    targets.sort_by(|left, right| {
        (&left.site_node_id, &left.execution_target_id)
            .cmp(&(&right.site_node_id, &right.execution_target_id))
    });
    targets
        .into_iter()
        .map(|target| {
            let mut unreachable = false;
            let check = match inventory {
                Some(inventory) => match select_target_capabilities(target, inventory) {
                    Err(
                        TargetCapabilitySelectionError::StalePlatform { .. }
                        | TargetCapabilitySelectionError::StaleAccelerator { .. },
                    ) if stale == StaleTargets::UseLastObserved => {
                        unreachable = true;
                        select_last_observed_target_capabilities(target, inventory)
                    }
                    selected => selected,
                }
                .map_err(|error| target_failure(&error)),
                None => Err((
                    ModelCompatibilityStatus::Unknown,
                    reason(ModelCompatibilityReasonCode::TargetNotReporting),
                )),
            };
            let check = check.map(|mut selected| {
                if let Some(workloads) = workloads.get(&target.site_node_id) {
                    selected.capacity =
                        std::mem::take(&mut selected.capacity).with_workloads(workloads);
                }
                selected
            });
            CheckedTarget {
                target,
                check,
                unreachable,
                observed_at: inventory
                    .and_then(|inventory| inventory.for_target(&target.execution_target_id))
                    .and_then(|capabilities| capabilities.platform_observed_at),
            }
        })
        .collect()
}

/// What one profile gives on one target that passed the target-level checks.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ProfileEvaluation {
    /// The profile resolves there, with its memory fit.
    Runs(RunningProfile),

    /// The profile can't run there, or whether it can is unknown.
    Fails(Failure),
}

/// A profile that resolves on a target, with its advisories and advisory memory fit.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunningProfile {
    pub(crate) advisories: Vec<LocalModelDeploymentAdvisory>,

    /// Profile configuration the launch resolved to.
    pub(crate) configuration_id: String,

    /// Hardware class the launch resolved to.
    pub(crate) hardware_class_id: String,

    pub(crate) fit: TargetMemoryFit,
}

/// One model profile to evaluate on targets, with its target-independent sizing.
pub(crate) struct ProfileRequest<'a> {
    pub(crate) model_id: &'a CatalogModelId,

    pub(crate) profile: &'a ModelProfile,

    pub(crate) sizing: &'a ProfileSizing,

    /// Memory minimums the caller adds on top of the configuration's own, such as a model
    /// recommendation's; none adds nothing.
    pub(crate) extra_minimums: Option<&'a HardwareRequirements>,
}

/// Resolves one profile with its defaults and default artifact binding on one target that passed
/// the target-level checks with the capabilities `selected`, then judges the memory fit of its
/// sizing there when it runs, under the configuration's minimums and the request's extra ones.
pub(crate) fn evaluate_profile(
    catalog: &Catalog,
    registry: &EngineIntegrationRegistry,
    request: &ProfileRequest<'_>,
    target: &ExecutionTarget,
    selected: &SelectedTargetCapabilities,
) -> ProfileEvaluation {
    let ProfileRequest {
        model_id,
        profile,
        sizing,
        extra_minimums,
    } = *request;
    let defaults = apply_profile_defaults(
        catalog,
        model_id,
        &profile.profile_id,
        &LocalModelDeploymentConfiguration::default(),
    );
    let resolved = defaults.and_then(|configuration| {
        resolve_local_launch_on_selected_target(
            catalog,
            model_id,
            &profile.profile_id,
            &configuration,
            target,
            selected,
            None,
        )
        .and_then(|resolution| resolution.into_snapshot())
    });
    let snapshot = match resolved {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return ProfileEvaluation::Fails(profile_failure(
                catalog, model_id, profile, target, &error,
            ));
        }
    };

    // An advisory failure never hides that the profile runs.
    let advisories = local_deployment_advisories(registry, &snapshot)
        .inspect_err(|error| {
            warn!(
                model_id = %model_id.0,
                profile_id = %profile.profile_id,
                execution_target_id = %target.execution_target_id,
                error = %format!("{error:#}"),
                "profile compatibility advisories failed"
            );
        })
        .unwrap_or_default();
    let fit = target_memory_fit(catalog, sizing, &snapshot, selected, extra_minimums);
    ProfileEvaluation::Runs(RunningProfile {
        advisories,
        configuration_id: snapshot.configuration_id.clone(),
        hardware_class_id: snapshot
            .hardware_support
            .map(|support| support.hardware_class_id)
            .unwrap_or_default(),
        fit,
    })
}

/// Returns the local deployments of each node as workloads holding its memory, in deployment
/// order: each with its resolved estimate on its target's devices and its node's host memory, the
/// accelerator memory its node attributes to it, and the phase its node evidence decides, which
/// says whether it claims its estimate, holds its measured use or holds only what is attributed
/// to it. A deployment no node hosts holds nothing.
pub(crate) fn node_workloads(
    deployments: &[ProjectedDeployment],
    inventory: Option<&TargetCapabilityInventory>,
) -> NodeWorkloads {
    let mut workloads = NodeWorkloads::new();
    for ProjectedDeployment { deployment, memory } in deployments {
        let Some(phase) = memory.map(|evidence| evidence.phase()) else {
            continue;
        };
        let memory = deployment
            .accelerator_memory
            .as_ref()
            .and_then(|memory| memory.result.as_ref());
        let local = match deployment
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.source.as_ref())
        {
            Some(model_deployment_snapshot::Source::Local(local)) => local,
            _ => continue,
        };
        let (Some(placement), Some(selected_target)) = (
            deployment
                .intent
                .as_ref()
                .and_then(|intent| intent.placement.as_ref()),
            local.selected_target.as_ref(),
        ) else {
            continue;
        };
        let Some(memory_architecture) =
            MemoryArchitecture::from_proto(selected_target.accelerator_memory_architecture())
        else {
            continue;
        };
        let device_ids = inventory
            .and_then(|inventory| inventory.for_target(&placement.execution_target_id))
            .and_then(|capabilities| capabilities.accelerator_device_ids.clone())
            .unwrap_or_default();
        let attributed = match memory {
            Some(accelerator_memory_observation::Result::Available(usage)) => Some(
                usage
                    .devices
                    .iter()
                    .filter(|device| device.managed_node_id == placement.site_node_id)
                    .map(|device| (device.device_id.clone(), device.used_memory_bytes))
                    .collect::<BTreeMap<_, _>>(),
            )
            .filter(|attributed| !attributed.is_empty()),
            _ => None,
        };
        workloads
            .entry(placement.site_node_id.clone())
            .or_default()
            .push(Workload {
                key: WorkloadKey::inference(deployment.model_deployment_id.clone()),
                phase,
                expects_use: phase != WorkloadPhase::Other,
                memory_architecture,
                device_ids,
                estimate: local
                    .sizing
                    .as_ref()
                    .map(|sizing| Estimate {
                        accelerator_bytes: sizing.accelerator_memory_bytes,
                        host_bytes: sizing.host_memory_bytes,
                    })
                    .unwrap_or_default(),
                claim_while_running: local
                    .sizing
                    .as_ref()
                    .is_some_and(|sizing| sizing.claim_while_running),
                attributed,
            });
    }
    workloads
}

/// The compatibility read's status of one checked target.
fn target_compatibility(checked: &CheckedTarget<'_>) -> TargetCompatibility {
    let (status, reason) = match &checked.check {
        Ok(_) => (ModelCompatibilityStatus::Runs, None),
        Err((status, reason)) => (*status, Some(reason.clone())),
    };
    TargetCompatibility {
        target: Some(placement(checked.target)),
        status: status as i32,
        reason,
        observed_at: checked
            .observed_at
            .map(dotcore_proto::timestamp::timestamp_from),
    }
}

/// The compatibility read's entry for one profile's evaluation on one target, naming the profile
/// configuration picked there, if any.
fn profile_compatibility(
    model_id: &CatalogModelId,
    profile: &ModelProfile,
    target: &ExecutionTarget,
    evaluation: ProfileEvaluation,
    configuration_id: String,
) -> ModelProfileCompatibility {
    let mut entry = ModelProfileCompatibility {
        model_id: model_id.0.clone(),
        profile_id: profile.profile_id.clone(),
        target: Some(placement(target)),
        configuration_id,
        ..Default::default()
    };
    match evaluation {
        ProfileEvaluation::Runs(running) => {
            let fit = running.fit;
            entry.set_status(ModelCompatibilityStatus::Runs);
            entry.advisories = running
                .advisories
                .into_iter()
                .map(|advisory| advisory as i32)
                .collect();
            entry.hardware_class_id = running.hardware_class_id;
            entry.set_memory_fit(fit.memory_fit);
            entry.set_free_memory_fit(fit.free_memory_fit);
            entry.set_unsupported_reason(fit.unsupported_reason);
            entry.largest_total_context_tokens = fit.largest_total_context_tokens;
            entry.all_at_once_context_tokens_per_request =
                fit.all_at_once_context_tokens_per_request;
            if let Some(starting) = fit.starting_context {
                entry.starting_context_tokens_per_request = starting
                    .lowered
                    .then_some(starting.context_tokens_per_request);
                entry.starting_total_context_tokens = Some(starting.total_context.tokens());
                entry.set_starting_total_context_source(match starting.total_context {
                    StartingTotalContext::LargestFit(_) => StartingTotalContextSource::LargestFit,
                    StartingTotalContext::DerivedTotal(_) => {
                        StartingTotalContextSource::DerivedTotal
                    }
                    StartingTotalContext::Requested(_) => StartingTotalContextSource::ScenarioTotal,
                });
                entry.starting_overcommit = starting.overcommit.map(overcommit_message);
            }
        }
        ProfileEvaluation::Fails((status, reason)) => {
            entry.set_status(status);
            entry.reason = Some(reason);
        }
    }
    entry
}

/// The configuration of the profile its default binding picks on the target, even when the
/// profile then can't run there; empty when none matches.
fn picked_configuration_id(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile: &ModelProfile,
    selected: &SelectedTargetCapabilities,
) -> String {
    select_profile_configuration(
        catalog,
        model_id,
        &profile.profile_id,
        &profile.default_model_artifact_binding_id,
        &EngineReleasePick::default(),
        selected,
    )
    .map(|declarations| declarations.configuration.configuration_id)
    .unwrap_or_default()
}

/// Maps a resolution failure of one profile on one target to its status and typed reason.
fn profile_failure(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile: &ModelProfile,
    target: &ExecutionTarget,
    error: &ModelLaunchResolutionError,
) -> (ModelCompatibilityStatus, ModelCompatibilityReason) {
    let cannot_run = |reason| (ModelCompatibilityStatus::CannotRun, reason);
    match error {
        // Observations can expire between the target-level check and resolution.
        ModelLaunchResolutionError::TargetCapability(error) => target_failure(error),
        ModelLaunchResolutionError::EngineArtifactSelection(
            EngineArtifactSelectionError::NoMatch { .. },
        ) => cannot_run(ModelCompatibilityReason {
            supported_selectors: supported_selectors(catalog, model_id, profile, target),
            ..reason(ModelCompatibilityReasonCode::NoMatchingEngineArtifact)
        }),
        ModelLaunchResolutionError::EngineArtifactSelection(
            EngineArtifactSelectionError::DriverBelowMinimum {
                observed_major,
                required_major,
            },
        ) => cannot_run(ModelCompatibilityReason {
            minimum_nvidia_driver_major_version: *required_major,
            observed_nvidia_driver_major_version: *observed_major,
            ..reason(ModelCompatibilityReasonCode::NvidiaDriverBelowMinimum)
        }),
        ModelLaunchResolutionError::HardwareClassSelection { source, .. }
            if matches!(**source, HardwareClassSelectionError::NoMatch { .. }) =>
        {
            cannot_run(reason(
                ModelCompatibilityReasonCode::NoSupportedHardwareClass,
            ))
        }
        ModelLaunchResolutionError::AcceleratorDeviceCountMismatch {
            device_count,
            required,
            ..
        } => cannot_run(ModelCompatibilityReason {
            accelerator_device_count: u32::try_from(*device_count).unwrap_or(u32::MAX),
            required_accelerator_device_count: *required,
            ..reason(ModelCompatibilityReasonCode::AcceleratorDeviceCountMismatch)
        }),
        // Full GPU claims the memory the pool has free, which its reading doesn't give yet.
        ModelLaunchResolutionError::FreeMemoryUnknown => (
            ModelCompatibilityStatus::Unknown,
            reason(ModelCompatibilityReasonCode::AcceleratorMemoryUnknown),
        ),
        error => {
            if matches!(
                error,
                ModelLaunchResolutionError::EngineArtifactSelection(
                    EngineArtifactSelectionError::MultipleMatches { .. }
                )
            ) {
                warn!(
                    model_id = %model_id.0,
                    profile_id = %profile.profile_id,
                    execution_target_id = %target.execution_target_id,
                    error = %error,
                    "catalog declares several engine artifacts for one target"
                );
            } else {
                debug!(
                    model_id = %model_id.0,
                    profile_id = %profile.profile_id,
                    execution_target_id = %target.execution_target_id,
                    error = %format!("{error:#}"),
                    "profile doesn't resolve on the target"
                );
            }
            cannot_run(reason(ModelCompatibilityReasonCode::ProfileUnresolvable))
        }
    }
}

/// Maps a target-level check failure to the status and typed reason shared by every profile on
/// the target.
fn target_failure(
    error: &TargetCapabilitySelectionError,
) -> (ModelCompatibilityStatus, ModelCompatibilityReason) {
    let unknown = |code| (ModelCompatibilityStatus::Unknown, reason(code));
    let cannot_run = |reason| (ModelCompatibilityStatus::CannotRun, reason);
    match error {
        TargetCapabilitySelectionError::MissingObservation { .. }
        | TargetCapabilitySelectionError::StalePlatform { .. }
        | TargetCapabilitySelectionError::PlatformUnavailable { .. }
        | TargetCapabilitySelectionError::StaleAccelerator { .. } => {
            unknown(ModelCompatibilityReasonCode::TargetNotReporting)
        }
        TargetCapabilitySelectionError::NvidiaDriverUnavailable { .. } => {
            unknown(ModelCompatibilityReasonCode::NvidiaDriverUnknown)
        }
        TargetCapabilitySelectionError::AcceleratorMemoryUnavailable { .. } => {
            unknown(ModelCompatibilityReasonCode::AcceleratorMemoryUnknown)
        }
        TargetCapabilitySelectionError::MissingTargetPlatform
        | TargetCapabilitySelectionError::InvalidTargetPlatform(_) => {
            cannot_run(reason(ModelCompatibilityReasonCode::TargetPlatformInvalid))
        }
        TargetCapabilitySelectionError::PlatformMismatch {
            observed_operating_system,
            observed_architecture,
            required_operating_system,
            required_architecture,
            ..
        } => cannot_run(ModelCompatibilityReason {
            configured_platform: Some(oci_platform(
                required_operating_system,
                required_architecture,
            )),
            observed_platform: Some(oci_platform(
                observed_operating_system,
                observed_architecture,
            )),
            ..reason(ModelCompatibilityReasonCode::PlatformMismatch)
        }),
        // The observation can't tell a node without accelerators from one whose probe failed.
        TargetCapabilitySelectionError::AcceleratorUnavailable { .. } => {
            unknown(ModelCompatibilityReasonCode::NoAccelerator)
        }
    }
}

/// Returns the distinct selectors of the engine artifacts of the releases the profile's
/// configurations resolve to, whose kind both the engine and the target's runtime can launch, in catalog
/// order.
fn supported_selectors(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile: &ModelProfile,
    target: &ExecutionTarget,
) -> Vec<Selector> {
    let Ok(variants) = catalog.local_model_declarations(
        model_id,
        &profile.profile_id,
        &profile.default_model_artifact_binding_id,
        &EngineReleasePick::default(),
    ) else {
        return Vec::new();
    };
    let runtime_kinds = WorkloadArtifactKind::realizable_by(target);
    let mut selectors = Vec::new();
    for declarations in &variants {
        let engine_kinds = engine_artifact_kinds(declarations.engine_release.engine_kind);
        for artifact in &declarations.engine_release.artifacts {
            if !engine_artifact_kind(artifact)
                .is_some_and(|kind| runtime_kinds.contains(&kind) && engine_kinds.contains(&kind))
            {
                continue;
            }
            for selector in &artifact.selectors {
                if !selectors.contains(selector) {
                    selectors.push(selector.clone());
                }
            }
        }
    }
    selectors
}

fn reason(code: ModelCompatibilityReasonCode) -> ModelCompatibilityReason {
    ModelCompatibilityReason {
        code: code as i32,
        ..Default::default()
    }
}

fn placement(target: &ExecutionTarget) -> ExactPlacement {
    ExactPlacement {
        site_node_id: target.site_node_id.clone(),
        execution_target_id: target.execution_target_id.clone(),
    }
}

fn oci_platform(operating_system: &str, architecture: &str) -> OciPlatform {
    OciPlatform {
        operating_system: operating_system.to_owned(),
        architecture: architecture.to_owned(),
        variant: None,
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, time::SystemTime};

    use dotcore_catalog::{Catalog, CatalogModelId, OciArtifactPolicy};
    use dotcore_domain::{ExecutionPlatform, MemoryArchitecture, timing::Timing};
    use dotcore_proto::dotcore::{
        catalog::v1::{OciPlatform, Selector},
        deployment::v1::{ExactPlacement, MemoryFit},
        model::v1::{
            ContextBound, ContextBoundReason, HardwareClassResourceEstimate,
            ListModelProfileCompatibilityResponse, LocalModelDeploymentAdvisory,
            ModelCompatibilityReason, ModelCompatibilityReasonCode, ModelCompatibilityStatus,
            ModelProfileCompatibility, ModelProfileSizing, SizingScenarioUnsupportedReason,
            TargetCompatibility,
        },
        site::v1::{
            ExecutionTarget, ModelRuntimeBinding, execution_target::RuntimeBinding,
            model_runtime_binding::Adapter,
        },
    };
    use dotcore_site::node::target_inventory::{
        NodeAcceleratorFacts, NodeAcceleratorObservation, RuntimePlatformObservation,
        TargetCapabilityInventory, TargetCapabilityReconciler,
    };

    use super::{
        StartingTotalContextSource, evaluate_profile_compatibility, node_workloads,
        profile_failure, reason,
    };
    use crate::{
        model::engine::test_support::unsigned_parameter_values,
        model::test_support::attributed_memory,
        model::{
            engine_artifact_selection::EngineArtifactSelectionError,
            resolution::ModelLaunchResolutionError,
        },
    };

    #[test]
    fn a_ready_glimmer_deployment_holds_the_vision_memory_it_has_not_loaded() {
        use dotcore_proto::dotcore::{
            catalog::v1::{
                ModelOptionParameterValue, ModelOptionValues, model_option_parameter_value,
            },
            model::v1::{LocalModelDeploymentConfiguration, model_deployment_snapshot::Source},
        };

        use crate::{
            capacity::{Segment, SegmentSource, WorkloadKey},
            inference::memory_mode::MemoryMode,
            model::{
                memory_evidence::{Process, Reading},
                resolution::{apply_profile_defaults, resolve_local_launch},
            },
        };

        let catalog = crate::model::engine::test_support::strata::load_glimmer_catalog();
        let model_id = CatalogModelId("fixture-glimmer".to_owned());
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let segment = |source, bytes| Segment {
            source,
            workload: Some(WorkloadKey::inference("glimmer")),
            bytes,
        };

        // 1 GiB and 10 bytes per token, and 5 GiB more with vision, of which 2 GiB are in use.
        for (vision, claimed) in [(true, 4 * GIB + 10 * 32_768), (false, 0)] {
            let configuration = apply_profile_defaults(
                &catalog,
                &model_id,
                "glimmer",
                &LocalModelDeploymentConfiguration {
                    memory_mode: Some(MemoryMode::ByContext.to_proto()),
                    option_overrides: vec![ModelOptionValues {
                        option_id: "vision".to_owned(),
                        values: vec![ModelOptionParameterValue {
                            parameter_id: "enabled".to_owned(),
                            value: Some(model_option_parameter_value::Value::Boolean(vision)),
                        }],
                    }],
                    ..Default::default()
                },
            )
            .expect("profile defaults");
            let launch = resolve_local_launch(
                &catalog,
                &model_id,
                "glimmer",
                &configuration,
                &target,
                &inventory,
                None,
            )
            .and_then(|resolution| resolution.into_snapshot())
            .expect("Glimmer launch");
            let mut projected = sized_deployment(
                &target,
                "glimmer",
                Some(attributed_memory(&target.site_node_id, 2 * GIB)),
                reported(Process::Loaded, Reading::Measured),
            );
            projected
                .deployment
                .snapshot
                .as_mut()
                .expect("snapshot")
                .source = Some(Source::Local(launch));

            let mut expected = vec![segment(SegmentSource::Measured, 2 * GIB)];
            if claimed > 0 {
                expected.push(segment(SegmentSource::Claimed, claimed));
            }
            assert_eq!(
                crate::model::test_support::device_pool(&target, &inventory, projected, 2 * GIB),
                (Some(claimed), expected),
                "vision {vision}"
            );
        }
    }

    #[test]
    fn local_deployments_hold_their_node_memory_in_the_phase_their_evidence_decides() {
        use dotcore_proto::dotcore::model::v1::model_deployment_snapshot;

        use crate::capacity::{Estimate, Workload, WorkloadKey, WorkloadPhase};
        use crate::model::memory_evidence::{Process, ProjectedDeployment, Reading};

        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let workload = |id: &str, phase, attributed: Option<u64>| Workload {
            key: WorkloadKey::inference(id),
            phase,
            // Only deployments that claim or are ready are expected to hold memory.
            expects_use: phase != WorkloadPhase::Other,
            claim_while_running: false,
            memory_architecture: MemoryArchitecture::Dedicated,
            device_ids: vec!["GPU-0".to_owned()],
            estimate: Estimate {
                accelerator_bytes: Some(3 * GIB),
                host_bytes: Some(GIB),
            },
            attributed: attributed.map(|bytes| [("GPU-0".to_owned(), bytes)].into()),
        };
        let mut unsized_deployment = sized_deployment(&target, "unsized", None, uncovered());
        if let Some(model_deployment_snapshot::Source::Local(local)) = unsized_deployment
            .deployment
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.source.as_mut())
        {
            local.sizing = None;
        }
        let upstream = ProjectedDeployment {
            memory: None,
            ..sized_deployment(&target, "upstream", None, uncovered())
        };

        let workloads = node_workloads(
            &[
                sized_deployment(
                    &target,
                    "loading",
                    Some(attributed_memory(&target.site_node_id, GIB)),
                    reported(Process::Starting, Reading::Measured),
                ),
                // Use reported on another node never counts as this deployment's.
                sized_deployment(
                    &target,
                    "elsewhere",
                    Some(attributed_memory("other-node", GIB)),
                    reported(Process::Starting, Reading::Measured),
                ),
                sized_deployment(
                    &target,
                    "ready",
                    None,
                    reported(Process::Loaded, Reading::NotMeasurable),
                ),
                sized_deployment(&target, "paused", None, confirmed_stop()),
                sized_deployment(
                    &target,
                    "stopped",
                    None,
                    reported(Process::Stopped, Reading::NotMeasurable),
                ),
                sized_deployment(&target, "uncovered", None, uncovered()),
                // Not sized, it still claims, of a size nothing knows.
                unsized_deployment,
                // No node hosts it, so it holds nothing.
                upstream,
            ],
            Some(&inventory),
        );

        use WorkloadPhase::{Other, Ready, Starting};
        assert_eq!(
            workloads,
            [(
                target.site_node_id.clone(),
                vec![
                    workload("loading", Starting, Some(GIB)),
                    workload("elsewhere", Starting, None),
                    workload("ready", Ready, None),
                    workload("paused", Other, None),
                    workload("stopped", Other, None),
                    workload("uncovered", Starting, None),
                    Workload {
                        estimate: Estimate::default(),
                        ..workload("unsized", Starting, None)
                    },
                ],
            )]
            .into()
        );
    }

    #[test]
    fn a_deployment_resolved_as_claimed_while_running_is_claimed_while_running() {
        use dotcore_proto::dotcore::model::v1::model_deployment_snapshot;

        use crate::model::memory_evidence::{Process, Reading};

        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let deployment = |id: &str, claim_while_running: bool| {
            let mut projected = sized_deployment(
                &target,
                id,
                None,
                reported(Process::Loaded, Reading::Measured),
            );
            if let Some(model_deployment_snapshot::Source::Local(local)) = projected
                .deployment
                .snapshot
                .as_mut()
                .and_then(|snapshot| snapshot.source.as_mut())
            {
                local.sizing.as_mut().expect("sizing").claim_while_running = claim_while_running;
            }
            projected
        };

        let workloads = node_workloads(
            &[deployment("growing", true), deployment("holding", false)],
            Some(&inventory),
        );

        assert_eq!(
            workloads[&target.site_node_id]
                .iter()
                .map(|workload| (workload.key.clone(), workload.claim_while_running))
                .collect::<Vec<_>>(),
            [
                (crate::capacity::WorkloadKey::inference("growing"), true),
                (crate::capacity::WorkloadKey::inference("holding"), false),
            ]
        );
    }

    #[test]
    fn each_decision_row_counts_its_exact_bytes_in_the_pool() {
        use dotcore_proto::dotcore::deployment::v1::AcceleratorMemoryObservation;

        use crate::capacity::{Segment, SegmentSource, WorkloadKey};
        use crate::model::memory_evidence::{MemoryEvidence, Process, Reading};

        const RESERVED: u64 = 512 * 1024 * 1024;
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let node = target.site_node_id.clone();
        // The deployment's pool when the GPU reads `used_bytes`.
        let pool = |evidence: MemoryEvidence,
                    memory: Option<AcceleratorMemoryObservation>,
                    growing: bool,
                    used_bytes: u64| {
            let mut projected = sized_deployment(&target, "model", memory, evidence);
            if growing {
                set_claim_while_running(&mut projected);
            }
            crate::model::test_support::device_pool(&target, &inventory, projected, used_bytes)
        };
        let segments = |segments: &[(SegmentSource, u64)]| {
            segments
                .iter()
                .map(|&(source, bytes)| Segment {
                    source,
                    workload: Some(WorkloadKey::inference("model")),
                    bytes,
                })
                .collect::<Vec<_>>()
        };
        let measured = |bytes| Some(attributed_memory(&node, bytes));
        use SegmentSource::{Claimed, Estimated, Measured};

        // Row 1: a confirmed stop holds only use still measured for it, claimed while running
        // or not, and stays at no claim once no current status covers it.
        assert_eq!(
            pool(
                MemoryEvidence {
                    report: Some(crate::model::memory_evidence::NodeReport {
                        process: Process::Stopped,
                        reading: Reading::Measured,
                    }),
                    ..confirmed_stop()
                },
                measured(GIB),
                true,
                5 * GIB
            ),
            (Some(0), segments(&[(Measured, GIB)]))
        );
        assert_eq!(
            pool(confirmed_stop(), None, true, 5 * GIB),
            (Some(0), Vec::new())
        );

        // Row 2: nothing current covers it, so its whole estimate is claimed beside what the GPU
        // reads, claimed while running or not, even where its memory reads not applicable (a
        // Docker target without devices).
        for growing in [false, true] {
            assert_eq!(
                pool(uncovered(), None, growing, 5 * GIB),
                (Some(3 * GIB), segments(&[(Claimed, 3 * GIB)]))
            );
        }
        assert_eq!(
            pool(
                uncovered(),
                Some(crate::hardware::attribution::not_applicable()),
                false,
                5 * GIB
            ),
            (Some(3 * GIB), segments(&[(Claimed, 3 * GIB)]))
        );

        // Row 3: starting, it claims its estimate less what is measured of it.
        assert_eq!(
            pool(
                reported(Process::Starting, Reading::Measured),
                measured(GIB),
                false,
                RESERVED + GIB
            ),
            (
                Some(2 * GIB),
                segments(&[(Measured, GIB), (Claimed, 2 * GIB)])
            )
        );

        // Row 4: loaded, its engine ready without serving yet, before a reading shows it: its
        // whole estimate stays claimed beside the reserved memory.
        assert_eq!(
            pool(
                reported(Process::Loaded, Reading::Pending),
                None,
                false,
                RESERVED
            ),
            (Some(3 * GIB), segments(&[(Claimed, 3 * GIB)]))
        );

        // Row 5: measured, it counts its measured use; claimed while running, such as full GPU
        // reported loaded but not serving, it keeps the larger of estimate and measured use.
        assert_eq!(
            pool(
                reported(Process::Loaded, Reading::Measured),
                measured(3 * GIB),
                false,
                RESERVED + 3 * GIB
            ),
            (Some(0), segments(&[(Measured, 3 * GIB)]))
        );
        assert_eq!(
            pool(
                reported(Process::Loaded, Reading::Measured),
                measured(2 * GIB),
                true,
                5 * GIB
            ),
            (Some(GIB), segments(&[(Measured, 2 * GIB), (Claimed, GIB)]))
        );

        // Row 6: nothing can measure it, so its estimate stands for its share of the measured
        // use; claimed while running, it keeps claiming the rest of its estimate.
        assert_eq!(
            pool(
                reported(Process::Loaded, Reading::NotMeasurable),
                None,
                false,
                GIB
            ),
            (Some(0), segments(&[(Estimated, GIB)]))
        );
        assert_eq!(
            pool(
                reported(Process::Loaded, Reading::NotMeasurable),
                None,
                true,
                GIB
            ),
            (
                Some(2 * GIB),
                segments(&[(Estimated, GIB), (Claimed, 2 * GIB)])
            )
        );

        // Row 7: its process stopped, it claims nothing, even claimed while running, and counts
        // only use still measured for it.
        assert_eq!(
            pool(
                reported(Process::Stopped, Reading::NotMeasurable),
                None,
                true,
                5 * GIB
            ),
            (Some(0), Vec::new())
        );
        assert_eq!(
            pool(
                reported(Process::Stopped, Reading::Measured),
                measured(GIB),
                true,
                5 * GIB
            ),
            (Some(0), segments(&[(Measured, GIB)]))
        );
    }

    #[test]
    fn a_deployment_being_paused_counts_until_its_node_confirms_the_pause() {
        use crate::capacity::{Segment, SegmentSource, WorkloadKey};
        use crate::model::memory_evidence::{MemoryEvidence, Process, Reading};

        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let node = target.site_node_id.clone();
        let pausing = |evidence: MemoryEvidence| MemoryEvidence {
            should_run: false,
            ..evidence
        };
        let pool = |evidence, memory| {
            crate::model::test_support::device_pool(
                &target,
                &inventory,
                sized_deployment(&target, "pausing", memory, evidence),
                5 * GIB,
            )
        };
        let segment = |source, bytes| {
            vec![Segment {
                source,
                workload: Some(WorkloadKey::inference("pausing")),
                bytes,
            }]
        };

        // Its node still reports it loaded: it counts its measured use.
        assert_eq!(
            pool(
                pausing(reported(Process::Loaded, Reading::Measured)),
                Some(attributed_memory(&node, 3 * GIB))
            ),
            (Some(0), segment(SegmentSource::Measured, 3 * GIB))
        );
        // No current status covers it: its pause isn't confirmed, so it claims its estimate.
        assert_eq!(
            pool(pausing(uncovered()), None),
            (Some(3 * GIB), segment(SegmentSource::Claimed, 3 * GIB))
        );
        // Confirmed, it claims nothing, even once its node goes silent.
        assert_eq!(pool(pausing(confirmed_stop()), None), (Some(0), Vec::new()));
    }

    #[test]
    fn profiles_run_with_their_advisories_in_deterministic_order() {
        let catalog = catalog(|model| {
            model
                .replace(
                    r#"minimumSystemMemoryBytes: "1""#,
                    "minimumSystemMemoryBytes: \"1\"\n          minimumMemoryBytesPerDevice: \"64000000000\"",
                )
                .replace(
                    "profiles:\n",
                    "profiles:\n  - profileId: \"second\"\n    displayName: \"Second\"\n    configurationIds: [\"fixture-configuration\"]\n    defaultModelArtifactBindingId: \"fixture-artifact\"\n    engineParameterDefaults: { values: [{ parameterId: \"prompt-cache-memory-mib\", unsignedInteger: \"2048\" }] }\n",
                )
        });
        let now = SystemTime::now();
        let dedicated = docker_target("dedicated", "node-b", ExecutionPlatform::linux_amd64(), 1);
        let unified = docker_target("unified", "node-a", ExecutionPlatform::linux_arm64(), 1);
        let mut inventory = observed(
            &dedicated,
            ExecutionPlatform::linux_amd64(),
            nvidia(&dedicated, "580.173.02", now),
            now,
        );
        inventory.extend(observed(
            &unified,
            ExecutionPlatform::linux_arm64(),
            nvidia(&unified, "580.173.02", now)
                .with_memory_architecture(Some(MemoryArchitecture::Unified))
                .with_host_memory(34_000_000_000, 34_000_000_000),
            now,
        ));

        let response = evaluate_profile_compatibility(
            &catalog,
            &catalog.list_model_releases(),
            &[dedicated.clone(), unified.clone()],
            None,
            Some(&inventory),
            &Default::default(),
        );

        let runs = |profile: &str, target: &ExecutionTarget, advisories: Vec<i32>| {
            ModelProfileCompatibility {
                model_id: "fixture-model".to_owned(),
                profile_id: profile.to_owned(),
                target: Some(placement(target)),
                status: ModelCompatibilityStatus::Runs as i32,
                reason: None,
                advisories,
                configuration_id: "fixture-configuration".to_owned(),
                hardware_class_id: "fixture-nvidia".to_owned(),
                // The 64 GB per-device minimum is above both targets' memory.
                memory_fit: MemoryFit::Exceeds as i32,
                free_memory_fit: MemoryFit::Exceeds as i32,
                unsupported_reason: SizingScenarioUnsupportedReason::Unspecified as i32,
                // A profile without sizing gets no context answers.
                all_at_once_context_tokens_per_request: None,
                starting_context_tokens_per_request: None,
                largest_total_context_tokens: None,
                starting_total_context_tokens: None,
                starting_total_context_source: StartingTotalContextSource::Unspecified as i32,
                starting_overcommit: None,
            }
        };
        let below_minimum =
            vec![LocalModelDeploymentAdvisory::UnifiedMemoryPoolBelowDeviceMinimum as i32];
        assert_eq!(
            response,
            ListModelProfileCompatibilityResponse {
                targets: vec![
                    target_status(&unified, ModelCompatibilityStatus::Runs, None, now),
                    target_status(&dedicated, ModelCompatibilityStatus::Runs, None, now),
                ],
                entries: vec![
                    runs("second", &unified, below_minimum.clone()),
                    runs("second", &dedicated, Vec::new()),
                    runs("fixture-profile", &unified, below_minimum),
                    runs("fixture-profile", &dedicated, Vec::new()),
                ],
                profiles: vec![
                    unsized_profile("second", 2048),
                    unsized_profile("fixture-profile", 0)
                ],
            }
        );
    }

    #[test]
    fn each_single_gpu_target_of_a_node_runs_a_single_gpu_profile() {
        let catalog = catalog(|model| model);
        let now = SystemTime::now();
        let gpu0 = docker_target("gpu0", "node", ExecutionPlatform::linux_amd64(), 1);
        let gpu1 = ExecutionTarget {
            accelerator_device_ids: vec!["nvidia.com/gpu=1".to_owned()],
            ..docker_target("gpu1", "node", ExecutionPlatform::linux_amd64(), 1)
        };
        let mut inventory = observed(
            &gpu0,
            ExecutionPlatform::linux_amd64(),
            nvidia(&gpu0, "580.173.02", now),
            now,
        );
        // The second GPU reports its memory too, which full GPU claims.
        inventory.extend(observed(
            &gpu1,
            ExecutionPlatform::linux_amd64(),
            nvidia(&gpu1, "580.173.02", now).with_device_memory(
                "GPU-1",
                Some(34_000_000_000),
                None,
            ),
            now,
        ));

        let response = evaluate_profile_compatibility(
            &catalog,
            &catalog.list_model_releases(),
            &[gpu0.clone(), gpu1.clone()],
            None,
            Some(&inventory),
            &Default::default(),
        );

        assert_eq!(
            response
                .entries
                .iter()
                .map(|entry| (
                    entry.target.clone(),
                    ModelCompatibilityStatus::try_from(entry.status).expect("status")
                ))
                .collect::<Vec<_>>(),
            [
                (Some(placement(&gpu0)), ModelCompatibilityStatus::Runs),
                (Some(placement(&gpu1)), ModelCompatibilityStatus::Runs),
            ]
        );
    }

    #[test]
    fn target_failures_are_reported_once_on_the_target() {
        let catalog = catalog(|model| model);
        let now = SystemTime::now();
        let mismatch = docker_target("mismatch", "node-a", ExecutionPlatform::linux_arm64(), 1);
        let no_accelerator = docker_target(
            "no-accelerator",
            "node-b",
            ExecutionPlatform::linux_amd64(),
            1,
        );
        let stale = docker_target("stale", "node-c", ExecutionPlatform::linux_amd64(), 1);
        let missing = docker_target("missing", "node-d", ExecutionPlatform::linux_amd64(), 1);
        let no_driver = docker_target("no-driver", "node-e", ExecutionPlatform::linux_amd64(), 1);
        let mut inventory = observed(
            &mismatch,
            ExecutionPlatform::linux_amd64(),
            nvidia(&mismatch, "580.173.02", now),
            now,
        );
        inventory.extend(observed(
            &no_accelerator,
            ExecutionPlatform::linux_amd64(),
            NodeAcceleratorObservation::unavailable(&no_accelerator.site_node_id),
            now,
        ));
        inventory.extend(TargetCapabilityReconciler::reconcile(
            [(
                stale.execution_target_id.as_str(),
                stale.site_node_id.as_str(),
            )],
            [RuntimePlatformObservation::stale_at(
                &stale.execution_target_id,
                ExecutionPlatform::linux_amd64(),
                now,
            )],
            [nvidia(&stale, "580.173.02", now)],
            Timing::test().node_control.capability_max_age,
            now,
        ));
        inventory.extend(observed(
            &no_driver,
            ExecutionPlatform::linux_amd64(),
            nvidia(&no_driver, "not-a-version", now),
            now,
        ));
        let targets = [
            mismatch.clone(),
            no_accelerator.clone(),
            stale.clone(),
            missing.clone(),
            no_driver.clone(),
        ];

        let response = evaluate_profile_compatibility(
            &catalog,
            &catalog.list_model_releases(),
            &targets,
            None,
            Some(&inventory),
            &Default::default(),
        );

        let unknown = ModelCompatibilityStatus::Unknown;
        let cannot_run = ModelCompatibilityStatus::CannotRun;
        assert_eq!(
            response,
            ListModelProfileCompatibilityResponse {
                targets: vec![
                    target_status(
                        &mismatch,
                        cannot_run,
                        Some(ModelCompatibilityReason {
                            configured_platform: Some(oci("linux", "arm64")),
                            observed_platform: Some(oci("linux", "amd64")),
                            ..reason(ModelCompatibilityReasonCode::PlatformMismatch)
                        }),
                        now,
                    ),
                    target_status(
                        &no_accelerator,
                        unknown,
                        Some(reason(ModelCompatibilityReasonCode::NoAccelerator)),
                        now,
                    ),
                    target_status(
                        &stale,
                        unknown,
                        Some(reason(ModelCompatibilityReasonCode::TargetNotReporting)),
                        now,
                    ),
                    TargetCompatibility {
                        observed_at: None,
                        ..target_status(
                            &missing,
                            unknown,
                            Some(reason(ModelCompatibilityReasonCode::TargetNotReporting)),
                            now,
                        )
                    },
                    target_status(
                        &no_driver,
                        unknown,
                        Some(reason(ModelCompatibilityReasonCode::NvidiaDriverUnknown)),
                        now,
                    ),
                ],
                entries: Vec::new(),
                profiles: vec![unsized_profile("fixture-profile", 0)],
            }
        );

        let unobserved = evaluate_profile_compatibility(
            &catalog,
            &catalog.list_model_releases(),
            std::slice::from_ref(&mismatch),
            None,
            None,
            &Default::default(),
        );
        assert_eq!(
            unobserved,
            ListModelProfileCompatibilityResponse {
                targets: vec![TargetCompatibility {
                    observed_at: None,
                    ..target_status(
                        &mismatch,
                        unknown,
                        Some(reason(ModelCompatibilityReasonCode::TargetNotReporting)),
                        now,
                    )
                }],
                entries: Vec::new(),
                profiles: vec![unsized_profile("fixture-profile", 0)],
            }
        );
    }

    #[test]
    fn profile_failures_carry_typed_reasons() {
        let catalog = catalog(|model| model);
        let now = SystemTime::now();
        let apple = docker_target("apple", "node-a", ExecutionPlatform::linux_amd64(), 1);
        let old_driver = docker_target("old-driver", "node-b", ExecutionPlatform::linux_amd64(), 1);
        let native = ExecutionTarget {
            runtime_binding: Some(RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
                adapter: Some(Adapter::NativeRuntime(Default::default())),
            })),
            ..docker_target("native", "node-c", ExecutionPlatform::linux_amd64(), 1)
        };
        let two_devices =
            docker_target("two-devices", "node-d", ExecutionPlatform::linux_amd64(), 2);
        let no_devices = docker_target("no-devices", "node-e", ExecutionPlatform::linux_amd64(), 0);
        let mut inventory = observed(
            &apple,
            ExecutionPlatform::linux_amd64(),
            NodeAcceleratorObservation::available_at(
                &apple.site_node_id,
                NodeAcceleratorFacts::apple(),
                now,
            ),
            now,
        );
        inventory.extend(observed(
            &old_driver,
            ExecutionPlatform::linux_amd64(),
            nvidia(&old_driver, "570.86.10", now),
            now,
        ));
        inventory.extend(observed(
            &native,
            ExecutionPlatform::linux_amd64(),
            nvidia(&native, "580.173.02", now),
            now,
        ));
        inventory.extend(observed(
            &two_devices,
            ExecutionPlatform::linux_amd64(),
            nvidia(&two_devices, "580.173.02", now),
            now,
        ));
        inventory.extend(observed(
            &no_devices,
            ExecutionPlatform::linux_amd64(),
            nvidia(&no_devices, "580.173.02", now),
            now,
        ));

        let response = evaluate_profile_compatibility(
            &catalog,
            &catalog.list_model_releases(),
            &[
                apple.clone(),
                old_driver.clone(),
                native.clone(),
                two_devices.clone(),
                no_devices.clone(),
            ],
            None,
            Some(&inventory),
            &Default::default(),
        );

        // A configuration is picked when only the launch, not the pick, fails.
        let cannot_run =
            |profile: &str, target: &ExecutionTarget, configuration_id: &str, reason| {
                ModelProfileCompatibility {
                    model_id: "fixture-model".to_owned(),
                    profile_id: profile.to_owned(),
                    target: Some(placement(target)),
                    status: ModelCompatibilityStatus::CannotRun as i32,
                    reason: Some(reason),
                    advisories: Vec::new(),
                    configuration_id: configuration_id.to_owned(),
                    hardware_class_id: String::new(),
                    memory_fit: MemoryFit::Unspecified as i32,
                    free_memory_fit: MemoryFit::Unspecified as i32,
                    unsupported_reason: SizingScenarioUnsupportedReason::Unspecified as i32,
                    all_at_once_context_tokens_per_request: None,
                    starting_context_tokens_per_request: None,
                    largest_total_context_tokens: None,
                    starting_total_context_tokens: None,
                    starting_total_context_source: StartingTotalContextSource::Unspecified as i32,
                    starting_overcommit: None,
                }
            };
        let linux_nvidia = |architecture: &str| Selector {
            platform: Some(oci("linux", architecture)),
            accelerators: vec!["nvidia".to_owned()],
            minimum_nvidia_driver_major_version: 580,
            ..Default::default()
        };
        assert_eq!(
            response.entries,
            [
                cannot_run(
                    "fixture-profile",
                    &apple,
                    "",
                    ModelCompatibilityReason {
                        supported_selectors: vec![linux_nvidia("amd64"), linux_nvidia("arm64")],
                        ..reason(ModelCompatibilityReasonCode::NoMatchingEngineArtifact)
                    }
                ),
                cannot_run(
                    "fixture-profile",
                    &old_driver,
                    "",
                    ModelCompatibilityReason {
                        minimum_nvidia_driver_major_version: 580,
                        observed_nvidia_driver_major_version: 570,
                        ..reason(ModelCompatibilityReasonCode::NvidiaDriverBelowMinimum)
                    }
                ),
                cannot_run(
                    "fixture-profile",
                    &native,
                    "",
                    reason(ModelCompatibilityReasonCode::NoMatchingEngineArtifact)
                ),
                cannot_run(
                    "fixture-profile",
                    &two_devices,
                    "fixture-configuration",
                    ModelCompatibilityReason {
                        accelerator_device_count: 2,
                        required_accelerator_device_count: 1,
                        ..reason(ModelCompatibilityReasonCode::AcceleratorDeviceCountMismatch)
                    }
                ),
                cannot_run(
                    "fixture-profile",
                    &no_devices,
                    "fixture-configuration",
                    ModelCompatibilityReason {
                        accelerator_device_count: 0,
                        required_accelerator_device_count: 1,
                        ..reason(ModelCompatibilityReasonCode::AcceleratorDeviceCountMismatch)
                    }
                ),
            ]
        );
        assert!(
            response
                .targets
                .iter()
                .all(|target| target.status == ModelCompatibilityStatus::Runs as i32),
            "{:?}",
            response.targets
        );
    }

    #[test]
    fn mac_targets_report_no_matching_artifact_for_nvidia_only_oci_profiles() {
        let catalog = catalog(|model| model);
        let now = SystemTime::now();
        let docker_desktop = docker_target(
            "docker-desktop",
            "mac-a",
            ExecutionPlatform::linux_arm64(),
            1,
        );
        let darwin = ExecutionPlatform::darwin_arm64();
        let native = ExecutionTarget {
            runtime_binding: Some(RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
                adapter: Some(Adapter::NativeRuntime(Default::default())),
            })),
            ..docker_target("native", "mac-b", darwin.clone(), 1)
        };
        let apple = |target: &ExecutionTarget| {
            NodeAcceleratorObservation::available_at(
                &target.site_node_id,
                NodeAcceleratorFacts::apple(),
                now,
            )
        };
        let mut inventory = observed(
            &docker_desktop,
            ExecutionPlatform::linux_arm64(),
            apple(&docker_desktop),
            now,
        );
        inventory.extend(observed(&native, darwin, apple(&native), now));

        let response = evaluate_profile_compatibility(
            &catalog,
            &catalog.list_model_releases(),
            &[docker_desktop.clone(), native.clone()],
            None,
            Some(&inventory),
            &Default::default(),
        );

        let linux_nvidia = |architecture: &str| Selector {
            platform: Some(oci("linux", architecture)),
            accelerators: vec!["nvidia".to_owned()],
            minimum_nvidia_driver_major_version: 580,
            ..Default::default()
        };
        let reasons = response
            .entries
            .iter()
            .map(|entry| (entry.target.clone(), entry.status, entry.reason.clone()))
            .collect::<Vec<_>>();
        let cannot_run = ModelCompatibilityStatus::CannotRun as i32;
        assert_eq!(
            reasons,
            [
                (
                    Some(placement(&docker_desktop)),
                    cannot_run,
                    Some(ModelCompatibilityReason {
                        supported_selectors: vec![linux_nvidia("amd64"), linux_nvidia("arm64")],
                        ..reason(ModelCompatibilityReasonCode::NoMatchingEngineArtifact)
                    })
                ),
                (
                    Some(placement(&native)),
                    cannot_run,
                    Some(reason(
                        ModelCompatibilityReasonCode::NoMatchingEngineArtifact
                    ))
                ),
            ]
        );
    }

    #[test]
    fn profiles_whose_hardware_classes_miss_a_matched_target_report_no_supported_class() {
        let root = catalog_root(|model| {
            model.replace(
                r#"hardwareClassId: "fixture-nvidia""#,
                r#"hardwareClassId: "fixture-nvidia-arm64""#,
            )
        });
        fs::write(
            root.path()
                .join("hardware-classes/fixture-nvidia-arm64.yaml"),
            "hardwareClassId: \"fixture-nvidia-arm64\"\ndisplayName: \"Fixture NVIDIA arm64\"\nselector:\n  platform: { operatingSystem: \"linux\", architecture: \"arm64\" }\n  accelerators: [\"nvidia\"]\n",
        )
        .expect("narrow hardware class");
        let catalog = load_catalog(&root);
        let now = SystemTime::now();
        let amd64 = docker_target("amd64", "node-a", ExecutionPlatform::linux_amd64(), 1);
        let arm64 = docker_target("arm64", "node-b", ExecutionPlatform::linux_arm64(), 1);
        let mut inventory = observed(
            &amd64,
            ExecutionPlatform::linux_amd64(),
            nvidia(&amd64, "580.173.02", now),
            now,
        );
        inventory.extend(observed(
            &arm64,
            ExecutionPlatform::linux_arm64(),
            nvidia(&arm64, "580.173.02", now),
            now,
        ));

        let response = evaluate_profile_compatibility(
            &catalog,
            &catalog.list_model_releases(),
            &[amd64.clone(), arm64.clone()],
            None,
            Some(&inventory),
            &Default::default(),
        );

        assert_eq!(
            response
                .entries
                .iter()
                .map(|entry| (entry.target.clone(), entry.status, entry.reason.clone()))
                .collect::<Vec<_>>(),
            [
                (
                    Some(placement(&amd64)),
                    ModelCompatibilityStatus::CannotRun as i32,
                    Some(reason(
                        ModelCompatibilityReasonCode::NoSupportedHardwareClass
                    )),
                ),
                (
                    Some(placement(&arm64)),
                    ModelCompatibilityStatus::Runs as i32,
                    None,
                ),
            ]
        );
    }

    #[test]
    fn entries_name_the_profile_configuration_each_target_picks() {
        let root = catalog_root(|model| {
            let start = model
                .find("  - configurationId: \"fixture-configuration\"")
                .expect("fixture configuration");
            let end = model.find("profiles:\n").expect("profiles");
            let arm64 = model[start..end]
                .replace(
                    "configurationId: \"fixture-configuration\"",
                    "configurationId: \"fixture-arm64\"",
                )
                .replace(
                    r#"hardwareClassId: "fixture-nvidia""#,
                    r#"hardwareClassId: "fixture-nvidia-arm64""#,
                );
            format!("{}{arm64}{}", &model[..end], &model[end..]).replace(
                r#"configurationIds: ["fixture-configuration"]"#,
                r#"configurationIds: ["fixture-configuration", "fixture-arm64"]"#,
            )
        });
        fs::write(
            root.path()
                .join("hardware-classes/fixture-nvidia-arm64.yaml"),
            "hardwareClassId: \"fixture-nvidia-arm64\"\ndisplayName: \"Fixture NVIDIA arm64\"\nselector:\n  platform: { operatingSystem: \"linux\", architecture: \"arm64\" }\n  accelerators: [\"nvidia\"]\n",
        )
        .expect("narrow hardware class");
        let catalog = load_catalog(&root);
        let now = SystemTime::now();
        let amd64 = docker_target("amd64", "node-a", ExecutionPlatform::linux_amd64(), 1);
        let arm64 = docker_target("arm64", "node-b", ExecutionPlatform::linux_arm64(), 1);
        let two_devices =
            docker_target("two-devices", "node-c", ExecutionPlatform::linux_arm64(), 2);
        let mac = docker_target("mac", "node-d", ExecutionPlatform::linux_arm64(), 1);
        let mut inventory = observed(
            &amd64,
            ExecutionPlatform::linux_amd64(),
            nvidia(&amd64, "580.173.02", now),
            now,
        );
        for target in [&arm64, &two_devices] {
            inventory.extend(observed(
                target,
                ExecutionPlatform::linux_arm64(),
                nvidia(target, "580.173.02", now),
                now,
            ));
        }
        inventory.extend(observed(
            &mac,
            ExecutionPlatform::linux_arm64(),
            NodeAcceleratorObservation::available_at(
                &mac.site_node_id,
                NodeAcceleratorFacts::apple(),
                now,
            ),
            now,
        ));

        let response = evaluate_profile_compatibility(
            &catalog,
            &catalog.list_model_releases(),
            &[
                amd64.clone(),
                arm64.clone(),
                two_devices.clone(),
                mac.clone(),
            ],
            None,
            Some(&inventory),
            &Default::default(),
        );

        // Both configurations run on arm64, where the narrower class wins; a launch failing after
        // the pick still names it, and a target no configuration matches names none.
        assert_eq!(
            response
                .entries
                .iter()
                .map(|entry| (
                    entry.target.clone(),
                    entry.status,
                    entry.configuration_id.as_str(),
                    entry.hardware_class_id.as_str(),
                ))
                .collect::<Vec<_>>(),
            [
                (
                    Some(placement(&amd64)),
                    ModelCompatibilityStatus::Runs as i32,
                    "fixture-configuration",
                    "fixture-nvidia",
                ),
                (
                    Some(placement(&arm64)),
                    ModelCompatibilityStatus::Runs as i32,
                    "fixture-arm64",
                    "fixture-nvidia-arm64",
                ),
                (
                    Some(placement(&two_devices)),
                    ModelCompatibilityStatus::CannotRun as i32,
                    "fixture-arm64",
                    "",
                ),
                (
                    Some(placement(&mac)),
                    ModelCompatibilityStatus::CannotRun as i32,
                    "",
                    "",
                ),
            ]
        );
    }

    #[test]
    fn a_not_sized_profile_on_unified_memory_of_unknown_free_memory_runs_by_context() {
        // The fixture class declares no sizing, so full GPU would be its pick, but it has no claim
        // to offer without a free memory reading; by context, which its engine runs without
        // sizing, is the mode a launch naming none gets.
        let catalog = catalog(|model| model);
        let now = SystemTime::now();
        let target = docker_target("unified", "node-a", ExecutionPlatform::linux_amd64(), 1);
        let inventory = observed(
            &target,
            ExecutionPlatform::linux_amd64(),
            NodeAcceleratorObservation::available_at(
                &target.site_node_id,
                NodeAcceleratorFacts::nvidia("580.173.02"),
                now,
            )
            .with_memory_architecture(Some(dotcore_domain::MemoryArchitecture::Unified)),
            now,
        );

        let response = evaluate_profile_compatibility(
            &catalog,
            &catalog.list_model_releases(),
            std::slice::from_ref(&target),
            None,
            Some(&inventory),
            &Default::default(),
        );

        assert_eq!(
            response
                .entries
                .iter()
                .map(|entry| (entry.status, entry.reason.clone()))
                .collect::<Vec<_>>(),
            [(ModelCompatibilityStatus::Runs as i32, None)]
        );
    }

    #[test]
    fn launch_rule_failures_and_catalog_defects_read_as_unresolvable() {
        let catalog = catalog(|model| model);
        let model = catalog.list_model_releases().remove(0);
        let target = docker_target("target", "node", ExecutionPlatform::linux_amd64(), 1);
        for error in [
            ModelLaunchResolutionError::LaunchPlan(anyhow::anyhow!(
                "vLLM launch plan has no target memory-pool total"
            )),
            ModelLaunchResolutionError::EngineArtifactSelection(
                EngineArtifactSelectionError::MultipleMatches {
                    operating_system: "linux".to_owned(),
                    architecture: "amd64".to_owned(),
                    accelerator: "nvidia",
                },
            ),
        ] {
            assert_eq!(
                profile_failure(
                    &catalog,
                    &CatalogModelId(model.model_id.clone()),
                    &model.profiles[0],
                    &target,
                    &error,
                ),
                (
                    ModelCompatibilityStatus::CannotRun,
                    reason(ModelCompatibilityReasonCode::ProfileUnresolvable)
                ),
                "{error}"
            );
        }
    }

    /// Loads the simulated-site fixture catalog with its model declaration rewritten by `edit`.
    fn catalog(edit: impl FnOnce(String) -> String) -> Catalog {
        load_catalog(&catalog_root(edit))
    }

    /// Writes the simulated-site fixture catalog with its model declaration rewritten by `edit`.
    fn catalog_root(edit: impl FnOnce(String) -> String) -> tempfile::TempDir {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site/catalog");
        let root = tempfile::tempdir().expect("catalog root");
        for directory in ["engines", "models", "hardware-classes"] {
            fs::create_dir_all(root.path().join(directory)).expect("catalog directory");
        }
        fs::copy(
            fixture.join("hardware-classes/fixture-nvidia.yaml"),
            root.path().join("hardware-classes/fixture-nvidia.yaml"),
        )
        .expect("fixture hardware class");
        fs::copy(
            fixture.join("engines/fixture.yaml"),
            root.path().join("engines/fixture.yaml"),
        )
        .expect("fixture engine");
        let model =
            fs::read_to_string(fixture.join("models/fixture-model.yaml")).expect("fixture model");
        fs::write(root.path().join("models/fixture-model.yaml"), edit(model))
            .expect("edited model");
        dotcore_catalog::test_support::write_single_release_lines(root.path());
        root
    }

    fn load_catalog(root: &tempfile::TempDir) -> Catalog {
        Catalog::load_with_policy(
            root.path(),
            OciArtifactPolicy::Development,
            crate::model::engine::declaration_validator(),
        )
        .expect("edited fixture catalog")
    }

    fn docker_target(
        target_id: &str,
        node_id: &str,
        platform: ExecutionPlatform,
        devices: usize,
    ) -> ExecutionTarget {
        ExecutionTarget {
            execution_target_id: target_id.to_owned(),
            display_name: target_id.to_owned(),
            site_node_id: node_id.to_owned(),
            platform: Some(platform.to_oci_platform()),
            accelerator_device_ids: (0..devices)
                .map(|device| format!("nvidia.com/gpu={device}"))
                .collect(),
            runtime_binding: Some(
                crate::model::engine::test_support::docker_model_runtime_binding(),
            ),
        }
    }

    /// NVIDIA accelerator observed at `now` with a 34 GB memory pool.
    fn nvidia(
        target: &ExecutionTarget,
        driver: &str,
        now: SystemTime,
    ) -> NodeAcceleratorObservation {
        NodeAcceleratorObservation::available_at(
            &target.site_node_id,
            NodeAcceleratorFacts::nvidia(driver).with_device_memory(
                "GPU-0",
                Some(34_000_000_000),
                None,
            ),
            now,
        )
    }

    /// Inventory for one target whose runtime reports `platform` at `now`, read at `now`.
    fn observed(
        target: &ExecutionTarget,
        platform: ExecutionPlatform,
        accelerator: NodeAcceleratorObservation,
        now: SystemTime,
    ) -> TargetCapabilityInventory {
        TargetCapabilityReconciler::reconcile(
            [target],
            [RuntimePlatformObservation::available_at(
                &target.execution_target_id,
                platform,
                now,
            )],
            [accelerator],
            Timing::test().node_control.capability_max_age,
            now,
        )
    }

    fn target_status(
        target: &ExecutionTarget,
        status: ModelCompatibilityStatus,
        reason: Option<ModelCompatibilityReason>,
        observed_at: SystemTime,
    ) -> TargetCompatibility {
        TargetCompatibility {
            target: Some(placement(target)),
            status: status as i32,
            reason,
            observed_at: Some(dotcore_proto::timestamp::timestamp_from(observed_at)),
        }
    }

    /// Sizing of a fixture profile at its defaults: the given prompt cache, then the engine default
    /// parallel requests, context per request and the total context derived from them, which also
    /// bounds the total, on the fixture class, which declares no sizing.
    fn unsized_profile(profile_id: &str, prompt_cache_mib: u64) -> ModelProfileSizing {
        ModelProfileSizing {
            model_id: "fixture-model".to_owned(),
            profile_id: profile_id.to_owned(),
            engine_parameter_values: Some(unsigned_parameter_values([
                ("prompt-cache-memory-mib", prompt_cache_mib),
                ("parallel-requests", 4),
                ("context-per-request", 8192),
                ("total-context", 32_768),
            ])),
            derived_total_context_tokens: Some(32_768),
            total_context_bound: Some(ContextBound {
                tokens: 32_768,
                reason: ContextBoundReason::EngineCannotUseMore as i32,
            }),
            hardware_class_estimates: vec![HardwareClassResourceEstimate {
                hardware_class_id: "fixture-nvidia".to_owned(),
                estimates: Vec::new(),
                derived_engine_parameter_values: Some(unsigned_parameter_values([
                    ("context-per-request", 8192),
                    ("total-context", 32_768),
                ])),
                launch_rejection: None,
                sizing_status: crate::model::engine::test_support::not_sized(),
                engine_release_choices: Vec::new(),
                resolved_engine_release_id: String::new(),
            }],
            unsupported_reason: SizingScenarioUnsupportedReason::Unspecified as i32,
            unsupported_hardware_class_ids: Vec::new(),
            engine_release_id: "fixture-engine".to_owned(),
        }
    }

    fn placement(target: &ExecutionTarget) -> ExactPlacement {
        ExactPlacement {
            site_node_id: target.site_node_id.clone(),
            execution_target_id: target.execution_target_id.clone(),
        }
    }

    fn oci(operating_system: &str, architecture: &str) -> OciPlatform {
        OciPlatform {
            operating_system: operating_system.to_owned(),
            architecture: architecture.to_owned(),
            variant: None,
        }
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    /// A local deployment `id` on `target` with the node `evidence` that decides how it holds
    /// memory, whose dedicated estimate is 3 GiB of accelerator memory and 1 GiB of host memory,
    /// with the accelerator memory its node reports.
    fn sized_deployment(
        target: &ExecutionTarget,
        id: &str,
        accelerator_memory: Option<
            dotcore_proto::dotcore::deployment::v1::AcceleratorMemoryObservation,
        >,
        evidence: crate::model::memory_evidence::MemoryEvidence,
    ) -> crate::model::memory_evidence::ProjectedDeployment {
        use dotcore_proto::dotcore::{
            model::v1::{
                ModelDeployment, ModelDeploymentIntent, ResolvedSizing, model_deployment_snapshot,
            },
            observation::v1::AcceleratorMemoryArchitecture,
        };

        let mut snapshot = crate::test_support::local_model_snapshot("fixture-model");
        let Some(model_deployment_snapshot::Source::Local(local)) = snapshot.source.as_mut() else {
            panic!("local snapshot");
        };
        local.sizing = Some(ResolvedSizing {
            accelerator_memory_bytes: Some(3 * GIB),
            host_memory_bytes: Some(GIB),
            ..Default::default()
        });
        local
            .selected_target
            .as_mut()
            .expect("selected target")
            .accelerator_memory_architecture = AcceleratorMemoryArchitecture::Dedicated as i32;
        crate::model::memory_evidence::ProjectedDeployment {
            deployment: ModelDeployment {
                model_deployment_id: id.to_owned(),
                intent: Some(ModelDeploymentIntent {
                    placement: Some(placement(target)),
                    ..Default::default()
                }),
                snapshot: Some(snapshot),
                accelerator_memory,
                ..Default::default()
            },
            memory: Some(evidence),
        }
    }

    /// Makes a projected deployment claim its estimate while it runs.
    fn set_claim_while_running(projected: &mut crate::model::memory_evidence::ProjectedDeployment) {
        use dotcore_proto::dotcore::model::v1::model_deployment_snapshot;

        if let Some(model_deployment_snapshot::Source::Local(local)) = projected
            .deployment
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.source.as_mut())
        {
            local.sizing.as_mut().expect("sizing").claim_while_running = true;
        }
    }

    /// Evidence of a deployment that should run and that no current node status covers.
    fn uncovered() -> crate::model::memory_evidence::MemoryEvidence {
        crate::model::memory_evidence::MemoryEvidence {
            should_run: true,
            confirmed_stop: false,
            report: None,
        }
    }

    /// Evidence of a deployment that should run, reported with `process` and `reading`.
    fn reported(
        process: crate::model::memory_evidence::Process,
        reading: crate::model::memory_evidence::Reading,
    ) -> crate::model::memory_evidence::MemoryEvidence {
        crate::model::memory_evidence::MemoryEvidence {
            report: Some(crate::model::memory_evidence::NodeReport { process, reading }),
            ..uncovered()
        }
    }

    /// Evidence of a deployment its node confirmed paused, with no current status covering it.
    fn confirmed_stop() -> crate::model::memory_evidence::MemoryEvidence {
        crate::model::memory_evidence::MemoryEvidence {
            should_run: false,
            confirmed_stop: true,
            report: None,
        }
    }
}
