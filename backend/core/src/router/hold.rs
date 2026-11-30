//! Admission that holds a request while a sleeping member of its route wakes.
//!
//! A request is admitted at once when any fallback group has a ready member for it; sleeping
//! members of earlier groups then get a background wake signal, so a sleeping primary comes
//! back. When no group has one, the router signals the model scheduler with the members that
//! could serve the request and holds the request until a member is ready, the wake ends without
//! one, the wait limit passes or the client goes away. Each admission attempt during the hold
//! resolves the route again, so a route deleted or disabled meanwhile admits nothing. The router
//! never waits on the scheduler or the inference controller, and a client going away never ends
//! the wake.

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
    /// member wakes when none is ready. The hold is measured on `meter` and ends early on
    /// `cancellation`.
    pub(crate) async fn admit_or_hold(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        cancellation: &mut watch::Receiver<Option<RequestCancellationReason>>,
        meter: &mut RequestMeter,
    ) -> Admission {
        let admission = self.admit_route(Arc::clone(&routes), Arc::clone(&route), request);
        let Some(wakes) = self.wakes() else {
            return admission.map_or_else(Admission::Refused, |lease| {
                Admission::Admitted(Box::new(lease))
            });
        };
        match admission {
            Ok(lease) => {
                let earlier_groups = lease.fallback_group_index();
                if earlier_groups > 0 {
                    wakes.signals.wake_in_background(self.wake_candidates(
                        &routes,
                        &route,
                        request,
                        earlier_groups,
                    ));
                }
                return Admission::Admitted(Box::new(lease));
            }
            Err(TargetSelectionError::Unavailable) => {}
            Err(error) => return Admission::Refused(error),
        }
        let candidates =
            self.wake_candidates(&routes, &route, request, route.fallback_groups.len());
        if candidates.is_empty() {
            return Admission::Refused(TargetSelectionError::Unavailable);
        }

        let mut target_changes = wakes.target_changes.clone();
        let mut wake = wakes.signals.wake(candidates);
        meter.hold_started();
        debug!(
            event_kind = "inference_request_held",
            route_name = %route.name,
            "inference request held while a sleeping route member wakes",
        );
        let mut ended = None;
        let (admission, outcome) = loop {
            target_changes.mark_unchanged();
            // The route may have changed during the hold: a deleted or disabled one stops
            // admitting, and admission counts against the current snapshot.
            let (routes, route) = match self.resolve_route(request) {
                Ok(resolved) => resolved,
                Err(error) => break (Admission::Refused(error), HoldOutcome::Unavailable),
            };
            match self.admit_route(routes, route, request) {
                Ok(lease) => break (Admission::Admitted(Box::new(lease)), HoldOutcome::Admitted),
                Err(TargetSelectionError::Unavailable) => {}
                Err(error) => break (Admission::Refused(error), HoldOutcome::Unavailable),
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
            "inference request hold ended",
        );
        admission
    }
}
