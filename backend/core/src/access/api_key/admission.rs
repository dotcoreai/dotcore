//! Admission and credential lifetimes for user inference keys.

use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use dotcore_domain::{clock::Clock, timing::ApiKeyTiming};
use dotcore_proto::{
    dotcore::access::v1::StoredApiKey, google::protobuf::Timestamp, timestamp::timestamp_from,
};
use dotcore_site::repository::{SiteRepository, SiteRepositoryError};
use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::warn;

use super::repository::{ApiKeyRepository, LAST_USE_GRANULARITY};
use crate::access::token;

/// The site's current user-key verifiers and lifetime signals. The site repository remains the
/// authority; its change notifications update the projection even when writing the site fails.
#[derive(Clone)]
pub(crate) struct UserApiKeyAdmission(Arc<Admission>);

impl UserApiKeyAdmission {
    pub(crate) fn new(
        site: SiteRepository,
        clock: Arc<dyn Clock>,
        timing: ApiKeyTiming,
        custody: Arc<dyn Send + Sync>,
    ) -> Result<Self, SiteRepositoryError> {
        let admission = Arc::new(Admission {
            repository: ApiKeyRepository::new(site.clone(), Arc::clone(&clock)),
            clock,
            timing,
            state: Mutex::new(AdmissionState::default()),
            _custody: custody,
        });
        let observer = Arc::downgrade(&admission);
        site.register_change_observer(Arc::new(move |site| {
            if let Some(admission) = observer.upgrade() {
                admission.observe(&site.api_keys);
            }
        }));
        // Seed under the same site lock that serializes change notifications, so an accepted
        // withdrawal cannot be replaced by an older startup snapshot.
        site.with_api_keys(|keys| admission.observe(keys))?;
        Ok(Self(admission))
    }

    /// Verifies a user key and returns only the signal for when this credential stops working.
    pub(crate) fn admit(
        &self,
        presented: &str,
    ) -> Option<impl Future<Output = ()> + Send + 'static + use<>> {
        let (id, payload) = presented.strip_prefix("dotcore_")?.split_once('_')?;
        if !id.starts_with("key-") || id.len() != 36 || payload.len() != 51 {
            return None;
        }
        let mut state = self.0.state();
        let key = state.keys.get_mut(id)?;
        let now = self.0.clock.wall_now();
        if key
            .expiry
            .as_ref()
            .is_some_and(|expiry| now >= expiry.wall || self.0.clock.now() >= expiry.deadline)
        {
            key.ended.cancel();
            return None;
        }
        if key.ended.is_cancelled() || !token::matches(presented, &key.verifier) {
            return None;
        }
        let ended = key.ended.clone();
        let expiry = key.expiry.as_ref().map(|expiry| expiry.wait.clone());
        let hour = timestamp_from(dotcore_domain::clock::slot_start(now, LAST_USE_GRANULARITY));
        let due = key.last_use.is_none_or(|last| last.seconds < hour.seconds);
        if due {
            key.last_use = Some(hour);
            state.pending.insert(id.to_owned(), hour);
            if !state.writing {
                state.writing = true;
                let admission = Arc::clone(&self.0);
                tokio::task::spawn_blocking(move || admission.write_pending_uses());
            }
        }
        drop(state);

        Some(async move {
            if let Some(expiry) = expiry {
                expiry.await;
            } else {
                ended.cancelled().await;
            }
        })
    }
}

struct Admission {
    repository: ApiKeyRepository,
    clock: Arc<dyn Clock>,
    timing: ApiKeyTiming,
    state: Mutex<AdmissionState>,
    // Keep the site owned until any accepted background metadata write finishes.
    _custody: Arc<dyn Send + Sync>,
}

impl Admission {
    fn observe(&self, records: &[StoredApiKey]) {
        let mut state = self.state();
        let mut previous = std::mem::take(&mut state.keys);
        for record in records {
            let Some(key) = record.key.as_ref().filter(|key| key.revoked_at.is_none()) else {
                continue;
            };
            let mut live = match previous.remove(&key.api_key_id) {
                Some(live)
                    if live.verifier == record.token_sha256
                        && live.expires_at == key.expires_at =>
                {
                    live
                }
                _ => {
                    let Some(live) = LiveKey::new(
                        record.token_sha256.clone(),
                        key.expires_at,
                        &self.clock,
                        self.timing,
                    ) else {
                        continue;
                    };
                    live
                }
            };
            if let Some(last) = key.last_used_at
                && live.last_use.is_none_or(|seen| seen.seconds < last.seconds)
            {
                live.last_use = Some(last);
            }
            state.keys.insert(key.api_key_id.clone(), live);
        }
        // Dropping removed entries ends their signals as the site publishes the change.
        drop(previous);
    }

    fn write_pending_uses(&self) {
        loop {
            let pending = {
                let mut state = self.state();
                if state.pending.is_empty() {
                    state.writing = false;
                    return;
                }
                std::mem::take(&mut state.pending)
            };
            if let Err(error) = self.repository.record_uses(&pending) {
                warn!(%error, event_kind = "api_key_last_use_write_failed", "Could not record API key use");
            }
        }
    }

    fn state(&self) -> MutexGuard<'_, AdmissionState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Default)]
struct AdmissionState {
    keys: BTreeMap<String, LiveKey>,
    pending: BTreeMap<String, Timestamp>,
    writing: bool,
}

struct LiveKey {
    verifier: String,
    expires_at: Option<Timestamp>,
    expiry: Option<KeyExpiry>,
    last_use: Option<Timestamp>,
    ended: CancellationToken,
    _cancel_on_drop: DropGuard,
}

impl LiveKey {
    fn new(
        verifier: String,
        expires_at: Option<Timestamp>,
        clock: &Arc<dyn Clock>,
        timing: ApiKeyTiming,
    ) -> Option<Self> {
        let ended = CancellationToken::new();
        let expiry = if let Some(expires_at) = expires_at {
            let wall = UNIX_EPOCH.checked_add(Duration::new(
                expires_at.seconds.try_into().ok()?,
                expires_at.nanos.try_into().ok()?,
            ))?;
            let instant = clock.now();
            let remaining = wall.duration_since(clock.wall_now()).unwrap_or_default();
            let deadline = instant.checked_add(remaining)?;
            let wait = wait_for_expiry(
                Arc::clone(clock),
                wall,
                deadline,
                timing.expiry_wall_recheck,
                ended.clone(),
            )
            .boxed()
            .shared();
            Some(KeyExpiry {
                wall,
                deadline,
                wait,
            })
        } else {
            None
        };
        Some(Self {
            verifier,
            expires_at,
            expiry,
            last_use: None,
            _cancel_on_drop: ended.clone().drop_guard(),
            ended,
        })
    }
}

struct KeyExpiry {
    wall: SystemTime,
    deadline: Instant,
    // Only admitted requests drive this shared wait. An unused key has no running task.
    wait: Shared<BoxFuture<'static, ()>>,
}

async fn wait_for_expiry(
    clock: Arc<dyn Clock>,
    wall: SystemTime,
    deadline: Instant,
    recheck: Duration,
    ended: CancellationToken,
) {
    let expiry = async {
        loop {
            let now = clock.now();
            if now >= deadline || clock.wall_now() >= wall {
                break;
            }

            // A forward wall step can end access early; a rollback cannot extend the deadline.
            clock.sleep_until(now + (deadline - now).min(recheck)).await;
        }
    };
    tokio::select! {
        biased;
        () = ended.cancelled() => {},
        () = expiry => ended.cancel(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use dotcore_domain::{clock::VirtualClock, deployment::secret::SecretValue, timing::Timing};

    use super::*;
    use crate::access::{api_key::OwnerScope, token::BearerToken};

    #[tokio::test]
    async fn a_user_key_expires_at_its_exact_deadline_and_can_no_longer_admit() {
        let fixture = Fixture::new();
        let delay = Duration::from_secs(20);
        let expires = timestamp_from(fixture.clock.wall_now() + delay);
        let (_, key) = fixture
            .repository
            .create(owner(), "short lived", Some(expires))
            .expect("key");
        let (_, other) = fixture
            .repository
            .create(owner(), "other", None)
            .expect("another key");
        let admission = fixture.admission();

        let made_up_secret = SecretValue::new(key.expose().replacen(
            &key.expose()[key.expose().len() - 9..],
            "aaaaaaaaa",
            1,
        ));
        assert!(admission.admit(made_up_secret.expose()).is_none());
        let share = BearerToken::generate("share-1")
            .expect("share token")
            .into_secret();
        assert!(admission.admit(share.expose()).is_none());
        let mut ended = std::pin::pin!(admission.admit(key.expose()).expect("user key admitted"));
        let mut other_ended =
            std::pin::pin!(admission.admit(other.expose()).expect("other key admitted"));

        assert!(futures_util::poll!(&mut ended).is_pending());
        fixture.clock.advance(delay - Duration::from_nanos(1));
        assert!(futures_util::poll!(&mut ended).is_pending());
        fixture.clock.advance(Duration::from_nanos(1));
        assert!(futures_util::poll!(&mut ended).is_ready());
        assert!(admission.admit(key.expose()).is_none());
        assert!(futures_util::poll!(&mut other_ended).is_pending());
    }

    #[tokio::test]
    async fn a_wall_clock_step_ends_existing_guards_within_one_recheck() {
        let fixture = Fixture::new();
        let recheck = Timing::test().api_key.expiry_wall_recheck;
        let delay = recheck * 10;
        let expires = timestamp_from(fixture.clock.wall_now() + delay);
        let (_, key) = fixture
            .repository
            .create(owner(), "expiring client", Some(expires))
            .expect("key");
        let (_, unbounded) = fixture
            .repository
            .create(owner(), "non-expiring client", None)
            .expect("key without expiry");
        let admission = fixture.admission();
        let mut first = std::pin::pin!(admission.admit(key.expose()).expect("first guard"));
        let mut second = std::pin::pin!(admission.admit(key.expose()).expect("second guard"));
        let mut other = std::pin::pin!(
            admission
                .admit(unbounded.expose())
                .expect("unbounded guard")
        );
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        assert!(futures_util::poll!(&mut other).is_pending());

        let monotonic_start = fixture.clock.now();
        fixture.clock.step_wall_forward(delay);
        assert_eq!(fixture.clock.now(), monotonic_start);
        assert_eq!(timestamp_from(fixture.clock.wall_now()), expires);
        fixture.clock.advance(recheck);
        assert!(futures_util::poll!(&mut first).is_ready());
        assert!(futures_util::poll!(&mut second).is_ready());
        assert!(futures_util::poll!(&mut other).is_pending());

        fixture.clock.step_wall_back(delay);
        assert!(
            admission.admit(key.expose()).is_none(),
            "an ended key stays ended"
        );
        assert!(admission.admit(unbounded.expose()).is_some());
    }

    #[tokio::test]
    async fn a_rollback_does_not_extend_the_original_monotonic_deadline() {
        let fixture = Fixture::new();
        let delay = Timing::test().api_key.expiry_wall_recheck + Duration::from_millis(50);
        let wall_start = fixture.clock.wall_now();
        let expires = timestamp_from(wall_start + delay);
        let (_, key) = fixture
            .repository
            .create(owner(), "expiring client", Some(expires))
            .expect("key");
        let admission = fixture.admission();
        let mut ended = std::pin::pin!(admission.admit(key.expose()).expect("guard"));
        assert!(futures_util::poll!(&mut ended).is_pending());

        fixture.clock.step_wall_back(delay);
        fixture.clock.advance(delay - Duration::from_nanos(1));
        assert!(futures_util::poll!(&mut ended).is_pending());
        fixture.clock.advance(Duration::from_nanos(1));
        assert_eq!(fixture.clock.wall_now(), wall_start);
        assert!(futures_util::poll!(&mut ended).is_ready());
        assert!(admission.admit(key.expose()).is_none());
    }

    #[tokio::test]
    async fn revocation_ends_previously_admitted_streams_without_waiting_for_a_new_request() {
        let fixture = Fixture::new();
        let admission = fixture.admission();
        let expires = timestamp_from(fixture.clock.wall_now() + Duration::from_secs(60));
        let (record, key) = fixture
            .repository
            .create(owner(), "expiring key", Some(expires))
            .expect("key");
        let mut first = std::pin::pin!(admission.admit(key.expose()).expect("admitted"));
        let mut second = std::pin::pin!(admission.admit(key.expose()).expect("admitted"));
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());

        fixture
            .repository
            .revoke(&owner(), &record.api_key_id)
            .expect("revoke");
        assert!(futures_util::poll!(&mut first).is_ready());
        assert!(futures_util::poll!(&mut second).is_ready());
        assert!(admission.admit(key.expose()).is_none());
    }

    #[tokio::test]
    async fn accepted_calls_persist_once_per_utc_hour_and_refusals_do_not_count() {
        let fixture = Fixture::new();
        let (record, key) = fixture
            .repository
            .create(owner(), "coarse usage", None)
            .expect("key");
        let admission = fixture.admission();
        let writes = fixture.site.register_change_listener();
        let mut written = std::pin::pin!(writes.notified());
        assert!(admission.admit("dotcore_key-invalid_synthetic").is_none());
        assert!(futures_util::poll!(&mut written).is_pending());
        assert_eq!(
            fixture.repository.list(&owner()).expect("keys"),
            vec![record]
        );

        for _ in 0..8 {
            assert!(admission.admit(key.expose()).is_some());
        }
        tokio::time::timeout(Duration::from_secs(5), &mut written)
            .await
            .expect("first hour written");
        assert_eq!(
            fixture.persisted_last_use(),
            Some(Timestamp {
                seconds: 3_600,
                nanos: 0
            })
        );
        let mut written = std::pin::pin!(writes.notified());
        assert!(admission.admit(key.expose()).is_some());
        assert!(futures_util::poll!(&mut written).is_pending());

        fixture.clock.advance(Duration::from_secs(3_199));
        assert!(admission.admit(key.expose()).is_some());
        tokio::time::timeout(Duration::from_secs(5), &mut written)
            .await
            .expect("next hour written");
        assert_eq!(
            fixture.persisted_last_use(),
            Some(Timestamp {
                seconds: 7_200,
                nanos: 0
            })
        );
    }

    struct Fixture {
        root: tempfile::TempDir,
        site: SiteRepository,
        repository: ApiKeyRepository,
        clock: VirtualClock,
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
            let site = load(&path);
            let clock = VirtualClock::starting_at(UNIX_EPOCH + Duration::from_secs(4_001));
            let repository = ApiKeyRepository::new(site.clone(), Arc::new(clock.clone()));
            Self {
                root,
                site,
                repository,
                clock,
            }
        }

        fn admission(&self) -> UserApiKeyAdmission {
            UserApiKeyAdmission::new(
                self.site.clone(),
                Arc::new(self.clock.clone()),
                Timing::test().api_key,
                Arc::new(()),
            )
            .expect("API-key admission")
        }

        fn persisted_last_use(&self) -> Option<Timestamp> {
            let path = self.root.path().join("site.yaml");
            let _ = self
                .site
                .snapshot()
                .expect("preceding site write completed");
            load(&path)
                .with_api_keys(|records| records[0].key.as_ref().expect("key").last_used_at)
                .expect("read durable marker")
        }
    }

    fn load(path: &std::path::Path) -> SiteRepository {
        SiteRepository::load(path, crate::test_support::site_declaration_rules())
            .expect("site repository")
    }

    fn owner() -> OwnerScope {
        OwnerScope::new(Some("administrator"), Some("administrator"))
    }
}
