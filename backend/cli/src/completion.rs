//! Shell completion for `dotc`: commands, flags and fixed values from the command tree, plus the
//! IDs of deployments and catalog entries the running site manager knows.
//!
//! The shell runs `dotc` itself to complete a word, so the answer comes from the installed binary.
//! Names come from the manager at the default or environment address; when it can't answer
//! quickly, those arguments complete with nothing and the shell carries on.

use std::{future::Future, time::Duration};

use clap::{Command, ValueEnum};
use clap_complete::{
    CompleteEnv,
    engine::{ArgValueCandidates, CompletionCandidate},
};
use dotcore::composition::{DEFAULT_MANAGEMENT_ADDR, MANAGEMENT_ADDR_ENV};
use dotcore_domain::real_time;
use dotcore_node_hardware::MachineDescription;
use dotcore_proto::dotcore::{
    application::v1::ApplicationDeployment,
    catalog::v1::{ListApplicationsRequest, ListModelsRequest},
    model::v1::ModelDeployment,
};
use tokio::runtime::Builder;

use crate::{
    Cli,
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
    CompleteEnv::with_factory(completing_command)
        .completer("dotc")
        .complete();
}

/// The command tree with completion on the arguments clap can't complete alone: inference
/// choices, which a custom parser reads, and every argument that takes a deployment or a catalog
/// entry. Each is recognized by its value name, within its command group for names.
fn completing_command() -> Command {
    let mut command = with_names(Cli::parser(), EVERY_GROUP_NAMES);
    for (group, names) in [
        ("model", MODEL_NAMES),
        ("application", APPLICATION_NAMES),
        ("scheduler", SCHEDULER_NAMES),
    ] {
        command = command.mut_subcommand(group, |group| with_names(group, names));
    }
    command
}

/// The value names of one command group whose arguments complete with names, each with the read
/// that offers them.
type GroupNames = &'static [(&'static str, fn() -> Vec<CompletionCandidate>)];

const EVERY_GROUP_NAMES: GroupNames = &[("INFERENCE", inference_choices)];

const MODEL_NAMES: GroupNames = &[
    ("DEPLOYMENT", deployments::<ModelDeployment>),
    ("MODEL", catalog_models),
];

const APPLICATION_NAMES: GroupNames = &[
    ("DEPLOYMENT", deployments::<ApplicationDeployment>),
    ("APP", catalog_applications),
];

const SCHEDULER_NAMES: GroupNames = &[("DEPLOYMENT", deployments::<ModelDeployment>)];

/// Adds name completion to the arguments of `command` and its subcommands whose value name the
/// group lists.
fn with_names(command: Command, names: GroupNames) -> Command {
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
            Some((_, read)) => arg.add(ArgValueCandidates::new(*read)),
            None => arg,
        }
    });
    for subcommand in subcommands {
        command = command.mut_subcommand(subcommand, |subcommand| with_names(subcommand, names));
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
fn deployments<T: ManagedDeployment>() -> Vec<CompletionCandidate> {
    read_names(|manager| async move { list_deployments::<T>(&manager).await.ok() })
}

/// The IDs of the catalog models, each with its name.
fn catalog_models() -> Vec<CompletionCandidate> {
    read_names(|manager| async move {
        let response = manager.catalog().list_models(ListModelsRequest {}).await;
        response.ok().map(|response| response.into_inner().models)
    })
}

/// The IDs of the catalog applications, each with its name.
fn catalog_applications() -> Vec<CompletionCandidate> {
    read_names(|manager| async move {
        let response = manager
            .catalog()
            .list_applications(ListApplicationsRequest {})
            .await;
        response
            .ok()
            .map(|response| response.into_inner().applications)
    })
}

/// Reads objects from the manager within the time limit and offers their IDs, with each name as
/// the help the shell shows beside it. Any failure offers nothing, silently: stdout belongs to the
/// shell and stderr would garble the prompt.
fn read_names<R, F, T>(read: R) -> Vec<CompletionCandidate>
where
    R: FnOnce(Manager) -> F,
    F: Future<Output = Option<Vec<T>>>,
    T: Referable,
{
    let address = std::env::var(MANAGEMENT_ADDR_ENV)
        .unwrap_or_else(|_| DEFAULT_MANAGEMENT_ADDR.to_owned())
        .parse::<ManagerAddress>();
    let (Ok(address), Ok(runtime)) = (address, Builder::new_current_thread().enable_all().build())
    else {
        return Vec::new();
    };
    let objects = runtime.block_on(real_time::bound(NAME_READ_LIMIT, async {
        let manager = Manager::connect(&address).await.ok()?;
        read(manager).await
    }));
    objects
        .ok()
        .flatten()
        .unwrap_or_default()
        .iter()
        .map(|object| {
            CompletionCandidate::new(object.id()).help(Some(object.name().to_owned().into()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use clap_complete::engine::complete;

    use super::completing_command;

    /// The values offered for the last of `words` after `dotc`.
    fn offered(words: &[&str]) -> Vec<String> {
        let arguments = std::iter::once("dotc")
            .chain(words.iter().copied())
            .map(OsString::from)
            .collect::<Vec<_>>();
        complete(&mut completing_command(), arguments, words.len(), None)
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
}
