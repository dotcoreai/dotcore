//! Process-level contracts for `dotc model share`, run against the in-process fake manager.
//!
//! They cover that creating a share prints its share string once, as text or inside the
//! manager's YAML response, while listing never shows it; that adding a friend's model sends the
//! share string from its file, waits until the model is ready, and ends every other way on a line
//! and exit code of its own; and that commands fail before calling the manager when they lack
//! consent or input.

use std::process::{Child, Command, Output, Stdio};

use dotcore::testing::{ShareString, TEST_TIMING_ENVIRONMENT, Timing};
use dotcore_domain::deployment::secret::SecretValue;
use dotcore_proto::{
    dotcore::{
        access::v1::{CreateModelShareRequest, ModelShareUsage, RevokeModelShareRequest},
        inference::v1::{InferenceRoute, InferenceRouteView},
        model::v1::{
            CreateModelDeploymentRequest, CreateSharedModelDeploymentRequest, DirectRouteExposure,
            ModelDeployment, ModelDeploymentExposure, ModelDeploymentState, ModelDeploymentStatus,
            SharingSiteConnection, SharingSiteObservation, create_model_deployment_request,
            model_deployment_exposure,
        },
    },
    google::protobuf::Timestamp,
};
use serde_json::json;
use tonic::Status;

mod support;

use support::{
    command::dotc_at,
    fake_manager::{FakeManager, FakeState, Rpc, Scripted, model_share_view},
};

#[test]
fn create_prints_a_share_string_that_decodes_once() {
    let manager = FakeManager::start(with_routes());

    let output = run(&manager, &["create", "chat", "--with", "A friend"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    let share_string = manager.state().shares.share_strings[0].clone();
    assert_eq!(
        stdout,
        format!(
            "✔ Shared chat with A friend as chat\nSend A friend this share string. It is shown \
             only once, and anyone who has it can use the model until you revoke the share:\n  \
             {share_string}\n"
        )
    );
    let printed = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("dcshare1."))
        .expect("printed share string");
    let decoded = ShareString::parse(printed).expect("printed share string decodes");
    assert_eq!(decoded.shared_name, "chat");
    assert_eq!(decoded.token.expose(), "share-1.secret");
    assert_eq!(
        manager.state().shares.created,
        [CreateModelShareRequest {
            inference_route_id: "route-1".to_owned(),
            shared_name: String::new(),
            shared_with: "A friend".to_owned(),
        }]
    );
}

#[test]
fn yaml_create_prints_the_manager_response_with_its_share_string() {
    let manager = FakeManager::start(with_routes());

    let output = run(
        &manager,
        &[
            "create",
            "code",
            "--with",
            "Sam",
            "--shared-name",
            "sams-coder",
            "--yaml",
        ],
    );

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    let documents = support::yaml_documents(&text(&output.stdout));
    let share_string = documents[0]["shareString"]
        .as_str()
        .expect("share string")
        .to_owned();
    assert_eq!(
        ShareString::parse(&share_string)
            .expect("decodes")
            .shared_name,
        "sams-coder"
    );
    assert_eq!(
        documents,
        [json!({
            "share": {
                "share": {
                    "modelShareId": "share-1",
                    "inferenceRouteId": "route-2",
                    "sharedName": "sams-coder",
                    "sharedWith": "Sam",
                    "createdAt": { "seconds": "1767323045" },
                },
                "usage": {},
            },
            "shareString": share_string,
        })]
    );
}

#[test]
fn create_of_an_unknown_route_fails_listing_the_routes() {
    let manager = FakeManager::start(with_routes());

    let output = run(&manager, &["create", "nothing", "--with", "Sam"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "no inference route matches \"nothing\"; known inference routes: chat, code\n"
    );
    assert!(manager.state().shares.created.is_empty());
}

#[test]
fn list_prints_each_share_with_its_route_state_and_use() {
    let mut state = with_routes();
    let mut used = model_share_view("share-2", "route-2", "sams-coder", "Sam");
    let mut added = model_share_view("share-3", "route-1", "chat", "Alex");
    if let Some(share) = added.share.as_mut() {
        share.accepted_at = Some(at(1_767_323_060));
    }
    if let Some(share) = used.share.as_mut() {
        share.first_used_at = Some(at(1_767_323_100));
        share.revoked_at = Some(at(1_767_323_200));
    }
    used.usage = Some(ModelShareUsage {
        last_used_at: Some(at(1_767_323_150)),
        request_count: 3,
    });
    state.shares.shares = vec![
        used,
        added,
        model_share_view("share-1", "route-1", "chat", "A friend"),
    ];
    let manager = FakeManager::start(state);

    let output = run(&manager, &["list"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "  ID       NAME        ROUTE  WITH      STATE    FIRST USE             LAST USE              REQUESTS\n  share-2  sams-coder  code   Sam       Revoked  2026-01-02T03:05:00Z  2026-01-02T03:05:50Z  3\n  share-3  chat        chat   Alex      Added    -                     -                     0\n  share-1  chat        chat   A friend  Waiting  -                     -                     0\n"
    );
}

#[test]
fn list_of_a_site_without_shares_says_there_are_none() {
    let manager = FakeManager::start(with_routes());

    let output = run(&manager, &["list"]);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(text(&output.stdout), "No model shares\n");
}

#[test]
fn revoke_names_a_share_by_who_it_is_for_and_needs_yes_without_a_terminal() {
    let mut state = with_routes();
    state.shares.shares = vec![model_share_view("share-1", "route-1", "chat", "A friend")];
    let manager = FakeManager::start(state);

    let refused = run(&manager, &["revoke", "friend"]);
    let revoked = run(&manager, &["revoke", "friend", "--yes"]);

    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        text(&refused.stderr),
        "revoking a model share needs a terminal; run in a terminal or pass --yes to revoke it without confirmation\n"
    );
    assert_eq!(text(&revoked.stderr), "");
    assert_eq!(revoked.status.code(), Some(0));
    assert_eq!(
        text(&revoked.stdout),
        "✔ Revoked share share-1 with A friend\n"
    );
    assert_eq!(
        manager.state().shares.revoked,
        [RevokeModelShareRequest {
            model_share_id: "share-1".to_owned(),
        }]
    );
}

#[test]
fn yaml_revoke_prints_the_revoked_share() {
    let mut state = with_routes();
    state.shares.shares = vec![model_share_view("share-1", "route-1", "chat", "A friend")];
    let manager = FakeManager::start(state);

    let output = run(&manager, &["revoke", "share-1", "--yes", "--yaml"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        support::yaml_documents(&text(&output.stdout)),
        [json!({
            "share": {
                "share": {
                    "modelShareId": "share-1",
                    "inferenceRouteId": "route-1",
                    "sharedName": "chat",
                    "sharedWith": "A friend",
                    "createdAt": { "seconds": "1767323045" },
                    "revokedAt": { "seconds": "1767323045" },
                },
                "usage": {},
            },
        })]
    );
}

#[test]
fn add_sends_the_share_string_from_its_file_and_waits_until_the_model_is_ready() {
    let manager = FakeManager::start(FakeState::default());
    let watch = manager.script_watch();
    let file = share_string_file();

    let child = spawn_add(
        &manager,
        &[
            "--share-string-file",
            file.path().to_str().expect("UTF-8 path"),
            "--route",
            "friend-gemma",
        ],
    );
    watch.wait_subscribed();
    watch.push_models(vec![with_status(&manager, ModelDeploymentStatus::Loading)]);
    watch.push_models(vec![with_status(&manager, ModelDeploymentStatus::Ready)]);
    let output = child.wait_with_output().expect("dotc model share add");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stderr),
        "Waiting for Upstream model (created-1)\nQueued\nLoading\nReady\n"
    );
    assert_eq!(text(&output.stdout), "✔ Upstream model is ready\n");
    let requests = manager.state().catalog.create_requests.clone();
    assert_eq!(
        requests,
        [CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Shared(
                CreateSharedModelDeploymentRequest {
                    share_string: friend_share_string(),
                },
            )),
            exposure: Some(ModelDeploymentExposure {
                kind: Some(model_deployment_exposure::Kind::Direct(
                    DirectRouteExposure {
                        route_name: "friend-gemma".to_owned(),
                        ..Default::default()
                    }
                )),
            }),
            model_deployment_name: None,
        }]
    );
}

#[test]
fn add_reports_a_share_already_added_under_its_route_whatever_route_it_asks_for() {
    let mut state = FakeState::default();
    state.catalog.already_added_route = Some(Some("gemma".to_owned()));
    let manager = FakeManager::start(state);

    let child = spawn_add(&manager, &[&friend_share_string(), "--route", "other"]);
    let output = child.wait_with_output().expect("dotc model share add");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "✔ Already added as gemma\n");
    assert_eq!(text(&output.stderr), "");
    assert_eq!(manager.state().catalog.create_requests.len(), 1);
}

#[test]
fn add_reports_a_share_already_added_on_no_route_by_its_deployment() {
    let mut state = FakeState::default();
    state.catalog.already_added_route = Some(None);
    let manager = FakeManager::start(state);

    let child = spawn_add(
        &manager,
        &[&friend_share_string(), "--name", "Friend Gemma"],
    );
    let output = child.wait_with_output().expect("dotc model share add");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "✔ Already added as Friend Gemma (created-1), which no route serves\n"
    );
    assert_eq!(text(&output.stderr), "");
}

#[test]
fn adding_a_friend_on_an_open_site_requires_explicit_consent() {
    let manager = FakeManager::start(FakeState {
        authentication_disabled: true,
        ..Default::default()
    });
    let output = run(&manager, &["add", &friend_share_string()]);
    assert!(!output.status.success());
    assert!(
        text(&output.stderr).contains("--confirm-anonymous"),
        "{}",
        text(&output.stderr)
    );
    assert!(manager.state().catalog.create_requests.is_empty());

    let watch = manager.script_watch();
    let child = spawn_add(&manager, &[&friend_share_string(), "--confirm-anonymous"]);
    watch.wait_subscribed();
    watch.push_models(vec![with_status(&manager, ModelDeploymentStatus::Ready)]);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let state = manager.state();
    let exposure = state.catalog.create_requests[0].exposure.as_ref().unwrap();
    let Some(model_deployment_exposure::Kind::Direct(route)) = &exposure.kind else {
        panic!("expected a direct route")
    };
    assert_eq!(route.route_name, "suggested");
    assert!(route.confirm_anonymous_upstream);
    assert!(!route.allow_anonymous);
}

#[test]
fn add_takes_the_share_string_from_its_argument() {
    let manager = FakeManager::start(FakeState::default());
    let watch = manager.script_watch();

    let child = spawn_add(&manager, &[&format!(" {}\n", friend_share_string())]);
    watch.wait_subscribed();
    watch.push_models(vec![with_status(&manager, ModelDeploymentStatus::Ready)]);
    let output = child.wait_with_output().expect("dotc model share add");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "✔ Upstream model is ready\n");
    assert_eq!(
        manager.state().catalog.create_requests,
        [CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Shared(
                CreateSharedModelDeploymentRequest {
                    share_string: friend_share_string(),
                },
            )),
            exposure: None,
            model_deployment_name: None,
        }]
    );
}

#[test]
fn add_refuses_a_share_string_argument_together_with_a_file() {
    let manager = FakeManager::start(FakeState::default());
    let file = share_string_file();

    let output = run(
        &manager,
        &[
            "add",
            &friend_share_string(),
            "--share-string-file",
            file.path().to_str().expect("UTF-8 path"),
        ],
    );

    assert_eq!(output.status.code(), Some(2));
    assert!(
        text(&output.stderr).contains("cannot be used with"),
        "{}",
        text(&output.stderr)
    );
    assert_eq!(manager.state().catalog.create_requests, []);
}

#[test]
fn add_stops_with_the_reason_when_the_sharing_site_refuses_the_share_for_good() {
    let manager = FakeManager::start(FakeState::default());
    let watch = manager.script_watch();
    let file = share_string_file();

    let child = spawn_add(
        &manager,
        &[
            "--share-string-file",
            file.path().to_str().expect("UTF-8 path"),
        ],
    );
    watch.wait_subscribed();
    watch.push_models(vec![refused_share(&manager)]);
    let output = child.wait_with_output().expect("dotc model share add");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        last_line(&output.stderr),
        "Upstream model is added but not ready: model deployment Upstream model (created-1) \
         failed: The share was revoked; see `dotc model logs created-1`"
    );
    assert_eq!(manager.state().catalog.create_requests.len(), 1);
}

#[test]
fn add_says_the_model_is_added_but_not_ready_yet_when_the_time_limit_passes() {
    let manager = FakeManager::start(FakeState::default());
    let watch = manager.script_watch();

    let child = spawn_add(&manager, &[&friend_share_string(), "--timeout", "1s"]);
    watch.wait_subscribed();
    watch.push_models(vec![with_status(&manager, ModelDeploymentStatus::Loading)]);
    let output = child.wait_with_output().expect("dotc model share add");

    assert_eq!(output.status.code(), Some(124));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        last_line(&output.stderr),
        "Upstream model is added but not ready yet: model deployment Upstream model \
         (created-1) is not ready after 1s; its last state is Loading; wait again with `dotc \
         model wait created-1`"
    );
}

#[test]
fn add_says_the_model_was_not_added_when_the_manager_refuses_it() {
    let manager = FakeManager::start(FakeState::default());
    manager.state().scripted.insert(
        Rpc::CreateModelDeployment,
        Scripted::Fail(Status::failed_precondition("The share was revoked")),
    );

    let output = run(&manager, &["add", &friend_share_string()]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "the friend's model was not added: cannot add a friend's model: the manager returned \
         FailedPrecondition: The share was revoked\n"
    );
}

#[test]
fn add_does_not_claim_refusal_when_the_create_reply_is_lost() {
    let manager = FakeManager::start(FakeState::default());
    manager.state().catalog.lose_create_response = true;
    let before = manager.state().model_deployments.len();

    let output = run(&manager, &["add", &friend_share_string()]);

    assert_eq!(manager.state().model_deployments.len(), before + 1);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(
        text(&output.stderr),
        "could not confirm whether the friend's model was added; check Models or safely retry the same share: cannot add a friend's model: the manager returned Unavailable: response lost\n"
    );
}

#[test]
fn add_waits_for_a_capable_manager_after_an_update() {
    let manager = FakeManager::start(FakeState::default());
    manager.state().scripted.insert(
        Rpc::CheckSharedModelAddSupport,
        Scripted::Fail(Status::unimplemented("unknown method")),
    );
    let file = share_string_file();
    let args = ["add", "--share-string-file", file.path().to_str().unwrap()];

    for _ in 0..2 {
        let output = run(&manager, &args);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            text(&output.stderr),
            "the friend's model was not added: restart Dotcore to enable adding shared models, then try again\n"
        );
        assert_eq!(manager.state().catalog.create_requests, []);
    }

    manager.state().scripted.clear();
    manager.state().catalog.already_added_route = Some(Some("friend-model".into()));
    let output = run(&manager, &args);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(manager.state().catalog.create_requests.len(), 1);
}

#[test]
fn add_exits_69_when_no_site_manager_answers() {
    let closed = dotcore::testing::reserve_port();
    let address = format!("127.0.0.1:{}", closed.port());

    let output = dotc_at("model", &address, &[])
        .args(["share", "add", &friend_share_string()])
        .output()
        .expect("run dotc model share add");

    assert_eq!(output.status.code(), Some(69));
    assert_eq!(text(&output.stdout), "");
    let stderr = text(&output.stderr);
    assert!(
        stderr.starts_with(&format!(
            "the friend's model was not added: no site manager answered: cannot reach the \
             manager at http://{address}; start it with `dotcore` or pass its address with \
             --manager"
        )),
        "{stderr}"
    );
}

#[test]
fn yaml_add_prints_the_ready_deployment_with_the_credentials_masked() {
    let manager = FakeManager::start(FakeState::default());
    let watch = manager.script_watch();
    let file = share_string_file();

    let child = spawn_add(
        &manager,
        &[
            "--share-string-file",
            file.path().to_str().expect("UTF-8 path"),
            "--yaml",
        ],
    );
    watch.wait_subscribed();
    watch.push_models(vec![with_status(&manager, ModelDeploymentStatus::Ready)]);
    let output = child.wait_with_output().expect("dotc model share add");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert!(!stdout.contains("-secret"), "{stdout}");
    let documents = support::yaml_documents(&stdout);
    assert_eq!(
        documents[0]["upstreamDesiredConfiguration"],
        json!({
            "upstreamModelId": "gemma",
            "endpoint": {},
            "boundary": { "trustDomain": "home" },
        })
    );
    assert_eq!(manager.state().catalog.create_requests[0].exposure, None);
}

#[test]
fn yaml_add_of_a_share_already_added_prints_its_deployment_like_an_add() {
    let mut state = FakeState::default();
    state.catalog.already_added_route = Some(Some("gemma".to_owned()));
    let manager = FakeManager::start(state);

    let output = spawn_add(&manager, &[&friend_share_string(), "--yaml"])
        .wait_with_output()
        .expect("dotc model share add");

    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert!(!stdout.contains("-secret"), "{stdout}");
    let documents = support::yaml_documents(&stdout);
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0]["modelDeploymentId"], json!("created-1"));
    assert_eq!(
        documents[0]["upstreamDesiredConfiguration"],
        json!({
            "upstreamModelId": "gemma",
            "endpoint": {},
            "boundary": { "trustDomain": "home" },
        })
    );
}

#[test]
fn add_without_a_share_string_file_or_terminal_fails_before_calling_the_manager() {
    let manager = FakeManager::start(FakeState::default());

    let output = run(&manager, &["add"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert!(
        text(&output.stderr).contains(
            "no share string; pass it as an argument or with --share-string-file, or run in a terminal to enter it"
        ),
        "{}",
        text(&output.stderr)
    );
    assert_eq!(manager.state().catalog.create_requests, []);
}

/// The share string of a friend's model, with a secret address and token.
fn friend_share_string() -> String {
    ShareString {
        address: SecretValue::new("tailcat-address-secret"),
        token: SecretValue::new("share-1.token-secret"),
        shared_name: "gemma".to_owned(),
        shared_by: "home".to_owned(),
    }
    .encode()
    .expose()
    .to_owned()
}

/// A temporary file holding the friend's share string and a trailing newline.
fn share_string_file() -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().expect("share string file");
    std::fs::write(file.path(), format!("{}\n", friend_share_string()))
        .expect("write the share string");
    file
}

fn with_routes() -> FakeState {
    let mut state = FakeState::default();
    state.catalog.routes = vec![route("route-1", "chat"), route("route-2", "code")];
    state
}

fn route(id: &str, name: &str) -> InferenceRouteView {
    InferenceRouteView {
        route: Some(InferenceRoute {
            inference_route_id: id.to_owned(),
            name: name.to_owned(),
            enabled: true,
            generation: 1,
            ..InferenceRoute::default()
        }),
        ..InferenceRouteView::default()
    }
}

fn at(seconds: i64) -> Timestamp {
    Timestamp { seconds, nanos: 0 }
}

/// Runs `dotc model share <arguments>` against the fake manager without a terminal.
fn run(manager: &FakeManager, arguments: &[&str]) -> Output {
    dotc_at("model", &manager.address().to_string(), &[])
        .arg("share")
        .args(arguments)
        .output()
        .expect("run dotc model share")
}

/// The friend's model the fake manager created, with the observed status.
fn with_status(manager: &FakeManager, status: ModelDeploymentStatus) -> ModelDeployment {
    ModelDeployment {
        state: Some(ModelDeploymentState {
            status: status as i32,
            ..ModelDeploymentState::default()
        }),
        ..manager.model_deployment("created-1")
    }
}

/// A friend's model the way the backend records a revoked share: unavailable, with the sharing
/// site's refusal and its message.
fn refused_share(manager: &FakeManager) -> ModelDeployment {
    ModelDeployment {
        state: Some(ModelDeploymentState {
            status: ModelDeploymentStatus::Unavailable as i32,
            status_message: "The share was revoked".to_owned(),
            sharing_site: Some(SharingSiteObservation {
                connection: SharingSiteConnection::Revoked as i32,
                ..SharingSiteObservation::default()
            }),
            ..ModelDeploymentState::default()
        }),
        ..manager.model_deployment("created-1")
    }
}

/// Starts `dotc model share add <arguments>` without a terminal, with the test timing policy.
fn spawn_add(manager: &FakeManager, arguments: &[&str]) -> Child {
    let mut command: Command = dotc_at("model", &manager.address().to_string(), &[]);
    command
        .args(["share", "add"])
        .args(arguments)
        .env(TEST_TIMING_ENVIRONMENT, Timing::test().to_environment())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start dotc model share add")
}

/// The last line of `value`, without its line break.
fn last_line(value: &[u8]) -> String {
    text(value).lines().last().unwrap_or_default().to_owned()
}

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}
