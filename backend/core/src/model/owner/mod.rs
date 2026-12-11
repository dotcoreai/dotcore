//! The model owner: the manager's lifecycle authority over every model deployment in the site.
//!
//! It accepts declarations, records intent and node-reported status, and reconciles upstream
//! deployments. It holds no runtime.

use std::sync::{Arc, Mutex};

use dotcore_domain::{clock::Clock, timing::ModelTiming};
#[cfg(test)]
use dotcore_site::store::FileCurrentState;
use dotcore_site::{
    node::{control::ManagerNodeControlCoordinator, target_inventory::TargetCapabilitySource},
    repository::SiteRepository,
};
use tokio::sync::Mutex as AsyncMutex;

use crate::{
    capacity::workloads::SiteWorkloadSource,
    model::{
        current_state::CurrentStateRepository, lifecycle::ServingTargetsSourceProvider,
        owner::node_targets::NodeTargetProjectorTask,
    },
    serving_state::{ServingTargetsPublisher, ServingTargetsSource},
};

pub(in crate::model) mod declarations;
pub(in crate::model) mod logs;
pub(in crate::model) mod node_targets;
mod operations;
pub(in crate::model) mod projection;
pub(in crate::model) mod remote_status;
pub(in crate::model) mod upstream_reconciliation;

pub(crate) use declarations::DesiredDeploymentRepository;

/// Manager-owned lifecycle authority over model deployment declarations.
///
/// It accepts lifecycle mutations into the authoritative site, records each accepted intent in
/// the owner's current state, and projects every deployment from the status its hosting node
/// reported through the owner acceptance boundary. It holds no runtime: node-hosted deployments
/// are realized by their node, and upstream deployments by the owner's upstream reconciler.
///
/// Cloned handles share one inner state, so lifecycle operations are serialized across all of
/// them. Accepted desired-state mutations stay authoritative in memory and wake reconciliation
/// even when `site.yaml` persistence reports an error.
pub struct InferenceController<D, S> {
    // TODO: make this field private once model/controller/ is gone
    pub(in crate::model) inner: Arc<ModelOwner<D, S>>,
}

impl<D, S> Clone for InferenceController<D, S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Shared state of the manager-owned lifecycle authority: declarations, owner current state,
/// the upstream reconciler, and the node-control evidence its projection reads.
pub(in crate::model) struct ModelOwner<D, S> {
    // TODO: make these fields private once model/controller/ is gone
    pub(in crate::model) desired: D,
    pub(in crate::model) state: S,
    pub(in crate::model) target_capabilities: Arc<dyn TargetCapabilitySource>,
    /// Lifecycle operation fence shared with the upstream reconciler.
    pub(in crate::model) operation: Arc<AsyncMutex<()>>,
    pub(in crate::model) observer_started: Mutex<bool>,
    pub(in crate::model) serving_targets_publisher: ServingTargetsPublisher,
    pub(in crate::model) serving_targets_source: ServingTargetsSource,
    pub(in crate::model) upstream: Arc<upstream_reconciliation::UpstreamReconciler<D, S>>,
    pub(in crate::model) remote_status: std::sync::RwLock<Option<ManagerNodeControlCoordinator>>,
    pub(in crate::model) node_logs:
        std::sync::RwLock<Option<crate::deployment_logs::NodeDeploymentLogs>>,

    /// What every lane's deployments hold of each node's memory, once composition installs it;
    /// until then estimates count only this controller's deployments.
    pub(in crate::model) site_workloads: std::sync::RwLock<Option<Arc<dyn SiteWorkloadSource>>>,

    /// Observers told when a node's report changes a deployment's observed state.
    pub(in crate::model) status_changes: Arc<projection::StatusChangeObservers>,

    /// Timing of the stored records of node-hosted models.
    pub(in crate::model) timing: ModelTiming,

    /// Backend clock whose wall time stamps node-hosted records and judges target observations
    /// fresh.
    pub(in crate::model) clock: Arc<dyn Clock>,
}

impl<D, S> ModelOwner<D, S>
where
    D: DesiredDeploymentRepository,
    S: CurrentStateRepository,
{
    /// Wakes the upstream reconciler after an accepted mutation; hosting nodes learn of it from
    /// their next desired view.
    pub(in crate::model) fn notify_reconciliation(&self) {
        self.upstream.wake();
    }
}

impl<D, S> InferenceController<D, S> {
    /// Returns the complete private serving-target source for the inference router.
    pub(crate) fn serving_targets(&self) -> ServingTargetsSource {
        self.inner.serving_targets_source.clone()
    }

    /// Installs the manager's sole node-control coordinator as remote status freshness authority.
    pub(crate) fn set_remote_status_source(&self, coordinator: ManagerNodeControlCoordinator) {
        *self
            .inner
            .remote_status
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(coordinator);
    }

    /// Installs the source of every lane's workloads, so estimates name application deployments
    /// in their previews instead of counting their memory as other use.
    pub(crate) fn set_site_workloads(&self, workloads: Arc<dyn SiteWorkloadSource>) {
        *self
            .inner
            .site_workloads
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(workloads);
    }

    /// Starts publishing node-hosted deployments as node serving targets from the manager's
    /// node-control evidence and its authoritative site.
    ///
    /// Deployments hosted on `local_node_id`, the SiteNode sharing this process, are dispatched in
    /// process instead of over a private channel. Publication stops when the returned task drops.
    pub(crate) fn start_node_targets(
        &self,
        site: SiteRepository,
        coordinator: ManagerNodeControlCoordinator,
        local_node_id: String,
    ) -> NodeTargetProjectorTask {
        node_targets::NodeTargetProjector::new(
            site,
            coordinator,
            self.inner.serving_targets_publisher.clone(),
            local_node_id,
        )
        .start()
    }
}

#[expect(
    private_bounds,
    reason = "the public selected controller alias retains private owner-specific repository ports"
)]
impl<D, S> InferenceController<D, S>
where
    D: DesiredDeploymentRepository + 'static,
    S: CurrentStateRepository + 'static,
{
    /// Starts the owner's upstream reconciler once; node-hosted deployments are reconciled by
    /// their hosting node.
    pub(crate) fn start_observer(&self) {
        let mut started = self
            .inner
            .observer_started
            .lock()
            .unwrap_or_else(|value| value.into_inner());
        if *started {
            return;
        }
        *started = true;
        drop(started);
        self.inner.upstream.start();
    }
}

impl<D, S> ServingTargetsSourceProvider for InferenceController<D, S>
where
    D: DesiredDeploymentRepository,
    S: CurrentStateRepository,
{
    fn serving_targets(&self) -> ServingTargetsSource {
        self.serving_targets()
    }
}

#[cfg(test)]
impl InferenceController<crate::model::repository::ModelDeclarationRepository, FileCurrentState> {
    pub(crate) fn composition_pointers(&self) -> (*const dotcore_catalog::Catalog, usize, usize) {
        let (catalog, site) = self.inner.desired.composition_pointers();
        (catalog, site, self.inner.state.state_pointer())
    }
}
