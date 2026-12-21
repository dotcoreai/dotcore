//! The access store: the sign-in state the identity and access manager keeps in the site folder,
//! apart from the site store.
//!
//! It holds the site's authentication policy and account, the sessions by the hash of their token,
//! and the local credential with the addresses it is valid for. Every file is written whole and
//! owner-only in an owner-only folder; a folder or file others could open, a link, or a file that
//! doesn't decode is refused, so a damaged store fails closed.

use std::{
    fs, io,
    net::SocketAddr,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

use dotcore_site::atomic::{self, AtomicError, StdFileSystem};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// The access store's folder in the site folder.
pub(super) const ACCESS_DIRECTORY: &str = "access";

const USERS_FILE: &str = "users.json";
const SESSIONS_FILE: &str = "sessions.json";
const LOCAL_CREDENTIAL_FILE: &str = "local-credential.json";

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
        match fs::symlink_metadata(&root) {
            Ok(metadata) => {
                if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
                    return Err(AccessStoreError::NotOwnerOnly { path: root });
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                atomic::create_owner_directory(&root)
                    .and_then(|()| dotcore_domain::fs_sync::sync_directory(site_root))
                    .map_err(|source| AccessStoreError::Read {
                        path: root.clone(),
                        source,
                    })?;
            }
            Err(source) => return Err(AccessStoreError::Read { path: root, source }),
        }
        Ok(Self { root })
    }

    /// Reads the authentication policy and account. No account file means protection is required.
    pub(super) fn account(&self) -> Result<StoredAccount, AccessStoreError> {
        let account = self.read::<StoredAccount>(USERS_FILE)?.unwrap_or_default();
        let valid = match account.users.as_slice() {
            [] => true,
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

    /// Records `credential` as this run's local credential, valid at `addresses`.
    pub(super) fn write_local_credential(
        &self,
        credential: &str,
        addresses: Vec<SocketAddr>,
    ) -> Result<(), AccessStoreError> {
        self.write(
            LOCAL_CREDENTIAL_FILE,
            &StoredLocalCredential {
                credential: credential.to_owned(),
                addresses,
            },
        )
    }

    /// Reads the local credential of the running site at `site_root`, or none while it isn't
    /// running. Never creates the access folder, since a reader isn't the site's owner process.
    pub(super) fn read_local_credential(
        site_root: &Path,
    ) -> Result<Option<StoredLocalCredential>, AccessStoreError> {
        Self {
            root: site_root.join(ACCESS_DIRECTORY),
        }
        .read(LOCAL_CREDENTIAL_FILE)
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
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(AccessStoreError::Read { path, source }),
        };
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 || metadata.nlink() > 1
        {
            return Err(AccessStoreError::NotOwnerOnly { path });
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
        let bytes =
            serde_json::to_vec_pretty(value).map_err(|source| AccessStoreError::Encode {
                path: path.clone(),
                source,
            })?;
        atomic::persist_bytes(&StdFileSystem, &path, &bytes)
            .map_err(|source| AccessStoreError::Write { path, source })
    }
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

/// The local credential as `dotc` reads it: in clear, since its holder reads it from here, with
/// the addresses it may be sent to.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredLocalCredential {
    pub(super) credential: String,
    pub(super) addresses: Vec<SocketAddr>,
}
