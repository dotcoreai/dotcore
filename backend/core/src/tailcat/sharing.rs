//! The sharing side of tailcat: the site's tunnel server, run while the site has an active share,
//! and the tailcat address share strings carry.
//!
//! The server starts in the background on the first active share and keeps retrying while the
//! network or the relay can't be reached, so a site never waits on it to start or serve locally.
//! It stops a grace period after the last share goes, so receiving sites hear that their share
//! was revoked rather than finding the site offline. Each connection to the share port reaches
//! the share entry point with the key of the site that opened it. The address comes from the
//! stored identity, so shares can be created while the server still connects.

use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc, time::Duration};

use dotcore_domain::{
    clock::Clock,
    diagnostic::diagnostic_chain,
    real_time,
    timing::{RetrySchedule, SharingTiming},
};
use tailcat::{Server, TcpHandler, runtime::CONNECTION_INFO};
use tokio::{
    io::DuplexStream,
    sync::{Mutex, mpsc, watch},
};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{Instrument, debug, info, info_span, warn};

use super::{
    AbortOnDrop, Relays, SHARE_PORT,
    identity::{IdentityFolder, ServerIdentity},
};
use crate::{
    access::{AddressFuture, ShareAddressSource, TunnelPeer},
    server::ShareConnection,
};

/// The connections the tunnel server hands the share entry point.
pub(crate) type ShareConnections = ReceiverStream<ShareConnection<DuplexStream>>;

/// Completes when the share entry point should stop serving: the site has no active share left.
pub(crate) type StopServing = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The site's tailcat server and its identity. Clones share one identity.
#[derive(Clone)]
pub(crate) struct TailcatServer {
    shared: Arc<ServerShared>,
}

impl TailcatServer {
    /// A server keeping its identity in the trust folder at `trust_root`, meeting receiving sites
    /// through `relays`, and timing its stop on `clock`.
    pub(crate) fn new(
        trust_root: PathBuf,
        relays: Relays,
        timing: SharingTiming,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            shared: Arc::new(ServerShared {
                folder: IdentityFolder::new(trust_root),
                relays,
                timing,
                clock,
                identity: Mutex::new(None),
            }),
        }
    }

    /// Runs the tunnel server in the background whenever `sharing` holds, and for a grace period
    /// after it stops holding, handing each run's connections to `serve` until the run stops.
    /// Dropping the task stops the server.
    pub(crate) fn start<F, Fut>(&self, sharing: watch::Receiver<bool>, serve: F) -> SharingTask
    where
        F: Fn(ShareConnections, StopServing) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        // Detached from the caller's span, which a long-lived task would otherwise keep open.
        let span = info_span!(parent: None, "tailcat_server", operation = "tailcat_server");
        let server = self.clone();
        SharingTask {
            _running: AbortOnDrop(tokio::spawn(server.run(sharing, serve).instrument(span))),
        }
    }

    async fn run<F, Fut>(self, mut sharing: watch::Receiver<bool>, serve: F)
    where
        F: Fn(ShareConnections, StopServing) -> Fut,
        Fut: Future<Output = ()>,
    {
        loop {
            if sharing.wait_for(|active| *active).await.is_err() {
                return;
            }
            let (connections, accepted) = mpsc::channel(self.shared.timing.connections);
            let Some(server) = self.start_server(&mut sharing, connections).await else {
                continue;
            };
            info!(
                event_kind = "tailcat_server_started",
                "tailcat server started for model shares"
            );
            serve(
                ReceiverStream::new(accepted),
                Box::pin(unshared_for(
                    sharing.clone(),
                    Arc::clone(&self.shared.clock),
                    self.shared.timing.revoked_share_grace,
                )),
            )
            .await;
            server.close().await;
            info!(
                event_kind = "tailcat_server_stopped",
                "tailcat server stopped: no active model share"
            );
        }
    }

    /// Starts the server, retrying with backoff while it can't; none once `sharing` ends first.
    async fn start_server(
        &self,
        sharing: &mut watch::Receiver<bool>,
        connections: mpsc::Sender<ShareConnection<DuplexStream>>,
    ) -> Option<Server> {
        let mut retry = RetrySchedule::new(self.shared.timing.tunnel_retry);
        loop {
            let attempt = async {
                let identity = self.shared.identity().await?;
                let mut config = identity.server_config();
                config.on_tcp = Some(share_port(connections.clone()));
                Server::start(config).await
            };
            let outcome = tokio::select! {
                outcome = attempt => outcome,
                _ = sharing.wait_for(|active| !*active) => return None,
            };
            let pause = retry.next(None);
            match outcome {
                Ok(server) => return Some(server),
                Err(error) => warn!(
                    event_kind = "tailcat_server_start_failed",
                    error = %diagnostic_chain(&*error),
                    retry_in_ms = pause.as_millis(),
                    "tailcat server could not start; retrying"
                ),
            }
            tokio::select! {
                () = real_time::pause(pause) => {}
                _ = sharing.wait_for(|active| !*active) => return None,
            }
        }
    }
}

impl ShareAddressSource for TailcatServer {
    fn address(&self) -> AddressFuture<'_> {
        Box::pin(async move { self.shared.identity().await?.address() })
    }
}

/// The background run of the site's tunnel server; dropping it stops the server.
pub(crate) struct SharingTask {
    _running: AbortOnDrop,
}

struct ServerShared {
    folder: IdentityFolder,
    relays: Relays,
    timing: SharingTiming,
    clock: Arc<dyn Clock>,

    /// The site's identity once read or created, so it is created at most once per process.
    identity: Mutex<Option<Arc<ServerIdentity>>>,
}

impl ServerShared {
    async fn identity(&self) -> anyhow::Result<Arc<ServerIdentity>> {
        let mut identity = self.identity.lock().await;
        if let Some(identity) = identity.as_ref() {
            return Ok(Arc::clone(identity));
        }
        let created = Arc::new(self.folder.server(&self.relays).await?);
        *identity = Some(Arc::clone(&created));
        Ok(created)
    }
}

/// Completes once the site has had no active share for `grace` in a row; a share made active
/// again meanwhile starts the grace over at its next end.
async fn unshared_for(mut sharing: watch::Receiver<bool>, clock: Arc<dyn Clock>, grace: Duration) {
    loop {
        if sharing.wait_for(|active| !*active).await.is_err() {
            return;
        }
        debug!(
            event_kind = "tailcat_server_grace",
            grace_ms = grace.as_millis(),
            "no active model share; tailcat server keeps serving for the revocation grace"
        );
        tokio::select! {
            () = clock.sleep(grace) => return,
            shared = sharing.wait_for(|active| *active) => if shared.is_err() {
                return;
            },
        }
    }
}

/// Hands each connection to the share port to `connections` with the key of the site that opened
/// it, and ignores every other port.
fn share_port(
    connections: mpsc::Sender<ShareConnection<DuplexStream>>,
) -> Arc<dyn Fn(u16) -> Option<TcpHandler> + Send + Sync> {
    let handler: TcpHandler = Arc::new(move |stream| {
        let connections = connections.clone();
        Box::pin(async move {
            // The tunnel names the authenticated site while its handler runs. Without it the
            // connection is refused, since every site would otherwise share one key's places.
            let Ok(peer) = CONNECTION_INFO.try_with(|info| info.peer_key) else {
                warn!(
                    event_kind = "share_connection_refused",
                    reason = "unnamed_peer",
                    "share connection refused: the tunnel did not name the site that opened it"
                );
                return;
            };
            let connection = ShareConnection {
                peer: TunnelPeer(peer),
                stream,
            };
            if connections.try_send(connection).is_err() {
                debug!(
                    event_kind = "share_connection_refused",
                    reason = "backlog_full",
                    "share connection refused: too many wait for the share entry point"
                );
            }
        })
    });
    Arc::new(move |port| (port == SHARE_PORT).then(|| Arc::clone(&handler)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dotcore_domain::{
        clock::{ManualClock, SystemClock},
        test_support::tracing::capture_records_async,
        timing::Timing,
    };
    use tokio::{io::AsyncReadExt, sync::watch};

    use super::*;
    use crate::{
        tailcat::{
            TailcatClients,
            test_relay::{LocalRelay, WAIT_DEADLINE, get, serving_entry_point},
        },
        upstream_transport::{EndpointUnreachable, UpstreamEndpoint, UpstreamTransport},
    };

    #[tokio::test]
    async fn sites_offline_at_start_connect_once_the_network_returns() {
        let relay = LocalRelay::start().await;
        let trust = tempfile::tempdir().expect("trust folder");
        let timing = Timing::test().sharing;
        // A site that shared before has its identity; the network then goes away.
        let address = TailcatServer::new(
            trust.path().to_owned(),
            relay.relays(),
            timing,
            system_clock(),
        )
        .address()
        .await
        .expect("address");
        relay.set_online(false);

        let server = TailcatServer::new(
            trust.path().to_owned(),
            relay.relays(),
            timing,
            system_clock(),
        );
        let (_sharing, active) = watch::channel(true);
        let (entry_point, served) = serving_entry_point();
        let _task = server.start(active, entry_point);
        let recipient = tempfile::tempdir().expect("recipient trust folder");
        let clients = TailcatClients::new(
            recipient.path().to_owned(),
            relay.relays(),
            timing,
            system_clock(),
        );
        let endpoint = UpstreamEndpoint::Tailcat(address.clone());
        let offline = clients.reach(&endpoint, WAIT_DEADLINE).await;
        let address_while_connecting = server.address().await.expect("address while offline");
        relay.set_online(true);
        let url = clients.wait_connected(&endpoint).await;
        let answer = get(&url).await;

        assert_eq!(offline, Err(EndpointUnreachable::Offline));
        assert_eq!(address_while_connecting, address);
        assert_eq!(answer, "shared");
        assert_eq!(served.peers(), [clients.public_key().await]);
    }

    #[tokio::test]
    async fn the_server_runs_while_the_site_shares_and_through_the_revocation_grace() {
        let relay = LocalRelay::start().await;
        let trust = tempfile::tempdir().expect("trust folder");
        let timing = Timing::test().sharing;
        let clock = ManualClock::new();
        let server = TailcatServer::new(
            trust.path().to_owned(),
            relay.relays(),
            timing,
            Arc::new(clock.clone()),
        );
        let (sharing, active) = watch::channel(false);
        let (entry_point, served) = serving_entry_point();
        let _task = server.start(active, entry_point);
        let recipient = tempfile::tempdir().expect("recipient trust folder");
        let clients = TailcatClients::new(
            recipient.path().to_owned(),
            relay.relays(),
            timing,
            system_clock(),
        );
        let endpoint = UpstreamEndpoint::Tailcat(server.address().await.expect("address"));

        let before = served.runs();
        sharing.send_replace(true);
        served.wait_for_runs(1, 0).await;
        sharing.send_replace(false);
        // Receiving sites still reach the site until the grace ends.
        let during_grace = get(&clients.wait_connected(&endpoint).await).await;
        let runs_during_grace = served.runs();
        clock.advance(timing.revoked_share_grace);
        served.wait_for_runs(1, 1).await;
        sharing.send_replace(true);
        served.wait_for_runs(2, 1).await;

        assert_eq!(before, (0, 0));
        assert_eq!(
            (during_grace.as_str(), runs_during_grace),
            ("shared", (1, 0))
        );
        assert!(
            !trust.path().join("tailcat-client.json").exists(),
            "a sharing site needs no receiving key"
        );
    }

    #[tokio::test]
    async fn the_address_survives_a_restart_and_reaches_the_restarted_server() {
        let relay = LocalRelay::start().await;
        let trust = tempfile::tempdir().expect("trust folder");
        let timing = Timing::test().sharing;
        let first = TailcatServer::new(
            trust.path().to_owned(),
            relay.relays(),
            timing,
            system_clock(),
        );
        let (_sharing, active) = watch::channel(true);
        let (entry_point, _) = serving_entry_point();
        let task = first.start(active.clone(), entry_point);
        let address = first.address().await.expect("address");
        let recipient = tempfile::tempdir().expect("recipient trust folder");
        let clients = TailcatClients::new(
            recipient.path().to_owned(),
            relay.relays(),
            timing,
            system_clock(),
        );
        let endpoint = UpstreamEndpoint::Tailcat(address.clone());
        let before = get(&clients.wait_connected(&endpoint).await).await;

        drop(task);
        let restarted = TailcatServer::new(
            trust.path().to_owned(),
            relay.relays(),
            timing,
            system_clock(),
        );
        let (entry_point, served) = serving_entry_point();
        let _task = restarted.start(active, entry_point);
        let restarted_address = restarted.address().await.expect("address");
        // The tunnel registers again with the restarted site on its next check.
        let after = clients
            .get_when_served(&endpoint, Duration::from_secs(2))
            .await;

        assert_eq!(restarted_address, address);
        assert_eq!(before, "shared");
        assert_eq!(after, "shared");
        assert_eq!(served.peers()[0], clients.public_key().await);
    }

    #[tokio::test]
    async fn a_connection_without_the_site_that_opened_it_is_refused() {
        let (connections, mut accepted) = mpsc::channel(1);
        let handler = share_port(connections)(SHARE_PORT).expect("share port handler");
        let (mut client, stream) = tokio::io::duplex(64);

        let ((), _, logs) = capture_records_async(|| handler(stream)).await;
        let mut received = Vec::new();
        let read = tokio::time::timeout(WAIT_DEADLINE, client.read_to_end(&mut received)).await;

        assert!(
            accepted.try_recv().is_err(),
            "no connection reaches the listener"
        );
        assert_eq!(read.expect("closed at once").expect("closed"), 0);
        assert!(
            logs.contains("the tunnel did not name the site that opened it"),
            "{logs}"
        );
    }

    fn system_clock() -> Arc<dyn Clock> {
        Arc::new(SystemClock)
    }
}
