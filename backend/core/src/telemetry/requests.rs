//! Request batches: the site manager's router reports each request it served on an engine start,
//! and about once a minute each launch's requests become one request batch line.
//!
//! Reporting a request does no I/O and waits on nothing: it updates the launch's open batch under
//! one short lock, and a background task writes the batches. Every request counts in the batch's
//! load summary. Samples are bounded per batch and in total, past an hourly budget per deployment
//! only a random 1 in k are offered, and a full batch keeps a uniform random subset, so the kept
//! samples stay an unbiased sample and memory stays bounded while the disk stalls. A clean close
//! writes the open batches within a short bound; a crash loses only the open ones.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use dotcore_domain::{
    background_loop::log_unexpected_loop_end, clock::Clock, real_time, timing::TelemetryTiming,
};
use dotcore_proto::dotcore::telemetry::record::v1::{
    DraftCounts, LaunchKey, RecordLine, RequestBatch, RequestContinuity, RequestLoad,
    RequestOutcome, RequestSample, TimingSource, record_line::Line,
};
use tokio::{task::JoinHandle, time::Instant};
use tracing::{info, warn};

use super::{TelemetrySink, new_record_id, record_day};

/// Longest a clean close waits for the open batches to be written.
const CLOSE_WRITE_BOUND: Duration = Duration::from_secs(2);

/// Writes the request batches of the launches one router serves. Clones share the open batches;
/// the writing task stops when the last clone drops.
#[derive(Clone)]
pub(crate) struct RequestRecords {
    shared: Arc<Shared>,
    flusher: Arc<FlusherTask>,
}

impl RequestRecords {
    /// Starts writing batches into `sink` every batch interval of `timing`, on `clock`, with the
    /// production sample limits and randomness. Must run inside a Tokio runtime.
    pub(crate) fn start(
        sink: Arc<dyn TelemetrySink>,
        clock: Arc<dyn Clock>,
        timing: TelemetryTiming,
    ) -> Self {
        Self::start_with(
            sink,
            clock,
            timing,
            SampleLimits::PRODUCTION,
            Box::new(SeededDraw::new()),
        )
    }

    fn start_with(
        sink: Arc<dyn TelemetrySink>,
        clock: Arc<dyn Clock>,
        timing: TelemetryTiming,
        limits: SampleLimits,
        draw: Box<dyn SampleDraw>,
    ) -> Self {
        let shared = Arc::new(Shared {
            sink,
            clock,
            timing,
            limits,
            state: Mutex::new(State {
                open: BTreeMap::new(),
                previous: BTreeMap::new(),
                windows: HashMap::new(),
                buffered: 0,
                left_out: BTreeMap::new(),
                unscoped: Default::default(),
                draw,
            }),
            writing: tokio::sync::Mutex::new(()),
        });
        let flusher = tokio::spawn(log_unexpected_loop_end(
            "telemetry_request_batches",
            flush_every_interval(Arc::clone(&shared)),
        ));
        Self {
            shared,
            flusher: Arc::new(FlusherTask(flusher)),
        }
    }

    /// Counts a request dispatched now to `launch`, with `running` requests on its deployment,
    /// itself included.
    pub(crate) fn request_started(&self, launch: &RequestLaunch, running: u32) {
        let now = self.shared.clock.now();
        let wall = self.shared.clock.wall_now();
        let mut state = self.shared.state();
        let batch = state.batch(launch, now, wall, &self.shared.timing, &self.shared.limits);
        batch.load.started = batch.load.started.saturating_add(1);
        batch.load.most_at_once = batch.load.most_at_once.max(running);
    }

    /// Counts a request of `launch` that started at `started_at` and ends now, with `running`
    /// requests on its deployment just before it ended, and offers its `sample` to the batch. The
    /// sample's offset is set here.
    pub(crate) fn request_finished(
        &self,
        launch: &RequestLaunch,
        running: u32,
        started_at: SystemTime,
        mut sample: RequestSample,
        drafts: Option<DraftCounts>,
    ) {
        let now = self.shared.clock.now();
        let wall = self.shared.clock.wall_now();
        let limits = self.shared.limits;
        let mut state = self.shared.state();
        let State {
            open,
            windows,
            buffered,
            draw,
            ..
        } = &mut *state;
        let batch = open_batch(
            open,
            windows,
            launch,
            now,
            wall,
            &self.shared.timing,
            &limits,
        );
        batch.count_finished(&sample, running, drafts);
        sample.offset_ms = i32::try_from(signed_ms(started_at, batch.opened_at)).unwrap_or(
            if started_at < batch.opened_at {
                i32::MIN
            } else {
                i32::MAX
            },
        );
        batch.offer(sample, draw.as_mut(), buffered, &limits, windows);
    }

    /// Records an attempt whose serving engine could not be confirmed. A known endpoint
    /// scopes the uncertainty without contributing a completion to its load.
    pub(crate) fn request_left_out(&self, deployment_id: &str, scope: Option<&RequestLaunch>) {
        let mut state = self.shared.state();
        if let Some(launch) = scope {
            let batch = state.batch(
                launch,
                self.shared.clock.now(),
                self.shared.clock.wall_now(),
                &self.shared.timing,
                &self.shared.limits,
            );
            batch.unmatched = batch.unmatched.saturating_add(1);
        } else {
            state.unscoped.insert(deployment_id.to_owned());
        }
        *state.left_out.entry(deployment_id.to_owned()).or_default() += 1;
    }

    /// Writes the open batches, waiting at most a short bound for the disk, and stops the
    /// periodic writes.
    pub(crate) async fn close(&self) {
        self.flusher.0.abort();
        if real_time::bound(CLOSE_WRITE_BOUND, write_open_batches(&self.shared, false))
            .await
            .is_err()
        {
            warn!(
                event_kind = "telemetry_request_batches_unwritten",
                "open request batches were not written before shutdown"
            );
        }
    }

    /// Records into `sink` on `clock` with the production timing and limits, for tests of what
    /// reports requests.
    #[cfg(test)]
    pub(crate) fn for_test(sink: Arc<dyn TelemetrySink>, clock: Arc<dyn Clock>) -> Self {
        Self::start(
            sink,
            clock,
            dotcore_domain::timing::Timing::production().telemetry,
        )
    }

    /// Requests waiting in open batches as samples, across every launch.
    #[cfg(test)]
    fn buffered_samples(&self) -> usize {
        self.shared.state().buffered
    }
}

/// The engine start a request was served by, as the router knows it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RequestLaunch {
    pub(crate) key: LaunchKey,

    /// When the engine became ready, on the hosting node's clock.
    pub(crate) ready_at: SystemTime,

    /// Whether the router reached the engine through another node.
    pub(crate) via_peer: bool,
}

/// Bounds on the samples batches keep.
#[derive(Clone, Copy, Debug)]
struct SampleLimits {
    /// Samples kept per deployment within each budget window before thinning starts.
    hourly_budget: u64,

    /// Samples one batch keeps at most.
    per_batch: usize,

    /// Samples every open batch together keeps at most.
    total: usize,
}

impl SampleLimits {
    const PRODUCTION: Self = Self {
        hourly_budget: 3_600,
        per_batch: 1_024,
        total: 16_384,
    };
}

/// Uniform random draws for sampling.
trait SampleDraw: Send {
    /// A uniform draw in `0..bound`; `bound` is at least one.
    fn below(&mut self, bound: u64) -> u64;
}

/// Draws from a SplitMix64 sequence seeded from the operating system's entropy.
struct SeededDraw(u64);

impl SeededDraw {
    fn new() -> Self {
        let mut seed = [0_u8; 8];
        // A clock seed still samples uniformly; only its predictability changes.
        if getrandom::fill(&mut seed).is_err() {
            let nanos = real_time::wall_now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            seed = (nanos as u64).to_le_bytes();
        }
        Self(u64::from_le_bytes(seed))
    }
}

impl SampleDraw for SeededDraw {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^= value >> 31;
        // The widening multiply maps the draw onto the bound with a bias below 2^-32.
        ((u128::from(value) * u128::from(bound)) >> 64) as u64
    }
}

struct Shared {
    sink: Arc<dyn TelemetrySink>,
    clock: Arc<dyn Clock>,
    timing: TelemetryTiming,
    limits: SampleLimits,
    state: Mutex<State>,

    /// Held while batches are written, so the periodic writer and a close never write at once.
    writing: tokio::sync::Mutex<()>,
}

impl Shared {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|value| value.into_inner())
    }
}

struct State {
    open: BTreeMap<BatchKey, OpenBatch>,
    /// Only consecutive active intervals share an epoch. An idle interval drops its state.
    previous: BTreeMap<BatchKey, (u64, u64)>,

    /// Each deployment's current budget window.
    windows: HashMap<String, BudgetWindow>,

    /// Samples held across every open batch.
    buffered: usize,

    /// Requests no batch holds since the last write, by deployment.
    left_out: BTreeMap<String, u64>,
    unscoped: std::collections::BTreeSet<String>,
    draw: Box<dyn SampleDraw>,
}

impl State {
    fn batch(
        &mut self,
        launch: &RequestLaunch,
        now: Instant,
        wall: SystemTime,
        timing: &TelemetryTiming,
        limits: &SampleLimits,
    ) -> &mut OpenBatch {
        open_batch(
            &mut self.open,
            &mut self.windows,
            launch,
            now,
            wall,
            timing,
            limits,
        )
    }
}

/// Deployment, lifecycle generation, engine start and whether a peer served the batch.
type BatchKey = (String, u64, u64, bool);

/// The open batch of `launch`, opened now when it has none.
fn open_batch<'a>(
    open: &'a mut BTreeMap<BatchKey, OpenBatch>,
    windows: &mut HashMap<String, BudgetWindow>,
    launch: &RequestLaunch,
    now: Instant,
    wall: SystemTime,
    timing: &TelemetryTiming,
    limits: &SampleLimits,
) -> &'a mut OpenBatch {
    let key = (
        launch.key.deployment_id.clone(),
        launch.key.lifecycle_generation,
        launch.key.engine_start,
        launch.via_peer,
    );
    open.entry(key).or_insert_with(|| {
        let window = windows
            .entry(launch.key.deployment_id.clone())
            .or_insert(BudgetWindow {
                started: now,
                kept: 0,
            });
        if now.saturating_duration_since(window.started) >= timing.sample_budget_window {
            *window = BudgetWindow {
                started: now,
                kept: 0,
            };
        }
        OpenBatch {
            launch: launch.clone(),
            opened_at: wall,
            load: RequestLoad::default(),
            samples: Vec::new(),
            finished: 0,
            unmatched: 0,
            offered: 0,
            keep_one_in: keep_one_in(window.kept, limits.hourly_budget),
            capacity: None,
        }
    })
}

/// How many samples a deployment kept in its current budget window.
struct BudgetWindow {
    started: Instant,
    kept: u64,
}

/// The thinning a batch opened after `kept` samples of the window applies: none within the
/// budget, then one in two, doubling with each further budget's worth kept.
fn keep_one_in(kept: u64, budget: u64) -> u64 {
    if kept < budget {
        return 1;
    }
    let doublings = ((kept - budget) / budget.max(1) + 1).min(16);
    1 << doublings
}

/// One launch's requests since its batch opened.
struct OpenBatch {
    launch: RequestLaunch,

    /// When the batch opened, on the router's clock.
    opened_at: SystemTime,
    load: RequestLoad,
    samples: Vec<RequestSample>,

    /// Requests that finished in the batch.
    finished: u32,
    unmatched: u32,

    /// Samples that passed thinning.
    offered: u64,

    /// One in how many samples is offered, fixed for the batch so every request of the batch has
    /// the same chance to be kept.
    keep_one_in: u64,

    /// Samples the batch keeps once it can't grow, fixed from then on so later samples get the
    /// same chance as earlier ones.
    capacity: Option<usize>,
}

impl OpenBatch {
    fn count_finished(
        &mut self,
        sample: &RequestSample,
        running: u32,
        drafts: Option<DraftCounts>,
    ) {
        let load = &mut self.load;
        let outcome = match sample.outcome() {
            RequestOutcome::Success => &mut load.succeeded,
            RequestOutcome::Cancelled => &mut load.cancelled,
            RequestOutcome::MemoryRefusal => &mut load.memory_refused,
            RequestOutcome::Rejected => &mut load.rejected,
            RequestOutcome::TimedOutWaiting => &mut load.timed_out_waiting,
            RequestOutcome::EngineError | RequestOutcome::Unspecified => &mut load.other_errors,
        };
        *outcome = outcome.saturating_add(1);
        load.most_at_once = load.most_at_once.max(running);
        if let Some(prompt) = sample.prompt_tokens {
            load.prompt_tokens = load.prompt_tokens.saturating_add(u64::from(prompt));
        }
        if let Some(completion) = sample.completion_tokens {
            load.completion_tokens = load.completion_tokens.saturating_add(u64::from(completion));
        }
        if let (Some(prompt), Some(completion)) = (sample.prompt_tokens, sample.completion_tokens) {
            load.largest_context_tokens = load
                .largest_context_tokens
                .max(u64::from(prompt) + u64::from(completion));
        }
        // Requests whose engine reported no draft counts add nothing, never zero.
        if let Some(drafts) = drafts {
            let total = load.drafts.get_or_insert_default();
            total.proposed_tokens = total.proposed_tokens.saturating_add(drafts.proposed_tokens);
            total.accepted_tokens = total.accepted_tokens.saturating_add(drafts.accepted_tokens);
        }
        self.finished = self.finished.saturating_add(1);
    }

    /// Keeps `sample` when thinning offers it and the batch has room, or in place of a random
    /// kept one once the batch is full: reservoir sampling over the offered samples.
    fn offer(
        &mut self,
        sample: RequestSample,
        draw: &mut dyn SampleDraw,
        buffered: &mut usize,
        limits: &SampleLimits,
        windows: &mut HashMap<String, BudgetWindow>,
    ) {
        if self.keep_one_in > 1 && draw.below(self.keep_one_in) != 0 {
            return;
        }
        self.offered += 1;
        let capacity = match self.capacity {
            Some(capacity) => capacity,
            None if self.samples.len() < limits.per_batch && *buffered < limits.total => {
                self.samples.push(sample);
                *buffered += 1;
                if let Some(window) = windows.get_mut(&self.launch.key.deployment_id) {
                    window.kept += 1;
                }
                return;
            }
            None => *self.capacity.insert(self.samples.len()),
        };
        let slot = draw.below(self.offered);
        if let Some(kept) = usize::try_from(slot)
            .ok()
            .filter(|slot| *slot < capacity)
            .and_then(|slot| self.samples.get_mut(slot))
        {
            *kept = sample;
        }
    }

    fn into_line(mut self, continuity: RequestContinuity) -> RecordLine {
        self.samples.sort_by_key(|sample| sample.offset_ms);
        let dropped = self
            .finished
            .saturating_sub(u32::try_from(self.samples.len()).unwrap_or(u32::MAX));
        RecordLine {
            record_id: new_record_id(),
            key: Some(self.launch.key),
            line: Some(Line::Requests(RequestBatch {
                start_since_ready_ms: signed_ms(self.opened_at, self.launch.ready_at),
                timing_source: TimingSource::Router as i32,
                via_peer: self.launch.via_peer,
                load: Some(self.load),
                dropped_samples: dropped,
                samples: self.samples,
                clock_uncertainty_ms: (!self.launch.via_peer).then_some(0),
                continuity: Some(continuity),
            })),
        }
    }
}

/// Milliseconds from `earlier` to `later`, negative when `later` comes first, saturating.
fn signed_ms(later: SystemTime, earlier: SystemTime) -> i64 {
    match later.duration_since(earlier) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
    }
}

/// Writes the open batches at each batch interval. A write that stalls holds the next one back,
/// while requests keep counting in the batches that open meanwhile.
async fn flush_every_interval(shared: Arc<Shared>) {
    loop {
        shared
            .clock
            .sleep(shared.timing.request_batch_interval)
            .await;
        write_open_batches(&shared, true).await;
    }
}

/// Closes every open batch and writes it to the day file of now.
async fn write_open_batches(shared: &Arc<Shared>, periodic: bool) {
    let _writing = shared.writing.lock().await;
    let now = shared.clock.now();
    let (batches, left_out, previous, unscoped, closed_at) = {
        let mut state = shared.state();
        let batches = std::mem::take(&mut state.open);
        state.buffered = 0;
        let window = shared.timing.sample_budget_window;
        state
            .windows
            .retain(|_, budget| now.saturating_duration_since(budget.started) < window);
        (
            batches,
            std::mem::take(&mut state.left_out),
            std::mem::take(&mut state.previous),
            std::mem::take(&mut state.unscoped),
            periodic.then(|| shared.clock.wall_now()),
        )
    };
    for (deployment_id, requests) in left_out {
        info!(
            event_kind = "telemetry_requests_left_out",
            deployment_id = %deployment_id,
            requests,
            "requests whose engine start could not be told were left out of request batches"
        );
    }
    if batches.is_empty() {
        return;
    }
    let mut next = BTreeMap::new();
    let mut lines = Vec::with_capacity(batches.len());
    for (key, batch) in batches {
        // Only completions consume sequence numbers, even when dispatch was in another batch.
        // The router never witnesses opening, so sequence one stays reserved.
        let (epoch, first) = previous
            .get(&key)
            .map(|&(epoch, first)| (Some(epoch), first))
            .unwrap_or_else(|| (getrandom::u64().ok(), 2));
        let end = closed_at.filter(|time| *time > batch.opened_at);
        let after = first
            .checked_add(u64::from(batch.finished) + u64::from(batch.unmatched))
            .filter(|_| {
                !unscoped.contains(&key.0)
                    && batch.finished < u32::MAX
                    && batch.unmatched < u32::MAX
                    && batch.load.started < u32::MAX
            });
        let continuity = RequestContinuity {
            epoch,
            first_attempt_sequence: Some(first),
            next_attempt_sequence: after,
            end_since_ready_ms: end.map(|time| signed_ms(time, batch.launch.ready_at)),
            terminal: None,
            lost_attempts: after.map(|_| 0),
            unmatched_attempts: after.map(|_| batch.unmatched),
        };
        if let (Some(epoch), Some(after), Some(_)) = (epoch, after, end) {
            next.insert(key, (epoch, after));
        }
        lines.push(batch.into_line(continuity));
    }
    shared.state().previous = next;
    let day = record_day(shared.clock.wall_now());
    let sink = Arc::clone(&shared.sink);
    if let Err(error) = tokio::task::spawn_blocking(move || {
        for line in &lines {
            sink.record_line(line, &day);
        }
    })
    .await
    {
        warn!(
            event_kind = "telemetry_request_batches_failed",
            error = %error,
            "request batches were not written"
        );
    }
}

/// Aborts the periodic writer when dropped.
struct FlusherTask(JoinHandle<()>);

impl Drop for FlusherTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use dotcore_domain::{clock::VirtualClock, timing::Timing};
    use tokio::sync::mpsc;

    use super::*;

    #[tokio::test]
    async fn a_full_production_batch_bounds_encoded_samples_without_losing_load() {
        use crate::telemetry::{FileTelemetrySink, RecordLines};

        let limits = SampleLimits::PRODUCTION;
        let fixture = Fixture::start(limits, vec![limits.per_batch as u64]).await;
        let launch = fixture.launch(READY_SECONDS);
        let sample = RequestSample {
            prompt_tokens: Some(u32::MAX),
            cached_tokens: Some(u32::MAX),
            completion_tokens: Some(u32::MAX),
            images: u32::MAX,
            prefill_ms: Some(u32::MAX),
            decode_ms: Some(u32::MAX),
            most_at_once: u32::MAX,
            outcome: RequestOutcome::Success.into(),
            ..Default::default()
        };
        for _ in 0..=limits.per_batch {
            fixture.records.request_started(&launch, 1);
            fixture.records.request_finished(
                &launch,
                1,
                UNIX_EPOCH,
                sample,
                Some(DraftCounts {
                    proposed_tokens: 2,
                    accepted_tokens: 1,
                }),
            );
        }
        write_open_batches(&fixture.records.shared, true).await;
        let [(line, day)] = fixture.next_lines(1).await.try_into().unwrap();
        let Some(Line::Requests(batch)) = &line.line else {
            panic!("expected a request batch");
        };
        assert_eq!(batch.samples.len(), limits.per_batch);
        assert_eq!(batch.dropped_samples, 1);
        let attempts = u32::try_from(limits.per_batch + 1).unwrap();
        let load = batch.load.as_ref().unwrap();
        assert_eq!((load.started, load.succeeded), (attempts, attempts));
        assert_eq!(
            load.prompt_tokens,
            u64::from(attempts) * u64::from(u32::MAX)
        );
        assert_eq!(
            load.drafts.as_ref().unwrap().accepted_tokens,
            u64::from(attempts)
        );
        assert_eq!(batch.clock_uncertainty_ms, None);
        let sequence = batch.continuity.unwrap();
        assert_eq!(sequence.first_attempt_sequence, Some(2));
        assert_eq!(
            sequence.next_attempt_sequence,
            Some(2 + u64::from(attempts))
        );
        assert_eq!(sequence.lost_attempts, Some(0));

        let directory = tempfile::tempdir().unwrap();
        let sink = FileTelemetrySink::new(directory.path().to_owned());
        let path = sink.append(&line, &day).unwrap();
        let bytes = std::fs::metadata(path).unwrap().len();
        assert!(
            bytes <= 256 * 1024,
            "full request batch encoded to {bytes} bytes"
        );
        let [record] = RecordLines::read(&[directory.path().to_owned()])
            .unwrap()
            .lines
            .try_into()
            .unwrap();
        assert_eq!(record.line, line);
    }

    #[tokio::test]
    async fn missing_edges_interior_loss_and_router_restart_never_prove_continuity() {
        let fixture = Fixture::start(SampleLimits::PRODUCTION, Vec::new()).await;
        let launch = fixture.launch(READY_SECONDS);
        let first = write_attempt(&fixture, &launch).await;
        let missing = write_attempt(&fixture, &launch).await;
        let last = write_attempt(&fixture, &launch).await;

        assert_eq!(first.first_attempt_sequence, Some(2));
        assert_eq!(first.next_attempt_sequence, Some(3));
        assert_eq!(first.epoch, missing.epoch);
        assert_eq!(first.epoch, last.epoch);
        assert_eq!(last.first_attempt_sequence, Some(4));
        assert_eq!(last.next_attempt_sequence, Some(5));
        assert_eq!(first.terminal, None);
        assert_eq!(missing.terminal, None);
        assert_eq!(last.terminal, None);

        let restarted = Fixture::start(SampleLimits::PRODUCTION, Vec::new()).await;
        let resumed = write_attempt(&restarted, &launch).await;
        assert_ne!(resumed.epoch, last.epoch);
        assert_eq!(resumed.first_attempt_sequence, Some(2));
    }

    #[tokio::test]
    async fn idle_flush_and_changes_to_either_launch_number_break_the_chain() {
        let fixture = Fixture::start(SampleLimits::PRODUCTION, Vec::new()).await;
        let mut launch = fixture.launch(READY_SECONDS);
        let first = write_attempt(&fixture, &launch).await;
        write_open_batches(&fixture.records.shared, true).await;
        let resumed = write_attempt(&fixture, &launch).await;
        assert_ne!(resumed.epoch, first.epoch);

        launch.key.engine_start += 1;
        let replacement = write_attempt(&fixture, &launch).await;
        assert_ne!(replacement.epoch, resumed.epoch);
        launch.key.lifecycle_generation += 1;
        let next = write_attempt(&fixture, &launch).await;
        assert_ne!(next.epoch, replacement.epoch);
    }

    #[tokio::test]
    async fn an_unscoped_attempt_leaves_loss_unknown_and_breaks_the_chain() {
        let fixture = Fixture::start(SampleLimits::PRODUCTION, Vec::new()).await;
        let launch = fixture.launch(READY_SECONDS);
        fixture
            .records
            .request_left_out(&launch.key.deployment_id, None);
        let uncertain = write_attempt(&fixture, &launch).await;
        assert_eq!(uncertain.unmatched_attempts, None);
        assert_eq!(uncertain.lost_attempts, None);
        assert_eq!(uncertain.next_attempt_sequence, None);

        let resumed = write_attempt(&fixture, &launch).await;
        assert_ne!(resumed.epoch, uncertain.epoch);
        assert_eq!(resumed.first_attempt_sequence, Some(2));
    }

    #[tokio::test]
    async fn a_batch_counts_every_request_and_keeps_each_sample_at_its_offset() {
        let fixture = Fixture::start(SampleLimits::PRODUCTION, Vec::new()).await;
        let launch = fixture.launch(READY_SECONDS);

        // One request runs alone, then a second one joins it and is cancelled.
        fixture.records.request_started(&launch, 1);
        let first_started = fixture.clock.wall_now();
        fixture.clock.advance(Duration::from_millis(1_500));
        fixture.records.request_started(&launch, 2);
        let second_started = fixture.clock.wall_now();
        fixture.clock.advance(Duration::from_millis(500));
        fixture.records.request_finished(
            &launch,
            2,
            second_started,
            sample(None, None, None, 2, RequestOutcome::Cancelled),
            None,
        );
        fixture.clock.advance(Duration::from_millis(1_000));
        fixture.records.request_finished(
            &launch,
            1,
            first_started,
            sample(
                Some(1_000),
                Some(800),
                Some(200),
                2,
                RequestOutcome::Success,
            ),
            None,
        );

        let mut lines = fixture.flush().await;
        let Some(Line::Requests(batch_line)) = &mut lines[0].0.line else {
            panic!("not a request batch");
        };
        assert!(
            batch_line
                .continuity
                .as_mut()
                .unwrap()
                .epoch
                .take()
                .is_some()
        );

        assert_eq!(
            lines,
            vec![(
                batch(
                    &launch,
                    BatchExpectation {
                        start_since_ready_ms: 60_000,
                        load: RequestLoad {
                            started: 2,
                            succeeded: 1,
                            cancelled: 1,
                            most_at_once: 2,
                            largest_context_tokens: 1_200,
                            prompt_tokens: 1_000,
                            completion_tokens: 200,
                            ..RequestLoad::default()
                        },
                        dropped_samples: 0,
                        samples: vec![
                            RequestSample {
                                offset_ms: 0,
                                ..sample(
                                    Some(1_000),
                                    Some(800),
                                    Some(200),
                                    2,
                                    RequestOutcome::Success
                                )
                            },
                            RequestSample {
                                offset_ms: 1_500,
                                ..sample(None, None, None, 2, RequestOutcome::Cancelled)
                            },
                        ],
                    }
                ),
                "2023-11-14".to_owned()
            )]
        );
    }

    #[tokio::test]
    async fn draft_counts_sum_the_requests_that_reported_them_and_stay_absent_otherwise() {
        let fixture = Fixture::start(SampleLimits::PRODUCTION, Vec::new()).await;
        let launch = fixture.launch(READY_SECONDS);
        let finish = |drafts: Option<(u64, u64)>| {
            fixture.records.request_started(&launch, 1);
            fixture.records.request_finished(
                &launch,
                1,
                fixture.clock.wall_now(),
                sample(Some(10), None, Some(5), 1, RequestOutcome::Success),
                drafts.map(|(proposed_tokens, accepted_tokens)| DraftCounts {
                    proposed_tokens,
                    accepted_tokens,
                }),
            );
        };

        finish(Some((100, 60)));
        finish(None);
        finish(Some((20, 5)));
        let reported = fixture.flush().await;
        finish(None);
        let unreported = fixture.flush().await;

        let drafts = |lines: &[(RecordLine, String)]| match &lines[0].0.line {
            Some(Line::Requests(batch)) => batch.load.unwrap_or_default().drafts,
            other => panic!("not a request batch: {other:?}"),
        };
        assert_eq!(
            drafts(&reported),
            Some(DraftCounts {
                proposed_tokens: 120,
                accepted_tokens: 65,
            })
        );
        assert_eq!(drafts(&unreported), None);
    }

    #[tokio::test]
    async fn a_request_lands_in_the_batch_it_ends_in_with_a_negative_offset() {
        let fixture = Fixture::start(SampleLimits::PRODUCTION, Vec::new()).await;
        let launch = fixture.launch(READY_SECONDS);
        fixture.records.request_started(&launch, 1);
        let started = fixture.clock.wall_now();
        fixture.clock.advance(Duration::from_millis(250));

        let first = fixture.flush().await;
        fixture.clock.advance(Duration::from_millis(750));
        fixture.records.request_finished(
            &launch,
            1,
            started,
            sample(Some(10), None, Some(5), 1, RequestOutcome::Success),
            None,
        );
        let second = fixture.flush().await;

        let load = |line: &(RecordLine, String)| match &line.0.line {
            Some(Line::Requests(batch)) => (
                batch.start_since_ready_ms,
                batch.load.unwrap_or_default().started,
                batch
                    .samples
                    .iter()
                    .map(|sample| sample.offset_ms)
                    .collect::<Vec<_>>(),
            ),
            other => panic!("not a request batch: {other:?}"),
        };
        // The second batch opens when the request ends, 60.75s after it started.
        assert_eq!(
            first.iter().map(load).collect::<Vec<_>>(),
            [(60_000, 1, vec![])]
        );
        assert_eq!(
            second.iter().map(load).collect::<Vec<_>>(),
            [(120_750, 0, vec![-60_750])]
        );
    }

    #[tokio::test]
    async fn a_router_clock_behind_the_ready_time_gives_a_negative_start() {
        let fixture = Fixture::start(SampleLimits::PRODUCTION, Vec::new()).await;
        // The node's clock says the engine became ready 3.5s after the router's now.
        let launch =
            fixture.launch_ready_at(fixture.clock.wall_now() + Duration::from_millis(3_500));
        fixture.records.request_started(&launch, 1);

        let lines = fixture.flush().await;

        let Some(Line::Requests(batch)) = &lines[0].0.line else {
            panic!("not a request batch");
        };
        assert_eq!(batch.start_since_ready_ms, -3_500);
        assert_eq!(batch.clock_uncertainty_ms, None);
        assert_eq!(batch.continuity.unwrap().end_since_ready_ms, Some(56_500));
    }

    #[tokio::test]
    async fn past_the_budget_samples_are_kept_one_in_k_at_random_and_the_load_still_counts_all() {
        // A budget of two: the first batch keeps both, the next keeps one in two, and the one
        // after the second budget one in four. Draws of zero keep a sample.
        let limits = SampleLimits {
            hourly_budget: 2,
            per_batch: 16,
            total: 64,
        };
        let fixture = Fixture::start(limits, vec![1, 0, 1, 0, 3, 3, 2, 3]).await;
        let launch = fixture.launch(READY_SECONDS);

        let mut kept = Vec::new();
        for requests in [2_u32, 4, 4] {
            for request in 0..requests {
                fixture.records.request_started(&launch, 1);
                let started = fixture.clock.wall_now();
                fixture.clock.advance(Duration::from_millis(10));
                fixture.records.request_finished(
                    &launch,
                    1,
                    started,
                    sample(Some(request), None, Some(1), 1, RequestOutcome::Success),
                    None,
                );
            }
            let lines = fixture.flush().await;
            let Some(Line::Requests(batch)) = &lines[0].0.line else {
                panic!("not a request batch");
            };
            let load = batch.load.unwrap_or_default();
            let facts = batch.continuity.as_ref().unwrap();
            assert_eq!(facts.lost_attempts, Some(0));
            assert_eq!(
                facts.next_attempt_sequence.unwrap() - facts.first_attempt_sequence.unwrap(),
                u64::from(requests)
            );
            kept.push((
                load.started,
                load.succeeded,
                batch.dropped_samples,
                batch
                    .samples
                    .iter()
                    .map(|sample| sample.prompt_tokens.unwrap_or_default())
                    .collect::<Vec<_>>(),
            ));
        }

        assert_eq!(
            kept,
            [
                (2, 2, 0, vec![0, 1]),
                (4, 4, 2, vec![1, 3]),
                (4, 4, 4, vec![])
            ]
        );
    }

    #[tokio::test]
    async fn the_budget_starts_again_after_its_window() {
        let limits = SampleLimits {
            hourly_budget: 1,
            per_batch: 16,
            total: 64,
        };
        // A draw of one would thin the sample out if the budget were still spent.
        let fixture = Fixture::start(limits, vec![1]).await;
        let launch = fixture.launch(READY_SECONDS);
        let finish = |fixture: &Fixture| {
            fixture.records.request_finished(
                &launch,
                1,
                fixture.clock.wall_now(),
                sample(Some(1), None, Some(1), 1, RequestOutcome::Success),
                None,
            );
        };

        finish(&fixture);
        let within = fixture.flush().await;
        fixture.clock.advance(Duration::from_secs(60 * 60));
        finish(&fixture);
        let after = fixture.flush().await;

        let samples = |lines: &[(RecordLine, String)]| match &lines[0].0.line {
            Some(Line::Requests(batch)) => batch.samples.len(),
            _ => panic!("not a request batch"),
        };
        assert_eq!((samples(&within), samples(&after)), (1, 1));
    }

    #[tokio::test]
    async fn a_stalled_sink_never_holds_a_request_and_keeps_memory_bounded() {
        let limits = SampleLimits {
            hourly_budget: 1_000,
            per_batch: 4,
            total: 6,
        };
        let (sink, release) = StalledSink::new();
        let fixture = Fixture::start_with_sink(limits, Vec::new(), sink).await;
        let first = fixture.launch(READY_SECONDS);
        let mut second = fixture.launch(READY_SECONDS);
        second.key.deployment_id = "deployment-2".to_owned();

        // The first write stalls with one batch in hand.
        fixture.records.request_started(&first, 1);
        fixture.clock.advance_to_next_wake().await;
        fixture.sink_entered().await;
        for request in 0..50 {
            for launch in [&first, &second] {
                fixture.records.request_started(launch, 1);
                fixture.records.request_finished(
                    launch,
                    1,
                    fixture.clock.wall_now(),
                    sample(Some(request), None, Some(1), 1, RequestOutcome::Success),
                    None,
                );
            }
        }

        // Every request returned while the disk stalled, and the samples held stay bounded: once
        // all six are taken, each batch keeps the three it holds.
        assert_eq!(fixture.records.buffered_samples(), 6);
        release.send(()).expect("release the sink");
        let stalled = fixture.next_lines(1).await;
        let lines = fixture.flush().await;
        let summary = |(line, _): &(RecordLine, String)| match &line.line {
            Some(Line::Requests(batch)) => {
                let load = batch.load.unwrap_or_default();
                (
                    line.key.clone().unwrap_or_default().deployment_id,
                    load.started,
                    load.succeeded,
                    batch.samples.len(),
                    batch.dropped_samples,
                )
            }
            _ => panic!("not a request batch"),
        };
        assert_eq!(
            stalled.iter().map(summary).collect::<Vec<_>>(),
            [("deployment-1".to_owned(), 1, 0, 0, 0)]
        );
        assert_eq!(
            lines.iter().map(summary).collect::<Vec<_>>(),
            [
                ("deployment-1".to_owned(), 50, 50, 3, 47),
                ("deployment-2".to_owned(), 50, 50, 3, 47),
            ]
        );
    }

    #[tokio::test]
    async fn a_close_writes_the_open_batches_at_once() {
        let fixture = Fixture::start(SampleLimits::PRODUCTION, Vec::new()).await;
        let launch = fixture.launch(READY_SECONDS);
        fixture.records.request_started(&launch, 1);

        fixture.records.close().await;

        let lines = fixture.next_lines(1).await;
        let Some(Line::Requests(batch)) = &lines[0].0.line else {
            panic!("not a request batch");
        };
        assert_eq!(batch.load.unwrap_or_default().started, 1);
        assert_eq!(batch.start_since_ready_ms, 60_000);
    }

    #[test]
    fn thinning_doubles_with_each_budget_past_the_first() {
        assert_eq!(
            [0, 99, 100, 199, 200, 300, 100_000].map(|kept| keep_one_in(kept, 100)),
            [1, 1, 2, 2, 4, 8, 1 << 16]
        );
    }

    #[test]
    fn seeded_draws_stay_below_their_bound() {
        let mut draw = SeededDraw(7);

        assert!((0..1_000).all(|_| draw.below(3) < 3));
        assert_eq!(draw.below(1), 0);
    }

    /// 2023-11-14 22:13:20 UTC, the router's start time.
    const START_SECONDS: u64 = 1_700_000_000;

    /// One minute before the router started, when the engines became ready.
    const READY_SECONDS: u64 = START_SECONDS - 60;

    async fn write_attempt(fixture: &Fixture, launch: &RequestLaunch) -> RequestContinuity {
        fixture.records.request_started(launch, 1);
        fixture.records.request_finished(
            launch,
            1,
            fixture.clock.wall_now(),
            sample(None, None, None, 1, RequestOutcome::Success),
            None,
        );
        fixture.clock.advance_to_next_wake().await;
        let lines = fixture.next_lines(1).await;
        let Some(Line::Requests(batch)) = &lines[0].0.line else {
            panic!("not a request batch");
        };
        batch.continuity.unwrap()
    }

    struct Fixture {
        records: RequestRecords,
        clock: VirtualClock,
        lines: tokio::sync::Mutex<mpsc::UnboundedReceiver<(RecordLine, String)>>,
        entered: tokio::sync::Mutex<mpsc::UnboundedReceiver<()>>,
    }

    impl Fixture {
        async fn start(limits: SampleLimits, draws: Vec<u64>) -> Self {
            let (sink, release) = StalledSink::new();
            release.send(()).expect("open sink");
            Self::start_with_sink(limits, draws, sink).await
        }

        /// Starts the records and waits until the writer waits on its first interval.
        async fn start_with_sink(limits: SampleLimits, draws: Vec<u64>, sink: StalledSink) -> Self {
            let clock = VirtualClock::starting_at(UNIX_EPOCH + Duration::from_secs(START_SECONDS));
            let (lines, entered) = (sink.lines_receiver(), sink.entered_receiver());
            let records = RequestRecords::start_with(
                Arc::new(sink),
                Arc::new(clock.clone()),
                Timing::production().telemetry,
                limits,
                Box::new(ScriptedDraw(draws.into())),
            );
            clock.next_wake().await;
            Self {
                records,
                clock,
                lines: tokio::sync::Mutex::new(lines),
                entered: tokio::sync::Mutex::new(entered),
            }
        }

        fn launch(&self, ready_seconds: u64) -> RequestLaunch {
            self.launch_ready_at(UNIX_EPOCH + Duration::from_secs(ready_seconds))
        }

        fn launch_ready_at(&self, ready_at: SystemTime) -> RequestLaunch {
            RequestLaunch {
                key: LaunchKey {
                    deployment_id: "deployment-1".to_owned(),
                    lifecycle_generation: 3,
                    engine_start: 2,
                },
                ready_at,
                via_peer: true,
            }
        }

        /// Lets the periodic writer write the open batches and returns what it wrote.
        async fn flush(&self) -> Vec<(RecordLine, String)> {
            self.clock.advance_to_next_wake().await;
            let mut lines = Vec::new();
            loop {
                let mut receiver = self.lines.lock().await;
                match tokio::time::timeout(Duration::from_millis(200), receiver.recv()).await {
                    Ok(Some(line)) => lines.push(line),
                    _ => return lines,
                }
            }
        }

        async fn next_lines(&self, count: usize) -> Vec<(RecordLine, String)> {
            let mut receiver = self.lines.lock().await;
            let mut lines = Vec::new();
            while lines.len() < count {
                let line = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
                    .await
                    .expect("a line is written")
                    .expect("the sink stays open");
                lines.push(line);
            }
            lines
        }

        async fn sink_entered(&self) {
            tokio::time::timeout(Duration::from_secs(5), self.entered.lock().await.recv())
                .await
                .expect("the writer reaches the sink")
                .expect("the sink stays open");
        }
    }

    /// A sink whose first write waits until released, as a stalled disk does.
    struct StalledSink {
        gate: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        lines: mpsc::UnboundedSender<(RecordLine, String)>,
        lines_receiver: std::sync::Mutex<Option<mpsc::UnboundedReceiver<(RecordLine, String)>>>,
        entered: mpsc::UnboundedSender<()>,
        entered_receiver: std::sync::Mutex<Option<mpsc::UnboundedReceiver<()>>>,
    }

    impl StalledSink {
        fn new() -> (Self, std::sync::mpsc::Sender<()>) {
            let (release, released) = std::sync::mpsc::channel();
            let (lines, lines_receiver) = mpsc::unbounded_channel();
            let (entered, entered_receiver) = mpsc::unbounded_channel();
            (
                Self {
                    gate: std::sync::Mutex::new(Some(released)),
                    lines,
                    lines_receiver: std::sync::Mutex::new(Some(lines_receiver)),
                    entered,
                    entered_receiver: std::sync::Mutex::new(Some(entered_receiver)),
                },
                release,
            )
        }

        fn lines_receiver(&self) -> mpsc::UnboundedReceiver<(RecordLine, String)> {
            self.lines_receiver
                .lock()
                .expect("lines receiver")
                .take()
                .expect("taken once")
        }

        fn entered_receiver(&self) -> mpsc::UnboundedReceiver<()> {
            self.entered_receiver
                .lock()
                .expect("entered receiver")
                .take()
                .expect("taken once")
        }
    }

    impl TelemetrySink for StalledSink {
        fn record_line(&self, line: &RecordLine, day: &str) {
            let _ = self.entered.send(());
            // Only the first write waits; later ones find the gate open.
            let mut gate = self.gate.lock().expect("release gate");
            if let Some(released) = gate.take() {
                let _ = released.recv();
            }
            drop(gate);
            let mut line = line.clone();
            assert_eq!(line.record_id.len(), 32, "a fresh record id");
            line.record_id.clear();
            let _ = self.lines.send((line, day.to_owned()));
        }

        fn recorded_launches_and_memory(&self) -> crate::telemetry::ReadBackLines {
            crate::telemetry::ReadBackLines::default()
        }
    }

    /// Draws a scripted sequence, then zero.
    struct ScriptedDraw(VecDeque<u64>);

    impl SampleDraw for ScriptedDraw {
        fn below(&mut self, bound: u64) -> u64 {
            self.0.pop_front().map_or(0, |draw| draw % bound)
        }
    }

    struct BatchExpectation {
        start_since_ready_ms: i64,
        load: RequestLoad,
        dropped_samples: u32,
        samples: Vec<RequestSample>,
    }

    fn batch(launch: &RequestLaunch, expected: BatchExpectation) -> RecordLine {
        RecordLine {
            record_id: String::new(),
            key: Some(launch.key.clone()),
            line: Some(Line::Requests(RequestBatch {
                start_since_ready_ms: expected.start_since_ready_ms,
                timing_source: TimingSource::Router as i32,
                via_peer: launch.via_peer,
                load: Some(expected.load),
                dropped_samples: expected.dropped_samples,
                samples: expected.samples,
                continuity: Some(RequestContinuity {
                    epoch: None,
                    first_attempt_sequence: Some(2),
                    next_attempt_sequence: Some(4),
                    end_since_ready_ms: Some(120_000),
                    terminal: None,
                    lost_attempts: Some(0),
                    unmatched_attempts: Some(0),
                }),
                clock_uncertainty_ms: None,
            })),
        }
    }

    fn sample(
        prompt: Option<u32>,
        cached: Option<u32>,
        completion: Option<u32>,
        most_at_once: u32,
        outcome: RequestOutcome,
    ) -> RequestSample {
        RequestSample {
            offset_ms: 0,
            prompt_tokens: prompt,
            cached_tokens: cached,
            completion_tokens: completion,
            images: 0,
            prefill_ms: prompt.map(|_| 400),
            decode_ms: completion.map(|_| 2_000),
            most_at_once,
            outcome: outcome as i32,
        }
    }
}
