//! Administrator setup on a stopped site: creating the site's administrator, or setting a new
//! password, on the site's machine.
//!
//! It holds the exclusive site lock from opening until it drops, so it never changes the access
//! store under a running site, and setting a password ends every session.

use std::path::Path;

use dotcore_domain::deployment::secret::SecretValue;
use dotcore_site::initial::input_store::{SiteInputLock, try_acquire_exclusive_site_lock};

use super::{
    manager::random_identity,
    password,
    store::{AccessStore, AccessStoreError, StoredUser},
};

/// Longest a username may be, in characters.
const MAX_USERNAME_CHARS: usize = 64;

/// A stopped site's access store, opened to set up its administrator.
pub struct StoppedSiteAccess {
    store: AccessStore,
    users: Vec<StoredUser>,
    _lock: SiteInputLock,
}

impl StoppedSiteAccess {
    /// Takes the exclusive lock of the site at `site_root` without waiting and opens its access
    /// store. Fails while the site runs, and when the store is damaged.
    pub fn open(site_root: &Path) -> Result<Self, AccessStoreError> {
        let lock = try_acquire_exclusive_site_lock(site_root)
            .map_err(AccessStoreError::Lock)?
            .ok_or(AccessStoreError::SiteRunning)?;
        let store = AccessStore::open(site_root)?;
        Ok(Self {
            users: store.users()?,
            store,
            _lock: lock,
        })
    }

    /// Whether the site has an administrator.
    pub fn has_administrator(&self) -> bool {
        !self.users.is_empty()
    }

    /// The administrator's username, when the site has one.
    pub fn administrator_username(&self) -> Option<&str> {
        self.users.first().map(|user| user.username.as_str())
    }

    /// Makes `username` the site's administrator with `password`, keeping the administrator's
    /// identity when there is one, and ends every session.
    pub fn set_administrator(
        &mut self,
        username: &str,
        password: &SecretValue,
    ) -> Result<(), AccessStoreError> {
        if !is_valid_username(username) {
            return Err(AccessStoreError::InvalidUsername);
        }
        if !password::is_valid(password) {
            return Err(AccessStoreError::InvalidPassword);
        }
        let user_id = match self.users.first() {
            Some(administrator) => administrator.user_id.clone(),
            None => random_identity().map_err(AccessStoreError::Randomness)?,
        };
        let administrator = StoredUser {
            user_id,
            username: username.to_owned(),
            password_hash: password::hash(password).map_err(AccessStoreError::Hashing)?,
        };
        // Sessions end first, so a failure in between never leaves an old session with a new
        // password.
        self.store.write_sessions(Vec::new())?;
        self.store.write_users(vec![administrator.clone()])?;
        self.users = vec![administrator];
        Ok(())
    }
}

fn is_valid_username(username: &str) -> bool {
    let length = username.chars().count();
    (1..=MAX_USERNAME_CHARS).contains(&length)
        && !username
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}
