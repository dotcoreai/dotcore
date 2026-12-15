//! The share token: the bearer credential a receiving site presents to use one model share.
//!
//! A token names its share and carries a 256-bit random secret. The site keeps only the token's
//! SHA-256, so a stored share can verify a presented token but never reproduce it, and the check
//! takes the same time whatever the presented value.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use dotcore_domain::deployment::secret::SecretValue;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Length in bytes of a share token's random secret (256 bits).
const SECRET_BYTES: usize = 32;

/// A freshly generated share token, printed redacted.
#[derive(Debug)]
pub(super) struct ShareToken(SecretValue);

impl ShareToken {
    /// Draws a new token for share `model_share_id` from the operating system's CSPRNG.
    pub(super) fn generate(model_share_id: &str) -> Result<Self, getrandom::Error> {
        let mut secret = [0_u8; SECRET_BYTES];
        getrandom::fill(&mut secret)?;
        Ok(Self(SecretValue::new(format!(
            "{model_share_id}.{}",
            URL_SAFE_NO_PAD.encode(secret)
        ))))
    }

    /// The lowercase hexadecimal SHA-256 a share stores to verify this token.
    pub(super) fn sha256_hex(&self) -> String {
        hex::encode(Sha256::digest(self.0.expose()))
    }

    pub(super) fn into_secret(self) -> SecretValue {
        self.0
    }
}

/// The share a presented token names, read from its text without verifying it.
pub(super) fn share_id(presented: &str) -> Option<&str> {
    presented
        .split_once('.')
        .map(|(model_share_id, _)| model_share_id)
}

/// Whether `presented` is the token whose SHA-256 is `stored_sha256_hex`, compared in constant
/// time.
pub(super) fn matches(presented: &str, stored_sha256_hex: &str) -> bool {
    let Ok(stored) = hex::decode(stored_sha256_hex) else {
        return false;
    };
    Sha256::digest(presented).as_slice().ct_eq(&stored).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_names_its_share_and_verifies_against_its_hash_only() {
        let token = ShareToken::generate("share-7").expect("token");
        let other = ShareToken::generate("share-7").expect("other token");
        let hash = token.sha256_hex();
        let text = token.into_secret();

        assert_eq!(share_id(text.expose()), Some("share-7"));
        assert_eq!(text.expose().len(), "share-7.".len() + 43);
        assert_eq!(hash.len(), 64);
        assert!(matches(text.expose(), &hash));
        assert!(!matches(other.into_secret().expose(), &hash));
        assert!(!matches(&text.expose()[..text.expose().len() - 1], &hash));
        assert!(!matches(text.expose(), "not hex"));
    }

    #[test]
    fn debug_output_never_shows_the_token() {
        let token = ShareToken::generate("share-1").expect("token");
        let text = token.0.expose().to_owned();

        assert_eq!(format!("{token:?}"), "ShareToken(SecretValue(<redacted>))");
        assert!(!format!("{token:?}").contains(&text));
    }
}
