//! Addresses of upstream model providers and sharing sites.
//!
//! An endpoint names one base URL or one sharing site. This module validates that choice,
//! defines the capability to reach a sharing site, and keeps addresses out of debug output.

use std::{fmt, future::Future, pin::Pin, time::Duration};

use dotcore_domain::deployment::secret::SecretValue;
use dotcore_proto::dotcore::model::v1::OpenAiCompatibleEndpointConfiguration;
use dotcore_site::validation::{EndpointProblem, check_upstream_endpoint};

use crate::access::{SHARE_VERSION, SHARE_VERSION_HEADER};

/// Where an upstream model's endpoint is: a base URL, or another Dotcore site's tailcat address.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum UpstreamEndpoint {
    /// An absolute HTTP(S) base URL, reached directly.
    BaseUrl(url::Url),

    /// Another Dotcore site's tailcat address, reached through a tunnel; its share entry point
    /// serves the friend's model.
    Tailcat(SecretValue),
}

impl UpstreamEndpoint {
    /// The endpoint a configuration names, when it passes the site's endpoint rule: its tailcat
    /// address when it has one, else its base URL.
    pub(crate) fn from_configuration(
        configuration: &OpenAiCompatibleEndpointConfiguration,
    ) -> Result<Self, InvalidEndpoint> {
        check_upstream_endpoint(configuration).map_err(InvalidEndpoint)?;
        if !configuration.tailcat_address.is_empty() {
            return Ok(Self::Tailcat(SecretValue::new(
                configuration.tailcat_address.clone(),
            )));
        }
        url::Url::parse(&configuration.base_url)
            .map(Self::BaseUrl)
            .map_err(|_| InvalidEndpoint(EndpointProblem::BaseUrl))
    }

    /// Whether the endpoint is another Dotcore site's share entry point.
    pub(crate) fn is_share(&self) -> bool {
        matches!(self, Self::Tailcat(_))
    }

    /// The headers each request to the endpoint carries besides its credential: the share entry
    /// point version for another Dotcore site.
    pub(crate) fn request_headers(&self) -> Vec<(&'static str, String)> {
        match self {
            Self::BaseUrl(_) => Vec::new(),
            Self::Tailcat(_) => vec![(SHARE_VERSION_HEADER, SHARE_VERSION.to_string())],
        }
    }
}

impl fmt::Debug for UpstreamEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::BaseUrl(_) => "UpstreamEndpoint::BaseUrl(<redacted>)",
            Self::Tailcat(_) => "UpstreamEndpoint::Tailcat(<redacted>)",
        })
    }
}

/// An endpoint configuration names no single valid endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("upstream endpoint {0}")]
pub(crate) struct InvalidEndpoint(pub(crate) EndpointProblem);

/// Reaches a sharing site through its tunnel, without knowing which models use it.
pub(crate) trait TunnelReach: Send + Sync {
    /// Gives the tunnel's loopback base URL. If the tunnel is still connecting, waits up to
    /// `connect_within` for it.
    fn reach<'a>(
        &'a self,
        address: &'a SecretValue,
        connect_within: Duration,
    ) -> TunnelReachFuture<'a>;

    /// Reaches the tunnel, waking its existing connection loop if it is backing off. The caller
    /// bounds the wait; dropping it does not stop the shared connection loop.
    fn refresh<'a>(&'a self, address: &'a SecretValue) -> TunnelReachFuture<'a>;
}

/// The pending result of reaching a sharing site through its tunnel.
pub(crate) type TunnelReachFuture<'a> =
    Pin<Box<dyn Future<Output = Result<url::Url, TunnelReachError>> + Send + 'a>>;

/// Why a sharing site's tunnel can't be reached now. It never names the address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum TunnelReachError {
    #[error("the tunnel to the sharing site is still connecting")]
    Connecting,

    #[error("the sharing site is offline")]
    Offline,

    #[error("the sharing site's tailcat address is invalid")]
    InvalidAddress,
}

#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeTunnel, FakeTunnelReach};

#[cfg(test)]
mod tests {
    use super::*;

    fn configuration(
        base_url: &str,
        tailcat_address: &str,
    ) -> OpenAiCompatibleEndpointConfiguration {
        OpenAiCompatibleEndpointConfiguration {
            base_url: base_url.to_owned(),
            allow_insecure_http: false,
            tailcat_address: tailcat_address.to_owned(),
        }
    }

    #[test]
    fn a_configuration_names_one_endpoint_whose_debug_hides_it() {
        let base =
            UpstreamEndpoint::from_configuration(&configuration("https://provider.example/v1", ""))
                .expect("base URL");
        let tailcat = UpstreamEndpoint::from_configuration(&configuration("", "tailcat-secret"))
            .expect("tailcat address");

        assert_eq!(
            base,
            UpstreamEndpoint::BaseUrl("https://provider.example/v1".parse().expect("URL"))
        );
        assert_eq!(
            tailcat,
            UpstreamEndpoint::Tailcat(SecretValue::new("tailcat-secret"))
        );
        assert_eq!(format!("{base:?}"), "UpstreamEndpoint::BaseUrl(<redacted>)");
        assert_eq!(
            format!("{tailcat:?}"),
            "UpstreamEndpoint::Tailcat(<redacted>)"
        );
        assert_eq!(
            UpstreamEndpoint::from_configuration(&configuration("https://a.example", "t")),
            Err(InvalidEndpoint(EndpointProblem::BothAddresses))
        );
        assert_eq!(
            UpstreamEndpoint::from_configuration(&configuration(" ", "")),
            Err(InvalidEndpoint(EndpointProblem::BaseUrl))
        );
        assert_eq!(
            UpstreamEndpoint::from_configuration(&configuration("not a url", "")),
            Err(InvalidEndpoint(EndpointProblem::BaseUrl))
        );
        assert_eq!(
            UpstreamEndpoint::from_configuration(&configuration("", " padded ")),
            Err(InvalidEndpoint(EndpointProblem::TailcatAddress))
        );
        assert_eq!(
            UpstreamEndpoint::from_configuration(&configuration("http://a.example", "")),
            Err(InvalidEndpoint(EndpointProblem::InsecureHttp))
        );
    }

    #[test]
    fn only_a_share_entry_point_gets_the_share_version_header() {
        let base = UpstreamEndpoint::BaseUrl("https://provider.example/v1".parse().expect("URL"));
        let tailcat = UpstreamEndpoint::Tailcat(SecretValue::new("address"));

        assert_eq!(base.request_headers(), Vec::new());
        assert_eq!(
            tailcat.request_headers(),
            vec![("dotcore-share-version", "1".to_owned())]
        );
        assert!(!base.is_share());
        assert!(tailcat.is_share());
    }
}

#[cfg(any(test, feature = "test-support"))]
mod fake {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use dotcore_domain::{deployment::secret::SecretValue, real_time};
    use tokio::sync::watch;

    use super::{TunnelReach, TunnelReachError, TunnelReachFuture};

    /// The state a test gives the tunnel to one tailcat address.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum FakeTunnel {
        /// Still connecting; a reach that may wait waits for the next state.
        Connecting,

        /// Connected, forwarding to this local base URL.
        Connected(url::Url),

        /// The sharing site can't be reached.
        Offline,

        /// The address names no sharing site.
        Invalid,
    }

    /// Test tunnels whose state is set per address. An unset address is offline.
    #[derive(Clone, Default)]
    pub struct FakeTunnelReach {
        tunnels: Arc<Mutex<BTreeMap<String, watch::Sender<FakeTunnel>>>>,
        reaches: Arc<AtomicUsize>,
        #[cfg(test)]
        refreshes: Arc<AtomicUsize>,
    }

    impl FakeTunnelReach {
        /// Sets the tunnel to `address`, waking reaches waiting on it.
        pub fn set(&self, address: &str, tunnel: FakeTunnel) {
            let mut tunnels = self.tunnels.lock().expect("fake tunnels");
            match tunnels.get(address) {
                Some(sender) => {
                    sender.send_replace(tunnel);
                }
                None => {
                    tunnels.insert(address.to_owned(), watch::channel(tunnel).0);
                }
            }
        }

        /// Counts every request to reach a tunnel.
        #[cfg(feature = "test-support")]
        pub fn reach_count(&self) -> usize {
            self.reaches.load(Ordering::Relaxed)
        }

        #[cfg(test)]
        pub(crate) fn refresh_count(&self) -> usize {
            self.refreshes.load(Ordering::Relaxed)
        }

        fn tunnel(&self, address: &str) -> watch::Receiver<FakeTunnel> {
            self.tunnels
                .lock()
                .expect("fake tunnels")
                .entry(address.to_owned())
                .or_insert_with(|| watch::channel(FakeTunnel::Offline).0)
                .subscribe()
        }
    }

    impl TunnelReach for FakeTunnelReach {
        fn reach<'a>(
            &'a self,
            address: &'a SecretValue,
            connect_within: Duration,
        ) -> TunnelReachFuture<'a> {
            self.reaches.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                let mut tunnel = self.tunnel(address.expose());
                // Waits on the tunnel's state changes, as a real tunnel reports its connection.
                let settled = real_time::bound(
                    connect_within,
                    tunnel.wait_for(|state| *state != FakeTunnel::Connecting),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .map(|state| state.clone());
                let state = settled.unwrap_or_else(|| tunnel.borrow().clone());
                match state {
                    FakeTunnel::Connected(url) => Ok(url),
                    FakeTunnel::Connecting => Err(TunnelReachError::Connecting),
                    FakeTunnel::Offline => Err(TunnelReachError::Offline),
                    FakeTunnel::Invalid => Err(TunnelReachError::InvalidAddress),
                }
            })
        }

        fn refresh<'a>(&'a self, address: &'a SecretValue) -> TunnelReachFuture<'a> {
            #[cfg(test)]
            self.refreshes.fetch_add(1, Ordering::Relaxed);
            self.reach(address, Duration::ZERO)
        }
    }
}
