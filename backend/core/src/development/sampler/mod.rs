//! Fast memory sampling for one owned development launch.
//!
//! Readings use the existing hardware and runtime readers. A slow pass does not block control or
//! cleanup; its slot stays missing if it cannot provide evidence inside the right window.

mod worker;
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use dotcore_domain::{
    clock::Clock,
    hardware_observation::{AcceleratorProcessObservation, HardwareSnapshotSource, MemorySample},
    host_process::HostProcessIdentity,
    real_time,
};
use dotcore_proto::dotcore::telemetry::record::v1::{
    LaunchTimeSpan, MemoryArchitecture, MemoryMethod, MemoryPeak, ReadGapReason, Startup,
    StartupBound, StartupEvidence, StartupExtractionOutcome, StartupGapReason,
    StartupObservationStatus, StartupReadSource, StartupStage, StartupStageKind,
    StartupTimingSource,
};
use dotcore_runtime::{
    HostMemory, ProcessMemory, WorkloadCorrelation, WorkloadId, WorkloadLaunch,
    WorkloadStartObserver, WorkloadStorageKey,
};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{
    DevelopmentOwnershipHandle, DevelopmentRuntime,
    coverage::{ActivityWindow, Window, WindowSummary, ceil_millis, millis},
};
use crate::hardware::{
    StartupTrace,
    attribution::AttributionSource,
    memory_reading::{Acquisition, HostScope, ReadingGpu, ReadingPass, StartupCharge},
    physical_skew,
};

use worker::Worker;

// Changing cadence cannot increase the separation allowed between memory observations.
const MAX_SKEW: Duration = Duration::from_millis(25);

/// Each permit belongs to physical work, not the waiter or a single launch.
#[derive(Default)]
pub(super) struct Readers {
    hardware: Arc<tokio::sync::Mutex<()>>,
    process: Arc<tokio::sync::Mutex<()>>,
    listing: Arc<tokio::sync::Mutex<()>>,
    membership: Arc<tokio::sync::Mutex<()>>,
    charge: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    pub(super) startup_published: Notify,
}

#[cfg(test)]
impl Readers {
    pub(super) async fn hardware_idle(&self) {
        drop(self.hardware.lock().await);
    }

    pub(super) async fn process_idle(&self) {
        drop(self.process.lock().await);
    }
}

pub(super) struct Sampler {
    starts_on_create: bool,
    state: Arc<Sampling>,
    pub(super) started_at: u64,
}

impl Sampler {
    pub(super) fn arm(
        runtime: Arc<dyn DevelopmentRuntime>,
        hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
        launch: &WorkloadLaunch,
        handle: &DevelopmentOwnershipHandle,
        interval: u64,
        clock: Arc<dyn Clock>,
        readers: Arc<Readers>,
    ) -> std::io::Result<Self> {
        let machine = handle
            .machine
            .as_ref()
            .expect("machine facts recorded before start");
        let starts_on_create = runtime.starts_on_create();
        let host_scope = if starts_on_create {
            HostScope::for_operating_system(&machine.os)
        } else {
            HostScope::Separate
        };
        // This runtime is owned by the sampling thread. A blocked vendor or process reader cannot
        // delay the command's runtime shutdown, and never owns the workload's locks.
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let gpus = machine
            .gpus
            .iter()
            .map(|gpu| ReadingGpu {
                device_id: gpu.device_id.clone(),
                unified: gpu.memory_architecture() == MemoryArchitecture::Unified,
            })
            .collect();
        let state = Arc::new(Sampling::new(clock, interval, gpus, host_scope));
        let worker = Worker {
            runtime,
            readers,
            hardware,
            correlation: launch.correlation.clone(),
            fingerprint: launch.exact_intent_fingerprint(),
            host_used_before_start: handle.host_used_before_launch_bytes,
            state: state.clone(),
        };
        let started_at = millis(
            real_time::wall_now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default(),
        );
        std::thread::Builder::new()
            .name("development-memory".to_owned())
            .spawn(move || {
                executor.block_on(worker.run());
            })?;
        Ok(Self {
            starts_on_create,
            state,
            started_at,
        })
    }

    pub(super) fn note_running(
        &self,
        workload: &WorkloadId,
        runtime_id: &str,
        pid: u32,
        root: Option<&HostProcessIdentity>,
    ) {
        let mut windows = self.state.windows();
        windows.workload = Some((workload.clone(), runtime_id.to_owned()));
        windows.pid = Some(pid);
        let measured = windows.lifetime.is_some();
        if let Some(root) = root {
            windows.verify(root, self.state.elapsed());
        }
        if !measured {
            self.state.identity_available.notify_one();
        }
    }

    pub(super) fn submitting(&self, preparation: Instant) {
        self.state.windows().preparation =
            Some(self.epoch().saturating_duration_since(preparation));
        // An interrupted create or start may never reach the execution boundary.
        self.state.windows().trace.stage(StartupStage {
            kind: StartupStageKind::ExecutionPermitted.into(),
            status: StartupObservationStatus::Unavailable.into(),
            ..Default::default()
        });
        self.milestone(StartupStageKind::CreateSubmitted, self.elapsed_exact());
    }

    pub(super) fn returned(&self, created: bool) {
        let at = self.elapsed_exact();
        self.milestone(StartupStageKind::CreateReturned, at);
        if created {
            self.state
                .windows()
                .evidence
                .created_since_launch_ms
                .get_or_insert(millis(at));
        }
    }

    fn milestone(&self, kind: StartupStageKind, at: Duration) {
        self.state
            .windows()
            .trace
            .stage(stage(kind, at, at, StartupObservationStatus::Observed));
    }

    pub(super) async fn observe<T>(
        &self,
        kind: StartupStageKind,
        operation: impl Future<Output = T>,
    ) -> T {
        let mut guard = StageGuard {
            sampler: self,
            kind,
            start: self.elapsed_exact(),
            status: StartupObservationStatus::Interrupted,
        };
        let result = operation.await;
        guard.status = StartupObservationStatus::Observed;
        result
    }

    pub(super) fn note_ready(&self) -> u64 {
        let mut windows = self.state.windows();
        let end = self.state.elapsed();
        windows.omit_outstanding(end);
        windows.generation += 1;
        windows.ready_since = Some(end);
        windows.ready_at = Some(end);
        windows.seal_startup(end, true, &self.state);
        ceil_millis(end)
    }

    pub(super) async fn sample_ready(&self) {
        // Do not let an intentionally loaded scenario become the at-ready baseline.
        let _ = real_time::bound(Duration::from_millis(2 * self.state.interval), async {
            while self
                .state
                .windows()
                .ready
                .as_ref()
                .is_none_or(|(_, read)| read.reading.total_bytes.is_none())
            {
                self.state.ready_read.notified().await;
            }
        })
        .await;
        self.state.windows().ready_since = None;
    }
    pub(super) fn begin(&self) -> Duration {
        let mut windows = self.state.windows();
        let began = self.elapsed_exact();
        windows.generation += 1;
        windows.scenario = Some(Scenario {
            window: self.state.window(ceil_millis(began)),
            closing: None,
            activity: None,
        });
        began
    }

    /// Marks the start of the one inner sampling interval allowed in this scenario.
    /// Only subsequent acquisitions can join it; this does not establish engine activity.
    pub(super) fn open_activity(&self) -> Option<Duration> {
        let mut windows = self.state.windows();
        let scenario = windows.scenario.as_mut()?;
        if scenario.activity.is_some()
            || scenario.closing.is_some()
            || self.state.stop.is_cancelled()
        {
            return None;
        }
        let now = self.elapsed_exact();
        scenario.activity = Some(ActivityWindow::new(
            now,
            self.state.window(ceil_millis(now)),
        ));
        Some(now)
    }

    /// Fixes the inner interval's exclusive acquisition cutoff without waiting on a pass.
    pub(super) fn close_activity(&self) -> Option<Duration> {
        let mut windows = self.state.windows();
        let scenario = windows.scenario.as_mut()?;
        if scenario.closing.is_some() || self.state.stop.is_cancelled() {
            return None;
        }
        let now = self.elapsed_exact();
        scenario.activity.as_mut()?.mark_end(now).then_some(now)
    }

    /// Freezes the launch-grid cutoff at receipt of End, before any wait.
    /// The same scenario remains open until the drain seals or is interrupted.
    pub(super) fn start_close(&self, deadline: Instant) -> Option<ScenarioClose<'_>> {
        let state = &self.state;
        let mut windows = state.windows();
        let generation = windows.generation;
        let scenario = windows.scenario.as_mut()?;
        let now = state.elapsed();
        let deadline = deadline.saturating_duration_since(state.epoch);
        if scenario.closing.is_some()
            || scenario
                .activity
                .as_ref()
                .is_some_and(ActivityWindow::is_open)
            || now >= deadline
            || state.stop.is_cancelled()
        {
            return None;
        }

        let received = now;
        let interval = Duration::from_millis(state.interval);
        let cutoff = Duration::from_millis(ceil_millis(received).next_multiple_of(state.interval));
        let closing = Closing {
            cutoff,
            publish_until: (cutoff + interval).min(deadline),
        };
        scenario.closing = Some(closing);

        Some(ScenarioClose {
            state,
            generation,
            received,
            deadline,
            closing,
        })
    }

    pub(super) fn end(&self, normal: bool) -> MemoryPeak {
        let mut windows = self.state.windows();
        let now = self.state.elapsed();
        let scenario = windows.scenario.as_ref().expect("open scenario");
        if scenario.closing.is_some() {
            self.state.close_progress.notify_one();
        }
        let end = scenario.closing.map_or(now, |close| close.cutoff.min(now));
        windows.omit_outstanding(end);
        windows.generation += 1;
        let scenario = windows.scenario.take().expect("open scenario");
        scenario
            .window
            .close(end, normal && scenario.closing.is_none())
    }

    pub(super) fn finish(&self, startup: &mut Startup) -> Option<MemoryMethod> {
        let mut windows = self.state.windows();
        let end = self.state.elapsed();
        self.state.stop.cancel();
        windows.omit_outstanding(end);
        if windows.startup.is_some() {
            windows.seal_startup(end, false, &self.state);
        }
        let summary = windows.startup_peak.take().expect("sealed startup");
        startup.duration_ms = ceil_millis(windows.ready_at.unwrap_or(end));
        startup.start_peak = Some(summary.peak);
        if let Some(engine) = startup.evidence.take().and_then(|e| e.diagnostics) {
            let diagnostics = windows.evidence.diagnostics.get_or_insert_default();
            diagnostics.stages.extend(engine.stages);
            diagnostics.extraction = engine.extraction;
        }
        startup.evidence = Some(std::mem::take(&mut windows.evidence));
        if let Some((span, read)) = windows.ready.take() {
            startup.ready = Some(read.reading);
            startup.ready_memory_method = Some(read.method);
            startup.ready_acquisition = Some(span);
        }
        windows.method.filter(|_| !windows.mixed)
    }

    /// Monotonic origin for observations made by the launch owner.
    pub(super) fn epoch(&self) -> Instant {
        self.state.epoch
    }

    /// Elapsed monotonic time on the acquisition and marker clock.
    pub(super) fn elapsed_exact(&self) -> Duration {
        self.state.elapsed()
    }

    pub(super) fn interval(&self) -> Duration {
        Duration::from_millis(self.state.interval)
    }

    pub(super) fn elapsed(&self) -> u64 {
        ceil_millis(self.state.elapsed())
    }
}

impl WorkloadStartObserver for Sampler {
    fn storage_checked(&mut self, _: WorkloadStorageKey, _: bool) {}

    fn before_start(&mut self) {
        let now = self.state.elapsed();
        self.milestone(StartupStageKind::ExecutionPermitted, now);
        let end = millis(now);
        // Only a verified stopped container proves non-execution. Round inward.
        if !self.starts_on_create && end > 0 {
            self.state.windows().evidence.non_execution = Some(LaunchTimeSpan {
                start_since_launch_ms: Some(0),
                end_since_launch_ms: Some(end),
            });
        }
    }

    fn workload_registered(&mut self, _: &WorkloadId) {
        // A name is only a wake-up hint. The reader still checks the launch and process lifetime.
        self.state.identity_available.notify_one();
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.state.stop.cancel();
    }
}

/// Bounded drain of a controlled scenario. Dropping it leaves the scenario available for
/// interruption without waiting for the worker.
pub(super) struct ScenarioClose<'a> {
    state: &'a Sampling,
    generation: u64,
    received: Duration,
    deadline: Duration,
    closing: Closing,
}

impl ScenarioClose<'_> {
    /// Actual receipt of caller End relative to the launch, not the sampling cutoff.
    pub(super) fn received_ms(&self) -> u64 {
        ceil_millis(self.received)
    }

    pub(super) fn received_exact(&self) -> Duration {
        self.received
    }

    /// Seals the frozen window after its final slot and any allowed publication grace.
    /// A deadline or interruption before sealing returns no peak; the caller must interrupt
    /// the still-open scenario if it has not already done so.
    pub(super) async fn seal(self) -> Option<ScenarioPeaks> {
        let Self {
            state,
            generation,
            deadline,
            closing,
            ..
        } = self;
        loop {
            let wait_until = {
                let mut windows = state.windows();
                let now = state.elapsed();
                if windows.generation != generation || now >= deadline || state.stop.is_cancelled()
                {
                    return None;
                }

                let outstanding = windows
                    .outstanding
                    .is_some_and(|pass| pass.generation == generation && closing.is_due(pass.slot));
                if now < closing.cutoff {
                    closing.cutoff.min(deadline)
                } else if outstanding && now < closing.publish_until {
                    closing.publish_until
                } else {
                    windows.omit_outstanding(closing.cutoff);
                    windows.generation += 1;
                    let scenario = windows.scenario.take().expect("closing scenario");
                    return Some(ScenarioPeaks {
                        activity: scenario.activity.map(ActivityWindow::seal),
                        whole: scenario.window.close(closing.cutoff, true),
                    });
                }
            };

            tokio::select! {
                () = state.stop.cancelled() => return None,
                () = state.close_progress.notified() => {}
                () = state.clock.sleep_until(state.epoch + wait_until) => {}
            }
        }
    }
}

/// Separate peaks for the whole scenario and the optional inner marked interval.
pub(super) struct ScenarioPeaks {
    pub(super) whole: MemoryPeak,
    pub(super) activity: Option<WindowSummary>,
}

struct Sampling {
    clock: Arc<dyn Clock>,
    epoch: Instant,
    interval: u64,
    gpus: Vec<ReadingGpu>,
    host_scope: HostScope,
    windows: Mutex<Windows>,
    ready_read: Notify,
    identity_available: Notify,
    close_progress: Notify,
    stop: CancellationToken,
}

impl Sampling {
    fn new(
        clock: Arc<dyn Clock>,
        interval: u64,
        gpus: Vec<ReadingGpu>,
        host_scope: HostScope,
    ) -> Self {
        Self {
            epoch: clock.now(),
            clock,
            interval,
            windows: Mutex::new(Windows {
                startup: Some(Window::startup(interval, &gpus, host_scope)),
                ..Windows::default()
            }),
            gpus,
            host_scope,
            ready_read: Notify::new(),
            identity_available: Notify::new(),
            close_progress: Notify::new(),
            stop: CancellationToken::new(),
        }
    }

    fn skew_limit(&self) -> Duration {
        MAX_SKEW.min(Duration::from_millis(self.interval))
    }
    fn window(&self, start: u64) -> Window {
        Window::new(start, self.interval, &self.gpus, self.host_scope)
    }

    fn elapsed(&self) -> Duration {
        self.clock.now() - self.epoch
    }

    fn windows(&self) -> MutexGuard<'_, Windows> {
        self.windows.lock().expect("measurement windows")
    }

    fn start_pass(&self, scheduled: u64) -> Option<(Pass, Option<(WorkloadId, String)>)> {
        let mut windows = self.windows();
        let now = self.elapsed();
        let slot = scheduled.max(millis(now) / self.interval * self.interval);
        if windows
            .scenario
            .as_ref()
            .and_then(|s| s.closing)
            .is_some_and(|closing| now >= closing.cutoff)
        {
            return None;
        }
        let pass = Pass {
            generation: windows.generation,
            ready: windows.ready_at,
            slot,
            started: now,
            during_activity: windows
                .scenario
                .as_ref()
                .and_then(|s| s.activity.as_ref())
                .is_some_and(ActivityWindow::is_open),
        };
        debug_assert!(windows.outstanding.is_none());
        if windows.startup.is_some() {
            windows.begin_slot(slot, self.interval, self.host_scope);
        }
        windows.outstanding = Some(pass);
        Some((pass, windows.workload.clone()))
    }

    // The process reader can still be in flight at Ready. Keep only the independent
    // hardware evidence until the full pass either publishes or misses the cutoff.
    fn stage_hardware(
        &self,
        at: Duration,
        sample: &MemorySample,
        host_used_before_start: Option<u64>,
    ) {
        let read = Acquisition::capture(
            &ReadingPass {
                source: AttributionSource::ProcessObservations,
                gpus: &self.gpus,
                identities: &BTreeSet::new(),
                sample,
                process: &ProcessMemory::NotReported,
                host: &HostMemory::NotMeasured,
                host_scope: self.host_scope,
                host_used_before_start,
            },
            Err(ReadGapReason::MissedOrLate),
            None,
            Duration::from_millis(self.interval),
        );
        let mut windows = self.windows();
        if windows.startup.is_some() {
            // A cutoff must see the physical completion and its independent counter together.
            windows
                .source(StartupReadSource::HardwareSnapshot)
                .completed = Some(at);
            windows.pending_hardware = Some((at, read));
        }
    }

    fn publish(&self, pass: Pass, captured: Duration, reading: Option<Capture>) {
        let mut windows = self.windows();
        let outstanding = windows.outstanding.take();
        debug_assert_eq!(outstanding, Some(pass));
        if self.stop.is_cancelled() || pass.generation != windows.generation {
            return;
        }

        if let Some(closing) = windows
            .scenario
            .as_ref()
            .and_then(|scenario| scenario.closing)
        {
            // The acknowledgement resolves the attempt, even when it failed or was too late.
            self.close_progress.notify_one();
            if !closing.is_due(pass.slot)
                || captured >= closing.cutoff
                || self.elapsed() >= closing.publish_until
            {
                let cutoff = closing.cutoff;
                windows.omit(pass, cutoff);
                return;
            }
        }

        let Some(Capture {
            reading,
            hardware,
            bound,
        }) = reading
        else {
            windows.omit(pass, Duration::MAX);
            return;
        };
        windows.pending_hardware = None;
        windows.pending_host = None;
        windows.pending_total = None;
        if reading.reading.total_bytes.is_some() || reading.reading.host_bytes.is_some() {
            windows.mixed |= windows
                .method
                .is_some_and(|method| method != reading.method);
            windows.method = Some(reading.method);
        }
        if windows
            .ready_since
            .is_some_and(|ready| pass.started >= ready)
        {
            if let Some(bound) = bound {
                windows.evidence.bounds.push(bound);
            }
            // Prefer the first synchronized answer. If none arrives before the deadline,
            // retain one actual partial acquisition, never a sum across passes.
            let whole = reading.reading.total_bytes.is_some();
            let partial = reading.reading.host_bytes.is_some() || !reading.reading.gpus.is_empty();
            if (whole || partial)
                && windows
                    .ready
                    .as_ref()
                    .is_none_or(|(_, prior)| whole && prior.reading.total_bytes.is_none())
            {
                windows.ready = Some((
                    LaunchTimeSpan {
                        start_since_launch_ms: Some(millis(pass.started)),
                        end_since_launch_ms: Some(ceil_millis(captured)),
                    },
                    reading,
                ));
                self.ready_read.notify_one();
            }
            return;
        }

        if let Some(window) = &mut windows.startup {
            window.add(pass.slot, captured, reading, hardware);
        } else if let Some(scenario) = &mut windows.scenario {
            if pass.during_activity
                && let Some(activity) = &mut scenario.activity
            {
                activity.add(pass.slot, pass.started, captured, &reading);
            }
            scenario.window.add(pass.slot, captured, reading, hardware);
        }
    }
}

struct Capture {
    reading: Acquisition,
    hardware: Option<Duration>,
    bound: Option<StartupBound>,
}

#[derive(Default)]
struct Windows {
    workload: Option<(WorkloadId, String)>,
    pid: Option<u32>,
    lifetime: Option<HostProcessIdentity>,
    startup: Option<Window>,
    trace: StartupTrace,
    preparation: Option<Duration>,
    slot: Option<std::ops::Range<Duration>>,
    sources: Vec<Source>,
    pending_host: Option<(Duration, Acquisition)>,
    pending_total: Option<(Duration, Acquisition, Option<Duration>)>,
    startup_peak: Option<WindowSummary>,
    pending_hardware: Option<(Duration, Acquisition)>,
    evidence: StartupEvidence,
    ready_at: Option<Duration>,
    ready_since: Option<Duration>,
    ready: Option<(LaunchTimeSpan, Acquisition)>,
    method: Option<MemoryMethod>,
    mixed: bool,
    scenario: Option<Scenario>,
    generation: u64,
    outstanding: Option<Pass>,
}

struct StageGuard<'a> {
    sampler: &'a Sampler,
    kind: StartupStageKind,
    start: Duration,
    status: StartupObservationStatus,
}

impl Drop for StageGuard<'_> {
    fn drop(&mut self) {
        let end = self.sampler.elapsed_exact();
        self.sampler
            .state
            .windows()
            .trace
            .stage(stage(self.kind, self.start, end, self.status));
    }
}

fn stage(
    kind: StartupStageKind,
    start: Duration,
    end: Duration,
    status: StartupObservationStatus,
) -> StartupStage {
    StartupStage {
        kind: kind.into(),
        source: StartupTimingSource::RecorderMonotonic.into(),
        status: status.into(),
        span: Some(LaunchTimeSpan {
            start_since_launch_ms: Some(millis(start)),
            end_since_launch_ms: Some(millis(end)),
        }),
        count: Some(1),
        ..Default::default()
    }
}

struct Source {
    kind: StartupReadSource,
    started: Option<Duration>,
    completed: Option<Duration>,
    reason: Option<StartupGapReason>,
}

impl Windows {
    fn verify(&mut self, root: &HostProcessIdentity, at: Duration) -> bool {
        if self.pid.is_some_and(|pid| pid != root.process_id) {
            return false;
        }
        if let Some(known) = &self.lifetime {
            return known == root;
        }
        self.lifetime = Some(root.clone());
        if self.startup.is_some() {
            self.trace.stage(stage(
                StartupStageKind::IdentityVerified,
                at,
                at,
                StartupObservationStatus::Observed,
            ));
        }
        true
    }

    fn source(&mut self, kind: StartupReadSource) -> &mut Source {
        if let Some(i) = self.sources.iter().position(|s| s.kind == kind) {
            return &mut self.sources[i];
        }
        self.sources.push(Source {
            kind,
            started: None,
            completed: None,
            reason: None,
        });
        self.sources.last_mut().unwrap()
    }

    fn begin_slot(&mut self, slot: u64, interval: u64, scope: HostScope) {
        let start = Duration::from_millis(slot);
        // Flush even on a registration wake. The trace counts both physical operations
        // while the peak still credits only one reading per slot.
        let next = self.flush_sources();
        if next < start {
            let slots = u32::try_from(millis(start - next) / interval).unwrap_or(u32::MAX);
            for kind in [
                StartupReadSource::RuntimeProcess,
                StartupReadSource::HardwareSnapshot,
            ] {
                if kind != StartupReadSource::HardwareSnapshot || scope == HostScope::Separate {
                    self.trace.skip(
                        kind,
                        None,
                        next..start,
                        slots,
                        StartupGapReason::SchedulerSkipped,
                    );
                }
            }
        }
        self.slot = Some(start..start + Duration::from_millis(interval));
    }

    fn flush_sources(&mut self) -> Duration {
        let Some(slot) = self.slot.take() else {
            return Duration::ZERO;
        };
        for source in self.sources.drain(..) {
            self.trace.source(
                source.kind,
                None,
                slot.clone(),
                source.started,
                source.completed,
                source.reason,
            );
        }
        slot.end
    }

    fn seal_startup(&mut self, end: Duration, normal: bool, state: &Sampling) {
        // The cutoff can win between dispatching a pass and either reader taking its
        // permit. Those slots were due, but no physical operation started.
        if self.outstanding.is_some() {
            for kind in [
                StartupReadSource::RuntimeProcess,
                StartupReadSource::HardwareSnapshot,
            ] {
                if kind == StartupReadSource::HardwareSnapshot
                    && state.host_scope == HostScope::WithinGpu
                {
                    continue;
                }
                let source = self.source(kind);
                if source.started.is_none() {
                    source.reason.get_or_insert(StartupGapReason::Cutoff);
                }
            }
        }
        // Include grid slots that elapsed after the last dispatch, even on interruption.
        let boundary = ceil_millis(end).next_multiple_of(state.interval);
        self.begin_slot(boundary, state.interval, state.host_scope);
        self.flush_sources();
        if self.lifetime.is_none() {
            self.trace.stage(StartupStage {
                kind: StartupStageKind::IdentityVerified.into(),
                status: StartupObservationStatus::Unavailable.into(),
                ..Default::default()
            });
        }
        let mut diagnostics = std::mem::take(&mut self.trace).finish_controlled(end);
        diagnostics.extraction = StartupExtractionOutcome::Unavailable.into();
        diagnostics.preparation_ms = self.preparation.map(millis);
        diagnostics.synchronization_limit_ms = Some(millis(state.skew_limit()));
        let summary =
            self.startup
                .take()
                .expect("open startup")
                .seal_with(end, normal, &mut diagnostics);
        self.evidence.diagnostics = Some(diagnostics);
        self.evidence.bounds.extend(summary.bounds.iter().cloned());
        self.startup_peak = Some(summary);
    }

    fn omit_outstanding(&mut self, cutoff: Duration) {
        if let Some(pass) = self.outstanding.filter(|p| p.generation == self.generation) {
            self.omit(pass, cutoff);
        }
    }

    fn omit(&mut self, pass: Pass, cutoff: Duration) {
        if let Some(window) = self.startup.as_mut() {
            if let Some((at, reading, hardware)) =
                self.pending_total.take().filter(|(at, _, _)| *at < cutoff)
            {
                window.add(pass.slot, at, reading, hardware);
                return;
            }
            let host = self.pending_host.take().filter(|(at, _)| *at < cutoff);
            let device = self.pending_hardware.take().filter(|(at, _)| *at < cutoff);
            match (host, device) {
                (Some((at, host)), Some((time, mut device))) => {
                    device.reading.host_bytes = host.reading.host_bytes;
                    device.method.host = host.method.host;
                    window.add(pass.slot, at.max(time), device, Some(time));
                }
                (Some((at, reading)), None) => window.add(pass.slot, at, reading, None),
                (None, Some((at, reading))) => window.add(pass.slot, at, reading, Some(at)),
                (None, None) => window.omit(pass.slot, cutoff),
            }
        } else if let Some(scenario) = self.scenario.as_mut() {
            scenario.window.omit(pass.slot, cutoff);
        }
    }
}

struct Scenario {
    window: Window,
    closing: Option<Closing>,
    activity: Option<ActivityWindow>,
}

#[derive(Clone, Copy)]
struct Closing {
    cutoff: Duration,
    publish_until: Duration,
}

impl Closing {
    fn is_due(self, slot: u64) -> bool {
        Duration::from_millis(slot) < self.cutoff
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Pass {
    generation: u64,
    ready: Option<Duration>,
    slot: u64,
    started: Duration,
    during_activity: bool,
}

fn unavailable_memory_sample() -> MemorySample {
    MemorySample {
        host: None,
        accelerators: Vec::new(),
        accelerator_processes: AcceleratorProcessObservation::Unavailable(Default::default()),
    }
}

#[cfg(test)]
fn sampler() -> (Sampler, dotcore_domain::clock::VirtualClock) {
    let (sampler, clock) = starting_sampler();
    sampler.note_ready();
    sampler.state.windows().ready_since = None;
    (sampler, clock)
}

#[cfg(test)]
fn starting_sampler() -> (Sampler, dotcore_domain::clock::VirtualClock) {
    let clock = dotcore_domain::clock::VirtualClock::starting_at(std::time::UNIX_EPOCH);
    let state = Arc::new(Sampling::new(
        Arc::new(clock.clone()),
        25,
        vec![ReadingGpu {
            device_id: "GPU-a".to_owned(),
            unified: false,
        }],
        HostScope::Separate,
    ));
    let sampler = Sampler {
        starts_on_create: false,
        state,
        started_at: 0,
    };
    (sampler, clock)
}

#[cfg(test)]
fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

#[cfg(test)]
fn reading(total: u64) -> Capture {
    Capture {
        reading: Acquisition::fixture(
            dotcore_proto::dotcore::telemetry::record::v1::MemoryReading {
                total_bytes: Some(total),
                ..Default::default()
            },
        ),
        hardware: None,
        bound: None,
    }
}

#[cfg(test)]
async fn close(sampler: &Sampler, deadline: Instant) -> Option<(u64, MemoryPeak)> {
    let closing = sampler.start_close(deadline)?;
    let received = closing.received_ms();
    Some((received, closing.seal().await?.whole))
}

#[cfg(test)]
async fn assert_pending(mut future: std::pin::Pin<&mut impl Future>) {
    std::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
}

#[cfg(test)]
async fn ready<F: Future>(mut future: std::pin::Pin<&mut F>) -> F::Output {
    std::future::poll_fn(|cx| match future.as_mut().poll(cx) {
        std::task::Poll::Ready(output) => std::task::Poll::Ready(output),
        std::task::Poll::Pending => panic!("operation must not wait"),
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_preserves_pre_identity_growth_only_before_ready() {
        for (at, expected, missed) in [(26, 900, 0), (27, 400, 1)] {
            let (mut sampler, clock) = starting_sampler();
            let state = Arc::get_mut(&mut sampler.state).unwrap();
            state.gpus[0].unified = true;
            state.windows().startup = Some(Window::startup(25, &state.gpus, state.host_scope));
            for (slot, time, used) in [(0, 1, 500), (25, at, 1000)] {
                let (pass, _) = state.start_pass(slot).unwrap();
                state.stage_hardware(
                    ms(time),
                    &super::super::tests::memory_sample(used, None, &[]),
                    Some(100),
                );
                if slot == 0 {
                    state.publish(pass, ms(4), None);
                    clock.advance(ms(25));
                }
            }
            clock.advance(ms(2));
            sampler.note_ready();
            let mut startup = Startup::default();
            sampler.finish(&mut startup);
            let peak = startup.start_peak.unwrap();
            assert_eq!(peak.highest, None);
            assert_eq!(peak.coverage.unwrap().missing_samples, 2);
            let evidence = startup.evidence.unwrap();
            let [growth] = evidence.bounds.as_slice() else {
                panic!("only unified growth")
            };
            assert_eq!(growth.upper_bytes, Some(expected));
            assert_eq!(growth.missed_sample_slots, Some(missed));
            assert_eq!(growth.samples.unwrap().overlap_reads, Some(0));
        }
    }

    #[test]
    fn identity_wake_keeps_the_counter_without_claiming_overlap_with_runtime_bytes() {
        use dotcore_proto::dotcore::telemetry::record::v1::{GpuReading, MemoryReading};

        let (sampler, clock) = starting_sampler();
        let state = &sampler.state;
        let (first, _) = state.start_pass(0).unwrap();
        state.stage_hardware(
            ms(1),
            &super::super::tests::memory_sample(100, Some(42), &[]),
            None,
        );
        state.publish(first, ms(1), None);

        clock.advance(ms(7));
        let (wake, _) = state.start_pass(0).unwrap();
        let gpu = GpuReading {
            bytes: 48,
            ..Default::default()
        };
        state.publish(
            wake,
            ms(7),
            Some(Capture {
                reading: Acquisition::fixture(MemoryReading {
                    gpus: vec![gpu],
                    ..Default::default()
                }),
                hardware: None,
                bound: None,
            }),
        );

        clock.advance(ms(1));
        sampler.note_ready();
        let mut startup = Startup::default();
        sampler.finish(&mut startup);
        let peak = startup.start_peak.unwrap();
        assert_eq!(peak.highest.unwrap().gpus, [gpu]);
        assert_eq!(peak.reading_count, 0);
        let bound = &startup.evidence.unwrap().bounds[0];
        assert_eq!(bound.upper_bytes, Some(42));
        assert_eq!(bound.samples.unwrap().peak_offset_ms, Some(1));
        assert_eq!(bound.samples.unwrap().overlap_reads, Some(0));
    }

    #[test]
    fn hardware_only_slots_preserve_missing_and_late_readings() {
        let (sampler, clock) = starting_sampler();
        for (slot, completed, bytes) in [(0, 2, Some(42)), (25, 26, None), (50, 76, Some(99))] {
            let (pass, _) = sampler.state.start_pass(slot).unwrap();
            sampler.state.stage_hardware(
                ms(completed),
                &super::super::tests::memory_sample(100, bytes, &[]),
                None,
            );
            sampler.state.publish(pass, ms(completed), None);
            clock.advance(ms(25));
        }
        clock.advance(ms(2));
        sampler.note_ready();
        let mut startup = Startup::default();
        sampler.finish(&mut startup);
        let evidence = startup.evidence.unwrap();
        let bound = &evidence.bounds[0];
        let samples = bound.samples.unwrap();
        assert_eq!(bound.upper_bytes, Some(99));
        assert_eq!(samples.peak_offset_ms, Some(76));
        assert_eq!(samples.usable_reads, Some(2));
        assert_eq!(samples.late_reads, Some(1));
        // Unavailable, late, then the unattempted final slot.
        assert_eq!(bound.missed_sample_slots, Some(3));
        let peak = startup.start_peak.unwrap();
        assert_eq!(peak.read_quality.unwrap().attempted_reads, Some(3));
        assert_eq!(peak.coverage.unwrap().missing_samples, 4);
    }

    #[test]
    fn terminal_source_gaps_cover_the_same_partial_slot_as_quantities() {
        use dotcore_proto::dotcore::telemetry::record::v1::MemoryQuantity;

        let (sampler, clock) = starting_sampler();
        let state = &sampler.state;
        let (first, _) = state.start_pass(0).unwrap();
        state.publish(first, ms(1), Some(reading(8)));
        clock.advance(ms(25) + Duration::from_nanos(1));
        assert_eq!(sampler.note_ready(), 26);
        let mut startup = Startup::default();
        sampler.finish(&mut startup);
        let diagnostics = startup.evidence.unwrap().diagnostics.unwrap();
        let total = diagnostics
            .gaps
            .iter()
            .find(|gap| gap.quantity() == MemoryQuantity::Total)
            .unwrap();
        assert_eq!(total.spans[0].span.unwrap().end_since_launch_ms, Some(26));
        for source in [
            StartupReadSource::RuntimeProcess,
            StartupReadSource::HardwareSnapshot,
        ] {
            let gaps = diagnostics
                .gaps
                .iter()
                .find(|gap| gap.source() == source)
                .unwrap();
            assert_eq!(gaps.spans, total.spans);
        }
    }

    #[test]
    fn cutoff_before_dispatch_records_skips_without_claiming_physical_reads() {
        let (sampler, clock) = starting_sampler();
        sampler.state.start_pass(0).unwrap();
        clock.advance(Duration::from_micros(100));
        sampler.note_ready();
        let mut startup = Startup::default();
        sampler.finish(&mut startup);
        let diagnostics = startup.evidence.unwrap().diagnostics.unwrap();
        for kind in [
            StartupReadSource::RuntimeProcess,
            StartupReadSource::HardwareSnapshot,
        ] {
            let source = diagnostics
                .sources
                .iter()
                .find(|s| s.source() == kind)
                .unwrap();
            assert_eq!(
                (source.attempted_reads, source.skipped_slots),
                (Some(0), Some(1))
            );
            let gap = diagnostics
                .gaps
                .iter()
                .find(|g| g.source() == kind)
                .unwrap()
                .spans[0];
            assert_eq!((gap.reason(), gap.slots), (StartupGapReason::Cutoff, 1));
            assert_eq!(gap.span.unwrap().end_since_launch_ms, Some(1));
        }
    }

    #[test]
    fn completed_snapshot_and_pending_counter_reach_cutoff_together() {
        for (publish, device_ms) in [(false, 1), (true, 1), (false, 2), (true, 2)] {
            let (sampler, clock) = starting_sampler();
            let state = &sampler.state;
            let (pass, _) = state.start_pass(0).unwrap();
            state
                .windows()
                .source(StartupReadSource::HardwareSnapshot)
                .started = Some(ms(0));
            clock.advance(ms(device_ms));
            state.stage_hardware(
                ms(device_ms),
                &super::super::tests::memory_sample(100, Some(93), &[]),
                None,
            );
            clock.advance(ms(2 - device_ms));
            if publish {
                let (_, device) = state.windows().pending_hardware.clone().unwrap();
                state.publish(
                    pass,
                    ms(2),
                    Some(Capture {
                        reading: device,
                        hardware: Some(ms(device_ms)),
                        bound: None,
                    }),
                );
            }
            sampler.note_ready();
            let mut startup = Startup::default();
            sampler.finish(&mut startup);
            let evidence = startup.evidence.unwrap();
            let diagnostics = evidence.diagnostics.unwrap();
            let source = diagnostics
                .sources
                .iter()
                .find(|s| s.source() == StartupReadSource::HardwareSnapshot)
                .unwrap();
            assert_eq!(startup.start_peak.unwrap().reading_count, 0);
            if device_ms == 2 {
                assert_eq!(source.completed_reads, Some(0));
                assert!(evidence.bounds.is_empty());
                continue;
            }
            assert_eq!(source.completed_reads, Some(1));
            let [bound] = evidence.bounds.as_slice() else {
                panic!("device acquired before cutoff")
            };
            assert_eq!(
                (bound.upper_bytes, bound.missed_sample_slots),
                (Some(93), Some(0))
            );
        }
    }

    #[test]
    fn startup_keeps_skipped_runs_separate_and_clips_an_unfinished_final_slot() {
        use dotcore_proto::dotcore::telemetry::record::v1::{MemoryQuantity, StartupGapReason};

        let (sampler, clock) = starting_sampler();
        let state = &sampler.state;
        for (slot, bytes) in [(25, 8), (75, 12)] {
            clock.advance(ms(slot) - state.elapsed());
            let (pass, _) = state.start_pass(slot).unwrap();
            clock.advance(ms(1));
            state.publish(pass, state.elapsed(), Some(reading(bytes)));
        }
        clock.advance(ms(100) - state.elapsed());
        let (unfinished, _) = state.start_pass(100).unwrap();
        clock.advance(ms(3));
        assert_eq!(sampler.note_ready(), 103);
        state.publish(unfinished, state.elapsed(), Some(reading(99)));

        let mut startup = Startup::default();
        sampler.finish(&mut startup);
        let peak = startup.start_peak.unwrap();
        assert_eq!(peak.highest.unwrap().total_bytes, Some(12));
        assert_eq!(peak.read_quality.unwrap().attempted_reads, Some(3));
        assert_eq!(peak.coverage.unwrap().missing_samples, 3);

        let diagnostics = startup.evidence.unwrap().diagnostics.expect("startup gaps");
        let total = diagnostics
            .gaps
            .iter()
            .find(|gap| gap.quantity() == MemoryQuantity::Total)
            .expect("total gaps");
        assert_eq!(total.overflow_spans, Some(0));
        assert_eq!(
            total
                .spans
                .iter()
                .map(|gap| {
                    let span = gap.span.unwrap();
                    (
                        span.start_since_launch_ms.unwrap(),
                        span.end_since_launch_ms.unwrap(),
                        gap.reason(),
                        gap.slots,
                    )
                })
                .collect::<Vec<_>>(),
            [
                (0, 25, StartupGapReason::SchedulerSkipped, 1),
                (50, 75, StartupGapReason::SchedulerSkipped, 1),
                (100, 103, StartupGapReason::Cutoff, 1),
            ]
        );
    }

    #[test]
    fn ready_does_not_extend_startup_for_an_outstanding_acquisition() {
        let (sampler, clock) = starting_sampler();
        let state = &sampler.state;
        let (first, _) = state.start_pass(0).unwrap();
        state.publish(first, ms(2), Some(reading(8)));
        clock.advance(ms(25));
        let (pending, _) = state.start_pass(25).unwrap();
        state.stage_hardware(
            ms(25),
            &super::super::tests::memory_sample(100, Some(93), &[]),
            None,
        );
        clock.advance(Duration::from_micros(300));
        assert_eq!(sampler.note_ready(), 26);
        state.publish(pending, ms(27), Some(reading(99)));
        clock.advance(Duration::from_micros(24_700));
        let (after, _) = state.start_pass(50).unwrap();
        state.publish(after, ms(58), Some(reading(12)));
        clock.advance(ms(10));
        let mut startup = Startup::default();
        let method = sampler.finish(&mut startup);
        assert_eq!(startup.duration_ms, 26);
        let evidence = startup.evidence.unwrap();
        let [device] = evidence.bounds.as_slice() else {
            panic!("independent device observation")
        };
        assert_eq!(device.upper_bytes, Some(93));
        assert_eq!(device.missed_sample_slots, Some(1));
        let peak = startup.start_peak.unwrap();
        assert_eq!(peak.highest.unwrap().total_bytes, Some(8));
        assert_eq!(peak.read_quality.unwrap().attempted_reads, Some(2));
        assert_eq!(peak.coverage.unwrap().missing_samples, 1);
        assert_eq!(startup.ready.unwrap().total_bytes, Some(12));
        assert_eq!(startup.ready_memory_method, method);
        assert_eq!(
            startup.ready_acquisition,
            Some(LaunchTimeSpan {
                start_since_launch_ms: Some(50),
                end_since_launch_ms: Some(58),
            })
        );
    }

    #[test]
    fn stopping_before_ready_preserves_a_partial_peak_without_a_ready_read() {
        let (sampler, clock) = starting_sampler();
        let (pass, _) = sampler.state.start_pass(0).unwrap();
        sampler.state.publish(pass, ms(4), Some(reading(19)));
        clock.advance(ms(8));
        let mut startup = Startup::default();
        sampler.finish(&mut startup);
        assert_eq!(startup.duration_ms, 8);
        assert_eq!(startup.ready, None);
        assert_eq!(startup.ready_acquisition, None);
        assert_eq!(startup.ready_memory_method, None);
        let peak = startup.start_peak.unwrap();
        assert_eq!(peak.highest.unwrap().total_bytes, Some(19));
        assert!(!peak.coverage.unwrap().complete);
    }

    #[tokio::test]
    async fn a_post_end_peak_stays_in_the_whole_window() {
        let (sampler, clock) = sampler();
        sampler.begin();
        let (before, _) = sampler.state.start_pass(0).expect("leading pass");
        clock.advance(Duration::from_micros(200));
        assert!(sampler.open_activity().is_some());
        clock.advance(Duration::from_micros(100));
        sampler
            .state
            .publish(before, Duration::from_micros(300), Some(reading(15)));

        clock.advance(Duration::from_micros(24_700));
        let (inside, _) = sampler.state.start_pass(25).expect("inner pass");
        clock.advance(Duration::from_micros(599));
        assert!(sampler.close_activity().is_some());
        // It finished before the closing mark, but publication did not win the window lock.
        sampler
            .state
            .publish(inside, Duration::from_micros(25_598), Some(reading(7)));

        clock.advance(Duration::from_micros(25_401));
        let drain = sampler.start_close(sampler.epoch() + ms(100)).expect("end");
        assert_eq!(drain.received_ms(), 51);
        let (tail, _) = sampler.state.start_pass(50).expect("closing tail");
        clock.advance(ms(1));
        sampler.state.publish(tail, ms(52), Some(reading(99)));
        clock.advance(ms(23));
        let seal = drain.seal();
        tokio::pin!(seal);
        let peaks = ready(seal.as_mut()).await.expect("sealed");

        assert_eq!(peaks.whole.reading_count, 3);
        assert_eq!(peaks.whole.highest.unwrap().total_bytes, Some(99));
        assert!(peaks.whole.coverage.unwrap().complete);
        let activity = peaks.activity.expect("marked window");
        assert_eq!(activity.peak.reading_count, 1);
        assert_eq!(activity.peak.highest.unwrap().total_bytes, Some(7));
        let coverage = activity.peak.coverage.unwrap();
        assert_eq!(
            (coverage.start_since_launch_ms, coverage.end_since_launch_ms),
            (1, 26)
        );
        assert!(coverage.complete);
        let span = activity.acquisitions.unwrap();
        assert_eq!(
            (span.start_since_launch_ms, span.end_since_launch_ms),
            (Some(25), Some(26))
        );
    }

    #[tokio::test]
    async fn a_capture_at_or_after_the_inner_cutoff_never_contributes_to_it() {
        for offset in [0, 1] {
            let (sampler, clock) = sampler();
            sampler.begin();
            assert!(sampler.open_activity().is_some());
            let (pass, _) = sampler.state.start_pass(0).expect("inner pass");
            clock.advance(Duration::from_micros(600));
            let cut = Duration::from_micros(600);
            if offset == 0 {
                // Even a reading already queued when the marker is handled at the same instant
                // is outside the inner interval.
                sampler.state.publish(pass, cut, Some(reading(99)));
                assert!(sampler.close_activity().is_some());
            } else {
                assert!(sampler.close_activity().is_some());
                let after = Duration::from_micros(offset);
                clock.advance(after);
                sampler.state.publish(pass, cut + after, Some(reading(99)));
            }

            let drain = sampler.start_close(sampler.epoch() + ms(100)).expect("end");
            clock.advance(ms(25));
            let seal = drain.seal();
            tokio::pin!(seal);
            let peaks = ready(seal.as_mut()).await.expect("sealed");
            assert_eq!(peaks.whole.highest.unwrap().total_bytes, Some(99));
            let activity = peaks.activity.expect("marked window");
            assert_eq!(activity.peak.highest, None);
            assert_eq!(activity.acquisitions, None);
            let coverage = activity.peak.coverage.unwrap();
            assert_eq!(coverage.missing_samples, 1);
            assert!(!coverage.complete);
        }
    }

    #[tokio::test]
    async fn a_pass_started_before_the_open_mark_at_the_same_clock_tick_is_excluded() {
        let (sampler, clock) = sampler();
        sampler.begin();
        let (pass, _) = sampler.state.start_pass(0).expect("leading pass");
        assert!(sampler.open_activity().is_some());
        clock.advance(Duration::from_micros(1));
        sampler
            .state
            .publish(pass, Duration::from_micros(1), Some(reading(99)));
        assert!(sampler.close_activity().is_some());
        let drain = sampler.start_close(sampler.epoch() + ms(100)).expect("end");
        clock.advance(ms(25));
        let seal = drain.seal();
        tokio::pin!(seal);
        let peaks = ready(seal.as_mut()).await.expect("sealed");
        assert_eq!(peaks.whole.highest.unwrap().total_bytes, Some(99));
        let activity = peaks.activity.expect("marked window");
        assert_eq!(activity.peak.highest, None);
        assert_eq!(activity.acquisitions, None);
        assert_eq!(activity.peak.coverage.unwrap().missing_samples, 1);
    }

    #[tokio::test]
    async fn markers_are_single_use_and_cannot_cross_end_or_an_interrupted_generation() {
        let (sampler, clock) = sampler();
        let deadline = sampler.epoch() + ms(100);
        assert!(sampler.open_activity().is_none());
        assert!(sampler.close_activity().is_none());
        sampler.begin();
        assert!(sampler.close_activity().is_none());
        assert!(sampler.open_activity().is_some());
        assert!(sampler.open_activity().is_none());
        let (old, _) = sampler.state.start_pass(0).expect("first pass");
        assert!(sampler.start_close(deadline).is_none());
        assert_eq!(sampler.end(false).reading_count, 0);
        assert!(sampler.close_activity().is_none());

        sampler.begin();
        assert!(sampler.open_activity().is_some());
        clock.advance(Duration::from_micros(1));
        sampler
            .state
            .publish(old, Duration::from_micros(1), Some(reading(99)));
        assert!(sampler.close_activity().is_some());
        assert!(sampler.close_activity().is_none());
        assert!(sampler.open_activity().is_none());
        let drain = sampler.start_close(deadline).expect("end");
        assert!(sampler.open_activity().is_none());
        assert!(sampler.close_activity().is_none());
        clock.advance(ms(25));
        let seal = drain.seal();
        tokio::pin!(seal);
        let peaks = ready(seal.as_mut()).await.expect("sealed");
        assert_eq!(peaks.whole.highest, None);
        let activity = peaks.activity.expect("marked window");
        assert_eq!(activity.peak.highest, None);
        assert_eq!(activity.acquisitions, None);
    }

    #[tokio::test]
    async fn a_final_slot_due_at_end_has_until_the_fixed_grid_cutoff() {
        for (end, cutoff) in [(17_201, 17_225), (35_876, 35_900), (9_576, 9_600)] {
            let (sampler, clock) = sampler();
            clock.advance(ms(cutoff - 26));
            sampler.begin();
            clock.advance(ms(2));
            let close = close(&sampler, sampler.epoch() + ms(cutoff + 100));
            tokio::pin!(close);
            assert_pending(close.as_mut()).await;

            // The worker first gets scheduled after End, but still within the final due slot.
            let (pass, _) = sampler.state.start_pass(cutoff - 25).expect("last slot");
            clock.advance(ms(1));
            sampler.state.publish(pass, ms(end + 1), Some(reading(7)));
            assert_pending(close.as_mut()).await;
            clock.advance(ms(cutoff - end - 1));
            assert!(sampler.state.start_pass(cutoff).is_none());

            let (received, peak) = ready(close.as_mut()).await.expect("closed");
            assert_eq!(received, end);
            assert_eq!(peak.reading_count, 1);
            assert_eq!(peak.highest.unwrap().total_bytes, Some(7));
            assert_eq!(peak.highest_total_offset_ms, 3);
            assert_eq!(
                peak.coverage.unwrap(),
                dotcore_proto::dotcore::telemetry::record::v1::SamplingCoverage {
                    start_since_launch_ms: cutoff - 26,
                    end_since_launch_ms: cutoff,
                    first_sample_since_launch_ms: Some(end + 1),
                    last_sample_since_launch_ms: Some(end + 1),
                    longest_gap_ms: Some(23),
                    complete: true,
                    ..Default::default()
                }
            );
        }
    }

    #[tokio::test]
    async fn exact_grid_end_drains_only_captures_strictly_before_the_cutoff() {
        for (capture, expected) in [(24_999, Some(7)), (25_000, None), (25_001, None)] {
            let (sampler, clock) = sampler();
            sampler.begin();
            let (pass, _) = sampler.state.start_pass(0).expect("due slot");
            clock.advance(ms(25));
            let deadline = sampler.epoch() + ms(100);
            let close = close(&sampler, deadline);
            tokio::pin!(close);
            assert_pending(close.as_mut()).await;
            assert!(sampler.start_close(deadline).is_none());

            clock.advance(ms(1));
            sampler
                .state
                .publish(pass, Duration::from_micros(capture), Some(reading(7)));
            let (received, peak) = ready(close.as_mut()).await.expect("closed");
            assert_eq!(received, 25);
            assert_eq!(peak.highest.and_then(|r| r.total_bytes), expected);
            assert_eq!(peak.reading_count, u32::from(expected.is_some()));
            let coverage = peak.coverage.unwrap();
            assert_eq!(coverage.end_since_launch_ms, 25);
            assert_eq!(coverage.missing_samples, u32::from(expected.is_none()));
            assert_eq!(coverage.complete, expected.is_some());
        }
    }

    #[tokio::test]
    async fn expiry_keeps_a_slot_missing_even_if_publication_beats_the_close_poll() {
        let (sampler, clock) = sampler();
        sampler.begin();
        let (pass, _) = sampler.state.start_pass(0).expect("due slot");
        clock.advance(ms(25));
        let close = close(&sampler, sampler.epoch() + ms(100));
        tokio::pin!(close);
        assert_pending(close.as_mut()).await;
        clock.advance(ms(24));
        assert_pending(close.as_mut()).await;
        clock.advance(ms(1));

        sampler.state.publish(pass, ms(24), Some(reading(99)));
        let (_, peak) = ready(close.as_mut()).await.expect("closed");
        assert_eq!(peak.highest, None);
        let coverage = peak.coverage.unwrap();
        assert_eq!(coverage.end_since_launch_ms, 25);
        assert_eq!(coverage.missing_samples, 1);
        assert!(!coverage.complete);
    }

    #[tokio::test]
    async fn closing_never_backfills_a_missed_or_failed_slot() {
        let (sampler, clock) = sampler();
        sampler.begin();
        clock.advance(ms(26));
        let (pass, _) = sampler.state.start_pass(0).expect("current slot");
        assert_eq!(pass.slot, 25);
        sampler.state.publish(pass, ms(26), None);
        clock.advance(ms(25));
        let close = close(&sampler, sampler.epoch() + ms(100));
        tokio::pin!(close);
        assert_pending(close.as_mut()).await;
        clock.advance(ms(24));
        assert!(sampler.state.start_pass(50).is_none());
        let (_, peak) = ready(close.as_mut()).await.expect("closed");
        assert_eq!(peak.reading_count, 0);
        let coverage = peak.coverage.unwrap();
        assert_eq!(coverage.end_since_launch_ms, 75);
        assert_eq!(coverage.missing_samples, 3);
        assert!(!coverage.complete);
    }

    #[tokio::test]
    async fn cancellation_seals_without_waiting_and_isolates_a_new_generation() {
        let (sampler, clock) = sampler();
        sampler.begin();
        let (pass, _) = sampler.state.start_pass(0).expect("due slot");
        clock.advance(ms(1));
        let deadline = sampler.epoch() + ms(100);
        {
            let close = close(&sampler, deadline);
            tokio::pin!(close);
            assert_pending(close.as_mut()).await;
            // The control loop drops its open drain when an interruption wins.
        }
        let peak = sampler.end(false);
        let coverage = peak.coverage.unwrap();
        assert_eq!(coverage.end_since_launch_ms, 1);
        assert_eq!(coverage.missing_samples, 1);
        assert!(!coverage.complete);

        sampler.begin();
        sampler.state.publish(pass, ms(1), Some(reading(99)));
        clock.advance(ms(24));
        let (next, _) = sampler.state.start_pass(25).expect("reprobe");
        clock.advance(ms(1));
        sampler.state.publish(next, ms(26), Some(reading(7)));
        let close = close(&sampler, deadline);
        tokio::pin!(close);
        assert_pending(close.as_mut()).await;
        clock.advance(ms(24));
        let (_, peak) = ready(close.as_mut()).await.expect("closed");
        assert_eq!(peak.highest.unwrap().total_bytes, Some(7));
        assert_eq!(peak.reading_count, 1);
        assert!(peak.coverage.unwrap().complete);
    }

    #[tokio::test]
    async fn a_pass_cannot_enter_a_successor_that_starts_in_the_same_slot() {
        let (sampler, clock) = sampler();
        sampler.begin();
        let (old, _) = sampler.state.start_pass(0).expect("due slot");
        assert_eq!(sampler.end(false).reading_count, 0);
        sampler.begin();

        clock.advance(ms(1));
        sampler.state.publish(old, ms(1), Some(reading(99)));
        let closing = sampler
            .start_close(sampler.epoch() + ms(100))
            .expect("close");
        assert_eq!(closing.received_ms(), 1);
        clock.advance(ms(25));
        let seal = closing.seal();
        tokio::pin!(seal);
        let peak = ready(seal.as_mut()).await.expect("sealed").whole;
        assert_eq!(peak.highest, None);
        assert_eq!(peak.reading_count, 0);
        assert_eq!(peak.coverage.unwrap().missing_samples, 1);
    }

    #[tokio::test]
    async fn a_deadline_before_cutoff_does_not_stamp_a_future_end() {
        let (sampler, clock) = sampler();
        sampler.begin();
        clock.advance(Duration::from_micros(2_001));
        let closing = sampler
            .start_close(sampler.epoch() + ms(10))
            .expect("close");
        assert_eq!(closing.received_ms(), 3);
        let seal = closing.seal();
        tokio::pin!(seal);
        assert_pending(seal.as_mut()).await;
        clock.advance(Duration::from_micros(7_999));
        assert!(ready(seal.as_mut()).await.is_none());

        let coverage = sampler.end(false).coverage.unwrap();
        assert_eq!(coverage.end_since_launch_ms, 10);
        assert_eq!(coverage.missing_samples, 1);
        assert!(!coverage.complete);
    }

    #[tokio::test]
    async fn the_session_deadline_interrupts_a_stuck_last_pass() {
        let (sampler, clock) = sampler();
        sampler.begin();
        let (pass, _) = sampler.state.start_pass(0).expect("due slot");
        clock.advance(ms(25));
        let close = close(&sampler, sampler.epoch() + ms(26));
        tokio::pin!(close);
        assert_pending(close.as_mut()).await;
        clock.advance(ms(1));
        sampler.state.publish(pass, ms(24), Some(reading(99)));
        assert!(ready(close.as_mut()).await.is_none());

        let peak = sampler.end(false);
        assert_eq!(peak.highest, None);
        let coverage = peak.coverage.unwrap();
        assert_eq!(coverage.end_since_launch_ms, 25);
        assert_eq!(coverage.missing_samples, 1);
        assert!(!coverage.complete);
    }

    #[tokio::test]
    async fn termination_does_not_join_the_sampler_or_wait_for_an_acknowledgement() {
        let (sampler, clock) = sampler();
        sampler.begin();
        let (pass, _) = sampler.state.start_pass(0).expect("stuck pass");
        clock.advance(ms(25));
        let close = close(&sampler, sampler.epoch() + ms(100));
        tokio::pin!(close);
        assert_pending(close.as_mut()).await;

        let mut startup = Startup::default();
        sampler.finish(&mut startup);
        assert_eq!(startup.duration_ms, 0);
        assert!(ready(close.as_mut()).await.is_none());
        sampler.state.publish(pass, ms(24), Some(reading(99)));
        assert_eq!(sampler.end(false).highest, None);
    }

    #[tokio::test]
    async fn an_empty_window_is_not_complete() {
        let (sampler, _) = sampler();
        sampler.begin();
        let close = close(&sampler, sampler.epoch() + ms(100));
        tokio::pin!(close);
        let (received, peak) = ready(close.as_mut()).await.expect("closed");
        assert_eq!(received, 0);
        assert_eq!(peak.reading_count, 0);
        let coverage = peak.coverage.unwrap();
        assert_eq!(coverage.end_since_launch_ms, 0);
        assert_eq!(coverage.missing_samples, 0);
        assert!(!coverage.complete);
    }
}
