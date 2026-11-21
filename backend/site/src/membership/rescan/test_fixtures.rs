//! Fixtures the re-scan tests of several modules share: the worker site and its targets, and a
//! joined node folder to install a projection into.

use std::{fs, path::PathBuf};

use dotcore_domain::{BindAddress, test_support::canonical_tempdir};
use dotcore_node_hardware::MachineDescription;
use dotcore_proto::dotcore::{
    catalog::v1::OciPlatform,
    node::v1::{DeclaredMachine, NodeObservationConfiguration},
    site::v1::{
        ApplicationRuntimeBinding, DockerApplicationRuntimeAdapter, ExecutionTarget, Site,
        application_runtime_binding, execution_target,
    },
};

use crate::{
    atomic::StdFileSystem,
    membership::join::{
        rewrite_bootstrap,
        test_fixtures::{InitializedSite, initialized_site, worker_node, worker_targets},
    },
    node::folder::{
        CertificateFingerprint, NodeFolderBootstrap, NodeFolderManager, WORKER_MANIFEST_FILE,
    },
};

/// The worker node the re-scan tests re-scan.
pub(super) const WORKER: &str = "node-worker";

/// Returns the initialized site plus its manager, a declared worker and that worker's two targets.
/// The kept `InitializedSite` holds the fixture's temporary directory.
pub(super) fn worker_site() -> (InitializedSite, Site) {
    let fixture = initialized_site();
    let mut site = fixture.site.clone();
    site.nodes.push(worker_node(WORKER, "Worker", "10.0.0.7"));
    site.execution_targets.extend(worker_targets(WORKER));
    (fixture, site)
}

/// Returns the worker's committed targets, in site order.
pub(super) fn committed(site: &Site) -> Vec<ExecutionTarget> {
    site.execution_targets
        .iter()
        .filter(|target| target.site_node_id == WORKER)
        .cloned()
        .collect()
}

/// Returns the worker's committed target with `role` as its name suffix, which its runtime binding
/// carries: `model` or `application`.
pub(super) fn target_by_role(targets: &[ExecutionTarget], role: &str) -> ExecutionTarget {
    targets
        .iter()
        .find(|target| {
            matches!(
                target.runtime_binding,
                Some(execution_target::RuntimeBinding::ModelRuntime(_))
            ) == (role == "model")
        })
        .cloned()
        .expect("a worker target of this role")
}

/// A Docker application target declared on `node_id`, as a node with the Docker applications
/// capability declares it.
pub(super) fn docker_application_target(node_id: &str) -> ExecutionTarget {
    ExecutionTarget {
        execution_target_id: format!("{node_id}-docker-target"),
        display_name: "Docker applications".to_owned(),
        site_node_id: node_id.to_owned(),
        platform: Some(OciPlatform {
            operating_system: "linux".to_owned(),
            architecture: "amd64".to_owned(),
            variant: None,
        }),
        accelerator_device_ids: Vec::new(),
        runtime_binding: Some(execution_target::RuntimeBinding::ApplicationRuntime(
            ApplicationRuntimeBinding {
                adapter: Some(application_runtime_binding::Adapter::DockerRuntime(
                    DockerApplicationRuntimeAdapter {},
                )),
            },
        )),
    }
}

/// Simulated hardware the fixture node declares for its simulated targets.
pub(super) const SIMULATED: &str = "rtx-5090";

/// The whole projection a node folder installs, and the node's identity, as a joined node folder
/// holds them. A re-scan never changes the identity parts.
pub(super) struct NodeFolder {
    _directory: tempfile::TempDir,
    pub(super) root: PathBuf,
    pub(super) bootstrap: NodeFolderBootstrap,
}

impl NodeFolder {
    /// Writes a node manifest for `base`'s site and node at `root`, installing `targets` under
    /// `observation` and declaring the simulated machine the node's targets were built from.
    pub(super) fn new(
        site_id: &str,
        observation: NodeObservationConfiguration,
        targets: Vec<ExecutionTarget>,
    ) -> Self {
        let directory = canonical_tempdir().expect("node folder fixture");
        let root = directory.path().join("node");
        fs::create_dir_all(&root).expect("node folder directory");
        let declared = DeclaredMachine {
            choices: vec![SIMULATED.to_owned()],
            description: Some(
                MachineDescription::simulated(&[SIMULATED.to_owned()], "amd64")
                    .expect("simulated machine")
                    .to_stored(),
            ),
        };
        let bootstrap = NodeFolderBootstrap::new(
            site_id.to_owned(),
            WORKER,
            CertificateFingerprint::for_certificate(b"worker-leaf-certificate"),
            NodeFolderManager::new(
                "manager-node",
                "https://10.0.0.6:7443",
                CertificateFingerprint::for_certificate(b"manager-leaf-certificate"),
            )
            .expect("manager endpoint"),
            observation,
            targets,
            BindAddress::parse("10.0.0.7:7443").expect("private bind address"),
        )
        .and_then(|bootstrap| bootstrap.with_declared_machine(Some(declared)))
        .expect("node manifest");
        rewrite_bootstrap(&StdFileSystem, &root, &bootstrap).expect("write the node manifest");
        Self {
            _directory: directory,
            root,
            bootstrap,
        }
    }

    pub(super) fn manifest_bytes(&self) -> Vec<u8> {
        fs::read(self.root.join(WORKER_MANIFEST_FILE)).expect("the node manifest")
    }
}
