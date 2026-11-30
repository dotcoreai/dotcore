//! Request activity of each ready model deployment, and the pause fence that keeps an idle pause
//! from racing a request being admitted.
//!
//! The router counts each request against the deployment serving it, from admission until its
//! response ends, and records when the last one finished and since when the deployment has been
//! ready. A pause fence can be set only while nothing is in flight, and admission skips a fenced
//! deployment under the same lock, so no request is admitted between the check and the pause.
//! Everything is kept in memory; after a restart, activity starts over.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard},
};

use dotcore_domain::clock::Clock;
use tokio::time::Instant;

use crate::model::controller::serving_targets::ServingTargetsSource;

/// Shared per-deployment request activity and pause fences; clones share the same state.
///
/// The router records activity through admission, and the model scheduler reads it and sets
/// fences, so neither depends on the other.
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

    /// Whether a pause fence keeps new requests from being admitted to the deployment.
    pub(crate) fenced: bool,
}

/// Why a pause fence could not be set.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the model scheduler reads activity and sets fences"
    )
)]
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PauseFenceRefusal {
    #[error("the model deployment has requests in flight")]
    InFlight,

    #[error("the model deployment is not ready")]
    NotReady,
}

impl ActivityTracker {
    /// Creates an empty tracker that timestamps activity on `clock`.
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(TrackerState {
                clock,
                deployments: Mutex::new(HashMap::new()),
                readiness: Mutex::new(()),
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
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the model scheduler reads activity and sets fences"
        )
    )]
    pub(crate) fn activity(&self, deployment_id: &str) -> DeploymentActivity {
        self.deployments()
            .get(deployment_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Sets the pause fence of a ready deployment with nothing in flight, so no request is
    /// admitted to it until the fence is released or its serving target disappears.
    ///
    /// The model scheduler sets it before pausing the deployment and releases it when the pause
    /// does not happen; a pause that withdraws the serving target clears it.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the model scheduler reads activity and sets fences"
        )
    )]
    pub(crate) fn try_fence(&self, deployment_id: &str) -> Result<(), PauseFenceRefusal> {
        let mut deployments = self.deployments();
        let activity = deployments
            .get_mut(deployment_id)
            .filter(|activity| activity.ready_since.is_some())
            .ok_or(PauseFenceRefusal::NotReady)?;
        if activity.in_flight > 0 {
            return Err(PauseFenceRefusal::InFlight);
        }
        activity.fenced = true;
        Ok(())
    }

    /// Releases the pause fence of `deployment_id`, so requests are admitted to it again.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the model scheduler reads activity and sets fences"
        )
    )]
    pub(crate) fn release_fence(&self, deployment_id: &str) {
        if let Some(activity) = self.deployments().get_mut(deployment_id) {
            activity.fenced = false;
        }
    }

    /// Starts admitting one request: holds the tracker lock until the request is claimed or the
    /// admission ends, so no fence can be set in between.
    ///
    /// Lock order: callers take it while holding the serving-targets lock, never the reverse.
    pub(super) fn admission(&self) -> ActivityAdmission<'_> {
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
            .map(|target| target.deployment_id().0.clone())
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
                // Nothing can be admitted without a serving target, so its fence has done its job.
                activity.ready_since = None;
                activity.fenced = false;
            }
        }
        deployments.retain(|_, activity| activity.ready_since.is_some() || activity.in_flight > 0);
    }

    /// Ends one request served by `deployment_id`.
    fn finish(&self, deployment_id: &str) {
        let now = self.inner.clock.now();
        let mut deployments = self.deployments();
        let Some(activity) = deployments.get_mut(deployment_id) else {
            return;
        };
        activity.in_flight = activity.in_flight.saturating_sub(1);
        activity.last_finished = Some(now);
        if activity.in_flight == 0 && activity.ready_since.is_none() {
            deployments.remove(deployment_id);
        }
    }

    fn deployments(&self) -> MutexGuard<'_, HashMap<String, DeploymentActivity>> {
        self.inner
            .deployments
            .lock()
            .unwrap_or_else(|value| value.into_inner())
    }
}

/// One admission in progress, holding the tracker lock: it answers which deployments may be
/// admitted and claims the selected one.
pub(super) struct ActivityAdmission<'a> {
    tracker: &'a ActivityTracker,
    deployments: MutexGuard<'a, HashMap<String, DeploymentActivity>>,
}

impl ActivityAdmission<'_> {
    /// Whether a request may be admitted to `deployment_id`: it is not fenced.
    pub(super) fn admits(&self, deployment_id: &str) -> bool {
        self.deployments
            .get(deployment_id)
            .is_none_or(|activity| !activity.fenced)
    }

    /// Counts one request in flight on `deployment_id` and ends the admission.
    pub(super) fn claim(mut self, deployment_id: &str) -> ActivityClaim {
        self.deployments
            .entry(deployment_id.to_owned())
            .or_default()
            .in_flight += 1;
        ActivityClaim {
            tracker: self.tracker.clone(),
            deployment_id: deployment_id.to_owned(),
        }
    }
}

/// One request counted in flight on one deployment; dropping it ends the request there.
pub(crate) struct ActivityClaim {
    tracker: ActivityTracker,
    deployment_id: String,
}

impl Drop for ActivityClaim {
    fn drop(&mut self) {
        self.tracker.finish(&self.deployment_id);
    }
}

struct TrackerState {
    clock: Arc<dyn Clock>,
    deployments: Mutex<HashMap<String, DeploymentActivity>>,

    /// Serializes readiness observations, each reading the serving targets then applying them.
    readiness: Mutex<()>,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dotcore_domain::clock::VirtualClock;

    use super::*;
    use crate::model::controller::serving_targets::{
        ServingTarget, ServingTargetsPublisher, upstream_target_for_test,
    };

    #[test]
    fn readiness_starts_when_a_serving_target_appears_and_ends_when_it_disappears() {
        let fixture = Fixture::new();
        let started = fixture.clock.now();
        assert_eq!(fixture.tracker.activity("model-a").ready_since, None);

        fixture.publish(&["model-a"]);
        assert_eq!(
            fixture.tracker.activity("model-a").ready_since,
            Some(started)
        );

        fixture.clock.advance(Duration::from_secs(5));
        fixture.publish(&["model-a", "model-b"]);
        assert_eq!(
            fixture.tracker.activity("model-a").ready_since,
            Some(started)
        );
        assert_eq!(
            fixture.tracker.activity("model-b").ready_since,
            Some(started + Duration::from_secs(5))
        );

        fixture.publish(&["model-b"]);
        assert_eq!(
            fixture.tracker.activity("model-a"),
            DeploymentActivity::default()
        );
        fixture.clock.advance(Duration::from_secs(5));
        fixture.publish(&["model-a", "model-b"]);
        assert_eq!(
            fixture.tracker.activity("model-a").ready_since,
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

        assert_eq!(tracker.activity("model-a").ready_since, Some(clock.now()));
    }

    #[test]
    fn a_fence_needs_a_ready_deployment_with_nothing_in_flight() {
        let fixture = Fixture::new();
        assert_eq!(
            fixture.tracker.try_fence("model-a"),
            Err(PauseFenceRefusal::NotReady)
        );
        fixture.publish(&["model-a"]);

        let claim = fixture.tracker.admission().claim("model-a");
        assert_eq!(
            fixture.tracker.try_fence("model-a"),
            Err(PauseFenceRefusal::InFlight)
        );
        assert!(!fixture.tracker.activity("model-a").fenced);
        drop(claim);

        assert_eq!(fixture.tracker.try_fence("model-a"), Ok(()));
        assert!(fixture.tracker.activity("model-a").fenced);
    }

    #[test]
    fn admission_skips_a_fenced_deployment_until_its_fence_is_released() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a", "model-b"]);
        fixture.tracker.try_fence("model-a").expect("fence");

        let admission = fixture.tracker.admission();
        assert!(!admission.admits("model-a"));
        assert!(admission.admits("model-b"));
        drop(admission);

        fixture.tracker.release_fence("model-a");
        assert!(fixture.tracker.admission().admits("model-a"));
        assert!(!fixture.tracker.activity("model-a").fenced);
    }

    #[test]
    fn a_withdrawn_serving_target_clears_its_fence() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a"]);
        fixture.tracker.try_fence("model-a").expect("fence");

        fixture.publish(&[]);
        fixture.publish(&["model-a"]);

        assert!(fixture.tracker.admission().admits("model-a"));
        assert!(!fixture.tracker.activity("model-a").fenced);
    }

    #[test]
    fn a_claim_counts_in_flight_until_dropped_and_stamps_when_it_finished() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a"]);
        let started = fixture.clock.now();

        let first = fixture.tracker.admission().claim("model-a");
        let second = fixture.tracker.admission().claim("model-a");
        assert_eq!(fixture.tracker.activity("model-a").in_flight, 2);
        fixture.clock.advance(Duration::from_secs(3));
        drop(first);
        assert_eq!(
            fixture.tracker.activity("model-a"),
            DeploymentActivity {
                in_flight: 1,
                last_finished: Some(started + Duration::from_secs(3)),
                ready_since: Some(started),
                fenced: false,
            }
        );
        fixture.clock.advance(Duration::from_secs(4));
        drop(second);

        assert_eq!(
            fixture.tracker.activity("model-a"),
            DeploymentActivity {
                in_flight: 0,
                last_finished: Some(started + Duration::from_secs(7)),
                ready_since: Some(started),
                fenced: false,
            }
        );
    }

    #[test]
    fn a_request_outliving_its_serving_target_is_counted_until_it_ends() {
        let fixture = Fixture::new();
        fixture.publish(&["model-a"]);
        let claim = fixture.tracker.admission().claim("model-a");

        fixture.publish(&[]);
        assert_eq!(fixture.tracker.activity("model-a").in_flight, 1);
        drop(claim);

        assert_eq!(
            fixture.tracker.activity("model-a"),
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
