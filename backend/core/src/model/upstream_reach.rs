//! Resolves upstream model endpoints for verification and dispatch.
//!
//! Provider URLs are used as configured. A friend's model goes through the receiving site's
//! tunnel, so callers share the connection without managing its lifecycle.

use std::{sync::Arc, time::Duration};

use crate::upstream_endpoint::{TunnelReach, TunnelReachError, UpstreamEndpoint};

/// Resolves configured endpoints to the base URL their HTTP requests go to.
#[derive(Clone)]
pub(crate) struct UpstreamReach {
    tunnels: Arc<dyn TunnelReach>,
}

impl UpstreamReach {
    pub(crate) fn new(tunnels: Arc<dyn TunnelReach>) -> Self {
        Self { tunnels }
    }

    /// Returns the provider URL as it is, or reaches the sharing site's tunnel. It waits up to
    /// `connect_within` only if that tunnel is still connecting.
    pub(crate) async fn reach(
        &self,
        endpoint: &UpstreamEndpoint,
        connect_within: Duration,
    ) -> Result<url::Url, TunnelReachError> {
        match endpoint {
            UpstreamEndpoint::BaseUrl(url) => Ok(url.clone()),
            UpstreamEndpoint::Tailcat(address) => self.tunnels.reach(address, connect_within).await,
        }
    }

    /// Reaches an endpoint for an early transport recheck, letting a tunnel skip its retry pause.
    pub(crate) async fn refresh(
        &self,
        endpoint: &UpstreamEndpoint,
    ) -> Result<url::Url, TunnelReachError> {
        match endpoint {
            UpstreamEndpoint::BaseUrl(url) => Ok(url.clone()),
            UpstreamEndpoint::Tailcat(address) => self.tunnels.refresh(address).await,
        }
    }

    /// Resolves provider URLs normally and treats every sharing site as offline.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::new(Arc::new(
            crate::upstream_endpoint::FakeTunnelReach::default(),
        ))
    }
}
