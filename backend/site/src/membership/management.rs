//! The membership management API: starts a join and hands out its token, streams each join's
//! state, takes the operator's approve, reject and cancel decisions, and removes a machine or
//! previews its removal.
//!
//! It projects the join registry and the node removal onto the wire. A watch sends the join's
//! current state first, then every change, a heartbeat after a quiet interval, and ends once the
//! join has ended. A removal answers with what it changed, what it would change, or why it was
//! refused; only a failure to record it is an error.

use std::{pin::Pin, sync::Arc, time::Duration};

use dotcore_domain::clock::Clock;
use dotcore_proto::{
    dotcore::site::v1::{
        ApproveJoinRequest, ApproveJoinResponse, CancelJoinRequest, CancelJoinResponse,
        ExecutionTarget, ExecutionTargetWorkloadKind,
        FingerprintPattern as ProtoFingerprintPattern, FingerprintPatternColor,
        JoinAttemptOutcome as ProtoAttemptOutcome, JoinAwaitingApproval, JoinCommitted, JoinFailed,
        JoinHostSource as ProtoHostSource, JoinNewNode, JoinProposal as ProtoProposal,
        JoinProposedTarget, JoinRejoin, JoinState, JoinTargetRuntime, JoinWaiting,
        MachineRemovalDeployment, MachineRemovalDeploymentKind, MachineRemovalPlan,
        MachineRemovalRefusal, MachineRemovalRefusalReason, MachineRemovalRoute,
        NativeWorkloadLifetime, RejectJoinRequest, RejectJoinResponse, RemoveMachineRequest,
        RemoveMachineResponse, StartJoinRequest, StartJoinResponse, WatchJoinRequest,
        WatchJoinResponse, application_runtime_binding, execution_target, join_attempt_outcome,
        join_proposal, join_state, model_runtime_binding, remove_machine_response,
        site_membership_service_server::{SiteMembershipService, SiteMembershipServiceServer},
        watch_join_response,
    },
    google::protobuf::{Empty, Timestamp},
};
use futures_util::{Stream, stream};
use tokio::task;
use tonic::{Request, Response, Status};
use tracing::warn;

use super::{
    DeploymentKind, MachineRemoval, MachineRemovalError, MachineRemovalOutcome, NodeRemovalError,
    NodeRemovalPlan, PlacedDeployment,
    join::{
        FingerprintColor, FingerprintPattern, JoinAttemptOutcome, JoinHostSource, JoinRegistry,
        JoinRegistryError, JoinReview, JoinStatus, JoinWatch, ReviewedJoin,
    },
};

/// The management service over the site manager's join registry and node removal.
pub struct MembershipManagementService {
    registry: JoinRegistry,
    removal: Arc<MachineRemoval>,
    clock: Arc<dyn Clock>,
    heartbeat_interval: Duration,
}

impl MembershipManagementService {
    /// Serves `registry` and `removal`, sending a heartbeat on a join watch quiet for
    /// `heartbeat_interval` on `clock`.
    pub fn new(
        registry: JoinRegistry,
        removal: MachineRemoval,
        clock: Arc<dyn Clock>,
        heartbeat_interval: Duration,
    ) -> Self {
        Self {
            registry,
            removal: Arc::new(removal),
            clock,
            heartbeat_interval,
        }
    }

    pub fn into_server(self) -> SiteMembershipServiceServer<Self> {
        SiteMembershipServiceServer::new(self)
    }
}

type JoinStateStream = Pin<Box<dyn Stream<Item = Result<WatchJoinResponse, Status>> + Send>>;

#[tonic::async_trait]
impl SiteMembershipService for MembershipManagementService {
    type WatchJoinStream = JoinStateStream;

    async fn start_join(
        &self,
        _request: Request<StartJoinRequest>,
    ) -> Result<Response<StartJoinResponse>, Status> {
        let started = self.registry.start().await.map_err(registry_status)?;
        Ok(Response::new(StartJoinResponse {
            join_id: started.join_id,
            token: started.token.encode(),
            expires_at: Some(timestamp(started.expires_at)),
        }))
    }

    async fn watch_join(
        &self,
        request: Request<WatchJoinRequest>,
    ) -> Result<Response<Self::WatchJoinStream>, Status> {
        let watch = self
            .registry
            .watch(&request.into_inner().join_id)
            .map_err(registry_status)?;
        Ok(Response::new(state_stream(
            watch,
            Arc::clone(&self.clock),
            self.heartbeat_interval,
        )))
    }

    async fn approve_join(
        &self,
        request: Request<ApproveJoinRequest>,
    ) -> Result<Response<ApproveJoinResponse>, Status> {
        let request = request.into_inner();
        self.registry
            .approve(&request.join_id, &request.proposal_id)
            .map_err(registry_status)?;
        Ok(Response::new(ApproveJoinResponse {}))
    }

    async fn reject_join(
        &self,
        request: Request<RejectJoinRequest>,
    ) -> Result<Response<RejectJoinResponse>, Status> {
        let request = request.into_inner();
        self.registry
            .reject(&request.join_id, &request.proposal_id)
            .map_err(registry_status)?;
        Ok(Response::new(RejectJoinResponse {}))
    }

    async fn cancel_join(
        &self,
        request: Request<CancelJoinRequest>,
    ) -> Result<Response<CancelJoinResponse>, Status> {
        self.registry
            .cancel(&request.into_inner().join_id)
            .map_err(registry_status)?;
        Ok(Response::new(CancelJoinResponse {}))
    }

    async fn remove_machine(
        &self,
        request: Request<RemoveMachineRequest>,
    ) -> Result<Response<RemoveMachineResponse>, Status> {
        let request = request.into_inner();
        if request.node_id.is_empty() {
            return Err(Status::invalid_argument("a node id is required"));
        }
        let removal = Arc::clone(&self.removal);
        // The removal writes and syncs site.yaml.
        let removed = task::spawn_blocking(move || {
            removal.remove(
                &request.node_id,
                request.forget_deployments,
                request.validate_only,
            )
        })
        .await
        .map_err(|error| {
            warn!(event_kind = "site_node_removal", outcome = "failed", error = %error, "Node removal task ended without an answer");
            Status::internal("node removal failed")
        })?;
        let outcome = match removed {
            Ok(MachineRemovalOutcome::Removed(plan)) => {
                remove_machine_response::Outcome::Removed(removal_plan(&plan))
            }
            Ok(MachineRemovalOutcome::WouldRemove(plan)) => {
                remove_machine_response::Outcome::WouldRemove(removal_plan(&plan))
            }
            Ok(MachineRemovalOutcome::AlreadyRemoved) => {
                remove_machine_response::Outcome::AlreadyRemoved(Empty {})
            }
            Err(error) => remove_machine_response::Outcome::Refused(removal_refusal(error)?),
        };
        Ok(Response::new(RemoveMachineResponse {
            outcome: Some(outcome),
        }))
    }
}

/// Projects what a removal changes as the management API reports it.
pub fn removal_plan(plan: &NodeRemovalPlan) -> MachineRemovalPlan {
    MachineRemovalPlan {
        node_id: plan.node.node_id.clone(),
        display_name: plan.node.display_name.clone(),
        execution_target_ids: plan
            .execution_targets
            .iter()
            .map(|target| target.execution_target_id.clone())
            .collect(),
        forgotten_deployments: plan
            .forgotten_deployments
            .iter()
            .map(removal_deployment)
            .collect(),
        deleted_routes: plan
            .deleted_routes
            .iter()
            .map(|route| MachineRemovalRoute {
                inference_route_id: route.id.clone(),
                name: route.name.clone(),
            })
            .collect(),
    }
}

/// Projects a refused removal as an outcome, and a removal that failed to be recorded as an
/// error status.
fn removal_refusal(error: MachineRemovalError) -> Result<MachineRemovalRefusal, Status> {
    let message = error.to_string();
    let refusal = |reason: MachineRemovalRefusalReason| MachineRemovalRefusal {
        reason: reason as i32,
        message: message.clone(),
        ..MachineRemovalRefusal::default()
    };
    match &error {
        MachineRemovalError::Refused(NodeRemovalError::ManagerNode { .. }) => {
            Ok(refusal(MachineRemovalRefusalReason::Manager))
        }
        MachineRemovalError::Refused(NodeRemovalError::PlacedDeployments {
            deployments, ..
        }) => Ok(MachineRemovalRefusal {
            deployments: deployments.iter().map(removal_deployment).collect(),
            ..refusal(MachineRemovalRefusalReason::DeploymentsPlaced)
        }),
        MachineRemovalError::Refused(NodeRemovalError::RouteConflicts {
            shared_routes,
            linked_applications,
            ..
        }) => Ok(MachineRemovalRefusal {
            shared_route_names: shared_routes.clone(),
            linked_application_names: linked_applications
                .iter()
                .map(|application| application.application_deployment_name.clone())
                .collect(),
            ..refusal(MachineRemovalRefusalReason::RouteConflict)
        }),
        MachineRemovalError::Refused(
            NodeRemovalError::InvalidSite(_) | NodeRemovalError::AmbiguousNode { .. },
        ) => Ok(refusal(MachineRemovalRefusalReason::InvalidSite)),
        MachineRemovalError::Connected { .. } => {
            Ok(refusal(MachineRemovalRefusalReason::Connected))
        }
        MachineRemovalError::Refused(_)
        | MachineRemovalError::Failed(_)
        | MachineRemovalError::OutcomeUncertain(_) => {
            warn!(event_kind = "site_node_removal", outcome = "failed", error = %dotcore_domain::diagnostic::diagnostic_chain(&error), "Site manager could not record a node removal");
            Err(Status::unavailable(match error {
                MachineRemovalError::OutcomeUncertain(_) => {
                    "node removal outcome is uncertain; retry the removal"
                }
                _ => "node removal could not be recorded; the site still has the machine",
            }))
        }
    }
}

/// Projects one deployment placed on a removed node.
fn removal_deployment(deployment: &PlacedDeployment) -> MachineRemovalDeployment {
    MachineRemovalDeployment {
        kind: match deployment.kind {
            DeploymentKind::Model => MachineRemovalDeploymentKind::Model,
            DeploymentKind::Application => MachineRemovalDeploymentKind::Application,
        } as i32,
        deployment_id: deployment.id.clone(),
        name: deployment.name.clone(),
        tearing_down: deployment.state == "teardown",
    }
}

/// Sends the join's current state, then each change or a heartbeat after a quiet interval, and
/// ends after a final state.
fn state_stream(
    watch: JoinWatch,
    clock: Arc<dyn Clock>,
    heartbeat_interval: Duration,
) -> JoinStateStream {
    Box::pin(stream::unfold(Some((watch, true)), move |next| {
        let clock = Arc::clone(&clock);
        async move {
            let (mut watch, first) = next?;
            let status = if first {
                watch.status()
            } else {
                tokio::select! {
                    status = watch.changed() => status,
                    () = clock.sleep(heartbeat_interval) => {
                        let heartbeat = WatchJoinResponse {
                            event: Some(watch_join_response::Event::Heartbeat(Empty {})),
                        };
                        return Some((Ok(heartbeat), Some((watch, false))));
                    }
                }
            };
            let message = WatchJoinResponse {
                event: Some(watch_join_response::Event::State(join_state(&status))),
            };
            let next = (!status.is_final()).then_some((watch, false));
            Some((Ok(message), next))
        }
    }))
}

/// Projects a join's state onto the wire.
fn join_state(status: &JoinStatus) -> JoinState {
    let state = match status {
        JoinStatus::Waiting { last_attempt } => join_state::State::Waiting(JoinWaiting {
            last_attempt: last_attempt.as_ref().map(|attempt| ProtoAttemptOutcome {
                outcome: Some(match &attempt.outcome {
                    JoinAttemptOutcome::Rejected => {
                        join_attempt_outcome::Outcome::Rejected(Empty {})
                    }
                    JoinAttemptOutcome::Failed(reason) => {
                        join_attempt_outcome::Outcome::Failed(reason.clone())
                    }
                }),
                at: Some(timestamp(attempt.at)),
            }),
        }),
        JoinStatus::AwaitingApproval {
            proposal_id,
            review,
        } => join_state::State::AwaitingApproval(JoinAwaitingApproval {
            proposal_id: proposal_id.clone(),
            proposal: Some(proposal(review)),
        }),
        JoinStatus::Committed(joined) => join_state::State::Committed(JoinCommitted {
            node_id: joined.node_id.clone(),
        }),
        JoinStatus::Cancelled => join_state::State::Cancelled(Empty {}),
        JoinStatus::Expired => join_state::State::Expired(Empty {}),
        JoinStatus::Failed { reason } => join_state::State::Failed(JoinFailed {
            reason: reason.clone(),
        }),
    };
    JoinState { state: Some(state) }
}

/// Projects what the operator reviews onto the wire.
fn proposal(review: &JoinReview) -> ProtoProposal {
    let (display_name, kind) = match &review.request {
        ReviewedJoin::New(proposal) => (
            proposal.display_name.clone(),
            join_proposal::Kind::NewNode(JoinNewNode {
                targets: review.targets.iter().map(proposed_target).collect(),
            }),
        ),
        ReviewedJoin::Rejoin(rejoin) => (
            rejoin.declared.display_name.clone(),
            join_proposal::Kind::Rejoin(JoinRejoin {
                previous_host: rejoin.declared.host.clone(),
                previous_manager_host: rejoin.declared.manager_host.clone(),
                manager_host: rejoin.rejoined.manager_host.clone(),
                deployments: u32::try_from(rejoin.deployments).unwrap_or(u32::MAX),
            }),
        ),
    };
    let private_port = match &review.request {
        ReviewedJoin::New(proposal) => proposal.private_port,
        ReviewedJoin::Rejoin(rejoin) => rejoin.private_port,
    };
    ProtoProposal {
        node_id: review.node_id.clone(),
        display_name,
        host: review.host.to_string(),
        host_source: match review.host_source {
            JoinHostSource::Proposed => ProtoHostSource::Proposed,
            JoinHostSource::Observed => ProtoHostSource::Observed,
            JoinHostSource::Declared => ProtoHostSource::Declared,
        } as i32,
        peer_address: review.peer_address.to_string(),
        host_differs_from_peer: review.host_differs_from_peer,
        private_port: u32::from(private_port),
        key_fingerprint: review.csr_key_fingerprint.as_str().to_owned(),
        fingerprint_pattern: Some(fingerprint_pattern(&FingerprintPattern::of(
            &review.csr_key_fingerprint,
        ))),
        kind: Some(kind),
    }
}

/// Projects a fingerprint pattern, its cells row by row.
fn fingerprint_pattern(pattern: &FingerprintPattern) -> ProtoFingerprintPattern {
    ProtoFingerprintPattern {
        colors: pattern
            .colors
            .iter()
            .map(|color| {
                (match color {
                    FingerprintColor::Red => FingerprintPatternColor::Red,
                    FingerprintColor::Green => FingerprintPatternColor::Green,
                    FingerprintColor::Yellow => FingerprintPatternColor::Yellow,
                    FingerprintColor::Blue => FingerprintPatternColor::Blue,
                    FingerprintColor::Magenta => FingerprintPatternColor::Magenta,
                    FingerprintColor::Cyan => FingerprintPatternColor::Cyan,
                }) as i32
            })
            .collect(),
        cells: pattern
            .cells
            .iter()
            .flatten()
            .map(|&slot| u32::from(slot))
            .collect(),
    }
}

/// Projects one execution target a new node proposes.
fn proposed_target(target: &ExecutionTarget) -> JoinProposedTarget {
    let unspecified = NativeWorkloadLifetime::Unspecified as i32;
    let (workload_kind, runtime, lifetime) = match &target.runtime_binding {
        Some(execution_target::RuntimeBinding::ModelRuntime(binding)) => {
            let (runtime, lifetime) = match &binding.adapter {
                Some(model_runtime_binding::Adapter::SimulatedRuntime(_)) => {
                    (JoinTargetRuntime::Simulated, unspecified)
                }
                Some(model_runtime_binding::Adapter::DockerRuntime(_)) => {
                    (JoinTargetRuntime::Nvidia, unspecified)
                }
                Some(model_runtime_binding::Adapter::NativeRuntime(native)) => {
                    (JoinTargetRuntime::Apple, native.workload_lifetime)
                }
                None => (JoinTargetRuntime::Unspecified, unspecified),
            };
            (ExecutionTargetWorkloadKind::Model, runtime, lifetime)
        }
        Some(execution_target::RuntimeBinding::ApplicationRuntime(binding)) => {
            let runtime = match &binding.adapter {
                Some(application_runtime_binding::Adapter::DockerRuntime(_)) => {
                    JoinTargetRuntime::Docker
                }
                Some(application_runtime_binding::Adapter::SimulatedRuntime(_)) => {
                    JoinTargetRuntime::Simulated
                }
                None => JoinTargetRuntime::Unspecified,
            };
            (
                ExecutionTargetWorkloadKind::Application,
                runtime,
                unspecified,
            )
        }
        None => (
            ExecutionTargetWorkloadKind::Unspecified,
            JoinTargetRuntime::Unspecified,
            unspecified,
        ),
    };
    JoinProposedTarget {
        workload_kind: workload_kind as i32,
        runtime: runtime as i32,
        platform_label: target
            .platform
            .as_ref()
            .map(|platform| format!("{}/{}", platform.operating_system, platform.architecture))
            .unwrap_or_default(),
        accelerator_device_ids: target.accelerator_device_ids.clone(),
        native_workload_lifetime: lifetime,
    }
}

/// Projects a refused join call into a safe status.
fn registry_status(error: JoinRegistryError) -> Status {
    match &error {
        JoinRegistryError::NotFound => Status::not_found(error.to_string()),
        JoinRegistryError::StaleProposal | JoinRegistryError::AlreadyDecided => {
            Status::failed_precondition(error.to_string())
        }
        JoinRegistryError::TooManyJoins => Status::resource_exhausted(error.to_string()),
        JoinRegistryError::NotListening => Status::unavailable(error.to_string()),
        JoinRegistryError::Token(_) | JoinRegistryError::Site(_) => {
            tracing::warn!(error = %error, "node join could not start");
            Status::internal("the manager could not start a join")
        }
    }
}

pub(super) fn timestamp(time: std::time::SystemTime) -> Timestamp {
    let since_epoch = time
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Timestamp {
        seconds: i64::try_from(since_epoch.as_secs()).unwrap_or(i64::MAX),
        nanos: i32::try_from(since_epoch.subsec_nanos()).unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::site::v1::FingerprintPatternColor;

    use super::{FingerprintPattern, fingerprint_pattern};
    use crate::node::folder::CertificateFingerprint;

    #[test]
    fn a_fingerprint_pattern_reaches_the_wire_with_its_colors_and_cells_row_by_row() {
        let fingerprint = CertificateFingerprint::parse(
            "87524a4a3c1f9e0b5d26e8f1a7c4093b6e2d51f8c0a97b34e1d6f2085ab9c7e3",
        )
        .expect("fingerprint");

        let pattern = fingerprint_pattern(&FingerprintPattern::of(&fingerprint));

        assert_eq!(
            pattern.colors,
            [
                FingerprintPatternColor::Blue as i32,
                FingerprintPatternColor::Yellow as i32,
                FingerprintPatternColor::Magenta as i32,
            ]
        );
        assert_eq!(
            pattern.cells,
            [
                1, 0, 2, 0, 1, //
                2, 0, 3, 0, 2, //
                3, 0, 0, 0, 3, //
                1, 3, 3, 3, 1, //
                2, 1, 3, 1, 2,
            ]
        );
    }
}
