//! The share entry point's protocol: what a sharing site and a receiving site exchange.
//!
//! A receiving site names the protocol version it speaks in each request, and the sharing site
//! refuses one it doesn't speak with an error code the receiving site recognizes. The sharing
//! site lists the shared model with its state and facts in one listing both sites encode and
//! decode through the same types. Decoding is lenient: unknown fields are ignored, missing facts
//! take their defaults and a state this build doesn't know reads as unknown.

use serde::{Deserialize, Serialize};

/// Request header in which a receiving site names the share entry point version it speaks.
pub(crate) const SHARE_VERSION_HEADER: &str = "dotcore-share-version";

/// Request header in which a receiving site says why it asks for the shared model's listing.
pub(crate) const SHARE_INTENT_HEADER: &str = "dotcore-share-intent";

/// The intent a receiving site names when it adds the share: its first such listing marks the
/// share as added.
pub(crate) const SHARE_INTENT_ADD: &str = "add";

/// The share entry point version this build speaks.
pub(crate) const SHARE_VERSION: u32 = 1;

/// The error code of a sharing site's refusal of a version it doesn't speak.
pub(crate) const VERSION_MISMATCH_CODE: &str = "share_version_mismatch";

/// The share entry point's model listing: the shared model in OpenAI's model list shape.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SharedModelListing {
    #[serde(default)]
    object: String,

    #[serde(default)]
    data: Vec<SharedModelEntry>,
}

impl SharedModelListing {
    /// The listing of one shared model.
    pub(crate) fn of(model: SharedModelEntry) -> Self {
        Self {
            object: "list".to_owned(),
            data: vec![model],
        }
    }

    /// Decodes a listing `body`; none when it isn't one.
    pub(crate) fn decode(body: &[u8]) -> Option<Self> {
        serde_json::from_slice(body).ok()
    }

    /// The listed model called `shared_name`, if the listing has it.
    pub(crate) fn into_model(self, shared_name: &str) -> Option<SharedModelEntry> {
        self.data.into_iter().find(|model| model.id == shared_name)
    }
}

/// One shared model as the listing shows it: its shared name, context per request and facts.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SharedModelEntry {
    pub(crate) id: String,

    #[serde(default)]
    object: String,

    #[serde(default)]
    created: u64,

    #[serde(default)]
    owned_by: String,

    /// The context per request; the name follows the public listing, which follows OpenRouter's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context_length: Option<u64>,

    /// The facts only Dotcore sites read.
    #[serde(default)]
    pub(crate) dotcore: SharedModelFacts,
}

impl SharedModelEntry {
    /// The entry of the model shared as `shared_name`.
    pub(crate) fn new(
        shared_name: &str,
        context_length: Option<u64>,
        dotcore: SharedModelFacts,
    ) -> Self {
        Self {
            id: shared_name.to_owned(),
            object: "model".to_owned(),
            created: 0,
            owned_by: "dotcore".to_owned(),
            context_length,
            dotcore,
        }
    }
}

/// What a sharing site says about its shared model beyond OpenAI's model object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SharedModelFacts {
    #[serde(default)]
    pub(crate) state: ListedModelState,

    /// Whether the shared model accepts chat with image input.
    #[serde(default)]
    pub(crate) image_input: bool,
}

/// The shared model's state as a whole, as the sharing site lists it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ListedModelState {
    Ready,

    Starting,

    Sleeping,

    Unavailable,

    /// A state missing or unknown to this build.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Whether an error `body` is a sharing site's refusal of the version a request named.
pub(crate) fn is_version_mismatch(body: &[u8]) -> bool {
    serde_json::from_slice::<ErrorBody>(body)
        .is_ok_and(|body| body.error.code.as_deref() == Some(VERSION_MISMATCH_CODE))
}

/// The part of an OpenAI error body the receiving site reads.
#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    #[serde(default)]
    code: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listing_decodes_as_it_was_encoded() {
        let facts = SharedModelFacts {
            state: ListedModelState::Sleeping,
            image_input: true,
        };
        let listing =
            SharedModelListing::of(SharedModelEntry::new("friend-chat", Some(8192), facts));

        let body = serde_json::to_vec(&listing).expect("encode");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("json"),
            serde_json::json!({
                "object": "list",
                "data": [{
                    "id": "friend-chat",
                    "object": "model",
                    "created": 0,
                    "owned_by": "dotcore",
                    "context_length": 8192,
                    "dotcore": {"state": "sleeping", "image_input": true},
                }],
            })
        );
        assert_eq!(SharedModelListing::decode(&body), Some(listing));
    }

    #[test]
    fn a_listing_decodes_leniently() {
        let body = br#"{"data":[
            {"id":"other"},
            {"id":"friend-chat","extra":1,"dotcore":{"state":"hibernating","more":true}}
        ]}"#;

        let model = SharedModelListing::decode(body)
            .and_then(|listing| listing.into_model("friend-chat"))
            .expect("listed model");

        assert_eq!(model.context_length, None);
        assert_eq!(
            model.dotcore,
            SharedModelFacts {
                state: ListedModelState::Unknown,
                image_input: false,
            }
        );
        assert_eq!(SharedModelListing::decode(b"not json"), None);
    }

    #[test]
    fn only_the_version_mismatch_code_is_a_version_mismatch() {
        assert!(is_version_mismatch(
            br#"{"error":{"message":"Update Dotcore.","code":"share_version_mismatch"}}"#
        ));
        assert!(!is_version_mismatch(br#"{"error":{"code":"share_busy"}}"#));
        assert!(!is_version_mismatch(br#"{"error":{"code":null}}"#));
        assert!(!is_version_mismatch(b"not json"));
    }
}
