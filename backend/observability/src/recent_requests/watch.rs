//! Follows one scope of the recent request history live: a snapshot of its rows, then each change
//! of them in the order the history made it, with a heartbeat while the scope stays quiet.
//!
//! A watch never slows the history: changes reach it through a bounded buffer, and a watch that
//! falls behind it ends instead, so its reader reopens and gets a fresh snapshot.

use std::{sync::Arc, time::SystemTime};

use futures_util::{StreamExt, stream::BoxStream};
use tokio::{
    sync::{OwnedSemaphorePermit, broadcast},
    time::Instant,
};
use tracing::debug;

use super::{
    Change, RecentRequest, RecentRequestKey, RecentRequestScope, RecentRequestsCoverage,
    RecentRequestsSnapshot, ScopeEvent, Shared,
};

/// Messages of one open watch; the first is a snapshot, and the stream ends after its first
/// error.
pub type RecentRequestWatch =
    BoxStream<'static, Result<RecentRequestMessage, RecentRequestWatchError>>;

/// One message of a watch, stamped with the history's wall clock when it was sent.
#[derive(Clone, Debug, PartialEq)]
pub struct RecentRequestMessage {
    pub sent_at: SystemTime,
    pub event: RecentRequestEvent,
}

/// What one watch message tells.
#[derive(Clone, Debug, PartialEq)]
pub enum RecentRequestEvent {
    /// Every row the scope holds, replacing everything a reader held.
    Snapshot(RecentRequestsSnapshot),

    /// A row to insert, or to replace whole by its key.
    Upsert(RecentRequest),

    /// A finished row that fell out of the latest finished rows the scope keeps.
    Removed(RecentRequestKey),

    /// The scope's coverage changed.
    Coverage(RecentRequestsCoverage),

    /// Nothing changed for a heartbeat interval.
    Heartbeat,
}

/// A watch the history cannot open or continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecentRequestWatchError {
    #[error("recent request watches are at their limit of {limit}")]
    TooManyWatches { limit: usize },

    #[error("recent request watch fell behind the history's changes")]
    Lagged,

    #[error("the watched route or deployment was removed")]
    ScopeRetired,

    #[error("recent request history stopped")]
    Stopped,
}

/// Opens a watch of `scope` holding `permit` for its whole life, starting from the history's
/// state now.
pub(super) fn open(
    shared: Arc<Shared>,
    scope: RecentRequestScope,
    permit: OwnedSemaphorePermit,
) -> RecentRequestWatch {
    let (snapshot, changes, version) = {
        let mut state = shared.state();
        // Subscribing under the lock that orders changes means the snapshot holds every change
        // up to `version`, and the feed every one after it.
        let changes = state
            .changes
            .sender
            .as_ref()
            .map(broadcast::Sender::subscribe);
        state.scopes.entry(scope.clone()).or_default().watchers += 1;
        (
            shared.snapshot(&state, &scope),
            changes,
            state.changes.version,
        )
    };
    debug!(
        event_kind = "recent_request_watch_opened",
        scope = ?scope,
        "recent request watch opened"
    );
    let first = RecentRequestMessage {
        sent_at: shared.clock.wall_now(),
        event: RecentRequestEvent::Snapshot(snapshot),
    };
    let follower = Follower {
        next_heartbeat: shared.clock.now() + shared.heartbeat_interval,
        registration: Registration {
            shared,
            scope,
            _permit: permit,
        },
        changes,
        version,
    };
    let live = futures_util::stream::unfold(Some(follower), |follower| async move {
        let mut follower = follower?;
        match follower.next().await {
            Ok(message) => Some((Ok(message), Some(follower))),
            Err(error) => {
                debug!(
                    event_kind = "recent_request_watch_ended",
                    scope = ?follower.registration.scope,
                    %error,
                    "recent request watch ended"
                );
                Some((Err(error), None))
            }
        }
    });
    futures_util::stream::once(async { Ok(first) })
        .chain(live)
        .boxed()
}

/// Live state of one watch after its snapshot.
struct Follower {
    registration: Registration,

    /// Feed of the history's changes; none once the history stopped.
    changes: Option<broadcast::Receiver<Arc<Change>>>,

    /// Last change the watch holds.
    version: u64,
    next_heartbeat: Instant,
}

impl Follower {
    /// The next change of the watched scope, or a heartbeat once none came for an interval.
    async fn next(&mut self) -> Result<RecentRequestMessage, RecentRequestWatchError> {
        let shared = Arc::clone(&self.registration.shared);
        let changes = self
            .changes
            .as_mut()
            .ok_or(RecentRequestWatchError::Stopped)?;
        let event = loop {
            tokio::select! {
                received = changes.recv() => {
                    let change = match received {
                        Ok(change) => change,
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            return Err(RecentRequestWatchError::Lagged);
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(RecentRequestWatchError::Stopped);
                        }
                    };
                    if change.version <= self.version || change.scope != self.registration.scope {
                        continue;
                    }
                    self.version = change.version;
                    break match &change.event {
                        ScopeEvent::Upsert(row) => RecentRequestEvent::Upsert((**row).clone()),
                        ScopeEvent::Removed(key) => RecentRequestEvent::Removed(key.clone()),
                        ScopeEvent::Coverage(coverage) => RecentRequestEvent::Coverage(*coverage),
                        ScopeEvent::Retired => return Err(RecentRequestWatchError::ScopeRetired),
                    };
                }
                () = shared.clock.sleep_until(self.next_heartbeat) => {
                    break RecentRequestEvent::Heartbeat;
                }
            }
        };
        self.next_heartbeat = shared.clock.now() + shared.heartbeat_interval;
        Ok(RecentRequestMessage {
            sent_at: shared.clock.wall_now(),
            event,
        })
    }
}

/// A watch's place in the history: it keeps its scope known while it reads it, and frees its
/// permit when it ends.
struct Registration {
    shared: Arc<Shared>,
    scope: RecentRequestScope,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        let Some(rows) = state.scopes.get_mut(&self.scope) else {
            return;
        };
        rows.watchers = rows.watchers.saturating_sub(1);
        if rows.is_idle() {
            state.scopes.remove(&self.scope);
        }
    }
}
