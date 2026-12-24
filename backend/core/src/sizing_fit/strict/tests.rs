use crate::sizing_fit::candidate::{CandidatePoolEstimate, tests as fixture};
use dotcore_catalog::CandidateMemoryEquation;
use dotcore_proto::dotcore::telemetry::record::v1::{
    ActiveLoadEvidence, AttributedScope, CapacityPoolKind, ConcurrentRequest, Eligibility,
    EngineFactSource, GpuMemorySource, GpuReading, HostMemoryMethod, LaunchLine, LaunchSource,
    LaunchTimeSpan, LlamaCppFigures, MeasurementOutcome, MemoryArchitecture, MemoryLine,
    MemoryQuantity, MemoryReadQuality, MemoryReading, PoolReadQuality, ReadGapReason, RequestLoad,
    SamplingCoverage, StartupBound, StartupBoundMethod, StartupBoundScope, StartupEvidence,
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

#[tokio::test]
async fn ordinary_router_flushes_join_their_hour_not_the_terminal_peak() {
    use std::{
        sync::Arc,
        time::{Duration, UNIX_EPOCH},
    };

    use dotcore_domain::{
        clock::{Clock, VirtualClock},
        real_time,
    };
    use dotcore_proto::dotcore::telemetry::record::v1::{RequestOutcome, RequestSample};

    use crate::telemetry::{FileTelemetrySink, RecordLines, RequestLaunch, RequestRecords};

    let (manifest, candidate, mut lines) = ordinary_case();
    let request = RequestLaunch {
        key: lines[0].key.clone().unwrap(),
        ready_at: UNIX_EPOCH,
        via_peer: false,
    };
    let directory = crate::test_support::canonical_tempdir().unwrap();
    let path = directory.path().to_owned();
    let sink = Arc::new(FileTelemetrySink::new(path.clone()));
    real_time::bound(Duration::from_secs(5), async {
        for offset in [0, 60] {
            let clock = VirtualClock::starting_at(UNIX_EPOCH + Duration::from_secs(offset));
            let records = RequestRecords::for_test(sink.clone(), Arc::new(clock.clone()));
            records.request_started(&request, 1);
            records.request_finished(
                &request,
                1,
                clock.wall_now(),
                RequestSample {
                    outcome: RequestOutcome::Success.into(),
                    most_at_once: 1,
                    ..Default::default()
                },
                None,
            );
            clock.advance_to_next_wake().await;
            clock.next_wake().await;
            records.close().await;
        }
    })
    .await
    .expect("two router flushes across a restart");
    let records = RecordLines::read_serving_evidence(&[path]).unwrap();
    lines.truncate(2);
    let Some(Line::Memory(stop)) = &mut lines[1].line else {
        unreachable!()
    };
    stop.hour_since_ready = 1;
    stop.stop.as_mut().unwrap().since_ready_ms = Some(3_600_010);
    let mut peak = memory_peak(0, 3_600_000, &[GPU], SYNCHRONIZED - GPU, SYNCHRONIZED, None);
    peak.coverage = None;
    for pool in &mut peak.read_quality.as_mut().unwrap().pools {
        pool.longest_gap_ms = Some(10);
    }
    lines.push(RecordLine {
        record_id: "hour".into(),
        key: Some(request.key),
        line: Some(Line::Memory(MemoryLine {
            peak: Some(peak),
            ..Default::default()
        })),
    });
    lines.extend(records.lines.into_iter().map(|r| r.line));
    let check =
        |lines: &[RecordLine]| check_strict(&fixture::catalog(), &candidate, &manifest, lines);
    let result = check(&lines);
    assert!(result.evidence.passed(), "{result:?}");
    let report = result.evidence.cells[0].serving.as_ref().unwrap();
    assert_eq!(report.windows.len(), 2);
    assert_eq!(report.batches.len(), 2);
    for batch in &report.batches {
        assert_eq!(batch.window_record_id.as_deref(), Some("hour"), "{batch:?}");
        assert_eq!(batch.retained_samples, 1);
    }
    assert_ne!(
        report.batches[0].continuity.unwrap().epoch,
        report.batches[1].continuity.unwrap().epoch
    );
    assert_eq!(report.continuity.outcome, Verdict::Insufficient);
    assert!(report.continuity.reason.as_ref().unwrap().contains("epoch"));

    lines.remove(1);
    let missing_stop = check(&lines);
    let claims = &missing_stop.evidence.cells[0].claims;
    assert_eq!(claims["window_safety"].outcome, Verdict::Insufficient);
    assert_eq!(claims["serving_requests"].outcome, Verdict::Passed);
}

#[test]
fn serving_windows_are_keyed_and_do_not_turn_thinning_into_summary_loss() {
    let (mut manifest, candidate, mut lines) = ordinary_case();
    let catalog = fixture::catalog();
    let mut restart = lines[1].clone();
    restart.record_id = "restart".into();
    restart.key.as_mut().unwrap().engine_start += 1;
    lines.push(restart);
    let check = |manifest: &EvidenceManifest, lines: &[RecordLine]| {
        check_strict(&catalog, &candidate, manifest, lines)
    };
    let result = check(&manifest, &lines);
    assert!(result.evidence.passed(), "{result:?}");
    let cell = &result.evidence.cells[0];
    let serving = cell.serving.as_ref().unwrap();
    assert_eq!(serving.windows.len(), 1);
    assert_eq!(serving.windows[0].comparisons[0].headroom_bytes, Some(50));
    assert_eq!(serving.batches[0].window_record_id.as_deref(), Some("stop"));
    assert_eq!(serving.batches[0].dropped_samples, 1);
    assert_eq!(serving.continuity.outcome, Verdict::Insufficient);
    lines.extend(lines.clone());
    lines.reverse();
    assert_eq!(
        serde_json::to_value(check(&manifest, &lines)).unwrap(),
        serde_json::to_value(result).unwrap()
    );

    manifest.cells[0].claims.request_continuity = true;
    assert!(!check(&manifest, &lines).evidence.passed());
    manifest.cells[0].claims = RequiredClaims {
        prediction_tolerance_bytes: Some(0),
        ..Default::default()
    };
    let launches: Vec<_> = lines
        .into_iter()
        .filter(|l| l.record_id == "launch")
        .collect();
    assert!(check(&manifest, &launches).evidence.passed());
    manifest.cells[0]
        .attempt
        .as_mut()
        .unwrap()
        .serving_record_ids
        .push("stop".into());
    assert!(!check(&manifest, &launches).evidence.passed());
}

#[test]
fn serving_gaps_and_conflicts_do_not_erase_independent_observations() {
    let catalog = fixture::catalog();
    for cause in [
        "clock",
        "outside",
        "loss",
        "missing_hour",
        "unknown_stop",
        "conflict",
        "method",
    ] {
        let (manifest, candidate, mut lines) = ordinary_case();
        let [_, memory, requests] = lines.as_mut_slice() else {
            unreachable!()
        };
        let Some(Line::Memory(window)) = &mut memory.line else {
            unreachable!()
        };
        let Some(Line::Requests(batch)) = &mut requests.line else {
            unreachable!()
        };
        match cause {
            "clock" => {
                batch.via_peer = true;
                batch.clock_uncertainty_ms = None;
            }
            "outside" => batch.continuity.as_mut().unwrap().end_since_ready_ms = Some(11),
            "loss" => batch.continuity.as_mut().unwrap().lost_attempts = Some(1),
            "missing_hour" => {
                window.hour_since_ready = 1;
                window.stop.as_mut().unwrap().since_ready_ms = Some(3_600_010);
            }
            "unknown_stop" => window.stop.as_mut().unwrap().since_ready_ms = None,
            "conflict" => {
                let mut other = requests.clone();
                other.key.as_mut().unwrap().engine_start += 1;
                lines.push(other);
            }
            "method" => {
                window
                    .peak
                    .as_mut()
                    .unwrap()
                    .read_quality
                    .as_mut()
                    .unwrap()
                    .pools[2]
                    .method = None
            }
            _ => unreachable!(),
        }
        let result = check_strict(&catalog, &candidate, &manifest, &lines);
        let cell = &result.evidence.cells[0];
        assert!(!result.evidence.passed(), "{cause}");
        assert_eq!(cell.claims["prediction"].outcome, Verdict::Passed);
        if matches!(cause, "clock" | "outside" | "loss" | "conflict") {
            assert_eq!(cell.claims["window_safety"].outcome, Verdict::Passed);
            assert_eq!(
                cell.claims["serving_requests"].outcome,
                Verdict::Insufficient
            );
        }
        assert_eq!(
            cell.serving.as_ref().unwrap().continuity.outcome,
            Verdict::Insufficient
        );
    }
}

#[test]
fn an_ordinary_partial_peak_can_disprove_safety_without_claiming_machine_growth() {
    let (manifest, candidate, mut lines) = ordinary_case();
    let Some(Line::Memory(memory)) = &mut lines[1].line else {
        unreachable!()
    };
    let peak = memory.peak.as_mut().unwrap();
    peak.highest.as_mut().unwrap().total_bytes = Some(DEMAND + 7);
    peak.highest.as_mut().unwrap().host_bytes = Some(DEMAND + 7 - GPU);
    peak.highest.as_mut().unwrap().host_used_increase_bytes = Some(DEMAND + 100);
    peak.read_quality.as_mut().unwrap().pools[2]
        .gaps
        .push(ReadGapReason::RecorderGap.into());
    let result = check_strict(&fixture::catalog(), &candidate, &manifest, &lines);
    let cell = &result.evidence.cells[0];
    assert_eq!(cell.claims["window_safety"].outcome, Verdict::Contradicted);
    let comparison = &cell.serving.as_ref().unwrap().windows[0].comparisons[0];
    assert_eq!(comparison.headroom_bytes, Some(-7));
    assert!(!comparison.complete);
}

fn ordinary_case() -> (EvidenceManifest, SizingCandidate, Vec<RecordLine>) {
    use dotcore_proto::dotcore::telemetry::record::v1::{
        RequestBatch, RequestContinuity, Stop, StopReason, TimingSource,
    };

    let (mut manifest, candidate, mut lines) = unified_case();
    manifest.phase = EvidencePhase::Ready;
    let cell = &mut manifest.cells[0];
    cell.load = None;
    cell.attempt.as_mut().unwrap().scenario = None;
    cell.claims.serving_requests = true;
    let Some(Line::Launch(launch)) = &mut lines[0].line else {
        unreachable!()
    };
    launch.eligibility.as_mut().unwrap().source = LaunchSource::Deployment.into();
    launch.development = None;
    let startup = launch.startup.as_mut().unwrap();
    startup.ready = recorder_peak(&[GPU], SYNCHRONIZED - GPU, None, true).highest;
    startup.ready_acquisition = Some(span(5, 6));
    startup.ready_memory_method = Some(method());
    lines[1].record_id = "stop".into();
    lines[1].line = Some(Line::Memory(MemoryLine {
        peak: Some(recorder_peak(&[GPU], DEMAND - GPU - 50, None, true)),
        stop: Some(Stop {
            reason: StopReason::Stopped.into(),
            since_ready_ms: Some(10),
            exit_code: None,
        }),
        ..Default::default()
    }));
    lines.push(RecordLine {
        record_id: "batch".into(),
        key: lines[0].key.clone(),
        line: Some(Line::Requests(RequestBatch {
            timing_source: TimingSource::Router.into(),
            start_since_ready_ms: 1,
            clock_uncertainty_ms: Some(0),
            dropped_samples: 1,
            load: Some(RequestLoad {
                started: 1,
                succeeded: 1,
                most_at_once: 1,
                ..Default::default()
            }),
            continuity: Some(RequestContinuity {
                epoch: Some(7),
                first_attempt_sequence: Some(2),
                next_attempt_sequence: Some(3),
                end_since_ready_ms: Some(9),
                lost_attempts: Some(0),
                unmatched_attempts: Some(0),
                terminal: None,
            }),
            ..Default::default()
        })),
    });
    (manifest, candidate, lines)
}

#[test]
fn controlled_pool_coverage_must_match_the_schedule_and_total_summary() {
    let catalog = fixture::catalog();
    let (manifest, candidate, lines) = unified_case();
    for defect in [
        "attempts",
        "missing span",
        "sample time",
        "gap",
        "total count",
    ] {
        let mut lines = lines.clone();
        let Line::Memory(memory) = lines[1].line.as_mut().unwrap() else {
            unreachable!()
        };
        let active = memory
            .scenario
            .as_mut()
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .peak
            .as_mut()
            .unwrap();
        let whole = memory.peak.as_mut().unwrap();
        whole.highest.as_mut().unwrap().host_used_increase_bytes = Some(SYNCHRONIZED + 1);
        for (peak, quantity) in [
            (active, MemoryQuantity::Gpu),
            (whole, MemoryQuantity::Total),
        ] {
            let quality = peak.read_quality.as_mut().unwrap();
            let pool = quality
                .pools
                .iter_mut()
                .find(|pool| pool.quantity() == quantity)
                .unwrap();
            match defect {
                "attempts" => quality.attempted_reads = Some(peak.reading_count + 1),
                "missing span" => pool.last_missed_end_offset_ms = Some(1),
                "sample time" => pool.last_usable_offset_ms = Some(3),
                "gap" => pool.longest_gap_ms = Some(1),
                "total count" => {
                    quality
                        .pools
                        .iter_mut()
                        .find(|pool| pool.quantity() == MemoryQuantity::Total)
                        .unwrap()
                        .usable_reads = Some(0)
                }
                _ => unreachable!(),
            }
        }
        let report = check_strict(&catalog, &candidate, &manifest, &lines);
        let row = &report.evidence.cells[0];
        assert_eq!(
            row.claims["prediction"].outcome,
            Verdict::Insufficient,
            "{defect}"
        );
        assert_eq!(
            row.claims["window_safety"].outcome,
            Verdict::Insufficient,
            "{defect}"
        );
    }

    let mut lines = lines;
    let Line::Memory(memory) = lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    memory
        .peak
        .as_mut()
        .unwrap()
        .read_quality
        .as_mut()
        .unwrap()
        .attempted_reads = Some(5);
    let report = check_strict(&catalog, &candidate, &manifest, &lines);
    let row = &report.evidence.cells[0];
    assert_eq!(row.claims["prediction"].outcome, Verdict::Passed);
    assert_eq!(row.claims["window_safety"].outcome, Verdict::Contradicted);
    assert_eq!(
        row.observations
            .iter()
            .find(|sample| sample.phase == "whole_window")
            .unwrap()
            .headroom_bytes,
        Some(-40_218_624)
    );
}

#[test]
fn unified_whole_window_can_be_contradicted_by_either_gpu_without_a_total() {
    let catalog = fixture::catalog();
    let (manifest, candidate, mut lines) = unified_case();
    let Line::Launch(launch) = lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    let devices = &mut launch.machine.as_mut().unwrap().gpus;
    let mut second = devices[0].clone();
    second.device_id = "gpu1".into();
    devices.push(second);
    let Line::Memory(memory) = lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    memory.scenario.as_mut().unwrap().active = None;
    let peak = memory.peak.as_mut().unwrap();
    let make_partial = |bytes: [u64; 2]| {
        let mut peak = memory_peak(10, 50, &bytes, 0, 0, None);
        let reading = peak.highest.as_mut().unwrap();
        reading.total_bytes = None;
        reading.host_bytes = None;
        peak.highest_total_offset_ms = 0;
        peak.reading_count = 0;
        peak.coverage = Some(SamplingCoverage {
            start_since_launch_ms: 10,
            end_since_launch_ms: 50,
            missing_samples: 4,
            ..Default::default()
        });
        let quality = peak.read_quality.as_mut().unwrap();
        quality.max_synchronized_skew_ms = None;
        for pool in quality
            .pools
            .iter_mut()
            .filter(|p| p.quantity() != MemoryQuantity::Gpu)
        {
            *pool = PoolReadQuality {
                quantity: pool.quantity,
                usable_reads: Some(0),
                missed_slots: Some(4),
                late_reads: Some(0),
                first_missed_offset_ms: Some(0),
                last_missed_end_offset_ms: Some(40),
                gaps: vec![ReadGapReason::BytesUnavailable.into()],
                ..Default::default()
            };
        }
        peak
    };
    *peak = make_partial([DEMAND - 1, DEMAND - 1]);
    let devices_below = lines.clone();
    let report = check_strict(&catalog, &candidate, &manifest, &devices_below);
    assert_eq!(
        report.evidence.cells[0].claims["window_safety"].outcome,
        Verdict::Insufficient
    );
    for (index, bytes) in [[DEMAND + 7, 5], [5, DEMAND + 7]].into_iter().enumerate() {
        let mut lines = devices_below.clone();
        let Line::Memory(memory) = lines[1].line.as_mut().unwrap() else {
            unreachable!()
        };
        let mut peak = make_partial(bytes);
        if index == 1 {
            // An invalid aggregate envelope does not undo a verified device acquisition.
            peak.coverage.as_mut().unwrap().complete = true;
        }
        memory.peak = Some(peak);
        let report = check_strict(&catalog, &candidate, &manifest, &lines);
        let row = &report.evidence.cells[0];
        assert_eq!(row.claims["window_safety"].outcome, Verdict::Contradicted);
        assert_eq!(row.observations[0].headroom_bytes, Some(-7));
        assert!(!row.observations[0].complete);
        let Line::Memory(memory) = lines[1].line.as_mut().unwrap() else {
            unreachable!()
        };
        memory
            .peak
            .as_mut()
            .unwrap()
            .read_quality
            .as_mut()
            .unwrap()
            .pools[index]
            .method = None;
        let report = check_strict(&catalog, &candidate, &manifest, &lines);
        assert_eq!(
            report.evidence.cells[0].claims["window_safety"].outcome,
            Verdict::Insufficient
        );
    }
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
fn independent_device_and_host_overruns_are_visible_even_with_an_incomplete_window() {
    let (manifest, _, _) = unified_case();
    let mut peak = memory_peak(0, 10, &[150, 1], 81, 180, None);
    peak.coverage.as_mut().unwrap().complete = false;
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
    let observations = safety_observations(
        &manifest,
        &peak,
        &evaluation,
        peak.highest.as_ref().unwrap().gpus.len(),
    );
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
        safety_verdict(&observations, 3, "not sampled").outcome,
        Verdict::Contradicted
    );
    let missing_host = memory_peak(0, 10, &[50, 50], 0, 100, None);
    let mut missing_host = missing_host;
    missing_host.highest.as_mut().unwrap().host_bytes = None;
    let observations = safety_observations(&manifest, &missing_host, &evaluation, 2);
    assert_eq!(observations.len(), 2);
    assert_eq!(
        safety_verdict(&observations, 3, "host unknown").outcome,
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
        let observations = safety_observations(
            &manifest,
            &peak,
            &evaluation,
            peak.highest.as_ref().unwrap().gpus.len(),
        );
        assert_eq!(observations[0].source, "synchronized-total");
        assert!(observations[0].complete);
    }
    let mut skewed = memory_peak(10, 20, &[GPU], SYNCHRONIZED - GPU, SYNCHRONIZED, None);
    skewed
        .read_quality
        .as_mut()
        .unwrap()
        .max_synchronized_skew_ms = Some(manifest.maximum_skew_ms + 1);
    let observations = safety_observations(&manifest, &skewed, &evaluation, 1);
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
    let comparisons = safety_observations(
        &manifest,
        &peak,
        &evaluation,
        peak.highest.as_ref().unwrap().gpus.len(),
    );
    assert_eq!(comparisons.len(), 1);
    assert_eq!(comparisons[0].source, "process-tree-footprint");
    assert_eq!(comparisons[0].observed_bytes, 64);
    assert_eq!(comparisons[0].headroom_bytes, Some(16));
    assert!(comparisons[0].complete);
}

#[test]
fn controlled_startup_passes_on_scoped_samples_and_keeps_ready_separate() {
    let (mut manifest, candidate, mut lines) = unified_case();
    manifest.cells[0].claims = RequiredClaims {
        startup_safety: true,
        allowance_support: true,
        ..Default::default()
    };
    let Line::Launch(launch) = lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    let startup = launch.startup.as_mut().unwrap();
    startup.duration_ms = 10;
    let peak = recorder_peak(&[GPU], SYNCHRONIZED - GPU, Some(SYNCHRONIZED - 1), false);
    startup.ready = peak.highest.clone();
    let ready = startup.ready.as_mut().unwrap();
    ready.host_used_increase_bytes = Some(CONSERVATIVE);
    ready.gpus[0].others_bytes = Some(0);
    startup.ready_acquisition = Some(span(11, 12));
    startup.ready_memory_method = Some(method());
    startup.start_peak = Some(peak);
    startup.evidence = Some(StartupEvidence::default());
    let report = check_strict(&fixture::catalog(), &candidate, &manifest, &lines);
    let cell = &report.evidence.cells[0];
    assert_eq!(cell.claims["startup_safety"].outcome, Verdict::Passed);
    assert_eq!(
        cell.claims["allowance_support"].outcome,
        Verdict::Contradicted
    );
    let serialized = serde_json::to_value(cell).unwrap();
    let pool = &serialized["startup_pools"][0];
    assert_eq!(pool["coverage"], "fully_sampled");
    assert_eq!(pool["demand_bytes"], DEMAND);
    assert_eq!(pool["observed"][0]["offset_ms"], 2);
    assert_eq!(pool["observed"][0]["source"], "synchronized-total");
    assert_eq!(pool["ready"][1]["bytes"], CONSERVATIVE);
    assert_eq!(pool["ready_decision"]["outcome"], "contradicted");

    let Line::Launch(launch) = lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    launch.startup.as_mut().unwrap().ready_acquisition = Some(span(11, 15));
    let skewed = check_strict(&fixture::catalog(), &candidate, &manifest, &lines);
    let pool = &skewed.evidence.cells[0].startup_pools[0];
    assert_eq!(pool.ready_decision.outcome, Verdict::Insufficient);
    assert!(pool.ready.iter().all(|o| o.source != "synchronized-total"));
}

#[test]
fn failed_start_without_a_launch_method_keeps_only_attributed_component_overruns() {
    use std::time::Duration;

    use crate::hardware::memory_reading::{Acquisition, HostScope, ReadingGpu, ScheduledPeak};
    use dotcore_proto::dotcore::telemetry::record::v1::{StartupFailure, StartupFailureReason};

    let catalog = fixture::catalog();
    let (mut manifest, candidate, mut lines) = unified_case();
    manifest.cells[0].attempt.as_mut().unwrap().scenario = None;
    manifest.cells[0].claims.startup_safety = true;
    manifest.cells[0].claims.projection = Some(CapacityPolicy::Total);
    lines.truncate(1);
    let Line::Launch(launch) = lines[0].line.as_mut().unwrap() else {
        unreachable!()
    };
    let device = ReadingGpu {
        device_id: "gpu0".into(),
        unified: true,
    };
    let ms = Duration::from_millis;
    let mut sampler = ScheduledPeak::new(&[device], HostScope::Separate, true, ms(0), ms(10));
    let mut reading = Acquisition::fixture(MemoryReading {
        gpus: vec![GpuReading {
            bytes: DEMAND + 9,
            ..Default::default()
        }],
        ..Default::default()
    });
    reading.method.host = HostMemoryMethod::Unspecified.into();
    sampler.add(ms(0), ms(2), None, &reading);
    let (mut peak, _) = sampler.finish(ms(10));
    peak.coverage = Some(SamplingCoverage {
        end_since_launch_ms: 10,
        missing_samples: 1,
        ..Default::default()
    });
    // A failed sampler never saw host or synchronized bytes, nor verified layer placement.
    launch.memory_method = None;
    launch.startup = Some(Startup {
        outcome: StartupOutcome::Failed.into(),
        duration_ms: 10,
        failure: Some(StartupFailure {
            reason: StartupFailureReason::EngineExit.into(),
            ..Default::default()
        }),
        start_peak: Some(peak),
        evidence: Some(StartupEvidence::default()),
        ..Default::default()
    });
    let check = |lines: &[RecordLine]| check_strict(&catalog, &candidate, &manifest, lines);
    let output = check(&lines);
    let row = &output.evidence.cells[0];
    assert!(!output.evidence.passed());
    assert_eq!(row.selection.outcome, Verdict::Insufficient);
    for claim in ["prediction", "window_safety", "candidate_projection"] {
        assert_eq!(row.claims[claim].outcome, Verdict::Insufficient);
    }
    assert_eq!(row.claims["startup_safety"].outcome, Verdict::Contradicted);
    assert_eq!(row.observations[0].headroom_bytes, Some(-9));
    assert!(!row.observations[0].complete);
    assert_eq!(row.startup_pools[0].observed[0].gpu_index, Some(0));

    for defect in ["component method", "launch method", "build", "identity"] {
        let mut lines = lines.clone();
        let record = &mut lines[0];
        let Line::Launch(launch) = record.line.as_mut().unwrap() else {
            unreachable!()
        };
        match defect {
            "component method" => {
                launch
                    .startup
                    .as_mut()
                    .unwrap()
                    .start_peak
                    .as_mut()
                    .unwrap()
                    .read_quality
                    .as_mut()
                    .unwrap()
                    .pools[0]
                    .method = None
            }
            "launch method" => {
                launch.memory_method = Some(MemoryMethod {
                    gpu_source: GpuMemorySource::RuntimeReported.into(),
                    ..method()
                })
            }
            "build" => launch.build.as_mut().unwrap().node_revision = "other-build".into(),
            "identity" => record.key.as_mut().unwrap().engine_start += 1,
            _ => unreachable!(),
        }
        let output = check(&lines);
        let row = &output.evidence.cells[0];
        assert_eq!(
            row.claims["startup_safety"].outcome,
            Verdict::Insufficient,
            "{defect}"
        );
        assert!(row.observations.is_empty(), "{defect}");
        if defect != "component method" {
            assert_eq!(row.selection.outcome, Verdict::Contradicted, "{defect}");
        }
    }
}

#[test]
fn ordinary_startup_uses_pool_counts_without_generic_coverage() {
    let (manifest, _, _) = unified_case();
    let (mut launch, evaluation) = dedicated_startup();
    let startup = launch.startup.as_ref().unwrap();
    assert!(startup.start_peak.as_ref().unwrap().coverage.is_none());
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(
        rows.iter().map(|p| p.coverage).collect::<Vec<_>>(),
        [StartupCoverage::FullySampled, StartupCoverage::FullySampled,]
    );

    let startup = launch.startup.as_mut().unwrap();
    let peak = startup.start_peak.as_mut().unwrap();
    peak.highest.as_mut().unwrap().gpus[0].bytes = 111;
    peak.highest.as_mut().unwrap().host_bytes = Some(81);
    let pools = &mut peak.read_quality.as_mut().unwrap().pools;
    for pool in pools.iter_mut() {
        pool.late_reads = Some(1);
        pool.missed_slots = Some(1);
        pool.first_missed_offset_ms = Some(0);
        pool.last_missed_end_offset_ms = Some(10);
        pool.gaps = vec![ReadGapReason::MissedOrLate.into()];
    }
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[0].decision.outcome, Verdict::Contradicted);
    assert_eq!(rows[1].decision.outcome, Verdict::Contradicted);
    assert_eq!(rows[0].observed[0].bytes, 111);
    assert_eq!(rows[1].observed[0].bytes, 81);
}

#[test]
fn scoped_host_charge_can_close_a_final_gap_but_not_a_missing_prefix() {
    let (manifest, _, _) = unified_case();
    let (mut launch, evaluation) = dedicated_startup();
    let startup = launch.startup.as_mut().unwrap();
    startup.duration_ms = 20;
    startup.ready_acquisition = Some(span(20, 23));
    startup.ready_memory_method = Some(method());
    startup.ready = Some(MemoryReading {
        host_bytes: Some(71),
        ..Default::default()
    });
    let peak = startup.start_peak.as_mut().unwrap();
    let quality = peak.read_quality.as_mut().unwrap();
    for pool in &mut quality.pools {
        pool.missed_slots = Some(1);
        pool.first_missed_offset_ms = Some(10);
        pool.last_missed_end_offset_ms = Some(20);
        pool.longest_gap_ms = Some(18);
        pool.gaps = vec![ReadGapReason::MissedOrLate.into()];
    }
    startup.evidence = Some(StartupEvidence {
        bounds: vec![
            StartupBound {
                quantity: MemoryQuantity::Gpu.into(),
                gpu_index: Some(0),
                scope: StartupBoundScope::DedicatedDevice.into(),
                method: StartupBoundMethod::SampledDeviceUsed.into(),
                span: Some(span(1, 11)),
                missed_sample_slots: Some(0),
                upper_bytes: Some(100),
            },
            StartupBound {
                quantity: MemoryQuantity::Host.into(),
                scope: StartupBoundScope::WorkloadHost.into(),
                method: StartupBoundMethod::CgroupChargeHighWater.into(),
                span: Some(span(3, 21)),
                upper_bytes: Some(79),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[0].decision.outcome, Verdict::Insufficient);
    assert_eq!(
        rows[0].bound.as_ref().unwrap().method(),
        StartupBoundMethod::SampledDeviceUsed
    );
    assert_eq!(rows[1].coverage, StartupCoverage::SampledWithEnclosedGaps);
    assert_eq!(rows[1].decision.outcome, Verdict::Passed);

    let mut variant = launch.clone();
    let startup = variant.startup.as_mut().unwrap();
    startup.evidence.as_mut().unwrap().bounds[1].upper_bytes = Some(81);
    let rows = startup::judge(&manifest, &variant, &evaluation);
    assert_eq!(rows[1].decision.outcome, Verdict::Insufficient);
    assert_eq!(rows[1].observed[0].bytes, 70);

    let mut variant = launch.clone();
    variant
        .startup
        .as_mut()
        .unwrap()
        .evidence
        .as_mut()
        .unwrap()
        .bounds[1]
        .span = Some(span(3, 19));
    assert_eq!(
        startup::judge(&manifest, &variant, &evaluation)[1]
            .decision
            .outcome,
        Verdict::Insufficient
    );

    let startup = launch.startup.as_mut().unwrap();
    let pools = &mut startup
        .start_peak
        .as_mut()
        .unwrap()
        .read_quality
        .as_mut()
        .unwrap()
        .pools;
    let host = &mut pools[1];
    host.first_missed_offset_ms = Some(0);
    host.last_missed_end_offset_ms = Some(10);
    host.first_usable_offset_ms = Some(12);
    host.last_usable_offset_ms = Some(12);
    host.longest_gap_ms = Some(12);
    host.gaps = vec![ReadGapReason::IdentityPending.into()];
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[1].decision.outcome, Verdict::Insufficient);
    assert_eq!(rows[1].missing_span, Some(span(0, 10)));

    // Creation alone never proves the prefix inert; only the controlled stopped-workload fact does.
    let mut controlled = launch;
    controlled.eligibility.as_mut().unwrap().source = LaunchSource::Development.into();
    let s = controlled.startup.as_mut().unwrap();
    let peak = s.start_peak.as_mut().unwrap();
    peak.highest_total_offset_ms = 12;
    for pool in &mut peak.read_quality.as_mut().unwrap().pools {
        pool.first_usable_offset_ms = Some(12);
        pool.last_usable_offset_ms = Some(12);
        pool.longest_gap_ms = Some(12);
        pool.first_missed_offset_ms = Some(0);
        pool.last_missed_end_offset_ms = Some(10);
        pool.gaps = vec![ReadGapReason::IdentityPending.into()];
    }
    peak.coverage = Some(SamplingCoverage {
        end_since_launch_ms: 20,
        first_sample_since_launch_ms: Some(12),
        last_sample_since_launch_ms: Some(12),
        longest_gap_ms: Some(12),
        missing_samples: 1,
        ..Default::default()
    });
    let evidence = s.evidence.as_mut().unwrap();
    evidence.created_since_launch_ms = Some(9);
    evidence.non_execution = Some(span(0, 10));
    evidence.bounds[1].span = Some(span(11, 21));
    let rows = startup::judge(&manifest, &controlled, &evaluation);
    assert_eq!(rows[1].non_execution, Some(span(0, 10)));
    assert_eq!(rows[1].coverage, StartupCoverage::SampledWithEnclosedGaps);
    assert_eq!(rows[1].decision.outcome, Verdict::Passed);

    // Both rounded-in spans touch. The host charge, unlike the device samples, reaches actual Ready.
    controlled
        .startup
        .as_mut()
        .unwrap()
        .evidence
        .as_mut()
        .unwrap()
        .bounds[1]
        .span = Some(span(10, 21));
    let rows = startup::judge(&manifest, &controlled, &evaluation);
    assert_eq!(rows[1].coverage, StartupCoverage::ContinuouslyEnclosed);
    assert_ne!(rows[0].coverage, StartupCoverage::ContinuouslyEnclosed);
}

#[test]
fn startup_rejects_bad_scope_without_discarding_independent_overruns() {
    let (manifest, _, _) = unified_case();
    let (launch, evaluation) = dedicated_startup();
    for bad_scope in [
        "ownership",
        "duplicate-quality",
        "duplicate-bound",
        "wrong-index",
        "failure",
    ] {
        let mut launch = launch.clone();
        let startup = launch.startup.as_mut().unwrap();
        let peak = startup.start_peak.as_mut().unwrap();
        peak.highest.as_mut().unwrap().host_bytes = Some(81);
        let pools = &mut peak.read_quality.as_mut().unwrap().pools;
        match bad_scope {
            "ownership" => {
                pools[0].missed_slots = Some(1);
                pools[0].late_reads = Some(1);
                pools[0].first_missed_offset_ms = Some(0);
                pools[0].last_missed_end_offset_ms = Some(10);
                pools[0].gaps = vec![ReadGapReason::OwnershipLost.into()];
            }
            "duplicate-quality" => pools.push(pools[0].clone()),
            "duplicate-bound" => {
                let bound = StartupBound {
                    quantity: MemoryQuantity::Gpu.into(),
                    gpu_index: Some(0),
                    scope: StartupBoundScope::DedicatedDevice.into(),
                    method: StartupBoundMethod::SampledDeviceUsed.into(),
                    missed_sample_slots: Some(0),
                    upper_bytes: Some(105),
                    span: Some(span(1, 1)),
                };
                startup.evidence = Some(StartupEvidence {
                    bounds: vec![bound, bound],
                    ..Default::default()
                });
            }
            "wrong-index" => pools[0].gpu_index = Some(1),
            "failure" => startup.outcome = StartupOutcome::Failed.into(),
            _ => unreachable!(),
        }
        let rows = startup::judge(&manifest, &launch, &evaluation);
        assert_eq!(
            rows[0].decision.outcome,
            Verdict::Insufficient,
            "{bad_scope}"
        );
        assert_eq!(
            rows[1].decision.outcome,
            Verdict::Contradicted,
            "{bad_scope}"
        );
    }
}

#[test]
fn unified_startup_keeps_growth_and_skew_separate_from_the_components() {
    let (manifest, _, lines) = unified_case();
    let Some(Line::Launch(mut launch)) = lines[0].line.clone() else {
        unreachable!()
    };
    let evaluation = CandidateEvaluation {
        raw_accelerator_bytes: Some(GPU),
        direct_host_prediction: true,
        pools: vec![CandidatePoolEstimate {
            kind: CapacityPoolKind::Host,
            raw_bytes: SYNCHRONIZED,
            demand_bytes: DEMAND,
            allowance_delta_bytes: i128::from(DEMAND - SYNCHRONIZED),
        }],
        candidate_digest: String::new(),
        projection: None,
    };
    let startup = launch.startup.as_mut().unwrap();
    startup.duration_ms = 10;
    let peak = recorder_peak(&[GPU], SYNCHRONIZED - GPU, Some(CONSERVATIVE), false);
    startup.start_peak = Some(peak);
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[0].coverage, StartupCoverage::FullySampled);
    assert_eq!(
        rows[0].decision.reason.as_deref(),
        Some("observed startup demand shortfall of 40218624 bytes")
    );

    let startup = launch.startup.as_mut().unwrap();
    startup
        .start_peak
        .as_mut()
        .unwrap()
        .read_quality
        .as_mut()
        .unwrap()
        .max_synchronized_skew_ms = Some(manifest.maximum_skew_ms + 1);
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[0].decision.outcome, Verdict::Insufficient);
    assert_eq!(
        rows[0]
            .observed
            .iter()
            .map(|o| o.source)
            .collect::<Vec<_>>(),
        ["host-bytes", "accelerator-bytes"]
    );

    let startup = launch.startup.as_mut().unwrap();
    startup
        .start_peak
        .as_mut()
        .unwrap()
        .read_quality
        .as_mut()
        .unwrap()
        .max_synchronized_skew_ms = Some(2);
    startup.start_peak.as_mut().unwrap().coverage = None;
    launch.eligibility.as_mut().unwrap().source = LaunchSource::Deployment.into();
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[0].decision.outcome, Verdict::Insufficient);
    assert!(
        rows[0]
            .observed
            .iter()
            .all(|o| o.source != "host-used-increase")
    );
}

#[test]
fn startup_uses_a_process_tree_once_without_a_synchronized_skew() {
    let (mut manifest, _, _) = unified_case();
    let (mut launch, mut evaluation) = dedicated_startup();
    launch.machine.as_mut().unwrap().gpus[0].memory_architecture =
        MemoryArchitecture::Unified.into();
    evaluation.pools.remove(0);
    evaluation.direct_host_prediction = false;
    manifest.memory_method = MemoryMethod {
        gpu_scope: AttributedScope::ProcessTree.into(),
        gpu_source: GpuMemorySource::RuntimeReported.into(),
        host: HostMemoryMethod::NotApplicable.into(),
    };
    let startup = launch.startup.as_mut().unwrap();
    let peak = startup.start_peak.as_mut().unwrap();
    let footprint = MemoryReading {
        total_bytes: Some(70),
        ..Default::default()
    };
    let quality = peak.read_quality.as_mut().unwrap();
    quality.max_synchronized_skew_ms = None;
    quality
        .pools
        .retain(|p| p.quantity() == MemoryQuantity::Total);
    quality.pools[0].method = Some(manifest.memory_method);
    peak.highest = Some(footprint.clone());
    startup.ready = Some(footprint);
    startup.ready_memory_method = Some(manifest.memory_method);
    startup.ready_acquisition = Some(span(9, 20));
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[0].coverage, StartupCoverage::FullySampled);
    assert_eq!(rows[0].observed.len(), 1);
    assert_eq!(rows[0].observed[0].bytes, 70);
    assert_eq!(rows[0].ready_decision.outcome, Verdict::Insufficient);
    launch.startup.as_mut().unwrap().ready_acquisition = Some(span(10, 20));
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[0].ready_decision.outcome, Verdict::Passed);
    assert_eq!(rows[0].ready[0].source, "process-tree-footprint");
}
#[test]
fn startup_replays_the_shared_sampler_at_an_ordinary_fractional_ready_boundary() {
    use std::time::Duration;

    use crate::hardware::memory_reading::{Acquisition, HostScope, ReadingGpu, ScheduledPeak};

    let (manifest, _, _) = unified_case();
    let (mut launch, evaluation) = dedicated_startup();
    let gpu = ReadingGpu {
        device_id: "gpu0".into(),
        unified: false,
    };
    let ms = Duration::from_millis;
    let reading = |bytes| {
        Acquisition::fixture(MemoryReading {
            gpus: vec![GpuReading {
                bytes,
                ..Default::default()
            }],
            host_bytes: Some(70),
            total_bytes: Some(bytes + 70),
            ..Default::default()
        })
    };
    let mut sampler = ScheduledPeak::new(&[gpu], HostScope::Separate, false, ms(0), ms(10));
    sampler.add(ms(0), ms(2), None, &reading(100));
    sampler.add(ms(10), ms(12), None, &reading(100));
    let (peak, bounds) = sampler.finish(ms(20) + Duration::from_micros(500));
    let record = launch.startup.as_mut().unwrap();
    record.duration_ms = 20;
    record.start_peak = Some(peak);
    record.ready_acquisition = Some(span(20, 23));
    record.evidence = Some(StartupEvidence {
        bounds,
        ..Default::default()
    });
    let pools = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(pools[0].missing_span, Some(span(20, 20)));
    assert_eq!(pools[0].decision.outcome, Verdict::Insufficient);

    let record = launch.startup.as_mut().unwrap();
    record.evidence.as_mut().unwrap().bounds.push(StartupBound {
        quantity: MemoryQuantity::Host.into(),
        scope: StartupBoundScope::WorkloadHost.into(),
        method: StartupBoundMethod::CgroupChargeHighWater.into(),
        upper_bytes: Some(79),
        span: Some(span(3, 20)),
        ..Default::default()
    });
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[1].decision.outcome, Verdict::Insufficient);
    launch
        .startup
        .as_mut()
        .unwrap()
        .evidence
        .as_mut()
        .unwrap()
        .bounds[0]
        .span = Some(span(3, 21));
    let rows = startup::judge(&manifest, &launch, &evaluation);
    assert_eq!(rows[1].missing_span, Some(span(20, 20)));
    assert_eq!(rows[1].coverage, StartupCoverage::SampledWithEnclosedGaps);
}
fn dedicated_startup() -> (LaunchLine, CandidateEvaluation) {
    let mut launch = fixture::launch(CapacityPolicy::Total, None);
    launch.eligibility = Some(Eligibility {
        source: LaunchSource::Deployment.into(),
        ..Default::default()
    });
    launch.startup = Some(Startup {
        outcome: StartupOutcome::Ready.into(),
        duration_ms: 10,
        start_peak: Some(recorder_peak(&[100], 70, None, true)),
        ..Default::default()
    });
    let evaluation = CandidateEvaluation {
        candidate_digest: String::new(),
        raw_accelerator_bytes: Some(100),
        direct_host_prediction: true,
        pools: vec![
            CandidatePoolEstimate {
                kind: CapacityPoolKind::Device,
                raw_bytes: 100,
                demand_bytes: 110,
                allowance_delta_bytes: 10,
            },
            CandidatePoolEstimate {
                kind: CapacityPoolKind::Host,
                raw_bytes: 70,
                demand_bytes: 80,
                allowance_delta_bytes: 10,
            },
        ],
        projection: None,
    };
    (launch, evaluation)
}

fn recorder_peak(gpus: &[u64], host: u64, increase: Option<u64>, ordinary: bool) -> MemoryPeak {
    let mut peak = memory_peak(0, 10, gpus, host, gpus.iter().sum::<u64>() + host, increase);
    for pool in &mut peak.read_quality.as_mut().unwrap().pools {
        pool.longest_gap_ms = Some(8);
    }
    if ordinary {
        peak.coverage = None;
    }
    peak
}

fn span(start: u64, end: u64) -> LaunchTimeSpan {
    LaunchTimeSpan {
        start_since_launch_ms: Some(start),
        end_since_launch_ms: Some(end),
    }
}
#[test]
fn allowance_matches_work_and_source_not_elapsed_durations() {
    use dotcore_proto::dotcore::telemetry::record::v1::{ScenarioWork, TimingSource};

    let (training, holdout, candidate, mut lines) = allowance_case();
    let catalog = fixture::catalog();
    for (index, line) in lines.iter_mut().enumerate() {
        if let Some(Line::Memory(memory)) = &mut line.line {
            memory.scenario.as_mut().unwrap().work = Some(ScenarioWork {
                work_source: EngineFactSource::EngineMetric.into(),
                uncached_prompt_tokens: Some(6),
                timing_source: TimingSource::Engine.into(),
                prefill_ms: Some(5 + (index / 2) as u64 % 2),
                decode_ms: Some(9 + (index / 2) as u64 % 2),
                ..Default::default()
            });
        }
    }
    let compare = |lines: &[RecordLine]| {
        let result = super::check_strict_with_training(
            &catalog,
            &candidate,
            &holdout,
            Some(&training),
            lines,
        );
        result.evidence.cells[0].claims["allowance_support"].outcome
    };
    assert_eq!(compare(&lines), Verdict::Passed);
    for change_source in [false, true] {
        let mut lines = lines.clone();
        let Some(Line::Memory(memory)) = &mut lines[1].line else {
            unreachable!()
        };
        let work = memory.scenario.as_mut().unwrap().work.as_mut().unwrap();
        if change_source {
            work.work_source = EngineFactSource::EngineStatus.into();
        } else {
            work.uncached_prompt_tokens = Some(5);
        }
        assert_eq!(compare(&lines), Verdict::Insufficient);
    }
}

#[test]
fn allowance_checks_a_controlled_range_and_an_independent_holdout() {
    let (training, mut holdout, candidate, mut lines) = allowance_case();
    let catalog = fixture::catalog();
    let scored =
        super::check_strict_with_training(&catalog, &candidate, &holdout, Some(&training), &lines);
    let row = &scored.evidence.cells[0];
    assert_eq!(
        row.claims["allowance_support"].outcome,
        Verdict::Passed,
        "{:?}",
        row.claims
    );
    let range = row.allowance_range.as_ref().unwrap();
    assert_eq!(range.total_context_tokens, [16_384, 65_536]);
    assert_eq!(range.phases, ["whole_window"]);
    assert_eq!(range.local_slopes[0].delta_bytes, 100);
    assert_eq!(range.local_slopes[0].delta_total_context_tokens, 49_152);
    assert!(scored.evidence.passed());
    lines.reverse();
    let reversed =
        super::check_strict_with_training(&catalog, &candidate, &holdout, Some(&training), &lines);
    assert_eq!(
        serde_json::to_value(scored).unwrap(),
        serde_json::to_value(reversed).unwrap()
    );

    let mut outside = lines.clone();
    let entry = outside
        .iter_mut()
        .find(|line| line.record_id == "launch")
        .unwrap();
    let Line::Launch(launch) = entry.line.as_mut().unwrap() else {
        unreachable!()
    };
    let parameters = &mut launch.inputs.as_mut().unwrap().engine_parameter_values;
    set_reservation(parameters, 32_768);
    holdout.cells[0]
        .engine_parameter_values
        .clone_from(parameters);
    let extrapolated = super::check_strict_with_training(
        &catalog,
        &candidate,
        &holdout,
        Some(&training),
        &outside,
    );
    assert_eq!(
        extrapolated.evidence.cells[0].claims["allowance_support"].outcome,
        Verdict::Insufficient
    );
    assert!(extrapolated.evidence.cells[0].allowance_range.is_some());
}

#[test]
fn allowance_keeps_missing_contrasts_and_incomplete_or_unsafe_attempts_visible() {
    let (mut training, holdout, candidate, mut lines) = allowance_case();
    let catalog = fixture::catalog();
    let compare = |training: &EvidenceManifest,
                   holdout: &EvidenceManifest,
                   lines: &[RecordLine]| {
        let evaluated =
            super::check_strict_with_training(&catalog, &candidate, holdout, Some(training), lines);
        assert!(!evaluated.evidence.passed());
        evaluated
            .evidence
            .cells
            .into_iter()
            .next()
            .unwrap()
            .claims
            .remove("allowance_support")
            .unwrap()
    };
    let missing = compare(&training, &holdout, &lines[1..]);
    assert_eq!(missing.outcome, Verdict::Insufficient);
    assert!(
        missing
            .reason
            .unwrap()
            .contains("every declared training cell")
    );

    let Line::Memory(memory) = lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    memory
        .peak
        .as_mut()
        .unwrap()
        .read_quality
        .as_mut()
        .unwrap()
        .pools
        .retain(|p| p.quantity() != MemoryQuantity::Total);
    let incomplete = compare(&training, &holdout, &lines);
    assert_eq!(incomplete.outcome, Verdict::Insufficient);
    assert!(incomplete.reason.unwrap().contains("coverage"));
    let Line::Memory(memory) = lines[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    memory
        .peak
        .as_mut()
        .unwrap()
        .highest
        .as_mut()
        .unwrap()
        .host_used_increase_bytes = Some(CONSERVATIVE);
    let overrun = compare(&training, &holdout, &lines);
    assert_eq!(overrun.outcome, Verdict::Contradicted);
    assert!(overrun.reason.unwrap().contains("40218624"));

    let mut holdout = holdout;
    let another_start = &mut training.cells[1].attempt.as_mut().unwrap().launch_key;
    another_start.deployment_id = holdout.cells[0]
        .attempt
        .as_ref()
        .unwrap()
        .launch_key
        .deployment_id
        .clone();
    another_start.engine_start += 1;
    holdout.training_manifest_digest = Some(training.digest().unwrap());
    let reused = compare(&training, &holdout, &lines);
    assert_eq!(reused.outcome, Verdict::Insufficient);
    assert!(
        reused
            .reason
            .unwrap()
            .contains("reuses a record ID or deployment generation")
    );

    let (mut training, mut holdout, candidate, mut lines) = allowance_case();
    let Line::Launch(launch) = lines[2].line.as_mut().unwrap() else {
        unreachable!()
    };
    let parameters = &mut launch.inputs.as_mut().unwrap().engine_parameter_values;
    parameters
        .iter_mut()
        .find(|p| p.parameter_id == "prompt-cache-memory-mib")
        .unwrap()
        .value = Some(
        dotcore_proto::dotcore::telemetry::record::v1::parameter_value::Value::UnsignedInteger(1),
    );
    training.cells[1]
        .engine_parameter_values
        .clone_from(parameters);
    holdout.training_manifest_digest = Some(training.digest().unwrap());
    let changed =
        super::check_strict_with_training(&catalog, &candidate, &holdout, Some(&training), &lines);
    assert_eq!(
        changed.evidence.cells[0].claims["allowance_support"].outcome,
        Verdict::Insufficient
    );
    assert!(
        changed.evidence.cells[0].claims["allowance_support"]
            .reason
            .as_deref()
            .unwrap()
            .contains("missing contrast")
    );
}

#[test]
fn allowance_cannot_infer_missing_applied_settings_or_unified_host_demand() {
    let (training, mut holdout, mut candidate, lines) = allowance_case();
    let catalog = fixture::catalog();
    holdout.cells[0]
        .applied_settings
        .insert(super::AppliedSetting::StrataPrefillChunkTokens, 128);
    let report =
        super::check_strict_with_training(&catalog, &candidate, &holdout, Some(&training), &lines);
    let row = &report.evidence.cells[0];
    assert_eq!(
        row.claims["allowance_support"].outcome,
        Verdict::Insufficient
    );
    assert!(
        row.selection
            .reason
            .as_deref()
            .unwrap()
            .contains("was not observed")
    );

    holdout.cells[0].applied_settings.clear();
    candidate.sizing.accelerator_memory.equation = DEMAND.to_string();
    candidate.sizing.accelerator_memory.allowance = None;
    candidate.sizing.host_memory = None;
    holdout.candidate_digest = Some(candidate.digest().unwrap());
    let report =
        super::check_strict_with_training(&catalog, &candidate, &holdout, Some(&training), &lines);
    let row = &report.evidence.cells[0];
    assert_eq!(
        row.claims["allowance_support"].outcome,
        Verdict::Insufficient
    );
    assert!(row.candidate.is_none());
    assert!(
        row.claims["candidate"]
            .reason
            .as_deref()
            .unwrap()
            .contains("unified NVIDIA requires a direct host prediction")
    );
}

fn allowance_case() -> (
    EvidenceManifest,
    EvidenceManifest,
    SizingCandidate,
    Vec<RecordLine>,
) {
    let (mut training, candidate, mut base) = unified_case();
    let Line::Memory(memory) = base[1].line.as_mut().unwrap() else {
        unreachable!()
    };
    memory
        .peak
        .as_mut()
        .unwrap()
        .highest
        .as_mut()
        .unwrap()
        .host_used_increase_bytes = Some(SYNCHRONIZED + 1_000);
    let mut holdout: EvidenceManifest =
        serde_json::from_value(serde_json::to_value(&training).unwrap()).unwrap();
    holdout.cells[0].id = "holdout".into();
    holdout.cells[0].claims.allowance_support = true;
    training.cells.clear();
    training.candidate_digest = None;
    let mut lines = Vec::new();
    for (id, context, delta) in [("small", 4096, 0), ("large", 16384, 100)] {
        let (mut endpoint, _, _) = unified_case();
        let mut cell = endpoint.cells.pop().unwrap();
        cell.id = id.into();
        cell.claims = RequiredClaims::default();
        set_reservation(&mut cell.engine_parameter_values, context);
        let attempt = cell.attempt.as_mut().unwrap();
        attempt.launch_key.deployment_id = id.into();
        attempt.launch_record_id = format!("{id}-launch");
        attempt.scenario.as_mut().unwrap().record_id = format!("{id}-scenario");
        let mut pair = base.clone();
        pair[0].record_id.clone_from(&attempt.launch_record_id);
        pair[1]
            .record_id
            .clone_from(&attempt.scenario.as_ref().unwrap().record_id);
        pair.iter_mut()
            .for_each(|line| line.key = Some(attempt.launch_key.clone()));
        let Line::Launch(launch) = pair[0].line.as_mut().unwrap() else {
            unreachable!()
        };
        launch
            .inputs
            .as_mut()
            .unwrap()
            .engine_parameter_values
            .clone_from(&cell.engine_parameter_values);
        let Line::Memory(memory) = pair[1].line.as_mut().unwrap() else {
            unreachable!()
        };
        *memory
            .peak
            .as_mut()
            .unwrap()
            .highest
            .as_mut()
            .unwrap()
            .host_used_increase_bytes
            .as_mut()
            .unwrap() += delta;
        lines.extend(pair);
        training.cells.push(cell);
    }
    holdout.training_manifest_digest = Some(training.digest().unwrap());
    lines.extend(base);
    (training, holdout, candidate, lines)
}

fn set_reservation(
    parameters: &mut [dotcore_proto::dotcore::telemetry::record::v1::ParameterValue],
    per_request: u64,
) {
    use dotcore_proto::dotcore::telemetry::record::v1::parameter_value::Value;
    for parameter in parameters {
        let value = match parameter.parameter_id.as_str() {
            "context-per-request" => per_request,
            "total-context" => per_request * 4,
            _ => continue,
        };
        parameter.value = Some(Value::UnsignedInteger(value));
    }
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
        training_manifest_digest: None,
        cells: vec![ExpectedCell {
            id: "synthetic-strata-64k-arithmetic".into(),
            attempt: Some(CellAttempt {
                launch_key: key.clone(),
                launch_record_id: "launch".into(),
                scenario: Some(ScenarioIdentity {
                    record_id: "scenario".into(),
                    number: 1,
                }),
                serving_record_ids: Vec::new(),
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
        longest_gap_ms: Some(if count == 1 { 8 } else { 10 }),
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
