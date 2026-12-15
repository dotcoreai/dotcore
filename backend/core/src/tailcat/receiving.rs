//! The receiving side of tailcat: one tunnel to each sharing site the site reaches, each behind a
//! loopback port its upstream requests go to.
//!
//! A tunnel opens on the first request for its address and keeps connecting while the sharing
//! site can't be reached. Once connected it checks the site at a fixed interval, and at once when
//! a connection through it fails, which also registers it again with a site that restarted. Its
//! loopback port refuses connections at once while the tunnel is down, and the tunnel closes once
//! nothing has reached through it for a while. Every tunnel uses the site's one receiving key.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use dotcore_domain::{deployment::secret::SecretValue, real_time, timing::SharingTiming};
use tailcat::{Client, PrivateKey};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, watch},
};
use tracing::{Instrument, debug, info, info_span, warn};

use super::{AbortOnDrop, Relays, SHARE_PORT, identity::IdentityFolder};
use crate::upstream_transport::{
    EndpointUnreachable, ReachFuture, UpstreamEndpoint, UpstreamTransport,
};

/// The site's tunnels to sharing sites, one per tailcat address; base URLs pass through as they
/// are. Clones share the tunnels.
#[derive(Clone)]
pub(crate) struct TailcatClients {
    shared: Arc<ClientsShared>,
}

impl TailcatClients {
    /// Tunnels keeping their key in the trust folder at `trust_root`, meeting sharing sites
    /// through `relays`.
    pub(crate) fn new(trust_root: PathBuf, relays: Relays, timing: SharingTiming) -> Self {
        Self {
            shared: Arc::new(ClientsShared {
                connection: Arc::new(Connection {
                    folder: IdentityFolder::new(trust_root),
                    relays,
                    timing,
                    key: tokio::sync::Mutex::new(None),
                }),
                tunnels: Mutex::new(HashMap::new()),
                next_tunnel: AtomicU64::new(1),
            }),
        }
    }

    /// The tunnel to `address`, opened now when the site has none.
    fn tunnel(
        &self,
        address: &SecretValue,
    ) -> std::io::Result<(watch::Receiver<TunnelState>, u16)> {
        let mut tunnels = self
            .shared
            .tunnels
            .lock()
            .unwrap_or_else(|tunnels| tunnels.into_inner());
        if let Some(tunnel) = tunnels.get(address.expose()) {
            *tunnel
                .last_reach
                .lock()
                .unwrap_or_else(|reach| reach.into_inner()) = Instant::now();
            return Ok((tunnel.state.clone(), tunnel.port));
        }
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(listener)?;
        let port = listener.local_addr()?.port();
        let id = self.shared.next_tunnel.fetch_add(1, Ordering::Relaxed);
        let (state, observed) = watch::channel(TunnelState::Connecting);
        let last_reach = Arc::new(Mutex::new(Instant::now()));
        let task = TunnelTask {
            id,
            address: address.clone(),
            connection: Arc::clone(&self.shared.connection),
            state,
            client: watch::channel(None).0,
            check: Arc::new(Notify::new()),
            last_reach: Arc::clone(&last_reach),
            tunnels: Arc::downgrade(&self.shared),
        };
        // Detached from the request's span, which the tunnel outlives.
        let span =
            info_span!(parent: None, "tailcat_tunnel", operation = "tailcat_tunnel", tunnel = id);
        info!(parent: &span, event_kind = "tailcat_tunnel_opened", "tunnel to a sharing site opened");
        tunnels.insert(
            address.expose().to_owned(),
            Tunnel {
                id,
                state: observed.clone(),
                port,
                last_reach,
                _task: AbortOnDrop(tokio::spawn(task.run(listener).instrument(span))),
            },
        );
        Ok((observed, port))
    }

    /// The site's receiving key, as sharing sites see it.
    #[cfg(test)]
    pub(super) async fn public_key(&self) -> [u8; 32] {
        self.shared
            .connection
            .key()
            .await
            .expect("receiving key")
            .public()
    }

    /// Reaches `endpoint` until its tunnel connects.
    #[cfg(test)]
    pub(crate) async fn wait_connected(&self, endpoint: &UpstreamEndpoint) -> url::Url {
        tokio::time::timeout(super::test_relay::WAIT_DEADLINE, async {
            loop {
                if let Ok(url) = self.reach(endpoint, Duration::from_millis(100)).await {
                    return url;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the tunnel connects")
    }

    /// The share entry point's answer through `endpoint`, tried again, `attempt` at most each
    /// time, until the tunnel and the sharing site serve it.
    #[cfg(test)]
    pub(super) async fn get_when_served(
        &self,
        endpoint: &UpstreamEndpoint,
        attempt: Duration,
    ) -> String {
        tokio::time::timeout(super::test_relay::WAIT_DEADLINE, async {
            loop {
                let url = self.wait_connected(endpoint).await;
                if let Ok(Some(answer)) =
                    tokio::time::timeout(attempt, super::test_relay::try_get(&url)).await
                {
                    return answer;
                }
            }
        })
        .await
        .expect("the sharing site answers through the tunnel")
    }

    /// The loopback port of the open tunnel to `address`, if any.
    #[cfg(test)]
    fn tunnel_port(&self, address: &str) -> Option<u16> {
        self.shared
            .tunnels
            .lock()
            .expect("tunnels")
            .get(address)
            .map(|tunnel| tunnel.port)
    }
}

impl UpstreamTransport for TailcatClients {
    fn reach<'a>(
        &'a self,
        endpoint: &'a UpstreamEndpoint,
        connect_within: Duration,
    ) -> ReachFuture<'a> {
        Box::pin(async move {
            let address = match endpoint {
                UpstreamEndpoint::BaseUrl(url) => return Ok(url.clone()),
                UpstreamEndpoint::Tailcat(address) => address,
            };
            let (mut state, port) = self.tunnel(address).map_err(|error| {
                warn!(
                    event_kind = "tailcat_tunnel_failed",
                    error = %error,
                    "tunnel to a sharing site could not open its loopback port"
                );
                EndpointUnreachable::Offline
            })?;
            let settled = real_time::bound(
                connect_within,
                state.wait_for(|state| *state != TunnelState::Connecting),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .map(|state| *state);
            match settled.unwrap_or_else(|| *state.borrow()) {
                TunnelState::Connected => Ok(format!("http://127.0.0.1:{port}/v1")
                    .parse()
                    .expect("loopback base URL")),
                TunnelState::Connecting => Err(EndpointUnreachable::Connecting),
                TunnelState::Offline => Err(EndpointUnreachable::Offline),
                TunnelState::Invalid => Err(EndpointUnreachable::InvalidAddress),
            }
        })
    }
}

/// Where a tunnel to a sharing site is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TunnelState {
    /// Its first connection attempt still runs.
    Connecting,

    /// The sharing site answers through it.
    Connected,

    /// The sharing site or the relay doesn't answer; it keeps trying.
    Offline,

    /// Its address names no sharing site; it never connects.
    Invalid,
}

struct ClientsShared {
    connection: Arc<Connection>,

    /// The open tunnels by tailcat address.
    tunnels: Mutex<HashMap<String, Tunnel>>,
    next_tunnel: AtomicU64,
}

/// What every tunnel connects with: the site's receiving key, the relays and the timing.
struct Connection {
    folder: IdentityFolder,
    relays: Relays,
    timing: SharingTiming,

    /// The receiving key once read or created.
    key: tokio::sync::Mutex<Option<PrivateKey>>,
}

impl Connection {
    async fn key(&self) -> anyhow::Result<PrivateKey> {
        let mut key = self.key.lock().await;
        if let Some(key) = key.as_ref() {
            return Ok(key.clone());
        }
        let read = self.folder.client_key().await?;
        *key = Some(read.clone());
        Ok(read)
    }
}

/// One open tunnel; dropping it closes the tunnel.
struct Tunnel {
    id: u64,
    state: watch::Receiver<TunnelState>,
    port: u16,
    last_reach: Arc<Mutex<Instant>>,
    _task: AbortOnDrop,
}

/// The background work of one tunnel: its connection and its loopback forwarder.
struct TunnelTask {
    id: u64,
    address: SecretValue,
    connection: Arc<Connection>,
    state: watch::Sender<TunnelState>,

    /// The connected client, while there is one.
    client: watch::Sender<Option<Arc<Client>>>,

    /// Asks for a check of the sharing site now.
    check: Arc<Notify>,
    last_reach: Arc<Mutex<Instant>>,
    tunnels: Weak<ClientsShared>,
}

impl TunnelTask {
    async fn run(self, listener: TcpListener) {
        tokio::select! {
            () = forward(listener, self.state.subscribe(), self.client.subscribe(), Arc::clone(&self.check)) => {}
            () = self.keep_connected() => {}
        }
    }

    /// Connects, then checks the sharing site until the tunnel has been idle long enough to close.
    async fn keep_connected(&self) {
        let timing = self.connection.timing;
        if tailcat::parse_addr(self.address.expose()).is_err() {
            self.state.send_replace(TunnelState::Invalid);
            warn!(
                event_kind = "tailcat_tunnel_invalid",
                "tunnel to a sharing site has an invalid address"
            );
        }
        let mut pause = timing.tunnel_retry.initial;
        let client = loop {
            if *self.state.borrow() != TunnelState::Invalid {
                match self.connect().await {
                    Ok(client) => break Arc::new(client),
                    Err(error) => {
                        self.publish(TunnelState::Offline);
                        debug!(
                            event_kind = "tailcat_tunnel_connect_failed",
                            error = format!("{error:#}"),
                            retry_in_ms = pause.as_millis(),
                            "tunnel to a sharing site could not connect; retrying"
                        );
                    }
                }
            }
            real_time::pause(pause).await;
            pause = pause.saturating_mul(2).min(timing.tunnel_retry.max);
            if self.close_when_idle() {
                return;
            }
        };
        self.client.send_replace(Some(Arc::clone(&client)));
        self.publish(TunnelState::Connected);
        loop {
            tokio::select! {
                () = real_time::pause(timing.tunnel_ping_interval) => {}
                () = self.check.notified() => {}
            }
            if self.close_when_idle() {
                return;
            }
            // A check also registers the tunnel again with a sharing site that restarted.
            let answered = client.ping().await.is_ok();
            self.publish(if answered {
                TunnelState::Connected
            } else {
                TunnelState::Offline
            });
        }
    }

    async fn connect(&self) -> anyhow::Result<Client> {
        let key = self.connection.key().await?;
        Client::connect(
            self.address.expose(),
            Some(key),
            self.connection.relays.map_url(),
        )
        .await
    }

    /// Publishes `state`, noting each change.
    fn publish(&self, state: TunnelState) {
        let previous = self.state.send_replace(state);
        if previous != state {
            info!(
                event_kind = "tailcat_tunnel_state",
                state = ?state,
                "tunnel to a sharing site changed state"
            );
        }
    }

    /// Closes this tunnel when nothing reached through it for the idle time; whether it closed.
    fn close_when_idle(&self) -> bool {
        let Some(shared) = self.tunnels.upgrade() else {
            return true;
        };
        let mut tunnels = shared
            .tunnels
            .lock()
            .unwrap_or_else(|tunnels| tunnels.into_inner());
        // Read under the tunnels' lock, so a request reaching it now keeps it open.
        let idle = self
            .last_reach
            .lock()
            .unwrap_or_else(|reach| reach.into_inner())
            .elapsed();
        if idle <= self.connection.timing.tunnel_idle {
            return false;
        }
        info!(
            event_kind = "tailcat_tunnel_closed",
            "tunnel to a sharing site closed: unused"
        );
        if tunnels
            .get(self.address.expose())
            .is_some_and(|tunnel| tunnel.id == self.id)
        {
            // Dropping the entry ends this task at its next pause.
            tunnels.remove(self.address.expose());
        }
        true
    }
}

/// Pipes each connection to `listener` through the tunnel to the share port, and refuses it at
/// once while the tunnel isn't connected. A failed dial asks for a check of the sharing site.
async fn forward(
    listener: TcpListener,
    state: watch::Receiver<TunnelState>,
    client: watch::Receiver<Option<Arc<Client>>>,
    check: Arc<Notify>,
) {
    let mut forwarding = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            Some(_) = forwarding.join_next(), if !forwarding.is_empty() => continue,
        };
        let socket = match accepted {
            Ok((socket, _)) => socket,
            Err(error) => {
                debug!(error = %error, "tunnel loopback port failed to accept");
                continue;
            }
        };
        let connected = *state.borrow() == TunnelState::Connected;
        let Some(client) = client.borrow().clone().filter(|_| connected) else {
            continue;
        };
        forwarding.spawn(pipe(socket, client, Arc::clone(&check)));
    }
}

async fn pipe(mut socket: TcpStream, client: Arc<Client>, check: Arc<Notify>) {
    match client.dial_tcp_port(SHARE_PORT).await {
        Ok(mut stream) => {
            let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
        }
        Err(error) => {
            debug!(
                event_kind = "tailcat_tunnel_dial_failed",
                error = format!("{error:#}"),
                "connection through a tunnel failed; checking the sharing site"
            );
            check.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use dotcore_domain::timing::Timing;
    use tokio::io::AsyncReadExt;

    use super::*;
    use crate::tailcat::test_relay::{LocalRelay, WAIT_DEADLINE};

    #[tokio::test]
    async fn base_urls_pass_through_without_a_tunnel() {
        let trust = tempfile::tempdir().expect("trust folder");
        let clients = clients(&trust, Relays::public(), Timing::test().sharing);
        let base = UpstreamEndpoint::BaseUrl("https://provider.example/v1".parse().expect("URL"));

        let reached = clients.reach(&base, Duration::ZERO).await;

        assert_eq!(
            reached.map(|url| url.to_string()),
            Ok("https://provider.example/v1".to_owned())
        );
        assert!(clients.shared.tunnels.lock().expect("tunnels").is_empty());
        assert!(!trust.path().join("tailcat-client.json").exists());
    }

    #[tokio::test]
    async fn an_offline_tunnel_answers_offline_and_refuses_connections_at_once() {
        let relay = LocalRelay::start().await;
        let address = relay.sharing_address();
        relay.set_online(false);
        let trust = tempfile::tempdir().expect("trust folder");
        let clients = clients(&trust, relay.relays(), Timing::test().sharing);
        let endpoint = UpstreamEndpoint::Tailcat(SecretValue::new(address.clone()));

        let first = clients.reach(&endpoint, WAIT_DEADLINE).await;
        let again = clients.reach(&endpoint, Duration::ZERO).await;
        let port = clients.tunnel_port(&address).expect("one tunnel");
        let mut refused = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .expect("loopback port");
        let mut received = Vec::new();
        let read = tokio::time::timeout(WAIT_DEADLINE, refused.read_to_end(&mut received))
            .await
            .expect("closed at once");

        assert_eq!(first, Err(EndpointUnreachable::Offline));
        assert_eq!(again, Err(EndpointUnreachable::Offline));
        assert!(read.is_err() || received.is_empty(), "{received:?}");
        assert_eq!(clients.shared.tunnels.lock().expect("tunnels").len(), 1);
    }

    #[tokio::test]
    async fn an_invalid_address_never_connects() {
        let trust = tempfile::tempdir().expect("trust folder");
        let clients = clients(&trust, Relays::public(), Timing::test().sharing);
        let endpoint = UpstreamEndpoint::Tailcat(SecretValue::new("not-an-address"));

        let reached = clients.reach(&endpoint, WAIT_DEADLINE).await;

        assert_eq!(reached, Err(EndpointUnreachable::InvalidAddress));
    }

    #[tokio::test]
    async fn an_unused_tunnel_closes() {
        let relay = LocalRelay::start().await;
        let address = relay.sharing_address();
        relay.set_online(false);
        let trust = tempfile::tempdir().expect("trust folder");
        let timing = SharingTiming {
            tunnel_idle: Duration::from_millis(100),
            ..Timing::test().sharing
        };
        let clients = clients(&trust, relay.relays(), timing);
        let endpoint = UpstreamEndpoint::Tailcat(SecretValue::new(address.clone()));

        let reached = clients.reach(&endpoint, Duration::ZERO).await;
        let opened = clients.tunnel_port(&address).is_some();
        tokio::time::timeout(WAIT_DEADLINE, async {
            while clients.tunnel_port(&address).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the unused tunnel closes");

        assert_eq!(reached, Err(EndpointUnreachable::Connecting));
        assert!(opened);
    }

    fn clients(trust: &tempfile::TempDir, relays: Relays, timing: SharingTiming) -> TailcatClients {
        TailcatClients::new(trust.path().to_owned(), relays, timing)
    }
}
