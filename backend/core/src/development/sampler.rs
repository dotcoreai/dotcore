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
    MemoryArchitecture, MemoryPeak, MemoryReading,
};
use dotcore_runtime::{WorkloadCorrelation, WorkloadId, WorkloadLaunch};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{
    DevelopmentOwnershipHandle, DevelopmentRuntime,
    coverage::{ActivityWindow, Window, WindowSummary, ceil_millis, millis},
};
use crate::hardware::{
    attribution::AttributionSource,
    memory_reading::{
        HostScope, Reading, ReadingGpu, ReadingPass, host_memory_method, memory_reading,
    },
};

pub(super) struct Sampler {
    state: Arc<Sampling>,
    pub(super) started_at: u64,
    pub(super) host_scope: HostScope,
}

impl Sampler {
    pub(super) fn arm(
        runtime: Arc<dyn DevelopmentRuntime>,
        hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
        launch: &WorkloadLaunch,
        handle: &DevelopmentOwnershipHandle,
        interval: u64,
        clock: Arc<dyn Clock>,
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
        let state = Arc::new(Sampling::new(clock, interval));
        let worker = Worker {
            runtime,
            hardware,
            correlation: launch.correlation.clone(),
            fingerprint: launch.exact_intent_fingerprint(),
            gpus: machine
                .gpus
                .iter()
                .map(|gpu| ReadingGpu {
                    device_id: gpu.device_id.clone(),
                    unified: gpu.memory_architecture() == MemoryArchitecture::Unified,
                })
                .collect(),
            host_scope,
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
            state,
            started_at,
            host_scope,
        })
    }

    pub(super) fn note_created(&self, workload: &WorkloadId, runtime_id: &str) {
        self.state.windows().workload = Some((workload.clone(), runtime_id.to_owned()));
    }

    pub(super) fn note_ready(&self) -> u64 {
        let mut windows = self.state.windows();
        let end = self.state.elapsed();
        windows.generation += 1;
        windows.ready_since = Some(ceil_millis(end));
        windows.startup_peak = windows
            .startup
            .take()
            .map(|window| window.close(end, self.state.interval, true));
        ceil_millis(end)
    }

    pub(super) async fn sample_ready(&self) {
        // Do not let an intentionally loaded scenario become the at-ready baseline.
        let _ = real_time::bound(Duration::from_millis(2 * self.state.interval), async {
            while self.state.windows().ready.is_none() {
                self.state.ready_read.notified().await;
            }
        })
        .await;
        self.state.windows().ready_since = None;
    }
    pub(super) fn begin(&self) {
        let mut windows = self.state.windows();
        windows.generation += 1;
        windows.scenario = Some(Scenario {
            window: Window::new(self.elapsed()),
            closing: None,
            activity: None,
        });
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
        scenario.activity = Some(ActivityWindow::new(now));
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
        windows.generation += 1;
        let scenario = windows.scenario.take().expect("open scenario");
        if scenario.closing.is_some() {
            self.state.close_progress.notify_one();
        }
        let end = scenario.closing.map_or(now, |close| close.cutoff.min(now));
        scenario.window.close(
            end,
            self.state.interval,
            normal && scenario.closing.is_none(),
        )
    }

    pub(super) fn finish(&self) -> (u64, MemoryPeak, Option<MemoryReading>) {
        let mut windows = self.state.windows();
        let end = self.state.elapsed();
        self.state.stop.cancel();
        let startup = windows.startup_peak.take().unwrap_or_else(|| {
            windows.startup.take().expect("unfinished startup").close(
                end,
                self.state.interval,
                false,
            )
        });
        (ceil_millis(end), startup, windows.ready.take())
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
                    windows.generation += 1;
                    let scenario = windows.scenario.take().expect("closing scenario");
                    return Some(ScenarioPeaks {
                        activity: scenario
                            .activity
                            .map(|activity| activity.seal(state.interval)),
                        whole: scenario.window.close(closing.cutoff, state.interval, true),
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
    windows: Mutex<Windows>,
    ready_read: Notify,
    close_progress: Notify,
    stop: CancellationToken,
}

impl Sampling {
    fn new(clock: Arc<dyn Clock>, interval: u64) -> Self {
        Self {
            epoch: clock.now(),
            clock,
            interval,
            windows: Mutex::new(Windows {
                startup: Some(Window::new(0)),
                ..Windows::default()
            }),
            ready_read: Notify::new(),
            close_progress: Notify::new(),
            stop: CancellationToken::new(),
        }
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
        let mut slot = scheduled;
        if let Some(scenario) = &windows.scenario {
            if scenario
                .closing
                .is_some_and(|closing| now >= closing.cutoff)
            {
                return None;
            }
            // If a wake was delayed, measure the current slot rather than filling an old one.
            slot = millis(now) / self.interval * self.interval;
        }
        let pass = Pass {
            generation: windows.generation,
            slot,
            started: now,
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

    fn publish(&self, pass: Pass, captured: Duration, reading: Option<Reading>) {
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
                return;
            }
        }

        let Some(reading) = reading else {
            return;
        };
        if reading.reading.total_bytes.is_some()
            && windows.ready_since.is_some_and(|ready| pass.slot >= ready)
            && windows.ready.is_none()
        {
            windows.ready = Some(reading.reading.clone());
            self.ready_read.notify_one();
        }

        let Windows {
            startup, scenario, ..
        } = &mut *windows;
        if let Some(window) = startup {
            window.add(pass.slot, captured, reading, self.interval);
        } else if let Some(scenario) = scenario {
            if pass.during_activity
                && let Some(activity) = &mut scenario.activity
            {
                activity.add(pass.slot, pass.started, captured, &reading, self.interval);
            }
            scenario
                .window
                .add(pass.slot, captured, reading, self.interval);
        }
    }
}

#[derive(Default)]
struct Windows {
    workload: Option<(WorkloadId, String)>,
    startup: Option<Window>,
    startup_peak: Option<MemoryPeak>,
    ready_since: Option<u64>,
    ready: Option<MemoryReading>,
    scenario: Option<Scenario>,
    generation: u64,
    outstanding: Option<Pass>,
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
    during_activity: bool,
}

struct Worker {
    runtime: Arc<dyn DevelopmentRuntime>,
    hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
    correlation: WorkloadCorrelation,
    fingerprint: String,
    gpus: Vec<ReadingGpu>,
    host_scope: HostScope,
    host_used_before_start: Option<u64>,
    state: Arc<Sampling>,
}

impl Worker {
    async fn run(self) {
        let state = &self.state;
        let mut slot = 0;
        let mut lifetime = None;
        loop {
            let next = state.epoch + Duration::from_millis(slot);
            tokio::select! {
                biased;
                () = state.stop.cancelled() => break,
                () = state.clock.sleep_until(next) => {}
            }
            if let Some((pass, workload)) = state.start_pass(slot) {
                let reading = tokio::select! {
                    biased;
                    () = state.stop.cancelled() => break,
                    reading = self.read(workload.as_ref(), &mut lifetime, Duration::from_millis(state.interval)) => reading,
                };
                // Stamp completion after all observations and attribution, before the window lock.
                let captured = state.elapsed();
                state.publish(pass, captured, reading);
            }
            slot = (millis(state.elapsed()) / state.interval + 1) * state.interval;
        }
    }

    async fn read(
        &self,
        workload: Option<&(WorkloadId, String)>,
        lifetime: &mut Option<HostProcessIdentity>,
        interval: Duration,
    ) -> Option<Reading> {
        let native = self.runtime.starts_on_create();
        let observe = async {
            if native {
                self.runtime
                    .observe_creating_memory(&self.correlation, &self.fingerprint)
                    .await
            } else {
                self.runtime.observe_process_memory(&workload?.0).await.ok()
            }
        };
        if !native && workload.is_none() {
            return None;
        }
        let hardware = self.hardware.clone();
        let clock = self.state.clock.clone();
        let ((observation, process_at), sample) = tokio::join!(
            async { (observe.await, self.state.clock.now()) },
            tokio::task::spawn_blocking(move || (hardware.sample_memory(), clock.now()))
        );
        let observation = observation?;
        let process = observation.process?;
        if lifetime.get_or_insert_with(|| process.clone()) != &process {
            return None;
        }
        // A host charge is useful on its own, but hardware read more than one sampling interval
        // away cannot contribute to its total. A runtime-reported footprint needs no GPU rows.
        let mut sample = sample
            .ok()
            .filter(|(_, hardware_at)| {
                process_at
                    .max(*hardware_at)
                    .duration_since(process_at.min(*hardware_at))
                    <= interval
            })
            .map_or_else(unavailable_memory_sample, |(sample, _)| sample);
        if self.gpus.is_empty() {
            return None;
        }
        let identities = if native {
            BTreeSet::from([process])
        } else {
            self.runtime
                .measurement_processes(&workload?.1, process, &mut sample.accelerator_processes)
                .unwrap_or_default()
        };
        let source = if native {
            AttributionSource::RuntimeReported
        } else {
            AttributionSource::ProcessObservations
        };
        let mut reading = memory_reading(&ReadingPass {
            source,
            gpus: &self.gpus,
            identities: &identities,
            sample: &sample,
            process: &observation.memory,
            host: &observation.host,
            host_scope: self.host_scope,
            host_used_before_start: self.host_used_before_start,
        });
        if reading.host_bytes.is_none() && reading.gpus.is_empty() {
            return None;
        }
        if native
            || reading.total_bytes.is_none()
            || !reading.gpus.iter().all(|gpu| gpu.others_bytes == Some(0))
        {
            // A node-wide delta does not prove workload use without a whole reading and
            // visibility into other accelerator allocations.
            reading.host_used_increase_bytes = None;
        }
        Some(Reading {
            reading,
            host_method: host_memory_method(self.host_scope, &observation.host),
        })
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
mod tests {
    use super::*;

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

        assert_eq!(sampler.finish().0, 25);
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

#[cfg(test)]
fn sampler() -> (Sampler, dotcore_domain::clock::VirtualClock) {
    let clock = dotcore_domain::clock::VirtualClock::starting_at(std::time::UNIX_EPOCH);
    let state = Arc::new(Sampling::new(Arc::new(clock.clone()), 25));
    let sampler = Sampler {
        state,
        started_at: 0,
        host_scope: HostScope::Separate,
    };
    sampler.note_ready();
    sampler.state.windows().ready_since = None;
    (sampler, clock)
}

#[cfg(test)]
fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

#[cfg(test)]
fn reading(total: u64) -> Reading {
    Reading {
        reading: MemoryReading {
            total_bytes: Some(total),
            ..Default::default()
        },
        host_method: None,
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
