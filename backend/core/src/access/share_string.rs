//! The share string: everything a receiving site needs to add a friend's model, as one line of
//! text the sharing operator sends.
//!
//! It holds the sharing site's tailcat address, the share token, the shared name and who the share
//! is from, under its own family and version prefix. It is a bearer secret, so the
//! type prints redacted and only its encoding exposes the address and token.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use dotcore_domain::{
    deployment::secret::SecretValue, inference_route::is_valid_route_name, valid_id,
};
use serde::{Deserialize, Serialize};

/// The prefix naming a share string, apart from other strings Dotcore hands out.
const FORMAT_FAMILY: &str = "dcshare";

/// The version of the share string encoding; it changes when the encoded fields change.
const FORMAT_VERSION: u32 = 1;

/// A decoded share string.
#[derive(Clone, Debug, PartialEq)]
pub struct ShareString {
    /// The sharing site's tailcat address, a credential since it carries the tunnel's key.
    pub address: SecretValue,

    /// The share token the receiving site presents.
    pub token: SecretValue,

    /// The name the receiving site calls the model by.
    pub shared_name: String,

    /// Who the share is from: the sharing site.
    pub shared_by: String,
}

impl ShareString {
    /// Renders the share string as one line of text, itself a secret.
    pub fn encode(&self) -> SecretValue {
        let wire = WireShareString {
            address: self.address.expose().to_owned(),
            token: self.token.expose().to_owned(),
            shared_name: self.shared_name.clone(),
            shared_by: self.shared_by.clone(),
        };
        let json = serde_json::to_vec(&wire).expect("share string fields always serialize");
        SecretValue::new(format!(
            "{FORMAT_FAMILY}{FORMAT_VERSION}.{}",
            URL_SAFE_NO_PAD.encode(json)
        ))
    }

    /// Parses a share string produced by [`ShareString::encode`], ignoring surrounding
    /// whitespace.
    pub fn parse(text: &str) -> Result<Self, ShareStringError> {
        let (label, payload) = text
            .trim()
            .split_once('.')
            .ok_or(ShareStringError::NotAShareString)?;
        let version = label
            .strip_prefix(FORMAT_FAMILY)
            .ok_or(ShareStringError::NotAShareString)?;
        if version != FORMAT_VERSION.to_string() {
            return Err(ShareStringError::UnsupportedVersion {
                found: version.to_owned(),
                supported: FORMAT_VERSION,
            });
        }

        let json = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| ShareStringError::Damaged)?;
        let wire: WireShareString =
            serde_json::from_slice(&json).map_err(|_| ShareStringError::Damaged)?;
        if [
            &wire.address,
            &wire.token,
            &wire.shared_name,
            &wire.shared_by,
        ]
        .iter()
        .any(|field| field.trim().is_empty())
            || !is_valid_route_name(&wire.shared_name)
            || !valid_id(&wire.shared_by)
        {
            return Err(ShareStringError::Damaged);
        }
        Ok(Self {
            address: SecretValue::new(wire.address),
            token: SecretValue::new(wire.token),
            shared_name: wire.shared_name,
            shared_by: wire.shared_by,
        })
    }
}

/// A share string does not parse; the message says what to do. It never quotes the string.
#[derive(Debug, thiserror::Error)]
pub enum ShareStringError {
    #[error("this is not a Dotcore share string; copy the whole string")]
    NotAShareString,

    #[error(
        "share string version {found:?} is not supported by this Dotcore (supported: {supported}); \
         update Dotcore on the older side"
    )]
    UnsupportedVersion { found: String, supported: u32 },

    #[error("share string is damaged or truncated; copy the whole string again")]
    Damaged,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireShareString {
    address: String,
    token: String,
    shared_name: String,
    shared_by: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_string_round_trips_every_field() {
        let encoded = share_string().encode();

        assert!(encoded.expose().starts_with("dcshare1."));
        assert_eq!(
            ShareString::parse(&format!(" {}\n", encoded.expose())).expect("parsed"),
            share_string()
        );
    }

    #[test]
    fn a_wrong_family_version_or_payload_fails_with_its_own_error() {
        let encoded = share_string().encode();
        let newer = encoded.expose().replacen("dcshare1", "dcshare2", 1);
        let empty_field = format!(
            "dcshare1.{}",
            URL_SAFE_NO_PAD
                .encode(r#"{"address":"a","token":"","shared_name":"gemma","shared_by":"home"}"#)
        );

        assert!(matches!(
            ShareString::parse("dcjoin1.e30"),
            Err(ShareStringError::NotAShareString)
        ));
        assert!(matches!(
            ShareString::parse("no separator"),
            Err(ShareStringError::NotAShareString)
        ));
        assert_eq!(
            ShareString::parse(&newer)
                .expect_err("newer version")
                .to_string(),
            "share string version \"2\" is not supported by this Dotcore (supported: 1); update \
             Dotcore on the older side"
        );
        assert!(matches!(
            ShareString::parse("dcshare1.not base64!"),
            Err(ShareStringError::Damaged)
        ));
        assert!(matches!(
            ShareString::parse("dcshare1.e30"),
            Err(ShareStringError::Damaged)
        ));
        assert!(matches!(
            ShareString::parse(&empty_field),
            Err(ShareStringError::Damaged)
        ));
    }

    #[test]
    fn a_shared_name_or_site_id_that_is_not_a_name_or_id_is_damaged() {
        for (shared_name, shared_by) in [
            ("Gemma 4", "home"),
            ("gemma\n", "home"),
            ("gemma", "ho me"),
            ("gemma", "home\nsite"),
            ("gemma", &"h".repeat(200)),
        ] {
            let text = ShareString {
                shared_name: shared_name.to_owned(),
                shared_by: shared_by.to_owned(),
                ..share_string()
            }
            .encode();

            assert!(
                matches!(
                    ShareString::parse(text.expose()),
                    Err(ShareStringError::Damaged)
                ),
                "{shared_name:?} from {shared_by:?}"
            );
        }
    }

    #[test]
    fn debug_output_hides_the_address_and_token() {
        let debug = format!("{:?}", share_string());

        assert_eq!(
            debug,
            "ShareString { address: SecretValue(<redacted>), token: SecretValue(<redacted>), \
             shared_name: \"gemma\", shared_by: \"home\" }"
        );
    }

    fn share_string() -> ShareString {
        ShareString {
            address: SecretValue::new("tailcat-address-fixture"),
            token: SecretValue::new("share-1.secret-fixture"),
            shared_name: "gemma".to_owned(),
            shared_by: "home".to_owned(),
        }
    }
}
