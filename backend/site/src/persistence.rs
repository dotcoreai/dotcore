//! Atomic publication of the manager's site declaration.
//!
//! A failed replacement leaves the previous declaration in place. A failure to confirm a
//! replacement is distinct: the new declaration may be visible without being durable.

use std::path::Path;

use crate::atomic::{self, AtomicError, FileSystem, StdFileSystem};

pub(crate) trait SiteFileWriter: Send + Sync {
    fn filesystem(&self) -> &dyn FileSystem {
        &StdFileSystem
    }

    fn replace(&self, path: &Path, contents: &str) -> Result<(), SiteStorageError> {
        atomic::persist_bytes(self.filesystem(), path, contents.as_bytes()).map_err(|error| {
            match error {
                // A rename error can arrive after the entry changed. Membership must then
                // restore the accepted site just as it does after an unconfirmed directory sync.
                AtomicError::Storage(source)
                    if std::fs::read(path).is_ok_and(|bytes| bytes == contents.as_bytes()) =>
                {
                    SiteStorageError::OutcomeUncertain(source)
                }
                AtomicError::Storage(source) => SiteStorageError::Storage(source),
                AtomicError::OutcomeUncertain(source) => SiteStorageError::OutcomeUncertain(source),
            }
        })
    }
}

pub(crate) struct AtomicSiteFileWriter;

impl SiteFileWriter for AtomicSiteFileWriter {}

#[derive(Debug, thiserror::Error)]
pub enum SiteStorageError {
    #[error("site storage failed: {0}")]
    Storage(#[source] anyhow::Error),

    #[error("site storage outcome is uncertain: {0}")]
    OutcomeUncertain(#[source] anyhow::Error),
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::{AtomicSiteFileWriter, SiteFileWriter};

    #[test]
    fn replacement_creates_an_owner_only_site_file() {
        let directory = dotcore_domain::test_support::canonical_temp_dir().join(format!(
            "dotcore-site-permissions-{}",
            dotcore_domain::test_support::unique_suffix()
        ));
        std::fs::create_dir(&directory).expect("fixture directory");
        let path = directory.join("site.yaml");
        AtomicSiteFileWriter
            .replace(&path, "siteId: site-one\n")
            .expect("atomic replacement");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("site metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        std::fs::remove_dir_all(directory).expect("fixture cleanup");
    }
}
