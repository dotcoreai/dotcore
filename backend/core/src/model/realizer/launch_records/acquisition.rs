//! Bounded physical memory reads for ordinary launches.
//!
//! Independent readers keep their permits through physical completion. A pass combines
//! only observations of one lifetime with a known upper bound on acquisition skew.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use dotcore_domain::{
    hardware_observation::{AcceleratorProcessObservation, MemorySample},
    host_process::HostProcessIdentity,
    real_time,
};
use dotcore_proto::dotcore::telemetry::record::v1::{
    LaunchTimeSpan, MemoryArchitecture, MemoryMethod, MemoryQuantity, ReadGapReason, Startup,
    StartupEvidence, StartupGapReason, StartupReadSource,
};
use dotcore_runtime::{HostMemory, ProcessMemory, ProcessMemoryObservation, WorkloadId};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    time::Instant,
};

use super::{
    HostScope, LaunchPlan, LaunchShared, Origin, READ_TIMEOUT, RecordedLaunch, RecordingContext,
    ScheduledPeak, StartupCharge,
};
use crate::hardware::{
    StartupTrace,
    attribution::AttributionSource,
    memory_reading::{Acquisition, ReadingGpu, ReadingPass},
    physical_skew,
};

/// The span includes attribution. A pass overtaken by an engine transition never moves into
/// the next window, even if the same workload name is reused.
pub(super) struct Capture {
    pub(super) started: Instant,
    pub(super) completed: Instant,
    pub(super) interrupted: bool,

    /// Whether the runtime named the engine's own process during the pass.
    pub(super) attributed: bool,

    /// Whether the runtime had been asked to stop the engine before the pass started.
    pub(super) stopping: bool,

    /// The GPUs this pass proved the engine gone from, filled in once it is known what earlier
    /// passes found there; empty until then.
    pub(super) absent: Vec<bool>,
    pub(super) hardware: Option<Instant>,
    pub(super) cutoff: Option<Instant>,
    pub(super) hardware_timing: Option<Timing>,
    pub(super) runtime_timing: Timing,
    pub(super) read: Acquisition,
    pub(super) charge: Option<StartupCharge>,
}

impl Capture {
    pub(super) fn add(&self, peak: &mut ScheduledPeak, origin: Instant, interval: Duration) {
        self.add_released(peak, origin, interval, None);
    }

    /// Adds the pass, counting the GPUs marked in `released` as given back by the engine.
    pub(super) fn add_released(
        &self,
        peak: &mut ScheduledPeak,
        origin: Instant,
        interval: Duration,
        released: Option<&[bool]>,
    ) {
        let elapsed = self.started - origin;
        let remainder = elapsed.as_nanos() % interval.as_nanos();
        let slot =
            elapsed - Duration::from_nanos(u64::try_from(remainder).expect("sampling interval"));
        let completed = self.completed - origin;
        let hardware = self.hardware.map(|at| at - origin);
        match released {
            Some(released) => peak.add_released(slot, completed, hardware, &self.read, released),
            None => peak.add(slot, completed, hardware, &self.read),
        }
    }
}

impl RecordedLaunch {
    /// The pre-start mark is the opening edge, not a workload observation. Unknown time before
    /// rediscovery cannot supply a start peak or a launch-relative span.
    pub(super) fn seal_startup(
        &mut self,
        plan: &LaunchPlan,
        end: Instant,
        ready: Option<&Capture>,
        startup: &mut Startup,
    ) {
        let ready = ready.filter(|capture| !capture.interrupted && capture.started >= end);
        if let Some(capture) = ready
            && (capture.read.reading.host_bytes.is_some() || !capture.read.reading.gpus.is_empty())
        {
            startup.ready = Some(capture.read.reading.clone());
            startup.ready_memory_method = Some(capture.read.method);
        }
        let Origin::Started { instant, .. } = plan.origin else {
            return;
        };
        let elapsed = end - instant;
        startup.duration_ms = millis(elapsed);
        let mut window = self.window.take().expect("known start");
        let opening = window.opening.take();
        let (peak, mut bounds, diagnostics) = window.finish(elapsed);
        startup.start_peak = Some(peak);
        bounds.retain(|bound| {
            bound
                .gpu_index
                .and_then(|i| plan.facts.machine.gpus.get(i as usize))
                .is_some_and(|gpu| gpu.memory_architecture() == MemoryArchitecture::Dedicated)
        });
        if let Some(capture) = ready {
            startup.ready_acquisition = Some(LaunchTimeSpan {
                start_since_launch_ms: Some(millis(capture.started - instant)),
                end_since_launch_ms: Some(
                    u64::try_from((capture.completed - instant).as_nanos().div_ceil(1_000_000))
                        .unwrap_or(u64::MAX),
                ),
            });
            if let (Some(opening), Some(closing)) = (opening, capture.charge.as_ref())
                && let Some(bound) = closing.bound_since(&opening, instant, end)
            {
                bounds.push(bound);
            }
        }
        startup.evidence = Some(StartupEvidence {
            bounds,
            diagnostics: Some(diagnostics),
            ..Default::default()
        });
    }
}

/// A single method must agree with the usable quantities, including a distinct Ready pass.
pub(super) fn method(startup: &Startup) -> Option<MemoryMethod> {
    let mut result = startup.ready_memory_method;
    if let Some(quality) = startup
        .start_peak
        .as_ref()
        .and_then(|peak| peak.read_quality.as_ref())
    {
        for pool in &quality.pools {
            if pool.usable_reads.unwrap_or_default() == 0 {
                continue;
            }
            let observed = pool.method?;
            let method = result.get_or_insert_default();
            if pool.quantity() != MemoryQuantity::Gpu {
                if method.host != 0 && method.host != observed.host {
                    return None;
                }
                method.host = observed.host;
            }
            if pool.quantity() != MemoryQuantity::Host {
                if method.gpu_source != 0
                    && (method.gpu_source != observed.gpu_source
                        || method.gpu_scope != observed.gpu_scope)
                {
                    return None;
                }
                method.gpu_scope = observed.gpu_scope;
                method.gpu_source = observed.gpu_source;
            }
        }
    }
    result
}

/// Reader permits belong to the node, not a launch. Timeout drops only the reply;
/// the physical task owns its permit until the underlying operation returns.
pub(super) struct Readers {
    pub(super) hardware: Arc<Semaphore>,
    runtime: Arc<Semaphore>,
    charge: Arc<Semaphore>,
}

impl Readers {
    pub(super) fn new() -> Self {
        Self {
            hardware: Arc::new(Semaphore::new(1)),
            runtime: Arc::new(Semaphore::new(1)),
            charge: Arc::new(Semaphore::new(1)),
        }
    }
}

pub(super) struct Profile {
    pub(super) target: String,
    pub(super) source: AttributionSource,
    pub(super) gpus: Vec<ReadingGpu>,
    pub(super) host_scope: HostScope,
}

impl Profile {
    pub(super) fn hardware(&self) -> bool {
        self.host_scope != HostScope::WithinGpu || self.source != AttributionSource::RuntimeReported
    }

    pub(super) fn peak(&self, interval: Duration) -> ScheduledPeak {
        ScheduledPeak::new(&self.gpus, self.host_scope, false, Duration::ZERO, interval)
    }
}

pub(super) async fn read(
    context: &RecordingContext,
    plan: &LaunchPlan,
    shared: &LaunchShared,
    startup: bool,
    charge: bool,
) -> Option<Capture> {
    let clock = &context.recording.clock;
    let (started, expected, stopping) = {
        let signals = shared.signals();
        if signals.end.is_some() || (startup && signals.ready.is_some()) {
            return None;
        }
        let started = clock.now();
        let stopping = signals.stop_requested.is_some_and(|at| at < started);
        (started, signals.process.clone(), stopping)
    };
    let profile = &plan.facts.profile;
    let mut pass = Pass::acquire(context, profile, Some(&plan.workload_id), startup, started).await;
    let (cutoff, changed) = {
        let signals = shared.signals();
        let cutoff = signals
            .ready
            .as_ref()
            .filter(|_| startup)
            .map(|ready| ready.instant)
            .or_else(|| signals.end.as_ref().map(|end| end.instant));
        (cutoff, signals.process != expected)
    };
    // A completed host observation still belongs to startup if the independent
    // device read crosses its cutoff. Keep that reader's timing, not its value.
    if startup
        && let Some(end) = cutoff
        && pass.runtime.timing.completed.is_some_and(|at| at < end)
        && let Some(hardware) = &mut pass.hardware
        && hardware.timing.completed.is_some_and(|at| at >= end)
    {
        hardware.value = None;
    }
    let mut capture = pass.capture(profile, expected.as_ref(), cutoff);
    if startup && cutoff.is_some_and(|at| capture.completed < at) && capture.attributed {
        capture.interrupted = false;
    }
    capture.interrupted |= changed;
    capture.stopping = stopping;
    if charge && let Some(root) = expected {
        capture.charge = pass.charge(context, root).await;
    }
    Some(capture)
}

/// One independent pair of physical reads. Only results from this pass may form a total.
pub(super) struct Pass {
    started: Instant,
    hardware: Option<Operation<MemorySample>>,
    runtime: Operation<ProcessMemoryObservation>,
    deadline: Instant,
    limit: Duration,
}

impl Pass {
    pub(super) async fn acquire(
        context: &RecordingContext,
        profile: &Profile,
        workload: Option<&WorkloadId>,
        startup: bool,
        started: Instant,
    ) -> Self {
        let clock = &context.recording.clock;
        let limit = context
            .recording
            .timing
            .startup_reading_interval
            .min(READ_TIMEOUT);
        let deadline = Instant::now() + if startup { limit } else { READ_TIMEOUT };
        let hardware = async {
            if !profile.hardware() {
                return None;
            }
            let memory = Arc::clone(&context.recording.memory);
            let clock = Arc::clone(clock);
            Some(
                operation(
                    &context.readers.hardware,
                    deadline,
                    // Startup with a known workload skips busy slots. Ready and
                    // hourly reads can wait for the reader within the pass deadline.
                    !startup || workload.is_none(),
                    move |permit, start| {
                        tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            let _ = start.send(clock.now());
                            (Some(memory.sample_memory()), clock.now())
                        })
                    },
                )
                .await,
            )
        };
        let runtime = async {
            let (Some(port), Some(workload)) = (&context.runtime, workload) else {
                return Operation::skipped(StartupGapReason::IdentityPending);
            };
            let port = Arc::clone(port);
            let clock = Arc::clone(clock);
            let target = profile.target.clone();
            let id = workload.clone();
            operation(
                &context.readers.runtime,
                deadline,
                !startup,
                move |permit, start| {
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = start.send(clock.now());
                        (port.read(&target, &id).await, clock.now())
                    })
                },
            )
            .await
        };
        let (hardware, runtime) = tokio::join!(hardware, runtime);
        Self {
            started,
            hardware,
            runtime,
            deadline,
            limit,
        }
    }

    pub(super) fn process(&self) -> Option<&HostProcessIdentity> {
        self.runtime.value.as_ref()?.process.as_ref()
    }

    async fn charge(
        self,
        context: &RecordingContext,
        root: HostProcessIdentity,
    ) -> Option<StartupCharge> {
        let observation = self.runtime.value.as_ref()?;
        let HostMemory::LocalControlGroup { container_id, .. } = &observation.host else {
            return None;
        };
        if self.process()? != &root || container_id.is_empty() || Instant::now() >= self.deadline {
            return None;
        }
        let permit = Arc::clone(&context.readers.charge)
            .try_acquire_owned()
            .ok()?;
        let clock = Arc::clone(&context.recording.clock);
        let observation = self.runtime.value?;
        let read = tokio::spawn(async move {
            let _permit = permit;
            StartupCharge::read(&observation, &root, clock).await
        });
        real_time::bound_until(self.deadline, read)
            .await
            .ok()?
            .ok()?
    }

    pub(super) fn capture(
        &self,
        profile: &Profile,
        expected: Option<&HostProcessIdentity>,
        cutoff: Option<Instant>,
    ) -> Capture {
        let hardware = self.hardware.as_ref().and_then(|op| {
            op.value.as_ref()?;
            op.timing.completed
        });
        let runtime = self.runtime.timing.completed;
        let completed = hardware
            .into_iter()
            .chain(runtime)
            .max()
            .unwrap_or(self.started);
        let skew = self.hardware.as_ref().and_then(|op| {
            op.value.as_ref()?;
            physical_skew(
                op.timing.span(self.started)?,
                self.runtime.timing.span(self.started)?,
            )
        });
        let observation = self.runtime.value.as_ref();
        let ownership = match expected {
            None => Err(ReadGapReason::IdentityPending),
            Some(root) if self.process() == Some(root) => Ok(()),
            // A verified root's own lifetime-matched GPU row remains usable when the
            // runtime could not run. A conflicting runtime observation still vetoes it.
            Some(_)
                if observation.is_none()
                    && profile.source == AttributionSource::ProcessObservations =>
            {
                Ok(())
            }
            Some(_) => Err(ReadGapReason::OwnershipLost),
        };
        let identities = expected.cloned().into_iter().collect::<BTreeSet<_>>();
        let unavailable = MemorySample {
            host: None,
            accelerators: Vec::new(),
            accelerator_processes: AcceleratorProcessObservation::Unavailable(Default::default()),
        };
        let sample = self
            .hardware
            .as_ref()
            .and_then(|op| op.value.as_ref())
            .unwrap_or(&unavailable);
        let read = Acquisition::capture(
            &ReadingPass {
                source: profile.source,
                gpus: &profile.gpus,
                identities: &identities,
                sample,
                process: observation.map_or(&ProcessMemory::NotReported, |o| &o.memory),
                host: observation.map_or(&HostMemory::NotMeasured, |o| &o.host),
                host_scope: profile.host_scope,
                host_used_before_start: None,
            },
            ownership,
            skew,
            self.limit,
        );
        Capture {
            started: self.started,
            completed,
            interrupted: cutoff.is_some(),
            attributed: ownership.is_ok() && observation.is_some(),
            stopping: false,
            absent: Vec::new(),
            cutoff,
            hardware,
            hardware_timing: self.hardware.as_ref().map(|op| op.timing),
            runtime_timing: self.runtime.timing,
            read,
            charge: None,
        }
    }
}

struct Operation<T> {
    timing: Timing,
    value: Option<T>,
}

impl<T> Operation<T> {
    fn skipped(reason: StartupGapReason) -> Self {
        Self {
            timing: Timing {
                started: None,
                completed: None,
                reason: Some(reason),
            },
            value: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Timing {
    started: Option<Instant>,
    completed: Option<Instant>,
    reason: Option<StartupGapReason>,
}

impl Timing {
    fn span(&self, origin: Instant) -> Option<std::ops::Range<Duration>> {
        Some((self.started? - origin)..(self.completed? - origin))
    }

    pub(super) fn timed_out(&self) -> bool {
        self.reason == Some(StartupGapReason::Timeout)
    }

    pub(super) fn record(
        &self,
        trace: &mut StartupTrace,
        source: StartupReadSource,
        origin: Instant,
        slot: std::ops::Range<Duration>,
    ) {
        trace.source(
            source,
            None,
            slot,
            self.started.map(|t| t - origin),
            self.completed.map(|t| t - origin),
            self.reason,
        );
    }
}

async fn operation<T>(
    reader: &Arc<Semaphore>,
    deadline: Instant,
    wait: bool,
    spawn: impl FnOnce(
        OwnedSemaphorePermit,
        oneshot::Sender<Instant>,
    ) -> tokio::task::JoinHandle<(Option<T>, Instant)>,
) -> Operation<T> {
    let permit = if wait {
        real_time::bound_until(deadline, Arc::clone(reader).acquire_owned())
            .await
            .ok()
            .and_then(Result::ok)
    } else {
        Arc::clone(reader).try_acquire_owned().ok()
    };
    let Some(permit) = permit else {
        return Operation::skipped(StartupGapReason::ReaderBusy);
    };
    let (start, mut started) = oneshot::channel();
    let result = real_time::bound_until(deadline, spawn(permit, start)).await;
    let (value, completed, reason) = match result {
        Ok(Ok((Some(value), at))) => (Some(value), Some(at), None),
        Ok(Ok((None, at))) => (None, Some(at), Some(StartupGapReason::BytesUnavailable)),
        Ok(Err(_)) => (None, None, Some(StartupGapReason::BytesUnavailable)),
        Err(_) => (None, None, Some(StartupGapReason::Timeout)),
    };
    Operation {
        timing: Timing {
            started: started.try_recv().ok(),
            completed,
            reason,
        },
        value,
    }
}

pub(super) fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}
