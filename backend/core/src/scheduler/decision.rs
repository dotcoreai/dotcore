//! The model scheduler's decision task, the one place that pauses and wakes deployments.
//!
//! The task decides when the earliest idle time ends, a rule, the site or the serving targets
//! change, a wake signal arrives, a lifecycle request settles, or a bounded recheck interval
//! passes. It pauses every ready deployment whose idle time has ended, first closing it to new
//! requests in the step that confirms none is in flight, so an idle pause never cuts off an
//! admitted request. It wakes the deployment a signal picks, once however many signals name it,
//! and ends each wake when the deployment is ready, fails or stops running by intent. After each
//! decision it publishes which deployments a wake could bring back. Lifecycle requests run beside
//! the task, one at a time per deployment, so a slow one never delays another decision.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use dotcore_domain::{background_loop::log_unexpected_loop_end, diagnostic::diagnostic_chain};
use dotcore_proto::dotcore::{
    model::v1::{ModelDeploymentDesiredState, ModelDeploymentStatus},
    scheduling::v1::SchedulingRule,
};
use tokio::{sync::mpsc, time::Instant};
use tracing::{Instrument, Span, debug, info, info_span, warn};

use super::{
    idle::{idle_times, pause_deadline, wakes_on_request},
    lifecycle::{DeploymentState, LifecycleError},
    service::SchedulerShared,
    wake::{WakeAnswer, WakeEnd, WakeReceivers, WakeSignal},
};
use crate::router::activity::DeploymentActivity;

/// Running decision task of one scheduler; dropping it stops the task.
pub(crate) struct SchedulerTask {
    task: tokio::task::JoinHandle<()>,
}

impl SchedulerTask {
    pub(super) fn start(shared: Arc<SchedulerShared>, signals: WakeReceivers) -> Self {
        // Detached from the caller's span, which a long-lived task would otherwise keep open.
        let span = info_span!(
            parent: None,
            "model_scheduler",
            operation = "model_scheduler"
        );
        let (settled_sender, settled) = mpsc::unbounded_channel();
        let task = DecisionTask {
            shared,
            signals,
            settled_sender,
            settled,
            pausing: BTreeSet::new(),
            pause_retries: BTreeMap::new(),
            resuming: BTreeSet::new(),
            queued: BTreeSet::new(),
        };
        let task =
            tokio::spawn(log_unexpected_loop_end("model_scheduler", task.run()).instrument(span));
        Self { task }
    }
}

impl Drop for SchedulerTask {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The decision loop over the scheduler's shared state, and the lifecycle requests it has in
/// flight.
struct DecisionTask {
    shared: Arc<SchedulerShared>,
    signals: WakeReceivers,
    settled_sender: mpsc::UnboundedSender<Settled>,
    settled: mpsc::UnboundedReceiver<Settled>,

    /// Deployments with a pause request in flight.
    pausing: BTreeSet<String>,

    /// When deployments whose pause failed are tried again.
    pause_retries: BTreeMap<String, Instant>,

    /// Waking deployments with a resume request in flight.
    resuming: BTreeSet<String>,

    /// Waking deployments whose resume waits for their pause request in flight to settle.
    queued: BTreeSet<String>,
}

/// A lifecycle request that settled beside the decision task.
struct Settled {
    request: LifecycleRequest,
    deployment_id: String,
    result: Result<(), LifecycleError>,
}

/// A lifecycle request the decision task makes.
#[derive(Clone, Copy)]
enum LifecycleRequest {
    Pause,
    Resume,
}

impl DecisionTask {
    /// Decides and publishes the wakeable deployments, then waits for the next idle deadline, a
    /// change, a wake signal, a settled lifecycle request or the recheck bound.
    async fn run(mut self) {
        loop {
            let next_deadline = self.decide();
            self.publish_wakeable();
            let bound = self.shared.clock.now() + self.shared.timing.recheck_interval;
            let wake_at = next_deadline.map_or(bound, |deadline| deadline.min(bound));
            tokio::select! {
                () = self.shared.clock.sleep_until(wake_at) => {}
                () = self.shared.changes.notified() => {}
                Some(signal) = self.signals.held.recv() => self.wake(signal),
                Some(signal) = self.signals.background.recv() => self.wake(signal),
                Some(settled) = self.settled.recv() => self.settle(settled),
            }
        }
    }

    /// Ends the wakes that reached their end, pauses every deployment whose idle time has ended,
    /// and returns when the next idle time ends.
    fn decide(&mut self) -> Option<Instant> {
        let rules = self.shared.rules();
        let now = self.shared.clock.now();
        let mut next_deadline: Option<Instant> = None;
        let mut due = Vec::new();
        let idle_times = idle_times(&rules);
        self.pause_retries
            .retain(|deployment_id, _| idle_times.contains_key(deployment_id.as_str()));
        for (deployment_id, idle_time) in idle_times {
            // A deployment with a lifecycle request in flight, a wake under way or requests
            // waiting on it is never paused, so a pause never overlaps a resume.
            if self.pausing.contains(deployment_id)
                || self.resuming.contains(deployment_id)
                || self.queued.contains(deployment_id)
                || self.shared.wakes.is_waking(deployment_id)
                || self.shared.wakes.waiting(deployment_id) > 0
            {
                continue;
            }
            let activity = self.shared.activity.activity(deployment_id);
            let retry = self.pause_retries.get(deployment_id).copied();
            let deadline = pause_deadline(&activity, idle_time, self.shared.started)
                .map(|deadline| retry.map_or(deadline, |retry| deadline.max(retry)));
            match deadline {
                Some(deadline) if deadline <= now => due.push((deployment_id, idle_time)),
                Some(deadline) => {
                    next_deadline = Some(next_deadline.map_or(deadline, |next| next.min(deadline)));
                }
                None => {}
            }
        }
        let waking = self.shared.wakes.waking();
        if due.is_empty() && waking.is_empty() {
            return next_deadline;
        }

        let states = match self.shared.lifecycle.deployment_states() {
            Ok(states) => states,
            Err(error) => {
                warn!(
                    event_kind = "scheduler_decision_deferred",
                    reason = "states_unavailable",
                    error = %diagnostic_chain(&error),
                    "idle pauses and wake ends wait for deployment states to be readable"
                );
                return next_deadline;
            }
        };
        for deployment_id in waking {
            self.end_wake_when_done(&deployment_id, states.get(&deployment_id));
        }
        for (deployment_id, idle_time) in due {
            self.pause_idle(deployment_id, idle_time, states.get(deployment_id), now);
        }
        next_deadline
    }

    /// Ends the wake of `deployment_id` once its resume was accepted and it is ready, failed or
    /// no longer running by intent.
    fn end_wake_when_done(&self, deployment_id: &str, state: Option<&DeploymentState>) {
        if self.resuming.contains(deployment_id) || self.queued.contains(deployment_id) {
            return;
        }
        let activity = self.shared.activity.activity(deployment_id);
        let end = match state {
            None => WakeEnd::Withdrawn,
            Some(state) if state.desired != ModelDeploymentDesiredState::Present => {
                WakeEnd::Withdrawn
            }
            Some(_) if activity.ready_since.is_some() && !activity.fenced => WakeEnd::Ready,
            Some(state) if state.status == ModelDeploymentStatus::Failed => WakeEnd::Failed,
            Some(_) => return,
        };
        self.shared.wakes.end(deployment_id, end);
        match end {
            WakeEnd::Ready => info!(
                event_kind = "scheduler_wake_ready",
                deployment_id, "woken model deployment is ready"
            ),
            end => warn!(
                event_kind = "scheduler_wake_ended",
                deployment_id,
                outcome = end.as_str(),
                "model deployment wake ended before it was ready"
            ),
        }
    }

    /// Pauses one deployment whose idle time ended by `now`, when it should still run and nothing
    /// is in flight. The pause runs beside the task; a refused or failed one reopens the
    /// deployment to requests when it settles.
    fn pause_idle(
        &mut self,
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

        debug!(
            event_kind = "scheduler_idle_pause_requested",
            deployment_id,
            idle_millis = idle_time.as_millis(),
            "idle model deployment closed to requests and pausing"
        );
        self.pausing.insert(deployment_id.to_owned());
        self.request(LifecycleRequest::Pause, deployment_id.to_owned());
    }

    /// Answers one wake signal: picks the first wakeable candidate and wakes it, or answers that
    /// none is wakeable.
    fn wake(&mut self, signal: WakeSignal) {
        let rules = self.shared.rules();
        let states = match self.shared.lifecycle.deployment_states() {
            Ok(states) => states,
            Err(error) => {
                warn!(
                    event_kind = "scheduler_wake_refused",
                    reason = "states_unavailable",
                    error = %diagnostic_chain(&error),
                    "wake signal finds no deployment state to decide on"
                );
                BTreeMap::new()
            }
        };
        let chosen = signal
            .candidates
            .iter()
            .find(|candidate| self.wakeable(candidate, &rules, &states));
        let Some(deployment_id) = chosen else {
            debug!(
                event_kind = "scheduler_wake_not_wakeable",
                candidate_count = signal.candidates.len(),
                "no candidate of the wake signal wakes on request"
            );
            if let Some(reply) = signal.reply {
                let _ = reply.send(WakeAnswer::NotWakeable);
            }
            return;
        };

        let waking = self.shared.wakes.is_waking(deployment_id);
        let outcome = self.shared.wakes.begin(deployment_id);
        if !waking {
            info!(
                event_kind = "scheduler_wake_started",
                deployment_id = %deployment_id,
                held = signal.reply.is_some(),
                "sleeping model deployment wakes on request"
            );
            self.resume(deployment_id.clone());
        }
        if let Some(reply) = signal.reply {
            let _ = reply.send(WakeAnswer::Waking {
                deployment_id: deployment_id.clone(),
                outcome,
            });
        }
    }

    /// Publishes the deployments a wake signal may pick now, for discovery and route
    /// availability. Keeps the last publication while deployment states can't be read.
    fn publish_wakeable(&self) {
        let rules = self.shared.rules();
        let targets = rules
            .iter()
            .flat_map(|rule| &rule.model_deployment_ids)
            .filter(|deployment_id| wakes_on_request(&rules, deployment_id))
            .collect::<BTreeSet<_>>();
        if targets.is_empty() {
            self.shared.wakes.publish_wakeable(BTreeSet::new());
            return;
        }

        let states = match self.shared.lifecycle.deployment_states() {
            Ok(states) => states,
            Err(error) => {
                debug!(
                    event_kind = "scheduler_wakeable_publication_deferred",
                    error = %diagnostic_chain(&error),
                    "wakeable deployments wait for deployment states to be readable"
                );
                return;
            }
        };
        let wakeable = targets
            .into_iter()
            .filter(|deployment_id| self.wakeable(deployment_id, &rules, &states))
            .cloned()
            .collect();
        self.shared.wakes.publish_wakeable(wakeable);
    }

    /// Whether a wake signal may pick `deployment_id`: an idle rule wakes it on request, and it
    /// is paused, pausing, or already waking.
    fn wakeable(
        &self,
        deployment_id: &str,
        rules: &[SchedulingRule],
        states: &BTreeMap<String, DeploymentState>,
    ) -> bool {
        wakes_on_request(rules, deployment_id)
            && (self.shared.wakes.is_waking(deployment_id)
                || self.pausing.contains(deployment_id)
                || states
                    .get(deployment_id)
                    .is_some_and(|state| state.desired == ModelDeploymentDesiredState::Paused))
    }

    /// Requests the resume of a waking deployment beside the task, after its pause in flight
    /// settles when it has one.
    fn resume(&mut self, deployment_id: String) {
        if self.pausing.contains(&deployment_id) {
            self.queued.insert(deployment_id);
            return;
        }
        self.resuming.insert(deployment_id.clone());
        self.request(LifecycleRequest::Resume, deployment_id);
    }

    /// Runs one lifecycle request beside the task, which settles it as failed when its task ends
    /// without an answer.
    fn request(&self, request: LifecycleRequest, deployment_id: String) {
        let lifecycle = Arc::clone(&self.shared.lifecycle);
        let guard = SettleGuard {
            settled: self.settled_sender.clone(),
            unsettled: Some(Settled {
                request,
                deployment_id: deployment_id.clone(),
                result: Err(LifecycleError::Abandoned),
            }),
        };
        tokio::spawn(
            async move {
                let result = match request {
                    LifecycleRequest::Pause => lifecycle.pause(&deployment_id).await,
                    LifecycleRequest::Resume => lifecycle.resume(&deployment_id).await,
                };
                guard.settle(Settled {
                    request,
                    deployment_id,
                    result,
                });
            }
            .instrument(Span::current()),
        );
    }

    /// Applies one settled lifecycle request.
    fn settle(&mut self, settled: Settled) {
        let Settled {
            request,
            deployment_id,
            result,
        } = settled;
        match request {
            LifecycleRequest::Pause => {
                self.pausing.remove(&deployment_id);
                match result {
                    Ok(()) => {
                        self.pause_retries.remove(&deployment_id);
                        info!(
                            event_kind = "scheduler_idle_pause_accepted",
                            deployment_id, "model deployment paused after its idle time"
                        );
                    }
                    Err(error) => {
                        self.shared.activity.release_fence(&deployment_id);
                        let retry = self.shared.clock.now() + self.shared.timing.recheck_interval;
                        self.pause_retries.insert(deployment_id.clone(), retry);
                        warn!(
                            event_kind = "scheduler_idle_pause_failed",
                            deployment_id,
                            error = %diagnostic_chain(&error),
                            "idle pause failed; it is tried again later"
                        );
                    }
                }
                if self.queued.remove(&deployment_id) {
                    self.resume(deployment_id);
                }
            }
            LifecycleRequest::Resume => {
                self.resuming.remove(&deployment_id);
                match result {
                    // The scheduler's own pause is over, so its fence no longer applies; a pause
                    // in flight keeps its own.
                    Ok(()) if !self.pausing.contains(&deployment_id) => {
                        self.shared.activity.release_fence(&deployment_id);
                    }
                    Ok(()) => {}
                    Err(error) => {
                        self.shared.wakes.end(&deployment_id, WakeEnd::Refused);
                        warn!(
                            event_kind = "scheduler_wake_ended",
                            deployment_id,
                            outcome = WakeEnd::Refused.as_str(),
                            error = %diagnostic_chain(&error),
                            "model deployment resume refused; requests waiting on it end"
                        );
                    }
                }
            }
        }
    }
}

/// Settles a lifecycle request as failed when its task ends without settling it, such as by a
/// panic, so the decision task never keeps a deployment pausing or resuming forever.
struct SettleGuard {
    settled: mpsc::UnboundedSender<Settled>,
    unsettled: Option<Settled>,
}

impl SettleGuard {
    /// Settles the request with what it answered.
    fn settle(mut self, settled: Settled) {
        self.unsettled = None;
        let _ = self.settled.send(settled);
    }
}

impl Drop for SettleGuard {
    fn drop(&mut self) {
        if let Some(unsettled) = self.unsettled.take() {
            let _ = self.settled.send(unsettled);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dotcore_domain::timing::{SchedulingTiming, Timing};
    use dotcore_proto::dotcore::scheduling::v1::{
        DeleteSchedulingRuleRequest, ReplaceSchedulingRuleRequest, SchedulingRuleMemberStatus,
        replace_scheduling_rule_request,
    };
    use tokio::task::JoinHandle;

    use super::*;
    use crate::scheduler::{
        ModelScheduler,
        test_support::{SchedulerFixture, UPSTREAM_DEPLOYMENT, idle_rule_request, idle_settings},
        wake::WakeHandle,
    };

    const IDLE: Duration = Duration::from_millis(500);

    /// Real-time bound on progress a test waits for; never reached when the scheduler works.
    const PROGRESS_DEADLINE: Duration = Duration::from_secs(10);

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
        let recheck = Timing::test().scheduling.recheck_interval;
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
        let recheck = Timing::test().scheduling.recheck_interval;
        fixture.ready(&["model-a"]);
        fixture.lifecycle.refuse_pauses(true);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Idle", &["model-a"], Some(IDLE), true))
            .expect("rule");
        let _task = scheduler.start();

        assert_eq!(fixture.clock.advance_to_next_wake().await, started + IDLE);
        fixture.lifecycle.until_pauses(1).await;
        // The refused pause settles beside the decision task, then reopens the deployment.
        until("the fence is released", || {
            !fixture.activity.activity("model-a").fenced
        })
        .await;
        assert_eq!(fixture.clock.next_wake().await, started + IDLE + recheck);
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

    #[tokio::test]
    async fn a_wake_picks_the_first_candidate_a_rule_wakes_and_resumes_it_once() {
        let fixture =
            SchedulerFixture::new(&["unruled", "wake-off", "running", "sleeping-a", "sleeping-b"]);
        fixture.lifecycle.set_all(
            ["unruled", "wake-off", "sleeping-a", "sleeping-b"],
            ModelDeploymentDesiredState::Paused,
        );
        fixture.ready(&["running"]);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request(
                "Pauses",
                &["wake-off"],
                Some(IDLE),
                false,
            ))
            .expect("rule");
        scheduler
            .create(idle_rule_request(
                "Wakes",
                &["running", "sleeping-a", "sleeping-b"],
                None,
                true,
            ))
            .expect("rule");
        let _task = scheduler.start();
        let not_wakeable = ["unruled", "wake-off", "running", UPSTREAM_DEPLOYMENT];

        assert_eq!(
            ended(fixture.signals.wake(candidates(&not_wakeable))).await,
            WakeEnd::NotWakeable
        );

        let all = [not_wakeable.as_slice(), &["sleeping-a", "sleeping-b"]].concat();
        let first = wait_in_background(fixture.signals.wake(candidates(&all)));
        let second = wait_in_background(fixture.signals.wake(candidates(&all)));
        fixture.signals.wake_in_background(candidates(&all));
        // Signals are answered in order, so the third shows the background one was decided.
        let third = wait_in_background(fixture.signals.wake(candidates(&["sleeping-a"])));
        assert_eq!(
            until_member(&scheduler, "sleeping-a", |member| member.waiting_requests
                == 3)
            .await,
            member("sleeping-a", false, true, 3)
        );
        assert_eq!(
            fixture.lifecycle.resumes(),
            [("sleeping-a".to_owned(), fixture.now())]
        );

        fixture.ready(&["running", "sleeping-a"]);
        for waiter in [first, second, third] {
            assert_eq!(join(waiter).await, WakeEnd::Ready);
        }
        assert_eq!(
            until_member(&scheduler, "sleeping-a", |member| !member.waking).await,
            member("sleeping-a", false, false, 0)
        );
        assert_eq!(fixture.lifecycle.resumes().len(), 1);
        assert_eq!(
            fixture.lifecycle.desired("sleeping-b"),
            Some(ModelDeploymentDesiredState::Paused)
        );
    }

    #[tokio::test]
    async fn a_refused_resume_ends_every_wait_on_it() {
        let fixture = SchedulerFixture::new(&["sleeping"]);
        fixture
            .lifecycle
            .set_all(["sleeping"], ModelDeploymentDesiredState::Paused);
        fixture.lifecycle.refuse_resumes(true);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Wakes", &["sleeping"], None, true))
            .expect("rule");
        let _task = scheduler.start();

        assert_eq!(
            ended(fixture.signals.wake(candidates(&["sleeping"]))).await,
            WakeEnd::Refused
        );
        assert_eq!(fixture.lifecycle.resumes().len(), 1);
        assert_eq!(
            until_member(&scheduler, "sleeping", |member| !member.waking).await,
            member("sleeping", true, false, 0)
        );
    }

    #[tokio::test]
    async fn a_wake_ends_when_the_deployment_fails_or_stops_running_by_intent() {
        let fixture = SchedulerFixture::new(&["failing", "torn-down"]);
        fixture.lifecycle.set_all(
            ["failing", "torn-down"],
            ModelDeploymentDesiredState::Paused,
        );
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request(
                "Wakes",
                &["failing", "torn-down"],
                None,
                true,
            ))
            .expect("rule");
        let _task = scheduler.start();
        let failing = wait_in_background(fixture.signals.wake(candidates(&["failing"])));
        let torn_down = wait_in_background(fixture.signals.wake(candidates(&["torn-down"])));
        fixture.lifecycle.until_resumes(2).await;
        until_member(&scheduler, "torn-down", |member| {
            member.waiting_requests == 1
        })
        .await;

        fixture
            .lifecycle
            .set_status("failing", ModelDeploymentStatus::Failed);
        fixture
            .lifecycle
            .set_all(["torn-down"], ModelDeploymentDesiredState::Teardown);
        let recheck = Timing::test().scheduling.recheck_interval;
        fixture.clock.advance_to_next_wake_within(recheck).await;

        assert_eq!(join(failing).await, WakeEnd::Failed);
        assert_eq!(join(torn_down).await, WakeEnd::Withdrawn);
        assert_eq!(fixture.lifecycle.resumes().len(), 2);
    }

    #[tokio::test]
    async fn a_wake_during_an_idle_pause_resumes_once_the_pause_settles() {
        let fixture = SchedulerFixture::new(&["model-a"]);
        let started = fixture.now();
        fixture.ready(&["model-a"]);
        fixture.lifecycle.settle_pauses(false);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Idle", &["model-a"], Some(IDLE), true))
            .expect("rule");
        let _task = scheduler.start();
        assert_eq!(
            fixture.clock.advance_to_next_wake_within(IDLE).await,
            started + IDLE
        );
        fixture.lifecycle.until_pauses(1).await;

        let waiter = wait_in_background(fixture.signals.wake(candidates(&["model-a"])));
        assert_eq!(
            until_member(&scheduler, "model-a", |member| member.waiting_requests == 1).await,
            member("model-a", false, true, 1)
        );
        assert_eq!(fixture.lifecycle.resumes(), []);

        fixture.lifecycle.settle_pauses(true);
        fixture.lifecycle.until_resumes(1).await;
        // The pause withdraws the serving target; the resumed deployment publishes it again.
        fixture.ready(&[]);
        fixture.ready(&["model-a"]);

        assert_eq!(join(waiter).await, WakeEnd::Ready);
        assert_eq!(
            fixture.lifecycle.desired("model-a"),
            Some(ModelDeploymentDesiredState::Present)
        );
        assert_eq!(fixture.lifecycle.pauses().len(), 1);
        assert!(!fixture.activity.activity("model-a").fenced);
    }

    #[tokio::test]
    async fn requests_beyond_the_waiting_bounds_end_at_once() {
        let fixture = SchedulerFixture::with_timing(
            &["sleeping-a", "sleeping-b"],
            SchedulingTiming {
                waiting_requests_per_deployment: 1,
                waiting_requests_total: 2,
                ..Timing::test().scheduling
            },
        );
        fixture.lifecycle.set_all(
            ["sleeping-a", "sleeping-b"],
            ModelDeploymentDesiredState::Paused,
        );
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request(
                "Wakes",
                &["sleeping-a", "sleeping-b"],
                None,
                true,
            ))
            .expect("rule");
        let _task = scheduler.start();

        let first = wait_in_background(fixture.signals.wake(candidates(&["sleeping-a"])));
        until_member(&scheduler, "sleeping-a", |member| {
            member.waiting_requests == 1
        })
        .await;
        assert_eq!(
            ended(fixture.signals.wake(candidates(&["sleeping-a"]))).await,
            WakeEnd::WaitingFull
        );
        let second = wait_in_background(fixture.signals.wake(candidates(&["sleeping-b"])));
        until_member(&scheduler, "sleeping-b", |member| {
            member.waiting_requests == 1
        })
        .await;
        assert_eq!(
            ended(fixture.signals.wake(candidates(&["sleeping-b"]))).await,
            WakeEnd::WaitingFull
        );

        first.abort();
        assert_eq!(
            until_member(&scheduler, "sleeping-a", |member| member.waiting_requests
                == 0)
            .await,
            member("sleeping-a", false, true, 0)
        );
        let third = wait_in_background(fixture.signals.wake(candidates(&["sleeping-a"])));
        until_member(&scheduler, "sleeping-a", |member| {
            member.waiting_requests == 1
        })
        .await;
        assert_eq!(fixture.lifecycle.resumes().len(), 2);
        second.abort();
        third.abort();
    }

    #[tokio::test]
    async fn a_wait_ends_at_the_wait_limit_while_its_wake_goes_on() {
        let fixture = SchedulerFixture::new(&["sleeping"]);
        fixture
            .lifecycle
            .set_all(["sleeping"], ModelDeploymentDesiredState::Paused);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Wakes", &["sleeping"], None, true))
            .expect("rule");
        let _task = scheduler.start();
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["sleeping"])));
        until_member(&scheduler, "sleeping", |member| {
            member.waiting_requests == 1
        })
        .await;

        fixture.clock.advance(Timing::test().scheduling.wait_limit);

        assert_eq!(join(waiter).await, WakeEnd::WaitLimit);
        assert_eq!(
            until_member(&scheduler, "sleeping", |member| member.waiting_requests
                == 0)
            .await,
            member("sleeping", false, true, 0)
        );
        fixture.ready(&["sleeping"]);
        until_member(&scheduler, "sleeping", |member| !member.waking).await;
        assert_eq!(fixture.lifecycle.resumes().len(), 1);
    }

    #[tokio::test]
    async fn the_published_wakeable_deployments_follow_rules_pauses_and_wakes() {
        let fixture = SchedulerFixture::new(&["sleeping", "pause-only", "unruled", "idle"]);
        let started = fixture.now();
        fixture.lifecycle.set_all(
            ["sleeping", "pause-only", "unruled"],
            ModelDeploymentDesiredState::Paused,
        );
        fixture.ready(&["idle"]);
        fixture.lifecycle.settle_pauses(false);
        let scheduler = fixture.scheduler();
        let wakes = scheduler
            .create(idle_rule_request(
                "Wakes",
                &["sleeping", "idle"],
                Some(IDLE),
                true,
            ))
            .expect("rule")
            .rule
            .expect("declaration");
        scheduler
            .create(idle_rule_request(
                "Pauses only",
                &["pause-only"],
                Some(IDLE),
                false,
            ))
            .expect("rule");
        let mut wakeable = fixture.signals.wakeable();
        assert_eq!(*wakeable.current(), BTreeSet::new());
        let _task = scheduler.start();

        // A paused deployment that a rule wakes on request.
        assert_eq!(
            until_wakeable(&mut wakeable, &["sleeping"]).await,
            ["sleeping"]
        );

        // A deployment closed to requests while its idle pause is in flight.
        assert_eq!(
            fixture.clock.advance_to_next_wake_within(IDLE).await,
            started + IDLE
        );
        fixture.lifecycle.until_pauses(1).await;
        assert_eq!(
            until_wakeable(&mut wakeable, &["idle", "sleeping"]).await,
            ["idle", "sleeping"]
        );
        fixture.lifecycle.settle_pauses(true);

        // A waking deployment, running by intent and not ready yet; the rule added after its
        // resume shows the set was decided again since.
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["sleeping"])));
        fixture.lifecycle.until_resumes(1).await;
        let unruled = scheduler
            .create(idle_rule_request("Wakes too", &["unruled"], None, true))
            .expect("rule")
            .rule
            .expect("declaration");
        assert_eq!(
            until_wakeable(&mut wakeable, &["idle", "sleeping", "unruled"]).await,
            ["idle", "sleeping", "unruled"]
        );
        assert_eq!(
            fixture.lifecycle.desired("sleeping"),
            Some(ModelDeploymentDesiredState::Present)
        );

        // A woken deployment that is ready is no longer wakeable.
        fixture.ready(&["sleeping"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
        assert_eq!(
            until_wakeable(&mut wakeable, &["idle", "unruled"]).await,
            ["idle", "unruled"]
        );

        // Deleting a rule drops its members.
        for rule in [wakes, unruled] {
            scheduler
                .delete(DeleteSchedulingRuleRequest {
                    scheduling_rule_id: rule.scheduling_rule_id,
                    expected_generation: rule.generation,
                })
                .expect("deleted rule");
        }
        assert_eq!(until_wakeable(&mut wakeable, &[]).await, [] as [&str; 0]);
    }

    #[tokio::test]
    async fn an_idle_pause_never_overlaps_a_resume_in_flight() {
        let fixture = SchedulerFixture::new(&["model-a"]);
        let started = fixture.now();
        let recheck = Timing::test().scheduling.recheck_interval;
        fixture.ready(&["model-a"]);
        fixture.lifecycle.settle_pauses(false);
        fixture.lifecycle.refuse_pauses(true);
        fixture.lifecycle.settle_resumes(false);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Idle", &["model-a"], Some(IDLE), true))
            .expect("rule");
        let mut wakeable = fixture.signals.wakeable();
        let _task = scheduler.start();
        assert_eq!(
            fixture.clock.advance_to_next_wake_within(IDLE).await,
            started + IDLE
        );
        fixture.lifecycle.until_pauses(1).await;
        until_wakeable(&mut wakeable, &["model-a"]).await;
        fixture.signals.wake_in_background(candidates(&["model-a"]));
        until_member(&scheduler, "model-a", |member| member.waking).await;

        // The refused pause reopens the deployment and its retry comes due while the queued
        // resume is still in flight.
        fixture.lifecycle.settle_pauses(true);
        fixture.lifecycle.until_resumes(1).await;
        until("the refused pause releases its fence", || {
            !fixture.activity.activity("model-a").fenced
        })
        .await;
        assert_eq!(
            fixture.clock.advance_to_next_wake_within(recheck).await,
            started + IDLE + recheck
        );
        // The next wait shows the decision at the retry is complete.
        fixture.clock.next_wake().await;

        assert_eq!(fixture.lifecycle.pauses().len(), 1);
        assert!(!fixture.activity.activity("model-a").fenced);
        fixture.lifecycle.settle_resumes(true);
        until_member(&scheduler, "model-a", |member| !member.waking).await;
    }

    #[tokio::test]
    async fn a_lifecycle_request_that_panics_settles_as_failed() {
        let fixture = SchedulerFixture::new(&["model-a", "sleeping"]);
        let started = fixture.now();
        let recheck = Timing::test().scheduling.recheck_interval;
        fixture.ready(&["model-a"]);
        fixture
            .lifecycle
            .set_all(["sleeping"], ModelDeploymentDesiredState::Paused);
        fixture.lifecycle.panic_requests(true);
        let scheduler = fixture.scheduler();
        scheduler
            .create(idle_rule_request("Idle", &["model-a"], Some(IDLE), true))
            .expect("rule");
        scheduler
            .create(idle_rule_request("Wakes", &["sleeping"], None, true))
            .expect("rule");
        let _task = scheduler.start();

        assert_eq!(
            fixture.clock.advance_to_next_wake_within(IDLE).await,
            started + IDLE
        );
        fixture.lifecycle.until_pauses(1).await;
        until("the abandoned pause releases its fence", || {
            !fixture.activity.activity("model-a").fenced
        })
        .await;
        assert_eq!(
            ended(fixture.signals.wake(candidates(&["sleeping"]))).await,
            WakeEnd::Refused
        );

        // Neither deployment is left pausing or resuming: both requests are made again.
        fixture.lifecycle.panic_requests(false);
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["sleeping"])));
        fixture.lifecycle.until_resumes(2).await;
        fixture.ready(&["model-a", "sleeping"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
        fixture.clock.advance_to_next_wake_within(recheck).await;
        assert_eq!(
            fixture.lifecycle.until_pauses(2).await,
            [
                ("model-a".to_owned(), started + IDLE),
                ("model-a".to_owned(), started + IDLE + recheck),
            ]
        );
    }

    #[tokio::test]
    async fn a_pause_retry_is_forgotten_once_no_idle_rule_targets_the_deployment() {
        let fixture = SchedulerFixture::new(&["model-a", "marker"]);
        let started = fixture.now();
        fixture.ready(&["model-a"]);
        fixture
            .lifecycle
            .set_all(["marker"], ModelDeploymentDesiredState::Paused);
        fixture.lifecycle.refuse_pauses(true);
        let scheduler = fixture.scheduler();
        let rule = scheduler
            .create(idle_rule_request(
                "Idle",
                &["model-a", "marker"],
                Some(IDLE),
                true,
            ))
            .expect("rule")
            .rule
            .expect("declaration");
        let mut wakeable = fixture.signals.wakeable();
        let _task = scheduler.start();
        assert_eq!(
            fixture.clock.advance_to_next_wake_within(IDLE).await,
            started + IDLE
        );
        fixture.lifecycle.until_pauses(1).await;
        until("the refused pause releases its fence", || {
            !fixture.activity.activity("model-a").fenced
        })
        .await;

        scheduler
            .delete(DeleteSchedulingRuleRequest {
                scheduling_rule_id: rule.scheduling_rule_id,
                expected_generation: rule.generation,
            })
            .expect("deleted rule");
        // The wakeable marker leaves the publication once a decision saw the rule gone.
        until_wakeable(&mut wakeable, &[]).await;
        fixture.lifecycle.refuse_pauses(false);
        scheduler
            .create(idle_rule_request(
                "Idle again",
                &["model-a"],
                Some(IDLE),
                true,
            ))
            .expect("rule");

        // Paused at once, not one recheck after the old rule's refused pause.
        assert_eq!(
            fixture.lifecycle.until_pauses(2).await,
            [
                ("model-a".to_owned(), started + IDLE),
                ("model-a".to_owned(), started + IDLE),
            ]
        );
    }

    fn candidates(deployment_ids: &[&str]) -> Vec<String> {
        deployment_ids.iter().map(|id| (*id).to_owned()).collect()
    }

    /// Waits for `handle` to end, as a held request does.
    async fn ended(mut handle: WakeHandle) -> WakeEnd {
        tokio::time::timeout(PROGRESS_DEADLINE, handle.ended())
            .await
            .expect("wake end deadline")
    }

    /// Follows `handle` beside the test, as a held request does, until it ends.
    fn wait_in_background(mut handle: WakeHandle) -> JoinHandle<WakeEnd> {
        tokio::spawn(async move { handle.ended().await })
    }

    async fn join(waiter: JoinHandle<WakeEnd>) -> WakeEnd {
        tokio::time::timeout(PROGRESS_DEADLINE, waiter)
            .await
            .expect("wake end deadline")
            .expect("waiting request")
    }

    fn member(
        deployment_id: &str,
        sleeping: bool,
        waking: bool,
        waiting_requests: u32,
    ) -> SchedulingRuleMemberStatus {
        SchedulingRuleMemberStatus {
            model_deployment_id: deployment_id.to_owned(),
            sleeping,
            waking,
            waiting_requests,
            pauses_at: None,
        }
    }

    /// Waits until the published wakeable deployments are exactly `expected`, and returns them.
    async fn until_wakeable(
        wakeable: &mut crate::scheduler::WakeableDeployments,
        expected: &[&str],
    ) -> Vec<String> {
        let reached = tokio::time::timeout(
            PROGRESS_DEADLINE,
            wakeable.until(|current| current.iter().eq(expected.iter().copied())),
        )
        .await;
        match reached {
            Ok(Some(current)) => current.iter().cloned().collect(),
            _ => panic!(
                "wakeable deployments never were {expected:?}; last: {:?}",
                wakeable.current()
            ),
        }
    }

    /// Polls `condition` until it holds.
    async fn until(description: &str, condition: impl Fn() -> bool) {
        let reached = tokio::time::timeout(PROGRESS_DEADLINE, async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert!(reached.is_ok(), "{description}");
    }

    /// Polls the scheduler's status of `deployment_id` until `expected` holds, and returns it.
    async fn until_member(
        scheduler: &ModelScheduler,
        deployment_id: &str,
        expected: impl Fn(&SchedulingRuleMemberStatus) -> bool,
    ) -> SchedulingRuleMemberStatus {
        let read = || {
            scheduler
                .list()
                .expect("rules")
                .into_iter()
                .flat_map(|view| view.members)
                .find(|member| member.model_deployment_id == deployment_id)
                .expect("rule member")
        };
        let reached = tokio::time::timeout(PROGRESS_DEADLINE, async {
            loop {
                let member = read();
                if expected(&member) {
                    return member;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        reached.unwrap_or_else(|_| panic!("member status not reached; last: {:?}", read()))
    }
}
