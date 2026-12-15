//! Manages the model shares of a running site through the site manager's management API: a
//! share lets a friend's Dotcore site call one of the site's models.
//!
//! A share is created for an inference route named by its name, and prints its share string
//! once; a share is named by its id or by who it's for. The other way round, a share string a
//! friend sent adds their model to this site. On a terminal the commands print tables and
//! messages, and as plain text without one. Asked for YAML, every command prints the manager's
//! own response instead, with credentials masked.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::Context;
use clap::{Args, Subcommand};
use dotcore_proto::{
    dotcore::{
        access::v1::{
            CreateModelShareRequest, ListModelSharesRequest, ModelShareView,
            RevokeModelShareRequest,
        },
        inference::v1::{InferenceRouteView, ListRoutesRequest},
        model::v1::{
            CreateModelDeploymentRequest, CreateSharedModelDeploymentRequest, DirectRouteExposure,
            ModelDeploymentExposure, create_model_deployment_request, model_deployment_exposure,
        },
    },
    google::protobuf::Timestamp,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    management::{
        DeploymentGroup, ManagementError, Manager, ManagerArgs, call_failed, single_line,
    },
    model::mask_secrets,
    output::{OutputFormat, present, require_consent, write_yaml},
    reference::{Referable, ReferenceKind, resolve},
    terminal::{
        ConfirmPrompt, InputPrompt, Message, PromptError, TerminalCondition,
        controlling_terminal_condition, open_terminal,
    },
};

/// Commands that manage the model shares of a running site.
#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub struct ShareCommand {
    #[command(subcommand)]
    command: Option<ShareSubcommand>,
}

/// Actions supported by the share command group.
#[derive(Debug, Subcommand)]
enum ShareSubcommand {
    /// List the model shares with who they are for and how they were used
    ///
    /// Runs against the running site manager. Last use and request counts start over when the
    /// site manager restarts.
    #[command(alias = "ls")]
    List(ShareListArgs),

    /// Share a model with a friend's Dotcore site and print its share string once
    ///
    /// Anyone holding the share string can use the model until the share is revoked. Requests
    /// through the share wake a sleeping model like any other request.
    Create(ShareCreateArgs),

    /// Revoke a model share after confirmation
    ///
    /// The friend's model stops working at its next request. A revoked share stays revoked.
    Revoke(ShareRevokeArgs),

    /// Add a friend's model from the share string they sent
    ///
    /// Waits for the connection to their site and checks that the share works before adding the
    /// model. The share string is asked for on a terminal, hidden, unless a file holds it.
    Add(ShareAddArgs),
}

impl ShareCommand {
    /// Runs the chosen action.
    pub(crate) async fn dispatch(self, format: OutputFormat) -> anyhow::Result<()> {
        match self.command {
            Some(ShareSubcommand::List(arguments)) => share_list(arguments, format).await,
            Some(ShareSubcommand::Create(arguments)) => share_create(arguments, format).await,
            Some(ShareSubcommand::Revoke(arguments)) => share_revoke(arguments, format).await,
            Some(ShareSubcommand::Add(arguments)) => share_add(arguments, format).await,
            None => anyhow::bail!("share command requires an action"),
        }
    }
}

/// Arguments for listing model shares.
#[derive(Debug, Args)]
struct ShareListArgs {
    #[command(flatten)]
    manager: ManagerArgs,
}

/// Arguments for creating a model share.
#[derive(Debug, Args)]
struct ShareCreateArgs {
    /// Name of the inference route to share.
    #[arg(value_name = "ROUTE")]
    route: String,

    /// Who the share is for, such as a friend's name.
    #[arg(long = "with", value_name = "WHO")]
    shared_with: String,

    /// The name the friend's site calls the model by; the route's name by default.
    #[arg(long, value_name = "NAME")]
    shared_name: Option<String>,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Arguments selecting the model share to revoke.
#[derive(Debug, Args)]
struct ShareRevokeArgs {
    /// ID of the model share, or who it is for.
    #[arg(value_name = "SHARE")]
    reference: String,

    /// Revoke without asking for confirmation.
    #[arg(long)]
    yes: bool,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Arguments for adding a friend's model from a share string.
#[derive(Debug, Args)]
struct ShareAddArgs {
    /// Name of the route that serves the model; the shared name by default.
    #[arg(long, value_name = "ROUTE")]
    route: Option<String>,

    /// Display name of the deployment.
    #[arg(long)]
    name: Option<String>,

    /// File holding the share string, read instead of asking for it.
    #[arg(long, value_name = "PATH")]
    share_string_file: Option<PathBuf>,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Lists the shares as YAML when asked, else as a table.
async fn share_list(arguments: ShareListArgs, format: OutputFormat) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let shares = list_shares(&manager).await?;

    if format == OutputFormat::Yaml {
        return write_yaml(&dotcore_proto::dotcore::access::v1::ListModelSharesResponse { shares });
    }

    if shares.is_empty() {
        return present(&[Message::Info("No model shares".to_owned())]);
    }
    let routes = load_route_names(&manager).await;
    present(&[table(&shares, &routes)])
}

/// Creates a share of the named route and prints its share string once.
async fn share_create(arguments: ShareCreateArgs, format: OutputFormat) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let routes = list_routes(&manager).await?;
    let route = resolve(ReferenceKind::Route, &arguments.route, &routes)?
        .route
        .clone()
        .unwrap_or_default();
    let shared_with = single_line(&arguments.shared_with);

    let response = manager
        .shares()
        .create_model_share(CreateModelShareRequest {
            inference_route_id: route.inference_route_id,
            shared_name: arguments.shared_name.unwrap_or_default(),
            shared_with: arguments.shared_with,
        })
        .await
        .map_err(call_failed(
            DeploymentGroup::Share,
            format!("share {} with {shared_with}", single_line(&route.name)),
        ))?
        .into_inner();

    if format == OutputFormat::Yaml {
        return write_yaml(&response);
    }
    let Some(share) = response.share.as_ref().and_then(|view| view.share.as_ref()) else {
        anyhow::bail!("the manager answered without the model share");
    };
    present(&[
        Message::Success(format!(
            "Shared {} with {shared_with} as {}",
            single_line(&route.name),
            single_line(&share.shared_name)
        )),
        Message::Info(format!(
            "Send {shared_with} this share string. It is shown only once, and anyone who has it \
             can use the model until you revoke the share:"
        )),
        Message::Command(response.share_string),
    ])
}

/// Adds a friend's model from a share string read from a file or a hidden prompt.
async fn share_add(arguments: ShareAddArgs, format: OutputFormat) -> anyhow::Result<()> {
    let share_string = read_share_string(arguments.share_string_file.as_deref(), format)?;
    let manager = arguments.manager.connect().await?;

    let mut response = manager
        .models()
        .create_model_deployment(CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Shared(
                CreateSharedModelDeploymentRequest { share_string },
            )),
            exposure: arguments
                .route
                .as_ref()
                .map(|route| ModelDeploymentExposure {
                    kind: Some(model_deployment_exposure::Kind::Direct(
                        DirectRouteExposure {
                            route_name: route.clone(),
                        },
                    )),
                }),
            model_deployment_name: arguments.name,
        })
        .await
        .map_err(call_failed(DeploymentGroup::Model, "add a friend's model"))?
        .into_inner();
    if let Some(deployment) = response.deployment.as_mut() {
        mask_secrets(deployment);
    }

    if format == OutputFormat::Yaml {
        return write_yaml(&response);
    }
    let configuration = response
        .deployment
        .as_ref()
        .and_then(|deployment| deployment.upstream_desired_configuration.as_ref());
    let shared_name =
        configuration.map_or("", |configuration| configuration.upstream_model_id.as_str());
    let shared_by = configuration
        .and_then(|configuration| configuration.boundary.as_ref())
        .map_or("", |boundary| boundary.trust_domain.as_str());
    let route = arguments.route.as_deref().unwrap_or(shared_name);
    present(&[Message::Success(format!(
        "Added {} from {} as route {}",
        single_line(shared_name),
        single_line(shared_by),
        single_line(route)
    ))])
}

/// Reads the share string from `file`, or asks for it hidden on the terminal.
fn read_share_string(file: Option<&Path>, format: OutputFormat) -> anyhow::Result<String> {
    if let Some(path) = file {
        return std::fs::read_to_string(path)
            .map(|text| text.trim().to_owned())
            .with_context(|| format!("read the share string file {}", path.display()));
    }
    if format == OutputFormat::Yaml
        || controlling_terminal_condition() != TerminalCondition::Interactive
    {
        anyhow::bail!(
            "no share string; pass --share-string-file, or run in a terminal to enter it"
        );
    }
    let text = open_terminal().secret(&InputPrompt::new("Share string (hidden)"))?;
    Ok(text.trim().to_owned())
}

/// Revokes a share, after the operator confirms or with `--yes`.
async fn share_revoke(arguments: ShareRevokeArgs, format: OutputFormat) -> anyhow::Result<()> {
    require_consent(
        arguments.yes,
        format,
        "revoking a model share needs a terminal; run in a terminal or pass --yes to revoke it without confirmation",
        "revoking a model share needs confirmation, which --yaml never asks for; pass --yes to revoke it",
    )?;

    let manager = arguments.manager.connect().await?;
    let shares = list_shares(&manager).await?;
    let view = resolve(ReferenceKind::ModelShare, &arguments.reference, &shares)?;
    let id = single_line(view.id());
    let shared_with = single_line(view.name());
    if !arguments.yes {
        confirm(format!(
            "Revoke share {id} with {shared_with}? Their model stops working and the share can't \
             be restored."
        ))?;
    }

    let revoked = manager
        .shares()
        .revoke_model_share(RevokeModelShareRequest {
            model_share_id: view.id().to_owned(),
        })
        .await
        .map_err(call_failed(
            DeploymentGroup::Share,
            format!("revoke share {id}"),
        ))?
        .into_inner();

    if format == OutputFormat::Yaml {
        return write_yaml(&revoked);
    }
    present(&[Message::Success(format!(
        "Revoked share {id} with {shared_with}"
    ))])
}

/// Reads every model share with its usage, newest first.
async fn list_shares(manager: &Manager) -> Result<Vec<ModelShareView>, ManagementError> {
    manager
        .shares()
        .list_model_shares(ListModelSharesRequest {})
        .await
        .map(|response| response.into_inner().shares)
        .map_err(call_failed(DeploymentGroup::Share, "list model shares"))
}

/// Reads the site's inference routes.
async fn list_routes(manager: &Manager) -> Result<Vec<InferenceRouteView>, ManagementError> {
    manager
        .routes()
        .list_routes(ListRoutesRequest {})
        .await
        .map(|response| response.into_inner().routes)
        .map_err(call_failed(DeploymentGroup::Share, "list inference routes"))
}

/// Reads the route names by route id. Names only decorate the output, so a failed read is logged
/// and leaves every route shown by its id.
async fn load_route_names(manager: &Manager) -> HashMap<String, String> {
    match list_routes(manager).await {
        Ok(routes) => routes
            .into_iter()
            .filter_map(|view| view.route)
            .map(|route| (route.inference_route_id, route.name))
            .collect(),
        Err(error) => {
            tracing::debug!(%error, "inference route names unavailable; showing ids");
            HashMap::new()
        }
    }
}

/// Builds the shares table, header first.
fn table(shares: &[ModelShareView], routes: &HashMap<String, String>) -> Message {
    let rows = shares
        .iter()
        .filter_map(|view| Some((view.share.as_ref()?, view.usage.unwrap_or_default())))
        .map(|(share, usage)| {
            let route = routes
                .get(&share.inference_route_id)
                .unwrap_or(&share.inference_route_id);
            vec![
                single_line(&share.model_share_id),
                single_line(&share.shared_name),
                single_line(route),
                single_line(&share.shared_with),
                if share.revoked_at.is_some() {
                    "Revoked"
                } else {
                    "Active"
                }
                .to_owned(),
                time_label(share.first_used_at.as_ref()),
                time_label(usage.last_used_at.as_ref()),
                usage.request_count.to_string(),
            ]
        })
        .collect();

    Message::Table {
        header: [
            "ID",
            "NAME",
            "ROUTE",
            "WITH",
            "STATE",
            "FIRST USE",
            "LAST USE",
            "REQUESTS",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        rows,
    }
}

/// A time as UTC RFC 3339, or `-` when there is none.
fn time_label(at: Option<&Timestamp>) -> String {
    at.and_then(|at| {
        OffsetDateTime::from_unix_timestamp(at.seconds)
            .ok()?
            .format(&Rfc3339)
            .ok()
    })
    .unwrap_or_else(|| "-".to_owned())
}

/// Asks the operator on the terminal to confirm a revocation, cancelling by default.
fn confirm(question: String) -> anyhow::Result<()> {
    if open_terminal().confirm(&ConfirmPrompt::new(question, false))? {
        Ok(())
    } else {
        Err(PromptError::Cancelled.into())
    }
}

/// A share is named by its id, or by who it is for.
impl Referable for ModelShareView {
    fn id(&self) -> &str {
        self.share
            .as_ref()
            .map_or("", |share| share.model_share_id.as_str())
    }

    fn name(&self) -> &str {
        self.share
            .as_ref()
            .map_or("", |share| share.shared_with.as_str())
    }
}

/// A route is named by its name alone, which also serves as its id.
impl Referable for InferenceRouteView {
    fn id(&self) -> &str {
        self.name()
    }

    fn name(&self) -> &str {
        self.route.as_ref().map_or("", |route| route.name.as_str())
    }
}
