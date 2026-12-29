//! Local management credentials for clients on the site's machine.
//!
//! The manager publishes a fresh credential in the site's private access folder after binding
//! its listeners. Clients send it only to the recorded management addresses. The manager removes
//! the file on clean shutdown; if cleanup fails, the next start replaces it.

use std::{net::SocketAddr, path::Path};

use dotcore_domain::deployment::secret::SecretValue;

use super::store::{AccessStore, AccessStoreError};

/// A manager's local credential and the addresses clients may send it to.
#[derive(Debug)]
pub struct LocalCredential {
    credential: SecretValue,
    addresses: Vec<SocketAddr>,
    inference_addresses: Vec<SocketAddr>,
}

impl LocalCredential {
    /// Reads the site's published credential without creating any files or directories. An absent
    /// credential returns none; an unreadable or unsafe access entry returns an error.
    pub fn read(site_root: &Path) -> Result<Option<Self>, AccessStoreError> {
        Ok(
            AccessStore::read_local_credential(site_root)?.map(|stored| Self {
                credential: SecretValue::new(stored.credential),
                addresses: stored.addresses,
                inference_addresses: stored.inference_addresses,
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

    /// The site's bound direct inference addresses a local process may use.
    pub fn inference_addresses(&self) -> &[SocketAddr] {
        &self.inference_addresses
    }
}
