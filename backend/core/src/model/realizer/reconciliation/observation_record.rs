//! Observation record of the reconcile pass: what the pass records of a deployment's engine.
//!
//! After the pass has acted on an engine and probed its status, these decisions say whether a
//! resume start is confirmed or became uncertain, and how the observed status is recorded: as a
//! failure already written, as ready to serve, or as observed. They only decide: they call no
//! runtime, take no lock, write no state and log nothing.

use dotcore_proto::dotcore::model::v1::{
    ModelDeploymentActivationPhase, ModelDeploymentState, ModelDeploymentStatus,
};
use dotcore_runtime::WorkloadObservation;

use crate::model::deployment_state::{
    resume_matches_generation, resume_matches_lifecycle, resume_phase,
};

/// What an engine's observation means for a resume start in flight for it.
#[derive(Debug, PartialEq)]
pub(super) enum ResumeStartCheck {
    /// The engine is starting or running, so the start is confirmed.
    Confirm,

    /// The engine stopped, so whether the start succeeded is uncertain.
    Uncertain,

    /// No resume start of this engine is in flight, or the observation settles nothing.
    Unaffected,
}

/// How the pass records the status of a deployment's engine, in the order it checks it.
#[derive(Debug, PartialEq)]
pub(super) enum ObservationRecord {
    /// The engine stopped and its failure is already written, so only the status is reported.
    Failed { transitioned: bool },

    /// The engine is ready: its observation is recorded and its serving target published.
    Ready { transitioned: bool },

    /// The engine is recorded in `status`; `withdraw` when a running engine isn't ready to serve,
    /// `pending` while it loads or unloads.
    Recorded {
        status: ModelDeploymentStatus,
        withdraw: bool,
        pending: bool,
        transitioned: bool,
    },
}

/// What the observation record decides from.
pub(super) struct ObservationRecordInput<'a> {
    /// What the runtime reported of the deployment's engine after the pass acted on it.
    pub(super) observation: &'a WorkloadObservation,

    /// The status the engine's probe reported.
    pub(super) probed: ModelDeploymentStatus,

    /// Whether the pass wrote a failure for the stopped engine: an uncertain resume start or a
    /// crash it doesn't restart.
    pub(super) failure_recorded: bool,

    /// The retained status before this observation, if any.
    pub(super) previous: Option<ModelDeploymentStatus>,
}

/// Decides what `observation` means for a resume start of `workload_generation` at
/// `lifecycle_generation` that the retained `state` holds in flight.
pub(super) fn resume_start_check(
    observation: &WorkloadObservation,
    state: Option<&ModelDeploymentState>,
    lifecycle_generation: u64,
    workload_generation: u64,
) -> ResumeStartCheck {
    let in_flight = state.is_some_and(|state| {
        resume_phase(state) == ModelDeploymentActivationPhase::StartInFlight
            && resume_matches_lifecycle(state, lifecycle_generation)
            && resume_matches_generation(state, workload_generation)
    });
    match observation {
        WorkloadObservation::Starting(_) | WorkloadObservation::Running(_) if in_flight => {
            ResumeStartCheck::Confirm
        }
        WorkloadObservation::Stopped { .. } if in_flight => ResumeStartCheck::Uncertain,
        _ => ResumeStartCheck::Unaffected,
    }
}

/// Decides how the pass records a deployment's engine. A written failure only follows a stopped
/// engine, so it never withdraws a serving target.
pub(super) fn observation_record(input: ObservationRecordInput<'_>) -> ObservationRecord {
    let status = if input.failure_recorded {
        ModelDeploymentStatus::Failed
    } else {
        input.probed
    };
    let transitioned = input.previous != Some(status);
    if input.failure_recorded {
        return ObservationRecord::Failed { transitioned };
    }
    if status == ModelDeploymentStatus::Ready {
        return ObservationRecord::Ready { transitioned };
    }
    ObservationRecord::Recorded {
        status,
        withdraw: matches!(input.observation, WorkloadObservation::Running(_)),
        pending: matches!(
            status,
            ModelDeploymentStatus::Loading | ModelDeploymentStatus::Unloading
        ),
        transitioned,
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::ModelDeploymentActivation;
    use dotcore_runtime::{ObservedWorkload, RuntimeBackendId, WorkloadCorrelation, WorkloadId};

    use super::*;
    use crate::model::deployment_state::loading_state;

    const LIFECYCLE: u64 = 3;
    const GENERATION: u64 = 11;

    #[test]
    fn a_resume_start_in_flight_is_confirmed_or_uncertain_by_the_observation() {
        let in_flight = activation(
            ModelDeploymentActivationPhase::StartInFlight,
            LIFECYCLE,
            GENERATION,
        );
        let other_lifecycle = activation(
            ModelDeploymentActivationPhase::StartInFlight,
            LIFECYCLE + 1,
            GENERATION,
        );
        let other_generation = activation(
            ModelDeploymentActivationPhase::StartInFlight,
            LIFECYCLE,
            GENERATION + 1,
        );
        let awaiting = activation(
            ModelDeploymentActivationPhase::AwaitingStart,
            LIFECYCLE,
            GENERATION,
        );
        let confirmed = activation(
            ModelDeploymentActivationPhase::StartConfirmed,
            LIFECYCLE,
            GENERATION,
        );

        let rows: Vec<(
            &str,
            WorkloadObservation,
            Option<&ModelDeploymentState>,
            ResumeStartCheck,
        )> = vec![
            (
                "a running engine confirms the start",
                WorkloadObservation::Running(workload()),
                Some(&in_flight),
                ResumeStartCheck::Confirm,
            ),
            (
                "a starting engine confirms the start",
                WorkloadObservation::Starting(workload()),
                Some(&in_flight),
                ResumeStartCheck::Confirm,
            ),
            (
                "a stopped engine leaves the start uncertain",
                stopped(),
                Some(&in_flight),
                ResumeStartCheck::Uncertain,
            ),
            (
                "a stopping engine settles nothing",
                WorkloadObservation::Stopping(workload()),
                Some(&in_flight),
                ResumeStartCheck::Unaffected,
            ),
            (
                "an absent engine settles nothing",
                WorkloadObservation::Absent(workload()),
                Some(&in_flight),
                ResumeStartCheck::Unaffected,
            ),
            (
                "a start of another lifecycle generation",
                WorkloadObservation::Running(workload()),
                Some(&other_lifecycle),
                ResumeStartCheck::Unaffected,
            ),
            (
                "a start of another workload generation",
                stopped(),
                Some(&other_generation),
                ResumeStartCheck::Unaffected,
            ),
            (
                "a resume awaiting its start",
                WorkloadObservation::Running(workload()),
                Some(&awaiting),
                ResumeStartCheck::Unaffected,
            ),
            (
                "a start already confirmed",
                stopped(),
                Some(&confirmed),
                ResumeStartCheck::Unaffected,
            ),
            (
                "no retained state",
                WorkloadObservation::Running(workload()),
                None,
                ResumeStartCheck::Unaffected,
            ),
        ];

        for (row, observation, state, expected) in rows {
            assert_eq!(
                resume_start_check(&observation, state, LIFECYCLE, GENERATION),
                expected,
                "{row}"
            );
        }
    }

    #[test]
    fn each_probed_status_maps_to_its_record_in_precedence_order() {
        let running = WorkloadObservation::Running(workload());
        let starting = WorkloadObservation::Starting(workload());
        let stopped = stopped();

        let rows: Vec<RecordRow<'_>> = vec![
            (
                "a written failure goes before a ready probe",
                &stopped,
                ModelDeploymentStatus::Ready,
                true,
                Some(ModelDeploymentStatus::Ready),
                ObservationRecord::Failed { transitioned: true },
            ),
            (
                "a written failure of a failed deployment",
                &stopped,
                ModelDeploymentStatus::Unavailable,
                true,
                Some(ModelDeploymentStatus::Failed),
                ObservationRecord::Failed {
                    transitioned: false,
                },
            ),
            (
                "an engine becomes ready",
                &running,
                ModelDeploymentStatus::Ready,
                false,
                Some(ModelDeploymentStatus::Loading),
                ObservationRecord::Ready { transitioned: true },
            ),
            (
                "an engine stays ready",
                &running,
                ModelDeploymentStatus::Ready,
                false,
                Some(ModelDeploymentStatus::Ready),
                ObservationRecord::Ready {
                    transitioned: false,
                },
            ),
            (
                "a first record is a transition",
                &running,
                ModelDeploymentStatus::Ready,
                false,
                None,
                ObservationRecord::Ready { transitioned: true },
            ),
            (
                "a running engine still loading is withdrawn and pending",
                &running,
                ModelDeploymentStatus::Loading,
                false,
                Some(ModelDeploymentStatus::Loading),
                recorded(ModelDeploymentStatus::Loading, true, true, false),
            ),
            (
                "a starting engine loading is pending, not withdrawn",
                &starting,
                ModelDeploymentStatus::Loading,
                false,
                Some(ModelDeploymentStatus::Ready),
                recorded(ModelDeploymentStatus::Loading, false, true, true),
            ),
            (
                "a running engine unloading is withdrawn and pending",
                &running,
                ModelDeploymentStatus::Unloading,
                false,
                Some(ModelDeploymentStatus::Ready),
                recorded(ModelDeploymentStatus::Unloading, true, true, true),
            ),
            (
                "a running engine that failed its probe is withdrawn",
                &running,
                ModelDeploymentStatus::Failed,
                false,
                Some(ModelDeploymentStatus::Ready),
                recorded(ModelDeploymentStatus::Failed, true, false, true),
            ),
            (
                "a stopped engine is recorded as probed",
                &stopped,
                ModelDeploymentStatus::Unavailable,
                false,
                Some(ModelDeploymentStatus::Unavailable),
                recorded(ModelDeploymentStatus::Unavailable, false, false, false),
            ),
        ];

        for (row, observation, probed, failure_recorded, previous, expected) in rows {
            let record = observation_record(ObservationRecordInput {
                observation,
                probed,
                failure_recorded,
                previous,
            });
            assert_eq!(record, expected, "{row}");
        }
    }

    /// One record table row: its name, the observation, the probed status, whether a failure was
    /// written, the retained status, and the expected record.
    type RecordRow<'a> = (
        &'a str,
        &'a WorkloadObservation,
        ModelDeploymentStatus,
        bool,
        Option<ModelDeploymentStatus>,
        ObservationRecord,
    );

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

    fn stopped() -> WorkloadObservation {
        WorkloadObservation::Stopped {
            workload: workload(),
            exit_status: Some(1),
            out_of_memory_killed: false,
            exited_at: None,
        }
    }

    /// A retained state whose resume at `lifecycle_generation` is in `phase` for
    /// `workload_generation`.
    fn activation(
        phase: ModelDeploymentActivationPhase,
        lifecycle_generation: u64,
        workload_generation: u64,
    ) -> ModelDeploymentState {
        ModelDeploymentState {
            activation: Some(ModelDeploymentActivation {
                phase: phase as i32,
                workload_generation: Some(workload_generation),
                lifecycle_generation,
            }),
            ..loading_state()
        }
    }

    fn recorded(
        status: ModelDeploymentStatus,
        withdraw: bool,
        pending: bool,
        transitioned: bool,
    ) -> ObservationRecord {
        ObservationRecord::Recorded {
            status,
            withdraw,
            pending,
            transitioned,
        }
    }
}
