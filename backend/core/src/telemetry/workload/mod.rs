//! Contracts for replayable, controlled workload experiments.
//!
//! Both the recorder and the offline assessor validate the same frozen inputs and caller facts.
//! The caller judges response content; these contracts never receive it.

use std::collections::BTreeSet;

use dotcore_proto::dotcore::telemetry::record::v1::{
    ControlledDevelopmentRun, DevelopmentScenario, MeasurementOutcome, QualificationSuite,
    WorkloadIdentity, WorkloadRun, WorkloadScenario, WorkloadSuite,
};

mod plan;
mod receipt;
mod report;
mod wire;

pub use plan::{
    Attempt, Bound, Bytes, Check, Claim, Expected, Fixture, Limits, MAX_PLAN_BYTES, Path, Phase,
    Plan, Platform, Pool, Purpose, Quantity, Runtime, Scenario, Scope, Strict, Thinking, Wave,
};
pub(crate) use receipt::ReceiptParser;
pub use receipt::{
    Actual, Disposition, MAX_RECEIPT_BYTES, Original, Reason, Receipt, ScenarioRecord, Terminal,
};
pub(crate) use report::peak_concurrency;
pub use report::{MAX_END_BYTES, parse_report};

/// Projects a planned run for historical readers without changing counters or cleanup facts.
pub fn attach_run(controlled: &mut ControlledDevelopmentRun, run: WorkloadRun) {
    controlled.set_suite(QualificationSuite::Unspecified);
    controlled.set_outcome(MeasurementOutcome::Unspecified);
    controlled.set_session_outcome(MeasurementOutcome::Unspecified);
    controlled.attempt_id = run.identity.as_ref().map(|id| id.attempt_id.clone());
    controlled.workload = Some(run);
}

/// Keeps a planned scenario ineligible to readers that do not understand the new evidence.
pub fn attach_scenario(scenario: &mut DevelopmentScenario, workload: WorkloadScenario) {
    scenario.set_outcome(MeasurementOutcome::Unspecified);
    scenario.verdict = None;
    scenario.workload = Some(workload);
}

fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
        && !value.starts_with('.')
}

fn hex_id(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && value.bytes().any(|b| b != b'0')
}

fn unique<T: Ord>(items: impl IntoIterator<Item = T>) -> bool {
    let mut seen = BTreeSet::new();
    items.into_iter().all(|item| seen.insert(item))
}
#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::telemetry::record::v1::{
        CheckOutcome, RequestLoad, WorkloadRelation, WorkloadReport, WorkloadRequest, WorkloadRole,
        WorkloadStop,
    };
    use serde_json::{Value, json};

    use super::*;

    const SCENARIO: &str = r#"{"number":1,"requested":{"contextTokens":"2048","parallelRequests":1},"fixture":"counting","stream":true,"thinking":"default","temperature":0,"maxTokens":98,"countTo":33,"finishReasons":["length"],"checks":["sequence"],"requestMs":10000,"waveMs":12000,"waves":[{"number":1,"role":"measured","clients":1,"relation":"distinct","group":1,"variant":1,"turns":1,"paddingUnits":200,"promptRange":[1950,2050],"completionRange":[98,98]}]}"#;
    const END: &str = r#"{"command":"end_workload","number":1,"observed":{"started":1,"succeeded":1,"mostAtOnce":1,"largestContextTokens":"2098","promptTokens":"2000","completionTokens":"98"},"report":{"stop":"complete","requests":[{"wave":1,"client":1,"role":"measured","relation":"distinct","group":1,"variant":1,"turns":1,"paddingUnits":200,"terminal":"succeeded","streamComplete":true,"finishReason":"length","checks":{"sequence":"pass"},"promptTokens":2000,"completionTokens":98,"reusedTokens":0,"sendUs":100,"firstContentUs":2200,"lastContentUs":5000,"finishUs":5100}]}}"#;

    #[test]
    fn replay_requires_exact_aggregates_and_preserves_zero() {
        let scenario: Scenario = serde_json::from_str(SCENARIO).unwrap();
        let (mut load, mut report) = end();
        let check = |report: &WorkloadReport, load: &RequestLoad| {
            scenario.validate_report(report, load, 5100)
        };
        assert_eq!(check(&report, &load).unwrap(), MeasurementOutcome::Finished);
        assert_eq!(report.requests[0].reused_tokens, Some(0));
        report.requests[0].reused_tokens = None;
        assert_eq!(check(&report, &load).unwrap(), MeasurementOutcome::Finished);
        report.requests[0].reused_tokens = Some(2001);
        assert!(check(&report, &load).is_err());
        report.requests[0].reused_tokens = Some(2000);
        load.prompt_tokens += 1;
        assert!(check(&report, &load).is_err());
        load.prompt_tokens -= 1;
        assert!(scenario.validate_report(&report, &load, 5099).is_err());
        report.requests[0].first_content_us = Some(5001);
        assert!(check(&report, &load).is_err());
    }

    #[test]
    fn a_settled_mismatch_is_valid_negative_evidence() {
        let scenario: Scenario = serde_json::from_str(SCENARIO).unwrap();
        let (load, mut report) = end();
        report.requests[0]
            .checks
            .as_mut()
            .unwrap()
            .set_sequence(CheckOutcome::Fail);
        report.set_stop(WorkloadStop::CheckFailed);
        assert_eq!(
            scenario.validate_report(&report, &load, 5100).unwrap(),
            MeasurementOutcome::Failed
        );
        assert_eq!(load.succeeded, 1);
        report.set_stop(WorkloadStop::Complete);
        assert!(scenario.validate_report(&report, &load, 5100).is_err());
    }

    #[test]
    fn control_is_closed_even_where_record_json_is_forward_readable() {
        let raw = END
            .split_once("\"report\":")
            .unwrap()
            .1
            .strip_suffix('}')
            .unwrap();
        for wrong in [
            raw.replace("\"client\":1", "\"client\":1,\"client\":1"),
            raw.replace(
                "\"client\":1",
                "\"content\":\"PRIVATE_SENTINEL\",\"client\":1",
            ),
            raw.replace("\"measured\"", "2"),
            raw.replace("\"measured\"", "\"unknown\""),
            raw.replace("\"pass\"", "null"),
            raw.replace("\"pass\"", "1"),
            raw.replace("\"sequence\"", "\"private\""),
            raw.replace("\"sendUs\"", "\"send_us\""),
        ] {
            assert!(parse_report(wrong.as_bytes()).is_err());
        }
    }

    #[test]
    fn canonical_plan_rejects_changed_inventory_and_private_fields() {
        let mut source = plan();
        let parse = |v: &Value| Plan::parse(&serde_json::to_vec(v).unwrap());
        let initial = parse(&source).unwrap();
        let digest = initial.digest().unwrap();
        assert_eq!(
            digest,
            Plan::parse(&serde_json::to_vec_pretty(&source).unwrap())
                .unwrap()
                .digest()
                .unwrap()
        );
        source["attempts"][0]["intervalMs"] = json!(30);
        assert_ne!(digest, parse(&source).unwrap().digest().unwrap());
        let attempt = source["attempts"][0].clone();
        source["attempts"].as_array_mut().unwrap().push(attempt);
        assert!(parse(&source).is_err());
        source["attempts"].as_array_mut().unwrap().pop();
        source["attempts"][0]["expected"]["inputs"]["launchArgumentTokens"] =
            json!(["PRIVATE_SENTINEL"]);
        assert!(parse(&source).is_err());
        for (field, value) in [
            ("requiredClaims", json!([])),
            ("selectedScenario", json!(2)),
            ("dependsOn", json!(["3".repeat(32)])),
        ] {
            let mut input = plan();
            input["attempts"][0][field] = value;
            assert!(parse(&input).is_err());
        }
    }

    #[test]
    fn four_clients_repeat_or_grow_then_edit() {
        let mut scenario: Scenario = serde_json::from_str(SCENARIO).unwrap();
        scenario.requested.parallel_requests = 4;
        let mut wave = scenario.waves[0].clone();
        wave.clients = 4;
        scenario.waves = (1..=4)
            .map(|number| Wave {
                number,
                variant: number,
                role: if number == 1 {
                    WorkloadRole::Warmup
                } else {
                    WorkloadRole::Measured
                },
                ..wave.clone()
            })
            .collect();
        assert_eq!(scenario.validate(120000).unwrap(), 16);
        scenario.waves = (1..=7)
            .map(|number| Wave {
                number,
                turns: number.min(6),
                variant: if number == 7 { 2 } else { 1 },
                relation: match number {
                    1 => WorkloadRelation::Distinct,
                    7 => WorkloadRelation::Edit,
                    _ => WorkloadRelation::Continuation,
                },
                edited_turn: (number == 7).then_some(2),
                ..wave.clone()
            })
            .collect();
        assert_eq!(scenario.validate(120000).unwrap(), 28);
        scenario.waves[6].edited_turn = Some(7);
        assert!(scenario.validate(120000).is_err());
        scenario.waves[6].edited_turn = Some(2);
        let mut fixed = scenario.waves[0].clone();
        fixed.turns = 32;
        fixed.relation = WorkloadRelation::Fixed;
        fixed.padding_units = 2048;
        let mut bounded = scenario.clone();
        bounded.waves = vec![fixed];
        assert_eq!(bounded.validate(120000).unwrap(), 4);
        for padding in [2049, u32::MAX] {
            bounded.waves[0].padding_units = padding;
            assert!(bounded.validate(120000).is_err());
        }
        // A repeat of an earlier turn does not invalidate a continuation of the deeper one.
        let mut repeat = scenario.waves[0].clone();
        repeat.relation = WorkloadRelation::Repeat;
        repeat.number = 3;
        let mut branch = scenario.clone();
        branch.waves.truncate(3);
        branch.waves[2].number = 4;
        branch.waves.insert(2, repeat);
        assert_eq!(branch.validate(120000).unwrap(), 16);
        scenario.waves[4].turns = 2;
        assert!(scenario.validate(120000).is_err());
    }

    #[test]
    fn max_width_report_checks_every_wave_and_half_open_interval() {
        let mut scenario: Scenario = serde_json::from_str(SCENARIO).unwrap();
        scenario.requested.parallel_requests = 16;
        let mut first = scenario.waves[0].clone();
        first.clients = 16;
        first.prompt_range = Some([u32::MAX, u32::MAX]);
        scenario.waves = vec![
            first.clone(),
            Wave {
                number: 2,
                variant: 2,
                ..first
            },
        ];
        let (mut observed, mut report) = end();
        let row = report.requests[0];
        report.requests.clear();
        for wave in 1..=2 {
            let send = (wave - 1) * 5100;
            for client in 1..=16 {
                report.requests.push(WorkloadRequest {
                    wave,
                    client,
                    variant: Some(wave),
                    prompt_tokens: Some(u32::MAX),
                    reused_tokens: Some(u32::MAX),
                    send_us: Some(send),
                    first_content_us: Some(send + 2200),
                    last_content_us: Some(send + 5000),
                    finish_us: Some(send + 5100),
                    ..row
                });
            }
        }
        observed.started = 32;
        observed.succeeded = 32;
        observed.most_at_once = 16;
        observed.prompt_tokens = u64::from(u32::MAX) * 32;
        observed.completion_tokens = 98 * 32;
        observed.largest_context_tokens = u64::from(u32::MAX) + 98;
        assert_eq!(
            scenario.validate_report(&report, &observed, 10200),
            Ok(MeasurementOutcome::Finished)
        );
        report.requests[16].send_us = Some(5099);
        assert!(scenario.validate_report(&report, &observed, 10200).is_err());
        report.requests[16].send_us = Some(5100);
        report.requests[17].client = 1;
        assert!(scenario.validate_report(&report, &observed, 10200).is_err());
        report.requests[17].client = 2;
        observed.most_at_once = 17;
        assert!(scenario.validate_report(&report, &observed, 10200).is_err());
        scenario.waves.push(Wave {
            number: 3,
            variant: 3,
            ..scenario.waves[0].clone()
        });
        assert!(scenario.validate(120000).is_err());
    }

    #[test]
    fn largest_control_has_room_for_activity_and_framing() {
        // Bound even impossible combinations by using all fields, the widest applicable
        // check set, the longest names and full-width counters for every row.
        let row = json!({
            "wave": u32::MAX, "client": u32::MAX, "role": "diagnostic",
            "relation": "continuation", "group": u32::MAX, "variant": u32::MAX,
            "turns": u32::MAX, "editedTurn": u32::MAX, "paddingUnits": u32::MAX,
            "terminal": "memory_refused", "streamComplete": false, "finishReason": "tool_calls",
            "checks": {
                "answerMatch": "unsupported", "thinkingControl": "unsupported",
                "reasoningSeparated": "unsupported"
            },
            "mismatch": "wrong_value", "mismatchPosition": u32::MAX,
            "promptTokens": u32::MAX, "completionTokens": u32::MAX, "reusedTokens": u32::MAX,
            "sendUs": u32::MAX, "firstContentUs": u32::MAX,
            "lastContentUs": u32::MAX, "finishUs": u32::MAX
        });
        let max = u64::MAX.to_string();
        let frame = json!({
            "command": "end_workload", "number": u32::MAX,
            "observed": {
                "started": u32::MAX, "succeeded": u32::MAX, "cancelled": u32::MAX,
                "memoryRefused": u32::MAX, "otherErrors": u32::MAX, "rejected": u32::MAX,
                "mostAtOnce": u32::MAX, "promptTokens": max, "completionTokens": max,
                "largestContextTokens": max
            },
            "report": {"stop": "transport_failed", "requests": vec![row;32]},
            "activity": {
                "baselineSinceLaunchMs": max, "observedSinceLaunchMs": max, "heldSinceLaunchMs": max,
                "requests": vec![json!({
                    "requestIndex": u32::MAX, "progressAfterTokens": max, "contextTokens": max
                });16]
            }
        });
        let encoded = serde_json::to_vec(&frame).unwrap();
        assert_eq!(encoded.len() + 1, MAX_END_BYTES + 1);
        assert_eq!(8 * (encoded.len() + 1), 176032);
        let mut raw = serde_json::to_vec(&frame["report"]).unwrap();
        let report = parse_report(&raw).unwrap();
        assert_eq!(report.requests.len(), 32);
        let stored = serde_json::to_vec(&report).unwrap();
        assert_eq!(
            serde_json::from_slice::<WorkloadReport>(&stored).unwrap(),
            report
        );
        // Proto JSON expands named values; this is the report contribution to the stored line.
        assert_eq!(stored.len(), 23_734);
        assert!(
            Scenario::validate_report(
                &serde_json::from_str(SCENARIO).unwrap(),
                &report,
                &RequestLoad::default(),
                u64::MAX
            )
            .is_err()
        );
        raw.resize(MAX_END_BYTES + 1, b' ');
        assert!(parse_report(&raw).is_err());
    }

    #[test]
    fn planned_evidence_projects_no_legacy_success() {
        let plan = Plan::parse(&serde_json::to_vec(&plan()).unwrap()).unwrap();
        let identity = Some(plan.identity(&"2".repeat(32)).unwrap());
        let finished = MeasurementOutcome::Finished;
        let mut controlled = ControlledDevelopmentRun {
            outcome: finished.into(),
            session_outcome: finished.into(),
            cleanup_confirmed: Some(true),
            ..Default::default()
        };
        attach_run(
            &mut controlled,
            WorkloadRun {
                identity: identity.clone(),
                outcome: finished.into(),
                session_outcome: finished.into(),
                preflight: None,
            },
        );
        let (load, report) = end();
        let mut scenario = DevelopmentScenario {
            number: 1,
            observed: Some(load),
            outcome: finished.into(),
            ..Default::default()
        };
        attach_scenario(
            &mut scenario,
            WorkloadScenario {
                identity,
                closure: finished.into(),
                result: finished.into(),
                report: Some(report),
            },
        );
        let mut old_run = serde_json::to_value(controlled).unwrap();
        let mut old_window = serde_json::to_value(scenario).unwrap();
        assert_eq!(
            old_run["workload"]["outcome"],
            "MEASUREMENT_OUTCOME_FINISHED"
        );
        assert_eq!(
            old_window["workload"]["result"],
            "MEASUREMENT_OUTCOME_FINISHED"
        );
        old_run.as_object_mut().unwrap().remove("workload");
        old_window.as_object_mut().unwrap().remove("workload");
        let run: ControlledDevelopmentRun = serde_json::from_value(old_run).unwrap();
        let window: DevelopmentScenario = serde_json::from_value(old_window).unwrap();
        assert_eq!(run.outcome(), MeasurementOutcome::Unspecified);
        assert_eq!(run.session_outcome(), MeasurementOutcome::Unspecified);
        assert_eq!(run.suite(), QualificationSuite::Unspecified);
        assert_eq!(run.cleanup_confirmed, Some(true));
        assert_eq!(window.outcome(), MeasurementOutcome::Unspecified);
        assert_eq!(window.observed, Some(load));
    }

    #[test]
    fn limits_do_not_confuse_missing_zero_and_stale() {
        use dotcore_proto::dotcore::telemetry::record::v1::WorkloadReading;

        let plan = Plan::parse(&serde_json::to_vec(&plan()).unwrap()).unwrap();
        let limits = &plan.attempts[0].limits;
        let mut reading = WorkloadReading {
            age_ms: Some(0),
            host_available_bytes: Some(1000),
            ..Default::default()
        };
        assert_eq!(limits.check(&reading), Err(Reason::ReadingMissing));
        reading.device_free_bytes = Some(0);
        assert_eq!(limits.check(&reading), Err(Reason::Reserve));
        reading.device_free_bytes = Some(1000);
        assert_eq!(limits.check(&reading), Ok(()));
        reading.age_ms = Some(1001);
        assert_eq!(limits.check(&reading), Err(Reason::ReadingStale));
    }

    #[test]
    fn receipts_must_match_the_whole_plan_and_name_a_known_attempt() {
        let plan = Plan::parse(&serde_json::to_vec(&plan()).unwrap()).unwrap();
        let mut value = json!({
            "campaignId":plan.campaign_id, "planDigest":plan.digest().unwrap(),
            "attemptId":plan.attempts[0].attempt_id, "disposition":"interrupted", "reason":"missing_terminal"
        });
        let parser = ReceiptParser::new(&plan).unwrap();
        assert!(parser.parse(&serde_json::to_vec(&value).unwrap()).is_ok());
        for (field, wrong) in [
            ("campaignId", "a".repeat(32)),
            ("planDigest", "b".repeat(64)),
            ("attemptId", "c".repeat(32)),
        ] {
            let original = value[field].take();
            value[field] = json!(wrong);
            assert!(
                parser.parse(&serde_json::to_vec(&value).unwrap()).is_err(),
                "{field}"
            );
            value[field] = original;
        }
    }

    #[test]
    fn receipt_never_recovers_a_lost_acknowledgement_from_originals() {
        let plan = Plan::parse(&serde_json::to_vec(&plan()).unwrap()).unwrap();
        let mut value = json!({
            "campaignId":plan.campaign_id, "planDigest":plan.digest().unwrap(), "attemptId":"2".repeat(32),
            "disposition":"interrupted", "reason":"missing_terminal",
            "records":[{"recordId":"3".repeat(32),"sha256":"4".repeat(64)}], "copyVerified":true,
            "postflight":{"ageMs":0,"hostAvailableBytes":"0","pressure":"normal"}
        });
        let parser = ReceiptParser::new(&plan).unwrap();
        let parse = |v: &Value| parser.parse(&serde_json::to_vec(v).unwrap());
        let receipt = parse(&value).unwrap();
        assert!(receipt.terminal.is_none());
        assert_eq!(serde_json::to_value(receipt).unwrap(), value);
        value["disposition"] = json!("completed");
        assert!(parse(&value).is_err());
        value["terminal"] = json!({
            "outcome":"finished","sessionOutcome":"finished","reason":"finished",
            "cleanupConfirmed":true, "publicationConfirmed":true,
            "launchKey":{"deploymentId":"fixture","lifecycleGeneration":"1","engineStart":"1"},
            "launchRecordId":"3".repeat(32),"scenarioRecords":[]
        });
        assert!(parse(&value).is_ok());
        value["terminal"]["handle"] = json!("PRIVATE_SENTINEL");
        assert!(parse(&value).is_err());
    }

    fn end() -> (RequestLoad, WorkloadReport) {
        let value: Value = serde_json::from_str(END).unwrap();
        (
            serde_json::from_value(value["observed"].clone()).unwrap(),
            parse_report(&serde_json::to_vec(&value["report"]).unwrap()).unwrap(),
        )
    }

    fn plan() -> Value {
        json!({
            "suite":"workload-v1", "campaignId":"1".repeat(32), "assessmentRevision":"v1",
            "nodeRevision":"a".repeat(40), "catalogRevision":"b".repeat(40),
            "generatorDigest":"c".repeat(64), "nodeVersion":"v24.1.0",
            "attempts":[{
                "attemptId":"2".repeat(32),"host":1,"purpose":"pilot","path":"direct",
                "durationMs":120000,"intervalMs":25,"selectedScenario":1,
                "requiredClaims":["behavior"],"dependsOn":[],
                "scenarios":[serde_json::from_str::<Value>(SCENARIO).unwrap()],
                "limits":{"maxAgeMs":1000,"minHostAvailableBytes":"1000","minDeviceFreeBytes":"1000","minDiskFreeBytes":"1"},
                "expected":{"platform":"linux/amd64","runtime":"docker",
                    "memoryMethod":{"host":"HOST_MEMORY_METHOD_CGROUP_CHARGED_LESS_PAGE_CACHE",
                        "gpuScope":"ATTRIBUTED_SCOPE_ACCELERATOR","gpuSource":"GPU_MEMORY_SOURCE_PROCESS_OBSERVATIONS"},
                    "inputs":{"modelId":"m","configurationId":"cfg","profileId":"p","hardwareClassId":"class",
                        "modelArtifactBindingId":"binding","modelArtifactId":"artifact","engineReleaseId":"release",
                        "engineArtifactId":"build","memoryMode":"MEMORY_MODE_BY_CONTEXT","engineCache":"ENGINE_CACHE_STATE_NONE",
                        "engineParameterValues":[{"parameterId":"context-per-request","unsignedInteger":"4096"}]}
                }
            }]
        })
    }
}
