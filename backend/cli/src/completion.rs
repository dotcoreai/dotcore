//! Shell completion for the command-line interface.
//!
//! The shell asks the installed binary for commands, flags and values. Deployment and catalog
//! names come from the selected site manager. If the manager can't answer quickly, the shell
//! gets no names and carries on without a diagnostic.

use std::{ffi::OsString, future::Future, path::PathBuf, time::Duration};

use clap::{Command, ValueEnum};
use clap_complete::{
    CompleteEnv,
    engine::{ArgValueCandidates, CompletionCandidate},
};
use dotcore_domain::real_time;
use dotcore_node_hardware::MachineDescription;
use dotcore_proto::dotcore::{
    application::v1::ApplicationDeployment,
    catalog::v1::{ListApplicationsRequest, ListModelsRequest},
    model::v1::ModelDeployment,
};
use tokio::runtime::Builder;

use crate::{
    Cli, RootPathArgs,
    management::{ManagedDeployment, Manager, ManagerAddress, list_deployments},
    reference::Referable,
    site::InferenceChoice,
};

/// The longest a completion waits on the manager for names. The shell is blocked meanwhile, so a
/// manager that is down or slow must not hold it longer than a keystroke's patience.
const NAME_READ_LIMIT: Duration = Duration::from_secs(1);

/// Answers the shell and exits when the process was started to complete a word or to print the
/// shell's registration script; returns otherwise. Runs before anything else writes to stdout,
/// which carries the answer.
pub fn complete_shell_request() {
    CompleteEnv::with_factory(|| {
        // CompleteEnv uses the words after the first separator as the command line to complete.
        let words = std::env::args_os()
            .skip(1)
            .skip_while(|word| word != "--")
            .skip(1)
            .collect::<Vec<_>>();
        completing_command(&words)
    })
    .completer("dotc")
    .complete();
}

/// The command tree with completion on the arguments clap can't complete alone: inference
/// choices, which a custom parser reads, and every argument that takes a deployment or a catalog
/// entry. Each is recognized by its value name, within its command group for names.
fn completing_command(words: &[OsString]) -> Command {
    let command = Cli::parser();
    let manager = CompletionManager::from_words(&command, words);
    let mut command = with_names(command, EVERY_GROUP_NAMES, &manager);
    for (group, names) in [
        ("model", MODEL_NAMES),
        ("application", APPLICATION_NAMES),
        ("scheduler", SCHEDULER_NAMES),
        ("api-key", API_KEY_NAMES),
    ] {
        command = command.mut_subcommand(group, |group| with_names(group, names, &manager));
    }
    command
}

/// The value names of one command group whose arguments complete with names, each with the read
/// that offers them.
type GroupNames = &'static [(&'static str, NameRead)];
type NameRead = fn(&CompletionManager) -> Vec<CompletionCandidate>;

const EVERY_GROUP_NAMES: GroupNames = &[("INFERENCE", |_| inference_choices())];

const MODEL_NAMES: GroupNames = &[
    ("DEPLOYMENT", deployments::<ModelDeployment>),
    ("MODEL", catalog_models),
];

const APPLICATION_NAMES: GroupNames = &[
    ("DEPLOYMENT", deployments::<ApplicationDeployment>),
    ("APP", catalog_applications),
];

const SCHEDULER_NAMES: GroupNames = &[("DEPLOYMENT", deployments::<ModelDeployment>)];

const API_KEY_NAMES: GroupNames = &[("API_KEY_ID", api_keys)];

/// Adds name completion to the arguments of `command` and its subcommands whose value name the
/// group lists.
fn with_names(command: Command, names: GroupNames, manager: &CompletionManager) -> Command {
    let subcommands = command
        .get_subcommands()
        .map(|subcommand| subcommand.get_name().to_owned())
        .collect::<Vec<_>>();
    let mut command = command.mut_args(|arg| {
        let candidates = arg.get_value_names().and_then(|values| {
            names
                .iter()
                .find(|(value_name, _)| values.first().is_some_and(|value| value == value_name))
        });
        match candidates {
            Some((_, read)) => {
                let manager = manager.clone();
                arg.add(ArgValueCandidates::new(move || read(&manager)))
            }
            None => arg,
        }
    });
    for subcommand in subcommands {
        command = command.mut_subcommand(subcommand, |subcommand| {
            with_names(subcommand, names, manager)
        });
    }
    command
}

/// The inference choices, with each simulated machine as `simulated:<name>`.
fn inference_choices() -> Vec<CompletionCandidate> {
    let choices = InferenceChoice::value_variants()
        .iter()
        .filter_map(|choice| {
            let value = choice.to_possible_value()?;
            Some(CompletionCandidate::new(value.get_name()).help(value.get_help().cloned()))
        });
    let simulated = MachineDescription::simulated_choices()
        .into_iter()
        .map(|choice| {
            CompletionCandidate::new(format!("simulated:{}", choice.name))
                .help(Some(choice.summary.into()))
        });
    choices.chain(simulated).collect()
}

/// The IDs of the deployments of one kind, each with its name.
fn deployments<T: ManagedDeployment>(target: &CompletionManager) -> Vec<CompletionCandidate> {
    target.read_names(|manager| async move { list_deployments::<T>(&manager).await.ok() })
}

/// The IDs of the catalog models, each with its name.
fn catalog_models(target: &CompletionManager) -> Vec<CompletionCandidate> {
    target.read_names(|manager| async move {
        let response = manager.catalog().list_models(ListModelsRequest {}).await;
        response.ok().map(|response| response.into_inner().models)
    })
}

/// The stable IDs of API keys, each with its display name.
fn api_keys(target: &CompletionManager) -> Vec<CompletionCandidate> {
    target.read_names(|manager| async move {
        let response = crate::api_key::list_keys(&manager).await.ok()?;
        Some(response.keys)
    })
}

/// The IDs of the catalog applications, each with its name.
fn catalog_applications(target: &CompletionManager) -> Vec<CompletionCandidate> {
    target.read_names(|manager| async move {
        let response = manager
            .catalog()
            .list_applications(ListApplicationsRequest {})
            .await;
        response
            .ok()
            .map(|response| response.into_inner().applications)
    })
}

/// The manager and site options for the command line being completed.
#[derive(Clone, Default)]
struct CompletionManager {
    address: Option<ManagerAddress>,
    paths: RootPathArgs,
}

impl CompletionManager {
    fn from_words(command: &Command, words: &[OsString]) -> Self {
        if words.is_empty() {
            return Self::default();
        }
        // Use the same options and defaults as execution without requiring a complete command.
        let Ok(matches) = command
            .clone()
            .ignore_errors(true)
            .try_get_matches_from(words)
        else {
            return Self::default();
        };
        let address = std::iter::successors(Some(&matches), |matches| {
            matches.subcommand().map(|(_, matches)| matches)
        })
        .find_map(|matches| {
            matches
                .try_get_one::<ManagerAddress>("manager")
                .ok()
                .flatten()
                .cloned()
        });
        Self {
            address,
            paths: RootPathArgs {
                site_dir: matches.get_one::<PathBuf>("site_dir").cloned(),
                ..RootPathArgs::default()
            },
        }
    }

    /// Offers IDs and their display names. Errors must not print over the shell prompt.
    fn read_names<R, F, T>(&self, read: R) -> Vec<CompletionCandidate>
    where
        R: FnOnce(Manager) -> F,
        F: Future<Output = Option<Vec<T>>>,
        T: Referable,
    {
        let Some(address) = &self.address else {
            return Vec::new();
        };
        let site_dir = match self.paths.site_dir() {
            Ok(site_dir) => Some(site_dir),
            Err(_) if self.paths.site_dir.is_none() => None,
            Err(_) => return Vec::new(),
        };
        bounded_name_read(async {
            let manager = Manager::connect_for_site(address, site_dir.as_deref())
                .await
                .ok()?;
            read(manager).await
        })
        .unwrap_or_default()
        .iter()
        .map(|object| {
            CompletionCandidate::new(object.id()).help(Some(object.name().to_owned().into()))
        })
        .collect()
    }
}

fn bounded_name_read<T>(read: impl Future<Output = Option<T>>) -> Option<T> {
    let runtime = Builder::new_current_thread().enable_all().build().ok()?;
    let result = runtime.block_on(real_time::bound(NAME_READ_LIMIT, read));
    // Resolving a manager or reading a credential can leave a blocking task behind. Dropping
    // the runtime would wait for that task even after the completion deadline has passed.
    runtime.shutdown_background();
    result.ok().flatten()
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, sync::mpsc, thread, time::Duration};

    use clap_complete::engine::complete;

    use super::{Cli, CompletionManager, bounded_name_read, completing_command};

    /// The values offered for the last of `words` after `dotc`.
    fn offered(words: &[&str]) -> Vec<String> {
        let arguments = std::iter::once("dotc")
            .chain(words.iter().copied())
            .map(OsString::from)
            .collect::<Vec<_>>();
        let mut command = completing_command(&arguments);
        complete(&mut command, arguments, words.len(), None)
            .expect("complete")
            .iter()
            .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn commands_flags_and_fixed_values_complete_from_the_command_tree() {
        assert_eq!(offered(&["mo"]), ["model"]);
        assert_eq!(offered(&["model", "dep"]), ["deploy"]);
        assert_eq!(offered(&["model", "--sk"]), ["--skill"]);
        assert_eq!(offered(&["model", "show", "--ya"]), ["--yaml"]);
        assert_eq!(offered(&["code", "co"]), ["codex"]);
        assert_eq!(
            offered(&["site", "init", "--applications", ""]),
            ["simulated", "docker", "none"]
        );
    }

    #[test]
    fn inference_completes_with_its_choices_and_the_simulated_machines() {
        let choices = offered(&["node", "join", "--inference", ""]);

        assert_eq!(choices[..4], ["simulated", "nvidia", "apple", "none"]);
        assert!(
            choices.contains(&"simulated:gb10".to_owned()),
            "{choices:?}"
        );
        assert_eq!(offered(&["site", "init", "--inference", "nv"]), ["nvidia"]);
    }

    #[test]
    fn site_and_manager_options_parse_without_the_required_deployment_argument() {
        let words = [
            "dotc",
            "model",
            "show",
            "--manager",
            "localhost:50051",
            "--site-dir=/fixture",
        ]
        .map(OsString::from);
        let manager = CompletionManager::from_words(&Cli::parser(), &words);

        assert_eq!(
            manager.address.expect("selected manager").to_string(),
            "http://localhost:50051"
        );
        assert_eq!(
            manager.paths.site_dir.as_deref(),
            Some(std::path::Path::new("/fixture"))
        );
    }

    #[test]
    fn a_timed_out_name_read_does_not_wait_for_blocking_work_at_shutdown() {
        thread::scope(|scope| {
            let (started, entered) = mpsc::channel();
            let (release, blocked) = mpsc::channel();
            let (finished, exited) = mpsc::channel();
            scope.spawn(move || {
                let candidates = bounded_name_read(async {
                    tokio::task::spawn_blocking(move || {
                        started.send(()).expect("signal that the task started");
                        blocked.recv().expect("release the blocked task");
                        "candidate"
                    })
                    .await
                    .ok()
                });
                finished
                    .send(candidates)
                    .expect("send the completion result");
            });

            let test_deadline = Duration::from_secs(10);
            entered.recv_timeout(test_deadline).expect("task started");
            let outcome = exited.recv_timeout(test_deadline);
            let _ = release.send(());
            assert_eq!(
                outcome,
                Ok(None),
                "completion must finish before the blocked task"
            );
        });
    }
}
