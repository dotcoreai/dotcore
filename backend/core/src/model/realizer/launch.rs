//! Resolves a desired local model deployment into the runtime workload launch used
//! to start its engine.
//!
//! Every controller path resolves the same exact site execution target retained in
//! the deployment placement, so launch cannot silently move between targets. The launch
//! carries the memory the deployment is expected to use, for runtimes that simulate it.

use dotcore_artifact::PreparedModelArtifacts;
use dotcore_domain::SiteNodeId;
use dotcore_proto::dotcore::{
    catalog::v1::HardwareRequirements,
    model::v1::{ModelDeploymentDeclaration, ResolvedSizing},
    site::v1::ExecutionTarget as SiteExecutionTarget,
};
use dotcore_runtime::{ExecutionTarget, WorkloadExpectedMemory, WorkloadLaunch};

use crate::model::deployment_state::{
    catalog_configuration, configuration, configuration_with_source,
};
use crate::model::engine::{EngineIntegrationRegistry, resolved_launch::ResolvedModelLaunch};
use crate::model::lifecycle::ModelLifecycleError;

pub(super) fn protected_values(
    assignment: &dotcore_proto::dotcore::model::private::v1::ModelAssignment,
) -> impl Iterator<Item = String> + '_ {
    assignment.redaction.iter().map(|p| p.value.clone()).chain(
        assignment.launch_inputs.iter().flat_map(|inputs| {
            dotcore_catalog::launch_argument_secrets(&inputs.custom_arguments, None)
                .map(str::to_owned)
                .chain(inputs.literals.iter().map(|v| v.value.clone()))
        }),
    )
}

pub(in crate::model) fn workload_launch(
    desired: &ModelDeploymentDeclaration,
    site_target: &SiteExecutionTarget,
    artifacts: &PreparedModelArtifacts,
) -> Result<WorkloadLaunch, ModelLifecycleError> {
    bound_launch(desired, site_target, artifacts, None)
}

pub(super) fn bound_launch(
    desired: &ModelDeploymentDeclaration,
    site_target: &SiteExecutionTarget,
    artifacts: &PreparedModelArtifacts,
    assignment: Option<&dotcore_proto::dotcore::model::private::v1::ModelAssignment>,
) -> Result<WorkloadLaunch, ModelLifecycleError> {
    let mut resolved = resolved_launch(desired)?;
    if let Some(assignment) = assignment {
        resolved
            .bind(assignment.launch_inputs.as_ref())
            .map_err(catalog_configuration)?;
    }
    let target = execution_target(site_target)?;
    let mut spec = EngineIntegrationRegistry::production()
        .materialize_workload(&resolved, &target, artifacts, &desired.model_deployment_id)
        .map_err(|error| ModelLifecycleError::EngineIntegration(error.into()))?;
    spec.expected_memory = expected_memory(
        resolved.snapshot.sizing.as_ref(),
        resolved
            .snapshot
            .hardware_support
            .as_ref()
            .and_then(|support| support.hardware_requirements.as_ref()),
        &target.accelerator_device_ids,
    );
    Ok(WorkloadLaunch::new(
        desired.model_deployment_id.clone(),
        target,
        spec,
    ))
}

pub(in crate::model) fn resolved_launch(
    desired: &ModelDeploymentDeclaration,
) -> Result<ResolvedModelLaunch, ModelLifecycleError> {
    ResolvedModelLaunch::from_declaration(desired).map_err(catalog_configuration)
}

pub(in crate::model) fn selected_target<'a>(
    site: &'a dotcore_proto::dotcore::site::v1::Site,
    desired: &ModelDeploymentDeclaration,
) -> Result<&'a SiteExecutionTarget, ModelLifecycleError> {
    let placement = desired
        .placement
        .as_ref()
        .ok_or_else(|| configuration("local model deployment has no exact placement"))?;
    let target = site
        .execution_targets
        .iter()
        .find(|target| target.execution_target_id == placement.execution_target_id)
        .ok_or_else(|| {
            configuration(format!(
                "execution target {:?} is missing",
                placement.execution_target_id
            ))
        })?;
    if target.site_node_id != placement.site_node_id {
        return Err(configuration(format!(
            "node {:?} does not own execution target {:?}",
            placement.site_node_id, placement.execution_target_id
        )));
    }
    Ok(target)
}

pub(super) fn execution_target(
    site_target: &SiteExecutionTarget,
) -> Result<ExecutionTarget, ModelLifecycleError> {
    Ok(ExecutionTarget {
        managed_node_id: site_target
            .site_node_id
            .parse::<SiteNodeId>()
            .map_err(|error| {
                configuration_with_source(
                    format!(
                        "execution target {:?} has an invalid node identity",
                        site_target.execution_target_id
                    ),
                    error,
                )
            })?,
        accelerator_device_ids: site_target.accelerator_device_ids.clone(),
    })
}

/// Returns the memory a resolved estimate expects a workload on `devices` to use: the
/// accelerator estimate split evenly across the devices, the first one taking any remainder, and
/// the host estimate. A whole-pool claim isn't what the engine uses, and using all of it beside
/// anything else would read past the pool's total: the workload expects the hardware class's
/// per-device minimum on each device instead, at most the claim, or half the claim without one.
/// Without an estimate, or without a device for its accelerator part, that part expects nothing.
fn expected_memory(
    sizing: Option<&ResolvedSizing>,
    minimums: Option<&HardwareRequirements>,
    devices: &[String],
) -> WorkloadExpectedMemory {
    let Some(sizing) = sizing else {
        return WorkloadExpectedMemory::default();
    };
    let device_count = devices.len() as u64;
    let estimate = sizing.accelerator_memory_bytes.unwrap_or_default();
    let minimum_per_device =
        minimums.map_or(0, |minimums| minimums.minimum_memory_bytes_per_device);
    let accelerator_bytes = match (sizing.whole_pool_claim, minimum_per_device) {
        (false, _) => estimate,
        (true, 0) => estimate / 2,
        // On a busy device the claim is what is left, which a minimum may exceed.
        (true, minimum) => minimum.saturating_mul(device_count).min(estimate),
    };
    let device_bytes = if accelerator_bytes == 0 || device_count == 0 {
        Default::default()
    } else {
        let share = accelerator_bytes / device_count;
        let remainder = accelerator_bytes % device_count;
        devices
            .iter()
            .enumerate()
            .map(|(index, device)| {
                let bytes = if index == 0 { share + remainder } else { share };
                (device.clone(), bytes)
            })
            .collect()
    };
    WorkloadExpectedMemory {
        device_bytes,
        host_bytes: sizing.host_memory_bytes.unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn the_resolved_estimate_is_split_across_the_target_devices_beside_host_memory() {
        let sizing = ResolvedSizing {
            accelerator_memory_bytes: Some(10),
            derived_engine_parameter_ids: Vec::new(),
            host_memory_bytes: Some(7),
            claim_while_running: false,
            engine_margin_bytes: None,
            whole_pool_claim: false,
            status: None,
        };
        let devices = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();

        assert_eq!(
            expected_memory(Some(&sizing), None, &devices(&["gpu-a"])),
            WorkloadExpectedMemory {
                device_bytes: BTreeMap::from([("gpu-a".to_owned(), 10)]),
                host_bytes: 7,
            }
        );
        assert_eq!(
            expected_memory(Some(&sizing), None, &devices(&["gpu-a", "gpu-b", "gpu-c"])),
            WorkloadExpectedMemory {
                device_bytes: BTreeMap::from([
                    ("gpu-a".to_owned(), 4),
                    ("gpu-b".to_owned(), 3),
                    ("gpu-c".to_owned(), 3),
                ]),
                host_bytes: 7,
            }
        );
        assert_eq!(
            expected_memory(Some(&sizing), None, &[]),
            WorkloadExpectedMemory {
                device_bytes: BTreeMap::new(),
                host_bytes: 7,
            }
        );
        assert_eq!(
            expected_memory(None, None, &devices(&["gpu-a"])),
            WorkloadExpectedMemory::default()
        );
    }

    #[test]
    fn a_whole_pool_claim_expects_the_per_device_minimum_up_to_the_claim_or_half_the_claim() {
        let claim = ResolvedSizing {
            accelerator_memory_bytes: Some(20),
            derived_engine_parameter_ids: Vec::new(),
            host_memory_bytes: Some(3),
            claim_while_running: true,
            engine_margin_bytes: None,
            whole_pool_claim: true,
            status: None,
        };
        let devices = ["gpu-a".to_owned(), "gpu-b".to_owned()];
        let minimums = |per_device| HardwareRequirements {
            minimum_memory_bytes_per_device: per_device,
            minimum_system_memory_bytes: 1,
        };

        assert_eq!(
            expected_memory(Some(&claim), Some(&minimums(4)), &devices),
            WorkloadExpectedMemory {
                device_bytes: BTreeMap::from([("gpu-a".to_owned(), 4), ("gpu-b".to_owned(), 4)]),
                host_bytes: 3,
            }
        );
        assert_eq!(
            expected_memory(Some(&claim), Some(&minimums(0)), &devices),
            WorkloadExpectedMemory {
                device_bytes: BTreeMap::from([("gpu-a".to_owned(), 5), ("gpu-b".to_owned(), 5)]),
                host_bytes: 3,
            }
        );
        // A claim on busy devices below the minimum caps it.
        assert_eq!(
            expected_memory(Some(&claim), Some(&minimums(15)), &devices),
            WorkloadExpectedMemory {
                device_bytes: BTreeMap::from([("gpu-a".to_owned(), 10), ("gpu-b".to_owned(), 10)]),
                host_bytes: 3,
            }
        );
    }
}
