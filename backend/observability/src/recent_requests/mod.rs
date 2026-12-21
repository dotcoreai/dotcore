//! Keeps and follows recent inference requests and attempts in memory.
//!
//! Each route and deployment keeps bounded live rows and the latest finished rows by finish time,
//! apart from aggregate metrics. Writers never wait: the history counts dropped updates and ends
//! rows whose last update never arrived. Each watched scope has its own bounded change feed, so
//! traffic elsewhere cannot make a watch fall behind.

mod row;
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
const MAX_IN_FLIGHT_ROWS: usize = 256;

/// Most finished rows one scope keeps, newest by finish time.
const MAX_FINISHED_ROWS: usize = 100;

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
        assert!(
            changes_capacity > 0,
            "recent request watch buffer must be positive"
        );
        let shared = Arc::new(Shared {
            retained_since: clock.wall_now(),
            clock,
            sweep_interval: metrics.store_sweep_interval,
            heartbeat_interval: watch.heartbeat_interval,
            changes_capacity,
            state: Mutex::new(State {
                scopes: HashMap::new(),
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

    /// Identities with rows, recorded losses or open watches in the history. These can be checked
    /// for removal without holding the history lock.
    pub fn tracked_scopes(&self) -> Vec<RecentRequestScope> {
        self.shared.state().scopes.keys().cloned().collect()
    }

    /// Drops the rows of scopes confirmed removed and ends their watches. A scope the history no
    /// longer tracks is ignored.
    pub fn retire_scopes(&self, removed: impl IntoIterator<Item = RecentRequestScope>) {
        let mut state = self.shared.state();
        for scope in removed {
            let Some(rows) = state.scopes.remove(&scope) else {
                continue;
            };
            rows.emit(|| ScopeEvent::Retired);
            debug!(
                event_kind = "recent_request_scope_retired",
                scope = ?scope,
                "recent request scope retired"
            );
        }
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
}

impl Drop for RecentRequestHistory {
    fn drop(&mut self) {
        self.task.abort();
        // Closing the feeds ends all open watches, even when recorders still share the history.
        for rows in self.shared.state().scopes.values_mut() {
            rows.feed = None;
        }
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

    /// Size of the change buffer for each watched scope. A watch that falls behind it ends.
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
    changes_capacity: usize,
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

/// Recent request history by route or deployment.
struct State {
    scopes: HashMap<RecentRequestScope, ScopeRows>,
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
        if let Some(rows) = self.scopes.get_mut(&scope)
            && let Some(live) = rows.live.get_mut(&row.key)
        {
            if step <= live.step {
                return;
            }
            if !row.state.is_finished() {
                live.row = row.clone();
                live.step = step;
                rows.emit(|| ScopeEvent::Upsert(Box::new(row)));
                return;
            }
            rows.finish(row);
            return;
        }
        if tracker.mark_recorded() {
            return;
        }

        let rows = self.scopes.entry(scope).or_default();
        if row.state.is_finished() {
            rows.finish(row);
        } else if rows.live.len() >= MAX_IN_FLIGHT_ROWS {
            tracker.unmark_recorded();
            rows.lose(1, &coverage);
        } else {
            rows.live.insert(
                row.key.clone(),
                LiveRow {
                    row: row.clone(),
                    step,
                    tracker,
                },
            );
            rows.emit(|| ScopeEvent::Upsert(Box::new(row)));
        }
    }
}

/// Rows one scope keeps.
#[derive(Default)]
struct ScopeRows {
    live: HashMap<RecentRequestKey, LiveRow>,

    /// Finished rows, ordered by finish time and then key, oldest first.
    finished: VecDeque<RecentRequest>,
    lost_updates: u64,

    /// Created on the first watch and released when the last one closes.
    feed: Option<broadcast::Sender<Arc<ScopeEvent>>>,
}

impl ScopeRows {
    /// Keeps the latest finished rows by timestamp, and ends the live row if one was shown.
    fn finish(&mut self, row: RecentRequest) {
        let was_live = self.live.remove(&row.key).is_some();
        let order = finish_order(&row);
        let full = self.finished.len() == MAX_FINISHED_ROWS;
        if full
            && self
                .finished
                .front()
                .is_some_and(|old| finish_order(old) >= order)
        {
            if was_live {
                // Readers following the live row still see its outcome before it leaves the table.
                let key = row.key.clone();
                self.emit(|| ScopeEvent::Upsert(Box::new(row)));
                self.emit(|| ScopeEvent::Removed(key));
            }
            return;
        }

        let evicted = full.then(|| self.finished.pop_front()).flatten();
        let index = self
            .finished
            .partition_point(|old| finish_order(old) < order);
        self.finished.insert(index, row.clone());
        self.emit(|| ScopeEvent::Upsert(Box::new(row)));
        if let Some(evicted) = evicted {
            self.emit(|| ScopeEvent::Removed(evicted.key));
        }
    }

    /// Counts `count` updates of the scope the history could not record.
    fn lose(&mut self, count: u64, coverage: impl Fn(u64) -> RecentRequestsCoverage) {
        self.lost_updates += count;
        let coverage = coverage(self.lost_updates);
        self.emit(|| ScopeEvent::Coverage(coverage));
    }

    fn is_idle(&self) -> bool {
        self.live.is_empty()
            && self.finished.is_empty()
            && self.lost_updates == 0
            && self.feed.is_none()
    }

    fn subscribe(&mut self, capacity: usize) -> broadcast::Receiver<Arc<ScopeEvent>> {
        if let Some(feed) = &self.feed {
            return feed.subscribe();
        }
        let (feed, receiver) = broadcast::channel(capacity);
        self.feed = Some(feed);
        receiver
    }

    /// Builds a change only if a watch of this scope can receive it.
    fn emit(&self, event: impl FnOnce() -> ScopeEvent) {
        if let Some(feed) = self.feed.as_ref().filter(|feed| feed.receiver_count() > 0) {
            let _ = feed.send(Arc::new(event()));
        }
    }
}

/// A row in flight, with the last step applied and its writer's tracker.
struct LiveRow {
    row: RecentRequest,
    step: u32,
    tracker: Arc<RowTracker>,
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
    for (scope, key) in closed {
        let Some(rows) = state.scopes.get_mut(&scope) else {
            continue;
        };
        let Some(live) = rows.live.get(&key) else {
            continue;
        };
        let mut row = live.row.clone();
        row.state = RecentRequestState::Unknown;
        row.finished_at = Some(ended_at);
        debug!(
            event_kind = "recent_request_ended_unknown",
            scope = ?scope,
            "recent request row ended without its last update"
        );
        rows.finish(row);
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
    for (scope, count) in dropped {
        state
            .scopes
            .entry(scope)
            .or_default()
            .lose(count, |lost| shared.coverage(lost));
    }
}

/// Retention order, with untimed finishes before timed ones and stable keys breaking ties.
fn finish_order(row: &RecentRequest) -> (Option<SystemTime>, &RecentRequestKey) {
    (row.finished_at, &row.key)
}

/// Sort key of a row: start time, then request identity, then attempt.
fn display_order(row: &RecentRequest) -> (SystemTime, &str, u32) {
    (row.started_at, row.key.request_id.as_str(), row.key.attempt)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use dotcore_domain::{clock::VirtualClock, timing::Timing};
    use futures_util::StreamExt;

    use super::*;

    #[tokio::test]
    async fn a_busy_scope_never_pushes_out_a_quiet_scopes_finished_rows() {
        let history = History::start(RecentRequestHistoryConfig::default());
        for index in 0..150 {
            history.finish(&route_row("busy", &format!("busy-{index:03}"), index));
            if index % 50 == 0 {
                history.finish(&route_row("quiet", &format!("quiet-{index:03}"), index));
            }
        }

        assert_eq!(
            ids(&history.snapshot(&route("quiet")).await),
            ["quiet-100", "quiet-050", "quiet-000"]
        );
        let busy = ids(&history.snapshot(&route("busy")).await);
        let expected: Vec<_> = (50..150)
            .rev()
            .map(|index| format!("busy-{index:03}"))
            .collect();
        assert_eq!(busy, expected);
    }

    #[tokio::test]
    async fn the_101st_finish_removes_the_earliest_finished_row_whatever_its_start() {
        let history = History::start(RecentRequestHistoryConfig::default());
        let mut watch = history.watch(route("route")).await;
        assert_eq!(watch.snapshot().await.requests, []);

        // The first row to start finishes last, so it outlives rows that started after it.
        let mut first_started = TrackedRow::new(route_row("route", "a-first-started", 0));
        history.publish(&mut first_started);
        assert_eq!(watch.upsert().await.key, first_started.row.key);
        for index in 1..=100 {
            history.finish(&route_row("route", &format!("b-{index:03}"), index));
            assert_eq!(watch.upsert().await.key.request_id, format!("b-{index:03}"));
        }
        finish(&mut first_started.row, 101);
        history.publish(&mut first_started);

        assert_eq!(watch.upsert().await.key.request_id, "a-first-started");
        assert_eq!(watch.removed().await, key("b-001", 0));
        let kept = ids(&history.snapshot(&route("route")).await);
        assert_eq!(kept.len(), MAX_FINISHED_ROWS);
        assert_eq!(kept.first().map(String::as_str), Some("b-100"));
        assert_eq!(kept.last().map(String::as_str), Some("a-first-started"));
    }

    #[tokio::test]
    async fn late_completions_keep_the_latest_finish_times_in_snapshots_and_changes() {
        let history = History::start(RecentRequestHistoryConfig::default());
        let scope = deployment("deployment");
        let finished_attempt = |id: &str, attempt, started_at, finished_at| {
            let mut row = attempt_row("deployment", id, attempt, started_at);
            finish(&mut row, finished_at);
            row
        };

        let mut old = TrackedRow::new(attempt_row("deployment", "old-live", 1, 0));
        history.publish(&mut old);
        for index in 0..MAX_FINISHED_ROWS - 2 {
            let id = format!("newer-{index:03}");
            history.finish(&finished_attempt(&id, 1, 1, 20 + index as u64));
        }
        // The oldest finishes arrive last, in reverse order of their keys.
        history.finish(&finished_attempt("b", 1, 1, 10));
        history.finish(&finished_attempt("a", 1, 8, 10));
        let mut watch = history.watch(scope.clone()).await;
        let mut client: BTreeMap<_, _> = watch
            .snapshot()
            .await
            .requests
            .into_iter()
            .map(|row| (row.key.clone(), row))
            .collect();

        let second_attempt = finished_attempt("b", 2, 1, 10);
        let third_attempt = finished_attempt("b", 3, 1, 10);
        history.finish(&second_attempt);
        history.finish(&third_attempt);
        history.finish(&finished_attempt("z-unseen", 1, 0, 9));
        finish(&mut old.row, 9);
        history.publish(&mut old);

        for expected in [
            RecentRequestEvent::Upsert(second_attempt),
            RecentRequestEvent::Removed(key("a", 1)),
            RecentRequestEvent::Upsert(third_attempt),
            RecentRequestEvent::Removed(key("b", 1)),
            RecentRequestEvent::Upsert(old.row.clone()),
            RecentRequestEvent::Removed(old.row.key.clone()),
        ] {
            let event = watch.next().await.event;
            assert_eq!(event, expected);
            match event {
                RecentRequestEvent::Upsert(row) => {
                    client.insert(row.key.clone(), row);
                }
                RecentRequestEvent::Removed(key) => {
                    assert!(client.remove(&key).is_some(), "missing row {key:?}");
                }
                other => panic!("unexpected change: {other:?}"),
            }
        }

        let reopened = history.watch(scope).await.snapshot().await;
        assert_eq!(reopened.requests.len(), MAX_FINISHED_ROWS);
        assert_eq!(
            reopened
                .requests
                .into_iter()
                .map(|row| (row.key.clone(), row))
                .collect::<BTreeMap<_, _>>(),
            client
        );
    }

    #[tokio::test]
    async fn rows_starting_together_order_by_request_then_attempt_and_never_move() {
        let history = History::start(RecentRequestHistoryConfig::default());
        let mut rows: Vec<_> = ["a", "c", "b"]
            .into_iter()
            .map(|id| TrackedRow::new(route_row("route", id, 0)))
            .collect();
        for row in &mut rows {
            history.publish(row);
        }
        let mut attempts: Vec<_> = [1, 2]
            .into_iter()
            .map(|attempt| TrackedRow::new(attempt_row("deployment", "a", attempt, 0)))
            .collect();
        for attempt in &mut attempts {
            history.publish(attempt);
        }
        assert_eq!(
            ids(&history.snapshot(&route("route")).await),
            ["c", "b", "a"]
        );

        finish(&mut rows[2].row, 5);
        history.publish(&mut rows[2]);

        let snapshot = history.snapshot(&route("route")).await;
        assert_eq!(ids(&snapshot), ["c", "b", "a"]);
        assert_eq!(snapshot.requests[1].state, RecentRequestState::Succeeded);
        let deployment = history.snapshot(&deployment("deployment")).await;
        assert_eq!(
            deployment
                .requests
                .iter()
                .map(|row| row.key.clone())
                .collect::<Vec<_>>(),
            [key("a", 2), key("a", 1)]
        );
    }

    #[tokio::test]
    async fn in_flight_rows_past_the_bound_are_counted_lost_and_can_still_finish() {
        let history = History::start(RecentRequestHistoryConfig::default());
        let mut rows: Vec<_> = (0..=MAX_IN_FLIGHT_ROWS)
            .map(|index| TrackedRow::new(route_row("route", &format!("{index:03}"), 0)))
            .collect();
        for row in &mut rows {
            history.publish(row);
        }

        let snapshot = history.snapshot(&route("route")).await;
        assert_eq!(snapshot.requests.len(), MAX_IN_FLIGHT_ROWS);
        assert!(!ids(&snapshot).contains(&"256".to_owned()));
        assert_eq!(snapshot.coverage.lost_updates, 1);

        // Once room frees, a later update of the row that didn't fit records it.
        finish(&mut rows[0].row, 1);
        history.publish(&mut rows[0]);
        finish(&mut rows[256].row, 1);
        history.publish(&mut rows[256]);

        let snapshot = history.snapshot(&route("route")).await;
        let overflowed = snapshot
            .requests
            .iter()
            .find(|row| row.key.request_id == "256")
            .expect("the overflowed row after it finished");
        assert_eq!(overflowed.state, RecentRequestState::Succeeded);
        assert_eq!(snapshot.requests.len(), MAX_IN_FLIGHT_ROWS + 1);
        assert_eq!(snapshot.coverage.lost_updates, 1);
    }

    #[tokio::test]
    async fn late_and_repeated_updates_never_move_a_row_back_or_finish_it_twice() {
        let history = History::start(RecentRequestHistoryConfig::default());
        let mut watch = history.watch(route("route")).await;
        watch.snapshot().await;
        let mut tracked = TrackedRow::new(route_row("route", "request", 0));
        let processing = tracked.update();
        tracked.row.state = RecentRequestState::Generating;
        let generating = tracked.update();
        finish(&mut tracked.row, 3);
        let finished = tracked.update();

        for update in [
            &processing,
            &generating,
            &processing,
            &finished,
            &generating,
            &finished,
        ] {
            history.recorder.publish(vec![update.clone()]);
        }
        let states = [
            watch.upsert().await.state,
            watch.upsert().await.state,
            watch.upsert().await.state,
        ];

        assert_eq!(
            states,
            [
                RecentRequestState::Processing,
                RecentRequestState::Generating,
                RecentRequestState::Succeeded
            ]
        );
        // Evicted by later rows, the request's stale updates still never bring it back.
        for index in 0..MAX_FINISHED_ROWS {
            history.finish(&route_row("route", &format!("later-{index:03}"), 4));
        }
        history.recorder.publish(vec![generating, finished]);
        let snapshot = history.snapshot(&route("route")).await;
        assert!(!ids(&snapshot).contains(&"request".to_owned()));
        assert_eq!(snapshot.requests.len(), MAX_FINISHED_ROWS);
    }

    #[tokio::test]
    async fn a_retired_scope_drops_its_rows_and_ends_its_watches_and_a_new_one_starts_empty() {
        let history = History::start(RecentRequestHistoryConfig::default());
        let mut live = TrackedRow::new(route_row("route-a", "live", 0));
        history.publish(&mut live);
        history.finish(&route_row("route-a", "finished", 0));
        let mut watch = history.watch(route("route-a")).await;
        assert_eq!(ids(&watch.snapshot().await), ["live", "finished"]);

        history.history.retire_scopes([route("route-a")]);

        assert_eq!(watch.error().await, RecentRequestWatchError::ScopeRetired);
        // The request still going on the removed route never brings its rows back.
        finish(&mut live.row, 1);
        history.publish(&mut live);
        assert_eq!(history.snapshot(&route("route-a")).await.requests, []);
        // A route created since has its own identity and starts empty.
        assert_eq!(history.snapshot(&route("route-b")).await.requests, []);
        history.finish(&route_row("route-b", "new", 2));
        assert_eq!(ids(&history.snapshot(&route("route-b")).await), ["new"]);
    }

    #[tokio::test]
    async fn a_restarted_history_starts_empty_from_its_own_start() {
        let clock = VirtualClock::starting_at(origin());
        let history = History::start_on(RecentRequestHistoryConfig::default(), clock.clone());
        history.finish(&route_row("route", "before", 0));
        let mut watch = history.watch(route("route")).await;
        watch.snapshot().await;

        drop(history);
        assert_eq!(watch.error().await, RecentRequestWatchError::Stopped);
        clock.advance(Duration::from_secs(60));
        let restarted = History::start_on(RecentRequestHistoryConfig::default(), clock.clone());

        assert_eq!(
            restarted.snapshot(&route("route")).await,
            RecentRequestsSnapshot {
                requests: Vec::new(),
                coverage: RecentRequestsCoverage {
                    retained_since: origin() + Duration::from_secs(60),
                    lost_updates: 0,
                },
            }
        );
    }

    #[tokio::test]
    async fn a_reopened_watch_gets_a_snapshot_of_everything_that_changed_while_away() {
        let history = History::start(RecentRequestHistoryConfig::default());
        let mut running = TrackedRow::new(route_row("route", "running", 0));
        history.publish(&mut running);
        let scope = route("route");
        let mut watch = history.watch(scope.clone()).await;
        let mut other = history.watch(scope.clone()).await;
        assert_eq!(watch.snapshot().await, other.snapshot().await);

        drop(watch);
        let receivers = history.history.shared.state().scopes[&scope]
            .feed
            .as_ref()
            .map(broadcast::Sender::receiver_count);
        assert_eq!(receivers, Some(1));
        drop(other);
        assert!(history.history.shared.state().scopes[&scope].feed.is_none());
        assert_eq!(history.history.open_watches(), 0);

        running.row.state = RecentRequestState::Generating;
        history.publish(&mut running);
        for index in 0..=MAX_FINISHED_ROWS {
            history.finish(&route_row("route", &format!("{index:03}"), 1));
        }

        let mut reopened = history.watch(scope.clone()).await;
        let snapshot = reopened.snapshot().await;
        assert_eq!(snapshot, history.snapshot(&scope).await);
        assert_eq!(snapshot.requests.len(), MAX_FINISHED_ROWS + 1);
        assert_eq!(snapshot.requests[100].state, RecentRequestState::Generating);
    }

    #[tokio::test]
    async fn an_end_dropped_on_a_full_queue_is_counted_and_its_row_ends_unknown_at_the_sweep() {
        let clock = VirtualClock::starting_at(origin());
        let history = History::start_on(
            RecentRequestHistoryConfig {
                queue_capacity: 1,
                ..RecentRequestHistoryConfig::default()
            },
            clock.clone(),
        );
        let mut ending = TrackedRow::new(route_row("route", "ending", 0));
        let mut going_on = TrackedRow::new(route_row("route", "going-on", 0));
        // Nothing runs the history in between, so only the first update fits the queue.
        history.publish(&mut ending);
        finish(&mut ending.row, 1);
        history.publish(&mut ending);
        drop(ending);

        let snapshot = history.snapshot(&route("route")).await;
        assert_eq!(ids(&snapshot), ["ending"]);
        assert_eq!(snapshot.coverage.lost_updates, 1);
        assert_eq!(snapshot.requests[0].state, RecentRequestState::Processing);

        history.publish(&mut going_on);
        clock.advance(Timing::test().metrics.store_sweep_interval);
        let snapshot = history.snapshot(&route("route")).await;

        let ended = &snapshot.requests[1];
        assert_eq!(
            (ended.state, ended.finished_at),
            (
                RecentRequestState::Unknown,
                Some(origin() + Timing::test().metrics.store_sweep_interval)
            )
        );
        assert_eq!(snapshot.requests[0].state, RecentRequestState::Processing);
    }

    #[tokio::test]
    async fn a_stalled_watch_never_holds_back_recording_and_ends_behind() {
        let history = History::start(RecentRequestHistoryConfig {
            changes_capacity: 4,
            ..RecentRequestHistoryConfig::default()
        });
        let busy = deployment("busy");
        let mut stalled = history.watch(busy.clone()).await;
        assert_eq!(stalled.snapshot().await.requests, []);
        let mut quiet = history.watch(route("quiet")).await;
        assert_eq!(quiet.snapshot().await.requests, []);

        for index in 0..20 {
            history.finish(&attempt_row("busy", &format!("{index:02}"), 1, index));
        }

        let snapshot = history.snapshot(&busy).await;
        assert_eq!(snapshot.requests.len(), 20);
        assert_eq!(snapshot.coverage.lost_updates, 0);
        assert_eq!(stalled.error().await, RecentRequestWatchError::Lagged);
        assert!(stalled.0.next().await.is_none());

        let update = route_row("quiet", "quiet-request", 1);
        history.finish(&update);
        assert_eq!(quiet.upsert().await.key, update.key);
    }

    #[tokio::test]
    async fn watches_past_the_cap_are_refused_and_an_ended_one_frees_its_place() {
        let history = History::start(RecentRequestHistoryConfig {
            max_watches: 1,
            ..RecentRequestHistoryConfig::default()
        });
        let first = history.history.watch(route("route")).await;

        assert_eq!(
            history.history.watch(route("other")).await.err(),
            Some(RecentRequestWatchError::TooManyWatches { limit: 1 })
        );
        drop(first);
        assert_eq!(history.history.open_watches(), 0);
        assert!(history.history.watch(route("other")).await.is_ok());
    }

    #[tokio::test]
    async fn an_idle_watch_beats_and_never_sees_another_scopes_rows() {
        let clock = VirtualClock::starting_at(origin());
        let history = History::start_on(RecentRequestHistoryConfig::default(), clock.clone());
        let mut watch = history.watch(route("route-a")).await;
        watch.snapshot().await;

        history.finish(&route_row("route-b", "other", 0));
        history.snapshot(&route("route-b")).await;
        clock.advance(Timing::test().watch.heartbeat_interval);

        let message = watch.next().await;
        assert_eq!(
            message,
            RecentRequestMessage {
                sent_at: origin() + Timing::test().watch.heartbeat_interval,
                event: RecentRequestEvent::Heartbeat,
            }
        );
    }

    /// A history on a virtual clock, with a recorder handing it updates as the router does.
    struct History {
        history: RecentRequestHistory,
        recorder: Arc<dyn RecentRequestRecorder>,
    }

    impl History {
        fn start(config: RecentRequestHistoryConfig) -> Self {
            Self::start_on(config, VirtualClock::starting_at(origin()))
        }

        fn start_on(config: RecentRequestHistoryConfig, clock: VirtualClock) -> Self {
            let history = RecentRequestHistory::start(
                config,
                Timing::test().metrics,
                Timing::test().watch,
                Arc::new(clock),
            );
            Self {
                recorder: history.recorder(),
                history,
            }
        }

        /// Hands the history `row` as it stands now.
        fn publish(&self, row: &mut TrackedRow) {
            self.recorder.publish(vec![row.update()]);
        }

        /// Hands the history `row` as one finished update, finishing it when it isn't.
        fn finish(&self, row: &RecentRequest) {
            let mut row = TrackedRow::new(row.clone());
            if !row.row.state.is_finished() {
                let started = row.row.started_at;
                finish(&mut row.row, unix_seconds(started));
            }
            self.publish(&mut row);
        }

        async fn snapshot(&self, scope: &RecentRequestScope) -> RecentRequestsSnapshot {
            self.history.snapshot(scope).await
        }

        async fn watch(&self, scope: RecentRequestScope) -> Watch {
            Watch(self.history.watch(scope).await.expect("watch opens"))
        }
    }

    struct Watch(RecentRequestWatch);

    impl Watch {
        async fn next(&mut self) -> RecentRequestMessage {
            dotcore_domain::real_time::bound(Duration::from_secs(10), self.0.next())
                .await
                .expect("watch message deadline")
                .expect("watch message")
                .expect("watch continues")
        }

        async fn snapshot(&mut self) -> RecentRequestsSnapshot {
            match self.next().await.event {
                RecentRequestEvent::Snapshot(snapshot) => snapshot,
                other => panic!("expected a snapshot, got {other:?}"),
            }
        }

        async fn upsert(&mut self) -> RecentRequest {
            match self.next().await.event {
                RecentRequestEvent::Upsert(row) => row,
                other => panic!("expected an upsert, got {other:?}"),
            }
        }

        async fn removed(&mut self) -> RecentRequestKey {
            match self.next().await.event {
                RecentRequestEvent::Removed(key) => key,
                other => panic!("expected a removal, got {other:?}"),
            }
        }

        async fn error(&mut self) -> RecentRequestWatchError {
            let mut last_event = None;
            dotcore_domain::real_time::bound(Duration::from_secs(10), async {
                loop {
                    match self.0.next().await.expect("watch ended without an error") {
                        Ok(message) => last_event = Some(message.event),
                        Err(error) => return error,
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("watch error deadline; last event: {last_event:?}"))
        }
    }

    fn origin() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn unix_seconds(at: SystemTime) -> u64 {
        at.duration_since(origin()).expect("after origin").as_secs()
    }

    fn route(id: &str) -> RecentRequestScope {
        RecentRequestScope::Route(id.to_owned())
    }

    fn deployment(id: &str) -> RecentRequestScope {
        RecentRequestScope::Deployment(id.to_owned())
    }

    fn key(request_id: &str, attempt: u32) -> RecentRequestKey {
        RecentRequestKey {
            request_id: request_id.to_owned(),
            attempt,
        }
    }

    /// A processing request on `route` started `seconds` after the origin.
    fn route_row(route: &str, request_id: &str, seconds: u64) -> RecentRequest {
        RecentRequest::new(
            key(request_id, 0),
            RecentRequestState::Processing,
            true,
            origin() + Duration::from_secs(seconds),
            route.to_owned(),
        )
    }

    /// A processing attempt on `deployment` started `seconds` after the origin.
    fn attempt_row(
        deployment: &str,
        request_id: &str,
        attempt: u32,
        seconds: u64,
    ) -> RecentRequest {
        RecentRequest {
            model_deployment_id: Some(deployment.to_owned()),
            ..RecentRequest::new(
                key(request_id, attempt),
                RecentRequestState::Processing,
                true,
                origin() + Duration::from_secs(seconds),
                "route".to_owned(),
            )
        }
    }

    /// Finishes `row` successfully `seconds` after the origin.
    fn finish(row: &mut RecentRequest, seconds: u64) {
        row.state = RecentRequestState::Succeeded;
        row.finished_at = Some(origin() + Duration::from_secs(seconds));
    }

    fn ids(snapshot: &RecentRequestsSnapshot) -> Vec<String> {
        snapshot
            .requests
            .iter()
            .map(|row| row.key.request_id.clone())
            .collect()
    }
}
