//! Whole-flow tests of the guided model deploy.
//!
//! Drive a scripted terminal through the forms against a fake site: the basic path, skipped
//! steps, command-line answers, going back, a refused deployment, cancellation, a line terminal
//! and the server's context answers.

use dotcore_proto::dotcore::{
    catalog::v1::{
        ModelOptionParameterValue, ModelOptionValues, ParameterDefinition, ParameterValues,
        ParameterVisibility, UnsignedIntegerParameterSchema, model_option_parameter_value,
        parameter_definition, parameter_value,
    },
    model::v1::{
        ContextBound, ContextBoundReason, ContextOvercommit, ContextOvercommitConsequence,
        CreateLocalModelDeploymentRequest, CreateModelDeploymentRequest, DeploymentMemoryMode,
        DirectRouteExposure, EngineReleaseChoice, EstimateLocalModelResourcesRequest,
        EstimateLocalModelResourcesResponse, FullGpuMemoryMode, FullGpuMemoryModeOffer,
        LaunchRejection, LaunchRejectionReason, LocalModelDeploymentConfiguration,
        MemoryModeUnavailableReason, MemoryModes, ModelDeploymentExposure,
        PreviewLocalModelDeploymentRequest, SizingLevel, SizingStatus,
        create_model_deployment_request, deployment_memory_mode, model_deployment_exposure,
    },
};
use tonic::Status;

use super::{
    WizardDefaults, route_name, run,
    test_support::{FakeSite, gpu1, gpu2, value},
};
use crate::{
    deploy::Setting,
    terminal::{
        FormAnswer, FormPrompt, Message, PromptError, ScriptedAnswer, ScriptedPrompt,
        ScriptedTerminal,
    },
};

#[tokio::test(flavor = "multi_thread")]
async fn the_basic_path_shows_each_step_as_a_form_and_deploys_what_was_reviewed() {
    let site = FakeSite::two_machines();
    let mut terminal = ScriptedTerminal::interactive(basic_answers());

    let deployed = run(&site, &mut terminal, WizardDefaults::default())
        .await
        .expect("deployed");

    assert_eq!(deployed.model_deployment_id, "created-1");
    assert_eq!(terminal.remaining_answers(), 0);
    assert_eq!(
        terminal.lines(),
        [
            "Model & machine",
            "✘ Llama 4 Tiny can't be deployed: no profile runs on any machine",
            "✘ long-context can't be deployed: not supported on gpu1's hardware",
            "✔ Model & machine: Qwen 3.8 27B · balanced on gpu1 CUDA",
            "✔ Capabilities: Vision enabled true",
            "✘ Parallel requests expects a whole number",
            "✔ Context: 131072 total · 2 parallel · 32768 per request",
            "✔ Review & deploy: Qwen 3.8 27B · route qwen-3.8-27b",
            "✔ Memory on gpu1 CUDA: GPU 0 16.0 GiB of 24.0 GiB · fits",
        ],
        "one line per step, no memory block"
    );
    assert_eq!(
        titles(&terminal),
        [
            "select Model",
            "select Model",
            "select Machine",
            "select Profile",
            "select Profile",
            "form Capabilities: Vision enabled",
            "form Context: Total context, Parallel requests, Context per request, Batch size, Advanced settings",
            "form Context: Total context, Parallel requests, Context per request, Batch size, Advanced settings",
            "form Review & deploy: Deployment name, Route name",
        ]
    );
    assert_eq!(
        items(&terminal, 0),
        [
            "Llama 4 Tiny: llama-4-tiny (unavailable: no profile runs on any machine)",
            "Qwen 3.8 27B: qwen3-8-27b · fits now",
            "Gemma 4 E4B: gemma-4-e4b · fits now",
        ]
    );
    let ScriptedPrompt::Select(model) = &terminal.prompts()[0] else {
        panic!("the first prompt picks the model");
    };
    assert_eq!(model.default(), 1, "the first model that fits now");
    assert_eq!(
        items(&terminal, 2),
        ["gpu1 CUDA: fits now", "gpu2 CUDA: needs memory freed"]
    );
    assert_eq!(
        items(&terminal, 3),
        [
            "balanced: fits now · fits up to 49152 per request, all requests at once",
            "long-context (unavailable: not supported on gpu1's hardware)",
        ]
    );

    let context = form(&terminal, 6);
    assert_eq!(
        context.steps,
        [
            "Model & machine",
            "Capabilities",
            "Context",
            "Review & deploy"
        ]
    );
    assert_eq!(context.current, 2);
    assert_eq!(
        fields(context),
        [
            "Total context = [131072] (follows the other two · 4096 or more tokens) What total context does.",
            "Parallel requests = [4] (1-64) What parallel requests does.",
            "Context per request = [32768] (4096-262144 tokens) What context per request does.",
            "Batch size = [512] (1-8192 tokens) What batch size does.",
            "Advanced settings = no[] () Adds the performance and memory settings and the launch command.",
        ]
    );
    let review = form(&terminal, 8);
    assert_eq!(
        fields(review),
        [
            "Deployment name = [Qwen 3.8 27B] () The name the console and dotc list the deployment by.",
            "Route name = [qwen-3.8-27b] (follows the name) The model name callers use.",
        ]
    );
    assert_eq!(
        review
            .notes
            .iter()
            .flat_map(Message::plain_lines)
            .collect::<Vec<_>>(),
        [
            "  Machine         gpu1 CUDA",
            "  Profile         balanced",
            "  Weights         Q4_K_M",
            "  Context         131072 total · 2 parallel · 32768 per request",
            "  Vision enabled  true",
            "  Batch size      1024",
        ]
    );
    assert_eq!(review.action.as_deref(), Some("Deploy"));
    assert_eq!(
        terminal.footers(),
        [footer()],
        "the fake's estimate stays the same for the parallel requests typed"
    );

    let requests = site.requests();
    assert_eq!(requests.previews.len(), 1);
    assert_eq!(
        requests.estimates.len(),
        4,
        "the starting values, vision on, two parallel requests, then the batch size"
    );
    assert_eq!(
        requests.creates,
        [create(
            gpu1(),
            vec![
                value("batch-size", parameter_value::Value::UnsignedInteger(1024)),
                value(
                    "parallel-requests",
                    parameter_value::Value::UnsignedInteger(2)
                ),
            ],
            vec![vision(true)],
            "Qwen 3.8 27B",
            "qwen-3.8-27b",
        )]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_single_target_and_no_basic_option_skip_the_machine_and_capabilities() {
    let site = FakeSite::one_machine();
    let mut terminal = ScriptedTerminal::interactive(accepting_answers());

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert_eq!(
        titles(&terminal),
        [
            "select Profile",
            "form Context: Total context, Parallel requests, Context per request, Batch size, Advanced settings",
            "form Review & deploy: Deployment name, Route name",
        ]
    );
    assert_eq!(
        form(&terminal, 1).steps,
        ["Model & machine", "Context", "Review & deploy"]
    );
    let requests = site.requests();
    assert_eq!(
        requests.estimates.len(),
        1,
        "nothing changed after the first estimate"
    );
    assert_eq!(
        requests.creates,
        [create(
            gpu1(),
            Vec::new(),
            Vec::new(),
            "Qwen 3.8 27B",
            "qwen-3.8-27b"
        )]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_context_step_leaves_out_what_the_server_picked_full_gpu_leaves_to_the_engine() {
    let mut site = FakeSite::one_machine();
    site.estimate.memory_modes = Some(MemoryModes {
        default_mode: Some(DeploymentMemoryMode {
            mode: Some(deployment_memory_mode::Mode::FullGpu(FullGpuMemoryMode {})),
        }),
        full_gpu: Some(FullGpuMemoryModeOffer {
            whole_pool_claim_bytes: 24 << 30,
            engine_decided_parameter_ids: vec!["total-context".to_owned(), "batch-size".to_owned()],
        }),
        by_context_unavailable_reason: MemoryModeUnavailableReason::NeedsSizing.into(),
        ..MemoryModes::default()
    });
    let mut terminal = ScriptedTerminal::interactive(accepting_answers());

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert_eq!(
        titles(&terminal),
        [
            "select Profile",
            "form Context: Parallel requests, Context per request, Advanced settings",
            "form Review & deploy: Deployment name, Route name",
        ]
    );
    // No mode is named, so the server's pick stands, with nothing left to the engine sent.
    let requests = site.requests();
    assert_eq!(
        requests
            .estimates
            .iter()
            .map(|request| (
                total(request),
                request
                    .configuration
                    .as_ref()
                    .and_then(|configuration| configuration.memory_mode)
            ))
            .collect::<Vec<_>>(),
        [(None, None)]
    );
    assert_eq!(created_total(&requests.creates), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn command_line_choices_answer_their_fields_without_asking() {
    let site = FakeSite::two_machines();
    let mut terminal = ScriptedTerminal::interactive([next(&[]), next(&[])]);

    run(
        &site,
        &mut terminal,
        WizardDefaults {
            profile: Some("balanced".to_owned()),
            node: Some("gpu2".to_owned()),
            name: Some("Chat".to_owned()),
            route: Some("chat".to_owned()),
            settings: vec![
                Setting::parse("parallel-requests=8").expect("setting"),
                Setting::parse("option.vision.enabled=false").expect("setting"),
            ],
            ..named("qwen")
        },
    )
    .await
    .expect("deployed");

    assert_eq!(
        titles(&terminal),
        [
            "form Context: Total context, Context per request, Batch size, Advanced settings",
            "form Review & deploy: ",
        ]
    );
    assert_eq!(
        site.requests().creates,
        [create(
            gpu2(),
            vec![value(
                "parallel-requests",
                parameter_value::Value::UnsignedInteger(8)
            )],
            vec![vision(false)],
            "Chat",
            "chat",
        )]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn going_back_reopens_the_previous_step_with_its_values() {
    let site = FakeSite::two_machines();
    let mut answers = basic_answers();
    // Back from the review to the context, then from the context to the capabilities.
    answers.truncate(8);
    answers.extend([
        back(),
        back(),
        next(&[]),
        next(&[("Context per request", "65536")]),
        next(&[]),
    ]);
    let mut terminal = ScriptedTerminal::interactive(answers);

    run(&site, &mut terminal, WizardDefaults::default())
        .await
        .expect("deployed");

    assert_eq!(
        titles(&terminal)[8..],
        [
            "form Review & deploy: Deployment name, Route name",
            "form Context: Total context, Parallel requests, Context per request, Batch size, Advanced settings",
            "form Capabilities: Vision enabled",
            "form Context: Total context, Parallel requests, Context per request, Batch size, Advanced settings",
            "form Review & deploy: Deployment name, Route name",
        ]
    );
    assert_eq!(
        values(form(&terminal, 9)),
        ["", "2", "", "1024", "no"],
        "the context reopens with the values typed"
    );
    assert_eq!(values(form(&terminal, 10)), ["true"]);
    assert_eq!(
        site.requests().creates[0],
        create(
            gpu1(),
            vec![
                value("batch-size", parameter_value::Value::UnsignedInteger(1024)),
                value(
                    "context-per-request",
                    parameter_value::Value::UnsignedInteger(65536)
                ),
                value(
                    "parallel-requests",
                    parameter_value::Value::UnsignedInteger(2)
                ),
            ],
            vec![vision(true)],
            "Qwen 3.8 27B",
            "qwen-3.8-27b",
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn going_back_from_the_first_form_asks_the_model_and_machine_again() {
    let site = FakeSite::one_machine();
    let mut answers = vec![
        ScriptedAnswer::SelectDefault,
        back(),
        ScriptedAnswer::Select(0),
    ];
    answers.extend(accepting_answers().into_iter().skip(1));
    let mut terminal = ScriptedTerminal::interactive(answers);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert_eq!(
        titles(&terminal)[..3],
        [
            "select Profile",
            "form Context: Total context, Parallel requests, Context per request, Batch size, Advanced settings",
            "select Profile",
        ]
    );
    assert_eq!(
        terminal.lines()[..4],
        [
            "Model & machine",
            "✔ Model & machine: Qwen 3.8 27B · balanced on gpu1 CUDA",
            "Model & machine",
            "✔ Model & machine: Qwen 3.8 27B · balanced on gpu1 CUDA",
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn protected_sites_require_a_key_unless_the_operator_opts_out_at_review() {
    for allow in [false, true] {
        let site = FakeSite::one_machine();
        let mut answers = accepting_answers();
        if allow {
            answers[2] = next(&[("Require API key", "no")]);
        }
        let mut terminal = ScriptedTerminal::interactive(answers);
        let defaults = WizardDefaults {
            protected_site: true,
            ..named("qwen")
        };
        run(&site, &mut terminal, defaults).await.unwrap();
        let access = form(&terminal, 2).fields.last().unwrap();
        assert_eq!(access.label, "Require API key");
        assert_eq!(access.value, "yes");
        let requests = site.requests();
        let Some(model_deployment_exposure::Kind::Direct(direct)) =
            requests.creates[0].exposure.as_ref().unwrap().kind.as_ref()
        else {
            panic!("expected direct route")
        };
        assert_eq!(direct.allow_anonymous, allow);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_deployment_returns_to_the_review_with_the_reason() {
    let site = FakeSite::one_machine();
    site.create_failures
        .lock()
        .expect("failures")
        .push_back(Status::already_exists("route qwen-3.8-27b already exists"));
    let mut answers = accepting_answers();
    answers.push(next(&[("Route name", "qwen-2")]));
    let mut terminal = ScriptedTerminal::interactive(answers);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert_eq!(
        form(&terminal, 3).notes.last().map(Message::plain_lines),
        Some(vec![
            "✘ The manager refused the deployment: route qwen-3.8-27b already exists".to_owned()
        ])
    );
    assert_eq!(
        site.requests().creates,
        [
            create(
                gpu1(),
                Vec::new(),
                Vec::new(),
                "Qwen 3.8 27B",
                "qwen-3.8-27b"
            ),
            create(gpu1(), Vec::new(), Vec::new(), "Qwen 3.8 27B", "qwen-2"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_at_a_form_or_a_list_sends_nothing() {
    let site = FakeSite::one_machine();
    let mut at_review = accepting_answers();
    at_review.pop();
    at_review.push(ScriptedAnswer::Cancelled);
    let mut at_review = ScriptedTerminal::interactive(at_review);
    let mut at_list = ScriptedTerminal::interactive([ScriptedAnswer::Cancelled]);

    for terminal in [&mut at_review, &mut at_list] {
        let error = run(&site, terminal, named("qwen"))
            .await
            .expect_err("cancelled");
        assert!(
            matches!(error.downcast_ref(), Some(PromptError::Cancelled)),
            "{error:#}"
        );
    }

    let requests = site.requests();
    assert_eq!(requests.estimates.len(), 1, "only the first walk estimated");
    assert_eq!(requests.creates, []);
}

#[tokio::test(flavor = "multi_thread")]
async fn going_back_with_nothing_to_ask_before_cancels() {
    let site = FakeSite::one_machine();
    let mut terminal = ScriptedTerminal::interactive([back()]);

    let error = run(
        &site,
        &mut terminal,
        WizardDefaults {
            profile: Some("balanced".to_owned()),
            ..named("qwen")
        },
    )
    .await
    .expect_err("cancelled");

    assert!(
        matches!(error.downcast_ref(), Some(PromptError::Cancelled)),
        "{error:#}"
    );
    assert_eq!(site.requests().creates, []);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_terminal_asks_each_field_and_states_the_memory_twice() {
    let site = FakeSite::one_machine();
    let mut answers = vec![ScriptedAnswer::SelectDefault];
    answers.extend((0..4).map(|_| ScriptedAnswer::Input(String::new())));
    answers.push(ScriptedAnswer::SelectDefault);
    answers.extend((0..2).map(|_| ScriptedAnswer::Input(String::new())));
    answers.push(ScriptedAnswer::SelectDefault);
    let mut terminal = ScriptedTerminal::interactive(answers).without_live_footer();

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert_eq!(
        titles(&terminal),
        [
            "select Profile",
            "input Total context (follows the other two · 4096 or more tokens) [131072]",
            "input Parallel requests (1-64) [4]",
            "input Context per request (4096-262144 tokens) [32768]",
            "input Batch size (1-8192 tokens) [512]",
            "select Advanced settings",
            "input Deployment name [Qwen 3.8 27B]",
            "input Route name (follows the name) [qwen-3.8-27b]",
            "select Deploy?",
        ]
    );
    let verdicts = terminal
        .lines()
        .iter()
        .filter(|line| *line == "✔ Memory: fits now")
        .count();
    assert_eq!(verdicts, 2, "after the context and at the review");
    let mut expected = lines(&[
        "Model & machine",
        "✔ Model & machine: Qwen 3.8 27B · balanced on gpu1 CUDA",
        "Context",
        "What total context does.",
        "What parallel requests does.",
        "What context per request does.",
        "What batch size does.",
        "Adds the performance and memory settings and the launch command.",
        "✔ Context: 131072 total · 4 parallel · 32768 per request",
    ]);
    expected.extend(memory());
    expected.push("Review & deploy".to_owned());
    expected.extend(memory());
    expected.extend(lines(&[
        "  Machine  gpu1 CUDA",
        "  Profile  balanced",
        "  Weights  Q4_K_M",
        "  Context  131072 total · 4 parallel · 32768 per request",
        "The name the console and dotc list the deployment by.",
        "The model name callers use.",
        "✔ Review & deploy: Qwen 3.8 27B · route qwen-3.8-27b",
        "✔ Memory on gpu1 CUDA: GPU 0 16.0 GiB of 24.0 GiB · fits",
    ]));
    assert_eq!(terminal.lines(), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_advanced_path_asks_performance_and_the_command_and_deploys_them() {
    let site = FakeSite::one_machine();
    let mut terminal = ScriptedTerminal::interactive([
        ScriptedAnswer::SelectDefault,
        next(&[("Advanced settings", "yes")]),
        next(&[("Flash attention", "false"), ("Vision enabled", "true")]),
        next(&[("Custom arguments", "--temp 0.7 --stop 'a b'")]),
        next(&[]),
    ]);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert_eq!(
        titles(&terminal),
        [
            "select Profile",
            "form Context: Total context, Parallel requests, Context per request, Batch size, \
             Advanced settings",
            "form Performance & memory: Flash attention, Vision enabled",
            "form Command: Custom arguments",
            "form Review & deploy: Deployment name, Route name",
        ]
    );
    let performance = form(&terminal, 2);
    assert_eq!(
        performance.steps,
        [
            "Model & machine",
            "Context",
            "Performance & memory",
            "Command",
            "Review & deploy"
        ]
    );
    assert_eq!(
        fields(performance),
        [
            "Flash attention = [true] (true or false) What flash attention does.",
            "Vision enabled = [] (true or false) Reads images in requests.",
        ]
    );
    let command = form(&terminal, 3);
    assert_eq!(
        fields(command),
        [
            "Custom arguments = [] () Arguments added at the end of the launch command, as a \
          command line."
        ]
    );
    assert_eq!(
        command
            .notes
            .iter()
            .flat_map(Message::plain_lines)
            .collect::<Vec<_>>(),
        [
            "! Dotcore doesn't check these arguments. Use them at your own risk.",
            "Launch command",
            "  {engine.executable} \\",
            "  --model {artifact:weights} \\",
            "  --flash-attn",
        ]
    );
    assert_eq!(
        terminal.lines()[2..5],
        [
            "✔ Context: 131072 total · 4 parallel · 32768 per request",
            "✔ Performance & memory: Flash attention false · Vision enabled true",
            "✔ Command: custom arguments --temp 0.7 --stop 'a b'",
        ]
    );
    let review = form(&terminal, 4);
    assert_eq!(
        review
            .notes
            .iter()
            .flat_map(Message::plain_lines)
            .collect::<Vec<_>>(),
        [
            "  Machine           gpu1 CUDA",
            "  Profile           balanced",
            "  Weights           Q4_K_M",
            "  Context           131072 total · 4 parallel · 32768 per request",
            "  Flash attention   false",
            "  Vision enabled    true",
            "  Custom arguments  --temp 0.7 --stop 'a b'",
        ]
    );

    let requests = site.requests();
    let tokens = ["--temp", "0.7", "--stop", "a b"]
        .map(str::to_owned)
        .to_vec();
    assert_eq!(
        requests.previews.len(),
        3,
        "the selection, the command step opening, then its custom arguments"
    );
    assert_eq!(custom_arguments(&requests.previews[2]), tokens);
    let mut expected = create(
        gpu1(),
        vec![value(
            "flash-attention",
            parameter_value::Value::Boolean(false),
        )],
        vec![vision(true)],
        "Qwen 3.8 27B",
        "qwen-3.8-27b",
    );
    if let Some(create_model_deployment_request::Source::Local(local)) = &mut expected.source {
        local
            .configuration
            .as_mut()
            .expect("configuration")
            .custom_argument_tokens = tokens;
    }
    assert_eq!(requests.creates, [expected]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_command_keeps_the_command_step_open_with_the_reason() {
    let mut site = FakeSite::one_machine();
    site.preview_rejection = |request| {
        custom_arguments(request)
            .contains(&"--bad".to_owned())
            .then(|| Status::invalid_argument("custom argument --bad is not allowed"))
    };
    let mut terminal = ScriptedTerminal::interactive([
        ScriptedAnswer::SelectDefault,
        next(&[("Advanced settings", "yes")]),
        next(&[]),
        next(&[("Custom arguments", "--bad")]),
        next(&[("Custom arguments", "")]),
        next(&[]),
    ]);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    let reopened = form(&terminal, 4);
    assert_eq!(reopened.title, "Command");
    assert_eq!(values(reopened), ["--bad"]);
    assert_eq!(
        reopened
            .notes
            .iter()
            .flat_map(Message::plain_lines)
            .collect::<Vec<_>>(),
        [
            "! Dotcore doesn't check these arguments. Use them at your own risk.",
            "✘ The command was rejected: custom argument --bad is not allowed"
        ]
    );
    assert_eq!(
        site.requests().creates,
        [create(
            gpu1(),
            Vec::new(),
            Vec::new(),
            "Qwen 3.8 27B",
            "qwen-3.8-27b"
        )]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_advanced_settings_off_returns_their_values_to_the_profile() {
    let site = FakeSite::one_machine();
    let mut terminal = ScriptedTerminal::interactive([
        ScriptedAnswer::SelectDefault,
        next(&[("Advanced settings", "yes")]),
        next(&[("Flash attention", "false")]),
        ScriptedAnswer::Form(
            vec![("Custom arguments".to_owned(), "--temp 0.7".to_owned())],
            FormAnswer::Back,
        ),
        back(),
        next(&[("Advanced settings", "no")]),
        next(&[]),
    ]);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert_eq!(
        titles(&terminal)[4..],
        [
            "form Performance & memory: Flash attention, Vision enabled",
            "form Context: Total context, Parallel requests, Context per request, Batch size, \
             Advanced settings",
            "form Review & deploy: Deployment name, Route name",
        ]
    );
    assert_eq!(
        site.requests().creates,
        [create(
            gpu1(),
            Vec::new(),
            Vec::new(),
            "Qwen 3.8 27B",
            "qwen-3.8-27b"
        )]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_engine_release_is_an_advanced_field_sent_only_when_it_differs_from_the_pick() {
    let site = site_with_releases();
    let mut terminal = ScriptedTerminal::interactive([
        ScriptedAnswer::SelectDefault,
        next(&[
            ("Advanced settings", "yes"),
            ("Engine release", "2026-11-13"),
        ]),
        next(&[]),
        next(&[]),
        next(&[]),
    ]);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    // The field starts on the server's pick and keeps its order, newest first.
    let context = form(&terminal, 1);
    let release = &context.fields[context.fields.len() - 1];
    assert_eq!(
        (
            release.label.as_str(),
            release.value.as_str(),
            release.accepts.as_str(),
            release.choices.as_slice(),
            release.hidden
        ),
        (
            "Engine release",
            "2026-10-02",
            "b7001 · 2026-10-01",
            ["2026-11-13".to_owned(), "2026-10-02".to_owned()].as_slice(),
            true
        )
    );
    let review = form(&terminal, 4);
    let facts = review
        .notes
        .iter()
        .flat_map(Message::plain_lines)
        .collect::<Vec<_>>();
    assert!(
        facts
            .iter()
            .any(|line| line.contains("Engine release") && line.contains("2026-11-13")),
        "{facts:?}"
    );
    let sent = &site.requests().creates;
    assert_eq!(sent.len(), 1);
    let Some(create_model_deployment_request::Source::Local(local)) = &sent[0].source else {
        panic!("not a local deployment");
    };
    assert_eq!(
        local
            .configuration
            .as_ref()
            .map(|configuration| configuration.engine_release_id.as_str()),
        Some("2026-11-13")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_without_a_set_parameter_drops_it_and_starts_from_its_own_values() {
    let mut site = site_with_releases();
    // The candidate declares no batch size and starts with 2 parallel requests.
    site.release_preview = |_, preview| {
        let snapshot = preview.resolved_snapshot.as_mut().expect("snapshot");
        snapshot
            .engine_parameter_schema
            .as_mut()
            .expect("schema")
            .parameters
            .retain(|definition| definition.parameter_id != "batch-size");
        let values = &mut snapshot
            .engine_parameter_values
            .as_mut()
            .expect("values")
            .values;
        values.retain(|value| value.parameter_id != "batch-size");
        for value in values.iter_mut() {
            if value.parameter_id == "parallel-requests" {
                value.value = Some(parameter_value::Value::UnsignedInteger(2));
            }
        }
    };
    let mut terminal = ScriptedTerminal::interactive([
        ScriptedAnswer::SelectDefault,
        next(&[
            ("Advanced settings", "yes"),
            ("Engine release", "2026-11-13"),
            ("Batch size", "1024"),
        ]),
        next(&[]),
        next(&[]),
        next(&[]),
    ]);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    let requests = site.requests();
    assert_eq!(
        requests.previews[..2]
            .iter()
            .map(|request| {
                request
                    .local
                    .as_ref()
                    .and_then(|local| local.configuration.as_ref())
                    .map(|configuration| configuration.engine_release_id.as_str())
            })
            .collect::<Vec<_>>(),
        [Some(""), Some("2026-11-13")]
    );
    assert!(
        terminal
            .lines()
            .contains(&"! Dropped batch-size: 2026-11-13 doesn't declare it".to_owned()),
        "{:?}",
        terminal.lines()
    );
    let Some(create_model_deployment_request::Source::Local(local)) = &requests.creates[0].source
    else {
        panic!("not a local deployment");
    };
    let configuration = local.configuration.as_ref().expect("configuration");
    assert_eq!(configuration.engine_release_id, "2026-11-13");
    assert_eq!(configuration.engine_parameter_values, None);
    // The fields after the change are the release's: no batch size, its own starting values.
    assert_eq!(
        titles(&terminal)[2],
        "form Performance & memory: Flash attention, Vision enabled"
    );
    let review = form(&terminal, 4);
    let facts = review
        .notes
        .iter()
        .flat_map(Message::plain_lines)
        .collect::<Vec<_>>();
    assert!(
        facts
            .iter()
            .any(|line| line.contains("Context") && line.contains("2 parallel")),
        "{facts:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_line_value_is_checked_against_the_named_release() {
    let mut site = site_with_releases();
    // Only the candidate declares a turbo parameter.
    site.release_preview = |release, preview| {
        if release != "2026-11-13" {
            return;
        }
        let snapshot = preview.resolved_snapshot.as_mut().expect("snapshot");
        snapshot
            .engine_parameter_schema
            .as_mut()
            .expect("schema")
            .parameters
            .push(ParameterDefinition {
                parameter_id: "turbo".to_owned(),
                display_name: "Turbo".to_owned(),
                visibility: ParameterVisibility::Basic.into(),
                parameter_type: Some(parameter_definition::ParameterType::UnsignedInteger(
                    UnsignedIntegerParameterSchema::default(),
                )),
                ..ParameterDefinition::default()
            });
    };
    let defaults = |release: Option<&str>| WizardDefaults {
        engine_release: release.map(str::to_owned),
        settings: vec![Setting::parse("turbo=4").expect("setting")],
        ..named("qwen")
    };

    let mut terminal = ScriptedTerminal::interactive(accepting_answers());
    run(&site, &mut terminal, defaults(Some("2026-11-13")))
        .await
        .expect("deployed");
    let sent = &site.requests().creates;
    let Some(create_model_deployment_request::Source::Local(local)) = &sent[0].source else {
        panic!("not a local deployment");
    };
    let configuration = local.configuration.as_ref().expect("configuration");
    assert_eq!(configuration.engine_release_id, "2026-11-13");
    assert_eq!(
        configuration.engine_parameter_values,
        Some(ParameterValues {
            values: vec![value("turbo", parameter_value::Value::UnsignedInteger(4))],
        })
    );

    // Without the release, or on one that doesn't declare it, the value is refused as `--yes` does.
    for release in [None, Some("2026-10-02")] {
        let mut terminal = ScriptedTerminal::interactive(accepting_answers());
        let error = run(&site, &mut terminal, defaults(release))
            .await
            .expect_err("unknown parameter");
        assert_eq!(
            error.to_string(),
            "unknown parameter \"turbo\"; the parameters are: context-per-request, \
             parallel-requests, total-context, batch-size, flash-attention",
            "{release:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_review_names_a_release_only_when_it_is_sent() {
    let named_release = |release: &str| WizardDefaults {
        engine_release: Some(release.to_owned()),
        ..named("qwen")
    };
    for (release, listed, sent) in [
        // The server's own pick is no override.
        ("2026-10-02", false, ""),
        ("2026-11-13", true, "2026-11-13"),
    ] {
        let site = site_with_releases();
        let mut terminal = ScriptedTerminal::interactive(accepting_answers());

        run(&site, &mut terminal, named_release(release))
            .await
            .expect("deployed");

        let review = form(&terminal, 2);
        let facts = review
            .notes
            .iter()
            .flat_map(Message::plain_lines)
            .filter(|line| line.contains("Engine release"))
            .collect::<Vec<_>>();
        assert_eq!(
            facts,
            if listed {
                vec![format!("  Engine release  {sent}")]
            } else {
                Vec::new()
            },
            "{release}"
        );
        let creates = site.requests().creates;
        let Some(create_model_deployment_request::Source::Local(local)) = &creates[0].source else {
            panic!("not a local deployment");
        };
        assert_eq!(
            local
                .configuration
                .as_ref()
                .map(|configuration| configuration.engine_release_id.as_str()),
            Some(sent)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_the_engine_release_on_the_pick_or_off_the_advanced_path_sends_none() {
    for answers in [
        vec![
            ScriptedAnswer::SelectDefault,
            next(&[("Advanced settings", "yes")]),
            next(&[]),
            next(&[]),
            next(&[]),
        ],
        // A release picked, then Advanced settings turned off again.
        vec![
            ScriptedAnswer::SelectDefault,
            next(&[
                ("Advanced settings", "yes"),
                ("Engine release", "2026-11-13"),
            ]),
            back(),
            next(&[("Advanced settings", "no")]),
            next(&[]),
        ],
    ] {
        let site = site_with_releases();
        let mut terminal = ScriptedTerminal::interactive(answers);

        run(&site, &mut terminal, named("qwen"))
            .await
            .expect("deployed");

        let sent = &site.requests().creates;
        let Some(create_model_deployment_request::Source::Local(local)) = &sent[0].source else {
            panic!("not a local deployment");
        };
        assert_eq!(
            local
                .configuration
                .as_ref()
                .map(|configuration| configuration.engine_release_id.as_str()),
            Some("")
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_single_release_offers_no_field_and_a_named_one_is_not_asked() {
    let mut single = site_with_releases();
    single.estimate.hardware_class_estimates[0]
        .engine_release_choices
        .truncate(1);
    let mut terminal = ScriptedTerminal::interactive(accepting_answers());
    run(&single, &mut terminal, named("qwen"))
        .await
        .expect("deployed");
    assert!(
        !titles(&terminal)[1].contains("Engine release"),
        "{:?}",
        titles(&terminal)
    );

    let site = site_with_releases();
    let mut terminal = ScriptedTerminal::interactive(accepting_answers());
    run(
        &site,
        &mut terminal,
        WizardDefaults {
            engine_release: Some("2026-11-13".to_owned()),
            ..named("qwen")
        },
    )
    .await
    .expect("deployed");
    assert!(
        !titles(&terminal)[1].contains("Engine release"),
        "{:?}",
        titles(&terminal)
    );
    let sent = &site.requests().creates;
    let Some(create_model_deployment_request::Source::Local(local)) = &sent[0].source else {
        panic!("not a local deployment");
    };
    assert_eq!(
        local
            .configuration
            .as_ref()
            .map(|configuration| configuration.engine_release_id.as_str()),
        Some("2026-11-13")
    );
}

#[test]
fn routes_follow_a_slug_of_the_name() {
    assert_eq!(route_name("Qwen 3.8 27B"), "qwen-3.8-27b");
    assert_eq!(route_name("  Chat -- Model.. "), "chat-model");
    assert_eq!(route_name("3B coder"), "model-3b-coder");
    assert_eq!(route_name("!!!"), "");
    assert_eq!(route_name(&"a".repeat(70)), "a".repeat(63));
}

/// The answers of the basic path on the two-machine site: try the model that runs nowhere, then
/// take the preselected Qwen and the first machine, try the profile that can't run then take
/// balanced, turn vision on, mistype then lower the parallel requests and raise the batch size,
/// keep the name and route, and deploy.
fn basic_answers() -> Vec<ScriptedAnswer> {
    vec![
        ScriptedAnswer::Select(0),
        ScriptedAnswer::SelectDefault,
        ScriptedAnswer::SelectDefault,
        ScriptedAnswer::Select(1),
        ScriptedAnswer::SelectDefault,
        next(&[("Vision enabled", "true")]),
        next(&[("Parallel requests", "many")]),
        next(&[("Parallel requests", "2"), ("Batch size", "1024")]),
        next(&[]),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_following_total_above_the_largest_fit_is_capped_there_and_deployed_so() {
    let mut site = FakeSite::one_machine();
    site.answer = context_rule;
    let mut terminal = ScriptedTerminal::interactive(accepting_answers());

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert_eq!(
        fields(form(&terminal, 1))[0],
        "Total context = [98304] (follows the other two · overcommitted · up to 98304 · the \
         largest that fits) What total context does."
    );
    assert_eq!(
        terminal.footers()[0].last().map(String::as_str),
        Some("! Overcommitted: once the total context is full, active requests fail")
    );
    let requests = site.requests();
    assert_eq!(
        requests.estimates.iter().map(total).collect::<Vec<_>>(),
        [None, Some(98_304)],
        "the derived total, then the values with the total capped"
    );
    assert_eq!(created_total(&requests.creates), Some(98_304));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_total_follows_below_the_cap_unlinks_when_set_and_follows_again_when_cleared() {
    let mut site = FakeSite::one_machine();
    site.answer = context_rule;
    let mut terminal = ScriptedTerminal::interactive([
        ScriptedAnswer::SelectDefault,
        next(&[
            ("Parallel requests", "2"),
            ("Total context", "50000"),
            ("Total context", ""),
        ]),
        next(&[]),
    ]);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    let footers = terminal.footers();
    assert_eq!(
        footers[footers.len() - 2].last().map(String::as_str),
        Some("! Overcommitted: once the total context is full, active requests fail"),
        "a set total below the derived one is overcommitted"
    );
    assert_eq!(
        footers[footers.len() - 1].last().map(String::as_str),
        Some("✔ Memory: fits now"),
        "cleared, it follows the derived total again"
    );
    let requests = site.requests();
    assert_eq!(
        requests.estimates.iter().map(total).collect::<Vec<_>>(),
        [None, Some(98_304), None, Some(50_000)],
        "the cleared total reuses the estimate it followed"
    );
    assert_eq!(created_total(&requests.creates), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_context_per_request_above_a_set_total_is_lowered_to_it() {
    let mut site = FakeSite::one_machine();
    site.answer = context_rule;
    let mut terminal = ScriptedTerminal::interactive([
        ScriptedAnswer::SelectDefault,
        next(&[("Total context", "40000"), ("Context per request", "65536")]),
        back(),
        next(&[]),
        next(&[]),
    ]);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    let form_fields = fields(form(&terminal, 3));
    assert!(
        form_fields[0].starts_with("Total context = 40000["),
        "the total stays the operator's: {}",
        form_fields[0]
    );
    assert!(
        form_fields[2].starts_with("Context per request = 40000[")
            && form_fields[2].contains("lowered to the total context"),
        "the context per request is lowered to the total: {}",
        form_fields[2]
    );
    let requests = site.requests();
    assert_eq!(created_total(&requests.creates), Some(40_000));
    assert_eq!(created_per_request(&requests.creates), Some(40_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_rejection_keeps_the_step_open_on_the_field_it_names() {
    let mut site = FakeSite::one_machine();
    site.answer = context_rule;
    let mut terminal = ScriptedTerminal::interactive([
        ScriptedAnswer::SelectDefault,
        next(&[("Context per request", "300000")]),
        next(&[("Context per request", "")]),
        next(&[]),
    ]);

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert!(
        terminal.lines().contains(
            &"✘ Context per request of 300000 tokens is above the model's maximum context of \
              262144 tokens; lower it"
                .to_owned()
        ),
        "{:#?}",
        terminal.lines()
    );
    assert_eq!(
        titles(&terminal)[1..],
        [
            "form Context: Total context, Parallel requests, Context per request, Batch size, Advanced settings",
            "form Context: Total context, Parallel requests, Context per request, Batch size, Advanced settings",
            "form Review & deploy: Deployment name, Route name",
        ],
        "the step stays open until the value is fixed"
    );
    assert_eq!(site.requests().creates.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_terminal_clears_a_set_total_with_a_dash() {
    let mut site = FakeSite::one_machine();
    site.answer = context_rule;
    let mut terminal = ScriptedTerminal::interactive([
        ScriptedAnswer::SelectDefault,
        ScriptedAnswer::Input("50000".to_owned()),
        ScriptedAnswer::Input("2".to_owned()),
        ScriptedAnswer::Input(String::new()),
        ScriptedAnswer::Input(String::new()),
        ScriptedAnswer::SelectDefault,
        ScriptedAnswer::Input(String::new()),
        ScriptedAnswer::Input(String::new()),
        ScriptedAnswer::Select(1),
        ScriptedAnswer::Input("-".to_owned()),
        ScriptedAnswer::Input(String::new()),
        ScriptedAnswer::Input(String::new()),
        ScriptedAnswer::Input(String::new()),
        ScriptedAnswer::SelectDefault,
        ScriptedAnswer::Input(String::new()),
        ScriptedAnswer::Input(String::new()),
        ScriptedAnswer::SelectDefault,
    ])
    .without_live_footer();

    run(&site, &mut terminal, named("qwen"))
        .await
        .expect("deployed");

    assert_eq!(
        titles(&terminal)[9],
        "input Total context (overcommitted · up to 98304 · the largest that fits · empty \
         follows, - clears) [50000]"
    );
    assert_eq!(created_total(&site.requests().creates), None);
}

/// The answers that keep every default on the one-machine site, then deploy.
/// The single-machine site whose estimate offers, newest first, a not-sized candidate and the
/// sized default release, which the server picks.
fn site_with_releases() -> FakeSite {
    let mut site = FakeSite::one_machine();
    let class = &mut site.estimate.hardware_class_estimates[0];
    class.resolved_engine_release_id = "2026-10-02".to_owned();
    class.engine_release_choices = vec![
        EngineReleaseChoice {
            engine_release_id: "2026-11-13".to_owned(),
            engine_version: "b7120".to_owned(),
            released_on: "2026-11-12".to_owned(),
            sizing_status: None,
        },
        EngineReleaseChoice {
            engine_release_id: "2026-10-02".to_owned(),
            engine_version: "b7001".to_owned(),
            released_on: "2026-10-01".to_owned(),
            sizing_status: Some(SizingStatus {
                level: SizingLevel::Fitted.into(),
            }),
        },
    ];
    site
}

fn accepting_answers() -> Vec<ScriptedAnswer> {
    vec![ScriptedAnswer::SelectDefault, next(&[]), next(&[])]
}

/// Types `edits` into a form by label, then finishes the step.
fn next(edits: &[(&str, &str)]) -> ScriptedAnswer {
    ScriptedAnswer::Form(
        edits
            .iter()
            .map(|(label, value)| ((*label).to_owned(), (*value).to_owned()))
            .collect(),
        FormAnswer::Next,
    )
}

/// Goes back from a form without editing it.
fn back() -> ScriptedAnswer {
    ScriptedAnswer::Form(Vec::new(), FormAnswer::Back)
}

fn named(model: &str) -> WizardDefaults {
    WizardDefaults {
        model: Some(model.to_owned()),
        ..WizardDefaults::default()
    }
}

/// The footer of the fake estimate on gpu1.
fn footer() -> Vec<String> {
    lines(&[
        "gpu1 CUDA",
        "  GPU 0  ██████▓▓▓▓▓▓▓▓▓▓░░░░░░│░░  16.0 GiB of 24.0 GiB · fits",
        "✔ Memory: fits now",
    ])
}

/// The memory block of the fake estimate, after its verdict.
fn memory() -> Vec<String> {
    lines(&[
        "✔ Memory: fits now",
        "  GPU 0  ██████▓▓▓▓▓▓▓▓▓▓░░░░░░│░░  16.0 GiB of 24.0 GiB · fits",
        "  █ in use  ▓ this deployment  │ fit line",
        "  Derived total-context  131072",
    ])
}

fn lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_owned()).collect()
}

/// The form prompt at `index` among all prompts, as it opened.
fn form(terminal: &ScriptedTerminal, index: usize) -> &FormPrompt {
    let ScriptedPrompt::Form(prompt) = &terminal.prompts()[index] else {
        panic!("prompt {index} is not a form");
    };
    prompt
}

/// Each field of a form: its label, value, the value it takes while empty, what it accepts, its
/// summary and its hint.
fn fields(form: &FormPrompt) -> Vec<String> {
    form.fields
        .iter()
        .map(|field| {
            let mut text = format!(
                "{} = {}[{}] ({}) {}",
                field.label,
                field.value,
                field.placeholder.as_deref().unwrap_or_default(),
                field.accepts,
                field.summary
            );
            if let Some(hint) = &field.hint {
                text.push_str(&format!(" ⇥ {}", hint.text));
            }
            text
        })
        .collect()
}

/// The values typed in a form's fields as it opened.
fn values(form: &FormPrompt) -> Vec<&str> {
    form.fields
        .iter()
        .map(|field| field.value.as_str())
        .collect()
}

/// The items of the select prompt at `index` among all prompts, with their description or why
/// they are unavailable.
fn items(terminal: &ScriptedTerminal, index: usize) -> Vec<String> {
    let ScriptedPrompt::Select(prompt) = &terminal.prompts()[index] else {
        panic!("prompt {index} is not a select prompt");
    };
    prompt
        .items()
        .iter()
        .map(|item| {
            let mut text = item.label().to_owned();
            if let Some(description) = item.description() {
                text.push_str(&format!(": {description}"));
            }
            if let Some(reason) = item.unavailable_reason() {
                text.push_str(&format!(" (unavailable: {reason})"));
            }
            text
        })
        .collect()
}

/// Every prompt's kind and title, with an input's default and a form's field labels.
fn titles(terminal: &ScriptedTerminal) -> Vec<String> {
    terminal
        .prompts()
        .iter()
        .map(|prompt| match prompt {
            ScriptedPrompt::Select(prompt) => format!("select {}", prompt.title()),
            ScriptedPrompt::MultiSelect(prompt) => format!("check {}", prompt.title()),
            ScriptedPrompt::Confirm(prompt) => format!("confirm {}", prompt.title()),
            ScriptedPrompt::Input(prompt) => format!(
                "input {}{}",
                prompt.title(),
                prompt
                    .default()
                    .map(|default| format!(" [{default}]"))
                    .unwrap_or_default()
            ),
            ScriptedPrompt::Secret(prompt) => format!("secret {}", prompt.title()),
            ScriptedPrompt::Countdown(prompt) => format!("countdown {}", prompt.title()),
            ScriptedPrompt::Form(prompt) => format!(
                "form {}: {}",
                prompt.title,
                prompt
                    .fields
                    .iter()
                    .map(|field| field.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        })
        .collect()
}

fn vision(enabled: bool) -> ModelOptionValues {
    ModelOptionValues {
        option_id: "vision".to_owned(),
        values: vec![ModelOptionParameterValue {
            parameter_id: "enabled".to_owned(),
            value: Some(model_option_parameter_value::Value::Boolean(enabled)),
        }],
    }
}

fn create(
    placement: dotcore_proto::dotcore::deployment::v1::ExactPlacement,
    values: Vec<dotcore_proto::dotcore::catalog::v1::ParameterValue>,
    options: Vec<ModelOptionValues>,
    name: &str,
    route: &str,
) -> CreateModelDeploymentRequest {
    CreateModelDeploymentRequest {
        source: Some(create_model_deployment_request::Source::Local(
            CreateLocalModelDeploymentRequest {
                model_id: "qwen3-8-27b".to_owned(),
                profile_id: "balanced".to_owned(),
                placement: Some(placement),
                configuration: Some(LocalModelDeploymentConfiguration {
                    engine_parameter_values: (!values.is_empty())
                        .then_some(ParameterValues { values }),
                    option_overrides: options,
                    ..LocalModelDeploymentConfiguration::default()
                }),
            },
        )),
        exposure: Some(ModelDeploymentExposure {
            kind: Some(model_deployment_exposure::Kind::Direct(
                DirectRouteExposure {
                    route_name: route.to_owned(),
                    ..Default::default()
                },
            )),
        }),
        model_deployment_name: Some(name.to_owned()),
    }
}

/// Sizes context as the server would for the tests of its answers: the derived total is context
/// per request times parallel requests, at most 98304 fits, a set total below the derived one is
/// overcommitted, and a launch rejects one request above the total or above 262144.
fn context_rule(
    request: &EstimateLocalModelResourcesRequest,
    estimate: &mut EstimateLocalModelResourcesResponse,
) {
    let parallel = engine_value(request, "parallel-requests").unwrap_or(4);
    let per_request = engine_value(request, "context-per-request").unwrap_or(32_768);
    let derived = parallel * per_request;
    estimate.derived_total_context_tokens = Some(derived);
    estimate.total_context_bound = Some(ContextBound {
        tokens: 98_304,
        reason: ContextBoundReason::LargestFit.into(),
    });
    let rejection = |reason: LaunchRejectionReason, limit| LaunchRejection {
        parameter_id: "context-per-request".to_owned(),
        reason: reason.into(),
        value: per_request,
        limit,
    };
    let total = engine_value(request, "total-context");
    estimate.hardware_class_estimates[0].launch_rejection = if per_request > 262_144 {
        Some(rejection(LaunchRejectionReason::AboveModelMaximum, 262_144))
    } else {
        total
            .filter(|total| per_request > *total)
            .map(|total| rejection(LaunchRejectionReason::AboveTotalContext, total))
    };
    if total.is_some_and(|total| total < derived) {
        estimate.overcommit = Some(ContextOvercommit {
            consequence: ContextOvercommitConsequence::ActiveRequestsFail.into(),
        });
    }
}

/// The total context an estimate request sets, if any.
fn custom_arguments(request: &PreviewLocalModelDeploymentRequest) -> Vec<String> {
    request
        .local
        .as_ref()
        .and_then(|local| local.configuration.as_ref())
        .map(|configuration| configuration.custom_argument_tokens.clone())
        .unwrap_or_default()
}

fn total(request: &EstimateLocalModelResourcesRequest) -> Option<u64> {
    engine_value(request, "total-context")
}

fn engine_value(request: &EstimateLocalModelResourcesRequest, id: &str) -> Option<u64> {
    unsigned(request.configuration.as_ref()?, id)
}

/// The context per request the one created deployment sets, if any.
fn created_per_request(creates: &[CreateModelDeploymentRequest]) -> Option<u64> {
    created_value(creates, "context-per-request")
}

/// The total context the one created deployment sets, if any.
fn created_total(creates: &[CreateModelDeploymentRequest]) -> Option<u64> {
    created_value(creates, "total-context")
}

/// One engine parameter the one created deployment sets, if any.
fn created_value(creates: &[CreateModelDeploymentRequest], id: &str) -> Option<u64> {
    let [create] = creates else {
        panic!("one deployment created, not {}", creates.len());
    };
    let Some(create_model_deployment_request::Source::Local(local)) = &create.source else {
        panic!("a local deployment");
    };
    unsigned(local.configuration.as_ref()?, id)
}

fn unsigned(configuration: &LocalModelDeploymentConfiguration, id: &str) -> Option<u64> {
    configuration
        .engine_parameter_values
        .as_ref()?
        .values
        .iter()
        .find(|value| value.parameter_id == id)
        .and_then(|value| match value.value.as_ref()? {
            parameter_value::Value::UnsignedInteger(value) => Some(*value),
            _ => None,
        })
}
