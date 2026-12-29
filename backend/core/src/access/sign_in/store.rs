//! The site's saved sign-in state.
//!
//! The authentication policy, administrator account, session records and local credential are
//! stored apart from site configuration. Files are replaced whole in a private directory.
//! Reads reject unsafe or damaged entries rather than treating them as missing.

use std::{
    collections::BTreeMap,
    fs, io,
    net::SocketAddr,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

use dotcore_site::{
    ACCESS_DIRECTORY, SESSIONS_FILE, USERS_FILE,
    atomic::{self, AtomicError, StdFileSystem},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const LOCAL_CREDENTIAL_FILE: &str = "local-credential.json";
const CODING_AGENT_CREDENTIALS_FILE: &str = "coding-agent-credentials.json";

/// The access store of one site.
#[derive(Clone, Debug)]
pub(super) struct AccessStore {
    root: PathBuf,
}

impl AccessStore {
    /// Opens the access store of the site at `site_root`, creating its owner-only folder when the
    /// site has none yet.
    pub(super) fn open(site_root: &Path) -> Result<Self, AccessStoreError> {
        let root = site_root.join(ACCESS_DIRECTORY);
        if !validate_directory(&root)? {
            atomic::create_owner_directory(&root)
                .and_then(|()| dotcore_domain::fs_sync::sync_directory(site_root))
                .map_err(|source| AccessStoreError::Read {
                    path: root.clone(),
                    source,
                })?;
        }
        Ok(Self { root })
    }

    /// Reads the authentication policy and account. A missing record requires authentication.
    pub(super) fn account(&self) -> Result<StoredAccount, AccessStoreError> {
        let Some(account) = self.read::<StoredAccount>(USERS_FILE)? else {
            return Ok(StoredAccount::default());
        };
        let valid = match account.users.as_slice() {
            [] => account.authentication_disabled,
            [administrator] => {
                !account.authentication_disabled
                    && !administrator.user_id.is_empty()
                    && is_valid_username(&administrator.username)
                    && super::password::is_stored_hash(&administrator.password_hash)
            }
            _ => false,
        };
        if !valid {
            return Err(AccessStoreError::InvalidAdministrator {
                path: self.root.join(USERS_FILE),
            });
        }
        Ok(account)
    }

    /// Replaces the site's authentication policy and account together.
    pub(super) fn write_account(&self, account: &StoredAccount) -> Result<(), AccessStoreError> {
        self.write(USERS_FILE, account)
    }

    /// The sessions kept across restarts, ended ones included until they are next written.
    pub(super) fn sessions(&self) -> Result<Vec<StoredSession>, AccessStoreError> {
        Ok(self
            .read::<StoredSessions>(SESSIONS_FILE)?
            .map(|stored| stored.sessions)
            .unwrap_or_default())
    }

    /// Replaces the sessions kept across restarts.
    pub(super) fn write_sessions(
        &self,
        sessions: Vec<StoredSession>,
    ) -> Result<(), AccessStoreError> {
        self.write(SESSIONS_FILE, &StoredSessions { sessions })
    }

    /// Reads the separate inference verifiers for local coding agents.
    pub(super) fn coding_agent_credentials(
        &self,
    ) -> Result<BTreeMap<String, StoredCodingAgentCredential>, AccessStoreError> {
        Ok(self
            .read(CODING_AGENT_CREDENTIALS_FILE)?
            .unwrap_or_default())
    }

    /// Replaces the snapshot of process-bound inference verifiers.
    pub(super) fn write_coding_agent_credentials(
        &self,
        records: &BTreeMap<String, StoredCodingAgentCredential>,
    ) -> Result<(), AccessStoreError> {
        self.write(CODING_AGENT_CREDENTIALS_FILE, records)
    }

    /// Records `credential` as this run's local credential, valid at `addresses`.
    pub(super) fn write_local_credential(
        &self,
        credential: &str,
        addresses: Vec<SocketAddr>,
        inference_addresses: Vec<SocketAddr>,
    ) -> Result<(), AccessStoreError> {
        self.write(
            LOCAL_CREDENTIAL_FILE,
            &StoredLocalCredential {
                credential: credential.to_owned(),
                addresses,
                inference_addresses,
            },
        )
    }

    /// Reads the published local credential if it exists, without creating the access directory.
    pub(super) fn read_local_credential(
        site_root: &Path,
    ) -> Result<Option<StoredLocalCredential>, AccessStoreError> {
        let root = site_root.join(ACCESS_DIRECTORY);
        if !validate_directory(&root)? {
            return Ok(None);
        }
        Self { root }.read(LOCAL_CREDENTIAL_FILE)
    }

    /// Removes the local credential; a missing one is already removed.
    pub(super) fn remove_local_credential(&self) -> io::Result<()> {
        match fs::remove_file(self.root.join(LOCAL_CREDENTIAL_FILE)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// Reads and decodes `file`, if the store has it, refusing a file others could read or a
    /// link.
    fn read<T: DeserializeOwned>(&self, file: &str) -> Result<Option<T>, AccessStoreError> {
        let path = self.root.join(file);
        if !validate_record(&path)? {
            return Ok(None);
        }
        let bytes = fs::read(&path).map_err(|source| AccessStoreError::Read {
            path: path.clone(),
            source,
        })?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|source| AccessStoreError::Damaged { path, source })
    }

    fn write<T: Serialize>(&self, file: &str, value: &T) -> Result<(), AccessStoreError> {
        let path = self.root.join(file);
        validate_record(&path)?;
        let bytes =
            serde_json::to_vec_pretty(value).map_err(|source| AccessStoreError::Encode {
                path: path.clone(),
                source,
            })?;
        atomic::persist_bytes(&StdFileSystem, &path, &bytes)
            .map_err(|source| AccessStoreError::Write { path, source })
    }
}

/// Checks a record before reading or replacing it, including when clearing all sessions.
fn validate_record(path: &Path) -> Result<bool, AccessStoreError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(AccessStoreError::Read {
                path: path.to_owned(),
                source,
            });
        }
    };
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 || metadata.nlink() != 1 {
        return Err(AccessStoreError::NotOwnerOnly {
            path: path.to_owned(),
        });
    }
    Ok(true)
}

/// One user as stored: a stable identity apart from the username, and the password's slow hash.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredUser {
    pub(super) user_id: String,
    pub(super) username: String,
    pub(super) password_hash: String,
}

/// One session as stored: never its token, only the token's SHA-256.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredSession {
    pub(super) session_id: String,
    pub(super) user_id: String,
    pub(super) token_sha256: String,
    pub(super) signed_in_at: SystemTime,
    pub(super) last_used_at: SystemTime,
}

/// A coding agent's verifier and the local process lifetime it belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredCodingAgentCredential {
    pub(super) token_sha256: String,
    pub(super) process_id: u32,
    pub(super) start_token: u64,
    pub(super) boot_id: String,
}

/// A failure to read, write or change the access store.
#[derive(Debug, thiserror::Error)]
pub enum AccessStoreError {
    #[error("the protected site has no administrator; create one on the site's machine")]
    AdministratorMissing,

    #[error("the access store file {} has an invalid administrator record", path.display())]
    InvalidAdministrator { path: PathBuf },

    #[error("the site already has an administrator; reset the site to disable authentication")]
    AdministratorExists,

    #[error("the site is running or another command is changing it; stop the site and retry")]
    SiteRunning,

    #[error("could not confirm revocation of the previous administrator's API keys")]
    RecoveryKeys(#[source] dotcore_site::repository::SiteRepositoryError),

    #[error("could not confirm that the site's API key records are durable")]
    RecoverySync(#[source] io::Error),

    #[error("the site lock could not be taken")]
    Lock(#[source] dotcore_site::initial::input_store::SiteInputLockError),

    #[error("the access store entry {} must be owner-only and not a link", path.display())]
    NotOwnerOnly { path: PathBuf },

    #[error("the access store file {} is damaged", path.display())]
    Damaged {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("the access store entry {} could not be read or created", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("the access store file {} could not be encoded", path.display())]
    Encode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("the access store file {} could not be written", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: AtomicError,
    },

    #[error("a username must be 1 to 64 characters with no spaces or control characters")]
    InvalidUsername,

    #[error(
        "a password must be {min} to {max} characters",
        min = super::password::MIN_PASSWORD_CHARS,
        max = super::password::MAX_PASSWORD_CHARS
    )]
    InvalidPassword,

    #[error("the password could not be hashed")]
    Hashing(#[source] super::password::PasswordError),

    #[error("a random identity could not be drawn")]
    Randomness(#[source] getrandom::Error),
}

/// The saved policy and account share one atomic record.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredAccount {
    #[serde(default)]
    pub(super) authentication_disabled: bool,

    pub(super) users: Vec<StoredUser>,
}

pub(super) fn is_valid_username(username: &str) -> bool {
    let length = username.chars().count();
    (1..=64).contains(&length)
        && !username
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSessions {
    sessions: Vec<StoredSession>,
}

/// This run's bearer credential, stored for the site owner. Clients send it only to the recorded
/// management addresses.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredLocalCredential {
    pub(super) credential: String,
    pub(super) addresses: Vec<SocketAddr>,
    #[serde(default)]
    pub(super) inference_addresses: Vec<SocketAddr>,
}

fn validate_directory(path: &Path) -> Result<bool, AccessStoreError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0 => Ok(true),
        Ok(_) => Err(AccessStoreError::NotOwnerOnly {
            path: path.to_owned(),
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(AccessStoreError::Read {
            path: path.to_owned(),
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn a_credential_read_leaves_missing_entries_absent() {
        let site = tempfile::tempdir().expect("site folder");
        let root = site.path().join(ACCESS_DIRECTORY);
        let credential =
            AccessStore::read_local_credential(site.path()).expect("read without a store");
        assert!(credential.is_none());
        assert_eq!(
            fs::symlink_metadata(&root).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let store = AccessStore::open(site.path()).expect("create a private access directory");
        let credential =
            AccessStore::read_local_credential(site.path()).expect("read an empty store");
        assert!(credential.is_none());
        assert_eq!(
            fs::symlink_metadata(root.join(LOCAL_CREDENTIAL_FILE))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        let address = "127.0.0.1:50051".parse().expect("management address");
        store
            .write_local_credential("test credential", vec![address], vec![])
            .expect("publish a credential");
        let credential = AccessStore::read_local_credential(site.path())
            .expect("read the private directory")
            .expect("published credential");
        assert_eq!(credential.credential, "test credential");
        assert_eq!(credential.addresses, [address]);
    }

    #[test]
    fn access_rejects_a_loose_credential_directory() {
        let site = tempfile::tempdir().expect("site folder");
        let store = AccessStore::open(site.path()).expect("create a private access directory");
        store
            .write_local_credential("test credential", vec![], vec![])
            .expect("publish a credential");
        fs::set_permissions(&store.root, fs::Permissions::from_mode(0o755)).unwrap();

        assert_rejected_directory(site.path());
    }

    #[test]
    fn access_rejects_a_linked_credential_directory() {
        let target = tempfile::tempdir().expect("target site folder");
        let store = AccessStore::open(target.path()).expect("create a private access directory");
        store
            .write_local_credential("test credential", vec![], vec![])
            .expect("publish a credential");
        let site = tempfile::tempdir().expect("site folder");
        symlink(&store.root, site.path().join(ACCESS_DIRECTORY))
            .expect("link the access directory");

        assert_rejected_directory(site.path());
    }

    fn assert_rejected_directory(site_root: &Path) {
        let root = site_root.join(ACCESS_DIRECTORY);
        assert!(
            matches!(AccessStore::open(site_root), Err(AccessStoreError::NotOwnerOnly { path }) if path == root)
        );
        assert!(
            matches!(AccessStore::read_local_credential(site_root), Err(AccessStoreError::NotOwnerOnly { path }) if path == root)
        );
    }
}
