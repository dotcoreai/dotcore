use crate::sizing_fit::candidate::{CandidatePoolEstimate, tests as fixture};
use dotcore_catalog::CandidateMemoryEquation;
use dotcore_proto::dotcore::telemetry::record::v1::{
    ActiveLoadEvidence, AttributedScope, CapacityPoolKind, ConcurrentRequest, Eligibility,
    EngineFactSource, GpuMemorySource, GpuReading, HostMemoryMethod, LaunchSource, LaunchTimeSpan,
    LlamaCppFigures, MeasurementOutcome, MemoryArchitecture, MemoryLine, MemoryQuantity,
    MemoryReadQuality, MemoryReading, PoolReadQuality, RequestLoad, SamplingCoverage,
    StartupOutcome, record_line::Line, startup::EngineFigures,
};

use super::{
    scoring::{safety_observations, safety_verdict},
    *,
};

const GPU: u64 = 20_000_000_000;
const SYNCHRONIZED: u64 = 21_310_394_368;
const CONSERVATIVE: u64 = 22_062_575_616;
const DEMAND: u64 = 22_022_356_992;

#[test]
fn strata_holdout_reports_the_overrun_independently_of_exact_prediction() {
    let catalog = fixture::catalog();
    let (mut manifest, candidate, lines) = unified_case();
    let check =
        |manifest: &EvidenceManifest, lines| check_strict(&catalog, &candidate, manifest, lines);
    let report = check(&manifest, &lines);
    let cell = &report.evidence.cells[0];
    assert!(!report.evidence.passed());
    assert!(!report.catalog_sized);
    assert_eq!(report.product_offer, None);
    assert_eq!(
        cell.selection.outcome,
        Verdict::Passed,
        "{:?}",
        cell.selection
    );
    assert_eq!(cell.claims["prediction"].outcome, Verdict::Passed);
    assert_eq!(cell.claims["window_safety"].outcome, Verdict::Contradicted);
    assert_eq!(cell.observations[0].residual_bytes, 0);
    assert_eq!(cell.observations[1].source, "host-used-increase");
    assert_eq!(cell.observations[1].observed_bytes, CONSERVATIVE);
    assert_eq!(cell.observations[1].headroom_bytes, Some(-40_218_624));
    assert_eq!(
        cell.candidate.as_ref().unwrap().pools[0].demand_bytes,
        DEMAND
    );
    assert_eq!(
        cell.whole_window
            .as_ref()
            .unwrap()
            .highest
            .as_ref()
            .unwrap()
            .total_bytes,
        Some(SYNCHRONIZED)
    );

    manifest.quantity = EvidenceQuantity::SynchronizedTotal;
    let report = check(&manifest, &lines);
    assert_eq!(report.evidence.cells[0].selected_bytes, Some(SYNCHRONIZED));
    assert_eq!(report.evidence.cells[0].observations[0].residual_bytes, 0);
    assert_eq!(
        report.evidence.cells[0].observations[1].headroom_bytes,
        Some(-40_218_624)
    );
}

#[test]
fn evidence_custody_is_unique_and_order_invariant() {
    let catalog = fixture::catalog();
    let (mut manifest, candidate, mut lines) = unified_case();
    let check = |manifest: &EvidenceManifest, lines: &[RecordLine]| {
        check_strict(&catalog, &candidate, manifest, lines)
    };
    let expected = serde_json::to_value(check(&manifest, &lines)).unwrap();
    lines.extend(lines.clone());
    lines.reverse();
    assert_eq!(
        serde_json::to_value(check(&manifest, &lines)).unwrap(),
        expected
    );
    for id in ["launch", "scenario"] {
        let others = lines
            .iter()
            .filter(|line| line.record_id != id)
            .cloned()
            .collect::<Vec<_>>();
        let report = check(&manifest, &others);
        assert_eq!(
            report.evidence.cells[0].selection.outcome,
            Verdict::Insufficient
        );
        assert!(!report.evidence.passed());
    }
    for kind in ["launch", "scenario"] {
        let mut conflict = lines
            .iter()
            .find(|line| line.record_id == kind)
            .unwrap()
            .clone();
        conflict.key.as_mut().unwrap().engine_start += 1;
        let mut copies = lines.clone();
        copies.push(conflict);
        for _ in 0..2 {
            let report = check(&manifest, &copies);
            assert_eq!(
                report.evidence.cells[0].selection.outcome,
                Verdict::Contradicted
            );
            copies.reverse();
        }
    }
    let mut ambiguous = lines.clone();
    let mut alias = lines
        .iter()
        .find(|line| line.record_id == "scenario")
        .unwrap()
        .clone();
    alias.record_id = "another-id-for-the-same-scenario".into();
    ambiguous.push(alias);
    assert_eq!(
        check(&manifest, &ambiguous).evidence.cells[0]
            .selection
            .outcome,
        Verdict::Contradicted
    );

    let mut repeated_start: ExpectedCell =
        serde_json::from_value(serde_json::to_value(&manifest.cells[0]).unwrap()).unwrap();
    repeated_start.id = "restarted".into();
    let attempt = repeated_start.attempt.as_mut().unwrap();
    attempt.launch_key.engine_start += 1;
    attempt.launch_record_id = "restarted-launch".into();
    attempt.scenario.as_mut().unwrap().record_id = "restarted-scenario".into();
    manifest.cells.push(repeated_start);
    let report = check(&manifest, &lines);
    assert_eq!(
        report.evidence.cells[1]
            .launch_key
            .as_ref()
            .unwrap()
            .engine_start,
        2
    );
    assert_eq!(
        report.evidence.cells[1].selection.outcome,
        Verdict::Contradicted
    );
}

#[test]
fn incomplete_activity_cannot_fall_back_to_ready_but_keeps_the_whole_window_overrun() {
    let catalog = fixture::catalog();
    let (manifest, candidate, mut lines) = unified_case();
    let Line::Memory(memory) = lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    memory.scenario.as_mut().unwrap().active = None;
    let peak = memory.peak.as_mut().unwrap();
    peak.coverage.as_mut().unwrap().complete = false;
    let report = check_strict(&catalog, &candidate, &manifest, &lines);
    let cell = &report.evidence.cells[0];
    assert_eq!(cell.selection.outcome, Verdict::Insufficient);
    assert_eq!(cell.selected_bytes, None);
    assert_eq!(cell.claims["prediction"].outcome, Verdict::Insufficient);
    assert_eq!(cell.claims["window_safety"].outcome, Verdict::Contradicted);
    assert_eq!(cell.observations[0].headroom_bytes, Some(-40_218_624));
    assert!(!cell.observations[0].complete);
}

#[test]
fn independent_device_and_host_overruns_are_visible_even_with_an_incomplete_startup() {
    let (manifest, _, _) = unified_case();
    let peak = memory_peak(0, 10, &[150, 1], 81, 180, None);
    let evaluation = CandidateEvaluation {
        candidate_digest: String::new(),
        raw_accelerator_bytes: Some(200),
        direct_host_prediction: true,
        pools: vec![
            CandidatePoolEstimate {
                kind: CapacityPoolKind::Device,
                raw_bytes: 109,
                demand_bytes: 110,
                allowance_delta_bytes: 1,
            },
            CandidatePoolEstimate {
                kind: CapacityPoolKind::Device,
                raw_bytes: 91,
                demand_bytes: 92,
                allowance_delta_bytes: 1,
            },
            CandidatePoolEstimate {
                kind: CapacityPoolKind::Host,
                raw_bytes: 64,
                demand_bytes: 80,
                allowance_delta_bytes: 16,
            },
        ],
        projection: None,
    };
    let observations = safety_observations(&manifest, &peak, &evaluation, true);
    assert_eq!(
        observations
            .iter()
            .map(|row| row.headroom_bytes)
            .collect::<Vec<_>>(),
        [Some(-40), Some(91), Some(-1)]
    );
    assert_eq!(observations[2].residual_bytes, 17);
    assert!(observations.iter().all(|row| !row.complete));
    assert_eq!(
        safety_verdict(&observations, 3, true, "not sampled").outcome,
        Verdict::Contradicted
    );
    let missing_host = memory_peak(0, 10, &[50, 50], 0, 100, None);
    let mut missing_host = missing_host;
    missing_host.highest.as_mut().unwrap().host_bytes = None;
    let observations = safety_observations(&manifest, &missing_host, &evaluation, false);
    assert_eq!(observations.len(), 2);
    assert_eq!(
        safety_verdict(&observations, 3, false, "host unknown").outcome,
        Verdict::Insufficient
    );
}

#[test]
fn safety_prefers_the_synchronized_total_on_ties_and_never_requires_an_absent_host_increase() {
    let (manifest, _, _) = unified_case();
    let evaluation = CandidateEvaluation {
        candidate_digest: String::new(),
        raw_accelerator_bytes: Some(GPU),
        direct_host_prediction: true,
        pools: vec![CandidatePoolEstimate {
            kind: CapacityPoolKind::Host,
            raw_bytes: SYNCHRONIZED,
            demand_bytes: DEMAND,
            allowance_delta_bytes: 711_962_624,
        }],
        projection: None,
    };
    for host_increase in [Some(SYNCHRONIZED - 1), Some(SYNCHRONIZED), None] {
        let peak = memory_peak(
            10,
            20,
            &[GPU],
            SYNCHRONIZED - GPU,
            SYNCHRONIZED,
            host_increase,
        );
        let observations = safety_observations(&manifest, &peak, &evaluation, false);
        assert_eq!(observations[0].source, "synchronized-total");
        assert!(observations[0].complete);
    }
    let mut skewed = memory_peak(10, 20, &[GPU], SYNCHRONIZED - GPU, SYNCHRONIZED, None);
    skewed
        .read_quality
        .as_mut()
        .unwrap()
        .max_synchronized_skew_ms = Some(manifest.maximum_skew_ms + 1);
    let observations = safety_observations(&manifest, &skewed, &evaluation, false);
    assert_eq!(observations[0].source, "accelerator-bytes");
    assert!(!observations[0].complete);
}

#[test]
fn strict_selection_rejects_a_different_build_and_cannot_infer_an_applied_setting() {
    let catalog = fixture::catalog();
    let (mut manifest, candidate, lines) = unified_case();
    manifest.node_revision = "other-build".into();
    let report = check_strict(&catalog, &candidate, &manifest, &lines);
    assert_eq!(
        report.evidence.cells[0].selection.outcome,
        Verdict::Contradicted
    );
    assert!(report.evidence.cells[0].candidate.is_none());

    manifest.node_revision = "node-build".into();
    manifest.cells[0]
        .applied_settings
        .insert(AppliedSetting::StrataKvPageBytes, 4096);
    let report = check_strict(&catalog, &candidate, &manifest, &lines);
    assert_eq!(
        report.evidence.cells[0].selection.outcome,
        Verdict::Insufficient
    );
    assert_eq!(
        report.evidence.cells[0].claims["prediction"].outcome,
        Verdict::Insufficient
    );
}

#[test]
fn apple_footprint_is_one_pool_without_a_synchronized_skew_measurement() {
    let (mut manifest, _, _) = unified_case();
    manifest.memory_method = MemoryMethod {
        host: HostMemoryMethod::NotApplicable.into(),
        gpu_scope: AttributedScope::ProcessTree.into(),
        gpu_source: GpuMemorySource::RuntimeReported.into(),
    };
    let evaluation = CandidateEvaluation {
        candidate_digest: String::new(),
        raw_accelerator_bytes: Some(64),
        direct_host_prediction: false,
        pools: vec![CandidatePoolEstimate {
            kind: CapacityPoolKind::Host,
            raw_bytes: 64,
            demand_bytes: 80,
            allowance_delta_bytes: 16,
        }],
        projection: None,
    };
    let mut peak = memory_peak(10, 20, &[64], 0, 64, None);
    peak.highest.as_mut().unwrap().host_bytes = None;
    let quality = peak.read_quality.as_mut().unwrap();
    quality.max_synchronized_skew_ms = None;
    quality
        .pools
        .retain(|pool| pool.quantity() == MemoryQuantity::Total);
    quality.pools[0].method = Some(manifest.memory_method);
    let comparisons = safety_observations(&manifest, &peak, &evaluation, false);
    assert_eq!(comparisons.len(), 1);
    assert_eq!(comparisons[0].source, "process-tree-footprint");
    assert_eq!(comparisons[0].observed_bytes, 64);
    assert_eq!(comparisons[0].headroom_bytes, Some(16));
    assert!(comparisons[0].complete);
}

fn unified_case() -> (EvidenceManifest, SizingCandidate, Vec<RecordLine>) {
    let mut candidate = fixture::candidate();
    candidate.sizing.accelerator_memory.equation = GPU.to_string();
    candidate.sizing.accelerator_memory.allowance = Some((DEMAND - SYNCHRONIZED).to_string());
    candidate.sizing.constants.clear();
    candidate.sizing.host_memory = Some(CandidateMemoryEquation {
        equation: (SYNCHRONIZED - GPU).to_string(),
        allowance: None,
    });
    let mut launch = fixture::launch(CapacityPolicy::Total, None);
    launch.build.as_mut().unwrap().node_revision = "node-build".into();
    launch.started_at_unix_ms = Some(1);
    launch.inputs.as_mut().unwrap().engine_cache = EngineCacheState::None.into();
    let gpu = &mut launch.machine.as_mut().unwrap().gpus[0];
    gpu.model = "Synthetic GB10".into();
    gpu.memory_architecture = MemoryArchitecture::Unified.into();
    launch.eligibility = Some(Eligibility {
        source: LaunchSource::Development.into(),
        ..Default::default()
    });
    launch.memory_method = Some(method());
    launch.startup = Some(Startup {
        outcome: StartupOutcome::Ready.into(),
        duration_ms: 5,
        engine_figures: Some(EngineFigures::LlamaCpp(LlamaCppFigures {
            layer_count: Some(1),
            layers_on_gpu: Some(1),
            ..Default::default()
        })),
        ..Default::default()
    });
    let controlled = launch
        .development
        .as_mut()
        .unwrap()
        .controlled
        .as_mut()
        .unwrap();
    controlled.end_since_launch_ms = Some(51);
    controlled.outcome = MeasurementOutcome::Finished.into();
    controlled.capacity_decision = None;
    let key = LaunchKey {
        deployment_id: "independent-1".into(),
        lifecycle_generation: 1,
        engine_start: 1,
    };
    let load = DevelopmentLoad {
        context_tokens: 8,
        parallel_requests: 1,
    };
    let inputs = launch.inputs.as_ref().unwrap();
    let manifest = EvidenceManifest {
        target: candidate.target.clone(),
        node_revision: "node-build".into(),
        development_build: false,
        engine_artifact_id: inputs.engine_artifact_id.clone(),
        engine_cache: EngineCacheState::None,
        memory_method: method(),
        phase: EvidencePhase::Active,
        quantity: EvidenceQuantity::AttributedBytes,
        maximum_skew_ms: 2,
        candidate_digest: Some(candidate.digest().unwrap()),
        cells: vec![ExpectedCell {
            id: "synthetic-strata-64k-arithmetic".into(),
            attempt: Some(CellAttempt {
                launch_key: key.clone(),
                launch_record_id: "launch".into(),
                scenario: Some(ScenarioIdentity {
                    record_id: "scenario".into(),
                    number: 1,
                }),
            }),
            profile_id: inputs.profile_id.clone(),
            auxiliary_artifact_ids: vec![],
            engine_parameter_values: inputs.engine_parameter_values.clone(),
            option_values: vec![],
            started_context: None,
            applied_settings: BTreeMap::new(),
            load: Some(load),
            claims: RequiredClaims {
                prediction_tolerance_bytes: Some(0),
                window_safety: true,
                ..Default::default()
            },
        }],
    };
    let scenario = DevelopmentScenario {
        number: 1,
        requested: Some(load),
        observed: Some(RequestLoad {
            started: 1,
            succeeded: 1,
            most_at_once: 1,
            largest_context_tokens: 8,
            prompt_tokens: 6,
            completion_tokens: 2,
            ..Default::default()
        }),
        outcome: MeasurementOutcome::Finished.into(),
        end_received_since_launch_ms: Some(49),
        active: Some(ActiveLoadEvidence {
            peak: Some(memory_peak(
                20,
                30,
                &[GPU],
                SYNCHRONIZED - GPU,
                SYNCHRONIZED,
                None,
            )),
            source: EngineFactSource::EngineStatus.into(),
            timing_uncertainty_ms: Some(1),
            requests: vec![ConcurrentRequest {
                request_index: 1,
                progress_before_tokens: 1,
                progress_after_tokens: 1,
                context_tokens: Some(8),
            }],
            acquisitions: Some(LaunchTimeSpan {
                start_since_launch_ms: Some(21),
                end_since_launch_ms: Some(23),
            }),
        }),
        ..Default::default()
    };
    let lines = vec![
        RecordLine {
            record_id: "launch".into(),
            key: Some(key.clone()),
            line: Some(Line::Launch(launch)),
        },
        RecordLine {
            record_id: "scenario".into(),
            key: Some(key),
            line: Some(Line::Memory(MemoryLine {
                peak: Some(memory_peak(
                    10,
                    50,
                    &[GPU],
                    SYNCHRONIZED - GPU,
                    SYNCHRONIZED,
                    Some(CONSERVATIVE),
                )),
                scenario: Some(scenario),
                ..Default::default()
            })),
        },
    ];
    (manifest, candidate, lines)
}

fn method() -> MemoryMethod {
    MemoryMethod {
        gpu_source: GpuMemorySource::ProcessObservations.into(),
        gpu_scope: AttributedScope::Accelerator.into(),
        host: HostMemoryMethod::CgroupChargedLessPageCache.into(),
    }
}

fn memory_peak(
    start: u64,
    end: u64,
    gpus: &[u64],
    host: u64,
    total: u64,
    increase: Option<u64>,
) -> MemoryPeak {
    let interval = 10;
    let count = ((end - start) / interval) as u32;
    let pool = |quantity: MemoryQuantity, gpu_index| PoolReadQuality {
        quantity: quantity.into(),
        gpu_index,
        usable_reads: Some(count),
        missed_slots: Some(0),
        late_reads: Some(0),
        method: Some(match quantity {
            MemoryQuantity::Gpu => MemoryMethod {
                host: 0,
                ..method()
            },
            MemoryQuantity::Host => MemoryMethod {
                host: method().host,
                ..Default::default()
            },
            _ => method(),
        }),
        first_usable_offset_ms: Some(2),
        last_usable_offset_ms: Some(end - start - 8),
        ..Default::default()
    };
    let mut pools = gpus
        .iter()
        .enumerate()
        .map(|(i, _)| pool(MemoryQuantity::Gpu, Some(i as u32)))
        .collect::<Vec<_>>();
    pools.extend([
        pool(MemoryQuantity::Host, None),
        pool(MemoryQuantity::Total, None),
    ]);
    if increase.is_some() {
        pools.push(pool(MemoryQuantity::HostUsedIncrease, None));
    }
    MemoryPeak {
        highest: Some(MemoryReading {
            gpus: gpus
                .iter()
                .map(|bytes| GpuReading {
                    bytes: *bytes,
                    ..Default::default()
                })
                .collect(),
            host_bytes: Some(host),
            total_bytes: Some(total),
            host_used_increase_bytes: increase,
            ..Default::default()
        }),
        reading_count: count,
        interval_ms: interval as u32,
        highest_total_offset_ms: 2,
        coverage: Some(SamplingCoverage {
            start_since_launch_ms: start,
            end_since_launch_ms: end,
            first_sample_since_launch_ms: Some(start + 2),
            last_sample_since_launch_ms: Some(end - 8),
            longest_gap_ms: Some(if count == 1 { 8 } else { 10 }),
            complete: true,
            ..Default::default()
        }),
        read_quality: Some(MemoryReadQuality {
            attempted_reads: Some(count),
            max_synchronized_skew_ms: Some(2),
            pools,
        }),
    }
}
