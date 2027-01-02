//! Model service projection of desired deployments and current state.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use dotcore_catalog::shared_parameters::TOTAL_CONTEXT_PARAMETER_ID;
use dotcore_proto::dotcore::{
    deployment::v1::{AcceleratorMemoryObservation, accelerator_memory_observation},
    model::{
        private::v1::{
            ModelDeploymentStatus as NodeModelDeploymentStatus, ModelLifecycleObservation,
        },
        v1::{
            CurrentModelDeployment, ModelDeployment, ModelDeploymentDeclaration,
            ModelDeploymentDesiredState, ModelDeploymentIntent, ModelDeploymentState,
            ModelDeploymentStatus, ModelWorkloadProcess, StartedContext, StartedContextAdvisory,
            model_deployment_snapshot::Source as ModelDeploymentSource,
        },
    },
    site::v1::ExecutionTarget,
};
use dotcore_site::{
    node::control::{
        DeploymentStatusEvidence, ManagerNodeControlCoordinator, ModelStatusEvidence,
        NodeDeploymentReference,
    },
    repository::ModelSiteSnapshot,
    view::desired::view_rejection_message,
};

use crate::hardware::attribution::{
    PROCESS_MEMORY_PENDING, node_status_unavailable, not_applicable,
};
use crate::inference::memory_mode::MemoryMode;
use crate::inference::unsigned_parameter_value;
use crate::model::deployment_state::{configuration, current_error, desired_error, desired_state};
use crate::model::lifecycle::ModelLifecycleError;
use crate::model::realizer::accelerator_memory::deployment_scope;
use crate::model::{
    current_state::{CurrentStateRepository, retain_start_steps},
    engine::started_context::{overcommit_message, shared_context_contention, started_overcommit},
    memory_evidence::{MemoryEvidence, NodeReport, Process, ProjectedDeployment, Reading},
    repository::ModelDeclarationRepository,
};
use dotcore_proto::dotcore::site::manager::v1::ModelSecrets;

/// Projects every model deployment from its declaration, the owner's current state and the
/// status its hosting node reported, as the list read does. It reads without waiting for a
/// lifecycle operation, so readers outside the owner never serialize with mutations; a deployment
/// being created or removed may be missing or still listed until the next read.
///
/// The owner is built over a projection and reads its declarations and current state through the
/// same sources. Clones share one set of status observers.
#[derive(Clone)]
pub(crate) struct DeploymentProjection {
    desired: Arc<dyn ModelDeclarationRepository>,
    state: Arc<dyn CurrentStateRepository>,

    /// The manager's node-control coordinator, whose accepted node statuses are the evidence
    /// read for node-hosted deployments.
    node_status: ManagerNodeControlCoordinator,

    status_changes: Arc<StatusChangeObservers>,
}

impl DeploymentProjection {
    /// A projection of the `desired` declarations and the owner's current `state`, reading node
    /// evidence from `node_status`.
    pub(crate) fn new(
        desired: Arc<dyn ModelDeclarationRepository>,
        state: Arc<dyn CurrentStateRepository>,
        node_status: ManagerNodeControlCoordinator,
    ) -> Self {
        Self {
            desired,
            state,
            node_status,
            status_changes: Arc::default(),
        }
    }

    /// Projects every declared deployment.
    pub(crate) fn deployments(&self) -> Result<Vec<ModelDeployment>, ModelLifecycleError> {
        Ok(self
            .projected()?
            .into_iter()
            .map(|projected| projected.deployment)
            .collect())
    }

    /// Projects every declared deployment with the node evidence that decides how it holds
    /// memory, from the same read.
    pub(crate) fn projected(&self) -> Result<Vec<ProjectedDeployment>, ModelLifecycleError> {
        let desired = self.desired.declaration_snapshot().map_err(desired_error)?;
        let current = self.state.snapshot().map_err(current_error)?;
        project_snapshot_with(
            &desired,
            current.model_deployments,
            &self.node_status,
            |declaration| self.preview_inputs(declaration),
        )
    }

    /// Only custom arguments have a management preview. Provider credentials never enter it.
    fn preview_inputs(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<ModelSecrets, ModelLifecycleError> {
        use dotcore_proto::dotcore::model::v1::portable_model_launch_argument_token::Value;
        let Some(ModelDeploymentSource::Local(local)) = declaration
            .snapshot
            .as_ref()
            .and_then(|s| s.source.as_ref())
        else {
            return Ok(ModelSecrets::default());
        };
        if local
            .desired_launch_plan
            .iter()
            .flat_map(|p| &p.arguments)
            .any(|token| matches!(token.value, Some(Value::CustomArgumentIndex(_))))
        {
            self.desired
                .private_values(declaration)
                .map_err(desired_error)
        } else {
            Ok(ModelSecrets::default())
        }
    }

    /// Registers `observer`, called each time a hosting node's report changes a deployment's
    /// observed state, such as when it reports paused or failed. Observers only signal; they read
    /// the projection afterwards, never from inside the call.
    pub(crate) fn register_status_observer(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        self.status_changes.register(observer);
    }

    /// Projects one deployment with the given state, as a lifecycle operation answers it.
    pub(super) fn project_deployment(
        &self,
        desired: &ModelDeploymentDeclaration,
        state: ModelDeploymentState,
    ) -> Result<ModelDeployment, ModelLifecycleError> {
        let site = self.desired.declaration_snapshot().map_err(desired_error)?;
        let evidence = node_status_evidence(std::slice::from_ref(desired), &self.node_status);
        let report = evidence
            .get(desired.model_deployment_id.as_str())
            .and_then(|node| node.report.as_ref());
        let private = self.preview_inputs(desired)?;
        let mut deployment = projected_deployment(desired, state.clone(), &private)?;
        deployment.accelerator_memory = accelerator_memory(
            desired,
            &state,
            placed_target(&site.execution_targets, desired),
            report,
        );
        project_started_context(&mut deployment, desired, report);
        project_engine_launch(&mut deployment, report);
        Ok(deployment)
    }

    /// The declarations this projection reads.
    pub(super) fn declarations(&self) -> Arc<dyn ModelDeclarationRepository> {
        Arc::clone(&self.desired)
    }

    /// The owner current state this projection reads.
    pub(super) fn current_state(&self) -> Arc<dyn CurrentStateRepository> {
        Arc::clone(&self.state)
    }

    /// The observers told of each status change a node's report makes.
    pub(super) fn status_changes(&self) -> Arc<StatusChangeObservers> {
        Arc::clone(&self.status_changes)
    }
}

/// Observers told when a node's report changed a deployment's observed state.
#[derive(Default)]
pub(super) struct StatusChangeObservers {
    observers: RwLock<Vec<Arc<dyn Fn() + Send + Sync>>>,
}

impl StatusChangeObservers {
    fn register(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        self.observers
            .write()
            .unwrap_or_else(|value| value.into_inner())
            .push(observer);
    }

    /// Tells every observer; called while the node's report is being accepted, so observers must
    /// not read state from inside the call.
    pub(super) fn notify(&self) {
        let observers = self
            .observers
            .read()
            .unwrap_or_else(|value| value.into_inner())
            .clone();
        for observer in observers {
            observer();
        }
    }
}

impl crate::model::owner::InferenceController {
    /// Returns the projection of this controller's deployments.
    pub(crate) fn deployment_projection(&self) -> DeploymentProjection {
        self.inner.projection.clone()
    }
}

impl crate::model::owner::ModelOwner {
    /// Projects one deployment with the given state, as a lifecycle operation answers it.
    pub(super) fn project_deployment(
        &self,
        desired: &ModelDeploymentDeclaration,
        state: ModelDeploymentState,
    ) -> Result<ModelDeployment, ModelLifecycleError> {
        self.projection.project_deployment(desired, state)
    }

    pub(super) fn public_projection(&self) -> Result<Vec<ModelDeployment>, ModelLifecycleError> {
        self.projection.deployments()
    }

    /// Projects every deployment with the node evidence that decides how it holds memory.
    pub(super) fn projected_deployments(
        &self,
    ) -> Result<Vec<ProjectedDeployment>, ModelLifecycleError> {
        self.projection.projected()
    }
}

/// Projects every declared deployment from its declaration, its retained record and its hosting
/// node's evidence, beside the facts that decide how it holds memory.
fn project_snapshot_with(
    desired_snapshot: &ModelSiteSnapshot,
    current: Vec<CurrentModelDeployment>,
    node_status: &ManagerNodeControlCoordinator,
    preview: impl Fn(&ModelDeploymentDeclaration) -> Result<ModelSecrets, ModelLifecycleError>,
) -> Result<Vec<ProjectedDeployment>, ModelLifecycleError> {
    let records = current
        .into_iter()
        .map(|value| (value.model_deployment_id.clone(), value))
        .collect::<BTreeMap<_, _>>();
    let node_evidence = node_status_evidence(&desired_snapshot.deployments, node_status);
    let deployments = desired_snapshot
        .deployments
        .iter()
        .map(|desired| {
            let record = records.get(&desired.model_deployment_id);
            let recorded = record.and_then(|record| record.state.clone());
            let node = node_evidence.get(desired.model_deployment_id.as_str());
            let state = match node {
                // An upstream deployment has no hosting node; its reconciler records its state.
                None => recorded.ok_or_else(|| {
                    configuration(format!(
                        "desired deployment {:?} has no current-state record",
                        desired.model_deployment_id
                    ))
                })?,
                Some(node) => {
                    let trusted = match node.evidence {
                        DeploymentStatusEvidence::Current => true,
                        // Only the record an accepted mutation wrote stands in for the node's
                        // acknowledgement; a record from an earlier report is not evidence.
                        DeploymentStatusEvidence::AcknowledgementPending => record
                            .is_some_and(|record| record.reconciled_lifecycle_generation.is_none()),
                        DeploymentStatusEvidence::Unavailable
                        | DeploymentStatusEvidence::ViewRejected(_) => false,
                    };
                    match recorded {
                        Some(state) if trusted => state,
                        recorded => {
                            let mut state = crate::model::deployment_state::unavailable_state(
                                recorded.as_ref(),
                            );
                            if let DeploymentStatusEvidence::ViewRejected(code) = node.evidence {
                                state.status_message = view_rejection_message(code).to_owned();
                            }
                            state
                        }
                    }
                }
            };
            let report = node.and_then(|node| node.report.as_ref());
            let mut deployment = projected_deployment(desired, state.clone(), &preview(desired)?)?;
            deployment.accelerator_memory = accelerator_memory(
                desired,
                &state,
                placed_target(&desired_snapshot.execution_targets, desired),
                report,
            );
            project_started_context(&mut deployment, desired, report);
            project_engine_launch(&mut deployment, report);
            Ok::<_, ModelLifecycleError>(ProjectedDeployment {
                deployment,
                memory: node.map(|_| memory_evidence(desired, record, report)),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(deployments)
}

/// The facts that decide how a node-hosted deployment holds memory: its intent, whether the
/// node's own retained record confirms its process stopped at its declared generation, paused, or
/// failed with no process left, and what the node's current `report` of it says of its process
/// and memory.
fn memory_evidence(
    desired: &ModelDeploymentDeclaration,
    record: Option<&CurrentModelDeployment>,
    report: Option<&NodeModelDeploymentStatus>,
) -> MemoryEvidence {
    // Only the node writes a record with its reconciled generation, and the record is retained,
    // so a confirmation outlives the node's status.
    let confirmed_stop = record.is_some_and(|record| {
        record.reconciled_lifecycle_generation == Some(desired.lifecycle_generation)
            && record
                .state
                .as_ref()
                .is_some_and(|state| match state.status() {
                    ModelDeploymentStatus::Paused => true,
                    ModelDeploymentStatus::Failed => {
                        record.workload_process() == ModelWorkloadProcess::Absent
                    }
                    _ => false,
                })
    });
    MemoryEvidence {
        should_run: desired.desired_state() == ModelDeploymentDesiredState::Present,
        confirmed_stop,
        report: report.map(|report| NodeReport {
            process: reported_process(report),
            reading: reported_reading(report.accelerator_memory.as_ref()),
        }),
    }
}

/// Where a reported deployment's process is, from its lifecycle. A ready engine is loaded
/// whether or not it serves yet. An unavailable or failed lifecycle doesn't say whether the
/// process is left, so the node's report of it decides: gone when the node reports none;
/// otherwise an unavailable one counts as loaded and a failed one as starting, so neither frees
/// memory the process may still hold. A lifecycle the manager can't read counts as starting.
fn reported_process(report: &NodeModelDeploymentStatus) -> Process {
    let absent = report.workload_process() == ModelWorkloadProcess::Absent;
    match ModelLifecycleObservation::try_from(report.lifecycle) {
        Ok(
            ModelLifecycleObservation::Ready
            | ModelLifecycleObservation::Pausing
            | ModelLifecycleObservation::Stopping,
        ) => Process::Loaded,
        Ok(ModelLifecycleObservation::Paused) => Process::Stopped,
        Ok(ModelLifecycleObservation::Unavailable | ModelLifecycleObservation::Failed)
            if absent =>
        {
            Process::Stopped
        }
        Ok(ModelLifecycleObservation::Unavailable) => Process::Loaded,
        Ok(ModelLifecycleObservation::Failed) => Process::Starting,
        Ok(
            ModelLifecycleObservation::Queued
            | ModelLifecycleObservation::Preparing
            | ModelLifecycleObservation::Downloading
            | ModelLifecycleObservation::Loading
            | ModelLifecycleObservation::WarmingUp
            | ModelLifecycleObservation::Reconciling
            | ModelLifecycleObservation::Unspecified,
        )
        | Err(_) => Process::Starting,
    }
}

/// What a node's reading of a reported deployment's memory says.
fn reported_reading(memory: Option<&AcceleratorMemoryObservation>) -> Reading {
    match memory.and_then(|memory| memory.result.as_ref()) {
        Some(accelerator_memory_observation::Result::Available(_)) => Reading::Measured,
        Some(accelerator_memory_observation::Result::Unavailable(unavailable))
            if unavailable.code == PROCESS_MEMORY_PENDING =>
        {
            Reading::Pending
        }
        _ => Reading::NotMeasurable,
    }
}

/// Projects one deployment's accelerator memory as its node's current `report` gives it.
fn accelerator_memory(
    desired: &ModelDeploymentDeclaration,
    state: &ModelDeploymentState,
    target: Option<&ExecutionTarget>,
    report: Option<&NodeModelDeploymentStatus>,
) -> Option<AcceleratorMemoryObservation> {
    Some(node_hosted_projection(
        desired,
        state,
        target,
        report.and_then(|report| report.accelerator_memory.clone()),
    ))
}

/// Owner projection of a node-hosted deployment's memory: the observation its hosting node
/// reported with current status, else a stable unavailable reason without a refresh state, so a
/// deployment whose node status is missing or stale never reads as a pending refresh.
fn node_hosted_projection(
    desired: &ModelDeploymentDeclaration,
    state: &ModelDeploymentState,
    target: Option<&ExecutionTarget>,
    reported: Option<AcceleratorMemoryObservation>,
) -> AcceleratorMemoryObservation {
    if let Some(reported) = reported {
        return reported;
    }
    match deployment_scope(desired, state, target) {
        Some(_) => node_status_unavailable(),
        None => not_applicable(),
    }
}

/// Projects the engine start number and ready time the hosting node's current `report` carries,
/// as the node reports them: the ready time stays on the node's clock.
fn project_engine_launch(
    deployment: &mut ModelDeployment,
    report: Option<&NodeModelDeploymentStatus>,
) {
    deployment.engine_start = report.and_then(|report| report.engine_start);
    deployment.engine_ready_at = report.and_then(|report| report.engine_ready_at);
}

/// Projects the context the hosting node's current `report` says its engine started with,
/// whether it is overcommitted, and the advisory of a by-context deployment whose engine holds less
/// total context than it resolved.
fn project_started_context(
    deployment: &mut ModelDeployment,
    desired: &ModelDeploymentDeclaration,
    report: Option<&NodeModelDeploymentStatus>,
) {
    deployment.started_context = report
        .and_then(|report| report.started_context)
        .map(|started| {
            let local = desired
                .snapshot
                .as_ref()
                .and_then(|snapshot| match &snapshot.source {
                    Some(ModelDeploymentSource::Local(local)) => Some(local),
                    _ => None,
                });
            StartedContext {
                shared_context_contention: local.is_some_and(shared_context_contention),
                overcommit: local
                    .and_then(|local| started_overcommit(local, &started))
                    .map(overcommit_message),
                ..started
            }
        });
    deployment.started_context_advisory = started_context_advisory(
        desired,
        deployment
            .started_context
            .and_then(|started| started.total_context_tokens),
    );
}

/// The advisory of a by-context deployment whose engine started with `started_total` tokens, below
/// the total context it resolved; none in other modes or without both totals.
fn started_context_advisory(
    desired: &ModelDeploymentDeclaration,
    started_total: Option<u64>,
) -> Option<StartedContextAdvisory> {
    let Some(ModelDeploymentSource::Local(snapshot)) = desired
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
    else {
        return None;
    };
    if MemoryMode::of_snapshot(snapshot) != Ok(MemoryMode::ByContext) {
        return None;
    }
    let resolved_total = snapshot
        .engine_parameter_values
        .as_ref()
        .and_then(|values| unsigned_parameter_value(values, TOTAL_CONTEXT_PARAMETER_ID))?;
    (started_total? < resolved_total).then_some(StartedContextAdvisory {
        resolved_total_context_tokens: resolved_total,
    })
}

fn placed_target<'a>(
    targets: &'a [ExecutionTarget],
    desired: &ModelDeploymentDeclaration,
) -> Option<&'a ExecutionTarget> {
    targets.iter().find(|target| {
        desired
            .placement
            .as_ref()
            .is_some_and(|placement| target.execution_target_id == placement.execution_target_id)
    })
}

/// Asks the coordinator once for the status evidence of every node-hosted deployment, keyed by
/// deployment ID. A deployment whose node never reported is Unavailable. Upstream deployments
/// have no placement and no entry.
fn node_status_evidence<'a>(
    deployments: &'a [ModelDeploymentDeclaration],
    node_status: &ManagerNodeControlCoordinator,
) -> BTreeMap<&'a str, ModelStatusEvidence> {
    let hosted = deployments
        .iter()
        .filter_map(|desired| {
            let placement = desired.placement.as_ref()?;
            Some(NodeDeploymentReference {
                node_id: &placement.site_node_id,
                deployment_id: &desired.model_deployment_id,
                lifecycle_generation: desired.lifecycle_generation,
            })
        })
        .collect::<Vec<_>>();
    if hosted.is_empty() {
        return BTreeMap::new();
    }
    let evidence = node_status.model_status_evidence(&hosted);
    hosted
        .iter()
        .map(|deployment| deployment.deployment_id)
        .zip(evidence)
        .collect()
}

#[cfg(test)]
fn project_snapshot(
    desired: &ModelSiteSnapshot,
    current: Vec<CurrentModelDeployment>,
    node_status: &ManagerNodeControlCoordinator,
) -> Result<Vec<ProjectedDeployment>, ModelLifecycleError> {
    project_snapshot_with(desired, current, node_status, |_| {
        Ok(ModelSecrets::default())
    })
}

#[cfg(test)]
pub(super) fn desired_deployment(
    desired: &ModelDeploymentDeclaration,
    state: ModelDeploymentState,
) -> Result<ModelDeployment, ModelLifecycleError> {
    projected_deployment(desired, state, &ModelSecrets::default())
}

pub(super) fn projected_deployment(
    desired: &ModelDeploymentDeclaration,
    state: ModelDeploymentState,
    private: &ModelSecrets,
) -> Result<ModelDeployment, ModelLifecycleError> {
    let desired_state = desired_state(desired)?;
    let mut deployment = ModelDeployment {
        model_deployment_id: desired.model_deployment_id.clone(),
        model_deployment_name: desired.model_deployment_name.clone(),
        intent: Some(ModelDeploymentIntent {
            placement: desired.placement.clone(),
            requested_parallel_shape: desired.requested_parallel_shape,
        }),
        snapshot: desired.snapshot.clone(),
        state: Some(sanitize_state(desired_state, state)),
        desired_state: desired_state as i32,
        upstream_desired_configuration: desired.snapshot.as_ref().and_then(|snapshot| {
            matches!(
                snapshot.source.as_ref(),
                Some(ModelDeploymentSource::Upstream(_))
            )
            .then(|| {
                desired
                    .upstream_desired_configuration
                    .as_ref()
                    .map(crate::model::repository::public_upstream)
            })
            .flatten()
        }),
        accelerator_memory: None,
        node_resolved_launch_identities: desired.node_resolved_launch_identities.clone(),
        started_context: None,
        started_context_advisory: None,
        engine_start: None,
        engine_ready_at: None,
        set_secrets: Vec::new(),
        friend_model: false,
        custom_argument_preview: Vec::new(),
        lifecycle_generation: desired.lifecycle_generation,
    };
    super::secrets::project(&mut deployment, desired, private);
    Ok(deployment)
}

fn sanitize_state(
    desired_state: dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState,
    state: ModelDeploymentState,
) -> ModelDeploymentState {
    let mut state = match desired_state {
        dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState::Paused
            if !matches!(
                ModelDeploymentStatus::try_from(state.status),
                Ok(ModelDeploymentStatus::Pausing
                    | ModelDeploymentStatus::Paused
                    | ModelDeploymentStatus::Unavailable)
            ) =>
        {
            crate::model::deployment_state::pausing_state(Some(&state))
        }
        dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState::Teardown
            if !matches!(
                ModelDeploymentStatus::try_from(state.status),
                Ok(ModelDeploymentStatus::Unloading | ModelDeploymentStatus::Failed)
            ) =>
        {
            crate::model::deployment_state::unloading_state(Some(&state))
        }
        _ => state,
    };
    retain_start_steps(&mut state);
    state
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use dotcore_catalog::context_behavior::FullPool;
    use dotcore_domain::{clock::SystemClock, timing::Timing};
    use dotcore_proto::dotcore::{
        catalog::v1::parameter_value,
        deployment::v1::{AcceleratorMemoryObservation, NodeResolvedLaunchIdentity},
        model::{
            private::v1::{
                ModelControllerStatusSection, ModelDeploymentStatus as PrivateModelDeploymentStatus,
            },
            v1::{
                CurrentModelDeployment, ModelDeploymentDeclaration, ModelDeploymentDesiredState,
                ModelDeploymentStatus, ResolvedLocalModelDeploymentSnapshot, StartedContext,
                StoredUpstreamConfiguration,
                model_deployment_snapshot::Source as ModelDeploymentSource,
            },
        },
        site::{
            private::v1::{
                ControllerStatusSection, DesiredViewRejectionCode, NodeControllerStatus,
                NodeControllerStatusAcceptance, NodeObservation, controller_status_section,
            },
            v1::ExecutionTarget,
        },
    };
    use dotcore_site::{
        node::{
            control::{
                AcceptedNodeObservationInput, ManagerNodeControlCoordinator, PublishedViewInput,
            },
            observation_configuration::NodeObservationConfigurationDigest,
        },
        repository::ModelSiteSnapshot,
        view::{
            desired::view_rejection_message,
            fencing::{ManagerSession, NodeIncarnation, NodeViewProjection},
        },
    };

    use super::desired_deployment;
    use crate::model::{
        engine::started_context::overcommit_message,
        memory_evidence::{NodeReport, Process, ProjectedDeployment, Reading},
        owner::InferenceController,
        test_support::{
            TestCurrent, TestDesired, current_deployment, test_desired_deployment,
            test_node_status_source,
        },
    };

    #[test]
    fn local_deployments_omit_upstream_configuration() {
        let mut desired =
            test_desired_deployment("local-model", ModelDeploymentDesiredState::Present);
        desired.upstream_desired_configuration = Some(StoredUpstreamConfiguration {
            has_api_key: true,
            ..Default::default()
        });
        let state = current_deployment(&desired.model_deployment_id)
            .state
            .expect("current state");

        let deployment = desired_deployment(&desired, state).expect("deployment projection");

        assert_eq!(deployment.upstream_desired_configuration, None);
    }

    #[test]
    fn recorded_engine_pin_projects_beside_the_unchanged_snapshot() {
        let mut desired =
            test_desired_deployment("local-model", ModelDeploymentDesiredState::Present);
        let pin = NodeResolvedLaunchIdentity {
            selection_key: "engine".to_owned(),
            launch_identity: format!("sha256:{}", "a".repeat(64)),
        };
        desired.node_resolved_launch_identities = vec![pin.clone()];
        let state = current_deployment(&desired.model_deployment_id)
            .state
            .expect("current state");

        let deployment = desired_deployment(&desired, state).expect("deployment projection");

        assert_eq!(deployment.node_resolved_launch_identities, [pin]);
        assert_eq!(deployment.snapshot, desired.snapshot);
    }

    #[test]
    fn remote_ready_record_without_current_coordinator_status_projects_unavailable() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let mut remote =
            test_desired_deployment("fixture-model", ModelDeploymentDesiredState::Present);
        remote.model_deployment_id = "remote-deployment".to_owned();
        let placement = remote.placement.as_mut().expect("placement");
        placement.site_node_id = "worker-node".to_owned();
        placement.execution_target_id = "worker-target".to_owned();
        {
            let mut site = desired.state.lock().expect("desired state");
            let mut target = site.execution_targets[0].clone();
            target.site_node_id = "worker-node".to_owned();
            target.execution_target_id = "worker-target".to_owned();
            site.execution_targets.push(target);
            site.model_deployments.push(remote);
        }
        let current = TestCurrent::new(calls);
        let mut retained_ready = current_deployment("remote-deployment");
        retained_ready.state.as_mut().expect("state").status = ModelDeploymentStatus::Ready as i32;
        crate::model::current_state::CurrentStateRepository::upsert(&current, retained_ready, None)
            .expect("retained remote Ready state");
        let controller = InferenceController::for_test(
            desired,
            current,
            crate::model::test_support::test_target_capability_source(),
            Timing::test().model,
            Arc::new(SystemClock),
        )
        .expect("model owner");

        let projected = controller
            .inner
            .public_projection()
            .expect("public projection");
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].model_deployment_id, "remote-deployment");
        assert_eq!(
            projected[0].state.as_ref().expect("state").status,
            ModelDeploymentStatus::Unavailable as i32
        );
    }

    #[test]
    fn unacknowledged_intent_keeps_its_record_and_leaves_other_node_deployments_current() {
        let snapshot = node_snapshot(vec![
            node_deployment("steady", 1, ModelDeploymentDesiredState::Present),
            node_deployment("pausing", 2, ModelDeploymentDesiredState::Paused),
            node_deployment("resuming", 3, ModelDeploymentDesiredState::Present),
        ]);
        // The node last reported before the pause and the resume were accepted.
        let coordinator = node_coordinator(Some(&[("steady", 1), ("pausing", 1), ("resuming", 2)]));
        let resuming = crate::model::deployment_state::resuming_state(3);
        let records = vec![
            node_record("steady", ModelDeploymentStatus::Ready, Some(1)),
            node_record("pausing", ModelDeploymentStatus::Pausing, None),
            CurrentModelDeployment {
                state: Some(resuming),
                ..node_record("resuming", ModelDeploymentStatus::Loading, None)
            },
        ];

        let listed =
            super::project_snapshot(&snapshot, records, &coordinator).expect("list projection");

        assert_eq!(
            listed_statuses(&listed),
            [
                (ModelDeploymentStatus::Ready, "Ready"),
                (ModelDeploymentStatus::Pausing, "Pausing"),
                (ModelDeploymentStatus::Loading, "Resuming"),
            ]
        );
    }

    #[test]
    fn node_records_without_status_evidence_project_unavailable() {
        let snapshot = node_snapshot(vec![
            node_deployment("pausing", 2, ModelDeploymentDesiredState::Paused),
            node_deployment("ready", 2, ModelDeploymentDesiredState::Present),
        ]);
        let records = || {
            vec![
                node_record("pausing", ModelDeploymentStatus::Pausing, None),
                node_record("ready", ModelDeploymentStatus::Ready, Some(2)),
            ]
        };
        let project = |coordinator| {
            super::project_snapshot(&snapshot, records(), &coordinator).expect("list projection")
        };

        // A Connected node with no accepted status supports neither record.
        assert_eq!(
            listed_statuses(&project(node_coordinator(None))),
            [
                (ModelDeploymentStatus::Unavailable, "Unavailable"),
                (ModelDeploymentStatus::Unavailable, "Unavailable"),
            ]
        );
        // A status for the earlier generations keeps only the intent-written record: a retained
        // Ready record is never shown without a status that lists its generation.
        assert_eq!(
            listed_statuses(&project(node_coordinator(Some(&[
                ("pausing", 1),
                ("ready", 1)
            ])))),
            [
                (ModelDeploymentStatus::Pausing, "Pausing"),
                (ModelDeploymentStatus::Unavailable, "Unavailable"),
            ]
        );
    }

    #[test]
    fn deployments_on_a_node_that_rejected_its_view_explain_the_rejection() {
        let snapshot = node_snapshot(vec![
            node_deployment("steady", 1, ModelDeploymentDesiredState::Present),
            node_deployment("added", 1, ModelDeploymentDesiredState::Present),
        ]);
        let coordinator = node_coordinator(Some(&[("steady", 1)]));
        reject_published_view(&coordinator, DesiredViewRejectionCode::ContentConflict);
        let records = vec![
            node_record("steady", ModelDeploymentStatus::Ready, Some(1)),
            node_record("added", ModelDeploymentStatus::Ready, Some(1)),
        ];

        let listed =
            super::project_snapshot(&snapshot, records, &coordinator).expect("list projection");

        assert_eq!(
            listed_statuses(&listed),
            [
                (ModelDeploymentStatus::Ready, "Ready"),
                (
                    ModelDeploymentStatus::Unavailable,
                    view_rejection_message(DesiredViewRejectionCode::ContentConflict)
                ),
            ]
        );
    }

    #[test]
    fn paused_deployment_with_an_unreported_retained_ready_record_projects_unavailable() {
        let deployment = node_deployment("paused", 2, ModelDeploymentDesiredState::Paused);
        let snapshot = node_snapshot(vec![deployment.clone()]);

        // A restarted manager reads a retained Ready record the node never reports for its paused
        // deployment; without an accepted status listing it, the record is fenced.
        let listed = super::project_snapshot(
            &snapshot,
            vec![node_record("paused", ModelDeploymentStatus::Ready, Some(2))],
            &node_coordinator(None),
        )
        .expect("list projection");

        assert_eq!(
            listed_statuses(&listed),
            [(ModelDeploymentStatus::Unavailable, "Unavailable")]
        );
        let projected = &listed[0].deployment;
        assert_eq!(projected.model_deployment_id, "paused");
        assert_eq!(
            projected.desired_state,
            ModelDeploymentDesiredState::Paused as i32
        );
        assert_eq!(projected.snapshot, deployment.snapshot);
        assert_eq!(
            projected
                .intent
                .as_ref()
                .and_then(|intent| intent.placement.as_ref()),
            deployment.placement.as_ref()
        );
    }

    #[test]
    fn node_reported_downloading_and_warming_up_reach_the_public_projection() {
        use dotcore_proto::dotcore::model::private::v1::{
            ModelBindingReadiness, ModelLifecycleObservation, ModelPreparationProgress,
        };
        let snapshot = node_snapshot(vec![
            node_deployment("downloading", 2, ModelDeploymentDesiredState::Present),
            node_deployment("warming", 2, ModelDeploymentDesiredState::Present),
        ]);
        let reported = |id: &str, lifecycle: ModelLifecycleObservation, message: &str| {
            crate::model::owner::remote_status::current_record(&PrivateModelDeploymentStatus {
                model_deployment_id: id.to_owned(),
                lifecycle_generation: 2,
                lifecycle: lifecycle as i32,
                status_message: message.to_owned(),
                preparation_progress: (lifecycle == ModelLifecycleObservation::Downloading)
                    .then_some(ModelPreparationProgress {
                        completed_bytes: 50,
                        total_bytes: Some(100),
                    }),
                binding_readiness: ModelBindingReadiness::NotReady as i32,
                state_revision: 1,
                ..Default::default()
            })
            .expect("node-hosted record")
        };
        let records = vec![
            reported(
                "downloading",
                ModelLifecycleObservation::Downloading,
                "Downloading model artifacts",
            ),
            reported(
                "warming",
                ModelLifecycleObservation::WarmingUp,
                "Warming up",
            ),
        ];

        let projected = super::project_snapshot(
            &snapshot,
            records,
            &node_coordinator(Some(&[("downloading", 2), ("warming", 2)])),
        )
        .expect("list projection");

        assert_eq!(
            listed_statuses(&projected),
            [
                (
                    ModelDeploymentStatus::Downloading,
                    "Downloading model artifacts"
                ),
                (ModelDeploymentStatus::WarmingUp, "Warming up"),
            ]
        );
        assert_eq!(
            projected[0]
                .deployment
                .state
                .as_ref()
                .and_then(|state| state.progress.as_ref())
                .map(|progress| (progress.completed, progress.total, progress.percent)),
            Some((50, Some(100), Some(50)))
        );
    }

    #[test]
    fn node_hosted_memory_is_the_reported_observation_while_node_status_is_current() {
        use dotcore_proto::dotcore::deployment::v1::{
            AcceleratorMemoryUnavailable, accelerator_memory_observation,
        };
        use dotcore_proto::dotcore::site::v1::{
            DockerRuntimeAdapter, ModelRuntimeBinding, execution_target, model_runtime_binding,
        };

        let mut snapshot = node_snapshot(vec![node_deployment(
            "ready",
            1,
            ModelDeploymentDesiredState::Present,
        )]);
        snapshot.execution_targets[0].accelerator_device_ids = vec!["nvidia.com/gpu=0".to_owned()];
        snapshot.execution_targets[0].runtime_binding = Some(
            execution_target::RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
                adapter: Some(model_runtime_binding::Adapter::DockerRuntime(
                    DockerRuntimeAdapter::default(),
                )),
            }),
        );
        let records = vec![node_record("ready", ModelDeploymentStatus::Ready, Some(1))];
        let memory = |coordinator: &ManagerNodeControlCoordinator| {
            super::project_snapshot(&snapshot, records.clone(), coordinator)
                .expect("list projection")[0]
                .deployment
                .accelerator_memory
                .clone()
        };

        assert_eq!(
            memory(&node_coordinator(Some(&[("ready", 1)]))),
            Some(reported_memory())
        );
        // Without current node status, memory reads as unavailable with no refresh state, never
        // as a pending refresh.
        assert_eq!(
            memory(&test_node_status_source()),
            Some(AcceleratorMemoryObservation {
                observed_at: None,
                refresh: None,
                result: Some(accelerator_memory_observation::Result::Unavailable(
                    AcceleratorMemoryUnavailable {
                        code: "NODE_STATUS_UNAVAILABLE".to_owned(),
                        message:
                            "The hosting node has not reported current status for this deployment."
                                .to_owned(),
                    },
                )),
            })
        );
    }

    #[test]
    fn the_list_read_projects_the_started_context_and_advises_a_by_context_total_left_unheld() {
        use dotcore_proto::dotcore::model::v1::StartedContextAdvisory;

        let with_snapshot = |id: &str, edit: fn(&mut ResolvedLocalModelDeploymentSnapshot)| {
            let mut deployment = node_deployment(id, 1, ModelDeploymentDesiredState::Present);
            match deployment
                .snapshot
                .as_mut()
                .and_then(|snapshot| snapshot.source.as_mut())
            {
                Some(ModelDeploymentSource::Local(local)) => edit(local),
                _ => panic!("fixture snapshot is local"),
            }
            deployment
        };
        let snapshot = node_snapshot(vec![
            with_snapshot("by-context", |_| {}),
            with_snapshot("full-gpu", |local| {
                local.memory_mode =
                    Some(crate::inference::memory_mode::MemoryMode::FullGpu.to_proto());
            }),
            with_snapshot("holds-its-total", |local| {
                set_unsigned(local, "total-context", 16_384);
            }),
            with_snapshot("serves-one-request", |local| {
                set_unsigned(local, "total-context", 16_384);
                set_unsigned(local, "parallel-requests", 1);
            }),
        ]);
        let ids = [
            "by-context",
            "full-gpu",
            "holds-its-total",
            "serves-one-request",
        ];
        let records = ids
            .iter()
            .map(|id| node_record(id, ModelDeploymentStatus::Ready, Some(1)))
            .collect::<Vec<_>>();
        let projected = |coordinator: &ManagerNodeControlCoordinator| {
            super::project_snapshot(&snapshot, records.clone(), coordinator)
                .expect("list projection")
                .into_iter()
                .map(|projected| {
                    (
                        projected.deployment.started_context,
                        projected.deployment.started_context_advisory,
                    )
                })
                .collect::<Vec<_>>()
        };

        // The node's engines all started with a 16,384-token total, as each request's context;
        // the by-context deployment resolved 32,768. Four parallel requests can't all hold that
        // context at once, so they are overcommitted, with the engine's consequence; one can.
        let overcommitted = StartedContext {
            shared_context_contention: false,
            overcommit: Some(overcommit_message(FullPool::ActiveRequestsFail)),
            ..reported_started_context()
        };
        assert_eq!(
            projected(&node_coordinator(Some(&ids.map(|id| (id, 1))))),
            [
                (
                    Some(overcommitted),
                    Some(StartedContextAdvisory {
                        resolved_total_context_tokens: 32_768,
                    })
                ),
                (Some(overcommitted), None),
                (Some(overcommitted), None),
                (Some(reported_started_context()), None),
            ]
        );
        assert_eq!(projected(&test_node_status_source()), [(None, None); 4]);
    }

    #[test]
    fn the_list_read_projects_the_engine_launch_the_node_reports_and_nothing_it_does_not() {
        use dotcore_proto::google::protobuf::Timestamp;

        let ids = ["numbered", "starting", "unreported"];
        let snapshot = node_snapshot(
            ids.iter()
                .map(|id| node_deployment(id, 1, ModelDeploymentDesiredState::Present))
                .collect(),
        );
        let records = ids
            .iter()
            .map(|id| node_record(id, ModelDeploymentStatus::Ready, Some(1)))
            .collect::<Vec<_>>();
        let ready_at = Timestamp {
            seconds: 1_700_000_000,
            nanos: 250_000_000,
        };
        let report = |id: &str, engine_start, engine_ready_at| PrivateModelDeploymentStatus {
            model_deployment_id: id.to_owned(),
            lifecycle_generation: 1,
            engine_start,
            engine_ready_at,
            ..Default::default()
        };
        let coordinator = node_coordinator_reporting(Some(vec![
            report("numbered", Some(3), Some(ready_at)),
            report("starting", Some(1), None),
            report("unreported", None, None),
        ]));

        let projected = super::project_snapshot(&snapshot, records, &coordinator)
            .expect("list projection")
            .into_iter()
            .map(|projected| {
                (
                    projected.deployment.engine_start,
                    projected.deployment.engine_ready_at,
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            projected,
            [(Some(3), Some(ready_at)), (Some(1), None), (None, None),]
        );
    }

    #[test]
    fn the_projection_decides_memory_evidence_from_the_node_evidence_and_its_own_records() {
        use dotcore_proto::dotcore::model::{
            private::v1::{ModelBindingReadiness, ModelLifecycleObservation},
            v1::{ModelDeploymentState, ModelWorkloadProcess},
        };

        use crate::hardware::attribution::{not_applicable, unavailable};
        use crate::model::deployment_state::{
            engine_startup_failed_state, loading_state, resume_start_uncertain_state,
            teardown_failed_state,
        };

        use ModelDeploymentDesiredState::{Paused, Present, Teardown};
        use ModelLifecycleObservation as Lifecycle;
        use ModelWorkloadProcess::{Absent, Present as Running, Unspecified};
        let snapshot = node_snapshot(vec![
            node_deployment("ready", 1, Present),
            node_deployment("unbound", 1, Present),
            node_deployment("loading", 1, Present),
            node_deployment("stopped", 1, Present),
            node_deployment("unavailable-running", 1, Present),
            node_deployment("unavailable-unknown", 1, Present),
            node_deployment("starting", 2, Present),
            node_deployment("pausing", 2, Paused),
            node_deployment("paused", 2, Paused),
            node_deployment("failed-running", 2, Present),
            node_deployment("failed-earlier", 3, Present),
            node_deployment("teardown-failed", 2, Teardown),
            node_deployment("failed-restarted", 2, Present),
        ]);
        let status =
            |id: &str, generation, lifecycle: Lifecycle, process: ModelWorkloadProcess, memory| {
                PrivateModelDeploymentStatus {
                    model_deployment_id: id.to_owned(),
                    lifecycle_generation: generation,
                    lifecycle: lifecycle as i32,
                    workload_process: process as i32,
                    binding_readiness: if lifecycle == Lifecycle::Ready && id != "unbound" {
                        ModelBindingReadiness::Ready as i32
                    } else {
                        ModelBindingReadiness::NotReady as i32
                    },
                    accelerator_memory: Some(memory),
                    ..Default::default()
                }
            };
        // Failure codes say nothing of the process; the node's report of it decides.
        let startup_failed = engine_startup_failed_state(&loading_state(), None, Vec::new());
        let teardown_failed = teardown_failed_state(None);
        let start_uncertain = resume_start_uncertain_state(&loading_state());
        let failed_status =
            |id: &str, state: &ModelDeploymentState, process| PrivateModelDeploymentStatus {
                failure: state.failure.clone(),
                ..status(id, 2, Lifecycle::Failed, process, not_applicable())
            };
        let failed_record =
            |id: &str, state: &ModelDeploymentState, process: ModelWorkloadProcess| {
                CurrentModelDeployment {
                    state: Some(state.clone()),
                    workload_process: process as i32,
                    ..node_record(id, ModelDeploymentStatus::Failed, Some(2))
                }
            };
        let pending = unavailable("WORKLOAD_PROCESS_MEMORY_PENDING", "pending");
        let not_observed = || unavailable("PROCESS_NOT_OBSERVED", "not observed");
        let statuses = vec![
            status("ready", 1, Lifecycle::Ready, Running, reported_memory()),
            // Its engine is ready but serves nothing yet.
            status("unbound", 1, Lifecycle::Ready, Running, pending),
            status("loading", 1, Lifecycle::Loading, Running, not_applicable()),
            status("stopped", 1, Lifecycle::Unavailable, Absent, not_observed()),
            status(
                "unavailable-running",
                1,
                Lifecycle::Unavailable,
                Running,
                not_observed(),
            ),
            // A node that hasn't discovered its workloads yet, as just after it restarts.
            status(
                "unavailable-unknown",
                1,
                Lifecycle::Unavailable,
                Unspecified,
                not_observed(),
            ),
            // Reports of the generation before a start or pause the node hasn't acknowledged say
            // nothing of the declared one.
            status("starting", 1, Lifecycle::Paused, Absent, not_applicable()),
            status("pausing", 1, Lifecycle::Ready, Running, reported_memory()),
            status("paused", 2, Lifecycle::Paused, Absent, not_applicable()),
            failed_status("failed-running", &startup_failed, Running),
            failed_status("teardown-failed", &teardown_failed, Absent),
            failed_status("failed-restarted", &start_uncertain, Unspecified),
        ];
        let records = || {
            vec![
                node_record("ready", ModelDeploymentStatus::Ready, Some(1)),
                node_record("unbound", ModelDeploymentStatus::Unavailable, Some(1)),
                node_record("loading", ModelDeploymentStatus::Loading, Some(1)),
                node_record("stopped", ModelDeploymentStatus::Unavailable, Some(1)),
                node_record(
                    "unavailable-running",
                    ModelDeploymentStatus::Unavailable,
                    Some(1),
                ),
                node_record(
                    "unavailable-unknown",
                    ModelDeploymentStatus::Unavailable,
                    Some(1),
                ),
                node_record("starting", ModelDeploymentStatus::Loading, None),
                node_record("pausing", ModelDeploymentStatus::Pausing, None),
                node_record("paused", ModelDeploymentStatus::Paused, Some(2)),
                failed_record("failed-running", &startup_failed, Running),
                // A failure of an earlier generation confirms nothing of the declared one.
                CurrentModelDeployment {
                    workload_process: Absent as i32,
                    ..node_record("failed-earlier", ModelDeploymentStatus::Failed, Some(2))
                },
                failed_record("teardown-failed", &teardown_failed, Absent),
                // The record keeps the answer the node gave for this generation before it
                // restarted.
                failed_record("failed-restarted", &start_uncertain, Absent),
            ]
        };
        let evidence = |coordinator: &ManagerNodeControlCoordinator| {
            super::project_snapshot(&snapshot, records(), coordinator)
                .expect("list projection")
                .into_iter()
                .map(|projected| {
                    let memory = projected.memory.expect("node-hosted evidence");
                    (
                        projected.deployment.model_deployment_id,
                        memory.should_run,
                        memory.confirmed_stop,
                        memory.report,
                    )
                })
                .collect::<Vec<_>>()
        };
        let reported = |process, reading| Some(NodeReport { process, reading });
        let row = |id: &str, should_run, confirmed_stop, report| {
            (id.to_owned(), should_run, confirmed_stop, report)
        };

        assert_eq!(
            evidence(&node_coordinator_reporting(Some(statuses))),
            [
                row(
                    "ready",
                    true,
                    false,
                    reported(Process::Loaded, Reading::Measured)
                ),
                row(
                    "unbound",
                    true,
                    false,
                    reported(Process::Loaded, Reading::Pending)
                ),
                row(
                    "loading",
                    true,
                    false,
                    reported(Process::Starting, Reading::NotMeasurable)
                ),
                row(
                    "stopped",
                    true,
                    false,
                    reported(Process::Stopped, Reading::NotMeasurable)
                ),
                row(
                    "unavailable-running",
                    true,
                    false,
                    reported(Process::Loaded, Reading::NotMeasurable)
                ),
                row(
                    "unavailable-unknown",
                    true,
                    false,
                    reported(Process::Loaded, Reading::NotMeasurable)
                ),
                row("starting", true, false, None),
                row("pausing", false, false, None),
                row(
                    "paused",
                    false,
                    true,
                    reported(Process::Stopped, Reading::NotMeasurable)
                ),
                row(
                    "failed-running",
                    true,
                    false,
                    reported(Process::Starting, Reading::NotMeasurable)
                ),
                row("failed-earlier", true, false, None),
                row(
                    "teardown-failed",
                    false,
                    true,
                    reported(Process::Stopped, Reading::NotMeasurable)
                ),
                row(
                    "failed-restarted",
                    true,
                    true,
                    reported(Process::Starting, Reading::NotMeasurable)
                ),
            ]
        );

        // Without a status, only the node's retained confirmations remain.
        assert_eq!(
            evidence(&node_coordinator(None)),
            [
                row("ready", true, false, None),
                row("unbound", true, false, None),
                row("loading", true, false, None),
                row("stopped", true, false, None),
                row("unavailable-running", true, false, None),
                row("unavailable-unknown", true, false, None),
                row("starting", true, false, None),
                row("pausing", false, false, None),
                row("paused", false, true, None),
                row("failed-running", true, false, None),
                row("failed-earlier", true, false, None),
                row("teardown-failed", false, true, None),
                row("failed-restarted", true, true, None),
            ]
        );
    }

    #[test]
    fn a_paused_deployment_claims_its_estimate_until_its_node_confirms_the_pause_then_nothing() {
        use dotcore_proto::dotcore::model::private::v1::{
            ModelBindingReadiness, ModelLifecycleObservation,
        };

        use crate::capacity::{Segment, SegmentSource, WorkloadKey};
        use crate::hardware::attribution::not_applicable;
        use crate::model::test_support::{attributed_memory, device_pool};

        const GIB: u64 = 1 << 30;
        const RESERVED: u64 = 512 * 1024 * 1024;
        // Sized at 3 GiB, first running at generation 1, then paused at generation 2.
        let (target, inventory, snapshot) = sized_on_gpu(
            node_deployment("model", 2, ModelDeploymentDesiredState::Paused),
            false,
        );
        let report = |generation, lifecycle: ModelLifecycleObservation, memory| {
            PrivateModelDeploymentStatus {
                model_deployment_id: "model".to_owned(),
                lifecycle_generation: generation,
                lifecycle: lifecycle as i32,
                binding_readiness: ModelBindingReadiness::NotReady as i32,
                accelerator_memory: Some(memory),
                ..Default::default()
            }
        };
        let preview = |record, coordinator: &ManagerNodeControlCoordinator, used_bytes| {
            let projected = super::project_snapshot(&snapshot, vec![record], coordinator)
                .expect("list projection")
                .remove(0);
            device_pool(&target, &inventory, projected, used_bytes)
        };

        // The pause is accepted, and the node still reports generation 1 with its measured use.
        // Nothing current covers generation 2, so the deployment claims its whole estimate, and
        // the use still measured counts as other use until the node confirms the pause.
        assert_eq!(
            preview(
                node_record("model", ModelDeploymentStatus::Pausing, None),
                &node_coordinator_reporting(Some(vec![report(
                    1,
                    ModelLifecycleObservation::Ready,
                    attributed_memory("worker-node", 3 * GIB),
                )])),
                RESERVED + 3 * GIB,
            ),
            (
                Some(3 * GIB),
                vec![Segment {
                    source: SegmentSource::Claimed,
                    workload: Some(WorkloadKey::inference("model")),
                    bytes: 3 * GIB,
                }]
            )
        );

        // The node confirms the pause: the deployment claims nothing.
        let confirmed = node_record("model", ModelDeploymentStatus::Paused, Some(2));
        assert_eq!(
            preview(
                confirmed.clone(),
                &node_coordinator_reporting(Some(vec![report(
                    2,
                    ModelLifecycleObservation::Paused,
                    not_applicable(),
                )])),
                RESERVED,
            ),
            (Some(0), Vec::new())
        );

        // The node then goes silent: the confirmation stands, and it still claims nothing.
        assert_eq!(
            preview(confirmed, &node_coordinator(None), RESERVED),
            (Some(0), Vec::new())
        );
    }

    #[test]
    fn a_claimed_while_running_deployment_keeps_its_claim_while_its_process_exists() {
        use dotcore_proto::dotcore::model::{
            private::v1::{ModelBindingReadiness, ModelLifecycleObservation},
            v1::ModelWorkloadProcess,
        };

        use crate::capacity::{Segment, SegmentSource, WorkloadKey};
        use crate::model::test_support::{attributed_memory, device_pool};

        const GIB: u64 = 1 << 30;
        const RESERVED: u64 = 512 * 1024 * 1024;
        // Sized at 3 GiB and claimed while running, as a full GPU deployment is.
        let (target, inventory, snapshot) = sized_on_gpu(
            node_deployment("model", 1, ModelDeploymentDesiredState::Present),
            true,
        );
        // The node reports its engine unavailable, with 2 GiB still measured for it.
        let preview = |process: ModelWorkloadProcess| {
            let coordinator =
                node_coordinator_reporting(Some(vec![PrivateModelDeploymentStatus {
                    model_deployment_id: "model".to_owned(),
                    lifecycle_generation: 1,
                    lifecycle: ModelLifecycleObservation::Unavailable as i32,
                    workload_process: process as i32,
                    binding_readiness: ModelBindingReadiness::NotReady as i32,
                    accelerator_memory: Some(attributed_memory("worker-node", 2 * GIB)),
                    ..Default::default()
                }]));
            let record = CurrentModelDeployment {
                workload_process: process as i32,
                ..node_record("model", ModelDeploymentStatus::Unavailable, Some(1))
            };
            let projected = super::project_snapshot(&snapshot, vec![record], &coordinator)
                .expect("list projection")
                .remove(0);
            device_pool(&target, &inventory, projected, RESERVED + 2 * GIB)
        };
        let measured = Segment {
            source: SegmentSource::Measured,
            workload: Some(WorkloadKey::inference("model")),
            bytes: 2 * GIB,
        };

        // Its process exists: it counts the larger of its estimate and its measured use.
        assert_eq!(
            preview(ModelWorkloadProcess::Present),
            (
                Some(GIB),
                vec![
                    measured.clone(),
                    Segment {
                        source: SegmentSource::Claimed,
                        workload: Some(WorkloadKey::inference("model")),
                        bytes: GIB,
                    }
                ]
            )
        );

        // Its process is gone: only the use still measured for it counts.
        assert_eq!(
            preview(ModelWorkloadProcess::Absent),
            (Some(0), vec![measured])
        );
    }

    /// Sets the unsigned engine parameter `parameter_id` of a snapshot to `value`.
    fn set_unsigned(
        local: &mut ResolvedLocalModelDeploymentSnapshot,
        parameter_id: &str,
        value: u64,
    ) {
        for parameter in &mut local
            .engine_parameter_values
            .as_mut()
            .expect("values")
            .values
        {
            if parameter.parameter_id == parameter_id {
                parameter.value = Some(parameter_value::Value::UnsignedInteger(value));
            }
        }
    }

    fn node_deployment(
        id: &str,
        lifecycle_generation: u64,
        desired_state: ModelDeploymentDesiredState,
    ) -> ModelDeploymentDeclaration {
        let mut deployment = test_desired_deployment("fixture-model", desired_state);
        deployment.model_deployment_id = id.to_owned();
        deployment.lifecycle_generation = lifecycle_generation;
        let placement = deployment.placement.as_mut().expect("placement");
        placement.site_node_id = "worker-node".to_owned();
        placement.execution_target_id = "worker-target".to_owned();
        deployment
    }

    fn node_snapshot(deployments: Vec<ModelDeploymentDeclaration>) -> ModelSiteSnapshot {
        ModelSiteSnapshot {
            site_id: "site-one".to_owned(),
            execution_targets: vec![node_target("worker-target")],
            deployments,
        }
    }

    fn node_target(id: &str) -> ExecutionTarget {
        ExecutionTarget {
            execution_target_id: id.to_owned(),
            site_node_id: "worker-node".to_owned(),
            ..Default::default()
        }
    }

    fn node_record(
        id: &str,
        status: ModelDeploymentStatus,
        reconciled_lifecycle_generation: Option<u64>,
    ) -> CurrentModelDeployment {
        let mut record = current_deployment(id);
        record.reconciled_lifecycle_generation = reconciled_lifecycle_generation;
        let state = record.state.as_mut().expect("state");
        state.status = status as i32;
        state.status_message = crate::model::deployment_state::status_message(status).to_owned();
        record
    }

    /// Sizes `deployment` at 3 GiB on a dedicated GPU, claimed while running when
    /// `claim_while_running` is set, and places it alone on a Docker target of `worker-node`, whose
    /// NVIDIA `GPU-0` holds 32 GiB. Returns the target, its capabilities and the snapshot.
    fn sized_on_gpu(
        mut deployment: ModelDeploymentDeclaration,
        claim_while_running: bool,
    ) -> (
        ExecutionTarget,
        dotcore_site::node::target_inventory::TargetCapabilityInventory,
        ModelSiteSnapshot,
    ) {
        use dotcore_proto::dotcore::{
            model::v1::ResolvedSizing, observation::v1::AcceleratorMemoryArchitecture,
        };
        use dotcore_site::node::target_inventory::{
            NodeAcceleratorObservation, RuntimePlatformObservation, TargetCapabilityReconciler,
        };

        const GIB: u64 = 1 << 30;
        let target = ExecutionTarget {
            accelerator_device_ids: vec!["0".to_owned()],
            platform: Some(dotcore_domain::ExecutionPlatform::linux_amd64().to_oci_platform()),
            runtime_binding: Some(
                crate::model::engine::test_support::docker_model_runtime_binding(),
            ),
            ..node_target("worker-target")
        };
        let inventory = TargetCapabilityReconciler::reconcile_now(
            [&target],
            [RuntimePlatformObservation::available(
                "worker-target",
                dotcore_domain::ExecutionPlatform::linux_amd64(),
            )],
            [
                NodeAcceleratorObservation::nvidia("worker-node", "580.173.02")
                    .with_device_memory("GPU-0", Some(32 * GIB), None)
                    .with_host_memory(64 * GIB, 64 * GIB),
            ],
        );
        match deployment
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.source.as_mut())
        {
            Some(ModelDeploymentSource::Local(local)) => {
                local.sizing = Some(ResolvedSizing {
                    accelerator_memory_bytes: Some(3 * GIB),
                    claim_while_running,
                    ..Default::default()
                });
                local
                    .selected_target
                    .as_mut()
                    .expect("selected target")
                    .accelerator_memory_architecture =
                    AcceleratorMemoryArchitecture::Dedicated as i32;
            }
            _ => panic!("fixture snapshot is local"),
        }
        let snapshot = ModelSiteSnapshot {
            execution_targets: vec![target.clone()],
            ..node_snapshot(vec![deployment])
        };
        (target, inventory, snapshot)
    }

    /// Builds a coordinator holding a Connected `worker-node`. Its accepted status, if any, lists
    /// `reported` deployment generations against a view that a later publication has replaced.
    fn node_coordinator(reported: Option<&[(&str, u64)]>) -> ManagerNodeControlCoordinator {
        node_coordinator_reporting(reported.map(|reported| {
            reported
                .iter()
                .map(|(id, lifecycle_generation)| PrivateModelDeploymentStatus {
                    model_deployment_id: (*id).to_owned(),
                    lifecycle_generation: *lifecycle_generation,
                    accelerator_memory: Some(reported_memory()),
                    started_context: Some(reported_started_context()),
                    ..Default::default()
                })
                .collect()
        }))
    }

    /// Builds a coordinator holding a Connected `worker-node`. Its accepted status, if any, lists
    /// the `reported` deployment statuses against a view that a later publication has replaced.
    fn node_coordinator_reporting(
        reported: Option<Vec<PrivateModelDeploymentStatus>>,
    ) -> ManagerNodeControlCoordinator {
        let session = ManagerSession::parse("a".repeat(32)).expect("manager session");
        let incarnation = NodeIncarnation::parse("1".repeat(32)).expect("incarnation");
        let coordinator = ManagerNodeControlCoordinator::on_system_clock(session.clone());
        coordinator
            .register_observation(
                &NodeObservation {
                    site_id: "site-one".to_owned(),
                    node_id: "worker-node".to_owned(),
                    incarnation_id: incarnation.as_str().to_owned(),
                    revision: 1,
                    observation_configuration_sha256: "0".repeat(64),
                    ..Default::default()
                },
                AcceptedNodeObservationInput {
                    node_id: "worker-node".to_owned(),
                    incarnation: incarnation.clone(),
                    revision: 1,
                    snapshot: Default::default(),
                    observation_configuration_sha256: NodeObservationConfigurationDigest::parse(
                        "0".repeat(64),
                    )
                    .expect("configuration digest"),
                    received_at: Default::default(),
                    private_port: None,
                },
            )
            .expect("registered node");
        let publish = |target_id: &str| {
            coordinator
                .publish_view_for_test(
                    "worker-node",
                    &incarnation,
                    PublishedViewInput {
                        site_id: "site-one".to_owned(),
                        projection: NodeViewProjection::new(
                            vec![node_target(target_id)],
                            Vec::new(),
                        )
                        .expect("node view"),
                    },
                )
                .expect("published view")
        };
        let view = publish("worker-target");
        if let Some(deployments) = reported {
            coordinator
                .accept_status(
                    "worker-node",
                    &incarnation,
                    &NodeControllerStatus {
                        view: Some(view),
                        status_sequence: 1,
                        sections: vec![ControllerStatusSection {
                            payload: Some(controller_status_section::Payload::Model(
                                ModelControllerStatusSection {
                                    deployments,
                                    cleanup_evidence: Vec::new(),
                                },
                            )),
                        }],
                    },
                    |_| {
                        Ok::<_, ()>(NodeControllerStatusAcceptance {
                            accepted_status_sequence: 1,
                            receipts: Vec::new(),
                        })
                    },
                )
                .expect("accepted status");
        }
        publish("worker-target-added");
        coordinator
    }

    /// Makes `node_coordinator`'s node reject the view last published to it with `code`.
    fn reject_published_view(
        coordinator: &ManagerNodeControlCoordinator,
        code: DesiredViewRejectionCode,
    ) {
        let incarnation = NodeIncarnation::parse("1".repeat(32)).expect("incarnation");
        // Publishing the same projection again keeps its revision and returns its reference.
        let view = coordinator
            .publish_view_for_test(
                "worker-node",
                &incarnation,
                PublishedViewInput {
                    site_id: "site-one".to_owned(),
                    projection: NodeViewProjection::new(
                        vec![node_target("worker-target-added")],
                        Vec::new(),
                    )
                    .expect("node view"),
                },
            )
            .expect("published view");
        coordinator
            .reject_view_for_test("worker-node", &incarnation, view, code)
            .expect("rejection acknowledgement");
    }

    /// Memory every status of `node_coordinator` reports: usage on the node's device.
    #[test]
    fn node_hosted_projection_uses_the_reported_observation_else_a_stable_unavailable_code() {
        use dotcore_proto::dotcore::{
            deployment::v1::{AcceleratorMemoryUnavailable, accelerator_memory_observation},
            model::v1::ModelDeploymentState,
        };

        use super::{node_hosted_projection, not_applicable};
        use crate::model::realizer::accelerator_memory::tests::{desired, target};

        let ready = ModelDeploymentState {
            status: ModelDeploymentStatus::Ready as i32,
            ..Default::default()
        };
        let reported = reported_memory();
        assert_eq!(
            node_hosted_projection(&desired(), &ready, Some(&target()), Some(reported.clone())),
            reported
        );

        let expected = AcceleratorMemoryObservation {
            observed_at: None,
            refresh: None,
            result: Some(accelerator_memory_observation::Result::Unavailable(
                AcceleratorMemoryUnavailable {
                    code: "NODE_STATUS_UNAVAILABLE".to_owned(),
                    message:
                        "The hosting node has not reported current status for this deployment."
                            .to_owned(),
                },
            )),
        };
        for status in [
            ModelDeploymentStatus::Ready,
            ModelDeploymentStatus::Loading,
            ModelDeploymentStatus::Unavailable,
        ] {
            let state = ModelDeploymentState {
                status: status as i32,
                ..Default::default()
            };
            assert_eq!(
                node_hosted_projection(&desired(), &state, Some(&target()), None),
                expected,
                "{status:?}"
            );
        }
        let paused = ModelDeploymentState {
            status: ModelDeploymentStatus::Paused as i32,
            ..Default::default()
        };
        assert_eq!(
            node_hosted_projection(&desired(), &paused, Some(&target()), None),
            not_applicable()
        );
    }

    fn reported_memory() -> AcceleratorMemoryObservation {
        use dotcore_proto::dotcore::deployment::v1::{
            AcceleratorMemoryDeviceUsage, AcceleratorMemoryUsageSet, accelerator_memory_observation,
        };

        AcceleratorMemoryObservation {
            observed_at: Some(dotcore_proto::google::protobuf::Timestamp {
                seconds: 10,
                nanos: 0,
            }),
            refresh: None,
            result: Some(accelerator_memory_observation::Result::Available(
                AcceleratorMemoryUsageSet {
                    devices: vec![AcceleratorMemoryDeviceUsage {
                        managed_node_id: "worker-node".to_owned(),
                        device_id: "GPU-a".to_owned(),
                        used_memory_bytes: 1024,
                    }],
                },
            )),
        }
    }

    /// Context every status of `node_coordinator` reports its engine started with.
    fn reported_started_context() -> StartedContext {
        StartedContext {
            total_context_tokens: Some(16_384),
            context_tokens_per_request: Some(16_384),
            shared_context_contention: false,
            overcommit: None,
        }
    }

    fn listed_statuses(listed: &[ProjectedDeployment]) -> Vec<(ModelDeploymentStatus, &str)> {
        listed
            .iter()
            .map(|projected| {
                let state = projected.deployment.state.as_ref().expect("state");
                (
                    ModelDeploymentStatus::try_from(state.status).expect("status"),
                    state.status_message.as_str(),
                )
            })
            .collect()
    }
}
