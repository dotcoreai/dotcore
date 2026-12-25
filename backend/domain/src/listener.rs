//! Accepting connections on a listener that anyone on the network can reach.
//!
//! A failed accept is logged and retried, so running out of file descriptors never ends a server.
//! Callers that haven't proven who they are share a small number of places, where a newcomer
//! replaces another one instead of being refused, so stalled callers can't keep a valid one out.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use futures_util::{Stream, StreamExt as _};
use tokio::net::TcpStream;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tracing::{debug, warn};

use crate::real_time;

/// Pause after an accept that failed for a cause other than its own connection, so a lasting one,
/// such as no free file descriptor, doesn't spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Yields the connections of `incoming`, a listener's accepted connections, and keeps going after
/// a failed accept. Each connection sends small writes at once, instead of holding them for the
/// peer's acknowledgment of the previous one.
pub fn accepted(
    incoming: impl Stream<Item = io::Result<TcpStream>>,
) -> impl Stream<Item = TcpStream> {
    incoming.filter_map(async |accepted| match accepted {
        Ok(stream) => {
            if let Err(error) = stream.set_nodelay(true) {
                debug!(error = %error, "accepted connection kept its TCP delay");
            }
            Some(stream)
        }
        // The connection ended before it was accepted, which concerns no other one.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
            ) =>
        {
            debug!(error = %error, "connection ended before it was accepted");
            None
        }
        Err(error) => {
            warn!(
                event_kind = "listener_accept_failed",
                error = %error,
                retry_in_ms = ACCEPT_RETRY.as_millis(),
                "listener could not accept a connection; retrying"
            );
            real_time::pause(ACCEPT_RETRY).await;
            None
        }
    })
}

/// A fixed number of places for callers that haven't proven who they are. A newcomer always gets
/// one: when all are taken, it replaces the oldest caller of the address that holds the most.
#[derive(Clone, Debug)]
pub struct UnprovenCallers {
    max: usize,
    places: Arc<Mutex<Places>>,
}

impl UnprovenCallers {
    /// Holds at most `max` callers at once, which must be at least one.
    pub fn new(max: usize) -> Self {
        Self {
            max,
            places: Arc::default(),
        }
    }

    /// Gives a new caller a place, replacing another one when all are taken. `address` is where it
    /// comes from, or `None` when the address says nothing about the caller, such as behind a
    /// proxy; those callers count as one address. So do the IPv6 addresses of one /64 network,
    /// which a single machine can all use.
    pub fn claim(&self, address: Option<IpAddr>) -> UnprovenPlace {
        let address = address.map(caller_address);
        let mut places = lock(&self.places);
        if places.held.len() >= self.max {
            let replaced = places.heaviest_oldest(address);
            let replaced = places.held.remove(replaced);
            replaced.replaced.cancel();
            debug!(
                event_kind = "unproven_caller_replaced",
                address = ?replaced.address,
                newcomer = ?address,
                "a newcomer replaced a caller that had not proven who it is"
            );
        }
        let id = places.next_id;
        places.next_id += 1;
        let replaced = CancellationToken::new();
        places.held.push(HeldPlace {
            id,
            address,
            replaced: replaced.clone(),
        });

        UnprovenPlace {
            places: Arc::clone(&self.places),
            id,
            replaced,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn held(&self) -> usize {
        lock(&self.places).held.len()
    }
}

/// The place one unproven caller holds. Dropping it frees the place, once the caller proved who
/// it is or left.
#[derive(Debug)]
pub struct UnprovenPlace {
    places: Arc<Mutex<Places>>,
    id: u64,
    replaced: CancellationToken,
}

impl UnprovenPlace {
    /// Completes once a newcomer took this place, after which the caller must be closed.
    pub fn replaced(&self) -> WaitForCancellationFutureOwned {
        self.replaced.clone().cancelled_owned()
    }
}

impl Drop for UnprovenPlace {
    fn drop(&mut self) {
        lock(&self.places).held.retain(|held| held.id != self.id);
    }
}

#[derive(Debug, Default)]
struct Places {
    next_id: u64,

    /// Places held now, oldest first.
    held: Vec<HeldPlace>,
}

impl Places {
    /// The index of the oldest place of the address that holds the most, counting a newcomer from
    /// `newcomer`.
    fn heaviest_oldest(&self, newcomer: Option<IpAddr>) -> usize {
        let mut counts = HashMap::from([(newcomer, 1_usize)]);
        for held in &self.held {
            *counts.entry(held.address).or_default() += 1;
        }

        let mut heaviest = 0;
        for (index, held) in self.held.iter().enumerate() {
            if counts[&held.address] > counts[&self.held[heaviest].address] {
                heaviest = index;
            }
        }
        heaviest
    }
}

#[derive(Debug)]
struct HeldPlace {
    id: u64,
    address: Option<IpAddr>,
    replaced: CancellationToken,
}

/// The address a caller is counted under: its IPv4 address, or the start of its IPv6 /64 network.
fn caller_address(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(address) => {
            let network = u128::from(address) & (u128::MAX << 64);
            Ipv6Addr::from(network).into()
        }
        address => address,
    }
}

fn lock(places: &Mutex<Places>) -> MutexGuard<'_, Places> {
    places.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use futures_util::{FutureExt as _, stream};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_failed_accept_is_retried_after_a_pause_and_a_lost_connection_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let client = TcpStream::connect(address).await.expect("client");
        let (served, peer) = listener.accept().await.expect("connection");
        let started = tokio::time::Instant::now();
        let mut connections = Box::pin(accepted(stream::iter([
            Err(io::ErrorKind::ConnectionAborted.into()),
            Err(io::Error::from_raw_os_error(libc::EMFILE)),
            Ok(served),
        ])));

        let next = connections.next().await.expect("the accepted connection");

        assert_eq!(started.elapsed(), ACCEPT_RETRY);
        assert_eq!(next.peer_addr().expect("peer"), peer);
        assert!(next.nodelay().expect("TCP option"));
        assert_eq!(client.local_addr().expect("client address"), peer);
    }

    #[test]
    fn a_newcomer_replaces_the_oldest_caller_when_every_place_is_taken() {
        let callers = UnprovenCallers::new(2);
        let first = callers.claim(None);
        let second = callers.claim(None);
        assert!(!is_replaced(&first));

        let third = callers.claim(None);

        assert_eq!(callers.held(), 2);
        assert_eq!(
            [&first, &second, &third].map(is_replaced),
            [true, false, false]
        );

        // A replaced caller that leaves frees nobody else's place, and a freed one is reused.
        drop(first);
        assert_eq!(callers.held(), 2);
        drop(second);
        let fourth = callers.claim(None);
        assert_eq!([&third, &fourth].map(is_replaced), [false, false]);
    }

    #[test]
    fn a_flood_from_one_address_only_replaces_its_own_callers() {
        let [flood, worker, other] =
            ["192.0.2.1", "192.0.2.2", "192.0.2.3"].map(|address| address.parse().ok());
        let callers = UnprovenCallers::new(4);
        let oldest = callers.claim(worker);
        let mut stalled: Vec<_> = (0..3).map(|_| callers.claim(flood)).collect();

        // The same address over a dual-stack listener.
        stalled.push(callers.claim("::ffff:192.0.2.1".parse().ok()));
        let newcomer = callers.claim(other);

        assert_eq!(callers.held(), 4);
        assert_eq!(
            stalled.iter().map(is_replaced).collect::<Vec<_>>(),
            [true, true, false, false]
        );
        assert_eq!([&oldest, &newcomer].map(is_replaced), [false, false]);
    }

    #[test]
    fn the_ipv6_addresses_of_one_network_count_as_one_address() {
        let address = |text: &str| text.parse().ok();
        let callers = UnprovenCallers::new(3);
        let worker = callers.claim(address("2001:db8:0:1::1"));
        let stalled =
            ["2001:db8:0:2::1", "2001:db8:0:2::2"].map(|text| callers.claim(address(text)));

        let newcomer = callers.claim(address("2001:db8:0:2:ffff::3"));

        assert_eq!(stalled.each_ref().map(is_replaced), [true, false]);
        assert_eq!([&worker, &newcomer].map(is_replaced), [false, false]);
    }

    #[test]
    fn callers_from_as_many_addresses_as_places_give_way_oldest_first() {
        let address = |last: u8| Some(IpAddr::from([192, 0, 2, last]));
        let callers = UnprovenCallers::new(2);
        let first = callers.claim(address(1));
        let second = callers.claim(address(2));

        let third = callers.claim(address(3));

        assert_eq!(
            [&first, &second, &third].map(is_replaced),
            [true, false, false]
        );
    }

    fn is_replaced(place: &UnprovenPlace) -> bool {
        place.replaced().now_or_never().is_some()
    }
}
