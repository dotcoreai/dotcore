//! Lifecycle gate of the reconcile pass: what a declared deployment's lifecycle allows this pass.
//!
//! The gate reads a deployment's declaration and its retained record and decides whether the pass
//! removes it, pauses it, blocks it for recovery, waits for its record, rebinds or recovers its
//! retained progress, leaves it failed, or goes on to realize it. It only decides: it builds the
//! records the pass writes but calls no runtime, takes no lock, writes no state and logs nothing.

use dotcore_proto::dotcore::model::v1::{
    CurrentModelDeployment, ModelDeploymentDeclaration, ModelDeploymentDesiredState,
    ModelDeploymentStatus, ModelLifecycleRecoveryBarrier,
};

use crate::model::deployment_state::{
    desired_state, is_absent, record_for_declared_generation, resumes_after_unobserved_pause,
    resuming_state,
};
use crate::model::lifecycle::ModelLifecycleError;

/// What a deployment's lifecycle allows the pass, in the order the pass checks it.
#[derive(Debug, PartialEq)]
pub(super) enum LifecycleGate<'a> {
    /// The deployment is torn down: its workload is removed.
    Absent,

    /// The deployment is paused: its target is withdrawn and its workload paused.
    Paused,

    /// The deployment waits for recovery: its target is withdrawn and its record blocked once.
    RecoveryRequired { barrier: Option<RecordWrite> },

    /// The deployment has no retained record yet, so the pass waits for one.
    AwaitingRecord,

    /// The retained progress belongs to another lifecycle generation and is rebound to the
    /// declared one; a failed record stays failed.
    Rebind {
        write: RecordWrite,
        retained_generation: Option<u64>,
        failed: bool,
    },

    /// The deployment failed and isn't resuming: its target is withdrawn and nothing runs.
    Failed,

    /// The deployment resumes from a pause or an unobserved pause, so its resume intent is
    /// recorded before its retained workload is touched.
    RecoverResumeIntent(RecordWrite),

    /// The deployment goes on to be realized from its retained record.
    Realize(&'a CurrentModelDeployment),
}

/// A record the pass writes over the retained one it was read from.
#[derive(Debug, PartialEq)]
pub(super) struct RecordWrite {
    pub(super) record: CurrentModelDeployment,
    pub(super) expected_revision: u64,
}

/// Decides what `desired`'s lifecycle allows this pass, given its retained `record`. A desired
/// state that is neither present, paused nor torn down is a configuration error.
pub(super) fn lifecycle_gate<'a>(
    desired: &ModelDeploymentDeclaration,
    record: Option<&'a CurrentModelDeployment>,
) -> Result<LifecycleGate<'a>, ModelLifecycleError> {
    if is_absent(desired) {
        return Ok(LifecycleGate::Absent);
    }
    if desired_state(desired)? == ModelDeploymentDesiredState::Paused {
        return Ok(LifecycleGate::Paused);
    }
    if desired.lifecycle_recovery_required {
        return Ok(LifecycleGate::RecoveryRequired {
            barrier: record
                .filter(|record| record.recovery_barrier.is_none())
                .map(|record| recovery_barrier(record, desired)),
        });
    }
    let Some(record) = record else {
        return Ok(LifecycleGate::AwaitingRecord);
    };
    if let Some(rebound) = record_for_declared_generation(record, desired) {
        let failed = rebound
            .state
            .as_ref()
            .is_some_and(|state| state.status() == ModelDeploymentStatus::Failed);
        return Ok(LifecycleGate::Rebind {
            write: RecordWrite {
                record: rebound,
                expected_revision: record.record_revision,
            },
            retained_generation: record.reconciled_lifecycle_generation,
            failed,
        });
    }

    let status = record
        .state
        .as_ref()
        .map(|state| ModelDeploymentStatus::try_from(state.status));
    let failed = status == Some(Ok(ModelDeploymentStatus::Failed));
    let resumes_failed = failed && resumes_after_unobserved_pause(record, desired);
    if failed && !resumes_failed {
        return Ok(LifecycleGate::Failed);
    }
    if resumes_failed
        || matches!(
            status,
            Some(Ok(
                ModelDeploymentStatus::Paused | ModelDeploymentStatus::Pausing
            ))
        )
    {
        return Ok(LifecycleGate::RecoverResumeIntent(RecordWrite {
            record: CurrentModelDeployment {
                model_deployment_id: desired.model_deployment_id.clone(),
                reconciled_lifecycle_generation: Some(desired.lifecycle_generation),
                record_revision: 0,
                recovery_barrier: None,
                state: Some(resuming_state(desired.lifecycle_generation)),
            },
            expected_revision: record.record_revision,
        }));
    }
    Ok(LifecycleGate::Realize(record))
}

/// Builds `record` blocked by a recovery barrier at `desired`'s lifecycle generation.
fn recovery_barrier(
    record: &CurrentModelDeployment,
    desired: &ModelDeploymentDeclaration,
) -> RecordWrite {
    let mut blocked = record.clone();
    blocked.reconciled_lifecycle_generation = Some(desired.lifecycle_generation);
    blocked.recovery_barrier = Some(ModelLifecycleRecoveryBarrier {
        lifecycle_generation: desired.lifecycle_generation,
        reason: "legacy-activation-uncertain".to_owned(),
    });
    RecordWrite {
        record: blocked,
        expected_revision: record.record_revision,
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::{
        ModelDeploymentActivation, ModelDeploymentLifecycleTransition,
    };

    use super::*;
    use crate::model::test_support::{current_deployment, test_desired_deployment};

    const REVISION: u64 = 7;

    #[test]
    fn each_lifecycle_maps_to_its_gate_in_precedence_order() {
        let present = declaration(ModelDeploymentDesiredState::Present, |_| {});
        let generation = present.lifecycle_generation;
        let recovering = declaration(ModelDeploymentDesiredState::Present, |desired| {
            desired.lifecycle_recovery_required = true;
        });
        let resuming = declaration(ModelDeploymentDesiredState::Present, |desired| {
            desired.lifecycle_generation += 1;
            desired.lifecycle_transition = ModelDeploymentLifecycleTransition::Resume as i32;
        });
        let ready = record(ModelDeploymentStatus::Ready, |_| {});
        let failed = record(ModelDeploymentStatus::Failed, |_| {});
        let paused = record(ModelDeploymentStatus::Paused, |_| {});
        let pausing = record(ModelDeploymentStatus::Pausing, |_| {});
        let barred = record(ModelDeploymentStatus::Ready, |record| {
            record.recovery_barrier = Some(ModelLifecycleRecoveryBarrier {
                lifecycle_generation: generation,
                reason: "legacy-activation-uncertain".to_owned(),
            });
        });
        let other_activation = record(ModelDeploymentStatus::Ready, |record| {
            record.state.as_mut().expect("state").activation = Some(ModelDeploymentActivation {
                phase: 0,
                workload_generation: None,
                lifecycle_generation: generation + 1,
            });
        });
        let failed_elsewhere = record(ModelDeploymentStatus::Failed, |record| {
            record.reconciled_lifecycle_generation = Some(generation + 1);
        });
        let resuming_generation = resuming.lifecycle_generation;

        let rows: Vec<(
            &str,
            ModelDeploymentDeclaration,
            Option<&CurrentModelDeployment>,
            LifecycleGate<'_>,
        )> = vec![
            (
                "torn down",
                declaration(ModelDeploymentDesiredState::Teardown, |_| {}),
                None,
                LifecycleGate::Absent,
            ),
            (
                "torn down before recovery and failure",
                declaration(ModelDeploymentDesiredState::Teardown, |desired| {
                    desired.lifecycle_recovery_required = true;
                }),
                Some(&failed),
                LifecycleGate::Absent,
            ),
            (
                "paused before recovery",
                declaration(ModelDeploymentDesiredState::Paused, |desired| {
                    desired.lifecycle_recovery_required = true;
                }),
                Some(&failed),
                LifecycleGate::Paused,
            ),
            (
                "recovery blocks a record without a barrier",
                recovering.clone(),
                Some(&ready),
                LifecycleGate::RecoveryRequired {
                    barrier: Some(RecordWrite {
                        record: CurrentModelDeployment {
                            reconciled_lifecycle_generation: Some(generation),
                            recovery_barrier: Some(ModelLifecycleRecoveryBarrier {
                                lifecycle_generation: generation,
                                reason: "legacy-activation-uncertain".to_owned(),
                            }),
                            ..ready.clone()
                        },
                        expected_revision: REVISION,
                    }),
                },
            ),
            (
                "recovery leaves a barred record",
                recovering.clone(),
                Some(&barred),
                LifecycleGate::RecoveryRequired { barrier: None },
            ),
            (
                "recovery without a record",
                recovering,
                None,
                LifecycleGate::RecoveryRequired { barrier: None },
            ),
            (
                "no record yet",
                present.clone(),
                None,
                LifecycleGate::AwaitingRecord,
            ),
            (
                "activation of another generation rebinds",
                present.clone(),
                Some(&other_activation),
                LifecycleGate::Rebind {
                    write: RecordWrite {
                        record: record_for_declared_generation(&other_activation, &present)
                            .expect("rebound record"),
                        expected_revision: REVISION,
                    },
                    retained_generation: Some(generation),
                    failed: false,
                },
            ),
            (
                "failure of another generation rebinds failed",
                present.clone(),
                Some(&failed_elsewhere),
                LifecycleGate::Rebind {
                    write: RecordWrite {
                        record: CurrentModelDeployment {
                            reconciled_lifecycle_generation: Some(generation),
                            ..failed_elsewhere.clone()
                        },
                        expected_revision: REVISION,
                    },
                    retained_generation: Some(generation + 1),
                    failed: true,
                },
            ),
            (
                "failed and not resuming",
                present.clone(),
                Some(&failed),
                LifecycleGate::Failed,
            ),
            (
                "a resume after an unobserved pause recovers the intent",
                resuming,
                Some(&failed),
                LifecycleGate::RecoverResumeIntent(resume_intent(resuming_generation)),
            ),
            (
                "a paused record recovers the intent",
                present.clone(),
                Some(&paused),
                LifecycleGate::RecoverResumeIntent(resume_intent(generation)),
            ),
            (
                "a pausing record recovers the intent",
                present.clone(),
                Some(&pausing),
                LifecycleGate::RecoverResumeIntent(resume_intent(generation)),
            ),
            (
                "a ready record is realized",
                present,
                Some(&ready),
                LifecycleGate::Realize(&ready),
            ),
        ];

        for (row, desired, record, expected) in rows {
            let gate = lifecycle_gate(&desired, record).expect(row);
            assert_eq!(without_times(gate), without_times(expected), "{row}");
        }
    }

    #[test]
    fn an_unspecified_desired_state_is_a_configuration_error() {
        let desired = declaration(ModelDeploymentDesiredState::Unspecified, |_| {});

        assert!(matches!(
            lifecycle_gate(&desired, None),
            Err(ModelLifecycleError::Configuration(_))
        ));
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

    /// A retained record of the declared generation at `REVISION`, in `status`.
    fn record(
        status: ModelDeploymentStatus,
        change: impl FnOnce(&mut CurrentModelDeployment),
    ) -> CurrentModelDeployment {
        let mut record = current_deployment("deployment");
        record.record_revision = REVISION;
        record.reconciled_lifecycle_generation = Some(
            test_desired_deployment("model", ModelDeploymentDesiredState::Present)
                .lifecycle_generation,
        );
        record.state.as_mut().expect("state").status = status as i32;
        change(&mut record);
        record
    }

    fn resume_intent(lifecycle_generation: u64) -> RecordWrite {
        RecordWrite {
            record: CurrentModelDeployment {
                model_deployment_id: "deployment".to_owned(),
                reconciled_lifecycle_generation: Some(lifecycle_generation),
                record_revision: 0,
                recovery_barrier: None,
                state: Some(resuming_state(lifecycle_generation)),
            },
            expected_revision: REVISION,
        }
    }

    /// Clears the wall-clock times of the records a gate writes, which differ between builds.
    fn without_times(gate: LifecycleGate<'_>) -> LifecycleGate<'_> {
        let clear = |mut write: RecordWrite| {
            if let Some(state) = write.record.state.as_mut() {
                state.started_at = None;
                state.updated_at = None;
            }
            write
        };
        match gate {
            LifecycleGate::RecoveryRequired { barrier } => LifecycleGate::RecoveryRequired {
                barrier: barrier.map(clear),
            },
            LifecycleGate::Rebind {
                write,
                retained_generation,
                failed,
            } => LifecycleGate::Rebind {
                write: clear(write),
                retained_generation,
                failed,
            },
            LifecycleGate::RecoverResumeIntent(write) => {
                LifecycleGate::RecoverResumeIntent(clear(write))
            }
            gate => gate,
        }
    }
}
