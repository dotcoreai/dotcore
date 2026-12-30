//! JSON line control for a foreground development measurement.
//!
//! The command publishes readiness and scenario acknowledgments only after they can be flushed.
//! Blocking stdin or stdout never holds custody or delays cleanup past its deadline.

use std::{
    io,
    os::fd::RawFd,
    process::ExitCode,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use clap::Args;
use dotcore::development::{
    ControlledMeasurement, MeasurementControl, MeasurementEvent, MeasurementResult,
    QualificationAttempt,
};
use dotcore::telemetry::workload;
use dotcore_domain::real_time;
use dotcore_proto::dotcore::telemetry::record::v1::{
    CapacityPolicy, CheckOutcome, ConcurrentRequest, DevelopmentLoad, EngineFactSource,
    LaunchTimeSpan, MeasurementOutcome, QualificationCase, QualificationVerdict, RequestLoad,
    ScenarioWork,
};
use serde::{
    Deserialize,
    de::{self, DeserializeOwned},
};
use serde_json::{Map, Value, json};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;

use super::{FORMAT_VERSION, LaunchArgs, WorkloadCommandError, launch_request};
use crate::RootPathArgs;

const MAXIMUM_LINE_BYTES: usize = 4096;
const INPUT_QUEUE: usize = 8;
const IO_POLL_MILLIS: libc::c_int = 100;
const TERMINAL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Args)]
#[command(
    after_long_help = r#"Wait for the ready event on stdout before sending controls. Send one JSON object per line on stdin:
  {"command":"begin","number":1,"requested":{"contextTokens":4096,"parallelRequests":2}}
  {"command":"end","number":1,"observed":{"started":2,"succeeded":2,"mostAtOnce":2,"largestContextTokens":4096,"promptTokens":"8000","completionTokens":"192"},"outcome":"finished"}
  {"command":"finish"}

Number scenarios from 1 without gaps. Send your own requests only after began. Wait for ended before the next begin or finish.

Sizing needs uninterrupted memory readings and successful requests. The largest single request (prompt plus completion tokens) and the peak number of requests in flight must each reach the requested target. Report actual counts using protobuf JSON field names. No request content is accepted.

End may include scenario work, for example "work":{"uncachedPromptTokens":"2400","workSource":"ENGINE_FACT_SOURCE_ENGINE_RESPONSE_USAGE","decodeMs":"22","timingSource":"TIMING_SOURCE_ENGINE"}. Report observed totals over all applicable successful requests, never submitted images or resolved settings. Omit unobserved facts; report zero only when observed. Timings describe elapsed spans, not sums across concurrent requests. Include both draft counts under observed.drafts only when reported.
Optional engine-backed activity:
  {"command":"open_activity","number":1,"source":"engine_status","timingUncertaintyMs":1,"observedSinceLaunchMs":100,"requests":[{"requestIndex":1,"progressBeforeTokens":2,"contextTokens":4096}]}
  {"command":"close_activity","number":1}
Wait for activity_opened and activity_closed before sending the next control. Use the monotonic launch offsets in the acknowledgements to align engine observations, including transport delay in your timing uncertainty. Only send a source that verifies the same executing requests and their continuously held context. Queued requests, buffered responses and final token counts alone are not evidence.

After activity_closed is received, take a fresh scoped engine observation and then observe new progress. Include both times and the start of the continuously held context in End's optional activity field:
  {"baselineSinceLaunchMs":200,"observedSinceLaunchMs":250,"heldSinceLaunchMs":80,"requests":[{"requestIndex":1,"progressAfterTokens":3,"contextTokens":4096}]}
Use ordered, one-based local request indices. Omit the activity controls if you cannot establish these facts. The full window still records closing samples separately.

For chat-v1, predeclare a fresh random attempt ID and the expected cases before launch. End each single-request case with a verdict, for example "verdict":{"case":"QUALIFICATION_CASE_ANSWER","answerMatch":"CHECK_OUTCOME_PASS"}. Use CHECK_OUTCOME_PASS, FAIL, UNSUPPORTED or UNOBSERVED with the same prefix. Report actual request counts even on a failed check. Without a request, send an empty observed object and only unsupported or unobserved checks.
Cases (QUALIFICATION_CASE_ prefix): ANSWER needs answerMatch; THINKING_OFF also needs thinkingControl; THINKING_ON needs both plus reasoningSeparated; TOOL needs toolParsed and argumentsMatch; REFUSAL needs expectedRefusal for an invalid request.
For STREAM_WARMUP then STREAM_ONE, STREAM_TWO and STREAM_THREE, use "timing":{"source":"TIMING_SOURCE_DIRECT_CALLER","firstContentUs":"90000","finishUs":"585000","remainingTokens":99} inside verdict on success. Measure from send to first nonempty answer content and to stream completion. Use the reported completion count less one (100-token limit).

Finish emits a terminal result after cleanup and recording. Check session, cleanup and publication separately. Only a confirmed publication identifies the launch key and scenario records. A finished session does not imply passing checks."#
)]
pub(super) struct MeasureArgs {
    #[command(flatten)]
    launch: LaunchArgs,

    /// Versioned qualification fixtures. Requires a fresh predeclared attempt ID.
    #[arg(long, requires = "attempt_id", value_parser = ["chat-v1","workload-v1"])]
    suite: Option<String>,

    /// Random nonzero 128-bit qualification identifier in 32 lowercase hex digits.
    #[arg(long, requires = "suite", value_parser = parse_attempt)]
    attempt_id: Option<String>,

    /// Complete immutable inventory of planned launches.
    #[arg(
        long,
        requires = "suite",
        required_if_eq("suite", "workload-v1"),
        requires = "plan_digest"
    )]
    plan: Option<std::path::PathBuf>,

    /// Canonical digest of that inventory, checked before preparation.
    #[arg(long, requires = "plan", conflicts_with = "capacity_comparison")]
    plan_digest: Option<String>,

    /// Deadline for launch and load, excluding bounded cleanup and record publication.
    #[arg(long, default_value_t = 300_000, value_parser = clap::value_parser!(u64).range(1..=3_600_000))]
    duration_ms: u64,

    /// Scheduled time between memory readings.
    #[arg(long, default_value_t = 25, value_parser = clap::value_parser!(u64).range(20..=50))]
    interval_ms: u64,

    /// Record inputs for a local capacity comparison, not a product offer. Use total to compare
    /// against total memory. A free-now comparison also needs competing claims, which this command
    /// cannot read; the record leaves them unknown.
    #[arg(long, value_parser = parse_capacity_policy)]
    capacity_comparison: Option<CapacityPolicy>,
}

fn parse_attempt(value: &str) -> Result<String, &'static str> {
    QualificationAttempt::chat_v1(value)
        .map(|_| value.to_owned())
        .ok_or("expected a nonzero random ID in 32 lowercase hex digits")
}

fn parse_capacity_policy(value: &str) -> Result<CapacityPolicy, &'static str> {
    match value {
        "free-now" => Ok(CapacityPolicy::FreeNow),
        "total" => Ok(CapacityPolicy::Total),
        _ => Err("use free-now or total"),
    }
}

/// Resolves a planned identity before opening any runtime or preparing model artifacts.
async fn qualification(
    paths: &RootPathArgs,
    args: &MeasureArgs,
) -> Result<Option<QualificationAttempt>, &'static str> {
    use tokio::io::AsyncReadExt;
    if args.suite.as_deref() != Some("workload-v1") {
        if args.plan.is_some() || args.plan_digest.is_some() {
            return Err("invalid_control");
        }
        return Ok(args
            .attempt_id
            .as_deref()
            .and_then(QualificationAttempt::chat_v1));
    }
    let id = args.attempt_id.as_deref().ok_or("invalid_control")?;
    let digest = args.plan_digest.as_deref().ok_or("invalid_control")?;
    let path = args.plan.as_ref().ok_or("invalid_control")?;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| "preparation_failed")?;
    let mut bytes = Vec::new();
    file.take(workload::MAX_PLAN_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "preparation_failed")?;
    let plan = workload::Plan::parse(&bytes).map_err(|_| "invalid_control")?;
    let attempt =
        QualificationAttempt::workload_v1(&plan, id, digest).map_err(|_| "provenance_mismatch")?;
    let row = plan
        .attempts
        .iter()
        .find(|row| row.attempt_id == id)
        .ok_or("invalid_control")?;
    let (revision, bundled) = crate::config::workload_provenance();
    let master = paths.master_catalog().map_err(|_| "provenance_mismatch")?;
    if revision.as_deref() != Some(plan.node_revision.as_str())
        || plan.catalog_revision != plan.node_revision
        || plan.assessment_revision != plan.node_revision
        || bundled.as_ref() != Some(&master)
        || args.launch.common.development_catalog.is_some()
        || args.launch.common.development_source.is_some()
    {
        return Err("provenance_mismatch");
    }
    if args.duration_ms != u64::from(row.duration_ms)
        || args.interval_ms != u64::from(row.interval_ms)
        || !args.launch.matches_plan(id, &row.expected)
    {
        return Err("settings_mismatch");
    }
    Ok(Some(attempt))
}

pub(super) async fn measure(paths: &RootPathArgs, args: MeasureArgs) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(args.duration_ms);
    let cancellation = CancellationToken::new();
    let finished = CancellationToken::new();
    let signals = register_signals(cancellation.clone()).context("register measurement signals")?;
    let (controls, mut input) = mpsc::channel(INPUT_QUEUE);
    let (events, output) = mpsc::channel(1);
    let (writer, writes) = mpsc::channel(1);
    let output_thread = std::thread::Builder::new()
        .name("measurement-stdout".to_owned())
        .spawn(move || {
            write_events(libc::STDOUT_FILENO, writes);
        });
    if output_thread.is_err() {
        signals.abort();
        return Err(WorkloadCommandError {
            exit_code: ExitCode::FAILURE,
        }
        .into());
    }
    let planned = args.suite.as_deref() == Some("workload-v1");
    let stop_reading = finished.clone();
    let output_closed = cancellation.clone();
    let reader = std::thread::Builder::new()
        .name("measurement-stdin".to_owned())
        .spawn(move || {
            read_controls(
                planned,
                libc::STDIN_FILENO,
                libc::STDOUT_FILENO,
                controls,
                stop_reading,
                output_closed,
            );
        });
    let forwarding = tokio::spawn(forward_boundaries(output, writer.clone()));
    let interval_ms = args.interval_ms;
    let capacity_comparison = args.capacity_comparison;
    let prep = async {
        let attempt = qualification(paths, &args).await?;
        let directory = paths
            .telemetry_dir()
            .ok()
            .flatten()
            .ok_or("preparation_failed")?;
        let (facade, request) = launch_request(paths, args.launch).await.map_err(|error| {
            if !planned {
                eprintln!("Could not prepare measurement: {error:#}");
            }
            "preparation_failed"
        })?;
        Ok::<_, &'static str>((directory, facade, request, attempt))
    };
    let mut recovery_handle = None;
    let result = if reader.is_err() {
        early(MeasurementOutcome::Failed, "input_unavailable")
    } else {
        let prepared = tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(early(MeasurementOutcome::Interrupted, "cancelled")),
            () = real_time::pause(deadline.saturating_duration_since(Instant::now())) => Err(early(MeasurementOutcome::Interrupted, "deadline")),
            command = input.recv() => Err(match command {
                None => early(MeasurementOutcome::Interrupted, "input_closed"),
                Some(None) => early(MeasurementOutcome::Failed, "invalid_control"),
                Some(Some(_)) => early(MeasurementOutcome::Failed, "engine_not_ready"),
            }),
            result = prep => result.map_err(|reason|early(MeasurementOutcome::Failed,reason)),
        };
        match prepared {
            Err(result) => result,
            Ok((directory, facade, request, attempt)) => {
                recovery_handle = Some(request.handle_path.clone());
                facade
                    .measure_with_attempt(
                        request,
                        ControlledMeasurement {
                            interval_ms,
                            capacity_comparison,
                            deadline,
                            directory,
                            input,
                            output: events,
                            cancellation,
                        },
                        attempt,
                    )
                    .await
            }
        }
    };
    finished.cancel();
    // Stop forwarding new boundaries before sending the terminal result to the same writer.
    forwarding.abort();
    let _ = forwarding.await;
    let (flushed, ack) = oneshot::channel();
    let terminal = terminal_event(&result, recovery_handle.as_deref());
    let wrote = matches!(
        real_time::bound(TERMINAL_WRITE_TIMEOUT, async {
            writer.send((terminal, flushed)).await.ok()?;
            ack.await.ok()
        })
        .await,
        Ok(Some(()))
    );
    signals.abort();
    match result.outcome {
        MeasurementOutcome::Finished if wrote => Ok(()),
        MeasurementOutcome::Interrupted => Err(WorkloadCommandError {
            exit_code: ExitCode::from(130),
        }
        .into()),
        _ => Err(WorkloadCommandError {
            exit_code: ExitCode::FAILURE,
        }
        .into()),
    }
}

fn terminal_event(result: &MeasurementResult, recovery_handle: Option<&std::path::Path>) -> Value {
    let outcome = |value| match value {
        MeasurementOutcome::Finished => "finished",
        MeasurementOutcome::Interrupted => "interrupted",
        MeasurementOutcome::Failed => "failed",
        _ => "unknown",
    };
    let mut event = envelope(
        "terminal",
        json!({
            "outcome": outcome(result.outcome),
            "reason": result.reason,
            "startup_outcome": result.startup_outcome,
            "session_outcome": outcome(result.session_outcome),
            "session_reason": result.session_reason,
            "publication_confirmed": result.launch_key.is_some(),
            "launch_key": result.launch_key,
            "scenario_records": result.scenario_records.iter().map(|receipt| json!({
                "number": receipt.number,
                "record_id": receipt.record_id,
                "outcome": outcome(receipt.outcome),
            })).collect::<Vec<_>>(),
            "record_path": result.record_path,
            "launch_record_id": result.launch_record_id,
            "scenarios": result.scenarios,
            "cleanup_confirmed": result.cleanup_confirmed,
            "handle": recovery_handle,
        }),
    );
    if let Some(reading) = result.preflight {
        let mut value = json!(reading);
        if let Some(pressure) = value.get_mut("pressure") {
            *pressure = json!(
                reading
                    .pressure()
                    .as_str_name()
                    .trim_start_matches("WORKLOAD_PRESSURE_")
                    .to_ascii_lowercase()
            );
        }
        event["payload"]["preflight"] = value;
    }
    event
}

fn register_signals(cancellation: CancellationToken) -> io::Result<tokio::task::JoinHandle<()>> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
            _ = hangup.recv() => {},
        }
        cancellation.cancel();
    }))
}

async fn forward_boundaries(
    mut events: mpsc::Receiver<(MeasurementEvent, oneshot::Sender<()>)>,
    writer: mpsc::Sender<(Value, oneshot::Sender<()>)>,
) {
    while let Some((event, ack)) = events.recv().await {
        let line = match event {
            MeasurementEvent::Ready(endpoints) => envelope(
                "ready",
                json!({"loopback_endpoints": endpoints.iter().map(|endpoint| json!({
                "port_name": endpoint.port_name, "host": endpoint.host, "host_port": endpoint.host_port,
            })).collect::<Vec<_>>() }),
            ),
            MeasurementEvent::Began(number, offset) => envelope(
                "began",
                json!({"number": number, "since_launch_ms": offset}),
            ),
            MeasurementEvent::ActivityOpened(number, offset) => envelope(
                "activity_opened",
                json!({"number": number, "since_launch_ms": offset}),
            ),
            MeasurementEvent::ActivityClosed(number, offset) => envelope(
                "activity_closed",
                json!({"number": number, "since_launch_ms": offset}),
            ),
            MeasurementEvent::Ended(number) => envelope("ended", json!({"number": number})),
        };
        if writer.send((line, ack)).await.is_err() {
            break;
        }
    }
}

fn envelope(event: &str, payload: Value) -> Value {
    json!({"format_version": FORMAT_VERSION, "operation": "measure", "event": event, "payload": payload})
}

fn early(outcome: MeasurementOutcome, reason: &'static str) -> MeasurementResult {
    MeasurementResult {
        outcome,
        reason,
        record_path: None,
        startup_outcome: None,
        session_outcome: outcome,
        session_reason: reason,
        launch_record_id: None,
        launch_key: None,
        scenario_records: Vec::new(),
        scenarios: 0,
        cleanup_confirmed: true,
        preflight: None,
    }
}

fn write_events(fd: RawFd, mut events: mpsc::Receiver<(Value, oneshot::Sender<()>)>) {
    while let Some((line, flushed)) = events.blocking_recv() {
        let bytes = format!("{line}\n");
        // Write directly to the descriptor: a blocked pipe may not hold the process stdout lock.
        if write_line(fd, bytes.as_bytes()).is_err() {
            return;
        }
        let _ = flushed.send(());
    }
}

fn write_line(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: `bytes` addresses `bytes.len()` readable bytes for the duration of the call.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written > 0 {
            bytes = &bytes[written as usize..];
        } else if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        } else {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn read_controls(
    planned: bool,
    stdin: RawFd,
    stdout: RawFd,
    input: mpsc::Sender<Option<MeasurementControl>>,
    finished: CancellationToken,
    cancellation: CancellationToken,
) {
    let mut descriptors = [
        libc::pollfd {
            fd: stdin,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stdout,
            // macOS needs an explicit hangup watch. Watching writability would spin on an idle pipe.
            events: libc::POLLHUP,
            revents: 0,
        },
    ];
    let limit = if planned {
        workload::MAX_END_BYTES
    } else {
        MAXIMUM_LINE_BYTES
    };
    let mut pending = Vec::with_capacity(limit);
    let mut buffer = [0_u8; 1024];
    while !finished.is_cancelled() && !cancellation.is_cancelled() {
        // SAFETY: the descriptor array remains writable for the duration of the call.
        let available = unsafe {
            libc::poll(
                descriptors.as_mut_ptr(),
                descriptors.len() as libc::nfds_t,
                IO_POLL_MILLIS,
            )
        };
        if available < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let _ = input.blocking_send(None);
            return;
        }
        if descriptors[1].revents != 0 {
            cancellation.cancel();
            return;
        }
        if descriptors[0].revents == 0 {
            continue;
        }
        // SAFETY: `buffer` has `buffer.len()` writable bytes for the duration of the call.
        let read = unsafe { libc::read(stdin, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if read <= 0 {
            if read < 0 || !pending.is_empty() {
                let _ = input.blocking_send(None);
            }
            return;
        }
        for &byte in &buffer[..read as usize] {
            if byte == b'\n' {
                let command = if planned {
                    parse_planned_control(&pending)
                } else {
                    parse_control(&pending)
                };
                if command.is_none() || input.blocking_send(command).is_err() {
                    let _ = input.blocking_send(None);
                    return;
                }
                pending.clear();
            } else if pending.len() == limit {
                let _ = input.blocking_send(None);
                return;
            } else {
                pending.push(byte);
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Wire {
    Begin {
        number: u32,
        requested: ControlFields,
    },

    OpenActivity {
        number: u32,
        source: WireActivitySource,
        #[serde(rename = "timingUncertaintyMs")]
        timing_uncertainty_ms: u32,
        #[serde(rename = "observedSinceLaunchMs")]
        observed_since_launch_ms: u64,
        requests: Vec<WireOpeningRequest>,
    },

    CloseActivity {
        number: u32,
    },

    End {
        number: u32,
        observed: ControlFields,
        outcome: WireOutcome,
        #[serde(default, deserialize_with = "present")]
        work: Option<ControlFields>,
        #[serde(default, deserialize_with = "present")]
        activity: Option<WireActivityProof>,
        #[serde(default, deserialize_with = "present")]
        verdict: Option<ControlFields>,
    },

    Finish {},
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireOutcome {
    Finished,

    Interrupted,

    Failed,
}

#[derive(Deserialize)]
enum WireActivitySource {
    #[serde(rename = "engine_status")]
    Status,

    #[serde(rename = "engine_metric")]
    Metric,

    #[serde(rename = "engine_diagnostic")]
    Diagnostic,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WireOpeningRequest {
    request_index: u32,
    progress_before_tokens: u64,
    context_tokens: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WireActivityProof {
    baseline_since_launch_ms: u64,
    observed_since_launch_ms: u64,
    held_since_launch_ms: u64,
    requests: Vec<WireAfterRequest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WireAfterRequest {
    request_index: u32,
    progress_after_tokens: u64,
    context_tokens: u64,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

fn bounded_requests(len: usize) -> Option<()> {
    (1..=MeasurementControl::MAXIMUM_ACTIVITY_REQUESTS)
        .contains(&len)
        .then_some(())
}

// Decode directly from bytes: a buffered internally tagged enum loses access to the raw
// report, whose duplicate fields must be rejected before protobuf JSON normalization.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlannedEnd<'a> {
    command: &'a str,
    number: u32,
    observed: ControlFields,
    #[serde(borrow)]
    report: &'a serde_json::value::RawValue,
    #[serde(default, deserialize_with = "present")]
    activity: Option<WireActivityProof>,
}

fn parse_planned_control(line: &[u8]) -> Option<MeasurementControl> {
    if line.len() > workload::MAX_END_BYTES {
        return None;
    }
    if let Ok(PlannedEnd {
        command: "end_workload",
        number,
        observed,
        report,
        activity,
    }) = serde_json::from_slice(line)
    {
        let observed = control_fields(observed, |key, value| match key {
            "started" | "succeeded" | "cancelled" | "memoryRefused" | "otherErrors"
            | "rejected" | "mostAtOnce" => value.is_u64(),
            "promptTokens" | "completionTokens" | "largestContextTokens" => {
                value.is_string() && control_unsigned(value)
            }
            _ => false,
        })?;
        return Some(MeasurementControl::EndWorkload {
            number,
            observed,
            report: workload::parse_report(report.get().as_bytes()).ok()?,
            active_proof: match activity {
                Some(proof) => Some(proof.checked()?),
                None => None,
            },
        });
    }
    match parse_control(line)? {
        control @ (MeasurementControl::Begin { .. }
        | MeasurementControl::OpenActivity { .. }
        | MeasurementControl::CloseActivity { .. }
        | MeasurementControl::Finish) => Some(control),
        _ => None,
    }
}

impl WireActivityProof {
    fn checked(self) -> Option<dotcore::development::AfterActivity> {
        bounded_requests(self.requests.len())?;
        Some(dotcore::development::AfterActivity {
            observations: LaunchTimeSpan {
                start_since_launch_ms: Some(self.baseline_since_launch_ms),
                end_since_launch_ms: Some(self.observed_since_launch_ms),
            },
            held_since_launch_ms: self.held_since_launch_ms,
            requests: self
                .requests
                .into_iter()
                .map(|request| ConcurrentRequest {
                    request_index: request.request_index,
                    progress_after_tokens: request.progress_after_tokens,
                    context_tokens: Some(request.context_tokens),
                    ..Default::default()
                })
                .collect(),
        })
    }
}

fn parse_control(line: &[u8]) -> Option<MeasurementControl> {
    if line.len() > MAXIMUM_LINE_BYTES {
        return None;
    }
    match serde_json::from_slice(line).ok()? {
        Wire::Begin { number, requested } => Some(MeasurementControl::Begin {
            number,
            requested: numeric_fields::<DevelopmentLoad>(
                requested,
                &["contextTokens", "parallelRequests"],
                false,
            )?,
        }),
        Wire::OpenActivity {
            number,
            source,
            timing_uncertainty_ms,
            observed_since_launch_ms,
            requests,
        } => {
            bounded_requests(requests.len())?;
            Some(MeasurementControl::OpenActivity {
                number,
                source: match source {
                    WireActivitySource::Status => EngineFactSource::EngineStatus,
                    WireActivitySource::Metric => EngineFactSource::EngineMetric,
                    WireActivitySource::Diagnostic => EngineFactSource::EngineDiagnostic,
                },
                timing_uncertainty_ms,
                observed_since_launch_ms,
                requests: requests
                    .into_iter()
                    .map(|request| ConcurrentRequest {
                        request_index: request.request_index,
                        progress_before_tokens: request.progress_before_tokens,
                        context_tokens: Some(request.context_tokens),
                        ..ConcurrentRequest::default()
                    })
                    .collect(),
            })
        }
        Wire::CloseActivity { number } => Some(MeasurementControl::CloseActivity { number }),
        Wire::End {
            number,
            observed,
            outcome,
            work,
            activity,
            verdict,
        } => {
            let observed = numeric_fields::<RequestLoad>(
                observed,
                &[
                    "started",
                    "succeeded",
                    "cancelled",
                    "memoryRefused",
                    "otherErrors",
                    "rejected",
                    "timedOutWaiting",
                    "mostAtOnce",
                    "largestContextTokens",
                    "promptTokens",
                    "completionTokens",
                ],
                true,
            )?;
            let outcome = match outcome {
                WireOutcome::Finished => MeasurementOutcome::Finished,
                WireOutcome::Interrupted => MeasurementOutcome::Interrupted,
                WireOutcome::Failed => MeasurementOutcome::Failed,
            };
            let work = match work {
                Some(raw) => Some(work_fields(raw)?),
                None => None,
            };
            if let Some(raw) = verdict {
                if activity.is_some() {
                    return None;
                }
                Some(MeasurementControl::EndCase {
                    number,
                    observed,
                    outcome,
                    work,
                    verdict: verdict_fields(raw)?,
                })
            } else if let Some(activity) = activity {
                Some(MeasurementControl::End {
                    number,
                    observed,
                    outcome,
                    work,
                    active_proof: Some(activity.checked()?),
                })
            } else {
                Some(MeasurementControl::End {
                    number,
                    observed,
                    outcome,
                    work,
                    active_proof: None,
                })
            }
        }
        Wire::Finish {} => Some(MeasurementControl::Finish),
    }
}

fn numeric_fields<T: DeserializeOwned>(
    fields: ControlFields,
    allowed: &[&str],
    drafts: bool,
) -> Option<T> {
    control_fields(fields, |key, field| {
        if key == "drafts" && drafts {
            field.as_object().is_some_and(|counts| {
                ["proposedTokens", "acceptedTokens"]
                    .iter()
                    .all(|name| counts.get(*name).is_some_and(control_unsigned))
                    && counts.len() == 2
            })
        } else {
            allowed.contains(&key) && control_unsigned(field)
        }
    })
}

fn verdict_fields(fields: ControlFields) -> Option<QualificationVerdict> {
    control_fields(fields, |key, field| match key {
        "case" => field
            .as_str()
            .and_then(QualificationCase::from_str_name)
            .is_some_and(|case| case != QualificationCase::Unspecified),
        "answerMatch" | "reasoningSeparated" | "thinkingControl" | "toolParsed"
        | "argumentsMatch" | "expectedRefusal" => field
            .as_str()
            .and_then(CheckOutcome::from_str_name)
            .is_some_and(|outcome| outcome != CheckOutcome::Unspecified),
        "timing" => field.as_object().is_some_and(|timing| {
            timing.len() == 4
                && timing.get("source").and_then(Value::as_str)
                    == Some("TIMING_SOURCE_DIRECT_CALLER")
                && ["firstContentUs", "finishUs", "remainingTokens"]
                    .iter()
                    .all(|key| timing.get(*key).is_some_and(control_unsigned))
        }),
        _ => false,
    })
}

fn work_fields(fields: ControlFields) -> Option<ScenarioWork> {
    control_fields(fields, |key, field| match key {
        "uncachedPromptTokens" | "processedImages" | "visualTokens" | "prefillMs" | "decodeMs" => {
            control_unsigned(field)
        }
        "workSource" => matches!(
            field.as_str(),
            Some(
                "ENGINE_FACT_SOURCE_ENGINE_STATUS"
                    | "ENGINE_FACT_SOURCE_ENGINE_METRIC"
                    | "ENGINE_FACT_SOURCE_ENGINE_DIAGNOSTIC"
                    | "ENGINE_FACT_SOURCE_ENGINE_RESPONSE_USAGE"
            ),
        ),
        "timingSource" => matches!(
            field.as_str(),
            Some("TIMING_SOURCE_ENGINE" | "TIMING_SOURCE_DIRECT_CALLER"),
        ),
        _ => false,
    })
}

fn control_unsigned(value: &Value) -> bool {
    value.is_u64()
        || value.as_str().is_some_and(|text| {
            text.bytes().all(|byte| byte.is_ascii_digit()) && text.parse::<u64>().is_ok()
        })
}

fn control_fields<T: DeserializeOwned>(
    fields: ControlFields,
    allowed: impl Fn(&str, &Value) -> bool,
) -> Option<T> {
    // The record reader tolerates future fields, but controls may send only approved evidence.
    if !fields.0.iter().all(|(key, value)| allowed(key, value)) {
        return None;
    }
    serde_json::from_value(Value::Object(fields.0)).ok()
}

struct ControlFields(Map<String, Value>);

impl<'de> Deserialize<'de> for ControlFields {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;

        impl<'de> de::Visitor<'de> for Object {
            type Value = ControlFields;

            fn expecting(&self, format: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                format.write_str("an object containing control evidence")
            }

            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut entries: A,
            ) -> Result<Self::Value, A::Error> {
                let mut fields = Map::new();
                while let Some((name, value)) = entries.next_entry::<String, ControlField>()? {
                    let value = match value {
                        ControlField::Number(number) => Value::from(number),
                        ControlField::Text(text) => Value::String(text),
                        ControlField::Object(object) => Value::Object(object.0),
                    };
                    if fields.insert(name, value).is_some() {
                        return Err(de::Error::custom("duplicate control evidence field"));
                    }
                }
                Ok(ControlFields(fields))
            }
        }

        deserializer.deserialize_map(Object)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ControlField {
    Number(u64),

    Text(String),

    Object(ControlFields),
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        os::fd::AsRawFd,
    };

    use super::*;

    #[test]
    fn terminal_preserves_exact_ids_and_never_infers_publication_from_a_path() {
        use dotcore::development::ScenarioReceipt;
        use dotcore_proto::dotcore::telemetry::record::v1::{LaunchKey, StartupOutcome};

        let mut result = early(MeasurementOutcome::Failed, "recording_unconfirmed");
        result.record_path = Some("day.jsonl".into());
        let payload = &terminal_event(&result, None)["payload"];
        assert_eq!(payload["publication_confirmed"], false);
        assert_eq!(payload["launch_key"], Value::Null);
        assert_eq!(payload["scenario_records"], json!([]));

        result.launch_key = Some(LaunchKey {
            deployment_id: "workload".to_owned(),
            lifecycle_generation: u64::MAX,
            engine_start: 1,
        });
        result.launch_record_id = Some("launch".to_owned());
        result.startup_outcome = Some(StartupOutcome::Ready);
        result.session_outcome = MeasurementOutcome::Interrupted;
        result.session_reason = "cancelled";
        result.cleanup_confirmed = false;
        result.reason = "cleanup_unconfirmed";
        result.scenarios = 1;
        result.scenario_records.push(ScenarioReceipt {
            number: 1,
            record_id: "scenario".to_owned(),
            outcome: MeasurementOutcome::Failed,
        });
        let payload = &terminal_event(&result, None)["payload"];
        assert_eq!(
            payload["launch_key"],
            json!({
                "deploymentId": "workload", "lifecycleGeneration": u64::MAX.to_string(), "engineStart": "1",
            })
        );
        assert_eq!(payload["publication_confirmed"], true);
        assert_eq!(payload["launch_record_id"], "launch");
        assert_eq!(
            payload["scenario_records"],
            json!([{"number": 1, "record_id": "scenario", "outcome": "failed"}])
        );
        assert_eq!(payload["startup_outcome"], "STARTUP_OUTCOME_READY");
        assert_eq!(payload["session_outcome"], "interrupted");
        assert_eq!(payload["cleanup_confirmed"], false);
    }

    #[test]
    fn qualification_controls_reject_unknown_fields_values_and_private_payloads() {
        let control = |verdict: &str| {
            let line = format!(
                r#"{{"command":"end","number":1,"outcome":"finished","observed":{{"started":1,"succeeded":1,"mostAtOnce":1}},"verdict":{verdict}}}"#
            );
            parse_control(line.as_bytes())
        };
        let valid = r#"{"case":"QUALIFICATION_CASE_ANSWER","answerMatch":"CHECK_OUTCOME_PASS"}"#;
        assert!(matches!(
            control(valid),
            Some(MeasurementControl::EndCase { .. })
        ));
        for invalid in [
            valid.replace("ANSWER", "PRIVATE_SENTINEL"),
            valid.replace("CHECK_OUTCOME_PASS", "PRIVATE_SENTINEL"),
            valid.replace("\"CHECK_OUTCOME_PASS\"", "1"),
            valid.replace('}', r#","prompt":"PRIVATE_SENTINEL"}"#),
            valid.replace('}', r#","answerMatch":"CHECK_OUTCOME_FAIL"}"#),
            valid.replace('}', r#","timing":{"content":"PRIVATE_SENTINEL"}}"#),
            String::from("null"),
        ] {
            assert!(control(&invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn only_planned_end_can_exceed_the_legacy_control_limit() {
        let end = r#"{"command":"end_workload","number":1,"observed":{"started":1,"succeeded":1,"mostAtOnce":1,"largestContextTokens":"2098","promptTokens":"2000","completionTokens":"98"},"report":{"stop":"complete","requests":[{"wave":1,"client":1,"role":"measured","relation":"distinct","group":1,"variant":1,"turns":1,"paddingUnits":200,"terminal":"succeeded","streamComplete":true,"finishReason":"length","checks":{"sequence":"pass"},"promptTokens":2000,"completionTokens":98,"reusedTokens":0,"sendUs":100,"firstContentUs":2200,"lastContentUs":5000,"finishUs":5100}]}}"#;
        let mut full: Value = serde_json::from_str(end).unwrap();
        full["report"]["requests"] = json!(vec![full["report"]["requests"][0].clone(); 32]);
        full["activity"] = json!({
            "baselineSinceLaunchMs":u64::MAX,"observedSinceLaunchMs":u64::MAX,"heldSinceLaunchMs":u64::MAX,
            "requests":vec![json!({"requestIndex":u32::MAX,"progressAfterTokens":u64::MAX,"contextTokens":u64::MAX});16]
        });
        let Some(MeasurementControl::EndWorkload {
            report,
            active_proof: Some(proof),
            ..
        }) = parse_planned_control(&serde_json::to_vec(&full).unwrap())
        else {
            panic!("full inventory")
        };
        // Queue entries own just two vectors. Account for allocated capacity, not just the live rows.
        let payload_bytes = INPUT_QUEUE
            * (size_of::<Option<MeasurementControl>>()
                + report.requests.capacity() * size_of_val(&report.requests[0])
                + proof.requests.capacity() * size_of_val(&proof.requests[0]));
        assert!(
            payload_bytes <= INPUT_QUEUE * (workload::MAX_END_BYTES + 1),
            "{payload_bytes}"
        );
        full["activity"]["requests"]
            .as_array_mut()
            .unwrap()
            .push(json!({"requestIndex":17,"progressAfterTokens":1,"contextTokens":1}));
        assert!(parse_planned_control(&serde_json::to_vec(&full).unwrap()).is_none());
        let mut bounded = end.as_bytes().to_vec();
        bounded.resize(workload::MAX_END_BYTES, b' ');
        assert!(matches!(
            parse_planned_control(&bounded),
            Some(MeasurementControl::EndWorkload { number: 1, .. })
        ));
        assert!(parse_control(&bounded).is_none());
        assert!(parse_control(end.as_bytes()).is_none());
        bounded.push(b' ');
        assert!(parse_planned_control(&bounded).is_none());
        let mut finish = br#"{"command":"finish"}"#.to_vec();
        finish.resize(MAXIMUM_LINE_BYTES + 1, b' ');
        assert!(parse_planned_control(&finish).is_none());
        for invalid in [
            end.replace("\"end_workload\"", r#"{"end_workload":null}"#),
            end.replace("\"number\":1", "\"number\":1,\"number\":1"),
            end.replace("\"wave\":1", "\"wave\":1,\"wave\":1"),
            end.replace("\"started\":1", "\"started\":1,\"started\":1"),
            end.replace("\"wave\":1", "\"wave\":1,\"prompt\":\"PRIVATE_SENTINEL\""),
            end.replace("\"stop\":\"complete\"", "\"stop\":1"),
            end.replace("\"report\":", "\"activity\":null,\"report\":"),
        ] {
            assert!(parse_planned_control(invalid.as_bytes()).is_none());
        }
    }

    #[test]
    fn planned_launch_requires_exact_driver_settings_before_resolution() {
        use clap::Parser;

        #[derive(Parser)]
        struct Command {
            #[command(flatten)]
            launch: LaunchArgs,
        }

        let id = "210708ff7faa41b5be15e282f2094f4e";
        let mut launch = Command::try_parse_from([
            "launch",
            "--model-id",
            "fixture",
            "--profile-id",
            "default",
            "--model-artifact-binding-id",
            "binding",
            "--engine-release-id",
            "release",
            "--runtime",
            "docker",
            "--runtime-scope",
            &format!("q-{id}"),
            "--handle",
            "/test/handle",
            "--device",
            "nvidia.com/gpu=0",
            "--set",
            "parallel-requests=2",
            "--set",
            "option.vision.enabled=true",
        ])
        .unwrap()
        .launch;
        let expected:workload::Expected = serde_json::from_value(json!({
            "platform":"linux/amd64","runtime":"docker","memoryMethod":{},
            "inputs":{"modelId":"fixture","profileId":"default","modelArtifactBindingId":"binding",
                "engineReleaseId":"release","memoryMode":"MEMORY_MODE_BY_CONTEXT",
                "engineParameterValues":[{"parameterId":"parallel-requests","unsignedInteger":"2"}],
                "optionValues":[{"optionId":"vision","values":[{"parameterId":"enabled","boolean":true}]}]}
        })).unwrap();
        assert!(!launch.matches_plan(id, &expected));
        launch.by_context = true;
        assert!(launch.matches_plan(id, &expected));
        assert!(!launch.matches_plan(&"2".repeat(32), &expected));
        launch.custom_argument_token.push("PRIVATE_SENTINEL".into());
        assert!(!launch.matches_plan(id, &expected));
        launch.custom_argument_token.clear();
        launch.full_gpu = true;
        assert!(!launch.matches_plan(id, &expected));
        launch.full_gpu = false;
        launch.settings.pop();
        assert!(!launch.matches_plan(id, &expected));
    }

    #[test]
    fn qualification_requires_known_suite_and_predeclared_attempt_together() {
        use clap::Parser;

        #[derive(Parser)]
        struct MeasureCommand {
            #[command(flatten)]
            measure: MeasureArgs,
        }

        let parse = |options: &[&str]| {
            let mut args = vec![
                "measure",
                "--model-id",
                "fixture",
                "--profile-id",
                "default",
            ];
            args.extend_from_slice(options);
            MeasureCommand::try_parse_from(args).map(|command| command.measure)
        };
        let id = "210708ff7faa41b5be15e282f2094f4e";
        assert!(parse(&["--suite", "chat-v1", "--attempt-id", id]).is_ok());
        assert!(parse(&["--suite", "workload-v1", "--attempt-id", id]).is_err());
        assert!(
            parse(&[
                "--suite",
                "workload-v1",
                "--attempt-id",
                id,
                "--plan",
                "/plan.json",
                "--plan-digest",
                &"a".repeat(64)
            ])
            .is_ok()
        );
        assert!(parse(&["--suite", "chat-v2", "--attempt-id", id]).is_err());
        assert!(parse(&["--suite", "chat-v1", "--attempt-id", "PRIVATE_SENTINEL"]).is_err());
        assert!(parse(&["--suite", "chat-v1"]).is_err());
        assert!(parse(&["--attempt-id", id]).is_err());
    }

    #[test]
    fn capacity_comparison_requires_an_explicit_supported_policy() {
        use clap::Parser;

        #[derive(Parser)]
        struct MeasureCommand {
            #[command(flatten)]
            measure: MeasureArgs,
        }

        let parse = |comparison: Option<&str>| {
            let mut args = vec![
                "measure",
                "--model-id",
                "fixture",
                "--profile-id",
                "default",
            ];
            if let Some(comparison) = comparison {
                args.extend(["--capacity-comparison", comparison]);
            }
            MeasureCommand::try_parse_from(args).map(|command| command.measure.capacity_comparison)
        };
        assert_eq!(parse(None).expect("legacy measurement arguments"), None);
        for (name, policy) in [
            ("free-now", CapacityPolicy::FreeNow),
            ("total", CapacityPolicy::Total),
        ] {
            assert_eq!(parse(Some(name)).expect("supported policy"), Some(policy));
        }
        assert_eq!(
            parse(Some("unknown")).unwrap_err().kind(),
            clap::error::ErrorKind::ValueValidation
        );
    }

    #[tokio::test]
    async fn real_control_pipes_deliver_scenarios_between_flushed_acknowledgements() {
        let (stdin, mut caller_input) = io::pipe().expect("stdin pipe");
        let (stdout, boundary_output) = io::pipe().expect("stdout pipe");
        let stdout_probe = boundary_output.try_clone().expect("stdout probe");
        let (commands, mut input) = mpsc::channel(INPUT_QUEUE);
        let (events, boundaries) = mpsc::channel(1);
        let (writer, writes) = mpsc::channel(1);
        let input_thread = std::thread::spawn(move || {
            read_controls(
                false,
                stdin.as_raw_fd(),
                stdout_probe.as_raw_fd(),
                commands,
                CancellationToken::new(),
                CancellationToken::new(),
            );
        });
        let output_thread = std::thread::spawn(move || {
            write_events(boundary_output.as_raw_fd(), writes);
        });
        let caller = std::thread::spawn(move || {
            let mut caller_output = BufReader::new(stdout);
            let mut expect = |name, payload| {
                let mut line = String::new();
                caller_output.read_line(&mut line).expect("flushed event");
                assert_eq!(
                    serde_json::from_str::<Value>(&line).unwrap(),
                    json!({"format_version": 2, "operation": "measure", "event": name, "payload": payload}),
                );
            };
            expect("ready", json!({"loopback_endpoints": []}));
            for (number, report) in [
                (
                    1,
                    r#"{"command":"end","number":1,"observed":{"started":2,"succeeded":2,"mostAtOnce":2,"largestContextTokens":4150,"promptTokens":7700,"completionTokens":350,"drafts":{"proposedTokens":400,"acceptedTokens":320}},"outcome":"finished","work":{"uncachedPromptTokens":"0","processedImages":0,"workSource":"ENGINE_FACT_SOURCE_ENGINE_RESPONSE_USAGE","decodeMs":"22","timingSource":"TIMING_SOURCE_ENGINE"},"activity":{"baselineSinceLaunchMs":44,"observedSinceLaunchMs":47,"heldSinceLaunchMs":31,"requests":[{"requestIndex":1,"progressAfterTokens":3,"contextTokens":4096}]}}"#,
                ),
                (
                    2,
                    r#"{"command":"end","number":2,"observed":{"started":3,"succeeded":1,"cancelled":1,"mostAtOnce":3},"outcome":"interrupted"}"#,
                ),
            ] {
                writeln!(caller_input, "{}", json!({"command": "begin", "number": number, "requested": {"contextTokens": "4096", "parallelRequests": number * 2}})).expect("send begin");
                expect(
                    "began",
                    json!({"number": number, "since_launch_ms": number * 30}),
                );
                if number == 1 {
                    writeln!(caller_input, "{}", json!({
                        "command": "open_activity", "number": 1, "source": "engine_status",
                        "timingUncertaintyMs": 1, "observedSinceLaunchMs": 33,
                        "requests": [{"requestIndex": 1, "progressBeforeTokens": 2, "contextTokens": 4096}]
                    })).expect("send open activity");
                    expect(
                        "activity_opened",
                        json!({"number": 1, "since_launch_ms": 35}),
                    );
                    writeln!(caller_input, r#"{{"command":"close_activity","number":1}}"#)
                        .expect("send close activity");
                    expect(
                        "activity_closed",
                        json!({"number": 1, "since_launch_ms": 40}),
                    );
                }
                writeln!(caller_input, "{report}").expect("send end");
                expect("ended", json!({"number": number}));
            }
            let mut finish = br#"{"command":"finish"}"#.to_vec();
            finish.resize(MAXIMUM_LINE_BYTES, b' ');
            finish.push(b'\n');
            caller_input
                .write_all(&finish)
                .expect("send finish at the line limit");
            // Finishing closes the caller's input, not its event stream.
            caller_output
        });
        let publish = |event| async {
            let (flushed, ack) = oneshot::channel();
            events.send((event, flushed)).await.expect("publish event");
            ack.await.expect("event written to stdout");
        };
        let forwarder = tokio::spawn(forward_boundaries(boundaries, writer));
        real_time::bound(Duration::from_secs(5), async {
            publish(MeasurementEvent::Ready(Vec::new())).await;
            for number in 1..=2 {
                assert!(matches!(input.recv().await, Some(Some(MeasurementControl::Begin { number: value, requested })) if value == number && requested.context_tokens == 4096 && requested.parallel_requests == number * 2));
                publish(MeasurementEvent::Began(number, u64::from(number) * 30)).await;
                if number == 1 {
                    assert!(matches!(
                        input.recv().await,
                        Some(Some(MeasurementControl::OpenActivity {
                            number: 1, source: EngineFactSource::EngineStatus,
                            observed_since_launch_ms: 33, requests, ..
                        })) if requests.len() == 1 && requests[0].progress_before_tokens == 2
                    ));
                    publish(MeasurementEvent::ActivityOpened(1, 35)).await;
                    assert!(matches!(input.recv().await, Some(Some(MeasurementControl::CloseActivity { number: 1 }))));
                    publish(MeasurementEvent::ActivityClosed(1, 40)).await;
                }
                let Some(Some(MeasurementControl::End { number: value, observed, outcome, work, active_proof })) = input.recv().await else { panic!("scenario end") };
                assert_eq!(active_proof.is_some(), number == 1);
                assert_eq!((value, observed.started, observed.most_at_once), (number, number + 1, number + 1));
                if number == 1 {
                    assert_eq!(observed.drafts.expect("draft usage").accepted_tokens, 320);
                    let work = work.expect("work");
                    assert_eq!(work.uncached_prompt_tokens, Some(0));
                    assert_eq!(work.processed_images, Some(0));
                    assert_eq!(work.visual_tokens, None);
                    assert_eq!(work.work_source(), EngineFactSource::EngineResponseUsage);
                    assert_eq!(work.decode_ms, Some(22));
                    assert_eq!(outcome, MeasurementOutcome::Finished);
                } else {
                    assert_eq!(outcome, MeasurementOutcome::Interrupted);
                    assert_eq!(work, None);
                }
                publish(MeasurementEvent::Ended(number)).await;
            }
            assert!(matches!(input.recv().await, Some(Some(MeasurementControl::Finish))));
            assert!(input.recv().await.is_none());
        }).await.expect("bounded pipe exchange");
        drop(events);
        forwarder.await.expect("boundary forwarding finished");
        drop(caller.join().expect("caller finished"));
        input_thread.join().expect("control reader finished");
        output_thread.join().expect("boundary writer finished");
    }

    #[test]
    fn no_text_or_unknown_field_enters_control_evidence() {
        for invalid in [
            r#"{"command":"begin","number":1,"requested":{"parallelRequests":"some text"}}"#,
            r#"{"command":"end","number":1,"observed":{"prompt":"do not retain me"},"outcome":"finished"}"#,
            r#"{"command":"end","number":1,"observed":{"drafts":{"notes":"do not retain me"}},"outcome":"interrupted"}"#,
            r#"{"command":"end","number":1,"observed":{},"outcome":"user supplied note"}"#,
            r#"{"command":"finish","note":"not part of the protocol"}"#,
        ] {
            assert!(parse_control(invalid.as_bytes()).is_none(), "{invalid}");
        }
    }

    #[test]
    fn scenario_controls_reject_duplicate_and_untyped_facts() {
        for invalid in [
            r#"{"command":"begin","number":1,"requested":{"contextTokens":1,"contextTokens":2}}"#,
            r#"{"command":"end","number":1,"observed":{"drafts":{}},"outcome":"finished"}"#,
            r#"{"command":"end","number":1,"observed":{"drafts":{"proposedTokens":0}},"outcome":"finished"}"#,
            r#"{"command":"end","number":1,"observed":{"drafts":{"proposedTokens":0,"acceptedTokens":0,"acceptedTokens":1}},"outcome":"finished"}"#,
            r#"{"command":"end","number":1,"observed":{},"outcome":"finished","work":null}"#,
            r#"{"command":"end","number":1,"observed":{},"outcome":"finished","work":{"processedImages":null}}"#,
            r#"{"command":"end","number":1,"observed":{},"outcome":"finished","work":{"uncachedPromptTokens":0,"uncachedPromptTokens":1}}"#,
            r#"{"command":"end","number":1,"observed":{},"outcome":"finished","work":{"workSource":"not a source"}}"#,
            r#"{"command":"end","number":1,"observed":{},"outcome":"finished","work":{"timingSource":2}}"#,
            r#"{"command":"end","number":1,"observed":{},"outcome":"finished","work":{"prompt":"caller text"}}"#,
            r#"{"command":"end","number":1,"observed":{},"outcome":"finished","strataKvPlacement":"GPU"}"#,
        ] {
            assert!(parse_control(invalid.as_bytes()).is_none(), "{invalid}");
        }
    }

    #[test]
    fn parser_requires_bounded_typed_activity_without_record_fields_or_caller_text() {
        let open = json!({
            "command":"open_activity","number":1,"source":"engine_status",
            "timingUncertaintyMs":1,"observedSinceLaunchMs":20,
            "requests":[{"requestIndex":1,"progressBeforeTokens":2,"contextTokens":100}]
        });
        let decode = |value: &Value| parse_control(&serde_json::to_vec(value).unwrap());
        assert!(
            matches!(decode(&open), Some(MeasurementControl::OpenActivity {
            number: 1, source: EngineFactSource::EngineStatus, timing_uncertainty_ms: 1, requests, ..
        }) if requests[0].progress_before_tokens == 2 && requests[0].context_tokens == Some(100))
        );
        assert!(matches!(
            parse_control(br#"{"command":"close_activity","number":1}"#),
            Some(MeasurementControl::CloseActivity { number: 1 })
        ));

        let mut final_usage = open.clone();
        final_usage["source"] = json!("engine_response_usage");
        let mut free_text = open.clone();
        free_text["requests"][0]["requestId"] = json!("not a local index");
        let mut negative = open.clone();
        negative["requests"][0]["progressBeforeTokens"] = json!(-1);
        let mut oversized = open;
        oversized["requests"] = Value::Array(vec![
            oversized["requests"][0].clone();
            MeasurementControl::MAXIMUM_ACTIVITY_REQUESTS + 1
        ]);
        for invalid in [final_usage, free_text, negative, oversized] {
            assert!(decode(&invalid).is_none(), "{invalid}");
        }
        assert!(parse_control(&vec![b' '; MAXIMUM_LINE_BYTES + 1]).is_none());

        let mut end = json!({
            "command":"end","number":1,"outcome":"finished","observed":{},
            "activity":{"baselineSinceLaunchMs":30,"observedSinceLaunchMs":40,"heldSinceLaunchMs":10,
                "requests":[{"requestIndex":1,"progressAfterTokens":3,"contextTokens":100}]}
        });
        assert!(matches!(
            decode(&end),
            Some(MeasurementControl::End {
                active_proof: Some(_),
                ..
            })
        ));
        end["activity"]["peak"] = json!({"highest":{"totalBytes":1}});
        assert!(decode(&end).is_none());
        end["activity"] = Value::Null;
        assert!(decode(&end).is_none());
    }

    #[tokio::test]
    async fn an_oversized_or_unterminated_control_is_invalid_on_the_pipe() {
        let finish = br#"{"command":"finish"}"#.to_vec();
        let mut oversized = finish.clone();
        oversized.resize(MAXIMUM_LINE_BYTES + 1, b' ');
        for bytes in [finish, oversized] {
            let (reader, mut writer) = io::pipe().expect("control pipe");
            let (commands, mut input) = mpsc::channel(INPUT_QUEUE);
            let thread = std::thread::spawn(move || {
                read_controls(
                    false,
                    reader.as_raw_fd(),
                    -1,
                    commands,
                    CancellationToken::new(),
                    CancellationToken::new(),
                );
            });
            writer.write_all(&bytes).expect("send invalid control");
            drop(writer);
            real_time::bound(Duration::from_secs(2), async {
                assert!(matches!(input.recv().await, Some(None)));
                assert!(input.recv().await.is_none());
            })
            .await
            .expect("invalid control reported and pipe closed");
            thread.join().expect("control reader finished");
        }
    }

    #[tokio::test]
    async fn closing_stdout_cancels_a_measurement_even_if_stdin_remains_open() {
        let (stdin, _caller_input) = io::pipe().expect("stdin pipe");
        let (caller_output, stdout) = io::pipe().expect("stdout pipe");
        let (commands, mut input) = mpsc::channel(INPUT_QUEUE);
        let cancellation = CancellationToken::new();
        let signal = cancellation.clone();
        let thread = std::thread::spawn(move || {
            read_controls(
                false,
                stdin.as_raw_fd(),
                stdout.as_raw_fd(),
                commands,
                CancellationToken::new(),
                signal,
            );
        });
        drop(caller_output);
        real_time::bound(Duration::from_secs(2), async {
            cancellation.cancelled().await;
            assert!(input.recv().await.is_none());
        })
        .await
        .expect("output closure cancels the measurement");
        thread.join().expect("control reader finished");
    }
}
