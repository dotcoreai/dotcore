use std::{
    collections::BTreeSet,
    fs,
    net::Ipv4Addr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use dotcore_catalog::{CatalogBuilder, OciArtifactPolicy};
use dotcore_domain::{
    clock::SystemClock,
    test_support::{
        oci::{ServiceArtifactOci as _, digest_artifact},
        tracing::{Record, capture_records_async},
    },
    timing::{ReconcileCadence, ReconcileOutcome, Timing},
};
use dotcore_proto::dotcore::application::{
    private::v1::ApplicationSecretAttachment, v1::ApplicationConfigurationAttachment,
};
use dotcore_proto::dotcore::{
    application::v1::{
        ApplicationDeploymentDeclaration, ApplicationDeploymentDesiredState,
        ApplicationDeploymentState, ApplicationEndpoint, ApplicationLifecycleState,
        ApplicationReadinessState, ApplicationServiceLifecycleState, ApplicationServiceObservation,
        ApplicationStorageAttachment, CreateApplicationDeploymentRequest,
        CurrentApplicationDeployment,
    },
    catalog::v1::{
        ApplicationConfigurationBinding, ApplicationDependencyCondition, ApplicationHttpReadiness,
        ApplicationInferenceRouteProjection, ApplicationSecretBinding, ApplicationSecretForm,
        ApplicationService, ApplicationServiceDependency, ApplicationServicePort,
        ApplicationServiceReadiness, StorageBinding, StorageEnvironmentVariable, StorageKind,
        StoragePlacement, application_configuration_binding, application_service_readiness,
    },
    deployment::v1::{ArtifactPreparationPolicy, ExactPlacement},
    site::v1::{
        ApplicationRuntimeBinding, DockerApplicationRuntimeAdapter, ExecutionTarget,
        application_runtime_binding, execution_target,
    },
};
use dotcore_runtime::{
    ObservedWorkloadGroup, RuntimeBackendError, WorkloadGroupId, WorkloadGroupObservation,
    WorkloadUnitName, WorkloadUnitState, test_support::exposed_environment,
};
use dotcore_site::store::InMemoryCurrentState;
use tokio::{io::AsyncWriteExt, sync::Notify};

use super::*;
use crate::application::ApplicationLifecycleController;
use crate::application::deployment_state::*;
use crate::application::realizer::launch::{configuration_attachments, secret_attachments};
use crate::application::realizer::launch::{deployment_data, workload_group_launch};
use crate::application::realizer::observation::{exact_owned_observation, stale_owned_group};
use crate::application::realizer::readiness::{awaits_readiness, primary_endpoint_ready};
use crate::application::realizer::reconciliation::validate_retained_target;
use crate::application::realizer::wait_for_observer_wakeup;
use crate::application::repository::{
    ApplicationDeclarationRepository, CurrentApplicationRepository,
};
use crate::application::test_support::*;
use crate::application::{
    ApplicationConfigurationSources, ApplicationControllerConfiguration,
    InferenceRouteResolutionError, RetainedTargetMismatch,
};
use crate::dispatch::application::{ApplicationRuntimeError, TargetWorkloadGroupObservation};
use dotcore_proto::dotcore::{application::v1::ApplicationDeploymentFailure, site::v1::Site};
use std::collections::BTreeMap;

#[tokio::test]
async fn application_artifact_verification_failure_fails_the_deployment_without_runtime_creation() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    desired
        .upsert(deployment(ApplicationDeploymentDesiredState::Present), 0)
        .expect("desired deployment");
    let runtime_calls = Arc::new(Mutex::new(Vec::new()));
    let preparer = Arc::new(FailingApplicationPreparer::default());
    let artifacts =
        dotcore_artifact::ArtifactManager::new(directory.join("artifacts"), Some(preparer.clone()))
            .expect("Artifact manager");
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            SelectiveCreateRuntime {
                failures: Arc::new(Mutex::new(BTreeSet::new())),
                missing_images: Arc::new(Mutex::new(BTreeSet::new())),
                taken_ports: Arc::new(Mutex::new(BTreeSet::new())),
                calls: Arc::clone(&runtime_calls),
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new_with_artifact_manager(
        test_catalog(),
        desired,
        current.clone(),
        runtimes.build(),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
        artifacts,
    )
    .expect("Apps controller");

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    assert_eq!(preparer.requests().len(), 1);
    assert_eq!(
        *runtime_calls.lock().expect("Runtime calls"),
        Vec::<String>::new()
    );
    let state = current.snapshot().expect("current state").deployments[0]
        .state
        .as_ref()
        .expect("failed state")
        .clone();
    assert_eq!(state.stage, "artifact-preparation");
    assert_eq!(
        state.lifecycle_state,
        ApplicationLifecycleState::Failed as i32
    );
    assert_eq!(state.steps, None);
    let failed_revision = current.snapshot().expect("current state").deployments[0].record_revision;
    assert_eq!(
        state.failure,
        Some(ApplicationDeploymentFailure {
            code: "ImageIdentityMismatch".to_owned(),
            message: "Application image did not match its pinned identity or this node's \
                      platform; pause and resume the deployment or deploy it again"
                .to_owned(),
            diagnostics: vec![
                "Stage: image preparation".to_owned(),
                "Service: web".to_owned(),
                "Cause: OCI image identity or platform did not match the deployment snapshot"
                    .to_owned(),
            ],
        })
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("later reconciliation");

    assert_eq!(
        preparer.requests().len(),
        1,
        "a mismatched image is not prepared again"
    );
    let later_record = current.snapshot().expect("current state").deployments[0].clone();
    assert_eq!(later_record.record_revision, failed_revision);
    assert_eq!(later_record.state, Some(state));
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn new_deployment_reports_preparing_image_then_starting_steps() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Present);
    desired
        .upsert(deployment.clone(), 0)
        .expect("desired deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let preparer = Arc::new(StateCapturingPreparer::new(current.clone()));
    let artifacts =
        dotcore_artifact::ArtifactManager::new(directory.join("artifacts"), Some(preparer.clone()))
            .expect("Artifact manager");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let controller = controller_with_runtime_and_artifacts(
        desired,
        current.clone(),
        PausedMatrixRuntime::with_recovery(
            Vec::new(),
            group_observation(&launch, [("web", WorkloadUnitState::Running)], false),
            Arc::clone(&calls),
            Arc::default(),
        ),
        artifacts,
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    let preparing = preparer.states();
    assert_eq!(preparing.len(), 1);
    assert_eq!(
        preparing[0].lifecycle_state,
        ApplicationLifecycleState::Preparing as i32
    );
    assert_eq!(preparing[0].stage, "preparing");
    assert_eq!(preparing[0].steps, Some(start_steps(0)));
    assert_eq!(*calls.lock().expect("Runtime calls"), ["create"]);
    let started = current.snapshot().expect("current state").deployments[0]
        .state
        .clone()
        .expect("started group state");
    assert_eq!(
        started.lifecycle_state,
        ApplicationLifecycleState::Starting as i32
    );
    assert_eq!(started.stage, ENDPOINT_NOT_ASSIGNED_STAGE);
    assert_eq!(started.steps, Some(start_steps(1)));
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn resumed_deployment_prepares_its_image_again_and_its_step_only_moves_forward() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Present);
    desired
        .upsert(deployment.clone(), 0)
        .expect("present desired deployment");
    // The record of the earlier start, paused at an older generation.
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(paused_state(None)),
                reconciled_lifecycle_generation: Some(deployment.lifecycle_generation - 1),
            },
            None,
        )
        .expect("paused record");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let preparer = Arc::new(StateCapturingPreparer::new(current.clone()));
    let artifacts =
        dotcore_artifact::ArtifactManager::new(directory.join("artifacts"), Some(preparer.clone()))
            .expect("Artifact manager");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let controller = controller_with_runtime_and_artifacts(
        desired,
        current.clone(),
        PausedMatrixRuntime::new(
            vec![group_observation(
                &launch,
                [("web", WorkloadUnitState::Stopped { exit_status: None })],
                false,
            )],
            Some(group_observation(
                &launch,
                [("web", WorkloadUnitState::Running)],
                false,
            )),
            Arc::clone(&calls),
        ),
        artifacts,
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    assert_eq!(*calls.lock().expect("Runtime calls"), ["start"]);
    let preparing = preparer.states();
    assert_eq!(preparing.len(), 1);
    assert_eq!(
        preparing[0].lifecycle_state,
        ApplicationLifecycleState::Preparing as i32
    );
    let record = current.snapshot().expect("current state").deployments[0].clone();
    assert_eq!(
        record.reconciled_lifecycle_generation,
        Some(deployment.lifecycle_generation)
    );
    let started = record.state.expect("started group state");
    assert_eq!(started.stage, ENDPOINT_NOT_ASSIGNED_STAGE);
    let observed =
        [&preparing[0], &started].map(|state| state.steps.as_ref().map(|steps| steps.current));
    assert_eq!(observed, [Some(0), Some(1)]);
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn a_unit_that_exits_during_startup_fails_the_deployment_once_with_its_exit_status_and_masked_output()
 {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let mut deployment = deployment(ApplicationDeploymentDesiredState::Present);
    let attachments = vec![ApplicationSecretAttachment {
        service_name: "web".to_owned(),
        binding_name: "secret".to_owned(),
        environment_variable: "WEBUI_SECRET".to_owned(),
        value: LAUNCH_SECRET_VALUE.to_owned(),
    }];
    deployment.configuration_attachments = vec![ApplicationConfigurationAttachment {
        service_name: "web".to_owned(),
        binding_name: "contact".to_owned(),
        environment_variable: "CONTACT".to_owned(),
        value: "admin@example.com".to_owned(),
    }];
    // A typed secret parameter and a generated one are both secret parameter values.
    let snapshot = deployment.snapshot.as_mut().expect("snapshot");
    snapshot
        .graph
        .as_mut()
        .expect("graph")
        .parameters
        .extend([secret_parameter("typed"), secret_parameter("generated")]);
    let parameters = [
        ("typed", "typed-password-1"),
        ("generated", "secret1xxxxxxxxxxxxxxxxxxxxxxxxx"),
    ]
    .map(|(id, value)| {
        dotcore_proto::dotcore::application::private::v1::ApplicationRedactionValue {
            parameter_id: id.into(),
            value: value.into(),
        }
    })
    .to_vec();
    desired
        .upsert_private(
            deployment.clone(),
            dotcore_proto::dotcore::site::manager::v1::ApplicationSecrets {
                deployment_id: deployment.application_deployment_id.clone(),
                parameters,
                attachments: attachments.clone(),
            },
            0,
        )
        .expect("present desired deployment");
    // This start already reached its starting step, as recorded before a node restart.
    let booting = with_start_steps(
        None,
        booting_state(unavailable_state(ENDPOINT_NOT_ASSIGNED_STAGE, None)),
    );
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(booting.clone()),
                reconciled_lifecycle_generation: Some(deployment.lifecycle_generation),
            },
            None,
        )
        .expect("booting record");
    let launch = workload_group_launch(
        &deployment,
        &attachments,
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let preparer = Arc::new(StateCapturingPreparer::new(current.clone()));
    let artifacts =
        dotcore_artifact::ArtifactManager::new(directory.join("artifacts"), Some(preparer.clone()))
            .expect("Artifact manager");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let output_lines = [
        "listening on 8080, data in /srv/app/data".to_owned(),
        "contact admin@example.com".to_owned(),
        format!(
            "fatal: rejected key {LAUNCH_SECRET_VALUE}, typed-password-1 and \
             secret1xxxxxxxxxxxxxxxxxxxxxxxxx"
        ),
    ];
    let controller = controller_with_runtime_and_artifacts(
        desired,
        current.clone(),
        PausedMatrixRuntime::new(
            vec![group_observation(
                &launch,
                [(
                    "web",
                    WorkloadUnitState::Stopped {
                        exit_status: Some(137),
                    },
                )],
                false,
            )],
            Some(group_observation(
                &launch,
                [("web", WorkloadUnitState::Running)],
                false,
            )),
            Arc::clone(&calls),
        )
        .with_output(&output_lines.each_ref().map(String::as_str)),
        artifacts,
    );

    // The first pass starts units this node process never ran; the second finds them exited
    // before the deployment was ready; the third leaves the failed deployment alone.
    for _ in 0..3 {
        controller
            .realizer
            .reconcile()
            .await
            .expect("reconciliation");
    }

    assert_eq!(*calls.lock().expect("Runtime calls"), ["start"]);
    assert_eq!(preparer.states(), [booting]);
    let failed = current.snapshot().expect("current state").deployments[0]
        .state
        .clone()
        .expect("failed state");
    assert_eq!(
        failed.lifecycle_state,
        ApplicationLifecycleState::Failed as i32
    );
    assert_eq!(failed.stage, GROUP_NOT_RUNNING_STAGE);
    assert_eq!(failed.steps, None);
    assert_eq!(
        failed.failure,
        Some(ApplicationDeploymentFailure {
            code: "StoppedDuringStartup".to_owned(),
            message: "Application stopped during startup; check its logs, then pause and resume \
                      it or deploy it again"
                .to_owned(),
            diagnostics: vec![
                "Stage: application startup".to_owned(),
                "Exit status: 137".to_owned(),
                "Service: web".to_owned(),
                "Output tail: listening on 8080, data in /srv/app/data\ncontact admin@example.com\nfatal: rejected key [REDACTED], [REDACTED] and [REDACTED]"
                    .to_owned(),
            ],
        })
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn controller_shutdown_cancels_stalled_application_preparation() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    desired
        .upsert(deployment(ApplicationDeploymentDesiredState::Present), 0)
        .expect("desired deployment");
    let preparer = Arc::new(StallingApplicationPreparer::default());
    let artifacts =
        dotcore_artifact::ArtifactManager::new(directory.join("artifacts"), Some(preparer.clone()))
            .expect("Artifact manager");
    let controller = controller_with_runtime_and_artifacts(
        desired,
        current,
        SelectiveCreateRuntime {
            failures: Arc::new(Mutex::new(BTreeSet::new())),
            missing_images: Arc::new(Mutex::new(BTreeSet::new())),
            taken_ports: Arc::new(Mutex::new(BTreeSet::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
        },
        artifacts,
    );
    let inner = Arc::clone(&controller.realizer);
    let reconciliation = tokio::spawn(async move { inner.reconcile().await });
    preparer.started.notified().await;

    drop(controller);

    tokio::time::timeout(Duration::from_secs(1), preparer.cancelled.notified())
        .await
        .expect("shutdown cancellation");
    reconciliation
        .await
        .expect("reconciliation task")
        .expect("cancelled reconciliation is observed");
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn observer_starts_once_and_each_desired_change_wakes_reconciliation() {
    let desired = TestApplicationDeclarationRepository::open(Path::new("."), "site-one")
        .expect("declaration repository");
    let runtime = ObserverRuntime::new();
    let controller = controller_with_runtime(
        desired.clone(),
        TestCurrentApplicationRepository::open(Path::new("."), "site-one")
            .expect("current repository"),
        runtime.clone(),
    );

    let initial = runtime.next_discovery();
    let first = controller.clone();
    let second = controller.clone();
    tokio::join!(async move { first.start_observer() }, async move {
        second.start_observer()
    });
    initial.await;
    controller.start_observer();
    tokio::task::yield_now().await;
    assert_eq!(runtime.discovery_count(), 1);

    let desired_wakeup = runtime.next_discovery();
    desired.listener().notify_one();
    desired_wakeup.await;
    assert_eq!(runtime.discovery_count(), 2);

    drop(controller);
}

#[tokio::test(start_paused = true)]
async fn observer_wakeup_waits_for_the_settled_cadence() {
    let desired = Notify::new();
    let schedule = Timing::production().application.reconcile;
    let mut cadence = ReconcileCadence::new(schedule);
    let mut wakeup = Box::pin(wait_for_observer_wakeup(
        &desired,
        &SystemClock,
        cadence.next_delay(ReconcileOutcome::Settled),
    ));

    assert_future_blocks(wakeup.as_mut()).await;

    tokio::time::advance(schedule.settled_interval - Duration::from_secs(1)).await;
    assert_future_blocks(wakeup.as_mut()).await;

    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(!wakeup.await);
}

#[tokio::test(start_paused = true)]
async fn observer_wakeup_retries_a_pending_endpoint_after_the_first_pending_delay() {
    let desired = Notify::new();
    let schedule = Timing::production().application.reconcile;
    let mut cadence = ReconcileCadence::new(schedule);
    let mut wakeup = Box::pin(wait_for_observer_wakeup(
        &desired,
        &SystemClock,
        cadence.next_delay(ReconcileOutcome::Pending),
    ));

    assert_future_blocks(wakeup.as_mut()).await;

    tokio::time::advance(schedule.pending.initial).await;
    assert!(!wakeup.await);
}

#[tokio::test(start_paused = true)]
async fn observer_wakeup_reports_an_intent_change() {
    let desired = Notify::new();
    desired.notify_one();

    assert!(wait_for_observer_wakeup(&desired, &SystemClock, Duration::from_secs(30)).await);
}

#[test]
fn only_a_booting_group_without_a_failure_awaits_readiness() {
    let endpoint = ApplicationEndpoint {
        url: "http://127.0.0.1:41000".to_owned(),
    };
    for stage in [
        GROUP_NOT_RUNNING_STAGE,
        ENDPOINT_NOT_ASSIGNED_STAGE,
        ENDPOINT_NOT_READY_STAGE,
    ] {
        let unavailable = unavailable_state(stage, Some(endpoint.clone()));
        assert!(awaits_readiness(&unavailable), "{stage}");
        assert!(
            awaits_readiness(&booting_state(unavailable.clone())),
            "{stage}"
        );

        let mut failed = unavailable;
        failed.failure = Some(ApplicationDeploymentFailure {
            code: "CreationFailed".to_owned(),
            message: "Application workload creation failed".to_owned(),
            diagnostics: Vec::new(),
        });
        assert!(!awaits_readiness(&failed), "{stage}");
    }

    let mut creation_failure = starting_state(None);
    creation_failure.failure = Some(ApplicationDeploymentFailure {
        code: "ImageMissing".to_owned(),
        message: "Application image is not available locally".to_owned(),
        diagnostics: Vec::new(),
    });
    assert!(!awaits_readiness(&creation_failure));
    assert!(!awaits_readiness(&unavailable_state(
        "Application runtime group is stale or inconclusive",
        None
    )));
    assert!(!awaits_readiness(&deployment_failure_state(
        "readiness-operation",
        None
    )));
}

#[tokio::test]
async fn observer_releases_controller_dependencies_after_the_final_handle_drops() {
    let desired = TestApplicationDeclarationRepository::open(Path::new("."), "site-one")
        .expect("declaration repository");
    let dropped = Arc::new(Notify::new());
    let runtime = ObserverRuntime::with_drop_probe(Arc::clone(&dropped));
    let discoveries = runtime.discovery_listener();
    let controller = controller_with_runtime(
        desired,
        TestCurrentApplicationRepository::open(Path::new("."), "site-one")
            .expect("current repository"),
        runtime,
    );

    let initial = discoveries.notified();
    controller.start_observer();
    initial.await;
    let released = dropped.notified();
    drop(controller);
    released.await;
}

#[tokio::test]
async fn paused_reconciliation_exhaustively_maps_exact_unit_states_without_unsafe_actions() {
    for (unit_state, lifecycle, stage, expected_calls) in [
        (
            WorkloadUnitState::Starting,
            ApplicationLifecycleState::Pausing,
            "pausing",
            vec!["stop"],
        ),
        (
            WorkloadUnitState::Running,
            ApplicationLifecycleState::Pausing,
            "pausing",
            vec!["stop"],
        ),
        (
            WorkloadUnitState::Stopping,
            ApplicationLifecycleState::Pausing,
            "pausing",
            Vec::new(),
        ),
        (
            WorkloadUnitState::Stopped { exit_status: None },
            ApplicationLifecycleState::Paused,
            "paused",
            Vec::new(),
        ),
        (
            WorkloadUnitState::Unavailable,
            ApplicationLifecycleState::Pausing,
            "pausing",
            vec!["stop"],
        ),
        (
            WorkloadUnitState::Absent,
            ApplicationLifecycleState::Unavailable,
            "Application runtime group is unavailable while paused",
            Vec::new(),
        ),
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let deployment = deployment(ApplicationDeploymentDesiredState::Paused);
        desired
            .upsert(deployment.clone(), 0)
            .expect("paused desired deployment");
        let launch = workload_group_launch(
            &deployment,
            &[],
            Ipv4Addr::LOCALHOST,
            test_inference_route_resolver().as_ref(),
        )
        .expect("launch");
        let observations = vec![group_observation(&launch, [("web", unit_state)], false)];
        let calls = Arc::new(Mutex::new(Vec::new()));
        let controller = controller_with_runtime(
            desired,
            current.clone(),
            PausedMatrixRuntime::new(observations, None, Arc::clone(&calls)),
        );

        controller
            .realizer
            .reconcile()
            .await
            .expect("reconciliation");

        let state = current.snapshot().expect("current state").deployments[0]
            .state
            .clone()
            .expect("reconstructed state");
        assert_suppressed(&state, lifecycle);
        assert_eq!(state.stage, stage);
        assert_eq!(*calls.lock().expect("Runtime calls"), expected_calls);
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn paused_reconciliation_stops_only_exact_owned_active_partial_or_stale_groups() {
    for (partial, stale, unit_state, lifecycle, expected_calls) in [
        (
            true,
            false,
            WorkloadUnitState::Running,
            ApplicationLifecycleState::Pausing,
            vec!["stop"],
        ),
        (
            true,
            false,
            WorkloadUnitState::Stopped { exit_status: None },
            ApplicationLifecycleState::Unavailable,
            Vec::new(),
        ),
        (
            true,
            false,
            WorkloadUnitState::Stopping,
            ApplicationLifecycleState::Pausing,
            Vec::new(),
        ),
        (
            true,
            false,
            WorkloadUnitState::Unavailable,
            ApplicationLifecycleState::Pausing,
            vec!["stop"],
        ),
        (
            true,
            false,
            WorkloadUnitState::Absent,
            ApplicationLifecycleState::Unavailable,
            Vec::new(),
        ),
        (
            false,
            true,
            WorkloadUnitState::Running,
            ApplicationLifecycleState::Pausing,
            vec!["stop"],
        ),
        (
            false,
            true,
            WorkloadUnitState::Stopped { exit_status: None },
            ApplicationLifecycleState::Unavailable,
            Vec::new(),
        ),
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let mut deployment = deployment(ApplicationDeploymentDesiredState::Paused);
        if partial {
            deployment
                .snapshot
                .as_mut()
                .expect("snapshot")
                .graph
                .as_mut()
                .expect("graph")
                .services
                .push(ApplicationService {
                    service_name: "node".to_owned(),
                    artifact: Some(digest_artifact(
                        Some("example.test"),
                        "node",
                        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        None,
                    )),
                    command: vec!["node".to_owned()],
                    ..Default::default()
                });
        }
        synchronize_service_selections(&mut deployment);
        desired
            .upsert(deployment.clone(), 0)
            .expect("paused desired deployment");
        let launch = workload_group_launch(
            &deployment,
            &[],
            Ipv4Addr::LOCALHOST,
            test_inference_route_resolver().as_ref(),
        )
        .expect("launch");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let controller = controller_with_runtime(
            desired,
            current.clone(),
            PausedMatrixRuntime::new(
                vec![group_observation(&launch, [("web", unit_state)], stale)],
                None,
                Arc::clone(&calls),
            ),
        );

        controller
            .realizer
            .reconcile()
            .await
            .expect("reconciliation");

        let state = current.snapshot().expect("current state").deployments[0]
            .state
            .clone()
            .expect("reconstructed state");
        assert_suppressed(&state, lifecycle);
        assert_eq!(*calls.lock().expect("Runtime calls"), expected_calls);
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn paused_unavailable_requires_a_later_conclusive_observation_before_paused() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Paused);
    desired
        .upsert(deployment.clone(), 0)
        .expect("paused desired deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let first_calls = Arc::new(Mutex::new(Vec::new()));
    let first = controller_with_runtime(
        desired.clone(),
        current.clone(),
        PausedMatrixRuntime::new(
            vec![group_observation(
                &launch,
                [("web", WorkloadUnitState::Unavailable)],
                false,
            )],
            None,
            Arc::clone(&first_calls),
        ),
    );

    first
        .realizer
        .reconcile()
        .await
        .expect("first reconciliation");

    let state = current.snapshot().expect("first current state").deployments[0]
        .state
        .clone()
        .expect("first state");
    assert_suppressed(&state, ApplicationLifecycleState::Pausing);
    assert_eq!(*first_calls.lock().expect("first runtime calls"), ["stop"]);
    drop(first);

    let second_calls = Arc::new(Mutex::new(Vec::new()));
    let second = controller_with_runtime(
        desired,
        current.clone(),
        PausedMatrixRuntime::new(
            vec![group_observation(
                &launch,
                [("web", WorkloadUnitState::Stopped { exit_status: None })],
                false,
            )],
            None,
            Arc::clone(&second_calls),
        ),
    );

    second
        .realizer
        .reconcile()
        .await
        .expect("later reconciliation");

    let state = current.snapshot().expect("later current state").deployments[0]
        .state
        .clone()
        .expect("later state");
    assert_suppressed(&state, ApplicationLifecycleState::Paused);
    assert!(second_calls.lock().expect("later runtime calls").is_empty());
    drop(second);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn paused_partial_unavailable_remains_pausing_until_no_verified_active_or_unavailable_unit() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let mut deployment = deployment(ApplicationDeploymentDesiredState::Paused);
    deployment
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services
        .push(ApplicationService {
            service_name: "node".to_owned(),
            artifact: Some(digest_artifact(
                Some("example.test"),
                "node",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                None,
            )),
            command: vec!["node".to_owned()],
            ..Default::default()
        });
    synchronize_service_selections(&mut deployment);
    desired
        .upsert(deployment.clone(), 0)
        .expect("paused desired deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let first_calls = Arc::new(Mutex::new(Vec::new()));
    let first = controller_with_runtime(
        desired.clone(),
        current.clone(),
        PausedMatrixRuntime::new(
            vec![group_observation(
                &launch,
                [("web", WorkloadUnitState::Unavailable)],
                false,
            )],
            None,
            Arc::clone(&first_calls),
        ),
    );

    first
        .realizer
        .reconcile()
        .await
        .expect("first reconciliation");

    let state = current.snapshot().expect("first current state").deployments[0]
        .state
        .clone()
        .expect("first state");
    assert_suppressed(&state, ApplicationLifecycleState::Pausing);
    assert_eq!(*first_calls.lock().expect("first runtime calls"), ["stop"]);
    drop(first);

    let second_calls = Arc::new(Mutex::new(Vec::new()));
    let second = controller_with_runtime(
        desired,
        current.clone(),
        PausedMatrixRuntime::new(
            vec![group_observation(
                &launch,
                [("web", WorkloadUnitState::Stopped { exit_status: None })],
                false,
            )],
            None,
            Arc::clone(&second_calls),
        ),
    );

    second
        .realizer
        .reconcile()
        .await
        .expect("later reconciliation");

    let state = current.snapshot().expect("later current state").deployments[0]
        .state
        .clone()
        .expect("later state");
    assert_suppressed(&state, ApplicationLifecycleState::Unavailable);
    assert_eq!(
        state.stage,
        "Application runtime group is unavailable while paused"
    );
    assert!(second_calls.lock().expect("later runtime calls").is_empty());
    drop(second);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn repeated_paused_reconciliation_only_retries_the_idempotent_group_stop() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Paused);
    desired
        .upsert(deployment.clone(), 0)
        .expect("paused desired deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let controller = controller_with_runtime(
        desired,
        current.clone(),
        PausedMatrixRuntime::new(
            vec![group_observation(
                &launch,
                [("web", WorkloadUnitState::Running)],
                false,
            )],
            None,
            Arc::clone(&calls),
        ),
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("first reconciliation");
    controller
        .realizer
        .reconcile()
        .await
        .expect("repeat reconciliation");

    assert_eq!(*calls.lock().expect("Runtime calls"), ["stop", "stop"]);
    let state = current.snapshot().expect("current state").deployments[0]
        .state
        .clone()
        .expect("repeated state");
    assert_suppressed(&state, ApplicationLifecycleState::Pausing);
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn unchanged_reconciliation_keeps_timestamps_and_skips_the_current_state_write() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Paused);
    desired
        .upsert(deployment.clone(), 0)
        .expect("paused desired deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let controller = controller_with_runtime(
        desired,
        current.clone(),
        PausedMatrixRuntime::new(
            vec![group_observation(
                &launch,
                [("web", WorkloadUnitState::Stopped { exit_status: None })],
                false,
            )],
            None,
            Arc::new(Mutex::new(Vec::new())),
        ),
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("first reconciliation");
    let first = current.snapshot().expect("first snapshot").deployments[0].clone();
    assert_eq!(
        first.state.as_ref().map(|state| state.lifecycle_state),
        Some(ApplicationLifecycleState::Paused as i32)
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    controller
        .realizer
        .reconcile()
        .await
        .expect("repeat reconciliation");

    let repeated = current.snapshot().expect("repeat snapshot").deployments[0].clone();
    assert_eq!(repeated, first);
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn paused_reconciliation_reports_unsafe_ownership_evidence_without_runtime_mutation() {
    let directory = test_directory();
    let deployment = deployment(ApplicationDeploymentDesiredState::Paused);
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let backend_id = dotcore_runtime::RuntimeBackendId("runtime/paused-matrix-test".to_owned());
    let foreign = WorkloadGroupObservation::Observed(ObservedWorkloadGroup {
        correlation: dotcore_runtime::WorkloadCorrelation {
            owner_id: "foreign-deployment".to_owned(),
            reconcile_generation: launch.correlation.reconcile_generation,
        },
        ..observed_group(
            &launch,
            [("web", WorkloadUnitState::Running)],
            backend_id.clone(),
        )
    });
    let mut mismatched_correlation = observed_group(
        &launch,
        [("web", WorkloadUnitState::Running)],
        backend_id.clone(),
    );
    mismatched_correlation.correlation.reconcile_generation += 1;
    let mut mismatched_group_id = observed_group(
        &launch,
        [("web", WorkloadUnitState::Running)],
        backend_id.clone(),
    );
    mismatched_group_id.group_id = WorkloadGroupId("other-group".to_owned());
    let mut mismatched_backend = observed_group(
        &launch,
        [("web", WorkloadUnitState::Running)],
        backend_id.clone(),
    );
    mismatched_backend.backend_id = dotcore_runtime::RuntimeBackendId("runtime/foreign".to_owned());
    let mut unexpected_unit = observed_group(
        &launch,
        [("unexpected", WorkloadUnitState::Running)],
        backend_id.clone(),
    );
    unexpected_unit.units.insert(
        WorkloadUnitName("web".to_owned()),
        dotcore_runtime::WorkloadUnitObservation {
            state: WorkloadUnitState::Running,
            ready_launch_gate: None,
            host_process: None,
        },
    );
    let observations = vec![
        (
            Vec::new(),
            "Application runtime group is unavailable while paused",
        ),
        (
            vec![WorkloadGroupObservation::Absent {
                group_id: launch.group_id.clone(),
                correlation: launch.correlation.clone(),
                backend_id: backend_id.clone(),
            }],
            "Application runtime group is unavailable while paused",
        ),
        (vec![foreign], "runtime-ownership"),
        (
            vec![WorkloadGroupObservation::Observed(mismatched_group_id)],
            "runtime-ownership",
        ),
        (
            vec![WorkloadGroupObservation::Observed(mismatched_correlation)],
            "runtime-ownership",
        ),
        (
            vec![WorkloadGroupObservation::Observed(mismatched_backend)],
            "runtime-ownership",
        ),
        (
            vec![WorkloadGroupObservation::Observed(unexpected_unit)],
            "runtime-ownership",
        ),
        (
            vec![
                group_observation(&launch, [("web", WorkloadUnitState::Running)], false),
                group_observation(&launch, [("web", WorkloadUnitState::Running)], false),
            ],
            "runtime-ownership",
        ),
    ];

    for (observations, expected_stage) in observations {
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        desired
            .upsert(deployment.clone(), 0)
            .expect("paused desired deployment");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let controller = controller_with_runtime(
            desired,
            current.clone(),
            PausedMatrixRuntime::new(observations, None, Arc::clone(&calls)),
        );

        controller
            .realizer
            .reconcile()
            .await
            .expect("reconciliation");

        let state = current.snapshot().expect("current state").deployments[0]
            .state
            .clone()
            .expect("safe state reconstruction");
        assert_suppressed(&state, ApplicationLifecycleState::Unavailable);
        assert_eq!(state.stage, expected_stage);
        assert!(calls.lock().expect("Runtime calls").is_empty());
        drop(controller);
    }
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn paused_reconciliation_rehydrates_unknown_discovery_through_inspection() {
    let deployment = deployment(ApplicationDeploymentDesiredState::Paused);
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let backend_id = dotcore_runtime::RuntimeBackendId("runtime/paused-matrix-test".to_owned());
    let unknown = WorkloadGroupObservation::Unknown {
        group_id: launch.group_id.clone(),
        backend_id,
    };
    let cases = [
        (
            Some(group_observation(
                &launch,
                [("web", WorkloadUnitState::Stopped { exit_status: None })],
                false,
            )),
            ApplicationLifecycleState::Paused,
            "paused",
            vec!["inspect"],
        ),
        (
            Some(group_observation(
                &launch,
                [("web", WorkloadUnitState::Running)],
                false,
            )),
            ApplicationLifecycleState::Pausing,
            "pausing",
            vec!["inspect", "stop"],
        ),
        (
            Some(unknown.clone()),
            ApplicationLifecycleState::Unavailable,
            "Application runtime group ownership is unverified while paused",
            vec!["inspect"],
        ),
        (
            None,
            ApplicationLifecycleState::Unavailable,
            "runtime-inspection",
            vec!["inspect"],
        ),
    ];

    for (inspection, lifecycle, stage, expected_calls) in cases {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        desired
            .upsert(deployment.clone(), 0)
            .expect("paused desired deployment");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let runtime = PausedMatrixRuntime::new(vec![unknown.clone()], None, Arc::clone(&calls));
        let runtime = match inspection {
            Some(inspection) => runtime.with_inspection(inspection),
            None => runtime,
        };
        let controller = controller_with_runtime(desired, current.clone(), runtime);

        controller
            .realizer
            .reconcile()
            .await
            .expect("reconciliation");

        let state = current.snapshot().expect("current state").deployments[0]
            .state
            .clone()
            .expect("paused state");
        assert_suppressed(&state, lifecycle);
        assert_eq!(state.stage, stage);
        assert_eq!(*calls.lock().expect("Runtime calls"), expected_calls);
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn resume_starts_only_the_complete_retained_group_and_present_recovers_drift() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Present);
    desired
        .upsert(deployment.clone(), 0)
        .expect("present desired deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let preparer = Arc::new(RecordingApplicationPreparer {
        requests: Mutex::new(Vec::new()),
        calls: Arc::clone(&calls),
    });
    let artifacts =
        dotcore_artifact::ArtifactManager::new(directory.join("artifacts"), Some(preparer.clone()))
            .expect("Artifact manager");
    let controller = controller_with_runtime_and_artifacts(
        desired,
        current.clone(),
        PausedMatrixRuntime::new(
            vec![group_observation(
                &launch,
                [("web", WorkloadUnitState::Stopped { exit_status: None })],
                false,
            )],
            Some(group_observation(
                &launch,
                [("web", WorkloadUnitState::Running)],
                false,
            )),
            Arc::clone(&calls),
        ),
        artifacts,
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    assert_eq!(*calls.lock().expect("Runtime calls"), ["prepare", "start"]);
    assert_eq!(
        preparer.requests.lock().expect("OCI requests").as_slice(),
        [dotcore_artifact::OciPreparationRequest {
            reference: format!("example.test/open-webui@sha256:{}", "a".repeat(64)),
            platform: dotcore_artifact::OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "amd64".to_owned(),
                variant: None,
            },
            source: dotcore_artifact::OciPreparationSource::ImmutableRemote,
        }]
    );
    let state = current.snapshot().expect("current state").deployments[0]
        .state
        .clone()
        .expect("started group state");
    assert_eq!(
        state.lifecycle_state,
        ApplicationLifecycleState::Starting as i32
    );
    assert_eq!(
        state.stage,
        "Application primary endpoint is not assigned on the configured host"
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn present_recovery_replaces_stale_groups_only_after_resume_changes_desired_intent() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Present);
    desired
        .upsert(deployment.clone(), 0)
        .expect("present desired deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let controller = controller_with_runtime(
        desired,
        current.clone(),
        PausedMatrixRuntime::with_recovery(
            vec![group_observation(
                &launch,
                [("web", WorkloadUnitState::Stopped { exit_status: None })],
                true,
            )],
            group_observation(&launch, [("web", WorkloadUnitState::Running)], false),
            Arc::clone(&calls),
            Arc::new(Mutex::new(Vec::new())),
        ),
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    assert_eq!(*calls.lock().expect("Runtime calls"), ["remove", "create"]);
    let state = current.snapshot().expect("current state").deployments[0]
        .state
        .clone()
        .expect("recovered group state");
    assert_eq!(
        state.lifecycle_state,
        ApplicationLifecycleState::Starting as i32
    );
    assert_eq!(
        state.stage,
        "Application primary endpoint is not assigned on the configured host"
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[test]
fn launch_keys_each_storage_attachment_by_its_retained_placement() {
    let mut deployment = deployment(ApplicationDeploymentDesiredState::Present);
    let web = &mut deployment
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0];
    web.storage_bindings = vec![
        StorageBinding {
            binding_name: "data".to_owned(),
            display_name: "data storage".to_owned(),
            description: "Holds the data files.".to_owned(),
            mount_path: "/data".to_owned(),
            kind: StorageKind::Data as i32,
            placements: vec![StoragePlacement::Deployment as i32],
            environment: Vec::new(),
        },
        StorageBinding {
            binding_name: "models".to_owned(),
            display_name: "models storage".to_owned(),
            description: "Holds the models files.".to_owned(),
            mount_path: "/data/models".to_owned(),
            kind: StorageKind::Data as i32,
            placements: vec![
                StoragePlacement::Application as i32,
                StoragePlacement::Deployment as i32,
            ],
            environment: vec![StorageEnvironmentVariable {
                name: "MODELS_DIR".to_owned(),
                relative_path: "checkpoints".to_owned(),
            }],
        },
    ];
    deployment.storage_attachments = [
        ("data", StoragePlacement::Deployment),
        ("models", StoragePlacement::Application),
    ]
    .map(|(binding, placement)| ApplicationStorageAttachment {
        service_name: "web".to_owned(),
        binding_name: binding.to_owned(),
        storage_name: format!("web-{binding}"),
        placement: placement as i32,
    })
    .to_vec();

    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");

    let web = &launch.units[&WorkloadUnitName("web".to_owned())];
    assert_eq!(
        web.storage,
        [
            dotcore_runtime::WorkloadStorageAttachment {
                name: "web-data".to_owned(),
                destination: "/data".to_owned(),
                kind: dotcore_runtime::WorkloadStorageKind::Data,
                namespace: "deployment".to_owned(),
                key: "open-webui-1".to_owned(),
                read_only: false,
                expires_when_unused: false,
            },
            dotcore_runtime::WorkloadStorageAttachment {
                name: "web-models".to_owned(),
                destination: "/data/models".to_owned(),
                kind: dotcore_runtime::WorkloadStorageKind::Data,
                namespace: "application".to_owned(),
                key: "open-webui".to_owned(),
                read_only: false,
                expires_when_unused: true,
            },
        ]
    );
    assert_eq!(
        exposed_environment(web)
            .get("MODELS_DIR")
            .map(String::as_str),
        Some("/data/models/checkpoints")
    );
    // Teardown removes exactly the deployment-placed storage the launch attached.
    assert_eq!(web.storage[0].storage_key(), deployment_data(&deployment));

    // The same binding placed with the deployment lands in the deployment's own folder.
    deployment.storage_attachments[1].placement = StoragePlacement::Deployment as i32;
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let models = &launch.units[&WorkloadUnitName("web".to_owned())].storage[1];
    assert_eq!(
        (
            models.namespace.as_str(),
            models.key.as_str(),
            models.expires_when_unused
        ),
        ("deployment", "open-webui-1", false)
    );
    assert_eq!(models.storage_key(), deployment_data(&deployment));
}

#[test]
fn master_catalog_comfyui_launch_attaches_deployment_data_and_shared_models() {
    let catalog = dotcore_catalog::Catalog::load_with_policy(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog"),
        OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("master catalog");
    let comfyui = catalog
        .list_application_releases()
        .into_iter()
        .find(|application| application.application_id == "comfyui")
        .expect("comfyui application");
    let mut deployment = deployment(ApplicationDeploymentDesiredState::Present);
    deployment.application_deployment_id = "comfyui-1".to_owned();
    deployment.snapshot = Some(resolved_snapshot(comfyui.clone()));
    // The launch needs an image it can pin; the storage bindings under test stay the catalog's.
    deployment
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0]
        .artifact = application().graph.expect("graph").services[0]
        .artifact
        .clone();
    synchronize_service_selections(&mut deployment);
    deployment
        .snapshot
        .as_mut()
        .expect("snapshot")
        .parameter_values = vec![string_parameter("vram-mode", "auto")];
    deployment.configuration_attachments = vec![ApplicationConfigurationAttachment {
        service_name: "comfyui".to_owned(),
        binding_name: "vram-mode".to_owned(),
        environment_variable: "COMFYUI_VRAM_MODE".to_owned(),
        value: "auto".to_owned(),
    }];
    deployment.storage_attachments =
        crate::application::realizer::launch::storage_attachments(&comfyui, &[])
            .expect("attachments");

    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");

    assert_eq!(
        launch.units[&WorkloadUnitName("comfyui".to_owned())].storage,
        [
            dotcore_runtime::WorkloadStorageAttachment {
                name: "comfyui-data".to_owned(),
                destination: "/data".to_owned(),
                kind: dotcore_runtime::WorkloadStorageKind::Data,
                namespace: "deployment".to_owned(),
                key: "comfyui-1".to_owned(),
                read_only: false,
                expires_when_unused: false,
            },
            dotcore_runtime::WorkloadStorageAttachment {
                name: "comfyui-models".to_owned(),
                destination: "/data/models".to_owned(),
                kind: dotcore_runtime::WorkloadStorageKind::Data,
                namespace: "application".to_owned(),
                key: "comfyui".to_owned(),
                read_only: false,
                expires_when_unused: true,
            },
        ]
    );
}

#[tokio::test]
async fn application_producers_retain_runtime_sources() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let controller = controller_with_runtime(desired, current, FailingDiscoveryRuntime);

    let error = controller
        .realizer
        .reconcile()
        .await
        .expect_err("injected runtime discovery failure");
    assert!(std::error::Error::source(&error).is_some());
    let ApplicationLifecycleError::Configuration(source) = error else {
        panic!("Runtime discovery failure must be a configuration error");
    };

    assert_eq!(source.to_string(), "Runtime group discovery failed");
    assert!(source.downcast_ref::<ApplicationRuntimeError>().is_some());
    assert!(matches!(
        source
            .chain()
            .find_map(|error| error.downcast_ref::<RuntimeBackendError>()),
        Some(RuntimeBackendError::Docker(_))
    ));
    assert_eq!(
        source.chain().last().expect("Runtime leaf").to_string(),
        "injected runtime discovery failure"
    );
    assert!(
        !source
            .to_string()
            .contains("injected runtime discovery failure")
    );

    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn unknown_group_after_restart_is_rehydrated_before_present_or_absent_reconciliation() {
    for desired_state in [
        ApplicationDeploymentDesiredState::Present,
        ApplicationDeploymentDesiredState::Teardown,
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let mut deployment = deployment(desired_state);
        deployment.storage_attachments = vec![ApplicationStorageAttachment {
            service_name: "web".to_owned(),
            binding_name: "data".to_owned(),
            storage_name: "web-data".to_owned(),
            placement: StoragePlacement::Deployment as i32,
        }];
        desired
            .upsert(deployment.clone(), 0)
            .expect("desired deployment");
        current
            .upsert(
                CurrentApplicationDeployment {
                    application_deployment_id: deployment.application_deployment_id.clone(),
                    record_revision: 0,
                    state: Some(queued_state()),
                    reconciled_lifecycle_generation: None,
                },
                None,
            )
            .expect("current deployment");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
        runtimes
            .insert(
                "application-target-one",
                RestartRuntime {
                    calls: calls.clone(),
                },
            )
            .expect("Runtime adapter");
        let controller = TestController::new(
            test_catalog(),
            desired,
            current,
            runtimes.build(),
            ApplicationControllerConfiguration {
                login_default: Default::default(),
                target_capabilities: test_target_capability_source(),
                configuration_sources: ApplicationConfigurationSources::default(),
                inference_route_resolver: test_inference_route_resolver(),
                secret_generator: test_secret_generator(),
                node_status: test_node_status_source(),
                node_logs: crate::test_support::disconnected_node_logs(),
            },
        )
        .expect("Apps controller");

        controller
            .realizer
            .reconcile()
            .await
            .expect("reconciliation");
        let calls = calls.lock().expect("Runtime calls").clone();
        if desired_state == ApplicationDeploymentDesiredState::Present {
            assert_eq!(calls, ["inspect"]);
        } else {
            assert_eq!(calls, ["ensure-absent"]);
        }
        std::fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn cold_absent_reconciliation_passes_stable_identity_to_runtime_cleanup() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Teardown);
    desired
        .upsert(deployment.clone(), 0)
        .expect("desired deployment");
    let cleanup_identities = Arc::new(Mutex::new(Vec::new()));
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            ColdAbsentRuntime {
                cleanup_identities: cleanup_identities.clone(),
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new(
        test_catalog(),
        desired,
        current,
        runtimes.build(),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("Apps controller");

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    assert_eq!(
        *cleanup_identities.lock().expect("cleanup identities"),
        [(
            WorkloadGroupId(deployment.application_deployment_id.clone()),
            deployment.application_deployment_id,
        )]
    );
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn route_bound_teardown_finalizes_when_route_is_unavailable_and_runtime_is_absent() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let mut deployment = deployment(ApplicationDeploymentDesiredState::Teardown);
    deployment.snapshot = Some(resolved_snapshot(application_with_route_input()));
    deployment.inference_route_id = Some("route-id".to_owned());
    desired
        .upsert(deployment.clone(), 0)
        .expect("desired deployment");
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(queued_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("current deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("Runtime launch");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runtime = TeardownSequenceRuntime::new(
        launch.clone(),
        Vec::new(),
        vec![WorkloadGroupObservation::Absent {
            group_id: launch.group_id.clone(),
            correlation: launch.correlation.clone(),
            backend_id: dotcore_runtime::RuntimeBackendId(
                "runtime/teardown-sequence-test".to_owned(),
            ),
        }],
        Arc::clone(&calls),
    );
    let controller = controller_with_runtime_and_resolver(
        desired.clone(),
        current.clone(),
        runtime,
        test_inference_route_resolver_with(Err(InferenceRouteResolutionError::Unavailable)),
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("teardown reconciliation");

    let desired_snapshot = desired.snapshot().expect("desired state");
    let current_snapshot = current.snapshot().expect("current state");
    let retained_stage = current_snapshot
        .deployments
        .first()
        .and_then(|record| record.state.as_ref())
        .map(|state| state.stage.as_str());
    assert!(
        desired_snapshot.deployments.is_empty(),
        "confirmed runtime absence must finalize desired teardown; retained stage: {retained_stage:?}; runtime calls: {:?}",
        calls.lock().expect("Runtime calls")
    );
    assert!(
        current_snapshot.deployments.is_empty(),
        "confirmed runtime absence must remove current teardown state"
    );
    assert_eq!(
        *calls.lock().expect("Runtime calls"),
        ["ensure-absent"],
        "teardown must bypass broad discovery and launch-dependent runtime calls"
    );
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn teardown_startup_allows_target_drift_and_retains_missing_runtime_for_retry() {
    let drift_directory = test_directory();
    let drift_desired = TestApplicationDeclarationRepository::open(&drift_directory, "site-one")
        .expect("declaration repository");
    let drift_current = TestCurrentApplicationRepository::open(&drift_directory, "site-one")
        .expect("current repository");
    let mut drifted = deployment(ApplicationDeploymentDesiredState::Teardown);
    drifted
        .snapshot
        .as_mut()
        .expect("snapshot")
        .placement
        .as_mut()
        .expect("snapshot placement")
        .execution_target_id = "retired-target".to_owned();
    drift_desired
        .upsert(drifted.clone(), 0)
        .expect("drifted desired deployment");
    drift_current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: drifted.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(queued_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("drifted current deployment");
    let cleanup_identities = Arc::new(Mutex::new(Vec::new()));
    let drift_controller = controller_with_runtime_and_resolver(
        drift_desired.clone(),
        drift_current.clone(),
        ColdAbsentRuntime {
            cleanup_identities: Arc::clone(&cleanup_identities),
        },
        test_inference_route_resolver_with(Err(InferenceRouteResolutionError::Unavailable)),
    );
    drift_controller
        .realizer
        .reconcile()
        .await
        .expect("target-drift teardown");
    assert!(
        drift_desired
            .snapshot()
            .expect("drift desired")
            .deployments
            .is_empty()
    );
    assert!(
        drift_current
            .snapshot()
            .expect("drift current")
            .deployments
            .is_empty()
    );
    assert_eq!(
        cleanup_identities.lock().expect("cleanup identities").len(),
        1
    );
    std::fs::remove_dir_all(drift_directory).expect("drift test directory cleanup");

    let missing_directory = test_directory();
    let missing_desired =
        TestApplicationDeclarationRepository::open(&missing_directory, "site-one")
            .expect("declaration repository");
    let missing_current = TestCurrentApplicationRepository::open(&missing_directory, "site-one")
        .expect("current repository");
    let missing = deployment(ApplicationDeploymentDesiredState::Teardown);
    missing_desired
        .upsert(missing.clone(), 0)
        .expect("missing-runtime desired deployment");
    missing_current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: missing.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(queued_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("missing-runtime current deployment");
    let missing_controller = TestController::new(
        test_catalog(),
        missing_desired.clone(),
        missing_current.clone(),
        crate::dispatch::application::ApplicationRuntimeMapBuilder::new().build(),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("teardown controller without configured runtime");
    missing_controller
        .realizer
        .reconcile()
        .await
        .expect("missing runtime is a deployment-local retryable failure");
    assert_eq!(
        missing_desired
            .snapshot()
            .expect("retained missing-runtime desired")
            .deployments
            .len(),
        1
    );
    let retained = missing_current
        .snapshot()
        .expect("retained missing-runtime current")
        .deployments
        .remove(0)
        .state
        .expect("retryable cleanup state");
    assert_eq!(
        retained.lifecycle_state,
        ApplicationLifecycleState::Unavailable as i32
    );
    assert_eq!(retained.stage, "runtime-cleanup");
    std::fs::remove_dir_all(missing_directory).expect("missing-runtime test directory cleanup");
}

#[tokio::test]
async fn teardown_retries_exact_network_only_residue_and_finalizes_records() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Teardown);
    desired
        .upsert(deployment.clone(), 0)
        .expect("desired deployment");
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(queued_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("current deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("Runtime launch");
    let removals = Arc::new(Mutex::new(0));
    let creations = Arc::new(Mutex::new(0));
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            NetworkResidueRetryRuntime {
                launch,
                removals: Arc::clone(&removals),
                creations,
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new(
        test_catalog(),
        desired.clone(),
        current.clone(),
        runtimes.build(),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("Apps controller");

    controller
        .realizer
        .reconcile()
        .await
        .expect("first reconciliation records removal failure");
    assert_eq!(*removals.lock().expect("removals"), 1);
    assert_eq!(
        desired
            .snapshot()
            .expect("desired after failure")
            .deployments
            .len(),
        1
    );
    assert_eq!(
        current
            .snapshot()
            .expect("current after failure")
            .deployments
            .len(),
        1
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("network-only retry reconciliation");
    assert_eq!(*removals.lock().expect("removals"), 2);
    assert!(
        desired
            .snapshot()
            .expect("final desired")
            .deployments
            .is_empty()
    );
    assert!(
        current
            .snapshot()
            .expect("final current")
            .deployments
            .is_empty()
    );
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn teardown_retries_after_post_remove_inspection_finds_resources_remaining() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Teardown);
    desired
        .upsert(deployment.clone(), 0)
        .expect("desired deployment");
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(queued_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("current deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("Runtime launch");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runtime = TeardownSequenceRuntime::new(
        launch.clone(),
        vec![
            teardown_group_observation(&launch, [("web", WorkloadUnitState::Running)]),
            teardown_group_observation(&launch, []),
        ],
        vec![
            teardown_group_observation(&launch, []),
            WorkloadGroupObservation::Absent {
                group_id: launch.group_id.clone(),
                correlation: launch.correlation.clone(),
                backend_id: dotcore_runtime::RuntimeBackendId(
                    "runtime/teardown-sequence-test".to_owned(),
                ),
            },
        ],
        calls.clone(),
    );
    let controller = controller_with_runtime(desired.clone(), current.clone(), runtime);

    controller
        .realizer
        .reconcile()
        .await
        .expect("first reconciliation");

    assert_eq!(*calls.lock().expect("Runtime calls"), ["ensure-absent"]);
    assert_eq!(
        desired
            .snapshot()
            .expect("desired after first retry")
            .deployments
            .len(),
        1
    );
    assert_eq!(
        desired
            .snapshot()
            .expect("desired state after first retry")
            .deployments[0]
            .desired_state,
        ApplicationDeploymentDesiredState::Teardown as i32
    );
    assert_eq!(
        current
            .snapshot()
            .expect("current after first retry")
            .deployments
            .len(),
        1
    );
    assert_eq!(
        current
            .snapshot()
            .expect("current state after first retry")
            .deployments[0]
            .state
            .as_ref()
            .expect("current state")
            .lifecycle_state,
        ApplicationLifecycleState::Unavailable as i32
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("second reconciliation");

    assert_eq!(
        *calls.lock().expect("Runtime calls"),
        vec!["ensure-absent", "ensure-absent"]
    );
    assert!(
        desired
            .snapshot()
            .expect("final desired")
            .deployments
            .is_empty()
    );
    assert!(
        current
            .snapshot()
            .expect("final current")
            .deployments
            .is_empty()
    );
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn teardown_retains_records_when_post_remove_inspection_is_uncertain_then_retries() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Teardown);
    desired
        .upsert(deployment.clone(), 0)
        .expect("desired deployment");
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(queued_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("current deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("Runtime launch");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runtime = TeardownSequenceRuntime::new(
        launch.clone(),
        vec![teardown_group_observation(
            &launch,
            [("web", WorkloadUnitState::Running)],
        )],
        vec![
            WorkloadGroupObservation::Unknown {
                group_id: launch.group_id.clone(),
                backend_id: dotcore_runtime::RuntimeBackendId(
                    "runtime/teardown-sequence-test".to_owned(),
                ),
            },
            WorkloadGroupObservation::Absent {
                group_id: launch.group_id.clone(),
                correlation: launch.correlation.clone(),
                backend_id: dotcore_runtime::RuntimeBackendId(
                    "runtime/teardown-sequence-test".to_owned(),
                ),
            },
        ],
        calls.clone(),
    );
    let controller = controller_with_runtime(desired.clone(), current.clone(), runtime);

    controller
        .realizer
        .reconcile()
        .await
        .expect("uncertain reconciliation");

    assert_eq!(*calls.lock().expect("Runtime calls"), ["ensure-absent"]);
    assert_eq!(
        desired
            .snapshot()
            .expect("desired after uncertain inspect")
            .deployments
            .len(),
        1
    );
    assert_eq!(
        current
            .snapshot()
            .expect("current after uncertain inspect")
            .deployments
            .len(),
        1
    );
    assert_eq!(
        current
            .snapshot()
            .expect("current state after uncertain inspect")
            .deployments[0]
            .state
            .as_ref()
            .expect("current state")
            .lifecycle_state,
        ApplicationLifecycleState::Unavailable as i32
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("retry reconciliation");

    assert_eq!(
        *calls.lock().expect("Runtime calls"),
        vec!["ensure-absent", "ensure-absent"]
    );
    assert!(
        desired
            .snapshot()
            .expect("final desired")
            .deployments
            .is_empty()
    );
    assert!(
        current
            .snapshot()
            .expect("final current")
            .deployments
            .is_empty()
    );
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn teardown_confirms_absence_before_deleting_records_for_active_and_paused_deployments() {
    for desired_state in [
        ApplicationDeploymentDesiredState::Present,
        ApplicationDeploymentDesiredState::Paused,
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let deployment = deployment(desired_state);
        desired
            .upsert(deployment.clone(), 0)
            .expect("desired deployment");
        current
            .upsert(
                CurrentApplicationDeployment {
                    application_deployment_id: deployment.application_deployment_id.clone(),
                    record_revision: 0,
                    state: Some(queued_state()),
                    reconciled_lifecycle_generation: None,
                },
                None,
            )
            .expect("current deployment");
        let launch = workload_group_launch(
            &deployment,
            &[],
            Ipv4Addr::LOCALHOST,
            test_inference_route_resolver().as_ref(),
        )
        .expect("Runtime launch");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let runtime = TeardownSequenceRuntime::new(
            launch.clone(),
            vec![teardown_group_observation(
                &launch,
                [(
                    "web",
                    if desired_state == ApplicationDeploymentDesiredState::Paused {
                        WorkloadUnitState::Stopped { exit_status: None }
                    } else {
                        WorkloadUnitState::Running
                    },
                )],
            )],
            vec![WorkloadGroupObservation::Absent {
                group_id: launch.group_id.clone(),
                correlation: launch.correlation.clone(),
                backend_id: dotcore_runtime::RuntimeBackendId(
                    "runtime/teardown-sequence-test".to_owned(),
                ),
            }],
            calls.clone(),
        );
        let controller = controller_with_runtime(desired.clone(), current.clone(), runtime);
        controller
            .remove_deployment(deployment.application_deployment_id.clone())
            .await
            .expect("remove acceptance");

        controller
            .realizer
            .reconcile()
            .await
            .expect("teardown reconciliation");

        assert_eq!(*calls.lock().expect("Runtime calls"), ["ensure-absent"]);
        assert!(
            desired
                .snapshot()
                .expect("final desired")
                .deployments
                .is_empty()
        );
        assert!(
            current
                .snapshot()
                .expect("final current")
                .deployments
                .is_empty()
        );
        std::fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn teardown_deletes_application_data_and_retries_a_failed_removal_while_pause_keeps_it() {
    for desired_state in [
        ApplicationDeploymentDesiredState::Present,
        ApplicationDeploymentDesiredState::Paused,
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let mut deployment = deployment(desired_state);
        deployment.storage_attachments = vec![ApplicationStorageAttachment {
            service_name: "web".to_owned(),
            binding_name: "data".to_owned(),
            storage_name: "web-data".to_owned(),
            placement: StoragePlacement::Deployment as i32,
        }];
        desired
            .upsert(deployment.clone(), 0)
            .expect("desired deployment");
        current
            .upsert(
                CurrentApplicationDeployment {
                    application_deployment_id: deployment.application_deployment_id.clone(),
                    record_revision: 0,
                    state: Some(queued_state()),
                    reconciled_lifecycle_generation: None,
                },
                None,
            )
            .expect("current deployment");
        let launch = workload_group_launch(
            &deployment,
            &[],
            Ipv4Addr::LOCALHOST,
            test_inference_route_resolver().as_ref(),
        )
        .expect("Runtime launch");
        let absent = || WorkloadGroupObservation::Absent {
            group_id: launch.group_id.clone(),
            correlation: launch.correlation.clone(),
            backend_id: dotcore_runtime::RuntimeBackendId(
                "runtime/teardown-sequence-test".to_owned(),
            ),
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let retained = Arc::new(Mutex::new(true));
        let runtime = TeardownSequenceRuntime::with_retained_data(
            launch.clone(),
            vec![teardown_group_observation(
                &launch,
                [(
                    "web",
                    if desired_state == ApplicationDeploymentDesiredState::Paused {
                        WorkloadUnitState::Stopped { exit_status: None }
                    } else {
                        WorkloadUnitState::Running
                    },
                )],
            )],
            vec![absent(), absent()],
            Arc::clone(&calls),
            retained.clone(),
        )
        .with_data_removal_failures(1);
        let controller = controller_with_runtime(desired.clone(), current, runtime);
        let id = deployment.application_deployment_id.clone();

        controller
            .remove_deployment(id.clone())
            .await
            .expect("remove acceptance");
        controller
            .realizer
            .reconcile()
            .await
            .expect("failed removal never fails the pass");
        assert!(*retained.lock().expect("retained data"));
        let pending = controller
            .get_deployment(id.clone())
            .await
            .expect("pending teardown");
        assert_eq!(
            pending.state.as_ref().expect("state").stage,
            "runtime-cleanup",
            "a failed data removal leaves the teardown pending"
        );
        assert_eq!(desired.snapshot().expect("desired").deployments.len(), 1);

        controller
            .realizer
            .reconcile()
            .await
            .expect("retried teardown");
        assert!(
            !*retained.lock().expect("retained data"),
            "teardown deleted the data"
        );
        assert!(desired.snapshot().expect("desired").deployments.is_empty());
        assert_eq!(
            calls
                .lock()
                .expect("Runtime calls")
                .iter()
                .filter(|call| **call == "remove-data")
                .count(),
            2
        );
        std::fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn present_completes_in_process_network_only_residue_after_failed_removal() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let teardown = deployment(ApplicationDeploymentDesiredState::Teardown);
    desired
        .upsert(teardown.clone(), 0)
        .expect("teardown declaration");
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: teardown.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(queued_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("current deployment");
    let launch = workload_group_launch(
        &teardown,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("Runtime launch");
    let removals = Arc::new(Mutex::new(0));
    let creations = Arc::new(Mutex::new(0));
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            NetworkResidueRetryRuntime {
                launch,
                removals: Arc::clone(&removals),
                creations: Arc::clone(&creations),
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new(
        test_catalog(),
        desired.clone(),
        current.clone(),
        runtimes.build(),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("Apps controller");

    controller
        .realizer
        .reconcile()
        .await
        .expect("failed removal reconciliation");
    assert_eq!(*removals.lock().expect("removals"), 1);
    assert_eq!(*creations.lock().expect("creations"), 0);

    let mut present = teardown;
    present.desired_state = ApplicationDeploymentDesiredState::Present as i32;
    desired
        .upsert(present, 1)
        .expect("restore PRESENT declaration");
    controller
        .realizer
        .reconcile()
        .await
        .expect("in-process network-only completion");

    assert_eq!(*removals.lock().expect("removals"), 1);
    assert_eq!(*creations.lock().expect("creations"), 1);
    assert_eq!(desired.snapshot().expect("desired").deployments.len(), 1);
    assert_eq!(current.snapshot().expect("current").deployments.len(), 1);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[test]
fn display_name_never_changes_runtime_identity_or_generation() {
    let first = deployment(ApplicationDeploymentDesiredState::Present);
    let mut renamed = first.clone();
    renamed.application_deployment_name = "A duplicate-friendly display name".to_owned();

    let first_launch = workload_group_launch(
        &first,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("first runtime launch");
    let renamed_launch = workload_group_launch(
        &renamed,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("renamed runtime launch");

    assert_eq!(first_launch.group_id, renamed_launch.group_id);
    assert_eq!(first_launch.correlation, renamed_launch.correlation);
}

#[test]
fn configuration_attachments_preserve_empty_literals_and_resolve_named_values() {
    let mut application = application();
    application.graph.as_mut().expect("graph").services[0].configuration_bindings = vec![
        ApplicationConfigurationBinding {
            binding_name: "empty".to_owned(),
            environment_variable: "EMPTY_VALUE".to_owned(),
            source: Some(application_configuration_binding::Source::LiteralValue(
                String::new(),
            )),
            input: None,
        },
        ApplicationConfigurationBinding {
            binding_name: "inference".to_owned(),
            environment_variable: "INFERENCE_URL".to_owned(),
            source: Some(
                application_configuration_binding::Source::ResolvedValueName(
                    "configured-inference".to_owned(),
                ),
            ),
            input: None,
        },
    ];
    let sources = |name: &str| {
        (name == "configured-inference").then(|| "http://192.0.2.10:6470/v1".to_owned())
    };

    let attachments = configuration_attachments(&application, sources, &[], false)
        .expect("configuration attachments");

    assert_eq!(
        attachments,
        vec![
            ApplicationConfigurationAttachment {
                service_name: "web".to_owned(),
                binding_name: "empty".to_owned(),
                environment_variable: "EMPTY_VALUE".to_owned(),
                value: String::new(),
            },
            ApplicationConfigurationAttachment {
                service_name: "web".to_owned(),
                binding_name: "inference".to_owned(),
                environment_variable: "INFERENCE_URL".to_owned(),
                value: "http://192.0.2.10:6470/v1".to_owned(),
            },
        ]
    );
    application.graph.as_mut().expect("graph").services[0].configuration_bindings[1].source =
        Some(application_configuration_binding::Source::ResolvedValueName("unknown".to_owned()));
    assert!(matches!(
        configuration_attachments(&application, sources, &[], false),
        Err(ApplicationLifecycleError::Configuration(source))
            if source.to_string() == "Application configuration source is unavailable"
    ));
}

#[test]
fn launch_pins_only_site_host_names_from_site_host_sources() {
    let launch_with_base_url = |base_url: &str| {
        let mut deployment = deployment(ApplicationDeploymentDesiredState::Present);
        let service = &mut deployment
            .snapshot
            .as_mut()
            .expect("snapshot")
            .graph
            .as_mut()
            .expect("graph")
            .services[0];
        let service_name = service.service_name.clone();
        for (binding_name, environment_variable, source) in [
            (
                "base-url",
                "OPENAI_API_BASE_URL",
                application_configuration_binding::Source::ResolvedValueName(
                    "configured-inference-openai-base-url".to_owned(),
                ),
            ),
            (
                "upstream-url",
                "UPSTREAM_BASE_URL",
                application_configuration_binding::Source::LiteralValue(
                    "https://api.openai.com/v1".to_owned(),
                ),
            ),
        ] {
            service
                .configuration_bindings
                .push(ApplicationConfigurationBinding {
                    binding_name: binding_name.to_owned(),
                    environment_variable: environment_variable.to_owned(),
                    source: Some(source),
                    input: None,
                });
        }
        deployment.configuration_attachments = vec![
            ApplicationConfigurationAttachment {
                service_name: service_name.clone(),
                binding_name: "base-url".to_owned(),
                environment_variable: "OPENAI_API_BASE_URL".to_owned(),
                value: base_url.to_owned(),
            },
            ApplicationConfigurationAttachment {
                service_name,
                binding_name: "upstream-url".to_owned(),
                environment_variable: "UPSTREAM_BASE_URL".to_owned(),
                value: "https://api.openai.com/v1".to_owned(),
            },
        ];
        workload_group_launch(
            &deployment,
            &[],
            Ipv4Addr::LOCALHOST,
            test_inference_route_resolver().as_ref(),
        )
        .expect("launch")
    };

    assert_eq!(
        launch_with_base_url("http://manager.example.ts.net:6421/v1").host_aliases,
        BTreeSet::from([
            dotcore_domain::SiteNodeHost::parse("manager.example.ts.net").expect("host")
        ])
    );
    assert_eq!(
        launch_with_base_url("http://192.0.2.10:6421/v1").host_aliases,
        BTreeSet::new()
    );
}

#[test]
fn secret_bindings_attach_apart_from_configuration() {
    let mut application = application();
    let graph = application.graph.as_mut().expect("graph");
    graph.parameters.push(secret_parameter("password"));
    graph.services[0]
        .secret_bindings
        .push(ApplicationSecretBinding {
        binding_name: "password".to_owned(),
        environment_variable: "SECRET_VALUE".to_owned(),
        source: Some(
            dotcore_proto::dotcore::catalog::v1::application_secret_binding::Source::ParameterId(
                "password".to_owned(),
            ),
        ),
        form: ApplicationSecretForm::Plain as i32,
    });
    let values = [string_parameter("password", "typed-password")];

    assert_eq!(
        configuration_attachments(&application, |_| None, &values, false).expect("configuration"),
        []
    );
    assert_eq!(
        secret_attachments(
            application.graph.as_ref().expect("graph"),
            &values,
            "deployment"
        )
        .expect("secrets"),
        [ApplicationSecretAttachment {
            service_name: "web".to_owned(),
            binding_name: "password".to_owned(),
            environment_variable: "SECRET_VALUE".to_owned(),
            value: "typed-password".to_owned(),
        }]
    );
}

#[test]
fn route_name_binding_retains_its_literal_only_without_a_route_link() {
    let mut application = application_with_route_input();
    application.graph.as_mut().expect("graph").services[0]
        .configuration_bindings
        .push(ApplicationConfigurationBinding {
            binding_name: "base-url".to_owned(),
            environment_variable: "INFERENCE_BASE_URL".to_owned(),
            source: Some(
                application_configuration_binding::Source::ResolvedValueName(
                    "configured-inference".to_owned(),
                ),
            ),
            input: None,
        });
    let sources = |name: &str| {
        (name == "configured-inference").then(|| "http://192.0.2.10:6470/v1".to_owned())
    };
    let base_url = ApplicationConfigurationAttachment {
        service_name: "web".to_owned(),
        binding_name: "base-url".to_owned(),
        environment_variable: "INFERENCE_BASE_URL".to_owned(),
        value: "http://192.0.2.10:6470/v1".to_owned(),
    };

    assert_eq!(
        configuration_attachments(&application, sources, &[], true).expect("linked route"),
        vec![base_url.clone()]
    );
    assert_eq!(
        configuration_attachments(&application, sources, &[], false).expect("no route link"),
        vec![
            ApplicationConfigurationAttachment {
                service_name: "web".to_owned(),
                binding_name: "route".to_owned(),
                environment_variable: "ROUTE_NAME".to_owned(),
                value: "default-route".to_owned(),
            },
            base_url,
        ]
    );
}

#[test]
fn workload_launch_uses_persisted_configuration_attachments() {
    let mut deployment = deployment(ApplicationDeploymentDesiredState::Present);
    let service = &mut deployment
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0];
    service.configuration_bindings = vec![ApplicationConfigurationBinding {
        binding_name: "api".to_owned(),
        environment_variable: "API_URL".to_owned(),
        source: Some(
            application_configuration_binding::Source::ResolvedValueName(
                "configured-api".to_owned(),
            ),
        ),
        input: None,
    }];
    deployment.configuration_attachments = vec![ApplicationConfigurationAttachment {
        service_name: "web".to_owned(),
        binding_name: "api".to_owned(),
        environment_variable: "API_URL".to_owned(),
        value: "http://192.0.2.10:6470/v1".to_owned(),
    }];

    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("workload launch");

    assert_eq!(
        exposed_environment(&launch.units[&WorkloadUnitName("web".to_owned())]),
        BTreeMap::from([("API_URL".to_owned(), "http://192.0.2.10:6470/v1".to_owned(),)])
    );
}

#[test]
fn changed_configuration_attachments_reject_stale_workload_observations() {
    let mut persisted = deployment(ApplicationDeploymentDesiredState::Present);
    let service = &mut persisted
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0];
    service.configuration_bindings = vec![ApplicationConfigurationBinding {
        binding_name: "api".to_owned(),
        environment_variable: "API_URL".to_owned(),
        source: Some(
            application_configuration_binding::Source::ResolvedValueName(
                "configured-api".to_owned(),
            ),
        ),
        input: None,
    }];
    persisted.configuration_attachments = vec![ApplicationConfigurationAttachment {
        service_name: "web".to_owned(),
        binding_name: "api".to_owned(),
        environment_variable: "API_URL".to_owned(),
        value: "http://192.0.2.10:6470/v1".to_owned(),
    }];
    let stale_launch = workload_group_launch(
        &persisted,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("stale workload launch");
    let mut changed = persisted.clone();
    changed.configuration_attachments[0].value = "http://192.0.2.11:6470/v1".to_owned();
    let expected_launch = workload_group_launch(
        &changed,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("expected workload launch");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut runtime_builder = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtime_builder
        .insert(
            "application-target-one",
            RestartRuntime {
                calls: calls.clone(),
            },
        )
        .expect("Runtime adapter");
    let runtimes = runtime_builder.build();
    let backend = runtimes
        .backend_id("application-target-one")
        .expect("Runtime backend");
    let stale_observation = TargetWorkloadGroupObservation {
        execution_target_id: "application-target-one".to_owned(),
        observation: WorkloadGroupObservation::Observed(ObservedWorkloadGroup {
            group_id: stale_launch.group_id.clone(),
            correlation: stale_launch.correlation.clone(),
            backend_id: runtimes
                .backend_id("application-target-one")
                .expect("Runtime backend"),
            units: stale_launch
                .units
                .keys()
                .cloned()
                .map(|name| {
                    (
                        name,
                        dotcore_runtime::WorkloadUnitObservation {
                            state: WorkloadUnitState::Running,
                            ready_launch_gate: None,
                            host_process: None,
                        },
                    )
                })
                .collect(),
            assigned_endpoint: None,
        }),
    };

    assert_ne!(
        stale_launch.correlation.reconcile_generation,
        expected_launch.correlation.reconcile_generation
    );
    assert!(
        exact_owned_observation(
            &stale_observation,
            &stale_launch,
            "application-target-one",
            &backend
        )
        .is_some()
    );
    assert!(
        exact_owned_observation(
            &stale_observation,
            &expected_launch,
            "application-target-one",
            &backend
        )
        .is_none()
    );

    let other_node_observation = TargetWorkloadGroupObservation {
        execution_target_id: "application-target-two".to_owned(),
        observation: stale_observation.observation.clone(),
    };
    assert!(
        exact_owned_observation(
            &other_node_observation,
            &stale_launch,
            "application-target-one",
            &backend
        )
        .is_none()
    );
    assert!(
        stale_owned_group(
            &other_node_observation,
            &stale_launch,
            "application-target-one",
            &backend
        )
        .is_none()
    );
}

#[test]
fn launch_resolves_all_route_projections_once_from_one_current_result() {
    let mut selected = deployment(ApplicationDeploymentDesiredState::Present);
    let graph = selected
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph");
    graph.services[0].configuration_bindings = vec![
        route_configuration_binding(
            "route",
            "ROUTE_NAME",
            ApplicationInferenceRouteProjection::RouteName,
        ),
        ApplicationConfigurationBinding {
            binding_name: "fixed".to_owned(),
            environment_variable: "FIXED_VALUE".to_owned(),
            ..Default::default()
        },
    ];
    let mut node = graph.services[0].clone();
    node.service_name = "node".to_owned();
    node.configuration_bindings = vec![route_configuration_binding(
        "model",
        "MODEL",
        ApplicationInferenceRouteProjection::RouteName,
    )];
    graph.services.push(node);
    synchronize_service_selections(&mut selected);
    selected.configuration_attachments = vec![ApplicationConfigurationAttachment {
        service_name: "web".to_owned(),
        binding_name: "fixed".to_owned(),
        environment_variable: "FIXED_VALUE".to_owned(),
        value: "fixed-value".to_owned(),
    }];
    selected.inference_route_id = Some("route-id".to_owned());
    let calls = Arc::new(AtomicUsize::new(0));

    let launch = workload_group_launch(
        &selected,
        &[],
        Ipv4Addr::LOCALHOST,
        &ChangingCurrentInferenceRouteResolver {
            calls: Arc::clone(&calls),
        },
    )
    .expect("workload launch");

    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        exposed_environment(&launch.units[&WorkloadUnitName("web".to_owned())]),
        BTreeMap::from([
            ("FIXED_VALUE".to_owned(), "fixed-value".to_owned()),
            ("ROUTE_NAME".to_owned(), "route-1".to_owned()),
        ])
    );
    assert_eq!(
        exposed_environment(&launch.units[&WorkloadUnitName("node".to_owned())]),
        BTreeMap::from([("MODEL".to_owned(), "route-1".to_owned())])
    );
    assert_eq!(
        launch.units[&WorkloadUnitName("web".to_owned())].reconfigurable_environment,
        BTreeSet::from(["ROUTE_NAME".to_owned()])
    );
    assert_eq!(
        launch.units[&WorkloadUnitName("node".to_owned())].reconfigurable_environment,
        BTreeSet::from(["MODEL".to_owned()])
    );

    let mut ordinary_only = selected.clone();
    ordinary_only
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services
        .truncate(1);
    ordinary_only
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0]
        .configuration_bindings = vec![ApplicationConfigurationBinding {
        binding_name: "fixed".to_owned(),
        environment_variable: "FIXED_VALUE".to_owned(),
        ..Default::default()
    }];
    synchronize_service_selections(&mut ordinary_only);
    let ordinary_calls = Arc::new(AtomicUsize::new(0));
    let ordinary_launch = workload_group_launch(
        &ordinary_only,
        &[],
        Ipv4Addr::LOCALHOST,
        &ChangingCurrentInferenceRouteResolver {
            calls: Arc::clone(&ordinary_calls),
        },
    )
    .expect("ordinary launch");
    assert_eq!(ordinary_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        exposed_environment(&ordinary_launch.units[&WorkloadUnitName("web".to_owned())]),
        BTreeMap::from([("FIXED_VALUE".to_owned(), "fixed-value".to_owned())])
    );
    assert!(
        ordinary_launch.units[&WorkloadUnitName("web".to_owned())]
            .reconfigurable_environment
            .is_empty()
    );

    let mut optional_unselected = ordinary_only;
    optional_unselected.inference_route_id = None;
    optional_unselected
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0]
        .configuration_bindings = vec![route_configuration_binding(
        "route",
        "ROUTE_NAME",
        ApplicationInferenceRouteProjection::RouteName,
    )];
    optional_unselected.configuration_attachments[0].binding_name = "route".to_owned();
    optional_unselected.configuration_attachments[0].environment_variable = "ROUTE_NAME".to_owned();
    optional_unselected.configuration_attachments[0].value = "attachment-fallback".to_owned();
    let optional_calls = Arc::new(AtomicUsize::new(0));
    let optional_launch = workload_group_launch(
        &optional_unselected,
        &[],
        Ipv4Addr::LOCALHOST,
        &ChangingCurrentInferenceRouteResolver {
            calls: Arc::clone(&optional_calls),
        },
    )
    .expect("optional launch");
    assert_eq!(optional_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        exposed_environment(&optional_launch.units[&WorkloadUnitName("web".to_owned())]),
        BTreeMap::from([("ROUTE_NAME".to_owned(), "attachment-fallback".to_owned())])
    );
    assert!(
        optional_launch.units[&WorkloadUnitName("web".to_owned())]
            .reconfigurable_environment
            .is_empty()
    );
}

#[test]
fn route_link_launches_with_current_name_and_retained_base_url() {
    let mut selected = deployment(ApplicationDeploymentDesiredState::Present);
    let service = &mut selected
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0];
    service.configuration_bindings = vec![
        route_configuration_binding(
            "route",
            "ROUTE_NAME",
            ApplicationInferenceRouteProjection::RouteName,
        ),
        ApplicationConfigurationBinding {
            binding_name: "inference".to_owned(),
            environment_variable: "INFERENCE_URL".to_owned(),
            source: Some(
                application_configuration_binding::Source::ResolvedValueName(
                    "configured-inference".to_owned(),
                ),
            ),
            input: None,
        },
    ];
    selected.configuration_attachments = vec![ApplicationConfigurationAttachment {
        service_name: "web".to_owned(),
        binding_name: "inference".to_owned(),
        environment_variable: "INFERENCE_URL".to_owned(),
        value: "http://192.0.2.10:6470/v1".to_owned(),
    }];
    selected.inference_route_id = Some("route-id".to_owned());

    let first = workload_group_launch(
        &selected,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver_for("route-one").as_ref(),
    )
    .expect("first workload launch");
    let renamed = workload_group_launch(
        &selected,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver_for("route-renamed").as_ref(),
    )
    .expect("renamed-route workload launch");

    assert_eq!(
        exposed_environment(&first.units[&WorkloadUnitName("web".to_owned())]),
        BTreeMap::from([
            (
                "INFERENCE_URL".to_owned(),
                "http://192.0.2.10:6470/v1".to_owned()
            ),
            ("ROUTE_NAME".to_owned(), "route-one".to_owned()),
        ])
    );
    assert_eq!(
        exposed_environment(&renamed.units[&WorkloadUnitName("web".to_owned())]),
        BTreeMap::from([
            (
                "INFERENCE_URL".to_owned(),
                "http://192.0.2.10:6470/v1".to_owned()
            ),
            ("ROUTE_NAME".to_owned(), "route-renamed".to_owned()),
        ])
    );
    assert_eq!(
        renamed.units[&WorkloadUnitName("web".to_owned())].reconfigurable_environment,
        BTreeSet::from(["ROUTE_NAME".to_owned()])
    );
    assert_ne!(
        first.correlation.reconcile_generation,
        renamed.correlation.reconcile_generation
    );
}

#[test]
fn policy_only_route_changes_do_not_recreate_when_launch_projection_is_unchanged() {
    let mut selected = deployment(ApplicationDeploymentDesiredState::Present);
    selected.snapshot = Some(resolved_snapshot(application_with_route_input()));
    selected.inference_route_id = Some("route-id".to_owned());

    let generation_before = workload_group_launch(
        &selected,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver_for("route-one").as_ref(),
    )
    .expect("launch before policy edit")
    .correlation
    .reconcile_generation;
    let generation_after = workload_group_launch(
        &selected,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver_for("route-one").as_ref(),
    )
    .expect("launch after policy edit")
    .correlation
    .reconcile_generation;

    assert_eq!(generation_after, generation_before);
}

#[tokio::test]
async fn malformed_persisted_launch_declarations_fail_before_resolution_or_runtime_mutation() {
    let cases: [(&str, DeploymentMutator); 9] = [
        ("missing graph", |declaration| {
            declaration.snapshot.as_mut().expect("snapshot").graph = None
        }),
        ("missing primary endpoint", |declaration| {
            declaration
                .snapshot
                .as_mut()
                .expect("snapshot")
                .graph
                .as_mut()
                .expect("graph")
                .primary_endpoint = None;
        }),
        ("duplicated attachment", |declaration| {
            declaration.storage_attachments = vec![
                ApplicationStorageAttachment {
                    service_name: "web".to_owned(),
                    binding_name: "data".to_owned(),
                    storage_name: "data".to_owned(),
                    placement: StoragePlacement::Deployment as i32,
                },
                ApplicationStorageAttachment {
                    service_name: "web".to_owned(),
                    binding_name: "data".to_owned(),
                    storage_name: "data-two".to_owned(),
                    placement: StoragePlacement::Deployment as i32,
                },
            ];
        }),
        ("missing configuration attachment", |declaration| {
            declaration
                .snapshot
                .as_mut()
                .expect("snapshot")
                .graph
                .as_mut()
                .expect("graph")
                .services[0]
                .configuration_bindings
                .push(ApplicationConfigurationBinding {
                    binding_name: "missing".to_owned(),
                    environment_variable: "MISSING".to_owned(),
                    ..Default::default()
                });
        }),
        ("missing storage attachment", |declaration| {
            declaration
                .snapshot
                .as_mut()
                .expect("snapshot")
                .graph
                .as_mut()
                .expect("graph")
                .services[0]
                .storage_bindings
                .push(StorageBinding {
                    binding_name: "missing".to_owned(),
                    display_name: "missing storage".to_owned(),
                    description: "Holds the missing files.".to_owned(),
                    mount_path: "/missing".to_owned(),
                    kind: StorageKind::Data as i32,
                    placements: vec![StoragePlacement::Deployment as i32],
                    environment: Vec::new(),
                });
        }),
        ("missing artifact", |declaration| {
            declaration
                .snapshot
                .as_mut()
                .expect("snapshot")
                .graph
                .as_mut()
                .expect("graph")
                .services[0]
                .artifact = None;
        }),
        ("invalid dependency", |declaration| {
            declaration
                .snapshot
                .as_mut()
                .expect("snapshot")
                .graph
                .as_mut()
                .expect("graph")
                .services[0]
                .dependencies
                .push(ApplicationServiceDependency {
                    service_name: "node".to_owned(),
                    condition: 0,
                });
        }),
        ("invalid readiness", |declaration| {
            declaration
                .snapshot
                .as_mut()
                .expect("snapshot")
                .graph
                .as_mut()
                .expect("graph")
                .services[0]
                .readiness = Some(ApplicationServiceReadiness {
                check: Some(application_service_readiness::Check::HttpGet(
                    ApplicationHttpReadiness {
                        port_name: String::new(),
                        path: "/health".to_owned(),
                    },
                )),
            });
        }),
        ("invalid route projection", |declaration| {
            declaration
                .snapshot
                .as_mut()
                .expect("snapshot")
                .graph
                .as_mut()
                .expect("graph")
                .services[0]
                .configuration_bindings = vec![route_configuration_binding(
                "route",
                "ROUTE_NAME",
                ApplicationInferenceRouteProjection::Unspecified,
            )];
        }),
    ];

    for (name, mutate) in cases {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let mut declaration = deployment(ApplicationDeploymentDesiredState::Present);
        declaration.inference_route_id = Some("route-id".to_owned());
        mutate(&mut declaration);
        desired.seed(declaration);
        let resolver_calls = Arc::new(AtomicUsize::new(0));
        let runtime_calls = Arc::new(Mutex::new(Vec::new()));
        let controller = controller_with_runtime_and_resolver(
            desired,
            current.clone(),
            RestartRuntime {
                calls: Arc::clone(&runtime_calls),
            },
            Arc::new(ChangingCurrentInferenceRouteResolver {
                calls: Arc::clone(&resolver_calls),
            }),
        );

        controller
            .realizer
            .reconcile()
            .await
            .unwrap_or_else(|error| panic!("{name}: reconciliation failed: {error:?}"));

        assert_eq!(resolver_calls.load(Ordering::Relaxed), 0, "{name}");
        assert!(
            runtime_calls.lock().expect("Runtime calls").is_empty(),
            "{name}"
        );
        assert_eq!(
            current.snapshot().expect("current state").deployments[0]
                .state
                .as_ref()
                .expect("failed deployment state")
                .stage,
            "launch-preparation",
            "{name}"
        );
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn reconciliation_relaunches_only_when_the_linked_route_name_changes() {
    let mut declaration = deployment(ApplicationDeploymentDesiredState::Present);
    declaration.snapshot = Some(resolved_snapshot(application_with_route_input()));
    declaration.inference_route_id = Some("route-id".to_owned());
    let original_launch = workload_group_launch(
        &declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("original launch");

    for (route_name, expected_calls) in [
        ("route-one", Vec::new()),
        ("route-renamed", vec!["remove", "create"]),
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        desired
            .upsert(declaration.clone(), 0)
            .expect("desired declaration");
        let retained_before = desired.snapshot().expect("retained deployment intent");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let removed_groups = Arc::new(Mutex::new(Vec::new()));
        let current_launch = workload_group_launch(
            &declaration,
            &[],
            Ipv4Addr::LOCALHOST,
            test_inference_route_resolver_for(route_name).as_ref(),
        )
        .expect("current launch");
        assert_eq!(
            current_launch.correlation == original_launch.correlation,
            expected_calls.is_empty(),
            "{route_name}"
        );
        let controller = controller_with_runtime_and_resolver(
            desired,
            current.clone(),
            PausedMatrixRuntime::with_recovery(
                vec![group_observation(
                    &original_launch,
                    [("web", WorkloadUnitState::Running)],
                    false,
                )],
                group_observation(
                    &current_launch,
                    [("web", WorkloadUnitState::Running)],
                    false,
                ),
                Arc::clone(&calls),
                Arc::clone(&removed_groups),
            ),
            test_inference_route_resolver_for(route_name),
        );

        let observed = TargetWorkloadGroupObservation {
            execution_target_id: "application-target-one".to_owned(),
            observation: group_observation(
                &original_launch,
                [("web", WorkloadUnitState::Running)],
                false,
            ),
        };
        assert_eq!(
            stale_owned_group(
                &observed,
                &current_launch,
                "application-target-one",
                &controller
                    .realizer
                    .runtimes
                    .backend_id("application-target-one")
                    .expect("Runtime backend"),
            )
            .is_some(),
            !expected_calls.is_empty(),
            "{route_name}"
        );
        controller
            .realizer
            .reconcile()
            .await
            .expect("reconciliation");

        assert_eq!(
            controller
                .desired
                .snapshot()
                .expect("retained deployment intent after reconciliation"),
            retained_before,
            "listener reprojection must not mutate retained deployment intent"
        );
        assert_eq!(
            exposed_environment(&current_launch.units[&WorkloadUnitName("web".to_owned())])["ROUTE_NAME"],
            route_name
        );
        assert_eq!(current_launch.group_id, original_launch.group_id);
        assert_eq!(
            current_launch.execution_target,
            original_launch.execution_target
        );
        assert_eq!(current_launch.publication, original_launch.publication);
        assert_eq!(
            *calls.lock().expect("Runtime calls"),
            expected_calls,
            "{route_name}, state: {:#?}",
            current.snapshot().expect("current state")
        );
        assert_eq!(
            *removed_groups.lock().expect("Removed workload groups"),
            if expected_calls.is_empty() {
                Vec::new()
            } else {
                vec![observed_group(
                    &original_launch,
                    [("web", WorkloadUnitState::Running)],
                    dotcore_runtime::RuntimeBackendId("runtime/paused-matrix-test".to_owned()),
                )]
            },
            "{route_name} removes the old observed group before recreation"
        );
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn reconciliation_replaces_changed_completed_non_route_projection() {
    let mut original_declaration = deployment(ApplicationDeploymentDesiredState::Present);
    let service = &mut original_declaration
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0];
    service.configuration_bindings = vec![ApplicationConfigurationBinding {
        binding_name: "api".to_owned(),
        environment_variable: "API_URL".to_owned(),
        source: Some(
            application_configuration_binding::Source::ResolvedValueName(
                "configured-api".to_owned(),
            ),
        ),
        input: None,
    }];
    original_declaration.configuration_attachments = vec![ApplicationConfigurationAttachment {
        service_name: "web".to_owned(),
        binding_name: "api".to_owned(),
        environment_variable: "API_URL".to_owned(),
        value: "http://192.0.2.10:6470/v1".to_owned(),
    }];
    let original_launch = workload_group_launch(
        &original_declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("original launch");
    let mut changed_declaration = original_declaration.clone();
    changed_declaration.configuration_attachments[0].value = "http://192.0.2.11:6470/v1".to_owned();
    let changed_launch = workload_group_launch(
        &changed_declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("changed launch");
    assert!(changed_declaration.inference_route_id.is_none());
    assert_ne!(
        original_launch.correlation.reconcile_generation,
        changed_launch.correlation.reconcile_generation
    );

    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    desired
        .upsert(changed_declaration, 0)
        .expect("changed declaration");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let removed_groups = Arc::new(Mutex::new(Vec::new()));
    let controller = controller_with_runtime(
        desired,
        current,
        PausedMatrixRuntime::with_recovery(
            vec![group_observation(
                &original_launch,
                [("web", WorkloadUnitState::Running)],
                false,
            )],
            group_observation(
                &changed_launch,
                [("web", WorkloadUnitState::Running)],
                false,
            ),
            Arc::clone(&calls),
            Arc::clone(&removed_groups),
        ),
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    assert_eq!(*calls.lock().expect("Runtime calls"), ["remove", "create"]);
    assert_eq!(
        *removed_groups.lock().expect("Removed workload groups"),
        vec![observed_group(
            &original_launch,
            [("web", WorkloadUnitState::Running)],
            dotcore_runtime::RuntimeBackendId("runtime/paused-matrix-test".to_owned()),
        )]
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn present_stale_group_is_removed_then_prepared_created_and_announced_once() {
    let original_declaration = configured_deployment(
        ApplicationDeploymentDesiredState::Present,
        "http://192.0.2.10:6470/v1",
    );
    let declaration = configured_deployment(
        ApplicationDeploymentDesiredState::Present,
        "http://192.0.2.11:6470/v1",
    );
    let original_launch = workload_group_launch(
        &original_declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("original launch");
    let current_launch = workload_group_launch(
        &declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("current launch");
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    desired
        .upsert(declaration.clone(), 0)
        .expect("desired declaration");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let removed_groups = Arc::new(Mutex::new(Vec::new()));
    let preparer = Arc::new(RecordingApplicationPreparer {
        requests: Mutex::new(Vec::new()),
        calls: Arc::clone(&calls),
    });
    let controller = controller_with_runtime_and_artifacts(
        desired,
        current.clone(),
        PausedMatrixRuntime::with_recovery(
            vec![group_observation(
                &original_launch,
                [("web", WorkloadUnitState::Running)],
                false,
            )],
            group_observation(
                &current_launch,
                [("web", WorkloadUnitState::Running)],
                false,
            ),
            Arc::clone(&calls),
            Arc::clone(&removed_groups),
        ),
        dotcore_artifact::ArtifactManager::new(directory.join("artifacts"), Some(preparer))
            .expect("artifact manager"),
    );
    let mut changes = controller
        .realizer
        .lifecycle
        .subscribe(&declaration.application_deployment_id);

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    assert_eq!(
        *calls.lock().expect("Runtime calls"),
        ["remove", "prepare", "create"]
    );
    assert_eq!(
        *removed_groups.lock().expect("Removed workload groups"),
        vec![observed_group(
            &original_launch,
            [("web", WorkloadUnitState::Running)],
            dotcore_runtime::RuntimeBackendId("runtime/paused-matrix-test".to_owned()),
        )]
    );
    assert_eq!(
        announced_changes(&controller.realizer, &mut changes).await,
        [started("web")]
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn teardown_of_a_stale_group_only_ensures_it_absent_and_never_replaces_it() {
    let stale_launch = workload_group_launch(
        &configured_deployment(
            ApplicationDeploymentDesiredState::Present,
            "http://192.0.2.10:6470/v1",
        ),
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("stale launch");
    let declaration = configured_deployment(
        ApplicationDeploymentDesiredState::Teardown,
        "http://192.0.2.11:6470/v1",
    );
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    desired
        .upsert(declaration.clone(), 0)
        .expect("desired declaration");
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: declaration.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(queued_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("current deployment");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let controller = controller_with_runtime(
        desired.clone(),
        current.clone(),
        TeardownSequenceRuntime::new(
            stale_launch.clone(),
            vec![teardown_group_observation(
                &stale_launch,
                [("web", WorkloadUnitState::Running)],
            )],
            vec![WorkloadGroupObservation::Absent {
                group_id: stale_launch.group_id.clone(),
                correlation: stale_launch.correlation.clone(),
                backend_id: dotcore_runtime::RuntimeBackendId(
                    "runtime/teardown-sequence-test".to_owned(),
                ),
            }],
            Arc::clone(&calls),
        ),
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("teardown reconciliation");

    assert_eq!(*calls.lock().expect("Runtime calls"), ["ensure-absent"]);
    assert!(
        desired
            .snapshot()
            .expect("final desired")
            .deployments
            .is_empty()
    );
    assert!(
        current
            .snapshot()
            .expect("final current")
            .deployments
            .is_empty()
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn paused_route_bound_stale_group_is_replaced_then_stopped_as_pausing() {
    let mut declaration = deployment(ApplicationDeploymentDesiredState::Paused);
    declaration.snapshot = Some(resolved_snapshot(application_with_route_input()));
    declaration.inference_route_id = Some("route-id".to_owned());
    let original_launch = workload_group_launch(
        &declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("original launch");
    let current_launch = workload_group_launch(
        &declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver_for("route-renamed").as_ref(),
    )
    .expect("current launch");
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    desired
        .upsert(declaration.clone(), 0)
        .expect("desired declaration");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let removed_groups = Arc::new(Mutex::new(Vec::new()));
    let controller = controller_with_runtime_and_resolver(
        desired,
        current.clone(),
        PausedMatrixRuntime::with_recovery(
            vec![group_observation(
                &original_launch,
                [("web", WorkloadUnitState::Running)],
                false,
            )],
            group_observation(
                &current_launch,
                [("web", WorkloadUnitState::Running)],
                false,
            ),
            Arc::clone(&calls),
            Arc::clone(&removed_groups),
        ),
        test_inference_route_resolver_for("route-renamed"),
    );
    let mut changes = controller
        .realizer
        .lifecycle
        .subscribe(&declaration.application_deployment_id);

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    assert_eq!(
        *calls.lock().expect("Runtime calls"),
        ["remove", "create", "stop"]
    );
    assert_eq!(
        *removed_groups.lock().expect("Removed workload groups"),
        vec![observed_group(
            &original_launch,
            [("web", WorkloadUnitState::Running)],
            dotcore_runtime::RuntimeBackendId("runtime/paused-matrix-test".to_owned()),
        )]
    );
    let state = current.snapshot().expect("current state").deployments[0]
        .state
        .clone()
        .expect("replaced group state");
    assert_suppressed(&state, ApplicationLifecycleState::Pausing);
    assert_eq!(
        announced_changes(&controller.realizer, &mut changes).await,
        [started("web")]
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn paused_stale_replacement_forgets_the_announcement_before_its_create() {
    let mut declaration = deployment(ApplicationDeploymentDesiredState::Paused);
    declaration.snapshot = Some(resolved_snapshot(application_with_route_input()));
    declaration.inference_route_id = Some("route-id".to_owned());
    let original_launch = workload_group_launch(
        &declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("original launch");
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    desired
        .upsert(declaration.clone(), 0)
        .expect("desired declaration");
    let calls = Arc::new(Mutex::new(Vec::new()));
    // The create fails, as when it acts and then loses its outcome.
    let controller = controller_with_runtime_and_resolver(
        desired,
        current,
        PausedMatrixRuntime::new(
            vec![group_observation(
                &original_launch,
                [("web", WorkloadUnitState::Running)],
                false,
            )],
            None,
            Arc::clone(&calls),
        ),
        test_inference_route_resolver_for("route-renamed"),
    );
    let deployment_id = declaration.application_deployment_id.as_str();
    let mut changes = controller.realizer.lifecycle.subscribe(deployment_id);
    controller.realizer.lifecycle.running(deployment_id, "web");

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");
    controller.realizer.lifecycle.running(deployment_id, "web");

    assert_eq!(*calls.lock().expect("Runtime calls"), ["remove", "create"]);
    assert_eq!(
        announced_changes(&controller.realizer, &mut changes).await,
        [started("web"), started("web")],
        "a unit seen running after the failed create is announced again"
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[test]
fn unresolvable_linked_route_fails_launch_without_substituting_another_route() {
    let mut selected = deployment(ApplicationDeploymentDesiredState::Present);
    selected.snapshot = Some(resolved_snapshot(application_with_route_input()));
    selected.inference_route_id = Some("route-id".to_owned());

    for category in [
        InferenceRouteResolutionError::Unknown,
        InferenceRouteResolutionError::Unavailable,
    ] {
        assert!(matches!(
            workload_group_launch(
                &selected,&[],
                Ipv4Addr::LOCALHOST,
                test_inference_route_resolver_with(Err(category)).as_ref(),
            ),
            Err(ApplicationLifecycleError::InferenceRoute(error)) if error == category
        ));
    }
}

#[tokio::test]
async fn unknown_linked_route_is_a_typed_launch_failure_without_runtime_mutation() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let mut declaration = deployment(ApplicationDeploymentDesiredState::Present);
    declaration.snapshot = Some(resolved_snapshot(application_with_route_input()));
    declaration.inference_route_id = Some("route-id".to_owned());
    desired.seed(declaration);
    let runtime_calls = Arc::new(Mutex::new(Vec::new()));
    let controller = controller_with_runtime_and_resolver(
        desired,
        current.clone(),
        RestartRuntime {
            calls: Arc::clone(&runtime_calls),
        },
        test_inference_route_resolver_with(Err(InferenceRouteResolutionError::Unknown)),
    );

    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");

    assert!(runtime_calls.lock().expect("Runtime calls").is_empty());
    let state = current.snapshot().expect("current state").deployments[0]
        .state
        .clone()
        .expect("failed deployment state");
    assert_eq!(
        (state.lifecycle_state, state.stage.as_str()),
        (
            ApplicationLifecycleState::Unavailable as i32,
            "launch-preparation"
        )
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[test]
fn canonical_generation_ignores_valid_ordering_and_changes_for_every_runtime_projection() {
    let mut baseline = deployment(ApplicationDeploymentDesiredState::Present);
    let graph = baseline
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph");
    let web = &mut graph.services[0];
    web.arguments = vec!["--serve".to_owned()];
    web.configuration_bindings = vec![
        ApplicationConfigurationBinding {
            binding_name: "config".to_owned(),
            environment_variable: "CONFIG".to_owned(),
            ..Default::default()
        },
        ApplicationConfigurationBinding {
            binding_name: "config-two".to_owned(),
            environment_variable: "CONFIG_TWO".to_owned(),
            ..Default::default()
        },
    ];
    web.storage_bindings = vec![
        StorageBinding {
            binding_name: "data".to_owned(),
            display_name: "data storage".to_owned(),
            description: "Holds the data files.".to_owned(),
            mount_path: "/data".to_owned(),
            kind: StorageKind::Data as i32,
            placements: vec![StoragePlacement::Deployment as i32],
            environment: Vec::new(),
        },
        StorageBinding {
            binding_name: "cache".to_owned(),
            display_name: "cache storage".to_owned(),
            description: "Holds the cache files.".to_owned(),
            mount_path: "/cache".to_owned(),
            kind: StorageKind::Data as i32,
            placements: vec![StoragePlacement::Deployment as i32],
            environment: Vec::new(),
        },
    ];
    web.ports.push(ApplicationServicePort {
        port_name: "http-alt".to_owned(),
        port_number: 8081,
    });
    web.readiness = Some(ApplicationServiceReadiness {
        check: Some(application_service_readiness::Check::HttpGet(
            ApplicationHttpReadiness {
                port_name: "http".to_owned(),
                path: "/health".to_owned(),
            },
        )),
    });
    let mut node = web.clone();
    node.service_name = "node".to_owned();
    node.configuration_bindings.clear();
    node.storage_bindings.clear();
    node.dependencies.clear();
    graph.services.push(node);
    graph.services[0].dependencies = vec![ApplicationServiceDependency {
        service_name: "node".to_owned(),
        condition: ApplicationDependencyCondition::Ready as i32,
    }];
    synchronize_service_selections(&mut baseline);
    baseline.storage_attachments = vec![
        ApplicationStorageAttachment {
            service_name: "web".to_owned(),
            binding_name: "data".to_owned(),
            storage_name: "data".to_owned(),
            placement: StoragePlacement::Deployment as i32,
        },
        ApplicationStorageAttachment {
            service_name: "web".to_owned(),
            binding_name: "cache".to_owned(),
            storage_name: "cache".to_owned(),
            placement: StoragePlacement::Deployment as i32,
        },
    ];
    baseline.configuration_attachments = vec![
        ApplicationConfigurationAttachment {
            service_name: "web".to_owned(),
            binding_name: "config".to_owned(),
            environment_variable: "CONFIG".to_owned(),
            value: "config-one".to_owned(),
        },
        ApplicationConfigurationAttachment {
            service_name: "web".to_owned(),
            binding_name: "config-two".to_owned(),
            environment_variable: "CONFIG_TWO".to_owned(),
            value: "config-two".to_owned(),
        },
    ];
    let generation = |declaration: &ApplicationDeploymentDeclaration, host| {
        workload_group_launch(
            declaration,
            &[],
            host,
            test_inference_route_resolver().as_ref(),
        )
        .expect("valid runtime launch")
        .correlation
        .reconcile_generation
    };
    let baseline_generation = generation(&baseline, Ipv4Addr::LOCALHOST);

    let mut reordered = baseline.clone();
    reordered.storage_attachments.reverse();
    reordered.configuration_attachments.reverse();
    reordered
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services
        .reverse();
    assert_eq!(
        generation(&reordered, Ipv4Addr::LOCALHOST),
        baseline_generation
    );

    let changes: [LaunchProjectionChange; 18] = [
        (
            "execution target",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration.placement = Some(ExactPlacement {
                    site_node_id: "node-two".to_owned(),
                    execution_target_id: "application-target-two".to_owned(),
                })
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "image",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .artifact = Some(digest_artifact(
                    Some("example.test"),
                    "changed-image",
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    None,
                ));
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "command",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .command = vec!["changed-command".to_owned()]
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "arguments",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .arguments = vec!["--changed".to_owned()]
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "environment",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration.configuration_attachments[0].value = "config-two".to_owned()
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "environment key",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .configuration_bindings[0]
                    .environment_variable = "UPDATED_CONFIG".to_owned()
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "storage",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration.storage_attachments[0].storage_name = "data-two".to_owned()
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "storage destination",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .storage_bindings[0]
                    .mount_path = "/updated-data".to_owned()
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "ports",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .ports[0]
                    .port_number = 9090
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "port name",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .ports[1]
                    .port_name = "updated-http-alt".to_owned()
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "unit name",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                let graph = declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph");
                graph.services[1].service_name = "updated-worker".to_owned();
                graph.services[0].dependencies[0].service_name = "updated-worker".to_owned();
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "dependencies",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .dependencies[0]
                    .condition = ApplicationDependencyCondition::Started as i32
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "dependency unit name",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .dependencies[0]
                    .service_name = "other-worker".to_owned()
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "readiness",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                let application_service_readiness::Check::HttpGet(http) = declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[1]
                    .readiness
                    .as_mut()
                    .expect("readiness")
                    .check
                    .as_mut()
                    .expect("check");
                http.path = "/ready".to_owned();
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "readiness port name",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                let application_service_readiness::Check::HttpGet(http) = declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[1]
                    .readiness
                    .as_mut()
                    .expect("readiness")
                    .check
                    .as_mut()
                    .expect("check");
                http.port_name = "http-alt".to_owned();
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "reconfigurable environment",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration.inference_route_id = Some("route-id".to_owned());
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .services[0]
                    .configuration_bindings[0] = route_configuration_binding(
                    "config",
                    "CONFIG",
                    ApplicationInferenceRouteProjection::RouteName,
                );
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "publication endpoint",
            |declaration: &mut ApplicationDeploymentDeclaration| {
                declaration
                    .snapshot
                    .as_mut()
                    .expect("snapshot")
                    .graph
                    .as_mut()
                    .expect("graph")
                    .primary_endpoint
                    .as_mut()
                    .expect("primary endpoint")
                    .port_name = "http-alt".to_owned()
            },
            Ipv4Addr::LOCALHOST,
        ),
        (
            "publication host",
            |_declaration: &mut ApplicationDeploymentDeclaration| {},
            Ipv4Addr::new(127, 0, 0, 2),
        ),
    ];
    for (name, mutate, host) in changes {
        let mut changed = baseline.clone();
        mutate(&mut changed);
        synchronize_service_selections(&mut changed);
        assert_ne!(generation(&changed, host), baseline_generation, "{name}");
    }
}

#[test]
fn launch_gates_only_services_a_sibling_waits_on_with_ready() {
    let mut desired = deployment(ApplicationDeploymentDesiredState::Present);
    let graph = desired
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph");
    let readiness = |path: &str| {
        Some(ApplicationServiceReadiness {
            check: Some(application_service_readiness::Check::HttpGet(
                ApplicationHttpReadiness {
                    port_name: "http".to_owned(),
                    path: path.to_owned(),
                },
            )),
        })
    };
    let mut database = graph.services[0].clone();
    database.service_name = "database".to_owned();
    database.readiness = readiness("/ready");
    let mut cache = graph.services[0].clone();
    cache.service_name = "cache".to_owned();
    cache.readiness = readiness("/health");
    let web = &mut graph.services[0];
    web.readiness = readiness("/");
    web.dependencies = vec![
        ApplicationServiceDependency {
            service_name: "database".to_owned(),
            condition: ApplicationDependencyCondition::Ready as i32,
        },
        ApplicationServiceDependency {
            service_name: "cache".to_owned(),
            condition: ApplicationDependencyCondition::Started as i32,
        },
    ];
    graph.services.extend([database, cache]);
    synchronize_service_selections(&mut desired);

    let launch = workload_group_launch(
        &desired,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("valid runtime launch");

    let gates = launch
        .units
        .iter()
        .map(|(name, unit)| (name.0.as_str(), unit.ready_launch_gate.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        gates,
        vec![
            ("cache", None),
            (
                "database",
                Some(
                    dotcore_runtime::ReadyLaunchGate::http_get(
                        "http",
                        "/ready",
                        std::time::Duration::from_secs(30),
                        std::time::Duration::from_secs(1),
                    )
                    .expect("valid launch gate"),
                ),
            ),
            ("web", None),
        ]
    );
    assert_eq!(
        launch.units[&WorkloadUnitName("web".to_owned())].dependencies,
        vec![
            dotcore_runtime::WorkloadUnitDependency {
                unit_name: WorkloadUnitName("database".to_owned()),
                condition: dotcore_runtime::WorkloadDependencyCondition::Ready,
            },
            dotcore_runtime::WorkloadUnitDependency {
                unit_name: WorkloadUnitName("cache".to_owned()),
                condition: dotcore_runtime::WorkloadDependencyCondition::Started,
            },
        ]
    );
}

#[test]
fn single_service_with_readiness_launches_without_a_gate() {
    let launch = workload_group_launch(
        &http_readiness_deployment(),
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("valid runtime launch");

    let web = &launch.units[&WorkloadUnitName("web".to_owned())];
    assert_eq!(launch.units.len(), 1);
    assert_eq!(web.ready_launch_gate, None);
    assert_eq!(web.dependencies, Vec::new());
}

#[test]
fn launch_rejects_a_graph_that_no_longer_matches_the_retained_selection() {
    let mut selected = deployment(ApplicationDeploymentDesiredState::Present);
    let reference = selected
        .snapshot
        .as_mut()
        .expect("Application snapshot")
        .graph
        .as_mut()
        .expect("Application graph")
        .services[0]
        .artifact
        .as_mut()
        .expect("OCI artifact")
        .oci_mut()
        .expect("OCI reference");
    reference.tag = None;
    reference.digest = None;

    let error = workload_group_launch(
        &selected,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect_err("graph and retained selection mismatch");

    assert_eq!(
        error.to_string(),
        "Application lifecycle configuration failed: Application service selections do not match the retained graph"
    );
}

#[tokio::test]
async fn invalid_persisted_oci_artifact_never_mutates_the_runtime() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let mut persisted = deployment(ApplicationDeploymentDesiredState::Present);
    let reference = persisted
        .snapshot
        .as_mut()
        .expect("Application snapshot")
        .graph
        .as_mut()
        .expect("Application graph")
        .services[0]
        .artifact
        .as_mut()
        .expect("OCI artifact")
        .oci_mut()
        .expect("OCI reference");
    reference.tag = None;
    reference.digest = None;
    desired.seed(persisted);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            RestartRuntime {
                calls: calls.clone(),
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new(
        Arc::new(
            CatalogBuilder::new()
                .application("test", application())
                .build()
                .expect("Catalog"),
        ),
        desired,
        current.clone(),
        runtimes.build(),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("Apps controller");

    controller
        .realizer
        .reconcile()
        .await
        .expect("failed deployment projection");

    assert!(calls.lock().expect("Runtime calls").is_empty());
    assert_eq!(
        current.snapshot().expect("current state").deployments[0]
            .state
            .as_ref()
            .expect("failed deployment state")
            .stage,
        "launch-preparation"
    );
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn completed_negative_readiness_is_observation_while_malformed_endpoint_is_an_error() {
    let desired = http_readiness_deployment();
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("readiness listener");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("probe connection");
        crate::model::engine::test_support::http::read_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("probe response");
    });

    assert!(
        !primary_endpoint_ready(&desired, &format!("http://{address}"))
            .await
            .expect("completed readiness probe")
    );
    server.await.expect("readiness server");
    for malformed in [
        format!("https://{address}"),
        "http://not-an-address".to_owned(),
    ] {
        assert!(
            primary_endpoint_ready(&desired, &malformed).await.is_err(),
            "{malformed} is a configuration error"
        );
    }
}

#[tokio::test]
async fn endpoint_that_refuses_resets_or_closes_before_answering_is_not_ready_yet() {
    let desired = http_readiness_deployment();
    let reserved = dotcore_domain::test_support::ports::reserve_port();
    let refused = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, reserved.port()));
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("readiness listener");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        // Accepts and resets, like Docker Desktop's port forwarder before the container listens.
        let (mut reset, _) = listener.accept().await.expect("reset probe connection");
        crate::model::engine::test_support::http::read_request(&mut reset).await;
        reset.set_zero_linger().expect("abortive close");
        drop(reset);
        let (mut closed, _) = listener.accept().await.expect("closed probe connection");
        crate::model::engine::test_support::http::read_request(&mut closed).await;
        drop(closed);
    });

    for (case, url) in [
        ("refused", format!("http://{refused}")),
        ("reset", format!("http://{address}")),
        ("closed", format!("http://{address}")),
    ] {
        assert!(
            !primary_endpoint_ready(&desired, &url)
                .await
                .unwrap_or_else(|error| panic!("{case} probe is not ready yet: {error:?}")),
            "{case} probe"
        );
    }
    server.await.expect("readiness server");
}

#[tokio::test]
async fn booting_group_starts_until_ready_and_becomes_unavailable_when_it_stops_serving() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = http_readiness_deployment();
    desired
        .upsert(deployment.clone(), 0)
        .expect("present desired deployment");
    let launch = workload_group_launch(
        &deployment,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("readiness listener");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        for answers in [false, true, false] {
            let (mut stream, _) = listener.accept().await.expect("probe connection");
            crate::model::engine::test_support::http::read_request(&mut stream).await;
            if answers {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .expect("probe response");
            }
        }
    });
    let mut running = group_observation(&launch, [("web", WorkloadUnitState::Running)], false);
    if let WorkloadGroupObservation::Observed(group) = &mut running {
        group.assigned_endpoint = Some(dotcore_runtime::AssignedWorkloadEndpoint {
            unit_name: WorkloadUnitName("web".to_owned()),
            port_name: "http".to_owned(),
            configured_host: Ipv4Addr::LOCALHOST,
            assigned_port: std::num::NonZeroU16::new(address.port()).expect("non-zero port"),
        });
    }
    let controller = controller_with_runtime(
        desired,
        current.clone(),
        PausedMatrixRuntime::new(vec![running], None, Arc::new(Mutex::new(Vec::new()))),
    );
    let state = || {
        current.snapshot().expect("current state").deployments[0]
            .state
            .clone()
            .expect("deployment state")
    };

    // Booting: the endpoint does not answer yet, so the deployment starts and is probed soon.
    let booting = controller.realizer.reconcile().await.expect("booting pass");
    assert_eq!(booting, ReconcileOutcome::Pending);
    let starting = state();
    assert_eq!(
        starting.lifecycle_state,
        ApplicationLifecycleState::Starting as i32
    );
    assert_eq!(
        starting.readiness_state,
        ApplicationReadinessState::NotReady as i32
    );
    assert_eq!(starting.stage, ENDPOINT_NOT_READY_STAGE);
    assert_eq!(starting.endpoint, None);

    // Ready once the endpoint answers.
    let ready = controller.realizer.reconcile().await.expect("ready pass");
    assert_eq!(ready, ReconcileOutcome::Settled);
    let endpoint = Some(ApplicationEndpoint {
        url: format!("http://{address}"),
    });
    assert_eq!(
        state().lifecycle_state,
        ApplicationLifecycleState::Ready as i32
    );
    assert_eq!(state().endpoint, endpoint);

    // Lost readiness after being ready in this start is a fault.
    let lost = controller.realizer.reconcile().await.expect("lost pass");
    assert_eq!(lost, ReconcileOutcome::Pending);
    let unavailable = state();
    assert_eq!(
        unavailable.lifecycle_state,
        ApplicationLifecycleState::Unavailable as i32
    );
    assert_eq!(unavailable.stage, ENDPOINT_NOT_READY_STAGE);
    assert_eq!(unavailable.endpoint, endpoint);

    server.await.expect("readiness server");
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn creation_failure_is_local_redacted_logged_retried_and_does_not_block_later_work() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let first = deployment(ApplicationDeploymentDesiredState::Present);
    let attachments = vec![ApplicationSecretAttachment {
        service_name: "web".to_owned(),
        binding_name: "secret".to_owned(),
        environment_variable: "WEBUI_SECRET".to_owned(),
        value: LAUNCH_SECRET_VALUE.to_owned(),
    }];
    let mut second = first.clone();
    second.application_deployment_id = "open-webui-2".to_owned();
    second.application_deployment_name = "open-webui-2".to_owned();
    desired
        .upsert_private(
            first.clone(),
            dotcore_proto::dotcore::site::manager::v1::ApplicationSecrets {
                deployment_id: first.application_deployment_id.clone(),
                attachments,
                ..Default::default()
            },
            0,
        )
        .expect("first desired");
    desired.upsert(second.clone(), 1).expect("second desired");
    for value in [&first, &second] {
        current
            .upsert(
                CurrentApplicationDeployment {
                    application_deployment_id: value.application_deployment_id.clone(),
                    record_revision: 0,
                    state: Some(queued_state()),
                    reconciled_lifecycle_generation: None,
                },
                None,
            )
            .expect("current deployment");
    }
    let failures = Arc::new(Mutex::new(BTreeSet::from([first
        .application_deployment_id
        .clone()])));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let missing_images = Arc::new(Mutex::new(BTreeSet::new()));
    let taken_ports = Arc::new(Mutex::new(BTreeSet::new()));
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            SelectiveCreateRuntime {
                failures: failures.clone(),
                missing_images: missing_images.clone(),
                taken_ports: taken_ports.clone(),
                calls: calls.clone(),
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new(
        test_catalog(),
        desired,
        current,
        runtimes.build(),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::new(
                dotcore_domain::SiteNodeHost::parse("192.0.2.10").expect("manager host"),
                6470,
            ),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("Apps controller");

    let (result, records, logs) = capture_records_async(|| controller.realizer.reconcile()).await;

    result.expect("deployment-local failure does not fail reconciliation");
    assert!(records.iter().any(|record| matches!(
        record,
        Record::Event { level, fields }
            if level == "WARN"
                && fields.get("event_kind")
                    == Some(&"\"application_reconciliation_retryable_failure\"".to_owned())
                && fields.get("deployment_id") == Some(&"open-webui-1".to_owned())
                && fields.get("outcome") == Some(&"\"failed\"".to_owned())
    )));
    assert_eq!(
        calls.lock().expect("Runtime calls").as_slice(),
        ["open-webui-1", "open-webui-2"]
    );
    let mixed = controller.list_deployments().await.expect("mixed list");
    assert_eq!(mixed.len(), 2);
    let failed = controller
        .get_deployment(first.application_deployment_id.clone())
        .await
        .expect("failed deployment remains readable");
    assert_eq!(
        failed.desired_state,
        ApplicationDeploymentDesiredState::Present as i32
    );
    let failed_state = failed.state.as_ref().expect("state");
    assert_eq!(
        failed_state.lifecycle_state,
        ApplicationLifecycleState::Starting as i32
    );
    assert_eq!(
        failed_state.readiness_state,
        ApplicationReadinessState::NotReady as i32
    );
    assert_eq!(failed_state.stage, "starting");
    assert_eq!(
        failed_state.services,
        vec![ApplicationServiceObservation {
            service_name: "web".to_owned(),
            lifecycle_state: ApplicationServiceLifecycleState::Pending as i32,
            readiness_state: ApplicationReadinessState::NotReady as i32,
        }]
    );
    assert_eq!(
        failed_state.failure.as_ref().expect("safe failure").code,
        "CreationFailed"
    );
    assert_eq!(
        failed_state.failure.as_ref().expect("safe failure").message,
        "Application workload creation failed"
    );
    let public = format!("{failed:?}");
    assert!(!public.contains("secret-runtime-detail"));
    assert!(!public.contains("/var/lib/docker"));
    assert!(logs.contains("open-webui-1"));
    assert!(logs.contains("runtime-creation"));
    assert!(logs.contains("secret-runtime-detail"));
    assert!(logs.contains("/var/lib/docker/container-deadbeef"));
    assert!(logs.contains("env=[REDACTED]"));
    assert!(!logs.contains(LAUNCH_SECRET_VALUE));
    let created = controller
        .create_deployment(CreateApplicationDeploymentRequest {
            application_id: "open-webui".to_owned(),
            placement: Some(exact_placement()),
            inference_route_id: None,
            expected_inference_route_generation: 0,
            application_deployment_name: None,
            parameter_values: Vec::new(),
            storage_choices: Vec::new(),
        })
        .await
        .expect("unrelated deployment failure does not block create");
    assert_eq!(
        created.desired_state,
        ApplicationDeploymentDesiredState::Present as i32
    );

    failures.lock().expect("failures").clear();
    controller
        .realizer
        .reconcile()
        .await
        .expect("retry reconciliation");
    let retried = controller
        .get_deployment(first.application_deployment_id.clone())
        .await
        .expect("retried deployment")
        .state
        .expect("state");
    assert_eq!(
        retried.stage,
        "Application primary endpoint is not assigned on the configured host"
    );
    assert_eq!(retried.failure, None);

    missing_images
        .lock()
        .expect("missing images")
        .insert(first.application_deployment_id.clone());
    controller
        .realizer
        .reconcile()
        .await
        .expect("missing-image reconciliation");
    let missing_image = controller
        .get_deployment(first.application_deployment_id.clone())
        .await
        .expect("missing image deployment")
        .state
        .expect("state");
    assert_eq!(
        missing_image.lifecycle_state,
        ApplicationLifecycleState::Starting as i32
    );
    assert_eq!(
        missing_image.readiness_state,
        ApplicationReadinessState::NotReady as i32
    );
    assert_eq!(missing_image.stage, "starting");
    assert_eq!(
        missing_image.failure.as_ref().expect("safe failure").code,
        "ImageMissing"
    );
    assert_eq!(
        missing_image
            .failure
            .as_ref()
            .expect("safe failure")
            .message,
        "Application image is not available locally"
    );
    assert!(
        missing_image
            .failure
            .expect("safe failure")
            .diagnostics
            .is_empty()
    );

    missing_images.lock().expect("missing images").clear();
    controller
        .realizer
        .reconcile()
        .await
        .expect("missing-image recovery reconciliation");
    let recovered = controller
        .get_deployment(first.application_deployment_id.clone())
        .await
        .expect("recovered deployment")
        .state
        .expect("state");
    assert_eq!(
        recovered.lifecycle_state,
        ApplicationLifecycleState::Starting as i32
    );
    assert_eq!(
        recovered.readiness_state,
        ApplicationReadinessState::NotReady as i32
    );
    assert_eq!(
        recovered.stage,
        "Application primary endpoint is not assigned on the configured host"
    );
    assert_eq!(recovered.failure, None);

    taken_ports
        .lock()
        .expect("taken ports")
        .insert(first.application_deployment_id.clone());
    controller
        .realizer
        .reconcile()
        .await
        .expect("taken-port reconciliation");
    let taken_port = controller
        .get_deployment(first.application_deployment_id.clone())
        .await
        .expect("taken port deployment")
        .state
        .expect("state");
    assert_eq!(taken_port.stage, "starting");
    assert_eq!(
        taken_port.failure.expect("safe failure"),
        ApplicationDeploymentFailure {
            code: "PublishedPortInUse".to_owned(),
            message: "Application published port is in use on this node; free the port or delete the deployment".to_owned(),
            diagnostics: Vec::new(),
        }
    );
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn controller_restart_reports_a_retained_platform_change_on_the_deployment() {
    let outcome = reconcile_after_target_change(docker_application_target(Vec::new()), |target| {
        target.platform = Some(dotcore_domain::ExecutionPlatform::linux_arm64().to_oci_platform());
    })
    .await;

    outcome.assert_target_incompatible();
    assert!(matches!(
        validate_retained_target(&outcome.retained, &outcome.changed_site),
        Err(ApplicationLifecycleError::RetainedTargetIncompatible(
            RetainedTargetMismatch::Platform
        ))
    ));
}

#[tokio::test]
async fn controller_restart_reports_a_retained_device_change_on_the_deployment() {
    let outcome = reconcile_after_target_change(docker_application_target(Vec::new()), |target| {
        target.accelerator_device_ids = vec!["nvidia.com/gpu=0".to_owned()];
    })
    .await;

    outcome.assert_target_incompatible();
    assert!(matches!(
        validate_retained_target(&outcome.retained, &outcome.changed_site),
        Err(ApplicationLifecycleError::RetainedTargetIncompatible(
            RetainedTargetMismatch::Devices
        ))
    ));
}

#[test]
fn a_locked_nix_service_launches_only_a_pin_among_its_catalog_store_paths() {
    const RETAINED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-docker-image-web";
    const OTHER: &str = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-docker-image-web";
    let launch_with = |launch_identity: &str| {
        let mut declaration = deployment(ApplicationDeploymentDesiredState::Present);
        let snapshot = declaration.snapshot.as_mut().expect("snapshot");
        snapshot.graph.as_mut().expect("graph").services[0]
            .artifact
            .as_mut()
            .expect("artifact")
            .kind = Some(
            dotcore_proto::dotcore::catalog::v1::application_service_artifact::Kind::Nix(
                dotcore_proto::dotcore::catalog::v1::NixArtifact {
                    flake: dotcore_domain::test_support::nix::locked_flake(),
                    package: Some("apps.web.docker".to_owned()),
                    provides: Some(
                        dotcore_proto::dotcore::catalog::v1::nix_artifact::Provides::DockerImage(
                            dotcore_proto::dotcore::catalog::v1::NixDockerImage {},
                        ),
                    ),
                    store_paths: vec![dotcore_proto::dotcore::catalog::v1::NixSystemStorePath {
                        system: "x86_64-linux".to_owned(),
                        store_path: RETAINED.to_owned(),
                    }],
                },
            ),
        );
        let selection = &mut snapshot.service_selections[0];
        selection.preparation_policy = ArtifactPreparationPolicy::ImmutableRemote as i32;
        selection.launch_identity = launch_identity.to_owned();
        workload_group_launch(
            &declaration,
            &[],
            Ipv4Addr::LOCALHOST,
            test_inference_route_resolver().as_ref(),
        )
    };

    let launch = launch_with(RETAINED).expect("retained pin launches");
    assert_eq!(
        launch
            .units
            .get(&WorkloadUnitName("web".to_owned()))
            .expect("web service")
            .image,
        dotcore_domain::nix::docker_launch_reference(RETAINED).expect("reference")
    );
    assert!(
        launch_with(OTHER).is_err(),
        "a pin outside the catalog store paths never launches"
    );
}

#[test]
fn retained_service_selection_is_the_only_runtime_image_authority() {
    let mut declaration = deployment(ApplicationDeploymentDesiredState::Present);
    let snapshot = declaration.snapshot.as_mut().expect("snapshot");
    snapshot.service_selections[0].launch_identity =
        "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned();

    let launch = workload_group_launch(
        &declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("Runtime launch");

    assert_eq!(launch.execution_target_id, "application-target-one");
    assert_eq!(
        launch.required_platform,
        dotcore_domain::ExecutionPlatform::linux_amd64()
    );
    assert_eq!(
        launch
            .units
            .get(&WorkloadUnitName("web".to_owned()))
            .expect("web service")
            .image,
        "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
}

#[test]
fn retained_target_platform_and_launch_identity_define_canonical_generation() {
    let baseline = deployment(ApplicationDeploymentDesiredState::Present);
    let generation = |declaration: &ApplicationDeploymentDeclaration| {
        workload_group_launch(
            declaration,
            &[],
            Ipv4Addr::LOCALHOST,
            test_inference_route_resolver().as_ref(),
        )
        .expect("Runtime launch")
        .correlation
        .reconcile_generation
    };
    let baseline_generation = generation(&baseline);

    let mut changed_target = baseline.clone();
    changed_target
        .snapshot
        .as_mut()
        .expect("snapshot")
        .placement
        .as_mut()
        .expect("placement")
        .execution_target_id = "application-target-two".to_owned();
    assert_ne!(generation(&changed_target), baseline_generation);

    let mut changed_platform = baseline.clone();
    changed_platform
        .snapshot
        .as_mut()
        .expect("snapshot")
        .platform = Some(dotcore_domain::ExecutionPlatform::linux_arm64().to_oci_platform());
    assert_ne!(generation(&changed_platform), baseline_generation);

    let mut changed_identity = baseline.clone();
    changed_identity
        .snapshot
        .as_mut()
        .expect("snapshot")
        .service_selections[0]
        .launch_identity =
        "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned();
    assert_ne!(generation(&changed_identity), baseline_generation);

    let mut changed_devices = baseline.clone();
    changed_devices
        .snapshot
        .as_mut()
        .expect("snapshot")
        .accelerator_device_ids = vec!["nvidia.com/gpu=0".to_owned()];
    assert_ne!(generation(&changed_devices), baseline_generation);
}

#[test]
fn retained_device_set_reaches_the_group_launch_and_keeps_the_device_less_wire_form() {
    let declaration = deployment(ApplicationDeploymentDesiredState::Present);
    let deviceless_bytes = prost::Message::encode_to_vec(&declaration);

    // An explicitly empty retained set serializes exactly like the omitted field, so a
    // device-less deployment keeps the declaration bytes it stored.
    let mut explicit_empty = declaration.clone();
    explicit_empty
        .snapshot
        .as_mut()
        .expect("snapshot")
        .accelerator_device_ids = Vec::new();
    assert_eq!(
        prost::Message::encode_to_vec(&explicit_empty),
        deviceless_bytes
    );

    let deviceless_launch = workload_group_launch(
        &declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("device-less launch");
    assert!(
        deviceless_launch
            .execution_target
            .accelerator_device_ids
            .is_empty()
    );

    let mut gpus = declaration;
    gpus.snapshot
        .as_mut()
        .expect("snapshot")
        .accelerator_device_ids = vec!["nvidia.com/gpu=0".to_owned()];
    let launch = workload_group_launch(
        &gpus,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch with retained devices");
    assert_eq!(
        launch.execution_target.accelerator_device_ids,
        vec!["nvidia.com/gpu=0".to_owned()]
    );
}

#[tokio::test]
async fn retained_target_recheck_fails_a_deployment_whose_target_devices_changed() {
    let outcome = reconcile_after_target_device_change(
        docker_application_target(vec!["nvidia.com/gpu=0".to_owned()]),
        vec!["nvidia.com/gpu=1".to_owned()],
    )
    .await;

    outcome.assert_incompatible();
}

#[tokio::test]
async fn retained_target_recheck_fails_a_deployment_whose_target_devices_were_removed() {
    let outcome = reconcile_after_target_device_change(
        docker_application_target(vec!["nvidia.com/gpu=0".to_owned()]),
        Vec::new(),
    )
    .await;

    outcome.assert_incompatible();
}

#[tokio::test]
async fn retained_target_recheck_spares_a_simulated_target_device_change() {
    let outcome = reconcile_after_target_device_change(
        application_execution_target(),
        vec!["nvidia.com/gpu=0".to_owned()],
    )
    .await;

    assert_eq!(outcome.retained_devices, Vec::<String>::new());
    assert_eq!(outcome.after.stage, outcome.before.stage);
    assert_eq!(outcome.after.failure, None);
    assert_eq!(outcome.calls_after_change, outcome.calls_before_change);
}

/// Creates a deployment on `target`, reconciles it once, changes the target's configured devices
/// to `changed_devices`, and reconciles again.
async fn reconcile_after_target_device_change(
    target: ExecutionTarget,
    changed_devices: Vec<String>,
) -> TargetChangeOutcome {
    reconcile_after_target_change(target, |target| {
        target.accelerator_device_ids = changed_devices;
    })
    .await
}

/// Creates a deployment on `target`, reconciles it once, applies `change` to the declared target,
/// and reconciles again.
async fn reconcile_after_target_change(
    target: ExecutionTarget,
    change: impl FnOnce(&mut ExecutionTarget),
) -> TargetChangeOutcome {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    desired.set_execution_target(target.clone());
    let runtime = RetainedGroupRuntime::default();
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert("application-target-one", runtime.clone())
        .expect("Runtime adapter");
    let controller = TestController::new(
        Arc::new(
            CatalogBuilder::new()
                .application("open-webui", application())
                .build()
                .expect("Catalog"),
        ),
        desired.clone(),
        current.clone(),
        runtimes.build(),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("Apps controller");
    let state = |current: &InMemoryCurrentState| {
        current.snapshot().expect("current state").deployments[0]
            .state
            .clone()
            .expect("deployment state")
    };

    controller
        .create_deployment(CreateApplicationDeploymentRequest {
            application_id: "open-webui".to_owned(),
            placement: Some(exact_placement()),
            ..Default::default()
        })
        .await
        .expect("deployment creation");
    let retained_devices = desired.snapshot().expect("desired state").deployments[0]
        .snapshot
        .as_ref()
        .expect("snapshot")
        .accelerator_device_ids
        .clone();
    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation");
    let before = state(&current);
    let calls_before_change = runtime.calls();

    let retained = desired.snapshot().expect("desired state").deployments[0].clone();
    let mut changed = target;
    change(&mut changed);
    let changed_site = Site {
        execution_targets: vec![changed.clone()],
        ..site()
    };
    desired.set_execution_target(changed);
    controller
        .realizer
        .reconcile()
        .await
        .expect("reconciliation after the device change");
    let after = state(&current);
    let calls_after_change = runtime.calls();

    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
    TargetChangeOutcome {
        retained,
        changed_site,
        retained_devices,
        before,
        after,
        calls_before_change,
        calls_after_change,
    }
}

struct TargetChangeOutcome {
    retained: ApplicationDeploymentDeclaration,
    changed_site: Site,
    retained_devices: Vec<String>,
    before: ApplicationDeploymentState,
    after: ApplicationDeploymentState,
    calls_before_change: Vec<(&'static str, dotcore_runtime::WorkloadGroupLaunch)>,
    calls_after_change: Vec<(&'static str, dotcore_runtime::WorkloadGroupLaunch)>,
}

impl TargetChangeOutcome {
    /// Asserts the second pass reported the target-compatibility failure without touching the
    /// runtime: lifecycle `Unavailable`, and no group created or removed after the first pass.
    fn assert_target_incompatible(&self) {
        assert_ne!(self.before.stage, "target-compatibility");
        assert_eq!(self.after.stage, "target-compatibility");
        assert_eq!(
            self.after.lifecycle_state,
            ApplicationLifecycleState::Unavailable as i32
        );
        assert_eq!(self.calls_after_change, self.calls_before_change);
    }

    /// Asserts the deployment retained and launched the original device set, then failed the
    /// retained-target recheck without recomputing or recreating its group.
    fn assert_incompatible(&self) {
        assert_eq!(self.retained_devices, vec!["nvidia.com/gpu=0".to_owned()]);
        assert_eq!(self.calls_before_change.len(), 1);
        let (call, launch) = &self.calls_before_change[0];
        assert_eq!(*call, "create");
        assert_eq!(
            launch.execution_target.accelerator_device_ids,
            vec!["nvidia.com/gpu=0".to_owned()]
        );
        self.assert_target_incompatible();
    }
}

/// The application execution target bound to the Docker application runtime with `devices`.
fn docker_application_target(devices: Vec<String>) -> ExecutionTarget {
    let mut target = application_execution_target();
    target.accelerator_device_ids = devices;
    target.runtime_binding = Some(execution_target::RuntimeBinding::ApplicationRuntime(
        ApplicationRuntimeBinding {
            adapter: Some(application_runtime_binding::Adapter::DockerRuntime(
                DockerApplicationRuntimeAdapter {},
            )),
        },
    ));
    target
}

/// The workload changes `changes` received since it subscribed, up to now. A removal published
/// as a marker bounds the read, so it never waits for a change that will not come.
async fn announced_changes(
    realizer: &ApplicationRealizer,
    changes: &mut crate::deployment_logs::WorkloadChanges,
) -> Vec<crate::deployment_logs::WorkloadChange> {
    realizer.lifecycle.removed("open-webui-1");
    let mut announced = Vec::new();
    while let Some(change) = changes.next().await {
        match change.expect("no missed workload change") {
            crate::deployment_logs::WorkloadChange::Removed => break,
            change => announced.push(change),
        }
    }
    announced
}

/// The announcement that one unit was created or started.
fn started(unit: &str) -> crate::deployment_logs::WorkloadChange {
    crate::deployment_logs::WorkloadChange::Started {
        source_name: unit.to_owned(),
    }
}

/// A deployment whose web service reads one configured value, `api_url`, so two values give two
/// launches of the same group.
fn configured_deployment(
    desired_state: ApplicationDeploymentDesiredState,
    api_url: &str,
) -> ApplicationDeploymentDeclaration {
    let mut declaration = deployment(desired_state);
    let service = &mut declaration
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0];
    service.configuration_bindings = vec![ApplicationConfigurationBinding {
        binding_name: "api".to_owned(),
        environment_variable: "API_URL".to_owned(),
        source: Some(
            application_configuration_binding::Source::ResolvedValueName(
                "configured-api".to_owned(),
            ),
        ),
        input: None,
    }];
    declaration.configuration_attachments = vec![ApplicationConfigurationAttachment {
        service_name: "web".to_owned(),
        binding_name: "api".to_owned(),
        environment_variable: "API_URL".to_owned(),
        value: api_url.to_owned(),
    }];
    declaration
}
