//! Model service projection of desired deployments and current state.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock, Weak},
};

use dotcore_catalog::shared_parameters::TOTAL_CONTEXT_PARAMETER_ID;
use dotcore_proto::dotcore::{
    deployment::v1::AcceleratorMemoryObservation,
    model::v1::{
        ListModelDeploymentsResponse, ModelDeployment, ModelDeploymentDeclaration,
        ModelDeploymentIntent, ModelDeploymentState, ModelDeploymentStatus, StartedContext,
        StartedContextAdvisory, model_deployment_snapshot::Source as ModelDeploymentSource,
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

use crate::hardware::attribution::{node_status_unavailable, not_applicable};
use crate::inference::memory_mode::MemoryMode;
use crate::inference::unsigned_parameter_value;
use crate::model::controller::{
    ModelLifecycleError,
    state::{configuration, current_error, desired_error, desired_state},
};
use crate::model::realizer::accelerator_memory::deployment_scope;
use crate::model::state::CurrentStateRepository;
use crate::model::{
    engine::started_context::{overcommit_message, started_overcommit},
    state::retain_start_steps,
};

/// Reads an inference controller's projected deployments as the list read does, without waiting
/// for a lifecycle operation and without keeping the controller alive, so a source the controller
/// itself holds can read it. Once the controller is gone, it reads no deployment.
#[derive(Clone)]
pub(crate) struct DeploymentProjection {
    controller: Weak<dyn ProjectsDeployments>,
    status_changes: Arc<StatusChangeObservers>,
}

impl DeploymentProjection {
    /// Projects the controller's deployments; a deployment being created or removed may be missing
    /// or still listed until the next read.
    pub(crate) fn deployments(&self) -> Result<Vec<ModelDeployment>, ModelLifecycleError> {
        match self.controller.upgrade() {
            Some(controller) => controller.deployments(),
            None => Ok(Vec::new()),
        }
    }

    /// Registers `observer`, called each time a hosting node's report changes a deployment's
    /// observed state, such as when it reports paused or failed. Observers only signal; they read
    /// the projection afterwards, never from inside the call.
    pub(crate) fn register_status_observer(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        self.status_changes.register(observer);
    }
}

/// Observers told when a node's report changed a deployment's observed state.
#[derive(Default)]
pub(in crate::model) struct StatusChangeObservers {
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
    pub(in crate::model) fn notify(&self) {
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

#[expect(
    private_bounds,
    reason = "the public selected controller alias retains private owner-specific repository ports"
)]
impl<D, S> crate::model::owner::InferenceController<D, S>
where
    D: crate::model::controller::DesiredDeploymentRepository + 'static,
    S: CurrentStateRepository + 'static,
{
    /// Returns a reader of this controller's projected deployments that doesn't keep it alive.
    pub(crate) fn deployment_projection(&self) -> DeploymentProjection {
        let inner: Weak<crate::model::owner::ManagerInferenceControllerInner<D, S>> =
            Arc::downgrade(&self.inner);
        DeploymentProjection {
            controller: inner,
            status_changes: Arc::clone(&self.inner.status_changes),
        }
    }
}

/// A controller whose deployments a [`DeploymentProjection`] reads.
trait ProjectsDeployments: Send + Sync {
    fn deployments(&self) -> Result<Vec<ModelDeployment>, ModelLifecycleError>;
}

impl<D, S> ProjectsDeployments for crate::model::owner::ManagerInferenceControllerInner<D, S>
where
    D: crate::model::controller::DesiredDeploymentRepository,
    S: CurrentStateRepository,
{
    fn deployments(&self) -> Result<Vec<ModelDeployment>, ModelLifecycleError> {
        Ok(self.public_projection()?.deployments)
    }
}

impl<D, S> crate::model::owner::ManagerInferenceControllerInner<D, S>
where
    D: crate::model::controller::DesiredDeploymentRepository,
    S: CurrentStateRepository,
{
    /// Projects one deployment with the given state, as a lifecycle operation answers it.
    pub(in crate::model) fn project_deployment(
        &self,
        desired: &ModelDeploymentDeclaration,
        state: ModelDeploymentState,
    ) -> Result<ModelDeployment, ModelLifecycleError> {
        let site = self.desired.declaration_snapshot().map_err(desired_error)?;
        let remote_status = self.remote_status();
        let evidence = node_status_evidence(std::slice::from_ref(desired), remote_status.as_ref());
        let node = evidence.get(desired.model_deployment_id.as_str());
        let mut deployment = desired_deployment(desired, state.clone())?;
        deployment.accelerator_memory = accelerator_memory(
            desired,
            &state,
            placed_target(&site.execution_targets, desired),
            node,
        );
        project_started_context(&mut deployment, desired, node);
        Ok(deployment)
    }

    pub(in crate::model) fn public_projection(
        &self,
    ) -> Result<ListModelDeploymentsResponse, ModelLifecycleError> {
        let desired = self.desired.declaration_snapshot().map_err(desired_error)?;
        let current = self.state.snapshot().map_err(current_error)?;
        project_snapshot(
            &desired,
            current.model_deployments,
            self.remote_status().as_ref(),
        )
    }

    fn remote_status(&self) -> Option<ManagerNodeControlCoordinator> {
        self.remote_status
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

fn project_snapshot(
    desired_snapshot: &ModelSiteSnapshot,
    current: Vec<dotcore_proto::dotcore::model::v1::CurrentModelDeployment>,
    remote_status: Option<&ManagerNodeControlCoordinator>,
) -> Result<ListModelDeploymentsResponse, ModelLifecycleError> {
    let records = current
        .into_iter()
        .map(|value| (value.model_deployment_id.clone(), value))
        .collect::<BTreeMap<_, _>>();
    let node_evidence = node_status_evidence(&desired_snapshot.deployments, remote_status);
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
                            let mut state = crate::model::controller::state::unavailable_state(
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
            let mut deployment = desired_deployment(desired, state.clone())?;
            deployment.accelerator_memory = accelerator_memory(
                desired,
                &state,
                placed_target(&desired_snapshot.execution_targets, desired),
                node,
            );
            project_started_context(&mut deployment, desired, node);
            Ok::<_, ModelLifecycleError>(deployment)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ListModelDeploymentsResponse { deployments })
}

/// Projects one deployment's accelerator memory as its hosting node reported it.
fn accelerator_memory(
    desired: &ModelDeploymentDeclaration,
    state: &ModelDeploymentState,
    target: Option<&ExecutionTarget>,
    node: Option<&ModelStatusEvidence>,
) -> Option<AcceleratorMemoryObservation> {
    Some(node_hosted_projection(
        desired,
        state,
        target,
        node.and_then(|node| node.accelerator_memory.clone()),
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

/// Projects the context the hosting node reports its engine started with, whether it is
/// overcommitted, and the advisory of a by-context deployment whose engine holds less total context
/// than it resolved.
fn project_started_context(
    deployment: &mut ModelDeployment,
    desired: &ModelDeploymentDeclaration,
    node: Option<&ModelStatusEvidence>,
) {
    deployment.started_context = node.and_then(|node| node.started_context).map(|started| {
        let local = desired
            .snapshot
            .as_ref()
            .and_then(|snapshot| match &snapshot.source {
                Some(ModelDeploymentSource::Local(local)) => Some(local),
                _ => None,
            });
        StartedContext {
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
/// deployment ID. Without a coordinator no node evidence exists, so each such deployment is
/// Unavailable. Upstream deployments have no placement and no entry.
fn node_status_evidence<'a>(
    deployments: &'a [ModelDeploymentDeclaration],
    remote_status: Option<&ManagerNodeControlCoordinator>,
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
    let evidence = match remote_status {
        Some(coordinator) if !hosted.is_empty() => coordinator.model_status_evidence(&hosted),
        _ => vec![
            ModelStatusEvidence {
                evidence: DeploymentStatusEvidence::Unavailable,
                accelerator_memory: None,
                started_context: None,
            };
            hosted.len()
        ],
    };
    hosted
        .iter()
        .map(|deployment| deployment.deployment_id)
        .zip(evidence)
        .collect()
}

/// Projects controller-owned desired intent and current state for model service reads.
pub(super) fn desired_deployment(
    desired: &ModelDeploymentDeclaration,
    state: ModelDeploymentState,
) -> Result<ModelDeployment, ModelLifecycleError> {
    let desired_state = desired_state(desired)?;
    Ok(ModelDeployment {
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
            .then(|| desired.upstream_desired_configuration.clone())
            .flatten()
        }),
        accelerator_memory: None,
        node_resolved_launch_identities: desired.node_resolved_launch_identities.clone(),
        started_context: None,
        started_context_advisory: None,
    })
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
            crate::model::controller::state::pausing_state(Some(&state))
        }
        dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState::Teardown
            if !matches!(
                ModelDeploymentStatus::try_from(state.status),
                Ok(ModelDeploymentStatus::Unloading | ModelDeploymentStatus::Failed)
            ) =>
        {
            crate::model::controller::state::unloading_state(Some(&state))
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
                UpstreamModelDesiredConfiguration,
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
        controller::{
            InferenceController,
            test_support::{TestCurrent, TestDesired, current_deployment, test_desired_deployment},
        },
        engine::started_context::overcommit_message,
    };

    #[test]
    fn local_deployments_omit_upstream_configuration() {
        let mut desired =
            test_desired_deployment("local-model", ModelDeploymentDesiredState::Present);
        desired.upstream_desired_configuration = Some(UpstreamModelDesiredConfiguration {
            api_key: "must-not-project".to_owned(),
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
        super::CurrentStateRepository::upsert(&current, retained_ready, None)
            .expect("retained remote Ready state");
        let controller = InferenceController::new(
            desired,
            current,
            crate::model::controller::test_support::test_target_capability_source(),
            Timing::test().model,
            Arc::new(SystemClock),
        )
        .expect("model owner");

        let projected = controller
            .inner
            .public_projection()
            .expect("public projection");
        assert_eq!(projected.deployments.len(), 1);
        assert_eq!(
            projected.deployments[0].model_deployment_id,
            "remote-deployment"
        );
        assert_eq!(
            projected.deployments[0]
                .state
                .as_ref()
                .expect("state")
                .status,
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
        let resuming = crate::model::controller::state::resuming_state(3);
        let records = vec![
            node_record("steady", ModelDeploymentStatus::Ready, Some(1)),
            node_record("pausing", ModelDeploymentStatus::Pausing, None),
            CurrentModelDeployment {
                state: Some(resuming),
                ..node_record("resuming", ModelDeploymentStatus::Loading, None)
            },
        ];

        let listed = super::project_snapshot(&snapshot, records, Some(&coordinator))
            .expect("list projection");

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
            super::project_snapshot(&snapshot, records(), Some(&coordinator))
                .expect("list projection")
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

        let listed = super::project_snapshot(&snapshot, records, Some(&coordinator))
            .expect("list projection");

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
            Some(&node_coordinator(None)),
        )
        .expect("list projection");

        assert_eq!(
            listed_statuses(&listed),
            [(ModelDeploymentStatus::Unavailable, "Unavailable")]
        );
        let projected = &listed.deployments[0];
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
            Some(&node_coordinator(Some(&[
                ("downloading", 2),
                ("warming", 2),
            ]))),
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
            projected.deployments[0]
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
        let memory = |coordinator: Option<&ManagerNodeControlCoordinator>| {
            super::project_snapshot(&snapshot, records.clone(), coordinator)
                .expect("list projection")
                .deployments[0]
                .accelerator_memory
                .clone()
        };

        assert_eq!(
            memory(Some(&node_coordinator(Some(&[("ready", 1)])))),
            Some(reported_memory())
        );
        // Without current node status, memory reads as unavailable with no refresh state, never
        // as a pending refresh.
        assert_eq!(
            memory(None),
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
        let projected = |coordinator: Option<&ManagerNodeControlCoordinator>| {
            super::project_snapshot(&snapshot, records.clone(), coordinator)
                .expect("list projection")
                .deployments
                .into_iter()
                .map(|deployment| {
                    (
                        deployment.started_context,
                        deployment.started_context_advisory,
                    )
                })
                .collect::<Vec<_>>()
        };

        // The node's engines all started with a 16,384-token total, as each request's context;
        // the by-context deployment resolved 32,768. Four parallel requests can't all hold that
        // context at once, so they are overcommitted, with the engine's consequence; one can.
        let overcommitted = StartedContext {
            overcommit: Some(overcommit_message(FullPool::ActiveRequestsFail)),
            ..reported_started_context()
        };
        assert_eq!(
            projected(Some(&node_coordinator(Some(&ids.map(|id| (id, 1)))))),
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
        assert_eq!(projected(None), [(None, None); 4]);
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
        state.status_message = crate::model::controller::state::status_message(status).to_owned();
        record
    }

    /// Builds a coordinator holding a Connected `worker-node`. Its accepted status, if any, lists
    /// `reported` deployment generations against a view that a later publication has replaced.
    fn node_coordinator(reported: Option<&[(&str, u64)]>) -> ManagerNodeControlCoordinator {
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
        if let Some(reported) = reported {
            let deployments = reported
                .iter()
                .map(|(id, lifecycle_generation)| PrivateModelDeploymentStatus {
                    model_deployment_id: (*id).to_owned(),
                    lifecycle_generation: *lifecycle_generation,
                    accelerator_memory: Some(reported_memory()),
                    started_context: Some(reported_started_context()),
                    ..Default::default()
                })
                .collect();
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
            overcommit: None,
        }
    }

    fn listed_statuses(
        listed: &super::ListModelDeploymentsResponse,
    ) -> Vec<(ModelDeploymentStatus, &str)> {
        listed
            .deployments
            .iter()
            .map(|deployment| {
                let state = deployment.state.as_ref().expect("state");
                (
                    ModelDeploymentStatus::try_from(state.status).expect("status"),
                    state.status_message.as_str(),
                )
            })
            .collect()
    }
}
