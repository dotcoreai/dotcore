//! Telemetry record protobuf contract tests.
//!
//! These tests pin the JSON form of stored record lines and check that their protobuf round trips
//! preserve values and presence. Writing, reading and retention of record files are covered by
//! their owning suites.

use std::{fs, path::PathBuf};

use dotcore_proto::dotcore::telemetry::record::v1::{
    ContextValueSource::{Derived, EngineReported, Unspecified},
    EngineFactSource, MeasurementOutcome, QualificationSuite, RecordLine,
    record_line::Line,
    startup::EngineFigures,
};
use prost::Message;
use serde_json::Value;

const RECORDS: &str = "telemetry-records.jsonl";
const SIZING_EVIDENCE: &str = "telemetry-sizing-evidence.jsonl";

#[test]
fn golden_record_lines_round_trip_in_json_and_protobuf() {
    for name in [RECORDS, SIZING_EVIDENCE] {
        for (index, line) in fixture(name).lines().enumerate() {
            let location = format!("{name}:{}", index + 1);
            let decoded = decode_line(line);
            let encoded = serde_json::to_string(&decoded).expect("a decoded line must encode");
            assert_eq!(encoded, line, "{location}: JSON bytes changed");
            let binary = RecordLine::decode(decoded.encode_to_vec().as_slice())
                .unwrap_or_else(|error| panic!("{location}: protobuf must decode: {error}"));
            assert_eq!(binary, decoded, "{location}: protobuf changed the record");
        }
    }
}

#[test]
fn golden_record_lines_cover_every_line_kind_and_engine_figures() {
    let kinds = fixture(RECORDS)
        .lines()
        .map(|line| {
            let decoded = decode_line(line);
            let kind = match decoded.line.expect("every golden line has a kind") {
                Line::Launch(launch) => {
                    let startup = launch.startup.expect("every golden launch has a startup");
                    match (startup.engine_figures, launch.development) {
                        (None, Some(development)) if development.controlled.is_some() => {
                            "launch controlled"
                        }
                        (Some(EngineFigures::LlamaCpp(_)), _) => "launch llama.cpp",
                        (Some(EngineFigures::Vllm(_)), _) => "launch vllm",
                        (Some(EngineFigures::Basalt(_)), _) => "launch basalt",
                        (Some(EngineFigures::Strata(_)), _) => "launch strata",
                        (None, Some(_)) => "launch development",
                        (None, None) => "launch",
                    }
                }
                Line::Memory(memory) => match memory.stop {
                    _ if memory.scenario.is_some() => "memory scenario",
                    Some(stop) if stop.since_ready_ms.is_none() => "memory stop backend down",
                    Some(_) => "memory stop",
                    None => "memory",
                },
                Line::Requests(_) => "requests",
            };
            (decoded.record_id, kind)
        })
        .collect::<Vec<_>>();

    assert_eq!(
        kinds,
        [
            ("r-0001".to_owned(), "launch llama.cpp"),
            ("r-0002".to_owned(), "requests"),
            ("r-0003".to_owned(), "memory"),
            ("r-0004".to_owned(), "memory stop"),
            ("r-0005".to_owned(), "launch vllm"),
            ("r-0006".to_owned(), "launch"),
            ("r-0007".to_owned(), "launch development"),
            ("r-0008".to_owned(), "memory stop backend down"),
            ("r-0009".to_owned(), "launch controlled"),
            ("r-0010".to_owned(), "memory scenario"),
            ("r-0011".to_owned(), "memory scenario"),
            ("r-0012".to_owned(), "launch controlled"),
            (
                "10b14bca0e22cdc922360c92c2c7fe9b".to_owned(),
                "memory scenario"
            ),
            (
                "ddf7fe42ad588d08af66b6d1aedee127".to_owned(),
                "launch controlled"
            ),
        ]
    );
}

#[test]
fn planned_records_fail_closed_when_read_without_the_workload_payload() {
    let lines = fixture_values(RECORDS);
    let window = &lines[12]["memory"]["scenario"];
    let run = &lines[13]["launch"]["development"]["controlled"];
    assert_eq!(lines[12]["key"], lines[13]["key"]);
    assert_eq!(window["workload"]["identity"], run["workload"]["identity"]);
    assert_eq!(
        window["workload"]["identity"]["attemptId"],
        run["attemptId"]
    );
    assert_eq!(
        window["workload"]["report"]["requests"][0]["reusedTokens"],
        0
    );
    assert_eq!(window["observed"]["succeeded"], 1);
    assert_eq!(
        window["workload"]["closure"],
        "MEASUREMENT_OUTCOME_FINISHED"
    );
    assert_eq!(window["workload"]["result"], "MEASUREMENT_OUTCOME_FINISHED");
    assert_eq!(run["workload"]["outcome"], "MEASUREMENT_OUTCOME_FINISHED");

    for index in [12, 13] {
        let mut projected = lines[index].clone();
        let marker = if index == 12 {
            &mut projected["memory"]["scenario"]
        } else {
            &mut projected["launch"]["development"]["controlled"]
        };
        marker.as_object_mut().unwrap().remove("workload");
        let record = decode_line(&projected.to_string());
        match record.line.unwrap() {
            Line::Memory(memory) => {
                let scenario = memory.scenario.unwrap();
                assert_eq!(scenario.outcome(), MeasurementOutcome::Unspecified);
                assert!(scenario.verdict.is_none());
            }
            Line::Launch(launch) => {
                let controlled = launch.development.unwrap().controlled.unwrap();
                assert_eq!(controlled.outcome(), MeasurementOutcome::Unspecified);
                assert_eq!(
                    controlled.session_outcome(),
                    MeasurementOutcome::Unspecified
                );
                assert_eq!(controlled.suite(), QualificationSuite::Unspecified);
            }
            _ => panic!("not a controlled measurement"),
        }
    }
}

#[test]
fn golden_controlled_measurements_preserve_scenarios_and_coverage() {
    let lines = fixture_values(RECORDS);

    assert_eq!(
        lines[8]["launch"]["development"],
        serde_json::json!({
            "controlled": {"outcome": "MEASUREMENT_OUTCOME_INTERRUPTED", "endSinceLaunchMs": "2250"}
        })
    );
    assert_eq!(
        lines[8]["launch"]["startup"]["startPeak"]["coverage"],
        serde_json::json!({
            "endSinceLaunchMs": "500", "firstSampleSinceLaunchMs": "25",
            "lastSampleSinceLaunchMs": "275", "longestGapMs": "250", "complete": true
        })
    );
    assert_eq!(
        lines[9]["memory"]["scenario"],
        serde_json::json!({
            "number": 1, "requested": {"contextTokens": "4096", "parallelRequests": 2},
            "observed": {"started": 2, "succeeded": 2, "mostAtOnce": 2,
                "largestContextTokens": "4050", "promptTokens": "7700", "completionTokens": "350",
                "drafts": {"proposedTokens": "400", "acceptedTokens": "320"}},
            "outcome": "MEASUREMENT_OUTCOME_FINISHED"
        })
    );
    assert_eq!(
        lines[9]["memory"]["peak"]["coverage"],
        serde_json::json!({
            "startSinceLaunchMs": "600", "endSinceLaunchMs": "1600",
            "firstSampleSinceLaunchMs": "625", "lastSampleSinceLaunchMs": "1375",
            "longestGapMs": "250", "complete": true
        })
    );
    assert_eq!(
        lines[10]["memory"]["scenario"],
        serde_json::json!({
            "number": 2, "requested": {"contextTokens": "4096", "parallelRequests": 4},
            "observed": {"started": 3, "succeeded": 1, "cancelled": 1, "mostAtOnce": 3,
                "largestContextTokens": "3900", "promptTokens": "3800", "completionTokens": "100"},
            "outcome": "MEASUREMENT_OUTCOME_INTERRUPTED"
        })
    );
    assert_eq!(
        lines[10]["memory"]["peak"]["coverage"],
        serde_json::json!({
            "startSinceLaunchMs": "1650", "endSinceLaunchMs": "2200",
            "firstSampleSinceLaunchMs": "1920", "lastSampleSinceLaunchMs": "1920",
            "missingSamples": 2, "lateSamples": 1, "longestGapMs": "280"
        })
    );
    assert_eq!(
        lines[11]["launch"]["development"],
        serde_json::json!({
            "controlled": {"outcome": "MEASUREMENT_OUTCOME_FAILED", "endSinceLaunchMs": "100"}
        })
    );
    assert_eq!(
        lines[11]["launch"]["startup"]["startPeak"],
        serde_json::json!({
            "intervalMs": 250, "coverage": {"endSinceLaunchMs": "100", "missingSamples": 1}
        })
    );
    assert!(lines[8]["launch"]["development"].get("peak").is_none());
    assert!(lines[9]["memory"].get("stop").is_none());
    assert!(lines[10]["memory"].get("stop").is_none());
    assert!(
        lines[11]["launch"]["startup"]["startPeak"]
            .get("highest")
            .is_none()
    );
    assert!(
        lines[6]["launch"]["development"]
            .get("controlled")
            .is_none()
    );
    assert!(lines[2]["memory"].get("scenario").is_none());
    assert!(lines[2]["memory"]["peak"].get("coverage").is_none());
}

#[test]
fn sizing_launches_preserve_binding_and_started_context_provenance() {
    let legacy = fixture_kinds(RECORDS);
    let [Line::Launch(legacy), ..] = legacy.as_slice() else {
        panic!("expected a legacy launch");
    };
    let sizing = fixture_kinds(SIZING_EVIDENCE);
    let [Line::Launch(ready), .., Line::Launch(failed)] = sizing.as_slice() else {
        panic!("expected ready and failed sizing launches");
    };
    let left = ready.inputs.as_ref().unwrap();
    let right = failed.inputs.as_ref().unwrap();
    let old = legacy.inputs.as_ref().unwrap();
    assert_eq!(old.model_artifact_binding_id, None);
    assert_eq!(left.model_artifact_id, right.model_artifact_id);
    assert_eq!(left.auxiliary_artifact_ids, right.auxiliary_artifact_ids);
    assert_eq!(left.engine_artifact_id, right.engine_artifact_id);
    let selected = left.model_artifact_binding_id.as_deref();
    let other = right.model_artifact_binding_id.as_deref();
    assert_eq!(selected, Some("example-choice-a"));
    assert_eq!(other, Some("example-choice-b"));

    let legacy_startup = legacy.startup.as_ref().unwrap();
    assert!(legacy_startup.ready_memory_method.is_none());
    let legacy_context = legacy_startup.started_context.as_ref().unwrap();
    assert_eq!(legacy_context.total_source(), Unspecified);
    assert_eq!(legacy_context.per_request_source(), Unspecified);
    let startup = ready.startup.as_ref().unwrap();
    let context = startup.started_context.as_ref().unwrap();
    assert_eq!(context.total_source(), Derived);
    assert_eq!(context.per_request_source(), EngineReported);
}

#[test]
fn sizing_capacity_distinguishes_zero_from_missing_use_and_unknown_claims() {
    let sizing = fixture_kinds(SIZING_EVIDENCE);
    let [Line::Launch(ready), .., Line::Launch(failed)] = sizing.as_slice() else {
        panic!("expected ready and failed sizing launches");
    };
    let [complete, incomplete] = [ready, failed].map(|launch| {
        let dev = launch.development.as_ref().unwrap();
        let run = dev.controlled.as_ref().unwrap();
        run.capacity_decision.as_ref().unwrap()
    });

    let [device, host] = complete.pools.as_slice() else {
        panic!("expected a device pool followed by a host pool");
    };
    assert_eq!(device.known_claimed_bytes, Some(2_000_000_000));
    assert_eq!(host.known_claimed_bytes, Some(0));
    assert_eq!(host.has_unknown_claims, Some(false));

    let device = &incomplete.pools[0];
    assert_eq!(device.measured_used_bytes, None);
    assert_eq!(device.known_claimed_bytes, Some(1_000_000_000));
    assert_eq!(device.has_unknown_claims, Some(true));
    assert!(incomplete.scenario.is_none());
}

#[test]
fn sizing_scenarios_distinguish_verified_activity_from_caller_overlap() {
    let sizing = fixture_kinds(SIZING_EVIDENCE);
    let [_, Line::Memory(verified), Line::Memory(caller_only), ..] = sizing.as_slice() else {
        panic!("expected both controlled scenarios");
    };
    let full = verified.peak.as_ref().unwrap();
    let scenario = verified.scenario.as_ref().unwrap();
    let active = scenario.active.as_ref().unwrap();
    let inner = active.peak.as_ref().unwrap();
    assert_eq!(active.source(), EngineFactSource::EngineMetric);
    let active_bytes = inner.highest.as_ref().unwrap().total_bytes.unwrap();
    let full_bytes = full.highest.as_ref().unwrap().total_bytes.unwrap();
    assert!(active_bytes < full_bytes);

    let active_end = inner.coverage.as_ref().unwrap().end_since_launch_ms;
    let caller_end = scenario.end_received_since_launch_ms.unwrap();
    let full_end = full.coverage.as_ref().unwrap().end_since_launch_ms;
    assert!(active_end < caller_end && caller_end < full_end);

    let caller_only = caller_only.scenario.as_ref().unwrap();
    assert_eq!(caller_only.observed.as_ref().unwrap().most_at_once, 2);
    assert!(caller_only.active.is_none());
}

#[test]
fn request_continuity_is_independent_of_sample_thinning() {
    let legacy = fixture_kinds(RECORDS);
    let sizing = fixture_kinds(SIZING_EVIDENCE);
    let ([_, Line::Requests(legacy), ..], [.., Line::Requests(batch), _]) =
        (legacy.as_slice(), sizing.as_slice())
    else {
        panic!("expected legacy and sizing request batches");
    };
    assert!(legacy.continuity.is_none());
    assert_eq!(legacy.samples[0].cached_tokens, None);
    assert_eq!(batch.samples[0].cached_tokens, Some(0));

    let continuity = batch.continuity.as_ref().unwrap();
    assert_eq!(batch.dropped_samples, 0);
    assert_eq!(continuity.lost_attempts, Some(1));
    assert_eq!(continuity.unmatched_attempts, Some(1));
    assert_eq!(continuity.terminal, Some(true));
}

#[test]
fn record_lines_skip_fields_this_build_does_not_know() {
    let known = r#"{"recordId":"r-1","memory":{"hourSinceReady":2}}"#;
    let with_removed_field =
        r#"{"recordId":"r-1","removedField":"7","memory":{"hourSinceReady":2,"removedPeak":{}}}"#;

    let decoded: RecordLine =
        serde_json::from_str(with_removed_field).expect("a line with unknown fields must decode");

    assert_eq!(serde_json::to_string(&decoded).expect("encode"), known);
}

#[test]
fn startup_diagnostics_preserve_timing_gaps_and_unknowns_without_raw_output() {
    let diagnostics = serde_json::json!({
        "stages": [
            {"kind": "STARTUP_STAGE_KIND_CREATE_SUBMITTED",
             "source": "STARTUP_TIMING_SOURCE_RECORDER_MONOTONIC",
             "status": "STARTUP_OBSERVATION_STATUS_OBSERVED",
             "span": {"startSinceLaunchMs": "0", "endSinceLaunchMs": "0"},
             "timingUncertaintyMs": "0"},
            {"kind": "STARTUP_STAGE_KIND_MAIN_LOAD",
             "source": "STARTUP_TIMING_SOURCE_ENGINE_REPORTED",
             "status": "STARTUP_OBSERVATION_STATUS_OBSERVED", "durationMs": "17"}
        ],
        "sources": [{
            "source": "STARTUP_READ_SOURCE_HARDWARE_SNAPSHOT",
            "attemptedReads": 2, "completedReads": 1, "skippedSlots": 1, "lateReads": 0,
            "firstAcquisition": {"startSinceLaunchMs": "0", "endSinceLaunchMs": "2"},
            "totalAcquisitionUs": "1510", "maxAcquisitionUs": "1510",
            "maxSchedulingLagUs": "0"
        }],
        "gaps": [{
            "quantity": "MEMORY_QUANTITY_GPU", "gpuIndex": 0,
            "spans": [
                {"span": {"startSinceLaunchMs": "0", "endSinceLaunchMs": "25"},
                 "reason": "STARTUP_GAP_REASON_PROCESS_ROW_ABSENT", "slots": 1},
                {"span": {"startSinceLaunchMs": "50", "endSinceLaunchMs": "53"},
                 "reason": "STARTUP_GAP_REASON_CUTOFF", "slots": 1}
            ],
            "overflowSpans": 0
        }],
        "synchronizationLimitMs": "2", "extraction": "STARTUP_EXTRACTION_OUTCOME_TRUNCATED"
    });
    let mut line = serde_json::json!({"launch": {"startup": {
        "outcome": "STARTUP_OUTCOME_STOPPED", "durationMs": "53",
        "evidence": {"diagnostics": diagnostics}
    }}});
    let expected = line.clone();
    let extra = &mut line["launch"]["startup"]["evidence"]["diagnostics"];
    extra["stages"][0]["rawLog"] = Value::from("private-output");
    extra["sources"][0]["processId"] = Value::from(987654);

    let decoded: RecordLine = serde_json::from_value(line).expect("interrupted startup");
    let binary = RecordLine::decode(decoded.encode_to_vec().as_slice()).expect("binary record");
    assert_eq!(serde_json::to_value(binary).unwrap(), expected);
}

#[test]
fn startup_extraction_failures_are_distinct_from_an_unrecorded_outcome() {
    for outcome in [
        "UNSUPPORTED",
        "TRUNCATED",
        "MISSING",
        "TIMEOUT",
        "IDENTITY_MISMATCH",
    ] {
        let expected = serde_json::json!({"launch": {"startup": {"evidence": {
            "diagnostics": {"extraction": format!("STARTUP_EXTRACTION_OUTCOME_{outcome}")}
        }}}});
        let record: RecordLine = serde_json::from_value(expected.clone()).unwrap();
        assert_eq!(serde_json::to_value(record).unwrap(), expected);
    }
}

fn fixture_kinds(name: &str) -> Vec<Line> {
    fixture(name)
        .lines()
        .map(|line| decode_line(line).line.unwrap())
        .collect()
}

fn fixture_values(name: &str) -> Vec<Value> {
    fixture(name)
        .lines()
        .map(|line| serde_json::to_value(decode_line(line)).expect("a decoded line must encode"))
        .collect()
}

fn decode_line(line: &str) -> RecordLine {
    serde_json::from_str(line)
        .unwrap_or_else(|error| panic!("golden line must decode: {error}\n{line}"))
}

fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../proto/testdata")
        .join(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} must be readable: {error}", path.display()))
}
