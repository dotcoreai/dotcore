//! Process contract of `dotc application catalog`, `deploy` and `wait` against a fake manager: the
//! catalog listing, the exact create request a deploy from flags sends, the dry run, the server's
//! rejections, and following a deployment until it is ready or fails.

use std::{
    process::{Child, Command, Output, Stdio},
    thread,
};

use dotcore::testing::{TEST_TIMING_ENVIRONMENT, Timing};
use dotcore_proto::dotcore::{
    application::v1::{
        ApplicationDeployment, ApplicationDeploymentDesiredState, ApplicationDeploymentFailure,
        ApplicationDeploymentStep, ApplicationDeploymentSteps, ApplicationEndpoint,
        ApplicationLifecycleState, ApplicationReadinessState, ApplicationStorageChoice,
        ApplicationTargetOption, CreateApplicationDeploymentRequest,
    },
    catalog::v1::{
        Application, ApplicationConfigurationBinding, ApplicationDeploymentInput, ApplicationGraph,
        ApplicationInferenceRouteInput, ApplicationService, BooleanParameterSchema,
        InferenceRequestKind, ParameterDefinition, ParameterGroup, ParameterValue,
        ParameterVisibility, SecretParameterSchema, StorageBinding, StoragePlacement,
        StringEnumParameterSchema, UnsignedIntegerParameterSchema, application_deployment_input,
        parameter_definition, parameter_value,
    },
    deployment::v1::ExactPlacement,
    inference::v1::{InferenceRoute, InferenceRouteAvailability, InferenceRouteView},
};
use serde_json::json;
use tonic::Status;

mod support;

use support::{
    command::{dotc_at, dotc_completing, isolated_dotc},
    fake_manager::{
        APPLICATION_TARGET_ID, FakeManager, FakeState, NODE_ID, Rpc, Scripted,
        application_execution_target, local_application_deployment,
    },
    pty::{Session, Step, run_in_pty},
    yaml_documents,
};

#[test]
fn app_arguments_complete_with_the_catalog_and_deployment_ids_and_names() {
    let mut state = app_site();
    state.application_deployments = vec![local_application_deployment(
        "chat-1",
        "Chat",
        ApplicationLifecycleState::Ready,
        ApplicationDeploymentDesiredState::Present,
    )];
    let manager = FakeManager::start(state);
    let address = manager.address().to_string();
    let complete = |words: &[&str]| {
        let output = dotc_completing(&address, words).output().expect("complete");
        assert_eq!(text(&output.stderr), "", "{words:?}");
        assert_eq!(output.status.code(), Some(0), "{words:?}");
        text(&output.stdout)
    };

    assert_eq!(
        complete(&["app", "deploy", "op"]),
        "open-webui\tOpen WebUI\n"
    );
    assert_eq!(
        complete(&["application", "catalog", "no"]),
        "notebook\tNotebook\n"
    );
    assert_eq!(complete(&["app", "show", "ch"]), "chat-1\tChat\n");
}

#[test]
fn catalog_lists_every_application_with_what_it_uses() {
    let manager = FakeManager::start(app_site());

    let output = run(&manager, &["catalog"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "  APPLICATION  ID          VERSION  USES\n  \
         Open WebUI   open-webui  1.2      inference route, persistent storage\n  \
         Notebook     notebook    3        -\n"
    );
}

#[test]
fn catalog_of_one_application_shows_its_facts_and_an_unknown_one_lists_the_catalog() {
    let manager = FakeManager::start(app_site());

    let shown = run(&manager, &["catalog", "webui"]);
    let unknown = run(&manager, &["catalog", "jupyter"]);

    assert_eq!(text(&shown.stderr), "");
    assert_eq!(
        text(&shown.stdout),
        "Open WebUI\nA chat interface for the site's models.\n  \
         id        open-webui\n  version   1.2\n  services  web\n  \
         uses      inference route, persistent storage\n"
    );
    assert_eq!(unknown.status.code(), Some(1));
    assert_eq!(text(&unknown.stdout), "");
    assert_eq!(
        text(&unknown.stderr),
        "no catalog application matches \"jupyter\"; known catalog applications: open-webui (Open WebUI), notebook \
         (Notebook)\n"
    );
}

#[test]
fn deploy_with_yes_sends_only_the_application_and_its_placement() {
    let manager = FakeManager::start(app_site());

    let output = run(&manager, &["deploy", "webui", "--yes"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "✔ Deploying Open WebUI (app-created-1)\n"
    );
    assert_eq!(
        manager.state().catalog.application_create_requests,
        [create_request(None, Vec::new(), Vec::new(), None)]
    );
}

#[test]
fn deploy_with_flags_sends_exactly_the_values_route_storage_and_name_they_name() {
    let manager = FakeManager::start(app_site());

    let output = run(
        &manager,
        &[
            "deploy",
            "open-webui",
            "--yes",
            "--name",
            "Team chat",
            "--route",
            "qwen",
            "--set",
            "admin-password=s3cret",
            "--set",
            "workers=2",
            "--set",
            "search-engine=searxng",
            "--set",
            "storage.web.data=application",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "✔ Deploying Team chat (app-created-1)\n"
    );
    // The workers value equals its default and the search engine is off: both are sent as given,
    // for the server to accept or reject.
    assert_eq!(
        manager.state().catalog.application_create_requests,
        [create_request(
            Some("Team chat"),
            vec![
                value(
                    "admin-password",
                    parameter_value::Value::String("s3cret".into())
                ),
                value("workers", parameter_value::Value::UnsignedInteger(2)),
                value(
                    "search-engine",
                    parameter_value::Value::String("searxng".into())
                ),
            ],
            vec![ApplicationStorageChoice {
                service_name: "web".into(),
                binding_name: "data".into(),
                placement: StoragePlacement::Application as i32,
            }],
            Some(("route-qwen", 3)),
        )]
    );
}

#[test]
fn an_unknown_route_or_override_fails_before_creating() {
    let manager = FakeManager::start(app_site());

    let route = run(&manager, &["deploy", "webui", "--yes", "--route", "embed"]);
    let setting = run(&manager, &["deploy", "webui", "--yes", "--set", "port=1"]);

    assert_eq!(route.status.code(), Some(1));
    assert_eq!(
        text(&route.stderr),
        "no inference route matches \"embed\"; known inference routes: qwen\n"
    );
    assert_eq!(setting.status.code(), Some(1));
    assert_eq!(
        text(&setting.stderr),
        "unknown parameter \"port\"; the parameters are: admin-password, web-search, \
         search-engine, workers\n"
    );
    assert_eq!(manager.state().catalog.application_create_requests, []);
}

#[test]
fn a_machine_that_cannot_take_the_app_is_named_as_such() {
    let mut state = app_site();
    state.execution_targets.push(application_execution_target(
        NODE_ID,
        "gb10-host",
        "node-1-spare",
    ));
    let manager = FakeManager::start(state);

    let output = run(
        &manager,
        &["deploy", "webui", "--yes", "--target", "node-1-spare"],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        text(&output.stderr),
        "gb10-host · Docker applications can't take Open WebUI right now\n"
    );
    assert_eq!(manager.state().catalog.application_create_requests, []);
}

#[test]
fn a_dry_run_lists_every_parameter_and_storage_choice_without_creating() {
    let manager = FakeManager::start(app_site());

    let output = run(
        &manager,
        &[
            "deploy",
            "webui",
            "--dry-run",
            "--set",
            "admin-password=s3cret",
            "--set",
            "search-engine=searxng",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "  Application      Open WebUI (open-webui)\n  \
         Inference route  None\n  \
         Machine          gb10-host · Docker applications\n  \
         GPU devices      none\n  \
         Deployment name  Open WebUI\n\
         \n\
         Parameters, set with --set <parameter>=<value>\n  \
         Parameter       Value     Accepts\n  \
         admin-password  ********  secret, generated when left out\n  \
         web-search      false     true or false\n  \
         search-engine   off       one of duckduckgo | searxng, off until web-search is true\n  \
         workers         2         1-8 workers, advanced\n\
         \n\
         Storage, set with --set storage.<service>.<binding>=<placement>\n  \
         Storage           Placement   Accepts\n  \
         storage.web.data  deployment  deployment or application\n\
         The manager checks these values when the deployment is created.\n"
    );
    assert_eq!(manager.state().catalog.application_create_requests, []);
}

#[test]
fn a_dry_run_in_yaml_prints_the_request_with_its_secrets_masked() {
    let manager = FakeManager::start(app_site());

    let output = run(
        &manager,
        &[
            "--yaml",
            "deploy",
            "webui",
            "--dry-run",
            "--route",
            "qwen",
            "--set",
            "admin-password=s3cret",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    let documents = yaml_documents(&text(&output.stdout));
    let document = &documents[0];
    assert_eq!(
        document["request"],
        json!({
            "applicationId": "open-webui",
            "placement": {"siteNodeId": NODE_ID, "executionTargetId": APPLICATION_TARGET_ID},
            "inferenceRouteId": "route-qwen",
            "expectedInferenceRouteGeneration": "3",
            "parameterValues": [{"parameterId": "admin-password", "string": "********"}],
        })
    );
    assert_eq!(document["application"]["applicationId"], "open-webui");
    assert_eq!(document["node"], "gb10-host");
    assert_eq!(document["target"], "Docker applications");
    assert_eq!(document["route"], "qwen");
    assert!(!text(&output.stdout).contains("s3cret"));
    assert_eq!(manager.state().catalog.application_create_requests, []);
}

#[test]
fn deploy_shows_the_reason_the_server_rejects_the_deployment() {
    for status in [
        Status::invalid_argument(
            "Application parameter \"search-engine\" is disabled by \"web-search\"",
        ),
        Status::aborted("The inference route changed; read it again"),
    ] {
        let mut state = app_site();
        state.scripted.insert(
            Rpc::CreateApplicationDeployment,
            Scripted::Fail(status.clone()),
        );
        let manager = FakeManager::start(state);

        let output = run(&manager, &["deploy", "webui", "--yes"]);

        assert_eq!(output.status.code(), Some(1), "{status:?}");
        assert_eq!(text(&output.stdout), "");
        assert!(
            text(&output.stderr).contains(status.message()),
            "{}",
            text(&output.stderr)
        );
    }
}

#[test]
fn deploy_on_a_line_terminal_asks_each_step_and_creates_what_was_reviewed() {
    let manager = FakeManager::start(app_site());
    let watch = manager.script_watch();
    let driver = thread::spawn(move || {
        watch.wait_subscribed();
        watch.push_applications(vec![created(ApplicationLifecycleState::Starting)]);
        let mut ready = created(ApplicationLifecycleState::Ready);
        ready.state.as_mut().expect("state").readiness_state =
            ApplicationReadinessState::Ready as i32;
        watch.push_applications(vec![ready]);
    });

    let Some(run) = run_in_pty(
        terminal_command(&manager, &["deploy", "webui"]),
        Session::new([
            Step::Wait("Inference route"),
            Step::Wait("Choice [1]:"),
            Step::Send(b"2\n"),
            Step::Wait("admin-password"),
            Step::Send(b"\n"),
            Step::Wait("web-search"),
            Step::Wait("Choice [2]:"),
            Step::Send(b"\n"),
            Step::Wait("Advanced settings"),
            Step::Wait("Choice [1]:"),
            Step::Send(b"\n"),
            Step::Wait("Deployment name [Open WebUI]:"),
            Step::Send(b"\n"),
            Step::Wait("Deploy?"),
            Step::Wait("Choice [1]:"),
            Step::Send(b"\n"),
        ]),
    ) else {
        return;
    };

    assert_eq!(run.code(), Some(0), "screen:\n{}", run.session());
    driver.join().expect("watch driver");
    assert_eq!(run.stdout(), "OK Open WebUI is ready\n");
    assert_eq!(
        run.stderr(),
        "\nWaiting for Open WebUI (app-created-1) on gb10-host\nUnknown\nStarting\nReady\n"
    );
    for expected in [
        "OK Inference route: qwen",
        "OK Settings: defaults",
        "OK Deploy: Open WebUI",
    ] {
        assert!(
            run.session().lines().any(|line| line.trim() == expected),
            "{expected}\n{}",
            run.session()
        );
    }
    assert!(
        !run.session().contains("search-engine"),
        "the switched off setting is not asked\n{}",
        run.session()
    );
    assert_eq!(
        manager.state().catalog.application_create_requests,
        [create_request(
            Some("Open WebUI"),
            Vec::new(),
            Vec::new(),
            Some(("route-qwen", 3))
        )]
    );
}

/// The create request of Open WebUI on the fake site's application target.
#[test]
fn wait_follows_the_start_steps_and_names_the_endpoint_once_ready() {
    let manager = FakeManager::start(FakeState::with_applications(vec![chat(
        ApplicationLifecycleState::Queued,
    )]));
    let watch = manager.script_watch();

    let child = spawn_application(&manager, &["wait", "chat"]);
    watch.wait_subscribed();
    let mut ready = chat(ApplicationLifecycleState::Ready);
    let state = ready.state.as_mut().expect("state");
    state.readiness_state = ApplicationReadinessState::Ready as i32;
    state.endpoint = Some(ApplicationEndpoint {
        url: "http://127.0.0.1:8080/".to_owned(),
    });
    for deployment in [
        starting(ApplicationLifecycleState::Preparing, 0),
        starting(ApplicationLifecycleState::Starting, 2),
        chat(ApplicationLifecycleState::Running),
        ready,
    ] {
        watch.push_applications(vec![deployment]);
    }
    let output = child.wait_with_output().expect("dotc application wait");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stderr),
        "Waiting for Chat (chat-1) on gb10-host\nQueued\nPreparing image\nWaiting for endpoint\nRunning\nReady\n"
    );
    assert_eq!(
        text(&output.stdout),
        "✔ Chat is ready · endpoint http://127.0.0.1:8080/\n"
    );
}

#[test]
fn wait_on_a_failed_application_names_the_failure_and_its_logs_command() {
    let manager = FakeManager::start(FakeState::with_applications(vec![chat(
        ApplicationLifecycleState::Queued,
    )]));
    let watch = manager.script_watch();

    let child = spawn_application(&manager, &["wait", "chat-1"]);
    watch.wait_subscribed();
    let mut failed = chat(ApplicationLifecycleState::Failed);
    failed.state.as_mut().expect("state").failure = Some(ApplicationDeploymentFailure {
        code: "image_pull_failed".to_owned(),
        message: "the image pull failed".to_owned(),
        diagnostics: vec!["manifest unknown".to_owned()],
    });
    watch.push_applications(vec![failed]);
    let output = child.wait_with_output().expect("dotc application wait");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "Waiting for Chat (chat-1) on gb10-host\nQueued\napplication deployment Chat (chat-1) \
         failed: the image pull failed (manifest unknown); see `dotc application logs chat-1`\n"
    );
}

fn create_request(
    name: Option<&str>,
    parameter_values: Vec<ParameterValue>,
    storage_choices: Vec<ApplicationStorageChoice>,
    route: Option<(&str, u64)>,
) -> CreateApplicationDeploymentRequest {
    CreateApplicationDeploymentRequest {
        application_id: "open-webui".into(),
        placement: Some(placement()),
        inference_route_id: route.map(|(id, _)| id.to_owned()),
        expected_inference_route_generation: route.map_or(0, |(_, generation)| generation),
        application_deployment_name: name.map(str::to_owned),
        parameter_values,
        storage_choices,
    }
}

/// A site with one application target, two catalog applications and two routes, one of them
/// serving decisions only.
fn app_site() -> FakeState {
    let mut state = FakeState::with_applications(Vec::new());
    state.catalog.applications = vec![open_webui(), notebook()];
    state.catalog.application_targets = vec![ApplicationTargetOption {
        target: Some(placement()),
        ..ApplicationTargetOption::default()
    }];
    state.catalog.routes = vec![
        route("route-qwen", "qwen", 3, InferenceRequestKind::Chat),
        route("route-embed", "embed", 1, InferenceRequestKind::Decision),
    ];
    state
}

/// An application that links a route, with a secret, a switch enabling a choice, an advanced
/// count and a storage binding with two placements.
fn open_webui() -> Application {
    use parameter_definition::ParameterType;

    let parameter = |id: &str, parameter_type: ParameterType| ParameterDefinition {
        parameter_id: id.into(),
        display_name: id.into(),
        parameter_type: Some(parameter_type),
        visibility: ParameterVisibility::Basic as i32,
        ..ParameterDefinition::default()
    };
    Application {
        application_id: "open-webui".into(),
        display_name: "Open WebUI".into(),
        description: "A chat interface for the site's models.".into(),
        version: "1.2".into(),
        graph: Some(ApplicationGraph {
            login: Some(
                dotcore_proto::dotcore::catalog::v1::application_graph::Login::NoLogin(
                    dotcore_proto::google::protobuf::Empty {},
                ),
            ),
            services: vec![ApplicationService {
                service_name: "web".into(),
                configuration_bindings: vec![ApplicationConfigurationBinding {
                    binding_name: "model".into(),
                    input: Some(ApplicationDeploymentInput {
                        kind: Some(application_deployment_input::Kind::InferenceRoute(
                            ApplicationInferenceRouteInput::default(),
                        )),
                    }),
                    ..ApplicationConfigurationBinding::default()
                }],
                storage_bindings: vec![StorageBinding {
                    binding_name: "data".into(),
                    display_name: "Data".into(),
                    placements: vec![
                        StoragePlacement::Deployment as i32,
                        StoragePlacement::Application as i32,
                    ],
                    ..StorageBinding::default()
                }],
                ..ApplicationService::default()
            }],
            parameters: vec![
                parameter(
                    "admin-password",
                    ParameterType::Secret(SecretParameterSchema::default()),
                ),
                ParameterDefinition {
                    group_id: Some("search".into()),
                    ..parameter(
                        "web-search",
                        ParameterType::Boolean(BooleanParameterSchema {
                            default_value: Some(false),
                        }),
                    )
                },
                ParameterDefinition {
                    group_id: Some("search".into()),
                    ..parameter(
                        "search-engine",
                        ParameterType::StringEnum(StringEnumParameterSchema {
                            values: vec!["duckduckgo".into(), "searxng".into()],
                            default_value: Some("duckduckgo".into()),
                        }),
                    )
                },
                ParameterDefinition {
                    visibility: ParameterVisibility::Advanced as i32,
                    ..parameter(
                        "workers",
                        ParameterType::UnsignedInteger(UnsignedIntegerParameterSchema {
                            minimum: 1,
                            maximum: Some(8),
                            unit: "workers".into(),
                            default_value: Some(2),
                            ..UnsignedIntegerParameterSchema::default()
                        }),
                    )
                },
            ],
            parameter_groups: vec![ParameterGroup {
                group_id: "search".into(),
                display_name: "Web search".into(),
                switch_parameter_id: Some("web-search".into()),
                ..ParameterGroup::default()
            }],
            ..ApplicationGraph::default()
        }),
        ..Application::default()
    }
}

/// An application with no parameter, route or storage.
fn notebook() -> Application {
    Application {
        application_id: "notebook".into(),
        display_name: "Notebook".into(),
        version: "3".into(),
        graph: Some(ApplicationGraph {
            login: Some(
                dotcore_proto::dotcore::catalog::v1::application_graph::Login::NoLogin(
                    dotcore_proto::google::protobuf::Empty {},
                ),
            ),
            services: vec![ApplicationService {
                service_name: "lab".into(),
                ..ApplicationService::default()
            }],
            ..ApplicationGraph::default()
        }),
        ..Application::default()
    }
}

fn route(id: &str, name: &str, generation: u64, kind: InferenceRequestKind) -> InferenceRouteView {
    InferenceRouteView {
        route: Some(InferenceRoute {
            inference_route_id: id.into(),
            name: name.into(),
            enabled: true,
            generation,
            ..InferenceRoute::default()
        }),
        availability: Some(InferenceRouteAvailability {
            available: true,
            ..InferenceRouteAvailability::default()
        }),
        request_kinds: vec![kind as i32],
    }
}

fn placement() -> ExactPlacement {
    ExactPlacement {
        site_node_id: NODE_ID.into(),
        execution_target_id: APPLICATION_TARGET_ID.into(),
    }
}

fn value(id: &str, value: parameter_value::Value) -> ParameterValue {
    ParameterValue {
        parameter_id: id.into(),
        value: Some(value),
    }
}

/// Runs `dotc application <arguments>` against the manager without any terminal.
/// The application deployment `Chat` (`chat-1`) in `lifecycle`, with nothing else reported.
fn chat(lifecycle: ApplicationLifecycleState) -> ApplicationDeployment {
    local_application_deployment(
        "chat-1",
        "Chat",
        lifecycle,
        ApplicationDeploymentDesiredState::Present,
    )
}

/// The deployment the guided flow creates (`app-created-1`) in `lifecycle`.
fn created(lifecycle: ApplicationLifecycleState) -> ApplicationDeployment {
    ApplicationDeployment {
        application_deployment_id: "app-created-1".to_owned(),
        application_deployment_name: "Open WebUI".to_owned(),
        ..chat(lifecycle)
    }
}

/// `Chat` starting with every step, on the step at `current`.
fn starting(lifecycle: ApplicationLifecycleState, current: u32) -> ApplicationDeployment {
    let mut deployment = chat(lifecycle);
    deployment.state.as_mut().expect("state").steps = Some(ApplicationDeploymentSteps {
        steps: [
            ApplicationDeploymentStep::PreparingImage,
            ApplicationDeploymentStep::Starting,
            ApplicationDeploymentStep::WaitingForEndpoint,
        ]
        .map(|step| step as i32)
        .to_vec(),
        current,
    });
    deployment
}

/// Starts `dotc application <arguments>` against the manager without a terminal, on the test
/// timing, with its output piped for the test to read once it exits.
fn spawn_application(manager: &FakeManager, arguments: &[&str]) -> Child {
    dotc_at("application", &manager.address().to_string(), arguments)
        .env(TEST_TIMING_ENVIRONMENT, Timing::test().to_environment())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start dotc application")
}

fn run(manager: &FakeManager, arguments: &[&str]) -> Output {
    let (global, rest): (Vec<&str>, Vec<&str>) = arguments
        .iter()
        .partition(|argument| **argument == "--yaml");
    let mut command = dotc_at("application", &manager.address().to_string(), &rest);
    if !global.is_empty() {
        command.arg("--yaml");
    }
    command.output().expect("run dotc application")
}

/// `dotc application <arguments>` against the manager, for a pseudo-terminal to run as its
/// controlling terminal.
fn terminal_command(manager: &FakeManager, arguments: &[&str]) -> Command {
    let mut command = isolated_dotc();
    command
        .arg("application")
        .args(arguments)
        .env("DOTCORE_MANAGEMENT_ADDR", manager.address().to_string());
    command
}

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}
