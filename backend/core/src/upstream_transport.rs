//! How the site reaches an upstream model endpoint: a base URL as it is, or another Dotcore site's
//! tailcat address through a tunnel the site keeps to it.
//!
//! Upstream verification and dispatch both ask this seam where each request goes, so a friend's
//! model is verified and served like any other upstream model; only how its endpoint is reached
//! differs. An endpoint never prints its address, since a base URL may embed a credential and a
//! tailcat address carries the tunnel's key.

use std::{fmt, future::Future, pin::Pin, time::Duration};

use dotcore_domain::deployment::secret::SecretValue;
use dotcore_proto::dotcore::model::v1::OpenAiCompatibleEndpointConfiguration;

use crate::access::{SHARE_VERSION, SHARE_VERSION_HEADER};

/// The future a reach returns.
pub(crate) type ReachFuture<'a> =
    Pin<Box<dyn Future<Output = Result<url::Url, EndpointUnreachable>> + Send + 'a>>;

/// Answers where requests to an upstream endpoint go now.
pub(crate) trait UpstreamTransport: Send + Sync {
    /// The base URL requests to `endpoint` go to now. For a tunnelled endpoint whose tunnel is
    /// still connecting, waits up to `connect_within` for it before answering.
    fn reach<'a>(
        &'a self,
        endpoint: &'a UpstreamEndpoint,
        connect_within: Duration,
    ) -> ReachFuture<'a>;
}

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
    /// The endpoint a configuration names: its tailcat address when it has one, else its base URL.
    pub(crate) fn from_configuration(
        configuration: &OpenAiCompatibleEndpointConfiguration,
    ) -> Result<Self, InvalidEndpoint> {
        match (
            configuration.base_url.trim().is_empty(),
            configuration.tailcat_address.trim().is_empty(),
        ) {
            (true, false) => Ok(Self::Tailcat(SecretValue::new(
                configuration.tailcat_address.clone(),
            ))),
            (false, true) => url::Url::parse(&configuration.base_url)
                .map(Self::BaseUrl)
                .map_err(|_| InvalidEndpoint::BaseUrl),
            _ => Err(InvalidEndpoint::Ambiguous),
        }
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
pub(crate) enum InvalidEndpoint {
    #[error("upstream endpoint needs exactly one of a base URL and a tailcat address")]
    Ambiguous,

    #[error("upstream endpoint base URL is invalid")]
    BaseUrl,
}

/// Why an endpoint can't be reached now. It never names the endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum EndpointUnreachable {
    #[cfg_attr(
        not(any(test, feature = "test-support")),
        expect(
            dead_code,
            reason = "reported by tailcat tunnels, faked in tests until they land"
        )
    )]
    #[error("the tunnel to the sharing site is still connecting")]
    Connecting,

    #[cfg_attr(
        not(any(test, feature = "test-support")),
        expect(
            dead_code,
            reason = "reported by tailcat tunnels, faked in tests until they land"
        )
    )]
    #[error("the sharing site is offline")]
    Offline,

    #[error("this site can't reach other sites over tailcat yet")]
    Unsupported,
}

/// The upstream transport of a site without a tailcat client: base URLs as they are, while every
/// tailcat address is unreachable.
// TODO: the tailcat client manager reaches tailcat addresses through its loopback forwarders.
pub(crate) struct NoTailcatTransport;

impl UpstreamTransport for NoTailcatTransport {
    fn reach<'a>(
        &'a self,
        endpoint: &'a UpstreamEndpoint,
        _connect_within: Duration,
    ) -> ReachFuture<'a> {
        Box::pin(async move {
            match endpoint {
                UpstreamEndpoint::BaseUrl(url) => Ok(url.clone()),
                UpstreamEndpoint::Tailcat(_) => Err(EndpointUnreachable::Unsupported),
            }
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeTailcatTransport, FakeTunnel};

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
        let base = UpstreamEndpoint::from_configuration(&configuration(
            "https://provider.example/v1?key=secret",
            "",
        ))
        .expect("base URL");
        let tailcat = UpstreamEndpoint::from_configuration(&configuration("", "tailcat-secret"))
            .expect("tailcat address");

        assert_eq!(
            base,
            UpstreamEndpoint::BaseUrl(
                "https://provider.example/v1?key=secret"
                    .parse()
                    .expect("URL")
            )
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
            Err(InvalidEndpoint::Ambiguous)
        );
        assert_eq!(
            UpstreamEndpoint::from_configuration(&configuration(" ", "")),
            Err(InvalidEndpoint::Ambiguous)
        );
        assert_eq!(
            UpstreamEndpoint::from_configuration(&configuration("not a url", "")),
            Err(InvalidEndpoint::BaseUrl)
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

    #[tokio::test]
    async fn without_tailcat_base_urls_pass_through_and_tailcat_addresses_are_unsupported() {
        let base = UpstreamEndpoint::BaseUrl("https://provider.example/v1".parse().expect("URL"));
        let tailcat = UpstreamEndpoint::Tailcat(SecretValue::new("address"));

        assert_eq!(
            NoTailcatTransport
                .reach(&base, Duration::ZERO)
                .await
                .expect("base URL")
                .as_str(),
            "https://provider.example/v1"
        );
        assert_eq!(
            NoTailcatTransport
                .reach(&tailcat, Duration::from_secs(30))
                .await,
            Err(EndpointUnreachable::Unsupported)
        );
    }
}

/// A transport whose tailcat tunnels a test opens and closes, each reaching a local base URL.
#[cfg(any(test, feature = "test-support"))]
mod fake {
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use dotcore_domain::real_time;
    use tokio::sync::watch;

    use super::{EndpointUnreachable, ReachFuture, UpstreamEndpoint, UpstreamTransport};

    /// The state a test gives the tunnel to one tailcat address.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum FakeTunnel {
        /// Still connecting; a reach that may wait waits for the next state.
        Connecting,

        /// Connected, forwarding to this local base URL.
        Connected(url::Url),

        /// The sharing site can't be reached.
        Offline,
    }

    /// An upstream transport for tests: base URLs as they are, and each tailcat address through
    /// the tunnel state the test sets; an address it never set is offline.
    #[derive(Clone, Default)]
    pub struct FakeTailcatTransport {
        tunnels: Arc<Mutex<BTreeMap<String, watch::Sender<FakeTunnel>>>>,
    }

    impl FakeTailcatTransport {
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

        fn tunnel(&self, address: &str) -> watch::Receiver<FakeTunnel> {
            self.tunnels
                .lock()
                .expect("fake tunnels")
                .entry(address.to_owned())
                .or_insert_with(|| watch::channel(FakeTunnel::Offline).0)
                .subscribe()
        }
    }

    impl UpstreamTransport for FakeTailcatTransport {
        fn reach<'a>(
            &'a self,
            endpoint: &'a UpstreamEndpoint,
            connect_within: Duration,
        ) -> ReachFuture<'a> {
            Box::pin(async move {
                let address = match endpoint {
                    UpstreamEndpoint::BaseUrl(url) => return Ok(url.clone()),
                    UpstreamEndpoint::Tailcat(address) => address.expose().to_owned(),
                };
                let mut tunnel = self.tunnel(&address);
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
                    FakeTunnel::Connecting => Err(EndpointUnreachable::Connecting),
                    FakeTunnel::Offline => Err(EndpointUnreachable::Offline),
                }
            })
        }
    }
}
