//! The coding agents that can be started on the site's inference API, and how each one is
//! launched with a route as its active model.
//!
//! A launch is a plain value (arguments, extra environment and files kept under the cache folder)
//! built from the base URL, the listed routes and the selected route, so it can be checked
//! without starting anything. Every agent registers all listed routes under one provider, uses
//! the wire format it supports and leaves the user's own agent configuration untouched.

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::Context;
use clap::ValueEnum;

use super::{codex, opencode, pi};

/// A coding agent that can be started on the site's inference API.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum CodingAgent {
    /// OpenCode (https://opencode.ai).
    Opencode,

    /// Pi (https://github.com/earendil-works/pi).
    Pi,

    /// Codex (https://github.com/openai/codex).
    Codex,
}

impl CodingAgent {
    /// The agent's name, as the operator types it, which is also its executable's name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Opencode => "opencode",
            Self::Pi => "pi",
            Self::Codex => "codex",
        }
    }

    /// The agent's product name, for text read by the operator.
    pub(crate) fn display_name(self) -> &'static str {
        match self {
            Self::Opencode => "OpenCode",
            Self::Pi => "Pi",
            Self::Codex => "Codex",
        }
    }

    /// Where or how to install the agent: a web page or a command to copy.
    pub(crate) fn install_hint(self) -> &'static str {
        match self {
            Self::Opencode => "https://opencode.ai",
            Self::Pi => "npm install -g @earendil-works/pi-coding-agent",
            Self::Codex => "npm install -g @openai/codex",
        }
    }

    /// Builds the launch that points the agent at `setup`'s route.
    pub(super) fn launch(self, setup: &LaunchSetup<'_>) -> anyhow::Result<AgentLaunch> {
        match self {
            Self::Opencode => opencode::launch(setup),
            Self::Pi => pi::launch(setup),
            Self::Codex => codex::launch(setup),
        }
    }

    /// Refuses arguments that can change the destination or start a separate service.
    pub(super) fn check_local_arguments(self, arguments: &[OsString]) -> anyhow::Result<()> {
        // Only a leading run is unambiguously a command, not another option's value.
        let run = arguments.first().is_some_and(|arg| arg == "run");
        let mut args = arguments.iter().take_while(|argument| *argument != "--");
        while let Some(argument) = args.next() {
            let argument = argument.to_string_lossy();
            let flag = argument.split('=').next().unwrap_or_default();
            let conflicts = match self {
                Self::Codex => {
                    if matches!(argument.as_ref(), "-c" | "--config") {
                        !args
                            .next()
                            .and_then(|value| value.to_str())
                            .is_some_and(safe_codex_setting)
                    } else if let Some(value) = argument
                        .strip_prefix("--config=")
                        .or_else(|| argument.strip_prefix("-c"))
                    {
                        !safe_codex_setting(value)
                    } else {
                        matches!(
                            flag,
                            "--config"
                                | "--profile"
                                | "--oss"
                                | "--local-provider"
                                | "--remote"
                                | "--remote-auth-token-env"
                        ) || flag.strip_prefix('-').is_some_and(|short| {
                            !short.starts_with('-')
                                && (short.starts_with(['c', 'p'])
                                    || short.starts_with("qc")
                                    || short.starts_with("qp"))
                        })
                    }
                }
                Self::Opencode => {
                    (!run && matches!(flag, "attach" | "serve" | "web" | "acp"))
                        || matches!(
                            flag,
                            "--attach" | "--server" | "--hostname" | "--port" | "--mdns"
                        )
                }
                // Pi binds the variable to the uniquely named provider. Selecting a different
                // model cannot make that provider use the variable.
                Self::Pi => false,
            };
            if conflicts {
                anyhow::bail!(
                    "{} arguments cannot override the provider or launch another service with a local inference credential",
                    self.display_name()
                );
            }
        }
        Ok(())
    }
}

fn safe_codex_setting(setting: &str) -> bool {
    let Some((key, value)) = setting.split_once('=') else {
        return false;
    };
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    match key {
        "model_reasoning_effort" => matches!(
            value,
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh"
        ),
        "model_verbosity" => matches!(value, "low" | "medium" | "high"),
        _ => false,
    }
}

/// Non-secret, per-launch references that keep an agent's other providers from inheriting the key.
pub(super) struct LaunchAuth {
    pub(super) provider_id: String,
    pub(super) key_env: String,
}

impl LaunchAuth {
    pub(super) fn new() -> anyhow::Result<Self> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).context("cannot name the coding agent's local provider")?;
        let launch = u128::from_le_bytes(nonce);
        Ok(Self {
            provider_id: format!("dotcore-{launch:032x}"),
            key_env: format!("DOTCORE_AGENT_KEY_{launch:032x}"),
        })
    }
}

/// What every agent launch is built from.
pub(super) struct LaunchSetup<'a> {
    /// The OpenAI-compatible base URL of the inference API.
    pub(super) base_url: String,

    /// Names the provider and its credential variable for a credentialed launch.
    pub(super) auth: Option<&'a LaunchAuth>,

    /// Every route name the inference API lists, in its order.
    pub(super) routes: Vec<&'a str>,

    /// The route the agent starts with; one of `routes`.
    pub(super) selected: &'a str,

    /// Largest context one request may use on the selected route, in tokens, when the inference
    /// API states it.
    pub(super) selected_context: Option<u64>,

    /// Arguments the operator passed for the agent, kept unchanged.
    pub(super) passthrough: &'a [OsString],

    /// Resolves the cache root that owned files live under; only agents with owned files call it.
    pub(super) cache_root: &'a dyn Fn() -> anyhow::Result<PathBuf>,
}

/// How to start one agent's executable.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct AgentLaunch {
    /// Arguments of the executable, in order.
    pub(super) args: Vec<OsString>,

    /// Variables added to the inherited environment.
    pub(super) env: Vec<(&'static str, String)>,

    /// Files that must exist before the agent starts.
    pub(super) files: Vec<OwnedFile>,
}

/// A file kept under the cache root whose name carries its content's hash, so an existing file
/// always has the right content and concurrent launches never rewrite it.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct OwnedFile {
    /// Where the file lives under the cache root.
    pub(super) path: PathBuf,

    /// The file's content, which its name is derived from.
    pub(super) content: String,
}

impl OwnedFile {
    /// Writes the file when it is absent, as a whole so a concurrent launch never reads a partial
    /// file.
    pub(super) fn ensure(&self) -> io::Result<()> {
        if self.path.exists() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }

        let temporary = self
            .path
            .with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&temporary, &self.content)
            .and_then(|()| fs::rename(&temporary, &self.path))
            .inspect_err(|_| {
                let _ = fs::remove_file(&temporary);
            })
    }
}

/// The FNV-1a hash of `content`, stable across builds and platforms, for naming a file after its
/// content.
const fn content_hash(content: &str) -> u64 {
    let bytes = content.as_bytes();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut index = 0;
    while index < bytes.len() {
        hash ^= bytes[index] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        index += 1;
    }
    hash
}

/// The path of a content-named file: `<folder>/<stem>-<hash>.<extension>`.
pub(super) fn content_named(folder: &Path, stem: &str, extension: &str, content: &str) -> PathBuf {
    folder.join(format!("{stem}-{:016x}.{extension}", content_hash(content)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_agent_options_distinguish_prompts_from_destination_changes() {
        let check = |agent: CodingAgent, args: &[&str]| {
            agent
                .check_local_arguments(&args.iter().map(OsString::from).collect::<Vec<_>>())
                .is_ok()
        };
        for args in [
            &["run", "web"][..],
            &["run", "serve", "attach"],
            &["run", "--", "--port"],
        ] {
            assert!(check(CodingAgent::Opencode, args), "{args:?}");
        }
        for args in [
            &["serve"][..],
            &["web"],
            &["attach"],
            &["acp"],
            &["run", "--server=http://example.org"],
            &["run", "--port", "80"],
            &["--log-level", "run", "web"],
        ] {
            assert!(!check(CodingAgent::Opencode, args), "{args:?}");
        }
        for args in [
            &["-c", "model_reasoning_effort=high"][..],
            &["--config=model_verbosity=\"low\""],
            &["-cmodel_reasoning_effort=medium"],
        ] {
            assert!(check(CodingAgent::Codex, args), "{args:?}");
        }
        for args in [
            &["-c"][..],
            &["--config", "model_provider=other"],
            &["--profile=x"],
            &["-qcmodel_provider=x"],
            &["-c", "model_verbosity=low\nmodel_provider=x"],
            &["--remote", "http://example.org"],
        ] {
            assert!(!check(CodingAgent::Codex, args), "{args:?}");
        }
    }

    #[test]
    fn an_owned_file_is_written_when_absent_and_kept_when_present() {
        let root = tempfile::tempdir().expect("cache root");
        let file = OwnedFile {
            path: root.path().join("code/pi/extension.ts"),
            content: "export default 1;\n".to_owned(),
        };

        file.ensure().expect("write absent file");
        assert_eq!(
            fs::read_to_string(&file.path).expect("written"),
            file.content
        );

        fs::write(&file.path, "kept").expect("change it");
        file.ensure().expect("keep present file");
        assert_eq!(fs::read_to_string(&file.path).expect("kept"), "kept");
        assert_eq!(
            fs::read_dir(file.path.parent().expect("folder"))
                .expect("list folder")
                .count(),
            1,
            "no temporary file is left"
        );
    }

    #[test]
    fn content_named_files_change_name_with_their_content() {
        let folder = Path::new("/cache/code/pi");

        let first = content_named(folder, "provider", "ts", "a");
        let second = content_named(folder, "provider", "ts", "b");

        assert_eq!(
            first,
            Path::new("/cache/code/pi/provider-af63dc4c8601ec8c.ts")
        );
        assert_ne!(first, second);
        assert_eq!(first, content_named(folder, "provider", "ts", "a"));
    }
}
