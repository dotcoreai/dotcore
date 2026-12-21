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
};
use dotcore_domain::real_time;
use dotcore_proto::dotcore::telemetry::record::v1::{
    DevelopmentLoad, MeasurementOutcome, RequestLoad,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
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

Finish emits a terminal result after cleanup and recording."#
)]
pub(super) struct MeasureArgs {
    #[command(flatten)]
    launch: LaunchArgs,

    /// Deadline for launch and load, excluding bounded cleanup and record publication.
    #[arg(long, default_value_t = 300_000, value_parser = clap::value_parser!(u64).range(1..=3_600_000))]
    duration_ms: u64,

    /// Scheduled time between memory readings.
    #[arg(long, default_value_t = 25, value_parser = clap::value_parser!(u64).range(20..=50))]
    interval_ms: u64,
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
    let stop_reading = finished.clone();
    let output_closed = cancellation.clone();
    let reader = std::thread::Builder::new()
        .name("measurement-stdin".to_owned())
        .spawn(move || {
            read_controls(
                libc::STDIN_FILENO,
                libc::STDOUT_FILENO,
                controls,
                stop_reading,
                output_closed,
            );
        });
    let forwarding = tokio::spawn(forward_boundaries(output, writer.clone()));
    let prep = async {
        let directory = paths
            .telemetry_dir()?
            .context("configure a local telemetry directory")?;
        let (facade, request) = launch_request(paths, args.launch).await?;
        Ok::<_, anyhow::Error>((directory, facade, request))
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
            result = prep => result.map_err(|error| {
                eprintln!("Could not prepare measurement: {error:#}");
                early(MeasurementOutcome::Failed, "preparation_failed")
            }),
        };
        match prepared {
            Err(result) => result,
            Ok((directory, facade, request)) => {
                recovery_handle = Some(request.handle_path.clone());
                facade
                    .measure(
                        request,
                        ControlledMeasurement {
                            interval_ms: args.interval_ms,
                            deadline,
                            directory,
                            input,
                            output: events,
                            cancellation,
                        },
                    )
                    .await
            }
        }
    };
    finished.cancel();
    // Stop forwarding new boundaries before sending the terminal result to the same writer.
    forwarding.abort();
    let _ = forwarding.await;
    let outcome = match result.outcome {
        MeasurementOutcome::Finished => "finished",
        MeasurementOutcome::Interrupted => "interrupted",
        MeasurementOutcome::Failed => "failed",
        _ => "unknown",
    };
    let (flushed, ack) = oneshot::channel();
    let terminal = envelope(
        "terminal",
        json!({
            "outcome": outcome,
            "reason": result.reason,
            "record_path": result.record_path,
            "launch_record_id": result.launch_record_id,
            "scenarios": result.scenarios,
            "cleanup_confirmed": result.cleanup_confirmed,
            "handle": recovery_handle,
        }),
    );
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
            MeasurementEvent::Began(number) => envelope("began", json!({"number": number})),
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
        launch_record_id: None,
        scenarios: 0,
        cleanup_confirmed: true,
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
            events: 0,
            revents: 0,
        },
    ];
    let mut pending = Vec::with_capacity(MAXIMUM_LINE_BYTES);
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
                let command = parse_control(&pending);
                if command.is_none() || input.blocking_send(command).is_err() {
                    let _ = input.blocking_send(None);
                    return;
                }
                pending.clear();
            } else if pending.len() == MAXIMUM_LINE_BYTES {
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
        requested: Value,
    },

    End {
        number: u32,
        observed: Value,
        outcome: WireOutcome,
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

fn parse_control(line: &[u8]) -> Option<MeasurementControl> {
    match serde_json::from_slice(line).ok()? {
        Wire::Begin { number, requested } => Some(MeasurementControl::Begin {
            number,
            requested: numeric_fields::<DevelopmentLoad>(
                requested,
                &["contextTokens", "parallelRequests"],
                false,
            )?,
        }),
        Wire::End {
            number,
            observed,
            outcome,
        } => Some(MeasurementControl::End {
            number,
            observed: numeric_fields::<RequestLoad>(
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
            )?,
            outcome: match outcome {
                WireOutcome::Finished => MeasurementOutcome::Finished,
                WireOutcome::Interrupted => MeasurementOutcome::Interrupted,
                WireOutcome::Failed => MeasurementOutcome::Failed,
            },
        }),
        Wire::Finish {} => Some(MeasurementControl::Finish),
    }
}

fn numeric_fields<T: DeserializeOwned>(value: Value, allowed: &[&str], drafts: bool) -> Option<T> {
    // The record reader intentionally tolerates newer fields. Control input must instead fail
    // closed, including nested evidence, so no caller-supplied text can enter any record.
    let valid = |value: &Value| {
        value.is_u64()
            || value.as_str().is_some_and(|text| {
                text.bytes().all(|byte| byte.is_ascii_digit()) && text.parse::<u64>().is_ok()
            })
    };
    for (key, field) in value.as_object()? {
        if key == "drafts" && drafts {
            if !field.as_object()?.iter().all(|(key, value)| {
                ["proposedTokens", "acceptedTokens"].contains(&key.as_str()) && valid(value)
            }) {
                return None;
            }
        } else if !allowed.contains(&key.as_str()) || !valid(field) {
            return None;
        }
    }
    serde_json::from_value(value).ok()
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        os::{fd::AsRawFd, unix::net::UnixStream},
    };

    use super::*;

    #[tokio::test]
    async fn a_jsonl_control_pipe_delivers_two_numbered_scenarios_then_finish() {
        let (mut writer, reader) = UnixStream::pair().expect("control pipe");
        let (commands, mut input) = mpsc::channel(INPUT_QUEUE);
        let thread = std::thread::spawn(move || {
            read_controls(
                reader.as_raw_fd(),
                -1,
                commands,
                CancellationToken::new(),
                CancellationToken::new(),
            );
        });
        let fixture = concat!(
            "{\"command\":\"begin\",\"number\":1,\"requested\":{\"contextTokens\":\"4096\",\"parallelRequests\":2}}\n",
            "{\"command\":\"end\",\"number\":1,\"observed\":{\"started\":2,\"succeeded\":2,\"mostAtOnce\":2,\"largestContextTokens\":4050,\"promptTokens\":7700,\"completionTokens\":350,\"drafts\":{\"proposedTokens\":400,\"acceptedTokens\":320}},\"outcome\":\"finished\"}\n",
            "{\"command\":\"begin\",\"number\":2,\"requested\":{\"contextTokens\":4096,\"parallelRequests\":4}}\n",
            "{\"command\":\"end\",\"number\":2,\"observed\":{\"started\":3,\"succeeded\":1,\"cancelled\":1,\"mostAtOnce\":3},\"outcome\":\"interrupted\"}\n",
            "{\"command\":\"finish\"}\n",
        );
        writer.write_all(fixture.as_bytes()).expect("send fixture");
        drop(writer);
        real_time::bound(Duration::from_secs(2), async {
            for number in 1..=2 {
                assert!(matches!(input.recv().await, Some(Some(MeasurementControl::Begin { number: value, requested })) if value == number && requested.context_tokens == 4096 && requested.parallel_requests == number * 2));
                let Some(Some(MeasurementControl::End { number: value, observed, outcome })) = input.recv().await else { panic!("scenario end") };
                assert_eq!((value, observed.started, observed.most_at_once), (number, number + 1, number + 1));
                if number == 1 {
                    assert_eq!(observed.drafts.expect("draft usage").accepted_tokens, 320);
                    assert_eq!(outcome, MeasurementOutcome::Finished);
                } else {
                    assert_eq!(outcome, MeasurementOutcome::Interrupted);
                }
            }
            assert!(matches!(input.recv().await, Some(Some(MeasurementControl::Finish))));
            assert!(input.recv().await.is_none());
        }).await.expect("bounded fixture delivery");
        thread.join().expect("control reader finished");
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

    #[tokio::test]
    async fn unfinished_line_is_invalid_rather_than_finish() {
        let (mut writer, reader) = UnixStream::pair().expect("control pipe");
        let (commands, mut input) = mpsc::channel(INPUT_QUEUE);
        let thread = std::thread::spawn(move || {
            read_controls(
                reader.as_raw_fd(),
                -1,
                commands,
                CancellationToken::new(),
                CancellationToken::new(),
            );
        });
        writer
            .write_all(br#"{"command":"finish"}"#)
            .expect("send partial fixture");
        drop(writer);
        assert!(matches!(
            real_time::bound(Duration::from_secs(2), input.recv()).await,
            Ok(Some(None))
        ));
        thread.join().expect("control reader finished");
    }
}
