//! Request admission policy applied between an inference request's head and its body.
//!
//! A listener picks the policy that fits who may reach it. The policy decides from the head what
//! an admitted request may reach, or refuses it before the body is read, so a caller that fails
//! the policy never makes the server buffer its request.

use std::time::Duration;

use super::{request::OpenAiRequestHead, share::SharedRouteAccess};
use crate::router::openai::OpenAiResponse;

/// Decides from a request's head whether the request may go on to have its body read, and what
/// it may reach.
pub(crate) trait RequestHeadPolicy: Send + Sync {
    /// How long a request's head may take to arrive; without one, only the request timeout bounds
    /// it.
    fn header_deadline(&self) -> Option<Duration>;

    /// Allows the request with what it may reach, or returns the response that refuses it.
    fn check(&self, head: &OpenAiRequestHead) -> Result<RequestAccess, OpenAiResponse>;
}

/// What an admitted request may reach.
pub(crate) enum RequestAccess {
    /// Every public endpoint and every enabled route, by its name.
    AnyRoute,

    /// Model discovery and chat for the one route a model share allows.
    SharedRoute(SharedRouteAccess),
}

/// The public inference listener's policy: it admits every request to every route.
pub(crate) struct PublicListenerPolicy;

impl RequestHeadPolicy for PublicListenerPolicy {
    fn header_deadline(&self) -> Option<Duration> {
        None
    }

    fn check(&self, _head: &OpenAiRequestHead) -> Result<RequestAccess, OpenAiResponse> {
        Ok(RequestAccess::AnyRoute)
    }
}
