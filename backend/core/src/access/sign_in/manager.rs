//! The identity and access manager's sign-in: who may manage the site, and the decision the
//! management API enforces.
//!
//! It checks a username and password and starts a session, answers which caller a presented
//! session or local credential is, or none, and ends sessions on sign-out and expiry. Sessions are
//! kept in the access store so they last across restarts, and each one can tell the streams it
//! opened that it ended. The local credential is new at each start and recorded with the
//! addresses the site listens on until the process stops.

use std::{
    collections::BTreeMap,
    future::Future,
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{Arc, Mutex, Weak},
    task::Poll,
    time::SystemTime,
};

use dotcore_domain::{clock::Clock, deployment::secret::SecretValue, timing::SignInTiming};
use tokio::{sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::{
    DevelopmentNoAuth,
    password::{PasswordChecks, PasswordError},
    store::{AccessStore, AccessStoreError, StoredSession, StoredUser},
    throttle::SignInThrottle,
};
use crate::access::token::{self, BearerToken};

/// What the local credential's token names, apart from every session's random identity.
const LOCAL_CREDENTIAL_ID: &str = "local";

/// Length in bytes of a random session or user identity.
const IDENTITY_BYTES: usize = 16;

/// The identity and access manager's sign-in.
///
/// Clones share one state. Users are read once at start, since they change only while the site
/// is stopped; sessions live in memory and are written to the access store on every change.
#[derive(Clone)]
pub(crate) struct SignInManager {
    shared: Arc<SignInShared>,
}

impl SignInManager {
    /// Opens the site's sign-in state and starts session expiry maintenance on the current runtime.
    /// A damaged store stops the site from starting, as does asking for the development no-auth
    /// mode on a site already set up with an administrator.
    pub(crate) fn open(
        site_root: &Path,
        clock: Arc<dyn Clock>,
        timing: SignInTiming,
        development: Option<DevelopmentNoAuth>,
    ) -> Result<Self, SignInOpenError> {
        let store = AccessStore::open(site_root)?;
        let users = store.users()?;
        if development.is_some() && !users.is_empty() {
            return Err(SignInOpenError::DevelopmentSiteHasAdministrator);
        }
        let records = store.sessions()?;
        let wall_now = clock.wall_now();
        let now = clock.now();
        let sessions = records
            .into_iter()
            .map(|record| LiveSession::new(record, now, wall_now, &timing))
            .filter(|session| session.expires_at > now)
            .map(|session| (session.record.session_id.clone(), session))
            .collect();
        let local =
            BearerToken::generate(LOCAL_CREDENTIAL_ID).map_err(SignInOpenError::Randomness)?;
        let (session_added, additions) = watch::channel(());
        let shared = Arc::new(SignInShared {
            passwords: PasswordChecks::new(&timing)?,
            throttle: SignInThrottle::new(Arc::clone(&clock), timing),
            local_sha256: local.sha256_hex(),
            local: local.into_secret(),
            local_ended: CancellationToken::new(),
            sessions: Mutex::new(sessions),
            session_added,
            writing: Mutex::new(()),
            store,
            users,
            clock: Arc::clone(&clock),
            timing,
            development,
        });
        tokio::spawn(SignInShared::expire_sessions(
            Arc::downgrade(&shared),
            clock,
            additions,
        ));
        Ok(Self { shared })
    }

    /// Whether the site has an administrator who can sign in.
    pub(crate) fn has_administrator(&self) -> bool {
        !self.shared.users.is_empty()
    }

    /// The development no-auth mode this site runs in, if any.
    pub(crate) fn development_no_auth(&self) -> Option<&DevelopmentNoAuth> {
        self.shared.development.as_ref()
    }

    /// The caller a presented credential is: a live session, which this use keeps from idling
    /// out, or the local credential. None for anything else.
    pub(crate) fn authenticate(&self, presented: &str) -> Option<Caller> {
        let token_id = token::token_id(presented)?;
        if token_id == LOCAL_CREDENTIAL_ID {
            return token::matches(presented, &self.shared.local_sha256).then(|| Caller {
                credential: CallerCredential::LocalCredential,
                ended: self.shared.local_ended.clone(),
                session_state: None,
            });
        }
        let mut sessions = self.shared.lock_sessions();
        let session = sessions.get_mut(token_id)?;
        if !token::matches(presented, &session.record.token_sha256) {
            return None;
        }
        let now = self.shared.clock.now();
        if now >= session.expires_at {
            return None;
        }
        let timing = &self.shared.timing;
        session.expires_at = (now + timing.session_idle).min(session.maximum_age_at);
        session.record.last_used_at = self.shared.clock.wall_now();
        let record_use = now >= session.record_use_at;
        if record_use {
            session.record_use_at = now + timing.session_use_record_interval;
        }
        let caller = Caller {
            credential: CallerCredential::Session {
                session_id: session.record.session_id.clone(),
                user_id: session.record.user_id.clone(),
            },
            ended: session.ended.clone(),
            session_state: Some(Arc::downgrade(&self.shared)),
        };
        drop(sessions);
        if record_use {
            self.persist_in_background();
        }
        Some(caller)
    }

    /// Checks `username` and `password` from `source` and starts a session. A wrong username
    /// and a wrong password get the same refusal after the same work; a source that fails too
    /// often is paused, other sources are not.
    pub(crate) async fn sign_in(
        &self,
        username: &str,
        password: SecretValue,
        source: IpAddr,
    ) -> Result<NewSession, SignInError> {
        if !self.has_administrator() {
            return Err(SignInError::AdministratorMissing);
        }
        let attempt = self
            .shared
            .throttle
            .admit(source)
            .map_err(|retry_after| SignInError::SlowDown { retry_after })?;
        let user = self
            .shared
            .users
            .iter()
            .find(|user| user.username == username);
        let matched = self
            .shared
            .passwords
            .check(password, user.map(|user| user.password_hash.clone()))
            .await
            .map_err(|_| SignInError::Busy)?;
        let Some(user) = user.filter(|_| matched) else {
            info!(event_kind = "sign_in_refused", source = %source, "sign-in refused");
            return Err(SignInError::WrongCredentials);
        };
        attempt.succeeded();

        let wall_now = self.shared.clock.wall_now();
        let session_id = random_identity().map_err(SignInError::Randomness)?;
        let token = BearerToken::generate(&session_id).map_err(SignInError::Randomness)?;
        let record = StoredSession {
            session_id: session_id.clone(),
            user_id: user.user_id.clone(),
            token_sha256: token.sha256_hex(),
            signed_in_at: wall_now,
            last_used_at: wall_now,
        };
        let timing = &self.shared.timing;
        let expires_at = wall_now + timing.session_idle.min(timing.session_max_age);
        let session = LiveSession::new(record, self.shared.clock.now(), wall_now, timing);
        self.shared
            .lock_sessions()
            .insert(session_id.clone(), session);
        self.shared.session_added.send_replace(());
        if let Err(error) = self.persist().await {
            // A session that wouldn't survive a restart is never handed out.
            self.shared.lock_sessions().remove(&session_id);
            return Err(SignInError::Store(error));
        }
        info!(
            event_kind = "session_started",
            session_id,
            user_id = %user.user_id,
            "session started"
        );
        Ok(NewSession {
            token: token.into_secret(),
            expires_at,
        })
    }

    /// Ends the session `presented` names, at once for every stream it opened.
    pub(crate) async fn sign_out(&self, presented: &str) -> Result<(), SignOutError> {
        let caller = self
            .authenticate(presented)
            .ok_or(SignOutError::NotSignedIn)?;
        let CallerCredential::Session { session_id, .. } = caller.credential else {
            return Err(SignOutError::NotASession);
        };
        self.shared.lock_sessions().remove(&session_id);
        info!(event_kind = "session_ended", session_id, "session ended");
        // The session already ended in memory; a failed write only lets it return after a
        // restart, until it expires.
        self.persist().await.map_err(SignOutError::Store)
    }

    /// The caller a call with no credential becomes in the development no-auth mode. Its
    /// credential never ends, so neither do its streams.
    pub(super) fn development_administrator(&self) -> Caller {
        Caller {
            credential: CallerCredential::DevelopmentAdministrator,
            ended: CancellationToken::new(),
            session_state: None,
        }
    }

    /// Records this run's local credential, valid at `addresses`, until the returned file drops.
    pub(crate) fn publish_local_credential(
        &self,
        addresses: Vec<SocketAddr>,
    ) -> Result<LocalCredentialFile, AccessStoreError> {
        self.shared
            .store
            .write_local_credential(self.shared.local.expose(), addresses)?;
        Ok(LocalCredentialFile {
            store: self.shared.store.clone(),
            ended: self.shared.local_ended.clone(),
        })
    }

    /// Writes the live sessions to the access store, off the async executor.
    async fn persist(&self) -> Result<(), SessionWriteError> {
        let shared = Arc::clone(&self.shared);
        tokio::task::spawn_blocking(move || shared.persist())
            .await
            .map_err(SessionWriteError::Interrupted)?
            .map_err(SessionWriteError::Store)
    }

    /// Writes the live sessions in the background; a failure is retried by the next write.
    fn persist_in_background(&self) {
        let shared = Arc::clone(&self.shared);
        tokio::task::spawn_blocking(move || {
            if let Err(error) = shared.persist() {
                warn!(
                    event_kind = "sessions_unwritten",
                    error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                    "sessions could not be written to the access store; the next change retries",
                );
            }
        });
    }
}

/// Who a management call comes from, and how to learn that its credential ended.
#[derive(Clone, Debug)]
pub(crate) struct Caller {
    credential: CallerCredential,
    ended: CancellationToken,
    session_state: Option<Weak<SignInShared>>,
}

impl Caller {
    pub(crate) fn credential(&self) -> &CallerCredential {
        &self.credential
    }

    /// Completes when the caller signs out, its session expires, or its local credential is
    /// removed. Management streams use it to stop sending data.
    pub(crate) fn ended(&self) -> impl Future<Output = ()> + Send + 'static {
        let ended = self.ended.clone();
        let session = match (&self.credential, &self.session_state) {
            (CallerCredential::Session { session_id, .. }, Some(shared)) => {
                Some((session_id.clone(), shared.clone()))
            }
            _ => None,
        };
        async move {
            if let Some((session_id, shared)) = session {
                tokio::select! {
                    biased;
                    () = ended.cancelled() => {}
                    () = SignInShared::wait_for_expiry(&shared, &session_id) => {}
                }
            } else {
                ended.cancelled().await;
            }
        }
    }
}

/// The credential a caller presented.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CallerCredential {
    /// A console session of one user.
    Session { session_id: String, user_id: String },

    /// The local credential `dotc` reads from the site folder.
    LocalCredential,

    /// No credential, accepted only in the development no-auth mode.
    DevelopmentAdministrator,
}

/// A started session: its token, handed out only once, and when it ends unless used again.
#[derive(Debug)]
pub(crate) struct NewSession {
    pub(crate) token: SecretValue,
    pub(crate) expires_at: SystemTime,
}

/// This run's local credential in the access store, removed when dropped, which also ends the
/// streams it opened.
#[derive(Debug)]
pub(crate) struct LocalCredentialFile {
    store: AccessStore,
    ended: CancellationToken,
}

impl Drop for LocalCredentialFile {
    fn drop(&mut self) {
        self.ended.cancel();
        if let Err(error) = self.store.remove_local_credential() {
            warn!(
                event_kind = "local_credential_unremoved",
                error = %error,
                "the local credential could not be removed; the next start replaces it",
            );
        }
    }
}

/// A sign-in that started no session.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SignInError {
    #[error("the username or password is wrong")]
    WrongCredentials,

    #[error("the site has no administrator yet; create one on the site's machine")]
    AdministratorMissing,

    #[error("too many failed sign-ins from this address; try again in {}s", retry_after.as_secs().max(1))]
    SlowDown { retry_after: std::time::Duration },

    #[error("too many sign-ins are being checked; try again shortly")]
    Busy,

    #[error("the session could not be generated")]
    Randomness(#[source] getrandom::Error),

    #[error("the session could not be kept")]
    Store(#[source] SessionWriteError),
}

/// A sign-out that ended no session.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SignOutError {
    #[error("no live session was presented")]
    NotSignedIn,

    #[error("only a session can sign out")]
    NotASession,

    #[error("the session ended, but the access store could not be written")]
    Store(#[source] SessionWriteError),
}

/// Sessions could not be written to the access store.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionWriteError {
    #[error(transparent)]
    Store(AccessStoreError),

    #[error("the sessions write was interrupted")]
    Interrupted(#[source] tokio::task::JoinError),
}

/// Sign-in state could not be opened, so the site can't start.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SignInOpenError {
    #[error(transparent)]
    Store(#[from] AccessStoreError),

    #[error("the dummy password hash could not be made")]
    Password(#[from] PasswordError),

    #[error("the local credential could not be generated")]
    Randomness(#[source] getrandom::Error),

    #[error(
        "the development no-auth mode refuses a site with an administrator; start the site without \
         the mode, or reset it"
    )]
    DevelopmentSiteHasAdministrator,
}

/// State the manager's decisions and changes share.
struct SignInShared {
    store: AccessStore,
    users: Vec<StoredUser>,
    passwords: PasswordChecks,
    throttle: SignInThrottle,
    clock: Arc<dyn Clock>,
    timing: SignInTiming,

    /// The development no-auth mode, in which a call with no credential is the administrator.
    development: Option<DevelopmentNoAuth>,

    /// This run's local credential, written to the access store, and its hash, checked in
    /// constant time.
    local: SecretValue,
    local_sha256: String,

    /// Ended when this run's local credential is removed.
    local_ended: CancellationToken,

    /// Live sessions by identity.
    sessions: Mutex<BTreeMap<String, LiveSession>>,

    /// Wakes expiry maintenance when a new session might expire before the current deadline.
    session_added: watch::Sender<()>,

    /// Held while the sessions are written, so the last write holds the latest sessions.
    writing: Mutex<()>,
}

impl SignInShared {
    async fn expire_sessions(
        shared: Weak<Self>,
        clock: Arc<dyn Clock>,
        mut additions: watch::Receiver<()>,
    ) {
        loop {
            let next = {
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let mut sessions = shared.lock_sessions();
                shared.prune_expired(&mut sessions);
                sessions.values().map(|session| session.expires_at).min()
            };
            let deadline = async {
                match next {
                    Some(deadline) => clock.sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = deadline => {}
                changed = additions.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }

    async fn wait_for_expiry(shared: &Weak<Self>, session_id: &str) {
        let mut wait = None;
        std::future::poll_fn(|context| {
            loop {
                let Some(shared) = shared.upgrade() else {
                    return Poll::Ready(());
                };
                let sessions = shared.lock_sessions();
                let Some(session) = sessions.get(session_id) else {
                    return Poll::Ready(());
                };
                let at = session.expires_at;
                // A ready response can be polled before the timer is woken. Check the live
                // deadline on every poll so data does not depend on timer scheduling.
                if shared.clock.now() >= at {
                    return Poll::Ready(());
                }
                drop(sessions);

                let (deadline, sleep) =
                    wait.get_or_insert_with(|| (at, shared.clock.sleep_until(at)));
                if *deadline != at {
                    *deadline = at;
                    *sleep = shared.clock.sleep_until(at);
                }
                if sleep.as_mut().poll(context).is_pending() {
                    return Poll::Pending;
                }
            }
        })
        .await
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, LiveSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(|value| value.into_inner())
    }

    fn persist(&self) -> Result<(), AccessStoreError> {
        let _writing = self
            .writing
            .lock()
            .unwrap_or_else(|value| value.into_inner());
        let records = {
            let mut sessions = self.lock_sessions();
            self.prune_expired(&mut sessions);
            sessions
                .values()
                .map(|session| session.record.clone())
                .collect()
        };
        self.store.write_sessions(records)
    }

    fn prune_expired(&self, sessions: &mut BTreeMap<String, LiveSession>) {
        let now = self.clock.now();
        sessions.retain(|session_id, session| {
            if session.expires_at > now {
                return true;
            }
            info!(
                event_kind = "session_expired",
                session_id, "session expired"
            );
            false
        });
    }
}

struct LiveSession {
    record: StoredSession,
    expires_at: Instant,
    maximum_age_at: Instant,
    record_use_at: Instant,
    ended: CancellationToken,
}

impl LiveSession {
    fn new(
        record: StoredSession,
        now: Instant,
        wall_now: SystemTime,
        timing: &SignInTiming,
    ) -> Self {
        // Only the time spent before this run is measured against the persisted wall timestamps.
        let age = wall_now
            .duration_since(record.signed_in_at)
            .unwrap_or_default();
        let idle = wall_now
            .duration_since(record.last_used_at)
            .unwrap_or_default();
        let maximum_age_at = now + timing.session_max_age.saturating_sub(age);
        Self {
            record,
            expires_at: (now + timing.session_idle.saturating_sub(idle)).min(maximum_age_at),
            maximum_age_at,
            record_use_at: now + timing.session_use_record_interval.saturating_sub(idle),
            ended: CancellationToken::new(),
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.ended.cancel();
    }
}

/// A new random identity for a user or a session, in lowercase hexadecimal.
pub(super) fn random_identity() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; IDENTITY_BYTES];
    getrandom::fill(&mut bytes)?;
    Ok(hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        net::Ipv4Addr,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        time::{Duration, UNIX_EPOCH},
    };

    use dotcore_domain::{clock::VirtualClock, timing::Timing};

    use super::*;
    use crate::access::sign_in::{StoppedSiteAccess, store::ACCESS_DIRECTORY};

    const USERNAME: &str = "admin";
    const PASSWORD: &str = "correct horse battery staple";
    const OWNER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
    const STRANGER: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));

    #[tokio::test]
    async fn the_store_keeps_only_hashes_in_owner_only_files() {
        let fixture = Fixture::with_administrator();
        let sign_in = fixture.manager();

        let session = sign_in
            .sign_in(USERNAME, password(PASSWORD), OWNER)
            .await
            .expect("signed in");
        let _local = sign_in
            .publish_local_credential(vec!["127.0.0.1:50051".parse().expect("address")])
            .expect("local credential");

        let folder = fixture.access_root();
        assert_eq!(mode(&folder), 0o700);
        let mut files = Vec::new();
        for entry in fs::read_dir(&folder).expect("access store") {
            let path = entry.expect("entry").path();
            let text = fs::read_to_string(&path).expect("file");
            assert_eq!(mode(&path), 0o600, "{}", path.display());
            assert!(!text.contains(PASSWORD), "{}", path.display());
            assert!(!text.contains(session.token.expose()), "{}", path.display());
            files.push(
                path.file_name()
                    .expect("name")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        files.sort();
        assert_eq!(
            files,
            ["local-credential.json", "sessions.json", "users.json"]
        );
        let users = fs::read_to_string(folder.join("users.json")).expect("users");
        assert!(users.contains("\"password_hash\": \"$argon2id$v=19$m=19456,t=2,p=1$"));
    }

    #[tokio::test]
    async fn an_entry_others_can_open_is_refused_on_load() {
        let fixture = Fixture::with_administrator();
        let users = fixture.access_root().join("users.json");

        fs::set_permissions(&users, fs::Permissions::from_mode(0o644)).expect("mode");
        let loose_file = SignInManager::open(&fixture.site_root, fixture.clock(), timing(), None);
        fs::set_permissions(&users, fs::Permissions::from_mode(0o600)).expect("mode");
        fs::set_permissions(fixture.access_root(), fs::Permissions::from_mode(0o755))
            .expect("mode");
        let loose_folder = SignInManager::open(&fixture.site_root, fixture.clock(), timing(), None);

        assert!(matches!(
            loose_file.err(),
            Some(SignInOpenError::Store(AccessStoreError::NotOwnerOnly { path })) if path == users
        ));
        assert!(matches!(
            loose_folder.err(),
            Some(SignInOpenError::Store(AccessStoreError::NotOwnerOnly { path }))
                if path == fixture.access_root()
        ));
    }

    #[tokio::test]
    async fn a_wrong_username_and_a_wrong_password_get_the_same_refusal_after_one_hash_each() {
        let fixture = Fixture::with_administrator();
        let sign_in = fixture.manager();

        let wrong_user = sign_in
            .sign_in("nobody", password(PASSWORD), OWNER)
            .await
            .expect_err("unknown user");
        let after_wrong_user = sign_in.shared.passwords.runs();
        let wrong_password = sign_in
            .sign_in(USERNAME, password("not the password at all"), OWNER)
            .await
            .expect_err("wrong password");
        let after_wrong_password = sign_in.shared.passwords.runs();

        assert!(matches!(wrong_user, SignInError::WrongCredentials));
        assert!(matches!(wrong_password, SignInError::WrongCredentials));
        assert_eq!(wrong_user.to_string(), wrong_password.to_string());
        assert_eq!((after_wrong_user, after_wrong_password), (1, 2));
    }

    #[tokio::test]
    async fn a_session_stream_ends_at_its_renewed_idle_deadline() {
        let fixture = Fixture::with_administrator();
        let sign_in = fixture.manager();
        let session = fixture.signed_in(&sign_in).await;
        let caller = sign_in
            .authenticate(session.token.expose())
            .expect("caller");
        let mut ended = std::pin::pin!(caller.ended());
        let idle = timing().session_idle;
        let margin = Duration::from_secs(1);

        assert!(futures_util::poll!(&mut ended).is_pending());
        fixture.clock.advance(idle - margin);
        assert!(sign_in.authenticate(session.token.expose()).is_some());
        fixture.clock.advance(idle - margin);
        assert!(futures_util::poll!(&mut ended).is_pending());
        fixture.clock.advance(margin);
        assert!(futures_util::poll!(&mut ended).is_ready());
        assert!(sign_in.authenticate(session.token.expose()).is_none());
    }

    #[tokio::test]
    async fn a_session_ends_at_its_maximum_age_however_often_it_is_used() {
        let fixture = Fixture::with_administrator();
        let sign_in = fixture.manager();
        let session = fixture.signed_in(&sign_in).await;
        let caller = sign_in
            .authenticate(session.token.expose())
            .expect("caller");
        let mut ended = std::pin::pin!(caller.ended());
        let max_age = timing().session_max_age;
        let day = Duration::from_secs(24 * 60 * 60);

        let mut used_until = Duration::ZERO;
        while used_until + day < max_age {
            assert!(futures_util::poll!(&mut ended).is_pending());
            fixture.clock.advance(day);
            used_until += day;
            assert!(sign_in.authenticate(session.token.expose()).is_some());
        }
        fixture.clock.advance(max_age - used_until);

        assert!(futures_util::poll!(&mut ended).is_ready());
        assert!(sign_in.authenticate(session.token.expose()).is_none());
        assert_eq!(
            session.expires_at,
            UNIX_EPOCH + START + timing().session_idle
        );
    }

    #[tokio::test]
    async fn expired_sessions_are_reclaimed_without_reuse_and_active_sessions_remain() {
        let fixture = Fixture::with_administrator();
        let sign_in = fixture.manager();
        let half_idle = timing().session_idle / 2;
        fixture.signed_in(&sign_in).await;
        fixture.clock.advance(half_idle);

        for _ in 0..2 {
            let active = fixture.signed_in(&sign_in).await;
            let active_id = token::token_id(active.token.expose()).expect("active session id");
            let deadline = fixture.clock.now() + half_idle;
            tokio::time::timeout(Duration::from_secs(2), async {
                assert_eq!(fixture.clock.advance_to_next_wake().await, deadline);
                assert_eq!(fixture.clock.next_wake().await, deadline + half_idle);
            })
            .await
            .expect("maintenance wakes at each idle deadline");

            assert_eq!(sign_in.shared.lock_sessions().len(), 1);
            assert!(sign_in.shared.lock_sessions().contains_key(active_id));
            // A later write must keep the active session and discard the abandoned one.
            sign_in.persist().await.expect("sessions written");
            let stored = sign_in.shared.store.sessions().expect("stored sessions");
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].session_id, active_id);
        }
    }

    #[tokio::test]
    async fn a_session_survives_reopening_the_store_until_it_signs_out() {
        let fixture = Fixture::with_administrator();
        let sign_in = fixture.manager();
        let session = fixture.signed_in(&sign_in).await;
        drop(sign_in);

        let reopened = fixture.manager();
        let caller = reopened
            .authenticate(session.token.expose())
            .expect("kept session");
        let ended = tokio::spawn(caller.ended());
        reopened
            .sign_out(session.token.expose())
            .await
            .expect("signed out");
        let after_sign_out = reopened.authenticate(session.token.expose());
        let signed_out_again = reopened.sign_out(session.token.expose()).await;
        drop(reopened);

        assert!(matches!(
            caller.credential(),
            CallerCredential::Session { user_id, .. } if user_id == &fixture.user_id()
        ));
        tokio::time::timeout(Duration::from_secs(5), ended)
            .await
            .expect("signing out ends the session's streams")
            .expect("ended task");
        assert!(after_sign_out.is_none());
        assert!(matches!(signed_out_again, Err(SignOutError::NotSignedIn)));
        assert!(
            fixture
                .manager()
                .authenticate(session.token.expose())
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_damaged_store_fails_closed() {
        let fixture = Fixture::with_administrator();
        let sign_in = fixture.manager();
        fixture.signed_in(&sign_in).await;
        drop(sign_in);
        let sessions = fixture.access_root().join("sessions.json");
        fs::write(&sessions, b"{\"sessions\": [").expect("damage");

        let opened = SignInManager::open(&fixture.site_root, fixture.clock(), timing(), None);

        assert!(matches!(
            opened.err(),
            Some(SignInOpenError::Store(AccessStoreError::Damaged { path, .. })) if path == sessions
        ));
    }

    #[tokio::test]
    async fn resetting_the_password_ends_every_session() {
        let fixture = Fixture::with_administrator();
        let sign_in = fixture.manager();
        let first = fixture.signed_in(&sign_in).await;
        let second = fixture.signed_in(&sign_in).await;
        let user_id = fixture.user_id();
        drop(sign_in);

        StoppedSiteAccess::open(&fixture.site_root)
            .expect("stopped site")
            .set_administrator(USERNAME, &password("a brand new long password"))
            .expect("new password");
        let reopened = fixture.manager();

        assert!(reopened.authenticate(first.token.expose()).is_none());
        assert!(reopened.authenticate(second.token.expose()).is_none());
        assert!(matches!(
            reopened.sign_in(USERNAME, password(PASSWORD), OWNER).await,
            Err(SignInError::WrongCredentials)
        ));
        reopened
            .sign_in(USERNAME, password("a brand new long password"), OWNER)
            .await
            .expect("signed in with the new password");
        assert_eq!(
            fixture.user_id(),
            user_id,
            "the administrator keeps its identity"
        );
    }

    #[tokio::test]
    async fn while_one_address_fails_repeatedly_another_signs_in_promptly() {
        let fixture = Fixture::with_administrator();
        let sign_in = fixture.manager();
        for _ in 0..=timing().free_failures {
            assert!(matches!(
                sign_in
                    .sign_in(USERNAME, password("guessing a password"), STRANGER)
                    .await,
                Err(SignInError::WrongCredentials)
            ));
        }
        let hashes_before = sign_in.shared.passwords.runs();

        let stranger = futures_util::future::join_all(
            (0..20).map(|_| sign_in.sign_in(USERNAME, password("guessing a password"), STRANGER)),
        );
        let (stranger, owner) = tokio::join!(
            stranger,
            sign_in.sign_in(USERNAME, password(PASSWORD), OWNER)
        );

        assert!(owner.is_ok(), "the owner signs in at once: {owner:?}");
        assert!(
            stranger
                .iter()
                .all(|refused| matches!(refused, Err(SignInError::SlowDown { .. })))
        );
        assert_eq!(
            sign_in.shared.passwords.runs(),
            hashes_before + 1,
            "only the owner's password was checked"
        );
    }

    #[tokio::test]
    async fn the_local_credential_manages_the_site_until_its_file_is_removed() {
        let fixture = Fixture::new();
        let sign_in = fixture.manager();
        let address: SocketAddr = "192.0.2.10:50051".parse().expect("address");

        let file = sign_in
            .publish_local_credential(vec![address])
            .expect("local credential");
        let stored: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.access_root().join("local-credential.json")).expect("file"),
        )
        .expect("json");
        let credential = stored["credential"]
            .as_str()
            .expect("credential")
            .to_owned();
        let caller = sign_in.authenticate(&credential).expect("caller");
        let forged = sign_in.authenticate(&format!("{LOCAL_CREDENTIAL_ID}.forged"));
        let other_start = fixture.manager().authenticate(&credential);
        let ended = tokio::spawn(caller.ended());
        drop(file);

        assert_eq!(stored["addresses"], serde_json::json!(["192.0.2.10:50051"]));
        assert_eq!(caller.credential(), &CallerCredential::LocalCredential);
        assert!(forged.is_none());
        assert!(
            other_start.is_none(),
            "each start has its own local credential"
        );
        assert!(!fixture.access_root().join("local-credential.json").exists());
        tokio::time::timeout(Duration::from_secs(5), ended)
            .await
            .expect("removing the credential ends its streams")
            .expect("ended task");
    }

    #[tokio::test]
    async fn a_site_without_an_administrator_refuses_every_sign_in() {
        let fixture = Fixture::new();
        let sign_in = fixture.manager();

        let refused = sign_in.sign_in(USERNAME, password(PASSWORD), OWNER).await;

        assert!(!sign_in.has_administrator());
        assert!(matches!(refused, Err(SignInError::AdministratorMissing)));
    }

    /// Wall time the fixture clock starts at, past the Unix epoch.
    const START: Duration = Duration::from_secs(1_800_000_000);

    struct Fixture {
        _folder: tempfile::TempDir,
        site_root: PathBuf,
        clock: VirtualClock,
    }

    impl Fixture {
        fn new() -> Self {
            let folder = tempfile::tempdir().expect("folder");
            let site_root = folder.path().join("site");
            fs::create_dir(&site_root).expect("site folder");
            Self {
                _folder: folder,
                site_root,
                clock: VirtualClock::starting_at(UNIX_EPOCH + START),
            }
        }

        fn with_administrator() -> Self {
            let fixture = Self::new();
            StoppedSiteAccess::open(&fixture.site_root)
                .expect("stopped site")
                .set_administrator(USERNAME, &password(PASSWORD))
                .expect("administrator");
            fixture
        }

        fn manager(&self) -> SignInManager {
            SignInManager::open(&self.site_root, self.clock(), timing(), None).expect("sign-in")
        }

        async fn signed_in(&self, sign_in: &SignInManager) -> NewSession {
            sign_in
                .sign_in(USERNAME, password(PASSWORD), OWNER)
                .await
                .expect("signed in")
        }

        fn clock(&self) -> Arc<dyn Clock> {
            Arc::new(self.clock.clone())
        }

        fn access_root(&self) -> PathBuf {
            self.site_root.join(ACCESS_DIRECTORY)
        }

        fn user_id(&self) -> String {
            AccessStore::open(&self.site_root)
                .expect("store")
                .users()
                .expect("users")[0]
                .user_id
                .clone()
        }
    }

    fn timing() -> SignInTiming {
        Timing::test().sign_in
    }

    fn password(text: &str) -> SecretValue {
        SecretValue::new(text)
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }
}
