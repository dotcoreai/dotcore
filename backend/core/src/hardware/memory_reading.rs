//! Combines one pass of a workload's memory evidence into one telemetry memory reading: its memory
//! on each GPU it runs on, the host memory it holds, their total at that instant, and what other
//! workloads use on the same memory pools.
//!
//! Every part is read in the same pass, so the total is a sum taken at one instant rather than a
//! sum of separate maxima. A part that could not be read stays absent, never zero, and a total
//! needs every part it sums. Whether host memory applies is decided here from the execution
//! target's platform, never by the runtime: on an Apple machine the workload's footprint already
//! holds its host memory, so the GPU reading is the whole total.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use dotcore_domain::{
    clock::Clock,
    hardware_observation::{
        AcceleratorProcessObservation, AcceleratorVendorProcessResult, MemorySample,
        ObservedAcceleratorProcess,
    },
    host_process::HostProcessIdentity,
};
use dotcore_host_process::ProcessLifetime;
use dotcore_node_hardware::cgroup_memory::ContainerChargePeak;
use dotcore_proto::dotcore::telemetry::record::v1::{
    AttributedScope, GpuMemorySource, GpuReading, HostMemoryMethod, LaunchTimeSpan, MemoryMethod,
    MemoryPeak, MemoryQuantity, MemoryReadQuality, MemoryReading, PoolReadQuality, ReadGapReason,
    StartupBound, StartupBoundMethod, StartupBoundScope, StartupDiagnostics, StartupGapReason,
    StartupReadSource, StartupSamples,
};
use dotcore_runtime::{HostMemory, ProcessMemory, ProcessMemoryObservation};
use tokio::time::Instant;

use super::attribution::AttributionSource;
use super::startup_diagnostics::Gaps;

/// One GPU a workload runs on, in the order its readings list them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReadingGpu {
    pub(crate) device_id: String,

    /// Whether the GPU allocates from the host's memory rather than its own.
    pub(crate) unified: bool,
}

/// Whether a workload's host memory is measured apart from its GPU memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostScope {
    /// Host memory is its own part of the total.
    Separate,

    /// The GPU reading already holds the workload's host memory, as an Apple footprint does.
    WithinGpu,
}

impl HostScope {
    /// The host scope on a target platform's operating system: Apple machines measure each
    /// workload's footprint, which holds its host memory.
    pub(crate) fn for_operating_system(operating_system: &str) -> Self {
        if operating_system == "darwin" {
            Self::WithinGpu
        } else {
            Self::Separate
        }
    }
}

/// The evidence of one reading pass of a workload.
pub(crate) struct ReadingPass<'a> {
    /// How the hosting node attributes the workload's GPU memory.
    pub(crate) source: AttributionSource,

    /// The GPUs the workload runs on.
    pub(crate) gpus: &'a [ReadingGpu],

    /// The workload's engine processes, whose rows and descendants' rows are its own.
    pub(crate) identities: &'a BTreeSet<HostProcessIdentity>,

    /// Host and accelerator memory with the processes on each device.
    pub(crate) sample: &'a MemorySample,

    /// Process memory the runtime reported for the workload.
    pub(crate) process: &'a ProcessMemory,

    /// Host memory the runtime reported for the workload.
    pub(crate) host: &'a HostMemory,

    pub(crate) host_scope: HostScope,

    /// The host's used memory just before the workload started, for a workload measured alone;
    /// `None` when it wasn't read or other workloads share the host, as a deployment's do.
    pub(crate) host_used_before_start: Option<u64>,
}

/// Combines one reading pass into a memory reading. GPU readings are listed for every GPU or for
/// none, when the workload's GPU memory could not be attributed in this pass.
pub(crate) fn memory_reading(pass: &ReadingPass<'_>) -> MemoryReading {
    Acquisition::measure(pass).reading
}

/// One scoped high-water observation. The startup sampler keeps the first verified observation
/// and takes a second after readiness, apart from its sampled workload peaks.
pub(crate) struct StartupCharge {
    container_id: String,
    root: HostProcessIdentity,
    peak: ContainerChargePeak,
    started: Instant,
    completed: Instant,
}

impl StartupCharge {
    /// Reads the local hierarchy off the async executor. A runtime statistic or an unverified
    /// process cannot open a scope, including a process known only inside a guest.
    pub(crate) async fn read(
        observation: &ProcessMemoryObservation,
        expected: &HostProcessIdentity,
        clock: Arc<dyn Clock>,
    ) -> Option<Self> {
        let container_id = charge_container(observation, expected)?.to_owned();
        let root = expected.clone();
        tokio::task::spawn_blocking(move || {
            let started = clock.now();
            let peak = ContainerChargePeak::read(&container_id, &root)?;
            Some(Self {
                container_id,
                root,
                peak,
                started,
                completed: clock.now(),
            })
        })
        .await
        .ok()?
    }

    /// Encloses only the verified host charge between reads of this launch. The final read
    /// can include later activity, so it is never a sampled startup value or a unified total.
    pub(crate) fn bound_since(
        &self,
        opening: &Self,
        launch: Instant,
        ready: Instant,
    ) -> Option<StartupBound> {
        if self.container_id != opening.container_id
            || self.root != opening.root
            || opening.started < launch
        {
            return None;
        }
        charge_bound(
            opening.completed.checked_duration_since(launch)?,
            self.started.checked_duration_since(launch)?,
            ready.checked_duration_since(launch)?,
            self.peak.since(&opening.peak)?,
        )
    }
}

fn charge_container<'a>(
    observation: &'a ProcessMemoryObservation,
    expected: &HostProcessIdentity,
) -> Option<&'a str> {
    let HostMemory::LocalControlGroup { container_id, .. } = &observation.host else {
        return None;
    };
    (!container_id.is_empty() && observation.process.as_ref()? == expected).then_some(container_id)
}

fn charge_bound(
    opened: Duration,
    closing: Duration,
    ready: Duration,
    bytes: u64,
) -> Option<StartupBound> {
    // Round inward. The counter could have been acquired anywhere inside each read.
    let start = u64::try_from(opened.as_nanos().div_ceil(1_000_000)).ok()?;
    let end = millis(closing);
    if Duration::from_millis(start) >= ready || Duration::from_millis(end) < ready {
        return None;
    }
    Some(StartupBound {
        quantity: MemoryQuantity::Host.into(),
        gpu_index: None,
        scope: StartupBoundScope::WorkloadHost.into(),
        method: StartupBoundMethod::CgroupChargeHighWater.into(),
        span: Some(LaunchTimeSpan {
            start_since_launch_ms: Some(start),
            end_since_launch_ms: Some(end),
        }),
        upper_bytes: Some(bytes),
        missed_sample_slots: None,
        samples: None,
    })
}

/// A single acquisition, including independent devices even when the ordered reading is incomplete.
/// A failed identity check cannot contribute workload bytes, but does not erase a device counter.
#[derive(Clone)]
pub(crate) struct Acquisition {
    pub(crate) reading: MemoryReading,
    pub(crate) method: MemoryMethod,
    devices: Vec<Option<GpuReading>>,
    device_used: Vec<Option<DeviceUse>>,
    host_growth: Option<u64>,
    listings: Vec<Option<GpuListing>>,
    gap: Option<ReadGapReason>,
    skew: Option<Duration>,

    /// Separation of the hardware and runtime observations, when it allows summing them.
    synchronized: Option<Duration>,
}

/// Ordinary bounds must still reject a counter smaller than a process reading even
/// when the pass later loses ownership. Controlled diagnostics retain both facts.
#[derive(Clone, Copy)]
struct DeviceUse {
    bytes: u64,
    consistent: bool,
}

/// The processes one complete listing showed on a GPU, told apart by whether they are the
/// workload's.
#[derive(Clone)]
struct GpuListing {
    /// Whether it showed any of the workload's processes, with or without their bytes.
    workload: bool,

    others: BTreeSet<ProcessLifetime>,
}

impl Acquisition {
    /// The caller verifies the launch lifetime across the pass. A synchronized sum additionally
    /// needs bounded separation between hardware and runtime observations.
    pub(crate) fn capture(
        pass: &ReadingPass<'_>,
        ownership: Result<(), ReadGapReason>,
        skew: Option<Duration>,
        max_skew: Duration,
    ) -> Self {
        let mut measured = Self::measure(pass);
        if let Err(reason) = ownership {
            measured.omit_workload(reason);
        } else if pass.host_scope == HostScope::Separate {
            measured.synchronized = skew.filter(|&s| s <= max_skew);
            if skew.is_some_and(|s| s <= max_skew) {
                if measured.reading.total_bytes.is_some() {
                    measured.skew = skew;
                }
            } else {
                if measured.reading.total_bytes.is_some() {
                    measured.gap = Some(ReadGapReason::Skew);
                }
                measured.reading.total_bytes = None;
                measured.reading.others_host_bytes = None;
            }
        }
        let reading = &mut measured.reading;
        if pass.host_scope == HostScope::WithinGpu
            || reading.total_bytes.is_none()
            || !reading.gpus.iter().all(|g| g.others_bytes == Some(0))
        {
            reading.host_used_increase_bytes = None;
        }
        measured
    }

    /// Retains independent device counters when the workload acquisition is inadmissible.
    pub(crate) fn omit_workload(&mut self, reason: ReadGapReason) {
        self.reading = MemoryReading::default();
        self.devices.fill(None);
        self.skew = None;
        self.synchronized = None;
        self.gap = Some(reason);
    }

    /// Keeps an earlier hardware-only pass in the same slot as an identity wake.
    /// Its counters never enter the attributed readings or their synchronized total.
    pub(crate) fn retain_prior_counters(&mut self, earlier: Self) {
        self.device_used = earlier.device_used;
        self.host_growth = earlier.host_growth;
    }

    /// Whether a complete process listing showed the workload on the GPU at `index`.
    pub(crate) fn shows_workload_on(&self, index: usize) -> bool {
        self.listings[index]
            .as_ref()
            .is_some_and(|listing| listing.workload)
    }

    fn startup_gap(&self, pool: &PoolReadQuality) -> StartupGapReason {
        match self.gap {
            Some(ReadGapReason::PreCreate) => return StartupGapReason::PreCreate,
            Some(ReadGapReason::IdentityPending) => return StartupGapReason::IdentityPending,
            Some(ReadGapReason::OwnershipLost) => return StartupGapReason::OwnershipLost,
            Some(ReadGapReason::Skew) => return StartupGapReason::Skew,
            Some(ReadGapReason::MissedOrLate) => return StartupGapReason::Cutoff,
            _ => {}
        }
        let device = match pool.quantity() {
            MemoryQuantity::Gpu => pool.gpu_index.map(|index| index as usize),
            MemoryQuantity::Total => self.devices.iter().position(Option::is_none),
            _ => None,
        };
        if let Some(index) = device
            && self.method.gpu_scope() == AttributedScope::Accelerator
            && self.method.gpu_source() == GpuMemorySource::ProcessObservations
        {
            return match &self.listings[index] {
                None => StartupGapReason::ListingUnavailable,
                Some(listing) if !listing.workload => StartupGapReason::ProcessRowAbsent,
                Some(_) => StartupGapReason::BytesUnavailable,
            };
        }
        StartupGapReason::BytesUnavailable
    }

    /// The workload's memory in this pass, had it none on the GPUs marked in `released`: every
    /// other part must really have been read, and close enough together to sum.
    fn released_total(&self, released: &[bool]) -> Result<u64, ReadGapReason> {
        let total = self
            .devices
            .iter()
            .zip(released)
            .try_fold(
                self.reading
                    .host_bytes
                    .ok_or(ReadGapReason::BytesUnavailable)?,
                |sum, (gpu, &released)| match gpu {
                    Some(gpu) => sum.checked_add(gpu.bytes),
                    None => released.then_some(sum),
                },
            )
            .ok_or(ReadGapReason::BytesUnavailable)?;
        self.synchronized.ok_or(ReadGapReason::Skew)?;
        Ok(total)
    }

    fn measure(pass: &ReadingPass<'_>) -> Self {
        let rows = process_rows(&pass.sample.accelerator_processes);
        let host_bytes = match (pass.host_scope, pass.host) {
            (
                HostScope::Separate,
                HostMemory::ControlGroup { bytes }
                | HostMemory::LocalControlGroup { bytes, .. }
                | HostMemory::Estimate { bytes },
            ) => Some(*bytes),
            _ => None,
        };
        let footprint = pass.host_scope == HostScope::WithinGpu;
        let host_part = if footprint { Some(0) } else { host_bytes };
        let runtime = pass.source == AttributionSource::RuntimeReported
            && matches!(pass.process, ProcessMemory::Available { .. });
        let method = MemoryMethod {
            host: host_memory_method(pass.host_scope, pass.host)
                .unwrap_or_default()
                .into(),
            gpu_scope: if footprint {
                AttributedScope::ProcessTree
            } else {
                AttributedScope::Accelerator
            }
            .into(),
            gpu_source: match pass.source {
                AttributionSource::Simulated => GpuMemorySource::Simulated,
                AttributionSource::RuntimeReported if runtime => GpuMemorySource::RuntimeReported,
                _ => GpuMemorySource::ProcessObservations,
            }
            .into(),
        };
        let mut devices = Vec::with_capacity(pass.gpus.len());
        let mut device_used = Vec::with_capacity(pass.gpus.len());
        let mut listings = Vec::with_capacity(pass.gpus.len());
        let mut total_bytes = host_part;
        let mut host_pool_use = host_part;
        for gpu in pass.gpus {
            let mut samples = pass
                .sample
                .accelerators
                .iter()
                .filter(|s| s.device_id == gpu.device_id);
            let sample = samples.next().filter(|_| samples.next().is_none());
            let used = sample.and_then(|s| s.memory_used_bytes);
            let bytes = attributed_gpu_bytes(pass, rows.as_deref(), &gpu.device_id);
            listings.push(
                sample
                    .zip(rows.as_deref())
                    .and_then(|(_, rows)| gpu_listing(pass, rows, &gpu.device_id)),
            );
            devices.push(bytes.map(|bytes| {
                GpuReading {
                    bytes,
                    others_bytes: rows
                        .as_deref()
                        .and_then(|rows| others_bytes(rows, &gpu.device_id, pass.identities)),
                    device_used_bytes: used,
                }
            }));
            device_used.push(
                used.filter(|&used| {
                    !gpu.unified
                        && sample
                            .and_then(|s| s.memory_total_bytes)
                            .is_some_and(|total| used <= total)
                })
                .map(|used| DeviceUse {
                    bytes: used,
                    consistent: bytes.is_none_or(|own| own <= used),
                }),
            );
            total_bytes = total_bytes
                .zip(bytes)
                .and_then(|(sum, value)| sum.checked_add(value));
            if gpu.unified {
                host_pool_use = host_pool_use
                    .zip(bytes)
                    .and_then(|(sum, value)| sum.checked_add(value));
            }
        }
        if pass.gpus.is_empty() {
            total_bytes = None;
        }
        let host_used = pass
            .sample
            .host
            .as_ref()
            .and_then(|host| host.total_bytes.checked_sub(host.available_bytes));
        let reading = MemoryReading {
            gpus: devices
                .iter()
                .copied()
                .collect::<Option<_>>()
                .unwrap_or_default(),
            host_bytes,
            total_bytes,
            host_used_increase_bytes: pass
                .gpus
                .iter()
                .any(|gpu| gpu.unified)
                .then(|| host_used.zip(pass.host_used_before_start))
                .flatten()
                .map(|(now, before)| now.saturating_sub(before)),
            others_host_bytes: host_used
                .zip(host_pool_use)
                .map(|(used, own)| used.saturating_sub(own)),
        };
        Self {
            host_growth: reading.host_used_increase_bytes,
            reading,
            method,
            devices,
            device_used,
            listings,
            gap: None,
            skew: None,
            synchronized: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture(reading: MemoryReading) -> Self {
        Self {
            devices: vec![reading.gpus.first().copied()],
            device_used: vec![None],
            host_growth: reading.host_used_increase_bytes,
            listings: vec![None],
            method: MemoryMethod {
                host: HostMemoryMethod::CgroupChargedLessPageCache.into(),
                gpu_scope: AttributedScope::Accelerator.into(),
                gpu_source: GpuMemorySource::ProcessObservations.into(),
            },
            gap: None,
            skew: None,
            synchronized: None,
            reading,
        }
    }
}

/// The method a runtime's host memory answer was measured by, or `None` when the answer names
/// none, as an unavailable reading of a runtime that does measure it.
pub(crate) fn host_memory_method(
    host_scope: HostScope,
    host: &HostMemory,
) -> Option<HostMemoryMethod> {
    match (host_scope, host) {
        (HostScope::WithinGpu, _) => Some(HostMemoryMethod::NotApplicable),
        (
            HostScope::Separate,
            HostMemory::ControlGroup { .. } | HostMemory::LocalControlGroup { .. },
        ) => Some(HostMemoryMethod::CgroupChargedLessPageCache),
        (HostScope::Separate, HostMemory::Estimate { .. }) => Some(HostMemoryMethod::Estimate),
        (HostScope::Separate, HostMemory::NotMeasured) => Some(HostMemoryMethod::Unavailable),
        (HostScope::Separate, HostMemory::Unavailable(_)) => None,
    }
}

/// The processes seen beside a workload on each of its GPUs, which tell whether a later listing
/// without the workload shows only processes known not to be its own.
pub(crate) struct AttributedGpus {
    /// The other processes of the last pass that measured the workload on each GPU.
    others: Vec<Option<BTreeSet<ProcessLifetime>>>,
}

impl AttributedGpus {
    pub(crate) fn new(gpus: &[ReadingGpu]) -> Self {
        Self {
            others: vec![None; gpus.len()],
        }
    }

    /// Learns the pass, and answers which GPUs the workload was measured on before and is provably
    /// gone from in it. A process never seen beside the workload may be its own under a parent
    /// that already exited, so it proves nothing. A workload gone before it was `stopping` left for
    /// another reason, so nothing is proven on that GPU until it is measured there again.
    pub(crate) fn absent_from(&mut self, read: &Acquisition, stopping: bool) -> Vec<bool> {
        self.others
            .iter_mut()
            .zip(&read.devices)
            .zip(&read.listings)
            .map(|((known, measured), listing)| {
                let Some(listing) = listing else {
                    return false;
                };
                if measured.is_some() {
                    *known = Some(listing.others.clone());
                    return false;
                }
                if !stopping {
                    *known = None;
                }
                !listing.workload
                    && known
                        .as_ref()
                        .is_some_and(|known| listing.others.is_subset(known))
            })
            .collect()
    }
}

/// One reading pass of a workload, with the host method the runtime's answer names.
pub(crate) struct Reading {
    pub(crate) reading: MemoryReading,
    pub(crate) host_method: Option<HostMemoryMethod>,
}

/// The highest readings over a stretch: each value its own maximum, the total the highest sum
/// taken at one instant, and the host method the readings named. A value no reading held stays
/// absent.
#[derive(Default)]
pub(crate) struct PeakReadings {
    highest: MemoryReading,
    highest_total_offset_ms: u64,
    reading_count: u32,
    host_method: Option<HostMemoryMethod>,
    mixed_host: bool,
}

impl PeakReadings {
    /// Adds one reading taken `offset_ms` after the stretch began.
    pub(crate) fn add(&mut self, reading: &Reading, offset_ms: u64) {
        self.record(&reading.reading, reading.host_method, offset_ms);
    }

    fn record(
        &mut self,
        reading_value: &MemoryReading,
        host_method: Option<HostMemoryMethod>,
        offset_ms: u64,
    ) {
        self.reading_count = self.reading_count.saturating_add(1);
        if let Some(method) = host_method {
            self.mixed_host |= self.host_method.is_some_and(|known| known != method);
            self.host_method = Some(method);
        }
        let highest = &mut self.highest;
        if highest.gpus.is_empty() {
            highest.gpus.clone_from(&reading_value.gpus);
        } else if highest.gpus.len() == reading_value.gpus.len() {
            for (highest, gpu) in highest.gpus.iter_mut().zip(&reading_value.gpus) {
                merge_gpu(highest, gpu);
            }
        }
        if reading_value.total_bytes > highest.total_bytes {
            highest.total_bytes = reading_value.total_bytes;
            self.highest_total_offset_ms = offset_ms;
        }
        highest.host_bytes = highest.host_bytes.max(reading_value.host_bytes);
        highest.host_used_increase_bytes = highest
            .host_used_increase_bytes
            .max(reading_value.host_used_increase_bytes);
        highest.others_host_bytes = highest
            .others_host_bytes
            .max(reading_value.others_host_bytes);
    }

    /// The peak of the readings taken, or `None` before the first one.
    pub(crate) fn peak(&self, interval: Duration) -> Option<MemoryPeak> {
        (self.reading_count > 0).then(|| MemoryPeak {
            coverage: None,
            highest: Some(self.highest.clone()),
            highest_total_offset_ms: self.highest_total_offset_ms,
            reading_count: self.reading_count,
            interval_ms: u32::try_from(interval.as_millis()).unwrap_or(u32::MAX),
            read_quality: None,
        })
    }

    /// A single comparable host method, never the first of several incompatible methods.
    pub(crate) fn host_method(&self) -> Option<HostMemoryMethod> {
        self.host_method.filter(|_| !self.mixed_host)
    }
}

/// Scheduled acquisitions in one half-open window. Times are offsets from this window's start;
/// callers admit only passes captured inside it and supply each attempted slot at most once.
pub(crate) struct ScheduledPeak {
    peak: PeakReadings,
    quality: MemoryReadQuality,
    devices: Vec<Option<GpuReading>>,
    bounds: Vec<StartupBound>,
    next: Duration,
    interval: Duration,
    startup: Option<Box<Gaps>>,
}

impl ScheduledPeak {
    /// Enables bounded quantity diagnostics only for the launch window.
    pub(crate) fn track_startup(&mut self) {
        self.startup.get_or_insert_with(Box::default);
    }

    /// Counts one attempted startup slot that supplied no reading. Earlier acquisitions
    /// must have been submitted before this slot is closed.
    pub(crate) fn omit_startup(&mut self, scheduled: Duration, reason: StartupGapReason) {
        if scheduled < self.next
            || !(scheduled - self.next)
                .as_nanos()
                .is_multiple_of(self.interval.as_nanos())
        {
            return;
        }
        self.skip_to(scheduled);
        self.omit_attempt();
        self.miss_until(scheduled + self.interval, reason);
    }

    /// Appends the quantity gaps to the launch's source and timing evidence.
    pub(crate) fn finish_startup(
        mut self,
        end: Duration,
        diagnostics: &mut StartupDiagnostics,
    ) -> (MemoryPeak, Vec<StartupBound>) {
        self.skip_to(end);
        if let Some(gaps) = self.startup.take() {
            gaps.finish(end, diagnostics);
        }
        self.finish(end)
    }

    pub(crate) fn new(
        gpus: &[ReadingGpu],
        scope: HostScope,
        controlled: bool,
        first_slot: Duration,
        interval: Duration,
    ) -> Self {
        assert!(!interval.is_zero());
        let mut pools = Vec::new();
        let mut bounds = Vec::new();
        if scope == HostScope::Separate {
            for (index, gpu) in gpus.iter().enumerate() {
                let index = u32::try_from(index).expect("device index");
                pools.push(pool(MemoryQuantity::Gpu, Some(index)));
                if !gpu.unified {
                    bounds.push(StartupBound {
                        quantity: MemoryQuantity::Gpu.into(),
                        gpu_index: Some(index),
                        scope: StartupBoundScope::DedicatedDevice.into(),
                        method: StartupBoundMethod::SampledDeviceUsed.into(),
                        missed_sample_slots: Some(0),
                        ..Default::default()
                    });
                }
            }
            pools.push(pool(MemoryQuantity::Host, None));
        }
        pools.push(pool(MemoryQuantity::Total, None));
        if controlled && scope == HostScope::Separate && gpus.iter().any(|g| g.unified) {
            pools.push(pool(MemoryQuantity::HostUsedIncrease, None));
        }
        if controlled && first_slot.is_zero() {
            if scope == HostScope::Separate
                && !gpus.is_empty()
                && gpus.iter().all(|gpu| gpu.unified)
            {
                bounds.push(StartupBound {
                    quantity: MemoryQuantity::HostUsedIncrease.into(),
                    scope: StartupBoundScope::UnifiedPool.into(),
                    method: StartupBoundMethod::SampledHostUsedIncrease.into(),
                    missed_sample_slots: Some(0),
                    ..Default::default()
                });
            }
            for bound in &mut bounds {
                bound.samples = Some(StartupSamples {
                    usable_reads: Some(0),
                    late_reads: Some(0),
                    overlap_reads: Some(0),
                    below_attributed_reads: Some(0),
                    peak_offset_ms: None,
                });
            }
        }
        Self {
            peak: PeakReadings::default(),
            quality: MemoryReadQuality {
                attempted_reads: Some(0),
                max_synchronized_skew_ms: None,
                pools,
            },
            devices: vec![None; gpus.len()],
            bounds,
            next: first_slot,
            startup: None,
            interval,
        }
    }

    /// A late acquisition still contributes observed maxima but cannot cover a subsequent slot.
    /// Device-only observations use their own hardware completion, before workload attribution.
    pub(crate) fn add(
        &mut self,
        scheduled: Duration,
        completed: Duration,
        hardware_completed: Option<Duration>,
        read: &Acquisition,
    ) {
        let released = vec![false; self.devices.len()];
        self.add_released(scheduled, completed, hardware_completed, read, &released);
    }

    /// Adds an acquisition as [`Self::add`] does, where the caller established that the workload
    /// had released the GPUs marked in `released`. Their slots, and those of a total that counts
    /// them as zero, are kept apart from measured ones.
    pub(crate) fn add_released(
        &mut self,
        scheduled: Duration,
        completed: Duration,
        hardware_completed: Option<Duration>,
        read: &Acquisition,
        released: &[bool],
    ) {
        if scheduled < self.next
            || completed < scheduled
            || !(scheduled - self.next)
                .as_nanos()
                .is_multiple_of(self.interval.as_nanos())
        {
            return;
        }
        self.skip_to(scheduled);
        self.next = scheduled + self.interval;
        let late = completed >= self.next;
        let offset = millis(completed);
        increment(&mut self.quality.attempted_reads, 1);
        let released_total =
            (!late && released.contains(&true)).then(|| read.released_total(released));
        let skew = match released_total {
            Some(Ok(_)) => read.synchronized,
            _ => read.skew,
        };
        if let Some(skew) = skew {
            let ceil = u64::try_from(skew.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX);
            self.quality.max_synchronized_skew_ms =
                self.quality.max_synchronized_skew_ms.max(Some(ceil));
        }
        for pool in &mut self.quality.pools {
            let mut method = read.method;
            let usable = match pool.quantity() {
                MemoryQuantity::Gpu => {
                    method.host = HostMemoryMethod::Unspecified.into();
                    read.devices[pool.gpu_index.unwrap() as usize].is_some()
                }
                MemoryQuantity::Host => {
                    method = MemoryMethod {
                        host: method.host,
                        ..Default::default()
                    };
                    read.reading.host_bytes.is_some()
                }
                MemoryQuantity::Total => read.reading.total_bytes.is_some(),
                MemoryQuantity::HostUsedIncrease => read.reading.host_used_increase_bytes.is_some(),
                MemoryQuantity::Unspecified => unreachable!(),
            };
            let zeroed = !late
                && match pool.quantity() {
                    MemoryQuantity::Gpu => released[pool.gpu_index.unwrap() as usize],
                    MemoryQuantity::Total => matches!(released_total, Some(Ok(_))),
                    _ => false,
                };
            if zeroed {
                increment(&mut pool.released_slots, 1);
                if pool.first_released_offset_ms.is_none() {
                    pool.first_released_offset_ms = Some(offset);
                    if pool.last_usable_offset_ms.is_some() {
                        update_gap(pool, offset);
                    }
                }
                continue;
            }
            if usable {
                if pool.usable_reads == Some(0) {
                    pool.method = Some(method);
                } else if pool.method != Some(method) {
                    pool.method = None;
                    note_gap(pool, ReadGapReason::MethodChanged);
                }
                increment(&mut pool.usable_reads, 1);
                increment(&mut pool.late_reads, u32::from(late));
                pool.first_usable_offset_ms.get_or_insert(offset);
                update_gap(pool, offset);
                pool.last_usable_offset_ms = Some(offset);
            } else {
                let reason = match (pool.quantity(), released_total) {
                    (MemoryQuantity::Total, Some(Err(reason))) => reason,
                    _ => read.gap.unwrap_or(ReadGapReason::BytesUnavailable),
                };
                note_gap(pool, reason);
            }
            if late || !usable {
                missed(pool, scheduled, self.next, 1);
                if let Some(gaps) = &mut self.startup {
                    let reason = if usable {
                        StartupGapReason::Late
                    } else {
                        read.startup_gap(pool)
                    };
                    gaps.record(
                        pool.quantity(),
                        StartupReadSource::Unspecified,
                        pool.gpu_index,
                        scheduled..self.next,
                        1,
                        reason,
                    );
                }
            }
            if late {
                note_gap(pool, ReadGapReason::MissedOrLate);
            }
        }
        for bound in &mut self.bounds {
            let (bytes, attributed) = match bound.gpu_index {
                Some(index) => {
                    let index = index as usize;
                    // A runtime-only identity wake can share a slot with an earlier
                    // counter. Only compare values collected in the same pass.
                    let own = read.devices[index]
                        .filter(|gpu| gpu.device_used_bytes.is_some())
                        .map(|gpu| gpu.bytes);
                    let used = read.device_used[index]
                        .filter(|device| bound.samples.is_some() || device.consistent)
                        .map(|device| device.bytes);
                    (used, own)
                }
                None => (read.host_growth, read.reading.total_bytes),
            };
            let observation = hardware_completed
                .filter(|time| (scheduled..=completed).contains(time))
                .zip(bytes);
            if let Some((time, bytes)) = observation {
                if let Some(samples) = &mut bound.samples {
                    increment(&mut samples.usable_reads, 1);
                    increment(&mut samples.late_reads, u32::from(time >= self.next));
                    if bound.upper_bytes.is_none_or(|peak| bytes > peak) {
                        samples.peak_offset_ms = Some(millis(time));
                    }
                    if let Some(own) = attributed {
                        increment(&mut samples.overlap_reads, 1);
                        increment(&mut samples.below_attributed_reads, u32::from(bytes < own));
                    }
                }
                bound.upper_bytes = bound.upper_bytes.max(Some(bytes));
                let span = bound.span.get_or_insert_default();
                span.start_since_launch_ms.get_or_insert(millis(time));
                span.end_since_launch_ms = Some(millis(time));
            }
            if observation.is_none_or(|(time, _)| time >= self.next) {
                increment(&mut bound.missed_sample_slots, 1);
                // Snapshot timing already accounts for skipped, unfinished and late reads.
                // A completed snapshot can still lack a valid counter for just this device.
                if bound.gpu_index.is_some()
                    && hardware_completed.is_some_and(|at| (scheduled..self.next).contains(&at))
                    && let Some(gaps) = &mut self.startup
                {
                    gaps.record(
                        MemoryQuantity::Unspecified,
                        StartupReadSource::DeviceUsed,
                        bound.gpu_index,
                        scheduled..self.next,
                        1,
                        StartupGapReason::BytesUnavailable,
                    );
                }
            }
        }
        for (highest, gpu) in self.devices.iter_mut().zip(&read.devices) {
            if let Some(gpu) = gpu {
                merge_gpu(highest.get_or_insert(*gpu), gpu);
            }
        }
        let mut reading = read.reading.clone();
        if let Some(Ok(total)) = released_total {
            reading.total_bytes = Some(total);
        }
        self.peak.record(&reading, Some(read.method.host()), offset);
    }

    /// Counts an attempted pass whose acquisition or publication did not make the cutoff.
    /// The scheduled slot remains missing when the window closes.
    pub(crate) fn omit_attempt(&mut self) {
        increment(&mut self.quality.attempted_reads, 1);
    }

    /// Marks a resumed window whose earlier measurements were lost with the recorder.
    pub(crate) fn recorder_gap(&mut self) {
        for pool in &mut self.quality.pools {
            note_gap(pool, ReadGapReason::RecorderGap);
        }
    }

    /// Closes through the final partial slot. Only a window starting at launch uses the
    /// device bounds, which are sampled observations, not continuous high-water counters.
    pub(crate) fn finish(mut self, end: Duration) -> (MemoryPeak, Vec<StartupBound>) {
        self.skip_to(end);
        let end = millis(end);
        let mut count = 0;
        for pool in &mut self.quality.pools {
            if pool.quantity() == MemoryQuantity::Total {
                count = pool.usable_reads.unwrap_or_default();
            }
            if pool.last_usable_offset_ms.is_some() && pool.first_released_offset_ms.is_none() {
                update_gap(pool, end);
            }
            if let Some(last) = &mut pool.last_missed_end_offset_ms {
                *last = (*last).min(end);
            }
        }
        let mut peak = self.peak.peak(self.interval).unwrap_or_else(|| MemoryPeak {
            interval_ms: u32::try_from(self.interval.as_millis()).unwrap_or(u32::MAX),
            ..Default::default()
        });
        if self.peak.highest == MemoryReading::default() {
            peak.highest = None;
        }
        if let Some(devices) = self.devices.into_iter().collect::<Option<Vec<_>>>()
            && !devices.is_empty()
        {
            peak.highest.get_or_insert_default().gpus = devices;
        }
        peak.reading_count = count;
        peak.read_quality = Some(self.quality);
        self.bounds.retain(|bound| bound.upper_bytes.is_some());
        (peak, self.bounds)
    }

    fn skip_to(&mut self, end: Duration) {
        self.miss_until(end, StartupGapReason::SchedulerSkipped);
    }

    fn miss_until(&mut self, end: Duration, reason: StartupGapReason) {
        if end <= self.next {
            return;
        }
        let slots = (end - self.next)
            .as_nanos()
            .div_ceil(self.interval.as_nanos());
        let count = u32::try_from(slots).unwrap_or(u32::MAX);
        for pool in &mut self.quality.pools {
            missed(pool, self.next, end, count);
            if let Some(gaps) = &mut self.startup {
                gaps.record(
                    pool.quantity(),
                    StartupReadSource::Unspecified,
                    pool.gpu_index,
                    self.next..end,
                    count,
                    reason,
                );
            }
            note_gap(pool, ReadGapReason::MissedOrLate);
        }
        for bound in &mut self.bounds {
            increment(&mut bound.missed_sample_slots, count);
        }
        self.next = end;
    }
}

fn pool(quantity: MemoryQuantity, gpu_index: Option<u32>) -> PoolReadQuality {
    PoolReadQuality {
        quantity: quantity.into(),
        gpu_index,
        usable_reads: Some(0),
        missed_slots: Some(0),
        late_reads: Some(0),
        ..Default::default()
    }
}

fn increment(count: &mut Option<u32>, amount: u32) {
    *count = Some(count.unwrap_or_default().saturating_add(amount));
}

fn missed(pool: &mut PoolReadQuality, start: Duration, end: Duration, count: u32) {
    increment(&mut pool.missed_slots, count);
    pool.first_missed_offset_ms.get_or_insert(millis(start));
    pool.last_missed_end_offset_ms = Some(millis(end));
}

fn update_gap(pool: &mut PoolReadQuality, offset: u64) {
    let gap = offset.saturating_sub(pool.last_usable_offset_ms.unwrap_or_default());
    pool.longest_gap_ms = pool.longest_gap_ms.max(Some(gap));
}

fn note_gap(pool: &mut PoolReadQuality, reason: ReadGapReason) {
    if !pool.gaps().any(|known| known == reason) {
        pool.gaps.push(reason.into());
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn merge_gpu(highest: &mut GpuReading, gpu: &GpuReading) {
    highest.bytes = highest.bytes.max(gpu.bytes);
    highest.others_bytes = highest.others_bytes.max(gpu.others_bytes);
    highest.device_used_bytes = highest.device_used_bytes.max(gpu.device_used_bytes);
}

/// Only a positive lifetime match on this device supplies a value. Missing process bytes
/// invalidate this device, not observations of other devices.
fn attributed_gpu_bytes(
    pass: &ReadingPass<'_>,
    rows: Option<&[&ObservedAcceleratorProcess]>,
    device_id: &str,
) -> Option<u64> {
    if pass.source == AttributionSource::RuntimeReported
        && let ProcessMemory::Available { bytes } = pass.process
    {
        return (pass.gpus.len() == 1).then_some(*bytes);
    }
    if pass.host_scope == HostScope::WithinGpu && pass.source != AttributionSource::Simulated {
        return None;
    }
    let mut matches = rows?
        .iter()
        .filter(|row| row.device_id == device_id && owned(row, pass.identities));
    let first = matches.next()?.used_memory_bytes?;
    matches.try_fold(first, |sum, row| sum.checked_add(row.used_memory_bytes?))
}

/// The processes on one GPU, when the vendor tools listed them all: an Apple footprint and a
/// runtime's own figure come from no listing.
fn gpu_listing(
    pass: &ReadingPass<'_>,
    rows: &[&ObservedAcceleratorProcess],
    device_id: &str,
) -> Option<GpuListing> {
    let listed = matches!(
        &pass.sample.accelerator_processes,
        AcceleratorProcessObservation::Observed(vendors) if !vendors.is_empty()
    );
    if !listed
        || pass.source == AttributionSource::RuntimeReported
        || pass.host_scope == HostScope::WithinGpu
    {
        return None;
    }
    let (own, others) = rows
        .iter()
        .filter(|row| row.device_id == device_id)
        .partition::<Vec<_>, _>(|row| owned(row, pass.identities));
    Some(GpuListing {
        workload: !own.is_empty(),
        others: others
            .into_iter()
            .map(|row: &&ObservedAcceleratorProcess| ProcessLifetime {
                process_id: row.process_id,
                start_token: row.process_start_token,
            })
            .collect(),
    })
}

/// Other processes' bytes cannot establish isolation when any of their rows lacks bytes.
fn others_bytes(
    rows: &[&ObservedAcceleratorProcess],
    device_id: &str,
    identities: &BTreeSet<HostProcessIdentity>,
) -> Option<u64> {
    rows.iter()
        .filter(|row| row.device_id == device_id && !owned(row, identities))
        .try_fold(0_u64, |sum, row| sum.checked_add(row.used_memory_bytes?))
}

/// Whether a row is one of the workload's processes or a descendant of one, such as a vLLM engine
/// child.
fn owned(row: &ObservedAcceleratorProcess, identities: &BTreeSet<HostProcessIdentity>) -> bool {
    std::iter::once(ProcessLifetime {
        process_id: row.process_id,
        start_token: row.process_start_token,
    })
    .chain(row.ancestors.iter().copied())
    .any(|lifetime| {
        identities.iter().any(|identity| {
            identity.process_id == lifetime.process_id
                && identity.process_start_token == lifetime.start_token
        })
    })
}

/// Every vendor's process rows, or `None` when any vendor's rows couldn't be read.
fn process_rows(
    observation: &AcceleratorProcessObservation,
) -> Option<Vec<&ObservedAcceleratorProcess>> {
    let AcceleratorProcessObservation::Observed(vendors) = observation else {
        return None;
    };
    let mut rows = Vec::new();
    for vendor in vendors {
        match &vendor.result {
            AcceleratorVendorProcessResult::Observed(observed) => rows.extend(observed),
            AcceleratorVendorProcessResult::Unavailable(_) => return None,
        }
    }
    Some(rows)
}

#[cfg(test)]
mod tests {
    use dotcore_domain::{
        SiteNodeId,
        hardware_observation::{
            AcceleratorSample, AcceleratorVendorProcessObservation, HostMemorySample,
        },
    };
    use dotcore_proto::dotcore::observation::v1::{AcceleratorVendor, ObservationUnavailable};
    use dotcore_runtime::ProcessMemoryUnavailable;

    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn a_dedicated_gpu_reading_counts_the_engine_and_its_children_apart_from_others() {
        let sample = sample(
            vec![
                row(41, 700, &[], Some(10 * GIB)),
                // A vLLM engine child of the launched process.
                row(57, 3, &[(41, 700)], Some(6 * GIB)),
                row(99, 1, &[], Some(2 * GIB)),
            ],
            Some(20 * GIB),
            false,
        );
        let gpus = [gpu(false)];
        let host = HostMemory::ControlGroup { bytes: 3 * GIB };

        assert_eq!(
            memory_reading(&pass(
                AttributionSource::ProcessObservations,
                &gpus,
                &sample,
                &host
            )),
            MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 16 * GIB,
                    others_bytes: Some(2 * GIB),
                    device_used_bytes: Some(20 * GIB),
                }],
                host_bytes: Some(3 * GIB),
                total_bytes: Some(19 * GIB),
                host_used_increase_bytes: None,
                // 40 GiB used on the host less the workload's own 3 GiB.
                others_host_bytes: Some(37 * GIB),
            }
        );
        assert_eq!(
            host_memory_method(HostScope::Separate, &host),
            Some(HostMemoryMethod::CgroupChargedLessPageCache)
        );
    }

    #[test]
    fn a_unified_gpu_reading_takes_the_engine_from_the_host_pool() {
        let sample = sample(vec![row(41, 700, &[], Some(30 * GIB))], None, true);
        let gpus = [gpu(true)];
        let host = HostMemory::Estimate { bytes: 4 * GIB };

        assert_eq!(
            memory_reading(&pass(
                AttributionSource::ProcessObservations,
                &gpus,
                &sample,
                &host
            )),
            MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 30 * GIB,
                    others_bytes: Some(0),
                    device_used_bytes: None,
                }],
                host_bytes: Some(4 * GIB),
                total_bytes: Some(34 * GIB),
                // 40 GiB used now, 6 GiB before the start.
                host_used_increase_bytes: Some(34 * GIB),
                others_host_bytes: Some(6 * GIB),
            }
        );
        assert_eq!(
            host_memory_method(HostScope::Separate, &host),
            Some(HostMemoryMethod::Estimate)
        );
    }

    #[test]
    fn an_apple_footprint_is_the_whole_total_and_host_memory_does_not_apply() {
        let sample = MemorySample {
            host: None,
            accelerators: Vec::new(),
            accelerator_processes: AcceleratorProcessObservation::Unavailable(
                ObservationUnavailable::default(),
            ),
        };
        let gpus = [gpu(true)];
        let host = HostMemory::NotMeasured;
        let reading = memory_reading(&ReadingPass {
            process: &ProcessMemory::Available { bytes: 12 * GIB },
            host_scope: HostScope::WithinGpu,
            ..pass(AttributionSource::RuntimeReported, &gpus, &sample, &host)
        });

        assert_eq!(
            reading,
            MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 12 * GIB,
                    others_bytes: None,
                    device_used_bytes: None,
                }],
                host_bytes: None,
                total_bytes: Some(12 * GIB),
                host_used_increase_bytes: None,
                others_host_bytes: None,
            }
        );
        assert_eq!(
            host_memory_method(HostScope::WithinGpu, &host),
            Some(HostMemoryMethod::NotApplicable)
        );
    }

    #[test]
    fn unreadable_parts_stay_absent_and_leave_no_total() {
        let host = HostMemory::Unavailable(ProcessMemoryUnavailable::NotRunning);
        let unreadable_rows = MemorySample {
            accelerator_processes: AcceleratorProcessObservation::Unavailable(
                ObservationUnavailable::default(),
            ),
            ..sample(Vec::new(), Some(20 * GIB), false)
        };
        let row_without_bytes = sample(vec![row(41, 700, &[], None)], Some(20 * GIB), false);
        let no_row = sample(vec![row(99, 1, &[], Some(2 * GIB))], Some(20 * GIB), false);
        let gpus = [gpu(false)];

        let readings = [&unreadable_rows, &row_without_bytes, &no_row].map(|sample| {
            memory_reading(&pass(
                AttributionSource::ProcessObservations,
                &gpus,
                sample,
                &host,
            ))
        });

        assert_eq!(readings, [(); 3].map(|()| MemoryReading::default()));
        assert_eq!(host_memory_method(HostScope::Separate, &host), None);
        assert_eq!(
            host_memory_method(HostScope::Separate, &HostMemory::NotMeasured),
            Some(HostMemoryMethod::Unavailable)
        );
    }

    #[test]
    fn an_unread_unified_host_charge_keeps_gpu_bytes_but_has_no_total() {
        let sample = sample(vec![row(41, 700, &[], Some(30 * GIB))], None, true);
        let gpus = [gpu(true)];
        let host = HostMemory::Unavailable(ProcessMemoryUnavailable::NotRunning);

        assert_eq!(
            memory_reading(&ReadingPass {
                host_used_before_start: None,
                ..pass(
                    AttributionSource::ProcessObservations,
                    &gpus,
                    &sample,
                    &host
                )
            }),
            MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 30 * GIB,
                    others_bytes: Some(0),
                    device_used_bytes: None,
                }],
                ..MemoryReading::default()
            }
        );
    }

    #[test]
    fn a_charge_bound_starts_after_open_and_needs_a_final_read_after_ready() {
        let us = Duration::from_micros;
        let bound = |opened, closing| charge_bound(us(opened), us(closing), us(8_500), 120);
        let charge = bound(1201, 9400).unwrap();
        assert_eq!(charge.quantity(), MemoryQuantity::Host);
        assert_eq!(charge.scope(), StartupBoundScope::WorkloadHost);
        assert_eq!(charge.method(), StartupBoundMethod::CgroupChargeHighWater);
        assert_eq!(charge.upper_bytes, Some(120));
        assert_eq!(charge.missed_sample_slots, None);
        assert_eq!(
            charge.span,
            Some(LaunchTimeSpan {
                start_since_launch_ms: Some(2),
                end_since_launch_ms: Some(9),
            })
        );
        assert_eq!(bound(1201, 8499), None);
        assert_eq!(bound(1201, 8501), None);
        assert_eq!(bound(8500, 9500), None);
        assert_eq!(bound(8001, 9500), None);
    }

    #[tokio::test]
    async fn a_local_charge_scope_requires_the_exact_expected_root() {
        let expected = identities().first().unwrap();
        let mut observation = ProcessMemoryObservation {
            observed_at: std::time::UNIX_EPOCH,
            memory: ProcessMemory::NotReported,
            host: HostMemory::ControlGroup { bytes: 50 },
            process: Some(expected.clone()),
        };
        let clock = Arc::new(dotcore_domain::clock::VirtualClock::starting_at(
            std::time::UNIX_EPOCH,
        ));
        assert!(
            StartupCharge::read(&observation, expected, clock)
                .await
                .is_none()
        );
        observation.host = HostMemory::LocalControlGroup {
            bytes: 50,
            container_id: "abc".into(),
        };
        assert_eq!(charge_container(&observation, expected), Some("abc"));
        assert_eq!(
            host_memory_method(HostScope::Separate, &observation.host),
            Some(HostMemoryMethod::CgroupChargedLessPageCache)
        );
        observation.process.as_mut().unwrap().process_start_token += 1;
        assert_eq!(charge_container(&observation, expected), None);
        observation.process = None;
        assert_eq!(charge_container(&observation, expected), None);
    }

    #[test]
    fn a_missing_identity_supplies_only_a_sampled_device_counter() {
        let gpus = [gpu(false)];
        let ms = Duration::from_millis;
        let mut peak = ScheduledPeak::new(&gpus, HostScope::Separate, false, ms(0), ms(25));
        let hardware = sample(Vec::new(), Some(90), false);
        let pass = pass(
            AttributionSource::ProcessObservations,
            &gpus,
            &hardware,
            &HostMemory::NotMeasured,
        );
        let read = Acquisition::capture(&pass, Err(ReadGapReason::IdentityPending), None, ms(25));
        peak.add(ms(0), ms(4), Some(ms(2)), &read);
        let (peak, bounds) = peak.finish(ms(24));
        assert_eq!(peak.highest, None);
        assert_eq!(peak.reading_count, 0);
        let quality = peak.read_quality.unwrap();
        assert_eq!(quality.attempted_reads, Some(1));
        for pool in quality.pools {
            assert_eq!(pool.usable_reads, Some(0));
            assert_eq!(pool.first_usable_offset_ms, None);
            assert_eq!(pool.longest_gap_ms, None);
            assert_eq!(pool.last_missed_end_offset_ms, Some(24));
            assert_eq!(
                pool.gaps().collect::<Vec<_>>(),
                [ReadGapReason::IdentityPending]
            );
        }
        assert_eq!(bounds[0].upper_bytes, Some(90));
        assert_eq!(bounds[0].missed_sample_slots, Some(0));
    }

    #[test]
    fn interrupted_ordinary_pass_does_not_admit_a_conflicting_device_counter() {
        let gpus = [gpu(false)];
        let hardware = sample(vec![row(41, 700, &[], Some(20))], Some(19), false);
        let pass = pass(
            AttributionSource::ProcessObservations,
            &gpus,
            &hardware,
            &HostMemory::NotMeasured,
        );
        let ms = Duration::from_millis;
        let read = Acquisition::capture(&pass, Err(ReadGapReason::OwnershipLost), None, ms(25));
        let mut peak = ScheduledPeak::new(&gpus, HostScope::Separate, false, ms(0), ms(25));
        peak.add(ms(0), ms(2), Some(ms(1)), &read);
        let (peak, bounds) = peak.finish(ms(25));
        assert_eq!(peak.highest, None);
        assert!(bounds.is_empty());
    }

    #[test]
    fn hardware_overlap_compares_each_pass_not_only_the_largest_pair() {
        let ms = Duration::from_millis;
        for unified in [true, false] {
            let gpus = [gpu(unified)];
            let host = HostMemory::ControlGroup { bytes: 5 };
            let mut peak = ScheduledPeak::new(&gpus, HostScope::Separate, true, ms(0), ms(25));
            for (slot, used) in [(0, 100), (25, 19)] {
                let hardware = sample(vec![row(41, 700, &[], Some(20))], Some(used), unified);
                let pass = ReadingPass {
                    host_used_before_start: Some(40 * GIB - used),
                    ..pass(
                        AttributionSource::ProcessObservations,
                        &gpus,
                        &hardware,
                        &host,
                    )
                };
                let read = Acquisition::capture(&pass, Ok(()), Some(ms(1)), ms(2));
                peak.add(ms(slot), ms(slot + 3), Some(ms(slot + 1)), &read);
            }
            let (peak, bounds) = peak.finish(ms(51));
            assert_eq!(peak.highest.unwrap().total_bytes, Some(25));
            assert_eq!(bounds[0].upper_bytes, Some(100));
            assert_eq!(bounds[0].missed_sample_slots, Some(1));
            let samples = bounds[0].samples.unwrap();
            assert_eq!(samples.usable_reads, Some(2));
            assert_eq!(samples.overlap_reads, Some(2));
            assert_eq!(samples.below_attributed_reads, Some(1));
            assert_eq!(samples.peak_offset_ms, Some(1));
        }
    }

    #[test]
    fn a_footprint_needs_only_its_own_verified_process_and_no_hardware_skew() {
        let gpus = [gpu(true)];
        let ms = Duration::from_millis;
        let mut peak = ScheduledPeak::new(&gpus, HostScope::WithinGpu, true, ms(0), ms(25));
        let hardware = sample(vec![row(41, 700, &[], Some(1000))], None, true);
        let pass = ReadingPass {
            process: &ProcessMemory::Available { bytes: 17 },
            host_scope: HostScope::WithinGpu,
            ..pass(
                AttributionSource::RuntimeReported,
                &gpus,
                &hardware,
                &HostMemory::NotMeasured,
            )
        };
        let read = Acquisition::capture(&pass, Ok(()), None, ms(25));
        peak.add(ms(0), ms(1), None, &read);
        let lost = Acquisition::capture(&pass, Err(ReadGapReason::OwnershipLost), None, ms(25));
        assert_eq!(lost.reading, MemoryReading::default());
        peak.add(ms(25), ms(26), None, &lost);
        let (peak, bounds) = peak.finish(ms(27));
        assert!(bounds.is_empty());
        assert_eq!(peak.highest.unwrap().total_bytes, Some(17));
        let quality = peak.read_quality.unwrap();
        assert_eq!(quality.max_synchronized_skew_ms, None);
        let [total] = quality.pools.as_slice() else {
            panic!()
        };
        assert_eq!(total.quantity(), MemoryQuantity::Total);
        assert_eq!(
            total.method.unwrap().gpu_scope(),
            AttributedScope::ProcessTree
        );
        assert_eq!(total.usable_reads, Some(1));
        assert_eq!(total.last_missed_end_offset_ms, Some(27));
        assert_eq!(
            total.gaps().collect::<Vec<_>>(),
            [ReadGapReason::OwnershipLost]
        );
    }

    #[test]
    fn completed_snapshots_distinguish_rejected_device_counters_from_unread_slots() {
        let ms = Duration::from_millis;
        let gpus = [gpu(false)];
        let host = HostMemory::ControlGroup { bytes: 5 };
        let mut peak = ScheduledPeak::new(&gpus, HostScope::Separate, true, ms(0), ms(20));
        peak.track_startup();
        // A low counter is measured disagreement; only a value beyond capacity is invalid.
        for (slot, counter) in [
            (0, Some(19)),
            (20, None),
            (40, Some(33 * GIB)),
            (80, Some(90)),
        ] {
            let hardware = sample(vec![row(41, 700, &[], Some(20))], counter, false);
            let pass = pass(
                AttributionSource::ProcessObservations,
                &gpus,
                &hardware,
                &host,
            );
            let read = Acquisition::capture(&pass, Ok(()), Some(ms(1)), ms(2));
            peak.add(ms(slot), ms(slot + 2), Some(ms(slot + 1)), &read);
        }
        let mut diagnostics = StartupDiagnostics::default();
        let (peak, bounds) = peak.finish_startup(ms(90), &mut diagnostics);
        assert_eq!(peak.reading_count, 4);
        assert_eq!(bounds[0].missed_sample_slots, Some(3));
        assert_eq!(bounds[0].upper_bytes, Some(90));
        let samples = bounds[0].samples.unwrap();
        assert_eq!(samples.usable_reads, Some(2));
        assert_eq!(samples.overlap_reads, Some(2));
        assert_eq!(samples.below_attributed_reads, Some(1));
        let device = diagnostics
            .gaps
            .iter()
            .find(|gap| gap.source() == StartupReadSource::DeviceUsed)
            .unwrap();
        assert_eq!(device.gpu_index, Some(0));
        assert_eq!(device.quantity(), MemoryQuantity::Unspecified);
        let [gap] = device.spans.as_slice() else {
            panic!("one rejected run")
        };
        assert_eq!(
            (gap.reason(), gap.slots),
            (StartupGapReason::BytesUnavailable, 2)
        );
        let span = gap.span.unwrap();
        assert_eq!(
            (span.start_since_launch_ms, span.end_since_launch_ms),
            (Some(20), Some(60))
        );
    }

    #[test]
    fn startup_distinguishes_missing_rows_bytes_skips_and_an_interrupted_slot() {
        use dotcore_proto::dotcore::telemetry::record::v1::{StartupDiagnostics, StartupGapReason};

        let ms = Duration::from_millis;
        let gpus = [gpu(false)];
        let mut peak = ScheduledPeak::new(&gpus, HostScope::Separate, false, ms(0), ms(25));
        peak.track_startup();
        let host = HostMemory::ControlGroup { bytes: 5 };
        for (slot, rows) in [
            (0, vec![]),
            (25, vec![row(41, 700, &[], None)]),
            (75, vec![]),
        ] {
            let mut hardware = sample(rows, Some(80), false);
            if slot == 75 {
                hardware.accelerator_processes =
                    AcceleratorProcessObservation::Unavailable(Default::default());
            }
            let pass = pass(
                AttributionSource::ProcessObservations,
                &gpus,
                &hardware,
                &host,
            );
            let read = Acquisition::capture(&pass, Ok(()), Some(ms(1)), ms(2));
            peak.add(ms(slot), ms(slot + 2), Some(ms(slot + 1)), &read);
        }
        peak.omit_startup(ms(100), StartupGapReason::Cutoff);
        let mut diagnostics = StartupDiagnostics::default();
        let (peak, bounds) = peak.finish_startup(ms(103), &mut diagnostics);
        assert_eq!(peak.read_quality.unwrap().attempted_reads, Some(4));
        assert_eq!(bounds[0].missed_sample_slots, Some(2));
        for quantity in [MemoryQuantity::Gpu, MemoryQuantity::Total] {
            let gaps = diagnostics
                .gaps
                .iter()
                .find(|g| g.quantity() == quantity)
                .unwrap();
            assert_eq!(gaps.overflow_spans, Some(0));
            assert_eq!(
                gaps.spans
                    .iter()
                    .map(|g| (g.reason(), g.span.unwrap().end_since_launch_ms))
                    .collect::<Vec<_>>(),
                [
                    (StartupGapReason::ProcessRowAbsent, Some(25)),
                    (StartupGapReason::BytesUnavailable, Some(50)),
                    (StartupGapReason::SchedulerSkipped, Some(75)),
                    (StartupGapReason::ListingUnavailable, Some(100)),
                    (StartupGapReason::Cutoff, Some(103)),
                ]
            );
        }
    }

    #[test]
    fn skipped_late_and_partial_passes_keep_independent_quality_and_bounds() {
        let gpus = [gpu(false)];
        let ms = Duration::from_millis;
        let mut peak = ScheduledPeak::new(&gpus, HostScope::Separate, false, ms(0), ms(25));
        let host = HostMemory::ControlGroup { bytes: 5 };
        let hardware = sample(vec![row(41, 700, &[], Some(20))], Some(80), false);
        let pass = pass(
            AttributionSource::ProcessObservations,
            &gpus,
            &hardware,
            &host,
        );
        let read = |scope, skew| Acquisition::capture(&pass, scope, Some(skew), ms(2));
        peak.add(
            ms(0),
            ms(3),
            Some(ms(2)),
            &read(Err(ReadGapReason::PreCreate), ms(1)),
        );
        peak.add(ms(25), ms(30), Some(ms(26)), &read(Ok(()), ms(3)));
        peak.add(
            ms(50),
            ms(78),
            Some(ms(74)),
            &read(Ok(()), Duration::from_micros(1100)),
        );
        peak.add(ms(100), ms(102), Some(ms(101)), &read(Ok(()), ms(1)));
        let (peak, bounds) = peak.finish(ms(130));
        let quality = peak.read_quality.unwrap();
        assert_eq!(quality.attempted_reads, Some(4));
        assert_eq!(quality.max_synchronized_skew_ms, Some(2));
        let [gpu, host, total] = quality.pools.as_slice() else {
            panic!()
        };
        assert_eq!(gpu.usable_reads, Some(3));
        assert_eq!(host.usable_reads, Some(3));
        assert_eq!(gpu.missed_slots, Some(4));
        assert_eq!(total.usable_reads, Some(2));
        assert_eq!(total.missed_slots, Some(5));
        assert_eq!(total.late_reads, Some(1));
        assert_eq!(total.first_usable_offset_ms, Some(78));
        assert_eq!(total.last_usable_offset_ms, Some(102));
        assert_eq!(total.longest_gap_ms, Some(78));
        assert_eq!(total.first_missed_offset_ms, Some(0));
        assert_eq!(total.last_missed_end_offset_ms, Some(130));
        assert!(total.gaps().any(|g| g == ReadGapReason::Skew));
        assert!(total.gaps().any(|g| g == ReadGapReason::PreCreate));
        assert_eq!(peak.reading_count, 2);
        assert_eq!(peak.highest.unwrap().total_bytes, Some(25));
        assert_eq!(bounds.len(), 1);
        assert_eq!(bounds[0].method(), StartupBoundMethod::SampledDeviceUsed);
        assert_eq!(bounds[0].upper_bytes, Some(80));
        assert_eq!(bounds[0].missed_sample_slots, Some(2));
        assert_eq!(
            bounds[0].span.as_ref().unwrap().start_since_launch_ms,
            Some(2)
        );
    }

    #[test]
    fn partial_device_rows_never_supply_zero_or_a_synchronized_sum() {
        let gpus = [
            gpu(false),
            ReadingGpu {
                device_id: "GPU-b".into(),
                unified: false,
            },
        ];
        let host = HostMemory::ControlGroup { bytes: 10 };
        let ms = Duration::from_millis;
        let mut peak = ScheduledPeak::new(&gpus, HostScope::Separate, false, ms(0), ms(25));
        for (index, bytes) in [55, 73].into_iter().enumerate() {
            let mut process = row(41, 700, &[], Some(bytes));
            process.device_id.clone_from(&gpus[index].device_id);
            let sample = sample(vec![process], None, false);
            let pass = pass(
                AttributionSource::ProcessObservations,
                &gpus,
                &sample,
                &host,
            );
            let read = Acquisition::capture(&pass, Ok(()), Some(ms(0)), ms(25));
            assert_eq!(read.reading.total_bytes, None);
            assert!(read.reading.gpus.is_empty());
            let slot = ms(index as u64 * 25);
            peak.add(slot, slot + ms(1), None, &read);
        }
        let (peak, _) = peak.finish(ms(50));
        let highest = peak.highest.unwrap();
        assert_eq!(
            highest.gpus.iter().map(|g| g.bytes).collect::<Vec<_>>(),
            [55, 73]
        );
        assert_eq!(highest.total_bytes, None);
        assert_eq!(peak.reading_count, 0);
        assert_eq!(
            peak.read_quality
                .unwrap()
                .pools
                .iter()
                .map(|q| q.usable_reads)
                .collect::<Vec<_>>(),
            [Some(1), Some(1), Some(2), Some(0)]
        );
    }

    #[test]
    fn a_mixed_host_method_does_not_poison_independent_device_provenance() {
        let gpus = [gpu(true)];
        let ms = Duration::from_millis;
        let mut peak = ScheduledPeak::new(&gpus, HostScope::Separate, true, ms(5), ms(25));
        let hardware = sample(vec![row(41, 700, &[], Some(20))], Some(90), true);
        for (slot, host) in [
            (5, HostMemory::ControlGroup { bytes: 10 }),
            (30, HostMemory::Estimate { bytes: 5 }),
        ] {
            let pass = pass(
                AttributionSource::ProcessObservations,
                &gpus,
                &hardware,
                &host,
            );
            let read = Acquisition::capture(&pass, Ok(()), Some(ms(0)), ms(25));
            peak.add(ms(slot), ms(slot + 1), None, &read);
        }
        let (peak, bounds) = peak.finish(ms(55));
        assert!(bounds.is_empty());
        let quality = peak.read_quality.unwrap();
        let [gpu, host, total, increase] = quality.pools.as_slice() else {
            panic!()
        };
        assert_eq!(
            gpu.method.unwrap().gpu_source(),
            GpuMemorySource::ProcessObservations
        );
        assert_eq!(gpu.missed_slots, Some(0));
        assert_eq!(increase.usable_reads, Some(2));
        assert!(host.method.is_none());
        assert!(total.method.is_none());
        assert!(total.gaps().any(|g| g == ReadGapReason::MethodChanged));
    }

    fn pass<'a>(
        source: AttributionSource,
        gpus: &'a [ReadingGpu],
        sample: &'a MemorySample,
        host: &'a HostMemory,
    ) -> ReadingPass<'a> {
        ReadingPass {
            source,
            gpus,
            identities: identities(),
            sample,
            process: &ProcessMemory::NotReported,
            host,
            host_scope: HostScope::Separate,
            host_used_before_start: Some(6 * GIB),
        }
    }

    fn identities() -> &'static BTreeSet<HostProcessIdentity> {
        static IDENTITIES: std::sync::LazyLock<BTreeSet<HostProcessIdentity>> =
            std::sync::LazyLock::new(|| {
                BTreeSet::from([HostProcessIdentity {
                    managed_node_id: SiteNodeId::for_test("node-a"),
                    process_id: 41,
                    process_start_token: 700,
                }])
            });
        &IDENTITIES
    }

    fn gpu(unified: bool) -> ReadingGpu {
        ReadingGpu {
            device_id: "GPU-a".to_owned(),
            unified,
        }
    }

    /// A sample with 40 of 64 GiB used on the host.
    fn sample(
        rows: Vec<ObservedAcceleratorProcess>,
        device_used: Option<u64>,
        unified: bool,
    ) -> MemorySample {
        MemorySample {
            host: Some(HostMemorySample {
                total_bytes: 64 * GIB,
                available_bytes: 24 * GIB,
                cached_bytes: None,
            }),
            accelerators: vec![AcceleratorSample {
                memory_total_bytes: (!unified).then_some(32 * GIB),
                memory_used_bytes: device_used,
                ..AcceleratorSample::new("GPU-a".to_owned())
            }],
            accelerator_processes: AcceleratorProcessObservation::Observed(vec![
                AcceleratorVendorProcessObservation {
                    vendor: AcceleratorVendor::Nvidia,
                    result: AcceleratorVendorProcessResult::Observed(rows),
                },
            ]),
        }
    }

    fn row(
        process_id: u32,
        start_token: u64,
        ancestors: &[(u32, u64)],
        bytes: Option<u64>,
    ) -> ObservedAcceleratorProcess {
        ObservedAcceleratorProcess {
            device_id: "GPU-a".to_owned(),
            process_id,
            process_start_token: start_token,
            ancestors: ancestors
                .iter()
                .map(|&(process_id, start_token)| ProcessLifetime {
                    process_id,
                    start_token,
                })
                .collect(),
            used_memory_bytes: bytes,
        }
    }
}
