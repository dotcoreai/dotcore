//! Manages the model deployments of a running site through the site manager's management API,
//! never through the site folder.
//!
//! Deployments are named by id or name and shown with the same state words as the web console,
//! for example "Pausing" for a deployment asked to pause whose workload still runs. On a
//! terminal the commands print tables and messages, and as plain text without one. Asked for YAML,
//! every command prints the
//! manager's own message instead.

mod catalog;
mod command;
mod context;
mod deploy;
mod estimate;
mod list;
mod memory;
mod parameters;
pub(crate) mod payload;
mod projection;
mod release;
mod selection;
pub(crate) mod share;
mod show;
mod site;
mod view;
mod wizard;

use clap::{Args, Subcommand};
use dotcore_proto::{
    dotcore::{
        deployment::v1::ExactPlacement,
        inference::v1::ListRoutesRequest,
        model::v1::{
            DeploymentLogEntry, DeploymentLogResumePosition, DeploymentLogSourceState,
            FollowDeploymentLogsRequest, ListModelDeploymentsRequest, ModelDeployment,
            ModelDeploymentDesiredState, PauseModelRequest, ReadDeploymentLogsRequest,
            RemoveModelDeploymentRequest, ResumeModelRequest, follow_deployment_logs_response,
        },
        watch::v1::{keyed_resource, resource_subscription},
    },
    google::protobuf::Timestamp,
};
use futures_util::StreamExt;
use tonic::Status;

use crate::{
    management::{
        DeploymentDocument, DeploymentGroup, Lifecycle, LogEntry, LogEvent, LogEvents, LogPage,
        LogPosition, LogSource, LogSourceState, LoggedDeployment, LogsArgs, ManagedDeployment,
        Manager, ManagerArgs, NodeNames, WaitArgs, WaitView, WaitedDeployment, change_lifecycle,
        deployment_logs, deployment_wait, single_line, teardown,
    },
    output::OutputFormat,
};
use catalog::{ModelCatalogArgs, model_catalog};
use deploy::{ModelDeployArgs, model_deploy};
use list::{ModelListArgs, model_list};
use projection::desired_state_label;
use show::{ModelShowArgs, model_show};

/// Commands that manage the model deployments of a running site.
#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub struct ModelCommand {
    #[command(subcommand)]
    command: Option<ModelSubcommand>,
}

/// Actions supported by the model command group.
#[derive(Debug, Subcommand)]
enum ModelSubcommand {
    /// List the model deployments with their state and node
    ///
    /// Runs against the running site manager.
    #[command(alias = "ls")]
    List(ModelListArgs),

    /// Show one model deployment by name or ID
    Show(ModelShowArgs),

    /// List the catalog models you can deploy, with whether each profile fits each target
    Catalog(ModelCatalogArgs),

    /// Deploy a catalog model step by step on a terminal, or from its starting values and `--set`
    ///
    /// Without `--yes`, a terminal asks for each choice and shows the memory estimate. `--dry-run`
    /// estimates the deployment, lists every parameter it can set and reports whether it fits,
    /// without creating it.
    Deploy(ModelDeployArgs),

    /// Pause a model deployment, without waiting for it to pause
    Pause(LifecycleArgs),

    /// Resume a paused model deployment, without waiting for it to resume
    Resume(LifecycleArgs),

    /// Remove a model deployment and its workload after confirmation
    Teardown(ModelTeardownArgs),

    /// Print the recent log lines of a model deployment
    ///
    /// Reads from any node. With `--follow`, keeps printing new lines. Lines go to stdout and
    /// source states to stderr.
    #[command(mut_arg("reference", |argument| argument.help("Name or ID of the model deployment")))]
    Logs(LogsArgs),

    /// Wait for a model deployment to be ready or to fail
    ///
    /// Shows its start steps while it starts. Exits 0 once it is ready, 1 when it fails, is
    /// paused, torn down or removed, or the manager is lost, and 124 when `--timeout` passes
    /// first.
    #[command(mut_arg("reference", |argument| argument.help("Name or ID of the model deployment")))]
    Wait(WaitArgs),

    /// Share models with friends' Dotcore sites, and add the models friends share with you
    #[command(alias = "shares")]
    Share(share::ShareCommand),
}

impl ModelCommand {
    /// Runs the chosen action.
    pub(crate) async fn dispatch(self, format: OutputFormat) -> anyhow::Result<()> {
        match self.command {
            Some(ModelSubcommand::List(arguments)) => model_list(arguments, format).await,
            Some(ModelSubcommand::Show(arguments)) => model_show(arguments, format).await,
            Some(ModelSubcommand::Catalog(arguments)) => model_catalog(arguments, format).await,
            Some(ModelSubcommand::Deploy(arguments)) => model_deploy(arguments, format).await,
            Some(ModelSubcommand::Pause(arguments)) => {
                change_lifecycle::<ModelDeployment>(
                    &arguments.manager,
                    &arguments.reference,
                    Lifecycle::Pause,
                    format,
                )
                .await
            }
            Some(ModelSubcommand::Resume(arguments)) => {
                change_lifecycle::<ModelDeployment>(
                    &arguments.manager,
                    &arguments.reference,
                    Lifecycle::Resume,
                    format,
                )
                .await
            }
            Some(ModelSubcommand::Teardown(arguments)) => {
                teardown::<ModelDeployment>(
                    &arguments.manager,
                    &arguments.reference,
                    arguments.yes,
                    format,
                )
                .await
            }
            Some(ModelSubcommand::Logs(arguments)) => {
                deployment_logs::<ModelDeployment>(arguments, format).await
            }
            Some(ModelSubcommand::Wait(arguments)) => {
                deployment_wait::<ModelDeployment>(arguments, format).await
            }
            Some(ModelSubcommand::Share(command)) => command.dispatch(format).await,
            None => anyhow::bail!("model command requires an action"),
        }
    }

    /// Reports an argument combination clap cannot reject; this group has none.
    pub(crate) fn argument_contract_error(&self) -> Option<&'static str> {
        None
    }
}

/// Arguments selecting the model deployment to pause or resume.
#[derive(Debug, Args)]
struct LifecycleArgs {
    /// Name or ID of the model deployment.
    #[arg(value_name = "DEPLOYMENT")]
    reference: String,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Arguments selecting the model deployment to tear down.
#[derive(Debug, Args)]
struct ModelTeardownArgs {
    /// Name or ID of the model deployment.
    #[arg(value_name = "DEPLOYMENT")]
    reference: String,

    /// Tear down without asking for confirmation.
    #[arg(long)]
    yes: bool,

    #[command(flatten)]
    manager: ManagerArgs,
}

impl ManagedDeployment for ModelDeployment {
    const GROUP: DeploymentGroup = DeploymentGroup::Model;

    async fn list(manager: &Manager) -> Result<Vec<Self>, Status> {
        manager
            .models()
            .list_model_deployments(ListModelDeploymentsRequest {})
            .await
            .map(|response| response.into_inner().deployments)
    }

    async fn request(
        manager: &Manager,
        id: String,
        lifecycle: Lifecycle,
    ) -> Result<Option<Self>, Status> {
        let mut client = manager.models();
        match lifecycle {
            Lifecycle::Pause => client
                .pause_model(PauseModelRequest {
                    model_deployment_id: id,
                })
                .await
                .map(|response| response.into_inner().deployment),
            Lifecycle::Resume => client
                .resume_model(ResumeModelRequest {
                    model_deployment_id: id,
                })
                .await
                .map(|response| response.into_inner().deployment),
            Lifecycle::Teardown => client
                .remove_model_deployment(RemoveModelDeploymentRequest {
                    model_deployment_id: id,
                })
                .await
                .map(|response| response.into_inner().deployment),
        }
    }

    fn placement(&self) -> Option<&ExactPlacement> {
        self.intent
            .as_ref()
            .and_then(|intent| intent.placement.as_ref())
    }

    fn accepts(&self, lifecycle: Lifecycle) -> bool {
        self.desired_state()
            == match lifecycle {
                Lifecycle::Pause => ModelDeploymentDesiredState::Paused,
                Lifecycle::Resume => ModelDeploymentDesiredState::Present,
                Lifecycle::Teardown => ModelDeploymentDesiredState::Teardown,
            }
    }

    fn desired_state_label(&self) -> &'static str {
        desired_state_label(self.desired_state())
    }

    fn mask_secrets(&mut self) {
        parameters::mask_secrets(self);
    }

    fn teardown_consequence(&self) -> String {
        "This removes the deployment and its running workload resources.".to_owned()
    }
}

impl LoggedDeployment for ModelDeployment {
    type Entry = DeploymentLogEntry;

    async fn read_logs(
        manager: &Manager,
        id: String,
        sources: Vec<String>,
        page_size: u32,
    ) -> Result<LogPage<DeploymentLogEntry>, Status> {
        let page = manager
            .models()
            .read_deployment_logs(ReadDeploymentLogsRequest {
                model_deployment_id: id,
                source_names: sources,
                page_size,
                before_timestamp: None,
            })
            .await?
            .into_inner();
        Ok(LogPage {
            sources: page
                .sources
                .into_iter()
                .map(|source| {
                    let state = source.state();
                    log_source(source.source_name, source.source_label, state)
                })
                .collect(),
            entries: page.entries.into_iter().map(log_entry).collect(),
            truncated: page.response_truncated,
            positions: page
                .latest_positions
                .into_iter()
                .map(|position| LogPosition {
                    source_name: position.source_name,
                    timestamp: position.latest_timestamp,
                })
                .collect(),
        })
    }

    async fn follow_logs(
        manager: &Manager,
        id: String,
        sources: Vec<String>,
        positions: Vec<LogPosition>,
    ) -> Result<LogEvents<DeploymentLogEntry>, Status> {
        let events = manager
            .models()
            .follow_deployment_logs(FollowDeploymentLogsRequest {
                model_deployment_id: id,
                source_names: sources,
                resume_positions: positions
                    .into_iter()
                    .map(|position| DeploymentLogResumePosition {
                        source_name: position.source_name,
                        latest_timestamp: position.timestamp,
                    })
                    .collect(),
            })
            .await?
            .into_inner();
        Ok(Box::pin(events.filter_map(|response| async move {
            match response.map(|response| response.event) {
                Ok(Some(follow_deployment_logs_response::Event::SourceEvent(source))) => {
                    let state = source.state();
                    Some(Ok(LogEvent::Source(log_source(
                        source.source_name,
                        source.source_label,
                        state,
                    ))))
                }
                Ok(Some(follow_deployment_logs_response::Event::Entry(entry))) => {
                    Some(Ok(LogEvent::Entry(log_entry(entry))))
                }
                Ok(None) => None,
                Err(status) => Some(Err(status)),
            }
        })))
    }
}

impl WaitedDeployment for ModelDeployment {
    fn subscription() -> resource_subscription::Kind {
        resource_subscription::Kind::ModelDeployments(ListModelDeploymentsRequest {})
    }

    fn deployments(payload: keyed_resource::Payload) -> Option<Vec<Self>> {
        match payload {
            keyed_resource::Payload::ModelDeployments(read) => Some(read.deployments),
            _ => None,
        }
    }

    fn wait_view(&self) -> WaitView {
        projection::wait_view(self)
    }

    fn updated_at(&self) -> Option<&Timestamp> {
        self.state.as_ref()?.updated_at.as_ref()
    }

    /// The routes that name the deployment as a member. Routes only decorate the ready line, so
    /// a failed read is logged and names none.
    async fn ready_detail(&self, manager: &Manager) -> Option<String> {
        let routes = match manager.routes().list_routes(ListRoutesRequest {}).await {
            Ok(response) => response.into_inner().routes,
            Err(status) => {
                tracing::debug!(
                    code = ?status.code(),
                    message = status.message(),
                    "routes unavailable; the ready line names none"
                );
                return None;
            }
        };
        let names = routes
            .iter()
            .filter_map(|view| view.route.as_ref())
            .filter(|route| {
                route.fallback_groups.iter().any(|group| {
                    group
                        .model_deployment_ids
                        .contains(&self.model_deployment_id)
                })
            })
            .map(|route| single_line(&route.name))
            .collect::<Vec<_>>();
        match names.as_slice() {
            [] => None,
            [name] => Some(format!("route {name}")),
            names => Some(format!("routes {}", names.join(", "))),
        }
    }
}

fn log_source(name: String, label: String, state: DeploymentLogSourceState) -> LogSource {
    LogSource {
        name,
        label,
        state: match state {
            DeploymentLogSourceState::Available => LogSourceState::Available,
            DeploymentLogSourceState::Unavailable => LogSourceState::Unavailable,
            DeploymentLogSourceState::Ended => LogSourceState::Ended,
            DeploymentLogSourceState::Unspecified => LogSourceState::Unknown,
        },
    }
}

fn log_entry(entry: DeploymentLogEntry) -> LogEntry<DeploymentLogEntry> {
    LogEntry {
        source_name: entry.source_name.clone(),
        source_label: entry.source_label.clone(),
        timestamp: entry.timestamp,
        content: entry.content.clone(),
        truncated: entry.truncated,
        message: entry,
    }
}

/// Where a deployment runs: the node's name (its id when unnamed), or `None` for an upstream
/// deployment, which has no placement.
fn node_of<'a>(deployment: &'a ModelDeployment, nodes: &'a NodeNames) -> Option<&'a str> {
    deployment
        .placement()
        .map(|placement| nodes.display(&placement.site_node_id))
}

/// The YAML document of a deployment, with its secret values masked unless revealed.
fn document(
    mut deployment: ModelDeployment,
    nodes: &NodeNames,
    reveal_secrets: bool,
) -> DeploymentDocument<ModelDeployment> {
    if !reveal_secrets {
        parameters::mask_secrets(&mut deployment);
    }
    DeploymentDocument::new(deployment, nodes)
}
