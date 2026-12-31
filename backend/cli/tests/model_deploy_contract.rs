//! Process-level contracts for deploying models with `dotc model catalog` and `deploy`, and for
//! following one with `wait` or `deploy --wait`, run against the in-process fake manager.

use std::{
    process::{Child, Command, Output, Stdio},
    thread,
    time::Duration,
};

use dotcore::testing::{TEST_TIMING_ENVIRONMENT, Timing};
use dotcore_proto::{
    dotcore::{
        capacity::v1::PlacementPreview,
        catalog::v1::{
            BooleanParameterSchema, EngineParameterSchema, Model, ModelConfigurationOption,
            ModelEngineConfiguration, ModelOption, ModelOptionParameterDefinition,
            ModelOptionParameterValue, ModelOptionValues, ModelProfile, ParameterDefinition,
            ParameterValue, ParameterValues, ParameterVisibility, SecretParameterSchema,
            StringEnumModelOptionParameterSchema, UnsignedIntegerParameterSchema,
            model_option_parameter_definition, model_option_parameter_value, parameter_definition,
            parameter_value,
        },
        deployment::v1::{ExactPlacement, MemoryFit},
        inference::v1::{FallbackGroup, InferenceRoute, InferenceRouteView},
        model::v1::{
            ByContextMemoryMode, ByContextMemoryModeOffer, ContextBound, ContextBoundReason,
            ContextOvercommit, ContextOvercommitConsequence, CreateLocalModelDeploymentRequest,
            CreateModelDeploymentRequest, DeploymentMemoryMode, DirectRouteExposure,
            EngineReleaseChoice, EstimateLocalModelResourcesResponse, FullGpuMemoryMode,
            FullGpuMemoryModeOffer, HardwareClassResourceEstimate, HiddenDeploymentExposure,
            LaunchRejection, LaunchRejectionReason, ListModelProfileCompatibilityRequest,
            ListModelProfileCompatibilityResponse, LocalModelDeploymentConfiguration,
            MemoryModeUnavailableReason, MemoryModes, ModelCompatibilityStatus, ModelDeployment,
            ModelDeploymentDesiredState, ModelDeploymentExposure, ModelDeploymentFailure,
            ModelDeploymentProgress, ModelDeploymentProgressUnit, ModelDeploymentState,
            ModelDeploymentStatus, ModelDeploymentStep, ModelDeploymentSteps,
            ModelProfileCompatibility, PreviewLocalModelDeploymentRequest,
            PreviewLocalModelDeploymentResponse, ResolvedLocalModelDeploymentSnapshot,
            ResolvedModelOption, SizingLevel, SizingStatus, StartingTotalContextSource,
            TargetCompatibility, create_model_deployment_request, deployment_memory_mode,
            model_deployment_exposure,
        },
    },
    google::protobuf::Timestamp,
};
use serde_json::json;
use tonic::Status;

mod support;

use support::{
    command::{dotc_at, dotc_completing, isolated_dotc},
    fake_manager::{
        FakeManager, FakeState, MODEL_TARGET_ID, NODE_ID, Rpc, Scripted, local_model_deployment,
    },
    pty::{Session, Step, run_in_pty},
    simulated_manager::{self, SimulatedManager},
    yaml_documents,
};

#[test]
fn catalog_model_arguments_complete_with_the_catalog_ids_and_names() {
    let manager = FakeManager::start(catalog_site());

    for command in ["deploy", "catalog"] {
        let output = dotc_completing(&manager.address().to_string(), &["model", command, "qw"])
            .output()
            .expect("complete");

        assert_eq!(text(&output.stderr), "", "{command}");
        assert_eq!(output.status.code(), Some(0), "{command}");
        assert_eq!(
            text(&output.stdout),
            "qwen3-8-27b\tQwen 3.8 27B\n",
            "{command}"
        );
    }
}

#[test]
fn catalog_lists_each_profile_with_its_fit_on_each_target() {
    let manager = FakeManager::start(catalog_site());

    let output = run(&manager, &["catalog"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "  MODEL         ID           PROFILE       TARGET                      FIT\n  \
         Qwen 3.8 27B  qwen3-8-27b  balanced      gb10-host Simulated models  fits now\n  \
         Qwen 3.8 27B  qwen3-8-27b  long-context  gb10-host Simulated models  too large\n"
    );
    assert_eq!(
        manager.state().catalog.compatibility_requests,
        [ListModelProfileCompatibilityRequest::default()]
    );
}

#[test]
fn catalog_of_one_model_narrows_the_compatibility_read_and_prints_yaml() {
    let manager = FakeManager::start(catalog_site());

    let output = run(&manager, &["--yaml", "catalog", "27b"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        yaml_documents(&text(&output.stdout)),
        [json!({
            "models": [{
                "modelId": "qwen3-8-27b",
                "displayName": "Qwen 3.8 27B",
                "profiles": [
                    {"profileId": "balanced", "configurationIds": ["gguf"]},
                    {"profileId": "long-context", "configurationIds": ["gguf"]},
                ],
            }],
            "compatibility": {
                "targets": [{
                    "target": {"siteNodeId": NODE_ID, "executionTargetId": MODEL_TARGET_ID},
                    "status": "MODEL_COMPATIBILITY_STATUS_RUNS",
                }],
                "entries": [
                    {
                        "modelId": "qwen3-8-27b",
                        "profileId": "balanced",
                        "target": {"siteNodeId": NODE_ID, "executionTargetId": MODEL_TARGET_ID},
                        "status": "MODEL_COMPATIBILITY_STATUS_RUNS",
                        "memoryFit": "MEMORY_FIT_FITS",
                        "freeMemoryFit": "MEMORY_FIT_FITS",
                    },
                    {
                        "modelId": "qwen3-8-27b",
                        "profileId": "long-context",
                        "target": {"siteNodeId": NODE_ID, "executionTargetId": MODEL_TARGET_ID},
                        "status": "MODEL_COMPATIBILITY_STATUS_RUNS",
                        "memoryFit": "MEMORY_FIT_EXCEEDS",
                        "freeMemoryFit": "MEMORY_FIT_EXCEEDS",
                    },
                ],
            },
        })]
    );
    assert_eq!(
        manager.state().catalog.compatibility_requests,
        [ListModelProfileCompatibilityRequest {
            model_id: Some("qwen3-8-27b".to_owned()),
            ..ListModelProfileCompatibilityRequest::default()
        }]
    );
}

#[test]
fn catalog_of_an_unknown_model_fails_listing_the_catalog_models() {
    let manager = FakeManager::start(catalog_site());

    let output = run(&manager, &["catalog", "llama"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "no catalog model matches \"llama\"; known catalog models: qwen3-8-27b (Qwen 3.8 27B)\n"
    );
}

#[test]
fn a_dry_run_estimates_the_overrides_and_lists_every_parameter_with_its_value() {
    let manager = FakeManager::start(deploy_site());

    let output = run(
        &manager,
        &[
            "deploy",
            "qwen",
            "--dry-run",
            "--profile",
            "balanced",
            "--node",
            "gb10",
            "--set",
            "flash-attention=false",
            "--set",
            "parallel-requests=2",
            "--set",
            "option.kv-cache-precision.precision=q8_0",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "✔ Qwen 3.8 27B (balanced) on gb10-host Simulated models fits now\n  \
         Total context up to  196608, the largest that fits\n\
         \n\
         Parameters, set with --set <parameter>=<value>\n  \
         Parameter                            Value    Accepts\n  \
         context-per-request                  32768    4096-262144 tokens\n  \
         parallel-requests                    2        1-64\n  \
         total-context                        follows  4096 or more tokens\n  \
         flash-attention                      false    true or false, advanced\n  \
         api-key                              secret   secret, generated when left out, advanced\n  \
         option.kv-cache-precision.precision  q8_0     one of f16 | q8_0\n"
    );
    let state = manager.state();
    assert_eq!(
        state.catalog.preview_requests,
        [PreviewLocalModelDeploymentRequest {
            local: Some(CreateLocalModelDeploymentRequest {
                model_id: "qwen3-8-27b".to_owned(),
                profile_id: "balanced".to_owned(),
                placement: Some(placement()),
                configuration: Some(LocalModelDeploymentConfiguration::default()),
            }),
        }]
    );
    assert_eq!(state.catalog.create_requests, []);
    assert_eq!(
        state.catalog.estimate_requests[0].configuration,
        Some(LocalModelDeploymentConfiguration {
            engine_parameter_values: Some(ParameterValues {
                values: vec![
                    value("flash-attention", parameter_value::Value::Boolean(false)),
                    value(
                        "parallel-requests",
                        parameter_value::Value::UnsignedInteger(2)
                    ),
                ],
            }),
            option_overrides: vec![ModelOptionValues {
                option_id: "kv-cache-precision".to_owned(),
                values: vec![ModelOptionParameterValue {
                    parameter_id: "precision".to_owned(),
                    value: Some(model_option_parameter_value::Value::String(
                        "q8_0".to_owned()
                    )),
                }],
            }],
            ..LocalModelDeploymentConfiguration::default()
        })
    );
}

#[test]
fn a_dry_run_with_an_unknown_override_fails_before_estimating() {
    let manager = FakeManager::start(deploy_site());

    let output = run(
        &manager,
        &["deploy", "qwen", "--dry-run", "--set", "batch=1"],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "unknown parameter \"batch\"; the parameters are: context-per-request, \
         parallel-requests, total-context, flash-attention, api-key\n"
    );
    assert_eq!(manager.state().catalog.estimate_requests, []);
}

#[test]
fn deploy_with_flags_sends_the_choices_and_values_they_name() {
    let manager = FakeManager::start(deploy_site());

    let output = run(
        &manager,
        &[
            "deploy",
            "qwen3-8-27b",
            "--yes",
            "--profile",
            "balanced",
            "--node",
            "gb10-host",
            "--name",
            "Qwen",
            "--route",
            "qwen",
            "--set",
            "context-per-request=65536",
            "--set",
            "flash-attention=false",
            "--set",
            "option.kv-cache-precision.precision=q8_0",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "✔ Deploying Qwen (created-1)\n");
    assert_eq!(
        manager.state().catalog.create_requests,
        [create_request(
            LocalModelDeploymentConfiguration {
                engine_parameter_values: Some(ParameterValues {
                    values: vec![
                        value(
                            "context-per-request",
                            parameter_value::Value::UnsignedInteger(65536)
                        ),
                        value("flash-attention", parameter_value::Value::Boolean(false)),
                    ],
                }),
                option_overrides: vec![ModelOptionValues {
                    option_id: "kv-cache-precision".to_owned(),
                    values: vec![ModelOptionParameterValue {
                        parameter_id: "precision".to_owned(),
                        value: Some(model_option_parameter_value::Value::String(
                            "q8_0".to_owned()
                        )),
                    }],
                }],
                ..LocalModelDeploymentConfiguration::default()
            },
            Some("qwen"),
            "Qwen",
        )]
    );
}

#[test]
fn a_dry_run_lists_the_engine_releases_and_marks_the_release_used_without_the_flag() {
    let manager = FakeManager::start(releases_site());

    let output = run(&manager, &["deploy", "qwen", "--dry-run"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    let lines = stdout.lines().collect::<Vec<_>>();
    let start = lines
        .iter()
        .position(|line| line.starts_with("Engine releases"))
        .expect("the releases are listed");
    assert_eq!(
        lines[start..start + 4],
        [
            "Engine releases, set with --engine-release <release>",
            "  Release     Version  Released    Sizing",
            "  2026-11-13  b7120    2026-11-12  not sized",
            "  2026-10-02  b7001    2026-10-01             (used without the flag)",
        ]
    );
    assert_eq!(manager.state().catalog.estimate_requests.len(), 1);
}

#[test]
fn a_dry_run_estimates_the_release_the_operator_names() {
    let manager = FakeManager::start(releases_site());

    let output = run(
        &manager,
        &[
            "deploy",
            "qwen",
            "--dry-run",
            "--engine-release",
            "2026-11-13",
        ],
    );

    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert!(!stdout.contains("your choice"), "{stdout}");
    assert!(stdout.contains("(used without the flag)"), "{stdout}");
    // The first estimate finds the server's pick; the second carries the choice.
    assert_eq!(
        manager
            .state()
            .catalog
            .estimate_requests
            .iter()
            .map(|request| {
                request
                    .configuration
                    .as_ref()
                    .map(|configuration| configuration.engine_release_id.clone())
            })
            .collect::<Vec<_>>(),
        [Some(String::new()), Some("2026-11-13".to_owned())]
    );
}

#[test]
fn deploying_sends_a_release_only_when_it_differs_from_the_servers_pick() {
    for (named, sent) in [("2026-11-13", "2026-11-13"), ("2026-10-02", "")] {
        let manager = FakeManager::start(releases_site());

        let output = run(
            &manager,
            &["deploy", "qwen", "--yes", "--engine-release", named],
        );

        assert_eq!(text(&output.stderr), "");
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(
            manager.state().catalog.create_requests,
            [create_request(
                LocalModelDeploymentConfiguration {
                    engine_release_id: sent.to_owned(),
                    ..LocalModelDeploymentConfiguration::default()
                },
                Some("qwen3-8-27b"),
                "Qwen 3.8 27B",
            )],
            "{named}"
        );
    }
}

#[test]
fn naming_a_release_the_server_refuses_fails_with_its_message_and_creates_nothing() {
    let message = "engine release \"2026-09-01\" is not one profile \"balanced\" of model \
                   \"qwen3-8-27b\" can run: it is retired from engine line \"llama-cpp\"; it runs \
                   \"2026-10-02\", \"2026-11-13\"";
    let mut state = releases_site();
    state.catalog.release_previews.insert(
        "2026-09-01".to_owned(),
        Err(Status::invalid_argument(message)),
    );
    let manager = FakeManager::start(state);

    let output = run(
        &manager,
        &["deploy", "qwen", "--yes", "--engine-release", "2026-09-01"],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    let stderr = text(&output.stderr);
    assert!(stderr.contains(message), "{stderr}");
    assert_eq!(manager.state().catalog.create_requests, []);
}

#[test]
fn a_release_shows_and_sends_the_parameters_it_declares() {
    let mut state = releases_site();
    // The candidate has no flash attention and starts at 16384 tokens per request.
    let mut preview = state.catalog.preview.clone();
    let snapshot = preview.resolved_snapshot.as_mut().expect("snapshot");
    snapshot
        .engine_parameter_schema
        .as_mut()
        .expect("schema")
        .parameters
        .retain(|parameter| parameter.parameter_id != "flash-attention");
    for value in &mut snapshot
        .engine_parameter_values
        .as_mut()
        .expect("values")
        .values
    {
        if value.parameter_id == "context-per-request" {
            value.value = Some(parameter_value::Value::UnsignedInteger(16384));
        }
    }
    snapshot
        .engine_parameter_values
        .as_mut()
        .expect("values")
        .values
        .retain(|value| value.parameter_id != "flash-attention");
    state
        .catalog
        .release_previews
        .insert("2026-11-13".to_owned(), Ok(preview));
    let manager = FakeManager::start(state);

    let output = run(
        &manager,
        &[
            "deploy",
            "qwen",
            "--dry-run",
            "--engine-release",
            "2026-11-13",
        ],
    );

    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    let table = stdout
        .lines()
        .skip_while(|line| !line.starts_with("Parameters"))
        .collect::<Vec<_>>();
    assert_eq!(
        table,
        [
            "Parameters, set with --set <parameter>=<value>",
            "  Parameter                            Value    Accepts",
            "  context-per-request                  16384    4096-262144 tokens",
            "  parallel-requests                    4        1-64",
            "  total-context                        follows  4096 or more tokens",
            "  api-key                              secret   secret, generated when left out, advanced",
            "  option.kv-cache-precision.precision  f16      one of f16 | q8_0",
        ]
    );
    // A value only the server's pick declares is refused before anything is estimated or sent.
    let refused = run(
        &manager,
        &[
            "deploy",
            "qwen",
            "--dry-run",
            "--engine-release",
            "2026-11-13",
            "--set",
            "flash-attention=false",
        ],
    );
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        text(&refused.stderr).starts_with("unknown parameter \"flash-attention\""),
        "{}",
        text(&refused.stderr)
    );
    assert_eq!(manager.state().catalog.create_requests, []);
}

#[test]
fn deploy_with_yes_deploys_the_starting_values_with_overrides() {
    let manager = FakeManager::start(deploy_site());

    let output = run(
        &manager,
        &["deploy", "qwen", "--yes", "--set", "parallel-requests=2"],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "✔ Deploying Qwen 3.8 27B (created-1)\n"
    );
    assert_eq!(
        manager.state().catalog.create_requests,
        [create_request(
            LocalModelDeploymentConfiguration {
                engine_parameter_values: Some(ParameterValues {
                    values: vec![value(
                        "parallel-requests",
                        parameter_value::Value::UnsignedInteger(2)
                    )],
                }),
                ..LocalModelDeploymentConfiguration::default()
            },
            Some("qwen3-8-27b"),
            "Qwen 3.8 27B",
        )]
    );
}

#[test]
fn deploy_with_yes_and_wait_starts_the_model_on_a_simulated_site() {
    let manager = SimulatedManager::start();
    // The site's identity allocator makes the first deployment ID deterministic.
    let id = "fixture-model-ysw2p";

    let deployed = manager
        .dotc(
            "model",
            &[
                "deploy",
                "fixture",
                "--yes",
                "--wait",
                "--set",
                "parallel-requests=2",
            ],
        )
        .output()
        .expect("run dotc model deploy");

    assert_eq!(
        deployed.status.code(),
        Some(0),
        "{}",
        text(&deployed.stderr)
    );
    // How long the start took varies between runs; the line around it doesn't.
    let stdout = text(&deployed.stdout);
    assert!(
        stdout.starts_with("✔ fixture model is ready (")
            && stdout.ends_with(") · route fixture-model\n"),
        "{stdout}"
    );
    assert_eq!(
        text(&deployed.stderr).lines().next(),
        Some(
            format!(
                "Waiting for fixture model ({id}) on {}",
                simulated_manager::NODE_NAME
            )
            .as_str()
        )
    );

    let shown = manager
        .dotc("model", &["show", id])
        .output()
        .expect("run dotc model show");

    assert_eq!(text(&shown.stderr), "");
    assert_eq!(shown.status.code(), Some(0));
    assert_eq!(
        text(&shown.stdout),
        format!(
            "Model deployment fixture model
  name                 fixture model
  id                   {id}
  state                Ready
  desired              Present
  node                 {node}
  target               {target}
  target id            {target}
  model                fixture model
  profile              fixture-profile
  engine               fixture-engine
  memory mode          full GPU
  memory claim         31.0 GiB
  total context        507904
  context per request  262144
  overcommitted        once the total context is full, active requests fail

Parameters
  Total context        507904 tokens (engine)
  Context per request  262144 tokens (engine)
  Parallel requests    2 requests
",
            node = simulated_manager::NODE_NAME,
            target = simulated_manager::MODEL_TARGET_ID,
        )
    );
}

#[test]
fn deploy_without_yes_or_a_terminal_fails_before_calling_the_manager() {
    let manager = FakeManager::start(deploy_site());

    let output = run(&manager, &["deploy", "qwen"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "deploying needs a terminal to ask for each choice; pass --yes to deploy the starting values\n"
    );
    assert_eq!(manager.calls(), []);
}

#[test]
fn deploy_without_a_model_or_a_terminal_names_what_to_pass_and_never_asks() {
    let manager = FakeManager::start(deploy_site());

    for (arguments, message) in [
        (
            &["deploy"][..],
            "deploying needs a model; pass <model> with --yes, or run in a terminal to choose one\n",
        ),
        (
            &["--yaml", "deploy"][..],
            "deploying needs a model, which --yaml never asks for; pass <model> with --yes\n",
        ),
        (
            &["deploy", "--yes"][..],
            "deploying needs a model; pass <model>\n",
        ),
    ] {
        let output = run(&manager, arguments);

        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        assert_eq!(text(&output.stdout), "", "{arguments:?}");
        assert_eq!(text(&output.stderr), message, "{arguments:?}");
    }
    assert_eq!(manager.calls(), []);
}

#[test]
fn deploy_on_a_line_terminal_asks_each_field_and_creates_what_was_reviewed() {
    let mut state = deploy_site();
    state.catalog.models.push(Model {
        model_id: "gemma-4-e4b".to_owned(),
        display_name: "Gemma 4 E4B".to_owned(),
        ..Model::default()
    });
    let manager = FakeManager::start(state);
    let watch = manager.script_watch();
    let driver = thread::spawn(move || {
        watch.wait_subscribed();
        watch.push_models(vec![created_starting()]);
        watch.push_models(vec![created_ready()]);
    });

    let Some(run) = run_in_pty(
        terminal_command(&manager, &["deploy"]),
        Session::new([
            Step::Wait("Model & machine"),
            Step::Wait("gemma-4-e4b (unavailable: no machine can run models)"),
            Step::Send(b"\n"),
            Step::Wait("long-context  too large"),
            Step::Send(b"\n"),
            Step::Wait("KV cache Precision"),
            Step::Send(b"2\n"),
            Step::Wait("Total context (follows the other two"),
            Step::Send(b"\n"),
            Step::Wait("Parallel requests (1-64) [4]:"),
            Step::Send(b"2\n"),
            Step::Wait("Context per request (4096-262144 tokens) [32768]:"),
            Step::Send(b"\n"),
            Step::Wait("Advanced settings"),
            Step::Wait("Choice [1]:"),
            Step::Send(b"\n"),
            Step::Wait("Deployment name [Qwen 3.8 27B]:"),
            Step::Send(b"\n"),
            Step::Wait("Route name (follows the name) [qwen-3.8-27b]:"),
            Step::Send(b"\n"),
            Step::Wait("Require API key"),
            Step::Wait("Choice [1]:"),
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
    assert_eq!(run.stdout(), "OK Qwen 3.8 27B is ready (4m12s)\n");
    assert_eq!(
        run.stderr(),
        "\nWaiting for Qwen 3.8 27B (created-1) on gb10-host\nQueued\nLoading model\n"
    );
    let session = run.session();
    let model = session
        .lines()
        .skip_while(|line| line.trim() != "Model")
        .take(4)
        .map(str::trim_end)
        .collect::<Vec<_>>();
    assert_eq!(
        model,
        [
            "Model",
            "  1) Qwen 3.8 27B  qwen3-8-27b · fits now",
            "  2) Gemma 4 E4B  gemma-4-e4b (unavailable: no machine can run models)",
            "Choice [1]:",
        ],
        "{session}"
    );
    for expected in [
        "OK Model & machine: Qwen 3.8 27B · balanced on gb10-host Simulated models",
        "OK Capabilities: KV cache Precision q8_0",
        "OK Memory: fits now",
        "OK Context: 131072 total · 2 parallel · 32768 per request",
    ] {
        assert!(
            run.session().lines().any(|line| line.trim() == expected),
            "{expected}\n{}",
            run.session()
        );
    }
    let state = manager.state();
    assert_eq!(state.catalog.preview_requests.len(), 1);
    assert_eq!(
        state.catalog.create_requests,
        [CreateModelDeploymentRequest {
            exposure: Some(ModelDeploymentExposure {
                kind: Some(model_deployment_exposure::Kind::Direct(
                    DirectRouteExposure {
                        route_name: "qwen-3.8-27b".to_owned(),
                        ..Default::default()
                    }
                )),
            }),
            ..create_request(
                LocalModelDeploymentConfiguration {
                    engine_parameter_values: Some(ParameterValues {
                        values: vec![value(
                            "parallel-requests",
                            parameter_value::Value::UnsignedInteger(2)
                        )],
                    }),
                    option_overrides: vec![ModelOptionValues {
                        option_id: "kv-cache-precision".to_owned(),
                        values: vec![ModelOptionParameterValue {
                            parameter_id: "precision".to_owned(),
                            value: Some(model_option_parameter_value::Value::String(
                                "q8_0".to_owned()
                            )),
                        }],
                    }],
                    ..LocalModelDeploymentConfiguration::default()
                },
                None,
                "Qwen 3.8 27B",
            )
        }]
    );
}

#[test]
fn deploy_on_a_rich_terminal_shows_forms_and_leaves_one_line_per_step() {
    let manager = FakeManager::start(deploy_site());
    let watch = manager.script_watch();
    let driver = thread::spawn(move || {
        watch.wait_subscribed();
        watch.push_models(vec![created_starting()]);
        watch.push_models(vec![created_ready()]);
    });

    let Some(run) = run_in_pty(
        rich_terminal_command(&manager, &["deploy", "qwen"]),
        Session::new([
            Step::Wait("Profile"),
            Step::Send(b"\r"),
            Step::Wait("KV cache Precision"),
            Step::Send(b"\x1b[C\r"),
            Step::Wait("Parallel requests"),
            // Total context comes first; the arrow moves to parallel requests.
            // Enter waits for the estimate of the typed value.
            Step::Send(b"\x1b[B\x7f2\r"),
            Step::Wait("[ Deploy ]"),
            Step::Send(b"\r"),
            Step::Wait("is ready"),
        ])
        .with_stdout_on_terminal()
        .with_stderr_on_terminal(),
    ) else {
        return;
    };
    driver.join().expect("watch driver");

    assert_eq!(run.code(), Some(0), "screen:\n{}", run.session());
    let session = run.session();
    let lines = session
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(
        lines[lines.len() - 12..],
        [
            "OK Model & machine: Qwen 3.8 27B · balanced on gb10-host Simulated models",
            "OK Capabilities: KV cache Precision q8_0",
            "OK Context: 131072 total · 2 parallel · 32768 per request",
            "OK Review & deploy: Qwen 3.8 27B · route qwen-3.8-27b",
            "OK Memory on gb10-host Simulated models: fit unknown",
            "Waiting for Qwen 3.8 27B (created-1) on gb10-host",
            "  OK Checking artifacts",
            "  OK Downloading artifacts",
            "  OK Preparing engine",
            "  OK Starting",
            "  OK Loading model",
            "OK Qwen 3.8 27B is ready (4m12s)",
        ],
        "{session}"
    );
    let screen = session.lines().map(str::trim_end).collect::<Vec<_>>();
    let title = screen
        .iter()
        .position(|line| *line == "Waiting for Qwen 3.8 27B (created-1) on gb10-host")
        .expect("the wait title");
    assert_eq!(
        screen[title - 1],
        "",
        "a blank line separates the answers from the wait:\n{session}"
    );
    assert!(
        !session.contains("this deployment"),
        "no memory block is left behind:\n{session}"
    );
    assert_eq!(manager.state().catalog.create_requests.len(), 1);
}

#[test]
fn ctrl_c_while_the_wizard_waits_exits_130_and_leaves_the_deployment_created() {
    let manager = FakeManager::start(deploy_site());
    let watch = manager.script_watch();
    let driver = thread::spawn(move || {
        watch.wait_subscribed();
        watch.push_models(vec![created_starting()]);
        // The stream stays open until the test ends.
        watch
    });

    let Some(run) = run_in_pty(
        rich_terminal_command(&manager, &["deploy", "qwen"]),
        Session::new([
            Step::Wait("Profile"),
            Step::Send(b"\r"),
            Step::Wait("KV cache Precision"),
            Step::Send(b"\r"),
            Step::Wait("Parallel requests"),
            Step::Send(b"\r"),
            Step::Wait("[ Deploy ]"),
            Step::Send(b"\r"),
            Step::Wait("Loading model"),
            Step::Send(b"\x03"),
        ])
        .with_stderr_on_terminal(),
    ) else {
        return;
    };
    let watch = driver.join().expect("watch driver");

    assert_eq!(run.code(), Some(130), "screen:\n{}", run.session());
    assert_eq!(run.stdout(), "");
    assert_eq!(manager.state().catalog.create_requests.len(), 1);
    drop(watch);
}

#[test]
fn ctrl_c_in_a_form_cancels_the_deploy_and_creates_nothing() {
    let manager = FakeManager::start(deploy_site());

    let Some(run) = run_in_pty(
        rich_terminal_command(&manager, &["deploy", "qwen", "--profile", "balanced"]),
        Session::new([Step::Wait("KV cache Precision"), Step::Send(b"\x03")]),
    ) else {
        return;
    };

    assert_eq!(run.code(), Some(130), "screen:\n{}", run.session());
    assert_eq!(run.stdout(), "");
    assert_eq!(manager.state().catalog.create_requests, []);
    run.assert_terminal_restored();
}

#[test]
fn deploy_in_yaml_on_a_terminal_names_yes_and_never_asks() {
    let manager = FakeManager::start(deploy_site());

    let Some(run) = run_in_pty(
        terminal_command(&manager, &["--yaml", "deploy", "qwen"]),
        Session::new([]),
    ) else {
        return;
    };

    assert_eq!(run.code(), Some(1), "screen:\n{}", run.screen());
    assert_eq!(run.stdout(), "");
    assert_eq!(
        run.stderr(),
        "deploying needs confirmation, which --yaml never asks for; pass --yes to deploy the \
         starting values\n"
    );
    assert_eq!(run.screen().trim(), "");
    assert_eq!(manager.calls(), []);
}

#[test]
fn deploy_shows_the_reason_the_server_rejects_a_value() {
    let mut state = deploy_site();
    state.scripted.insert(
        Rpc::CreateModelDeployment,
        Scripted::Fail(Status::invalid_argument(
            "context per request 300000 is above the maximum 262144",
        )),
    );
    let manager = FakeManager::start(state);

    let output = run(
        &manager,
        &[
            "deploy",
            "qwen",
            "--yes",
            "--set",
            "context-per-request=300000",
        ],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("context per request 300000 is above the maximum 262144"),
        "{stderr}"
    );
}

#[test]
fn dry_run_table_uses_the_request_cap_resolved_for_the_selected_mode() {
    let mut state = deploy_site();
    state.catalog.estimate.hardware_class_estimates = vec![HardwareClassResourceEstimate {
        hardware_class_id: "nvidia".to_owned(),
        derived_engine_parameter_values: Some(ParameterValues {
            values: vec![value(
                "context-per-request",
                parameter_value::Value::UnsignedInteger(16_384),
            )],
        }),
        ..HardwareClassResourceEstimate::default()
    }];
    let manager = FakeManager::start(state);

    let output = run(&manager, &["deploy", "qwen", "--dry-run", "--by-context"]);

    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert_eq!(
        stdout
            .lines()
            .find(|line| line.trim_start().starts_with("context-per-request ")),
        Some("  context-per-request                  16384    4096-262144 tokens")
    );
}

#[test]
fn a_dry_run_reports_an_exceeding_fit_without_creating_and_exits_zero() {
    let mut state = deploy_site();
    state.catalog.estimate.placement_preview = Some(PlacementPreview {
        free_memory_fit: MemoryFit::Exceeds.into(),
        ..PlacementPreview::default()
    });
    state.catalog.estimate.hardware_class_estimates = vec![HardwareClassResourceEstimate {
        hardware_class_id: "nvidia".to_owned(),
        derived_engine_parameter_values: Some(ParameterValues {
            values: vec![value(
                "total-context",
                parameter_value::Value::UnsignedInteger(131_072),
            )],
        }),
        ..HardwareClassResourceEstimate::default()
    }];
    let manager = FakeManager::start(state);

    let output = run(&manager, &["deploy", "qwen", "--dry-run"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "! Qwen 3.8 27B (balanced) on gb10-host Simulated models exceeds the free memory\n  \
         Total context up to    196608, the largest that fits\n  \
         Derived total-context  131072\n\
         \n\
         Parameters, set with --set <parameter>=<value>\n  \
         Parameter                            Value    Accepts\n  \
         context-per-request                  32768    4096-262144 tokens\n  \
         parallel-requests                    4        1-64\n  \
         total-context                        follows  4096 or more tokens\n  \
         flash-attention                      true     true or false, advanced\n  \
         api-key                              secret   secret, generated when left out, advanced\n  \
         option.kv-cache-precision.precision  f16      one of f16 | q8_0\n"
    );
    assert_eq!(manager.state().catalog.create_requests, []);
}

#[test]
fn a_dry_run_asks_for_full_gpu_with_the_flag_and_words_the_mode_from_the_estimate() {
    let manager = FakeManager::start(modes_site(by_context_default()));

    let output = run(&manager, &["deploy", "qwen", "--dry-run", "--full-gpu"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    assert_eq!(
        stdout.lines().take(3).collect::<Vec<_>>(),
        [
            "✔ Qwen 3.8 27B (balanced) on gb10-host Simulated models fits now",
            "Memory mode: full GPU, claims 12.5 GiB",
            "  Total context up to  196608, the largest that fits",
        ]
    );
    assert_eq!(
        manager.state().catalog.estimate_requests[0]
            .configuration
            .as_ref()
            .and_then(|configuration| configuration.memory_mode),
        Some(DeploymentMemoryMode {
            mode: Some(deployment_memory_mode::Mode::FullGpu(FullGpuMemoryMode {})),
        })
    );
}

#[test]
fn without_a_mode_flag_the_server_default_stands_and_no_mode_is_sent() {
    for (default, line) in [
        (by_context_default(), "Memory mode: by context"),
        (
            DeploymentMemoryMode {
                mode: Some(deployment_memory_mode::Mode::FullGpu(FullGpuMemoryMode {})),
            },
            "Memory mode: full GPU, claims 12.5 GiB",
        ),
    ] {
        let manager = FakeManager::start(modes_site(default));

        let output = run(&manager, &["deploy", "qwen", "--dry-run"]);

        assert_eq!(output.status.code(), Some(0));
        assert_eq!(text(&output.stdout).lines().nth(1), Some(line));
        assert_eq!(
            manager.state().catalog.estimate_requests[0]
                .configuration
                .as_ref()
                .and_then(|configuration| configuration.memory_mode),
            None
        );
    }
}

#[test]
fn a_full_gpu_only_profile_hides_the_parameters_its_offer_leaves_to_the_engine_and_deploys_in_full_gpu()
 {
    let mut state = deploy_site();
    state.catalog.estimate.memory_modes = Some(MemoryModes {
        default_mode: Some(DeploymentMemoryMode {
            mode: Some(deployment_memory_mode::Mode::FullGpu(FullGpuMemoryMode {})),
        }),
        by_context: None,
        by_context_unavailable_reason: MemoryModeUnavailableReason::NeedsSizing.into(),
        full_gpu: Some(FullGpuMemoryModeOffer {
            whole_pool_claim_bytes: 25 << 29,
            engine_decided_parameter_ids: vec![
                "total-context".to_owned(),
                "parallel-requests".to_owned(),
            ],
        }),
        full_gpu_unavailable_reason: MemoryModeUnavailableReason::Unspecified.into(),
    });
    state.catalog.estimate.total_context_bound = None;
    let manager = FakeManager::start(state);

    let dry_run = run(
        &manager,
        &["deploy", "qwen", "--dry-run", "--profile", "balanced"],
    );
    let deployed = run(
        &manager,
        &["deploy", "qwen", "--yes", "--profile", "balanced"],
    );

    assert_eq!(text(&dry_run.stderr), "");
    assert_eq!(dry_run.status.code(), Some(0));
    assert_eq!(
        text(&dry_run.stdout),
        "✔ Qwen 3.8 27B (balanced) on gb10-host Simulated models fits now\n\
         Memory mode: full GPU, claims 12.5 GiB\n\
         \n\
         Parameters, set with --set <parameter>=<value>\n  \
         Parameter                            Value   Accepts\n  \
         context-per-request                  32768   4096-262144 tokens\n  \
         flash-attention                      true    true or false, advanced\n  \
         api-key                              secret  secret, generated when left out, advanced\n  \
         option.kv-cache-precision.precision  f16     one of f16 | q8_0\n"
    );
    assert_eq!(deployed.status.code(), Some(0));
    // No value or mode is sent, so the server's full GPU pick stands.
    let state = manager.state();
    assert_eq!(
        state.catalog.estimate_requests[0].configuration,
        Some(LocalModelDeploymentConfiguration::default())
    );
    assert_eq!(
        state.catalog.create_requests,
        [create_request(
            LocalModelDeploymentConfiguration::default(),
            Some("qwen3-8-27b"),
            "Qwen 3.8 27B",
        )]
    );
}

#[test]
fn by_context_overrides_the_full_gpu_default_in_preview_and_creation() {
    let manager = FakeManager::start(modes_site(DeploymentMemoryMode {
        mode: Some(deployment_memory_mode::Mode::FullGpu(FullGpuMemoryMode {})),
    }));
    let preview = run(&manager, &["deploy", "qwen", "--by-context", "--dry-run"]);
    assert_eq!(preview.status.code(), Some(0));
    assert_eq!(
        text(&preview.stdout).lines().nth(1),
        Some("Memory mode: by context")
    );

    let output = run(&manager, &["deploy", "qwen", "--by-context", "--yes"]);
    assert_eq!(output.status.code(), Some(0));
    let state = manager.state();
    let Some(create_model_deployment_request::Source::Local(local)) =
        state.catalog.create_requests[0].source.as_ref()
    else {
        panic!("a local create request");
    };
    for configuration in [
        &state.catalog.estimate_requests[0].configuration,
        &local.configuration,
    ] {
        assert_eq!(
            configuration.as_ref().unwrap().memory_mode,
            Some(by_context_default())
        );
    }
}

#[test]
fn deploying_with_the_full_gpu_flag_sends_the_mode() {
    let manager = FakeManager::start(modes_site(by_context_default()));

    let output = run(&manager, &["deploy", "qwen", "--full-gpu", "--yes"]);

    assert_eq!(output.status.code(), Some(0));
    let state = manager.state();
    assert_eq!(state.catalog.create_requests.len(), 1);
    let Some(create_model_deployment_request::Source::Local(local)) =
        state.catalog.create_requests[0].source.clone()
    else {
        panic!("a local create request");
    };
    assert_eq!(
        local
            .configuration
            .and_then(|configuration| configuration.memory_mode),
        Some(DeploymentMemoryMode {
            mode: Some(deployment_memory_mode::Mode::FullGpu(FullGpuMemoryMode {})),
        })
    );
}

#[test]
fn a_dry_run_in_yaml_prints_the_request_and_the_estimate() {
    let manager = FakeManager::start(deploy_site());

    let output = run(
        &manager,
        &[
            "--yaml",
            "deploy",
            "qwen",
            "--dry-run",
            "--set",
            "parallel-requests=2",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        yaml_documents(&text(&output.stdout)),
        [json!({
            "request": {
                "local": {
                    "modelId": "qwen3-8-27b",
                    "profileId": "balanced",
                    "placement": {"siteNodeId": NODE_ID, "executionTargetId": MODEL_TARGET_ID},
                    "configuration": {
                        "engineParameterValues": {
                            "values": [{"parameterId": "parallel-requests", "unsignedInteger": "2"}],
                        },
                    },
                },
                "exposure": {"direct": {"routeName": "qwen3-8-27b"}},
                "modelDeploymentName": "Qwen 3.8 27B",
            },
            "derived": [],
            "estimate": {
                "placementPreview": {"freeMemoryFit": "MEMORY_FIT_FITS"},
                "totalContextBound": {"tokens": "196608", "reason": "CONTEXT_BOUND_REASON_LARGEST_FIT"},
            },
            "advisories": [],
        })]
    );
    assert_eq!(manager.state().catalog.create_requests, []);
}

#[test]
fn a_dry_run_fails_when_a_launch_would_reject_the_values() {
    let mut state = deploy_site();
    state.catalog.estimate.hardware_class_estimates = vec![HardwareClassResourceEstimate {
        hardware_class_id: "nvidia".to_owned(),
        launch_rejection: Some(LaunchRejection {
            parameter_id: "context-per-request".to_owned(),
            reason: LaunchRejectionReason::AboveModelMaximum as i32,
            value: 300_000,
            limit: 262_144,
        }),
        ..HardwareClassResourceEstimate::default()
    }];
    let manager = FakeManager::start(state);

    let output = run(&manager, &["deploy", "qwen", "--dry-run"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        text(&output.stderr),
        "a launch would reject these values: Context per request of 300000 tokens is above the model's maximum context of 262144 tokens; lower it\n"
    );
    assert_eq!(manager.state().catalog.create_requests, []);
}

#[test]
fn a_dry_run_states_the_bounds_and_the_overcommit_the_server_answers() {
    let mut state = deploy_site();
    state.catalog.estimate.total_context_bound = Some(ContextBound {
        tokens: 98_304,
        reason: ContextBoundReason::LargestFit as i32,
    });
    state.catalog.estimate.context_per_request_bound = Some(ContextBound {
        tokens: 262_144,
        reason: ContextBoundReason::ModelMaximum as i32,
    });
    state.catalog.estimate.overcommit = Some(ContextOvercommit {
        consequence: ContextOvercommitConsequence::RequestsRecomputed as i32,
    });
    let manager = FakeManager::start(state);

    let dry_run = run(&manager, &["deploy", "qwen", "--dry-run"]);

    assert_eq!(dry_run.status.code(), Some(0));
    assert_eq!(
        text(&dry_run.stdout),
        "✔ Qwen 3.8 27B (balanced) on gb10-host Simulated models fits now
  Total context up to        98304, the largest that fits
  Context per request up to  262144, the model's maximum
! Overcommitted: once the total context is full, requests are recomputed

Parameters, set with --set <parameter>=<value>
  Parameter                            Value    Accepts
  context-per-request                  32768    4096-262144 tokens
  parallel-requests                    4        1-64
  total-context                        follows  4096 or more tokens
  flash-attention                      true     true or false, advanced
  api-key                              secret   secret, generated when left out, advanced
  option.kv-cache-precision.precision  f16      one of f16 | q8_0
"
    );
}

#[test]
fn wait_without_a_terminal_writes_a_line_per_step_change_then_the_ready_line() {
    let manager = FakeManager::start(wait_site());
    let watch = manager.script_watch();

    let child = spawn_model(&manager, &["wait", "qwen"], Timing::test());
    let request = watch.wait_subscribed();
    let gib = 1024 * 1024 * 1024;
    let total = 7 * gib + gib / 5;
    for deployment in [
        starting(ModelDeploymentStatus::Preparing, 0, None),
        starting(
            ModelDeploymentStatus::Downloading,
            1,
            Some(bytes(0, total, 0)),
        ),
        starting(
            ModelDeploymentStatus::Downloading,
            1,
            Some(bytes(3_328_599_655, total, 43)),
        ),
        starting(
            ModelDeploymentStatus::Downloading,
            1,
            Some(bytes(3_650_000_000, total, 47)),
        ),
        starting(
            ModelDeploymentStatus::Downloading,
            1,
            Some(bytes(total, total, 100)),
        ),
        starting(
            ModelDeploymentStatus::Loading,
            4,
            Some(bytes(total, total, 100)),
        ),
        ready(),
    ] {
        watch.push_models(vec![deployment]);
    }
    let output = child.wait_with_output().expect("dotc model wait");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stderr),
        "Waiting for Qwen (qwen-1) on gb10-host
Queued
Checking artifacts
Downloading artifacts: 0 bytes / 7.2 GiB downloaded · 0%
Downloading artifacts: 3.1 GiB / 7.2 GiB downloaded · 43%
Downloading artifacts: 7.2 GiB / 7.2 GiB downloaded · 100%
Loading model
"
    );
    assert_eq!(
        text(&output.stdout),
        "✔ Qwen is ready (4m12s) · route qwen-chat\n"
    );
    assert_eq!(request.subscriptions.len(), 1);
}

#[test]
fn wait_on_a_failed_deployment_names_the_failure_and_its_logs_command_on_stderr_only() {
    let manager = FakeManager::start(wait_site());
    let watch = manager.script_watch();

    let child = spawn_model(&manager, &["wait", "qwen-1"], Timing::test());
    watch.wait_subscribed();
    watch.push_models(vec![starting(
        ModelDeploymentStatus::Downloading,
        1,
        Some(bytes(1024 * 1024 * 1024, 2 * 1024 * 1024 * 1024, 50)),
    )]);
    let mut failed = qwen(ModelDeploymentStatus::Failed);
    failed.state.as_mut().expect("state").failure = Some(ModelDeploymentFailure {
        code: "engine_exited".to_owned(),
        message: "the engine exited".to_owned(),
        diagnostics: vec!["exit code 137".to_owned(), "out of memory".to_owned()],
    });
    watch.push_models(vec![failed]);
    let output = child.wait_with_output().expect("dotc model wait");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "Waiting for Qwen (qwen-1) on gb10-host
Queued
Downloading artifacts: 1 GiB / 2 GiB downloaded · 50%
model deployment Qwen (qwen-1) failed: the engine exited (exit code 137; out of memory); see \
`dotc model logs qwen-1`
"
    );
}

#[test]
fn wait_ends_when_the_deployment_is_removed_paused_or_torn_down() {
    for (last, ending) in [
        (
            None,
            "model deployment Qwen (qwen-1) was removed; see `dotc model list`",
        ),
        (
            Some(ModelDeploymentDesiredState::Paused),
            "model deployment Qwen (qwen-1) was paused before it was ready",
        ),
        (
            Some(ModelDeploymentDesiredState::Teardown),
            "model deployment Qwen (qwen-1) is being torn down",
        ),
    ] {
        let manager = FakeManager::start(wait_site());
        let watch = manager.script_watch();

        let child = spawn_model(&manager, &["wait", "qwen-1"], Timing::test());
        watch.wait_subscribed();
        watch.push_models(vec![qwen(ModelDeploymentStatus::Queued)]);
        watch.push_models(
            last.map(|desired| {
                let mut deployment = qwen(ModelDeploymentStatus::Loading);
                deployment.desired_state = desired as i32;
                deployment
            })
            .into_iter()
            .collect(),
        );
        let output = child.wait_with_output().expect("dotc model wait");

        assert_eq!(output.status.code(), Some(1), "{ending}");
        assert_eq!(text(&output.stdout), "", "{ending}");
        assert_eq!(
            text(&output.stderr),
            format!("Waiting for Qwen (qwen-1) on gb10-host\nQueued\n{ending}\n")
        );
    }
}

#[test]
fn wait_right_after_a_resume_skips_the_watchs_read_from_before_the_resume() {
    let at = |seconds| Timestamp { seconds, nanos: 0 };
    let mut resuming = qwen(ModelDeploymentStatus::Queued);
    resuming.state.as_mut().expect("state").updated_at = Some(at(1_100));
    let mut paused = qwen(ModelDeploymentStatus::Paused);
    paused.desired_state = ModelDeploymentDesiredState::Paused as i32;
    paused.state.as_mut().expect("state").updated_at = Some(at(1_050));
    let mut loading = starting(ModelDeploymentStatus::Loading, 4, None);
    loading.state.as_mut().expect("state").updated_at = Some(at(1_200));
    let mut site = wait_site();
    site.model_deployments = vec![resuming];
    let manager = FakeManager::start(site);
    let watch = manager.script_watch();

    let child = spawn_model(&manager, &["wait", "qwen-1"], Timing::test());
    watch.wait_subscribed();
    for deployment in [paused, loading, ready()] {
        watch.push_models(vec![deployment]);
    }
    let output = child.wait_with_output().expect("dotc model wait");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stderr),
        "Waiting for Qwen (qwen-1) on gb10-host\nQueued\nLoading model\n"
    );
    assert_eq!(
        text(&output.stdout),
        "✔ Qwen is ready (4m12s) · route qwen-chat\n"
    );
}

#[test]
fn wait_past_its_timeout_exits_124_with_the_last_state() {
    let manager = FakeManager::start(wait_site());
    let watch = manager.script_watch();

    let child = spawn_model(
        &manager,
        &["wait", "qwen-1", "--timeout", "300ms"],
        Timing::test(),
    );
    watch.wait_subscribed();
    watch.push_models(vec![starting(ModelDeploymentStatus::Preparing, 2, None)]);
    let output = child.wait_with_output().expect("dotc model wait");

    assert_eq!(output.status.code(), Some(124));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "Waiting for Qwen (qwen-1) on gb10-host
Queued
Preparing engine
model deployment Qwen (qwen-1) is not ready after 300ms; its last state is Preparing engine; wait \
again with `dotc model wait qwen-1`
"
    );
    drop(watch);
}

#[test]
fn wait_fails_when_the_watch_ends_or_goes_silent() {
    let mut silent = Timing::test();
    silent.watch.watcher_silence = Duration::from_millis(300);
    for (timing, end_stream, reason) in [
        (Timing::test(), true, "the watch ended"),
        (silent, false, "nothing came for 300ms"),
    ] {
        let manager = FakeManager::start(wait_site());
        let watch = manager.script_watch();

        let child = spawn_model(&manager, &["wait", "qwen-1"], timing);
        watch.wait_subscribed();
        watch.push_models(vec![qwen(ModelDeploymentStatus::Queued)]);
        let held = if end_stream {
            watch.end();
            None
        } else {
            Some(watch)
        };
        let output = child.wait_with_output().expect("dotc model wait");

        assert_eq!(output.status.code(), Some(1), "{reason}");
        assert_eq!(text(&output.stdout), "", "{reason}");
        assert_eq!(
            text(&output.stderr),
            format!(
                "Waiting for Qwen (qwen-1) on gb10-host\nQueued\nlost the site manager while \
                 waiting for model deployment Qwen (qwen-1): {reason}; wait again with `dotc \
                 model wait qwen-1`\n"
            )
        );
        drop(held);
    }
}

#[test]
fn wait_reopens_a_watch_the_manager_ends_as_unavailable() {
    let manager = FakeManager::start(wait_site());
    let first = manager.script_watch();
    let second = manager.script_watch();

    let child = spawn_model(&manager, &["wait", "qwen-1"], Timing::test());
    first.wait_subscribed();
    first.push_models(vec![qwen(ModelDeploymentStatus::Queued)]);
    first.fail(Status::unavailable("the manager is shutting down"));
    second.wait_subscribed();
    second.push_models(vec![ready()]);
    let output = child.wait_with_output().expect("dotc model wait");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stderr),
        "Waiting for Qwen (qwen-1) on gb10-host\nQueued\nReady\n"
    );
    assert_eq!(
        text(&output.stdout),
        "✔ Qwen is ready (4m12s) · route qwen-chat\n"
    );
    assert_eq!(
        manager
            .calls()
            .iter()
            .filter(|call| call.rpc == Rpc::WatchResources)
            .count(),
        2
    );
}

#[test]
fn wait_on_a_ready_deployment_ends_from_its_read_and_in_yaml_prints_it_as_show_does() {
    let mut site = wait_site();
    site.model_deployments = vec![ready()];
    let manager = FakeManager::start(site);

    let waited = spawn_model(&manager, &["wait", "qwen-1", "--yaml"], Timing::test())
        .wait_with_output()
        .expect("dotc model wait");
    let shown = run(&manager, &["show", "qwen-1", "--yaml"]);

    assert_eq!(text(&waited.stderr), "");
    assert!(
        !manager
            .calls()
            .iter()
            .any(|call| call.rpc == Rpc::WatchResources)
    );
    assert_eq!(waited.status.code(), Some(0));
    assert_eq!(text(&shown.stderr), "");
    assert_eq!(
        yaml_documents(&text(&waited.stdout)),
        yaml_documents(&text(&shown.stdout))
    );
    assert_eq!(
        yaml_documents(&text(&waited.stdout))[0]["modelDeploymentId"],
        "qwen-1"
    );
}

#[test]
fn deploy_with_wait_follows_the_new_deployment_past_a_read_that_predates_it() {
    let manager = FakeManager::start(deploy_site());
    let watch = manager.script_watch();

    let child = spawn_model(
        &manager,
        &["deploy", "qwen", "--yes", "--wait"],
        Timing::test(),
    );
    watch.wait_subscribed();
    let created = manager.model_deployment("created-1");
    let with_status = |status: ModelDeploymentStatus| ModelDeployment {
        state: Some(ModelDeploymentState {
            status: status as i32,
            ..ModelDeploymentState::default()
        }),
        ..created.clone()
    };
    watch.push_models(vec![]);
    watch.push_models(vec![with_status(ModelDeploymentStatus::Queued)]);
    watch.push_models(vec![with_status(ModelDeploymentStatus::Ready)]);
    let output = child.wait_with_output().expect("dotc model deploy");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stderr),
        "Waiting for Qwen 3.8 27B (created-1) on gb10-host\nQueued\nReady\n"
    );
    assert_eq!(text(&output.stdout), "✔ Qwen 3.8 27B is ready\n");
    assert_eq!(manager.state().catalog.create_requests.len(), 1);
}

#[test]
fn wait_on_a_terminal_redraws_the_step_list_and_leaves_it_above_the_ready_line() {
    let manager = FakeManager::start(wait_site());
    let watch = manager.script_watch();
    let driver = thread::spawn(move || {
        watch.wait_subscribed();
        for deployment in [
            starting(ModelDeploymentStatus::Preparing, 0, None),
            starting(
                ModelDeploymentStatus::Downloading,
                1,
                Some(bytes(512 * 1024 * 1024, 1024 * 1024 * 1024, 50)),
            ),
            starting(ModelDeploymentStatus::Loading, 4, None),
            ready(),
        ] {
            watch.push_models(vec![deployment]);
        }
    });

    let Some(run) = run_in_pty(
        rich_terminal_command(&manager, &["wait", "qwen-1"]),
        Session::new([Step::Wait("is ready")])
            .with_stdout_on_terminal()
            .with_stderr_on_terminal(),
    ) else {
        return;
    };
    driver.join().expect("watch driver");

    assert_eq!(run.code(), Some(0), "screen:\n{}", run.session());
    let session = run.session();
    let lines = session
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(
        lines,
        [
            "Waiting for Qwen (qwen-1) on gb10-host",
            "  OK Checking artifacts",
            "  OK Downloading artifacts",
            "  OK Preparing engine",
            "  OK Starting",
            "  OK Loading model",
            "OK Qwen is ready (4m12s) · route qwen-chat",
        ],
        "{session}"
    );
}

#[test]
fn ctrl_c_ends_the_wait_with_130_and_leaves_the_deployment_alone() {
    let manager = FakeManager::start(wait_site());
    let watch = manager.script_watch();
    // The initial read already shows Queued. Only the watch can show Checking artifacts.
    watch.push_models(vec![starting(ModelDeploymentStatus::Preparing, 0, None)]);

    let Some(run) = run_in_pty(
        rich_terminal_command(&manager, &["wait", "qwen-1"]),
        Session::new([Step::Wait("Checking artifacts"), Step::Send(b"\x03")])
            .with_stderr_on_terminal(),
    ) else {
        return;
    };

    assert_eq!(run.code(), Some(130), "screen:\n{}", run.session());
    assert_eq!(run.stdout(), "");
    assert_eq!(
        manager
            .calls()
            .iter()
            .map(|call| call.rpc)
            .collect::<Vec<_>>(),
        [
            Rpc::ListModelDeployments,
            Rpc::ListConfiguredExecutionTargets,
            Rpc::WatchResources
        ]
    );
    drop(watch);
}

#[test]
fn wait_on_a_terminal_with_stderr_redirected_writes_plain_progress_lines() {
    let manager = FakeManager::start(wait_site());
    let watch = manager.script_watch();
    let driver = thread::spawn(move || {
        watch.wait_subscribed();
        watch.push_models(vec![starting(ModelDeploymentStatus::Preparing, 2, None)]);
        watch.push_models(vec![ready()]);
    });

    let Some(run) = run_in_pty(
        rich_terminal_command(&manager, &["wait", "qwen-1"]),
        Session::new([Step::Wait("is ready")]).with_stdout_on_terminal(),
    ) else {
        return;
    };
    driver.join().expect("watch driver");

    assert_eq!(run.code(), Some(0), "screen:\n{}", run.session());
    assert_eq!(
        run.stderr(),
        "Waiting for Qwen (qwen-1) on gb10-host\nQueued\nPreparing engine\n"
    );
}

fn create_request(
    configuration: LocalModelDeploymentConfiguration,
    route: Option<&str>,
    name: &str,
) -> CreateModelDeploymentRequest {
    CreateModelDeploymentRequest {
        source: Some(create_model_deployment_request::Source::Local(
            CreateLocalModelDeploymentRequest {
                model_id: "qwen3-8-27b".to_owned(),
                profile_id: "balanced".to_owned(),
                placement: Some(placement()),
                configuration: Some(configuration),
            },
        )),
        exposure: Some(ModelDeploymentExposure {
            kind: Some(match route {
                Some(route) => model_deployment_exposure::Kind::Direct(DirectRouteExposure {
                    route_name: route.to_owned(),
                    ..Default::default()
                }),
                None => model_deployment_exposure::Kind::Hidden(HiddenDeploymentExposure {}),
            }),
        }),
        model_deployment_name: Some(name.to_owned()),
    }
}

/// By context as the memory mode.
fn by_context_default() -> DeploymentMemoryMode {
    DeploymentMemoryMode {
        mode: Some(deployment_memory_mode::Mode::ByContext(
            ByContextMemoryMode {},
        )),
    }
}

/// The deploy site whose estimate offers both memory modes, with `default` as the server's pick.
fn modes_site(default: DeploymentMemoryMode) -> FakeState {
    let mut state = deploy_site();
    state.catalog.estimate.memory_modes = Some(MemoryModes {
        default_mode: Some(default),
        by_context: Some(ByContextMemoryModeOffer {}),
        full_gpu: Some(FullGpuMemoryModeOffer {
            whole_pool_claim_bytes: 25 << 29,
            engine_decided_parameter_ids: vec!["total-context".to_owned()],
        }),
        ..MemoryModes::default()
    });
    state
}

/// The deploy site whose estimate offers the configuration's pin, which the server picks, and
/// the line's default.
fn releases_site() -> FakeState {
    let mut state = deploy_site();
    let sizing = |level: SizingLevel| {
        Some(SizingStatus {
            level: level.into(),
        })
    };
    state.catalog.estimate.hardware_class_estimates = vec![HardwareClassResourceEstimate {
        resolved_engine_release_id: "2026-10-02".to_owned(),
        engine_release_choices: vec![
            EngineReleaseChoice {
                engine_release_id: "2026-11-13".to_owned(),
                engine_version: "b7120".to_owned(),
                released_on: "2026-11-12".to_owned(),
                sizing_status: sizing(SizingLevel::NotSized),
            },
            EngineReleaseChoice {
                engine_release_id: "2026-10-02".to_owned(),
                engine_version: "b7001".to_owned(),
                released_on: "2026-10-01".to_owned(),
                sizing_status: sizing(SizingLevel::Fitted),
            },
        ],
        ..HardwareClassResourceEstimate::default()
    }];
    state
}

/// The catalog site whose balanced profile previews with context, sizing, advanced and secret
/// parameters and a KV cache precision option, starting from 32768 tokens per request and a
/// total context that follows.
fn deploy_site() -> FakeState {
    let mut state = catalog_site();
    let model = &mut state.catalog.models[0];
    model.configurations = vec![ModelEngineConfiguration {
        configuration_id: "gguf".to_owned(),
        options: vec![ModelConfigurationOption {
            option_id: "kv-cache-precision".to_owned(),
            parameters: vec![ModelOptionParameterDefinition {
                parameter_id: "precision".to_owned(),
                display_name: "Precision".to_owned(),
                parameter_type: Some(
                    model_option_parameter_definition::ParameterType::StringEnum(
                        StringEnumModelOptionParameterSchema {
                            values: vec!["f16".to_owned(), "q8_0".to_owned()],
                        },
                    ),
                ),
            }],
            ..ModelConfigurationOption::default()
        }],
        ..ModelEngineConfiguration::default()
    }];
    model.options = vec![ModelOption {
        option_id: "kv-cache-precision".to_owned(),
        display_name: "KV cache".to_owned(),
        summary: "How precisely the context cache is stored.".to_owned(),
        visibility: ParameterVisibility::Basic.into(),
        ..ModelOption::default()
    }];
    let balanced = &mut state.catalog.compatibility.entries[0];
    balanced.starting_total_context_tokens = Some(131_072);
    balanced.starting_total_context_source = StartingTotalContextSource::DerivedTotal.into();

    let tokens = |minimum, maximum| {
        parameter_definition::ParameterType::UnsignedInteger(UnsignedIntegerParameterSchema {
            minimum,
            maximum,
            unit: "tokens".to_owned(),
            ..UnsignedIntegerParameterSchema::default()
        })
    };
    state.catalog.preview = PreviewLocalModelDeploymentResponse {
        resolved_snapshot: Some(ResolvedLocalModelDeploymentSnapshot {
            model_id: "qwen3-8-27b".to_owned(),
            configuration_id: "gguf".to_owned(),
            profile_id: "balanced".to_owned(),
            engine_parameter_schema: Some(EngineParameterSchema {
                parameters: vec![
                    definition(
                        "context-per-request",
                        "Context per request",
                        ParameterVisibility::Basic,
                        tokens(4096, Some(262_144)),
                    ),
                    definition(
                        "parallel-requests",
                        "Parallel requests",
                        ParameterVisibility::Basic,
                        parameter_definition::ParameterType::UnsignedInteger(
                            UnsignedIntegerParameterSchema {
                                minimum: 1,
                                maximum: Some(64),
                                ..UnsignedIntegerParameterSchema::default()
                            },
                        ),
                    ),
                    definition(
                        "total-context",
                        "Total context",
                        ParameterVisibility::Basic,
                        tokens(4096, None),
                    ),
                    definition(
                        "flash-attention",
                        "Flash attention",
                        ParameterVisibility::Advanced,
                        parameter_definition::ParameterType::Boolean(
                            BooleanParameterSchema::default(),
                        ),
                    ),
                    definition(
                        "api-key",
                        "API key",
                        ParameterVisibility::Advanced,
                        parameter_definition::ParameterType::Secret(
                            SecretParameterSchema::default(),
                        ),
                    ),
                ],
                ..EngineParameterSchema::default()
            }),
            engine_parameter_values: Some(ParameterValues {
                values: vec![
                    value(
                        "context-per-request",
                        parameter_value::Value::UnsignedInteger(32768),
                    ),
                    value(
                        "parallel-requests",
                        parameter_value::Value::UnsignedInteger(4),
                    ),
                    value(
                        "total-context",
                        parameter_value::Value::UnsignedInteger(131_072),
                    ),
                    value("flash-attention", parameter_value::Value::Boolean(true)),
                    value(
                        "api-key",
                        parameter_value::Value::String("not-shown".to_owned()),
                    ),
                ],
            }),
            resolved_options: vec![ResolvedModelOption {
                values: Some(ModelOptionValues {
                    option_id: "kv-cache-precision".to_owned(),
                    values: vec![ModelOptionParameterValue {
                        parameter_id: "precision".to_owned(),
                        value: Some(model_option_parameter_value::Value::String(
                            "f16".to_owned(),
                        )),
                    }],
                }),
            }],
            ..ResolvedLocalModelDeploymentSnapshot::default()
        }),
        advisories: Vec::new(),
    };
    state.catalog.estimate = EstimateLocalModelResourcesResponse {
        placement_preview: Some(PlacementPreview {
            free_memory_fit: MemoryFit::Fits.into(),
            ..PlacementPreview::default()
        }),
        total_context_bound: Some(ContextBound {
            tokens: 196_608,
            reason: ContextBoundReason::LargestFit as i32,
        }),
        ..EstimateLocalModelResourcesResponse::default()
    };
    state
}

fn definition(
    id: &str,
    name: &str,
    visibility: ParameterVisibility,
    kind: parameter_definition::ParameterType,
) -> ParameterDefinition {
    ParameterDefinition {
        parameter_id: id.to_owned(),
        display_name: name.to_owned(),
        summary: format!("What {} does.", name.to_lowercase()),
        visibility: visibility.into(),
        parameter_type: Some(kind),
        ..ParameterDefinition::default()
    }
}

fn value(id: &str, value: parameter_value::Value) -> ParameterValue {
    ParameterValue {
        parameter_id: id.to_owned(),
        value: Some(value),
    }
}

/// A site with one model target and one catalog model whose balanced profile fits it now and
/// whose long-context profile is too large for it.
fn catalog_site() -> FakeState {
    let mut state = FakeState::with_models(Vec::new());
    state.catalog.models = vec![Model {
        model_id: "qwen3-8-27b".to_owned(),
        display_name: "Qwen 3.8 27B".to_owned(),
        profiles: ["balanced", "long-context"]
            .into_iter()
            .map(|profile_id| ModelProfile {
                profile_id: profile_id.to_owned(),
                configuration_ids: vec!["gguf".to_owned()],
                ..ModelProfile::default()
            })
            .collect(),
        ..Model::default()
    }];
    state.catalog.compatibility = ListModelProfileCompatibilityResponse {
        targets: vec![TargetCompatibility {
            target: Some(placement()),
            status: ModelCompatibilityStatus::Runs.into(),
            ..TargetCompatibility::default()
        }],
        entries: vec![
            compatibility("balanced", MemoryFit::Fits),
            compatibility("long-context", MemoryFit::Exceeds),
        ],
        profiles: Vec::new(),
    };
    state
}

fn compatibility(profile_id: &str, fit: MemoryFit) -> ModelProfileCompatibility {
    ModelProfileCompatibility {
        model_id: "qwen3-8-27b".to_owned(),
        profile_id: profile_id.to_owned(),
        target: Some(placement()),
        status: ModelCompatibilityStatus::Runs.into(),
        memory_fit: fit.into(),
        free_memory_fit: fit.into(),
        ..ModelProfileCompatibility::default()
    }
}

fn placement() -> ExactPlacement {
    ExactPlacement {
        site_node_id: NODE_ID.to_owned(),
        execution_target_id: MODEL_TARGET_ID.to_owned(),
    }
}

/// A site with the queued deployment `Qwen` (`qwen-1`), a member of the route `qwen-chat`.
fn wait_site() -> FakeState {
    let mut state = FakeState::with_models(vec![qwen(ModelDeploymentStatus::Queued)]);
    state.catalog.routes = vec![InferenceRouteView {
        route: Some(InferenceRoute {
            inference_route_id: "route-1".to_owned(),
            name: "qwen-chat".to_owned(),
            enabled: true,
            fallback_groups: vec![FallbackGroup {
                model_deployment_ids: vec!["qwen-1".to_owned()],
                ..FallbackGroup::default()
            }],
            generation: 1,
            ..Default::default()
        }),
        ..InferenceRouteView::default()
    }];
    state
}

/// The deployment `Qwen` (`qwen-1`) with an observed status and nothing else reported.
fn qwen(status: ModelDeploymentStatus) -> ModelDeployment {
    local_model_deployment(
        "qwen-1",
        "Qwen",
        status,
        ModelDeploymentDesiredState::Present,
    )
}

/// `Qwen` starting with every step, on the step at `current`, reporting `progress`.
fn starting(
    status: ModelDeploymentStatus,
    current: u32,
    progress: Option<ModelDeploymentProgress>,
) -> ModelDeployment {
    let mut deployment = qwen(status);
    let state = deployment.state.as_mut().expect("state");
    state.progress = progress;
    state.steps = Some(ModelDeploymentSteps {
        steps: [
            ModelDeploymentStep::CheckingArtifacts,
            ModelDeploymentStep::DownloadingArtifacts,
            ModelDeploymentStep::PreparingEngine,
            ModelDeploymentStep::Starting,
            ModelDeploymentStep::LoadingModel,
        ]
        .map(|step| step as i32)
        .to_vec(),
        current,
    });
    deployment
}

/// `Qwen` ready 4 minutes 12 seconds after it started.
fn ready() -> ModelDeployment {
    let mut deployment = qwen(ModelDeploymentStatus::Ready);
    let state = deployment.state.as_mut().expect("state");
    state.started_at = Some(Timestamp {
        seconds: 1_000,
        nanos: 0,
    });
    state.updated_at = Some(Timestamp {
        seconds: 1_252,
        nanos: 0,
    });
    deployment
}

/// The deployment the guided flows create (`created-1`), starting on its last step.
fn created_starting() -> ModelDeployment {
    let mut deployment = starting(ModelDeploymentStatus::Loading, 4, None);
    deployment.model_deployment_id = "created-1".to_owned();
    deployment.model_deployment_name = "Qwen 3.8 27B".to_owned();
    deployment
}

/// The created deployment ready 4 minutes 12 seconds after it started.
fn created_ready() -> ModelDeployment {
    ModelDeployment {
        model_deployment_id: "created-1".to_owned(),
        model_deployment_name: "Qwen 3.8 27B".to_owned(),
        ..ready()
    }
}

fn bytes(completed: u64, total: u64, percent: u32) -> ModelDeploymentProgress {
    ModelDeploymentProgress {
        percent: Some(percent),
        completed,
        total: Some(total),
        unit: ModelDeploymentProgressUnit::Bytes as i32,
    }
}

/// Starts `dotc model <arguments>` against the manager without a terminal, on `timing`, with its
/// output piped for the test to read once it exits.
fn spawn_model(manager: &FakeManager, arguments: &[&str], timing: Timing) -> Child {
    dotc_at("model", &manager.address().to_string(), arguments)
        .env(TEST_TIMING_ENVIRONMENT, timing.to_environment())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start dotc model")
}

fn run(manager: &FakeManager, arguments: &[&str]) -> Output {
    dotc_at("model", &manager.address().to_string(), arguments)
        .output()
        .expect("run dotc model")
}

/// `dotc model <arguments>` against the manager, for a pseudo-terminal to run as its controlling
/// terminal.
fn terminal_command(manager: &FakeManager, arguments: &[&str]) -> Command {
    let mut command = isolated_dotc();
    command
        .arg("model")
        .args(arguments)
        .env("DOTCORE_MANAGEMENT_ADDR", manager.address().to_string());
    command
}

/// A command on a terminal type that draws arrow-key prompts.
fn rich_terminal_command(manager: &FakeManager, arguments: &[&str]) -> Command {
    let mut command = terminal_command(manager, arguments);
    command.env("TERM", "xterm-256color");
    command
}

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}
