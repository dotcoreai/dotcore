//! What the scheduler reads of memory capacity: a snapshot of one node's memory, asked which pools a
//! model deployment draws from and whether it would fit as if others released what they hold.
//!
//! The capacity component answers it, so the scheduler reads no node views or workloads itself.
//! Every question asked of one snapshot sees the same readings, so a plan built from several
//! answers stays consistent. Answers are advice: they choose which deployments pause, never whether
//! a deployment wakes.

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::deployment::v1::MemoryFit;

use crate::capacity::DrawnPools;

/// Takes snapshots of the memory of the nodes model deployments run on.
pub(crate) trait SchedulerCapacity: Send + Sync {
    /// A snapshot of the memory of the node the local model deployment is placed on, read now;
    /// absent when the deployment isn't placed on a node or has no lifecycle state yet.
    fn node_snapshot(
        &self,
        model_deployment_id: &ModelDeploymentId,
    ) -> Result<Option<Box<dyn CapacitySnapshot>>, CapacityReadError>;
}

/// One node's memory and the deployments it holds, as read once.
pub(crate) trait CapacitySnapshot: Send + Sync {
    /// The node the snapshot reads.
    fn site_node_id(&self) -> &str;

    /// The node's memory pools the model deployment draws from, absent when it isn't on the node.
    /// Two deployments compete for memory only when their pools are shared.
    fn drawn_pools(&self, model_deployment_id: &ModelDeploymentId) -> Option<DrawnPools>;

    /// Whether the model deployment's estimate fits beside what its node holds, as if the
    /// `released` deployments and the deployment itself released what they hold. Unknown when its
    /// estimate, a pool fact or the reading's freshness can't support an answer.
    fn fit_if_released(
        &self,
        model_deployment_id: &ModelDeploymentId,
        released: &[ModelDeploymentId],
    ) -> MemoryFit;
}

/// Memory capacity could not be read.
#[derive(Debug, thiserror::Error)]
#[error("memory capacity could not be read")]
pub(crate) struct CapacityReadError {
    #[source]
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl CapacityReadError {
    pub(crate) fn new(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self {
            source: source.into(),
        }
    }
}

#[cfg(test)]
pub(super) mod fake {
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };

    use dotcore_domain::deployment::ModelDeploymentId;
    use dotcore_proto::dotcore::deployment::v1::MemoryFit;

    use super::{CapacityReadError, CapacitySnapshot, SchedulerCapacity};
    use crate::capacity::{DrawnPools, PoolIdentity};

    /// Memory capacity as a test declares it: each pool's free bytes and each deployment's node,
    /// pools and estimate. A deployment fits when every pool it draws from has room for its
    /// estimate once the released deployments drawing from that pool add theirs back.
    #[derive(Clone, Default)]
    pub(crate) struct FakeCapacity {
        nodes: Arc<Mutex<BTreeMap<String, FakeNode>>>,
    }

    impl FakeCapacity {
        /// Sets the free bytes of a node's pool, unknown when absent.
        pub(crate) fn set_free(&self, node: &str, pool: PoolIdentity, free: Option<u64>) {
            self.nodes
                .lock()
                .expect("fake capacity")
                .entry(node.to_owned())
                .or_default()
                .free
                .insert(pool, free);
        }

        /// Places a deployment on `node`, drawing from `pools` with an estimate of `bytes` in each,
        /// unknown when absent.
        pub(crate) fn place(
            &self,
            deployment: &str,
            node: &str,
            pools: DrawnPools,
            bytes: Option<u64>,
        ) {
            self.nodes
                .lock()
                .expect("fake capacity")
                .entry(node.to_owned())
                .or_default()
                .deployments
                .insert(ModelDeploymentId(deployment.to_owned()), (pools, bytes));
        }
    }

    impl SchedulerCapacity for FakeCapacity {
        fn node_snapshot(
            &self,
            model_deployment_id: &ModelDeploymentId,
        ) -> Result<Option<Box<dyn CapacitySnapshot>>, CapacityReadError> {
            let nodes = self.nodes.lock().expect("fake capacity");
            Ok(nodes
                .iter()
                .find(|(_, node)| node.deployments.contains_key(model_deployment_id))
                .map(|(site_node_id, node)| {
                    Box::new(FakeSnapshot {
                        site_node_id: site_node_id.clone(),
                        node: node.clone(),
                    }) as Box<dyn CapacitySnapshot>
                }))
        }
    }

    /// One node of the fake: its pools' free bytes and its deployments' pools and estimates.
    #[derive(Clone, Default)]
    struct FakeNode {
        free: BTreeMap<PoolIdentity, Option<u64>>,
        deployments: BTreeMap<ModelDeploymentId, (DrawnPools, Option<u64>)>,
    }

    /// A copy of one fake node, taken when the snapshot was.
    struct FakeSnapshot {
        site_node_id: String,
        node: FakeNode,
    }

    impl CapacitySnapshot for FakeSnapshot {
        fn site_node_id(&self) -> &str {
            &self.site_node_id
        }

        fn drawn_pools(&self, model_deployment_id: &ModelDeploymentId) -> Option<DrawnPools> {
            self.node
                .deployments
                .get(model_deployment_id)
                .map(|(pools, _)| pools.clone())
        }

        fn fit_if_released(
            &self,
            model_deployment_id: &ModelDeploymentId,
            released: &[ModelDeploymentId],
        ) -> MemoryFit {
            let Some((DrawnPools::Known(pools), Some(bytes))) =
                self.node.deployments.get(model_deployment_id)
            else {
                return MemoryFit::Unknown;
            };
            let mut fit = MemoryFit::Fits;
            for pool in pools {
                let freed = released
                    .iter()
                    .filter_map(|id| self.node.deployments.get(id))
                    .filter(|(pools, _)| match pools {
                        DrawnPools::Known(pools) => pools.contains(pool),
                        DrawnPools::Unknown => false,
                    })
                    .map(|(_, bytes)| *bytes)
                    .sum::<Option<u64>>();
                match (self.node.free.get(pool).copied().flatten(), freed) {
                    (Some(free), Some(freed)) if free + freed >= *bytes => {}
                    (Some(_), Some(_)) => fit = MemoryFit::Exceeds,
                    _ => return MemoryFit::Unknown,
                }
            }
            fit
        }
    }
}
