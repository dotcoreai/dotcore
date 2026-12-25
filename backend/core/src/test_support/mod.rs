//! Shared support for backend unit tests.

pub(crate) use dotcore_domain::test_support::{
    canonical_tempdir, child,
    model::{local_model_configuration, local_model_snapshot},
};
pub(crate) use dotcore_site::test_support::{identity_allocator, private_tls};
use dotcore_site::validation::SiteDeclarationRules;

pub(crate) const DIAGNOSTIC_DEADLOCK_WATCHDOG: std::time::Duration =
    std::time::Duration::from_secs(10);

/// Serializes unit tests whose child processes have tight startup deadlines with tests that run
/// the host `nix`, whose evaluation load would otherwise delay those children.
pub(crate) fn host_process_load_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Sets up the administrator on a fixture site that will compose a manager.
pub(crate) fn set_up_site_administrator(root: &std::path::Path) {
    crate::StoppedSiteAccess::open(root)
        .expect("stopped fixture site")
        .set_administrator(
            "fixture-admin",
            &dotcore_domain::deployment::secret::SecretValue::new("fixture password long"),
        )
        .expect("fixture administrator");
}

/// Loads the simulated-site fixture catalog with its engine image declared by tag only, the
/// shape of a locally built development image.
pub(crate) fn tag_only_engine_catalog() -> dotcore_catalog::Catalog {
    let digest = r#"digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }"#;
    crate::model::engine::test_support::fixture_engine_catalog(|engine| {
        assert!(engine.contains(digest), "fixture engine is digest-pinned");
        engine.replace(digest, r#"tag: "dev""#)
    })
}

/// Synthetic platform catalog holding only the OpenAI-compatible upstream template, for tests of
/// upstream model deployments that never touch local models.
pub(crate) fn upstream_template_catalog() -> dotcore_catalog::Catalog {
    dotcore_catalog::CatalogBuilder::new()
        .upstream_model_template(
            "openai-compatible",
            dotcore_catalog::test_support::openai_compatible_template(),
        )
        .build()
        .expect("upstream template catalog")
}

/// A site repository over [`routed_site`] of `deployment_ids`, and the directory holding its
/// file, which must outlive the repository.
pub(crate) fn routed_site_repository(
    deployment_ids: &[&str],
) -> (dotcore_site::repository::SiteRepository, tempfile::TempDir) {
    let directory = canonical_tempdir().expect("site directory");
    let path = directory.path().join("site.yaml");
    std::fs::write(
        &path,
        dotcore_proto::yaml::to_string(&routed_site(deployment_ids)).expect("site YAML"),
    )
    .expect("site fixture");
    let site = dotcore_site::repository::SiteRepository::load(&path, site_declaration_rules())
        .expect("site");
    (site, directory)
}

/// A single-node site with one local model deployment per id in `deployment_ids`, which routes
/// may name as members.
pub(crate) fn routed_site(deployment_ids: &[&str]) -> dotcore_proto::dotcore::site::v1::Site {
    use dotcore_proto::dotcore::{
        catalog::v1::{ModelParallelShape, OciPlatform},
        deployment::v1::ExactPlacement,
        model::v1::{
            ModelDeploymentDeclaration, ModelDeploymentDesiredState,
            ModelDeploymentLifecycleTransition,
        },
        site::v1::{
            DeploymentIdentityAllocator, ExecutionTarget, ModelRuntimeBinding,
            SimulatedRuntimeAdapter, SimulatedRuntimeScenario, Site, SiteManagerRole, SiteNode,
            execution_target, model_runtime_binding,
        },
    };

    let model = |model_deployment_id: &str| ModelDeploymentDeclaration {
        model_deployment_id: model_deployment_id.to_owned(),
        model_deployment_name: model_deployment_id.to_owned(),
        placement: Some(ExactPlacement {
            site_node_id: "node-one".to_owned(),
            execution_target_id: "model-target".to_owned(),
        }),
        requested_parallel_shape: ModelParallelShape::One as i32,
        snapshot: Some(local_model_snapshot(model_deployment_id)),
        desired_state: ModelDeploymentDesiredState::Present as i32,
        lifecycle_generation: 1,
        lifecycle_transition: ModelDeploymentLifecycleTransition::Create as i32,
        ..Default::default()
    };
    Site {
        site_id: "site-one".to_owned(),
        nodes: vec![SiteNode {
            node_id: "node-one".to_owned(),
            host: "127.0.0.1".to_owned(),
            display_name: "Node one".to_owned(),
            site_manager: Some(SiteManagerRole {}),
            manager_host: String::new(),
        }],
        deployment_identity_allocator: Some(DeploymentIdentityAllocator {
            suffix_key: "0123456789abcdef".to_owned(),
            next_sequence: 3,
        }),
        execution_targets: vec![ExecutionTarget {
            execution_target_id: "model-target".to_owned(),
            display_name: "model-target".to_owned(),
            site_node_id: "node-one".to_owned(),
            platform: Some(OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "amd64".to_owned(),
                variant: None,
            }),
            runtime_binding: Some(execution_target::RuntimeBinding::ModelRuntime(
                ModelRuntimeBinding {
                    adapter: Some(model_runtime_binding::Adapter::SimulatedRuntime(
                        SimulatedRuntimeAdapter {
                            default_scenario: Some(SimulatedRuntimeScenario::default()),
                            deployment_scenarios: Vec::new(),
                        },
                    )),
                },
            )),
            accelerator_device_ids: vec!["GPU-00000000-0000-0000-0000-000000005090".to_owned()],
        }],
        model_deployments: deployment_ids.iter().map(|id| model(id)).collect(),
        ..Default::default()
    }
}

/// The manager's deployment log reader with no node reachable: a history read of a node-hosted
/// deployment comes back unavailable and a follow fails.
pub(crate) fn disconnected_node_logs() -> crate::deployment_logs::NodeDeploymentLogs {
    use dotcore_site::{
        node::control::ManagerNodeControlCoordinator, repository::SiteRepository,
        view::fencing::ManagerSession, worker_channels::WorkerChannels,
    };

    let directory = canonical_tempdir().expect("site directory");
    let path = directory.path().join("site.yaml");
    std::fs::write(
        &path,
        dotcore_proto::yaml::to_string(&routed_site(&[])).expect("site YAML"),
    )
    .expect("write site YAML");
    // The reader only reads the site it loaded, so the file may go with its directory.
    let site = SiteRepository::load(&path, site_declaration_rules()).expect("site repository");
    crate::deployment_logs::NodeDeploymentLogs::new(
        WorkerChannels::trusting_no_worker(dotcore_domain::timing::Timing::test().private),
        site,
        ManagerNodeControlCoordinator::on_system_clock(
            ManagerSession::generate().expect("manager session"),
        ),
    )
}

/// The owners' site declaration rules, for unit tests that load or validate a site.
pub(crate) fn site_declaration_rules() -> SiteDeclarationRules {
    crate::model::site_declaration_rules()
}

/// A secret generator whose values tests can predict: the `n`th call returns `secret<n>` padded
/// with `x` to the requested length.
pub(crate) fn test_secret_generator() -> std::sync::Arc<dyn crate::SecretGenerator> {
    std::sync::Arc::new(SequentialSecretGenerator::default())
}

/// The `n`th value [`test_secret_generator`] returns at `length`, counting from 1.
pub(crate) fn sequential_secret(n: usize, length: usize) -> String {
    let mut value = format!("secret{n}");
    value.extend(std::iter::repeat_n('x', length.saturating_sub(value.len())));
    value.truncate(length);
    value
}

#[derive(Default)]
struct SequentialSecretGenerator {
    calls: std::sync::atomic::AtomicUsize,
}

impl crate::SecretGenerator for SequentialSecretGenerator {
    fn generate(&self, length: usize) -> anyhow::Result<String> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Ok(sequential_secret(n, length))
    }
}
