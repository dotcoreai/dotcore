//! The site records for user API keys.
//!
//! A transaction can change only this set of keys. Ownership and name checks run inside that
//! transaction, and management reads project metadata without ever returning a verifier.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use dotcore_domain::{clock::Clock, deployment::secret::SecretValue};
use dotcore_proto::{
    dotcore::access::v1::{ApiKey, StoredApiKey},
    google::protobuf::Timestamp,
    timestamp::timestamp_from,
};
use dotcore_site::{
    repository::{ScopedSiteMutationError, SiteRepository, SiteRepositoryError},
    validation::{is_valid_api_key_timestamp, is_valid_display_name},
};

use super::OwnerScope;
use crate::access::token::BearerToken;

/// Storage contract for coarse last use: only the UTC hour is retained.
pub(super) const LAST_USE_GRANULARITY: Duration = Duration::from_secs(3_600);
/// Access to the user API key section of the shared site store.
#[derive(Clone)]
pub(super) struct ApiKeyRepository {
    site: SiteRepository,
    clock: Arc<dyn Clock>,
}

impl ApiKeyRepository {
    pub(super) fn new(site: SiteRepository, clock: Arc<dyn Clock>) -> Self {
        Self { site, clock }
    }

    pub(super) fn list(&self, owner: &OwnerScope) -> Result<Vec<ApiKey>, ApiKeyError> {
        self.site
            .with_api_keys(|records| {
                records
                    .iter()
                    .filter_map(|record| record.key.as_ref())
                    .filter(|key| owner.owns(key))
                    .cloned()
                    .collect()
            })
            .map_err(ApiKeyError::Repository)
    }

    pub(super) fn create(
        &self,
        owner: OwnerScope,
        name: &str,
        expires_at: Option<Timestamp>,
    ) -> Result<(ApiKey, SecretValue), ApiKeyError> {
        let name = name.trim();
        if !is_valid_display_name(name) {
            return Err(ApiKeyError::InvalidName);
        }

        self.site
            .mutate_api_keys(|records| {
                let now = timestamp_from(self.clock.wall_now());
                if expires_at.is_some_and(|expiry| {
                    !is_valid_api_key_timestamp(&expiry) || time_key(&expiry) <= time_key(&now)
                }) {
                    return Err(ApiKeyError::InvalidExpiry);
                }
                if records
                    .iter()
                    .filter_map(|record| record.key.as_ref())
                    .any(|key| owner.owns(key) && key.name == name && usable_at(key, &now))
                {
                    return Err(ApiKeyError::DuplicateName);
                }
                let (api_key_id, token) =
                    BearerToken::generate_api_key().map_err(ApiKeyError::Randomness)?;
                let key = ApiKey {
                    api_key_id,
                    name: name.to_owned(),
                    owner_user_id: owner.into_user_id(),
                    created_at: Some(now),
                    expires_at,
                    last_used_at: None,
                    revoked_at: None,
                };
                records.push(StoredApiKey {
                    key: Some(key.clone()),
                    token_sha256: token.sha256_hex(),
                });
                Ok((key, token.into_secret()))
            })
            .map_err(scoped_error)
    }

    pub(super) fn revoke(
        &self,
        owner: &OwnerScope,
        id: &str,
    ) -> Result<(ApiKey, bool), ApiKeyError> {
        self.site
            .mutate_api_keys(|records| {
                let key = records
                    .iter_mut()
                    .filter_map(|record| record.key.as_mut())
                    .find(|key| key.api_key_id == id && owner.owns(key))
                    .ok_or(ApiKeyError::NotFound)?;
                let changed = key.revoked_at.is_none();
                key.revoked_at
                    .get_or_insert_with(|| timestamp_from(self.clock.wall_now()));
                Ok((key.clone(), changed))
            })
            .map_err(scoped_error)
    }

    /// Stores newer coarse use markers for keys that have not been revoked.
    pub(super) fn record_uses(
        &self,
        pending: &BTreeMap<String, Timestamp>,
    ) -> Result<(), ApiKeyError> {
        self.site
            .mutate_api_keys(|records| {
                for key in records.iter_mut().filter_map(|record| record.key.as_mut()) {
                    if key.revoked_at.is_none()
                        && let Some(used) = pending.get(&key.api_key_id)
                        && key
                            .last_used_at
                            .is_none_or(|last| last.seconds < used.seconds)
                    {
                        key.last_used_at = Some(*used);
                    }
                }
                Ok(())
            })
            .map_err(scoped_error)
    }
}

/// Why a key operation was refused or could not complete.
#[derive(Debug, thiserror::Error)]
pub(super) enum ApiKeyError {
    #[error("API key not found")]
    NotFound,

    #[error("API key name must be 1 to 128 characters with no control characters")]
    InvalidName,

    #[error("API key expiry must be a valid future timestamp")]
    InvalidExpiry,

    #[error("An active API key already has that name")]
    DuplicateName,

    #[error("Could not draw an API key from the system random source")]
    Randomness(#[source] getrandom::Error),

    #[error("API key change was accepted but writing the site failed")]
    Persistence(#[source] SiteRepositoryError),

    #[error("Could not access the site records for API keys")]
    Repository(#[source] SiteRepositoryError),

    #[error("The API key storage task failed")]
    Task(#[source] tokio::task::JoinError),
}

fn usable_at(key: &ApiKey, now: &Timestamp) -> bool {
    key.revoked_at.is_none()
        && key
            .expires_at
            .is_none_or(|expiry| time_key(now) < time_key(&expiry))
}

fn time_key(time: &Timestamp) -> (i64, i32) {
    (time.seconds, time.nanos)
}

fn scoped_error(error: ScopedSiteMutationError<ApiKeyError>) -> ApiKeyError {
    match error {
        ScopedSiteMutationError::Owner(error) => error,
        ScopedSiteMutationError::Repository(error @ SiteRepositoryError::Storage(_)) => {
            ApiKeyError::Persistence(error)
        }
        ScopedSiteMutationError::Repository(error) => ApiKeyError::Repository(error),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use dotcore_domain::clock::VirtualClock;

    use super::*;
    use crate::access::token;

    #[test]
    fn a_named_key_persists_only_its_verifier_and_metadata() {
        let fixture = Fixture::new();
        let (key, secret) = fixture
            .repository
            .create(owner("123abc"), "  batch script  ", None)
            .expect("created");
        let (other, _) = fixture
            .repository
            .create(owner("other"), "batch script", None)
            .expect("same label for another owner");
        assert_eq!(key.name, "batch script");
        assert_eq!(key.owner_user_id.as_deref(), Some("123abc"));
        assert_eq!(
            fixture.repository.list(&owner("123abc")).expect("listed"),
            std::slice::from_ref(&key)
        );
        assert_eq!(
            fixture.repository.list(&owner("other")).expect("listed"),
            std::slice::from_ref(&other)
        );
        assert!(matches!(
            fixture.repository.revoke(&owner("other"), &key.api_key_id),
            Err(ApiKeyError::NotFound)
        ));

        let persisted = std::fs::read_to_string(&fixture.path).expect("synthetic site");
        assert!(!persisted.contains(secret.expose()));
        let restarted = fixture.reopen();
        let stored = restarted.snapshot().expect("site");
        assert!(token::matches(
            secret.expose(),
            &stored.api_keys[0].token_sha256
        ));
        assert!(!token::matches(
            secret.expose(),
            &stored.api_keys[1].token_sha256
        ));
        assert_eq!(stored.api_keys[0].token_sha256.len(), 64);
        assert_eq!(stored.api_keys[0].key.as_ref(), Some(&key));
        assert_eq!(stored.api_keys[1].key.as_ref(), Some(&other));

        // The site transaction can carry a coarse last-use marker without touching other owners.
        let coarse = Timestamp {
            seconds: 3_600,
            nanos: 0,
        };
        let unrounded = restarted.mutate_api_keys(|records| {
            records[0].key.as_mut().expect("key").last_used_at = Some(Timestamp {
                seconds: coarse.seconds + 4,
                nanos: 0,
            });
            Ok::<_, ApiKeyError>(())
        });
        assert!(matches!(
            unrounded,
            Err(ScopedSiteMutationError::Repository(_))
        ));
        assert_eq!(restarted.snapshot().expect("unchanged site"), stored);
        restarted
            .mutate_api_keys(|records| {
                records[0].key.as_mut().expect("key").last_used_at = Some(coarse);
                Ok::<_, ApiKeyError>(())
            })
            .expect("write coarse usage");
        let after = fixture.reopen().snapshot().expect("site after restart");
        let mut expected = stored;
        expected.api_keys[0].key.as_mut().expect("key").last_used_at = Some(coarse);
        assert_eq!(after, expected);
    }

    #[test]
    fn expiry_has_an_exact_boundary_and_revocation_notifies_site_observers() {
        let fixture = Fixture::new();
        let deadline = fixture.clock.wall_now() + Duration::from_secs(12);
        let expiry = timestamp_from(deadline);
        let (key, _) = fixture
            .repository
            .create(owner("user"), "script", Some(expiry))
            .expect("key");
        assert!(usable_at(
            &key,
            &timestamp_from(deadline - Duration::from_nanos(1))
        ));
        assert!(!usable_at(&key, &expiry));
        assert!(matches!(
            fixture.repository.create(owner("user"), "script", None),
            Err(ApiKeyError::DuplicateName)
        ));
        assert!(matches!(
            fixture.repository.create(
                owner("user"),
                "past",
                Some(timestamp_from(fixture.clock.wall_now()))
            ),
            Err(ApiKeyError::InvalidExpiry)
        ));
        assert!(matches!(
            fixture.repository.create(
                owner("user"),
                "malformed",
                Some(Timestamp {
                    seconds: expiry.seconds,
                    nanos: -1
                })
            ),
            Err(ApiKeyError::InvalidExpiry)
        ));

        let (observed, updates) = tokio::sync::watch::channel(None);
        fixture
            .repository
            .site
            .register_change_observer(Arc::new(move |site| {
                observed.send_replace(site.api_keys[0].key.clone());
            }));
        let (revoked, changed) = fixture
            .repository
            .revoke(&owner("user"), &key.api_key_id)
            .expect("revoked");
        assert!(changed);
        assert_eq!(
            revoked.revoked_at,
            Some(timestamp_from(fixture.clock.wall_now()))
        );
        assert!(!usable_at(
            &revoked,
            &timestamp_from(fixture.clock.wall_now())
        ));
        assert_eq!(updates.borrow().as_ref(), Some(&revoked));

        fixture.clock.advance(Duration::from_secs(1));
        assert_eq!(
            fixture
                .repository
                .revoke(&owner("user"), &key.api_key_id)
                .expect("same revocation"),
            (revoked.clone(), false)
        );
        assert_eq!(
            fixture.reopen().snapshot().expect("site").api_keys[0]
                .key
                .as_ref(),
            Some(&revoked)
        );
        let (replacement, _) = fixture
            .repository
            .create(owner("user"), "script", None)
            .expect("revoked key frees its name");
        assert_ne!(key.api_key_id, replacement.api_key_id);
    }

    #[tokio::test]
    async fn cancelled_key_writes_keep_manager_custody_until_persisted() {
        use std::fs::{File, TryLockError};

        use dotcore_domain::real_time;

        use crate::access::api_key::manager::ApiKeyManager;

        for revoke in [false, true] {
            let fixture = Fixture::new();
            let prior = revoke.then(|| {
                fixture
                    .repository
                    .create(owner("user"), "script", None)
                    .expect("original key")
                    .0
            });
            let lock_path = fixture.path.with_file_name("state.pb.lock");
            let custody = File::create(&lock_path).expect("owner lock");
            custody.try_lock().expect("manager owns state");
            let replacement = File::open(&lock_path).expect("replacement");
            let (started, entered) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let clock = GatedClock {
                clock: fixture.clock.clone(),
                gate: std::sync::Mutex::new(Some((started, blocked))),
            };
            let manager =
                ApiKeyManager::new(fixture.reopen(), Arc::new(clock), Some(Arc::new(custody)));
            let caller = tokio::spawn({
                let manager = manager.clone();
                let prior = prior.clone();
                async move {
                    if let Some(key) = prior {
                        manager
                            .revoke(owner("user"), key.api_key_id)
                            .await
                            .expect("revoke");
                    } else {
                        manager
                            .create(owner("user"), "script".to_owned(), None)
                            .await
                            .expect("create");
                    }
                }
            });
            real_time::bound(Duration::from_secs(5), entered)
                .await
                .expect("writer deadline")
                .expect("writer entered");
            caller.abort();
            assert!(caller.await.expect_err("cancelled").is_cancelled());
            drop(manager);
            assert!(matches!(
                replacement.try_lock(),
                Err(TryLockError::WouldBlock)
            ));

            release.send(()).expect("release writer");
            real_time::bound(Duration::from_secs(5), async {
                loop {
                    match replacement.try_lock() {
                        Ok(()) => break,
                        Err(TryLockError::WouldBlock) => {
                            real_time::pause(Duration::from_millis(5)).await
                        }
                        Err(error) => panic!("owner lock: {error}"),
                    }
                }
            })
            .await
            .expect("replacement takes custody");
            let keys = ApiKeyRepository::new(fixture.reopen(), Arc::new(fixture.clock.clone()))
                .list(&owner("user"))
                .expect("persisted keys");
            assert_eq!(keys.len(), 1);
            let now = timestamp_from(fixture.clock.wall_now());
            if let Some(mut original) = prior {
                original.revoked_at = Some(now);
                assert_eq!(keys[0], original);
            } else {
                assert_eq!(keys[0].name, "script");
                assert_eq!(keys[0].created_at, Some(now));
                assert_eq!(keys[0].revoked_at, None);
            }
        }
    }

    /// Stops the writer when it timestamps the mutation inside the site transaction.
    #[derive(Debug)]
    struct GatedClock {
        clock: VirtualClock,
        gate: std::sync::Mutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                std::sync::mpsc::Receiver<()>,
            )>,
        >,
    }

    impl Clock for GatedClock {
        fn now(&self) -> tokio::time::Instant {
            self.clock.now()
        }

        fn wall_now(&self) -> std::time::SystemTime {
            if let Some((started, release)) = self.gate.lock().expect("gate").take() {
                started.send(()).expect("signal writer");
                release
                    .recv_timeout(Duration::from_secs(10))
                    .expect("release writer");
            }
            self.clock.wall_now()
        }

        fn sleep_until(&self, deadline: tokio::time::Instant) -> dotcore_domain::clock::ClockSleep {
            self.clock.sleep_until(deadline)
        }
    }

    struct Fixture {
        path: std::path::PathBuf,
        repository: ApiKeyRepository,
        clock: VirtualClock,
        _root: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let root = dotcore_domain::test_support::canonical_tempdir().expect("site folder");
            let path = root.path().join("site.yaml");
            let site = crate::test_support::routed_site(&[]);
            std::fs::write(
                &path,
                dotcore_proto::yaml::to_string(&site).expect("site YAML"),
            )
            .expect("write site");
            let clock = VirtualClock::starting_at(UNIX_EPOCH + Duration::from_secs(4_001));
            let repository = ApiKeyRepository::new(load(&path), Arc::new(clock.clone()));
            Self {
                path,
                repository,
                clock,
                _root: root,
            }
        }

        fn reopen(&self) -> SiteRepository {
            load(&self.path)
        }
    }

    fn load(path: &std::path::Path) -> SiteRepository {
        SiteRepository::load(path, crate::test_support::site_declaration_rules())
            .expect("load site")
    }

    fn owner(user_id: &str) -> OwnerScope {
        OwnerScope::new(Some(user_id), Some("administrator"))
    }
}
