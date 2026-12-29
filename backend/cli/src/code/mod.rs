//! Starts a coding agent configured to use the site's inference API, with one inference route as
//! its active model.
//!
//! The command discovers routes on the inference API, then replaces itself with the agent. The
//! agent owns the terminal and its exit code becomes the command's. A local launch gets a key
//! only for the site's recorded direct listener, without changing the user's agent configuration.

mod address;
mod agent;
mod codex;
mod opencode;
mod pi;
mod routes;
mod selection;

use std::{
    env, ffi::OsString, io, net::SocketAddr, os::unix::process::CommandExt, process::Command,
};

use anyhow::Context;
use clap::Args;
use dotcore::composition::INFERENCE_ADDR_ENV;
use dotcore_domain::{deployment::secret::SecretValue, real_time};
use dotcore_host_process::{boot_id, start_token};
use dotcore_proto::dotcore::access::v1::IssueCodingAgentCredentialRequest;

use crate::{
    RootPathArgs,
    management::{Manager, read_local_credential},
    paths::find_executable,
    terminal::open_terminal,
};
use address::InferenceAddress;
pub(crate) use agent::CodingAgent;
use agent::{LaunchAuth, LaunchSetup};
use routes::list_routes;
use selection::{find_route, pick_route};

/// Arguments for starting a coding agent.
#[derive(Debug, Args)]
pub struct CodeArgs {
    /// Coding agent to start; it must be installed on PATH.
    #[arg(value_name = "AGENT")]
    agent: CodingAgent,

    /// Inference route the agent starts with; without it, pick one on the terminal.
    #[arg(long, value_name = "ROUTE")]
    model: Option<String>,

    /// Inference API address, as host:port or http(s)://host[:port]; a route's Connect screen in
    /// the console shows it. Defaults to the local site's recorded direct listener.
    #[arg(long, env = INFERENCE_ADDR_ENV, value_name = "ADDRESS")]
    inference_addr: Option<InferenceAddress>,

    /// Arguments passed to the agent after `--`. With a local key, don't change providers or
    /// start a service. Codex configuration overrides are limited to reasoning effort and verbosity.
    #[arg(last = true, value_name = "AGENT ARGS")]
    agent_args: Vec<OsString>,
}

impl CodeArgs {
    /// Starts the agent; returns only when it cannot be started.
    pub(crate) async fn dispatch(self, paths: &RootPathArgs) -> anyhow::Result<()> {
        let local = self.local_launch(paths).await?;
        let inference = local.as_ref().map_or_else(
            || {
                self.inference_addr
                    .clone()
                    .unwrap_or_else(InferenceAddress::local)
            },
            |local| InferenceAddress::from_socket(local.socket),
        );
        let routes = list_routes(&inference, local.as_ref().map(|local| &local.credential)).await?;
        let names = routes
            .iter()
            .map(|route| route.name.clone())
            .collect::<Vec<_>>();
        let route = self.choose_route(&names)?;
        let selected_context = routes
            .iter()
            .find(|listed| listed.name == route)
            .and_then(|listed| listed.context_length);

        let launch = self.agent.launch(&LaunchSetup {
            base_url: inference.base_url(),
            auth: local.as_ref().map(|local| &local.auth),
            routes: names.iter().map(String::as_str).collect(),
            selected: route,
            selected_context,
            passthrough: &self.agent_args,
            cache_root: &|| paths.cache_root(),
        })?;
        for file in &launch.files {
            file.ensure().with_context(|| {
                format!(
                    "cannot write {}, which {} needs",
                    file.path.display(),
                    self.agent.display_name()
                )
            })?;
        }

        tracing::debug!(
            agent = self.agent.name(),
            route,
            inference = %inference,
            "starting coding agent"
        );
        let mut command = Command::new(self.agent.name());
        command
            .args(&launch.args)
            .envs(launch.env.iter().map(|(name, value)| (*name, value)));
        if let Some(local) = local {
            command.env(&local.auth.key_env, local.credential.expose());
            omit_local_proxy(&mut command, local.socket);
        }
        let error = command.exec();
        Err(start_failed(self.agent, error))
    }

    /// Obtains a key only for a direct listener recorded with the local owner's credential.
    async fn local_launch(&self, paths: &RootPathArgs) -> anyhow::Result<Option<LocalLaunch>> {
        // A local listener is always plain HTTP. HTTPS cannot use its credential.
        if self
            .inference_addr
            .as_ref()
            .is_some_and(InferenceAddress::is_https)
        {
            return Ok(None);
        }
        let site_dir = match paths.site_dir() {
            Ok(path) => path,
            // A caller using an explicit inference address can still run without a home folder.
            Err(_) if paths.site_dir.is_none() && self.inference_addr.is_some() => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(local) = read_local_credential(&site_dir).await? else {
            return Ok(None);
        };
        let addresses = local.inference_addresses();
        let socket = match &self.inference_addr {
            Some(requested) => requested.recorded_socket(addresses).await,
            None => addresses.first().copied(),
        };
        let Some(socket) = socket.filter(|socket| {
            !socket.ip().is_unspecified()
                && socket.port() != 0
                && *socket == SocketAddr::new(socket.ip(), socket.port())
        }) else {
            // Keep explicit nonlocal inference calls credential-free.
            if self.inference_addr.is_some() {
                return Ok(None);
            }
            anyhow::bail!("the site did not record a local inference address; restart the site");
        };

        self.agent.check_local_arguments(&self.agent_args)?;
        let auth = LaunchAuth::new()?;
        let process = real_time::bound(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(launch_process),
        )
        .await
        .context("timed out identifying the local coding-agent launcher")?
        .context("the task identifying the local coding-agent launcher did not complete")??;
        let credential = Manager::issue_coding_agent_credential(&site_dir, &local, process).await?;
        Ok(Some(LocalLaunch {
            socket,
            auth,
            credential,
        }))
    }

    /// The named route, else the one picked on the terminal.
    fn choose_route<'a>(&self, routes: &'a [String]) -> anyhow::Result<&'a str> {
        match &self.model {
            Some(name) => find_route(self.agent, routes, name),
            // The picker's terminal is dropped at the end of this arm, restoring the terminal
            // mode before the agent takes it over.
            None => pick_route(self.agent, routes, open_terminal().as_mut()),
        }
    }
}

/// A verified local destination and the key issued for this process.
struct LocalLaunch {
    socket: SocketAddr,
    auth: LaunchAuth,
    credential: SecretValue,
}

fn launch_process() -> anyhow::Result<IssueCodingAgentCredentialRequest> {
    let process_id = std::process::id();
    let start_token = start_token(process_id)
        .context("cannot read the local coding-agent launcher's start token")?
        .context("the local coding-agent launcher is not running")?;
    let boot_id = boot_id().context("cannot read the local host boot identity")?;
    Ok(IssueCodingAgentCredentialRequest {
        process_id,
        start_token,
        boot_id,
    })
}

/// Keeps the local HTTP bearer request out of environment-configured proxies.
fn omit_local_proxy(command: &mut Command, socket: SocketAddr) {
    for name in ["NO_PROXY", "no_proxy"] {
        let mut bypass = env::var_os(name).unwrap_or_default();
        if !bypass.is_empty() {
            bypass.push(",");
        }
        bypass.push(socket.ip().to_string());
        if socket.is_ipv6() {
            bypass.push(format!(",[{}]", socket.ip()));
        }
        command.env(name, bypass);
    }
}

/// A failure the operator can act on when starting a coding agent.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CodeError {
    #[error(
        "cannot reach the inference API at {address}; pass its address with --inference-addr or \
         DOTCORE_INFERENCE_ADDR"
    )]
    InferenceUnreachable {
        address: InferenceAddress,
        #[source]
        source: reqwest::Error,
    },

    #[error("the inference API at {address} answered with status {status}")]
    InferenceRefused {
        address: InferenceAddress,
        status: u16,
    },

    #[error("the answer from {address} is not an inference route list")]
    InvalidRouteList {
        address: InferenceAddress,
        #[source]
        source: serde_json::Error,
    },

    #[error("the site has no ready inference route; create one, or wait for its model to be ready")]
    NoRoute,

    #[error("no ready inference route matches {name:?}; ready routes: {}", .ready.join(", "))]
    UnknownRoute {
        agent: CodingAgent,
        name: String,
        ready: Vec<String>,
    },

    #[error(
        "choosing an inference route needs a terminal; pass --model with one of: {}",
        .ready.join(", ")
    )]
    RouteRequired {
        agent: CodingAgent,
        ready: Vec<String>,
    },

    #[error(
        "{} is not installed: no `{}` executable on PATH; to install it: {}",
        .agent.display_name(),
        .agent.name(),
        .agent.install_hint()
    )]
    AgentNotInstalled { agent: CodingAgent },
}

/// Maps a failed start of the agent. Only a missing executable means the agent is not installed;
/// an executable that exists but cannot run, such as a script whose interpreter is missing, keeps
/// the system error.
fn start_failed(agent: CodingAgent, error: io::Error) -> anyhow::Error {
    if error.kind() == io::ErrorKind::NotFound && find_executable(agent.name()).is_none() {
        return CodeError::AgentNotInstalled { agent }.into();
    }
    anyhow::Error::new(error).context(format!("cannot start {}", agent.display_name()))
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;

    use super::*;
    use crate::{Cli, Command};

    #[tokio::test]
    async fn only_https_skips_a_broken_local_credential() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("access"), "not a directory").unwrap();
        for scheme in ["https", "http"] {
            let cli = Cli::try_parse_from([
                "dotc",
                "code",
                "opencode",
                "--site-dir",
                root.path().to_str().unwrap(),
                "--inference-addr",
                &format!("{scheme}://localhost:1234"),
            ])
            .unwrap();
            let Some(Command::Code(code)) = cli.command else {
                panic!("code command")
            };
            let result = code.local_launch(&cli.paths).await;
            if scheme == "https" {
                assert!(matches!(result, Ok(None)));
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn the_command_takes_the_agent_its_flags_and_the_agent_arguments_after_a_separator() {
        // Flags given here override any address variables of the test environment.
        let cli = Cli::try_parse_from([
            "dotc",
            "code",
            "opencode",
            "--model",
            "r",
            "--inference-addr",
            "0.0.0.0:50052",
            "--",
            "--foo",
            "bar",
        ])
        .expect("code command");

        let Some(Command::Code(code)) = cli.command else {
            panic!("code command");
        };
        assert_eq!(code.agent, CodingAgent::Opencode);
        assert_eq!(code.model.as_deref(), Some("r"));
        assert_eq!(
            code.inference_addr.map(|address| address.to_string()),
            Some("http://127.0.0.1:50052".to_owned())
        );
        assert_eq!(code.agent_args, ["--foo", "bar"].map(OsString::from));
    }

    #[test]
    fn the_command_rejects_an_unknown_agent_and_arguments_without_a_separator() {
        let error = Cli::try_parse_from(["dotc", "code", "claude"]).expect_err("unknown agent");
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
        assert_eq!(error.exit_code(), 2);

        let error = Cli::try_parse_from(["dotc", "code", "opencode", "run"])
            .expect_err("agent arguments need a separator");
        assert_eq!(error.kind(), ErrorKind::UnknownArgument);
    }

    #[test]
    fn the_command_takes_no_manager_address() {
        let error =
            Cli::try_parse_from(["dotc", "code", "opencode", "--manager", "10.0.0.5:50051"])
                .expect_err("no manager option");

        assert_eq!(error.kind(), ErrorKind::UnknownArgument);
    }
}
