//! The model scheduler's decision task, the one place that pauses deployments automatically.
//!
//! The task sleeps until the earliest idle time ends, a rule or the serving targets change, or a
//! bounded recheck interval passes, then pauses every ready deployment whose idle time has ended.
//! Each pause first closes the deployment to new requests, in the step that confirms none is in
//! flight, so an idle pause never cuts off an admitted request.

use std::{sync::Arc, time::Duration};

use dotcore_domain::{background_loop::log_unexpected_loop_end, diagnostic::diagnostic_chain};
use dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState;
use tokio::time::Instant;
use tracing::{Instrument, debug, info, info_span, warn};

use super::{
    idle::{idle_times, pause_deadline},
    lifecycle::DeploymentState,
    service::SchedulerShared,
};
use crate::router::activity::DeploymentActivity;

/// Running decision task of one scheduler; dropping it stops the task.
pub(crate) struct SchedulerTask {
    task: tokio::task::JoinHandle<()>,
}

impl SchedulerTask {
    pub(super) fn start(shared: Arc<SchedulerShared>) -> Self {
        // Detached from the caller's span, which a long-lived task would otherwise keep open.
        let span = info_span!(
            parent: None,
            "model_scheduler",
            operation = "model_scheduler"
        );
        let task = tokio::spawn(
            log_unexpected_loop_end("model_scheduler", DecisionTask { shared }.run())
                .instrument(span),
        );
        Self { task }
    }
}

impl Drop for SchedulerTask {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The decision loop over the scheduler's shared state.
struct DecisionTask {
    shared: Arc<SchedulerShared>,
}

impl DecisionTask {
    /// Decides, then waits for the next idle deadline, a change or the recheck bound. Wake
    /// signals join the wait as another branch, so every decision stays in this one loop.
    async fn run(self) {
        loop {
            let next_deadline = self.decide().await;
            let bound = self.shared.clock.now() + self.shared.timing.idle_recheck_interval;
            let wake_at = next_deadline.map_or(bound, |deadline| deadline.min(bound));
            tokio::select! {
                () = self.shared.clock.sleep_until(wake_at) => {}
                () = self.shared.changes.notified() => {}
            }
        }
    }

    /// Pauses every deployment whose idle time has ended and returns when the next one ends.
    async fn decide(&self) -> Option<Instant> {
        let rules = self.shared.rules();
        let now = self.shared.clock.now();
        let mut next_deadline: Option<Instant> = None;
        let mut due = Vec::new();
        for (deployment_id, idle_time) in idle_times(&rules) {
            let activity = self.shared.activity.activity(deployment_id);
            match pause_deadline(&activity, idle_time, self.shared.started) {
                Some(deadline) if deadline <= now => due.push((deployment_id, idle_time)),
                Some(deadline) => {
                    next_deadline = Some(next_deadline.map_or(deadline, |next| next.min(deadline)));
                }
                None => {}
            }
        }
        if due.is_empty() {
            return next_deadline;
        }

        let states = match self.shared.lifecycle.deployment_states() {
            Ok(states) => states,
            Err(error) => {
                warn!(
                    event_kind = "scheduler_idle_pause_deferred",
                    reason = "states_unavailable",
                    error = %diagnostic_chain(&error),
                    "idle deployments wait for their states to be readable"
                );
                return next_deadline;
            }
        };
        for (deployment_id, idle_time) in due {
            self.pause_idle(deployment_id, idle_time, states.get(deployment_id), now)
                .await;
        }
        next_deadline
    }

    /// Pauses one deployment whose idle time ended by `now`, when it should still run and nothing
    /// is in flight. A refused or failed pause reopens it to requests.
    async fn pause_idle(
        &self,
        deployment_id: &str,
        idle_time: Duration,
        state: Option<&DeploymentState>,
        now: Instant,
    ) {
        let desired = state.map(|state| state.desired);
        if desired != Some(ModelDeploymentDesiredState::Present) {
            debug!(
                event_kind = "scheduler_idle_pause_skipped",
                deployment_id,
                desired_state = desired.map(|desired| desired.as_str_name()),
                "idle deployment is not running by intent"
            );
            return;
        }
        let activity = &self.shared.activity;
        if let Err(refusal) = activity.try_fence(deployment_id) {
            debug!(
                event_kind = "scheduler_idle_pause_deferred",
                deployment_id,
                reason = %refusal,
                "idle deployment can't be closed to requests yet"
            );
            return;
        }
        // A request may have finished between the deadline check and the fence.
        let unfenced = DeploymentActivity {
            fenced: false,
            ..activity.activity(deployment_id)
        };
        if pause_deadline(&unfenced, idle_time, self.shared.started).is_none_or(|due| due > now) {
            activity.release_fence(deployment_id);
            return;
        }

        match self.shared.lifecycle.pause(deployment_id).await {
            Ok(()) => info!(
                event_kind = "scheduler_idle_pause_accepted",
                deployment_id,
                idle_millis = idle_time.as_millis(),
                "model deployment paused after its idle time"
            ),
            Err(error) => {
                activity.release_fence(deployment_id);
                warn!(
                    event_kind = "scheduler_idle_pause_failed",
                    deployment_id,
                    error = %diagnostic_chain(&error),
                    "idle pause failed; it is tried again later"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dotcore_proto::dotcore::scheduling::v1::{
        ReplaceSchedulingRuleRequest, replace_scheduling_rule_request,
    };

    use super::*;
    use crate::scheduler::test_support::{SchedulerFixture, idle_rule_request, idle_settings};

    const IDLE: Duration = Duration::from_millis(500);

    #[tokio::test]
    async fn pauses_a_ready_deployment_at_the_first_decision_its_idle_time_ends() {
        let fixture = SchedulerFixture::new(&["model-a"]);
        let started = fixture.now();
        fixture.ready(&["model-a"]);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Idle", &["model-a"], Some(IDLE), true))
            .expect("rule");
        let _task = scheduler.start();

        assert_eq!(fixture.clock.advance_to_next_wake().await, started + IDLE);

        assert_eq!(
            fixture.lifecycle.until_pauses(1).await,
            [("model-a".to_owned(), started + IDLE)]
        );
        assert!(fixture.activity.activity("model-a").fenced);
    }

    #[tokio::test]
    async fn a_request_in_flight_defers_the_pause_to_a_later_decision() {
        let fixture = SchedulerFixture::new(&["model-a"]);
        let started = fixture.now();
        let recheck = dotcore_domain::timing::Timing::test()
            .scheduling
            .idle_recheck_interval;
        fixture.ready(&["model-a"]);
        let request = fixture.activity.claim_for_test("model-a");
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Idle", &["model-a"], Some(IDLE), true))
            .expect("rule");
        let _task = scheduler.start();

        // With a request in flight there is no idle deadline, only the recheck.
        assert_eq!(fixture.clock.next_wake().await, started + recheck);
        assert_eq!(
            fixture.clock.advance_to_next_wake().await,
            started + recheck
        );
        assert_eq!(fixture.clock.next_wake().await, started + recheck * 2);
        assert_eq!(fixture.lifecycle.pauses(), []);
        drop(request);

        assert_eq!(
            fixture.clock.advance_to_next_wake().await,
            started + recheck * 2
        );
        assert_eq!(
            fixture.lifecycle.until_pauses(1).await,
            [("model-a".to_owned(), started + recheck * 2)]
        );
    }

    #[tokio::test]
    async fn no_pause_for_a_deployment_already_paused_tearing_down_or_not_ready() {
        let fixture = SchedulerFixture::new(&["paused", "tearing-down", "starting", "idle"]);
        let started = fixture.now();
        fixture.ready(&["paused", "tearing-down", "idle"]);
        fixture
            .lifecycle
            .set_all(["paused"], ModelDeploymentDesiredState::Paused);
        fixture
            .lifecycle
            .set_all(["tearing-down"], ModelDeploymentDesiredState::Teardown);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request(
                "Idle",
                &["paused", "tearing-down", "starting", "idle"],
                Some(IDLE),
                true,
            ))
            .expect("rule");
        let _task = scheduler.start();

        assert_eq!(fixture.clock.advance_to_next_wake().await, started + IDLE);
        fixture.lifecycle.until_pauses(1).await;
        // The next wait shows the decision is complete.
        fixture.clock.next_wake().await;

        assert_eq!(
            fixture.lifecycle.pauses(),
            [("idle".to_owned(), started + IDLE)]
        );
        for skipped in ["paused", "tearing-down", "starting"] {
            assert!(!fixture.activity.activity(skipped).fenced, "{skipped}");
        }
    }

    #[tokio::test]
    async fn idle_time_counts_from_the_scheduler_start_after_a_restart() {
        let fixture = SchedulerFixture::new(&["model-a"]);
        fixture.ready(&["model-a"]);
        fixture.clock.advance(Duration::from_secs(3_600));
        let started = fixture.now();
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Idle", &["model-a"], Some(IDLE), true))
            .expect("rule");
        let _task = scheduler.start();

        assert_eq!(fixture.clock.advance_to_next_wake().await, started + IDLE);
        assert_eq!(
            fixture.lifecycle.until_pauses(1).await,
            [("model-a".to_owned(), started + IDLE)]
        );
    }

    #[tokio::test]
    async fn a_shortened_idle_time_applies_before_the_old_deadline() {
        let fixture = SchedulerFixture::new(&["model-a"]);
        let started = fixture.now();
        fixture.ready(&["model-a"]);
        let scheduler = fixture.scheduler();
        let rule = scheduler
            .create(idle_rule_request(
                "Idle",
                &["model-a"],
                Some(Duration::from_millis(900)),
                true,
            ))
            .expect("rule")
            .rule
            .expect("declaration");
        let _task = scheduler.start();
        assert_eq!(
            fixture.clock.next_wake().await,
            started + Duration::from_millis(900)
        );

        scheduler
            .replace(ReplaceSchedulingRuleRequest {
                scheduling_rule_id: rule.scheduling_rule_id,
                expected_generation: rule.generation,
                display_name: rule.display_name,
                model_deployment_ids: rule.model_deployment_ids,
                kind: Some(replace_scheduling_rule_request::Kind::Idle(idle_settings(
                    Some(Duration::from_millis(300)),
                    true,
                ))),
            })
            .expect("replaced rule");
        // Past the new deadline and before the old one, whether or not the task saw the change
        // yet.
        fixture.clock.advance(Duration::from_millis(400));

        assert_eq!(
            fixture.lifecycle.until_pauses(1).await,
            [("model-a".to_owned(), started + Duration::from_millis(400))]
        );
    }

    #[tokio::test]
    async fn a_refused_pause_reopens_the_deployment_and_is_tried_again() {
        let fixture = SchedulerFixture::new(&["model-a"]);
        let started = fixture.now();
        let recheck = dotcore_domain::timing::Timing::test()
            .scheduling
            .idle_recheck_interval;
        fixture.ready(&["model-a"]);
        fixture.lifecycle.refuse_pauses(true);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Idle", &["model-a"], Some(IDLE), true))
            .expect("rule");
        let _task = scheduler.start();

        assert_eq!(fixture.clock.advance_to_next_wake().await, started + IDLE);
        fixture.lifecycle.until_pauses(1).await;
        assert_eq!(fixture.clock.next_wake().await, started + IDLE + recheck);
        assert!(!fixture.activity.activity("model-a").fenced);
        fixture.lifecycle.refuse_pauses(false);

        fixture.clock.advance_to_next_wake().await;
        assert_eq!(
            fixture.lifecycle.until_pauses(2).await,
            [
                ("model-a".to_owned(), started + IDLE),
                ("model-a".to_owned(), started + IDLE + recheck),
            ]
        );
        assert!(fixture.activity.activity("model-a").fenced);
    }
}
