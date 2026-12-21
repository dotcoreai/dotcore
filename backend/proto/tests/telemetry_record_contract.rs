//! Telemetry record protobuf contract tests.
//!
//! These tests pin the JSON form of telemetry record lines against the golden fixture that
//! documents them. Breakage changes how record files written by earlier builds are read. Writing,
//! reading and retention of record files are covered by their owning suites.

use std::{fs, path::PathBuf};

use dotcore_proto::dotcore::telemetry::record::v1::{
    RecordLine, record_line::Line, startup::EngineFigures,
};

#[test]
fn golden_record_lines_re_encode_byte_identical() {
    let fixture = golden_fixture();
    let lines = fixture.lines().collect::<Vec<_>>();

    for line in &lines {
        let decoded: RecordLine = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("golden line must decode: {error}\n{line}"));
        let encoded = serde_json::to_string(&decoded).expect("a decoded line must encode");
        assert_eq!(&encoded, line);
    }
}

#[test]
fn golden_record_lines_cover_every_line_kind_and_engine_figures() {
    let kinds = golden_fixture()
        .lines()
        .map(|line| {
            let decoded: RecordLine = serde_json::from_str(line).expect("golden line must decode");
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
        ]
    );
}

#[test]
fn golden_controlled_measurements_preserve_scenarios_and_coverage() {
    let lines = golden_fixture()
        .lines()
        .map(|line| serde_json::from_str::<RecordLine>(line).expect("golden line must decode"))
        .map(|line| serde_json::to_value(line).expect("decoded line must encode"))
        .collect::<Vec<_>>();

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
fn record_lines_skip_fields_this_build_does_not_know() {
    let known = r#"{"recordId":"r-1","memory":{"hourSinceReady":2}}"#;
    let with_removed_field =
        r#"{"recordId":"r-1","removedField":"7","memory":{"hourSinceReady":2,"removedPeak":{}}}"#;

    let decoded: RecordLine =
        serde_json::from_str(with_removed_field).expect("a line with unknown fields must decode");

    assert_eq!(serde_json::to_string(&decoded).expect("encode"), known);
}

fn golden_fixture() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../proto/testdata/telemetry-records.jsonl");
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} must be readable: {error}", path.display()))
}
