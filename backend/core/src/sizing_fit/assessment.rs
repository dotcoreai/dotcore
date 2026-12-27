//! Assesses a planned set of controlled measurements, including excluded fit points.
//!
//! The plan identifies attempts that left no records. Caller checks and sizing admission
//! have different evidence requirements and are never substituted for one another.

use std::{collections::BTreeSet, time::Duration};

use dotcore_catalog::Catalog;
use dotcore_proto::dotcore::telemetry::record::v1::{
    CheckOutcome, LaunchInputs, MeasurementOutcome, QualificationCase, QualificationSuite,
    RecordLine, StartupOutcome, record_line::Line,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    FitEquation, FitRequest, ObservedQuantity, SeriesSelection, evaluate_records, evidence,
    launch_readings, select,
};
use crate::telemetry::qualification::valid_verdict;

/// One expected independent launch and its ordered checks, fixed before measurement.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    pub attempt_id: String,
    pub model_id: String,
    pub profile_id: String,
    pub suite: QualificationSuite,
    pub cases: Vec<QualificationCase>,
}

/// Reports each expected launch from deduplicated evidence, preserving conflicting copies.
pub fn assess(
    catalog: &Catalog,
    attempts: &[Attempt],
    lines: &[RecordLine],
) -> Result<Vec<Value>, &'static str> {
    let mut ids = BTreeSet::new();
    if attempts.is_empty()
        || attempts.iter().any(|a| {
            a.suite != QualificationSuite::ChatV1
                || a.cases.is_empty()
                || a.cases.contains(&QualificationCase::Unspecified)
                || a.cases.iter().collect::<BTreeSet<_>>().len() != a.cases.len()
                || a.attempt_id.len() != 32
                || !a
                    .attempt_id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || a.attempt_id.bytes().all(|b| b == b'0')
                || !ids.insert(&a.attempt_id)
        })
    {
        return Err("expected unique chat-v1 attempts with fresh IDs and distinct known cases");
    }
    let mut seen = BTreeSet::new();
    let conflicts = lines
        .iter()
        .filter_map(|l| (!seen.insert(&l.record_id)).then_some(&l.record_id))
        .collect::<BTreeSet<_>>();
    Ok(attempts
        .iter()
        .map(|a| assess_one(catalog, a, lines, &conflicts))
        .collect())
}

fn assess_one(
    catalog: &Catalog,
    a: &Attempt,
    lines: &[RecordLine],
    conflicts: &BTreeSet<&String>,
) -> Value {
    let launches = lines
        .iter()
        .filter_map(|line| {
            let Line::Launch(launch) = line.line.as_ref()? else {
                return None;
            };
            let run = launch.development.as_ref()?.controlled.as_ref()?;
            (run.attempt_id.as_ref() == Some(&a.attempt_id)).then_some((line, launch, run))
        })
        .collect::<Vec<_>>();
    let mut report =
        json!({"attempt_id":a.attempt_id,"expected":a.cases,"status":"missing_launch"});
    if launches.is_empty() {
        return report;
    }
    report["status"] = json!("ambiguous_launch");
    let [(line, launch, run)] = launches.as_slice() else {
        return report;
    };
    let Some(key) = &line.key else { return report };
    let related = lines
        .iter()
        .filter(|l| l.key.as_ref() == Some(key))
        .cloned()
        .collect::<Vec<_>>();
    if related
        .iter()
        .any(|l| l.record_id.is_empty() || conflicts.contains(&l.record_id))
        || related
            .iter()
            .filter(|l| matches!(l.line, Some(Line::Launch(_))))
            .count()
            != 1
    {
        return report;
    }
    let mut scenarios = related
        .iter()
        .filter_map(|l| {
            let Line::Memory(m) = l.line.as_ref()? else {
                return None;
            };
            Some((m.scenario.as_ref()?.number, &l.record_id, m))
        })
        .collect::<Vec<_>>();
    scenarios.sort_by_key(|s| s.0);
    let missing = a
        .cases
        .iter()
        .enumerate()
        .filter_map(|(index, case)| {
            let present = scenarios.iter().any(|(number, _, memory)| {
                *number as usize == index + 1
                    && memory
                        .scenario
                        .as_ref()
                        .and_then(|s| s.verdict.as_ref())
                        .is_some_and(|v| v.case() == *case)
            });
            (!present).then_some(case)
        })
        .collect::<Vec<_>>();
    report["missing_cases"] = json!(missing);
    let mut complete = run.suite() == a.suite
        && run.cleanup_confirmed == Some(true)
        && run.session_outcome() == MeasurementOutcome::Finished
        && run.outcome() == MeasurementOutcome::Finished
        && launch
            .startup
            .as_ref()
            .is_some_and(|s| s.outcome() == StartupOutcome::Ready)
        && launch
            .inputs
            .as_ref()
            .is_some_and(|i| i.model_id == a.model_id && i.profile_id == a.profile_id)
        && scenarios.len() == a.cases.len()
        && related.len() == scenarios.len() + 1;
    let mut failed = false;
    let mut rates = Vec::new();
    let mut firsts = Vec::new();
    let mut results = Vec::new();
    for (index, (number, id, memory)) in scenarios.iter().enumerate() {
        let s = memory.scenario.as_ref().expect("only numbered scenarios");
        results.push(json!({"record_id":id,"scenario":s,"peak":memory.peak}));
        let (Some(v), Some(load)) = (&s.verdict, &s.observed) else {
            complete = false;
            continue;
        };
        if *number as usize != index + 1
            || a.cases.get(index) != Some(&v.case())
            || !valid_verdict(
                v,
                load,
                Duration::from_millis(s.end_received_since_launch_ms.unwrap_or_default()),
            )
        {
            complete = false;
            continue;
        }
        let checks = [
            v.answer_match(),
            v.thinking_control(),
            v.reasoning_separated(),
            v.tool_parsed(),
            v.arguments_match(),
            v.expected_refusal(),
        ];
        failed |= checks.contains(&CheckOutcome::Fail) || s.outcome() == MeasurementOutcome::Failed;
        complete &= s.outcome() == MeasurementOutcome::Finished
            && load.started == 1
            && (load.succeeded, load.rejected)
                == if v.case() == QualificationCase::Refusal {
                    (0, 1)
                } else {
                    (1, 0)
                }
            && load.other_errors == 0
            && load.memory_refused == 0
            && load.cancelled == 0
            && load.timed_out_waiting == 0
            && !checks
                .iter()
                .any(|c| matches!(c, CheckOutcome::Unsupported | CheckOutcome::Unobserved));
        if let Some(t) = &v.timing
            && v.case() != QualificationCase::StreamWarmup
        {
            let first = t.first_content_us.unwrap();
            firsts.push(first);
            rates.push(
                f64::from(t.remaining_tokens.unwrap()) * 1e6
                    / (t.finish_us.unwrap() - first) as f64,
            );
        }
    }
    if firsts.len() == 3 && complete && !failed {
        firsts.sort_unstable();
        rates.sort_by(f64::total_cmp);
        report["median"] = json!({"first_content_us":firsts[1],"tokens_per_second":rates[1]});
    }
    report["status"] = json!(if failed {
        "failed"
    } else if complete {
        "passed"
    } else {
        "incomplete"
    });
    report["launch_record_id"] = json!(line.record_id);
    report["launch_key"] = json!(key);
    report["run"] = json!(run);
    report["build"] = json!(launch.build);
    report["machine"] = json!(launch.machine);
    report["method"] = json!(launch.memory_method);
    report["startup"] = json!(launch.startup);
    report["scenarios"] = json!(results);
    if let Some(i) = &launch.inputs {
        report["inputs"] = json!({
            "model": i.model_id, "profile": i.profile_id, "configuration": i.configuration_id,
            "binding": i.model_artifact_binding_id, "artifact": i.model_artifact_id,
            "auxiliary_artifacts": i.auxiliary_artifact_ids,
            "release": i.engine_release_id, "engine_artifact": i.engine_artifact_id,
            "hardware_class": i.hardware_class_id, "mode": i.memory_mode(),
            "parameters": i.engine_parameter_values, "options": i.option_values,
            "free_before_start": i.free_before_start, "claim": i.whole_pool_claim,
        });
        report["sizing"] = sizing(catalog, i, &related);
    }
    report
}

// Use actual admission, including ambiguity between multiple scenarios, not a second set of rules.
fn sizing(catalog: &Catalog, i: &LaunchInputs, lines: &[RecordLine]) -> Value {
    let Some(binding) = &i.model_artifact_binding_id else {
        return json!({"points":0,"reason":"missing binding"});
    };
    let (readings, unpaired) = launch_readings(lines);
    let request = FitRequest {
        model_id: i.model_id.clone(),
        configuration_id: i.configuration_id.clone(),
        hardware_class_id: i.hardware_class_id.clone(),
        binding_id: binding.clone(),
        equation: FitEquation::Estimate("acceleratorMemory".into()),
        parameters: vec![],
        observed: if readings.iter().any(|reading| reading.unified()) {
            ObservedQuantity::TotalMemoryUse
        } else {
            ObservedQuantity::AttributedBytes
        },
        series: SeriesSelection::AllRealizable,
        include_custom_argument_records: false,
        include_simulated_records: false,
    };
    let equation = dotcore_catalog::SizingFitEquation::Estimate("acceleratorMemory");
    match select(catalog, &request, equation, &[], &readings, unpaired) {
        Ok(selection) => {
            let (evaluated, mut skipped) = evaluate_records(&selection, &request.observed);
            let points = evidence::fit_launches(&selection, &evaluated, &mut skipped);
            json!({"points":points.len(),"skipped":skipped})
        }
        Err(e) => json!({"points":0,"reason":e.to_string()}),
    }
}
