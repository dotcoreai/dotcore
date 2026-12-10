//! Engine adapter wire types shared by the router's adapters and the engine transports.
//!
//! The types describe one attempt to serve a request on an engine and how it fails. The router
//! and the engine transports both build on them, so neither depends on the other.

use dotcore_proto::dotcore::inference::v1::{
    ChatCompletionResult, ChatStreamEvent, DecisionResult,
};
use tokio::sync::mpsc;

use super::{InferenceCancellationReason, InferenceError, InvalidRequest};

/// Result from one private serving adapter before public OpenAI API encoding.
pub(crate) enum AdapterResponse {
    Complete(ChatCompletionResult),

    Stream(mpsc::Receiver<Result<ChatStreamEvent, AdapterError>>),

    Decision(DecisionResult),

    Upstream(UpstreamResponse),
}

/// Whether an unsuccessful adapter attempt may advance to the next fallback group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdapterAttemptDisposition {
    SafeToFallback,

    StartedOrAmbiguous,

    /// The request itself is invalid, so no target may be tried; no engine work is implied.
    NonRetryable,
}

/// A typed adapter failure that keeps cancellation separate from upstream faults.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AdapterError {
    #[error("inference adapter request cancelled: {0}")]
    Cancelled(InferenceCancellationReason),

    #[error("inference adapter upstream failed: {0}")]
    Upstream(#[source] anyhow::Error),

    #[error("inference adapter target was unavailable before dispatch: {0}")]
    PreDispatchUnavailable(#[source] anyhow::Error),

    #[error("inference adapter request exceeds the selected target capabilities")]
    UnsupportedCapability,

    #[error("inference adapter request is invalid: {0}")]
    InvalidRequest(InvalidRequest),
}

impl From<AdapterTransportError> for AdapterError {
    fn from(error: AdapterTransportError) -> Self {
        Self::Upstream(anyhow::Error::new(error))
    }
}

/// Unchanged unsuccessful llama.cpp response evidence for public pass-through.
pub(crate) struct UpstreamResponse {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

pub(crate) fn failure_disposition(error: &AdapterError) -> AdapterAttemptDisposition {
    match error {
        AdapterError::PreDispatchUnavailable(_) => AdapterAttemptDisposition::SafeToFallback,
        AdapterError::Cancelled(_)
        | AdapterError::Upstream(_)
        | AdapterError::UnsupportedCapability => AdapterAttemptDisposition::StartedOrAmbiguous,
        AdapterError::InvalidRequest(_) => AdapterAttemptDisposition::NonRetryable,
    }
}

impl AdapterError {
    pub(crate) fn upstream(message: &str) -> Self {
        Self::Upstream(anyhow::anyhow!(message.to_owned()))
    }
}

/// Shared OpenAI-compatible adapter transport and wire-protocol failure.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AdapterTransportError {
    #[error(transparent)]
    Codec(#[from] super::openai_compatible_codec::CodecError),

    #[error("adapter transport completion decoding error: {0}")]
    CompletionDecode(#[source] super::openai_compatible_codec::CodecError),

    #[error("adapter transport SSE decoding error: {0}")]
    StreamDecode(#[source] super::openai_compatible_codec::CodecError),

    #[error("adapter transport decision decoding error: {0}")]
    DecisionDecode(#[source] anyhow::Error),

    #[error("adapter transport stream terminal policy error: {0}")]
    StreamPolicy(#[source] super::openai_compatible_codec::CodecError),

    #[error("adapter transport stream ended with an engine error")]
    EngineStreamError(#[source] super::openai_compatible_codec::StreamErrorFrame),

    #[error("adapter transport limit exceeded: {0}")]
    Limit(&'static str),

    #[error("adapter transport connection error: {0}")]
    Connect(#[source] std::io::Error),

    #[error("adapter transport I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("adapter transport JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("adapter transport UTF-8 error: {0}")]
    Utf8(#[from] std::str::Utf8Error),

    #[error("adapter transport integer parse error: {0}")]
    Integer(#[from] std::num::ParseIntError),

    #[error("adapter transport header-name error: {0}")]
    HeaderName(#[from] http::header::InvalidHeaderName),

    #[error("adapter transport header-value error: {0}")]
    HeaderValue(#[from] http::header::InvalidHeaderValue),

    #[error("adapter transport header text error: {0}")]
    HeaderText(#[from] http::header::ToStrError),

    #[error("invalid adapter transport response: {0}")]
    InvalidResponse(#[source] anyhow::Error),
}

impl AdapterTransportError {
    /// Safe diagnostic stage of this failure, such as `connect` or `sse_decoding`.
    pub(crate) fn stage(&self) -> &'static str {
        match self {
            Self::Codec(_) | Self::Json(_) => "response_decoding",
            Self::CompletionDecode(_) => "completion_decoding",
            Self::StreamDecode(_) => "sse_decoding",
            Self::DecisionDecode(_) => "decision_decoding",
            Self::StreamPolicy(_) => "terminal_policy",
            Self::EngineStreamError(_) => "engine_error",
            Self::Limit(_) => "limit",
            Self::Connect(_) => "connect",
            Self::Io(_) => "transport_io",
            Self::Utf8(_)
            | Self::Integer(_)
            | Self::HeaderName(_)
            | Self::HeaderValue(_)
            | Self::HeaderText(_)
            | Self::InvalidResponse(_) => "http_framing",
        }
    }
}

/// One adapter attempt, retaining whether its failure can safely advance fallback.
pub(crate) enum AdapterAttempt {
    Response(AdapterResponse),

    Failed {
        disposition: AdapterAttemptDisposition,
        error: AdapterError,
    },
}

impl AdapterAttempt {
    pub(crate) fn from_result(result: Result<AdapterResponse, AdapterError>) -> Self {
        match result {
            Ok(response) => Self::Response(response),
            Err(error) => Self::Failed {
                disposition: failure_disposition(&error),
                error,
            },
        }
    }

    /// Records a failure under its disposition; a safe-to-fall-back provider failure is reported
    /// as the target being unavailable before dispatch. An invalid request is never retryable,
    /// whatever disposition its source claimed.
    pub(crate) fn failed(disposition: AdapterAttemptDisposition, error: AdapterError) -> Self {
        let disposition = match error {
            AdapterError::InvalidRequest(_) => AdapterAttemptDisposition::NonRetryable,
            _ => disposition,
        };
        let error = match disposition {
            AdapterAttemptDisposition::SafeToFallback => pre_dispatch_error(error),
            AdapterAttemptDisposition::StartedOrAmbiguous
            | AdapterAttemptDisposition::NonRetryable => error,
        };
        Self::Failed { disposition, error }
    }

    pub(crate) fn allows_fallback(&self) -> bool {
        matches!(
            self,
            Self::Failed {
                disposition: AdapterAttemptDisposition::SafeToFallback,
                ..
            }
        )
    }

    pub(crate) fn into_result(self) -> Result<AdapterResponse, AdapterError> {
        match self {
            Self::Response(response) => Ok(response),
            Self::Failed { error, .. } => Err(error),
        }
    }
}

fn pre_dispatch_error(error: AdapterError) -> AdapterError {
    match error {
        AdapterError::Upstream(error) => AdapterError::PreDispatchUnavailable(error),
        error => error,
    }
}

/// Classifies an adapter failure into a safe diagnostic stage without rendering its sources.
pub(crate) fn failure_stage(error: &AdapterError) -> &'static str {
    let source = match error {
        AdapterError::Upstream(source) | AdapterError::PreDispatchUnavailable(source) => source,
        AdapterError::Cancelled(_) => return "cancelled",
        AdapterError::UnsupportedCapability => return "unsupported_capability",
        AdapterError::InvalidRequest(_) => return "invalid_request",
    };
    for cause in source.chain() {
        if let Some(error) = cause.downcast_ref::<AdapterTransportError>() {
            return error.stage();
        }
        if let Some(InferenceError::UnsupportedRequestKind) = cause.downcast_ref::<InferenceError>()
        {
            return "unsupported_request_kind";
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
        if cause.is::<super::openai_compatible_codec::CodecError>() {
            return "response_decoding";
        }
        if cause.is::<std::io::Error>() {
            return "transport_io";
        }
    }
    "upstream"
}
