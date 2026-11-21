//! Installs the projection a re-scan committed into the node's own folder: the whole target set,
//! the refreshed observation configuration and the digest the site recorded for it.
//!
//! The node never writes the site; it writes only its own manifest, and it does so in one rename
//! that replaces the previous manifest, so the node either installs the committed projection or
//! keeps the one it had. A projection already installed is left untouched, which is what makes a
//! no-op write no bytes at all. The manifest is read back and validated after the rename, so the
//! node never starts under a projection it would reject at startup.

use std::path::Path;

use dotcore_proto::dotcore::{node::v1::NodeObservationConfiguration, site::v1::ExecutionTarget};

use crate::{
    atomic::StdFileSystem,
    membership::join::{NodeFolderError, rewrite_bootstrap},
    node::{
        folder::{
            NodeFolderBootstrap, NodeFolderContractError, NodeFolderValidationError, read_bootstrap,
        },
        observation_configuration::{
            NodeObservationConfigurationDigest, NodeObservationConfigurationError,
        },
    },
};

/// The whole projection one node installs, as the site recorded it.
#[derive(Clone, Debug, PartialEq)]
pub struct InstalledProjection {
    /// Whole target set the node installs.
    pub targets: Vec<ExecutionTarget>,

    /// Refreshed observation configuration the node installs.
    pub observation: NodeObservationConfiguration,

    /// Canonical lowercase SHA-256 digest of the committed observation configuration.
    pub observation_configuration_sha256: String,
}

/// Installs `projection` in the node folder at `root`, and reports whether any byte changed.
///
/// The committed digest is recomputed from the committed observation configuration before anything
/// is written: a projection that does not carry its own digest is refused without a write. The
/// manifest the folder holds is re-read here, so the comparison is against what the node installs
/// now, and a folder that already installs exactly this projection writes nothing. The replacement
/// manifest is composed and validated before the rename, and read back and validated after it, so
/// the node never starts under a projection it would reject at startup.
pub fn install_projection(
    root: &Path,
    projection: &InstalledProjection,
) -> Result<bool, RescanInstallError> {
    let digest = NodeObservationConfigurationDigest::for_configuration(&projection.observation)
        .map_err(RescanInstallError::Derivation)?;
    if digest.as_str() != projection.observation_configuration_sha256 {
        return Err(RescanInstallError::DigestMismatch {
            committed: projection.observation_configuration_sha256.clone(),
            computed: digest.as_str().to_owned(),
        });
    }

    let installed = read_bootstrap(root).map_err(|source| RescanInstallError::Unreadable {
        node_root: root.to_owned(),
        source,
    })?;
    let replacement = projection_folder_bootstrap(&installed, projection)?;
    if replacement == installed {
        return Ok(false);
    }
    rewrite_bootstrap(&StdFileSystem, root, &replacement)
        .map_err(|source| RescanInstallError::write(root, source))?;
    // The manifest is read back and validated, so the node never starts under a projection it
    // would reject at startup.
    let written = read_bootstrap(root).map_err(|source| RescanInstallError::NotInstalled {
        node_root: root.to_owned(),
        source,
    })?;
    if written != replacement {
        return Err(RescanInstallError::Changed {
            node_root: root.to_owned(),
        });
    }
    Ok(true)
}

/// Composes the manifest the node holds after installing `projection`, keeping what a re-scan does
/// not change: its identities, its pinned manager, its private bind address and its declared
/// machine.
fn projection_folder_bootstrap(
    installed: &NodeFolderBootstrap,
    projection: &InstalledProjection,
) -> Result<NodeFolderBootstrap, RescanInstallError> {
    NodeFolderBootstrap::new(
        &installed.site_id,
        &installed.worker_node_id,
        installed.worker_certificate_sha256.clone(),
        installed.manager.clone(),
        projection.observation.clone(),
        projection.targets.clone(),
        installed.private_bind_address.clone(),
    )
    .and_then(|bootstrap| bootstrap.with_declared_machine(installed.declared_machine.clone()))
    .map_err(RescanInstallError::Manifest)
}

/// Why a committed projection could not be installed in the node folder.
#[derive(Debug, thiserror::Error)]
pub enum RescanInstallError {
    /// The committed observation configuration does not carry the digest it digests to, so the
    /// projection is not the one the site described.
    #[error(
        "the committed observation configuration digests to {computed}, not the committed {committed}; nothing was installed"
    )]
    DigestMismatch {
        /// Digest the site recorded.
        committed: String,

        /// Digest the committed observation configuration digests to.
        computed: String,
    },

    /// The committed projection could not be composed into a node manifest.
    #[error("compose the node manifest with the committed projection")]
    Manifest(#[source] NodeFolderContractError),

    /// The refreshed observation configuration could not be digested.
    #[error("digest the committed observation configuration")]
    Derivation(#[source] NodeObservationConfigurationError),

    /// The manifest write had no known outcome; the node must not start until the folder is read
    /// again and the re-scan is run once more.
    #[error(
        "installing the committed projection in {node_root} ended without a known outcome; the node must not start until the re-scan is run again"
    )]
    WriteUncertain {
        /// Node folder whose manifest write is uncertain.
        node_root: std::path::PathBuf,

        /// Underlying write failure.
        #[source]
        source: NodeFolderError,
    },

    /// The manifest was not replaced; the folder keeps the projection it had.
    #[error("install the committed projection in {node_root}")]
    Write {
        /// Node folder whose manifest could not be replaced.
        node_root: std::path::PathBuf,

        /// Underlying write failure.
        #[source]
        source: NodeFolderError,
    },

    /// The node folder holds no manifest that can be read and validated.
    #[error("read the node manifest of {node_root}")]
    Unreadable {
        /// Node folder whose manifest was read.
        node_root: std::path::PathBuf,

        /// Why the folder does not read as a joined node.
        #[source]
        source: NodeFolderValidationError,
    },

    /// The manifest could not be read back and validated after the rename.
    #[error("read the node manifest in {node_root} after installing the committed projection")]
    NotInstalled {
        /// Node folder whose manifest was read back.
        node_root: std::path::PathBuf,

        /// Why the read-back folder does not validate.
        #[source]
        source: NodeFolderValidationError,
    },

    /// The manifest was replaced, but reads back as a different projection than the one installed.
    #[error(
        "the node manifest in {node_root} reads back as another projection than the one installed"
    )]
    Changed {
        /// Node folder whose manifest was read back.
        node_root: std::path::PathBuf,
    },
}

impl RescanInstallError {
    fn write(node_root: &std::path::Path, source: NodeFolderError) -> Self {
        if matches!(source, NodeFolderError::RewriteUncertain(_)) {
            return Self::WriteUncertain {
                node_root: node_root.to_owned(),
                source,
            };
        }
        Self::Write {
            node_root: node_root.to_owned(),
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{
        node::v1::NodeObservationConfiguration, site::v1::ExecutionTarget,
    };

    use super::super::{
        rescan_base,
        test_fixtures::{
            NodeFolder, WORKER, committed, docker_application_target, target_by_role, worker_site,
        },
    };
    use super::{InstalledProjection, RescanInstallError, install_projection};
    use crate::{
        node::folder::read_bootstrap,
        node::observation_configuration::NodeObservationConfigurationDigest,
    };

    /// The projection the site committed for `targets` installed under `observation`.
    fn projection(
        observation: &NodeObservationConfiguration,
        targets: Vec<ExecutionTarget>,
    ) -> InstalledProjection {
        InstalledProjection {
            targets,
            observation: observation.clone(),
            observation_configuration_sha256:
                NodeObservationConfigurationDigest::for_configuration(observation)
                    .expect("digest of the committed observation configuration")
                    .as_str()
                    .to_owned(),
        }
    }

    /// A projection that digests to something other than the digest the site recorded is refused before
    /// any byte is written, because it is not the projection the site described.
    #[test]
    fn installing_a_projection_that_does_not_carry_its_digest_writes_no_bytes() {
        let (_fixture, site) = worker_site();
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        let folder = NodeFolder::new(&site.site_id, base.observation.clone(), committed(&site));
        let before = folder.manifest_bytes();

        let mut committed_projection = projection(&base.observation, committed(&site));
        committed_projection.observation_configuration_sha256 = "0".repeat(64);
        let error = install_projection(&folder.root, &committed_projection)
            .expect_err("a projection without its own digest is refused");

        assert!(matches!(error, RescanInstallError::DigestMismatch { .. }));
        assert_eq!(folder.manifest_bytes(), before);
        assert_eq!(
            read_bootstrap(&folder.root).expect("the manifest still reads"),
            folder.bootstrap
        );
    }

    /// A projection the folder already installs is not written again, which is what makes a no-op
    /// re-scan cost no bytes at all.
    #[test]
    fn installing_the_projection_a_folder_already_installs_writes_no_bytes() {
        let (_fixture, site) = worker_site();
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        let folder = NodeFolder::new(&site.site_id, base.observation.clone(), committed(&site));
        let before = folder.manifest_bytes();

        let installed = install_projection(
            &folder.root,
            &projection(&base.observation, committed(&site)),
        )
        .expect("the installed projection needs no write");

        assert!(!installed);
        assert_eq!(folder.manifest_bytes(), before);
    }

    /// Installing the committed projection replaces the manifest with the whole target set and the
    /// digest the site recorded, and keeps the node's identities, its pinned manager, its bind address
    /// and its declared machine.
    #[test]
    fn installing_a_committed_projection_replaces_the_manifest_and_keeps_the_nodes_identity() {
        let (_fixture, site) = worker_site();
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        let folder = NodeFolder::new(&site.site_id, base.observation.clone(), committed(&site));
        let before = folder.manifest_bytes();

        let mut targets = committed(&site);
        let model = target_by_role(&targets, "model");
        for target in &mut targets {
            if target.execution_target_id == model.execution_target_id {
                target.display_name = "Renamed model target".to_owned();
            }
        }
        let installed = install_projection(
            &folder.root,
            &projection(&base.observation, targets.clone()),
        )
        .expect("the committed projection installs");

        assert!(installed);
        assert_ne!(folder.manifest_bytes(), before);
        let written = read_bootstrap(&folder.root).expect("the installed manifest reads back");
        assert_eq!(written.realization_targets, targets);
        assert_eq!(
            written.observation_configuration_sha256.as_str(),
            NodeObservationConfigurationDigest::for_configuration(&base.observation)
                .expect("digest of the committed observation configuration")
                .as_str()
        );
        assert_eq!(written.site_id, folder.bootstrap.site_id);
        assert_eq!(written.worker_node_id, folder.bootstrap.worker_node_id);
        assert_eq!(
            written.worker_certificate_sha256,
            folder.bootstrap.worker_certificate_sha256
        );
        assert_eq!(written.manager, folder.bootstrap.manager);
        assert_eq!(
            written.private_bind_address,
            folder.bootstrap.private_bind_address
        );
        assert_eq!(written.declared_machine, folder.bootstrap.declared_machine);
    }

    /// A projection whose target set does not match the observation configuration it installs is refused
    /// before the manifest is replaced, so the node keeps serving under the projection it had.
    #[test]
    fn installing_a_projection_whose_targets_do_not_match_its_observation_writes_no_bytes() {
        let (_fixture, site) = worker_site();
        let base = rescan_base(&site, WORKER).expect("the worker's whole-node base");
        let folder = NodeFolder::new(&site.site_id, base.observation.clone(), committed(&site));
        let before = folder.manifest_bytes();

        let mut targets = committed(&site);
        // A target with no counterpart in the observation configuration: the manifest would name a
        // target the node was never told how to observe.
        targets.push(docker_application_target(WORKER));
        let error = install_projection(&folder.root, &projection(&base.observation, targets))
            .expect_err("a projection naming a target its observation does not cover is refused");

        assert!(matches!(error, RescanInstallError::Manifest(_)));
        assert_eq!(folder.manifest_bytes(), before);
    }
}
