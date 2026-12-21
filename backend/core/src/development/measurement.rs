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
use dotcore_proto::dotcore::telemetry::record::v1::{
    AttributedScope, ControlledDevelopmentRun, DevelopmentLoad, DevelopmentRun,
    DevelopmentScenario, HostMemoryMethod, LaunchLine, MeasurementOutcome, MemoryLine,
    MemoryMethod, RecordLine, RequestLoad, StartedContext, Startup, StartupOutcome,
    record_line::Line,
};
use dotcore_runtime::{ObservedWorkload, WorkloadId, WorkloadObservation};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{
    DevelopmentLaunchFacts, DevelopmentLaunchProgress, DevelopmentLoopbackEndpoint,
    DirectWorkloadFacade, DirectWorkloadLaunchRequest, LaunchCustody, OwnershipHandleFile,
    development_endpoints, matches_handle_identity, note_ready, sampler::Sampler, telemetry,
};
use crate::{
    hardware::memory_reading::HostScope,
    inference::{EngineReadiness, inference_cancellation},
    model::engine::{self, EngineIntegrationRegistry, started_context::StartedContextRead},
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
}

/// A typed request to change the active measurement window.
#[derive(Debug)]
pub enum MeasurementControl {
    Begin {
        number: u32,
        requested: DevelopmentLoad,
    },

    End {
        number: u32,
        observed: RequestLoad,
        outcome: MeasurementOutcome,
    },

    Finish,
}

/// A boundary or endpoint published only after it has been observed or applied.
#[derive(Debug)]
pub enum MeasurementEvent {
    Ready(Vec<DevelopmentLoopbackEndpoint>),

    Began(u32),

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
        } else {
            let launch_cancel = CancellationToken::new();
            let mut launch = Box::pin(self.launch_owned(
                request,
                launch_cancel.clone(),
                DevelopmentLaunchProgress::default(),
                &mut custody,
                Some(interval_ms),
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
                    tokio::select! {
                        biased;
                        end = interrupted(deadline, &cancellation) => end,
                        end = self.control_windows(handle, sampler, &mut session, facts, &mut input, &output) => end,
                    }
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
            session.startup.outcome = if session.ready_since.is_some() {
                StartupOutcome::Ready
            } else if session.startup.failure.is_some() {
                StartupOutcome::Failed
            } else if matches!(cause, End::Interrupted(_)) {
                StartupOutcome::Stopped
            } else {
                StartupOutcome::Unknown
            }
            .into();
            launch_record = Some(controlled_launch(
                handle.handle(),
                sampler,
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
        input: &mut mpsc::Receiver<Option<MeasurementControl>>,
        output: &mpsc::Sender<(MeasurementEvent, oneshot::Sender<()>)>,
    ) -> End {
        let observed = loop {
            tokio::select! {
                biased;
                control = input.recv() => return before_ready(control),
                attempt = real_time::bound(PROBE_TIMEOUT, self.check_ready(handle.handle(), &facts.workload_id)) => {
                    match attempt {
                        Ok(Ok(Some(workload))) => break workload,
                        Ok(Err(end)) => return end,
                        _ => {}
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
            };
            let event = match control {
                Some(Some(MeasurementControl::Begin { number, requested })) => {
                    if !session.begin(sampler, number, requested) {
                        return End::Failed("invalid_begin");
                    }
                    MeasurementEvent::Began(number)
                }
                Some(Some(MeasurementControl::End {
                    number,
                    observed,
                    outcome,
                })) => {
                    if !session.end(sampler, number, observed, outcome) {
                        return End::Failed("invalid_end");
                    }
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
            if publish(output, event).await.is_err() {
                return End::Interrupted("output_closed");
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
        {
            let refusal = self.startup_refusal(snapshot, &process.workload_id).await;
            session.startup.failure = Some(crate::model::realizer::startup_failure(
                exit_status,
                out_of_memory_killed,
                refusal.as_ref(),
            ));
        }
        let figures = self.engine_startup_facts(handle, &process.workload_id);
        let context = async {
            let WorkloadObservation::Running(workload) = observation else {
                return None;
            };
            session.ready_since?;
            let service = engine::http_service(&workload)?;
            let registry = EngineIntegrationRegistry::local_engines();
            let output = super::DevelopmentWorkloadOutput {
                runtime: self.runtime.as_ref(),
                workload_id: &process.workload_id,
            };
            match engine::started_context::read_started_context(
                &registry,
                snapshot,
                &service.access,
                &output,
            )
            .await
            {
                Ok(StartedContextRead::Started { context, .. }) => {
                    context.map(|context| StartedContext {
                        total_context_tokens: context.total_context_tokens,
                        context_tokens_per_request: context.context_tokens_per_request,
                    })
                }
                _ => None,
            }
        };
        // Commit the independent facts as they arrive so a slow extractor cannot hide the other.
        tokio::join!(
            async {
                session.startup.engine_figures = figures.await.ok().flatten();
            },
            async {
                session.startup.started_context = context.await;
            }
        );
    }
}

#[derive(Default)]
struct Session {
    ready_since: Option<u64>,
    startup: Startup,
    open: Option<DevelopmentScenario>,
    scenarios: Vec<MemoryLine>,
}

impl Session {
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
        self.open = Some(DevelopmentScenario {
            number,
            requested: Some(requested),
            ..DevelopmentScenario::default()
        });
        true
    }

    fn end(
        &mut self,
        sampler: &Sampler,
        number: u32,
        observed: RequestLoad,
        outcome: MeasurementOutcome,
    ) -> bool {
        if self
            .open
            .as_ref()
            .is_none_or(|scenario| scenario.number != number)
            || !matches!(
                outcome,
                MeasurementOutcome::Finished
                    | MeasurementOutcome::Failed
                    | MeasurementOutcome::Interrupted
            )
            || !valid_load(&observed, outcome)
        {
            return false;
        }
        self.open.as_mut().expect("open scenario").observed = Some(observed);
        self.close_open(sampler, outcome);
        true
    }

    fn close_open(&mut self, sampler: &Sampler, outcome: MeasurementOutcome) {
        if let Some(mut scenario) = self.open.take() {
            scenario.outcome = outcome.into();
            self.scenarios.push(MemoryLine {
                hour_since_ready: 0,
                peak: Some(sampler.end(outcome == MeasurementOutcome::Finished)),
                stop: None,
                scenario: Some(scenario),
            });
        }
    }
}

#[derive(Debug)]
enum End {
    Finished,

    Interrupted(&'static str),

    Failed(&'static str),
}

impl End {
    fn outcome(&self) -> MeasurementOutcome {
        match self {
            Self::Finished => MeasurementOutcome::Finished,
            Self::Interrupted(_) => MeasurementOutcome::Interrupted,
            Self::Failed(_) => MeasurementOutcome::Failed,
        }
    }

    fn reason(&self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Interrupted(reason) | Self::Failed(reason) => reason,
        }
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
    sampler: &Sampler,
    startup: &mut Startup,
) -> LaunchLine {
    let mut inputs = handle.launch_inputs.clone();
    // Arbitrary launch tokens can carry operator content even after secret masking. The controlled
    // evidence needs declared identities and typed settings only.
    if !inputs.custom_argument_tokens.is_empty() {
        inputs.custom_argument_tokens = vec!["<omitted>".to_owned()];
    }
    inputs.launch_argument_tokens.clear();
    let (host, gpu_scope) = match sampler.host_scope {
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
        started_at_unix_ms: Some(sampler.started_at),
        eligibility: Some(telemetry::eligibility()),
        build: handle.build.clone(),
        inputs: Some(inputs),
        machine: handle.machine.clone(),
        memory_method: Some(MemoryMethod {
            host: host.into(),
            gpu_scope: gpu_scope.into(),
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
