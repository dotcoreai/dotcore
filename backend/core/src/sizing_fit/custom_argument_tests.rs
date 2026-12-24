//! Checks how sizing tools read records with custom launch arguments.
//!
//! The fixtures exercise fit admission and estimate checks without an engine, including records
//! that were written before custom argument values were limited in reports.

use dotcore_catalog::test_support::{
    SIZING_ENGINE_CACHE_DEFAULT, create_empty_catalog_source, write_sizing_engine,
    write_sizing_model_with,
};
use dotcore_proto::dotcore::telemetry::record::v1::{
    Build, ControlledDevelopmentRun, DevelopmentLoad, DevelopmentRun, DevelopmentScenario,
    Eligibility, EngineCacheState, Gpu, GpuReading, LaunchInputs, LaunchKey, LaunchLine,
    LaunchSource, LlamaCppFigures, Machine, MeasurementOutcome, MemoryLine, MemoryMode, MemoryPeak,
    MemoryReading, RequestLoad, SamplingCoverage, Startup, StartupOutcome, record_line::Line,
    startup::EngineFigures,
};

use super::*;

const BASE: u64 = 1_000_000;
const CONTEXT: u64 = 8192;
const UNVERIFIABLE: &str = "record has unverifiable custom arguments";
const MISMATCH: &str = "recorded custom arguments differ";

#[test]
fn custom_argument_reports_canonicalize_allowlisted_values_and_mask_everything_else() {
    let catalog = catalog();
    let records = [
        ready("clean", &[], 0),
        ready("split", &["--log-verbosity", "4"], 0),
        ready("inline", &["--log-verbosity=4"], 0),
        ready("unfamiliar", &["--fixture-private=value"], 0),
    ];

    let report = check(&catalog, &request(false), &records).expect("check without overrides");
    assert_eq!(
        report
            .points
            .iter()
            .map(|point| point.record_id.as_str())
            .collect::<Vec<_>>(),
        ["clean"]
    );
    let arguments = |records: Vec<CustomArgumentRecord>| {
        records
            .into_iter()
            .map(|record| (record.record_id, record.custom_argument_tokens))
            .collect::<BTreeMap<_, _>>()
    };
    let expected = BTreeMap::from([
        (
            "inline".to_owned(),
            vec!["--log-verbosity".to_owned(), "4".to_owned()],
        ),
        (
            "split".to_owned(),
            vec!["--log-verbosity".to_owned(), "4".to_owned()],
        ),
        ("unfamiliar".to_owned(), vec!["<omitted>".to_owned()]),
    ]);
    assert_eq!(arguments(report.custom_argument_records), expected);

    let report = fit(&catalog, &request(false), &records).expect("fit without overrides");
    assert_eq!(report.point_count, 1);
    assert_eq!(arguments(report.custom_argument_records), expected);
}

#[test]
fn custom_argument_fits_compare_the_value_not_the_token_spelling() {
    let catalog = catalog();
    let split = ready("split", &["--log-verbosity", "4"], 0);
    let inline = ready("inline", &["--log-verbosity=4"], 0);
    let report = fit(&catalog, &request(true), &[split.clone(), inline]).expect("same verbosity");
    assert_eq!(report.point_count, 2);
    assert_eq!(report.joint.parameters["base"], BASE);

    for other in [
        ready("different", &["--log-verbosity=3"], 100),
        ready("default", &[], 100),
    ] {
        let ids = [split.record_id.as_str(), other.record_id.as_str()];
        for records in [
            [split.clone(), other.clone()],
            [other.clone(), split.clone()],
        ] {
            assert_rejected(fit(&catalog, &request(true), &records), &ids, MISMATCH);
            let diagnostic =
                check(&catalog, &request(true), &records).expect("recorded mismatch still checks");
            assert_eq!(diagnostic.under_predictions[0].record_id, other.record_id);
            assert_eq!(diagnostic.under_predictions[0].headroom, -100);
        }
    }
}

#[test]
fn opting_in_keeps_estimate_checks_but_never_fits_unverifiable_arguments() {
    let catalog = catalog();
    for (id, tokens) in [
        ("masked", &["<omitted>"][..]),
        ("value", &["--cache-type-k", "q8_0"]),
        ("extra", &["--log-verbosity=4", "--cache-type-k=q8_0"]),
        ("repeated", &["--log-verbosity=4", "--log-verbosity=4"]),
        ("missing", &["--log-verbosity"]),
        ("too-large", &["--log-verbosity=44"]),
        ("not-numeric", &["--log-verbosity=4\nfixture-private"]),
    ] {
        let suspect = ready(id, tokens, 500);
        let clean = ready("clean", &[], 0);
        let report = fit(&catalog, &request(true), &[clean, suspect.clone()]).expect("clean fit");
        assert_eq!(report.point_count, 1, "{id}");
        assert_eq!(report.joint.parameters["base"], BASE, "{id}");
        assert_eq!(report.proposal.constants["base"].value, BASE, "{id}");
        assert_eq!(report.proposal.margin, Some(0), "{id}");
        assert_eq!(
            report.skipped,
            [SkippedRecord {
                record_id: id.to_owned(),
                reason: UNVERIFIABLE.to_owned()
            }]
        );
        assert_rejected(
            fit(&catalog, &request(true), std::slice::from_ref(&suspect)),
            &[id],
            UNVERIFIABLE,
        );
        let diagnostic =
            check(&catalog, &request(true), &[suspect]).expect("opted-in estimate check");
        assert_eq!(diagnostic.under_predictions[0].record_id, id);
        assert_eq!(diagnostic.under_predictions[0].headroom, -500);
    }
}

#[test]
fn controlled_fits_require_verified_custom_arguments() {
    let catalog = catalog();
    let trials = [
        controlled("masked-one", &["<omitted>"]),
        controlled("masked-two", &["<omitted>"]),
    ]
    .concat();
    assert_rejected(
        fit(&catalog, &request(true), &trials),
        &["masked-one-scenario", "masked-two-scenario"],
        UNVERIFIABLE,
    );
    let diagnostic = check(&catalog, &request(true), &trials).expect("masked trials still check");
    assert_eq!(
        diagnostic
            .under_predictions
            .iter()
            .map(|point| (point.headroom, point.record_id.as_str()))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([(-500, "masked-one-scenario"), (-500, "masked-two-scenario")])
    );

    let comparable = [
        controlled("split", &["--log-verbosity", "4"]),
        controlled("inline", &["--log-verbosity=4"]),
    ]
    .concat();
    let report = fit(&catalog, &request(true), &comparable).expect("verified logging trials fit");
    assert_eq!(report.point_count, 2);
    assert_eq!(report.joint.parameters["base"], BASE + 500);
}

fn assert_rejected(report: Result<FitReport, FitError>, ids: &[&str], reason: &str) {
    let FitError::NoUsableRecords { skipped } =
        report.expect_err("incomparable evidence must not fit")
    else {
        panic!("expected a fit eligibility failure");
    };
    let skipped_ids = skipped
        .iter()
        .filter(|record| record.reason == reason)
        .map(|record| record.record_id.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(skipped_ids, ids.iter().copied().collect(), "{skipped:?}");
}

fn catalog() -> Catalog {
    let root = tempfile::tempdir().expect("fixture catalog directory");
    create_empty_catalog_source(root.path());
    write_sizing_engine(root.path());
    write_sizing_model_with(
        root.path(),
        r#"    sizing:
      bindingParameters: ["base"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${base} + ${total-context}"
"#,
        &format!(
            r#"        evidence: {{ level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }}
        bindingSizing:
          - bindingId: "sized"
            parameters: {{ base: {BASE} }}
          - bindingId: "second"
            parameters: {{ base: {BASE} }}
"#
        ),
        &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
    );
    Catalog::load_with_policy(
        root.path(),
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("fixture catalog")
}

fn request(include_custom_argument_records: bool) -> FitRequest {
    FitRequest {
        model_id: "fixture-model".to_owned(),
        configuration_id: "local".to_owned(),
        hardware_class_id: "nvidia".to_owned(),
        binding_id: "sized".to_owned(),
        equation: FitEquation::Estimate("acceleratorMemory".to_owned()),
        parameters: Vec::new(),
        observed: ObservedQuantity::AttributedBytes,
        series: SeriesSelection::Declared,
        include_custom_argument_records,
        include_simulated_records: false,
    }
}

fn ready(id: &str, arguments: &[&str], overrun: u64) -> RecordLine {
    RecordLine {
        record_id: id.to_owned(),
        key: Some(LaunchKey {
            deployment_id: id.to_owned(),
            lifecycle_generation: 1,
            engine_start: 1,
        }),
        line: Some(Line::Launch(LaunchLine {
            eligibility: Some(Eligibility {
                source: LaunchSource::Deployment.into(),
                ..Eligibility::default()
            }),
            build: Some(Build {
                node_revision: "fixture-build".to_owned(),
                catalog_revision: "fixture-catalog".to_owned(),
                development_build: true,
            }),
            machine: Some(Machine {
                gpus: vec![Gpu {
                    model: "fixture GPU".to_owned(),
                    memory_architecture: record::MemoryArchitecture::Dedicated.into(),
                    ..Gpu::default()
                }],
                ..Machine::default()
            }),
            inputs: Some(LaunchInputs {
                model_id: "fixture-model".to_owned(),
                configuration_id: "local".to_owned(),
                hardware_class_id: "nvidia".to_owned(),
                model_artifact_id: "sized-weights".to_owned(),
                engine_release_id: "fixture-engine".to_owned(),
                engine_artifact_id: "linux-amd64".to_owned(),
                engine_cache: EngineCacheState::None.into(),
                memory_mode: MemoryMode::ByContext.into(),
                engine_parameter_values: vec![record::ParameterValue {
                    parameter_id: TOTAL_CONTEXT_PARAMETER_ID.to_owned(),
                    value: Some(record::parameter_value::Value::UnsignedInteger(CONTEXT)),
                }],
                custom_argument_tokens: arguments.iter().copied().map(str::to_owned).collect(),
                ..LaunchInputs::default()
            }),
            startup: Some(Startup {
                outcome: StartupOutcome::Ready.into(),
                duration_ms: 100,
                ready: Some(memory(overrun)),
                engine_figures: Some(EngineFigures::LlamaCpp(LlamaCppFigures {
                    extractor_version: 1,
                    layers_on_gpu: Some(43),
                    layer_count: Some(43),
                })),
                ..Startup::default()
            }),
            ..LaunchLine::default()
        })),
    }
}

fn controlled(id: &str, arguments: &[&str]) -> [RecordLine; 2] {
    let mut launch = ready(id, arguments, 0);
    let Some(Line::Launch(line)) = launch.line.as_mut() else {
        unreachable!()
    };
    line.eligibility
        .as_mut()
        .unwrap()
        .set_source(LaunchSource::Development);
    line.memory_method = Some(record::MemoryMethod {
        gpu_scope: record::AttributedScope::Accelerator.into(),
        ..record::MemoryMethod::default()
    });
    line.development = Some(DevelopmentRun {
        controlled: Some(ControlledDevelopmentRun {
            outcome: MeasurementOutcome::Finished.into(),
            end_since_launch_ms: Some(400),
            ..ControlledDevelopmentRun::default()
        }),
        ..DevelopmentRun::default()
    });
    let scenario = RecordLine {
        record_id: format!("{id}-scenario"),
        key: launch.key.clone(),
        line: Some(Line::Memory(MemoryLine {
            peak: Some(MemoryPeak {
                highest: Some(memory(500)),
                reading_count: 2,
                interval_ms: 100,
                coverage: Some(SamplingCoverage {
                    start_since_launch_ms: 200,
                    end_since_launch_ms: 400,
                    first_sample_since_launch_ms: Some(200),
                    last_sample_since_launch_ms: Some(300),
                    longest_gap_ms: Some(100),
                    complete: true,
                    ..SamplingCoverage::default()
                }),
                ..MemoryPeak::default()
            }),
            scenario: Some(DevelopmentScenario {
                number: 1,
                requested: Some(DevelopmentLoad {
                    context_tokens: 4096,
                    parallel_requests: 1,
                }),
                observed: Some(RequestLoad {
                    started: 1,
                    succeeded: 1,
                    largest_context_tokens: 4096,
                    most_at_once: 1,
                    ..RequestLoad::default()
                }),
                outcome: MeasurementOutcome::Finished.into(),
                ..DevelopmentScenario::default()
            }),
            ..MemoryLine::default()
        })),
    };
    [launch, scenario]
}

fn memory(overrun: u64) -> MemoryReading {
    MemoryReading {
        gpus: vec![GpuReading {
            bytes: BASE + CONTEXT + overrun,
            ..GpuReading::default()
        }],
        ..MemoryReading::default()
    }
}
