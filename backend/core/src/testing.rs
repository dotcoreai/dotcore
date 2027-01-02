//! Test entry points of the backend library, compiled only with the `test-support` feature, so a
//! production build carries none of them.
//!
//! Integration and command-line tests reach every test-only control through this one module: the
//! manual and virtual clocks a composed backend reads, its timing policy, the view of a site
//! manager's node liveness, the relaxed file flush, a fake host-name resolver, simulated
//! inference holds, the share string codec, a fake tailcat transport, a local tailcat relay, the
//! host memory reserve, the profile compatibility read, the resource estimate on a target and its
//! by-context refusal for lacking sizing, the ninfer context pool read, and the preparation output
//! a node retains. Each item stays defined beside the code it controls.

pub use dotcore_domain::{
    clock::{ManualClock, VirtualClock},
    fs_sync::relax_sync_for_tests,
    test_support::{
        host_resolver::FakeHostResolver,
        ports::{ReservedPort, reserve_port},
    },
    timing::{
        MISSED_PUBLICATIONS_BEFORE_REOPEN, NodeControlTiming, TEST_TIMING_ENVIRONMENT, Timing,
    },
};
pub use dotcore_site::node::control::NodeLivenessAges;
pub use dotcore_site::test_support::{read_site_pair, write_site, write_site_pair};

/// Makes one synthetic provider configuration and its separately owned private inputs.
pub fn upstream_fixture_parts(
    id: &str,
    input: &dotcore_proto::dotcore::model::v1::UpstreamModelDesiredConfiguration,
) -> (
    dotcore_proto::dotcore::model::v1::StoredUpstreamConfiguration,
    dotcore_proto::dotcore::site::manager::v1::ModelSecrets,
) {
    let (stored, private) = crate::model::repository::upstream_parts(id, input, None).unwrap();
    (
        stored,
        private.expect("credential-bearing provider fixture"),
    )
}

pub use crate::{
    access::ShareString,
    composition::NodeLiveness,
    inference::simulated::SimulatedInferenceTestSupport,
    site_sharing::{Relays, test_relay::LocalRelay},
    upstream_endpoint::{FakeTunnel, FakeTunnelReach},
};

/// Bytes a host pool of `total` bytes keeps free for the operating system and a starting
/// workload's processes, so hardware tests load what the product would.
pub fn host_reserve_bytes(total: u64) -> u64 {
    crate::capacity::host_reserve_bytes(total)
}

/// Evaluates every profile of `models` on `targets` through the profile compatibility read, with
/// an optional sizing scenario.
pub fn profile_compatibility(
    catalog: &dotcore_catalog::Catalog,
    models: &[dotcore_proto::dotcore::catalog::v1::Model],
    targets: &[dotcore_proto::dotcore::site::v1::ExecutionTarget],
    scenario: Option<&crate::model::sizing_scenario::SizingScenario>,
    inventory: &dotcore_site::node::target_inventory::TargetCapabilityInventory,
) -> dotcore_proto::dotcore::model::v1::ListModelProfileCompatibilityResponse {
    crate::model::compatibility::evaluate_profile_compatibility(
        catalog,
        models,
        targets,
        scenario,
        Some(inventory),
        &Default::default(),
    )
}

/// Whether an estimate failed because by context needs the catalog's sizing, which the selection
/// lacks, so only full GPU launches it.
pub fn by_context_needs_sizing(error: &anyhow::Error) -> bool {
    use crate::model::{
        declaration_error::ModelDeclarationError, resolution::ModelLaunchResolutionError,
    };

    matches!(
        error.downcast_ref::<ModelDeclarationError>(),
        Some(ModelDeclarationError::ConfigurationRejected(rejection))
            if matches!(**rejection, ModelLaunchResolutionError::ByContextNeedsSizing)
    )
}

/// Whether an estimate failed because this engine configuration cannot guarantee a total.
pub fn by_context_unsupported(error: &anyhow::Error) -> bool {
    use crate::model::{
        declaration_error::ModelDeclarationError, resolution::ModelLaunchResolutionError,
    };

    matches!(
        error.downcast_ref::<ModelDeclarationError>(),
        Some(ModelDeclarationError::ConfigurationRejected(rejection))
            if matches!(**rejection, ModelLaunchResolutionError::ByContextUnsupported)
    )
}

/// Estimates one profile's configuration on `target`, idle as `inventory` observes it, through the
/// resource estimate the deploy dialogs read, context bounds and overcommit included.
pub fn estimate_on_target(
    catalog: &dotcore_catalog::Catalog,
    model_id: &str,
    profile_id: &str,
    configuration: &dotcore_proto::dotcore::model::v1::LocalModelDeploymentConfiguration,
    target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
    inventory: &dotcore_site::node::target_inventory::TargetCapabilityInventory,
) -> anyhow::Result<dotcore_proto::dotcore::model::v1::EstimateLocalModelResourcesResponse> {
    let model_id = dotcore_catalog::CatalogModelId(model_id.to_owned());
    let completed = crate::model::resolution::apply_profile_defaults(
        catalog,
        &model_id,
        profile_id,
        configuration,
    )?;
    Ok(crate::model::planner::estimate_on_execution_target(
        catalog,
        &model_id,
        profile_id,
        configuration,
        &completed,
        target,
        inventory,
        &Default::default(),
    )?)
}

/// Device context pool capacity in bytes that a ninfer metrics page reports, as the started
/// context read parses it.
pub fn ninfer_device_pool_capacity_bytes(metrics: &str) -> Option<u64> {
    crate::model::engine::ninfer::device_pool_capacity_bytes(metrics)
}

/// Declarations of the metrics each writer exports, in the order node hardware, forwarder, router,
/// model deployments and application deployments, for a site collecting hardware every
/// `refresh_interval`. The composed catalog must contain every one.
pub fn writer_metric_descriptors(
    refresh_interval: std::time::Duration,
) -> Vec<dotcore_observability::MetricDescriptor> {
    let mut descriptors = dotcore_site::node::metrics::hardware_metric_descriptors();
    descriptors.extend(dotcore_observability::forwarder_metric_descriptors());
    descriptors.extend(crate::router::metrics::router_metric_descriptors());
    descriptors
        .extend(crate::model::realizer::metrics::deployment_metric_descriptors(refresh_interval));
    descriptors.extend(crate::application::application_metric_descriptors(
        refresh_interval,
    ));
    descriptors
}

/// Appends one stdout line to a preparation step of a deployment, in the node store at
/// `node_store`, as the hosting node does while it prepares the deployment. `step_source` is the
/// step's log source name.
pub fn append_preparation_log(
    node_store: &std::path::Path,
    deployment_id: &str,
    step_source: &str,
    time: std::time::SystemTime,
    line: &str,
) {
    let step = crate::deployment_logs::step_from_source_name(step_source)
        .expect("a preparation step source name");
    crate::deployment_logs::PreparationLogs::on_system_clock(node_store)
        .writer(deployment_id, step)
        .append(
            time,
            dotcore_runtime::RuntimeLogStreamKind::Stdout,
            line.as_bytes(),
        );
}
