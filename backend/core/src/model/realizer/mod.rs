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

pub(super) mod accelerator_memory;
mod construction;
pub(super) mod launch;
mod launch_pins;
mod launch_records;
pub(crate) mod metrics;
mod node_logs;
mod node_view;
mod ownership;
mod ports;
mod preparation;
mod realization;
mod reconciliation;
mod serving_targets;
mod teardown;
#[cfg(test)]
mod test_support;
mod workload_process;

pub(crate) use accelerator_memory::AcceleratorAttribution;
pub(crate) use construction::{
    ArtifactDependencies, ModelControllerDependencies, NodeModelRealizerDependencies,
};
pub(crate) use launch_pins::NodePinnedModelInput;
#[cfg(test)]
pub(crate) use launch_records::tests::release_cases;
pub(crate) use launch_records::{
    ENGINE_CACHE_CHECK_TIMEOUT, LaunchRecording, engine_cache_state, free_before_start,
    snapshot_machine, startup_failure,
};
pub(crate) use node_logs::NodeModelLogs;
#[cfg(test)]
pub(crate) use node_view::deployment_status;
pub(crate) use node_view::{NodeModelStatus, NodeViewModelInput};
pub(crate) use ports::{ModelRealizationInput, ModelRealizationResults};
pub(crate) use workload_process::WorkloadProcesses;

/// Node-local model realizer: drives its node's runtime workloads to match the installed view.
pub(crate) struct ModelRealizer {
    inner: Arc<ModelRealizerInner>,
}

impl Clone for ModelRealizer {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

#[cfg(test)]
impl ModelRealizer {
    /// Returns the serving targets this realizer publishes on its node.
    pub(crate) fn serving_targets(&self) -> LocalServingTargetsSource {
        self.inner.serving_targets_source.clone()
    }
}

/// The node's source of credentials, bound to one model preparation at a time.
#[derive(Clone)]
#[cfg_attr(test, derive(Default))]
pub(crate) enum DownloadCredentials {
    Site(Arc<dotcore_site::node::download::NodeModelDownloads>),

    #[cfg(test)]
    #[default]
    MachineDefaults,
}

impl DownloadCredentials {
    fn for_assignment(
        &self,
        artifacts: ArtifactManager,
        deployment_id: String,
        generation: u64,
    ) -> ArtifactManager {
        match self {
            Self::Site(downloads) => {
                let downloads = downloads.clone();
                artifacts.with_hugging_face_token_source(move || {
                    let downloads = downloads.clone();
                    let id = deployment_id.clone();
                    async move {
                        downloads
                            .token(id, generation)
                            .await
                            .map_err(|_| dotcore_artifact::ArtifactCacheError::TokenLookup)
                    }
                })
            }
            #[cfg(test)]
            Self::MachineDefaults => artifacts,
        }
    }
}

/// Node-local model realizer over projected input, operational state, and an owner result port.
/// It has no site repository, catalog, or public declaration mutation capability.
struct ModelRealizerInner {
    desired: Arc<dyn ModelRealizationInput>,
    results: Arc<dyn ModelRealizationResults>,
    state: Arc<dyn crate::model::current_state::CurrentStateRepository>,
    runtimes: RuntimeTargetMap,
    target_capabilities: Arc<dyn TargetCapabilitySource>,
    engine_integrations: Arc<crate::model::engine::EngineIntegrationRegistry>,
    operation: Arc<AsyncMutex<()>>,
    reconciliation: AsyncMutex<()>,
    preparations: preparation::PreparationCoordinator,
    observer_started: Mutex<bool>,
    wakeup: Arc<Notify>,
    artifacts: ArtifactManager,
    downloads: DownloadCredentials,

    /// Preparation logs each deployment's artifact preparation writes its steps to.
    preparation_logs: crate::deployment_logs::PreparationLogs,

    /// Tells the node's deployment-log follows when a deployment's engine workload starts.
    workload_lifecycle: crate::deployment_logs::WorkloadLifecycle,
    serving_targets_publisher: LocalServingTargetsPublisher,
    serving_targets_source: LocalServingTargetsSource,
    accelerator_attribution: Option<accelerator_memory::AcceleratorAttribution>,

    /// Whether each deployment has a workload process at the last discovery, shared with the
    /// node's status reporting.
    workload_processes: WorkloadProcesses,

    /// Cancelled when the realizer's owner shuts it down, cancelling node-local work in flight
    /// such as a development engine evaluation.
    shutdown: tokio_util::sync::CancellationToken,

    /// Timing of the observer's passes and of stored download progress.
    timing: ModelTiming,

    /// Backend clock the observer and download progress writes wait through.
    clock: Arc<dyn Clock>,

    /// Each deployment's current lifecycle generation on this node: whether it ran the engine,
    /// whether the deployment was ready, and the crashes counting against its budget.
    crashes: reconciliation::CrashTracker,
}
