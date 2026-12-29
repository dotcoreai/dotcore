//! Process-level round trip of `dotc application` against a real site manager whose application
//! target uses the simulated runtime, so no Docker or GPU is needed.

use std::process::Output;

use dotcore_proto::dotcore::application::v1::{
    ApplicationDeployment, ApplicationDeploymentDesiredState, ApplicationLifecycleState,
};

mod support;

use ApplicationDeploymentDesiredState::{Paused, Present, Teardown};

use support::{
    command::dotc_completing,
    simulated_manager::{
        APPLICATION_NAME, APPLICATION_TARGET_ID, NODE_NAME, SETTINGS_APPLICATION_ID,
        SimulatedManager,
    },
};

#[test]
fn protected_completion_reads_the_configured_or_explicit_site() {
    let manager = SimulatedManager::start();
    let site = manager.site_dir();
    let site = site.to_str().expect("site path");
    let equal_option = format!("--site-dir={site}");
    let address = format!("localhost:{}", manager.address().port());
    let missing_site = tempfile::tempdir().expect("another site directory");
    let expected = "settings-fixture\tSettings fixture\n";

    for (words, environment_site, candidates) in [
        (&["app", "deploy", "set"][..], manager.site_dir(), expected),
        (
            &["--site-dir", site, "app", "deploy", "set"],
            missing_site.path().to_owned(),
            expected,
        ),
        (
            &["app", "deploy", &equal_option, "set"],
            missing_site.path().to_owned(),
            expected,
        ),
        (
            &["app", "deploy", "set"],
            missing_site.path().to_owned(),
            "",
        ),
        (
            &["app", "deploy", "--site-dir", "relative", "set"],
            manager.site_dir(),
            "",
        ),
    ] {
        let result = dotc_completing(&address, words)
            .env("DOTCORE_SITE_DIR", environment_site)
            .output()
            .expect("complete");
        assert_eq!(result.status.code(), Some(0), "{words:?}");
        assert_eq!(text(&result.stderr), "", "{words:?}");
        assert_eq!(text(&result.stdout), candidates, "{words:?}");
    }

    let result = dotc_completing(
        "127.0.0.1:0",
        &["app", "deploy", "--manager", &address, "set"],
    )
    .env("DOTCORE_SITE_DIR", site)
    .output()
    .expect("complete at the selected manager");
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(text(&result.stderr), "");
    assert_eq!(text(&result.stdout), expected);
}

#[test]
fn application_commands_drive_a_simulated_deployment_through_pause_resume_and_teardown() {
    let manager = SimulatedManager::start();
    let id = manager
        .create_application("Round trip")
        .application_deployment_id;
    // The simulated runtime publishes the requested port and runs nothing to probe, so the
    // deployment is ready once its group runs.
    let settled = manager
        .wait_for(&id, "a current Ready state", is_ready)
        .expect("settled deployment");
    let endpoint = settled
        .state
        .and_then(|state| state.endpoint)
        .expect("published endpoint")
        .url;

    // The workspace supplies a host name through the environment, without a numeric override.
    let list = manager
        .dotc("application", &["list"])
        .env(
            "DOTCORE_MANAGEMENT_ADDR",
            format!("localhost:{}", manager.address().port()),
        )
        .output()
        .expect("list applications through the configured host name");
    assert_eq!(text(&list.stderr), "");
    assert_eq!(list.status.code(), Some(0));
    assert_eq!(text(&list.stdout), list_row(&id, "Ready"));

    let show = run(&manager, &["show", "Round trip"]);
    assert_eq!(text(&show.stderr), "");
    assert_eq!(show.status.code(), Some(0));
    assert_eq!(
        text(&show.stdout),
        shown(&[
            ("name", "Round trip"),
            ("id", &id),
            ("state", "Ready"),
            ("desired", "Present"),
            ("readiness", "Ready"),
            ("node", NODE_NAME),
            ("target", APPLICATION_TARGET_ID),
            ("target id", APPLICATION_TARGET_ID),
            ("application", APPLICATION_NAME),
            ("service web", "Running"),
            ("endpoint", &endpoint),
        ])
    );

    // The simulated runtime retains twelve numbered lines for the deployment's one service.
    let logs = run(&manager, &["logs", "Round trip", "--lines", "3"]);
    assert_eq!(text(&logs.stderr), "");
    assert_eq!(logs.status.code(), Some(0));
    let lines = text(&logs.stdout);
    let lines = lines.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 3, "{lines:?}");
    for (line, number) in lines.iter().zip(10..=12) {
        assert!(
            line.starts_with(&format!("simulated workload log line {number:03} owner="))
                && line.ends_with(" unit=web"),
            "{lines:?}"
        );
    }

    // The manager accepts resuming a present deployment as a no-op rather than rejecting it.
    let resumed = run(&manager, &["resume", "Round trip"]);
    assert_accepted(&resumed, "Resuming");
    assert_eq!(desired_state(&manager, &id), Some(Present));

    let paused = run(&manager, &["pause", "Round trip"]);
    assert_accepted(&paused, "Pausing");
    assert_eq!(desired_state(&manager, &id), Some(Paused));
    manager.wait_for(&id, "a current Paused state", |deployment| {
        is_current(deployment, ApplicationLifecycleState::Paused)
    });
    let list = run(&manager, &["list"]);
    assert_eq!(text(&list.stdout), list_row(&id, "Paused"));

    // Pausing again is accepted as well, and reports the settled state.
    let paused_again = run(&manager, &["pause", &id]);
    assert_accepted(&paused_again, "Pausing");

    let resumed = run(&manager, &["resume", &id]);
    assert_accepted(&resumed, "Resuming");
    assert_eq!(desired_state(&manager, &id), Some(Present));
    manager.wait_for(&id, "a current Ready state after resume", is_ready);

    let removed = run(&manager, &["teardown", "--yes", "Round trip"]);
    assert_accepted(&removed, "Tearing down");
    // The simulated runtime stops at once, so the manager may already have removed it here.
    assert!(matches!(
        desired_state(&manager, &id),
        None | Some(Teardown)
    ));
    manager.wait_for(&id, "removal", |deployment| deployment.is_none());

    let list = run(&manager, &["list"]);
    assert_eq!(list.status.code(), Some(0));
    assert_eq!(text(&list.stdout), "No application deployments\n");

    // A removed deployment is no longer listed, so the command stops before reaching the manager.
    let removed_again = run(&manager, &["teardown", "--yes", &id]);
    assert_eq!(removed_again.status.code(), Some(1));
    assert_eq!(text(&removed_again.stdout), "");
    assert_eq!(
        text(&removed_again.stderr),
        format!("no application deployment matches \"{id}\"; see `dotc application list`\n")
    );
}

#[test]
fn application_login_settings_are_independent_of_site_authentication() {
    for required in [true, false] {
        assert_application_login_settings(&SimulatedManager::start_with_authentication(required));
    }
}

fn assert_application_login_settings(manager: &SimulatedManager) {
    let deployed = run(
        manager,
        &[
            "deploy",
            SETTINGS_APPLICATION_ID,
            "--yes",
            "--wait",
            "--name",
            "Team chat",
            "--set",
            "require-login=true",
            "--set",
            "admin-password=s3cret-pass",
            "--set",
            "title=Team",
        ],
    );

    assert_eq!(
        deployed.status.code(),
        Some(0),
        "{}",
        text(&deployed.stderr)
    );
    // The site's identity allocator makes the first deployment ID deterministic.
    let id = "settings-fixture-ysw2p";
    assert_eq!(
        text(&deployed.stderr).lines().next(),
        Some(format!("Waiting for Team chat ({id}) on {NODE_NAME}").as_str())
    );
    let endpoint = manager
        .application(id)
        .and_then(|deployment| deployment.state)
        .and_then(|state| state.endpoint)
        .expect("published endpoint")
        .url;
    // How long the start took varies between runs; the line around it doesn't.
    let stdout = text(&deployed.stdout);
    assert!(
        stdout.starts_with("✔ Team chat is ready (")
            && stdout.ends_with(&format!(") · endpoint {endpoint}\n")),
        "{stdout}"
    );

    let show = run(manager, &["show", "Team chat"]);

    assert_eq!(text(&show.stderr), "");
    assert_eq!(show.status.code(), Some(0));
    assert_eq!(
        text(&show.stdout),
        format!(
            "Application deployment Team chat
  name         Team chat
  id           {id}
  state        Ready
  desired      Present
  readiness    Ready
  node         {NODE_NAME}
  target       {APPLICATION_TARGET_ID}
  target id    {APPLICATION_TARGET_ID}
  application  Settings fixture
  service web  Running
  endpoint     {endpoint}

Parameters
  Require login   true
  Admin email     admin@example.test
  Admin password  ********
  Title           Team
"
        )
    );
}

/// Asserts a lifecycle command succeeded and reported the progressive `verb` for the deployment.
fn assert_accepted(output: &Output, verb: &str) {
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), format!("✔ {verb} Round trip\n"));
    assert_eq!(text(&output.stderr), "");
}

/// Whether the manager's view shows `lifecycle` from a current observation.
fn is_current(
    deployment: Option<&ApplicationDeployment>,
    lifecycle: ApplicationLifecycleState,
) -> bool {
    deployment
        .and_then(|deployment| deployment.state.as_ref())
        .is_some_and(|state| state.lifecycle_state == lifecycle as i32 && !state.observation_stale)
}

/// Whether the manager currently reports the deployment as Ready.
fn is_ready(deployment: Option<&ApplicationDeployment>) -> bool {
    is_current(deployment, ApplicationLifecycleState::Ready)
}

fn desired_state(
    manager: &SimulatedManager,
    id: &str,
) -> Option<ApplicationDeploymentDesiredState> {
    manager.application(id).map(|deployment| {
        ApplicationDeploymentDesiredState::try_from(deployment.desired_state)
            .expect("known desired state")
    })
}

/// The table `application list` prints for the one deployment of the test.
fn list_row(id: &str, state: &str) -> String {
    let (name, id_width, state_width) = ("Round trip", id.len().max(2), state.len().max(5));
    let node_width = NODE_NAME.len().max(4);
    format!(
        "  {:<10}  {:<id_width$}  {:<state_width$}  {:<node_width$}  APPLICATION\n  {name}  {id}  {state:<state_width$}  {NODE_NAME:<node_width$}  {APPLICATION_NAME}\n",
        "NAME", "ID", "STATE", "NODE"
    )
}

/// The labeled facts `application show` prints for the deployment, padded as the terminal pads
/// them.
fn shown(facts: &[(&str, &str)]) -> String {
    let width = facts
        .iter()
        .map(|(label, _)| label.len())
        .max()
        .unwrap_or(0);
    let mut text = "Application deployment Round trip\n".to_owned();
    for (label, value) in facts {
        text.push_str(&format!("  {label:<width$}  {value}\n"));
    }
    text
}

/// Runs `dotc application <arguments>` against the manager without any terminal.
fn run(manager: &SimulatedManager, arguments: &[&str]) -> Output {
    manager
        .dotc("application", arguments)
        .output()
        .expect("run dotc application")
}

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}
