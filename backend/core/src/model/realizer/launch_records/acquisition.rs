//! One bounded ordinary memory pass. Only the recorder task waits for these observations.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use dotcore_domain::{
    hardware_observation::{AcceleratorProcessObservation, MemorySample},
    real_time,
};
use dotcore_proto::dotcore::telemetry::record::v1::{
    LaunchTimeSpan, MemoryArchitecture, MemoryMethod, MemoryQuantity, ReadGapReason, Startup,
    StartupEvidence,
};
use dotcore_runtime::{HostMemory, ProcessMemory};
use tokio::time::Instant;

use super::{
    HostScope, LaunchFacts, LaunchPlan, LaunchShared, Origin, READ_TIMEOUT, RecordedLaunch,
    RecordingContext, ScheduledPeak, StartupCharge,
};
use crate::hardware::{
    attribution::AttributionSource,
    memory_reading::{Acquisition, ReadingPass},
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
    hardware: Option<Instant>,
    cutoff: Option<Instant>,
    pub(super) read: Acquisition,
    charge: Option<StartupCharge>,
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

impl LaunchFacts {
    pub(super) fn peak(&self, interval: Duration) -> ScheduledPeak {
        ScheduledPeak::new(&self.gpus, self.host_scope, false, Duration::ZERO, interval)
    }
}

impl RecordedLaunch {
    pub(super) fn sample_startup(
        &mut self,
        origin: Origin,
        mut capture: Capture,
        interval: Duration,
    ) {
        let (Origin::Started { instant, .. }, Some(peak)) = (origin, &mut self.peak) else {
            return;
        };
        if capture.interrupted {
            // A device sample is independent of workload attribution. A runtime read
            // spanning Ready cannot erase a device observation already made before it.
            if let Some(at) = capture
                .hardware
                .filter(|at| capture.cutoff.is_some_and(|end| *at < end))
            {
                capture.read.omit_workload(ReadGapReason::MissedOrLate);
                capture.completed = at;
                capture.add(peak, instant, interval);
            } else {
                peak.omit_attempt();
            }
            return;
        }
        capture.add(peak, instant, interval);
        if self.opening.is_none() {
            self.opening = capture.charge;
        }
    }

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
        let (peak, mut bounds) = self.peak.take().expect("known start").finish(elapsed);
        startup.start_peak = Some(peak);
        bounds.retain(|bound| {
            bound
                .gpu_index
                .and_then(|i| plan.facts.machine.gpus.get(i as usize))
                .is_some_and(|gpu| gpu.memory_architecture() == MemoryArchitecture::Dedicated)
        });
        let opening = self.opening.take();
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
    let deadline = Instant::now() + READ_TIMEOUT;
    let hardware = async {
        if plan.facts.host_scope == HostScope::WithinGpu
            && plan.facts.source == AttributionSource::RuntimeReported
        {
            return None;
        }
        let memory = Arc::clone(&context.recording.memory);
        let clock = Arc::clone(clock);
        real_time::bound_until(
            deadline,
            tokio::task::spawn_blocking(move || (memory.sample_memory(), clock.now())),
        )
        .await
        .ok()?
        .ok()
    };
    let runtime = async {
        let port = context.runtime.as_ref()?;
        let observation = real_time::bound_until(
            deadline,
            port.read(&plan.execution_target_id, &plan.workload_id),
        )
        .await
        .ok()??;
        Some((observation, clock.now()))
    };
    let (sample, runtime) = tokio::join!(hardware, runtime);
    let hardware = sample.as_ref().map(|(_, at)| *at);
    let sample = sample.map_or_else(
        || MemorySample {
            host: None,
            accelerators: Vec::new(),
            accelerator_processes: AcceleratorProcessObservation::Unavailable(Default::default()),
        },
        |(sample, _)| sample,
    );
    let skew = hardware
        .zip(runtime.as_ref())
        .map(|(at, (_, process_at))| at.max(*process_at) - at.min(*process_at));
    let observation = runtime.as_ref().map(|(o, _)| o);
    let charge = if charge && let (Some(root), Some(observation)) = (&expected, observation) {
        real_time::bound_until(
            deadline,
            StartupCharge::read(observation, root, Arc::clone(clock)),
        )
        .await
        .ok()
        .flatten()
    } else {
        None
    };
    let ownership = match expected.as_ref() {
        None => Err(ReadGapReason::IdentityPending),
        Some(root) if observation.and_then(|o| o.process.as_ref()) == Some(root) => Ok(()),
        Some(_) => Err(ReadGapReason::OwnershipLost),
    };
    let attributed = ownership.is_ok();
    let identities = expected.iter().cloned().collect::<BTreeSet<_>>();
    let facts = &plan.facts;
    let read = Acquisition::capture(
        &ReadingPass {
            source: facts.source,
            gpus: &facts.gpus,
            identities: &identities,
            sample: &sample,
            process: observation.map_or(&ProcessMemory::NotReported, |o| &o.memory),
            host: observation.map_or(&HostMemory::NotMeasured, |o| &o.host),
            host_scope: facts.host_scope,
            // Other launches on a serving node can move the same host counter.
            host_used_before_start: None,
        },
        ownership,
        skew,
        context
            .recording
            .timing
            .startup_reading_interval
            .min(READ_TIMEOUT),
    );
    let signals = shared.signals();
    let cutoff = signals
        .ready
        .as_ref()
        .filter(|_| startup)
        .map(|ready| ready.instant)
        .or_else(|| signals.end.as_ref().map(|end| end.instant));
    let interrupted = cutoff.is_some() || signals.process != expected;
    Some(Capture {
        started,
        completed: clock.now(),
        interrupted,
        attributed,
        stopping,
        absent: Vec::new(),
        cutoff,
        hardware,
        read,
        charge,
    })
}

pub(super) fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}
