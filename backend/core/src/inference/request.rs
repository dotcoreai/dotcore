//! Canonical inference requests and the reasons a request is refused.
//!
//! A request of any kind travels as one value through route admission, peer calls and engine
//! invocation. It also holds the request size limits and the safe description of an invalid
//! request, which never echoes caller-supplied keys or values.

use dotcore_proto::dotcore::catalog::v1::InferenceRequestKind;
use dotcore_proto::dotcore::inference::v1::{ChatRequest, DecisionRequest};

/// Largest public OpenAI-compatible request body the inference listener accepts.
pub(crate) const MAX_OPENAI_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Largest encoded peer inference message in either direction: a complete public request body
/// plus room for the exact-target identity and protobuf framing.
pub(crate) const PEER_INFERENCE_MESSAGE_LIMIT_BYTES: usize =
    MAX_OPENAI_REQUEST_BODY_BYTES + 1024 * 1024;

/// One canonical inference request of any request kind, as it travels through route admission,
/// peer calls, and engine invocation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum InferenceRequest {
    Chat(ChatRequest),

    Decision(DecisionRequest),
}

impl InferenceRequest {
    /// The inference request kind a target must serve to answer this request.
    pub(crate) fn kind(&self) -> InferenceRequestKind {
        match self {
            Self::Chat(_) => InferenceRequestKind::Chat,
            Self::Decision(_) => InferenceRequestKind::Decision,
        }
    }

    /// The inference route name the client called.
    pub(crate) fn model_id(&self) -> &str {
        match self {
            Self::Chat(request) => &request.model_id,
            Self::Decision(request) => &request.model_id,
        }
    }

    /// Whether the client asked for its answer as a stream.
    pub(crate) fn streams(&self) -> bool {
        match self {
            Self::Chat(request) => request.stream.unwrap_or(false),
            Self::Decision(_) => false,
        }
    }
}

/// A canonical request that no target may serve, with only a safe category and recognized field.
///
/// The field is a public request path from a fixed allowlist, such as `store` or
/// `chat_template_kwargs`, so it never echoes caller-supplied keys or values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{category} (field: {})", param.unwrap_or("unspecified"))]
pub(crate) struct InvalidRequest {
    pub(crate) category: InvalidRequestCategory,
    pub(crate) param: Option<&'static str>,
}

impl InvalidRequest {
    pub(crate) fn invalid_field(param: Option<&'static str>) -> Self {
        Self {
            category: InvalidRequestCategory::InvalidField,
            param,
        }
    }

    pub(crate) fn unsupported_feature(param: Option<&'static str>) -> Self {
        Self {
            category: InvalidRequestCategory::UnsupportedFeature,
            param,
        }
    }

    pub(crate) fn request_limit(param: Option<&'static str>) -> Self {
        Self {
            category: InvalidRequestCategory::RequestLimit,
            param,
        }
    }

    pub(crate) fn context_length() -> Self {
        Self {
            category: InvalidRequestCategory::ContextLength,
            param: None,
        }
    }
}

/// Safe category of an invalid canonical request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum InvalidRequestCategory {
    #[error("a request field is invalid")]
    InvalidField,

    #[error("the request asks for an unsupported feature")]
    UnsupportedFeature,

    #[error("the request exceeds a size limit")]
    RequestLimit,

    #[error("the request is larger than the deployment's context")]
    ContextLength,
}

/// Immutable image-input limits for one resolved configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedModelImageInputCapacity {
    pub maximum_image_count: u32,
    pub supported_media_types: Vec<i32>,
    pub maximum_encoded_bytes: u64,
    pub maximum_decoded_bytes: u64,
    pub maximum_width: u32,
    pub maximum_height: u32,
    pub maximum_pixels: u64,
    pub maximum_total_pixels: Option<u64>,
    pub fixed_visual_tokens: u32,
    pub fixed_detail: i32,
}
