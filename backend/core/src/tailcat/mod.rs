//! Tailcat tunnels between Dotcore sites, which model shares travel over: account-less WireGuard
//! tunnels that connect directly when the networks allow it and through a relay otherwise.
//!
//! The sharing side runs one tunnel server per site while the site has an active share, and hands
//! its connections to the share entry point. The receiving side keeps one tunnel to each sharing
//! site it reaches, behind a loopback port its upstream requests go to. Tunnel identities live
//! with the site's trust state, so a site's address stays the same across restarts; nothing
//! contacts a relay before sharing is used, and no tunnel type leaves this module.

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
