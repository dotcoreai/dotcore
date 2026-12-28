//! Request admission policy applied between an inference request's head and its body.
//!
//! A listener picks the policy that fits who may reach it. The policy decides from the head what
//! an admitted request may reach, or refuses it before the body is read, so a caller that fails
//! the policy never makes the server buffer its request.

use std::time::Duration;

use futures_util::future::BoxFuture;
use tracing::Span;

use super::{
    connection::{ChatRoute, OpenAiRoute, selection_response},
    errors::OpenAiBodyReadError,
    request::OpenAiRequestHead,
    share::{SharedRoute, SharedRouteAccess, not_found},
};
use crate::{
    inference::{InferencePassthroughResponse, InferenceRequest},
    router::{
        openai::{self, OpenAiResponse},
        selection::{InferenceRouter, InferenceTargetLease, RouteSelector, TargetSelectionError},
    },
};

/// Notification that the admitted credential no longer grants access. It carries no credential.
pub(super) type CredentialEnded = BoxFuture<'static, ()>;
/// Decides from a request's head whether the request may go on to have its body read, and what
/// it may reach.
pub(crate) trait RequestHeadPolicy: Send + Sync {
    /// How long a request's head may take to arrive.
    fn header_deadline(&self) -> Duration;

    /// Checks any framing constraints the listener applies before admission, without reading the body.
    fn check_body_framing(&self, _head: &OpenAiRequestHead) -> Result<(), OpenAiBodyReadError> {
        Ok(())
    }

    /// Allows the request with what it may reach, or returns the response that refuses it.
    fn check(
        &self,
        head: &OpenAiRequestHead,
        open_routes: bool,
    ) -> Result<RequestAccess, OpenAiResponse>;

    /// Answers malformed authorization. Existing listeners retain their request error.
    fn malformed_authorization(&self, message: &'static str) -> OpenAiResponse {
        openai::error(400, "invalid_request_error", message)
    }
}

/// What an admitted request may reach.
pub(crate) enum RequestAccess {
    /// Every public endpoint and every enabled route, by its name.
    AnyRoute(Option<CredentialEnded>),

    /// Only routes open to callers without credentials on a protected site.
    Anonymous,

    /// Model discovery and chat for the one route a model share allows.
    SharedRoute(SharedRouteAccess),
}

impl RequestAccess {
    pub(super) fn take_credential_end(&mut self) -> Option<CredentialEnded> {
        match self {
            Self::AnyRoute(ended) => ended.take(),
            Self::Anonymous | Self::SharedRoute(_) => None,
        }
    }
    /// Model discovery as this access shows it.
    pub(super) fn models(&self, router: &InferenceRouter) -> OpenAiResponse {
        match self {
            Self::AnyRoute(_) => openai::models(router.available_models()),
            Self::Anonymous => openai::models(router.discover_models(true)),
            Self::SharedRoute(shared) => shared.models(router),
        }
    }

    /// The routes a `request` arriving on `route` may reach, or the answer refusing it.
    pub(super) fn scope<'a>(
        &'a self,
        token: Option<&'a std::sync::Arc<()>>,
        route: OpenAiRoute<'_>,
        request: &InferenceRequest,
    ) -> Result<RouteScope<'a>, OpenAiResponse> {
        match self {
            Self::AnyRoute(_) => Ok(RouteScope::Any),
            Self::Anonymous => token
                .map(RouteScope::Anonymous)
                .ok_or_else(super::response::authentication_required),
            Self::SharedRoute(shared) => match route {
                OpenAiRoute::Chat(ChatRoute::Completions) => shared
                    .admit_chat(request.model_id())
                    .map(RouteScope::Shared),
                // A share's policy admits only discovery and chat; this guards the endpoints it
                // never admits.
                OpenAiRoute::Chat(ChatRoute::Responses(_)) | OpenAiRoute::Decision(_) => {
                    Err(not_found())
                }
            },
        }
    }
}

/// The routes one admitted request may reach, kept from resolution through holds and fallback to
/// the name its answer carries.
#[derive(Clone, Copy)]
pub(super) enum RouteScope<'a> {
    /// Every enabled route, by its name.
    Any,

    /// A route that has continuously allowed this anonymous request.
    Anonymous(&'a std::sync::Arc<()>),

    /// The one route a model share allows, by its identity, answered under its shared name.
    Shared(SharedRoute<'a>),
}

impl<'a> RouteScope<'a> {
    /// How the request's route is resolved.
    pub(super) fn selector(self) -> RouteSelector<'a> {
        match self {
            Self::Any => RouteSelector::Named,
            Self::Anonymous(token) => RouteSelector::Anonymous(token),
            Self::Shared(shared) => shared.selector(),
        }
    }

    /// Whether `lease` may serve the request.
    pub(super) fn admits(self, lease: &InferenceTargetLease, span: &Span) -> bool {
        match self {
            Self::Any | Self::Anonymous(_) => true,
            Self::Shared(shared) => shared.admits(lease, span),
        }
    }

    /// The answer to a request no target was selected for. A shared request gets the share's one
    /// not-found answer, so it never learns which routes exist.
    pub(super) fn refusal(self, error: TargetSelectionError) -> OpenAiResponse {
        match (self, error) {
            (Self::Shared(_), TargetSelectionError::NotFound) => not_found(),
            (Self::Anonymous(_), TargetSelectionError::NotFound) => {
                super::response::authentication_required()
            }
            (_, error) => selection_response(error),
        }
    }

    /// The model name the answer carries for a request served by `route_name`.
    pub(super) fn answer_name<'b>(self, route_name: &'b str) -> &'b str
    where
        'a: 'b,
    {
        match self {
            Self::Any | Self::Anonymous(_) => route_name,
            Self::Shared(shared) => shared.name(),
        }
    }

    /// The answer to an engine's unsuccessful response.
    pub(super) fn engine_refusal(self, response: InferencePassthroughResponse) -> OpenAiResponse {
        match self {
            Self::Any | Self::Anonymous(_) => {
                openai::upstream(response.status, response.headers, response.body)
            }
            Self::Shared(shared) => shared.engine_refusal(response),
        }
    }
}
