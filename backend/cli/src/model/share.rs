//! Manages the model shares of a running site through the site manager's management API: a
//! share lets a friend's Dotcore site call one of the site's models. These are the `share`
//! commands of the model group.
//!
//! A share is created for an inference route named by its name, and prints its share string
//! once; a share is named by its id or by who it's for. The other way round, a share string a
//! friend sent adds their model to this site and waits until it is ready; however it ends, the
//! add says what became of the model and its exit code tells the outcome apart. On a terminal the
//! commands print tables and messages, and as plain text without one. Asked for YAML, every
//! command prints the manager's own response instead (the friend's model as a deployment
//! document for an add).

use std::{
    collections::HashMap,
    error::Error,
    fmt,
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
            AlreadyAddedSharedModel, CheckSharedModelAddSupportRequest, CheckSharedModelRequest,
            CreateModelDeploymentRequest, CreateSharedModelDeploymentRequest, DirectRouteExposure,
            ModelDeployment, ModelDeploymentExposure, create_model_deployment_request,
            model_deployment_exposure,
        },
    },
    google::protobuf::Timestamp,
};

use crate::{
    management::{
        DeploymentDocument, DeploymentGroup, ManagementError, Manager, ManagerArgs, WaitError,
        WaitTimeout, call_failed, single_line, wait_for,
    },
    output::{LazyTerminal, OutputFormat, confirm, present, require_consent, rfc3339, write_yaml},
    reference::{Referable, ReferenceKind, resolve},
    terminal::{
        InputPrompt, Message, TerminalCondition, controlling_terminal_condition, open_terminal,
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
    /// Waits for the connection to their site and checks that the share works, then until the
    /// model is ready or fails, showing its start steps. A share already added is reported with
    /// its route, or as its deployment when no route serves it, and not added twice, whatever
    /// --route asks for. The share string is the argument, or a file's content, or asked for on
    /// a terminal, hidden. An argument stays in the shell history.
    ///
    /// However it ends, it says what became of the model. Exits 0 once the model is ready or
    /// was already added, 124 when it is added but --timeout passes before it is ready, 69 when
    /// no site manager answers, and 1 when the add fails or its outcome is uncertain.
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
            None => anyhow::bail!("model share command requires an action"),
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
    /// The share string the friend sent.
    #[arg(value_name = "SHARE_STRING", conflicts_with = "share_string_file")]
    share_string: Option<String>,

    /// Name of the route that serves the model; the shared name by default, suffixed when taken.
    #[arg(long, value_name = "ROUTE")]
    route: Option<String>,

    /// Allow anonymous use of the new route on a protected site.
    #[arg(long)]
    allow_anonymous: bool,

    /// Confirm anyone who can reach this site may use your friend's grant.
    #[arg(long)]
    confirm_anonymous: bool,

    /// Display name of the deployment.
    #[arg(long)]
    name: Option<String>,

    /// File holding the share string, read instead of asking for it.
    #[arg(long, value_name = "PATH")]
    share_string_file: Option<PathBuf>,

    /// Stop waiting for the model to be ready after this long, such as 90s, 30m or 2h, and exit
    /// with code 124.
    #[arg(long, value_name = "DURATION")]
    timeout: Option<WaitTimeout>,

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

/// Adds a friend's model from a share string and reports whether it is ready or already added.
/// A failed or uncertain add returns a [`ShareAddError`] describing the outcome.
async fn share_add(arguments: ShareAddArgs, format: OutputFormat) -> anyhow::Result<()> {
    let not_added = |source: anyhow::Error| ShareAddError::new(ShareAddOutcome::NotAdded, source);
    let share_string = match arguments.share_string {
        Some(share_string) => share_string.trim().to_owned(),
        None => {
            read_share_string(arguments.share_string_file.as_deref(), format).map_err(not_added)?
        }
    };
    let manager =
        arguments.manager.connect().await.map_err(|error| {
            ShareAddError::new(ShareAddOutcome::ManagerUnreachable, error.into())
        })?;

    // The installed client can be newer than the running manager after an update.
    manager
        .models()
        .check_shared_model_add_support(CheckSharedModelAddSupportRequest {})
        .await
        .map_err(|status| {
            if status.code() == tonic::Code::Unimplemented {
                not_added(anyhow::anyhow!(
                    "restart Dotcore to enable adding shared models, then try again"
                ))
            } else {
                not_added(
                    call_failed(DeploymentGroup::Model, "check shared model support")(status)
                        .into(),
                )
            }
        })?;

    let protected = manager
        .protected_site()
        .await
        .map_err(call_failed(DeploymentGroup::Model, "read sign-in status"))
        .map_err(|error| not_added(error.into()))?;
    let mut route = arguments.route;
    let mut confirmed = false;
    if !protected || arguments.allow_anonymous {
        let offer = manager
            .models()
            .check_shared_model(CheckSharedModelRequest {
                share_string: share_string.clone(),
            })
            .await
            .map_err(call_failed(
                DeploymentGroup::Model,
                "check a friend's model",
            ))
            .map_err(|error| not_added(error.into()))?
            .into_inner();
        if offer.already_added.is_none() {
            let name = route.or(offer.proposed_route_name).ok_or_else(|| {
                not_added(anyhow::anyhow!("the manager did not suggest a route name"))
            })?;
            if !arguments.confirm_anonymous {
                let warning = "Anyone who can reach this site could use your friend's model. Pass --confirm-anonymous to allow this.";
                require_consent(false, format, warning, warning)?;
                confirm(format!(
                    "Let anyone who can reach this site use {} from {} via route {}?",
                    single_line(&offer.shared_name),
                    single_line(&offer.shared_by),
                    single_line(&name)
                ))?;
            }
            route = Some(name);
            confirmed = true;
        }
    }

    let response = manager
        .models()
        .create_model_deployment(CreateModelDeploymentRequest {
            source: Some(create_model_deployment_request::Source::Shared(
                CreateSharedModelDeploymentRequest { share_string },
            )),
            exposure: route.as_ref().map(|route| ModelDeploymentExposure {
                kind: Some(model_deployment_exposure::Kind::Direct(
                    DirectRouteExposure {
                        route_name: route.clone(),
                        allow_anonymous: protected && arguments.allow_anonymous,
                        confirm_anonymous_upstream: confirmed,
                    },
                )),
            }),
            model_deployment_name: arguments.name,
        })
        .await
        .map_err(|status| {
            // Only a definite refusal rules out a save before the reply was lost.
            let outcome = match status.code() {
                tonic::Code::InvalidArgument
                | tonic::Code::FailedPrecondition
                | tonic::Code::AlreadyExists
                | tonic::Code::PermissionDenied
                | tonic::Code::Unauthenticated
                | tonic::Code::NotFound
                | tonic::Code::Unimplemented => ShareAddOutcome::NotAdded,
                _ => ShareAddOutcome::Unconfirmed,
            };
            let error = call_failed(DeploymentGroup::Model, "add a friend's model")(status);
            ShareAddError::new(outcome, error.into())
        })?
        .into_inner();
    let Some(deployment) = response.deployment else {
        return Err(ShareAddError::new(
            ShareAddOutcome::Unconfirmed,
            anyhow::anyhow!("the manager answered without the added deployment"),
        )
        .into());
    };
    if let Some(already_added) = response.already_added {
        return report_already_added(&manager, deployment, &already_added, format).await;
    }

    wait_for(
        &manager,
        &mut LazyTerminal::new(),
        deployment,
        arguments.timeout.as_ref(),
        format,
    )
    .await
    .map_err(|error| match error.downcast_ref::<WaitError>() {
        Some(wait) => {
            let name = wait.subject().name.clone();
            let outcome = if matches!(wait, WaitError::TimedOut { .. }) {
                ShareAddOutcome::NotReadyYet { name }
            } else {
                ShareAddOutcome::NotReady { name }
            };
            ShareAddError::new(outcome, error).into()
        }
        // An interrupt or an unexpected answer ends the add as it is.
        None => error,
    })
}

/// How adding a friend's model ended when it is neither ready nor already added: its outcome,
/// with the failure behind it as its source.
#[derive(Debug)]
pub(crate) struct ShareAddError {
    pub(crate) outcome: ShareAddOutcome,
    pub(crate) source: anyhow::Error,
}

impl ShareAddError {
    pub(crate) fn new(outcome: ShareAddOutcome, source: anyhow::Error) -> Self {
        Self { outcome, source }
    }
}

impl fmt::Display for ShareAddError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.outcome {
            ShareAddOutcome::ManagerUnreachable => {
                write!(
                    formatter,
                    "the friend's model was not added: no site manager answered"
                )
            }
            ShareAddOutcome::NotAdded => write!(formatter, "the friend's model was not added"),
            ShareAddOutcome::Unconfirmed => write!(
                formatter,
                "could not confirm whether the friend's model was added; check Models or safely retry the same share"
            ),
            ShareAddOutcome::NotReadyYet { name } => {
                write!(
                    formatter,
                    "{} is added but not ready yet",
                    single_line(name)
                )
            }
            ShareAddOutcome::NotReady { name } => {
                write!(formatter, "{} is added but not ready", single_line(name))
            }
        }
    }
}

impl Error for ShareAddError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// What became of a friend's model whose add ended neither ready nor already added.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ShareAddOutcome {
    /// No site manager answered, so nothing was added.
    ManagerUnreachable,

    /// Nothing was added: the share string couldn't be read or the manager refused it.
    NotAdded,

    /// The request may have succeeded without a usable reply.
    Unconfirmed,

    /// The model was added, but the time limit passed before it was ready.
    NotReadyYet { name: String },

    /// The model was added, but the wait ended without it ready: it failed, was paused or
    /// removed, or the manager went away.
    NotReady { name: String },
}

impl ShareAddOutcome {
    /// The process exit code the outcome asks for, when it has one of its own.
    pub(crate) fn exit_code(&self) -> Option<u8> {
        // Distinct from 1 so that callers can tell a missing site manager from a refused share.
        matches!(self, Self::ManagerUnreachable).then_some(69)
    }
}

/// Reports the friend's model the site had already added from the same share: its route, or the
/// deployment itself when no route serves it, or its document when asked for YAML.
async fn report_already_added(
    manager: &Manager,
    deployment: ModelDeployment,
    already_added: &AlreadyAddedSharedModel,
    format: OutputFormat,
) -> anyhow::Result<()> {
    if format == OutputFormat::Yaml {
        let nodes = manager.node_names().await;
        return write_yaml(&DeploymentDocument::new(deployment, &nodes));
    }
    let added_as = match &already_added.route_name {
        Some(route_name) => single_line(route_name),
        None => format!(
            "{} ({}), which no route serves",
            single_line(&deployment.model_deployment_name),
            single_line(&deployment.model_deployment_id)
        ),
    };
    present(&[Message::Success(format!("Already added as {added_as}"))])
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
            "no share string; pass it as an argument or with --share-string-file, or run in a terminal to enter it"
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
                } else if share.accepted_at.is_some() {
                    "Added"
                } else {
                    "Waiting"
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
    at.and_then(rfc3339).unwrap_or_else(|| "-".to_owned())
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
