use std::sync::atomic::{AtomicUsize, Ordering};

use dotcore_domain::{
    SiteNodeId,
    clock::VirtualClock,
    hardware_observation::{
        AcceleratorProcessObservation, AcceleratorSample, AcceleratorVendorProcessObservation,
        AcceleratorVendorProcessResult, HardwareSample, HostMemorySample, NodeHardwareObservation,
    },
    real_time,
};
use dotcore_proto::dotcore::{
    catalog::v1::{OciPlatform, StorageBinding, StorageKind, StoragePlacement},
    model::v1::{
        ModelDeploymentDesiredState, StartedContext as DeploymentStartedContext,
        model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
    },
    observation::v1::{
        AcceleratorFactsSet, AcceleratorObservation, AcceleratorVendor, HostObservation,
        ObservationUnavailable,
    },
    telemetry::record::v1::{
        ContextValueSource, GpuMemorySource, GpuReading, HostMemoryMethod, LaunchInputs,
        LaunchTimeSpan, MemoryMethod, MemoryMode, MemoryPeak, MemoryQuantity, MemoryReadQuality,
        MemoryReading, OptionValues, ParameterValue, ReadGapReason, StartupBound,
        StartupBoundMethod, StartupBoundScope, StartupEvidence, Stop, StopReason, VllmFigures,
        parameter_value,
    },
};
use dotcore_runtime::{
    HostMemory, ProcessMemory, ProcessMemoryObservation, ProcessMemoryUnavailable,
    RuntimeBackendId, WorkloadCorrelation,
};
use dotcore_site::node::hardware_inventory::{
    HardwareInventoryEntry, HardwareInventoryPublisher, HardwareInventorySource,
};

use super::*;
use crate::model::realizer::accelerator_memory::{
    AcceleratorAttribution, RuntimeMemoryReading,
    tests::{identity, process, target, timestamp},
};

const MIB: u64 = 1024 * 1024;

const HOUR: Duration = Duration::from_secs(60 * 60);

/// 2026-12-16 23:59:00 UTC.
const T0_SECONDS: u64 = 1_797_465_540;

#[tokio::test]
async fn learning_a_root_does_not_retroactively_attribute_an_earlier_read() {
    let node = Node::new(None);
    let records = node.records();
    let mut unknown = engine(41, 700);
    unknown.host_process = None;
    node.set_engine((41, 700), 4_000, 500);
    records.started(node.mark(), &desired(), &docker_target(), &unknown);
    node.reading(1).await;
    real_time::bound(Duration::from_secs(4), node.clock.next_wake())
        .await
        .expect("unattributed pass");
    records.observed(
        &node.collection(),
        &desired(),
        &docker_target(),
        &engine(41, 700),
    );
    node.set_engine((41, 700), 1_500, 100);
    node.advance(Duration::from_millis(250));
    node.reading(2).await;
    real_time::bound(Duration::from_secs(4), node.clock.next_wake())
        .await
        .expect("attributed pass");
    node.advance(Duration::from_millis(1));
    records.ready("deployment", None, no_figures);
    let lines = node.lines(1).await;
    let Some(Line::Launch(line)) = &lines[0].0.line else {
        panic!()
    };
    let peak = line.startup.as_ref().unwrap().start_peak.as_ref().unwrap();
    assert_eq!(peak.highest, Some(reading(1_500, 100)));
    assert_eq!(peak.reading_count, 1);
    assert_eq!(line.workload_instance_id, "workload-a#41-700");
    for pool in &peak.read_quality.as_ref().unwrap().pools {
        assert_eq!(pool.first_usable_offset_ms, Some(250));
        assert_eq!(pool.missed_slots, Some(1));
        assert!(pool.gaps().any(|gap| gap == ReadGapReason::IdentityPending));
    }
}

#[tokio::test]
async fn a_replacement_during_a_ready_read_cannot_supply_the_previous_launch() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    let (release, gate) = oneshot::channel();
    *node.port.block.lock().unwrap() = Some(gate);
    node.advance(Duration::from_millis(20));
    records.ready("deployment", None, no_figures);
    node.reading(2).await;
    node.set_engine((41, 701), 3_000, 250);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 701));
    node.reading(3).await;
    records.ready("deployment", None, no_figures);
    release.send(()).unwrap();
    let mut lines = node.launches(2).await;
    lines.sort_by_key(|(line, _)| line.key.as_ref().unwrap().engine_start);
    let [first, second] = lines.as_slice() else {
        panic!()
    };
    assert_eq!(
        (first.0.key.clone(), second.0.key.clone()),
        (Some(key(1)), Some(key(2)))
    );
    let Some(Line::Launch(first)) = &first.0.line else {
        panic!()
    };
    let Some(Line::Launch(second)) = &second.0.line else {
        panic!()
    };
    assert_eq!(first.startup.as_ref().unwrap().ready, None);
    assert_eq!(first.startup.as_ref().unwrap().ready_acquisition, None);
    assert_eq!(
        second.startup.as_ref().unwrap().ready,
        Some(reading(3_000, 250))
    );
}

#[tokio::test]
async fn a_read_in_flight_at_ready_or_stop_cannot_supply_either_peak() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 3_000, 250);
    let (release, gate) = oneshot::channel();
    *node.port.block.lock().unwrap() = Some(gate);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    node.advance(Duration::from_millis(150));
    records.ready("deployment", None, no_figures);
    node.set_engine((41, 700), 1_000, 100);
    node.advance(Duration::from_millis(50));
    release.send(()).unwrap();
    let lines = node.lines(1).await;
    let Some(Line::Launch(line)) = &lines[0].0.line else {
        panic!()
    };
    let startup = line.startup.as_ref().unwrap();
    assert_eq!(startup.duration_ms, 150);
    let [device] = startup.evidence.as_ref().unwrap().bounds.as_slice() else {
        panic!("pre-Ready device read")
    };
    assert_eq!(device.upper_bytes, Some(4_000 * MIB));
    assert_eq!(device.missed_sample_slots, Some(0));
    let peak = startup.start_peak.as_ref().unwrap();
    assert_eq!(peak.highest, None);
    assert_eq!(peak.read_quality.as_ref().unwrap().attempted_reads, Some(1));
    assert_eq!(startup.ready, Some(reading(1_000, 100)));
    assert_eq!(
        startup.ready_acquisition.unwrap().start_since_launch_ms,
        Some(200)
    );

    let (release, gate) = oneshot::channel();
    *node.port.block.lock().unwrap() = Some(gate);
    node.set_engine((41, 700), 3_000, 250);
    node.advance(HOUR - Duration::from_millis(100));
    node.reading(3).await;
    records.ended("deployment", LaunchEnd::Stopped, None);
    node.advance(Duration::from_millis(100));
    release.send(()).unwrap();
    let lines = node.lines(3).await;
    let hours = memory_lines(&lines);
    let [(_, stop)] = hours.as_slice() else {
        panic!("only the original hour")
    };
    assert_eq!(stop.stop.as_ref().unwrap().since_ready_ms, Some(3_599_950));
    let peak = stop.peak.as_ref().unwrap();
    assert_eq!(peak.highest, Some(reading(1_000, 100)));
    assert_eq!(peak.read_quality.as_ref().unwrap().attempted_reads, Some(2));
}

#[tokio::test]
async fn skew_keeps_components_without_inventing_a_simultaneous_peak() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 3_000, 250);
    let (release, gate) = oneshot::channel();
    *node.port.block.lock().unwrap() = Some(gate);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    node.advance(Duration::from_millis(301));
    release.send(()).unwrap();
    real_time::bound(Duration::from_secs(4), node.clock.next_wake())
        .await
        .expect("pass recorded");
    node.advance(Duration::from_millis(1));
    records.ready("deployment", None, no_figures);
    let lines = node.lines(1).await;
    let Some(Line::Launch(line)) = &lines[0].0.line else {
        panic!()
    };
    let peak = line.startup.as_ref().unwrap().start_peak.as_ref().unwrap();
    let highest = peak.highest.as_ref().unwrap();
    assert_eq!(highest.gpus[0].bytes, 3_000 * MIB);
    assert_eq!(highest.host_bytes, Some(250 * MIB));
    assert_eq!(highest.total_bytes, None);
    assert_eq!(peak.reading_count, 0);
    let quality = peak.read_quality.as_ref().unwrap();
    assert_eq!(quality.max_synchronized_skew_ms, None);
    let [gpu, host, total] = quality.pools.as_slice() else {
        panic!()
    };
    assert_eq!((gpu.late_reads, host.late_reads), (Some(1), Some(1)));
    assert_eq!(total.missed_slots, Some(2));
    assert!(total.gaps().any(|reason| reason == ReadGapReason::Skew));
}

fn method() -> MemoryMethod {
    MemoryMethod {
        host: HostMemoryMethod::CgroupChargedLessPageCache.into(),
        gpu_scope: AttributedScope::Accelerator.into(),
        gpu_source: GpuMemorySource::ProcessObservations.into(),
    }
}

fn start_evidence(last: u64) -> StartupEvidence {
    StartupEvidence {
        bounds: vec![StartupBound {
            quantity: MemoryQuantity::Gpu.into(),
            gpu_index: Some(0),
            scope: StartupBoundScope::DedicatedDevice.into(),
            method: StartupBoundMethod::SampledDeviceUsed.into(),
            span: Some(LaunchTimeSpan {
                start_since_launch_ms: Some(0),
                end_since_launch_ms: Some(last),
            }),
            upper_bytes: Some(4_000 * MIB),
            missed_sample_slots: Some(0),
            samples: None,
        }],
        ..Default::default()
    }
}

fn start_quality(last: u64) -> MemoryReadQuality {
    let mut quality = no_start_reads();
    quality.attempted_reads = Some(2);
    quality.max_synchronized_skew_ms = Some(0);
    for pool in &mut quality.pools {
        pool.method = Some(match pool.quantity() {
            MemoryQuantity::Host => MemoryMethod {
                host: method().host,
                ..Default::default()
            },
            MemoryQuantity::Gpu => MemoryMethod {
                host: 0,
                ..method()
            },
            MemoryQuantity::Total => method(),
            _ => unreachable!(),
        });
        pool.usable_reads = Some(2);
        pool.missed_slots = Some(0);
        pool.first_usable_offset_ms = Some(0);
        pool.last_usable_offset_ms = Some(last);
        pool.longest_gap_ms = Some(last);
        pool.gaps.clear();
        pool.first_missed_offset_ms = None;
        pool.last_missed_end_offset_ms = None;
    }
    quality
}

fn no_start_reads() -> MemoryReadQuality {
    use dotcore_proto::dotcore::telemetry::record::v1::PoolReadQuality;
    MemoryReadQuality {
        attempted_reads: Some(0),
        max_synchronized_skew_ms: None,
        pools: [
            MemoryQuantity::Gpu,
            MemoryQuantity::Host,
            MemoryQuantity::Total,
        ]
        .into_iter()
        .map(|quantity| PoolReadQuality {
            quantity: quantity.into(),
            gpu_index: (quantity == MemoryQuantity::Gpu).then_some(0),
            usable_reads: Some(0),
            missed_slots: Some(2),
            late_reads: Some(0),
            gaps: vec![ReadGapReason::MissedOrLate.into()],
            first_missed_offset_ms: Some(0),
            last_missed_end_offset_ms: Some(300),
            ..Default::default()
        })
        .collect(),
    }
}

/// Check the hourly acquisition counts separately from the exact memory and stop payload.
fn checked_hours(
    lines: &[(RecordLine, String)],
    expected: &[(u32, u32, u32, bool)],
) -> Vec<(String, MemoryLine)> {
    let mut hours = memory_lines(lines);
    let observed = hours
        .iter_mut()
        .filter_map(|(_, line)| {
            let peak = line.peak.as_mut()?;
            let quality = peak.read_quality.take().expect("hourly sampling evidence");
            let [gpu, host, total] = quality.pools.as_slice() else {
                panic!("dedicated device and host")
            };
            assert_eq!(total.usable_reads, Some(peak.reading_count));
            assert_eq!(total.method, Some(method()));
            assert_eq!(gpu.usable_reads, quality.attempted_reads);
            assert_eq!(host.usable_reads, total.usable_reads);
            Some((
                quality.attempted_reads.unwrap(),
                total.usable_reads.unwrap(),
                total.missed_slots.unwrap(),
                total.gaps().any(|g| g == ReadGapReason::RecorderGap),
            ))
        })
        .collect::<Vec<_>>();
    assert_eq!(observed, expected);
    hours
}

#[tokio::test]
async fn delayed_ready_is_not_startup_and_an_hour_crossing_pass_is_not_a_peak() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);
    let mark = node.mark();
    node.advance(Duration::from_millis(600));
    records.started(mark, &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    node.advance(Duration::from_millis(50));
    node.set_engine((41, 700), 3_000, 150);
    let (release, gate) = oneshot::channel();
    *node.port.block.lock().unwrap() = Some(gate);
    records.ready("deployment", None, no_figures);
    node.reading(2).await;
    node.advance(Duration::from_millis(20));
    release.send(()).unwrap();
    let lines = node.lines(1).await;
    let Some(Line::Launch(line)) = &lines[0].0.line else {
        panic!()
    };
    let startup = line.startup.as_ref().unwrap();
    assert_eq!(startup.duration_ms, 650);
    let peak = startup.start_peak.as_ref().unwrap();
    assert_eq!(peak.highest, Some(reading(1_000, 100)));
    assert_eq!(peak.highest_total_offset_ms, 600);
    let quality = peak.read_quality.as_ref().unwrap();
    assert_eq!(quality.attempted_reads, Some(1));
    for pool in &quality.pools {
        assert_eq!(pool.missed_slots, Some(2));
        assert_eq!(pool.first_usable_offset_ms, Some(600));
    }
    assert_eq!(startup.ready, Some(reading(3_000, 150)));
    assert_eq!(
        startup.ready_acquisition,
        Some(LaunchTimeSpan {
            start_since_launch_ms: Some(650),
            end_since_launch_ms: Some(670),
        })
    );
    assert_eq!(startup.ready_memory_method, line.memory_method);

    node.set_engine((41, 700), 4_000, 250);
    let (release, gate) = oneshot::channel();
    *node.port.block.lock().unwrap() = Some(gate);
    node.advance(HOUR - Duration::from_millis(30));
    node.reading(3).await;
    node.advance(Duration::from_millis(20));
    release.send(()).unwrap();
    let lines = node.lines(3).await;
    let hours = memory_lines(&lines);
    let first = hours[0].1.peak.as_ref().unwrap();
    assert_eq!(first.highest, Some(reading(3_000, 150)));
    assert_eq!(first.highest_total_offset_ms, 20);
    assert_eq!(
        first.read_quality.as_ref().unwrap().attempted_reads,
        Some(2)
    );
    records.ended("deployment", LaunchEnd::Stopped, None);
    let lines = node.lines(4).await;
    let hours = memory_lines(&lines);
    assert_eq!(hours[1].1.hour_since_ready, 1);
    assert!(
        hours[1]
            .1
            .peak
            .as_ref()
            .is_none_or(|peak| peak.highest.is_none())
    );
}

#[tokio::test]
async fn a_reused_process_loses_attribution_and_mixed_methods_do_not_get_one_label() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.completed_reading(1).await;
    *node.port.process.lock().unwrap() = Some(identity("node-a", 41, 701));
    *node.port.host.lock().unwrap() = Some(9_000 * MIB);
    node.advance(Duration::from_millis(250));
    node.completed_reading(2).await;
    node.set_engine((41, 700), 1_500, 150);
    node.port.estimate.store(true, Ordering::SeqCst);
    node.advance(Duration::from_millis(250));
    node.completed_reading(3).await;
    node.advance(Duration::from_millis(10));
    records.ready("deployment", None, no_figures);
    let lines = node.lines(1).await;
    let Some(Line::Launch(line)) = &lines[0].0.line else {
        panic!()
    };
    let peak = line.startup.as_ref().unwrap().start_peak.as_ref().unwrap();
    assert_eq!(peak.reading_count, 2);
    assert_eq!(peak.highest.as_ref().unwrap().host_bytes, Some(150 * MIB));
    let quality = peak.read_quality.as_ref().unwrap();
    assert_eq!(quality.attempted_reads, Some(3));
    for pool in &quality.pools {
        assert!(pool.gaps().any(|gap| gap == ReadGapReason::OwnershipLost));
        if pool.quantity() != MemoryQuantity::Gpu {
            assert_eq!(pool.method, None);
            assert!(pool.gaps().any(|gap| gap == ReadGapReason::MethodChanged));
        }
    }
    assert_eq!(line.memory_method, None);
}

#[tokio::test]
async fn a_ready_start_keeps_its_start_peak_above_the_ready_reading() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.completed_reading(1).await;
    node.set_engine((41, 700), 3_000, 200);
    node.advance(Duration::from_millis(250));
    node.completed_reading(2).await;
    node.set_engine((41, 700), 2_000, 150);
    node.advance(Duration::from_millis(100));
    records.ready("deployment", Some(context(32_768, 8_192)), no_figures);
    let mut lines = node.lines(1).await;
    check_diagnostics(&mut lines[0].0, 2, Extraction::Unsupported);

    let (record_id, day) = (lines[0].0.record_id.clone(), lines[0].1.clone());
    assert_eq!(day, "2026-12-16");
    assert_eq!(
        lines[0].0,
        RecordLine {
            record_id,
            key: Some(key(1)),
            line: Some(Line::Launch(LaunchLine {
                started_at_unix_ms: Some(T0_SECONDS * 1_000),
                eligibility: Some(Eligibility {
                    source: LaunchSource::Deployment.into(),
                    // The test snapshot names no catalog source, which is never the master.
                    catalog_origin: CatalogOrigin::Unspecified.into(),
                    simulated: false,
                }),
                build: Some(Build {
                    node_revision: String::new(),
                    development_build: true,
                    catalog_revision: String::new(),
                }),
                inputs: Some(inputs()),
                machine: Some(machine()),
                memory_method: Some(MemoryMethod {
                    host: HostMemoryMethod::CgroupChargedLessPageCache.into(),
                    gpu_scope: AttributedScope::Accelerator.into(),
                    gpu_source: GpuMemorySource::ProcessObservations.into()
                }),
                startup: Some(Startup {
                    outcome: StartupOutcome::Ready.into(),
                    duration_ms: 350,
                    start_peak: Some(MemoryPeak {
                        coverage: None,
                        highest: Some(MemoryReading {
                            gpus: vec![GpuReading {
                                bytes: 3_000 * MIB,
                                others_bytes: Some(500 * MIB),
                                device_used_bytes: Some(4_000 * MIB),
                            }],
                            host_bytes: Some(200 * MIB),
                            total_bytes: Some(3_200 * MIB),
                            host_used_increase_bytes: None,
                            // Host used is 24,000 MiB at every reading.
                            others_host_bytes: Some(23_900 * MIB),
                        }),
                        highest_total_offset_ms: 250,
                        reading_count: 2,
                        interval_ms: 250,
                        read_quality: Some(start_quality(250)),
                    }),
                    ready: Some(reading(2_000, 150)),
                    evidence: Some(start_evidence(250)),
                    ready_acquisition: Some(LaunchTimeSpan {
                        start_since_launch_ms: Some(350),
                        end_since_launch_ms: Some(350)
                    }),
                    ready_memory_method: Some(method()),
                    started_context: Some(StartedContext {
                        total_context_tokens: Some(32_768),
                        context_tokens_per_request: Some(8_192),
                        ..StartedContext::default()
                    }),
                    failure: None,
                    engine_figures: None,
                }),
                development: None,
                workload_instance_id: "workload-a#41-700".to_owned(),
            })),
        }
    );
    assert_eq!(
        records.identity("deployment", 3),
        Some(LaunchIdentity {
            key: key(1),
            ready_at: Some(t0() + Duration::from_millis(350)),
        })
    );
}

#[tokio::test]
async fn an_engine_that_ends_right_after_ready_is_recorded_ready() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    // Both signals wait for the task, as when a reading or the disk load is slow.
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.advance(Duration::from_millis(300));
    records.ready("deployment", Some(context(32_768, 8_192)), no_figures);
    records.ended(
        "deployment",
        LaunchEnd::Exited {
            exit_status: Some(137),
            refusal: None,
            out_of_memory_killed: false,
        },
        None,
    );
    let mut lines = node.lines(1).await;
    check_diagnostics(&mut lines[0].0, 0, Extraction::Unsupported);

    let Some(Line::Launch(launch)) = &lines[0].0.line else {
        panic!("launch line expected");
    };
    assert_eq!(
        launch.startup,
        Some(Startup {
            outcome: StartupOutcome::Ready.into(),
            duration_ms: 300,
            // The engine ended before any reading. Both due slots remain uncovered.
            start_peak: Some(MemoryPeak {
                interval_ms: 250,
                read_quality: Some(no_start_reads()),
                ..Default::default()
            }),
            evidence: Some(StartupEvidence::default()),
            ready: None,
            started_context: Some(StartedContext {
                total_context_tokens: Some(32_768),
                context_tokens_per_request: Some(8_192),
                ..StartedContext::default()
            }),
            failure: None,
            engine_figures: None,
            ..Startup::default()
        })
    );
}

#[tokio::test]
async fn native_settling_uses_only_the_returned_process_lifetime() {
    use dotcore_proto::dotcore::site::v1::{
        ModelRuntimeBinding, execution_target, model_runtime_binding,
    };

    for returned_token in [700, 701] {
        let node = Node::new(None);
        let records = node.records();
        let target = ExecutionTarget {
            runtime_binding: Some(execution_target::RuntimeBinding::ModelRuntime(
                ModelRuntimeBinding {
                    adapter: Some(model_runtime_binding::Adapter::NativeRuntime(
                        Default::default(),
                    )),
                },
            )),
            platform: Some(OciPlatform {
                operating_system: "darwin".to_owned(),
                architecture: "arm64".to_owned(),
                variant: None,
            }),
            ..target()
        };
        let mut observation = records.observe_start(node.collection(), &[], &target);
        observation.before_start();
        node.advance(Duration::from_millis(30));
        node.set_engine((41, 700), 0, 0);
        *node.port.footprint.lock().unwrap() = Some(3_000 * MIB);
        observation.workload_registered(&engine(41, 700).workload_id);
        real_time::bound(Duration::from_secs(4), node.clock.next_wake())
            .await
            .expect("process tree sampled during port settling");
        assert_eq!(node.port.reads.load(Ordering::SeqCst), 1);
        assert_eq!(records.identity("deployment", 3), None);

        node.advance(Duration::from_millis(120));
        node.set_engine((41, returned_token), 0, 0);
        *node.port.footprint.lock().unwrap() = Some(1_000 * MIB);
        records.started(
            observation.into_mark().unwrap(),
            &desired(),
            &target,
            &engine(41, returned_token),
        );
        records.ready("deployment", None, no_figures);

        let lines = node.launches(1).await;
        let Some(Line::Launch(line)) = &lines[0].0.line else {
            panic!("launch line expected")
        };
        let startup = line.startup.as_ref().unwrap();
        let peak = startup.start_peak.as_ref().unwrap();
        assert_eq!(
            startup.ready.as_ref().unwrap().total_bytes,
            Some(1_000 * MIB)
        );
        assert_eq!(startup.evidence.as_ref().unwrap().non_execution, None);
        if returned_token == 700 {
            assert_eq!(
                peak.highest.as_ref().unwrap().total_bytes,
                Some(3_000 * MIB)
            );
            assert_eq!(peak.highest_total_offset_ms, 30);
            assert_eq!(peak.reading_count, 1);
            let diagnostics = startup
                .evidence
                .as_ref()
                .unwrap()
                .diagnostics
                .as_ref()
                .unwrap();
            let [source] = diagnostics.sources.as_slice() else {
                panic!("runtime reader only")
            };
            assert_eq!(
                source.first_acquisition.unwrap().start_since_launch_ms,
                Some(30)
            );
            let returned = diagnostics
                .stages
                .iter()
                .find(|s| s.kind() == StartupStageKind::CreateReturned)
                .unwrap();
            assert_eq!(returned.span.unwrap().end_since_launch_ms, Some(150));
            assert_eq!(source.attempted_reads, Some(1));
            assert_eq!(source.completed_reads, Some(1));
            assert_eq!(source.skipped_slots, Some(0));
        } else {
            assert_eq!(peak.highest, None);
            assert_eq!(peak.reading_count, 0);
        }
    }
}

#[tokio::test]
async fn a_prompt_identity_pass_preserves_early_device_work_without_extra_slot_credit() {
    use dotcore_proto::dotcore::telemetry::record::v1::StartupReadSource;

    for (replacement, later, last, missed) in [
        (Some(4_000 * MIB), None, 138, 1),
        (None, Some(4_000 * MIB), 250, 0),
        (None, None, 1, 1),
    ] {
        let node = Node::new(None);
        let records = node.records();
        let target = docker_target();
        let mut observation = records.observe_start(node.collection(), &[], &target);
        wait("pre-start reader released", || {
            records.context.readers.hardware.available_permits() == 1
        })
        .await;
        node.set_engine((41, 700), 3_000, 250);
        node.memory.sample.lock().unwrap().accelerators[0].memory_used_bytes = Some(6_000 * MIB);
        let gate = Arc::new(BlockedSink::default());
        let release = ReleaseDisk(&gate);
        *node.memory.block.lock().unwrap() = Some(Arc::clone(&gate));
        observation.before_start();
        gate.blocked().await;
        node.advance(Duration::from_millis(1));
        drop(release);
        real_time::bound(Duration::from_secs(4), node.clock.next_wake())
            .await
            .expect("provisional device read");

        node.advance(Duration::from_millis(137));
        node.set_engine((41, 700), 1_000, 100);
        node.memory.sample.lock().unwrap().accelerators[0].memory_used_bytes = replacement;
        records.started(
            observation.into_mark().unwrap(),
            &desired(),
            &target,
            &engine(41, 700),
        );
        node.reading(3).await;
        real_time::bound(Duration::from_secs(4), node.clock.next_wake())
            .await
            .expect("verified identity pass");

        // Extra credit in slot zero must never hide a missing later slot.
        node.set_engine((41, 700), 500, 50);
        node.memory.sample.lock().unwrap().accelerators[0].memory_used_bytes = later;
        node.advance(Duration::from_millis(112));
        node.reading(4).await;
        real_time::bound(Duration::from_secs(4), node.clock.next_wake())
            .await
            .expect("next scheduled pass");
        node.advance(Duration::from_millis(1));
        records.ended("deployment", LaunchEnd::Stopped, None);
        let lines = node.launches(1).await;
        let Some(Line::Launch(launch)) = &lines[0].0.line else {
            panic!("launch expected")
        };
        let startup = launch.startup.as_ref().unwrap();
        let evidence = startup.evidence.as_ref().unwrap();
        let [device] = evidence.bounds.as_slice() else {
            panic!("one device bound")
        };
        assert_eq!(device.upper_bytes, Some(6_000 * MIB));
        assert_eq!(
            device.span,
            Some(LaunchTimeSpan {
                start_since_launch_ms: Some(1),
                end_since_launch_ms: Some(last)
            })
        );
        assert_eq!(device.missed_sample_slots, Some(missed));
        let sources = &evidence.diagnostics.as_ref().unwrap().sources;
        let hardware = sources
            .iter()
            .find(|s| s.source() == StartupReadSource::HardwareSnapshot)
            .unwrap();
        assert_eq!(
            hardware.first_acquisition,
            Some(LaunchTimeSpan {
                start_since_launch_ms: Some(0),
                end_since_launch_ms: Some(1)
            })
        );
        assert_eq!(hardware.attempted_reads, Some(3));
        assert_eq!(hardware.completed_reads, Some(3));
        assert_eq!(hardware.total_acquisition_us, Some(1_000));
        assert_eq!(hardware.max_acquisition_us, Some(1_000));
        assert_eq!(hardware.skipped_slots, Some(0));
        let runtime = sources
            .iter()
            .find(|s| s.source() == StartupReadSource::RuntimeProcess)
            .unwrap();
        assert_eq!(runtime.attempted_reads, Some(2));
        assert_eq!(runtime.skipped_slots, Some(0));
        let peak = startup.start_peak.as_ref().unwrap();
        assert_eq!(peak.reading_count, 2);
        assert_eq!(
            peak.highest.as_ref().unwrap().total_bytes,
            Some(1_100 * MIB)
        );
        assert_eq!(peak.highest_total_offset_ms, 138);
        let quality = peak.read_quality.as_ref().unwrap();
        assert_eq!(quality.attempted_reads, Some(2));
        for pool in &quality.pools {
            assert_eq!(pool.usable_reads, Some(2));
            assert_eq!(pool.missed_slots, Some(0));
        }
    }
}

#[tokio::test]
async fn a_device_read_before_runtime_return_is_not_attributed_to_the_later_root() {
    let node = Node::new(None);
    let records = node.records();
    let mut observation = records.observe_start(node.collection(), &[], &docker_target());
    wait("pre-start reader released", || {
        records.context.readers.hardware.available_permits() == 1
    })
    .await;
    node.set_engine((41, 700), 3_000, 250);
    node.memory.sample.lock().unwrap().accelerators[0].memory_used_bytes = Some(6_000 * MIB);
    observation.before_start();
    real_time::bound(Duration::from_secs(4), node.clock.next_wake())
        .await
        .expect("device pass before runtime return");

    // The runtime only names the process when it returns. Its earlier row is not proof of ownership.
    node.advance(Duration::from_millis(100));
    node.set_engine((41, 700), 1_000, 100);
    records.started(
        observation.into_mark().unwrap(),
        &desired(),
        &docker_target(),
        &engine(41, 700),
    );
    records.ready("deployment", None, no_figures);
    let lines = node.launches(1).await;
    let Some(Line::Launch(line)) = &lines[0].0.line else {
        panic!("launch line expected")
    };
    let startup = line.startup.as_ref().unwrap();
    assert_eq!(startup.start_peak.as_ref().unwrap().highest, None);
    assert_eq!(startup.ready, Some(reading(1_000, 100)));
    let [device] = startup.evidence.as_ref().unwrap().bounds.as_slice() else {
        panic!("one device observation before runtime return")
    };
    assert_eq!(device.scope(), StartupBoundScope::DedicatedDevice);
    assert_eq!(device.upper_bytes, Some(6_000 * MIB));
}

#[tokio::test]
async fn a_failed_number_reservation_never_publishes_a_launch() {
    let directory = crate::test_support::canonical_tempdir().unwrap();
    let path = directory.path().join("telemetry");
    std::fs::write(&path, b"not a directory").unwrap();
    let node = Node::new(Some(file_sink(&path)));
    let records = node.records();
    let announced = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&announced);
    records.register_change_observer(Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
    }));
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    records.ready("deployment", None, no_figures);
    node.finished(&records, 1).await;
    assert_eq!(records.identity("deployment", 3), None);
    assert_eq!(announced.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ready_and_hourly_readings_survive_brief_hardware_contention() {
    let node = Node::new(None);
    let records = node.records();
    let hardware = &records.context.readers.hardware;
    node.set_engine((41, 700), 1_000, 100);

    // Another deployment holds the node's reader when this one becomes ready.
    let busy = hardware.try_acquire().unwrap();
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    records.ready("deployment", None, no_figures);
    wait("ready host read", || {
        node.port.reads.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(node.memory.reads.load(Ordering::SeqCst), 0);
    drop(busy);

    let lines = node.launches(1).await;
    let Some(Line::Launch(launch)) = &lines[0].0.line else {
        panic!("launch expected")
    };
    assert_eq!(
        launch.startup.as_ref().unwrap().ready,
        Some(reading(1_000, 100))
    );

    // The next scheduled reading competes for the same reader.
    let busy = hardware.try_acquire().unwrap();
    node.set_engine((41, 700), 2_000, 200);
    node.advance(Duration::from_secs(1));
    wait("hourly host read", || {
        node.port.reads.load(Ordering::SeqCst) == 2
    })
    .await;
    assert_eq!(node.memory.reads.load(Ordering::SeqCst), 1);
    drop(busy);
    real_time::bound(Duration::from_secs(4), node.clock.next_wake())
        .await
        .expect("next scheduled reading");
    node.advance(Duration::from_millis(1));
    records.ended("deployment", LaunchEnd::Stopped, None);
    let lines = node.lines(2).await;
    let hours = checked_hours(&lines, &[(2, 2, 0, false)]);
    let peak = hours[0].1.peak.as_ref().unwrap();
    assert_eq!(
        peak.highest,
        Some(MemoryReading {
            others_host_bytes: reading(1_000, 100).others_host_bytes,
            ..reading(2_000, 200)
        })
    );
    assert_eq!(peak.highest_total_offset_ms, 1_000);
}

#[tokio::test]
async fn a_device_read_crossing_stop_cannot_erase_an_earlier_host_read() {
    let gate = Arc::new(BlockedSink::default());
    let release = ReleaseDisk(&gate);
    let node = Node::new(None);
    let records = node.records();
    let mark = node.mark();
    node.set_engine((41, 700), 1_000, 300);
    *node.memory.block.lock().unwrap() = Some(Arc::clone(&gate));
    records.started(mark, &desired(), &docker_target(), &engine(41, 700));
    gate.blocked().await;
    wait("host read", || node.port.reads.load(Ordering::SeqCst) == 1).await;
    node.advance(Duration::from_millis(50));
    records.ended("deployment", LaunchEnd::Stopped, None);
    node.advance(Duration::from_millis(25));
    drop(release);

    let lines = node.launches(1).await;
    let Some(Line::Launch(launch)) = &lines[0].0.line else {
        panic!("launch line expected")
    };
    let startup = launch.startup.as_ref().unwrap();
    let high = startup
        .start_peak
        .as_ref()
        .unwrap()
        .highest
        .as_ref()
        .unwrap();
    assert_eq!(high.host_bytes, Some(300 * MIB));
    assert_eq!(high.total_bytes, None);
    assert!(high.gpus.is_empty());
    assert!(startup.evidence.as_ref().unwrap().bounds.is_empty());
}

#[tokio::test]
async fn a_blocked_device_reader_stays_single_across_replacement_and_host_reads_continue() {
    let gate = Arc::new(BlockedSink::default());
    let release = ReleaseDisk(&gate);
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 300);
    let mark = node.mark();
    *node.memory.block.lock().unwrap() = Some(Arc::clone(&gate));
    records.started(mark, &desired(), &docker_target(), &engine(41, 700));
    gate.blocked().await;
    real_time::bound(Duration::from_secs(4), node.clock.next_wake())
        .await
        .expect("host pass despite a stalled device");

    node.advance(Duration::from_millis(250));
    node.set_engine((41, 701), 2_000, 100);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 701));
    wait("replacement host reading", || {
        node.port.reads.load(Ordering::SeqCst) == 2
    })
    .await;
    node.advance(Duration::from_millis(10));
    records.ended("deployment", LaunchEnd::Stopped, None);
    node.finished(&records, 2).await;
    assert_eq!(node.memory.reads.load(Ordering::SeqCst), 1);
    drop(release);

    let mut lines = node.launches(2).await;
    lines.sort_by_key(|(record, _)| record.key.as_ref().unwrap().engine_start);
    for ((record, _), bytes) in lines.iter().zip([300 * MIB, 100 * MIB]) {
        let Some(Line::Launch(launch)) = &record.line else {
            panic!("launch line expected")
        };
        let startup = launch.startup.as_ref().unwrap();
        let peak = startup.start_peak.as_ref().unwrap();
        let high = peak.highest.as_ref().unwrap();
        assert_eq!(high.host_bytes, Some(bytes));
        assert_eq!(high.total_bytes, None);
        assert!(high.gpus.is_empty());
        assert!(startup.evidence.as_ref().unwrap().bounds.is_empty());
    }
}

#[tokio::test]
async fn a_stalled_runtime_cannot_hide_a_later_device_read_or_start_a_second_read() {
    let node = Node::new(None);
    let records = node.records();
    let (release, gate) = oneshot::channel();
    *node.port.block.lock().unwrap() = Some(gate);
    node.set_engine((41, 700), 1_000, 100);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    node.memory.sample.lock().unwrap().accelerators[0].memory_used_bytes = Some(6_000 * MIB);
    node.advance(Duration::from_millis(250));
    node.reading(2).await;
    assert_eq!(node.port.reads.load(Ordering::SeqCst), 1);
    node.advance(Duration::from_millis(10));
    records.ended("deployment", LaunchEnd::Stopped, None);
    let lines = node.launches(1).await;
    release
        .send(())
        .expect("physical reader still owns its permit");
    let Some(Line::Launch(line)) = &lines[0].0.line else {
        panic!("launch line expected")
    };
    let startup = line.startup.as_ref().unwrap();
    let [device] = startup.evidence.as_ref().unwrap().bounds.as_slice() else {
        panic!("device evidence during the stall")
    };
    assert_eq!(device.upper_bytes, Some(6_000 * MIB));
    assert_eq!(device.missed_sample_slots, Some(0));
    assert_eq!(startup.start_peak.as_ref().unwrap().reading_count, 0);
}

#[tokio::test]
async fn a_stalled_disk_load_cannot_hide_a_peak_before_ready() {
    let sink = Arc::new(BlockedSink::default());
    let release = ReleaseDisk(&sink);
    let node = Node::new(Some(Arc::clone(&sink) as Arc<dyn TelemetrySink>));
    let records = node.records();
    let mark = node.mark();
    node.set_engine((41, 700), 3_000, 250);
    records.started(mark, &desired(), &docker_target(), &engine(41, 700));
    sink.blocked().await;

    // Keep the spike until the first pass finishes. Inspect the saved peak even if no pass ran.
    let sampled = real_time::bound(Duration::from_secs(4), node.clock.next_wake()).await;
    node.advance(Duration::from_millis(100));
    node.set_engine((41, 700), 1_000, 100);
    records.ready("deployment", None, no_figures);
    assert_eq!(records.identity("deployment", 3), None);
    drop(release);

    let lines = node.launches(1).await;
    let Some(Line::Launch(line)) = &lines[0].0.line else {
        panic!("launch line expected")
    };
    assert_eq!(lines[0].0.key, Some(key(1)));
    assert_eq!(line.workload_instance_id, "workload-a#41-700");
    let startup = line.startup.as_ref().unwrap();
    assert_eq!(startup.duration_ms, 100);
    assert_eq!(startup.ready, Some(reading(1_000, 100)));
    let peak = startup.start_peak.as_ref().unwrap();
    assert_eq!(peak.highest, Some(reading(3_000, 250)));
    assert_eq!(peak.reading_count, 1);
    sampled.expect("startup pass before disk load completed");
}

#[tokio::test]
async fn replacement_while_saving_a_start_number_keeps_each_peak_with_its_process() {
    let sink = Arc::new(BlockedSink {
        allow_reads: true,
        ..Default::default()
    });
    let release = ReleaseDisk(&sink);
    let node = Node::new(Some(Arc::clone(&sink) as Arc<dyn TelemetrySink>));
    let records = node.records();
    node.set_engine((41, 700), 3_000, 250);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    sink.blocked().await;
    assert_eq!(records.identity("deployment", 3), None);
    real_time::bound(Duration::from_secs(4), node.clock.next_wake())
        .await
        .expect("first process sampled while saving its number");

    // Replace at the first timer boundary without letting the old task run again.
    node.advance(Duration::from_millis(250));
    node.set_engine((41, 701), 1_000, 100);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 701));
    real_time::bound(Duration::from_secs(4), node.clock.next_wake())
        .await
        .expect("replacement sampled before its numbering turn");
    node.advance(Duration::from_millis(50));
    assert_eq!(records.identity("deployment", 3), None);
    records.ended("deployment", LaunchEnd::Stopped, None);
    drop(release);

    node.finished(&records, 2).await;
    assert_eq!(records.identity("deployment", 3), None);
    let mut lines = node.launches(2).await;
    lines.sort_by_key(|(line, _)| line.key.as_ref().unwrap().engine_start);
    let starts = lines
        .iter()
        .map(|(record, _)| {
            let Some(Line::Launch(line)) = &record.line else {
                panic!("launch line expected")
            };
            let startup = line.startup.as_ref().unwrap();
            (
                record.key.clone(),
                line.workload_instance_id.as_str(),
                startup.outcome(),
                startup.start_peak.as_ref().unwrap().highest.clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        starts,
        [
            (
                Some(key(1)),
                "workload-a#41-700",
                StartupOutcome::Unknown,
                Some(reading(3_000, 250)),
            ),
            (
                Some(key(2)),
                "workload-a#41-701",
                StartupOutcome::Stopped,
                Some(reading(1_000, 100)),
            ),
        ]
    );
}

#[tokio::test]
async fn dropping_the_recorder_cancels_an_unnumbered_launch_without_a_line() {
    let sink = Arc::new(BlockedSink::default());
    let release = ReleaseDisk(&sink);
    let node = Node::new(Some(Arc::clone(&sink) as Arc<dyn TelemetrySink>));
    let records = node.records();
    let context = Arc::clone(&records.context);
    node.set_engine((41, 700), 3_000, 250);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    sink.blocked().await;
    records.ready("deployment", None, no_figures);
    drop(records);
    wait("cancellation before disk release", || {
        context.finished.load(Ordering::SeqCst) == 1
    })
    .await;
    drop(release);
    assert!(node.written().is_empty());
}

#[tokio::test]
async fn a_start_number_assigned_after_ready_is_published_and_announced() {
    let sink = Arc::new(BlockedSink::default());
    let node = Node::new(Some(Arc::clone(&sink) as Arc<dyn TelemetrySink>));
    let records = node.records();
    let announced = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&announced);
    records.register_change_observer(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    node.set_engine((41, 700), 1_000, 100);

    // The disk load that assigns the number is stalled while the engine becomes ready.
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.advance(Duration::from_millis(300));
    records.ready("deployment", None, no_figures);
    assert_eq!(
        (
            records.identity("deployment", 3),
            announced.load(Ordering::SeqCst)
        ),
        (None, 0),
        "nothing is published before the number is assigned"
    );

    sink.release();
    wait("the ready time", || {
        records
            .identity("deployment", 3)
            .is_some_and(|identity| identity.ready_at.is_some())
    })
    .await;

    assert_eq!(
        records.identity("deployment", 3),
        Some(LaunchIdentity {
            key: key(1),
            ready_at: Some(t0() + Duration::from_millis(300)),
        })
    );
    assert_eq!(
        records.identity("deployment", 4),
        None,
        "another lifecycle generation has no launch"
    );
    // One announcement for the number and one for the ready time.
    wait("both announcements", || {
        announced.load(Ordering::SeqCst) == 2
    })
    .await;

    records.ended("deployment", LaunchEnd::Stopped, None);
    assert_eq!(
        (
            records.identity("deployment", 3),
            announced.load(Ordering::SeqCst)
        ),
        (None, 3),
        "a stop clears the identity and announces it"
    );
}

#[tokio::test]
async fn readings_go_on_while_the_figures_are_read_and_an_end_waits_for_them() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);
    let (figures, read_figures) = tokio::sync::oneshot::channel();

    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.completed_reading(1).await;
    node.set_engine((41, 700), 2_000, 150);
    records.ready("deployment", None, move || {
        Box::pin(async move {
            EngineReport {
                figures: read_figures.await.ok(),
                ..EngineReport::unavailable(Extraction::Unsupported)
            }
        })
    });
    // The ready reading is taken at ready, before the figures arrive.
    node.completed_reading(2).await;
    node.set_engine((41, 700), 5_000, 150);
    node.advance(Duration::from_secs(1));
    node.completed_reading(3).await;
    node.advance(Duration::from_secs(1));
    node.completed_reading(4).await;
    records.ended(
        "deployment",
        LaunchEnd::Exited {
            exit_status: Some(137),
            refusal: None,
            out_of_memory_killed: false,
        },
        None,
    );
    let written_before_figures = node.written().len();
    let _ = figures.send(EngineFigures::Vllm(VllmFigures {
        extractor_version: 1,
        kv_cache_token_capacity: Some(172_480),
        ..VllmFigures::default()
    }));
    let lines = node.lines(1).await;

    assert_eq!(written_before_figures, 0);
    let Some(Line::Launch(launch)) = &lines[0].0.line else {
        panic!("launch line expected");
    };
    let startup = launch.startup.clone().expect("startup");
    assert_eq!(
        (
            startup.outcome(),
            startup.ready,
            startup.start_peak.map(|peak| peak.reading_count),
            startup.engine_figures,
        ),
        (
            StartupOutcome::Ready,
            Some(reading(2_000, 150)),
            Some(1),
            Some(EngineFigures::Vllm(VllmFigures {
                extractor_version: 1,
                kv_cache_token_capacity: Some(172_480),
                ..VllmFigures::default()
            })),
        )
    );
}

#[tokio::test]
async fn a_figures_read_that_never_answers_leaves_the_ready_line_without_figures() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    records.ready("deployment", Some(context(32_768, 8_192)), || {
        Box::pin(std::future::pending())
    });
    node.reading(2).await;
    assert_eq!(node.written().len(), 0, "the line waits for the figures");
    node.advance(FIGURES_TIMEOUT);
    let lines = node.lines(1).await;

    let Some(Line::Launch(launch)) = &lines[0].0.line else {
        panic!("launch line expected");
    };
    let startup = launch.startup.clone().expect("startup");
    assert_eq!(
        startup
            .evidence
            .as_ref()
            .unwrap()
            .diagnostics
            .as_ref()
            .unwrap()
            .extraction(),
        Extraction::Timeout
    );
    assert_eq!(
        (startup.outcome(), startup.ready, startup.engine_figures),
        (StartupOutcome::Ready, Some(reading(1_000, 100)), None)
    );
}

#[tokio::test]
async fn a_blocked_sink_never_holds_up_the_hooks_reconciliation_calls() {
    let sink = Arc::new(BlockedSink::default());
    let node = Node::new(Some(Arc::clone(&sink) as Arc<dyn TelemetrySink>));
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    // The disk load and every write block until released; each hook still returns at once.
    let (first, second) = (node.mark(), node.mark());
    let calls = tokio::task::spawn_blocking(move || {
        records.started(first, &desired(), &docker_target(), &engine(41, 700));
        records.ready("deployment", None, no_figures);
        records.ended("deployment", LaunchEnd::Stopped, None);
        records.started(second, &desired(), &docker_target(), &engine(42, 900));
        records.ended("deployment", LaunchEnd::Stopped, None);
        records.discovered([(
            "deployment",
            true,
            &WorkloadObservation::stopped(engine(40, 500)),
        )]);
        records.ended("other", LaunchEnd::Stopped, None);
        (node, records)
    });
    let (node, _records) = real_time::bound(Duration::from_secs(10), calls)
        .await
        .expect("hooks return while the sink is blocked")
        .expect("hooks run");
    sink.release();
    let lines = node.launches(2).await;
    let mut starts = lines
        .iter()
        .map(|(line, _)| {
            let Some(Line::Launch(launch)) = &line.line else {
                panic!("launch line expected");
            };
            (
                line.key.clone().expect("key").engine_start,
                launch.startup.as_ref().expect("startup").outcome(),
            )
        })
        .collect::<Vec<_>>();
    // The two launches write from their own tasks, in either order.
    starts.sort();

    assert_eq!(
        starts,
        [(1, StartupOutcome::Ready), (2, StartupOutcome::Stopped)]
    );
}

#[tokio::test]
async fn a_crash_restart_is_a_new_launch_with_its_own_started_context() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    let mut declaration = declaration();
    let Some(ModelDeploymentSnapshotSource::Local(local)) = declaration
        .snapshot
        .as_mut()
        .and_then(|snapshot| snapshot.source.as_mut())
    else {
        panic!("local snapshot expected");
    };
    local.model_artifact_binding_id = Some("selected-binding".to_owned());
    let persisted = dotcore_proto::yaml::to_string(&declaration).expect("serialize declaration");

    records.started(
        node.mark(),
        &assigned(declaration),
        &docker_target(),
        &engine(41, 700),
    );
    node.reading(1).await;
    records.ready("deployment", Some(context(32_768, 8_192)), vllm_figures);
    node.lines(1).await;
    let first = records.identity("deployment", 3);
    records.ended(
        "deployment",
        LaunchEnd::Exited {
            exit_status: Some(137),
            refusal: None,
            out_of_memory_killed: false,
        },
        None,
    );
    // Nothing of the crashed engine stays published.
    let after_crash = records.identity("deployment", 3);
    node.advance(Duration::from_secs(5));
    node.set_engine((42, 900), 1_000, 100);
    let declaration = dotcore_proto::yaml::from_str(&persisted).expect("read retained declaration");
    records.started(
        node.mark(),
        &assigned(declaration),
        &docker_target(),
        &engine(42, 900),
    );
    node.reading(3).await;
    node.advance(Duration::from_millis(400));
    records.ready("deployment", Some(context(16_384, 4_096)), no_figures);
    let lines = node.launches(2).await;
    let second = records.identity("deployment", 3);
    assert_eq!(
        (first, after_crash, second),
        (
            Some(LaunchIdentity {
                key: key(1),
                ready_at: Some(t0()),
            }),
            None,
            Some(LaunchIdentity {
                key: key(2),
                ready_at: Some(t0() + Duration::from_millis(5_400)),
            }),
        )
    );

    let launches = lines
        .iter()
        .map(|(line, _)| {
            let Some(Line::Launch(launch)) = &line.line else {
                panic!("launch line expected: {line:?}");
            };
            let inputs = launch.inputs.as_ref().expect("launch inputs");
            assert_eq!(
                inputs.model_artifact_binding_id.as_deref(),
                Some("selected-binding")
            );
            assert_eq!(inputs.model_artifact_id, "fixture-artifact");
            let startup = launch.startup.clone().expect("startup");
            (
                line.key.clone().expect("key"),
                launch.started_at_unix_ms,
                launch.workload_instance_id.clone(),
                startup.started_context,
                startup.engine_figures,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        launches,
        vec![
            (
                key(1),
                Some(T0_SECONDS * 1_000),
                "workload-a#41-700".to_owned(),
                Some(StartedContext {
                    total_context_tokens: Some(32_768),
                    context_tokens_per_request: Some(8_192),
                    ..StartedContext::default()
                }),
                Some(EngineFigures::Vllm(VllmFigures {
                    extractor_version: 1,
                    kv_cache_token_capacity: Some(172_480),
                    ..VllmFigures::default()
                })),
            ),
            (
                key(2),
                Some((T0_SECONDS + 5) * 1_000),
                "workload-a#42-900".to_owned(),
                Some(StartedContext {
                    total_context_tokens: Some(16_384),
                    context_tokens_per_request: Some(4_096),
                    ..StartedContext::default()
                }),
                None,
            ),
        ]
    );
    assert_ne!(lines[0].0.record_id, lines[1].0.record_id);
}

#[tokio::test]
async fn a_context_read_that_completes_after_restart_cannot_label_the_replacement() {
    let node = Node::new(None);
    let records = node.records();
    let assignment = desired();
    let desired = assignment.declaration.as_ref().unwrap();
    let before = engine(41, 700);
    records.started(node.mark(), &assignment, &docker_target(), &before);
    let old = records
        .startup_attempt(desired, &before)
        .expect("first start");
    node.reading(1).await;

    let after = engine(41, 900);
    node.set_engine((41, 900), 2_000, 150);
    records.started(node.mark(), &assignment, &docker_target(), &after);
    let current = records
        .startup_attempt(desired, &after)
        .expect("replacement start");
    let report = |tokens| StartupReport {
        context: Some(StartedContext {
            total_context_tokens: Some(tokens),
            total_source: ContextValueSource::EngineReported.into(),
            ..StartedContext::default()
        }),
        figures: None,
    };
    records.record_startup(&desired.model_deployment_id, &old, report(16384), true);
    records.record_startup(&desired.model_deployment_id, &current, report(32768), false);
    records.ready_for(desired, &after, |_, _| None);

    let launches = node.launches(2).await;
    let completed = |index| {
        let line = launches
            .iter()
            .find(|(line, _)| line.key == Some(key(index)))
            .unwrap();
        let Some(Line::Launch(launch)) = &line.0.line else {
            panic!("expected launch")
        };
        launch.startup.as_ref().expect("startup")
    };
    let old = completed(1);
    assert_eq!(old.outcome(), StartupOutcome::Unknown);
    assert_eq!(old.started_context, None);
    let replacement = completed(2);
    assert_eq!(replacement.outcome(), StartupOutcome::Ready);
    assert_eq!(replacement.started_context, report(32768).context);
}

#[tokio::test]
async fn a_failed_start_keeps_its_typed_reason_and_figures() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.completed_reading(1).await;
    node.advance(Duration::from_millis(400));
    node.completed_reading(2).await;
    records.ended(
        "deployment",
        LaunchEnd::Exited {
            exit_status: Some(1),
            refusal: Some(StartupRefusal::InsufficientFreeMemory {
                needed_bytes: 30_000 * MIB,
                free_bytes: 28_000 * MIB,
                line: "free memory on device is less than desired".to_owned(),
            }),
            out_of_memory_killed: false,
        },
        None,
    );
    let mut lines = node.lines(1).await;
    // The second pass and the exit share a clock tick; the diagnostic boundary is exclusive.
    check_diagnostics(&mut lines[0].0, 1, Extraction::Unavailable);

    let Some(Line::Launch(launch)) = &lines[0].0.line else {
        panic!("launch line expected");
    };
    assert_eq!(
        launch.startup,
        Some(Startup {
            outcome: StartupOutcome::Failed.into(),
            duration_ms: 400,
            start_peak: Some(MemoryPeak {
                coverage: None,
                highest: Some(reading(1_000, 100)),
                highest_total_offset_ms: 0,
                reading_count: 2,
                interval_ms: 250,
                read_quality: Some(start_quality(400)),
            }),
            evidence: Some(start_evidence(400)),
            ready: None,
            started_context: None,
            failure: Some(StartupFailure {
                reason: StartupFailureReason::InsufficientFreeMemory.into(),
                needed_bytes: Some(30_000 * MIB),
                available_bytes: Some(28_000 * MIB),
                context_tokens: None,
                exit_code: Some(1),
            }),
            engine_figures: None,
            ..Startup::default()
        })
    );
    assert_eq!(records.identity("deployment", 3), None, "the launch ended");
    node.finished(&records, 1).await;
    assert_eq!(
        node.written().len(),
        1,
        "a start never ready has no memory line"
    );
}

#[tokio::test]
async fn an_out_of_memory_kill_is_the_failed_starts_reason_over_what_the_engine_printed() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    records.ended(
        "deployment",
        LaunchEnd::Exited {
            exit_status: Some(137),
            out_of_memory_killed: true,
            refusal: Some(StartupRefusal::InsufficientFreeMemory {
                needed_bytes: 30_000 * MIB,
                free_bytes: 28_000 * MIB,
                line: "free memory on device is less than desired".to_owned(),
            }),
        },
        None,
    );
    let lines = node.lines(1).await;

    let Some(Line::Launch(launch)) = &lines[0].0.line else {
        panic!("launch line expected");
    };
    let startup = launch.startup.as_ref().expect("startup");
    assert_eq!(startup.outcome(), StartupOutcome::Failed);
    assert_eq!(
        startup.failure,
        Some(StartupFailure {
            reason: StartupFailureReason::OutOfMemoryKill.into(),
            needed_bytes: None,
            available_bytes: None,
            context_tokens: None,
            exit_code: Some(137),
        })
    );
}

#[tokio::test]
async fn a_start_freezes_memory_and_the_first_cache_evidence_at_its_cutoff() {
    use dotcore_runtime::WorkloadStorageKind;

    let node = Node::new(None);
    let key = WorkloadStorageKey {
        kind: WorkloadStorageKind::Cache,
        namespace: "engine-artifact".to_owned(),
        key: "artifact".to_owned(),
    };
    for (ready, expired, preexisting) in [
        (true, false, false),
        (false, false, true),
        (true, true, true),
    ] {
        let (send, receive) = oneshot::channel();
        let mut start = EngineStartObservation {
            arm: None,
            clock: Arc::new(node.clock.clone()),
            collection: node.collection(),
            memory: Some(receive),
            deadline: node.clock.now() + START_READ_TIMEOUT,
            caches: BTreeMap::from([(key.clone(), None)]),
            mark: None,
        };
        let mut sample = Some(node.memory.sample_memory());
        let mut send = Some(send);
        if ready {
            send.take()
                .expect("probe sender")
                .send(sample.take().expect("sample"))
                .expect("before cutoff");
        }
        if expired {
            node.advance(2 * START_READ_TIMEOUT);
        }
        start.storage_checked(key.clone(), preexisting);
        start.storage_checked(key.clone(), true);
        start.before_start();
        start.storage_checked(key.clone(), false);
        if let Some(send) = send {
            assert!(
                send.send(sample.expect("sample")).is_err(),
                "late sample was not accepted"
            );
        }
        let mark = start.into_mark().expect("start recorded");
        assert_eq!(mark.before_start.is_some(), ready && !expired);
        assert_eq!(
            mark.engine_cache,
            Some(if preexisting {
                EngineCacheState::Existing
            } else {
                EngineCacheState::Cold
            })
        );
    }
}

#[tokio::test]
async fn a_new_start_is_recorded_while_the_prior_starts_refusal_is_pending() {
    let node = Node::new(None);
    let records = node.records();
    let desired = desired();
    let target = docker_target();
    let (release, refusal) = oneshot::channel();
    let (report_window, window) = oneshot::channel();
    records.started(node.mark(), &desired, &target, &engine(41, 700));
    node.reading(1).await;
    node.advance(Duration::from_millis(250));
    records.ended_with_refusal(
        "deployment",
        LaunchEnd::Exited {
            exit_status: Some(1),
            out_of_memory_killed: false,
            refusal: None,
        },
        None,
        Some(Box::new(move |range| {
            Box::pin(async move {
                report_window.send(range).expect("refusal window");
                refusal.await.expect("refusal release")
            })
        })),
    );
    let range = real_time::bound(Duration::from_secs(10), window)
        .await
        .expect("recorder read deadline")
        .expect("read reached the recorder");
    assert_eq!(range, t0()..t0() + Duration::from_millis(250));
    records.started(node.mark(), &desired, &target, &engine(41, 701));
    node.reading(2).await;
    records.ready("deployment", None, no_figures);
    let first = node.lines(1).await;
    assert_eq!(first[0].0.key, Some(key(2)));
    release
        .send(Some(StartupRefusal::InsufficientFreeMemory {
            needed_bytes: 30_000 * MIB,
            free_bytes: 28_000 * MIB,
            line: "insufficient startup memory".to_owned(),
        }))
        .expect("refusal result");
    let lines = node.lines(2).await;
    let old = lines
        .iter()
        .find(|(line, _)| line.key == Some(key(1)))
        .expect("prior start");
    let Some(Line::Launch(launch)) = &old.0.line else {
        panic!("launch line")
    };
    let startup = launch.startup.as_ref().expect("startup");
    assert_eq!(startup.duration_ms, 250);
    assert_eq!(
        startup.failure,
        Some(StartupFailure {
            reason: StartupFailureReason::InsufficientFreeMemory.into(),
            needed_bytes: Some(30_000 * MIB),
            available_bytes: Some(28_000 * MIB),
            context_tokens: None,
            exit_code: Some(1),
        })
    );
}

#[tokio::test]
async fn an_engine_cache_takes_the_state_its_start_saw_and_an_engine_without_one_keeps_none() {
    let cached = assigned(desired_with_engine_cache());
    let cases = [
        (
            &cached,
            Some(EngineCacheState::Cold),
            EngineCacheState::Cold,
        ),
        (
            &cached,
            Some(EngineCacheState::Existing),
            EngineCacheState::Existing,
        ),
        (&cached, None, EngineCacheState::Unspecified),
        (
            &desired(),
            Some(EngineCacheState::Cold),
            EngineCacheState::None,
        ),
    ];
    for (desired, seen, expected) in cases {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);

        records.started(
            EngineStartMark {
                engine_cache: seen,
                ..node.mark()
            },
            desired,
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        records.ended("deployment", LaunchEnd::Stopped, None);
        let lines = node.lines(1).await;

        let Some(Line::Launch(launch)) = &lines[0].0.line else {
            panic!("launch line expected");
        };
        let inputs = launch.inputs.as_ref().expect("inputs");
        assert_eq!(inputs.engine_cache(), expected, "{seen:?}");
    }
}

#[tokio::test]
async fn an_unavailable_reading_is_recorded_as_empty_never_as_zero() {
    let node = Node::new(None);
    let records = node.records();
    node.set_unavailable();

    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    records.ready("deployment", None, no_figures);
    let lines = node.lines(1).await;

    let Some(Line::Launch(launch)) = &lines[0].0.line else {
        panic!("launch line expected");
    };
    let startup = launch.startup.clone().expect("startup");
    assert_eq!(startup.ready, None);
    assert_eq!(startup.ready_memory_method, None);
    let peak = startup.start_peak.unwrap();
    assert_eq!(peak.highest, None);
    assert_eq!(peak.reading_count, 0);
    let quality = peak.read_quality.unwrap();
    assert_eq!(quality.attempted_reads, Some(1));
    assert!(quality.pools.iter().all(|p| p.usable_reads == Some(0)));
    assert_eq!(launch.memory_method, None);
}

#[tokio::test]
async fn a_running_launch_repeats_its_line_with_the_same_identity_in_each_day_file() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    records.ready("deployment", None, no_figures);
    node.lines(1).await;
    node.advance(Duration::from_secs(61));
    let lines = node.lines(2).await;

    assert_eq!(lines[0].1, "2026-12-16");
    assert_eq!(lines[1], (lines[0].0.clone(), "2026-12-17".to_owned()));
}

#[tokio::test]
async fn an_hour_closes_with_its_highest_readings_and_the_stop_line_covers_the_partial_hour() {
    let node = Node::new(None);
    let records = node.records();
    node.advance(Duration::from_secs(120));
    node.set_engine((41, 700), 1_000, 100);

    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.completed_reading(1).await;
    records.ready("deployment", None, no_figures);
    node.completed_reading(2).await;
    node.lines(1).await;
    // The GPU and the host peak at different readings, and another workload grows meanwhile.
    node.set_shared((41, 700), 3_000, 100, 800, 24_000);
    node.advance(Duration::from_secs(1));
    node.completed_reading(3).await;
    node.set_shared((41, 700), 1_000, 2_500, 500, 26_000);
    node.advance(Duration::from_secs(1));
    node.completed_reading(4).await;
    node.set_host_unavailable((41, 700), 1_200);
    node.advance(Duration::from_secs(1));
    node.completed_reading(5).await;
    node.set_engine((41, 700), 1_500, 300);
    node.advance(HOUR - Duration::from_secs(3));
    node.completed_reading(6).await;
    let hour = node.lines(2).await;
    node.advance(Duration::from_secs(30 * 60));
    node.completed_reading(7).await;
    node.advance(Duration::from_secs(10 * 60));
    node.completed_reading(8).await;
    records.ended("deployment", LaunchEnd::Stopped, None);
    let lines = node.lines(3).await;

    assert_eq!(hour[1], lines[1], "the hour is written when it closes");
    assert_eq!(
        checked_hours(&lines, &[(4, 3, 3597, false), (3, 3, 2398, false)]),
        [
            (
                "2026-12-17".to_owned(),
                MemoryLine {
                    scenario: None,
                    hour_since_ready: 0,
                    peak: Some(MemoryPeak {
                        coverage: None,
                        highest: Some(MemoryReading {
                            gpus: vec![GpuReading {
                                bytes: 3_000 * MIB,
                                others_bytes: Some(800 * MIB),
                                device_used_bytes: Some(4_000 * MIB),
                            }],
                            host_bytes: Some(2_500 * MIB),
                            // The highest sum at one instant, below 3,000 + 2,500 MiB.
                            total_bytes: Some(3_500 * MIB),
                            host_used_increase_bytes: None,
                            others_host_bytes: Some(23_900 * MIB),
                        }),
                        highest_total_offset_ms: 2_000,
                        reading_count: 3,
                        interval_ms: 1_000,
                        ..MemoryPeak::default()
                    }),
                    stop: None,
                },
            ),
            (
                "2026-12-17".to_owned(),
                MemoryLine {
                    scenario: None,
                    hour_since_ready: 1,
                    peak: Some(MemoryPeak {
                        coverage: None,
                        highest: Some(reading(1_500, 300)),
                        highest_total_offset_ms: 0,
                        reading_count: 3,
                        interval_ms: 1_000,
                        ..MemoryPeak::default()
                    }),
                    stop: Some(Stop {
                        reason: StopReason::Stopped.into(),
                        since_ready_ms: Some(6_000_000),
                        exit_code: None,
                        exit_since_ready_ms: None,
                    }),
                },
            ),
        ]
    );
}

#[tokio::test]
async fn slots_are_due_only_until_the_engine_exited() {
    use ReadGapReason::OwnershipLost;
    let killed = LaunchEnd::Exited {
        exit_status: Some(137),
        out_of_memory_killed: false,
        refusal: None,
    };
    // Passes from the third second on, when the engine exited as the runtime reports it, when its
    // stop was seen, then the slots read, the missed ones and their span, and the exit recorded.
    let cases = [
        (
            "a clean stop",
            vec![None],
            Some(2_400),
            3_300,
            LaunchEnd::Stopped,
            (3, None, Some(2_400)),
        ),
        (
            "a slow stop holding more memory, then a slow removal",
            vec![Some(1_500), Some(2_000), None, None],
            Some(4_500),
            6_200,
            LaunchEnd::Stopped,
            (5, None, Some(4_500)),
        ),
        (
            "a crash noticed later",
            vec![None, None, None],
            Some(2_001),
            5_900,
            killed,
            (3, None, Some(2_001)),
        ),
        (
            "a slot missed before the exit",
            vec![None, None],
            Some(3_700),
            4_100,
            LaunchEnd::Stopped,
            (3, Some((1, 3_000, 3_700)), Some(3_700)),
        ),
        (
            "a slot missed while the engine went on",
            vec![None, Some(1_500), None],
            Some(4_500),
            5_100,
            LaunchEnd::Stopped,
            (4, Some((1, 3_000, 4_000)), Some(4_500)),
        ),
        (
            "an unknown exit",
            vec![None],
            None,
            3_300,
            LaunchEnd::Stopped,
            (3, Some((1, 3_000, 3_300)), None),
        ),
        (
            "an exit before a reading of the engine",
            vec![Some(1_500), None],
            Some(2_400),
            4_300,
            LaunchEnd::Stopped,
            (4, Some((1, 4_000, 4_300)), None),
        ),
    ];
    for (name, passes, exit, seen, end, (usable, missed, recorded)) in cases {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);
        records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
        node.completed_reading(1).await;
        records.ready("deployment", None, no_figures);
        node.completed_reading(2).await;
        node.lines(1).await;
        let ready = node.clock.wall_now();
        let highest = passes.iter().flatten().max().copied().unwrap_or(1_000);
        let last_pass = 2_000 + 1_000 * passes.len() as u64;
        for (count, gpu) in [Some(1_000), Some(1_000)]
            .into_iter()
            .chain(passes)
            .enumerate()
        {
            match gpu {
                Some(gpu) => node.set_engine((41, 700), gpu, 100),
                None => node.set_exited(),
            }
            node.advance(Duration::from_secs(1));
            node.completed_reading(3 + count).await;
        }
        node.advance(Duration::from_millis(seen - last_pass));
        records.ended(
            "deployment",
            end,
            exit.map(|exit| ready + Duration::from_millis(exit)),
        );

        let lines = node.lines(2).await;
        let hours = memory_lines(&lines);
        let [(_, line)] = hours.as_slice() else {
            panic!("{name}: one stop line")
        };
        let stop = line.stop.unwrap();
        assert_eq!(stop.since_ready_ms, Some(seen), "{name}");
        assert_eq!(stop.exit_since_ready_ms, recorded, "{name}");
        let peak = line.peak.as_ref().unwrap();
        assert_eq!(peak.highest, Some(reading(highest, 100)), "{name}");
        let quality = peak.read_quality.as_ref().unwrap();
        let count = missed.map_or(0, |(count, ..)| count);
        assert_eq!(quality.attempted_reads, Some(usable + count), "{name}");
        for pool in &quality.pools {
            assert_eq!(pool.usable_reads, Some(usable), "{name}");
            assert_eq!(pool.missed_slots, Some(count), "{name}");
            assert_eq!(
                pool.first_missed_offset_ms
                    .zip(pool.last_missed_end_offset_ms),
                missed.map(|(_, start, end)| (start, end)),
                "{name}"
            );
            assert_eq!(
                pool.gaps().collect::<Vec<_>>(),
                missed
                    .map(|_| OwnershipLost)
                    .into_iter()
                    .collect::<Vec<_>>(),
                "{name}"
            );
        }
    }
}

#[tokio::test]
async fn a_gpu_counts_as_released_only_when_a_requested_stop_took_the_engine_off_it() {
    for case in release_cases() {
        let name = case.name;
        let line = case.record().await;
        let peak = line.peak.unwrap();
        assert_eq!(
            peak.highest.unwrap().gpus.first().map(|gpu| gpu.bytes),
            case.slots[0].0.gt(&0).then_some(1_000 * MIB),
            "{name}: a released slot never reads as measured"
        );
        let pools = peak.read_quality.unwrap().pools;
        let slots = pools
            .iter()
            .map(|pool| {
                (
                    pool.usable_reads.unwrap(),
                    pool.released_slots.unwrap_or_default(),
                    pool.missed_slots.unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(slots, case.slots, "{name}");
        for pool in pools {
            let first = pool
                .released_slots
                .map(|count| 1_000 * (case.passes.len() as u64 - u64::from(count)));
            assert_eq!(pool.first_released_offset_ms, first, "{name}");
        }
    }
}

#[tokio::test]
async fn an_exit_in_an_hour_already_closed_leaves_the_next_hours_slot_missed() {
    let node = Node::new(None);
    let records = node.records();
    node.advance(Duration::from_secs(120));
    node.set_engine((41, 700), 1_000, 100);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.completed_reading(1).await;
    records.ready("deployment", None, no_figures);
    node.completed_reading(2).await;
    node.lines(1).await;
    let exited_at = node.clock.wall_now() + HOUR - Duration::from_millis(500);
    node.set_exited();
    node.advance(HOUR);
    node.completed_reading(3).await;
    node.lines(2).await;
    node.advance(Duration::from_millis(200));
    records.ended("deployment", LaunchEnd::Stopped, Some(exited_at));

    let lines = node.lines(3).await;
    let hours = memory_lines(&lines);
    assert_eq!(hours[0].1.stop, None);
    let (_, last) = &hours[1];
    assert_eq!(last.hour_since_ready, 1);
    assert_eq!(
        last.stop,
        Some(Stop {
            reason: StopReason::Stopped.into(),
            since_ready_ms: Some(3_600_200),
            exit_code: None,
            exit_since_ready_ms: None,
        })
    );
    let quality = last.peak.as_ref().unwrap().read_quality.as_ref().unwrap();
    assert!(
        quality
            .pools
            .iter()
            .all(|pool| pool.missed_slots == Some(1))
    );
}

#[tokio::test]
async fn late_wakes_never_add_up_to_a_slot_without_a_reading() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.completed_reading(1).await;
    records.ready("deployment", None, no_figures);
    node.completed_reading(2).await;
    node.lines(1).await;
    // Each wake comes 400 ms into its slot.
    node.advance(Duration::from_millis(1_400));
    node.completed_reading(3).await;
    for count in 4..=8 {
        node.advance(Duration::from_secs(1));
        node.completed_reading(count).await;
    }
    node.advance(Duration::from_millis(100));
    records.ended("deployment", LaunchEnd::Stopped, None);

    let lines = node.lines(2).await;
    let hours = memory_lines(&lines);
    let quality = hours[0].1.peak.as_ref().unwrap().read_quality.as_ref();
    for pool in &quality.unwrap().pools {
        assert_eq!((pool.usable_reads, pool.missed_slots), (Some(7), Some(0)));
    }
}

#[tokio::test]
async fn an_engine_exit_or_out_of_memory_kill_after_ready_is_its_stop_reason() {
    let cases = [
        (true, StopReason::OutOfMemoryKill, Some(137)),
        (false, StopReason::EngineExit, Some(1)),
    ];
    for (out_of_memory_killed, reason, exit_status) in cases {
        for unusable in [true, false] {
            let node = Node::new(None);
            let records = node.records();
            node.advance(Duration::from_secs(120));
            node.set_engine((41, 700), 1_000, 100);

            records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
            node.completed_reading(1).await;
            records.ready("deployment", None, no_figures);
            node.completed_reading(2).await;
            node.lines(1).await;
            node.advance(Duration::from_secs(5));
            node.completed_reading(3).await;
            if unusable {
                let exit = dotcore_runtime::WorkloadExit {
                    exit_status: exit_status.map(i64::from),
                    out_of_memory_killed,
                    exited_at: Some(node.clock.wall_now()),
                };
                records.unusable_exit(
                    "deployment",
                    &engine(42, 701),
                    dotcore_runtime::WorkloadExit {
                        exit_status: Some(99),
                        ..exit
                    },
                );
                records.unusable_exit("deployment", &engine(41, 700), exit);
            } else {
                records.ended(
                    "deployment",
                    LaunchEnd::Exited {
                        exit_status: exit_status.map(i64::from),
                        out_of_memory_killed,
                        refusal: None,
                    },
                    None,
                );
            }
            let lines = node.lines(2).await;

            assert_eq!(
                checked_hours(&lines, &[(2, 2, 4, false)]),
                [(
                    "2026-12-17".to_owned(),
                    MemoryLine {
                        scenario: None,
                        hour_since_ready: 0,
                        peak: Some(MemoryPeak {
                            coverage: None,
                            highest: Some(reading(1_000, 100)),
                            highest_total_offset_ms: 0,
                            reading_count: 2,
                            interval_ms: 1_000,
                            ..MemoryPeak::default()
                        }),
                        stop: Some(Stop {
                            reason: reason.into(),
                            since_ready_ms: Some(5_000),
                            exit_code: exit_status,
                            exit_since_ready_ms: unusable.then_some(5_000),
                        }),
                    },
                )],
                "{reason:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_running_engine_keeps_its_hours_across_a_backend_restart_and_loses_only_the_open_hour() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let node = Node::new(Some(file_sink(directory.path())));
    let before = node.records();
    node.advance(Duration::from_secs(120));
    node.set_engine((41, 700), 1_000, 100);
    before.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    before.ready("deployment", None, no_figures);
    node.completed_reading(2).await;
    node.advance(HOUR);
    node.completed_reading(3).await;
    node.lines(2).await;
    // The open hour's highest reading is lost with the backend, which stops no engine.
    node.set_engine((41, 700), 9_000, 100);
    node.advance(Duration::from_secs(60));
    node.completed_reading(4).await;
    drop(before);

    let after = node.records();
    node.advance(Duration::from_secs(29 * 60));
    node.set_engine((41, 700), 2_000, 100);
    let running = WorkloadObservation::Running(engine(41, 700));
    after.discovered([("deployment", true, &running)]);
    node.closings(&after, 1).await;
    after.observed(
        &node.collection(),
        &desired(),
        &docker_target(),
        &engine(41, 700),
    );
    let continued = node.identity(&after).await;
    node.completed_reading(5).await;
    node.advance(Duration::from_secs(30 * 60));
    node.completed_reading(6).await;
    after.ended("deployment", LaunchEnd::Stopped, None);
    let lines = node.lines(4).await;

    assert_eq!(continued.ready_at, Some(t0() + Duration::from_secs(120)));
    assert_eq!(
        checked_hours(
            &lines,
            &[(1, 1, 3599, false), (1, 1, 3599, true), (1, 1, 0, false)]
        ),
        [
            (
                "2026-12-17".to_owned(),
                MemoryLine {
                    scenario: None,
                    hour_since_ready: 0,
                    peak: Some(MemoryPeak {
                        coverage: None,
                        highest: Some(reading(1_000, 100)),
                        highest_total_offset_ms: 0,
                        reading_count: 1,
                        interval_ms: 1_000,
                        ..MemoryPeak::default()
                    }),
                    stop: None,
                },
            ),
            (
                "2026-12-17".to_owned(),
                MemoryLine {
                    scenario: None,
                    hour_since_ready: 1,
                    peak: Some(MemoryPeak {
                        coverage: None,
                        highest: Some(reading(2_000, 100)),
                        highest_total_offset_ms: 30 * 60 * 1_000,
                        reading_count: 1,
                        interval_ms: 1_000,
                        ..MemoryPeak::default()
                    }),
                    stop: None,
                },
            ),
            (
                "2026-12-17".to_owned(),
                MemoryLine {
                    scenario: None,
                    hour_since_ready: 2,
                    peak: Some(MemoryPeak {
                        coverage: None,
                        highest: Some(reading(2_000, 100)),
                        highest_total_offset_ms: 0,
                        reading_count: 1,
                        interval_ms: 1_000,
                        ..MemoryPeak::default()
                    }),
                    stop: Some(Stop {
                        reason: StopReason::Stopped.into(),
                        since_ready_ms: Some(2 * 60 * 60 * 1_000),
                        exit_code: None,
                        exit_since_ready_ms: None,
                    }),
                },
            ),
        ]
    );
}

#[tokio::test]
async fn an_engine_that_ended_while_the_backend_was_down_gets_one_stop_line_across_restarts() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let node = Node::new(Some(file_sink(directory.path())));
    let before = node.records();
    node.set_engine((41, 700), 1_000, 100);
    before.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    before.ready("deployment", None, no_figures);
    node.completed_reading(2).await;
    // The first hour closes on the next day, whose file repeats the launch line.
    node.advance(HOUR);
    node.completed_reading(3).await;
    let written = node.lines(2).await;
    drop(before);
    let stopped = WorkloadObservation::Stopped {
        workload: engine(41, 700),
        exit_status: Some(137),
        out_of_memory_killed: true,
        exited_at: None,
    };

    let after = node.records();
    node.advance(Duration::from_secs(10 * 60));
    after.discovered([("deployment", true, &stopped)]);
    node.closings(&after, 1).await;
    // The restart the pass then makes reports the same end, which is already recorded.
    after.ended(
        "deployment",
        LaunchEnd::Exited {
            exit_status: Some(137),
            out_of_memory_killed: true,
            refusal: None,
        },
        None,
    );
    let lines = node.lines(3).await;
    let again = node.records();
    again.discovered([("deployment", true, &stopped)]);
    node.closings(&again, 1).await;

    assert_eq!(written[0].1, "2026-12-17");
    assert_eq!(
        checked_hours(&node.written(), &[(1, 1, 3599, false)]),
        [
            (
                "2026-12-17".to_owned(),
                MemoryLine {
                    scenario: None,
                    hour_since_ready: 0,
                    peak: Some(MemoryPeak {
                        coverage: None,
                        highest: Some(reading(1_000, 100)),
                        highest_total_offset_ms: 0,
                        reading_count: 1,
                        interval_ms: 1_000,
                        ..MemoryPeak::default()
                    }),
                    stop: None,
                },
            ),
            (
                "2026-12-17".to_owned(),
                MemoryLine {
                    scenario: None,
                    hour_since_ready: 1,
                    // Nothing was read since the last line, and when it ended is unknown.
                    peak: None,
                    stop: Some(Stop {
                        reason: StopReason::BackendDown.into(),
                        since_ready_ms: None,
                        exit_code: Some(137),
                        exit_since_ready_ms: None,
                    }),
                },
            ),
        ]
    );
    assert_eq!(node.written(), lines);
}

#[tokio::test]
async fn an_engine_seen_running_after_a_restart_is_closed_when_dotcore_stops_it() {
    for declared in [true, false] {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let node = Node::new(Some(file_sink(directory.path())));
        let before = node.records();
        node.advance(Duration::from_secs(120));
        node.set_engine((41, 700), 1_000, 100);
        before.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
        node.reading(1).await;
        before.ready("deployment", None, no_figures);
        node.lines(1).await;
        drop(before);

        let after = node.records();
        node.advance(Duration::from_secs(5 * 60));
        let running = WorkloadObservation::Running(engine(41, 700));
        // A declared deployment's engine runs on until a hook ends it; an orphan's is stopped in
        // the same pass.
        after.discovered([("deployment", declared, &running)]);
        node.closings(&after, 1).await;
        if declared {
            assert_eq!(node.written().len(), 1, "a running engine stays open");
            after.ended("deployment", LaunchEnd::Stopped, None);
        }
        let lines = node.lines(2).await;

        assert_eq!(
            memory_lines(&lines),
            [(
                "2026-12-17".to_owned(),
                MemoryLine {
                    scenario: None,
                    hour_since_ready: 0,
                    peak: None,
                    stop: Some(Stop {
                        reason: StopReason::Stopped.into(),
                        since_ready_ms: Some(5 * 60 * 1_000),
                        exit_code: None,
                        exit_since_ready_ms: None,
                    }),
                },
            )],
            "declared: {declared}"
        );
    }
}

#[tokio::test]
async fn after_a_backend_restart_the_same_engine_keeps_its_start_number_and_ready_time() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let sink: Arc<dyn TelemetrySink> = Arc::new(crate::telemetry::FileTelemetrySink::new(
        directory.path().to_path_buf(),
    ));
    let node = Node::new(Some(Arc::clone(&sink)));
    let before = node.records();
    node.set_engine((41, 700), 1_000, 100);
    before.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    // Not a whole millisecond: the launch line keeps whole ones, and both sides read the same.
    node.advance(Duration::from_micros(300_700));
    before.ready("deployment", None, no_figures);
    node.lines(1).await;
    let before_restart = before.identity("deployment", 3);
    drop(before);
    // A damaged line from the interrupted backend is skipped.
    std::fs::OpenOptions::new()
        .append(true)
        .open(directory.path().join("records/2026-12-16.jsonl"))
        .and_then(|mut file| std::io::Write::write_all(&mut file, b"{damaged\n"))
        .expect("damage appends");

    let after = node.records();
    node.advance(Duration::from_secs(10));
    after.observed(
        &node.collection(),
        &desired(),
        &docker_target(),
        &engine(41, 700),
    );
    let continued = node.identity(&after).await;
    // The engine crashed while the backend was down: its restart numbers after it.
    after.ended(
        "deployment",
        LaunchEnd::Exited {
            exit_status: None,
            refusal: None,
            out_of_memory_killed: false,
        },
        None,
    );
    after.started(node.mark(), &desired(), &docker_target(), &engine(42, 900));
    let restarted = node.identity(&after).await;
    // An engine the backend never saw start, with no line on disk, is numbered after them, the
    // restart's number included although its line isn't written before it is ready.
    let other = node.records();
    other.observed(
        &node.collection(),
        &desired(),
        &docker_target(),
        &engine(43, 100),
    );
    let unknown = node.identity(&other).await;

    assert_eq!(
        continued,
        LaunchIdentity {
            key: key(1),
            ready_at: Some(t0() + Duration::from_millis(300)),
        }
    );
    assert_eq!(
        before_restart,
        Some(continued),
        "the same number and ready time before and after the restart"
    );
    assert_eq!(
        restarted,
        LaunchIdentity {
            key: key(2),
            ready_at: None,
        }
    );
    assert_eq!(
        unknown,
        LaunchIdentity {
            key: key(3),
            ready_at: None,
        },
        "a number given out is never given out again"
    );
    assert_eq!(
        node.launches(1).await.len(),
        1,
        "the continued line isn't rewritten"
    );
}

#[tokio::test]
async fn a_size_cap_that_removes_recent_days_keeps_the_running_engine_and_its_numbering_across_a_restart()
 {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let node = Node::new(Some(file_sink(directory.path())));
    let before = node.records();
    node.set_engine((41, 700), 1_000, 100);
    before.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    node.advance(Duration::from_millis(300));
    before.ready("deployment", None, no_figures);
    node.lines(1).await;
    node.next_reading_scheduled().await;
    // The engine sits idle across three more days, repeating its launch line in each file.
    for day in ["2026-12-17", "2026-12-18", "2026-12-19"] {
        node.advance(Duration::from_secs(24 * 60 * 60));
        wait("the launch line of the new day", || {
            node.written().iter().any(|(line, last_day)| {
                matches!(line.line, Some(Line::Launch(_))) && last_day == day
            })
        })
        .await;
        node.next_reading_scheduled().await;
    }
    drop(before);

    // A cap far below the files' size takes every day it may.
    let report = crate::telemetry::RecordPruner::for_test(
        directory.path().to_path_buf(),
        crate::telemetry::RetentionPolicy {
            max_age: Duration::from_secs(30 * 24 * 60 * 60),
            max_bytes: 1,
            pass_interval: HOUR,
        },
    )
    .prune(dotcore_domain::clock::Clock::wall_now(&node.clock));
    let after = node.records();
    after.observed(
        &node.collection(),
        &desired(),
        &docker_target(),
        &engine(41, 700),
    );
    let continued = node.identity(&after).await;
    after.ended(
        "deployment",
        LaunchEnd::Exited {
            exit_status: None,
            refusal: None,
            out_of_memory_killed: false,
        },
        None,
    );
    after.started(node.mark(), &desired(), &docker_target(), &engine(42, 900));
    let restarted = node.identity(&after).await;

    assert_eq!(
        report.removed,
        ["2026-12-16.jsonl", "2026-12-17.jsonl"],
        "the two newest days stay"
    );
    assert_eq!(
        continued,
        LaunchIdentity {
            key: key(1),
            ready_at: Some(t0() + Duration::from_millis(300)),
        },
        "the running engine's launch line survived in the newest file"
    );
    assert_eq!(
        restarted,
        LaunchIdentity {
            key: key(2),
            ready_at: None,
        }
    );
}

#[tokio::test]
async fn an_unreadable_day_file_leaves_the_others_read_and_keeps_its_launch_open() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let node = Node::new(Some(file_sink(directory.path())));
    let before = node.records();
    node.set_engine((41, 700), 1_000, 100);
    before.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    node.advance(Duration::from_millis(300));
    before.ready("deployment", None, no_figures);
    node.lines(1).await;
    drop(before);
    // A day file that can't be read: a folder where the file should be.
    std::fs::create_dir(directory.path().join("records/2026-12-15.jsonl")).expect("unreadable day");

    let after = node.records();
    after.observed(
        &node.collection(),
        &desired(),
        &docker_target(),
        &engine(41, 700),
    );
    let continued = node.identity(&after).await;

    assert_eq!(
        continued,
        LaunchIdentity {
            key: key(1),
            ready_at: Some(t0() + Duration::from_millis(300)),
        },
        "the running engine is matched to its line in the readable file"
    );
}

#[test]
fn a_launch_whose_newest_line_is_on_or_before_an_unread_day_is_never_taken_as_open() {
    let ready = |record_id: &str, engine_start: u64, last_day: &str| RecordedLine {
        line: RecordLine {
            record_id: record_id.to_owned(),
            key: Some(key(engine_start)),
            line: Some(Line::Launch(LaunchLine {
                started_at_unix_ms: Some(T0_SECONDS * 1_000),
                startup: Some(Startup {
                    outcome: StartupOutcome::Ready.into(),
                    ..Startup::default()
                }),
                ..LaunchLine::default()
            })),
        },
        last_day: last_day.to_owned(),
    };
    let lines = [
        ready("before", 1, "2026-12-14"),
        ready("same-day", 2, "2026-12-15"),
        ready("after", 3, "2026-12-16"),
    ];

    let open = OpenLaunches::index(&lines, Some("2026-12-15"));

    // A stop line in the unread file would close the first two.
    assert_eq!(
        [1, 2, 3].map(|start| open.take(&key(start)).is_some()),
        [false, false, true]
    );
}

#[tokio::test]
async fn started_and_rediscovered_launch_lines_keep_safe_arguments_and_mask_copies() {
    use dotcore_proto::dotcore::model::{
        private::v1::{EngineSecret, ModelLaunchInputs},
        v1::{PortableModelLaunchArgumentToken, portable_model_launch_argument_token::Value},
    };
    use prost::Message as _;

    let custom = [
        "--seed",
        "7",
        "--api-key",
        "PRIVATE-key",
        "--label=copy-PRIVATE-key",
        "--cache=/private/cache",
        "--label=PRIVATE-engine",
        "--seed",
        "7",
    ];
    let mut declaration = declaration();
    let Some(ModelDeploymentSnapshotSource::Local(local)) = declaration
        .snapshot
        .as_mut()
        .and_then(|snapshot| snapshot.source.as_mut())
    else {
        panic!("local snapshot expected");
    };
    local
        .desired_launch_plan
        .as_mut()
        .unwrap()
        .arguments
        .extend(
            (0..custom.len() as u32).map(|index| PortableModelLaunchArgumentToken {
                value: Some(Value::CustomArgumentIndex(index)),
            }),
        );
    let assignment = ModelAssignment {
        declaration: Some(declaration),
        launch_inputs: Some(ModelLaunchInputs {
            custom_arguments: custom.map(str::to_owned).into(),
            ..Default::default()
        }),
        redaction: vec![EngineSecret {
            parameter_id: "key".into(),
            value: "PRIVATE-engine".into(),
        }],
    };

    for started in [true, false] {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);
        if started {
            records.started(node.mark(), &assignment, &docker_target(), &engine(41, 700));
        } else {
            records.observed(
                &node.collection(),
                &assignment,
                &docker_target(),
                &engine(41, 700),
            );
        }
        node.reading(1).await;
        records.ended("deployment", LaunchEnd::Stopped, None);
        let lines = node.launches(1).await;
        let line = &lines[0].0;
        assert!(
            !line
                .encode_to_vec()
                .windows(7)
                .any(|bytes| bytes == b"PRIVATE")
        );
        let Some(Line::Launch(launch)) = &line.line else {
            panic!("launch line expected");
        };
        assert_eq!(launch.started_at_unix_ms.is_some(), started);
        let actual = launch.inputs.as_ref().unwrap();
        let expected = [
            "--seed",
            "7",
            "--api-key",
            "<redacted>",
            "--label=copy-[REDACTED]",
            "--cache=<path>",
            "--label=[REDACTED]",
            "--seed",
            "7",
        ];
        assert_eq!(actual.custom_argument_tokens, expected);
        let mut command = inputs().launch_argument_tokens;
        command.extend(expected.map(str::to_owned));
        assert_eq!(actual.launch_argument_tokens, command);
    }
}

#[tokio::test]
async fn an_engine_found_running_records_nothing_of_the_memory_before_it_started() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    records.observed(
        &node.collection(),
        &desired(),
        &docker_target(),
        &engine(41, 700),
    );
    node.reading(1).await;
    records.ended(
        "deployment",
        LaunchEnd::Exited {
            exit_status: Some(1),
            out_of_memory_killed: false,
            refusal: None,
        },
        None,
    );
    let lines = node.launches(1).await;

    let Some(Line::Launch(launch)) = &lines[0].0.line else {
        panic!("launch line expected");
    };
    assert_eq!(
        (
            launch.started_at_unix_ms,
            launch
                .inputs
                .as_ref()
                .expect("inputs")
                .free_before_start
                .clone(),
        ),
        (None, None),
        "its start and the memory free before it are unknown"
    );
}

#[tokio::test]
async fn a_replaced_launch_ends_unknown_in_its_generation_and_stopped_by_a_new_one() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    node.reading(1).await;
    records.ready("deployment", None, no_figures);
    node.lines(1).await;
    node.advance(Duration::from_secs(5));
    // Another instance in the same generation: how the first one ended went unseen.
    node.set_engine((42, 900), 1_000, 100);
    records.observed(
        &node.collection(),
        &desired(),
        &docker_target(),
        &engine(42, 900),
    );
    node.lines(2).await;
    // Its startup ends unseen too when a new generation replaces it, which Dotcore stopped.
    let next_generation = ModelDeploymentDeclaration {
        lifecycle_generation: 4,
        ..declaration()
    };
    records.started(
        node.mark(),
        &assigned(next_generation),
        &docker_target(),
        &engine(43, 100),
    );
    let lines = node.launches(2).await;

    assert_eq!(
        memory_lines(&node.written())
            .into_iter()
            .map(|(_, line)| line.stop.map(|stop| stop.reason()))
            .collect::<Vec<_>>(),
        [Some(StopReason::Unknown)]
    );
    assert_eq!(
        lines
            .iter()
            .map(|(line, _)| {
                let Some(Line::Launch(launch)) = &line.line else {
                    panic!("launch line expected");
                };
                (
                    line.key.clone().expect("key").engine_start,
                    launch.startup.as_ref().expect("startup").outcome(),
                )
            })
            .collect::<Vec<_>>(),
        [(1, StartupOutcome::Ready), (2, StartupOutcome::Stopped)]
    );
}

#[tokio::test]
async fn a_launch_is_starting_until_its_engine_is_ready_or_ends() {
    let node = Node::new(None);
    let records = node.records();
    node.set_engine((41, 700), 1_000, 100);

    let before = records.starting("deployment");
    records.started(node.mark(), &desired(), &docker_target(), &engine(41, 700));
    let started = records.starting("deployment");
    records.ready("deployment", None, no_figures);
    let ready = records.starting("deployment");
    records.started(node.mark(), &desired(), &docker_target(), &engine(42, 900));
    let restarted = records.starting("deployment");
    records.ended("deployment", LaunchEnd::Stopped, None);

    assert_eq!(
        [
            before,
            started,
            ready,
            restarted,
            records.starting("deployment")
        ],
        [false, true, false, true, false]
    );
}

#[test]
fn a_rediscovered_engine_is_matched_only_by_its_own_instance() {
    let line = |start: u64, instance: &str| RecordedLine {
        line: RecordLine {
            record_id: format!("record-{start}"),
            key: Some(key(start)),
            line: Some(Line::Launch(LaunchLine {
                workload_instance_id: instance.to_owned(),
                ..LaunchLine::default()
            })),
        },
        last_day: "2026-12-16".to_owned(),
    };
    let disk = DiskLaunches::index(
        vec![line(1, "workload-a#41-700"), line(2, "workload-a#42-900")].into(),
        BTreeMap::from([
            (("deployment".to_owned(), 3), 5),
            (("deployment".to_owned(), 6), 9),
        ]),
    );
    let generation = ("deployment".to_owned(), 3);

    assert_eq!(
        disk.highest_start(&generation),
        5,
        "a pruned launch's start number still counts"
    );
    assert_eq!(disk.highest_start(&("deployment".to_owned(), 6)), 9);
    assert_eq!(
        disk.find(&generation, "workload-a#41-700")
            .map(|found| found.line.record_id.as_str()),
        Some("record-1")
    );
    assert_eq!(disk.find(&generation, "workload-a#43-100"), None);
    assert_eq!(disk.highest_start(&("deployment".to_owned(), 4)), 0);
}

/// A node's clock, memory and runtime, and the records its launches write.
/// What one pass finds of an engine whose runtime still runs it, unless said otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Found {
    /// Its memory on every GPU.
    Measured,

    /// A complete listing without it on any GPU.
    Gone,

    /// A complete listing without it on the first GPU only.
    GoneFromFirst,

    /// A complete listing without it on the second GPU only.
    GoneFromSecond,

    /// As [`Self::Gone`], with a process on the GPU no earlier pass saw.
    GoneBesideStranger,

    /// As [`Self::Gone`], with host memory that can't be read.
    GoneWithoutHost,

    /// As [`Self::Gone`], while the runtime no longer names the process.
    GoneUnnamed,

    /// Its row without a byte count.
    WithoutBytes,

    /// A process listing that failed.
    ListingFailed,
}

/// How the runtime was asked to stop the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Requested {
    Never,

    /// Half a second before the pass at this index.
    Before(usize),

    /// As [`Self::Before`], but the runtime refused.
    RefusedBefore(usize),

    /// Refused half a second before the pass at this index, then taken before the next one.
    RefusedThenBefore(usize),
}

/// One engine's memory passes from ready until it stopped, and what its stop line must say.
pub(crate) struct ReleaseCase {
    pub(crate) name: &'static str,
    pub(crate) gpus: usize,
    pub(crate) unified: bool,

    /// One pass a second, the first at ready.
    passes: Vec<Found>,
    requested: Requested,
    end: LaunchEnd,

    /// Usable, released and missed slots of each GPU, host memory and the total.
    pub(crate) slots: Vec<(u32, u32, u32)>,
}

impl ReleaseCase {
    /// Records the engine's start, passes and stop, and returns its stop line.
    pub(crate) async fn record(&self) -> MemoryLine {
        let devices = &["GPU-a", "GPU-b"][..self.gpus];
        let node = Node::with_inventory(None, collected_on(devices, self.unified));
        let records = node.records();
        let target = ExecutionTarget {
            accelerator_device_ids: devices.iter().map(|&id| id.to_owned()).collect(),
            ..docker_target()
        };
        node.set_found(devices, Found::Measured);
        records.started(node.mark(), &desired(), &target, &engine(41, 700));
        node.completed_reading(1).await;

        let half = Duration::from_millis(500);
        let mut request = None;
        for (index, &found) in self.passes.iter().enumerate() {
            if index > 0 {
                node.advance(half);
            }
            if self.requested == Requested::RefusedThenBefore(index.saturating_sub(1)) {
                request = None;
            }
            if matches!(
                self.requested,
                Requested::Before(at) | Requested::RefusedBefore(at) if at == index
            ) || matches!(
                self.requested,
                Requested::RefusedThenBefore(at) if index == at || index == at + 1
            ) {
                request = records.stop_requested("deployment", &engine(41, 700));
                assert!(request.is_some(), "{}", self.name);
            }
            node.set_found(devices, found);
            if index == 0 {
                records.ready("deployment", None, no_figures);
            } else {
                node.advance(half);
            }
            node.completed_reading(2 + index).await;
            if index == 0 {
                node.lines(1).await;
            }
        }
        node.advance(half);
        let exited = node.clock.wall_now();
        node.advance(Duration::from_millis(100));
        if let Some(request) = request
            && !matches!(self.requested, Requested::RefusedBefore(_))
        {
            request.confirm();
        }
        records.ended("deployment", self.end.clone(), Some(exited));

        let mut lines = memory_lines(&node.lines(2).await);
        assert_eq!(lines.len(), 1, "{}", self.name);
        lines.remove(0).1
    }
}

/// Stops whose engine leaves the driver's listing before its process exits, and passes that look
/// like one but prove nothing.
pub(crate) fn release_cases() -> Vec<ReleaseCase> {
    use Found::*;
    use Requested::*;

    let case = |name, passes: &[Found], requested, slots: [(u32, u32, u32); 3]| ReleaseCase {
        name,
        gpus: 1,
        unified: false,
        passes: passes.to_vec(),
        requested,
        end: LaunchEnd::Stopped,
        slots: slots.to_vec(),
    };
    let crash = LaunchEnd::Exited {
        exit_status: Some(137),
        out_of_memory_killed: false,
        refusal: None,
    };
    let refused = [(2, 0, 1), (3, 0, 0), (2, 0, 1)];
    vec![
        case(
            "a requested stop",
            &[Measured, Measured, Gone, Gone],
            Before(2),
            [(2, 2, 0), (4, 0, 0), (2, 2, 0)],
        ),
        ReleaseCase {
            unified: true,
            ..case(
                "a requested stop on a unified GPU",
                &[Measured, Measured, Gone],
                Before(1),
                [(2, 1, 0), (3, 0, 0), (2, 1, 0)],
            )
        },
        ReleaseCase {
            gpus: 2,
            slots: vec![(1, 2, 0), (2, 1, 0), (3, 0, 0), (1, 2, 0)],
            ..case(
                "GPUs released one after the other",
                &[Measured, GoneFromFirst, Gone],
                Before(1),
                [(0, 0, 0); 3],
            )
        },
        ReleaseCase {
            gpus: 2,
            slots: vec![(1, 0, 2), (3, 0, 0), (3, 0, 0), (1, 0, 2)],
            ..case(
                "a GPU left without a stop request",
                &[Measured, GoneFromFirst, GoneFromFirst],
                Never,
                [(0, 0, 0); 3],
            )
        },
        case(
            "host memory that can't be read",
            &[Measured, Measured, GoneWithoutHost],
            Before(2),
            [(2, 1, 0), (2, 0, 1), (2, 0, 1)],
        ),
        case(
            "a stop nobody requested",
            &[Measured, Measured, Gone],
            Never,
            refused,
        ),
        case(
            "a request the runtime refused",
            &[Measured, Measured, Gone],
            RefusedBefore(2),
            refused,
        ),
        case(
            "an engine gone between a refused request and the next one",
            &[Measured, Gone, Gone],
            RefusedThenBefore(1),
            [(1, 1, 1), (3, 0, 0), (1, 1, 1)],
        ),
        ReleaseCase {
            gpus: 2,
            slots: vec![(2, 0, 1), (2, 1, 0), (3, 0, 0), (1, 1, 1)],
            ..case(
                "a GPU the engine returned to as it left the other",
                &[Measured, GoneFromFirst, GoneFromSecond],
                Before(1),
                [(0, 0, 0); 3],
            )
        },
        ReleaseCase {
            end: crash.clone(),
            ..case("a crash", &[Measured, Measured, Gone], Never, refused)
        },
        ReleaseCase {
            end: crash,
            ..case(
                "a crash while a stop was requested",
                &[Measured, Measured, Gone],
                Before(2),
                refused,
            )
        },
        case(
            "a failed listing",
            &[Measured, Measured, ListingFailed],
            Before(2),
            refused,
        ),
        case(
            "a row without bytes",
            &[Measured, Measured, WithoutBytes],
            Before(2),
            refused,
        ),
        case(
            "a process never seen beside the engine",
            &[Measured, Measured, GoneBesideStranger],
            Before(2),
            refused,
        ),
        case(
            "a process the runtime no longer names",
            &[Measured, Measured, GoneUnnamed],
            Before(2),
            [(2, 0, 1), (2, 0, 1), (2, 0, 1)],
        ),
        case(
            "an engine gone before the request",
            &[Measured, Gone, Gone],
            Before(2),
            [(1, 0, 2), (3, 0, 0), (1, 0, 2)],
        ),
        case(
            "an engine measured again",
            &[Measured, Gone, Measured],
            Before(1),
            refused,
        ),
        case(
            "an engine shown again without bytes",
            &[Measured, Gone, WithoutBytes],
            Before(1),
            [(1, 0, 2), (3, 0, 0), (1, 0, 2)],
        ),
        case(
            "an engine never measured once ready",
            &[Gone, Gone],
            Before(1),
            [(0, 0, 2), (2, 0, 0), (0, 0, 2)],
        ),
    ]
}

/// An attribution recording the launch of `desired`, found running as `workload` on Docker.
pub(in crate::model::realizer) fn recording_attribution(
    desired: &ModelDeploymentDeclaration,
    workload: ObservedWorkload,
) -> AcceleratorAttribution {
    let node = Node::new(None);
    let attribution = AcceleratorAttribution::new(Arc::clone(&node.source))
        .with_launch_recording(Some(node.recording()));
    attribution.engine_observed(
        &assigned(desired.clone()),
        &docker_target(),
        &WorkloadObservation::Running(workload),
    );
    attribution
}

struct Node {
    clock: VirtualClock,
    sink: Arc<dyn TelemetrySink>,
    lines: Option<Arc<MemorySink>>,
    memory: Arc<FakeMemory>,
    port: Arc<FakePort>,
    inventory: HardwareInventoryPublisher,
    source: Arc<dyn HardwareInventorySource>,
}

impl Node {
    /// A node recording to `sink`, or to memory without one.
    fn new(sink: Option<Arc<dyn TelemetrySink>>) -> Self {
        Self::with_inventory(sink, collected())
    }

    /// As [`Self::new`], on the hardware `inventory` collected.
    fn with_inventory(
        sink: Option<Arc<dyn TelemetrySink>>,
        collected: HardwareInventoryEntry,
    ) -> Self {
        let lines = sink.is_none().then(|| Arc::new(MemorySink::default()));
        let sink = sink.unwrap_or_else(|| {
            Arc::clone(lines.as_ref().expect("memory sink")) as Arc<dyn TelemetrySink>
        });
        let (inventory, source) = HardwareInventoryPublisher::new();
        inventory.publish(&SiteNodeId::for_test("node-a"), collected);
        Self {
            clock: VirtualClock::starting_at(t0()),
            sink,
            lines,
            memory: Arc::new(FakeMemory::default()),
            port: Arc::new(FakePort::default()),
            inventory,
            source: Arc::new(source),
        }
    }

    /// Launch records of a backend process on this node.
    fn records(&self) -> LaunchRecords {
        LaunchRecords::new(
            self.recording(),
            Some(Arc::clone(&self.port) as Arc<dyn ProcessMemoryPort>),
        )
    }

    fn recording(&self) -> LaunchRecording {
        LaunchRecording {
            sink: Arc::clone(&self.sink),
            memory: Arc::clone(&self.memory) as Arc<dyn HardwareSnapshotSource + Send + Sync>,
            node_revision: None,
            timing: TelemetryTiming {
                startup_reading_interval: Duration::from_millis(250),
                ready_reading_interval: Duration::from_secs(1),
                memory_line_interval: HOUR,
                record_retention: Duration::from_secs(30 * 24 * 60 * 60),
                record_prune_interval: HOUR,
                request_batch_interval: Duration::from_secs(60),
                sample_budget_window: HOUR,
            },
            clock: Arc::new(self.clock.clone()),
        }
    }

    fn collection(&self) -> HardwareCollection {
        let _ = &self.inventory;
        self.source.collection()
    }

    /// Marks an engine start; its memory read isn't one of the launch's readings, so it isn't
    /// counted among them.
    fn mark(&self) -> EngineStartMark {
        let before_start = self.memory.sample_memory();
        self.memory.reads.fetch_sub(1, Ordering::SeqCst);
        EngineStartMark {
            early: None,
            instant: self.clock.now(),
            at: self.clock.wall_now(),
            collection: self.collection(),
            before_start: Some(before_start),
            engine_cache: None,
        }
    }

    fn advance(&self, by: Duration) {
        self.clock.advance(by);
    }

    /// The engine process `(id, start token)` holds `gpu` MiB on its GPU and `host` MiB of
    /// host memory.
    fn set_engine(&self, engine: (u32, u64), gpu: u64, host: u64) {
        *self.port.process.lock().unwrap() = Some(identity("node-a", engine.0, engine.1));
        *self.memory.sample.lock().expect("sample") = sample(engine, Some(gpu * MIB));
        *self.port.host.lock().expect("host") = Some(host * MIB);
    }

    /// As [`Self::set_engine`], with another workload holding `others` MiB on the GPU and
    /// `host_used` MiB of the host's memory used in all.
    fn set_shared(&self, engine: (u32, u64), gpu: u64, host: u64, others: u64, host_used: u64) {
        *self.memory.sample.lock().expect("sample") =
            sample_with(engine, Some(gpu * MIB), others, host_used);
        *self.port.host.lock().expect("host") = Some(host * MIB);
    }

    /// The engine holds `gpu` MiB on its GPU and its host memory can't be read.
    fn set_host_unavailable(&self, engine: (u32, u64), gpu: u64) {
        *self.memory.sample.lock().expect("sample") = sample(engine, Some(gpu * MIB));
        *self.port.host.lock().expect("host") = None;
    }

    /// Neither the GPU rows nor the host memory can be read.
    fn set_unavailable(&self) {
        let mut unavailable = sample((41, 700), None);
        unavailable.accelerator_processes =
            AcceleratorProcessObservation::Unavailable(ObservationUnavailable {
                code: "PROCESS_OBSERVATION_UNAVAILABLE".to_owned(),
                message: "unavailable".to_owned(),
            });
        *self.memory.sample.lock().expect("sample") = unavailable;
        *self.port.host.lock().expect("host") = None;
    }

    /// What the next pass finds of the engine on `devices`.
    fn set_found(&self, devices: &[&str], found: Found) {
        let on_first = !matches!(
            found,
            Found::Gone
                | Found::GoneFromFirst
                | Found::GoneBesideStranger
                | Found::GoneWithoutHost
                | Found::GoneUnnamed
        );
        let bytes = (found != Found::WithoutBytes).then_some(1_000 * MIB);
        let mut rows = Vec::new();
        for (index, device) in devices.iter().enumerate() {
            rows.push(process(device, 99, 1, Some(500 * MIB)));
            let shown = if index == 0 {
                on_first
            } else {
                found == Found::GoneFromFirst || on_first && found != Found::GoneFromSecond
            };
            if shown {
                rows.push(process(device, 41, 700, bytes));
            }
        }
        if found == Found::GoneBesideStranger {
            rows.push(process(devices[0], 98, 1, Some(MIB)));
        }
        let mut sample = sample((41, 700), None);
        sample.accelerators = devices
            .iter()
            .map(|&device| AcceleratorSample {
                memory_total_bytes: Some(32_000 * MIB),
                memory_used_bytes: Some(4_000 * MIB),
                ..AcceleratorSample::new(device.to_owned())
            })
            .collect();
        let AcceleratorProcessObservation::Observed(vendors) = &mut sample.accelerator_processes
        else {
            unreachable!()
        };
        vendors[0].result = if found == Found::ListingFailed {
            AcceleratorVendorProcessResult::Unavailable(ObservationUnavailable::default())
        } else {
            AcceleratorVendorProcessResult::Observed(rows)
        };
        *self.memory.sample.lock().expect("sample") = sample;
        *self.port.process.lock().unwrap() =
            (found != Found::GoneUnnamed).then(|| identity("node-a", 41, 700));
        *self.port.host.lock().expect("host") =
            (found != Found::GoneWithoutHost).then_some(100 * MIB);
    }

    /// The engine's process is gone, with its GPU rows and host memory.
    fn set_exited(&self) {
        *self.port.process.lock().unwrap() = None;
        *self.memory.sample.lock().expect("sample") = sample((41, 700), None);
        *self.port.host.lock().expect("host") = None;
    }

    /// Waits until `count` readings were taken.
    async fn reading(&self, count: usize) {
        wait("readings", || {
            self.memory.reads.load(Ordering::SeqCst) >= count
        })
        .await;
    }

    async fn completed_reading(&self, count: usize) {
        self.reading(count).await;
        self.next_reading_scheduled().await;
    }

    /// Waits for the single recorder to schedule its next sample. Advancing the clock during
    /// a file write would move that deadline past the reading the test expects.
    async fn next_reading_scheduled(&self) {
        real_time::bound(Duration::from_secs(10), self.clock.next_wake())
            .await
            .expect("next memory reading scheduled");
    }

    /// Waits for `count` lines and returns them with their day.
    async fn lines(&self, count: usize) -> Vec<(RecordLine, String)> {
        wait("record lines", || self.written().len() >= count).await;
        self.written()
    }

    /// Waits for `count` launch lines and returns them with their day.
    async fn launches(&self, count: usize) -> Vec<(RecordLine, String)> {
        let launches = || {
            self.written()
                .into_iter()
                .filter(|(line, _)| matches!(line.line, Some(Line::Launch(_))))
                .collect::<Vec<_>>()
        };
        wait("launch lines", || launches().len() >= count).await;
        launches()
    }

    fn written(&self) -> Vec<(RecordLine, String)> {
        match &self.lines {
            Some(lines) => lines.lines.lock().expect("lines").clone(),
            None => self
                .sink
                .recorded_launches_and_memory()
                .lines
                .into_iter()
                .map(|recorded| (recorded.line, recorded.last_day))
                .collect(),
        }
    }

    /// Waits until `count` launch tasks of `records` ended.
    async fn finished(&self, records: &LaunchRecords, count: usize) {
        wait("ended launch tasks", || {
            records.context.finished.load(Ordering::SeqCst) >= count
        })
        .await;
    }

    /// Waits until `records` handled `count` closings of open launches on disk.
    async fn closings(&self, records: &LaunchRecords, count: usize) {
        wait("handled closings", || {
            records.context.closings_done.load(Ordering::SeqCst) >= count
        })
        .await;
    }

    async fn identity(&self, records: &LaunchRecords) -> LaunchIdentity {
        wait("launch identity", || {
            records.identity("deployment", 3).is_some()
        })
        .await;
        records.identity("deployment", 3).expect("identity")
    }
}

async fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "{what} never came");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Record lines kept in memory with their day.
#[derive(Default)]
struct MemorySink {
    lines: Mutex<Vec<(RecordLine, String)>>,
}

impl TelemetrySink for MemorySink {
    fn reserve_start(&self, _: &str, _: u64, minimum: u64) -> Option<u64> {
        Some(minimum)
    }
    fn record_line(&self, line: &RecordLine, day: &str) {
        self.lines
            .lock()
            .expect("lines")
            .push((line.clone(), day.to_owned()));
    }

    fn recorded_launches_and_memory(&self) -> ReadBackLines {
        ReadBackLines::default()
    }
}

/// Unblock the disk worker on assertion failure as well as on normal release.
struct ReleaseDisk<'a>(&'a BlockedSink);

impl Drop for ReleaseDisk<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// A sink whose reads and writes block until released, as a stalled disk does.
#[derive(Default)]
struct BlockedSink {
    allow_reads: bool,
    entered: AtomicBool,
    released: Mutex<bool>,
    changed: std::sync::Condvar,
    lines: MemorySink,
}

impl BlockedSink {
    async fn blocked(&self) {
        wait("blocked disk operation", || {
            self.entered.load(Ordering::SeqCst)
        })
        .await;
    }

    fn release(&self) {
        *self.released.lock().expect("gate") = true;
        self.changed.notify_all();
    }

    fn wait(&self) {
        self.entered.store(true, Ordering::SeqCst);
        let released = self.released.lock().expect("gate");
        let _released = self
            .changed
            .wait_while(released, |released| !*released)
            .expect("gate");
    }
}

impl TelemetrySink for BlockedSink {
    fn reserve_start(&self, _: &str, _: u64, minimum: u64) -> Option<u64> {
        self.wait();
        Some(minimum)
    }

    fn record_line(&self, line: &RecordLine, day: &str) {
        self.wait();
        self.lines.record_line(line, day);
    }

    fn recorded_launches_and_memory(&self) -> ReadBackLines {
        if !self.allow_reads {
            self.wait();
        }
        self.lines
            .lines
            .lock()
            .expect("lines")
            .iter()
            .map(|(line, day)| RecordedLine {
                line: line.clone(),
                last_day: day.clone(),
            })
            .collect::<Vec<_>>()
            .into()
    }
}

/// The node's memory, counting each light read.
struct FakeMemory {
    block: Mutex<Option<Arc<BlockedSink>>>,
    sample: Mutex<MemorySample>,
    reads: AtomicUsize,
}

impl Default for FakeMemory {
    fn default() -> Self {
        Self {
            sample: Mutex::new(sample((41, 700), None)),
            block: Mutex::new(None),
            reads: AtomicUsize::new(0),
        }
    }
}

impl HardwareSnapshotSource for FakeMemory {
    fn collect_snapshot(&self) -> HardwareSnapshot {
        HardwareSnapshot::default()
    }

    fn sample(&self) -> HardwareSample {
        HardwareSample::default()
    }

    fn sample_memory(&self) -> MemorySample {
        let sample = self.sample.lock().expect("sample").clone();
        self.reads.fetch_add(1, Ordering::SeqCst);
        let block = self.block.lock().unwrap().take();
        if let Some(gate) = block {
            gate.wait();
        }
        sample
    }
}

/// The runtime's host memory answer: a control group figure, or unavailable without one.
#[derive(Default)]
struct FakePort {
    reads: AtomicUsize,
    process: Mutex<Option<HostProcessIdentity>>,
    footprint: Mutex<Option<u64>>,
    block: Mutex<Option<oneshot::Receiver<()>>>,
    estimate: AtomicBool,
    host: Mutex<Option<u64>>,
}

impl ProcessMemoryPort for FakePort {
    fn observe<'a>(
        &'a self,
        _: &'a str,
        _: &'a WorkloadId,
        _: Option<&'a HostProcessIdentity>,
    ) -> Pin<Box<dyn Future<Output = RuntimeMemoryReading> + Send + 'a>> {
        Box::pin(std::future::ready(RuntimeMemoryReading::NotReported))
    }

    fn read<'a>(
        &'a self,
        _: &'a str,
        _: &'a WorkloadId,
    ) -> Pin<Box<dyn Future<Output = Option<ProcessMemoryObservation>> + Send + 'a>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let process = self.process.lock().unwrap().clone();
        let memory = self
            .footprint
            .lock()
            .unwrap()
            .map_or(ProcessMemory::NotReported, |bytes| {
                ProcessMemory::Available { bytes }
            });
        let block = self.block.lock().unwrap().take();
        let host = match *self.host.lock().expect("host") {
            Some(bytes) if self.estimate.load(Ordering::SeqCst) => HostMemory::Estimate { bytes },
            Some(bytes) => HostMemory::ControlGroup { bytes },
            None => HostMemory::Unavailable(ProcessMemoryUnavailable::Read(anyhow::anyhow!(
                "unreadable"
            ))),
        };
        Box::pin(async move {
            if let Some(block) = block {
                block.await.unwrap();
            }
            Some(ProcessMemoryObservation {
                observed_at: UNIX_EPOCH,
                memory,
                host,
                process,
            })
        })
    }
}

/// A memory sample with the engine process's row at `bytes`, another workload's at 500 MiB,
/// 4,000 MiB used on the device and 24,000 of 64,000 MiB used on the host.
fn sample(engine: (u32, u64), bytes: Option<u64>) -> MemorySample {
    sample_with(engine, bytes, 500, 24_000)
}

/// A memory sample with the engine process's row at `bytes`, another workload's at `others` MiB,
/// 4,000 MiB used on the device and `host_used` of 64,000 MiB used on the host.
fn sample_with(
    (process_id, start_token): (u32, u64),
    bytes: Option<u64>,
    others: u64,
    host_used: u64,
) -> MemorySample {
    MemorySample {
        host: Some(HostMemorySample {
            total_bytes: 64_000 * MIB,
            available_bytes: (64_000 - host_used) * MIB,
            cached_bytes: None,
        }),
        accelerators: vec![AcceleratorSample {
            memory_total_bytes: Some(32_000 * MIB),
            memory_used_bytes: Some(4_000 * MIB),
            ..AcceleratorSample::new("GPU-a".to_owned())
        }],
        accelerator_processes: AcceleratorProcessObservation::Observed(vec![
            AcceleratorVendorProcessObservation {
                vendor: AcceleratorVendor::Nvidia,
                result: AcceleratorVendorProcessResult::Observed(
                    bytes
                        .map(|bytes| process("GPU-a", process_id, start_token, Some(bytes)))
                        .into_iter()
                        .chain([process("GPU-a", 99, 1, Some(others * MIB))])
                        .collect(),
                ),
            },
        ]),
    }
}

/// The memory lines among `lines`, each with its day, checked to name the test launch.
fn memory_lines(lines: &[(RecordLine, String)]) -> Vec<(String, MemoryLine)> {
    lines
        .iter()
        .filter_map(|(line, day)| match &line.line {
            Some(Line::Memory(memory)) => {
                assert_eq!(line.key, Some(key(1)), "memory line of the launch");
                Some((day.clone(), memory.clone()))
            }
            _ => None,
        })
        .collect()
}

fn file_sink(directory: &std::path::Path) -> Arc<dyn TelemetrySink> {
    Arc::new(crate::telemetry::FileTelemetrySink::new(
        directory.to_path_buf(),
    ))
}

fn reading(gpu: u64, host: u64) -> MemoryReading {
    MemoryReading {
        gpus: vec![GpuReading {
            bytes: gpu * MIB,
            others_bytes: Some(500 * MIB),
            device_used_bytes: Some(4_000 * MIB),
        }],
        host_bytes: Some(host * MIB),
        total_bytes: Some((gpu + host) * MIB),
        host_used_increase_bytes: None,
        others_host_bytes: Some((24_000 - host) * MIB),
    }
}

/// The node's collection before the engine starts: 2,000 of 32,000 MiB used on its GPU.
fn collected() -> HardwareInventoryEntry {
    HardwareInventoryEntry::succeeded(
        NodeHardwareObservation {
            snapshot: HardwareSnapshot {
                observed_at: Some(timestamp(10)),
                host: Some(HostObservation {
                    result: Some(host_observation::Result::Facts(HostFacts {
                        operating_system_or_kernel: "Linux 24.04 Ubuntu".to_owned(),
                        kernel_version: "6.12.0-55-generic".to_owned(),
                        total_memory_bytes: 64_000 * MIB,
                        available_memory_bytes: 41_000 * MIB,
                        ..HostFacts::default()
                    })),
                }),
                accelerators: vec![AcceleratorObservation {
                    vendor: AcceleratorVendor::Nvidia.into(),
                    result: Some(accelerator_observation::Result::Facts(
                        AcceleratorFactsSet {
                            facts: vec![AcceleratorFacts {
                                vendor: AcceleratorVendor::Nvidia.into(),
                                model: "NVIDIA GeForce RTX 5090".to_owned(),
                                memory_architecture: AcceleratorMemoryArchitecture::Dedicated
                                    .into(),
                                total_memory_bytes: Some(32_000 * MIB),
                                driver_or_runtime_version: "580.95".to_owned(),
                                cuda_driver_version: "13.0".to_owned(),
                                device_id: "GPU-a".to_owned(),
                                vendor_index: Some(0),
                                used_memory_bytes: Some(2_000 * MIB),
                                working_set_limit_bytes: None,
                                supported_signals: Vec::new(),
                            }],
                        },
                    )),
                }],
            },
            accelerator_processes: AcceleratorProcessObservation::Observed(Vec::new()),
        },
        timestamp(11),
    )
}

/// As [`collected`], with a GPU for each of `devices`.
fn collected_on(devices: &[&str], unified: bool) -> HardwareInventoryEntry {
    let mut entry = collected();
    let Some(accelerator_observation::Result::Facts(set)) =
        &mut entry.snapshot.as_mut().expect("snapshot").accelerators[0].result
    else {
        unreachable!()
    };
    let mut facts = set.facts.remove(0);
    if unified {
        facts.memory_architecture = AcceleratorMemoryArchitecture::Unified.into();
    }
    set.facts = devices
        .iter()
        .map(|&device| AcceleratorFacts {
            device_id: device.to_owned(),
            ..facts.clone()
        })
        .collect();
    entry
}

fn inputs() -> LaunchInputs {
    let unsigned = |parameter_id: &str, value: u64| ParameterValue {
        parameter_id: parameter_id.to_owned(),
        value: Some(parameter_value::Value::UnsignedInteger(value)),
    };
    LaunchInputs {
        model_id: "fixture-model".to_owned(),
        configuration_id: "fixture-configuration".to_owned(),
        profile_id: "fixture-profile".to_owned(),
        hardware_class_id: "nvidia".to_owned(),
        model_artifact_id: "fixture-artifact".to_owned(),
        auxiliary_artifact_ids: Vec::new(),
        engine_release_id: "fixture-engine".to_owned(),
        engine_artifact_id: "fixture-linux".to_owned(),
        engine_version: "1".to_owned(),
        engine_parameter_values: vec![
            unsigned("prompt-cache-memory-mib", 0),
            unsigned("total-context", 32_768),
            unsigned("parallel-requests", 4),
            unsigned("context-per-request", 32_768),
        ],
        option_values: Vec::<OptionValues>::new(),
        memory_mode: MemoryMode::ByContext.into(),
        maximum_context_tokens: Some(32_768),
        estimate: None,
        whole_pool_claim: None,
        // The memory read just before the start, not the older collection.
        free_before_start: Some(PoolBytes {
            gpu_bytes: vec![28_000 * MIB],
            host_bytes: Some(40_000 * MIB),
        }),
        engine_cache: dotcore_proto::dotcore::telemetry::record::v1::EngineCacheState::None.into(),
        launch_argument_tokens: [
            "<engine>",
            "--model",
            "<artifact:model>",
            "--alias",
            "fixture-model",
            "--host",
            "<host:http>",
            "--port",
            "<port:http>",
            "--ctx-size",
            "32768",
            "--n-gpu-layers",
            "0",
            "--cache-ram",
            "0",
            "-np",
            "4",
            "--kv-unified",
        ]
        .map(str::to_owned)
        .to_vec(),
        custom_argument_tokens: Vec::new(),
        ..LaunchInputs::default()
    }
}

fn machine() -> Machine {
    Machine {
        node_id: SiteNodeId::for_test("node-a").to_string(),
        os: "linux".to_owned(),
        architecture: "amd64".to_owned(),
        os_version: "Linux 24.04 Ubuntu".to_owned(),
        kernel_version: "6.12.0-55-generic".to_owned(),
        host_memory_bytes: Some(64_000 * MIB),
        gpus: vec![Gpu {
            device_id: "GPU-a".to_owned(),
            model: "NVIDIA GeForce RTX 5090".to_owned(),
            memory_architecture: MemoryArchitecture::Dedicated.into(),
            memory_bytes: Some(32_000 * MIB),
            driver_version: "580.95".to_owned(),
            cuda_driver_version: "13.0".to_owned(),
            working_set_limit_bytes: None,
        }],
    }
}

fn desired() -> ModelAssignment {
    assigned(declaration())
}

fn assigned(declaration: ModelDeploymentDeclaration) -> ModelAssignment {
    ModelAssignment {
        declaration: Some(declaration),
        ..Default::default()
    }
}

fn declaration() -> ModelDeploymentDeclaration {
    ModelDeploymentDeclaration {
        lifecycle_generation: 3,
        ..crate::model::test_support::test_desired_deployment(
            "fixture-model",
            ModelDeploymentDesiredState::Present,
        )
    }
}

/// The test deployment, on an engine that keeps a cache shared by its artifact's deployments.
fn desired_with_engine_cache() -> ModelDeploymentDeclaration {
    let mut desired = declaration();
    let Some(ModelDeploymentSnapshotSource::Local(local)) = desired
        .snapshot
        .as_mut()
        .and_then(|snapshot| snapshot.source.as_mut())
    else {
        panic!("local snapshot expected");
    };
    local
        .engine_artifact
        .as_mut()
        .expect("engine artifact")
        .storage_bindings
        .push(StorageBinding {
            binding_name: "engine-cache".to_owned(),
            mount_path: "/var/cache/dotcore-engine".to_owned(),
            kind: StorageKind::Cache.into(),
            placements: vec![StoragePlacement::EngineArtifact.into()],
            ..StorageBinding::default()
        });
    desired
}

fn docker_target() -> ExecutionTarget {
    ExecutionTarget {
        platform: Some(OciPlatform {
            operating_system: "linux".to_owned(),
            architecture: "amd64".to_owned(),
            variant: None,
        }),
        ..target()
    }
}

fn engine(process_id: u32, process_start_token: u64) -> ObservedWorkload {
    ObservedWorkload {
        workload_id: WorkloadId("workload-a".to_owned()),
        correlation: WorkloadCorrelation {
            owner_id: "deployment".to_owned(),
            reconcile_generation: 3,
        },
        backend_id: RuntimeBackendId("docker".to_owned()),
        loopback_endpoints: Vec::new(),
        services: Vec::new(),
        host_process: Some(identity("node-a", process_id, process_start_token)),
    }
}

fn key(engine_start: u64) -> LaunchKey {
    LaunchKey {
        deployment_id: "deployment".to_owned(),
        lifecycle_generation: 3,
        engine_start,
    }
}

fn context(total: u64, per_request: u64) -> DeploymentStartedContext {
    DeploymentStartedContext {
        total_context_tokens: Some(total),
        context_tokens_per_request: Some(per_request),
        shared_context_contention: false,
        overcommit: None,
    }
}

/// Check the extra diagnostics separately from the exact launch line comparison.
fn check_diagnostics(line: &mut RecordLine, reads: u32, extraction: Extraction) {
    let Some(Line::Launch(launch)) = &mut line.line else {
        panic!("launch line expected")
    };
    let evidence = launch.startup.as_mut().unwrap().evidence.as_mut().unwrap();
    let diagnostics = evidence.diagnostics.take().unwrap();
    assert_eq!(diagnostics.extraction(), extraction);
    assert_eq!(diagnostics.synchronization_limit_ms, Some(250));
    assert_eq!(diagnostics.sources.len(), 2);
    for source in &diagnostics.sources {
        assert_eq!(source.attempted_reads, Some(reads));
    }
    let identity = diagnostics
        .stages
        .iter()
        .find(|s| s.kind() == StartupStageKind::IdentityVerified)
        .unwrap();
    assert_eq!(identity.span.unwrap().end_since_launch_ms, Some(0));
}

fn no_figures() -> EngineFiguresFuture {
    Box::pin(std::future::ready(EngineReport::unavailable(
        Extraction::Unsupported,
    )))
}

fn vllm_figures() -> EngineFiguresFuture {
    Box::pin(std::future::ready(EngineReport {
        figures: Some(EngineFigures::Vllm(VllmFigures {
            extractor_version: 1,
            kv_cache_token_capacity: Some(172_480),
            ..VllmFigures::default()
        })),
        ..EngineReport::unavailable(Extraction::Unsupported)
    }))
}

fn t0() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(T0_SECONDS)
}
