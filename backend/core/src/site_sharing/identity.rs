//! The tunnel identities a site keeps with its trust state: the sharing side's key, pre-shared
//! key and relay region, from which its tailcat address follows, and the receiving side's key.
//!
//! Each identity is created once, readable only by the site, and never replaced, so the site's
//! address and every share string carrying it stay valid across restarts. Neither an identity's
//! debug output nor an error shows a key or the address.

use std::{
    fmt, fs, io,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context as _;
use dotcore_domain::{deployment::secret::SecretValue, real_time};
use serde::{Deserialize, Serialize};
use tailcat::{ConnInfo, PrivateKey, Region, ServerConfig};

use super::Relays;

/// The sharing side's identity file in the trust folder.
const SERVER_IDENTITY_FILE: &str = "tailcat-server.json";

/// The receiving side's identity file in the trust folder.
const CLIENT_IDENTITY_FILE: &str = "tailcat-client.json";

/// Longest picking a new identity's relay region may take: it reads the relay map and measures
/// each region over the network.
const REGION_PICK_DEADLINE: Duration = Duration::from_secs(30);

/// The sharing side's tunnel identity: its key, the pre-shared key a receiving site needs, and
/// the relay region both meet at.
pub(super) struct ServerIdentity {
    key: PrivateKey,
    preshared_key: [u8; 32],
    region: Region,
}

impl ServerIdentity {
    /// The tailcat address receiving sites dial; a credential, since it carries the pre-shared
    /// key.
    pub(super) fn address(&self) -> anyhow::Result<SecretValue> {
        // The same connection information a server started from this identity advertises.
        let info = ConnInfo {
            server_public: self.key.public(),
            server_disco_public: Some(self.key.disco_public()),
            preshared_key: Some(self.preshared_key),
            region: vec![self.region.clone()],
            region_id: -1,
        };
        info.addr()
            .map(SecretValue::new)
            .context("encode the tailcat address")
    }

    /// The configuration a tunnel server runs this identity with.
    pub(super) fn server_config(&self) -> ServerConfig {
        ServerConfig {
            key: Some(self.key.clone()),
            preshared_key: Some(self.preshared_key),
            region: Some(self.region.clone()),
            ..ServerConfig::default()
        }
    }
}

impl fmt::Debug for ServerIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ServerIdentity(<redacted>)")
    }
}

/// Where a site keeps its tunnel identities: its trust folder.
#[derive(Clone, Debug)]
pub(super) struct IdentityFolder {
    trust_root: PathBuf,
}

impl IdentityFolder {
    pub(super) fn new(trust_root: PathBuf) -> Self {
        Self { trust_root }
    }

    /// The sharing side's identity; a site without one gets a new one, in a relay region picked
    /// from `relays`, which needs the network once.
    pub(super) async fn server(&self, relays: &Relays) -> anyhow::Result<ServerIdentity> {
        if let Some(stored) = self.read::<StoredServer>(SERVER_IDENTITY_FILE).await? {
            return stored.identity();
        }
        let key = PrivateKey::new();
        let region = pick_region(&key, relays).await?;
        let mut preshared_key = [0; 32];
        getrandom::fill(&mut preshared_key).context("draw the tailcat pre-shared key")?;
        let stored = StoredServer {
            key: hex::encode(key.0),
            preshared_key: hex::encode(preshared_key),
            region,
        };
        self.create(SERVER_IDENTITY_FILE, &stored).await?.identity()
    }

    /// The receiving side's key, created on first use.
    pub(super) async fn client_key(&self) -> anyhow::Result<PrivateKey> {
        if let Some(stored) = self.read::<StoredClient>(CLIENT_IDENTITY_FILE).await? {
            return decode_key(&stored.key).map(PrivateKey);
        }
        let stored = StoredClient {
            key: hex::encode(PrivateKey::new().0),
        };
        let stored = self.create(CLIENT_IDENTITY_FILE, &stored).await?;
        decode_key(&stored.key).map(PrivateKey)
    }

    /// The identity stored in `file`, if the site has one.
    async fn read<T>(&self, file: &'static str) -> anyhow::Result<Option<T>>
    where
        T: for<'de> Deserialize<'de> + Send + 'static,
    {
        let path = self.trust_root.join(file);
        tokio::task::spawn_blocking(move || read_owner_only(&path))
            .await
            .context("read a tailcat identity")?
    }

    /// Stores `identity` in `file`, unless another start stored one first, and returns the one
    /// kept.
    async fn create<T>(&self, file: &'static str, identity: &T) -> anyhow::Result<T>
    where
        T: Serialize + for<'de> Deserialize<'de> + Send + 'static,
    {
        let bytes = serde_json::to_vec(identity).context("encode a tailcat identity")?;
        let root = self.trust_root.clone();
        tokio::task::spawn_blocking(move || {
            let path = root.join(file);
            match dotcore_site::atomic::write_new_owner_file(&path, &bytes) {
                Ok(()) => {
                    dotcore_domain::fs_sync::sync_directory(&root)
                        .context("sync the trust folder")?;
                }
                // Another start created it first; its identity is the site's.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(anyhow::Error::new(error).context("store a tailcat identity"));
                }
            }
            read_owner_only(&path)?.context("a stored tailcat identity disappeared")
        })
        .await
        .context("store a tailcat identity")?
    }
}

/// The sharing side's identity as stored.
#[derive(Serialize, Deserialize)]
struct StoredServer {
    key: String,
    preshared_key: String,
    region: Region,
}

impl StoredServer {
    fn identity(self) -> anyhow::Result<ServerIdentity> {
        Ok(ServerIdentity {
            key: PrivateKey(decode_key(&self.key)?),
            preshared_key: decode_key(&self.preshared_key)?,
            region: self.region,
        })
    }
}

/// The receiving side's identity as stored.
#[derive(Serialize, Deserialize)]
struct StoredClient {
    key: String,
}

/// Picks the relay region with the lowest latency for a new identity.
async fn pick_region(key: &PrivateKey, relays: &Relays) -> anyhow::Result<Region> {
    let mut info = ConnInfo {
        // Asks the relay map for the region to measure as the best.
        region_id: -1,
        ..ConnInfo::for_key(key)
    };
    real_time::bound(REGION_PICK_DEADLINE, info.expand(relays.map_url(), true))
        .await
        .context("no relay answered in time")?
        .context("pick a relay region")?;
    info.region
        .into_iter()
        .next()
        .context("the relay map lists no region")
}

/// Reads and decodes `path`, refusing a file others could read or a link.
fn read_owner_only<T>(path: &Path) -> anyhow::Result<Option<T>>
where
    T: for<'de> Deserialize<'de>,
{
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(anyhow::Error::new(error).context("inspect a tailcat identity")),
    };
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 || metadata.nlink() > 1 {
        anyhow::bail!("a tailcat identity is not an owner-only regular file");
    }
    let bytes = fs::read(path).context("read a tailcat identity")?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .context("decode a tailcat identity")
}

fn decode_key(encoded: &str) -> anyhow::Result<[u8; 32]> {
    let mut key = [0; 32];
    hex::decode_to_slice(encoded, &mut key).context("decode a tailcat key")?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::site_sharing::test_relay::LocalRelay;

    #[tokio::test]
    async fn identities_are_created_owner_only_once_and_kept() {
        let relay = LocalRelay::start().await;
        let trust = tempfile::tempdir().expect("trust folder");
        let folder = IdentityFolder::new(trust.path().to_owned());

        let first = folder.server(&relay.relays()).await.expect("identity");
        let address = first.address().expect("address");
        relay.set_online(false);
        let again = folder.server(&relay.relays()).await.expect("kept identity");
        let client = folder.client_key().await.expect("client key");
        let client_again = IdentityFolder::new(trust.path().to_owned())
            .client_key()
            .await
            .expect("kept client key");

        assert_eq!(again.address().expect("address"), address);
        assert_eq!(client, client_again);
        assert_ne!(client.public(), first.key.public());
        for file in [SERVER_IDENTITY_FILE, CLIENT_IDENTITY_FILE] {
            let mode = fs::metadata(trust.path().join(file))
                .expect("identity file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{file}");
        }
        assert_eq!(format!("{first:?}"), "ServerIdentity(<redacted>)");
        assert!(!format!("{address:?}").contains(address.expose()));
    }

    #[tokio::test]
    async fn a_site_offline_on_first_share_has_no_identity_yet() {
        let relay = LocalRelay::start().await;
        relay.set_online(false);
        let trust = tempfile::tempdir().expect("trust folder");
        let folder = IdentityFolder::new(trust.path().to_owned());

        let error = folder
            .server(&relay.relays())
            .await
            .expect_err("no relay map");

        assert_eq!(error.to_string(), "pick a relay region");
        assert!(!trust.path().join(SERVER_IDENTITY_FILE).exists());
    }

    #[tokio::test]
    async fn an_identity_others_can_read_is_refused() {
        let trust = tempfile::tempdir().expect("trust folder");
        let path = trust.path().join(CLIENT_IDENTITY_FILE);
        fs::write(&path, br#"{"key":"00"}"#).expect("identity");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("mode");

        let error = IdentityFolder::new(trust.path().to_owned())
            .client_key()
            .await
            .expect_err("refused");

        assert_eq!(
            error.to_string(),
            "a tailcat identity is not an owner-only regular file"
        );
    }
}
