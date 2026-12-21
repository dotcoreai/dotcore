//! Exercises requested friend verification on the owner's existing health worker.
//!
//! Frozen time makes scheduled retries, early cooldowns and refresh deadlines independent.
//! Each assertion checks what the owner publishes and how many probes reach the sharing site.

use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use super::*;
use crate::model::owner::FriendRefresh;

const DEADLINE: Duration = Duration::from_secs(5);

#[tokio::test]
async fn a_requested_refresh_recovers_during_maximum_backoff() {
    let verification = Arc::new(ScriptedVerificationHttp::new([
        Ok(listing("ready")),
        Ok(listing("ready")),
        Ok(listing("ready")),
    ]));
    let fixture = Fixture::new(verification.clone());
    fixture.pass().await;
    fixture.reach_maximum_backoff().await;
    assert_eq!(verification.requests().len(), 1);
    assert!(!fixture.ready());
    assert_eq!(
        fixture.candidate().await,
        Some(fixture.friend.lifecycle_generation)
    );

    fixture.tunnel.set(FRIEND_ADDRESS, connected_tunnel());
    let now = fixture.clock.now();
    drop(fixture.request().await);
    let waiter = fixture.request().await;
    fixture.owner.start_observer();
    within(waiter).await;

    assert!(fixture.ready());
    assert_eq!(fixture.clock.now(), now, "no scheduled retry became due");
    assert_eq!(
        verification.requests().len(),
        3,
        "exactly two successes after loss of readiness"
    );
    assert_eq!(
        fixture.tunnel.refresh_count(),
        1,
        "confirmation does not nudge the tunnel again"
    );
    assert_eq!(fixture.candidate().await, None);
}

#[tokio::test]
async fn repeated_offline_requests_share_one_probe_without_postponing_the_periodic_retry() {
    let verification = Arc::new(ScriptedVerificationHttp::new([Ok(listing("ready"))]));
    let fixture = Fixture::new(verification.clone());
    fixture.pass().await;
    fixture.reach_maximum_backoff().await;
    let next_periodic = fixture.next_periodic().await;

    let mut waiters = Vec::new();
    for _ in 0..12 {
        waiters.push(fixture.request().await);
    }
    fixture.pass().await;
    for waiter in waiters {
        within(waiter).await;
    }
    for _ in 0..12 {
        assert!(fixture.try_request().await.is_none());
    }
    assert_eq!(fixture.tunnel.refresh_count(), 1);
    assert_eq!(fixture.next_periodic().await, next_periodic);
    assert_eq!(
        recorded(&fixture.current)
            .2
            .expect("sharing state")
            .connection(),
        SharingSiteConnection::Offline
    );

    fixture
        .clock
        .advance(Timing::test().model.friend_refresh_cooldown);
    drop(fixture.request().await);
    fixture.pass().await;
    assert_eq!(fixture.tunnel.refresh_count(), 2);
    assert_eq!(
        verification.requests().len(),
        1,
        "offline tunnels send no discovery requests"
    );
    assert_eq!(
        fixture.next_periodic().await + Timing::test().model.friend_refresh_cooldown,
        next_periodic
    );
    assert!(!fixture.ready());
}

#[tokio::test]
async fn overload_preserves_retry_after_and_never_nudges_or_probes_early() {
    for status in [429, 503] {
        let retry_after = Timing::test().model.upstream_retry.max * 3;
        let verification = Arc::new(ScriptedVerificationHttp::new([
            Ok(listing("ready")),
            Ok(VerificationObservation {
                status,
                minimum_retry: Some(retry_after),
                body: Vec::new(),
            }),
            Err(VerificationTransportError::Network),
        ]));
        let fixture = Fixture::new(verification.clone());
        fixture.pass().await;
        fixture.reach_maximum_backoff().await;
        fixture.tunnel.set(FRIEND_ADDRESS, connected_tunnel());
        let first = fixture.request().await;
        fixture.pass().await;
        within(first).await;
        assert_eq!(fixture.next_periodic().await, retry_after);
        assert_eq!(
            recorded(&fixture.current)
                .2
                .expect("sharing state")
                .connection(),
            SharingSiteConnection::Offline
        );

        let margin = Duration::from_millis(1);
        fixture.clock.advance(retry_after - margin);
        for _ in 0..12 {
            assert_eq!(fixture.candidate().await, None);
            assert!(fixture.try_request().await.is_none());
        }
        fixture.pass().await;
        assert_eq!(verification.requests().len(), 2);
        assert_eq!(fixture.tunnel.refresh_count(), 1);

        fixture.clock.advance(margin);
        fixture.pass().await;
        assert_eq!(
            verification.requests().len(),
            3,
            "the scheduled check still runs"
        );
        assert_eq!(
            fixture.tunnel.refresh_count(),
            1,
            "a periodic check never nudges"
        );
        assert!(
            fixture.candidate().await.is_some(),
            "a new transport failure is eligible again"
        );
    }
}

#[tokio::test]
async fn a_requested_refresh_joins_a_scheduled_probe_and_shares_its_confirmation_budget() {
    for complete_confirmation in [true, false] {
        let (fixture, mut answers) = Fixture::gated();
        fixture.prime(&mut answers).await;
        fixture.reach_maximum_backoff().await;
        fixture.tunnel.set(FRIEND_ADDRESS, connected_tunnel());
        fixture.clock.advance(fixture.next_periodic().await);
        let pass = fixture.spawn_pass();
        let scheduled = within(answers.recv())
            .await
            .expect("scheduled probe started");
        let mut waiter = fixture.request().await;
        let other = fixture.request().await;
        let half_budget = Timing::test().model.friend_refresh_timeout / 2;
        fixture.clock.advance(half_budget);
        assert!(scheduled.send(Ok(listing("ready"))).is_ok());
        let confirmation = within(answers.recv())
            .await
            .expect("confirming probe started");
        assert!(!fixture.ready());
        assert!(futures_util::poll!(&mut waiter).is_pending());

        if complete_confirmation {
            assert!(confirmation.send(Ok(listing("ready"))).is_ok());
        } else {
            fixture.clock.advance(half_budget);
        }
        within(pass).await.expect("health pass completed");
        within(waiter).await;
        within(other).await;
        assert_eq!(fixture.ready(), complete_confirmation);
        assert_eq!(
            fixture.tunnel.refresh_count(),
            0,
            "the existing periodic check was sufficient to verify reachability"
        );
        assert!(
            answers.try_recv().is_err(),
            "only the periodic check and one confirmation ran"
        );
    }
}

#[tokio::test]
async fn stale_or_deleted_generations_cannot_publish_an_early_probe() {
    for remove in [false, true] {
        let (fixture, mut answers) = Fixture::gated();
        fixture.prime(&mut answers).await;
        fixture.reach_maximum_backoff().await;
        fixture.tunnel.set(FRIEND_ADDRESS, connected_tunnel());
        let waiter = fixture.request().await;
        let pass = fixture.spawn_pass();
        let reply = within(answers.recv()).await.expect("early probe started");
        {
            let mut desired = fixture.desired.state.lock().expect("declarations");
            if remove {
                desired.model_deployments.clear();
            } else {
                desired.model_deployments[0].lifecycle_generation += 1;
            }
        }
        assert!(fixture.try_request().await.is_none());
        assert!(reply.send(Ok(listing("ready"))).is_ok());
        within(pass).await.expect("health pass completed");
        within(waiter).await;
        assert!(!fixture.ready());
        assert!(
            answers.try_recv().is_err(),
            "an obsolete success never triggers confirmation"
        );
        let records = fixture
            .current
            .snapshot()
            .expect("current state")
            .model_deployments;
        if remove {
            assert!(records.is_empty());
        } else {
            assert_eq!(
                records[0].reconciled_lifecycle_generation,
                Some(fixture.friend.lifecycle_generation)
            );
            assert_eq!(
                recorded(&fixture.current).0,
                ModelDeploymentStatus::Unavailable
            );
        }
    }
}

#[tokio::test]
async fn an_early_check_is_not_blocked_by_an_unrelated_scheduled_probe() {
    let (fixture, mut answers) = Fixture::gated();
    fixture.prime(&mut answers).await;
    fixture.reach_maximum_backoff().await;
    let provider_deployment = upstream_desired_deployment();
    let provider_id = provider_deployment.model_deployment_id.clone();
    fixture
        .desired
        .state
        .lock()
        .expect("declarations")
        .model_deployments
        .push(provider_deployment);
    let pass = fixture.spawn_pass();
    let provider = within(answers.recv())
        .await
        .expect("provider's scheduled probe started");
    assert!(
        fixture
            .owner
            .friend_refresh_candidate(&provider_id)
            .await
            .is_none()
    );

    fixture.tunnel.set(FRIEND_ADDRESS, connected_tunnel());
    let waiter = fixture.request().await;
    for _ in 0..2 {
        let friend = within(answers.recv())
            .await
            .expect("friend probe bypassed the waiting provider");
        assert!(friend.send(Ok(listing("ready"))).is_ok());
    }
    within(waiter).await;
    assert!(fixture.ready());
    assert_eq!(fixture.tunnel.refresh_count(), 1);
    assert!(provider.send(Ok(listing("ready"))).is_ok());
    within(pass).await.expect("health pass completed");
    assert!(answers.try_recv().is_err());
}

#[tokio::test]
async fn an_early_revocation_is_sticky_even_after_the_receiving_owner_restarts() {
    let verification = Arc::new(ScriptedVerificationHttp::new([
        Ok(listing("ready")),
        Ok(VerificationObservation {
            status: 401,
            minimum_retry: None,
            body: Vec::new(),
        }),
    ]));
    let fixture = Fixture::new(verification.clone());
    fixture.pass().await;
    fixture.reach_maximum_backoff().await;
    fixture.tunnel.set(FRIEND_ADDRESS, connected_tunnel());
    let waiter = fixture.request().await;
    fixture.pass().await;
    within(waiter).await;
    assert_eq!(
        recorded(&fixture.current)
            .2
            .expect("sharing state")
            .connection(),
        SharingSiteConnection::Revoked
    );

    let restarted = fixture.restart(verification.clone());
    restarted
        .clock
        .advance(Timing::test().model.friend_retry_max * 2);
    restarted.pass().await;
    assert_eq!(restarted.candidate().await, None);
    assert!(restarted.try_request().await.is_none());
    assert!(!restarted.ready());
    assert_eq!(verification.requests().len(), 2);
    assert_eq!(restarted.tunnel.refresh_count(), 1);
}

struct Fixture {
    owner: InferenceController,
    desired: TestDesired,
    current: TestCurrent,
    friend: ModelDeploymentDeclaration,
    clock: Arc<VirtualClock>,
    tunnel: FakeTunnelReach,
}

impl Fixture {
    fn new(verification: Arc<dyn VerificationHttp>) -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let friend = friend_desired_deployment();
        desired
            .state
            .lock()
            .expect("declarations")
            .model_deployments
            .push(friend.clone());
        let current = TestCurrent::new(calls);
        let clock = Arc::new(VirtualClock::starting_at(SystemTime::UNIX_EPOCH));
        let tunnel = FakeTunnelReach::default();
        tunnel.set(FRIEND_ADDRESS, connected_tunnel());
        let owner = Self::owner(&desired, &current, &clock, &tunnel, verification);
        Self {
            owner,
            desired,
            current,
            friend,
            clock,
            tunnel,
        }
    }

    fn gated() -> (Self, mpsc::UnboundedReceiver<Answer>) {
        let (started, answers) = mpsc::unbounded_channel();
        (Self::new(Arc::new(GatedVerification { started })), answers)
    }

    fn restart(mut self, verification: Arc<dyn VerificationHttp>) -> Self {
        self.owner = Self::owner(
            &self.desired,
            &self.current,
            &self.clock,
            &self.tunnel,
            verification,
        );
        self
    }

    async fn prime(&self, answers: &mut mpsc::UnboundedReceiver<Answer>) {
        let pass = self.spawn_pass();
        let reply = within(answers.recv()).await.expect("initial probe started");
        assert!(reply.send(Ok(listing("ready"))).is_ok());
        within(pass).await.expect("health pass completed");
        assert!(self.ready());
    }

    async fn reach_maximum_backoff(&self) {
        self.tunnel.set(FRIEND_ADDRESS, FakeTunnel::Offline);
        let timing = Timing::test().model;
        for _ in 0..4 {
            self.clock.advance(self.next_periodic().await);
            self.pass().await;
        }
        assert_eq!(self.next_periodic().await, timing.friend_retry_max);
        assert!(!self.ready());
    }

    async fn next_periodic(&self) -> Duration {
        self.owner
            .inner
            .upstream
            .next_upstream_probe_delay()
            .await
            .expect("scheduled probe")
    }

    async fn pass(&self) {
        self.owner
            .inner
            .upstream
            .reconcile()
            .await
            .expect("health pass completed");
    }

    fn spawn_pass(&self) -> JoinHandle<()> {
        let upstream = self.owner.inner.upstream.clone();
        tokio::spawn(async move { upstream.reconcile().await.expect("health pass completed") })
    }

    async fn candidate(&self) -> Option<u64> {
        self.owner
            .friend_refresh_candidate(&self.friend.model_deployment_id)
            .await
    }

    async fn try_request(&self) -> Option<FriendRefresh> {
        self.owner
            .request_friend_refresh(
                &self.friend.model_deployment_id,
                self.friend.lifecycle_generation,
            )
            .await
    }

    async fn request(&self) -> FriendRefresh {
        self.try_request().await.expect("friend refresh accepted")
    }

    fn ready(&self) -> bool {
        !self.owner.serving_targets().snapshot().targets.is_empty()
    }

    fn owner(
        desired: &TestDesired,
        current: &TestCurrent,
        clock: &Arc<VirtualClock>,
        tunnel: &FakeTunnelReach,
        verification: Arc<dyn VerificationHttp>,
    ) -> InferenceController {
        InferenceController::new_with_upstream(
            desired.clone(),
            current.clone(),
            verification,
            UpstreamReach::new(Arc::new(tunnel.clone())),
            clock.clone(),
        )
        .expect("model owner")
    }
}

type Observation = Result<VerificationObservation, VerificationTransportError>;
type Answer = oneshot::Sender<Observation>;

struct GatedVerification {
    started: mpsc::UnboundedSender<Answer>,
}

impl VerificationHttp for GatedVerification {
    fn verify(
        &self,
        _: VerificationRequest,
        cancellation: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Observation> + Send + '_>> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            self.started
                .send(reply)
                .expect("test observes probe starts");
            tokio::select! {
                _ = cancellation.cancelled() => Err(VerificationTransportError::Cancelled),
                answer = answer => answer.expect("test answers the probe"),
            }
        })
    }
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    dotcore_domain::real_time::bound(DEADLINE, future)
        .await
        .expect("test operation completed")
}
