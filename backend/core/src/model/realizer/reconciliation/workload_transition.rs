//! Workload transition of the reconcile pass: what the pass does with a deployment's engine.
//!
//! From what the runtime observed of the engine, the deployment's resume activation and the
//! generations it expects, the transition decides whether the pass replaces a stale workload,
//! creates or starts one, records a lost or unconfirmed resume start, or only observes it. It only
//! decides: it calls no runtime, takes no lock, writes no state and logs nothing. Whether a
//! stopped engine restarts spends crash budget, so the pass asks the crash tracker for it, and
//! the stopped action turns that answer into what the pass does.

use std::time::SystemTime;

use dotcore_domain::deployment::crash::{CrashDecision, CrashFailure};
use dotcore_proto::dotcore::model::v1::{
    ModelDeploymentActivationPhase, ModelDeploymentState, ModelDeploymentStatus,
};
use dotcore_runtime::{ObservedWorkload, WorkloadObservation};

use crate::dispatch::model::TargetObservation;
use crate::model::deployment_state::{
    observation_identity, resume_matches_generation, resume_matches_lifecycle, resume_phase,
};

/// What the pass does with a deployment's engine, in the order the pass checks it.
#[derive(Debug, PartialEq)]
pub(super) enum WorkloadTransition {
    /// The workload belongs to another generation, runs replaced artifacts or is unusable: it is
    /// stopped and removed as far as it still exists, then created again.
    ReplaceStale(StaleWorkload),

    /// A replacement is due, but the observation names no workload to replace.
    StaleUnidentified,

    /// No workload is observed, so one is created; `engine_vanished` when the deployment was
    /// realized before, so its engine bindings are retired first.
    Create { engine_vanished: bool },

    /// The workload vanished while its resume start was in flight, so the start outcome is lost.
    StartOutcomeLost,

    /// The runtime confirmed the workload is gone, so it is created again;
    /// `reset_resume_activation` when a resume was waiting to start it.
    Recreate { reset_resume_activation: bool },

    /// The workload stopped while its resume start was in flight, so the start is unconfirmed.
    StartUnconfirmed {
        workload: ObservedWorkload,
        exit_status: Option<i64>,
        out_of_memory_killed: bool,
        exited_at: Option<SystemTime>,
    },

    /// A resume waits to start the stopped workload.
    ResumeStart {
        execution_target_id: String,
        workload: ObservedWorkload,
    },

    /// The workload stopped on its own: it is started again unless its crash budget is spent.
    Stopped {
        execution_target_id: String,
        workload: ObservedWorkload,
        exit_status: Option<i64>,
        out_of_memory_killed: bool,
        exited_at: Option<SystemTime>,
    },

    /// The workload is starting or running.
    Running(WorkloadObservation),

    /// The workload is in another state the pass only records.
    Observe(WorkloadObservation),
}

/// A workload to replace, with the runtime actions it still needs.
#[derive(Debug, PartialEq)]
pub(super) struct StaleWorkload {
    pub(super) execution_target_id: String,
    pub(super) workload: ObservedWorkload,
    pub(super) stop: bool,
    pub(super) remove: bool,
}

/// What the pass does with an engine that stopped on its own, once the crash rule decided.
#[derive(Debug, PartialEq)]
pub(super) enum StoppedAction {
    /// The deployment fails and its engine stays stopped.
    Fail(CrashFailure),

    /// The engine is started again; `record_loading` when the record doesn't show the deployment
    /// loading yet, so a start that fails transiently records it loading until a start succeeds.
    Start { record_loading: bool },
}

/// What the pass records when the start of a stopped engine fails.
#[derive(Debug, PartialEq)]
pub(super) enum FailedStartRecord {
    /// Nothing: the error fails the deployment, or the record already shows it.
    Unchanged,

    /// The deployment is recorded loading, explained by the start error.
    Loading,
}

/// What the transition decides from.
pub(super) struct WorkloadTransitionInput<'a> {
    /// What the runtime reported of the deployment's workload this pass, if anything.
    pub(super) observation: Option<TargetObservation>,

    /// The deployment's retained state, which holds its resume activation.
    pub(super) activation: Option<&'a ModelDeploymentState>,

    /// The declared lifecycle generation.
    pub(super) lifecycle_generation: u64,

    /// The generation of the workload this pass would launch.
    pub(super) workload_generation: u64,

    /// Whether the deployment's artifacts were replaced since its workload was launched.
    pub(super) artifacts_replaced: bool,

    /// Whether the deployment was realized before this pass.
    pub(super) previously_realized: bool,
}

/// Decides what the pass does with a deployment's engine.
pub(super) fn workload_transition(input: WorkloadTransitionInput<'_>) -> WorkloadTransition {
    let Some(TargetObservation {
        execution_target_id,
        observation,
    }) = input.observation
    else {
        return WorkloadTransition::Create {
            engine_vanished: input.previously_realized,
        };
    };
    let identity = observation_identity(&observation);
    if input.artifacts_replaced
        || matches!(observation, WorkloadObservation::Unusable { .. })
        || identity.is_some_and(|workload| {
            workload.correlation.reconcile_generation != input.workload_generation
        })
    {
        let Some(workload) = identity.cloned() else {
            return WorkloadTransition::StaleUnidentified;
        };
        return WorkloadTransition::ReplaceStale(StaleWorkload {
            execution_target_id,
            workload,
            stop: !observation.is_stopped()
                && !matches!(observation, WorkloadObservation::Absent(_)),
            remove: !matches!(observation, WorkloadObservation::Absent(_)),
        });
    }

    let phase = input.activation.map(resume_phase);
    let start_unconfirmed = input.activation.is_some_and(|state| {
        phase == Some(ModelDeploymentActivationPhase::StartInFlight)
            && resume_matches_lifecycle(state, input.lifecycle_generation)
            && resume_matches_generation(state, input.workload_generation)
    });
    let resume_start = input.activation.is_some_and(|state| {
        phase == Some(ModelDeploymentActivationPhase::AwaitingStart)
            && resume_matches_lifecycle(state, input.lifecycle_generation)
            && state.activation.as_ref().is_some_and(|activation| {
                activation.workload_generation.is_none()
                    || activation.workload_generation == Some(input.workload_generation)
            })
    });
    match observation {
        WorkloadObservation::Absent(_)
            if phase == Some(ModelDeploymentActivationPhase::StartInFlight) =>
        {
            WorkloadTransition::StartOutcomeLost
        }
        WorkloadObservation::Absent(_) => WorkloadTransition::Recreate {
            reset_resume_activation: phase == Some(ModelDeploymentActivationPhase::AwaitingStart),
        },
        WorkloadObservation::Stopped {
            workload,
            exit_status,
            out_of_memory_killed,
            exited_at,
        } if start_unconfirmed => WorkloadTransition::StartUnconfirmed {
            workload,
            exit_status,
            out_of_memory_killed,
            exited_at,
        },
        WorkloadObservation::Stopped { workload, .. } if resume_start => {
            WorkloadTransition::ResumeStart {
                execution_target_id,
                workload,
            }
        }
        WorkloadObservation::Stopped {
            workload,
            exit_status,
            out_of_memory_killed,
            exited_at,
        } => WorkloadTransition::Stopped {
            execution_target_id,
            workload,
            exit_status,
            out_of_memory_killed,
            exited_at,
        },
        observation @ (WorkloadObservation::Starting(_) | WorkloadObservation::Running(_)) => {
            WorkloadTransition::Running(observation)
        }
        observation => WorkloadTransition::Observe(observation),
    }
}

/// Decides what the pass does with a stopped engine from the crash rule's `decision` and the
/// deployment's `retained` status. An engine started again isn't serving yet, so a deployment
/// recorded as anything but loading is recorded loading when its start fails.
pub(super) fn stopped_action(
    decision: CrashDecision,
    retained: Option<ModelDeploymentStatus>,
) -> StoppedAction {
    match decision {
        CrashDecision::Fail(failure) => StoppedAction::Fail(failure),
        CrashDecision::Start | CrashDecision::Restart => StoppedAction::Start {
            record_loading: retained != Some(ModelDeploymentStatus::Loading),
        },
    }
}

/// Decides what a failed start of a stopped engine records, from the stopped action's
/// `record_loading`, the record's `retained_message`, the `message` the start error gives and
/// whether that error is `definitive`. A definitive error fails the deployment instead, and a
/// transient one is shown on the loading record until a start succeeds, refreshed when it changes.
pub(super) fn failed_start_record(
    record_loading: bool,
    retained_message: Option<&str>,
    message: &str,
    definitive: bool,
) -> FailedStartRecord {
    if definitive || (!record_loading && retained_message == Some(message)) {
        FailedStartRecord::Unchanged
    } else {
        FailedStartRecord::Loading
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::ModelDeploymentActivation;
    use dotcore_runtime::{RuntimeBackendId, WorkloadCorrelation, WorkloadId};

    use super::*;
    use crate::model::deployment_state::loading_state;

    const LIFECYCLE: u64 = 3;
    const GENERATION: u64 = 11;
    const TARGET: &str = "target-one";

    #[test]
    fn each_observation_maps_to_its_transition_in_precedence_order() {
        let current = workload(GENERATION);
        let stale = workload(GENERATION + 1);
        let in_flight = activation(
            ModelDeploymentActivationPhase::StartInFlight,
            Some(GENERATION),
        );
        let in_flight_elsewhere = activation(
            ModelDeploymentActivationPhase::StartInFlight,
            Some(GENERATION + 1),
        );
        let awaiting = activation(ModelDeploymentActivationPhase::AwaitingStart, None);
        let awaiting_this = activation(
            ModelDeploymentActivationPhase::AwaitingStart,
            Some(GENERATION),
        );
        let awaiting_elsewhere = activation(
            ModelDeploymentActivationPhase::AwaitingStart,
            Some(GENERATION + 1),
        );
        let mut awaiting_other_lifecycle =
            activation(ModelDeploymentActivationPhase::AwaitingStart, None);
        awaiting_other_lifecycle
            .activation
            .as_mut()
            .expect("activation")
            .lifecycle_generation = LIFECYCLE + 1;
        let stopped = |workload: &ObservedWorkload| WorkloadObservation::Stopped {
            workload: workload.clone(),
            exit_status: Some(9),
            out_of_memory_killed: false,
            exited_at: None,
        };
        let unknown = WorkloadObservation::Unknown {
            workload_id: WorkloadId("unknown".to_owned()),
            backend_id: RuntimeBackendId("runtime/test".to_owned()),
        };

        let rows: Vec<Row<'_>> = vec![
            (
                "nothing observed",
                None,
                None,
                false,
                false,
                WorkloadTransition::Create {
                    engine_vanished: false,
                },
            ),
            (
                "a realized engine vanished",
                None,
                None,
                false,
                true,
                WorkloadTransition::Create {
                    engine_vanished: true,
                },
            ),
            (
                "a running stale workload is stopped and removed, never as vanished",
                Some(WorkloadObservation::Running(stale.clone())),
                None,
                false,
                true,
                stale_workload(&stale, true, true),
            ),
            (
                "a stopped stale workload is only removed",
                Some(stopped(&stale)),
                None,
                false,
                false,
                stale_workload(&stale, false, true),
            ),
            (
                "a stale workload goes before a lost resume start",
                Some(WorkloadObservation::Absent(stale.clone())),
                Some(&in_flight),
                false,
                false,
                stale_workload(&stale, false, false),
            ),
            (
                "replaced artifacts replace the current workload",
                Some(WorkloadObservation::Running(current.clone())),
                None,
                true,
                false,
                stale_workload(&current, true, true),
            ),
            (
                "replaced artifacts with no workload identity",
                Some(unknown.clone()),
                None,
                true,
                false,
                WorkloadTransition::StaleUnidentified,
            ),
            (
                "a workload gone while its resume start was in flight",
                Some(WorkloadObservation::Absent(current.clone())),
                Some(&in_flight),
                false,
                false,
                WorkloadTransition::StartOutcomeLost,
            ),
            (
                "a workload gone while a resume awaits its start",
                Some(WorkloadObservation::Absent(current.clone())),
                Some(&awaiting),
                false,
                false,
                WorkloadTransition::Recreate {
                    reset_resume_activation: true,
                },
            ),
            (
                "a workload gone without a resume",
                Some(WorkloadObservation::Absent(current.clone())),
                None,
                false,
                true,
                WorkloadTransition::Recreate {
                    reset_resume_activation: false,
                },
            ),
            (
                "a workload stopped while its resume start was in flight",
                Some(stopped(&current)),
                Some(&in_flight),
                false,
                false,
                WorkloadTransition::StartUnconfirmed {
                    workload: current.clone(),
                    exit_status: Some(9),
                    out_of_memory_killed: false,
                    exited_at: None,
                },
            ),
            (
                "an in-flight start of another workload generation",
                Some(stopped(&current)),
                Some(&in_flight_elsewhere),
                false,
                false,
                stopped_workload(&current),
            ),
            (
                "a resume awaits the start of any workload",
                Some(stopped(&current)),
                Some(&awaiting),
                false,
                false,
                resume_start(&current),
            ),
            (
                "a resume awaits the start of this workload",
                Some(stopped(&current)),
                Some(&awaiting_this),
                false,
                false,
                resume_start(&current),
            ),
            (
                "a resume awaits the start of another workload generation",
                Some(stopped(&current)),
                Some(&awaiting_elsewhere),
                false,
                false,
                stopped_workload(&current),
            ),
            (
                "a resume of another lifecycle generation",
                Some(stopped(&current)),
                Some(&awaiting_other_lifecycle),
                false,
                false,
                stopped_workload(&current),
            ),
            (
                "a workload stopped on its own",
                Some(stopped(&current)),
                None,
                false,
                false,
                stopped_workload(&current),
            ),
            (
                "a starting workload",
                Some(WorkloadObservation::Starting(current.clone())),
                None,
                false,
                false,
                WorkloadTransition::Running(WorkloadObservation::Starting(current.clone())),
            ),
            (
                "a running workload",
                Some(WorkloadObservation::Running(current.clone())),
                None,
                false,
                false,
                WorkloadTransition::Running(WorkloadObservation::Running(current.clone())),
            ),
            (
                "a stopping workload",
                Some(WorkloadObservation::Stopping(current.clone())),
                None,
                false,
                false,
                WorkloadTransition::Observe(WorkloadObservation::Stopping(current.clone())),
            ),
            (
                "a running unusable workload of the current generation",
                Some(WorkloadObservation::Unusable {
                    workload: current.clone(),
                    exit: None,
                }),
                None,
                false,
                false,
                stale_workload(&current, true, true),
            ),
            (
                "a stopped unusable workload a resume waits to start",
                Some(WorkloadObservation::Unusable {
                    workload: current.clone(),
                    exit: Some(Default::default()),
                }),
                Some(&awaiting),
                false,
                false,
                stale_workload(&current, false, true),
            ),
            (
                "an inconclusive observation",
                Some(unknown.clone()),
                None,
                false,
                false,
                WorkloadTransition::Observe(unknown),
            ),
        ];

        for (row, observation, activation, artifacts_replaced, previously_realized, expected) in
            rows
        {
            let transition = workload_transition(WorkloadTransitionInput {
                observation: observation.map(|observation| TargetObservation {
                    execution_target_id: TARGET.to_owned(),
                    observation,
                }),
                activation,
                lifecycle_generation: LIFECYCLE,
                workload_generation: GENERATION,
                artifacts_replaced,
                previously_realized,
            });
            assert_eq!(transition, expected, "{row}");
        }
    }

    #[test]
    fn a_stopped_engine_started_again_is_recorded_loading_unless_it_already_is() {
        let rows = [
            (
                "a crash after ready is restarted and shows the restart",
                CrashDecision::Restart,
                Some(ModelDeploymentStatus::Ready),
                StoppedAction::Start {
                    record_loading: true,
                },
            ),
            (
                "a restart already recorded loading records nothing",
                CrashDecision::Restart,
                Some(ModelDeploymentStatus::Loading),
                StoppedAction::Start {
                    record_loading: false,
                },
            ),
            (
                "a stop this node didn't run in a ready deployment",
                CrashDecision::Start,
                Some(ModelDeploymentStatus::Ready),
                StoppedAction::Start {
                    record_loading: true,
                },
            ),
            (
                "a stop this node didn't run in a loading deployment",
                CrashDecision::Start,
                Some(ModelDeploymentStatus::Loading),
                StoppedAction::Start {
                    record_loading: false,
                },
            ),
            (
                "a deployment with no retained status",
                CrashDecision::Start,
                None,
                StoppedAction::Start {
                    record_loading: true,
                },
            ),
            (
                "a stop the crash rule fails leaves the engine stopped",
                CrashDecision::Fail(CrashFailure::StoppedDuringStartup),
                Some(ModelDeploymentStatus::Ready),
                StoppedAction::Fail(CrashFailure::StoppedDuringStartup),
            ),
        ];

        for (row, decision, retained, expected) in rows {
            assert_eq!(stopped_action(decision, retained), expected, "{row}");
        }
    }

    #[test]
    fn a_failed_start_records_its_transient_error_on_the_loading_record_once() {
        const ERROR: &str = "Starting the engine failed, retrying: daemon unreachable";
        let rows = [
            (
                "a transient error on a record not loading yet",
                true,
                Some("Ready"),
                false,
                FailedStartRecord::Loading,
            ),
            (
                "a transient error on a loading record without it",
                false,
                Some("Loading"),
                false,
                FailedStartRecord::Loading,
            ),
            (
                "a transient error the loading record already shows",
                false,
                Some(ERROR),
                false,
                FailedStartRecord::Unchanged,
            ),
            (
                "a transient error on a loading record showing another one",
                false,
                Some("Starting the engine failed, retrying: image layer locked"),
                false,
                FailedStartRecord::Loading,
            ),
            (
                "a definitive error on a record not loading yet",
                true,
                Some("Ready"),
                true,
                FailedStartRecord::Unchanged,
            ),
            (
                "a definitive error on a loading record",
                false,
                Some("Loading"),
                true,
                FailedStartRecord::Unchanged,
            ),
        ];

        for (row, record_loading, retained_message, definitive, expected) in rows {
            assert_eq!(
                failed_start_record(record_loading, retained_message, ERROR, definitive),
                expected,
                "{row}"
            );
        }
    }

    /// One table row: its name, the observation, the retained state, whether the artifacts were
    /// replaced, whether the deployment was realized before, and the expected transition.
    type Row<'a> = (
        &'a str,
        Option<WorkloadObservation>,
        Option<&'a ModelDeploymentState>,
        bool,
        bool,
        WorkloadTransition,
    );

    fn workload(reconcile_generation: u64) -> ObservedWorkload {
        ObservedWorkload {
            workload_id: WorkloadId(format!("workload-{reconcile_generation}")),
            correlation: WorkloadCorrelation {
                owner_id: "deployment".to_owned(),
                reconcile_generation,
            },
            backend_id: RuntimeBackendId("runtime/test".to_owned()),
            loopback_endpoints: Vec::new(),
            services: Vec::new(),
            host_process: None,
        }
    }

    /// A retained state whose resume at `LIFECYCLE` is in `phase`, for `workload_generation`.
    fn activation(
        phase: ModelDeploymentActivationPhase,
        workload_generation: Option<u64>,
    ) -> ModelDeploymentState {
        ModelDeploymentState {
            activation: Some(ModelDeploymentActivation {
                phase: phase as i32,
                workload_generation,
                lifecycle_generation: LIFECYCLE,
            }),
            ..loading_state()
        }
    }

    fn stale_workload(workload: &ObservedWorkload, stop: bool, remove: bool) -> WorkloadTransition {
        WorkloadTransition::ReplaceStale(StaleWorkload {
            execution_target_id: TARGET.to_owned(),
            workload: workload.clone(),
            stop,
            remove,
        })
    }

    fn resume_start(workload: &ObservedWorkload) -> WorkloadTransition {
        WorkloadTransition::ResumeStart {
            execution_target_id: TARGET.to_owned(),
            workload: workload.clone(),
        }
    }

    fn stopped_workload(workload: &ObservedWorkload) -> WorkloadTransition {
        WorkloadTransition::Stopped {
            execution_target_id: TARGET.to_owned(),
            workload: workload.clone(),
            exit_status: Some(9),
            out_of_memory_killed: false,
            exited_at: None,
        }
    }
}
