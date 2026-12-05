//! Process-level contracts for `dotc scheduler`, run against the in-process fake manager.

use std::process::{Command, Output, Stdio};

use dotcore_proto::{
    dotcore::{
        model::v1::{ModelDeployment, ModelDeploymentDesiredState, ModelDeploymentStatus},
        scheduling::v1::{
            CreateSchedulingRuleRequest, IdleRule, ReplaceSchedulingRuleRequest,
            SchedulingRuleView, SwapGroupBackgroundWake, SwapGroupRule,
            create_scheduling_rule_request, replace_scheduling_rule_request,
        },
    },
    google::protobuf::{Duration, Timestamp},
};
use serde_json::json;
use tonic::Status;

mod support;

use support::{
    command::{dotc_at, isolated_dotc},
    fake_manager::{
        Call, FakeManager, FakeState, Rpc, Scripted, idle_rule_view, local_model_deployment,
        swap_group_view,
    },
    pty::{Session, Step, run_in_pty},
};

const STALE_GENERATION: &str =
    "scheduling rule \"rule-1\" is at generation 4, not 3; read it again and retry";

#[test]
fn list_prints_a_table_with_targets_by_name() {
    let manager = FakeManager::start(seeded());

    let output = run(&manager, &["list"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "  NAME         ID      KIND  IDLE TIME  WAKE  BACKGROUND  MODELS\n  Night saver  rule-1  Idle  1h30m      yes   -           Gemma, Qwen\n  Wake only    rule-2  Idle  never      yes   -           Llama\n"
    );
    assert_eq!(
        manager.calls(),
        vec![
            call(Rpc::ListSchedulingRules, None),
            call(Rpc::ListModelDeployments, None)
        ]
    );
}

#[test]
fn list_of_a_site_without_rules_says_there_are_none() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let output = run(&manager, &["list"]);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "No scheduling rules\n");
    assert_eq!(text(&output.stderr), "");
}

#[test]
fn show_prints_the_rule_and_the_live_status_of_each_target() {
    let manager = FakeManager::start(seeded());

    let output = run(&manager, &["show", "Night saver"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "Scheduling rule Night saver\n  name             Night saver\n  id               rule-1\n  kind             Idle\n  generation       3\n  idle time        1h30m\n  wake on request  yes\n  MODEL  STATE   WAITING  PAUSES AT\n  Gemma  Awake   0        2026-01-02T03:04:05Z\n  Qwen   Waking  2        -\n"
    );
}

#[test]
fn show_by_id_reports_a_sleeping_target() {
    let manager = FakeManager::start(seeded());

    let output = run(&manager, &["show", "rule-2"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "Scheduling rule Wake only\n  name             Wake only\n  id               rule-2\n  kind             Idle\n  generation       1\n  idle time        never\n  wake on request  yes\n  MODEL  STATE     WAITING  PAUSES AT\n  Llama  Sleeping  0        -\n"
    );
}

#[test]
fn a_unique_word_or_prefix_of_a_rule_name_names_the_rule() {
    let manager = FakeManager::start(seeded());

    let by_word = run(&manager, &["show", "night"]);
    let by_prefix = run(&manager, &["show", "wak"]);

    for (output, heading) in [
        (&by_word, "Scheduling rule Night saver\n"),
        (&by_prefix, "Scheduling rule Wake only\n"),
    ] {
        assert_eq!(text(&output.stderr), "");
        assert_eq!(output.status.code(), Some(0));
        assert!(text(&output.stdout).starts_with(heading));
    }
}

#[test]
fn an_unknown_or_ambiguous_rule_fails_with_a_hint_to_list_the_rules() {
    let mut state = seeded();
    state.scheduling.rules.push(idle_rule_view(
        "rule-3",
        "Wake only",
        1,
        &["model-1"],
        wake_only(),
    ));
    let manager = FakeManager::start(state);

    let unknown = run(&manager, &["show", "nothing"]);
    let ambiguous = run(&manager, &["delete", "Wake only", "--yes"]);

    assert_eq!(unknown.status.code(), Some(1));
    assert_eq!(text(&unknown.stdout), "");
    assert_eq!(
        text(&unknown.stderr),
        "no scheduling rule matches \"nothing\"; known scheduling rules: rule-1 (Night saver), rule-2 (Wake only), rule-3 (Wake only)\n"
    );
    assert_eq!(ambiguous.status.code(), Some(1));
    assert_eq!(
        text(&ambiguous.stderr),
        "2 scheduling rules match \"Wake only\": rule-2 (Wake only), rule-3 (Wake only); pass one of the ids instead\n"
    );
    assert!(manager.state().scheduling.deleted.is_empty());
}

#[test]
fn create_resolves_target_names_and_sends_the_idle_settings() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let output = run(
        &manager,
        &[
            "create",
            "Night saver",
            "--model",
            "Gemma",
            "--model",
            "model-2",
            "--model",
            "Gemma",
            "--idle-after",
            "1h30m",
            "--wake-on-request",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "✔ Created rule Night saver\n");
    let state = manager.state();
    assert_eq!(state.scheduling.created.len(), 1);
    let created = &state.scheduling.created[0];
    assert_eq!(created.display_name, "Night saver");
    assert_eq!(created.model_deployment_ids, ["model-1", "model-2"]);
    assert_eq!(
        created.kind,
        Some(
            dotcore_proto::dotcore::scheduling::v1::create_scheduling_rule_request::Kind::Idle(
                idle(5400, true)
            )
        )
    );
    assert_eq!(state.scheduling.rules.len(), 1);
}

#[test]
fn create_without_an_idle_time_only_wakes() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let output = run(
        &manager,
        &[
            "create",
            "Wake only",
            "--model",
            "Llama",
            "--wake-on-request",
        ],
    );

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "✔ Created rule Wake only\n");
    assert_eq!(
        manager.state().scheduling.created[0].kind,
        Some(
            dotcore_proto::dotcore::scheduling::v1::create_scheduling_rule_request::Kind::Idle(
                wake_only()
            )
        )
    );
}

#[test]
fn create_for_an_unknown_deployment_fails_before_asking_the_manager_to_create() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let output = run(
        &manager,
        &[
            "create",
            "Night saver",
            "--model",
            "nothing",
            "--idle-after",
            "30m",
        ],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "no model deployment matches \"nothing\"; see `dotc model list`\n"
    );
    assert_eq!(manager.calls(), vec![call(Rpc::ListModelDeployments, None)]);
    assert!(manager.state().scheduling.rules.is_empty());
}

#[test]
fn create_refused_by_the_manager_shows_its_message_and_changes_nothing() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));
    manager.state().scripted.insert(
        Rpc::CreateSchedulingRule,
        Scripted::Fail(Status::invalid_argument(
            "model deployment \"model-1\" does not exist; target an existing local model deployment",
        )),
    );

    let output = run(
        &manager,
        &[
            "create",
            "Night saver",
            "--model",
            "Gemma",
            "--idle-after",
            "30m",
        ],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "cannot create rule Night saver: the manager returned InvalidArgument: model deployment \"model-1\" does not exist; target an existing local model deployment; see `dotc scheduler list`\n"
    );
    assert!(manager.state().scheduling.rules.is_empty());
}

#[test]
fn create_needs_a_target_and_a_valid_idle_time() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let no_target = run(&manager, &["create", "Night saver", "--idle-after", "30m"]);
    let bad_time = run(
        &manager,
        &[
            "create",
            "Night saver",
            "--model",
            "Gemma",
            "--idle-after",
            "soon",
        ],
    );
    let zero_time = run(
        &manager,
        &[
            "create",
            "Night saver",
            "--model",
            "Gemma",
            "--idle-after",
            "0m",
        ],
    );

    for output in [&no_target, &bad_time, &zero_time] {
        assert_eq!(output.status.code(), Some(2), "{}", text(&output.stderr));
    }
    assert!(
        text(&bad_time.stderr).contains("\"soon\" is not an idle time such as 90s, 30m or 1h30m")
    );
    assert!(text(&zero_time.stderr).contains("it must be above zero"));
    assert_eq!(manager.calls(), Vec::new());
}

#[test]
fn edit_changes_only_the_given_settings_at_the_generation_it_read() {
    let manager = FakeManager::start(seeded());

    let output = run(
        &manager,
        &[
            "edit",
            "Night saver",
            "--idle-after",
            "45m",
            "--name",
            "Day saver",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "✔ Updated rule Day saver\n");
    assert_eq!(
        manager.state().scheduling.replaced,
        vec![ReplaceSchedulingRuleRequest {
            scheduling_rule_id: "rule-1".to_owned(),
            expected_generation: 3,
            display_name: "Day saver".to_owned(),
            model_deployment_ids: vec!["model-1".to_owned(), "model-2".to_owned()],
            kind: Some(replace_scheduling_rule_request::Kind::Idle(idle(
                2700, true
            ))),
        }]
    );
}

#[test]
fn edit_replaces_the_targets_and_can_stop_pausing_and_waking() {
    let manager = FakeManager::start(seeded());

    let retarget = run(&manager, &["edit", "rule-1", "--model", "Llama"]);
    let stop = run(
        &manager,
        &["edit", "rule-1", "--never-pause", "--no-wake-on-request"],
    );

    assert_eq!(
        retarget.status.code(),
        Some(0),
        "{}",
        text(&retarget.stderr)
    );
    assert_eq!(stop.status.code(), Some(0), "{}", text(&stop.stderr));
    let replaced = manager.state().scheduling.replaced.clone();
    assert_eq!(replaced[0].model_deployment_ids, ["model-3"]);
    assert_eq!(
        replaced[0].kind,
        Some(replace_scheduling_rule_request::Kind::Idle(idle(
            5400, true
        )))
    );
    assert_eq!(replaced[1].expected_generation, 4);
    assert_eq!(
        replaced[1].kind,
        Some(replace_scheduling_rule_request::Kind::Idle(IdleRule {
            pause_after_idle: None,
            wake_on_request: false,
        }))
    );
    assert_eq!(text(&stop.stdout), "✔ Updated rule Night saver\n");
    assert_eq!(rule_generation(&manager.state().scheduling.rules[0]), 5);
}

#[test]
fn edit_of_a_rule_changed_meanwhile_fails_with_the_generation_conflict() {
    let manager = FakeManager::start(seeded());
    manager.state().scripted.insert(
        Rpc::ReplaceSchedulingRule,
        Scripted::Fail(Status::failed_precondition(STALE_GENERATION)),
    );

    let output = run(&manager, &["edit", "Night saver", "--idle-after", "10m"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        format!(
            "cannot change rule Night saver: the manager returned FailedPrecondition: {STALE_GENERATION}; see `dotc scheduler list`\n"
        )
    );
    let state = manager.state();
    assert_eq!(state.scheduling.replaced[0].expected_generation, 3);
    assert_eq!(rule_generation(&state.scheduling.rules[0]), 3);
}

#[test]
fn edit_for_an_unknown_deployment_fails_before_asking_the_manager_to_replace() {
    let manager = FakeManager::start(seeded());

    let output = run(&manager, &["edit", "Night saver", "--model", "nothing"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        text(&output.stderr),
        "no model deployment matches \"nothing\"; see `dotc model list`\n"
    );
    assert!(manager.state().scheduling.replaced.is_empty());
    assert_eq!(rule_generation(&manager.state().scheduling.rules[0]), 3);
}

#[test]
fn edit_without_a_change_or_with_conflicting_changes_is_a_usage_error() {
    let manager = FakeManager::start(seeded());

    let nothing = run(&manager, &["edit", "Night saver"]);
    let pause_conflict = run(
        &manager,
        &["edit", "Night saver", "--never-pause", "--idle-after", "5m"],
    );
    let wake_conflict = run(
        &manager,
        &[
            "edit",
            "Night saver",
            "--wake-on-request",
            "--no-wake-on-request",
        ],
    );

    for output in [&nothing, &pause_conflict, &wake_conflict] {
        assert_eq!(output.status.code(), Some(2), "{}", text(&output.stderr));
    }
    assert_eq!(manager.calls(), Vec::new());
}

#[test]
fn delete_with_yes_removes_the_rule_at_the_generation_it_read() {
    let manager = FakeManager::start(seeded());

    let output = run(&manager, &["delete", "Night saver", "--yes"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "✔ Deleted rule Night saver\n");
    let state = manager.state();
    assert_eq!(state.scheduling.deleted.len(), 1);
    assert_eq!(state.scheduling.deleted[0].scheduling_rule_id, "rule-1");
    assert_eq!(state.scheduling.deleted[0].expected_generation, 3);
    assert_eq!(state.scheduling.rules.len(), 1);
}

#[test]
fn delete_without_a_terminal_or_yes_fails_before_asking_the_manager() {
    let manager = FakeManager::start(seeded());

    let output = run(&manager, &["delete", "Night saver"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        text(&output.stderr),
        "deleting a scheduling rule needs a terminal; run in a terminal or pass --yes to delete it without confirmation\n"
    );
    assert_eq!(manager.calls(), Vec::new());
    assert_eq!(manager.state().scheduling.rules.len(), 2);
}

#[test]
fn delete_of_a_rule_changed_meanwhile_fails_with_the_generation_conflict() {
    let manager = FakeManager::start(seeded());
    manager.state().scripted.insert(
        Rpc::DeleteSchedulingRule,
        Scripted::Fail(Status::failed_precondition(STALE_GENERATION)),
    );

    let output = run(&manager, &["delete", "rule-1", "--yes"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        text(&output.stderr),
        format!(
            "cannot delete rule Night saver: the manager returned FailedPrecondition: {STALE_GENERATION}; see `dotc scheduler list`\n"
        )
    );
    assert_eq!(manager.state().scheduling.rules.len(), 2);
}

#[test]
fn yaml_list_prints_the_manager_rules_with_the_target_names() {
    let manager = FakeManager::start(seeded());

    let output = run(&manager, &["list", "--yaml"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        support::yaml_documents(&text(&output.stdout)),
        [json!({
            "rules": [night_saver_document(), wake_only_document()],
        })]
    );
}

#[test]
fn yaml_list_of_a_site_without_rules_is_an_empty_document() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let output = run(&manager, &["--yaml", "list"]);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(support::yaml_documents(&text(&output.stdout)), [json!({})]);
}

#[test]
fn yaml_show_prints_the_rule_view_with_the_target_names() {
    let manager = FakeManager::start(seeded());

    let output = run(&manager, &["show", "Night saver", "--yaml"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        support::yaml_documents(&text(&output.stdout)),
        [night_saver_document()]
    );
}

#[test]
fn yaml_create_and_edit_print_the_rule_the_manager_accepted() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let created = run(
        &manager,
        &[
            "create",
            "Wake only",
            "--model",
            "Llama",
            "--wake-on-request",
            "--yaml",
        ],
    );
    let edited = run(
        &manager,
        &["edit", "rule-1", "--idle-after", "10m", "--yaml"],
    );

    assert_eq!(text(&created.stderr), "");
    assert_eq!(created.status.code(), Some(0));
    assert_eq!(
        support::yaml_documents(&text(&created.stdout)),
        [json!({
            "rule": {
                "schedulingRuleId": "rule-1",
                "displayName": "Wake only",
                "modelDeploymentIds": ["model-3"],
                "idle": { "wakeOnRequest": true },
                "generation": "1",
            },
            "members": [{ "modelDeploymentId": "model-3" }],
            "modelDeploymentDisplayNames": { "model-3": "Llama" },
        })]
    );
    assert_eq!(text(&edited.stderr), "");
    assert_eq!(edited.status.code(), Some(0));
    assert_eq!(
        support::yaml_documents(&text(&edited.stdout)),
        [json!({
            "rule": {
                "schedulingRuleId": "rule-1",
                "displayName": "Wake only",
                "modelDeploymentIds": ["model-3"],
                "idle": { "pauseAfterIdle": { "seconds": "600" }, "wakeOnRequest": true },
                "generation": "2",
            },
            "members": [{ "modelDeploymentId": "model-3" }],
            "modelDeploymentDisplayNames": { "model-3": "Llama" },
        })]
    );
}

#[test]
fn yaml_delete_prints_the_deleted_rule_and_needs_yes() {
    let manager = FakeManager::start(seeded());

    let refused = run(&manager, &["delete", "Night saver", "--yaml"]);
    let deleted = run(&manager, &["delete", "Night saver", "--yes", "--yaml"]);

    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(text(&refused.stdout), "");
    assert_eq!(
        text(&refused.stderr),
        "deleting a scheduling rule needs confirmation, which --yaml never asks for; pass --yes to delete it\n"
    );
    assert_eq!(text(&deleted.stderr), "");
    assert_eq!(deleted.status.code(), Some(0));
    assert_eq!(
        support::yaml_documents(&text(&deleted.stdout)),
        [night_saver_document()]
    );
    assert_eq!(manager.state().scheduling.rules.len(), 1);
}

#[test]
fn a_yaml_failure_prints_nothing_on_stdout_and_the_plain_failure_on_stderr() {
    let manager = FakeManager::start(seeded());

    let output = run(&manager, &["show", "nothing", "--yaml"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "no scheduling rule matches \"nothing\"; known scheduling rules: rule-1 (Night saver), rule-2 (Wake only)\n"
    );
}

#[test]
fn create_swap_group_sends_the_default_background_wake() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let output = run(
        &manager,
        &[
            "create",
            "Shared GPU",
            "--kind",
            "swap-group",
            "--model",
            "Gemma",
            "--model",
            "Qwen",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "✔ Created rule Shared GPU\n");
    assert_eq!(
        manager.state().scheduling.created,
        vec![CreateSchedulingRuleRequest {
            display_name: "Shared GPU".to_owned(),
            model_deployment_ids: vec!["model-1".to_owned(), "model-2".to_owned()],
            kind: Some(create_scheduling_rule_request::Kind::SwapGroup(swap_group(
                SwapGroupBackgroundWake::Unspecified
            ))),
        }]
    );
}

#[test]
fn create_swap_group_with_a_swapping_background_wake() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let output = run(
        &manager,
        &[
            "create",
            "Shared GPU",
            "--kind",
            "swap-group",
            "--model",
            "Gemma",
            "--background-wake",
            "swap",
        ],
    );

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        manager.state().scheduling.created[0].kind,
        Some(create_scheduling_rule_request::Kind::SwapGroup(swap_group(
            SwapGroupBackgroundWake::Swap
        )))
    );
}

#[test]
fn create_with_settings_of_the_other_kind_is_a_usage_error() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let idle_with_wake = run(
        &manager,
        &[
            "create",
            "A",
            "--model",
            "Gemma",
            "--background-wake",
            "swap",
        ],
    );
    let group_with_idle = run(
        &manager,
        &[
            "create",
            "A",
            "--kind",
            "swap-group",
            "--model",
            "Gemma",
            "--idle-after",
            "5m",
        ],
    );

    assert_eq!(idle_with_wake.status.code(), Some(2));
    assert_eq!(
        text(&idle_with_wake.stderr).lines().next(),
        Some("error: --background-wake only applies to --kind swap-group")
    );
    assert_eq!(group_with_idle.status.code(), Some(2));
    assert_eq!(
        text(&group_with_idle.stderr).lines().next(),
        Some("error: --idle-after and --wake-on-request only apply to --kind idle")
    );
    assert_eq!(manager.calls(), Vec::new());
}

#[test]
fn create_for_a_deployment_another_rule_targets_shows_the_manager_refusal() {
    let manager = FakeManager::start(swap_seeded());
    let refusal = "model deployment \"model-1\" is already targeted by swap group \"rule-3\"; remove it from that rule first";
    manager.state().scripted.insert(
        Rpc::CreateSchedulingRule,
        Scripted::Fail(Status::failed_precondition(refusal)),
    );

    let output = run(
        &manager,
        &[
            "create",
            "Second",
            "--kind",
            "swap-group",
            "--model",
            "Gemma",
        ],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        format!(
            "cannot create rule Second: the manager returned FailedPrecondition: {refusal}; see `dotc scheduler list`\n"
        )
    );
    assert_eq!(manager.state().scheduling.rules.len(), 1);
}

#[test]
fn show_prints_a_swap_group_with_draining_sleeping_and_awake_members() {
    let manager = FakeManager::start(swap_seeded());

    let output = run(&manager, &["show", "Shared GPU"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "Scheduling rule Shared GPU\n  name             Shared GPU\n  id               rule-3\n  kind             Swap group\n  generation       2\n  background wake  swap\n  MODEL  STATE     WAITING  PAUSES AT\n  Gemma  Draining  1        -\n  Qwen   Sleeping  0        -\n  Llama  Awake     0        -\n"
    );
}

#[test]
fn list_shows_the_kind_and_background_wake_of_a_swap_group() {
    let mut state = seeded();
    state
        .scheduling
        .rules
        .push(swap_seeded().scheduling.rules.remove(0));
    let manager = FakeManager::start(state);

    let output = run(&manager, &["list"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(
        text(&output.stdout),
        "  NAME         ID      KIND        IDLE TIME  WAKE  BACKGROUND  MODELS\n  Night saver  rule-1  Idle        1h30m      yes   -           Gemma, Qwen\n  Wake only    rule-2  Idle        never      yes   -           Llama\n  Shared GPU   rule-3  Swap group  -          yes   swap        Gemma, Qwen, Llama\n"
    );
}

#[test]
fn yaml_show_prints_the_swap_group_with_its_draining_member() {
    let manager = FakeManager::start(swap_seeded());

    let output = run(&manager, &["--yaml", "show", "rule-3"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(
        support::yaml_documents(&text(&output.stdout)),
        [json!({
            "rule": {
                "schedulingRuleId": "rule-3",
                "displayName": "Shared GPU",
                "modelDeploymentIds": ["model-1", "model-2", "model-3"],
                "swapGroup": { "backgroundWake": "SWAP_GROUP_BACKGROUND_WAKE_SWAP" },
                "generation": "2",
            },
            "members": [
                { "modelDeploymentId": "model-1", "waitingRequests": 1, "draining": true },
                { "modelDeploymentId": "model-2", "sleeping": true },
                { "modelDeploymentId": "model-3" },
            ],
            "modelDeploymentDisplayNames": { "model-1": "Gemma", "model-2": "Qwen", "model-3": "Llama" },
        })]
    );
}

#[test]
fn edit_changes_the_background_wake_and_keeps_the_kind_and_targets() {
    let manager = FakeManager::start(swap_seeded());

    let output = run(
        &manager,
        &["edit", "Shared GPU", "--background-wake", "if-fits"],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "✔ Updated rule Shared GPU\n");
    assert_eq!(
        manager.state().scheduling.replaced,
        vec![ReplaceSchedulingRuleRequest {
            scheduling_rule_id: "rule-3".to_owned(),
            expected_generation: 2,
            display_name: "Shared GPU".to_owned(),
            model_deployment_ids: vec![
                "model-1".to_owned(),
                "model-2".to_owned(),
                "model-3".to_owned()
            ],
            kind: Some(replace_scheduling_rule_request::Kind::SwapGroup(
                swap_group(SwapGroupBackgroundWake::Unspecified)
            )),
        }]
    );
}

#[test]
fn edit_replaces_the_members_of_a_swap_group_and_keeps_its_background_wake() {
    let manager = FakeManager::start(swap_seeded());

    let output = run(
        &manager,
        &["edit", "rule-3", "--model", "Qwen", "--model", "Llama"],
    );

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    let state = manager.state();
    let replaced = &state.scheduling.replaced[0];
    assert_eq!(replaced.model_deployment_ids, ["model-2", "model-3"]);
    assert_eq!(
        replaced.kind,
        Some(replace_scheduling_rule_request::Kind::SwapGroup(
            swap_group(SwapGroupBackgroundWake::Swap)
        ))
    );
}

#[test]
fn edit_with_settings_of_the_other_kind_fails_before_asking_the_manager_to_replace() {
    let mut state = seeded();
    state
        .scheduling
        .rules
        .push(swap_seeded().scheduling.rules.remove(0));
    let manager = FakeManager::start(state);

    let group = run(&manager, &["edit", "rule-3", "--idle-after", "5m"]);
    let idle = run(&manager, &["edit", "rule-1", "--background-wake", "swap"]);

    assert_eq!(group.status.code(), Some(1));
    assert_eq!(
        text(&group.stderr),
        "rule Shared GPU is a swap group; the idle and wake-on-request settings only apply to idle rules\n"
    );
    assert_eq!(idle.status.code(), Some(1));
    assert_eq!(
        text(&idle.stderr),
        "rule Night saver is an idle rule; --background-wake only applies to swap groups\n"
    );
    assert!(manager.state().scheduling.replaced.is_empty());
}

#[test]
fn delete_removes_a_swap_group_at_the_generation_it_read() {
    let manager = FakeManager::start(swap_seeded());

    let output = run(&manager, &["delete", "Shared GPU", "--yes"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "✔ Deleted rule Shared GPU\n");
    let state = manager.state();
    assert_eq!(state.scheduling.deleted.len(), 1);
    assert_eq!(state.scheduling.deleted[0].scheduling_rule_id, "rule-3");
    assert_eq!(state.scheduling.deleted[0].expected_generation, 2);
    assert!(state.scheduling.rules.is_empty());
}

#[test]
fn a_terminal_shows_the_list_as_a_table() {
    let manager = FakeManager::start(seeded());

    let Some(run) = run_in_pty(
        terminal_command(&manager, &["list"]),
        Session::new([]).with_stdout_on_terminal(),
    ) else {
        return;
    };

    assert_eq!(run.code(), Some(0), "screen:\n{}", run.screen());
    assert_eq!(run.stdout(), "");
    assert_eq!(run.stderr(), "");
    for expected in [
        "NAME         ID      KIND  IDLE TIME  WAKE  BACKGROUND  MODELS",
        "Night saver  rule-1  Idle  1h30m      yes   -           Gemma, Qwen",
        "Wake only    rule-2  Idle  never      yes   -           Llama",
    ] {
        assert!(
            run.screen().lines().any(|line| line.trim() == expected),
            "{expected}\n{}",
            run.screen()
        );
    }
}

#[test]
fn a_terminal_shows_one_rule_with_its_targets() {
    let manager = FakeManager::start(seeded());

    let Some(run) = run_in_pty(
        terminal_command(&manager, &["show", "rule-1"]),
        Session::new([]).with_stdout_on_terminal(),
    ) else {
        return;
    };

    assert_eq!(run.code(), Some(0), "screen:\n{}", run.screen());
    let lines = run.screen().lines().map(str::trim).collect::<Vec<_>>();
    for expected in [
        "Scheduling rule Night saver",
        "name             Night saver",
        "id               rule-1",
        "kind             Idle",
        "generation       3",
        "idle time        1h30m",
        "wake on request  yes",
        "MODEL  STATE   WAITING  PAUSES AT",
        "Gemma  Awake   0        2026-01-02T03:04:05Z",
        "Qwen   Waking  2        -",
    ] {
        assert!(lines.contains(&expected), "{expected}\n{}", run.screen());
    }
}

#[test]
fn a_terminal_delete_cancels_by_default_with_exit_code_130() {
    let manager = FakeManager::start(seeded());

    let Some(run) = run_in_pty(
        terminal_command(&manager, &["delete", "Night saver"]),
        Session::new([Step::Wait("Delete rule Night saver?"), Step::Send(b"\n")])
            .with_stdout_on_terminal(),
    ) else {
        return;
    };

    assert_eq!(run.code(), Some(130), "screen:\n{}", run.screen());
    assert_eq!(run.stdout(), "");
    assert!(manager.state().scheduling.deleted.is_empty());
    assert_eq!(manager.state().scheduling.rules.len(), 2);
}

#[test]
fn a_terminal_delete_removes_the_rule_when_accepted() {
    let manager = FakeManager::start(seeded());

    let Some(run) = run_in_pty(
        terminal_command(&manager, &["delete", "Night saver"]),
        Session::new([
            Step::Wait(
                "Delete rule Night saver? Its model deployments keep running as they are. [no]",
            ),
            Step::Send(b"yes\n"),
            Step::Wait("Deleted rule Night saver"),
        ])
        .with_stdout_on_terminal(),
    ) else {
        return;
    };

    assert_eq!(run.code(), Some(0), "screen:\n{}", run.screen());
    assert_eq!(run.stdout(), "");
    assert_eq!(manager.state().scheduling.rules.len(), 1);
}

#[test]
fn a_terminal_reports_a_created_rule() {
    let manager = FakeManager::start(FakeState::with_models(deployments()));

    let Some(run) = run_in_pty(
        terminal_command(
            &manager,
            &[
                "create",
                "Night saver",
                "--model",
                "Gemma",
                "--idle-after",
                "30m",
            ],
        ),
        Session::new([]).with_stdout_on_terminal(),
    ) else {
        return;
    };

    assert_eq!(run.code(), Some(0), "screen:\n{}", run.screen());
    let lines = run.screen().lines().map(str::trim).collect::<Vec<_>>();
    assert!(
        lines.contains(&"OK Created rule Night saver"),
        "{}",
        run.screen()
    );
}

/// Three model deployments, a rule over two of them and a wake-only rule over the third.
fn seeded() -> FakeState {
    let mut state = FakeState::with_models(deployments());
    let mut night = idle_rule_view(
        "rule-1",
        "Night saver",
        3,
        &["model-1", "model-2"],
        idle(5400, true),
    );
    night.members[0].pauses_at = Some(Timestamp {
        seconds: 1_767_323_045,
        nanos: 0,
    });
    night.members[1].waking = true;
    night.members[1].waiting_requests = 2;
    let mut wake = idle_rule_view("rule-2", "Wake only", 1, &["model-3"], wake_only());
    wake.members[0].sleeping = true;
    state.scheduling.rules = vec![night, wake];
    state
}

/// The three deployments in one swap group that wakes in the background by swapping: Gemma is
/// draining with a held request, Qwen sleeps and Llama is awake.
fn swap_seeded() -> FakeState {
    let mut state = FakeState::with_models(deployments());
    let mut group = swap_group_view(
        "rule-3",
        "Shared GPU",
        2,
        &["model-1", "model-2", "model-3"],
        swap_group(SwapGroupBackgroundWake::Swap),
    );
    group.members[0].draining = true;
    group.members[0].waiting_requests = 1;
    group.members[1].sleeping = true;
    state.scheduling.rules = vec![group];
    state
}

fn swap_group(background_wake: SwapGroupBackgroundWake) -> SwapGroupRule {
    SwapGroupRule {
        background_wake: background_wake as i32,
    }
}

fn deployments() -> Vec<ModelDeployment> {
    vec![
        local_model_deployment(
            "model-1",
            "Gemma",
            ModelDeploymentStatus::Ready,
            ModelDeploymentDesiredState::Present,
        ),
        local_model_deployment(
            "model-2",
            "Qwen",
            ModelDeploymentStatus::Ready,
            ModelDeploymentDesiredState::Present,
        ),
        local_model_deployment(
            "model-3",
            "Llama",
            ModelDeploymentStatus::Paused,
            ModelDeploymentDesiredState::Paused,
        ),
    ]
}

/// The first seeded rule as its YAML document.
fn night_saver_document() -> serde_json::Value {
    json!({
        "rule": {
            "schedulingRuleId": "rule-1",
            "displayName": "Night saver",
            "modelDeploymentIds": ["model-1", "model-2"],
            "idle": { "pauseAfterIdle": { "seconds": "5400" }, "wakeOnRequest": true },
            "generation": "3",
        },
        "members": [
            { "modelDeploymentId": "model-1", "pausesAt": { "seconds": "1767323045" } },
            { "modelDeploymentId": "model-2", "waking": true, "waitingRequests": 2 },
        ],
        "modelDeploymentDisplayNames": { "model-1": "Gemma", "model-2": "Qwen" },
    })
}

/// The second seeded rule as its YAML document.
fn wake_only_document() -> serde_json::Value {
    json!({
        "rule": {
            "schedulingRuleId": "rule-2",
            "displayName": "Wake only",
            "modelDeploymentIds": ["model-3"],
            "idle": { "wakeOnRequest": true },
            "generation": "1",
        },
        "members": [{ "modelDeploymentId": "model-3", "sleeping": true }],
        "modelDeploymentDisplayNames": { "model-3": "Llama" },
    })
}

fn idle(seconds: i64, wake_on_request: bool) -> IdleRule {
    IdleRule {
        pause_after_idle: Some(Duration { seconds, nanos: 0 }),
        wake_on_request,
    }
}

fn wake_only() -> IdleRule {
    IdleRule {
        pause_after_idle: None,
        wake_on_request: true,
    }
}

fn rule_generation(view: &SchedulingRuleView) -> u64 {
    view.rule.as_ref().expect("rule declaration").generation
}

fn call(rpc: Rpc, id: Option<&str>) -> Call {
    Call {
        rpc,
        id: id.map(str::to_owned),
    }
}

/// Runs `dotc scheduler <arguments>` against the fake manager without a terminal.
fn run(manager: &FakeManager, arguments: &[&str]) -> Output {
    dotc_at("scheduler", &manager.address().to_string(), arguments)
        .output()
        .expect("run dotc scheduler")
}

/// Builds `dotc scheduler <arguments>` for a pseudo-terminal session with no `TERM`, which selects
/// the line prompts and the ASCII marks.
fn terminal_command(manager: &FakeManager, arguments: &[&str]) -> Command {
    let mut command = isolated_dotc();
    command
        .arg("scheduler")
        .args(arguments)
        .env("DOTCORE_MANAGEMENT_ADDR", manager.address().to_string())
        .stdin(Stdio::null());
    command
}

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}
