//! Process-level contracts for `dotc share`, run against the in-process fake manager.

use std::process::Output;

use dotcore::testing::ShareString;
use dotcore_proto::{
    dotcore::{
        access::v1::{CreateModelShareRequest, ModelShareUsage, RevokeModelShareRequest},
        inference::v1::{InferenceRoute, InferenceRouteView},
    },
    google::protobuf::Timestamp,
};
use serde_json::json;

mod support;

use support::{
    command::dotc_at,
    fake_manager::{FakeManager, FakeState, model_share_view},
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
        model_share_view("share-1", "route-1", "chat", "A friend"),
    ];
    let manager = FakeManager::start(state);

    let output = run(&manager, &["list"]);

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "  ID       NAME        ROUTE  WITH      STATE    FIRST USE             LAST USE              REQUESTS\n  share-2  sams-coder  code   Sam       Revoked  2026-01-02T03:05:00Z  2026-01-02T03:05:50Z  3\n  share-1  chat        chat   A friend  Active   -                     -                     0\n"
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

/// A site with the routes `chat` and `code`.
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

/// Runs `dotc share <arguments>` against the fake manager without a terminal.
fn run(manager: &FakeManager, arguments: &[&str]) -> Output {
    dotc_at("share", &manager.address().to_string(), arguments)
        .output()
        .expect("run dotc share")
}

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}
