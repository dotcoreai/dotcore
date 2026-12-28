//! Attempt-local startup sampling before publication.
//!
//! Sampling starts at the runtime boundary, independently of disk numbering. The controller
//! adopts provisional process readings only for the exact lifetime the runtime returns.

use std::{sync::Arc, time::Duration};

use dotcore_domain::host_process::HostProcessIdentity;
use dotcore_proto::dotcore::telemetry::record::v1::{
    LaunchTimeSpan, MemoryPeak, ReadGapReason, StartupBound, StartupDiagnostics,
    StartupGapReason as Gap, StartupObservationStatus as Status, StartupReadSource as Source,
    StartupStage, StartupStageKind as Kind, StartupTimingSource,
};
use dotcore_runtime::WorkloadId;
use tokio::{sync::watch, task::JoinHandle, time::Instant};

use super::{
    Capture, LaunchPlan, LaunchShared, Origin, Profile, RecordingContext, ScheduledPeak,
    StartupCharge,
    acquisition::{Pass, millis, read},
};
use crate::hardware::StartupTrace;

/// The sender lives only as long as the runtime start. Dropping a failed or cancelled
/// attempt closes the worker without publishing a launch.
pub(super) struct Early {
    registered: watch::Sender<Option<WorkloadId>>,
    worker: JoinHandle<Provisional>,
}

impl Early {
    pub(super) fn start(context: Arc<RecordingContext>, profile: Profile, origin: Instant) -> Self {
        let (registered, receiver) = watch::channel(None);
        let worker = tokio::spawn(provisional(context, profile, origin, receiver));
        Self { registered, worker }
    }

    pub(super) fn handoff(self) -> Handoff {
        drop(self.registered);
        Handoff(self.worker)
    }

    pub(super) fn register(&self, id: WorkloadId) {
        self.registered.send_replace(Some(id));
    }
}

pub(super) struct Handoff(JoinHandle<Provisional>);

/// The last unverified slot stays open until the owner learns the root. An immediate
/// verified read can fill that same slot without counting it twice.
pub(super) struct Window {
    origin: Instant,
    interval: Duration,
    hardware: bool,
    next: Duration,
    trace: StartupTrace,
    peak: ScheduledPeak,
    pending: Option<Capture>,
    extra: Vec<DeviceSupplement>,
    pub(super) opening: Option<StartupCharge>,
    pub(super) ready: Option<Capture>,
}

impl Window {
    pub(super) async fn collect(
        context: &RecordingContext,
        plan: &LaunchPlan,
        shared: &LaunchShared,
        early: Option<Handoff>,
    ) -> Option<Self> {
        let Origin::Started {
            instant: origin, ..
        } = plan.origin
        else {
            return None;
        };
        let profile = &plan.facts.profile;
        let clock = &context.recording.clock;
        let interval = context.recording.timing.startup_reading_interval;
        let mut window = if let Some(Handoff(worker)) = early
            && let Ok(provisional) = worker.await
            && provisional.matches(plan, shared)
        {
            provisional.window
        } else {
            Self::new(origin, interval, profile)
        };
        window.stage(Kind::ExecutionPermitted, Some(origin));
        window.stage(Kind::CreateReturned, Some(plan.returned));
        let mut verified = shared.signals().process.is_some();
        let mut next = if window.pending.as_ref().is_some_and(|pass| pass.attributed) {
            window.after_pass(clock.now())
        } else {
            clock.now()
        };
        loop {
            let (ended, ready, process) = {
                let signals = shared.signals();
                (
                    signals.end.is_some(),
                    signals.ready.is_some(),
                    signals.process.is_some(),
                )
            };
            if ended || ready {
                if ready && !ended {
                    window.ready =
                        read(context, plan, shared, false, window.opening.is_some()).await;
                }
                break;
            }
            if process && !verified {
                verified = true;
                next = clock.now();
            }
            if clock.now() < next {
                tokio::select! {
                    () = shared.changed.notified() => continue,
                    () = clock.sleep_until(next) => {}
                }
            }
            if let Some(capture) = read(context, plan, shared, true, window.opening.is_none()).await
            {
                window.push(capture, profile);
                next = window.after_pass(clock.now());
            }
        }
        let mut signals = shared.signals();
        let end = signals
            .ready
            .as_ref()
            .map(|ready| ready.instant)
            .or_else(|| signals.end.as_ref().map(|end| end.instant))
            .expect("startup ended");
        window.stage(
            Kind::IdentityVerified,
            signals.verified_at.filter(|&at| at <= end),
        );
        for stage in std::mem::take(&mut signals.stages)
            .finish(end - origin)
            .stages
        {
            window.trace.stage(stage);
        }
        Some(window)
    }

    pub(super) fn finish(
        mut self,
        elapsed: Duration,
    ) -> (MemoryPeak, Vec<StartupBound>, StartupDiagnostics) {
        if let Some(pass) = &mut self.pending
            && pass.completed > self.origin + elapsed
        {
            pass.interrupted = true;
            pass.cutoff = Some(self.origin + elapsed);
        }
        self.commit();
        if elapsed > self.next {
            let through = self.slot(elapsed - Duration::from_nanos(1)) + self.interval;
            self.skip(through);
        }
        let mut diagnostics = self.trace.finish(elapsed);
        diagnostics.extraction = super::Extraction::Unavailable.into();
        diagnostics.synchronization_limit_ms = Some(millis(self.interval.min(super::READ_TIMEOUT)));
        let (peak, mut bounds) = self.peak.finish_startup(elapsed, &mut diagnostics);
        let due = u32::try_from(elapsed.as_nanos().div_ceil(self.interval.as_nanos()))
            .unwrap_or(u32::MAX);
        for extra in self.extra {
            let bound = if let Some(bound) = bounds
                .iter_mut()
                .find(|b| b.gpu_index == extra.bound.gpu_index)
            {
                merge_device(bound, &extra.bound);
                bound
            } else {
                bounds.push(StartupBound {
                    missed_sample_slots: Some(due),
                    ..extra.bound
                });
                bounds.last_mut().expect("inserted device")
            };
            bound.missed_sample_slots = bound
                .missed_sample_slots
                .map(|n| n.saturating_sub(extra.credits));
        }
        (peak, bounds, diagnostics)
    }

    fn new(origin: Instant, interval: Duration, profile: &Profile) -> Self {
        let mut peak = profile.peak(interval);
        peak.track_startup();
        Self {
            origin,
            interval,
            hardware: profile.hardware(),
            next: Duration::ZERO,
            trace: StartupTrace::default(),
            peak,
            pending: None,
            extra: Vec::new(),
            opening: None,
            ready: None,
        }
    }

    fn stage(&mut self, kind: Kind, at: Option<Instant>) {
        self.trace.stage(StartupStage {
            kind: kind.into(),
            source: StartupTimingSource::RecorderMonotonic.into(),
            status: if at.is_some() {
                Status::Observed
            } else {
                Status::Unavailable
            }
            .into(),
            span: at.map(|at| LaunchTimeSpan {
                start_since_launch_ms: Some(millis(at - self.origin)),
                end_since_launch_ms: Some(millis(at - self.origin)),
            }),
            ..Default::default()
        });
    }

    fn slot(&self, elapsed: Duration) -> Duration {
        let remainder = elapsed.as_nanos() % self.interval.as_nanos();
        elapsed - Duration::from_nanos(u64::try_from(remainder).expect("sampling interval"))
    }

    fn after_pass(&self, now: Instant) -> Instant {
        let elapsed = now - self.origin;
        let slot = self.slot(elapsed);
        // A pass finishing exactly on the next boundary can still start that slot.
        if self.pending.as_ref().is_some_and(|pass| {
            pass.started < self.origin + slot
                && (slot == elapsed
                    || pass.runtime_timing.timed_out()
                    || pass.hardware_timing.is_some_and(|t| t.timed_out()))
        }) {
            return now;
        }
        self.origin + slot + self.interval
    }

    fn push(&mut self, mut capture: Capture, profile: &Profile) {
        let slot = self.slot(capture.started - self.origin);
        if self
            .pending
            .as_ref()
            .is_some_and(|old| self.slot(old.started - self.origin) == slot)
        {
            let old = self.pending.take().expect("same slot");
            self.record_sources(&old, slot);
            self.supplement_devices(profile, slot, &old, &capture);
        } else {
            self.commit();
            self.skip(slot);
        }
        if self.opening.is_none() && !capture.interrupted {
            self.opening = capture.charge.take();
        }
        self.pending = Some(capture);
    }

    fn record_sources(&mut self, pass: &Capture, slot: Duration) {
        let range = slot..slot + self.interval;
        if let Some(hardware) = pass.hardware_timing {
            hardware.record(
                &mut self.trace,
                Source::HardwareSnapshot,
                self.origin,
                range.clone(),
            );
        }
        pass.runtime_timing
            .record(&mut self.trace, Source::RuntimeProcess, self.origin, range);
    }

    // Only identity handoffs can displace an earlier pass. Reuse the same counter
    // validation as the ordinary peak, without copying a device into a workload sum.
    fn supplement_devices(
        &mut self,
        profile: &Profile,
        slot: Duration,
        old: &Capture,
        new: &Capture,
    ) {
        if old.hardware.is_none() && !self.extra.iter().any(|extra| extra.pending) {
            return;
        }
        let interval = self.interval;
        let origin = self.origin;
        let devices = |pass: &Capture| {
            let mut peak =
                ScheduledPeak::new(&profile.gpus, profile.host_scope, false, slot, interval);
            pass.add(&mut peak, origin, interval);
            peak.finish(slot + interval).1
        };
        for bound in devices(old) {
            let on_time = bound.missed_sample_slots == Some(0);
            if let Some(extra) = self
                .extra
                .iter_mut()
                .find(|e| e.bound.gpu_index == bound.gpu_index)
            {
                merge_device(&mut extra.bound, &bound);
                extra.pending |= on_time;
            } else {
                self.extra.push(DeviceSupplement {
                    bound,
                    credits: 0,
                    pending: on_time,
                    replaced: false,
                });
            }
        }
        let current = devices(new);
        for extra in &mut self.extra {
            extra.replaced = current
                .iter()
                .any(|b| b.gpu_index == extra.bound.gpu_index && b.missed_sample_slots == Some(0));
        }
    }

    fn commit(&mut self) {
        let Some(mut pass) = self.pending.take() else {
            return;
        };
        let slot = self.slot(pass.started - self.origin);
        self.next = slot + self.interval;
        self.record_sources(&pass, slot);
        let device = pass
            .hardware
            .filter(|at| pass.cutoff.is_none_or(|end| *at < end));
        for extra in &mut self.extra {
            if extra.pending && (!extra.replaced || device.is_none()) {
                extra.credits = extra.credits.saturating_add(1);
            }
            extra.pending = false;
        }
        if pass.interrupted {
            if let Some(at) = device {
                pass.read.omit_workload(ReadGapReason::MissedOrLate);
                pass.completed = at;
            } else {
                self.peak.omit_startup(slot, Gap::Cutoff);
                return;
            }
        }
        pass.add(&mut self.peak, self.origin, self.interval);
    }

    fn skip(&mut self, until: Duration) {
        if until <= self.next {
            return;
        }
        let count = u32::try_from((until - self.next).as_nanos() / self.interval.as_nanos())
            .unwrap_or(u32::MAX);
        if self.hardware {
            self.trace.skip(
                Source::HardwareSnapshot,
                None,
                self.next..until,
                count,
                Gap::SchedulerSkipped,
            );
        }
        self.trace.skip(
            Source::RuntimeProcess,
            None,
            self.next..until,
            count,
            Gap::SchedulerSkipped,
        );
    }
}

/// A device counter from a displaced pass. Only slots without another
/// on-time value for this particular device need their missed count corrected.
struct DeviceSupplement {
    bound: StartupBound,
    credits: u32,
    pending: bool,
    replaced: bool,
}

fn merge_device(bound: &mut StartupBound, other: &StartupBound) {
    bound.upper_bytes = bound.upper_bytes.max(other.upper_bytes);
    if let (Some(span), Some(prior)) = (&mut bound.span, other.span) {
        span.start_since_launch_ms = span.start_since_launch_ms.min(prior.start_since_launch_ms);
        span.end_since_launch_ms = span.end_since_launch_ms.max(prior.end_since_launch_ms);
    }
}

struct Provisional {
    window: Window,
    instance: Option<(WorkloadId, HostProcessIdentity)>,
    target: String,
}

impl Provisional {
    fn matches(&self, plan: &LaunchPlan, shared: &LaunchShared) -> bool {
        self.target == plan.facts.profile.target
            && self.instance.as_ref().is_none_or(|(id, root)| {
                *id == plan.workload_id && shared.signals().process.as_ref() == Some(root)
            })
    }
}

async fn provisional(
    context: Arc<RecordingContext>,
    profile: Profile,
    origin: Instant,
    mut registered: watch::Receiver<Option<WorkloadId>>,
) -> Provisional {
    let clock = &context.recording.clock;
    let interval = context.recording.timing.startup_reading_interval;
    let mut window = Window::new(origin, interval, &profile);
    let mut instance = None;
    let mut next = origin;
    loop {
        let workload = registered.borrow_and_update().clone();
        tokio::select! {
            biased;
            changed = registered.changed() => {
                if changed.is_err() { break; }
                next = clock.now();
                continue;
            }
            () = clock.sleep_until(next), if profile.hardware() || workload.is_some() => {}
        }
        let pass = Pass::acquire(&context, &profile, workload.as_ref(), true, clock.now()).await;
        if let (Some(id), Some(process)) = (&workload, pass.process()) {
            instance.get_or_insert_with(|| (id.clone(), process.clone()));
        }
        let capture = pass.capture(
            &profile,
            instance.as_ref().map(|(_, process)| process),
            None,
        );
        window.push(capture, &profile);
        next = window.after_pass(clock.now());
    }
    Provisional {
        window,
        instance,
        target: profile.target,
    }
}
