use std::{
    future::ready,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use dotcore_artifact::{
    ArtifactManager, OciImagePreparer, OciPlatform, OciPreparationFuture, OciPreparationRequest,
    PreparedModelArtifacts,
};
use dotcore_catalog::{Catalog, CatalogModelId, OciArtifactPolicy};
use dotcore_domain::{
    SiteNodeId,
    hardware_observation::{AcceleratorProcessObservation, MemorySample},
};
use dotcore_node_hardware::MachineDescription;
use dotcore_proto::dotcore::{
    catalog::v1::{
        ModelOptionParameterValue, ModelOptionValues, ParameterValue, Selector,
        model_option_parameter_value::Value as ModelOptionValue,
        parameter_value::Value as EngineParameterValueKind,
    },
    model::v1::{
        LocalModelDeploymentConfiguration, ModelCatalogSource, ModelDeploymentSnapshot,
        model_deployment_snapshot,
    },
    observation::v1::{
        AcceleratorFacts, AcceleratorFactsSet, AcceleratorMemoryArchitecture,
        AcceleratorObservation, AcceleratorVendor, HardwareSnapshot, HostFacts, HostObservation,
        accelerator_observation, host_observation,
    },
};
use dotcore_runtime::{
    ExecutionTarget, ObservedWorkload, RuntimeBackend, RuntimeBackendError, RuntimeBackendId,
    RuntimeFuture, WorkloadId, WorkloadLaunch, WorkloadObservation, WorkloadStorageKey,
    WorkloadStorageKind,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::hardware::selection::{select_target_capabilities, selector_matches};
use crate::inference::memory_mode::MemoryMode;
use crate::model::{
    engine::resolved_launch::ResolvedModelLaunch, resolution::resolve_local_launch,
};

#[tokio::test]
async fn facade_launches_exact_materialized_workload_and_reports_private_facts() {
    let catalog = development_catalog();
    let cache_root = temporary_cache_root();
    let oci = Arc::new(RecordingOciPreparer::default());
    let artifacts =
        ArtifactManager::new(cache_root.clone(), Some(oci.clone())).expect("Artifact manager");
    let configuration = selected_configuration(&catalog);
    let expected_artifacts = seed_selected_artifacts(&catalog, &artifacts, &configuration);
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let facade = DirectWorkloadFacade::new(
        catalog,
        artifacts,
        runtime.clone(),
        DevelopmentRuntimeNamespace::derive("experiment-one")
            .expect("development runtime namespace"),
    );

    let facts = facade
        .launch(
            DirectWorkloadLaunchRequest {
                handle_path: cache_root.join("ownership.json"),
                owner_id: "development-run-one".to_owned(),
                model_id: CatalogModelId(FIXTURE_MODEL_ID.to_owned()),
                profile_id: FIXTURE_PROFILE_ID.to_owned(),
                configuration,
                execution_target: ExecutionTarget {
                    managed_node_id: SiteNodeId::for_test("development-node"),
                    accelerator_device_ids: vec!["0".to_owned()],
                },
            },
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("direct development launch");

    let launches = runtime.launches();
    assert_eq!(launches.len(), 1);
    let launch = launches.into_iter().next().expect("one runtime launch");
    assert_eq!(
        launch.spec.required_platform,
        dotcore_domain::ExecutionPlatform::linux_amd64()
    );
    assert_eq!(facts.format_version, 2);
    assert_eq!(facts.model_id, CatalogModelId(FIXTURE_MODEL_ID.to_owned()));
    assert_eq!(facts.profile_id, FIXTURE_PROFILE_ID);
    assert_eq!(facts.configuration_id, "fixture-configuration");
    assert_eq!(facts.model_artifact_id, "fixture-artifact");
    assert_eq!(
        facts.auxiliary_artifact_ids,
        ["vision-projector", "mtp-draft"]
    );
    assert_eq!(facts.engine_release_id, "fixture-engine");
    assert_eq!(facts.engine_artifact_id, "fixture-linux");
    assert_eq!(facts.engine_version, "1");
    assert_eq!(facts.desired_launch_plan.format_version, 4);
    assert_eq!(
        facts.runtime_backend_id,
        RuntimeBackendId("runtime/docker".to_owned())
    );
    assert_eq!(facts.workload_id, launch.correlation_workload_id());
    assert_eq!(
        facts.workload_id.0,
        "dotcore_development-6aedcbb34d83dcf1611bb92f048869885b01538d68d95978_runner-5441427ad44c87d0862f074f160f4685e86327a2f8a8b6b572d6ef0d_11563384212875009554"
    );
    assert_eq!(
        facts.correlation,
        WorkloadCorrelation {
            owner_id: "runner-5441427ad44c87d0862f074f160f4685e86327a2f8a8b6b572d6ef0d".to_owned(),
            reconcile_generation: 11_563_384_212_875_009_554,
        }
    );
    assert_eq!(facts.correlation, launch.correlation);
    assert_eq!(facts.runtime_process_id, "sha256:development-container");
    assert_eq!(facts.process_id, 4242);
    assert_eq!(facts.materialized_mounts, launch.spec.artifacts);
    assert_eq!(
        facts.materialized_argv,
        [
            "/app/llama-server",
            "--model",
            "/opt/dotcore/models/model.gguf",
            "--alias",
            FIXTURE_MODEL_ID,
            "--host",
            "0.0.0.0",
            "--port",
            "8080",
            "--ctx-size",
            "32768",
            "--n-gpu-layers",
            "99",
            "--flash-attn",
            "on",
            "--jinja",
            "--cache-ram",
            "2048",
            "-np",
            "4",
            "--kv-unified",
            "--kv-unified-per-slot",
            "8192",
            "--mmproj",
            "/opt/dotcore/models/projector.gguf",
            "--image-min-tokens",
            "280",
            "--image-max-tokens",
            "280",
            "--spec-type",
            "draft-mtp",
            "--model-draft",
            "/opt/dotcore/models/speculative-draft.gguf",
            "--spec-draft-n-max",
            "2",
            "--seed",
            "7",
        ]
    );
    assert_eq!(
        facts.materialized_mounts,
        [
            dotcore_runtime::WorkloadArtifactBinding {
                name: "model".to_owned(),
                source: expected_artifacts.path("model").clone(),
                destination: "/opt/dotcore/models/model.gguf".to_owned(),
                read_only: true,
            },
            dotcore_runtime::WorkloadArtifactBinding {
                name: "speculative-draft".to_owned(),
                source: expected_artifacts.path("speculative-draft").clone(),
                destination: "/opt/dotcore/models/speculative-draft.gguf".to_owned(),
                read_only: true,
            },
            dotcore_runtime::WorkloadArtifactBinding {
                name: "vision-projector".to_owned(),
                source: expected_artifacts.path("vision-projector").clone(),
                destination: "/opt/dotcore/models/projector.gguf".to_owned(),
                read_only: true,
            },
        ]
    );
    assert_eq!(
        facts.loopback_endpoints,
        [DevelopmentLoopbackEndpoint {
            port_name: "http".to_owned(),
            host: "127.0.0.1".to_owned(),
            host_port: 49152,
        }]
    );
    assert_eq!(
        facts.materialized_argv[facts.materialized_argv.len() - 2..],
        ["--seed", "7"]
    );
    let handle = OwnershipHandleFile::open(&cache_root.join("ownership.json")).expect("handle");
    assert_eq!(
        handle.handle().launch_inputs.custom_argument_tokens,
        ["--seed", "7"]
    );
    // The engine cache this launch attaches doesn't exist yet in the runtime; a development build
    // of a catalog without a revision records no revision.
    assert_eq!(
        handle.handle().launch_inputs.engine_cache(),
        dotcore_proto::dotcore::telemetry::record::v1::EngineCacheState::Cold
    );
    assert_eq!(
        handle.handle().build,
        Some(dotcore_proto::dotcore::telemetry::record::v1::Build {
            node_revision: String::new(),
            development_build: true,
            catalog_revision: String::new(),
        })
    );
    assert_eq!(
        handle
            .handle()
            .machine
            .as_ref()
            .map(|machine| (machine.os.as_str(), machine.architecture.as_str())),
        Some(("linux", "amd64"))
    );
    assert_eq!(
            oci.requests(),
            [OciPreparationRequest {
                reference: "registry.dotcore.test/fixture@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
                platform: OciPlatform {
                    operating_system: "linux".to_owned(),
                    architecture: "amd64".to_owned(),
                    variant: None,
                },
                source: dotcore_artifact::OciPreparationSource::ImmutableRemote,
            }]
        );
    std::fs::remove_dir_all(cache_root).expect("cache cleanup");
}

#[test]
fn launch_defaults_leave_both_context_values_and_the_memory_mode_to_resolution() {
    let catalog = development_catalog();
    let artifacts = ArtifactManager::new(
        temporary_cache_root(),
        Some(Arc::new(RecordingOciPreparer::default())),
    )
    .expect("Artifact manager");
    let facade = DirectWorkloadFacade::new(
        catalog,
        artifacts,
        Arc::new(RecordingDevelopmentRuntime::default()),
        DevelopmentRuntimeNamespace::derive("experiment-one")
            .expect("development runtime namespace"),
    );

    let defaults = facade
        .local_launch_defaults(
            &CatalogModelId(FIXTURE_MODEL_ID.to_owned()),
            FIXTURE_PROFILE_ID,
        )
        .expect("launch defaults");

    // Resolution applies the context per request's default only by context, so a full GPU
    // launch keeps it empty.
    let parameter_ids = defaults
        .engine_parameter_values
        .iter()
        .flat_map(|values| &values.values)
        .map(|value| value.parameter_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        parameter_ids,
        ["prompt-cache-memory-mib", "parallel-requests"]
    );
    assert_eq!(defaults.memory_mode, None);
}

#[tokio::test]
async fn a_context_per_request_override_derives_the_launched_total_context() {
    let catalog = development_catalog();
    let cache_root = temporary_cache_root();
    let artifacts = ArtifactManager::new(
        cache_root.clone(),
        Some(Arc::new(RecordingOciPreparer::default())),
    )
    .expect("Artifact manager");
    // The override lands over the profile defaults, which leave both context values out.
    let mut configuration = selected_configuration(&catalog);
    configuration
        .engine_parameter_values
        .get_or_insert_default()
        .values
        .push(ParameterValue {
            parameter_id: "context-per-request".to_owned(),
            value: Some(EngineParameterValueKind::UnsignedInteger(4096)),
        });
    seed_selected_artifacts(&catalog, &artifacts, &configuration);
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let facade = DirectWorkloadFacade::new(
        catalog,
        artifacts,
        runtime.clone(),
        DevelopmentRuntimeNamespace::derive("experiment-one")
            .expect("development runtime namespace"),
    );

    let facts = facade
        .launch(
            DirectWorkloadLaunchRequest {
                handle_path: cache_root.join("ownership.json"),
                owner_id: "development-run-one".to_owned(),
                model_id: CatalogModelId(FIXTURE_MODEL_ID.to_owned()),
                profile_id: FIXTURE_PROFILE_ID.to_owned(),
                configuration,
                execution_target: ExecutionTarget {
                    managed_node_id: SiteNodeId::for_test("development-node"),
                    accelerator_device_ids: vec!["0".to_owned()],
                },
            },
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("direct development launch");

    // 4096 tokens for each of the profile's 4 parallel requests.
    let context_values = facts
        .engine_parameter_values
        .values
        .iter()
        .filter(|value| {
            ["context-per-request", "total-context"].contains(&value.parameter_id.as_str())
        })
        .map(|value| (value.parameter_id.as_str(), value.value.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        context_values,
        [
            (
                "context-per-request",
                Some(EngineParameterValueKind::UnsignedInteger(4096))
            ),
            (
                "total-context",
                Some(EngineParameterValueKind::UnsignedInteger(16_384))
            ),
        ]
    );
    assert!(
        facts
            .materialized_argv
            .windows(2)
            .any(|pair| pair == ["--ctx-size", "16384"]),
        "{:?}",
        facts.materialized_argv
    );
}

#[tokio::test]
async fn a_full_gpu_launch_on_the_line_candidate_reaches_the_engine_with_no_context() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, mut request, root, handle_path) = direct_fixture(runtime, "full-gpu-launch", true);
    let facade = facade
        .with_engine_release(&request.model_id, "fixture-engine-candidate")
        .expect("the line's candidate");
    request.configuration.memory_mode = Some(MemoryMode::FullGpu.to_proto());

    let facts = facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("full GPU development launch");

    assert_eq!(
        (
            facts.engine_release_id.as_str(),
            facts.engine_artifact_id.as_str(),
            facts.engine_version.as_str(),
        ),
        ("fixture-engine-candidate", "fixture-linux-candidate", "2")
    );
    let context_values = facts
        .engine_parameter_values
        .values
        .iter()
        .filter(|value| {
            ["context-per-request", "total-context"].contains(&value.parameter_id.as_str())
        })
        .count();
    assert_eq!(context_values, 0, "{:?}", facts.engine_parameter_values);
    assert!(
        !facts.materialized_argv.contains(&"--ctx-size".to_owned()),
        "{:?}",
        facts.materialized_argv
    );
    assert!(
        facts
            .materialized_argv
            .windows(2)
            .any(|pair| pair == ["--fit", "on"]),
        "{:?}",
        facts.materialized_argv
    );
    let inspection = facade.inspect_handle(&handle_path).await.expect("inspect");
    let snapshot = inspection
        .handle
        .launch_snapshot
        .expect("the handle keeps the resolved launch");
    assert_eq!(snapshot.memory_mode, Some(MemoryMode::FullGpu.to_proto()));
    assert_eq!(
        snapshot
            .engine_artifact
            .as_ref()
            .map(|engine| engine.engine_release_id.as_str()),
        Some("fixture-engine-candidate")
    );
    assert!(snapshot.sizing.expect("sizing").whole_pool_claim);
    // Telemetry records the release that ran.
    assert_eq!(
        inspection.handle.launch_inputs.engine_release_id,
        "fixture-engine-candidate"
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

mod controlled_measurement {
    use std::time::Instant;

    use dotcore_catalog::ACCELERATOR_MEMORY_RESOURCE;
    use dotcore_domain::clock::{Clock, VirtualClock};
    use dotcore_proto::dotcore::telemetry::record::v1::{
        CapacityPoolKind, ConcurrentRequest, DevelopmentLoad, DraftCounts, EngineFactSource,
        GpuMemorySource, LaunchTimeSpan, MeasurementOutcome, MemoryQuantity, ReadGapReason,
        RecordLine, RequestLoad, SamplingCoverage, ScenarioWork, StartupBoundMethod,
        StartupExtractionOutcome, StartupGapReason, StartupOutcome, StartupReadSource,
        StartupStageKind, TimingSource, parameter_value, record_line::Line,
    };
    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use crate::{
        sizing_fit::{self, FitEquation, FitError, FitRequest, ObservedQuantity, SeriesSelection},
        telemetry::RecordLines,
    };

    #[tokio::test]
    async fn dense_basalt_ready_figures_keep_slots_and_require_same_start() {
        use dotcore_domain::host_process::HostProcessIdentity;
        use dotcore_proto::dotcore::{
            engine::v1::resolved_engine_model_state::State,
            model::v1::model_deployment_snapshot::Source,
            telemetry::record::v1::{
                AppliedUnsigned, BasaltFigures, Startup, startup::EngineFigures,
            },
        };
        use tokio::{
            io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
            net::TcpListener,
        };

        use crate::model::engine::test_support::basalt;

        let Some(Source::Local(mut snapshot)) = basalt::local_model_snapshot("fixture").source
        else {
            panic!("local snapshot");
        };
        let Some(State::Basalt(state)) = snapshot
            .resolved_engine_state
            .as_mut()
            .and_then(|resolved| resolved.state.as_mut())
        else {
            panic!("Basalt state");
        };
        let settings = state.fixed_settings.as_mut().unwrap();
        settings.dense_pack = true;
        settings.expert_slot_bytes = 0;
        settings.expert_slot_count = 0;
        settings.expert_vram_mib_parameter_id.clear();
        settings.expert_host_memory_mib_parameter_id.clear();

        for (state, conversation, disruption, expected) in [
            ("idle", r#"{"bytes":0}"#, "", Some(0)),
            ("idle", r#"{"bytes":480}"#, "", Some(480)),
            ("idle", r#"{"cache_mib":0}"#, "", None),
            ("generating", r#"{"bytes":480}"#, "", None),
            ("idle", r#"{"bytes":480}"#, "restart", None),
            ("idle", r#"{"bytes":480}"#, "timeout", None),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("listener");
            let port = listener.local_addr().unwrap().port();
            let runtime = Arc::new(RecordingDevelopmentRuntime::listening_on(port));
            let (facade, request, root, path) =
                direct_fixture(runtime.clone(), "dense-ready", true);
            facade
                .launch(
                    request,
                    CancellationToken::new(),
                    DevelopmentLaunchProgress::default(),
                )
                .await
                .expect("fake launch");

            let process = HostProcessIdentity {
                managed_node_id: SiteNodeId::for_test("development-node"),
                process_id: 4242,
                process_start_token: 1,
            };
            *runtime.host_process.lock().unwrap() = Some(process.clone());
            let ready = runtime.observed(&runtime.launches()[0]);
            let mut handle = OwnershipHandleFile::open(&path).unwrap().handle().clone();
            handle.launch_snapshot = Some(snapshot.clone());
            let slots = AppliedUnsigned {
                value: Some(4),
                source: EngineFactSource::EngineStatus.into(),
            };
            let mut startup = Startup {
                engine_figures: Some(EngineFigures::Basalt(BasaltFigures {
                    serving_slots: Some(slots),
                    ..Default::default()
                })),
                ..Default::default()
            };
            let server = async {
                let (stream, _) = listener.accept().await.expect("metrics request");
                let mut stream = BufReader::new(stream);
                let mut header = String::new();
                stream.read_line(&mut header).await.unwrap();
                assert!(header.starts_with("GET /metrics "), "{header}");
                loop {
                    header.clear();
                    if stream.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
                        break;
                    }
                }
                if disruption == "restart" {
                    *runtime.host_process.lock().unwrap() = Some(HostProcessIdentity {
                        process_start_token: 2,
                        ..process.clone()
                    });
                }
                let body = format!(
                    r#"{{"engine":{{"model":"fixture"}},"live":{{"state":"{state}"}},"conversation":{conversation}}}"#,
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                if disruption == "timeout" {
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(3)).await;
                    tokio::task::yield_now().await;
                    let _ = stream.write_all(response.as_bytes()).await;
                    tokio::time::resume();
                } else {
                    stream
                        .write_all(response.as_bytes())
                        .await
                        .expect("metrics response");
                }
            };
            real_time::bound(Duration::from_secs(5), async {
                tokio::join!(
                    facade.fill_ready_figures(
                        &handle,
                        &ready,
                        SystemTime::UNIX_EPOCH..real_time::wall_now(),
                        &mut startup,
                    ),
                    server,
                );
            })
            .await
            .expect("bounded readiness read");
            let diagnostics = startup
                .evidence
                .as_ref()
                .unwrap()
                .diagnostics
                .as_ref()
                .unwrap();
            assert_eq!(
                diagnostics.extraction(),
                match disruption {
                    "restart" => StartupExtractionOutcome::IdentityMismatch,
                    "timeout" => StartupExtractionOutcome::Timeout,
                    _ => StartupExtractionOutcome::Unsupported,
                }
            );
            assert_eq!(
                startup.engine_figures,
                Some(EngineFigures::Basalt(BasaltFigures {
                    serving_slots: Some(slots),
                    conversation_cache_bytes: expected.map(|value| AppliedUnsigned {
                        value: Some(value),
                        source: EngineFactSource::EngineMetric.into(),
                    }),
                    ..Default::default()
                }))
            );

            *runtime.host_process.lock().unwrap() = Some(process);
            facade.teardown(&path).await.expect("fake launch cleanup");
            std::fs::remove_dir_all(root).expect("cleanup");
        }
    }

    #[tokio::test]
    async fn controlled_capacity_comparison_freezes_inputs_before_image_identity() {
        use crate::{
            capacity::{TargetCapacity, decision_inputs::CapacityReplayError},
            model::{
                engine::test_support::TAG_ONLY_ENGINE_REFERENCE, resolution::EngineLaunchIdentity,
            },
        };

        const IMAGE_ID: &str =
            "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        let root = crate::test_support::canonical_tempdir().expect("workload root");
        let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
        let oci = Arc::new(RecordingOciPreparer {
            local_images: Mutex::new(
                [(TAG_ONLY_ENGINE_REFERENCE.to_owned(), IMAGE_ID.to_owned())].into(),
            ),
            identity_clock: Some(clock.clone()),
            ..RecordingOciPreparer::default()
        });
        let artifacts =
            ArtifactManager::new(root.path().to_path_buf(), Some(oci)).expect("artifact manager");
        let catalog = crate::test_support::tag_only_engine_catalog()
            .with_test_model_artifact_digests_omitted("fixture-model");
        let model_id = CatalogModelId("fixture-model".to_owned());
        let profile_id = "fixture-profile";
        let mut configuration = crate::test_support::local_model_configuration();
        configuration
            .engine_parameter_values
            .as_mut()
            .expect("launch values")
            .values
            .retain(|value| value.parameter_id != "prompt-cache-memory-mib");
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let snapshot = resolve_local_launch(
            &catalog,
            &model_id,
            profile_id,
            &configuration,
            &target,
            &inventory,
            Some(&EngineLaunchIdentity {
                reference: TAG_ONLY_ENGINE_REFERENCE.to_owned(),
                image_id: IMAGE_ID.to_owned(),
            }),
        )
        .and_then(|resolution| resolution.into_snapshot())
        .expect("portable launch plan");
        let resolved = ResolvedModelLaunch::from_local_snapshot(&snapshot).expect("resolved model");
        for path in artifacts
            .expected_model_paths(&resolved.artifacts)
            .expect("paths")
            .artifacts
            .values()
        {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("artifact parent");
            std::fs::write(path, b"development artifact").expect("cached artifact");
        }
        let (port, server) = engine_server_for("fixture-model", true, 90_112, None).await;
        let mut facade = DirectWorkloadFacade::new(
            catalog,
            artifacts,
            Arc::new(RecordingDevelopmentRuntime::listening_on(port)),
            DevelopmentRuntimeNamespace::derive("controlled-capacity").expect("namespace"),
        );
        facade.sample_clock = Arc::new(clock);
        facade.hardware = controlled_hardware();

        for (case, policy) in [
            None,
            Some(CapacityPolicy::Total),
            Some(CapacityPolicy::FreeNow),
        ]
        .into_iter()
        .enumerate()
        {
            let directory = root.path().join(format!("case-{case}"));
            let request = DirectWorkloadLaunchRequest {
                handle_path: directory.with_extension("json"),
                owner_id: "development-run-one".to_owned(),
                model_id: model_id.clone(),
                profile_id: profile_id.to_owned(),
                configuration: configuration.clone(),
                execution_target: ExecutionTarget {
                    managed_node_id: SiteNodeId::for_test("development-node"),
                    accelerator_device_ids: vec!["0".to_owned()],
                },
            };
            let ControlFixture {
                mut control,
                commands,
                mut events,
            } = ControlFixture::new(directory.clone());
            control.capacity_comparison = policy;
            let driver = async {
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Ready(_)
                ));
                commands
                    .send(Some(MeasurementControl::Finish))
                    .await
                    .expect("finish");
            };
            let (result, ()) = tokio::join!(facade.measure(request, control), driver);
            assert_eq!(
                (result.outcome, result.reason, result.cleanup_confirmed),
                (MeasurementOutcome::Finished, "finished", true)
            );
            let lines = read_measurement(directory);
            let [
                RecordLine {
                    line: Some(Line::Launch(launch)),
                    ..
                },
            ] = lines.as_slice()
            else {
                panic!("expected one controlled launch line");
            };
            let decision = launch
                .development
                .as_ref()
                .and_then(|run| run.controlled.as_ref())
                .expect("controlled metadata")
                .capacity_decision
                .as_ref();
            let Some(policy) = policy else {
                assert!(decision.is_none());
                continue;
            };
            let decision = decision.expect("requested capacity comparison");
            assert_eq!(
                (decision.policy(), decision.since_launch_ms),
                (policy, Some(-6))
            );
            assert_eq!(
                decision
                    .pools
                    .iter()
                    .map(|pool| (
                        pool.kind(),
                        pool.total_bytes,
                        pool.measured_used_bytes,
                        pool.known_claimed_bytes,
                        pool.has_unknown_claims,
                    ))
                    .collect::<Vec<_>>(),
                [
                    (
                        CapacityPoolKind::Device,
                        Some(34_190_917_632),
                        None,
                        None,
                        None
                    ),
                    (CapacityPoolKind::Host, Some(64 * GIB), Some(0), None, None),
                ]
            );
            let inputs = launch.inputs.as_ref().expect("launch inputs");
            assert_eq!(
                inputs
                    .free_before_start
                    .as_ref()
                    .and_then(|free| free.host_bytes),
                Some(41_000 * MIB)
            );
            assert!(
                inputs
                    .engine_parameter_values
                    .iter()
                    .any(|value| value.parameter_id == "context-per-request")
            );
            let before = &decision
                .scenario
                .as_ref()
                .expect("comparison settings")
                .engine_parameter_values;
            assert!(
                before
                    .windows(2)
                    .all(|values| values[0].parameter_id < values[1].parameter_id)
            );
            assert!(
                !before
                    .iter()
                    .any(|value| value.parameter_id == "context-per-request")
            );
            assert!(
                before
                    .iter()
                    .any(|value| value.parameter_id == "prompt-cache-memory-mib"
                        && value.value == Some(parameter_value::Value::UnsignedInteger(0)))
            );
            let replay = TargetCapacity::replay_pool_inputs(&decision.pools, policy);
            if policy == CapacityPolicy::Total {
                assert_eq!(
                    replay
                        .expect("standalone total comparison")
                        .0
                        .accelerator_total_bytes(),
                    Some(34_190_917_632)
                );
            } else {
                assert!(matches!(
                    replay,
                    Err(CapacityReplayError::InsufficientPool { index: 0, .. })
                ));
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn controlled_launches_record_only_verified_catalog_revisions() {
        let root = tempfile::tempdir_in(dotcore_domain::test_support::canonical_temp_dir())
            .expect("test root");
        let catalog = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../fixtures/development-catalog")
            .canonicalize()
            .expect("fixture catalog");
        let overlay = root.path().join("overlay");
        dotcore_catalog::test_support::create_empty_catalog_source(&overlay);
        let launcher = std::env::current_exe().expect("executable for native runtime construction");
        let directory = root.path().join("telemetry");
        let source = dotcore_domain::nix::LocalDotcoreSource::parse(
            "path:/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source?rev=0123456789abcdef0123456789abcdef01234567",
        )
        .expect("packaged source fixture");
        let revision = source.revision().to_owned();
        let build = Some(revision.clone());
        let other_revision = "76543210fedcba9876543210fedcba9876543210";
        let bundle = Some(catalog.clone());
        let mut expected = Vec::new();
        let (port, server) = engine_server(true, 90_112).await;
        for (bundled_catalog_root, development_catalog_root, build_revision, catalog_revision) in [
            (bundle.clone(), None, build.clone(), revision.as_str()),
            (bundle.clone(), None, build.clone(), revision.as_str()),
            (
                Some(root.path().join("other-catalog")),
                None,
                build.clone(),
                "",
            ),
            (bundle.clone(), Some(overlay), build.clone(), ""),
            (None, None, build, ""),
            (bundle.clone(), None, None, ""),
            (
                bundle,
                None,
                Some(other_revision.to_owned()),
                other_revision,
            ),
        ] {
            let runtime = Arc::new(RecordingDevelopmentRuntime {
                measurement_bytes: Some((Some(3 * GIB), 0)),
                startup_log: Some(
                    "srv load_model: loading model 'model.gguf'\nload_tensors: offloaded 49/49 layers to GPU",
                ),
                ..RecordingDevelopmentRuntime::listening_on(port)
            });
            let (fixture, mut request, fixture_root, _) =
                direct_fixture(runtime.clone(), "controlled-provenance", true);
            let mut facade = DirectWorkloadFacade::connect(DirectWorkloadFacadeConfig {
                master_catalog_root: catalog.clone(),
                development_catalog_root,
                development_source: None,
                bundled_catalog_root,
                build_revision: build_revision.clone(),
                cache_root: root.path().join("cache"),
                runtime_scope: "controlled-provenance".to_owned(),
                runtime: DevelopmentRuntimeChoice::Native {
                    launcher: Some(launcher.clone()),
                },
            })
            .await
            .expect("connect using the production revision inputs");
            facade.catalog = facade
                .catalog
                .with_test_model_artifact_digests_omitted(FIXTURE_MODEL_ID);
            facade.artifacts = fixture.artifacts;
            facade.runtime = runtime.clone();
            facade.hardware = controlled_hardware();
            facade.test_target_capabilities = fixture.test_target_capabilities;
            let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
            facade.sample_clock = Arc::new(clock.clone());
            request.handle_path = root.path().join(format!("{}.json", expected.len()));
            request.configuration.memory_mode = Some(MemoryMode::FullGpu.to_proto());
            request.configuration.custom_argument_tokens.clear();
            request.configuration.option_overrides.clear();

            let ControlFixture {
                control,
                commands,
                mut events,
            } = ControlFixture::new(directory.clone());
            let driver = async {
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Ready(_)
                ));
                clock.advance(Duration::from_millis(1));
                commands
                    .send(Some(MeasurementControl::Begin {
                        number: 1,
                        requested: DevelopmentLoad {
                            context_tokens: 100,
                            parallel_requests: 1,
                        },
                    }))
                    .await
                    .expect("begin");
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Began(1, _)
                ));
                real_time::bound(Duration::from_secs(4), async {
                    for _ in 0..3 {
                        clock.advance_to_next_wake().await;
                    }
                    clock.next_wake().await;
                })
                .await
                .expect("three scenario readings");
                clock.advance(Duration::from_micros(100));
                commands
                    .send(Some(MeasurementControl::End {
                        number: 1,
                        observed: RequestLoad {
                            started: 1,
                            succeeded: 1,
                            most_at_once: 1,
                            largest_context_tokens: 100,
                            prompt_tokens: 90,
                            completion_tokens: 10,
                            ..RequestLoad::default()
                        },
                        outcome: MeasurementOutcome::Finished,
                        work: None,
                        active_proof: None,
                    }))
                    .await
                    .expect("end");
                advance_through_end(&commands, &clock).await;
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Ended(1)
                ));
                commands
                    .send(Some(MeasurementControl::Finish))
                    .await
                    .expect("finish");
            };
            let (result, ()) = tokio::join!(facade.measure(request, control), driver);
            assert_eq!(
                (result.outcome, result.cleanup_confirmed, result.scenarios),
                (MeasurementOutcome::Finished, true, 1),
            );
            assert_eq!(
                runtime.mutations(),
                ["create", "start", "stop", "remove", "remove-network"]
            );
            expected.push((
                result.launch_record_id.expect("written launch ID"),
                Build {
                    development_build: build_revision.is_none(),
                    node_revision: build_revision.unwrap_or_default(),
                    catalog_revision: catalog_revision.to_owned(),
                },
            ));
            std::fs::remove_dir_all(fixture_root).expect("fixture cleanup");
        }
        server.abort();

        let lines = read_measurement(directory);
        assert_eq!(lines.len(), 2 * expected.len());
        let mut generations = BTreeSet::new();
        let mut fit_ids = BTreeSet::new();
        let mut scenario_ids = BTreeSet::new();
        let mut expected_skips = BTreeSet::new();
        let (pairs, _) = lines.as_chunks::<2>();
        for ([scenario, launch_line], (record_id, build)) in pairs.iter().zip(expected) {
            assert_eq!(launch_line.record_id, record_id);
            assert_eq!(scenario.key, launch_line.key);
            assert!(
                matches!(&scenario.line, Some(Line::Memory(memory)) if memory.scenario.is_some())
            );
            scenario_ids.insert(scenario.record_id.as_str());
            let key = launch_line.key.as_ref().expect("launch key");
            assert_eq!(key.engine_start, 1);
            assert!(generations.insert(key.lifecycle_generation));
            let Some(Line::Launch(launch)) = &launch_line.line else {
                panic!("expected a controlled launch");
            };
            assert_eq!(launch.build.as_ref(), Some(&build));
            let inputs = launch.inputs.as_ref().expect("launch inputs");
            assert_eq!(
                inputs.model_artifact_binding_id.as_deref(),
                Some("fixture-artifact"),
            );
            if build.node_revision.is_empty() {
                expected_skips
                    .insert((scenario.record_id.as_str(), "record has no build revision"));
            } else if build.catalog_revision.is_empty() {
                expected_skips.insert((
                    scenario.record_id.as_str(),
                    "record has no catalog revision",
                ));
            } else if build.node_revision == revision {
                fit_ids.insert(scenario.record_id.as_str());
            }
        }

        let catalog = development_catalog();
        let selection = fit_request();
        let (comparable, conflicting) = lines.split_last_chunk::<2>().expect("conflicting launch");
        let fit = sizing_fit::fit(&catalog, &selection, comparable)
            .expect("fit independent launches with known provenance");
        assert_eq!(fit.point_count, 2);
        assert_eq!(fit.joint.parameters["base"], 12 * GIB);
        assert_eq!(
            fit.joint
                .points
                .iter()
                .filter(|point| point.fitted)
                .map(|point| {
                    assert_eq!(point.residual, 0);
                    point.record_id.as_str()
                })
                .collect::<BTreeSet<_>>(),
            fit_ids,
        );
        assert_eq!(
            fit.skipped
                .iter()
                .filter(|record| scenario_ids.contains(record.record_id.as_str()))
                .map(|record| (record.record_id.as_str(), record.reason.as_str()))
                .collect::<BTreeSet<_>>(),
            expected_skips,
        );

        let Err(FitError::NoUsableRecords { skipped }) =
            sizing_fit::fit(&catalog, &selection, &lines)
        else {
            panic!("a conflicting build must prevent fitting the candidate launches");
        };
        expected_skips.extend(
            fit_ids
                .into_iter()
                .chain([conflicting[0].record_id.as_str()])
                .map(|record_id| (record_id, "recorded build revisions differ")),
        );
        assert_eq!(
            skipped
                .iter()
                .filter(|record| scenario_ids.contains(record.record_id.as_str()))
                .map(|record| (record.record_id.as_str(), record.reason.as_str()))
                .collect::<BTreeSet<_>>(),
            expected_skips,
        );
    }

    #[tokio::test]
    async fn planned_scenarios_drain_wrong_answers_without_legacy_success() {
        use crate::telemetry::workload;
        use dotcore_proto::dotcore::telemetry::record::v1::{CheckOutcome, WorkloadStop};

        for correct in [true, false] {
            let (port, server) = engine_server(true, 90_112).await;
            let runtime = Arc::new(RecordingDevelopmentRuntime {
                measurement_bytes: Some((Some(3 * GIB), 0)),
                loopback_port: Some(port),
                ..Default::default()
            });
            let (mut facade, request, root, plan) =
                planned_fixture(runtime.clone(), "planned-window").await;
            let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
            facade.sample_clock = Arc::new(clock.clone());
            let identity = plan.identity(&plan.attempts[0].attempt_id).unwrap();
            let attempt = QualificationAttempt::workload_v1(
                &plan,
                &identity.attempt_id,
                &identity.plan_digest,
            )
            .unwrap();
            let directory = root.join("telemetry");
            let ControlFixture {
                control,
                commands,
                mut events,
            } = ControlFixture::new(directory.clone());
            let requested = plan.attempts[0].scenarios[0].requested;
            let expected = if correct {
                MeasurementOutcome::Finished
            } else {
                MeasurementOutcome::Failed
            };
            let driver = async {
                assert!(matches!(
                    clocked_event(&mut events, &clock).await,
                    MeasurementEvent::Ready(_)
                ));
                clock.advance(Duration::from_millis(1));
                commands
                    .send(Some(MeasurementControl::Begin {
                        number: 1,
                        requested,
                    }))
                    .await
                    .unwrap();
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Began(1, _)
                ));
                real_time::bound(Duration::from_secs(4), async {
                    clock.advance_to_next_wake().await;
                    clock.advance_to_next_wake().await;
                    clock.next_wake().await;
                })
                .await
                .expect("two samples before the report");
                clock.advance(Duration::from_millis(1));
                let mut report = workload::parse_report(br#"{"stop":"complete","requests":[{"wave":1,"client":1,"role":"measured","relation":"distinct","group":1,"variant":1,"turns":1,"paddingUnits":200,"terminal":"succeeded","streamComplete":true,"finishReason":"length","checks":{"sequence":"pass"},"promptTokens":2000,"completionTokens":98,"reusedTokens":0,"sendUs":100,"firstContentUs":2200,"lastContentUs":5000,"finishUs":5100}]}"#).unwrap();
                if !correct {
                    report.set_stop(WorkloadStop::CheckFailed);
                    report.requests[0]
                        .checks
                        .as_mut()
                        .unwrap()
                        .set_sequence(CheckOutcome::Fail);
                }
                commands
                    .send(Some(MeasurementControl::EndWorkload {
                        number: 1,
                        observed: RequestLoad {
                            started: 1,
                            succeeded: 1,
                            most_at_once: 1,
                            prompt_tokens: 2000,
                            completion_tokens: 98,
                            largest_context_tokens: 2098,
                            ..Default::default()
                        },
                        report,
                        active_proof: None,
                    }))
                    .await
                    .unwrap();
                advance_through_end(&commands, &clock).await;
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Ended(1)
                ));
                commands
                    .send(Some(MeasurementControl::Finish))
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::join!(
                facade.measure_with_attempt(request, control, Some(attempt)),
                driver
            );
            server.abort();
            assert_eq!(result.reason, "finished");
            assert_eq!(result.outcome, MeasurementOutcome::Finished);
            assert!(result.cleanup_confirmed);
            assert_eq!(
                runtime.mutations(),
                ["create", "start", "stop", "remove", "remove-network"]
            );
            assert_eq!(result.scenario_records[0].outcome, expected);
            let lines = read_measurement(directory);
            assert_eq!(lines.len(), 2);
            let Some(Line::Memory(memory)) = &lines[0].line else {
                panic!("scenario first")
            };
            let Some(Line::Launch(launch)) = &lines[1].line else {
                panic!("launch last")
            };
            let controlled = launch
                .development
                .as_ref()
                .unwrap()
                .controlled
                .as_ref()
                .unwrap();
            let run = controlled.workload.as_ref().unwrap();
            let scenario = memory.scenario.as_ref().unwrap();
            let window = scenario.workload.as_ref().unwrap();
            assert_eq!(run.identity.as_ref(), Some(&identity));
            assert_eq!(window.identity, run.identity);
            assert_eq!(run.preflight, result.preflight);
            assert_eq!(run.outcome(), MeasurementOutcome::Finished);
            assert_eq!(window.closure(), MeasurementOutcome::Finished);
            assert_eq!(window.result(), expected);
            assert_eq!(controlled.outcome(), MeasurementOutcome::Unspecified);
            assert_eq!(
                controlled.session_outcome(),
                MeasurementOutcome::Unspecified
            );
            assert_eq!(scenario.outcome(), MeasurementOutcome::Unspecified);
            assert_eq!(scenario.observed.unwrap().succeeded, 1);
            assert!(
                memory
                    .peak
                    .as_ref()
                    .unwrap()
                    .coverage
                    .as_ref()
                    .unwrap()
                    .complete
            );
            assert_eq!(result.launch_record_id.as_ref(), Some(&lines[1].record_id));
            assert_eq!(result.scenario_records[0].record_id, lines[0].record_id);
            assert_eq!(result.launch_key, lines[0].key);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn planned_windows_without_an_accepted_report_remain_unknown() {
        for reason in ["input_closed", "invalid_end", "cancelled", "output_closed"] {
            let (port, server) = engine_server(true, 90_112).await;
            let runtime = Arc::new(RecordingDevelopmentRuntime {
                measurement_bytes: Some((Some(3 * GIB), 0)),
                loopback_port: Some(port),
                ..Default::default()
            });
            let (mut facade, request, root, plan) =
                planned_fixture(runtime.clone(), "planned-incomplete").await;
            let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
            facade.sample_clock = Arc::new(clock.clone());
            let identity = plan.identity(&plan.attempts[0].attempt_id).unwrap();
            let attempt = QualificationAttempt::workload_v1(
                &plan,
                &identity.attempt_id,
                &identity.plan_digest,
            )
            .unwrap();
            let directory = root.join("telemetry");
            let ControlFixture {
                control,
                commands,
                mut events,
            } = ControlFixture::new(directory.clone());
            let cancellation = control.cancellation.clone();
            let requested = plan.attempts[0].scenarios[0].requested;
            let mut commands = Some(commands);
            let driver = async {
                assert!(matches!(
                    clocked_event(&mut events, &clock).await,
                    MeasurementEvent::Ready(_)
                ));
                commands
                    .as_ref()
                    .unwrap()
                    .send(Some(MeasurementControl::Begin {
                        number: 1,
                        requested,
                    }))
                    .await
                    .unwrap();
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Began(1, _)
                ));
                match reason {
                    "input_closed" => drop(commands.take()),
                    "output_closed" => events.close(),
                    "cancelled" => cancellation.cancel(),
                    "invalid_end" => commands
                        .as_ref()
                        .unwrap()
                        .send(Some(MeasurementControl::EndWorkload {
                            number: 1,
                            observed: RequestLoad::default(),
                            report: Default::default(),
                            active_proof: None,
                        }))
                        .await
                        .unwrap(),
                    _ => unreachable!(),
                }
            };
            let (result, ()) = tokio::join!(
                facade.measure_with_attempt(request, control, Some(attempt)),
                driver
            );
            server.abort();
            assert_eq!(result.reason, reason);
            assert!(result.cleanup_confirmed);
            assert_eq!(
                runtime.mutations(),
                ["create", "start", "stop", "remove", "remove-network"]
            );
            let lines = read_measurement(directory);
            let Some(Line::Memory(memory)) = &lines[0].line else {
                panic!("expected scenario")
            };
            let window = memory.scenario.as_ref().unwrap().workload.as_ref().unwrap();
            assert_eq!(window.identity.as_ref(), Some(&identity));
            assert_eq!(window.closure(), result.outcome);
            assert_eq!(window.result(), MeasurementOutcome::Unknown);
            assert!(window.report.is_none());
            assert!(
                !memory
                    .peak
                    .as_ref()
                    .unwrap()
                    .coverage
                    .as_ref()
                    .unwrap()
                    .complete
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }
    #[tokio::test]
    async fn planned_preflight_withholds_creation_after_preparation() {
        use crate::telemetry::workload::Bytes;
        for reason in [
            "reserve",
            "pressure",
            "reading_missing",
            "reading_stale",
            "settings_mismatch",
            "provenance_mismatch",
            "cancelled",
            "deadline",
        ] {
            let runtime = Arc::new(RecordingDevelopmentRuntime::default());
            let (mut facade, request, root, mut plan) =
                planned_fixture(runtime.clone(), "planned-withhold").await;
            let row = &mut plan.attempts[0];
            let ControlFixture {
                mut control,
                commands: _commands,
                events: _events,
            } = ControlFixture::new(root.join("telemetry"));
            match reason {
                "reserve" => {
                    row.limits.min_device_free_bytes = Some(Bytes(29_000 * MIB));
                    facade.hardware = Arc::new(PreparingHardware::default());
                }
                "pressure" => {
                    row.limits.require_normal_pressure = Some(true);
                    facade.host_memory = || dotcore_node_hardware::HostMemoryObservation {
                        strict_free_bytes: Some(100),
                        pressure: Some(dotcore_node_hardware::MemoryPressure::Warning),
                    };
                }
                "reading_missing" => facade.hardware = Arc::new(FixedHardware::default()),
                "reading_stale" => {
                    let mut hardware = controlled_hardware();
                    Arc::get_mut(&mut hardware).unwrap().snapshot.observed_at = Some(
                        dotcore_proto::timestamp::timestamp_from(SystemTime::UNIX_EPOCH),
                    );
                    facade.hardware = hardware;
                }
                "settings_mismatch" => row.expected.inputs.engine_artifact_id = "wrong".into(),
                "provenance_mismatch" => facade.build_revision = None,
                "cancelled" => {
                    facade.hardware = Arc::new(PreparingHardware {
                        cancel: Some(control.cancellation.clone()),
                        ..Default::default()
                    })
                }
                "deadline" => control.deadline = Instant::now(),
                _ => unreachable!(),
            }
            let attempt = QualificationAttempt::workload_v1(
                &plan,
                &plan.attempts[0].attempt_id,
                &plan.digest().unwrap(),
            )
            .unwrap();
            let result = facade
                .measure_with_attempt(request, control, Some(attempt))
                .await;
            assert_eq!(result.reason, reason);
            if reason == "reserve" {
                assert_eq!(
                    result.preflight.unwrap().device_free_bytes,
                    Some(28_000 * MIB)
                );
            }
            assert!(result.cleanup_confirmed);
            assert!(result.launch_key.is_none());
            assert!(runtime.launches().is_empty());
            assert!(!runtime.mutations().contains(&"create"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    /// The initial inventory has enough free memory. Preparation consumes part of the reserve
    /// or cancellation arrives while the final check is collecting a fresh snapshot.
    #[derive(Default)]
    struct PreparingHardware {
        initial: std::sync::atomic::AtomicBool,
        cancel: Option<CancellationToken>,
    }

    impl HardwareSnapshotSource for PreparingHardware {
        fn collect_snapshot(&self) -> HardwareSnapshot {
            let mut snapshot = machine_snapshot();
            snapshot.observed_at = Some(dotcore_proto::timestamp::timestamp_from(
                real_time::wall_now(),
            ));
            if self.initial.swap(true, Ordering::SeqCst) {
                let Some(accelerator_observation::Result::Facts(set)) =
                    &mut snapshot.accelerators[0].result
                else {
                    unreachable!()
                };
                set.facts[0].used_memory_bytes = Some(4_000 * MIB);
                if let Some(cancel) = &self.cancel {
                    cancel.cancel();
                }
            }
            snapshot
        }

        fn sample(&self) -> dotcore_domain::hardware_observation::HardwareSample {
            Default::default()
        }

        fn sample_memory(&self) -> MemorySample {
            FixedHardware::default().sample_memory()
        }
    }

    async fn planned_fixture(
        runtime: Arc<RecordingDevelopmentRuntime>,
        case: &str,
    ) -> (
        DirectWorkloadFacade,
        DirectWorkloadLaunchRequest,
        PathBuf,
        crate::telemetry::workload::Plan,
    ) {
        *runtime.cache_state.lock().unwrap() = Some(EngineCacheState::Cold);
        let (mut facade, mut request, root, _) = direct_fixture(runtime, case, true);
        facade.namespace = DevelopmentRuntimeNamespace::derive(case).unwrap();
        facade.build_revision = Some("fixture".into());
        facade.catalog = facade.catalog.with_revision(Some("fixture".into()));
        let mut hardware = controlled_hardware();
        Arc::get_mut(&mut hardware).unwrap().snapshot.observed_at = Some(
            dotcore_proto::timestamp::timestamp_from(real_time::wall_now()),
        );
        facade.hardware = hardware;
        request.configuration.custom_argument_tokens.clear();
        let (target, inventory) = facade
            .observe_direct_target_capabilities(&request.execution_target)
            .await
            .unwrap();
        let snapshot = resolve_local_launch(
            &facade.catalog,
            &request.model_id,
            &request.profile_id,
            &request.configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|r| r.generate_missing_secrets(facade.secret_generator.as_ref()))
        .and_then(|r| r.into_snapshot())
        .unwrap();
        let mut inputs = ResolvedModelLaunch::from_local_snapshot(&snapshot)
            .unwrap()
            .launch_inputs();
        inputs.launch_argument_tokens.clear();
        inputs.engine_version.clear();
        inputs.estimate = None;
        inputs.set_engine_cache(EngineCacheState::Cold);
        let plan = serde_json::json!({
            "suite":"workload-v1","campaignId":"1".repeat(32),"assessmentRevision":"fixture",
            "nodeRevision":"fixture","catalogRevision":"fixture","generatorDigest":"a".repeat(64),"nodeVersion":"v24",
            "attempts":[{"attemptId":"2".repeat(32),"host":1,"purpose":"pilot","path":"direct","durationMs":120000,"intervalMs":25,
            "expected":{"platform":"linux/amd64","runtime":"docker","inputs":inputs,
                "memoryMethod":{"host":"HOST_MEMORY_METHOD_CGROUP_CHARGED_LESS_PAGE_CACHE","gpuScope":"ATTRIBUTED_SCOPE_ACCELERATOR","gpuSource":"GPU_MEMORY_SOURCE_PROCESS_OBSERVATIONS"}},
            "limits":{"maxAgeMs":10000,"minHostAvailableBytes":"10","minDeviceFreeBytes":"10","minDiskFreeBytes":"1"},
            "scenarios":[serde_json::from_str::<serde_json::Value>(r#"{"number":1,"requested":{"contextTokens":"2048","parallelRequests":1},"fixture":"counting","stream":true,"thinking":"default","temperature":0,"maxTokens":98,"countTo":33,"finishReasons":["length"],"checks":["sequence"],"requestMs":10000,"waveMs":12000,"waves":[{"number":1,"role":"measured","clients":1,"relation":"distinct","group":1,"variant":1,"turns":1,"paddingUnits":200,"promptRange":[1950,2050],"completionRange":[98,98]}]}"#).unwrap()],
            "selectedScenario":1,"requiredClaims":["behavior"],"dependsOn":[]}]
        });
        let plan =
            crate::telemetry::workload::Plan::parse(&serde_json::to_vec(&plan).unwrap()).unwrap();
        (facade, request, root, plan)
    }

    #[tokio::test]
    async fn controlled_scenarios_round_trip_into_fit_and_check() {
        let readiness = Arc::new(Notify::new());
        let (port, mut server) = gated_engine_server(true, 90_112, Some(readiness.clone())).await;
        let runtime = Arc::new(RecordingDevelopmentRuntime {
            measurement_bytes: Some((Some(3 * GIB), 0)),
            first_measurement_host_bytes: Some(20 * GIB),
            startup_log: Some(
                "srv load_model: loading model 'model.gguf'\nload_tensors: offloaded 49/49 layers to GPU",
            ),
            loopback_port: Some(port),
            ..RecordingDevelopmentRuntime::with_create_gate()
        });
        let create = runtime.create_gate();
        let (mut facade, mut request, root, handle) =
            direct_fixture(runtime.clone(), "controlled-scenarios", true);
        facade.namespace =
            DevelopmentRuntimeNamespace::derive("controlled-scenarios").expect("scope");
        let hardware = controlled_hardware();
        let attributed = {
            let mut samples = hardware.samples.lock().expect("hardware samples");
            let attributed = samples[0].clone();
            samples[0].accelerators[0].memory_used_bytes = Some(23 * GIB);
            samples[0].accelerator_processes =
                AcceleratorProcessObservation::Unavailable(Default::default());
            attributed
        };
        facade.hardware = hardware.clone();
        let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
        facade.sample_clock = Arc::new(clock.clone());
        let origin = clock.now();
        request.configuration.memory_mode = Some(MemoryMode::FullGpu.to_proto());
        request.configuration.custom_argument_tokens.clear();
        request.configuration.option_overrides = vec![ModelOptionValues {
            option_id: "vision".to_owned(),
            values: vec![ModelOptionParameterValue {
                parameter_id: "enabled".to_owned(),
                value: Some(ModelOptionValue::Boolean(false)),
            }],
        }];
        let directory = root.join("telemetry");
        let ControlFixture {
            control,
            commands,
            mut events,
        } = ControlFixture::new(directory.clone());
        let driver = async {
            real_time::bound(Duration::from_secs(4), async {
                create.entered.notified().await;
                // Keep both initial slots fully before the identity wake.
                facade.readers.startup_published.notified().await;
                assert_eq!(
                    clock.advance_to_next_wake().await - origin,
                    Duration::from_millis(25)
                );
                facade.readers.startup_published.notified().await;
                clock.advance_to_next_wake().await;
                hardware.samples.lock().unwrap()[0].accelerators[0].memory_used_bytes =
                    Some(19 * GIB);
                create.release.notify_one();
                wait_for_process_sample(&facade, &runtime, &clock).await;
                hardware.samples.lock().expect("hardware samples")[0] = attributed;
                clock.advance_to_next_wake().await;
                facade.readers.startup_published.notified().await;
                clock.advance(Duration::from_millis(1));
                readiness.notify_one();
            })
            .await
            .expect("startup sample after initial attribution gap");
            let ready = real_time::bound(Duration::from_secs(4), async {
                loop {
                    tokio::select! {
                        biased;
                        event = event(&mut events) => break event,
                        _ = clock.advance_to_next_wake() => {}
                    }
                }
            })
            .await
            .expect("measured workload readiness");
            match ready {
                MeasurementEvent::Ready(endpoints) => assert_eq!(endpoints[0].host_port, port),
                _ => panic!("ready before scenarios"),
            }
            let mut expected = Vec::new();
            for (number, gpu_gib) in [(1, 12), (2, 13), (3, 14)] {
                hardware.samples.lock().expect("hardware samples")[0] = memory_sample(
                    32 * GIB,
                    Some(19 * GIB),
                    &[(42, 1, gpu_gib * GIB), (77, 3, 4 * GIB)],
                );
                clock.advance(Duration::from_millis(1));
                let start = (clock.now() - origin).as_micros().div_ceil(1000) as u64;
                let requested = DevelopmentLoad {
                    context_tokens: u64::from(number) * 100,
                    parallel_requests: 1,
                };
                commands
                    .send(Some(MeasurementControl::Begin { number, requested }))
                    .await
                    .expect("begin");
                assert!(
                    matches!(event(&mut events).await, MeasurementEvent::Began(value, offset) if value == number && offset == start)
                );
                let (first, last) = real_time::bound(Duration::from_secs(4), async {
                    let first = clock.advance_to_next_wake().await;
                    clock.advance_to_next_wake().await;
                    let last = clock.advance_to_next_wake().await;
                    clock.next_wake().await;
                    (
                        (first - origin).as_millis() as u64,
                        (last - origin).as_millis() as u64,
                    )
                })
                .await
                .expect("three completed memory readings");
                // End after the last sample, but within the same recorded millisecond.
                clock.advance(Duration::from_micros(100));
                let observed = if number == 3 {
                    RequestLoad::default()
                } else {
                    RequestLoad {
                        started: number,
                        succeeded: number,
                        most_at_once: 1,
                        largest_context_tokens: u64::from(number) * 120,
                        prompt_tokens: u64::from(number).pow(2) * 112,
                        completion_tokens: u64::from(number).pow(2) * 8,
                        drafts: (number == 1).then(DraftCounts::default),
                        ..RequestLoad::default()
                    }
                };
                let work = (number == 1).then_some(ScenarioWork {
                    uncached_prompt_tokens: Some(0),
                    processed_images: Some(0),
                    visual_tokens: None,
                    work_source: EngineFactSource::EngineResponseUsage.into(),
                    timing_source: TimingSource::DirectCaller.into(),
                    prefill_ms: None,
                    decode_ms: Some(45),
                });
                commands
                    .send(Some(MeasurementControl::End {
                        number,
                        observed,
                        outcome: MeasurementOutcome::Finished,
                        work,
                        active_proof: None,
                    }))
                    .await
                    .expect("end");
                advance_through_end(&commands, &clock).await;
                assert!(
                    matches!(event(&mut events).await, MeasurementEvent::Ended(value) if value == number)
                );
                expected.push((
                    requested,
                    observed,
                    gpu_gib,
                    SamplingCoverage {
                        start_since_launch_ms: start,
                        end_since_launch_ms: last + 25,
                        first_sample_since_launch_ms: Some(first),
                        last_sample_since_launch_ms: Some(last),
                        longest_gap_ms: Some(25),
                        complete: true,
                        ..SamplingCoverage::default()
                    },
                ));
            }
            // Startup context must be captured before the endpoint disappears after load.
            server.abort();
            assert!(
                (&mut server)
                    .await
                    .expect_err("server aborted")
                    .is_cancelled()
            );
            commands
                .send(Some(MeasurementControl::Finish))
                .await
                .expect("finish");
            expected
        };
        let (result, expected) = tokio::join!(facade.measure(request, control), driver);
        assert_eq!(
            (
                result.outcome,
                result.reason,
                result.scenarios,
                result.cleanup_confirmed
            ),
            (MeasurementOutcome::Finished, "finished", 3, true)
        );
        assert_eq!(
            runtime.mutations(),
            ["create", "start", "stop", "remove", "remove-network"]
        );
        assert_eq!(
            facade.inspect_handle(&handle).await.expect("inspect").state,
            DevelopmentInspectionState::Removed
        );

        let lines = read_measurement(directory);
        let [first, second, idle, launch] = lines.as_slice() else {
            panic!("expected three scenarios and their launch");
        };
        assert_eq!(
            result.launch_record_id.as_deref(),
            Some(launch.record_id.as_str())
        );
        assert_eq!(result.launch_key, launch.key);
        assert_eq!(result.scenario_records.len(), 3);
        for (index, (receipt, line)) in result
            .scenario_records
            .iter()
            .zip([first, second, idle])
            .enumerate()
        {
            assert_eq!(receipt.number as usize, index + 1);
            assert_eq!(receipt.record_id, line.record_id);
            assert_eq!(receipt.outcome, MeasurementOutcome::Finished);
            assert_eq!(line.key, launch.key);
        }
        let Some(Line::Launch(facts)) = &launch.line else {
            panic!("launch completion must follow both scenario records");
        };
        let startup = facts.startup.as_ref().expect("startup");
        assert_eq!(startup.outcome(), StartupOutcome::Ready);
        assert_eq!(
            startup
                .ready
                .as_ref()
                .and_then(|reading| reading.total_bytes),
            Some(15 * GIB)
        );
        assert_eq!(
            startup
                .started_context
                .as_ref()
                .and_then(|context| context.total_context_tokens),
            Some(90_112)
        );
        let startup_coverage = startup
            .start_peak
            .as_ref()
            .unwrap()
            .coverage
            .as_ref()
            .unwrap();
        assert_eq!(
            (
                startup_coverage.start_since_launch_ms,
                startup_coverage.end_since_launch_ms
            ),
            (0, startup.duration_ms)
        );
        let evidence = startup.evidence.as_ref().expect("startup evidence");
        let created = evidence.created_since_launch_ms.unwrap();
        assert!(created >= 25);
        let stopped = evidence.non_execution.unwrap();
        assert_eq!(stopped.start_since_launch_ms, Some(0));
        assert!(stopped.end_since_launch_ms.unwrap() >= created);
        assert!(stopped.end_since_launch_ms.unwrap() <= startup.duration_ms);
        let [device] = evidence.bounds.as_slice() else {
            panic!("dedicated device only")
        };
        assert_eq!(device.method(), StartupBoundMethod::SampledDeviceUsed);
        assert_eq!(device.upper_bytes, Some(23 * GIB));
        assert_eq!(device.span.unwrap().start_since_launch_ms, Some(0));
        let ready = startup.ready_acquisition.expect("Ready acquisition");
        assert!(ready.start_since_launch_ms.unwrap() >= startup.duration_ms);
        assert!(ready.start_since_launch_ms <= ready.end_since_launch_ms);
        assert_eq!(
            startup.ready_memory_method.unwrap().gpu_source(),
            GpuMemorySource::ProcessObservations
        );
        let startup_peak = startup.start_peak.as_ref().unwrap();
        let quality = startup_peak.read_quality.as_ref().unwrap();
        let [gpu, host, total] = quality.pools.as_slice() else {
            panic!("dedicated pools")
        };
        assert_eq!(gpu.quantity(), MemoryQuantity::Gpu);
        assert_eq!(host.quantity(), MemoryQuantity::Host);
        assert!(host.usable_reads > gpu.usable_reads);
        assert_eq!(total.usable_reads, Some(startup_peak.reading_count));
        assert!(total.gaps().any(|gap| gap == ReadGapReason::PreCreate));
        assert_eq!(quality.max_synchronized_skew_ms, Some(0));
        let highest = startup_peak.highest.as_ref().unwrap();
        assert_eq!(highest.host_bytes, Some(20 * GIB));
        assert_eq!(highest.gpus[0].bytes, 12 * GIB);
        assert_eq!(highest.total_bytes, Some(15 * GIB));
        assert!(!startup_coverage.complete);
        assert!(startup_coverage.missing_samples >= 3);
        assert!(startup_coverage.first_sample_since_launch_ms.unwrap() >= 50);
        assert!(startup_coverage.longest_gap_ms >= startup_coverage.first_sample_since_launch_ms);
        let run = facts
            .development
            .as_ref()
            .unwrap()
            .controlled
            .as_ref()
            .unwrap();
        assert_eq!(run.outcome(), MeasurementOutcome::Finished);
        assert_eq!(
            run.end_since_launch_ms,
            Some(expected[2].3.end_since_launch_ms)
        );
        for (index, (line, (requested, observed, gpu_gib, coverage))) in
            [first, second, idle].into_iter().zip(expected).enumerate()
        {
            assert_eq!(line.key, launch.key);
            let Some(Line::Memory(memory)) = &line.line else {
                panic!("expected numbered scenario evidence");
            };
            let scenario = memory.scenario.as_ref().expect("scenario");
            assert_eq!(scenario.number as usize, index + 1);
            assert_eq!(scenario.outcome(), MeasurementOutcome::Finished);
            assert_eq!(scenario.requested.as_ref(), Some(&requested));
            assert_eq!(scenario.observed.as_ref(), Some(&observed));
            assert_eq!(scenario.active, None);
            assert_eq!(scenario.strata_kv_placement, None);
            assert_eq!(scenario.basalt_conversation_cache_high_water_bytes, None);
            if index == 0 {
                let work = scenario.work.as_ref().expect("observed work");
                assert_eq!(work.uncached_prompt_tokens, Some(0));
                assert_eq!(work.processed_images, Some(0));
                assert_eq!(work.visual_tokens, None);
                assert_eq!(work.work_source(), EngineFactSource::EngineResponseUsage);
                assert_eq!(work.timing_source(), TimingSource::DirectCaller);
                assert_eq!(work.prefill_ms, None);
                assert_eq!(work.decode_ms, Some(45));
            } else {
                assert_eq!(scenario.work, None);
            }
            assert_eq!(
                scenario.end_received_since_launch_ms,
                coverage.last_sample_since_launch_ms.map(|last| last + 1)
            );
            let peak = memory.peak.as_ref().expect("peak");
            assert_eq!((peak.interval_ms, peak.reading_count), (25, 3));
            assert_eq!(peak.coverage.as_ref(), Some(&coverage));
            assert_eq!(
                peak.highest
                    .as_ref()
                    .and_then(|reading| reading.total_bytes),
                Some((gpu_gib + 3) * GIB)
            );
        }

        let selection = fit_request();
        let Err(FitError::NoUsableRecords { skipped }) =
            sizing_fit::fit(&facade.catalog, &selection, &lines)
        else {
            panic!("multiple loaded windows must not choose a fit point");
        };
        let ambiguous =
            "multiple scenario windows for this launch; no single fit reading is identified";
        let no_load = "scenario: not all started requests succeeded";
        assert_eq!(
            skipped
                .iter()
                .map(|record| (record.record_id.as_str(), record.reason.as_str()))
                .collect::<BTreeSet<_>>(),
            [
                (first.record_id.as_str(), ambiguous),
                (second.record_id.as_str(), ambiguous),
                (idle.record_id.as_str(), no_load),
            ]
            .into_iter()
            .collect(),
        );
        let checked = sizing_fit::check(&facade.catalog, &selection, &lines)
            .expect("check recorded scenarios");
        assert_eq!(checked.skipped.len(), 1);
        assert_eq!(checked.skipped[0].record_id, idle.record_id);
        assert_eq!(checked.skipped[0].reason, no_load);
        assert!(checked.start_peaks.is_empty());
        let [diagnostic] = checked.incomplete_start_peaks.as_slice() else {
            panic!(
                "expected one incomplete start: {:?}",
                checked.incomplete_start_peaks
            );
        };
        assert_eq!(diagnostic.record_id, launch.record_id);
        assert_eq!(Some(&diagnostic.sampled_peak), startup.start_peak.as_ref());
        assert_eq!(
            diagnostic
                .sampled_peak
                .highest
                .as_ref()
                .unwrap()
                .total_bytes,
            Some(15 * GIB),
        );
        assert_eq!(
            checked
                .points
                .iter()
                .filter_map(|point| Some((
                    point.scenario.as_ref()?.number,
                    point.observed,
                    point.headroom
                )))
                .collect::<Vec<_>>(),
            [(1, 12 * GIB, (2 * GIB) as i64), (2, 13 * GIB, GIB as i64)]
        );
        assert_eq!(checked.failure(), None);

        let partial = root.join("partial");
        let partial_records = partial.join("records");
        std::fs::create_dir_all(&partial_records).expect("partial records directory");
        let path = result.record_path.expect("published record file");
        let bytes = std::fs::read(&path).expect("published records");
        let prefix = bytes.split_inclusive(|&byte| byte == b'\n').next().unwrap();
        std::fs::write(partial_records.join(path.file_name().unwrap()), prefix)
            .expect("partial append");
        let partial_lines = read_measurement(partial);
        assert_eq!(partial_lines, std::slice::from_ref(first));
        for error in [
            sizing_fit::fit(&facade.catalog, &selection, &partial_lines).unwrap_err(),
            sizing_fit::check(&facade.catalog, &selection, &partial_lines).unwrap_err(),
        ] {
            let FitError::NoUsableRecords { skipped } = error else {
                panic!("{error}")
            };
            assert_eq!(skipped.len(), 1);
            assert_eq!(skipped[0].record_id, first.record_id);
            assert_eq!(
                skipped[0].reason,
                "scenario has no matching controlled launch"
            );
        }
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn controlled_unified_startup_keeps_independent_host_and_total_bounds() {
        assert_controlled_unified_startup_bounds(true).await;
    }

    #[tokio::test]
    async fn controlled_unified_host_only_startup_keeps_its_observed_bound() {
        assert_controlled_unified_startup_bounds(false).await;
    }

    async fn assert_controlled_unified_startup_bounds(has_synchronized_sample: bool) {
        let case = if has_synchronized_sample {
            "unified-startup-partial"
        } else {
            "unified-startup-host-only"
        };
        let readiness = Arc::new(Notify::new());
        let (port, server) = gated_engine_server(true, 90_112, Some(readiness.clone())).await;
        let runtime = Arc::new(RecordingDevelopmentRuntime {
            measurement_bytes: Some((Some(3 * GIB), 0)),
            first_measurement_host_bytes: Some(20 * GIB),
            loopback_port: Some(port),
            ..RecordingDevelopmentRuntime::default()
        });
        let (mut facade, mut request, root, _) = direct_fixture(runtime.clone(), case, true);
        facade.namespace = DevelopmentRuntimeNamespace::derive(case).expect("scope");
        request.configuration.custom_argument_tokens.clear();
        let mut snapshot = machine_snapshot();
        let Some(accelerator_observation::Result::Facts(gpus)) =
            &mut snapshot.accelerators[0].result
        else {
            panic!("expected GPU facts");
        };
        gpus.facts[0].memory_architecture = AcceleratorMemoryArchitecture::Unified.into();
        gpus.facts[0].total_memory_bytes = None;
        let mut host_only = memory_sample(32 * GIB, None, &[]);
        host_only.accelerator_processes =
            AcceleratorProcessObservation::Unavailable(Default::default());
        let hardware = Arc::new(FixedHardware {
            snapshot,
            samples: Mutex::new([host_only].into()),
        });
        facade.hardware = hardware.clone();
        let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
        facade.sample_clock = Arc::new(clock.clone());
        let directory = root.join("telemetry");
        let ControlFixture {
            control,
            commands,
            mut events,
        } = ControlFixture::new(directory.clone());
        let driver = async {
            real_time::bound(Duration::from_secs(4), async {
                wait_for_process_sample(&facade, &runtime, &clock).await;
                if has_synchronized_sample {
                    hardware.samples.lock().unwrap()[0] =
                        memory_sample(32 * GIB, None, &[(42, 1, 12 * GIB), (77, 3, 4 * GIB)]);
                    clock.advance_to_next_wake().await;
                    facade.readers.startup_published.notified().await;
                }
                clock.advance(Duration::from_millis(1));
                readiness.notify_one();
                loop {
                    tokio::select! {
                        biased;
                        event = event(&mut events) => {
                            assert!(matches!(event, MeasurementEvent::Ready(_)));
                            break;
                        }
                        _ = clock.advance_to_next_wake() => {}
                    }
                }
                clock.advance(Duration::from_millis(1));
                commands
                    .send(Some(MeasurementControl::Finish))
                    .await
                    .expect("finish");
            })
            .await
            .expect("sample startup and finish the measurement");
        };
        let (result, ()) = tokio::join!(facade.measure(request, control), driver);
        server.abort();
        assert_eq!(
            (result.outcome, result.reason, result.cleanup_confirmed),
            (MeasurementOutcome::Finished, "finished", true)
        );

        let lines = read_measurement(directory);
        let [launch] = lines.as_slice() else {
            panic!("expected only a launch record");
        };
        let Some(Line::Launch(record)) = &launch.line else {
            panic!("expected a controlled launch");
        };
        let startup = record.startup.as_ref().expect("startup");
        let [growth] = startup.evidence.as_ref().unwrap().bounds.as_slice() else {
            panic!("independent host growth without an enclosing counter")
        };
        assert_eq!(growth.method(), StartupBoundMethod::SampledHostUsedIncrease);
        assert_eq!(
            growth.samples.unwrap().overlap_reads,
            Some(startup.start_peak.as_ref().unwrap().reading_count)
        );
        if !has_synchronized_sample {
            let ready = startup.ready.as_ref().expect("host-only Ready reading");
            assert_eq!((ready.host_bytes, ready.total_bytes), (Some(3 * GIB), None));
            assert!(ready.gpus.is_empty());
            assert!(
                startup
                    .ready_acquisition
                    .unwrap()
                    .start_since_launch_ms
                    .unwrap()
                    >= startup.duration_ms
            );
        }
        let peak = startup.start_peak.as_ref().expect("peak");
        let pools = &peak.read_quality.as_ref().unwrap().pools;
        assert_eq!(pools.len(), 4);
        assert_eq!(pools[3].quantity(), MemoryQuantity::HostUsedIncrease);
        assert_eq!(pools[3].usable_reads, Some(0));
        let highest = peak.highest.as_ref().unwrap();
        assert_eq!(highest.host_bytes, Some(20 * GIB));
        assert_eq!(
            highest.gpus.iter().map(|gpu| gpu.bytes).collect::<Vec<_>>(),
            has_synchronized_sample
                .then_some(12 * GIB)
                .into_iter()
                .collect::<Vec<_>>()
        );
        assert_eq!(
            highest.total_bytes,
            has_synchronized_sample.then_some(15 * GIB)
        );
        let coverage = peak.coverage.as_ref().unwrap();
        assert!(!coverage.complete);
        assert!(coverage.missing_samples > 0);
        assert_eq!(
            coverage.first_sample_since_launch_ms.is_some(),
            has_synchronized_sample
        );
        assert_eq!(peak.reading_count > 0, has_synchronized_sample);

        let selection = fit_request();
        let checked = sizing_fit::check(&facade.catalog, &selection, &lines)
            .expect("check partial startup observations");
        assert_eq!(
            checked.incomplete_start_peaks.len(),
            1,
            "{case}: {:?}",
            checked.skipped
        );
        let diagnostic = &checked.incomplete_start_peaks[0];
        assert_eq!(diagnostic.record_id, launch.record_id);
        assert_eq!(&diagnostic.sampled_peak, peak);
        assert_eq!(diagnostic.above_unified_estimate_by_bytes, Some(4 * GIB));
        assert!(checked.start_peaks.is_empty());
        let expected_ready = has_synchronized_sample.then_some(("ready", 15 * GIB, GIB as i64));
        assert_eq!(
            checked
                .points
                .iter()
                .map(|point| (point.kind, point.observed, point.headroom))
                .collect::<Vec<_>>(),
            expected_ready.into_iter().collect::<Vec<_>>()
        );
        assert!(checked.under_predictions.is_empty());
        assert_eq!(
            checked.failure().as_deref(),
            Some("1 incomplete unified startup peak(s) already read above the estimate")
        );
        assert!(matches!(
            sizing_fit::fit(&facade.catalog, &selection, &lines),
            Err(FitError::NoUsableRecords { .. })
        ));
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn startup_devices_keep_their_own_clock_when_process_listing_stalls() {
        let runtime = Arc::new(RecordingDevelopmentRuntime {
            starts_on_create: true,
            measurement_bytes: Some((Some(GIB), 12 * GIB)),
            ..Default::default()
        });
        let (mut facade, request, root, path) =
            direct_fixture(runtime.clone(), "startup-device-clock", true);
        facade.hardware = controlled_hardware();
        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("fixture launch");
        let mut handle = facade.inspect_handle(&path).await.expect("inspect").handle;
        let launch = runtime.launches().pop().expect("launch");
        handle.machine = Some(facade.machine_before_start(&launch).await.1);

        for stall in [
            Stall::Listing,
            Stall::Device,
            Stall::DeviceUntilReady,
            Stall::ListingUntilReady,
            Stall::ShortListing,
        ] {
            let (release, held) = std::sync::mpsc::channel();
            let hardware = Arc::new(GatedDevice {
                stall,
                held: Mutex::new(held),
                entered: Notify::new(),
                devices: AtomicUsize::new(0),
                listings: AtomicUsize::new(0),
            });
            let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
            let readers = Arc::new(sampler::Readers::default());
            let sampler = sampler::Sampler::arm(
                runtime.clone(),
                hardware.clone(),
                &launch,
                &handle,
                25,
                Arc::new(clock.clone()),
                readers.clone(),
            )
            .expect("arm");
            real_time::bound(Duration::from_secs(4), async {
                hardware.entered.notified().await;
                match stall {
                    Stall::Listing => {
                        // The next read cannot queue a listing or reuse the held one.
                        clock.advance(Duration::from_millis(25));
                        assert_eq!(
                            clock.next_wake().await,
                            sampler.epoch() + Duration::from_millis(50)
                        );
                        assert_eq!(hardware.devices.load(Ordering::SeqCst), 2);
                        assert_eq!(hardware.listings.load(Ordering::SeqCst), 1);
                        clock.advance(Duration::from_millis(1));
                        sampler.note_ready();
                        release.send(()).unwrap();
                    }
                    Stall::Device | Stall::ShortListing => {
                        let delay = if matches!(stall, Stall::Device) {
                            55
                        } else {
                            7
                        };
                        clock.advance(Duration::from_millis(delay));
                        release.send(()).unwrap();
                        readers.startup_published.notified().await;
                        clock.advance(Duration::from_millis(1));
                        sampler.note_ready();
                    }
                    Stall::DeviceUntilReady | Stall::ListingUntilReady => {
                        clock.advance(Duration::from_millis(1));
                        sampler.note_ready();
                        release.send(()).unwrap();
                        readers.startup_published.notified().await;
                    }
                }
            })
            .await
            .expect("startup device progress");
            let mut startup = Default::default();
            sampler.finish(&mut startup);
            let peak = startup.start_peak.unwrap();
            let evidence = startup.evidence.unwrap();
            let (at, reads, late, missed) = match stall {
                Stall::Listing => (0, 2, 0, 0),
                Stall::Device => (55, 1, 1, 3),
                Stall::DeviceUntilReady => {
                    assert!(evidence.bounds.is_empty());
                    assert_eq!(peak.coverage.unwrap().missing_samples, 1);
                    continue;
                }
                Stall::ShortListing | Stall::ListingUntilReady => (0, 1, 0, 0),
            };
            let bound = &evidence.bounds[0];
            let samples = bound.samples.unwrap();
            assert_eq!(bound.upper_bytes, Some(19 * GIB));
            assert_eq!(samples.peak_offset_ms, Some(at));
            assert_eq!(samples.usable_reads, Some(reads));
            assert_eq!(samples.late_reads, Some(late));
            assert_eq!(bound.missed_sample_slots, Some(missed));
            let synchronized = matches!(stall, Stall::ShortListing);
            assert_eq!(peak.reading_count, u32::from(synchronized));
            assert_eq!(samples.overlap_reads, Some(u32::from(synchronized)));
            if synchronized {
                assert_eq!(peak.highest_total_offset_ms, 7);
                assert_eq!(peak.read_quality.unwrap().max_synchronized_skew_ms, Some(7));
            }
        }
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn blocked_process_read_does_not_consume_startup_hardware_slots() {
        let (release, held) = std::sync::mpsc::channel();
        let runtime = Arc::new(RecordingDevelopmentRuntime {
            starts_on_create: true,
            measurement_bytes: Some((Some(GIB), 12 * GIB)),
            first_read_gate: Some(Mutex::new(held)),
            ..Default::default()
        });
        let (mut facade, request, root, path) =
            direct_fixture(runtime.clone(), "blocked-startup-process", true);
        facade.hardware = controlled_hardware();
        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("fixture launch");
        let mut handle = facade.inspect_handle(&path).await.expect("inspect").handle;
        let launch = runtime.launches().pop().expect("launch");
        handle.machine = Some(facade.machine_before_start(&launch).await.1);
        let hardware = controlled_hardware();
        *hardware.samples.lock().unwrap() = [15, 19, 17, 16, 22, 23]
            .map(|used| memory_sample(32 * GIB, Some(used * GIB), &[]))
            .into();
        let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
        let sampler = sampler::Sampler::arm(
            runtime.clone(),
            hardware.clone(),
            &launch,
            &handle,
            25,
            Arc::new(clock.clone()),
            facade.readers.clone(),
        )
        .expect("arm");
        runtime.wait_for_measurement_reads(1).await;
        real_time::bound(Duration::from_secs(4), async {
            for slot in 1..=3 {
                assert_eq!(
                    clock.next_wake().await,
                    sampler.epoch() + Duration::from_millis(slot * 25)
                );
                assert_eq!(hardware.samples.lock().unwrap().len(), 6 - slot as usize);
                if slot < 3 {
                    clock.advance(Duration::from_millis(25));
                }
            }
        })
        .await
        .expect("hardware cadence stalled behind process discovery");
        assert_eq!(runtime.measurement_reads.load(Ordering::SeqCst), 1);
        clock.advance(Duration::from_millis(10));
        assert_eq!(sampler.note_ready(), 60);
        release.send(()).unwrap();
        real_time::bound(Duration::from_secs(4), facade.readers.process_idle())
            .await
            .expect("blocked read relinquished its permit");
        clock.advance(Duration::from_millis(15));
        runtime.wait_for_measurement_reads(2).await;
        sampler.sample_ready().await;
        let mut startup = Default::default();
        sampler.finish(&mut startup);
        let peak = startup.start_peak.unwrap();
        assert_eq!(peak.read_quality.unwrap().attempted_reads, Some(3));
        assert_eq!(peak.reading_count, 0);
        let evidence = startup.evidence.unwrap();
        let bound = &evidence.bounds[0];
        assert_eq!(bound.upper_bytes, Some(19 * GIB));
        assert_eq!(bound.missed_sample_slots, Some(0));
        let samples = bound.samples.as_ref().unwrap();
        assert_eq!(samples.usable_reads, Some(3));
        assert_eq!(samples.peak_offset_ms, Some(25));
        assert_eq!(samples.overlap_reads, Some(0));
        assert_eq!(hardware.samples.lock().unwrap().len(), 2);
        assert_eq!(startup.ready.unwrap().total_bytes, Some(13 * GIB));
        std::fs::remove_dir_all(root).expect("cleanup");
    }
    #[tokio::test]
    async fn verified_identity_wakes_the_sampler_without_shifting_the_launch_grid() {
        let (sampler, clock, runtime, facts) =
            docker_sampler("delayed-identity", controlled_hardware()).await;
        let epoch = sampler.epoch();
        let next = real_time::bound(Duration::from_secs(4), clock.next_wake())
            .await
            .expect("pre-create pass finished");
        assert_eq!(next, epoch + Duration::from_millis(25));

        clock.advance(Duration::from_millis(7));
        sampler.note_running(
            &facts.workload_id,
            &facts.runtime_process_id,
            facts.process_id,
            None,
        );
        runtime.wait_for_measurement_reads(1).await;
        let next = real_time::bound(Duration::from_secs(4), clock.next_wake())
            .await
            .expect("identity read finished");
        assert_eq!(next, epoch + Duration::from_millis(25));
        clock.advance(Duration::from_millis(18));
        runtime.wait_for_measurement_reads(2).await;
        let next = real_time::bound(Duration::from_secs(4), clock.advance_to_next_wake())
            .await
            .expect("second pass finished");
        assert_eq!(next, epoch + Duration::from_millis(50));
        runtime.wait_for_measurement_reads(3).await;

        let mut startup = Default::default();
        sampler.finish(&mut startup);
        let peak = startup.start_peak.unwrap();
        let host = peak
            .read_quality
            .as_ref()
            .unwrap()
            .pools
            .iter()
            .find(|pool| pool.quantity() == MemoryQuantity::Host)
            .unwrap();
        assert_eq!(host.usable_reads, Some(2));
        assert_eq!(host.first_usable_offset_ms, Some(7));
        assert_eq!(host.last_usable_offset_ms, Some(25));

        let evidence = startup.evidence.unwrap();
        let [device] = evidence.bounds.as_slice() else {
            panic!("one device bound")
        };
        assert_eq!(device.span.unwrap().start_since_launch_ms, Some(0));
        assert_eq!(device.missed_sample_slots, Some(0));
        let diagnostics = evidence.diagnostics.unwrap();
        let verified = diagnostics
            .stages
            .iter()
            .find(|stage| stage.kind() == StartupStageKind::IdentityVerified)
            .unwrap();
        assert_eq!(verified.span.unwrap().start_since_launch_ms, Some(7));
        let hardware = diagnostics
            .sources
            .iter()
            .find(|reader| reader.source() == StartupReadSource::HardwareSnapshot)
            .unwrap();
        assert_eq!(
            (hardware.attempted_reads, hardware.completed_reads),
            (Some(2), Some(2))
        );
    }

    #[tokio::test]
    async fn stalled_hardware_keeps_one_read_in_flight_and_does_not_erase_host_samples() {
        let (release, blocked) = std::sync::mpsc::channel();
        let hardware = Arc::new(StalledHardware {
            entered: Arc::new(Notify::new()),
            calls: AtomicUsize::new(0),
            blocked: Mutex::new(blocked),
        });
        let (sampler, clock, runtime, facts) =
            docker_sampler("stalled-hardware", hardware.clone()).await;
        real_time::bound(Duration::from_secs(4), hardware.entered.notified())
            .await
            .expect("hardware read started before identity");
        sampler.note_running(
            &facts.workload_id,
            &facts.runtime_process_id,
            facts.process_id,
            None,
        );

        real_time::bound(Duration::from_secs(4), async {
            for slot in 1..=4_u32 {
                let due = sampler.epoch() + Duration::from_millis(25 * u64::from(slot));
                while clock.now() < due {
                    assert!(clock.advance_to_next_wake().await <= due);
                }
                runtime.wait_for_measurement_reads(slot as usize).await;
            }
        })
        .await
        .expect("sampling continues while hardware is blocked");
        let mut startup = Default::default();
        sampler.finish(&mut startup);
        release.send(()).expect("release hardware after finish");
        assert_eq!(hardware.calls.load(Ordering::SeqCst), 1);
        let peak = startup.start_peak.unwrap();
        let highest = peak.highest.expect("independent host reading");
        assert_eq!(highest.host_bytes, Some(3 * GIB));
        assert_eq!(highest.total_bytes, None);
        assert!(highest.gpus.is_empty());
        assert_eq!(peak.coverage.unwrap().missing_samples, 4);

        let diagnostics = startup.evidence.unwrap().diagnostics.expect("reader state");
        let source = diagnostics
            .sources
            .iter()
            .find(|source| source.source() == StartupReadSource::HardwareSnapshot)
            .unwrap();
        assert_eq!(source.attempted_reads, Some(1));
        assert_eq!(source.completed_reads, Some(0));
        assert_eq!(source.skipped_slots, Some(3));
        let gaps = diagnostics
            .gaps
            .iter()
            .find(|gap| gap.source() == StartupReadSource::HardwareSnapshot)
            .unwrap();
        assert!(
            gaps.spans
                .iter()
                .any(|gap| gap.reason() == StartupGapReason::ReaderBusy)
        );
    }

    #[tokio::test]
    async fn native_apple_sampler_counts_the_footprint_without_a_separate_host_charge() {
        let runtime = Arc::new(RecordingDevelopmentRuntime {
            starts_on_create: true,
            measurement_bytes: Some((None, 12 * GIB)),
            ..RecordingDevelopmentRuntime::default()
        });
        let (mut facade, request, root, path) =
            direct_fixture(runtime.clone(), "apple-footprint", true);
        facade.hardware = controlled_hardware();
        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("fixture launch");
        let mut handle = facade.inspect_handle(&path).await.expect("inspect").handle;

        // Exercise a native target independently of the runner and the fixture catalog.
        let mut launch = runtime.launches().pop().expect("launch");
        launch.spec.required_platform = ExecutionPlatform::darwin_arm64();
        runtime
            .launches
            .lock()
            .expect("launches")
            .push(launch.clone());
        let (_, machine) = facade.machine_before_start(&launch).await;
        assert_eq!(
            (machine.os.as_str(), machine.architecture.as_str()),
            ("darwin", "arm64")
        );
        handle.machine = Some(machine);
        let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
        *runtime.running.lock().unwrap() = false;
        let mut sampler = sampler::Sampler::arm(
            runtime.clone(),
            facade.hardware.clone(),
            &launch,
            &handle,
            25,
            Arc::new(clock.clone()),
            facade.readers.clone(),
        )
        .expect("arm");
        real_time::bound(Duration::from_secs(4), async {
            clock.next_wake().await;
            clock.advance(Duration::from_millis(8));
            *runtime.running.lock().unwrap() = true;
            let id = runtime.observed(&launch).workload_id;
            dotcore_runtime::WorkloadStartObserver::workload_registered(&mut sampler, &id);
            runtime.wait_for_measurement_reads(1).await;
            assert_eq!(
                clock.advance_to_next_wake().await - sampler.epoch(),
                Duration::from_millis(25)
            );
            runtime.wait_for_measurement_reads(2).await;
            clock.next_wake().await;
            clock.advance(Duration::from_millis(1));
        })
        .await
        .expect("registration and next scheduled footprint");
        let mut startup = Default::default();
        sampler.finish(&mut startup);
        let diagnostics = startup.evidence.unwrap().diagnostics.unwrap();
        let process = diagnostics
            .sources
            .iter()
            .find(|reader| reader.source() == StartupReadSource::RuntimeProcess)
            .unwrap();
        // The initial probe and registration read share a slot, but both consumed time.
        assert_eq!(
            (
                process.attempted_reads,
                process.completed_reads,
                process.skipped_slots
            ),
            (Some(3), Some(3), Some(0))
        );
        let peak = startup.start_peak.unwrap();
        let quality = peak.read_quality.unwrap();
        let [total] = quality.pools.as_slice() else {
            panic!("one footprint")
        };
        assert_eq!(total.quantity(), MemoryQuantity::Total);
        assert_eq!(total.usable_reads, Some(2));
        assert_eq!(total.first_usable_offset_ms, Some(8));
        assert_eq!(total.last_usable_offset_ms, Some(25));
        assert_eq!(
            total.method.unwrap().gpu_source(),
            GpuMemorySource::RuntimeReported
        );
        assert_eq!(quality.max_synchronized_skew_ms, None);
        let reading = peak.highest.expect("footprint");
        assert_eq!(
            (reading.total_bytes, reading.host_bytes),
            (Some(12 * GIB), None)
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }
    #[tokio::test]
    async fn sampling_starts_during_native_create_and_eof_cleans_up_only_the_owner() {
        let (port, server) = engine_server(true, 90_112).await;
        let runtime = Arc::new(RecordingDevelopmentRuntime {
            measurement_bytes: Some((Some(3 * GIB), 12 * GIB)),
            starts_on_create: true,
            reuse_measurement_pid_once: true,
            native_launch_gates: Some(Default::default()),
            loopback_port: Some(port),
            ..RecordingDevelopmentRuntime::with_create_gate()
        });
        let (mut facade, mut request, root, handle) =
            direct_fixture(runtime.clone(), "controlled-eof", true);
        facade.namespace = DevelopmentRuntimeNamespace::derive("controlled-eof").expect("scope");
        facade.hardware = controlled_hardware();
        request.configuration.custom_argument_tokens.clear();
        let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
        facade.sample_clock = Arc::new(clock.clone());
        let gate = runtime.create_gate();
        let ControlFixture {
            control,
            commands,
            mut events,
        } = ControlFixture::new(root.join("records"));
        let driver = async {
            let (prepare, launch) = runtime.native_launch_gates.as_ref().unwrap();
            let origin = clock.now();
            real_time::bound(Duration::from_secs(4), async {
                prepare.entered.notified().await;
                assert_eq!(clock.next_wake().await - origin, Duration::from_millis(25));
                clock.advance(Duration::from_millis(3));
                prepare.release.notify_one();
                launch.entered.notified().await;
                clock.advance(Duration::from_millis(5));
                launch.release.notify_one();
            })
            .await
            .expect("native preparation and execution permission");
            real_time::bound(Duration::from_secs(4), gate.entered.notified())
                .await
                .expect("runtime create entered");
            assert!(handle.is_file());
            assert!(
                ScopeLock::try_acquire(&facade.namespace.runtime_scope)
                    .expect("scope lock status")
                    .is_none()
            );
            assert!(matches!(
                events.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            real_time::bound(Duration::from_secs(4), async {
                // Registration must wake the first read before port settling or the next tick.
                runtime.wait_for_measurement_reads(1).await;
                for slot in 1..=3 {
                    assert_eq!(
                        clock.advance_to_next_wake().await - origin,
                        Duration::from_millis(25 * slot)
                    );
                    runtime.wait_for_measurement_reads(slot as usize + 1).await;
                }
                clock.next_wake().await;
                assert_eq!(runtime.measurement_reads.load(Ordering::SeqCst), 4);
            })
            .await
            .expect("native samples before create returns");
            clock.advance(Duration::from_millis(1));
            gate.release.notify_one();
            real_time::bound(Duration::from_secs(4), gate.returning.notified())
                .await
                .expect("create returned before advancing to readiness");
            assert!(matches!(
                clocked_event(&mut events, &clock).await,
                MeasurementEvent::Ready(_)
            ));
            commands.send(Some(begin(1))).await.expect("begin");
            assert!(matches!(
                event(&mut events).await,
                MeasurementEvent::Began(1, _)
            ));
            drop(commands);
        };
        let (result, ()) = tokio::join!(facade.measure(request, control), driver);
        server.abort();
        assert_eq!(
            (
                result.outcome,
                result.reason,
                result.scenarios,
                result.cleanup_confirmed
            ),
            (MeasurementOutcome::Interrupted, "input_closed", 1, true)
        );
        assert_eq!(
            runtime.mutations(),
            ["create", "stop", "remove", "remove-network"]
        );
        let lines = read_measurement(root.join("records"));
        assert_eq!(lines.len(), 2);
        for line in &lines {
            match line.line.as_ref().expect("record") {
                Line::Launch(launch) => {
                    let startup = launch.startup.as_ref().expect("startup");
                    assert_eq!(startup.evidence.as_ref().unwrap().non_execution, None);
                    let peak = startup.start_peak.as_ref().expect("startup peak");
                    let quality = peak.read_quality.as_ref().unwrap();
                    assert!(
                        quality
                            .pools
                            .iter()
                            .all(|pool| pool.gaps().any(|g| g == ReadGapReason::OwnershipLost))
                    );
                    let diagnostics = startup
                        .evidence
                        .as_ref()
                        .unwrap()
                        .diagnostics
                        .as_ref()
                        .unwrap();
                    for (kind, at) in [
                        (StartupStageKind::CreateSubmitted, 0),
                        (StartupStageKind::ExecutionPermitted, 3),
                        (StartupStageKind::IdentityVerified, 8),
                        (StartupStageKind::CreateReturned, 76),
                    ] {
                        let stage = diagnostics
                            .stages
                            .iter()
                            .find(|s| s.kind() == kind)
                            .unwrap();
                        assert_eq!(stage.count, Some(1), "{kind:?}");
                        assert_eq!(
                            stage.span.unwrap().start_since_launch_ms,
                            Some(at),
                            "{kind:?}"
                        );
                    }
                    let host = quality
                        .pools
                        .iter()
                        .find(|p| p.quantity() == MemoryQuantity::Host)
                        .unwrap();
                    assert_eq!(host.first_usable_offset_ms, Some(8));
                    let gaps = &diagnostics.gaps;
                    let total = gaps
                        .iter()
                        .find(|gap| gap.quantity() == MemoryQuantity::Total)
                        .expect("total gaps");
                    assert_eq!(
                        total
                            .spans
                            .iter()
                            .filter(|gap| gap.reason() == StartupGapReason::OwnershipLost)
                            .map(|gap| gap.slots)
                            .sum::<u32>(),
                        1
                    );
                    assert!(
                        startup
                            .evidence
                            .as_ref()
                            .unwrap()
                            .created_since_launch_ms
                            .unwrap()
                            <= peak
                                .coverage
                                .as_ref()
                                .unwrap()
                                .first_sample_since_launch_ms
                                .unwrap()
                    );
                    assert!(
                        peak.reading_count >= 2,
                        "startup must sample before native create returns"
                    );
                    assert_eq!(
                        peak.highest
                            .as_ref()
                            .and_then(|reading| reading.total_bytes),
                        Some(15 * GIB)
                    );
                }
                Line::Memory(memory) => {
                    let scenario = memory.scenario.as_ref().expect("open scenario recorded");
                    assert_eq!(
                        (
                            scenario.number,
                            scenario.outcome(),
                            scenario.observed.as_ref()
                        ),
                        (1, MeasurementOutcome::Interrupted, None)
                    );
                    assert!(
                        !memory
                            .peak
                            .as_ref()
                            .and_then(|peak| peak.coverage.as_ref())
                            .expect("coverage")
                            .complete
                    );
                }
                _ => panic!("no router records in a controlled launch"),
            }
        }
        let selection = fit_request();
        let Err(FitError::NoUsableRecords { skipped }) =
            sizing_fit::fit(&facade.catalog, &selection, &lines)
        else {
            panic!("interrupted session must not fit");
        };
        let checked = sizing_fit::check(&facade.catalog, &selection, &lines)
            .expect("interrupted session is reported");
        assert_eq!(checked.skipped, skipped);
        assert_eq!(checked.failure().as_deref(), Some("no record was checked"));
        assert_eq!(skipped[0].record_id, lines[0].record_id);
        assert_eq!(
            skipped[0].reason,
            "scenario: controlled launch did not finish: interrupted"
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn controlled_activity_requires_fresh_engine_progress_after_acknowledgement() {
        let depth = u32::try_from(MeasurementControl::MAXIMUM_ACTIVITY_REQUESTS).unwrap();
        for fresh in [true, false] {
            let (port, server) = engine_server(true, 90_112).await;
            let runtime = Arc::new(RecordingDevelopmentRuntime {
                measurement_bytes: Some((Some(3 * GIB), 0)),
                loopback_port: Some(port),
                ..RecordingDevelopmentRuntime::default()
            });
            let (mut facade, mut request, root, _) =
                direct_fixture(runtime, "controlled-activity", true);
            let hardware = controlled_hardware();
            facade.hardware = hardware.clone();
            request.configuration.custom_argument_tokens.clear();
            let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
            let origin = clock.now();
            let elapsed = || (clock.now() - origin).as_millis() as u64;
            facade.sample_clock = Arc::new(clock.clone());
            let directory = root.join("records");
            let ControlFixture {
                control,
                commands,
                mut events,
            } = ControlFixture::new(directory.clone());

            let driver = async {
                assert!(matches!(
                    clocked_event(&mut events, &clock).await,
                    MeasurementEvent::Ready(_)
                ));
                clock.next_wake().await;
                clock.advance(Duration::from_millis(1));
                commands
                    .send(Some(MeasurementControl::Begin {
                        number: 1,
                        requested: DevelopmentLoad {
                            context_tokens: 100,
                            parallel_requests: depth,
                        },
                    }))
                    .await
                    .expect("begin");
                let MeasurementEvent::Began(1, began) = event(&mut events).await else {
                    panic!("began");
                };
                clock.advance(Duration::from_millis(5));
                commands
                    .send(Some(MeasurementControl::OpenActivity {
                        number: 1,
                        source: EngineFactSource::EngineStatus,
                        timing_uncertainty_ms: 1,
                        observed_since_launch_ms: began + 3,
                        requests: (1..=depth)
                            .map(|request_index| ConcurrentRequest {
                                request_index,
                                progress_before_tokens: 2,
                                context_tokens: Some(110),
                                ..Default::default()
                            })
                            .collect(),
                    }))
                    .await
                    .expect("open activity");
                assert!(
                    matches!(event(&mut events).await, MeasurementEvent::ActivityOpened(1, at) if at == elapsed())
                );
                clock.advance_to_next_wake().await;
                clock.next_wake().await;
                clock.advance(Duration::from_millis(1));
                commands
                    .send(Some(MeasurementControl::CloseActivity { number: 1 }))
                    .await
                    .expect("close activity");
                let (marker, ack) = events.recv().await.expect("closing marker");
                assert!(
                    matches!(marker, MeasurementEvent::ActivityClosed(1, at) if at == elapsed())
                );
                let closed_marker = elapsed();
                clock.advance(Duration::from_millis(5));
                ack.send(()).expect("flush closing marker");
                // The biased join polls the recorder's acknowledgement before advancing again.
                tokio::task::yield_now().await;

                hardware.samples.lock().unwrap()[0] = memory_sample(
                    32 * GIB,
                    Some(24 * GIB),
                    &[(42, 1, 20 * GIB), (77, 3, 4 * GIB)],
                );
                clock.advance_to_next_wake().await;
                clock.next_wake().await;
                let baseline = if fresh { elapsed() } else { closed_marker + 2 };
                clock.advance(Duration::from_millis(5));
                let observed = RequestLoad {
                    started: depth,
                    succeeded: depth,
                    most_at_once: depth,
                    largest_context_tokens: 120,
                    prompt_tokens: 100 * u64::from(depth),
                    completion_tokens: 20 * u64::from(depth),
                    ..Default::default()
                };
                let proof = MeasurementControl::end_with_activity(
                    1,
                    observed,
                    MeasurementOutcome::Finished,
                    None,
                    LaunchTimeSpan {
                        start_since_launch_ms: Some(baseline),
                        end_since_launch_ms: Some(elapsed() - 1),
                    },
                    began + 1,
                    (1..=depth)
                        .map(|request_index| ConcurrentRequest {
                            request_index,
                            progress_after_tokens: 3,
                            context_tokens: Some(100),
                            ..Default::default()
                        })
                        .collect(),
                );
                let received = elapsed();
                commands.send(Some(proof)).await.expect("end");
                advance_through_end(&commands, &clock).await;
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Ended(1)
                ));
                commands
                    .send(Some(MeasurementControl::Finish))
                    .await
                    .expect("finish");
                received
            };
            let (result, received) = tokio::join!(
                biased;
                facade.measure(request, control),
                async { real_time::bound(Duration::from_secs(4), driver).await.expect("activity driver") },
            );
            server.abort();
            assert_eq!(
                (result.outcome, result.scenarios, result.cleanup_confirmed),
                (MeasurementOutcome::Finished, 1, true),
                "{}",
                result.reason
            );
            let path = result.record_path.expect("encoded controlled records");
            let bytes = std::fs::read(path).expect("record file");
            let lines = read_measurement(directory);
            if fresh {
                let [scenario, launch, b""] =
                    bytes.split(|byte| *byte == b'\n').collect::<Vec<_>>()[..]
                else {
                    panic!("expected two terminated JSON records");
                };
                assert!(
                    scenario.len() <= 8 * 1024,
                    "scenario encoded to {} bytes",
                    scenario.len()
                );
                assert_eq!(
                    serde_json::from_slice::<RecordLine>(scenario).unwrap(),
                    lines[0]
                );
                assert_eq!(
                    serde_json::from_slice::<RecordLine>(launch).unwrap(),
                    lines[1]
                );
            }
            let [scenario, _] = lines.as_slice() else {
                panic!("one scenario and one launch");
            };
            let Some(Line::Memory(memory)) = &scenario.line else {
                panic!("scenario record")
            };
            let whole = memory.peak.as_ref().unwrap();
            assert_eq!(whole.highest.as_ref().unwrap().total_bytes, Some(23 * GIB));
            assert!(whole.coverage.as_ref().unwrap().complete);
            let scenario = memory.scenario.as_ref().unwrap();
            assert_eq!(scenario.end_received_since_launch_ms, Some(received));
            assert_eq!(
                whole.coverage.as_ref().unwrap().end_since_launch_ms,
                received.next_multiple_of(25)
            );
            if fresh {
                let activity = scenario.active.as_ref().expect("verified active evidence");
                assert_eq!(activity.source(), EngineFactSource::EngineStatus);
                assert_eq!(activity.timing_uncertainty_ms, Some(1));
                assert_eq!(
                    activity
                        .requests
                        .iter()
                        .map(|request| {
                            (
                                request.request_index,
                                request.progress_before_tokens,
                                request.progress_after_tokens,
                                request.context_tokens,
                            )
                        })
                        .collect::<Vec<_>>(),
                    (1..=depth)
                        .map(|index| (index, 2, 3, Some(100)))
                        .collect::<Vec<_>>()
                );
                let peak = activity.peak.as_ref().unwrap();
                assert_eq!(peak.highest.as_ref().unwrap().total_bytes, Some(15 * GIB));
                assert!(peak.coverage.as_ref().unwrap().complete);
                assert_eq!(peak.reading_count, 1);
                let span = activity.acquisitions.as_ref().unwrap();
                assert_eq!(
                    span.start_since_launch_ms,
                    peak.coverage.as_ref().unwrap().first_sample_since_launch_ms
                );
                assert_eq!(
                    span.end_since_launch_ms,
                    peak.coverage.as_ref().unwrap().last_sample_since_launch_ms
                );
            } else {
                assert_eq!(scenario.active, None);
            }
            std::fs::remove_dir_all(root).expect("cleanup");
        }
    }

    #[tokio::test]
    async fn interrupted_end_or_lost_acknowledgement_never_records_a_successful_scenario() {
        for (failure, reason, outcome) in [
            ("invalid", "invalid_control", MeasurementOutcome::Failed),
            ("work", "invalid_scenario_work", MeasurementOutcome::Failed),
            ("queued", "control_during_close", MeasurementOutcome::Failed),
            ("output", "output_closed", MeasurementOutcome::Interrupted),
            ("cancel", "cancelled", MeasurementOutcome::Interrupted),
            ("unacked", "cancelled", MeasurementOutcome::Interrupted),
            ("engine", "engine_exited", MeasurementOutcome::Failed),
        ] {
            let (port, server) = engine_server(true, 90_112).await;
            let runtime = Arc::new(RecordingDevelopmentRuntime::listening_on(port));
            let (mut facade, mut request, root, _) =
                direct_fixture(runtime.clone(), "controlled-close-interrupted", true);
            facade.hardware = controlled_hardware();
            request.configuration.custom_argument_tokens.clear();
            let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
            facade.sample_clock = Arc::new(clock.clone());
            let directory = root.join("records");
            let ControlFixture {
                control,
                commands,
                mut events,
            } = ControlFixture::new(directory.clone());
            let cancellation = control.cancellation.clone();

            let driver = async {
                assert!(matches!(
                    // No memory reading is available. Let Ready's real I/O bound expire
                    // without advancing the sampler past the scenario deadline.
                    event(&mut events).await,
                    MeasurementEvent::Ready(_)
                ));
                clock.advance_to_next_wake().await;
                clock.next_wake().await;
                clock.advance(Duration::from_millis(1));
                commands.send(Some(begin(1))).await.expect("begin");
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Began(1, _)
                ));
                commands
                    .send(Some(MeasurementControl::End {
                        number: 1,
                        observed: RequestLoad::default(),
                        outcome: MeasurementOutcome::Finished,
                        work: (failure == "work").then_some(ScenarioWork {
                            uncached_prompt_tokens: Some(100),
                            work_source: EngineFactSource::EngineResponseUsage.into(),
                            ..Default::default()
                        }),
                        active_proof: None,
                    }))
                    .await
                    .expect("end");
                if failure == "work" {
                    return (commands, events, None);
                }
                drop(commands.reserve().await.expect("End handled"));
                let ack = match failure {
                    "invalid" => {
                        commands.send(None).await.expect("bad command");
                        None
                    }
                    "queued" => {
                        commands
                            .send(Some(MeasurementControl::Finish))
                            .await
                            .expect("early command");
                        None
                    }
                    "output" => {
                        events.close();
                        None
                    }
                    "cancel" => {
                        cancellation.cancel();
                        None
                    }
                    "unacked" => {
                        clock.advance_to_next_wake().await;
                        let (event, ack) = events.recv().await.expect("ended event");
                        assert!(matches!(event, MeasurementEvent::Ended(1)));
                        cancellation.cancel();
                        Some(ack)
                    }
                    "engine" => {
                        *runtime.running.lock().unwrap() = false;
                        None
                    }
                    _ => unreachable!(),
                };
                (commands, events, ack)
            };
            let (result, pipes) = tokio::join!(facade.measure(request, control), async {
                real_time::bound(Duration::from_secs(4), driver)
                    .await
                    .expect("interruption driver")
            },);
            drop(pipes);
            server.abort();
            assert_eq!(
                (result.outcome, result.reason, result.cleanup_confirmed),
                (outcome, reason, true),
                "{failure}"
            );
            let lines = read_measurement(directory);
            let Some(Line::Memory(memory)) = &lines[0].line else {
                panic!("scenario record")
            };
            let scenario = memory.scenario.as_ref().unwrap();
            assert_eq!(
                scenario.end_received_since_launch_ms.is_some(),
                failure != "work"
            );
            assert_eq!(scenario.work, None);
            assert_eq!(scenario.outcome(), outcome);
            assert_eq!(result.scenario_records[0].outcome, outcome);
            assert_eq!(result.scenario_records[0].record_id, lines[0].record_id);
            assert_eq!(result.session_outcome, outcome);
            assert_eq!(scenario.active, None);
            assert!(
                !memory
                    .peak
                    .as_ref()
                    .unwrap()
                    .coverage
                    .as_ref()
                    .unwrap()
                    .complete
            );
            std::fs::remove_dir_all(root).expect("cleanup");
        }
    }

    #[tokio::test]
    async fn controlled_qualification_links_failed_checks_to_the_attempt_without_payloads() {
        use dotcore_proto::dotcore::telemetry::record::v1::{
            CheckOutcome, QualificationCase, QualificationSuite, QualificationVerdict,
        };

        let (port, server) = engine_server(true, 90_112).await;
        let runtime = Arc::new(RecordingDevelopmentRuntime::listening_on(port));
        let (mut facade, mut request, root, _) =
            direct_fixture(runtime, "controlled-qualification", true);
        facade.hardware = controlled_hardware();
        request.configuration.custom_argument_tokens =
            vec!["--private".into(), "PRIVATE_SENTINEL".into()];
        let directory = root.join("records");
        let ControlFixture {
            control,
            commands,
            mut events,
        } = ControlFixture::new(directory.clone());
        let id = "637cddd60ae54df3b2daadd8b29703d4";
        let attempt = QualificationAttempt::chat_v1(id).unwrap();
        let verdict = QualificationVerdict {
            case: QualificationCase::Answer.into(),
            answer_match: CheckOutcome::Fail.into(),
            ..Default::default()
        };
        let driver = async {
            assert!(matches!(
                event(&mut events).await,
                MeasurementEvent::Ready(_)
            ));
            commands
                .send(Some(MeasurementControl::Begin {
                    number: 1,
                    requested: DevelopmentLoad {
                        context_tokens: 12,
                        parallel_requests: 1,
                    },
                }))
                .await
                .unwrap();
            assert!(matches!(
                event(&mut events).await,
                MeasurementEvent::Began(1, _)
            ));
            commands
                .send(Some(MeasurementControl::EndCase {
                    number: 1,
                    observed: RequestLoad {
                        started: 1,
                        succeeded: 1,
                        most_at_once: 1,
                        prompt_tokens: 10,
                        completion_tokens: 2,
                        largest_context_tokens: 12,
                        ..Default::default()
                    },
                    outcome: MeasurementOutcome::Failed,
                    work: None,
                    verdict,
                }))
                .await
                .unwrap();
            assert!(matches!(
                event(&mut events).await,
                MeasurementEvent::Ended(1)
            ));
            commands
                .send(Some(MeasurementControl::Finish))
                .await
                .unwrap();
        };
        let (result, ()) = tokio::join!(
            facade.measure_with_attempt(request, control, Some(attempt)),
            driver
        );
        server.abort();
        assert_eq!(result.session_outcome, MeasurementOutcome::Finished);
        assert_eq!(result.startup_outcome, Some(StartupOutcome::Ready));
        assert_eq!(
            result.scenario_records[0].outcome,
            MeasurementOutcome::Failed
        );
        let bytes = std::fs::read_to_string(result.record_path.unwrap()).unwrap();
        assert!(!bytes.contains("PRIVATE_SENTINEL"));
        let lines = read_measurement(directory);
        let [scenario, launch] = lines.as_slice() else {
            panic!("only one scenario and launch")
        };
        assert_eq!(scenario.key, launch.key);
        assert_eq!(scenario.record_id, result.scenario_records[0].record_id);
        let Some(Line::Launch(launch)) = &launch.line else {
            panic!("launch")
        };
        let run = launch
            .development
            .as_ref()
            .unwrap()
            .controlled
            .as_ref()
            .unwrap();
        assert_eq!(run.attempt_id.as_deref(), Some(id));
        assert_eq!(run.suite(), QualificationSuite::ChatV1);
        assert_eq!(run.cleanup_confirmed, Some(true));
        let Some(Line::Memory(memory)) = &scenario.line else {
            panic!("memory")
        };
        let scenario = memory.scenario.as_ref().unwrap();
        assert_eq!(scenario.verdict, Some(verdict));
        assert_eq!(scenario.observed.unwrap().succeeded, 1);
        assert_eq!(scenario.outcome(), MeasurementOutcome::Failed);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn controlled_publication_and_cleanup_are_independent_without_scenarios() {
        for write_fails in [false, true] {
            let (port, server) = engine_server(true, 90_112).await;
            let runtime = Arc::new(RecordingDevelopmentRuntime::listening_on(port));
            let (mut facade, request, root, handle) =
                direct_fixture(runtime.clone(), "independent-outcomes", true);
            facade.hardware = controlled_hardware();
            let directory = root.join("records");
            if write_fails {
                std::fs::write(&directory, b"not a directory").unwrap();
            }
            let ControlFixture {
                control,
                commands,
                mut events,
            } = ControlFixture::new(directory.clone());
            let driver = async {
                assert!(matches!(
                    event(&mut events).await,
                    MeasurementEvent::Ready(_)
                ));
                *runtime.failure.lock().unwrap() = Some("remove");
                commands
                    .send(Some(MeasurementControl::Finish))
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::join!(facade.measure(request, control), driver);
            server.abort();
            assert_eq!(result.session_outcome, MeasurementOutcome::Finished);
            assert_eq!(result.outcome, MeasurementOutcome::Failed);
            assert!(!result.cleanup_confirmed);
            assert!(result.scenario_records.is_empty());
            if write_fails {
                assert_eq!(result.launch_key, None);
                assert_eq!(result.launch_record_id, None);
                assert_eq!(result.record_path, None);
            } else {
                let lines = read_measurement(directory);
                assert_eq!(lines.len(), 1);
                assert_eq!(result.launch_key, lines[0].key);
                assert_eq!(result.launch_record_id.as_ref(), Some(&lines[0].record_id));
                let Some(Line::Launch(launch)) = &lines[0].line else {
                    panic!("launch")
                };
                let run = launch
                    .development
                    .as_ref()
                    .unwrap()
                    .controlled
                    .as_ref()
                    .unwrap();
                assert_eq!(run.session_outcome(), MeasurementOutcome::Finished);
                assert_eq!(run.outcome(), MeasurementOutcome::Failed);
                assert_eq!(run.cleanup_confirmed, Some(false));
            }
            runtime.clear_failure();
            facade
                .teardown(&handle)
                .await
                .expect("recover exact workload");
            std::fs::remove_dir_all(root).expect("cleanup");
        }
    }

    #[tokio::test]
    async fn blocked_sampling_and_output_ack_do_not_hold_cleanup() {
        let (port, server) = engine_server(true, 90_112).await;
        let runtime = Arc::new(RecordingDevelopmentRuntime::listening_on(port));
        let (mut facade, request, root, handle) =
            direct_fixture(runtime.clone(), "controlled-blocked-output", true);
        facade.namespace =
            DevelopmentRuntimeNamespace::derive("controlled-blocked-output").expect("scope");
        let sample_entered = Arc::new(Notify::new());
        let (release, blocked) = std::sync::mpsc::channel();
        facade.hardware = Arc::new(StalledHardware {
            calls: AtomicUsize::new(0),
            entered: sample_entered.clone(),
            blocked: Mutex::new(blocked),
        });
        let ControlFixture {
            control,
            commands,
            mut events,
        } = ControlFixture::new(root.join("records"));
        let cancellation = control.cancellation.clone();
        let keep_output_blocked = async {
            let (event, ack) = real_time::bound(Duration::from_secs(4), events.recv())
                .await
                .expect("ready event deadline")
                .expect("ready event");
            assert!(matches!(event, MeasurementEvent::Ready(_)));
            real_time::bound(Duration::from_secs(4), sample_entered.notified())
                .await
                .expect("blocked sample entered");
            cancellation.cancel();
            (commands, events, ack)
        };
        let (result, pipes) = tokio::join!(facade.measure(request, control), keep_output_blocked);
        let idle = facade.readers.hardware_idle();
        tokio::pin!(idle);
        assert!(futures_util::poll!(&mut idle).is_pending());
        release
            .send(())
            .expect("release sampler only after cleanup returned");
        real_time::bound(Duration::from_secs(4), idle)
            .await
            .expect("the next launch can use the reader once its physical call exits");
        drop(pipes);
        server.abort();
        assert_eq!(
            (result.outcome, result.reason, result.cleanup_confirmed),
            (MeasurementOutcome::Interrupted, "cancelled", true)
        );
        assert_eq!(
            runtime.mutations(),
            ["create", "start", "stop", "remove", "remove-network"]
        );
        assert_eq!(
            facade.inspect_handle(&handle).await.expect("inspect").state,
            DevelopmentInspectionState::Removed
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn a_mismatched_end_closes_the_open_scenario_without_claiming_observed_load() {
        let (port, server) = engine_server(true, 90_112).await;
        let runtime = Arc::new(RecordingDevelopmentRuntime::listening_on(port));
        let (mut facade, request, root, _) =
            direct_fixture(runtime.clone(), "controlled-mismatch", true);
        facade.namespace =
            DevelopmentRuntimeNamespace::derive("controlled-mismatch").expect("scope");
        facade.hardware = controlled_hardware();
        let ControlFixture {
            control,
            commands,
            mut events,
        } = ControlFixture::new(root.join("records"));
        let driver = async {
            assert!(matches!(
                event(&mut events).await,
                MeasurementEvent::Ready(_)
            ));
            commands.send(Some(begin(1))).await.expect("begin");
            assert!(matches!(
                event(&mut events).await,
                MeasurementEvent::Began(1, _)
            ));
            commands
                .send(Some(MeasurementControl::End {
                    number: 2,
                    observed: RequestLoad::default(),
                    outcome: MeasurementOutcome::Finished,
                    work: None,
                    active_proof: None,
                }))
                .await
                .expect("mismatched end");
        };
        let (result, ()) = tokio::join!(facade.measure(request, control), driver);
        server.abort();
        assert_eq!(
            (result.outcome, result.reason, result.cleanup_confirmed),
            (MeasurementOutcome::Failed, "invalid_end", true)
        );
        assert_eq!(
            runtime.mutations(),
            ["create", "start", "stop", "remove", "remove-network"]
        );
        let read = RecordLines::read(&[root.join("records")]).expect("controlled records");
        let scenario = read
            .lines
            .iter()
            .find_map(|record| match record.line.line.as_ref() {
                Some(Line::Memory(memory)) => memory.scenario.as_ref(),
                _ => None,
            })
            .expect("open scenario recorded");
        assert_eq!(
            (
                scenario.number,
                scenario.outcome(),
                scenario.observed.as_ref()
            ),
            (1, MeasurementOutcome::Failed, None)
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    // Only a published tick can authorize the driver to advance to the next one.
    async fn wait_for_process_sample(
        facade: &DirectWorkloadFacade,
        runtime: &RecordingDevelopmentRuntime,
        clock: &VirtualClock,
    ) {
        loop {
            facade.readers.startup_published.notified().await;
            if runtime.measurement_reads.load(Ordering::SeqCst) != 0 {
                return;
            }
            clock.advance_to_next_wake().await;
        }
    }

    async fn advance_through_end(
        commands: &mpsc::Sender<Option<MeasurementControl>>,
        clock: &VirtualClock,
    ) {
        real_time::bound(Duration::from_secs(4), async {
            // This channel has one slot. On the joined driver, a freed slot means End has
            // been processed through its first wait, before we advance to the sampling cutoff.
            drop(commands.reserve().await.expect("End received"));
            clock.advance_to_next_wake().await;
        })
        .await
        .expect("advance through End");
    }

    async fn clocked_event(
        events: &mut mpsc::Receiver<(MeasurementEvent, oneshot::Sender<()>)>,
        clock: &VirtualClock,
    ) -> MeasurementEvent {
        real_time::bound(Duration::from_secs(4), async {
            loop {
                tokio::select! {
                    biased;
                    event = event(events) => break event,
                    _ = clock.advance_to_next_wake() => {}
                }
            }
        })
        .await
        .expect("clocked measurement event")
    }

    fn read_measurement(directory: PathBuf) -> Vec<RecordLine> {
        let read = RecordLines::read_launches_and_memory(&[directory]).expect("controlled records");
        assert!(read.malformed.is_empty(), "{:?}", read.malformed);
        read.lines.into_iter().map(|record| record.line).collect()
    }

    fn fit_request() -> FitRequest {
        FitRequest {
            model_id: FIXTURE_MODEL_ID.to_owned(),
            configuration_id: "fixture-configuration".to_owned(),
            hardware_class_id: "fixture-nvidia".to_owned(),
            binding_id: "fixture-artifact".to_owned(),
            equation: FitEquation::Estimate(ACCELERATOR_MEMORY_RESOURCE.to_owned()),
            parameters: Vec::new(),
            observed: ObservedQuantity::AttributedBytes,
            series: SeriesSelection::AllRealizable,
            include_custom_argument_records: false,
            include_simulated_records: false,
        }
    }
    struct ControlFixture {
        control: ControlledMeasurement,
        commands: mpsc::Sender<Option<MeasurementControl>>,
        events: mpsc::Receiver<(MeasurementEvent, oneshot::Sender<()>)>,
    }

    impl ControlFixture {
        fn new(directory: PathBuf) -> Self {
            let (commands, input) = mpsc::channel(1);
            let (output, events) = mpsc::channel(1);
            let control = ControlledMeasurement {
                interval_ms: 25,
                capacity_comparison: None,
                deadline: Instant::now() + Duration::from_secs(8),
                directory,
                input,
                output,
                cancellation: CancellationToken::new(),
            };
            Self {
                control,
                commands,
                events,
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Stall {
        Listing,

        ShortListing,

        Device,

        DeviceUntilReady,

        ListingUntilReady,
    }

    struct GatedDevice {
        stall: Stall,
        held: Mutex<std::sync::mpsc::Receiver<()>>,
        entered: Notify,
        devices: AtomicUsize,
        listings: AtomicUsize,
    }

    impl GatedDevice {
        fn block(&self) {
            self.entered.notify_one();
            self.held
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(8))
                .unwrap();
        }
    }

    impl HardwareSnapshotSource for GatedDevice {
        fn collect_snapshot(&self) -> HardwareSnapshot {
            machine_snapshot()
        }

        fn sample(&self) -> dotcore_domain::hardware_observation::HardwareSample {
            Default::default()
        }

        fn sample_device_memory(&self) -> MemorySample {
            let index = self.devices.fetch_add(1, Ordering::SeqCst);
            if index == 0 && matches!(self.stall, Stall::Device | Stall::DeviceUntilReady) {
                self.block();
            }
            let used = if index == 0 { 19 } else { 15 };
            memory_sample(32 * GIB, Some(used * GIB), &[])
        }

        fn complete_device_memory(&self, _: &mut MemorySample) {
            let index = self.listings.fetch_add(1, Ordering::SeqCst);
            if index == 0
                && matches!(
                    self.stall,
                    Stall::Listing | Stall::ShortListing | Stall::ListingUntilReady
                )
            {
                self.block();
            }
        }
    }

    async fn docker_sampler(
        case: &str,
        hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
    ) -> (
        sampler::Sampler,
        VirtualClock,
        Arc<RecordingDevelopmentRuntime>,
        DevelopmentLaunchFacts,
    ) {
        let runtime = Arc::new(RecordingDevelopmentRuntime {
            measurement_bytes: Some((Some(3 * GIB), 0)),
            ..Default::default()
        });
        let (mut facade, request, root, path) = direct_fixture(runtime.clone(), case, true);
        facade.namespace = DevelopmentRuntimeNamespace::derive(case).unwrap();
        facade.hardware = controlled_hardware();
        let facts = facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("fixture launch");
        let handle = facade.inspect_handle(&path).await.unwrap().handle;
        let launch = runtime.launches().pop().unwrap();
        let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
        let sampler = sampler::Sampler::arm(
            runtime.clone(),
            hardware,
            &launch,
            &handle,
            25,
            Arc::new(clock.clone()),
            facade.readers.clone(),
        )
        .expect("arm");
        std::fs::remove_dir_all(root).expect("cleanup");
        (sampler, clock, runtime, facts)
    }

    struct StalledHardware {
        calls: AtomicUsize,
        entered: Arc<Notify>,
        blocked: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl HardwareSnapshotSource for StalledHardware {
        fn collect_snapshot(&self) -> HardwareSnapshot {
            machine_snapshot()
        }

        fn sample(&self) -> dotcore_domain::hardware_observation::HardwareSample {
            dotcore_domain::hardware_observation::HardwareSample::default()
        }

        fn sample_memory(&self) -> MemorySample {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            // Dropping the sender also releases the reader if a test assertion fails.
            let _ = self
                .blocked
                .lock()
                .expect("blocked sampler receiver")
                .recv();
            memory_sample(32 * GIB, None, &[])
        }
    }
    fn controlled_hardware() -> Arc<FixedHardware> {
        Arc::new(FixedHardware {
            snapshot: machine_snapshot(),
            samples: Mutex::new(
                [memory_sample(
                    32 * GIB,
                    Some(19 * GIB),
                    &[(42, 1, 12 * GIB), (77, 3, 4 * GIB)],
                )]
                .into(),
            ),
        })
    }

    fn begin(number: u32) -> MeasurementControl {
        MeasurementControl::Begin {
            number,
            requested: DevelopmentLoad {
                context_tokens: 4096,
                parallel_requests: 4,
            },
        }
    }

    async fn event(
        events: &mut mpsc::Receiver<(MeasurementEvent, oneshot::Sender<()>)>,
    ) -> MeasurementEvent {
        let (event, ack) = real_time::bound(Duration::from_secs(4), events.recv())
            .await
            .expect("event deadline")
            .expect("measurement event");
        ack.send(()).expect("acknowledge event");
        event
    }
}
#[tokio::test]
async fn the_started_context_read_reports_the_mode_the_claim_and_what_the_engine_picked() {
    let (port, server) = engine_server(true, 90_112).await;
    let runtime = Arc::new(RecordingDevelopmentRuntime::listening_on(port));
    let (facade, mut request, root, handle_path) = direct_fixture(runtime, "started-read", true);
    request.configuration.memory_mode = Some(MemoryMode::FullGpu.to_proto());
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("full GPU development launch");

    let read = facade
        .read_started_context(&handle_path)
        .await
        .expect("started context read");
    server.abort();

    assert_eq!(
        read,
        DevelopmentStartedContext {
            memory_mode: Some(MemoryMode::FullGpu.to_proto()),
            accelerator_memory_claim_bytes: Some(34_190_917_632),
            whole_pool_claim: true,
            pending: false,
            started: Some(StartedContext {
                total_context_tokens: Some(90_112),
                context_tokens_per_request: Some(90_112),
                shared_context_contention: false,
                overcommit: None,
            }),
            failure: None,
        }
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn the_started_context_read_fails_an_engine_that_started_below_the_context_per_request() {
    let (port, server) = engine_server(true, 90_112).await;
    let runtime = Arc::new(RecordingDevelopmentRuntime::listening_on(port));
    let (facade, mut request, root, handle_path) = direct_fixture(runtime, "started-below", true);
    request.configuration.memory_mode = Some(MemoryMode::FullGpu.to_proto());
    request
        .configuration
        .engine_parameter_values
        .get_or_insert_default()
        .values
        .push(ParameterValue {
            parameter_id: "context-per-request".to_owned(),
            value: Some(EngineParameterValueKind::UnsignedInteger(100_000)),
        });
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("full GPU development launch");

    let read = facade
        .read_started_context(&handle_path)
        .await
        .expect("started context read");
    server.abort();

    assert_eq!(
        (read.memory_mode, read.started, read.failure),
        (
            Some(MemoryMode::FullGpu.to_proto()),
            None,
            Some(
                "the engine started with a context per request of 90112 tokens, below the \
                 deployment's 100000 tokens; lower the context per request or free accelerator \
                 memory"
                    .to_owned()
            ),
        )
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn the_started_context_read_of_a_loading_engine_is_pending_rather_than_failed() {
    // The loading engine already answers a context below the launch's context per request.
    let (port, server) = engine_server(false, 90_112).await;
    let runtime = Arc::new(RecordingDevelopmentRuntime::listening_on(port));
    let (facade, mut request, root, handle_path) = direct_fixture(runtime, "started-loading", true);
    request.configuration.memory_mode = Some(MemoryMode::FullGpu.to_proto());
    request
        .configuration
        .engine_parameter_values
        .get_or_insert_default()
        .values
        .push(ParameterValue {
            parameter_id: "context-per-request".to_owned(),
            value: Some(EngineParameterValueKind::UnsignedInteger(100_000)),
        });
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("full GPU development launch");

    let read = facade
        .read_started_context(&handle_path)
        .await
        .expect("started context read");
    server.abort();

    assert_eq!(
        (read.pending, read.started, read.failure),
        (true, None, None)
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn a_target_naming_every_accelerator_device_is_rejected_before_runtime() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, mut request, root, _) = direct_fixture(runtime.clone(), "every-device", true);
    request.execution_target.accelerator_device_ids = vec!["nvidia.com/gpu=all".to_owned()];

    let outcome = facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await;

    assert!(matches!(
        outcome,
        Err(DirectWorkloadLaunchError::EveryAcceleratorDevice)
    ));
    assert_eq!(runtime.namespace_checks.load(Ordering::SeqCst), 0);
    assert!(runtime.launches().is_empty());
    std::fs::remove_dir_all(root).expect("fixture cleanup");
}

#[tokio::test]
async fn concurrent_launches_in_one_scope_cross_only_one_namespace_preflight() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::with_create_gate());
    let (first_facade, first_request, first_root, first_handle) =
        direct_fixture(runtime.clone(), "concurrent-first", true);
    let (second_facade, second_request, second_root, _) =
        direct_fixture(runtime.clone(), "concurrent-second", true);
    let gate = runtime.create_gate();

    let mut first = tokio::spawn(async move {
        first_facade
            .launch(
                first_request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
    });
    tokio::select! {
        () = gate.entered.notified() => {}
        outcome = &mut first => {
            let detail = match outcome {
                Ok(Ok(_)) => "completed without waiting at the gate".to_owned(),
                Ok(Err(error)) => format!("failed with {error:?}"),
                Err(error) => format!("did not finish: {error}"),
            };
            panic!("the first launch never reached the create gate: it {detail}");
        }
        () = tokio::time::sleep(crate::test_support::DIAGNOSTIC_DEADLOCK_WATCHDOG) => {
            panic!("the first launch never reached the create gate within the deadline");
        }
    }
    let second = tokio::spawn(async move {
        second_facade
            .launch(
                second_request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(runtime.namespace_checks.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime.mutations.lock().expect("mutations").as_slice(),
        ["create"]
    );

    gate.release.notify_one();
    first.await.expect("first task").expect("first launch");
    assert!(matches!(
        second.await.expect("second task"),
        Err(DirectWorkloadLaunchError::NamespaceNotEmpty)
    ));
    assert_eq!(runtime.namespace_checks.load(Ordering::SeqCst), 2);
    assert_eq!(
        runtime.mutations.lock().expect("mutations").as_slice(),
        ["create", "start"]
    );

    let (cleanup_facade, _, cleanup_root, _) =
        direct_fixture(runtime.clone(), "concurrent-cleanup", true);
    cleanup_facade
        .teardown(&first_handle)
        .await
        .expect("cleanup");
    std::fs::remove_dir_all(first_root).expect("first cleanup");
    std::fs::remove_dir_all(second_root).expect("second cleanup");
    std::fs::remove_dir_all(cleanup_root).expect("facade cleanup");
}

#[tokio::test]
async fn a_runtime_that_starts_on_create_launches_and_tears_down_with_the_same_custody() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::starting_on_create());
    let (facade, request, _root, handle_path) =
        direct_fixture(runtime.clone(), "starts-on-create", true);

    let facts = facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("direct development launch");

    assert_eq!(
        runtime.mutations(),
        ["create"],
        "a runtime that starts on create is never started"
    );
    assert_eq!(
        facts.materialized_argv,
        [
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-llama-cpp/bin/llama-server",
            "--port",
            "49152"
        ],
        "the runtime's own resolved command is reported"
    );
    assert_eq!(facts.process_id, 4242);
    assert_eq!(facts.runtime_process_id, "sha256:development-container");
    let inspection = facade
        .inspect_handle(&handle_path)
        .await
        .expect("inspection");
    assert_eq!(inspection.state, DevelopmentInspectionState::Running);
    assert_eq!(inspection.handle.state, DevelopmentOwnershipState::Running);

    let removed = facade.teardown(&handle_path).await.expect("teardown");

    assert_eq!(removed.state, DevelopmentOwnershipState::Removed);
    assert_eq!(
        runtime.mutations(),
        ["create", "stop", "remove", "remove-network"]
    );
}

#[tokio::test]
async fn an_exit_with_readiness_unknown_is_left_unrecorded_and_a_running_engine_reads_as_none() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), "exited", true);
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");
    let running = facade
        .read_failed_start(&handle_path)
        .await
        .expect("running read");
    *runtime.running.lock().expect("running") = false;

    // The fixture's llama.cpp engine prints no typed refusal, so its exit proves nothing.
    let exited = facade
        .read_failed_start(&handle_path)
        .await
        .expect("exited read");

    assert_eq!(running, DevelopmentFailedStart::NotExited);
    assert_eq!(
        exited,
        DevelopmentFailedStart::Unrecorded(
            "the engine exited without refusing to start in its output, so it may have become ready first"
        )
    );
    facade.teardown(&handle_path).await.expect("teardown");
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn reusing_scope_keeps_runtime_custody_but_gives_each_launch_its_own_telemetry_key() {
    use dotcore_proto::dotcore::telemetry::record::v1::{
        EngineCacheState, StartupOutcome, record_line::Line,
    };

    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), "launch-keys", true);
    let mut keys = Vec::new();
    for engine_cache in [
        EngineCacheState::Cold,
        EngineCacheState::Existing,
        EngineCacheState::Unspecified,
    ] {
        *runtime.cache_state.lock().expect("cache state") = Some(engine_cache);
        let launch = facade
            .launch(
                DirectWorkloadLaunchRequest {
                    handle_path: handle_path.clone(),
                    owner_id: request.owner_id.clone(),
                    model_id: request.model_id.clone(),
                    profile_id: request.profile_id.clone(),
                    configuration: request.configuration.clone(),
                    execution_target: request.execution_target.clone(),
                },
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("launch");
        let mut observed = Vec::new();
        for _ in 0..2 {
            let (identity, ()) = facade
                .with_live_process(&handle_path, CancellationToken::new(), |_| async {})
                .await
                .expect("measurement custody");
            assert_eq!(identity.generation, launch.correlation.reconcile_generation);
            assert_eq!(identity.launch_inputs.engine_cache(), engine_cache);
            observed.push(launch_key(&identity));
        }
        assert_eq!(observed[0], observed[1]);
        if let Some(previous_key) = keys.first() {
            for error in [
                facade
                    .read_engine_startup_facts(&handle_path, previous_key)
                    .await
                    .expect_err("stale startup figures read"),
                facade
                    .read_measured_started_context(&handle_path, previous_key)
                    .await
                    .expect_err("stale started context read"),
            ] {
                assert!(matches!(
                    error,
                    DirectWorkloadTeardownError::Dirty(reason) if reason == "ownership handle no longer describes the measured launch"
                ));
            }
        }
        keys.push(observed.remove(0));

        if engine_cache == EngineCacheState::Unspecified {
            let transaction =
                OwnershipHandleFile::open(&handle_path).expect("open persisted handle");
            let refusal = StartupRefusal::NoRoomForKvCache {
                line: "engine refusal".to_owned(),
            };
            let DevelopmentFailedStart::Failed(line) =
                failed_start(transaction.handle(), Some(1), false, Some(&refusal))
            else {
                panic!("typed refusal should produce a failed start line");
            };
            assert_eq!(line.key.as_ref(), keys.last());
            let Some(Line::Launch(launch)) = line.line else {
                panic!("expected failed launch line");
            };
            assert_eq!(
                launch.inputs.as_ref().map(LaunchInputs::engine_cache),
                Some(engine_cache)
            );
            assert_eq!(
                launch.startup.expect("startup").outcome(),
                StartupOutcome::Failed
            );
        }

        facade.teardown(&handle_path).await.expect("teardown");
    }
    let runtime_launches = runtime.launches();
    for launch in &runtime_launches[1..] {
        assert_eq!(launch.correlation, runtime_launches[0].correlation);
        assert_eq!(
            launch.correlation_workload_id(),
            runtime_launches[0].correlation_workload_id()
        );
        assert_eq!(launch.spec.storage, runtime_launches[0].spec.storage);
        assert_eq!(
            launch.exact_intent_fingerprint(),
            runtime_launches[0].exact_intent_fingerprint()
        );
    }
    std::fs::remove_dir_all(root).expect("cleanup");
    assert_ne!(
        keys[0], keys[1],
        "cold and warm launches have distinct keys"
    );
    assert_ne!(
        keys[0], keys[2],
        "cold and failed launches have distinct keys"
    );
    assert_ne!(
        keys[1], keys[2],
        "warm and failed launches have distinct keys"
    );
}

#[tokio::test]
async fn an_engine_seen_ready_then_exited_is_no_failed_start() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), "ready", true);
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");
    {
        let mut transaction = OwnershipHandleFile::open(&handle_path).expect("handle");
        note_ready(&mut transaction);
    }
    *runtime.running.lock().expect("running") = false;

    let exited = facade
        .read_failed_start(&handle_path)
        .await
        .expect("exited read");

    assert!(
        OwnershipHandleFile::open(&handle_path)
            .expect("handle")
            .handle()
            .ready_observed
    );
    assert_eq!(
        exited,
        DevelopmentFailedStart::Unrecorded(
            "the engine was seen ready before it exited, so it did not fail to start"
        )
    );
    facade.teardown(&handle_path).await.expect("teardown");
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn an_engine_stopped_by_dotcore_is_no_failed_start() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), "stopped", true);
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");
    facade.teardown(&handle_path).await.expect("teardown");

    let stopped = facade
        .read_failed_start(&handle_path)
        .await
        .expect("stopped read");

    assert_eq!(stopped, DevelopmentFailedStart::NotExited);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn an_engine_that_refused_to_start_is_a_failed_start_with_its_typed_reason() {
    use dotcore_proto::dotcore::telemetry::record::v1::{
        StartupFailure, StartupFailureReason, StartupOutcome, record_line::Line,
    };

    let mut handle = DevelopmentOwnershipHandle::prepared(
        "development-scope".to_owned(),
        "runtime/docker".to_owned(),
        "runner-owner".to_owned(),
        7,
        "a".repeat(64),
        LaunchInputs {
            model_id: "fixture-model".to_owned(),
            ..LaunchInputs::default()
        },
        None,
    )
    .expect("prepared handle");
    let refusal =
        crate::model::engine::startup_refusal::StartupRefusal::InsufficientKvCacheMemory {
            context_tokens: 131_072,
            needed_bytes: 4_000,
            available_bytes: 3_000,
            line: "engine output text".to_owned(),
        };

    let refused = failed_start(&handle, Some(1), false, Some(&refusal));
    handle.ready_observed = true;
    let refused_after_ready = failed_start(&handle, Some(1), false, Some(&refusal));

    let DevelopmentFailedStart::Failed(line) = refused else {
        panic!("expected a failed start, got {refused:?}");
    };
    let Some(Line::Launch(launch)) = line.line else {
        panic!("expected a launch line, got {:?}", line.line);
    };
    assert_eq!(
        (
            launch.inputs.map(|inputs| inputs.model_id),
            launch
                .startup
                .map(|startup| (startup.outcome(), startup.failure)),
        ),
        (
            Some("fixture-model".to_owned()),
            Some((
                StartupOutcome::Failed,
                Some(StartupFailure {
                    reason: StartupFailureReason::InsufficientKvCacheMemory.into(),
                    needed_bytes: Some(4_000),
                    available_bytes: Some(3_000),
                    context_tokens: Some(131_072),
                    exit_code: Some(1),
                })
            )),
        )
    );
    assert_eq!(
        refused_after_ready,
        DevelopmentFailedStart::Unrecorded(
            "the engine was seen ready before it exited, so it did not fail to start"
        )
    );
}

#[tokio::test]
async fn a_runtime_that_starts_on_create_must_report_its_workload_running() {
    let runtime = Arc::new(RecordingDevelopmentRuntime {
        starts_on_create: true,
        ..RecordingDevelopmentRuntime::default()
    });
    *runtime.running.lock().expect("running") = false;
    let (facade, request, _root, handle_path) =
        direct_fixture(runtime.clone(), "starts-stopped", true);
    runtime
        .process_override
        .lock()
        .expect("process override")
        .replace(DevelopmentProcessFacts {
            runtime_process_id: "sha256:development-container".to_owned(),
            process_id: None,
            launch_fingerprint: "0".repeat(64),
            command: None,
            loopback_endpoints: Vec::new(),
        });

    let error = facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect_err("created process facts without a running process");

    assert!(
        matches!(error, DirectWorkloadLaunchError::IdentityMismatch),
        "{error}"
    );
    let handle = OwnershipHandleFile::open(&handle_path).expect("handle");
    assert_eq!(handle.handle().state, DevelopmentOwnershipState::Dirty);
}

#[tokio::test]
async fn teardown_validates_exact_facts_proves_absence_and_is_idempotent() {
    let catalog = development_catalog();
    let cache_root = temporary_cache_root();
    let artifacts = ArtifactManager::new(
        cache_root.clone(),
        Some(Arc::new(RecordingOciPreparer::default())),
    )
    .expect("Artifact manager");
    let configuration = selected_configuration(&catalog);
    seed_selected_artifacts(&catalog, &artifacts, &configuration);
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let facade = DirectWorkloadFacade::new(
        catalog,
        artifacts,
        runtime.clone(),
        DevelopmentRuntimeNamespace::derive("experiment-one")
            .expect("development runtime namespace"),
    );
    let handle_path = cache_root.join("ownership.json");
    facade
        .launch(
            DirectWorkloadLaunchRequest {
                handle_path: handle_path.clone(),
                owner_id: "development-run-one".to_owned(),
                model_id: CatalogModelId(FIXTURE_MODEL_ID.to_owned()),
                profile_id: FIXTURE_PROFILE_ID.to_owned(),
                configuration,
                execution_target: ExecutionTarget {
                    managed_node_id: SiteNodeId::for_test("development-node"),
                    accelerator_device_ids: vec!["0".to_owned()],
                },
            },
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");

    let removed = facade.teardown(&handle_path).await.expect("teardown");
    assert_eq!(removed.state, DevelopmentOwnershipState::Removed);
    assert_eq!(
        removed.workload_id.as_deref(),
        Some(
            "dotcore_development-6aedcbb34d83dcf1611bb92f048869885b01538d68d95978_runner-5441427ad44c87d0862f074f160f4685e86327a2f8a8b6b572d6ef0d_11563384212875009554"
        )
    );
    assert_eq!(
        removed.runtime_process_id.as_deref(),
        Some("sha256:development-container")
    );
    assert_eq!(removed.process_id, Some(4242));
    assert_eq!(
        runtime.mutations.lock().expect("mutations").as_slice(),
        ["create", "start", "stop", "remove", "remove-network"]
    );
    let inspection = facade.inspect_handle(&handle_path).await.expect("inspect");
    assert_eq!(inspection.state, DevelopmentInspectionState::Removed);
    assert_eq!(inspection.handle, removed);
    assert_eq!(inspection.workload_id, None);
    assert_eq!(inspection.runtime_process_id, None);
    assert_eq!(inspection.process_id, None);

    let repeated = facade
        .teardown(&handle_path)
        .await
        .expect("repeated teardown");
    assert_eq!(repeated, removed);
    assert_eq!(
        runtime.mutations.lock().expect("mutations").as_slice(),
        ["create", "start", "stop", "remove", "remove-network"]
    );
    std::fs::remove_dir_all(cache_root).expect("cache cleanup");
}

#[tokio::test]
async fn stopped_workload_retains_exact_log_custody_after_process_exit() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, cache_root, handle_path) =
        direct_fixture(runtime.clone(), "stopped-log-custody", true);
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");
    *runtime.running.lock().expect("running") = false;

    let (scope, transaction, workload_id) = facade
        .prove_log_custody(&handle_path)
        .await
        .expect("stopped workload log custody");

    assert_eq!(
        workload_id.0,
        "dotcore_development-6aedcbb34d83dcf1611bb92f048869885b01538d68d95978_runner-5441427ad44c87d0862f074f160f4685e86327a2f8a8b6b572d6ef0d_11563384212875009554"
    );
    assert_eq!(transaction.handle().process_id, Some(4242));
    assert_eq!(
        runtime.mutations.lock().expect("mutations").as_slice(),
        ["create", "start"]
    );
    drop(transaction);
    drop(scope);
    let inspection = facade.inspect_handle(&handle_path).await.expect("inspect");
    assert_eq!(inspection.state, DevelopmentInspectionState::Stopped);
    assert_eq!(inspection.handle.state, DevelopmentOwnershipState::Running);
    assert_eq!(
        inspection.workload_id.as_ref().map(|id| id.0.as_str()),
        inspection.handle.workload_id.as_deref()
    );
    assert_eq!(
        inspection.runtime_process_id.as_deref(),
        inspection.handle.runtime_process_id.as_deref()
    );
    assert_eq!(inspection.process_id, None);
    facade.teardown(&handle_path).await.expect("teardown");
    std::fs::remove_dir_all(cache_root).expect("cache cleanup");
}

#[tokio::test]
async fn launch_failures_record_attempts_and_leave_exact_recoverable_custody() {
    for (boundary, expected_dirty_identity, expected_attempts, expected_recovery) in [
        (
            "create",
            (None, None),
            &["create"][..],
            &["create", "remove", "remove-network"][..],
        ),
        (
            "start",
            (
                Some(
                    "dotcore_development-6aedcbb34d83dcf1611bb92f048869885b01538d68d95978_runner-5441427ad44c87d0862f074f160f4685e86327a2f8a8b6b572d6ef0d_11563384212875009554",
                ),
                Some("sha256:development-container"),
            ),
            &["create", "start"][..],
            &["create", "start", "stop", "remove", "remove-network"][..],
        ),
        (
            "inspect",
            (
                Some(
                    "dotcore_development-6aedcbb34d83dcf1611bb92f048869885b01538d68d95978_runner-5441427ad44c87d0862f074f160f4685e86327a2f8a8b6b572d6ef0d_11563384212875009554",
                ),
                None,
            ),
            &["create"][..],
            &["create", "remove", "remove-network"][..],
        ),
    ] {
        let runtime = Arc::new(RecordingDevelopmentRuntime::fail_at(boundary));
        let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), boundary, true);

        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect_err("injected launch failure");
        let dirty = OwnershipHandleFile::open(&handle_path).expect("dirty handle");
        assert_eq!(dirty.handle().state, DevelopmentOwnershipState::Dirty);
        assert_eq!(
            (
                dirty.handle().workload_id.as_deref(),
                dirty.handle().runtime_process_id.as_deref(),
            ),
            expected_dirty_identity
        );
        assert_eq!(dirty.handle().process_id, None);
        assert_eq!(dirty.handle().runtime_backend_id, "runtime/docker");
        assert_eq!(dirty.handle().launch_fingerprint.len(), 64);
        assert_eq!(
            runtime.mutations.lock().expect("mutations").as_slice(),
            expected_attempts
        );
        drop(dirty);

        runtime.clear_failure();
        let removed = facade
            .teardown(&handle_path)
            .await
            .expect("recovered teardown");
        assert_eq!(removed.state, DevelopmentOwnershipState::Removed);
        assert!(!*runtime.present.lock().expect("present"));
        assert_eq!(
            runtime.mutations.lock().expect("mutations").as_slice(),
            expected_recovery
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}

#[tokio::test]
async fn post_rename_handle_sync_failure_is_recoverable_without_runtime_mutation() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) =
        direct_fixture(runtime.clone(), "post-rename-sync", true);
    handle::fail_next_parent_sync();

    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect_err("injected parent sync failure");

    let persisted = OwnershipHandleFile::open(&handle_path).expect("committed handle");
    assert_eq!(
        persisted.handle().state,
        DevelopmentOwnershipState::Prepared
    );
    drop(persisted);
    assert!(runtime.mutations.lock().expect("mutations").is_empty());

    let removed = facade
        .teardown(&handle_path)
        .await
        .expect("recover committed handle");
    assert_eq!(removed.state, DevelopmentOwnershipState::Removed);
    assert_eq!(runtime.mutations(), ["remove-network"]);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn preparation_failure_has_no_handle_and_never_mutates_runtime() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), "prepare", false);
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    facade
        .launch(request, cancellation, DevelopmentLaunchProgress::default())
        .await
        .expect_err("cancelled preparation");

    assert!(!handle_path.exists());
    assert!(runtime.launches().is_empty());
    assert!(runtime.mutations.lock().expect("mutations").is_empty());
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn stop_and_remove_failures_remain_dirty_non_destructive_and_converge_on_retry() {
    for boundary in ["stop", "remove"] {
        let runtime = Arc::new(RecordingDevelopmentRuntime::default());
        let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), boundary, true);
        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("launch");
        *runtime.failure.lock().expect("failure") = Some(boundary);

        facade
            .teardown(&handle_path)
            .await
            .expect_err("injected teardown failure");
        let dirty = OwnershipHandleFile::open(&handle_path).expect("dirty handle");
        assert_eq!(dirty.handle().state, DevelopmentOwnershipState::Dirty);
        assert!(dirty.handle().dirty_reason.is_some());
        drop(dirty);
        let inspection = facade
            .inspect_handle(&handle_path)
            .await
            .expect("inspect dirty");
        assert_eq!(inspection.state, DevelopmentInspectionState::Dirty);

        runtime.clear_failure();
        let removed = facade.teardown(&handle_path).await.expect("retry teardown");
        assert_eq!(removed.state, DevelopmentOwnershipState::Removed);
        assert!(!*runtime.present.lock().expect("present"));
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}

#[tokio::test]
async fn teardown_removes_the_runner_deployment_storage_and_keeps_engine_artifact_storage() {
    let catalog = development_catalog();
    let cache_root = temporary_cache_root();
    let artifacts = ArtifactManager::new(
        cache_root.clone(),
        Some(Arc::new(RecordingOciPreparer::default())),
    )
    .expect("Artifact manager");
    let configuration = selected_configuration(&catalog);
    seed_selected_artifacts(&catalog, &artifacts, &configuration);
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let facade = DirectWorkloadFacade::new(
        catalog,
        artifacts,
        runtime.clone(),
        DevelopmentRuntimeNamespace::derive("experiment-one")
            .expect("development runtime namespace"),
    );
    let handle_path = cache_root.join("ownership.json");
    facade
        .launch(
            DirectWorkloadLaunchRequest {
                handle_path: handle_path.clone(),
                owner_id: "development-run-one".to_owned(),
                model_id: CatalogModelId(FIXTURE_MODEL_ID.to_owned()),
                profile_id: FIXTURE_PROFILE_ID.to_owned(),
                configuration,
                execution_target: ExecutionTarget {
                    managed_node_id: SiteNodeId::for_test("development-node"),
                    accelerator_device_ids: vec!["0".to_owned()],
                },
            },
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");

    let runner = "runner-5441427ad44c87d0862f074f160f4685e86327a2f8a8b6b572d6ef0d";
    let launches = runtime.launches();
    let attached = launches[0]
        .spec
        .storage
        .iter()
        .map(|storage| (storage.namespace.as_str(), storage.key.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(attached.len(), 2);
    assert_eq!(attached[0], ("deployment", runner));
    assert_eq!(attached[1].0, "engine-artifact");
    assert_eq!(runtime.removed_storage(), []);

    facade.teardown(&handle_path).await.expect("teardown");

    let deployment_key = |kind| WorkloadStorageKey {
        kind,
        namespace: "deployment".to_owned(),
        key: runner.to_owned(),
    };
    let attached_deployment_keys = launches[0]
        .spec
        .storage
        .iter()
        .filter(|storage| storage.namespace == "deployment")
        .map(|storage| storage.storage_key())
        .collect::<Vec<_>>();
    assert_eq!(
        attached_deployment_keys,
        [deployment_key(WorkloadStorageKind::Cache)]
    );
    assert_eq!(
        runtime.removed_storage(),
        attached_deployment_keys,
        "teardown removes exactly the deployment-scoped keys launch attached"
    );

    // A repeated teardown of a removed handle removes nothing more.
    facade
        .teardown(&handle_path)
        .await
        .expect("repeat teardown");
    assert_eq!(runtime.removed_storage(), attached_deployment_keys);
    std::fs::remove_dir_all(cache_root).expect("cache cleanup");
}

#[tokio::test]
async fn every_persisted_launch_and_teardown_boundary_recovers_after_interruption() {
    for (index, state) in [
        DevelopmentOwnershipState::Prepared,
        DevelopmentOwnershipState::Creating,
        DevelopmentOwnershipState::Created,
        DevelopmentOwnershipState::Starting,
        DevelopmentOwnershipState::Started,
        DevelopmentOwnershipState::Running,
        DevelopmentOwnershipState::Stopping,
        DevelopmentOwnershipState::Removing,
        DevelopmentOwnershipState::Dirty,
    ]
    .into_iter()
    .enumerate()
    {
        let runtime = Arc::new(RecordingDevelopmentRuntime::default());
        let case = format!("recovery-{index}");
        let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), &case, true);
        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("launch");
        if state == DevelopmentOwnershipState::Prepared {
            *runtime.present.lock().expect("present") = false;
        }
        if matches!(
            state,
            DevelopmentOwnershipState::Created
                | DevelopmentOwnershipState::Starting
                | DevelopmentOwnershipState::Stopping
                | DevelopmentOwnershipState::Removing
        ) {
            *runtime.running.lock().expect("running") = false;
        }
        let mut transaction = OwnershipHandleFile::open(&handle_path).expect("open handle");
        let mut interrupted = transaction.handle().clone();
        let launch_key = telemetry::handle_launch_key(&interrupted);
        interrupted.state = state;
        interrupted.dirty_reason =
            (state == DevelopmentOwnershipState::Dirty).then(|| "interrupted".to_owned());
        if state == DevelopmentOwnershipState::Prepared {
            interrupted.workload_id = None;
            interrupted.runtime_process_id = None;
            interrupted.process_id = None;
        }
        transaction.replace(interrupted).expect("persist boundary");
        drop(transaction);

        let removed = facade
            .teardown(&handle_path)
            .await
            .expect("recover teardown");
        assert_eq!(removed.state, DevelopmentOwnershipState::Removed);
        assert_eq!(telemetry::handle_launch_key(&removed), launch_key);
        assert!(!*runtime.present.lock().expect("present"));
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}

#[tokio::test]
async fn live_process_custody_reproves_exact_identity_without_runtime_mutation() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) =
        direct_fixture(runtime.clone(), "live-process-custody", true);
    let launch = facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");

    let (identity, callback_identity) = facade
        .with_live_process(
            &handle_path,
            CancellationToken::new(),
            |identity| async move { identity },
        )
        .await
        .expect("live process custody");

    assert_eq!(callback_identity, identity);
    assert_eq!(identity.runtime_backend_id, launch.runtime_backend_id.0);
    assert_eq!(identity.workload_id, launch.workload_id);
    assert_eq!(identity.owner_id, launch.correlation.owner_id);
    assert_eq!(identity.generation, launch.correlation.reconcile_generation);
    assert_eq!(identity.runtime_process_id, launch.runtime_process_id);
    assert_eq!(identity.process_id, launch.process_id);
    assert_eq!(
        identity.launch_fingerprint,
        runtime.launches()[0].exact_intent_fingerprint()
    );
    assert_eq!(runtime.namespace_checks.load(Ordering::SeqCst), 3);
    assert_eq!(
        runtime.mutations.lock().expect("mutations").as_slice(),
        ["create", "start"]
    );

    facade.teardown(&handle_path).await.expect("cleanup");
    std::fs::remove_dir_all(root).expect("cleanup root");
}

#[tokio::test]
async fn live_process_custody_wait_is_cancellable() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) = direct_fixture(runtime, "live-process-cancel", true);
    let facade = Arc::new(facade);
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let first_facade = facade.clone();
    let first_handle = handle_path.clone();
    let first_entered = entered.clone();
    let first_release = release.clone();
    let first = tokio::spawn(async move {
        first_facade
            .with_live_process(
                &first_handle,
                CancellationToken::new(),
                move |_| async move {
                    first_entered.notify_one();
                    first_release.notified().await;
                },
            )
            .await
    });
    entered.notified().await;
    let cancellation = CancellationToken::new();
    let second_cancellation = cancellation.clone();
    let second_facade = facade.clone();
    let second_handle = handle_path.clone();
    let second = tokio::spawn(async move {
        second_facade
            .with_live_process(&second_handle, second_cancellation, |_| async move {
                panic!("cancelled custody must not invoke the operation");
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancellation.cancel();

    let error = tokio::time::timeout(Duration::from_secs(1), second)
        .await
        .expect("cancelled custody wait deadline")
        .expect("custody task")
        .expect_err("cancelled custody wait");

    assert!(matches!(
        error,
        DirectWorkloadTeardownError::OwnershipHandle(OwnershipHandleError::Cancelled)
    ));
    release.notify_one();
    first
        .await
        .expect("first custody task")
        .expect("first custody operation");
    facade.teardown(&handle_path).await.expect("cleanup");
    std::fs::remove_dir_all(root).expect("cleanup root");
}

#[tokio::test]
async fn live_process_custody_rejects_stale_or_nonrunning_handles_before_callback() {
    for case in ["stopped", "removed", "stale"] {
        let runtime = Arc::new(RecordingDevelopmentRuntime::default());
        let (facade, request, root, handle_path) = direct_fixture(
            runtime.clone(),
            &format!("live-process-before-{case}"),
            true,
        );
        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("launch");
        match case {
            "stopped" => *runtime.running.lock().expect("running") = false,
            "removed" => {
                facade
                    .teardown(&handle_path)
                    .await
                    .expect("remove workload");
            }
            "stale" => {
                let mut transaction = OwnershipHandleFile::open(&handle_path).expect("open handle");
                let mut stale = transaction.handle().clone();
                stale.generation += 1;
                transaction.replace(stale).expect("persist stale handle");
            }
            _ => unreachable!(),
        }
        let callback_count = Arc::new(AtomicUsize::new(0));
        let observed_callback_count = callback_count.clone();

        let error = facade
            .with_live_process(
                &handle_path,
                CancellationToken::new(),
                move |_| async move {
                    observed_callback_count.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await
            .expect_err("unusable workload handle");

        assert!(matches!(error, DirectWorkloadTeardownError::Dirty(_)));
        assert_eq!(callback_count.load(Ordering::SeqCst), 0);
        if case == "stopped" {
            facade.teardown(&handle_path).await.expect("cleanup");
        }
        std::fs::remove_dir_all(root).expect("cleanup root");
    }
}

#[tokio::test]
async fn live_process_custody_rejects_identity_changes_after_callback() {
    for case in [
        "removed",
        "workload",
        "generation",
        "container",
        "fingerprint",
        "process",
    ] {
        let runtime = Arc::new(RecordingDevelopmentRuntime::default());
        let (facade, request, root, handle_path) = direct_fixture(
            runtime.clone(),
            &format!("live-process-during-{case}"),
            true,
        );
        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("launch");
        let launch_fingerprint = runtime.launches()[0].exact_intent_fingerprint();
        let callback_runtime = runtime.clone();

        let error = facade
            .with_live_process(
                &handle_path,
                CancellationToken::new(),
                move |_| async move {
                    match case {
                        "removed" => *callback_runtime.present.lock().expect("present") = false,
                        "workload" => {
                            callback_runtime
                                .launches
                                .lock()
                                .expect("launches")
                                .last_mut()
                                .expect("launch")
                                .correlation
                                .owner_id = "replacement-owner".to_owned();
                        }
                        "generation" => {
                            callback_runtime
                                .launches
                                .lock()
                                .expect("launches")
                                .last_mut()
                                .expect("launch")
                                .correlation
                                .reconcile_generation += 1;
                        }
                        "container" | "fingerprint" | "process" => {
                            *callback_runtime
                                .process_override
                                .lock()
                                .expect("process override") = Some(DevelopmentProcessFacts {
                                runtime_process_id: if case == "container" {
                                    "replacement-container".to_owned()
                                } else {
                                    "sha256:development-container".to_owned()
                                },
                                process_id: Some(if case == "process" { 5252 } else { 4242 }),
                                launch_fingerprint: if case == "fingerprint" {
                                    "f".repeat(64)
                                } else {
                                    launch_fingerprint
                                },
                                command: None,
                                loopback_endpoints: Vec::new(),
                            });
                        }
                        _ => unreachable!(),
                    }
                },
            )
            .await
            .expect_err("changed identity");

        assert!(matches!(error, DirectWorkloadTeardownError::Dirty(_)));
        assert_eq!(
            runtime.mutations.lock().expect("mutations").as_slice(),
            ["create", "start"]
        );
        std::fs::remove_dir_all(root).expect("cleanup root");
    }
}

#[tokio::test]
async fn inspection_rejects_replaced_or_altered_live_runtime_evidence() {
    for case in ["workload", "container", "fingerprint"] {
        let runtime = Arc::new(RecordingDevelopmentRuntime::default());
        let (facade, request, root, handle_path) =
            direct_fixture(runtime.clone(), &format!("inspect-{case}"), true);
        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("launch");
        match case {
            "workload" => {
                runtime
                    .launches
                    .lock()
                    .expect("launches")
                    .last_mut()
                    .expect("launch")
                    .correlation
                    .owner_id = "replacement-owner".to_owned()
            }
            "container" => {
                *runtime.process_override.lock().expect("process override") =
                    Some(DevelopmentProcessFacts {
                        runtime_process_id: "replacement-container".to_owned(),
                        process_id: Some(4242),
                        launch_fingerprint: runtime.launches()[0].exact_intent_fingerprint(),
                        command: None,
                        loopback_endpoints: Vec::new(),
                    });
            }
            "fingerprint" => {
                *runtime.process_override.lock().expect("process override") =
                    Some(DevelopmentProcessFacts {
                        runtime_process_id: "sha256:development-container".to_owned(),
                        process_id: Some(4242),
                        launch_fingerprint: "f".repeat(64),
                        command: None,
                        loopback_endpoints: Vec::new(),
                    });
            }
            _ => unreachable!(),
        }

        assert!(matches!(
            facade.inspect_handle(&handle_path).await,
            Err(DirectWorkloadTeardownError::Dirty(_))
        ));
        assert_eq!(
            runtime.mutations.lock().expect("mutations").as_slice(),
            ["create", "start"]
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}

#[tokio::test]
async fn sigint_cancellation_never_adopts_a_preexisting_handle_or_workload() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) =
        direct_fixture(runtime.clone(), "preexisting-cancel", true);
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("preexisting launch");
    let (_, second_request, second_root, _) =
        direct_fixture(runtime.clone(), "preexisting-cancel-second", false);
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let progress = DevelopmentLaunchProgress::default();

    facade
        .launch(second_request, cancellation, progress.clone())
        .await
        .expect_err("cancelled preparation");

    assert!(!progress.ownership_established());
    assert_eq!(
        runtime.mutations.lock().expect("mutations").as_slice(),
        ["create", "start"]
    );
    let inspection = facade.inspect_handle(&handle_path).await.expect("inspect");
    assert_eq!(inspection.state, DevelopmentInspectionState::Running);
    facade.teardown(&handle_path).await.expect("cleanup");
    std::fs::remove_dir_all(root).expect("cleanup root");
    std::fs::remove_dir_all(second_root).expect("second cleanup root");
}

#[tokio::test]
async fn altered_launch_intent_never_mutates_runtime_during_teardown() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) =
        direct_fixture(runtime.clone(), "altered-launch", true);
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");
    runtime
        .launches
        .lock()
        .expect("launches")
        .first_mut()
        .expect("launch")
        .spec
        .arguments
        .push(dotcore_runtime::WorkloadValue::literal(
            "--foreign-argument",
        ));

    facade
        .teardown(&handle_path)
        .await
        .expect_err("altered launch intent");

    assert!(*runtime.present.lock().expect("present"));
    assert_eq!(
        runtime.mutations.lock().expect("mutations").as_slice(),
        ["create", "start"]
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn foreign_evidence_never_mutates_runtime() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), "altered", true);
    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("launch");
    let original = runtime
        .launches
        .lock()
        .expect("launches")
        .first()
        .cloned()
        .expect("launch");
    runtime
        .launches
        .lock()
        .expect("launches")
        .first_mut()
        .expect("launch")
        .correlation
        .owner_id = "foreign-owner".to_owned();

    facade
        .teardown(&handle_path)
        .await
        .expect_err("foreign evidence");

    assert!(*runtime.present.lock().expect("present"));
    assert_eq!(
        runtime.mutations.lock().expect("mutations").as_slice(),
        ["create", "start"]
    );
    *runtime.launches.lock().expect("launches") = vec![original];
    runtime.clear_failure();
    facade.teardown(&handle_path).await.expect("exact cleanup");
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[tokio::test]
async fn duplicate_replaced_and_altered_evidence_never_mutates_runtime() {
    for case in ["duplicate", "replaced", "altered"] {
        let runtime = Arc::new(RecordingDevelopmentRuntime::default());
        let (facade, request, root, handle_path) = direct_fixture(runtime.clone(), case, true);
        facade
            .launch(
                request,
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("launch");
        match case {
            "duplicate" => {
                let launch = runtime.launches().into_iter().next().expect("launch");
                runtime
                    .additional_observations
                    .lock()
                    .expect("additional observations")
                    .push(WorkloadObservation::Running(runtime.observed(&launch)));
            }
            "replaced" | "altered" => {
                let mut transaction = OwnershipHandleFile::open(&handle_path).expect("handle");
                let mut changed = transaction.handle().clone();
                if case == "replaced" {
                    changed.workload_id = Some("replacement-workload".to_owned());
                } else {
                    changed.runtime_process_id = Some("replacement-container".to_owned());
                }
                transaction.replace(changed).expect("changed evidence");
            }
            _ => unreachable!(),
        }

        facade
            .teardown(&handle_path)
            .await
            .expect_err("unsafe evidence");

        assert!(*runtime.present.lock().expect("present"));
        assert_eq!(
            runtime.mutations.lock().expect("mutations").as_slice(),
            ["create", "start"]
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}

#[test]
fn development_runtime_namespace_is_deterministic_and_cannot_embed_caller_identities() {
    let namespace = DevelopmentRuntimeNamespace::derive("experiment-one")
        .expect("development runtime namespace");

    assert_eq!(
        namespace.runtime_scope,
        "development-6aedcbb34d83dcf1611bb92f048869885b01538d68d95978"
    );
    assert_eq!(
        namespace
            .owner_id("site-controller-owner")
            .expect("development owner namespace"),
        "runner-42d75f8c80505a5fb49b8e1f1017efab0de8eff6b8760268c348e2fd"
    );
    assert!(!namespace.runtime_scope.contains("experiment-one"));
    assert!(
        !namespace
            .owner_id("site-controller-owner")
            .expect("development owner namespace")
            .contains("site-controller-owner")
    );
}

#[test]
fn development_runtime_namespace_rejects_unsafe_caller_identities() {
    for value in ["", "site_owner", "Site-owner", "site/owner"] {
        assert!(DevelopmentRuntimeNamespace::derive(value).is_err());
    }
    let namespace = DevelopmentRuntimeNamespace::derive("experiment-one")
        .expect("development runtime namespace");
    for value in ["", "site_owner", "Site-owner", "site/owner"] {
        assert!(namespace.owner_id(value).is_err());
    }
}

#[test]
fn direct_targets_match_device_model_classes_through_their_selected_devices() {
    let description =
        MachineDescription::simulated(&["gb10".to_owned()], "arm64").expect("simulated machine");
    let snapshot = description
        .render(&[], SystemTime::now())
        .expect("rendered snapshot");
    let gb10_class = Selector {
        accelerators: vec!["nvidia".to_owned()],
        memory_architecture: AcceleratorMemoryArchitecture::Unified as i32,
        device_models: vec!["NVIDIA GB10".to_owned()],
        ..Default::default()
    };
    let target = ExecutionTarget {
        managed_node_id: SiteNodeId::for_test("development-node"),
        accelerator_device_ids: vec!["nvidia.com/gpu=0".to_owned()],
    };

    let (site_target, inventory) = direct_target_capabilities(
        &target,
        model_runtime_binding::Adapter::DockerRuntime(Default::default()),
        description.platform().clone(),
        NodeAcceleratorObservation::from_hardware_snapshot("development-node", &snapshot, false),
        Timing::test().node_control.capability_max_age,
        real_time::wall_now(),
    );
    let selected =
        select_target_capabilities(&site_target, &inventory).expect("target capabilities");

    // The selected GPU's model reaches the target, so the device model class matches it.
    assert_eq!(selected.device_models, ["NVIDIA GB10"]);
    assert!(selector_matches(&gb10_class, &selected));
}

#[tokio::test]
async fn launch_preflight_rejects_unknown_and_wrongly_typed_model_options() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, mut request, _, _) = direct_fixture(runtime.clone(), "option-preflight", false);

    request.configuration.option_overrides = vec![ModelOptionValues {
        option_id: "vision".to_owned(),
        values: vec![ModelOptionParameterValue {
            parameter_id: "unknown".to_owned(),
            value: Some(ModelOptionValue::Boolean(false)),
        }],
    }];
    assert_eq!(
        facade
            .validate_local_launch_configuration(
                &request.model_id,
                &request.profile_id,
                &request.configuration,
                &request.execution_target,
            )
            .await
            .expect_err("unknown option parameter must reject")
            .to_string(),
        "could not resolve direct development launch: invalid model option values: deployment has invalid overrides for option \"vision\""
    );

    request.configuration.option_overrides[0].values[0] = ModelOptionParameterValue {
        parameter_id: "enabled".to_owned(),
        value: Some(ModelOptionValue::UnsignedInteger(1)),
    };
    assert_eq!(
        facade
            .validate_local_launch_configuration(
                &request.model_id,
                &request.profile_id,
                &request.configuration,
                &request.execution_target,
            )
            .await
            .expect_err("wrongly typed option parameter must reject")
            .to_string(),
        "could not resolve direct development launch: invalid model option values: deployment has invalid overrides for option \"vision\""
    );
    assert!(runtime.launches().is_empty());
}

#[tokio::test]
async fn launch_parameters_are_the_selected_engine_release_and_configuration_options() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, _, _) = direct_fixture(runtime.clone(), "launch-parameters", false);

    let parameters = facade
        .local_launch_parameters(
            &request.model_id,
            &request.profile_id,
            &request.configuration.model_artifact_binding_id,
            &request.execution_target,
        )
        .await
        .expect("launch parameters");

    assert_eq!(
        parameters
            .engine_parameters
            .iter()
            .map(|parameter| parameter.parameter_id.as_str())
            .collect::<Vec<_>>(),
        [
            "total-context",
            "context-per-request",
            "parallel-requests",
            "prompt-cache-memory-mib",
        ]
    );
    assert_eq!(
        parameters
            .options
            .iter()
            .map(|option| (
                option.option_id.as_str(),
                option
                    .parameters
                    .iter()
                    .map(|parameter| parameter.parameter_id.as_str())
                    .collect::<Vec<_>>(),
            ))
            .collect::<Vec<_>>(),
        [("vision", vec!["enabled"]), ("mtp", vec!["token-count"])]
    );
    assert!(runtime.launches().is_empty());
}

#[tokio::test]
async fn a_launch_records_the_memory_free_before_its_engine_starts() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (mut facade, request, _, handle_path) =
        direct_fixture(runtime.clone(), "free-before-start", true);
    facade.hardware = Arc::new(FixedHardware {
        snapshot: machine_snapshot(),
        ..FixedHardware::default()
    });

    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("direct development launch");

    let handle = OwnershipHandleFile::open(&handle_path).expect("handle");
    assert_eq!(
        handle.handle().launch_inputs.free_before_start,
        Some(PoolBytes {
            gpu_bytes: vec![30_000 * MIB],
            host_bytes: Some(41_000 * MIB),
        })
    );
    assert_eq!(runtime.launches().len(), 1);
}

#[tokio::test]
async fn a_launch_on_unreadable_hardware_leaves_free_memory_absent_and_still_starts() {
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let (facade, request, _, handle_path) =
        direct_fixture(runtime.clone(), "free-before-start-unread", true);

    facade
        .launch(
            request,
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("direct development launch");

    let handle = OwnershipHandleFile::open(&handle_path).expect("handle");
    assert_eq!(
        handle.handle().launch_inputs.free_before_start,
        Some(PoolBytes {
            gpu_bytes: Vec::new(),
            host_bytes: None,
        })
    );
    assert_eq!(runtime.launches().len(), 1);
}

fn direct_fixture(
    runtime: Arc<RecordingDevelopmentRuntime>,
    case: &str,
    seed_artifacts: bool,
) -> (
    DirectWorkloadFacade,
    DirectWorkloadLaunchRequest,
    PathBuf,
    PathBuf,
) {
    let catalog = development_catalog();
    let root = dotcore_domain::test_support::canonical_temp_dir().join(format!(
        "dotcore-direct-workload-{case}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).expect("fixture root");
    let artifacts = ArtifactManager::new(
        root.clone(),
        Some(Arc::new(RecordingOciPreparer::default())),
    )
    .expect("Artifact manager");
    let configuration = selected_configuration(&catalog);
    if seed_artifacts {
        seed_selected_artifacts(&catalog, &artifacts, &configuration);
    }
    let facade = DirectWorkloadFacade::new(
        catalog,
        artifacts,
        runtime,
        DevelopmentRuntimeNamespace::derive("experiment-one")
            .expect("development runtime namespace"),
    );
    let handle_path = root.join("ownership.json");
    let request = DirectWorkloadLaunchRequest {
        handle_path: handle_path.clone(),
        owner_id: "development-run-one".to_owned(),
        model_id: CatalogModelId(FIXTURE_MODEL_ID.to_owned()),
        profile_id: FIXTURE_PROFILE_ID.to_owned(),
        configuration,
        execution_target: ExecutionTarget {
            managed_node_id: SiteNodeId::for_test("development-node"),
            accelerator_device_ids: vec!["0".to_owned()],
        },
    };
    (facade, request, root, handle_path)
}

#[tokio::test]
async fn facade_pins_a_tag_only_engine_image_and_prepares_and_launches_by_its_image_id() {
    const IMAGE_ID: &str =
        "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    let reference = crate::model::engine::test_support::TAG_ONLY_ENGINE_REFERENCE;
    let catalog = || {
        crate::test_support::tag_only_engine_catalog()
            .with_test_model_artifact_digests_omitted("fixture-model")
    };
    let configuration = crate::test_support::local_model_configuration();
    let request = |cache_root: &std::path::Path| DirectWorkloadLaunchRequest {
        handle_path: cache_root.join("ownership.json"),
        owner_id: "development-run-one".to_owned(),
        model_id: CatalogModelId("fixture-model".to_owned()),
        profile_id: "fixture-profile".to_owned(),
        configuration: configuration.clone(),
        execution_target: ExecutionTarget {
            managed_node_id: SiteNodeId::for_test("development-node"),
            accelerator_device_ids: vec!["0".to_owned()],
        },
    };

    let cache_root = crate::test_support::canonical_tempdir().expect("cache root");
    let oci = Arc::new(RecordingOciPreparer::default());
    oci.local_images
        .lock()
        .expect("local images")
        .insert(reference.to_owned(), IMAGE_ID.to_owned());
    let artifacts = ArtifactManager::new(cache_root.path().to_path_buf(), Some(oci.clone()))
        .expect("Artifact manager");
    let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
        dotcore_domain::ExecutionPlatform::linux_amd64(),
    );
    let pinned = resolve_local_launch(
        &catalog(),
        &CatalogModelId("fixture-model".to_owned()),
        "fixture-profile",
        &configuration,
        &target,
        &inventory,
        Some(&crate::model::resolution::EngineLaunchIdentity {
            reference: reference.to_owned(),
            image_id: IMAGE_ID.to_owned(),
        }),
    )
    .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
    .and_then(|resolution| resolution.into_snapshot())
    .expect("pinned launch");
    let resolved = ResolvedModelLaunch::from_local_snapshot(&pinned).expect("resolved model");
    for path in artifacts
        .expected_model_paths(&resolved.artifacts)
        .expect("expected artifact paths")
        .artifacts
        .values()
    {
        std::fs::create_dir_all(path.parent().expect("artifact parent")).expect("artifact parent");
        std::fs::write(path, b"development artifact").expect("cached artifact");
    }
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let facade = DirectWorkloadFacade::new(
        catalog(),
        artifacts,
        runtime.clone(),
        DevelopmentRuntimeNamespace::derive("experiment-local-image")
            .expect("development runtime namespace"),
    );

    facade
        .launch(
            request(cache_root.path()),
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("direct development launch");

    assert_eq!(
        oci.requests(),
        [OciPreparationRequest {
            reference: IMAGE_ID.to_owned(),
            platform: OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "amd64".to_owned(),
                variant: None,
            },
            source: dotcore_artifact::OciPreparationSource::LocalImageId,
        }]
    );
    let launches = runtime.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].spec.executable.artifact.reference(), IMAGE_ID);

    let unbuilt_cache_root = crate::test_support::canonical_tempdir().expect("cache root");
    let unbuilt_runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let unbuilt = DirectWorkloadFacade::new(
        catalog(),
        ArtifactManager::new(
            unbuilt_cache_root.path().to_path_buf(),
            Some(Arc::new(RecordingOciPreparer::default())),
        )
        .expect("Artifact manager"),
        unbuilt_runtime.clone(),
        DevelopmentRuntimeNamespace::derive("experiment-unbuilt-image")
            .expect("development runtime namespace"),
    );

    let error = unbuilt
        .launch(
            request(unbuilt_cache_root.path()),
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect_err("tag names no local image");

    assert_eq!(
        error.to_string(),
        "could not prepare direct development engine artifact: tagged OCI image is not available in the local image store"
    );
    assert_eq!(unbuilt_runtime.launches().len(), 0);
}

#[tokio::test]
async fn facade_launches_a_strata_workload_with_a_generated_api_key() {
    use crate::model::engine::test_support::strata::{
        API_KEY_GENERATED_LENGTH, API_KEY_PARAMETER_ID, CATALOG_MODEL, catalog_engine_with_api_key,
        load_catalog,
    };

    let catalog = load_catalog(&catalog_engine_with_api_key(), CATALOG_MODEL)
        .expect("Strata catalog with an API key")
        .with_test_model_artifact_digests_omitted("fixture-strata-model");
    let model_id = CatalogModelId("fixture-strata-model".to_owned());
    let (binding, parameters) = catalog
        .local_defaults_for(
            &model_id,
            "strata-q4",
            &dotcore_catalog::EngineReleasePick::default(),
        )
        .expect("profile defaults");
    let configuration = LocalModelDeploymentConfiguration {
        model_artifact_binding_id: binding,
        engine_parameter_values: Some(parameters),
        ..Default::default()
    };
    let cache_root = crate::test_support::canonical_tempdir().expect("cache root");
    let artifacts = ArtifactManager::new(
        cache_root.path().to_path_buf(),
        Some(Arc::new(RecordingOciPreparer::default())),
    )
    .expect("Artifact manager");
    let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
        dotcore_domain::ExecutionPlatform::linux_amd64(),
    );
    let resolved = resolve_local_launch(
        &catalog,
        &model_id,
        "strata-q4",
        &configuration,
        &target,
        &inventory,
        None,
    )
    .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
    .and_then(|resolution| resolution.into_snapshot())
    .expect("resolved launch");
    let resolved = ResolvedModelLaunch::from_local_snapshot(&resolved).expect("resolved model");
    for path in artifacts
        .expected_model_paths(&resolved.artifacts)
        .expect("expected artifact paths")
        .artifacts
        .values()
    {
        std::fs::create_dir_all(path.parent().expect("artifact parent")).expect("artifact parent");
        std::fs::write(path, b"development artifact").expect("cached artifact");
    }
    let runtime = Arc::new(RecordingDevelopmentRuntime::default());
    let facade = DirectWorkloadFacade::new(
        catalog,
        artifacts,
        runtime.clone(),
        DevelopmentRuntimeNamespace::derive("experiment-strata-key")
            .expect("development runtime namespace"),
    );

    let facts = facade
        .launch(
            DirectWorkloadLaunchRequest {
                handle_path: cache_root.path().join("ownership.json"),
                owner_id: "development-run-one".to_owned(),
                model_id,
                profile_id: "strata-q4".to_owned(),
                configuration,
                execution_target: ExecutionTarget {
                    managed_node_id: SiteNodeId::for_test("development-node"),
                    accelerator_device_ids: vec!["0".to_owned()],
                },
            },
            CancellationToken::new(),
            DevelopmentLaunchProgress::default(),
        )
        .await
        .expect("direct development launch");

    assert_eq!(runtime.launches().len(), 1);
    let keys = facts
        .engine_parameter_values
        .values
        .iter()
        .filter(|value| value.parameter_id == API_KEY_PARAMETER_ID)
        .map(|value| value.value.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        [Some(EngineParameterValueKind::String(
            crate::test_support::sequential_secret(1, API_KEY_GENERATED_LENGTH as usize)
        ))]
    );
}

#[tokio::test]
async fn facade_pins_prepares_and_launches_a_docker_delivered_engine_of_its_own_system() {
    let (system, store_path) = crate::model::engine::test_support::nix::DOCKER_IMAGE_STORE_PATHS[0];
    for flake in [
        dotcore_domain::test_support::nix::locked_flake(),
        "self".to_owned(),
    ] {
        let catalog = || {
            crate::model::engine::test_support::nix::docker_delivered_engine_catalog(&flake)
                .with_test_model_artifact_digests_omitted("fixture-model")
        };
        let configuration = crate::test_support::local_model_configuration();
        let root = crate::test_support::canonical_tempdir().expect("fixture root");
        let images = dotcore_artifact::DockerImageFixture::new(root.path());
        images.add_image(store_path, "amd64");
        let (development_source, evaluator) =
            dotcore_artifact::FixedNixEvaluator::development_source(store_path);
        let artifacts = images.manager(system).with_nix_sources(development_source);
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );
        let mut pinned = resolve_local_launch(
            &catalog(),
            &CatalogModelId("fixture-model".to_owned()),
            "fixture-profile",
            &configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("resolved launch");
        pinned
            .engine_artifact
            .as_mut()
            .expect("engine artifact")
            .launch_identity = store_path.to_owned();
        let resolved = ResolvedModelLaunch::from_local_snapshot(&pinned).expect("resolved model");
        for path in artifacts
            .expected_model_paths(&resolved.artifacts)
            .expect("expected artifact paths")
            .artifacts
            .values()
        {
            std::fs::create_dir_all(path.parent().expect("artifact parent"))
                .expect("artifact parent");
            std::fs::write(path, b"development artifact").expect("cached artifact");
        }
        let runtime = Arc::new(RecordingDevelopmentRuntime::default());
        let facade = DirectWorkloadFacade::new(
            catalog(),
            artifacts,
            runtime.clone(),
            DevelopmentRuntimeNamespace::derive("experiment-docker-delivered")
                .expect("development runtime namespace"),
        );

        facade
            .launch(
                DirectWorkloadLaunchRequest {
                    handle_path: root.path().join("ownership.json"),
                    owner_id: "development-run-one".to_owned(),
                    model_id: CatalogModelId("fixture-model".to_owned()),
                    profile_id: "fixture-profile".to_owned(),
                    configuration: configuration.clone(),
                    execution_target: ExecutionTarget {
                        managed_node_id: SiteNodeId::for_test("development-node"),
                        accelerator_device_ids: vec!["0".to_owned()],
                    },
                },
                CancellationToken::new(),
                DevelopmentLaunchProgress::default(),
            )
            .await
            .expect("direct development launch");

        let launches = runtime.launches();
        assert_eq!(launches.len(), 1, "{flake}");
        assert_eq!(
            launches[0].spec.executable.artifact.reference(),
            dotcore_domain::nix::docker_launch_reference(store_path).expect("reference"),
            "{flake}"
        );
        assert_eq!(images.loader_runs(store_path), 1, "{flake}");
        assert_eq!(
            evaluator.evaluations(),
            usize::from(flake == "self"),
            "{flake}"
        );
    }
}

/// The snapshot records the catalog that declared the model and the master catalog revision.
#[test]
fn snapshot_records_the_catalog_source_and_revision() {
    const REVISION: &str = "0123456789abcdef0123456789abcdef01234567";
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixtures/development-catalog");
    let validator = crate::model::engine::declaration_validator();
    let master_root = tempfile::tempdir().expect("master root");
    let layer_root = tempfile::tempdir().expect("layer root");
    for directory in ["engine-lines", "engines", "hardware-classes", "models"] {
        std::fs::create_dir_all(master_root.path().join(directory)).expect("master directory");
        std::fs::create_dir_all(layer_root.path().join(directory)).expect("layer directory");
        for entry in std::fs::read_dir(fixture.join(directory)).expect("fixture directory") {
            let entry = entry.expect("fixture entry");
            let root = if directory == "models" {
                &layer_root
            } else {
                &master_root
            };
            std::fs::copy(
                entry.path(),
                root.path().join(directory).join(entry.file_name()),
            )
            .expect("fixture file");
        }
    }
    let configuration = selected_configuration(&development_catalog());
    let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
        dotcore_domain::ExecutionPlatform::linux_amd64(),
    );
    let stamp = |catalog: &Catalog| {
        let snapshot = resolve_local_launch(
            catalog,
            &CatalogModelId(FIXTURE_MODEL_ID.to_owned()),
            FIXTURE_PROFILE_ID,
            &configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("resolved launch");
        (
            ModelCatalogSource::try_from(snapshot.catalog_source).expect("known source"),
            snapshot.catalog_revision,
        )
    };

    let master = Catalog::load_with_policy(&fixture, OciArtifactPolicy::Development, validator)
        .expect("master catalog");
    let site = Catalog::load_sources_with_policy(
        master_root.path(),
        layer_root.path(),
        OciArtifactPolicy::Development,
        validator,
    )
    .expect("site catalog");
    let development =
        Catalog::load_development_sources(master_root.path(), layer_root.path(), validator)
            .expect("development catalog");

    assert_eq!(stamp(&master), (ModelCatalogSource::Master, None));
    assert_eq!(
        stamp(&master.with_revision(Some(REVISION.to_owned()))),
        (ModelCatalogSource::Master, Some(REVISION.to_owned()))
    );
    assert_eq!(stamp(&site), (ModelCatalogSource::Site, None));
    assert_eq!(stamp(&development), (ModelCatalogSource::Development, None));
}

/// Model and profile of the development fixture catalog: a llama.cpp model whose profile enables
/// vision and keeps the MTP draft on, so one launch materializes every mount and option.
const FIXTURE_MODEL_ID: &str = "fixture-vision-model";
const FIXTURE_PROFILE_ID: &str = "fixture-profile";

fn development_catalog() -> Catalog {
    Catalog::load_with_policy(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixtures/development-catalog"),
        OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("development fixture catalog")
    .with_test_model_artifact_digests_omitted(FIXTURE_MODEL_ID)
}

fn selected_configuration(catalog: &Catalog) -> LocalModelDeploymentConfiguration {
    let (binding, parameters) = catalog
        .local_defaults_for(
            &CatalogModelId(FIXTURE_MODEL_ID.to_owned()),
            FIXTURE_PROFILE_ID,
            &dotcore_catalog::EngineReleasePick::default(),
        )
        .expect("profile defaults");
    LocalModelDeploymentConfiguration {
        model_artifact_binding_id: binding,
        engine_parameter_values: Some(parameters),
        custom_argument_tokens: vec!["--seed".to_owned(), "7".to_owned()],
        option_overrides: Vec::new(),
        // The fixture target reports no memory, so there is no pool for full GPU to claim.
        memory_mode: Some(crate::inference::memory_mode::MemoryMode::ByContext.to_proto()),
        engine_release_id: String::new(),
    }
}

fn seed_selected_artifacts(
    catalog: &Catalog,
    artifacts: &ArtifactManager,
    configuration: &LocalModelDeploymentConfiguration,
) -> PreparedModelArtifacts {
    let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
        dotcore_domain::ExecutionPlatform::linux_amd64(),
    );
    let local = resolve_local_launch(
        catalog,
        &CatalogModelId(FIXTURE_MODEL_ID.to_owned()),
        FIXTURE_PROFILE_ID,
        configuration,
        &target,
        &inventory,
        None,
    )
    .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
    .and_then(|resolution| resolution.into_snapshot())
    .expect("resolved launch");
    let resolved = ResolvedModelLaunch::from_snapshot(&ModelDeploymentSnapshot {
        source: Some(model_deployment_snapshot::Source::Local(local)),
    })
    .expect("resolved model");
    let expected = artifacts
        .expected_model_paths(&resolved.artifacts)
        .expect("expected artifact paths");
    for path in expected.artifacts.values() {
        std::fs::create_dir_all(path.parent().expect("artifact parent")).expect("artifact parent");
        std::fs::write(path, b"development artifact").expect("cached artifact");
    }
    expected
}

/// Serves a llama.cpp loopback service, still loading or ready, whose properties give each slot
/// `slot_context` tokens, until the returned task is aborted.
async fn engine_server(ready: bool, slot_context: u64) -> (u16, tokio::task::JoinHandle<()>) {
    gated_engine_server(ready, slot_context, None).await
}

async fn gated_engine_server(
    ready: bool,
    slot_context: u64,
    ready_gate: Option<Arc<Notify>>,
) -> (u16, tokio::task::JoinHandle<()>) {
    engine_server_for(FIXTURE_MODEL_ID, ready, slot_context, ready_gate).await
}

async fn engine_server_for(
    model_id: &'static str,
    ready: bool,
    slot_context: u64,
    mut ready_gate: Option<Arc<Notify>>,
) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("loopback listener");
    let port = listener.local_addr().expect("listener address").port();
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.expect("engine request");
            let mut request = [0_u8; 1024];
            let read = stream.read(&mut request).await.unwrap_or_default();
            let request = String::from_utf8_lossy(&request[..read]);
            let path = request.split_whitespace().nth(1).unwrap_or_default();
            if path == "/health"
                && let Some(gate) = ready_gate.take()
            {
                gate.notified().await;
            }
            let (status, body) = match path {
                "/health" if ready => ("200 OK", r#"{"status":"ok"}"#.to_owned()),
                "/health" => (
                    "503 Service Unavailable",
                    r#"{"error":{"message":"Loading model"}}"#.to_owned(),
                ),
                "/v1/models" => (
                    "200 OK",
                    format!(r#"{{"object":"list","data":[{{"id":"{model_id}"}}]}}"#),
                ),
                // llama.cpp answers its properties before the model is loaded.
                _ => (
                    "200 OK",
                    format!(
                        r#"{{"default_generation_settings":{{"n_ctx":{slot_context}}},"total_slots":4}}"#
                    ),
                ),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("engine response");
        }
    });
    (port, server)
}

fn temporary_cache_root() -> PathBuf {
    dotcore_domain::test_support::canonical_temp_dir().join(format!(
        "dotcore-direct-workload-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("test")
    ))
}

#[derive(Default)]
struct RecordingOciPreparer {
    requests: Mutex<Vec<OciPreparationRequest>>,
    local_images: Mutex<std::collections::BTreeMap<String, String>>,
    identity_clock: Option<dotcore_domain::clock::VirtualClock>,
}

impl RecordingOciPreparer {
    fn requests(&self) -> Vec<OciPreparationRequest> {
        self.requests.lock().expect("OCI requests").clone()
    }
}

impl OciImagePreparer for RecordingOciPreparer {
    fn prepare(
        &self,
        request: OciPreparationRequest,
        _cancellation: CancellationToken,
        _: dotcore_artifact::StepOutput,
    ) -> OciPreparationFuture {
        self.requests.lock().expect("OCI requests").push(request);
        Box::pin(ready(Ok(())))
    }

    fn as_local_image_identity_resolver(
        &self,
    ) -> Option<&dyn dotcore_artifact::LocalImageIdentityResolver> {
        Some(self)
    }
}

impl dotcore_artifact::LocalImageIdentityResolver for RecordingOciPreparer {
    fn resolve_local_image_identity(
        &self,
        reference: String,
    ) -> dotcore_artifact::LocalImageIdentityResolutionFuture {
        let identity = self
            .local_images
            .lock()
            .expect("local images")
            .get(&reference)
            .cloned()
            .ok_or(dotcore_artifact::LocalImageIdentityResolutionError::LocalImageMissing);
        let clock = self.identity_clock.clone();
        Box::pin(async move {
            if let Some(clock) = clock {
                tokio::task::yield_now().await;
                clock.advance(Duration::from_micros(5_125));
            }
            identity
        })
    }
}

#[derive(Default)]
struct CreateGate {
    entered: Notify,
    release: Notify,
    returning: Notify,
}

#[derive(Default)]
struct RecordingDevelopmentRuntime {
    launches: Mutex<Vec<WorkloadLaunch>>,
    running: Mutex<bool>,
    present: Mutex<bool>,
    mutations: Mutex<Vec<&'static str>>,
    failure: Mutex<Option<&'static str>>,
    additional_observations: Mutex<Vec<WorkloadObservation>>,
    process_override: Mutex<Option<DevelopmentProcessFacts>>,
    create_gate: Mutex<Option<Arc<CreateGate>>>,
    native_launch_gates: Option<(CreateGate, CreateGate)>,
    namespace_checks: AtomicUsize,
    measurement_reads: AtomicUsize,
    reuse_measurement_pid_once: bool,
    measurement_changed: Notify,
    first_read_gate: Option<Mutex<std::sync::mpsc::Receiver<()>>>,
    measurement_bytes: Option<(Option<u64>, u64)>,
    first_measurement_host_bytes: Option<u64>,
    startup_log: Option<&'static str>,
    startup_log_at: Mutex<Option<SystemTime>>,
    host_process: Mutex<Option<dotcore_domain::host_process::HostProcessIdentity>>,
    cache_state: Mutex<Option<dotcore_proto::dotcore::telemetry::record::v1::EngineCacheState>>,
    removed_storage: Mutex<Vec<WorkloadStorageKey>>,
    /// Whether creating also starts the workload and reports its command, as a native runtime
    /// does.
    starts_on_create: bool,
    loopback_port: Option<u16>,
}

impl RecordingDevelopmentRuntime {
    /// The runtime's reports of the workload name this loopback port instead of the default one.
    fn listening_on(port: u16) -> Self {
        Self {
            loopback_port: Some(port),
            ..Self::default()
        }
    }

    fn port(&self) -> u16 {
        self.loopback_port.unwrap_or(49152)
    }

    fn observed(&self, workload: &WorkloadLaunch) -> ObservedWorkload {
        ObservedWorkload {
            host_process: self.host_process.lock().expect("host identity").clone(),
            ..observed_workload(workload, self.port())
        }
    }

    fn launches(&self) -> Vec<WorkloadLaunch> {
        self.launches.lock().expect("Runtime launches").clone()
    }

    fn starting_on_create() -> Self {
        Self {
            starts_on_create: true,
            ..Self::default()
        }
    }

    fn removed_storage(&self) -> Vec<WorkloadStorageKey> {
        self.removed_storage
            .lock()
            .expect("removed storage")
            .clone()
    }

    fn mutations(&self) -> Vec<&'static str> {
        self.mutations.lock().expect("mutations").clone()
    }

    fn fail_at(boundary: &'static str) -> Self {
        Self {
            failure: Mutex::new(Some(boundary)),
            ..Self::default()
        }
    }

    fn with_create_gate() -> Self {
        Self {
            create_gate: Mutex::new(Some(Arc::new(CreateGate::default()))),
            ..Self::default()
        }
    }

    fn create_gate(&self) -> Arc<CreateGate> {
        self.create_gate
            .lock()
            .expect("create gate")
            .clone()
            .expect("configured create gate")
    }

    fn clear_failure(&self) {
        self.failure.lock().expect("failure").take();
    }

    fn measurement_reading(&self) -> Option<dotcore_runtime::ProcessMemoryObservation> {
        let (host, footprint) = self.measurement_bytes?;
        if !*self.running.lock().expect("running") {
            return None;
        }
        let read = self.measurement_reads.fetch_add(1, Ordering::SeqCst);
        let reused = self.reuse_measurement_pid_once && read == 1;
        let host = if read == 0 {
            self.first_measurement_host_bytes.or(host)
        } else {
            host
        };
        self.measurement_changed.notify_one();
        if read == 0
            && let Some(gate) = &self.first_read_gate
        {
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(8));
        }
        Some(dotcore_runtime::ProcessMemoryObservation {
            observed_at: real_time::wall_now(),
            memory: if self.starts_on_create {
                dotcore_runtime::ProcessMemory::Available {
                    bytes: if reused { 99 * GIB } else { footprint },
                }
            } else {
                dotcore_runtime::ProcessMemory::NotReported
            },
            host: host.map_or(dotcore_runtime::HostMemory::NotMeasured, |bytes| {
                dotcore_runtime::HostMemory::ControlGroup { bytes }
            }),
            process: Some(HostProcessIdentity {
                managed_node_id: SiteNodeId::for_test("development-node"),
                process_id: 42,
                process_start_token: if reused { 2 } else { 1 },
            }),
        })
    }

    async fn wait_for_measurement_reads(&self, count: usize) {
        real_time::bound(Duration::from_secs(4), async {
            while self.measurement_reads.load(Ordering::SeqCst) < count {
                self.measurement_changed.notified().await;
            }
        })
        .await
        .expect("controlled memory reads");
    }
    fn injected_failure(&self, boundary: &str) -> Option<RuntimeBackendError> {
        (*self.failure.lock().expect("failure") == Some(boundary))
            .then(|| RuntimeBackendError::invalid_launch(format!("injected {boundary} failure")))
    }
}

impl RuntimeBackend for RecordingDevelopmentRuntime {
    fn backend_id(&self) -> RuntimeBackendId {
        RuntimeBackendId("runtime/docker".to_owned())
    }

    fn observe_process_memory<'a>(
        &'a self,
        _: &'a WorkloadId,
    ) -> RuntimeFuture<'a, dotcore_runtime::ProcessMemoryObservation> {
        Box::pin(ready(
            self.measurement_reading()
                .ok_or_else(RuntimeBackendError::workload_not_created),
        ))
    }

    fn read_workload_logs<'a>(
        &'a self,
        _: &'a WorkloadId,
        _: &'a RuntimeWorkloadLogQuery,
    ) -> dotcore_runtime::RuntimeLogFuture<'a, RuntimeLogHistory> {
        let Some(log) = self.startup_log else {
            return Box::pin(ready(
                Err(RuntimeBackendError::log_capability_unavailable()),
            ));
        };
        Box::pin(ready(Ok(RuntimeLogHistory {
            entries: vec![dotcore_runtime::RuntimeLogEntry {
                source: RuntimeLogSource {
                    name: "workload".to_owned(),
                    label: "workload".to_owned(),
                },
                timestamp: self.startup_log_at.lock().unwrap().expect("startup time"),
                stream: dotcore_runtime::RuntimeLogStreamKind::Stderr,
                content: log.as_bytes().to_vec(),
                truncated: false,
            }],
            has_older_output: false,
            candidate_budget_truncated: false,
        })))
    }

    fn storage_exists<'a>(&'a self, _: &'a WorkloadStorageKey) -> RuntimeFuture<'a, bool> {
        use dotcore_proto::dotcore::telemetry::record::v1::EngineCacheState;

        let state = *self.cache_state.lock().expect("cache state");
        Box::pin(ready(match state {
            Some(EngineCacheState::Existing) => Ok(true),
            None | Some(EngineCacheState::Cold) => Ok(false),
            _ => Err(RuntimeBackendError::invalid_launch("cache unreadable")),
        }))
    }

    fn remove_storage<'a>(&'a self, storage: &'a WorkloadStorageKey) -> RuntimeFuture<'a, ()> {
        if let Some(error) = self.injected_failure("remove-storage") {
            return Box::pin(ready(Err(error)));
        }
        self.removed_storage
            .lock()
            .expect("removed storage")
            .push(storage.clone());
        Box::pin(ready(Ok(())))
    }

    fn discover_workloads<'a>(&'a self) -> RuntimeFuture<'a, Vec<WorkloadObservation>> {
        if let Some(error) = self.injected_failure("discover") {
            return Box::pin(ready(Err(error)));
        }
        let present = *self.present.lock().expect("present");
        let running = *self.running.lock().expect("running");
        let observation = self
            .launches
            .lock()
            .expect("Runtime launches")
            .last()
            .map(|launch| self.observed(launch))
            .map(|observed| {
                if running {
                    WorkloadObservation::Running(observed)
                } else {
                    WorkloadObservation::stopped(observed)
                }
            });
        let mut observations = if present {
            vec![observation.expect("present workload has launch")]
        } else {
            Vec::new()
        };
        observations.extend(
            self.additional_observations
                .lock()
                .expect("additional observations")
                .clone(),
        );
        Box::pin(ready(Ok(observations)))
    }

    fn create_workload<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        self.launches
            .lock()
            .expect("Runtime launches")
            .push(workload.clone());
        let observed = self.observed(workload);
        Box::pin(ready(Ok(WorkloadObservation::Running(observed))))
    }

    fn start_workload<'a>(
        &'a self,
        _workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        self.mutations.lock().expect("mutations").push("start");
        *self.running.lock().expect("running") = true;
        if self.startup_log.is_some() {
            *self.startup_log_at.lock().unwrap() = Some(real_time::wall_now());
        }
        if let Some(error) = self.injected_failure("start") {
            return Box::pin(ready(Err(error)));
        }
        let launch = self
            .launches
            .lock()
            .expect("Runtime launches")
            .last()
            .cloned()
            .expect("created launch");
        Box::pin(ready(Ok(WorkloadObservation::Running(
            self.observed(&launch),
        ))))
    }

    fn inspect_workload<'a>(
        &'a self,
        _workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        let running = *self.running.lock().expect("running");
        let launch = self
            .launches
            .lock()
            .expect("Runtime launches")
            .last()
            .cloned()
            .expect("created launch");
        let observed = self.observed(&launch);
        Box::pin(ready(Ok(if running {
            WorkloadObservation::Running(observed)
        } else {
            WorkloadObservation::stopped(observed)
        })))
    }

    fn stop_workload<'a>(&'a self, _workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        self.mutations.lock().expect("mutations").push("stop");
        if let Some(error) = self.injected_failure("stop") {
            return Box::pin(ready(Err(error)));
        }
        *self.running.lock().expect("running") = false;
        Box::pin(ready(Ok(())))
    }

    fn remove_workload<'a>(&'a self, _workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        self.mutations.lock().expect("mutations").push("remove");
        if let Some(error) = self.injected_failure("remove") {
            return Box::pin(ready(Err(error)));
        }
        *self.present.lock().expect("present") = false;
        Box::pin(ready(Ok(())))
    }
}

impl DevelopmentRuntime for RecordingDevelopmentRuntime {
    fn measurement_processes(
        &self,
        _runtime_id: &str,
        root: HostProcessIdentity,
        rows: &mut AcceleratorProcessObservation,
    ) -> Option<BTreeSet<HostProcessIdentity>> {
        matches!(rows, AcceleratorProcessObservation::Observed(_)).then(|| BTreeSet::from([root]))
    }
    fn starts_on_create(&self) -> bool {
        self.starts_on_create
    }

    fn namespace_evidence_count<'a>(&'a self) -> RuntimeFuture<'a, usize> {
        self.namespace_checks.fetch_add(1, Ordering::SeqCst);
        let owned = usize::from(*self.present.lock().expect("present"));
        let additional = self
            .additional_observations
            .lock()
            .expect("additional observations")
            .len();
        Box::pin(ready(Ok(owned + additional)))
    }

    fn create<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
        mut observer: Option<&'a mut dyn dotcore_runtime::WorkloadStartObserver>,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(async move {
            self.mutations.lock().expect("mutations").push("create");
            let gate = self.create_gate.lock().expect("create gate").clone();
            let hold_running_create = self.starts_on_create && self.measurement_bytes.is_some();
            if !hold_running_create && let Some(gate) = &gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            if let Some((prepare, _)) = &self.native_launch_gates {
                prepare.entered.notify_one();
                prepare.release.notified().await;
            }
            if let Some(observer) = observer.as_mut() {
                observer.before_start();
            }
            if let Some((_, launch)) = &self.native_launch_gates {
                launch.entered.notify_one();
                launch.release.notified().await;
            }
            self.launches
                .lock()
                .expect("Runtime launches")
                .push(workload.clone());
            *self.running.lock().expect("running") = self.starts_on_create;
            *self.present.lock().expect("present") = true;
            if let Some(observer) = observer {
                observer.workload_registered(&self.observed(workload).workload_id);
            }
            if hold_running_create && let Some(gate) = &gate {
                gate.entered.notify_one();
                gate.release.notified().await;
                gate.returning.notify_one();
            }
            if let Some(error) = self.injected_failure("create") {
                return Err(error);
            }
            Ok(if self.starts_on_create {
                WorkloadObservation::Running(self.observed(workload))
            } else {
                WorkloadObservation::stopped(self.observed(workload))
            })
        })
    }

    fn observe_creating_memory<'a>(
        &'a self,
        correlation: &'a dotcore_runtime::WorkloadCorrelation,
        fingerprint: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Option<dotcore_runtime::ProcessMemoryObservation>>
    {
        let owned = self
            .launches
            .lock()
            .expect("launches")
            .last()
            .is_some_and(|launch| {
                &launch.correlation == correlation
                    && launch.exact_intent_fingerprint() == fingerprint
            });
        Box::pin(ready(owned.then(|| self.measurement_reading()).flatten()))
    }
    fn inspect_process<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, DevelopmentProcessFacts> {
        if let Some(error) = self.injected_failure("inspect") {
            return Box::pin(ready(Err(error)));
        }
        if let Some(process) = self
            .process_override
            .lock()
            .expect("process override")
            .clone()
        {
            return Box::pin(ready(Ok(process)));
        }
        assert!(workload_id.0.starts_with("dotcore_"));
        let running = *self.running.lock().expect("running");
        let launch_fingerprint = self
            .launches
            .lock()
            .expect("Runtime launches")
            .last()
            .expect("created launch")
            .exact_intent_fingerprint();
        Box::pin(ready(Ok(DevelopmentProcessFacts {
            runtime_process_id: "sha256:development-container".to_owned(),
            process_id: running.then_some(if self.measurement_bytes.is_some() {
                42
            } else {
                4242
            }),
            launch_fingerprint,
            command: self.starts_on_create.then(|| {
                vec![
                    "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-llama-cpp/bin/llama-server"
                        .to_owned(),
                    "--port".to_owned(),
                    "49152".to_owned(),
                ]
            }),
            loopback_endpoints: if running {
                vec![DevelopmentLoopbackEndpoint {
                    port_name: "http".to_owned(),
                    host: "127.0.0.1".to_owned(),
                    host_port: self.port(),
                }]
            } else {
                Vec::new()
            },
        })))
    }

    fn remove_namespace_network<'a>(&'a self) -> RuntimeFuture<'a, ()> {
        self.mutations
            .lock()
            .expect("mutations")
            .push("remove-network");
        Box::pin(ready(Ok(())))
    }
}

fn observed_workload(workload: &WorkloadLaunch, port: u16) -> ObservedWorkload {
    ObservedWorkload {
        workload_id: workload.correlation_workload_id(),
        correlation: workload.correlation.clone(),
        backend_id: RuntimeBackendId("runtime/docker".to_owned()),
        loopback_endpoints: vec![dotcore_runtime::LoopbackEndpoint {
            port_name: "http".to_owned(),
            host_port: port,
        }],
        services: vec![dotcore_runtime::WorkloadServiceBinding::loopback(
            workload.correlation_workload_id().0,
            "http",
            workload.correlation.reconcile_generation,
            dotcore_runtime::LoopbackEndpoint {
                port_name: "http".to_owned(),
                host_port: port,
            },
        )],
        host_process: None,
    }
}

trait CorrelationWorkloadId {
    fn correlation_workload_id(&self) -> WorkloadId;
}

impl CorrelationWorkloadId for WorkloadLaunch {
    fn correlation_workload_id(&self) -> WorkloadId {
        WorkloadId(format!(
            "dotcore_development-6aedcbb34d83dcf1611bb92f048869885b01538d68d95978_{}_{}",
            self.correlation.owner_id, self.correlation.reconcile_generation
        ))
    }
}

/// A machine whose hardware reads return a fixed snapshot and a series of memory samples, the last
/// one repeating. By default it reads nothing, as a machine whose hardware can't be read.
#[derive(Default)]
pub(super) struct FixedHardware {
    pub(super) snapshot: HardwareSnapshot,
    pub(super) samples: Mutex<std::collections::VecDeque<MemorySample>>,
}

impl HardwareSnapshotSource for FixedHardware {
    fn collect_snapshot(&self) -> HardwareSnapshot {
        self.snapshot.clone()
    }

    fn sample(&self) -> dotcore_domain::hardware_observation::HardwareSample {
        dotcore_domain::hardware_observation::HardwareSample::default()
    }

    fn sample_memory(&self) -> MemorySample {
        let mut samples = self.samples.lock().expect("samples");
        if samples.len() > 1 {
            return samples.pop_front().expect("a sample");
        }
        samples.front().cloned().unwrap_or_else(|| MemorySample {
            host: None,
            accelerators: Vec::new(),
            accelerator_processes: AcceleratorProcessObservation::Unavailable(
                dotcore_proto::dotcore::observation::v1::ObservationUnavailable::default(),
            ),
        })
    }
}

const MIB: u64 = 1024 * 1024;

/// A machine with 41,000 MiB of host memory available and 2,000 of 32,000 MiB used on its one GPU.
fn machine_snapshot() -> HardwareSnapshot {
    HardwareSnapshot {
        host: Some(HostObservation {
            result: Some(host_observation::Result::Facts(HostFacts {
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
                        memory_architecture: AcceleratorMemoryArchitecture::Dedicated.into(),
                        total_memory_bytes: Some(32_000 * MIB),
                        used_memory_bytes: Some(2_000 * MIB),
                        device_id: "GPU-a".to_owned(),
                        model: "Fixture GPU".to_owned(),
                        vendor_index: Some(0),
                        ..AcceleratorFacts::default()
                    }],
                },
            )),
        }],
        ..HardwareSnapshot::default()
    }
}

/// Readings of the workload `identity` names, root process 42 started at token 1, over `samples`,
/// with its container's held memory from `read_held_bytes`.
pub(super) fn readings_on(
    identity: &DevelopmentWorkloadProcessIdentity,
    unified: bool,
    samples: Vec<MemorySample>,
    read_held_bytes: fn(u32) -> anyhow::Result<u64>,
) -> MeasurementReadings {
    let gpu = dotcore_node_hardware::vram::VramGpuIdentity {
        index: 0,
        uuid: "GPU-a".to_owned(),
        name: "NVIDIA GPU".to_owned(),
        driver_version: "580.95".to_owned(),
        cuda_driver_version: 13_000,
        memory: if unified {
            dotcore_node_hardware::vram::VramGpuMemory::Unified {
                host_total_bytes: 64 * GIB,
                host_available_bytes: 24 * GIB,
            }
        } else {
            dotcore_node_hardware::vram::VramGpuMemory::Dedicated {
                total_bytes: 32 * GIB,
            }
        },
    };
    let count = samples.len();
    let mut readings = MeasurementReadings::from_parts(
        Arc::new(FixedHardware {
            samples: Mutex::new(samples.into()),
            ..FixedHardware::default()
        }),
        identity,
        Some(dotcore_domain::host_process::HostProcessIdentity {
            managed_node_id: SiteNodeId::for_test("development"),
            process_id: 42,
            process_start_token: 1,
        }),
        crate::hardware::memory_reading::HostScope::Separate,
        read_held_bytes,
    );
    for index in 0..count {
        readings.read(&gpu, Duration::from_millis(25 * index as u64));
    }
    readings
}

/// A memory sample of a 64 GiB host with `host_used` in use, and GPU `GPU-a` with `device_used`
/// in use and its process rows, each a process id, start token and bytes.
pub(super) fn memory_sample(
    host_used: u64,
    device_used: Option<u64>,
    rows: &[(u32, u64, u64)],
) -> MemorySample {
    MemorySample {
        host: Some(dotcore_domain::hardware_observation::HostMemorySample {
            total_bytes: 64 * GIB,
            available_bytes: 64 * GIB - host_used,
            cached_bytes: None,
        }),
        accelerators: vec![dotcore_domain::hardware_observation::AcceleratorSample {
            memory_total_bytes: device_used.map(|_| 32 * GIB),
            memory_used_bytes: device_used,
            ..dotcore_domain::hardware_observation::AcceleratorSample::new("GPU-a".to_owned())
        }],
        accelerator_processes: AcceleratorProcessObservation::Observed(vec![
            dotcore_domain::hardware_observation::AcceleratorVendorProcessObservation {
                vendor: dotcore_proto::dotcore::observation::v1::AcceleratorVendor::Nvidia,
                result:
                    dotcore_domain::hardware_observation::AcceleratorVendorProcessResult::Observed(
                        rows.iter()
                            .map(|&(process_id, process_start_token, bytes)| {
                                dotcore_domain::hardware_observation::ObservedAcceleratorProcess {
                                    device_id: "GPU-a".to_owned(),
                                    process_id,
                                    process_start_token,
                                    ancestors: Vec::new(),
                                    used_memory_bytes: Some(bytes),
                                }
                            })
                            .collect(),
                    ),
            },
        ]),
    }
}

pub(super) const GIB: u64 = 1024 * MIB;
