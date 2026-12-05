//! The command that starts a site's node with the Dotcore launcher, as an operator would type it.
//!
//! A created site and a joined node do nothing until the launcher runs on their folder, so the
//! commands that make them show this command, and a join can run it in place of itself.

use std::{ffi::OsString, fmt, path::Path};

use crate::{RootPathArgs, failure::shell_word};

/// The launcher that starts a node, as found on the search path and shown to the operator.
pub(crate) const LAUNCHER: &str = "dotcore";

/// The launcher arguments that start a node from its folder: the site and cache folders typed on
/// the command line, since folders from the environment reach the launcher through it. It shows
/// as the command an operator would type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StartCommand {
    arguments: Vec<OsString>,
}

impl StartCommand {
    /// The start command for the folders typed on this command line.
    pub(crate) fn for_paths(paths: &RootPathArgs) -> Self {
        Self::new(
            paths.command_line_site_dir(),
            paths.command_line_cache_dir(),
        )
    }

    pub(crate) fn new(site_dir: Option<&Path>, cache_dir: Option<&Path>) -> Self {
        let mut arguments = Vec::new();
        for (flag, folder) in [("--site-dir", site_dir), ("--cache-dir", cache_dir)] {
            if let Some(folder) = folder {
                arguments.extend([OsString::from(flag), folder.as_os_str().to_owned()]);
            }
        }
        Self { arguments }
    }

    /// The arguments to pass to the launcher.
    pub(crate) fn arguments(&self) -> &[OsString] {
        &self.arguments
    }
}

impl fmt::Display for StartCommand {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(LAUNCHER)?;
        for argument in &self.arguments {
            write!(formatter, " {}", shell_word(&argument.to_string_lossy()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, path::Path};

    use super::StartCommand;

    #[test]
    fn the_start_command_passes_only_the_folders_given_and_quotes_them_for_display() {
        assert_eq!(StartCommand::new(None, None).to_string(), "dotcore");
        assert_eq!(
            StartCommand::new(Some(Path::new("/srv/node")), None).to_string(),
            "dotcore --site-dir /srv/node"
        );

        let command = StartCommand::new(
            Some(Path::new("/srv/my node")),
            Some(Path::new("/var/cache/dotcore")),
        );
        assert_eq!(
            command.to_string(),
            "dotcore --site-dir '/srv/my node' --cache-dir /var/cache/dotcore"
        );
        assert_eq!(
            command.arguments(),
            [
                "--site-dir",
                "/srv/my node",
                "--cache-dir",
                "/var/cache/dotcore"
            ]
            .map(OsString::from)
        );
    }
}
