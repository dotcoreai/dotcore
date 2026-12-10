//! Failures of the HTTP exchange with an engine or upstream provider.
//!
//! A transport failure says how an exchange failed, from connecting to decoding the answer, and
//! names a safe diagnostic stage for it without rendering its sources. The router's upstream
//! adapter and the engine transports share it, so neither depends on the other.

use super::InferenceError;

/// Shared OpenAI-compatible transport and wire-protocol failure.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TransportError {
    #[error(transparent)]
    Codec(#[from] super::openai_compatible_codec::CodecError),

    #[error("transport completion decoding error: {0}")]
    CompletionDecode(#[source] super::openai_compatible_codec::CodecError),

    #[error("transport SSE decoding error: {0}")]
    StreamDecode(#[source] super::openai_compatible_codec::CodecError),

    #[error("transport decision decoding error: {0}")]
    DecisionDecode(#[source] anyhow::Error),

    #[error("transport stream terminal policy error: {0}")]
    StreamPolicy(#[source] super::openai_compatible_codec::CodecError),

    #[error("transport stream ended with an engine error")]
    EngineStreamError(#[source] super::openai_compatible_codec::StreamErrorFrame),

    #[error("transport limit exceeded: {0}")]
    Limit(&'static str),

    #[error("transport connection error: {0}")]
    Connect(#[source] std::io::Error),

    #[error("transport I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("transport JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("transport UTF-8 error: {0}")]
    Utf8(#[from] std::str::Utf8Error),

    #[error("transport integer parse error: {0}")]
    Integer(#[from] std::num::ParseIntError),

    #[error("transport header-name error: {0}")]
    HeaderName(#[from] http::header::InvalidHeaderName),

    #[error("transport header-value error: {0}")]
    HeaderValue(#[from] http::header::InvalidHeaderValue),

    #[error("transport header text error: {0}")]
    HeaderText(#[from] http::header::ToStrError),

    #[error("invalid transport response: {0}")]
    InvalidResponse(#[source] anyhow::Error),
}

impl TransportError {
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

impl From<TransportError> for InferenceError {
    fn from(error: TransportError) -> Self {
        Self::Provider(anyhow::Error::new(error))
    }
}
