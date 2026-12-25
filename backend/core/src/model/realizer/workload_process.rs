//! Whether each model deployment on a node has a workload process, as the node last saw it.
//!
//! The node's model realizer records what each complete discovery of its runtime workloads found,
//! and the node's status reports read it back for every deployment they describe. Nothing is
//! known before the first discovery; after it, a deployment with no discovered workload has no
//! process.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, PoisonError},
};

use dotcore_proto::dotcore::model::v1::ModelWorkloadProcess;
use dotcore_runtime::WorkloadObservation;

use crate::model::deployment_state::observation_identity;

/// The node's last discovery of which model deployments have a workload process, shared by the
/// realizer that discovers workloads and the status that reports them.
#[derive(Clone, Default)]
pub(crate) struct WorkloadProcesses {
    /// Deployments with a workload process at the last discovery; none before the first.
    present: Arc<Mutex<Option<BTreeSet<String>>>>,
}

impl WorkloadProcesses {
    /// Replaces what is known with one complete discovery of the node's workloads.
    pub(crate) fn observe<'a>(
        &self,
        observations: impl IntoIterator<Item = &'a WorkloadObservation>,
    ) {
        let present = observations
            .into_iter()
            .filter(|observation| has_process(observation))
            .filter_map(observation_identity)
            .map(|workload| workload.correlation.owner_id.clone())
            .collect();
        *self.present.lock().unwrap_or_else(PoisonError::into_inner) = Some(present);
    }

    /// Whether the deployment's workload process exists at the last discovery; unspecified
    /// before the first.
    pub(crate) fn process(&self, deployment_id: &str) -> ModelWorkloadProcess {
        match &*self.present.lock().unwrap_or_else(PoisonError::into_inner) {
            None => ModelWorkloadProcess::Unspecified,
            Some(present) if present.contains(deployment_id) => ModelWorkloadProcess::Present,
            Some(_) => ModelWorkloadProcess::Absent,
        }
    }
}

/// Whether an observed workload has a process: one starting, running, stopping or running but
/// unusable has one; one stopped, confirmed gone, or without a safe identity has none.
fn has_process(observation: &WorkloadObservation) -> bool {
    match observation {
        WorkloadObservation::Starting(_)
        | WorkloadObservation::Running(_)
        | WorkloadObservation::Stopping(_)
        | WorkloadObservation::Unusable { running: true, .. } => true,
        WorkloadObservation::Stopped { .. }
        | WorkloadObservation::Unusable { running: false, .. }
        | WorkloadObservation::Absent(_)
        | WorkloadObservation::Unknown { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::ModelWorkloadProcess;
    use dotcore_runtime::{RuntimeBackendId, WorkloadId, WorkloadObservation};

    use super::WorkloadProcesses;
    use crate::model::test_support::{expected_identity, test_desired_deployment, test_site};

    #[test]
    fn each_observed_workload_reports_whether_its_deployment_has_a_process() {
        let deployment = test_desired_deployment(
            "model",
            dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState::Present,
        );
        let workload = expected_identity(
            &test_site(),
            &deployment,
            dotcore_runtime_backends::simulated::BACKEND_ID,
        );
        let id = workload.correlation.owner_id.clone();
        let table = [
            (
                WorkloadObservation::Starting(workload.clone()),
                ModelWorkloadProcess::Present,
            ),
            (
                WorkloadObservation::Running(workload.clone()),
                ModelWorkloadProcess::Present,
            ),
            (
                WorkloadObservation::Stopping(workload.clone()),
                ModelWorkloadProcess::Present,
            ),
            (
                WorkloadObservation::Unusable {
                    workload: workload.clone(),
                    running: true,
                },
                ModelWorkloadProcess::Present,
            ),
            (
                WorkloadObservation::Stopped {
                    workload: workload.clone(),
                    exit_status: Some(1),
                    out_of_memory_killed: false,
                    exited_at: None,
                },
                ModelWorkloadProcess::Absent,
            ),
            (
                WorkloadObservation::Absent(workload.clone()),
                ModelWorkloadProcess::Absent,
            ),
            (
                WorkloadObservation::Unknown {
                    workload_id: WorkloadId(workload.workload_id.0.clone()),
                    backend_id: RuntimeBackendId(
                        dotcore_runtime_backends::simulated::BACKEND_ID.to_owned(),
                    ),
                },
                ModelWorkloadProcess::Absent,
            ),
        ];

        for (observation, expected) in table {
            let processes = WorkloadProcesses::default();
            processes.observe([&observation]);
            assert_eq!(processes.process(&id), expected, "{observation:?}");
        }
    }

    #[test]
    fn a_deployment_reads_unspecified_before_discovery_and_absent_without_a_workload() {
        let processes = WorkloadProcesses::default();
        assert_eq!(
            processes.process("deployment"),
            ModelWorkloadProcess::Unspecified
        );

        processes.observe([]);

        assert_eq!(
            processes.process("deployment"),
            ModelWorkloadProcess::Absent
        );
    }
}
