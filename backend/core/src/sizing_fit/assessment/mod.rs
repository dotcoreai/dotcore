//! Assesses a planned set of controlled measurements, including excluded fit points.
//!
//! The plan identifies attempts that left no records. Caller checks and sizing admission
//! have different evidence requirements and are never substituted for one another.

use std::{collections::BTreeSet, time::Duration};

use dotcore_catalog::Catalog;
use dotcore_proto::dotcore::telemetry::record::v1::{
    CheckOutcome, LaunchInputs, LaunchTimeSpan, MeasurementOutcome, QualificationCase,
    QualificationSuite, RecordLine, Startup, StartupDiagnostics, StartupExtractionOutcome,
    StartupObservationStatus, StartupOutcome, StartupStageKind, StartupTimingSource,
    record_line::Line,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    FitEquation, FitRequest, ObservedQuantity, SeriesSelection, evaluate_records, evidence,
    launch_readings, select,
};
use crate::telemetry::qualification::valid_verdict;

mod campaign;
mod comparisons;
mod metrics;
mod package;

pub use campaign::assess_workload;
pub use package::read_plan;

#[cfg(test)]
mod workload_tests;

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
    let mut complete = run.workload.is_none()
        && run.suite() == a.suite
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
        complete &= s.workload.is_none();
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
    report["startup_diagnosis"] = json!(launch.startup.as_ref().map(startup_diagnosis));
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

// Assessment has no frozen demand or coverage policy. Only the strict comparison judges safety.
fn startup_diagnosis(startup: &Startup) -> Value {
    let diagnostics = startup
        .evidence
        .as_ref()
        .and_then(|e| e.diagnostics.as_ref());
    let peak = startup.start_peak.as_ref();
    let mut report = json!({
        "diagnostics_recorded": diagnostics.is_some(),
        "longest_unexplained": null,
        "readers": null,
        "gaps": null,
        "synchronization_limit_ms": null,
        "observed_lower_bounds": peak.and_then(|p| p.highest.as_ref()),
        "sampling_coverage": peak.and_then(|p| p.coverage.as_ref()),
        "safety": "not_assessed",
    });
    let Some(diagnostics) = diagnostics else {
        return report;
    };

    report["longest_unexplained"] = longest_unexplained(diagnostics, startup.duration_ms);
    report["synchronization_limit_ms"] = json!(diagnostics.synchronization_limit_ms);
    report["readers"] = reader_costs(diagnostics);
    report["gaps"] = gap_summaries(diagnostics, startup.duration_ms);
    report
}

// Subtract only the union of observed activities. A probe count cannot fill the waits
// between probes, and a duration without aligned endpoints cannot locate an activity.
fn longest_unexplained(diagnostics: &StartupDiagnostics, duration: u64) -> Value {
    use StartupStageKind as Kind;

    let mut activities = diagnostics
        .stages
        .iter()
        .filter(|stage| {
            stage.status() == StartupObservationStatus::Observed
                && stage.count != Some(0)
                && match stage.source() {
                    StartupTimingSource::RecorderMonotonic
                    | StartupTimingSource::RuntimeObservation => true,
                    StartupTimingSource::AlignedEngineOutput => {
                        diagnostics.extraction() == StartupExtractionOutcome::Complete
                    }
                    _ => false,
                }
                && matches!(
                    stage.kind(),
                    Kind::ReadinessProbe
                        | Kind::ContextVerification
                        | Kind::MainLoad
                        | Kind::DraftLoad
                        | Kind::ProjectorLoad
                        | Kind::Allocation
                        | Kind::Warmup
                        | Kind::Compilation
                )
        })
        .filter_map(|stage| {
            // Reject invalid evidence before shrinking either edge. Only the interior
            // is covered for every possible placement within the timing uncertainty.
            let (start, end) = interval(stage.span?, duration)?;
            let uncertainty = stage.timing_uncertainty_ms?;
            let start = start.checked_add(uncertainty)?;
            let end = end.checked_sub(uncertainty)?;
            (start < end).then_some((start, end))
        })
        .collect::<Vec<_>>();
    activities.sort_unstable();

    let mut covered_until = 0;
    let mut longest = 0..0;
    for (start, end) in activities.into_iter().chain([(duration, duration)]) {
        if start.saturating_sub(covered_until) > longest.end - longest.start {
            longest = covered_until..start;
        }
        covered_until = covered_until.max(end);
    }
    json!({
        "start_ms": longest.start,
        "end_ms": longest.end,
        "duration_ms": longest.end - longest.start,
    })
}

fn reader_costs(diagnostics: &StartupDiagnostics) -> Value {
    Value::Array(
        diagnostics
            .sources
            .iter()
            .map(|s| {
                let unfinished = s
                    .attempted_reads
                    .zip(s.completed_reads)
                    .and_then(|(started, completed)| started.checked_sub(completed));
                json!({
                    "source": s.source(),
                    "gpu_index": s.gpu_index,
                    "attempted_reads": s.attempted_reads,
                    "completed_reads": s.completed_reads,
                    "first_completion_ms": s.first_acquisition.and_then(|a| a.end_since_launch_ms),
                    "unfinished_reads": unfinished,
                    "skipped_slots": s.skipped_slots,
                    "late_reads": s.late_reads,
                    "max_acquisition_us": s.max_acquisition_us,
                    "max_scheduling_lag_us": s.max_scheduling_lag_us,
                })
            })
            .collect(),
    )
}

fn gap_summaries(diagnostics: &StartupDiagnostics, duration: u64) -> Value {
    Value::Array(
        diagnostics
            .gaps
            .iter()
            .map(|group| {
                let longest = group
                    .spans
                    .iter()
                    .chain(&group.worst_omitted)
                    .filter(|gap| gap.slots > 0)
                    .filter_map(|gap| {
                        let (start, end) = interval(gap.span?, duration)?;
                        Some((end - start, gap.reason()))
                    })
                    .max_by_key(|(length, _)| *length);
                json!({
                    "source": group.source(),
                    "quantity": group.quantity(),
                    "gpu_index": group.gpu_index,
                    "overflow_spans": group.overflow_spans,
                    "longest_recorded_ms": longest.map(|(ms, _)| ms),
                    "reason": longest.map(|(_, reason)| reason),
                })
            })
            .collect(),
    )
}

fn interval(span: LaunchTimeSpan, duration: u64) -> Option<(u64, u64)> {
    let start = span.start_since_launch_ms?;
    let end = span.end_since_launch_ms?;
    (start < end && end <= duration).then_some((start, end))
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

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::telemetry::record::v1::{
        StartupEvidence, StartupGap, StartupGapReason, StartupGapSummary, StartupReadSource,
        StartupSourceQuality, StartupStage,
    };

    use super::*;

    #[test]
    fn unexplained_time_uses_only_the_union_of_reliable_activity_spans() {
        use StartupStageKind as Kind;

        let activity = |kind: Kind, start, end| StartupStage {
            kind: kind.into(),
            source: StartupTimingSource::RecorderMonotonic.into(),
            status: StartupObservationStatus::Observed.into(),
            timing_uncertainty_ms: Some(0),
            span: Some(span(start, end)),
            ..Default::default()
        };
        let stages = vec![
            activity(Kind::ContextVerification, 80, 90),
            activity(Kind::MainLoad, 10, 30),
            activity(Kind::ReadinessProbe, 15, 20),
            activity(Kind::Allocation, 25, 40),
            activity(Kind::IdentityVerified, 40, 80),
            activity(Kind::EngineReady, 60, 60),
            activity(Kind::Warmup, 40, 101),
            activity(Kind::DraftLoad, 80, 40),
            StartupStage {
                source: StartupTimingSource::EngineReported.into(),
                duration_ms: Some(40),
                ..activity(Kind::Compilation, 40, 80)
            },
        ];
        let diagnostics = StartupDiagnostics {
            stages,
            ..Default::default()
        };
        assert_eq!(
            longest_unexplained(&diagnostics, 100),
            json!({"start_ms":40,"end_ms":80,"duration_ms":40})
        );

        // A bounded projector load explains only its interior, not its rounded edges.
        let projector = StartupDiagnostics {
            stages: vec![StartupStage {
                timing_uncertainty_ms: Some(1),
                ..activity(Kind::ProjectorLoad, 40, 80)
            }],
            ..Default::default()
        };
        assert_eq!(
            longest_unexplained(&projector, 100),
            json!({"start_ms":0,"end_ms":41,"duration_ms":41})
        );

        let mut unanchored = activity(Kind::Compilation, 0, 100);
        unanchored.span = None;
        unanchored.duration_ms = Some(100);
        let unexplained = |stage| {
            let diagnostics = StartupDiagnostics {
                stages: vec![stage],
                ..Default::default()
            };
            longest_unexplained(&diagnostics, 100)["duration_ms"].clone()
        };
        assert_eq!(unexplained(unanchored), 100);
        let mut unknown = activity(Kind::MainLoad, 0, 100);
        unknown.timing_uncertainty_ms = None;
        assert_eq!(unexplained(unknown), 100);
        let mut ambiguous = activity(Kind::Warmup, 0, 100);
        ambiguous.set_source(StartupTimingSource::AlignedEngineOutput);
        assert_eq!(unexplained(ambiguous), 100);

        let mut aligned = StartupDiagnostics {
            extraction: StartupExtractionOutcome::Ambiguous.into(),
            stages: vec![ambiguous],
            ..Default::default()
        };
        assert_eq!(longest_unexplained(&aligned, 100)["duration_ms"], 100);
        aligned.set_extraction(StartupExtractionOutcome::Complete);
        assert_eq!(longest_unexplained(&aligned, 100)["duration_ms"], 0);
        let mut uncertain = activity(Kind::ReadinessProbe, 0, 100);
        uncertain.set_status(StartupObservationStatus::Uncertain);
        assert_eq!(unexplained(uncertain), 100);
        uncertain.set_status(StartupObservationStatus::Unavailable);
        assert_eq!(unexplained(uncertain), 100);
        let invalid_spans = [(10, 12, 1), (1, 50, u64::MAX), (0, 5, 6), (0, 101, 2)];
        for (start, end, uncertainty) in invalid_spans {
            let mut invalid = activity(Kind::ContextVerification, start, end);
            invalid.timing_uncertainty_ms = Some(uncertainty);
            assert_eq!(unexplained(invalid), 100);
        }
    }

    #[test]
    fn reader_cost_and_gap_overflow_are_not_a_peak_verdict() {
        let source = StartupReadSource::HardwareSnapshot;
        let startup = Startup {
            duration_ms: 100,
            evidence: Some(StartupEvidence {
                diagnostics: Some(StartupDiagnostics {
                    synchronization_limit_ms: Some(5),
                    sources: vec![StartupSourceQuality {
                        source: source.into(),
                        attempted_reads: Some(3),
                        completed_reads: Some(2),
                        skipped_slots: Some(1),
                        max_acquisition_us: Some(26_000),
                        max_scheduling_lag_us: Some(600),
                        ..Default::default()
                    }],
                    gaps: vec![StartupGapSummary {
                        source: source.into(),
                        spans: vec![StartupGap {
                            span: Some(span(0, 5)),
                            reason: StartupGapReason::Late.into(),
                            slots: 1,
                        }],
                        overflow_spans: Some(2),
                        worst_omitted: Some(StartupGap {
                            span: Some(span(75, 100)),
                            reason: StartupGapReason::ReaderBusy.into(),
                            slots: 1,
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let diagnosis = startup_diagnosis(&startup);
        let reader = &diagnosis["readers"][0];
        assert_eq!(reader["unfinished_reads"], 1);
        assert_eq!(reader["skipped_slots"], 1);
        assert_eq!(reader["max_acquisition_us"], 26_000);
        assert_eq!(reader["max_scheduling_lag_us"], 600);
        assert!(reader["late_reads"].is_null());
        assert_eq!(diagnosis["synchronization_limit_ms"], 5);
        assert_eq!(diagnosis["gaps"][0]["overflow_spans"], 2);
        assert_eq!(diagnosis["gaps"][0]["longest_recorded_ms"], 25);
        assert_eq!(diagnosis["safety"], "not_assessed");
    }

    fn span(start: u64, end: u64) -> LaunchTimeSpan {
        LaunchTimeSpan {
            start_since_launch_ms: Some(start),
            end_since_launch_ms: Some(end),
        }
    }
}
