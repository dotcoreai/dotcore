//! The identity and access manager's model shares: what it owns and the one decision it answers.
//!
//! It keeps the site's active shares in memory, synchronized with every accepted site change, and
//! answers which route a presented share token allows, so a revocation applies from the next
//! request. It also keeps each share's usage: the first use is written to the site once, off the
//! request path, while the last use and the request count stay in memory.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, RwLock},
    time::SystemTime,
};

use dotcore_domain::clock::Clock;
use dotcore_proto::{
    dotcore::access::v1::{CreateModelShareRequest, ModelShare, ModelShareUsage, ModelShareView},
    timestamp::timestamp_from,
};
use dotcore_site::repository::SiteRepository;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use super::{
    ShareString,
    address::ShareAddressSource,
    repository::{ModelShareError, ModelShareRepository},
    token,
};

/// The identity and access manager, as owner of model shares and of the decision the share entry
/// point enforces.
///
/// Clones share one state. Decisions and reads come from memory; changes go through the site
/// store.
#[derive(Clone)]
pub(crate) struct AccessManager {
    shared: Arc<AccessShared>,
}

impl AccessManager {
    /// Builds the manager over the site's shares, following every accepted site change, reading
    /// share string addresses from `addresses` and timestamps from `clock`.
    pub(crate) fn new(
        site: SiteRepository,
        addresses: Arc<dyn ShareAddressSource>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelShareError> {
        let repository = ModelShareRepository::new(site);
        let active = active_shares(&repository.shares()?);
        let shared = Arc::new(AccessShared {
            sharing: watch::channel(!active.is_empty()).0,
            active: RwLock::new(Arc::new(active)),
            repository,
            addresses,
            clock,
            usage: Mutex::new(BTreeMap::new()),
        });

        let observed = Arc::downgrade(&shared);
        shared.repository.observe_changes(move |site| {
            if let Some(shared) = observed.upgrade() {
                let active = active_shares(&site.model_shares);
                let sharing = !active.is_empty();
                *shared
                    .active
                    .write()
                    .unwrap_or_else(|value| value.into_inner()) = Arc::new(active);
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

    /// The grant a presented share token holds: none for an unknown, revoked or wrong token.
    pub(crate) fn authorize(&self, presented: &str) -> Option<ShareGrant> {
        let model_share_id = token::share_id(presented)?;
        let active = self.shared.active();
        let share = active.get(model_share_id)?;
        token::matches(presented, &share.token_sha256).then(|| ShareGrant {
            model_share_id: model_share_id.to_owned(),
            inference_route_id: share.inference_route_id.clone(),
            shared_name: share.shared_name.clone(),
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
            usage.first_used_at.is_none() && {
                usage.first_used_at = Some(used_at);
                true
            }
        };
        let recorded = self
            .shared
            .active()
            .get(&grant.model_share_id)
            .is_none_or(|share| share.first_use_recorded);
        if first_use && !recorded {
            let repository = self.shared.repository.clone();
            let model_share_id = grant.model_share_id.clone();
            tokio::task::spawn_blocking(move || {
                match repository.record_first_use(&model_share_id, used_at) {
                    Ok(()) => debug!(
                        event_kind = "model_share_first_use_recorded",
                        model_share_id, "model share first use recorded",
                    ),
                    Err(error) => warn!(
                        event_kind = "model_share_first_use_failed",
                        model_share_id,
                        error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                        "model share first use could not be recorded",
                    ),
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
                    share_sequence(share),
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

/// What a share token allows: one route, called by the share's shared name.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShareGrant {
    model_share_id: String,
    inference_route_id: String,
    shared_name: String,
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
}

/// State the manager's decisions, reads and changes share.
struct AccessShared {
    repository: ModelShareRepository,
    addresses: Arc<dyn ShareAddressSource>,
    clock: Arc<dyn Clock>,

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
}

/// One share's usage since the manager started.
#[derive(Clone, Default)]
struct Usage {
    first_used_at: Option<SystemTime>,
    last_used_at: Option<SystemTime>,
    request_count: u64,
}

fn active_shares(shares: &[ModelShare]) -> BTreeMap<String, ActiveShare> {
    shares
        .iter()
        .filter(|share| share.revoked_at.is_none())
        .map(|share| {
            (
                share.model_share_id.clone(),
                ActiveShare {
                    inference_route_id: share.inference_route_id.clone(),
                    shared_name: share.shared_name.clone(),
                    token_sha256: share.token_sha256.clone(),
                    first_use_recorded: share.first_used_at.is_some(),
                },
            )
        })
        .collect()
}

/// The number in a `share-<n>` identity, so `share-10` sorts after `share-9`.
fn share_sequence(share: &ModelShare) -> Option<u64> {
    share.model_share_id.strip_prefix("share-")?.parse().ok()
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
    };
    use dotcore_proto::{
        dotcore::{
            access::v1::CreateModelShareRequest,
            inference::v1::{FallbackGroup, FallbackGroupSelection, InferenceRoute},
        },
        google::protobuf::Timestamp,
    };

    use super::*;
    use crate::access::address::{FixedShareAddress, UnavailableShareAddress};

    const ADDRESS: &str = "tailcat-address-fixture";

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
            .authorize(decoded.token.expose())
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

        let chat_grant = access.authorize(chat.token.expose()).expect("chat grant");
        let code_grant = access.authorize(code.token.expose()).expect("code grant");

        assert_eq!(chat_grant.route_for("chat"), Some("route-1"));
        assert_eq!(chat_grant.route_for("code"), None);
        assert_eq!(chat_grant.route_for("route-2"), None);
        assert_eq!(code_grant.route_for("code"), Some("route-2"));
        assert_eq!(access.authorize(&tampered), None);
        assert_eq!(access.authorize("share-9.unknown"), None);
        assert_eq!(access.authorize("no-share-id"), None);
        assert_eq!(access.authorize(""), None);

        let revoked = access.revoke("share-1").expect("revoked");
        let again = access.revoke("share-1").expect("revoked again");

        assert_eq!(access.authorize(chat.token.expose()), None);
        assert_eq!(
            access.authorize(code.token.expose()),
            Some(code_grant),
            "other shares stay active"
        );
        assert_eq!(
            revoked.share.as_ref().and_then(|share| share.revoked_at),
            Some(at(1_000))
        );
        assert_eq!(again, revoked);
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
        let access = AccessManager::new(
            fixture.site.clone(),
            Arc::new(UnavailableShareAddress),
            Arc::new(fixture.clock.clone()),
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
        let grant = access.authorize(created.token.expose()).expect("grant");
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
    async fn logs_never_carry_the_token_or_the_share_string() {
        let fixture = Fixture::new();
        let access = fixture.access();

        let ((share_string, token), records, output) = capture_records_async(|| async {
            let (_, share_string) = access
                .create(request("route-1", "", "A friend"))
                .await
                .expect("created share");
            let token = ShareString::parse(&share_string).expect("decodes").token;
            let grant = access.authorize(token.expose()).expect("grant");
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
        fn access(&self) -> AccessManager {
            self.access_over(self.site.clone())
        }

        /// An access manager over this site as written, as after a restart.
        fn restarted(&self) -> AccessManager {
            self.access_over(load(&self.path))
        }

        fn access_over(&self, site: SiteRepository) -> AccessManager {
            AccessManager::new(
                site,
                Arc::new(FixedShareAddress(ADDRESS)),
                Arc::new(self.clock.clone()),
            )
            .expect("access manager")
        }

        async fn create(&self, access: &AccessManager, route: &str, name: &str) -> ShareString {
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
