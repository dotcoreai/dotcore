//! Slows down repeated failed sign-ins from one source address, and from that source only.
//!
//! A source gets a few free failures, then must wait a pause that doubles with each further
//! failure before it may try again; a success or a long enough quiet forgets its failures. A
//! source runs one sign-in at a time, so it can't fill the password check queue that other
//! sources share, and a stranger can't lock the owner out from another address.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex},
    time::Duration,
};

use dotcore_domain::{clock::Clock, timing::SignInTiming};
use tokio::time::Instant;

/// Most sources remembered at once, which bounds the memory addresses can take.
const MAX_SOURCES: usize = 4096;

/// The sign-in throttle shared by every sign-in.
#[derive(Clone)]
pub(super) struct SignInThrottle {
    sources: Arc<Mutex<HashMap<SourceKey, SourceState>>>,
    clock: Arc<dyn Clock>,
    timing: SignInTiming,
}

impl SignInThrottle {
    pub(super) fn new(clock: Arc<dyn Clock>, timing: SignInTiming) -> Self {
        Self {
            sources: Arc::new(Mutex::new(HashMap::new())),
            clock,
            timing,
        }
    }

    /// Lets the source try one sign-in now, or says how long it must wait first.
    /// Only a completed password check changes the source's failure count.
    pub(super) fn admit(&self, source: IpAddr) -> Result<Attempt, Duration> {
        let key = SourceKey::of(source);
        let now = self.clock.now();
        let mut sources = self.lock();
        if !sources.contains_key(&key) && sources.len() >= MAX_SOURCES {
            self.forget_oldest(&mut sources, now);
        }
        let state = sources.entry(key).or_insert_with(|| SourceState {
            failures: 0,
            last_failure: now,
            not_before: now,
            in_flight: false,
        });
        if now.saturating_duration_since(state.last_failure) >= self.timing.failure_memory {
            state.failures = 0;
        }
        if state.in_flight {
            return Err(self.timing.failure_backoff.initial);
        }
        if now < state.not_before {
            return Err(state.not_before - now);
        }
        state.in_flight = true;
        Ok(Attempt {
            throttle: self.clone(),
            key,
            matched: None,
        })
    }

    fn finish(&self, key: SourceKey, matched: Option<bool>) {
        let now = self.clock.now();
        let mut sources = self.lock();
        if matched == Some(true) {
            sources.remove(&key);
            return;
        }
        let Some(state) = sources.get_mut(&key) else {
            return;
        };
        state.in_flight = false;
        if matched == Some(false) {
            state.failures = state.failures.saturating_add(1);
            state.last_failure = now;
            state.not_before = now + self.pause_after(state.failures);
        } else if state.failures == 0 {
            sources.remove(&key);
        }
    }

    /// The pause a source waits after its `failures`th failure in a row.
    fn pause_after(&self, failures: u32) -> Duration {
        let Some(slowed) = failures.checked_sub(self.timing.free_failures + 1) else {
            return Duration::ZERO;
        };
        let backoff = self.timing.failure_backoff;
        backoff
            .initial
            .checked_mul(2_u32.saturating_pow(slowed))
            .map_or(backoff.max, |pause| pause.min(backoff.max))
    }

    /// Makes room for a new source: forgets every source whose failures are no longer
    /// remembered, or else the one that failed longest ago.
    fn forget_oldest(&self, sources: &mut HashMap<SourceKey, SourceState>, now: Instant) {
        let memory = self.timing.failure_memory;
        sources.retain(|_, state| {
            state.in_flight || now.saturating_duration_since(state.last_failure) < memory
        });
        if sources.len() >= MAX_SOURCES
            && let Some(oldest) = sources
                .iter()
                .filter(|(_, state)| !state.in_flight)
                .min_by_key(|(_, state)| state.last_failure)
                .map(|(key, _)| *key)
        {
            sources.remove(&oldest);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SourceKey, SourceState>> {
        self.sources
            .lock()
            .unwrap_or_else(|value| value.into_inner())
    }
}

/// One admitted sign-in attempt. A cancelled or unverified attempt does not count.
pub(super) struct Attempt {
    throttle: SignInThrottle,
    key: SourceKey,
    matched: Option<bool>,
}

impl Attempt {
    /// Marks the attempt succeeded, which forgets its source's failures.
    pub(super) fn succeeded(mut self) {
        self.matched = Some(true);
    }

    /// Marks a verified mismatch, which counts as a password failure.
    pub(super) fn failed(mut self) {
        self.matched = Some(false);
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.throttle.finish(self.key, self.matched);
    }
}

/// The source a sign-in is counted against: an IPv4 address, or an IPv6 /64 network, which one
/// host usually holds whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SourceKey {
    V4([u8; 4]),
    V6([u8; 8]),
}

impl SourceKey {
    fn of(source: IpAddr) -> Self {
        match source {
            IpAddr::V4(address) => Self::V4(address.octets()),
            IpAddr::V6(address) => match address.to_ipv4_mapped() {
                Some(address) => Self::V4(address.octets()),
                None => Self::V6(network_of(address)),
            },
        }
    }
}

struct SourceState {
    /// Failures in a row since the source's last success or quiet.
    failures: u32,

    last_failure: Instant,

    /// When the source may try again.
    not_before: Instant,

    /// Whether one of the source's sign-ins runs now.
    in_flight: bool,
}

fn network_of(address: Ipv6Addr) -> [u8; 8] {
    let mut network = [0; 8];
    network.copy_from_slice(&address.octets()[..8]);
    network
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use dotcore_domain::{clock::VirtualClock, timing::Timing};

    use super::*;

    const SOURCE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 10));
    const OTHER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 11));

    #[test]
    fn failures_past_the_free_ones_pause_their_source_with_doubling_pauses() {
        let (throttle, clock) = throttle();
        let timing = Timing::test().sign_in;

        fail(&throttle, SOURCE, timing.free_failures + 1);
        let first = throttle.admit(SOURCE).err().expect("paused");
        clock.advance(first);
        fail(&throttle, SOURCE, 1);
        let second = throttle.admit(SOURCE).err().expect("paused again");

        assert_eq!(first, timing.failure_backoff.initial);
        assert_eq!(second, timing.failure_backoff.initial * 2);
        assert!(
            throttle.admit(OTHER).is_ok(),
            "another source is never paused"
        );
    }

    #[test]
    fn a_source_runs_one_sign_in_at_a_time() {
        let (throttle, _clock) = throttle();

        let running = throttle.admit(SOURCE).expect("admitted");
        let again = throttle.admit(SOURCE).err();
        let other = throttle.admit(OTHER);

        assert_eq!(again, Some(Timing::test().sign_in.failure_backoff.initial));
        assert!(other.is_ok());
        running.succeeded();
        assert!(throttle.admit(SOURCE).is_ok());
    }

    #[test]
    fn a_success_or_a_quiet_forgets_the_failures() {
        let (throttle, clock) = throttle();
        let timing = Timing::test().sign_in;

        fail(&throttle, SOURCE, timing.free_failures);
        throttle.admit(SOURCE).expect("admitted").succeeded();
        fail(&throttle, SOURCE, timing.free_failures);
        assert!(throttle.admit(SOURCE).map(Attempt::succeeded).is_ok());

        fail(&throttle, OTHER, timing.free_failures + 1);
        clock.advance(timing.failure_memory);
        fail(&throttle, OTHER, timing.free_failures);

        assert!(throttle.admit(OTHER).is_ok(), "quiet forgot the failures");
    }

    #[test]
    fn an_ipv6_host_counts_as_its_network() {
        let (throttle, _clock) = throttle();
        let host: IpAddr = "2001:db8:1:2::10".parse().expect("address");
        let neighbour: IpAddr = "2001:db8:1:2::11".parse().expect("address");
        let elsewhere: IpAddr = "2001:db8:1:3::10".parse().expect("address");

        let _running = throttle.admit(host).expect("admitted");

        assert!(throttle.admit(neighbour).is_err());
        assert!(throttle.admit(elsewhere).is_ok());
    }

    fn throttle() -> (SignInThrottle, VirtualClock) {
        let clock = VirtualClock::starting_at(SystemTime::UNIX_EPOCH);
        let throttle = SignInThrottle::new(Arc::new(clock.clone()), Timing::test().sign_in);
        (throttle, clock)
    }

    fn fail(throttle: &SignInThrottle, source: IpAddr, times: u32) {
        for _ in 0..times {
            throttle.admit(source).expect("admitted").failed();
        }
    }
}
