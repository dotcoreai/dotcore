//! Manages the scheduling rules of a running site through the site manager's management API,
//! never through the site folder.
//!
//! A rule is named by id or display name and targets model deployments, which are named the same
//! way. An idle rule pauses its deployments after an idle time and can wake them when a request
//! arrives. A swap group lets deployments that share memory take turns. On a terminal the commands print tables and messages, and as plain text without one.
//! Asked for YAML, every command prints the manager's own rule view instead, with the names of
//! the targeted model deployments added.

mod change;
mod projection;
mod read;

use clap::{Args, Subcommand};
use dotcore_proto::dotcore::{
    model::v1::ModelDeployment,
    scheduling::v1::{ListSchedulingRulesRequest, SchedulingRuleView},
};

use change::{RuleCreateArgs, RuleDeleteArgs, RuleEditArgs, rule_create, rule_delete, rule_edit};
use projection::DeploymentNames;
use read::{RuleListArgs, RuleShowArgs, rule_list, rule_show};

use crate::{
    management::{DeploymentGroup, ManagementError, Manager, call_failed, list_deployments},
    output::OutputFormat,
    reference::{ReferenceKind, resolve},
};

/// Commands that manage the scheduling rules of a running site.
#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub struct SchedulerCommand {
    #[command(subcommand)]
    command: Option<SchedulerSubcommand>,
}

/// Actions supported by the rule command group.
#[derive(Debug, Subcommand)]
enum SchedulerSubcommand {
    /// List the scheduling rules with their kind, settings and targets
    ///
    /// Runs against the running site manager.
    #[command(alias = "ls")]
    List(RuleListArgs),

    /// Show one scheduling rule by name or ID, with the live status of its targets
    Show(RuleShowArgs),

    /// Create a rule: idle (the default) or a swap group
    ///
    /// An idle rule pauses model deployments after an idle time and can wake a paused one when
    /// a request for it arrives. A swap group lets deployments that share memory take turns:
    /// waking one pauses others to make room.
    Create(RuleCreateArgs),

    /// Change a scheduling rule's name, targets or settings
    ///
    /// Only the settings given change, `--model` replaces every target, and the kind never changes.
    Edit(RuleEditArgs),

    /// Delete a scheduling rule after confirmation
    ///
    /// Its model deployments keep running as they are.
    Delete(RuleDeleteArgs),
}

impl SchedulerCommand {
    /// Runs the chosen action.
    pub(crate) async fn dispatch(self, format: OutputFormat) -> anyhow::Result<()> {
        match self.command {
            Some(SchedulerSubcommand::List(arguments)) => rule_list(arguments, format).await,
            Some(SchedulerSubcommand::Show(arguments)) => rule_show(arguments, format).await,
            Some(SchedulerSubcommand::Create(arguments)) => rule_create(arguments, format).await,
            Some(SchedulerSubcommand::Edit(arguments)) => rule_edit(arguments, format).await,
            Some(SchedulerSubcommand::Delete(arguments)) => rule_delete(arguments, format).await,
            None => anyhow::bail!("rule command requires an action"),
        }
    }

    /// Reports settings that do not belong to the kind a rule is created with.
    pub(crate) fn argument_contract_error(&self) -> Option<&'static str> {
        match self.command.as_ref()? {
            SchedulerSubcommand::Create(arguments) => arguments.contract_error(),
            _ => None,
        }
    }
}

/// Reads every scheduling rule with its targets' live status.
async fn list_rules(manager: &Manager) -> Result<Vec<SchedulingRuleView>, ManagementError> {
    manager
        .scheduling()
        .list_scheduling_rules(ListSchedulingRulesRequest {})
        .await
        .map(|response| response.into_inner().rules)
        .map_err(call_failed(DeploymentGroup::Rule, "list scheduling rules"))
}

/// Finds the one rule an operator reference names, failing when it names none or several.
async fn find_rule(manager: &Manager, reference: &str) -> anyhow::Result<SchedulingRuleView> {
    let views = list_rules(manager).await?;
    Ok(resolve(ReferenceKind::SchedulingRule, reference, &views)?.clone())
}

/// Reads the model deployment names. Names only decorate the output, so a failed read is logged
/// and leaves every target shown by its id.
async fn load_deployment_names(manager: &Manager) -> DeploymentNames {
    match list_deployments::<ModelDeployment>(manager).await {
        Ok(deployments) => DeploymentNames::of(&deployments),
        Err(error) => {
            tracing::debug!(%error, "model deployment names unavailable; showing ids");
            DeploymentNames::default()
        }
    }
}
