//! Initial admission for a route whose members are not all ready.
//!
//! A request can wait for a local wake or a friend readiness check, never both. A ready target
//! in the same fallback group wins. A route can serve from a later group immediately or hold
//! briefly for an earlier recovery, then try current serving targets without another wait.

use std::sync::Arc;

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::inference::v1::{InferenceRoute, SleepingMemberPolicy};
use tokio::sync::watch;
use tracing::{debug, info};

use super::{
    cancellation::RequestCancellationReason,
    metrics::{HoldOutcome, RequestMeter},
    selection::{
        InferenceRouter, InferenceTargetLease, Recovery, RouteSelector, TargetSelectionError,
        WaitedMember,
    },
};
use crate::{
    inference::InferenceRequest, route_manager::CompiledRouteSnapshot, serving_state::wake::WakeEnd,
};

/// How a request's admission ended, after any hold.
pub(crate) enum Admission {
    /// A ready member was admitted.
    Admitted(Box<InferenceTargetLease>),

    /// The route refused the request, as admission without a hold does.
    Refused(TargetSelectionError),

    /// No member became ready while the request was held.
    NotReady(WakeEnd),

    /// The client went away or the request ran out of time while held.
    Cancelled(RequestCancellationReason),
}

impl InferenceRouter {
    /// Admits a ready member, or follows one recovery selected by the route's preference.
    /// A held request rechecks its route and the current serving targets before admission.
    pub(crate) async fn admit_or_hold(
        &self,
        mut routes: Arc<CompiledRouteSnapshot>,
        mut route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        selector: RouteSelector<'_>,
        cancellation: &mut watch::Receiver<Option<RequestCancellationReason>>,
        meter: &mut RequestMeter,
    ) -> Admission {
        let (route_waits, recovery, group_limit) = loop {
            if let Some(reason) = *cancellation.borrow() {
                return Admission::Cancelled(reason);
            }
            if !self.is_current_snapshot(&routes) {
                (routes, route) =
                    match self.resolve_held_route(request, selector, (&routes, &route)) {
                        Ok(resolved) => resolved,
                        Err(error) => return Admission::Refused(error),
                    };
            }
            let waits = route.sleeping_member_policy() == SleepingMemberPolicy::WaitForWake;
            let mut recovery = if waits {
                tokio::select! {
                    biased;
                    reason = cancelled(cancellation) => return Admission::Cancelled(reason),
                    recovery = self.first_recovery(&routes, &route, request, None, selector) => recovery,
                }
            } else {
                None
            };
            if !self.is_current_snapshot(&routes) {
                continue;
            }
            let group_limit = recovery.as_ref().map(Recovery::group_count);
            match self.admit_route_up_to(
                Arc::clone(&routes),
                Arc::clone(&route),
                request,
                group_limit,
                selector,
            ) {
                Ok(lease) => {
                    return self
                        .admitted_recovering_earlier(request, lease, selector, cancellation)
                        .await;
                }
                Err(TargetSelectionError::Unavailable) => {}
                Err(error) => return Admission::Refused(error),
            }

            if !waits {
                recovery = tokio::select! {
                    biased;
                    reason = cancelled(cancellation) => return Admission::Cancelled(reason),
                    recovery = self.first_recovery(&routes, &route, request, None, selector) => recovery,
                };
                if !self.is_current_snapshot(&routes) {
                    continue;
                }
            }
            break (waits, recovery, group_limit);
        };
        let (candidates, held_for) = match &recovery {
            Some(Recovery::Refresh { .. }) => (Vec::new(), None),
            local => {
                let candidates = self.wake_candidates(&routes, &route, request, group_limit);
                if candidates.is_empty() {
                    return Admission::Refused(TargetSelectionError::Unavailable);
                }
                let held_for = match local {
                    Some(Recovery::Wake(member)) if route_waits => {
                        Some(member.deployment_id.clone())
                    }
                    _ => None,
                };
                (candidates, held_for)
            }
        };

        meter.hold_started();
        debug!(
            event_kind = "inference_request_held",
            route_name = %route.name,
            waits = route_waits,
            "inference request held while a route member becomes ready",
        );
        let (admission, outcome, wake_end) = match recovery {
            Some(Recovery::Refresh { member, generation }) => {
                let (admission, outcome) = self
                    .hold_for_refresh(
                        &routes,
                        &route,
                        (member, generation),
                        request,
                        selector,
                        cancellation,
                    )
                    .await;
                (admission, outcome, None)
            }
            _ => {
                self.hold_until_admitted(
                    (&routes, &route),
                    candidates,
                    held_for,
                    request,
                    selector,
                    cancellation,
                )
                .await
            }
        };
        meter.hold_ended(outcome);
        info!(
            event_kind = "inference_hold_ended",
            route_name = %route.name,
            outcome = outcome.as_str(),
            wake_end = wake_end.map(WakeEnd::as_str),
            waits = route_waits,
            "inference request hold ended",
        );
        admission
    }

    /// Serves a ready fallback immediately and at most signals the first earlier recovery.
    async fn admitted_recovering_earlier(
        &self,
        request: &InferenceRequest,
        lease: InferenceTargetLease,
        selector: RouteSelector<'_>,
        cancellation: &watch::Receiver<Option<RequestCancellationReason>>,
    ) -> Admission {
        let earlier_groups = lease.fallback_group_index();
        if earlier_groups == 0 {
            return Admission::Admitted(Box::new(lease));
        }
        let routes = lease.route_snapshot();
        let route = lease.route();
        let recovery = self
            .first_recovery(&routes, &route, request, Some(earlier_groups), selector)
            .await;
        if let Some(reason) = *cancellation.borrow() {
            return Admission::Cancelled(reason);
        }
        match recovery {
            Some(Recovery::Refresh { member, generation }) => {
                drop(self.request_refresh(&routes, &member, generation).await);
                Admission::Admitted(Box::new(lease))
            }
            _ => self.admitted_waking_earlier(request, lease),
        }
    }

    /// Follows one requested verification. A route change, timeout, or completed check gets a
    /// fresh admission attempt but never starts another wait or signals another recovery.
    async fn hold_for_refresh(
        &self,
        routes: &Arc<CompiledRouteSnapshot>,
        route: &InferenceRoute,
        (member, generation): (WaitedMember, u64),
        request: &InferenceRequest,
        selector: RouteSelector<'_>,
        cancellation: &mut watch::Receiver<Option<RequestCancellationReason>>,
    ) -> (Admission, HoldOutcome) {
        let mut target_changes = self.wakes().target_changes.clone();
        let mut route_changes = self.route_changes();
        let slot = self
            .wakes()
            .signals
            .reserve_refresh(&ModelDeploymentId(member.deployment_id.clone()));
        let mut ended = if slot.is_none() {
            Some(HoldOutcome::Unavailable)
        } else {
            None
        };
        let mut refresh = if let Some(slot) = &slot {
            tokio::select! {
                biased;
                reason = cancelled(cancellation) => return (Admission::Cancelled(reason), HoldOutcome::Cancelled),
                () = slot.timed_out() => {
                    ended = Some(HoldOutcome::TimedOut);
                    None
                }
                refresh = self.request_refresh(routes, &member, generation) => refresh,
            }
        } else {
            None
        };
        if refresh.is_none() {
            ended.get_or_insert(HoldOutcome::Unavailable);
        }

        loop {
            if let Some(reason) = *cancellation.borrow() {
                return (Admission::Cancelled(reason), HoldOutcome::Cancelled);
            }
            target_changes.mark_unchanged();
            route_changes.mark_unchanged();
            let (current, resolved) =
                match self.resolve_held_route(request, selector, (routes, route)) {
                    Ok(resolved) => resolved,
                    Err(error) => return (Admission::Refused(error), HoldOutcome::Unavailable),
                };
            let group = self.refresh_group(&current, &resolved, request, &member);
            if group.is_none() {
                ended.get_or_insert(HoldOutcome::Unavailable);
            }
            let waits = resolved.sleeping_member_policy() == SleepingMemberPolicy::WaitForWake;
            let limit = if waits && ended.is_none() {
                group
            } else {
                None
            };
            match self.admit_route_up_to(current, resolved, request, limit, selector) {
                Ok(lease) => {
                    let outcome = if group.is_some_and(|group| lease.fallback_group_index() < group)
                    {
                        HoldOutcome::Admitted
                    } else {
                        HoldOutcome::Fallback
                    };
                    return (Admission::Admitted(Box::new(lease)), outcome);
                }
                Err(TargetSelectionError::Unavailable) => {}
                Err(error) => return (Admission::Refused(error), HoldOutcome::Unavailable),
            }
            if let Some(outcome) = ended {
                return (
                    Admission::Refused(TargetSelectionError::Unavailable),
                    outcome,
                );
            }

            let refresh = refresh.as_mut().expect("pending refresh");
            let slot = slot.as_ref().expect("counted waiter");
            tokio::select! {
                biased;
                reason = cancelled(cancellation) => return (Admission::Cancelled(reason), HoldOutcome::Cancelled),
                () = slot.timed_out() => ended = Some(HoldOutcome::TimedOut),
                () = refresh => ended = Some(HoldOutcome::Unavailable),
                Ok(()) = target_changes.changed() => {}
                Ok(()) = route_changes.changed() => {}
            }
        }
    }

    /// Rechecks a held request against its original route and the latest targets. A deleted or
    /// disabled route stops admitting. A new preferred sleeping member can receive a wake, and a
    /// route that stops waiting admits from every group.
    async fn hold_until_admitted(
        &self,
        origin: (&CompiledRouteSnapshot, &InferenceRoute),
        candidates: Vec<ModelDeploymentId>,
        mut held_for: Option<String>,
        request: &InferenceRequest,
        selector: RouteSelector<'_>,
        cancellation: &mut watch::Receiver<Option<RequestCancellationReason>>,
    ) -> (Admission, HoldOutcome, Option<WakeEnd>) {
        let wakes = self.wakes();
        let mut target_changes = wakes.target_changes.clone();
        let mut route_changes = self.route_changes();
        let mut wake = wakes.signals.wake(candidates);
        let mut wake_end = None;
        loop {
            target_changes.mark_unchanged();
            route_changes.mark_unchanged();

            let (routes, route) = match self.resolve_held_route(request, selector, origin) {
                Ok(resolved) => resolved,
                Err(error) => {
                    return (
                        Admission::Refused(error),
                        HoldOutcome::Unavailable,
                        wake_end,
                    );
                }
            };

            // A new signal restarts the wait limit, so only a newly waited member gets one; a
            // route that stopped waiting keeps the wake it has.
            let waited = self.waited_member(&routes, &route, request);
            if let Some(member) = &waited
                && held_for.as_ref() != Some(&member.deployment_id)
            {
                debug!(
                    event_kind = "inference_hold_waits_for_another_member",
                    route_name = %route.name,
                    deployment_id = %member.deployment_id,
                    "held inference request waits for another sleeping route member",
                );
                wake = wakes.signals.wake(self.wake_candidates(
                    &routes,
                    &route,
                    request,
                    Some(member.group_count),
                ));
                held_for = Some(member.deployment_id.clone());
                wake_end = None;
            }
            let group_limit = waited.as_ref().map(|member| member.group_count);
            match self.admit_route_up_to(
                Arc::clone(&routes),
                Arc::clone(&route),
                request,
                group_limit,
                selector,
            ) {
                Ok(lease) => {
                    return (
                        Admission::Admitted(Box::new(lease)),
                        HoldOutcome::Admitted,
                        wake_end,
                    );
                }
                Err(TargetSelectionError::Unavailable) => {}
                Err(error) => {
                    return (
                        Admission::Refused(error),
                        HoldOutcome::Unavailable,
                        wake_end,
                    );
                }
            }

            // A wake that ended gets one admission attempt after it, then the hold ends.
            if let Some(end) = wake_end {
                let (admission, outcome) = if waited.is_some() {
                    self.admit_after_hold(routes, route, request, end, selector)
                } else {
                    (Admission::NotReady(end), ended_outcome(end))
                };
                return (admission, outcome, wake_end);
            }

            tokio::select! {
                end = wake.ended() => wake_end = Some(end),
                Ok(()) = target_changes.changed() => {}
                Ok(()) = route_changes.changed() => {}
                reason = cancellation.wait_for(Option::is_some) => {
                    let reason = reason
                        .ok()
                        .and_then(|reason| *reason)
                        .unwrap_or(RequestCancellationReason::ClientDisconnected);
                    return (Admission::Cancelled(reason), HoldOutcome::Cancelled, wake_end);
                }
            }
        }
    }

    /// Admits a request from its whole route after a hold for a sleeping member ended with
    /// `end` without it, so a ready member of a later group serves it and the hold records that
    /// it fell back; without one the request ends as the hold did.
    fn admit_after_hold(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        end: WakeEnd,
        selector: RouteSelector<'_>,
    ) -> (Admission, HoldOutcome) {
        match self.admit_route_up_to(routes, route, request, None, selector) {
            Ok(lease) => (
                self.admitted_waking_earlier(request, lease),
                HoldOutcome::Fallback,
            ),
            Err(TargetSelectionError::Unavailable) => {
                (Admission::NotReady(end), ended_outcome(end))
            }
            Err(error) => (Admission::Refused(error), ended_outcome(end)),
        }
    }

    /// Admits `lease`, signalling a background wake for the sleeping members of the fallback
    /// groups before its own, so a sleeping primary comes back.
    fn admitted_waking_earlier(
        &self,
        request: &InferenceRequest,
        lease: InferenceTargetLease,
    ) -> Admission {
        let earlier_groups = lease.fallback_group_index();
        if earlier_groups > 0 {
            self.wakes()
                .signals
                .wake_in_background(self.wake_candidates(
                    &lease.route_snapshot(),
                    &lease.route(),
                    request,
                    Some(earlier_groups),
                ));
        }
        Admission::Admitted(Box::new(lease))
    }
}

async fn cancelled(
    cancellation: &mut watch::Receiver<Option<RequestCancellationReason>>,
) -> RequestCancellationReason {
    cancellation
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|reason| *reason)
        .unwrap_or(RequestCancellationReason::ClientDisconnected)
}

/// The hold outcome of a wake that ended without a ready member.
fn ended_outcome(end: WakeEnd) -> HoldOutcome {
    match end {
        WakeEnd::WaitLimit => HoldOutcome::TimedOut,
        _ => HoldOutcome::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    mod friend_refresh;

    use std::{task::Poll, time::Duration};

    use dotcore_domain::{
        clock::VirtualClock,
        timing::{SchedulingTiming, Timing},
    };
    use dotcore_observability::{
        RecentRequestState,
        test_support::{CapturingRecorder, CapturingRequestRecorder},
    };
    use dotcore_proto::dotcore::inference::v1::{
        DeleteRouteRequest, FallbackGroup, FallbackGroupSelection, ReplaceRouteRequest,
        SleepingMemberPolicy,
    };
    use futures_util::FutureExt;

    use super::*;
    use crate::serving_state::deployment_id_for_test;
    use crate::{
        router::{
            metrics::{REQUEST_WAIT, RequestOutcome, RouterMetrics},
            selection::test_support::{RoutingFixture, group, request},
        },
        serving_state::{
            activity::CloseOwner,
            node_target_for_test,
            wake::{WakeInbox, WakeSignals, wake_channel},
        },
    };

    #[tokio::test]
    async fn a_request_for_a_swap_closed_member_is_held_until_it_is_back() {
        let (signals, _inbox) = wake_channel(
            Arc::new(VirtualClock::starting_at(std::time::UNIX_EPOCH)),
            Timing::test().scheduling,
        );
        let routing = RoutingFixture::kinds();
        let router = routing.router_waking_through(signals);
        routing
            .publisher
            .replace_node_targets(vec![node_target_for_test("chat-model", &"b".repeat(64))]);
        let admitted = routing
            .activity
            .claim_for_test(&deployment_id_for_test("chat-model"));
        routing
            .activity
            .close(&deployment_id_for_test("chat-model"), CloseOwner::Swap)
            .expect("swap close");
        let mut held = HeldRequest::new("chat-only");
        let mut admission = std::pin::pin!(held.admit(&router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());

        // The member drains and pauses; the swap then reopens it and its wake brings it back.
        drop(admitted);
        routing.publisher.replace_node_targets(vec![]);
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert_eq!(
            routing
                .activity
                .activity(&deployment_id_for_test("chat-model"))
                .in_flight,
            0
        );

        routing
            .activity
            .reopen(&deployment_id_for_test("chat-model"), CloseOwner::Swap);
        routing
            .publisher
            .replace_node_targets(vec![node_target_for_test("chat-model", &"b".repeat(64))]);
        let lease = admitted_lease(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "chat-model");
        assert_eq!(
            routing
                .activity
                .activity(&deployment_id_for_test("chat-model"))
                .in_flight,
            1
        );
    }

    #[tokio::test]
    async fn a_waiting_route_holds_for_its_sleeping_primary_and_serves_it_once_awake() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let mut held = HeldRequest::new("waits");
        let mut admission = std::pin::pin!(held.admit(&fixture.router));

        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert_eq!(
            fixture.in_flight(),
            (0, 0),
            "no member is claimed while held"
        );
        assert_eq!(
            fixture.inbox.wake_next_held_for_test(),
            Some(vec![deployment_id_for_test("primary")])
        );
        assert_eq!(
            fixture.inbox.wake_next_held_for_test(),
            None,
            "one wake signal"
        );
        assert!(futures_util::poll!(admission.as_mut()).is_pending());

        fixture.ready(&["primary", "fallback"]);
        let lease = admitted_lease(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "primary");
        assert_eq!(fixture.in_flight(), (1, 0));
        assert_eq!(
            fixture.inbox.background_for_test(),
            [] as [Vec<ModelDeploymentId>; 0]
        );
    }

    #[tokio::test]
    async fn a_waiting_route_serves_its_fallback_when_the_wake_fails_or_times_out() {
        let timing = Timing::test().scheduling;
        for wait_limit_passes in [false, true] {
            let mut fixture = SleepingPrimary::new(timing, true);
            let mut held = HeldRequest::new("waits");
            let mut admission = std::pin::pin!(held.admit(&fixture.router));
            assert!(futures_util::poll!(admission.as_mut()).is_pending());
            assert_eq!(
                fixture.inbox.wake_next_held_for_test(),
                Some(vec![deployment_id_for_test("primary")])
            );
            assert!(futures_util::poll!(admission.as_mut()).is_pending());

            if wait_limit_passes {
                fixture.clock.advance(timing.wait_limit);
            } else {
                fixture
                    .inbox
                    .end_wake_for_test(&deployment_id_for_test("primary"), WakeEnd::Failed);
            }
            let lease = admitted_lease(futures_util::poll!(admission));
            assert_eq!(
                lease.deployment_id(),
                "fallback",
                "wait limit passes: {wait_limit_passes}"
            );
            assert_eq!(fixture.in_flight(), (0, 1));
            // A failed wake is signalled again in the background; one still going isn't.
            let background = if wait_limit_passes {
                vec![]
            } else {
                vec![vec![deployment_id_for_test("primary")]]
            };
            assert_eq!(fixture.inbox.background_for_test(), background);
        }
    }

    #[tokio::test]
    async fn a_wait_its_fallback_answered_is_measured_apart_from_one_that_timed_out() {
        let timing = Timing::test().scheduling;
        let fixture = SleepingPrimary::new(timing, true);
        let (metrics, recorder, requests) = fixture.metrics();
        let wait_past_the_limit = |held: &mut HeldRequest| {
            let mut admission = Box::pin(held.admit(&fixture.router));
            assert!(admission.as_mut().now_or_never().is_none());
            fixture.clock.advance(timing.wait_limit);
            admission.now_or_never().expect("hold ended")
        };

        let mut answered = HeldRequest::metered("waits", &metrics);
        let lease = admitted_lease(Poll::Ready(wait_past_the_limit(&mut answered)));
        assert_eq!(lease.deployment_id(), "fallback");
        answered.meter.admitted();
        answered.meter.start_attempt(lease.target(), 0);
        drop(lease);
        fixture.ready(&[]);
        let mut unanswered = HeldRequest::metered("waits", &metrics);
        let admission = wait_past_the_limit(&mut unanswered);
        let HeldRequest { meter, .. } = unanswered;
        meter.finish(RequestOutcome::TimedOutWaiting);

        assert!(
            matches!(admission, Admission::NotReady(WakeEnd::WaitLimit)),
            "nothing ready after the wait limit"
        );
        assert_eq!(hold_outcomes(&recorder), ["fallback", "timed_out"]);
        // Each request shows as waiting while held, keeps its wait once it ends, and starts its
        // elapsed time after it.
        let waited = Some(timing.wait_limit);
        let fallback = Some("fallback");
        assert_eq!(
            requests
                .rows()
                .iter()
                .map(|row| (
                    row.key.request_id.as_str(),
                    row.key.attempt,
                    row.state,
                    row.waited,
                    row.elapsed,
                    row.model_deployment_id.as_deref(),
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "0000000000000001",
                    0,
                    RecentRequestState::Waiting,
                    None,
                    None,
                    None
                ),
                (
                    "0000000000000001",
                    1,
                    RecentRequestState::Processing,
                    None,
                    None,
                    fallback
                ),
                (
                    "0000000000000001",
                    0,
                    RecentRequestState::Processing,
                    waited,
                    None,
                    fallback
                ),
                (
                    "0000000000000002",
                    0,
                    RecentRequestState::Waiting,
                    None,
                    None,
                    None
                ),
                (
                    "0000000000000002",
                    0,
                    RecentRequestState::TimedOutWaiting,
                    waited,
                    Some(Duration::ZERO),
                    None
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_waiting_route_serves_its_fallback_at_once_when_too_many_requests_wait() {
        let mut fixture = SleepingPrimary::new(
            SchedulingTiming {
                waiting_requests_total: 1,
                ..Timing::test().scheduling
            },
            true,
        );
        let _waiting = fixture.signals.wake(vec![deployment_id_for_test("spare")]);
        let mut held = HeldRequest::new("waits");

        let lease = admitted_lease(futures_util::poll!(std::pin::pin!(
            held.admit(&fixture.router)
        )));
        assert_eq!(lease.deployment_id(), "fallback");
        assert_eq!(fixture.in_flight(), (0, 1));
        assert_eq!(
            fixture.inbox.wake_next_held_for_test(),
            Some(vec![deployment_id_for_test("spare")]),
            "only the other deployment's wake was signalled for a held request"
        );
        assert_eq!(fixture.inbox.wake_next_held_for_test(), None);
        assert_eq!(
            fixture.inbox.background_for_test(),
            [vec![deployment_id_for_test("primary")]],
            "the primary still wakes in the background"
        );
    }

    #[tokio::test]
    async fn a_waiting_route_serves_its_fallback_at_once_when_the_primary_is_not_wakeable() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, false);
        let mut held = HeldRequest::new("waits");

        let lease = admitted_lease(futures_util::poll!(std::pin::pin!(
            held.admit(&fixture.router)
        )));
        assert_eq!(lease.deployment_id(), "fallback");
        assert_eq!(fixture.inbox.wake_next_held_for_test(), None);
        assert_eq!(
            fixture.inbox.background_for_test(),
            [] as [Vec<ModelDeploymentId>; 0]
        );
    }

    #[tokio::test]
    async fn a_route_using_the_ready_member_wakes_its_primary_in_background() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let mut held = HeldRequest::new("uses-ready");

        let lease = admitted_lease(futures_util::poll!(std::pin::pin!(
            held.admit(&fixture.router)
        )));
        assert_eq!(lease.deployment_id(), "fallback");
        assert_eq!(fixture.inbox.wake_next_held_for_test(), None);
        assert_eq!(
            fixture.inbox.background_for_test(),
            [vec![deployment_id_for_test("primary")]]
        );
    }

    #[tokio::test]
    async fn a_waiting_route_serves_a_ready_member_of_the_sleeping_members_group_at_once() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let mut held = HeldRequest::new("same-group");

        let lease = admitted_lease(futures_util::poll!(std::pin::pin!(
            held.admit(&fixture.router)
        )));
        assert_eq!(lease.deployment_id(), "fallback");
        assert_eq!(fixture.inbox.wake_next_held_for_test(), None);
        assert_eq!(
            fixture.inbox.background_for_test(),
            [] as [Vec<ModelDeploymentId>; 0]
        );
    }

    #[tokio::test]
    async fn requests_falling_back_after_a_hold_take_turns_in_a_round_robin_fallback_group() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        fixture.ready(&["fallback", "spare"]);
        let mut served = Vec::new();
        for _ in 0..4 {
            let mut held = HeldRequest::new("waits-round-robin");
            let mut admission = std::pin::pin!(held.admit(&fixture.router));
            assert!(futures_util::poll!(admission.as_mut()).is_pending());
            assert_eq!(
                fixture.inbox.wake_next_held_for_test(),
                Some(vec![deployment_id_for_test("primary")])
            );
            fixture
                .inbox
                .end_wake_for_test(&deployment_id_for_test("primary"), WakeEnd::Failed);
            served.push(
                admitted_lease(futures_util::poll!(admission))
                    .deployment_id()
                    .to_owned(),
            );
        }

        assert_eq!(served, ["fallback", "spare", "fallback", "spare"]);
    }

    #[tokio::test]
    async fn a_client_going_away_during_a_hold_for_its_primary_ends_the_request() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let mut held = HeldRequest::new("waits");
        let cancel = held.cancel.clone();
        let mut admission = std::pin::pin!(held.admit(&fixture.router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert!(fixture.inbox.wake_next_held_for_test().is_some());

        cancel.send_replace(Some(RequestCancellationReason::ClientDisconnected));

        assert!(matches!(
            futures_util::poll!(admission),
            Poll::Ready(Admission::Cancelled(
                RequestCancellationReason::ClientDisconnected
            ))
        ));
        assert_eq!(fixture.in_flight(), (0, 0));
    }

    #[tokio::test]
    async fn a_route_deleted_or_disabled_during_a_hold_for_its_primary_admits_nothing() {
        for deleted in [true, false] {
            let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
            let mut held = HeldRequest::new("waits");
            let mut admission = std::pin::pin!(held.admit(&fixture.router));
            assert!(futures_util::poll!(admission.as_mut()).is_pending());
            assert!(fixture.inbox.wake_next_held_for_test().is_some());

            if deleted {
                let route = fixture.route("waits");
                fixture
                    .routing
                    .routes
                    .delete(DeleteRouteRequest {
                        inference_route_id: route.inference_route_id,
                        expected_generation: route.generation,
                    })
                    .expect("deleted route");
            } else {
                fixture.replace_route("waits", |route| route.enabled = false);
            }

            assert!(
                matches!(
                    futures_util::poll!(admission),
                    Poll::Ready(Admission::Refused(TargetSelectionError::NotFound))
                ),
                "deleted: {deleted}"
            );
            assert_eq!(fixture.in_flight(), (0, 0));
        }
    }

    #[tokio::test]
    async fn a_route_that_stops_waiting_during_a_hold_serves_its_ready_fallback() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let mut held = HeldRequest::new("waits");
        let mut admission = std::pin::pin!(held.admit(&fixture.router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert!(fixture.inbox.wake_next_held_for_test().is_some());

        fixture.replace_route("waits", |route| {
            route.sleeping_member_policy = SleepingMemberPolicy::UseReady as i32;
        });

        let lease = admitted_lease(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "fallback");
    }

    #[tokio::test]
    async fn a_route_that_stops_waiting_during_a_hold_with_nothing_ready_keeps_holding() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        fixture.ready(&[]);
        let mut held = HeldRequest::new("waits");
        let mut admission = std::pin::pin!(held.admit(&fixture.router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert!(fixture.inbox.wake_next_held_for_test().is_some());

        fixture.replace_route("waits", |route| {
            route.sleeping_member_policy = SleepingMemberPolicy::UseReady as i32;
        });

        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert_eq!(
            fixture.inbox.wake_next_held_for_test(),
            None,
            "the hold keeps its wake"
        );
        fixture.ready(&["primary"]);
        let lease = admitted_lease(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "primary");
    }

    #[tokio::test]
    async fn a_held_request_wakes_the_member_its_route_waits_for_after_a_change() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        fixture
            .signals
            .publish_wakeable_for_test(&["primary", "spare"]);
        let mut held = HeldRequest::new("waits");
        let mut admission = std::pin::pin!(held.admit(&fixture.router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert_eq!(
            fixture.inbox.wake_next_held_for_test(),
            Some(vec![deployment_id_for_test("primary")])
        );

        fixture.replace_route("waits", |route| {
            route.fallback_groups = vec![single("spare"), single("fallback")];
        });

        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert_eq!(
            fixture.inbox.wake_next_held_for_test(),
            Some(vec![deployment_id_for_test("spare")])
        );
        fixture.ready(&["spare", "fallback"]);
        let lease = admitted_lease(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "spare");
    }

    #[tokio::test]
    async fn a_wait_past_its_limit_while_its_route_stops_waiting_is_measured_as_timed_out() {
        let timing = Timing::test().scheduling;
        let mut fixture = SleepingPrimary::new(timing, true);
        fixture.ready(&[]);
        let (metrics, recorder, _) = fixture.metrics();
        let mut held = HeldRequest::metered("waits", &metrics);
        let mut admission = std::pin::pin!(held.admit(&fixture.router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert!(fixture.inbox.wake_next_held_for_test().is_some());

        fixture.replace_route("waits", |route| {
            route.sleeping_member_policy = SleepingMemberPolicy::UseReady as i32;
        });
        fixture.clock.advance(timing.wait_limit);

        assert!(matches!(
            futures_util::poll!(admission),
            Poll::Ready(Admission::NotReady(WakeEnd::WaitLimit))
        ));
        assert_eq!(hold_outcomes(&recorder), ["timed_out"]);
    }

    #[tokio::test]
    async fn a_held_request_is_served_by_a_group_added_to_its_route_during_the_hold() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let mut held = HeldRequest::new("primary-only");
        let mut admission = std::pin::pin!(held.admit(&fixture.router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert!(fixture.inbox.wake_next_held_for_test().is_some());

        fixture.replace_route("primary-only", |route| {
            route.fallback_groups.push(single("fallback"));
        });

        let lease = admitted_lease(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "fallback");
    }

    /// Chat models `primary`, `fallback` and `spare` with the fallback ready and the primary
    /// asleep, on a router that wakes members through a wake channel the test answers as the
    /// scheduler. Its routes, in declaration order: `waits-round-robin`, which waits, with
    /// `fallback` and `spare` in round robin after the primary; `primary-only`; `waits` and
    /// `uses-ready`, the primary then the fallback; and `same-group`, which waits, with both in
    /// one round-robin group.
    struct SleepingPrimary {
        routing: RoutingFixture,
        router: InferenceRouter,
        signals: WakeSignals,
        inbox: WakeInbox,
        clock: VirtualClock,
    }

    impl SleepingPrimary {
        /// Publishes the primary as wakeable when `wakeable`.
        fn new(timing: SchedulingTiming, wakeable: bool) -> Self {
            let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
            let (signals, inbox) = wake_channel(Arc::new(clock.clone()), timing);
            if wakeable {
                signals.publish_wakeable_for_test(&["primary"]);
            }
            let routing = RoutingFixture::over(
                &crate::test_support::routed_site(&["primary", "fallback", "spare"]),
                [
                    (
                        "waits-round-robin",
                        vec![
                            single("primary"),
                            group(FallbackGroupSelection::RoundRobin, &["fallback", "spare"]),
                        ],
                        SleepingMemberPolicy::WaitForWake,
                    ),
                    (
                        "primary-only",
                        vec![single("primary")],
                        SleepingMemberPolicy::Unspecified,
                    ),
                    (
                        "waits",
                        vec![single("primary"), single("fallback")],
                        SleepingMemberPolicy::WaitForWake,
                    ),
                    (
                        "uses-ready",
                        vec![single("primary"), single("fallback")],
                        SleepingMemberPolicy::UseReady,
                    ),
                    (
                        "same-group",
                        vec![group(
                            FallbackGroupSelection::RoundRobin,
                            &["primary", "fallback"],
                        )],
                        SleepingMemberPolicy::WaitForWake,
                    ),
                ],
            );
            let router = routing.router_waking_through(signals.clone());
            let fixture = Self {
                routing,
                router,
                signals,
                inbox,
                clock,
            };
            fixture.ready(&["fallback"]);
            fixture
        }

        /// Makes exactly `deployment_ids` ready.
        fn ready(&self, deployment_ids: &[&str]) {
            self.routing.publisher.replace_node_targets(
                deployment_ids
                    .iter()
                    .map(|deployment_id| node_target_for_test(deployment_id, &"b".repeat(64)))
                    .collect(),
            );
        }

        /// The current declaration of route `name`.
        fn route(&self, name: &str) -> InferenceRoute {
            self.routing
                .routes
                .snapshot()
                .routes()
                .iter()
                .find(|route| route.name == name)
                .cloned()
                .expect("declared route")
        }

        /// Replaces route `name` with its current declaration as `change` leaves it.
        fn replace_route(&self, name: &str, change: impl FnOnce(&mut ReplaceRouteRequest)) {
            let route = self.route(name);
            let mut replacement = ReplaceRouteRequest {
                inference_route_id: route.inference_route_id,
                expected_generation: route.generation,
                name: route.name,
                enabled: route.enabled,
                fallback_groups: route.fallback_groups,
                sleeping_member_policy: route.sleeping_member_policy,
                ..Default::default()
            };
            change(&mut replacement);
            self.routing
                .routes
                .replace(replacement)
                .expect("replaced route");
        }

        /// Router metrics on the fixture's clock, and the recorders that capture their samples
        /// and request rows.
        fn metrics(
            &self,
        ) -> (
            RouterMetrics,
            Arc<CapturingRecorder>,
            Arc<CapturingRequestRecorder>,
        ) {
            let recorder = Arc::new(CapturingRecorder::default());
            let requests = Arc::new(CapturingRequestRecorder::default());
            let metrics = RouterMetrics::start(
                Arc::clone(&recorder) as Arc<dyn dotcore_observability::MetricRecorder>,
                Arc::clone(&requests) as Arc<dyn dotcore_observability::RecentRequestRecorder>,
                Arc::new(self.clock.clone()),
                None,
                None,
            );
            (metrics, recorder, requests)
        }

        /// Requests in flight on the primary and the fallback.
        fn in_flight(&self) -> (usize, usize) {
            let in_flight = |deployment_id| self.routing.activity.activity(deployment_id).in_flight;
            (
                in_flight(&deployment_id_for_test("primary")),
                in_flight(&deployment_id_for_test("fallback")),
            )
        }
    }

    /// A chat request with the client cancellation and the meter a connection holds it with.
    struct HeldRequest {
        request: InferenceRequest,
        cancel: watch::Sender<Option<RequestCancellationReason>>,
        cancellation: watch::Receiver<Option<RequestCancellationReason>>,
        meter: RequestMeter,
    }

    impl HeldRequest {
        /// An unmetered request for route `model_id`.
        fn new(model_id: &str) -> Self {
            let request = request(model_id);
            let (cancel, cancellation) = watch::channel(None);
            Self {
                meter: RequestMeter::unmetered(request.kind()),
                request,
                cancel,
                cancellation,
            }
        }

        /// A request for route `model_id` measured on `metrics`.
        fn metered(model_id: &str, metrics: &RouterMetrics) -> Self {
            let mut held = Self::new(model_id);
            held.meter = metrics.meter(held.request.kind(), held.request.streams());
            held
        }

        /// Admits the request on `router`, holding it as a connection does.
        fn admit<'a>(
            &'a mut self,
            router: &'a InferenceRouter,
        ) -> impl Future<Output = Admission> + 'a {
            let (routes, route) = router
                .resolve_route(&self.request, RouteSelector::Named)
                .expect("route");
            self.meter.resolved(&route.inference_route_id);
            router.admit_or_hold(
                routes,
                route,
                &self.request,
                RouteSelector::Named,
                &mut self.cancellation,
                &mut self.meter,
            )
        }
    }

    /// The lease of an ended admission that admitted; any other end fails the test.
    fn admitted_lease(admission: Poll<Admission>) -> Box<InferenceTargetLease> {
        match admission {
            Poll::Ready(Admission::Admitted(lease)) => lease,
            Poll::Ready(Admission::Refused(error)) => panic!("refused: {error:?}"),
            Poll::Ready(Admission::NotReady(end)) => panic!("not ready: {end:?}"),
            Poll::Ready(Admission::Cancelled(reason)) => panic!("cancelled: {reason:?}"),
            Poll::Pending => panic!("still held"),
        }
    }

    /// The outcome of every hold `recorder` measured, in order.
    fn hold_outcomes(recorder: &CapturingRecorder) -> Vec<String> {
        recorder
            .records()
            .iter()
            .filter(|record| record.metric == REQUEST_WAIT)
            .filter_map(|record| record.labels.get("outcome").map(str::to_owned))
            .collect()
    }

    /// A fallback group of the one member `deployment_id`.
    fn single(deployment_id: &str) -> FallbackGroup {
        group(FallbackGroupSelection::Single, &[deployment_id])
    }
}
