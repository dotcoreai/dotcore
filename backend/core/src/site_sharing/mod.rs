//! Private tunnels for model shares between Dotcore sites.
//!
//! The sharing site runs a tunnel server for its share entry point; the receiving site keeps
//! one tunnel per address behind a loopback port. Tunnel identities live with site trust state,
//! so addresses survive restarts. This module owns connections, not model selection or access.

mod identity;
mod receiving;
mod sharing;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_relay;

pub(crate) use receiving::TailcatClients;
pub(crate) use sharing::{SharingTask, TailcatServer};

/// The tunnel port a sharing site's share entry point listens on; both sides of a share use it.
const SHARE_PORT: u16 = 80;

/// The relays tunnels meet through: the public tailcat relays, unless a relay map names others.
#[derive(Clone, Debug, Default)]
pub struct Relays {
    map_url: Option<String>,
}

impl Relays {
    /// The public tailcat relays.
    pub(crate) fn public() -> Self {
        Self::default()
    }

    /// The relays the map at `url` lists.
    #[cfg(any(test, feature = "test-support"))]
    fn from_map(url: String) -> Self {
        Self { map_url: Some(url) }
    }

    fn map_url(&self) -> Option<&str> {
        self.map_url.as_deref()
    }
}

/// A background task that stops when its owner drops it.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
