//! Administrator setup on a stopped site: creating the site's administrator, or setting a new
//! password, on the site's machine.
//!
//! It holds the exclusive site lock from opening until it drops, so it never changes the access
//! store under a running site, and setting a password ends every session.

use std::path::Path;

use dotcore_domain::deployment::secret::SecretValue;
use dotcore_site::initial::input_store::{SiteInputLock, try_acquire_exclusive_manager_site_lock};

use super::{
    manager::random_identity,
    password,
    store::{AccessStore, AccessStoreError, StoredAccount, StoredUser, is_valid_username},
};

/// A stopped site's access store, opened to set up authentication.
pub struct StoppedSiteAccess {
    store: AccessStore,
    account: StoredAccount,
    _lock: SiteInputLock,
}

impl StoppedSiteAccess {
    /// Opens the manager's access store under the exclusive site lock without waiting. Fails if the
    /// site is running, the directory does not identify the local manager, or the store is damaged.
    pub fn open(site_root: &Path) -> Result<Self, AccessStoreError> {
        let lock = try_acquire_exclusive_manager_site_lock(site_root)
            .map_err(AccessStoreError::Lock)?
            .ok_or(AccessStoreError::SiteRunning)?;
        let store = AccessStore::open(site_root)?;
        Ok(Self {
            account: store.account()?,
            store,
            _lock: lock,
        })
    }

    /// Whether the site has an administrator.
    pub fn has_administrator(&self) -> bool {
        !self.account.users.is_empty()
    }

    /// Whether setup explicitly disabled authentication for this site.
    pub fn authentication_disabled(&self) -> bool {
        self.account.authentication_disabled
    }

    /// Records the decision to leave a newly created site open.
    /// Refuses a site with an administrator.
    pub fn disable_authentication(&mut self) -> Result<(), AccessStoreError> {
        if self.has_administrator() {
            return Err(AccessStoreError::AdministratorExists);
        }
        let account = StoredAccount {
            authentication_disabled: true,
            users: Vec::new(),
        };
        self.store.write_account(&account)?;
        self.account = account;
        Ok(())
    }

    /// The administrator's username, when the site has one.
    pub fn administrator_username(&self) -> Option<&str> {
        self.account
            .users
            .first()
            .map(|user| user.username.as_str())
    }

    /// Sets the administrator's password and enables authentication. Keeps the administrator's
    /// existing identity, if any, and ends every session.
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
        let user_id = match self.account.users.first() {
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
        let account = StoredAccount {
            authentication_disabled: false,
            users: vec![administrator],
        };
        self.store.write_account(&account)?;
        self.account = account;
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn write_manager_site_inputs(site_root: &Path) {
    std::fs::write(
        site_root.join(dotcore_site::SITE_FILE),
        "siteId: fixture-site\nnodes:\n- nodeId: fixture-manager\n  siteManager: {}\n",
    )
    .expect("site declaration");
    std::fs::write(
        site_root.join(dotcore_site::NODE_FILE),
        "nodeId: fixture-manager\n",
    )
    .expect("local manager binding");
}
