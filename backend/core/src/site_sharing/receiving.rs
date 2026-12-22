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
    time::Duration,
};

use dotcore_domain::{
    clock::Clock,
    deployment::secret::SecretValue,
    diagnostic::diagnostic_chain,
    real_time,
    timing::{RetrySchedule, SharingTiming},
};
use tailcat::{Client, ConnInfo, PrivateKey};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, oneshot, watch},
    time::Instant,
};
use tracing::{Instrument, debug, info, info_span, warn};

use super::{AbortOnDrop, Relays, SHARE_PORT, identity::IdentityFolder};
use crate::upstream_endpoint::{TunnelReach, TunnelReachError, TunnelReachFuture};

/// The site's tunnels to sharing sites, one per tailcat address. Clones share the tunnels.
#[derive(Clone)]
pub(crate) struct TailcatClients {
    shared: Arc<ClientsShared>,
}

impl TailcatClients {
    /// Tunnels keeping their key in the trust folder at `trust_root`, meeting sharing sites
    /// through `relays`, and timing their idleness on `clock`.
    pub(crate) fn new(
        trust_root: PathBuf,
        relays: Relays,
        timing: SharingTiming,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            shared: Arc::new(ClientsShared {
                connection: Arc::new(Connection {
                    folder: IdentityFolder::new(trust_root),
                    relays,
                    timing,
                    clock,
                    key: tokio::sync::Mutex::new(None),
                }),
                tunnels: Mutex::new(HashMap::new()),
                next_tunnel: AtomicU64::new(1),
            }),
        }
    }

    /// The tunnel to `address`, opened now when the site has none.
    ///
    /// The tunnel is reached through a loopback port that any process on the host can connect to,
    /// and its connections count against the sharing site's limit for this site's key. Hosts are
    /// trusted to run only their own users and apps, so a local process holding connections open
    /// can crowd out this site's requests; the share token still protects the model itself.
    fn tunnel(&self, address: &SecretValue) -> Result<TunnelReachHandle, TunnelReachError> {
        let mut tunnels = self
            .shared
            .tunnels
            .lock()
            .unwrap_or_else(|tunnels| tunnels.into_inner());
        if let Some(tunnel) = tunnels.get(address.expose()) {
            *tunnel
                .last_reach
                .lock()
                .unwrap_or_else(|reach| reach.into_inner()) = self.shared.connection.clock.now();
            return Ok(tunnel.reach.clone());
        }
        let (listener, port) = loopback_listener().map_err(|error| {
            warn!(
                event_kind = "tailcat_tunnel_failed",
                error = %diagnostic_chain(&error),
                "tunnel to a sharing site could not open its loopback port"
            );
            TunnelReachError::Offline
        })?;
        let id = self.shared.next_tunnel.fetch_add(1, Ordering::Relaxed);
        let (state, observed) = watch::channel(TunnelState::Connecting);
        let reach = TunnelReachHandle {
            state: observed,
            port,
            reconnect: Arc::new(Mutex::new(Reconnect::default())),
        };
        let last_reach = Arc::new(Mutex::new(self.shared.connection.clock.now()));
        let task = TunnelTask {
            id,
            address: address.clone(),
            connection: Arc::clone(&self.shared.connection),
            state,
            client: watch::channel(None).0,
            check: Arc::new(Notify::new()),
            reconnect: Arc::clone(&reach.reconnect),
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
                reach: reach.clone(),
                last_reach,
                _task: AbortOnDrop(tokio::spawn(task.run(listener).instrument(span))),
            },
        );
        Ok(reach)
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

    /// Reaches the sharing site at `address` until its tunnel connects.
    #[cfg(test)]
    pub(crate) async fn wait_connected(&self, address: &SecretValue) -> url::Url {
        tokio::time::timeout(super::test_relay::WAIT_DEADLINE, async {
            loop {
                if let Ok(url) = self.reach(address, Duration::from_millis(100)).await {
                    return url;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the tunnel connects")
    }

    /// The share entry point's answer through the tunnel to `address`, tried for `attempt` each
    /// time, until the tunnel and the sharing site serve it.
    #[cfg(test)]
    pub(super) async fn get_when_served(&self, address: &SecretValue, attempt: Duration) -> String {
        tokio::time::timeout(super::test_relay::WAIT_DEADLINE, async {
            loop {
                let url = self.wait_connected(address).await;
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
            .map(|tunnel| tunnel.reach.port)
    }
}

impl TunnelReach for TailcatClients {
    fn reach<'a>(
        &'a self,
        address: &'a SecretValue,
        connect_within: Duration,
    ) -> TunnelReachFuture<'a> {
        Box::pin(async move {
            let mut tunnel = self.tunnel(address)?;
            let _ = real_time::bound(
                connect_within,
                tunnel
                    .state
                    .wait_for(|state| *state != TunnelState::Connecting),
            )
            .await;
            tunnel.base_url()
        })
    }

    fn refresh<'a>(&'a self, address: &'a SecretValue) -> TunnelReachFuture<'a> {
        Box::pin(async move {
            let mut tunnel = self.tunnel(address)?;
            let state = *tunnel.state.borrow_and_update();
            if state == TunnelState::Offline {
                let connection = &self.shared.connection;
                tunnel.reconnect.lock().expect("reconnect gate").request(
                    connection.clock.now(),
                    connection.timing.tunnel_retry.initial,
                );
            }
            if matches!(state, TunnelState::Connecting | TunnelState::Offline) {
                tunnel
                    .state
                    .changed()
                    .await
                    .map_err(|_| TunnelReachError::Offline)?;
            }
            tunnel.base_url()
        })
    }
}

#[derive(Clone)]
struct TunnelReachHandle {
    state: watch::Receiver<TunnelState>,
    port: u16,
    reconnect: Arc<Mutex<Reconnect>>,
}

impl TunnelReachHandle {
    fn base_url(&self) -> Result<url::Url, TunnelReachError> {
        match *self.state.borrow() {
            TunnelState::Connected => Ok(format!("http://127.0.0.1:{}/v1", self.port)
                .parse()
                .expect("loopback base URL")),
            TunnelState::Connecting => Err(TunnelReachError::Connecting),
            TunnelState::Offline => Err(TunnelReachError::Offline),
            TunnelState::Invalid => Err(TunnelReachError::InvalidAddress),
        }
    }
}

/// Lets an early check interrupt one pause, but never queues an extra attempt while one runs.
#[derive(Default)]
struct Reconnect {
    pending: Option<oneshot::Sender<()>>,
    next_request_at: Option<Instant>,
}

impl Reconnect {
    fn arm(&mut self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        self.pending = Some(sender);
        receiver
    }

    fn disarm(&mut self) {
        self.pending = None;
    }

    fn request(&mut self, now: Instant, cooldown: Duration) {
        if self.next_request_at.is_some_and(|deadline| now < deadline) {
            return;
        }
        if let Some(sender) = self.pending.take()
            && sender.send(()).is_ok()
        {
            self.next_request_at = Some(now + cooldown);
        }
    }
}

fn loopback_listener() -> std::io::Result<(TcpListener, u16)> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let listener = TcpListener::from_std(listener)?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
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
    clock: Arc<dyn Clock>,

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
    reach: TunnelReachHandle,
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
    reconnect: Arc<Mutex<Reconnect>>,
    last_reach: Arc<Mutex<Instant>>,
    tunnels: Weak<ClientsShared>,
}

impl TunnelTask {
    async fn run(self, listener: TcpListener) {
        let forwarding = forward(
            listener,
            self.state.subscribe(),
            self.client.subscribe(),
            Arc::clone(&self.check),
        );
        tokio::select! {
            () = forwarding => {}
            () = self.keep_connected() => {}
        }
    }

    /// Connects, then checks the sharing site until the tunnel has been idle long enough to close.
    async fn keep_connected(&self) {
        let timing = self.connection.timing;
        let clock = &self.connection.clock;
        if refused_for_good(&self.address) {
            self.publish(TunnelState::Invalid);
            warn!(
                event_kind = "tailcat_tunnel_invalid",
                "tunnel to a sharing site has an invalid address"
            );
            // Nothing to connect to: the tunnel only waits until it is unused.
            loop {
                clock.sleep(timing.tunnel_ping_interval).await;
                if self.close_when_idle() {
                    return;
                }
            }
        }
        let mut retry = RetrySchedule::new(timing.tunnel_retry);
        let client = loop {
            let pause = retry.next(None);
            let error = match self.connect().await {
                Ok(client) => break Arc::new(client),
                Err(error) => error,
            };
            let wake = self.reconnect.lock().expect("reconnect gate").arm();
            self.publish(TunnelState::Offline);
            debug!(
                event_kind = "tailcat_tunnel_connect_failed",
                error = %diagnostic_chain(&*error),
                retry_in_ms = pause.as_millis(),
                "tunnel to a sharing site could not connect; retrying"
            );
            tokio::select! {
                () = clock.sleep(pause) => {}
                _ = wake => {}
            }
            self.reconnect.lock().expect("reconnect gate").disarm();
            if self.close_when_idle() {
                return;
            }
        };
        self.client.send_replace(Some(Arc::clone(&client)));
        let mut wake = self.reconnect.lock().expect("reconnect gate").arm();
        self.publish(TunnelState::Connected);
        loop {
            tokio::select! {
                () = clock.sleep(timing.tunnel_ping_interval) => {}
                () = self.check.notified() => {}
                _ = &mut wake => {}
            }
            self.reconnect.lock().expect("reconnect gate").disarm();
            if self.close_when_idle() {
                return;
            }
            // A check also registers the tunnel again with a sharing site that restarted.
            let answered = client.ping().await.is_ok();
            wake = self.reconnect.lock().expect("reconnect gate").arm();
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
        let last_reach = *self
            .last_reach
            .lock()
            .unwrap_or_else(|reach| reach.into_inner());
        let idle = self
            .connection
            .clock
            .now()
            .saturating_duration_since(last_reach);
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
                debug!(error = %diagnostic_chain(&error), "tunnel loopback port failed to accept");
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

/// Whether tailcat refuses `address` whatever the network: it doesn't parse, lacks a disco or
/// server key, or names other than one relay region (a region id alone resolves to one).
fn refused_for_good(address: &SecretValue) -> bool {
    let Ok(info) = tailcat::parse_addr(address.expose()) else {
        return true;
    };
    let ConnInfo {
        server_public,
        server_disco_public,
        region,
        region_id,
        ..
    } = info;
    let one_region = region.len() == 1 || (region.is_empty() && region_id != 0);

    server_disco_public.is_none_or(|key| key == [0; 32]) || server_public == [0; 32] || !one_region
}

async fn pipe(mut socket: TcpStream, client: Arc<Client>, check: Arc<Notify>) {
    match client.dial_tcp_port(SHARE_PORT).await {
        Ok(mut stream) => {
            let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
        }
        Err(error) => {
            debug!(
                event_kind = "tailcat_tunnel_dial_failed",
                error = %diagnostic_chain(&*error),
                "connection through a tunnel failed; checking the sharing site"
            );
            check.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use dotcore_domain::{
        clock::{ManualClock, SystemClock},
        timing::Timing,
    };
    use tokio::io::AsyncReadExt;

    use super::*;
    use crate::site_sharing::test_relay::{LocalRelay, WAIT_DEADLINE};

    #[tokio::test]
    async fn an_offline_tunnel_answers_offline_and_refuses_connections_at_once() {
        let relay = LocalRelay::start().await;
        let address = relay.sharing_address();
        relay.set_online(false);
        let trust = tempfile::tempdir().expect("trust folder");
        let clients = clients(&trust, relay.relays(), Timing::test().sharing);
        let secret_address = SecretValue::new(address.clone());

        let first = clients.reach(&secret_address, WAIT_DEADLINE).await;
        let again = clients.reach(&secret_address, Duration::ZERO).await;
        let port = clients.tunnel_port(&address).expect("one tunnel");
        let mut refused = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .expect("loopback port");
        let mut received = Vec::new();
        let read = tokio::time::timeout(WAIT_DEADLINE, refused.read_to_end(&mut received))
            .await
            .expect("closed at once");

        assert_eq!(first, Err(TunnelReachError::Offline));
        assert_eq!(again, Err(TunnelReachError::Offline));
        assert!(read.is_err() || received.is_empty(), "{received:?}");
        assert_eq!(clients.shared.tunnels.lock().expect("tunnels").len(), 1);
    }

    #[tokio::test]
    async fn an_invalid_address_never_connects() {
        let trust = tempfile::tempdir().expect("trust folder");
        let clients = clients(&trust, Relays::public(), Timing::test().sharing);
        let secret_address = SecretValue::new("not-an-address");

        let reached = clients.reach(&secret_address, WAIT_DEADLINE).await;

        assert_eq!(reached, Err(TunnelReachError::InvalidAddress));
    }

    #[test]
    fn a_reconnect_request_only_wakes_one_pause_and_respects_the_address_cooldown() {
        let now = Instant::now();
        let cooldown = Timing::test().sharing.tunnel_retry.initial;
        let mut reconnect = Reconnect::default();
        let mut first_pause = reconnect.arm();
        reconnect.request(now, cooldown);
        assert_eq!(first_pause.try_recv(), Ok(()));

        reconnect.request(now, cooldown);
        let mut next_pause = reconnect.arm();
        reconnect.request(now, cooldown);
        assert_eq!(
            next_pause.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        reconnect.request(now + cooldown, cooldown);
        assert_eq!(next_pause.try_recv(), Ok(()));
    }

    #[test]
    fn addresses_tailcat_refuses_for_good_are_invalid() {
        let relay_region = tailcat::Region {
            region_id: 1,
            ..tailcat::Region::default()
        };
        let valid = || tailcat::ConnInfo {
            region: vec![relay_region.clone()],
            ..tailcat::ConnInfo::for_key(&tailcat::PrivateKey::new())
        };
        let cases = [
            ("valid", valid(), false),
            (
                "no disco key",
                tailcat::ConnInfo {
                    server_disco_public: None,
                    ..valid()
                },
                true,
            ),
            (
                "zero server key",
                tailcat::ConnInfo {
                    server_public: [0; 32],
                    ..valid()
                },
                true,
            ),
            (
                "two regions",
                tailcat::ConnInfo {
                    region: vec![relay_region.clone(), relay_region.clone()],
                    ..valid()
                },
                true,
            ),
            (
                "no region and no region id",
                tailcat::ConnInfo {
                    region: Vec::new(),
                    ..valid()
                },
                true,
            ),
            (
                "a region id to resolve",
                tailcat::ConnInfo {
                    region: Vec::new(),
                    region_id: -1,
                    ..valid()
                },
                false,
            ),
        ];

        for (name, info, refused) in cases {
            let address = SecretValue::new(info.addr().expect("address"));

            assert_eq!(refused_for_good(&address), refused, "{name}");
        }
        assert!(refused_for_good(&SecretValue::new("not-an-address")));
    }

    #[tokio::test]
    async fn an_address_tailcat_refuses_for_good_is_invalid_not_offline() {
        let relay = LocalRelay::start().await;
        let mut info = tailcat::parse_addr(&relay.sharing_address()).expect("address");
        info.server_public = [0; 32];
        let address = info.addr().expect("address");
        let trust = tempfile::tempdir().expect("trust folder");
        let clients = clients(&trust, relay.relays(), Timing::test().sharing);
        let secret_address = SecretValue::new(address);

        let reached = clients.reach(&secret_address, WAIT_DEADLINE).await;

        assert_eq!(reached, Err(TunnelReachError::InvalidAddress));
    }

    #[tokio::test]
    async fn an_unused_tunnel_closes_when_the_backend_clock_passes_the_idle_time() {
        let relay = LocalRelay::start().await;
        let address = relay.sharing_address();
        relay.set_online(false);
        let trust = tempfile::tempdir().expect("trust folder");
        let clock = ManualClock::new();
        let timing = SharingTiming {
            tunnel_idle: Duration::from_secs(3600),
            ..Timing::test().sharing
        };
        let clients = clients_on(&trust, relay.relays(), timing, Arc::new(clock.clone()));
        let secret_address = SecretValue::new(address.clone());

        let reached = clients.reach(&secret_address, Duration::ZERO).await;
        let opened = clients.tunnel_port(&address).is_some();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let open_before = clients.tunnel_port(&address).is_some();
        clock.advance(Duration::from_secs(3601));
        tokio::time::timeout(WAIT_DEADLINE, async {
            while clients.tunnel_port(&address).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the unused tunnel closes");

        assert_eq!(reached, Err(TunnelReachError::Connecting));
        assert!(opened);
        assert!(open_before);
    }

    fn clients(trust: &tempfile::TempDir, relays: Relays, timing: SharingTiming) -> TailcatClients {
        clients_on(trust, relays, timing, Arc::new(SystemClock))
    }

    fn clients_on(
        trust: &tempfile::TempDir,
        relays: Relays,
        timing: SharingTiming,
        clock: Arc<dyn Clock>,
    ) -> TailcatClients {
        TailcatClients::new(trust.path().to_owned(), relays, timing, clock)
    }
}
