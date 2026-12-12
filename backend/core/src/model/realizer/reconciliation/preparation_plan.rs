//! Preparation plan of the reconcile pass: which declared deployments get their artifacts prepared.
//!
//! Before the pass realizes deployments, preparation fetches what each one needs. The plan says
//! whether a deployment's declaration and retained record let preparation start, and whether a
//! runtime that prepares realizations itself first records the startup as admitted. It only
//! decides: it builds the record the pass writes, stamped with the time the pass gives it, but
//! reads no clock, calls no runtime, takes no lock, writes no state and logs nothing.

use dotcore_proto::{
    dotcore::model::v1::{
        CurrentModelDeployment, ModelDeploymentDeclaration, ModelDeploymentDesiredState,
        ModelDeploymentStatus, ModelWorkloadProcess,
    },
    google::protobuf::Timestamp,
};
use dotcore_runtime::WorkloadAssetMaterialization;

use super::lifecycle_gate::RecordWrite;
use crate::model::deployment_state::{
    desired_state, generation_state, is_absent, needs_generation_rebind,
    realization_startup_admitted_state_at,
};
use crate::model::lifecycle::ModelLifecycleError;

/// Whether preparation starts for a deployment.
#[derive(Debug, PartialEq)]
pub(super) enum PreparationPlan {
    /// Preparation waits: the deployment is torn down, paused or blocked for recovery, or its
    /// record must first be rebound, resumed or is failed, which the reconcile pass handles.
    Skip,

    /// Preparation goes on to its target checks.
    Prepare,
}

/// What preparation records before a runtime prepares a deployment's realization itself.
#[derive(Debug, PartialEq)]
pub(super) enum StartupAdmission {
    /// The deployment's artifacts are prepared on the host, so no startup is admitted here.
    NotNeeded,

    /// The first realization's startup is recorded as admitted before it is prepared.
    Admit(Box<RecordWrite>),

    /// The realization was already started once, so preparation doesn't start it again.
    Skip,
}

/// Decides whether preparation starts for `desired`, given its retained `record`. A desired state
/// that is neither present, paused nor torn down is a configuration error, unless the deployment
/// is blocked for recovery.
pub(super) fn preparation_plan(
    desired: &ModelDeploymentDeclaration,
    record: Option<&CurrentModelDeployment>,
) -> Result<PreparationPlan, ModelLifecycleError> {
    if is_absent(desired)
        || desired.lifecycle_recovery_required
        || desired_state(desired)? == ModelDeploymentDesiredState::Paused
    {
        return Ok(PreparationPlan::Skip);
    }
    let waits_for_reconcile = record.is_some_and(|record| {
        needs_generation_rebind(record, desired)
            || record.state.as_ref().is_some_and(|state| {
                matches!(
                    ModelDeploymentStatus::try_from(state.status),
                    Ok(ModelDeploymentStatus::Failed
                        | ModelDeploymentStatus::Paused
                        | ModelDeploymentStatus::Pausing)
                )
            })
    });
    Ok(if waits_for_reconcile {
        PreparationPlan::Skip
    } else {
        PreparationPlan::Prepare
    })
}

/// Decides what preparation records for `desired` before a runtime with `host_mounts` prepares
/// it, given its retained `record`; the record it builds is stamped at `now`.
pub(super) fn startup_admission(
    host_mounts: WorkloadAssetMaterialization,
    desired: &ModelDeploymentDeclaration,
    record: Option<&CurrentModelDeployment>,
    now: Timestamp,
) -> StartupAdmission {
    if host_mounts != WorkloadAssetMaterialization::ReferenceOnly {
        return StartupAdmission::NotNeeded;
    }
    let admitted =
        realization_startup_admitted_state_at(generation_state(record, desired).as_ref(), now);
    match (record, admitted) {
        (Some(record), Some(state)) => StartupAdmission::Admit(Box::new(RecordWrite {
            record: CurrentModelDeployment {
                model_deployment_id: desired.model_deployment_id.clone(),
                reconciled_lifecycle_generation: Some(desired.lifecycle_generation),
                record_revision: 0,
                recovery_barrier: None,
                state: Some(state),
                workload_process: ModelWorkloadProcess::Unspecified as i32,
            },
            expected_revision: record.record_revision,
        })),
        _ => StartupAdmission::Skip,
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::{ModelDeploymentActivation, ModelDeploymentState};

    use super::*;
    use crate::model::deployment_state::{first_realization_pending_state, loading_state};
    use crate::model::test_support::{current_deployment, test_desired_deployment};

    const REVISION: u64 = 7;

    const NOW: Timestamp = Timestamp {
        seconds: 1_800_000_000,
        nanos: 0,
    };

    #[test]
    fn each_deployment_maps_to_its_plan_in_precedence_order() {
        let present = declaration(ModelDeploymentDesiredState::Present, |_| {});
        let generation = present.lifecycle_generation;
        let loading = record(loading_state(), |_| {});
        let failed = record(status_state(ModelDeploymentStatus::Failed), |_| {});
        let paused = record(status_state(ModelDeploymentStatus::Paused), |_| {});
        let pausing = record(status_state(ModelDeploymentStatus::Pausing), |_| {});
        let other_activation = record(loading_state(), |record| {
            record.state.as_mut().expect("state").activation = Some(ModelDeploymentActivation {
                phase: 0,
                workload_generation: None,
                lifecycle_generation: generation + 1,
            });
        });

        let rows: Vec<(
            &str,
            ModelDeploymentDeclaration,
            Option<&CurrentModelDeployment>,
            PreparationPlan,
        )> = vec![
            (
                "torn down",
                declaration(ModelDeploymentDesiredState::Teardown, |_| {}),
                Some(&loading),
                PreparationPlan::Skip,
            ),
            (
                "blocked for recovery",
                declaration(ModelDeploymentDesiredState::Present, |desired| {
                    desired.lifecycle_recovery_required = true;
                }),
                Some(&loading),
                PreparationPlan::Skip,
            ),
            (
                "recovery before an unspecified desired state",
                declaration(ModelDeploymentDesiredState::Unspecified, |desired| {
                    desired.lifecycle_recovery_required = true;
                }),
                Some(&loading),
                PreparationPlan::Skip,
            ),
            (
                "paused",
                declaration(ModelDeploymentDesiredState::Paused, |_| {}),
                Some(&loading),
                PreparationPlan::Skip,
            ),
            (
                "an activation of another generation is rebound first",
                present.clone(),
                Some(&other_activation),
                PreparationPlan::Skip,
            ),
            (
                "a failed record",
                present.clone(),
                Some(&failed),
                PreparationPlan::Skip,
            ),
            (
                "a paused record is resumed first",
                present.clone(),
                Some(&paused),
                PreparationPlan::Skip,
            ),
            (
                "a pausing record is resumed first",
                present.clone(),
                Some(&pausing),
                PreparationPlan::Skip,
            ),
            (
                "a loading record",
                present.clone(),
                Some(&loading),
                PreparationPlan::Prepare,
            ),
            ("no record yet", present, None, PreparationPlan::Prepare),
        ];

        for (row, desired, record, expected) in rows {
            assert_eq!(
                preparation_plan(&desired, record).expect(row),
                expected,
                "{row}"
            );
        }
    }

    #[test]
    fn an_unspecified_desired_state_is_a_configuration_error() {
        let desired = declaration(ModelDeploymentDesiredState::Unspecified, |_| {});

        assert!(matches!(
            preparation_plan(&desired, None),
            Err(ModelLifecycleError::Configuration(_))
        ));
    }

    #[test]
    fn only_a_pending_first_realization_on_a_preparing_runtime_is_admitted() {
        let desired = declaration(ModelDeploymentDesiredState::Present, |_| {});
        let pending = record(first_realization_pending_state(), |record| {
            record.reconciled_lifecycle_generation = Some(desired.lifecycle_generation);
        });
        let loading = record(loading_state(), |_| {});

        let rows = [
            (
                "artifacts prepared on the host",
                WorkloadAssetMaterialization::Physical,
                Some(&pending),
                StartupAdmission::NotNeeded,
            ),
            (
                "a pending first realization is admitted",
                WorkloadAssetMaterialization::ReferenceOnly,
                Some(&pending),
                StartupAdmission::Admit(Box::new(RecordWrite {
                    record: CurrentModelDeployment {
                        model_deployment_id: "deployment".to_owned(),
                        reconciled_lifecycle_generation: Some(desired.lifecycle_generation),
                        record_revision: 0,
                        recovery_barrier: None,
                        state: realization_startup_admitted_state_at(pending.state.as_ref(), NOW),
                        workload_process: ModelWorkloadProcess::Unspecified as i32,
                    },
                    expected_revision: REVISION,
                })),
            ),
            (
                "a realization started before",
                WorkloadAssetMaterialization::ReferenceOnly,
                Some(&loading),
                StartupAdmission::Skip,
            ),
            (
                "no record",
                WorkloadAssetMaterialization::ReferenceOnly,
                None,
                StartupAdmission::Skip,
            ),
        ];

        for (row, host_mounts, record, expected) in rows {
            assert_eq!(
                startup_admission(host_mounts, &desired, record, NOW),
                expected,
                "{row}"
            );
        }
    }

    fn declaration(
        desired_state: ModelDeploymentDesiredState,
        change: impl FnOnce(&mut ModelDeploymentDeclaration),
    ) -> ModelDeploymentDeclaration {
        let mut desired = test_desired_deployment("model", ModelDeploymentDesiredState::Present);
        desired.desired_state = desired_state as i32;
        change(&mut desired);
        desired
    }

    /// A retained record at `REVISION` holding `state`.
    fn record(
        state: ModelDeploymentState,
        change: impl FnOnce(&mut CurrentModelDeployment),
    ) -> CurrentModelDeployment {
        let mut record = current_deployment("deployment");
        record.record_revision = REVISION;
        record.state = Some(state);
        change(&mut record);
        record
    }

    fn status_state(status: ModelDeploymentStatus) -> ModelDeploymentState {
        ModelDeploymentState {
            status: status as i32,
            ..loading_state()
        }
    }
}
