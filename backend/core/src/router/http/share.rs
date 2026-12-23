//! The share entry point's request policy: what another site may reach through a model share.
//!
//! A request names the share entry point version it speaks and presents a share token; the
//! identity and access manager decides the one route the token allows. Only model discovery and
//! chat for the shared name get through, and answers carry the shared name. Each share has its
//! own limits, and busy chats across all shares leave room for discovery. Every other name or
//! path gets the same not-found answer, so a share reveals nothing else the site runs. Until the
//! token check, a connection counts against its known site's places or a small pool for all
//! unknown sites.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use dotcore_domain::timing::SharingTiming;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{Span, debug, error};

use super::{
    errors::OpenAiBodyReadError,
    policy::{RequestAccess, RequestHeadPolicy},
    request::{OpenAiRequestHead, path_component},
};
use crate::{
    access::{
        ListedModelState, SHARE_INTENT_ADD, SHARE_VERSION, ShareGrant, ShareManager,
        SharedModelEntry, SharedModelFacts, SharedModelListing, TunnelPeer, VERSION_MISMATCH_CODE,
    },
    inference::InferencePassthroughResponse,
    router::{
        openai::{self, OpenAiResponse, error_response, json_response},
        selection::{
            InferenceRouter, InferenceTargetLease, RouteSelector, RouteState,
            SelectedInferenceTarget,
        },
    },
};

/// The share entry point's policy: a connection waits for its share check within its site's
/// places, and its request then reaches the one route its share token allows, within that
/// share's limits. Clones share one count of places.
#[derive(Clone)]
pub(crate) struct SharePolicy {
    access: ShareManager,
    timing: SharingTiming,
    unchecked: UncheckedConnections,
    chat: Arc<Semaphore>,
}

impl SharePolicy {
    /// A policy deciding through `access`, with the deadlines and limits of `timing`.
    pub(crate) fn new(access: ShareManager, timing: SharingTiming) -> Self {
        Self {
            access,
            timing,
            unchecked: UncheckedConnections::new(timing),
            chat: Arc::new(Semaphore::new(timing.chat_requests_total)),
        }
    }

    /// The policy for one connection from `peer`, holding one of the places before the share
    /// check: its own site's while `peer` is known to an active share, the pool every unknown
    /// site shares otherwise. None while those places are all held.
    pub(crate) fn admit(&self, peer: TunnelPeer) -> Option<ShareConnectionPolicy> {
        let known = self.access.knows(peer);
        let place = self.unchecked.take(peer, known);
        if place.is_none() {
            debug!(
                event_kind = "share_connection_refused",
                reason = if known {
                    "peer_limit"
                } else {
                    "unknown_peer_limit"
                },
                "share connection refused: its places before the share check are all held"
            );
        }
        Some(ShareConnectionPolicy {
            policy: self.clone(),
            peer,
            places: Mutex::new(ConnectionPlaces::Unchecked { _place: place? }),
        })
    }

    /// Judges one request from `peer` by its version, token, endpoint and share slots.
    fn check(
        &self,
        head: &OpenAiRequestHead,
        peer: TunnelPeer,
    ) -> Result<(SharedRouteAccess, CheckedPlaces), OpenAiResponse> {
        if let Some(response) = version_refusal(head.share_version()) {
            debug!(
                event_kind = "share_request_refused",
                reason = "version",
                "share request refused"
            );
            return Err(response);
        }
        let Some(grant) = head
            .authorization()
            .and_then(|value| bearer_token(value.expose()))
            .and_then(|token| self.access.authorize(token, peer))
        else {
            debug!(
                event_kind = "share_request_refused",
                reason = "token",
                "share request refused"
            );
            return Err(invalid_token());
        };
        let endpoint = match (head.method.as_str(), path_component(&head.path)) {
            ("GET", "/v1/models") => Endpoint::Models,
            ("POST", "/v1/chat/completions") => Endpoint::Chat,
            _ => {
                debug!(
                    event_kind = "share_request_refused",
                    model_share_id = grant.model_share_id(),
                    reason = "endpoint",
                    "share request refused"
                );
                return Err(not_found());
            }
        };
        let places = self
            .take_request_places(&grant, endpoint)
            .map_err(|reason| {
                debug!(
                    event_kind = "share_request_refused",
                    model_share_id = grant.model_share_id(),
                    endpoint = endpoint.as_str(),
                    reason,
                    "share request refused"
                );
                busy(self.timing.retry_after)
            })?;
        debug!(
            event_kind = "share_request_admitted",
            model_share_id = grant.model_share_id(),
            endpoint = endpoint.as_str(),
            "share request admitted"
        );
        Ok((
            SharedRouteAccess {
                grant,
                access: self.access.clone(),
                adds: head.share_intent() == Some(SHARE_INTENT_ADD),
            },
            places,
        ))
    }

    fn take_request_places(
        &self,
        grant: &ShareGrant,
        endpoint: Endpoint,
    ) -> Result<CheckedPlaces, &'static str> {
        let share = match endpoint {
            Endpoint::Chat => grant.take_chat_slot(),
            Endpoint::Models => grant.take_listing_slot(),
        }
        .ok_or("share_limit")?;
        let site_chat = match endpoint {
            Endpoint::Chat => Some(
                Arc::clone(&self.chat)
                    .try_acquire_owned()
                    .map_err(|_| "site_chat_limit")?,
            ),
            Endpoint::Models => None,
        };
        Ok(CheckedPlaces {
            _share: share,
            _site_chat: site_chat,
        })
    }
}

/// The share policy for one connection. It holds a place before the share check, and then
/// holds any admitted request's places until the connection closes.
pub(crate) struct ShareConnectionPolicy {
    policy: SharePolicy,
    peer: TunnelPeer,
    places: Mutex<ConnectionPlaces>,
}

impl RequestHeadPolicy for ShareConnectionPolicy {
    fn header_deadline(&self) -> Option<Duration> {
        Some(self.policy.timing.header_deadline)
    }

    fn check_body_framing(&self, head: &OpenAiRequestHead) -> Result<(), OpenAiBodyReadError> {
        // Reject invalid framing before negotiating the share version or checking the token.
        head.validate_body_framing()
    }

    fn check(&self, head: &OpenAiRequestHead) -> Result<RequestAccess, OpenAiResponse> {
        let (places, result) = match self.policy.check(head, self.peer) {
            Ok((access, places)) => (
                ConnectionPlaces::Checked { _places: places },
                Ok(RequestAccess::SharedRoute(access)),
            ),
            Err(response) => (ConnectionPlaces::Refused, Err(response)),
        };
        *self
            .places
            .lock()
            .unwrap_or_else(|value| value.into_inner()) = places;
        result
    }
}

/// One admitted request's access through its share.
pub(crate) struct SharedRouteAccess {
    grant: ShareGrant,
    access: ShareManager,

    /// Whether the request names the add as its intent.
    adds: bool,
}

impl SharedRouteAccess {
    /// Model discovery through the share: exactly the shared route under its shared name, with
    /// its state, context per request and image input, whatever its state. A listing that names
    /// the add as its intent also marks the share as added.
    pub(super) fn models(&self, router: &InferenceRouter) -> OpenAiResponse {
        if self.adds {
            self.access.record_acceptance(&self.grant);
        }
        let status = router.route_status(self.grant.inference_route_id());
        let model = SharedModelEntry::new(
            self.grant.shared_name(),
            status.context_per_request,
            SharedModelFacts {
                state: listed_state(status.state),
                image_input: status.image_input,
            },
        );
        json_response(200, SharedModelListing::of(model))
    }

    /// The shared route a chat request naming `requested_model` reaches, counting the request in
    /// the share's usage; the not-found answer for any other name.
    pub(super) fn admit_chat(
        &self,
        requested_model: &str,
    ) -> Result<SharedRoute<'_>, OpenAiResponse> {
        let inference_route_id = self
            .grant
            .route_for(requested_model)
            .ok_or_else(not_found)?;
        self.access.record_chat_request(&self.grant);
        Ok(SharedRoute {
            model_share_id: self.grant.model_share_id(),
            inference_route_id,
            shared_name: self.grant.shared_name(),
        })
    }
}

/// The one route a shared request is kept to from resolution to dispatch, and the name its answer
/// carries.
#[derive(Clone, Copy)]
pub(super) struct SharedRoute<'a> {
    model_share_id: &'a str,
    inference_route_id: &'a str,
    shared_name: &'a str,
}

impl<'a> SharedRoute<'a> {
    /// Resolves the route by its identity, so a rename or a reused name never moves the request.
    pub(super) fn selector(self) -> RouteSelector<'a> {
        RouteSelector::Identity(self.inference_route_id)
    }

    /// The name the request's answer carries.
    pub(super) fn name(self) -> &'a str {
        self.shared_name
    }

    /// Answers an engine's unsuccessful response to the friend. A client error describes the
    /// friend's own request, so it passes through; any other status can carry the owner's host
    /// details, so it is replaced by a fixed message with the same public status.
    pub(super) fn engine_refusal(self, response: InferencePassthroughResponse) -> OpenAiResponse {
        if (400..500).contains(&response.status) {
            openai::upstream(response.status, response.headers, response.body)
        } else {
            openai::upstream(response.status, Vec::new(), Vec::new())
        }
    }

    /// Whether `lease` may serve the request: a member of the shared route running on this site's
    /// own machines. Site rules already keep upstream members out of a shared route, so a refusal
    /// is logged as an error.
    pub(super) fn admits(self, lease: &InferenceTargetLease, span: &Span) -> bool {
        let admitted = lease.route().inference_route_id == self.inference_route_id
            && matches!(lease.target(), SelectedInferenceTarget::Peer(_));
        if !admitted {
            error!(
                parent: span,
                event_kind = "share_target_refused",
                model_share_id = self.model_share_id,
                inference_route_id = %lease.route().inference_route_id,
                deployment_id = lease.deployment_id(),
                "share request admitted a target outside its shared route's own machines",
            );
        }
        admitted
    }
}

/// The one answer to any name or path a share doesn't allow.
pub(super) fn not_found() -> OpenAiResponse {
    openai::error(
        404,
        "invalid_request_error",
        "The requested model or endpoint does not exist.",
    )
}

/// The endpoints a share serves, each with its own slots.
#[derive(Clone, Copy)]
enum Endpoint {
    Models,
    Chat,
}

impl Endpoint {
    fn as_str(self) -> &'static str {
        match self {
            Self::Models => "models",
            Self::Chat => "chat",
        }
    }
}

/// Admission changes from an unchecked place to request places, or releases the place on refusal.
enum ConnectionPlaces {
    Unchecked { _place: UncheckedPlace },

    Checked { _places: CheckedPlaces },

    Refused,
}

struct CheckedPlaces {
    _share: OwnedSemaphorePermit,
    _site_chat: Option<OwnedSemaphorePermit>,
}

/// The connections still before their share check: each known site within its own limit, and
/// every unknown site together within one small pool.
#[derive(Clone)]
struct UncheckedConnections {
    held: Arc<Mutex<UncheckedCounts>>,
    per_known_peer: usize,
    unknown: usize,
}

#[derive(Default)]
struct UncheckedCounts {
    known: HashMap<TunnelPeer, usize>,
    unknown: usize,
}

impl UncheckedConnections {
    fn new(timing: SharingTiming) -> Self {
        Self {
            held: Arc::default(),
            per_known_peer: timing.connections_per_peer,
            unknown: timing.unknown_peer_connections,
        }
    }

    /// A place for one more connection of `peer` among the known site's or the unknown pool's,
    /// or none while they are all held.
    fn take(&self, peer: TunnelPeer, known: bool) -> Option<UncheckedPlace> {
        let mut held = self.held.lock().unwrap_or_else(|held| held.into_inner());
        let (count, limit) = if known {
            (held.known.entry(peer).or_default(), self.per_known_peer)
        } else {
            (&mut held.unknown, self.unknown)
        };
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(UncheckedPlace {
            connections: self.clone(),
            known: known.then_some(peer),
        })
    }
}

/// One connection's place before its share check; dropping it frees the place.
struct UncheckedPlace {
    connections: UncheckedConnections,

    /// The known site holding the place; none for the unknown pool.
    known: Option<TunnelPeer>,
}

impl Drop for UncheckedPlace {
    fn drop(&mut self) {
        let mut held = self
            .connections
            .held
            .lock()
            .unwrap_or_else(|held| held.into_inner());
        match self.known {
            Some(peer) => {
                if let Some(count) = held.known.get_mut(&peer) {
                    *count -= 1;
                    if *count == 0 {
                        held.known.remove(&peer);
                    }
                }
            }
            None => held.unknown -= 1,
        }
    }
}

/// The answer to a request naming a share entry point version this build doesn't speak, telling
/// which side to update; none when it names this build's version.
fn version_refusal(named: Option<&str>) -> Option<OpenAiResponse> {
    let message = match named.map(str::parse::<u32>) {
        Some(Ok(version)) if version == SHARE_VERSION => return None,
        Some(Ok(version)) if version > SHARE_VERSION => {
            "The sharing site runs an older version of Dotcore; ask its owner to update Dotcore."
        }
        _ => {
            "The receiving site runs an older version of Dotcore; update Dotcore to use this share."
        }
    };
    Some(error_response(
        400,
        "invalid_request_error",
        message,
        None,
        Some(VERSION_MISMATCH_CODE),
    ))
}

/// The token of a `Bearer` authorization value.
pub(super) fn bearer_token(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// The answer to a missing, unknown or revoked share token.
fn invalid_token() -> OpenAiResponse {
    error_response(
        401,
        "authentication_error",
        "The share token is not valid; the share may have been revoked.",
        None,
        Some("invalid_share_token"),
    )
}

/// The answer to a request over a share or site limit, saying when to try again.
fn busy(retry_after: Duration) -> OpenAiResponse {
    let mut response = error_response(
        429,
        "rate_limit_error",
        "Too many requests at the sharing site. Try again shortly.",
        None,
        Some("share_busy"),
    );
    // Rounded up to whole seconds.
    let seconds = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
    response
        .passthrough_headers
        .push(("retry-after".to_owned(), seconds.to_string()));
    response
}

/// A route's state as the share listing shows it.
fn listed_state(state: RouteState) -> ListedModelState {
    match state {
        RouteState::Ready => ListedModelState::Ready,
        RouteState::Starting => ListedModelState::Starting,
        RouteState::Sleeping => ListedModelState::Sleeping,
        RouteState::Unavailable => ListedModelState::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::SharedRoute;
    use crate::{
        router::selection::test_support::{RoutingFixture, request},
        serving_state::{ServingTarget, node_target_for_test, upstream_target_for_test},
    };

    #[tokio::test]
    async fn only_a_local_member_of_the_shared_route_serves_a_shared_request() {
        let routing = RoutingFixture::kinds();
        let route_id = |name: &str| {
            routing
                .routes
                .snapshot()
                .routes()
                .iter()
                .find(|route| route.name == name)
                .expect("route")
                .inference_route_id
                .clone()
        };
        let (chat_only, mixed) = (route_id("chat-only"), route_id("mixed"));
        let shared = |inference_route_id| SharedRoute {
            model_share_id: "share-1",
            inference_route_id,
            shared_name: "friend-chat",
        };
        let span = tracing::Span::none();

        routing
            .publisher
            .replace_node_targets(vec![node_target_for_test("chat-model", &"b".repeat(64))]);
        let local = routing
            .router
            .admit(&request("chat-only"))
            .expect("local lease");
        routing
            .publisher
            .publish(vec![ServingTarget::Upstream(upstream_target_for_test(
                "chat-model",
            ))]);
        let upstream = routing
            .router
            .admit(&request("chat-only"))
            .expect("upstream lease");

        assert!(shared(&chat_only).admits(&local, &span));
        assert!(!shared(&mixed).admits(&local, &span));
        assert!(!shared(&chat_only).admits(&upstream, &span));
    }
}
