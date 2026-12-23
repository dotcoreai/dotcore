//! Manages inference API keys for the running site.
//!
//! Creation is the only chance to see a key's secret. Listing and revoking keys use their
//! non-secret metadata, and revocation requires the stable ID and the operator's consent.

use anyhow::Context;
use clap::{Args, Subcommand};
use dotcore_proto::{
    dotcore::access::v1::{
        ApiKey, CreateApiKeyRequest, ListApiKeysRequest, ListApiKeysResponse, RevokeApiKeyRequest,
    },
    google::protobuf::Timestamp,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    management::{
        DeploymentGroup, ManagementError, Manager, ManagerArgs, call_failed, single_line,
    },
    output::{OutputFormat, confirm, present, require_consent, rfc3339, write_yaml},
    parameters::SECRET_MASK,
    reference::Referable,
    terminal::Message,
};

/// Commands for managing inference API keys.
#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub struct ApiKeyCommand {
    #[command(subcommand)]
    command: Option<ApiKeySubcommand>,
}

#[derive(Debug, Subcommand)]
enum ApiKeySubcommand {
    /// Create an API key for inference and show its secret once
    ///
    /// Save the secret now. The site never returns it again. YAML output masks it unless
    /// you pass --reveal-secrets at creation.
    Create(CreateArgs),

    /// List API keys and their metadata without secrets
    #[command(alias = "ls")]
    List(ListArgs),

    /// Revoke an API key by ID after confirmation
    ///
    /// The key stops working permanently. Use the ID shown in the list, not the secret.
    Revoke(RevokeArgs),
}

impl ApiKeyCommand {
    /// Runs the chosen action against the site's management API.
    pub(crate) async fn dispatch(self, format: OutputFormat) -> anyhow::Result<()> {
        match self.command {
            Some(ApiKeySubcommand::Create(arguments)) => create(arguments, format).await,
            Some(ApiKeySubcommand::List(arguments)) => list(arguments, format).await,
            Some(ApiKeySubcommand::Revoke(arguments)) => revoke(arguments, format).await,
            None => anyhow::bail!("API key command requires an action"),
        }
    }
}

/// Reads the metadata the site owner may manage, for listing and completion.
pub(crate) async fn list_keys(manager: &Manager) -> Result<ListApiKeysResponse, ManagementError> {
    manager
        .api_keys()
        .list_api_keys(ListApiKeysRequest {})
        .await
        .map(tonic::Response::into_inner)
        .map_err(call_failed(DeploymentGroup::ApiKey, "list API keys"))
}

#[derive(Debug, Args)]
struct CreateArgs {
    /// Display name of the new key.
    #[arg(long, value_name = "NAME")]
    name: String,

    /// When the key stops working, as an RFC 3339 timestamp. Omit for no expiry.
    #[arg(long, value_name = "TIMESTAMP", value_parser = parse_expiry)]
    expires_at: Option<Timestamp>,

    /// Include the secret in YAML output instead of masking it.
    #[arg(long)]
    reveal_secrets: bool,

    #[command(flatten)]
    manager: ManagerArgs,
}

#[derive(Debug, Args)]
struct ListArgs {
    #[command(flatten)]
    manager: ManagerArgs,
}

#[derive(Debug, Args)]
struct RevokeArgs {
    /// Stable ID of the key to revoke.
    #[arg(value_name = "API_KEY_ID")]
    id: String,

    /// Revoke without asking for confirmation.
    #[arg(long)]
    yes: bool,

    #[command(flatten)]
    manager: ManagerArgs,
}

async fn create(arguments: CreateArgs, format: OutputFormat) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let mut response = manager
        .api_keys()
        .create_api_key(CreateApiKeyRequest {
            name: arguments.name,
            expires_at: arguments.expires_at,
        })
        .await
        .map_err(call_failed(DeploymentGroup::ApiKey, "create an API key"))?
        .into_inner();
    let key = response
        .key
        .as_ref()
        .context("the manager answered without the created API key")?;
    anyhow::ensure!(
        !response.secret.is_empty(),
        "the manager returned no secret for the created API key"
    );

    if format == OutputFormat::Yaml {
        if !arguments.reveal_secrets {
            response.secret = SECRET_MASK.to_owned();
        }
        return write_yaml(&response);
    }
    present(&[
        Message::Success(format!("Created API key {}", key_label(key))),
        Message::Info("Save this secret now. It is shown only once:".to_owned()),
        Message::Command(response.secret),
    ])
}

async fn list(arguments: ListArgs, format: OutputFormat) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let response = list_keys(&manager).await?;
    if format == OutputFormat::Yaml {
        return write_yaml(&response);
    }
    if response.keys.is_empty() {
        return present(&[Message::Info("No API keys".to_owned())]);
    }
    present(&[key_table(&response.keys)])
}

async fn revoke(arguments: RevokeArgs, format: OutputFormat) -> anyhow::Result<()> {
    require_consent(
        arguments.yes,
        format,
        "revoking an API key needs a terminal; run in a terminal or pass --yes to revoke it without confirmation",
        "revoking an API key needs confirmation, which --yaml never asks for; pass --yes to revoke it",
    )?;

    let manager = arguments.manager.connect().await?;
    if !arguments.yes {
        let response = list_keys(&manager).await?;
        let key = response
            .keys
            .iter()
            .find(|key| key.api_key_id == arguments.id)
            .context("API key not found; see `dotc api-key list`")?;
        confirm(format!(
            "Revoke API key {}? It will stop working and can't be restored.",
            key_label(key)
        ))?;
    }
    let response = manager
        .api_keys()
        .revoke_api_key(RevokeApiKeyRequest {
            api_key_id: arguments.id,
        })
        .await
        .map_err(call_failed(DeploymentGroup::ApiKey, "revoke API key"))?
        .into_inner();
    let key = response
        .key
        .as_ref()
        .context("the manager answered without the revoked API key")?;

    if format == OutputFormat::Yaml {
        return write_yaml(&response);
    }
    present(&[Message::Success(format!(
        "Revoked API key {}",
        key_label(key)
    ))])
}

fn key_table(keys: &[ApiKey]) -> Message {
    Message::Table {
        header: ["ID", "NAME", "CREATED", "EXPIRES", "LAST USED", "REVOKED"]
            .map(str::to_owned)
            .to_vec(),
        rows: keys
            .iter()
            .map(|key| {
                vec![
                    single_line(&key.api_key_id),
                    single_line(&key.name),
                    time_label(key.created_at.as_ref()),
                    time_label(key.expires_at.as_ref()),
                    time_label(key.last_used_at.as_ref()),
                    time_label(key.revoked_at.as_ref()),
                ]
            })
            .collect(),
    }
}

fn key_label(key: &ApiKey) -> String {
    format!(
        "{} ({})",
        single_line(&key.name),
        single_line(&key.api_key_id)
    )
}

fn time_label(at: Option<&Timestamp>) -> String {
    at.and_then(rfc3339).unwrap_or_else(|| "-".to_owned())
}

fn parse_expiry(value: &str) -> Result<Timestamp, &'static str> {
    let time = OffsetDateTime::parse(value, &Rfc3339).map_err(
        |_| "expected an RFC 3339 timestamp with a time zone, such as 2030-01-02T03:04:05Z",
    )?;
    Ok(Timestamp {
        seconds: time.unix_timestamp(),
        nanos: time.nanosecond() as i32,
    })
}

impl Referable for ApiKey {
    fn id(&self) -> &str {
        &self.api_key_id
    }

    fn name(&self) -> &str {
        &self.name
    }
}
