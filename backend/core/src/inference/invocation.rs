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

use super::{
    InferenceCancellation, InferenceCancellationReason, InvalidRequest, TransportError,
    openai_compatible_codec::CodecError,
};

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
    ) -> InferenceFuture<'a, InferenceAttempt<ChatResponse>>;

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

/// One engine or adapter attempt: the response of the attempted request kind, or the failure
/// that ended it. Whether the router may try another target follows from the failure alone.
pub(crate) type InferenceAttempt<R = InferenceResponse> = Result<R, InferenceError>;

/// Whether an unsuccessful attempt may advance to another fallback target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InferenceAttemptDisposition {
    SafeToFallback,

    StartedOrAmbiguous,

    /// The request itself is invalid, so no target may be tried; no engine work is implied.
    NonRetryable,
}

/// Canonical result of one attempt of any request kind, mirroring the request it answers.
pub(crate) enum InferenceResponse {
    Chat(ChatResponse),

    Decision(DecisionResponse),
}

/// Canonical result of one chat attempt: a completion, a stream of events, or the provider's
/// unsuccessful response.
pub(crate) enum ChatResponse {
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

    /// Whether the engine refused the request for lack of memory, as its engine binding
    /// recognized from the response. It never changes what the client receives.
    pub(crate) memory_refusal: bool,
}

/// Failure of one inference attempt, independent of how the target was reached.
///
/// Each failure says whether the router may still try another target, and names a safe
/// diagnostic stage that never renders its sources.
#[derive(Debug, thiserror::Error)]
pub(crate) enum InferenceError {
    #[error("inference request cancelled: {0}")]
    Cancelled(InferenceCancellationReason),

    /// The target could not take the request, and provably did no work for it.
    #[error("inference target was unavailable before dispatch: {0}")]
    Unavailable(#[source] anyhow::Error),

    #[error("inference provider failed: {0}")]
    Provider(#[source] anyhow::Error),

    #[error("inference request exceeds the selected target capabilities")]
    UnsupportedCapability,

    /// The engine refused a request kind it doesn't serve, before any work.
    #[error("inference engine does not serve the request kind")]
    UnsupportedRequestKind,

    #[error("inference request is invalid: {0}")]
    InvalidRequest(InvalidRequest),
}

impl InferenceError {
    /// A provider failure with a fixed message and no source.
    pub(crate) fn provider(message: &str) -> Self {
        Self::Provider(anyhow::anyhow!(message.to_owned()))
    }

    /// A provider failure `source` that the engine's answer names as a refusal or failure for lack
    /// of memory. It falls back, answers and reports its stage exactly as `source` alone does.
    pub(crate) fn memory_refusal(source: anyhow::Error) -> Self {
        Self::Provider(source.context(MemoryRefusal))
    }

    /// Whether the engine refused or failed the attempt for lack of memory.
    pub(crate) fn is_memory_refusal(&self) -> bool {
        matches!(self, Self::Provider(source) if source.downcast_ref::<MemoryRefusal>().is_some())
    }

    /// Whether the router may still try another target after this failure.
    pub(crate) fn allows_fallback(&self) -> bool {
        self.disposition() == InferenceAttemptDisposition::SafeToFallback
    }

    /// Whether the router may try another target after this failure.
    pub(crate) fn disposition(&self) -> InferenceAttemptDisposition {
        match self {
            Self::Unavailable(_) | Self::UnsupportedRequestKind => {
                InferenceAttemptDisposition::SafeToFallback
            }
            Self::Cancelled(_) | Self::Provider(_) | Self::UnsupportedCapability => {
                InferenceAttemptDisposition::StartedOrAmbiguous
            }
            Self::InvalidRequest(_) => InferenceAttemptDisposition::NonRetryable,
        }
    }

    /// Safe diagnostic stage of this failure, read from its sources without rendering them.
    pub(crate) fn stage(&self) -> &'static str {
        let source = match self {
            Self::Provider(source) | Self::Unavailable(source) => source,
            Self::Cancelled(_) => return "cancelled",
            Self::UnsupportedCapability => return "unsupported_capability",
            Self::UnsupportedRequestKind => return "unsupported_request_kind",
            Self::InvalidRequest(_) => return "invalid_request",
        };
        for cause in source.chain() {
            if let Some(error) = cause.downcast_ref::<TransportError>() {
                return error.stage();
            }
            if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
                return if error.is_connect() {
                    "connect"
                } else if error.is_timeout() {
                    "timeout"
                } else {
                    "transport"
                };
            }
            if cause.is::<CodecError>() {
                return "response_decoding";
            }
            if cause.is::<std::io::Error>() {
                return "transport_io";
            }
        }
        "upstream"
    }
}

/// Marks a provider failure the engine's answer names as a refusal or failure for lack of memory.
#[derive(Debug, thiserror::Error)]
#[error("engine refused the request for lack of memory")]
struct MemoryRefusal;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failures_before_any_work_allow_fallback_and_invalid_requests_never_retry() {
        let cases = [
            (
                InferenceError::Unavailable(anyhow::anyhow!("refused")),
                InferenceAttemptDisposition::SafeToFallback,
            ),
            (
                InferenceError::UnsupportedRequestKind,
                InferenceAttemptDisposition::SafeToFallback,
            ),
            (
                InferenceError::Provider(anyhow::anyhow!("failed")),
                InferenceAttemptDisposition::StartedOrAmbiguous,
            ),
            (
                InferenceError::Cancelled(InferenceCancellationReason::RouteRevoked),
                InferenceAttemptDisposition::StartedOrAmbiguous,
            ),
            (
                InferenceError::UnsupportedCapability,
                InferenceAttemptDisposition::StartedOrAmbiguous,
            ),
            (
                InferenceError::InvalidRequest(InvalidRequest::invalid_field(Some("top_k"))),
                InferenceAttemptDisposition::NonRetryable,
            ),
        ];

        for (error, disposition) in cases {
            assert_eq!(error.disposition(), disposition, "{error}");
            assert_eq!(
                error.allows_fallback(),
                disposition == InferenceAttemptDisposition::SafeToFallback,
                "{error}"
            );
        }
    }

    #[test]
    fn a_memory_refusal_keeps_the_stage_and_disposition_of_the_failure_it_marks() {
        let frame = || {
            anyhow::Error::new(TransportError::EngineStreamError(
                super::super::openai_compatible_codec::StreamErrorFrame {
                    status: 500,
                    body: b"{}".to_vec(),
                },
            ))
        };
        let refusal = InferenceError::memory_refusal(frame());
        let failure = InferenceError::Provider(frame());

        assert_eq!(
            (
                refusal.is_memory_refusal(),
                refusal.stage(),
                refusal.disposition()
            ),
            (
                true,
                "engine_error",
                InferenceAttemptDisposition::StartedOrAmbiguous
            )
        );
        assert_eq!(
            (failure.is_memory_refusal(), failure.stage()),
            (false, "engine_error")
        );
        assert!(!InferenceError::Unavailable(anyhow::anyhow!("refused")).is_memory_refusal());
    }
}
