//! Creates, edits and deletes scheduling rules, and reports what the manager accepted.
//!
//! Model deployments are named by id or name and sent by id. An edit reads the rule, applies the
//! given changes and sends the whole replacement with the generation it read, so the manager
//! refuses it when someone changed the rule in between. A delete asks on the terminal first and
//! cancels by default; without a terminal, or asked for YAML, it needs explicit consent.

use clap::{ArgGroup, Args, ValueEnum};
use dotcore_proto::{
    dotcore::{
        model::v1::ModelDeployment,
        scheduling::v1::{
            CreateSchedulingRuleRequest, DeleteSchedulingRuleRequest, IdleRule,
            ReplaceSchedulingRuleRequest, SchedulingRule, SchedulingRuleView,
            SwapGroupBackgroundWake, SwapGroupRule, create_scheduling_rule_request,
            replace_scheduling_rule_request, scheduling_rule::Kind,
        },
    },
    google::protobuf::Duration as ProtoDuration,
};

use super::{
    find_rule, load_deployment_names,
    projection::{RuleDocument, parse_idle_time},
};
use crate::{
    management::{
        DeploymentGroup, Manager, ManagerArgs, call_failed, list_deployments, single_line,
    },
    output::{OutputFormat, present, require_consent, write_yaml},
    reference::{ReferenceKind, resolve},
    terminal::{ConfirmPrompt, Message, PromptError, open_terminal},
};

/// What kind of rule to create.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(super) enum RuleKindArg {
    /// Pause deployments after an idle time and wake them on request.
    #[default]
    Idle,

    /// Let deployments that share memory take turns: waking one pauses others to make room.
    SwapGroup,
}

/// How far a wake that no request waits for may go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(super) enum BackgroundWakeArg {
    /// Wake the deployment only if it fits without pausing another.
    IfFits,

    /// Wake the deployment and pause others to make room.
    Swap,
}

impl BackgroundWakeArg {
    fn proto(self) -> SwapGroupBackgroundWake {
        match self {
            Self::IfFits => SwapGroupBackgroundWake::Unspecified,
            Self::Swap => SwapGroupBackgroundWake::Swap,
        }
    }
}

/// Arguments for creating a rule.
#[derive(Debug, Args)]
pub(super) struct RuleCreateArgs {
    /// Display name of the rule.
    #[arg(value_name = "NAME")]
    name: String,

    /// Kind of rule to create.
    #[arg(long, value_enum, default_value_t)]
    kind: RuleKindArg,

    /// Model deployment the rule targets, by name or ID; repeat for several.
    #[arg(long = "model", value_name = "DEPLOYMENT", required = true)]
    models: Vec<String>,

    /// Pause the deployments after this much idle time, such as 30m or 1h30m. Without it the
    /// rule never pauses.
    #[arg(long, value_name = "TIME", value_parser = parse_idle_time)]
    idle_after: Option<ProtoDuration>,

    /// Wake a paused deployment when a request for it arrives.
    #[arg(long)]
    wake_on_request: bool,

    /// Swap groups only: what a wake that no request waits for may do. Defaults to if-fits.
    #[arg(long, value_enum, value_name = "MODE")]
    background_wake: Option<BackgroundWakeArg>,

    #[command(flatten)]
    manager: ManagerArgs,
}

impl RuleCreateArgs {
    /// Reports settings that do not belong to the chosen kind.
    pub(super) fn contract_error(&self) -> Option<&'static str> {
        match self.kind {
            RuleKindArg::Idle if self.background_wake.is_some() => {
                Some("--background-wake only applies to --kind swap-group")
            }
            RuleKindArg::SwapGroup if self.idle_after.is_some() || self.wake_on_request => {
                Some("--idle-after and --wake-on-request only apply to --kind idle")
            }
            _ => None,
        }
    }
}

/// Arguments for changing a rule; at least one change is required.
#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("change")
        .required(true)
        .multiple(true)
        .args(["name", "models", "idle_after", "never_pause", "wake_on_request", "no_wake_on_request", "background_wake"])
))]
pub(super) struct RuleEditArgs {
    /// Name or ID of the scheduling rule.
    #[arg(value_name = "RULE")]
    reference: String,

    /// New display name.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,

    /// Replace the targets with these model deployments, by name or ID; repeat for several.
    #[arg(long = "model", value_name = "DEPLOYMENT")]
    models: Vec<String>,

    /// Pause the deployments after this much idle time, such as 30m or 1h30m.
    #[arg(long, value_name = "TIME", value_parser = parse_idle_time)]
    idle_after: Option<ProtoDuration>,

    /// Stop pausing idle deployments.
    #[arg(long, conflicts_with = "idle_after")]
    never_pause: bool,

    /// Wake a paused deployment when a request for it arrives.
    #[arg(long)]
    wake_on_request: bool,

    /// Stop waking paused deployments on request.
    #[arg(long, conflicts_with = "wake_on_request")]
    no_wake_on_request: bool,

    /// Swap groups only: what a wake that no request waits for may do.
    #[arg(long, value_enum, value_name = "MODE")]
    background_wake: Option<BackgroundWakeArg>,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Arguments selecting the rule to delete.
#[derive(Debug, Args)]
pub(super) struct RuleDeleteArgs {
    /// Name or ID of the scheduling rule.
    #[arg(value_name = "RULE")]
    reference: String,

    /// Delete without asking for confirmation.
    #[arg(long)]
    yes: bool,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Creates a rule of the chosen kind and reports it.
pub(super) async fn rule_create(
    arguments: RuleCreateArgs,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let model_deployment_ids = resolve_targets(&manager, &arguments.models).await?;
    let action = format!("create rule {}", single_line(&arguments.name));

    let created = manager
        .scheduling()
        .create_scheduling_rule(CreateSchedulingRuleRequest {
            display_name: arguments.name,
            model_deployment_ids,
            kind: Some(match arguments.kind {
                RuleKindArg::Idle => create_scheduling_rule_request::Kind::Idle(IdleRule {
                    pause_after_idle: arguments.idle_after,
                    wake_on_request: arguments.wake_on_request,
                }),
                RuleKindArg::SwapGroup => {
                    create_scheduling_rule_request::Kind::SwapGroup(SwapGroupRule {
                        background_wake: arguments
                            .background_wake
                            .map_or(SwapGroupBackgroundWake::Unspecified, |wake| wake.proto())
                            as i32,
                    })
                }
            }),
        })
        .await
        .map_err(call_failed(DeploymentGroup::Rule, action))?
        .into_inner()
        .rule;
    report("Created", created, &manager, format).await
}

/// Replaces the changed parts of a rule at the generation it read and reports it.
pub(super) async fn rule_edit(arguments: RuleEditArgs, format: OutputFormat) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let view = find_rule(&manager, &arguments.reference).await?;
    let Some(rule) = view.rule else {
        anyhow::bail!("the manager returned a scheduling rule without its declaration");
    };
    let kind = edited_kind(&rule, &arguments)?;

    let model_deployment_ids = if arguments.models.is_empty() {
        rule.model_deployment_ids.clone()
    } else {
        resolve_targets(&manager, &arguments.models).await?
    };
    let action = format!("change rule {}", single_line(&rule.display_name));

    let replaced = manager
        .scheduling()
        .replace_scheduling_rule(ReplaceSchedulingRuleRequest {
            scheduling_rule_id: rule.scheduling_rule_id.clone(),
            expected_generation: rule.generation,
            display_name: arguments.name.unwrap_or_else(|| rule.display_name.clone()),
            model_deployment_ids,
            kind: Some(kind),
        })
        .await
        .map_err(call_failed(DeploymentGroup::Rule, action))?
        .into_inner()
        .rule;
    report("Updated", replaced, &manager, format).await
}

/// The rule's own kind with the given settings applied. A rule's kind never changes, so settings
/// of another kind are refused.
fn edited_kind(
    rule: &SchedulingRule,
    arguments: &RuleEditArgs,
) -> anyhow::Result<replace_scheduling_rule_request::Kind> {
    let name = single_line(&rule.display_name);
    match rule.kind.as_ref() {
        Some(Kind::Idle(idle)) => {
            if arguments.background_wake.is_some() {
                anyhow::bail!(
                    "rule {name} is an idle rule; --background-wake only applies to swap groups"
                );
            }
            let pause_after_idle = if arguments.never_pause {
                None
            } else {
                arguments.idle_after.or(idle.pause_after_idle)
            };
            let wake_on_request = if arguments.no_wake_on_request {
                false
            } else {
                arguments.wake_on_request || idle.wake_on_request
            };
            Ok(replace_scheduling_rule_request::Kind::Idle(IdleRule {
                pause_after_idle,
                wake_on_request,
            }))
        }
        Some(Kind::SwapGroup(group)) => {
            if arguments.idle_after.is_some()
                || arguments.never_pause
                || arguments.wake_on_request
                || arguments.no_wake_on_request
            {
                anyhow::bail!(
                    "rule {name} is a swap group; the idle and wake-on-request settings only apply to idle rules"
                );
            }
            let background_wake = arguments
                .background_wake
                .map_or(group.background_wake, |wake| wake.proto() as i32);
            Ok(replace_scheduling_rule_request::Kind::SwapGroup(
                SwapGroupRule { background_wake },
            ))
        }
        None => anyhow::bail!(
            "scheduling rule {name} has a kind this dotc can't edit; use a newer dotc"
        ),
    }
}

/// Deletes a rule at the generation it read, after the operator confirms or with `--yes`.
pub(super) async fn rule_delete(
    arguments: RuleDeleteArgs,
    format: OutputFormat,
) -> anyhow::Result<()> {
    require_consent(
        arguments.yes,
        format,
        "deleting a scheduling rule needs a terminal; run in a terminal or pass --yes to delete it without confirmation",
        "deleting a scheduling rule needs confirmation, which --yaml never asks for; pass --yes to delete it",
    )?;

    let manager = arguments.manager.connect().await?;
    let view = find_rule(&manager, &arguments.reference).await?;
    let Some(rule) = view.rule.as_ref() else {
        anyhow::bail!("the manager returned a scheduling rule without its declaration");
    };
    let name = single_line(&rule.display_name);
    if !arguments.yes {
        confirm(format!(
            "Delete rule {name}? Its model deployments keep running as they are."
        ))?;
    }

    manager
        .scheduling()
        .delete_scheduling_rule(DeleteSchedulingRuleRequest {
            scheduling_rule_id: rule.scheduling_rule_id.clone(),
            expected_generation: rule.generation,
        })
        .await
        .map_err(call_failed(
            DeploymentGroup::Rule,
            format!("delete rule {name}"),
        ))?;

    if format == OutputFormat::Yaml {
        let names = load_deployment_names(&manager).await;
        return write_yaml(&RuleDocument::new(view, &names));
    }
    present(&[Message::Success(format!("Deleted rule {name}"))])
}

/// Reports the rule the manager accepted: the view as the manager holds it as YAML when asked,
/// else a success line.
async fn report(
    verb: &str,
    accepted: Option<SchedulingRuleView>,
    manager: &Manager,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let Some(view) = accepted else {
        anyhow::bail!("the manager answered without the scheduling rule");
    };

    if format == OutputFormat::Yaml {
        let names = load_deployment_names(manager).await;
        return write_yaml(&RuleDocument::new(view, &names));
    }

    let Some(rule) = view.rule.as_ref() else {
        anyhow::bail!("the manager returned a scheduling rule without its declaration");
    };
    present(&[Message::Success(format!(
        "{verb} rule {}",
        single_line(&rule.display_name)
    ))])
}

/// Turns the deployment references into ids, in order and without repeats, failing on the first
/// reference that names no deployment or several.
async fn resolve_targets(manager: &Manager, references: &[String]) -> anyhow::Result<Vec<String>> {
    let deployments = list_deployments::<ModelDeployment>(manager).await?;
    let mut ids: Vec<String> = Vec::new();
    for reference in references {
        let id = resolve(
            ReferenceKind::Deployment(DeploymentGroup::Model),
            reference,
            &deployments,
        )?
        .model_deployment_id
        .clone();
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Asks the operator on the terminal to confirm a deletion, cancelling by default.
fn confirm(question: String) -> anyhow::Result<()> {
    if open_terminal().confirm(&ConfirmPrompt::new(question, false))? {
        Ok(())
    } else {
        Err(PromptError::Cancelled.into())
    }
}
