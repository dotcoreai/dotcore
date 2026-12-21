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

    history
        .history
        .retain_scopes(|scope| *scope != route("route-a"));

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
    let mut watch = history.watch(route("route")).await;
    watch.snapshot().await;
    drop(watch);
    assert_eq!(history.history.open_watches(), 0);

    running.row.state = RecentRequestState::Generating;
    history.publish(&mut running);
    for index in 0..=MAX_FINISHED_ROWS {
        history.finish(&route_row("route", &format!("{index:03}"), 1));
    }

    let mut reopened = history.watch(route("route")).await;
    let snapshot = reopened.snapshot().await;
    assert_eq!(snapshot, history.snapshot(&route("route")).await);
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
    let mut stalled = history.watch(route("route")).await;
    stalled.snapshot().await;

    for index in 0..20 {
        history.finish(&route_row("route", &format!("{index:02}"), index));
    }

    let snapshot = history.snapshot(&route("route")).await;
    assert_eq!(snapshot.requests.len(), 20);
    assert_eq!(snapshot.coverage.lost_updates, 0);
    assert_eq!(stalled.error().await, RecentRequestWatchError::Lagged);
    assert!(stalled.0.next().await.is_none());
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
        loop {
            let message = dotcore_domain::real_time::bound(Duration::from_secs(10), self.0.next())
                .await
                .expect("watch message deadline")
                .expect("watch message");
            match message {
                Ok(_) => continue,
                Err(error) => return error,
            }
        }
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
fn attempt_row(deployment: &str, request_id: &str, attempt: u32, seconds: u64) -> RecentRequest {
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
