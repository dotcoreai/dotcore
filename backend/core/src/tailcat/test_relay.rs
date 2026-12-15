//! A tailcat relay on the test host, so tunnel tests never use public relays, with a switch that
//! takes its network away and back.
//!
//! The relay map is served over loopback HTTP and lists one region whose relay sits behind a
//! gate: while the network is off, the gate and the map refuse every connection and cut the open
//! ones. The relay counts the connections it carries, so a test can tell its sites met here, and
//! sends a test's own requests to a sharing site through a tunnel of their own. A test share entry
//! point answers each request with a fixed body.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use dotcore_domain::real_time;
use tailcat::{Client, Region, derp::LocalRelayGuard, protocol::DerpMap};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
};

use super::{AbortOnDrop, Relays};

/// Bounds each wait on a tunnel: a tunnel's own checks wait up to 10 s, and a dial up to 20 s.
pub(crate) const WAIT_DEADLINE: Duration = Duration::from_secs(45);

/// A relay on loopback behind a network switch.
pub struct LocalRelay {
    /// The network switch; the gate and the map stop at once when it drops.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only unit tests turn the network off")
    )]
    online: watch::Sender<bool>,

    map_url: String,
    connections: Arc<AtomicUsize>,

    /// The relay's region, which a sharing site's address names.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only unit tests build addresses here")
    )]
    region: Region,

    _relay: LocalRelayGuard,
    _gate: AbortOnDrop,
    _map: AbortOnDrop,
}

impl LocalRelay {
    /// Starts the relay, with the network on.
    pub async fn start() -> Self {
        let (mut region, relay) = tailcat::derp::start_local_relay()
            .await
            .expect("local relay");
        let relay_port = u16::try_from(region.nodes[0].derp_port).expect("relay port");
        let online = watch::channel(true).0;
        let gate = TcpListener::bind("127.0.0.1:0").await.expect("relay gate");
        region.nodes[0].derp_port = i32::from(gate.local_addr().expect("gate address").port());
        let map = DerpMap {
            regions: BTreeMap::from([(region.region_id, region.clone())]),
        };
        let map = serde_json::to_string(&map).expect("relay map");
        let map_listener = TcpListener::bind("127.0.0.1:0").await.expect("relay map");
        let map_url = format!(
            "http://{}/derpmap.json",
            map_listener.local_addr().expect("map address")
        );
        let connections = Arc::new(AtomicUsize::new(0));
        Self {
            _gate: AbortOnDrop(tokio::spawn(run_gate(
                gate,
                relay_port,
                online.subscribe(),
                Arc::clone(&connections),
            ))),
            _map: AbortOnDrop(tokio::spawn(serve_map(
                map_listener,
                map,
                online.subscribe(),
            ))),
            online,
            map_url,
            connections,
            region,
            _relay: relay,
        }
    }

    /// The relays tunnels use to meet here.
    pub fn relays(&self) -> Relays {
        Relays::from_map(self.map_url.clone())
    }

    /// How many connections the relay has carried.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Sends `request` to `port` of the sharing site at `address` through a new tunnel meeting
    /// here, and returns everything the site answers before it closes the connection. None when
    /// the site takes no connection on that port.
    pub async fn request(&self, address: &str, port: u16, request: &[u8]) -> Option<Vec<u8>> {
        // A first handshake through the relay may go unanswered, so connecting tries again, as
        // the receiving side's tunnels do.
        let client = real_time::bound(WAIT_DEADLINE, async {
            loop {
                if let Ok(client) = Client::connect(address, None, Some(&self.map_url)).await {
                    return client;
                }
                real_time::pause(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("tunnel to the sharing site connects in time");
        let answer = match client.dial_tcp_port(port).await {
            Ok(mut stream) => {
                stream.write_all(request).await.expect("request sent");
                let mut answer = Vec::new();
                real_time::bound(WAIT_DEADLINE, stream.read_to_end(&mut answer))
                    .await
                    .expect("answer in time")
                    .expect("answer read");
                Some(answer)
            }
            Err(_) => None,
        };
        client.close().await;
        answer
    }

    /// Turns the network on or off; turning it off cuts the open relay connections.
    #[cfg(test)]
    pub(crate) fn set_online(&self, online: bool) {
        self.online.send_replace(online);
    }

    /// The address of a sharing site that meets here but never runs.
    #[cfg(test)]
    pub(crate) fn sharing_address(&self) -> String {
        tailcat::ConnInfo {
            preshared_key: Some([7; 32]),
            region: vec![self.region.clone()],
            region_id: -1,
            ..tailcat::ConnInfo::for_key(&tailcat::PrivateKey::new())
        }
        .addr()
        .expect("address")
    }
}

#[cfg(test)]
pub(crate) use entry_point::{get, serving_entry_point, try_get};

async fn read_head<S>(stream: &mut S) -> Option<()>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0; 1];
        if stream.read(&mut byte).await.ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    Some(())
}

/// Pipes each connection to the relay while the network is on, counting them.
async fn run_gate(
    gate: TcpListener,
    relay_port: u16,
    online: watch::Receiver<bool>,
    connections: Arc<AtomicUsize>,
) {
    let mut piping = tokio::task::JoinSet::new();
    loop {
        let Ok((mut socket, _)) = gate.accept().await else {
            continue;
        };
        if !*online.borrow() {
            continue;
        }
        connections.fetch_add(1, Ordering::SeqCst);
        let mut online = online.clone();
        piping.spawn(async move {
            let Ok(mut relay) = TcpStream::connect(("127.0.0.1", relay_port)).await else {
                return;
            };
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut socket, &mut relay) => {}
                _ = online.wait_for(|online| !*online) => {}
            }
        });
        while piping.try_join_next().is_some() {}
    }
}

/// Serves `map` to every request while the network is on.
async fn serve_map(listener: TcpListener, map: String, online: watch::Receiver<bool>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            continue;
        };
        if !*online.borrow() {
            continue;
        }
        let map = map.clone();
        tokio::spawn(async move {
            if read_head(&mut socket).await.is_some() {
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{map}",
                    map.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
    }
}

/// A share entry point for unit tests, answering every request with a fixed body.
#[cfg(test)]
mod entry_point {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use futures_util::StreamExt;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };

    use super::{WAIT_DEADLINE, read_head};
    use crate::tailcat::sharing::{ShareConnections, StopServing};

    /// What a test share entry point served: its runs and the sites its connections came from.
    #[derive(Clone, Default)]
    pub(crate) struct Served {
        state: Arc<Mutex<ServedState>>,
    }

    #[derive(Default)]
    struct ServedState {
        started: usize,
        stopped: usize,
        peers: Vec<[u8; 32]>,
    }

    impl Served {
        /// How many runs started and stopped.
        pub(crate) fn runs(&self) -> (usize, usize) {
            let state = self.state.lock().expect("served");
            (state.started, state.stopped)
        }

        /// The tunnel keys of the sites that connected, in order.
        pub(crate) fn peers(&self) -> Vec<[u8; 32]> {
            self.state.lock().expect("served").peers.clone()
        }

        /// Waits until `started` runs started and `stopped` stopped.
        pub(crate) async fn wait_for_runs(&self, started: usize, stopped: usize) {
            tokio::time::timeout(WAIT_DEADLINE, async {
                while self.runs() != (started, stopped) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "runs reach {started} started, {stopped} stopped: {:?}",
                    self.runs()
                )
            });
        }
    }

    /// A share entry point answering every request with `shared`, and what it served.
    pub(crate) fn serving_entry_point() -> (
        impl Fn(ShareConnections, StopServing) -> futures_util::future::BoxFuture<'static, ()>
        + Send
        + Sync
        + 'static,
        Served,
    ) {
        let served = Served::default();
        let recorded = served.clone();
        let serve = move |mut connections: ShareConnections, mut stop: StopServing| {
            let served = recorded.clone();
            Box::pin(async move {
                served.state.lock().expect("served").started += 1;
                let mut answering = tokio::task::JoinSet::new();
                loop {
                    let connection = tokio::select! {
                        () = &mut stop => break,
                        connection = connections.next() => connection,
                    };
                    let Some(connection) = connection else {
                        break;
                    };
                    served
                        .state
                        .lock()
                        .expect("served")
                        .peers
                        .push(connection.peer.0);
                    answering.spawn(answer(connection.stream));
                }
                served.state.lock().expect("served").stopped += 1;
            }) as futures_util::future::BoxFuture<'static, ()>
        };
        (serve, served)
    }

    /// Gets `/v1/models` under `url` and returns the answer's body.
    pub(crate) async fn get(url: &url::Url) -> String {
        tokio::time::timeout(WAIT_DEADLINE, try_get(url))
            .await
            .expect("answer in time")
            .expect("an answer")
    }

    /// Gets `/v1/models` under `url`; none when the connection closes without an answer.
    pub(crate) async fn try_get(url: &url::Url) -> Option<String> {
        let address = (
            url.host_str().expect("host"),
            url.port().expect("loopback port"),
        );
        let mut stream = TcpStream::connect(address).await.ok()?;
        stream
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .ok()?;
        let mut received = Vec::new();
        stream.read_to_end(&mut received).await.ok()?;
        let received = String::from_utf8(received).ok()?;
        received
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_owned())
    }

    /// Reads one request head on `stream` and answers it.
    async fn answer<S>(mut stream: S)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        if read_head(&mut stream).await.is_some() {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nshared",
                )
                .await;
            let _ = stream.shutdown().await;
        }
    }
}
