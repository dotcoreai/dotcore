use dotcore_catalog::test_support::{
    SIZING_ENGINE_CACHE_DEFAULT, create_empty_catalog_source, temporary_catalog_root,
    write_sizing_engine, write_sizing_model, write_sizing_model_with,
};
use dotcore_proto::dotcore::telemetry::record::v1::{
    DevelopmentObservation, DevelopmentRun, Eligibility, Gpu, GpuReading, LaunchInputs, LaunchKey,
    LaunchLine, LaunchSource, LlamaCppFigures, Machine, MemoryArchitecture, MemoryLine, MemoryMode,
    MemoryPeak, MemoryReading, OptionValues, StartedContext, Startup, StartupOutcome, VllmFigures,
    record_line::Line, startup::EngineFigures,
};

use super::*;

const BASE: u64 = 1_000_000;
const PER_TOKEN: u64 = 36_864;
const HOST_BASE: u64 = 4_000_000;

const NVIDIA_AMD64: &str = "nvidia-amd64";
const AMD64_BASE: u64 = 1_300_000;
const AMD64_PER_TOKEN: u64 = 40_960;

const VISION_BASE: u64 = 1_700_000;
const VISION_GROWTH: u64 = 400;
const VISION_PROJECTOR: &str = "vision-projector";
const LINEAR_EQUATION: &str = "${base} + ${perToken} * ${total-context}";
const FITTED_SIZING: &str = r#"        evidence: { level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }
        bindingSizing:
          - bindingId: "sized"
            parameters: { base: 1, perToken: 1 }
          - bindingId: "second"
            parameters: { base: 1, perToken: 1 }
"#;
const PER_TOKEN_Q8: u64 = 19_584;
const KV_CACHE_EQUATION: &str = r#"${base} + if(${options.kv-cache.precision} == \"q8_0\", 0, 1) * ${perToken} * ${total-context} + if(${options.kv-cache.precision} == \"q8_0\", 1, 0) * ${perTokenQ8} * ${total-context}"#;
const Q8_OFFSET: u64 = 67_000_000;
const VISION_EQUATION: &str = "if(${options.vision.enabled}, 1, 0) * (${baseVision} + ${perToken} * ${total-context}) + if(!${options.vision.enabled}, 1, 0) * (${base} + ${perToken} * ${total-context})";
#[test]
fn recovers_known_constants_from_synthetic_records() {
    let catalog = catalog("${base} + ${perToken} * ${total-context}", None);
    let records = [8_192, 16_384, 32_768]
        .into_iter()
        .enumerate()
        .map(|(index, context)| {
            record(
                &format!("r{index}"),
                &format!("d{index}"),
                Kind::Startup,
                context,
                BASE + PER_TOKEN * context,
            )
        })
        .collect::<Vec<_>>();

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(
        report.joint.parameters,
        BTreeMap::from([
            ("base".to_owned(), BASE),
            ("perToken".to_owned(), PER_TOKEN)
        ])
    );
    assert_eq!(report.point_count, 3);
    assert_eq!(report.proposal.margin, Some(0));
    assert!(report.joint.points.iter().all(|point| point.residual == 0));
    assert_eq!(
        report.joint.residuals_by_accelerator["NVIDIA GeForce RTX 5090"].count,
        3
    );
}

#[test]
fn controlled_check_keeps_startup_readiness_and_two_scenarios_distinct() {
    let catalog = catalog("${base} + ${perToken} * ${total-context}", None);
    let first_context = 8_192;
    let next_context = 16_384;
    let first_bytes = BASE + PER_TOKEN * first_context;
    let records = controlled_records(first_context, first_bytes);
    let mut lines = records.clone();
    lines.extend(records);
    lines.push(record(
        "legacy",
        "legacy-owner",
        Kind::Measurement,
        next_context,
        BASE + PER_TOKEN * next_context,
    ));
    lines.push(record(
        "hourly",
        "controlled-owner",
        Kind::Peak,
        0,
        9_000_000_000,
    ));

    let checked = check(&catalog, &estimate_request(), &lines).expect("check");
    assert_eq!(checked.start_peaks[0].observed, first_bytes + 40);
    assert_eq!(
        checked
            .points
            .iter()
            .map(|point| (
                point.record_id.as_str(),
                point.kind,
                point.observed,
                point.total_context,
                point.scenario.as_ref().map(|scenario| {
                    let requested = scenario.requested.as_ref().unwrap();
                    let observed = scenario.observed.as_ref().unwrap();
                    (
                        scenario.number,
                        requested.context_tokens,
                        requested.parallel_requests,
                        observed.largest_context_tokens,
                        observed.most_at_once,
                        observed.succeeded,
                    )
                }),
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                "controlled",
                "ready",
                first_bytes - 20,
                Some(first_context),
                None
            ),
            (
                "scenario-1",
                "scenario",
                first_bytes,
                Some(first_context),
                Some((1, 4096, 1, 4100, 1, 2))
            ),
            (
                "scenario-2",
                "scenario",
                first_bytes + 100,
                Some(first_context),
                Some((2, 4096, 1, 4200, 1, 2))
            ),
            (
                "legacy",
                "measurement",
                BASE + PER_TOKEN * next_context,
                Some(next_context),
                None
            ),
        ],
    );
    assert_eq!(
        checked.skipped,
        [SkippedRecord {
            record_id: "hourly".to_owned(),
            reason: "unsupported: hourly memory cannot describe controlled load".to_owned(),
        }]
    );
}

#[test]
fn mixed_fit_uses_only_the_comparable_controlled_launches() {
    let catalog = unified_catalog(HOST_BASE);
    let first = 8192;
    let second = 16384;
    let memory = |context| BASE + PER_TOKEN * context;
    let mut lines = controlled_trial("first", first, memory(first));
    lines.extend(controlled_trial("second", second, memory(second)));
    lines.extend([
        record(
            "ordinary",
            "ordinary",
            Kind::Startup,
            first,
            memory(first) + 80,
        ),
        record("hourly", "ordinary", Kind::Peak, first, memory(first) + 100),
        record(
            "legacy",
            "legacy",
            Kind::Measurement,
            second,
            memory(second) + 120,
        ),
    ]);
    lines.extend_from_within(0..2);

    for lines in [lines.clone(), lines.iter().rev().cloned().collect()] {
        let fitted = fit(&catalog, &estimate_request(), &lines).expect("two independent launches");
        assert_eq!(
            fitted_record_ids(&fitted.joint.points),
            ["first-scenario-1", "second-scenario-1"]
        );
        assert_eq!(
            fitted
                .joint
                .points
                .iter()
                .filter(|point| point.fitted)
                .map(|point| point.residual)
                .collect::<Vec<_>>(),
            [0, 0]
        );
        assert_eq!(
            fitted.joint.parameters,
            BTreeMap::from([
                ("base".to_owned(), BASE),
                ("perToken".to_owned(), PER_TOKEN)
            ])
        );
        let checks = check(&catalog, &estimate_request(), &lines).expect("check all observations");
        assert_eq!(
            checks
                .under_predictions
                .iter()
                .map(|point| (point.record_id.as_str(), point.residual, point.headroom))
                .collect::<Vec<_>>(),
            [
                ("legacy", 120, -120),
                ("hourly", 100, -100),
                ("ordinary", 80, -80)
            ],
        );
    }
}

#[test]
fn underfilled_concurrent_and_incomplete_scenarios_can_only_challenge_the_estimate() {
    let catalog = unified_catalog(HOST_BASE);
    let context = 8192;
    let bytes = BASE + PER_TOKEN * context;
    for (case, reason) in [
        (
            "underfilled",
            "scenario: achieved load did not reach the requested context",
        ),
        (
            "concurrent",
            "scenario: separate context and concurrency maxima do not verify joint load",
        ),
        (
            "missing-final-slot",
            "scenario: partial sampling coverage (the window did not complete or readings were missed or late)",
        ),
        (
            "late",
            "scenario: partial sampling coverage (the window did not complete or readings were missed or late)",
        ),
        (
            "unknown-placement",
            "llama.cpp start has no verified full GPU layer placement",
        ),
    ] {
        let mut lines = controlled_trial(case, context, bytes + 123);
        let startup = launch_mut(&mut lines[0]).startup.as_mut().unwrap();
        startup.ready.as_mut().unwrap().gpus[0].bytes = bytes;
        if case == "unknown-placement" {
            startup.engine_figures = None;
        }
        let memory = scenario_line_mut(&mut lines[1]);
        let scenario = memory.scenario.as_mut().unwrap();
        let requested = scenario.requested.as_mut().unwrap();
        let observed = scenario.observed.as_mut().unwrap();
        match case {
            "underfilled" => observed.largest_context_tokens = requested.context_tokens - 1,
            "concurrent" => {
                requested.parallel_requests = 2;
                observed.most_at_once = 2;
            }
            "missing-final-slot" | "late" => {
                let peak = memory.peak.as_mut().unwrap();
                peak.reading_count = 1;
                let coverage = peak.coverage.as_mut().unwrap();
                coverage.complete = false;
                coverage.missing_samples = 1;
                if case == "missing-final-slot" {
                    // The only missed slot opened at 300 ms, one millisecond before close.
                    coverage.end_since_launch_ms = 301;
                    coverage.last_sample_since_launch_ms = Some(200);
                    coverage.longest_gap_ms = Some(101);
                } else {
                    coverage.late_samples = 1;
                    coverage.first_sample_since_launch_ms = Some(300);
                    coverage.longest_gap_ms = Some(150);
                }
            }
            "unknown-placement" => {}
            _ => unreachable!(),
        }
        let request = FitRequest {
            parameters: vec!["base".to_owned()],
            ..estimate_request()
        };
        lines.push(record(
            "ready-only",
            "ready-only",
            Kind::Startup,
            context,
            bytes,
        ));
        let Err(FitError::NoUsableRecords { skipped }) = fit(&catalog, &request, &lines) else {
            panic!("{case}: not evidence, and ready cannot replace it");
        };
        let scenario_id = format!("{case}-scenario-1");
        assert!(
            skipped
                .iter()
                .any(|line| line.record_id == scenario_id && line.reason == reason),
            "{skipped:?}"
        );
        let checked = check(&catalog, &estimate_request(), &lines).expect("checked lower bound");
        let [overrun] = checked.under_predictions.as_slice() else {
            panic!("{checked:?}")
        };
        assert_eq!(
            (
                overrun.record_id.as_str(),
                overrun.residual,
                overrun.headroom
            ),
            (scenario_id.as_str(), 123, -123)
        );
        assert!(
            !checked
                .points
                .iter()
                .any(|point| point.record_id == scenario_id)
        );

        reading_mut(&mut lines[1]).gpus[0].bytes = if case == "missing-final-slot" {
            bytes
        } else {
            bytes - 1
        };
        let checked =
            check(&catalog, &estimate_request(), &lines[..2]).expect("checked lower bound");
        assert_eq!(checked.failure().as_deref(), Some("no record was checked"));
        assert_eq!(
            checked_record_ids(&checked.points),
            [format!("{case}-controlled")]
        );
    }
}

#[test]
fn controlled_fit_requires_matching_recorded_provenance_and_hardware() {
    let catalog = unified_catalog(HOST_BASE);
    let measured = |id, context| controlled_trial(id, context, BASE + PER_TOKEN * context);
    let first = measured("first", 8192);
    let second = measured("second", 16384);
    let request = estimate_request();

    let fit_pair = |mut first: Vec<RecordLine>, second: Vec<RecordLine>| {
        first.extend(second);
        fit(&catalog, &request, &first)
    };
    assert_eq!(
        fit_pair(first.clone(), second.clone()).unwrap().point_count,
        2
    );

    type ChangeLaunch = fn(&mut LaunchLine);
    let cases: [(&str, ChangeLaunch); 5] = [
        ("recorded build revisions differ", |launch| {
            launch.build.as_mut().unwrap().node_revision = "new-code".to_owned()
        }),
        ("recorded catalog revisions differ", |launch| {
            launch.build.as_mut().unwrap().catalog_revision = "new-catalog".to_owned()
        }),
        ("recorded hardware or memory methods differ", |launch| {
            launch.machine.as_mut().unwrap().gpus[0].model = "different GPU".to_owned()
        }),
        ("recorded engine cache conditions differ", |launch| {
            launch
                .inputs
                .as_mut()
                .unwrap()
                .set_engine_cache(record::EngineCacheState::Cold)
        }),
        ("recorded engine artifacts differ", |launch| {
            launch.inputs.as_mut().unwrap().engine_artifact_id = "other-artifact".to_owned()
        }),
    ];
    for (reason, change) in cases {
        let mut different = second.clone();
        change(launch_mut(&mut different[0]));
        for (a, b) in [
            (first.clone(), different.clone()),
            (different, first.clone()),
        ] {
            let Err(FitError::NoUsableRecords { mut skipped }) = fit_pair(a, b) else {
                panic!("{reason}")
            };
            skipped.sort_by(|a, b| a.record_id.cmp(&b.record_id));
            assert_eq!(
                skipped,
                ["first-scenario-1", "second-scenario-1"].map(|record_id| SkippedRecord {
                    record_id: record_id.to_owned(),
                    reason: reason.to_owned(),
                })
            );
        }
    }

    for missing_build in [true, false] {
        let mut missing = [first.clone(), second.clone()];
        for trial in &mut missing {
            let build = launch_mut(&mut trial[0]).build.as_mut().unwrap();
            if missing_build {
                build.node_revision.clear();
            } else {
                build.catalog_revision.clear();
            }
        }
        let [a, b] = missing;
        let Err(FitError::NoUsableRecords { skipped }) = fit_pair(a, b) else {
            panic!("missing provenance")
        };
        let reason = if missing_build {
            "record has no build revision"
        } else {
            "record has no catalog revision"
        };
        assert_eq!(
            skipped,
            ["first-scenario-1", "second-scenario-1"].map(|record_id| SkippedRecord {
                record_id: record_id.to_owned(),
                reason: reason.to_owned(),
            })
        );
    }
}

#[test]
fn multiple_scenario_windows_are_ambiguous_in_either_order() {
    let catalog = unified_catalog(HOST_BASE);
    let context = 8192;
    let bytes = BASE + PER_TOKEN * context;
    let lines = controlled_records(context, bytes);
    let request = FitRequest {
        parameters: vec!["base".to_owned()],
        ..estimate_request()
    };
    for lines in [lines.clone(), lines.iter().rev().cloned().collect()] {
        let Err(FitError::NoUsableRecords { mut skipped }) = fit(&catalog, &request, &lines) else {
            panic!("multiple windows do not name one fit reading");
        };
        skipped.sort_by(|a, b| a.record_id.cmp(&b.record_id));
        assert_eq!(
            skipped,
            ["scenario-1", "scenario-2"].map(|record_id| SkippedRecord {
                record_id: record_id.to_owned(),
                reason:
                    "multiple scenario windows for this launch; no single fit reading is identified"
                        .to_owned(),
            })
        );
    }
}

#[test]
fn partial_conflicting_and_unpaired_scenarios_never_count_as_load() {
    use record::MeasurementOutcome;

    let context = 8192;
    let bytes = BASE + PER_TOKEN * context;
    let partial = "scenario: partial sampling coverage (the window did not complete or readings were missed or late)";
    type DamageRecord = fn(&mut [RecordLine]);
    let cases: [(&str, DamageRecord); 20] = [
        (
            "scenario: controlled launch did not finish: interrupted",
            |lines| {
                launch_mut(&mut lines[0])
                    .development
                    .as_mut()
                    .unwrap()
                    .controlled
                    .as_mut()
                    .unwrap()
                    .outcome = MeasurementOutcome::Interrupted.into();
            },
        ),
        (
            "scenario: controlled launch end was not observed",
            |lines| {
                launch_mut(&mut lines[0])
                    .development
                    .as_mut()
                    .unwrap()
                    .controlled
                    .as_mut()
                    .unwrap()
                    .outcome = MeasurementOutcome::Unknown.into();
            },
        ),
        ("scenario: controlled launch end is missing", |lines| {
            launch_mut(&mut lines[0])
                .development
                .as_mut()
                .unwrap()
                .controlled
                .as_mut()
                .unwrap()
                .end_since_launch_ms = None;
        }),
        ("scenario: missing sampling coverage", |lines| {
            scenario_line_mut(&mut lines[1])
                .peak
                .as_mut()
                .unwrap()
                .coverage = None;
        }),
        (partial, |lines| {
            let coverage = scenario_line_mut(&mut lines[1])
                .peak
                .as_mut()
                .unwrap()
                .coverage
                .as_mut()
                .unwrap();
            coverage.missing_samples = 1;
        }),
        (
            "scenario: sampling coverage: reading count does not cover the scheduled window with its missing slots",
            |lines| {
                scenario_line_mut(&mut lines[1])
                    .peak
                    .as_mut()
                    .unwrap()
                    .reading_count = 1;
            },
        ),
        (partial, |lines| {
            scenario_line_mut(&mut lines[1])
                .peak
                .as_mut()
                .unwrap()
                .coverage
                .as_mut()
                .unwrap()
                .late_samples = 1;
        }),
        (
            "scenario: invalid sampling coverage bounds, reading count or interval",
            |lines| {
                let coverage = scenario_line_mut(&mut lines[1])
                    .peak
                    .as_mut()
                    .unwrap()
                    .coverage
                    .as_mut()
                    .unwrap();
                coverage.last_sample_since_launch_ms = Some(coverage.end_since_launch_ms);
            },
        ),
        ("scenario: scenario sampling windows overlap", |lines| {
            scenario_line_mut(&mut lines[1])
                .peak
                .as_mut()
                .unwrap()
                .coverage = Some(controlled_coverage(350, 550));
        }),
        (
            "scenario: duplicate scenario number for this controlled launch",
            |lines| {
                scenario_line_mut(&mut lines[2])
                    .scenario
                    .as_mut()
                    .unwrap()
                    .number = 1;
            },
        ),
        ("scenario: scenario did not finish: interrupted", |lines| {
            scenario_line_mut(&mut lines[1])
                .scenario
                .as_mut()
                .unwrap()
                .outcome = MeasurementOutcome::Interrupted.into();
        }),
        ("scenario: scenario did not finish: failed", |lines| {
            scenario_line_mut(&mut lines[1])
                .scenario
                .as_mut()
                .unwrap()
                .set_outcome(MeasurementOutcome::Failed);
        }),
        ("scenario: scenario outcome is missing", |lines| {
            scenario_line_mut(&mut lines[1])
                .scenario
                .as_mut()
                .unwrap()
                .set_outcome(MeasurementOutcome::Unspecified);
        }),
        ("scenario: scenario end was not observed", |lines| {
            scenario_line_mut(&mut lines[1])
                .scenario
                .as_mut()
                .unwrap()
                .outcome = MeasurementOutcome::Unknown.into();
        }),
        (
            "scenario: achieved load did not reach the requested context",
            |lines| {
                scenario_line_mut(&mut lines[1])
                    .scenario
                    .as_mut()
                    .unwrap()
                    .observed
                    .as_mut()
                    .unwrap()
                    .largest_context_tokens = 4095;
            },
        ),
        (
            "scenario: achieved load did not reach the requested concurrency",
            |lines| {
                scenario_line_mut(&mut lines[1])
                    .scenario
                    .as_mut()
                    .unwrap()
                    .requested
                    .as_mut()
                    .unwrap()
                    .parallel_requests = 2;
            },
        ),
        (
            "scenario: achieved context or concurrency is missing or invalid",
            |lines| {
                scenario_line_mut(&mut lines[1])
                    .scenario
                    .as_mut()
                    .unwrap()
                    .observed
                    .as_mut()
                    .unwrap()
                    .largest_context_tokens = 0;
            },
        ),
        ("scenario: not all started requests succeeded", |lines| {
            let observed = scenario_line_mut(&mut lines[1])
                .scenario
                .as_mut()
                .unwrap()
                .observed
                .as_mut()
                .unwrap();
            observed.succeeded = 1;
            observed.other_errors = 1;
        }),
        (
            "scenario: window has no valid per-GPU memory for the launch's devices",
            |lines| {
                reading_mut(&mut lines[1]).gpus.clear();
            },
        ),
        ("scenario has no matching controlled launch", |lines| {
            lines[1].key.as_mut().unwrap().engine_start = 2;
        }),
    ];
    let catalog = catalog(LINEAR_EQUATION, None);
    for (reason, damage) in cases {
        let mut lines = controlled_records(context, bytes);
        damage(&mut lines);
        for (id, actual_context) in [("legacy-a", 16_384), ("legacy-b", 32_768)] {
            lines.push(record(
                id,
                id,
                Kind::Measurement,
                actual_context,
                BASE + PER_TOKEN * actual_context,
            ));
        }
        let Err(FitError::NoUsableRecords { skipped }) = fit(&catalog, &estimate_request(), &lines)
        else {
            panic!("{reason}: legacy or later scenarios must not replace a rejected scenario");
        };
        let check = check(&catalog, &estimate_request(), &lines).expect("check observations");
        for skipped in [&skipped, &check.skipped] {
            let skipped = skipped
                .iter()
                .find(|line| line.record_id == "scenario-1")
                .unwrap();
            assert_eq!(skipped.reason, reason);
        }
    }
}

#[test]
fn a_later_scenario_cannot_prove_disjointness_when_an_earlier_number_is_missing() {
    let catalog = unified_catalog(HOST_BASE);
    let context = 8192;
    let mut lines = controlled_records(context, BASE + PER_TOKEN * context);
    lines.remove(1);
    let request = estimate_request();

    let check = check(&catalog, &request, &lines).expect("startup and readiness still diagnose");
    assert_eq!(check.start_peaks[0].record_id, "controlled");
    assert_eq!(
        check
            .points
            .iter()
            .map(|point| point.kind)
            .collect::<Vec<_>>(),
        ["ready"]
    );
    let Err(FitError::NoUsableRecords { skipped }) = fit(&catalog, &request, &lines) else {
        panic!("no scenario can fit when a numbered window is missing");
    };
    assert_eq!(skipped, check.skipped);
    assert_eq!(
        skipped,
        [SkippedRecord {
            record_id: "scenario-2".to_owned(),
            reason: "scenario: controlled launch is missing an earlier scenario number".to_owned(),
        }]
    );
}

#[test]
fn short_scenarios_need_a_usable_sample_in_their_scheduled_window() {
    let catalog = unified_catalog(HOST_BASE);
    let context = 8192;
    let bytes = BASE + PER_TOKEN * context;
    let mut lines = controlled_records(context, bytes);
    let first = scenario_line_mut(&mut lines[1])
        .peak
        .as_mut()
        .expect("scenario peak");
    first.reading_count = 1;
    first.coverage = Some(record::SamplingCoverage {
        start_since_launch_ms: 190,
        end_since_launch_ms: 215,
        first_sample_since_launch_ms: Some(204),
        last_sample_since_launch_ms: Some(204),
        longest_gap_ms: Some(14),
        complete: true,
        ..record::SamplingCoverage::default()
    });
    let second = scenario_line_mut(&mut lines[2]);
    second.peak = Some(MemoryPeak {
        interval_ms: 100,
        coverage: Some(record::SamplingCoverage {
            start_since_launch_ms: 401,
            end_since_launch_ms: 450,
            ..record::SamplingCoverage::default()
        }),
        ..MemoryPeak::default()
    });

    let report = check(&catalog, &estimate_request(), &lines).expect("one qualifying scenario");
    assert_eq!(
        report
            .points
            .iter()
            .map(|point| (point.kind, point.observed))
            .collect::<Vec<_>>(),
        [("ready", bytes - 20), ("scenario", bytes)]
    );
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].record_id, "scenario-2");
    assert!(
        report.skipped[0]
            .reason
            .contains("partial sampling coverage")
    );
}

#[test]
fn incomplete_startup_is_a_lower_bound_not_sizing_evidence() {
    let catalog = unified_catalog(HOST_BASE);
    let context = 8192;
    let bytes = BASE + PER_TOKEN * context;
    let mut lines = controlled_records(context, bytes);
    let launch = launch_mut(&mut lines[0]);
    launch.machine.as_mut().unwrap().gpus[0].set_memory_architecture(MemoryArchitecture::Unified);
    launch.memory_method = Some(record::MemoryMethod {
        host: record::HostMemoryMethod::CgroupChargedLessPageCache.into(),
        gpu_scope: record::AttributedScope::Accelerator.into(),
        ..record::MemoryMethod::default()
    });
    let ready = launch.startup.as_mut().unwrap().ready.as_mut().unwrap();
    ready.host_bytes = Some(0);
    ready.total_bytes = Some(ready.gpus[0].bytes);
    let coverage = record::SamplingCoverage {
        start_since_launch_ms: 0,
        end_since_launch_ms: 100,
        first_sample_since_launch_ms: Some(51),
        last_sample_since_launch_ms: Some(76),
        longest_gap_ms: Some(51),
        missing_samples: 2,
        late_samples: 0,
        complete: false,
    };
    let incomplete = MemoryPeak {
        highest: Some(MemoryReading {
            host_bytes: Some(1),
            total_bytes: Some(bytes + 1),
            host_used_increase_bytes: Some(bytes + HOST_BASE + 5_000),
            ..controlled_memory(bytes)
        }),
        highest_total_offset_ms: 51,
        interval_ms: 25,
        reading_count: 2,
        coverage: Some(coverage),
        ..MemoryPeak::default()
    };
    launch.startup.as_mut().unwrap().start_peak = Some(incomplete.clone());
    for line in &mut lines[1..] {
        let reading = reading_mut(line);
        reading.host_bytes = Some(0);
        reading.total_bytes = Some(reading.gpus[0].bytes);
    }

    let request = FitRequest {
        parameters: vec!["base".to_owned()],
        observed: ObservedQuantity::TotalMemoryUse,
        ..estimate_request()
    };
    let checked = check(&catalog, &estimate_request(), &lines).expect("check scenarios");
    assert_eq!(checked.failure(), None);
    assert!(checked.start_peaks.is_empty());
    assert_eq!(
        checked.incomplete_start_peaks,
        [IncompleteStartPeak {
            record_id: "controlled".to_owned(),
            launch_key: lines[0].key.clone().unwrap(),
            sampled_peak: incomplete.clone(),
            above_unified_estimate_by_bytes: None,
        }]
    );
    assert_eq!(
        checked_record_ids(&checked.points),
        ["controlled", "scenario-1", "scenario-2"]
    );
    assert!(checked.skipped.is_empty());

    let mut high = incomplete.clone();
    let attributed = high.highest.as_mut().unwrap();
    attributed.host_bytes = Some(HOST_BASE + 123);
    attributed.total_bytes = Some(bytes + HOST_BASE + 123);
    launch_mut(&mut lines[0])
        .startup
        .as_mut()
        .unwrap()
        .start_peak = Some(high.clone());
    let checked = check(&catalog, &estimate_request(), &lines).expect("check lower bound");
    assert_eq!(
        checked.incomplete_start_peaks[0].above_unified_estimate_by_bytes,
        Some(123)
    );
    assert!(
        checked
            .failure()
            .unwrap()
            .contains("incomplete unified startup")
    );
    let fitted = fit(&catalog, &request, &lines[..2]).expect("fit complete scenarios only");
    assert_eq!(fitted.incomplete_start_peaks[0].sampled_peak, high);
    assert_eq!(fitted_record_ids(&fitted.joint.points), ["scenario-1"]);
    let loaded = fitted
        .joint
        .points
        .iter()
        .find(|point| point.fitted)
        .unwrap();
    assert_eq!(
        (loaded.observed, loaded.predicted, loaded.residual),
        (bytes, bytes, 0)
    );
    assert_eq!(fitted.proposal.margin, Some(0));

    let host_only = MemoryPeak {
        highest: Some(MemoryReading {
            host_bytes: Some(bytes + HOST_BASE + 123),
            ..MemoryReading::default()
        }),
        interval_ms: 25,
        coverage: Some(record::SamplingCoverage {
            end_since_launch_ms: 100,
            missing_samples: 4,
            ..record::SamplingCoverage::default()
        }),
        ..MemoryPeak::default()
    };
    for invalid in [
        MemoryPeak {
            coverage: Some(record::SamplingCoverage {
                complete: true,
                ..host_only.coverage.unwrap()
            }),
            ..host_only.clone()
        },
        MemoryPeak {
            coverage: Some(record::SamplingCoverage {
                missing_samples: 3,
                ..host_only.coverage.unwrap()
            }),
            ..host_only.clone()
        },
        MemoryPeak {
            coverage: Some(record::SamplingCoverage {
                first_sample_since_launch_ms: Some(0),
                ..host_only.coverage.unwrap()
            }),
            ..host_only.clone()
        },
        MemoryPeak {
            highest: Some(MemoryReading {
                total_bytes: Some(bytes),
                ..host_only.highest.clone().unwrap()
            }),
            ..host_only
        },
        MemoryPeak {
            highest: Some(MemoryReading {
                total_bytes: Some(bytes - 1),
                ..incomplete.highest.clone().unwrap()
            }),
            highest_total_offset_ms: 50,
            reading_count: 4,
            coverage: Some(record::SamplingCoverage {
                first_sample_since_launch_ms: Some(0),
                last_sample_since_launch_ms: Some(75),
                longest_gap_ms: Some(25),
                missing_samples: 0,
                complete: true,
                ..coverage
            }),
            ..incomplete.clone()
        },
        MemoryPeak {
            coverage: None,
            ..incomplete.clone()
        },
        MemoryPeak {
            highest: None,
            ..incomplete.clone()
        },
        MemoryPeak {
            highest_total_offset_ms: 25,
            ..incomplete.clone()
        },
        MemoryPeak {
            coverage: Some(record::SamplingCoverage {
                missing_samples: 1,
                ..coverage
            }),
            ..incomplete.clone()
        },
        MemoryPeak {
            coverage: Some(record::SamplingCoverage {
                complete: true,
                ..coverage
            }),
            ..incomplete.clone()
        },
        MemoryPeak {
            highest: Some(MemoryReading {
                total_bytes: Some(bytes + 2),
                ..incomplete.highest.clone().unwrap()
            }),
            ..incomplete.clone()
        },
        MemoryPeak {
            highest: Some(MemoryReading::default()),
            ..incomplete
        },
    ] {
        launch_mut(&mut lines[0])
            .startup
            .as_mut()
            .unwrap()
            .start_peak = Some(invalid);
        let checked =
            check(&catalog, &estimate_request(), &lines).expect("check complete scenarios");
        assert!(checked.start_peaks.is_empty());
        assert!(checked.incomplete_start_peaks.is_empty());
        assert!(checked.skipped.iter().any(
            |point| point.record_id == "controlled" && point.reason.starts_with("start-peak:")
        ));
        let fitted = fit(&catalog, &request, &lines[..2]).expect("fit complete scenarios");
        assert!(fitted.incomplete_start_peaks.is_empty());
        assert_eq!(fitted_record_ids(&fitted.joint.points), ["scenario-1"]);
    }
}

#[test]
fn host_only_unified_scenarios_can_disprove_an_estimate_but_are_not_points() {
    use record::{AttributedScope, HostMemoryMethod, MemoryMethod, SamplingCoverage};

    let catalog = unified_catalog(HOST_BASE);
    let context = 8192;
    let bytes = BASE + PER_TOKEN * context;
    let mut lines = controlled_records(context, bytes);
    let launch = launch_mut(&mut lines[0]);
    launch.machine.as_mut().unwrap().gpus[0].set_memory_architecture(MemoryArchitecture::Unified);
    launch.memory_method = Some(MemoryMethod {
        host: HostMemoryMethod::CgroupChargedLessPageCache.into(),
        gpu_scope: AttributedScope::Accelerator.into(),
        ..MemoryMethod::default()
    });
    let startup = launch.startup.as_mut().unwrap();
    for reading in [
        startup.ready.as_mut().unwrap(),
        startup
            .start_peak
            .as_mut()
            .unwrap()
            .highest
            .as_mut()
            .unwrap(),
    ] {
        reading.host_bytes = Some(0);
        reading.total_bytes = Some(reading.gpus[0].bytes);
    }
    for (line, host) in lines[1..].iter_mut().zip([bytes + HOST_BASE + 123, bytes]) {
        let peak = scenario_line_mut(line).peak.as_mut().unwrap();
        let coverage = peak.coverage.as_mut().unwrap();
        *coverage = SamplingCoverage {
            start_since_launch_ms: coverage.start_since_launch_ms,
            end_since_launch_ms: coverage.end_since_launch_ms,
            missing_samples: peak.reading_count + coverage.missing_samples,
            ..SamplingCoverage::default()
        };
        peak.reading_count = 0;
        peak.highest_total_offset_ms = 0;
        peak.highest = Some(MemoryReading {
            host_bytes: Some(host),
            ..MemoryReading::default()
        });
    }

    let checked = check(&catalog, &estimate_request(), &lines).expect("check host lower bounds");
    assert_eq!(checked_record_ids(&checked.points), ["controlled"]);
    let [overrun] = checked.under_predictions.as_slice() else {
        panic!(
            "expected one observed overrun: {:?}",
            checked.under_predictions
        );
    };
    assert_eq!(overrun.record_id, "scenario-1");
    assert_eq!(overrun.reading, "host-bytes");
    assert_eq!(overrun.observed, bytes + HOST_BASE + 123);
    assert_eq!(overrun.headroom, -123);
    assert!(checked.unread_total_memory_use.is_empty());
    let request = FitRequest {
        observed: ObservedQuantity::TotalMemoryUse,
        equation: FitEquation::Inline("${base}".to_owned()),
        parameters: vec!["base".to_owned()],
        ..estimate_request()
    };
    let Err(FitError::NoUsableRecords { skipped }) = fit(&catalog, &request, &lines) else {
        panic!("partial scenarios must not fit");
    };
    assert_eq!(
        skipped
            .iter()
            .map(|record| (record.record_id.as_str(), record.reason.as_str()))
            .collect::<Vec<_>>(),
        ["scenario-1", "scenario-2"].map(|id| (id, "scenario: partial sampling coverage (the window did not complete or readings were missed or late)"))
    );
}

#[test]
fn conflicting_controlled_record_ids_cannot_take_the_first_copy() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let context = 8192;
    let mut lines = controlled_records(context, BASE + PER_TOKEN * context);
    let mut copy = lines[0].clone();
    launch_mut(&mut copy)
        .development
        .as_mut()
        .unwrap()
        .controlled = None;
    lines.extend([copy.clone(), copy]);
    for lines in [lines.clone(), lines.into_iter().rev().collect()] {
        let error = fit(&catalog, &estimate_request(), &lines).expect_err("ambiguous launch");
        let FitError::NoUsableRecords { skipped } = error else {
            panic!("{error:?}")
        };
        assert_eq!(
            skipped
                .iter()
                .filter(|line| line.record_id == "scenario-1")
                .map(|line| line.reason.as_str())
                .collect::<Vec<_>>(),
            ["scenario: conflicting launch records for this controlled session"]
        );
    }
}

#[test]
fn a_conflicting_controlled_id_cannot_become_legacy_evidence_under_another_key() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let context = 8192;
    let bytes = BASE + PER_TOKEN * context;
    let mut lines = controlled_records(context, bytes);
    lines.push(record(
        "controlled",
        "other-key",
        Kind::Startup,
        context,
        bytes,
    ));
    lines.push(record(
        "other-key-peak",
        "other-key",
        Kind::Peak,
        context,
        bytes,
    ));
    lines.push(record(
        "unrelated",
        "unrelated",
        Kind::Startup,
        context,
        bytes,
    ));

    let report =
        check(&catalog, &estimate_request(), &lines).expect("unrelated evidence still checks");
    assert_eq!(checked_record_ids(&report.points), ["unrelated"]);
    let skipped = report
        .skipped
        .iter()
        .find(|line| line.record_id == "other-key-peak")
        .expect("peak rejected with its ambiguous launch");
    assert_eq!(
        skipped.reason,
        "conflicting copies of a controlled telemetry record share this reading's identity or launch"
    );
}

#[test]
fn an_unknown_controlled_run_never_falls_back_to_its_legacy_peak() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let mut launch = record("mixed", "controlled-owner", Kind::Measurement, 8192, 1000);
    let run = launch_mut(&mut launch).development.as_mut().unwrap();
    run.controlled = Some(record::ControlledDevelopmentRun::default());
    let request = FitRequest {
        parameters: vec!["base".to_owned()],
        ..estimate_request()
    };
    let Err(FitError::NoUsableRecords { skipped }) = fit(&catalog, &request, &[launch]) else {
        panic!("legacy peak must not replace a controlled session");
    };
    assert_eq!(
        skipped
            .iter()
            .map(|line| line.reason.as_str())
            .collect::<Vec<_>>(),
        vec![
            "start-peak: controlled launch outcome is missing",
            "ready: controlled launch outcome is missing",
            "scenario: controlled launch has no scenario lines",
        ]
    );
}
#[test]
fn controlled_unified_readings_use_whole_pool_or_process_tree_not_accelerator_alone() {
    use record::{AttributedScope, HostMemoryMethod, MemoryMethod};

    let allowance = 1_000;
    let catalog = unified_catalog_with_allowance(HOST_BASE, allowance);
    let context = 8192;
    let bytes = BASE + PER_TOKEN * context;
    let predicted_total = bytes + HOST_BASE;
    let synchronized_total = predicted_total - 3;
    let conservative_total = predicted_total + allowance + 7;
    let mut lines = controlled_records(context, bytes);
    let launch = launch_mut(&mut lines[0]);
    launch.machine.as_mut().unwrap().gpus[0].set_memory_architecture(MemoryArchitecture::Unified);
    launch.memory_method = Some(MemoryMethod {
        host: HostMemoryMethod::CgroupChargedLessPageCache.into(),
        gpu_scope: AttributedScope::Accelerator.into(),
        ..MemoryMethod::default()
    });
    let ready = launch.startup.as_mut().unwrap().ready.as_mut().unwrap();
    ready.host_bytes = Some(200);
    ready.total_bytes = Some(bytes + 180);
    let first = reading_mut(&mut lines[1]);
    first.host_bytes = Some(HOST_BASE - 3);
    first.total_bytes = Some(synchronized_total);
    reading_mut(&mut lines[2]).host_used_increase_bytes = Some(bytes + 1000);

    let synchronized =
        check(&catalog, &estimate_request(), &lines).expect("check synchronized bytes alone");
    let loaded = &synchronized.points[1];
    assert_eq!(loaded.record_id, "scenario-1");
    assert_eq!(loaded.reading, "total-memory-use");
    assert_eq!(
        (loaded.observed, loaded.residual, loaded.headroom),
        (synchronized_total, -3, 1_003)
    );
    assert_eq!(synchronized.failure(), None);

    reading_mut(&mut lines[1]).host_used_increase_bytes = Some(conservative_total);
    let report =
        check(&catalog, &estimate_request(), &lines).expect("check attributed unified memory");
    assert_eq!(
        report
            .points
            .iter()
            .map(|point| (
                point.kind,
                point.reading.as_str(),
                point.observed,
                point.host_estimate,
                point.headroom,
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                "ready",
                "total-memory-use",
                bytes + 180,
                Some(HOST_BASE),
                (HOST_BASE + allowance) as i64 - 180
            ),
            (
                "scenario",
                "host-used-increase",
                conservative_total,
                Some(HOST_BASE),
                -7
            ),
        ]
    );
    assert_eq!(
        report
            .skipped
            .iter()
            .map(|line| line.record_id.as_str())
            .collect::<Vec<_>>(),
        vec!["controlled", "scenario-2"]
    );
    assert!(report.skipped.iter().all(|line| {
        line.reason
            .contains("unified memory requires valid total memory")
    }));
    let loaded = &report.points[1];
    assert_eq!(
        (loaded.equation, loaded.allowance, loaded.residual),
        (bytes, allowance, 1_007)
    );
    assert_eq!(report.under_predictions, std::slice::from_ref(loaded));
    assert_eq!(
        report.failure().as_deref(),
        Some("1 record(s) read above the estimate")
    );
    let request = FitRequest {
        observed: ObservedQuantity::TotalMemoryUse,
        equation: FitEquation::Inline("${base}".to_owned()),
        parameters: vec!["base".to_owned()],
        ..estimate_request()
    };
    let total = fit(&catalog, &request, &lines[..2]).expect("fit controlled unified memory");
    assert_eq!(
        total.joint.parameters,
        BTreeMap::from([("base".to_owned(), conservative_total)])
    );
    let attributed = FitRequest {
        observed: ObservedQuantity::AttributedBytes,
        ..request
    };
    let Err(FitError::NoUsableRecords { skipped }) = fit(&catalog, &attributed, &lines) else {
        panic!("accelerator-only bytes must not fit controlled unified memory");
    };
    assert!(skipped.iter().any(|line| {
        line.record_id == "scenario-1"
            && line
                .reason
                .contains("accelerator-only bytes do not measure controlled unified memory")
    }));

    let launch = launch_mut(&mut lines[0]);
    launch.memory_method = Some(MemoryMethod {
        host: HostMemoryMethod::NotApplicable.into(),
        gpu_scope: AttributedScope::ProcessTree.into(),
        ..MemoryMethod::default()
    });
    // An unrelated host-wide delta must not replace the measured process-tree footprint.
    let report =
        check(&catalog, &estimate_request(), &lines).expect("check process-tree footprint");
    assert_eq!(report.start_peaks[0].observed, bytes + 40);
    assert_eq!(
        report
            .points
            .iter()
            .map(|point| (point.kind, point.reading.as_str(), point.observed,))
            .collect::<Vec<_>>(),
        vec![
            ("ready", "process-tree-footprint", bytes - 20),
            ("scenario", "process-tree-footprint", bytes),
            ("scenario", "process-tree-footprint", bytes + 100),
        ]
    );
    assert_eq!(report.skipped, vec![]);
}

#[test]
fn a_controlled_scenario_cannot_substitute_another_release_or_hardware_class() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let context = 8192;
    let request = estimate_request();
    for (change_release, reason) in [
        (true, "engine release \"other-release\" shares no sizing"),
        (false, "hardware class \"other-hardware\" does not match"),
    ] {
        let mut records = controlled_records(context, BASE + PER_TOKEN * context);
        let inputs = inputs_mut(&mut records[0]);
        if change_release {
            inputs.engine_release_id = "other-release".to_owned();
        } else {
            inputs.hardware_class_id = "other-hardware".to_owned();
        }
        for result in [
            fit(&catalog, &request, &records).map(|_| ()),
            check(&catalog, &request, &records).map(|_| ()),
        ] {
            let Err(FitError::NoUsableRecords { skipped }) = result else {
                panic!("{result:?}")
            };
            assert_eq!(
                skipped
                    .iter()
                    .map(|line| line.record_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["controlled", "controlled", "scenario-1", "scenario-2"]
            );
            assert!(skipped.iter().all(|line| line.reason.contains(reason)));
        }
    }
}

#[test]
fn a_controlled_scenario_does_not_make_a_growing_engine_sizable() {
    use crate::model::engine::test_support::strata::{CATALOG_ENGINE, load_catalog};

    let context = 8192;
    let bytes = BASE + PER_TOKEN * context;
    let sized = INKLING_MODEL.replace(
        "    hardwareSupport:\n      - hardwareClassId: \"nvidia\"",
        &format!(
            r#"    sizing:
      estimates:
        acceleratorMemory: {{ unit: bytes, equation: "{}" }}
    hardwareSupport:
      - hardwareClassId: "nvidia"
        evidence: {{ level: ROUGH, engineReleaseId: "fixture-strata", date: 2026-11-01 }}
        bindingSizing: [{{ bindingId: "fixture-inkling-pack" }}]"#,
            bytes + 10
        ),
    );
    let catalog = load_catalog(CATALOG_ENGINE, &sized).expect("Inkling catalog");
    let mut records = controlled_records(context, bytes);
    let inputs = inputs_mut(&mut records[0]);
    inputs.model_id = "fixture-strata-model".to_owned();
    inputs.configuration_id = "strata-inkling".to_owned();
    inputs.model_artifact_id = "fixture-inkling-pack".to_owned();
    inputs.auxiliary_artifact_ids = vec!["fixture-tokenizer".to_owned()];
    inputs.engine_release_id = "fixture-strata".to_owned();
    inputs.engine_artifact_id = "linux-amd64-cuda".to_owned();
    let request = FitRequest {
        model_id: inputs.model_id.clone(),
        configuration_id: inputs.configuration_id.clone(),
        binding_id: inputs.model_artifact_id.clone(),
        equation: FitEquation::Inline(LINEAR_EQUATION.to_owned()),
        parameters: vec!["base".to_owned(), "perToken".to_owned()],
        ..estimate_request()
    };
    let error = fit(&catalog, &request, &records)
        .expect_err("memory that grows after ready is unsupported");
    let FitError::NoUsableRecords { skipped } = error else {
        panic!("{error:?}")
    };
    assert_eq!(
        skipped
            .iter()
            .map(|line| line.record_id.as_str())
            .collect::<Vec<_>>(),
        vec!["controlled", "controlled", "scenario-1", "scenario-2"]
    );
    assert!(
        skipped
            .iter()
            .all(|line| line.reason.contains("takes more memory after it is ready"))
    );
    let checked = check(
        &catalog,
        &FitRequest {
            equation: estimate_request().equation,
            parameters: Vec::new(),
            ..request
        },
        &records,
    )
    .expect("growing engine still checks measured overruns");
    assert!(checked.points.is_empty());
    assert_eq!(checked.start_peaks[0].headroom, -30);
    assert_eq!(
        checked
            .under_predictions
            .iter()
            .map(|point| (point.record_id.as_str(), point.residual, point.headroom))
            .collect::<Vec<_>>(),
        [("scenario-2", 90, -90)]
    );
}
#[test]
fn recovers_one_slope_per_kv_cache_precision_from_mixed_records() {
    let catalog = catalog_with_kv_cache_option();
    let records = [
        ("f16", 8_192),
        ("f16", 16_384),
        ("q8_0", 8_192),
        ("q8_0", 16_384),
        ("q8_0", 32_768),
    ]
    .into_iter()
    .map(|(precision, context)| {
        kv_cache_record(&format!("{precision}-{context}"), Some(precision), context)
    })
    .collect::<Vec<_>>();

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(
        report.joint.parameters,
        BTreeMap::from([
            ("base".to_owned(), BASE),
            ("perToken".to_owned(), PER_TOKEN),
            ("perTokenQ8".to_owned(), PER_TOKEN_Q8),
        ])
    );
    assert_eq!(report.point_count, 5);
    assert_eq!(report.proposal.margin, Some(0));
    assert!(report.joint.points.iter().all(|point| point.residual == 0));
    assert_eq!(report.defaulted_options, []);
}

#[test]
fn a_record_without_the_option_value_counts_at_the_configuration_default() {
    let catalog = catalog_with_kv_cache_option();
    let records = [
        ("legacy-8192", None, 8_192),
        ("legacy-16384", None, 16_384),
        ("q8_0-8192", Some("q8_0"), 8_192),
        ("q8_0-16384", Some("q8_0"), 16_384),
    ]
    .into_iter()
    .map(|(record_id, precision, context)| kv_cache_record(record_id, precision, context))
    .collect::<Vec<_>>();

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(
        report.joint.parameters,
        BTreeMap::from([
            ("base".to_owned(), BASE),
            ("perToken".to_owned(), PER_TOKEN),
            ("perTokenQ8".to_owned(), PER_TOKEN_Q8),
        ])
    );
    assert_eq!(report.point_count, 4);
    assert_eq!(report.skipped, []);
    assert_eq!(
        report.defaulted_options,
        ["legacy-8192", "legacy-16384"].map(|record_id| DefaultedOptions {
            record_id: record_id.to_owned(),
            option_ids: vec!["kv-cache".to_owned()],
        })
    );
}

#[test]
fn fits_each_kv_cache_precision_group_with_its_own_intercept() {
    let catalog = catalog_with_kv_cache_option();
    let mut records = mixed_precision_records();
    records.push(kv_record(
        "f16-8192-peak",
        "f16-8192",
        Kind::Peak,
        "f16",
        8_192,
        BASE + PER_TOKEN * 8_192 + 500,
    ));

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(
        report.groups,
        vec![
            GroupReport {
                choices: precision_choice("f16"),
                default: true,
                point_count: 3,
                request_cap_range: None,
                context_range: Some(ContextRange {
                    minimum: 8_192,
                    maximum: 32_768,
                }),
                slopes: BTreeMap::from([("perToken".to_owned(), PER_TOKEN)]),
                intercept_parameters: BTreeMap::from([("base".to_owned(), 1)]),
                intercept: Some(BASE as i64),
                intercept_delta: None,
                residuals: Some(ResidualSummary {
                    count: 4,
                    minimum: 0,
                    maximum: 500,
                    mean: 125.0,
                }),
                local_slopes: vec![
                    LocalSlope {
                        from_context: 8_192,
                        to_context: 16_384,
                        per_token: PER_TOKEN as f64,
                    },
                    LocalSlope {
                        from_context: 16_384,
                        to_context: 32_768,
                        per_token: PER_TOKEN as f64,
                    },
                ],
                error: None,
            },
            GroupReport {
                choices: precision_choice("q8_0"),
                default: false,
                point_count: 3,
                request_cap_range: None,
                context_range: Some(ContextRange {
                    minimum: 8_192,
                    maximum: 32_768,
                }),
                slopes: BTreeMap::from([("perTokenQ8".to_owned(), PER_TOKEN_Q8)]),
                intercept_parameters: BTreeMap::from([("base".to_owned(), 1)]),
                intercept: Some((BASE + Q8_OFFSET) as i64),
                intercept_delta: Some(Q8_OFFSET as i64),
                residuals: Some(ResidualSummary {
                    count: 3,
                    minimum: 0,
                    maximum: 0,
                    mean: 0.0,
                }),
                local_slopes: vec![
                    LocalSlope {
                        from_context: 8_192,
                        to_context: 16_384,
                        per_token: PER_TOKEN_Q8 as f64,
                    },
                    LocalSlope {
                        from_context: 16_384,
                        to_context: 32_768,
                        per_token: PER_TOKEN_Q8 as f64,
                    },
                ],
                error: None,
            },
        ]
    );
    assert_eq!(
        report.proposal.constants,
        BTreeMap::from([
            (
                "base".to_owned(),
                ProposedConstant {
                    value: BASE,
                    source: "intercept of the default group kv-cache.precision=f16".to_owned(),
                }
            ),
            (
                "perToken".to_owned(),
                ProposedConstant {
                    value: PER_TOKEN,
                    source: "slope of the default group kv-cache.precision=f16".to_owned(),
                }
            ),
            (
                "perTokenQ8".to_owned(),
                ProposedConstant {
                    value: PER_TOKEN_Q8,
                    source: "slope of the group kv-cache.precision=q8_0".to_owned(),
                }
            ),
        ])
    );
    assert_eq!(
        (
            report.proposal.margin,
            report.proposal.margin_parameter.as_deref()
        ),
        (Some(Q8_OFFSET), Some("marginBytes"))
    );
    assert_eq!(
        report.proposal.block,
        r#"# Fitted on hardware class "nvidia" (NVIDIA GeForce RTX 5090) with fixture-engine/linux-amd64, from 7 records.
# kv-cache.precision=f16: 3 fit points at total context 8192-32768.
# kv-cache.precision=q8_0: 3 fit points at total context 8192-32768, intercept +67000000 from the default.
# Residuals against these constants: 0 to 67000000.
# The margin includes no reading after ready for 5 of 6 launches.
- bindingId: "sized"
  parameters:
    base: 1000000
    marginBytes: 67000000
    perToken: 36864
    perTokenQ8: 19584
"#
    );
}

#[test]
fn a_group_missing_a_slope_solves_the_slopes_it_has() {
    let catalog = catalog_with_kv_cache_option();
    let records = mixed_precision_records()
        .into_iter()
        .filter(|record| record.record_id.starts_with("f16"))
        .collect::<Vec<_>>();

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(report.unfitted_parameters, ["perTokenQ8"]);
    assert_eq!(
        report.joint.parameters,
        BTreeMap::from([
            ("base".to_owned(), BASE),
            ("perToken".to_owned(), PER_TOKEN)
        ])
    );
    assert_eq!(
        (
            report.groups.len(),
            &report.groups[0].slopes,
            &report.groups[0].error
        ),
        (
            1,
            &BTreeMap::from([("perToken".to_owned(), PER_TOKEN)]),
            &None
        )
    );
    assert_eq!(report.proposal.undetermined, BTreeMap::new());
    assert_eq!(report.proposal.margin, Some(0));
    assert!(
        report.proposal.block.ends_with(
            r#"- bindingId: "sized"
  parameters:
    base: 1000000
    marginBytes: 0
    perToken: 36864
    perTokenQ8: 1  # stored, not fitted
"#
        ),
        "{}",
        report.proposal.block
    );
}

#[test]
fn an_additive_term_takes_what_its_group_intercept_leaves_after_the_base() {
    let catalog = catalog_with_vision_option(&additive_vision_sizing());
    let request = FitRequest {
        series: SeriesSelection::from_values(&["all".to_owned()]).expect("all series"),
        ..estimate_request()
    };

    let report = fit(&catalog, &request, &vision_series_records([false, true])).expect("fit");

    assert_eq!(
        report
            .proposal
            .constants
            .iter()
            .map(|(name, constant)| (name.as_str(), constant.value, constant.source.as_str()))
            .collect::<Vec<_>>(),
        [
            (
                "base",
                BASE,
                "intercept of the default group vision.enabled=false"
            ),
            (
                "perToken",
                PER_TOKEN,
                "slope of the default group vision.enabled=false"
            ),
            (
                "visionBytes",
                VISION_BASE - BASE,
                "intercept of the group vision.enabled=true"
            ),
        ]
    );
    assert_eq!(report.proposal.margin, Some(VISION_GROWTH));
}

#[test]
fn a_slope_measured_at_one_context_comes_from_its_group_intercept() {
    let catalog = catalog_with_kv_cache_option();
    let records = mixed_precision_records()
        .into_iter()
        .filter(|record| record.record_id.starts_with("f16") || record.record_id == "q8_0-16384")
        .collect::<Vec<_>>();

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(
        report.groups[1].intercept_parameters,
        BTreeMap::from([("base".to_owned(), 1), ("perTokenQ8".to_owned(), 16_384)])
    );
    assert_eq!(
        report.proposal.constants["perTokenQ8"].value,
        // The q8_0 records sit Q8_OFFSET above the base, which the single context folds into
        // the slope, rounded up.
        PER_TOKEN_Q8 + Q8_OFFSET.div_ceil(16_384)
    );
}

#[test]
fn near_collinear_columns_still_solve_when_the_diagnosis_accepts_them() {
    let rows = [1_000_000.0, 1_000_002.0, 1_000_004.0]
        .map(|fact| solve::Row {
            target: 5.0 + 3.0 * fact,
            coefficients: vec![1.0, fact],
        })
        .to_vec();
    let unknowns = ["a", "b"].map(str::to_owned);

    assert!(solve::diagnose(&unknowns, &rows).is_ok());
    let values = solve::least_squares(&rows).expect("solvable");
    assert!(
        (values[0] - 5.0).abs() < 1e-3 && (values[1] - 3.0).abs() < 1e-9,
        "{values:?}"
    );
}

#[test]
fn records_without_the_default_choices_propose_no_base() {
    let catalog = catalog_with_kv_cache_option();
    let records = mixed_precision_records()
        .into_iter()
        .filter(|record| record.record_id.starts_with("q8_0"))
        .collect::<Vec<_>>();

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(
        report
            .groups
            .iter()
            .map(|group| (group.default, group.intercept))
            .collect::<Vec<_>>(),
        [(false, Some((BASE + Q8_OFFSET) as i64))]
    );
    assert_eq!(
        report.proposal.constants.keys().collect::<Vec<_>>(),
        ["perTokenQ8"]
    );
    assert_eq!(
        report.proposal.undetermined,
        BTreeMap::from([(
            "base".to_owned(),
            "no record has the configuration's default option choices".to_owned()
        )])
    );
    assert_eq!(report.proposal.margin, None);
    assert!(
        report.proposal.block.contains(
            "# base is undetermined: no record has the configuration's default option choices.\n"
        ),
        "{}",
        report.proposal.block
    );
}

#[test]
fn unsolvable_fits_name_their_cause_and_a_solvable_parameter_set() {
    let kv_cache = catalog_with_kv_cache_option();
    let f16_only = mixed_precision_records()
        .into_iter()
        .filter(|record| record.record_id.starts_with("f16"))
        .collect::<Vec<_>>();
    let linear = catalog(LINEAR_EQUATION, None);
    let contexts = [8_192, 16_384, 32_768]
        .map(|context| {
            record(
                &format!("r{context}"),
                &format!("r{context}"),
                Kind::Startup,
                context,
                BASE + PER_TOKEN * context,
            )
        })
        .to_vec();
    let inline = |equation: &str, parameters: &[&str]| FitRequest {
        equation: FitEquation::Inline(equation.to_owned()),
        parameters: parameters.iter().map(|name| (*name).to_owned()).collect(),
        ..estimate_request()
    };

    for (catalog, request, records, expected) in [
        (
            &kv_cache,
            FitRequest {
                parameters: ["base", "perToken", "perTokenQ8"]
                    .map(str::to_owned)
                    .to_vec(),
                ..estimate_request()
            },
            &f16_only,
            "sizing fit is unsolvable: parameter \"perTokenQ8\" has no data: its coefficient is zero on every fit point; fitting only base, perToken would solve it",
        ),
        (
            &linear,
            estimate_request(),
            &contexts[..1].to_vec(),
            "sizing fit is unsolvable: 1 distinct fit points cannot determine 2 parameters; fitting only base would solve it",
        ),
        (
            &linear,
            inline(
                "${a} * ${total-context} + ${b} * 2 * ${total-context} + ${c}",
                &["a", "b", "c"],
            ),
            &contexts,
            "sizing fit is unsolvable: parameters \"a\" and \"b\" are indistinguishable: their coefficients are proportional on every fit point; fitting only a, c would solve it",
        ),
        (
            &linear,
            inline(
                "${a} * ${total-context} + ${b} + ${c} * (${total-context} + 1)",
                &["a", "b", "c"],
            ),
            &contexts,
            "sizing fit is unsolvable: the fit points determine only 2 of 3 parameters; fitting only a, b would solve it",
        ),
    ] {
        assert_eq!(
            fit(catalog, &request, records)
                .expect_err("unsolvable fit")
                .to_string(),
            expected
        );
    }
}

#[test]
fn check_reports_residuals_against_the_equation_and_headroom_against_the_estimate() {
    let catalog = kv_cache_catalog(&format!(
        "base: {BASE}, perToken: {PER_TOKEN}, perTokenQ8: {PER_TOKEN_Q8}, marginBytes: 1000"
    ));
    let records = [
        kv_record(
            "f16-8192",
            "f16-8192",
            Kind::Startup,
            "f16",
            8_192,
            BASE + PER_TOKEN * 8_192 + 300,
        ),
        kv_record(
            "q8_0-16384",
            "q8_0-16384",
            Kind::Startup,
            "q8_0",
            16_384,
            BASE + PER_TOKEN_Q8 * 16_384 + 1_500,
        ),
    ];

    let report = check(&catalog, &estimate_request(), &records).expect("check");

    assert_eq!(
        report
            .points
            .iter()
            .map(|point| (
                point.record_id.as_str(),
                point.equation,
                point.allowance,
                point.residual,
                point.headroom
            ))
            .collect::<Vec<_>>(),
        [
            ("f16-8192", BASE + PER_TOKEN * 8_192, 1_000, 300, 700),
            (
                "q8_0-16384",
                BASE + PER_TOKEN_Q8 * 16_384,
                1_000,
                1_500,
                -500
            ),
        ]
    );
    assert_eq!(
        report
            .groups
            .iter()
            .map(|group| (
                group.choices.clone(),
                group.residuals.maximum,
                group.minimum_headroom
            ))
            .collect::<Vec<_>>(),
        [
            (precision_choice("f16"), 300, 700),
            (precision_choice("q8_0"), 1_500, -500),
        ]
    );
    assert_eq!(
        report
            .under_predictions
            .iter()
            .map(|point| point.record_id.as_str())
            .collect::<Vec<_>>(),
        ["q8_0-16384"]
    );
    for request in [
        FitRequest {
            equation: FitEquation::Inline("${base}".to_owned()),
            ..estimate_request()
        },
        FitRequest {
            parameters: vec!["base".to_owned()],
            ..estimate_request()
        },
    ] {
        assert!(matches!(
            check(&catalog, &request, &records),
            Err(FitError::CheckRequiresStoredEstimate)
        ));
    }
}

#[test]
fn unified_records_are_judged_by_their_total_memory_use_against_both_estimates() {
    let catalog = unified_catalog(HOST_BASE);
    let accelerator = |context| BASE + PER_TOKEN * context;
    let records = [
        on_unified(
            record("total", "d0", Kind::Startup, 8_192, accelerator(8_192)),
            Some(accelerator(8_192) + HOST_BASE - 400),
            None,
        ),
        on_unified(
            record(
                "increase",
                "d1",
                Kind::Measurement,
                16_384,
                accelerator(16_384),
            ),
            Some(accelerator(16_384) + HOST_BASE - 400),
            Some(accelerator(16_384) + HOST_BASE + 700),
        ),
        on_unified(
            record("unread", "d2", Kind::Startup, 32_768, accelerator(32_768)),
            None,
            None,
        ),
        // A deployment's increase also holds what other workloads started, so it never counts.
        on_unified(
            record("deployment", "d3", Kind::Startup, 8_192, accelerator(8_192)),
            Some(accelerator(8_192) + HOST_BASE - 300),
            Some(accelerator(8_192) + HOST_BASE + 900),
        ),
    ];

    let report = check(&catalog, &estimate_request(), &records).expect("check");

    assert_eq!(
        report
            .points
            .iter()
            .map(|point| (
                point.record_id.as_str(),
                point.reading.as_str(),
                point.host_estimate,
                point.residual,
                point.headroom
            ))
            .collect::<Vec<_>>(),
        [
            ("total", "total-memory-use", Some(HOST_BASE), -400, 400),
            ("increase", "host-used-increase", Some(HOST_BASE), 700, -700),
            ("deployment", "total-memory-use", Some(HOST_BASE), -300, 300),
        ]
    );
    assert_eq!(report.unread_total_memory_use, ["unread"]);
    assert_eq!(
        report.failure(),
        Some("1 record(s) read above the estimate".to_owned())
    );
    let total_memory_use = "total-memory-use"
        .parse::<ObservedQuantity>()
        .expect("quantity");
    assert_eq!(
        readings::launch_readings(&records)
            .0
            .iter()
            .map(|reading| total_memory_use.value(reading))
            .collect::<Vec<_>>(),
        [
            Some(accelerator(8_192) + HOST_BASE - 400),
            Some(accelerator(16_384) + HOST_BASE + 700),
            None,
            Some(accelerator(8_192) + HOST_BASE - 300),
        ]
    );
}

/// Two Basalt measurements on a GB10 at 4 x 32,768 and 4 x 262,144, read as recorded. Each is
/// judged by its larger host reading: the container's total memory use at the smaller context, the host's
/// used memory over its baseline at the larger.
#[test]
fn recorded_gb10_records_are_judged_by_their_larger_host_reading() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/sizing-fit-unified");
    let read = crate::telemetry::RecordLines::read(&[fixture]).expect("unified fixture records");
    assert_eq!(read.malformed.len(), 0);
    // The fixture catalog stands in for the record's own configuration; the readings stay as
    // recorded.
    let records = read
        .lines
        .into_iter()
        .map(|recorded| {
            let mut record = recorded.line;
            let inputs = inputs_mut(&mut record);
            let total = inputs
                .engine_parameter_values
                .iter()
                .find(|value| value.parameter_id == "total-context")
                .cloned()
                .expect("total context");
            *inputs = record_inputs_of(record_template(), total);
            record
        })
        .collect::<Vec<_>>();

    let report = check(&unified_catalog(HOST_BASE), &estimate_request(), &records).expect("check");

    let accelerator = |context: u64| BASE + PER_TOKEN * context;
    assert_eq!(
        report
            .points
            .iter()
            .map(|point| (
                point.total_context,
                point.reading.as_str(),
                point.observed,
                point.headroom
            ))
            .collect::<Vec<_>>(),
        [
            (
                Some(131_072),
                "total-memory-use",
                36_596_281_344,
                (accelerator(131_072) + HOST_BASE) as i64 - 36_596_281_344
            ),
            (
                Some(1_048_576),
                "host-used-increase",
                55_066_095_616,
                (accelerator(1_048_576) + HOST_BASE) as i64 - 55_066_095_616
            ),
        ]
    );
    assert_eq!(report.unread_total_memory_use, Vec::<String>::new());
}

#[test]
fn a_lowered_host_constant_fails_the_unified_check() {
    let total = BASE + PER_TOKEN * 8_192 + HOST_BASE;
    let records = [on_unified(
        record(
            "total",
            "d0",
            Kind::Startup,
            8_192,
            BASE + PER_TOKEN * 8_192,
        ),
        Some(total),
        None,
    )];

    let stored = check(&unified_catalog(HOST_BASE), &estimate_request(), &records).expect("check");
    let lowered = check(
        &unified_catalog(HOST_BASE - 1),
        &estimate_request(),
        &records,
    )
    .expect("check");

    assert_eq!(stored.failure(), None);
    assert_eq!(
        lowered
            .under_predictions
            .iter()
            .map(|point| (point.record_id.as_str(), point.headroom))
            .collect::<Vec<_>>(),
        [("total", -1)]
    );
    assert_eq!(
        lowered.failure(),
        Some("1 record(s) read above the estimate".to_owned())
    );
}

#[test]
fn a_check_that_judges_no_record_fails() {
    let catalog = unified_catalog(HOST_BASE);
    let records = [on_unified(
        record(
            "unread",
            "d0",
            Kind::Startup,
            8_192,
            BASE + PER_TOKEN * 8_192,
        ),
        None,
        None,
    )];

    let report = check(&catalog, &estimate_request(), &records).expect("check");

    assert_eq!(report.points, Vec::new());
    assert_eq!(
        report.failure(),
        Some("1 unified record(s) have no total memory use reading".to_owned())
    );
}

#[test]
fn recorded_gb10_sweep_still_checks_but_cannot_fit() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/sizing-fit");
    let catalog = Catalog::load_with_policy(
        &fixture.join("catalog"),
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("sizing fit fixture catalog");
    let read = crate::telemetry::RecordLines::read(&[fixture.join("telemetry")])
        .expect("sizing fit fixture records");
    assert_eq!((read.lines.len(), read.malformed.len()), (42, 0));
    let records = read
        .lines
        .into_iter()
        .map(|recorded| recorded.line)
        .collect::<Vec<_>>();

    for (binding_id, minimum_headroom) in [
        ("q3-iq3-s", (2_247_483_648, 2_278_285_568)),
        ("q4-k-m", (2_247_483_648, 2_278_596_864)),
    ] {
        let request = FitRequest {
            model_id: "nanbeige-4-3-33b".to_owned(),
            configuration_id: "llama-cpp".to_owned(),
            hardware_class_id: "nvidia-unified".to_owned(),
            binding_id: binding_id.to_owned(),
            ..estimate_request()
        };

        let Err(FitError::NoUsableRecords { skipped }) = fit(&catalog, &request, &records) else {
            panic!("legacy measurements are diagnostic only");
        };
        assert!(!skipped.is_empty());
        assert!(skipped.iter().all(|record| record.reason
            == "legacy measurement has no verified scenario; use it to check the estimate"));
        // The sweep predates total memory use readings, so its unified records can't be judged as they
        // are; read with a total memory use equal to their accelerator memory, as the fixture's catalog
        // declares no host estimate, they check as the accelerator estimate alone.
        let unread = check(&catalog, &request, &records).expect("check unread");
        let with_draw = records
            .iter()
            .cloned()
            .map(|mut record| {
                let reading = reading_mut(&mut record);
                reading.total_bytes = Some(reading.gpus.iter().map(|gpu| gpu.bytes).sum());
                record
            })
            .collect::<Vec<_>>();
        let check = check(&catalog, &request, &with_draw).expect("check");
        assert!(
            check
                .points
                .iter()
                .all(|point| point.reading == "total-memory-use" && point.host_estimate == Some(0)),
            "{binding_id}"
        );
        assert_eq!(check.failure(), None, "{binding_id}");
        assert_eq!(
            (
                unread.points.len(),
                unread.unread_total_memory_use.len(),
                unread.failure()
            ),
            (
                0,
                check.points.len(),
                Some(format!(
                    "{} unified record(s) have no total memory use reading",
                    check.points.len()
                ))
            ),
            "{binding_id}"
        );
        assert_eq!(
            (
                check.under_predictions.len(),
                check
                    .groups
                    .iter()
                    .map(|group| group.minimum_headroom)
                    .collect::<Vec<_>>(),
            ),
            (0, vec![minimum_headroom.0, minimum_headroom.1]),
            "{binding_id}"
        );
    }
}

#[test]
fn a_not_sized_configuration_fits_by_context_and_full_gpu_records_at_the_total_they_hold() {
    let catalog = unsized_catalog();
    let mut records = vec![
        record(
            "by-context",
            "d0",
            Kind::Startup,
            8_192,
            BASE + PER_TOKEN * 8_192,
        ),
        by_context(record(
            "by-context-mode",
            "d1",
            Kind::Startup,
            16_384,
            BASE + PER_TOKEN * 16_384,
        )),
    ];
    // A full GPU record counts at its started total, whatever total its launch values carry.
    for (index, started) in [32_768, 65_536].into_iter().enumerate() {
        records.push(full_gpu(
            record(
                &format!("full-gpu-{started}"),
                &format!("f{index}"),
                Kind::Startup,
                1_024,
                BASE + PER_TOKEN * started,
            ),
            Some(started),
        ));
    }
    records.push(full_gpu(
        record("full-gpu-unreported", "f2", Kind::Startup, 1_024, 1),
        None,
    ));
    let request = FitRequest {
        equation: FitEquation::Inline(LINEAR_EQUATION.to_owned()),
        parameters: vec!["base".to_owned(), "perToken".to_owned()],
        ..estimate_request()
    };

    let report = fit(&catalog, &request, &records).expect("fit");

    assert_eq!(
        (
            report.joint.parameters,
            fitted_record_ids(&report.joint.points),
            report.skipped,
        ),
        (
            BTreeMap::from([
                ("base".to_owned(), BASE),
                ("perToken".to_owned(), PER_TOKEN)
            ]),
            vec![
                "by-context",
                "by-context-mode",
                "full-gpu-32768",
                "full-gpu-65536"
            ],
            vec![SkippedRecord {
                record_id: "full-gpu-unreported".to_owned(),
                reason: "full GPU record has no total context its engine started with".to_owned(),
            }],
        )
    );
}

#[test]
fn check_reads_a_full_gpu_record_at_its_started_total_and_names_one_without() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let records = [
        full_gpu(
            record("started", "f0", Kind::Startup, 1_024, 1 + 32_768),
            Some(32_768),
        ),
        full_gpu(record("unreported", "f1", Kind::Startup, 1_024, 1), None),
    ];

    let report = check(&catalog, &estimate_request(), &records).expect("check");

    assert_eq!(
        (
            report
                .points
                .iter()
                .map(|point| (
                    point.record_id.as_str(),
                    point.total_context,
                    point.equation,
                    point.residual
                ))
                .collect::<Vec<_>>(),
            report.skipped,
        ),
        (
            vec![("started", Some(32_768), 1 + 32_768, 0)],
            vec![SkippedRecord {
                record_id: "unreported".to_owned(),
                reason: "full GPU record has no total context its engine started with".to_owned(),
            }],
        )
    );
}

#[test]
fn every_record_of_an_engine_path_that_grows_after_ready_is_left_out_and_named() {
    use crate::model::engine::test_support::strata::{CATALOG_ENGINE, load_catalog};

    let catalog = load_catalog(CATALOG_ENGINE, INKLING_MODEL).expect("Inkling catalog");
    let inkling = |mut record: RecordLine| {
        let inputs = inputs_mut(&mut record);
        inputs.model_id = "fixture-strata-model".to_owned();
        inputs.configuration_id = "strata-inkling".to_owned();
        inputs.model_artifact_id = "fixture-inkling-pack".to_owned();
        inputs.auxiliary_artifact_ids = vec!["fixture-tokenizer".to_owned()];
        inputs.engine_release_id = "fixture-strata".to_owned();
        inputs.engine_artifact_id = "linux-amd64-cuda".to_owned();
        record
    };
    let records = [
        inkling(record(
            "by-context-8192",
            "d0",
            Kind::Startup,
            8_192,
            BASE + PER_TOKEN * 8_192,
        )),
        inkling(record(
            "by-context-16384",
            "d1",
            Kind::Startup,
            16_384,
            BASE + PER_TOKEN * 16_384,
        )),
        inkling(full_gpu(
            record(
                "full-gpu",
                "f0",
                Kind::Startup,
                1_024,
                BASE + PER_TOKEN * 32_768,
            ),
            Some(32_768),
        )),
    ];
    let request = FitRequest {
        model_id: "fixture-strata-model".to_owned(),
        configuration_id: "strata-inkling".to_owned(),
        binding_id: "fixture-inkling-pack".to_owned(),
        equation: FitEquation::Inline(LINEAR_EQUATION.to_owned()),
        parameters: vec!["base".to_owned(), "perToken".to_owned()],
        ..estimate_request()
    };

    let reason = "record of an engine path that takes more memory after it is ready, so its memory at ready is not what its context needs";
    let error = fit(&catalog, &request, &records).expect_err("no record to fit");
    assert_eq!(
        error.to_string(),
        format!("every matching record was left out of the fit: {reason}")
    );
    let FitError::NoUsableRecords { skipped } = error else {
        panic!("unexpected fit error {error:?}");
    };
    assert_eq!(
        skipped,
        ["by-context-8192", "by-context-16384", "full-gpu"]
            .map(|record_id| SkippedRecord {
                record_id: record_id.to_owned(),
                reason: reason.to_owned(),
            })
            .to_vec()
    );
}

#[test]
fn a_glimmer_launch_with_vision_on_is_a_fit_point() {
    let catalog = crate::model::engine::test_support::strata::load_glimmer_catalog();
    let records = [8_192, 16_384].map(|context| {
        let mut record = by_context(record(
            &format!("by-context-{context}"),
            &format!("d{context}"),
            Kind::Startup,
            context,
            BASE + PER_TOKEN * context,
        ));
        let inputs = inputs_mut(&mut record);
        inputs.model_id = "fixture-glimmer".to_owned();
        inputs.configuration_id = "strata-glimmer".to_owned();
        inputs.model_artifact_id = "fixture-glimmer-gguf".to_owned();
        inputs.auxiliary_artifact_ids = vec!["fixture-vision".to_owned()];
        inputs.engine_release_id = "strata-0-2-41".to_owned();
        inputs.engine_artifact_id = "linux-amd64-cuda".to_owned();
        inputs.option_values = vec![option(
            "vision",
            "enabled",
            record::parameter_value::Value::Boolean(true),
        )];
        record
    });
    let request = FitRequest {
        model_id: "fixture-glimmer".to_owned(),
        configuration_id: "strata-glimmer".to_owned(),
        binding_id: "fixture-glimmer-gguf".to_owned(),
        equation: FitEquation::Inline(LINEAR_EQUATION.to_owned()),
        parameters: vec!["base".to_owned(), "perToken".to_owned()],
        series: SeriesSelection::AllRealizable,
        ..estimate_request()
    };

    let report = fit(&catalog, &request, &records).expect("fit");

    assert_eq!(
        (
            report.joint.parameters,
            fitted_record_ids(&report.joint.points),
            report.skipped,
        ),
        (
            BTreeMap::from([
                ("base".to_owned(), BASE),
                ("perToken".to_owned(), PER_TOKEN)
            ]),
            vec!["by-context-16384", "by-context-8192"],
            Vec::new(),
        )
    );
}

#[test]
fn a_full_gpu_basalt_launch_is_left_out_since_its_pool_grows_after_ready() {
    use crate::model::engine::test_support::basalt::{CATALOG_ENGINE, CATALOG_MODEL, load_catalog};

    let catalog = load_catalog(CATALOG_ENGINE, CATALOG_MODEL).expect("Basalt catalog");
    let basalt = |mut record: RecordLine| {
        let inputs = inputs_mut(&mut record);
        inputs.model_id = "fixture-basalt-model".to_owned();
        inputs.configuration_id = "basalt-nvidia".to_owned();
        inputs.model_artifact_id = "fixture-basalt-pack".to_owned();
        inputs.engine_release_id = "fixture-basalt".to_owned();
        inputs.engine_artifact_id = "linux-amd64-cuda".to_owned();
        record
    };
    let records = [8_192, 16_384]
        .into_iter()
        .map(|context| {
            basalt(by_context(record(
                &format!("by-context-{context}"),
                &format!("d{context}"),
                Kind::Startup,
                context,
                BASE + PER_TOKEN * context,
            )))
        })
        .chain([basalt(full_gpu(
            record("full-gpu", "f0", Kind::Startup, 1_024, BASE),
            Some(32_768),
        ))])
        .collect::<Vec<_>>();
    let request = FitRequest {
        model_id: "fixture-basalt-model".to_owned(),
        configuration_id: "basalt-nvidia".to_owned(),
        binding_id: "fixture-basalt-pack".to_owned(),
        equation: FitEquation::Inline(LINEAR_EQUATION.to_owned()),
        parameters: vec!["base".to_owned(), "perToken".to_owned()],
        ..estimate_request()
    };

    let report = fit(&catalog, &request, &records).expect("fit");

    assert_eq!(
        (
            report.joint.parameters,
            fitted_record_ids(&report.joint.points),
            report.skipped,
        ),
        (
            BTreeMap::from([
                ("base".to_owned(), BASE),
                ("perToken".to_owned(), PER_TOKEN)
            ]),
            vec!["by-context-16384", "by-context-8192"],
            vec![SkippedRecord {
                record_id: "full-gpu".to_owned(),
                reason: "full GPU record of an engine whose context pool grows into free memory after it is ready, so its memory at ready is not what its context needs".to_owned(),
            }],
        )
    );
}

#[test]
fn each_line_kind_counts_with_its_launch_and_only_a_launch_reading_is_a_fit_point() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let mut restart = record(
        "restart",
        "d0",
        Kind::Startup,
        8_192,
        BASE + PER_TOKEN * 8_192 + 300,
    );
    restart.key.as_mut().expect("key").engine_start = 2;
    let mut requests = record("requests", "d0", Kind::Peak, 8_192, 0);
    requests.line = Some(Line::Requests(Default::default()));
    let mut warm_launch = record(
        "warm-launch",
        "m0",
        Kind::Startup,
        16_384,
        BASE + PER_TOKEN * 16_384,
    );
    warm_launch.key.as_mut().expect("key").lifecycle_generation = 2;
    let records = vec![
        record(
            "peak",
            "d0",
            Kind::Peak,
            8_192,
            BASE + PER_TOKEN * 8_192 + 500,
        ),
        record(
            "startup",
            "d0",
            Kind::Startup,
            8_192,
            BASE + PER_TOKEN * 8_192,
        ),
        restart,
        requests,
        record(
            "measurement",
            "m0",
            Kind::Measurement,
            16_384,
            BASE + PER_TOKEN * 16_384,
        ),
        record(
            "later-measurement",
            "m0",
            Kind::Peak,
            16_384,
            BASE + PER_TOKEN * 16_384 + 200,
        ),
        warm_launch,
        record("no-launch", "x0", Kind::Peak, 8_192, 1),
        record("no-launch", "x0", Kind::Peak, 8_192, 1),
    ];

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(
        report
            .joint
            .points
            .iter()
            .map(|point| (
                point.record_id.as_str(),
                point.kind,
                point.fitted,
                point.residual
            ))
            .collect::<Vec<_>>(),
        [
            ("peak", "peak", false, 500),
            ("startup", "startup", true, 0),
            ("restart", "startup", false, 300),
            ("measurement", "measurement", false, 0),
            ("later-measurement", "measurement", false, 200),
            ("warm-launch", "startup", true, 0),
        ]
    );
    assert_eq!(
        report.skipped,
        [
            SkippedRecord {
                record_id: "restart".to_owned(),
                reason: "later engine start of this deployment generation".to_owned(),
            },
            SkippedRecord {
                record_id: "measurement".to_owned(),
                reason: "legacy measurement has no verified scenario; use it to check the estimate"
                    .to_owned(),
            },
        ]
    );
    assert_eq!(warm_growth(&report), [("d0", Some(500)), ("m0", None)]);
    assert_eq!(memory_lines_without_launch(&records), 1);
}

#[test]
fn lines_without_a_usable_reading_are_named_with_the_reason() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let ready = |record_id: &str, owner_id: &str, context: u64| {
        record(
            record_id,
            owner_id,
            Kind::Startup,
            context,
            BASE + PER_TOKEN * context,
        )
    };
    let ended = |record_id: &str, outcome: StartupOutcome| {
        let mut record = ready(record_id, record_id, 8_192);
        let startup = launch_mut(&mut record).startup.as_mut().expect("startup");
        startup.outcome = outcome.into();
        startup.ready = None;
        record
    };
    let mut stop_without_peak = record("stop", "d0", Kind::Peak, 8_192, 0);
    let Some(Line::Memory(memory)) = stop_without_peak.line.as_mut() else {
        panic!("memory line");
    };
    memory.peak = None;
    let mut unread_gpu = ready("unread-gpu", "u0", 8_192);
    reading_mut(&mut unread_gpu).gpus.clear();
    // Two launch lines of one engine start, the second written by a racing writer.
    let first = ready("twin-a", "t0", 16_384);
    let mut second = ready("twin-b", "t0", 16_384);
    reading_mut(&mut second).gpus[0].bytes += 1;
    let twin_peak = record("twin-peak", "t0", Kind::Peak, 16_384, 1);
    // Others' use and an unknown engine start change nothing a fit reads.
    let mut busy = ready("busy", "b0", 32_768);
    reading_mut(&mut busy).gpus[0].others_bytes = Some(9_000_000);
    reading_mut(&mut busy).others_host_bytes = Some(9_000_000);
    launch_mut(&mut busy).started_at_unix_ms = None;
    let records = vec![
        ready("startup", "d0", 8_192),
        stop_without_peak,
        ended("failed", StartupOutcome::Failed),
        ended("stopped", StartupOutcome::Stopped),
        ended("no-ready-reading", StartupOutcome::Ready),
        unread_gpu,
        first,
        second,
        twin_peak,
        busy,
    ];

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    let twins = "2 launch lines share the launch key of deployment \"t0\", generation 1, engine start 1, so their readings can't be told apart";
    assert_eq!(
        (
            fitted_record_ids(&report.joint.points),
            report
                .skipped
                .iter()
                .map(|skipped| (skipped.record_id.as_str(), skipped.reason.as_str()))
                .collect::<Vec<_>>(),
        ),
        (
            vec!["busy", "startup"],
            vec![
                ("stop", "stop line has no reading of its last hour"),
                (
                    "failed",
                    "launch failed to start, so it has no reading at ready"
                ),
                (
                    "stopped",
                    "launch was stopped before it was ready, so it has no reading at ready"
                ),
                (
                    "no-ready-reading",
                    "launch became ready with no reading at ready"
                ),
                ("unread-gpu", "record has no attributed-bytes"),
                ("twin-a", twins),
                ("twin-b", twins),
                ("twin-peak", twins),
            ],
        )
    );
    assert_eq!(
        report
            .joint
            .points
            .iter()
            .map(|point| point.residual)
            .collect::<Vec<_>>(),
        [0, 0]
    );
}

#[test]
fn a_unified_launch_without_a_total_reading_is_unread_never_zero() {
    let records = [
        on_unified(
            record(
                "no-total",
                "d0",
                Kind::Startup,
                8_192,
                BASE + PER_TOKEN * 8_192,
            ),
            None,
            None,
        ),
        // A dedicated launch's total sums its GPU and host memory, not a unified pool's use.
        record(
            "dedicated",
            "d1",
            Kind::Startup,
            8_192,
            BASE + PER_TOKEN * 8_192,
        ),
    ];
    let mut dedicated_total = records[1].clone();
    reading_mut(&mut dedicated_total).total_bytes = Some(1);

    let report = check(&unified_catalog(HOST_BASE), &estimate_request(), &records).expect("check");
    let total_memory_use = "total-memory-use"
        .parse::<ObservedQuantity>()
        .expect("quantity");

    assert_eq!(report.unread_total_memory_use, ["no-total"]);
    assert_eq!(
        report
            .points
            .iter()
            .map(|point| (point.record_id.as_str(), point.reading.as_str()))
            .collect::<Vec<_>>(),
        [("dedicated", "attributed-bytes")]
    );
    assert_eq!(
        readings::launch_readings(&[records[0].clone(), dedicated_total])
            .0
            .iter()
            .map(|reading| total_memory_use.value(reading))
            .collect::<Vec<_>>(),
        [None, None]
    );
}

#[test]
fn simulated_launches_are_left_out_with_the_reason_unless_a_test_reads_them() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let records = [
        record(
            "measured",
            "d0",
            Kind::Startup,
            8_192,
            BASE + PER_TOKEN * 8_192,
        ),
        simulated(record(
            "simulated",
            "d1",
            Kind::Startup,
            16_384,
            BASE + PER_TOKEN * 16_384,
        )),
    ];
    let reason = "simulated launch, whose readings are its own estimate rather than a measurement";

    let report = check(&catalog, &estimate_request(), &records).expect("check");
    let included = check(
        &catalog,
        &FitRequest {
            include_simulated_records: true,
            ..estimate_request()
        },
        &records,
    )
    .expect("check");

    assert_eq!(
        (checked_record_ids(&report.points), report.skipped),
        (
            vec!["measured"],
            vec![SkippedRecord {
                record_id: "simulated".to_owned(),
                reason: reason.to_owned(),
            }]
        )
    );
    assert_eq!(
        (checked_record_ids(&included.points), included.skipped),
        (vec!["measured", "simulated"], Vec::new())
    );
    let Err(FitError::NoUsableRecords { skipped }) =
        fit(&catalog, &estimate_request(), &records[1..])
    else {
        panic!("a fit of simulated launches alone must refuse them");
    };
    assert_eq!(
        skipped,
        [SkippedRecord {
            record_id: "simulated".to_owned(),
            reason: reason.to_owned(),
        }]
    );
}

#[test]
fn a_start_capped_at_the_maximum_context_is_named_and_never_a_fit_point() {
    let not_sized = unsized_catalog();
    let capped_at = |mut record: RecordLine, maximum: Option<u64>| {
        inputs_mut(&mut record).maximum_context_tokens = maximum;
        record
    };
    let records = [
        record(
            "by-context",
            "d0",
            Kind::Startup,
            8_192,
            BASE + PER_TOKEN * 8_192,
        ),
        record(
            "by-context-2",
            "d1",
            Kind::Startup,
            16_384,
            BASE + PER_TOKEN * 16_384,
        ),
        // A by-context launch at the maximum chose that context; it is not capped.
        capped_at(
            record(
                "by-context-max",
                "d2",
                Kind::Startup,
                24_576,
                BASE + PER_TOKEN * 24_576,
            ),
            Some(24_576),
        ),
        capped_at(
            full_gpu(
                record(
                    "capped",
                    "f0",
                    Kind::Startup,
                    1_024,
                    BASE + PER_TOKEN * 32_768,
                ),
                Some(32_768),
            ),
            Some(32_768),
        ),
        capped_at(
            full_gpu(
                record(
                    "below",
                    "f1",
                    Kind::Startup,
                    1_024,
                    BASE + PER_TOKEN * 49_152,
                ),
                Some(49_152),
            ),
            Some(65_536),
        ),
        // Without a recorded maximum a start can't be told capped.
        capped_at(
            full_gpu(
                record(
                    "no-maximum",
                    "f2",
                    Kind::Startup,
                    1_024,
                    BASE + PER_TOKEN * 65_536,
                ),
                Some(65_536),
            ),
            None,
        ),
    ];
    let request = FitRequest {
        equation: FitEquation::Inline(LINEAR_EQUATION.to_owned()),
        parameters: vec!["base".to_owned(), "perToken".to_owned()],
        ..estimate_request()
    };

    let report = fit(&not_sized, &request, &records).expect("fit");

    assert_eq!(
        (
            fitted_record_ids(&report.joint.points),
            report.capped_at_maximum_context,
            report.skipped,
        ),
        (
            vec![
                "below",
                "by-context",
                "by-context-2",
                "by-context-max",
                "no-maximum"
            ],
            vec!["capped".to_owned()],
            vec![SkippedRecord {
                record_id: "capped".to_owned(),
                reason: "full GPU launch stopped at the model's maximum context".to_owned(),
            }],
        )
    );
    let checked = check(
        &catalog(LINEAR_EQUATION, None),
        &estimate_request(),
        &records,
    )
    .expect("check");
    assert_eq!(
        (
            checked_record_ids(&checked.points).len(),
            checked.capped_at_maximum_context
        ),
        (6, vec!["capped".to_owned()])
    );
}

#[test]
fn a_llama_cpp_start_that_left_layers_off_the_gpu_is_left_out_with_the_reason() {
    let catalog = unified_catalog(HOST_BASE);
    let with_layers =
        |mut record: RecordLine, layers_on_gpu: Option<u32>, layer_count: Option<u32>| {
            launch_mut(&mut record)
                .startup
                .get_or_insert_default()
                .engine_figures = Some(EngineFigures::LlamaCpp(LlamaCppFigures {
                extractor_version: 1,
                layers_on_gpu,
                layer_count,
            }));
            record
        };
    let mut records = [
        with_layers(
            record("partial", "d0", Kind::Startup, 8_192, BASE),
            Some(40),
            Some(43),
        ),
        with_layers(
            record("full", "d1", Kind::Startup, 8_192, BASE + PER_TOKEN * 8_192),
            Some(49),
            Some(49),
        ),
        with_layers(
            record(
                "unreported",
                "d2",
                Kind::Startup,
                16_384,
                BASE + PER_TOKEN * 16_384 + 123,
            ),
            Some(40),
            None,
        ),
        record(
            "full-large",
            "d3",
            Kind::Startup,
            16_384,
            BASE + PER_TOKEN * 16_384,
        ),
    ];
    inputs_mut(&mut records[0]).launch_argument_tokens =
        ["--n-gpu-layers", "40"].map(str::to_owned).to_vec();
    let partial = SkippedRecord {
        record_id: "partial".to_owned(),
        reason: "llama.cpp start left 3 of 43 layers off the GPU, so its GPU memory is not what its context needs there".to_owned(),
    };

    let report = check(&catalog, &estimate_request(), &records).expect("check");
    let fitted = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(
        (checked_record_ids(&report.points), report.skipped),
        (
            vec!["full", "unreported", "full-large"],
            vec![partial.clone()]
        )
    );
    assert_eq!(
        (fitted_record_ids(&fitted.joint.points), fitted.skipped),
        (
            vec!["full", "full-large"],
            vec![
                partial,
                SkippedRecord {
                    record_id: "unreported".to_owned(),
                    reason: "llama.cpp start has no verified full GPU layer placement".to_owned(),
                }
            ]
        )
    );
}

#[test]
fn a_dedicated_start_peak_above_the_estimate_is_reported_apart_and_never_fails_the_check() {
    // The fixture catalog stores a base and per-token cost of one.
    let catalog = catalog(LINEAR_EQUATION, None);
    let ready = 1 + 8_192;
    let records = [
        with_start_peak(
            record("warm", "d0", Kind::Startup, 8_192, ready),
            ready + 500,
        ),
        record("no-peak", "d1", Kind::Startup, 16_384, 1 + 16_384),
        // A development measurement has no start peak of its own.
        record("measured", "d2", Kind::Measurement, 8_192, ready),
    ];

    let report = check(&catalog, &estimate_request(), &records).expect("check");

    assert_eq!(
        report
            .start_peaks
            .iter()
            .map(|point| (
                point.record_id.as_str(),
                point.kind,
                point.observed,
                point.host_estimate,
                point.headroom
            ))
            .collect::<Vec<_>>(),
        [("warm", "start-peak", ready + 500, None, -500)]
    );
    assert_eq!(
        checked_record_ids(&report.points),
        ["warm", "no-peak", "measured"]
    );
    assert_eq!(report.failure(), None);
}

#[test]
fn a_unified_start_peak_above_the_estimate_fails_the_check() {
    let accelerator = BASE + PER_TOKEN * 8_192;
    let total = accelerator + HOST_BASE;
    let peak = |start_peak_total: u64| {
        let mut record = on_unified(
            record("warm", "d0", Kind::Startup, 8_192, accelerator),
            Some(total),
            None,
        );
        let start_peak = launch_mut(&mut record)
            .startup
            .get_or_insert_default()
            .start_peak
            .get_or_insert_default();
        start_peak.highest = Some(MemoryReading {
            total_bytes: Some(start_peak_total),
            ..MemoryReading::default()
        });
        [record]
    };

    let within = check(
        &unified_catalog(HOST_BASE),
        &estimate_request(),
        &peak(total),
    )
    .expect("check");
    let above = check(
        &unified_catalog(HOST_BASE),
        &estimate_request(),
        &peak(total + 1),
    )
    .expect("check");

    assert_eq!(
        within
            .start_peaks
            .iter()
            .map(|point| (point.reading.as_str(), point.host_estimate, point.headroom))
            .collect::<Vec<_>>(),
        [("total-memory-use", Some(HOST_BASE), 0)]
    );
    assert_eq!(within.failure(), None);
    assert_eq!(
        above
            .start_peaks
            .iter()
            .map(|point| point.headroom)
            .collect::<Vec<_>>(),
        [-1]
    );
    assert_eq!(
        above.failure(),
        Some("1 unified start peak(s) read above the estimate".to_owned())
    );
}

#[test]
fn dedicated_host_memory_is_compared_with_the_host_estimate_where_read() {
    let unified = unified_catalog(HOST_BASE);
    let accelerator = BASE + PER_TOKEN * 8_192;
    let with_host = |mut record: RecordLine, host_bytes: u64| {
        reading_mut(&mut record).host_bytes = Some(host_bytes);
        record
    };
    let records = [
        with_host(
            record("host", "d0", Kind::Startup, 8_192, accelerator),
            HOST_BASE + 300,
        ),
        record("unread", "d1", Kind::Startup, 8_192, accelerator),
        // On unified memory host memory is part of the total memory use already judged.
        with_host(
            on_unified(
                record("unified", "d2", Kind::Startup, 8_192, accelerator),
                Some(accelerator + HOST_BASE),
                None,
            ),
            HOST_BASE,
        ),
    ];

    let report = check(&unified, &estimate_request(), &records).expect("check");
    let without_host_estimate = check(
        &catalog(LINEAR_EQUATION, None),
        &estimate_request(),
        &records[..2],
    )
    .expect("check");

    assert_eq!(
        report
            .host_points
            .iter()
            .map(|point| (
                point.record_id.as_str(),
                point.reading.as_str(),
                point.equation,
                point.residual,
                point.headroom
            ))
            .collect::<Vec<_>>(),
        [("host", "host-bytes", HOST_BASE, 300, -300)]
    );
    assert_eq!(report.failure(), None);
    assert_eq!(without_host_estimate.host_points, Vec::new());
}

#[test]
fn unverifiable_custom_arguments_are_masked_and_require_opt_in_for_checks() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let mut records = [8_192, 16_384, 32_768]
        .into_iter()
        .map(|context| {
            record(
                &format!("r{context}"),
                &format!("d{context}"),
                Kind::Startup,
                context,
                BASE + PER_TOKEN * context,
            )
        })
        .collect::<Vec<_>>();
    inputs_mut(&mut records[2]).custom_argument_tokens =
        ["--cache-type-k", "q8_0"].map(str::to_owned).to_vec();
    reading_mut(&mut records[2]).gpus[0].bytes += 500;

    let default = estimate_request();
    let skipped = fit(&catalog, &default, &records).expect("fit without overrides");
    assert_eq!(skipped.point_count, 2);
    assert_eq!(
        fitted_record_ids(&skipped.joint.points),
        ["r16384", "r8192"]
    );
    assert_eq!(
        skipped.custom_argument_records,
        [CustomArgumentRecord {
            record_id: "r32768".to_owned(),
            custom_argument_tokens: vec!["<omitted>".to_owned()],
        }]
    );
    assert_eq!(skipped.series.read[0].record_count, 2);
    let diagnostic = check(&catalog, &default, &records).expect("check without overrides");
    assert_eq!(
        diagnostic.custom_argument_records,
        skipped.custom_argument_records
    );
    // The catalog fixture stores unit constants, so both unmodified launches are already overruns.
    let baseline = [
        ("r16384", 604_963_391, -604_963_391),
        ("r8192", 302_981_695, -302_981_695),
    ];
    assert_eq!(overruns(&diagnostic), baseline);

    let opted_in = FitRequest {
        include_custom_argument_records: true,
        ..default
    };
    let included = fit(&catalog, &opted_in, &records).expect("fit with override diagnostics");
    assert_eq!(included.point_count, 2);
    assert_eq!(
        fitted_record_ids(&included.joint.points),
        ["r16384", "r8192"]
    );
    assert_eq!(included.joint.parameters, skipped.joint.parameters);
    assert_eq!(included.proposal.margin, skipped.proposal.margin);
    assert_eq!(
        included
            .joint
            .largest_under_prediction
            .as_ref()
            .map(|point| (point.record_id.as_str(), point.residual)),
        Some(("r32768", 500))
    );
    assert_eq!(included.series.read[0].record_count, 3);
    assert_eq!(included.custom_argument_records, []);
    assert_eq!(
        included.skipped,
        [SkippedRecord {
            record_id: "r32768".to_owned(),
            reason: "record has unverifiable custom arguments".to_owned(),
        }]
    );

    let diagnostic = check(&catalog, &opted_in, &records).expect("check with override diagnostics");
    assert_eq!(diagnostic.custom_argument_records, []);
    assert_eq!(
        overruns(&diagnostic),
        [
            ("r32768", 1_208_927_283, -1_208_927_283),
            baseline[0],
            baseline[1]
        ]
    );

    fn overruns(report: &CheckReport) -> Vec<(&str, i64, i64)> {
        report
            .under_predictions
            .iter()
            .map(|point| (point.record_id.as_str(), point.residual, point.headroom))
            .collect()
    }
}

#[test]
fn peaks_widen_the_margin_and_report_warm_growth_without_moving_the_fit() {
    let catalog = catalog("${base} + ${perToken} * ${total-context}", None);
    let mut records = [8_192, 16_384]
        .into_iter()
        .enumerate()
        .map(|(index, context)| {
            record(
                &format!("r{index}"),
                &format!("d{index}"),
                Kind::Startup,
                context,
                BASE + PER_TOKEN * context,
            )
        })
        .collect::<Vec<_>>();
    records.push(record(
        "peak",
        "d0",
        Kind::Peak,
        8_192,
        BASE + PER_TOKEN * 8_192 + 500,
    ));
    // A launch the backend found running again, with no reading at ready, only its later peak.
    let mut found_running = record("found-running", "d9", Kind::Startup, 8_192, 0);
    launch_mut(&mut found_running)
        .startup
        .as_mut()
        .expect("startup")
        .ready = None;
    records.push(found_running);
    records.push(record(
        "restarted",
        "d9",
        Kind::Peak,
        8_192,
        BASE + PER_TOKEN * 8_192 + 900,
    ));

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(report.joint.parameters["perToken"], PER_TOKEN);
    assert_eq!(report.point_count, 2);
    assert_eq!(report.proposal.margin, Some(500));
    assert_eq!(
        report
            .joint
            .largest_under_prediction
            .as_ref()
            .expect("under-prediction")
            .record_id,
        "restarted"
    );
    assert_eq!(warm_growth(&report), [("d0", Some(500)), ("d1", None)]);
    assert_eq!(report.warm_growth.maximum_growth_bytes, None);
    let unknown = &report.warm_growth.realizations[1];
    assert_eq!(
        (unknown.fit_point_bytes, unknown.maximum_bytes),
        (Some(BASE + PER_TOKEN * 16_384), None)
    );
    let uncovered = "# The margin includes no reading after ready for 1 of 2 launches.\n";
    assert!(
        report.proposal.block.contains(uncovered),
        "{}",
        report.proposal.block
    );

    // A stop line with no reading leaves growth unknown, unlike a later reading that didn't rise.
    let mut later = record("d1-later", "d1", Kind::Peak, 16_384, 0);
    let Some(Line::Memory(memory)) = &mut later.line else {
        unreachable!()
    };
    let peak = memory.peak.take();
    records.push(later);
    let unread = fit(&catalog, &estimate_request(), &records).expect("fit");
    assert_eq!(unread.warm_growth, report.warm_growth);

    let Some(Line::Memory(memory)) = &mut records.last_mut().expect("later line").line else {
        unreachable!()
    };
    memory.peak = peak;
    memory
        .peak
        .as_mut()
        .and_then(|peak| peak.highest.as_mut())
        .expect("reading")
        .gpus[0]
        .bytes = BASE + PER_TOKEN * 16_384;
    let measured = fit(&catalog, &estimate_request(), &records).expect("fit");
    assert_eq!(warm_growth(&measured), [("d0", Some(500)), ("d1", Some(0))]);
    assert_eq!(measured.warm_growth.maximum_growth_bytes, Some(500));
    assert_eq!(measured.joint.parameters, report.joint.parameters);
    assert!(!measured.proposal.block.contains("after ready"));
}

#[test]
fn ignores_other_bindings_engine_releases_and_unavailable_points() {
    let catalog = catalog(
        "${base} + ${perToken} * ${total-context}",
        Some("${total-context} > 1000"),
    );
    let mut records = [8_192, 16_384]
        .into_iter()
        .enumerate()
        .map(|(index, context)| {
            record(
                &format!("r{index}"),
                &format!("d{index}"),
                Kind::Startup,
                context,
                BASE + PER_TOKEN * context,
            )
        })
        .collect::<Vec<_>>();
    let mut other_binding = record("other-binding", "x1", Kind::Startup, 4_096, 1);
    inputs_mut(&mut other_binding).model_artifact_id = "second-weights".to_owned();
    let mut other_engine = record("other-engine", "x2", Kind::Startup, 4_096, 1);
    inputs_mut(&mut other_engine).engine_release_id = "other-engine".to_owned();
    let unavailable = record("unavailable", "x3", Kind::Startup, 512, 1);
    records.extend([other_binding, other_engine, unavailable]);

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(report.joint.parameters["perToken"], PER_TOKEN);
    assert_eq!(report.point_count, 2);
    assert_eq!(
        report
            .skipped
            .iter()
            .map(|skipped| skipped.record_id.as_str())
            .collect::<Vec<_>>(),
        vec!["other-engine", "unavailable"]
    );
    assert_eq!(
        report.skipped[0].reason,
        "engine release \"other-engine\" shares no sizing with \"fixture-engine\" for this configuration"
    );
}

#[test]
fn admits_records_of_a_release_its_line_says_holds_memory_the_same_way() {
    let records = [
        ("default", "fixture-engine", 8_192),
        ("default-large", "fixture-engine", 24_576),
        ("linked", "fixture-engine-next", 16_384),
        ("unlinked", "fixture-engine-old", 32_768),
    ]
    .into_iter()
    .map(|(record_id, release_id, context)| {
        let mut record = record(
            record_id,
            record_id,
            Kind::Startup,
            context,
            BASE + PER_TOKEN * context,
        );
        inputs_mut(&mut record).engine_release_id = release_id.to_owned();
        record
    })
    .collect::<Vec<_>>();
    let fitted = |catalog: &Catalog| {
        let report = fit(catalog, &estimate_request(), &records).expect("fit");
        (
            fitted_record_ids(&report.joint.points)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            report
                .skipped
                .iter()
                .map(|skipped| (skipped.record_id.clone(), skipped.reason.clone()))
                .collect::<Vec<_>>(),
        )
    };
    let skipped = |record_id: &str, release_id: &str, target: &str| {
        (
            record_id.to_owned(),
            format!(
                "engine release {release_id:?} shares no sizing with {target:?} for this configuration"
            ),
        )
    };

    let ids = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();

    let linked = line_catalog("");
    assert_eq!(
        fitted(&linked),
        (
            ids(&["default", "default-large", "linked"]),
            vec![skipped("unlinked", "fixture-engine-old", "fixture-engine")]
        )
    );
    // On the candidate, the link reads the other way.
    let on_candidate = linked
        .with_engine_release(
            &dotcore_catalog::CatalogModelId("fixture-model".to_owned()),
            "fixture-engine-next",
            crate::model::engine::declaration_validator(),
        )
        .expect("the candidate as an override");
    assert_eq!(
        fitted(&on_candidate),
        (
            ids(&["default", "default-large", "linked"]),
            vec![skipped(
                "unlinked",
                "fixture-engine-old",
                "fixture-engine-next"
            )]
        )
    );

    let excepted = line_catalog(
        "\n    except:\n      - { modelId: \"fixture-model\", configurationId: \"local\" }",
    );
    assert_eq!(
        fitted(&excepted),
        (
            ids(&["default", "default-large"]),
            vec![
                skipped("linked", "fixture-engine-next", "fixture-engine"),
                skipped("unlinked", "fixture-engine-old", "fixture-engine"),
            ]
        )
    );
}

#[test]
fn fits_each_hardware_class_of_one_configuration_separately() {
    let catalog = two_class_catalog();
    let mut records = Vec::new();
    for (class, base, per_token) in [
        ("nvidia", BASE, PER_TOKEN),
        (NVIDIA_AMD64, AMD64_BASE, AMD64_PER_TOKEN),
    ] {
        for context in [8_192, 16_384] {
            let mut record = record(
                &format!("{class}-{context}"),
                &format!("{class}-{context}"),
                Kind::Startup,
                context,
                base + per_token * context,
            );
            inputs_mut(&mut record).hardware_class_id = class.to_owned();
            records.push(record);
        }
    }

    let nvidia = fit(&catalog, &estimate_request(), &records).expect("nvidia fit");
    let amd64 = fit(
        &catalog,
        &FitRequest {
            hardware_class_id: NVIDIA_AMD64.to_owned(),
            ..estimate_request()
        },
        &records,
    )
    .expect("amd64 fit");

    assert_eq!(
        (
            nvidia.joint.parameters,
            fitted_record_ids(&nvidia.joint.points)
        ),
        (
            BTreeMap::from([
                ("base".to_owned(), BASE),
                ("perToken".to_owned(), PER_TOKEN)
            ]),
            vec!["nvidia-16384", "nvidia-8192"],
        )
    );
    assert_eq!(
        (
            amd64.joint.parameters,
            fitted_record_ids(&amd64.joint.points)
        ),
        (
            BTreeMap::from([
                ("base".to_owned(), AMD64_BASE),
                ("perToken".to_owned(), AMD64_PER_TOKEN)
            ]),
            vec!["nvidia-amd64-16384", "nvidia-amd64-8192"],
        )
    );
}

#[test]
fn excludes_records_without_a_hardware_class() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let mut records = [8_192, 16_384]
        .into_iter()
        .enumerate()
        .map(|(index, context)| {
            record(
                &format!("r{index}"),
                &format!("d{index}"),
                Kind::Startup,
                context,
                BASE + PER_TOKEN * context,
            )
        })
        .collect::<Vec<_>>();
    let mut unclassified = record("unclassified", "u0", Kind::Startup, 32_768, 1);
    inputs_mut(&mut unclassified).hardware_class_id = String::new();
    records.push(unclassified);

    let report = fit(&catalog, &estimate_request(), &records).expect("fit");

    assert_eq!(
        (
            report.joint.parameters,
            fitted_record_ids(&report.joint.points),
            report.skipped,
            report.proposal.margin,
        ),
        (
            BTreeMap::from([
                ("base".to_owned(), BASE),
                ("perToken".to_owned(), PER_TOKEN)
            ]),
            vec!["r0", "r1"],
            Vec::new(),
            Some(0),
        )
    );
    assert!(matches!(
        fit(&catalog, &estimate_request(), &records[2..],),
        Err(FitError::NoMatchingRecords { .. })
    ));
}

#[test]
fn rejects_a_hardware_class_the_configuration_does_not_support() {
    let catalog = catalog(LINEAR_EQUATION, None);
    let request = FitRequest {
        hardware_class_id: "apple".to_owned(),
        ..estimate_request()
    };

    let error = fit(&catalog, &request, &[]).expect_err("unsupported class");

    assert!(
        format!("{:#}", anyhow::Error::new(error))
            .contains("model configuration does not support the hardware class")
    );
}

#[test]
fn inline_equation_fits_engine_parameters_against_vllm_facts() {
    let catalog = vllm_fit_catalog();
    let records = [
        (50_176, 2_000_000_000),
        (111_328, 4_000_000_000),
        (233_632, 8_000_000_000),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (tokens, kv_bytes))| {
        let mut record = record(
            &format!("r{index}"),
            &format!("d{index}"),
            Kind::Startup,
            kv_bytes,
            1,
        );
        with_vllm_figures(
            &mut record,
            VllmFigures {
                kv_cache_token_capacity: Some(tokens),
                ..VllmFigures::default()
            },
        );
        record
    })
    .collect::<Vec<_>>();
    let request = FitRequest {
        equation: FitEquation::Inline(
            "${kvBase} + ${kvPerToken} * ${vllm.kv-token-capacity}".to_owned(),
        ),
        parameters: vec!["kvBase".to_owned(), "kvPerToken".to_owned()],
        observed: "engine.total-context".parse().expect("quantity"),
        ..vllm_fit_request()
    };

    let report = fit(&catalog, &request, &records).expect("fit");

    let per_token = report.joint.parameters["kvPerToken"];
    assert!((32_700..=32_710).contains(&per_token), "{per_token}");
    for point in &report.joint.points {
        let error = point.residual.unsigned_abs() as f64 / point.observed as f64;
        assert!(error < 0.02, "{point:?}");
    }
}

#[test]
fn controlled_vllm_fit_joins_facts_only_from_its_independent_launches() {
    let catalog = vllm_fit_catalog();
    let request = FitRequest {
        equation: FitEquation::Inline("${base} + ${block} * ${maximum-batched-tokens} + ${perToken} * ${vllm.kv-token-capacity}".to_owned()),
        parameters: ["base", "block", "perToken"].map(str::to_owned).to_vec(),
        observed: "vllm.kv-cache-reserved-bytes".parse().expect("quantity"),
        ..vllm_fit_request()
    };
    let trial = |id, batched, capacity: u64, start| {
        let mut lines = controlled_trial(id, 8192, BASE);
        for line in &mut lines {
            line.key.as_mut().unwrap().engine_start = start;
        }
        let inputs = inputs_mut(&mut lines[0]);
        inputs
            .engine_parameter_values
            .push(unsigned("maximum-batched-tokens", batched));
        with_vllm_figures(
            &mut lines[0],
            VllmFigures {
                extractor_version: 1,
                kv_cache_token_capacity: Some(capacity),
                kv_cache_reserved_bytes: Some(BASE + 16 * batched + PER_TOKEN * capacity),
                ..VllmFigures::default()
            },
        );
        lines
    };
    let mut lines = trial("a", 1024, 8192, 1);
    lines.extend(trial("b", 2048, 8192, 1));
    lines.extend(trial("c", 1024, 16384, 1));
    lines.extend_from_within(0..2);
    let mut restart = trial("restart", 16384, 65536, 2);
    for line in &mut restart {
        line.key.as_mut().unwrap().deployment_id = "a".to_owned();
    }
    lines.extend(restart.clone());

    let mut missing = trial("missing", 4096, 32768, 1);
    for line in &mut missing {
        line.key.as_mut().unwrap().deployment_id = "a".to_owned();
        line.key.as_mut().unwrap().lifecycle_generation = 2;
    }
    launch_mut(&mut missing[0])
        .startup
        .as_mut()
        .unwrap()
        .engine_figures = None;
    lines.extend(missing);
    let mut failed = trial("failed", 4096, 32768, 1);
    let load = scenario_line_mut(&mut failed[1])
        .scenario
        .as_mut()
        .unwrap()
        .observed
        .as_mut()
        .unwrap();
    load.succeeded -= 1;
    load.other_errors = 1;
    lines.extend(failed);

    let report = fit(&catalog, &request, &lines).expect("three independent settings");
    assert_eq!(
        fitted_record_ids(&report.joint.points),
        ["a-scenario-1", "b-scenario-1", "c-scenario-1"]
    );
    assert_eq!(
        report.joint.parameters,
        BTreeMap::from([
            ("base".to_owned(), BASE),
            ("block".to_owned(), 16),
            ("perToken".to_owned(), PER_TOKEN)
        ])
    );
    assert!(
        report
            .joint
            .points
            .iter()
            .filter(|point| point.fitted)
            .all(|point| point.residual == 0)
    );
    // A scenario's fit point is itself a peak under load.
    assert_eq!(
        warm_growth(&report),
        [("a", Some(0)), ("b", Some(0)), ("c", Some(0))]
    );
    assert_eq!(report.warm_growth.maximum_growth_bytes, Some(0));
    for (record_id, reason) in [
        (
            "missing-scenario-1",
            "record has no vllm.kv-cache-reserved-bytes",
        ),
        (
            "failed-scenario-1",
            "scenario: not all started requests succeeded",
        ),
        (
            "restart-scenario-1",
            "later engine start of this deployment generation",
        ),
    ] {
        assert!(
            report
                .skipped
                .iter()
                .any(|line| line.record_id == record_id && line.reason == reason),
            "{:?}",
            report.skipped
        );
    }
    // These launch settings exercise only one coefficient vector, regardless of repeated starts.
    let mut repeated = trial("a", 1024, 8192, 1);
    repeated.extend(trial("same-settings", 1024, 8192, 1));
    repeated.extend(restart);
    assert!(matches!(
        fit(&catalog, &request, &repeated),
        Err(FitError::Unsolvable {
            cause: UnsolvableCause::TooFewPoints {
                points: 1,
                parameters: 3
            },
            ..
        })
    ));
}

#[test]
fn fact_equations_still_report_growth_from_peaks_without_facts() {
    let catalog = vllm_fit_catalog();
    let mut records = [(50_176, 2_000_000_000_u64), (111_328, 4_000_000_000)]
        .into_iter()
        .enumerate()
        .map(|(index, (tokens, bytes))| {
            let mut record = record(
                &format!("r{index}"),
                &format!("d{index}"),
                Kind::Startup,
                8_192,
                bytes,
            );
            with_vllm_figures(
                &mut record,
                VllmFigures {
                    kv_cache_token_capacity: Some(tokens),
                    ..VllmFigures::default()
                },
            );
            record
        })
        .collect::<Vec<_>>();
    records.push(record("peak", "d0", Kind::Peak, 8_192, 2_000_000_700));
    let request = FitRequest {
        equation: FitEquation::Inline(
            "${kvBase} + ${kvPerToken} * ${vllm.kv-token-capacity}".to_owned(),
        ),
        parameters: vec!["kvBase".to_owned(), "kvPerToken".to_owned()],
        ..vllm_fit_request()
    };

    let report = fit(&catalog, &request, &records).expect("fit");

    assert_eq!(warm_growth(&report), [("d0", Some(700)), ("d1", None)]);
    assert_eq!(
        report
            .skipped
            .iter()
            .map(|skipped| skipped.record_id.as_str())
            .collect::<Vec<_>>(),
        vec!["peak"]
    );
}

#[test]
fn rejects_parameters_absent_from_the_equation() {
    let catalog = catalog("${base}", None);
    let request = FitRequest {
        equation: FitEquation::Inline("${kvBase} + ${total-context}".to_owned()),
        parameters: vec!["kvBase".to_owned(), "unused".to_owned()],
        ..estimate_request()
    };

    let error = fit(&catalog, &request, &[]).expect_err("unused parameter");

    assert!(
        format!("{:#}", anyhow::Error::new(error))
            .contains("fit parameter \"unused\" does not appear in the equation")
    );
    assert_eq!(
        fit(
            &catalog,
            &estimate_request(),
            &[
                record("r0", "d0", Kind::Startup, 1, 5),
                record("r1", "d1", Kind::Startup, 2, 5),
            ]
        )
        .expect("estimate fits only the parameters its equation uses")
        .joint
        .parameters,
        BTreeMap::from([("base".to_owned(), 5)])
    );
}

#[test]
fn rejects_nonlinear_underdetermined_and_negative_fits() {
    let conditional = catalog("if(${total-context} > 1, ${base}, 0) + ${perToken}", None);
    assert!(
        format!(
            "{:#}",
            anyhow::Error::new(
                fit(&conditional, &estimate_request(), &[]).expect_err("conditional")
            )
        )
        .contains("under a condition or comparison")
    );

    let available_when = catalog("${base} + ${perToken}", Some("${base} > 1"));
    assert!(
        format!(
            "{:#}",
            anyhow::Error::new(
                fit(&available_when, &estimate_request(), &[]).expect_err("availableWhen")
            )
        )
        .contains("availableWhen")
    );

    let linear = catalog("${base} + ${perToken} * ${total-context}", None);
    let one_point = [record("r0", "d0", Kind::Startup, 8_192, 5)];
    assert!(matches!(
        fit(&linear, &estimate_request(), &one_point),
        Err(FitError::Unsolvable {
            cause: UnsolvableCause::TooFewPoints {
                points: 1,
                parameters: 2
            },
            solvable,
        }) if solvable == ["base"]
    ));

    let decreasing = [
        record("r0", "d0", Kind::Startup, 8_192, 10_000_000),
        record("r1", "d1", Kind::Startup, 16_384, 5_000_000),
    ];
    assert!(matches!(
        fit(&linear, &estimate_request(), &decreasing),
        Err(FitError::NegativeParameter { parameter, .. }) if parameter == "perToken"
    ));
}

#[test]
fn fits_one_constant_from_two_series_of_one_binding() {
    let catalog = catalog_with_vision_option(&vision_sizing());
    let records = vision_series_records([false, true]);

    let declared = fit(&catalog, &estimate_request(), &records).expect("one series only");
    assert_eq!(
        (declared.joint.parameters, declared.unfitted_parameters),
        (
            BTreeMap::from([
                ("base".to_owned(), BASE),
                ("perToken".to_owned(), PER_TOKEN),
            ]),
            vec!["baseVision".to_owned()],
        )
    );

    let request = FitRequest {
        series: SeriesSelection::from_values(&["all".to_owned()]).expect("all series"),
        ..estimate_request()
    };
    let report = fit(&catalog, &request, &records).expect("joint fit");

    assert_eq!(
        report.joint.parameters,
        BTreeMap::from([
            ("base".to_owned(), BASE),
            ("baseVision".to_owned(), VISION_BASE),
            ("perToken".to_owned(), PER_TOKEN),
        ])
    );
    assert_eq!(report.point_count, 4);
    assert_eq!(report.proposal.margin, Some(VISION_GROWTH));
    assert_eq!(report.series.mode, "all");
    assert_eq!(
        report.series.read,
        vec![
            SeriesRecords {
                auxiliary_artifact_ids: Vec::new(),
                record_count: 4,
            },
            SeriesRecords {
                auxiliary_artifact_ids: vec![VISION_PROJECTOR.to_owned()],
                record_count: 4,
            },
        ]
    );
    assert!(report.series.ignored.is_empty());
    assert_eq!(report.series.unmatched_record_count, 0);
}

#[test]
fn reports_the_realizable_series_a_selection_left_out() {
    let catalog = catalog_with_vision_option(&linear_sizing());
    let records = vision_series_records([false, true]);
    let request = FitRequest {
        series: SeriesSelection::from_values(&["none".to_owned()]).expect("one series"),
        ..estimate_request()
    };

    let report = fit(&catalog, &request, &records).expect("fit");

    assert_eq!(report.joint.parameters["perToken"], PER_TOKEN);
    assert_eq!(report.point_count, 2);
    assert_eq!(report.series.mode, "named");
    assert_eq!(
        report.series.ignored,
        vec![SeriesRecords {
            auxiliary_artifact_ids: vec![VISION_PROJECTOR.to_owned()],
            record_count: 4,
        }]
    );
    assert_eq!(report.series.unmatched_record_count, 0);
}

#[test]
fn refuses_a_selection_that_matches_no_record() {
    let catalog = catalog_with_vision_option(&linear_sizing());
    let records = vision_series_records([false]);
    let request = FitRequest {
        series: SeriesSelection::from_values(&[VISION_PROJECTOR.to_owned()]).expect("series"),
        ..estimate_request()
    };

    let error = fit(&catalog, &request, &records).expect_err("no matching record");

    let message = format!("{error}");
    assert!(message.contains("no telemetry record matches"), "{message}");
    assert!(message.contains("[vision-projector]"), "{message}");
}

#[test]
fn reports_a_selected_series_that_has_no_record() {
    let catalog = catalog_with_vision_option(&linear_sizing());
    let records = vision_series_records([false]);
    let request = FitRequest {
        series: SeriesSelection::from_values(&["none".to_owned(), VISION_PROJECTOR.to_owned()])
            .expect("two series"),
        ..estimate_request()
    };

    let report = fit(&catalog, &request, &records).expect("fit");

    assert_eq!(
        report.series.read,
        vec![
            SeriesRecords {
                auxiliary_artifact_ids: Vec::new(),
                record_count: 4,
            },
            SeriesRecords {
                auxiliary_artifact_ids: vec![VISION_PROJECTOR.to_owned()],
                record_count: 0,
            },
        ]
    );
}

#[test]
fn refuses_a_series_the_configuration_cannot_realize() {
    let catalog = catalog_with_vision_option(&linear_sizing());
    let request = FitRequest {
        series: SeriesSelection::from_values(&["unknown-projector".to_owned()]).expect("series"),
        ..estimate_request()
    };

    let error = fit(&catalog, &request, &[]).expect_err("unrealizable series");

    let message = format!("{error}");
    assert!(message.contains("unknown-projector"), "{message}");
    assert!(message.contains("cannot realize"), "{message}");
}

#[test]
fn parses_series_arguments() {
    assert!(matches!(
        SeriesSelection::from_values(&[]),
        Ok(SeriesSelection::Declared)
    ));
    assert!(matches!(
        SeriesSelection::from_values(&[SERIES_NONE.to_owned()]),
        Ok(SeriesSelection::Named(named)) if named == BTreeSet::from([BTreeSet::new()])
    ));
    assert!(matches!(
        SeriesSelection::from_values(&[SERIES_ALL.to_owned()]),
        Ok(SeriesSelection::AllRealizable)
    ));
    assert!(matches!(
        SeriesSelection::from_values(&[format!("{VISION_PROJECTOR},mtp-draft")]),
        Ok(SeriesSelection::Named(named)) if named == BTreeSet::from([BTreeSet::from([
            VISION_PROJECTOR.to_owned(),
            "mtp-draft".to_owned(),
        ])])
    ));
    assert!(matches!(
        SeriesSelection::from_values(&[SERIES_ALL.to_owned(), SERIES_NONE.to_owned()]),
        Err(FitError::AllWithNamedSeries)
    ));
    assert!(matches!(
        SeriesSelection::from_values(&[String::new()]),
        Err(FitError::InvalidSeries(value)) if value.is_empty()
    ));
    assert!(matches!(
        SeriesSelection::from_values(&[format!("{VISION_PROJECTOR},")]),
        Err(FitError::InvalidSeries(value)) if value == format!("{VISION_PROJECTOR},")
    ));
}

fn vllm_fit_request() -> FitRequest {
    FitRequest {
        model_id: "fixture-vllm-model".to_owned(),
        configuration_id: "vllm".to_owned(),
        binding_id: "snapshot".to_owned(),
        ..estimate_request()
    }
}

fn vllm_fit_catalog() -> Catalog {
    crate::model::engine::test_support::catalog_with_files(&[
        (
            "engines/vllm.yaml",
            r#"
engineReleaseId: "fixture-vllm"
engineKind: "ENGINE_KIND_VLLM"
version: "1"
releasedOn: "2026-11-01"
parameterSchema:
  engineSizedParameterIds: ["kv-cache-memory-bytes"]
  contextBehavior:
    shared: { aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_KEEPS_PREFIXES", whenFull: "CONTEXT_POOL_FULL_REQUESTS_RECOMPUTE" }
  parameters:
    - { parameterId: "total-context", displayName: "Total context", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "512", maximum: "16777216", unit: "tokens" } }
    - { parameterId: "context-per-request", displayName: "Context per request", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "512", maximum: "1048576", unit: "tokens", defaultValue: "8192" } }
    - { parameterId: "parallel-requests", displayName: "Parallel requests", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "1", maximum: "1024", unit: "requests", defaultValue: "1" } }
    - { parameterId: "maximum-batched-tokens", displayName: "Batched tokens", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "1", maximum: "1048576", unit: "tokens" } }
    - { parameterId: "maximum-cudagraph-capture-size", displayName: "Capture size", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "1", maximum: "1024", unit: "sequences" } }
    - { parameterId: "kv-cache-memory-bytes", displayName: "KV cache memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "1", maximum: "1099511627776", unit: "bytes" } }
artifacts:
  - artifactId: "linux-amd64"
    oci:
      repository: { registry: { host: "registry.dotcore.test" }, name: "vllm" }
      digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - { platform: { operatingSystem: "linux", architecture: "amd64" }, accelerators: ["nvidia"], minimumNvidiaDriverMajorVersion: 580 }
"#,
        ),
        (
            "models/vllm.yaml",
            r#"
modelId: "fixture-vllm-model"
displayName: "Fixture vLLM model"
version: "1"
maximumContextTokens: 262144
artifacts:
  - artifactId: "snapshot"
    source:
      repository: "dotcore/fixture-vllm"
      revision: "0123456789abcdef0123456789abcdef01234567"
      snapshot:
        files:
          - { path: "config.json", provenanceDigest: "1111111111111111111111111111111111111111111111111111111111111111" }
          - { path: "model.safetensors", provenanceDigest: "2222222222222222222222222222222222222222222222222222222222222222" }
configurations:
  - configurationId: "vllm"
    engineLineId: "fixture-vllm"
    artifactBindings: [{ bindingId: "snapshot", modelArtifactId: "snapshot" }]
    sizing:
      derivedParameters: { kv-cache-memory-bytes: "32768 * ${total-context}" }
      estimates:
        acceleratorMemory: { unit: "bytes", equation: "1000000 + ${kv-cache-memory-bytes}" }
    hardwareSupport:
      - hardwareClassId: "nvidia"
        evidence: { level: FITTED, engineReleaseId: "fixture-vllm", date: 2026-11-01 }
        bindingSizing: [{ bindingId: "snapshot" }]
    engineConfiguration:
      engineKind: "ENGINE_KIND_VLLM"
      vllm:
        fixedSettings:
          kvCacheDataType: "VLLM_KV_CACHE_DATA_TYPE_FP8"
          kvCacheMemoryBytesParameterId: "kv-cache-memory-bytes"
          maximumBatchedTokensParameterId: "maximum-batched-tokens"
          maximumCudaGraphCaptureSizeParameterId: "maximum-cudagraph-capture-size"
          kvOffloadingBackend: "VLLM_KV_OFFLOADING_BACKEND_NATIVE"
          containerPort: 15000
          readinessPolicy: { mode: "VLLM_READINESS_MODE_MODELS" }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ["INFERENCE_REQUEST_KIND_CHAT"]
    inputCapabilities: { supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }
profiles:
  - profileId: "text"
    displayName: "Text"
    configurationIds: ["vllm"]
    defaultModelArtifactBindingId: "snapshot"
    engineParameterDefaults:
      values:
        - { parameterId: "maximum-batched-tokens", unsignedInteger: "4096" }
        - { parameterId: "maximum-cudagraph-capture-size", unsignedInteger: "32" }
"#,
        ),
    ])
}

/// The linear fixture with a host estimate of `host_base` bytes beside its accelerator estimate.
fn unified_catalog(host_base: u64) -> Catalog {
    unified_catalog_with_allowance(host_base, 0)
}

fn unified_catalog_with_allowance(host_base: u64, allowance: u64) -> Catalog {
    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    write_sizing_engine(&root);
    write_sizing_model_with(
        &root,
        r#"    sizing:
      bindingParameters: ["base", "perToken", "hostBase", "marginBytes"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${base} + ${perToken} * ${total-context}"
          allowance: "${marginBytes}"
        hostMemory:
          unit: bytes
          equation: "${hostBase}"
"#,
        &format!(
            r#"        evidence: {{ level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }}
        bindingSizing:
          - bindingId: "sized"
            parameters: {{ base: {BASE}, perToken: {PER_TOKEN}, hostBase: {host_base}, marginBytes: {allowance} }}
          - bindingId: "second"
            parameters: {{ base: 1, perToken: 1, hostBase: 1, marginBytes: 0 }}
"#
        ),
        &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
    );
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("unified fixture catalog");
    std::fs::remove_dir_all(root).expect("remove fixture catalog");
    catalog
}

fn catalog(equation: &str, available_when: Option<&str>) -> Catalog {
    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    write_sizing_engine(&root);
    let available_when = available_when
        .map(|predicate| format!("\n          availableWhen: \"{predicate}\""))
        .unwrap_or_default();
    write_sizing_model_with(
        &root,
        &format!(
            r#"    sizing:
      bindingParameters: ["base", "perToken"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "{equation}"{available_when}
"#
        ),
        FITTED_SIZING,
        &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
    );
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("fit fixture catalog");
    std::fs::remove_dir_all(root).expect("remove fixture catalog");
    catalog
}

/// The linear fixture on an engine line whose candidate `fixture-engine-next` holds memory the same
/// way as the default `fixture-engine`, the same-sizing entry ending with `except`, and which
/// retires `fixture-engine-old`.
fn line_catalog(except: &str) -> Catalog {
    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    write_sizing_engine(&root);
    let release = std::fs::read_to_string(root.join("engines/fixture.yaml")).expect("release");
    std::fs::write(
        root.join("engines/next.yaml"),
        release.replace("\"fixture-engine\"", "\"fixture-engine-next\""),
    )
    .expect("candidate release");
    std::fs::write(
        root.join("engine-lines/fixture-engine.yaml"),
        format!(
            r#"engineLineId: "fixture-engine"
default: "fixture-engine"
candidate: "fixture-engine-next"
retired: ["fixture-engine-old"]
sameSizing:
  - release: "fixture-engine-next"
    as: "fixture-engine"
    date: 2026-11-26{except}
"#
        ),
    )
    .expect("engine line");
    write_sizing_model_with(
        &root,
        &format!(
            r#"    sizing:
      bindingParameters: ["base", "perToken"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "{LINEAR_EQUATION}"
"#
        ),
        FITTED_SIZING,
        &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
    );
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("engine line fixture catalog");
    std::fs::remove_dir_all(root).expect("remove fixture catalog");
    catalog
}

/// Linear fixture whose configuration supports `nvidia` and the nested `nvidia-amd64` class.
fn two_class_catalog() -> Catalog {
    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    write_sizing_engine(&root);
    std::fs::write(
            root.join(format!("hardware-classes/{NVIDIA_AMD64}.yaml")),
            format!(
                "hardwareClassId: \"{NVIDIA_AMD64}\"\ndisplayName: \"NVIDIA amd64\"\nselector:\n  platform: {{ operatingSystem: \"linux\", architecture: \"amd64\" }}\n  accelerators: [\"nvidia\"]\n"
            ),
        )
        .expect("nested hardware class");
    write_sizing_model_with(
        &root,
        &format!(
            r#"    sizing:
      bindingParameters: ["base", "perToken"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "{LINEAR_EQUATION}"
"#
        ),
        &format!(
            r#"        evidence: {{ level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }}
        bindingSizing:
          - bindingId: "sized"
            parameters: {{ base: 1, perToken: 1 }}
          - bindingId: "second"
            parameters: {{ base: 1, perToken: 1 }}
      - hardwareClassId: "{NVIDIA_AMD64}"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "sized"
            parameters: {{ base: 1, perToken: 1 }}
          - bindingId: "second"
            parameters: {{ base: 1, perToken: 1 }}
"#
        ),
        &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
    );
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("two-class fixture catalog");
    std::fs::remove_dir_all(root).expect("remove fixture catalog");
    catalog
}

fn checked_record_ids(points: &[CheckPointReport]) -> Vec<&str> {
    points
        .iter()
        .map(|point| point.record_id.as_str())
        .collect()
}

/// Each fitted launch's deployment and growth.
fn warm_growth(report: &FitReport) -> Vec<(&str, Option<u64>)> {
    report
        .warm_growth
        .realizations
        .iter()
        .map(|launch| (launch.owner_id.as_str(), launch.growth_bytes))
        .collect()
}

fn fitted_record_ids(points: &[FitPointReport]) -> Vec<&str> {
    let mut ids = points
        .iter()
        .filter(|point| point.fitted)
        .map(|point| point.record_id.as_str())
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

fn estimate_request() -> FitRequest {
    FitRequest {
        model_id: "fixture-model".to_owned(),
        configuration_id: "local".to_owned(),
        hardware_class_id: "nvidia".to_owned(),
        binding_id: "sized".to_owned(),
        equation: FitEquation::Estimate("acceleratorMemory".to_owned()),
        parameters: Vec::new(),
        observed: ObservedQuantity::AttributedBytes,
        series: SeriesSelection::Declared,
        include_custom_argument_records: false,
        include_simulated_records: false,
    }
}

/// What a test record line observed: a deployment's engine start at ready, an hour's peak of an
/// engine start recorded before it, or a development measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Startup,
    Peak,
    Measurement,
}

/// A record line of the realization `owner_id` at one total context and one attributed reading:
/// a launch line for a startup or measurement, a memory line for a peak.
fn record(
    record_id: &str,
    owner_id: &str,
    kind: Kind,
    context_size: u64,
    attributed_bytes: u64,
) -> RecordLine {
    let reading = MemoryReading {
        gpus: vec![GpuReading {
            bytes: attributed_bytes,
            ..GpuReading::default()
        }],
        ..MemoryReading::default()
    };
    let line = match kind {
        Kind::Peak => Line::Memory(MemoryLine {
            peak: Some(MemoryPeak {
                highest: Some(reading),
                ..MemoryPeak::default()
            }),
            ..MemoryLine::default()
        }),
        Kind::Startup => Line::Launch(LaunchLine {
            startup: Some(Startup {
                outcome: StartupOutcome::Ready.into(),
                ready: Some(reading),
                engine_figures: Some(EngineFigures::LlamaCpp(LlamaCppFigures {
                    extractor_version: 1,
                    layers_on_gpu: Some(43),
                    layer_count: Some(43),
                })),
                ..Startup::default()
            }),
            ..launch_template(LaunchSource::Deployment, context_size)
        }),
        Kind::Measurement => Line::Launch(LaunchLine {
            development: Some(DevelopmentRun {
                observation: DevelopmentObservation::PeakUnderLoad.into(),
                peak: Some(MemoryPeak {
                    highest: Some(reading),
                    ..MemoryPeak::default()
                }),
                load: None,
                controlled: None,
            }),
            ..launch_template(LaunchSource::Development, context_size)
        }),
    };
    RecordLine {
        record_id: record_id.to_owned(),
        key: Some(LaunchKey {
            deployment_id: owner_id.to_owned(),
            lifecycle_generation: 1,
            engine_start: 1,
        }),
        line: Some(line),
    }
}

#[test]
fn planned_assessment_keeps_missing_launches_and_separates_checks_from_fit() {
    use record::{
        CheckOutcome, MeasurementOutcome, QualificationCase, QualificationSuite,
        QualificationVerdict,
    };
    let catalog = unified_catalog(HOST_BASE);
    let mut lines = controlled_trial("first", 8192, BASE + PER_TOKEN * 8192);
    let launch = launch_mut(&mut lines[0]);
    let input = launch.inputs.as_mut().unwrap();
    input.model_artifact_binding_id = Some("sized".into());
    input.profile_id = "test".into();
    let id = "a".repeat(32);
    let plan = |id: String| assessment::Attempt {
        attempt_id: id,
        suite: QualificationSuite::ChatV1,
        model_id: input.model_id.clone(),
        profile_id: "test".into(),
        cases: vec![QualificationCase::Answer],
    };
    let expected = [plan(id.clone()), plan("b".repeat(32))];
    let run = launch
        .development
        .as_mut()
        .unwrap()
        .controlled
        .as_mut()
        .unwrap();
    run.attempt_id = Some(id);
    run.set_suite(QualificationSuite::ChatV1);
    run.set_session_outcome(MeasurementOutcome::Finished);
    run.cleanup_confirmed = Some(true);
    let scenario = scenario_line_mut(&mut lines[1]).scenario.as_mut().unwrap();
    let load = scenario.observed.as_mut().unwrap();
    load.started = 1;
    load.succeeded = 1;
    load.prompt_tokens = 4100;
    scenario.verdict = Some(QualificationVerdict {
        case: QualificationCase::Answer.into(),
        answer_match: CheckOutcome::Pass.into(),
        ..Default::default()
    });
    let report = assessment::assess(&catalog, &expected, &lines).unwrap();
    assert_eq!(report[0]["status"], "passed");
    assert_eq!(report[1]["status"], "missing_launch");
    let legacy = &report[0]["startup_diagnosis"];
    assert_eq!(legacy["diagnostics_recorded"], false);
    assert!(legacy["longest_unexplained"].is_null());
    assert!(legacy["readers"].is_null());
    assert_eq!(legacy["safety"], "not_assessed");
    assert_eq!(
        legacy["observed_lower_bounds"],
        report[0]["startup"]["startPeak"]["highest"]
    );

    // Both launch paths supply millisecond offsets from the recorder's monotonic clock.
    let mut trace = crate::hardware::StartupTrace::default();
    for (kind, start, end) in [
        (record::StartupStageKind::ReadinessProbe, 0, 30),
        (record::StartupStageKind::ContextVerification, 70, 100),
    ] {
        trace.stage(record::StartupStage {
            kind: kind.into(),
            status: record::StartupObservationStatus::Observed.into(),
            source: record::StartupTimingSource::RecorderMonotonic.into(),
            span: Some(record::LaunchTimeSpan {
                start_since_launch_ms: Some(start),
                end_since_launch_ms: Some(end),
            }),
            ..Default::default()
        });
    }
    let mut timed = lines.clone();
    let startup = launch_mut(&mut timed[0]).startup.as_mut().unwrap();
    startup.evidence = Some(record::StartupEvidence {
        diagnostics: Some(trace.finish(std::time::Duration::from_millis(startup.duration_ms))),
        ..Default::default()
    });
    let timed_report = assessment::assess(&catalog, &expected, &timed).unwrap();
    let stages = &timed_report[0]["startup"]["evidence"]["diagnostics"]["stages"];
    assert_eq!(stages[0]["timingUncertaintyMs"], "1");
    assert_eq!(stages[1]["timingUncertaintyMs"], "1");
    assert_eq!(
        timed_report[0]["startup_diagnosis"]["longest_unexplained"],
        serde_json::json!({"start_ms":29,"end_ms":71,"duration_ms":42})
    );
    assert_eq!(timed_report[0]["sizing"], report[0]["sizing"]);
    assert_eq!(timed_report[0]["status"], "passed");

    let mut stopped = lines.clone();
    let startup = launch_mut(&mut stopped[0]).startup.as_mut().unwrap();
    startup.set_outcome(StartupOutcome::Stopped);
    startup.start_peak = None;
    startup.evidence = Some(record::StartupEvidence {
        diagnostics: Some(record::StartupDiagnostics {
            stages: vec![record::StartupStage {
                kind: record::StartupStageKind::MainLoad.into(),
                status: record::StartupObservationStatus::Interrupted.into(),
                source: record::StartupTimingSource::RecorderMonotonic.into(),
                timing_uncertainty_ms: Some(0),
                span: Some(record::LaunchTimeSpan {
                    start_since_launch_ms: Some(5),
                    end_since_launch_ms: Some(100),
                }),
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Default::default()
    });
    let interrupted = assessment::assess(&catalog, &expected, &stopped).unwrap();
    assert_eq!(interrupted[0]["status"], "incomplete");
    let diagnosis = &interrupted[0]["startup_diagnosis"];
    assert!(diagnosis["observed_lower_bounds"].is_null());
    assert_eq!(diagnosis["longest_unexplained"]["duration_ms"], 100);

    // Each memory method must reach the same placement gate.
    let mut process_tree = lines.clone();
    let launch = launch_mut(&mut process_tree[0]);
    launch.machine.as_mut().unwrap().gpus[0].set_memory_architecture(MemoryArchitecture::Unified);
    let method = launch.memory_method.as_mut().unwrap();
    method.set_gpu_scope(record::AttributedScope::ProcessTree);
    method.set_host(record::HostMemoryMethod::NotApplicable);

    let mut unified = process_tree.clone();
    let (first, scenarios) = unified.split_first_mut().unwrap();
    let launch = launch_mut(first);
    let method = launch.memory_method.as_mut().unwrap();
    method.set_gpu_scope(record::AttributedScope::Accelerator);
    method.set_host(record::HostMemoryMethod::CgroupChargedLessPageCache);
    let startup = launch.startup.as_mut().unwrap();
    let peak = startup.start_peak.as_mut().unwrap();
    for reading in [
        startup.ready.as_mut().unwrap(),
        peak.highest.as_mut().unwrap(),
        reading_mut(&mut scenarios[0]),
    ] {
        reading.host_bytes = Some(HOST_BASE);
        reading.total_bytes = Some(reading.gpus[0].bytes + HOST_BASE);
    }

    for mut trial in [lines.clone(), unified, process_tree] {
        let report = assessment::assess(&catalog, &expected, &trial).unwrap();
        assert_eq!(report[0]["sizing"]["points"], 1, "{}", report[0]["sizing"]);

        let launch = launch_mut(&mut trial[0]);
        launch.startup.as_mut().unwrap().engine_figures = None;
        let report = assessment::assess(&catalog, &expected, &trial).unwrap();
        assert_eq!(report[0]["status"], "passed");
        assert_eq!(report[0]["sizing"]["points"], 0);
        let skipped = report[0]["sizing"]["skipped"].as_array().unwrap();
        assert!(skipped.iter().any(|skip| {
            skip["record_id"] == "first-scenario-1"
                && skip["reason"] == "llama.cpp start has no verified full GPU layer placement"
        }));
    }

    // An excluded Apple launch still has a behavioral verdict and sourced context.
    let mut apple = lines.clone();
    let launch = launch_mut(&mut apple[0]);
    launch.inputs.as_mut().unwrap().hardware_class_id = "apple".into();
    let machine = launch.machine.as_mut().unwrap();
    machine.os = "darwin".into();
    machine.architecture = "arm64".into();
    let startup = launch.startup.as_mut().unwrap();
    startup.started_context = Some(StartedContext {
        total_context_tokens: Some(131072),
        context_tokens_per_request: Some(32768),
        total_source: record::ContextValueSource::Derived.into(),
        per_request_source: record::ContextValueSource::EngineReported.into(),
    });
    startup.start_peak.as_mut().unwrap().highest = Some(MemoryReading {
        total_bytes: Some(12 << 30),
        ..Default::default()
    });
    let apple_report = assessment::assess(&catalog, &expected, &apple).unwrap();
    let result = &apple_report[0];
    assert_eq!(result["status"], "passed");
    assert_eq!(result["sizing"]["points"], 0);
    assert_eq!(
        result["startup"]["startedContext"],
        serde_json::json!({
            "totalContextTokens":"131072", "contextTokensPerRequest":"32768",
            "totalSource":"CONTEXT_VALUE_SOURCE_DERIVED", "perRequestSource":"CONTEXT_VALUE_SOURCE_ENGINE_REPORTED"
        })
    );
    assert_eq!(
        result["startup"]["startPeak"]["highest"],
        serde_json::json!({"totalBytes":"12884901888"})
    );
    scenario_line_mut(&mut apple[1])
        .scenario
        .as_mut()
        .unwrap()
        .verdict
        .as_mut()
        .unwrap()
        .set_answer_match(CheckOutcome::Fail);
    assert_eq!(
        assessment::assess(&catalog, &expected, &apple).unwrap()[0]["status"],
        "failed"
    );
    lines.pop();
    assert_eq!(
        assessment::assess(&catalog, &expected, &lines).unwrap()[0]["status"],
        "incomplete"
    );
    lines.push(lines[0].clone());
    assert_eq!(
        assessment::assess(&catalog, &expected, &lines).unwrap()[0]["status"],
        "ambiguous_launch"
    );
}
fn controlled_records(context: u64, bytes: u64) -> Vec<RecordLine> {
    use record::{
        AttributedScope, ControlledDevelopmentRun, DevelopmentLoad, DevelopmentScenario,
        MeasurementOutcome, MemoryMethod, RequestLoad,
    };

    let mut launch = by_context(record(
        "controlled",
        "controlled-owner",
        Kind::Startup,
        context,
        bytes - 20,
    ));
    let launch_id = launch_mut(&mut launch);
    launch_id
        .eligibility
        .as_mut()
        .unwrap()
        .set_source(LaunchSource::Development);
    launch_id.memory_method = Some(MemoryMethod {
        gpu_scope: AttributedScope::Accelerator.into(),
        ..MemoryMethod::default()
    });
    launch_id.development = Some(DevelopmentRun {
        controlled: Some(ControlledDevelopmentRun {
            outcome: MeasurementOutcome::Finished.into(),
            end_since_launch_ms: Some(700),
            ..ControlledDevelopmentRun::default()
        }),
        ..DevelopmentRun::default()
    });
    let startup = launch_id.startup.as_mut().unwrap();
    startup.duration_ms = 100;
    startup.start_peak = Some(MemoryPeak {
        highest: Some(controlled_memory(bytes + 40)),
        interval_ms: 100,
        reading_count: 1,
        coverage: Some(controlled_coverage(0, 100)),
        ..MemoryPeak::default()
    });

    let scenario = |number: u32, start, largest_context_tokens, most_at_once, memory| {
        let mut line = record(
            &format!("scenario-{number}"),
            "controlled-owner",
            Kind::Peak,
            0,
            memory,
        );
        let peak = scenario_line_mut(&mut line).peak.as_mut().unwrap();
        peak.reading_count = 2;
        peak.interval_ms = 100;
        peak.coverage = Some(controlled_coverage(start, start + 200));
        peak.highest_total_offset_ms = start.next_multiple_of(100) - start;
        scenario_line_mut(&mut line).scenario = Some(DevelopmentScenario {
            number,
            requested: Some(DevelopmentLoad {
                context_tokens: 4096,
                parallel_requests: 1,
            }),
            observed: Some(RequestLoad {
                started: 2,
                succeeded: 2,
                largest_context_tokens,
                most_at_once,
                ..RequestLoad::default()
            }),
            outcome: MeasurementOutcome::Finished.into(),
            ..DevelopmentScenario::default()
        });
        line
    };
    vec![
        launch,
        scenario(1, 150, 4100, 1, bytes),
        scenario(2, 400, 4200, 1, bytes + 100),
    ]
}

fn controlled_trial(id: &str, context: u64, bytes: u64) -> Vec<RecordLine> {
    let mut lines = controlled_records(context, bytes);
    lines.truncate(2);
    for line in &mut lines {
        line.record_id = format!("{id}-{}", line.record_id);
        line.key.as_mut().unwrap().deployment_id = id.to_owned();
    }
    lines
}

fn controlled_memory(bytes: u64) -> MemoryReading {
    MemoryReading {
        gpus: vec![GpuReading {
            bytes,
            ..GpuReading::default()
        }],
        ..MemoryReading::default()
    }
}

fn controlled_coverage(start: u64, end: u64) -> record::SamplingCoverage {
    record::SamplingCoverage {
        start_since_launch_ms: start,
        end_since_launch_ms: end,
        first_sample_since_launch_ms: Some(start.next_multiple_of(100)),
        last_sample_since_launch_ms: Some((end - 1) / 100 * 100),
        longest_gap_ms: Some(100),
        complete: true,
        ..record::SamplingCoverage::default()
    }
}

fn scenario_line_mut(record: &mut RecordLine) -> &mut MemoryLine {
    match record.line.as_mut() {
        Some(Line::Memory(memory)) => memory,
        other => panic!("expected a memory line, got {other:?}"),
    }
}

/// The fixture launch's line at the given total context, without its readings.
fn launch_template(source: LaunchSource, context_size: u64) -> LaunchLine {
    LaunchLine {
        build: Some(record::Build {
            node_revision: "fixture-build".to_owned(),
            catalog_revision: "fixture-catalog".to_owned(),
            development_build: true,
        }),
        eligibility: Some(Eligibility {
            source: source.into(),
            ..Eligibility::default()
        }),
        inputs: Some(LaunchInputs {
            model_id: "fixture-model".to_owned(),
            configuration_id: "local".to_owned(),
            hardware_class_id: "nvidia".to_owned(),
            model_artifact_id: "sized-weights".to_owned(),
            engine_release_id: "fixture-engine".to_owned(),
            engine_artifact_id: "linux-amd64".to_owned(),
            engine_cache: record::EngineCacheState::None.into(),
            engine_parameter_values: vec![unsigned(TOTAL_CONTEXT_PARAMETER_ID, context_size)],
            ..LaunchInputs::default()
        }),
        machine: Some(Machine {
            node_id: "gpu1".to_owned(),
            gpus: vec![Gpu {
                model: "NVIDIA GeForce RTX 5090".to_owned(),
                memory_architecture: MemoryArchitecture::Dedicated.into(),
                ..Gpu::default()
            }],
            ..Machine::default()
        }),
        ..LaunchLine::default()
    }
}

/// A recorded unsigned integer engine value.
fn unsigned(parameter_id: &str, value: u64) -> record::ParameterValue {
    record::ParameterValue {
        parameter_id: parameter_id.to_owned(),
        value: Some(record::parameter_value::Value::UnsignedInteger(value)),
    }
}

/// One recorded option value.
fn option(
    option_id: &str,
    parameter_id: &str,
    value: record::parameter_value::Value,
) -> OptionValues {
    OptionValues {
        option_id: option_id.to_owned(),
        values: vec![record::ParameterValue {
            parameter_id: parameter_id.to_owned(),
            value: Some(value),
        }],
    }
}

/// The line's launch, which a test changes.
fn launch_mut(record: &mut RecordLine) -> &mut LaunchLine {
    match record.line.as_mut() {
        Some(Line::Launch(launch)) => launch,
        other => panic!("expected a launch line, got {other:?}"),
    }
}

/// The launch's inputs, which a test changes.
fn inputs_mut(record: &mut RecordLine) -> &mut LaunchInputs {
    launch_mut(record).inputs.get_or_insert_default()
}

/// The line's reading, which a test changes.
fn reading_mut(record: &mut RecordLine) -> &mut MemoryReading {
    let reading = match record.line.as_mut() {
        Some(Line::Launch(launch)) => match launch.development.as_mut() {
            Some(run) => run.peak.as_mut().and_then(|peak| peak.highest.as_mut()),
            None => launch
                .startup
                .as_mut()
                .and_then(|startup| startup.ready.as_mut()),
        },
        Some(Line::Memory(memory)) => memory.peak.as_mut().and_then(|peak| peak.highest.as_mut()),
        _ => None,
    };
    reading.expect("line with a reading")
}

/// The launch with the vLLM figures its engine reported while starting.
fn with_vllm_figures(record: &mut RecordLine, figures: VllmFigures) {
    let inputs = inputs_mut(record);
    inputs.model_id = "fixture-vllm-model".to_owned();
    inputs.configuration_id = "vllm".to_owned();
    inputs.model_artifact_id = "snapshot".to_owned();
    inputs.engine_release_id = "fixture-vllm".to_owned();
    inputs.engine_cache = record::EngineCacheState::Cold.into();
    launch_mut(record)
        .startup
        .get_or_insert_default()
        .engine_figures = Some(EngineFigures::Vllm(figures));
}

/// The line's launch in another realization's generation.
fn in_generation(mut record: RecordLine, owner_id: &str, generation: u64) -> RecordLine {
    record.key = Some(LaunchKey {
        deployment_id: owner_id.to_owned(),
        lifecycle_generation: generation,
        engine_start: 1,
    });
    record
}

/// A fixture launch line whose inputs a recorded line takes.
fn record_template() -> RecordLine {
    record("template", "d0", Kind::Measurement, 0, 0)
}

/// The template's inputs with the given total context value.
fn record_inputs_of(mut template: RecordLine, total: record::ParameterValue) -> LaunchInputs {
    let mut inputs = inputs_mut(&mut template).clone();
    inputs.engine_parameter_values = vec![total];
    inputs
}

/// The launch on a unified device with the given total memory use readings.
fn on_unified(
    mut record: RecordLine,
    total_memory_use: Option<u64>,
    host_used_increase: Option<u64>,
) -> RecordLine {
    for gpu in &mut launch_mut(&mut record).machine.get_or_insert_default().gpus {
        gpu.memory_architecture = MemoryArchitecture::Unified.into();
    }
    let reading = reading_mut(&mut record);
    reading.total_bytes = total_memory_use;
    reading.host_used_increase_bytes = host_used_increase;
    record
}

/// The launch as a simulated realization.
fn simulated(mut record: RecordLine) -> RecordLine {
    launch_mut(&mut record)
        .eligibility
        .get_or_insert_default()
        .simulated = true;
    record
}

/// The launch with its highest attributed reading while its engine started.
fn with_start_peak(mut record: RecordLine, attributed_bytes: u64) -> RecordLine {
    launch_mut(&mut record)
        .startup
        .get_or_insert_default()
        .start_peak = Some(MemoryPeak {
        highest: Some(MemoryReading {
            gpus: vec![GpuReading {
                bytes: attributed_bytes,
                ..GpuReading::default()
            }],
            ..MemoryReading::default()
        }),
        ..MemoryPeak::default()
    });
    record
}

/// The launch as a by-context launch that names its mode.
fn by_context(mut record: RecordLine) -> RecordLine {
    inputs_mut(&mut record).memory_mode = MemoryMode::ByContext.into();
    record
}

/// The launch as a full GPU launch whose engine started with `started_total` tokens of total
/// context, or reported none.
fn full_gpu(mut record: RecordLine, started_total: Option<u64>) -> RecordLine {
    inputs_mut(&mut record).memory_mode = MemoryMode::FullGpu.into();
    launch_mut(&mut record)
        .startup
        .get_or_insert_default()
        .started_context = Some(StartedContext {
        total_context_tokens: started_total,
        context_tokens_per_request: started_total,
        ..StartedContext::default()
    });
    record
}

/// The linear fixture's model with a configuration the catalog does not size.
fn unsized_catalog() -> Catalog {
    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    write_sizing_engine(&root);
    write_sizing_model(&root, "");
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("unsized fixture catalog");
    std::fs::remove_dir_all(root).expect("remove fixture catalog");
    catalog
}

/// A Strata model whose one configuration runs the Inkling engine, unsized, on the `nvidia` class.
const INKLING_MODEL: &str = r#"
modelId: "fixture-strata-model"
displayName: "Fixture Strata model"
version: "1"
maximumContextTokens: 262144
artifacts:
  - artifactId: "fixture-inkling-pack"
    weightQuantization: "SQ-10"
    source:
      repository: "dotcore/fixture-strata"
      revision: "0123456789abcdef0123456789abcdef01234567"
      snapshot:
        files:
          - { path: "SQ-10.strata", provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82" }
auxiliaryArtifacts:
  - auxiliaryArtifactId: "fixture-tokenizer"
    source:
      repository: "dotcore/fixture-strata"
      revision: "0123456789abcdef0123456789abcdef01234567"
      snapshot:
        files:
          - { path: "chat_template.jinja", provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82" }
          - { path: "tokenizer.json", provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82" }
configurations:
  - configurationId: "strata-inkling"
    excludedEngineParameterIds: ["expert-vram-mib", "expert-host-memory-mib"]
    engineLineId: "fixture-strata"
    artifactBindings:
      - bindingId: "fixture-inkling-pack"
        modelArtifactId: "fixture-inkling-pack"
        auxiliaryArtifactIds: ["fixture-tokenizer"]
    hardwareSupport:
      - hardwareClassId: "nvidia"
    engineConfiguration:
      engineKind: "ENGINE_KIND_STRATA"
      strata:
        fixedSettings:
          inklingEngine: { tokenizerAuxiliaryArtifactId: "fixture-tokenizer" }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
profiles:
  - profileId: "strata-inkling"
    displayName: "Inkling"
    description: "Runs the fixture through the Inkling engine."
    configurationIds: ["strata-inkling"]
    defaultModelArtifactBindingId: "fixture-inkling-pack"
    engineParameterDefaults: {}
"#;

fn catalog_with_vision_option(sizing: &str) -> Catalog {
    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    write_sizing_engine(&root);
    std::fs::write(
            root.join("models/fixture.yaml"),
            format!(
                r#"modelId: "fixture-model"
displayName: "Fixture model"
version: "fixture"
maximumContextTokens: 262144
options:
  - optionId: "vision"
    displayName: "Vision"
    description: "Fixture option."
    visibility: "PARAMETER_VISIBILITY_ADVANCED"
    vision: {{}}
    summary: "Summary."
artifacts:
  - artifactId: "sized-weights"
    weightQuantization: "SIZED"
    source:
      repository: "fixture/model"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "sized.gguf"
        provenanceDigest: "2222222222222222222222222222222222222222222222222222222222222222"
auxiliaryArtifacts:
  - auxiliaryArtifactId: "{VISION_PROJECTOR}"
    source:
      repository: "fixture/model"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "mmproj.gguf"
        provenanceDigest: "3333333333333333333333333333333333333333333333333333333333333333"
configurations:
  - configurationId: "local"
    engineLineId: "fixture-engine"
    artifactBindings:
      - bindingId: "sized"
        modelArtifactId: "sized-weights"
{sizing}    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp:
        fixedSettings:
          gpuLayers: 1
          flashAttention: true
        optionRealizations:
          - optionId: "vision"
            vision:
              enabledParameterId: "enabled"
              auxiliaryArtifactId: "{VISION_PROJECTOR}"
              imageInputCapacity:
                maximumImageCount: 1
                supportedMediaTypes: ["LLAMA_CPP_IMAGE_MEDIA_TYPE_JPEG", "LLAMA_CPP_IMAGE_MEDIA_TYPE_PNG"]
                maximumEncodedBytes: "20971520"
                maximumDecodedBytes: "67108864"
                maximumWidth: 8192
                maximumHeight: 8192
                maximumPixels: "16000000"
                fixedVisualTokens: 256
                fixedDetail: "LLAMA_CPP_IMAGE_DETAIL_AUTO"
    executionCapabilities:
      supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"]
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
    options:
      - optionId: "vision"
        parameters:
          - parameterId: "enabled"
            displayName: "Enabled"
            boolean: {{}}
        defaultValues:
          optionId: "vision"
          values:
            - parameterId: "enabled"
              boolean: false
profiles:
  - profileId: "balanced"
    configurationIds: ["local"]
    defaultModelArtifactBindingId: "sized"
    engineParameterDefaults:
      values:
{SIZING_ENGINE_CACHE_DEFAULT}    optionDefaults:
      - optionId: "vision"
        values:
          - parameterId: "enabled"
            boolean: false
"#
            ),
        )
        .expect("vision fixture model");
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("vision fixture catalog");
    std::fs::remove_dir_all(root).expect("remove fixture catalog");
    catalog
}

/// Fixture whose configuration declares a KV cache precision option, f16 by default, sized by
/// one slope per precision behind indicator terms, with a margin allowance.
fn catalog_with_kv_cache_option() -> Catalog {
    kv_cache_catalog("base: 1, perToken: 1, perTokenQ8: 1, marginBytes: 1")
}

/// The KV cache fixture with the given stored constants for both bindings.
fn kv_cache_catalog(binding_parameters: &str) -> Catalog {
    let root = temporary_catalog_root();
    create_empty_catalog_source(&root);
    write_sizing_engine(&root);
    write_sizing_model_with(
        &root,
        &format!(
            r#"    sizing:
      bindingParameters: ["base", "perToken", "perTokenQ8", "marginBytes"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "{KV_CACHE_EQUATION}"
          allowance: "${{marginBytes}}"
"#
        ),
        &format!(
            r#"        evidence: {{ level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }}
        bindingSizing:
          - bindingId: "sized"
            parameters: {{ {binding_parameters} }}
          - bindingId: "second"
            parameters: {{ {binding_parameters} }}
"#
        ),
        &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
    );
    let path = root.join("models/fixture.yaml");
    let model = std::fs::read_to_string(&path)
            .expect("sizing model fixture")
            .replace(
                "maximumContextTokens: 262144\n",
                "maximumContextTokens: 262144\noptions:\n  - { optionId: \"kv-cache\", displayName: \"KV cache precision\", summary: \"Summary.\", description: \"Fixture option.\", visibility: PARAMETER_VISIBILITY_ADVANCED, kvCachePrecision: {} }\n",
            )
            .replace(
                "          flashAttention: true\n",
                r#"          flashAttention: true
        optionRealizations:
          - { optionId: "kv-cache", kvCachePrecision: {} }
"#,
            )
            .replace(
                "      supportedModalities: [\"MODEL_INPUT_MODALITY_TEXT\"]\n",
                r#"      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
    options:
      - optionId: "kv-cache"
        parameters:
          - { parameterId: "precision", displayName: "Precision", stringEnum: { values: ["f16", "q8_0"] } }
        defaultValues:
          optionId: "kv-cache"
          values:
            - { parameterId: "precision", string: "f16" }
"#,
            );
    std::fs::write(&path, model).expect("KV cache fixture model");
    let catalog = Catalog::load_with_policy(
        &root,
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("KV cache fixture catalog");
    std::fs::remove_dir_all(root).expect("remove fixture catalog");
    catalog
}

/// Startup records at three contexts per precision, the q8_0 ones `Q8_OFFSET` above the shared
/// base.
fn mixed_precision_records() -> Vec<RecordLine> {
    let mut records = Vec::new();
    for (precision, per_token, offset) in [("f16", PER_TOKEN, 0), ("q8_0", PER_TOKEN_Q8, Q8_OFFSET)]
    {
        for context in [8_192, 16_384, 32_768] {
            let record_id = format!("{precision}-{context}");
            records.push(kv_record(
                &record_id,
                &record_id,
                Kind::Startup,
                precision,
                context,
                BASE + offset + per_token * context,
            ));
        }
    }
    records
}

/// A record of the given realization at one KV cache precision.
fn kv_record(
    record_id: &str,
    owner_id: &str,
    kind: Kind,
    precision: &str,
    context_size: u64,
    attributed_bytes: u64,
) -> RecordLine {
    let mut record = record(record_id, owner_id, kind, context_size, attributed_bytes);
    if kind != Kind::Peak {
        inputs_mut(&mut record).option_values = vec![precision_option(precision)];
    }
    record
}

fn precision_option(precision: &str) -> OptionValues {
    option(
        "kv-cache",
        "precision",
        record::parameter_value::Value::Choice(precision.to_owned()),
    )
}

fn precision_choice(precision: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("kv-cache.precision".to_owned(), precision.to_owned())])
}

/// Startup record of its own realization at the given precision, or without the option value,
/// observing the KV cache fixture's exact estimate; a record without a value ran at f16.
fn kv_cache_record(record_id: &str, precision: Option<&str>, context_size: u64) -> RecordLine {
    let per_token = if precision == Some("q8_0") {
        PER_TOKEN_Q8
    } else {
        PER_TOKEN
    };
    let mut record = record(
        record_id,
        record_id,
        Kind::Startup,
        context_size,
        BASE + per_token * context_size,
    );
    if let Some(precision) = precision {
        inputs_mut(&mut record).option_values = vec![precision_option(precision)];
    }
    record
}

/// Configuration sizing and `nvidia` hardware support of the vision fixture, whose binding
/// constants are all fitted by default.
fn vision_sizing() -> String {
    format!(
        r#"    sizing:
      bindingParameters: ["base", "baseVision", "perToken"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "{VISION_EQUATION}"
    hardwareSupport:
      - hardwareClassId: "nvidia"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "sized"
            parameters: {{ base: 1, baseVision: 1, perToken: 1 }}
"#
    )
}

/// Configuration sizing and `nvidia` hardware support of the vision fixture with the vision tower
/// as an additive term over the base, as catalog models write it.
fn additive_vision_sizing() -> String {
    r#"    sizing:
      bindingParameters: ["base", "perToken", "visionBytes", "marginBytes"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${base} + ${perToken} * ${total-context} + if(${options.vision.enabled}, 1, 0) * ${visionBytes}"
          allowance: "${marginBytes}"
    hardwareSupport:
      - hardwareClassId: "nvidia"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "sized"
            parameters: { base: 1, perToken: 1, visionBytes: 1, marginBytes: 1 }
"#
    .to_owned()
}

/// Configuration sizing and `nvidia` hardware support of the linear fixture.
fn linear_sizing() -> String {
    format!(
        r#"    sizing:
      bindingParameters: ["base", "perToken"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "{LINEAR_EQUATION}"
    hardwareSupport:
      - hardwareClassId: "nvidia"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "sized"
            parameters: {{ base: 1, perToken: 1 }}
"#
    )
}

/// One development launch per context and vision setting, each with a later measurement of the
/// same launch `VISION_GROWTH` above its first.
fn vision_series_records(settings: impl IntoIterator<Item = bool>) -> Vec<RecordLine> {
    let settings = settings.into_iter().collect::<Vec<_>>();
    let mut records = Vec::new();
    for context_size in [8_192_u64, 16_384] {
        for vision in &settings {
            let observed = if *vision { VISION_BASE } else { BASE } + PER_TOKEN * context_size;
            let generation = context_size * 2 + u64::from(*vision);
            records.push(vision_record(
                &format!("fit-{context_size}-{vision}"),
                Kind::Startup,
                context_size,
                *vision,
                observed,
                generation,
            ));
            records.push(vision_record(
                &format!("peak-{context_size}-{vision}"),
                Kind::Peak,
                context_size,
                *vision,
                observed + VISION_GROWTH,
                generation,
            ));
        }
    }
    records
}

fn vision_record(
    record_id: &str,
    kind: Kind,
    context_size: u64,
    vision: bool,
    attributed_bytes: u64,
    generation: u64,
) -> RecordLine {
    let mut record = in_generation(
        record(record_id, record_id, kind, context_size, attributed_bytes),
        "series",
        generation,
    );
    if kind == Kind::Peak {
        return record;
    }
    let inputs = inputs_mut(&mut record);
    if vision {
        inputs.auxiliary_artifact_ids = vec![VISION_PROJECTOR.to_owned()];
    }
    inputs.option_values = vec![option(
        "vision",
        "enabled",
        record::parameter_value::Value::Boolean(vision),
    )];
    record
}
