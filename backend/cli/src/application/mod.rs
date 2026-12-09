//! Manages the application deployments of a running site through the site manager's management
//! API, never through the site folder.
//!
//! Deployments are named by id or name and shown with the same state words as the web console,
//! for example "Pausing" for a deployment asked to pause whose workload still runs. On a
//! terminal the commands print tables and messages, and as plain text without one. Asked for YAML,
//! every command prints the
//! manager's own message instead.

mod catalog;
mod deploy;
mod list;
mod parameters;
mod payload;
mod projection;
mod selection;
mod show;
mod site;
mod wizard;

use clap::{Args, Subcommand};
use dotcore_proto::{
    dotcore::{
        application::v1::{
            ApplicationDeployment, ApplicationDeploymentDesiredState, DeploymentLogEntry,
            DeploymentLogResumePosition, DeploymentLogSourceState, FollowDeploymentLogsRequest,
            GetApplicationDeploymentRequest, ListApplicationDeploymentsRequest,
            PauseDeploymentRequest, ReadDeploymentLogsRequest, RemoveApplicationDeploymentRequest,
            ResumeDeploymentRequest, follow_deployment_logs_response,
        },
        catalog::v1::StoragePlacement,
        deployment::v1::ExactPlacement,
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
use catalog::{ApplicationCatalogArgs, application_catalog};
use deploy::{ApplicationDeployArgs, application_deploy};
use list::{ApplicationListArgs, application_list};
use projection::desired_state_label;
use show::{ApplicationShowArgs, application_show};

/// Commands that manage the application deployments of a running site.
#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub struct ApplicationCommand {
    #[command(subcommand)]
    command: Option<ApplicationSubcommand>,
}

/// Actions supported by the application command group.
#[derive(Debug, Subcommand)]
enum ApplicationSubcommand {
    /// List the application deployments with their state and node
    ///
    /// Runs against the running site manager.
    #[command(alias = "ls")]
    List(ApplicationListArgs),

    /// Show one application deployment by name or ID
    Show(ApplicationShowArgs),

    /// List the catalog applications you can deploy, with what each uses
    Catalog(ApplicationCatalogArgs),

    /// Deploy a catalog application step by step on a terminal, or from its defaults and `--set`
    ///
    /// Without `--yes`, a terminal asks the console's steps. `--dry-run` resolves the deployment and lists every parameter and storage choice it can
    /// set, without creating it; the manager checks the values when the deployment is created.
    Deploy(ApplicationDeployArgs),

    /// Pause an application deployment, without waiting for it to pause
    Pause(LifecycleArgs),

    /// Resume a paused application deployment, without waiting for it to resume
    Resume(LifecycleArgs),

    /// Remove an application deployment and its workloads after confirmation
    ///
    /// Removes the data placed with the deployment; data shared by the app is kept.
    Teardown(ApplicationTeardownArgs),

    /// Print the recent log lines of an application deployment
    ///
    /// Reads from any node. With `--follow`, keeps printing new lines. Lines go to stdout and
    /// source states to stderr.
    #[command(mut_arg("reference", |argument| argument.help("Name or ID of the application deployment")))]
    Logs(LogsArgs),

    /// Wait for an application deployment to be ready or to fail
    ///
    /// Shows its start steps while it starts. Exits 0 once it is ready, 1 when it fails, is
    /// paused, torn down or removed, or the manager is lost, and 124 when `--timeout` passes
    /// first.
    #[command(mut_arg("reference", |argument| argument.help("Name or ID of the application deployment")))]
    Wait(WaitArgs),
}

impl ApplicationCommand {
    /// Runs the chosen action.
    pub(crate) async fn dispatch(self, format: OutputFormat) -> anyhow::Result<()> {
        match self.command {
            Some(ApplicationSubcommand::List(arguments)) => {
                application_list(arguments, format).await
            }
            Some(ApplicationSubcommand::Show(arguments)) => {
                application_show(arguments, format).await
            }
            Some(ApplicationSubcommand::Catalog(arguments)) => {
                application_catalog(arguments, format).await
            }
            Some(ApplicationSubcommand::Deploy(arguments)) => {
                application_deploy(arguments, format).await
            }
            Some(ApplicationSubcommand::Pause(arguments)) => {
                change_lifecycle::<ApplicationDeployment>(
                    &arguments.manager,
                    &arguments.reference,
                    Lifecycle::Pause,
                    format,
                )
                .await
            }
            Some(ApplicationSubcommand::Resume(arguments)) => {
                change_lifecycle::<ApplicationDeployment>(
                    &arguments.manager,
                    &arguments.reference,
                    Lifecycle::Resume,
                    format,
                )
                .await
            }
            Some(ApplicationSubcommand::Teardown(arguments)) => {
                teardown::<ApplicationDeployment>(
                    &arguments.manager,
                    &arguments.reference,
                    arguments.yes,
                    format,
                )
                .await
            }
            Some(ApplicationSubcommand::Logs(arguments)) => {
                deployment_logs::<ApplicationDeployment>(arguments, format).await
            }
            Some(ApplicationSubcommand::Wait(arguments)) => {
                deployment_wait::<ApplicationDeployment>(arguments, format).await
            }
            None => anyhow::bail!("application command requires an action"),
        }
    }

    /// Reports an argument combination clap cannot reject; this group has none.
    pub(crate) fn argument_contract_error(&self) -> Option<&'static str> {
        None
    }
}

/// Arguments selecting the application deployment to pause or resume.
#[derive(Debug, Args)]
struct LifecycleArgs {
    /// Name or ID of the application deployment.
    #[arg(value_name = "DEPLOYMENT")]
    reference: String,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Arguments selecting the application deployment to tear down.
#[derive(Debug, Args)]
struct ApplicationTeardownArgs {
    /// Name or ID of the application deployment.
    #[arg(value_name = "DEPLOYMENT")]
    reference: String,

    /// Tear down without asking for confirmation.
    #[arg(long)]
    yes: bool,

    #[command(flatten)]
    manager: ManagerArgs,
}

impl ManagedDeployment for ApplicationDeployment {
    const GROUP: DeploymentGroup = DeploymentGroup::Application;

    async fn list(manager: &Manager) -> Result<Vec<Self>, Status> {
        manager
            .applications()
            .list_application_deployments(ListApplicationDeploymentsRequest {})
            .await
            .map(|response| response.into_inner().deployments)
    }

    async fn get(manager: &Manager, id: &str) -> Result<Option<Self>, Status> {
        manager
            .applications()
            .get_application_deployment(GetApplicationDeploymentRequest {
                application_deployment_id: id.to_owned(),
            })
            .await
            .map(|response| response.into_inner().deployment)
    }

    async fn request(
        manager: &Manager,
        id: String,
        lifecycle: Lifecycle,
    ) -> Result<Option<Self>, Status> {
        let mut client = manager.applications();
        match lifecycle {
            Lifecycle::Pause => client
                .pause_deployment(PauseDeploymentRequest {
                    application_deployment_id: id,
                })
                .await
                .map(|response| response.into_inner().deployment),
            Lifecycle::Resume => client
                .resume_deployment(ResumeDeploymentRequest {
                    application_deployment_id: id,
                })
                .await
                .map(|response| response.into_inner().deployment),
            Lifecycle::Teardown => client
                .remove_application_deployment(RemoveApplicationDeploymentRequest {
                    application_deployment_id: id,
                })
                .await
                .map(|response| response.into_inner().deployment),
        }
    }

    fn placement(&self) -> Option<&ExactPlacement> {
        self.placement.as_ref()
    }

    fn accepts(&self, lifecycle: Lifecycle) -> bool {
        self.desired_state()
            == match lifecycle {
                Lifecycle::Pause => ApplicationDeploymentDesiredState::Paused,
                Lifecycle::Resume => ApplicationDeploymentDesiredState::Present,
                Lifecycle::Teardown => ApplicationDeploymentDesiredState::Teardown,
            }
    }

    fn desired_state_label(&self) -> &'static str {
        desired_state_label(self.desired_state())
    }

    /// What tearing a deployment down does to its data: storage placed with the deployment is
    /// deleted, storage shared by the app is kept, each listed by binding name.
    fn mask_secrets(&mut self) {
        parameters::mask_secrets(self);
    }

    fn teardown_consequence(&self) -> String {
        let bindings = |placement: StoragePlacement| {
            self.storage_attachments
                .iter()
                .filter(|attachment| attachment.placement == placement as i32)
                .map(|attachment| single_line(&attachment.binding_name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let deleted = bindings(StoragePlacement::Deployment);
        let kept = bindings(StoragePlacement::Application);

        let mut text = "This stops and removes its workloads".to_owned();
        if !deleted.is_empty() {
            text.push_str(&format!(" and deletes this deployment's data ({deleted})"));
        }
        if kept.is_empty() {
            text.push_str(". The catalog application is kept.");
        } else {
            text.push_str(&format!(
                ". It keeps the data shared by the app ({kept}) and the catalog application."
            ));
        }
        text
    }
}

impl LoggedDeployment for ApplicationDeployment {
    type Entry = DeploymentLogEntry;

    async fn read_logs(
        manager: &Manager,
        id: String,
        sources: Vec<String>,
        page_size: u32,
    ) -> Result<LogPage<DeploymentLogEntry>, Status> {
        let page = manager
            .applications()
            .read_deployment_logs(ReadDeploymentLogsRequest {
                application_deployment_id: id,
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
            .applications()
            .follow_deployment_logs(FollowDeploymentLogsRequest {
                application_deployment_id: id,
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

impl WaitedDeployment for ApplicationDeployment {
    fn subscription() -> resource_subscription::Kind {
        resource_subscription::Kind::ApplicationDeployments(ListApplicationDeploymentsRequest {})
    }

    fn deployments(payload: keyed_resource::Payload) -> Option<Vec<Self>> {
        match payload {
            keyed_resource::Payload::ApplicationDeployments(read) => Some(read.deployments),
            _ => None,
        }
    }

    fn wait_view(&self) -> WaitView {
        projection::wait_view(self)
    }

    fn updated_at(&self) -> Option<&Timestamp> {
        self.state.as_ref()?.updated_at.as_ref()
    }

    async fn ready_detail(&self, _manager: &Manager) -> Option<String> {
        let endpoint = single_line(projection::endpoint(self));
        (!endpoint.is_empty()).then(|| format!("endpoint {endpoint}"))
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

/// Where a deployment runs: the node's name, or its id when unnamed; empty without a placement.
fn node_of<'a>(deployment: &'a ApplicationDeployment, nodes: &'a NodeNames) -> &'a str {
    deployment
        .placement
        .as_ref()
        .map_or("", |placement| nodes.display(&placement.site_node_id))
}

/// The YAML document of a deployment, with its secret values masked unless revealed.
fn document(
    mut deployment: ApplicationDeployment,
    nodes: &NodeNames,
    reveal_secrets: bool,
) -> DeploymentDocument<ApplicationDeployment> {
    if !reveal_secrets {
        parameters::mask_secrets(&mut deployment);
    }
    DeploymentDocument::new(deployment, nodes)
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::application::v1::ApplicationStorageAttachment;

    use super::*;

    #[test]
    fn teardown_consequence_names_the_deleted_and_the_kept_data() {
        let with_storage = |attachments: &[(&str, StoragePlacement)]| ApplicationDeployment {
            storage_attachments: attachments
                .iter()
                .map(|(binding, placement)| ApplicationStorageAttachment {
                    service_name: "web".to_owned(),
                    binding_name: (*binding).to_owned(),
                    storage_name: format!("web-{binding}"),
                    placement: *placement as i32,
                })
                .collect(),
            ..Default::default()
        };

        assert_eq!(
            with_storage(&[]).teardown_consequence(),
            "This stops and removes its workloads. The catalog application is kept."
        );
        assert_eq!(
            with_storage(&[
                ("data", StoragePlacement::Deployment),
                ("models", StoragePlacement::Deployment),
            ])
            .teardown_consequence(),
            "This stops and removes its workloads and deletes this deployment's data (data, models). The catalog application is kept."
        );
        assert_eq!(
            with_storage(&[("models", StoragePlacement::Application)]).teardown_consequence(),
            "This stops and removes its workloads. It keeps the data shared by the app (models) and the catalog application."
        );
    }
}
