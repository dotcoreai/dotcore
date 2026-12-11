//! Unit-test fakes for the realizer tests: runtime and image store fakes, a projected node input
//! and the acquisition harness that drives a realizer through artifact acquisition.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::ready,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::anyhow;
use dotcore_domain::timing::ReconcileOutcome;
use dotcore_proto::dotcore::{
    model::v1::{
        CurrentModelDeployment, ModelDeploymentDeclaration, ModelDeploymentDesiredState,
        ModelDeploymentStatus, model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
    },
    site::v1::{ModelRuntimeBinding, execution_target, model_runtime_binding},
};
use dotcore_runtime::{
    ObservedWorkload, RuntimeBackend, RuntimeBackendError, RuntimeBackendId, RuntimeFuture,
    WorkloadId, WorkloadLaunch, WorkloadObservation,
};
use dotcore_site::{
    repository::{ModelSiteSnapshot, SiteRepositoryError},
    view::fencing::{
        AcceptedNodeViewAuthority, ManagerSession, NodeIncarnation, NodeViewProjection,
        RuntimeActionAuthority,
    },
};
use tokio::sync::Notify;

use crate::model::deployment_state::loading_state;
use crate::model::lifecycle::ModelLifecycleError;
use crate::model::owner::DesiredDeploymentRepository;
use crate::model::realizer::ModelRealizationInput;
use crate::model::realizer::launch::resolved_launch;
use crate::model::test_support::{
    TestCurrent, TestDesired, set_test_oci_reference, test_desired_deployment, test_placement,
    test_site,
};
use crate::{
    dispatch::model::{RuntimeTargetMap, RuntimeTargetMapBuilder},
    model::current_state::CurrentStateRepository,
};

pub(in crate::model) fn ready_oci_preparer() -> Arc<dyn dotcore_artifact::OciImagePreparer> {
    Arc::new(ReadyOciPreparer)
}

struct ReadyOciPreparer;

impl dotcore_artifact::OciImagePreparer for ReadyOciPreparer {
    fn prepare(
        &self,
        _request: dotcore_artifact::OciPreparationRequest,
        _cancellation: tokio_util::sync::CancellationToken,
        _: dotcore_artifact::StepOutput,
    ) -> dotcore_artifact::OciPreparationFuture {
        Box::pin(async { Ok(()) })
    }
}

/// Node-local Docker image store fake: a mutable tag-to-ID map over the image IDs present.
/// It resolves tags like the artifact manager's resolver and prepares retained image IDs by
/// presence only, recording both so tests can prove what acceptance and launch asked for.
#[derive(Clone, Default)]
pub(in crate::model) struct TestImageStore {
    tags: Arc<Mutex<BTreeMap<String, String>>>,
    images: Arc<Mutex<BTreeSet<String>>>,
    resolved_references: Arc<Mutex<Vec<String>>>,
    inspection_fails: Arc<Mutex<bool>>,
    preparation_requests: Arc<Mutex<Vec<dotcore_artifact::OciPreparationRequest>>>,
}

impl TestImageStore {
    /// Builds or retags: the image becomes present and the tag names it.
    pub(in crate::model) fn tag(&self, reference: &str, image_id: &str) {
        self.images
            .lock()
            .expect("images")
            .insert(image_id.to_owned());
        self.tags
            .lock()
            .expect("tags")
            .insert(reference.to_owned(), image_id.to_owned());
    }

    pub(in crate::model) fn remove_image(&self, image_id: &str) {
        self.images.lock().expect("images").remove(image_id);
    }

    pub(in crate::model) fn resolved_references(&self) -> Vec<String> {
        self.resolved_references
            .lock()
            .expect("resolved references")
            .clone()
    }

    pub(in crate::model) fn preparation_requests(
        &self,
    ) -> Vec<dotcore_artifact::OciPreparationRequest> {
        self.preparation_requests
            .lock()
            .expect("preparation requests")
            .clone()
    }

    fn prepare_local_image(
        &self,
        request: dotcore_artifact::OciPreparationRequest,
    ) -> Result<(), dotcore_artifact::OciPreparationError> {
        let present = self
            .images
            .lock()
            .expect("images")
            .contains(&request.reference);
        self.preparation_requests
            .lock()
            .expect("preparation requests")
            .push(request);
        present
            .then_some(())
            .ok_or(dotcore_artifact::OciPreparationError::LocalImageMissing)
    }
}

impl dotcore_artifact::OciImagePreparer for TestImageStore {
    fn prepare(
        &self,
        request: dotcore_artifact::OciPreparationRequest,
        _cancellation: tokio_util::sync::CancellationToken,
        _: dotcore_artifact::StepOutput,
    ) -> dotcore_artifact::OciPreparationFuture {
        let result = match request.source {
            dotcore_artifact::OciPreparationSource::LocalImageId => {
                self.prepare_local_image(request)
            }
            dotcore_artifact::OciPreparationSource::ImmutableRemote => Ok(()),
        };
        Box::pin(ready(result))
    }

    fn as_local_image_identity_resolver(
        &self,
    ) -> Option<&dyn dotcore_artifact::LocalImageIdentityResolver> {
        Some(self)
    }
}

impl dotcore_artifact::LocalImageIdentityResolver for TestImageStore {
    fn resolve_local_image_identity(
        &self,
        reference: String,
    ) -> dotcore_artifact::LocalImageIdentityResolutionFuture {
        let inspection_fails = *self.inspection_fails.lock().expect("inspection failure");
        let identity = if inspection_fails {
            Err(
                dotcore_artifact::LocalImageIdentityResolutionError::Inspection(anyhow::anyhow!(
                    "Cannot connect to the Docker daemon"
                )),
            )
        } else {
            self.tags
                .lock()
                .expect("tags")
                .get(&reference)
                .cloned()
                .ok_or(dotcore_artifact::LocalImageIdentityResolutionError::LocalImageMissing)
        };
        self.resolved_references
            .lock()
            .expect("resolved references")
            .push(reference);
        Box::pin(ready(identity))
    }
}

pub(in crate::model) struct RecordingRuntime {
    pub(in crate::model) calls: Arc<Mutex<Vec<&'static str>>>,
    pub(in crate::model) virtualized: bool,
}

impl RuntimeBackend for RecordingRuntime {
    fn backend_id(&self) -> RuntimeBackendId {
        RuntimeBackendId("runtime/test".to_owned())
    }

    fn materialization_requirements(&self) -> dotcore_runtime::WorkloadMaterializationRequirements {
        if self.virtualized {
            dotcore_runtime::WorkloadMaterializationRequirements::virtualized()
        } else {
            dotcore_runtime::WorkloadMaterializationRequirements::physical()
        }
    }

    fn discover_workloads<'a>(
        &'a self,
    ) -> RuntimeFuture<'a, Vec<dotcore_runtime::WorkloadObservation>> {
        Box::pin(ready(Ok(Vec::new())))
    }

    fn create_workload<'a>(
        &'a self,
        _workload: &'a WorkloadLaunch,
    ) -> RuntimeFuture<'a, dotcore_runtime::WorkloadObservation> {
        self.calls.lock().expect("calls").push("create");
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn start_workload<'a>(
        &'a self,
        _workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, dotcore_runtime::WorkloadObservation> {
        self.calls.lock().expect("calls").push("start");
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn inspect_workload<'a>(
        &'a self,
        _workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, dotcore_runtime::WorkloadObservation> {
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn stop_workload<'a>(&'a self, _workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        self.calls.lock().expect("calls").push("stop");
        Box::pin(ready(Ok(())))
    }

    fn remove_workload<'a>(&'a self, _workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        self.calls.lock().expect("calls").push("remove");
        Box::pin(ready(Ok(())))
    }

    fn remove_storage<'a>(
        &'a self,
        _: &'a dotcore_runtime::WorkloadStorageKey,
    ) -> RuntimeFuture<'a, ()> {
        Box::pin(std::future::ready(Ok(())))
    }
}

pub(in crate::model) struct CountingRuntime {
    pub(in crate::model) discoveries: Arc<AtomicUsize>,
    pub(in crate::model) discovered: Arc<Notify>,
}

impl RuntimeBackend for CountingRuntime {
    fn backend_id(&self) -> RuntimeBackendId {
        RuntimeBackendId("runtime/counting-test".to_owned())
    }

    fn materialization_requirements(&self) -> dotcore_runtime::WorkloadMaterializationRequirements {
        dotcore_runtime::WorkloadMaterializationRequirements::virtualized()
    }

    fn discover_workloads<'a>(
        &'a self,
    ) -> RuntimeFuture<'a, Vec<dotcore_runtime::WorkloadObservation>> {
        self.discoveries.fetch_add(1, Ordering::SeqCst);
        self.discovered.notify_one();
        Box::pin(ready(Ok(Vec::new())))
    }

    fn create_workload<'a>(
        &'a self,
        _workload: &'a WorkloadLaunch,
    ) -> RuntimeFuture<'a, dotcore_runtime::WorkloadObservation> {
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn start_workload<'a>(
        &'a self,
        _workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, dotcore_runtime::WorkloadObservation> {
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn inspect_workload<'a>(
        &'a self,
        _workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, dotcore_runtime::WorkloadObservation> {
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn stop_workload<'a>(&'a self, _workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn remove_workload<'a>(&'a self, _workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn remove_storage<'a>(
        &'a self,
        _: &'a dotcore_runtime::WorkloadStorageKey,
    ) -> RuntimeFuture<'a, ()> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// Read-only node realization input over a replaceable projected snapshot, as an installed view
/// presents it; replacing a changed snapshot wakes the realizer.
#[derive(Clone)]
pub(crate) struct ProjectedTestInput {
    snapshot: Arc<Mutex<ModelSiteSnapshot>>,
    listener: Arc<Notify>,
}

impl ProjectedTestInput {
    pub(crate) fn new(site_id: String, projection: NodeViewProjection) -> Self {
        Self::from_snapshot(ModelSiteSnapshot {
            site_id,
            execution_targets: projection.execution_targets().to_vec(),
            deployments: projection.model_deployments().to_vec(),
        })
    }

    pub(crate) fn from_snapshot(snapshot: ModelSiteSnapshot) -> Self {
        Self {
            snapshot: Arc::new(Mutex::new(snapshot)),
            listener: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn replace(&self, snapshot: ModelSiteSnapshot) {
        let mut current = self.snapshot.lock().expect("projected snapshot");
        if *current != snapshot {
            *current = snapshot;
            self.listener.notify_one();
        }
    }
}

impl ModelRealizationInput for ProjectedTestInput {
    fn declaration_snapshot(&self) -> Result<ModelSiteSnapshot, SiteRepositoryError> {
        Ok(self.snapshot.lock().expect("projected snapshot").clone())
    }

    fn model_deployments(&self) -> Result<Vec<ModelDeploymentDeclaration>, SiteRepositoryError> {
        Ok(self
            .snapshot
            .lock()
            .expect("projected snapshot")
            .deployments
            .clone())
    }

    fn register_change_listener(&self) -> Arc<Notify> {
        Arc::clone(&self.listener)
    }
}

pub(in crate::model) fn test_runtime_target() -> RuntimeTargetMap {
    let mut builder = RuntimeTargetMapBuilder::new();
    builder
        .insert(
            "target-one",
            RecordingRuntime {
                calls: Arc::new(Mutex::new(Vec::new())),
                virtualized: false,
            },
        )
        .expect("Runtime adapter");
    builder.build().expect("Runtime map")
}

pub(in crate::model) fn test_simulated_runtime_target() -> RuntimeTargetMap {
    let mut builder = RuntimeTargetMapBuilder::new();
    builder
        .insert(
            "target-one",
            dotcore_runtime_backends::simulated::InMemoryRuntimeBackend::new(
                dotcore_domain::ExecutionPlatform::linux_amd64(),
            ),
        )
        .expect("simulated runtime adapter");
    builder.build().expect("Runtime map")
}

pub(in crate::model) fn test_runtime_error() -> RuntimeBackendError {
    RuntimeBackendError::InvalidLaunch(anyhow!("test operation is unsupported"))
}

#[derive(Clone, Debug)]
pub(in crate::model) enum AcquisitionOutcome {
    Ready,

    Failed(&'static str),
}

/// Node realizer over test input that also confirms cleanup, as the in-crate realizer tests
/// drive it.
pub(in crate::model) type TestRealizer =
    super::ModelRealizer<TestDesired, TestCurrent, TestDesired>;

pub(in crate::model) struct AcquisitionControllerHarness {
    controller: TestRealizer,
    desired: TestDesired,
    current: TestCurrent,
    acquisition: Arc<ControlledOciPreparer>,
    runtime: Arc<AcquisitionRuntimeState>,
    events: Arc<AcquisitionEvents>,
    reconciliation_outcomes: Arc<Mutex<Vec<String>>>,
    model_file_blocks: Arc<Mutex<BTreeMap<String, bool>>>,
    action_authority: Option<AcceptedNodeViewAuthority>,
    cache_root: tempfile::TempDir,
}

impl AcquisitionControllerHarness {
    pub(in crate::model) fn docker(deployment_ids: &[&str]) -> Self {
        Self::new(
            deployment_ids
                .iter()
                .map(|id| ((*id).to_owned(), ModelDeploymentStatus::Loading))
                .collect(),
        )
    }

    pub(in crate::model) fn docker_leased(
        deployment_ids: &[&str],
        lease_duration: std::time::Duration,
    ) -> Self {
        Self::new_with_lease(
            deployment_ids
                .iter()
                .map(|id| ((*id).to_owned(), ModelDeploymentStatus::Loading))
                .collect(),
            Some(lease_duration),
        )
    }

    pub(in crate::model) fn persisted_failed(
        deployment_id: &str,
        code: &str,
        status_message: &str,
    ) -> Self {
        let harness = Self::new(vec![(
            deployment_id.to_owned(),
            ModelDeploymentStatus::Failed,
        )]);
        let mut state = harness.persisted_state(deployment_id);
        state.status_message = status_message.to_owned();
        state.failure = Some(dotcore_proto::dotcore::model::v1::ModelDeploymentFailure {
            code: code.to_owned(),
            message: "Engine image acquisition failed; unload and deploy the model again"
                .to_owned(),
            diagnostics: Vec::new(),
        });
        harness.replace_persisted_state(deployment_id, state);
        harness
    }

    pub(in crate::model) fn restart(deployments: &[(&str, ModelDeploymentStatus)]) -> Self {
        Self::new(
            deployments
                .iter()
                .map(|(id, lifecycle)| ((*id).to_owned(), *lifecycle))
                .collect(),
        )
    }

    pub(in crate::model) fn controller(&self) -> TestRealizer {
        self.controller.clone()
    }

    pub(in crate::model) fn block_model_files(&self, deployment_id: &str) {
        self.model_file_blocks
            .lock()
            .expect("model file blocks")
            .insert(deployment_id.to_owned(), true);
    }

    pub(in crate::model) fn release_model_files(&self, deployment_id: &str) {
        self.events.push(deployment_id, "model files ready");
        self.model_file_blocks
            .lock()
            .expect("model file blocks")
            .insert(deployment_id.to_owned(), false);
        self.acquisition.release_waiters();
    }

    pub(in crate::model) fn block_acquisition(&self, deployment_id: &str) {
        self.acquisition.block(deployment_id);
    }

    pub(in crate::model) fn set_acquisition_outcome(
        &self,
        deployment_id: &str,
        outcome: AcquisitionOutcome,
    ) {
        self.acquisition.set_outcome(deployment_id, outcome, false);
    }

    pub(in crate::model) fn release_acquisition(
        &self,
        deployment_id: &str,
        outcome: AcquisitionOutcome,
    ) {
        self.acquisition.set_outcome(deployment_id, outcome, true);
    }

    pub(in crate::model) fn finish_cancelled_acquisition(&self, deployment_id: &str) {
        self.acquisition.finish_cancelled(deployment_id);
    }

    pub(in crate::model) fn start_reconciliation(
        &self,
    ) -> tokio::task::JoinHandle<Result<ReconcileOutcome, ModelLifecycleError>> {
        for (deployment_id, blocked) in self
            .model_file_blocks
            .lock()
            .expect("model file blocks")
            .iter()
        {
            if *blocked {
                self.events.push(deployment_id, "model files preparing");
            }
        }
        let controller = self.controller.clone();
        let outcomes = self.reconciliation_outcomes.clone();
        tokio::spawn(async move {
            let result = controller.inner.reconcile().await;
            outcomes
                .lock()
                .expect("reconciliation outcomes")
                .push(format!("{result:?}"));
            result
        })
    }

    pub(in crate::model) async fn reconcile_until_settled(
        &self,
    ) -> Result<(), ModelLifecycleError> {
        for _ in 0..10 {
            if matches!(
                self.controller.inner.reconcile().await?,
                ReconcileOutcome::Settled
            ) {
                return Ok(());
            }
        }
        Err(ModelLifecycleError::configuration(
            "test reconciliation did not settle",
        ))
    }

    /// Moves a deployment to teardown in the realizer's input and wakes the realizer, as an
    /// installed view carrying the teardown does.
    pub(in crate::model) fn unload(&self, deployment_id: &str) -> ModelDeploymentDeclaration {
        let unloaded = self
            .desired
            .unload_model(deployment_id)
            .expect("teardown intent");
        self.desired.listener().notify_one();
        unloaded
    }

    /// Declares `deployment_id` with a local-development engine already pinned to `image_id`, as
    /// the node's pinning presents it to the realizer, and wakes the realizer.
    pub(in crate::model) fn load_pinned_local_engine(
        &self,
        deployment_id: &str,
        image_id: &str,
    ) -> ModelDeploymentDeclaration {
        self.set_next_deployment_id(deployment_id);
        let mut loaded = self.load();
        let mut site = self.desired.state.lock().expect("desired site");
        let declared = site
            .model_deployments
            .iter_mut()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .expect("declared deployment");
        if let Some(ModelDeploymentSnapshotSource::Local(local)) = declared
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.source.as_mut())
        {
            retain_local_development_image(
                local.engine_artifact.as_mut().expect("Engine artifact"),
                image_id,
            );
        }
        loaded.clone_from(declared);
        loaded
    }

    /// Declares a fresh fixture deployment in the realizer's input and wakes the realizer.
    pub(in crate::model) fn load(&self) -> ModelDeploymentDeclaration {
        let loaded = self
            .desired
            .load_model(
                "fixture-model",
                "fixture-profile",
                &test_placement(),
                &crate::test_support::local_model_configuration(),
                &crate::model::domain::ModelDeploymentExposureIntent::Hidden,
                None,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("present intent");
        self.desired.listener().notify_one();
        loaded
    }

    pub(in crate::model) async fn wait_for_event(&self, deployment_id: &str, event: &str) {
        let expected = format!("{deployment_id}:{event}");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let notified = self.events.changed.notified();
                if self.events.snapshot().contains(&expected) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!(
                "controller event {expected:?}: {error}; observed events: {:?}; reconciliation outcomes: {:?}",
                self.events.snapshot(),
                self.reconciliation_outcomes
                    .lock()
                    .expect("reconciliation outcomes")
            )
        });
    }

    pub(in crate::model) fn events(&self) -> Vec<String> {
        self.events.snapshot()
    }

    pub(in crate::model) fn runtime_create_count(&self, deployment_id: &str) -> usize {
        self.runtime
            .create_counts
            .lock()
            .expect("create counts")
            .get(deployment_id)
            .copied()
            .unwrap_or_default()
    }

    /// The image the runtime last created the deployment's workload with.
    pub(in crate::model) fn runtime_created_image(&self, deployment_id: &str) -> Option<String> {
        self.runtime
            .created_images
            .lock()
            .expect("created images")
            .get(deployment_id)
            .cloned()
    }

    pub(in crate::model) fn acquisition_call_count(&self, deployment_id: &str) -> usize {
        self.acquisition.call_count(deployment_id)
    }

    pub(in crate::model) fn runtime_workload_count(&self) -> usize {
        self.runtime.workloads.lock().expect("workloads").len()
    }

    pub(in crate::model) fn serving_target_count(&self) -> usize {
        self.controller
            .inner
            .serving_targets_source
            .snapshot()
            .targets
            .len()
    }

    pub(in crate::model) fn replace_manager_session_with_same_view(&self) {
        let authority = self.action_authority.as_ref().expect("leased authority");
        authority
            .replace_manager_session(
                ManagerSession::parse("c".repeat(32)).expect("replacement session"),
            )
            .expect("replace manager session");
        self.accept_current_view(1);
    }

    pub(in crate::model) fn refresh_current_view(&self, revision: u64) {
        self.accept_current_view(revision);
    }

    pub(in crate::model) fn install_view_with_unrelated_deployment(&self, revision: u64) {
        let authority = self.action_authority.as_ref().expect("leased authority");
        let mut site = self.desired.state.lock().expect("desired site").clone();
        let mut unrelated =
            test_desired_deployment("fixture-model", ModelDeploymentDesiredState::Present);
        unrelated.model_deployment_id = "unrelated".to_owned();
        site.model_deployments.push(unrelated);
        let node_id = site.execution_targets[0].site_node_id.clone();
        let projection = NodeViewProjection::for_site_node(&site, &node_id)
            .expect("node view with unrelated deployment");
        authority
            .install_for_test(site.site_id, node_id, revision, &projection)
            .expect("accept unrelated view refresh");
    }

    /// Returns the lines one preparation step of a deployment wrote to its log, oldest first.
    pub(in crate::model) async fn preparation_log(
        &self,
        deployment_id: &str,
        step: dotcore_artifact::PreparationStep,
    ) -> Vec<String> {
        let query = dotcore_runtime::RuntimeLogQuery::new(
            std::num::NonZeroU16::new(200).expect("limit"),
            None,
        )
        .expect("query");
        crate::deployment_logs::PreparationLogs::on_system_clock(self.cache_root.path())
            .read(deployment_id, &[step], &query)
            .await
            .expect("preparation log")
            .remove(0)
            .result
            .expect("readable preparation log")
            .entries
            .into_iter()
            .map(|entry| String::from_utf8_lossy(&entry.content).into_owned())
            .collect()
    }

    /// Returns the steps of a deployment whose logs hold output.
    pub(in crate::model) fn prepared_steps(
        &self,
        deployment_id: &str,
    ) -> Vec<dotcore_artifact::PreparationStep> {
        crate::deployment_logs::PreparationLogs::on_system_clock(self.cache_root.path())
            .select(
                crate::deployment_logs::PreparationOwner::Model,
                deployment_id,
                &[],
                &crate::deployment_logs::model_steps(),
                1,
            )
            .steps
    }

    pub(in crate::model) fn persisted_state(
        &self,
        deployment_id: &str,
    ) -> dotcore_proto::dotcore::model::v1::ModelDeploymentState {
        self.persisted_deployment(deployment_id)
            .and_then(|record| record.state)
            .expect("persisted deployment state")
    }

    pub(in crate::model) fn persisted_deployment(
        &self,
        deployment_id: &str,
    ) -> Option<CurrentModelDeployment> {
        self.current
            .snapshot()
            .expect("current snapshot")
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == deployment_id)
    }

    pub(in crate::model) fn desired_deployment(
        &self,
        deployment_id: &str,
    ) -> Option<ModelDeploymentDeclaration> {
        self.desired
            .model_deployments()
            .expect("desired deployments")
            .into_iter()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
    }

    pub(in crate::model) fn storage_revision(&self) -> u64 {
        self.current
            .snapshot()
            .expect("current snapshot")
            .storage_revision
    }

    pub(in crate::model) fn set_next_deployment_id(&self, deployment_id: &str) {
        self.desired
            .set_next_deployment_id(deployment_id.to_owned());
    }

    /// Returns the node-local image store behind the controller's artifact manager.
    pub(in crate::model) fn local_images(&self) -> TestImageStore {
        self.acquisition.local_images.clone()
    }

    fn accept_current_view(&self, revision: u64) {
        let authority = self.action_authority.as_ref().expect("leased authority");
        let site = self.desired.state.lock().expect("desired site").clone();
        let node_id = site.execution_targets[0].site_node_id.clone();
        let projection =
            NodeViewProjection::for_site_node(&site, &node_id).expect("current node view");
        authority
            .install_for_test(site.site_id, node_id, revision, &projection)
            .expect("accept current node view");
    }

    fn new(deployments: Vec<(String, ModelDeploymentStatus)>) -> Self {
        Self::new_with_lease(deployments, None)
    }

    fn new_with_lease(
        deployments: Vec<(String, ModelDeploymentStatus)>,
        lease_duration: Option<std::time::Duration>,
    ) -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let current = TestCurrent::new(calls);
        let mut site = test_site();
        site.execution_targets[0].runtime_binding = Some(
            execution_target::RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
                adapter: Some(model_runtime_binding::Adapter::DockerRuntime(
                    dotcore_proto::dotcore::site::v1::DockerRuntimeAdapter::default(),
                )),
            }),
        );
        desired
            .state
            .lock()
            .expect("desired site")
            .execution_targets = site.execution_targets.clone();
        let cache_root = tempfile::Builder::new()
            .prefix("dotcore-controller-acquisition-")
            .tempdir_in(dotcore_domain::test_support::canonical_temp_dir())
            .expect("artifact cache root");
        let cache = dotcore_artifact::ModelArtifactCache::new(cache_root.path().to_path_buf())
            .expect("artifact cache");
        // Every fixture deployment shares one model artifact, cached before any deployment exists.
        let model_path = cache
            .expected_paths(
                &resolved_launch(&test_desired_deployment(
                    "fixture-model",
                    ModelDeploymentDesiredState::Present,
                ))
                .expect("resolved deployment")
                .artifacts,
            )
            .expect("artifact paths")
            .path("model")
            .clone();
        std::fs::create_dir_all(model_path.parent().expect("artifact parent"))
            .expect("artifact parent");
        std::fs::write(model_path, b"fixture").expect("cached model artifact");
        for (deployment_id, lifecycle) in deployments {
            let mut declaration =
                test_desired_deployment("fixture-model", ModelDeploymentDesiredState::Present);
            declaration.model_deployment_id = deployment_id.clone();
            set_test_oci_reference(
                declaration
                    .snapshot
                    .as_mut()
                    .and_then(|snapshot| snapshot.source.as_mut())
                    .and_then(|source| match source {
                        ModelDeploymentSnapshotSource::Local(local) => {
                            local.engine_artifact.as_mut()
                        }
                        ModelDeploymentSnapshotSource::Upstream(_) => None,
                    })
                    .expect("Engine artifact"),
                &deployment_id,
            );
            desired
                .state
                .lock()
                .expect("desired site")
                .model_deployments
                .push(declaration);
            let mut state = loading_state();
            state.status = lifecycle as i32;
            state.status_message = lifecycle.as_str_name().to_ascii_lowercase();
            state.progress = None;
            if lifecycle == ModelDeploymentStatus::Failed {
                state = crate::model::deployment_state::engine_image_acquisition_failed_state(
                    Some(&state),
                    Vec::new(),
                );
            }
            current
                .upsert(
                    CurrentModelDeployment {
                        model_deployment_id: deployment_id,
                        reconciled_lifecycle_generation: None,
                        record_revision: 0,
                        recovery_barrier: None,
                        state: Some(state),
                    },
                    None,
                )
                .expect("current deployment");
        }
        let events = Arc::new(AcquisitionEvents::default());
        let reconciliation_outcomes = Arc::new(Mutex::new(Vec::new()));
        let model_file_blocks = Arc::new(Mutex::new(BTreeMap::new()));
        let acquisition = Arc::new(ControlledOciPreparer::new(
            events.clone(),
            model_file_blocks.clone(),
        ));
        let runtime = Arc::new(AcquisitionRuntimeState::new(events.clone()));
        let mut builder = RuntimeTargetMapBuilder::new();
        let mut action_authority = None;
        if let Some(lease_duration) = lease_duration {
            let assigned_site = desired.state.lock().expect("desired site").clone();
            let node_id = assigned_site.execution_targets[0].site_node_id.clone();
            let projection = NodeViewProjection::for_site_node(&assigned_site, &node_id)
                .expect("leased node view");
            let node = NodeIncarnation::parse("b".repeat(32)).expect("node incarnation");
            let manager = ManagerSession::parse("a".repeat(32)).expect("manager session");
            let authority = AcceptedNodeViewAuthority::new(
                assigned_site.site_id.clone(),
                node_id.clone(),
                node,
                manager,
                lease_duration,
            )
            .expect("accepted view authority");
            authority
                .install_for_test(assigned_site.site_id, node_id, 1, &projection)
                .expect("accepted leased view");
            action_authority = Some(authority.clone());
            builder = builder.with_action_authority(RuntimeActionAuthority::Leased(authority));
        }
        builder
            .insert("target-one", AcquisitionRuntime(runtime.clone()))
            .expect("Runtime adapter");
        let controller = TestRealizer::for_test(
            desired.clone(),
            current.clone(),
            builder.build().expect("Runtime map"),
            Vec::new(),
            cache_root.path().to_path_buf(),
            Some(acquisition.clone()),
        )
        .expect("acquisition realizer");
        Self {
            controller,
            desired,
            current,
            acquisition,
            runtime,
            events,
            reconciliation_outcomes,
            model_file_blocks,
            action_authority,
            cache_root,
        }
    }

    fn replace_persisted_state(
        &self,
        deployment_id: &str,
        state: dotcore_proto::dotcore::model::v1::ModelDeploymentState,
    ) {
        let existing = self
            .persisted_deployment(deployment_id)
            .expect("persisted deployment");
        self.current
            .upsert(
                CurrentModelDeployment {
                    model_deployment_id: deployment_id.to_owned(),
                    reconciled_lifecycle_generation: None,
                    record_revision: 0,
                    recovery_barrier: None,
                    state: Some(state),
                },
                Some(existing.record_revision),
            )
            .expect("replace persisted state");
    }
}

#[test]
fn acquisition_controller_harness_owns_process_unique_cache_root() {
    const CHILD_ROLE: &str = "DOTCORE_ACQUISITION_CACHE_CHILD_ROLE";
    const COORDINATION_ROOT: &str = "DOTCORE_ACQUISITION_CACHE_COORDINATION_ROOT";
    const TEST_NAME: &str = "model::realizer::test_support::acquisition_controller_harness_owns_process_unique_cache_root";

    if let Some(role) = std::env::var_os(CHILD_ROLE) {
        let role = role.to_string_lossy();
        let coordination = std::path::PathBuf::from(
            std::env::var_os(COORDINATION_ROOT).expect("coordination root"),
        );
        let harness = AcquisitionControllerHarness::docker(&["deployment"]);
        let cache_root = harness.cache_root.path().to_path_buf();
        std::fs::write(
            coordination.join(format!("{role}-root")),
            cache_root.as_os_str().as_encoded_bytes(),
        )
        .expect("publish cache root");
        std::fs::write(cache_root.join(format!("{role}-marker")), b"fixture")
            .expect("seed cache marker");

        match role.as_ref() {
            "owner" => {
                wait_for_acquisition_cache_checkpoint(&coordination.join("drop-owner"));
                drop(harness);
                std::fs::write(coordination.join("owner-dropped"), b"done")
                    .expect("publish owner drop");
            }
            "keeper" => {
                wait_for_acquisition_cache_checkpoint(&coordination.join("check-keeper"));
                assert!(cache_root.join("keeper-marker").is_file());
                assert!(cache_root.is_dir());
                std::fs::write(coordination.join("keeper-preserved"), b"done")
                    .expect("publish preserved cache");
            }
            _ => panic!("unknown acquisition cache child role"),
        }
        return;
    }

    let _host_load = crate::test_support::host_process_load_guard();
    let coordination = crate::test_support::canonical_tempdir().expect("coordination directory");
    let owner = crate::test_support::child::current_test_command(TEST_NAME)
        .env(CHILD_ROLE, "owner")
        .env(COORDINATION_ROOT, coordination.path())
        .spawn()
        .expect("owner child");
    let keeper = crate::test_support::child::current_test_command(TEST_NAME)
        .env(CHILD_ROLE, "keeper")
        .env(COORDINATION_ROOT, coordination.path())
        .spawn()
        .expect("keeper child");

    let owner_root_file = coordination.path().join("owner-root");
    let keeper_root_file = coordination.path().join("keeper-root");
    wait_for_acquisition_cache_checkpoint(&owner_root_file);
    wait_for_acquisition_cache_checkpoint(&keeper_root_file);
    let owner_root = std::fs::read(&owner_root_file).expect("owner cache root");
    let keeper_root = std::fs::read(&keeper_root_file).expect("keeper cache root");
    assert_ne!(owner_root, keeper_root);

    std::fs::write(coordination.path().join("drop-owner"), b"drop").expect("release owner");
    wait_for_acquisition_cache_checkpoint(&coordination.path().join("owner-dropped"));
    std::fs::write(coordination.path().join("check-keeper"), b"check").expect("release keeper");

    crate::test_support::child::assert_success(
        &owner.wait_with_output().expect("owner output"),
        "owner child failed",
    );
    crate::test_support::child::assert_success(
        &keeper.wait_with_output().expect("keeper output"),
        "keeper child failed",
    );
    assert!(coordination.path().join("keeper-preserved").is_file());
}

fn wait_for_acquisition_cache_checkpoint(path: &std::path::Path) {
    // Generous because each child is a fresh test-binary process that builds a controller harness
    // while the rest of the parallel suite saturates the CPU.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("acquisition cache checkpoint deadline: {}", path.display());
}

#[derive(Default)]
struct AcquisitionEvents {
    entries: Mutex<Vec<String>>,
    changed: Notify,
}

impl AcquisitionEvents {
    fn push(&self, deployment_id: &str, event: &str) {
        self.entries
            .lock()
            .expect("events")
            .push(format!("{deployment_id}:{event}"));
        self.changed.notify_waiters();
    }

    fn snapshot(&self) -> Vec<String> {
        self.entries.lock().expect("events").clone()
    }
}

struct ControlledOciPreparer {
    state: Arc<Mutex<BTreeMap<String, ControlledAcquisition>>>,
    changed: Arc<Notify>,
    events: Arc<AcquisitionEvents>,
    model_file_blocks: Arc<Mutex<BTreeMap<String, bool>>>,
    local_images: TestImageStore,
}

impl ControlledOciPreparer {
    fn new(
        events: Arc<AcquisitionEvents>,
        model_file_blocks: Arc<Mutex<BTreeMap<String, bool>>>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(BTreeMap::new())),
            changed: Arc::new(Notify::new()),
            events,
            model_file_blocks,
            local_images: TestImageStore::default(),
        }
    }

    fn block(&self, deployment_id: &str) {
        self.state
            .lock()
            .expect("acquisitions")
            .entry(deployment_id.to_owned())
            .or_default()
            .blocked = true;
    }

    fn set_outcome(&self, deployment_id: &str, outcome: AcquisitionOutcome, release: bool) {
        let mut state = self.state.lock().expect("acquisitions");
        let acquisition = state.entry(deployment_id.to_owned()).or_default();
        acquisition.outcome = outcome;
        if release {
            acquisition.blocked = false;
        }
        drop(state);
        self.changed.notify_waiters();
    }

    fn finish_cancelled(&self, deployment_id: &str) {
        self.state
            .lock()
            .expect("acquisitions")
            .entry(deployment_id.to_owned())
            .or_default()
            .finish_cancelled = true;
        self.changed.notify_waiters();
    }

    fn release_waiters(&self) {
        self.changed.notify_waiters();
    }

    fn call_count(&self, deployment_id: &str) -> usize {
        self.state
            .lock()
            .expect("acquisitions")
            .get(deployment_id)
            .map(|acquisition| acquisition.call_count)
            .unwrap_or_default()
    }

    async fn prepare_controlled(
        self: Arc<Self>,
        request: dotcore_artifact::OciPreparationRequest,
        cancellation: tokio_util::sync::CancellationToken,
        output: dotcore_artifact::StepOutput,
    ) -> Result<(), dotcore_artifact::OciPreparationError> {
        // A retained local image ID names no deployment, so it bypasses the per-deployment gates.
        if request.source == dotcore_artifact::OciPreparationSource::LocalImageId {
            return self.local_images.prepare_local_image(request);
        }
        let deployment_id = request
            .reference
            .split('@')
            .next()
            .and_then(|repository| repository.rsplit('/').next())
            .expect("test OCI reference")
            .to_owned();
        loop {
            let notified = self.changed.notified();
            let blocked = self
                .model_file_blocks
                .lock()
                .expect("model file blocks")
                .get(&deployment_id)
                .copied()
                .unwrap_or(false);
            if !blocked {
                break;
            }
            tokio::select! {
                () = cancellation.cancelled() => return Err(dotcore_artifact::OciPreparationError::Cancelled),
                () = notified => {}
            }
        }
        let first_call = {
            let mut state = self.state.lock().expect("acquisitions");
            let acquisition = state.entry(deployment_id.clone()).or_default();
            acquisition.call_count += 1;
            acquisition.call_count == 1
        };
        self.events.push(&deployment_id, "acquiring engine image");
        // Only the first call pulls, as a real pull finds the image present afterwards.
        if first_call {
            output.line(
                dotcore_artifact::OutputStream::Stdout,
                format!("pulling the engine image of {deployment_id}"),
            );
        }
        loop {
            let notified = self.changed.notified();
            let blocked = self
                .state
                .lock()
                .expect("acquisitions")
                .entry(deployment_id.clone())
                .or_default()
                .blocked;
            if !blocked {
                break;
            }
            tokio::select! {
                () = cancellation.cancelled() => {
                    self.events.push(&deployment_id, "engine image acquisition cancelled");
                    loop {
                        let notified = self.changed.notified();
                        if self.state.lock().expect("acquisitions")
                            .entry(deployment_id.clone()).or_default().finish_cancelled {
                            return Err(dotcore_artifact::OciPreparationError::Cancelled);
                        }
                        notified.await;
                    }
                }
                () = notified => {}
            }
        }
        match self
            .state
            .lock()
            .expect("acquisitions")
            .entry(deployment_id.clone())
            .or_default()
            .outcome
            .clone()
        {
            AcquisitionOutcome::Ready => {
                self.events.push(&deployment_id, "engine image ready");
                Ok(())
            }
            AcquisitionOutcome::Failed(detail) => {
                let _ = detail;
                Err(dotcore_artifact::OciPreparationError::Daemon(
                    anyhow::anyhow!("injected OCI daemon failure"),
                ))
            }
        }
    }
}

impl dotcore_artifact::OciImagePreparer for ControlledOciPreparer {
    fn prepare(
        &self,
        request: dotcore_artifact::OciPreparationRequest,
        cancellation: tokio_util::sync::CancellationToken,
        output: dotcore_artifact::StepOutput,
    ) -> dotcore_artifact::OciPreparationFuture {
        let owned = Arc::new(Self {
            state: self.state.clone(),
            changed: self.changed.clone(),
            events: self.events.clone(),
            model_file_blocks: self.model_file_blocks.clone(),
            local_images: self.local_images.clone(),
        });
        Box::pin(async move {
            owned
                .prepare_controlled(request, cancellation, output)
                .await
        })
    }

    fn as_local_image_identity_resolver(
        &self,
    ) -> Option<&dyn dotcore_artifact::LocalImageIdentityResolver> {
        Some(&self.local_images)
    }
}

#[derive(Clone)]
struct ControlledAcquisition {
    blocked: bool,
    outcome: AcquisitionOutcome,
    call_count: usize,
    finish_cancelled: bool,
}

impl Default for ControlledAcquisition {
    fn default() -> Self {
        Self {
            blocked: false,
            outcome: AcquisitionOutcome::Ready,
            call_count: 0,
            finish_cancelled: false,
        }
    }
}

struct AcquisitionRuntime(Arc<AcquisitionRuntimeState>);

struct AcquisitionRuntimeState {
    events: Arc<AcquisitionEvents>,
    workloads: Mutex<BTreeMap<String, ObservedWorkload>>,
    create_counts: Mutex<BTreeMap<String, usize>>,
    created_images: Mutex<BTreeMap<String, String>>,
}

impl AcquisitionRuntimeState {
    fn new(events: Arc<AcquisitionEvents>) -> Self {
        Self {
            events,
            workloads: Mutex::new(BTreeMap::new()),
            create_counts: Mutex::new(BTreeMap::new()),
            created_images: Mutex::new(BTreeMap::new()),
        }
    }
}

impl RuntimeBackend for AcquisitionRuntime {
    fn backend_id(&self) -> RuntimeBackendId {
        RuntimeBackendId(dotcore_runtime_backends::simulated::BACKEND_ID.to_owned())
    }

    fn discover_workloads<'a>(&'a self) -> RuntimeFuture<'a, Vec<WorkloadObservation>> {
        Box::pin(ready(Ok(self
            .0
            .workloads
            .lock()
            .expect("workloads")
            .values()
            .cloned()
            .map(WorkloadObservation::Running)
            .collect())))
    }

    fn create_workload<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        let deployment_id = workload.correlation.owner_id.clone();
        self.0.events.push(&deployment_id, "runtime create");
        *self
            .0
            .create_counts
            .lock()
            .expect("create counts")
            .entry(deployment_id.clone())
            .or_default() += 1;
        self.0
            .created_images
            .lock()
            .expect("created images")
            .insert(
                deployment_id.clone(),
                workload.spec.executable.artifact.reference().to_owned(),
            );
        let observed = ObservedWorkload {
            workload_id: WorkloadId(format!("workload-{deployment_id}")),
            correlation: workload.correlation.clone(),
            backend_id: self.backend_id(),
            loopback_endpoints: vec![dotcore_runtime::LoopbackEndpoint {
                port_name: "http".to_owned(),
                host_port: 1,
            }],
            services: vec![dotcore_runtime::WorkloadServiceBinding::native(
                format!("workload-{}", workload.correlation.owner_id),
                "http",
                workload.correlation.reconcile_generation,
            )],
            host_process: None,
        };
        self.0
            .workloads
            .lock()
            .expect("workloads")
            .insert(deployment_id, observed.clone());
        Box::pin(ready(Ok(WorkloadObservation::Running(observed))))
    }

    fn start_workload<'a>(
        &'a self,
        _workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn inspect_workload<'a>(
        &'a self,
        _workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(ready(Err(test_runtime_error())))
    }

    fn stop_workload<'a>(&'a self, _workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        Box::pin(ready(Ok(())))
    }

    fn remove_workload<'a>(&'a self, workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        self.0
            .workloads
            .lock()
            .expect("workloads")
            .retain(|_, workload| &workload.workload_id != workload_id);
        Box::pin(ready(Ok(())))
    }

    fn remove_storage<'a>(
        &'a self,
        _: &'a dotcore_runtime::WorkloadStorageKey,
    ) -> RuntimeFuture<'a, ()> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// Turns the retained engine image into a local-development one launched from `image_id`.
fn retain_local_development_image(
    engine: &mut dotcore_proto::dotcore::model::v1::ResolvedEngineArtifact,
    image_id: &str,
) {
    let reference = engine
        .artifact
        .as_mut()
        .and_then(dotcore_domain::test_support::oci::reference_mut)
        .expect("Engine OCI reference");
    reference.tag = Some("dev".to_owned());
    reference.digest = None;
    engine.preparation_policy =
        dotcore_proto::dotcore::deployment::v1::ArtifactPreparationPolicy::LocalDevelopment as i32;
    engine.launch_identity = image_id.to_owned();
}
