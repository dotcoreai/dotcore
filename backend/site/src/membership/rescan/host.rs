//! The private re-scan handshake the site manager hosts: a declared node proposes its whole target
//! set and waits while the operator reviews that exact change.
//!
//! The host binds the proposal to the authenticated identity, derives the node's base from durable
//! state and refuses a bad replacement before the operator sees it. A node whose folder lags what the
//! site already declares gets that declaration back without a review. Any other replacement is
//! recorded only once the operator approves, and the commit fails closed on anything that differs
//! from what was reviewed.

use std::sync::Arc;

use dotcore_proto::dotcore::{
    node::v1::{
        ProposeRescanRequest, ProposeRescanResponse, RescanCommitted as RecordedReplacement,
        RescanNoOp as WholeProjectionUnchanged, node_rescan_service_server::NodeRescanService,
        propose_rescan_response::Outcome,
    },
    site::v1::Site,
};
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use super::commit::RescanCommitError;
use super::registry::{
    CommitTicket, CommittedReplacement, RescanAttemptOutcome, RescanDecision, Rescans,
};
use super::{RescanError, RescanReplacement, derive_replacement, rescan_base};
use crate::{
    node::folder::CertificateFingerprint,
    private_transport::{
        AuthenticatedMachineIdentity, PrivateConnectionInfo, PrivateNodeRole,
        authentication_failure,
    },
};

/// The rescan service of one running site manager, hosting every open rescan invitation.
pub struct RescanService {
    rescans: Arc<super::registry::Rescans>,
}

impl RescanService {
    pub(super) fn new(rescans: Arc<super::registry::Rescans>) -> Self {
        Self { rescans }
    }
}

#[tonic::async_trait]
impl NodeRescanService for RescanService {
    /// Answers one node's proposal of its whole replacement target set. A replacement the site
    /// already declares is answered at once with that declaration; any other answers the node's open
    /// invitation and blocks while the operator reviews and decides, then answers with the committed
    /// projection or the reason the replacement was refused.
    async fn propose_rescan(
        &self,
        request: Request<ProposeRescanRequest>,
    ) -> Result<Response<ProposeRescanResponse>, Status> {
        let identity = request
            .extensions()
            .get::<AuthenticatedMachineIdentity>()
            .cloned()
            .ok_or_else(authentication_failure)?;
        let connection = request
            .extensions()
            .get::<PrivateConnectionInfo>()
            .cloned()
            .ok_or_else(|| Status::internal("rescan connection information is missing"))?;
        let presented = connection
            .peer_certificate()
            .ok_or_else(authentication_failure)?
            .to_vec();
        let proposal = request.into_inner();

        // The node folder's own certificate must be the identity this connection proved: a folder
        // re-read under custody that names another certificate is not this node's folder.
        if proposal.node_certificate_der != presented {
            return Err(Status::failed_precondition(
                "the node folder's certificate is not the identity this connection proved",
            ));
        }
        if identity.role != PrivateNodeRole::Worker || identity.node_id != proposal.node_id {
            return Err(authentication_failure());
        }
        let Some(observation) = proposal.observation.clone() else {
            return Err(Status::failed_precondition(
                "the replacement carries no observation configuration",
            ));
        };

        let site = read_site(&self.rescans).await?;
        let declared = site
            .nodes
            .iter()
            .find(|node| node.node_id == proposal.node_id);
        let Some(declared) = declared else {
            return Err(Status::not_found(format!(
                "node {:?} is not declared in this site",
                proposal.node_id
            )));
        };
        if declared.site_manager.is_some() {
            return Err(Status::failed_precondition(format!(
                "node {:?} is this site's manager; re-scan its targets with the command on this machine",
                proposal.node_id
            )));
        }
        let open = self.rescans.open_rescan_for(&proposal.node_id);

        let rules = self.rescans.declaration_rules();
        let base = rescan_base(&site, &proposal.node_id).map_err(derive_status)?;
        let replacement = derive_replacement(
            &site,
            &rules,
            &proposal.node_id,
            proposal.targets.clone(),
            Some(&base),
        )
        .map_err(|error| {
            // Only an open re-scan counts the failed answer; without one, nothing is recorded.
            if let Some(rescan) = &open {
                rescan.answer_failed(derive_reason(&error));
            }
            derive_status(error)
        })?;

        // A replacement the site already declares needs no invitation and no approval, since
        // nothing on the site changes: the node gets the site's declaration, and installs it only
        // when its folder lags.
        if replacement.is_noop() {
            if observation == base.observation {
                info!(node_id = %proposal.node_id, "node re-scan found no change to install");
                if let Some(rescan) = &open {
                    rescan.answer_no_op()?;
                }
                return Ok(Response::new(ProposeRescanResponse {
                    outcome: Some(Outcome::NoOp(WholeProjectionUnchanged {
                        node_id: proposal.node_id,
                    })),
                }));
            }
            let declared = committed_replacement(&proposal.node_id, &replacement);
            info!(node_id = %proposal.node_id, "node re-scan converged on the site's declaration");
            if let Some(rescan) = &open {
                rescan.answer_converged(declared.clone())?;
            }
            return Ok(Response::new(committed_response(declared)));
        }

        let Some(rescan) = open else {
            return Err(Status::failed_precondition(
                "no re-scan is open for this node; start one before running the command again",
            ));
        };
        let mut claim = rescan.review(base, replacement, presented)?;
        // The decision is checked first: an approved proposal's commit ends the re-scan, and that
        // end must never be mistaken for one before the decision, since the write may have landed.
        let waited = tokio::select! {
            biased;
            decision = claim.await_decision() => match decision {
                Some(RescanDecision::Allowed) => Waited::Allowed,
                Some(RescanDecision::Refused) => Waited::Refused,
                None => Waited::RescanEnded,
            },
            () = connection.closed() => Waited::ConnectionLost,
            () = rescan.ended.cancelled() => Waited::RescanEnded,
        };
        match waited {
            Waited::Refused => {
                info!(node_id = %proposal.node_id, "node re-scan proposal refused");
                claim.finish(Some(RescanAttemptOutcome::Refused));
                Err(Status::failed_precondition(
                    "the operator refused this replacement",
                ))
            }
            Waited::ConnectionLost => {
                warn!(node_id = %proposal.node_id, "node closed its re-scan connection before the decision");
                claim.finish(None);
                Err(Status::cancelled(
                    "the node closed the re-scan connection before the decision",
                ))
            }
            Waited::RescanEnded => {
                claim.finish(None);
                Err(Status::aborted("this re-scan ended before the decision"))
            }
            Waited::Allowed => {
                // The approval started the commit on its own task, so this handler being dropped
                // with the node's connection loses nothing: the outcome is recorded on the site,
                // which the node's next proposal converges on. The handler only waits for it.
                let committed = claim.await_outcome().await?;
                Ok(Response::new(committed_response(committed)))
            }
        }
    }
}

/// Commits the approved proposal `ticket` and records the outcome on its re-scan, so the re-scan
/// ends committed or failed whether or not its node is still waiting for the answer.
pub(super) async fn commit_and_record(rescans: Arc<Rescans>, ticket: CommitTicket) {
    let outcome = commit(&rescans, &ticket).await;
    match &outcome {
        Ok(committed) => {
            info!(node_id = %committed.node_id, targets = committed.targets.len(), "node re-scan replacement recorded");
        }
        Err(status) => {
            warn!(node_id = %ticket.base.node.node_id, reason = status.message(), "re-scan commit refused");
        }
    }
    // A refusal that named its own reason already ended the re-scan; any other failure ends it
    // with the answer the node gets, so no failure leaves it awaiting approval.
    ticket.conclude(outcome);
}

/// Re-checks the pin, the whole-node base and the exact replacement against durable state, then
/// records the replacement. A replacement the site already declares is reported committed without
/// another write, and a write whose outcome stays uncertain is answered only by comparing the
/// durable declaration: a recorded replacement is never rolled back.
async fn commit(rescans: &Rescans, claim: &CommitTicket) -> Result<CommittedReplacement, Status> {
    let node_id = claim.base.node.node_id.clone();
    let pin = {
        let writer = Arc::clone(&rescans.site);
        let certificate = claim.certificate().to_vec();
        let pinned_node = node_id.clone();
        blocking(move || {
            writer
                .node_pin(&pinned_node)
                .map(|pin| pin == Some(CertificateFingerprint::for_certificate(&certificate)))
        })
        .await
        .map_err(|_| Status::internal("the re-scan commit stopped unexpectedly"))?
        .map_err(commit_status)?
    };
    if !pin {
        claim.fail("the node's certificate no longer matches its pin");
        return Err(Status::failed_precondition(
            "the node's certificate no longer matches its pin",
        ));
    }

    let site = read_site(rescans).await?;
    let rules = rescans.declaration_rules();
    let exact = derive_replacement(
        &site,
        &rules,
        &node_id,
        claim.replacement.targets().to_vec(),
        Some(&claim.base),
    )
    .map_err(|error| {
        claim.fail(&derive_reason(&error));
        derive_status(error)
    })?;
    if exact != claim.replacement {
        claim.fail("the site's declaration changed while the replacement awaited approval");
        return Err(Status::failed_precondition(
            "the site's declaration changed while the replacement awaited approval; run the re-scan again",
        ));
    }

    let committed = committed_replacement(&node_id, &claim.replacement);
    if exact.is_noop() {
        // The durable site already declares exactly this replacement: the node installs it and
        // restarts, and nothing is written to the site again.
        return Ok(committed);
    }

    let writer = Arc::clone(&rescans.site);
    let base = claim.base.clone();
    let replacement = claim.replacement.clone();
    let written = blocking(move || writer.commit_replacement(&base, &replacement))
        .await
        .map_err(|_| {
            Status::internal("the re-scan commit stopped unexpectedly; nothing was written")
        })?;
    match written {
        Ok(()) => Ok(committed),
        Err(error @ RescanCommitError::OutcomeUncertain(_)) => {
            // The write may have landed. Compare the durable declaration rather than guessing,
            // and never roll a recorded replacement back.
            warn!(node_id = %node_id, error = %dotcore_domain::diagnostic::diagnostic_chain(&error), "re-scan write outcome uncertain; comparing the durable declaration");
            // A failed comparison leaves the outcome unknown, never a refusal.
            let unconfirmed = || {
                Status::internal(
                    "the site could not confirm whether it recorded the replacement; run the re-scan again to compare the site's declaration",
                )
            };
            let site = read_site(rescans).await.map_err(|_| unconfirmed())?;
            let recorded = rescan_base(&site, &node_id)
                .map(|base| {
                    base.targets == committed.targets && base.observation == committed.observation
                })
                .map_err(|error| {
                    warn!(node_id = %node_id, error = %dotcore_domain::diagnostic::diagnostic_chain(&error), "re-scan write outcome could not be compared");
                    unconfirmed()
                })?;
            if recorded {
                info!(node_id = %node_id, "re-scan replacement is durable despite the uncertain write");
                return Ok(committed);
            }
            claim.fail("the replacement write had no known outcome");
            Err(Status::internal(
                "the site could not confirm whether it recorded the replacement; nothing else changed, so run the re-scan again once the storage cause is resolved",
            ))
        }
        Err(error) => {
            let status = commit_status(error);
            claim.fail(status.message());
            Err(status)
        }
    }
}

/// How a proposal waiting for the operator's decision ended.
enum Waited {
    Allowed,
    Refused,
    ConnectionLost,
    RescanEnded,
}

/// The whole projection `replacement` records for `node_id`, as the node installs it.
fn committed_replacement(node_id: &str, replacement: &RescanReplacement) -> CommittedReplacement {
    CommittedReplacement {
        node_id: node_id.to_owned(),
        targets: replacement.targets().to_owned(),
        observation: replacement.observation().clone(),
        observation_configuration_sha256: replacement.observation_configuration_sha256().to_owned(),
    }
}

fn committed_response(committed: CommittedReplacement) -> ProposeRescanResponse {
    ProposeRescanResponse {
        outcome: Some(Outcome::Committed(RecordedReplacement {
            node_id: committed.node_id,
            targets: committed.targets,
            observation: Some(committed.observation),
            observation_configuration_sha256: committed.observation_configuration_sha256,
        })),
    }
}

/// Reads the running site off the request thread.
async fn read_site(rescans: &super::registry::Rescans) -> Result<Site, Status> {
    let writer = Arc::clone(&rescans.site);
    blocking(move || writer.site())
        .await
        .map_err(|_| Status::internal("the site read stopped unexpectedly"))?
        .map_err(commit_status)
}

/// Maps a refusal of the replacement to the code the contract names: an unknown node, and
/// everything else — an invalid replacement, a stale base, the deployment guard — as a failed
/// precondition that leaves the node and the site unchanged.
fn derive_status(error: RescanError) -> Status {
    let reason = derive_reason(&error);
    match error {
        RescanError::NodeNotDeclared { .. } => Status::not_found(reason),
        RescanError::StaleBase => Status::failed_precondition(format!(
            "{reason}; run the re-scan again to approve the current base"
        )),
        _ => Status::failed_precondition(reason),
    }
}

/// The reason a refused replacement is shown to its node and the operator. Refusals the operator
/// can act on keep their message; the detail of a derivation that failed internally is logged.
fn derive_reason(error: &RescanError) -> String {
    match error {
        RescanError::Derivation(_) => {
            warn!(error = %dotcore_domain::diagnostic::diagnostic_chain(error), "re-scan replacement could not be derived");
            "the replacement could not be derived from the node's observation".to_owned()
        }
        error => dotcore_domain::diagnostic::diagnostic_chain(error),
    }
}

/// Maps a site write failure to a status: the site refusing the replacement is a failed
/// precondition that carries the declaration problem the operator can act on, an uncertain write
/// says so plainly, and anything else is an internal failure whose cause is logged.
fn commit_status(error: RescanCommitError) -> Status {
    match error {
        RescanCommitError::Rejected(source) => {
            Status::failed_precondition(format!("the site refused this replacement: {source:#}"))
        }
        RescanCommitError::Failed(source) => {
            warn!(error = %dotcore_domain::diagnostic::diagnostic_chain(source.as_ref()), "re-scan write failed");
            Status::internal("the site could not record the replacement; nothing was written")
        }
        RescanCommitError::OutcomeUncertain(source) => {
            warn!(error = %dotcore_domain::diagnostic::diagnostic_chain(source.as_ref()), "re-scan write outcome uncertain");
            Status::internal("the site may or may not have recorded the replacement")
        }
    }
}

pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Status> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Status::internal("re-scan task failed"))
}
