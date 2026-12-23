//! Flow tests of the app deploy wizard against a fake site: the steps it asks in the console's
//! order, what each form shows, and the exact request it creates.

use std::{collections::VecDeque, sync::Mutex};

use dotcore_proto::dotcore::{
    application::v1::{
        ApplicationDeployment, ApplicationStorageChoice, ApplicationTargetOption,
        CreateApplicationDeploymentRequest, GetApplicationDeploymentDefaultsResponse,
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
    site::v1::ConfiguredExecutionTarget,
};
use futures_util::future::BoxFuture;
use tonic::Status;

use super::{WizardDefaults, run};
use crate::{
    application::site::AppSite,
    parameters::SECRET_MASK,
    terminal::{
        FormAnswer, Message, PromptError, ScriptedAnswer, ScriptedPrompt, ScriptedTerminal,
    },
};

#[test]
fn the_advanced_path_asks_every_step_and_deploys_what_was_reviewed() {
    let site = FakeSite::new(vec![open_webui()], two_targets());
    let mut terminal = ScriptedTerminal::interactive([
        form(&[("Inference route", "qwen")]),
        form(&[("Machine", "gpu2 · gpu2-apps")]),
        form(&[
            ("Admin password", "s3cret"),
            ("Web search", "true"),
            ("Search engine", "searxng"),
            ("Advanced settings", "yes"),
        ]),
        form(&[("Workers", "4"), ("Data", "Shared by the app")]),
        form(&[("Deployment name", "Team chat")]),
    ]);

    let deployment = deploy(&site, &mut terminal, WizardDefaults::default());

    assert_eq!(deployment.application_deployment_id, "app-1");
    assert_eq!(
        forms(&terminal),
        [
            ("Inference route", vec!["Inference route"]),
            ("Machine", vec!["Machine"]),
            (
                "Settings",
                vec!["Admin password", "Web search", "Advanced settings"]
            ),
            ("Advanced", vec!["Workers", "Data"]),
            ("Deploy", vec!["Deployment name"]),
        ]
    );
    assert_eq!(
        site.creates(),
        [CreateApplicationDeploymentRequest {
            application_id: "open-webui".into(),
            placement: Some(placement("gpu2", "gpu2-apps")),
            inference_route_id: Some("route-qwen".into()),
            expected_inference_route_generation: 3,
            application_deployment_name: Some("Team chat".into()),
            parameter_values: vec![
                value(
                    "admin-password",
                    parameter_value::Value::String("s3cret".into())
                ),
                value("web-search", parameter_value::Value::Boolean(true)),
                value(
                    "search-engine",
                    parameter_value::Value::String("searxng".into())
                ),
                value("workers", parameter_value::Value::UnsignedInteger(4)),
            ],
            storage_choices: vec![ApplicationStorageChoice {
                service_name: "web".into(),
                binding_name: "data".into(),
                placement: StoragePlacement::Application as i32,
            }],
        }]
    );
    assert_eq!(
        successes(&terminal),
        [
            "Inference route: qwen",
            "Machine: gpu2 · gpu2-apps",
            "Settings: Admin password ********, Web search Enabled, Search engine searxng",
            "Advanced: Workers 4, Data Shared by the app",
            "Deploy: Team chat",
        ]
    );
    let review = deploy_notes(&terminal);
    assert_eq!(
        review,
        [Message::KeyValues(
            [
                ("Inference route", "qwen"),
                ("Machine", "gpu2 · gpu2-apps"),
                ("GPU devices", "GPU-2"),
                ("Admin password", SECRET_MASK),
                ("Web search", "Enabled"),
                ("Search engine", "searxng"),
                ("Workers", "4"),
                ("Data", "Shared by the app"),
            ]
            .map(|(label, value)| (label.to_owned(), value.to_owned()))
            .to_vec()
        )]
    );
    assert!(
        !format!("{:?}{:?}", terminal.prompts(), terminal.messages()).contains("s3cret"),
        "a typed secret is never shown"
    );
}

#[test]
fn a_switched_off_setting_is_left_out_and_its_value_is_not_sent() {
    let site = FakeSite::new(vec![open_webui()], one_target());
    // The operator switches web search off again after picking an engine.
    let mut terminal = ScriptedTerminal::interactive([
        form(&[]),
        form(&[
            ("Web search", "true"),
            ("Search engine", "searxng"),
            ("Web search", "false"),
        ]),
        form(&[]),
    ]);

    deploy(&site, &mut terminal, WizardDefaults::default());

    let ScriptedPrompt::Form(settings) = &terminal.prompts()[1] else {
        panic!("settings form");
    };
    let engine = settings
        .fields
        .iter()
        .find(|field| field.label == "Search engine")
        .expect("search engine field");
    assert!(
        engine.hidden,
        "the engine opens left out while search is off"
    );
    assert_eq!(
        settings.fields[1].heading.as_deref(),
        Some("Web search"),
        "the group's name heads its first field"
    );
    assert_eq!(site.creates()[0].parameter_values, []);
}

#[test]
fn an_app_with_only_advanced_settings_on_one_machine_asks_settings_then_deploy() {
    let site = FakeSite::new(vec![notebook()], one_target());
    let mut terminal = ScriptedTerminal::interactive([form(&[]), form(&[])]);

    deploy(&site, &mut terminal, WizardDefaults::default());

    assert_eq!(
        forms(&terminal),
        [
            ("Settings", vec!["Advanced settings"]),
            ("Deploy", vec!["Deployment name"]),
        ]
    );
    assert_eq!(
        site.creates(),
        [CreateApplicationDeploymentRequest {
            application_id: "notebook".into(),
            placement: Some(placement("gpu1", "gpu1-apps")),
            application_deployment_name: Some("Notebook".into()),
            ..CreateApplicationDeploymentRequest::default()
        }]
    );
}

#[test]
fn flags_answer_their_fields_and_skip_the_steps_they_fill() {
    let site = FakeSite::new(vec![open_webui()], two_targets());
    let mut terminal = ScriptedTerminal::interactive([form(&[]), form(&[])]);

    deploy(
        &site,
        &mut terminal,
        WizardDefaults {
            application: Some("webui".into()),
            node: Some("gpu1".into()),
            route: Some("qwen".into()),
            settings: ["workers=3", "admin-password=x"]
                .map(|text| crate::deploy::Setting::parse(text).expect("setting"))
                .to_vec(),
            ..WizardDefaults::default()
        },
    );

    assert_eq!(
        forms(&terminal),
        [
            ("Settings", vec!["Web search", "Advanced settings"]),
            ("Deploy", vec!["Deployment name"]),
        ]
    );
    let created = &site.creates()[0];
    assert_eq!(created.placement, Some(placement("gpu1", "gpu1-apps")));
    assert_eq!(created.inference_route_id.as_deref(), Some("route-qwen"));
    assert_eq!(
        created.parameter_values,
        [
            value("admin-password", parameter_value::Value::String("x".into())),
            value("workers", parameter_value::Value::UnsignedInteger(3)),
        ]
    );
}

#[test]
fn a_refused_deployment_returns_to_deploy_with_the_reason() {
    let site = FakeSite::new(vec![notebook()], one_target());
    site.create_failures
        .lock()
        .expect("failures")
        .push_back(Status::invalid_argument("Deployment name is taken"));
    let mut terminal = ScriptedTerminal::interactive([form(&[]), form(&[]), form(&[])]);

    deploy(&site, &mut terminal, WizardDefaults::default());

    assert_eq!(site.creates().len(), 2);
    let ScriptedPrompt::Form(again) = &terminal.prompts()[2] else {
        panic!("deploy form again");
    };
    assert_eq!(again.title, "Deploy");
    assert_eq!(
        again.notes.last(),
        Some(&Message::Error(
            "The manager refused the deployment: Deployment name is taken".to_owned()
        ))
    );
}

#[test]
fn a_machine_gone_before_deploying_reopens_the_machine_step() {
    let site = FakeSite::new(vec![notebook()], two_targets());
    site.offered_later
        .lock()
        .expect("offers")
        .push_back(vec![option("gpu1", "gpu1-apps")]);
    let mut terminal = ScriptedTerminal::interactive([
        form(&[("Machine", "gpu2 · gpu2-apps")]),
        form(&[]),
        form(&[]),
        form(&[]),
        form(&[]),
    ]);

    deploy(&site, &mut terminal, WizardDefaults::default());

    // Without basic settings, the machine step ends with the advanced settings question.
    assert_eq!(
        forms(&terminal),
        [
            ("Machine", vec!["Machine", "Advanced settings"]),
            ("Deploy", vec!["Deployment name"]),
            ("Machine", vec!["Machine", "Advanced settings"]),
            ("Settings", vec!["Advanced settings"]),
            ("Deploy", vec!["Deployment name"]),
        ]
    );
    let ScriptedPrompt::Form(machine) = &terminal.prompts()[2] else {
        panic!("machine form again");
    };
    assert_eq!(machine.title, "Machine");
    assert_eq!(machine.fields[0].choices, ["gpu1 · gpu1-apps"]);
    assert_eq!(
        machine.notes,
        [Message::Error(
            "gpu2 · gpu2-apps can no longer take this deployment. Choose another machine."
                .to_owned()
        )]
    );
    assert_eq!(
        site.creates()[0].placement,
        Some(placement("gpu1", "gpu1-apps"))
    );
}

#[test]
fn the_review_warns_before_an_app_without_login_is_submitted() {
    let mut site = FakeSite::new(vec![open_webui()], one_target());
    site.warning = Some("This app has no login of its own.".to_owned());
    let mut terminal =
        ScriptedTerminal::interactive([form(&[]), form(&[]), ScriptedAnswer::Cancelled]);
    let error = block_on(run(
        &site,
        &mut terminal,
        WizardDefaults {
            application: Some("open-webui".to_owned()),
            ..WizardDefaults::default()
        },
    ))
    .expect_err("cancelled on deploy review");
    assert!(matches!(
        error.downcast_ref::<PromptError>(),
        Some(PromptError::Cancelled)
    ));
    assert_eq!(site.creates(), []);
    assert!(deploy_notes(&terminal).contains(&Message::Warning(
        "This app has no login of its own.".to_owned()
    )));
}

#[test]
fn cancelling_sends_nothing() {
    let site = FakeSite::new(vec![open_webui()], two_targets());
    let mut terminal = ScriptedTerminal::interactive([ScriptedAnswer::Cancelled]);

    let error =
        block_on(run(&site, &mut terminal, WizardDefaults::default())).expect_err("cancelled");

    assert!(matches!(
        error.downcast_ref::<PromptError>(),
        Some(PromptError::Cancelled)
    ));
    assert_eq!(site.creates(), []);
}

#[test]
fn an_advanced_switch_turned_back_off_leaves_its_basic_setting_out() {
    let site = FakeSite::new(vec![gated()], one_target());
    let back = |edits: &[(&str, &str)]| {
        ScriptedAnswer::Form(
            edits
                .iter()
                .map(|(label, value)| ((*label).to_owned(), (*value).to_owned()))
                .collect(),
            FormAnswer::Back,
        )
    };
    let mut terminal = ScriptedTerminal::interactive([
        form(&[("Advanced settings", "yes")]),
        form(&[("Tuning", "true")]),
        back(&[]),
        back(&[]),
        // Tuning on shows threads; turning advanced off sends tuning's default, which hides it.
        form(&[("Threads", "4"), ("Advanced settings", "no")]),
        form(&[]),
    ]);

    deploy(&site, &mut terminal, WizardDefaults::default());

    let ScriptedPrompt::Form(settings) = &terminal.prompts()[4] else {
        panic!("settings form again");
    };
    assert!(
        !settings.fields[0].hidden,
        "threads shows while tuning is on"
    );
    assert_eq!(site.creates()[0].parameter_values, []);
}

#[test]
fn a_step_whose_settings_are_all_switched_off_is_not_asked() {
    let site = FakeSite::new(vec![gated()], one_target());
    let mut terminal = ScriptedTerminal::interactive([form(&[])]);

    deploy(
        &site,
        &mut terminal,
        WizardDefaults {
            settings: vec![crate::deploy::Setting::parse("tuning=false").expect("setting")],
            ..WizardDefaults::default()
        },
    );

    assert_eq!(forms(&terminal), [("Deploy", vec!["Deployment name"])]);
}

#[test]
fn a_named_node_narrows_the_machines_to_its_targets() {
    let mut offered = two_targets();
    offered.insert(1, option("gpu1", "gpu1-docker"));
    let site = FakeSite::new(vec![notebook()], offered);
    let mut terminal =
        ScriptedTerminal::interactive([form(&[("Machine", "gpu1 · gpu1-docker")]), form(&[])]);

    deploy(
        &site,
        &mut terminal,
        WizardDefaults {
            node: Some("gpu1".into()),
            ..WizardDefaults::default()
        },
    );

    let ScriptedPrompt::Form(machine) = &terminal.prompts()[0] else {
        panic!("machine form");
    };
    assert_eq!(
        machine.fields[0].choices,
        ["gpu1 · gpu1-apps", "gpu1 · gpu1-docker"]
    );
    assert_eq!(
        site.creates()[0].placement,
        Some(placement("gpu1", "gpu1-docker"))
    );
}

#[test]
fn the_route_step_warns_of_a_disabled_or_unserved_route() {
    let mut site = FakeSite::new(vec![open_webui()], one_target());
    let mut disabled = route("route-old", "old", 1, InferenceRequestKind::Chat);
    disabled.route.as_mut().expect("route").enabled = false;
    let mut idle = route("route-idle", "idle", 1, InferenceRequestKind::Chat);
    idle.availability = Some(InferenceRouteAvailability::default());
    site.routes.extend([disabled, idle]);
    let mut terminal = ScriptedTerminal::interactive([form(&[]), form(&[]), form(&[])]);

    deploy(&site, &mut terminal, WizardDefaults::default());

    let ScriptedPrompt::Form(route) = &terminal.prompts()[0] else {
        panic!("route form");
    };
    assert_eq!(
        route.fields[0].choices,
        ["No inference route", "qwen", "old", "idle"]
    );
    assert_eq!(
        route.notes,
        [
            Message::Warning(
                "old is disabled: the application deploys with the link, but its inference \
                 requests fail until the route is enabled."
                    .to_owned()
            ),
            Message::Warning(
                "No model serves idle right now: the application deploys with the link, but its \
                 inference requests fail until a route member is ready."
                    .to_owned()
            ),
        ]
    );
}

fn deploy(
    site: &FakeSite,
    terminal: &mut ScriptedTerminal,
    mut defaults: WizardDefaults,
) -> ApplicationDeployment {
    if defaults.application.is_none() {
        defaults.application = Some(site.applications[0].application_id.clone());
    }
    let deployed = block_on(run(site, terminal, defaults)).expect("deployed");
    assert_eq!(
        terminal.remaining_answers(),
        0,
        "every answer was asked for: {:?}",
        forms(terminal)
    );
    deployed
}

fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime")
        .block_on(future)
}

fn form(edits: &[(&str, &str)]) -> ScriptedAnswer {
    ScriptedAnswer::Form(
        edits
            .iter()
            .map(|(label, value)| ((*label).to_owned(), (*value).to_owned()))
            .collect(),
        FormAnswer::Next,
    )
}

/// Each form's title and the labels of the fields it showed when it opened.
fn forms(terminal: &ScriptedTerminal) -> Vec<(&str, Vec<&str>)> {
    terminal
        .prompts()
        .iter()
        .filter_map(|prompt| match prompt {
            ScriptedPrompt::Form(form) => Some((
                form.title.as_str(),
                form.fields
                    .iter()
                    .filter(|field| !field.hidden)
                    .map(|field| field.label.as_str())
                    .collect(),
            )),
            _ => None,
        })
        .collect()
}

fn successes(terminal: &ScriptedTerminal) -> Vec<&str> {
    terminal
        .messages()
        .iter()
        .filter_map(|message| match message {
            Message::Success(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn deploy_notes(terminal: &ScriptedTerminal) -> Vec<Message> {
    terminal
        .prompts()
        .iter()
        .rev()
        .find_map(|prompt| match prompt {
            ScriptedPrompt::Form(form) if form.title == "Deploy" => Some(form.notes.clone()),
            _ => None,
        })
        .expect("deploy form")
}

/// A site serving a catalog, the targets the server offers, and two routes, one of them serving
/// decisions only.
struct FakeSite {
    applications: Vec<Application>,
    offered: Vec<ApplicationTargetOption>,
    routes: Vec<InferenceRouteView>,
    warning: Option<String>,

    /// Offers answered instead of `offered`, one per read after the first.
    offered_later: Mutex<VecDeque<Vec<ApplicationTargetOption>>>,

    reads: Mutex<usize>,
    create_failures: Mutex<VecDeque<Status>>,
    creates: Mutex<Vec<CreateApplicationDeploymentRequest>>,
}

impl FakeSite {
    fn new(applications: Vec<Application>, offered: Vec<ApplicationTargetOption>) -> Self {
        Self {
            applications,
            offered,
            routes: vec![
                route("route-qwen", "qwen", 3, InferenceRequestKind::Chat),
                route("route-judge", "judge", 1, InferenceRequestKind::Decision),
            ],
            warning: None,
            offered_later: Mutex::default(),
            reads: Mutex::default(),
            create_failures: Mutex::default(),
            creates: Mutex::default(),
        }
    }

    fn creates(&self) -> Vec<CreateApplicationDeploymentRequest> {
        self.creates.lock().expect("creates").clone()
    }
}

impl AppSite for FakeSite {
    fn list_applications(&self) -> BoxFuture<'_, Result<Vec<Application>, Status>> {
        Box::pin(async move { Ok(self.applications.clone()) })
    }

    fn application_targets(
        &self,
        _application_id: String,
    ) -> BoxFuture<'_, Result<Vec<ApplicationTargetOption>, Status>> {
        Box::pin(async move {
            let mut reads = self.reads.lock().expect("reads");
            *reads += 1;
            if *reads > 1
                && let Some(later) = self.offered_later.lock().expect("offers").pop_front()
            {
                return Ok(later);
            }
            Ok(self.offered.clone())
        })
    }

    fn deployment_defaults(
        &self,
        _application_id: String,
    ) -> BoxFuture<'_, Result<GetApplicationDeploymentDefaultsResponse, Status>> {
        Box::pin(async move {
            Ok(GetApplicationDeploymentDefaultsResponse {
                warning: self.warning.clone(),
                ..Default::default()
            })
        })
    }
    fn configured_targets(&self) -> BoxFuture<'_, Result<Vec<ConfiguredExecutionTarget>, Status>> {
        Box::pin(async move {
            Ok(["gpu1", "gpu2"]
                .iter()
                .enumerate()
                .map(|(index, node)| ConfiguredExecutionTarget {
                    execution_target_id: format!("{node}-apps"),
                    site_node_id: (*node).to_owned(),
                    site_node_display_name: (*node).to_owned(),
                    accelerator_device_ids: vec![format!("GPU-{}", index + 1)],
                    ..ConfiguredExecutionTarget::default()
                })
                .collect())
        })
    }

    fn list_routes(&self) -> BoxFuture<'_, Result<Vec<InferenceRouteView>, Status>> {
        Box::pin(async move { Ok(self.routes.clone()) })
    }

    fn create(
        &self,
        request: CreateApplicationDeploymentRequest,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, Status>> {
        Box::pin(async move {
            let mut creates = self.creates.lock().expect("creates");
            creates.push(request.clone());
            if let Some(status) = self.create_failures.lock().expect("failures").pop_front() {
                return Err(status);
            }
            Ok(ApplicationDeployment {
                application_deployment_id: format!("app-{}", creates.len()),
                application_deployment_name: request
                    .application_deployment_name
                    .unwrap_or_default(),
                ..ApplicationDeployment::default()
            })
        })
    }
}

fn one_target() -> Vec<ApplicationTargetOption> {
    vec![option("gpu1", "gpu1-apps")]
}

fn two_targets() -> Vec<ApplicationTargetOption> {
    vec![option("gpu1", "gpu1-apps"), option("gpu2", "gpu2-apps")]
}

fn option(node: &str, target: &str) -> ApplicationTargetOption {
    ApplicationTargetOption {
        target: Some(placement(node, target)),
        ..ApplicationTargetOption::default()
    }
}

fn placement(node: &str, target: &str) -> ExactPlacement {
    ExactPlacement {
        site_node_id: node.into(),
        execution_target_id: target.into(),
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

fn value(id: &str, value: parameter_value::Value) -> ParameterValue {
    ParameterValue {
        parameter_id: id.into(),
        value: Some(value),
    }
}

/// An application that links a route, with a secret, a switched group, an advanced count and a
/// storage binding with two placements.
fn open_webui() -> Application {
    use parameter_definition::ParameterType;

    let parameter = |id: &str, label: &str, parameter_type: ParameterType| ParameterDefinition {
        parameter_id: id.into(),
        display_name: label.into(),
        parameter_type: Some(parameter_type),
        visibility: ParameterVisibility::Basic as i32,
        ..ParameterDefinition::default()
    };
    Application {
        application_id: "open-webui".into(),
        display_name: "Open WebUI".into(),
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
                    "Admin password",
                    ParameterType::Secret(SecretParameterSchema::default()),
                ),
                ParameterDefinition {
                    group_id: Some("search".into()),
                    ..parameter(
                        "web-search",
                        "Web search",
                        ParameterType::Boolean(BooleanParameterSchema {
                            default_value: Some(false),
                        }),
                    )
                },
                ParameterDefinition {
                    group_id: Some("search".into()),
                    ..parameter(
                        "search-engine",
                        "Search engine",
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
                        "Workers",
                        ParameterType::UnsignedInteger(UnsignedIntegerParameterSchema {
                            minimum: 1,
                            maximum: Some(8),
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

/// An application whose advanced switch enables a basic setting.
fn gated() -> Application {
    use parameter_definition::ParameterType;

    Application {
        application_id: "gated".into(),
        display_name: "Gated".into(),
        graph: Some(ApplicationGraph {
            login: Some(
                dotcore_proto::dotcore::catalog::v1::application_graph::Login::NoLogin(
                    dotcore_proto::google::protobuf::Empty {},
                ),
            ),
            services: vec![ApplicationService {
                service_name: "app".into(),
                ..ApplicationService::default()
            }],
            parameters: vec![
                ParameterDefinition {
                    parameter_id: "threads".into(),
                    display_name: "Threads".into(),
                    visibility: ParameterVisibility::Basic as i32,
                    group_id: Some("tuning".into()),
                    parameter_type: Some(ParameterType::UnsignedInteger(
                        UnsignedIntegerParameterSchema {
                            minimum: 1,
                            default_value: Some(1),
                            ..UnsignedIntegerParameterSchema::default()
                        },
                    )),
                    ..ParameterDefinition::default()
                },
                ParameterDefinition {
                    parameter_id: "tuning".into(),
                    display_name: "Tuning".into(),
                    visibility: ParameterVisibility::Advanced as i32,
                    group_id: Some("tuning".into()),
                    parameter_type: Some(ParameterType::Boolean(BooleanParameterSchema {
                        default_value: Some(false),
                    })),
                    ..ParameterDefinition::default()
                },
            ],
            parameter_groups: vec![ParameterGroup {
                group_id: "tuning".into(),
                switch_parameter_id: Some("tuning".into()),
                ..ParameterGroup::default()
            }],
            ..ApplicationGraph::default()
        }),
        ..Application::default()
    }
}

/// An application whose only setting is advanced.
fn notebook() -> Application {
    Application {
        application_id: "notebook".into(),
        display_name: "Notebook".into(),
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
            parameters: vec![ParameterDefinition {
                parameter_id: "kernels".into(),
                display_name: "Kernels".into(),
                visibility: ParameterVisibility::Advanced as i32,
                parameter_type: Some(parameter_definition::ParameterType::UnsignedInteger(
                    UnsignedIntegerParameterSchema {
                        minimum: 1,
                        default_value: Some(1),
                        ..UnsignedIntegerParameterSchema::default()
                    },
                )),
                ..ParameterDefinition::default()
            }],
            ..ApplicationGraph::default()
        }),
        ..Application::default()
    }
}
