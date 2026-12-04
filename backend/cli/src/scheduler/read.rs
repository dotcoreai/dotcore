//! Shows the scheduling rules of the running site: a table of every rule, or one rule with the
//! live status of each targeted model deployment.
//!
//! The commands print tables and labeled values, on the terminal or as plain text without one.
//! Asked for YAML, they print the rule views as the manager returns them.

use clap::Args;
use dotcore_proto::dotcore::scheduling::v1::SchedulingRuleView;

use super::{
    find_rule, list_rules, load_deployment_names,
    projection::{
        DeploymentNames, RuleDocument, RuleListDocument, background_wake_label, idle_of,
        idle_time_label, kind_label, member_state, pauses_at_label, target_names,
    },
};
use crate::{
    management::{ManagerArgs, single_line},
    output::{OutputFormat, present, write_yaml},
    terminal::Message,
};

/// Arguments for listing scheduling rules.
#[derive(Debug, Args)]
pub(super) struct RuleListArgs {
    #[command(flatten)]
    manager: ManagerArgs,
}

/// Arguments selecting the scheduling rule to show.
#[derive(Debug, Args)]
pub(super) struct RuleShowArgs {
    /// Name or ID of the scheduling rule.
    #[arg(value_name = "RULE")]
    reference: String,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Lists the rules as YAML when asked, else as a table.
pub(super) async fn rule_list(arguments: RuleListArgs, format: OutputFormat) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let views = list_rules(&manager).await?;
    let names = load_deployment_names(&manager).await;

    if format == OutputFormat::Yaml {
        return write_yaml(&RuleListDocument::new(views, &names));
    }

    if views.is_empty() {
        return present(&[Message::Info("No scheduling rules".to_owned())]);
    }
    present(&[table(&views, &names)])
}

/// Shows one rule as YAML when asked, else as labeled values and a table of its targets.
pub(super) async fn rule_show(arguments: RuleShowArgs, format: OutputFormat) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let view = find_rule(&manager, &arguments.reference).await?;
    let names = load_deployment_names(&manager).await;

    if format == OutputFormat::Yaml {
        return write_yaml(&RuleDocument::new(view, &names));
    }

    let Some(rule) = view.rule.as_ref() else {
        anyhow::bail!("the manager returned a scheduling rule without its declaration");
    };
    let mut details = vec![
        ("name".to_owned(), single_line(&rule.display_name)),
        ("id".to_owned(), single_line(&rule.scheduling_rule_id)),
        ("kind".to_owned(), kind_label(rule).to_owned()),
        ("generation".to_owned(), rule.generation.to_string()),
    ];
    if let Some(label) = background_wake_label(rule) {
        details.push(("background wake".to_owned(), label.to_owned()));
    } else {
        let idle = idle_of(rule);
        details.push((
            "idle time".to_owned(),
            idle_time_or_never(&idle_time_label(idle)),
        ));
        details.push((
            "wake on request".to_owned(),
            yes_no(idle.is_some_and(|idle| idle.wake_on_request)),
        ));
    }
    let mut messages = vec![
        Message::Heading(format!(
            "Scheduling rule {}",
            single_line(&rule.display_name)
        )),
        Message::KeyValues(details),
    ];
    if !view.members.is_empty() {
        messages.push(members_table(&view, &names));
    }
    present(&messages)
}

/// Builds the rules table, header first.
fn table(views: &[SchedulingRuleView], names: &DeploymentNames) -> Message {
    let rows = views
        .iter()
        .filter_map(|view| view.rule.as_ref())
        .map(|rule| {
            let idle = idle_of(rule);
            let dash = || "-".to_owned();
            vec![
                single_line(&rule.display_name),
                single_line(&rule.scheduling_rule_id),
                kind_label(rule).to_owned(),
                idle.map_or_else(dash, |idle| {
                    idle_time_or_never(&idle_time_label(Some(idle)))
                }),
                // Swap group members always wake on request.
                idle.map_or_else(|| "yes".to_owned(), |idle| yes_no(idle.wake_on_request)),
                background_wake_label(rule).map_or_else(dash, str::to_owned),
                target_names(rule, names),
            ]
        })
        .collect();

    Message::Table {
        header: [
            "NAME",
            "ID",
            "KIND",
            "IDLE TIME",
            "WAKE",
            "BACKGROUND",
            "MODELS",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        rows,
    }
}

/// Builds the table of each target's live status, header first.
fn members_table(view: &SchedulingRuleView, names: &DeploymentNames) -> Message {
    let rows = view
        .members
        .iter()
        .map(|member| {
            let pauses_at = pauses_at_label(member);
            vec![
                single_line(names.display(&member.model_deployment_id)),
                member_state(member).to_owned(),
                member.waiting_requests.to_string(),
                if pauses_at.is_empty() {
                    "-".to_owned()
                } else {
                    pauses_at
                },
            ]
        })
        .collect();

    Message::Table {
        header: ["MODEL", "STATE", "WAITING", "PAUSES AT"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        rows,
    }
}

/// The idle time, or `never` for a rule that does not pause.
fn idle_time_or_never(label: &str) -> String {
    if label.is_empty() { "never" } else { label }.to_owned()
}

fn yes_no(value: bool) -> String {
    if value { "yes" } else { "no" }.to_owned()
}
