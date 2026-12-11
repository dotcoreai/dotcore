//! Shared support for engine unit tests: engine fixtures, catalogs and target capabilities.
//!
//! Engine tests and the tests of the modules above them build their models, catalogs, snapshots
//! and fixture servers here. Like the engine code, it imports only engine and lower modules, so
//! it moves with the engines.

use dotcore_domain::test_support::model::local_model_snapshot;
use dotcore_proto::dotcore::{
    deployment::v1::ArtifactPreparationPolicy,
    model::v1::{ModelDeploymentSnapshot, model_deployment_snapshot},
};
use dotcore_site::node::target_inventory::{
    NodeAcceleratorObservation, RuntimePlatformObservation, TargetCapabilityInventory,
    TargetCapabilityReconciler,
};

pub(crate) mod basalt;
pub(crate) mod http;
pub(crate) mod ninfer;
pub(crate) mod nix;
pub(crate) mod omlx;
pub(crate) mod strata;

/// Unsigned engine parameter values for the given parameter and value pairs, in order.
pub(crate) fn unsigned_parameter_values<'a>(
    values: impl IntoIterator<Item = (&'a str, u64)>,
) -> dotcore_proto::dotcore::catalog::v1::ParameterValues {
    use dotcore_proto::dotcore::catalog::v1::{
        ParameterValue, ParameterValues, parameter_value::Value,
    };

    ParameterValues {
        values: values
            .into_iter()
            .map(|(parameter_id, value)| ParameterValue {
                parameter_id: parameter_id.to_owned(),
                value: Some(Value::UnsignedInteger(value)),
            })
            .collect(),
    }
}

/// The transport sizing status of `level`.
pub(crate) fn sizing_status(
    level: dotcore_proto::dotcore::model::v1::SizingLevel,
) -> Option<dotcore_proto::dotcore::model::v1::SizingStatus> {
    Some(dotcore_proto::dotcore::model::v1::SizingStatus {
        level: level as i32,
    })
}

/// The transport sizing status of a class or binding no sizing evidence covers.
pub(crate) fn not_sized() -> Option<dotcore_proto::dotcore::model::v1::SizingStatus> {
    sizing_status(dotcore_proto::dotcore::model::v1::SizingLevel::NotSized)
}

/// The transport sizing status of a fitted mark, the fixtures' usual one.
pub(crate) fn fitted() -> Option<dotcore_proto::dotcore::model::v1::SizingStatus> {
    sizing_status(dotcore_proto::dotcore::model::v1::SizingLevel::Fitted)
}

/// Model runtime binding of a Docker-bound target, which realizes OCI artifacts.
pub(crate) fn docker_model_runtime_binding()
-> dotcore_proto::dotcore::site::v1::execution_target::RuntimeBinding {
    use dotcore_proto::dotcore::site::v1::{
        ModelRuntimeBinding, execution_target::RuntimeBinding, model_runtime_binding::Adapter,
    };

    RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
        adapter: Some(Adapter::DockerRuntime(Default::default())),
    })
}

pub(crate) fn execution_target_capabilities(
    platform: dotcore_domain::ExecutionPlatform,
) -> (
    dotcore_proto::dotcore::site::v1::ExecutionTarget,
    TargetCapabilityInventory,
) {
    execution_target_capabilities_with_memory(
        platform,
        dotcore_domain::MemoryArchitecture::Dedicated,
    )
}

pub(crate) fn execution_target_capabilities_with_memory(
    platform: dotcore_domain::ExecutionPlatform,
    memory_architecture: dotcore_domain::MemoryArchitecture,
) -> (
    dotcore_proto::dotcore::site::v1::ExecutionTarget,
    TargetCapabilityInventory,
) {
    let target_id = "fixture-target";
    let node_id = "fixture-node";
    let target = dotcore_proto::dotcore::site::v1::ExecutionTarget {
        execution_target_id: target_id.to_owned(),
        display_name: target_id.to_owned(),
        site_node_id: node_id.to_owned(),
        accelerator_device_ids: vec!["0".to_owned()],
        platform: Some(platform.to_oci_platform()),
        runtime_binding: Some(docker_model_runtime_binding()),
    };
    let accelerator = NodeAcceleratorObservation::nvidia(node_id, "580.173.02")
        .with_memory_architecture(Some(memory_architecture));
    let accelerator = match memory_architecture {
        dotcore_domain::MemoryArchitecture::Dedicated => accelerator
            .with_device_memory("GPU-0", Some(34_190_917_632), None)
            .with_host_memory(68_719_476_736, 68_719_476_736),
        dotcore_domain::MemoryArchitecture::Unified => {
            accelerator.with_host_memory(34_190_917_632, 34_190_917_632)
        }
    };
    let inventory = TargetCapabilityReconciler::reconcile_now(
        [&target],
        [RuntimePlatformObservation::available(target_id, platform)],
        [accelerator],
    );
    (target, inventory)
}

/// Rendered reference of the fixture engine image when it is declared by tag only.
pub(crate) const TAG_ONLY_ENGINE_REFERENCE: &str = "registry.dotcore.test/fixture:dev";

/// The simulated-site fixture catalog with its engine artifact rewritten by `engine`, which
/// receives the engine declaration YAML.
pub(crate) fn fixture_engine_catalog(
    engine: impl FnOnce(String) -> String,
) -> dotcore_catalog::Catalog {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site/catalog");
    let root = tempfile::tempdir().expect("Catalog root");
    for directory in ["engines", "models", "hardware-classes"] {
        std::fs::create_dir_all(root.path().join(directory)).expect("Catalog directory");
    }
    std::fs::copy(
        fixture.join("hardware-classes/fixture-nvidia.yaml"),
        root.path().join("hardware-classes/fixture-nvidia.yaml"),
    )
    .expect("fixture hardware class");
    std::fs::copy(
        fixture.join("models/fixture-model.yaml"),
        root.path().join("models/fixture-model.yaml"),
    )
    .expect("fixture model");
    let declaration =
        std::fs::read_to_string(fixture.join("engines/fixture.yaml")).expect("fixture engine");
    std::fs::write(
        root.path().join("engines/fixture.yaml"),
        engine(declaration),
    )
    .expect("fixture engine");
    dotcore_catalog::test_support::write_single_release_lines(root.path());
    dotcore_catalog::Catalog::load_with_policy(
        root.path(),
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("fixture engine catalog")
}

/// A catalog of the declarations `files` hold, each at its path under the catalog root, with the
/// shared hardware classes.
pub(crate) fn catalog_with_files(files: &[(&str, &str)]) -> dotcore_catalog::Catalog {
    let root = tempfile::tempdir().expect("catalog root");
    for (path, content) in files {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("directory")).expect("directory");
        std::fs::write(path, content).expect("declaration");
    }
    dotcore_catalog::test_support::write_hardware_classes(root.path());
    dotcore_catalog::test_support::write_single_release_lines(root.path());
    dotcore_catalog::Catalog::load_with_policy(
        root.path(),
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("fixture catalog")
}

/// The loopback endpoint of a fixture engine's http service on `port`.
pub(crate) fn loopback_endpoint(port: u16) -> dotcore_runtime::LoopbackEndpoint {
    dotcore_runtime::LoopbackEndpoint {
        port_name: "http".to_owned(),
        host_port: port,
    }
}

/// Returns the fixture local snapshot with its engine image declared by tag only, as a
/// local-development image, retaining `launch_identity` (empty when its hosting node resolves it).
pub(crate) fn tag_only_engine_snapshot(launch_identity: &str) -> ModelDeploymentSnapshot {
    let mut snapshot = local_model_snapshot("fixture-model");
    retain_tag_only_engine(&mut snapshot, launch_identity);
    snapshot
}

/// Declares the snapshot's engine image by the tag [`TAG_ONLY_ENGINE_REFERENCE`], retaining
/// `launch_identity` under the local-development policy.
pub(crate) fn retain_tag_only_engine(
    snapshot: &mut ModelDeploymentSnapshot,
    launch_identity: &str,
) {
    let Some(model_deployment_snapshot::Source::Local(local)) = snapshot.source.as_mut() else {
        panic!("tag-only engine requires a local snapshot");
    };
    let engine = local.engine_artifact.as_mut().expect("snapshot engine");
    let reference = engine
        .artifact
        .as_mut()
        .and_then(dotcore_domain::test_support::oci::reference_mut)
        .expect("snapshot engine reference");
    reference.tag = Some("dev".to_owned());
    reference.digest = None;
    engine.preparation_policy = ArtifactPreparationPolicy::LocalDevelopment as i32;
    engine.launch_identity = launch_identity.to_owned();
}
