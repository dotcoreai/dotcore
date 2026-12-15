//! The share entry point's request policy: what another site may reach through a model share.
//!
//! A request names the share entry point version it speaks and presents a share token; the
//! identity and access manager decides the one route the token allows. Only model discovery and
//! chat for the shared name get through, each share within its own limits, and answers carry the
//! shared name. Every other name or path gets the same not-found answer, so a share reveals
//! nothing else the site runs.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use dotcore_domain::timing::SharingTiming;
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{Span, debug, error};

use super::{
    policy::{RequestAccess, RequestHeadPolicy},
    request::{OpenAiRequestHead, path_component},
};
use crate::{
    access::{AccessManager, SHARE_VERSION, ShareGrant},
    inference::InferencePassthroughResponse,
    router::{
        openai::OpenAiResponse,
        selection::{
            InferenceRouter, InferenceTargetLease, RouteSelector, SelectedInferenceTarget,
        },
    },
};

/// The share entry point's policy: a request reaches the one route its share token allows, within
/// that share's limits.
pub(crate) struct SharePolicy {
    access: AccessManager,
    timing: SharingTiming,

    /// Each share's request slots, by share identity, created on its first admitted request.
    slots: Mutex<BTreeMap<String, ShareSlots>>,
}

impl SharePolicy {
    /// A policy deciding through `access`, with the deadlines and limits of `timing`.
    pub(crate) fn new(access: AccessManager, timing: SharingTiming) -> Self {
        Self {
            access,
            timing,
            slots: Mutex::new(BTreeMap::new()),
        }
    }

    /// Takes one of the share's slots for `endpoint`, or none when they are all in use.
    fn take_slot(&self, model_share_id: &str, endpoint: Endpoint) -> Option<OwnedSemaphorePermit> {
        let semaphore = {
            let mut slots = self.slots.lock().unwrap_or_else(|value| value.into_inner());
            let slots = slots
                .entry(model_share_id.to_owned())
                .or_insert_with(|| ShareSlots {
                    chat: Arc::new(Semaphore::new(self.timing.chat_requests_per_share)),
                    listings: Arc::new(Semaphore::new(self.timing.listings_per_share)),
                });
            Arc::clone(match endpoint {
                Endpoint::Chat => &slots.chat,
                Endpoint::Models => &slots.listings,
            })
        };
        semaphore.try_acquire_owned().ok()
    }
}

impl RequestHeadPolicy for SharePolicy {
    fn header_deadline(&self) -> Option<Duration> {
        Some(self.timing.header_deadline)
    }

    fn check(&self, head: &OpenAiRequestHead) -> Result<RequestAccess, OpenAiResponse> {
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
            .and_then(|token| self.access.authorize(token))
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
        let Some(slot) = self.take_slot(grant.model_share_id(), endpoint) else {
            debug!(
                event_kind = "share_request_refused",
                model_share_id = grant.model_share_id(),
                endpoint = endpoint.as_str(),
                reason = "busy",
                "share request refused"
            );
            return Err(busy(self.timing.retry_after));
        };
        debug!(
            event_kind = "share_request_admitted",
            model_share_id = grant.model_share_id(),
            endpoint = endpoint.as_str(),
            "share request admitted"
        );
        Ok(RequestAccess::SharedRoute(SharedRouteAccess {
            grant,
            access: self.access.clone(),
            _slot: slot,
        }))
    }
}

/// One admitted request's access through its share, holding one of the share's slots until the
/// request ends.
pub(crate) struct SharedRouteAccess {
    grant: ShareGrant,
    access: AccessManager,
    _slot: OwnedSemaphorePermit,
}

impl SharedRouteAccess {
    /// Model discovery through the share: exactly the shared route under its shared name, with
    /// its state, context per request and image input, whatever its state.
    pub(super) fn models(&self, router: &InferenceRouter) -> OpenAiResponse {
        let status = router.route_status(self.grant.inference_route_id());
        let mut model = json!({
            "id": self.grant.shared_name(),
            "object": "model",
            "created": 0,
            "owned_by": "dotcore",
            "dotcore": {
                "state": status.state.as_str(),
                "image_input": status.image_input,
            },
        });
        // The name follows the public listing, which follows OpenRouter's.
        if let Some(context) = status.context_per_request {
            model["context_length"] = json!(context);
        }
        json_response(200, &json!({"object": "list", "data": [model]}))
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
            crate::router::openai::upstream(response.status, response.headers, response.body)
        } else {
            crate::router::openai::upstream(response.status, Vec::new(), Vec::new())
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
    crate::router::openai::error(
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

/// One share's slots: chat requests and model listings counted apart, so a share busy with chat
/// still answers the receiving site's health check.
struct ShareSlots {
    chat: Arc<Semaphore>,
    listings: Arc<Semaphore>,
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
    Some(error_with_code(
        400,
        "invalid_request_error",
        message,
        "share_version_mismatch",
    ))
}

/// The token of a `Bearer` authorization value.
fn bearer_token(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// The answer to a missing, unknown or revoked share token.
fn invalid_token() -> OpenAiResponse {
    error_with_code(
        401,
        "authentication_error",
        "The share token is not valid; the share may have been revoked.",
        "invalid_share_token",
    )
}

/// The answer to a request over its share's limit, saying when to try again.
fn busy(retry_after: Duration) -> OpenAiResponse {
    let mut response = error_with_code(
        429,
        "rate_limit_error",
        "Too many requests through this share at once. Try again shortly.",
        "share_busy",
    );
    let seconds = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
    response
        .passthrough_headers
        .push(("retry-after".to_owned(), seconds.to_string()));
    response
}

fn error_with_code(status: u16, kind: &str, message: &str, code: &str) -> OpenAiResponse {
    json_response(
        status,
        &json!({"error": {"message": message, "type": kind, "param": null, "code": code}}),
    )
}

fn json_response(status: u16, body: &serde_json::Value) -> OpenAiResponse {
    OpenAiResponse {
        status,
        content_type: "application/json".to_owned(),
        body: serde_json::to_vec(body).expect("share entry point answers always serialize"),
        passthrough_headers: Vec::new(),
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
