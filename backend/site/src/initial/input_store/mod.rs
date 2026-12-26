//! Guarded offline creation and replacement of initial site input files.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::anyhow;
use dotcore_proto::dotcore::site::v1::{Site, SiteNode};

use crate::{
    ACCESS_DIRECTORY, NODE_FILE, SESSIONS_FILE, SITE_FILE, USERS_FILE,
    initial::{
        inputs::{InitialSiteInputLoadError, InitialSiteInputs},
        request::InitialSiteRequest,
        validation::{SiteInputBundleValidator, SiteInputValidationError},
    },
    manager_trust::{ManagerTrust, SITE_TRUST_DIRECTORY, WORKER_PIN_DIRECTORY},
    node::observation_configuration::node_observation_configuration,
    repository::SiteRepositoryError,
    validation::decode_site,
};

mod telemetry_publication;

const TELEMETRY_DIRECTORY: &str = "telemetry";
static TRANSACTION_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// How often a waiting acquisition retries the site input lock.
const SITE_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Longest time a writer waits for another writer's transaction to release the lock.
const SITE_LOCK_WRITER_WAIT: Duration = Duration::from_secs(30);

/// Holds an advisory sibling site-input lock until dropped.
#[derive(Debug)]
pub struct SiteInputLock {
    file: File,
}

impl Drop for SiteInputLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Failure while acquiring the advisory site-input lock.
#[derive(Debug, thiserror::Error)]
pub enum SiteInputLockError {
    #[error("site input lock failed: {0}")]
    Storage(#[source] anyhow::Error),

    /// A symbolic link names a different sibling lock from the directory it points to.
    #[error("the site directory {} must not be a symbolic link", path.display())]
    LinkedRoot { path: PathBuf },

    /// The local inputs do not identify the site manager.
    #[error("{} does not identify the site manager", path.display())]
    NotManagerSite {
        path: PathBuf,
        #[source]
        source: anyhow::Error,
    },

    /// A site writer still held the lock when the bounded wait ended.
    #[error("site input lock {} still held after {waited:?}; another site command is writing the site", path.display())]
    Held {
        /// Contended lock file.
        path: PathBuf,
        /// How long acquisition waited.
        waited: Duration,
    },
}

/// Acquires the shared lock held by a running backend for its entire lifetime.
/// Waits at most `wait` for an exclusive operation such as setup to finish.
pub fn acquire_shared_site_lock(
    site_root: &Path,
    wait: Duration,
) -> Result<SiteInputLock, SiteInputLockError> {
    let (file, lock_path) = open_site_lock(site_root, false)?;
    let deadline = Instant::now() + wait;
    loop {
        let acquired = try_lock(file.try_lock_shared())
            .map_err(|error| lock_error(&lock_path, "acquire", error))?;
        if acquired {
            return Ok(SiteInputLock { file });
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(SiteInputLockError::Held {
                path: lock_path,
                waited: wait,
            });
        }
        thread::sleep(SITE_LOCK_POLL_INTERVAL.min(deadline - now));
    }
}

pub fn try_acquire_exclusive_site_lock(
    site_root: &Path,
) -> Result<Option<SiteInputLock>, SiteInputLockError> {
    let (file, lock_path) = open_site_lock(site_root, true)?;
    let acquired =
        try_lock(file.try_lock()).map_err(|error| lock_error(&lock_path, "acquire", error))?;
    Ok(acquired.then_some(SiteInputLock { file }))
}

/// Exclusive control of a stopped manager site. The directory travels with its lock so setup
/// cannot apply the new account to a different site.
#[derive(Debug)]
pub struct LockedManagerSite {
    root: PathBuf,
    has_user_keys: bool,
    _lock: SiteInputLock,
}

impl LockedManagerSite {
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether the site had keys tied to a user when locked, including revoked keys.
    pub fn has_user_keys(&self) -> bool {
        self.has_user_keys
    }

    pub(crate) fn new(root: PathBuf, lock: SiteInputLock, site: &Site) -> Self {
        let has_user_keys = site
            .api_keys
            .iter()
            .filter_map(|record| record.key.as_ref())
            .any(|key| key.owner_user_id.is_some());
        Self {
            root,
            has_user_keys,
            _lock: lock,
        }
    }
}

/// Takes the exclusive lock of an existing manager site without waiting. Confirms the local
/// binding identifies its manager while the lock is held, before the caller changes any state.
pub fn try_acquire_exclusive_manager_site_lock(
    site_root: &Path,
) -> Result<Option<LockedManagerSite>, SiteInputLockError> {
    let site_root = lockable_site_root(site_root)?;
    let invalid_site = |source| SiteInputLockError::NotManagerSite {
        path: site_root.clone(),
        source,
    };
    // Avoid creating even a sibling lock for a directory without site inputs.
    require_manager_input_files(&site_root).map_err(invalid_site)?;
    let Some(lock) = try_acquire_exclusive_site_lock(&site_root)? else {
        return Ok(None);
    };
    let site = validate_manager_identity(&site_root).map_err(invalid_site)?;
    Ok(Some(LockedManagerSite::new(site_root, lock, &site)))
}

/// Takes the exclusive lock for one writer transaction. A running backend holds its shared lock
/// until it stops, so a running site is refused at once. Other writers get a bounded wait.
fn acquire_exclusive_site_lock(site_root: &Path) -> Result<SiteInputLock, InitialSiteWriteError> {
    let (file, lock_path) = open_site_lock(site_root, true)?;
    let deadline = Instant::now() + SITE_LOCK_WRITER_WAIT;
    loop {
        let acquired =
            try_lock(file.try_lock()).map_err(|error| lock_error(&lock_path, "acquire", error))?;
        if acquired {
            return Ok(SiteInputLock { file });
        }

        // Only a running backend holds the lock shared, so a successful shared probe means the
        // holder is not another writer.
        let shared = try_lock(file.try_lock_shared())
            .map_err(|error| lock_error(&lock_path, "probe", error))?;
        if shared {
            file.unlock()
                .map_err(|error| lock_error(&lock_path, "release", error))?;
            return Err(InitialSiteWriteError::SiteRunning);
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(SiteInputLockError::Held {
                path: lock_path,
                waited: SITE_LOCK_WRITER_WAIT,
            }
            .into());
        }
        thread::sleep(SITE_LOCK_POLL_INTERVAL.min(deadline - now));
    }
}

fn ensure_existing_site_lock_available(site_root: &Path) -> Result<(), InitialSiteWriteError> {
    let lock_path = site_lock_path(&lockable_site_root(site_root)?);
    reject_symlink(&lock_path).map_err(InitialSiteWriteError::Storage)?;
    let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(storage_error("open site input lock", &lock_path, error)),
    };
    let acquired = try_lock(file.try_lock())
        .map_err(|error| InitialSiteWriteError::Lock(lock_error(&lock_path, "acquire", error)))?;
    if !acquired {
        return Err(InitialSiteWriteError::SiteRunning);
    }
    file.unlock()
        .map_err(|error| InitialSiteWriteError::Lock(lock_error(&lock_path, "release", error)))
}

fn open_site_lock(
    site_root: &Path,
    create_missing_parent: bool,
) -> Result<(File, PathBuf), SiteInputLockError> {
    let site_root = lockable_site_root(site_root)?;
    prepare_lock_parent(&site_root, create_missing_parent).map_err(SiteInputLockError::Storage)?;
    let lock_path = site_lock_path(&site_root);
    reject_symlink(&lock_path).map_err(SiteInputLockError::Storage)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    options.custom_flags(libc::O_NOFOLLOW);
    let file = options
        .open(&lock_path)
        .map_err(|error| lock_error(&lock_path, "open", error))?;
    Ok((file, lock_path))
}

trait DirectoryTransactionFileSystem: Send + Sync {
    fn create_directory(&self, path: &Path) -> io::Result<()>;
    fn create_file(&self, path: &Path) -> io::Result<File>;
    fn write_all(&self, file: &mut File, contents: &[u8]) -> io::Result<()>;
    fn sync_file(&self, file: &File) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_directory_all(&self, path: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn sync_directory(&self, path: &Path) -> io::Result<()>;
    fn same_filesystem(&self, target: &Path, parent: &Path) -> io::Result<bool>;
}

struct StdDirectoryTransactionFileSystem;

impl DirectoryTransactionFileSystem for StdDirectoryTransactionFileSystem {
    fn create_directory(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn create_file(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new().create_new(true).write(true).open(path)
    }

    fn write_all(&self, file: &mut File, contents: &[u8]) -> io::Result<()> {
        file.write_all(contents)
    }

    fn sync_file(&self, file: &File) -> io::Result<()> {
        dotcore_domain::fs_sync::sync(file)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        crate::atomic::rename_noreplace(from, to)
    }
    fn remove_directory_all(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir_all(path)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        dotcore_domain::fs_sync::sync_directory(path)
    }

    fn same_filesystem(&self, target: &Path, parent: &Path) -> io::Result<bool> {
        Ok(fs::metadata(target)?.dev() == fs::metadata(parent)?.dev())
    }
}

/// Guarded offline writer for initial site inputs.
///
/// Replacement is failure-safe but not atomic: it preserves a sibling backup
/// when a completed swap cannot be confirmed or cleaned up.
#[derive(Clone)]
pub struct InitialSiteInputWriter {
    validator: SiteInputBundleValidator,
    filesystem: Arc<dyn DirectoryTransactionFileSystem>,
}

impl InitialSiteInputWriter {
    /// Creates a writer that runs the given complete site input validator before an input bundle
    /// becomes visible.
    pub fn new(validator: SiteInputBundleValidator) -> Self {
        Self {
            validator,
            filesystem: Arc::new(StdDirectoryTransactionFileSystem),
        }
    }

    #[cfg(test)]
    fn with_filesystem(mut self, filesystem: Arc<dyn DirectoryTransactionFileSystem>) -> Self {
        self.filesystem = filesystem;
        self
    }

    /// Inspects whether a site is absent or already valid without mutating filesystem state.
    pub fn inspect_if_missing(
        &self,
        site_root: &Path,
    ) -> Result<InitialSitePresence, InitialSiteWriteError> {
        self.reject_recoverable_backup(site_root)?;
        match inspect_site_target(site_root)? {
            SiteTarget::Absent | SiteTarget::TelemetryOnly | SiteTarget::IncompletePublication => {
                Ok(InitialSitePresence::Missing)
            }
            SiteTarget::Occupied => {
                self.reject_input_symlinks(site_root)?;
                ensure_existing_site_lock_available(site_root)?;
                self.validator
                    .validate_without_runtime_declarations(site_root)
                    .map_err(InitialSiteWriteError::ExistingInputsInvalid)?;
                Ok(InitialSitePresence::Initialized)
            }
        }
    }

    /// Inspects and publishes one initialization request under one exclusive transaction.
    /// Replacement rewrites the inputs in place and keeps site trust, so it refuses a site with
    /// deployment declarations or retained state; removing those is a site reset.
    pub fn initialize(
        &self,
        site_root: &Path,
        inputs: &InitialSiteInputs,
        request: &InitialSiteRequest,
        replace: bool,
    ) -> Result<InitialSiteWriteOutcome, InitialSiteWriteError> {
        let lock = acquire_exclusive_site_lock(site_root)?;
        self.reject_recoverable_backup(site_root)?;
        match self.recover_and_inspect(site_root)? {
            SiteTarget::Absent => {
                self.create_locked(site_root, inputs)?;
                Ok(InitialSiteWriteOutcome::Created(LockedManagerSite::new(
                    site_root.to_owned(),
                    lock,
                    inputs.site(),
                )))
            }
            SiteTarget::TelemetryOnly => {
                self.publish_with_telemetry(site_root, inputs)?;
                Ok(InitialSiteWriteOutcome::Created(LockedManagerSite::new(
                    site_root.to_owned(),
                    lock,
                    inputs.site(),
                )))
            }
            SiteTarget::IncompletePublication => Err(InitialSiteWriteError::PublicationConflict {
                path: site_root.to_owned(),
            }),
            SiteTarget::Occupied => {
                self.reject_input_symlinks(site_root)?;
                let has_declarations = existing_runtime_declarations(site_root)?;
                if has_declarations && !replace {
                    return Err(InitialSiteWriteError::DeploymentDeclarations);
                }
                if has_declarations {
                    self.validator
                        .validate_without_runtime_declarations(site_root)
                        .map_err(InitialSiteWriteError::ExistingInputsInvalid)?;
                } else {
                    self.validator
                        .validate(site_root)
                        .map_err(InitialSiteWriteError::ExistingInputsInvalid)?;
                }
                let existing =
                    InitialSiteInputs::load(site_root, &self.validator.declaration_rules())
                        .map_err(InitialSiteWriteError::ExistingInputsUnreadable)?;
                ManagerTrust::load(site_root, existing.site()).map_err(|error| {
                    InitialSiteWriteError::ExistingTrustInvalid(anyhow::Error::new(error))
                })?;
                if !replace && existing.matches_requested_intent(request, inputs) {
                    return Ok(InitialSiteWriteOutcome::AlreadyInitialized(existing));
                }
                if !replace {
                    return Err(InitialSiteWriteError::IntentConflict);
                }
                if has_declarations || has_retained_state(site_root) {
                    return Err(InitialSiteWriteError::RetainedStateResetRequired);
                }
                reject_provisioned_worker_topology_change(
                    site_root,
                    existing.site(),
                    inputs.site(),
                )?;
                ManagerTrust::load(site_root, inputs.site()).map_err(|error| {
                    InitialSiteWriteError::ExistingTrustInvalid(anyhow::Error::new(error))
                })?;
                self.replace_locked(site_root, inputs)?;
                Ok(InitialSiteWriteOutcome::Replaced)
            }
        }
    }

    /// Publishes a new site where no site inputs exist. Existing telemetry stays in place.
    pub fn create(
        &self,
        site_root: &Path,
        inputs: &InitialSiteInputs,
    ) -> Result<(), InitialSiteWriteError> {
        let _lock = acquire_exclusive_site_lock(site_root)?;
        self.create_while_locked(site_root, inputs)
    }

    pub(crate) fn create_under_reset_lock(
        &self,
        site_root: &Path,
        inputs: &InitialSiteInputs,
        _lock: &crate::reset::transaction::SiteResetLock,
    ) -> Result<(), InitialSiteWriteError> {
        self.create_while_locked(site_root, inputs)
    }

    fn create_while_locked(
        &self,
        site_root: &Path,
        inputs: &InitialSiteInputs,
    ) -> Result<(), InitialSiteWriteError> {
        self.reject_recoverable_backup(site_root)?;
        match self.recover_and_inspect(site_root)? {
            SiteTarget::Absent => self.create_locked(site_root, inputs),
            SiteTarget::TelemetryOnly => self.publish_with_telemetry(site_root, inputs),
            SiteTarget::Occupied | SiteTarget::IncompletePublication => {
                Err(InitialSiteWriteError::TargetExists)
            }
        }
    }

    fn recover_and_inspect(&self, site_root: &Path) -> Result<SiteTarget, InitialSiteWriteError> {
        let target = inspect_site_target(site_root)?;
        if matches!(
            target,
            SiteTarget::Occupied | SiteTarget::IncompletePublication
        ) && fs::symlink_metadata(site_root).is_ok_and(|metadata| metadata.is_dir())
        {
            self.recover_telemetry_publication(site_root)?;
            return inspect_site_target(site_root);
        }
        Ok(target)
    }
    fn create_locked(
        &self,
        site_root: &Path,
        inputs: &InitialSiteInputs,
    ) -> Result<(), InitialSiteWriteError> {
        let staging = self.stage_inputs(site_root, inputs, true)?;
        // Renaming a directory replaces an empty one at the target, so an absent target and an
        // empty folder publish the same way; a folder that gained an entry makes the rename fail.
        if let Err(error) = self.filesystem.rename(&staging, site_root) {
            let _ = self.filesystem.remove_directory_all(&staging);
            return Err(storage_error(
                "publish initial site inputs",
                site_root,
                error,
            ));
        }
        self.filesystem
            .sync_directory(parent_directory(site_root)?)
            .map_err(|error| outcome_error("confirm initial site input creation", site_root, error))
    }

    /// Guardedly replaces only a complete initializer-owned offline site input directory.
    pub fn replace(
        &self,
        site_root: &Path,
        inputs: &InitialSiteInputs,
    ) -> Result<(), InitialSiteWriteError> {
        let _lock = acquire_exclusive_site_lock(site_root)?;
        self.reject_recoverable_backup(site_root)?;
        self.reject_input_symlinks(site_root)?;
        if existing_runtime_declarations(site_root)? {
            return Err(InitialSiteWriteError::DeploymentDeclarations);
        }
        let existing = InitialSiteInputs::load(site_root, &self.validator.declaration_rules())
            .map_err(InitialSiteWriteError::ExistingInputsUnreadable)?;
        ManagerTrust::load(site_root, existing.site()).map_err(|error| {
            InitialSiteWriteError::ExistingTrustInvalid(anyhow::Error::new(error))
        })?;
        reject_provisioned_worker_topology_change(site_root, existing.site(), inputs.site())?;
        self.replace_locked(site_root, inputs)
    }

    fn replace_locked(
        &self,
        site_root: &Path,
        inputs: &InitialSiteInputs,
    ) -> Result<(), InitialSiteWriteError> {
        ManagerTrust::load(site_root, inputs.site()).map_err(|error| {
            InitialSiteWriteError::ExistingTrustInvalid(anyhow::Error::new(error))
        })?;
        self.require_owned_target(site_root)?;
        let staging = self.stage_inputs(site_root, inputs, false)?;
        let backup_site = transaction_path(site_root, "init-backup-site")?;
        let backup_node = transaction_path(site_root, "init-backup-node")?;
        for (name, backup) in [(SITE_FILE, &backup_site), (NODE_FILE, &backup_node)] {
            if let Err(error) = self.filesystem.rename(&site_root.join(name), backup) {
                if name == NODE_FILE {
                    let _ = self
                        .filesystem
                        .rename(&backup_site, &site_root.join(SITE_FILE));
                }
                let _ = self.filesystem.remove_directory_all(&staging);
                return Err(storage_error(
                    "create guarded site input backup",
                    backup,
                    error,
                ));
            }
        }
        let result = (|| {
            self.filesystem
                .rename(&staging.join(SITE_FILE), &site_root.join(SITE_FILE))
                .map_err(|error| storage_error("publish guarded site input", site_root, error))?;
            self.filesystem
                .rename(&staging.join(NODE_FILE), &site_root.join(NODE_FILE))
                .map_err(|error| storage_error("publish guarded site input", site_root, error))?;
            self.filesystem
                .sync_directory(parent_directory(site_root)?)
                .map_err(|error| {
                    outcome_error("confirm guarded site input replacement", site_root, error)
                })
        })();
        if let Err(error) = result {
            let _ = self.filesystem.remove_file(&site_root.join(SITE_FILE));
            let _ = self.filesystem.remove_file(&site_root.join(NODE_FILE));
            let _ = self
                .filesystem
                .rename(&backup_site, &site_root.join(SITE_FILE));
            let _ = self
                .filesystem
                .rename(&backup_node, &site_root.join(NODE_FILE));
            let _ = self.filesystem.remove_directory_all(&staging);
            return Err(error);
        }
        let _ = self.filesystem.remove_directory_all(&staging);
        self.filesystem.remove_file(&backup_site).map_err(|error| {
            InitialSiteWriteError::RecoverableBackup {
                path: backup_site,
                source: anyhow::Error::new(error),
            }
        })?;
        self.filesystem.remove_file(&backup_node).map_err(|error| {
            InitialSiteWriteError::RecoverableBackup {
                path: backup_node,
                source: anyhow::Error::new(error),
            }
        })
    }

    fn stage_inputs(
        &self,
        site_root: &Path,
        inputs: &InitialSiteInputs,
        with_trust: bool,
    ) -> Result<PathBuf, InitialSiteWriteError> {
        let staging = claim_staging_path(site_root, |path| self.filesystem.create_directory(path))
            .map_err(|error| {
                storage_error("create initial site staging directory", site_root, error)
            })?;
        let result = (|| {
            self.write_file(
                &staging.join(SITE_FILE),
                &inputs.site_yaml().map_err(|error| {
                    InitialSiteWriteError::InvalidInputs(anyhow::Error::new(error))
                })?,
            )?;
            self.write_file(
                &staging.join(NODE_FILE),
                &inputs.node_yaml().map_err(|error| {
                    InitialSiteWriteError::InvalidInputs(anyhow::Error::new(error))
                })?,
            )?;
            if with_trust {
                ManagerTrust::create(&staging, inputs.site()).map_err(|error| {
                    InitialSiteWriteError::Storage(
                        anyhow::Error::new(error).context("stage site manager trust"),
                    )
                })?;
            }
            self.validator
                .validate(&staging)
                .map_err(|error| InitialSiteWriteError::InvalidInputs(anyhow::Error::new(error)))?;
            self.filesystem.sync_directory(&staging).map_err(|error| {
                storage_error("sync initial site staging directory", &staging, error)
            })
        })();
        if result.is_err() {
            let _ = self.filesystem.remove_directory_all(&staging);
        }
        result.map(|_| staging)
    }

    fn write_file(&self, path: &Path, contents: &str) -> Result<(), InitialSiteWriteError> {
        let mut file = self
            .filesystem
            .create_file(path)
            .map_err(|error| storage_error("create initial site input", path, error))?;
        self.filesystem
            .write_all(&mut file, contents.as_bytes())
            .and_then(|_| self.filesystem.sync_file(&file))
            .map_err(|error| storage_error("write initial site input", path, error))
    }

    fn reject_input_symlinks(&self, site_root: &Path) -> Result<(), InitialSiteWriteError> {
        for name in [SITE_FILE, NODE_FILE] {
            let path = site_root.join(name);
            if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
                return Err(InitialSiteWriteError::Symlink { path });
            }
        }
        Ok(())
    }

    fn require_owned_target(&self, site_root: &Path) -> Result<(), InitialSiteWriteError> {
        let metadata = fs::symlink_metadata(site_root)
            .map_err(|error| storage_error("inspect site replacement target", site_root, error))?;
        if metadata.file_type().is_symlink() {
            return Err(InitialSiteWriteError::Symlink {
                path: site_root.to_owned(),
            });
        }
        if !metadata.is_dir() {
            return Err(InitialSiteWriteError::UnexpectedEntry {
                path: site_root.to_owned(),
            });
        }
        let parent = parent_directory(site_root)?;
        if !self
            .filesystem
            .same_filesystem(site_root, parent)
            .map_err(|error| {
                storage_error("inspect site replacement filesystem", site_root, error)
            })?
        {
            return Err(InitialSiteWriteError::CrossFilesystem);
        }
        let mut entries = BTreeSet::new();
        for entry in fs::read_dir(site_root)
            .map_err(|error| storage_error("read site replacement target", site_root, error))?
        {
            let entry = entry
                .map_err(|error| storage_error("read site replacement entry", site_root, error))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| storage_error("inspect site replacement entry", &path, error))?;
            if metadata.file_type().is_symlink() {
                return Err(InitialSiteWriteError::Symlink { path });
            }
            if name == "catalog" {
                if !metadata.is_dir() {
                    return Err(InitialSiteWriteError::UnexpectedEntry { path });
                }
                continue;
            }
            if name == SITE_TRUST_DIRECTORY {
                if !metadata.is_dir() {
                    return Err(InitialSiteWriteError::UnexpectedEntry { path });
                }
                continue;
            }
            if name == "state.pb" {
                if !metadata.is_file() {
                    return Err(InitialSiteWriteError::UnexpectedEntry { path });
                }
                continue;
            }
            if name == ACCESS_DIRECTORY {
                validate_setup_directory(&path, &metadata)?;
                continue;
            }
            if !metadata.is_file() || !matches!(name.as_str(), SITE_FILE | NODE_FILE) {
                return Err(InitialSiteWriteError::UnexpectedEntry { path });
            }
            entries.insert(name);
        }
        let required = BTreeSet::from([SITE_FILE.to_owned(), NODE_FILE.to_owned()]);
        if entries.is_superset(&required)
            && entries
                .difference(&required)
                .all(|name| name == "catalog" || name == "state.pb")
        {
            Ok(())
        } else {
            Err(InitialSiteWriteError::UnexpectedEntry {
                path: site_root.to_owned(),
            })
        }
    }

    fn reject_recoverable_backup(&self, site_root: &Path) -> Result<(), InitialSiteWriteError> {
        let parent = parent_directory(site_root)?;
        let prefix = backup_prefix(site_root)?;
        let entries = match fs::read_dir(parent) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(storage_error("scan site backup directory", parent, error)),
        };
        for entry in entries {
            let entry =
                entry.map_err(|error| storage_error("scan site backup entry", parent, error))?;
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                return Err(InitialSiteWriteError::RecoverableBackup {
                    path: entry.path(),
                    source: anyhow!("guarded replacement did not complete"),
                });
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn rollback_backup(
        &self,
        site_root: &Path,
        backup: &Path,
        replacement_error: std::io::Error,
    ) -> Result<(), InitialSiteWriteError> {
        match self.filesystem.rename(backup, site_root) {
            Ok(()) => {
                self.filesystem
                    .sync_directory(parent_directory(site_root)?)
                    .map_err(|error| {
                        outcome_error("confirm guarded site input rollback", site_root, error)
                    })?;
                Err(storage_error(
                    "publish guarded site input replacement",
                    site_root,
                    replacement_error,
                ))
            }
            Err(rollback_error) => Err(InitialSiteWriteError::RecoverableBackup {
                path: backup.to_owned(),
                source: anyhow::Error::new(rollback_error).context(format!(
                    "replacement failed: {replacement_error}; backup restoration failed"
                )),
            }),
        }
    }
}

/// Only setup records belong on a fresh site. Leave their contents to the access store, but
/// reject links, shared files and anything setup could not have created.
fn validate_setup_directory(
    path: &Path,
    metadata: &fs::Metadata,
) -> Result<(), InitialSiteWriteError> {
    if !metadata.is_dir() || metadata.mode() & 0o077 != 0 {
        return Err(InitialSiteWriteError::UnexpectedEntry {
            path: path.to_owned(),
        });
    }
    let entries = fs::read_dir(path)
        .map_err(|error| storage_error("read site access directory", path, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| storage_error("read site access entry", path, error))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| storage_error("inspect site access entry", &path, error))?;
        if metadata.is_symlink() {
            return Err(InitialSiteWriteError::Symlink { path });
        }
        if !matches!(entry.file_name().to_str(), Some(USERS_FILE | SESSIONS_FILE))
            || !metadata.is_file()
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            return Err(InitialSiteWriteError::UnexpectedEntry { path });
        }
    }
    Ok(())
}

fn reject_provisioned_worker_topology_change(
    site_root: &Path,
    existing: &Site,
    replacement: &Site,
) -> Result<(), InitialSiteWriteError> {
    let pins = site_root
        .join(SITE_TRUST_DIRECTORY)
        .join(WORKER_PIN_DIRECTORY);
    let entries = fs::read_dir(&pins)
        .map_err(|error| storage_error("read provisioned worker pins", &pins, error))?;
    let mut worker_ids = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| storage_error("read provisioned worker pin", &pins, error))?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            return Err(InitialSiteWriteError::ProvisionedWorkerTopology);
        };
        let Some(worker_id) = file_name.strip_suffix(".sha256") else {
            continue;
        };
        worker_ids.push(worker_id.to_owned());
    }
    if worker_ids.is_empty() {
        return Ok(());
    }

    let existing_manager = existing
        .nodes
        .iter()
        .find(|node| node.site_manager.is_some())
        .map(|node| (&node.node_id, &node.host));
    let replacement_manager = replacement
        .nodes
        .iter()
        .find(|node| node.site_manager.is_some())
        .map(|node| (&node.node_id, &node.host));
    if existing_manager != replacement_manager {
        return Err(InitialSiteWriteError::ProvisionedWorkerTopology);
    }

    for worker_id in worker_ids {
        let existing_node = existing.nodes.iter().find(|node| node.node_id == worker_id);
        let replacement_node = replacement
            .nodes
            .iter()
            .find(|node| node.node_id == worker_id);
        if existing_node.map(node_topology) != replacement_node.map(node_topology) {
            return Err(InitialSiteWriteError::ProvisionedWorkerTopology);
        }
        let existing_configuration = node_observation_configuration(existing, &worker_id)
            .map_err(|_| InitialSiteWriteError::ProvisionedWorkerTopology)?;
        let replacement_configuration = node_observation_configuration(replacement, &worker_id)
            .map_err(|_| InitialSiteWriteError::ProvisionedWorkerTopology)?;
        if existing_configuration != replacement_configuration {
            return Err(InitialSiteWriteError::ProvisionedWorkerTopology);
        }
    }
    Ok(())
}

/// The membership facts of a pinned node that a guarded replacement must keep.
fn node_topology(node: &SiteNode) -> (&str, &str, &str, bool) {
    (
        &node.node_id,
        &node.host,
        &node.manager_host,
        node.site_manager.is_some(),
    )
}

/// Failure while creating or guardedly replacing initial site inputs.
#[derive(Debug, thiserror::Error)]
pub enum InitialSiteWriteError {
    /// Creation leaves an existing site target unchanged.
    #[error("initial site target already exists")]
    TargetExists,

    /// Existing inputs failed complete validation under the transaction lock.
    #[error("existing site inputs are invalid: {0}")]
    ExistingInputsInvalid(#[source] SiteInputValidationError),

    /// Existing inputs could not be loaded for intent and ownership checks.
    #[error("existing site inputs could not be inspected: {0}")]
    ExistingInputsUnreadable(#[source] InitialSiteInputLoadError),

    /// Existing site manager credentials are missing or do not match its identity.
    #[error("existing site manager trust is invalid: {0}")]
    ExistingTrustInvalid(#[source] anyhow::Error),

    /// Existing site YAML could not be decoded for replacement ownership checks.
    #[error("existing site deployment declarations could not be inspected: {0}")]
    DeploymentInspection(#[source] SiteRepositoryError),

    /// Existing valid inputs do not match the requested initialization intent.
    #[error(
        "existing site inputs conflict with requested initialization; request their replacement"
    )]
    IntentConflict,

    /// Runtime-owned desired declarations make generic replacement unsafe.
    #[error(
        "guarded site input replacement refuses runtime-owned deployment or inference route declarations"
    )]
    DeploymentDeclarations,

    /// Deployment declarations or state a backend run left behind can only be removed by a site
    /// reset.
    #[error("retained site state requires explicit reset confirmation")]
    RetainedStateResetRequired,

    /// Provisioned worker topology can only be replaced by resetting site trust.
    #[error("provisioned worker topology requires explicit site reset")]
    ProvisionedWorkerTopology,

    /// Generated inputs failed complete validation before they could become visible.
    #[error("generated initial site inputs are invalid: {0}")]
    InvalidInputs(#[source] anyhow::Error),

    /// A replacement target contains the non-owned site-local catalog.
    #[error("guarded site input replacement refuses an existing non-owned catalog/")]
    NonOwnedCatalog,

    /// A target or entry is a symbolic link.
    #[error("guarded site input operation refuses symbolic link {path}")]
    Symlink {
        /// Rejected symbolic-link path.
        path: PathBuf,
    },

    /// A target contains unknown, retained, generated, or non-owned content.
    #[error("guarded site input replacement refuses unexpected entry {path}")]
    UnexpectedEntry {
        /// Rejected path.
        path: PathBuf,
    },

    /// Replacement target and its sibling transaction directory differ in filesystem device.
    #[error("guarded site input replacement requires one filesystem")]
    CrossFilesystem,

    /// A first initialization could not prove that a path belongs to its publication.
    #[error(
        "cannot recover the first site initialization without changing unexpected entry {path}"
    )]
    PublicationConflict {
        /// Path that could not be identified as part of the publication.
        path: PathBuf,
    },
    /// A previous guarded replacement retained a backup requiring explicit recovery.
    #[error("guarded site input replacement requires backup recovery at {path}: {source}")]
    RecoverableBackup {
        /// Retained backup path.
        path: PathBuf,
        /// Failure that left recovery material.
        #[source]
        source: anyhow::Error,
    },

    /// Filesystem operation failed before a durable outcome was established.
    #[error("initial site input storage failed: {0}")]
    Storage(#[source] anyhow::Error),

    /// A visible transaction completed but its durable outcome could not be confirmed.
    #[error("initial site input outcome is uncertain: {0}")]
    OutcomeUncertain(#[source] anyhow::Error),

    /// A running backend holds the shared site lock.
    #[error("site is running; stop the backend and retry initialization")]
    SiteRunning,

    /// Advisory lock acquisition failed.
    #[error(transparent)]
    Lock(SiteInputLockError),
}

impl From<SiteInputLockError> for InitialSiteWriteError {
    fn from(error: SiteInputLockError) -> Self {
        match error {
            SiteInputLockError::LinkedRoot { path } => Self::Symlink { path },
            error => Self::Lock(error),
        }
    }
}

/// Result of a read-only initialization-if-missing inspection.
#[derive(Debug)]
pub enum InitialSitePresence {
    /// The site has no committed inputs and can enter guided initialization.
    Missing,

    /// The site contains a complete valid operational input bundle.
    Initialized,
}

/// Result of one locked initial site transaction.
#[expect(
    clippy::large_enum_variant,
    reason = "the successful initialization outcome returns the complete validated input bundle"
)]
pub enum InitialSiteWriteOutcome {
    /// A new site, still locked for authentication setup.
    Created(LockedManagerSite),

    /// The inputs were replaced without creating a new site.
    Replaced,

    /// Existing valid inputs already matched and were left unchanged.
    AlreadyInitialized(InitialSiteInputs),
}

fn prepare_lock_parent(site_root: &Path, create_missing: bool) -> anyhow::Result<()> {
    let parent = site_root
        .parent()
        .ok_or_else(|| anyhow!("initial site target has no parent directory"))?;
    let mut current = PathBuf::new();
    for component in parent.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            // Folders above the site may be links, such as a linked home or the system's
            // temporary folder; only the site folder and its own files must not be.
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if !fs::metadata(&current).is_ok_and(|target| target.is_dir()) {
                    return Err(anyhow!(
                        "Site input lock ancestor {} must be a symbolic link to a directory",
                        current.display()
                    ));
                }
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(anyhow!(
                    "Site input lock ancestor {} must be a directory",
                    current.display()
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !create_missing {
                    return Err(anyhow!(
                        "Site input lock parent {} does not exist",
                        current.display()
                    ));
                }
                let containing = current
                    .parent()
                    .ok_or_else(|| anyhow!("Site input lock parent has no containing directory"))?;
                fs::create_dir(&current).map_err(|error| {
                    anyhow::Error::new(error).context(format!(
                        "create site input lock parent {}",
                        current.display()
                    ))
                })?;
                File::open(&current)
                    .and_then(|directory| dotcore_domain::fs_sync::sync(&directory))
                    .map_err(|error| {
                        anyhow::Error::new(error).context(format!(
                            "sync created site input lock parent {}",
                            current.display()
                        ))
                    })?;
                File::open(containing)
                    .and_then(|directory| dotcore_domain::fs_sync::sync(&directory))
                    .map_err(|error| {
                        anyhow::Error::new(error).context(format!(
                            "sync site input lock parent {}",
                            containing.display()
                        ))
                    })?;
            }
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!(
                    "inspect site input lock ancestor {}",
                    current.display()
                )));
            }
        }
    }
    Ok(())
}

/// What can be safely inferred about the root before reading any site configuration.
pub(crate) enum SiteTarget {
    /// The path is missing or an empty folder, so a new site can be created there.
    Absent,

    /// The root has a real telemetry directory and no other entries.
    TelemetryOnly,

    /// A first initialization has not published a site identity yet.
    IncompletePublication,

    /// The path holds content that must be validated or kept.
    Occupied,
}

/// Classifies the site target without following a symbolic link to it.
pub(crate) fn inspect_site_target(site_root: &Path) -> Result<SiteTarget, InitialSiteWriteError> {
    let metadata = match fs::symlink_metadata(site_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SiteTarget::Absent),
        Err(error) => return Err(storage_error("inspect site target", site_root, error)),
    };
    if metadata.file_type().is_symlink() {
        return Err(InitialSiteWriteError::Symlink {
            path: site_root.to_owned(),
        });
    }
    if !metadata.is_dir() {
        return Ok(SiteTarget::Occupied);
    }
    let mut entries = fs::read_dir(site_root)
        .map_err(|error| storage_error("inspect site target", site_root, error))?;
    let Some(first) = entries
        .next()
        .transpose()
        .map_err(|error| storage_error("inspect first site target entry", site_root, error))?
    else {
        return Ok(SiteTarget::Absent);
    };
    if first.file_name() == TELEMETRY_DIRECTORY
        && first
            .file_type()
            .map_err(|error| storage_error("inspect telemetry directory", &first.path(), error))?
            .is_dir()
        && entries.next().is_none()
    {
        return Ok(SiteTarget::TelemetryOnly);
    }
    if telemetry_publication::publication_incomplete(site_root)? {
        return Ok(SiteTarget::IncompletePublication);
    }
    Ok(SiteTarget::Occupied)
}

/// Reports whether a backend run left state beside the site inputs: owner state, the node store,
/// application data, logs or telemetry. Runtime resources only exist after such a run.
fn has_retained_state(site_root: &Path) -> bool {
    ["state.pb", "node", "applications-data", "logs", "telemetry"]
        .iter()
        .any(|name| fs::symlink_metadata(site_root.join(name)).is_ok())
}

fn existing_runtime_declarations(site_root: &Path) -> Result<bool, InitialSiteWriteError> {
    let site = decode_site(&site_root.join(SITE_FILE))
        .map_err(InitialSiteWriteError::DeploymentInspection)?;
    Ok(!site.model_deployments.is_empty()
        || !site.application_deployments.is_empty()
        || !site.inference_routes.is_empty()
        || !site.scheduling_rules.is_empty()
        || !site.model_shares.is_empty()
        || !site.api_keys.is_empty())
}

fn lockable_site_root(site_root: &Path) -> Result<PathBuf, SiteInputLockError> {
    // Inspect the final component itself and derive the same sibling lock even when the supplied
    // path ends with a separator or `.`. Links above the site are intentional.
    let root: PathBuf = site_root.components().collect();
    if root.file_name().is_none() {
        return Err(SiteInputLockError::Storage(anyhow!(
            "the site directory {} must have a name",
            site_root.display()
        )));
    }
    match fs::symlink_metadata(&root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(SiteInputLockError::LinkedRoot { path: root })
        }
        Ok(_) => Ok(root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(root),
        Err(error) => Err(SiteInputLockError::Storage(
            anyhow::Error::new(error)
                .context(format!("inspect the site directory {}", root.display())),
        )),
    }
}

fn site_lock_path(site_root: &Path) -> PathBuf {
    let mut name = site_root
        .file_name()
        .expect("checked site directory name")
        .to_os_string();
    name.push(".lock");
    site_root.with_file_name(name)
}

fn require_manager_input_files(site_root: &Path) -> anyhow::Result<()> {
    for name in [SITE_FILE, NODE_FILE] {
        let path = site_root.join(name);
        let metadata = fs::symlink_metadata(&path).map_err(|source| {
            anyhow::Error::new(source).context(format!("read site input {}", path.display()))
        })?;
        if !metadata.is_file() {
            return Err(anyhow!(
                "site input {} must be a regular file",
                path.display()
            ));
        }
    }
    Ok(())
}

fn validate_manager_identity(site_root: &Path) -> anyhow::Result<Site> {
    require_manager_input_files(site_root)?;
    let site = decode_site(&site_root.join(SITE_FILE))?;
    let configuration = dotcore_proto::yaml::from_file(&site_root.join(NODE_FILE))?;
    let node = crate::node::binding::bound_site_node(&site, &configuration)?;
    if node.declaration.site_manager.is_none() {
        return Err(anyhow!("node {} is not the site manager", node.node_id));
    }
    Ok(site)
}

fn reject_symlink(path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(anyhow!(
            "Site input lock {} must not be a symbolic link",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(anyhow::Error::new(error)
            .context(format!("inspect site input lock {}", path.display()))),
    }
}

fn claim_staging_path(
    site_root: &Path,
    claim: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    const ATTEMPTS: usize = 64;
    let purpose = format!("init-stage-{}", std::process::id());
    for _ in 0..ATTEMPTS {
        let path = transaction_path(site_root, &purpose).map_err(io::Error::other)?;
        match claim(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("could not claim a staging name after {ATTEMPTS} attempts"),
    ))
}

#[cfg(test)]
fn backup_path(site_root: &Path) -> Result<PathBuf, InitialSiteWriteError> {
    transaction_path(site_root, "init-backup")
}

fn transaction_path(site_root: &Path, purpose: &str) -> Result<PathBuf, InitialSiteWriteError> {
    let parent = parent_directory(site_root)?;
    let name = site_root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            InitialSiteWriteError::Storage(anyhow!("initial site target has no file name"))
        })?;
    Ok(parent.join(format!(
        ".{name}.{purpose}-{}",
        TRANSACTION_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )))
}

fn backup_prefix(site_root: &Path) -> Result<String, InitialSiteWriteError> {
    let name = site_root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            InitialSiteWriteError::Storage(anyhow!("initial site target has no file name"))
        })?;
    Ok(format!(".{name}.init-backup-"))
}

fn parent_directory(path: &Path) -> Result<&Path, InitialSiteWriteError> {
    path.parent().ok_or_else(|| {
        InitialSiteWriteError::Storage(anyhow!("initial site target has no parent directory"))
    })
}

/// Reads a non-blocking lock attempt as whether the lock was acquired; contention is not an error.
fn try_lock(attempt: Result<(), TryLockError>) -> io::Result<bool> {
    match attempt {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn lock_error(path: &Path, operation: &str, error: std::io::Error) -> SiteInputLockError {
    SiteInputLockError::Storage(anyhow::Error::new(error).context(format!(
        "{operation} sibling site input lock {}",
        path.display()
    )))
}

fn storage_error(operation: &str, path: &Path, error: std::io::Error) -> InitialSiteWriteError {
    InitialSiteWriteError::Storage(
        anyhow::Error::new(error).context(format!("{operation} {}", path.display())),
    )
}

fn outcome_error(operation: &str, path: &Path, error: std::io::Error) -> InitialSiteWriteError {
    InitialSiteWriteError::OutcomeUncertain(
        anyhow::Error::new(error).context(format!("{operation} {}", path.display())),
    )
}

#[cfg(test)]
mod tests;
