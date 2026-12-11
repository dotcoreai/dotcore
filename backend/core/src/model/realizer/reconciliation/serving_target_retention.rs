//! Serving target retention of the reconcile pass: which published targets survive into the pass.
//!
//! Before the pass acts on any engine, retention decides for each declared deployment whether its
//! serving target is withdrawn for good this pass, withdrawn because its engine may be replaced, or
//! kept once its running engine is probed ready. A deployment the pass doesn't serve has its target
//! withdrawn here only. It only decides: it calls no runtime, takes no lock, writes no state and
//! logs nothing.

use dotcore_proto::dotcore::model::v1::{
    CurrentModelDeployment, ModelDeploymentDeclaration, ModelDeploymentDesiredState,
    ModelDeploymentStatus,
};
use dotcore_runtime::{ObservedWorkload, WorkloadObservation};

use crate::dispatch::model::TargetObservation;
use crate::model::deployment_state::{desired_state, is_absent};
use crate::model::lifecycle::ModelLifecycleError;

/// What retention does with a deployment's serving target, in the order it checks it.
#[derive(Debug, PartialEq)]
pub(super) enum ServingTargetRetention<'a> {
    /// The pass doesn't serve the deployment: it is torn down, paused, failed or has no record
    /// yet. Its target is withdrawn, and no later step of the pass withdraws it again.
    Unserved,

    /// No running engine is observed, so the target is withdrawn.
    Withdraw,

    /// The engine runs: its launch is checked before its target can be kept.
    Check { workload: &'a ObservedWorkload },
}

/// What the pass would launch for a deployment whose engine runs.
#[derive(Debug)]
pub(super) enum SelectedLaunch {
    /// The deployment's artifacts aren't prepared yet.
    Waiting,

    /// The deployment's artifacts were replaced, so the pass replaces its engine.
    ArtifactsReplaced,

    /// The pass would launch the workload of `reconcile_generation`.
    Current { reconcile_generation: u64 },
}

/// What retention does with the target of a running engine, given what the pass would launch.
#[derive(Debug, PartialEq)]
pub(super) enum LaunchRetention {
    /// The engine is about to be replaced or can't be launched yet, so its target is withdrawn
    /// before the pass acts on it.
    Withdraw,

    /// The engine is the one the pass would launch: it is probed and its target kept if ready.
    Probe,
}

/// Decides what retention does with `desired`'s target, given its retained `record` and what the
/// runtime observed of its engine. A desired state that is neither present, paused nor torn down
/// is a configuration error.
pub(super) fn serving_target_retention<'a>(
    desired: &ModelDeploymentDeclaration,
    record: Option<&CurrentModelDeployment>,
    observation: Option<&'a TargetObservation>,
) -> Result<ServingTargetRetention<'a>, ModelLifecycleError> {
    if is_absent(desired)
        || desired_state(desired)? == ModelDeploymentDesiredState::Paused
        || record.is_none_or(|record| {
            record.state.as_ref().is_some_and(|state| {
                ModelDeploymentStatus::try_from(state.status) == Ok(ModelDeploymentStatus::Failed)
            })
        })
    {
        return Ok(ServingTargetRetention::Unserved);
    }
    Ok(match observation {
        Some(TargetObservation {
            observation: WorkloadObservation::Running(workload),
            ..
        }) => ServingTargetRetention::Check { workload },
        _ => ServingTargetRetention::Withdraw,
    })
}

/// Decides what retention does with the target of the running `workload`, given the `launch` the
/// pass would run.
pub(super) fn launch_retention(
    workload: &ObservedWorkload,
    launch: SelectedLaunch,
) -> LaunchRetention {
    match launch {
        SelectedLaunch::Current {
            reconcile_generation,
        } if workload.correlation.reconcile_generation == reconcile_generation => {
            LaunchRetention::Probe
        }
        _ => LaunchRetention::Withdraw,
    }
}

#[cfg(test)]
mod tests {
    use dotcore_runtime::{RuntimeBackendId, WorkloadCorrelation, WorkloadId};

    use super::*;
    use crate::model::test_support::{current_deployment, test_desired_deployment};

    const GENERATION: u64 = 11;

    #[test]
    fn each_deployment_maps_to_its_retention_in_precedence_order() {
        let ready = record(ModelDeploymentStatus::Ready);
        let failed = record(ModelDeploymentStatus::Failed);
        let paused = record(ModelDeploymentStatus::Paused);
        let running = observed(WorkloadObservation::Running(workload()));
        let starting = observed(WorkloadObservation::Starting(workload()));
        let running_workload = workload();

        let rows: Vec<RetentionRow<'_>> = vec![
            (
                "torn down",
                declaration(ModelDeploymentDesiredState::Teardown),
                Some(&ready),
                Some(&running),
                ServingTargetRetention::Unserved,
            ),
            (
                "paused",
                declaration(ModelDeploymentDesiredState::Paused),
                Some(&ready),
                Some(&running),
                ServingTargetRetention::Unserved,
            ),
            (
                "no record yet",
                declaration(ModelDeploymentDesiredState::Present),
                None,
                Some(&running),
                ServingTargetRetention::Unserved,
            ),
            (
                "failed",
                declaration(ModelDeploymentDesiredState::Present),
                Some(&failed),
                Some(&running),
                ServingTargetRetention::Unserved,
            ),
            (
                "a paused record with a running engine is checked",
                declaration(ModelDeploymentDesiredState::Present),
                Some(&paused),
                Some(&running),
                ServingTargetRetention::Check {
                    workload: &running_workload,
                },
            ),
            (
                "a running engine is checked",
                declaration(ModelDeploymentDesiredState::Present),
                Some(&ready),
                Some(&running),
                ServingTargetRetention::Check {
                    workload: &running_workload,
                },
            ),
            (
                "a starting engine is withdrawn",
                declaration(ModelDeploymentDesiredState::Present),
                Some(&ready),
                Some(&starting),
                ServingTargetRetention::Withdraw,
            ),
            (
                "no engine observed",
                declaration(ModelDeploymentDesiredState::Present),
                Some(&ready),
                None,
                ServingTargetRetention::Withdraw,
            ),
        ];

        for (row, desired, record, observation, expected) in rows {
            assert_eq!(
                serving_target_retention(&desired, record, observation).expect(row),
                expected,
                "{row}"
            );
        }
    }

    #[test]
    fn an_unspecified_desired_state_is_a_configuration_error() {
        let desired = declaration(ModelDeploymentDesiredState::Unspecified);

        assert!(matches!(
            serving_target_retention(&desired, None, None),
            Err(ModelLifecycleError::Configuration(_))
        ));
    }

    #[test]
    fn a_running_engine_keeps_its_target_only_as_the_launch_the_pass_would_run() {
        let rows = [
            (
                "artifacts not prepared yet",
                SelectedLaunch::Waiting,
                LaunchRetention::Withdraw,
            ),
            (
                "replaced artifacts",
                SelectedLaunch::ArtifactsReplaced,
                LaunchRetention::Withdraw,
            ),
            (
                "another workload generation",
                SelectedLaunch::Current {
                    reconcile_generation: GENERATION + 1,
                },
                LaunchRetention::Withdraw,
            ),
            (
                "the workload the pass would launch",
                SelectedLaunch::Current {
                    reconcile_generation: GENERATION,
                },
                LaunchRetention::Probe,
            ),
        ];

        for (row, launch, expected) in rows {
            assert_eq!(launch_retention(&workload(), launch), expected, "{row}");
        }
    }

    /// One retention table row: its name, the declaration, the retained record, the observation,
    /// and the expected retention.
    type RetentionRow<'a> = (
        &'a str,
        ModelDeploymentDeclaration,
        Option<&'a CurrentModelDeployment>,
        Option<&'a TargetObservation>,
        ServingTargetRetention<'a>,
    );

    fn declaration(desired_state: ModelDeploymentDesiredState) -> ModelDeploymentDeclaration {
        let mut desired = test_desired_deployment("model", ModelDeploymentDesiredState::Present);
        desired.desired_state = desired_state as i32;
        desired
    }

    fn record(status: ModelDeploymentStatus) -> CurrentModelDeployment {
        let mut record = current_deployment("deployment");
        record.state.as_mut().expect("state").status = status as i32;
        record
    }

    fn observed(observation: WorkloadObservation) -> TargetObservation {
        TargetObservation {
            execution_target_id: "target-one".to_owned(),
            observation,
        }
    }

    fn workload() -> ObservedWorkload {
        ObservedWorkload {
            workload_id: WorkloadId("workload".to_owned()),
            correlation: WorkloadCorrelation {
                owner_id: "deployment".to_owned(),
                reconcile_generation: GENERATION,
            },
            backend_id: RuntimeBackendId("runtime/test".to_owned()),
            loopback_endpoints: Vec::new(),
            services: Vec::new(),
            host_process: None,
        }
    }
}
