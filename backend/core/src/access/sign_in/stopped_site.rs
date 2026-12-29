//! Administrator setup on a stopped site: creating the site's administrator, or setting a new
//! password, on the site's machine.
//!
//! It holds the exclusive site lock from opening until it drops, so it never changes the access
//! store under a running site, and setting a password ends every session.

use std::path::Path;

use dotcore_domain::deployment::secret::SecretValue;
use dotcore_site::{
    SITE_FILE,
    initial::input_store::{LockedManagerSite, try_acquire_exclusive_manager_site_lock},
    repository::SiteRepository,
    validation::SiteDeclarationRules,
};

use super::{
    manager::random_identity,
    password,
    store::{AccessStore, AccessStoreError, StoredAccount, StoredUser, is_valid_username},
};

/// A stopped site's access store, opened to set up authentication.
pub struct StoppedSiteAccess {
    store: AccessStore,
    account: StoredAccount,
    damaged: bool,
    recovery_keys: Option<SiteRepository>,
    site: LockedManagerSite,
}

impl StoppedSiteAccess {
    /// Opens the manager's access store under the exclusive site lock without waiting. Fails if the
    /// site is running, the directory does not identify the local manager, or the store is damaged.
    pub fn open(site_root: &Path) -> Result<Self, AccessStoreError> {
        Self::open_locked(lock_manager(site_root)?)
    }

    /// Opens a site for an explicit local password change or account repair. A broken account
    /// can be replaced only after invalidating the credentials of its unverifiable owner.
    pub fn open_for_administration(
        site_root: &Path,
        rules: SiteDeclarationRules,
    ) -> Result<Self, AccessStoreError> {
        Self::load(lock_manager(site_root)?, Some(rules))
    }

    /// Opens the access store without releasing the exclusive lock taken to publish the site.
    pub fn open_locked(site: LockedManagerSite) -> Result<Self, AccessStoreError> {
        Self::load(site, None)
    }

    /// Whether setting a password replaces a broken account or invalidates previous user keys.
    pub fn requires_recovery(&self) -> bool {
        self.damaged || self.recovery_keys.is_some()
    }

    /// Whether the site has an administrator.
    pub fn has_administrator(&self) -> bool {
        !self.account.users.is_empty()
    }

    /// Whether the site has a saved policy allowing anonymous access.
    pub fn authentication_disabled(&self) -> bool {
        self.account.authentication_disabled
    }

    /// Saves the local operator's choice to run a site without sign-in.
    /// Refuses an existing administrator or an account awaiting repair.
    pub fn disable_authentication(&mut self) -> Result<(), AccessStoreError> {
        if self.requires_recovery() {
            return Err(AccessStoreError::AdministratorMissing);
        }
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
        if let Some(keys) = &self.recovery_keys {
            crate::access::api_key::revoke_user_keys(keys)
                .map_err(AccessStoreError::RecoveryKeys)?;
            // On retry an earlier rename may be visible but not confirmed. Even a no-op
            // revocation must establish durability before publishing the new identity.
            dotcore_domain::fs_sync::sync_directory(self.site.root())
                .map_err(AccessStoreError::RecoverySync)?;
        }
        let account = StoredAccount {
            authentication_disabled: false,
            users: vec![administrator],
        };
        self.store.write_account(&account)?;
        self.account = account;
        self.damaged = false;
        self.recovery_keys = None;
        Ok(())
    }

    fn load(
        site: LockedManagerSite,
        repair: Option<SiteDeclarationRules>,
    ) -> Result<Self, AccessStoreError> {
        let store = AccessStore::open(site.root())?;
        let (account, damaged) = match store.account() {
            Ok(account) => (account, false),
            Err(
                AccessStoreError::Damaged { .. } | AccessStoreError::InvalidAdministrator { .. },
            ) if repair.is_some() => (StoredAccount::default(), true),
            Err(error) => return Err(error),
        };
        let recovery_keys = if account.users.is_empty() && site.has_user_keys() {
            let rules = repair.ok_or(AccessStoreError::AdministratorMissing)?;
            let path = site.root().join(SITE_FILE);
            Some(SiteRepository::load(&path, rules).map_err(AccessStoreError::RecoveryKeys)?)
        } else {
            None
        };
        Ok(Self {
            store,
            account,
            damaged,
            recovery_keys,
            site,
        })
    }
}

fn lock_manager(site_root: &Path) -> Result<LockedManagerSite, AccessStoreError> {
    try_acquire_exclusive_manager_site_lock(site_root)
        .map_err(AccessStoreError::Lock)?
        .ok_or(AccessStoreError::SiteRunning)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    use dotcore_proto::dotcore::access::v1::{ApiKey, StoredApiKey};
    use dotcore_site::{
        ACCESS_DIRECTORY, SESSIONS_FILE, SITE_FILE, USERS_FILE,
        repository::{SiteRepository, SiteWriteFault},
    };

    use super::*;
    use crate::access::sign_in::write_manager_site_inputs;

    #[test]
    fn recovery_refuses_unsafe_account_and_session_storage() {
        let folder = tempfile::tempdir().expect("site parent");
        let root = folder.path().join("site");
        fs::create_dir(&root).expect("site");
        write_manager_site_inputs(&root);
        let access = root.join(ACCESS_DIRECTORY);
        let account = access.join(USERS_FILE);
        let target = folder.path().join("target");
        dotcore_site::atomic::create_owner_directory(&access).expect("access");
        dotcore_site::atomic::write_new_owner_file(&target, b"{").expect("target");
        for path in [account.clone(), access.join(SESSIONS_FILE)] {
            let attempt = || {
                let result = StoppedSiteAccess::open_for_administration(
                    &root,
                    crate::test_support::site_declaration_rules(),
                )
                .and_then(|mut site| {
                    site.set_administrator("admin", &SecretValue::new("replacement password"))
                });
                assert!(
                    matches!(result, Err(AccessStoreError::NotOwnerOnly { path: unsafe_path }) if unsafe_path == path)
                );
                assert_eq!(fs::read(&target).expect("unchanged target"), b"{");
            };
            symlink(&target, &path).expect("linked record");
            attempt();
            fs::remove_file(&path).expect("unlink");
            fs::hard_link(&target, &path).expect("shared record");
            attempt();
            fs::remove_file(&path).expect("unlink");
            fs::write(&path, b"{").expect("damaged record");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("public");
            attempt();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("private");
            assert_eq!(fs::read(&account).expect("unchanged account"), b"{");
        }
    }

    #[test]
    fn recovery_stops_on_storage_errors_and_can_be_retried() {
        let folder = tempfile::tempdir().expect("site parent");
        let root = folder.path().join("site");
        fs::create_dir(&root).expect("site");
        write_manager_site_inputs(&root);
        let access = root.join(ACCESS_DIRECTORY);
        dotcore_site::atomic::create_owner_directory(&access).expect("access");
        dotcore_site::atomic::write_new_owner_file(&access.join(USERS_FILE), b"{").expect("damage");
        let mut site = StoppedSiteAccess::open_for_administration(
            &root,
            crate::test_support::site_declaration_rules(),
        )
        .expect("explicit repair");
        assert!(site.requires_recovery());
        assert!(matches!(
            site.disable_authentication(),
            Err(AccessStoreError::AdministratorMissing)
        ));
        assert!(!site.authentication_disabled());

        let unavailable = folder.path().join("unavailable");
        fs::rename(&access, &unavailable).expect("move store");
        fs::write(&access, []).expect("block store");
        let password = SecretValue::new("replacement password");
        assert!(matches!(
            site.set_administrator("admin", &password),
            Err(AccessStoreError::Read { .. })
        ));
        assert_eq!(
            fs::read(unavailable.join(USERS_FILE)).expect("unchanged"),
            b"{"
        );
        fs::remove_file(&access).expect("unblock");
        fs::rename(unavailable, access).expect("restore");
        site.set_administrator("admin", &password).expect("retry");
        assert!(!site.requires_recovery());
        assert_eq!(site.administrator_username(), Some("admin"));
    }

    #[test]
    fn recovery_never_publishes_an_account_until_key_revocation_is_confirmed() {
        for fault in [SiteWriteFault::Storage, SiteWriteFault::Uncertain] {
            let folder = tempfile::tempdir().expect("parent");
            let root = folder.path().join("site");
            fs::create_dir(&root).expect("site");
            let path = root.join(SITE_FILE);
            let mut site = crate::test_support::routed_site(&[]);
            site.api_keys.push(StoredApiKey {
                key: Some(ApiKey {
                    api_key_id: "old-key".to_owned(),
                    name: "script".to_owned(),
                    owner_user_id: Some("lost".to_owned()),
                    created_at: Some(Default::default()),
                    ..Default::default()
                }),
                token_sha256: "a".repeat(64),
            });
            dotcore_site::atomic::write_new_owner_file(
                &path,
                dotcore_proto::yaml::to_string(&site)
                    .expect("site YAML")
                    .as_bytes(),
            )
            .expect("write site");
            fs::write(root.join("node.yaml"), "nodeId: node-one\n").expect("binding");
            let rules = crate::test_support::site_declaration_rules();
            let mut access =
                StoppedSiteAccess::open_for_administration(&root, rules).expect("open");
            let (repository, faults) = SiteRepository::load_with_write_faults_for_test(&path)
                .expect("faulting repository");
            faults.push(fault);
            access.recovery_keys = Some(repository);
            let password = SecretValue::new("replacement password");
            assert!(matches!(
                access.set_administrator("admin", &password),
                Err(AccessStoreError::RecoveryKeys(_))
            ));
            assert!(!root.join(ACCESS_DIRECTORY).join(USERS_FILE).exists());
            let revoked_at = || {
                SiteRepository::load(&path, rules)
                    .expect("reopen")
                    .with_api_keys(|keys| keys[0].key.as_ref().expect("key").revoked_at)
                    .expect("keys")
            };
            let after_failure = revoked_at();
            assert_eq!(
                after_failure.is_some(),
                matches!(fault, SiteWriteFault::Uncertain)
            );
            if after_failure.is_some() {
                drop(access);
                access = StoppedSiteAccess::open_for_administration(&root, rules)
                    .expect("restart after uncertainty");
            }
            access.set_administrator("admin", &password).expect("retry");
            assert_eq!(access.administrator_username(), Some("admin"));
            let confirmed = revoked_at().expect("revoked on disk");
            if let Some(first) = after_failure {
                assert_eq!(confirmed, first);
            } else {
                assert_eq!(faults.attempts(), 2);
            }
        }
    }
}
