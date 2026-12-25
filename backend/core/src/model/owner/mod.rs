//! The model owner: the manager's lifecycle authority over every model deployment in the site.
//!
//! It accepts declarations, records intent and node-reported status, and reconciles upstream
//! deployments. It holds no runtime.

use std::sync::{Arc, Mutex};

use dotcore_domain::{clock::Clock, timing::ModelTiming};
#[cfg(test)]
use dotcore_domain::{clock::SystemClock, timing::Timing};
use dotcore_site::{
    node::{control::ManagerNodeControlCoordinator, target_inventory::TargetCapabilitySource},
    repository::SiteRepository,
};
use tokio::sync::Mutex as AsyncMutex;

#[cfg(test)]
use crate::serving_state::ServingTargetsSource;
use crate::{
    SecretGenerator,
    capacity::workloads::SiteWorkloadSource,
    deployment_logs::NodeDeploymentLogs,
    model::{
        current_state::CurrentStateRepository,
        deployment_state::{configuration, configuration_with_source, current_error},
        lifecycle::ModelLifecycleError,
        planner::ModelPlanner,
        repository::ModelDeclarationRepository,
        upstream_reach::UpstreamReach,
    },
    serving_state::ServingTargetsPublisher,
};

pub(super) mod logs;
mod node_targets;
mod operations;
mod projection;
mod remote_status;
mod secrets;
#[cfg(test)]
mod test_support;
mod upstream_reconciliation;
mod upstream_serving_targets;

pub(crate) use node_targets::NodeTargetProjectorTask;
pub(crate) use projection::DeploymentProjection;
pub(crate) use upstream_reconciliation::FriendRefresh;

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
pub struct InferenceController {
    inner: Arc<ModelOwner>,
}

impl Clone for InferenceController {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Shared state of the manager-owned lifecycle authority: declarations, owner current state,
/// the upstream reconciler, and the projection of its deployments.
struct ModelOwner {
    desired: Arc<dyn ModelDeclarationRepository>,
    state: Arc<dyn CurrentStateRepository>,

    /// Projects deployments over the same declarations and current state.
    projection: DeploymentProjection,

    target_capabilities: Arc<dyn TargetCapabilitySource>,

    /// Resolves each creation's catalog selection into the declaration the owner accepts.
    planner: ModelPlanner,

    /// Completes the secret engine parameter values a creation leaves missing.
    secrets: Arc<dyn SecretGenerator>,

    /// Lifecycle operation fence shared with the upstream reconciler.
    operation: Arc<AsyncMutex<()>>,
    observer_started: Mutex<bool>,

    /// Publishes the serving targets of every deployment this owner serves through.
    serving_targets_publisher: ServingTargetsPublisher,

    upstream: Arc<upstream_reconciliation::UpstreamReconciler>,

    /// The manager's reader of deployment logs on their hosting nodes.
    node_logs: NodeDeploymentLogs,

    /// What every lane's deployments hold of each node's memory.
    site_workloads: Arc<dyn SiteWorkloadSource>,

    /// Timing of the stored records of node-hosted models.
    timing: ModelTiming,

    /// Backend clock whose wall time stamps node-hosted records and judges target observations
    /// fresh.
    clock: Arc<dyn Clock>,
}

impl ModelOwner {
    /// Wakes the upstream reconciler after an accepted mutation; hosting nodes learn of it from
    /// their next desired view.
    fn notify_reconciliation(&self) {
        self.upstream.wake();
    }
}

/// What the model owner reads and holds besides the projection it is built over.
pub(crate) struct ModelOwnerDependencies {
    pub(crate) target_capabilities: Arc<dyn TargetCapabilitySource>,

    /// Resolves each creation's catalog selection into the declaration the owner accepts.
    pub(crate) planner: ModelPlanner,

    /// Completes the secret engine parameter values a creation leaves missing.
    pub(crate) secrets: Arc<dyn SecretGenerator>,

    /// The manager's reader of deployment logs on their hosting nodes.
    pub(crate) node_logs: NodeDeploymentLogs,

    /// Publishes the serving targets the inference router and the route manager read.
    pub(crate) serving_targets: ServingTargetsPublisher,

    /// Reaches upstream endpoints for verification, as the router does for dispatch.
    pub(crate) upstream_reach: UpstreamReach,

    /// What every lane's deployments hold of each node's memory, so estimates name application
    /// deployments in their previews instead of counting their memory as other use.
    pub(crate) site_workloads: Arc<dyn SiteWorkloadSource>,

    pub(crate) timing: ModelTiming,
    pub(crate) clock: Arc<dyn Clock>,
}

impl InferenceController {
    /// Creates the manager-owned lifecycle authority over the declarations and owner current
    /// state `projection` reads, after checking that both belong to the same site.
    pub(crate) fn new(
        projection: DeploymentProjection,
        dependencies: ModelOwnerDependencies,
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
        Self::new_with_health(projection, dependencies, verification_http)
    }

    /// The owner over the fixture catalog's planner, the test secret generator and a coordinator
    /// no node has reported to.
    #[cfg(test)]
    pub(crate) fn for_test(
        desired: impl ModelDeclarationRepository + 'static,
        state: impl CurrentStateRepository + 'static,
        target_capabilities: Arc<dyn TargetCapabilitySource>,
        timing: ModelTiming,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelLifecycleError> {
        let projection = crate::model::test_support::test_projection(desired, state);
        Self::new(
            projection.clone(),
            ModelOwnerDependencies {
                target_capabilities,
                planner: crate::model::test_support::test_planner(),
                secrets: crate::test_support::test_secret_generator(),
                node_logs: crate::test_support::disconnected_node_logs(),
                serving_targets: ServingTargetsPublisher::new().0,
                upstream_reach: UpstreamReach::for_test(),
                site_workloads: crate::model::test_support::lane_workloads(projection),
                timing,
                clock,
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_verification(
        desired: impl ModelDeclarationRepository + 'static,
        state: impl CurrentStateRepository + 'static,
        verification_http: Arc<dyn crate::model::upstream_verification::VerificationHttp>,
    ) -> Result<Self, ModelLifecycleError> {
        Self::for_upstream_test(
            crate::model::test_support::test_projection(desired, state),
            crate::model::test_support::test_planner(),
            verification_http,
            UpstreamReach::for_test(),
            Arc::new(SystemClock),
        )
    }

    /// The owner over test fixtures and a catalog holding the upstream template, verifying
    /// upstream endpoints through `verification_http`, reaching them through `reach` and
    /// scheduling probes on `clock`.
    #[cfg(test)]
    pub(crate) fn new_with_upstream(
        desired: impl ModelDeclarationRepository + 'static,
        state: impl CurrentStateRepository + 'static,
        verification_http: Arc<dyn crate::model::upstream_verification::VerificationHttp>,
        reach: UpstreamReach,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelLifecycleError> {
        Self::for_upstream_test(
            crate::model::test_support::test_projection(desired, state),
            ModelPlanner::new(Arc::new(
                crate::model::test_support::fixture_catalog_with_upstream_template(),
            )),
            verification_http,
            reach,
            clock,
        )
    }

    #[cfg(test)]
    fn for_upstream_test(
        projection: DeploymentProjection,
        planner: ModelPlanner,
        verification_http: Arc<dyn crate::model::upstream_verification::VerificationHttp>,
        reach: UpstreamReach,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelLifecycleError> {
        Self::new_with_health(
            projection.clone(),
            ModelOwnerDependencies {
                target_capabilities: crate::model::test_support::test_target_capability_source(),
                planner,
                secrets: crate::test_support::test_secret_generator(),
                node_logs: crate::test_support::disconnected_node_logs(),
                serving_targets: ServingTargetsPublisher::new().0,
                upstream_reach: reach,
                site_workloads: crate::model::test_support::lane_workloads(projection),
                timing: Timing::test().model,
                clock,
            },
            verification_http,
        )
    }

    fn new_with_health(
        projection: DeploymentProjection,
        dependencies: ModelOwnerDependencies,
        verification_http: Arc<dyn crate::model::upstream_verification::VerificationHttp>,
    ) -> Result<Self, ModelLifecycleError> {
        let ModelOwnerDependencies {
            target_capabilities,
            planner,
            secrets,
            node_logs,
            serving_targets: serving_targets_publisher,
            upstream_reach,
            site_workloads,
            timing,
            clock,
        } = dependencies;
        let desired = projection.declarations();
        let state = projection.current_state();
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
        let upstream = crate::model::owner::upstream_reconciliation::UpstreamReconciler::new(
            Arc::clone(&desired),
            Arc::clone(&state),
            Arc::clone(&operation),
            serving_targets_publisher.clone(),
            health(verification_http, upstream_reach),
            timing,
            Arc::clone(&clock),
        )?;
        Ok(InferenceController {
            inner: Arc::new(ModelOwner {
                desired,
                state,
                projection,
                target_capabilities,
                planner,
                secrets,
                operation,
                observer_started: std::sync::Mutex::new(false),
                serving_targets_publisher,
                upstream: Arc::new(upstream),
                node_logs,
                site_workloads,
                timing,
                clock,
            }),
        })
    }
}

/// Upstream health dependencies over `verification_http` and `reach`, with stable
/// per-deployment jitter.
fn health(
    verification_http: Arc<dyn crate::model::upstream_verification::VerificationHttp>,
    reach: UpstreamReach,
) -> crate::model::upstream_verification::HealthDependencies {
    crate::model::upstream_verification::HealthDependencies {
        verification_http,
        reach,
        jitter: Arc::new(crate::model::upstream_verification::StableHealthJitter),
    }
}

impl InferenceController {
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

impl InferenceController {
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

    /// Returns the generation of a temporarily unreachable friend without signaling a check.
    pub(crate) async fn friend_refresh_candidate(&self, deployment_id: &str) -> Option<u64> {
        self.inner.upstream.refresh_candidate(deployment_id).await
    }

    /// Joins or asks for the exact generation's check and returns a passive completion wait.
    /// The caller still re-admits against current route and serving state after the wait.
    pub(crate) async fn request_friend_refresh(
        &self,
        deployment_id: &str,
        generation: u64,
    ) -> Option<FriendRefresh> {
        self.inner
            .upstream
            .request_refresh(deployment_id, generation)
            .await
    }

    /// The serving targets this owner publishes.
    #[cfg(test)]
    pub(crate) fn serving_targets(&self) -> ServingTargetsSource {
        self.inner.serving_targets_publisher.source()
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
