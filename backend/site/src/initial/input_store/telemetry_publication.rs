//! First site publication into a directory that already holds telemetry.
//!
//! The recording directory stays in place. A durable staging directory proves which inputs
//! belong to an interrupted initialization, and the site declaration is published last.

use std::{
    fs::{self, Metadata, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    manager_trust::{SITE_CA_PRIVATE_KEY_FILE, WORKER_PIN_DIRECTORY},
    node::folder::{NODE_CERTIFICATE_FILE, NODE_PRIVATE_KEY_FILE, TRUST_ANCHOR_FILE},
};

use super::{
    DirectoryTransactionFileSystem, InitialSiteInputWriter, InitialSiteInputs,
    InitialSiteWriteError, NODE_FILE, SITE_FILE, SITE_TRUST_DIRECTORY, TELEMETRY_DIRECTORY,
    claim_staging_path, outcome_error, parent_directory, storage_error,
};

const PENDING: &str = ".initial-site-publication";
const RECEIPT: &str = "inputs.json";
const INPUTS: [&str; 3] = [SITE_TRUST_DIRECTORY, NODE_FILE, SITE_FILE];
const STAGED_ENTRIES: [&str; 4] = [RECEIPT, SITE_TRUST_DIRECTORY, NODE_FILE, SITE_FILE];
const TRUST_FILES: [&str; 4] = [
    TRUST_ANCHOR_FILE,
    NODE_CERTIFICATE_FILE,
    SITE_CA_PRIVATE_KEY_FILE,
    NODE_PRIVATE_KEY_FILE,
];

impl InitialSiteInputWriter {
    pub(super) fn publish_with_telemetry(
        &self,
        root: &Path,
        inputs: &InitialSiteInputs,
    ) -> Result<(), InitialSiteWriteError> {
        let staging = self.stage_inputs(root, inputs, true)?;
        let fs = self.filesystem.as_ref();
        let pending = root.join(PENDING);
        let parent = parent_directory(root)?;
        let receipt = Receipt::new(root, &staging)?;
        let record = serde_json::to_string(&receipt).map_err(|error| {
            storage_error(
                "encode site publication receipt",
                &staging,
                io::Error::other(error),
            )
        })?;
        self.write_file(&staging.join(RECEIPT), &record)?;
        check_directory(fs, &staging)?;
        // If preparation fails, leave the sibling staging directory intact. Its contents may
        // have changed and a later attempt can claim a different name.
        rename(fs, &staging, &pending)?;

        // The rollback receipt must be durable before any of the live inputs can appear.
        check_directory(fs, root)?;
        check_directory(fs, parent)?;
        receipt.verify_uncommitted(root)?;
        for name in [SITE_TRUST_DIRECTORY, NODE_FILE] {
            rename(fs, &pending.join(name), &root.join(name))?;
        }
        check_directory(fs, root)?;
        check_directory(fs, &pending)?;
        receipt.verify_uncommitted(root)?;
        rename(fs, &pending.join(SITE_FILE), &root.join(SITE_FILE))?;
        self.retire_telemetry_publication(root, &receipt, true)
    }

    pub(super) fn recover_telemetry_publication(
        &self,
        root: &Path,
    ) -> Result<(), InitialSiteWriteError> {
        let Some(receipt) = Receipt::load(root)? else {
            return Ok(());
        };
        let committed = receipt.committed(root)?;
        if !committed {
            let fs = self.filesystem.as_ref();
            let pending = root.join(PENDING);
            let installed = receipt.verify_uncommitted(root)?;
            // Keep the receipt in place throughout rollback, so another interruption is safe.
            for name in installed {
                rename(fs, &root.join(name), &pending.join(name))?;
            }
        }
        self.retire_telemetry_publication(root, &receipt, committed)
    }

    fn retire_telemetry_publication(
        &self,
        root: &Path,
        receipt: &Receipt,
        committed: bool,
    ) -> Result<(), InitialSiteWriteError> {
        let fs = self.filesystem.as_ref();
        let pending = root.join(PENDING);
        let parent = parent_directory(root)?;
        receipt.verify_retired_contents(&pending, committed)?;
        let result = (|| {
            // Confirm both directories before retiring the receipt. If this fails after the site
            // declaration was installed, retry inspects the same site rather than rolling back.
            fs.sync_directory(root)?;
            fs.sync_directory(&pending)?;
            let staging = claim_staging_path(root, |path| fs.rename_noreplace(&pending, path))?;
            fs.sync_directory(root)?;
            fs.sync_directory(parent)?;
            Ok(staging)
        })();
        let map_error = |error| {
            if committed {
                outcome_error("confirm first site publication", root, error)
            } else {
                storage_error("confirm first site publication rollback", root, error)
            }
        };
        let staging = result.map_err(map_error)?;
        receipt.verify_retired_contents(&staging, committed)?;
        // Never sweep a retired tree: delete only the recorded files, and remove directories
        // nonrecursively so late additions are preserved as well.
        let result = (|| {
            if !committed {
                let trust = staging.join(SITE_TRUST_DIRECTORY);
                fs::remove_dir(trust.join(WORKER_PIN_DIRECTORY))?;
                for name in TRUST_FILES {
                    fs.remove_file(&trust.join(name))?;
                }
                fs::remove_dir(trust)?;
                for name in [NODE_FILE, SITE_FILE] {
                    fs.remove_file(&staging.join(name))?;
                }
            }
            fs.remove_file(&staging.join(RECEIPT))?;
            fs::remove_dir(&staging)
        })();
        result.map_err(map_error)
    }
}

/// An interruption can precede the commit, even if some of the live inputs already exist.
pub(super) fn publication_incomplete(root: &Path) -> Result<bool, InitialSiteWriteError> {
    match Receipt::load(root)? {
        None => Ok(false),
        Some(receipt) => Ok(!receipt.committed(root)?),
    }
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    root: EntryIdentity,
    staging: EntryIdentity,
    trust: TrustStamp,
    node: EntryStamp,
    node_digest: [u8; 32],
    site: EntryStamp,
}

impl Receipt {
    fn new(root: &Path, staging: &Path) -> Result<Self, InitialSiteWriteError> {
        let node_path = staging.join(NODE_FILE);
        let node = EntryStamp::read(&node_path, false, true)?;
        let node_digest = node.digest(&node_path)?;
        Ok(Self {
            root: required_identity(root, true)?,
            staging: required_identity(staging, true)?,
            trust: TrustStamp::read(&staging.join(SITE_TRUST_DIRECTORY))?,
            node,
            node_digest,
            site: EntryStamp::read(&staging.join(SITE_FILE), false, false)?,
        })
    }

    fn load(root: &Path) -> Result<Option<Self>, InitialSiteWriteError> {
        let pending = root.join(PENDING);
        let Some(staging) = EntryIdentity::read(&pending, true)? else {
            return Ok(None);
        };
        let path = pending.join(RECEIPT);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| storage_error("inspect site publication receipt", &path, error))?;
        if !metadata.is_file() || metadata.len() > 4096 {
            return Err(conflict(&path));
        }
        let bytes = fs::read(&path)
            .map_err(|error| storage_error("read site publication receipt", &path, error))?;
        let receipt: Self = serde_json::from_slice(&bytes).map_err(|error| {
            storage_error(
                "decode site publication receipt",
                &path,
                io::Error::other(error),
            )
        })?;
        if receipt.root != required_identity(root, true)? || receipt.staging != staging {
            return Err(conflict(&pending));
        }
        ensure_only_entries(&pending, &STAGED_ENTRIES)?;
        Ok(Some(receipt))
    }

    fn committed(&self, root: &Path) -> Result<bool, InitialSiteWriteError> {
        let pending = root.join(PENDING);
        let site = pending.join(SITE_FILE);
        if let Some(staged_site) = EntryIdentity::read(&site, false)? {
            if staged_site != self.site.identity {
                return Err(conflict(&site));
            }
            return Ok(false);
        }
        // Only the atomic commit rename consumes the staged site declaration. A running site
        // can subsequently rewrite its live declaration while the receipt is still present.
        if EntryIdentity::read(&root.join(SITE_FILE), false)?.is_none() {
            return Err(conflict(&root.join(SITE_FILE)));
        }
        for name in [SITE_TRUST_DIRECTORY, NODE_FILE] {
            let staged = pending.join(name);
            if EntryIdentity::read(&staged, name == SITE_TRUST_DIRECTORY)?.is_some() {
                return Err(conflict(&staged));
            }
        }
        Ok(true)
    }

    fn verify_uncommitted(&self, root: &Path) -> Result<Vec<&'static str>, InitialSiteWriteError> {
        let pending = root.join(PENDING);
        for name in directory_names(root)? {
            if name != PENDING
                && name != TELEMETRY_DIRECTORY
                && !INPUTS.iter().any(|input| name == *input)
            {
                return Err(conflict(&root.join(name)));
            }
        }
        required_identity(&root.join(TELEMETRY_DIRECTORY), true)?;
        if required_identity(root, true)? != self.root
            || required_identity(&pending, true)? != self.staging
        {
            return Err(conflict(&pending));
        }
        required_identity(&pending.join(RECEIPT), false)?;
        ensure_only_entries(&pending, &STAGED_ENTRIES)?;
        let mut installed = Vec::new();
        for name in INPUTS {
            let directory = name == SITE_TRUST_DIRECTORY;
            let live = root.join(name);
            let staging = pending.join(name);
            match (
                EntryIdentity::read(&live, directory)?,
                EntryIdentity::read(&staging, directory)?,
            ) {
                (None, Some(_)) => self.verify_input(name, &staging)?,
                (Some(_), None) if name != SITE_FILE => {
                    self.verify_input(name, &live)?;
                    installed.push(name);
                }
                _ => return Err(conflict(&live)),
            }
        }
        Ok(installed)
    }

    fn verify_retired_contents(
        &self,
        path: &Path,
        committed: bool,
    ) -> Result<(), InitialSiteWriteError> {
        if required_identity(path, true)? != self.staging {
            return Err(conflict(path));
        }
        required_identity(&path.join(RECEIPT), false)?;
        if committed {
            return ensure_only_entries(path, &[RECEIPT]);
        }
        ensure_only_entries(path, &STAGED_ENTRIES)?;
        for name in INPUTS {
            self.verify_input(name, &path.join(name))?;
        }
        Ok(())
    }

    fn verify_input(&self, name: &str, path: &Path) -> Result<(), InitialSiteWriteError> {
        let unchanged = match name {
            SITE_TRUST_DIRECTORY => TrustStamp::read(path)? == self.trust,
            NODE_FILE => {
                EntryStamp::read(path, false, true)? == self.node
                    && self.node.digest(path)? == self.node_digest
            }
            SITE_FILE => EntryStamp::read(path, false, false)? == self.site,
            _ => unreachable!("only known site inputs are verified"),
        };
        if unchanged {
            Ok(())
        } else {
            Err(conflict(path))
        }
    }
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct TrustStamp {
    directory: EntryStamp,
    pins: EntryStamp,
    files: [EntryStamp; TRUST_FILES.len()],
}

impl TrustStamp {
    fn read(path: &Path) -> Result<Self, InitialSiteWriteError> {
        let directory = EntryStamp::read(path, true, true)?;
        let pins_path = path.join(WORKER_PIN_DIRECTORY);
        let pins = EntryStamp::read(&pins_path, true, false)?;
        ensure_only_entries(&pins_path, &[])?;
        ensure_only_entries(
            path,
            &[
                WORKER_PIN_DIRECTORY,
                TRUST_ANCHOR_FILE,
                NODE_CERTIFICATE_FILE,
                SITE_CA_PRIVATE_KEY_FILE,
                NODE_PRIVATE_KEY_FILE,
            ],
        )?;
        // The contents of trust files, including private keys, never enter the receipt.
        let [anchor, certificate, ca_key, node_key] =
            TRUST_FILES.map(|name| EntryStamp::read(&path.join(name), false, false));
        Ok(Self {
            directory,
            pins,
            files: [anchor?, certificate?, ca_key?, node_key?],
        })
    }
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct EntryStamp {
    identity: EntryIdentity,
    bytes: u64,
    mode: u32,
    owner: (u32, u32),
    links: u64,
    modified: (i64, i64),
    changed: Option<(i64, i64)>,
}

impl EntryStamp {
    fn read(path: &Path, directory: bool, movable: bool) -> Result<Self, InitialSiteWriteError> {
        let metadata = entry_metadata(path, directory)?.ok_or_else(|| conflict(path))?;
        Ok(Self::from_metadata(&metadata, movable))
    }

    fn from_metadata(metadata: &Metadata, movable: bool) -> Self {
        Self {
            identity: EntryIdentity::from_metadata(metadata),
            bytes: metadata.len(),
            mode: metadata.mode(),
            owner: (metadata.uid(), metadata.gid()),
            links: metadata.nlink(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            // Rename can change ctime on the moved entry but not on its descendants.
            changed: (!movable).then(|| (metadata.ctime(), metadata.ctime_nsec())),
        }
    }

    fn digest(&self, path: &Path) -> Result<[u8; 32], InitialSiteWriteError> {
        // node.yaml itself moves before commit, so its digest detects in-place edits even if
        // the caller restored its original mtime. Never digest a substituted inode.
        let read_error = |error| storage_error("read staged node input", path, error);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(read_error)?;
        let metadata = file.metadata().map_err(read_error)?;
        if !metadata.is_file() || Self::from_metadata(&metadata, true) != *self {
            return Err(conflict(path));
        }
        let mut bytes = Vec::new();
        (&file)
            .take(self.bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(read_error)?;
        let after = file.metadata().map_err(read_error)?;
        if bytes.len() as u64 != self.bytes
            || Self::from_metadata(&after, false) != Self::from_metadata(&metadata, false)
        {
            return Err(conflict(path));
        }
        Ok(Sha256::digest(bytes).into())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
struct EntryIdentity {
    device: u64,
    inode: u64,
}

impl EntryIdentity {
    fn read(path: &Path, directory: bool) -> Result<Option<Self>, InitialSiteWriteError> {
        Ok(entry_metadata(path, directory)?
            .as_ref()
            .map(Self::from_metadata))
    }

    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

fn entry_metadata(path: &Path, directory: bool) -> Result<Option<Metadata>, InitialSiteWriteError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if if directory {
                metadata.is_dir()
            } else {
                metadata.is_file()
            } =>
        {
            Ok(Some(metadata))
        }
        Ok(_) => Err(conflict(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(storage_error("inspect site publication entry", path, error)),
    }
}

fn required_identity(path: &Path, directory: bool) -> Result<EntryIdentity, InitialSiteWriteError> {
    EntryIdentity::read(path, directory)?.ok_or_else(|| conflict(path))
}

fn ensure_only_entries(path: &Path, allowed: &[&str]) -> Result<(), InitialSiteWriteError> {
    for name in directory_names(path)? {
        if !allowed.iter().any(|entry| name == *entry) {
            return Err(conflict(&path.join(name)));
        }
    }
    Ok(())
}

fn directory_names(path: &Path) -> Result<Vec<std::ffi::OsString>, InitialSiteWriteError> {
    fs::read_dir(path)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect()
        })
        .map_err(|error| storage_error("inspect site publication directory", path, error))
}

fn rename(
    fs: &dyn DirectoryTransactionFileSystem,
    from: &Path,
    to: &Path,
) -> Result<(), InitialSiteWriteError> {
    fs.rename_noreplace(from, to)
        .map_err(|error| storage_error("move site publication entry without replacing", to, error))
}

fn check_directory(
    fs: &dyn DirectoryTransactionFileSystem,
    path: &Path,
) -> Result<(), InitialSiteWriteError> {
    fs.sync_directory(path)
        .map_err(|error| storage_error("sync site publication directory", path, error))
}

fn conflict(path: &Path) -> InitialSiteWriteError {
    InitialSiteWriteError::PublicationConflict {
        path: path.to_owned(),
    }
}
