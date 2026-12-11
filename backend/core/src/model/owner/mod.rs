//! The model owner: the manager's lifecycle authority over every model deployment in the site.
//!
//! It accepts declarations, records intent and node-reported status, and reconciles upstream
//! deployments. It holds no runtime.

use std::sync::{Arc, Mutex};

use dotcore_domain::{clock::Clock, timing::ModelTiming};
#[cfg(test)]
use dotcore_domain::{clock::SystemClock, timing::Timing};
#[cfg(test)]
use dotcore_site::store::FileCurrentState;
use dotcore_site::{
    node::{control::ManagerNodeControlCoordinator, target_inventory::TargetCapabilitySource},
    repository::SiteRepository,
};
use tokio::sync::Mutex as AsyncMutex;

use crate::{
    SecretGenerator,
    capacity::workloads::SiteWorkloadSource,
    model::{
        current_state::CurrentStateRepository,
        deployment_state::{configuration, configuration_with_source, current_error},
        lifecycle::{ModelLifecycleError, ServingTargetsSourceProvider},
        planner::ModelPlanner,
    },
    serving_state::{ServingTargetsPublisher, ServingTargetsSource},
};

pub(super) mod declarations;
pub(super) mod logs;
mod node_targets;
mod operations;
mod projection;
mod remote_status;
#[cfg(test)]
mod test_support;
mod upstream_reconciliation;
mod upstream_serving_targets;

pub(crate) use declarations::DesiredDeploymentRepository;
pub(crate) use node_targets::NodeTargetProjectorTask;
pub(crate) use projection::DeploymentProjection;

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
    inner: Arc<ModelOwner<D, S>>,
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
struct ModelOwner<D, S> {
    desired: D,
    state: S,
    target_capabilities: Arc<dyn TargetCapabilitySource>,

    /// Resolves each creation's catalog selection into the declaration the owner accepts.
    planner: ModelPlanner,

    /// Completes the secret engine parameter values a creation leaves missing.
    secrets: Arc<dyn SecretGenerator>,

    /// Lifecycle operation fence shared with the upstream reconciler.
    operation: Arc<AsyncMutex<()>>,
    observer_started: Mutex<bool>,
    serving_targets_publisher: ServingTargetsPublisher,
    serving_targets_source: ServingTargetsSource,
    upstream: Arc<upstream_reconciliation::UpstreamReconciler<D, S>>,
    remote_status: std::sync::RwLock<Option<ManagerNodeControlCoordinator>>,
    node_logs: std::sync::RwLock<Option<crate::deployment_logs::NodeDeploymentLogs>>,

    /// What every lane's deployments hold of each node's memory, once composition installs it;
    /// until then estimates count only this controller's deployments.
    site_workloads: std::sync::RwLock<Option<Arc<dyn SiteWorkloadSource>>>,

    /// Observers told when a node's report changes a deployment's observed state.
    status_changes: Arc<projection::StatusChangeObservers>,

    /// Timing of the stored records of node-hosted models.
    timing: ModelTiming,

    /// Backend clock whose wall time stamps node-hosted records and judges target observations
    /// fresh.
    clock: Arc<dyn Clock>,
}

impl<D, S> ModelOwner<D, S>
where
    D: DesiredDeploymentRepository,
    S: CurrentStateRepository,
{
    /// Wakes the upstream reconciler after an accepted mutation; hosting nodes learn of it from
    /// their next desired view.
    fn notify_reconciliation(&self) {
        self.upstream.wake();
    }
}

#[expect(
    private_bounds,
    reason = "the public selected controller alias retains private owner-specific repository ports"
)]
impl<D, S> InferenceController<D, S>
where
    D: crate::model::owner::DesiredDeploymentRepository + Clone + 'static,
    S: CurrentStateRepository + Clone + 'static,
{
    /// Creates the manager-owned lifecycle authority over `desired` declarations and the owner's
    /// current `state`, after checking that both belong to the same site.
    pub(crate) fn new(
        desired: D,
        state: S,
        target_capabilities: Arc<dyn TargetCapabilitySource>,
        planner: ModelPlanner,
        secrets: Arc<dyn SecretGenerator>,
        timing: ModelTiming,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelLifecycleError> {
        let verification_http = Arc::new(
            crate::model::upstream_verification::ReqwestVerificationHttp::new().map_err(
                |source| {
                    configuration_with_source(
                        "failed to create upstream verification client",
                        source,
                    )
                },
            )?,
        );
        Self::new_with_health(
            desired,
            state,
            target_capabilities,
            planner,
            secrets,
            health(verification_http),
            timing,
            clock,
        )
    }

    /// The owner over the fixture catalog's planner and the test secret generator.
    #[cfg(test)]
    pub(crate) fn for_test(
        desired: D,
        state: S,
        target_capabilities: Arc<dyn TargetCapabilitySource>,
        timing: ModelTiming,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelLifecycleError> {
        Self::new(
            desired,
            state,
            target_capabilities,
            crate::model::test_support::test_planner(),
            crate::test_support::test_secret_generator(),
            timing,
            clock,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_verification(
        desired: D,
        state: S,
        verification_http: Arc<dyn crate::model::upstream_verification::VerificationHttp>,
    ) -> Result<Self, ModelLifecycleError> {
        Self::new_with_health(
            desired,
            state,
            crate::model::test_support::test_target_capability_source(),
            crate::model::test_support::test_planner(),
            crate::test_support::test_secret_generator(),
            health(verification_http),
            Timing::test().model,
            Arc::new(SystemClock),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the owner takes each dependency it holds, and its upstream health checks"
    )]
    fn new_with_health(
        desired: D,
        state: S,
        target_capabilities: Arc<dyn TargetCapabilitySource>,
        planner: ModelPlanner,
        secrets: Arc<dyn SecretGenerator>,
        health: crate::model::upstream_verification::HealthDependencies,
        timing: ModelTiming,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelLifecycleError> {
        let declared_site_id = desired
            .declaration_snapshot()
            .map_err(crate::model::deployment_state::desired_error)?
            .site_id;
        if state.snapshot().map_err(current_error)?.site_id != declared_site_id {
            return Err(configuration(
                "current-state site ID does not match desired site",
            ));
        }
        let operation = Arc::new(AsyncMutex::new(()));
        let (serving_targets_publisher, serving_targets_source) = ServingTargetsPublisher::new();
        let upstream = crate::model::owner::upstream_reconciliation::UpstreamReconciler::new(
            desired.clone(),
            state.clone(),
            Arc::clone(&operation),
            serving_targets_publisher.clone(),
            health,
            timing,
            Arc::clone(&clock),
        )?;
        Ok(InferenceController {
            inner: Arc::new(ModelOwner {
                desired,
                state,
                target_capabilities,
                planner,
                secrets,
                operation,
                observer_started: std::sync::Mutex::new(false),
                serving_targets_publisher,
                serving_targets_source,
                upstream: Arc::new(upstream),
                remote_status: std::sync::RwLock::new(None),
                node_logs: std::sync::RwLock::new(None),
                site_workloads: std::sync::RwLock::new(None),
                status_changes: Arc::default(),
                timing,
                clock,
            }),
        })
    }
}

/// Upstream health dependencies over `verification_http`, with stable per-deployment jitter.
fn health(
    verification_http: Arc<dyn crate::model::upstream_verification::VerificationHttp>,
) -> crate::model::upstream_verification::HealthDependencies {
    crate::model::upstream_verification::HealthDependencies {
        verification_http,
        jitter: Arc::new(crate::model::upstream_verification::StableHealthJitter),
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
impl
    InferenceController<crate::model::repository::SiteModelDeclarationRepository, FileCurrentState>
{
    pub(crate) fn composition_pointers(&self) -> (*const dotcore_catalog::Catalog, usize, usize) {
        (
            Arc::as_ptr(self.inner.planner.catalog()),
            self.inner.desired.state_pointer(),
            self.inner.state.state_pointer(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use dotcore_domain::{clock::SystemClock, timing::Timing};

    use super::InferenceController;
    use crate::model::test_support::{TestCurrent, TestDesired};

    #[test]
    fn owner_rejects_current_state_of_another_site() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired.state.lock().expect("desired state").site_id = "another-site".to_owned();

        let error = InferenceController::for_test(
            desired,
            TestCurrent::new(calls),
            crate::model::test_support::test_target_capability_source(),
            Timing::test().model,
            Arc::new(SystemClock),
        )
        .err()
        .expect("mismatched owner state");

        assert_eq!(
            error.to_string(),
            "Model lifecycle configuration failed: current-state site ID does not match desired site"
        );
    }
}
