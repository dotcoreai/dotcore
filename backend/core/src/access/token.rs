//! Bearer tokens: the opaque random credentials the identity and access manager hands out, such
//! as a model share's token or a console session.
//!
//! A token names what it belongs to and carries a 256-bit random secret. The site keeps only a
//! token's SHA-256, so a stored record can verify a presented token but never reproduce it, and
//! the check takes the same time whatever the presented value.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use dotcore_domain::deployment::secret::SecretValue;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Length in bytes of a token's random secret (256 bits).
const SECRET_BYTES: usize = 32;

/// A freshly generated bearer token, printed redacted.
#[derive(Debug)]
pub(super) struct BearerToken(SecretValue);

impl BearerToken {
    /// Draws a new token naming `token_id` from the operating system's CSPRNG.
    pub(super) fn generate(token_id: &str) -> Result<Self, getrandom::Error> {
        let mut secret = [0_u8; SECRET_BYTES];
        getrandom::fill(&mut secret)?;
        Ok(Self(SecretValue::new(format!(
            "{token_id}.{}",
            URL_SAFE_NO_PAD.encode(secret)
        ))))
    }

    /// The lowercase hexadecimal SHA-256 a record stores to verify this token.
    pub(super) fn sha256_hex(&self) -> String {
        hex::encode(Sha256::digest(self.0.expose()))
    }

    pub(super) fn into_secret(self) -> SecretValue {
        self.0
    }
}

/// What a presented token names, read from its text without verifying it.
pub(super) fn token_id(presented: &str) -> Option<&str> {
    presented.split_once('.').map(|(token_id, _)| token_id)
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
    fn a_token_names_its_owner_and_verifies_against_its_hash_only() {
        let token = BearerToken::generate("share-7").expect("token");
        let other = BearerToken::generate("share-7").expect("other token");
        let hash = token.sha256_hex();
        let text = token.into_secret();

        assert_eq!(token_id(text.expose()), Some("share-7"));
        assert_eq!(text.expose().len(), "share-7.".len() + 43);
        assert_eq!(hash.len(), 64);
        assert!(matches(text.expose(), &hash));
        assert!(!matches(other.into_secret().expose(), &hash));
        assert!(!matches(&text.expose()[..text.expose().len() - 1], &hash));
        assert!(!matches(text.expose(), "not hex"));
    }

    #[test]
    fn debug_output_never_shows_the_token() {
        let token = BearerToken::generate("share-1").expect("token");
        let text = token.0.expose().to_owned();

        assert_eq!(format!("{token:?}"), "BearerToken(SecretValue(<redacted>))");
        assert!(!format!("{token:?}").contains(&text));
    }
}
