//! Where a share string's tailcat address comes from.
//!
//! The sharing site's tailcat address makes its share entry point reachable from a receiving site.
//! Creating a share reads it through this seam, so the access manager never depends on the tunnel
//! that owns the address.

use std::{future::Future, pin::Pin};

use dotcore_domain::deployment::secret::SecretValue;

/// The future an address read returns.
pub(crate) type AddressFuture<'a> =
    Pin<Box<dyn Future<Output = anyhow::Result<SecretValue>> + Send + 'a>>;

/// Supplies this site's tailcat address, a credential since it carries the tunnel's key.
pub(crate) trait ShareAddressSource: Send + Sync {
    /// Returns the address a receiving site dials, or why the site can't share yet.
    fn address(&self) -> AddressFuture<'_>;
}

/// The address source of a site without a tailcat transport: every share creation is refused.
// TODO: the tailcat transport supplies the site's address.
pub(crate) struct NoShareAddress;

impl ShareAddressSource for NoShareAddress {
    fn address(&self) -> AddressFuture<'_> {
        Box::pin(async { Err(anyhow::anyhow!("this site has no tailcat transport")) })
    }
}

/// An address source answering one fixed address, for tests.
#[cfg(test)]
pub(crate) struct FixedShareAddress(pub(crate) &'static str);

#[cfg(test)]
impl ShareAddressSource for FixedShareAddress {
    fn address(&self) -> AddressFuture<'_> {
        let address = SecretValue::new(self.0);
        Box::pin(async move { Ok(address) })
    }
}
