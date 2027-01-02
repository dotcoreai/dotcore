//! Exercises initial friend recovery with observable signals and a frozen hold clock.

use std::{collections::BTreeMap, sync::Mutex, time::Duration};

use futures_util::future::BoxFuture;

use super::*;
use crate::{
    model::{owner::FriendRefresh, test_support::valid_upstream_desired_deployment},
    router::selection::{FriendReadiness, RouteState},
    serving_state::{ServingTarget, upstream_target_for_test},
};

const FRIEND: &str = "friend";
const OTHER: &str = "another-friend";
const LOCAL: &str = "local";
const FALLBACK: &str = "fallback";
const GENERATION: u64 = 7;

#[tokio::test]
async fn a_ready_peer_wins_and_only_wait_preferring_routes_hold_for_an_earlier_friend() {
    for policy in [
        SleepingMemberPolicy::UseReady,
        SleepingMemberPolicy::WaitForWake,
    ] {
        for tied in [true, false] {
            let groups = if tied {
                vec![group(
                    FallbackGroupSelection::RoundRobin,
                    &[FRIEND, FALLBACK],
                )]
            } else {
                vec![single(FRIEND), single(FALLBACK)]
            };
            let mut fixture = Fixture::new(groups, policy, Timing::test().scheduling);
            fixture.ready_local(&[FALLBACK]);
            let mut held = HeldRequest::new("route");
            let mut admission = std::pin::pin!(held.admit(&fixture.router));
            let first = futures_util::poll!(admission.as_mut());
            let waits = !tied && policy == SleepingMemberPolicy::WaitForWake;
            let lease = if waits {
                assert!(first.is_pending());
                assert_eq!(fixture.in_flight(FALLBACK), 0);
                fixture.ready_friend(FRIEND);
                fixture.owner.finish(FRIEND);
                admitted_lease(futures_util::poll!(admission))
            } else {
                admitted_lease(first)
            };
            assert_eq!(lease.deployment_id(), if waits { FRIEND } else { FALLBACK });
            assert_eq!(
                fixture.owner.signals(),
                if tied {
                    vec![]
                } else {
                    vec![(FRIEND, GENERATION)]
                }
            );
            assert!(fixture.inbox.wake_next_held_for_test().is_none());
            assert!(fixture.inbox.background_for_test().is_empty());
        }
    }
}

#[tokio::test]
async fn a_tied_local_wake_wins_but_an_earlier_friend_never_wakes_a_later_local_member() {
    for tied in [true, false] {
        let groups = if tied {
            vec![group(FallbackGroupSelection::RoundRobin, &[FRIEND, LOCAL])]
        } else {
            vec![single(FRIEND), single(LOCAL)]
        };
        let mut fixture = Fixture::new(
            groups,
            SleepingMemberPolicy::UseReady,
            Timing::test().scheduling,
        );
        fixture.wakes.publish_wakeable_for_test(&[LOCAL, FRIEND]);
        let mut held = HeldRequest::new("route");
        let mut admission = std::pin::pin!(held.admit(&fixture.router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        if tied {
            assert_eq!(
                fixture.inbox.wake_next_held_for_test(),
                Some(vec![deployment_id_for_test(LOCAL)])
            );
            fixture.ready_local(&[LOCAL]);
        } else {
            assert!(fixture.inbox.wake_next_held_for_test().is_none());
            fixture.ready_friend(FRIEND);
            fixture.owner.finish(FRIEND);
        }
        let lease = admitted_lease(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), if tied { LOCAL } else { FRIEND });
        assert_eq!(
            fixture.owner.signals(),
            if tied {
                vec![]
            } else {
                vec![(FRIEND, GENERATION)]
            }
        );
        assert!(fixture.inbox.background_for_test().is_empty());
    }
}

#[tokio::test]
async fn a_friend_hold_is_bounded_and_never_starts_a_second_recovery() {
    for fallback in [true, false] {
        let timing = SchedulingTiming {
            wait_limit: Duration::from_millis(25),
            ..Timing::test().scheduling
        };
        let mut fixture = Fixture::new(
            vec![
                single(FRIEND),
                single(LOCAL),
                single(OTHER),
                single(FALLBACK),
            ],
            SleepingMemberPolicy::WaitForWake,
            timing,
        );
        fixture.wakes.publish_wakeable_for_test(&[LOCAL]);
        if fallback {
            fixture.ready_local(&[FALLBACK]);
        }
        let mut held = HeldRequest::new("route");
        let mut admission = std::pin::pin!(held.admit(&fixture.router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        fixture.clock.advance(timing.wait_limit);
        let admission = futures_util::poll!(admission);
        if fallback {
            assert_eq!(admitted_lease(admission).deployment_id(), FALLBACK);
        } else {
            assert!(matches!(
                admission,
                Poll::Ready(Admission::Refused(TargetSelectionError::Unavailable))
            ));
        }
        assert_eq!(fixture.owner.signals(), [(FRIEND, GENERATION)]);
        assert!(fixture.inbox.wake_next_held_for_test().is_none());
        assert!(fixture.inbox.background_for_test().is_empty());
    }
}

#[tokio::test]
async fn refresh_waits_share_both_scheduler_limits_and_cancellation_returns_only_the_slot() {
    for global in [true, false] {
        let timing = SchedulingTiming {
            waiting_requests_per_deployment: 1,
            waiting_requests_total: if global { 1 } else { 2 },
            ..Timing::test().scheduling
        };
        let fixture = Fixture::new(
            vec![single(FRIEND), single(FALLBACK)],
            SleepingMemberPolicy::WaitForWake,
            timing,
        );
        fixture.ready_local(&[FALLBACK]);
        if global {
            let _wake = fixture.wakes.wake(vec![deployment_id_for_test(LOCAL)]);
            let mut excess = HeldRequest::new("route");
            let lease = admitted_lease(futures_util::poll!(std::pin::pin!(
                excess.admit(&fixture.router)
            )));
            assert_eq!(lease.deployment_id(), FALLBACK);
            assert!(fixture.owner.signals().is_empty());
        }
        let mut first = HeldRequest::new("route");
        let cancel = first.cancel.clone();
        let mut first_admission = Box::pin(first.admit(&fixture.router));
        assert!(futures_util::poll!(first_admission.as_mut()).is_pending());

        let mut second = HeldRequest::new("route");
        assert_eq!(
            admitted_lease(futures_util::poll!(std::pin::pin!(
                second.admit(&fixture.router)
            )))
            .deployment_id(),
            FALLBACK
        );
        assert_eq!(fixture.owner.signals(), [(FRIEND, GENERATION)]);
        let reason = if global {
            RequestCancellationReason::RequestTimedOut
        } else {
            RequestCancellationReason::ClientDisconnected
        };
        cancel.send_replace(Some(reason));
        assert!(
            matches!(futures_util::poll!(first_admission), Poll::Ready(Admission::Cancelled(actual)) if actual == reason)
        );
        assert!(fixture.owner.pending(FRIEND));

        let mut third = HeldRequest::new("route");
        let mut third_admission = std::pin::pin!(third.admit(&fixture.router));
        assert!(futures_util::poll!(third_admission.as_mut()).is_pending());
        assert_eq!(
            fixture.owner.signals(),
            [(FRIEND, GENERATION), (FRIEND, GENERATION)]
        );
        fixture.ready_friend(FRIEND);
        fixture.owner.finish(FRIEND);
        assert_eq!(
            admitted_lease(futures_util::poll!(third_admission)).deployment_id(),
            FRIEND
        );
    }
}

#[tokio::test]
async fn a_replaced_or_revoked_friend_falls_back_without_signalling_another_friend() {
    for revoke in [false, true] {
        let fixture = Fixture::new(
            vec![single(FRIEND), single(OTHER), single(FALLBACK)],
            SleepingMemberPolicy::WaitForWake,
            Timing::test().scheduling,
        );
        fixture.ready_local(&[FALLBACK]);
        let mut held = HeldRequest::new("route");
        let mut admission = std::pin::pin!(held.admit(&fixture.router));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        if revoke {
            fixture.owner.finish(FRIEND);
        } else {
            fixture.replace_route(vec![single(OTHER), single(FALLBACK)]);
            fixture.ready_friend(FRIEND);
        }
        assert_eq!(
            admitted_lease(futures_util::poll!(admission)).deployment_id(),
            FALLBACK
        );
        assert_eq!(fixture.owner.signals(), [(FRIEND, GENERATION)]);
    }
}

#[tokio::test]
async fn unrelated_route_changes_do_not_end_a_friend_hold() {
    let fixture = Fixture::new(
        vec![single(FRIEND)],
        SleepingMemberPolicy::UseReady,
        Timing::test().scheduling,
    );
    let mut held = HeldRequest::new("route");
    let mut admission = std::pin::pin!(held.admit(&fixture.router));
    assert!(futures_util::poll!(admission.as_mut()).is_pending());
    let unrelated = fixture.create_local_route("unrelated");
    fixture.delete_route(&unrelated);
    fixture.ready_local(&[FALLBACK]);
    assert!(futures_util::poll!(admission.as_mut()).is_pending());
    fixture.ready_friend(FRIEND);
    assert_eq!(
        admitted_lease(futures_util::poll!(admission)).deployment_id(),
        FRIEND
    );
    assert_eq!(fixture.owner.signals(), [(FRIEND, GENERATION)]);
}

#[tokio::test]
async fn a_held_request_rejects_a_recreated_route_with_the_same_name() {
    let fixture = Fixture::new(
        vec![single(FRIEND)],
        SleepingMemberPolicy::UseReady,
        Timing::test().scheduling,
    );
    let mut held = HeldRequest::new("route");
    let mut admission = std::pin::pin!(held.admit(&fixture.router));
    assert!(futures_util::poll!(admission.as_mut()).is_pending());
    let old_id = fixture.route().inference_route_id;
    fixture.delete_route(&fixture.route());
    let new_id = fixture.create_local_route("route").inference_route_id;
    assert_ne!(old_id, new_id);
    fixture.ready_local(&[FALLBACK]);
    let result = futures_util::poll!(admission).map(|admission| match admission {
        Admission::Admitted(lease) => format!("admitted {}", lease.deployment_id()),
        Admission::Refused(error) => format!("refused: {error:?}"),
        Admission::NotReady(end) => format!("not ready: {end:?}"),
        Admission::Cancelled(reason) => format!("cancelled: {reason:?}"),
    });
    assert_eq!(
        result,
        Poll::Ready("refused: NotFound".to_owned()),
        "route {old_id} -> {new_id}"
    );
    assert_eq!(fixture.owner.signals(), [(FRIEND, GENERATION)]);
    assert_eq!(fixture.in_flight(FALLBACK), 0);
}

#[tokio::test]
async fn offline_friends_are_not_discovered_and_incompatible_requests_do_not_signal() {
    let fixture = Fixture::new(
        vec![single(FRIEND)],
        SleepingMemberPolicy::UseReady,
        Timing::test().scheduling,
    );
    assert_eq!(
        fixture
            .router
            .route_status(&fixture.route().inference_route_id)
            .state,
        RouteState::Unavailable
    );
    assert!(fixture.router.available_models().models.is_empty());
    let decision =
        InferenceRequest::Decision(crate::router::peer_service::test_support::decision_request());
    assert!(matches!(
        fixture.router.resolve_route(
            &decision,
            RouteSelector::Identity(&fixture.route().inference_route_id)
        ),
        Err(TargetSelectionError::RequestKindNotServed)
    ));
    assert!(fixture.owner.signals().is_empty());
}

#[tokio::test]
async fn shared_admission_and_fallback_use_only_local_members_without_friend_signals() {
    let mut fixture = Fixture::new(
        vec![
            single(FRIEND),
            single(LOCAL),
            single(OTHER),
            single(FALLBACK),
        ],
        SleepingMemberPolicy::WaitForWake,
        Timing::test().scheduling,
    );
    fixture.wakes.publish_wakeable_for_test(&[FRIEND, LOCAL]);
    fixture.ready_local(&[FALLBACK]);
    let mut held = HeldRequest::new("route");
    let route_id = fixture.route().inference_route_id;
    let selector = RouteSelector::Identity(&route_id);
    let (routes, route) = fixture
        .router
        .resolve_route(&held.request, selector)
        .expect("shared route");
    let mut admission = std::pin::pin!(fixture.router.admit_or_hold(
        routes,
        route,
        &held.request,
        selector,
        &mut held.cancellation,
        &mut held.meter,
    ));
    assert!(futures_util::poll!(admission.as_mut()).is_pending());
    assert_eq!(
        fixture.inbox.wake_next_held_for_test(),
        Some(vec![deployment_id_for_test(LOCAL)])
    );
    fixture.ready_friend(FRIEND);
    assert!(
        futures_util::poll!(admission.as_mut()).is_pending(),
        "ready upstream cannot satisfy a shared hold"
    );
    fixture.ready_local(&[LOCAL, FALLBACK]);
    let lease = admitted_lease(futures_util::poll!(admission));
    assert_eq!(lease.deployment_id(), LOCAL);
    fixture.ready_friend(OTHER);
    let attempted = [LOCAL.to_owned()].into_iter().collect();
    let fallback = fixture
        .router
        .admit_fallback(
            lease.route_snapshot(),
            lease.route(),
            &held.request,
            2,
            &attempted,
            selector,
        )
        .expect("local fallback");
    assert_eq!(fallback.deployment_id(), FALLBACK);
    assert!(fixture.owner.signals().is_empty());
    assert!(fixture.inbox.wake_next_held_for_test().is_none());
    assert!(fixture.inbox.background_for_test().is_empty());
}

#[tokio::test]
async fn fallback_after_an_availability_refusal_does_not_signal_an_offline_friend() {
    let fixture = Fixture::new(
        vec![single(LOCAL), single(FRIEND), single(FALLBACK)],
        SleepingMemberPolicy::WaitForWake,
        Timing::test().scheduling,
    );
    fixture.ready_local(&[LOCAL, FALLBACK]);
    let mut held = HeldRequest::new("route");
    let lease = admitted_lease(futures_util::poll!(std::pin::pin!(
        held.admit(&fixture.router)
    )));
    assert_eq!(lease.deployment_id(), LOCAL);
    let (routes, route) = (lease.route_snapshot(), lease.route());
    let (target, cancellation, _activity) = lease.into_request(held.cancellation.clone());
    let refused = crate::router::adapters::invoke(
        target,
        held.request.clone(),
        cancellation,
        fixture.router.peer_client(),
        fixture.router.upstream_reach(),
    )
    .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(crate::inference::InferenceError::allows_fallback)
    );

    let attempted = [LOCAL.to_owned()].into_iter().collect();
    let fallback = fixture
        .router
        .admit_fallback(
            routes,
            route,
            &held.request,
            1,
            &attempted,
            RouteSelector::Named,
        )
        .expect("ready fallback");
    assert_eq!(fallback.deployment_id(), FALLBACK);
    assert!(fixture.owner.signals().is_empty());
}

struct Fixture {
    routing: RoutingFixture,
    router: InferenceRouter,
    owner: Arc<FriendOwner>,
    clock: Arc<VirtualClock>,
    wakes: WakeSignals,
    inbox: WakeInbox,
}

impl Fixture {
    fn new(
        groups: Vec<FallbackGroup>,
        policy: SleepingMemberPolicy,
        timing: SchedulingTiming,
    ) -> Self {
        let mut site = crate::test_support::routed_site(&[LOCAL, FALLBACK]);
        site.model_deployments
            .extend([FRIEND, OTHER].into_iter().map(|id| {
                let mut declaration = valid_upstream_desired_deployment();
                declaration.model_deployment_id = id.to_owned();
                declaration
                    .upstream_desired_configuration
                    .as_mut()
                    .unwrap()
                    .has_api_key = false;
                declaration.lifecycle_generation = GENERATION;
                declaration.lifecycle_transition =
                    dotcore_proto::dotcore::model::v1::ModelDeploymentLifecycleTransition::Create
                        as i32;
                declaration
            }));
        let routing = RoutingFixture::over(&site, [("route", groups, policy)]);
        let clock = Arc::new(VirtualClock::starting_at(std::time::UNIX_EPOCH));
        let (wakes, inbox) = wake_channel(clock.clone(), timing);
        let owner = Arc::new(FriendOwner::default());
        let router = routing
            .router_waking_through(wakes.clone())
            .with_friend_refresh(owner.clone());
        Self {
            routing,
            router,
            owner,
            clock,
            wakes,
            inbox,
        }
    }

    fn ready_local(&self, ids: &[&str]) {
        self.routing.publisher.replace_node_targets(
            ids.iter()
                .map(|id| node_target_for_test(id, &"b".repeat(64)))
                .collect(),
        );
    }

    fn ready_friend(&self, id: &str) {
        self.routing.publisher.upsert_deployment(
            &deployment_id_for_test(id),
            vec![ServingTarget::Upstream(upstream_target_for_test(id))],
        );
    }

    fn in_flight(&self, id: &str) -> usize {
        self.routing
            .activity
            .activity(&deployment_id_for_test(id))
            .in_flight
    }

    fn route(&self) -> InferenceRoute {
        self.routing
            .routes
            .snapshot()
            .routes()
            .iter()
            .find(|route| route.name == "route")
            .expect("route")
            .clone()
    }

    fn replace_route(&self, fallback_groups: Vec<FallbackGroup>) {
        let route = self.route();
        self.routing
            .routes
            .replace(ReplaceRouteRequest {
                inference_route_id: route.inference_route_id,
                expected_generation: route.generation,
                name: route.name,
                enabled: true,
                fallback_groups,
                sleeping_member_policy: route.sleeping_member_policy,
                ..Default::default()
            })
            .expect("replaced route");
    }

    fn delete_route(&self, route: &InferenceRoute) {
        self.routing
            .routes
            .delete(DeleteRouteRequest {
                inference_route_id: route.inference_route_id.clone(),
                expected_generation: route.generation,
            })
            .expect("deleted route");
    }

    fn create_local_route(&self, name: &str) -> InferenceRoute {
        self.routing
            .routes
            .create(dotcore_proto::dotcore::inference::v1::CreateRouteRequest {
                name: name.to_owned(),
                enabled: true,
                fallback_groups: vec![single(FALLBACK)],
                ..Default::default()
            })
            .expect("new route")
            .route
            .expect("route declaration")
    }
}

#[derive(Default)]
struct FriendOwner {
    signals: Mutex<Vec<(&'static str, u64)>>,
    pending: Mutex<BTreeMap<&'static str, watch::Sender<()>>>,
}

impl FriendReadiness for FriendOwner {
    fn candidate<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Option<u64>> {
        Box::pin(std::future::ready(
            [FRIEND, OTHER].contains(&id).then_some(GENERATION),
        ))
    }

    fn refresh<'a>(&'a self, id: &'a str, generation: u64) -> BoxFuture<'a, Option<FriendRefresh>> {
        Box::pin(async move {
            let id = [FRIEND, OTHER]
                .into_iter()
                .find(|candidate| *candidate == id)?;
            self.signals.lock().expect("signals").push((id, generation));
            let mut done = self
                .pending
                .lock()
                .expect("pending")
                .entry(id)
                .or_insert_with(|| watch::channel(()).0)
                .subscribe();
            Some(Box::pin(async move {
                let _ = done.changed().await;
            }) as FriendRefresh)
        })
    }
}

impl FriendOwner {
    fn signals(&self) -> Vec<(&'static str, u64)> {
        self.signals.lock().expect("signals").clone()
    }

    fn pending(&self, id: &str) -> bool {
        self.pending.lock().expect("pending").contains_key(id)
    }

    fn finish(&self, id: &str) {
        assert!(self.pending.lock().expect("pending").remove(id).is_some());
    }
}
