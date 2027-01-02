//! Unit-test fakes and fixtures shared by the model's owner, realizer, planner and declaration
//! repository tests.
//!
//! The owner and realizer tests build a controller from in-memory site and deployment fixtures and
//! drive it with repository fakes that record their calls and can be armed to fail, which keeps
//! them free of real site files, runtime backends, and model artifacts. The planner and repository
//! tests plan and create deployments on a real site file through a planning fixture.

use dotcore_proto::dotcore::{
    model::private::v1::{EngineSecret, ModelAssignment},
    site::manager::v1::{ModelSecrets, UpstreamCredentials},
};
use std::{
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::anyhow;
use dotcore_catalog::{Catalog, OciArtifactPolicy};
use dotcore_domain::{
    SiteNodeId, clock::SystemClock, test_support::oci::digest_reference, timing::Timing,
};
use dotcore_proto::dotcore::{
    catalog::v1::{
        ModelParallelShape, OciPlatform, ParameterValue, ParameterValues, UpstreamModelBoundary,
        UpstreamModelDataEgressClass, UpstreamModelLocality, UpstreamModelTemplate,
        UpstreamWireProtocol, parameter_value::Value as EngineParameterValueKind,
    },
    deployment::v1::ExactPlacement,
    inference::v1::InferenceRoute,
    model::v1::{
        CreateUpstreamModelDeploymentRequest, CurrentModelDeployment,
        EstimateLocalModelResourcesResponse, ListModelProfileCompatibilityResponse,
        LocalModelDeploymentConfiguration, ModelDeploymentDeclaration, ModelDeploymentDesiredState,
        ModelDeploymentLifecycleTransition, ModelDeploymentSnapshot, ModelDeploymentStep,
        ModelWorkloadProcess, OpenAiCompatibleEndpointConfiguration,
        ResolvedLocalModelDeploymentSnapshot, UpstreamModelDeploymentSnapshot,
        UpstreamModelDesiredConfiguration, UpstreamModelInputCapabilities,
        model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
    },
    site::v1::{
        ExecutionTarget, ModelRuntimeBinding, SimulatedRuntimeAdapter, SimulatedRuntimeScenario,
        Site, execution_target, model_runtime_binding,
    },
};
use dotcore_runtime::{LoopbackEndpoint, ObservedWorkload, RuntimeBackendId, WorkloadId};
use dotcore_site::{
    node::{
        control::ManagerNodeControlCoordinator,
        target_inventory::{
            NodeAcceleratorObservation, RuntimePlatformObservation, StaticTargetCapabilitySource,
            TargetCapabilityInventory, TargetCapabilityReconciler, TargetCapabilitySource,
        },
    },
    persistence::SiteStorageError,
    repository::{ModelSiteSnapshot, SiteRepository, SiteRepositoryError},
    store::{FileCurrentState, InMemoryCurrentState},
    view::fencing::ManagerSession,
};
use tokio::sync::Notify;

use crate::model::deployment_state::loading_state;
use crate::model::lifecycle::ModelLifecycleError;
use crate::model::realizer::launch::{resolved_launch, selected_target, workload_launch};
use crate::model::realizer::{ModelRealizationInput, ModelRealizationResults};
use crate::model::repository::ModelDeclarationRepository;
use crate::model::{
    current_state::{
        CurrentStateError, CurrentStateMutation, CurrentStateRepository, CurrentStateSnapshot,
    },
    declaration_error::ModelDeclarationError,
    domain::ModelDeploymentExposureIntent,
    planner::{EstimateTarget, ModelPlanner, PlanningInputs},
    repository::SiteModelDeclarationRepository,
    sizing_scenario::SizingScenario,
};
use crate::{SecretGenerator, capacity::NodeWorkloads};

pub(super) fn test_target_capability_source() -> Arc<dyn TargetCapabilitySource> {
    let platform = dotcore_domain::ExecutionPlatform::linux_amd64();
    let inventory = TargetCapabilityReconciler::reconcile_now(
        [("target-one", "node-one")],
        [RuntimePlatformObservation::available(
            "target-one",
            platform,
        )],
        [NodeAcceleratorObservation::nvidia("node-one", "580.173.02")
            .with_device_memory("device-one", Some(34_190_917_632), None)
            .with_host_memory(68_719_476_736, 68_719_476_736)],
    );
    Arc::new(StaticTargetCapabilitySource::new(inventory))
}

/// A node-control coordinator no node has reported to, so every node-hosted deployment reads as
/// unavailable.
pub(super) fn test_node_status_source() -> ManagerNodeControlCoordinator {
    ManagerNodeControlCoordinator::on_system_clock(
        ManagerSession::generate().expect("manager session"),
    )
}

/// A projection of `desired` and `state` whose hosting nodes never reported.
pub(super) fn test_projection(
    desired: impl ModelDeclarationRepository + 'static,
    state: impl CurrentStateRepository + 'static,
) -> crate::model::owner::DeploymentProjection {
    crate::model::owner::DeploymentProjection::new(
        Arc::new(desired),
        Arc::new(state),
        test_node_status_source(),
    )
}

/// What this lane's deployments in `projection` hold of each node's memory, as the site's
/// workload source counts them on a site with no other lane.
pub(super) fn lane_workloads(
    projection: crate::model::owner::DeploymentProjection,
) -> Arc<dyn crate::capacity::workloads::SiteWorkloadSource> {
    Arc::new(LaneWorkloads(projection))
}

struct LaneWorkloads(crate::model::owner::DeploymentProjection);

impl crate::capacity::workloads::SiteWorkloadSource for LaneWorkloads {
    fn node_workloads(
        &self,
        inventory: Option<&TargetCapabilityInventory>,
    ) -> Result<NodeWorkloads, crate::capacity::workloads::SiteWorkloadsError> {
        let deployments = self
            .0
            .projected()
            .map_err(crate::capacity::workloads::SiteWorkloadsError::new)?;
        Ok(crate::model::compatibility::node_workloads(
            &deployments,
            inventory,
        ))
    }
}

/// A planner over the simulated-site fixture catalog.
pub(super) fn test_planner() -> crate::model::planner::ModelPlanner {
    crate::model::planner::ModelPlanner::new(Arc::new(
        crate::model::engine::test_support::fixture_engine_catalog(|declaration| declaration),
    ))
}

#[derive(Clone)]
pub(super) struct TestDesired {
    private: Arc<Mutex<std::collections::HashMap<String, ModelSecrets>>>,
    pub(super) state: Arc<Mutex<Site>>,
    failure: Arc<Mutex<Option<TestFailure>>>,
    pub(super) calls: Arc<Mutex<Vec<&'static str>>>,
    listener: Arc<Notify>,
    next_deployment_id: Arc<Mutex<Option<String>>>,
    reservations: Arc<Mutex<Vec<String>>>,
    unload_hook: Arc<Mutex<Option<TestHook>>>,
    /// Work run right after the next read of the declared deployments.
    declarations_read_hook: Arc<Mutex<Option<TestHook>>>,
    /// While set, reads fail as on a node that has not accepted a desired view.
    view_withheld: Arc<AtomicBool>,
}

/// Work a test runs once at a set point of a desired-state operation, standing in for a concurrent
/// writer.
type TestHook = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
pub(super) struct TestCurrent {
    pub(super) state: InMemoryCurrentState,
    failure: Arc<Mutex<Option<TestFailure>>>,
    pub(super) calls: Arc<Mutex<Vec<&'static str>>>,
    writes: Arc<Mutex<Vec<CurrentModelDeployment>>>,
}

#[derive(Clone, Copy)]
pub(super) enum TestFailure {
    Failed,

    OutcomeUncertain,
    Write,
    Rename,
    Sync,
    Current,
    CurrentUncertain,
}

impl TestFailure {
    fn is_outcome_uncertain(self) -> bool {
        matches!(
            self,
            Self::OutcomeUncertain | Self::Sync | Self::CurrentUncertain
        )
    }

    fn desired_error(self) -> ModelDeclarationError {
        match self {
            Self::Failed | Self::Write => SiteRepositoryError::Storage(SiteStorageError::Storage(
                anyhow!("injected desired write failure"),
            ))
            .into(),
            Self::OutcomeUncertain | Self::Sync => SiteRepositoryError::Storage(
                SiteStorageError::OutcomeUncertain(anyhow!("injected desired sync uncertainty")),
            )
            .into(),
            Self::Rename => SiteRepositoryError::Storage(SiteStorageError::Storage(anyhow!(
                "injected desired rename failure"
            )))
            .into(),
            Self::Current | Self::CurrentUncertain => {
                panic!("current-state fault used for desired mutation")
            }
        }
    }

    fn current_error(self) -> CurrentStateError {
        match self {
            Self::Failed | Self::Current => CurrentStateError::Unavailable,
            Self::OutcomeUncertain | Self::CurrentUncertain => CurrentStateError::Poisoned,
            Self::Write | Self::Rename | Self::Sync => {
                panic!("desired-state fault used for current-state mutation")
            }
        }
    }

    fn asserts(self, error: &ModelLifecycleError) -> bool {
        if self.is_outcome_uncertain() {
            matches!(error, ModelLifecycleError::OutcomeUncertain(_))
        } else {
            matches!(
                error,
                ModelLifecycleError::ModelRepository(_) | ModelLifecycleError::CurrentState(_)
            )
        }
    }
}

impl TestDesired {
    pub(super) fn store(&self, private: ModelSecrets) {
        self.private
            .lock()
            .unwrap()
            .insert(private.deployment_id.clone(), private);
    }
    pub(super) fn set_upstream(
        &self,
        d: &mut ModelDeploymentDeclaration,
        input: &UpstreamModelDesiredConfiguration,
    ) {
        let previous = self.private_values(d).unwrap();
        let (stored, private) = crate::model::repository::upstream_parts(
            &d.model_deployment_id,
            input,
            Some((d, &previous)),
        )
        .unwrap();
        d.upstream_desired_configuration = Some(stored);
        if let Some(private) = private {
            self.store(private)
        } else {
            self.private.lock().unwrap().remove(&d.model_deployment_id);
        }
    }
    pub(super) fn new(calls: Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self {
            private: Default::default(),
            state: Arc::new(Mutex::new(Site {
                site_id: "site-one".to_owned(),
                execution_targets: test_site().execution_targets,
                ..Default::default()
            })),
            failure: Arc::new(Mutex::new(None)),
            calls,
            listener: Arc::new(Notify::new()),
            next_deployment_id: Arc::new(Mutex::new(None)),
            reservations: Arc::new(Mutex::new(Vec::new())),
            unload_hook: Arc::new(Mutex::new(None)),
            declarations_read_hook: Arc::new(Mutex::new(None)),
            view_withheld: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn fail_next(&self, failure: TestFailure) {
        *self.failure.lock().expect("failure") = Some(failure);
    }

    /// Makes reads fail as on a node without an accepted desired view until `withheld` is cleared.
    pub(super) fn withhold_view(&self, withheld: bool) {
        self.view_withheld.store(withheld, Ordering::SeqCst);
    }

    /// Runs `hook` inside the next desired unload, before the unload applies.
    pub(super) fn before_next_unload(&self, hook: impl FnOnce() + Send + 'static) {
        *self.unload_hook.lock().expect("unload hook") = Some(Box::new(hook));
    }

    /// Runs `hook` right after the next read of the declared deployments, as a concurrent writer
    /// would between that read and the reads that follow.
    pub(super) fn after_next_declarations_read(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .declarations_read_hook
            .lock()
            .expect("declarations read hook") = Some(Box::new(hook));
    }

    pub(super) fn persist_present(&self, model_id: &str) {
        self.state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(test_desired_deployment(
                model_id,
                ModelDeploymentDesiredState::Present,
            ));
    }

    /// Declares one deployment as given.
    pub(super) fn persist(&self, deployment: ModelDeploymentDeclaration) {
        self.state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(deployment);
    }

    pub(super) fn listener(&self) -> Arc<Notify> {
        Arc::clone(&self.listener)
    }

    /// Applies a lifecycle transition as the site repository does, with a new lifecycle
    /// generation, the transition, and the desired state, then wakes the realizer reading this
    /// input as an installed view carrying the change does.
    pub(super) fn transition(
        &self,
        deployment_id: &str,
        desired_state: ModelDeploymentDesiredState,
    ) -> ModelDeploymentDeclaration {
        let mut site = self.state.lock().expect("desired state");
        let deployment = site
            .model_deployments
            .iter_mut()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .expect("declared deployment");
        deployment.lifecycle_generation += 1;
        deployment.lifecycle_transition = match desired_state {
            ModelDeploymentDesiredState::Paused => ModelDeploymentLifecycleTransition::Pause,
            ModelDeploymentDesiredState::Teardown => ModelDeploymentLifecycleTransition::Teardown,
            _ => ModelDeploymentLifecycleTransition::Resume,
        } as i32;
        deployment.desired_state = desired_state as i32;
        let transitioned = deployment.clone();
        drop(site);
        self.listener.notify_one();
        transitioned
    }

    pub(super) fn set_next_deployment_id(&self, deployment_id: String) {
        *self.next_deployment_id.lock().expect("next deployment ID") = Some(deployment_id);
    }

    /// The names of every deployment ID reserved so far, in order.
    pub(super) fn reservations(&self) -> Vec<String> {
        self.reservations.lock().expect("reservations").clone()
    }

    /// Declares a present fixture deployment of `model_id` on `placement`, under the next
    /// deployment ID when one is set, as an accepted local creation.
    pub(super) fn declare_local(
        &self,
        model_id: &str,
        placement: &ExactPlacement,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let failure = self.operation("desired load")?;
        let mut deployment =
            test_desired_deployment(model_id, ModelDeploymentDesiredState::Present);
        deployment.placement = Some(placement.clone());
        let engine = deployment
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.source.as_mut())
            .and_then(|source| match source {
                ModelDeploymentSnapshotSource::Local(local) => local.engine_artifact.as_mut(),
                ModelDeploymentSnapshotSource::Upstream(_) => None,
            })
            .expect("test engine artifact");
        if let Some(deployment_id) = self
            .next_deployment_id
            .lock()
            .expect("next deployment ID")
            .take()
        {
            deployment.model_deployment_id = deployment_id.clone();
            set_test_oci_reference(engine, &deployment_id);
        }
        self.state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(deployment.clone());
        match failure {
            Some(failure) => Err(failure.desired_error()),
            None => Ok(deployment),
        }
    }

    fn operation(&self, call: &'static str) -> Result<Option<TestFailure>, ModelDeclarationError> {
        self.calls.lock().expect("calls").push(call);
        match self.failure.lock().expect("failure").take() {
            Some(failure @ (TestFailure::Failed | TestFailure::OutcomeUncertain)) => {
                Err(failure.desired_error())
            }
            failure => Ok(failure),
        }
    }
}

impl ModelRealizationInput for TestDesired {
    fn assignment(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<ModelAssignment, SiteRepositoryError> {
        let private = self.private_values(declaration)?;
        Ok(ModelAssignment {
            declaration: Some(declaration.clone()),
            launch_inputs: private.launch_inputs,
            redaction: private.parameters,
        })
    }
    fn declaration_snapshot(&self) -> Result<ModelSiteSnapshot, SiteRepositoryError> {
        if self.view_withheld.load(Ordering::SeqCst) {
            return Err(SiteRepositoryError::NoAcceptedView);
        }
        let state = self.state.lock().expect("desired state");
        Ok(ModelSiteSnapshot {
            site_id: state.site_id.clone(),
            execution_targets: state.execution_targets.clone(),
            deployments: state.model_deployments.clone(),
        })
    }

    fn model_deployments(&self) -> Result<Vec<ModelDeploymentDeclaration>, SiteRepositoryError> {
        let declared = self
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .clone();
        if let Some(hook) = self
            .declarations_read_hook
            .lock()
            .expect("declarations read hook")
            .take()
        {
            hook();
        }
        Ok(declared)
    }

    fn register_change_listener(&self) -> Arc<Notify> {
        self.listener()
    }
}

impl ModelRealizationResults for TestDesired {
    fn confirm_cleanup(
        &self,
        deployment: &ModelDeploymentDeclaration,
        _realization_generation: Option<u64>,
    ) -> Result<(), ModelLifecycleError> {
        self.finalize_teardown(deployment)
            .map_err(ModelLifecycleError::from_declaration)
    }
}

impl ModelDeclarationRepository for TestDesired {
    fn private_values(
        &self,
        d: &ModelDeploymentDeclaration,
    ) -> Result<ModelSecrets, SiteRepositoryError> {
        if let Some(private) = self.private.lock().unwrap().get(&d.model_deployment_id) {
            return Ok(private.clone());
        }
        let Some(config) = d
            .upstream_desired_configuration
            .as_ref()
            .filter(|c| c.has_api_key)
        else {
            return Ok(ModelSecrets::default());
        };
        let shared = config.endpoint.as_ref().is_some_and(|e| e.shared);
        Ok(ModelSecrets {
            deployment_id: d.model_deployment_id.clone(),
            upstream: Some(UpstreamCredentials {
                revision: config.credential_revision.clone(),
                api_key: Some(
                    if shared {
                        "share-1.token-secret"
                    } else {
                        "test-key"
                    }
                    .into(),
                ),
                tailcat_address: shared.then(|| "tailcat-address-secret".to_owned()),
            }),
            ..Default::default()
        })
    }
    fn inference_routes(&self) -> Result<Vec<InferenceRoute>, ModelDeclarationError> {
        Ok(self
            .state
            .lock()
            .expect("desired state")
            .inference_routes
            .clone())
    }

    fn with_declared_deployment_ids(
        &self,
        read: &mut crate::model::repository::DeclaredDeploymentIds<'_>,
    ) -> Result<(), ModelLifecycleError> {
        let state = self.state.lock().expect("desired state");
        read(
            &state
                .model_deployments
                .iter()
                .map(|deployment| deployment.model_deployment_id.clone())
                .collect(),
        )
    }

    fn reserve_deployment_id(&self, names: &[&str]) -> Result<String, ModelDeclarationError> {
        let name = names.first().copied().unwrap_or_default().to_owned();
        self.reservations.lock().expect("reservations").push(name);
        Ok("deployment".to_owned())
    }

    /// Declares the fixture deployment of the resolved model in place of `snapshot`, so owner tests
    /// launch the test engine whatever the catalog resolved.
    fn accept_local(
        &self,
        _deployment_id: String,
        placement: &ExactPlacement,
        snapshot: (ResolvedLocalModelDeploymentSnapshot, ModelSecrets),
        _exposure: &crate::model::domain::ModelDeploymentExposureIntent,
        _name: Option<&str>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let d = self.declare_local(&snapshot.0.model_id, placement)?;
        let mut private = snapshot.1;
        private.deployment_id = d.model_deployment_id.clone();
        self.store(private);
        Ok(d)
    }

    /// Declares the upstream deployment as given; exposure and name are not kept.
    fn accept_upstream(
        &self,
        deployment_id: String,
        snapshot: ModelDeploymentSnapshot,
        configuration: Option<&UpstreamModelDesiredConfiguration>,
        _exposure: &crate::model::domain::ModelDeploymentExposureIntent,
        _name: Option<&str>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let mut deployment = ModelDeploymentDeclaration {
            model_deployment_id: deployment_id,
            snapshot: Some(snapshot),
            desired_state: ModelDeploymentDesiredState::Present as i32,
            upstream_desired_configuration: None,
            lifecycle_generation: 1,
            ..Default::default()
        };
        if let Some(configuration) = configuration {
            self.set_upstream(&mut deployment, configuration);
        }
        self.state
            .lock()
            .unwrap()
            .model_deployments
            .push(deployment.clone());
        Ok(deployment)
    }

    fn update_metadata(
        &self,
        deployment_id: &str,
        patch: &dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let failure = self.operation("desired metadata")?;
        let mut state = self.state.lock().expect("desired state");
        let deployment = state
            .model_deployments
            .iter_mut()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .ok_or_else(|| ModelDeclarationError::DeploymentNotFound(deployment_id.to_owned()))?;
        deployment.model_deployment_name = patch.display_name().to_owned();
        let deployment = deployment.clone();
        match failure {
            Some(failure) => Err(failure.desired_error()),
            None => Ok(deployment),
        }
    }

    fn update_upstream_model(
        &self,
        deployment_id: &str,
        replacement: &UpstreamModelDesiredConfiguration,
        _confirmed_open_routes: &std::collections::HashMap<String, u64>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let failure = self.operation("desired update")?;
        let mut state = self.state.lock().expect("desired state");
        let deployment = state
            .model_deployments
            .iter_mut()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .ok_or_else(|| ModelDeclarationError::DeploymentNotFound(deployment_id.to_owned()))?;
        self.set_upstream(deployment, replacement);
        let deployment = deployment.clone();
        match failure {
            Some(failure) => Err(failure.desired_error()),
            None => Ok(deployment),
        }
    }

    fn unload_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let failure = self.operation("desired unload")?;
        if let Some(hook) = self.unload_hook.lock().expect("unload hook").take() {
            hook();
        }
        let mut state = self.state.lock().expect("desired state");
        let deployment = state
            .model_deployments
            .iter_mut()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .ok_or_else(|| ModelDeclarationError::DeploymentNotFound(deployment_id.to_owned()))?;
        deployment.desired_state = ModelDeploymentDesiredState::Teardown as i32;
        let deployment = deployment.clone();
        match failure {
            Some(failure) => Err(failure.desired_error()),
            None => Ok(deployment),
        }
    }

    fn pause_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let failure = self.operation("desired pause")?;
        let mut state = self.state.lock().expect("desired state");
        let deployment = state
            .model_deployments
            .iter_mut()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .ok_or_else(|| ModelDeclarationError::DeploymentNotFound(deployment_id.to_owned()))?;
        let desired = ModelDeploymentDesiredState::try_from(deployment.desired_state)
            .map_err(|_| ModelDeclarationError::InvalidState("invalid desired state"))?;
        if desired != ModelDeploymentDesiredState::Present
            && desired != ModelDeploymentDesiredState::Paused
        {
            return Err(ModelDeclarationError::InvalidTransition {
                deployment_id: deployment_id.to_owned(),
                operation: "pause",
            });
        }
        deployment.desired_state = ModelDeploymentDesiredState::Paused as i32;
        let deployment = deployment.clone();
        match failure {
            Some(failure) => Err(failure.desired_error()),
            None => Ok(deployment),
        }
    }

    fn resume_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let failure = self.operation("desired resume")?;
        let mut state = self.state.lock().expect("desired state");
        let deployment = state
            .model_deployments
            .iter_mut()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .ok_or_else(|| ModelDeclarationError::DeploymentNotFound(deployment_id.to_owned()))?;
        let desired = ModelDeploymentDesiredState::try_from(deployment.desired_state)
            .map_err(|_| ModelDeclarationError::InvalidState("invalid desired state"))?;
        if desired != ModelDeploymentDesiredState::Paused
            && desired != ModelDeploymentDesiredState::Present
        {
            return Err(ModelDeclarationError::InvalidTransition {
                deployment_id: deployment_id.to_owned(),
                operation: "resume",
            });
        }
        deployment.desired_state = ModelDeploymentDesiredState::Present as i32;
        let deployment = deployment.clone();
        match failure {
            Some(failure) => Err(failure.desired_error()),
            None => Ok(deployment),
        }
    }

    fn finalize_teardown(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<(), ModelDeclarationError> {
        let failure = self.operation("desired remove")?;
        let mut state = self.state.lock().expect("desired state");
        let Some(index) = state.model_deployments.iter().position(|deployment| {
            deployment.model_deployment_id == declaration.model_deployment_id
        }) else {
            return Ok(());
        };
        let retained = &state.model_deployments[index];
        if retained.lifecycle_generation != declaration.lifecycle_generation
            || retained.desired_state != ModelDeploymentDesiredState::Teardown as i32
            || retained.placement != declaration.placement
        {
            return Err(ModelDeclarationError::TeardownMismatch(
                declaration.model_deployment_id.clone(),
            ));
        }
        state.model_deployments.remove(index);
        match failure {
            Some(failure) => Err(failure.desired_error()),
            None => Ok(()),
        }
    }
}

impl TestCurrent {
    pub(super) fn new(calls: Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self {
            state: InMemoryCurrentState::new("site-one").expect("current state"),
            failure: Arc::new(Mutex::new(None)),
            calls,
            writes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// The current start step each committed write left on a deployment's record, with
    /// consecutive repeats collapsed; `None` is a record without steps. Every reported list must
    /// be the fixed list of model start steps.
    pub(super) fn start_step_history(&self, deployment_id: &str) -> Vec<Option<u32>> {
        let mut history = Vec::new();
        for record in self.writes.lock().expect("writes").iter() {
            if record.model_deployment_id != deployment_id {
                continue;
            }
            let steps = record.state.as_ref().and_then(|state| state.steps.as_ref());
            if let Some(steps) = steps {
                assert_eq!(
                    steps.steps,
                    expected_start_steps(),
                    "start steps of {deployment_id}"
                );
            }
            let current = steps.map(|steps| steps.current);
            if history.last() != Some(&current) {
                history.push(current);
            }
        }
        history
    }

    /// Keeps the stored copy of each written record, as the store normalized it.
    fn record_writes(&self, deployment_ids: impl IntoIterator<Item = String>) {
        let snapshot = self.state.snapshot().expect("written current state");
        let mut writes = self.writes.lock().expect("writes");
        for deployment_id in deployment_ids {
            if let Some(record) = snapshot
                .model_deployments
                .iter()
                .find(|record| record.model_deployment_id == deployment_id)
            {
                writes.push(record.clone());
            }
        }
    }

    pub(super) fn fail_next(&self, failure: TestFailure) {
        *self.failure.lock().expect("failure") = Some(failure);
    }

    fn operation(&self, call: &'static str) -> Result<(), CurrentStateError> {
        self.calls.lock().expect("calls").push(call);
        match self.failure.lock().expect("failure").take() {
            Some(failure) => Err(failure.current_error()),
            None => Ok(()),
        }
    }
}

impl CurrentStateRepository for TestCurrent {
    fn snapshot(&self) -> Result<CurrentStateSnapshot, CurrentStateError> {
        self.state.snapshot()
    }

    fn prepare(
        &self,
        deployments: Vec<CurrentModelDeployment>,
        expected_storage_revision: u64,
    ) -> Result<CurrentStateMutation, CurrentStateError> {
        self.operation("current prepare")?;
        let deployment_ids = deployments
            .iter()
            .map(|deployment| deployment.model_deployment_id.clone())
            .collect::<Vec<_>>();
        let mutation = self.state.prepare(deployments, expected_storage_revision)?;
        self.record_writes(deployment_ids);
        Ok(mutation)
    }

    fn upsert(
        &self,
        deployment: CurrentModelDeployment,
        expected_record_revision: Option<u64>,
    ) -> Result<CurrentStateMutation, CurrentStateError> {
        self.operation("current upsert")?;
        let deployment_id = deployment.model_deployment_id.clone();
        let mutation = self.state.upsert(deployment, expected_record_revision)?;
        self.record_writes([deployment_id]);
        Ok(mutation)
    }

    fn remove(
        &self,
        deployment_id: &str,
        expected_record_revision: u64,
    ) -> Result<CurrentStateMutation, CurrentStateError> {
        self.operation("current remove")?;
        self.state.remove(deployment_id, expected_record_revision)
    }
}

pub(super) fn test_site() -> Site {
    Site {
        site_id: "site-one".to_owned(),
        deployment_identity_allocator: Some(
            dotcore_proto::dotcore::site::v1::DeploymentIdentityAllocator {
                suffix_key: "0123456789abcdef".to_owned(),
                next_sequence: 1,
            },
        ),
        execution_targets: vec![ExecutionTarget {
            execution_target_id: "target-one".to_owned(),
            display_name: "target-one".to_owned(),
            site_node_id: SiteNodeId::for_test("node-one").to_string(),
            accelerator_device_ids: vec!["device-one".to_owned()],
            runtime_binding: Some(execution_target::RuntimeBinding::ModelRuntime(
                ModelRuntimeBinding {
                    adapter: Some(model_runtime_binding::Adapter::SimulatedRuntime(
                        SimulatedRuntimeAdapter {
                            default_scenario: Some(SimulatedRuntimeScenario::default()),
                            deployment_scenarios: Vec::new(),
                        },
                    )),
                },
            )),
            platform: Some(OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "amd64".to_owned(),
                variant: None,
            }),
        }],
        ..Default::default()
    }
}

pub(super) fn test_placement() -> ExactPlacement {
    ExactPlacement {
        site_node_id: "node-one".to_owned(),
        execution_target_id: "target-one".to_owned(),
    }
}

pub(super) fn test_desired_deployment(
    model_id: &str,
    desired_state: ModelDeploymentDesiredState,
) -> ModelDeploymentDeclaration {
    ModelDeploymentDeclaration {
        model_deployment_id: "deployment".to_owned(),
        model_deployment_name: "Model".to_owned(),
        placement: Some(ExactPlacement {
            site_node_id: "node-one".to_owned(),
            execution_target_id: "target-one".to_owned(),
        }),
        requested_parallel_shape: ModelParallelShape::One as i32,
        snapshot: Some({
            let mut snapshot = valid_snapshot();
            match snapshot.source.as_mut() {
                Some(ModelDeploymentSnapshotSource::Local(model)) => {
                    model.model_id = model_id.to_owned();
                    let Some(plan) = model.desired_launch_plan.as_mut() else {
                        panic!("test snapshot has a desired launch plan")
                    };
                    let Some(argument) = plan.arguments.get_mut(4) else {
                        panic!("test desired launch plan has an alias value")
                    };
                    argument.value = Some(
                        dotcore_proto::dotcore::model::v1::portable_model_launch_argument_token::Value::Literal(
                            model_id.to_owned(),
                        ),
                    );
                }
                Some(ModelDeploymentSnapshotSource::Upstream(_)) | None => {
                    panic!("test snapshot has a local model")
                }
            }
            snapshot
        }),
        desired_state: desired_state as i32,
        upstream_desired_configuration: None,
        lifecycle_generation: 1,
        lifecycle_transition: match desired_state {
            ModelDeploymentDesiredState::Present => {
                dotcore_proto::dotcore::model::v1::ModelDeploymentLifecycleTransition::Create
            }
            ModelDeploymentDesiredState::Paused => {
                dotcore_proto::dotcore::model::v1::ModelDeploymentLifecycleTransition::Pause
            }
            ModelDeploymentDesiredState::Teardown => {
                dotcore_proto::dotcore::model::v1::ModelDeploymentLifecycleTransition::Teardown
            }
            ModelDeploymentDesiredState::Unspecified => {
                dotcore_proto::dotcore::model::v1::ModelDeploymentLifecycleTransition::Unspecified
            }
        } as i32,
        lifecycle_recovery_required: false,
        node_resolved_launch_identities: Vec::new(),
    }
}

/// Returns a present deployment of the in-code ninfer fixture serving `model_id`.
pub(super) fn test_ninfer_desired_deployment(model_id: &str) -> ModelDeploymentDeclaration {
    ModelDeploymentDeclaration {
        snapshot: Some(crate::model::engine::test_support::ninfer::local_model_snapshot(model_id)),
        ..test_desired_deployment(model_id, ModelDeploymentDesiredState::Present)
    }
}

/// Returns a present deployment of the in-code Strata fixture serving `model_id`.
pub(super) fn test_strata_desired_deployment(model_id: &str) -> ModelDeploymentDeclaration {
    ModelDeploymentDeclaration {
        snapshot: Some(crate::model::engine::test_support::strata::local_model_snapshot(model_id)),
        ..test_desired_deployment(model_id, ModelDeploymentDesiredState::Present)
    }
}

/// Returns a present deployment of the in-code Strata fixture whose engine declares a secret API
/// key, retained as `api_key`.
pub(super) fn test_strata_desired_deployment_with_api_key(
    model_id: &str,
    api_key: &str,
) -> (ModelDeploymentDeclaration, ModelSecrets) {
    let deployment = ModelDeploymentDeclaration {
        snapshot: Some(
            crate::model::engine::test_support::strata::local_model_snapshot_with_api_key(model_id),
        ),
        ..test_desired_deployment(model_id, ModelDeploymentDesiredState::Present)
    };
    let private = ModelSecrets {
        deployment_id: deployment.model_deployment_id.clone(),
        parameters: vec![EngineSecret {
            parameter_id: crate::model::engine::test_support::strata::API_KEY_PARAMETER_ID.into(),
            value: api_key.into(),
        }],
        ..Default::default()
    };
    (deployment, private)
}

pub(crate) fn valid_upstream_desired_deployment() -> ModelDeploymentDeclaration {
    ModelDeploymentDeclaration {
        model_deployment_id: "upstream-deployment".to_owned(),
        snapshot: Some(ModelDeploymentSnapshot {
            source: Some(ModelDeploymentSnapshotSource::Upstream(
                UpstreamModelDeploymentSnapshot {
                    upstream_model_template: Some(UpstreamModelTemplate {
                        upstream_model_template_id: "openai-compatible".to_owned(),
                        display_name: "OpenAI-compatible".to_owned(),
                        wire_protocol: UpstreamWireProtocol::OpenaiCompatible as i32,
                    }),
                },
            )),
        }),
        desired_state: ModelDeploymentDesiredState::Present as i32,
        upstream_desired_configuration: Some(
            dotcore_proto::dotcore::model::v1::StoredUpstreamConfiguration {
                upstream_model_id: "gpt-4o".to_owned(),
                has_api_key: true,
                credential_revision: "a".repeat(32),
                input_capabilities: Some(UpstreamModelInputCapabilities {
                    supports_text: true,
                    supports_image: false,
                }),
                endpoint: Some(dotcore_proto::dotcore::model::v1::StoredUpstreamEndpoint {
                    base_url: "https://upstream.test/v1".to_owned(),
                    allow_insecure_http: false,
                    shared: false,
                }),
                boundary: Some(UpstreamModelBoundary {
                    locality: UpstreamModelLocality::PublicExternal as i32,
                    trust_domain: "upstream.test".to_owned(),
                    data_egress_class: UpstreamModelDataEgressClass::PublicInternet as i32,
                }),
            },
        ),
        ..Default::default()
    }
}

pub(super) fn expected_identity(
    site: &Site,
    desired: &ModelDeploymentDeclaration,
    backend_id: &str,
) -> ObservedWorkload {
    let resolved = resolved_launch(desired).expect("resolved test model");
    let artifacts = dotcore_artifact::ModelArtifactCache::new("/test-cache".into())
        .expect("test cache")
        .expected_paths(&resolved.artifacts)
        .expect("test artifact paths");
    let launch = workload_launch(
        desired,
        selected_target(site, desired).expect("test execution target"),
        &artifacts,
    )
    .expect("test launch");
    let generation = launch.correlation.reconcile_generation;
    ObservedWorkload {
        workload_id: WorkloadId("test-workload".to_owned()),
        correlation: launch.correlation,
        backend_id: RuntimeBackendId(backend_id.to_owned()),
        loopback_endpoints: Vec::new(),
        services: vec![dotcore_runtime::WorkloadServiceBinding::native(
            "test-workload",
            "http",
            generation,
        )],
        host_process: None,
    }
}

pub(super) fn test_engine_integrations() -> Arc<crate::model::engine::EngineIntegrationRegistry> {
    Arc::new(
        crate::model::engine::EngineIntegrationRegistry::with_native_provider_and_transports(
            Arc::new(crate::inference::simulated::SimulatedNativeProvider::new(
                Timing::test().simulated,
                Arc::new(SystemClock),
            )),
            crate::model::engine::EngineTransportFactories::local_engines(),
        ),
    )
}

pub(super) fn test_engine_binding(
    deployment: &ModelDeploymentDeclaration,
    workload: &ObservedWorkload,
) -> crate::inference::EngineBinding {
    let resolved = crate::model::engine::resolved_launch::ResolvedModelLaunch::from_snapshot(
        deployment.snapshot.as_ref().expect("deployment snapshot"),
    )
    .expect("resolved launch");
    let service = crate::model::engine::http_service(workload).expect("http service binding");
    test_engine_integrations()
        .bind_workload(&resolved.snapshot, &deployment.model_deployment_id, service)
        .expect("engine binding")
}

pub(crate) fn test_engine_binding_for_values(
    deployment_id: &str,
    realization_id: &str,
    model_id: &str,
    reconcile_generation: u64,
    endpoint: Option<LoopbackEndpoint>,
) -> crate::inference::EngineBinding {
    let service = match endpoint {
        Some(endpoint) => dotcore_runtime::WorkloadServiceBinding::loopback(
            realization_id,
            "http",
            reconcile_generation,
            endpoint,
        ),
        None => dotcore_runtime::WorkloadServiceBinding::native(
            realization_id,
            "http",
            reconcile_generation,
        ),
    };
    let mut snapshot = valid_snapshot();
    let source = snapshot.source.as_mut().expect("snapshot source");
    match source {
        dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source::Local(local) => {
            local.model_id = model_id.to_owned();
            local
                .desired_launch_plan
                .as_mut()
                .expect("launch plan")
                .arguments[4]
                .value = Some(
                dotcore_proto::dotcore::model::v1::portable_model_launch_argument_token::Value::Literal(
                    model_id.to_owned(),
                ),
            );
        }
        _ => panic!("local snapshot"),
    }
    let resolved =
        crate::model::engine::resolved_launch::ResolvedModelLaunch::from_snapshot(&snapshot)
            .expect("resolved launch");
    test_engine_integrations()
        .bind_workload(&resolved.snapshot, deployment_id, &service)
        .expect("engine binding")
}

/// The steps every model start reports, in order.
pub(super) fn expected_start_steps() -> Vec<i32> {
    [
        ModelDeploymentStep::CheckingArtifacts,
        ModelDeploymentStep::DownloadingArtifacts,
        ModelDeploymentStep::PreparingEngine,
        ModelDeploymentStep::Starting,
        ModelDeploymentStep::LoadingModel,
    ]
    .map(|step| step as i32)
    .to_vec()
}

pub(super) fn current_deployment(id: &str) -> CurrentModelDeployment {
    CurrentModelDeployment {
        model_deployment_id: id.to_owned(),
        reconciled_lifecycle_generation: None,
        record_revision: 0,
        recovery_barrier: None,
        state: Some(loading_state()),
        workload_process: ModelWorkloadProcess::Unspecified as i32,
    }
}

pub(super) fn assert_result(
    failure: TestFailure,
    result: Result<impl std::fmt::Debug, ModelLifecycleError>,
) {
    assert!(result.is_err_and(|error| failure.asserts(&error)));
}

/// Gives one deployment its own digest-pinned engine image and matching launch identity.
pub(super) fn set_test_oci_reference(
    engine: &mut dotcore_proto::dotcore::model::v1::ResolvedEngineArtifact,
    deployment_id: &str,
) {
    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let artifact = engine.artifact.as_mut().expect("Engine artifact");
    artifact.kind = Some(
        dotcore_proto::dotcore::catalog::v1::engine_artifact::Kind::Oci(digest_reference(
            Some("registry.dotcore.test"),
            deployment_id,
            DIGEST,
        )),
    );
    engine.launch_identity = format!("registry.dotcore.test/{deployment_id}@sha256:{DIGEST}");
}

/// A site's model declaration repository beside a planner, creating and planning as the owner
/// does: every read plans on the site as it is now. Creations, previews and untargeted reads see
/// the target capabilities the fixture holds; other reads name their own.
pub(super) struct PlanningFixture {
    pub(super) repository: SiteModelDeclarationRepository,
    pub(super) planner: ModelPlanner,
    inventory: TargetCapabilityInventory,
    secrets: Arc<dyn SecretGenerator>,
}

/// The target a fixture's resource estimate is evaluated on: its placement, the target
/// observations that select its hardware class and build its memory pools, and what the site's
/// deployments hold of each node's memory.
#[derive(Clone, Copy)]
pub(super) struct ObservedTarget<'a> {
    pub(super) placement: &'a ExactPlacement,
    pub(super) inventory: &'a TargetCapabilityInventory,
    pub(super) workloads: &'a NodeWorkloads,
}

impl PlanningFixture {
    /// A fixture over `site` reserving lifecycle generations in `lifecycle`, planning on `catalog`
    /// and the target capabilities of `inventory`, and generating secrets with `secrets`.
    pub(super) fn new(
        site: SiteRepository,
        catalog: Arc<Catalog>,
        inventory: TargetCapabilityInventory,
        lifecycle: FileCurrentState,
        secrets: Arc<dyn SecretGenerator>,
    ) -> Self {
        Self {
            repository: SiteModelDeclarationRepository::new(site, lifecycle),
            planner: ModelPlanner::new(catalog),
            inventory,
            secrets,
        }
    }

    /// Creates a local deployment as the owner does: gather the planning inputs beside
    /// `workloads`, reserve its ID, resolve it and accept it.
    #[expect(
        clippy::too_many_arguments,
        reason = "a creation names the selection, its placement, exposure and name, and the memory in use"
    )]
    pub(super) fn create(
        &self,
        model_id: &str,
        profile_id: &str,
        placement: &ExactPlacement,
        configuration: &LocalModelDeploymentConfiguration,
        exposure: &ModelDeploymentExposureIntent,
        name: Option<&str>,
        workloads: &NodeWorkloads,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let inputs = self.inputs(Some(self.inventory.clone()), workloads)?;
        let deployment_id = self.repository.reserve_deployment_id(&[model_id])?;
        let snapshot = self.planner.resolve_creation(
            &inputs,
            model_id,
            profile_id,
            placement,
            configuration,
            self.secrets.as_ref(),
        )?;
        self.repository
            .accept_local(deployment_id, placement, snapshot, exposure, name)
    }

    /// Creates an upstream deployment as the owner does: resolve its template, reserve its ID
    /// and accept it.
    pub(super) fn create_upstream(
        &self,
        request: &CreateUpstreamModelDeploymentRequest,
        exposure: &ModelDeploymentExposureIntent,
        name: Option<&str>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let snapshot = self
            .planner
            .upstream_snapshot(&request.upstream_model_template_id)?;
        let configuration = request.desired_configuration.as_ref();
        let upstream_model_id =
            configuration.map_or("", |configuration| configuration.upstream_model_id.as_str());
        let deployment_id = self
            .repository
            .reserve_deployment_id(&[upstream_model_id, &request.upstream_model_template_id])?;
        self.repository
            .accept_upstream(deployment_id, snapshot, configuration, exposure, name)
    }

    /// Previews a local deployment beside `workloads`.
    pub(super) fn preview(
        &self,
        model_id: &str,
        profile_id: &str,
        placement: &ExactPlacement,
        configuration: &LocalModelDeploymentConfiguration,
        workloads: &NodeWorkloads,
    ) -> Result<ResolvedLocalModelDeploymentSnapshot, ModelDeclarationError> {
        let inputs = self.inputs(Some(self.inventory.clone()), workloads)?;
        self.planner
            .preview(&inputs, model_id, profile_id, placement, configuration)
    }

    /// Estimates a local selection on `target`, or on every class without one.
    pub(super) fn estimate(
        &self,
        model_id: &str,
        profile_id: &str,
        supplied: &LocalModelDeploymentConfiguration,
        target: Option<ObservedTarget<'_>>,
    ) -> Result<EstimateLocalModelResourcesResponse, ModelDeclarationError> {
        let Some(target) = target else {
            return self.planner.estimate(model_id, profile_id, supplied, None);
        };
        let inputs = self.inputs(Some(target.inventory.clone()), target.workloads)?;
        self.planner.estimate(
            model_id,
            profile_id,
            supplied,
            Some(EstimateTarget {
                placement: target.placement,
                inputs: &inputs,
            }),
        )
    }

    /// Evaluates profile compatibility against `inventory` beside `workloads`.
    pub(super) fn profile_compatibility(
        &self,
        model_id: Option<&str>,
        target: Option<&ExactPlacement>,
        scenario: Option<&SizingScenario>,
        inventory: Option<&TargetCapabilityInventory>,
        workloads: &NodeWorkloads,
    ) -> Result<ListModelProfileCompatibilityResponse, ModelDeclarationError> {
        let inputs = self.inputs(inventory.cloned(), workloads)?;
        self.planner
            .profile_compatibility(&inputs, model_id, target, scenario)
    }

    /// The planning inputs of one read: the site now, beside the target observations and what
    /// `workloads` hold of each node's memory.
    fn inputs(
        &self,
        inventory: Option<TargetCapabilityInventory>,
        workloads: &NodeWorkloads,
    ) -> Result<PlanningInputs, ModelDeclarationError> {
        Ok(PlanningInputs {
            site: self.repository.snapshot()?,
            inventory,
            deployments: Vec::new(),
            workloads: workloads.clone(),
        })
    }
}

/// The owner current state beside the site file at `site_path`, opened as a site start opens it.
pub(super) fn owner_state(site_path: &Path) -> FileCurrentState {
    FileCurrentState::open_at_startup(site_path, &crate::test_support::site_declaration_rules())
        .expect("owner current state")
}

pub(super) fn upstream_request(host: &str) -> CreateUpstreamModelDeploymentRequest {
    CreateUpstreamModelDeploymentRequest {
        upstream_model_template_id: "openai-compatible".to_owned(),
        desired_configuration: Some(UpstreamModelDesiredConfiguration {
            upstream_model_id: "shared-provider-model".to_owned(),
            api_key: "test-key".to_owned(),
            input_capabilities: Some(UpstreamModelInputCapabilities {
                supports_text: true,
                supports_image: false,
            }),
            endpoint: Some(OpenAiCompatibleEndpointConfiguration {
                base_url: format!("https://{host}/v1"),
                allow_insecure_http: false,
                tailcat_address: String::new(),
            }),
            boundary: Some(UpstreamModelBoundary {
                locality: UpstreamModelLocality::PublicExternal as i32,
                trust_domain: host.to_owned(),
                data_egress_class: UpstreamModelDataEgressClass::PublicInternet as i32,
            }),
        }),
    }
}

/// Engine parameter values for a llama.cpp deployment: the total context, the prompt cache and
/// the parallel requests that sizing never derives.
pub(super) fn engine_values(total_context: u64) -> ParameterValues {
    unsigned_values(&[
        ("total-context", total_context),
        ("prompt-cache-memory-mib", 0),
        ("parallel-requests", 4),
    ])
}

pub(super) fn unsigned_values(values: &[(&str, u64)]) -> ParameterValues {
    ParameterValues {
        values: values
            .iter()
            .copied()
            .map(|(parameter_id, value)| ParameterValue {
                parameter_id: parameter_id.to_owned(),
                value: Some(EngineParameterValueKind::UnsignedInteger(value)),
            })
            .collect(),
    }
}

pub(super) fn fixture_target_capabilities() -> TargetCapabilityInventory {
    crate::model::engine::test_support::execution_target_capabilities(
        dotcore_domain::ExecutionPlatform::linux_amd64(),
    )
    .1
}

/// The simulated-site fixture catalog plus the OpenAI-compatible upstream template, for tests
/// that admit both local and upstream deployments.
pub(super) fn fixture_catalog_with_upstream_template() -> Catalog {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site/catalog");
    let root = tempfile::tempdir().expect("catalog root");
    for directory in ["engine-lines", "engines", "hardware-classes", "models"] {
        let target = root.path().join(directory);
        fs::create_dir_all(&target).expect("catalog directory");
        for entry in fs::read_dir(fixture.join(directory)).expect("fixture directory") {
            let entry = entry.expect("fixture entry");
            fs::copy(entry.path(), target.join(entry.file_name())).expect("fixture file");
        }
    }
    let template = dotcore_catalog::test_support::openai_compatible_template();
    fs::create_dir_all(root.path().join("models/upstream")).expect("template directory");
    fs::write(
        root.path().join("models/upstream/openai-compatible.yaml"),
        format!(
            "upstreamModelTemplateId: {:?}\ndisplayName: {:?}\nwireProtocol: \"UPSTREAM_WIRE_PROTOCOL_OPENAI_COMPATIBLE\"\n",
            template.upstream_model_template_id, template.display_name
        ),
    )
    .expect("upstream template fixture");

    Catalog::load_with_policy(
        root.path(),
        OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("fixture catalog with upstream template")
}

pub(super) fn two_node_target_capabilities() -> TargetCapabilityInventory {
    TargetCapabilityReconciler::reconcile_now(
        [
            ("worker-target", "worker-node"),
            ("manager-target", "manager-node"),
        ],
        [
            RuntimePlatformObservation::available(
                "worker-target",
                dotcore_domain::ExecutionPlatform::linux_amd64(),
            ),
            RuntimePlatformObservation::available(
                "manager-target",
                dotcore_domain::ExecutionPlatform::linux_amd64(),
            ),
        ],
        [
            NodeAcceleratorObservation::nvidia("worker-node", "580.173.02"),
            NodeAcceleratorObservation::nvidia("manager-node", "580.173.02"),
        ],
    )
}

pub(super) fn test_directory() -> tempfile::TempDir {
    crate::test_support::canonical_tempdir().expect("fixture directory")
}

/// The claimed bytes and segments of `GPU-0`'s pool, of 32 GiB with `used_bytes` in use, holding
/// only `deployment`, placed on `target` of `inventory`.
pub(super) fn device_pool(
    target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
    inventory: &TargetCapabilityInventory,
    deployment: crate::model::memory_evidence::ProjectedDeployment,
    used_bytes: u64,
) -> (Option<u64>, Vec<crate::capacity::Segment>) {
    use dotcore_site::node::target_inventory::{
        CapabilityObservation, DeviceMemoryFacts, HostMemoryFacts, NodeMemoryFacts,
    };

    use crate::capacity::{NodeHardware, TargetCapacity};

    const GIB: u64 = 1 << 30;
    let workloads = crate::model::compatibility::node_workloads(&[deployment], Some(inventory));
    let hardware = NodeHardware::observed(&CapabilityObservation::Available(NodeMemoryFacts {
        devices: vec![DeviceMemoryFacts {
            device_id: "GPU-0".to_owned(),
            model: String::new(),
            vendor_index: Some(0),
            total_bytes: Some(32 * GIB),
            used_bytes: Some(used_bytes),
            working_set_limit_bytes: None,
        }],
        host: Some(HostMemoryFacts {
            total_bytes: 64 * GIB,
            available_bytes: 60 * GIB,
        }),
    }));
    let capacity = TargetCapacity::for_target(
        dotcore_domain::MemoryArchitecture::Dedicated,
        &hardware,
        Some(&["GPU-0".to_owned()]),
    )
    .with_workloads(
        workloads
            .get(&target.site_node_id)
            .map_or(&[], Vec::as_slice),
    );
    let pool = capacity
        .accelerator_pools()
        .next()
        .expect("device pool")
        .occupancy
        .clone();
    (pool.claimed_bytes(), pool.workloads)
}

/// Accelerator memory `node` attributes on its `GPU-0`.
pub(super) fn attributed_memory(
    node: &str,
    bytes: u64,
) -> dotcore_proto::dotcore::deployment::v1::AcceleratorMemoryObservation {
    use dotcore_proto::dotcore::deployment::v1::{
        AcceleratorMemoryDeviceUsage, AcceleratorMemoryObservation, AcceleratorMemoryUsageSet,
        accelerator_memory_observation,
    };

    AcceleratorMemoryObservation {
        result: Some(accelerator_memory_observation::Result::Available(
            AcceleratorMemoryUsageSet {
                devices: vec![AcceleratorMemoryDeviceUsage {
                    managed_node_id: node.to_owned(),
                    device_id: "GPU-0".to_owned(),
                    used_memory_bytes: bytes,
                }],
            },
        )),
        ..Default::default()
    }
}

fn valid_snapshot() -> ModelDeploymentSnapshot {
    crate::test_support::local_model_snapshot("fixture-model")
}
