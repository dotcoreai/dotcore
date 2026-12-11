//! The node-local model realizer: reads its node's installed view and drives that node's runtime
//! workloads to match it.

use std::sync::{Arc, Mutex};

use dotcore_artifact::ArtifactManager;
use dotcore_domain::{clock::Clock, timing::ModelTiming};
use dotcore_site::node::target_inventory::TargetCapabilitySource;
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::{
    dispatch::model::RuntimeTargetMap,
    serving_state::{LocalServingTargetsPublisher, LocalServingTargetsSource},
};

pub(in crate::model) mod accelerator_memory;
pub(in crate::model) mod construction;
pub(in crate::model) mod launch;
pub(in crate::model) mod launch_pins;
pub(crate) mod metrics;
mod node_logs;
mod node_view;
pub(in crate::model) mod ownership;
pub(in crate::model) mod ports;
pub(in crate::model) mod preparation;
pub(in crate::model) mod realization;
pub(in crate::model) mod reconciliation;
pub(in crate::model) mod resource_telemetry;
pub(in crate::model) mod serving_targets;
mod teardown;
#[cfg(test)]
pub(in crate::model) mod test_support;

pub(crate) use accelerator_memory::AcceleratorAttribution;
pub(crate) use construction::{
    ArtifactDependencies, ModelControllerDependencies, NodeModelRealizerDependencies,
};
pub(crate) use launch_pins::NodePinnedModelInput;
pub(crate) use node_logs::NodeModelLogs;
#[cfg(test)]
pub(crate) use node_view::deployment_status;
pub(crate) use node_view::{NodeModelStatus, NodeViewModelInput};
pub(crate) use ports::{ModelRealizationInput, ModelRealizationResults};
pub(crate) use realization::DurableModelRealizationResults;

/// Node-local model realizer: drives its node's runtime workloads to match the installed view.
pub(crate) struct ModelRealizer<D, S, R> {
    // TODO: make this field private once model/controller/ is gone
    pub(in crate::model) inner: Arc<ModelRealizerInner<D, S, R>>,
}

impl<D, S, R> Clone for ModelRealizer<D, S, R> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

#[cfg(test)]
impl<D, S, R> ModelRealizer<D, S, R> {
    /// Returns the serving targets this realizer publishes on its node.
    pub(crate) fn serving_targets(&self) -> LocalServingTargetsSource {
        self.inner.serving_targets_source.clone()
    }
}

/// Node-local model realizer over projected input, operational state, and an owner result port.
/// It has no site repository, catalog, or public declaration mutation capability.
pub(in crate::model) struct ModelRealizerInner<D, S, R> {
    // TODO: make these fields private once model/controller/ is gone
    pub(in crate::model) desired: D,
    pub(in crate::model) results: R,
    pub(in crate::model) state: S,
    pub(in crate::model) runtimes: RuntimeTargetMap,
    pub(in crate::model) target_capabilities: Arc<dyn TargetCapabilitySource>,
    pub(in crate::model) engine_integrations: Arc<crate::model::engine::EngineIntegrationRegistry>,
    pub(in crate::model) operation: Arc<AsyncMutex<()>>,
    pub(in crate::model) reconciliation: AsyncMutex<()>,
    pub(in crate::model) preparations: preparation::PreparationCoordinator,
    pub(in crate::model) observer_started: Mutex<bool>,
    pub(in crate::model) wakeup: Arc<Notify>,
    pub(in crate::model) artifacts: ArtifactManager,

    /// Preparation logs each deployment's artifact preparation writes its steps to.
    pub(in crate::model) preparation_logs: crate::deployment_logs::PreparationLogs,

    /// Tells the node's deployment-log follows when a deployment's engine workload starts.
    pub(in crate::model) workload_lifecycle: crate::deployment_logs::WorkloadLifecycle,
    pub(in crate::model) serving_targets_publisher: LocalServingTargetsPublisher,
    pub(in crate::model) serving_targets_source: LocalServingTargetsSource,
    pub(in crate::model) accelerator_attribution:
        Option<accelerator_memory::AcceleratorAttribution>,

    /// Cancelled when the realizer's owner shuts it down, cancelling node-local work in flight
    /// such as a development engine evaluation.
    pub(in crate::model) shutdown: tokio_util::sync::CancellationToken,

    /// Timing of the observer's passes and of stored download progress.
    pub(in crate::model) timing: ModelTiming,

    /// Backend clock the observer and download progress writes wait through.
    pub(in crate::model) clock: Arc<dyn Clock>,

    /// Each deployment's current lifecycle generation on this node: whether it ran the engine,
    /// whether the deployment was ready, and the crashes counting against its budget.
    pub(in crate::model) crashes: reconciliation::CrashTracker,
}
