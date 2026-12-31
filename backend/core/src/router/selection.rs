//! Route discovery and target selection over controller-published private targets.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::catalog::v1::InferenceRequestKind;
use dotcore_proto::dotcore::inference::v1::{
    AvailableModel, AvailableModels, FallbackGroupSelection, InferenceRoute, SleepingMemberPolicy,
};
use futures_util::future::BoxFuture;
use tokio::sync::watch;
use tracing::{debug, debug_span, field, warn};

use super::{
    adapters::peer::PeerInferenceClient,
    cancellation::{RequestCancellation, RequestCancellationReason},
    metrics::{RequestMeter, RequestTelemetry, RouterMetrics},
};
use crate::{
    inference::{InferenceRequest, InvalidRequest, ResolvedModelImageInputCapacity},
    model::{
        owner::{FriendRefresh, InferenceController},
        upstream_reach::UpstreamReach,
    },
    route_manager::{CompiledRouteSnapshot, RouteManager},
    serving_state::{
        NodeServingTarget, ServingTarget, ServingTargetsLease, ServingTargetsSource,
        UpstreamServingTarget,
        activity::{ActivityClaim, ActivityTracker},
        wake::{WakeSignals, WakeableDeployments},
    },
};

type RouteCounterKey = (String, u64, usize);
type RouteCounterValues = BTreeMap<RouteCounterKey, u64>;

#[derive(Default)]
struct RouteCounters {
    snapshot: Option<Arc<CompiledRouteSnapshot>>,
    values: RouteCounterValues,
}

/// Router core bound to all controller-published private serving targets.
#[derive(Clone)]
pub(crate) struct InferenceRouter {
    source: ServingTargetsSource,
    routes: RouteManager,
    peers: PeerInferenceClient,
    upstream_reach: UpstreamReach,
    counters: Arc<Mutex<RouteCounters>>,
    metrics: RouterMetrics,
    activity: ActivityTracker,
    wakes: RouterWakes,
    friend_refresh: Option<Arc<dyn FriendReadiness>>,
}

/// What the router reads, records and signals, each built before it.
#[derive(Clone)]
pub(crate) struct RouterDependencies {
    /// Every controller-published private serving target.
    pub(crate) serving_targets: ServingTargetsSource,

    /// The route manager whose immutable snapshots requests resolve against.
    pub(crate) routes: RouteManager,

    /// Counts each admitted request in flight; a closed deployment is never admitted.
    pub(crate) activity: ActivityTracker,

    /// The router's end of the wake channel to the model scheduler.
    pub(crate) wakes: WakeSignals,

    /// Forwards node-hosted targets over the manager's private peer channels.
    pub(crate) peers: PeerInferenceClient,

    /// Reaches upstream targets' endpoints, directly or through a tunnel to another site.
    pub(crate) upstream_reach: UpstreamReach,

    /// Receives every request's metrics.
    pub(crate) recorder: Arc<dyn dotcore_observability::MetricRecorder>,

    /// Receives every request's lifecycle, once its route resolves.
    pub(crate) requests: Arc<dyn dotcore_observability::RecentRequestRecorder>,

    /// The clock request metrics are measured on.
    pub(crate) clock: Arc<dyn dotcore_domain::clock::Clock>,

    /// Request batches of the engine starts node-hosted targets serve; none when telemetry
    /// records aren't kept.
    pub(crate) request_records: Option<crate::telemetry::RequestRecords>,
}

impl RouterDependencies {
    /// Real parts over `serving_targets`, `routes` and `activity`: a scheduler end of the wake
    /// channel that wakes nothing, as one without scheduling rules answers, a peer client that
    /// reaches no other node, and metrics and request lifecycles on system time into capturing
    /// recorders. Must run inside a Tokio runtime.
    #[cfg(test)]
    pub(crate) fn for_test(
        serving_targets: ServingTargetsSource,
        routes: RouteManager,
        activity: ActivityTracker,
    ) -> Self {
        let clock: Arc<dyn dotcore_domain::clock::Clock> =
            Arc::new(dotcore_domain::clock::SystemClock);
        let (wakes, inbox) = crate::serving_state::wake::wake_channel(
            Arc::clone(&clock),
            dotcore_domain::timing::Timing::test().scheduling,
        );
        let (_, mut signals) = inbox.into_parts();
        // Dropping a signal drops its reply, which ends the wake as not wakeable.
        tokio::spawn(async move { while signals.recv().await.is_some() {} });
        Self {
            serving_targets,
            routes,
            activity,
            wakes,
            peers: PeerInferenceClient::for_test(),
            upstream_reach: UpstreamReach::for_test(),
            recorder: Arc::new(dotcore_observability::test_support::CapturingRecorder::default()),
            requests: Arc::new(
                dotcore_observability::test_support::CapturingRequestRecorder::default(),
            ),
            clock,
            request_records: None,
        }
    }
}

/// The router's end of the wake channel, and the serving-target changes that held requests
/// wait on.
#[derive(Clone)]
pub(super) struct RouterWakes {
    pub(super) signals: WakeSignals,

    /// Marked changed whenever the serving targets change; every held request watches a clone,
    /// since one observer serves them all.
    pub(super) target_changes: watch::Receiver<()>,

    /// The deployments a wake could bring back, which discovery lists like ready ones.
    wakeable: WakeableDeployments,
}

/// The model owner's readiness check for an unreachable friend's model.
pub(crate) trait FriendReadiness: Send + Sync {
    fn candidate<'a>(&'a self, deployment_id: &'a str) -> BoxFuture<'a, Option<u64>>;
    fn refresh<'a>(
        &'a self,
        deployment_id: &'a str,
        generation: u64,
    ) -> BoxFuture<'a, Option<FriendRefresh>>;
}

impl FriendReadiness for InferenceController {
    fn candidate<'a>(&'a self, deployment_id: &'a str) -> BoxFuture<'a, Option<u64>> {
        Box::pin(self.friend_refresh_candidate(deployment_id))
    }

    fn refresh<'a>(
        &'a self,
        deployment_id: &'a str,
        generation: u64,
    ) -> BoxFuture<'a, Option<FriendRefresh>> {
        Box::pin(self.request_friend_refresh(deployment_id, generation))
    }
}

/// The first member that might serve after a local wake or a friend readiness check.
pub(super) enum Recovery {
    Wake(WaitedMember),
    Refresh {
        member: WaitedMember,
        generation: u64,
    },
}

impl Recovery {
    pub(super) fn group_count(&self) -> usize {
        match self {
            Self::Wake(member) | Self::Refresh { member, .. } => member.group_count,
        }
    }
}

/// A member the router might hold for.
pub(super) struct WaitedMember {
    pub(super) deployment_id: String,

    /// The fallback groups up to and including the member's, the only ones the held request is
    /// admitted from.
    pub(super) group_count: usize,
}

/// A selected private target for a later serving adapter invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SelectedInferenceTarget {
    /// One node-hosted target reached over the private peer channel.
    Peer(NodeServingTarget),

    /// One controller-published upstream target with private dispatch data.
    Upstream(UpstreamServingTarget),
}

/// One admitted private target and its deployment-scoped serving-target lease.
pub(crate) struct InferenceTargetLease {
    target: SelectedInferenceTarget,
    serving_targets: ServingTargetsLease,
    route: Arc<InferenceRoute>,
    route_snapshot: Arc<CompiledRouteSnapshot>,
    fallback_group_index: usize,

    /// The request counted in flight on the admitted deployment.
    activity: ActivityClaim,
}

impl InferenceTargetLease {
    pub(crate) fn deployment_id(&self) -> &str {
        self.target.deployment_id()
    }

    pub(crate) fn target(&self) -> &SelectedInferenceTarget {
        &self.target
    }

    pub(crate) fn route(&self) -> Arc<InferenceRoute> {
        Arc::clone(&self.route)
    }

    pub(crate) fn route_snapshot(&self) -> Arc<CompiledRouteSnapshot> {
        Arc::clone(&self.route_snapshot)
    }

    pub(crate) fn fallback_group_index(&self) -> usize {
        self.fallback_group_index
    }

    /// Turns the admission into one attempt on its target, with the cancellation it observes and
    /// the request's in-flight claim on the deployment, which the caller holds until the
    /// response ends or the request moves to another deployment.
    pub(crate) fn into_request(
        self,
        client: watch::Receiver<Option<RequestCancellationReason>>,
    ) -> (SelectedInferenceTarget, RequestCancellation, ActivityClaim) {
        let (_, route) = self.serving_targets.into_parts();
        (
            self.target,
            RequestCancellation::new(client, route),
            self.activity,
        )
    }
}

impl InferenceRouter {
    /// Creates the router over its `dependencies` and starts sampling the in-flight requests of
    /// its routes, so it must run inside a Tokio runtime. Requests are held while a sleeping
    /// route member wakes; one serving-target observer serves every held request, since
    /// observers are never removed.
    pub(crate) fn new(dependencies: RouterDependencies) -> Self {
        let RouterDependencies {
            serving_targets,
            routes,
            activity,
            wakes,
            peers,
            upstream_reach,
            recorder,
            requests,
            clock,
            request_records,
        } = dependencies;
        let (changed, target_changes) = watch::channel(());
        serving_targets.register_change_observer(Arc::new(move || changed.send_replace(())));
        let request_telemetry = request_records.map(|records| RequestTelemetry {
            records,
            launches: serving_targets.clone(),
        });
        let metrics = RouterMetrics::start(
            recorder,
            requests,
            clock,
            Some(routes.clone()),
            request_telemetry,
        );
        Self {
            source: serving_targets,
            routes,
            peers,
            upstream_reach,
            counters: Arc::new(Mutex::new(RouteCounters::default())),
            metrics,
            activity,
            friend_refresh: None,
            wakes: RouterWakes {
                wakeable: wakes.wakeable(),
                signals: wakes,
                target_changes,
            },
        }
    }

    /// Connects initial admission to the model owner's existing readiness checks.
    pub(crate) fn with_friend_refresh(mut self, owner: Arc<dyn FriendReadiness>) -> Self {
        self.friend_refresh = Some(owner);
        self
    }

    /// A meter for `request`, whose route handling starts now.
    pub(crate) fn meter(&self, request: &InferenceRequest) -> RequestMeter {
        self.metrics.meter(request.kind(), request.streams())
    }

    /// The request batches this router writes, if telemetry records are kept.
    pub(crate) fn request_records(&self) -> Option<crate::telemetry::RequestRecords> {
        self.metrics.request_records()
    }

    /// Returns the private peer client used to reach node-hosted targets.
    pub(crate) fn peer_client(&self) -> &PeerInferenceClient {
        &self.peers
    }

    /// Returns the helper that reaches upstream targets' endpoints.
    pub(crate) fn upstream_reach(&self) -> &UpstreamReach {
        &self.upstream_reach
    }

    #[cfg(test)]
    pub(crate) fn route_manager_pointer(&self) -> usize {
        self.routes.shared_pointer()
    }

    /// Lists enabled route names that have at least one eligible text target open to requests, or
    /// a member a request wakes, with each route's context per request: the smallest one its
    /// eligible targets started with, else the one its members declare.
    pub(crate) fn available_models(&self) -> AvailableModels {
        self.discover_models(false)
    }

    pub(super) fn has_open_routes(&self) -> bool {
        self.routes
            .snapshot()
            .routes()
            .iter()
            .any(|route| route.enabled && route.allow_anonymous)
    }

    pub(super) fn discover_models(&self, anonymous: bool) -> AvailableModels {
        let span = debug_span!(
            "inference_list_models",
            operation = "inference_list_models",
            model_count = field::Empty,
            outcome = field::Empty,
        );
        let mut targets = self.router_targets();
        let admission = self.activity.admission();
        targets.retain(|target| admission.admits(&target.deployment_id));
        drop(admission);
        let wakeable = self.wakes.wakeable.current();
        let snapshot = self.routes.snapshot();
        let models = snapshot
            .routes()
            .iter()
            .filter(|route| route.enabled)
            .filter(|route| !anonymous || route.allow_anonymous)
            .filter(|route| {
                route_has_eligible_text_target(route, &targets)
                    || route_has_wakeable_chat_member(&snapshot, route, &wakeable)
            })
            .map(|route| AvailableModel {
                model_id: route.name.clone(),
                context_per_request: route_context_per_request(&snapshot, route, &targets),
            })
            .collect::<Vec<_>>();
        span.record("model_count", models.len());
        span.record("outcome", "success");
        AvailableModels { models }
    }

    /// What model discovery through a share shows of the route `inference_route_id`: its state,
    /// its context per request and whether it takes image input. A route that no longer exists,
    /// or is disabled, is unavailable.
    pub(crate) fn route_status(&self, inference_route_id: &str) -> RouteStatus {
        let snapshot = self.routes.snapshot();
        let Some(route) = snapshot
            .routes()
            .iter()
            .find(|route| route.inference_route_id == inference_route_id)
        else {
            return RouteStatus {
                state: RouteState::Unavailable,
                context_per_request: None,
                image_input: false,
            };
        };
        let mut targets = self.router_targets();
        let admission = self.activity.admission();
        targets.retain(|target| admission.admits(&target.deployment_id));
        drop(admission);
        let members = || {
            route
                .fallback_groups
                .iter()
                .flat_map(|group| &group.model_deployment_ids)
        };
        let state = if !route.enabled {
            RouteState::Unavailable
        } else if route_has_eligible_text_target(route, &targets) {
            RouteState::Ready
        } else if members().any(|member| {
            self.wakes
                .signals
                .is_waking(&ModelDeploymentId(member.clone()))
        }) {
            RouteState::Starting
        } else if route_has_wakeable_chat_member(&snapshot, route, &self.wakes.wakeable.current()) {
            RouteState::Sleeping
        } else {
            RouteState::Unavailable
        };
        RouteStatus {
            state,
            context_per_request: route_context_per_request(&snapshot, route, &targets),
            image_input: members()
                .any(|member| snapshot.member_declares(member, InferenceRequestKind::Chat, true)),
        }
    }

    /// Validates the canonical request, then resolves its route and atomically admits one of
    /// the route's eligible deployment targets. An invalid request never reaches a target.
    #[cfg(test)]
    pub(crate) fn admit(
        &self,
        request: &InferenceRequest,
    ) -> Result<InferenceTargetLease, TargetSelectionError> {
        let (routes, route) = self.resolve_route(request, RouteSelector::Named)?;
        self.admit_route(routes, route, request)
    }

    /// Validates the canonical request and resolves the enabled route `selector` picks, with the
    /// route snapshot it was read from. A request whose kind no route member declares is invalid,
    /// whether or not any member is ready; so is one with image input that no member declares
    /// and no ready member serves.
    pub(crate) fn resolve_route(
        &self,
        request: &InferenceRequest,
        selector: RouteSelector<'_>,
    ) -> Result<(Arc<CompiledRouteSnapshot>, Arc<InferenceRoute>), TargetSelectionError> {
        self.resolve_route_with_origin(request, selector, None)
    }

    /// Resolves a held request on the same route, allowing edits but not deletion and recreation.
    pub(super) fn resolve_held_route(
        &self,
        request: &InferenceRequest,
        selector: RouteSelector<'_>,
        origin: (&CompiledRouteSnapshot, &InferenceRoute),
    ) -> Result<(Arc<CompiledRouteSnapshot>, Arc<InferenceRoute>), TargetSelectionError> {
        self.resolve_route_with_origin(request, selector, Some(origin))
    }

    fn resolve_route_with_origin(
        &self,
        request: &InferenceRequest,
        selector: RouteSelector<'_>,
        origin: Option<(&CompiledRouteSnapshot, &InferenceRoute)>,
    ) -> Result<(Arc<CompiledRouteSnapshot>, Arc<InferenceRoute>), TargetSelectionError> {
        validate_request(request).map_err(TargetSelectionError::InvalidRequest)?;
        let routes = self.routes.snapshot();
        let route = routes
            .routes()
            .iter()
            .find(|route| selector.picks(&routes, route, request) && route.enabled)
            .cloned()
            .ok_or(TargetSelectionError::NotFound)?;
        if let Some((previous, original)) = origin
            && (route.inference_route_id != original.inference_route_id
                || !routes.continues_route(previous, &route.inference_route_id))
        {
            return Err(TargetSelectionError::NotFound);
        }
        let serves_kind = if selector.local_only() {
            route
                .fallback_groups
                .iter()
                .flat_map(|group| &group.model_deployment_ids)
                .any(|id| {
                    routes.member_is_local(id) && routes.member_declares(id, request.kind(), false)
                })
        } else {
            routes
                .request_kinds(&route.inference_route_id)
                .contains(&request.kind())
        };
        if !serves_kind {
            return Err(TargetSelectionError::RequestKindNotServed);
        }
        if request_requires_image(request)
            && !self.route_takes_image(&routes, &route, request.kind(), selector)
        {
            return Err(TargetSelectionError::ImageInputNotServed);
        }
        Ok((routes, Arc::new(route)))
    }

    /// Atomically admits one of a resolved route's eligible targets, from its first group on.
    #[cfg(test)]
    pub(crate) fn admit_route(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
    ) -> Result<InferenceTargetLease, TargetSelectionError> {
        self.admit_route_up_to(routes, route, request, None, RouteSelector::Named)
    }

    /// Admits one eligible target among the first groups of a resolved route, within its scope.
    pub(super) fn admit_route_up_to(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        group_limit: Option<usize>,
        selector: RouteSelector<'_>,
    ) -> Result<InferenceTargetLease, TargetSelectionError> {
        self.admit_route_groups(
            routes,
            route,
            request,
            (0, group_limit),
            &BTreeSet::new(),
            selector,
        )
    }

    /// Admits the next declared fallback group without signalling a wake or refresh.
    pub(crate) fn admit_fallback(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        first_group_index: usize,
        attempted_deployments: &BTreeSet<String>,
        selector: RouteSelector<'_>,
    ) -> Result<InferenceTargetLease, TargetSelectionError> {
        self.admit_route_groups(
            routes,
            route,
            request,
            (first_group_index, None),
            attempted_deployments,
            selector,
        )
    }

    fn admit_route_groups(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        (first_group, group_limit): (usize, Option<usize>),
        attempted_deployments: &BTreeSet<String>,
        selector: RouteSelector<'_>,
    ) -> Result<InferenceTargetLease, TargetSelectionError> {
        let span = debug_span!(
            "inference_route_admit",
            operation = "inference_route_admit",
            route_name = %route.name,
            model_id = %request.model_id(),
            deployment_id = field::Empty,
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        // Lock order: the serving targets, then the activity tracker, then the route counters.
        // Holding the tracker from the close check to the claim means a close is set either
        // before this admission sees the deployment or after it counts in flight.
        if matches!(selector, RouteSelector::Anonymous(_)) && !self.is_current_snapshot(&routes) {
            return Err(TargetSelectionError::Unavailable);
        }
        let admitted = self.source.admit(|targets| {
            let activity = self.activity.admission();
            let targets = targets
                .iter()
                .filter(|target| !selector.local_only() || matches!(target, ServingTarget::Node(_)))
                .filter(|target| match target {
                    ServingTarget::Upstream(upstream) => {
                        !matches!(selector, RouteSelector::Anonymous(_))
                            || routes.matches_upstream(
                                &upstream.deployment_id.0,
                                upstream.lifecycle_generation,
                            )
                    }
                    ServingTarget::Node(_) => true,
                })
                .filter(|target| activity.admits(target.deployment_id()))
                .cloned()
                .map(router_target)
                .collect::<Vec<_>>();
            let (target, fallback_group_index) = {
                let mut counters = self
                    .counters
                    .lock()
                    .unwrap_or_else(|value| value.into_inner());
                synchronize_counters(&mut counters, &routes);
                select_route_target(
                    &route,
                    &targets,
                    request,
                    &mut counters.values,
                    first_group,
                    group_limit,
                    attempted_deployments,
                )?
            };
            let claim = activity.claim(&target.deployment_id);
            Ok((
                target.lease_target,
                (target.target, fallback_group_index, claim),
            ))
        });
        match &admitted {
            Ok(Some(((target, fallback_group_index, _), _))) => {
                span.record("deployment_id", target.deployment_id());
                span.record("outcome", "success");
                debug!(
                    parent: &span,
                    event_kind = "inference_target_selected",
                    route_name = %route.name,
                    deployment_id = target.deployment_id(),
                    fallback_group_index,
                    "inference target selected",
                );
            }
            Ok(None) | Err(TargetSelectionError::Unavailable) => {
                debug!(
                    parent: &span,
                    event_kind = "inference_selection_unavailable",
                    route_name = %route.name,
                    "inference route has no eligible target",
                );
                span.record("outcome", "unavailable");
                span.record("error_kind", "target_unavailable");
                // Nothing ready in a waiting route's earlier groups is no outage: a later group
                // may still serve, and the hold logs how it ended.
                if group_limit.is_none() {
                    warn!(
                        parent: &span,
                        event_kind = "inference_target_unavailable",
                        route_name = %route.name,
                        error_kind = "target_unavailable",
                        "inference target unavailable",
                    );
                }
            }
            Err(TargetSelectionError::InvalidImage(cause)) => {
                span.record("outcome", "rejected");
                span.record("error_kind", "invalid_image");
                warn!(
                    parent: &span,
                    event_kind = "inference_target_rejected",
                    route_name = %route.name,
                    error_kind = "invalid_image",
                    reason = %cause,
                    "inference target rejected request image",
                );
            }
            Err(
                TargetSelectionError::NotFound
                | TargetSelectionError::InvalidRequest(_)
                | TargetSelectionError::RequestKindNotServed
                | TargetSelectionError::ImageInputNotServed,
            ) => {
                unreachable!(
                    "an admitted route is enabled, serves the kind and image input and validated the request"
                )
            }
        }
        let ((target, fallback_group_index, activity), serving_targets) =
            admitted?.ok_or(TargetSelectionError::Unavailable)?;
        Ok(InferenceTargetLease {
            target,
            serving_targets,
            route,
            route_snapshot: routes,
            fallback_group_index,
            activity,
        })
    }

    /// The router's end of the wake channel.
    pub(super) fn wakes(&self) -> &RouterWakes {
        &self.wakes
    }

    /// Members of the first `group_limit` fallback groups of a resolved route, or of all of them
    /// without a limit, that declare they serve `request` and can't be admitted now, in fallback
    /// order: the ones a wake could bring back. The scheduler decides which of them, if any, wake.
    pub(super) fn wake_candidates(
        &self,
        routes: &CompiledRouteSnapshot,
        route: &InferenceRoute,
        request: &InferenceRequest,
        group_limit: Option<usize>,
    ) -> Vec<ModelDeploymentId> {
        let ready = self
            .source
            .snapshot()
            .targets
            .iter()
            .map(|target| target.deployment_id().clone())
            .collect::<BTreeSet<_>>();
        let admittable = |deployment_id: &ModelDeploymentId| {
            ready.contains(deployment_id) && !self.activity.activity(deployment_id).is_closed()
        };
        let requires_image = request_requires_image(request);
        let mut candidates = Vec::new();
        for deployment_id in route
            .fallback_groups
            .iter()
            .take(group_limit.unwrap_or(route.fallback_groups.len()))
            .flat_map(|group| &group.model_deployment_ids)
        {
            let candidate = ModelDeploymentId(deployment_id.clone());
            if routes.member_is_local(deployment_id)
                && routes.member_declares(deployment_id, request.kind(), requires_image)
                && !admittable(&candidate)
                && !candidates.contains(&candidate)
            {
                candidates.push(candidate);
            }
        }
        candidates
    }

    /// Finds the first eligible recovery in fallback order. Within a tied group a local wake
    /// takes precedence. This reads eligibility only; admission decides whether to signal it.
    pub(super) async fn first_recovery(
        &self,
        routes: &CompiledRouteSnapshot,
        route: &InferenceRoute,
        request: &InferenceRequest,
        group_limit: Option<usize>,
        selector: RouteSelector<'_>,
    ) -> Option<Recovery> {
        let wakeable = self.wakes.wakeable.current();
        let wake_candidates = self.wake_candidates(routes, route, request, group_limit);
        let owner = self
            .friend_refresh
            .as_ref()
            .filter(|_| !selector.local_only());
        let requires_image = request_requires_image(request);
        for (index, group) in route
            .fallback_groups
            .iter()
            .enumerate()
            .take(group_limit.unwrap_or(route.fallback_groups.len()))
        {
            let member = |deployment_id: &String| WaitedMember {
                deployment_id: deployment_id.clone(),
                group_count: index + 1,
            };
            if let Some(local) = group.model_deployment_ids.iter().find(|id| {
                let id = ModelDeploymentId((*id).clone());
                wakeable.contains(&id) && wake_candidates.contains(&id)
            }) {
                return Some(Recovery::Wake(member(local)));
            }
            if let Some(owner) = owner {
                for id in &group.model_deployment_ids {
                    if !routes.member_is_local(id)
                        && routes.member_declares(id, request.kind(), requires_image)
                        && let Some(generation) = owner.candidate(id).await
                    {
                        return Some(Recovery::Refresh {
                            member: member(id),
                            generation,
                        });
                    }
                }
            }
        }
        None
    }

    /// Requests a check only while the snapshot used to choose it is still current.
    pub(super) async fn request_refresh(
        &self,
        routes: &Arc<CompiledRouteSnapshot>,
        member: &WaitedMember,
        generation: u64,
    ) -> Option<FriendRefresh> {
        if !self.is_current_snapshot(routes) {
            return None;
        }
        self.friend_refresh
            .as_ref()?
            .refresh(&member.deployment_id, generation)
            .await
    }

    /// Whether the same friend is still eligible in the current route, and which group it is in.
    pub(super) fn refresh_group(
        &self,
        routes: &CompiledRouteSnapshot,
        route: &InferenceRoute,
        request: &InferenceRequest,
        member: &WaitedMember,
    ) -> Option<usize> {
        let id = &member.deployment_id;
        if routes.member_is_local(id)
            || !routes.member_declares(id, request.kind(), request_requires_image(request))
        {
            return None;
        }
        route
            .fallback_groups
            .iter()
            .position(|group| group.model_deployment_ids.contains(id))
            .map(|index| index + 1)
    }

    /// The member a request to a resolved route waits for when the route waits for its sleeping
    /// members: the first one, in fallback order, a wake could bring back. None when the route
    /// doesn't wait or no such member is left.
    pub(super) fn waited_member(
        &self,
        routes: &CompiledRouteSnapshot,
        route: &InferenceRoute,
        request: &InferenceRequest,
    ) -> Option<WaitedMember> {
        if route.sleeping_member_policy() != SleepingMemberPolicy::WaitForWake {
            return None;
        }
        let wakeable = self.wakes.wakeable.current();
        let candidates = self.wake_candidates(routes, route, request, None);
        route
            .fallback_groups
            .iter()
            .enumerate()
            .find_map(|(index, group)| {
                group
                    .model_deployment_ids
                    .iter()
                    .find(|deployment_id| {
                        let member = ModelDeploymentId((*deployment_id).clone());
                        wakeable.contains(&member) && candidates.contains(&member)
                    })
                    .map(|deployment_id| WaitedMember {
                        deployment_id: deployment_id.clone(),
                        group_count: index + 1,
                    })
            })
    }

    /// Whether a selection still refers to the route snapshot readers see.
    pub(super) fn is_current_snapshot(&self, routes: &Arc<CompiledRouteSnapshot>) -> bool {
        Arc::ptr_eq(routes, &self.routes.snapshot())
    }

    /// Follows the route snapshots the router admits from.
    pub(super) fn route_changes(&self) -> watch::Receiver<()> {
        self.routes.changes()
    }

    pub(super) fn anonymous_access(&self, name: &str) -> Option<Arc<()>> {
        let routes = self.routes.snapshot();
        let route = routes.routes().iter().find(|route| route.name == name)?;
        routes.anonymous_access(&route.inference_route_id).cloned()
    }

    pub(super) fn anonymous_end(
        &self,
        name: String,
        token: Arc<()>,
    ) -> impl Future<Output = ()> + Send + 'static {
        let router = self.clone();
        let mut changes = self.route_changes();
        async move {
            while router
                .anonymous_access(&name)
                .is_some_and(|now| Arc::ptr_eq(&now, &token))
            {
                if changes.changed().await.is_err() {
                    break;
                }
            }
        }
    }

    fn router_targets(&self) -> Vec<RouterTarget> {
        self.source
            .snapshot()
            .targets
            .into_iter()
            .map(router_target)
            .collect()
    }

    /// Whether a member of `route` declares `kind` with image input, or serves it with image input
    /// now. A friend's model declares none: it serves image input once its sharing site shows it.
    fn route_takes_image(
        &self,
        routes: &CompiledRouteSnapshot,
        route: &InferenceRoute,
        kind: InferenceRequestKind,
        selector: RouteSelector<'_>,
    ) -> bool {
        let targets = self.router_targets();
        route
            .fallback_groups
            .iter()
            .flat_map(|group| &group.model_deployment_ids)
            .filter(|id| !selector.local_only() || routes.member_is_local(id))
            .any(|deployment_id| {
                routes.member_declares(deployment_id, kind, true)
                    || unique_ready_target(&targets, deployment_id).is_some_and(|target| {
                        (!selector.local_only()
                            || matches!(target.target, SelectedInferenceTarget::Peer(_)))
                            && target.request_kinds.contains(&kind)
                            && target_supports_images(target)
                    })
            })
    }
}

/// Validates the platform-owned shape of a canonical request of any kind, as every entry point
/// does before any target sees it.
pub(crate) fn validate_request(request: &InferenceRequest) -> Result<(), InvalidRequest> {
    match request {
        InferenceRequest::Chat(request) => crate::inference::request_controls::validate(request),
        InferenceRequest::Decision(request) => super::decision_validation::validate(request),
    }
}

impl SelectedInferenceTarget {
    pub(crate) fn deployment_id(&self) -> &str {
        match self {
            Self::Peer(target) => &target.deployment_id.0,
            Self::Upstream(target) => &target.deployment_id.0,
        }
    }
}

/// How a request picks the route it is for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RouteSelector<'a> {
    /// The route the request's model names.
    Named,

    /// A named route that explicitly accepts anonymous calls.
    Anonymous(&'a Arc<()>),

    /// The route with this identity, whatever the request's model names, so a rename or a reused
    /// name never moves the request to another route.
    Identity(&'a str),
}

impl RouteSelector<'_> {
    /// A shared request reaches only targets on this site's nodes.
    fn local_only(self) -> bool {
        matches!(self, Self::Identity(_))
    }
    fn picks(
        self,
        routes: &CompiledRouteSnapshot,
        route: &InferenceRoute,
        request: &InferenceRequest,
    ) -> bool {
        match self {
            Self::Named => route.name == request.model_id(),
            Self::Anonymous(token) => {
                route.name == request.model_id()
                    && routes
                        .anonymous_access(&route.inference_route_id)
                        .is_some_and(|now| Arc::ptr_eq(now, token))
            }
            Self::Identity(inference_route_id) => route.inference_route_id == inference_route_id,
        }
    }
}

/// What model discovery through a share shows of one route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RouteStatus {
    pub(crate) state: RouteState,

    /// The route's context per request, as discovery lists it.
    pub(crate) context_per_request: Option<u64>,

    /// Whether a member of the route declares chat with image input.
    pub(crate) image_input: bool,
}

/// One route's state as a whole: the first that holds of ready, starting and sleeping, else
/// unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RouteState {
    /// A member is open to requests now.
    Ready,

    /// No member is open to requests, and one is waking.
    Starting,

    /// No member is open to requests, and a request wakes one.
    Sleeping,

    /// No member is open to requests or wakes on one, or the route is disabled or gone.
    Unavailable,
}

/// A request cannot select a route or exactly one private READY target.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TargetSelectionError {
    #[error("the requested route was not found")]
    NotFound,

    #[error("no eligible private serving target is available")]
    Unavailable,

    #[error("image input is invalid for the selected model: {0}")]
    InvalidImage(#[source] super::images::ImageValidationError),

    #[error("inference request is invalid: {0}")]
    InvalidRequest(crate::inference::InvalidRequest),

    #[error("no member of the requested route serves the request kind")]
    RequestKindNotServed,

    #[error("no member of the requested route accepts image input")]
    ImageInputNotServed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RouterTarget {
    deployment_id: ModelDeploymentId,
    reconcile_generation: u64,
    target: SelectedInferenceTarget,
    lease_target: ServingTarget,
    image_admission: ImageAdmission,
    request_kinds: BTreeSet<InferenceRequestKind>,

    /// Context per request the engine reported once it started, or the one an upstream endpoint
    /// reports, such as a friend's model's sharing site.
    started_context_per_request: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ImageAdmission {
    /// Manager-side admission against the capacity resolved from the declaration snapshot.
    Resolved(Option<ResolvedModelImageInputCapacity>),

    Upstream {
        supports_image: bool,
    },
}

fn router_target(target: ServingTarget) -> RouterTarget {
    let request_kinds = target.request_kinds();
    match target {
        ServingTarget::Node(target) => RouterTarget {
            deployment_id: target.deployment_id.clone(),
            reconcile_generation: target.lifecycle_generation,
            image_admission: ImageAdmission::Resolved(target.image_capacity.clone()),
            request_kinds,
            started_context_per_request: target
                .started_context
                .and_then(|context| context.context_tokens_per_request),
            lease_target: ServingTarget::Node(target.clone()),
            target: SelectedInferenceTarget::Peer(target),
        },
        ServingTarget::Upstream(target) => RouterTarget {
            deployment_id: target.deployment_id.clone(),
            reconcile_generation: target.reconcile_generation,
            image_admission: ImageAdmission::Upstream {
                supports_image: target.supports_image,
            },
            request_kinds,
            started_context_per_request: target.context_per_request,
            lease_target: ServingTarget::Upstream(target.clone()),
            target: SelectedInferenceTarget::Upstream(target),
        },
    }
}

fn route_has_eligible_text_target(route: &InferenceRoute, targets: &[RouterTarget]) -> bool {
    eligible_route_targets(route, targets).next().is_some()
}

/// Returns the route's context per request: the smallest of its eligible targets' own, each the
/// context it started with, since each engine applies its own limit, else the one its deployment
/// declares. Without one from an eligible target, the smallest its members declare, ready or not.
fn route_context_per_request(
    snapshot: &CompiledRouteSnapshot,
    route: &InferenceRoute,
    targets: &[RouterTarget],
) -> Option<u64> {
    eligible_route_targets(route, targets)
        .filter_map(|target| {
            target
                .started_context_per_request
                .or_else(|| snapshot.member_context_per_request(target.deployment_id.as_str()))
        })
        .min()
        .or_else(|| snapshot.context_per_request(&route.inference_route_id))
}

/// Returns the route's eligible member targets across every fallback group.
fn eligible_route_targets<'a>(
    route: &'a InferenceRoute,
    targets: &'a [RouterTarget],
) -> impl Iterator<Item = &'a RouterTarget> {
    route
        .fallback_groups
        .iter()
        .flat_map(|group| &group.model_deployment_ids)
        .filter_map(|deployment_id| unique_ready_target(targets, deployment_id))
        .filter(|target| target.reconcile_generation > 0)
}

/// Whether a wake could bring back a member of `route` that declares chat, the kind discovery
/// lists routes for, as a wake signal's candidates are chosen.
fn route_has_wakeable_chat_member(
    routes: &CompiledRouteSnapshot,
    route: &InferenceRoute,
    wakeable: &BTreeSet<ModelDeploymentId>,
) -> bool {
    route
        .fallback_groups
        .iter()
        .flat_map(|group| &group.model_deployment_ids)
        .any(|deployment_id| {
            wakeable.contains(&ModelDeploymentId(deployment_id.clone()))
                && routes.member_declares(deployment_id, InferenceRequestKind::Chat, false)
        })
}

fn synchronize_counters(counters: &mut RouteCounters, snapshot: &Arc<CompiledRouteSnapshot>) {
    if counters
        .snapshot
        .as_ref()
        .is_none_or(|current| !Arc::ptr_eq(current, snapshot))
    {
        counters.values.clear();
        counters.snapshot = Some(Arc::clone(snapshot));
    }
}

fn select_route_target(
    route: &InferenceRoute,
    targets: &[RouterTarget],
    request: &InferenceRequest,
    counters: &mut RouteCounterValues,
    first_group: usize,
    group_limit: Option<usize>,
    attempted_deployments: &BTreeSet<String>,
) -> Result<(RouterTarget, usize), TargetSelectionError> {
    let requires_image = request_requires_image(request);
    let kind = request.kind();
    for (group_index, group) in route
        .fallback_groups
        .iter()
        .enumerate()
        .take(group_limit.unwrap_or(route.fallback_groups.len()))
        .skip(first_group)
    {
        let members = group
            .model_deployment_ids
            .iter()
            .filter_map(|deployment_id| {
                let target = unique_ready_target(targets, deployment_id)?;
                (target.reconcile_generation > 0
                    && !attempted_deployments.contains(deployment_id)
                    && target.request_kinds.contains(&kind)
                    && (!requires_image || target_supports_images(target)))
                .then_some(target)
            })
            .collect::<Vec<_>>();
        let Some(target) =
            select_group_member(route, group_index, group.selection, members, counters)
        else {
            continue;
        };
        validate_target_image_admission(request, target)?;
        return Ok((target.clone(), group_index));
    }
    Err(TargetSelectionError::Unavailable)
}

fn target_supports_images(target: &RouterTarget) -> bool {
    match &target.image_admission {
        ImageAdmission::Resolved(capacity) => capacity.is_some(),
        ImageAdmission::Upstream { supports_image } => *supports_image,
    }
}

fn validate_target_image_admission(
    request: &InferenceRequest,
    target: &RouterTarget,
) -> Result<(), TargetSelectionError> {
    // Decision requests carry no image input.
    let InferenceRequest::Chat(request) = request else {
        return Ok(());
    };
    match &target.image_admission {
        ImageAdmission::Resolved(capacity) => {
            super::images::validate_image_input_capacity(request, capacity.as_ref())
                .map_err(TargetSelectionError::InvalidImage)
        }
        ImageAdmission::Upstream {
            supports_image: false,
        } => super::images::validate_image_input_capacity(request, None)
            .map_err(TargetSelectionError::InvalidImage),
        ImageAdmission::Upstream {
            supports_image: true,
        } => super::images::validate_upstream_image_input_capacity(request)
            .map_err(TargetSelectionError::InvalidImage),
    }
}

fn select_group_member<'a>(
    route: &InferenceRoute,
    group_index: usize,
    selection: i32,
    members: Vec<&'a RouterTarget>,
    counters: &mut RouteCounterValues,
) -> Option<&'a RouterTarget> {
    let selection = FallbackGroupSelection::try_from(selection).ok()?;
    match selection {
        FallbackGroupSelection::Single => members.into_iter().next(),
        FallbackGroupSelection::RoundRobin => {
            if members.is_empty() {
                return None;
            }

            let counter = counters
                .entry((
                    route.inference_route_id.clone(),
                    route.generation,
                    group_index,
                ))
                .or_insert(0);
            let index = usize::try_from(*counter).ok()? % members.len();
            *counter = counter
                .checked_add(1)
                .expect("round-robin counter exhausted");
            members.into_iter().nth(index)
        }
        FallbackGroupSelection::Unspecified => None,
    }
}

fn unique_ready_target<'a>(
    targets: &'a [RouterTarget],
    deployment_id: &str,
) -> Option<&'a RouterTarget> {
    let mut targets = targets
        .iter()
        .filter(|target| target.deployment_id.as_str() == deployment_id);
    let target = targets.next()?;
    targets.next().is_none().then_some(target)
}

fn request_requires_image(request: &InferenceRequest) -> bool {
    image_count(request) > 0
}

/// Images in a chat request's messages; none in a decision.
pub(crate) fn image_count(request: &InferenceRequest) -> u32 {
    let InferenceRequest::Chat(request) = request else {
        return 0;
    };
    let images = request
        .messages
        .iter()
        .flat_map(|message| &message.content_parts)
        .filter(|part| {
            matches!(
                part.content,
                Some(
                    dotcore_proto::dotcore::inference::v1::chat_content_part::Content::ImageContent(
                        _
                    )
                )
            )
        })
        .count();
    u32::try_from(images).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use crate::serving_state::deployment_id_for_test;
    use dotcore_domain::{deployment::ModelDeploymentId, timing::Timing};
    use dotcore_proto::dotcore::inference::v1::{
        ChatContentPart, ChatImageContent, ChatImageMediaType, ChatMessage, ChatMessageRole,
        ChatRequest, DecisionRequest, FallbackGroup, chat_content_part,
    };
    use dotcore_site::{private_transport::PrivateNodeRole, worker_channels::WorkerChannels};

    use super::{
        test_support::{RoutingFixture, group, request},
        *,
    };
    use crate::{
        serving_state::{
            NodeDispatch, ServingTarget, activity::CloseOwner, node_target_for_test,
            upstream_target_for_test,
        },
        test_support::private_tls::TestAuthority,
    };

    #[tokio::test]
    async fn unavailable_image_admission_emits_a_bounded_router_event() {
        use dotcore_domain::test_support::tracing::{Record, capture_records};

        let routing = RoutingFixture::empty();
        let publisher = &routing.publisher;
        publisher.replace_node_targets(vec![node_target_for_test("deployment", &"b".repeat(64))]);
        let router = &routing.router;
        let route = Arc::new(route(
            "route",
            vec![group(FallbackGroupSelection::Single, &["deployment"])],
        ));
        let snapshot = Arc::new(CompiledRouteSnapshot::new(vec![(*route).clone()], &[]));

        let (result, records, _) = capture_records(|| {
            router.admit_route_groups(
                snapshot,
                route,
                &image_request("route", 1),
                (0, None),
                &BTreeSet::new(),
                RouteSelector::Named,
            )
        });

        assert!(matches!(result, Err(TargetSelectionError::Unavailable)));
        assert!(records.iter().any(|record| matches!(
            record,
            Record::Event { level, fields }
                if level == "WARN"
                    && fields.get("event_kind") == Some(&"\"inference_target_unavailable\"".to_owned())
                    && fields.get("route_name") == Some(&"route".to_owned())
                    && fields.get("error_kind") == Some(&"\"target_unavailable\"".to_owned())
        )));
    }

    #[test]
    fn a_route_lists_the_smallest_context_each_eligible_target_started_with_else_declares() {
        use dotcore_proto::dotcore::model::v1::{ModelDeploymentDeclaration, StartedContext};

        let started = |deployment_id: &str, context: Option<u64>| {
            node_target_for_test(deployment_id, &"b".repeat(64)).with_started_context(Some(
                StartedContext {
                    total_context_tokens: context.map(|context| context * 4),
                    context_tokens_per_request: context,
                    shared_context_contention: false,
                    overcommit: None,
                },
            ))
        };
        let mut not_eligible = started("not-eligible", Some(2_048));
        not_eligible.lifecycle_generation = 0;
        let targets = [
            started("above", Some(65_536)),
            started("large", Some(16_384)),
            started("small", Some(8_192)),
            not_eligible,
            started("outside", Some(4_096)),
            started("unreported", None),
            started("declared-ready", None),
        ]
        .into_iter()
        .map(|target| router_target(ServingTarget::Node(target)))
        .chain([router_target(ServingTarget::Upstream(
            upstream_target_for_test("upstream"),
        ))])
        .collect::<Vec<_>>();
        let routes = [
            route(
                "started",
                vec![
                    group(FallbackGroupSelection::Single, &["large", "not-eligible"]),
                    group(FallbackGroupSelection::Single, &["small", "upstream"]),
                ],
            ),
            route(
                "declared",
                vec![group(
                    FallbackGroupSelection::Single,
                    &["declared", "above"],
                )],
            ),
            route(
                "declared-unreported",
                vec![group(
                    FallbackGroupSelection::Single,
                    &["declared", "unreported"],
                )],
            ),
            route(
                "unreported",
                vec![group(
                    FallbackGroupSelection::Single,
                    &["unreported", "upstream"],
                )],
            ),
            route(
                "mixed",
                vec![group(
                    FallbackGroupSelection::Single,
                    &["above", "declared-ready"],
                )],
            ),
        ];
        // Each declares 32,768 tokens per request.
        let declared = |deployment_id: &str| ModelDeploymentDeclaration {
            model_deployment_id: deployment_id.to_owned(),
            snapshot: Some(dotcore_domain::test_support::model::local_model_snapshot(
                "model",
            )),
            ..Default::default()
        };
        let snapshot = CompiledRouteSnapshot::new(
            routes.to_vec(),
            &[
                declared("declared"),
                declared("above"),
                declared("declared-ready"),
            ],
        );

        let contexts = routes
            .iter()
            .map(|route| {
                (
                    route.name.as_str(),
                    route_context_per_request(&snapshot, route, &targets),
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            contexts,
            vec![
                ("started", Some(8_192)),
                // A target's started value wins over its smaller declared one.
                ("declared", Some(65_536)),
                ("declared-unreported", Some(32_768)),
                ("unreported", None),
                // A target that started with nothing to report counts its declared value.
                ("mixed", Some(32_768)),
            ]
        );
    }

    #[tokio::test]
    async fn unreachable_peer_target_is_refused_before_dispatch_and_falls_back_to_the_next_group() {
        let reserved = dotcore_domain::test_support::ports::reserve_port();
        let unreachable = std::net::SocketAddr::from(([127, 0, 0, 1], reserved.port()));
        let peer = NodeServingTarget::new(
            ModelDeploymentId("peer".to_owned()),
            1,
            "worker-one".to_owned(),
            dotcore_catalog::CatalogModelId("model-a".to_owned()),
            None,
            BTreeSet::from([InferenceRequestKind::Chat]),
            NodeDispatch {
                transport: crate::serving_state::NodeTransport::Remote {
                    address: unreachable.into(),
                },
                ..node_target_for_test("peer", &"b".repeat(64))
                    .dispatch()
                    .clone()
            },
        );
        let routing = RoutingFixture::empty();
        let publisher = &routing.publisher;
        publisher.replace_node_targets(vec![
            peer,
            node_target_for_test("fallback", &"b".repeat(64)),
        ]);
        let router = InferenceRouter::new(RouterDependencies {
            peers: peer_client(),
            ..routing.dependencies.clone()
        });
        let route = Arc::new(route(
            "route",
            vec![
                group(FallbackGroupSelection::Single, &["peer"]),
                group(FallbackGroupSelection::Single, &["fallback"]),
            ],
        ));
        let snapshot = Arc::new(CompiledRouteSnapshot::new(vec![(*route).clone()], &[]));
        let request = request("route");

        let lease = router
            .admit_route_groups(
                Arc::clone(&snapshot),
                Arc::clone(&route),
                &request,
                (0, None),
                &BTreeSet::new(),
                RouteSelector::Named,
            )
            .expect("peer target admitted");
        assert_eq!(lease.deployment_id(), "peer");
        let (_, client) = watch::channel(None);
        let (target, cancellation, _) = lease.into_request(client);
        let attempt = crate::router::adapters::invoke(
            target,
            request.clone(),
            cancellation,
            router.peer_client(),
            router.upstream_reach(),
        )
        .await;

        assert!(
            attempt
                .as_ref()
                .is_err_and(crate::inference::InferenceError::allows_fallback)
        );
        let Err(error) = attempt else {
            panic!("an unreachable worker must be refused");
        };
        assert!(matches!(
            &error,
            crate::inference::InferenceError::Unavailable(source)
                if source.to_string() == "worker refused or was unreachable before dispatch"
        ));
        let fallback = router
            .admit_fallback(
                snapshot,
                route,
                &request,
                1,
                &BTreeSet::from(["peer".to_owned()]),
                RouteSelector::Named,
            )
            .expect("next group admitted");
        assert_eq!(fallback.deployment_id(), "fallback");
    }

    #[tokio::test]
    async fn routes_admit_only_members_serving_the_request_kind() {
        let routing = RoutingFixture::kinds();
        let ready = |chat: bool, decision: bool| {
            let mut targets = Vec::new();
            if chat {
                targets.push(node_target_for_test("chat-model", &"b".repeat(64)));
            }
            if decision {
                targets.push(
                    node_target_for_test("decision-model", &"b".repeat(64))
                        .with_request_kinds(BTreeSet::from([InferenceRequestKind::Decision])),
                );
            }
            routing.publisher.replace_node_targets(targets);
        };
        let admitted = |request: &InferenceRequest| {
            routing
                .router
                .admit(request)
                .map(|lease| lease.deployment_id().to_owned())
        };

        ready(true, true);
        assert_eq!(
            admitted(&request("chat-only")).ok(),
            Some("chat-model".to_owned())
        );
        assert_eq!(
            admitted(&decision("decision-only")).ok(),
            Some("decision-model".to_owned())
        );
        assert_eq!(
            admitted(&request("mixed")).ok(),
            Some("chat-model".to_owned())
        );
        assert_eq!(
            admitted(&decision("mixed")).ok(),
            Some("decision-model".to_owned())
        );
        // A kind no member declares is invalid whatever is ready.
        assert!(matches!(
            admitted(&decision("chat-only")),
            Err(TargetSelectionError::RequestKindNotServed)
        ));
        assert!(matches!(
            admitted(&request("decision-only")),
            Err(TargetSelectionError::RequestKindNotServed)
        ));

        // A declared kind whose serving members are not ready is unavailable.
        ready(true, false);
        for route in ["decision-only", "mixed"] {
            assert!(
                matches!(
                    admitted(&decision(route)),
                    Err(TargetSelectionError::Unavailable)
                ),
                "{route}"
            );
        }
        ready(false, false);
        assert!(matches!(
            admitted(&decision("chat-only")),
            Err(TargetSelectionError::RequestKindNotServed)
        ));
    }

    #[tokio::test]
    async fn image_requests_are_invalid_only_on_routes_no_member_declares_image_input() {
        let routing = RoutingFixture::kinds();
        let admitted = |request: &InferenceRequest| {
            routing
                .router
                .admit(request)
                .map(|lease| lease.deployment_id().to_owned())
        };

        // No member declares image input: invalid whether or not the members are ready.
        for ready in [false, true] {
            routing.publisher.replace_node_targets(if ready {
                vec![node_target_for_test("chat-model", &"b".repeat(64))]
            } else {
                Vec::new()
            });
            let result = admitted(&image_request("chat-only", 1));
            assert!(
                matches!(result, Err(TargetSelectionError::ImageInputNotServed)),
                "ready {ready}: {:?}",
                result.err()
            );
        }

        // A member declares image input but isn't ready: unavailable, also in a later group.
        routing
            .publisher
            .replace_node_targets(vec![node_target_for_test("chat-model", &"b".repeat(64))]);
        for route in ["vision", "decision-then-vision"] {
            assert!(
                matches!(
                    admitted(&image_request(route, 1)),
                    Err(TargetSelectionError::Unavailable)
                ),
                "{route}"
            );
        }

        // Text requests don't depend on image declarations.
        assert_eq!(
            admitted(&request("chat-only")).ok(),
            Some("chat-model".to_owned())
        );
        assert!(matches!(
            admitted(&request("vision")),
            Err(TargetSelectionError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn a_closed_deployment_is_not_admitted_and_its_request_falls_to_another_member() {
        let routing = RoutingFixture::kinds();
        // Both members of the mixed route serve chat.
        routing.publisher.replace_node_targets(vec![
            node_target_for_test("chat-model", &"b".repeat(64)),
            node_target_for_test("decision-model", &"b".repeat(64)),
        ]);
        let admitted = |route: &str| {
            routing
                .router
                .admit(&request(route))
                .map(|lease| lease.deployment_id().to_owned())
        };
        routing
            .activity
            .close(&deployment_id_for_test("chat-model"), CloseOwner::IdlePause)
            .expect("idle close");

        assert_eq!(admitted("mixed").ok(), Some("decision-model".to_owned()));
        assert!(matches!(
            admitted("chat-only"),
            Err(TargetSelectionError::Unavailable)
        ));
        assert_eq!(
            routing
                .activity
                .activity(&deployment_id_for_test("chat-model"))
                .in_flight,
            0
        );

        routing
            .activity
            .reopen(&deployment_id_for_test("chat-model"), CloseOwner::IdlePause);
        assert_eq!(admitted("chat-only").ok(), Some("chat-model".to_owned()));
    }

    #[tokio::test]
    async fn an_admitted_request_counts_in_flight_until_its_claim_ends() {
        let routing = RoutingFixture::kinds();
        routing
            .publisher
            .replace_node_targets(vec![node_target_for_test("chat-model", &"b".repeat(64))]);

        let lease = routing.router.admit(&request("chat-only")).expect("lease");
        assert_eq!(
            routing
                .activity
                .activity(&deployment_id_for_test("chat-model"))
                .in_flight,
            1
        );
        let (_, _, claim) = lease.into_request(watch::channel(None).1);
        assert_eq!(
            routing
                .activity
                .activity(&deployment_id_for_test("chat-model"))
                .in_flight,
            1
        );
        drop(claim);

        assert_eq!(
            routing
                .activity
                .activity(&deployment_id_for_test("chat-model"))
                .in_flight,
            0
        );
    }

    #[tokio::test]
    async fn anonymous_fallback_waits_for_the_confirmed_upstream_revision() {
        use dotcore_proto::dotcore::{
            inference::v1::CreateRouteRequest, model::v1::ModelDeploymentLifecycleTransition,
        };

        let mut site = crate::test_support::routed_site(&["local"]);
        let mut upstream = crate::model::test_support::valid_upstream_desired_deployment();
        let id = upstream.model_deployment_id.clone();
        upstream.lifecycle_generation = 2;
        upstream.lifecycle_transition = ModelDeploymentLifecycleTransition::Create as i32;
        site.model_deployments.push(upstream);
        let fixture = RoutingFixture::over(&site, []);
        fixture
            .routes
            .create(CreateRouteRequest {
                name: "mixed".into(),
                enabled: true,
                allow_anonymous: true,
                fallback_groups: vec![
                    group(FallbackGroupSelection::Single, &["local"]),
                    group(FallbackGroupSelection::Single, &[&id]),
                ],
                confirmed_upstreams: [(id.clone(), 2)].into(),
                ..Default::default()
            })
            .unwrap();
        let router = &fixture.router;
        let token = router.anonymous_access("mixed").unwrap();
        let selector = RouteSelector::Anonymous(&token);
        let request = request("mixed");
        let fallback = || {
            let (routes, route) = router.resolve_route(&request, selector).unwrap();
            router.admit_fallback(routes, route, &request, 1, &BTreeSet::new(), selector)
        };
        let mut target = upstream_target_for_test(&id);
        fixture
            .publisher
            .publish(vec![ServingTarget::Upstream(target.clone())]);
        assert!(matches!(fallback(), Err(TargetSelectionError::Unavailable)));
        target.lifecycle_generation = 2;
        fixture
            .publisher
            .publish(vec![ServingTarget::Upstream(target)]);
        assert_eq!(fallback().unwrap().deployment_id(), id);
    }

    #[tokio::test]
    async fn upstream_targets_are_never_admitted_for_decisions() {
        let routing = RoutingFixture::kinds();
        // The decision member is served by an upstream target, which serves chat only.
        routing
            .publisher
            .publish(vec![ServingTarget::Upstream(upstream_target_for_test(
                "decision-model",
            ))]);

        assert!(matches!(
            routing.router.admit(&decision("decision-only")),
            Err(TargetSelectionError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn a_decision_refused_before_engine_work_falls_back_to_the_next_group() {
        use crate::router::peer_service::test_support::{Fixture, GENERATION, Script};

        let decision_kinds = || BTreeSet::from([InferenceRequestKind::Decision]);
        for script in [Script::UnsupportedRequestKind, Script::RefuseConnection] {
            let node = Fixture::serving(script);
            let first = NodeServingTarget::new(
                ModelDeploymentId(crate::router::peer_service::test_support::DEPLOYMENT.to_owned()),
                GENERATION,
                "worker-one".to_owned(),
                dotcore_catalog::CatalogModelId("model-a".to_owned()),
                None,
                decision_kinds(),
                NodeDispatch {
                    transport: crate::serving_state::NodeTransport::InProcess,
                    manager_session: Fixture::manager_session(),
                    node_incarnation: Fixture::node_incarnation(),
                    binding_token: node.binding_token.clone(),
                },
            );
            let routing = RoutingFixture::empty();
            let publisher = &routing.publisher;
            publisher.replace_node_targets(vec![
                first,
                node_target_for_test("fallback", &"b".repeat(64))
                    .with_request_kinds(decision_kinds()),
            ]);
            let router = InferenceRouter::new(RouterDependencies {
                peers: PeerInferenceClient::new(
                    WorkerChannels::trusting_no_worker(Timing::test().private),
                    node.admission(),
                ),
                ..routing.dependencies.clone()
            });
            let route = Arc::new(route(
                "route",
                vec![
                    group(
                        FallbackGroupSelection::Single,
                        &[crate::router::peer_service::test_support::DEPLOYMENT],
                    ),
                    group(FallbackGroupSelection::Single, &["fallback"]),
                ],
            ));
            let snapshot = Arc::new(CompiledRouteSnapshot::new(vec![(*route).clone()], &[]));
            let request = decision("route");

            let lease = router
                .admit_route(Arc::clone(&snapshot), Arc::clone(&route), &request)
                .expect("first decision member admitted");
            let first_deployment = lease.deployment_id().to_owned();
            let (_, client) = watch::channel(None);
            let (target, cancellation, _) = lease.into_request(client);
            let attempt = crate::router::adapters::invoke(
                target,
                request.clone(),
                cancellation,
                router.peer_client(),
                router.upstream_reach(),
            )
            .await;

            assert_eq!(
                first_deployment,
                crate::router::peer_service::test_support::DEPLOYMENT
            );
            assert!(
                attempt
                    .as_ref()
                    .is_err_and(crate::inference::InferenceError::allows_fallback)
            );
            assert_eq!(
                node.invoker.invoked_requests(),
                std::slice::from_ref(&request)
            );
            let fallback = router
                .admit_fallback(
                    snapshot,
                    route,
                    &request,
                    1,
                    &BTreeSet::from([first_deployment]),
                    RouteSelector::Named,
                )
                .expect("next group admitted");
            assert_eq!(fallback.deployment_id(), "fallback");
        }
    }

    #[tokio::test]
    async fn an_invalid_canonical_request_is_refused_before_any_route_or_target() {
        let routing = RoutingFixture::empty();
        let router = &routing.router;
        let invalid_chat = InferenceRequest::Chat(ChatRequest {
            model_id: "route".to_owned(),
            request_extensions_json: Some(r#"{"model":"other-route"}"#.to_owned()),
            ..Default::default()
        });
        let invalid_decision = InferenceRequest::Decision(DecisionRequest {
            model_id: "route".to_owned(),
            ..Default::default()
        });

        assert!(matches!(
            router.admit(&invalid_chat),
            Err(TargetSelectionError::InvalidRequest(error))
                if error == InvalidRequest::invalid_field(Some("model"))
        ));
        assert!(matches!(
            router.admit(&invalid_decision),
            Err(TargetSelectionError::InvalidRequest(error))
                if error == InvalidRequest::invalid_field(Some("state"))
        ));
    }

    #[test]
    fn ordered_fallback_skips_an_ineligible_group_and_selects_the_next_group() {
        let route = route(
            "fallback-route",
            vec![
                group(FallbackGroupSelection::Single, &["not-ready"]),
                group(FallbackGroupSelection::Single, &["ready"]),
            ],
        );
        let mut counters = BTreeMap::new();

        let (target, group) = select_route_target(
            &route,
            &[target("ready")],
            &request("fallback-route"),
            &mut counters,
            0,
            None,
            &BTreeSet::new(),
        )
        .expect("ready target");
        assert_eq!(target.deployment_id, deployment_id_for_test("ready"));
        assert_eq!(group, 1);
    }

    #[test]
    fn a_round_robin_group_with_no_ready_member_is_skipped_for_the_next_group() {
        let route = route(
            "balanced-route",
            vec![
                group(FallbackGroupSelection::RoundRobin, &["not-ready"]),
                group(FallbackGroupSelection::Single, &["ready"]),
            ],
        );
        let mut counters = BTreeMap::new();

        let (target, group) = select_route_target(
            &route,
            &[target("ready")],
            &request("balanced-route"),
            &mut counters,
            0,
            None,
            &BTreeSet::new(),
        )
        .expect("ready target");

        assert_eq!(target.deployment_id, deployment_id_for_test("ready"));
        assert_eq!(group, 1);
        assert!(counters.is_empty());
    }

    #[test]
    fn round_robin_uses_declared_member_order_with_a_route_generation_scoped_counter() {
        let route = route(
            "balanced-route",
            vec![group(
                FallbackGroupSelection::RoundRobin,
                &["first", "second"],
            )],
        );
        let targets = [target("first"), target("second")];
        let mut counters = BTreeMap::new();

        let selected = (0..3)
            .map(|_| {
                select_route_target(
                    &route,
                    &targets,
                    &request("balanced-route"),
                    &mut counters,
                    0,
                    None,
                    &BTreeSet::new(),
                )
                .expect("round-robin route admission")
                .0
                .deployment_id
                .0
            })
            .collect::<Vec<_>>();

        assert_eq!(selected, ["first", "second", "first"]);
    }

    #[test]
    fn a_route_snapshot_change_discards_round_robin_counters_before_a_deleted_route_is_recreated() {
        let route = route(
            "balanced-route",
            vec![group(
                FallbackGroupSelection::RoundRobin,
                &["first", "second"],
            )],
        );
        let targets = [target("first"), target("second")];
        let mut counters = RouteCounters::default();
        let initial = Arc::new(CompiledRouteSnapshot::new(vec![route.clone()], &[]));

        synchronize_counters(&mut counters, &initial);
        let first = select_route_target(
            &route,
            &targets,
            &request("balanced-route"),
            &mut counters.values,
            0,
            None,
            &BTreeSet::new(),
        )
        .expect("initial round-robin admission");
        assert_eq!(first.0.deployment_id, deployment_id_for_test("first"));

        let deleted = Arc::new(CompiledRouteSnapshot::default());
        synchronize_counters(&mut counters, &deleted);
        assert!(counters.values.is_empty());

        let recreated = Arc::new(CompiledRouteSnapshot::new(vec![route.clone()], &[]));
        synchronize_counters(&mut counters, &recreated);
        let first_after_recreation = select_route_target(
            &route,
            &targets,
            &request("balanced-route"),
            &mut counters.values,
            0,
            None,
            &BTreeSet::new(),
        )
        .expect("recreated round-robin admission");

        assert_eq!(
            first_after_recreation.0.deployment_id,
            deployment_id_for_test("first")
        );
    }

    #[test]
    fn a_safe_retry_cannot_reselect_an_attempted_deployment() {
        let route = route(
            "fallback-route",
            vec![
                group(FallbackGroupSelection::Single, &["first"]),
                group(FallbackGroupSelection::Single, &["second"]),
            ],
        );
        let mut counters = BTreeMap::new();
        let attempted = BTreeSet::from(["first".to_owned()]);

        let (target, group) = select_route_target(
            &route,
            &[target("first"), target("second")],
            &request("fallback-route"),
            &mut counters,
            1,
            None,
            &attempted,
        )
        .expect("second fallback group");
        assert_eq!(target.deployment_id, deployment_id_for_test("second"));
        assert_eq!(group, 1);
    }

    #[test]
    fn route_membership_selects_an_upstream_target_by_deployment_id() {
        let route = route(
            "dotcore-route",
            vec![group(
                FallbackGroupSelection::Single,
                &["upstream-deployment"],
            )],
        );
        let upstream = upstream_target_for_test("upstream-deployment");
        let (target, _) = select_route_target(
            &route,
            &[router_target(ServingTarget::Upstream(upstream.clone()))],
            &request("dotcore-route"),
            &mut BTreeMap::new(),
            0,
            None,
            &BTreeSet::new(),
        )
        .expect("route member target");

        assert_eq!(
            target.deployment_id,
            deployment_id_for_test("upstream-deployment")
        );
        assert!(
            matches!(target.target, SelectedInferenceTarget::Upstream(selected) if selected == upstream)
        );
    }

    #[test]
    fn upstream_image_admission_uses_the_selected_target_capability() {
        let route = route(
            "route",
            vec![group(
                FallbackGroupSelection::Single,
                &["upstream-deployment"],
            )],
        );
        let unsupported = upstream_target_for_test("upstream-deployment");

        assert!(matches!(
            select_route_target(
                &route,
                &[router_target(ServingTarget::Upstream(unsupported))],
                &image_request("route", 1),
                &mut BTreeMap::new(),
                0,
                None,
                &BTreeSet::new(),
            ),
            Err(TargetSelectionError::Unavailable)
        ));

        let mut supported = upstream_target_for_test("upstream-deployment");
        supported.supports_image = true;
        assert!(matches!(
            select_route_target(
                &route,
                &[router_target(ServingTarget::Upstream(supported))],
                &image_request("route", 1),
                &mut BTreeMap::new(),
                0,
                None,
                &BTreeSet::new(),
            ),
            Err(TargetSelectionError::InvalidImage(_))
        ));
    }

    #[test]
    fn image_count_is_checked_on_the_selected_member_without_fallback() {
        use crate::router::images::tests::{capacity, image};

        let local = |id, limit, pixels| {
            let mut node = node_target_for_test(id, &"b".repeat(64));
            node.image_capacity = Some(ResolvedModelImageInputCapacity {
                maximum_image_count: limit,
                maximum_pixels: 2,
                maximum_total_pixels: pixels,
                ..capacity()
            });
            router_target(ServingTarget::Node(node))
        };
        let mut upstream = upstream_target_for_test("external");
        upstream.supports_image = true;
        let targets = [
            local("one", 1, None),
            router_target(ServingTarget::Upstream(upstream)),
            local("three-pixels", 2, Some(3)),
            local("two", 2, Some(4)),
        ];
        let route = route(
            "route",
            targets
                .iter()
                .map(|member| group(FallbackGroupSelection::Single, &[&member.deployment_id.0]))
                .collect(),
        );
        let request = image_request_with_bytes("route", 2, image(2, 1, image::ImageFormat::Png));
        let select = |start| {
            select_route_target(
                &route,
                &targets,
                &request,
                &mut BTreeMap::new(),
                start,
                None,
                &BTreeSet::new(),
            )
            .map(|(target, _)| target.deployment_id.0)
        };

        for start in [0, 1] {
            let Err(TargetSelectionError::InvalidImage(error)) = select(start) else {
                panic!("group {start} must reject two images");
            };
            assert_eq!(
                error.to_string(),
                "Image exceeds selected model capacity: request has 2 images; maximum is 1"
            );
        }
        let Err(TargetSelectionError::InvalidImage(error)) = select(2) else {
            panic!("both occurrences must count against the selected pixel budget");
        };
        assert_eq!(
            error.to_string(),
            "Image exceeds selected model capacity: request exceeds 3 total image pixels"
        );
        assert_eq!(select(3).expect("two-image member"), "two");
    }

    #[test]
    fn missing_duplicate_or_stale_route_members_fail_closed() {
        let route = route(
            "route",
            vec![group(FallbackGroupSelection::Single, &["deployment"])],
        );
        let mut stale = target("deployment");
        stale.reconcile_generation = 0;

        for targets in [
            vec![],
            vec![target("deployment"), target("deployment")],
            vec![stale],
        ] {
            assert!(matches!(
                select_route_target(
                    &route,
                    &targets,
                    &request("route"),
                    &mut BTreeMap::new(),
                    0,
                    None,
                    &BTreeSet::new(),
                ),
                Err(TargetSelectionError::Unavailable)
            ));
        }
    }

    #[test]
    fn routes_only_discover_eligible_members() {
        let route = route(
            "route",
            vec![group(FallbackGroupSelection::Single, &["deployment"])],
        );
        assert!(route_has_eligible_text_target(
            &route,
            &[target("deployment")]
        ));
        assert!(!route_has_eligible_text_target(&route, &[target("other")]));
    }

    #[tokio::test]
    async fn discovery_lists_a_route_with_a_wakeable_member_only_when_it_declares_chat() {
        let (signals, _inbox) = crate::serving_state::wake::wake_channel(
            Arc::new(dotcore_domain::clock::VirtualClock::starting_at(
                std::time::UNIX_EPOCH,
            )),
            Timing::test().scheduling,
        );
        let routing = RoutingFixture::kinds();
        let router = routing.router_waking_through(signals.clone());
        let listed = || {
            router
                .available_models()
                .models
                .into_iter()
                .map(|model| model.model_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(listed(), [] as [String; 0]);

        signals.publish_wakeable_for_test(&["decision-model"]);
        assert_eq!(listed(), [] as [String; 0]);

        signals.publish_wakeable_for_test(&["chat-model", "decision-model"]);
        assert_eq!(listed(), ["chat-only", "mixed"]);
    }

    #[tokio::test]
    async fn a_closed_deployment_drops_out_of_discovery() {
        let routing = RoutingFixture::kinds();
        routing
            .publisher
            .replace_node_targets(vec![node_target_for_test("chat-model", &"b".repeat(64))]);
        let listed = || {
            routing
                .router
                .available_models()
                .models
                .into_iter()
                .map(|model| model.model_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(listed(), ["chat-only", "mixed"]);

        routing
            .activity
            .close(&deployment_id_for_test("chat-model"), CloseOwner::IdlePause)
            .expect("idle close");
        assert_eq!(listed(), [] as [String; 0]);

        routing
            .activity
            .reopen(&deployment_id_for_test("chat-model"), CloseOwner::IdlePause);
        assert_eq!(listed(), ["chat-only", "mixed"]);
    }

    fn peer_client() -> PeerInferenceClient {
        let authority = TestAuthority::new();
        let (worker_certificate, _) = authority.issue("site-one", "worker-one", true);
        PeerInferenceClient::new(
            WorkerChannels::new(
                &authority.private_configuration(
                    "site-one",
                    "manager-one",
                    PrivateNodeRole::Manager,
                    authority.issue("site-one", "manager-one", false),
                    [(
                        "worker-one",
                        PrivateNodeRole::Worker,
                        worker_certificate.as_slice(),
                    )],
                ),
                Timing::test().private,
            ),
            crate::router::peer_service::test_support::Fixture::installed(
                crate::router::peer_service::test_support::Script::Complete,
            )
            .admission(),
        )
    }

    fn route(name: &str, fallback_groups: Vec<FallbackGroup>) -> InferenceRoute {
        InferenceRoute {
            inference_route_id: format!("{name}-id"),
            name: name.to_owned(),
            enabled: true,
            fallback_groups,
            generation: 1,
            ..Default::default()
        }
    }

    fn target(deployment_id: &str) -> RouterTarget {
        router_target(ServingTarget::Node(node_target_for_test(
            deployment_id,
            &"b".repeat(64),
        )))
    }

    fn decision(model_id: &str) -> InferenceRequest {
        InferenceRequest::Decision(DecisionRequest {
            model_id: model_id.to_owned(),
            ..crate::router::peer_service::test_support::decision_request()
        })
    }

    fn image_request(model_id: &str, count: usize) -> InferenceRequest {
        image_request_with_bytes(model_id, count, Vec::new())
    }

    fn image_request_with_bytes(model_id: &str, count: usize, bytes: Vec<u8>) -> InferenceRequest {
        InferenceRequest::Chat(ChatRequest {
            model_id: model_id.to_owned(),
            messages: vec![ChatMessage {
                role: ChatMessageRole::User as i32,
                content_parts: (0..count)
                    .map(|_| ChatContentPart {
                        content: Some(chat_content_part::Content::ImageContent(ChatImageContent {
                            media_type: ChatImageMediaType::Png as i32,
                            encoded_data: bytes.clone(),
                        })),
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        })
    }
}

/// Routing fixtures shared by the router's admission tests: a router over a site's routes, and
/// the groups and requests they declare.
#[cfg(test)]
pub(crate) mod test_support {
    use std::{fs::OpenOptions, io::Write, os::unix::fs::OpenOptionsExt, sync::Arc};

    use dotcore_proto::dotcore::{
        catalog::v1::InferenceRequestKind,
        inference::v1::{
            ChatRequest, CreateRouteRequest, FallbackGroup, FallbackGroupSelection,
            SleepingMemberPolicy,
        },
        model::v1::model_deployment_snapshot::Source,
        site::v1::Site,
    };

    use super::{InferenceRouter, RouterDependencies};
    use crate::{
        inference::InferenceRequest,
        route_manager::{RouteAvailabilityTargetsSource, RouteDeclarationRepository, RouteManager},
        serving_state::{ServingTargetsPublisher, activity::ActivityTracker},
    };

    /// A router over a site's model deployments and routes; no target is ready until the test
    /// publishes one. Building one needs a Tokio runtime.
    pub(crate) struct RoutingFixture {
        pub(crate) router: InferenceRouter,

        /// The parts `router` is built from, for a test building another router over them.
        pub(crate) dependencies: RouterDependencies,

        pub(crate) routes: RouteManager,
        pub(crate) publisher: ServingTargetsPublisher,
        pub(crate) activity: ActivityTracker,

        /// The site the routes are declared in, for a test that changes it through another owner.
        pub(crate) site: dotcore_site::repository::SiteRepository,
        _directory: tempfile::TempDir,
    }

    impl RoutingFixture {
        /// A site declaring a chat model, a decision model and a vision model, with chat-only,
        /// decision-only, mixed, vision-only and decision-then-vision routes.
        pub(crate) fn kinds() -> Self {
            let mut site =
                crate::test_support::routed_site(&["chat-model", "decision-model", "vision-model"]);
            let vision = crate::model::engine::test_support::basalt::option_values(
                &crate::model::engine::test_support::basalt::configuration(),
                true,
                "int8",
                crate::model::engine::test_support::basalt::Drafting::Off,
            );
            site.model_deployments[2].snapshot = Some(
                crate::model::engine::test_support::basalt::local_model_snapshot_with(
                    "vision-model",
                    &vision,
                ),
            );
            let Some(Source::Local(local)) = site.model_deployments[1]
                .snapshot
                .as_mut()
                .and_then(|snapshot| snapshot.source.as_mut())
            else {
                panic!("local fixture snapshot");
            };
            local.request_kinds = vec![InferenceRequestKind::Decision as i32];
            let single = |members: &[&str]| group(FallbackGroupSelection::Single, members);
            Self::over(
                &site,
                [
                    ("chat-only", vec![single(&["chat-model"])]),
                    ("decision-only", vec![single(&["decision-model"])]),
                    (
                        "mixed",
                        vec![single(&["chat-model"]), single(&["decision-model"])],
                    ),
                    ("vision", vec![single(&["vision-model"])]),
                    (
                        "decision-then-vision",
                        vec![single(&["decision-model"]), single(&["vision-model"])],
                    ),
                ]
                .map(|(name, groups)| (name, groups, SleepingMemberPolicy::Unspecified)),
            )
        }

        /// A site with no model deployment and no route, for tests admitting from route
        /// snapshots they build themselves.
        pub(crate) fn empty() -> Self {
            Self::over(&crate::test_support::routed_site(&[]), [])
        }

        /// `site` with `routes`, each a name, its fallback groups and its sleeping member policy.
        pub(crate) fn over<const N: usize>(
            site: &Site,
            routes: [(&str, Vec<FallbackGroup>, SleepingMemberPolicy); N],
        ) -> Self {
            let directory = crate::test_support::canonical_tempdir().expect("site directory");
            let path = directory.path().join("site.yaml");
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)
                .expect("site fixture")
                .write_all(
                    dotcore_proto::yaml::to_string(site)
                        .expect("site YAML")
                        .as_bytes(),
                )
                .expect("write site fixture");
            let site = dotcore_site::repository::SiteRepository::load(
                &path,
                crate::test_support::site_declaration_rules(),
            )
            .expect("site");
            let (publisher, source) = ServingTargetsPublisher::new();
            let manager = RouteManager::new(
                RouteDeclarationRepository::new(site.clone()),
                RouteAvailabilityTargetsSource::new(source.clone()),
            )
            .expect("route manager");
            for (name, fallback_groups, policy) in routes {
                manager
                    .create(CreateRouteRequest {
                        name: name.to_owned(),
                        enabled: true,
                        fallback_groups,
                        sleeping_member_policy: policy as i32,
                        ..Default::default()
                    })
                    .expect("created route");
            }
            let activity = ActivityTracker::new(Arc::new(
                dotcore_domain::clock::VirtualClock::starting_at(std::time::UNIX_EPOCH),
            ));
            activity.follow_serving_targets(&source);
            let dependencies =
                RouterDependencies::for_test(source, manager.clone(), activity.clone());
            Self {
                router: InferenceRouter::new(dependencies.clone()),
                dependencies,
                routes: manager,
                publisher,
                activity,
                site,
                _directory: directory,
            }
        }

        /// Another router over the fixture's parts that signals wakes through `wakes`.
        pub(crate) fn router_waking_through(
            &self,
            wakes: crate::serving_state::wake::WakeSignals,
        ) -> InferenceRouter {
            InferenceRouter::new(RouterDependencies {
                wakes,
                ..self.dependencies.clone()
            })
        }
    }

    /// A fallback group of `members` picked by `selection`.
    pub(crate) fn group(selection: FallbackGroupSelection, members: &[&str]) -> FallbackGroup {
        FallbackGroup {
            selection: selection as i32,
            model_deployment_ids: members.iter().map(ToString::to_string).collect(),
        }
    }

    /// A chat request for route `model_id`.
    pub(crate) fn request(model_id: &str) -> InferenceRequest {
        InferenceRequest::Chat(ChatRequest {
            model_id: model_id.to_owned(),
            ..Default::default()
        })
    }
}
