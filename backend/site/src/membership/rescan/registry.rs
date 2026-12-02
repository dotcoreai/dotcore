//! The running site manager's re-scans: the ones an operator started and the state reported for each.
//!
//! Re-scans live in memory only and are bounded: a node has at most one open, and one proposal is
//! under review at a time. Once a proposal is approved only its commit ends the re-scan, so the
//! reported outcome is always what the site recorded; ended re-scans stay readable for a short while.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};

use dotcore_domain::{clock::Clock, timing::RescanTiming};
use dotcore_proto::dotcore::{
    node::v1::{NodeObservationConfiguration, node_rescan_service_server::NodeRescanServiceServer},
    site::v1::{ExecutionTarget, Site},
};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::{
    RescanBase, RescanClassification, RescanReplacement,
    commit::{RescanCommitError, RescanSiteWriter},
    host::RescanService,
};

/// Largest proposal the rescan service decodes: one node's whole target set, far below this.
const MAX_RESCAN_MESSAGE_BYTES: usize = 256 * 1024;

/// Re-scans the site manager holds, shared by its private rescan service and its management API.
/// Clones share the same re-scans.
#[derive(Clone)]
pub struct RescanRegistry {
    shared: Arc<Rescans>,
}

impl RescanRegistry {
    /// Prepares a registry that reads and records through `site` and times its invitations on
    /// `timing`.
    pub fn new(
        site: Arc<dyn RescanSiteWriter>,
        timing: RescanTiming,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            shared: Arc::new(Rescans {
                site,
                clock,
                timing,
                limits: RescanLimits::default(),
                rescans: Mutex::default(),
            }),
        }
    }

    /// Starts a re-scan invitation for the declared worker `node_id`, which then waits for that
    /// node to answer it. A re-scan of the node still pending (waiting, or with a proposal under
    /// review and no decision) ends cancelled, and the new one answers the node from then on. Fails when the node is absent, is
    /// the site manager, has an approved replacement being recorded, or too many re-scans are open.
    pub async fn start(&self, node_id: &str) -> Result<StartedRescan, RescanRegistryError> {
        let registry = &self.shared;
        let site = registry.site_snapshot().await?;
        let node = site
            .nodes
            .iter()
            .find(|node| node.node_id == node_id)
            .ok_or_else(|| RescanRegistryError::NotDeclared {
                node_id: node_id.to_owned(),
            })?;
        if node.site_manager.is_some() {
            return Err(RescanRegistryError::ManagerNode {
                node_id: node_id.to_owned(),
            });
        }

        let rescan = {
            let mut rescans = registry.lock_rescans();
            let pending = rescans
                .values()
                .find(|rescan| rescan.answers(node_id) && !rescan.is_ended())
                .cloned();
            if pending.is_none()
                && rescans.values().filter(|rescan| !rescan.is_ended()).count()
                    >= registry.limits.max_active_rescans
            {
                return Err(RescanRegistryError::TooManyRescans);
            }
            let id =
                crate::membership::join::random_id().map_err(|_| RescanRegistryError::Identity)?;
            if let Some(pending) = &pending {
                match pending.finish(RescanStatus::Cancelled) {
                    Ok(()) => {
                        info!(rescan_id = %pending.id, node_id = %node_id, "node re-scan replaced by a new one");
                    }
                    // It ended on its own meanwhile; there is nothing left to replace.
                    Err(RescanRegistryError::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
            // Only the re-scan being replaced stays readable beside the new one, so a node never
            // holds more than two.
            rescans.retain(|_, rescan| {
                !rescan.answers(node_id)
                    || !rescan.is_ended()
                    || pending
                        .as_ref()
                        .is_some_and(|pending| Arc::ptr_eq(pending, rescan))
            });
            let rescan = Arc::new(ActiveRescan {
                id: id.clone(),
                node_id: node_id.to_owned(),
                expires_at: registry.clock.now() + registry.timing.invitation_lifetime,
                clock: Arc::clone(&registry.clock),
                max_failed_attempts: registry.limits.max_failed_attempts,
                status: watch::Sender::new(RescanStatus::Waiting { last_attempt: None }),
                progress: Mutex::new(RescanProgress::default()),
                watchers_changed: Notify::new(),
                ended: CancellationToken::new(),
            });
            rescans.insert(id, Arc::clone(&rescan));
            rescan
        };
        tokio::spawn(Arc::clone(registry).supervise(rescan.clone()));
        info!(rescan_id = %rescan.id, node_id = %node_id, "node re-scan started");
        Ok(StartedRescan {
            rescan_id: rescan.id.clone(),
            node_id: node_id.to_owned(),
            expires_at: registry.clock.wall_now() + registry.timing.invitation_lifetime,
        })
    }

    /// Follows one re-scan's state, including an ended re-scan still readable. The re-scan counts
    /// as followed while the returned watch lives.
    pub fn watch(&self, rescan_id: &str) -> Result<RescanWatch, RescanRegistryError> {
        let rescan = self.shared.rescan(rescan_id)?;
        let counted = {
            let mut progress = rescan.lock();
            if progress.ended {
                false
            } else {
                progress.watchers += 1;
                rescan.watchers_changed.notify_one();
                true
            }
        };
        Ok(RescanWatch {
            receiver: rescan.status.subscribe(),
            counted,
            rescan,
        })
    }

    /// Allows the proposal `proposal_id` of the re-scan, which then re-checks and records it. The
    /// approval itself starts the commit, so it runs to its recorded outcome whether or not the node
    /// that proposed it is still connected.
    pub fn approve(&self, rescan_id: &str, proposal_id: &str) -> Result<(), RescanRegistryError> {
        let rescan = self.shared.active_rescan(rescan_id)?;
        if let Some(ticket) = rescan.decide(proposal_id, RescanDecision::Allowed)? {
            tokio::spawn(super::host::commit_and_record(
                Arc::clone(&self.shared),
                ticket,
            ));
        }
        Ok(())
    }

    /// Refuses the proposal `proposal_id` of the re-scan, which then waits for a corrected answer
    /// under the same invitation.
    pub fn reject(&self, rescan_id: &str, proposal_id: &str) -> Result<(), RescanRegistryError> {
        self.shared
            .active_rescan(rescan_id)?
            .decide(proposal_id, RescanDecision::Refused)
            .map(drop)
    }

    /// Ends a re-scan that has not ended yet and refuses its invitation from then on. Refused
    /// while an approved replacement is being recorded: the re-scan then ends with that outcome.
    pub fn cancel(&self, rescan_id: &str) -> Result<(), RescanRegistryError> {
        self.shared
            .rescan(rescan_id)?
            .finish(RescanStatus::Cancelled)
    }

    /// Returns the rescan service the private listener hosts for nodes answering an invitation.
    /// It decodes only messages as small as one node's whole target set needs.
    pub fn rescan_service(&self) -> NodeRescanServiceServer<RescanService> {
        NodeRescanServiceServer::new(RescanService::new(Arc::clone(&self.shared)))
            .max_decoding_message_size(MAX_RESCAN_MESSAGE_BYTES)
    }

    /// Replaces the default limits on open re-scans and their attempts.
    #[cfg(test)]
    pub(super) fn with_limits(mut self, limits: RescanLimits) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("the registry is not shared yet")
            .limits = limits;
        self
    }

    /// The shared state, for a test hosting the rescan service without a running site manager.
    #[cfg(test)]
    pub(super) fn shared_for_test(&self) -> Arc<Rescans> {
        Arc::clone(&self.shared)
    }
}

/// A re-scan invitation that was just started.
#[derive(Clone, Debug)]
pub struct StartedRescan {
    /// Identity of the re-scan, used by every other call.
    pub rescan_id: String,

    /// Node whose whole target set the invitation invites a replacement of.
    pub node_id: String,

    /// Wall time after which the invitation expires and the node can no longer answer it.
    pub expires_at: SystemTime,
}

/// State of one re-scan. Committed, no-op, cancelled, expired and failed are final.
#[derive(Clone, Debug, PartialEq)]
pub enum RescanStatus {
    /// No proposal is under review; the invitation waits for the node.
    Waiting {
        /// The latest answer that ended without a commit, if any.
        last_attempt: Option<RescanAttempt>,
    },

    /// A node passed the pin, base and validation checks and waits for the operator's decision.
    AwaitingApproval {
        /// Identity of this proposal, which a decision names.
        proposal_id: String,

        /// What the operator decides on.
        review: Box<RescanReview>,
    },

    /// The site recorded the replacement durably; the node installs it and restarts.
    Committed(Box<CommittedReplacement>),

    /// The whole projection equals what the node already installs: nothing was written.
    NoOp { node_id: String },

    /// The re-scan was cancelled, by the operator or because nobody followed it any more.
    Cancelled,

    /// The invitation expired before the node answered it.
    Expired,

    /// The re-scan ended without recording anything.
    Failed { reason: String },
}

impl RescanStatus {
    /// Reports whether the re-scan has ended and its state no longer changes.
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            Self::Committed(_)
                | Self::NoOp { .. }
                | Self::Cancelled
                | Self::Expired
                | Self::Failed { .. }
        )
    }
}

/// One answer of a re-scan that ended without a commit, and when; the invitation stays usable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RescanAttempt {
    /// How the answer ended.
    pub outcome: RescanAttemptOutcome,

    /// Wall time the answer ended, which tells two identical outcomes apart.
    pub at: SystemTime,
}

/// How one answer of a re-scan ended without a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RescanAttemptOutcome {
    /// The operator refused the proposal.
    Refused,

    /// The answer failed, for the reason given in words safe to show the operator.
    Failed(String),
}

/// What the operator decides on: one node's whole replacement, classified against its committed
/// targets. Deployments placed on a changed or removed target made the replacement refuse before
/// it was offered, so a review never lists one.
#[derive(Clone, Debug, PartialEq)]
pub struct RescanReview {
    /// Node whose targets the replacement replaces.
    pub node_id: String,

    /// Display name of that node.
    pub display_name: String,

    /// How the replacement differs from the committed targets.
    pub classification: RescanClassification,
}

/// The whole projection the site recorded for one committed replacement: the target set, the
/// refreshed observation configuration and its canonical digest.
#[derive(Clone, Debug, PartialEq)]
pub struct CommittedReplacement {
    /// Node the replacement was recorded for.
    pub node_id: String,

    /// Whole target set the node installs.
    pub targets: Vec<ExecutionTarget>,

    /// Refreshed observation configuration the node installs.
    pub observation: NodeObservationConfiguration,

    /// Canonical lowercase SHA-256 digest of the committed observation configuration.
    pub observation_configuration_sha256: String,
}

/// Follows one re-scan's state while it lives; the re-scan counts as followed meanwhile.
pub struct RescanWatch {
    receiver: watch::Receiver<RescanStatus>,
    counted: bool,
    rescan: Arc<ActiveRescan>,
}

impl RescanWatch {
    /// Returns the re-scan's current state.
    pub fn status(&mut self) -> RescanStatus {
        self.receiver.borrow_and_update().clone()
    }

    /// Waits for the next change of the re-scan's state and returns it. Never completes once the
    /// re-scan has ended.
    pub async fn changed(&mut self) -> RescanStatus {
        if self.receiver.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        self.status()
    }
}

impl Drop for RescanWatch {
    fn drop(&mut self) {
        if self.counted {
            self.rescan.lock().watchers -= 1;
            self.rescan.watchers_changed.notify_one();
        }
    }
}

/// Bounds on open re-scans and on the answers of each one.
#[derive(Clone, Copy, Debug)]
pub struct RescanLimits {
    /// Re-scans open at once; starting another fails until one ends.
    pub max_active_rescans: usize,

    /// Answers to one re-scan that failed validation before it ends as failed, so an invitation
    /// stops accepting proposals that keep failing. Proposals made with no open re-scan are not
    /// counted.
    pub max_failed_attempts: u32,
}

impl Default for RescanLimits {
    fn default() -> Self {
        Self {
            max_active_rescans: 8,
            max_failed_attempts: 5,
        }
    }
}

/// Why a management call about a re-scan was refused.
#[derive(Debug, thiserror::Error)]
pub enum RescanRegistryError {
    #[error("no such re-scan is open")]
    NotFound,

    #[error("the proposal is not the one awaiting a decision")]
    StaleProposal,

    #[error("this proposal was already decided")]
    AlreadyDecided,

    #[error("an approved replacement is being recorded; wait for the re-scan to end")]
    CommitInProgress,

    #[error("too many re-scans are open; finish or cancel one first")]
    TooManyRescans,

    #[error("node {node_id:?} is not declared in this site")]
    NotDeclared { node_id: String },

    #[error(
        "node {node_id:?} is this site's manager; re-scan its targets with the command on this machine"
    )]
    ManagerNode { node_id: String },

    #[error("this re-scan could not be identified")]
    Identity,

    #[error("the site could not start a re-scan")]
    Site(#[source] RescanCommitError),
}

/// The registry state its rescan service and management calls share.
pub(super) struct Rescans {
    pub(super) site: Arc<dyn RescanSiteWriter>,
    clock: Arc<dyn Clock>,
    timing: RescanTiming,
    pub(super) limits: RescanLimits,
    rescans: Mutex<BTreeMap<String, Arc<ActiveRescan>>>,
}

impl Rescans {
    /// Returns the current site, off the request thread.
    pub(super) async fn site_snapshot(&self) -> Result<Site, RescanRegistryError> {
        let writer = Arc::clone(&self.site);
        super::host::blocking(move || writer.site())
            .await
            .map_err(|_| {
                RescanRegistryError::Site(RescanCommitError::Failed(anyhow::anyhow!(
                    "the site read stopped unexpectedly"
                )))
            })?
            .map_err(RescanRegistryError::Site)
    }

    /// Returns the owner rules the running site's declarations satisfy.
    pub(super) fn declaration_rules(&self) -> crate::validation::SiteDeclarationRules {
        self.site.declaration_rules()
    }

    /// Returns the re-scan answering `node_id`'s invitation that is not final yet, if any.
    pub(super) fn open_rescan_for(&self, node_id: &str) -> Option<Arc<ActiveRescan>> {
        self.lock_rescans()
            .values()
            .find(|rescan| rescan.answers(node_id) && !rescan.is_ended())
            .cloned()
    }

    fn rescan(&self, rescan_id: &str) -> Result<Arc<ActiveRescan>, RescanRegistryError> {
        self.lock_rescans()
            .get(rescan_id)
            .cloned()
            .ok_or(RescanRegistryError::NotFound)
    }

    fn active_rescan(&self, rescan_id: &str) -> Result<Arc<ActiveRescan>, RescanRegistryError> {
        Some(self.rescan(rescan_id)?)
            .filter(|rescan| !rescan.is_ended())
            .ok_or(RescanRegistryError::NotFound)
    }

    /// Ends the re-scan when its invitation expires or nobody follows it for the grace period,
    /// then forgets it once it stayed readable long enough for its watchers to see how it ended. A
    /// re-scan whose approved replacement is being recorded ends with that commit's outcome instead.
    async fn supervise(self: Arc<Self>, rescan: Arc<ActiveRescan>) {
        let mut expiry = self.clock.sleep_until(rescan.expires_at);
        loop {
            let unwatched = rescan.lock().watchers == 0;
            let grace = async {
                if unwatched {
                    self.clock.sleep(self.timing.watcher_grace).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                () = rescan.ended.cancelled() => break,
                () = &mut expiry => {
                    let _ = rescan.finish(RescanStatus::Expired);
                    rescan.ended.cancelled().await;
                    break;
                }
                () = grace => {
                    if rescan.lock().watchers == 0 {
                        if rescan.finish(RescanStatus::Cancelled).is_ok() {
                            info!(rescan_id = %rescan.id, "node re-scan cancelled: nobody follows it");
                        }
                        rescan.ended.cancelled().await;
                        break;
                    }
                }
                () = rescan.watchers_changed.notified() => {}
            }
        }
        self.clock.sleep(self.timing.ended_retention).await;
        let mut rescans = self.lock_rescans();
        if rescans
            .get(&rescan.id)
            .is_some_and(|retained| Arc::ptr_eq(retained, &rescan))
        {
            rescans.remove(&rescan.id);
        }
    }

    fn lock_rescans(&self) -> MutexGuard<'_, BTreeMap<String, Arc<ActiveRescan>>> {
        self.rescans.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One re-scan the registry holds, open or ended.
pub(super) struct ActiveRescan {
    id: String,
    node_id: String,
    expires_at: tokio::time::Instant,
    clock: Arc<dyn Clock>,
    max_failed_attempts: u32,
    status: watch::Sender<RescanStatus>,
    progress: Mutex<RescanProgress>,
    watchers_changed: Notify,
    pub(super) ended: CancellationToken,
}

impl ActiveRescan {
    fn answers(&self, node_id: &str) -> bool {
        self.node_id == node_id
    }

    fn is_ended(&self) -> bool {
        self.ended.is_cancelled()
    }

    fn lock(&self) -> MutexGuard<'_, RescanProgress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Moves the re-scan to `status` under its progress lock, ending it when that state is final.
    /// An ended re-scan keeps its final state.
    fn transition(&self, progress: &mut RescanProgress, status: RescanStatus) {
        if progress.ended {
            return;
        }
        let ends = status.is_final();
        // The status is recorded whether or not a console follows the re-scan, so a change is never
        // lost between watches.
        self.status.send_replace(status);
        if ends {
            progress.ended = true;
            progress.under_review = None;
            self.ended.cancel();
        }
    }

    /// Ends the re-scan in `status`, from outside any proposal. Refused once the re-scan ended, and
    /// while an approved replacement is being recorded, whose commit ends the re-scan instead.
    fn finish(&self, status: RescanStatus) -> Result<(), RescanRegistryError> {
        let mut progress = self.lock();
        if progress.ended {
            return Err(RescanRegistryError::NotFound);
        }
        if progress.committing() {
            return Err(RescanRegistryError::CommitInProgress);
        }
        self.transition(&mut progress, status);
        Ok(())
    }

    /// Puts `replacement`, checked against `base` for the node holding `certificate`, under review
    /// as the re-scan's only proposal.
    pub(super) fn review(
        self: &Arc<Self>,
        base: RescanBase,
        replacement: RescanReplacement,
        certificate: Vec<u8>,
    ) -> Result<ProposalClaim, tonic::Status> {
        let mut progress = self.lock();
        if progress.ended {
            return Err(tonic::Status::aborted("this re-scan has ended"));
        }
        if progress.under_review.is_some() {
            return Err(tonic::Status::failed_precondition(
                "another replacement of this node is under review; retry when it finishes",
            ));
        }
        let id = crate::membership::join::random_id()
            .map_err(|_| tonic::Status::internal("could not create a re-scan proposal"))?;
        let decision = watch::Sender::new(None);
        let outcome = watch::Sender::new(None);
        let outcome_receiver = outcome.subscribe();
        progress.under_review = Some(Proposal {
            id: id.clone(),
            decision: decision.clone(),
            ticket: Some(CommitTicket {
                rescan: Arc::clone(self),
                proposal_id: id.clone(),
                base: base.clone(),
                replacement: replacement.clone(),
                certificate,
                outcome,
                armed: false,
                concluded: false,
            }),
        });
        self.transition(
            &mut progress,
            RescanStatus::AwaitingApproval {
                proposal_id: id.clone(),
                review: Box::new(RescanReview {
                    node_id: self.node_id.clone(),
                    display_name: base.node.display_name.clone(),
                    classification: replacement.classification().clone(),
                }),
            },
        );
        drop(progress);
        Ok(ProposalClaim {
            rescan: Arc::clone(self),
            proposal_id: id,
            receiver: decision.subscribe(),
            outcome: outcome_receiver,
            finished: false,
        })
    }

    /// Records an answer that failed validation, ending the re-scan once its answers ran out. The
    /// state of a proposal still under review stands.
    pub(super) fn answer_failed(&self, reason: String) {
        let mut progress = self.lock();
        self.record_attempt(&mut progress, RescanAttemptOutcome::Failed(reason));
    }

    /// Ends the re-scan with the whole projection unchanged: nothing was written and the node needs
    /// no restart. Refused while another replacement of this node is under review, so a re-scan never
    /// ends under a proposal its node is still waiting on.
    pub(super) fn answer_no_op(&self) -> Result<(), tonic::Status> {
        self.answer_without_review(RescanStatus::NoOp {
            node_id: self.node_id.clone(),
        })
    }

    /// Ends the re-scan with the replacement the site already declares, which the node installs
    /// without another approval since nothing on the site changes. Refused while another
    /// replacement of this node is under review, like an unchanged answer.
    pub(super) fn answer_converged(
        &self,
        declared: CommittedReplacement,
    ) -> Result<(), tonic::Status> {
        self.answer_without_review(RescanStatus::Committed(Box::new(declared)))
    }

    /// Ends the re-scan in `status`, an answer the site gave without a review. A re-scan that ended
    /// meanwhile keeps its state: the answer never needed its invitation.
    fn answer_without_review(&self, status: RescanStatus) -> Result<(), tonic::Status> {
        let mut progress = self.lock();
        if progress.under_review.is_some() {
            return Err(tonic::Status::failed_precondition(
                "another replacement of this node is under review; retry when it finishes",
            ));
        }
        self.transition(&mut progress, status);
        Ok(())
    }

    /// Records one answer that ended without a commit, ending the re-scan once its failed answers
    /// ran out. A re-scan whose approved replacement is being recorded ends with that commit instead.
    fn record_attempt(&self, progress: &mut RescanProgress, outcome: RescanAttemptOutcome) {
        let failed = matches!(outcome, RescanAttemptOutcome::Failed(_));
        if failed {
            progress.failed_attempts += 1;
        }
        if failed && progress.failed_attempts >= self.max_failed_attempts && !progress.committing()
        {
            self.transition(
                progress,
                RescanStatus::Failed {
                    reason: "too many replacement attempts failed".to_owned(),
                },
            );
            return;
        }
        if progress.under_review.is_some() {
            return;
        }
        self.transition(
            progress,
            RescanStatus::Waiting {
                last_attempt: Some(RescanAttempt {
                    outcome,
                    at: self.clock.wall_now(),
                }),
            },
        );
    }

    /// The operator's decision on the proposal `proposal_id`; the first one wins. An approval hands
    /// back the ticket its commit runs from.
    fn decide(
        &self,
        proposal_id: &str,
        decision: RescanDecision,
    ) -> Result<Option<CommitTicket>, RescanRegistryError> {
        let mut progress = self.lock();
        let proposal = progress
            .under_review
            .as_mut()
            .ok_or(RescanRegistryError::StaleProposal)?;
        if proposal.id != proposal_id {
            return Err(RescanRegistryError::StaleProposal);
        }
        if proposal.decision.borrow().is_some() {
            return Err(RescanRegistryError::AlreadyDecided);
        }
        let _ = proposal.decision.send(Some(decision));
        Ok(match decision {
            RescanDecision::Allowed => proposal.ticket.take().map(|mut ticket| {
                ticket.armed = true;
                ticket
            }),
            RescanDecision::Refused => None,
        })
    }
}

/// What one re-scan holds while its answers come and go.
#[derive(Default)]
struct RescanProgress {
    watchers: usize,

    /// The proposal under review, with the decision made on it; at most one.
    under_review: Option<Proposal>,

    /// Answers that failed validation, bounded by the attempt limit.
    failed_attempts: u32,

    ended: bool,
}

impl RescanProgress {
    /// Reports whether the proposal under review was approved, so its commit is under way.
    fn committing(&self) -> bool {
        self.under_review
            .as_ref()
            .is_some_and(|proposal| *proposal.decision.borrow() == Some(RescanDecision::Allowed))
    }

    /// Reports whether the proposal `proposal_id` is still the one under review.
    fn reviews(&self, proposal_id: &str) -> bool {
        self.under_review
            .as_ref()
            .is_some_and(|proposal| proposal.id == proposal_id)
    }
}

/// One proposal under review, and the decision the operator makes on it.
struct Proposal {
    id: String,
    decision: watch::Sender<Option<RescanDecision>>,

    /// What recording the proposal needs; handed to the approval, which starts the commit.
    ticket: Option<CommitTicket>,
}

/// How an approved proposal's commit ended: the recorded replacement, or the reason it was not.
pub(super) type CommitOutcome = Result<CommittedReplacement, tonic::Status>;

/// The operator's decision on one proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RescanDecision {
    Allowed,
    Refused,
}

/// The re-scan's proposal under review, held by the connection that proposed it. Each outcome it
/// records applies only while its proposal is still the one under review, so an ended or superseded
/// re-scan keeps its state. Dropping an unfinished claim frees the slot, so a node that vanished
/// mid-review doesn't hold it; an approved proposal is not the claim's to free, since its commit
/// runs on its own.
pub(super) struct ProposalClaim {
    rescan: Arc<ActiveRescan>,
    proposal_id: String,
    receiver: watch::Receiver<Option<RescanDecision>>,
    outcome: watch::Receiver<Option<CommitOutcome>>,
    finished: bool,
}

impl ProposalClaim {
    /// Waits for the operator's decision on this proposal. `None` when the proposal or the
    /// re-scan ended before any decision was made.
    pub(super) async fn await_decision(&mut self) -> Option<RescanDecision> {
        loop {
            if let Some(decision) = self.receiver.borrow_and_update().as_ref() {
                return Some(*decision);
            }
            if self.receiver.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Waits for the approved proposal's commit to end, with the replacement it recorded or the
    /// reason it did not.
    pub(super) async fn await_outcome(&mut self) -> CommitOutcome {
        loop {
            if let Some(outcome) = self.outcome.borrow_and_update().as_ref() {
                return outcome.clone();
            }
            // The approval was given, so the write may have landed: the outcome is unknown, never a
            // refusal.
            if self.outcome.changed().await.is_err() {
                return Err(tonic::Status::internal(
                    "the re-scan ended before its commit outcome was known; run the re-scan again to compare the site's declaration",
                ));
            }
        }
    }

    /// Ends the proposal, recording `outcome` and freeing the slot; `None` leaves the re-scan
    /// waiting for the same proposal again without recording an attempt. An approved proposal
    /// stays: its commit ends the re-scan.
    pub(super) fn finish(mut self, outcome: Option<RescanAttemptOutcome>) {
        self.finished = true;
        let mut progress = self.rescan.lock();
        if !progress.reviews(&self.proposal_id) || progress.committing() {
            return;
        }
        match outcome {
            Some(outcome) => {
                progress.under_review = None;
                self.rescan.record_attempt(&mut progress, outcome);
            }
            None => self.release(&mut progress),
        }
    }

    fn release(&self, progress: &mut RescanProgress) {
        progress.under_review = None;
        self.rescan
            .transition(progress, RescanStatus::Waiting { last_attempt: None });
    }
}

impl Drop for ProposalClaim {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut progress = self.rescan.lock();
        if progress.reviews(&self.proposal_id) && !progress.committing() {
            self.release(&mut progress);
        }
    }
}

/// What recording one approved proposal needs, owned by the approval so the commit runs to a
/// recorded outcome even when the node that proposed it has gone. Its outcome reaches the node's
/// handler when one still waits, and the re-scan's own state either way.
pub(super) struct CommitTicket {
    rescan: Arc<ActiveRescan>,
    proposal_id: String,
    pub(super) base: RescanBase,
    pub(super) replacement: RescanReplacement,
    certificate: Vec<u8>,
    outcome: watch::Sender<Option<CommitOutcome>>,

    /// Whether the approval handed this ticket to a commit, which alone must conclude it.
    armed: bool,
    concluded: bool,
}

impl CommitTicket {
    /// The certificate this node proved while proposing, whose pin the commit checks again.
    pub(super) fn certificate(&self) -> &[u8] {
        &self.certificate
    }

    /// Ends this proposal's re-scan as failed for `reason`, so its invitation stops accepting
    /// proposals with an approval that no longer holds. A re-scan that already ended keeps its state.
    pub(super) fn fail(&self, reason: &str) {
        let mut progress = self.rescan.lock();
        if progress.reviews(&self.proposal_id) {
            self.rescan.transition(
                &mut progress,
                RescanStatus::Failed {
                    reason: reason.to_owned(),
                },
            );
        }
    }

    /// Records how the commit ended on the re-scan, then hands the outcome to a waiting node.
    pub(super) fn conclude(mut self, outcome: CommitOutcome) {
        self.concluded = true;
        {
            let mut progress = self.rescan.lock();
            if progress.reviews(&self.proposal_id) {
                let status = match &outcome {
                    Ok(committed) => RescanStatus::Committed(Box::new(committed.clone())),
                    Err(status) => RescanStatus::Failed {
                        reason: status.message().to_owned(),
                    },
                };
                self.rescan.transition(&mut progress, status);
            }
        }
        self.outcome.send_replace(Some(outcome));
    }
}

impl Drop for CommitTicket {
    fn drop(&mut self) {
        // A ticket never approved is dropped with its proposal, which owes nothing.
        if self.concluded || !self.armed {
            return;
        }
        // The commit task stopped without an outcome, so the write may or may not have landed.
        let reason = "the replacement commit stopped before its outcome was recorded; run the re-scan again to compare the site's declaration";
        self.fail(reason);
        self.outcome
            .send_replace(Some(Err(tonic::Status::internal(reason))));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use dotcore_domain::clock::{Clock, ManualClock};
    use tokio::sync::{Notify, watch};
    use tokio_util::sync::CancellationToken;
    use tonic::Code;

    use super::{ActiveRescan, ProposalClaim, RescanDecision, RescanProgress, RescanStatus};

    /// An approved proposal whose commit ends without an outcome answers its node that the outcome is
    /// unknown, never a refusal: the write may have landed.
    #[tokio::test]
    async fn an_approved_proposal_ending_without_an_outcome_answers_outcome_unknown() {
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new());
        let rescan = Arc::new(ActiveRescan {
            id: "rescan".to_owned(),
            node_id: "worker".to_owned(),
            expires_at: clock.now(),
            clock,
            max_failed_attempts: 1,
            status: watch::Sender::new(RescanStatus::Waiting { last_attempt: None }),
            progress: Mutex::new(RescanProgress::default()),
            watchers_changed: Notify::new(),
            ended: CancellationToken::new(),
        });
        let (_decision, decided) = watch::channel(Some(RescanDecision::Allowed));
        let (outcome, outcome_receiver) = watch::channel(None);
        let mut claim = ProposalClaim {
            rescan,
            proposal_id: "proposal".to_owned(),
            receiver: decided,
            outcome: outcome_receiver,
            finished: false,
        };

        drop(outcome);
        let answer = claim.await_outcome().await.expect_err("no outcome");

        assert_eq!(answer.code(), Code::Internal);
        assert_eq!(
            answer.message(),
            "the re-scan ended before its commit outcome was known; run the re-scan again to compare the site's declaration"
        );
    }
}
