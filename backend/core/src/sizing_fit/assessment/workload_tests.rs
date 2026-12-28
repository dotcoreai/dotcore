//! Replays synthetic packages across the boundary between custody and assessment.
//!
//! The fixture serializes originals before hashing them. Changes to a measured fact get a new
//! receipt so that a digest failure cannot hide a mistake in the decision being tested.

use std::fs;

use dotcore_proto::dotcore::telemetry::record::v1::{self as r, record_line::Line};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;
use crate::{
    sizing_fit::{candidate::tests as fixture, strict::tests::unified_case},
    telemetry::workload::{self, Plan},
};

#[test]
fn a_window_is_not_activity_and_a_lost_ack_is_not_success() {
    let mut trial = Trial::new();
    let report = trial.run();
    assert_eq!(report["passed"], true, "{report}");
    assert!(!report.to_string().contains("PRIVATE_SENTINEL"));
    let row = &report["attempts"][0];
    assert_eq!(row["claims"]["window"]["result"], "supported");
    assert_eq!(row["claims"]["active"]["result"], "not_requested");
    let wave = &row["waves"][0];
    assert_eq!(wave["completionTokensPerSecond"], 400.0);
    assert_eq!(wave["requests"][0]["firstContentUs"], 1000);
    assert_eq!(wave["requests"][0]["reusedTokens"], 0);
    trial.receipt["disposition"] = json!("interrupted");
    trial.receipt["reason"] = json!("missing_terminal");
    trial.receipt.as_object_mut().unwrap().remove("terminal");
    let report = trial.run();
    assert_eq!(report["passed"], false);
    assert_eq!(
        report["attempts"][0]["claims"]["custody"]["reason"],
        "missing_terminal"
    );
    assert_eq!(
        report["attempts"][0]["claims"]["window"]["result"],
        "insufficient"
    );
}

#[test]
fn a_partial_overrun_survives_wrong_answers_and_missing_placement_but_not_wrong_identity() {
    let mut trial = Trial::new();
    trial.plan.attempts[0].bounds.as_mut().unwrap()[0].bytes.0 = 1;
    let Line::Launch(launch) = trial.lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    launch.startup.as_mut().unwrap().engine_figures = None;
    let Line::Memory(memory) = trial.lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    memory
        .peak
        .as_mut()
        .unwrap()
        .coverage
        .as_mut()
        .unwrap()
        .complete = false;
    let workload = memory.scenario.as_mut().unwrap().workload.as_mut().unwrap();
    workload.set_result(r::MeasurementOutcome::Failed);
    let report = workload.report.as_mut().unwrap();
    report.set_stop(r::WorkloadStop::CheckFailed);
    report.requests[0]
        .checks
        .as_mut()
        .unwrap()
        .set_sequence(r::CheckOutcome::Fail);
    let report = trial.run();
    let claims = &report["attempts"][0]["claims"];
    assert_eq!(claims["window"]["result"], "contradicted", "{report}");
    assert_eq!(claims["behavior"]["result"], "contradicted");
    assert_eq!(claims["transport"]["result"], "supported");
    assert_eq!(report["passed"], false);
    let Line::Launch(launch) = trial.lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    launch
        .inputs
        .as_mut()
        .unwrap()
        .auxiliary_artifact_ids
        .push("different".into());
    let report = trial.run();
    assert_eq!(
        report["attempts"][0]["claims"]["window"]["result"],
        "insufficient"
    );
}

#[test]
fn a_cache_allowance_cannot_be_compared_with_a_whole_workload_charge() {
    let mut trial = Trial::new();
    let bound = &mut trial.plan.attempts[0].bounds.as_mut().unwrap()[0];
    bound.scope = workload::Scope::Cache;
    bound.bytes.0 = 1;
    let report = trial.run();
    assert_eq!(report["passed"], false);
    assert_eq!(
        report["attempts"][0]["bounds"][0]["reason"],
        "scope_mismatch"
    );
}

#[test]
fn prefix_gate_checks_transitive_dependencies_and_other_uncertain_work_on_the_same_host() {
    let mut trial = Trial::new();
    let mut next = trial.plan.attempts[0].clone();
    next.attempt_id = "a".repeat(32);
    next.depends_on.push(ID.into());
    trial.plan.attempts.push(next.clone());
    let report = trial.replay(Some(&next.attempt_id));
    assert_eq!(report["gate"]["allowed"], true, "{report}");
    assert!(report.get("passed").is_none());
    next.attempt_id = "b".repeat(32);
    next.depends_on.clear();
    trial.plan.attempts.push(next.clone());
    let report = trial.replay(Some(&next.attempt_id));
    assert_eq!(report["gate"]["allowed"], false);
    trial.plan.attempts[1].host = 2;
    trial.plan.attempts[2].depends_on.push("a".repeat(32));
    let report = trial.replay(Some(&next.attempt_id));
    assert_eq!(report["gate"]["allowed"], false);
}

#[test]
fn a_workload_cannot_enter_legacy_strict_selection_using_forged_outcomes() {
    let mut trial = Trial::new();
    let (mut manifest, candidate, _) = unified_case();
    manifest.cells[0].attempt = Some(super::comparisons::binding(
        &trial.lines[0],
        &trial.lines[1],
        1,
    ));
    manifest.phase = crate::sizing_fit::strict::EvidencePhase::Scenario;
    let Line::Launch(launch) = trial.lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    launch
        .development
        .as_mut()
        .unwrap()
        .controlled
        .as_mut()
        .unwrap()
        .set_outcome(r::MeasurementOutcome::Finished);
    let Line::Memory(memory) = trial.lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    memory
        .scenario
        .as_mut()
        .unwrap()
        .set_outcome(r::MeasurementOutcome::Finished);
    let report = crate::sizing_fit::strict::check_strict(
        &fixture::catalog(),
        &candidate,
        &manifest,
        &trial.lines,
    );
    assert_eq!(report.evidence.cells[0].selected_bytes, None);
}

#[test]
fn strict_selection_binds_only_a_verified_attempt_and_keeps_the_frozen_digest() {
    let mut trial = Trial::strict();
    let digest = trial.references.as_ref().unwrap().0.digest().unwrap();
    let report = trial.run();
    assert_eq!(report["passed"], true, "{report}");
    let strict = &report["attempts"][0]["strict"];
    assert_eq!(strict["manifestDigest"], digest);
    assert_ne!(strict["boundManifestDigest"], digest);
    let Line::Launch(launch) = trial.lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    launch.startup.as_mut().unwrap().engine_figures = None;
    let report = trial.run();
    assert_eq!(report["passed"], false);
    assert_eq!(
        report["attempts"][0]["claims"]["fit"]["result"],
        "insufficient"
    );
    assert_eq!(
        report["attempts"][0]["claims"]["window"]["result"],
        "supported"
    );
    trial.references.as_mut().unwrap().0.cells[0]
        .claims
        .window_safety = false;
    assert_eq!(trial.run()["reason"], "invalid_strict_reference");
}

#[test]
fn an_eligible_cell_can_unblock_the_next_cell_before_the_campaign_passes() {
    let mut trial = Trial::strict();
    let manifest = &mut trial.references.as_mut().unwrap().0;
    let mut future = manifest.cells[0].clone();
    future.id = "future".into();
    manifest.cells.push(future);
    trial.plan.attempts[0]
        .strict
        .as_mut()
        .unwrap()
        .manifest_digest = manifest.digest().unwrap();
    let mut next = trial.plan.attempts[0].clone();
    next.attempt_id = "a".repeat(32);
    next.depends_on.push(ID.into());
    next.strict.as_mut().unwrap().cell_id = "future".into();
    trial.plan.attempts.push(next.clone());

    let report = trial.run();
    assert_eq!(report["passed"], false);
    assert_eq!(
        report["attempts"][1]["claims"]["custody"]["reason"],
        "missing_receipt"
    );
    assert_eq!(
        report["attempts"][0]["claims"]["fit"]["result"], "supported",
        "{report}"
    );
    assert_eq!(
        trial.replay(Some(&next.attempt_id))["gate"]["allowed"],
        true
    );
}

#[test]
fn a_dedicated_host_equation_needs_whole_charge_scope() {
    let mut trial = Trial::dedicated();
    let report = trial.run();
    let row = &report["attempts"][0];
    assert_eq!(row["forecastExceeded"], false, "{report}");
    assert_eq!(row["claims"]["window"]["reason"], "scope_mismatch");
    assert_eq!(row["strict"]["claims"]["prediction"], "passed");
    assert_eq!(row["strict"]["claims"]["window_safety"], "insufficient");
    assert_eq!(row["claims"]["fit"]["result"], "insufficient");

    trial.plan.attempts[0]
        .strict
        .as_mut()
        .unwrap()
        .dedicated_host_scope = Some(workload::Scope::Cache);
    let cache = trial.run();
    assert_ne!(cache["planDigest"], report["planDigest"]);
    assert_eq!(cache["attempts"][0]["forecastExceeded"], false);
    assert_eq!(
        cache["attempts"][0]["claims"]["window"]["reason"],
        "scope_mismatch"
    );
    trial.plan.attempts[0]
        .strict
        .as_mut()
        .unwrap()
        .dedicated_host_scope = Some(workload::Scope::Total);
    let total = trial.run();
    assert_ne!(total["planDigest"], cache["planDigest"]);
    assert_eq!(total["attempts"][0]["forecastExceeded"], true);
    assert_eq!(
        total["attempts"][0]["claims"]["window"]["reason"],
        "forecast_exceeded"
    );

    trial.plan.attempts[0]
        .strict
        .as_mut()
        .unwrap()
        .dedicated_host_scope = Some(workload::Scope::Cache);
    let Line::Memory(memory) = trial.lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    memory.peak.as_mut().unwrap().highest.as_mut().unwrap().gpus[0].bytes = 23_000_000_000;
    let gpu = trial.run();
    assert_eq!(gpu["attempts"][0]["forecastExceeded"], true);
    assert_eq!(
        gpu["attempts"][0]["claims"]["window"]["reason"],
        "forecast_exceeded"
    );
}

#[test]
fn dedicated_host_scope_is_frozen_per_candidate() {
    let mut trial = Trial::dedicated();
    let mut next = trial.plan.attempts[0].clone();
    next.attempt_id = "a".repeat(32);
    next.strict.as_mut().unwrap().cell_id = "next".into();
    trial.plan.attempts.push(next);
    trial.plan.validate().unwrap();
    trial.plan.attempts[0]
        .strict
        .as_mut()
        .unwrap()
        .dedicated_host_scope = Some(workload::Scope::Total);
    assert_eq!(
        trial.plan.validate(),
        Err("inconsistent dedicated host scope for candidate")
    );
    trial.plan.attempts[1]
        .strict
        .as_mut()
        .unwrap()
        .dedicated_host_scope = Some(workload::Scope::Total);
    trial.plan.validate().unwrap();
    trial.plan.attempts[0]
        .strict
        .as_mut()
        .unwrap()
        .dedicated_host_scope = Some(workload::Scope::Allowance);
    assert_eq!(trial.plan.validate(), Err("invalid dedicated host scope"));
}

#[test]
fn dedicated_startup_is_scored_before_fit_and_does_not_assume_host_scope() {
    let mut trial = Trial::dedicated();
    let attempt = &mut trial.plan.attempts[0];
    attempt.required_claims.push(workload::Claim::Startup);
    let (manifest, _) = trial.references.as_mut().unwrap();
    manifest.cells[0].claims.startup_safety = true;
    let reference = attempt.strict.as_mut().unwrap();
    reference.manifest_digest = manifest.digest().unwrap();
    reference.dedicated_host_scope = Some(workload::Scope::Cache);

    let Line::Memory(memory) = trial.lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    let mut peak = memory.peak.clone().unwrap();
    let coverage = peak.coverage.as_mut().unwrap();
    coverage.start_since_launch_ms = 0;
    coverage.end_since_launch_ms = 25;
    coverage.first_sample_since_launch_ms = Some(2);
    coverage.last_sample_since_launch_ms = Some(2);
    let Line::Launch(launch) = trial.lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    let startup = launch.startup.as_mut().unwrap();
    startup.duration_ms = 25;
    startup.start_peak = Some(peak);

    let report = trial.run();
    let row = &report["attempts"][0];
    assert_eq!(row["forecastExceeded"], false);
    assert_eq!(row["claims"]["startup"]["reason"], "scope_mismatch");
    assert_eq!(row["strict"]["claims"]["startup_safety"], "insufficient");
    trial.plan.attempts[0]
        .strict
        .as_mut()
        .unwrap()
        .dedicated_host_scope = Some(workload::Scope::Total);
    let report = trial.run();
    assert_eq!(
        report["attempts"][0]["claims"]["startup"]["reason"],
        "forecast_exceeded"
    );

    for line in &mut trial.lines {
        let peak = match line.line.as_mut().unwrap() {
            Line::Launch(launch) => launch
                .startup
                .as_mut()
                .unwrap()
                .start_peak
                .as_mut()
                .unwrap(),
            Line::Memory(memory) => memory.peak.as_mut().unwrap(),
            _ => unreachable!(),
        };
        let reading = peak.highest.as_mut().unwrap();
        reading.host_bytes = Some(2 << 30);
        reading.total_bytes = Some(reading.gpus[0].bytes + (2 << 30));
        if let Line::Memory(memory) = line.line.as_mut().unwrap() {
            memory
                .scenario
                .as_mut()
                .unwrap()
                .active
                .as_mut()
                .unwrap()
                .peak
                .clone_from(&memory.peak);
        }
    }
    let report = trial.run();
    let row = &report["attempts"][0];
    assert_eq!(
        row["claims"]["startup"]["reason"], "strict_comparison",
        "{report}"
    );
    assert_eq!(row["claims"]["fit"]["result"], "supported");
    assert_eq!(report["passed"], true);
}

#[test]
fn four_completed_streams_keep_the_failed_answer_and_the_unrun_repeat() {
    let mut trial = Trial::new();
    let plan = &mut trial.plan.attempts[0].scenarios[0];
    plan.requested.parallel_requests = 4;
    plan.waves[0].clients = 4;
    let mut repeat = plan.waves[0].clone();
    repeat.number = 2;
    repeat.relation = r::WorkloadRelation::Repeat;
    plan.waves.push(repeat);

    let Line::Memory(memory) = trial.lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    let scenario = memory.scenario.as_mut().unwrap();
    scenario.requested = Some(plan.requested);
    let observed = scenario.observed.as_mut().unwrap();
    observed.started = 4;
    observed.succeeded = 4;
    observed.most_at_once = 4;
    observed.prompt_tokens = 24;
    observed.completion_tokens = 8;
    let workload = scenario.workload.as_mut().unwrap();
    workload.set_result(r::MeasurementOutcome::Failed);
    let report = workload.report.as_mut().unwrap();
    report.set_stop(r::WorkloadStop::CheckFailed);
    let first = report.requests[0];
    for client in 2..=4 {
        report.requests.push(r::WorkloadRequest { client, ..first });
    }
    report.requests[3]
        .checks
        .as_mut()
        .unwrap()
        .set_sequence(r::CheckOutcome::Fail);
    for client in 1..=4 {
        report.requests.push(r::WorkloadRequest {
            wave: 2,
            client,
            role: first.role,
            terminal: r::WorkloadTerminal::Unrun.into(),
            checks: Some(r::WorkloadChecks::default()),
            ..Default::default()
        });
    }

    let report = trial.run();
    let row = &report["attempts"][0];
    assert_eq!(row["physicalClosure"], true, "{report}");
    assert_eq!(row["passed"], false);
    assert_eq!(row["claims"]["behavior"]["result"], "contradicted");
    assert_eq!(row["claims"]["transport"]["reason"], "incomplete_requests");
    assert_eq!(row["waves"][0]["successes"], 4);
    assert_eq!(row["waves"][0]["failures"], 0);
    for (client, request) in row["waves"][0]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        assert_eq!(request["terminal"], json!(r::WorkloadTerminal::Succeeded));
        let expected = if client == 3 {
            r::CheckOutcome::Fail
        } else {
            r::CheckOutcome::Pass
        };
        assert_eq!(request["checks"]["sequence"], json!(expected));
    }
    assert_eq!(row["waves"][1]["unrun"], 4);
    assert_eq!(row["waves"][1]["unknown"], 0);
}

#[test]
fn a_forecast_miss_blocks_dispatch_even_below_the_emergency_ceiling() {
    let mut trial = Trial::new();
    let forecast = 9_626_731_008u64;
    let observed = 12_202_730_736u64;
    let Line::Memory(memory) = trial.lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    let reading = memory.peak.as_mut().unwrap().highest.as_mut().unwrap();
    reading.gpus[0].bytes = 10_000_000_000;
    reading.host_bytes = Some(observed - reading.gpus[0].bytes);
    reading.total_bytes = Some(observed);
    reading.host_used_increase_bytes = Some(observed);
    let mut next = trial.plan.attempts[0].clone();
    next.attempt_id = "a".repeat(32);
    next.depends_on.push(ID.into());
    trial.plan.attempts.push(next.clone());

    for (limit, allowed) in [(30_000_000_000, true), (forecast, false)] {
        trial.plan.attempts[0].bounds.as_mut().unwrap()[0].bytes.0 = limit;
        let report = trial.replay(Some(&next.attempt_id));
        let row = &report["attempts"][0];
        assert_eq!(
            row["bounds"][0]["observedBytes"],
            observed.to_string(),
            "{report}"
        );
        assert_eq!(row["forecastExceeded"], !allowed);
        assert_eq!(report["gate"]["allowed"], allowed, "{report}");
        if !allowed {
            assert_eq!(observed - limit, 2_575_999_728);
            assert_eq!(row["claims"]["window"]["reason"], "forecast_exceeded");
            assert_eq!(report["gate"]["reason"], "prerequisite_failed");
        }
    }
}

#[test]
fn full_gpu_has_no_implicit_forecast_and_simulation_cannot_disprove_one() {
    let mut trial = Trial::new();
    trial.plan.attempts[0]
        .expected
        .inputs
        .set_memory_mode(r::MemoryMode::FullGpu);
    let Line::Launch(launch) = trial.lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    launch
        .inputs
        .as_mut()
        .unwrap()
        .set_memory_mode(r::MemoryMode::FullGpu);
    assert_eq!(
        trial.run()["attempts"][0]["claims"]["window"]["result"],
        "supported"
    );
    let bounds = trial.plan.attempts[0].bounds.take();
    assert_eq!(
        trial.run()["attempts"][0]["claims"]["window"]["reason"],
        "no_independent_bound"
    );
    trial.plan.attempts[0].bounds = bounds;
    trial.plan.attempts[0].bounds.as_mut().unwrap()[0].bytes.0 = 1;
    let Line::Launch(launch) = trial.lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    launch.eligibility.as_mut().unwrap().simulated = true;
    let report = trial.run();
    assert_eq!(report["passed"], false);
    assert_eq!(
        report["attempts"][0]["claims"]["window"]["result"],
        "insufficient"
    );
}

#[test]
fn missing_startup_does_not_borrow_the_successful_load_window() {
    let mut trial = Trial::new();
    trial.plan.attempts[0]
        .required_claims
        .push(workload::Claim::Startup);
    let bounds = trial.plan.attempts[0].bounds.as_mut().unwrap();
    bounds.push(workload::Bound {
        phase: workload::Phase::Startup,
        ..bounds[0].clone()
    });
    let report = trial.run();
    assert_eq!(report["passed"], false);
    assert_eq!(
        report["attempts"][0]["claims"]["startup"]["reason"],
        "incomplete_coverage"
    );
    assert_eq!(
        report["attempts"][0]["claims"]["window"]["result"],
        "supported"
    );
}

#[test]
fn missed_slot_below_bound_and_changed_frozen_settings_are_not_successes() {
    let mut trial = Trial::new();
    let Line::Memory(memory) = trial.lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    let coverage = memory.peak.as_mut().unwrap().coverage.as_mut().unwrap();
    coverage.end_since_launch_ms = 51;
    coverage.complete = false;
    coverage.missing_samples = 1;
    coverage.longest_gap_ms = Some(24);
    assert_eq!(
        trial.run()["attempts"][0]["claims"]["window"]["reason"],
        "incomplete_coverage"
    );
    let mut trial = Trial::new();
    trial.plan.attempts[0]
        .expected
        .inputs
        .maximum_context_tokens = None;
    assert_eq!(
        trial.run()["attempts"][0]["claims"]["custody"]["reason"],
        "provenance_mismatch"
    );
    let mut trial = Trial::new();
    trial.receipt["postflight"]["diskFreeBytes"] = json!("0");
    let report = trial.run();
    assert_eq!(report["passed"], false);
    assert_eq!(
        report["attempts"][0]["claims"]["safety"]["reason"],
        "reserve_unverified"
    );
}

#[test]
fn a_missing_receipt_cannot_erase_the_expected_request_count() {
    let mut trial = Trial::new();
    let mut second = trial.plan.attempts[0].clone();
    second.attempt_id = "d".repeat(32);
    trial.plan.attempts.push(second);
    let report = trial.run();
    assert_eq!(report["attempts"][1]["waves"][0]["unknown"], 1);
    assert_eq!(
        report["attempts"][1]["claims"]["custody"]["reason"],
        "missing_receipt"
    );
}

#[test]
fn growing_memory_can_disprove_a_bound_but_cannot_establish_headroom() {
    let mut trial = Trial::new();
    let catalog = fixture::catalog();
    let Line::Launch(launch) = trial.lines[0].line.as_ref().unwrap() else {
        unreachable!()
    };
    let Line::Memory(memory) = trial.lines[1].line.as_ref().unwrap() else {
        unreachable!()
    };
    for (bytes, expected) in [(23_000_000_000, "insufficient"), (1, "contradicted")] {
        trial.plan.attempts[0].bounds.as_mut().unwrap()[0].bytes.0 = bytes;
        let a = &trial.plan.attempts[0];
        let mut row = campaign::Row::new(a, None, &[]);
        row.eligible = true;
        comparisons::measure(
            &mut row,
            &comparisons::policy(&trial.plan, a),
            launch,
            Some(memory),
            true,
            &comparisons::Frozen::default(),
            &catalog,
        );
        assert_eq!(row.claims[&workload::Claim::Window].result, expected);
    }
}

const ID: &str = "22222222222222222222222222222222";

struct Trial {
    plan: Plan,
    lines: Vec<RecordLine>,
    receipt: Value,
    references: Option<(
        crate::sizing_fit::strict::EvidenceManifest,
        crate::sizing_fit::candidate::SizingCandidate,
    )>,
}

impl Trial {
    fn new() -> Self {
        let (_, _, mut lines) = unified_case();
        lines[0].record_id = "3".repeat(32);
        lines[1].record_id = "4".repeat(32);
        let Line::Launch(launch) = lines[0].line.as_mut().unwrap() else {
            unreachable!()
        };
        let machine = launch.machine.as_mut().unwrap();
        machine.os = "linux".into();
        machine.architecture = "arm64".into();
        machine.node_id = "PRIVATE_SENTINEL".into();
        let mut inputs = launch.inputs.clone().unwrap();
        inputs.engine_version.clear();
        let scenario = json!({"number":1,"requested":{"contextTokens":"8","parallelRequests":1},"fixture":"counting","stream":true,
             "thinking":"default","temperature":0,"maxTokens":2,"countTo":1,"finishReasons":["length"],"checks":["sequence"],"requestMs":1000,"waveMs":1000,
             "waves":[{"number":1,"role":"measured","clients":1,"relation":"distinct","group":1,"variant":1,"turns":1,"paddingUnits":0,"promptRange":[6,6],"completionRange":[2,2]}]});
        let value = json!({"suite":"workload-v1","campaignId":"1".repeat(32),"assessmentRevision":"fixture-revision",
            "nodeRevision":"node-build","catalogRevision":"fixture-revision","generatorDigest":"5".repeat(64),"nodeVersion":"v24",
            "attempts":[{"attemptId":ID,"host":1,"purpose":"pilot","path":"direct","durationMs":10000,"intervalMs":25,
             "expected":{"platform":"linux/arm64","runtime":"docker","memoryMethod":launch.memory_method,"inputs":inputs},
             "limits":{"maxAgeMs":100,"minHostAvailableBytes":"10","minDiskFreeBytes":"1"},
             "scenarios":[scenario],
             "selectedScenario":1,"requiredClaims":["transport","behavior","workload","timing","window"],"dependsOn":[],
             "bounds":[{"phase":"scenario","pool":"host","quantity":"synchronized_total","scope":"total","bytes":"23000000000"}]}]});
        let plan = Plan::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        let run = launch
            .development
            .as_mut()
            .unwrap()
            .controlled
            .as_mut()
            .unwrap();
        run.cleanup_confirmed = Some(true);
        run.end_since_launch_ms = Some(60);
        workload::attach_run(
            run,
            r::WorkloadRun {
                identity: Some(plan.identity(ID).unwrap()),
                outcome: r::MeasurementOutcome::Finished.into(),
                session_outcome: r::MeasurementOutcome::Finished.into(),
                preflight: Some(r::WorkloadReading {
                    age_ms: Some(0),
                    host_available_bytes: Some(100),
                    ..Default::default()
                }),
            },
        );
        let Line::Memory(memory) = lines[1].line.as_mut().unwrap() else {
            unreachable!()
        };
        let scenario = memory.scenario.as_mut().unwrap();
        scenario.active = None;
        let report = workload::parse_report(br#"{"stop":"complete","requests":[{"wave":1,"client":1,"role":"measured","relation":"distinct","group":1,"variant":1,"turns":1,"paddingUnits":0,"terminal":"succeeded","streamComplete":true,"finishReason":"length","checks":{"sequence":"pass"},"promptTokens":6,"completionTokens":2,"reusedTokens":0,"sendUs":100,"firstContentUs":1100,"lastContentUs":3100,"finishUs":5100}]}"#).unwrap();
        workload::attach_scenario(
            scenario,
            r::WorkloadScenario {
                identity: None,
                closure: r::MeasurementOutcome::Finished.into(),
                result: r::MeasurementOutcome::Finished.into(),
                report: Some(report),
            },
        );
        let peak = memory.peak.as_mut().unwrap();
        peak.interval_ms = 25;
        peak.reading_count = 1;
        let coverage = peak.coverage.as_mut().unwrap();
        coverage.start_since_launch_ms = 25;
        coverage.first_sample_since_launch_ms = Some(27);
        coverage.last_sample_since_launch_ms = Some(27);
        coverage.longest_gap_ms = Some(23);
        let quality = peak.read_quality.as_mut().unwrap();
        quality.attempted_reads = Some(1);
        for pool in &mut quality.pools {
            pool.usable_reads = Some(1);
            pool.last_usable_offset_ms = Some(2);
            pool.longest_gap_ms = Some(23);
        }
        let safe = json!({"ageMs":0,"hostAvailableBytes":"100","diskFreeBytes":"100"});
        let receipt = json!({"campaignId":plan.campaign_id,"attemptId":ID,"disposition":"completed","reason":"finished",
            "actual":{"generatorDigest":plan.generator_digest,"nodeVersion":"v24"}, "preflight":safe,"postflight":safe,"copyVerified":true,
            "terminal":{"outcome":"finished","sessionOutcome":"finished","reason":"finished","cleanupConfirmed":true,"publicationConfirmed":true,
            "launchKey":lines[0].key,"launchRecordId":lines[0].record_id,"scenarioRecords":[{"number":1,"recordId":lines[1].record_id}]}});
        Self {
            plan,
            lines,
            receipt,
            references: None,
        }
    }

    fn strict() -> Self {
        let mut trial = Trial::new();
        let (mut manifest, candidate, _) = unified_case();
        manifest.cells[0].attempt = None;
        let Line::Memory(memory) = trial.lines[1].line.as_mut().unwrap() else {
            unreachable!()
        };
        let peak = memory.peak.as_mut().unwrap();
        peak.highest.as_mut().unwrap().host_used_increase_bytes = Some(21_000_000_000);
        let scenario = memory.scenario.as_mut().unwrap();
        scenario.end_received_since_launch_ms = Some(50);
        scenario.active = Some(r::ActiveLoadEvidence {
            peak: Some(peak.clone()),
            source: r::EngineFactSource::EngineStatus.into(),
            timing_uncertainty_ms: Some(1),
            requests: vec![r::ConcurrentRequest {
                request_index: 1,
                progress_before_tokens: 1,
                progress_after_tokens: 1,
                context_tokens: Some(8),
            }],
            acquisitions: Some(r::LaunchTimeSpan {
                start_since_launch_ms: Some(26),
                end_since_launch_ms: Some(28),
            }),
        });
        let digest = manifest.digest().unwrap();
        trial.plan.attempts[0].strict = Some(workload::Strict {
            manifest_digest: digest.clone(),
            candidate_digest: Some(candidate.digest().unwrap()),
            dedicated_host_scope: None,
            cell_id: manifest.cells[0].id.clone(),
        });
        trial.plan.attempts[0]
            .required_claims
            .extend([workload::Claim::Fit, workload::Claim::Active]);
        trial.references = Some((manifest, candidate));

        trial
    }

    fn dedicated() -> Self {
        let mut trial = Self::strict();
        let attempt = &mut trial.plan.attempts[0];
        attempt.expected.platform = workload::Platform::LinuxAmd64;
        attempt.limits.min_device_free_bytes = Some(workload::Bytes(1));
        attempt.bounds = None;
        for field in ["preflight", "postflight"] {
            trial.receipt[field]["deviceFreeBytes"] = json!("100");
        }
        let Line::Launch(launch) = trial.lines[0].line.as_mut().unwrap() else {
            unreachable!()
        };
        let machine = launch.machine.as_mut().unwrap();
        machine.architecture = "amd64".into();
        machine.gpus[0].set_memory_architecture(r::MemoryArchitecture::Dedicated);
        launch
            .development
            .as_mut()
            .unwrap()
            .controlled
            .as_mut()
            .unwrap()
            .workload
            .as_mut()
            .unwrap()
            .preflight
            .as_mut()
            .unwrap()
            .device_free_bytes = Some(100);
        let Line::Memory(memory) = trial.lines[1].line.as_mut().unwrap() else {
            unreachable!()
        };
        let peak = memory.peak.as_mut().unwrap();
        let reading = peak.highest.as_mut().unwrap();
        reading.host_bytes = Some(3 << 30);
        reading.host_used_increase_bytes = None;
        reading.total_bytes = Some(reading.gpus[0].bytes + (3 << 30));
        peak.read_quality
            .as_mut()
            .unwrap()
            .pools
            .retain(|p| p.quantity() != r::MemoryQuantity::HostUsedIncrease);
        memory
            .scenario
            .as_mut()
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .peak = Some(peak.clone());
        let (manifest, candidate) = trial.references.as_mut().unwrap();
        candidate.sizing.host_memory.as_mut().unwrap().equation = (2u64 << 30).to_string();
        manifest.candidate_digest = Some(candidate.digest().unwrap());
        let reference = attempt.strict.as_mut().unwrap();
        reference
            .candidate_digest
            .clone_from(&manifest.candidate_digest);
        reference.manifest_digest = manifest.digest().unwrap();
        trial
    }

    fn run(&self) -> Value {
        self.replay(None)
    }

    fn replay(&self, before: Option<&str>) -> Value {
        let dir = tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let root = dir.path();
        fs::create_dir(root.join("receipts")).unwrap();
        fs::create_dir(root.join("records")).unwrap();
        if let Some((manifest, candidate)) = &self.references {
            for (folder, bytes) in [
                ("manifests", serde_json::to_vec(manifest).unwrap()),
                ("candidates", serde_json::to_vec(candidate).unwrap()),
            ] {
                let reference = self.plan.attempts[0].strict.as_ref().unwrap();
                let digest = if folder == "manifests" {
                    &reference.manifest_digest
                } else {
                    reference.candidate_digest.as_ref().unwrap()
                };
                fs::create_dir(root.join(folder)).unwrap();
                fs::write(root.join(format!("{folder}/{digest}.json")), bytes).unwrap();
            }
        }
        let mut receipt = self.receipt.clone();
        receipt["planDigest"] = json!(self.plan.digest().unwrap());
        let mut originals = Vec::new();
        let mut data = Vec::new();
        for mut line in self.lines.clone() {
            let identity = Some(self.plan.identity(ID).unwrap());
            match line.line.as_mut().unwrap() {
                Line::Launch(launch) => {
                    launch
                        .development
                        .as_mut()
                        .unwrap()
                        .controlled
                        .as_mut()
                        .unwrap()
                        .workload
                        .as_mut()
                        .unwrap()
                        .identity = identity
                }
                Line::Memory(memory) => {
                    memory
                        .scenario
                        .as_mut()
                        .unwrap()
                        .workload
                        .as_mut()
                        .unwrap()
                        .identity = identity
                }
                _ => unreachable!(),
            }
            let mut bytes = serde_json::to_vec(&line).unwrap();
            bytes.push(b'\n');
            originals.push(
                json!({"recordId":line.record_id,"sha256":hex::encode(Sha256::digest(&bytes))}),
            );
            data.extend(bytes);
        }
        fs::write(root.join(format!("records/{ID}.jsonl")), data).unwrap();
        receipt["records"] = json!(originals);
        fs::write(
            root.join(format!("receipts/{ID}.json")),
            receipt.to_string(),
        )
        .unwrap();
        assess_workload(
            &fixture::catalog(),
            "fixture-revision",
            &self.plan,
            root,
            before,
            false,
        )
    }
}
