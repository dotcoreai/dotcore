//! Route discovery and target selection over controller-published private targets.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::{Arc, Mutex},
};

use dotcore_proto::dotcore::catalog::v1::InferenceRequestKind;
use dotcore_proto::dotcore::inference::v1::{
    AvailableModel, AvailableModels, FallbackGroupSelection, InferenceRoute, SleepingMemberPolicy,
};
use tokio::sync::watch;
use tracing::{debug, debug_span, field, warn};

use super::{
    activity::{ActivityClaim, ActivityTracker},
    adapters::peer::PeerInferenceClient,
    cancellation::{RequestCancellation, RequestCancellationReason},
    metrics::{RequestMeter, RouterMetrics},
};
use crate::{
    inference::{InferenceRequest, InvalidRequest},
    model::controller::serving_targets::{
        NodeServingTarget, ServingTarget, ServingTargetsLease, ServingTargetsSource,
        UpstreamServingTarget,
    },
    model::resolved::ResolvedModelImageInputCapacity,
    route_manager::{CompiledRouteSnapshot, RouteManager},
    scheduler::{WakeSignals, WakeableDeployments},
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
    routes: Option<RouteManager>,
    peers: Option<PeerInferenceClient>,
    counters: Arc<Mutex<RouteCounters>>,
    metrics: Option<RouterMetrics>,
    activity: Option<ActivityTracker>,
    wakes: Option<RouterWakes>,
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

    /// The request counted in flight on the admitted deployment, when the router tracks activity.
    activity: Option<ActivityClaim>,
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
    ) -> (
        SelectedInferenceTarget,
        RequestCancellation,
        Option<ActivityClaim>,
    ) {
        let (_, route) = self.serving_targets.into_parts();
        (
            self.target,
            RequestCancellation::new(client, route),
            self.activity,
        )
    }
}

impl InferenceRouter {
    pub(crate) fn new(source: ServingTargetsSource) -> Self {
        Self {
            source,
            routes: None,
            peers: None,
            counters: Arc::new(Mutex::new(RouteCounters::default())),
            metrics: None,
            activity: None,
            wakes: None,
        }
    }

    /// Binds the router to the in-process route manager's immutable snapshots.
    pub(crate) fn with_routes(mut self, routes: RouteManager) -> Self {
        self.routes = Some(routes);
        self
    }

    /// Counts each admitted request in flight on `activity` and never admits a closed deployment.
    pub(crate) fn with_activity(mut self, activity: ActivityTracker) -> Self {
        self.activity = Some(activity);
        self
    }

    /// Lets the router signal the model scheduler to wake sleeping route members through
    /// `signals`, and hold requests until one is ready. One serving-target observer serves every
    /// held request, since observers are never removed.
    pub(crate) fn with_wakes(mut self, signals: WakeSignals) -> Self {
        let (changed, target_changes) = watch::channel(());
        self.source
            .register_change_observer(Arc::new(move || changed.send_replace(())));
        self.wakes = Some(RouterWakes {
            wakeable: signals.wakeable(),
            signals,
            target_changes,
        });
        self
    }

    /// Lets the router forward node-hosted targets over the manager's private peer client.
    pub(crate) fn with_peer_client(mut self, peers: PeerInferenceClient) -> Self {
        self.peers = Some(peers);
        self
    }

    /// Meters every request into `recorder` on `clock`, sampling in-flight requests of the
    /// routes this router is bound to. Must run inside a Tokio runtime, after binding routes.
    pub(crate) fn with_metrics(
        mut self,
        recorder: Arc<dyn dotcore_observability::MetricRecorder>,
        clock: Arc<dyn dotcore_domain::clock::Clock>,
    ) -> Self {
        self.metrics = Some(RouterMetrics::start(recorder, clock, self.routes.clone()));
        self
    }

    /// A meter for one request of `kind` whose route handling starts now; it records nothing
    /// without metrics.
    pub(crate) fn meter(&self, kind: InferenceRequestKind) -> RequestMeter {
        self.metrics.as_ref().map_or_else(
            || RequestMeter::unmetered(kind),
            |metrics| metrics.meter(kind),
        )
    }

    /// Returns the private peer client used to reach node-hosted targets, when configured.
    pub(crate) fn peer_client(&self) -> Option<&PeerInferenceClient> {
        self.peers.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn route_manager_pointer(&self) -> Option<usize> {
        self.routes.as_ref().map(RouteManager::shared_pointer)
    }

    /// Lists enabled route names that have at least one eligible text target open to requests, or
    /// a member a request wakes, with each route's context per request: the smallest one its
    /// eligible targets started with, else the one its members declare.
    pub(crate) fn available_models(&self) -> AvailableModels {
        let span = debug_span!(
            "inference_list_models",
            operation = "inference_list_models",
            model_count = field::Empty,
            outcome = field::Empty,
        );
        let mut targets = self.router_targets();
        if let Some(activity) = &self.activity {
            let admission = activity.admission();
            targets.retain(|target| admission.admits(&target.deployment_id));
        }
        let wakeable = self
            .wakes
            .as_ref()
            .map(|wakes| wakes.wakeable.current())
            .unwrap_or_default();
        let models = self
            .routes
            .as_ref()
            .map(RouteManager::snapshot)
            .map_or_else(Vec::new, |snapshot| {
                snapshot
                    .routes()
                    .iter()
                    .filter(|route| route.enabled)
                    .filter(|route| {
                        route_has_eligible_text_target(route, &targets)
                            || route_has_wakeable_chat_member(&snapshot, route, &wakeable)
                    })
                    .map(|route| AvailableModel {
                        model_id: route.name.clone(),
                        context_per_request: route_context_per_request(&snapshot, route, &targets),
                    })
                    .collect()
            });
        span.record("model_count", models.len());
        span.record("outcome", "success");
        AvailableModels { models }
    }

    /// Validates the canonical request, then resolves its route and atomically admits one of
    /// the route's eligible deployment targets. An invalid request never reaches a target.
    #[cfg(test)]
    pub(crate) fn admit(
        &self,
        request: &InferenceRequest,
    ) -> Result<InferenceTargetLease, TargetSelectionError> {
        let (routes, route) = self.resolve_route(request)?;
        self.admit_route(routes, route, request)
    }

    /// Validates the canonical request and resolves the enabled route it names, with the route
    /// snapshot it was read from. A request whose kind no route member declares is invalid,
    /// whether or not any member is ready.
    pub(crate) fn resolve_route(
        &self,
        request: &InferenceRequest,
    ) -> Result<(Arc<CompiledRouteSnapshot>, Arc<InferenceRoute>), TargetSelectionError> {
        validate_request(request).map_err(TargetSelectionError::InvalidRequest)?;
        let Some(routes) = &self.routes else {
            return Err(TargetSelectionError::Unavailable);
        };
        let routes = routes.snapshot();
        let route = routes
            .routes()
            .iter()
            .find(|route| route.name == request.model_id() && route.enabled)
            .cloned()
            .ok_or(TargetSelectionError::NotFound)?;
        if !routes
            .request_kinds(&route.inference_route_id)
            .contains(&request.kind())
        {
            return Err(TargetSelectionError::RequestKindNotServed);
        }
        Ok((routes, Arc::new(route)))
    }

    /// Atomically admits one of a resolved route's eligible deployment targets, from its first
    /// fallback group on.
    pub(crate) fn admit_route(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
    ) -> Result<InferenceTargetLease, TargetSelectionError> {
        self.admit_route_groups(routes, route, request, 0..usize::MAX, &BTreeSet::new())
    }

    /// Atomically admits one of the eligible deployment targets of a resolved route's first
    /// `group_count` fallback groups.
    pub(super) fn admit_route_before(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        group_count: usize,
    ) -> Result<InferenceTargetLease, TargetSelectionError> {
        self.admit_route_groups(routes, route, request, 0..group_count, &BTreeSet::new())
    }

    /// Admits the next declared fallback group from an already admitted route.
    pub(crate) fn admit_fallback(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        first_group_index: usize,
        attempted_deployments: &BTreeSet<String>,
    ) -> Result<InferenceTargetLease, TargetSelectionError> {
        self.admit_route_groups(
            routes,
            route,
            request,
            first_group_index..usize::MAX,
            attempted_deployments,
        )
    }

    fn admit_route_groups(
        &self,
        routes: Arc<CompiledRouteSnapshot>,
        route: Arc<InferenceRoute>,
        request: &InferenceRequest,
        groups: Range<usize>,
        attempted_deployments: &BTreeSet<String>,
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
        // A hold for earlier groups admits only them; the route stays served by a later group.
        let whole_route = groups.end >= route.fallback_groups.len();
        // Lock order: the serving targets, then the activity tracker, then the route counters.
        // Holding the tracker from the close check to the claim means a close is set either
        // before this admission sees the deployment or after it counts in flight.
        let admitted = self.source.admit(|targets| {
            let activity = self.activity.as_ref().map(ActivityTracker::admission);
            let targets = targets
                .iter()
                .filter(|target| {
                    activity
                        .as_ref()
                        .is_none_or(|activity| activity.admits(&target.deployment_id().0))
                })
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
                    groups,
                    attempted_deployments,
                )?
            };
            let claim = activity.map(|activity| activity.claim(&target.deployment_id));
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
                if whole_route {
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
                | TargetSelectionError::RequestKindNotServed,
            ) => {
                unreachable!(
                    "an admitted route is enabled, serves the kind and validated the request"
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

    /// The router's end of the wake channel, when it wakes sleeping members.
    pub(super) fn wakes(&self) -> Option<&RouterWakes> {
        self.wakes.as_ref()
    }

    /// Members of the first `group_count` fallback groups of a resolved route that declare they
    /// serve `request` and can't be admitted now, in fallback order: the ones a wake could bring
    /// back. The scheduler decides which of them, if any, wake.
    pub(super) fn wake_candidates(
        &self,
        routes: &CompiledRouteSnapshot,
        route: &InferenceRoute,
        request: &InferenceRequest,
        group_count: usize,
    ) -> Vec<String> {
        let ready = self
            .source
            .snapshot()
            .targets
            .iter()
            .map(|target| target.deployment_id().0.clone())
            .collect::<BTreeSet<_>>();
        let admittable = |deployment_id: &str| {
            ready.contains(deployment_id)
                && self
                    .activity
                    .as_ref()
                    .is_none_or(|activity| !activity.activity(deployment_id).is_closed())
        };
        let requires_image = request_requires_image(request);
        let mut candidates = Vec::new();
        for deployment_id in route
            .fallback_groups
            .iter()
            .take(group_count)
            .flat_map(|group| &group.model_deployment_ids)
        {
            if routes.member_declares(deployment_id, request.kind(), requires_image)
                && !admittable(deployment_id)
                && !candidates.contains(deployment_id)
            {
                candidates.push(deployment_id.clone());
            }
        }
        candidates
    }

    /// How many fallback groups of a resolved route a request waits for: up to and including the
    /// first group with a member a wake could bring back, when the route waits for its sleeping
    /// members. None when it doesn't wait or no such member is left.
    pub(super) fn waited_groups(
        &self,
        routes: &CompiledRouteSnapshot,
        route: &InferenceRoute,
        request: &InferenceRequest,
    ) -> Option<usize> {
        if route.sleeping_member_policy() != SleepingMemberPolicy::WaitForWake {
            return None;
        }
        let wakeable = self.wakes.as_ref()?.wakeable.current();
        let candidates = self.wake_candidates(routes, route, request, route.fallback_groups.len());
        route
            .fallback_groups
            .iter()
            .position(|group| {
                group.model_deployment_ids.iter().any(|deployment_id| {
                    wakeable.contains(deployment_id) && candidates.contains(deployment_id)
                })
            })
            .map(|index| index + 1)
    }

    /// Follows the route snapshots the router admits from; none without bound routes.
    pub(super) fn route_changes(&self) -> Option<watch::Receiver<()>> {
        self.routes.as_ref().map(RouteManager::changes)
    }

    fn router_targets(&self) -> Vec<RouterTarget> {
        self.source
            .snapshot()
            .targets
            .into_iter()
            .map(router_target)
            .collect()
    }
}

/// Validates the platform-owned shape of a canonical request of any kind, as every entry point
/// does before any target sees it.
pub(crate) fn validate_request(request: &InferenceRequest) -> Result<(), InvalidRequest> {
    match request {
        InferenceRequest::Chat(request) => super::request_controls::validate(request),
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RouterTarget {
    deployment_id: String,
    reconcile_generation: u64,
    target: SelectedInferenceTarget,
    lease_target: ServingTarget,
    image_admission: ImageAdmission,
    request_kinds: BTreeSet<InferenceRequestKind>,

    /// Context per request the engine reported once it started; none for upstream targets.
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
            deployment_id: target.deployment_id.0.clone(),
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
            deployment_id: target.deployment_id.0.clone(),
            reconcile_generation: target.reconcile_generation,
            image_admission: ImageAdmission::Upstream {
                supports_image: target.supports_image,
            },
            request_kinds,
            started_context_per_request: None,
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
                .or_else(|| snapshot.member_context_per_request(&target.deployment_id))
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
    wakeable: &BTreeSet<String>,
) -> bool {
    route
        .fallback_groups
        .iter()
        .flat_map(|group| &group.model_deployment_ids)
        .any(|deployment_id| {
            wakeable.contains(deployment_id)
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
    groups: Range<usize>,
    attempted_deployments: &BTreeSet<String>,
) -> Result<(RouterTarget, usize), TargetSelectionError> {
    let requires_image = request_requires_image(request);
    let kind = request.kind();
    for (group_index, group) in route
        .fallback_groups
        .iter()
        .enumerate()
        .take(groups.end)
        .skip(groups.start)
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
        .filter(|target| target.deployment_id == deployment_id);
    let target = targets.next()?;
    targets.next().is_none().then_some(target)
}

fn request_requires_image(request: &InferenceRequest) -> bool {
    let InferenceRequest::Chat(request) = request else {
        return false;
    };
    request.messages.iter().any(|message| {
        message.content_parts.iter().any(|part| {
            matches!(
                part.content,
                Some(
                    dotcore_proto::dotcore::inference::v1::chat_content_part::Content::ImageContent(
                        _
                    )
                )
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use dotcore_domain::timing::{SchedulingTiming, Timing};
    use dotcore_proto::dotcore::inference::v1::{
        ChatContentPart, ChatImageContent, ChatImageMediaType, ChatMessage, ChatRequest,
        DecisionRequest, FallbackGroup, SleepingMemberPolicy, chat_content_part,
    };
    use dotcore_site::{private_transport::PrivateNodeRole, worker_channels::WorkerChannels};

    use super::*;
    use crate::{
        model::{
            controller::serving_targets::{
                NodeDispatch, ServingTarget, ServingTargetsPublisher, node_target_for_test,
                upstream_target_for_test,
            },
            domain::ModelDeploymentId,
        },
        router::{activity::CloseOwner, hold::Admission, metrics::RequestMeter},
        test_support::private_tls::TestAuthority,
    };

    #[test]
    fn unavailable_image_admission_emits_a_bounded_router_event() {
        use dotcore_domain::test_support::tracing::{Record, capture_records};

        let (publisher, source) = ServingTargetsPublisher::new();
        publisher.replace_node_targets(vec![node_target_for_test("deployment", &"b".repeat(64))]);
        let router = InferenceRouter::new(source);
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
                0..usize::MAX,
                &BTreeSet::new(),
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
                transport: crate::model::controller::serving_targets::NodeTransport::Remote {
                    address: unreachable.into(),
                },
                ..node_target_for_test("peer", &"b".repeat(64))
                    .dispatch()
                    .clone()
            },
        );
        let (publisher, source) = ServingTargetsPublisher::new();
        publisher.replace_node_targets(vec![
            peer,
            node_target_for_test("fallback", &"b".repeat(64)),
        ]);
        let router = InferenceRouter::new(source).with_peer_client(peer_client());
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
                0..usize::MAX,
                &BTreeSet::new(),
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
        )
        .await;

        assert!(attempt.allows_fallback());
        let Err(error) = attempt.into_result() else {
            panic!("an unreachable worker must be refused");
        };
        assert!(matches!(
            &error,
            crate::router::adapters::AdapterError::PreDispatchUnavailable(source)
                if source.to_string() == "worker refused or was unreachable before dispatch"
        ));
        let fallback = router
            .admit_fallback(
                snapshot,
                route,
                &request,
                1,
                &BTreeSet::from(["peer".to_owned()]),
            )
            .expect("next group admitted");
        assert_eq!(fallback.deployment_id(), "fallback");
    }

    #[test]
    fn routes_admit_only_members_serving_the_request_kind() {
        let routing = KindRouting::new();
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

    #[test]
    fn a_closed_deployment_is_not_admitted_and_its_request_falls_to_another_member() {
        let routing = KindRouting::new();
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
            .close("chat-model", CloseOwner::IdlePause)
            .expect("idle close");

        assert_eq!(admitted("mixed").ok(), Some("decision-model".to_owned()));
        assert!(matches!(
            admitted("chat-only"),
            Err(TargetSelectionError::Unavailable)
        ));
        assert_eq!(routing.activity.activity("chat-model").in_flight, 0);

        routing.activity.reopen("chat-model", CloseOwner::IdlePause);
        assert_eq!(admitted("chat-only").ok(), Some("chat-model".to_owned()));
    }

    #[test]
    fn an_admitted_request_counts_in_flight_until_its_claim_ends() {
        let routing = KindRouting::new();
        routing
            .publisher
            .replace_node_targets(vec![node_target_for_test("chat-model", &"b".repeat(64))]);

        let lease = routing.router.admit(&request("chat-only")).expect("lease");
        assert_eq!(routing.activity.activity("chat-model").in_flight, 1);
        let (_, _, claim) = lease.into_request(watch::channel(None).1);
        assert_eq!(routing.activity.activity("chat-model").in_flight, 1);
        drop(claim);

        assert_eq!(routing.activity.activity("chat-model").in_flight, 0);
    }

    #[test]
    fn upstream_targets_are_never_admitted_for_decisions() {
        let routing = KindRouting::new();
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
                    transport: crate::model::controller::serving_targets::NodeTransport::InProcess,
                    manager_session: Fixture::manager_session(),
                    node_incarnation: Fixture::node_incarnation(),
                    binding_token: node.binding_token.clone(),
                },
            );
            let (publisher, source) = ServingTargetsPublisher::new();
            publisher.replace_node_targets(vec![
                first,
                node_target_for_test("fallback", &"b".repeat(64))
                    .with_request_kinds(decision_kinds()),
            ]);
            let router = InferenceRouter::new(source).with_peer_client(PeerInferenceClient::new(
                WorkerChannels::trusting_no_worker(Timing::test().private),
                node.admission(),
            ));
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
            )
            .await;

            assert_eq!(
                first_deployment,
                crate::router::peer_service::test_support::DEPLOYMENT
            );
            assert!(attempt.allows_fallback());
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
                )
                .expect("next group admitted");
            assert_eq!(fallback.deployment_id(), "fallback");
        }
    }

    #[test]
    fn an_invalid_canonical_request_is_refused_before_any_route_or_target() {
        let (_publisher, source) = ServingTargetsPublisher::new();
        let router = InferenceRouter::new(source);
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
        assert!(matches!(
            router.admit(&request("route")),
            Err(TargetSelectionError::Unavailable)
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
            0..usize::MAX,
            &BTreeSet::new(),
        )
        .expect("ready target");
        assert_eq!(target.deployment_id, "ready");
        assert_eq!(group, 1);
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
                    0..usize::MAX,
                    &BTreeSet::new(),
                )
                .expect("round-robin route admission")
                .0
                .deployment_id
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
            0..usize::MAX,
            &BTreeSet::new(),
        )
        .expect("initial round-robin admission");
        assert_eq!(first.0.deployment_id, "first");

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
            0..usize::MAX,
            &BTreeSet::new(),
        )
        .expect("recreated round-robin admission");

        assert_eq!(first_after_recreation.0.deployment_id, "first");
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
            1..usize::MAX,
            &attempted,
        )
        .expect("second fallback group");
        assert_eq!(target.deployment_id, "second");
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
            0..usize::MAX,
            &BTreeSet::new(),
        )
        .expect("route member target");

        assert_eq!(target.deployment_id, "upstream-deployment");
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
                0..usize::MAX,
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
                0..usize::MAX,
                &BTreeSet::new(),
            ),
            Err(TargetSelectionError::InvalidImage(_))
        ));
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
                    0..usize::MAX,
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

    #[test]
    fn discovery_lists_a_route_with_a_wakeable_member_only_when_it_declares_chat() {
        let (signals, _inbox) = crate::scheduler::wake_channel(
            Arc::new(dotcore_domain::clock::VirtualClock::starting_at(
                std::time::UNIX_EPOCH,
            )),
            Timing::test().scheduling,
        );
        let routing = KindRouting::new();
        let router = routing.router.clone().with_wakes(signals.clone());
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

    #[test]
    fn a_closed_deployment_drops_out_of_discovery() {
        let routing = KindRouting::new();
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
            .close("chat-model", CloseOwner::IdlePause)
            .expect("idle close");
        assert_eq!(listed(), [] as [String; 0]);

        routing.activity.reopen("chat-model", CloseOwner::IdlePause);
        assert_eq!(listed(), ["chat-only", "mixed"]);
    }

    #[tokio::test]
    async fn a_request_for_a_swap_closed_member_is_held_until_it_is_back() {
        let (signals, _inbox) = crate::scheduler::wake_channel(
            Arc::new(dotcore_domain::clock::VirtualClock::starting_at(
                std::time::UNIX_EPOCH,
            )),
            Timing::test().scheduling,
        );
        let routing = KindRouting::new();
        let router = routing.router.clone().with_wakes(signals);
        routing
            .publisher
            .replace_node_targets(vec![node_target_for_test("chat-model", &"b".repeat(64))]);
        let admitted = routing.activity.claim_for_test("chat-model");
        routing
            .activity
            .close("chat-model", CloseOwner::Swap)
            .expect("swap close");

        let request = request("chat-only");
        let (_cancel, mut cancellation) = watch::channel(None);
        let mut meter = RequestMeter::unmetered(request.kind());
        let (routes, route) = router.resolve_route(&request).expect("route");
        let mut admission = std::pin::pin!(router.admit_or_hold(
            routes,
            route,
            &request,
            &mut cancellation,
            &mut meter,
        ));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());

        // The member drains and pauses; the swap then reopens it and its wake brings it back.
        drop(admitted);
        routing.publisher.replace_node_targets(vec![]);
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert_eq!(routing.activity.activity("chat-model").in_flight, 0);

        routing.activity.reopen("chat-model", CloseOwner::Swap);
        routing
            .publisher
            .replace_node_targets(vec![node_target_for_test("chat-model", &"b".repeat(64))]);
        let std::task::Poll::Ready(Admission::Admitted(lease)) =
            futures_util::poll!(admission.as_mut())
        else {
            panic!("the held request is admitted once the member is back");
        };
        assert_eq!(lease.deployment_id(), "chat-model");
        assert_eq!(routing.activity.activity("chat-model").in_flight, 1);
    }

    #[tokio::test]
    async fn a_waiting_route_holds_for_its_sleeping_primary_and_serves_it_once_awake() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let request = request("waits");
        let (_cancel, mut cancellation) = watch::channel(None);
        let mut meter = RequestMeter::unmetered(request.kind());
        let mut admission = std::pin::pin!(admit(
            &fixture.router,
            &request,
            &mut cancellation,
            &mut meter
        ));

        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert_eq!(
            fixture.in_flight(),
            (0, 0),
            "no member is claimed while held"
        );
        assert_eq!(
            fixture.inbox.wake_next_held_for_test(),
            Some(vec!["primary".to_owned()])
        );
        assert_eq!(
            fixture.inbox.wake_next_held_for_test(),
            None,
            "one wake signal"
        );
        assert!(futures_util::poll!(admission.as_mut()).is_pending());

        fixture.ready(&["primary", "fallback"]);
        let lease = admitted(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "primary");
        assert_eq!(fixture.in_flight(), (1, 0));
        assert_eq!(fixture.inbox.background_for_test(), [] as [Vec<String>; 0]);
    }

    #[tokio::test]
    async fn a_waiting_route_serves_its_fallback_when_the_wake_fails_or_times_out() {
        let timing = Timing::test().scheduling;
        for wait_limit_passes in [false, true] {
            let mut fixture = SleepingPrimary::new(timing, true);
            let request = request("waits");
            let (_cancel, mut cancellation) = watch::channel(None);
            let mut meter = RequestMeter::unmetered(request.kind());
            let mut admission = std::pin::pin!(admit(
                &fixture.router,
                &request,
                &mut cancellation,
                &mut meter
            ));
            assert!(futures_util::poll!(admission.as_mut()).is_pending());
            assert_eq!(
                fixture.inbox.wake_next_held_for_test(),
                Some(vec!["primary".to_owned()])
            );
            assert!(futures_util::poll!(admission.as_mut()).is_pending());

            if wait_limit_passes {
                fixture.clock.advance(timing.wait_limit);
            } else {
                fixture
                    .inbox
                    .end_wake_for_test("primary", crate::scheduler::WakeEnd::Failed);
            }
            let lease = admitted(futures_util::poll!(admission));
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
                vec![vec!["primary".to_owned()]]
            };
            assert_eq!(fixture.inbox.background_for_test(), background);
        }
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
        let _waiting = fixture.signals.wake(vec!["spare".to_owned()]);
        let request = request("waits");
        let (_cancel, mut cancellation) = watch::channel(None);
        let mut meter = RequestMeter::unmetered(request.kind());

        let admission = std::pin::pin!(admit(
            &fixture.router,
            &request,
            &mut cancellation,
            &mut meter
        ));
        let lease = admitted(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "fallback");
        assert_eq!(fixture.in_flight(), (0, 1));
        assert_eq!(
            fixture.inbox.wake_next_held_for_test(),
            Some(vec!["spare".to_owned()]),
            "only the other deployment's wake was signalled for a held request"
        );
        assert_eq!(fixture.inbox.wake_next_held_for_test(), None);
        assert_eq!(
            fixture.inbox.background_for_test(),
            [vec!["primary".to_owned()]],
            "the primary still wakes in the background"
        );
    }

    #[tokio::test]
    async fn a_waiting_route_serves_its_fallback_at_once_when_the_primary_is_not_wakeable() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, false);
        let request = request("waits");
        let (_cancel, mut cancellation) = watch::channel(None);
        let mut meter = RequestMeter::unmetered(request.kind());

        let admission = std::pin::pin!(admit(
            &fixture.router,
            &request,
            &mut cancellation,
            &mut meter
        ));
        let lease = admitted(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "fallback");
        assert_eq!(fixture.inbox.wake_next_held_for_test(), None);
        assert_eq!(fixture.inbox.background_for_test(), [] as [Vec<String>; 0]);
    }

    #[tokio::test]
    async fn a_route_using_the_ready_member_wakes_its_primary_in_background() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let request = request("uses-ready");
        let (_cancel, mut cancellation) = watch::channel(None);
        let mut meter = RequestMeter::unmetered(request.kind());

        let admission = std::pin::pin!(admit(
            &fixture.router,
            &request,
            &mut cancellation,
            &mut meter
        ));
        let lease = admitted(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "fallback");
        assert_eq!(fixture.inbox.wake_next_held_for_test(), None);
        assert_eq!(
            fixture.inbox.background_for_test(),
            [vec!["primary".to_owned()]]
        );
    }

    #[tokio::test]
    async fn a_waiting_route_serves_a_ready_member_of_the_sleeping_members_group_at_once() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let request = request("same-group");
        let (_cancel, mut cancellation) = watch::channel(None);
        let mut meter = RequestMeter::unmetered(request.kind());

        let admission = std::pin::pin!(admit(
            &fixture.router,
            &request,
            &mut cancellation,
            &mut meter
        ));
        let lease = admitted(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "fallback");
        assert_eq!(fixture.inbox.wake_next_held_for_test(), None);
        assert_eq!(fixture.inbox.background_for_test(), [] as [Vec<String>; 0]);
    }

    #[tokio::test]
    async fn requests_falling_back_after_a_hold_take_turns_in_a_round_robin_fallback_group() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        fixture.ready(&["fallback", "spare"]);
        let request = request("waits-round-robin");
        let mut served = Vec::new();
        for _ in 0..4 {
            let (_cancel, mut cancellation) = watch::channel(None);
            let mut meter = RequestMeter::unmetered(request.kind());
            let mut admission = std::pin::pin!(admit(
                &fixture.router,
                &request,
                &mut cancellation,
                &mut meter
            ));
            assert!(futures_util::poll!(admission.as_mut()).is_pending());
            assert_eq!(
                fixture.inbox.wake_next_held_for_test(),
                Some(vec!["primary".to_owned()])
            );
            fixture
                .inbox
                .end_wake_for_test("primary", crate::scheduler::WakeEnd::Failed);
            served.push(
                admitted(futures_util::poll!(admission))
                    .deployment_id()
                    .to_owned(),
            );
        }

        assert_eq!(served, ["fallback", "spare", "fallback", "spare"]);
    }

    #[tokio::test]
    async fn a_client_going_away_during_a_hold_for_its_primary_ends_the_request() {
        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let request = request("waits");
        let (cancel, mut cancellation) = watch::channel(None);
        let mut meter = RequestMeter::unmetered(request.kind());
        let mut admission = std::pin::pin!(admit(
            &fixture.router,
            &request,
            &mut cancellation,
            &mut meter
        ));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert!(fixture.inbox.wake_next_held_for_test().is_some());

        cancel.send_replace(Some(RequestCancellationReason::ClientDisconnected));

        assert!(matches!(
            futures_util::poll!(admission),
            std::task::Poll::Ready(Admission::Cancelled(
                RequestCancellationReason::ClientDisconnected
            ))
        ));
        assert_eq!(fixture.in_flight(), (0, 0));
    }

    #[tokio::test]
    async fn a_route_deleted_or_disabled_during_a_hold_for_its_primary_admits_nothing() {
        use dotcore_proto::dotcore::inference::v1::{DeleteRouteRequest, ReplaceRouteRequest};

        for deleted in [true, false] {
            let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
            let request = request("waits");
            let (_cancel, mut cancellation) = watch::channel(None);
            let mut meter = RequestMeter::unmetered(request.kind());
            let mut admission = std::pin::pin!(admit(
                &fixture.router,
                &request,
                &mut cancellation,
                &mut meter
            ));
            assert!(futures_util::poll!(admission.as_mut()).is_pending());
            assert!(fixture.inbox.wake_next_held_for_test().is_some());

            let route = fixture.route("waits");
            if deleted {
                fixture
                    .routing
                    .routes
                    .delete(DeleteRouteRequest {
                        inference_route_id: route.inference_route_id,
                        expected_generation: route.generation,
                    })
                    .expect("deleted route");
            } else {
                fixture
                    .routing
                    .routes
                    .replace(ReplaceRouteRequest {
                        inference_route_id: route.inference_route_id,
                        expected_generation: route.generation,
                        name: route.name,
                        enabled: false,
                        fallback_groups: route.fallback_groups,
                        sleeping_member_policy: route.sleeping_member_policy,
                    })
                    .expect("disabled route");
            }

            assert!(
                matches!(
                    futures_util::poll!(admission),
                    std::task::Poll::Ready(Admission::Refused(TargetSelectionError::NotFound))
                ),
                "deleted: {deleted}"
            );
            assert_eq!(fixture.in_flight(), (0, 0));
        }
    }

    #[tokio::test]
    async fn a_route_that_stops_waiting_during_a_hold_serves_its_ready_fallback() {
        use dotcore_proto::dotcore::inference::v1::ReplaceRouteRequest;

        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let request = request("waits");
        let (_cancel, mut cancellation) = watch::channel(None);
        let mut meter = RequestMeter::unmetered(request.kind());
        let mut admission = std::pin::pin!(admit(
            &fixture.router,
            &request,
            &mut cancellation,
            &mut meter
        ));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert!(fixture.inbox.wake_next_held_for_test().is_some());

        let route = fixture.route("waits");
        fixture
            .routing
            .routes
            .replace(ReplaceRouteRequest {
                inference_route_id: route.inference_route_id,
                expected_generation: route.generation,
                name: route.name,
                enabled: true,
                fallback_groups: route.fallback_groups,
                sleeping_member_policy: SleepingMemberPolicy::UseReady as i32,
            })
            .expect("replaced route");

        let lease = admitted(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "fallback");
    }

    #[tokio::test]
    async fn a_held_request_is_served_by_a_group_added_to_its_route_during_the_hold() {
        use dotcore_proto::dotcore::inference::v1::ReplaceRouteRequest;

        let mut fixture = SleepingPrimary::new(Timing::test().scheduling, true);
        let request = request("primary-only");
        let (_cancel, mut cancellation) = watch::channel(None);
        let mut meter = RequestMeter::unmetered(request.kind());
        let mut admission = std::pin::pin!(admit(
            &fixture.router,
            &request,
            &mut cancellation,
            &mut meter
        ));
        assert!(futures_util::poll!(admission.as_mut()).is_pending());
        assert!(fixture.inbox.wake_next_held_for_test().is_some());

        let route = fixture.route("primary-only");
        let mut fallback_groups = route.fallback_groups;
        fallback_groups.push(group(FallbackGroupSelection::Single, &["fallback"]));
        fixture
            .routing
            .routes
            .replace(ReplaceRouteRequest {
                inference_route_id: route.inference_route_id,
                expected_generation: route.generation,
                name: route.name,
                enabled: true,
                fallback_groups,
                sleeping_member_policy: route.sleeping_member_policy,
            })
            .expect("replaced route");

        let lease = admitted(futures_util::poll!(admission));
        assert_eq!(lease.deployment_id(), "fallback");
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

    /// A router over a site's model deployments and routes; no target is ready until the test
    /// publishes one.
    struct KindRouting {
        router: InferenceRouter,
        routes: RouteManager,
        publisher: ServingTargetsPublisher,
        activity: ActivityTracker,
        _directory: tempfile::TempDir,
    }

    impl KindRouting {
        /// A site declaring a chat model and a decision model, with a chat-only, a decision-only,
        /// and a mixed route.
        fn new() -> Self {
            use dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source;

            let mut site = crate::test_support::routed_site(&["chat-model", "decision-model"]);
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
                ]
                .map(|(name, groups)| (name, groups, SleepingMemberPolicy::Unspecified)),
            )
        }

        /// A site declaring chat models `primary`, `fallback` and `spare`, with a `waits` and a
        /// `uses-ready` route of the first two in that fallback order, a `same-group` route that
        /// waits with both in one round-robin group, a `waits-round-robin` route whose fallback
        /// group is `fallback` and `spare` in round robin, and a `primary-only` route.
        fn fallback() -> Self {
            let single = |member: &str| group(FallbackGroupSelection::Single, &[member]);
            Self::over(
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
                        SleepingMemberPolicy::Unspecified,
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
            )
        }

        fn over<const N: usize>(
            site: &dotcore_proto::dotcore::site::v1::Site,
            routes: [(&str, Vec<FallbackGroup>, SleepingMemberPolicy); N],
        ) -> Self {
            use dotcore_proto::dotcore::inference::v1::CreateRouteRequest;

            let directory = crate::test_support::canonical_tempdir().expect("site directory");
            let path = directory.path().join("site.yaml");
            std::fs::write(
                &path,
                dotcore_proto::yaml::to_string(site).expect("site YAML"),
            )
            .expect("site fixture");
            let site = dotcore_site::repository::SiteRepository::load(
                &path,
                crate::test_support::site_declaration_rules(),
            )
            .expect("site");
            let (publisher, source) = ServingTargetsPublisher::new();
            let manager = RouteManager::new(
                crate::route_manager::RouteDeclarationRepository::new(site),
                crate::route_manager::RouteAvailabilityTargetsSource::new(source.clone()),
            )
            .expect("route manager");
            for (name, fallback_groups, policy) in routes {
                manager
                    .create(CreateRouteRequest {
                        name: name.to_owned(),
                        enabled: true,
                        fallback_groups,
                        sleeping_member_policy: policy as i32,
                    })
                    .expect("created route");
            }
            let activity = ActivityTracker::new(Arc::new(
                dotcore_domain::clock::VirtualClock::starting_at(std::time::UNIX_EPOCH),
            ));
            activity.follow_serving_targets(&source);
            Self {
                router: InferenceRouter::new(source)
                    .with_routes(manager.clone())
                    .with_activity(activity.clone()),
                routes: manager,
                publisher,
                activity,
                _directory: directory,
            }
        }
    }

    /// [`KindRouting::fallback`] with the fallback ready and the primary asleep, on a router
    /// that wakes members through a wake channel the test answers as the scheduler.
    struct SleepingPrimary {
        routing: KindRouting,
        router: InferenceRouter,
        signals: crate::scheduler::WakeSignals,
        inbox: crate::scheduler::WakeInbox,
        clock: dotcore_domain::clock::VirtualClock,
    }

    impl SleepingPrimary {
        /// Publishes the primary as wakeable when `wakeable`.
        fn new(timing: SchedulingTiming, wakeable: bool) -> Self {
            let clock = dotcore_domain::clock::VirtualClock::starting_at(std::time::UNIX_EPOCH);
            let (signals, inbox) = crate::scheduler::wake_channel(Arc::new(clock.clone()), timing);
            if wakeable {
                signals.publish_wakeable_for_test(&["primary"]);
            }
            let routing = KindRouting::fallback();
            let router = routing.router.clone().with_wakes(signals.clone());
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

        /// Requests in flight on the primary and the fallback.
        fn in_flight(&self) -> (usize, usize) {
            let in_flight = |deployment_id| self.routing.activity.activity(deployment_id).in_flight;
            (in_flight("primary"), in_flight("fallback"))
        }
    }

    /// Admits `request` on `router`, holding it as a connection does.
    fn admit<'a>(
        router: &'a InferenceRouter,
        request: &'a InferenceRequest,
        cancellation: &'a mut watch::Receiver<Option<RequestCancellationReason>>,
        meter: &'a mut RequestMeter,
    ) -> impl Future<Output = Admission> + 'a {
        let (routes, route) = router.resolve_route(request).expect("route");
        router.admit_or_hold(routes, route, request, cancellation, meter)
    }

    /// The lease of an ended admission that admitted; any other end fails the test.
    fn admitted(admission: std::task::Poll<Admission>) -> Box<InferenceTargetLease> {
        match admission {
            std::task::Poll::Ready(Admission::Admitted(lease)) => lease,
            std::task::Poll::Ready(Admission::Refused(error)) => panic!("refused: {error:?}"),
            std::task::Poll::Ready(Admission::NotReady(end)) => panic!("not ready: {end:?}"),
            std::task::Poll::Ready(Admission::Cancelled(reason)) => {
                panic!("cancelled: {reason:?}")
            }
            std::task::Poll::Pending => panic!("still held"),
        }
    }

    fn route(name: &str, fallback_groups: Vec<FallbackGroup>) -> InferenceRoute {
        InferenceRoute {
            inference_route_id: format!("{name}-id"),
            name: name.to_owned(),
            enabled: true,
            fallback_groups,
            sleeping_member_policy: SleepingMemberPolicy::Unspecified as i32,
            generation: 1,
        }
    }

    fn group(selection: FallbackGroupSelection, members: &[&str]) -> FallbackGroup {
        FallbackGroup {
            selection: selection as i32,
            model_deployment_ids: members.iter().map(ToString::to_string).collect(),
        }
    }

    fn target(deployment_id: &str) -> RouterTarget {
        router_target(ServingTarget::Node(node_target_for_test(
            deployment_id,
            &"b".repeat(64),
        )))
    }

    fn request(model_id: &str) -> InferenceRequest {
        InferenceRequest::Chat(ChatRequest {
            model_id: model_id.to_owned(),
            ..Default::default()
        })
    }

    fn decision(model_id: &str) -> InferenceRequest {
        InferenceRequest::Decision(DecisionRequest {
            model_id: model_id.to_owned(),
            ..crate::router::peer_service::test_support::decision_request()
        })
    }

    fn image_request(model_id: &str, count: usize) -> InferenceRequest {
        InferenceRequest::Chat(ChatRequest {
            model_id: model_id.to_owned(),
            messages: vec![ChatMessage {
                content_parts: (0..count)
                    .map(|_| ChatContentPart {
                        content: Some(chat_content_part::Content::ImageContent(ChatImageContent {
                            media_type: ChatImageMediaType::Png as i32,
                            encoded_data: Vec::new(),
                        })),
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        })
    }
}
