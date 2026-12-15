//! Request admission policy applied between an inference request's head and its body.
//!
//! A listener picks the policy that fits who may reach it. A refusal is answered before the body
//! is read, so a caller that fails the policy never makes the server buffer its request.

use super::request::OpenAiRequestHead;
use crate::router::openai::OpenAiResponse;

/// Decides from a request's head whether the request may go on to have its body read.
pub(crate) trait RequestHeadPolicy: Send + Sync {
    /// Allows the request, or returns the response that refuses it.
    fn check(&self, head: &OpenAiRequestHead) -> Result<(), OpenAiResponse>;
}

/// The public inference listener's policy: it admits every request.
pub(crate) struct PublicListenerPolicy;

impl RequestHeadPolicy for PublicListenerPolicy {
    fn check(&self, _head: &OpenAiRequestHead) -> Result<(), OpenAiResponse> {
        Ok(())
    }
}
