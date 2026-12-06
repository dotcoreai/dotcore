//! Admission that holds a request while a sleeping member of its route wakes.
//!
//! A request is admitted at once when any fallback group has a ready member for it; sleeping
//! members of earlier groups then get a background wake signal, so a sleeping primary comes
//! back. A route that waits for its sleeping members instead holds such a request, before
//! claiming any later member, for a wake of the first group with a member a wake could bring
//! back, and serves a ready later member when that hold ends without one. When no group has a
//! ready member, the router signals the model scheduler with the members that could serve the
//! request and holds the request until a member is ready, the wake ends without one, the wait
//! limit passes or the client goes away. Each admission attempt during the hold resolves the
//! route again, and a route change wakes the hold, so a route deleted or disabled meanwhile
//! admits nothing and one that stops waiting serves its ready member. The router never waits on
//! the scheduler or the inference controller, and a client going away never ends the wake.

use std::sync::Arc;

use dotcore_proto::dotcore::inference::v1::InferenceRoute;
use tokio::sync::watch;
use tracing::{debug, info};

use super::{
    cancellation::RequestCancellationReason,
    metrics::{HoldOutcome, RequestMeter},
    selection::{InferenceRouter, InferenceTargetLease, TargetSelectionError},
};
use crate::{
    inference::InferenceRequest, route_manager::CompiledRouteSnapshot, scheduler::WakeEnd,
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
    /// Admits one of a resolved route's ready members, holding the request while a sleeping
    /// member wakes when none is ready, or when the route waits for a sleeping member of a group
    /// before the ready one. The hold is measured on `meter` and ends early on `cancellation`.
    pub(crate) async fn admit_or_hold(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        cancellation: &mut watch::Receiver<Option<RequestCancellationReason>>,
        meter: &mut RequestMeter,
    ) -> Admission {
        let Some(wakes) = self.wakes() else {
            return self
                .admit_route(routes, route, request)
                .map_or_else(Admission::Refused, |lease| {
                    Admission::Admitted(Box::new(lease))
                });
        };
        // A route that waits for its sleeping members admits only up to the first group with one
        // a wake could bring back, so no later member is claimed before the hold.
        let mut waited_groups = self.waited_groups(&routes, &route, request);
        let waits = waited_groups.is_some();
        match self.admit_route_before(
            Arc::clone(&routes),
            Arc::clone(&route),
            request,
            waited_groups.unwrap_or(usize::MAX),
        ) {
            Ok(lease) => return self.admitted_waking_earlier(request, lease),
            Err(TargetSelectionError::Unavailable) => {}
            Err(error) => return Admission::Refused(error),
        }
        let candidates = self.wake_candidates(
            &routes,
            &route,
            request,
            waited_groups.unwrap_or(route.fallback_groups.len()),
        );
        if candidates.is_empty() {
            return Admission::Refused(TargetSelectionError::Unavailable);
        }

        let mut target_changes = wakes.target_changes.clone();
        let mut route_changes = self.route_changes();
        let mut wake = wakes.signals.wake(candidates);
        meter.hold_started();
        debug!(
            event_kind = "inference_request_held",
            route_name = %route.name,
            waits,
            "inference request held while a sleeping route member wakes",
        );
        let mut ended = None;
        let (admission, outcome) = loop {
            target_changes.mark_unchanged();
            if let Some(route_changes) = &mut route_changes {
                route_changes.mark_unchanged();
            }
            // The route may have changed during the hold: a deleted or disabled one stops
            // admitting, and admission counts against the current snapshot.
            let (routes, route) = match self.resolve_route(request) {
                Ok(resolved) => resolved,
                Err(error) => break (Admission::Refused(error), HoldOutcome::Unavailable),
            };
            match self.admit_route_before(
                Arc::clone(&routes),
                Arc::clone(&route),
                request,
                waited_groups.unwrap_or(usize::MAX),
            ) {
                Ok(lease) => break (Admission::Admitted(Box::new(lease)), HoldOutcome::Admitted),
                Err(TargetSelectionError::Unavailable) => {}
                Err(error) => break (Admission::Refused(error), HoldOutcome::Unavailable),
            }
            // A route that stopped waiting, or whose waited groups have no member left that a
            // wake could bring back, stops the hold so its ready member can serve.
            if waits {
                waited_groups = self.waited_groups(&routes, &route, request);
                if waited_groups.is_none() {
                    let end = ended.unwrap_or(WakeEnd::NotWakeable);
                    break (Admission::NotReady(end), HoldOutcome::Unavailable);
                }
            }
            // A wake that ended gets one admission attempt after it, then the request ends.
            if let Some(end) = ended {
                let outcome = match end {
                    WakeEnd::WaitLimit => HoldOutcome::TimedOut,
                    _ => HoldOutcome::Unavailable,
                };
                break (Admission::NotReady(end), outcome);
            }
            tokio::select! {
                end = wake.ended() => ended = Some(end),
                Ok(()) = target_changes.changed() => {}
                Some(Ok(())) = changed(&mut route_changes) => {}
                reason = cancellation.wait_for(Option::is_some) => {
                    let reason = reason
                        .ok()
                        .and_then(|reason| *reason)
                        .unwrap_or(RequestCancellationReason::ClientDisconnected);
                    break (Admission::Cancelled(reason), HoldOutcome::Cancelled);
                }
            }
        };
        meter.hold_ended(outcome);
        info!(
            event_kind = "inference_hold_ended",
            route_name = %route.name,
            outcome = outcome.as_str(),
            wake_end = ended.map(WakeEnd::as_str),
            waits,
            "inference request hold ended",
        );
        match admission {
            Admission::NotReady(end) if waits => self.admit_after_hold(request, end),
            admission => admission,
        }
    }

    /// Admits a request from its whole route after a hold for a sleeping member ended without
    /// it, so a ready member of a later group serves it; without one the request ends as the
    /// hold did.
    fn admit_after_hold(&self, request: &InferenceRequest, end: WakeEnd) -> Admission {
        let admission = self
            .resolve_route(request)
            .and_then(|(routes, route)| self.admit_route(routes, route, request));
        match admission {
            Ok(lease) => self.admitted_waking_earlier(request, lease),
            Err(TargetSelectionError::Unavailable) => Admission::NotReady(end),
            Err(error) => Admission::Refused(error),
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
        if earlier_groups > 0
            && let Some(wakes) = self.wakes()
        {
            wakes.signals.wake_in_background(self.wake_candidates(
                &lease.route_snapshot(),
                &lease.route(),
                request,
                earlier_groups,
            ));
        }
        Admission::Admitted(Box::new(lease))
    }
}

/// Waits until `changes`, when given, is marked changed; never completes without it.
async fn changed(
    changes: &mut Option<watch::Receiver<()>>,
) -> Option<Result<(), watch::error::RecvError>> {
    match changes {
        Some(changes) => Some(changes.changed().await),
        None => std::future::pending().await,
    }
}
