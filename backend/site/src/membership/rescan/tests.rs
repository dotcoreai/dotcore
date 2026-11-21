//! Tests of the target re-scan: the derivation and classification of a replacement, and the
//! manager's side of the handshake, where the invited node proposes, the operator decides on that
//! exact replacement and the commit either records it once or fails closed.

use std::{
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use dotcore_domain::{
    clock::{Clock, ManualClock},
    timing::Timing,
};
use dotcore_proto::dotcore::{
    application::v1::{ApplicationDeploymentDesiredState, ResolvedApplicationDeploymentSnapshot},
    catalog::v1::OciPlatform,
    deployment::v1::ExactPlacement,
    model::v1::{
        ModelDeploymentDeclaration, ModelDeploymentDesiredState, ModelDeploymentLifecycleTransition,
    },
    node::v1::{
        NodeObservationConfiguration, ProposeRescanRequest, ProposeRescanResponse, RescanNoOp,
        node_rescan_service_server::NodeRescanService as _, propose_rescan_response::Outcome,
    },
    site::v1::{
        ApproveRescanRequest, CancelRescanRequest, ExecutionTarget, RejectRescanRequest, Site,
        StartRescanRequest, execution_target, site_rescan_service_server::SiteRescanService as _,
    },
};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tonic::{Code, Request, Response, Status};

use super::commit::{ReplacementRole, RescanSiteWriter, replace_targets};
use super::host::RescanService;
use super::management::RescanManagementService;
use super::registry::{
    RescanAttempt, RescanAttemptOutcome, RescanLimits, RescanRegistry, RescanRegistryError,
    RescanStatus,
};
use super::test_fixtures::{
    WORKER, committed, docker_application_target, target_by_role, worker_site,
};
use super::{
    RescanBase, RescanClassification, RescanCommitError, RescanError, RescanReplacement,
    derive_replacement, rescan_base,
};
use crate::{
    membership::DeploymentKind,
    membership::join::test_fixtures::InitializedSite,
    node::folder::CertificateFingerprint,
    node::observation_configuration::NodeObservationConfigurationDigest,
    private_transport::{AuthenticatedMachineIdentity, PrivateConnectionInfo, PrivateNodeRole},
    repository::MembershipSiteTransaction,
    validation::SiteDeclarationRules,
};

/// A re-scan registry and its private service over an in-memory site declaring one worker with its
/// two targets, on a clock the test advances.
struct Harness {
    fixture: InitializedSite,
    site: Arc<RecordingSite>,
    clock: Arc<ManualClock>,
    registry: RescanRegistry,
    service: RescanService,
    /// Leaf certificate the worker's folder holds and its private connection proved.
    certificate_der: Vec<u8>,
    /// The whole-node base the site declares for the worker.
    base: RescanBase,
    /// The worker committed targets, in site order.
    committed: Vec<ExecutionTarget>,
}

impl Harness {
    fn new() -> Self {
        Self::build(None)
    }

    fn with_limits(limits: RescanLimits) -> Self {
        Self::build(Some(limits))
    }

    fn build(limits: Option<RescanLimits>) -> Self {
        let timing = Timing::test().rescan;
        let (fixture, site) = worker_site();
        let (certificate_der, pin) = node_certificate();
        let writer = Arc::new(RecordingSite::new(site.clone(), pin));
        let clock = Arc::new(ManualClock::new());
        let mut registry = RescanRegistry::new(writer.clone(), timing, clock.clone());
        if let Some(limits) = limits {
            registry = registry.with_limits(limits);
        }
        let service = RescanService::new(registry.shared_for_test());
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        Self {
            fixture,
            site: writer,
            clock,
            registry,
            service,
            certificate_der,
            base,
            committed: committed(&site),
        }
    }

    /// Starts the invitation every proposal answers, and returns what identifies it.
    async fn invite(&self) -> String {
        self.registry
            .start(WORKER)
            .await
            .expect("re-scan invitation")
            .rescan_id
    }

    /// What the site declares now.
    fn durable(&self) -> Site {
        self.site.site().expect("the durable site")
    }

    /// A whole replacement that differs from the committed targets: the model target is renamed and
    /// a Docker application target is added.
    fn replacement(&self) -> Vec<ExecutionTarget> {
        let mut targets = self.committed.clone();
        let model = target_by_role(&targets, "model");
        for target in &mut targets {
            if target.execution_target_id == model.execution_target_id {
                target.display_name = "Renamed model target".to_owned();
            }
        }
        targets.push(docker_application_target(WORKER));
        targets
    }

    /// The proposal the worker sends with `targets`, from a connection that proved its own
    /// certificate, plus the token reporting that connection closed.
    fn proposal(
        &self,
        targets: Vec<ExecutionTarget>,
        observation: Option<NodeObservationConfiguration>,
    ) -> (Request<ProposeRescanRequest>, CancellationToken) {
        self.proposal_as(
            WORKER,
            WORKER,
            &self.certificate_der.clone(),
            targets,
            observation,
        )
    }

    /// The proposal naming `node_id`, authenticated as `identity`, from a connection that proved
    /// its own certificate, and naming `folder_certificate` as its folder's own.
    fn proposal_as(
        &self,
        identity: &str,
        node_id: &str,
        folder_certificate: &[u8],
        targets: Vec<ExecutionTarget>,
        observation: Option<NodeObservationConfiguration>,
    ) -> (Request<ProposeRescanRequest>, CancellationToken) {
        let mut request = Request::new(ProposeRescanRequest {
            node_certificate_der: folder_certificate.to_vec(),
            node_id: node_id.to_owned(),
            targets,
            observation,
        });
        request
            .extensions_mut()
            .insert(AuthenticatedMachineIdentity {
                site_id: self.fixture.site.site_id.clone(),
                node_id: identity.to_owned(),
                role: PrivateNodeRole::Worker,
            });
        let (connection, closed) =
            PrivateConnectionInfo::presented(peer_address(), self.certificate_der.clone());
        request.extensions_mut().insert(connection);
        (request, closed)
    }

    /// Answers one proposal inline.
    async fn propose(
        &self,
        request: Request<ProposeRescanRequest>,
    ) -> Result<ProposeRescanResponse, Status> {
        self.service
            .propose_rescan(request)
            .await
            .map(Response::into_inner)
    }

    /// Runs one proposal in its own task, so the test can decide on it while it waits.
    fn propose_in_task(
        &self,
        request: Request<ProposeRescanRequest>,
    ) -> JoinHandle<Result<ProposeRescanResponse, Status>> {
        let rescans = self.registry.shared_for_test();
        tokio::spawn(async move {
            RescanService::new(rescans)
                .propose_rescan(request)
                .await
                .map(Response::into_inner)
        })
    }

    /// Waits for the re-scan to show a proposal under review and returns its identity, reporting the
    /// last state it observed when none appears.
    async fn under_review(&self, rescan_id: &str) -> String {
        let RescanStatus::AwaitingApproval { proposal_id, .. } = self
            .wait_for(rescan_id, "a proposal under review", |status| {
                matches!(status, RescanStatus::AwaitingApproval { .. })
            })
            .await
        else {
            unreachable!("the wait returns only the state it waited for");
        };
        proposal_id
    }

    /// Waits for the re-scan to end committed and returns that state.
    async fn committed_status(&self, rescan_id: &str) -> RescanStatus {
        self.wait_for(rescan_id, "a committed state", |status| {
            matches!(status, RescanStatus::Committed(_))
        })
        .await
    }

    /// Waits for the re-scan to expire.
    async fn expired(&self, rescan_id: &str) {
        self.wait_for(rescan_id, "an expired state", |status| {
            matches!(status, RescanStatus::Expired)
        })
        .await;
    }

    /// Records `targets` through an approved re-scan, as a node proposing them from a folder that
    /// installs `observation`, and returns the node's answer.
    async fn commit_replacement(
        &self,
        targets: Vec<ExecutionTarget>,
        observation: NodeObservationConfiguration,
    ) -> ProposeRescanResponse {
        let rescan_id = self.invite().await;
        let (request, _connection) = self.proposal(targets, Some(observation));
        let answer = self.propose_in_task(request);
        let proposal_id = self.under_review(&rescan_id).await;
        self.registry
            .approve(&rescan_id, &proposal_id)
            .expect("allow the proposal");
        answer.await.expect("the re-scan answer").expect("commit")
    }

    /// Follows the re-scan until `wanted` holds of its state, within a deadline that leaves room for
    /// a loaded host, and reports the last state it observed when that never happens.
    async fn wait_for(
        &self,
        rescan_id: &str,
        what: &str,
        wanted: impl Fn(&RescanStatus) -> bool,
    ) -> RescanStatus {
        let mut watch = self.registry.watch(rescan_id).expect("the re-scan");
        let reached = async {
            let mut status = watch.status();
            while !wanted(&status) {
                status = watch.changed().await;
            }
            status
        };
        match tokio::time::timeout(Duration::from_secs(30), reached).await {
            Ok(status) => status,
            Err(_) => panic!(
                "the re-scan never reached {what}; last state {:?}",
                self.status(rescan_id)
            ),
        }
    }

    /// The re-scan's current state.
    fn status(&self, rescan_id: &str) -> RescanStatus {
        self.registry
            .watch(rescan_id)
            .expect("the re-scan")
            .status()
    }

    /// The target ids of `targets`, for comparing what was recorded.
    fn ids(targets: &[ExecutionTarget]) -> Vec<String> {
        targets
            .iter()
            .map(|target| target.execution_target_id.clone())
            .collect()
    }
}

/// The worker's proposal is refused before anything is reviewed when its folder names a certificate
/// other than the identity the private connection proved.
#[tokio::test]
async fn a_proposal_naming_another_certificate_than_the_connection_proved_is_refused() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;

    let (request, _connection) = harness.proposal_as(
        WORKER,
        WORKER,
        b"another-node-certificate",
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose(request).await;

    assert_eq!(
        answer.expect_err("refusal").code(),
        Code::FailedPrecondition
    );
    assert!(harness.site.recorded().is_empty());
    assert_eq!(
        harness.site.target_ids(WORKER),
        Harness::ids(&harness.committed)
    );
    assert_eq!(
        harness.status(&rescan_id),
        RescanStatus::Waiting { last_attempt: None }
    );
}

/// The proposal is refused when the authenticated connection belongs to a different node than the
/// one the proposal replaces.
#[tokio::test]
async fn a_proposal_authenticated_as_another_node_is_refused() {
    let harness = Harness::new();
    harness.invite().await;

    let (request, _connection) = harness.proposal_as(
        "node-other-worker",
        WORKER,
        &harness.certificate_der.clone(),
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose(request).await;

    assert_eq!(answer.expect_err("refusal").code(), Code::Unauthenticated);
    assert!(harness.site.recorded().is_empty());
}

/// A node the site does not declare has no whole-node base to replace, so its proposal is refused
/// as unknown even while another node's invitation is open.
#[tokio::test]
async fn a_proposal_from_a_node_the_site_does_not_declare_is_refused() {
    let harness = Harness::new();
    harness.invite().await;

    let (request, _connection) = harness.proposal_as(
        "node-gone",
        "node-gone",
        &harness.certificate_der.clone(),
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose(request).await;

    assert_eq!(answer.expect_err("refusal").code(), Code::NotFound);
    assert!(harness.site.recorded().is_empty());
}

/// A node whose folder installs no observation configuration cannot be compared against the site,
/// so its proposal is refused before any review.
#[tokio::test]
async fn a_proposal_without_an_observation_configuration_is_refused() {
    let harness = Harness::new();
    harness.invite().await;

    let (request, _connection) = harness.proposal(harness.replacement(), None);
    let answer = harness.propose(request).await;

    assert_eq!(
        answer.expect_err("refusal").code(),
        Code::FailedPrecondition
    );
    assert!(harness.site.recorded().is_empty());
}

/// An invitation that expired refuses its node and records nothing, so a node that answered late
/// keeps the targets its folder already installs.
#[tokio::test]
async fn an_expired_invitation_refuses_its_node() {
    let timing = Timing::test().rescan;
    let harness = Harness::new();
    let rescan_id = harness.invite().await;

    harness
        .clock
        .advance(timing.invitation_lifetime + Duration::from_secs(1));
    harness.expired(&rescan_id).await;

    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose(request).await;

    assert_eq!(
        answer.expect_err("refusal").code(),
        Code::FailedPrecondition
    );
    assert!(harness.site.recorded().is_empty());
    assert_eq!(
        harness.site.target_ids(WORKER),
        Harness::ids(&harness.committed)
    );
}

/// A node that was never invited has nothing to answer.
#[tokio::test]
async fn a_node_that_was_never_invited_is_refused() {
    let harness = Harness::new();

    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose(request).await;

    assert_eq!(
        answer.expect_err("refusal").code(),
        Code::FailedPrecondition
    );
    assert!(harness.site.recorded().is_empty());
}

/// The site manager's own targets are not replaced over the private handshake: the invitation
/// refuses to start one.
#[tokio::test]
async fn a_site_manager_node_cannot_be_invited_to_re_scan() {
    let harness = Harness::new();
    let site = harness.durable();
    let manager = site
        .nodes
        .iter()
        .find(|node| node.site_manager.is_some())
        .expect("the site's manager node");

    let error = harness
        .registry
        .start(&manager.node_id)
        .await
        .expect_err("no invitation for the site manager");

    assert!(matches!(
        error,
        RescanRegistryError::ManagerNode { node_id } if node_id == manager.node_id
    ));
}

/// A refused proposal answers its node, records nothing, and leaves the invitation usable with the
/// refusal recorded as the latest answer.
#[tokio::test]
async fn an_unapproved_proposal_is_refused_and_the_site_keeps_its_targets() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let replacement = harness.replacement();
    let (request, _connection) =
        harness.proposal(replacement, Some(harness.base.observation.clone()));
    let answer = harness.propose_in_task(request);

    let proposal_id = harness.under_review(&rescan_id).await;
    let review = match harness.status(&rescan_id) {
        RescanStatus::AwaitingApproval { review, .. } => *review,
        status => panic!("expected a proposal under review, saw {status:?}"),
    };
    assert_eq!(review.node_id, WORKER);
    assert_eq!(review.classification.removed, Vec::new());
    assert_eq!(review.classification.added.len(), 1);
    assert_eq!(review.classification.changed.len(), 1);

    harness
        .registry
        .reject(&rescan_id, &proposal_id)
        .expect("refuse the proposal");
    let refusal = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(refusal.code(), Code::FailedPrecondition);
    assert!(harness.site.recorded().is_empty());
    assert_eq!(
        harness.site.target_ids(WORKER),
        Harness::ids(&harness.committed)
    );
    let status = harness.status(&rescan_id);
    assert!(matches!(
        status,
        RescanStatus::Waiting {
            last_attempt: Some(RescanAttempt {
                outcome: RescanAttemptOutcome::Refused,
                ..
            })
        }
    ));
}

/// An approved replacement is recorded once, and its node is answered the whole projection it must
/// install, including the digest of the observation configuration and the restart it needs.
#[tokio::test]
async fn an_approved_replacement_is_recorded_once_and_answered_to_its_node() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let replacement = harness.replacement();
    let (request, _connection) =
        harness.proposal(replacement.clone(), Some(harness.base.observation.clone()));
    let answer = harness.propose_in_task(request);

    let proposal_id = harness.under_review(&rescan_id).await;
    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    let committed = answer.await.expect("the re-scan answer").expect("commit");

    let committed = match committed.outcome {
        Some(Outcome::Committed(committed)) => committed,
        outcome => panic!("expected the committed replacement, saw {outcome:?}"),
    };
    assert_eq!(committed.node_id, WORKER);
    assert_eq!(Harness::ids(&committed.targets), Harness::ids(&replacement));
    assert_eq!(
        committed.observation_configuration_sha256,
        NodeObservationConfigurationDigest::for_configuration(
            &committed
                .observation
                .expect("the committed observation configuration")
        )
        .expect("digest of the committed observation configuration")
        .as_str()
    );
    assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Committed(_)
    ));
}

/// A node whose folder lags a replacement the site already recorded proposes it again with no open
/// re-scan and gets the site's declaration, as often as it asks and however long after the commit:
/// nothing is reviewed or written again.
#[tokio::test]
async fn a_node_whose_folder_lags_the_site_converges_on_its_declaration() {
    let timing = Timing::test().rescan;
    let harness = Harness::new();
    let replacement = harness.replacement();
    let observation = harness.base.observation.clone();
    let committed = harness
        .commit_replacement(replacement.clone(), observation.clone())
        .await;
    let declared = harness.durable();

    for retention_passed in [false, false, true] {
        if retention_passed {
            harness
                .clock
                .advance(timing.ended_retention + Duration::from_secs(1));
        }
        let converged = harness
            .propose(
                harness
                    .proposal(replacement.clone(), Some(observation.clone()))
                    .0,
            )
            .await
            .expect("the site's declaration");

        assert_eq!(converged, committed);
        assert_eq!(harness.durable(), declared);
        assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);
    }
}

/// A node whose folder already installs what the site declares is answered unchanged with no open
/// re-scan.
#[tokio::test]
async fn an_unchanged_proposal_without_an_open_re_scan_answers_unchanged() {
    let harness = Harness::new();

    let (request, _connection) = harness.proposal(
        harness.committed.clone(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose(request).await.expect("answer");

    assert_eq!(
        answer.outcome,
        Some(Outcome::NoOp(RescanNoOp {
            node_id: WORKER.to_owned(),
        }))
    );
    assert!(harness.site.recorded().is_empty());
}

/// A proposal the site does not declare yet needs an open re-scan; without one, a valid proposal and
/// an invalid one are refused alike and nothing is recorded.
#[tokio::test]
async fn a_changed_proposal_without_an_open_re_scan_is_refused() {
    let harness = Harness::new();
    let declared = harness.durable();
    let observation = harness.base.observation.clone();
    let mut invalid = harness.replacement();
    invalid.push(docker_application_target(WORKER));

    let (request, _connection) = harness.proposal(harness.replacement(), Some(observation.clone()));
    let refusal = harness.propose(request).await.expect_err("refusal");
    let (request, _connection) = harness.proposal(invalid, Some(observation));
    let invalid = harness.propose(request).await.expect_err("refusal");

    assert_eq!(refusal.code(), Code::FailedPrecondition);
    assert_eq!(
        refusal.message(),
        "no re-scan is open for this node; start one before running the command again"
    );
    assert_eq!(invalid.code(), Code::FailedPrecondition);
    assert!(harness.site.recorded().is_empty());
    assert_eq!(harness.durable(), declared);
}

/// A converged answer ends the node's waiting re-scan with the site's declaration, which its
/// watcher sees, without asking the operator.
#[tokio::test]
async fn a_converged_proposal_ends_the_waiting_re_scan_committed() {
    let harness = Harness::new();
    let replacement = harness.replacement();
    let observation = harness.base.observation.clone();
    let committed = harness
        .commit_replacement(replacement.clone(), observation.clone())
        .await;
    let rescan_id = harness.invite().await;
    let mut watch = harness.registry.watch(&rescan_id).expect("the re-scan");

    let converged = harness
        .propose(harness.proposal(replacement.clone(), Some(observation)).0)
        .await
        .expect("the site's declaration");

    assert_eq!(converged, committed);
    let RescanStatus::Committed(shown) = watch.status() else {
        panic!("expected a committed re-scan, saw {:?}", watch.status());
    };
    let Some(Outcome::Committed(answered)) = committed.outcome else {
        unreachable!("the commit answered a committed replacement");
    };
    assert_eq!(shown.node_id, WORKER);
    assert_eq!(shown.targets, answered.targets);
    assert_eq!(
        shown.observation_configuration_sha256,
        answered.observation_configuration_sha256
    );
    assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);
}

/// A new start replaces the node's waiting re-scan: the replaced one ends cancelled, which its
/// watcher sees, and the new one answers the node.
#[tokio::test]
async fn a_new_start_replaces_a_waiting_re_scan() {
    let harness = Harness::new();
    let first = harness.invite().await;
    let mut watch = harness.registry.watch(&first).expect("the first re-scan");

    let second = harness.invite().await;

    assert_ne!(second, first);
    assert_eq!(watch.status(), RescanStatus::Cancelled);
    assert!(matches!(
        harness.status(&second),
        RescanStatus::Waiting { last_attempt: None }
    ));
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&second).await;
    harness
        .registry
        .approve(&second, &proposal_id)
        .expect("allow the proposal");
    answer.await.expect("the re-scan answer").expect("commit");
    assert_eq!(harness.status(&first), RescanStatus::Cancelled);
    assert_eq!(
        harness.site.recorded(),
        vec![Harness::ids(&harness.replacement())]
    );
}

/// A new start ends the replaced re-scan's proposal under review: its node is answered that the
/// re-scan ended before the decision, nothing is recorded, and the new re-scan waits afresh.
#[tokio::test]
async fn a_new_start_ends_the_proposal_under_review_of_the_re_scan_it_replaces() {
    let harness = Harness::new();
    let first = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);
    harness.under_review(&first).await;

    let second = harness.invite().await;
    let ended = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(ended.code(), Code::Aborted);
    assert_eq!(ended.message(), "this re-scan ended before the decision");
    assert_eq!(harness.status(&first), RescanStatus::Cancelled);
    assert_eq!(
        harness.status(&second),
        RescanStatus::Waiting { last_attempt: None }
    );
    assert!(harness.site.recorded().is_empty());
}

/// A commit that ended the re-scan before the waiting handler ran again still answers that handler
/// with the recorded replacement, never with a re-scan that ended before the decision.
#[tokio::test]
async fn a_commit_concluded_before_its_handler_runs_again_answers_committed() {
    // The handler sees the decision and the re-scan's end at once; repeated so that a handler
    // picking either at random would be caught.
    for _ in 0..8 {
        let harness = Harness::new();
        let rescan_id = harness.invite().await;
        let replacement = harness.replacement();
        let (request, _connection) =
            harness.proposal(replacement.clone(), Some(harness.base.observation.clone()));
        let mut answer = harness.service.propose_rescan(request);
        let proposal_id = tokio::select! {
            biased;
            answered = &mut answer => panic!("answered before a decision: {answered:?}"),
            proposal_id = harness.under_review(&rescan_id) => proposal_id,
        };

        harness
            .registry
            .approve(&rescan_id, &proposal_id)
            .expect("allow the proposal");
        harness.committed_status(&rescan_id).await;
        let committed = answer.await.expect("the recorded replacement").into_inner();

        let Some(Outcome::Committed(committed)) = committed.outcome else {
            panic!(
                "expected the committed replacement, saw {:?}",
                committed.outcome
            );
        };
        assert_eq!(Harness::ids(&committed.targets), Harness::ids(&replacement));
        assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);
    }
}

/// A start refused while an approved replacement is being recorded leaves the node's re-scans as
/// they were: the one it replaced earlier stays readable.
#[tokio::test]
async fn a_refused_start_keeps_the_replaced_re_scan_readable() {
    let harness = Harness::new();
    let replaced = harness.invite().await;
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&rescan_id).await;
    let write = harness.site.hold_next_write();
    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    write.reached().await;

    let refused = harness.registry.start(WORKER).await;
    write.release();
    answer.await.expect("the re-scan answer").expect("commit");

    assert!(matches!(
        refused,
        Err(RescanRegistryError::CommitInProgress)
    ));
    assert_eq!(harness.status(&replaced), RescanStatus::Cancelled);
}

/// A start while the node's approved replacement is being recorded is refused as a failed
/// precondition, and the commit still completes.
#[tokio::test]
async fn a_start_while_the_approved_replacement_is_written_is_refused() {
    let harness = Harness::new();
    let management = RescanManagementService::new(
        harness.registry.clone(),
        Arc::clone(&harness.clock) as Arc<dyn Clock>,
        Duration::from_secs(15),
    );
    let rescan_id = harness.invite().await;
    let replacement = harness.replacement();
    let (request, _connection) =
        harness.proposal(replacement.clone(), Some(harness.base.observation.clone()));
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&rescan_id).await;
    let write = harness.site.hold_next_write();
    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    write.reached().await;

    let refused = management
        .start_rescan(Request::new(StartRescanRequest {
            node_id: WORKER.to_owned(),
        }))
        .await
        .expect_err("a commit is in progress");
    write.release();
    let committed = answer.await.expect("the re-scan answer").expect("commit");

    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(
        refused.message(),
        "an approved replacement is being recorded; wait for the re-scan to end"
    );
    assert!(matches!(committed.outcome, Some(Outcome::Committed(_))));
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Committed(_)
    ));
    assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);
}

/// A whole projection equal to what the site declares and the node installs answers unchanged,
/// writes no bytes anywhere, and asks for no restart.
#[tokio::test]
async fn an_unchanged_whole_projection_answers_unchanged_and_writes_no_bytes() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;

    let (request, _connection) = harness.proposal(
        harness.committed.clone(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose(request).await.expect("answer");

    assert_eq!(
        answer.outcome,
        Some(Outcome::NoOp(RescanNoOp {
            node_id: WORKER.to_owned(),
        }))
    );
    assert!(harness.site.recorded().is_empty());
    assert_eq!(
        harness.site.target_ids(WORKER),
        Harness::ids(&harness.committed)
    );
    assert_eq!(
        harness.status(&rescan_id),
        RescanStatus::NoOp {
            node_id: WORKER.to_owned()
        }
    );
}

/// A proposal whose base moved while the operator was asked is refused at the commit rather than
/// written over the newer declaration: the node must re-scan against the current base.
#[tokio::test]
async fn a_base_that_moved_before_the_commit_refuses_the_replacement() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);

    let proposal_id = harness.under_review(&rescan_id).await;
    let mut moved = harness.durable();
    let mut extra = docker_application_target(WORKER);
    extra.execution_target_id = "node-worker-extra-target".to_owned();
    moved.execution_targets.push(extra);
    harness.site.replace_site(moved);

    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    let refusal = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(refusal.code(), Code::FailedPrecondition);
    assert!(harness.site.recorded().is_empty());
    assert_eq!(harness.site.target_ids(WORKER).len(), 3);
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Failed { .. }
    ));
}

/// A pin the site withdrew between the proposal and the commit refuses the commit: the node is no
/// longer the identity the site trusts, so its replacement is not recorded.
#[tokio::test]
async fn a_pin_the_site_withdrew_refuses_the_commit() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);

    let proposal_id = harness.under_review(&rescan_id).await;
    harness.site.withdraw_pin();

    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    let refusal = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(refusal.code(), Code::FailedPrecondition);
    assert!(harness.site.recorded().is_empty());
    assert_eq!(
        harness.site.target_ids(WORKER),
        Harness::ids(&harness.committed)
    );
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Failed { .. }
    ));
}

/// A replacement removing a target a deployment still uses is refused before the operator is asked,
/// and the site keeps every target the deployment needs.
#[tokio::test]
async fn a_replacement_removing_a_used_target_is_refused_before_the_operator_is_asked() {
    let harness = Harness::new();
    let model_target = target_by_role(&harness.committed, "model");
    let mut site = harness.durable();
    declare_model_deployment(&mut site, "worker-model", &model_target.execution_target_id);
    harness.site.replace_site(site);
    let rescan_id = harness.invite().await;

    let unused = harness
        .committed
        .iter()
        .filter(|target| target.execution_target_id != model_target.execution_target_id)
        .cloned()
        .collect::<Vec<_>>();
    let (request, _connection) = harness.proposal(unused, Some(harness.base.observation.clone()));
    let answer = harness.propose(request).await;

    assert_eq!(
        answer.expect_err("refusal").code(),
        Code::FailedPrecondition
    );
    assert!(harness.site.recorded().is_empty());
    assert_eq!(
        harness.site.target_ids(WORKER),
        Harness::ids(&harness.committed)
    );
    let status = harness.status(&rescan_id);
    assert!(matches!(
        status,
        RescanStatus::Waiting {
            last_attempt: Some(RescanAttempt {
                outcome: RescanAttemptOutcome::Failed(_),
                ..
            })
        }
    ));
}

/// A second proposal while one awaits the operator is refused, so only one replacement of a node is
/// ever under review; the first one still commits.
#[tokio::test]
async fn a_second_proposal_while_one_awaits_the_operator_is_refused() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let observation = harness.base.observation.clone();
    let (request, _connection) = harness.proposal(harness.replacement(), Some(observation.clone()));
    let answer = harness.propose_in_task(request);

    let proposal_id = harness.under_review(&rescan_id).await;
    let (second, _second_connection) =
        harness.proposal(harness.committed.clone(), Some(observation));
    let refusal = harness.propose(second).await.expect_err("refusal");
    assert_eq!(refusal.code(), Code::FailedPrecondition);

    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    answer
        .await
        .expect("the re-scan answer")
        .expect("the first proposal commits");
    assert_eq!(harness.site.recorded().len(), 1);
}

/// A node that closes its connection before the decision is answered as cancelled, and the
/// invitation stays usable: the retry under the same invitation commits exactly once.
#[tokio::test]
async fn a_node_that_closes_its_connection_can_retry_the_same_invitation() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let replacement = harness.replacement();
    let observation = harness.base.observation.clone();

    let (request, connection) = harness.proposal(replacement.clone(), Some(observation.clone()));
    let first = harness.propose_in_task(request);
    let _proposal_id = harness.under_review(&rescan_id).await;
    connection.cancel();
    let lost = first
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(lost.code(), Code::Cancelled);
    assert!(harness.site.recorded().is_empty());
    assert_eq!(
        harness.status(&rescan_id),
        RescanStatus::Waiting { last_attempt: None }
    );

    let (request, _connection) = harness.proposal(replacement.clone(), Some(observation));
    let retry = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&rescan_id).await;
    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the retried proposal");
    retry
        .await
        .expect("the re-scan answer")
        .expect("the retried proposal commits");

    assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Committed(_)
    ));
}

/// Cancelling a re-scan ends the proposal its node is waiting on and refuses its invitation from
/// then on.
#[tokio::test]
async fn a_cancelled_re_scan_ends_the_proposal_its_node_is_waiting_on() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);

    harness.under_review(&rescan_id).await;
    harness
        .registry
        .cancel(&rescan_id)
        .expect("cancel the re-scan");
    let ended = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(ended.code(), Code::Aborted);
    assert!(harness.site.recorded().is_empty());
    assert_eq!(harness.status(&rescan_id), RescanStatus::Cancelled);

    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    assert_eq!(
        harness.propose(request).await.expect_err("refusal").code(),
        Code::FailedPrecondition
    );
}

/// A write that fails answers its node a failure, records nothing, and fails the re-scan, so no
/// later approval can claim a replacement the site never took.
#[tokio::test]
async fn a_failed_write_answers_a_failure_and_fails_the_re_scan() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);

    let proposal_id = harness.under_review(&rescan_id).await;
    harness.site.set_write(WriteScript::Failed);
    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    let failure = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(failure.code(), Code::Internal);
    assert_eq!(
        failure.message(),
        "the site could not record the replacement; nothing was written"
    );
    assert!(harness.site.recorded().is_empty());
    assert_eq!(
        harness.site.target_ids(WORKER),
        Harness::ids(&harness.committed)
    );
    // The storage cause is logged, never sent to the node or shown to the operator.
    let RescanStatus::Failed { reason } = harness.status(&rescan_id) else {
        panic!("expected the re-scan to fail");
    };
    assert_eq!(reason, failure.message());
}

/// A write whose outcome is unknown and did not reach the site fails closed: the node is answered
/// that the outcome is unknown and must not install anything it was not told was committed.
#[tokio::test]
async fn an_uncertain_write_that_did_not_reach_the_site_fails_closed() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);

    let proposal_id = harness.under_review(&rescan_id).await;
    harness
        .site
        .set_write(WriteScript::Uncertain { landed: false });
    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    let failure = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(failure.code(), Code::Internal);
    assert_eq!(
        failure.message(),
        "the site could not confirm whether it recorded the replacement; nothing else changed, so run the re-scan again once the storage cause is resolved"
    );
    assert_eq!(
        harness.site.target_ids(WORKER),
        Harness::ids(&harness.committed)
    );
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Failed { .. }
    ));
}

/// A write whose outcome is unknown but did reach the site is answered by comparing the durable
/// declaration: the recorded replacement is committed and never rolled back.
#[tokio::test]
async fn an_uncertain_write_that_reached_the_site_is_answered_committed() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let replacement = harness.replacement();
    let (request, _connection) =
        harness.proposal(replacement.clone(), Some(harness.base.observation.clone()));
    let answer = harness.propose_in_task(request);

    let proposal_id = harness.under_review(&rescan_id).await;
    harness
        .site
        .set_write(WriteScript::Uncertain { landed: true });
    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    let committed = answer.await.expect("the re-scan answer").expect("commit");

    assert!(matches!(committed.outcome, Some(Outcome::Committed(_))));
    assert_eq!(harness.site.target_ids(WORKER), Harness::ids(&replacement));
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Committed(_)
    ));
}

/// Answers that failed validation are bounded: once a re-scan's allowance runs out it ends as
/// failed, so a node cannot keep offering replacements under one invitation.
#[tokio::test]
async fn a_re_scan_ends_failed_once_its_answers_ran_out() {
    let harness = Harness::with_limits(RescanLimits {
        max_active_rescans: 4,
        max_failed_attempts: 2,
    });
    let rescan_id = harness.invite().await;
    let model_target = target_by_role(&harness.committed, "model");
    let mut site = harness.durable();
    declare_model_deployment(&mut site, "worker-model", &model_target.execution_target_id);
    harness.site.replace_site(site);
    let unused = harness
        .committed
        .iter()
        .filter(|target| target.execution_target_id != model_target.execution_target_id)
        .cloned()
        .collect::<Vec<_>>();

    for _ in 0..2 {
        let (request, _connection) =
            harness.proposal(unused.clone(), Some(harness.base.observation.clone()));
        assert_eq!(
            harness.propose(request).await.expect_err("refusal").code(),
            Code::FailedPrecondition
        );
    }

    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Failed { .. }
    ));
    let (request, _connection) = harness.proposal(unused, Some(harness.base.observation.clone()));
    assert_eq!(
        harness.propose(request).await.expect_err("refusal").code(),
        Code::FailedPrecondition
    );
    assert!(harness.site.recorded().is_empty());
}

/// The management surface starts an invitation for a declared worker, shows the proposal its node
/// sends, and carries the operator's decision to it.
#[tokio::test]
async fn the_management_surface_starts_an_invitation_and_decides_its_proposal() {
    let harness = Harness::new();
    let management = RescanManagementService::new(
        harness.registry.clone(),
        Arc::clone(&harness.clock) as Arc<dyn Clock>,
        Duration::from_secs(15),
    );

    let started = management
        .start_rescan(Request::new(StartRescanRequest {
            node_id: WORKER.to_owned(),
        }))
        .await
        .expect("invitation")
        .into_inner();
    assert!(!started.rescan_id.is_empty());
    assert!(started.expires_at.is_some());
    assert!(matches!(
        harness.status(&started.rescan_id),
        RescanStatus::Waiting { last_attempt: None }
    ));

    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&started.rescan_id).await;

    management
        .approve_rescan(Request::new(ApproveRescanRequest {
            rescan_id: started.rescan_id.clone(),
            proposal_id: proposal_id.clone(),
        }))
        .await
        .expect("approval");
    let committed = answer.await.expect("the re-scan answer").expect("commit");
    assert!(matches!(committed.outcome, Some(Outcome::Committed(_))));

    // A decision on a proposal that is no longer under review is refused, and so is a call about a
    // re-scan that ended.
    let stale = management
        .reject_rescan(Request::new(RejectRescanRequest {
            rescan_id: started.rescan_id.clone(),
            proposal_id,
        }))
        .await
        .expect_err("no proposal to refuse");
    assert_eq!(stale.code(), Code::NotFound);
    let unknown = management
        .cancel_rescan(Request::new(CancelRescanRequest {
            rescan_id: started.rescan_id,
        }))
        .await
        .expect_err("no open re-scan");
    assert_eq!(unknown.code(), Code::NotFound);
}

/// A decision naming a proposal other than the one under review is refused, so an operator cannot
/// decide a replacement the node no longer waits on.
#[tokio::test]
async fn a_decision_naming_another_proposal_is_refused() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);
    harness.under_review(&rescan_id).await;

    let error = harness
        .registry
        .approve(&rescan_id, "another-proposal")
        .expect_err("not the proposal under review");
    assert!(matches!(error, RescanRegistryError::StaleProposal));

    harness.registry.cancel(&rescan_id).expect("cancel");
    answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");
}

/// A node the site stopped declaring between its proposal and the approval has no whole-node base
/// left to replace, so the commit refuses its replacement instead of writing the node back.
#[tokio::test]
async fn a_node_the_site_stopped_declaring_is_refused_at_the_commit() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);

    let proposal_id = harness.under_review(&rescan_id).await;
    let mut removed = harness.durable();
    removed.nodes.retain(|node| node.node_id != WORKER);
    harness.site.replace_site(removed);

    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    let refusal = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(refusal.code(), Code::NotFound);
    assert!(harness.site.recorded().is_empty());
    assert_eq!(
        harness.site.target_ids(WORKER),
        Harness::ids(&harness.committed)
    );
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Failed { .. }
    ));
}

/// A deployment placed on a target the approved replacement changes, after the commit read the site
/// and before it wrote, refuses the whole replacement under the site lock and leaves the site as
/// the placement left it.
#[tokio::test]
async fn a_deployment_placed_while_the_commit_runs_refuses_the_replacement() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&rescan_id).await;
    let write = harness.site.hold_next_write();

    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    write.reached().await;
    let mut placed = harness.durable();
    let model_target = target_by_role(&harness.committed, "model");
    declare_model_deployment(
        &mut placed,
        "worker-model",
        &model_target.execution_target_id,
    );
    harness.site.replace_site(placed.clone());
    write.release();
    let refusal = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    assert_eq!(refusal.code(), Code::FailedPrecondition);
    assert!(
        refusal.message().contains("worker-model"),
        "{}",
        refusal.message()
    );
    assert!(harness.site.recorded().is_empty());
    assert_eq!(harness.durable(), placed);
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Failed { .. }
    ));
}

/// A node whose connection drops while its approved replacement is being written still finds the
/// re-scan committed, and its retry converges on the recorded replacement without another write.
#[tokio::test]
async fn a_connection_dropped_during_the_commit_still_records_the_replacement() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let replacement = harness.replacement();
    let observation = harness.base.observation.clone();
    let (request, _connection) = harness.proposal(replacement.clone(), Some(observation.clone()));
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&rescan_id).await;
    let write = harness.site.hold_next_write();

    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    write.reached().await;
    // The server drops the handler of a request whose connection went away.
    answer.abort();
    let dropped = answer.await.expect_err("the handler was dropped");
    assert!(dropped.is_cancelled());
    write.release();

    let status = harness.committed_status(&rescan_id).await;
    let RescanStatus::Committed(committed) = status else {
        unreachable!("the wait returns only a committed state");
    };
    assert_eq!(Harness::ids(&committed.targets), Harness::ids(&replacement));
    assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);

    let retry = harness
        .propose(harness.proposal(replacement.clone(), Some(observation)).0)
        .await
        .expect("the site's declaration");
    let converged = match retry.outcome {
        Some(Outcome::Committed(converged)) => converged,
        outcome => panic!("expected the committed replacement, saw {outcome:?}"),
    };
    assert_eq!(converged.targets, committed.targets);
    assert_eq!(
        converged.observation_configuration_sha256,
        committed.observation_configuration_sha256
    );
    assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);
}

/// A handler dropped between the approval and its next poll, as the server does when the node's
/// stream resets, loses nothing: the approval started the commit, which records the replacement.
#[tokio::test]
async fn a_handler_dropped_right_after_the_approval_still_commits() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let replacement = harness.replacement();
    let (request, _connection) =
        harness.proposal(replacement.clone(), Some(harness.base.observation.clone()));
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&rescan_id).await;

    // No await separates the approval from the drop, so the handler never saw the decision.
    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    answer.abort();
    assert!(
        answer
            .await
            .expect_err("the handler was dropped")
            .is_cancelled()
    );

    let RescanStatus::Committed(committed) = harness.committed_status(&rescan_id).await else {
        unreachable!("the wait returns only a committed state");
    };
    assert_eq!(Harness::ids(&committed.targets), Harness::ids(&replacement));
    assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);
}

/// A commit that cannot even read the node's pin ends the re-scan failed with the answer its node
/// got, rather than leaving it awaiting a decision on a proposal nobody waits on.
#[tokio::test]
async fn a_commit_that_cannot_read_the_pin_ends_the_re_scan_failed() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&rescan_id).await;

    harness.site.break_pin_reads();
    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    let failure = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");

    let reason = "the site could not record the replacement; nothing was written";
    assert_eq!(failure.code(), Code::Internal);
    assert_eq!(failure.message(), reason);
    assert_eq!(
        harness.status(&rescan_id),
        RescanStatus::Failed {
            reason: reason.to_owned()
        }
    );
    assert!(harness.site.recorded().is_empty());
    harness.invite().await;
}

/// A cancel while the approved replacement is being written is refused as a failed precondition,
/// and the re-scan ends with what the site recorded.
#[tokio::test]
async fn a_cancel_while_the_approved_replacement_is_written_is_refused() {
    let harness = Harness::new();
    let management = RescanManagementService::new(
        harness.registry.clone(),
        Arc::clone(&harness.clock) as Arc<dyn Clock>,
        Duration::from_secs(15),
    );
    let rescan_id = harness.invite().await;
    let replacement = harness.replacement();
    let (request, _connection) =
        harness.proposal(replacement.clone(), Some(harness.base.observation.clone()));
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&rescan_id).await;
    let write = harness.site.hold_next_write();

    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    write.reached().await;
    let refused = management
        .cancel_rescan(Request::new(CancelRescanRequest {
            rescan_id: rescan_id.clone(),
        }))
        .await
        .expect_err("a commit is in progress");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(
        refused.message(),
        "an approved replacement is being recorded; wait for the re-scan to end"
    );
    write.release();
    let committed = answer.await.expect("the re-scan answer").expect("commit");

    assert!(matches!(committed.outcome, Some(Outcome::Committed(_))));
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::Committed(_)
    ));
    assert_eq!(harness.site.recorded(), vec![Harness::ids(&replacement)]);
}

/// While an approved replacement is being written, neither a cancel nor a new re-scan of the node
/// gets in: a failed write ends only its own re-scan, and the next one starts waiting afresh.
#[tokio::test]
async fn a_failed_write_held_past_a_cancel_and_restart_ends_only_its_own_re_scan() {
    let harness = Harness::new();
    let first = harness.invite().await;
    let (request, _connection) = harness.proposal(
        harness.replacement(),
        Some(harness.base.observation.clone()),
    );
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&first).await;
    let write = harness.site.hold_next_write();
    harness.site.set_write(WriteScript::Failed);

    harness
        .registry
        .approve(&first, &proposal_id)
        .expect("allow the proposal");
    write.reached().await;
    assert!(matches!(
        harness.registry.cancel(&first),
        Err(RescanRegistryError::CommitInProgress)
    ));
    assert!(matches!(
        harness.registry.start(WORKER).await,
        Err(RescanRegistryError::CommitInProgress)
    ));
    write.release();
    let failure = answer
        .await
        .expect("the re-scan answer")
        .expect_err("refusal");
    assert_eq!(failure.code(), Code::Internal);
    assert_eq!(
        harness.status(&first),
        RescanStatus::Failed {
            reason: "the site could not record the replacement; nothing was written".to_owned()
        }
    );

    let second = harness.invite().await;
    assert_eq!(
        harness.status(&second),
        RescanStatus::Waiting { last_attempt: None }
    );
    assert!(harness.site.recorded().is_empty());
}

/// A refusal the proposal sees only after the re-scan was cancelled leaves the re-scan cancelled.
#[tokio::test]
async fn a_refusal_seen_after_a_cancel_leaves_the_re_scan_cancelled() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let rescans = harness.registry.shared_for_test();
    let rescan = rescans.open_rescan_for(WORKER).expect("the open re-scan");
    let replacement = super::derive_replacement(
        &harness.durable(),
        &rescans.declaration_rules(),
        WORKER,
        harness.replacement(),
        Some(&harness.base),
    )
    .expect("a valid replacement");
    let claim = rescan
        .review(
            harness.base.clone(),
            replacement,
            harness.certificate_der.clone(),
        )
        .expect("the proposal under review");
    let proposal_id = harness.under_review(&rescan_id).await;

    harness
        .registry
        .reject(&rescan_id, &proposal_id)
        .expect("refuse the proposal");
    harness
        .registry
        .cancel(&rescan_id)
        .expect("cancel the re-scan");
    claim.finish(Some(RescanAttemptOutcome::Refused));

    assert_eq!(harness.status(&rescan_id), RescanStatus::Cancelled);
}

/// An answer that fails validation while another proposal awaits the operator leaves that review
/// standing, and the operator's decision on it still commits.
#[tokio::test]
async fn a_failed_answer_while_another_awaits_the_operator_keeps_the_review() {
    let harness = Harness::new();
    let rescan_id = harness.invite().await;
    let observation = harness.base.observation.clone();
    let (request, _connection) = harness.proposal(harness.replacement(), Some(observation.clone()));
    let answer = harness.propose_in_task(request);
    let proposal_id = harness.under_review(&rescan_id).await;

    let mut invalid = harness.replacement();
    invalid.push(docker_application_target(WORKER));
    let (second, _second_connection) = harness.proposal(invalid, Some(observation));
    let refusal = harness.propose(second).await.expect_err("refusal");
    assert_eq!(refusal.code(), Code::FailedPrecondition);
    assert!(matches!(
        harness.status(&rescan_id),
        RescanStatus::AwaitingApproval { proposal_id: shown, .. } if shown == proposal_id
    ));

    harness
        .registry
        .approve(&rescan_id, &proposal_id)
        .expect("allow the proposal");
    answer
        .await
        .expect("the re-scan answer")
        .expect("the first proposal commits");
    assert_eq!(harness.site.recorded().len(), 1);
}

fn rules() -> SiteDeclarationRules {
    crate::test_support::site_declaration_rules()
}

fn committed_targets(
    site: &dotcore_proto::dotcore::site::v1::Site,
) -> Vec<dotcore_proto::dotcore::site::v1::ExecutionTarget> {
    site.execution_targets
        .iter()
        .filter(|target| target.site_node_id == WORKER)
        .cloned()
        .collect()
}

fn target_by_runtime(
    targets: &[dotcore_proto::dotcore::site::v1::ExecutionTarget],
    model: bool,
) -> dotcore_proto::dotcore::site::v1::ExecutionTarget {
    targets
        .iter()
        .find(|target| {
            matches!(
                target.runtime_binding,
                Some(execution_target::RuntimeBinding::ModelRuntime(_)) if model
            ) || matches!(
                target.runtime_binding,
                Some(execution_target::RuntimeBinding::ApplicationRuntime(_)) if !model
            )
        })
        .cloned()
        .expect("target")
}

fn model_target(
    site: &dotcore_proto::dotcore::site::v1::Site,
) -> dotcore_proto::dotcore::site::v1::ExecutionTarget {
    target_by_runtime(&committed_targets(site), true)
}

fn application_target(
    site: &dotcore_proto::dotcore::site::v1::Site,
) -> dotcore_proto::dotcore::site::v1::ExecutionTarget {
    target_by_runtime(&committed_targets(site), false)
}

fn derive(
    site: &dotcore_proto::dotcore::site::v1::Site,
    targets: Vec<dotcore_proto::dotcore::site::v1::ExecutionTarget>,
    base: Option<&super::RescanBase>,
) -> Result<RescanReplacement, RescanError> {
    derive_replacement(site, &rules(), WORKER, targets, base)
}

/// A model deployment declared on `target_id`.
fn model_deployment(
    id: &str,
    node_id: &str,
    target_id: &str,
    teardown: bool,
) -> ModelDeploymentDeclaration {
    ModelDeploymentDeclaration {
        model_deployment_id: id.to_owned(),
        model_deployment_name: "Worker model".to_owned(),
        placement: Some(ExactPlacement {
            site_node_id: node_id.to_owned(),
            execution_target_id: target_id.to_owned(),
        }),
        requested_parallel_shape: dotcore_proto::dotcore::catalog::v1::ModelParallelShape::One
            as i32,
        snapshot: Some(dotcore_domain::test_support::model::local_model_snapshot(
            "fixture-model",
        )),
        desired_state: if teardown {
            ModelDeploymentDesiredState::Teardown as i32
        } else {
            ModelDeploymentDesiredState::Present as i32
        },
        lifecycle_generation: 1,
        lifecycle_transition: if teardown {
            ModelDeploymentLifecycleTransition::Teardown as i32
        } else {
            ModelDeploymentLifecycleTransition::Create as i32
        },
        ..Default::default()
    }
}

/// An application deployment declared on `target`.
fn application_deployment(
    id: &str,
    target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
    teardown: bool,
) -> dotcore_proto::dotcore::application::v1::ApplicationDeploymentDeclaration {
    let placement = ExactPlacement {
        site_node_id: target.site_node_id.clone(),
        execution_target_id: target.execution_target_id.clone(),
    };
    dotcore_proto::dotcore::application::v1::ApplicationDeploymentDeclaration {
        application_deployment_id: id.to_owned(),
        application_deployment_name: "Worker app".to_owned(),
        placement: Some(placement.clone()),
        snapshot: Some(ResolvedApplicationDeploymentSnapshot {
            placement: Some(placement),
            platform: target.platform.clone(),
            ..Default::default()
        }),
        desired_state: if teardown {
            ApplicationDeploymentDesiredState::Teardown as i32
        } else {
            ApplicationDeploymentDesiredState::Present as i32
        },
        lifecycle_generation: 1,
        ..Default::default()
    }
}

#[test]
fn classification_reports_added_changed_removed_and_unchanged_targets() {
    let (_fixture, site) = worker_site();
    let committed = committed_targets(&site);
    let model = model_target(&site);
    let application = application_target(&site);

    let mut changed_model = model.clone();
    changed_model.display_name = "Changed model target".to_owned();
    let mut added = application.clone();
    added.execution_target_id = "node-worker-extra-target".to_owned();
    added.display_name = "Extra target".to_owned();
    // The replacement keeps the model target (changed), adds a new target, and drops the
    // application target (removed).
    let replacement = vec![changed_model, added];

    let classification = RescanClassification::classify(&committed, &replacement);

    assert_eq!(
        classification
            .added
            .iter()
            .map(|target| target.execution_target_id.as_str())
            .collect::<Vec<_>>(),
        ["node-worker-extra-target"]
    );
    assert_eq!(
        classification
            .changed
            .iter()
            .map(|target| target.execution_target_id.as_str())
            .collect::<Vec<_>>(),
        [model.execution_target_id.as_str()]
    );
    assert_eq!(
        classification
            .removed
            .iter()
            .map(|target| target.execution_target_id.as_str())
            .collect::<Vec<_>>(),
        [application.execution_target_id.as_str()]
    );
    assert!(classification.unchanged.is_empty());
}

#[test]
fn an_identical_replacement_is_a_noop() {
    let (_fixture, site) = worker_site();
    let committed = committed_targets(&site);
    let first = derive(&site, committed.clone(), None).expect("derived");
    let second = derive(&site, committed, None).expect("derived again");

    assert!(first.is_noop());
    assert!(second.is_noop());
    assert!(first.classification().is_unchanged());
    assert!(first.classification().added.is_empty());
    assert!(first.classification().changed.is_empty());
    assert!(first.classification().removed.is_empty());
    assert_eq!(first.targets(), second.targets());
    assert_eq!(first.observation(), second.observation());
    assert_eq!(
        first.observation_configuration_sha256(),
        second.observation_configuration_sha256()
    );
}

#[test]
fn a_changed_target_is_not_a_noop() {
    let (_fixture, site) = worker_site();
    let mut changed = committed_targets(&site);
    changed[0].display_name = "Changed".to_owned();
    let derived = derive(&site, changed, None).expect("derived");

    assert!(!derived.is_noop());
    assert_eq!(derived.classification().changed.len(), 1);
    assert_eq!(
        derived.observation_configuration_sha256(),
        NodeObservationConfigurationDigest::for_configuration(derived.observation())
            .expect("digest of the replacement's observation configuration")
            .as_str()
    );
}

#[test]
fn a_stale_base_is_refused() {
    let (_fixture, site) = worker_site();
    let base = rescan_base(&site, WORKER).expect("base");

    // The base matches the durable node: the replacement is produced.
    let derived = derive(&site, committed_targets(&site), Some(&base));
    assert!(derived.is_ok(), "{derived:?}");

    // The node's targets changed since the approval: the base is stale.
    let mut stale = site.clone();
    stale
        .execution_targets
        .retain(|target| target.site_node_id != WORKER);
    let mut targets = committed_targets(&site);
    targets[0].display_name = "Stale model target".to_owned();
    stale.execution_targets.extend(targets.iter().cloned());
    let error = derive(&stale, committed_targets(&stale), Some(&base));
    assert!(matches!(error, Err(RescanError::StaleBase)), "{error:?}");
}

#[test]
fn a_deployment_on_a_changed_target_blocks_the_whole_replacement() {
    let (_fixture, site) = worker_site();
    let model = model_target(&site);
    let mut guard_site = site.clone();
    guard_site.model_deployments.push(model_deployment(
        "deployment-present",
        WORKER,
        &model.execution_target_id,
        false,
    ));
    guard_site.model_deployments.push(model_deployment(
        "deployment-teardown",
        WORKER,
        &model.execution_target_id,
        true,
    ));

    let mut changed = committed_targets(&guard_site);
    changed[0].display_name = "Changed".to_owned();
    let error = derive(&guard_site, changed, None).expect_err("blocked");

    let RescanError::DeploymentGuard { impacts } = error else {
        panic!("expected a deployment guard refusal: {error:?}");
    };
    assert_eq!(
        impacts
            .iter()
            .map(|impact| (
                impact.deployment_id.as_str(),
                impact.tearing_down,
                impact.kind
            ))
            .collect::<Vec<_>>(),
        [
            ("deployment-present", false, DeploymentKind::Model),
            ("deployment-teardown", true, DeploymentKind::Model),
        ]
    );
    assert!(
        impacts
            .iter()
            .all(|impact| impact.execution_target_id == model.execution_target_id)
    );
}

#[test]
fn a_deployment_on_a_removed_target_blocks_the_replacement() {
    let (_fixture, site) = worker_site();
    let application = application_target(&site);
    let mut guard_site = site.clone();
    guard_site
        .application_deployments
        .push(application_deployment("app-present", &application, false));
    // A model deployment on the model target, which stays unchanged, does not block.
    guard_site.model_deployments.push(model_deployment(
        "model-on-unchanged",
        WORKER,
        &model_target(&guard_site).execution_target_id,
        false,
    ));

    let error = derive(&guard_site, vec![model_target(&guard_site)], None).expect_err("blocked");
    let RescanError::DeploymentGuard { impacts } = error else {
        panic!("expected a deployment guard refusal: {error:?}");
    };
    assert_eq!(
        impacts
            .iter()
            .map(|impact| (impact.deployment_id.as_str(), impact.kind))
            .collect::<Vec<_>>(),
        [("app-present", DeploymentKind::Application)]
    );

    // The model deployment alone does not block anything.
    let result = derive(&guard_site, committed_targets(&guard_site), None);
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn validation_rejection_leaves_the_site_unchanged() {
    let (_fixture, site) = worker_site();
    let before = site.clone();

    // A target that names another node is refused.
    let mut foreign = committed_targets(&site);
    foreign[0].site_node_id = "node-other".to_owned();
    let error = derive(&site, foreign, None);
    assert!(
        matches!(error, Err(RescanError::ForeignTarget { .. })),
        "{error:?}"
    );

    // A duplicate target is refused.
    let mut duplicate = committed_targets(&site);
    let clone = duplicate[0].clone();
    duplicate.push(clone);
    let error = derive(&site, duplicate, None);
    assert!(
        matches!(error, Err(RescanError::DuplicateTarget { .. })),
        "{error:?}"
    );

    // A node that is not declared is refused.
    let error = derive_replacement(&site, &rules(), "node-missing", vec![], None);
    assert!(
        matches!(error, Err(RescanError::NodeNotDeclared { .. })),
        "{error:?}"
    );

    // A replacement with an invalid target is refused as a whole site.
    let mut invalid = committed_targets(&site);
    invalid[0].display_name = String::new();
    let error = derive(&site, invalid, None);
    assert!(
        matches!(error, Err(RescanError::InvalidSite(_))),
        "{error:?}"
    );

    assert_eq!(
        site, before,
        "the site must be unchanged by every rejection"
    );
}

#[test]
fn the_observation_and_digest_change_with_the_targets() {
    let (_fixture, site) = worker_site();
    let base_observation = rescan_base(&site, WORKER).expect("base").observation;

    let mut changed = committed_targets(&site);
    changed[0].platform = Some(OciPlatform {
        operating_system: "linux".to_owned(),
        architecture: "arm64".to_owned(),
        variant: None,
    });
    let derived = derive(&site, changed, None).expect("derived");

    assert_ne!(
        derived.observation().execution_targets,
        base_observation.execution_targets,
        "the refreshed observation follows the replacement targets"
    );
    assert_ne!(
        derived.observation_configuration_sha256(),
        crate::node::observation_configuration::NodeObservationConfigurationDigest::for_configuration(
            &base_observation,
        )
        .expect("digest")
        .as_str()
    );
}

/// What the next replacement write does to the in-memory site.
#[derive(Clone, Copy, Debug, Default)]
enum WriteScript {
    /// The replacement is recorded.
    #[default]
    Record,

    /// The write fails; the site keeps what it held.
    Failed,

    /// The write ended without a known outcome; `landed` says whether the site holds the
    /// replacement anyway.
    Uncertain { landed: bool },
}

/// The site a re-scan reads and records into, held in memory so a test can move it between the
/// approval and the commit, and read what the commit left behind.
struct RecordingSite {
    site: Mutex<Site>,
    /// Certificate pin the site trust holds for the worker.
    pin: Mutex<Option<CertificateFingerprint>>,
    /// Whether reading the pin fails, as an unreadable site trust does.
    pin_unreadable: Mutex<bool>,
    /// One entry per recorded replacement: the target ids it installed for the node.
    recorded: Mutex<Vec<Vec<String>>>,
    write: Mutex<WriteScript>,
    /// Holds the next replacement write before it takes the site lock, when a test set one.
    gate: Mutex<Option<HeldWrite>>,
}

impl RecordingSite {
    fn new(site: Site, pin: CertificateFingerprint) -> Self {
        Self {
            site: Mutex::new(site),
            pin: Mutex::new(Some(pin)),
            pin_unreadable: Mutex::new(false),
            recorded: Mutex::new(Vec::new()),
            write: Mutex::new(WriteScript::Record),
            gate: Mutex::new(None),
        }
    }

    /// Replaces what this site declares, keeping every other node's declaration.
    fn replace_site(&self, site: Site) {
        *self.site.lock().expect("site lock") = site;
    }

    /// Sets what the next replacement write does.
    fn set_write(&self, script: WriteScript) {
        *self.write.lock().expect("write lock") = script;
    }

    /// Holds the next replacement write before it takes the site lock until the returned gate
    /// releases it, so a test can act while the commit is under way.
    fn hold_next_write(&self) -> WriteGate {
        let reached = Arc::new(Notify::new());
        let (release, released) = mpsc::channel();
        *self.gate.lock().expect("gate lock") = Some(HeldWrite {
            reached: Arc::clone(&reached),
            released,
        });
        WriteGate { reached, release }
    }

    /// Withholds the worker's certificate pin, as removing the node from the site's trust does.
    fn withdraw_pin(&self) {
        *self.pin.lock().expect("pin lock") = None;
    }

    /// Makes every later read of the worker's pin fail, as an unreadable site trust does.
    fn break_pin_reads(&self) {
        *self.pin_unreadable.lock().expect("pin lock") = true;
    }

    /// Returns the target ids recorded per replacement, in the order they were written.
    fn recorded(&self) -> Vec<Vec<String>> {
        self.recorded.lock().expect("recorded lock").clone()
    }

    /// Returns the ids of the targets this site declares for `node_id`.
    fn target_ids(&self, node_id: &str) -> Vec<String> {
        self.site
            .lock()
            .expect("site lock")
            .execution_targets
            .iter()
            .filter(|target| target.site_node_id == node_id)
            .map(|target| target.execution_target_id.clone())
            .collect()
    }

    fn write_script(&self) -> WriteScript {
        *self.write.lock().expect("write lock")
    }
}

impl RescanSiteWriter for RecordingSite {
    fn declaration_rules(&self) -> SiteDeclarationRules {
        crate::test_support::site_declaration_rules()
    }

    fn site(&self) -> Result<Site, RescanCommitError> {
        Ok(self.site.lock().expect("site lock").clone())
    }

    fn node_pin(
        &self,
        _node_id: &str,
    ) -> Result<Option<CertificateFingerprint>, RescanCommitError> {
        if *self.pin_unreadable.lock().expect("pin lock") {
            return Err(RescanCommitError::Failed(anyhow::anyhow!(
                "the site trust could not be read"
            )));
        }
        Ok(self.pin.lock().expect("pin lock").clone())
    }

    fn commit_replacement(
        &self,
        base: &RescanBase,
        replacement: &RescanReplacement,
    ) -> Result<(), RescanCommitError> {
        if let Some(gate) = self.gate.lock().expect("gate lock").take() {
            gate.hold();
        }
        let script = self.write_script();
        let mut site = self.site.lock().expect("site lock");
        // The same check the live site runs under its lock, on a copy the write then keeps or drops.
        let mut candidate = site.clone();
        replace_targets(
            &mut MembershipSiteTransaction {
                nodes: &mut candidate.nodes,
                execution_targets: &mut candidate.execution_targets,
                deployments: &candidate.model_deployments,
                applications: &candidate.application_deployments,
            },
            base,
            replacement,
            ReplacementRole::Worker,
        )
        .map_err(|error| RescanCommitError::Rejected(anyhow::Error::new(error)))?;
        let failure = match script {
            WriteScript::Failed => Some(RescanCommitError::Failed(anyhow::anyhow!(
                "the site file could not be written"
            ))),
            WriteScript::Uncertain { landed: false } => Some(RescanCommitError::OutcomeUncertain(
                anyhow::anyhow!("the write ended without a known outcome"),
            )),
            WriteScript::Record | WriteScript::Uncertain { landed: true } => None,
        };
        if failure.is_none() {
            *site = candidate;
        }
        drop(site);
        if let Some(failure) = failure {
            return Err(failure);
        }
        self.recorded.lock().expect("recorded lock").push(
            replacement
                .targets()
                .iter()
                .map(|target| target.execution_target_id.clone())
                .collect(),
        );
        Ok(())
    }
}

/// The test's side of a held replacement write: waits for the write to reach the gate, then lets
/// it go on.
struct WriteGate {
    reached: Arc<Notify>,
    release: mpsc::Sender<()>,
}

impl WriteGate {
    /// Waits until the held write reached the gate.
    async fn reached(&self) {
        tokio::time::timeout(GATE_DEADLINE, self.reached.notified())
            .await
            .expect("the replacement write never reached its gate");
    }

    /// Lets the held write go on.
    fn release(&self) {
        self.release.send(()).expect("the held write is waiting");
    }
}

/// The write's side of a held replacement write.
struct HeldWrite {
    reached: Arc<Notify>,
    released: mpsc::Receiver<()>,
}

impl HeldWrite {
    /// Reports the write reached the gate and blocks until the test releases it.
    fn hold(self) {
        self.reached.notify_one();
        self.released
            .recv_timeout(GATE_DEADLINE)
            .expect("the test never released the held write");
    }
}

/// How long either side of a held write waits for the other before the test fails.
const GATE_DEADLINE: Duration = Duration::from_secs(30);

/// Declares a model deployment placed on `target_id`, so the deployment guard refuses replacing or
/// removing that target.
fn declare_model_deployment(site: &mut Site, id: &str, target_id: &str) {
    site.model_deployments.push(ModelDeploymentDeclaration {
        model_deployment_id: id.to_owned(),
        model_deployment_name: "Worker model".to_owned(),
        placement: Some(ExactPlacement {
            site_node_id: WORKER.to_owned(),
            execution_target_id: target_id.to_owned(),
        }),
        requested_parallel_shape: dotcore_proto::dotcore::catalog::v1::ModelParallelShape::One
            as i32,
        snapshot: Some(dotcore_domain::test_support::model::local_model_snapshot(
            "fixture-model",
        )),
        desired_state: ModelDeploymentDesiredState::Present as i32,
        ..Default::default()
    });
}

/// The leaf certificate a test treats as the node's, and its fingerprint, for the pin checks. The
/// handshake compares these bytes; it never parses them.
fn node_certificate() -> (Vec<u8>, CertificateFingerprint) {
    let der = vec![0x30, 0x82, 0x01, 0x02, 0x03];
    let fingerprint = CertificateFingerprint::for_certificate(&der);
    (der, fingerprint)
}

/// The address a test connection claims to come from.
fn peer_address() -> std::net::SocketAddr {
    "127.0.0.1:50000".parse().expect("loopback peer address")
}
