//! The connection that commands open to the running site manager's management API, and the rules
//! deployment management shares for reporting what the manager refused.
//!
//! The address comes from a flag or the environment and takes an optional `http://` scheme; this
//! is the only place that decides the transport and the credential. On the machine of a running
//! site, calls carry the site's local credential, but only to an address the site recorded with it.

mod deployment;
mod document;
mod logs;
mod wait;

use std::{
    collections::HashMap,
    fmt,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    str::FromStr,
    sync::OnceLock,
    time::Duration,
};

use clap::Args;
use dotcore::{
    AccessStoreError, LocalCredential,
    composition::{DEFAULT_MANAGEMENT_ADDR, MANAGEMENT_ADDR_ENV},
};
use dotcore_domain::{deployment::secret::SecretValue, real_time};
use dotcore_proto::dotcore::{
    access::v1::{
        GetSignInStatusRequest, IssueCodingAgentCredentialRequest,
        api_key_service_client::ApiKeyServiceClient,
        coding_agent_credential_service_client::CodingAgentCredentialServiceClient,
        model_share_service_client::ModelShareServiceClient,
        session_service_client::SessionServiceClient,
    },
    application::v1::application_deployment_service_client::ApplicationDeploymentServiceClient,
    catalog::v1::catalog_service_client::CatalogServiceClient,
    inference::v1::route_service_client::RouteServiceClient,
    model::v1::model_deployment_service_client::ModelDeploymentServiceClient,
    scheduling::v1::scheduling_rule_service_client::SchedulingRuleServiceClient,
    site::v1::{
        ConfiguredExecutionTarget, ListConfiguredExecutionTargetsRequest,
        site_membership_service_client::SiteMembershipServiceClient,
        site_service_client::SiteServiceClient,
    },
    watch::v1::resource_watch_service_client::ResourceWatchServiceClient,
};
use tonic::{
    Code, Request, Status,
    codegen::http::uri::InvalidUri,
    metadata::{Ascii, MetadataValue},
    service::{Interceptor, interceptor::InterceptedService},
    transport::{Channel, Endpoint, Uri},
};

use crate::failure::shell_word;

pub(crate) use deployment::{
    Lifecycle, ManagedDeployment, change_lifecycle, find_deployment, list_deployments, teardown,
};
pub(crate) use document::{DeploymentDocument, DeploymentListDocument};
pub(crate) use logs::{
    LogEntry, LogEvent, LogEvents, LogPage, LogPosition, LogSource, LogSourceState,
    LoggedDeployment, LogsArgs, deployment_logs,
};
pub(crate) use wait::{
    DeploymentFailure, WaitArgs, WaitError, WaitState, WaitTimeout, WaitView, WaitedDeployment,
    deployment_wait, elapsed, wait_for,
};

/// How long a management address lookup or a connection attempt may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The `--manager` flag of every command that calls the running site manager.
#[derive(Debug, Args)]
pub(crate) struct ManagerArgs {
    /// Management address of the running site manager, as host:port or http://host:port.
    #[arg(
        long = "manager",
        env = MANAGEMENT_ADDR_ENV,
        value_name = "ADDRESS",
        default_value = DEFAULT_MANAGEMENT_ADDR,
        // Last in every command's option list, after the root options.
        display_order = 1000
    )]
    pub(crate) manager: ManagerAddress,
}

impl ManagerArgs {
    /// Connects to the manager the flag names.
    pub(crate) async fn connect(&self) -> Result<Manager, ManagementError> {
        Manager::connect(&self.manager).await
    }
}

/// A validated management address, always shown as `http://host:port`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ManagerAddress {
    uri: Uri,
}

impl FromStr for ManagerAddress {
    type Err = AddressError;

    /// Accepts `host:port` or `http://host:port`; any other scheme, a missing port, a path, a
    /// query, or user information is refused.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.is_empty() {
            return Err(AddressError::Empty);
        }
        let parsed = text
            .parse::<Uri>()
            .map_err(|source| AddressError::Invalid {
                address: text.to_owned(),
                source,
            })?;
        if let Some(scheme) = parsed.scheme_str().filter(|scheme| *scheme != "http") {
            return Err(AddressError::UnsupportedScheme {
                address: text.to_owned(),
                scheme: scheme.to_owned(),
            });
        }
        let shape = || AddressError::Shape {
            address: text.to_owned(),
        };
        let authority = parsed
            .authority()
            .filter(|authority| authority.port_u16().is_some() && !authority.as_str().contains('@'))
            .ok_or_else(shape)?;
        if parsed
            .path_and_query()
            .is_some_and(|path| path.as_str() != "/")
        {
            return Err(shape());
        }

        let uri = Uri::builder()
            .scheme("http")
            .authority(authority.clone())
            .path_and_query("/")
            .build()
            .map_err(|_| shape())?;
        Ok(Self { uri })
    }
}

impl ManagerAddress {
    /// Finds a recorded numeric destination for this address. For a name, only an exact match
    /// among the resolved sockets can carry the credential.
    pub(crate) async fn recorded_socket(&self, recorded: &[SocketAddr]) -> Option<SocketAddr> {
        let authority = self.uri.authority()?;
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']');
        let port = authority.port_u16()?;
        if let Ok(ip) = host.parse::<IpAddr>() {
            let socket = SocketAddr::new(ip, port);
            return recorded.contains(&socket).then_some(socket);
        }
        if !recorded.iter().any(|socket| socket.port() == port) {
            return None;
        }

        let mut resolved = real_time::bound(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .ok()?
            .ok()?;
        // The numeric HTTP endpoint cannot carry IPv6 scope or flow information.
        resolved.find(|socket| {
            *socket == SocketAddr::new(socket.ip(), port) && recorded.contains(socket)
        })
    }
}

impl fmt::Display for ManagerAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.uri.authority() {
            Some(authority) => write!(formatter, "http://{authority}"),
            None => write!(formatter, "{}", self.uri),
        }
    }
}

/// The site folder whose local credential commands send to the manager, set once from the root
/// path options before any command runs.
static LOCAL_SITE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Names the site folder whose local credential management calls may carry.
pub(crate) fn use_local_site(site_dir: PathBuf) {
    // The first folder wins; a process serves one command.
    let _ = LOCAL_SITE_DIR.set(site_dir);
}

/// A channel to the manager that adds the local credential, when there is one, to every call.
pub(crate) type ManagerChannel = InterceptedService<Channel, LocalAuthorization>;

/// Adds the local credential to calls only over a channel pinned to its recorded destination.
#[derive(Clone, Debug, Default)]
pub(crate) struct LocalAuthorization {
    destination: Option<(SocketAddr, MetadataValue<Ascii>)>,
}

impl LocalAuthorization {
    /// Authorizes the recorded socket for `address`, if the running site at `site_dir` has one.
    async fn for_address(
        address: &ManagerAddress,
        site_dir: &Path,
    ) -> Result<Self, ManagementError> {
        let Some(credential) = read_local_credential(site_dir).await? else {
            return Ok(Self::default());
        };
        let Some(socket) = address.recorded_socket(credential.addresses()).await else {
            return Ok(Self::default());
        };

        Self::at_socket(socket, &credential, site_dir)
    }

    fn at_socket(
        socket: SocketAddr,
        credential: &LocalCredential,
        site_dir: &Path,
    ) -> Result<Self, ManagementError> {
        let mut header = format!("Bearer {}", credential.credential().expose())
            .parse::<MetadataValue<Ascii>>()
            .map_err(|_| ManagementError::LocalCredentialInvalid {
                site_dir: site_dir.to_owned(),
            })?;
        header.set_sensitive(true);
        Ok(Self {
            destination: Some((socket, header)),
        })
    }

    fn endpoint(&self, requested: &ManagerAddress) -> Endpoint {
        match &self.destination {
            // Use the checked socket on every connection, without resolving the name again.
            Some((socket, _)) => Endpoint::from_shared(format!("http://{socket}"))
                .expect("a numeric socket is a valid HTTP endpoint"),
            None => Endpoint::from(requested.uri.clone()),
        }
    }
}

impl Interceptor for LocalAuthorization {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        if let Some((_, header)) = &self.destination {
            request
                .metadata_mut()
                .insert("authorization", header.clone());
        }
        Ok(request)
    }
}

/// Reads trusted local destinations without contacting a service.
pub(crate) async fn read_local_credential(
    site_dir: &Path,
) -> Result<Option<LocalCredential>, ManagementError> {
    let root = site_dir.to_owned();
    real_time::bound(
        CONNECT_TIMEOUT,
        tokio::task::spawn_blocking(move || LocalCredential::read(&root)),
    )
    .await
    .map_err(|_| ManagementError::LocalCredentialReadTimedOut {
        site_dir: site_dir.to_owned(),
    })?
    .map_err(|source| ManagementError::LocalCredentialReadTask {
        site_dir: site_dir.to_owned(),
        source,
    })?
    .map_err(|source| ManagementError::LocalCredentialUnreadable {
        site_dir: site_dir.to_owned(),
        source,
    })
}

/// An open connection to the site manager's management API.
#[derive(Clone, Debug)]
pub(crate) struct Manager {
    channel: ManagerChannel,
}

impl Manager {
    /// Connects to the manager, failing when it cannot be reached within a few seconds. Calls
    /// carry the local credential of the site the root path options name, when it recorded the
    /// address.
    pub(crate) async fn connect(address: &ManagerAddress) -> Result<Self, ManagementError> {
        Self::connect_for_site(address, LOCAL_SITE_DIR.get().map(PathBuf::as_path)).await
    }

    /// Connects using the selected site's local credential only when it recorded this address.
    pub(crate) async fn connect_for_site(
        address: &ManagerAddress,
        site_dir: Option<&Path>,
    ) -> Result<Self, ManagementError> {
        let authorization = match site_dir {
            Some(site_dir) => LocalAuthorization::for_address(address, site_dir).await?,
            None => LocalAuthorization::default(),
        };
        Self::connect_authorized(address, authorization).await
    }

    /// Obtains an inference-only credential without honoring remote manager overrides.
    pub(crate) async fn issue_coding_agent_credential(
        site_dir: &Path,
        local: &LocalCredential,
        process: IssueCodingAgentCredentialRequest,
    ) -> anyhow::Result<SecretValue> {
        let socket = local
            .addresses()
            .iter()
            .copied()
            .find(|socket| {
                *socket == SocketAddr::new(socket.ip(), socket.port()) && socket.port() != 0
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "the site did not record a local management address; restart the site"
                )
            })?;
        let address: ManagerAddress = socket.to_string().parse()?;
        let authorization = LocalAuthorization::at_socket(socket, local, site_dir)?;
        let manager = Self::connect_authorized(&address, authorization).await?;
        let mut client = CodingAgentCredentialServiceClient::new(manager.channel);
        let response = real_time::bound(
            Duration::from_secs(10),
            client.issue_coding_agent_credential(process),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!("timed out obtaining an inference credential for the coding agent")
        })?
        .map_err(|status| {
            anyhow::anyhow!(
                "cannot obtain an inference credential for the coding agent: {}",
                status.message()
            )
        })?;
        Ok(SecretValue::new(response.into_inner().credential))
    }

    async fn connect_authorized(
        address: &ManagerAddress,
        authorization: LocalAuthorization,
    ) -> Result<Self, ManagementError> {
        let channel = authorization
            .endpoint(address)
            .connect_timeout(CONNECT_TIMEOUT)
            .connect()
            .await
            .map_err(|source| ManagementError::Unreachable {
                address: address.clone(),
                source,
            })?;
        Ok(Self {
            channel: InterceptedService::new(channel, authorization),
        })
    }

    /// Returns a client of the membership service, which adds machines to the running site and
    /// removes them.
    pub(crate) fn membership(&self) -> SiteMembershipServiceClient<ManagerChannel> {
        SiteMembershipServiceClient::new(self.channel.clone())
    }

    /// Returns a client of the site service, which lists the site's machines.
    pub(crate) fn site(&self) -> SiteServiceClient<ManagerChannel> {
        SiteServiceClient::new(self.channel.clone())
    }

    /// Returns a client of the catalog service, which lists what the site can deploy.
    pub(crate) fn catalog(&self) -> CatalogServiceClient<ManagerChannel> {
        CatalogServiceClient::new(self.channel.clone())
    }

    /// Returns a client of the model deployment service.
    pub(crate) fn models(&self) -> ModelDeploymentServiceClient<ManagerChannel> {
        ModelDeploymentServiceClient::new(self.channel.clone())
    }

    /// Returns a client of the application deployment service.
    pub(crate) fn applications(&self) -> ApplicationDeploymentServiceClient<ManagerChannel> {
        ApplicationDeploymentServiceClient::new(self.channel.clone())
    }

    /// Returns a client of the inference route service, which lists the routes callers name.
    pub(crate) fn routes(&self) -> RouteServiceClient<ManagerChannel> {
        RouteServiceClient::new(self.channel.clone())
    }

    /// Returns a client of the resource watch service, which streams reads as they change.
    pub(crate) fn watch(&self) -> ResourceWatchServiceClient<ManagerChannel> {
        ResourceWatchServiceClient::new(self.channel.clone())
    }

    /// Returns a client of the scheduling rule service.
    pub(crate) fn scheduling(&self) -> SchedulingRuleServiceClient<ManagerChannel> {
        SchedulingRuleServiceClient::new(self.channel.clone())
    }

    /// Returns a client of the model share service, which lists, creates and revokes shares.
    pub(crate) fn shares(&self) -> ModelShareServiceClient<ManagerChannel> {
        ModelShareServiceClient::new(self.channel.clone())
    }

    pub(crate) async fn protected_site(&self) -> Result<bool, Status> {
        let status = SessionServiceClient::new(self.channel.clone())
            .get_sign_in_status(GetSignInStatusRequest {})
            .await?
            .into_inner();
        Ok(!status.authentication_disabled)
    }

    /// Returns a client that creates, lists and revokes inference API keys.
    pub(crate) fn api_keys(&self) -> ApiKeyServiceClient<ManagerChannel> {
        ApiKeyServiceClient::new(self.channel.clone())
    }

    /// Reads the node display names from the site's execution targets. Names only decorate the
    /// output, so a failed read is logged and leaves every node shown by its id.
    pub(crate) async fn node_names(&self) -> NodeNames {
        match SiteServiceClient::new(self.channel.clone())
            .list_configured_execution_targets(ListConfiguredExecutionTargetsRequest {})
            .await
        {
            Ok(response) => NodeNames::from_targets(&response.into_inner().execution_targets),
            Err(status) => {
                tracing::debug!(
                    code = ?status.code(),
                    message = status.message(),
                    "node names unavailable; showing node ids"
                );
                NodeNames::default()
            }
        }
    }
}

/// Node and execution target display names, for showing where a deployment runs.
#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct NodeNames {
    names: HashMap<String, String>,
    targets: HashMap<(String, String), String>,
}

impl NodeNames {
    /// Returns the node's display name, or its id when the manager did not name it.
    pub(crate) fn display<'a>(&'a self, node_id: &'a str) -> &'a str {
        self.name(node_id).unwrap_or(node_id)
    }

    /// Returns the execution target's display name, or its id when the target is no longer
    /// configured or the manager did not name it.
    pub(crate) fn target_display<'a>(&'a self, node_id: &str, target_id: &'a str) -> &'a str {
        self.target_name(node_id, target_id).unwrap_or(target_id)
    }

    /// Returns the node's display name, if the manager named it.
    pub(crate) fn name(&self, node_id: &str) -> Option<&str> {
        self.names.get(node_id).map(String::as_str)
    }

    /// Returns the execution target's display name, if the target is configured and named.
    pub(crate) fn target_name(&self, node_id: &str, target_id: &str) -> Option<&str> {
        self.targets
            .get(&(node_id.to_owned(), target_id.to_owned()))
            .map(String::as_str)
    }

    pub(crate) fn from_targets(configured: &[ConfiguredExecutionTarget]) -> Self {
        let targets = configured
            .iter()
            .filter(|target| !target.display_name.is_empty())
            .map(|target| {
                (
                    (
                        target.site_node_id.clone(),
                        target.execution_target_id.clone(),
                    ),
                    target.display_name.clone(),
                )
            })
            .collect();
        let names = configured
            .iter()
            .filter(|target| !target.site_node_display_name.is_empty())
            .map(|target| {
                (
                    target.site_node_id.clone(),
                    target.site_node_display_name.clone(),
                )
            })
            .collect();
        Self { names, targets }
    }

    /// The names the given configured targets carry.
    #[cfg(test)]
    pub(crate) fn of_targets(configured: &[ConfiguredExecutionTarget]) -> Self {
        Self::from_targets(configured)
    }
}

/// Which command group a reference or request belongs to, which picks its wording and the
/// command that lists its items.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeploymentGroup {
    Model,

    Application,

    Rule,

    Share,

    ApiKey,
}

impl DeploymentGroup {
    /// The operator word for one deployment, for example `model deployment`.
    pub(crate) fn noun(self) -> &'static str {
        match self {
            Self::Model => "model deployment",
            Self::Application => "application deployment",
            Self::Rule => "scheduling rule",
            Self::Share => "model share",
            Self::ApiKey => "API key",
        }
    }

    /// The operator word for one deployment with its article, for example `a model deployment`.
    pub(crate) fn indefinite_noun(self) -> &'static str {
        match self {
            Self::Model => "a model deployment",
            Self::Application => "an application deployment",
            Self::Rule => "a scheduling rule",
            Self::Share => "a model share",
            Self::ApiKey => "an API key",
        }
    }

    /// The copyable command that runs `verb` of the group on `argument`, quoting the argument
    /// when it needs it.
    pub(crate) fn command(self, verb: &str, argument: &str) -> String {
        let group = match self {
            Self::Model => "dotc model",
            Self::Application => "dotc application",
            Self::Rule => "dotc scheduler",
            Self::Share => "dotc model share",
            Self::ApiKey => "dotc api-key",
        };
        format!("{group} {verb} {}", shell_word(argument))
    }

    /// The command that lists the group's deployments.
    pub(crate) fn list_command(self) -> &'static str {
        match self {
            Self::Model => "dotc model list",
            Self::Application => "dotc application list",
            Self::Rule => "dotc scheduler list",
            Self::Share => "dotc model share list",
            Self::ApiKey => "dotc api-key list",
        }
    }
}

/// Builds the mapping of a failed management call to the error shown to the operator, naming
/// the request in operator words, for example `call_failed(DeploymentGroup::Model, "pause Gemma")`.
pub(crate) fn call_failed(
    group: DeploymentGroup,
    action: impl Into<String>,
) -> impl FnOnce(Status) -> ManagementError {
    move |status| ManagementError::Call {
        group,
        action: action.into(),
        code: status.code(),
        message: status.message().to_owned(),
    }
}

/// Collapses a free-text value to one line, treating control characters as spaces, so it cannot
/// forge an extra record line or break a terminal layout.
pub(crate) fn single_line(value: &str) -> String {
    value
        .split(|character: char| character.is_whitespace() || character.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A management address that `--manager` or `DOTCORE_MANAGEMENT_ADDR` cannot use.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AddressError {
    #[error("manager address is empty")]
    Empty,

    #[error("manager address {address:?} is not host:port or http://host:port")]
    Invalid {
        address: String,
        #[source]
        source: InvalidUri,
    },

    #[error("manager address {address:?} uses {scheme}://; the management API takes http:// only")]
    UnsupportedScheme { address: String, scheme: String },

    #[error("manager address {address:?} must be host:port or http://host:port")]
    Shape { address: String },
}

/// A failure talking to the site manager.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ManagementError {
    #[error("timed out reading the local credential of the site at {}", site_dir.display())]
    LocalCredentialReadTimedOut { site_dir: PathBuf },

    /// The manager did not accept a connection.
    #[error("cannot reach the manager at {address}")]
    Unreachable {
        address: ManagerAddress,
        #[source]
        source: tonic::transport::Error,
    },

    /// The worker reading the local credential did not complete.
    #[error("cannot finish reading the local credential of the site at {}; try the command again", site_dir.display())]
    LocalCredentialReadTask {
        site_dir: PathBuf,
        #[source]
        source: tokio::task::JoinError,
    },

    /// The running site's local credential can't be read, which only the site's owner can.
    #[error(
        "cannot read the local credential of the site at {}: only the site's owner can use dotc, on the machine where the site runs",
        site_dir.display()
    )]
    LocalCredentialUnreadable {
        site_dir: PathBuf,
        #[source]
        source: AccessStoreError,
    },

    /// The local credential isn't a valid header value.
    #[error("the local credential of the site at {} is not usable; restart the site", site_dir.display())]
    LocalCredentialInvalid { site_dir: PathBuf },

    /// The manager answered a request with an error status. The status message is kept as text
    /// because the status type renders its metadata in its own message.
    #[error("cannot {action}: the manager returned {code:?}: {message}")]
    Call {
        group: DeploymentGroup,
        action: String,
        code: Code,
        message: String,
    },

    /// The manager answered a lifecycle request without moving the deployment to the asked
    /// desired state.
    #[error("the manager did not accept the request to {action}; its desired state is {desired}")]
    NotAccepted { action: String, desired: String },
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};
    use dotcore_proto::dotcore::site::v1::ConfiguredExecutionTarget;

    use super::*;

    #[derive(Debug, Parser)]
    struct Harness {
        #[command(flatten)]
        manager: ManagerArgs,
    }

    fn address(text: &str) -> Result<String, String> {
        text.parse::<ManagerAddress>()
            .map(|address| address.to_string())
            .map_err(|error| error.to_string())
    }

    #[test]
    fn addresses_take_an_optional_http_scheme_and_normalize_to_it() {
        assert_eq!(
            address("127.0.0.1:50051"),
            Ok("http://127.0.0.1:50051".into())
        );
        assert_eq!(
            address("localhost:7000"),
            Ok("http://localhost:7000".into())
        );
        assert_eq!(address("[::1]:50051"), Ok("http://[::1]:50051".into()));
        assert_eq!(
            address("http://10.0.0.5:50051"),
            Ok("http://10.0.0.5:50051".into())
        );
        assert_eq!(
            address("http://10.0.0.5:50051/"),
            Ok("http://10.0.0.5:50051".into())
        );
    }

    #[test]
    fn addresses_without_a_port_or_with_extra_parts_are_refused() {
        assert_eq!(address(""), Err("manager address is empty".into()));
        assert_eq!(
            address("https://10.0.0.5:50051"),
            Err(
                "manager address \"https://10.0.0.5:50051\" uses https://; the management API \
                 takes http:// only"
                    .into()
            )
        );
        for shape in [
            "10.0.0.5",
            "http://10.0.0.5",
            "http://10.0.0.5:50051/api",
            "http://10.0.0.5:50051?x=1",
            "http://user@10.0.0.5:50051",
        ] {
            assert_eq!(
                address(shape),
                Err(format!(
                    "manager address {shape:?} must be host:port or http://host:port"
                )),
                "{shape}"
            );
        }
        assert_eq!(
            address("not an address"),
            Err("manager address \"not an address\" is not host:port or http://host:port".into())
        );
    }

    #[test]
    fn the_manager_flag_defaults_to_the_local_manager_and_reads_the_environment() {
        let command = Harness::command();
        let flag = command
            .get_arguments()
            .find(|argument| argument.get_id() == "manager")
            .expect("manager flag");

        assert_eq!(flag.get_long(), Some("manager"));
        assert_eq!(
            flag.get_env(),
            Some(std::ffi::OsStr::new("DOTCORE_MANAGEMENT_ADDR"))
        );
        assert_eq!(flag.get_default_values(), ["127.0.0.1:50051"]);
        assert_eq!(
            DEFAULT_MANAGEMENT_ADDR
                .parse::<ManagerAddress>()
                .expect("default address")
                .to_string(),
            "http://127.0.0.1:50051"
        );
    }

    #[test]
    fn the_manager_flag_parses_and_rejects_addresses_as_usage_errors() {
        let parsed = Harness::try_parse_from(["harness", "--manager", "10.0.0.5:50051"])
            .expect("valid address");
        assert_eq!(parsed.manager.manager.to_string(), "http://10.0.0.5:50051");

        let error = Harness::try_parse_from(["harness", "--manager", "10.0.0.5"])
            .expect_err("address without a port");
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn single_line_collapses_whitespace_and_control_characters() {
        assert_eq!(single_line("  a\n\tb \u{1b}[2J c\r\n"), "a b [2J c");
        assert_eq!(single_line("\n\u{7}"), "");
    }

    #[test]
    fn node_names_fall_back_to_the_node_id() {
        let target = |node: &str, name: &str| ConfiguredExecutionTarget {
            site_node_id: node.to_owned(),
            site_node_display_name: name.to_owned(),
            ..Default::default()
        };
        let names = NodeNames::from_targets(&[
            target("node-1", "gb10-host"),
            target("node-1", "gb10-host"),
            target("node-2", ""),
        ]);

        assert_eq!(names.display("node-1"), "gb10-host");
        assert_eq!(names.display("node-2"), "node-2");
        assert_eq!(names.display("node-3"), "node-3");
    }

    #[test]
    fn target_names_fall_back_to_the_target_id() {
        let target = |node: &str, id: &str, name: &str| ConfiguredExecutionTarget {
            site_node_id: node.to_owned(),
            execution_target_id: id.to_owned(),
            display_name: name.to_owned(),
            ..Default::default()
        };
        let names = NodeNames::from_targets(&[
            target("node-1", "target-a", "Docker applications"),
            target("node-2", "target-a", "Simulated models"),
            target("node-2", "target-b", ""),
        ]);

        assert_eq!(
            names.target_display("node-1", "target-a"),
            "Docker applications"
        );
        assert_eq!(
            names.target_display("node-2", "target-a"),
            "Simulated models"
        );
        assert_eq!(names.target_display("node-2", "target-b"), "target-b");
        assert_eq!(names.target_display("node-3", "target-c"), "target-c");
    }

    #[test]
    fn failed_calls_keep_the_code_and_the_manager_message() {
        let error =
            call_failed(DeploymentGroup::Model, "pause Gemma")(Status::failed_precondition(
                "model lifecycle operation is not valid for the current state",
            ));

        assert_eq!(
            error.to_string(),
            "cannot pause Gemma: the manager returned FailedPrecondition: model lifecycle \
             operation is not valid for the current state"
        );
    }

    #[tokio::test]
    async fn the_local_credential_goes_only_to_a_recorded_address() {
        let site = running_site(r#"["127.0.0.1:50051","[::1]:50052"]"#);

        for (requested, socket) in [
            ("127.0.0.1:50051", "127.0.0.1:50051"),
            ("http://127.0.0.1:50051", "127.0.0.1:50051"),
            ("localhost:50051", "127.0.0.1:50051"),
            ("[::1]:50052", "[::1]:50052"),
        ] {
            assert_eq!(
                connection(&site.root, requested).await.expect("recorded"),
                (socket.to_owned(), true),
                "{requested}"
            );
        }
        // An unrecorded loopback port can be a tunnel, not the local manager.
        for unrecorded in [
            "127.0.0.1:50053",
            "localhost:50053",
            "127.0.0.2:50051",
            "192.0.2.10:50051",
        ] {
            assert_eq!(
                connection(&site.root, unrecorded)
                    .await
                    .expect("unrecorded"),
                (unrecorded.to_owned(), false),
                "{unrecorded}"
            );
        }
    }

    #[tokio::test]
    async fn a_host_name_needs_a_matching_ip_even_on_a_recorded_port() {
        let site = running_site(r#"["192.0.2.10:50051"]"#);

        assert_eq!(
            connection(&site.root, "localhost:50051")
                .await
                .expect("unrecorded"),
            ("localhost:50051".to_owned(), false)
        );
    }

    #[tokio::test]
    async fn a_site_that_is_not_running_gives_no_credential() {
        let site = crate::site::test_support::SiteRoot::new();

        assert_eq!(
            connection(&site.root, "127.0.0.1:50051")
                .await
                .expect("no file"),
            ("127.0.0.1:50051".to_owned(), false)
        );
    }

    #[tokio::test]
    async fn an_unreadable_credential_says_only_the_site_owner_can_use_dotc() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let site = running_site(r#"["127.0.0.1:50051"]"#);
        let file = site.root.join("access").join("local-credential.json");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).expect("mode");

        let error = connection(&site.root, "127.0.0.1:50051")
            .await
            .expect_err("unreadable");

        assert!(
            matches!(error, ManagementError::LocalCredentialUnreadable { .. }),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "cannot read the local credential of the site at {}: only the site's owner can use dotc, on the machine where the site runs",
                site.root.display()
            )
        );
    }

    /// Returns the selected authority and whether the call carries the site's credential.
    async fn connection(site_dir: &Path, text: &str) -> Result<(String, bool), ManagementError> {
        let address = text.parse::<ManagerAddress>().expect("address");
        let mut interceptor = LocalAuthorization::for_address(&address, site_dir).await?;
        let endpoint = interceptor.endpoint(&address);
        let authority = endpoint.uri().authority().expect("authority").to_string();
        let request = interceptor.call(Request::new(())).expect("call");
        let header = request.metadata().get("authorization");
        if let Some(header) = header {
            assert!(matches!(header.to_str(), Ok("Bearer id.secret")) && header.is_sensitive());
        }
        Ok((authority, header.is_some()))
    }

    /// A site folder whose running site recorded `addresses` with its credential, owner-only.
    fn running_site(addresses: &str) -> crate::site::test_support::SiteRoot {
        use std::{fs, os::unix::fs::PermissionsExt};

        let site = crate::site::test_support::SiteRoot::new();
        let access = site.root.join("access");
        fs::create_dir(&access).expect("access folder");
        fs::set_permissions(&access, fs::Permissions::from_mode(0o700)).expect("mode");
        let file = access.join("local-credential.json");
        fs::write(
            &file,
            format!(r#"{{"credential":"id.secret","addresses":{addresses}}}"#),
        )
        .expect("credential");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("mode");
        site
    }
}
