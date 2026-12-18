//! The identity and access manager's model shares: what it owns and the one decision it answers.
//!
//! It keeps the site's active shares in memory, synchronized with every accepted site change, and
//! answers which route a presented share token allows, so a revocation applies from the next
//! request. A share keeps request slots and remembers a bounded set of recently checked peers;
//! revoking it removes both from access decisions. The first use and acceptance are written to
//! the site off the request path. The last use and request count stay in memory.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, RwLock},
    time::SystemTime,
};

use dotcore_domain::{clock::Clock, timing::SharingTiming};
use dotcore_proto::{
    dotcore::access::v1::{CreateModelShareRequest, ModelShare, ModelShareUsage, ModelShareView},
    timestamp::timestamp_from,
};
use dotcore_site::repository::SiteRepository;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tracing::{debug, error, info, warn};

use super::{
    ShareString,
    address::ShareAddressSource,
    repository::{ModelShareError, ModelShareRepository, share_sequence},
};
use crate::access::token;

/// The identity and access manager's model shares, and the decision the share entry point
/// enforces.
///
/// Clones share one state. Decisions and reads come from memory; changes go through the site
/// store.
#[derive(Clone)]
pub(crate) struct ShareManager {
    shared: Arc<AccessShared>,
}

impl ShareManager {
    /// Builds the manager over the site's shares, following every accepted site change, reading
    /// share string addresses from `addresses`, timestamps from `clock` and each share's request
    /// slots from `timing`.
    pub(crate) fn new(
        site: SiteRepository,
        addresses: Arc<dyn ShareAddressSource>,
        clock: Arc<dyn Clock>,
        timing: SharingTiming,
    ) -> Result<Self, ModelShareError> {
        let repository = ModelShareRepository::new(site);
        let active = active_shares(&repository.shares()?, &BTreeMap::new(), timing);
        let shared = Arc::new(AccessShared {
            sharing: watch::channel(!active.is_empty()).0,
            active: RwLock::new(Arc::new(active)),
            repository,
            addresses,
            clock,
            timing,
            usage: Mutex::new(BTreeMap::new()),
        });

        let observed = Arc::downgrade(&shared);
        shared.repository.observe_changes(move |site| {
            if let Some(shared) = observed.upgrade() {
                let mut active = shared
                    .active
                    .write()
                    .unwrap_or_else(|value| value.into_inner());
                *active = Arc::new(active_shares(&site.model_shares, &active, shared.timing));
                let sharing = !active.is_empty();
                drop(active);
                shared
                    .sharing
                    .send_if_modified(|current| std::mem::replace(current, sharing) != sharing);
            }
        });
        Ok(Self { shared })
    }

    /// Whether the site has an active share now, following every change.
    pub(crate) fn sharing(&self) -> watch::Receiver<bool> {
        self.shared.sharing.subscribe()
    }

    /// The grant a share token presented by `peer` holds: none for an unknown, revoked or wrong
    /// token. A successful check remembers `peer` in the share's bounded cache.
    pub(crate) fn authorize(&self, presented: &str, peer: TunnelPeer) -> Option<ShareGrant> {
        let model_share_id = token::token_id(presented)?;
        let active = self.shared.active();
        let share = active.get(model_share_id)?;
        if !token::matches(presented, &share.token_sha256) {
            return None;
        }
        share.runtime.remember(peer);
        Some(ShareGrant {
            model_share_id: model_share_id.to_owned(),
            inference_route_id: share.inference_route_id.clone(),
            shared_name: share.shared_name.clone(),
            runtime: Arc::clone(&share.runtime),
        })
    }

    /// Whether an active share remembers this peer. This affects connection limits, not access.
    pub(crate) fn knows(&self, peer: TunnelPeer) -> bool {
        self.shared.active().values().any(|share| {
            share
                .runtime
                .peers
                .lock()
                .unwrap_or_else(|value| value.into_inner())
                .contains(&peer)
        })
    }

    /// Counts one chat request through `grant`'s share. Its first use is written to the site in
    /// the background, so the request never waits on storage.
    pub(crate) fn record_chat_request(&self, grant: &ShareGrant) {
        let used_at = self.shared.clock.wall_now();
        let first_use = {
            let mut usage = self
                .shared
                .usage
                .lock()
                .unwrap_or_else(|value| value.into_inner());
            let usage = usage.entry(grant.model_share_id.clone()).or_default();
            usage.last_used_at = Some(used_at);
            usage.request_count = usage.request_count.saturating_add(1);
            let first = usage.first_used_at.is_none();
            if first {
                usage.first_used_at = Some(used_at);
            }
            first
        };
        let recorded = self
            .shared
            .active()
            .get(&grant.model_share_id)
            .is_none_or(|share| share.first_use_recorded);
        if first_use && !recorded {
            let shared = Arc::clone(&self.shared);
            let model_share_id = grant.model_share_id.clone();
            tokio::task::spawn_blocking(move || {
                match shared.repository.record_first_use(&model_share_id, used_at) {
                    Ok(()) => debug!(
                        event_kind = "model_share_first_use_recorded",
                        model_share_id, "model share first use recorded",
                    ),
                    // A write failure after the site accepted the change leaves it held in
                    // memory, and the site writes it with its next successful write.
                    Err(error @ ModelShareError::Persistence(_)) => warn!(
                        event_kind = "model_share_first_use_unwritten",
                        model_share_id,
                        error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                        "model share first use is held in memory until the site can be written",
                    ),
                    Err(error) => {
                        warn!(
                            event_kind = "model_share_first_use_failed",
                            model_share_id,
                            error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                            "model share first use was not recorded; the next request tries again",
                        );
                        shared.forget_first_use(&model_share_id, used_at);
                    }
                }
            });
        }
    }

    /// Marks `grant`'s share as added by the receiving site, written to the site in the
    /// background. The first mark wins; later ones change nothing.
    pub(crate) fn record_acceptance(&self, grant: &ShareGrant) {
        let accepted_at = self.shared.clock.wall_now();
        let first = {
            let mut usage = self
                .shared
                .usage
                .lock()
                .unwrap_or_else(|value| value.into_inner());
            let usage = usage.entry(grant.model_share_id.clone()).or_default();
            let first = usage.accepted_at.is_none();
            if first {
                usage.accepted_at = Some(accepted_at);
            }
            first
        };
        let recorded = self
            .shared
            .active()
            .get(&grant.model_share_id)
            .is_none_or(|share| share.acceptance_recorded);
        if first && !recorded {
            let shared = Arc::clone(&self.shared);
            let model_share_id = grant.model_share_id.clone();
            tokio::task::spawn_blocking(move || {
                match shared
                    .repository
                    .record_acceptance(&model_share_id, accepted_at)
                {
                    Ok(()) => debug!(
                        event_kind = "model_share_acceptance_recorded",
                        model_share_id, "model share acceptance recorded",
                    ),
                    // The site holds the change in memory and writes it with its next
                    // successful write.
                    Err(error @ ModelShareError::Persistence(_)) => warn!(
                        event_kind = "model_share_acceptance_unwritten",
                        model_share_id,
                        error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                        "model share acceptance is held in memory until the site can be written",
                    ),
                    Err(error) => {
                        warn!(
                            event_kind = "model_share_acceptance_failed",
                            model_share_id,
                            error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                            "model share acceptance was not recorded; the next add tries again",
                        );
                        shared.forget_acceptance(&model_share_id, accepted_at);
                    }
                }
            });
        }
    }

    /// Lists every share with its usage, newest first.
    pub(crate) fn list(&self) -> Result<Vec<ModelShareView>, ModelShareError> {
        let mut shares = self.shared.repository.shares()?;
        shares.sort_by(|left, right| {
            let key = |share: &ModelShare| {
                (
                    share
                        .created_at
                        .as_ref()
                        .map(|created| (created.seconds, created.nanos)),
                    share_sequence(&share.model_share_id),
                )
            };
            key(right).cmp(&key(left))
        });
        Ok(shares
            .into_iter()
            .map(|share| self.shared.view(share))
            .collect())
    }

    /// Creates an active share and returns it with its share string, which is never kept.
    pub(crate) async fn create(
        &self,
        request: CreateModelShareRequest,
    ) -> Result<(ModelShareView, String), ModelShareError> {
        // Read before accepting, so a site that can't be reached never gets a share.
        let address = self
            .shared
            .addresses
            .address()
            .await
            .map_err(ModelShareError::AddressUnavailable)
            .inspect_err(|error| log_mutation_error("create", error))?;
        let created = self
            .shared
            .repository
            .create(
                &request.inference_route_id,
                &request.shared_name,
                &request.shared_with,
                self.shared.clock.wall_now(),
            )
            .inspect_err(|error| log_mutation_error("create", error))?;
        info!(
            event_kind = "model_share_mutation_accepted",
            operation = "create",
            model_share_id = %created.share.model_share_id,
            inference_route_id = %created.share.inference_route_id,
            "model share mutation accepted",
        );
        let share_string = ShareString {
            address,
            token: created.token.into_secret(),
            shared_name: created.share.shared_name.clone(),
            shared_by: created.site_id,
        };
        Ok((
            self.shared.view(created.share),
            share_string.encode().expose().to_owned(),
        ))
    }

    /// Revokes one share; revoking a revoked share changes nothing.
    pub(crate) fn revoke(&self, model_share_id: &str) -> Result<ModelShareView, ModelShareError> {
        let share = self
            .shared
            .repository
            .revoke(model_share_id, self.shared.clock.wall_now())
            .inspect_err(|error| log_mutation_error("revoke", error))?;
        info!(
            event_kind = "model_share_mutation_accepted",
            operation = "revoke",
            model_share_id,
            "model share mutation accepted",
        );
        Ok(self.shared.view(share))
    }
}

/// What a share token allows: one route, called by the share's shared name, within the share's
/// request slots.
#[derive(Clone, Debug)]
pub(crate) struct ShareGrant {
    model_share_id: String,
    inference_route_id: String,
    shared_name: String,
    runtime: Arc<ShareRuntime>,
}

impl ShareGrant {
    /// The route a request naming `requested_model` may reach: the shared route when it names the
    /// shared name, none otherwise.
    pub(crate) fn route_for(&self, requested_model: &str) -> Option<&str> {
        (requested_model == self.shared_name).then_some(self.inference_route_id.as_str())
    }

    /// The share the token belongs to.
    pub(crate) fn model_share_id(&self) -> &str {
        &self.model_share_id
    }

    /// The shared route's identity.
    pub(crate) fn inference_route_id(&self) -> &str {
        &self.inference_route_id
    }

    /// The name the receiving site calls the shared route by.
    pub(crate) fn shared_name(&self) -> &str {
        &self.shared_name
    }

    /// Takes one of the share's chat slots until the permit drops, or none while all are in use.
    pub(crate) fn take_chat_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.runtime.chat).try_acquire_owned().ok()
    }

    /// Takes one of the share's model listing slots until the permit drops, or none while all are
    /// in use.
    pub(crate) fn take_listing_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.runtime.listings).try_acquire_owned().ok()
    }
}

/// The public tunnel key a connecting site authenticated with. It tells one site's connections
/// apart from another's, never what the site may reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TunnelPeer(pub(crate) [u8; 32]);

/// State the manager's decisions, reads and changes share.
struct AccessShared {
    repository: ModelShareRepository,
    addresses: Arc<dyn ShareAddressSource>,
    clock: Arc<dyn Clock>,
    timing: SharingTiming,

    /// The site's active shares by identity, replaced whole on every accepted site change.
    active: RwLock<Arc<BTreeMap<String, ActiveShare>>>,

    /// Usage since the manager started, by share identity.
    usage: Mutex<BTreeMap<String, Usage>>,

    /// Whether any share is active, published when it changes.
    sharing: watch::Sender<bool>,
}

impl AccessShared {
    fn active(&self) -> Arc<BTreeMap<String, ActiveShare>> {
        Arc::clone(
            &self
                .active
                .read()
                .unwrap_or_else(|value| value.into_inner()),
        )
    }

    /// Forgets the in-memory first use of a share when it is still `used_at`, so the next request
    /// writes it again.
    fn forget_first_use(&self, model_share_id: &str, used_at: SystemTime) {
        if let Some(usage) = self
            .usage
            .lock()
            .unwrap_or_else(|value| value.into_inner())
            .get_mut(model_share_id)
            .filter(|usage| usage.first_used_at == Some(used_at))
        {
            usage.first_used_at = None;
        }
    }

    /// Forgets the in-memory acceptance of a share when it is still `accepted_at`, so the next
    /// add writes it again.
    fn forget_acceptance(&self, model_share_id: &str, accepted_at: SystemTime) {
        if let Some(usage) = self
            .usage
            .lock()
            .unwrap_or_else(|value| value.into_inner())
            .get_mut(model_share_id)
            .filter(|usage| usage.accepted_at == Some(accepted_at))
        {
            usage.accepted_at = None;
        }
    }

    /// Projects one share for management reads, without its token hash.
    fn view(&self, mut share: ModelShare) -> ModelShareView {
        share.token_sha256.clear();
        let usage = self
            .usage
            .lock()
            .unwrap_or_else(|value| value.into_inner())
            .get(&share.model_share_id)
            .cloned()
            .unwrap_or_default();
        // The first use shows at once, before its background write lands.
        if share.first_used_at.is_none() {
            share.first_used_at = usage.first_used_at.map(timestamp_from);
        }
        if share.accepted_at.is_none() {
            share.accepted_at = usage.accepted_at.map(timestamp_from);
        }
        ModelShareView {
            share: Some(share),
            usage: Some(ModelShareUsage {
                last_used_at: usage.last_used_at.map(timestamp_from),
                request_count: usage.request_count,
            }),
        }
    }
}

/// What the decision needs of one active share.
struct ActiveShare {
    inference_route_id: String,
    shared_name: String,
    token_sha256: String,

    /// Whether the site already holds the share's first use.
    first_use_recorded: bool,

    /// Whether the site already holds the share's acceptance.
    acceptance_recorded: bool,

    /// Kept across site changes while the share stays active.
    runtime: Arc<ShareRuntime>,
}

/// One active share's request slots and bounded cache of recently checked peers.
#[derive(Debug)]
struct ShareRuntime {
    chat: Arc<Semaphore>,
    listings: Arc<Semaphore>,
    peers: Mutex<VecDeque<TunnelPeer>>,
    peer_limit: usize,
}

impl ShareRuntime {
    fn new(timing: SharingTiming) -> Self {
        Self {
            chat: Arc::new(Semaphore::new(timing.chat_requests_per_share)),
            listings: Arc::new(Semaphore::new(timing.listings_per_share)),
            peers: Mutex::default(),
            peer_limit: timing.remembered_peers_per_share,
        }
    }

    fn remember(&self, peer: TunnelPeer) {
        let mut peers = self.peers.lock().unwrap_or_else(|value| value.into_inner());
        peers.retain(|&known| known != peer);
        peers.push_front(peer);
        peers.truncate(self.peer_limit);
    }
}

/// One share's usage since the manager started.
#[derive(Clone, Default)]
struct Usage {
    first_used_at: Option<SystemTime>,
    accepted_at: Option<SystemTime>,
    last_used_at: Option<SystemTime>,
    request_count: u64,
}

/// The active shares among `shares`; one still active in `previous` keeps its slots and known
/// sites, and a new one starts with free slots within `timing`.
fn active_shares(
    shares: &[ModelShare],
    previous: &BTreeMap<String, ActiveShare>,
    timing: SharingTiming,
) -> BTreeMap<String, ActiveShare> {
    shares
        .iter()
        .filter(|share| share.revoked_at.is_none())
        .map(|share| {
            let runtime = previous.get(&share.model_share_id).map_or_else(
                || Arc::new(ShareRuntime::new(timing)),
                |active| Arc::clone(&active.runtime),
            );
            (
                share.model_share_id.clone(),
                ActiveShare {
                    inference_route_id: share.inference_route_id.clone(),
                    shared_name: share.shared_name.clone(),
                    token_sha256: share.token_sha256.clone(),
                    first_use_recorded: share.first_used_at.is_some(),
                    acceptance_recorded: share.accepted_at.is_some(),
                    runtime,
                },
            )
        })
        .collect()
}

fn log_mutation_error(operation: &'static str, error: &ModelShareError) {
    match error {
        ModelShareError::AddressUnavailable(_)
        | ModelShareError::Randomness(_)
        | ModelShareError::Persistence(_)
        | ModelShareError::Unavailable
        | ModelShareError::Repository(_) => error!(
            event_kind = "model_share_mutation_failed",
            operation,
            error = %dotcore_domain::diagnostic::diagnostic_chain(error),
            "model share mutation failed",
        ),
        _ => warn!(
            event_kind = "model_share_mutation_rejected",
            operation,
            reason = %error,
            "model share mutation rejected",
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use dotcore_domain::{
        clock::VirtualClock,
        test_support::tracing::{Record, capture_records_async},
        timing::Timing,
    };
    use dotcore_proto::{
        dotcore::{
            access::v1::CreateModelShareRequest,
            inference::v1::{FallbackGroup, FallbackGroupSelection, InferenceRoute},
        },
        google::protobuf::Timestamp,
    };

    use super::*;
    use crate::access::share::address::{FixedShareAddress, UnavailableShareAddress};

    const ADDRESS: &str = "tailcat-address-fixture";

    /// The receiving site most tests authorize from.
    const PEER: TunnelPeer = TunnelPeer([1; 32]);

    #[tokio::test]
    async fn create_returns_a_share_string_that_decodes_to_a_working_grant() {
        let fixture = Fixture::new();
        let access = fixture.access();

        let (view, share_string) = access
            .create(request("route-1", "", "A friend"))
            .await
            .expect("created share");
        let decoded = ShareString::parse(&share_string).expect("share string decodes");
        let stored = fixture.site.snapshot().expect("site").model_shares;

        assert_eq!(decoded.address.expose(), ADDRESS);
        assert_eq!(decoded.shared_name, "chat");
        assert_eq!(decoded.shared_by, "site-one");
        let grant = access
            .authorize(decoded.token.expose(), PEER)
            .expect("the token is granted");
        assert_eq!(grant.route_for("chat"), Some("route-1"));
        assert_eq!(
            view,
            ModelShareView {
                share: Some(ModelShare {
                    model_share_id: "share-1".to_owned(),
                    inference_route_id: "route-1".to_owned(),
                    shared_name: "chat".to_owned(),
                    shared_with: "A friend".to_owned(),
                    token_sha256: String::new(),
                    created_at: Some(at(1_000)),
                    first_used_at: None,
                    revoked_at: None,
                    accepted_at: None,
                }),
                usage: Some(ModelShareUsage::default()),
            }
        );
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].token_sha256.len(), 64);
        assert!(!share_string.contains(&stored[0].token_sha256));
        assert_eq!(access.list().expect("listed"), [view]);
    }

    #[tokio::test]
    async fn the_decision_allows_only_an_active_token_and_only_its_own_route() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let chat = fixture.create(&access, "route-1", "chat").await;
        let code = fixture.create(&access, "route-2", "code").await;
        let mut tampered = chat.token.expose().to_owned();
        tampered.replace_range(tampered.len() - 1.., "!");

        let chat_grant = access
            .authorize(chat.token.expose(), PEER)
            .expect("chat grant");
        let code_grant = access
            .authorize(code.token.expose(), PEER)
            .expect("code grant");

        assert_eq!(chat_grant.route_for("chat"), Some("route-1"));
        assert_eq!(chat_grant.route_for("code"), None);
        assert_eq!(chat_grant.route_for("route-2"), None);
        assert_eq!(code_grant.route_for("code"), Some("route-2"));
        assert!(access.authorize(&tampered, PEER).is_none());
        assert!(access.authorize("share-9.unknown", PEER).is_none());
        assert!(access.authorize("no-share-id", PEER).is_none());
        assert!(access.authorize("", PEER).is_none());

        let revoked = access.revoke("share-1").expect("revoked");
        let again = access.revoke("share-1").expect("revoked again");

        assert!(access.authorize(chat.token.expose(), PEER).is_none());
        assert_eq!(
            access
                .authorize(code.token.expose(), PEER)
                .as_ref()
                .map(ShareGrant::model_share_id),
            Some(code_grant.model_share_id()),
            "other shares stay active"
        );
        assert_eq!(
            revoked.share.as_ref().and_then(|share| share.revoked_at),
            Some(at(1_000))
        );
        assert_eq!(again, revoked);
    }

    #[tokio::test]
    async fn a_share_keeps_its_slots_and_known_sites_until_it_is_revoked() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let chat = fixture.create(&access, "route-1", "chat").await;
        let code = fixture.create(&access, "route-2", "code").await;
        let other = TunnelPeer([2; 32]);
        let limit = Timing::test().sharing.chat_requests_per_share;

        let known_before = (access.knows(PEER), access.knows(other));
        let grant = access.authorize(chat.token.expose(), PEER).expect("grant");
        let held = (0..limit)
            .map(|_| grant.take_chat_slot().expect("free chat slot"))
            .collect::<Vec<_>>();
        // Another share's change replaces the active shares; this one keeps its state.
        access.revoke("share-2").expect("other share revoked");
        let after_change = access.authorize(chat.token.expose(), other).expect("grant");
        let state_after_change = (
            access.knows(PEER),
            after_change.take_chat_slot().is_some(),
            after_change.take_listing_slot().is_some(),
        );
        let slots = Arc::downgrade(&grant.runtime);
        access.revoke("share-1").expect("revoked");
        drop((grant, after_change, held));

        assert_eq!(known_before, (false, false));
        assert_eq!(state_after_change, (true, false, true));
        assert!(access.authorize(code.token.expose(), PEER).is_none());
        assert_eq!((access.knows(PEER), access.knows(other)), (false, false));
        assert!(
            slots.upgrade().is_none(),
            "revoking drops the share's slots"
        );
    }

    #[tokio::test]
    async fn peer_memory_is_bounded_and_never_replaces_token_checks() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let share = fixture.create(&access, "route-1", "chat").await;
        let token = share.token.expose();
        let limit = u8::try_from(Timing::test().sharing.remembered_peers_per_share)
            .expect("small peer memory");
        let peers: Vec<_> = (0..=limit).map(|key| TunnelPeer([key; 32])).collect();
        let (new, initial) = peers.split_last().expect("peers");
        let [recent, evicted, ..] = initial else {
            panic!("at least two peer places");
        };
        for &peer in initial {
            assert!(access.authorize(token, peer).is_some());
        }
        assert!(access.authorize(token, *recent).is_some());
        assert!(access.authorize("share-1.invalid", *evicted).is_none());

        assert!(access.authorize(token, *new).is_some());
        assert_eq!(
            peers
                .iter()
                .copied()
                .filter(|&peer| !access.knows(peer))
                .collect::<Vec<_>>(),
            [*evicted],
        );
        assert!(access.authorize("share-1.invalid", *evicted).is_none());
        assert!(access.authorize(token, *evicted).is_some());
        assert!(access.knows(*evicted));
        assert_eq!(
            peers
                .iter()
                .copied()
                .filter(|&peer| access.knows(peer))
                .count(),
            usize::from(limit)
        );

        let restarted = fixture.restarted();
        assert!(peers.iter().all(|&peer| !restarted.knows(peer)));
        assert!(restarted.authorize("share-1.invalid", *evicted).is_none());
        assert!(restarted.authorize(token, *evicted).is_some());
        assert!(restarted.knows(*evicted));
        assert!(restarted.authorize("share-1.invalid", *evicted).is_none());
    }

    #[tokio::test]
    async fn sharing_follows_whether_any_share_is_active() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let sharing = access.sharing();
        assert!(!*sharing.borrow());

        fixture.create(&access, "route-1", "chat").await;
        fixture.create(&access, "route-2", "code").await;
        let after_create = *sharing.borrow();
        access.revoke("share-1").expect("revoked");
        let after_first_revoke = *sharing.borrow();
        let restarted = fixture.restarted().sharing();
        access.revoke("share-2").expect("revoked");

        assert!(after_create);
        assert!(after_first_revoke, "one share is still active");
        assert!(*restarted.borrow(), "a restart starts sharing at once");
        assert!(!*sharing.borrow());
    }

    #[tokio::test]
    async fn create_refuses_a_missing_route_an_upstream_member_and_invalid_names() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let before = fixture.site.snapshot().expect("site");

        let refusals = [
            request("route-9", "", "A friend"),
            request("route-3", "", "A friend"),
            request("route-1", "Not A Name", "A friend"),
            request("route-1", "", " "),
        ];
        let mut messages = Vec::new();
        for refusal in refusals {
            messages.push(
                access
                    .create(refusal)
                    .await
                    .expect_err("refused share")
                    .to_string(),
            );
        }

        assert_eq!(
            messages,
            [
                "inference route \"route-9\" does not exist; share an existing route",
                "inference route \"route-3\" has upstream model deployment \"upstream-1\"; only \
                 routes whose models all run on this site's machines can be shared",
                "the shared name must match [a-z][a-z0-9.-]{0,62}",
                "who the share is for must be 1 to 128 characters with no control characters",
            ]
        );
        assert_eq!(fixture.site.snapshot().expect("site"), before);
    }

    #[tokio::test]
    async fn a_site_without_a_tailcat_address_creates_no_share() {
        let fixture = Fixture::new();
        let access = ShareManager::new(
            fixture.site.clone(),
            Arc::new(UnavailableShareAddress),
            Arc::new(fixture.clock.clone()),
            Timing::test().sharing,
        )
        .expect("access manager");

        let error = access
            .create(request("route-1", "", "A friend"))
            .await
            .expect_err("no address");

        assert!(matches!(error, ModelShareError::AddressUnavailable(_)));
        assert!(
            fixture
                .site
                .snapshot()
                .expect("site")
                .model_shares
                .is_empty()
        );
    }

    #[tokio::test]
    async fn usage_counts_chat_requests_and_writes_the_first_use_once() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let created = fixture.create(&access, "route-1", "chat").await;
        let grant = access
            .authorize(created.token.expose(), PEER)
            .expect("grant");
        let (written, mut first_use_written) = tokio::sync::watch::channel(());
        fixture
            .site
            .register_change_observer(Arc::new(move |_| written.send_replace(())));

        access.record_chat_request(&grant);
        fixture.clock.advance(Duration::from_secs(5));
        access.record_chat_request(&grant);
        tokio::time::timeout(Duration::from_secs(10), first_use_written.changed())
            .await
            .expect("first use written within the progress deadline")
            .expect("site observer");
        let view = access.list().expect("listed").remove(0);
        let stored = fixture.site.snapshot().expect("site").model_shares[0].clone();
        let restarted = fixture.restarted().list().expect("listed").remove(0);

        assert_eq!(stored.first_used_at, Some(at(1_000)));
        assert_eq!(
            view.share.and_then(|share| share.first_used_at),
            Some(at(1_000))
        );
        assert_eq!(
            view.usage,
            Some(ModelShareUsage {
                last_used_at: Some(at(1_005)),
                request_count: 2,
            })
        );
        assert_eq!(
            restarted.share.and_then(|share| share.first_used_at),
            Some(at(1_000))
        );
        assert_eq!(restarted.usage, Some(ModelShareUsage::default()));
        assert!(
            !first_use_written.has_changed().expect("site observer"),
            "the first use is written once"
        );
    }

    #[tokio::test]
    async fn the_first_acceptance_is_written_once_and_survives_a_restart() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let created = fixture.create(&access, "route-1", "chat").await;
        let grant = access
            .authorize(created.token.expose(), PEER)
            .expect("grant");
        let (written, mut acceptance_written) = tokio::sync::watch::channel(());
        fixture
            .site
            .register_change_observer(Arc::new(move |_| written.send_replace(())));
        let before = access.list().expect("listed").remove(0);

        access.record_acceptance(&grant);
        fixture.clock.advance(Duration::from_secs(5));
        access.record_acceptance(&grant);
        tokio::time::timeout(Duration::from_secs(10), acceptance_written.changed())
            .await
            .expect("acceptance written within the progress deadline")
            .expect("site observer");
        let view = access.list().expect("listed").remove(0);
        let restarted = fixture.restarted().list().expect("listed").remove(0);

        assert_eq!(
            before
                .share
                .map(|share| (share.accepted_at, share.first_used_at)),
            Some((None, None))
        );
        for shown in [view, restarted] {
            assert_eq!(
                shown
                    .share
                    .map(|share| (share.accepted_at, share.first_used_at)),
                Some((Some(at(1_000)), None))
            );
        }
        assert!(
            !acceptance_written.has_changed().expect("site observer"),
            "the acceptance is written once"
        );
    }

    #[tokio::test]
    async fn every_share_view_leaves_out_the_token_hash() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let (created, _) = access
            .create(request("route-1", "", "A friend"))
            .await
            .expect("created share");
        let model_share_id = created
            .share
            .as_ref()
            .expect("created share")
            .model_share_id
            .clone();

        let revoked = access.revoke(&model_share_id).expect("revoked");
        let listed = access.list().expect("listed");
        let stored = fixture.site.snapshot().expect("site").model_shares;

        assert_eq!(stored[0].token_sha256.len(), 64);
        let hashes: Vec<_> = [&created, &revoked]
            .into_iter()
            .chain(&listed)
            .map(|view| view.share.as_ref().expect("share").token_sha256.as_str())
            .collect();
        assert_eq!(hashes, ["", "", ""]);
    }

    #[tokio::test]
    async fn a_failed_first_use_write_forgets_only_the_first_use_it_wrote() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let created = fixture.create(&access, "route-1", "chat").await;
        let grant = access
            .authorize(created.token.expose(), PEER)
            .expect("grant");
        access.record_chat_request(&grant);
        let first_used_at =
            || access.shared.usage.lock().expect("usage")[&grant.model_share_id].first_used_at;
        let before = first_used_at();

        // A write that failed for another first use leaves this one in place.
        access
            .shared
            .forget_first_use(&grant.model_share_id, UNIX_EPOCH);
        let kept = first_used_at();
        access.shared.forget_first_use(
            &grant.model_share_id,
            UNIX_EPOCH + Duration::from_secs(1_000),
        );
        let forgotten = first_used_at();

        assert_eq!(before, Some(UNIX_EPOCH + Duration::from_secs(1_000)));
        assert_eq!(kept, before);
        assert_eq!(forgotten, None);
    }

    #[tokio::test]
    async fn a_first_use_the_site_accepted_but_could_not_write_stays_shown() {
        let fixture = Fixture::new();
        let access = fixture.access();
        let created = fixture.create(&access, "route-1", "chat").await;
        let grant = access
            .authorize(created.token.expose(), PEER)
            .expect("grant");
        let directory = fixture.path.parent().expect("site folder");
        let writable = std::fs::metadata(directory).expect("folder").permissions();
        let mut read_only = writable.clone();
        std::os::unix::fs::PermissionsExt::set_mode(&mut read_only, 0o500);
        std::fs::set_permissions(directory, read_only).expect("read-only site folder");

        access.record_chat_request(&grant);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !fixture.site.is_dirty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the failed write leaves the site dirty");
        std::fs::set_permissions(directory, writable).expect("writable site folder");
        let view = access.list().expect("listed").remove(0);

        assert_eq!(
            view.share.and_then(|share| share.first_used_at),
            Some(at(1_000))
        );
    }

    #[tokio::test]
    async fn logs_never_carry_the_token_or_the_share_string() {
        let fixture = Fixture::new();
        let access = fixture.access();

        let ((share_string, token), records, output) = capture_records_async(|| async {
            let (_, share_string) = access
                .create(request("route-1", "", "A friend"))
                .await
                .expect("created share");
            let token = ShareString::parse(&share_string).expect("decodes").token;
            let grant = access.authorize(token.expose(), PEER).expect("grant");
            access.record_chat_request(&grant);
            access.revoke("share-1").expect("revoked");
            let _ = access.create(request("route-3", "", "A friend")).await;
            (share_string, token)
        })
        .await;

        let secret = token.expose().split_once('.').expect("token").1;
        let fields = records
            .iter()
            .filter_map(|record| match record {
                Record::Event { fields, .. } => Some(fields.values().cloned().collect::<String>()),
                _ => None,
            })
            .collect::<String>();
        assert!(fields.contains("share-1"), "{fields}");
        for text in [&fields, &output] {
            assert!(!text.contains(secret));
            assert!(!text.contains(&share_string));
            assert!(!text.contains(ADDRESS));
        }
    }

    /// A site with two local single-member routes and one route with an upstream member.
    struct Fixture {
        clock: VirtualClock,
        site: SiteRepository,
        path: std::path::PathBuf,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let mut site = crate::test_support::routed_site(&["model-a", "model-b"]);
            site.model_deployments
                .push(dotcore_site::test_support::upstream_model_deployment(
                    "upstream-1",
                ));
            site.inference_routes = vec![
                route("route-1", "chat", &[&["model-a"]]),
                route("route-2", "code", &[&["model-b"]]),
                route("route-3", "mixed", &[&["model-a"], &["upstream-1"]]),
            ];
            let directory = dotcore_domain::test_support::canonical_tempdir().expect("directory");
            let path = directory.path().join("site.yaml");
            std::fs::write(&path, dotcore_proto::yaml::to_string(&site).expect("YAML"))
                .expect("site fixture");
            // The upstream deployment's API key makes the site file credential-bearing.
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
                .expect("owner-only site fixture");
            Self {
                clock: VirtualClock::starting_at(UNIX_EPOCH + Duration::from_secs(1_000)),
                site: load(&path),
                path,
                _directory: directory,
            }
        }

        /// An access manager over this site.
        fn access(&self) -> ShareManager {
            self.access_over(self.site.clone())
        }

        /// An access manager over this site as written, as after a restart.
        fn restarted(&self) -> ShareManager {
            self.access_over(load(&self.path))
        }

        fn access_over(&self, site: SiteRepository) -> ShareManager {
            ShareManager::new(
                site,
                Arc::new(FixedShareAddress(ADDRESS)),
                Arc::new(self.clock.clone()),
                Timing::test().sharing,
            )
            .expect("access manager")
        }

        async fn create(&self, access: &ShareManager, route: &str, name: &str) -> ShareString {
            let (_, share_string) = access
                .create(request(route, name, "A friend"))
                .await
                .expect("created share");
            ShareString::parse(&share_string).expect("share string decodes")
        }
    }

    fn load(path: &std::path::Path) -> SiteRepository {
        SiteRepository::load(path, crate::test_support::site_declaration_rules())
            .expect("site repository")
    }

    fn route(id: &str, name: &str, groups: &[&[&str]]) -> InferenceRoute {
        InferenceRoute {
            inference_route_id: id.to_owned(),
            name: name.to_owned(),
            enabled: true,
            fallback_groups: groups
                .iter()
                .map(|members| FallbackGroup {
                    selection: FallbackGroupSelection::Single as i32,
                    model_deployment_ids: members.iter().map(|id| (*id).to_owned()).collect(),
                })
                .collect(),
            generation: 1,
            ..Default::default()
        }
    }

    fn request(route: &str, shared_name: &str, shared_with: &str) -> CreateModelShareRequest {
        CreateModelShareRequest {
            inference_route_id: route.to_owned(),
            shared_name: shared_name.to_owned(),
            shared_with: shared_with.to_owned(),
        }
    }

    fn at(seconds: i64) -> Timestamp {
        Timestamp { seconds, nanos: 0 }
    }
}
