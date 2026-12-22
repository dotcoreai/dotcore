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

use super::{DevelopmentOwnershipHandle, DevelopmentRuntime, coverage::Window};
use crate::hardware::{
    attribution::AttributionSource,
    memory_reading::{
        HostScope, Reading, ReadingGpu, ReadingPass, host_memory_method, memory_reading,
    },
};

pub(super) struct Sampler {
    epoch: Instant,
    clock: Arc<dyn Clock>,
    pub(super) started_at: u64,
    pub(super) host_scope: HostScope,
    interval: u64,
    state: Arc<Mutex<Windows>>,
    ready_read: Arc<Notify>,
    stop: CancellationToken,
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
        let state = Arc::new(Mutex::new(Windows {
            workload: None,
            startup: Some(Window::new(0)),
            startup_peak: None,
            ready_since: None,
            ready: None,
            scenario: None,
            boundary: 0,
        }));
        let stop = CancellationToken::new();
        let ready_read = Arc::new(Notify::new());
        let worker = Worker {
            runtime,
            clock: clock.clone(),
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
            ready_read: ready_read.clone(),
            stop: stop.clone(),
        };
        // This runtime is owned by the sampling thread. A blocked vendor or process reader cannot
        // delay the command's runtime shutdown, and never owns the workload's locks.
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let epoch = clock.now();
        let started_at = millis(
            real_time::wall_now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default(),
        );
        std::thread::Builder::new()
            .name("development-memory".to_owned())
            .spawn(move || {
                executor.block_on(worker.run(epoch, interval));
            })?;
        Ok(Self {
            epoch,
            clock,
            started_at,
            host_scope,
            interval,
            state,
            ready_read,
            stop,
        })
    }

    pub(super) fn note_created(&self, workload: &WorkloadId, runtime_id: &str) {
        self.windows().workload = Some((workload.clone(), runtime_id.to_owned()));
    }

    pub(super) fn note_ready(&self) -> u64 {
        let mut windows = self.windows();
        let end = self.elapsed();
        windows.boundary += 1;
        windows.ready_since = Some(end);
        windows.startup_peak = windows
            .startup
            .take()
            .map(|window| window.close(end, self.interval, true));
        end
    }

    pub(super) async fn sample_ready(&self) {
        // Do not let an intentionally loaded scenario become the at-ready baseline.
        let _ = real_time::bound(Duration::from_millis(2 * self.interval), async {
            while self.windows().ready.is_none() {
                self.ready_read.notified().await;
            }
        })
        .await;
        self.windows().ready_since = None;
    }
    pub(super) fn begin(&self) {
        let mut windows = self.windows();
        windows.boundary += 1;
        windows.scenario = Some(Window::new(self.elapsed()));
    }

    pub(super) fn end(&self, normal: bool) -> MemoryPeak {
        let mut windows = self.windows();
        windows.boundary += 1;
        windows
            .scenario
            .take()
            .expect("open scenario")
            .close(self.elapsed(), self.interval, normal)
    }

    pub(super) fn finish(&self) -> (u64, MemoryPeak, Option<MemoryReading>) {
        let mut windows = self.windows();
        let end = self.elapsed();
        self.stop.cancel();
        let startup = windows.startup_peak.take().unwrap_or_else(|| {
            windows
                .startup
                .take()
                .expect("unfinished startup")
                .close(end, self.interval, false)
        });
        (end, startup, windows.ready.take())
    }

    pub(super) fn elapsed(&self) -> u64 {
        // Boundaries and completions share a lock. Round boundaries up and samples down so a
        // sample completed before the end is not discarded just because both fell in one millisecond.
        let elapsed = self.clock.now() - self.epoch;
        u64::try_from(elapsed.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }

    fn windows(&self) -> MutexGuard<'_, Windows> {
        self.state.lock().expect("measurement windows")
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct Windows {
    workload: Option<(WorkloadId, String)>,
    startup: Option<Window>,
    startup_peak: Option<MemoryPeak>,
    ready_since: Option<u64>,
    ready: Option<MemoryReading>,
    scenario: Option<Window>,
    boundary: u32,
}

struct Worker {
    runtime: Arc<dyn DevelopmentRuntime>,
    clock: Arc<dyn Clock>,
    hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
    correlation: WorkloadCorrelation,
    fingerprint: String,
    gpus: Vec<ReadingGpu>,
    host_scope: HostScope,
    host_used_before_start: Option<u64>,
    state: Arc<Mutex<Windows>>,
    ready_read: Arc<Notify>,
    stop: CancellationToken,
}

impl Worker {
    async fn run(self, epoch: Instant, interval: u64) {
        let mut slot = 0;
        let mut lifetime = None;
        loop {
            let next = epoch + Duration::from_millis(slot);
            tokio::select! {
                biased;
                () = self.stop.cancelled() => break,
                () = self.clock.sleep_until(next) => {}
            }
            let (workload, boundary, ready_since) = {
                let windows = self.state.lock().expect("measurement windows");
                (
                    windows.workload.clone(),
                    windows.boundary,
                    windows.ready_since,
                )
            };
            let sample = tokio::select! {
                biased;
                () = self.stop.cancelled() => break,
                sample = self.read(workload.as_ref(), &mut lifetime, Duration::from_millis(interval)) => sample,
            };
            let mut windows = self.state.lock().expect("measurement windows");
            let completed = millis(self.clock.now() - epoch);
            if self.stop.is_cancelled() {
                break;
            }
            // Completions and window boundaries share this lock. No previously completed reading
            // is queued across an edge, and a pass from an earlier slot cannot enter a later window.
            if let Some(reading) = sample {
                if reading.reading.total_bytes.is_some()
                    && ready_since.is_some_and(|ready| slot >= ready)
                    && windows.ready_since.is_some()
                    && windows.ready.is_none()
                {
                    windows.ready = Some(reading.reading.clone());
                    self.ready_read.notify_one();
                }
                let same_window = boundary == windows.boundary;
                let Windows {
                    startup, scenario, ..
                } = &mut *windows;
                if same_window && let Some(window) = startup.as_mut().or(scenario.as_mut()) {
                    window.add(slot, completed, reading, interval);
                }
            }
            slot = (completed / interval + 1) * interval;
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
        let clock = self.clock.clone();
        let ((observation, process_at), sample) = tokio::join!(
            async { (observe.await, self.clock.now()) },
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

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
