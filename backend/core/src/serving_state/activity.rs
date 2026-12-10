//! Request activity of each ready model deployment, and the closes that keep requests away from a
//! deployment the model scheduler is about to pause.
//!
//! The router counts each request against the deployment serving it, from admission until its
//! response ends, and records when the last one finished and since when the deployment has been
//! ready. The scheduler closes a deployment to new requests for an idle pause or a swap, and only
//! the one that closed it reopens it. Admission skips a closed deployment under the same lock as
//! the close, so no request is admitted between a close and the pause it guards. Requests already
//! admitted finish, and the scheduler is notified once a closed deployment has none left.
//! Everything is kept in memory; after a restart, activity starts over.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard},
};

use dotcore_domain::{clock::Clock, deployment::ModelDeploymentId};
use tokio::{sync::Notify, time::Instant};

use super::ServingTargetsSource;

/// Shared per-deployment request activity and closes; clones share the same state.
///
/// The router records activity through admission, and the model scheduler reads it, closes and
/// reopens deployments, and waits for closed ones to drain, so neither depends on the other.
#[derive(Clone)]
pub(crate) struct ActivityTracker {
    inner: Arc<TrackerState>,
}

/// What the tracker knows about one deployment at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeploymentActivity {
    /// Requests admitted to the deployment whose response has not ended.
    pub(crate) in_flight: usize,

    /// When the last request served by the deployment ended.
    pub(crate) last_finished: Option<Instant>,

    /// When the deployment's serving target appeared; none while it has none.
    pub(crate) ready_since: Option<Instant>,

    /// Who closed the deployment to new requests; it admits none while any close holds.
    pub(crate) closed_by: BTreeSet<CloseOwner>,
}

impl DeploymentActivity {
    /// Whether any close keeps new requests from being admitted to the deployment.
    pub(crate) fn is_closed(&self) -> bool {
        !self.closed_by.is_empty()
    }

    /// Whether the tracker keeps the deployment: it is ready, has requests in flight or a close
    /// that outlives its serving target. Others read as unknown.
    fn is_kept(&self) -> bool {
        self.ready_since.is_some() || self.in_flight > 0 || self.is_closed()
    }
}

/// Who closed a deployment to new requests, ahead of a pause; only the same owner reopens it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CloseOwner {
    /// An idle pause, which closes a deployment only once nothing is in flight. Its close ends
    /// when the deployment's serving target disappears, since nothing can be admitted then.
    IdlePause,

    /// A swap, which closes a deployment whatever is in flight and waits for it to drain. Its
    /// close outlives the serving target, until the swap reopens the deployment.
    Swap,
}

/// Why a deployment could not be closed.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CloseRefusal {
    #[error("the model deployment has requests in flight")]
    InFlight,

    #[error("the model deployment is not ready")]
    NotReady,

    #[error("the model deployment is already closed to new requests")]
    Closed,
}

impl ActivityTracker {
    /// Creates an empty tracker that timestamps activity on `clock`.
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(TrackerState {
                clock,
                deployments: Mutex::new(HashMap::new()),
                readiness: Mutex::new(()),
                drained: Notify::new(),
            }),
        }
    }

    /// Records readiness from `source` from now on: a deployment is ready from when its serving
    /// target appears until it disappears.
    pub(crate) fn follow_serving_targets(&self, source: &ServingTargetsSource) {
        let tracker = self.clone();
        let observed = source.clone();
        source.register_change_observer(Arc::new(move || tracker.observe_readiness(&observed)));
        self.observe_readiness(source);
    }

    /// Returns what the tracker knows about `deployment_id`; an unknown deployment has nothing
    /// in flight and is not ready.
    pub(crate) fn activity(&self, deployment_id: &ModelDeploymentId) -> DeploymentActivity {
        self.deployments()
            .get(deployment_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Closes a ready deployment to new requests on behalf of `owner`, until that owner reopens
    /// it. Requests already admitted go on and finish.
    ///
    /// An idle pause closes only an open deployment with nothing in flight, checked in the same
    /// step, so its pause never cuts off an admitted request. A swap closes it whatever is in
    /// flight, then waits for it to drain.
    pub(crate) fn close(
        &self,
        deployment_id: &ModelDeploymentId,
        owner: CloseOwner,
    ) -> Result<(), CloseRefusal> {
        let mut deployments = self.deployments();
        let activity = deployments
            .get_mut(deployment_id)
            .filter(|activity| activity.ready_since.is_some())
            .ok_or(CloseRefusal::NotReady)?;
        if owner == CloseOwner::IdlePause {
            if activity.is_closed() {
                return Err(CloseRefusal::Closed);
            }
            if activity.in_flight > 0 {
                return Err(CloseRefusal::InFlight);
            }
        }
        activity.closed_by.insert(owner);
        Ok(())
    }

    /// Ends `owner`'s close of `deployment_id`; a close by another owner stays in place.
    pub(crate) fn reopen(&self, deployment_id: &ModelDeploymentId, owner: CloseOwner) {
        let mut deployments = self.deployments();
        let Some(activity) = deployments.get_mut(deployment_id) else {
            return;
        };
        activity.closed_by.remove(&owner);
        if !activity.is_kept() {
            deployments.remove(deployment_id);
        }
    }

    /// Waits until a closed deployment's last request in flight ends, then returns; which one
    /// drained is read from each deployment's activity.
    ///
    /// Meant for one waiter, the scheduler's decision loop: a notification while nothing waits
    /// is kept for the next wait, and several merge into one.
    pub(crate) async fn drained(&self) {
        self.inner.drained.notified().await;
    }

    /// Starts admitting one request: holds the tracker lock until the request is claimed or the
    /// admission ends, so no close can be set in between.
    ///
    /// Lock order: callers take it while holding the serving-targets lock, never the reverse.
    pub(crate) fn admission(&self) -> ActivityAdmission<'_> {
        ActivityAdmission {
            tracker: self,
            deployments: self.deployments(),
        }
    }

    /// Sets readiness from the current serving targets. Observations run one at a time, so a
    /// later snapshot is never overwritten by an earlier one.
    fn observe_readiness(&self, source: &ServingTargetsSource) {
        let _observation = self
            .inner
            .readiness
            .lock()
            .unwrap_or_else(|value| value.into_inner());
        let ready = source
            .snapshot()
            .targets
            .iter()
            .map(|target| target.deployment_id().clone())
            .collect::<BTreeSet<_>>();
        let now = self.inner.clock.now();
        let mut deployments = self.deployments();
        for deployment_id in &ready {
            deployments
                .entry(deployment_id.clone())
                .or_default()
                .ready_since
                .get_or_insert(now);
        }
        for (deployment_id, activity) in deployments.iter_mut() {
            if !ready.contains(deployment_id) {
                // Nothing can be admitted without a serving target, so an idle pause's close
                // has done its job. A swap keeps its own until the swap is over.
                activity.ready_since = None;
                activity.closed_by.remove(&CloseOwner::IdlePause);
            }
        }
        deployments.retain(|_, activity| activity.is_kept());
    }

    /// Ends one request served by `deployment_id`, and notifies a drain when it was the last
    /// one in flight on a closed deployment.
    fn finish(&self, deployment_id: &ModelDeploymentId) {
        let now = self.inner.clock.now();
        let mut deployments = self.deployments();
        let Some(activity) = deployments.get_mut(deployment_id) else {
            return;
        };
        activity.in_flight = activity.in_flight.saturating_sub(1);
        activity.last_finished = Some(now);
        if activity.in_flight == 0 && activity.is_closed() {
            self.inner.drained.notify_one();
        }
        if !activity.is_kept() {
            deployments.remove(deployment_id);
        }
    }

    fn deployments(&self) -> MutexGuard<'_, HashMap<ModelDeploymentId, DeploymentActivity>> {
        self.inner
            .deployments
            .lock()
            .unwrap_or_else(|value| value.into_inner())
    }

    /// Counts one request in flight on `deployment_id`, as admission does, until it drops.
    #[cfg(test)]
    pub(crate) fn claim_for_test(&self, deployment_id: &ModelDeploymentId) -> ActivityClaim {
        self.admission().claim(deployment_id)
    }
}

/// One admission in progress, holding the tracker lock: it answers which deployments may be
/// admitted and claims the selected one.
pub(crate) struct ActivityAdmission<'a> {
    tracker: &'a ActivityTracker,
    deployments: MutexGuard<'a, HashMap<ModelDeploymentId, DeploymentActivity>>,
}

impl ActivityAdmission<'_> {
    /// Whether a request may be admitted to `deployment_id`: it is not closed.
    pub(crate) fn admits(&self, deployment_id: &ModelDeploymentId) -> bool {
        self.deployments
            .get(deployment_id)
            .is_none_or(|activity| !activity.is_closed())
    }

    /// Counts one request in flight on `deployment_id` and ends the admission.
    pub(crate) fn claim(mut self, deployment_id: &ModelDeploymentId) -> ActivityClaim {
        self.deployments
            .entry(deployment_id.clone())
            .or_default()
            .in_flight += 1;
        ActivityClaim {
            tracker: self.tracker.clone(),
            deployment_id: deployment_id.clone(),
        }
    }
}

/// One request counted in flight on one deployment; dropping it ends the request there.
pub(crate) struct ActivityClaim {
    tracker: ActivityTracker,
    deployment_id: ModelDeploymentId,
}

impl Drop for ActivityClaim {
    fn drop(&mut self) {
        self.tracker.finish(&self.deployment_id);
    }
}

struct TrackerState {
    clock: Arc<dyn Clock>,
    deployments: Mutex<HashMap<ModelDeploymentId, DeploymentActivity>>,

    /// Serializes readiness observations, each reading the serving targets then applying them.
    readiness: Mutex<()>,

    /// Notified when a closed deployment's last request in flight ends.
    drained: Notify,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dotcore_domain::clock::VirtualClock;
    use futures_util::FutureExt;

    use super::*;
    use crate::serving_state::deployment_id_for_test;
    use crate::serving_state::{ServingTarget, ServingTargetsPublisher, upstream_target_for_test};

    #[test]
    fn readiness_starts_when_a_serving_target_appears_and_ends_when_it_disappears() {
        let fixture = Fixture::new();
        let started = fixture.clock.now();
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .ready_since,
            None
        );

        fixture.publish(&["model-a"]);
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .ready_since,
            Some(started)
        );

        fixture.clock.advance(Duration::from_secs(5));
        fixture.publish(&["model-a", "model-b"]);
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .ready_since,
            Some(started)
        );
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-b"))
                .ready_since,
            Some(started + Duration::from_secs(5))
        );

        fixture.publish(&["model-b"]);
        assert_eq!(
            fixture.tracker.activity(&deployment_id_for_test("model-a")),
            DeploymentActivity::default()
        );
        fixture.clock.advance(Duration::from_secs(5));
        fixture.publish(&["model-a", "model-b"]);
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .ready_since,
            Some(started + Duration::from_secs(10))
        );
    }

    #[test]
    fn a_tracker_following_published_targets_starts_ready_at_once() {
        let clock = Arc::new(VirtualClock::starting_at(std::time::UNIX_EPOCH));
        let (publisher, source) = ServingTargetsPublisher::new();
        publisher.publish(vec![ServingTarget::Upstream(upstream_target_for_test(
            "model-a",
        ))]);

        let tracker = ActivityTracker::new(clock.clone());
        tracker.follow_serving_targets(&source);

        assert_eq!(
            tracker
                .activity(&deployment_id_for_test("model-a"))
                .ready_since,
            Some(clock.now())
        );
    }

    #[test]
    fn an_idle_pause_closes_only_a_ready_open_deployment_with_nothing_in_flight() {
        let fixture = Fixture::new();
        assert_eq!(
            fixture
                .tracker
                .close(&deployment_id_for_test("model-a"), CloseOwner::IdlePause),
            Err(CloseRefusal::NotReady)
        );
        fixture.publish(&["model-a"]);

        let claim = fixture
            .tracker
            .claim_for_test(&deployment_id_for_test("model-a"));
        assert_eq!(
            fixture
                .tracker
                .close(&deployment_id_for_test("model-a"), CloseOwner::IdlePause),
            Err(CloseRefusal::InFlight)
        );
        assert!(
            !fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .is_closed()
        );
        drop(claim);

        fixture
            .tracker
            .close(&deployment_id_for_test("model-a"), CloseOwner::Swap)
            .expect("swap close");
        assert_eq!(
            fixture
                .tracker
                .close(&deployment_id_for_test("model-a"), CloseOwner::IdlePause),
            Err(CloseRefusal::Closed)
        );
        fixture
            .tracker
            .reopen(&deployment_id_for_test("model-a"), CloseOwner::Swap);

        assert_eq!(
            fixture
                .tracker
                .close(&deployment_id_for_test("model-a"), CloseOwner::IdlePause),
            Ok(())
        );
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .closed_by,
            BTreeSet::from([CloseOwner::IdlePause])
        );
    }

    #[test]
    fn admission_skips_a_closed_deployment_until_its_owner_reopens_it() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a", "model-b"]);
        fixture
            .tracker
            .close(&deployment_id_for_test("model-a"), CloseOwner::IdlePause)
            .expect("idle close");

        let admission = fixture.tracker.admission();
        assert!(!admission.admits(&deployment_id_for_test("model-a")));
        assert!(admission.admits(&deployment_id_for_test("model-b")));
        drop(admission);

        fixture
            .tracker
            .reopen(&deployment_id_for_test("model-a"), CloseOwner::Swap);
        assert!(
            !fixture
                .tracker
                .admission()
                .admits(&deployment_id_for_test("model-a"))
        );
        fixture
            .tracker
            .reopen(&deployment_id_for_test("model-a"), CloseOwner::IdlePause);
        assert!(
            fixture
                .tracker
                .admission()
                .admits(&deployment_id_for_test("model-a"))
        );
        assert!(
            !fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .is_closed()
        );
    }

    #[test]
    fn a_withdrawn_serving_target_ends_an_idle_close() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a"]);
        fixture
            .tracker
            .close(&deployment_id_for_test("model-a"), CloseOwner::IdlePause)
            .expect("idle close");

        fixture.publish(&[]);
        assert_eq!(
            fixture.tracker.activity(&deployment_id_for_test("model-a")),
            DeploymentActivity::default()
        );
        fixture.publish(&["model-a"]);

        assert!(
            fixture
                .tracker
                .admission()
                .admits(&deployment_id_for_test("model-a"))
        );
        assert!(
            !fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .is_closed()
        );
    }

    #[test]
    fn a_swap_closes_a_busy_deployment_whose_admitted_request_finishes() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a"]);
        let started = fixture.clock.now();
        let claim = fixture
            .tracker
            .claim_for_test(&deployment_id_for_test("model-a"));

        fixture
            .tracker
            .close(&deployment_id_for_test("model-a"), CloseOwner::Swap)
            .expect("swap close");
        assert!(
            !fixture
                .tracker
                .admission()
                .admits(&deployment_id_for_test("model-a"))
        );
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .in_flight,
            1
        );
        fixture.clock.advance(Duration::from_secs(2));
        drop(claim);

        assert_eq!(
            fixture.tracker.activity(&deployment_id_for_test("model-a")),
            DeploymentActivity {
                in_flight: 0,
                last_finished: Some(started + Duration::from_secs(2)),
                ready_since: Some(started),
                closed_by: BTreeSet::from([CloseOwner::Swap]),
            }
        );
    }

    #[test]
    fn the_drain_is_notified_once_a_closed_deployment_has_nothing_in_flight() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a", "model-b"]);
        let first = fixture
            .tracker
            .claim_for_test(&deployment_id_for_test("model-a"));
        let second = fixture
            .tracker
            .claim_for_test(&deployment_id_for_test("model-a"));
        let open = fixture
            .tracker
            .claim_for_test(&deployment_id_for_test("model-b"));
        fixture
            .tracker
            .close(&deployment_id_for_test("model-a"), CloseOwner::Swap)
            .expect("swap close");

        drop(first);
        drop(open);
        assert!(!fixture.drain_notified(), "a request is still in flight");
        drop(second);

        assert!(fixture.drain_notified());
        assert!(!fixture.drain_notified(), "one drain, one notification");
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .in_flight,
            0
        );
    }

    #[test]
    fn an_idle_reopen_leaves_a_swap_close_in_place() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a"]);
        fixture
            .tracker
            .close(&deployment_id_for_test("model-a"), CloseOwner::Swap)
            .expect("swap close");

        fixture
            .tracker
            .reopen(&deployment_id_for_test("model-a"), CloseOwner::IdlePause);
        assert!(
            !fixture
                .tracker
                .admission()
                .admits(&deployment_id_for_test("model-a"))
        );

        fixture
            .tracker
            .reopen(&deployment_id_for_test("model-a"), CloseOwner::Swap);
        assert!(
            fixture
                .tracker
                .admission()
                .admits(&deployment_id_for_test("model-a"))
        );
    }

    #[test]
    fn a_swap_close_outlives_the_serving_target_until_the_swap_reopens() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a"]);
        let claim = fixture
            .tracker
            .claim_for_test(&deployment_id_for_test("model-a"));
        fixture
            .tracker
            .close(&deployment_id_for_test("model-a"), CloseOwner::Swap)
            .expect("swap close");

        fixture.publish(&[]);
        drop(claim);
        assert!(fixture.drain_notified());
        fixture.publish(&["model-a"]);
        assert!(
            !fixture
                .tracker
                .admission()
                .admits(&deployment_id_for_test("model-a"))
        );

        fixture
            .tracker
            .reopen(&deployment_id_for_test("model-a"), CloseOwner::Swap);
        assert!(
            fixture
                .tracker
                .admission()
                .admits(&deployment_id_for_test("model-a"))
        );
    }

    #[test]
    fn a_claim_counts_in_flight_until_dropped_and_stamps_when_it_finished() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a"]);
        let started = fixture.clock.now();

        let first = fixture
            .tracker
            .admission()
            .claim(&deployment_id_for_test("model-a"));
        let second = fixture
            .tracker
            .admission()
            .claim(&deployment_id_for_test("model-a"));
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .in_flight,
            2
        );
        fixture.clock.advance(Duration::from_secs(3));
        drop(first);
        assert_eq!(
            fixture.tracker.activity(&deployment_id_for_test("model-a")),
            DeploymentActivity {
                in_flight: 1,
                last_finished: Some(started + Duration::from_secs(3)),
                ready_since: Some(started),
                closed_by: BTreeSet::new(),
            }
        );
        fixture.clock.advance(Duration::from_secs(4));
        drop(second);

        assert_eq!(
            fixture.tracker.activity(&deployment_id_for_test("model-a")),
            DeploymentActivity {
                in_flight: 0,
                last_finished: Some(started + Duration::from_secs(7)),
                ready_since: Some(started),
                closed_by: BTreeSet::new(),
            }
        );
    }

    #[test]
    fn a_request_outliving_its_serving_target_is_counted_until_it_ends() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a"]);
        let claim = fixture
            .tracker
            .admission()
            .claim(&deployment_id_for_test("model-a"));

        fixture.publish(&[]);
        assert_eq!(
            fixture
                .tracker
                .activity(&deployment_id_for_test("model-a"))
                .in_flight,
            1
        );
        drop(claim);

        assert_eq!(
            fixture.tracker.activity(&deployment_id_for_test("model-a")),
            DeploymentActivity::default()
        );
    }

    /// A tracker following an upstream serving-target view on a virtual clock.
    struct Fixture {
        clock: Arc<VirtualClock>,
        publisher: ServingTargetsPublisher,
        tracker: ActivityTracker,
    }

    impl Fixture {
        fn new() -> Self {
            let clock = Arc::new(VirtualClock::starting_at(std::time::UNIX_EPOCH));
            let (publisher, source) = ServingTargetsPublisher::new();
            let tracker = ActivityTracker::new(clock.clone());
            tracker.follow_serving_targets(&source);
            Self {
                clock,
                publisher,
                tracker,
            }
        }

        /// Whether a drain was notified since the last check, consuming it.
        fn drain_notified(&self) -> bool {
            self.tracker.drained().now_or_never().is_some()
        }

        /// Publishes one upstream target for each of `deployment_ids`, replacing the view.
        fn publish(&self, deployment_ids: &[&str]) {
            self.publisher.publish(
                deployment_ids
                    .iter()
                    .map(|id| ServingTarget::Upstream(upstream_target_for_test(id)))
                    .collect(),
            );
        }
    }
}
