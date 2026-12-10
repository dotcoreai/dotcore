//! One engine invocation and its outcome.
//!
//! Engines answer a canonical request through an invoker that makes one attempt, without routes
//! or retries. The outcome is a response, a stream of events, or a failure that says whether the
//! router may still try another target.

use std::{future::Future, pin::Pin, sync::Arc};

use dotcore_proto::dotcore::inference::v1::{
    ChatCompletionResult, ChatRequest, ChatStreamEvent, DecisionRequest, DecisionResult,
};
use tokio::sync::mpsc;

use super::{InferenceCancellation, InferenceCancellationReason, InvalidRequest};

/// Boxed future returned by one engine probe or invocation operation.
pub(crate) type InferenceFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Stream of canonical inference events from one admitted invocation.
pub(crate) type InferenceEventStream = mpsc::Receiver<Result<ChatStreamEvent, InferenceError>>;

/// Performs one inference attempt without selecting routes or retries.
pub(crate) trait EngineInvoker: Send + Sync {
    fn invoke<'a>(
        &'a self,
        request: ChatRequest,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, InferenceAttempt>;

    /// Answers one decision request. An engine that does not serve decisions fails with
    /// [`InferenceError::UnsupportedRequestKind`] before any work, which is safe to fall back
    /// from.
    fn invoke_decision<'a>(
        &'a self,
        request: DecisionRequest,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, InferenceAttempt<DecisionResponse>>;
}

/// Creates an endpoint-bound invoker without exposing engine protocol to the runtime.
pub(crate) trait EngineTransportFactory: Send + Sync {
    /// Binds the engine at a loopback port; requests reach it under its served model id.
    fn bind_loopback(&self, port: u16, served_model_id: String) -> Arc<dyn EngineInvoker>;
}

/// One engine attempt, retaining whether router fallback remains safe; `R` is the response type
/// of the attempted request kind.
pub(crate) enum InferenceAttempt<R = InferenceResponse> {
    Response(R),

    Failed {
        disposition: InferenceAttemptDisposition,
        error: InferenceError,
    },
}

impl<R> InferenceAttempt<R> {
    pub(crate) fn failed(disposition: InferenceAttemptDisposition, error: InferenceError) -> Self {
        Self::Failed { disposition, error }
    }

    /// Refuses a request kind the engine does not serve, before any engine work.
    pub(crate) fn unsupported_request_kind() -> Self {
        Self::failed(
            InferenceAttemptDisposition::SafeToFallback,
            InferenceError::UnsupportedRequestKind,
        )
    }
}

/// Whether an unsuccessful attempt may advance to another fallback target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InferenceAttemptDisposition {
    SafeToFallback,

    StartedOrAmbiguous,

    /// The request itself is invalid, so no target may be tried; no engine work is implied.
    NonRetryable,
}

/// Canonical result of one local or upstream inference attempt.
pub(crate) enum InferenceResponse {
    Complete(ChatCompletionResult),

    Stream(InferenceEventStream),

    Passthrough(InferencePassthroughResponse),
}

/// Canonical result of one decision attempt: the engine's answers or its unsuccessful response.
pub(crate) enum DecisionResponse {
    Complete(DecisionResult),

    Passthrough(InferencePassthroughResponse),
}

/// Unchanged non-success response returned by a serving provider.
pub(crate) struct InferencePassthroughResponse {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

/// Engine invocation failure independent of transport implementation.
#[derive(Debug, thiserror::Error)]
pub(crate) enum InferenceError {
    #[error("inference request cancelled: {0}")]
    Cancelled(InferenceCancellationReason),

    #[error("inference provider failed: {0}")]
    Provider(#[source] anyhow::Error),

    #[error("inference request exceeds the selected target capabilities")]
    UnsupportedCapability,

    #[error("inference engine does not serve the request kind")]
    UnsupportedRequestKind,

    #[error("inference request is invalid: {0}")]
    InvalidRequest(InvalidRequest),
}
