//! Read-only inspection of the effective process paths and node host, and the shared reader of
//! process variables.
//!
//! The configuration command reports path policy and the node host a manager site records,
//! without mutating the site or creating directories.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand};
use dotcore::composition::{NodeRole, node_role};
use dotcore_domain::ResolvedSitePaths;
use serde::Serialize;

use crate::{
    RootPathArgs,
    output::{OutputFormat, write_plain, write_yaml},
    site::recorded_host,
    terminal::Message,
};

/// Commands that inspect effective Dotcore process configuration.
#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub struct ConfigCommand {
    #[command(subcommand)]
    command: Option<ConfigSubcommand>,
}

#[derive(Debug, Subcommand)]
enum ConfigSubcommand {
    /// Show the effective process paths and this site folder's role
    ///
    /// Also shows the node host a manager site records. Nothing is changed.
    Show,
}

impl ConfigCommand {
    pub(crate) fn dispatch(self, paths: &RootPathArgs, format: OutputFormat) -> Result<()> {
        let Some(ConfigSubcommand::Show) = self.command else {
            anyhow::bail!("config command requires an action");
        };
        let document = ConfigDocument::of(paths.process_paths()?);
        if format == OutputFormat::Yaml {
            return write_yaml(&document);
        }
        write_plain(&[Message::KeyValues(document.pairs())])
    }
}

/// The effective process configuration: where the process keeps its files and what role the
/// folder gives it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigDocument {
    role: &'static str,
    site_dir: PathBuf,

    /// The master catalog folder, when one is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    master_catalog_dir: Option<PathBuf>,

    cache_dir: PathBuf,
    model_artifact_cache_dir: PathBuf,
    workload_cache_dir: PathBuf,

    /// The node host a manager site records; absent for a joined node or an uninitialized site.
    #[serde(skip_serializing_if = "Option::is_none")]
    node_host: Option<String>,
}

impl ConfigDocument {
    fn of(paths: ResolvedSitePaths) -> Self {
        let (role, node_host) = match node_role(&paths.root) {
            NodeRole::Manager => ("manager", recorded_host(&paths.root)),
            // A joined node folder holds no site inputs, so it records no node host here.
            NodeRole::JoinedNode => ("joined-node", None),
        };
        Self {
            role,
            model_artifact_cache_dir: paths.model_artifact_cache_root(),
            workload_cache_dir: paths.workload_cache_root(),
            site_dir: paths.root,
            master_catalog_dir: paths.master_catalog_root,
            cache_dir: paths.cache_root,
            node_host: node_host.map(|host| host.to_string()),
        }
    }

    /// The facts as labeled values, without the node host when none is recorded.
    fn pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![
            ("role".to_owned(), self.role.to_owned()),
            (
                "site folder".to_owned(),
                self.site_dir.display().to_string(),
            ),
            (
                "cache folder".to_owned(),
                self.cache_dir.display().to_string(),
            ),
            (
                "model artifact cache folder".to_owned(),
                self.model_artifact_cache_dir.display().to_string(),
            ),
            (
                "workload cache folder".to_owned(),
                self.workload_cache_dir.display().to_string(),
            ),
        ];
        if let Some(catalog) = &self.master_catalog_dir {
            pairs.insert(
                2,
                (
                    "master catalog folder".to_owned(),
                    catalog.display().to_string(),
                ),
            );
        }
        if let Some(host) = &self.node_host {
            pairs.push(("node host".to_owned(), host.clone()));
        }
        pairs
    }
}

/// Reads one process variable: `None` when it is unset, an error when it is not valid UTF-8.
pub(crate) fn environment_value(variable: &'static str) -> Result<Option<String>> {
    match std::env::var(variable) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(anyhow::Error::new(error).context(format!("could not read {variable}"))),
    }
}

/// Returns the revision of the source a packaged Dotcore was built from, when it says so.
pub(crate) fn packaged_revision() -> Result<Option<String>> {
    Ok(
        environment_value(dotcore::composition::PACKAGED_SOURCE_FLAKE_ENV)?
            .as_deref()
            .and_then(source_revision),
    )
}

/// Reads the packaged build and the catalog bundled with it. Unknown inputs stay absent.
pub(crate) fn workload_provenance() -> (Option<String>, Option<PathBuf>) {
    workload_provenance_from(|variable| environment_value(variable).ok().flatten())
}

fn workload_provenance_from(
    mut read: impl FnMut(&'static str) -> Option<String>,
) -> (Option<String>, Option<PathBuf>) {
    // The wrapper supplies these together; the legacy source setting remains overridable.
    if let Some(source) = read("DOTCORE_BUNDLED_SOURCE_FLAKE") {
        let build = source_revision(&source);
        let catalog = build
            .as_ref()
            .and_then(|_| read("DOTCORE_BUNDLED_CATALOG_DIR"))
            .map(PathBuf::from);
        return (build, catalog);
    }
    (
        read(dotcore::composition::PACKAGED_SOURCE_FLAKE_ENV)
            .as_deref()
            .and_then(source_revision),
        None,
    )
}

fn source_revision(value: &str) -> Option<String> {
    dotcore_domain::nix::LocalDotcoreSource::parse(value.trim())
        .map(|source| source.revision().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bundled_source_can_identify_the_bundled_catalog() {
        const SOURCE: &str = "path:/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source?rev=0123456789abcdef0123456789abcdef01234567";
        const REVISION: &str = "0123456789abcdef0123456789abcdef01234567";
        const OTHER_SOURCE: &str = "path:/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source?rev=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let known = |bundled_source: Option<&str>, catalog: Option<&str>, source: &str| {
            workload_provenance_from(|variable| match variable {
                "DOTCORE_BUNDLED_SOURCE_FLAKE" => bundled_source.map(str::to_owned),
                "DOTCORE_BUNDLED_CATALOG_DIR" => catalog.map(str::to_owned),
                dotcore::composition::PACKAGED_SOURCE_FLAKE_ENV => Some(source.to_owned()),
                _ => unreachable!("unexpected provenance input"),
            })
        };
        let catalog = Some("/nix/store/catalog");
        assert_eq!(
            known(Some(SOURCE), catalog, OTHER_SOURCE),
            (Some(REVISION.to_owned()), catalog.map(PathBuf::from)),
        );
        assert_eq!(known(Some(""), catalog, SOURCE), (None, None));
        assert_eq!(known(Some("invalid"), catalog, SOURCE), (None, None));
        assert_eq!(
            known(None, catalog, SOURCE),
            (Some(REVISION.to_owned()), None)
        );
        assert_eq!(
            known(Some(SOURCE), None, OTHER_SOURCE),
            (Some(REVISION.to_owned()), None)
        );
    }
}
