//! A site whose node declares a machine: the node reports the declared machine and never reads
//! the host's hardware, its simulated models take their estimate on that machine, a machine of
//! another platform runs simulated models without downloading engine artifacts, each GPU of a
//! machine with GPUs of different sizes launches against its own memory, a starting deployment
//! counts once in the fits, starting values, placement previews and memory parameter fits of the
//! next one, and a node memory watch follows a deployment's claim, then its measured use, then its
//! removal, never drawing a deployment's memory twice when its measured use arrives, nor dropping
//! the estimate of a model that turns ready before a reading measures it. A full GPU deployment
//! claims the GPU's whole pool while it runs yet keeps the node's readings within its total, and
//! serves the context its engine started with, failing when that is below its context per
//! request and listing it when above; one is refused when other deployments hold all of the GPU.
//! A simulated app's services record the CPU and memory they take on the machine as metric
//! history.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    ops::RangeInclusive,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use dotcore::{
    composition::{BackendOptions, BackendTestOverrides},
    testing::host_reserve_bytes,
};
use dotcore_domain::{
    ExecutionPlatform,
    hardware_observation::{HardwareSample, HardwareSnapshotSource, NodeHardwareObservation},
    timing::Timing,
};
use dotcore_node_hardware::{MachineDescription, MachineWorkload};
use dotcore_proto::dotcore::{
    application::v1::CreateApplicationDeploymentRequest,
    capacity::v1::{
        MemoryPool, MemoryPoolKind, MemoryPoolPreview, MemorySegment, MemorySegmentSource,
        NodeMemory, NodeMemoryState, PlacementPreview, memory_segment,
    },
    catalog::v1::{ParameterValue, ParameterValues, parameter_value},
    deployment::v1::{MemoryFit, accelerator_memory_observation},
    metrics::v1::{
        ListMetricDescriptorsRequest, MetricAggregate, MetricDescriptor, MetricDimension,
        MetricKind, MetricProvenance, MetricQuery, MetricReduce, MetricSeries, MetricUnit,
        QueryMetricsRequest, metric_point, metric_query,
        metrics_service_client::MetricsServiceClient,
    },
    model::v1::{
        ContextOvercommit, ContextOvercommitConsequence, CreateLocalModelDeploymentRequest,
        CreateModelDeploymentRequest, DeploymentMemoryMode, DirectRouteExposure,
        EstimateLocalModelResourcesRequest, FullGpuMemoryMode, ListModelDeploymentsRequest,
        ListModelProfileCompatibilityRequest, LocalModelDeploymentConfiguration,
        MemoryParameterFit, ModelDeployment, ModelDeploymentExposure, ModelDeploymentStatus,
        ModelProfileCompatibility, RemoveModelDeploymentRequest, ResolvedSizing, SizingLevel,
        SizingScenario, SizingStatus, StartedContext, StartingTotalContextSource,
        create_model_deployment_request, deployment_memory_mode::Mode as MemoryMode,
        model_deployment_exposure, model_deployment_snapshot,
    },
    observation::v1::{
        AcceleratorFacts, AcceleratorMemoryArchitecture, HardwareSnapshot, accelerator_observation,
        host_observation,
    },
    site::v1::{Site, execution_target, model_runtime_binding},
    telemetry::record::v1::{
        AttributedScope, GpuMemorySource, HostMemoryMethod, LaunchLine, StartupOutcome,
        record_line::Line,
    },
    watch::v1::{
        KeyedResource, ResourceSubscription, WatchResourcesRequest, WatchResourcesResponse,
        keyed_resource::Payload, resource_subscription,
        resource_watch_service_client::ResourceWatchServiceClient, watch_resources_response,
    },
};
use dotcore_proto::google::protobuf::{Duration as ProtoDuration, Timestamp};
use dotcore_runtime_backends::simulated::SimulatedRuntimeTestSupport;

use crate::support;

/// Total context of the deployed probe, whose 8192 bytes per token make 2 GiB.
const PROBE_DEPLOYED_TOKENS: u64 = 262_144;
/// Accelerator memory the deployed probe takes.
const PROBE_DEPLOYED_ACCELERATOR_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Host memory the probe takes whatever its total context.
const PROBE_HOST_BYTES: u64 = 256 * 1024 * 1024;
/// Memory the probe takes per token of total context, accelerator memory for the probe profile
/// and host memory for the host probe profile.
const PROBE_BYTES_PER_TOKEN: u64 = 8192;
const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
/// Memory of the RTX 5090.
const RTX_5090_BYTES: u64 = 32_607 * MIB;
/// Memory the driver reserves on each declared NVIDIA GPU at idle.
const DRIVER_RESERVED_BYTES: u64 = 497 * MIB;
/// What a full GPU deployment claims on an idle RTX 5090: its free memory less the 1% device
/// headroom.
const FULL_GPU_CLAIM_BYTES: u64 = RTX_5090_BYTES - DRIVER_RESERVED_BYTES - RTX_5090_BYTES / 100;
/// Total context a simulated engine starts with on that claim: 64 KiB per token, in whole steps
/// of 1,024 tokens.
const FULL_GPU_STARTED_TOKENS: u64 = 507_904;
/// Events a node emits only when it evaluates, builds or publishes a Nix engine artifact.
const NIX_EVENTS: [&str; 3] = [
    "nix_engine_artifact_evaluating",
    "nix_engine_build_started",
    "nix_engine_artifact_published",
];

#[tokio::test]
async fn a_node_on_a_declared_machine_never_reads_real_hardware_and_its_models_take_their_estimate()
{
    let root = support::temporary_fast_fixture();
    let machine = support::declare_fixture_machine(&root, &["gb10"]);
    support::configure_observation_interval(&root, 1);
    fs::write(
        root.join("catalog/models/fixture-model.yaml"),
        support::SIZED_FIXTURE_MODEL,
    )
    .expect("sized fixture model");
    let (collector, real_hardware_reads) = RealHardware::new();
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions::test(),
        fast_simulation(),
        collector,
    )
    .await;
    let address = backend.management_address();

    // The node reports the GB10's unified host memory, not this host's.
    support::wait_for_listed_hardware(address, "fixture-node", render(&machine, &[])).await;

    let deployment_id =
        support::place_model(address, "fixture-node", "fixture-target", "gb10").await;
    support::wait_for_ready(address, &deployment_id).await;
    let gpu = machine.gpu_ids().next().expect("GB10 GPU").to_owned();
    support::wait_for_listed_hardware(
        address,
        "fixture-node",
        render(
            &machine,
            &[MachineWorkload {
                gpu_bytes: BTreeMap::from([(gpu, support::SIZED_FIXTURE_MODEL_ACCELERATOR_BYTES)]),
                host_bytes: support::SIZED_FIXTURE_MODEL_HOST_BYTES,
            }],
        ),
    )
    .await;

    backend
        .model_client()
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: deployment_id,
        })
        .await
        .expect("remove the deployment");
    support::wait_for_listed_hardware(address, "fixture-node", render(&machine, &[])).await;

    assert_eq!(
        real_hardware_reads.load(Ordering::SeqCst),
        0,
        "a node that declares a machine never reads its real hardware"
    );
    backend.stop().await;
}

#[tokio::test]
async fn a_declared_mac_runs_darwin_simulated_models_without_downloading_engine_artifacts() {
    let root = support::temporary_fast_fixture();
    let machine = support::declare_fixture_machine(&root, &["mac-64g"]);
    support::configure_observation_interval(&root, 1);
    for (path, contents) in support::DARWIN_NIX_ENGINE_CATALOG {
        let path = root.join("catalog").join(path);
        fs::create_dir_all(path.parent().expect("catalog directory")).expect("catalog directory");
        fs::write(path, contents).expect("darwin fixture catalog");
    }
    let (collector, real_hardware_reads) = RealHardware::new();
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions::test(),
        fast_simulation(),
        collector,
    )
    .await;
    let address = backend.management_address();

    // The idle machine is reported before the deployment exists, so its claim reaches capacity.
    support::wait_for_listed_hardware(address, "fixture-node", render(&machine, &[])).await;
    let deployment_id = backend
        .model_client()
        .create_model_deployment(CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Local(
                CreateLocalModelDeploymentRequest {
                    model_id: "fixture-nix-model".to_owned(),
                    profile_id: "fixture-profile".to_owned(),
                    placement: Some(support::exact_placement("fixture-node", "fixture-target")),
                    configuration: Some(support::local_model_configuration(
                        "fixture-artifact",
                        32_768,
                    )),
                },
            )),
            exposure: Some(support::hidden_model_exposure()),
            model_deployment_name: None,
        })
        .await
        .expect("a darwin model on the declared Mac")
        .into_inner()
        .deployment
        .expect("accepted deployment")
        .model_deployment_id;
    support::wait_for_ready(address, &deployment_id).await;

    // The model target runs simulated models on the Mac's platform and GPU, whatever this host is.
    let site: Site = dotcore_proto::yaml::from_file(&root.join("site.yaml")).expect("site");
    let target = site
        .execution_targets
        .iter()
        .find(|target| target.execution_target_id == "fixture-target")
        .expect("model target");
    assert_eq!(
        target.platform,
        Some(ExecutionPlatform::darwin_arm64().to_oci_platform())
    );
    assert_eq!(target.accelerator_device_ids, ["apple-gpu-0"]);
    assert!(matches!(
        &target.runtime_binding,
        Some(execution_target::RuntimeBinding::ModelRuntime(binding))
            if matches!(binding.adapter, Some(model_runtime_binding::Adapter::SimulatedRuntime(_)))
    ));

    // The model is not sized, so it claims the Mac's whole working-set limit and its launch expects
    // half of it, which the machine then reports as used; only a reading taken after the launch
    // shows it.
    let deployment = wait_for_deployment(&backend, &deployment_id, |_| true).await;
    let Some(model_deployment_snapshot::Source::Local(snapshot)) =
        deployment.snapshot.and_then(|snapshot| snapshot.source)
    else {
        panic!("a local snapshot");
    };
    let claim = snapshot
        .sizing
        .and_then(|sizing| sizing.accelerator_memory_bytes)
        .expect("a resolved accelerator sizing");
    assert_eq!(claim, 48 * GIB);
    support::wait_for_listed_hardware(
        address,
        "fixture-node",
        render(
            &machine,
            &[MachineWorkload {
                gpu_bytes: BTreeMap::from([("apple-gpu-0".to_owned(), claim / 2)]),
                host_bytes: 0,
            }],
        ),
    )
    .await;

    // The footprint holds the engine's host memory, so host memory doesn't apply on the Mac.
    let launch = wait_for_ready_launch(&root, &deployment_id).await;
    assert_eq!(
        launch
            .memory_method
            .map(|method| (method.host(), method.gpu_scope(), method.gpu_source())),
        Some((
            HostMemoryMethod::NotApplicable,
            AttributedScope::ProcessTree,
            GpuMemorySource::Simulated,
        ))
    );
    let ready = launch
        .startup
        .and_then(|startup| startup.ready)
        .expect("ready reading");
    assert_eq!(
        (
            ready.gpus.iter().map(|gpu| gpu.bytes).collect::<Vec<_>>(),
            ready.host_bytes,
            ready.total_bytes
        ),
        (vec![claim / 2], None, Some(claim / 2))
    );

    // Nothing evaluated, built or downloaded the engine, and no artifact reached the cache.
    let nix_events = support::retained_json_records(&root)
        .into_iter()
        .filter(|record| {
            record["fields"]["event_kind"]
                .as_str()
                .is_some_and(|kind| NIX_EVENTS.contains(&kind))
        })
        .count();
    assert_eq!(nix_events, 0);
    assert_eq!(files_under(&root.join("cache")), Vec::<String>::new());
    assert_eq!(real_hardware_reads.load(Ordering::SeqCst), 0);
    backend.stop().await;
}

#[tokio::test]
async fn each_gpu_of_a_mixed_machine_launches_vllm_against_its_own_total() {
    const RTX_4090_TOTAL: u64 = 24 * 1024 * 1024 * 1024;
    const RTX_4080_TOTAL: u64 = 16 * 1024 * 1024 * 1024;
    let root = support::temporary_fast_fixture();
    let machine = support::declare_fixture_machine(&root, &["rtx-4090", "rtx-4080"]);
    let second_gpu = machine.gpu_ids().nth(1).expect("second GPU").to_owned();
    add_simulated_target(&root, "second-gpu-target", &second_gpu);
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../fixtures/vllm-nvidia-site/catalog/models/qwen35-08b-qualification.yaml"),
        root.join("catalog/models/qwen35-08b-qualification.yaml"),
    )
    .expect("vLLM fixture model");
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions::test(),
        fast_simulation(),
        // The node declares its machine, so this stands in for hardware nothing reads.
        RealHardware::new().0,
    )
    .await;
    let address = backend.management_address();

    let mut deployments = Vec::new();
    for target in ["fixture-target", "second-gpu-target"] {
        let deployment = backend
            .model_client()
            .create_model_deployment(CreateModelDeploymentRequest {
                source: Some(create_model_deployment_request::Source::Local(
                    CreateLocalModelDeploymentRequest {
                        model_id: "qwen35-08b-qualification".to_owned(),
                        profile_id: "small-text".to_owned(),
                        placement: Some(support::exact_placement("fixture-node", target)),
                        configuration: Some(LocalModelDeploymentConfiguration {
                            model_artifact_binding_id: "qualification-binding".to_owned(),
                            ..Default::default()
                        }),
                    },
                )),
                exposure: Some(support::hidden_model_exposure()),
                model_deployment_name: None,
            })
            .await
            .unwrap_or_else(|status| panic!("vLLM on {target}: {status}"))
            .into_inner()
            .deployment
            .expect("accepted deployment");
        deployments.push(deployment);
    }
    for deployment in &deployments {
        support::wait_for_ready(address, &deployment.model_deployment_id).await;
    }

    // Each launch divides its memory utilization by its own GPU's total.
    let retained_totals = deployments
        .iter()
        .map(|deployment| {
            match deployment
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.source.as_ref())
            {
                Some(model_deployment_snapshot::Source::Local(local)) => local
                    .selected_target
                    .as_ref()
                    .and_then(|target| target.accelerator_memory_pool_total_bytes),
                _ => None,
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        retained_totals,
        [Some(RTX_4090_TOTAL), Some(RTX_4080_TOTAL)]
    );
    backend.stop().await;
}

#[tokio::test]
async fn a_starting_deployment_counts_once_on_a_dedicated_gpu() {
    // The probe: 8192 bytes per token of the GPU's free memory less its 1% headroom, 32607 MiB
    // less the driver's 497 MiB, then less the 2 GiB the deployment takes. The host probe: 8192
    // bytes per token of the host's free memory less the 8 GiB host reserve, 64 GiB less 4 GiB at idle,
    // less the deployment's 256 MiB of host memory while it starts, and twice that while it
    // loads, since its host estimate stays claimed beside the host memory it already uses. Each
    // largest fit rounds down to whole 1024-token steps.
    claims_count_a_starting_deployment_once(
        "rtx-5090",
        [4_067_328, 3_805_184, 3_805_184, 3_805_184],
        [6_815_744, 6_782_976, 6_750_208, 6_782_976],
    )
    .await;
}

#[tokio::test]
async fn a_starting_deployment_counts_once_on_gb10_unified_memory() {
    // 8192 bytes per token of the host's free memory less the 10 GiB host reserve and the probe's 256 MiB
    // of host memory: 130596048896 bytes less 7938146304 bytes at idle, then less the deployment's
    // 2 GiB and 256 MiB, and 256 MiB more while it loads, since its host estimate stays claimed
    // beside the host memory it already uses. Both probes draw on the one host pool. Each largest
    // fit rounds down to whole 1024-token steps.
    let largest_fits = [13_628_416, 13_333_504, 13_300_736, 13_333_504];
    claims_count_a_starting_deployment_once("gb10", largest_fits, largest_fits).await;
}

#[tokio::test]
async fn a_starting_deployment_counts_once_on_a_mac() {
    // As on GB10, from 64 GiB less 8 GiB at idle.
    let largest_fits = [6_258_688, 5_963_776, 5_931_008, 5_963_776];
    claims_count_a_starting_deployment_once("mac-64g", largest_fits, largest_fits).await;
}

#[tokio::test]
async fn a_node_memory_watch_streams_a_deployments_claim_then_its_measured_use_then_its_removal() {
    let root = support::temporary_fast_fixture();
    let description = support::declare_fixture_machine(&root, &["rtx-5090"]);
    support::configure_observation_interval(&root, 1);
    fs::write(
        root.join("catalog/models/probe-model.yaml"),
        probe_model(false),
    )
    .expect("probe model");
    let simulation = support::simulated_model_transition_test_support();
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions {
            timing: support::instant_startup_timing(),
            ..BackendOptions::test_development()
        },
        BackendTestOverrides {
            simulated_runtime: Some(simulation.clone()),
            ..BackendTestOverrides::test()
        },
        RealHardware::new().0,
    )
    .await;
    let address = backend.management_address();
    let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
    let mut watch = watch_node_memory(&backend).await;
    let pools = |gpu_segments, host_segments| {
        vec![
            MemoryPool {
                kind: MemoryPoolKind::Device as i32,
                device_id: gpu.clone(),
                device_name: "NVIDIA GeForce RTX 5090".to_owned(),
                device_index: Some(0),
                total_bytes: Some(32_607 * MIB),
                segments: gpu_segments,
                over_total_bytes: 0,
            },
            MemoryPool {
                kind: MemoryPoolKind::Host as i32,
                total_bytes: Some(64 * GIB),
                segments: host_segments,
                ..MemoryPool::default()
            },
        ]
    };
    let other = |bytes| MemorySegment {
        source: MemorySegmentSource::Other as i32,
        owner: None,
        bytes,
    };
    let idle = pools(vec![other(497 * MIB)], vec![other(4 * GIB)]);

    // Idle, the GPU holds its driver's reserved memory and the host its idle use.
    wait_for_node_memory(&mut watch, &idle, "idle").await;

    let deployment_id = backend
        .model_client()
        .create_model_deployment(CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Local(
                CreateLocalModelDeploymentRequest {
                    model_id: "probe-model".to_owned(),
                    profile_id: "probe-profile".to_owned(),
                    placement: Some(support::exact_placement("fixture-node", "fixture-target")),
                    configuration: Some(support::local_model_configuration(
                        "probe-artifact",
                        PROBE_DEPLOYED_TOKENS,
                    )),
                },
            )),
            exposure: Some(support::hidden_model_exposure()),
            model_deployment_name: None,
        })
        .await
        .expect("the probe deployment")
        .into_inner()
        .deployment
        .expect("accepted deployment")
        .model_deployment_id;
    let owned = |source: MemorySegmentSource, bytes| MemorySegment {
        source: source as i32,
        owner: Some(memory_segment::Owner::ModelDeploymentId(
            deployment_id.clone(),
        )),
        bytes,
    };

    // Held before loading, its whole estimate is claimed.
    tokio::time::timeout(
        support::CONVERGENCE_DEADLINE,
        simulation.wait_for_preparation_gate(),
    )
    .await
    .expect("the deployment reaches preparation");
    wait_for_node_memory(
        &mut watch,
        &pools(
            vec![
                owned(
                    MemorySegmentSource::Claimed,
                    PROBE_DEPLOYED_ACCELERATOR_BYTES,
                ),
                other(497 * MIB),
            ],
            vec![
                owned(MemorySegmentSource::Claimed, PROBE_HOST_BYTES),
                other(4 * GIB),
            ],
        ),
        "before loading",
    )
    .await;

    // Loading, its GPU memory is measured and attributed, and its host estimate stays claimed
    // beside the host memory it already uses.
    simulation.release_preparation_gate();
    tokio::time::timeout(
        support::CONVERGENCE_DEADLINE,
        simulation.wait_for_readiness_gate(),
    )
    .await
    .expect("the deployment reaches loading");
    wait_for_node_memory(
        &mut watch,
        &pools(
            vec![
                owned(
                    MemorySegmentSource::Measured,
                    PROBE_DEPLOYED_ACCELERATOR_BYTES,
                ),
                other(497 * MIB),
            ],
            vec![
                owned(MemorySegmentSource::Claimed, PROBE_HOST_BYTES),
                other(4 * GIB + PROBE_HOST_BYTES),
            ],
        ),
        "loading",
    )
    .await;

    // Ready, it holds its measured GPU use, and its host estimate stands for its host use.
    simulation.release_readiness_gate();
    support::wait_for_ready(address, &deployment_id).await;
    wait_for_node_memory(
        &mut watch,
        &pools(
            vec![
                owned(
                    MemorySegmentSource::Measured,
                    PROBE_DEPLOYED_ACCELERATOR_BYTES,
                ),
                other(497 * MIB),
            ],
            vec![
                owned(MemorySegmentSource::Estimated, PROBE_HOST_BYTES),
                other(4 * GIB),
            ],
        ),
        "ready",
    )
    .await;

    // Removed, the node returns to its idle use.
    backend
        .model_client()
        .remove_model_deployment(RemoveModelDeploymentRequest {
            model_deployment_id: deployment_id.clone(),
        })
        .await
        .expect("remove the deployment");
    wait_for_node_memory(&mut watch, &idle, "removed").await;

    drop(watch);
    backend.stop().await;
}

#[tokio::test]
async fn a_deployments_measured_use_on_a_dedicated_gpu_never_counts_twice() {
    measured_use_counts_once("rtx-5090", &[5_530 * MIB]).await;
}

#[tokio::test]
async fn a_deployments_measured_use_on_gb10_unified_memory_never_counts_twice() {
    measured_use_counts_once("gb10", &[5_530 * MIB]).await;
}

#[tokio::test]
async fn two_deployments_that_fit_a_dedicated_gpu_never_read_past_its_total() {
    // With the GPU's 497 MiB reserved, 31,727 MiB of its 32,607 MiB.
    measured_use_counts_once("rtx-5090", &[5_530 * MIB, 26_200 * MIB]).await;
}

/// A deployment estimated above its GPU's total, which fit only warns about, fills the declared GPU
/// without reading past its total, so the manager keeps accepting the node's readings and measures
/// the deployment.
#[tokio::test]
async fn a_deployment_estimated_above_its_gpu_fills_it_and_the_node_keeps_reporting() {
    let root = support::temporary_fast_fixture();
    support::declare_fixture_machine(&root, &["rtx-5090"]);
    support::configure_observation_interval(&root, 1);
    fs::write(
        root.join("catalog/models/probe-model.yaml"),
        sized_probe_model("probe-model", 40 * GIB),
    )
    .expect("sized probe model");
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions {
            timing: watched_reading_timing(),
            ..BackendOptions::test()
        },
        BackendTestOverrides {
            simulated_runtime: Some(
                SimulatedRuntimeTestSupport::with_stop_failures(0)
                    .with_lifecycle_delays(Duration::ZERO, Duration::ZERO),
            ),
            ..BackendTestOverrides::test()
        },
        RealHardware::new().0,
    )
    .await;
    let mut watch = watch_node_memory(&backend).await;

    let deployment_id = deploy_probe(&backend, "probe-model").await;
    support::wait_for_ready(backend.management_address(), &deployment_id).await;

    // Readings the manager accepts measure the deployment filling the whole GPU, the driver's
    // reserve included, since it is the GPU's only workload.
    let mut last = None;
    tokio::time::timeout(support::CONVERGENCE_DEADLINE, async {
        loop {
            let response = watch
                .message()
                .await
                .expect("resource watch")
                .expect("open resource watch");
            let Some(watch_resources_response::Event::Resource(KeyedResource {
                payload: Some(Payload::NodeMemory(memory)),
                ..
            })) = response.event
            else {
                continue;
            };
            let Some(gpu) = memory
                .nodes
                .into_iter()
                .filter(|node| {
                    node.site_node_id == "fixture-node"
                        && node.state() == NodeMemoryState::Available
                })
                .flat_map(|node| node.pools)
                .filter_map(|pool| pool.pool)
                .find(|pool| pool.kind() == MemoryPoolKind::Device)
            else {
                continue;
            };
            let filled = gpu.segments.iter().any(|segment| {
                segment.source() == MemorySegmentSource::Measured
                    && segment.bytes == RTX_5090_BYTES
                    && segment.owner
                        == Some(memory_segment::Owner::ModelDeploymentId(
                            deployment_id.clone(),
                        ))
            });
            if filled && gpu.over_total_bytes == 0 {
                return;
            }
            last = Some(gpu);
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the deployment never fills the GPU; last GPU pool {last:#?}"));

    drop(watch);
    backend.stop().await;
}

#[tokio::test]
async fn two_models_ready_before_their_first_reading_keep_their_estimates_until_measured() {
    ready_models_keep_their_estimates("rtx-5090", &[5_530 * MIB, 8_192 * MIB]).await;
}

#[tokio::test]
async fn a_full_gpu_deployment_without_a_minimum_occupies_half_its_claim() {
    full_gpu_serves_its_started_context(None).await;
}

#[tokio::test]
async fn a_full_gpu_deployment_occupies_its_declared_minimum() {
    full_gpu_serves_its_started_context(Some(8 * GIB)).await;
}

#[tokio::test]
async fn a_full_gpu_deployment_whose_context_per_request_is_above_its_started_context_fails() {
    let root = support::temporary_fast_fixture();
    let machine = support::declare_fixture_machine(&root, &["rtx-5090"]);
    fs::write(
        root.join("catalog/models/unsized-model.yaml"),
        unsized_probe_model(None),
    )
    .expect("unsized probe model");
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions::test(),
        fast_simulation(),
        RealHardware::new().0,
    )
    .await;
    support::wait_for_listed_hardware(
        backend.management_address(),
        "fixture-node",
        render(&machine, &[]),
    )
    .await;

    // One token above the 507,904 the engine starts with on the idle GPU's claim.
    let deployment_id = deploy_unsized(
        &backend,
        Some(MemoryMode::FullGpu(FullGpuMemoryMode {})),
        Some(FULL_GPU_STARTED_TOKENS + 1),
        support::hidden_model_exposure(),
    )
    .await;
    let failed = wait_for_deployment(&backend, &deployment_id, |deployment| {
        deployment
            .state
            .as_ref()
            .is_some_and(|state| state.status == ModelDeploymentStatus::Failed as i32)
    })
    .await;

    let failure = failed
        .state
        .and_then(|state| state.failure)
        .expect("the failure");
    assert_eq!(failure.code, "engine_readiness_failed");
    assert_eq!(
        failure.message,
        "The engine cannot serve this deployment: the engine started with a context per request \
         of 507904 tokens, below the deployment's 507905 tokens; lower the context per request or \
         free accelerator memory; pause and resume the deployment once that is fixed, or tear it \
         down"
    );
    assert_eq!(failed.started_context, None);
    backend.stop().await;
}

#[tokio::test]
async fn a_full_gpu_deployment_lists_the_context_per_request_its_engine_started_with() {
    let root = support::temporary_fast_fixture();
    let machine = support::declare_fixture_machine(&root, &["rtx-5090"]);
    fs::write(
        root.join("catalog/models/unsized-model.yaml"),
        unsized_probe_model(None),
    )
    .expect("unsized probe model");
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions::test(),
        fast_simulation(),
        RealHardware::new().0,
    )
    .await;
    support::wait_for_listed_hardware(
        backend.management_address(),
        "fixture-node",
        render(&machine, &[]),
    )
    .await;

    let deployment_id = deploy_unsized(
        &backend,
        Some(MemoryMode::FullGpu(FullGpuMemoryMode {})),
        Some(65_536),
        ModelDeploymentExposure {
            kind: Some(model_deployment_exposure::Kind::Direct(
                DirectRouteExposure {
                    route_name: "unsized-model".to_owned(),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    support::wait_for_ready(backend.management_address(), &deployment_id).await;

    // The engine starts with the 65,536 set, and the model list follows it.
    support::wait_for_served_models(
        backend.inference_address(),
        &serde_json::json!({
            "object": "list",
            "data": [{
                "id": "unsized-model",
                "object": "model",
                "created": 0,
                "owned_by": "dotcore",
                "context_length": 65_536,
            }],
        }),
    )
    .await;
    backend.stop().await;
}

#[tokio::test]
async fn a_full_gpu_deployment_created_while_another_starts_claims_only_what_it_leaves() {
    let root = support::temporary_fast_fixture();
    let machine = support::declare_fixture_machine(&root, &["rtx-5090"]);
    fs::write(
        root.join("catalog/models/probe-model.yaml"),
        probe_model(false),
    )
    .expect("probe model");
    fs::write(
        root.join("catalog/models/unsized-model.yaml"),
        unsized_probe_model(None),
    )
    .expect("unsized probe model");
    let simulation = support::simulated_model_transition_test_support();
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions {
            timing: support::instant_startup_timing(),
            ..BackendOptions::test_development()
        },
        BackendTestOverrides {
            simulated_runtime: Some(simulation.clone()),
            ..BackendTestOverrides::test()
        },
        RealHardware::new().0,
    )
    .await;
    support::wait_for_listed_hardware(
        backend.management_address(),
        "fixture-node",
        render(&machine, &[]),
    )
    .await;

    // The sized probe is held before loading, so only its claim holds its 2 GiB.
    let probe_id = deploy_probe(&backend, "probe-model").await;
    tokio::time::timeout(
        support::CONVERGENCE_DEADLINE,
        simulation.wait_for_preparation_gate(),
    )
    .await
    .expect("the probe reaches preparation");
    wait_for_claim(&backend, &probe_id).await;
    let deployment_id =
        deploy_unsized(&backend, None, None, support::hidden_model_exposure()).await;

    let deployment = wait_for_deployment(&backend, &deployment_id, |_| true).await;
    let Some(model_deployment_snapshot::Source::Local(snapshot)) =
        deployment.snapshot.and_then(|snapshot| snapshot.source)
    else {
        panic!("a local snapshot");
    };
    assert_eq!(
        snapshot
            .sizing
            .and_then(|sizing| sizing.accelerator_memory_bytes),
        Some(FULL_GPU_CLAIM_BYTES - PROBE_DEPLOYED_ACCELERATOR_BYTES)
    );
    backend.stop().await;
}

#[tokio::test]
async fn a_full_gpu_deployment_on_a_gpu_other_deployments_fill_is_refused_and_creates_nothing() {
    let root = support::temporary_fast_fixture();
    let machine = support::declare_fixture_machine(&root, &["rtx-5090"]);
    fs::write(
        root.join("catalog/models/full-probe.yaml"),
        sized_probe_model("full-probe", 32 * GIB),
    )
    .expect("probe model");
    fs::write(
        root.join("catalog/models/unsized-model.yaml"),
        unsized_probe_model(None),
    )
    .expect("unsized probe model");
    let simulation = support::simulated_model_transition_test_support();
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions {
            timing: support::instant_startup_timing(),
            ..BackendOptions::test_development()
        },
        BackendTestOverrides {
            simulated_runtime: Some(simulation.clone()),
            ..BackendTestOverrides::test()
        },
        RealHardware::new().0,
    )
    .await;
    support::wait_for_listed_hardware(
        backend.management_address(),
        "fixture-node",
        render(&machine, &[]),
    )
    .await;

    // The sized probe is held before loading, so its claim of 32 GiB holds the whole GPU.
    let probe_id = deploy_probe(&backend, "full-probe").await;
    tokio::time::timeout(
        support::CONVERGENCE_DEADLINE,
        simulation.wait_for_preparation_gate(),
    )
    .await
    .expect("the probe reaches preparation");
    wait_for_claim(&backend, &probe_id).await;
    let refusal = create_unsized(
        &backend,
        Some(MemoryMode::FullGpu(FullGpuMemoryMode {})),
        None,
        support::hidden_model_exposure(),
    )
    .await
    .expect_err("no free GPU memory");

    assert_eq!(refusal.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        refusal.message(),
        "no free GPU memory: full GPU mode claims the memory the target has free, and other \
         workloads hold all of it"
    );
    let deployments = backend
        .model_client()
        .list_model_deployments(ListModelDeploymentsRequest {})
        .await
        .expect("model deployment list")
        .into_inner()
        .deployments
        .into_iter()
        .map(|deployment| deployment.model_deployment_id)
        .collect::<Vec<_>>();
    assert_eq!(deployments, [probe_id]);
    backend.stop().await;
}

#[tokio::test]
async fn a_simulated_app_records_its_services_cpu_and_memory_as_metric_history() {
    let root = support::temporary_fast_fixture();
    let machine = support::declare_fixture_machine(&root, &["rtx-5090"]);
    support::configure_observation_interval(&root, 1);
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions::test(),
        fast_simulation(),
        RealHardware::new().0,
    )
    .await;
    let mut metrics = backend.metrics_client();

    let descriptors = metrics
        .list_metric_descriptors(ListMetricDescriptorsRequest {})
        .await
        .expect("list metric descriptors")
        .into_inner()
        .descriptors;
    let dimension = |name: &str, required| MetricDimension {
        name: name.to_owned(),
        required,
    };
    let service_dimensions = vec![
        dimension("deployment", true),
        dimension("service", true),
        dimension("node", true),
    ];
    let gauge = |name: &str, unit: MetricUnit, dimensions: Vec<MetricDimension>| MetricDescriptor {
        name: name.to_owned(),
        kind: MetricKind::Gauge as i32,
        unit: unit as i32,
        dimensions,
        provenance: MetricProvenance::Node as i32,
        sample_interval: Some(ProtoDuration {
            seconds: 1,
            nanos: 0,
        }),
        histogram_scale: None,
    };
    assert_eq!(
        descriptors
            .into_iter()
            .filter(|descriptor| descriptor.name.starts_with("application."))
            .collect::<Vec<_>>(),
        vec![
            gauge(
                "application.accelerator.memory.used",
                MetricUnit::Bytes,
                [service_dimensions.clone(), vec![dimension("device", false)]].concat(),
            ),
            gauge(
                "application.host.cpu.utilization",
                MetricUnit::Ratio,
                service_dimensions.clone(),
            ),
            gauge(
                "application.host.memory.used",
                MetricUnit::Bytes,
                service_dimensions,
            ),
        ]
    );

    let mut applications = backend.application_client();
    let deployment_id = applications
        .create_application_deployment(CreateApplicationDeploymentRequest {
            application_id: "open-webui".to_owned(),
            placement: Some(support::exact_placement(
                "fixture-node",
                "fixture-application-target",
            )),
            inference_route_id: None,
            expected_inference_route_generation: 0,
            application_deployment_name: None,
            parameter_values: Vec::new(),
            storage_choices: Vec::new(),
        })
        .await
        .expect("create the application")
        .into_inner()
        .deployment
        .expect("created application")
        .application_deployment_id;
    let labels = HashMap::from([
        ("deployment".to_owned(), deployment_id.clone()),
        ("service".to_owned(), "web".to_owned()),
        ("node".to_owned(), "fixture-node".to_owned()),
    ]);

    // Each running unit holds a 256th of the machine's host memory.
    let memory =
        wait_for_application_series(&mut metrics, "application.host.memory.used", &deployment_id)
            .await;
    assert_eq!(memory.labels, labels);
    assert_eq!(
        gauge_values(&memory),
        vec![(machine.host_memory_bytes() / 256) as f64; memory.points.len()]
    );

    // It keeps a quarter of one CPU busy, a share of the machine's logical CPUs.
    let logical_cpus = match render(&machine, &[])
        .host
        .and_then(|host| host.result)
        .expect("declared host facts")
    {
        host_observation::Result::Facts(facts) => facts.cpu_count,
        host_observation::Result::Unavailable(unavailable) => {
            panic!("declared host facts are unavailable: {unavailable:?}")
        }
    };
    let cpu = wait_for_application_series(
        &mut metrics,
        "application.host.cpu.utilization",
        &deployment_id,
    )
    .await;
    assert_eq!(cpu.labels, labels);
    let expected = 0.25 / f64::from(logical_cpus);
    // Whole nanoseconds of CPU time leave at most a few parts per billion of rounding.
    for value in gauge_values(&cpu) {
        assert!(
            (value - expected).abs() < expected * 1e-6,
            "CPU share {value} is not {expected}"
        );
    }

    // A unit without an accelerator device has no accelerator memory, never a false zero.
    assert_eq!(
        query_application_series(
            &mut metrics,
            "application.accelerator.memory.used",
            &deployment_id,
        )
        .await,
        Vec::new()
    );
    backend.stop().await;
}

/// Waits until the manager serves points of `metric` for the services of `deployment_id`, then
/// returns its only series.
async fn wait_for_application_series(
    metrics: &mut MetricsServiceClient<crate::support::management::ManagementChannel>,
    metric: &str,
    deployment_id: &str,
) -> MetricSeries {
    let mut last = Vec::new();
    tokio::time::timeout(support::CONVERGENCE_DEADLINE, async {
        loop {
            last = query_application_series(metrics, metric, deployment_id).await;
            if last.iter().any(|series| !series.points.is_empty()) {
                assert_eq!(last.len(), 1, "one series: {last:?}");
                return last.remove(0);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{metric} history; last series: {last:?}"))
}

/// The series of `metric` for the services of `deployment_id` over the last minute, per second.
async fn query_application_series(
    metrics: &mut MetricsServiceClient<crate::support::management::ManagementChannel>,
    metric: &str,
    deployment_id: &str,
) -> Vec<MetricSeries> {
    metrics
        .query_metrics(QueryMetricsRequest {
            query: Some(MetricQuery {
                metric: metric.to_owned(),
                matchers: HashMap::from([("deployment".to_owned(), deployment_id.to_owned())]),
                group_by: vec![
                    "deployment".to_owned(),
                    "service".to_owned(),
                    "node".to_owned(),
                ],
                reduce: MetricReduce::Last as i32,
                aggregate: MetricAggregate::Sum as i32,
                range: Some(metric_query::Range::Last(ProtoDuration {
                    seconds: 60,
                    nanos: 0,
                })),
                step_hint: Some(ProtoDuration {
                    seconds: 1,
                    nanos: 0,
                }),
                ..MetricQuery::default()
            }),
        })
        .await
        .expect("application metric query")
        .into_inner()
        .result
        .expect("query result")
        .series
}

/// The gauge value of every point of `series`.
fn gauge_values(series: &MetricSeries) -> Vec<f64> {
    series
        .points
        .iter()
        .map(|point| match point.value {
            Some(metric_point::Value::Gauge(value)) => value,
            ref other => panic!("a gauge point, not {other:?}"),
        })
        .collect()
}

/// Deploys one probe model per entry of `accelerator_bytes` on the declared `machine`, holds them
/// all before loading, then while loading, then lets them get ready. Across every distinct state
/// the node memory watch streams, each pool draws at most its idle use plus the deployments'
/// estimates, which their simulated use equals, and never past its total. The host pool may also
/// count each host estimate twice while loading: its claim stays beside the host memory already
/// used.
async fn measured_use_counts_once(machine: &str, accelerator_bytes: &[u64]) {
    let root = support::temporary_fast_fixture();
    support::declare_fixture_machine(&root, &[machine]);
    support::configure_observation_interval(&root, 1);
    for (index, bytes) in accelerator_bytes.iter().enumerate() {
        fs::write(
            root.join(format!("catalog/models/probe-model-{index}.yaml")),
            sized_probe_model(&format!("probe-model-{index}"), *bytes),
        )
        .expect("sized probe model");
    }
    let simulation = support::simulated_model_transition_test_support();
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions {
            // The Ready total requires independent GPU and host reads within one startup
            // interval. Keep the production skew budget on the real-time test clock.
            timing: Timing {
                telemetry: Timing::production().telemetry,
                ..watched_reading_timing()
            },
            ..BackendOptions::test_development()
        },
        BackendTestOverrides {
            simulated_runtime: Some(simulation.clone()),
            ..BackendTestOverrides::test()
        },
        RealHardware::new().0,
    )
    .await;
    let mut watch = watch_node_memory(&backend).await;
    let mut states = Vec::new();
    let unbounded = |_: &MemoryPool, _: &[MemoryPool]| 0..=u64::MAX;
    let (_, idle) = follow_node_memory(&mut watch, &mut states, "idle", &unbounded, &|_, pools| {
        idle_pools(pools)
    })
    .await;
    // Unified GPUs draw accelerator memory from the host pool, the node's only one.
    let unified = idle.iter().all(|pool| pool.kind() == MemoryPoolKind::Host);
    let idle_bytes = |pool: &MemoryPool| {
        idle.iter()
            .find(|idle| idle.kind == pool.kind && idle.device_id == pool.device_id)
            .map_or(0, drawn_bytes)
    };
    let estimates: u64 = accelerator_bytes.iter().sum();
    let host_estimates = PROBE_HOST_BYTES * accelerator_bytes.len() as u64;
    let bound = |pool: &MemoryPool, _: &[MemoryPool]| {
        0..=match pool.kind() {
            MemoryPoolKind::Host if unified => idle_bytes(pool) + estimates + 2 * host_estimates,
            MemoryPoolKind::Host => idle_bytes(pool) + 2 * host_estimates,
            _ => idle_bytes(pool) + estimates,
        }
    };

    let mut deployments = Vec::new();
    for index in 0..accelerator_bytes.len() {
        deployments.push(deploy_probe(&backend, &format!("probe-model-{index}")).await);
    }
    // Whether each deployment draws a `source` segment of its accelerator memory, plus `host`
    // bytes on unified GPUs, from the pool its accelerator memory comes from.
    let accelerator_segments = |pools: &[MemoryPool], source: MemorySegmentSource, host: u64| {
        let pool = pools
            .iter()
            .find(|pool| (pool.kind() == MemoryPoolKind::Host) == unified)
            .expect("the pool the deployments draw accelerator memory from");
        let host = if unified { host } else { 0 };
        deployments
            .iter()
            .zip(accelerator_bytes)
            .all(|(id, bytes)| {
                pool.segments.iter().any(|segment| {
                    segment.source() == source
                        && segment.bytes == bytes + host
                        && segment.owner
                            == Some(memory_segment::Owner::ModelDeploymentId(id.clone()))
                })
            })
    };

    // Held before loading, every estimate is claimed.
    follow_node_memory(
        &mut watch,
        &mut states,
        "before loading",
        &bound,
        &|_, pools| accelerator_segments(pools, MemorySegmentSource::Claimed, PROBE_HOST_BYTES),
    )
    .await;

    // Loading, the use each sample measures arrives with its attribution.
    simulation.release_preparation_gate();
    follow_node_memory(&mut watch, &mut states, "loading", &bound, &|_, pools| {
        accelerator_segments(pools, MemorySegmentSource::Measured, 0)
    })
    .await;

    // Ready, nothing is claimed any more.
    simulation.release_readiness_gate();
    for deployment_id in &deployments {
        support::wait_for_ready(backend.management_address(), deployment_id).await;
    }
    follow_node_memory(&mut watch, &mut states, "ready", &bound, &|_, pools| {
        accelerator_segments(pools, MemorySegmentSource::Measured, 0)
            && pools.iter().all(|pool| {
                pool.segments
                    .iter()
                    .all(|segment| segment.source() != MemorySegmentSource::Claimed)
            })
    })
    .await;

    // Each launch line reads the engine's GPU memory and its host estimate apart.
    for (deployment_id, bytes) in deployments.iter().zip(accelerator_bytes) {
        let launch = wait_for_ready_launch(&root, deployment_id).await;
        assert_eq!(
            launch.memory_method.map(|method| method.host()),
            Some(HostMemoryMethod::Estimate)
        );
        let ready = launch
            .startup
            .and_then(|startup| startup.ready)
            .expect("ready reading");
        assert_eq!(
            (
                ready.gpus.iter().map(|gpu| gpu.bytes).collect::<Vec<_>>(),
                ready.host_bytes,
                ready.total_bytes,
            ),
            (
                vec![*bytes],
                Some(PROBE_HOST_BYTES),
                Some(bytes + PROBE_HOST_BYTES)
            )
        );
    }

    drop(watch);
    backend.stop().await;
}

/// Deploys the unsized probe on the declared RTX 5090, its hardware support declaring the
/// per-device `minimum`, with no mode and no context values, so it resolves to full GPU. The
/// deployment claims the GPU's free memory less its headroom while it runs, while the simulated
/// engine occupies the minimum, or half the claim without one, so the node's readings stay within
/// the GPU's total and the manager keeps accepting them. The deployment read shows the mode and the context the engine
/// started with, and the model list serves that context.
async fn full_gpu_serves_its_started_context(minimum: Option<u64>) {
    let root = support::temporary_fast_fixture();
    let machine = support::declare_fixture_machine(&root, &["rtx-5090"]);
    support::configure_observation_interval(&root, 1);
    fs::write(
        root.join("catalog/models/unsized-model.yaml"),
        unsized_probe_model(minimum),
    )
    .expect("unsized probe model");
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions {
            timing: watched_reading_timing(),
            ..BackendOptions::test()
        },
        fast_simulation(),
        RealHardware::new().0,
    )
    .await;
    let gpu = machine.gpu_ids().next().expect("a GPU").to_owned();
    let mut watch = watch_node_memory(&backend).await;
    // The claim reads the GPU's free memory, so the node first reports it.
    support::wait_for_listed_hardware(
        backend.management_address(),
        "fixture-node",
        render(&machine, &[]),
    )
    .await;

    let deployment_id = deploy_unsized(
        &backend,
        None,
        None,
        ModelDeploymentExposure {
            kind: Some(model_deployment_exposure::Kind::Direct(
                DirectRouteExposure {
                    route_name: "unsized-model".to_owned(),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    support::wait_for_ready(backend.management_address(), &deployment_id).await;

    // The engine occupies the minimum, or half the claim, and the node's reading of it is accepted.
    let occupied = minimum.unwrap_or(FULL_GPU_CLAIM_BYTES / 2);
    support::wait_for_listed_hardware(
        backend.management_address(),
        "fixture-node",
        render(
            &machine,
            &[MachineWorkload {
                gpu_bytes: BTreeMap::from([(gpu.clone(), occupied)]),
                host_bytes: 0,
            }],
        ),
    )
    .await;

    // Running, it claims what was free beside what it measurably uses, so the pool keeps its
    // headroom and never reads past its total.
    let owned = |source: MemorySegmentSource, bytes| MemorySegment {
        source: source as i32,
        owner: Some(memory_segment::Owner::ModelDeploymentId(
            deployment_id.clone(),
        )),
        bytes,
    };
    let other = |bytes| MemorySegment {
        source: MemorySegmentSource::Other as i32,
        owner: None,
        bytes,
    };
    wait_for_node_memory(
        &mut watch,
        &[
            MemoryPool {
                kind: MemoryPoolKind::Device as i32,
                device_id: gpu.clone(),
                device_name: "NVIDIA GeForce RTX 5090".to_owned(),
                device_index: Some(0),
                total_bytes: Some(RTX_5090_BYTES),
                segments: vec![
                    owned(MemorySegmentSource::Measured, occupied),
                    owned(
                        MemorySegmentSource::Claimed,
                        FULL_GPU_CLAIM_BYTES - occupied,
                    ),
                    other(DRIVER_RESERVED_BYTES),
                ],
                over_total_bytes: 0,
            },
            MemoryPool {
                kind: MemoryPoolKind::Host as i32,
                total_bytes: Some(64 * GIB),
                segments: vec![other(4 * GIB)],
                ..MemoryPool::default()
            },
        ],
        "ready",
    )
    .await;

    // The deployment read shows full GPU, picked for a configuration without sizing, its claim, and
    // the context the engine started with, which each request can fill, though not all the parallel
    // requests at once.
    let deployment = wait_for_deployment(&backend, &deployment_id, |_| true).await;
    let Some(model_deployment_snapshot::Source::Local(snapshot)) =
        deployment.snapshot.and_then(|snapshot| snapshot.source)
    else {
        panic!("a local snapshot");
    };
    assert_eq!(
        snapshot.memory_mode,
        Some(DeploymentMemoryMode {
            mode: Some(MemoryMode::FullGpu(FullGpuMemoryMode {})),
        })
    );
    assert_eq!(
        snapshot.sizing,
        Some(ResolvedSizing {
            accelerator_memory_bytes: Some(FULL_GPU_CLAIM_BYTES),
            derived_engine_parameter_ids: Vec::new(),
            host_memory_bytes: Some(0),
            claim_while_running: true,
            engine_margin_bytes: None,
            whole_pool_claim: true,
            status: Some(SizingStatus {
                level: SizingLevel::NotSized as i32,
            }),
        })
    );
    assert_eq!(
        deployment.started_context,
        Some(StartedContext {
            shared_context_contention: false,
            total_context_tokens: Some(FULL_GPU_STARTED_TOKENS),
            context_tokens_per_request: Some(FULL_GPU_STARTED_TOKENS),
            overcommit: Some(ContextOvercommit {
                consequence: ContextOvercommitConsequence::ActiveRequestsFail as i32,
            }),
        })
    );
    assert_eq!(deployment.started_context_advisory, None);

    // The model list serves the started context, since the deployment sets none.
    support::wait_for_served_models(
        backend.inference_address(),
        &serde_json::json!({
            "object": "list",
            "data": [{
                "id": "unsized-model",
                "object": "model",
                "created": 0,
                "owned_by": "dotcore",
                "context_length": FULL_GPU_STARTED_TOKENS,
            }],
        }),
    )
    .await;

    drop(watch);
    backend.stop().await;
}

/// Deploys one probe model per entry of `accelerator_bytes` on the dedicated GPU of the declared
/// `machine`, one after the other, each right after a hardware reading, so it turns ready a whole
/// reading interval before the next reading can show its memory. In every distinct state the node
/// memory watch streams, each pool draws exactly its idle use plus the estimate there of every model
/// the state shows, which their simulated use equals: a ready model keeps its estimate until a
/// reading measures it, and is never counted twice.
async fn ready_models_keep_their_estimates(machine: &str, accelerator_bytes: &[u64]) {
    let root = support::temporary_fast_fixture();
    support::declare_fixture_machine(&root, &[machine]);
    // Leave a watch tick between readings to see the ready model before it is measured.
    support::configure_observation_interval(&root, 2);
    for (index, bytes) in accelerator_bytes.iter().enumerate() {
        fs::write(
            root.join(format!("catalog/models/probe-model-{index}.yaml")),
            sized_probe_model(&format!("probe-model-{index}"), *bytes),
        )
        .expect("sized probe model");
    }
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions {
            timing: watched_reading_timing(),
            ..BackendOptions::test_development()
        },
        BackendTestOverrides {
            simulated_runtime: Some(
                SimulatedRuntimeTestSupport::with_stop_failures(0)
                    .with_lifecycle_delays(Duration::ZERO, Duration::ZERO),
            ),
            ..BackendTestOverrides::test()
        },
        RealHardware::new().0,
    )
    .await;
    let mut watch = watch_node_memory(&backend).await;
    let mut states = Vec::new();
    let unbounded = |_: &MemoryPool, _: &[MemoryPool]| 0..=u64::MAX;
    let (reading, idle) =
        follow_node_memory(&mut watch, &mut states, "idle", &unbounded, &|_, pools| {
            idle_pools(pools)
        })
        .await;
    assert!(
        idle.iter()
            .any(|pool| pool.kind() == MemoryPoolKind::Device),
        "a dedicated GPU: {idle:#?}"
    );
    let idle_bytes = |pool: &MemoryPool| {
        idle.iter()
            .find(|idle| idle.kind == pool.kind && idle.device_id == pool.device_id)
            .map_or(0, drawn_bytes)
    };
    // Accelerator estimate of each deployment, by ID, from its deploy on.
    let estimates = std::cell::RefCell::new(BTreeMap::<String, u64>::new());
    let bounds = |pool: &MemoryPool, pools: &[MemoryPool]| {
        let shown = pools
            .iter()
            .flat_map(|pool| &pool.segments)
            .filter_map(|segment| match &segment.owner {
                Some(memory_segment::Owner::ModelDeploymentId(id)) => Some(id.clone()),
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>();
        // Each shown model counts its accelerator estimate on the GPU and its host estimate on
        // the host pool, once each.
        let estimate = |id: &String| match pool.kind() {
            MemoryPoolKind::Host => PROBE_HOST_BYTES,
            _ => estimates.borrow()[id],
        };
        let drawn = idle_bytes(pool) + shown.iter().map(estimate).sum::<u64>();
        drawn..=drawn
    };

    // Start just after a fresh reading. Each model's first measurement is also the
    // reading immediately before the next deployment.
    follow_node_memory(
        &mut watch,
        &mut states,
        "reading before the first deployment",
        &bounds,
        &|observed_at, _| observed_at != reading.as_ref(),
    )
    .await;

    for (index, bytes) in accelerator_bytes.iter().enumerate() {
        let deployment_id = deploy_probe(&backend, &format!("probe-model-{index}")).await;
        estimates.borrow_mut().insert(deployment_id.clone(), *bytes);
        support::wait_for_ready(backend.management_address(), &deployment_id).await;

        follow_node_memory(
            &mut watch,
            &mut states,
            &format!("model {index} measured"),
            &bounds,
            &|_, pools| {
                pools.iter().all(|pool| {
                    pool.segments
                        .iter()
                        .all(|segment| segment.source() != MemorySegmentSource::Claimed)
                }) && pools.iter().any(|pool| {
                    pool.segments.iter().any(|segment| {
                        segment.source() == MemorySegmentSource::Measured
                            && segment.bytes == *bytes
                            && segment.owner
                                == Some(memory_segment::Owner::ModelDeploymentId(
                                    deployment_id.clone(),
                                ))
                    })
                })
            },
        )
        .await;
    }

    drop(watch);
    backend.stop().await;
}

/// Whether every pool holds only other use: nothing deployed is drawn.
/// Waits for the launch line of the deployment's engine once it is ready.
async fn wait_for_ready_launch(root: &Path, deployment_id: &str) -> LaunchLine {
    let directory = dotcore::telemetry::resolve_directory(None, Some(root)).expect("telemetry");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let lines = dotcore::telemetry::RecordLines::read(std::slice::from_ref(&directory))
            .map(|records| records.lines)
            .unwrap_or_default();
        let ready = lines.into_iter().find_map(|recorded| {
            let key = recorded.line.key?;
            let Some(Line::Launch(launch)) = recorded.line.line else {
                return None;
            };
            (key.deployment_id == deployment_id
                && launch
                    .startup
                    .as_ref()
                    .is_some_and(|startup| startup.outcome() == StartupOutcome::Ready))
            .then_some(launch)
        });
        if let Some(launch) = ready {
            return launch;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no ready launch line for {deployment_id}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn idle_pools(pools: &[MemoryPool]) -> bool {
    pools.iter().all(|pool| {
        pool.segments
            .iter()
            .all(|segment| segment.source() == MemorySegmentSource::Other)
    })
}

/// Opens a resource watch of every node's memory.
async fn watch_node_memory(
    backend: &support::RunningBackend,
) -> tonic::Streaming<WatchResourcesResponse> {
    ResourceWatchServiceClient::new(
        support::management::management_channel(backend.management_address()).await,
    )
    .watch_resources(WatchResourcesRequest {
        subscriptions: vec![ResourceSubscription {
            key: "memory".to_owned(),
            kind: Some(resource_subscription::Kind::NodeMemory(Default::default())),
        }],
    })
    .await
    .expect("open resource watch")
    .into_inner()
}

/// Deploys `model_id`'s probe profile on the fixture target and returns the deployment's ID.
async fn deploy_probe(backend: &support::RunningBackend, model_id: &str) -> String {
    backend
        .model_client()
        .create_model_deployment(CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Local(
                CreateLocalModelDeploymentRequest {
                    model_id: model_id.to_owned(),
                    profile_id: "probe-profile".to_owned(),
                    placement: Some(support::exact_placement("fixture-node", "fixture-target")),
                    configuration: Some(support::local_model_configuration(
                        "probe-artifact",
                        PROBE_DEPLOYED_TOKENS,
                    )),
                },
            )),
            exposure: Some(support::hidden_model_exposure()),
            model_deployment_name: None,
        })
        .await
        .expect("the probe deployment")
        .into_inner()
        .deployment
        .expect("accepted deployment")
        .model_deployment_id
}

/// Deploys the unsized probe on the fixture target in `mode`, with only a context per request
/// when given one, and returns the deployment's ID.
async fn deploy_unsized(
    backend: &support::RunningBackend,
    mode: Option<MemoryMode>,
    context_per_request: Option<u64>,
    exposure: ModelDeploymentExposure,
) -> String {
    create_unsized(backend, mode, context_per_request, exposure)
        .await
        .expect("the unsized deployment")
}

/// Asks to create the unsized probe on the fixture target as [`deploy_unsized`] does, and returns
/// the accepted deployment's ID or the refusal.
async fn create_unsized(
    backend: &support::RunningBackend,
    mode: Option<MemoryMode>,
    context_per_request: Option<u64>,
    exposure: ModelDeploymentExposure,
) -> Result<String, tonic::Status> {
    let values = context_per_request.map(|tokens| ParameterValue {
        parameter_id: "context-per-request".to_owned(),
        value: Some(parameter_value::Value::UnsignedInteger(tokens)),
    });
    let response = backend
        .model_client()
        .create_model_deployment(CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Local(
                CreateLocalModelDeploymentRequest {
                    model_id: "unsized-model".to_owned(),
                    profile_id: "probe-profile".to_owned(),
                    placement: Some(support::exact_placement("fixture-node", "fixture-target")),
                    configuration: Some(LocalModelDeploymentConfiguration {
                        model_artifact_binding_id: "probe-artifact".to_owned(),
                        engine_parameter_values: Some(ParameterValues {
                            values: values.into_iter().collect(),
                        }),
                        memory_mode: mode.map(|mode| DeploymentMemoryMode { mode: Some(mode) }),
                        ..LocalModelDeploymentConfiguration::default()
                    }),
                },
            )),
            exposure: Some(exposure),
            model_deployment_name: None,
        })
        .await?;
    Ok(response
        .into_inner()
        .deployment
        .expect("accepted deployment")
        .model_deployment_id)
}

/// Waits until the listed deployment satisfies `reached` and returns it, reporting the last one
/// listed otherwise.
async fn wait_for_deployment(
    backend: &support::RunningBackend,
    deployment_id: &str,
    reached: impl Fn(&ModelDeployment) -> bool,
) -> ModelDeployment {
    let mut models = backend.model_client();
    let mut last = None;
    let reached = tokio::time::timeout(support::CONVERGENCE_DEADLINE, async {
        loop {
            let deployment = models
                .list_model_deployments(ListModelDeploymentsRequest {})
                .await
                .expect("model deployment list")
                .into_inner()
                .deployments
                .into_iter()
                .find(|deployment| deployment.model_deployment_id == deployment_id);
            match deployment {
                Some(deployment) if reached(&deployment) => return deployment,
                deployment => last = deployment,
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    reached.unwrap_or_else(|_| panic!("deployment {deployment_id} never reached; last {last:#?}"))
}

/// Follows the node memory watch until the fixture node's fresh reading and pools satisfy
/// `reached`, and returns them. Each distinct fresh state on the way is recorded in `states` and
/// asserted to draw, in every pool, bytes within what `bounds` gives for that pool of the state,
/// and never past its total.
async fn follow_node_memory(
    watch: &mut tonic::Streaming<WatchResourcesResponse>,
    states: &mut Vec<Vec<MemoryPool>>,
    step: &str,
    bounds: &dyn Fn(&MemoryPool, &[MemoryPool]) -> RangeInclusive<u64>,
    reached: &dyn Fn(Option<&Timestamp>, &[MemoryPool]) -> bool,
) -> (Option<Timestamp>, Vec<MemoryPool>) {
    let followed = tokio::time::timeout(support::CONVERGENCE_DEADLINE, async {
        loop {
            let response = watch
                .message()
                .await
                .expect("resource watch")
                .expect("open resource watch");
            let Some(watch_resources_response::Event::Resource(KeyedResource {
                payload: Some(Payload::NodeMemory(memory)),
                ..
            })) = response.event
            else {
                continue;
            };
            let Some(node) = memory.nodes.into_iter().find(|node| {
                node.site_node_id == "fixture-node" && node.state() == NodeMemoryState::Available
            }) else {
                continue;
            };
            let memory_observed_at = node.observed_at;
            let pools = node
                .pools
                .into_iter()
                .map(|pool| pool.pool.unwrap_or_default())
                .collect::<Vec<_>>();
            if states.last() != Some(&pools) {
                for pool in &pools {
                    let bounds = bounds(pool, &pools);
                    assert!(
                        bounds.contains(&drawn_bytes(pool)) && pool.over_total_bytes == 0,
                        "{step}: pool {:?} {} draws {} bytes, bounds {bounds:?}, past its total \
                         by {}; distinct states so far {states:#?}, this one {pools:#?}",
                        pool.kind(),
                        pool.device_id,
                        drawn_bytes(pool),
                        pool.over_total_bytes,
                    );
                }
                states.push(pools.clone());
            }
            if reached(memory_observed_at.as_ref(), &pools) {
                return (memory_observed_at, pools);
            }
        }
    })
    .await;
    followed.unwrap_or_else(|_| panic!("{step}: never reached; distinct states {states:#?}"))
}

/// Bytes a pool draws: every segment's.
fn drawn_bytes(pool: &MemoryPool) -> u64 {
    pool.segments.iter().map(|segment| segment.bytes).sum()
}

/// Waits until the node memory watch shows the fixture node, fresh, drawing exactly `pools` with
/// no unmeasured deployment, and reports the last payload otherwise.
async fn wait_for_node_memory(
    watch: &mut tonic::Streaming<WatchResourcesResponse>,
    pools: &[MemoryPool],
    step: &str,
) {
    wait_for_fixture_node(watch, step, |node| {
        node.pools.iter().all(|pool| pool.unmeasured.is_empty())
            && node
                .pools
                .iter()
                .map(|pool| pool.pool.clone().unwrap_or_default())
                .eq(pools.iter().cloned())
    })
    .await;
}

/// Waits until the manager's node memory shows `deployment_id`'s estimate claimed on the fixture
/// node. That needs the manager to have accepted a status of the node listing the deployment, so
/// a capacity read or a full GPU creation after it counts the claim. Opens its own watch, which
/// starts from the current state.
async fn wait_for_claim(backend: &support::RunningBackend, deployment_id: &str) {
    let mut watch = watch_node_memory(backend).await;
    wait_for_fixture_node(&mut watch, "the deployment's claim", |node| {
        node.pools
            .iter()
            .filter_map(|pool| pool.pool.as_ref())
            .flat_map(|pool| &pool.segments)
            .any(|segment| {
                segment.source() == MemorySegmentSource::Claimed
                    && segment.owner
                        == Some(memory_segment::Owner::ModelDeploymentId(
                            deployment_id.to_owned(),
                        ))
            })
    })
    .await;
}

/// Follows the node memory watch until the fresh, available fixture node satisfies `reached`,
/// and reports the last payload otherwise.
async fn wait_for_fixture_node(
    watch: &mut tonic::Streaming<WatchResourcesResponse>,
    step: &str,
    reached: impl Fn(&NodeMemory) -> bool,
) {
    let mut last = None;
    let found = tokio::time::timeout(support::CONVERGENCE_DEADLINE, async {
        loop {
            let response = watch
                .message()
                .await
                .expect("resource watch")
                .expect("open resource watch");
            let Some(watch_resources_response::Event::Resource(KeyedResource {
                payload: Some(Payload::NodeMemory(memory)),
                ..
            })) = response.event
            else {
                continue;
            };
            let node = memory
                .nodes
                .iter()
                .find(|node| node.site_node_id == "fixture-node");
            if node.is_some_and(|node| node.state() == NodeMemoryState::Available && reached(node))
            {
                return;
            }
            last = Some(memory);
        }
    })
    .await;
    assert!(found.is_ok(), "{step}: last node memory {last:?}");
}

/// Deploys the probe model on the declared `machine` and reads the largest fits of the probe,
/// bound by accelerator memory, and of the host probe, bound by host memory, on the same target
/// at each step: idle before the deploy, then held before it loads, held while it loads, and
/// ready. The deployment's accelerator estimate counts once at every step, and its host estimate
/// stays claimed until it is ready. At each step, each probe starts from its exact largest fit, and the
/// placement preview there and one token above draws the deployment and judges as the
/// compatibility read does.
async fn claims_count_a_starting_deployment_once(
    machine: &str,
    probe: [u64; 4],
    host_probe: [u64; 4],
) {
    let root = support::temporary_fast_fixture();
    let description = support::declare_fixture_machine(&root, &[machine]);
    support::configure_observation_interval(&root, 1);
    let darwin = description.platform().operating_system() == "darwin";
    if darwin {
        let [line, engine, _] = support::DARWIN_NIX_ENGINE_CATALOG else {
            panic!("darwin fixture catalog holds an engine line, its engine and a model");
        };
        for (path, contents) in [line, engine] {
            fs::write(root.join("catalog").join(path), contents).expect("darwin fixture engine");
        }
    }
    fs::write(
        root.join("catalog/models/probe-model.yaml"),
        probe_model(darwin),
    )
    .expect("probe model");
    let simulation = support::simulated_model_transition_test_support();
    let backend = support::RunningBackend::start_with_snapshot_collector(
        support::configuration(&root),
        BackendOptions {
            timing: support::instant_startup_timing(),
            ..BackendOptions::test_development()
        },
        BackendTestOverrides {
            simulated_runtime: Some(simulation.clone()),
            ..BackendTestOverrides::test()
        },
        // The node declares its machine, so this stands in for hardware nothing reads.
        RealHardware::new().0,
    )
    .await;
    let address = backend.management_address();
    let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
    let idle = render(&description, &[]);
    let largest_fit = |step| read_largest_fits(&backend, machine, &idle, &gpu, step);
    let step = |index: usize| [Some(probe[index]), Some(host_probe[index])];
    support::wait_for_listed_hardware(address, "fixture-node", render(&description, &[])).await;
    assert_eq!(largest_fit(None).await, step(0), "{machine} idle");

    let deployment_id = backend
        .model_client()
        .create_model_deployment(CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Local(
                CreateLocalModelDeploymentRequest {
                    model_id: "probe-model".to_owned(),
                    profile_id: "probe-profile".to_owned(),
                    placement: Some(support::exact_placement("fixture-node", "fixture-target")),
                    configuration: Some(support::local_model_configuration(
                        "probe-artifact",
                        PROBE_DEPLOYED_TOKENS,
                    )),
                },
            )),
            exposure: Some(support::hidden_model_exposure()),
            model_deployment_name: None,
        })
        .await
        .expect("the probe deployment")
        .into_inner()
        .deployment
        .expect("accepted deployment")
        .model_deployment_id;

    // Held before loading, nothing is measured yet: the whole estimate is claimed.
    tokio::time::timeout(
        support::CONVERGENCE_DEADLINE,
        simulation.wait_for_preparation_gate(),
    )
    .await
    .expect("the deployment reaches preparation");
    wait_for_claim(&backend, &deployment_id).await;
    support::wait_for_listed_hardware(address, "fixture-node", render(&description, &[])).await;
    assert_eq!(
        largest_fit(Some((1, &deployment_id))).await,
        step(1),
        "{machine} before loading"
    );

    // Held while loading, the memory is measured and attributed to the deployment.
    simulation.release_preparation_gate();
    tokio::time::timeout(
        support::CONVERGENCE_DEADLINE,
        simulation.wait_for_readiness_gate(),
    )
    .await
    .expect("the deployment reaches loading");
    let loaded = MachineWorkload {
        gpu_bytes: BTreeMap::from([(gpu.clone(), PROBE_DEPLOYED_ACCELERATOR_BYTES)]),
        host_bytes: PROBE_HOST_BYTES,
    };
    support::wait_for_listed_hardware(
        address,
        "fixture-node",
        render(&description, std::slice::from_ref(&loaded)),
    )
    .await;
    wait_for_attributed_memory(
        &backend,
        &deployment_id,
        &gpu,
        PROBE_DEPLOYED_ACCELERATOR_BYTES,
    )
    .await;
    assert_eq!(
        largest_fit(Some((2, &deployment_id))).await,
        step(2),
        "{machine} loading"
    );

    // Ready, it counts its measured use only.
    simulation.release_readiness_gate();
    support::wait_for_ready(address, &deployment_id).await;
    assert_eq!(
        largest_fit(Some((3, &deployment_id))).await,
        step(3),
        "{machine} ready"
    );
    backend.stop().await;
}

/// Reads the largest fits of the probe and of the host probe on the fixture target, checking that
/// each starts from the derived total of its context per request and parallel requests, which fit,
/// and previews
/// its largest fit as [`check_previews`] expects at `step`.
async fn read_largest_fits(
    backend: &support::RunningBackend,
    machine: &str,
    idle: &HardwareSnapshot,
    gpu: &str,
    step: Option<(usize, &str)>,
) -> [Option<u64>; 2] {
    let response = backend
        .model_client()
        .list_model_profile_compatibility(ListModelProfileCompatibilityRequest {
            model_id: Some("probe-model".to_owned()),
            target: Some(support::exact_placement("fixture-node", "fixture-target")),
            scenario: None,
        })
        .await
        .expect("profile compatibility")
        .into_inner();
    let [probe, host_probe] = response.entries.as_slice() else {
        panic!("probe and host probe entries: {response:?}");
    };
    assert_eq!(
        (probe.profile_id.as_str(), host_probe.profile_id.as_str()),
        ("probe-profile", "host-probe-profile")
    );
    let largest = [
        probe.largest_total_context_tokens,
        host_probe.largest_total_context_tokens,
    ];
    for (entry, largest) in [probe, host_probe].into_iter().zip(largest) {
        let largest = largest.expect("a largest fit");
        // The engine's 8192 tokens per request for the 4 parallel requests fit.
        assert_eq!(
            (
                entry.starting_total_context_tokens,
                entry.starting_total_context_source(),
            ),
            (Some(32_768), StartingTotalContextSource::DerivedTotal),
            "{machine} {}",
            entry.profile_id
        );
        check_previews(backend, machine, idle, gpu, entry, largest, step).await;
    }
    largest
}

/// Previews the compatibility `entry`'s profile at its `largest` fitting total context and one
/// token above it, and checks each preview against the compatibility read's free memory verdict for the same
/// total and against the pools `machine` draws from `idle` plus the probe deployment at `step`
/// (1 before loading, 2 loading, 3 ready), when it is deployed.
async fn check_previews(
    backend: &support::RunningBackend,
    machine: &str,
    idle: &HardwareSnapshot,
    gpu: &str,
    entry: &ModelProfileCompatibility,
    largest: u64,
    step: Option<(usize, &str)>,
) {
    // The largest fit rounds down to whole 1024-token steps, so one step more exceeds the line.
    for (total_context, expected_fit) in [
        (largest, MemoryFit::Fits),
        (largest + 1024, MemoryFit::Exceeds),
    ] {
        let label = format!("{machine} {} at {total_context}", entry.profile_id);
        let estimate = backend
            .model_client()
            .estimate_local_model_resources(EstimateLocalModelResourcesRequest {
                model_id: "probe-model".to_owned(),
                profile_id: entry.profile_id.clone(),
                configuration: Some(support::local_model_configuration(
                    "probe-artifact",
                    total_context,
                )),
                placement: Some(support::exact_placement("fixture-node", "fixture-target")),
            })
            .await
            .expect("resource estimate")
            .into_inner();
        let preview = estimate.placement_preview.expect("a placement preview");
        let compatibility = backend
            .model_client()
            .list_model_profile_compatibility(ListModelProfileCompatibilityRequest {
                model_id: Some("probe-model".to_owned()),
                target: Some(support::exact_placement("fixture-node", "fixture-target")),
                scenario: Some(SizingScenario {
                    total_context_tokens: Some(total_context),
                    context_tokens_per_request: None,
                    parallel_requests: None,
                }),
            })
            .await
            .expect("profile compatibility")
            .into_inner()
            .entries
            .into_iter()
            .find(|candidate| candidate.profile_id == entry.profile_id)
            .expect("the profile's entry");

        assert_eq!(preview.free_memory_fit(), expected_fit, "{label}");
        assert_eq!(compatibility.free_memory_fit(), expected_fit, "{label}");
        assert!(preview.observed_at.is_some(), "{label}: reading time");
        let expected = expected_preview(idle, gpu, &entry.profile_id, total_context, step);
        assert_eq!(
            PlacementPreview {
                observed_at: None,
                ..preview
            },
            expected,
            "{label}"
        );
        assert_eq!(
            estimate.memory_parameter_fits,
            prompt_cache_fit(&expected)
                .map(|largest_fit| MemoryParameterFit {
                    parameter_id: "prompt-cache-memory-mib".to_owned(),
                    largest_fit,
                })
                .into_iter()
                .collect::<Vec<_>>(),
            "{label}: prompt cache"
        );
        // The estimate varies the total context itself, so its total context's bound never passes
        // the compatibility read's largest fit at the profile's other values, whatever total it was
        // asked about, and is that fit when memory is what bounds it.
        let bound = estimate
            .total_context_bound
            .unwrap_or_else(|| panic!("{label}: no total context bound"));
        assert!(bound.tokens <= largest, "{label}: total context bound");
        if bound.reason() == dotcore_proto::dotcore::model::v1::ContextBoundReason::LargestFit {
            assert_eq!(bound.tokens, largest, "{label}: total context fit");
        }
    }
}

/// The largest prompt cache in MiB that fits beside the configuration `expected` previews: the
/// room its host pool leaves under the fit line, within the fixture engine's maximum of 64 GiB,
/// when everything fits, and none otherwise.
fn prompt_cache_fit(expected: &PlacementPreview) -> Option<u64> {
    if expected.free_memory_fit() != MemoryFit::Fits {
        return None;
    }
    let host = expected.pools.last().expect("a host pool");
    let drawn = host
        .pool
        .as_ref()
        .expect("pool")
        .segments
        .iter()
        .map(|segment| segment.bytes)
        .sum::<u64>();
    let line = host.fit_line_bytes.expect("a fit line");
    Some(((line - drawn) / MIB).min(65_536))
}

/// The placement preview the probe profile `profile_id` at `total_context` gets on the target of
/// `gpu`, from the machine's `idle` reading plus the probe deployment at `step`: claimed before
/// loading; while loading, its accelerator memory measured and its host memory measured and still
/// claimed; once ready, its measured accelerator memory, and on a dedicated GPU its host estimate
/// standing for its host use.
fn expected_preview(
    idle: &HardwareSnapshot,
    gpu: &str,
    profile_id: &str,
    total_context: u64,
    step: Option<(usize, &str)>,
) -> PlacementPreview {
    use MemorySegmentSource::{Claimed, Estimated, Measured, Other, Previewed};

    let scaled = total_context * PROBE_BYTES_PER_TOKEN;
    let (accelerator_demand, host_demand) = match profile_id {
        "probe-profile" => (scaled, PROBE_HOST_BYTES),
        _ => (PROBE_HOST_BYTES, scaled),
    };
    let segment = |source: MemorySegmentSource, owned: bool, bytes| MemorySegment {
        source: source as i32,
        owner: step
            .filter(|_| owned)
            .map(|(_, id)| memory_segment::Owner::ModelDeploymentId(id.to_owned())),
        bytes,
    };
    let device = idle
        .accelerators
        .iter()
        .flat_map(|observation| match &observation.result {
            Some(accelerator_observation::Result::Facts(set)) => set.facts.clone(),
            _ => Vec::new(),
        })
        .find(|fact| fact.device_id == gpu)
        .expect("the target's GPU");
    let Some(host_observation::Result::Facts(host)) =
        idle.host.as_ref().and_then(|host| host.result.clone())
    else {
        panic!("host facts");
    };
    let host_idle = host.total_memory_bytes - host.available_memory_bytes;
    let unified = device.memory_architecture() == AcceleratorMemoryArchitecture::Unified;
    let deployed = PROBE_DEPLOYED_ACCELERATOR_BYTES;
    let step = step.map_or(0, |(step, _)| step);

    let mut pools = Vec::new();
    if !unified {
        let deployment = match step {
            0 => Vec::new(),
            1 => vec![segment(Claimed, true, deployed)],
            _ => vec![segment(Measured, true, deployed)],
        };
        let used = device.used_memory_bytes.expect("GPU use");
        pools.push(pool(
            MemoryPoolKind::Device,
            &device,
            device.total_memory_bytes.expect("GPU total"),
            [deployment, vec![segment(Other, false, used)]].concat(),
            used + if step > 0 { deployed } else { 0 },
            accelerator_demand,
        ));
    }
    let (deployment, measured) = match (unified, step) {
        (_, 0) => (Vec::new(), host_idle),
        (false, 1) => (vec![segment(Claimed, true, PROBE_HOST_BYTES)], host_idle),
        (false, 2) => (
            vec![segment(Claimed, true, PROBE_HOST_BYTES)],
            host_idle + PROBE_HOST_BYTES,
        ),
        (false, _) => (
            vec![segment(Estimated, true, PROBE_HOST_BYTES)],
            host_idle + PROBE_HOST_BYTES,
        ),
        (true, 1) => (
            vec![segment(Claimed, true, deployed + PROBE_HOST_BYTES)],
            host_idle,
        ),
        (true, 2) => (
            vec![
                segment(Measured, true, deployed),
                segment(Claimed, true, PROBE_HOST_BYTES),
            ],
            host_idle + deployed + PROBE_HOST_BYTES,
        ),
        (true, _) => (
            vec![segment(Measured, true, deployed)],
            host_idle + deployed + PROBE_HOST_BYTES,
        ),
    };
    let accounted = deployment
        .iter()
        .filter(|segment| segment.source() != Claimed)
        .map(|segment| segment.bytes)
        .sum::<u64>();
    let claimed = deployment
        .iter()
        .filter(|segment| segment.source() == Claimed)
        .map(|segment| segment.bytes)
        .sum::<u64>();
    pools.push(pool(
        MemoryPoolKind::Host,
        &AcceleratorFacts::default(),
        host.total_memory_bytes,
        [
            deployment,
            vec![segment(Other, false, measured - accounted)],
        ]
        .concat(),
        measured + claimed,
        if unified {
            accelerator_demand + host_demand
        } else {
            host_demand
        },
    ));
    for pool in &mut pools {
        let pool = pool.pool.as_mut().expect("pool");
        let demand = pool.segments.last().expect("segments").bytes;
        pool.segments
            .retain(|segment| segment.bytes > 0 || segment.source() == Previewed);
        assert!(demand > 0, "every pool holds part of the demand");
    }
    let free_memory_fit = if pools
        .iter()
        .any(|pool| pool.free_memory_fit() == MemoryFit::Exceeds)
    {
        MemoryFit::Exceeds
    } else {
        MemoryFit::Fits
    };
    PlacementPreview {
        pools,
        free_memory_fit: free_memory_fit as i32,
        observed_at: None,
    }
}

/// One pool of an expected preview holding `occupied` bytes drawn as `segments`, with `demand`
/// added on top and judged against its total less the headroom: 1% of a device pool, the host reserve of a host pool.
fn pool(
    kind: MemoryPoolKind,
    device: &AcceleratorFacts,
    total: u64,
    segments: Vec<MemorySegment>,
    occupied: u64,
    demand: u64,
) -> MemoryPoolPreview {
    let line = match kind {
        MemoryPoolKind::Host => total - host_reserve_bytes(total),
        _ => total - total / 100,
    };
    let drawn = occupied + demand;
    let (over_by_bytes, beyond_total) = match drawn {
        drawn if drawn > total => (drawn - total, true),
        drawn if drawn > line => (drawn - line, false),
        _ => (0, false),
    };
    MemoryPoolPreview {
        pool: Some(MemoryPool {
            kind: kind as i32,
            device_id: device.device_id.clone(),
            device_name: device.model.clone(),
            device_index: device.vendor_index,
            total_bytes: Some(total),
            segments: [
                segments,
                vec![MemorySegment {
                    source: MemorySegmentSource::Previewed as i32,
                    owner: None,
                    bytes: demand,
                }],
            ]
            .concat(),
            over_total_bytes: drawn.saturating_sub(total),
        }),
        fit_line_bytes: Some(line),
        free_memory_fit: if drawn > line {
            MemoryFit::Exceeds
        } else {
            MemoryFit::Fits
        } as i32,
        over_by_bytes,
        beyond_total,
    }
}

/// Waits until the manager lists `bytes` of accelerator memory on `gpu` attributed to the
/// deployment.
async fn wait_for_attributed_memory(
    backend: &support::RunningBackend,
    deployment_id: &str,
    gpu: &str,
    bytes: u64,
) {
    let mut last = None;
    let attributed = tokio::time::timeout(support::CONVERGENCE_DEADLINE, async {
        loop {
            let memory = backend
                .model_client()
                .list_model_deployments(ListModelDeploymentsRequest {})
                .await
                .expect("model deployments")
                .into_inner()
                .deployments
                .into_iter()
                .find(|deployment| deployment.model_deployment_id == deployment_id)
                .and_then(|deployment| deployment.accelerator_memory)
                .and_then(|memory| memory.result);
            if let Some(accelerator_memory_observation::Result::Available(usage)) = &memory
                && usage
                    .devices
                    .iter()
                    .map(|device| (device.device_id.as_str(), device.used_memory_bytes))
                    .eq([(gpu, bytes)])
            {
                return;
            }
            last = memory;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        attributed.is_ok(),
        "no attributed memory of {bytes} bytes on {gpu}; last {last:?}"
    );
}

/// The probe model, on the fixture Linux NVIDIA engine or the darwin Nix fixture engine. Its probe
/// profile takes 8192 bytes of accelerator memory per token of total context and 256 MiB of host
/// memory; its host probe profile swaps the two, so host memory bounds its largest fit. Both take
/// their prompt cache in host memory too.
fn probe_model(darwin: bool) -> String {
    let (engine, class) = if darwin {
        ("fixture-nix-engine", "apple")
    } else {
        ("fixture-engine", "fixture-nvidia")
    };
    format!(
        r#"modelId: "probe-model"
displayName: "probe model"
version: "1"
maximumContextTokens: 262144
artifacts:
  - artifactId: "probe-artifact"
    weightQuantization: "Q8_0"
    source:
      repository: "dotcore/fixture"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file:
        path: "fixture-Q8_0.gguf"
        provenanceDigest: "0000000000000000000000000000000000000000000000000000000000000000"
configurations:
  - configurationId: "probe-configuration"
    engineLineId: "{engine}"
    artifactBindings: [{{ bindingId: "probe-artifact", modelArtifactId: "probe-artifact" }}]
    sizing:
      parameters: {{ bytesPerToken: 8192, hostBytes: {PROBE_HOST_BYTES} }}
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${{bytesPerToken}} * ${{total-context}}"
        hostMemory:
          unit: bytes
          equation: "${{hostBytes}} + ${{prompt-cache-memory-mib}} * MiB"
    hardwareSupport:
      - hardwareClassId: "{class}"
        hardwareRequirements:
          minimumSystemMemoryBytes: "1"
        evidence:
          level: FITTED
          engineReleaseId: "{engine}"
          date: 2026-11-01
        bindingSizing: [{{ bindingId: "probe-artifact" }}]
    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp: {{ fixedSettings: {{ gpuLayers: 0 }} }}
    executionCapabilities: {{ supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }}
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities: {{ supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }}
  - configurationId: "host-probe-configuration"
    engineLineId: "{engine}"
    artifactBindings: [{{ bindingId: "probe-artifact", modelArtifactId: "probe-artifact" }}]
    sizing:
      parameters: {{ bytesPerToken: 8192, acceleratorBytes: {PROBE_HOST_BYTES} }}
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${{acceleratorBytes}}"
        hostMemory:
          unit: bytes
          equation: "${{bytesPerToken}} * ${{total-context}} + ${{prompt-cache-memory-mib}} * MiB"
    hardwareSupport:
      - hardwareClassId: "{class}"
        hardwareRequirements:
          minimumSystemMemoryBytes: "1"
        evidence:
          level: FITTED
          engineReleaseId: "{engine}"
          date: 2026-11-01
        bindingSizing: [{{ bindingId: "probe-artifact" }}]
    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp: {{ fixedSettings: {{ gpuLayers: 0 }} }}
    executionCapabilities: {{ supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }}
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities: {{ supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }}
profiles:
  - profileId: "probe-profile"
    displayName: "Probe profile"
    description: "Sizes linearly in the total context."
    configurationIds: ["probe-configuration"]
    defaultModelArtifactBindingId: "probe-artifact"
    engineParameterDefaults:
      values:
        - {{ parameterId: "prompt-cache-memory-mib", unsignedInteger: "0" }}
  - profileId: "host-probe-profile"
    displayName: "Host probe profile"
    description: "Sizes linearly in the total context in host memory."
    configurationIds: ["host-probe-configuration"]
    defaultModelArtifactBindingId: "probe-artifact"
    engineParameterDefaults:
      values:
        - {{ parameterId: "prompt-cache-memory-mib", unsignedInteger: "0" }}
"#
    )
}

/// The probe model without sizing, named `unsized-model`, whose hardware support declares the
/// per-device `minimum` when given one. Its maximum context is above what the RTX 5090's whole
/// pool holds, so the context the engine starts with bounds each request.
fn unsized_probe_model(minimum: Option<u64>) -> String {
    let requirements = match minimum {
        Some(bytes) => {
            format!("minimumSystemMemoryBytes: \"1\", minimumMemoryBytesPerDevice: \"{bytes}\"")
        }
        None => "minimumSystemMemoryBytes: \"1\"".to_owned(),
    };
    format!(
        r#"modelId: "unsized-model"
displayName: "unsized model"
version: "1"
maximumContextTokens: 1048576
artifacts:
  - artifactId: "probe-artifact"
    weightQuantization: "Q8_0"
    source:
      repository: "dotcore/fixture"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file:
        path: "fixture-Q8_0.gguf"
        provenanceDigest: "0000000000000000000000000000000000000000000000000000000000000000"
configurations:
  - configurationId: "probe-configuration"
    engineLineId: "fixture-engine"
    artifactBindings: [{{ bindingId: "probe-artifact", modelArtifactId: "probe-artifact" }}]
    hardwareSupport:
      - hardwareClassId: "fixture-nvidia"
        hardwareRequirements: {{ {requirements} }}
    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp: {{ fixedSettings: {{ gpuLayers: 0 }} }}
    executionCapabilities: {{ supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }}
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities: {{ supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }}
profiles:
  - profileId: "probe-profile"
    displayName: "Probe profile"
    description: "Leaves its memory to the engine."
    configurationIds: ["probe-configuration"]
    defaultModelArtifactBindingId: "probe-artifact"
    engineParameterDefaults:
      values:
        - {{ parameterId: "prompt-cache-memory-mib", unsignedInteger: "0" }}
"#
    )
}

/// A probe model named `model_id` whose probe profile takes `accelerator_bytes` at the deployed
/// total context.
fn sized_probe_model(model_id: &str, accelerator_bytes: u64) -> String {
    assert_eq!(
        accelerator_bytes % PROBE_DEPLOYED_TOKENS,
        0,
        "whole bytes per token"
    );
    probe_model(false)
        .replace(
            "modelId: \"probe-model\"",
            &format!("modelId: \"{model_id}\""),
        )
        .replace(
            "bytesPerToken: 8192",
            &format!(
                "bytesPerToken: {}",
                accelerator_bytes / PROBE_DEPLOYED_TOKENS
            ),
        )
}

/// Adds a simulated model target to the fixture site at `root` beside its first one, holding the
/// declared machine's GPU `gpu`.
fn add_simulated_target(root: &Path, execution_target_id: &str, gpu: &str) {
    let site_path = root.join("site.yaml");
    let mut site: Site = dotcore_proto::yaml::from_file(&site_path).expect("fixture site.yaml");
    let mut target = site
        .execution_targets
        .iter()
        .find(|target| target.execution_target_id == "fixture-target")
        .expect("simulated model target")
        .clone();
    target.execution_target_id = execution_target_id.to_owned();
    target.display_name = format!("{} · {execution_target_id}", target.display_name);
    target.accelerator_device_ids = vec![gpu.to_owned()];
    site.execution_targets.push(target);
    fs::write(
        &site_path,
        dotcore_proto::yaml::to_string(&site).expect("site.yaml"),
    )
    .expect("write site.yaml");
}

/// Simulated runtime controls with no lifecycle delay; on [`BackendOptions::test`] the workloads
/// have no startup activity either.
fn fast_simulation() -> BackendTestOverrides {
    BackendTestOverrides {
        simulated_runtime: Some(
            SimulatedRuntimeTestSupport::with_stop_failures(0)
                .with_lifecycle_delays(Duration::ZERO, Duration::ZERO),
        ),
        ..BackendTestOverrides::test()
    }
}

/// Instant-startup test timing whose watches tick on the production schedule. A node sends its
/// observation and the statuses attributing that collection as separate messages, and a tick
/// reads both only after the production read delay past the reading slot, so a watched state
/// never pairs a new reading with an attribution from the collection before it and counts a
/// deployment's memory twice.
fn watched_reading_timing() -> Timing {
    let timing = Timing {
        watch: Timing::production().watch,
        ..support::instant_startup_timing()
    };
    timing.check().expect("watched reading timing");
    timing
}

/// The snapshot `machine` renders with `workloads` running, as the manager lists it.
fn render(machine: &MachineDescription, workloads: &[MachineWorkload]) -> HardwareSnapshot {
    machine
        .render(workloads, UNIX_EPOCH)
        .expect("declared machine snapshot")
}

/// Every regular file under `root`, relative to it; none when it doesn't exist.
fn files_under(root: &Path) -> Vec<String> {
    fn visit(root: &Path, directory: &Path, files: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("cache entry").path();
            if path.is_dir() {
                visit(root, &path, files);
            } else {
                files.push(
                    path.strip_prefix(root)
                        .expect("cache file")
                        .display()
                        .to_string(),
                );
            }
        }
    }

    let mut files = Vec::new();
    visit(root, root, &mut files);
    files.sort();
    files
}

/// Stands in for the host's hardware collector and counts every read of it.
struct RealHardware {
    reads: Arc<AtomicUsize>,
}

impl RealHardware {
    fn new() -> (Self, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        (
            Self {
                reads: Arc::clone(&reads),
            },
            reads,
        )
    }
}

impl HardwareSnapshotSource for RealHardware {
    fn collect_snapshot(&self) -> HardwareSnapshot {
        self.reads.fetch_add(1, Ordering::SeqCst);
        HardwareSnapshot::default()
    }

    fn sample(&self) -> HardwareSample {
        self.reads.fetch_add(1, Ordering::SeqCst);
        HardwareSample::default()
    }

    fn collect_observation(&self) -> NodeHardwareObservation {
        self.reads.fetch_add(1, Ordering::SeqCst);
        NodeHardwareObservation {
            snapshot: HardwareSnapshot::default(),
            accelerator_processes:
                dotcore_domain::hardware_observation::AcceleratorProcessObservation::Observed(
                    Vec::new(),
                ),
        }
    }
}
