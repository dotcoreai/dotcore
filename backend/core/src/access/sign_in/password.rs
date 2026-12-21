//! Password hashing for sign-in: Argon2id with 19 MiB of memory, 2 iterations and 1 lane, and a
//! random salt per hash.
//!
//! Checking a password always runs one hash, against a dummy hash when the username is unknown,
//! so a wrong username and a wrong password cost the same. Checks run off the async executor, a
//! few at once, and sign-ins past a bounded queue are refused as busy instead of piling up.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use argon2::{
    Algorithm, Argon2, Params, Version,
    password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash},
};
use dotcore_domain::{deployment::secret::SecretValue, timing::SignInTiming};
use tokio::sync::Semaphore;

/// Fewest characters a password may have; length is its only rule (NIST SP 800-63B).
pub(super) const MIN_PASSWORD_CHARS: usize = 15;

/// Most characters a password may have, which bounds the work one hash takes.
pub(super) const MAX_PASSWORD_CHARS: usize = 1024;

/// Argon2id's memory cost in KiB, iterations and lanes (OWASP's minimum for Argon2id).
const MEMORY_KIB: u32 = 19 * 1024;
const ITERATIONS: u32 = 2;
const LANES: u32 = 1;

/// Length in bytes of a hash's random salt.
const SALT_BYTES: usize = 16;

/// Whether `password` has an allowed length.
pub(super) fn is_valid(password: &SecretValue) -> bool {
    (MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&password.expose().chars().count())
}

/// Hashes `password` with a new random salt into the PHC string the access store keeps.
pub(super) fn hash(password: &SecretValue) -> Result<String, PasswordError> {
    let mut salt = [0_u8; SALT_BYTES];
    getrandom::fill(&mut salt).map_err(PasswordError::Randomness)?;
    let hash = hasher()?
        .hash_password_with_salt(password.expose().as_bytes(), &salt)
        .map_err(PasswordError::Hash)?;
    Ok(hash.to_string())
}

/// Checks that a stored password hash uses the site's supported format and work parameters.
pub(super) fn is_stored_hash(encoded: &str) -> bool {
    PasswordHash::new(encoded).is_ok_and(|hash| {
        hash.algorithm == Algorithm::Argon2id.ident()
            && hash.version == Some(Version::V0x13 as u32)
            && hash.salt.is_some_and(|salt| salt.len() == SALT_BYTES)
            && hash
                .hash
                .is_some_and(|output| output.len() == Params::DEFAULT_OUTPUT_LEN)
            && Params::try_from(&hash).is_ok_and(|params| {
                params.m_cost() == MEMORY_KIB
                    && params.t_cost() == ITERATIONS
                    && params.p_cost() == LANES
            })
    })
}

/// Bounded password checks for sign-in.
pub(super) struct PasswordChecks {
    /// Hash checked when the username is unknown, so that check costs the same as a known one.
    dummy_hash: String,

    running: Arc<Semaphore>,
    waiting: Arc<AtomicUsize>,
    max_waiting: usize,

    /// Hashes run so far, so tests can see that a check did the work.
    #[cfg(test)]
    runs: Arc<AtomicUsize>,
}

impl PasswordChecks {
    /// Builds the checks `timing` bounds, hashing the dummy password once.
    pub(super) fn new(timing: &SignInTiming) -> Result<Self, PasswordError> {
        let mut dummy = [0_u8; SALT_BYTES];
        getrandom::fill(&mut dummy).map_err(PasswordError::Randomness)?;
        Ok(Self {
            dummy_hash: hash(&SecretValue::new(hex::encode(dummy)))?,
            running: Arc::new(Semaphore::new(timing.password_checks)),
            waiting: Arc::new(AtomicUsize::new(0)),
            max_waiting: timing.waiting_password_checks,
            #[cfg(test)]
            runs: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Whether `password` matches `stored`, the user's hash, or none for an unknown user, which
    /// never matches but runs the same hash.
    pub(super) async fn check(
        &self,
        password: SecretValue,
        stored: Option<String>,
    ) -> Result<bool, Busy> {
        let _permit = match Arc::clone(&self.running).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let _waiting = Waiting::enter(&self.waiting, self.max_waiting)?;
                Arc::clone(&self.running)
                    .acquire_owned()
                    .await
                    .map_err(|_| Busy)?
            }
        };
        let known = stored.is_some();
        let hash = stored.unwrap_or_else(|| self.dummy_hash.clone());
        #[cfg(test)]
        self.runs.fetch_add(1, Ordering::SeqCst);
        let matched = tokio::task::spawn_blocking(move || verify(&password, &hash))
            .await
            .unwrap_or(false);
        Ok(known && matched)
    }

    #[cfg(test)]
    pub(super) fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

/// Too many sign-ins wait for a password check already.
#[derive(Debug)]
pub(super) struct Busy;

/// A failure to hash a password.
#[derive(Debug, thiserror::Error)]
pub enum PasswordError {
    #[error("the hash parameters are invalid")]
    Parameters(#[source] argon2::Error),

    #[error("the hash failed")]
    Hash(#[source] argon2::password_hash::Error),

    #[error("the salt could not be drawn")]
    Randomness(#[source] getrandom::Error),
}

/// One sign-in counted as waiting for a password check until it is dropped.
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn enter(waiting: &'a AtomicUsize, max_waiting: usize) -> Result<Self, Busy> {
        waiting
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                (count < max_waiting).then_some(count + 1)
            })
            .map(|_| Self(waiting))
            .map_err(|_| Busy)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether `password` matches the PHC string `hash`, with the parameters the hash names.
fn verify(password: &SecretValue, hash: &str) -> bool {
    hasher().is_ok_and(|hasher| {
        hasher
            .verify_password(password.expose().as_bytes(), hash)
            .is_ok()
    })
}

fn hasher() -> Result<Argon2<'static>, PasswordError> {
    let params =
        Params::new(MEMORY_KIB, ITERATIONS, LANES, None).map_err(PasswordError::Parameters)?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

#[cfg(test)]
mod tests {
    use dotcore_domain::timing::Timing;

    use super::*;

    #[tokio::test]
    async fn a_hash_verifies_only_its_password_with_the_chosen_parameters() {
        let password = SecretValue::new("correct horse battery staple");
        let hashed = hash(&password).expect("hash");
        let checks = PasswordChecks::new(&Timing::test().sign_in).expect("checks");

        assert!(hashed.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(!hashed.contains(password.expose()));
        assert_ne!(hash(&password).expect("second hash"), hashed, "salted");
        assert!(
            checks
                .check(password.clone(), Some(hashed.clone()))
                .await
                .expect("checked")
        );
        assert!(
            !checks
                .check(SecretValue::new("wrong horse battery staple"), Some(hashed))
                .await
                .expect("checked")
        );
        assert!(
            !checks
                .check(password, None)
                .await
                .expect("checked unknown user")
        );
        assert_eq!(checks.runs(), 3);
    }

    #[test]
    fn a_password_needs_fifteen_characters_and_has_no_other_rule() {
        assert!(!is_valid(&SecretValue::new("fourteen chars")));
        assert!(is_valid(&SecretValue::new("fifteen  chars!")));
        assert!(is_valid(&SecretValue::new("ééééééééééééééé")));
        assert!(!is_valid(&SecretValue::new(
            "x".repeat(MAX_PASSWORD_CHARS + 1)
        )));
    }

    #[tokio::test]
    async fn a_sign_in_past_the_waiting_bound_is_refused_as_busy() {
        let timing = SignInTiming {
            password_checks: 1,
            waiting_password_checks: 0,
            ..Timing::test().sign_in
        };
        let checks = PasswordChecks::new(&timing).expect("checks");
        let _running = Arc::clone(&checks.running)
            .try_acquire_owned()
            .expect("the one check");

        let refused = checks
            .check(SecretValue::new("any password at all"), None)
            .await;

        assert!(matches!(refused, Err(Busy)));
        assert_eq!(checks.runs(), 0);
    }
}
