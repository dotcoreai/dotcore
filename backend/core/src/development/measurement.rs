//! Controls one foreground development recording.
//!
//! The launch retains custody through readiness, scenario collection and exact teardown. A caller
//! sets scenario boundaries and supplies only typed load evidence; this command sends no requests.

use std::{
    ops::Range,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use dotcore_domain::real_time;
use dotcore_proto::dotcore::{
    model::v1::ResolvedLocalModelDeploymentSnapshot,
    telemetry::record::v1::{
        ActiveLoadEvidence, CapacityPolicy, ConcurrentRequest, ControlledDevelopmentRun,
        DevelopmentLoad, DevelopmentRun, DevelopmentScenario, EngineFactSource, LaunchKey,
        LaunchLine, LaunchTimeSpan, MeasurementOutcome, MemoryLine, MemoryMethod, MemoryPeak,
        QualificationCase, QualificationSuite, QualificationVerdict, RecordLine, RequestLoad,
        ScenarioWork, Startup, StartupExtractionOutcome as Extraction, StartupOutcome,
        StartupStageKind, TimingSource, WorkloadReading, WorkloadReport, WorkloadRun,
        WorkloadScenario, WorkloadStop, record_line::Line,
    },
};
use dotcore_runtime::{
    ObservedWorkload, RuntimeLogQuery, WorkloadId, WorkloadObservation, WorkloadServiceAccess,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{
    ControlledLaunch, DevelopmentLaunchFacts, DevelopmentLaunchProgress,
    DevelopmentLoopbackEndpoint, DirectWorkloadFacade, DirectWorkloadLaunchRequest, LaunchCustody,
    OwnershipHandleFile,
    coverage::ceil_millis,
    development_endpoints, matches_handle_identity, note_ready,
    qualification::{QualificationAttempt, valid_verdict},
    sampler::{Sampler, ScenarioClose},
    telemetry,
};
use crate::{
    inference::{EngineReadiness, inference_cancellation},
    model::engine::{
        self, EngineIntegrationRegistry,
        started_context::{
            StartedContextRead, StartupOutput, check_started_context, merge_startup_figures,
            read_context_report_with_evidence,
        },
        startup_facts::{StartupFactsDiagnostics, read_startup_diagnostics},
    },
    sizing_fit::safe_custom_argument_tokens,
    telemetry::{
        FileTelemetrySink, new_record_id, record_day,
        workload::{self, Reason},
    },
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
        work: Option<ScenarioWork>,
        active_proof: Option<AfterActivity>,
    },

    /// Ends a planned window with one bounded row per scheduled request.
    EndWorkload {
        number: u32,
        observed: RequestLoad,
        report: WorkloadReport,
        active_proof: Option<AfterActivity>,
    },

    /// Ends a single-request qualification window with the caller's typed checks.
    EndCase {
        number: u32,
        observed: RequestLoad,
        outcome: MeasurementOutcome,
        work: Option<ScenarioWork>,
        verdict: QualificationVerdict,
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
        work: Option<ScenarioWork>,
        observations: LaunchTimeSpan,
        held_since_launch_ms: u64,
        requests: Vec<ConcurrentRequest>,
    ) -> Self {
        Self::End {
            number,
            observed,
            outcome,
            work,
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
    pub observations: LaunchTimeSpan,
    pub held_since_launch_ms: u64,
    pub requests: Vec<ConcurrentRequest>,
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
    pub startup_outcome: Option<StartupOutcome>,
    pub session_outcome: MeasurementOutcome,
    pub session_reason: &'static str,
    pub launch_record_id: Option<String>,
    pub launch_key: Option<LaunchKey>,
    pub scenario_records: Vec<ScenarioReceipt>,
    pub scenarios: usize,
    pub cleanup_confirmed: bool,
    pub preflight: Option<WorkloadReading>,
}

/// One scenario in a confirmed publication. Its outcome is independent of the session outcome.
pub struct ScenarioReceipt {
    pub number: u32,
    pub record_id: String,
    pub outcome: MeasurementOutcome,
}

struct Publication {
    path: PathBuf,
    id: String,
    key: LaunchKey,
    scenarios: Vec<ScenarioReceipt>,
}

impl DirectWorkloadFacade {
    /// Records an exact transient launch and the disjoint load windows the caller defines.
    pub async fn measure(
        &self,
        request: DirectWorkloadLaunchRequest,
        control: ControlledMeasurement,
    ) -> MeasurementResult {
        self.measure_with_attempt(request, control, None).await
    }

    /// Records a controlled launch, optionally bound to a predeclared qualification attempt.
    pub async fn measure_with_attempt(
        &self,
        request: DirectWorkloadLaunchRequest,
        control: ControlledMeasurement,
        attempt: Option<QualificationAttempt>,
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
        let mut session = Session {
            attempt,
            ..Default::default()
        };
        let mut cause = if !(20..=50).contains(&interval_ms) {
            End::Failed("invalid_interval")
        } else if session.planned().is_some_and(|plan| {
            interval_ms != u64::from(plan.attempt.interval_ms)
                || capacity_comparison.is_some()
                || !request.configuration.custom_argument_tokens.is_empty()
        }) {
            End::Failed("settings_mismatch")
        } else if capacity_comparison == Some(CapacityPolicy::Unspecified) {
            End::Failed("invalid_capacity_comparison")
        } else {
            let launch_cancel = if session.planned().is_some() {
                cancellation.child_token()
            } else {
                CancellationToken::new()
            };
            let mut launch = Box::pin(self.launch_owned(
                request,
                launch_cancel.clone(),
                DevelopmentLaunchProgress::default(),
                &mut custody,
                Some(ControlledLaunch {
                    planned: session.planned(),
                    deadline,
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
                Ok(Err(super::DirectWorkloadLaunchError::Withheld(reason))) => match reason {
                    Reason::Cancelled => End::Interrupted("cancelled"),
                    Reason::Deadline => End::Interrupted("deadline"),
                    Reason::ProvenanceMismatch => End::Failed("provenance_mismatch"),
                    Reason::SettingsMismatch => End::Failed("settings_mismatch"),
                    Reason::ReadingMissing => End::Failed("reading_missing"),
                    Reason::ReadingStale => End::Failed("reading_stale"),
                    Reason::Pressure => End::Failed("pressure"),
                    Reason::Reserve => End::Failed("reserve"),
                    _ => End::Failed("launch_failed"),
                },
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
            let startup_end = real_time::wall_now();
            session.close_open(sampler, cause.outcome());
            let memory_method = sampler.finish(&mut session.startup);
            if session.ready_since.is_none()
                && real_time::bound(
                    FACTS_TIMEOUT,
                    self.fill_failed_startup_facts(
                        handle.handle(),
                        startup_log_window(sampler.started_at, startup_end),
                        &mut session.startup,
                    ),
                )
                .await
                .is_err()
            {
                apply_facts(
                    &mut session.startup,
                    StartupFactsDiagnostics::unavailable(Extraction::Timeout),
                );
            }
            session.startup.outcome = session.startup_outcome(&cause).into();
            launch_record = Some(controlled_launch(
                handle.handle(),
                sampler.started_at,
                memory_method,
                &mut session.startup,
            ));
        }
        let session_outcome = cause.outcome();
        let session_reason = cause.reason();
        let startup_outcome = launch_record
            .as_ref()
            .and_then(|launch| launch.startup.as_ref())
            .map(Startup::outcome);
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
        let preflight = custody.preflight;
        let mut launch_record_id = None;
        let mut launch_key = None;
        let mut scenario_records = Vec::new();
        if let (Some(mut launch), Some(sampler), Some(handle)) =
            (launch_record, &custody.sampler, &custody.handle)
        {
            let mut controlled = ControlledDevelopmentRun {
                outcome: cause.outcome().into(),
                end_since_launch_ms: cleanup_confirmed.then(|| sampler.elapsed()),
                capacity_decision: custody.capacity_decision.take(),
                session_outcome: session_outcome.into(),
                cleanup_confirmed: Some(cleanup_confirmed),
                ..Default::default()
            };
            if let Some(plan) = session.planned() {
                workload::attach_run(
                    &mut controlled,
                    WorkloadRun {
                        identity: Some(plan.identity.clone()),
                        outcome: cause.outcome().into(),
                        session_outcome: session_outcome.into(),
                        preflight,
                    },
                );
            } else if let Some(attempt) = session.attempt.take() {
                controlled.set_suite(QualificationSuite::ChatV1);
                controlled.attempt_id = Some(attempt.id);
            }
            launch.development = Some(DevelopmentRun {
                controlled: Some(controlled),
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
                    let sink = FileTelemetrySink::new(directory);
                    let _ = sent.send(write_records(key, launch, session.scenarios, |line| {
                        Ok(sink.append(line, &day)?)
                    }));
                });
            if writer.is_ok()
                && let Ok(Ok(Ok(publication))) = real_time::bound(RECORD_TIMEOUT, saved).await
            {
                record_path = Some(publication.path);
                launch_record_id = Some(publication.id);
                launch_key = Some(publication.key);
                scenario_records = publication.scenarios;
            } else {
                cause = End::Failed("recording_unconfirmed");
            }
        }
        MeasurementResult {
            outcome: cause.outcome(),
            reason: cause.reason(),
            record_path,
            startup_outcome,
            session_outcome,
            session_reason,
            launch_record_id,
            launch_key,
            scenario_records,
            scenarios,
            cleanup_confirmed,
            preflight,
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
                attempt = real_time::bound(
                    PROBE_TIMEOUT,
                    sampler.observe(
                        StartupStageKind::ReadinessProbe,
                        self.check_ready(handle.handle(), &facts.workload_id),
                    ),
                ) => {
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
                    read = sampler.observe(
                        StartupStageKind::ContextVerification,
                        read_controlled_context(snapshot, &service.access, &output, &mut session.startup),
                    ) => {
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
        let ready_at = real_time::wall_now();
        session.ready_since = Some(sampler.note_ready());
        note_ready(handle);
        tokio::select! {
            biased;
            control = input.recv() => return before_ready(control),
            () = async {
                // Capture startup facts before publishing access to caller traffic.
                let (_, _) = tokio::join!(
                    sampler.sample_ready(),
                    self.fill_ready_figures(
                        handle.handle(),
                        &observed,
                        startup_log_window(sampler.started_at, ready_at),
                        &mut session.startup,
                    ),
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
                    MeasurementEvent::Began(number, ceil_millis(session.began_at))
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
                Some(Some(
                    end @ (MeasurementControl::End { .. }
                    | MeasurementControl::EndCase { .. }
                    | MeasurementControl::EndWorkload { .. }),
                )) => {
                    let report = match end {
                        MeasurementControl::End {
                            number,
                            observed,
                            outcome,
                            work,
                            active_proof,
                        } => EndReport {
                            number,
                            observed,
                            outcome,
                            work,
                            proof: active_proof,
                            verdict: None,
                            report: None,
                        },
                        MeasurementControl::EndCase {
                            number,
                            observed,
                            outcome,
                            work,
                            verdict,
                        } => EndReport {
                            number,
                            observed,
                            outcome,
                            work,
                            proof: None,
                            verdict: Some(verdict),
                            report: None,
                        },
                        MeasurementControl::EndWorkload {
                            number,
                            observed,
                            report,
                            active_proof,
                        } => EndReport {
                            number,
                            observed,
                            work: None,
                            proof: active_proof,
                            verdict: None,
                            outcome: if matches!(
                                report.stop(),
                                WorkloadStop::Deadline | WorkloadStop::Cancelled
                            ) {
                                MeasurementOutcome::Interrupted
                            } else {
                                // A settled caller can close normally even when the answer was wrong.
                                MeasurementOutcome::Finished
                            },
                            report: Some(report),
                        },
                        _ => unreachable!(),
                    };
                    let number = report.number;
                    let outcome = report.outcome;
                    let (drain, verified) = match session.accept_end(sampler, deadline, report) {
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
                    if !session.can_finish() {
                        return End::Failed("invalid_control");
                    }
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

    /// Collects optional figures during the controlled readiness handoff. Live replies must come
    /// from the same running process while the caller still has no access to send load.
    pub(super) async fn fill_ready_figures(
        &self,
        handle: &super::DevelopmentOwnershipHandle,
        ready: &ObservedWorkload,
        log_window: Range<SystemTime>,
        startup: &mut Startup,
    ) {
        let Some(snapshot) = handle.launch_snapshot.as_ref() else {
            apply_facts(
                startup,
                StartupFactsDiagnostics::unavailable(Extraction::Unavailable),
            );
            return;
        };
        let registry = EngineIntegrationRegistry::local_engines();
        let live = ready
            .host_process
            .as_ref()
            .filter(|process| Some(process.process_id) == handle.process_id)
            .and_then(|_| engine::http_service(ready))
            .and_then(|service| registry.reported_figures(snapshot, &service.access));
        let logs = registry
            .startup_fact_extractor(snapshot)
            .is_some_and(|extractor| {
                startup.engine_figures.is_none() || extractor.requires_complete_history()
            });
        if live.is_none() && !logs {
            apply_facts(
                startup,
                StartupFactsDiagnostics::unavailable(Extraction::Unsupported),
            );
            return;
        }

        let read = async {
            self.verify_ready_start(handle, ready).await?;
            let live = if let Some(read) = live {
                read.await
            } else {
                None
            };
            let facts = if logs {
                let output = super::DevelopmentWorkloadOutput {
                    runtime: self.runtime.as_ref(),
                    workload_id: &ready.workload_id,
                };
                read_logged_facts(snapshot, &output, log_window).await
            } else {
                StartupFactsDiagnostics::unavailable(Extraction::Unsupported)
            };
            self.verify_ready_start(handle, ready).await?;
            Ok::<_, Extraction>((live, facts))
        };
        match real_time::bound(FACTS_TIMEOUT, read).await {
            Ok(Ok((live, facts))) => {
                startup.engine_figures = merge_startup_figures(startup.engine_figures.take(), live);
                apply_facts(startup, facts);
            }
            Ok(Err(reason)) => apply_facts(startup, StartupFactsDiagnostics::unavailable(reason)),
            Err(_) => apply_facts(
                startup,
                StartupFactsDiagnostics::unavailable(Extraction::Timeout),
            ),
        }
    }

    async fn verify_ready_start(
        &self,
        handle: &super::DevelopmentOwnershipHandle,
        ready: &ObservedWorkload,
    ) -> Result<(), Extraction> {
        match self
            .prove_runtime_identity(handle)
            .await
            .map_err(identity_error)?
        {
            Some((WorkloadObservation::Running(current), process))
                if current == *ready && process.process_id == handle.process_id =>
            {
                Ok(())
            }
            _ => Err(Extraction::IdentityMismatch),
        }
    }

    async fn fill_failed_startup_facts(
        &self,
        handle: &super::DevelopmentOwnershipHandle,
        log_window: Range<SystemTime>,
        startup: &mut Startup,
    ) {
        let Some(snapshot) = handle.launch_snapshot.as_ref() else {
            apply_facts(
                startup,
                StartupFactsDiagnostics::unavailable(Extraction::Unavailable),
            );
            return;
        };
        let (observation, process) = match self.prove_runtime_identity(handle).await {
            Ok(Some(proof)) => proof,
            other => {
                let reason = other.err().map_or(Extraction::Unavailable, identity_error);
                apply_facts(startup, StartupFactsDiagnostics::unavailable(reason));
                return;
            }
        };
        if let WorkloadObservation::Stopped {
            exit_status,
            out_of_memory_killed,
            ..
        } = &observation
        {
            let refusal = self.startup_refusal(snapshot, &process.workload_id).await;
            startup.failure = Some(crate::model::realizer::startup_failure(
                *exit_status,
                *out_of_memory_killed,
                refusal.as_ref(),
            ));
        }

        // Dated startup output can be read after failure; a live metric then is not a Ready fact.
        let output = super::DevelopmentWorkloadOutput {
            runtime: self.runtime.as_ref(),
            workload_id: &process.workload_id,
        };
        let facts = read_logged_facts(snapshot, &output, log_window).await;
        if facts.read.is_some() || !facts.stages.is_empty() {
            match self.prove_runtime_identity(handle).await {
                Ok(Some((current, _))) if current == observation => {}
                other => {
                    let reason = other
                        .err()
                        .map_or(Extraction::IdentityMismatch, identity_error);
                    apply_facts(startup, StartupFactsDiagnostics::unavailable(reason));
                    return;
                }
            }
        }
        apply_facts(startup, facts);
    }
}

struct EndReport {
    number: u32,
    observed: RequestLoad,
    outcome: MeasurementOutcome,
    work: Option<ScenarioWork>,
    proof: Option<AfterActivity>,
    verdict: Option<QualificationVerdict>,
    report: Option<WorkloadReport>,
}

#[derive(Default)]
struct Session {
    attempt: Option<QualificationAttempt>,
    ready_since: Option<u64>,
    startup: Startup,
    open: Option<DevelopmentScenario>,
    began_at: Duration,
    activity: Option<MarkedActivity>,
    pending_peak: Option<MemoryPeak>,
    scenarios: Vec<MemoryLine>,
}

impl Session {
    fn planned(&self) -> Option<&super::qualification::PlannedLaunch> {
        self.attempt.as_ref()?.planned.as_deref()
    }

    fn stopped(&self) -> bool {
        self.scenarios
            .last()
            .and_then(|line| line.scenario.as_ref())
            .and_then(|s| s.workload.as_ref())
            .is_some_and(|w| w.result() != MeasurementOutcome::Finished)
    }

    fn can_finish(&self) -> bool {
        self.planned().is_none_or(|plan| {
            self.stopped() || self.scenarios.len() == plan.attempt.scenarios.len()
        })
    }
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
            || self.stopped()
            || self.planned().is_some_and(|plan| {
                plan.attempt
                    .scenarios
                    .get(self.scenarios.len())
                    .is_none_or(|s| s.requested != requested)
            })
        {
            return false;
        }
        self.began_at = sampler.begin();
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
        EndReport {
            number,
            work,
            observed,
            outcome,
            proof,
            verdict,
            report,
        }: EndReport,
    ) -> Result<(Option<ScenarioClose<'a>>, Option<ActiveLoadEvidence>), End> {
        if !self.matches_open(number) {
            return Err(End::Failed("invalid_end"));
        }
        let finished = outcome == MeasurementOutcome::Finished;
        if !matches!(
            outcome,
            MeasurementOutcome::Finished
                | MeasurementOutcome::Failed
                | MeasurementOutcome::Interrupted
        ) || !valid_load(&observed, outcome)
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
            .map_or_else(|| sampler.elapsed_exact(), ScenarioClose::received_exact);
        if work.as_ref().is_some_and(|work| {
            !valid_work(
                work,
                &observed,
                ceil_millis(received.saturating_sub(self.began_at)),
            )
        }) {
            return Err(End::Failed("invalid_scenario_work"));
        }

        if self.planned().is_some() != report.is_some()
            || (self.attempt.is_some() && self.planned().is_none()) != verdict.is_some()
            || verdict.as_ref().is_some_and(|value| {
                !self.accepts_case(value.case())
                    || !valid_verdict(value, &observed, received.saturating_sub(self.began_at))
            })
        {
            return Err(End::Failed("invalid_verdict"));
        }

        let verified = if let Some(proof) = proof {
            let activity = self
                .activity
                .as_ref()
                .ok_or(End::Failed("invalid_activity_proof"))?;
            activity.verify(proof, &observed, self.began_at, received)?
        } else {
            None
        };

        let workload = match (self.planned(), report) {
            (Some(plan), Some(report)) => {
                let elapsed = received.saturating_sub(self.began_at).as_micros();
                let result = plan.attempt.scenarios[self.scenarios.len()]
                    .validate_report(
                        &report,
                        &observed,
                        u64::try_from(elapsed).unwrap_or(u64::MAX),
                    )
                    .map_err(|_| End::Failed("invalid_end"))?;
                Some(WorkloadScenario {
                    identity: Some(plan.identity.clone()),
                    result: result.into(),
                    report: Some(report),
                    ..Default::default()
                })
            }
            _ => None,
        };
        let scenario = self.open.as_mut().expect("open scenario");
        scenario.observed = Some(observed);
        scenario.end_received_since_launch_ms = Some(
            drain
                .as_ref()
                .map_or_else(|| ceil_millis(received), ScenarioClose::received_ms),
        );
        scenario.work = work;
        scenario.verdict = verdict;
        scenario.workload = workload;
        Ok((drain, verified))
    }

    fn accepts_case(&self, case: QualificationCase) -> bool {
        use QualificationCase::*;

        let mut previous = self
            .scenarios
            .iter()
            .filter_map(|memory| Some(memory.scenario.as_ref()?.verdict.as_ref()?.case()));
        if previous.clone().any(|seen| seen == case) {
            return false;
        }
        match case {
            StreamOne => previous.next_back() == Some(StreamWarmup),
            StreamTwo => previous.next_back() == Some(StreamOne),
            StreamThree => previous.next_back() == Some(StreamTwo),
            _ => true,
        }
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
        if let Some(plan) = self.planned() {
            let mut window = scenario
                .workload
                .take()
                .unwrap_or_else(|| WorkloadScenario {
                    identity: Some(plan.identity.clone()),
                    result: MeasurementOutcome::Unknown.into(),
                    ..Default::default()
                });
            window.set_closure(outcome);
            workload::attach_scenario(&mut scenario, window);
        } else {
            scenario.set_outcome(outcome);
        }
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
        let total_tokens =
            u128::from(observed.prompt_tokens) + u128::from(observed.completion_tokens);
        let context_exceeds_total = [before, after].iter().any(|requests| {
            requests
                .iter()
                .map(|request| u128::from(request.context_tokens.unwrap_or_default()))
                .sum::<u128>()
                > total_tokens
        });
        if requests.len() > observed.most_at_once as usize
            || requests.len() > observed.succeeded as usize
            || progress > u128::from(observed.completion_tokens)
            || context_exceeds_total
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
            || before + uncertainty >= self.mark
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
    let (read, evidence) =
        read_context_report_with_evidence(&registry, snapshot, service, output).await;
    if matches!(read, StartedContextRead::Refused(_)) {
        return Err(End::Failed("serving_slots_mismatch"));
    }
    let StartedContextRead::Started {
        context,
        engine_figures,
    } = read
    else {
        return Ok(false);
    };
    startup.started_context = evidence;
    startup.engine_figures = engine_figures;
    if let Some(context) = context
        && check_started_context(snapshot, context).is_err()
    {
        // A smaller context shows the launch fell short, but does not identify why.
        return Err(End::InsufficientStartedContext);
    }
    Ok(true)
}

fn identity_error(error: super::DirectWorkloadTeardownError) -> Extraction {
    if matches!(error, super::DirectWorkloadTeardownError::Runtime(_)) {
        Extraction::Unavailable
    } else {
        Extraction::IdentityMismatch
    }
}

fn apply_facts(startup: &mut Startup, facts: StartupFactsDiagnostics) {
    if let Some(read) = facts.read {
        startup.engine_figures =
            merge_startup_figures(startup.engine_figures.take(), Some(read.extracted.facts));
    }
    let diagnostics = startup
        .evidence
        .get_or_insert_default()
        .diagnostics
        .get_or_insert_default();
    diagnostics.extraction = facts.extraction.into();
    diagnostics.stages.extend(facts.stages);
}

async fn read_logged_facts(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    output: &dyn StartupOutput,
    window: Range<SystemTime>,
) -> StartupFactsDiagnostics {
    let registry = EngineIntegrationRegistry::local_engines();
    let Some(extractor) = registry.startup_fact_extractor(snapshot) else {
        return StartupFactsDiagnostics::unavailable(Extraction::Unsupported);
    };
    let version = snapshot
        .engine_artifact
        .as_ref()
        .map_or("", |engine| engine.engine_version.as_str());
    read_startup_diagnostics(extractor, version, |query| {
        let window = &window;
        async move {
            let before = query
                .before_timestamp()
                .unwrap_or(window.end)
                .min(window.end);
            let query = if extractor.requires_complete_history() {
                RuntimeLogQuery::startup_before(before)
            } else {
                RuntimeLogQuery::new(query.maximum_entries(), Some(before))
                    .map_err(|_| Extraction::Unavailable)?
            };
            let mut history = output
                .read_page(query)
                .await
                .map_err(|_| Extraction::Unavailable)?;
            history
                .entries
                .retain(|entry| window.contains(&entry.timestamp));
            Ok(history)
        }
    })
    .await
}

fn startup_log_window(started_at: u64, end: SystemTime) -> Range<SystemTime> {
    UNIX_EPOCH + Duration::from_millis(started_at)..end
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
        && load.drafts.as_ref().is_none_or(|draft| {
            load.started > 0
                && draft.accepted_tokens <= draft.proposed_tokens
                && draft.accepted_tokens <= load.completion_tokens
        })
        && (load.started > 0 || (load.prompt_tokens == 0 && load.completion_tokens == 0))
        && load.largest_context_tokens <= load.prompt_tokens.saturating_add(load.completion_tokens)
}

fn valid_work(work: &ScenarioWork, load: &RequestLoad, load_ms: u64) -> bool {
    let has_work = work.uncached_prompt_tokens.is_some()
        || work.processed_images.is_some()
        || work.visual_tokens.is_some();
    let has_timing = work.prefill_ms.is_some() || work.decode_ms.is_some();
    let work_source_matches = match EngineFactSource::try_from(work.work_source) {
        Ok(EngineFactSource::Unspecified) => !has_work,
        Ok(_) => has_work,
        Err(_) => false,
    };
    let timing_source_matches = match TimingSource::try_from(work.timing_source) {
        Ok(TimingSource::Unspecified) => !has_timing,
        Ok(TimingSource::Engine | TimingSource::DirectCaller) => has_timing,
        _ => false,
    };
    (has_work || has_timing)
        && load.succeeded > 0
        && work_source_matches
        && timing_source_matches
        && work.uncached_prompt_tokens.is_none_or(|tokens| tokens <= load.prompt_tokens)
        && !(work.processed_images == Some(0) && work.visual_tokens.is_some_and(|tokens| tokens > 0))
        // Only a fully successful load makes timing comparable to the reported token totals.
        && (!has_timing || load.started == load.succeeded)
        && work.prefill_ms.is_none_or(|ms| ms <= load_ms)
        && work.decode_ms.is_none_or(|ms| ms <= load_ms && load.completion_tokens > 0)
}

fn controlled_launch(
    handle: &super::DevelopmentOwnershipHandle,
    started_at: u64,
    memory_method: Option<MemoryMethod>,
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
    LaunchLine {
        started_at_unix_ms: Some(started_at),
        eligibility: Some(telemetry::eligibility()),
        build: handle.build.clone(),
        inputs: Some(inputs),
        machine: handle.machine.clone(),
        memory_method,
        startup: Some(std::mem::take(startup)),
        development: None,
        workload_instance_id: String::new(),
    }
}

fn write_records(
    key: LaunchKey,
    launch: LaunchLine,
    scenarios: Vec<MemoryLine>,
    mut append: impl FnMut(&RecordLine) -> anyhow::Result<PathBuf>,
) -> anyhow::Result<Publication> {
    let mut receipts = Vec::with_capacity(scenarios.len());
    let line = |line| RecordLine {
        record_id: new_record_id(),
        key: Some(key.clone()),
        line: Some(line),
    };
    // Commit completion last. If a scenario append fails, its predecessors remain readable but
    // cannot be admitted as sizing evidence without their controlled launch line.
    for memory in scenarios {
        let scenario = memory
            .scenario
            .as_ref()
            .context("missing controlled scenario")?;
        let number = scenario.number;
        let outcome = scenario
            .workload
            .as_ref()
            .map_or_else(|| scenario.outcome(), WorkloadScenario::result);
        let record = line(Line::Memory(memory));
        append(&record).context("append controlled scenario record")?;
        receipts.push(ScenarioReceipt {
            number,
            outcome,
            record_id: record.record_id,
        });
    }
    let launch = line(Line::Launch(launch));
    let path = append(&launch).context("append controlled launch record")?;
    Ok(Publication {
        path,
        id: launch.record_id,
        key,
        scenarios: receipts,
    })
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{
        model::v1::{ModelDeploymentSnapshot, model_deployment_snapshot::Source},
        telemetry::record::v1::{
            BasaltFigures, ContextValueSource, StartedContext, StrataFigures,
            startup::EngineFigures,
        },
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
    fn qualification_rejects_duplicate_cases_and_skipped_stream_boundaries() {
        use QualificationCase::*;

        let mut session = Session::default();
        assert!(!session.accepts_case(StreamOne));
        for case in [Answer, StreamWarmup, StreamOne, StreamTwo, StreamThree] {
            assert!(session.accepts_case(case));
            if case == StreamWarmup {
                assert!(!session.accepts_case(StreamThree));
            }
            session.scenarios.push(MemoryLine {
                scenario: Some(DevelopmentScenario {
                    verdict: Some(QualificationVerdict {
                        case: case.into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
            assert!(!session.accepts_case(case));
        }
    }

    #[test]
    fn partial_scenario_or_launch_append_never_yields_a_receipt() {
        for fail_at in 0..3 {
            let mut written = Vec::new();
            let result = write_records(
                LaunchKey::default(),
                LaunchLine::default(),
                (1..=2)
                    .map(|number| MemoryLine {
                        scenario: Some(DevelopmentScenario {
                            number,
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .collect(),
                |line| {
                    if written.len() == fail_at {
                        anyhow::bail!("injected failure");
                    }
                    written.push(line.clone());
                    Ok(PathBuf::new())
                },
            );
            assert!(result.is_err());
            assert_eq!(written.len(), fail_at);
            assert!(
                written
                    .iter()
                    .all(|line| matches!(line.line, Some(Line::Memory(_))))
            );
        }
    }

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
            let line = controlled_launch(&handle, 100, None, &mut Startup::default());
            let inputs = line.inputs.expect("launch inputs");

            assert_eq!(
                inputs.custom_argument_tokens, recorded,
                "{kind:?} {tokens:?}"
            );
            assert_eq!(inputs.launch_argument_tokens, Vec::<String>::new());
        }
    }

    #[tokio::test]
    async fn startup_output_cannot_supply_figures_from_before_launch_or_after_ready() {
        use dotcore_proto::dotcore::telemetry::record::v1::LlamaCppFigures;
        use dotcore_runtime::{RuntimeLogEntry, RuntimeLogSource, RuntimeLogStreamKind};

        struct Output(RuntimeLogHistory, SystemTime);

        impl StartupOutput for Output {
            fn read_page(
                &self,
                query: RuntimeLogQuery,
            ) -> InferenceFuture<'_, anyhow::Result<RuntimeLogHistory>> {
                assert_eq!(query, RuntimeLogQuery::startup_before(self.1));
                Box::pin(std::future::ready(Ok(self.0.clone())))
            }
        }

        let mut snapshot = local(dotcore_domain::test_support::model::local_model_snapshot(
            "fixture",
        ));
        snapshot.engine_artifact.as_mut().unwrap().engine_version = "b12977".into();
        let at = |secs| UNIX_EPOCH + Duration::from_secs(secs);
        let window = at(10)..at(12) + Duration::from_millis(1);
        for (timestamp, expected) in [
            (at(9), None),
            (at(11), Some(49)),
            (at(12), Some(49)),
            (window.end, None),
            (at(13), None),
        ] {
            let entry = |line: &str| RuntimeLogEntry {
                source: RuntimeLogSource {
                    name: "fixture".to_owned(),
                    label: "fixture".to_owned(),
                },
                timestamp,
                stream: RuntimeLogStreamKind::Stderr,
                content: line.as_bytes().to_vec(),
                truncated: false,
            };
            let mut output = Output(
                RuntimeLogHistory {
                    entries: vec![
                        entry("srv    load_model: loading model 'model.gguf'"),
                        entry("load_tensors: offloaded 49/49 layers to GPU"),
                        entry("srv  server_run_i: model loaded"),
                    ],
                    has_older_output: false,
                    candidate_budget_truncated: false,
                },
                window.end,
            );
            let facts = read_logged_facts(&snapshot, &output, window.clone()).await;
            assert_eq!(
                facts.extraction,
                if expected.is_some() {
                    Extraction::Complete
                } else {
                    Extraction::Missing
                }
            );
            assert_eq!(
                facts.stages.iter().map(|s| s.kind()).collect::<Vec<_>>(),
                if expected.is_some() {
                    vec![StartupStageKind::MainLoad, StartupStageKind::EngineReady]
                } else {
                    Vec::new()
                }
            );
            assert_eq!(
                facts.read.map(|read| read.extracted.facts),
                expected.map(|count| EngineFigures::LlamaCpp(LlamaCppFigures {
                    extractor_version: 2,
                    layers_on_gpu: Some(count),
                    layer_count: Some(count),
                })),
            );

            if expected.is_some() {
                for (older, budget, line) in [
                    (true, false, false),
                    (false, true, false),
                    (false, false, true),
                ] {
                    output.0.has_older_output = older;
                    output.0.candidate_budget_truncated = budget;
                    output.0.entries[0].truncated = line;
                    let facts = read_logged_facts(&snapshot, &output, window.clone()).await;
                    assert_eq!(facts.extraction, Extraction::Truncated);
                    assert!(facts.stages.is_empty());
                    assert_eq!(facts.read, None);
                }
            }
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

        for (snapshot, responses, total, total_source, fits) in [
            (
                &bounded,
                vec![HEALTH, METRICS],
                262_144,
                ContextValueSource::Derived,
                true,
            ),
            (
                &elastic,
                vec![HEALTH, STATUS, METRICS],
                540_672,
                ContextValueSource::EngineReported,
                true,
            ),
            (
                &elastic,
                vec![HEALTH, r#"{"context":{"elastic_kv_ceiling":32768}}"#],
                32_768,
                ContextValueSource::EngineReported,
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
            if fits
                && let Some(figures) =
                    EngineIntegrationRegistry::local_engines().reported_figures(snapshot, &service)
            {
                startup.engine_figures =
                    merge_startup_figures(startup.engine_figures, figures.await);
            }
            finish_server(server).await;

            assert_eq!(
                startup.started_context,
                Some(context(total, 65_536, total_source))
            );
            assert_eq!(startup.failure, None);
            assert_eq!(
                startup.engine_figures,
                fits.then_some(EngineFigures::Basalt(BasaltFigures {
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
            finish_server(server).await;

            assert_eq!(
                startup.started_context,
                Some(context(tokens, tokens, ContextValueSource::Derived))
            );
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
    fn work_and_timing_require_observed_counts_and_provenance() {
        let load = RequestLoad {
            started: 2,
            succeeded: 2,
            prompt_tokens: 200,
            completion_tokens: 40,
            ..Default::default()
        };
        let work = ScenarioWork {
            uncached_prompt_tokens: Some(120),
            processed_images: Some(0),
            visual_tokens: Some(0),
            work_source: EngineFactSource::EngineResponseUsage.into(),
            timing_source: TimingSource::Engine.into(),
            prefill_ms: Some(0),
            decode_ms: Some(25),
        };
        assert!(valid_work(&work, &load, 25));
        assert!(valid_work(
            &ScenarioWork {
                uncached_prompt_tokens: Some(0),
                decode_ms: None,
                timing_source: TimingSource::DirectCaller.into(),
                ..work
            },
            &load,
            25
        ));
        for invalid in [
            ScenarioWork::default(),
            ScenarioWork {
                work_source: 1234,
                ..work
            },
            ScenarioWork {
                work_source: EngineFactSource::Unspecified.into(),
                ..work
            },
            ScenarioWork {
                uncached_prompt_tokens: Some(201),
                ..work
            },
            ScenarioWork {
                visual_tokens: Some(1),
                ..work
            },
            ScenarioWork {
                timing_source: TimingSource::Router.into(),
                ..work
            },
            ScenarioWork {
                timing_source: TimingSource::Unspecified.into(),
                ..work
            },
            ScenarioWork {
                decode_ms: Some(26),
                ..work
            },
            ScenarioWork {
                prefill_ms: None,
                decode_ms: None,
                ..work
            },
        ] {
            assert!(!valid_work(&invalid, &load, 25), "{invalid:?}");
        }
        let mut failed = load;
        failed.succeeded = 0;
        assert!(!valid_work(&work, &failed, 25));
        let partial = RequestLoad {
            succeeded: 1,
            other_errors: 1,
            ..load
        };
        assert!(!valid_work(&work, &partial, 25));
        assert!(valid_work(
            &ScenarioWork {
                prefill_ms: None,
                decode_ms: None,
                timing_source: TimingSource::Unspecified.into(),
                ..work
            },
            &partial,
            25
        ));
    }

    #[test]
    fn draft_usage_preserves_absence_and_rejects_impossible_counts() {
        use dotcore_proto::dotcore::telemetry::record::v1::DraftCounts;

        let mut load = RequestLoad {
            started: 1,
            succeeded: 1,
            most_at_once: 1,
            completion_tokens: 4,
            ..Default::default()
        };
        for (drafts, valid) in [
            (None, true),
            (Some(DraftCounts::default()), true),
            (
                Some(DraftCounts {
                    proposed_tokens: 8,
                    accepted_tokens: 4,
                }),
                true,
            ),
            (
                Some(DraftCounts {
                    proposed_tokens: 3,
                    accepted_tokens: 4,
                }),
                false,
            ),
            (
                Some(DraftCounts {
                    proposed_tokens: 8,
                    accepted_tokens: 5,
                }),
                false,
            ),
        ] {
            load.drafts = drafts;
            assert_eq!(valid_load(&load, MeasurementOutcome::Finished), valid);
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
        for (indices, prompt, completion, largest) in [
            ([1, 1], 200, 40, 120),
            ([2, 1], 200, 40, 120),
            ([1, 3], 200, 40, 120),
            ([1, 2], 220, 9, 120),
            ([1, 2], 200, 40, 99),
            ([1, 2], 150, 40, 120),
        ] {
            let (_, mut proof, mut load) = joint_activity();
            proof.requests[0].request_index = indices[0];
            proof.requests[1].request_index = indices[1];
            load.prompt_tokens = prompt;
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
            (19, 16, 62, 66), // Uncertainty reaches the opening mark.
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

    fn context(total: u64, per_request: u64, total_source: ContextValueSource) -> StartedContext {
        StartedContext {
            total_context_tokens: Some(total),
            context_tokens_per_request: Some(per_request),
            total_source: total_source.into(),
            per_request_source: ContextValueSource::EngineReported.into(),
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
