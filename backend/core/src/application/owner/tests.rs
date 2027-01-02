use std::{
    fs,
    net::Ipv4Addr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use dotcore_catalog::{CatalogBuilder, OciArtifactPolicy};
use dotcore_proto::dotcore::application::private::v1::ApplicationSecretAttachment;
use dotcore_proto::dotcore::{
    application::private::v1::{ApplicationLifecycleObservation, ApplicationStatusStage},
    application::v1::{
        ApplicationDeploymentDeclaration, ApplicationDeploymentDesiredState,
        ApplicationDeploymentState, ApplicationLifecycleState, ApplicationReadinessState,
        ApplicationSelectedInferenceRoute, ApplicationServiceAcceleratorMemory,
        ApplicationStorageChoice, CreateApplicationDeploymentRequest, CurrentApplicationDeployment,
        UpdateApplicationDeploymentMetadataRequest,
        application_deployment_service_server::ApplicationDeploymentService as ApplicationServiceContract,
    },
    catalog::v1::{
        ApplicationConfigurationBinding, ParameterValue, StoragePlacement,
        application_configuration_binding, parameter_value,
    },
    deployment::v1::{
        AcceleratorMemoryDeviceUsage, AcceleratorMemoryObservation, AcceleratorMemoryUnavailable,
        AcceleratorMemoryUsageSet, ArtifactPreparationPolicy, ExactPlacement,
        accelerator_memory_observation,
    },
    site::{private::v1::DesiredViewRejectionCode, v1::execution_target},
};
use dotcore_runtime::{
    WorkloadGroupObservation, WorkloadUnitName, test_support::exposed_environment,
};
use dotcore_site::{
    node::target_inventory::{
        RuntimePlatformObservation, StaticTargetCapabilitySource, TargetCapabilityInventory,
        TargetCapabilityReconciler,
    },
    repository::{SiteRepository, SiteRepositoryError, SiteWriteFault},
    store::{FileCurrentState, InMemoryCurrentState},
    view::{
        contract::application_cleanup_evidence, desired::view_rejection_message,
        fencing::NodeIncarnation,
    },
};
use tonic::Request;

use super::*;
use crate::application::ApplicationLifecycleController;
use crate::application::deployment_state::*;
use crate::application::realizer::launch::workload_group_launch;
use crate::application::repository::{
    ApplicationDeclarationRepository, ApplicationLifecycleGenerations, ApplicationRepositoryError,
    CurrentApplicationRepository,
};
use crate::application::test_support::*;
use crate::application::{
    ApplicationConfigurationSources, ApplicationControllerConfiguration,
    InferenceRouteResolutionError, ParameterRejection,
};
use dotcore_proto::google::protobuf::Timestamp;
use std::collections::BTreeMap;

#[tokio::test]
async fn public_application_metadata_update_reports_uncertain_after_memory_acceptance() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Present);
    desired
        .upsert(deployment.clone(), 0)
        .expect("present desired deployment");
    let current_before = current.snapshot().expect("current state before metadata");
    desired.fail_next_upsert(TestDeclarationWriteFailure::OutcomeUncertain);
    let controller = owner_controller(desired.clone(), current.clone());
    let controller = std::sync::Arc::new(controller);
    let service = crate::application::service::ApplicationService::new(
        controller.clone(),
        controller.clone(),
        controller,
        crate::management_logs::ManagementLogAdmission::new(),
    );

    let error = ApplicationServiceContract::update_application_deployment_metadata(
        &service,
        Request::new(UpdateApplicationDeploymentMetadataRequest {
            application_deployment_id: deployment.application_deployment_id.clone(),
            metadata: Some(
                dotcore_proto::dotcore::application::v1::ApplicationDeploymentMetadata {
                    display_name: Some("accepted in memory".to_owned()),
                },
            ),
            update_mask: Some(dotcore_proto::google::protobuf::FieldMask {
                paths: vec!["display_name".to_owned()],
            }),
        }),
    )
    .await
    .expect_err("uncertain desired persistence");
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(
        error.message(),
        "Application lifecycle outcome is uncertain. Retry the operation or inspect current state."
    );

    let desired_after = desired.snapshot().expect("authoritative desired memory");
    assert_eq!(
        desired_after
            .deployments
            .iter()
            .find(|value| value.application_deployment_id == deployment.application_deployment_id)
            .expect("accepted deployment")
            .application_deployment_name,
        "accepted in memory"
    );
    assert_eq!(
        current.snapshot().expect("current state after metadata"),
        current_before
    );
    drop(service);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn pause_and_resume_operations_are_idempotent_and_clear_public_endpoint() {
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
    let group = match running_group(
        &launch,
        dotcore_runtime::RuntimeBackendId("runtime/test".to_owned()),
    ) {
        WorkloadGroupObservation::Observed(group) => group,
        _ => unreachable!("running group helper returns observed group"),
    };
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(ready_state(
                    &group,
                    dotcore_proto::dotcore::application::v1::ApplicationEndpoint {
                        url: "http://127.0.0.1:8080".to_owned(),
                    },
                )),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("current deployment");
    let controller = owner_controller(desired.clone(), current.clone());

    let paused = controller
        .pause_deployment(deployment.application_deployment_id.clone())
        .await
        .expect("pause acceptance");
    assert_eq!(
        paused.desired_state,
        ApplicationDeploymentDesiredState::Paused as i32
    );
    let paused_state = paused.state.expect("paused state");
    assert_eq!(
        paused_state.lifecycle_state,
        ApplicationLifecycleState::Pausing as i32
    );
    assert_eq!(
        paused_state.readiness_state,
        ApplicationReadinessState::NotReady as i32
    );
    assert_eq!(paused_state.endpoint, None);
    assert_eq!(paused_state.steps, None);

    let repeated_pause = controller
        .pause_deployment(deployment.application_deployment_id.clone())
        .await
        .expect("idempotent pause");
    assert_eq!(
        repeated_pause
            .state
            .expect("repeated pause state")
            .lifecycle_state,
        ApplicationLifecycleState::Pausing as i32
    );

    let resumed = controller
        .resume_deployment(deployment.application_deployment_id.clone())
        .await
        .expect("resume acceptance");
    assert_eq!(
        resumed.desired_state,
        ApplicationDeploymentDesiredState::Present as i32
    );
    assert_eq!(
        resumed
            .state
            .as_ref()
            .expect("resume state")
            .lifecycle_state,
        ApplicationLifecycleState::Starting as i32
    );
    assert_eq!(
        resumed.state.as_ref().expect("resume state").steps,
        Some(start_steps(0)),
        "an accepted resume is on its first step until its node prepares the image"
    );

    let repeated_resume = controller
        .resume_deployment(deployment.application_deployment_id)
        .await
        .expect("idempotent resume");
    assert_eq!(repeated_resume, resumed);
    assert_eq!(desired.resume_calls(), 1);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn pause_persistence_fault_keeps_authoritative_intent_suppressed_and_retry_is_projection_only()
 {
    for failure in [
        TestPauseFailure::Storage,
        TestPauseFailure::OutcomeUncertain,
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let deployment = deployment(ApplicationDeploymentDesiredState::Present);
        desired
            .upsert(deployment.clone(), 0)
            .expect("desired deployment");
        current
            .upsert(
                CurrentApplicationDeployment {
                    application_deployment_id: deployment.application_deployment_id.clone(),
                    record_revision: 0,
                    state: Some(stale_ready_state()),
                    reconciled_lifecycle_generation: None,
                },
                None,
            )
            .expect("current deployment");
        let controller = owner_controller(desired.clone(), current.clone());
        desired.fail_next_pause(failure);

        let result = controller
            .pause_deployment(deployment.application_deployment_id.clone())
            .await;

        match failure {
            TestPauseFailure::Storage => assert!(matches!(
                result,
                Err(ApplicationLifecycleError::Configuration(_))
            )),
            TestPauseFailure::OutcomeUncertain => assert!(matches!(
                result,
                Err(ApplicationLifecycleError::OutcomeUncertain(_))
            )),
        }
        assert_eq!(
            desired
                .snapshot()
                .expect("authoritative intent")
                .deployments[0]
                .desired_state,
            ApplicationDeploymentDesiredState::Paused as i32
        );
        let recorded = current.snapshot().expect("pause current state").deployments[0]
            .state
            .clone()
            .expect("pause state");
        assert_suppressed(&recorded, ApplicationLifecycleState::Pausing);

        let listed = controller
            .list_deployments()
            .await
            .expect("safe list after pause fault");
        assert_suppressed(
            listed[0].state.as_ref().expect("listed state"),
            ApplicationLifecycleState::Pausing,
        );
        let fetched = controller
            .get_deployment(deployment.application_deployment_id.clone())
            .await
            .expect("safe get after pause fault");
        assert_suppressed(
            fetched.state.as_ref().expect("fetched state"),
            ApplicationLifecycleState::Pausing,
        );

        let retried = controller
            .pause_deployment(deployment.application_deployment_id.clone())
            .await
            .expect("pause retry");
        assert_eq!(desired.pause_calls(), 1);
        assert_eq!(retried.state, Some(recorded));
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn resume_desired_persistence_faults_retry_starting_without_replaying_present_intent() {
    for failure in [
        TestResumeFailure::Write,
        TestResumeFailure::Rename,
        TestResumeFailure::Sync,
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
        current
            .upsert(
                CurrentApplicationDeployment {
                    application_deployment_id: deployment.application_deployment_id.clone(),
                    record_revision: 0,
                    state: Some(stale_paused_state(ApplicationLifecycleState::Paused)),
                    reconciled_lifecycle_generation: None,
                },
                None,
            )
            .expect("paused current deployment");
        let controller = owner_controller(desired.clone(), current.clone());
        desired.fail_next_resume(failure);

        let result = controller
            .resume_deployment(deployment.application_deployment_id.clone())
            .await;

        match failure {
            TestResumeFailure::Write | TestResumeFailure::Rename => assert!(matches!(
                result,
                Err(ApplicationLifecycleError::Configuration(_))
            )),
            TestResumeFailure::Sync => assert!(matches!(
                result,
                Err(ApplicationLifecycleError::OutcomeUncertain(_))
            )),
        }
        assert_eq!(
            desired
                .snapshot()
                .expect("authoritative desired intent")
                .deployments[0]
                .desired_state,
            ApplicationDeploymentDesiredState::Present as i32
        );
        let persisted = current
            .snapshot()
            .expect("paused current state")
            .deployments[0]
            .state
            .clone()
            .expect("paused state");
        assert_eq!(
            persisted.lifecycle_state,
            ApplicationLifecycleState::Paused as i32
        );
        assert_eq!(
            persisted.readiness_state,
            ApplicationReadinessState::Ready as i32
        );

        let listed = controller
            .list_deployments()
            .await
            .expect("safe list after desired persistence fault");
        assert_suppressed(
            listed[0].state.as_ref().expect("listed state"),
            ApplicationLifecycleState::Starting,
        );

        let retried = controller
            .resume_deployment(deployment.application_deployment_id.clone())
            .await
            .expect("resume retry");
        assert_suppressed(
            retried.state.as_ref().expect("retry state"),
            ApplicationLifecycleState::Starting,
        );
        let recorded = current
            .snapshot()
            .expect("starting current state")
            .deployments[0]
            .clone();
        assert_eq!(recorded.record_revision, 2);
        assert_suppressed(
            recorded.state.as_ref().expect("starting state"),
            ApplicationLifecycleState::Starting,
        );
        assert_eq!(desired.resume_calls(), 1);
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn resume_current_state_fault_retries_starting_without_returning_present_paused() {
    for lifecycle in [
        ApplicationLifecycleState::Pausing,
        ApplicationLifecycleState::Paused,
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = FailingCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let deployment = deployment(ApplicationDeploymentDesiredState::Paused);
        desired
            .upsert(deployment.clone(), 0)
            .expect("paused desired deployment");
        current
            .upsert(
                CurrentApplicationDeployment {
                    application_deployment_id: deployment.application_deployment_id.clone(),
                    record_revision: 0,
                    state: Some(stale_paused_state(lifecycle)),
                    reconciled_lifecycle_generation: None,
                },
                None,
            )
            .expect("paused current deployment");
        let controller = owner_controller(desired.clone(), current.clone());
        current.fail_next_upsert(TestCurrentWriteFailure::Storage);

        assert!(matches!(
            controller
                .resume_deployment(deployment.application_deployment_id.clone())
                .await,
            Err(ApplicationLifecycleError::OutcomeUncertain(_))
        ));
        assert_eq!(
            desired
                .snapshot()
                .expect("authoritative desired intent")
                .deployments[0]
                .desired_state,
            ApplicationDeploymentDesiredState::Present as i32
        );
        assert_eq!(
            current
                .snapshot()
                .expect("paused current state")
                .deployments[0]
                .state
                .as_ref()
                .expect("paused state")
                .lifecycle_state,
            lifecycle as i32
        );

        let listed = controller
            .list_deployments()
            .await
            .expect("safe list after current state fault");
        assert_suppressed(
            listed[0].state.as_ref().expect("listed state"),
            ApplicationLifecycleState::Starting,
        );

        let retried = controller
            .resume_deployment(deployment.application_deployment_id.clone())
            .await
            .expect("resume retry");
        assert_suppressed(
            retried.state.as_ref().expect("retry state"),
            ApplicationLifecycleState::Starting,
        );
        let recorded = current
            .snapshot()
            .expect("starting current state")
            .deployments[0]
            .clone();
        assert_eq!(recorded.record_revision, 2);
        assert_suppressed(
            recorded.state.as_ref().expect("starting state"),
            ApplicationLifecycleState::Starting,
        );
        assert_eq!(desired.resume_calls(), 1);
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn lifecycle_intent_holds_over_a_node_status_accepted_right_after_its_read() {
    for operation in ["pause", "resume", "remove"] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = FailingCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let (desired_state, current_state) = match operation {
            "resume" => (
                ApplicationDeploymentDesiredState::Paused,
                stale_paused_state(ApplicationLifecycleState::Paused),
            ),
            _ => (
                ApplicationDeploymentDesiredState::Present,
                stale_ready_state(),
            ),
        };
        let deployment = deployment(desired_state);
        let deployment_id = deployment.application_deployment_id.clone();
        desired
            .upsert(deployment.clone(), 0)
            .expect("desired deployment");
        let record = |state| CurrentApplicationDeployment {
            application_deployment_id: deployment_id.clone(),
            record_revision: 0,
            state: Some(state),
            reconciled_lifecycle_generation: None,
        };
        current
            .upsert(record(current_state.clone()), None)
            .expect("current deployment");
        let controller = owner_controller(desired.clone(), current.clone());
        current.accept_status_after_next_read(&desired, record(current_state));

        let accepted = match operation {
            "pause" => controller.pause_deployment(deployment_id.clone()).await,
            "resume" => controller.resume_deployment(deployment_id.clone()).await,
            _ => controller.remove_deployment(deployment_id.clone()).await,
        };

        accepted.unwrap_or_else(|error| panic!("{operation} intent recorded: {error:?}"));
        // The status was waiting for the declaration guard and lands after the intent.
        assert!(current.accept_pending_status(), "{operation}");
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn application_producers_retain_repository_sources_without_interpolation() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Present);
    desired
        .upsert(deployment.clone(), 0)
        .expect("desired deployment");
    let controller = owner_controller(desired.clone(), current);
    desired.fail_next_pause(TestPauseFailure::Storage);

    let error = controller
        .pause_deployment(deployment.application_deployment_id)
        .await
        .expect_err("injected desired persistence failure");
    assert!(std::error::Error::source(&error).is_some());
    let ApplicationLifecycleError::Configuration(source) = error else {
        panic!("desired persistence failure must be a configuration error");
    };

    assert_eq!(
        source.to_string(),
        "Application desired state persistence failed"
    );
    assert!(matches!(
        source.downcast_ref::<ApplicationRepositoryError>(),
        Some(ApplicationRepositoryError::Storage { .. })
    ));
    assert_eq!(
        source.chain().last().expect("repository leaf").to_string(),
        "injected desired write failure"
    );
    assert!(
        !source
            .to_string()
            .contains("injected desired write failure")
    );

    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn pause_current_state_fault_retries_pausing_without_replaying_paused_intent() {
    for failure in [
        TestCurrentWriteFailure::Storage,
        TestCurrentWriteFailure::OutcomeUncertain,
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = FailingCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
        let deployment = deployment(ApplicationDeploymentDesiredState::Present);
        desired
            .upsert(deployment.clone(), 0)
            .expect("present desired deployment");
        let stale = ApplicationDeploymentState {
            started_at: Some(Timestamp {
                seconds: 101,
                nanos: 102,
            }),
            updated_at: Some(Timestamp {
                seconds: 103,
                nanos: 104,
            }),
            ..stale_ready_state()
        };
        current
            .upsert(
                CurrentApplicationDeployment {
                    application_deployment_id: deployment.application_deployment_id.clone(),
                    record_revision: 0,
                    state: Some(stale.clone()),
                    reconciled_lifecycle_generation: None,
                },
                None,
            )
            .expect("ready current deployment");
        let controller = owner_controller(desired.clone(), current.clone());
        current.fail_next_upsert(failure);

        let result = controller
            .pause_deployment(deployment.application_deployment_id.clone())
            .await;

        let source = match result {
            Err(ApplicationLifecycleError::OutcomeUncertain(source)) => source,
            other => {
                panic!("Pause should report an outcome-uncertain current-state write: {other:?}")
            }
        };
        assert_eq!(
            source.to_string(),
            "Pause accepted application desired state but could not persist current state; retry the operation"
        );
        assert!(source.chain().nth(1).is_some());
        assert_eq!(
            desired
                .snapshot()
                .expect("authoritative paused intent")
                .deployments[0]
                .desired_state,
            ApplicationDeploymentDesiredState::Paused as i32
        );
        let unmodified = current
            .snapshot()
            .expect("unchanged ready current state")
            .deployments[0]
            .clone();
        assert_eq!(unmodified.record_revision, 1);
        assert_eq!(unmodified.state, Some(stale.clone()));

        let retried = controller
            .pause_deployment(deployment.application_deployment_id.clone())
            .await
            .expect("pause retry");

        let repaired = current
            .snapshot()
            .expect("repaired pausing current state")
            .deployments[0]
            .clone();
        assert_eq!(desired.pause_calls(), 1);
        assert_eq!(repaired.record_revision, 2);
        let repaired_state = repaired.state.expect("repaired pausing state");
        assert_suppressed(&repaired_state, ApplicationLifecycleState::Pausing);
        assert_eq!(repaired_state.started_at, stale.started_at);
        assert_eq!(retried.state, Some(repaired_state));
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn paused_pause_retry_is_a_true_current_state_no_op() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let deployment = deployment(ApplicationDeploymentDesiredState::Paused);
    desired
        .upsert(deployment.clone(), 0)
        .expect("paused desired deployment");
    let pausing = pausing_state(None);
    let paused = paused_state(Some(&pausing));
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(paused),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("paused current deployment");
    let controller = owner_controller(desired.clone(), current.clone());
    let before = current
        .snapshot()
        .expect("paused current snapshot")
        .deployments[0]
        .clone();

    let retried = controller
        .pause_deployment(deployment.application_deployment_id)
        .await
        .expect("idempotent paused retry");

    assert_eq!(desired.pause_calls(), 0);
    assert_eq!(retried.state, before.state);
    assert_eq!(
        current
            .snapshot()
            .expect("unchanged paused current state")
            .deployments[0],
        before
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn list_and_get_sanitize_stale_ready_projection_for_paused_and_teardown_intent() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let paused = deployment(ApplicationDeploymentDesiredState::Paused);
    let mut teardown = paused.clone();
    teardown.application_deployment_id = "open-webui-2".to_owned();
    teardown.application_deployment_name = "open-webui-2".to_owned();
    teardown.desired_state = ApplicationDeploymentDesiredState::Teardown as i32;
    desired.upsert(paused.clone(), 0).expect("paused desired");
    desired
        .upsert(teardown.clone(), 1)
        .expect("teardown desired");
    for deployment in [&paused, &teardown] {
        current
            .upsert(
                CurrentApplicationDeployment {
                    application_deployment_id: deployment.application_deployment_id.clone(),
                    record_revision: 0,
                    state: Some(stale_ready_state()),
                    reconciled_lifecycle_generation: None,
                },
                None,
            )
            .expect("stale current deployment");
    }
    let controller = owner_controller(desired, current);

    let listed = controller
        .list_deployments()
        .await
        .expect("safe deployment list");
    assert_suppressed(
        listed[0].state.as_ref().expect("paused list state"),
        ApplicationLifecycleState::Pausing,
    );
    assert_suppressed(
        listed[1].state.as_ref().expect("teardown list state"),
        ApplicationLifecycleState::Stopping,
    );
    let fetched = controller
        .get_deployment(teardown.application_deployment_id)
        .await
        .expect("safe teardown get");
    assert_suppressed(
        fetched.state.as_ref().expect("teardown get state"),
        ApplicationLifecycleState::Stopping,
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn list_omits_teardown_declaration_without_current_record() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let present = deployment(ApplicationDeploymentDesiredState::Present);
    let mut finalized = present.clone();
    finalized.application_deployment_id = "open-webui-2".to_owned();
    finalized.application_deployment_name = "open-webui-2".to_owned();
    finalized.desired_state = ApplicationDeploymentDesiredState::Teardown as i32;
    desired.upsert(present.clone(), 0).expect("present desired");
    desired
        .upsert(finalized.clone(), 1)
        .expect("teardown desired");
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: present.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(stale_ready_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("present current deployment");
    let controller = owner_controller(desired, current);

    let listed = controller
        .list_deployments()
        .await
        .expect("list while teardown finalized");
    assert_eq!(
        listed
            .iter()
            .map(|deployment| (
                deployment.application_deployment_id.as_str(),
                deployment.desired_state
            ))
            .collect::<Vec<_>>(),
        vec![(
            present.application_deployment_id.as_str(),
            ApplicationDeploymentDesiredState::Present as i32
        )]
    );
    assert!(matches!(
        controller
            .get_deployment(finalized.application_deployment_id)
            .await,
        Err(ApplicationLifecycleError::NotFound)
    ));
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn list_reports_configuration_error_for_present_declaration_without_current_record() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    desired
        .upsert(deployment(ApplicationDeploymentDesiredState::Present), 0)
        .expect("present desired");
    let controller = owner_controller(desired, current);

    let error = controller
        .list_deployments()
        .await
        .expect_err("missing current record");
    assert!(matches!(error, ApplicationLifecycleError::Configuration(_)));
    assert_eq!(
        error.to_string(),
        "Application lifecycle configuration failed: Application deployment declaration has no current-state record"
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn persisted_paused_site_yaml_is_authoritative_after_controller_restart() {
    let directory = test_directory();
    let path = directory.join("site.yaml");
    let deployment = deployment(ApplicationDeploymentDesiredState::Present);
    let mut persisted_site = site();
    persisted_site.application_deployments = vec![deployment.clone()];
    dotcore_site::test_support::write_site(&path, &persisted_site);
    let desired = SiteRepository::load(&path, crate::test_support::site_declaration_rules())
        .expect("desired site repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    // Startup resync seeds the durable high-water from the persisted generation 1.
    current
        .reserve_lifecycle_generation(&deployment.application_deployment_id)
        .expect("resynced lifecycle high-water");
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(stale_ready_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("current deployment");
    let controller = owner_controller(desired, current.clone());

    controller
        .pause_deployment(deployment.application_deployment_id.clone())
        .await
        .expect("durable pause");
    let revision = current.snapshot().expect("pause state").deployments[0].record_revision;
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(stale_ready_state()),
                reconciled_lifecycle_generation: None,
            },
            Some(revision),
        )
        .expect("stale state after shutdown");
    drop(controller);

    let restarted = owner_controller(
        SiteRepository::load(&path, crate::test_support::site_declaration_rules())
            .expect("reloaded site repository"),
        current,
    );
    let deployment = restarted
        .get_deployment(deployment.application_deployment_id)
        .await
        .expect("paused deployment after restart");
    assert_eq!(
        deployment.desired_state,
        ApplicationDeploymentDesiredState::Paused as i32
    );
    assert_suppressed(
        deployment.state.as_ref().expect("safe restart state"),
        ApplicationLifecycleState::Pausing,
    );
    drop(restarted);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn failed_real_repository_resume_retains_present_memory_while_reload_is_paused() {
    let directory = test_directory();
    let path = directory.join("site.yaml");
    let deployment = deployment(ApplicationDeploymentDesiredState::Paused);
    let mut persisted_site = site();
    persisted_site.application_deployments = vec![deployment.clone()];
    let persisted_contents = dotcore_proto::yaml::to_string(&persisted_site).expect("site YAML");
    fs::write(&path, &persisted_contents).expect("write site YAML");
    let desired = SiteRepository::load(&path, crate::test_support::site_declaration_rules())
        .expect("desired site repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    // Startup resync seeds the durable high-water from the persisted generation 1.
    current
        .reserve_lifecycle_generation(&deployment.application_deployment_id)
        .expect("resynced lifecycle high-water");
    current
        .upsert(
            CurrentApplicationDeployment {
                application_deployment_id: deployment.application_deployment_id.clone(),
                record_revision: 0,
                state: Some(stale_paused_state(ApplicationLifecycleState::Paused)),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("paused current deployment");
    let controller = owner_controller(desired.clone(), current);
    fs::remove_file(&path).expect("remove site YAML before injected rename failure");
    fs::create_dir(&path).expect("block site YAML replacement");

    assert!(matches!(
        controller
            .resume_deployment(deployment.application_deployment_id.clone())
            .await,
        Err(ApplicationLifecycleError::Configuration(_))
    ));
    assert_eq!(
        ApplicationDeclarationRepository::snapshot(&desired)
            .expect("authoritative desired intent")
            .deployments[0]
            .desired_state,
        ApplicationDeploymentDesiredState::Present as i32
    );

    fs::remove_dir(&path).expect("remove replacement blocker");
    fs::write(&path, persisted_contents).expect("restore persisted site YAML");
    drop(controller);
    let reloaded = SiteRepository::load(&path, crate::test_support::site_declaration_rules())
        .expect("reloaded site repository");
    assert_eq!(
        ApplicationDeclarationRepository::snapshot(&reloaded)
            .expect("reloaded desired intent")
            .deployments[0]
            .desired_state,
        ApplicationDeploymentDesiredState::Paused as i32
    );
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn lifecycle_generations_advance_and_survive_restart() {
    let directory = test_directory();
    let path = write_lifecycle_site(&directory, vec![generation_deployment(1)]);
    let current =
        FileCurrentState::open_at_startup(&path, &crate::test_support::site_declaration_rules())
            .expect("current state");
    assert_eq!(application_high_water(&current), Some(1));
    let controller = owner_controller(
        SiteRepository::load(&path, crate::test_support::site_declaration_rules())
            .expect("desired site repository"),
        current.clone(),
    );

    controller
        .pause_deployment("open-webui-1".to_owned())
        .await
        .expect("pause");
    assert_eq!(
        declared_lifecycle(&path),
        (ApplicationDeploymentDesiredState::Paused, 2)
    );
    controller
        .pause_deployment("open-webui-1".to_owned())
        .await
        .expect("repeated pause");
    assert_eq!(
        declared_lifecycle(&path),
        (ApplicationDeploymentDesiredState::Paused, 2)
    );
    controller
        .resume_deployment("open-webui-1".to_owned())
        .await
        .expect("resume");
    assert_eq!(
        declared_lifecycle(&path),
        (ApplicationDeploymentDesiredState::Present, 3)
    );
    controller
        .remove_deployment("open-webui-1".to_owned())
        .await
        .expect("teardown");
    assert_eq!(
        declared_lifecycle(&path),
        (ApplicationDeploymentDesiredState::Teardown, 4)
    );
    assert_eq!(application_high_water(&current), Some(4));
    drop(controller);
    drop(current);

    let restarted =
        FileCurrentState::open_at_startup(&path, &crate::test_support::site_declaration_rules())
            .expect("restarted current state");
    assert_eq!(application_high_water(&restarted), Some(4));
    drop(restarted);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn burned_lifecycle_generation_is_never_reused_after_restart() {
    let directory = test_directory();
    let path = write_lifecycle_site(&directory, vec![generation_deployment(1)]);
    let current =
        FileCurrentState::open_at_startup(&path, &crate::test_support::site_declaration_rules())
            .expect("current state");
    let (desired, faults) =
        SiteRepository::load_with_write_faults_for_test(&path).expect("faulting site repository");
    faults.push(SiteWriteFault::Storage);
    let controller = owner_controller(desired, current.clone());

    assert!(
        controller
            .pause_deployment("open-webui-1".to_owned())
            .await
            .is_err()
    );
    assert_eq!(
        declared_lifecycle(&path),
        (ApplicationDeploymentDesiredState::Present, 1)
    );
    assert_eq!(application_high_water(&current), Some(2));
    drop(controller);
    drop(current);

    let current =
        FileCurrentState::open_at_startup(&path, &crate::test_support::site_declaration_rules())
            .expect("restarted current state");
    assert_eq!(application_high_water(&current), Some(2));
    let restarted = owner_controller(
        SiteRepository::load(&path, crate::test_support::site_declaration_rules())
            .expect("reloaded site repository"),
        current.clone(),
    );
    restarted
        .pause_deployment("open-webui-1".to_owned())
        .await
        .expect("pause after restart");
    assert_eq!(
        declared_lifecycle(&path),
        (ApplicationDeploymentDesiredState::Paused, 3)
    );
    drop(restarted);
    drop(current);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[test]
fn application_declarations_without_a_lifecycle_generation_are_rejected() {
    let directory = test_directory();
    let path = write_lifecycle_site(&directory, vec![generation_deployment(0)]);

    assert!(matches!(
        SiteRepository::load(&path, crate::test_support::site_declaration_rules()),
        Err(SiteRepositoryError::InvalidSite(_))
    ));
    let mut deployments = Vec::new();
    assert!(matches!(
        crate::application::repository::upsert_declaration(
            &mut deployments,
            generation_deployment(0)
        ),
        Err(ApplicationRepositoryError::InvalidState)
    ));
    assert_eq!(deployments, Vec::new());
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn pause_and_resume_reject_teardown_without_mutation() {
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
                state: Some(stopping_state()),
                reconciled_lifecycle_generation: None,
            },
            None,
        )
        .expect("current deployment");
    let controller = owner_controller(desired.clone(), current.clone());

    assert!(matches!(
        controller
            .pause_deployment(deployment.application_deployment_id.clone())
            .await,
        Err(ApplicationLifecycleError::FailedPrecondition)
    ));
    assert!(matches!(
        controller
            .resume_deployment(deployment.application_deployment_id.clone())
            .await,
        Err(ApplicationLifecycleError::FailedPrecondition)
    ));
    assert_eq!(
        desired.snapshot().expect("desired state").deployments[0].desired_state,
        ApplicationDeploymentDesiredState::Teardown as i32
    );
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[test]
fn resolved_urls_name_the_hosts_each_hosting_node_and_the_manager_reach() {
    let mut site = node_site(Vec::new());
    let mut split = site.nodes[1].clone();
    split.node_id = "node-two".to_owned();
    split.host = "10.0.0.3".to_owned();
    split.manager_host = "100.64.0.76".to_owned();
    site.nodes.push(split);
    let mut named = site.nodes[1].clone();
    named.node_id = "node-three".to_owned();
    named.host = "10.0.0.4".to_owned();
    named.manager_host = "manager.other.ts.net".to_owned();
    site.nodes.push(named);
    let sources = ApplicationConfigurationSources::new(
        dotcore_domain::SiteNodeHost::parse("manager.example.ts.net").expect("manager host"),
        6421,
    );
    let port = std::num::NonZeroU16::new(31_234).expect("nonzero port");
    let resolve = |name: &str, site_node_id: &str| sources.resolve(name, &site, site_node_id, port);

    assert_eq!(
        resolve("configured-inference-openai-base-url", "manager-node").as_deref(),
        Some("http://manager.example.ts.net:6421/v1")
    );
    assert_eq!(
        resolve("configured-inference-openai-base-url", "node-one").as_deref(),
        Some("http://manager.example.ts.net:6421/v1")
    );
    assert_eq!(
        resolve("configured-inference-openai-base-url", "node-two").as_deref(),
        Some("http://100.64.0.76:6421/v1")
    );
    assert_eq!(
        resolve("configured-inference-openai-base-url", "node-three").as_deref(),
        Some("http://manager.other.ts.net:6421/v1")
    );
    assert_eq!(
        resolve("configured-inference-openai-base-url", "unknown-node"),
        None
    );
    assert_eq!(
        resolve("published-endpoint-url", "manager-node").as_deref(),
        Some("http://127.0.0.1:31234")
    );
    assert_eq!(
        resolve("published-endpoint-url", "node-two").as_deref(),
        Some("http://10.0.0.3:31234")
    );
    assert_eq!(
        resolve("published-endpoint-url", "node-three").as_deref(),
        Some("http://10.0.0.4:31234")
    );
    assert_eq!(resolve("published-endpoint-url", "unknown-node"), None);
    assert_eq!(resolve("unknown-source", "node-one"), None);
}

#[tokio::test]
async fn worker_deployment_retains_its_manager_inference_connection_until_removal() {
    use dotcore_proto::dotcore::catalog::v1::{
        ApplicationSecretBinding, ApplicationSecretForm, application_secret_binding::Source,
    };
    use dotcore_site::{
        membership::{MachineRemoval, MachineRemovalOutcome, NodeConnectivity},
        private_transport::PeerPins,
    };

    struct OfflineWorker;
    impl NodeConnectivity for OfflineWorker {
        fn is_connected(&self, _: &str) -> bool {
            false
        }
    }
    let directory = crate::test_support::canonical_tempdir().expect("Site directory");
    let (desired, current) = open_node_site_with(directory.path(), |site| {
        site.nodes[1].manager_host = "100.64.0.76".to_owned();
    });
    let mut application = base_url_application();
    application.graph.as_mut().expect("graph").services[0]
        .secret_bindings
        .push(ApplicationSecretBinding {
            binding_name: "inference-key".to_owned(),
            environment_variable: "OPENAI_API_KEY".to_owned(),
            source: Some(Source::InferenceApiKey(
                dotcore_proto::google::protobuf::Empty {},
            )),
            form: ApplicationSecretForm::Plain as i32,
        });
    let controller = ApplicationController::new(
        Arc::new(
            CatalogBuilder::new()
                .oci_artifact_policy(OciArtifactPolicy::Development)
                .application("fixture", application)
                .build()
                .expect("Catalog"),
        ),
        desired.clone(),
        current,
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: node_target_capabilities(),
            configuration_sources: ApplicationConfigurationSources::new(
                dotcore_domain::SiteNodeHost::LOOPBACK,
                6421,
            ),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("manager apps controller");

    let request = || parameter_request(Vec::new());
    let created = controller
        .create_deployment(request())
        .await
        .expect("node-hosted deployment");
    let forgotten = controller
        .create_deployment(request())
        .await
        .expect("another node-hosted deployment");

    assert_eq!(created.selected_inference_route, None);

    let declared = desired
        .application_snapshot()
        .expect("Site")
        .deployments
        .into_iter()
        .find(|declaration| {
            declaration.application_deployment_id == created.application_deployment_id
        })
        .expect("declaration");
    assert_eq!(
        declared
            .configuration_attachments
            .iter()
            .map(|attachment| (attachment.binding_name.as_str(), attachment.value.as_str()))
            .collect::<Vec<_>>(),
        vec![("base-url", "http://100.64.0.76:6421/v1")]
    );

    let private = desired.private_values(&declared).unwrap();
    let launch = workload_group_launch(
        &declared,
        &private.attachments,
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("worker launch");
    let unit = &launch.units[&WorkloadUnitName("web".to_owned())];
    let key = &private.attachments[0].value;
    let environment = exposed_environment(unit);
    assert!(environment["OPENAI_API_KEY"] == *key);
    assert_eq!(
        environment["OPENAI_API_BASE_URL"],
        "http://100.64.0.76:6421/v1"
    );
    assert!(!format!("{unit:?}").contains(key));

    // Watch accepted intent, not reconciliation or worker status.
    let states = Arc::new(Mutex::new(Vec::new()));
    desired.register_change_observer({
        let states = Arc::clone(&states);
        let ids = [
            created.application_deployment_id.clone(),
            forgotten.application_deployment_id,
        ];
        Arc::new(move |site| {
            states
                .lock()
                .expect("observed intent")
                .push(ids.each_ref().map(|id| {
                    site.application_deployments
                        .iter()
                        .find(|deployment| &deployment.application_deployment_id == id)
                        .map(|deployment| deployment.desired_state())
                }));
        })
    });
    controller
        .remove_deployment(created.application_deployment_id)
        .await
        .expect("begin teardown with no worker connected");
    assert_eq!(
        *states.lock().expect("observed intent"),
        [[
            Some(ApplicationDeploymentDesiredState::Teardown),
            Some(ApplicationDeploymentDesiredState::Present)
        ]]
    );

    let removal = MachineRemoval::new(
        desired.clone(),
        directory.path(),
        PeerPins::default(),
        Arc::new(OfflineWorker),
    );
    let outcome = removal
        .remove("node-one", true, false)
        .expect("forget disconnected worker");
    assert!(matches!(outcome, MachineRemovalOutcome::Removed(_)));
    assert_eq!(
        states.lock().expect("observed intent").last(),
        Some(&[None, None])
    );
    assert!(
        desired
            .with_application_deployments(|deployments| deployments.is_empty())
            .expect("site")
    );
}

#[tokio::test]
async fn created_deployments_hold_distinct_published_ports_through_teardown_and_restart() {
    let directory = crate::test_support::canonical_tempdir().expect("Site directory");
    let (desired, current) = open_node_site_with(directory.path(), |_| {});
    let mut webui = application();
    webui.graph.as_mut().expect("graph").services[0]
        .configuration_bindings
        .push(ApplicationConfigurationBinding {
            binding_name: "public-url".to_owned(),
            environment_variable: "PUBLIC_URL".to_owned(),
            source: Some(
                application_configuration_binding::Source::ResolvedValueName(
                    "published-endpoint-url".to_owned(),
                ),
            ),
            input: None,
        });
    let controller = ApplicationController::new(
        Arc::new(
            CatalogBuilder::new()
                .oci_artifact_policy(OciArtifactPolicy::Development)
                .engine_validator(crate::model::engine::declaration_validator())
                .application("open-webui", webui)
                .build()
                .expect("Catalog"),
        ),
        desired.clone(),
        current,
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: node_target_capabilities(),
            configuration_sources: ApplicationConfigurationSources::new(
                dotcore_domain::SiteNodeHost::LOOPBACK,
                6421,
            ),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("manager apps controller");
    let request = || CreateApplicationDeploymentRequest {
        application_id: "open-webui".to_owned(),
        placement: Some(exact_placement()),
        inference_route_id: None,
        expected_inference_route_generation: 0,
        application_deployment_name: None,
        parameter_values: Vec::new(),
        storage_choices: Vec::new(),
    };
    let declared = |desired: &SiteRepository, deployment_id: &str| {
        desired
            .application_snapshot()
            .expect("Site")
            .deployments
            .into_iter()
            .find(|declaration| declaration.application_deployment_id == deployment_id)
            .expect("declaration")
    };

    let (first, second) = tokio::join!(
        controller.create_deployment(request()),
        controller.create_deployment(request())
    );
    let first = declared(&desired, &first.expect("first").application_deployment_id);
    let second = declared(&desired, &second.expect("second").application_deployment_id);
    assert_ne!(first.published_port, second.published_port);
    for declaration in [&first, &second] {
        assert!((30_000..=32_767).contains(&declaration.published_port));
        assert_eq!(
            declaration
                .configuration_attachments
                .iter()
                .map(|attachment| (attachment.binding_name.as_str(), attachment.value.clone()))
                .collect::<Vec<_>>(),
            vec![(
                "public-url",
                format!("http://{WORKER_HOST}:{}", declaration.published_port)
            )]
        );
    }

    controller
        .remove_deployment(first.application_deployment_id.clone())
        .await
        .expect("teardown accepted");
    let third = controller
        .create_deployment(request())
        .await
        .expect("third");
    let third = declared(&desired, &third.application_deployment_id);
    assert!(
        ![first.published_port, second.published_port].contains(&third.published_port),
        "a deployment still tearing down keeps its port"
    );

    let reloaded = SiteRepository::load(
        &directory.path().join("site.yaml"),
        crate::test_support::site_declaration_rules(),
    )
    .expect("reloaded site");
    let retained = declared(&reloaded, &second.application_deployment_id);
    assert_eq!(retained.published_port, second.published_port);
    let launch = workload_group_launch(
        &retained,
        &[],
        Ipv4Addr::new(10, 0, 0, 2),
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch");
    assert_eq!(
        u32::from(launch.publication.host_port.get()),
        second.published_port
    );
}

#[tokio::test]
async fn created_deployment_snapshot_retains_the_application_notes() {
    let directory = crate::test_support::canonical_tempdir().expect("Site directory");
    let (desired, current) = open_node_site_with(directory.path(), |_| {});
    let mut webui = application();
    webui.notes = "Sign in with the fixed login.\nPick the credential.".to_owned();
    let controller = ApplicationController::new(
        Arc::new(
            CatalogBuilder::new()
                .oci_artifact_policy(OciArtifactPolicy::Development)
                .engine_validator(crate::model::engine::declaration_validator())
                .application("open-webui", webui)
                .build()
                .expect("Catalog"),
        ),
        desired.clone(),
        current,
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: node_target_capabilities(),
            configuration_sources: ApplicationConfigurationSources::new(
                dotcore_domain::SiteNodeHost::LOOPBACK,
                6421,
            ),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("manager apps controller");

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
        .expect("deployment");

    let declared = desired
        .application_snapshot()
        .expect("Site")
        .deployments
        .into_iter()
        .find(|declaration| {
            declaration.application_deployment_id == created.application_deployment_id
        })
        .expect("declaration");
    assert_eq!(
        declared.snapshot.expect("snapshot").notes,
        "Sign in with the fixed login.\nPick the credential."
    );
}

#[tokio::test]
async fn deployment_creation_persists_the_route_link_without_a_route_name_attachment() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            RestartRuntime {
                calls: Arc::new(Mutex::new(Vec::new())),
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new(
        Arc::new(
            CatalogBuilder::new()
                .application("test", application_with_route_input())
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

    let deployment = controller
        .create_deployment(CreateApplicationDeploymentRequest {
            application_id: "open-webui".to_owned(),
            placement: Some(exact_placement()),
            inference_route_id: Some("route-id".to_owned()),
            expected_inference_route_generation: 7,
            application_deployment_name: None,
            parameter_values: Vec::new(),
            storage_choices: Vec::new(),
        })
        .await
        .expect("deployment creation");

    let desired = desired.snapshot().expect("persisted desired deployment");
    assert_eq!(desired.deployments.len(), 1);
    assert_eq!(desired.deployments[0].lifecycle_generation, 1);
    assert!(desired.deployments[0].configuration_attachments.is_empty());
    assert_eq!(
        desired.deployments[0].inference_route_id.as_deref(),
        Some("route-id")
    );
    assert_eq!(
        deployment.selected_inference_route,
        Some(ApplicationSelectedInferenceRoute {
            inference_route_id: "route-id".to_owned(),
            route_name: "route-one".to_owned(),
        })
    );
    assert_eq!(
        current
            .snapshot()
            .expect("current deployment")
            .deployments
            .len(),
        1
    );
    assert!(deployment.snapshot.is_some());
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn route_input_uses_its_literal_without_a_route_link() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            RestartRuntime {
                calls: Arc::new(Mutex::new(Vec::new())),
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new(
        Arc::new(
            CatalogBuilder::new()
                .application("test", application_with_route_input())
                .build()
                .expect("Catalog"),
        ),
        desired.clone(),
        current,
        runtimes.build(),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver_with(Err(
                InferenceRouteResolutionError::Stale,
            )),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("Apps controller");

    controller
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
        .expect("optional route default");

    let mut snapshot = desired.snapshot().expect("persisted declaration");
    let declaration = snapshot.deployments.remove(0);
    assert_eq!(declaration.inference_route_id, None);
    assert_eq!(
        declaration.configuration_attachments[0].value,
        "default-route"
    );
    let launch = workload_group_launch(
        &declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("launch from optional default");
    assert_eq!(
        exposed_environment(&launch.units[&WorkloadUnitName("web".to_owned())])["ROUTE_NAME"],
        "default-route"
    );
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn invalid_route_binding_identity_or_generation_rejects_without_mutation() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            RestartRuntime {
                calls: Arc::new(Mutex::new(Vec::new())),
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new(
        Arc::new(
            CatalogBuilder::new()
                .application("test", application_with_route_input())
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

    for (inference_route_id, expected_inference_route_generation) in [
        (Some("invalid route".to_owned()), 7),
        (Some("route-id".to_owned()), 0),
        (None, 7),
    ] {
        let result = controller
            .create_deployment(CreateApplicationDeploymentRequest {
                application_id: "open-webui".to_owned(),
                placement: Some(exact_placement()),
                inference_route_id,
                expected_inference_route_generation,
                application_deployment_name: None,
                parameter_values: Vec::new(),
                storage_choices: Vec::new(),
            })
            .await;
        assert!(matches!(
            result,
            Err(ApplicationLifecycleError::InvalidArgument)
        ));
    }
    assert!(
        desired
            .snapshot()
            .expect("desired state")
            .deployments
            .is_empty()
    );
    assert!(
        current
            .snapshot()
            .expect("current state")
            .deployments
            .is_empty()
    );
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn route_binding_without_projection_rejects_before_resolution_or_mutation() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let route_resolution_calls = Arc::new(AtomicUsize::new(0));
    let runtime_calls = Arc::new(Mutex::new(Vec::new()));
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            RestartRuntime {
                calls: runtime_calls.clone(),
            },
        )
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
            inference_route_resolver: Arc::new(CountingCreateInferenceRouteResolver {
                calls: route_resolution_calls.clone(),
            }),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("Apps controller");

    let result = controller
        .create_deployment(CreateApplicationDeploymentRequest {
            application_id: "open-webui".to_owned(),
            placement: Some(exact_placement()),
            inference_route_id: Some("route-id".to_owned()),
            expected_inference_route_generation: 7,
            application_deployment_name: None,
            parameter_values: Vec::new(),
            storage_choices: Vec::new(),
        })
        .await;

    assert!(matches!(
        result,
        Err(ApplicationLifecycleError::InvalidArgument)
    ));
    assert_eq!(route_resolution_calls.load(Ordering::Relaxed), 0);
    assert_eq!(runtime_calls.lock().expect("Runtime calls").len(), 0);
    assert_eq!(
        desired.snapshot().expect("desired state").deployments,
        Vec::new()
    );
    assert_eq!(
        current.snapshot().expect("current state").deployments,
        Vec::new()
    );
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn route_binding_failures_reject_before_site_store_or_runtime_mutation() {
    for resolution in [
        InferenceRouteResolutionError::Unknown,
        InferenceRouteResolutionError::Stale,
        InferenceRouteResolutionError::Unavailable,
    ] {
        let directory = test_directory();
        let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
            .expect("declaration repository");
        let current = TestCurrentApplicationRepository::open(&directory, "site-one")
            .expect("current repository");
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
                    .application("test", application_with_route_input())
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
                inference_route_resolver: test_inference_route_resolver_with(Err(resolution)),
                secret_generator: test_secret_generator(),
                node_status: test_node_status_source(),
                node_logs: crate::test_support::disconnected_node_logs(),
            },
        )
        .expect("Apps controller");

        let result = controller
            .create_deployment(CreateApplicationDeploymentRequest {
                application_id: "open-webui".to_owned(),
                placement: Some(exact_placement()),
                inference_route_id: Some("route-id".to_owned()),
                expected_inference_route_generation: 7,
                application_deployment_name: None,
                parameter_values: Vec::new(),
                storage_choices: Vec::new(),
            })
            .await;

        assert!(matches!(
            result,
            Err(ApplicationLifecycleError::InferenceRoute(error)) if error == resolution
        ));
        assert!(
            desired
                .snapshot()
                .expect("desired state")
                .deployments
                .is_empty()
        );
        assert!(
            current
                .snapshot()
                .expect("current state")
                .deployments
                .is_empty()
        );
        assert!(calls.lock().expect("Runtime calls").is_empty());
        drop(controller);
        std::fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}

#[tokio::test]
async fn unavailable_configuration_source_rejects_before_desired_or_runtime_mutation() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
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

    let result = ApplicationLifecycleController::create_deployment(
        &controller,
        CreateApplicationDeploymentRequest {
            application_id: "open-webui".to_owned(),
            placement: Some(exact_placement()),
            inference_route_id: None,
            expected_inference_route_generation: 0,
            application_deployment_name: None,
            parameter_values: Vec::new(),
            storage_choices: Vec::new(),
        },
    )
    .await;

    assert!(matches!(
        result,
        Err(ApplicationLifecycleError::Configuration(source))
            if source.to_string() == "Application configuration source is unavailable"
    ));
    assert!(
        controller
            .desired
            .snapshot()
            .expect("desired state")
            .deployments
            .is_empty()
    );
    assert!(
        controller
            .current
            .snapshot()
            .expect("current state")
            .deployments
            .is_empty()
    );
    assert!(calls.lock().expect("Runtime calls").is_empty());
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn controller_rejects_retained_declarations_without_an_eligible_target() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let mut declaration = deployment(ApplicationDeploymentDesiredState::Present);
    declaration.placement = Some(ExactPlacement {
        site_node_id: "node-two".to_owned(),
        execution_target_id: "application-target-two".to_owned(),
    });
    desired.upsert(declaration, 0).expect("desired deployment");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            RestartRuntime {
                calls: Arc::new(Mutex::new(Vec::new())),
            },
        )
        .expect("Runtime adapter");

    let error = match TestController::new(
        Arc::new(
            CatalogBuilder::new()
                .application("test", application_with_route_input())
                .build()
                .expect("Catalog"),
        ),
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
    ) {
        Ok(_) => panic!("declarations for an undeclared target must be rejected"),
        Err(error) => error,
    };

    assert!(matches!(
        error,
        ApplicationLifecycleError::IneligibleTarget {
            reason: TargetIneligibility::Undeclared,
            ..
        }
    ));
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn create_rejects_site_node_identity_outside_the_identifier_rule() {
    let directory = test_directory();
    let desired = TestApplicationDeclarationRepository::open(&directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(&directory, "site-one").expect("current repository");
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
                .application("test", application_with_route_input())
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

    for site_node_id in ["Node-One", "node_one", ""] {
        let result = controller
            .create_deployment(CreateApplicationDeploymentRequest {
                application_id: "open-webui".to_owned(),
                placement: Some(ExactPlacement {
                    site_node_id: site_node_id.to_owned(),
                    execution_target_id: "application-target-one".to_owned(),
                }),
                inference_route_id: None,
                expected_inference_route_generation: 0,
                application_deployment_name: None,
                parameter_values: Vec::new(),
                storage_choices: Vec::new(),
            })
            .await;
        assert!(
            matches!(result, Err(ApplicationLifecycleError::InvalidArgument)),
            "{site_node_id:?} must be rejected as an invalid node identity"
        );
    }
    assert_eq!(
        desired.snapshot().expect("desired state").deployments,
        Vec::new()
    );
    assert_eq!(
        current.snapshot().expect("current state").deployments,
        Vec::new()
    );
    assert!(calls.lock().expect("Runtime calls").is_empty());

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
        .expect("deployment creation");

    assert_eq!(created.placement, Some(exact_placement()));
    assert_eq!(
        desired
            .snapshot()
            .expect("persisted declaration")
            .deployments[0]
            .placement,
        Some(exact_placement())
    );
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[test]
fn only_the_exact_application_target_of_the_named_node_is_eligible() {
    let configured = site();

    assert!(eligible_target(&configured, &exact_placement()).is_ok());
    assert!(
        eligible_target(
            &configured,
            &ExactPlacement {
                site_node_id: "node-two".to_owned(),
                execution_target_id: "application-target-one".to_owned(),
            },
        )
        .is_err()
    );
    assert!(
        eligible_target(
            &configured,
            &ExactPlacement {
                site_node_id: "node-one".to_owned(),
                execution_target_id: "unknown".to_owned(),
            },
        )
        .is_err()
    );
}

#[test]
fn deployment_failure_state_exposes_only_the_stable_stage() {
    let state = deployment_failure_state("runtime-creation", None);

    assert_eq!(
        state.lifecycle_state,
        ApplicationLifecycleState::Unavailable as i32
    );
    assert_eq!(
        state.readiness_state,
        ApplicationReadinessState::NotReady as i32
    );
    assert_eq!(state.stage, "runtime-creation");
    assert_eq!(state.failure, None);
    assert_eq!(state.endpoint, None);
}

#[tokio::test]
async fn create_accepts_a_fresh_node_target_and_rejects_ineligible_pairs_with_their_reason() {
    let directory = crate::test_support::canonical_tempdir().expect("Site directory");
    let (desired, current) = open_node_site_with(directory.path(), |site| {
        let mut stale = application_execution_target();
        stale.execution_target_id = "application-target-two".to_owned();
        stale.display_name = "application-target-two".to_owned();
        let mut unobserved = application_execution_target();
        unobserved.execution_target_id = "application-target-three".to_owned();
        unobserved.display_name = "application-target-three".to_owned();
        let mut model = application_execution_target();
        model.execution_target_id = "model-target-one".to_owned();
        model.display_name = "model-target-one".to_owned();
        model.runtime_binding = Some(execution_target::RuntimeBinding::ModelRuntime(
            dotcore_proto::dotcore::site::v1::ModelRuntimeBinding {
                adapter: Some(
                    dotcore_proto::dotcore::site::v1::model_runtime_binding::Adapter::SimulatedRuntime(
                        dotcore_proto::dotcore::site::v1::SimulatedRuntimeAdapter {
                            default_scenario: Some(Default::default()),
                            ..Default::default()
                        },
                    ),
                ),
            },
        ));
        site.execution_targets.extend([stale, unobserved, model]);
    });
    let capabilities = TargetCapabilityReconciler::reconcile_now(
        [
            ("manager-target", "manager-node"),
            ("application-target-one", "node-one"),
            ("application-target-two", "node-one"),
        ],
        [
            RuntimePlatformObservation::available(
                "manager-target",
                dotcore_domain::ExecutionPlatform::linux_amd64(),
            ),
            RuntimePlatformObservation::available(
                "application-target-one",
                dotcore_domain::ExecutionPlatform::linux_amd64(),
            ),
            RuntimePlatformObservation::stale(
                "application-target-two",
                dotcore_domain::ExecutionPlatform::linux_amd64(),
            ),
        ],
        std::iter::empty(),
    );
    let controller = manager_controller(
        desired.clone(),
        current,
        Arc::new(StaticTargetCapabilitySource::new(capabilities)),
        test_node_status_source(),
    );
    let create = |application_id: &str, execution_target_id: &str| {
        controller.create_deployment(CreateApplicationDeploymentRequest {
            application_id: application_id.to_owned(),
            placement: Some(ExactPlacement {
                site_node_id: "node-one".to_owned(),
                execution_target_id: execution_target_id.to_owned(),
            }),
            inference_route_id: None,
            expected_inference_route_generation: 0,
            application_deployment_name: None,
            parameter_values: Vec::new(),
            storage_choices: Vec::new(),
        })
    };

    let created = create("open-webui", "application-target-one")
        .await
        .expect("fresh node target");
    assert_eq!(created.placement, Some(exact_placement()));
    assert_eq!(
        created.state.as_ref().expect("state").lifecycle_state,
        ApplicationLifecycleState::Queued as i32
    );
    let local = create("local-webui", "application-target-one")
        .await
        .expect("tag-only service left for the node to resolve");
    let selections = &local
        .snapshot
        .as_ref()
        .expect("snapshot")
        .service_selections;
    assert!(selections.iter().all(|selection| {
        selection.launch_identity.is_empty()
            && selection.preparation_policy == ArtifactPreparationPolicy::LocalDevelopment as i32
    }));
    assert_eq!(
        ApplicationDeclarationRepository::snapshot(&desired)
            .expect("Site")
            .deployments
            .len(),
        2,
        "both node deployments are retained as validated declarations"
    );

    for (execution_target_id, reason) in [
        ("missing-target", TargetIneligibility::Undeclared),
        ("manager-target", TargetIneligibility::OwnedByAnotherNode),
        (
            "model-target-one",
            TargetIneligibility::NotApplicationTarget,
        ),
    ] {
        let error = create("open-webui", execution_target_id)
            .await
            .expect_err("ineligible pair");
        assert!(
            matches!(
                &error,
                ApplicationLifecycleError::IneligibleTarget { reason: actual, .. } if *actual == reason
            ),
            "{execution_target_id}: {error}"
        );
    }
    assert_eq!(
        create("open-webui", "manager-target")
            .await
            .expect_err("mismatched pair")
            .to_string(),
        "Application execution target \"manager-target\" on node \"node-one\" is not eligible: the execution target belongs to another node"
    );
    assert!(matches!(
        create("open-webui", "application-target-two").await,
        Err(ApplicationLifecycleError::StaleTargetObservation { .. })
    ));
    assert!(matches!(
        create("open-webui", "application-target-three").await,
        Err(ApplicationLifecycleError::MissingTargetObservation { .. })
    ));
    assert_eq!(
        ApplicationDeclarationRepository::snapshot(&desired)
            .expect("Site")
            .deployments
            .len(),
        2
    );
}

#[tokio::test(start_paused = true)]
async fn node_that_rejects_its_view_explains_why_its_deployments_are_stale() {
    let directory = crate::test_support::canonical_tempdir().expect("Site directory");
    let (desired, current) = open_node_site_with(directory.path(), |_| {});
    let mut node = ConnectedWorker::new(desired.clone(), current.clone());
    let controller = manager_controller(
        desired.clone(),
        current.clone(),
        node_target_capabilities(),
        node.coordinator.clone(),
    );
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
        .expect("node deployment");
    let id = created.application_deployment_id.clone();
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (
            listed.observation_stale,
            listed.observation_stale_reason.as_str()
        ),
        (true, ""),
        "no node has reported yet"
    );

    node.connect();
    let view = node.publish();
    node.coordinator
        .reject_view_for_test(
            "node-one",
            &node.incarnation,
            view,
            DesiredViewRejectionCode::ContentConflict,
        )
        .expect("rejection acknowledgement");

    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (
            listed.observation_stale,
            listed.observation_stale_reason.as_str()
        ),
        (
            true,
            view_rejection_message(DesiredViewRejectionCode::ContentConflict)
        )
    );
}

#[tokio::test(start_paused = true)]
async fn node_deployments_follow_node_status_and_stay_pending_while_disconnected() {
    let directory = crate::test_support::canonical_tempdir().expect("Site directory");
    let (desired, current) = open_node_site_with(directory.path(), |_| {});
    let mut node = ConnectedWorker::new(desired.clone(), current.clone());
    let controller = manager_controller(
        desired.clone(),
        current.clone(),
        node_target_capabilities(),
        node.coordinator.clone(),
    );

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
        .expect("node deployment");
    let id = created.application_deployment_id.clone();
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (
            listed.lifecycle_state,
            listed.stage.as_str(),
            listed.observation_stale
        ),
        (ApplicationLifecycleState::Queued as i32, "queued", true),
        "no node has reported yet"
    );

    node.connect();
    let view = node.publish();
    let ready = node_ready(&id, 1, &view);
    node.report(view, vec![ready], Vec::new());
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (listed.lifecycle_state, listed.observation_stale),
        (ApplicationLifecycleState::Ready as i32, false)
    );
    assert_eq!(
        listed
            .endpoint
            .as_ref()
            .map(|endpoint| endpoint.url.as_str()),
        Some("http://10.0.0.2:41000")
    );
    let assignments = node.assignments();

    // A manager restart rebuilds the same view from persisted intent and keeps the last
    // observation, stale until the node reports to the new manager session.
    drop((controller, node));
    drop((desired, current));
    let desired = SiteRepository::load(
        &directory.path().join("site.yaml"),
        crate::test_support::site_declaration_rules(),
    )
    .expect("Site reload");
    let current = FileCurrentState::open(directory.path().join("site.yaml"), "site-one")
        .expect("current state reload");
    let mut node = ConnectedWorker::new(desired.clone(), current.clone());
    let controller = manager_controller(
        desired.clone(),
        current.clone(),
        node_target_capabilities(),
        node.coordinator.clone(),
    );
    assert_eq!(node.assignments(), assignments);
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (listed.lifecycle_state, listed.observation_stale),
        (ApplicationLifecycleState::Ready as i32, true)
    );
    node.connect();
    let view = node.publish();
    let ready = node_ready(&id, 1, &view);
    node.report(view, vec![ready], Vec::new());
    assert!(!listed_state(&controller, &id).await.observation_stale);

    // A disconnected node keeps its last observation, marked stale.
    tokio::time::advance(std::time::Duration::from_secs(15)).await;
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (listed.lifecycle_state, listed.observation_stale),
        (ApplicationLifecycleState::Ready as i32, true)
    );
    assert!(listed.endpoint.is_some());

    // Pause while disconnected stays pending, then resolves on reconnect.
    let paused = controller
        .pause_deployment(id.clone())
        .await
        .expect("pause intent");
    assert_eq!(
        paused.state.expect("state").lifecycle_state,
        ApplicationLifecycleState::Pausing as i32
    );
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (listed.lifecycle_state, listed.observation_stale),
        (ApplicationLifecycleState::Pausing as i32, true)
    );
    node.connect();
    let view = node.publish();
    let mut paused = node_status(&id, 2, ApplicationLifecycleObservation::Paused, &view);
    paused.stage = ApplicationStatusStage::Paused as i32;
    node.report(view, vec![paused], Vec::new());
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (listed.lifecycle_state, listed.observation_stale),
        (ApplicationLifecycleState::Paused as i32, false)
    );

    // Teardown while disconnected stays pending until the node's cleanup evidence arrives.
    tokio::time::advance(std::time::Duration::from_secs(15)).await;
    controller
        .remove_deployment(id.clone())
        .await
        .expect("teardown intent");
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (listed.lifecycle_state, listed.observation_stale),
        (ApplicationLifecycleState::Stopping as i32, true)
    );
    node.connect();
    let view = node.publish();
    let receipts = node.report(
        view,
        Vec::new(),
        vec![application_cleanup_evidence(&id, 3, Some(1))],
    );
    assert_eq!(
        receipts,
        [dotcore_proto::dotcore::application::private::v1::ApplicationCleanupDisposition::Acknowledged
            as i32]
    );
    assert_eq!(
        controller.list_deployments().await.expect("list"),
        Vec::new()
    );
    assert!(
        ApplicationDeclarationRepository::snapshot(&desired)
            .expect("Site")
            .deployments
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn node_deployments_stay_stale_until_the_current_node_process_lists_them() {
    let directory = crate::test_support::canonical_tempdir().expect("site directory");
    let (desired, current) = open_node_site_with(directory.path(), |_| {});
    let mut node = ConnectedWorker::new(desired.clone(), current.clone());
    let controller = manager_controller(
        desired.clone(),
        current.clone(),
        node_target_capabilities(),
        node.coordinator.clone(),
    );
    let id = controller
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
        .expect("node deployment")
        .application_deployment_id;
    node.connect();
    let view = node.publish();
    let ready = node_ready(&id, 1, &view);
    node.report(view, vec![ready], Vec::new());
    assert!(!listed_state(&controller, &id).await.observation_stale);

    // A restarted node process reports before it has listed the deployment: the record the
    // earlier process reported is not current.
    tokio::time::advance(std::time::Duration::from_secs(15)).await;
    node.incarnation = NodeIncarnation::parse("2".repeat(32)).expect("node incarnation");
    node.connect();
    let view = node.publish();
    node.report(view.clone(), Vec::new(), Vec::new());
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (listed.lifecycle_state, listed.observation_stale),
        (ApplicationLifecycleState::Ready as i32, true)
    );
    assert_eq!(
        controller
            .list_deployments()
            .await
            .expect("list")
            .into_iter()
            .map(|deployment| deployment.state.expect("state"))
            .collect::<Vec<_>>(),
        vec![listed],
        "list and get project the same state"
    );

    let ready = node_ready(&id, 1, &view);
    node.report(view, vec![ready], Vec::new());
    assert!(!listed_state(&controller, &id).await.observation_stale);

    // A record an accepted mutation wrote stands in for the node's acknowledgement.
    controller
        .pause_deployment(id.clone())
        .await
        .expect("pause intent");
    let listed = listed_state(&controller, &id).await;
    assert_eq!(
        (listed.lifecycle_state, listed.observation_stale),
        (ApplicationLifecycleState::Pausing as i32, false)
    );
}

#[tokio::test(start_paused = true)]
async fn unit_memory_is_read_from_current_node_status_and_unavailable_otherwise() {
    let directory = crate::test_support::canonical_tempdir().expect("site directory");
    let (desired, current) = open_node_site_with(directory.path(), |_| {});
    let mut node = ConnectedWorker::new(desired.clone(), current.clone());
    let controller = manager_controller(
        desired.clone(),
        current.clone(),
        node_target_capabilities(),
        node.coordinator.clone(),
    );
    let id = controller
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
        .expect("node deployment")
        .application_deployment_id;
    let reported = |used_memory_bytes| AcceleratorMemoryObservation {
        result: Some(accelerator_memory_observation::Result::Available(
            AcceleratorMemoryUsageSet {
                devices: vec![AcceleratorMemoryDeviceUsage {
                    managed_node_id: "node-one".to_owned(),
                    device_id: "GPU-a".to_owned(),
                    used_memory_bytes,
                }],
            },
        )),
        ..Default::default()
    };
    let node_status_unavailable = AcceleratorMemoryObservation {
        result: Some(accelerator_memory_observation::Result::Unavailable(
            AcceleratorMemoryUnavailable {
                code: "NODE_STATUS_UNAVAILABLE".to_owned(),
                message: "The hosting node has not reported current status for this deployment."
                    .to_owned(),
            },
        )),
        ..Default::default()
    };
    let unit = |memory: &AcceleratorMemoryObservation| {
        vec![ApplicationServiceAcceleratorMemory {
            service_name: "web".to_owned(),
            accelerator_memory: Some(memory.clone()),
        }]
    };
    let ready_with_memory =
        |view: &dotcore_proto::dotcore::site::private::v1::NodeViewReference, bytes| {
            let mut ready = node_ready(&id, 1, view);
            ready.service_accelerator_memory = unit(&reported(bytes));
            ready
        };
    let listed_memory = async |controller: &ApplicationController| {
        controller
            .get_deployment(id.clone())
            .await
            .expect("listed deployment")
            .service_accelerator_memory
    };
    assert_eq!(
        listed_memory(&controller).await,
        unit(&node_status_unavailable),
        "no node has reported yet"
    );

    // Each current report replaces the projected memory without touching the record.
    node.connect();
    let view = node.publish();
    node.report(
        view.clone(),
        vec![ready_with_memory(&view, 1000)],
        Vec::new(),
    );
    assert_eq!(listed_memory(&controller).await, unit(&reported(1000)));
    let record = || {
        CurrentApplicationRepository::snapshot(&current)
            .expect("current state")
            .deployments
            .into_iter()
            .find(|record| record.application_deployment_id == id)
            .expect("current record")
    };
    let before = record();
    node.report(
        view.clone(),
        vec![ready_with_memory(&view, 2000)],
        Vec::new(),
    );
    assert_eq!(listed_memory(&controller).await, unit(&reported(2000)));
    assert_eq!(record(), before);

    // A silent node's last report is no longer evidence.
    tokio::time::advance(std::time::Duration::from_secs(15)).await;
    assert_eq!(
        listed_memory(&controller).await,
        unit(&node_status_unavailable)
    );

    // A restarted manager reads unavailable until the node reports to it.
    drop((controller, node));
    drop((desired, current));
    let desired = SiteRepository::load(
        &directory.path().join("site.yaml"),
        crate::test_support::site_declaration_rules(),
    )
    .expect("site reload");
    let current = FileCurrentState::open(directory.path().join("site.yaml"), "site-one")
        .expect("current state reload");
    let mut node = ConnectedWorker::new(desired.clone(), current.clone());
    let controller = manager_controller(
        desired,
        current,
        node_target_capabilities(),
        node.coordinator.clone(),
    );
    assert_eq!(
        listed_memory(&controller).await,
        unit(&node_status_unavailable)
    );
    node.connect();
    let view = node.publish();
    node.report(
        view.clone(),
        vec![ready_with_memory(&view, 3000)],
        Vec::new(),
    );
    assert_eq!(listed_memory(&controller).await, unit(&reported(3000)));
    assert_eq!(
        controller.list_deployments().await.expect("list")[0].service_accelerator_memory,
        unit(&reported(3000)),
        "list and get project the same memory"
    );
}

#[tokio::test]
async fn deployment_acceptance_distinguishes_target_observation_failures() {
    let missing = TargetCapabilityInventory::empty_now();
    let unavailable = TargetCapabilityReconciler::reconcile_now(
        [("application-target-one", "node-one")],
        [RuntimePlatformObservation::unavailable(
            "application-target-one",
        )],
        std::iter::empty(),
    );
    let stale = TargetCapabilityReconciler::reconcile_now(
        [("application-target-one", "node-one")],
        [RuntimePlatformObservation::stale(
            "application-target-one",
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        )],
        std::iter::empty(),
    );
    let mismatched = TargetCapabilityReconciler::reconcile_now(
        [("application-target-one", "node-one")],
        [RuntimePlatformObservation::available(
            "application-target-one",
            dotcore_domain::ExecutionPlatform::linux_arm64(),
        )],
        std::iter::empty(),
    );

    for (inventory, expected) in [
        (missing, "missing"),
        (unavailable, "unavailable"),
        (stale, "stale"),
        (mismatched, "mismatched"),
    ] {
        let controller = controller_for_target_inventory(application(), inventory);
        let error = controller
            .create_deployment(CreateApplicationDeploymentRequest {
                application_id: "open-webui".to_owned(),
                placement: Some(exact_placement()),
                ..Default::default()
            })
            .await
            .expect_err("target observation rejection");
        assert!(
            matches!(
                (&error, expected),
                (
                    ApplicationLifecycleError::MissingTargetObservation { .. },
                    "missing"
                ) | (
                    ApplicationLifecycleError::UnavailableTargetObservation { .. },
                    "unavailable"
                ) | (
                    ApplicationLifecycleError::StaleTargetObservation { .. },
                    "stale"
                ) | (
                    ApplicationLifecycleError::TargetPlatformMismatch { .. },
                    "mismatched"
                )
            ),
            "unexpected {expected} error: {error:?}"
        );
    }
}

#[tokio::test]
async fn deployment_acceptance_reports_the_incompatible_service_before_persistence() {
    let mut incompatible = application();
    incompatible.graph.as_mut().expect("graph").services[0]
        .artifact
        .as_mut()
        .expect("artifact")
        .supported_platforms[0]
        .architecture = "arm64".to_owned();
    let desired = TestApplicationDeclarationRepository::open(Path::new("."), "site-one")
        .expect("declaration repository");
    let controller = controller_for_application_and_target_source(
        incompatible,
        desired.clone(),
        test_target_capability_source(),
    );

    let error = controller
        .create_deployment(CreateApplicationDeploymentRequest {
            application_id: "open-webui".to_owned(),
            placement: Some(exact_placement()),
            ..Default::default()
        })
        .await
        .expect_err("unsupported service platform");

    assert!(matches!(
        error,
        ApplicationLifecycleError::UnsupportedServicePlatform {
            service_name,
            platform,
        } if service_name == "web" && platform == "linux/amd64"
    ));
    assert_eq!(
        desired.snapshot().expect("desired snapshot").deployments,
        Vec::new()
    );
}

#[test]
fn controller_restart_rejects_a_retained_deployment_whose_target_is_undeclared() {
    let desired = TestApplicationDeclarationRepository::open(Path::new("."), "site-one")
        .expect("declaration repository");
    let mut retained = deployment(ApplicationDeploymentDesiredState::Present);
    retained
        .placement
        .as_mut()
        .expect("placement")
        .execution_target_id = "undeclared-target".to_owned();
    desired.seed(retained);

    let result = ApplicationController::new(
        Arc::new(
            CatalogBuilder::new()
                .application("test", application())
                .build()
                .expect("Catalog"),
        ),
        desired,
        InMemoryCurrentState::new("site-one").expect("current repository"),
        ApplicationControllerConfiguration {
            login_default: Default::default(),
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator: test_secret_generator(),
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    );

    assert!(matches!(
        result,
        Err(ApplicationLifecycleError::IneligibleTarget {
            reason: TargetIneligibility::Undeclared,
            ..
        })
    ));
}

#[test]
fn amd64_and_arm64_select_the_same_immutable_application_reference() {
    let mut portable = application();
    let artifact = portable.graph.as_mut().expect("graph").services[0]
        .artifact
        .as_mut()
        .expect("artifact");
    artifact
        .supported_platforms
        .push(dotcore_domain::ExecutionPlatform::linux_arm64().to_oci_platform());
    let amd64 = resolve_target_snapshot(&portable, &site(), "application-target-one")
        .expect("amd64 snapshot");
    let mut arm64_site = site();
    arm64_site.execution_targets[0].platform =
        Some(dotcore_domain::ExecutionPlatform::linux_arm64().to_oci_platform());
    let arm64 = resolve_target_snapshot(&portable, &arm64_site, "application-target-one")
        .expect("arm64 snapshot");

    assert_eq!(
        amd64.service_selections[0].launch_identity,
        arm64.service_selections[0].launch_identity
    );
    assert_eq!(
        amd64.platform,
        Some(dotcore_domain::ExecutionPlatform::linux_amd64().to_oci_platform())
    );
    assert_eq!(
        arm64.platform,
        Some(dotcore_domain::ExecutionPlatform::linux_arm64().to_oci_platform())
    );
}

#[test]
fn snapshot_selection_rejects_a_service_that_does_not_support_the_group_platform() {
    let mut arm64_site = site();
    arm64_site.execution_targets[0]
        .platform
        .as_mut()
        .expect("target platform")
        .architecture = "arm64".to_owned();

    assert!(matches!(
        resolve_target_snapshot(&application(), &arm64_site, "application-target-one"),
        Err(ApplicationLifecycleError::UnsupportedServicePlatform {
            service_name,
            platform,
        }) if service_name == "web" && platform == "linux/arm64"
    ));
}

#[test]
fn snapshot_selection_leaves_a_docker_delivered_nix_service_to_the_hosting_node() {
    let mut application = application();
    let artifact = application.graph.as_mut().expect("graph").services[0]
        .artifact
        .as_mut()
        .expect("artifact");
    artifact.kind = Some(
        dotcore_proto::dotcore::catalog::v1::application_service_artifact::Kind::Nix(
            dotcore_proto::dotcore::catalog::v1::NixArtifact {
                flake: "self".to_owned(),
                package: Some("apps.web.docker".to_owned()),
                provides: Some(
                    dotcore_proto::dotcore::catalog::v1::nix_artifact::Provides::DockerImage(
                        dotcore_proto::dotcore::catalog::v1::NixDockerImage {},
                    ),
                ),
                store_paths: Vec::new(),
            },
        ),
    );

    let snapshot = resolve_target_snapshot(&application, &site(), "application-target-one")
        .expect("Docker-delivered snapshot");

    let selection = snapshot
        .service_selections
        .iter()
        .find(|selection| selection.service_name == "web")
        .expect("web selection");
    assert_eq!(
        selection.preparation_policy,
        ArtifactPreparationPolicy::DevelopmentSource as i32
    );
    assert_eq!(selection.launch_identity, "");
    assert_eq!(
        crate::application::repository::selection_pin_source(&snapshot, selection),
        Some(
            dotcore_domain::deployment::launch_pin::PinSource::NixDevelopmentSource {
                package: "apps.web.docker".to_owned(),
                docker_image: true,
            }
        )
    );
}

#[tokio::test]
async fn the_login_default_matches_the_owner_read_and_only_open_development_defaults_off() {
    for (development, auth_disabled, enabled) in [
        (false, false, true),
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let directory = test_directory();
        let (controller, desired) = test_controller_for_site(
            &directory,
            application_with_login_switch(),
            test_secret_generator(),
            crate::application::ApplicationLoginDefault::for_site(development, auth_disabled),
        );
        let owner = Arc::new(controller.owner.clone());
        let service = crate::application::service::ApplicationService::new(
            owner.clone(),
            owner.clone(),
            owner,
            crate::management_logs::ManagementLogAdmission::new(),
        );
        let defaults = service
            .get_application_deployment_defaults(Request::new(
                dotcore_proto::dotcore::application::v1::GetApplicationDeploymentDefaultsRequest {
                    application_id: "open-webui".to_owned(),
                },
            ))
            .await
            .expect("deployment defaults")
            .into_inner();
        assert_eq!(
            defaults.login_default,
            Some(boolean_parameter("login", enabled))
        );
        assert_eq!(defaults.warning, None);
        assert_eq!(
            desired.snapshot().expect("site before create").deployments,
            []
        );

        for (supplied, expected) in [
            (vec![], enabled),
            (vec![boolean_parameter("login", !enabled)], !enabled),
        ] {
            let deployment = controller
                .create_deployment(parameter_request(supplied))
                .await
                .expect("deployment with resolved login");
            let values = deployment.snapshot.expect("snapshot").parameter_values;
            assert_eq!(values.first(), Some(&boolean_parameter("login", expected)));
            let ids = values
                .iter()
                .map(|value| value.parameter_id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                ids,
                if expected {
                    &["login", "username"][..]
                } else {
                    &["login"][..]
                }
            );
            assert_eq!(
                deployment.set_secret_parameter_ids,
                if expected {
                    vec!["password".to_owned()]
                } else {
                    Vec::new()
                }
            );
        }
        drop(service);
        drop(controller);
        fs::remove_dir_all(directory).expect("test directory cleanup");
    }
}
#[tokio::test]
async fn deployment_creation_resolves_parameter_overrides_over_defaults() {
    let directory = test_directory();
    let (controller, desired) = parameter_test_controller(&directory);

    let deployment = controller
        .create_deployment(parameter_request(vec![string_parameter(
            "mode", "highvram",
        )]))
        .await
        .expect("deployment creation");

    let expected_values = vec![
        string_parameter("mode", "highvram"),
        ParameterValue {
            parameter_id: "workers".to_owned(),
            value: Some(parameter_value::Value::UnsignedInteger(2)),
        },
        string_parameter("contact", "owner@example.com"),
    ];
    assert_eq!(
        deployment
            .snapshot
            .as_ref()
            .expect("snapshot")
            .parameter_values,
        expected_values
    );
    let declaration = desired
        .snapshot()
        .expect("persisted declaration")
        .deployments[0]
        .clone();
    assert_eq!(
        declaration
            .snapshot
            .as_ref()
            .expect("snapshot")
            .parameter_values,
        expected_values
    );
    assert_eq!(
        declaration
            .configuration_attachments
            .iter()
            .map(|attachment| (
                attachment.environment_variable.as_str(),
                attachment.value.as_str()
            ))
            .collect::<Vec<_>>(),
        [
            ("MODE", "highvram"),
            ("WORKERS", "2"),
            ("CONTACT", "owner@example.com")
        ]
    );
    let launch = workload_group_launch(
        &declaration,
        &[],
        Ipv4Addr::LOCALHOST,
        test_inference_route_resolver().as_ref(),
    )
    .expect("workload launch");
    assert_eq!(
        exposed_environment(&launch.units[&WorkloadUnitName("web".to_owned())]),
        BTreeMap::from([
            ("MODE".to_owned(), "highvram".to_owned()),
            ("CONTACT".to_owned(), "owner@example.com".to_owned()),
            ("WORKERS".to_owned(), "2".to_owned()),
        ])
    );
    drop(controller);

    let path = directory.join("site.yaml");
    let mut persisted_site = site();
    persisted_site.application_deployments = vec![declaration.clone()];
    dotcore_site::test_support::write_site(&path, &persisted_site);
    let reloaded = ApplicationDeclarationRepository::snapshot(
        &SiteRepository::load(&path, crate::test_support::site_declaration_rules())
            .expect("reloaded site repository"),
    )
    .expect("validated declarations after reload");
    assert_eq!(reloaded.deployments, [declaration]);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn invalid_parameter_values_reject_creation_without_mutation() {
    let directory = test_directory();
    let (controller, desired) = parameter_test_controller(&directory);
    let cases = [
        (
            vec![string_parameter("other", "auto")],
            "Application parameter \"other\" is not declared by the application",
        ),
        (
            vec![
                string_parameter("mode", "auto"),
                string_parameter("mode", "auto"),
            ],
            "Application parameter \"mode\" is supplied more than once",
        ),
        (
            vec![ParameterValue {
                parameter_id: "mode".to_owned(),
                value: None,
            }],
            "Application parameter \"mode\" has no value",
        ),
        (
            vec![string_parameter("mode", "lowvram")],
            "Application parameter \"mode\" has an invalid value: \"lowvram\" is not one of [\"auto\", \"highvram\"]",
        ),
        (
            vec![ParameterValue {
                parameter_id: "workers".to_owned(),
                value: Some(parameter_value::Value::UnsignedInteger(9)),
            }],
            "Application parameter \"workers\" has an invalid value: 9 is outside 1..=8",
        ),
        (
            vec![string_parameter("workers", "2")],
            "Application parameter \"workers\" has an invalid value: value type does not match the parameter type",
        ),
    ];

    for (values, expected) in cases {
        let error = controller
            .create_deployment(parameter_request(values))
            .await
            .expect_err("invalid parameter values");
        assert!(matches!(
            error,
            ApplicationLifecycleError::InvalidParameter { .. }
        ));
        assert_eq!(error.to_string(), expected);
    }
    assert!(
        desired
            .snapshot()
            .expect("declaration snapshot")
            .deployments
            .is_empty()
    );
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn deployment_creation_retains_each_chosen_or_default_storage_placement() {
    let directory = test_directory();
    let (controller, desired) = test_controller_for(
        &directory,
        application_with_storage_choices(),
        test_secret_generator(),
    );
    let placements = |deployment: &ApplicationDeploymentDeclaration| {
        deployment
            .storage_attachments
            .iter()
            .map(|attachment| {
                (
                    attachment.binding_name.clone(),
                    StoragePlacement::try_from(attachment.placement).expect("placement"),
                )
            })
            .collect::<Vec<_>>()
    };

    controller
        .create_deployment(parameter_request(Vec::new()))
        .await
        .expect("deployment with default placements");
    controller
        .create_deployment(CreateApplicationDeploymentRequest {
            storage_choices: vec![storage_choice("models", StoragePlacement::Deployment)],
            ..parameter_request(Vec::new())
        })
        .await
        .expect("deployment with a chosen placement");

    let deployments = desired.snapshot().expect("declarations").deployments;
    assert_eq!(
        deployments.iter().map(placements).collect::<Vec<_>>(),
        [
            vec![
                ("data".to_owned(), StoragePlacement::Deployment),
                ("models".to_owned(), StoragePlacement::Application),
            ],
            vec![
                ("data".to_owned(), StoragePlacement::Deployment),
                ("models".to_owned(), StoragePlacement::Deployment),
            ],
        ]
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn invalid_storage_choices_reject_creation_without_mutation() {
    let directory = test_directory();
    let (controller, desired) = test_controller_for(
        &directory,
        application_with_storage_choices(),
        test_secret_generator(),
    );
    let cases = [
        (
            vec![storage_choice("data", StoragePlacement::Application)],
            "Application storage binding \"data\" of service \"web\" does not allow placement STORAGE_PLACEMENT_APPLICATION",
        ),
        (
            vec![storage_choice("models", StoragePlacement::Unspecified)],
            "Application storage binding \"models\" of service \"web\" does not allow placement STORAGE_PLACEMENT_UNSPECIFIED",
        ),
        (
            vec![storage_choice("cache", StoragePlacement::Deployment)],
            "Application storage binding \"cache\" of service \"web\" is not declared by the application",
        ),
        (
            vec![ApplicationStorageChoice {
                service_name: "worker".to_owned(),
                ..storage_choice("models", StoragePlacement::Deployment)
            }],
            "Application storage binding \"models\" of service \"worker\" is not declared by the application",
        ),
        (
            vec![
                storage_choice("models", StoragePlacement::Deployment),
                storage_choice("models", StoragePlacement::Application),
            ],
            "Application storage binding \"models\" of service \"web\" is chosen more than once",
        ),
    ];

    for (choices, expected) in cases {
        let error = controller
            .create_deployment(CreateApplicationDeploymentRequest {
                storage_choices: choices,
                ..parameter_request(Vec::new())
            })
            .await
            .expect_err("invalid storage choice");
        assert!(matches!(
            error,
            ApplicationLifecycleError::InvalidStorageChoice { .. }
        ));
        assert_eq!(error.to_string(), expected);
    }
    assert!(
        desired
            .snapshot()
            .expect("declaration snapshot")
            .deployments
            .is_empty()
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn inference_keys_are_distinct_and_only_retained_as_secret_attachments() {
    use dotcore_proto::{
        dotcore::catalog::v1::{
            ApplicationSecretBinding, ApplicationSecretForm, application_secret_binding::Source,
        },
        google::protobuf::Empty,
    };

    let directory = test_directory();
    let mut application = application_with_secret_parameters();
    let service = &mut application.graph.as_mut().expect("graph").services[0];
    for (name, variable) in [
        ("inference-key", "INFERENCE_KEY"),
        ("other-key", "OTHER_KEY"),
    ] {
        service.secret_bindings.push(ApplicationSecretBinding {
            binding_name: name.to_owned(),
            environment_variable: variable.to_owned(),
            source: Some(Source::InferenceApiKey(Empty {})),
            form: ApplicationSecretForm::Plain as i32,
        });
    }
    let (controller, desired) =
        test_controller_for(&directory, application, test_secret_generator());
    let mut previous_key = None;

    for _ in 0..2 {
        let created = controller
            .create_deployment(parameter_request(vec![string_parameter(
                "password",
                "fixture-password",
            )]))
            .await
            .expect("deployment with a generated inference key and no route");
        assert_eq!(created.selected_inference_route, None);
        let declarations = desired.snapshot().expect("declarations");
        let declaration = declarations
            .deployments
            .iter()
            .find(|declaration| {
                declaration.application_deployment_id == created.application_deployment_id
            })
            .expect("created declaration");

        let private = desired.private_values(declaration).unwrap();
        let key = &private.attachments[2].value;
        assert!(key.starts_with(&format!(
            "dotcore_app-{}_",
            created.application_deployment_id
        )));
        assert!(key != &private.attachments[0].value);
        assert!(key == &private.attachments[3].value);
        assert!(previous_key.as_ref() != Some(key));
        assert!(
            !dotcore_proto::yaml::to_string(&created)
                .expect("management view")
                .contains(key)
        );
        assert!(
            declaration
                .configuration_attachments
                .iter()
                .all(|attachment| !attachment.value.contains(key))
        );

        if let Some(previous) = &previous_key {
            let mut mismatched = private.clone();
            mismatched.attachments[3].value.clone_from(previous);
            assert!(matches!(
                crate::application::repository::validate_secret_attachments(
                    declaration,
                    &mismatched.parameters,
                    &mismatched.attachments
                ),
                Err(ApplicationRepositoryError::InvalidState)
            ));

            mismatched.attachments[2].value.clone_from(previous);
            assert!(matches!(
                crate::application::repository::validate_secret_attachments(
                    declaration,
                    &mismatched.parameters,
                    &mismatched.attachments
                ),
                Err(ApplicationRepositoryError::InvalidState)
            ));
        }

        previous_key = Some(key.clone());
    }
    std::fs::remove_dir_all(directory).expect("cleanup");
}

#[tokio::test]
async fn deployment_creation_generates_missing_secrets_once_and_keeps_typed_ones() {
    let directory = test_directory();
    let (controller, desired) =
        secret_parameter_test_controller(&directory, test_secret_generator());

    let generated = controller
        .create_deployment(parameter_request(Vec::new()))
        .await
        .expect("deployment with a generated secret");
    let typed = controller
        .create_deployment(parameter_request(vec![
            string_parameter("username", "operator"),
            string_parameter("password", "typed-password-1"),
        ]))
        .await
        .expect("deployment with a typed secret");

    let generated_password = sequential_secret(1, 32);
    assert_eq!(generated_password, "secret1xxxxxxxxxxxxxxxxxxxxxxxxx");
    for (deployment, username, password) in [
        (&generated, "admin", generated_password.as_str()),
        (&typed, "operator", "typed-password-1"),
    ] {
        assert_eq!(
            deployment
                .snapshot
                .as_ref()
                .expect("snapshot")
                .parameter_values,
            [string_parameter("username", username)]
        );
        assert_eq!(deployment.set_secret_parameter_ids, ["password"]);
        assert_eq!(
            controller
                .reveal_secret(
                    deployment.application_deployment_id.clone(),
                    "password".to_owned(),
                )
                .await
                .expect("revealed password"),
            password
        );
    }

    let declarations = desired
        .snapshot()
        .expect("persisted declarations")
        .deployments;
    let declaration = declarations
        .iter()
        .find(|declaration| {
            declaration.application_deployment_id == generated.application_deployment_id
        })
        .expect("generated declaration")
        .clone();
    // The bcrypt form is a hash computed at create that verifies against the generated value.
    let private = desired.private_values(&declaration).unwrap();
    let password_hash = private.attachments[1].value.clone();
    assert!(password_hash.starts_with("$2b$10$"));
    assert!(bcrypt::verify(&generated_password, &password_hash).expect("verifiable hash"));
    assert_eq!(
        private.attachments,
        [
            ApplicationSecretAttachment {
                service_name: "web".to_owned(),
                binding_name: "password".to_owned(),
                environment_variable: "PASSWORD".to_owned(),
                value: generated_password.clone(),
            },
            ApplicationSecretAttachment {
                service_name: "web".to_owned(),
                binding_name: "password-hash".to_owned(),
                environment_variable: "PASSWORD_HASH".to_owned(),
                value: password_hash.clone(),
            },
        ]
    );
    assert_eq!(
        declaration
            .configuration_attachments
            .iter()
            .map(|attachment| (
                attachment.environment_variable.as_str(),
                attachment.value.as_str()
            ))
            .collect::<Vec<_>>(),
        [("USERNAME", "admin")]
    );
    let launch = |declaration: &ApplicationDeploymentDeclaration,
                  attachments: &[ApplicationSecretAttachment]| {
        workload_group_launch(
            declaration,
            attachments,
            Ipv4Addr::LOCALHOST,
            test_inference_route_resolver().as_ref(),
        )
        .expect("workload launch")
    };
    let first_launch = launch(&declaration, &private.attachments);
    assert_eq!(
        exposed_environment(&first_launch.units[&WorkloadUnitName("web".to_owned())]),
        BTreeMap::from([
            ("PASSWORD".to_owned(), generated_password.clone()),
            ("PASSWORD_HASH".to_owned(), password_hash.clone()),
            ("USERNAME".to_owned(), "admin".to_owned()),
        ])
    );
    assert_eq!(launch(&declaration, &private.attachments), first_launch);
    // Launch types never show a secret in their `Debug` form.
    let launch_debug = format!("{first_launch:?}");
    assert!(!launch_debug.contains(&generated_password));
    assert!(!launch_debug.contains(&password_hash));
    // The generation is published in container names and labels, so secret values never shape
    // it; the variables receiving them still do.
    let generation = first_launch.correlation.reconcile_generation;
    let mut other_secrets = private.clone();
    other_secrets.attachments[0].value = "other-password".to_owned();
    other_secrets.attachments[1].value = bcrypt::hash("other-password", 4).expect("other hash");
    assert_eq!(
        launch(&declaration, &other_secrets.attachments)
            .correlation
            .reconcile_generation,
        generation
    );
    let mut renamed_variable = declaration.clone();
    renamed_variable
        .snapshot
        .as_mut()
        .expect("snapshot")
        .graph
        .as_mut()
        .expect("graph")
        .services[0]
        .secret_bindings[0]
        .environment_variable = "RENAMED_PASSWORD".to_owned();
    assert_ne!(
        launch(&renamed_variable, &private.attachments)
            .correlation
            .reconcile_generation,
        generation
    );
    drop(controller);

    // A restarted control plane reads the retained value and hash back, and never generates or
    // hashes again.
    let path = directory.join("site.yaml");
    let mut persisted_site = site();
    persisted_site.application_deployments = declarations.clone();
    let applications = declarations
        .iter()
        .map(|d| desired.private_values(d).unwrap())
        .collect();
    dotcore_site::test_support::write_site_pair(
        &path,
        &persisted_site,
        Some(dotcore_proto::dotcore::site::manager::v1::SiteSecrets {
            applications,
            ..Default::default()
        }),
    );
    let repo = SiteRepository::load(&path, crate::test_support::site_declaration_rules()).unwrap();
    let reloaded = ApplicationDeclarationRepository::snapshot(&repo)
        .expect("validated declarations after reload");
    assert_eq!(reloaded.deployments, declarations);
    let reloaded_declaration = reloaded
        .deployments
        .iter()
        .find(|declaration| {
            declaration.application_deployment_id == generated.application_deployment_id
        })
        .expect("reloaded declaration");
    let reloaded_launch = launch(
        reloaded_declaration,
        &repo
            .private_values(reloaded_declaration)
            .unwrap()
            .attachments,
    );
    assert_eq!(reloaded_launch, first_launch);
    assert_eq!(
        reloaded_launch.correlation.reconcile_generation,
        first_launch.correlation.reconcile_generation
    );
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn typed_values_with_equals_signs_and_72_byte_passwords_reach_the_launch() {
    let directory = test_directory();
    let (controller, desired) =
        secret_parameter_test_controller(&directory, test_secret_generator());
    let base64_password = "c2VjcmV0LXBhc3N3b3Jk==";
    let longest_password = "p".repeat(72);

    for (username, password) in [
        ("user=name", base64_password),
        ("operator", longest_password.as_str()),
    ] {
        let created = controller
            .create_deployment(parameter_request(vec![
                string_parameter("username", username),
                string_parameter("password", password),
            ]))
            .await
            .expect("deployment with typed values");
        let declaration = desired
            .snapshot()
            .expect("persisted declarations")
            .deployments
            .into_iter()
            .find(|declaration| {
                declaration.application_deployment_id == created.application_deployment_id
            })
            .expect("created declaration");

        let private = desired.private_values(&declaration).unwrap();
        let password_hash = private.attachments[1].value.clone();
        assert!(bcrypt::verify(password, &password_hash).expect("verifiable hash"));
        assert_eq!(
            exposed_environment(
                &workload_group_launch(
                    &declaration,
                    &private.attachments,
                    Ipv4Addr::LOCALHOST,
                    test_inference_route_resolver().as_ref(),
                )
                .expect("workload launch")
                .units[&WorkloadUnitName("web".to_owned())]
            ),
            BTreeMap::from([
                ("PASSWORD".to_owned(), password.to_owned()),
                ("PASSWORD_HASH".to_owned(), password_hash),
                ("USERNAME".to_owned(), username.to_owned()),
            ])
        );
    }
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn a_switched_group_keeps_values_and_reaches_the_service_only_while_its_switch_is_on() {
    let directory = test_directory();
    let (controller, desired) = test_controller_for(
        &directory,
        application_with_login_switch(),
        test_secret_generator(),
    );
    let environment = |declaration: &ApplicationDeploymentDeclaration| {
        exposed_environment(
            &workload_group_launch(
                declaration,
                &desired.private_values(declaration).unwrap().attachments,
                Ipv4Addr::LOCALHOST,
                test_inference_route_resolver().as_ref(),
            )
            .expect("workload launch")
            .units[&WorkloadUnitName("web".to_owned())],
        )
    };
    let declaration = |deployment_id: &str| {
        desired
            .snapshot()
            .expect("persisted declarations")
            .deployments
            .into_iter()
            .find(|declaration| declaration.application_deployment_id == deployment_id)
            .expect("persisted declaration")
    };

    // Off: only the switch keeps a value and reaches the service; no secret is generated.
    let off = controller
        .create_deployment(parameter_request(vec![boolean_parameter("login", false)]))
        .await
        .expect("deployment with login off");
    let off = declaration(&off.application_deployment_id);
    assert_eq!(
        off.snapshot.as_ref().expect("snapshot").parameter_values,
        [boolean_parameter("login", false)]
    );
    assert_eq!(
        off.configuration_attachments
            .iter()
            .map(|attachment| (
                attachment.environment_variable.as_str(),
                attachment.value.as_str()
            ))
            .collect::<Vec<_>>(),
        [("LOGIN", "false")]
    );
    assert_eq!(desired.private_values(&off).unwrap().attachments, []);
    assert_eq!(
        environment(&off),
        BTreeMap::from([("LOGIN".to_owned(), "false".to_owned())])
    );

    // Off: a value for a member of the switched group is rejected, and nothing is created.
    let deployments_before = desired
        .snapshot()
        .expect("persisted declarations")
        .deployments
        .len();
    let error = controller
        .create_deployment(parameter_request(vec![
            boolean_parameter("login", false),
            string_parameter("username", "operator"),
        ]))
        .await
        .expect_err("a disabled parameter takes no value");
    assert!(matches!(
        error,
        ApplicationLifecycleError::InvalidParameter {
            reason: ParameterRejection::Disabled { .. },
            ..
        }
    ));
    assert_eq!(
        error.to_string(),
        "Application parameter \"username\" is disabled while parameter \"login\" is off, so it takes no value"
    );
    assert_eq!(
        desired
            .snapshot()
            .expect("persisted declarations")
            .deployments
            .len(),
        deployments_before
    );

    // On: every binding reaches the service, the secret in each of its forms.
    let on = controller
        .create_deployment(parameter_request(vec![boolean_parameter("login", true)]))
        .await
        .expect("deployment with login on");
    let on = declaration(&on.application_deployment_id);
    // The generator's first secret: the login-off deployment drew none.
    let on_password = sequential_secret(1, 32);
    assert_eq!(
        on.snapshot.as_ref().expect("snapshot").parameter_values,
        [
            boolean_parameter("login", true),
            string_parameter("username", "admin"),
        ]
    );
    let password_hash = desired
        .private_values(&on)
        .unwrap()
        .attachments
        .iter()
        .find(|attachment| attachment.binding_name == "password-hash")
        .expect("bcrypt attachment")
        .value
        .clone();
    assert!(bcrypt::verify(&on_password, &password_hash).expect("verifiable hash"));
    assert_eq!(
        environment(&on),
        BTreeMap::from([
            ("LOGIN".to_owned(), "true".to_owned()),
            ("PASSWORD".to_owned(), on_password.clone()),
            ("PASSWORD_HASH".to_owned(), password_hash),
            ("USERNAME".to_owned(), "admin".to_owned()),
        ])
    );
    drop(controller);
    fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn invalid_email_values_reject_creation_without_quoting_them() {
    let directory = test_directory();
    let (controller, desired) = parameter_test_controller(&directory);

    for value in ["abcdef", "a@bcde", "@b.com", "a@@b.com", "a b@c.com"] {
        let error = controller
            .create_deployment(parameter_request(vec![string_parameter("contact", value)]))
            .await
            .expect_err("invalid email");
        assert!(matches!(
            error,
            ApplicationLifecycleError::InvalidParameter { .. }
        ));
        assert_eq!(
            error.to_string(),
            "Application parameter \"contact\" has an invalid value: it must be an email address, such as name@example.com"
        );
    }
    assert!(
        desired
            .snapshot()
            .expect("declaration snapshot")
            .deployments
            .is_empty()
    );
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

#[tokio::test]
async fn invalid_secret_and_text_values_reject_creation_without_quoting_them() {
    let directory = test_directory();
    let (controller, desired) =
        secret_parameter_test_controller(&directory, test_secret_generator());
    let cases = [
        (
            string_parameter("password", ""),
            "Application parameter \"password\" has an invalid value: it has fewer bytes than the minimum length of 12",
        ),
        (
            string_parameter("password", "short-pass"),
            "Application parameter \"password\" has an invalid value: it has fewer bytes than the minimum length of 12",
        ),
        (
            string_parameter("password", &"p".repeat(73)),
            "Application parameter \"password\" has an invalid value: it has more bytes than the maximum length of 72",
        ),
        (
            string_parameter("password", &"é".repeat(72)),
            "Application parameter \"password\" has an invalid value: it has more bytes than the maximum length of 72",
        ),
        (
            string_parameter("password", "typed-password\n1"),
            "Application parameter \"password\" has an invalid value: it contains a control character",
        ),
        (
            string_parameter("username", ""),
            "Application parameter \"username\" has an invalid value: it has fewer bytes than the minimum length of 1",
        ),
        (
            string_parameter("username", &"u".repeat(65)),
            "Application parameter \"username\" has an invalid value: it has more bytes than the maximum length of 64",
        ),
    ];

    for (value, expected) in cases {
        let error = controller
            .create_deployment(parameter_request(vec![value.clone()]))
            .await
            .expect_err("invalid parameter value");
        assert!(matches!(
            error,
            ApplicationLifecycleError::InvalidParameter { .. }
        ));
        assert_eq!(error.to_string(), expected);
        if let Some(parameter_value::Value::String(value)) = &value.value
            && !value.is_empty()
        {
            assert!(!format!("{error:?}").contains(value.as_str()));
        }
    }
    assert!(
        desired
            .snapshot()
            .expect("declaration snapshot")
            .deployments
            .is_empty()
    );
    drop(controller);
    std::fs::remove_dir_all(directory).expect("test directory cleanup");
}

fn secret_parameter_test_controller(
    directory: &Path,
    secret_generator: Arc<dyn crate::SecretGenerator>,
) -> (
    TestController<TestApplicationDeclarationRepository, InMemoryCurrentState>,
    TestApplicationDeclarationRepository,
) {
    test_controller_for(
        directory,
        application_with_secret_parameters(),
        secret_generator,
    )
}

fn parameter_test_controller(
    directory: &Path,
) -> (
    TestController<TestApplicationDeclarationRepository, InMemoryCurrentState>,
    TestApplicationDeclarationRepository,
) {
    test_controller_for(
        directory,
        application_with_parameters(),
        test_secret_generator(),
    )
}

fn test_controller_for(
    directory: &Path,
    application: dotcore_proto::dotcore::catalog::v1::Application,
    secret_generator: Arc<dyn crate::SecretGenerator>,
) -> (
    TestController<TestApplicationDeclarationRepository, InMemoryCurrentState>,
    TestApplicationDeclarationRepository,
) {
    test_controller_for_site(directory, application, secret_generator, Default::default())
}

fn test_controller_for_site(
    directory: &Path,
    application: dotcore_proto::dotcore::catalog::v1::Application,
    secret_generator: Arc<dyn crate::SecretGenerator>,
    login_default: crate::application::ApplicationLoginDefault,
) -> (
    TestController<TestApplicationDeclarationRepository, InMemoryCurrentState>,
    TestApplicationDeclarationRepository,
) {
    let desired = TestApplicationDeclarationRepository::open(directory, "site-one")
        .expect("declaration repository");
    let current =
        TestCurrentApplicationRepository::open(directory, "site-one").expect("current repository");
    let mut runtimes = crate::dispatch::application::ApplicationRuntimeMapBuilder::new();
    runtimes
        .insert(
            "application-target-one",
            RestartRuntime {
                calls: Arc::new(Mutex::new(Vec::new())),
            },
        )
        .expect("Runtime adapter");
    let controller = TestController::new(
        Arc::new(
            CatalogBuilder::new()
                .application("test", application)
                .build()
                .expect("Catalog"),
        ),
        desired.clone(),
        current,
        runtimes.build(),
        ApplicationControllerConfiguration {
            login_default,
            target_capabilities: test_target_capability_source(),
            configuration_sources: ApplicationConfigurationSources::default(),
            inference_route_resolver: test_inference_route_resolver(),
            secret_generator,
            node_status: test_node_status_source(),
            node_logs: crate::test_support::disconnected_node_logs(),
        },
    )
    .expect("Apps controller");
    (controller, desired)
}

fn parameter_request(parameter_values: Vec<ParameterValue>) -> CreateApplicationDeploymentRequest {
    CreateApplicationDeploymentRequest {
        application_id: "open-webui".to_owned(),
        placement: Some(exact_placement()),
        inference_route_id: None,
        expected_inference_route_generation: 0,
        application_deployment_name: None,
        parameter_values,
        storage_choices: Vec::new(),
    }
}

fn storage_choice(binding_name: &str, placement: StoragePlacement) -> ApplicationStorageChoice {
    ApplicationStorageChoice {
        service_name: "web".to_owned(),
        binding_name: binding_name.to_owned(),
        placement: placement as i32,
    }
}

fn boolean_parameter(id: &str, value: bool) -> ParameterValue {
    ParameterValue {
        parameter_id: id.to_owned(),
        value: Some(parameter_value::Value::Boolean(value)),
    }
}
