//! The agent skill printed by `dotc --skill`, and the guides of the command groups.
//!
//! The skill is a Markdown document: frontmatter naming the skill, a static guide to the
//! conventions every command shares, and the list of every command generated from the command
//! tree, so the list always matches the binary an agent runs. A command group with a workflow to
//! explain has its own guide, printed by that group's `--skill` and marked in the skill's list, so
//! the skill stays an index and an agent reads a group's guide only when it uses the group.

use anyhow::Result;

use crate::output;

const GUIDE: &str = include_str!("guide.md");

const DESCRIPTION: &str = "Manage a Dotcore site from the terminal. Inspect and control model and \
    application deployments, nodes and sites, and check this machine's hardware. Use when the \
    user asks to deploy, list, pause, resume, inspect or remove Dotcore models or apps, or to \
    run or debug Dotcore itself.";

const COMPATIBILITY: &str =
    "Requires dotc on PATH and, for site commands, a running Dotcore manager.";

const FLAGS_HINT: &str = "Run `dotc <command> --help` for flags.\n";

/// The command groups that have an agent guide, keyed by their canonical command name.
pub(crate) const GROUP_GUIDES: &[GroupGuide] = &[
    GroupGuide {
        group: "model",
        text: include_str!("model.md"),
    },
    GroupGuide {
        group: "application",
        text: include_str!("application.md"),
    },
    GroupGuide {
        group: "share",
        text: include_str!("share.md"),
    },
];

/// The agent guide of one command group: how to use the group's commands together.
#[derive(Debug)]
pub(crate) struct GroupGuide {
    /// The group's canonical command name.
    pub(crate) group: &'static str,
    text: &'static str,
}

/// Prints the skill for `root` on stdout, as raw Markdown whatever the terminal.
pub(crate) fn print(root: &clap::Command) -> Result<()> {
    output::write_text(&render(root))
}

/// Prints the guide of one command group of `root` on stdout, as raw Markdown whatever the
/// terminal.
pub(crate) fn print_group(root: &clap::Command, guide: &GroupGuide) -> Result<()> {
    output::write_text(&render_group(root, guide))
}

/// The guide of the command group named `group`, if it has one.
pub(crate) fn group_guide(group: &str) -> Option<&'static GroupGuide> {
    GROUP_GUIDES.iter().find(|guide| guide.group == group)
}

/// Renders the complete skill document for the command tree `root`.
fn render(root: &clap::Command) -> String {
    let mut root = root.clone();
    root.build();
    format!(
        "---\nname: dotc\ndescription: {DESCRIPTION}\ncompatibility: {COMPATIBILITY}\nmetadata:\n  version: \"{}\"\n---\n{GUIDE}\n## Commands\n\n{}",
        env!("CARGO_PKG_VERSION"),
        render_commands(&root, GROUP_GUIDES)
    )
}

/// Renders a group's guide followed by the group's commands.
fn render_group(root: &clap::Command, guide: &GroupGuide) -> String {
    let mut root = root.clone();
    root.build();
    let mut entries = Vec::new();
    if let Some(group) = root.find_subcommand(guide.group) {
        collect_leaves(group, "dotc", &mut entries);
    }
    format!(
        "{}\n## Commands\n\n{}\n{FLAGS_HINT}",
        guide.text,
        render_entries(&entries, widest(&entries))
    )
}

/// Renders the visible leaf commands grouped by top-level command, one `dotc <path> <arguments>`
/// line each with its one-line description, padded to the widest entry. The header of a group
/// with a guide says how to print it.
fn render_commands(root: &clap::Command, guides: &[GroupGuide]) -> String {
    let mut groups: Vec<(&str, Vec<(String, String)>)> = Vec::new();
    for group in visible_subcommands(root) {
        let mut entries = Vec::new();
        collect_leaves(group, "dotc", &mut entries);
        groups.push((group.get_name(), entries));
    }
    let width = groups
        .iter()
        .map(|(_, entries)| widest(entries))
        .max()
        .unwrap_or(0);

    let mut text = String::new();
    for (name, entries) in &groups {
        let marker = if guides.iter().any(|guide| guide.group == *name) {
            format!(" (guide: dotc {name} --skill)")
        } else {
            String::new()
        };
        text.push_str(&format!("--- {name} ---{marker}\n"));
        text.push_str(&render_entries(entries, width));
        text.push('\n');
    }
    text.push_str(FLAGS_HINT);
    text
}

/// Renders one line per command, its usage padded to `width` then its description.
fn render_entries(entries: &[(String, String)], width: usize) -> String {
    entries
        .iter()
        .map(|(usage, about)| format!("{usage:<width$}  # {about}\n"))
        .collect()
}

/// The length of the longest usage among `entries`.
fn widest(entries: &[(String, String)]) -> usize {
    entries
        .iter()
        .map(|(usage, _)| usage.len())
        .max()
        .unwrap_or(0)
}

/// Adds `command` or, for a group, its leaves in declaration order.
fn collect_leaves(command: &clap::Command, path: &str, entries: &mut Vec<(String, String)>) {
    let path = format!("{path} {}", command.get_name());
    let mut children = visible_subcommands(command).peekable();
    if children.peek().is_none() {
        entries.push((usage(command, &path), about(command)));
        return;
    }
    for child in children {
        collect_leaves(child, &path, entries);
    }
}

/// The subcommands a reader can use: not hidden and not the generated `help`.
fn visible_subcommands(command: &clap::Command) -> impl Iterator<Item = &clap::Command> {
    command
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set() && subcommand.get_name() != "help")
}

/// The path followed by the command's positional arguments, required ones in angle brackets.
fn usage(command: &clap::Command, path: &str) -> String {
    let mut usage = path.to_string();
    for positional in command.get_positionals().filter(|arg| !arg.is_hide_set()) {
        let name = positional
            .get_value_names()
            .and_then(|names| names.first())
            .map_or_else(
                || positional.get_id().as_str().to_uppercase(),
                |n| n.to_string(),
            );
        let dots = if is_repeated(positional) { "..." } else { "" };
        if positional.is_required_set() {
            usage.push_str(&format!(" <{name}>{dots}"));
        } else {
            usage.push_str(&format!(" [{name}]{dots}"));
        }
    }
    usage
}

/// Reports whether the argument takes several values.
fn is_repeated(arg: &clap::Arg) -> bool {
    matches!(arg.get_action(), clap::ArgAction::Append)
        || arg.get_num_args().is_some_and(|n| n.max_values() > 1)
}

/// The first paragraph of the command's description collapsed onto one line.
fn about(command: &clap::Command) -> String {
    command
        .get_about()
        .map(|about| {
            let text = about.to_string();
            let paragraph = text.split("\n\n").next().unwrap_or_default();
            paragraph.split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use clap::{Arg, Command};

    use super::{GroupGuide, render_commands, render_group};

    const GUIDES: &[GroupGuide] = &[GroupGuide {
        group: "model",
        text: "# Models\n\nDeploy with care.\n",
    }];

    #[test]
    fn commands_are_grouped_padded_and_skip_hidden_and_help() {
        let mut root = sample_tree();
        root.build();

        assert_eq!(
            render_commands(&root, GUIDES),
            "\
--- model --- (guide: dotc model --skill)
dotc model list                  # List models
dotc model show <MODEL>          # Show one model

--- dev ---
dotc dev workload launch [NAME]  # Launch a workload

--- gc ---
dotc gc                          # Clean up

Run `dotc <command> --help` for flags.
"
        );
    }

    #[test]
    fn a_group_guide_is_followed_by_the_group_commands_padded_within_the_group() {
        assert_eq!(
            render_group(&sample_tree(), &GUIDES[0]),
            "\
# Models

Deploy with care.

## Commands

dotc model list          # List models
dotc model show <MODEL>  # Show one model

Run `dotc <command> --help` for flags.
"
        );
    }

    fn sample_tree() -> Command {
        Command::new("dotc")
            .subcommand(
                Command::new("model")
                    .about("Group about is not listed")
                    .subcommand(Command::new("list").about("List models"))
                    .subcommand(
                        Command::new("show")
                            .about("Show one model\n\nLong text")
                            .arg(Arg::new("model").required(true)),
                    )
                    .subcommand(Command::new("old").about("Hidden").hide(true)),
            )
            .subcommand(
                Command::new("dev").subcommand(
                    Command::new("workload").subcommand(
                        Command::new("launch")
                            .about("Launch a workload")
                            .arg(Arg::new("name")),
                    ),
                ),
            )
            .subcommand(Command::new("gc").about("Clean up"))
            .subcommand(Command::new("secret").about("Secret").hide(true))
    }
}
