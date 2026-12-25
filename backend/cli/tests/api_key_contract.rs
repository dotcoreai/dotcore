//! Process-level contracts for managing inference API keys.
//!
//! The command tests cover one-time disclosure, metadata-only reads and revocation consent.
//! A disposable protected site checks that all three commands work for its local owner.

use std::process::Output;

use dotcore_proto::{dotcore::access::v1::CreateApiKeyRequest, google::protobuf::Timestamp};
use serde_json::{Value, json};
use tonic::Status;

mod support;

use support::{
    command::{dotc_at, dotc_completing, isolated_dotc},
    fake_manager::{Call, FAKE_API_KEY_SECRET, FakeManager, FakeState, Rpc, Scripted},
    pty::{Session, Step, run_in_pty},
    simulated_manager::SimulatedManager,
};

#[test]
fn create_shows_the_secret_once_and_sends_the_name_and_expiry() {
    let manager = FakeManager::start(FakeState::default());

    let output = run(
        &manager,
        &[
            "create",
            "--name",
            "Batch jobs",
            "--expires-at",
            "2026-01-02T04:05:05.125+01:00",
        ],
    );

    let stdout = success(&output);
    assert!(
        stdout.contains("Created API key Batch jobs (key-1)"),
        "{stdout}"
    );
    assert!(stdout.contains("shown only once"), "{stdout}");
    assert_eq!(stdout.matches(FAKE_API_KEY_SECRET).count(), 1, "{stdout}");
    assert_eq!(
        manager.state().api_keys.created,
        [CreateApiKeyRequest {
            name: "Batch jobs".to_owned(),
            expires_at: Some(Timestamp {
                seconds: 1_767_323_105,
                nanos: 125_000_000,
            }),
        }]
    );
}

#[test]
fn yaml_create_masks_the_secret_unless_explicitly_revealed() {
    let manager = FakeManager::start(FakeState::default());

    for (id, name, flags, expected) in [
        ("key-1", "Reports", &["--yaml"][..], "********"),
        (
            "key-2",
            "Backups",
            &["--yaml", "--reveal-secrets"][..],
            FAKE_API_KEY_SECRET,
        ),
    ] {
        let mut arguments = vec!["create", "--name", name];
        arguments.extend_from_slice(flags);
        let output = run(&manager, &arguments);

        assert_eq!(
            support::yaml_documents(&success(&output)),
            [json!({ "key": metadata(id, name), "secret": expected })]
        );
    }
    assert_eq!(
        manager.state().api_keys.created,
        [
            CreateApiKeyRequest {
                name: "Reports".to_owned(),
                expires_at: None
            },
            CreateApiKeyRequest {
                name: "Backups".to_owned(),
                expires_at: None
            },
        ]
    );
}

#[test]
fn invalid_expiry_fails_before_contacting_the_manager() {
    let manager = FakeManager::start(FakeState::default());

    let output = run(
        &manager,
        &[
            "create",
            "--name",
            "Reports",
            "--expires-at",
            "tomorrow",
            "--yaml",
        ],
    );

    assert_eq!(output.status.code(), Some(2));
    assert_eq!(text(&output.stdout), "");
    assert!(text(&output.stderr).contains("expected an RFC 3339 timestamp"));
    assert!(manager.state().calls.is_empty());
}

#[test]
fn list_and_revoke_only_print_metadata() {
    let manager = FakeManager::start(FakeState::default());
    assert_eq!(success(&run(&manager, &["list"])), "No API keys\n");
    success(&run(&manager, &["create", "--name", "Reports"]));

    let revoked = run(&manager, &["revoke", "key-1", "--yes"]);
    let stdout = success(&revoked);
    assert!(
        stdout.contains("Revoked API key Reports (key-1)"),
        "{stdout}"
    );
    assert!(!stdout.contains(FAKE_API_KEY_SECRET), "{stdout}");

    let mut key = metadata("key-1", "Reports");
    key["revokedAt"] = json!({ "seconds": "1767323075" });
    let revoked = run(&manager, &["revoke", "key-1", "--yes", "--yaml"]);
    assert_eq!(
        support::yaml_documents(&success(&revoked)),
        [json!({ "key": key })]
    );

    let human_list = success(&run(&manager, &["ls"]));
    let rendered: Vec<_> = human_list.split_whitespace().collect();
    assert_eq!(
        rendered.join(" "),
        "ID NAME CREATED EXPIRES LAST USED REVOKED key-1 Reports \
         2026-01-02T03:04:05Z - - 2026-01-02T03:04:35Z"
    );
    let listed = run(&manager, &["list", "--yaml"]);
    assert_eq!(
        support::yaml_documents(&success(&listed)),
        [json!({ "keys": [key] })]
    );

    let state = manager.state();
    let revocations: Vec<_> = state
        .calls
        .iter()
        .filter(|call| call.rpc == Rpc::RevokeApiKey)
        .collect();
    let expected = Call {
        rpc: Rpc::RevokeApiKey,
        id: Some("key-1".to_owned()),
    };
    assert_eq!(revocations, [&expected, &expected]);
    assert_eq!(
        state.api_keys.keys[0].revoked_at,
        Some(Timestamp {
            seconds: 1_767_323_075,
            nanos: 0
        })
    );
}

#[test]
fn revoke_needs_consent_and_an_unknown_id_has_a_list_hint() {
    let manager = FakeManager::start(FakeState::default());
    for args in [&["revoke", "key-1"][..], &["revoke", "key-1", "--yaml"][..]] {
        let refused = run(&manager, args);
        assert_eq!(refused.status.code(), Some(1));
        assert_eq!(text(&refused.stdout), "");
        assert!(text(&refused.stderr).contains("pass --yes"));
    }
    assert!(manager.state().calls.is_empty());

    let unknown = run(
        &manager,
        &["revoke", FAKE_API_KEY_SECRET, "--yes", "--yaml"],
    );
    assert_eq!(unknown.status.code(), Some(1));
    assert_eq!(text(&unknown.stdout), "");
    assert_eq!(
        text(&unknown.stderr),
        "cannot revoke API key: the manager returned NotFound: API key not found; see `dotc api-key list`\n"
    );
}

#[test]
fn interactive_revoke_shows_the_exact_key_and_defaults_to_no() {
    let manager = FakeManager::start(FakeState::default());
    success(&run(&manager, &["create", "--name", "Reports"]));
    let mut command = isolated_dotc();
    command
        .args(["api-key", "revoke", "key-1"])
        .env("DOTCORE_MANAGEMENT_ADDR", manager.address().to_string())
        .env("TERM", "dumb");

    let Some(output) = run_in_pty(
        command,
        Session::new([
            Step::Wait("Revoke API key Reports (key-1)?"),
            Step::Wait("[no]: "),
            Step::Send(b"\n"),
        ]),
    ) else {
        return;
    };

    assert_eq!(output.code(), Some(130));
    assert_eq!(output.stdout(), "");
    assert!(!output.session().contains(FAKE_API_KEY_SECRET));
    let state = manager.state();
    assert_eq!(
        state.calls.last().map(|call| call.rpc),
        Some(Rpc::ListApiKeys)
    );
    assert_eq!(state.api_keys.keys[0].revoked_at, None);
}

#[test]
fn create_refusal_has_no_result_document() {
    let manager = FakeManager::start(FakeState {
        scripted: [(
            Rpc::CreateApiKey,
            Scripted::Fail(Status::already_exists("API key name is already in use")),
        )]
        .into(),
        ..FakeState::default()
    });

    let output = run(
        &manager,
        &["create", "--name", "Reports", "--yaml", "--reveal-secrets"],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert!(text(&output.stderr).contains("API key name is already in use"));
    assert_eq!(manager.state().api_keys.keys, []);
}

#[test]
fn revoke_completes_with_key_ids_and_display_names() {
    let manager = FakeManager::start(FakeState::default());
    success(&run(&manager, &["create", "--name", "Reports"]));
    let output = dotc_completing(
        &manager.address().to_string(),
        &["api-key", "revoke", "key-"],
    )
    .output()
    .expect("complete key ID");

    assert_eq!(success(&output), "key-1\tReports\n");
}

#[test]
fn the_local_owner_can_manage_keys_on_a_protected_site_without_signing_in() {
    let manager = SimulatedManager::start();
    let unauthenticated = dotc_at(
        "api-key",
        &manager.address().to_string(),
        &["list", "--yaml"],
    )
    .output()
    .expect("list without a local credential");
    assert_eq!(unauthenticated.status.code(), Some(1));
    assert_eq!(text(&unauthenticated.stdout), "");
    assert!(text(&unauthenticated.stderr).contains("Unauthenticated"));

    let run = |arguments: &[&str]| {
        let output = manager
            .dotc("api-key", arguments)
            .output()
            .expect("run dotc api-key");
        let documents = support::yaml_documents(&success(&output));
        let [result] = <[Value; 1]>::try_from(documents).expect("one result document");
        result
    };
    let created = run(&["create", "--name", "Reports", "--yaml"]);
    let id = created["key"]["apiKeyId"].as_str().expect("key ID");
    assert_eq!(created["key"]["name"], "Reports");
    assert_eq!(created["secret"], "********");
    assert_eq!(
        run(&["list", "--yaml"]),
        json!({ "keys": [created["key"]] })
    );

    let revoked = run(&["revoke", id, "--yes", "--yaml"]);
    assert_eq!(revoked["key"]["apiKeyId"], id);
    assert!(revoked["key"]["revokedAt"].is_object());
    assert_eq!(revoked, json!({ "key": revoked["key"] }));
    assert_eq!(
        run(&["list", "--yaml"]),
        json!({ "keys": [revoked["key"]] })
    );
}

fn metadata(id: &str, name: &str) -> Value {
    json!({
        "apiKeyId": id,
        "name": name,
        "ownerUserId": "owner-1",
        "createdAt": { "seconds": "1767323045" },
    })
}

fn run(manager: &FakeManager, arguments: &[&str]) -> Output {
    dotc_at("api-key", &manager.address().to_string(), arguments)
        .output()
        .expect("run dotc api-key")
}

fn success(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(text(&output.stderr), "");
    text(&output.stdout)
}

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}
