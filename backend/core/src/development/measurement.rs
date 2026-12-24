//! Controls one foreground development recording.
//!
//! The launch retains custody through readiness, scenario collection and exact teardown. A caller
//! sets scenario boundaries and supplies only typed load evidence; this command sends no requests.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Context;
use dotcore_domain::real_time;
use dotcore_proto::dotcore::{
    model::v1::ResolvedLocalModelDeploymentSnapshot,
    telemetry::record::v1::{
        ActiveLoadEvidence, AttributedScope, CapacityPolicy, ConcurrentRequest, ContextValueSource,
        ControlledDevelopmentRun, DevelopmentLoad, DevelopmentRun, DevelopmentScenario,
        EngineFactSource, GpuMemorySource, HostMemoryMethod, LaunchLine, LaunchTimeSpan,
        MeasurementOutcome, MemoryLine, MemoryMethod, MemoryPeak, RecordLine, RequestLoad,
        StartedContext, Startup, StartupOutcome, record_line::Line,
    },
};
use dotcore_runtime::{ObservedWorkload, WorkloadId, WorkloadObservation, WorkloadServiceAccess};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{
    ControlledLaunch, DevelopmentLaunchFacts, DevelopmentLaunchProgress,
    DevelopmentLoopbackEndpoint, DirectWorkloadFacade, DirectWorkloadLaunchRequest, LaunchCustody,
    OwnershipHandleFile,
    coverage::ceil_millis,
    development_endpoints, matches_handle_identity, note_ready,
    sampler::{Sampler, ScenarioClose},
    telemetry,
};
use crate::{
    hardware::memory_reading::HostScope,
    inference::{EngineReadiness, inference_cancellation},
    model::engine::{
        self, EngineIntegrationRegistry,
        started_context::{
            StartedContextRead, StartupOutput, check_started_context, read_context_report,
        },
        startup_facts::read_startup_facts,
    },
    sizing_fit::safe_custom_argument_tokens,
    telemetry::{FileTelemetrySink, new_record_id, record_day},
};

const MAXIMUM_SCENARIOS: u32 = 256;
const CREATE_DRAIN: Duration = Duration::from_secs(2);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(20);
const RECORD_TIMEOUT: Duration = Duration::from_secs(3);
const FACTS_TIMEOUT: Duration = Duration::from_secs(2);
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_INTERVAL: Duration = Duration::from_millis(100);

/// The bounds and control channels of one local recording.
pub struct ControlledMeasurement {
    pub interval_ms: u64,
    pub deadline: Instant,
    pub directory: PathBuf,
    pub input: mpsc::Receiver<Option<MeasurementControl>>,
    pub output: mpsc::Sender<(MeasurementEvent, oneshot::Sender<()>)>,
    pub cancellation: CancellationToken,

    /// Opts into recording local comparison inputs under this policy, without calculating an offer.
    pub capacity_comparison: Option<CapacityPolicy>,
}

/// A typed request to change the active measurement window.
#[derive(Debug)]
pub enum MeasurementControl {
    Begin {
        number: u32,
        requested: DevelopmentLoad,
    },

    OpenActivity {
        number: u32,
        source: EngineFactSource,
        timing_uncertainty_ms: u32,
        observed_since_launch_ms: u64,
        requests: Vec<ConcurrentRequest>,
    },

    CloseActivity {
        number: u32,
    },

    End {
        number: u32,
        observed: RequestLoad,
        outcome: MeasurementOutcome,
        active_proof: Option<AfterActivity>,
    },

    Finish,
}

impl MeasurementControl {
    /// Maximum number of distinct requests in one joint engine observation.
    pub const MAXIMUM_ACTIVITY_REQUESTS: usize = 16;

    /// Ends a scenario with two scoped engine observations made after the inner close acknowledgement.
    /// The observations attest new progress and an uninterrupted common context floor for the same
    /// requests that supplied the opening proof.
    pub fn end_with_activity(
        number: u32,
        observed: RequestLoad,
        outcome: MeasurementOutcome,
        observations: LaunchTimeSpan,
        held_since_launch_ms: u64,
        requests: Vec<ConcurrentRequest>,
    ) -> Self {
        Self::End {
            number,
            observed,
            outcome,
            active_proof: Some(AfterActivity {
                observations,
                held_since_launch_ms,
                requests,
            }),
        }
    }
}

/// Engine-backed continuity and fresh progress reported for a marked interval.
#[derive(Debug)]
pub struct AfterActivity {
    observations: LaunchTimeSpan,
    held_since_launch_ms: u64,
    requests: Vec<ConcurrentRequest>,
}

/// A boundary or endpoint published only after it has been observed or applied.
#[derive(Debug)]
pub enum MeasurementEvent {
    Ready(Vec<DevelopmentLoopbackEndpoint>),

    Began(u32, u64),

    ActivityOpened(u32, u64),

    ActivityClosed(u32, u64),

    Ended(u32),
}

/// The final disposition of the launch, recording and cleanup.
pub struct MeasurementResult {
    pub outcome: MeasurementOutcome,
    pub reason: &'static str,
    pub record_path: Option<PathBuf>,
    pub launch_record_id: Option<String>,
    pub scenarios: usize,
    pub cleanup_confirmed: bool,
}

impl DirectWorkloadFacade {
    /// Records an exact transient launch and the disjoint load windows the caller defines.
    pub async fn measure(
        &self,
        request: DirectWorkloadLaunchRequest,
        control: ControlledMeasurement,
    ) -> MeasurementResult {
        let ControlledMeasurement {
            capacity_comparison,
            interval_ms,
            deadline,
            directory,
            mut input,
            output,
            cancellation,
        } = control;
        let mut custody = LaunchCustody::default();
        let mut session = Session::default();
        let mut cause = if !(20..=50).contains(&interval_ms) {
            End::Failed("invalid_interval")
        } else if capacity_comparison == Some(CapacityPolicy::Unspecified) {
            End::Failed("invalid_capacity_comparison")
        } else {
            let launch_cancel = CancellationToken::new();
            let mut launch = Box::pin(self.launch_owned(
                request,
                launch_cancel.clone(),
                DevelopmentLaunchProgress::default(),
                &mut custody,
                Some(ControlledLaunch {
                    interval_ms,
                    capacity_comparison,
                }),
            ));
            let result = tokio::select! {
                biased;
                end = interrupted(deadline, &cancellation) => Err(end),
                control = input.recv() => Err(before_ready(control)),
                result = &mut launch => Ok(result),
            };
            if result.is_err() {
                // Let a submitted create settle briefly. Dropping an Engine request cannot retract
                // it, and an unresolved create can leave evidence after the first inspection.
                launch_cancel.cancel();
                let _ = real_time::bound(CREATE_DRAIN, &mut launch).await;
            }
            drop(launch);
            match result {
                Err(end) => end,
                Ok(Err(error)) => {
                    tracing::debug!(%error, "controlled workload launch failed");
                    End::Failed("launch_failed")
                }
                Ok(Ok(facts)) => {
                    let handle = custody
                        .handle
                        .as_mut()
                        .expect("controlled launch owns a handle");
                    let sampler = custody
                        .sampler
                        .as_ref()
                        .expect("controlled launch armed its sampler");
                    control_until_interrupted(
                        deadline,
                        &cancellation,
                        self.control_windows(
                            handle,
                            sampler,
                            &mut session,
                            facts,
                            ControlPipe {
                                deadline,
                                input: &mut input,
                                output: &output,
                            },
                        ),
                    )
                    .await
                }
            }
        };
        let mut launch_record = None;
        if let (Some(sampler), Some(handle)) = (&custody.sampler, &custody.handle) {
            session.close_open(sampler, cause.outcome());
            let (end, peak, ready) = sampler.finish();
            session.startup.duration_ms = session.ready_since.unwrap_or(end);
            session.startup.start_peak = Some(peak);
            session.startup.ready = ready;
            if session.ready_since.is_none() {
                let _ = real_time::bound(
                    FACTS_TIMEOUT,
                    self.fill_startup_facts(handle.handle(), &mut session),
                )
                .await;
            }
            session.startup.outcome = session.startup_outcome(&cause).into();
            launch_record = Some(controlled_launch(
                handle.handle(),
                sampler.started_at,
                sampler.host_scope,
                &mut session.startup,
            ));
        }
        let cleanup_confirmed = if let Some(handle) = custody.handle.as_mut() {
            match real_time::bound(
                CLEANUP_TIMEOUT,
                self.teardown_owned(handle, custody.create_in_flight),
            )
            .await
            {
                Ok(Ok(_)) => true,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "controlled workload cleanup did not prove removal");
                    cause = End::Failed("cleanup_unconfirmed");
                    false
                }
                Err(_) => {
                    cause = End::Failed("cleanup_deadline");
                    false
                }
            }
        } else {
            true
        };
        let scenarios = session.scenarios.len();
        let mut record_path = None;
        let mut launch_record_id = None;
        if let (Some(mut launch), Some(sampler), Some(handle)) =
            (launch_record, &custody.sampler, &custody.handle)
        {
            launch.development = Some(DevelopmentRun {
                controlled: Some(ControlledDevelopmentRun {
                    outcome: cause.outcome().into(),
                    end_since_launch_ms: cleanup_confirmed.then(|| sampler.elapsed()),
                    capacity_decision: custody.capacity_decision.take(),
                }),
                ..DevelopmentRun::default()
            });
            let key = telemetry::handle_launch_key(handle.handle());
            let day = record_day(real_time::wall_now());
            let (sent, saved) = oneshot::channel();
            let writer = std::thread::Builder::new()
                .name("development-records".to_owned())
                .spawn(move || {
                    // Keep scope and handle custody through publication, without reacquiring either.
                    let _custody = custody;
                    let _ = sent.send(write_records(
                        directory,
                        &day,
                        key,
                        launch,
                        session.scenarios,
                    ));
                });
            if writer.is_ok()
                && let Ok(Ok(Ok((path, id)))) = real_time::bound(RECORD_TIMEOUT, saved).await
            {
                record_path = Some(path);
                launch_record_id = Some(id);
            } else {
                cause = End::Failed("recording_unconfirmed");
            }
        }
        MeasurementResult {
            outcome: cause.outcome(),
            reason: cause.reason(),
            record_path,
            launch_record_id,
            scenarios,
            cleanup_confirmed,
        }
    }

    async fn control_windows(
        &self,
        handle: &mut OwnershipHandleFile,
        sampler: &Sampler,
        session: &mut Session,
        facts: DevelopmentLaunchFacts,
        ControlPipe {
            deadline,
            input,
            output,
        }: ControlPipe<'_>,
    ) -> End {
        let observed = loop {
            let workload = tokio::select! {
                biased;
                control = input.recv() => return before_ready(control),
                attempt = real_time::bound(PROBE_TIMEOUT, self.check_ready(handle.handle(), &facts.workload_id)) => {
                    match attempt {
                        Ok(Ok(workload)) => workload,
                        Ok(Err(end)) => return end,
                        Err(_) => None,
                    }
                }
            };
            if let Some(workload) = workload {
                let snapshot = handle
                    .handle()
                    .launch_snapshot
                    .as_ref()
                    .expect("readiness probe used the resolved launch");
                let service = engine::http_service(&workload).expect("readiness probe used HTTP");
                let output = super::DevelopmentWorkloadOutput {
                    runtime: self.runtime.as_ref(),
                    workload_id: &workload.workload_id,
                };
                // Probe readiness alone does not settle an engine's required context report.
                tokio::select! {
                    biased;
                    control = input.recv() => return before_ready(control),
                    read = read_controlled_context(snapshot, &service.access, &output, &mut session.startup) => {
                        match read {
                            Ok(true) => break workload,
                            Ok(false) => {}
                            Err(end) => return end,
                        }
                    }
                }
            }
            tokio::select! {
                biased;
                control = input.recv() => return before_ready(control),
                () = real_time::pause(PROBE_INTERVAL) => {}
            }
        };
        session.ready_since = Some(sampler.note_ready());
        note_ready(handle);
        tokio::select! {
            biased;
            control = input.recv() => return before_ready(control),
            () = async {
                // Capture startup facts before publishing access to caller traffic.
                let (_, _) = tokio::join!(
                    sampler.sample_ready(),
                    real_time::bound(FACTS_TIMEOUT, self.fill_startup_facts(handle.handle(), session)),
                );
            } => {}
        }
        if publish(
            output,
            MeasurementEvent::Ready(development_endpoints(&observed)),
        )
        .await
        .is_err()
        {
            return End::Interrupted("output_closed");
        }
        let ended = self.wait_for_engine_exit(handle.handle(), &facts.workload_id);
        tokio::pin!(ended);
        loop {
            let control = tokio::select! {
                biased;
                end = &mut ended => return end,
                control = input.recv() => control,
                () = output.closed() => return End::Interrupted("output_closed"),
            };
            let mut end_outcome = None;
            let event = match control {
                Some(Some(MeasurementControl::Begin { number, requested })) => {
                    if !session.begin(sampler, number, requested) {
                        return End::Failed("invalid_begin");
                    }
                    MeasurementEvent::Began(number, sampler.elapsed())
                }
                Some(Some(MeasurementControl::OpenActivity {
                    number,
                    source,
                    timing_uncertainty_ms,
                    observed_since_launch_ms,
                    requests,
                })) => {
                    let opening = OpeningActivity {
                        source,
                        uncertainty: Duration::from_millis(u64::from(timing_uncertainty_ms)),
                        observed_since_launch_ms,
                        requests,
                    };
                    let Some(mark) = session.open_activity(sampler, number, opening) else {
                        return End::Failed("invalid_activity_open");
                    };
                    MeasurementEvent::ActivityOpened(number, ceil_millis(mark))
                }
                Some(Some(MeasurementControl::CloseActivity { number })) => {
                    if !session.matches_open(number) || session.activity.is_none() {
                        return End::Failed("invalid_activity_close");
                    }
                    let Some(mark) = sampler.close_activity() else {
                        return End::Failed("invalid_activity_close");
                    };
                    MeasurementEvent::ActivityClosed(number, ceil_millis(mark))
                }
                Some(Some(MeasurementControl::End {
                    number,
                    observed,
                    outcome,
                    active_proof,
                })) => {
                    let (drain, verified) = match session.accept_end(
                        sampler,
                        deadline,
                        number,
                        observed,
                        outcome,
                        active_proof,
                    ) {
                        Ok(accepted) => accepted,
                        Err(end) => return end,
                    };
                    if let Some(drain) = drain {
                        let peaks = tokio::select! {
                            biased;
                            end = &mut ended => return end,
                            () = output.closed() => return End::Interrupted("output_closed"),
                            next = input.recv() => return match next {
                                None => End::Interrupted("input_closed"),
                                Some(None) => End::Failed("invalid_control"),
                                Some(Some(_)) => End::Failed("control_during_close"),
                            },
                            peaks = drain.seal() => peaks,
                        };
                        let Some(peaks) = peaks else {
                            return End::Interrupted("deadline");
                        };
                        let scenario = session.open.as_mut().expect("open scenario");
                        scenario.active = verified.and_then(|mut activity| {
                            let samples = peaks.activity?;
                            if !samples
                                .peak
                                .coverage
                                .as_ref()
                                .is_some_and(|coverage| coverage.complete)
                            {
                                return None;
                            }
                            activity.acquisitions = Some(samples.acquisitions?);
                            activity.peak = Some(samples.peak);
                            Some(activity)
                        });
                        session.pending_peak = Some(peaks.whole);
                    } else {
                        session.pending_peak = Some(sampler.end(false));
                    }
                    end_outcome = Some(outcome);
                    MeasurementEvent::Ended(number)
                }
                Some(Some(MeasurementControl::Finish)) if session.open.is_none() => {
                    return End::Finished;
                }
                Some(Some(MeasurementControl::Finish)) => {
                    return End::Failed("scenario_still_open");
                }
                Some(None) => return End::Failed("invalid_control"),
                None => return End::Interrupted("input_closed"),
            };

            let activity_closed = matches!(event, MeasurementEvent::ActivityClosed(..));
            tokio::select! {
                biased;
                end = &mut ended => return end,
                result = publish(output, event) => {
                    if result.is_err() {
                        return End::Interrupted("output_closed");
                    }
                }
            }
            if activity_closed {
                session
                    .activity
                    .as_mut()
                    .expect("marked activity")
                    .close_ack = Some(sampler.elapsed_exact());
            }
            if let Some(outcome) = end_outcome {
                let peak = session.pending_peak.take().expect("sealed scenario");
                session.record_open(outcome, peak);
            }
        }
    }

    async fn check_ready(
        &self,
        handle: &super::DevelopmentOwnershipHandle,
        id: &WorkloadId,
    ) -> Result<Option<ObservedWorkload>, End> {
        match self.runtime.inspect_workload(id).await {
            Ok(WorkloadObservation::Running(workload))
                if matches_handle_identity(handle, &workload) =>
            {
                let snapshot = handle
                    .launch_snapshot
                    .as_ref()
                    .ok_or(End::Failed("launch_facts_missing"))?;
                let service =
                    engine::http_service(&workload).ok_or(End::Failed("endpoint_missing"))?;
                let registry = EngineIntegrationRegistry::local_engines();
                let binding = registry
                    .bind_workload(snapshot, &handle.owner_id, service)
                    .map_err(|_| End::Failed("engine_binding_failed"))?;
                let (_, cancellation) = inference_cancellation();
                let ready = matches!(binding.probe().probe(cancellation).await,
                    Ok(EngineReadiness::Ready { served_model_id }) if served_model_id == snapshot.model_id);
                if !ready {
                    return Ok(None);
                }
                let Ok(process) = self.runtime.inspect_process(id).await else {
                    return Ok(None);
                };
                if process.process_id.is_none() {
                    return Ok(None);
                }
                if handle.runtime_process_id.as_deref() != Some(process.runtime_process_id.as_str())
                    || handle.process_id != process.process_id
                    || handle.launch_fingerprint != process.launch_fingerprint
                    || process.loopback_endpoints != development_endpoints(&workload)
                {
                    return Err(End::Failed("runtime_identity_lost"));
                }
                Ok(Some(workload))
            }
            Ok(WorkloadObservation::Stopped { workload, .. })
                if matches_handle_identity(handle, &workload) =>
            {
                Err(End::Failed("engine_exited"))
            }
            Ok(WorkloadObservation::Starting(_)) | Err(_) => Ok(None),
            Ok(_) => Err(End::Failed("runtime_identity_lost")),
        }
    }

    async fn wait_for_engine_exit(
        &self,
        handle: &super::DevelopmentOwnershipHandle,
        id: &WorkloadId,
    ) -> End {
        loop {
            real_time::pause(PROBE_INTERVAL).await;
            match real_time::bound(PROBE_TIMEOUT, self.runtime.inspect_workload(id)).await {
                Ok(Ok(WorkloadObservation::Running(workload)))
                    if matches_handle_identity(handle, &workload) => {}
                Ok(Ok(WorkloadObservation::Stopped { workload, .. }))
                    if matches_handle_identity(handle, &workload) =>
                {
                    return End::Failed("engine_exited");
                }
                Ok(Ok(_)) => return End::Failed("runtime_identity_lost"),
                _ => {}
            }
        }
    }

    async fn fill_startup_facts(
        &self,
        handle: &super::DevelopmentOwnershipHandle,
        session: &mut Session,
    ) {
        let Some(snapshot) = handle.launch_snapshot.as_ref() else {
            return;
        };
        let Ok(Some((observation, process))) = self.prove_runtime_identity(handle).await else {
            return;
        };
        if let WorkloadObservation::Stopped {
            exit_status,
            out_of_memory_killed,
            ..
        } = observation
            && session.ready_since.is_none()
            && session.startup.failure.is_none()
        {
            let refusal = self.startup_refusal(snapshot, &process.workload_id).await;
            session.startup.failure = Some(crate::model::realizer::startup_failure(
                exit_status,
                out_of_memory_killed,
                refusal.as_ref(),
            ));
        }
        let service = match &observation {
            WorkloadObservation::Running(workload)
                if session.ready_since.is_some() || session.startup.started_context.is_some() =>
            {
                engine::http_service(workload).map(|service| &service.access)
            }
            _ => None,
        };
        let output = super::DevelopmentWorkloadOutput {
            runtime: self.runtime.as_ref(),
            workload_id: &process.workload_id,
        };
        fill_engine_figures(snapshot, service, &output, &mut session.startup).await;
    }
}

#[derive(Default)]
struct Session {
    ready_since: Option<u64>,
    startup: Startup,
    open: Option<DevelopmentScenario>,
    began_at: Duration,
    activity: Option<MarkedActivity>,
    pending_peak: Option<MemoryPeak>,
    scenarios: Vec<MemoryLine>,
}

impl Session {
    fn startup_outcome(&self, cause: &End) -> StartupOutcome {
        if self.ready_since.is_some() {
            StartupOutcome::Ready
        } else if self.startup.failure.is_some() || matches!(cause, End::InsufficientStartedContext)
        {
            StartupOutcome::Failed
        } else if matches!(cause, End::Interrupted(_)) {
            StartupOutcome::Stopped
        } else {
            StartupOutcome::Unknown
        }
    }

    fn begin(&mut self, sampler: &Sampler, number: u32, requested: DevelopmentLoad) -> bool {
        if self.open.is_some()
            || number != self.scenarios.len() as u32 + 1
            || number > MAXIMUM_SCENARIOS
            || requested.context_tokens == 0
            || requested.parallel_requests == 0
        {
            return false;
        }
        sampler.begin();
        self.began_at = sampler.elapsed_exact();
        self.open = Some(DevelopmentScenario {
            number,
            requested: Some(requested),
            ..DevelopmentScenario::default()
        });
        true
    }

    fn matches_open(&self, number: u32) -> bool {
        self.open
            .as_ref()
            .is_some_and(|scenario| scenario.number == number)
    }

    fn open_activity(
        &mut self,
        sampler: &Sampler,
        number: u32,
        opening: OpeningActivity,
    ) -> Option<Duration> {
        if !self.matches_open(number)
            || self.activity.is_some()
            || opening.uncertainty > sampler.interval()
            || !matches!(
                opening.source,
                EngineFactSource::EngineStatus
                    | EngineFactSource::EngineMetric
                    | EngineFactSource::EngineDiagnostic
            )
            || !valid_progress(&opening.requests, true)
        {
            return None;
        }
        let mark = sampler.open_activity()?;
        self.activity = Some(MarkedActivity {
            opening,
            mark,
            close_ack: None,
        });
        Some(mark)
    }

    fn accept_end<'a>(
        &mut self,
        sampler: &'a Sampler,
        deadline: Instant,
        number: u32,
        observed: RequestLoad,
        outcome: MeasurementOutcome,
        proof: Option<AfterActivity>,
    ) -> Result<(Option<ScenarioClose<'a>>, Option<ActiveLoadEvidence>), End> {
        let finished = outcome == MeasurementOutcome::Finished;
        if !self.matches_open(number)
            || !matches!(
                outcome,
                MeasurementOutcome::Finished
                    | MeasurementOutcome::Failed
                    | MeasurementOutcome::Interrupted
            )
            || !valid_load(&observed, outcome)
            || (proof.is_some() && !finished)
        {
            return Err(End::Failed("invalid_end"));
        }
        if finished
            && self
                .activity
                .as_ref()
                .is_some_and(|activity| activity.close_ack.is_none())
        {
            return Err(End::Failed("activity_still_open"));
        }

        let drain = if finished {
            Some(
                sampler
                    .start_close(deadline.into())
                    .ok_or(End::Interrupted("deadline"))?,
            )
        } else {
            None
        };
        let received = drain
            .as_ref()
            .map_or_else(|| sampler.elapsed(), ScenarioClose::received_ms);
        let verified = if let Some(proof) = proof {
            let activity = self
                .activity
                .as_ref()
                .ok_or(End::Failed("invalid_activity_proof"))?;
            activity.verify(
                proof,
                &observed,
                self.began_at,
                drain.as_ref().expect("finished scenario").received_exact(),
            )?
        } else {
            None
        };

        let scenario = self.open.as_mut().expect("open scenario");
        scenario.observed = Some(observed);
        scenario.end_received_since_launch_ms = Some(received);
        Ok((drain, verified))
    }

    fn close_open(&mut self, sampler: &Sampler, outcome: MeasurementOutcome) {
        if let Some(scenario) = &mut self.open {
            scenario.active = None;
            let mut peak = self
                .pending_peak
                .take()
                .unwrap_or_else(|| sampler.end(false));
            if let Some(coverage) = &mut peak.coverage {
                coverage.complete = false;
            }
            self.record_open(outcome, peak);
        }
    }

    fn record_open(&mut self, outcome: MeasurementOutcome, peak: MemoryPeak) {
        let mut scenario = self.open.take().expect("open scenario");
        self.activity = None;
        scenario.outcome = outcome.into();
        self.scenarios.push(MemoryLine {
            hour_since_ready: 0,
            peak: Some(peak),
            stop: None,
            scenario: Some(scenario),
        });
    }
}

struct ControlPipe<'a> {
    deadline: Instant,
    input: &'a mut mpsc::Receiver<Option<MeasurementControl>>,
    output: &'a mpsc::Sender<(MeasurementEvent, oneshot::Sender<()>)>,
}

struct MarkedActivity {
    opening: OpeningActivity,
    mark: Duration,
    close_ack: Option<Duration>,
}

impl MarkedActivity {
    fn verify(
        &self,
        proof: AfterActivity,
        observed: &RequestLoad,
        began: Duration,
        received: Duration,
    ) -> Result<Option<ActiveLoadEvidence>, End> {
        let before = &self.opening.requests;
        let after = &proof.requests;
        if !valid_progress(after, false) || before.len() != after.len() {
            return Err(End::Failed("invalid_activity_proof"));
        }

        let mut requests = Vec::with_capacity(before.len());
        for (before, after) in before.iter().zip(after) {
            if before.request_index != after.request_index
                || before.request_index > observed.started
                || before.context_tokens > Some(observed.largest_context_tokens)
                || after.context_tokens > Some(observed.largest_context_tokens)
            {
                return Err(End::Failed("invalid_activity_proof"));
            }
            requests.push(ConcurrentRequest {
                request_index: before.request_index,
                progress_before_tokens: before.progress_before_tokens,
                progress_after_tokens: after.progress_after_tokens,
                context_tokens: before.context_tokens.min(after.context_tokens),
            });
        }
        let progress: u128 = requests
            .iter()
            .map(|request| {
                u128::from(request.progress_before_tokens)
                    + u128::from(request.progress_after_tokens)
            })
            .sum();
        if requests.len() > observed.most_at_once as usize
            || requests.len() > observed.succeeded as usize
            || progress > u128::from(observed.completion_tokens)
        {
            return Err(End::Failed("invalid_activity_proof"));
        }
        let (Some(baseline), Some(progress)) = (
            proof.observations.start_since_launch_ms,
            proof.observations.end_since_launch_ms,
        ) else {
            return Err(End::Failed("invalid_activity_proof"));
        };
        if baseline >= progress {
            return Err(End::Failed("invalid_activity_proof"));
        }

        // Aggregates cannot identify which requests failed. Do not attribute activity unless
        // all named indices necessarily belong to successful requests.
        if observed.succeeded != observed.started {
            return Ok(None);
        }

        let uncertainty = self.opening.uncertainty;
        let before = Duration::from_millis(self.opening.observed_since_launch_ms);
        let baseline = Duration::from_millis(baseline);
        let progress = Duration::from_millis(progress);
        let held_since = Duration::from_millis(proof.held_since_launch_ms);
        let acknowledged = self
            .close_ack
            .ok_or(End::Failed("invalid_activity_proof"))?;
        // Only intervals proven to lie on the right side of the acknowledged boundaries qualify.
        // Taking the acknowledgement's observed time is conservative if its wake was delayed.
        if before
            .checked_sub(uncertainty)
            .is_none_or(|first| first < began || held_since + uncertainty > first)
            || before + uncertainty > self.mark
            || baseline
                .checked_sub(uncertainty)
                .is_none_or(|first| first <= acknowledged)
            || progress
                .checked_sub(uncertainty)
                .is_none_or(|first| first <= baseline + uncertainty)
            || progress + uncertainty > received
        {
            return Ok(None);
        }

        Ok(Some(ActiveLoadEvidence {
            source: self.opening.source.into(),
            timing_uncertainty_ms: Some(ceil_millis(uncertainty)),
            requests,
            ..Default::default()
        }))
    }
}

struct OpeningActivity {
    source: EngineFactSource,
    uncertainty: Duration,
    observed_since_launch_ms: u64,
    requests: Vec<ConcurrentRequest>,
}

fn valid_progress(requests: &[ConcurrentRequest], opening: bool) -> bool {
    !requests.is_empty()
        && requests.len() <= MeasurementControl::MAXIMUM_ACTIVITY_REQUESTS
        && requests
            .windows(2)
            .all(|pair| pair[0].request_index < pair[1].request_index)
        && requests.iter().all(|request| {
            request.request_index > 0
                && request.context_tokens.is_some_and(|tokens| tokens > 0)
                && if opening {
                    request.progress_before_tokens > 0 && request.progress_after_tokens == 0
                } else {
                    request.progress_after_tokens > 0 && request.progress_before_tokens == 0
                }
        })
}

#[derive(Debug)]
enum End {
    Finished,

    Interrupted(&'static str),

    Failed(&'static str),

    InsufficientStartedContext,
}

impl End {
    fn outcome(&self) -> MeasurementOutcome {
        match self {
            Self::Finished => MeasurementOutcome::Finished,
            Self::Interrupted(_) => MeasurementOutcome::Interrupted,
            Self::Failed(_) | Self::InsufficientStartedContext => MeasurementOutcome::Failed,
        }
    }

    fn reason(&self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Interrupted(reason) | Self::Failed(reason) => reason,
            Self::InsufficientStartedContext => "insufficient_started_context",
        }
    }
}

/// Keeps the context and any figures the engine reported, including a report below the request.
/// A missing required report is pending; an engine that can start without reporting context is not.
async fn read_controlled_context(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    service: &WorkloadServiceAccess,
    output: &dyn StartupOutput,
    startup: &mut Startup,
) -> Result<bool, End> {
    let registry = EngineIntegrationRegistry::local_engines();
    let StartedContextRead::Started {
        context,
        engine_figures,
    } = read_context_report(&registry, snapshot, service, output).await
    else {
        return Ok(false);
    };
    startup.engine_figures = engine_figures;
    if let Some(context) = context {
        startup.started_context = Some(StartedContext {
            total_context_tokens: context.total_context_tokens,
            context_tokens_per_request: context.context_tokens_per_request,
            total_source: ContextValueSource::Unspecified.into(),
            per_request_source: ContextValueSource::Unspecified.into(),
        });
        if check_started_context(snapshot, context).is_err() {
            // A smaller context shows the launch fell short, but does not identify why.
            return Err(End::InsufficientStartedContext);
        }
    }
    Ok(true)
}

async fn fill_engine_figures(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    service: Option<&WorkloadServiceAccess>,
    output: &dyn StartupOutput,
    startup: &mut Startup,
) {
    if startup.engine_figures.is_some() {
        return;
    }
    let registry = EngineIntegrationRegistry::local_engines();
    startup.engine_figures = if let Some(extractor) = registry.startup_fact_extractor(snapshot) {
        read_startup_facts(extractor, |query| output.read_page(query))
            .await
            .ok()
            .flatten()
            .map(|read| read.extracted.facts)
    } else if let Some(report) =
        service.and_then(|service| registry.reported_figures(snapshot, service))
    {
        report.await
    } else {
        None
    };
}

/// Drops the in-flight control operation on interruption so cleanup can proceed independently.
async fn control_until_interrupted(
    deadline: Instant,
    cancellation: &CancellationToken,
    control: impl std::future::Future<Output = End>,
) -> End {
    tokio::select! {
        biased;
        end = interrupted(deadline, cancellation) => end,
        end = control => end,
    }
}

async fn interrupted(deadline: Instant, cancellation: &CancellationToken) -> End {
    tokio::select! {
        () = cancellation.cancelled() => End::Interrupted("cancelled"),
        () = real_time::pause(deadline.saturating_duration_since(Instant::now())) => End::Interrupted("deadline"),
    }
}

async fn publish(
    output: &mpsc::Sender<(MeasurementEvent, oneshot::Sender<()>)>,
    event: MeasurementEvent,
) -> anyhow::Result<()> {
    real_time::bound(OUTPUT_TIMEOUT, async {
        let (flushed, ack) = oneshot::channel();
        output
            .send((event, flushed))
            .await
            .map_err(|_| anyhow::anyhow!("control output closed"))?;
        ack.await.context("control output did not flush")
    })
    .await
    .context("control output timed out")?
}

fn before_ready(control: Option<Option<MeasurementControl>>) -> End {
    match control {
        None => End::Interrupted("input_closed"),
        Some(None) => End::Failed("invalid_control"),
        Some(Some(_)) => End::Failed("engine_not_ready"),
    }
}

fn valid_load(load: &RequestLoad, outcome: MeasurementOutcome) -> bool {
    let terminal = [
        load.succeeded,
        load.cancelled,
        load.memory_refused,
        load.other_errors,
        load.rejected,
        load.timed_out_waiting,
    ]
    .into_iter()
    .map(u64::from)
    .sum::<u64>();
    terminal <= u64::from(load.started)
        && (outcome != MeasurementOutcome::Finished || terminal == u64::from(load.started))
        && load.most_at_once <= load.started
        && load
            .drafts
            .as_ref()
            .is_none_or(|draft| draft.accepted_tokens <= draft.proposed_tokens)
        && load.largest_context_tokens <= load.prompt_tokens.saturating_add(load.completion_tokens)
}

fn controlled_launch(
    handle: &super::DevelopmentOwnershipHandle,
    started_at: u64,
    host_scope: HostScope,
    startup: &mut Startup,
) -> LaunchLine {
    let mut inputs = handle.launch_inputs.clone();
    // Sensitive-name masking alone does not protect arbitrary operator content.
    let kind = handle
        .launch_snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.engine_artifact.as_ref())
        .map(|artifact| artifact.engine_kind())
        .unwrap_or_default();
    inputs.custom_argument_tokens =
        safe_custom_argument_tokens(kind, &inputs.custom_argument_tokens);
    inputs.launch_argument_tokens.clear();
    let (host, gpu_scope) = match host_scope {
        HostScope::WithinGpu => (
            HostMemoryMethod::NotApplicable,
            AttributedScope::ProcessTree,
        ),
        HostScope::Separate => (
            HostMemoryMethod::CgroupChargedLessPageCache,
            AttributedScope::Accelerator,
        ),
    };
    LaunchLine {
        started_at_unix_ms: Some(started_at),
        eligibility: Some(telemetry::eligibility()),
        build: handle.build.clone(),
        inputs: Some(inputs),
        machine: handle.machine.clone(),
        memory_method: Some(MemoryMethod {
            host: host.into(),
            gpu_scope: gpu_scope.into(),
            gpu_source: GpuMemorySource::Unspecified.into(),
        }),
        startup: Some(std::mem::take(startup)),
        development: None,
        workload_instance_id: String::new(),
    }
}

fn write_records(
    directory: PathBuf,
    day: &str,
    key: dotcore_proto::dotcore::telemetry::record::v1::LaunchKey,
    launch: LaunchLine,
    scenarios: Vec<MemoryLine>,
) -> anyhow::Result<(PathBuf, String)> {
    let sink = FileTelemetrySink::new(directory);
    let line = |line| RecordLine {
        record_id: new_record_id(),
        key: Some(key.clone()),
        line: Some(line),
    };
    // Commit completion last. If a scenario append fails, its predecessors remain readable but
    // cannot be admitted as sizing evidence without their controlled launch line.
    for scenario in scenarios {
        sink.append(&line(Line::Memory(scenario)), day)
            .context("append controlled scenario record")?;
    }
    let launch = line(Line::Launch(launch));
    let path = sink
        .append(&launch, day)
        .context("append controlled launch record")?;
    Ok((path, launch.record_id))
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{
        model::v1::{ModelDeploymentSnapshot, model_deployment_snapshot::Source},
        telemetry::record::v1::{BasaltFigures, StrataFigures, startup::EngineFigures},
    };
    use dotcore_runtime::{RuntimeLogHistory, RuntimeLogQuery};
    use tokio::{io::AsyncWriteExt as _, net::TcpListener, task::JoinHandle};

    use super::*;
    use crate::{
        inference::{InferenceFuture, memory_mode::MemoryMode},
        model::engine::test_support::{
            basalt, http::read_request, loopback_endpoint, strata, unsigned_parameter_values,
        },
    };

    #[test]
    fn controlled_records_keep_only_comparable_logging_arguments() {
        use dotcore_proto::dotcore::{
            engine::v1::EngineKind, model::v1::ResolvedEngineArtifact,
            telemetry::record::v1::LaunchInputs,
        };

        for (kind, tokens, recorded) in [
            (
                EngineKind::LlamaCpp,
                &["--log-verbosity", "4"][..],
                &["--log-verbosity", "4"][..],
            ),
            (
                EngineKind::LlamaCpp,
                &["--log-verbosity=4"],
                &["--log-verbosity", "4"],
            ),
            (
                EngineKind::LlamaCpp,
                &["--log-verbosity=4", "--cache-type-k=q8_0"],
                &["<omitted>"],
            ),
            (
                EngineKind::LlamaCpp,
                &["--log-verbosity=fixture-private"],
                &["<omitted>"],
            ),
            (EngineKind::Vllm, &["--log-verbosity=4"], &["<omitted>"]),
            (EngineKind::LlamaCpp, &[], &[]),
        ] {
            let handle = super::super::DevelopmentOwnershipHandle::prepared(
                "fixture".to_owned(),
                "fixture-runtime".to_owned(),
                "fixture-owner".to_owned(),
                1,
                "fixture-launch".to_owned(),
                LaunchInputs {
                    custom_argument_tokens: tokens
                        .iter()
                        .map(|token| (*token).to_owned())
                        .collect(),
                    launch_argument_tokens: vec!["fixture-private".to_owned()],
                    ..LaunchInputs::default()
                },
                Some(ResolvedLocalModelDeploymentSnapshot {
                    engine_artifact: Some(ResolvedEngineArtifact {
                        engine_kind: kind.into(),
                        ..ResolvedEngineArtifact::default()
                    }),
                    ..ResolvedLocalModelDeploymentSnapshot::default()
                }),
            )
            .expect("fixture owner");
            let line =
                controlled_launch(&handle, 100, HostScope::Separate, &mut Startup::default());
            let inputs = line.inputs.expect("launch inputs");

            assert_eq!(
                inputs.custom_argument_tokens, recorded,
                "{kind:?} {tokens:?}"
            );
            assert_eq!(inputs.launch_argument_tokens, Vec::<String>::new());
        }
    }

    #[tokio::test]
    async fn basalt_records_bounded_and_elastic_expert_cache_figures() {
        let elastic = local(basalt::local_model_snapshot("fixture-basalt"));
        let mut bounded = elastic.clone();
        bounded.memory_mode = MemoryMode::ByContext.to_proto().into();
        bounded
            .engine_parameter_values
            .as_mut()
            .expect("fixture parameters")
            .values
            .extend(
                unsigned_parameter_values([(basalt::EXPERT_VRAM_MIB_PARAMETER_ID, 4096)]).values,
            );
        const HEALTH: &str = r#"{"max_context":65536}"#;
        const STATUS: &str = r#"{"context":{"elastic_kv_ceiling":540672}}"#;
        const METRICS: &str =
            r#"{"engine":{"expert_slots":2427,"expert_cache_mib":4096,"vram_elastic":1}}"#;

        for (snapshot, responses, total, fits) in [
            (&bounded, vec![HEALTH, METRICS], 262_144, true),
            (&elastic, vec![HEALTH, STATUS, METRICS], 540_672, true),
            (
                &elastic,
                vec![
                    HEALTH,
                    r#"{"context":{"elastic_kv_ceiling":32768}}"#,
                    METRICS,
                ],
                32_768,
                false,
            ),
        ] {
            let (service, server) = serve(responses).await;
            let mut startup = Startup::default();
            let read = read_controlled_context(snapshot, &service, &NoOutput, &mut startup).await;
            if fits {
                assert!(matches!(read, Ok(true)));
            } else {
                let end = read.expect_err("less total context than requested prevents readiness");
                assert_eq!(end.reason(), "insufficient_started_context");
            }
            fill_engine_figures(snapshot, Some(&service), &NoOutput, &mut startup).await;
            finish_server(server).await;

            assert_eq!(startup.started_context, Some(context(total, 65_536)));
            assert_eq!(startup.failure, None);
            assert_eq!(
                startup.engine_figures,
                Some(EngineFigures::Basalt(BasaltFigures {
                    expert_slots: Some(2427),
                    expert_cache_bytes: Some(4_096 << 20),
                    elastic_memory: Some(true),
                    ..BasaltFigures::default()
                }))
            );
        }
    }

    #[tokio::test]
    async fn strata_distinguishes_pending_insufficient_and_known_context() {
        let snapshot = local(strata::local_model_snapshot("fixture-strata"));
        let (service, server) = serve(vec![r#"{"loaded":true,"model":"fixture-strata"}"#]).await;
        let mut startup = Startup::default();
        assert!(
            !read_controlled_context(&snapshot, &service, &NoOutput, &mut startup)
                .await
                .expect("required report is pending, not a failure")
        );
        finish_server(server).await;
        assert_eq!(startup, Startup::default());

        for (body, tokens, fits) in [
            (
                r#"{"loaded":true,"model":"fixture-strata","max_context":16384}"#,
                16_384,
                false,
            ),
            (
                r#"{"loaded":true,"model":"fixture-strata","max_context":32768}"#,
                32_768,
                true,
            ),
        ] {
            let (service, server) = serve(vec![body]).await;
            let mut session = Session::default();
            let read =
                read_controlled_context(&snapshot, &service, &NoOutput, &mut session.startup).await;
            let startup = &mut session.startup;
            fill_engine_figures(&snapshot, Some(&service), &NoOutput, startup).await;
            finish_server(server).await;

            assert_eq!(startup.started_context, Some(context(tokens, tokens)));
            assert_eq!(
                startup.engine_figures,
                Some(EngineFigures::Strata(StrataFigures {
                    reported_maximum_context_tokens: Some(tokens),
                    ..StrataFigures::default()
                }))
            );
            assert_eq!(
                startup.failure, None,
                "no engine memory refusal was observed"
            );
            if fits {
                assert!(matches!(read, Ok(true)));
            } else {
                let end = read.expect_err("less context than requested prevents readiness");
                assert_eq!(end.reason(), "insufficient_started_context");
                assert_eq!(end.outcome(), MeasurementOutcome::Failed);
                assert_eq!(session.startup_outcome(&end), StartupOutcome::Failed);
            }
        }
    }

    #[test]
    fn inconsistent_activity_indices_or_counts_are_invalid_controls() {
        let (activity, proof, load) = joint_activity();
        let verify = |proof, load: &RequestLoad| {
            activity.verify(
                proof,
                load,
                Duration::from_millis(10),
                Duration::from_millis(70),
            )
        };
        let verified = verify(proof, &load)
            .expect("valid proof")
            .expect("activity");
        assert_eq!(verified.requests[0].context_tokens, Some(100));
        assert_eq!(verified.requests[1].progress_after_tokens, 3);
        for (indices, completion, largest) in [
            ([1, 1], 40, 120),
            ([2, 1], 40, 120),
            ([1, 3], 40, 120),
            ([1, 2], 9, 120),
            ([1, 2], 40, 99),
        ] {
            let (_, mut proof, mut load) = joint_activity();
            proof.requests[0].request_index = indices[0];
            proof.requests[1].request_index = indices[1];
            load.completion_tokens = completion;
            load.largest_context_tokens = largest;
            assert!(matches!(
                verify(proof, &load),
                Err(End::Failed("invalid_activity_proof"))
            ));
        }
    }

    #[test]
    fn queued_or_stale_observations_do_not_prove_joint_activity() {
        for (before, held_since, baseline, progress) in [
            (8, 6, 62, 66),   // Before the scenario.
            (20, 16, 62, 66), // Uncertainty reaches past the opening mark.
            (18, 23, 62, 66), // Engine says the common context began after the opening mark.
            (18, 16, 60, 66), // A buffered pre-acknowledgement observation.
            (18, 16, 62, 64), // The two post-acknowledgement observations may overlap.
            (18, 16, 62, 71), // Completes after caller End.
        ] {
            let (mut activity, mut proof, load) = joint_activity();
            activity.opening.observed_since_launch_ms = before;
            proof.held_since_launch_ms = held_since;
            proof.observations.start_since_launch_ms = Some(baseline);
            proof.observations.end_since_launch_ms = Some(progress);
            assert_eq!(
                activity
                    .verify(
                        proof,
                        &load,
                        Duration::from_millis(10),
                        Duration::from_millis(70)
                    )
                    .expect("well-formed observations"),
                None
            );
        }

        let (activity, proof, mut load) = joint_activity();
        load.started += 1;
        load.cancelled = 1;
        assert_eq!(
            activity
                .verify(
                    proof,
                    &load,
                    Duration::from_millis(10),
                    Duration::from_millis(70)
                )
                .expect("ambiguous success membership"),
            None
        );
    }

    fn joint_activity() -> (MarkedActivity, AfterActivity, RequestLoad) {
        let activity = MarkedActivity {
            opening: OpeningActivity {
                source: EngineFactSource::EngineMetric,
                uncertainty: Duration::from_millis(1),
                observed_since_launch_ms: 18,
                requests: (1..=2)
                    .map(|request_index| ConcurrentRequest {
                        request_index,
                        progress_before_tokens: 2,
                        context_tokens: Some(110),
                        ..Default::default()
                    })
                    .collect(),
            },
            mark: Duration::from_millis(20),
            close_ack: Some(Duration::from_millis(60)),
        };
        let proof = AfterActivity {
            observations: LaunchTimeSpan {
                start_since_launch_ms: Some(62),
                end_since_launch_ms: Some(66),
            },
            held_since_launch_ms: 16,
            requests: (1..=2)
                .map(|request_index| ConcurrentRequest {
                    request_index,
                    progress_after_tokens: 3,
                    context_tokens: Some(100),
                    ..Default::default()
                })
                .collect(),
        };
        let load = RequestLoad {
            started: 2,
            succeeded: 2,
            most_at_once: 2,
            largest_context_tokens: 120,
            prompt_tokens: 200,
            completion_tokens: 40,
            ..Default::default()
        };
        (activity, proof, load)
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_stalled_context_read() {
        assert_context_read_interrupted("cancelled").await;
    }

    #[tokio::test]
    async fn deadline_interrupts_a_stalled_context_read() {
        assert_context_read_interrupted("deadline").await;
    }

    async fn assert_context_read_interrupted(reason: &str) {
        let snapshot = local(strata::local_model_snapshot("fixture-strata"));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("listener");
        let port = listener.local_addr().expect("bound address").port();
        let service = WorkloadServiceAccess::Loopback(loopback_endpoint(port));
        let cancellation = CancellationToken::new();
        let limit = Duration::from_secs(30);
        let mut session = Session::default();
        let end = {
            let control = control_until_interrupted(Instant::now() + limit, &cancellation, async {
                let read =
                    read_controlled_context(&snapshot, &service, &NoOutput, &mut session.startup)
                        .await;
                panic!("stalled context read finished before interruption: {read:?}");
            });
            tokio::pin!(control);
            let request = async {
                let (mut stream, _) = listener.accept().await.expect("engine connection");
                read_request(&mut stream).await;
                stream
            };
            let _stalled_connection = tokio::select! {
                end = &mut control => panic!("control finished before context was requested: {end:?}"),
                socket = real_time::bound(Duration::from_secs(2), request) => socket.expect("context request"),
            };

            if reason == "deadline" {
                tokio::time::pause();
                tokio::time::advance(limit).await;
            } else {
                cancellation.cancel();
            }
            real_time::bound(Duration::from_secs(2), control)
                .await
                .expect("interruption does not wait for the response")
        };
        assert_eq!(end.reason(), reason);
        assert_eq!(end.outcome(), MeasurementOutcome::Interrupted);
        assert_eq!(session.startup_outcome(&end), StartupOutcome::Stopped);
        assert_eq!(session.startup, Startup::default());
    }

    fn local(snapshot: ModelDeploymentSnapshot) -> ResolvedLocalModelDeploymentSnapshot {
        let Some(Source::Local(snapshot)) = snapshot.source else {
            panic!("fixture snapshot is local");
        };
        snapshot
    }

    fn context(total: u64, per_request: u64) -> StartedContext {
        StartedContext {
            total_context_tokens: Some(total),
            context_tokens_per_request: Some(per_request),
            ..StartedContext::default()
        }
    }

    async fn serve(responses: Vec<&'static str>) -> (WorkloadServiceAccess, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("listener");
        let port = listener.local_addr().expect("bound address").port();
        let server = tokio::spawn(async move {
            for body in responses {
                let (mut stream, _) = listener.accept().await.expect("engine connection");
                read_request(&mut stream).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.expect("reply");
            }
        });
        (
            WorkloadServiceAccess::Loopback(loopback_endpoint(port)),
            server,
        )
    }

    async fn finish_server(mut server: JoinHandle<()>) {
        match real_time::bound(Duration::from_secs(2), &mut server).await {
            Ok(result) => result.expect("fixture server"),
            Err(_) => {
                server.abort();
                panic!("engine did not read every fixture answer");
            }
        }
    }

    struct NoOutput;

    impl StartupOutput for NoOutput {
        fn read_page<'a>(
            &'a self,
            _query: RuntimeLogQuery,
        ) -> InferenceFuture<'a, anyhow::Result<RuntimeLogHistory>> {
            panic!("typed engine reports do not need logs")
        }
    }
}
