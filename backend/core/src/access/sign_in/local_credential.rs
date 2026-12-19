//! The local credential as a client on the site's machine reads it: the secret a running site
//! publishes in its folder, with the management addresses it may be sent to.

use std::{net::SocketAddr, path::Path};

use dotcore_domain::deployment::secret::SecretValue;

use super::store::{AccessStore, AccessStoreError};

/// The credential a running site publishes for commands on its own machine, valid only at the
/// addresses it names.
#[derive(Debug)]
pub struct LocalCredential {
    credential: SecretValue,
    addresses: Vec<SocketAddr>,
}

impl LocalCredential {
    /// Reads the credential of the site at `site_root`: none while the site isn't running, and an
    /// error when the file can't be read, which only the site's owner can.
    pub fn read(site_root: &Path) -> Result<Option<Self>, AccessStoreError> {
        Ok(
            AccessStore::read_local_credential(site_root)?.map(|stored| Self {
                credential: SecretValue::new(stored.credential),
                addresses: stored.addresses,
            }),
        )
    }

    /// The secret to send as a bearer token.
    pub fn credential(&self) -> &SecretValue {
        &self.credential
    }

    /// The management addresses the credential may be sent to, and no others.
    pub fn addresses(&self) -> &[SocketAddr] {
        &self.addresses
    }
}
