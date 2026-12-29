//! Opaque bearer tokens for site access and inference.
//!
//! Every token names what it belongs to and carries a 256-bit random secret. A verifier can
//! check a presented token without reproducing it. An application keeps its token with its
//! deployment because the hosting node needs the original value.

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
        let secret = random_secret()?;
        Ok(Self(SecretValue::new(format!(
            "{token_id}.{}",
            URL_SAFE_NO_PAD.encode(secret)
        ))))
    }

    /// Draws an inference-only key, with a recognizable prefix and a checksum for leak scanners.
    /// The separate stable identifier locates the verifier and is not secret.
    pub(super) fn generate_api_key() -> Result<(String, Self), getrandom::Error> {
        Self::generate_inference_key("key")
    }

    /// Draws a process-bound inference key, in a namespace separate from user keys.
    pub(super) fn generate_agent_key() -> Result<(String, Self), getrandom::Error> {
        Self::generate_inference_key("agent")
    }

    fn generate_inference_key(kind: &str) -> Result<(String, Self), getrandom::Error> {
        let mut id = [0_u8; 16];
        getrandom::fill(&mut id)?;
        let id = format!("{kind}-{}", hex::encode(id));
        let secret = inference_key(&id)?;
        Ok((id, Self(secret)))
    }

    /// The lowercase hexadecimal SHA-256 a record stores to verify this token.
    pub(super) fn sha256_hex(&self) -> String {
        sha256_hex(self.0.expose())
    }

    pub(super) fn into_secret(self) -> SecretValue {
        self.0
    }
}

/// Draws a new inference-only key whose identifier locates its application declaration.
/// The caller keeps it in that declaration, not in the access store.
pub(crate) fn generate_application_key(
    deployment_id: &str,
) -> Result<SecretValue, getrandom::Error> {
    inference_key(&format!("app-{deployment_id}"))
}

/// Extracts the declaration identity from a well-formed application key, without authenticating it.
pub(crate) fn application_key_deployment_id(presented: &str) -> Option<&str> {
    let (id, payload) = presented.strip_prefix("dotcore_app-")?.split_once('_')?;
    let (secret, checksum) = payload.split_at_checked(43)?;
    if !dotcore_domain::valid_id(id)
        || checksum.len() != 8
        || URL_SAFE_NO_PAD.decode(secret).ok()?.len() != SECRET_BYTES
    {
        return None;
    }
    let body = &presented[..presented.len() - checksum.len()];
    (inference_key_checksum(body) == checksum).then_some(id)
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

/// The lowercase hexadecimal verifier for a bearer token.
pub(super) fn sha256_hex(presented: &str) -> String {
    hex::encode(Sha256::digest(presented))
}

fn inference_key(id: &str) -> Result<SecretValue, getrandom::Error> {
    let body = format!("dotcore_{id}_{}", URL_SAFE_NO_PAD.encode(random_secret()?));
    let checksum = inference_key_checksum(&body);
    Ok(SecretValue::new(body + &checksum))
}

fn inference_key_checksum(body: &str) -> String {
    hex::encode(&Sha256::digest(body)[..4])
}

fn random_secret() -> Result<[u8; SECRET_BYTES], getrandom::Error> {
    let mut secret = [0; SECRET_BYTES];
    getrandom::fill(&mut secret)?;
    Ok(secret)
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
    fn an_inference_key_carries_its_id_a_random_secret_and_a_checksum() {
        let (id, key) = BearerToken::generate_api_key().expect("key");
        let (different_id, different_key) = BearerToken::generate_api_key().expect("another key");
        let verifier = key.sha256_hex();
        let key = key.into_secret();
        let body = key
            .expose()
            .strip_prefix("dotcore_")
            .expect("scanner prefix");
        let (embedded_id, payload) = body.split_once('_').expect("id separator");
        let (secret, checksum) = payload.split_at(43);
        let checksummed = &key.expose()[..key.expose().len() - checksum.len()];

        assert_eq!(embedded_id, id);
        assert_ne!(id, different_id);
        assert_eq!(URL_SAFE_NO_PAD.decode(secret).expect("base64").len(), 32);
        assert_eq!(checksum, hex::encode(&Sha256::digest(checksummed)[..4]));
        assert!(matches(key.expose(), &verifier));
        assert!(!matches(different_key.into_secret().expose(), &verifier));
        assert_eq!(token_id(key.expose()), None, "not a share or session token");
    }

    #[test]
    fn debug_output_never_shows_the_token() {
        let token = BearerToken::generate("share-1").expect("token");
        let text = token.0.expose().to_owned();

        assert_eq!(format!("{token:?}"), "BearerToken(SecretValue(<redacted>))");
        assert!(!format!("{token:?}").contains(&text));
    }
}
