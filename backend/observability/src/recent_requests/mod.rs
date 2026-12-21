//! Keeps the recent inference requests of each inference route, and the recent attempts of each
//! model deployment, in process memory apart from the metric store, and follows one of them live.
//!
//! Writers hand row updates through a bounded queue and never wait: an update that doesn't fit
//! is dropped and counted against its scope, so a read shows that rows may be missing or stale.
//! A background task applies updates in order. Each scope keeps its rows in flight, up to a bound,
//! and its latest finished rows by the order they finished, so a busy scope never pushes out a
//! quiet one's rows. A periodic sweep ends, as unknown, every row whose request or attempt is
//! over but whose last update never arrived, so no row stays in flight forever. Rows of a scope
//! that no longer exists are dropped on request, and the history starts empty with each process.
//!
//! Memory is bounded by scope: at most the in-flight bound plus the finished bound of rows, a few
//! hundred bytes each, per route and deployment, plus the queue and the change buffer.

mod row;
#[cfg(test)]
mod tests;
mod watch;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use dotcore_domain::{
    background_loop::log_unexpected_loop_end,
    clock::Clock,
    timing::{MetricsTiming, WatchTiming},
};
use futures_util::future::BoxFuture;
use tokio::{
    sync::{Semaphore, broadcast, mpsc, oneshot},
    task::JoinHandle,
};
use tracing::debug;

pub use self::row::{
    RecentRequest, RecentRequestKey, RecentRequestScope, RecentRequestState, RecentRequestUpdate,
    TrackedRow,
};
pub use self::watch::{
    RecentRequestEvent, RecentRequestMessage, RecentRequestWatch, RecentRequestWatchError,
};

use self::row::RowTracker;

/// Most rows in flight one scope keeps; updates of more are dropped and counted.
pub const MAX_IN_FLIGHT_ROWS: usize = 256;

/// Most finished rows one scope keeps, the latest by finish order.
pub const MAX_FINISHED_ROWS: usize = 100;

/// Recent requests and attempts for one process lifetime.
pub struct RecentRequestHistory {
    shared: Arc<Shared>,
    ingest: mpsc::Sender<Ingest>,
    task: JoinHandle<()>,
}

impl RecentRequestHistory {
    /// Starts an empty history sized by `config`. It sweeps for rows whose end never arrived at
    /// the sweep interval of `metrics`, and an idle watch sends a heartbeat at the heartbeat
    /// interval of `watch`. Must run inside a Tokio runtime, which hosts the history's task until
    /// the history is dropped.
    pub fn start(
        config: RecentRequestHistoryConfig,
        metrics: MetricsTiming,
        watch: WatchTiming,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let RecentRequestHistoryConfig {
            queue_capacity,
            changes_capacity,
            max_watches,
        } = config;
        let (changes, _) = broadcast::channel(changes_capacity);
        let shared = Arc::new(Shared {
            retained_since: clock.wall_now(),
            clock,
            sweep_interval: metrics.store_sweep_interval,
            heartbeat_interval: watch.heartbeat_interval,
            state: Mutex::new(State {
                scopes: HashMap::new(),
                changes: Changes {
                    version: 0,
                    sender: Some(changes),
                },
            }),
            dropped: Mutex::default(),
            has_dropped: AtomicBool::new(false),
            watches: Arc::new(Semaphore::new(max_watches)),
            max_watches,
        });
        let (ingest, receiver) = mpsc::channel(queue_capacity);
        let task = tokio::spawn(log_unexpected_loop_end(
            "recent_request_history",
            ingest_loop(Arc::clone(&shared), receiver),
        ));
        Self {
            shared,
            ingest,
            task,
        }
    }

    /// A write-only handle for the code that follows requests.
    pub fn recorder(&self) -> Arc<dyn RecentRequestRecorder> {
        Arc::new(QueuedRecorder {
            ingest: self.ingest.clone(),
            shared: Arc::clone(&self.shared),
        })
    }

    /// Opens a live read of `scope`: a snapshot of every row it holds, including every update
    /// handed to a recorder before the call, then each change in the order the history made it.
    /// A watcher that stops reading never slows the history; it falls behind and its watch ends.
    pub fn watch(
        &self,
        scope: RecentRequestScope,
    ) -> BoxFuture<'_, Result<RecentRequestWatch, RecentRequestWatchError>> {
        Box::pin(async move {
            let permit = Arc::clone(&self.shared.watches)
                .try_acquire_owned()
                .map_err(|_| RecentRequestWatchError::TooManyWatches {
                    limit: self.shared.max_watches,
                })?;
            self.drain().await?;
            Ok(watch::open(Arc::clone(&self.shared), scope, permit))
        })
    }

    /// Drops the rows of every scope `keep` refuses, such as a deleted route or deployment, and
    /// ends its watches. Identities are never reused, so a scope comes back only through a new
    /// request or attempt that was never recorded before.
    pub fn retain_scopes(&self, keep: impl Fn(&RecentRequestScope) -> bool) {
        let mut state = self.shared.state();
        let State { scopes, changes } = &mut *state;
        let retired: Vec<_> = scopes
            .keys()
            .filter(|scope| !keep(scope))
            .cloned()
            .collect();
        for scope in retired {
            scopes.remove(&scope);
            changes.emit(&scope, || ScopeEvent::Retired);
            debug!(
                event_kind = "recent_request_scope_retired",
                scope = ?scope,
                "recent request scope retired"
            );
        }
    }

    /// Every row `scope` holds now and its coverage, including every update handed to a
    /// recorder before the call.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn snapshot(&self, scope: &RecentRequestScope) -> RecentRequestsSnapshot {
        self.drain().await.expect("history running");
        let state = self.shared.state();
        self.shared.snapshot(&state, scope)
    }

    /// Watches open now.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_watches(&self) -> usize {
        self.shared.max_watches - self.shared.watches.available_permits()
    }

    /// Waits until every update handed to a recorder before this call is applied.
    async fn drain(&self) -> Result<(), RecentRequestWatchError> {
        let (done, drained) = oneshot::channel();
        self.ingest
            .send(Ingest::Drain(done))
            .await
            .map_err(|_| RecentRequestWatchError::Stopped)?;
        drained.await.map_err(|_| RecentRequestWatchError::Stopped)
    }
}

impl Drop for RecentRequestHistory {
    fn drop(&mut self) {
        self.task.abort();
        // Dropping the only change sender ends every open watch.
        self.shared.state().changes.sender = None;
    }
}

/// Write-only handle given to the code that follows requests.
pub trait RecentRequestRecorder: Send + Sync {
    /// Hands the rows one lifecycle step changed to the history without waiting. Updates the
    /// history cannot take now are dropped and counted against their scopes, never retried.
    fn publish(&self, updates: Vec<RecentRequestUpdate>);
}

/// Settings of a recent request history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentRequestHistoryConfig {
    /// Lifecycle steps queued toward the history before recorders start dropping them.
    pub queue_capacity: usize,

    /// Row changes a watch may trail behind before it ends as fallen behind.
    pub changes_capacity: usize,

    /// Watches open at once across the history.
    pub max_watches: usize,
}

impl Default for RecentRequestHistoryConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 4096,
            changes_capacity: 1024,
            max_watches: 256,
        }
    }
}

/// Every row one scope holds, newest start first, with what they may be missing.
#[derive(Clone, Debug, PartialEq)]
pub struct RecentRequestsSnapshot {
    pub requests: Vec<RecentRequest>,
    pub coverage: RecentRequestsCoverage,
}

/// What a scope's rows cover and may be missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecentRequestsCoverage {
    /// When the history started keeping rows; older requests have none.
    pub retained_since: SystemTime,

    /// Updates of the scope the history could not record.
    pub lost_updates: u64,
}

/// State shared by the history, its recorders, its task and its watches.
struct Shared {
    clock: Arc<dyn Clock>,
    sweep_interval: Duration,
    heartbeat_interval: Duration,
    retained_since: SystemTime,
    state: Mutex<State>,

    /// Updates recorders dropped on a full queue, by scope, until the task counts them.
    dropped: Mutex<BTreeMap<RecentRequestScope, u64>>,
    has_dropped: AtomicBool,
    watches: Arc<Semaphore>,
    max_watches: usize,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|value| value.into_inner())
    }

    fn coverage(&self, lost_updates: u64) -> RecentRequestsCoverage {
        RecentRequestsCoverage {
            retained_since: self.retained_since,
            lost_updates,
        }
    }

    fn snapshot(&self, state: &State, scope: &RecentRequestScope) -> RecentRequestsSnapshot {
        let Some(rows) = state.scopes.get(scope) else {
            return RecentRequestsSnapshot {
                requests: Vec::new(),
                coverage: self.coverage(0),
            };
        };
        let mut requests: Vec<_> = rows
            .live
            .values()
            .map(|live| live.row.clone())
            .chain(rows.finished.iter().cloned())
            .collect();
        requests.sort_by(|left, right| display_order(right).cmp(&display_order(left)));
        RecentRequestsSnapshot {
            requests,
            coverage: self.coverage(rows.lost_updates),
        }
    }
}

/// Rows of every scope, and the change feed of watches.
struct State {
    scopes: HashMap<RecentRequestScope, ScopeRows>,
    changes: Changes,
}

impl State {
    /// Applies one row update: a row changes in place until it finishes once, and an update older
    /// than one applied, or for a row recorded before and gone since, changes nothing.
    fn apply(
        &mut self,
        update: RecentRequestUpdate,
        coverage: impl Fn(u64) -> RecentRequestsCoverage,
    ) {
        let RecentRequestUpdate { row, step, tracker } = update;
        let scope = row.scope();
        let Self { scopes, changes } = self;
        if let Some(rows) = scopes.get_mut(&scope)
            && let Some(live) = rows.live.get_mut(&row.key)
        {
            if step <= live.step {
                return;
            }
            if !row.state.is_finished() {
                live.row = row.clone();
                live.step = step;
                changes.emit(&scope, || ScopeEvent::Upsert(Box::new(row)));
                return;
            }
            rows.live.remove(&row.key);
            rows.finish(changes, &scope, row);
            return;
        }
        if tracker.mark_recorded() {
            return;
        }

        let rows = scopes.entry(scope.clone()).or_default();
        if row.state.is_finished() {
            rows.finish(changes, &scope, row);
        } else if rows.live.len() >= MAX_IN_FLIGHT_ROWS {
            tracker.unmark_recorded();
            rows.lose(changes, &scope, 1, &coverage);
        } else {
            rows.live.insert(
                row.key.clone(),
                LiveRow {
                    row: row.clone(),
                    step,
                    tracker,
                },
            );
            changes.emit(&scope, || ScopeEvent::Upsert(Box::new(row)));
        }
    }
}

/// Rows one scope keeps.
#[derive(Default)]
struct ScopeRows {
    live: HashMap<RecentRequestKey, LiveRow>,

    /// Finished rows, oldest finish first.
    finished: VecDeque<RecentRequest>,
    lost_updates: u64,

    /// Watches reading the scope; a scope with neither rows, losses nor watches is forgotten.
    watchers: usize,
}

impl ScopeRows {
    /// Keeps `row` as the scope's latest finished one, dropping the oldest past the bound.
    fn finish(&mut self, changes: &mut Changes, scope: &RecentRequestScope, row: RecentRequest) {
        let evicted = (self.finished.len() >= MAX_FINISHED_ROWS)
            .then(|| self.finished.pop_front())
            .flatten();
        self.finished.push_back(row.clone());
        changes.emit(scope, || ScopeEvent::Upsert(Box::new(row)));
        if let Some(evicted) = evicted {
            changes.emit(scope, || ScopeEvent::Removed(evicted.key));
        }
    }

    /// Counts `count` updates of the scope the history could not record.
    fn lose(
        &mut self,
        changes: &mut Changes,
        scope: &RecentRequestScope,
        count: u64,
        coverage: impl Fn(u64) -> RecentRequestsCoverage,
    ) {
        self.lost_updates += count;
        let coverage = coverage(self.lost_updates);
        changes.emit(scope, || ScopeEvent::Coverage(coverage));
    }

    fn is_idle(&self) -> bool {
        self.live.is_empty()
            && self.finished.is_empty()
            && self.lost_updates == 0
            && self.watchers == 0
    }
}

/// A row in flight, with the last step applied and its writer's tracker.
struct LiveRow {
    row: RecentRequest,
    step: u32,
    tracker: Arc<RowTracker>,
}

/// Numbers every change and hands it to the open watches.
struct Changes {
    version: u64,

    /// Feed of the open watches; gone once the history is dropped.
    sender: Option<broadcast::Sender<Arc<Change>>>,
}

impl Changes {
    /// Records one change of `scope`, building its event only when a watch is open.
    fn emit(&mut self, scope: &RecentRequestScope, event: impl FnOnce() -> ScopeEvent) {
        self.version += 1;
        if let Some(sender) = self
            .sender
            .as_ref()
            .filter(|sender| sender.receiver_count() > 0)
        {
            // Sending fails only when every watch closed meanwhile.
            let _ = sender.send(Arc::new(Change {
                version: self.version,
                scope: scope.clone(),
                event: event(),
            }));
        }
    }
}

/// One change of one scope, numbered in the order the history made it.
struct Change {
    version: u64,
    scope: RecentRequestScope,
    event: ScopeEvent,
}

enum ScopeEvent {
    Upsert(Box<RecentRequest>),
    Removed(RecentRequestKey),
    Coverage(RecentRequestsCoverage),
    Retired,
}

enum Ingest {
    Updates(Vec<RecentRequestUpdate>),
    Drain(oneshot::Sender<()>),
}

struct QueuedRecorder {
    ingest: mpsc::Sender<Ingest>,
    shared: Arc<Shared>,
}

impl RecentRequestRecorder for QueuedRecorder {
    fn publish(&self, updates: Vec<RecentRequestUpdate>) {
        if updates.is_empty() {
            return;
        }
        let Err(mpsc::error::TrySendError::Full(Ingest::Updates(updates))) =
            self.ingest.try_send(Ingest::Updates(updates))
        else {
            // Sent, or the history stopped and keeps nothing more.
            return;
        };
        {
            let mut dropped = self
                .shared
                .dropped
                .lock()
                .unwrap_or_else(|value| value.into_inner());
            for update in &updates {
                *dropped.entry(update.row.scope()).or_default() += 1;
            }
        }
        self.shared.has_dropped.store(true, Ordering::Release);
        debug!(
            event_kind = "recent_request_updates_dropped",
            count = updates.len(),
            "recent request history queue is full; updates dropped"
        );
    }
}

/// Applies queued updates in order and sweeps for rows whose end never arrived.
async fn ingest_loop(shared: Arc<Shared>, mut receiver: mpsc::Receiver<Ingest>) {
    let mut next_sweep = shared.clock.now() + shared.sweep_interval;
    loop {
        tokio::select! {
            // A sweep due with updates waiting runs first, so it applies them before it judges.
            biased;
            () = shared.clock.sleep_until(next_sweep) => {
                sweep(&shared, &mut receiver);
                next_sweep = shared.clock.now() + shared.sweep_interval;
            }
            message = receiver.recv() => match message {
                Some(message) => handle(&shared, message),
                // The history holds a sender for its whole life and aborts this task when
                // dropped, so the queue closes only while the history is going away.
                None => return,
            },
        }
        count_dropped(&shared);
    }
}

fn handle(shared: &Shared, message: Ingest) {
    match message {
        Ingest::Updates(updates) => {
            let mut state = shared.state();
            for update in updates {
                state.apply(update, |lost| shared.coverage(lost));
            }
        }
        Ingest::Drain(done) => {
            let _ = done.send(());
        }
    }
}

/// Ends, as unknown, every row in flight whose writer stopped tracking it and whose last update
/// is neither applied nor queued.
fn sweep(shared: &Shared, receiver: &mut mpsc::Receiver<Ingest>) {
    let closed: Vec<_> = shared
        .state()
        .scopes
        .iter()
        .flat_map(|(scope, rows)| {
            rows.live
                .iter()
                .filter(|(_, live)| !live.tracker.is_open())
                .map(move |(key, _)| (scope.clone(), key.clone()))
        })
        .collect();
    if closed.is_empty() {
        return;
    }
    // A writer queues its last update before it stops tracking, so every update of these rows
    // that wasn't dropped is among the ones queued now.
    for _ in 0..receiver.len() {
        match receiver.try_recv() {
            Ok(message) => handle(shared, message),
            Err(_) => break,
        }
    }

    let ended_at = shared.clock.wall_now();
    let mut state = shared.state();
    let State { scopes, changes } = &mut *state;
    for (scope, key) in closed {
        let Some(rows) = scopes.get_mut(&scope) else {
            continue;
        };
        let Some(live) = rows.live.remove(&key) else {
            continue;
        };
        let mut row = live.row;
        row.state = RecentRequestState::Unknown;
        row.finished_at = Some(ended_at);
        debug!(
            event_kind = "recent_request_ended_unknown",
            scope = ?scope,
            "recent request row ended without its last update"
        );
        rows.finish(changes, &scope, row);
    }
}

/// Counts the updates recorders dropped against their scopes.
fn count_dropped(shared: &Shared) {
    if !shared.has_dropped.swap(false, Ordering::AcqRel) {
        return;
    }
    let dropped = std::mem::take(
        &mut *shared
            .dropped
            .lock()
            .unwrap_or_else(|value| value.into_inner()),
    );
    let mut state = shared.state();
    let State { scopes, changes } = &mut *state;
    for (scope, count) in dropped {
        scopes
            .entry(scope.clone())
            .or_default()
            .lose(changes, &scope, count, |lost| shared.coverage(lost));
    }
}

/// Sort key of a row: start time, then request identity, then attempt.
fn display_order(row: &RecentRequest) -> (SystemTime, &str, u32) {
    (row.started_at, row.key.request_id.as_str(), row.key.attempt)
}
