//! Fast memory sampling for one owned development launch.
//!
//! Readings use the existing hardware and runtime readers. A slow pass does not block control or
//! cleanup; its slot stays missing if it cannot provide evidence inside the right window.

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
    StartupBound, StartupEvidence,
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
    attribution::AttributionSource,
    memory_reading::{Acquisition, HostScope, ReadingGpu, ReadingPass, StartupCharge},
};

pub(super) struct Sampler {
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
        #[cfg(test)] startup_published: Arc<Notify>,
    ) -> std::io::Result<Self> {
        let machine = handle
            .machine
            .as_ref()
            .expect("machine facts recorded before start");
        let host_scope = if runtime.starts_on_create() {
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
            hardware,
            correlation: launch.correlation.clone(),
            fingerprint: launch.exact_intent_fingerprint(),
            #[cfg(test)]
            startup_published,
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
        Ok(Self { state, started_at })
    }

    pub(super) fn note_created(&self, workload: &WorkloadId, runtime_id: &str, created: Duration) {
        let mut windows = self.state.windows();
        windows.workload = Some((workload.clone(), runtime_id.to_owned()));
        windows
            .evidence
            .created_since_launch_ms
            .get_or_insert(millis(created));
    }

    pub(super) fn note_ready(&self) -> u64 {
        let mut windows = self.state.windows();
        let end = self.state.elapsed();
        windows.omit_outstanding(end);
        windows.generation += 1;
        windows.ready_since = Some(end);
        windows.ready_at = Some(end);
        windows.startup_peak = windows.startup.take().map(|window| window.seal(end, true));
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
        let summary = windows.startup_peak.take().unwrap_or_else(|| {
            windows
                .startup
                .take()
                .expect("unfinished startup")
                .seal(end, false)
        });
        windows.evidence.bounds.extend(summary.bounds);
        startup.duration_ms = ceil_millis(windows.ready_at.unwrap_or(end));
        startup.start_peak = Some(summary.peak);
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
        // Only the verified stopped Docker start uses this observer. Round inward.
        let end = millis(self.state.elapsed());
        if end > 0 {
            self.state.windows().evidence.non_execution = Some(LaunchTimeSpan {
                start_since_launch_ms: Some(0),
                end_since_launch_ms: Some(end),
            });
        }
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
                startup: Some(Window::new(0, interval, &gpus, host_scope)),
                ..Windows::default()
            }),
            gpus,
            host_scope,
            ready_read: Notify::new(),
            close_progress: Notify::new(),
            stop: CancellationToken::new(),
        }
    }

    fn window(&self, start: u64) -> Window {
        Window::new(start, self.interval, &self.gpus, self.host_scope)
    }

    fn elapsed(&self) -> Duration {
        self.clock.now() - self.epoch
    }

    fn dedicated(&self) -> bool {
        !self.gpus.is_empty() && self.gpus.iter().all(|gpu| !gpu.unified)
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
            slot,
            started: now,
            ready: windows.ready_at,
            during_activity: windows
                .scenario
                .as_ref()
                .and_then(|s| s.activity.as_ref())
                .is_some_and(ActivityWindow::is_open),
        };
        debug_assert!(windows.outstanding.is_none());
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

struct TimedMemory {
    sample: MemorySample,
    acquired: Duration,
    completed: Duration,
}

#[derive(Default)]
struct Windows {
    workload: Option<(WorkloadId, String)>,
    startup: Option<Window>,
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

impl Windows {
    fn omit_outstanding(&mut self, cutoff: Duration) {
        if let Some(pass) = self.outstanding.filter(|p| p.generation == self.generation) {
            self.omit(pass, cutoff);
        }
    }

    fn omit(&mut self, pass: Pass, cutoff: Duration) {
        if let Some(window) = self.startup.as_mut() {
            if let Some((at, reading)) = self.pending_hardware.take().filter(|(at, _)| *at < cutoff)
            {
                window.add(pass.slot, at, reading, Some(at));
            } else {
                window.omit(pass.slot, cutoff);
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
    slot: u64,
    started: Duration,
    ready: Option<Duration>,
    during_activity: bool,
}

#[derive(Default)]
struct ProcessState {
    lifetime: Option<HostProcessIdentity>,
    opening: Option<StartupCharge>,
}

struct Worker {
    runtime: Arc<dyn DevelopmentRuntime>,
    hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
    correlation: WorkloadCorrelation,
    fingerprint: String,
    #[cfg(test)]
    startup_published: Arc<Notify>,
    host_used_before_start: Option<u64>,
    state: Arc<Sampling>,
}

impl Worker {
    async fn run(self) {
        let worker = Arc::new(self);
        let state = &worker.state;
        let mut slot = 0;
        let process = Arc::new(tokio::sync::Mutex::new(ProcessState::default()));
        let independent = state.host_scope != HostScope::WithinGpu
            && (!worker.runtime.starts_on_create() || state.gpus.iter().any(|gpu| !gpu.unified));
        loop {
            let next = state.epoch + Duration::from_millis(slot);
            tokio::select! {
                biased;
                () = state.stop.cancelled() => break,
                () = state.clock.sleep_until(next) => {}
            }
            if let Some((pass, workload)) = state.start_pass(slot) {
                if independent && pass.ready.is_none() {
                    slot = tokio::select! {
                        biased;
                        () = state.stop.cancelled() => break,
                        next = worker.startup_read(pass, workload, &process) => next,
                    };
                    #[cfg(test)]
                    worker.startup_published.notify_one();
                    continue;
                }

                let read = async {
                    let mut process = process.lock().await;
                    worker
                        .read(
                            pass.ready,
                            workload.as_ref(),
                            &mut process,
                            worker.sample(false),
                        )
                        .await
                };
                let reading = tokio::select! {
                    biased;
                    () = state.stop.cancelled() => break,
                    reading = read => reading,
                };
                state.publish(pass, state.elapsed(), Some(reading));
            }
            slot = (millis(state.elapsed()) / state.interval + 1) * state.interval;
        }
    }

    // A process reader may block even while being polled. Give it one owned job, never a queue.
    // Its only hardware input is this slot's sample; a late result has no path into another slot.
    async fn startup_read(
        self: &Arc<Self>,
        pass: Pass,
        workload: Option<(WorkloadId, String)>,
        process: &Arc<tokio::sync::Mutex<ProcessState>>,
    ) -> u64 {
        let state = &self.state;
        let deadline = Duration::from_millis(pass.slot + state.interval);
        let job = process.clone().try_lock_owned().ok().map(|mut process| {
            let (send, receive) = tokio::sync::oneshot::channel();
            let worker = self.clone();
            let job = tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current().block_on(async {
                    tokio::select! {
                        biased;
                        () = worker.state.stop.cancelled() => None,
                        read = worker.read(
                            None,
                            workload.as_ref(),
                            &mut process,
                            worker.complete_startup(receive, deadline),
                        ) => Some(read),
                    }
                })
            });
            (send, job)
        });

        let sample = self.sample(true).await;
        // A late hardware read consumes the slot it landed in. Attribution alone never does.
        let next = sample.as_ref().map_or(pass.slot + state.interval, |read| {
            (millis(read.acquired) / state.interval + 1) * state.interval
        });
        let reading = if let Some((send, job)) = job {
            let _ = send.send(sample);
            tokio::select! {
                biased;
                result = job => result.ok().flatten(),
                () = state.clock.sleep_until(state.epoch + deadline) => None,
            }
        } else {
            None
        };

        // Both branches may wake together. Never count a result from an expired slot,
        // even when the clock has not moved again by the time the next slot completes.
        let captured = state.elapsed();
        state.publish(pass, captured, reading.filter(|_| captured < deadline));
        next
    }

    // A process listing can block inside the driver. Keep it in this pass's bounded
    // attribution job, off the device sampling path.
    async fn complete_startup(
        &self,
        receive: tokio::sync::oneshot::Receiver<Option<TimedMemory>>,
        deadline: Duration,
    ) -> Option<TimedMemory> {
        let mut read = receive.await.ok().flatten()?;
        if self.state.dedicated() {
            if self.state.elapsed() >= deadline || self.state.windows().startup.is_none() {
                return None;
            }
            self.hardware.complete_device_memory(&mut read.sample);
            read.completed = self.state.elapsed();
        }
        Some(read)
    }

    async fn sample(&self, startup: bool) -> Option<TimedMemory> {
        if self.state.host_scope == HostScope::WithinGpu {
            return None;
        }
        let hardware = self.hardware.clone();
        let state = self.state.clone();
        let baseline = (!self.runtime.starts_on_create())
            .then_some(self.host_used_before_start)
            .flatten();
        tokio::task::spawn_blocking(move || {
            if state.stop.is_cancelled() || (startup && state.windows().startup.is_none()) {
                return None;
            }
            let sample = if startup && state.dedicated() {
                hardware.sample_device_memory()
            } else {
                hardware.sample_memory()
            };
            let acquired = state.elapsed();
            if startup {
                state.stage_hardware(acquired, &sample, baseline);
            }
            Some(TimedMemory {
                sample,
                acquired,
                completed: acquired,
            })
        })
        .await
        .ok()
        .flatten()
    }

    async fn read(
        &self,
        ready: Option<Duration>,
        workload: Option<&(WorkloadId, String)>,
        process: &mut ProcessState,
        sample: impl Future<Output = Option<TimedMemory>>,
    ) -> Capture {
        let state = &self.state;
        let native = self.runtime.starts_on_create();
        let observe = async {
            let observation = if native {
                self.runtime
                    .observe_creating_memory(&self.correlation, &self.fingerprint)
                    .await
            } else if let Some((id, _)) = workload {
                self.runtime.observe_process_memory(id).await.ok()
            } else {
                None
            };
            (observation, state.elapsed())
        };
        let ProcessState { lifetime, opening } = process;
        let ((observation, process_at), sample) = tokio::join!(biased; observe, sample);
        let hardware = sample.as_ref().map(|read| read.acquired);
        // The independent counter has its own time. A sum must cover the full separation
        // of that counter, the process listing and the runtime observation.
        let skew = sample
            .as_ref()
            .map(|read| read.completed.max(process_at) - read.acquired.min(process_at));
        let mut sample = sample.map_or_else(unavailable_memory_sample, |read| read.sample);
        let root = observation.as_ref().and_then(|o| o.process.as_ref());
        let host = observation
            .as_ref()
            .map_or(&HostMemory::NotMeasured, |o| &o.host);
        let process = observation
            .as_ref()
            .map_or(&ProcessMemory::NotReported, |o| &o.memory);
        let mut identities = BTreeSet::new();
        let mut bound = None;
        let ownership = match root {
            None if !native && workload.is_none() => Err(ReadGapReason::PreCreate),
            None if lifetime.is_none() => Err(ReadGapReason::IdentityPending),
            None => Err(ReadGapReason::OwnershipLost),
            Some(root) if lifetime.as_ref().is_some_and(|known| known != root) => {
                Err(ReadGapReason::OwnershipLost)
            }
            Some(root) if native => {
                // The correlated launch can be measured before native create returns.
                if workload.is_none() {
                    let mut windows = state.windows();
                    let created = &mut windows.evidence.created_since_launch_ms;
                    *created = Some(created.unwrap_or(u64::MAX).min(millis(process_at)));
                }
                identities.insert(root.clone());
                Ok(())
            }
            Some(root) => {
                let (id, runtime_id) = workload.expect("container observation");
                // A local charge has already verified the live root and its exact container.
                // Engine statistics alone do not prove the host process or its group.
                let verified = match host {
                    HostMemory::LocalControlGroup { container_id, .. } => {
                        container_id == runtime_id
                    }
                    _ => self.runtime.inspect_process(id).await.is_ok_and(|facts| {
                        facts.runtime_process_id == *runtime_id
                            && facts.launch_fingerprint == self.fingerprint
                            && facts.process_id == Some(root.process_id)
                    }),
                };
                if verified {
                    identities = self
                        .runtime
                        .measurement_processes(
                            runtime_id,
                            root.clone(),
                            &mut sample.accelerator_processes,
                        )
                        .unwrap_or_default();
                    if ready.is_some() == opening.is_some()
                        && let Some(charge) = StartupCharge::read(
                            observation.as_ref().unwrap(),
                            root,
                            state.clock.clone(),
                        )
                        .await
                    {
                        if let Some(ready) = ready {
                            bound = charge.bound_since(
                                opening.as_ref().unwrap(),
                                state.epoch,
                                state.epoch + ready,
                            );
                            if bound.is_some() {
                                *opening = None;
                            }
                        } else {
                            *opening = Some(charge);
                        }
                    }
                    Ok(())
                } else {
                    Err(ReadGapReason::OwnershipLost)
                }
            }
        };
        if ownership.is_ok() && lifetime.is_none() {
            *lifetime = root.cloned();
        }
        let reading = Acquisition::capture(
            &ReadingPass {
                source: if native {
                    AttributionSource::RuntimeReported
                } else {
                    AttributionSource::ProcessObservations
                },
                gpus: &state.gpus,
                identities: &identities,
                sample: &sample,
                process,
                host,
                host_scope: state.host_scope,
                host_used_before_start: (!native).then_some(self.host_used_before_start).flatten(),
            },
            ownership,
            skew,
            Duration::from_millis(state.interval),
        );
        Capture {
            reading,
            hardware,
            bound,
        }
    }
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
            state.windows().startup = Some(state.window(0));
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
