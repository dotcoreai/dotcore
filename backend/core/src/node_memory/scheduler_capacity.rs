//! The capacity component's answers to the model scheduler: a snapshot of the memory of the node a
//! model deployment runs on, asked which pools a deployment draws from and what would fit there as
//! if some deployments released what they hold.
//!
//! Each snapshot joins the node's latest memory reading with what every lane's deployments hold
//! there, the same way the node memory read does, and keeps both, so every question asked of it
//! sees the same readings. Like every capacity answer it is advice read without serializing with
//! lifecycle operations.

use std::sync::Arc;

use dotcore_proto::dotcore::deployment::v1::MemoryFit;
use dotcore_site::node::target_inventory::CapabilityObservation;
use tracing::debug;

use super::{NodeMemoryReadError, NodeReadings};
use crate::{
    hardware::{
        capacity::{DrawnPools, NodeSnapshot, WorkloadKey},
        workloads::SiteWorkloadSource,
    },
    scheduler::{CapacityReadError, CapacitySnapshot, SchedulerCapacity},
};

/// Takes snapshots of node memory for the scheduler from the nodes' readings and the site's
/// workloads.
pub(crate) struct SchedulerCapacityRead {
    readings: Arc<dyn NodeReadings>,
    workloads: Arc<dyn SiteWorkloadSource>,
}

impl SchedulerCapacityRead {
    /// Creates the read over the nodes' memory `readings` and the site's `workloads`.
    pub(crate) fn new(
        readings: Arc<dyn NodeReadings>,
        workloads: Arc<dyn SiteWorkloadSource>,
    ) -> Self {
        Self {
            readings,
            workloads,
        }
    }
}

impl SchedulerCapacity for SchedulerCapacityRead {
    fn node_snapshot(
        &self,
        model_deployment_id: &str,
    ) -> Result<Option<Box<dyn CapacitySnapshot>>, CapacityReadError> {
        let readings = self
            .readings
            .node_memory()
            .map_err(|error| CapacityReadError::new(NodeMemoryReadError::Readings(error)))?;
        // Without target observations deployments' devices don't resolve, so their pools read
        // wider or unknown rather than the snapshot failing; the node memory read warns about it.
        let inventory = self
            .readings
            .target_capabilities()
            .inspect_err(|error| {
                debug!(error = %error, "target observations are unavailable for a scheduler capacity snapshot");
            })
            .ok();
        let mut workloads = self
            .workloads
            .node_workloads(inventory.as_ref())
            .map_err(|error| CapacityReadError::new(NodeMemoryReadError::Workloads(error)))?;

        let key = WorkloadKey::inference(model_deployment_id);
        let Some(site_node_id) = workloads
            .iter()
            .find(|(_, workloads)| workloads.iter().any(|workload| workload.key == key))
            .map(|(site_node_id, _)| site_node_id.clone())
        else {
            return Ok(None);
        };
        let reading = readings
            .into_iter()
            .find(|observation| observation.site_node_id == site_node_id)
            .map_or(CapabilityObservation::Unavailable, |observation| {
                observation.reading
            });
        let capacity = NodeSnapshot::new(
            &reading,
            workloads.remove(&site_node_id).unwrap_or_default(),
        );
        Ok(Some(Box::new(SchedulerNodeSnapshot {
            site_node_id,
            capacity,
        })))
    }
}

/// One node's memory snapshot, asked about model deployments by their identity.
struct SchedulerNodeSnapshot {
    site_node_id: String,
    capacity: NodeSnapshot,
}

impl CapacitySnapshot for SchedulerNodeSnapshot {
    fn site_node_id(&self) -> &str {
        &self.site_node_id
    }

    fn drawn_pools(&self, model_deployment_id: &str) -> Option<DrawnPools> {
        self.capacity
            .drawn_pools(&WorkloadKey::inference(model_deployment_id))
    }

    fn fit_if_released(&self, model_deployment_id: &str, released: &[String]) -> MemoryFit {
        let released = released
            .iter()
            .map(WorkloadKey::inference)
            .collect::<Vec<_>>();
        self.capacity
            .fit_if_released(&WorkloadKey::inference(model_deployment_id), &released)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
        time::SystemTime,
    };

    use dotcore_domain::MemoryArchitecture;
    use dotcore_node_hardware::{MachineDescription, MachineWorkload};
    use dotcore_proto::dotcore::deployment::v1::MemoryFit;
    use dotcore_site::node::target_inventory::{
        NodeMemoryObservation, TargetCapabilityInventory, TargetCapabilityReconciler,
        TargetCapabilitySourceError,
    };

    use super::SchedulerCapacityRead;
    use crate::{
        hardware::{
            capacity::{
                DrawnPools, Estimate, NodeWorkloads, PoolIdentity, Workload, WorkloadKey,
                WorkloadPhase,
            },
            workloads::{SiteWorkloadSource, SiteWorkloadsError},
        },
        scheduler::SchedulerCapacity,
    };

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn a_snapshot_reads_the_deployments_node_and_keeps_its_readings_for_every_question() {
        let machine =
            MachineDescription::simulated(&["rtx-5090".to_owned()], "amd64").expect("machine");
        let gpu = machine.gpu_ids().next().expect("a GPU").to_owned();
        let readings = Arc::new(FixedReadings {
            memory: Mutex::new(vec![
                reading("other-node", &machine, &[]),
                reading("worker-node", &machine, &[on_gpu(&gpu, 20 * GIB)]),
            ]),
        });
        let workloads = NodeWorkloads::from([
            (
                "worker-node".to_owned(),
                vec![
                    workload("running", WorkloadPhase::Ready, &gpu, Some(20 * GIB)),
                    workload("paused", WorkloadPhase::Other, &gpu, None),
                ],
            ),
            (
                "other-node".to_owned(),
                vec![workload("elsewhere", WorkloadPhase::Other, &gpu, None)],
            ),
        ]);
        let capacity = SchedulerCapacityRead::new(
            readings.clone(),
            Arc::new(FixedWorkloads(Mutex::new(workloads))),
        );

        let snapshot = capacity
            .node_snapshot("paused")
            .expect("capacity")
            .expect("placed deployment");
        assert_eq!(snapshot.site_node_id(), "worker-node");
        assert_eq!(snapshot.fit_if_released("paused", &[]), MemoryFit::Exceeds);
        assert_eq!(
            snapshot.drawn_pools("running"),
            Some(DrawnPools::Known(
                [PoolIdentity::Device(gpu.clone()), PoolIdentity::Host].into()
            ))
        );
        // A deployment of another node shares nothing in this node's snapshot.
        assert_eq!(snapshot.drawn_pools("elsewhere"), None);

        // The node's GPU frees up meanwhile; the snapshot still answers from what it read.
        *readings.memory.lock().expect("readings") = vec![reading("worker-node", &machine, &[])];
        assert_eq!(snapshot.fit_if_released("paused", &[]), MemoryFit::Exceeds);
        assert_eq!(
            snapshot.fit_if_released("paused", &["running".to_owned()]),
            MemoryFit::Fits
        );
        let fresh = capacity
            .node_snapshot("paused")
            .expect("capacity")
            .expect("placed deployment");
        assert_eq!(fresh.fit_if_released("paused", &[]), MemoryFit::Fits);

        assert!(
            capacity
                .node_snapshot("missing")
                .expect("capacity")
                .is_none()
        );
    }

    /// A dedicated workload on `gpu` estimated at 20 GiB of accelerator memory and 1 GiB of host
    /// memory.
    fn workload(id: &str, phase: WorkloadPhase, gpu: &str, attributed: Option<u64>) -> Workload {
        Workload {
            key: WorkloadKey::inference(id),
            phase,
            expects_use: phase != WorkloadPhase::Other,
            memory_architecture: MemoryArchitecture::Dedicated,
            device_ids: vec![gpu.to_owned()],
            estimate: Estimate {
                accelerator_bytes: Some(20 * GIB),
                host_bytes: Some(GIB),
            },
            claim_while_running: false,
            attributed: attributed.map(|bytes| BTreeMap::from([(gpu.to_owned(), bytes)])),
        }
    }

    fn reading(
        node: &str,
        machine: &MachineDescription,
        running: &[MachineWorkload],
    ) -> NodeMemoryObservation {
        let snapshot = machine
            .render(running, SystemTime::now())
            .expect("rendered snapshot");
        NodeMemoryObservation::from_hardware_snapshot(node, &snapshot, false)
    }

    fn on_gpu(gpu: &str, bytes: u64) -> MachineWorkload {
        MachineWorkload {
            gpu_bytes: [(gpu.to_owned(), bytes)].into(),
            host_bytes: 0,
        }
    }

    /// Node memory readings a test replaces, with no target observations.
    struct FixedReadings {
        memory: Mutex<Vec<NodeMemoryObservation>>,
    }

    impl super::NodeReadings for FixedReadings {
        fn node_memory(&self) -> Result<Vec<NodeMemoryObservation>, TargetCapabilitySourceError> {
            Ok(self.memory.lock().expect("readings").clone())
        }

        fn target_capabilities(
            &self,
        ) -> Result<TargetCapabilityInventory, TargetCapabilitySourceError> {
            Ok(TargetCapabilityReconciler::reconcile_now(
                Vec::<(&str, &str, Vec<&str>)>::new(),
                [],
                [],
            ))
        }
    }

    /// Workloads a test fixes, the same whatever the inventory.
    struct FixedWorkloads(Mutex<NodeWorkloads>);

    impl SiteWorkloadSource for FixedWorkloads {
        fn node_workloads(
            &self,
            _inventory: Option<&TargetCapabilityInventory>,
        ) -> Result<NodeWorkloads, SiteWorkloadsError> {
            Ok(self.0.lock().expect("workloads").clone())
        }
    }
}
