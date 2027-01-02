//! Process configuration and complete backend capability composition.

mod backend;
mod configuration;
mod controllers;
mod filesystem;
#[cfg(feature = "test-support")]
mod isolated;
mod loading;
#[cfg(test)]
mod local_node;
mod node;
mod node_binding;
mod private;
mod routes;
mod runtime;
mod runtime_adapters;
mod services;
#[cfg(test)]
mod tests;

use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use anyhow::anyhow;
use dotcore_catalog::{Catalog, service::CatalogService};
use dotcore_domain::{
    SitePaths, clock::Clock, hardware_observation::HardwareSnapshotSource, timing::Timing,
};
use dotcore_observability::{
    InMemoryMetricStore, InMemoryStoreConfig, InProcessBucketTransport, MetricBucketIngest,
    MetricDescriptor, RecentRequestHistory, RecentRequestHistoryConfig,
    forwarder_metric_descriptors,
};
use dotcore_site::{
    SITE_FILE,
    initial::input_store::SiteInputLockError,
    node::{
        binding::BoundSiteNode,
        control::ManagerNodeControlCoordinator,
        metrics::hardware_metric_descriptors,
        registry::NodeRegistry,
        session::InProcessNodeControlTransport,
        stream::{ManagerNodeControlStreams, NodeControlStreamConfiguration},
        target_inventory::TargetCapabilitySource,
    },
    repository::{SiteRepository, SiteRepositoryError},
    service::SiteService,
    store::{FileCurrentState, prepare_site_node_store},
    view::{
        desired::ManagerNodeViewPublisher,
        fencing::{ManagerSession, NodeIncarnation},
    },
    worker_channels::WorkerChannels,
};
use tracing::{Instrument, Span, debug, error, field, info, info_span, warn};

use crate::{
    application::{
        ApplicationConfigurationSources, ApplicationController, ApplicationControllerConfiguration,
        ApplicationLoginDefault, service::ApplicationService,
    },
    model::{
        owner::{DeploymentProjection, InferenceController, ModelOwnerDependencies},
        service::ModelDeploymentService,
        upstream_reach::UpstreamReach,
    },
    route_manager::{
        RouteAvailabilityTargetsSource, RouteDeclarationRepository, RouteManager, RouteService,
    },
    router::{InferenceRouter, RouterDependencies},
    scheduler::{ControllerLifecycle, ModelScheduler, SchedulerTask, SchedulingRuleService},
    serving_state::{
        ServingTargetsPublisher, ServingTargetsSource,
        activity::ActivityTracker,
        wake::{WakeInbox, WakeSignals, wake_channel},
    },
};
pub use backend::{Backend, BackendOptions};
use backend::{BackendSettings, ObserverStarters};
#[cfg(feature = "test-support")]
pub use backend::{BackendTestOverrides, MetricRecorderSlot, NodeLiveness};
pub use configuration::{
    BackendConfiguration, BackendConfigurationError, BackendRole, DEFAULT_INFERENCE_PORT,
    DEFAULT_MANAGEMENT_ADDR, DEFAULT_PRIVATE_PORT, DEV_SOURCE_FLAKE_ENV, FRONTEND_ORIGIN_ENV,
    INFERENCE_ADDR_ENV, MANAGEMENT_ADDR_ENV, ManagerPrivateListener, NodeRole,
    PACKAGED_SOURCE_FLAKE_ENV, PRIVATE_ADDR_ENV, PathOverrides, ServerConfiguration, node_role,
};
#[cfg(test)]
use controllers::default_collector;
use controllers::system_collector;
#[cfg(feature = "test-support")]
pub use isolated::{IsolatedApplicationService, IsolatedModelService};
pub use loading::{catalog_validator, load_catalog, load_site, site_input_validator, site_rules};
use loading::{load_backend_catalog, load_backend_site};
use services::inference_route_resolver;

pub type SelectedModelService = ModelDeploymentService;
pub type SelectedCatalogService = CatalogService;
pub(crate) type SelectedRouteService = RouteService;

/// Backend services built from an immutable catalog snapshot and validated site state.
struct BackendServices {
    /// What the model owner was composed over, for the composition tests: the catalog and the
    /// site state.
    #[cfg(test)]
    model_pointers: (*const dotcore_catalog::Catalog, usize),

    /// The apps controller behind the application service, for the composition tests.
    #[cfg(test)]
    application_controller: ApplicationController,
    model_service: SelectedModelService,
    application_service: ApplicationService,
    manager: ManagerBackendServices,
    observers: ObserverStarters,
    node_lifecycle: ManagerNodeControlCoordinator,

    /// Realization of the manager's own SiteNode, alive for as long as the backend serves.
    node: node::NodeLifecycle,
}

/// Public owner and routing capabilities composed only for the site manager process.
struct ManagerBackendServices {
    catalog_service: SelectedCatalogService,
    route_service: SelectedRouteService,
    scheduling_rule_service: SchedulingRuleService,
    api_key_service: crate::access::ApiKeyService,
    model_share_service: crate::access::ModelShareService,
    session_service: crate::access::SessionService,

    /// Who may manage the site: the administrator, console sessions and the local credential.
    sign_in: crate::access::SignInManager,

    /// The model scheduler's decision task, stopped with this composition.
    scheduler_task: SchedulerTask,
    inference_router: InferenceRouter,

    /// The site's tailcat server, serving the share entry point while the site shares.
    sharing: crate::site_sharing::SharingTask,
    site_service: Arc<SiteService>,
    diagnostic_service: crate::diagnostic::SiteDiagnosticService,
    metrics_service: crate::metrics::MetricsService,

    /// The capacity component's node memory read.
    capacity_service: crate::capacity::CapacityService,

    /// Publisher of owner reads to open resource watches, parked while nobody watches.
    resource_watch: crate::resource_watch::ResourceWatchHub,

    /// Receiver of every node's metric bucket stream, the manager's own node in process.
    metric_buckets: Arc<MetricBucketIngest>,

    /// Node control streams of every node, the manager's own node in process.
    node_control_streams: ManagerNodeControlStreams,

    /// Projection of node-hosted deployments into serving targets, stopped with this composition.
    node_targets: crate::model::owner::NodeTargetProjectorTask,

    /// The site's in-memory authority, which joins record new nodes into.
    site_repository: SiteRepository,
}

/// Builds the active model service from validated catalog, site, and runtime inputs, composed
/// with the whole site manager, including its own SiteNode in process, but without backend
/// transports, on the test timing and clock.
#[cfg(feature = "test-support")]
pub async fn model_service_for(
    configuration: &SitePaths,
) -> CompositionResult<IsolatedModelService> {
    model_service_with_sources_for(configuration, Default::default()).await
}

/// Builds the active model service like `model_service_for`, with the Dotcore sources the
/// manager's own SiteNode builds Nix artifacts from, so it can host development-source
/// deployments.
#[cfg(feature = "test-support")]
pub async fn model_service_with_sources_for(
    configuration: &SitePaths,
    dotcore_sources: dotcore_domain::nix::DotcoreSources,
) -> CompositionResult<IsolatedModelService> {
    let span = info_span!(
        "model_composition",
        operation = "model_composition",
        outcome = field::Empty,
        error_kind = field::Empty,
    );
    let result = async {
        let settings =
            BackendSettings::with_overrides(BackendOptions::test(), BackendTestOverrides::test());
        let collector = system_collector(settings.clock());
        let worker_channels = WorkerChannels::trusting_no_worker(settings.options.timing.private);
        let services = compose_capabilities_with_current(
            configuration,
            ManagerProcessInputs {
                telemetry_sink: None,
                dotcore_sources,
                timing: settings.checked_timing()?,
                manager_write_custody: None,
            },
            0,
            settings,
            collector,
            None,
            worker_channels,
        )
        .await?;
        Ok(IsolatedModelService::new(services))
    }
    .instrument(span.clone())
    .await;
    record_composition_result(&span, &result);
    result
}

/// Builds the application service of a fully composed site manager, including its own SiteNode in
/// process, but without backend transports, on the test timing and clock. Applications publish
/// `inference_port` as the site's inference endpoint.
#[cfg(feature = "test-support")]
pub async fn application_service_for(
    configuration: &SitePaths,
    inference_port: u16,
) -> CompositionResult<IsolatedApplicationService> {
    let span = info_span!(
        "application_composition",
        operation = "application_composition",
        outcome = field::Empty,
        error_kind = field::Empty,
    );
    let result = async {
        let settings =
            BackendSettings::with_overrides(BackendOptions::test(), BackendTestOverrides::test());
        let collector = system_collector(settings.clock());
        let worker_channels = WorkerChannels::trusting_no_worker(settings.options.timing.private);
        let services = compose_capabilities_with_current(
            configuration,
            ManagerProcessInputs {
                telemetry_sink: None,
                dotcore_sources: Default::default(),
                timing: settings.checked_timing()?,
                manager_write_custody: None,
            },
            inference_port,
            settings,
            collector,
            None,
            worker_channels,
        )
        .await?;
        Ok(IsolatedApplicationService::new(services))
    }
    .instrument(span.clone())
    .await;
    record_composition_result(&span, &result);
    result
}

#[cfg(test)]
async fn compose_capabilities<C>(
    configuration: &SitePaths,
    telemetry_sink: Option<Arc<dyn crate::telemetry::TelemetrySink>>,
    inference_port: u16,
    options: BackendOptions,
    overrides: BackendTestOverrides,
    collector: C,
) -> CompositionResult<BackendServices>
where
    C: HardwareSnapshotSource + Send + Sync + 'static,
{
    let settings = BackendSettings::with_overrides(options, overrides);
    let worker_channels = WorkerChannels::trusting_no_worker(options.timing.private);
    compose_capabilities_with_current(
        configuration,
        ManagerProcessInputs {
            telemetry_sink,
            dotcore_sources: Default::default(),
            timing: settings.checked_timing()?,
            manager_write_custody: None,
        },
        inference_port,
        settings,
        collector,
        None,
        worker_channels,
    )
    .await
}

/// Inputs of the site manager and its own SiteNode taken from the process rather than the site.
struct ManagerProcessInputs {
    telemetry_sink: Option<Arc<dyn crate::telemetry::TelemetrySink>>,
    manager_write_custody: Option<Arc<dyn Send + Sync>>,

    /// Dotcore sources the manager node builds Nix artifacts from, when it hosts them.
    dotcore_sources: dotcore_domain::nix::DotcoreSources,

    /// Timing policy the manager and its node run, already checked.
    timing: Timing,
}

async fn compose_capabilities_with_current<C>(
    configuration: &SitePaths,
    process: ManagerProcessInputs,
    inference_port: u16,
    settings: BackendSettings,
    collector: C,
    current: Option<FileCurrentState>,
    worker_channels: WorkerChannels,
) -> CompositionResult<BackendServices>
where
    C: HardwareSnapshotSource + Send + Sync + 'static,
{
    let span = info_span!(
        "backend_composition",
        operation = "backend_composition",
        execution_target_count = field::Empty,
        outcome = field::Empty,
        error_kind = field::Empty,
    );
    let timing = process.timing;
    let catalog_revision = process
        .dotcore_sources
        .packaged
        .as_ref()
        .map(|source| source.revision().to_owned());
    let result = async {
        let (foundation, node_start) = manager_foundation_for(
            configuration,
            current,
            catalog_revision,
            collector,
            &settings,
            timing,
        )
        .await?;
        let sign_in = sign_in_for(
            configuration,
            &foundation,
            &timing,
            process.manager_write_custody.clone(),
        )
        .await?;
        #[cfg(test)]
        let model_pointers = (
            Arc::as_ptr(&foundation.inputs.catalog),
            foundation.inputs.site_repository.state_pointer(),
        );
        let (serving_targets_publisher, serving_targets) = ServingTargetsPublisher::new();
        // The manager's router writes request batches into the telemetry folder its own node
        // writes launch and memory lines to.
        let routing = routing_for(
            &foundation.inputs.site_repository,
            sign_in.authentication_disabled(),
            serving_targets,
            Arc::clone(&foundation.clock),
            &timing,
            process.telemetry_sink.clone(),
        )?;
        let manager_host = bound_node_host(&foundation.bound_node)?;
        let publication_host = publication_host_for(
            &foundation.bound_node,
            &manager_host,
            &dotcore_domain::SystemHostResolver,
        )
        .await?;
        let app_login_default = ApplicationLoginDefault::for_site(
            process.dotcore_sources.development.is_some(),
            sign_in.authentication_disabled(),
        );
        let owners = owners_for(
            &foundation,
            &routing,
            serving_targets_publisher,
            &worker_channels,
            ApplicationConfigurationSources::new(manager_host, inference_port),
            app_login_default,
            &timing,
        )?;
        let node_views = node_views_for(&foundation, &owners, &routing);
        let write_custody = process.manager_write_custody.clone();
        let manager_node = manager_node_for(
            configuration,
            &foundation,
            node_start,
            &node_views,
            publication_host,
            process,
            settings,
        )
        .await?;
        let forgetting = worker_channels.clone();
        foundation
            .inputs
            .site_repository
            .register_change_observer(Arc::new(move |site| forgetting.forget_undeclared(site)));
        // The one construction cycle: the owners read node logs through the manager's own node,
        // which is composed after them.
        owners.node_logs.bind_local_node(
            foundation.bound_node.node_id.to_string(),
            manager_node.log_reader(),
        );
        let manager = manager_services_for(
            &foundation,
            &owners,
            routing,
            node_views,
            &manager_node,
            worker_channels,
            sign_in,
            write_custody,
            &timing,
        )?;
        let (node_starters, node_lifecycle) = manager_node.into_starters(None);
        let observers = capture_observers(
            &owners.model_controller,
            &manager.route_service,
            node_starters,
        );
        span.record(
            "execution_target_count",
            foundation.inputs.site.execution_targets.len(),
        );
        Ok(BackendServices {
            #[cfg(test)]
            model_pointers,
            #[cfg(test)]
            application_controller: owners.application_controller,
            model_service: owners.model_service,
            application_service: owners.application_service,
            manager,
            observers,
            node_lifecycle: foundation.node_control,
            node: node_lifecycle,
        })
    }
    .instrument(span.clone())
    .await;
    record_composition_result(&span, &result);
    result
}

/// The site manager's process-wide parts that its owners, its own node and its services share.
struct ManagerFoundation {
    inputs: CompleteCompositionInputs,
    bound_node: BoundSiteNode,
    node_control: ManagerNodeControlCoordinator,
    node_registry: NodeRegistry,

    /// Site-wide metric history, kept for this process's lifetime.
    metric_store: Arc<InMemoryMetricStore>,

    /// Recent requests of each route and deployment, kept for this process's lifetime.
    recent_requests: Arc<RecentRequestHistory>,

    /// Receiver of every node's metric bucket stream.
    metric_buckets: Arc<MetricBucketIngest>,

    /// Reaches upstream endpoints for the model owner's verification and the router's dispatch.
    upstream_reach: UpstreamReach,

    /// The site's tailcat server, which share strings carry the address of.
    tailcat_server: crate::site_sharing::TailcatServer,
    clock: Arc<dyn Clock>,
}

/// What the manager's own node is composed from: its incarnation and its observation reporter,
/// already reporting under that incarnation.
struct ManagerNodeStart {
    incarnation: NodeIncarnation,
    observation: node::NodeObservation,

    /// Machine the node declares instead of its real hardware, if any.
    declared_machine: Option<dotcore_runtime_backends::simulated::DeclaredMachine>,
}

/// The site manager's owners, each built over the dependencies composed before it.
struct ManagerOwners {
    /// Node deployment logs both owners read, bound to the manager's own node once it is composed.
    node_logs: crate::deployment_logs::NodeDeploymentLogs,

    /// The one join of every lane's workloads: the model owner's estimates, the scheduler's
    /// capacity read and node memory all read it.
    site_workloads: Arc<dyn crate::capacity::workloads::SiteWorkloadSource>,
    application_controller: ApplicationController,
    application_service: ApplicationService,
    model_controller: InferenceController,
    model_service: SelectedModelService,
}

/// The manager's projection of owner intent onto nodes: serving targets of node-hosted
/// deployments and the control streams carrying desired views.
struct ManagerNodeViews {
    node_targets: crate::model::owner::NodeTargetProjectorTask,
    control_streams: ManagerNodeControlStreams,
}

/// Loads the site inputs and composes the parts every later step shares, then starts the
/// manager node's observation, so admission reads its target capabilities from the first request
/// served.
async fn manager_foundation_for<C>(
    configuration: &SitePaths,
    current: Option<FileCurrentState>,
    catalog_revision: Option<String>,
    collector: C,
    settings: &BackendSettings,
    timing: Timing,
) -> CompositionResult<(ManagerFoundation, ManagerNodeStart)>
where
    C: HardwareSnapshotSource + Send + Sync + 'static,
{
    let inputs = complete_inputs(configuration, current, catalog_revision)?;
    let bound_node = node_binding::node_configuration_for(&configuration.root, &inputs.site)?;
    let trust_root = configuration
        .root
        .join(dotcore_site::manager_trust::SITE_TRUST_DIRECTORY);
    let manager_session = ManagerSession::generate().map_err(|error| {
        CompositionError::composition_with_source(
            "generate manager process lifecycle session",
            error,
        )
    })?;
    let node_control =
        ManagerNodeControlCoordinator::new(manager_session, timing.node_control, settings.clock());
    let clock = settings.clock();
    let metric_store = Arc::new(
        InMemoryMetricStore::start(
            InMemoryStoreConfig::default(),
            metric_catalog(dotcore_site::validation::hardware_refresh_interval(
                &inputs.site,
            )),
            timing.metrics,
            timing.watch,
            Arc::clone(&clock),
        )
        .map_err(|error| {
            CompositionError::composition_with_source("start the metric store", error)
        })?,
    );
    let start_recent_requests = || {
        Arc::new(RecentRequestHistory::start(
            RecentRequestHistoryConfig::default(),
            timing.metrics,
            timing.watch,
            Arc::clone(&clock),
        ))
    };
    #[cfg(not(feature = "test-support"))]
    let recent_requests = start_recent_requests();
    #[cfg(feature = "test-support")]
    let recent_requests = settings
        .overrides
        .recent_request_history
        .clone()
        .unwrap_or_else(start_recent_requests);
    let metric_buckets = Arc::new(MetricBucketIngest::new(
        metric_store.ingestor(),
        timing.metrics,
        Arc::clone(&clock),
    ));
    #[cfg(feature = "test-support")]
    if let Some(slot) = &settings.overrides.metric_recorder {
        slot.fill(metric_store.recorder());
    }
    let node_registry = NodeRegistry::with_coordinator(
        Arc::new(inputs.site_repository.clone()),
        node_control.clone(),
    );
    // One incarnation names the manager node's observations, views, and status.
    let incarnation = NodeIncarnation::generate().map_err(|error| {
        CompositionError::composition_with_source(
            "generate the manager node's process incarnation",
            error,
        )
    })?;
    let declared_machine = bound_node.declared_machine.clone().map(|machine| {
        dotcore_runtime_backends::simulated::DeclaredMachine::new(machine, Arc::clone(&clock))
    });
    // The manager's own node reports like any node, in process, before any owner composes.
    let observation = node::compose_manager_node_observation(
        &inputs.site,
        &bound_node.node_id,
        incarnation.clone(),
        node_registry.clone(),
        node::hardware_collector(declared_machine.as_ref(), || Box::new(collector)),
        configuration,
        settings,
    )
    .await?;
    Ok((
        ManagerFoundation {
            inputs,
            bound_node,
            node_control,
            node_registry,
            metric_store,
            recent_requests,
            metric_buckets,
            upstream_reach: UpstreamReach::new(settings.tunnel_reach(
                crate::site_sharing::TailcatClients::new(
                    trust_root.clone(),
                    settings.relays(),
                    timing.sharing,
                    Arc::clone(&clock),
                ),
            )),
            tailcat_server: crate::site_sharing::TailcatServer::new(
                trust_root,
                settings.relays(),
                timing.sharing,
                Arc::clone(&clock),
            ),
            clock,
        },
        ManagerNodeStart {
            incarnation,
            observation,
            declared_machine,
        },
    ))
}

/// Composes node logs, the application owner, the model projection, the site workloads over both
/// lanes, and the model owner, in that order: each takes what the previous ones built.
fn owners_for(
    foundation: &ManagerFoundation,
    routing: &ManagerRoutingComposition,
    serving_targets: ServingTargetsPublisher,
    worker_channels: &WorkerChannels,
    configuration_sources: ApplicationConfigurationSources,
    app_login_default: ApplicationLoginDefault,
    timing: &Timing,
) -> CompositionResult<ManagerOwners> {
    let inputs = &foundation.inputs;
    let log_admission = crate::management_logs::ManagementLogAdmission::new();
    let target_capabilities: Arc<dyn TargetCapabilitySource> = Arc::new(
        controllers::RegistryTargetCapabilitySource::new(foundation.node_registry.clone()),
    );
    let node_logs = crate::deployment_logs::NodeDeploymentLogs::new(
        worker_channels.clone(),
        inputs.site_repository.clone(),
        foundation.node_control.clone(),
    );
    let (application_controller, application_service) = application_owner_for(
        inputs,
        ApplicationControllerConfiguration {
            login_default: app_login_default,
            configuration_sources,
            inference_route_resolver: inference_route_resolver(routing.route_manager.clone()),
            target_capabilities: Arc::clone(&target_capabilities),
            secret_generator: Arc::new(crate::RandomSecretGenerator),
            node_status: foundation.node_control.clone(),
            node_logs: node_logs.clone(),
        },
        log_admission.clone(),
    )?;
    let model_projection =
        model_projection_for(inputs, foundation.node_control.clone(), routing.open_site);
    let site_workloads: Arc<dyn crate::capacity::workloads::SiteWorkloadSource> = Arc::new(
        controllers::ControllerWorkloads::new(model_projection.clone(), {
            let applications = application_controller.clone();
            move || applications.public_projection()
        }),
    );
    let (model_controller, model_service) = model_owner_for(
        model_projection,
        ModelOwnerDependencies {
            target_capabilities,
            planner: crate::model::planner::ModelPlanner::new(Arc::clone(&inputs.catalog)),
            secrets: Arc::new(crate::RandomSecretGenerator),
            node_logs: node_logs.clone(),
            serving_targets,
            upstream_reach: foundation.upstream_reach.clone(),
            site_workloads: Arc::clone(&site_workloads),
            timing: timing.model,
            clock: Arc::clone(&foundation.clock),
        },
        log_admission,
    )?;
    Ok(ManagerOwners {
        node_logs,
        site_workloads,
        application_controller,
        application_service,
        model_controller,
        model_service,
    })
}

/// Starts projecting node-hosted model deployments into serving targets and opens the control
/// streams that publish each node's desired view from both owners.
fn node_views_for(
    foundation: &ManagerFoundation,
    owners: &ManagerOwners,
    routing: &ManagerRoutingComposition,
) -> ManagerNodeViews {
    let inputs = &foundation.inputs;
    let node_targets = owners.model_controller.start_node_targets(
        inputs.site_repository.clone(),
        foundation.node_control.clone(),
        foundation.bound_node.node_id.to_string(),
    );
    let desired_view_publisher = ManagerNodeViewPublisher::new(
        inputs.site_repository.clone(),
        foundation.node_control.clone(),
        Arc::new(
            owners
                .model_controller
                .status_acceptance(inputs.site_repository.clone(), inputs.current.clone()),
        ),
        Arc::new(crate::application::ApplicationNodeViewSection::new(
            inference_route_resolver(routing.route_manager.clone()),
            inputs.site_repository.clone(),
            inputs.current.clone(),
        )),
    );
    let control_streams = ManagerNodeControlStreams::new(
        foundation.node_registry.clone(),
        desired_view_publisher,
        NodeControlStreamConfiguration::default(),
    );
    ManagerNodeViews {
        node_targets,
        control_streams,
    }
}

/// Composes the manager's own SiteNode, which realizes its execution targets like any node and
/// reaches the manager through in-process transports.
async fn manager_node_for(
    configuration: &SitePaths,
    foundation: &ManagerFoundation,
    start: ManagerNodeStart,
    node_views: &ManagerNodeViews,
    publication_host: Ipv4Addr,
    process: ManagerProcessInputs,
    settings: BackendSettings,
) -> CompositionResult<node::NodeServices> {
    let inputs = &foundation.inputs;
    let node_id = foundation.bound_node.node_id.to_string();
    node::compose_node(
        node::NodeInputs {
            site_id: inputs.site.site_id.clone(),
            node_id: node_id.clone(),
            installed_targets: manager_node_targets(&inputs.site, &foundation.bound_node),
            incarnation: start.incarnation,
            observation: start.observation,
            paths: configuration.clone(),
            node_store: inputs.node_store.clone(),
            publication_host: Some(publication_host),
            telemetry_sink: process.telemetry_sink,
            dotcore_sources: process.dotcore_sources,
            declared_machine: start.declared_machine,
            timing: process.timing,
            settings,
        },
        node::NodeTransports {
            downloads: dotcore_site::node::download::ModelDownloadTransport::local(
                node_id.clone(),
                &node_views.control_streams,
            ),
            control: Arc::new(InProcessNodeControlTransport::new(
                inputs.site.site_id.clone(),
                node_id,
                node_views.control_streams.clone(),
            )),
            metrics: Arc::new(InProcessBucketTransport::new(Arc::clone(
                &foundation.metric_buckets,
            ))),
        },
    )
    .await
}

/// Loads the site's sign-in state off the async executor. The saved policy determines whether
/// the site needs an administrator before it can start.
async fn sign_in_for(
    configuration: &SitePaths,
    foundation: &ManagerFoundation,
    timing: &Timing,
    custody: Option<Arc<dyn Send + Sync>>,
) -> CompositionResult<crate::access::SignInManager> {
    let site_root = configuration.root.clone();
    let clock = Arc::clone(&foundation.clock);
    let sign_in_timing = timing.sign_in;
    let sign_in = tokio::task::spawn_blocking(move || {
        crate::access::SignInManager::open_with_custody(&site_root, clock, sign_in_timing, custody)
    })
    .await
    .map_err(|error| CompositionError::composition_with_source("Sign-in composition", error))?
    .map_err(|error| CompositionError::composition_with_source("Sign-in composition", error))?;
    if sign_in.authentication_disabled() {
        warn!(
            event_kind = "authentication_disabled",
            "site authentication is disabled; management calls do not require a credential"
        );
    }
    Ok(sign_in)
}

/// Composes the manager's public services over its owners and its own node: diagnostics, the
/// inference router, the model scheduler, model shares and their entry point, sign-in, node memory
/// and the resource watch.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a composed part the services are built over, in build order"
)]
fn manager_services_for(
    foundation: &ManagerFoundation,
    owners: &ManagerOwners,
    routing: ManagerRoutingComposition,
    node_views: ManagerNodeViews,
    manager_node: &node::NodeServices,
    worker_channels: WorkerChannels,
    sign_in: crate::access::SignInManager,
    write_custody: Option<Arc<dyn Send + Sync>>,
    timing: &Timing,
) -> CompositionResult<ManagerBackendServices> {
    let inputs = &foundation.inputs;
    let site_service = Arc::new(SiteService::new(
        Arc::new(inputs.site_repository.clone()),
        Arc::new(inputs.site_repository.clone()),
        foundation.bound_node.node_id.clone(),
        foundation.node_registry.clone(),
    ));
    let scheduler_capacity = Arc::new(crate::scheduler::SchedulerCapacityRead::new(
        Arc::new(foundation.node_registry.clone()),
        Arc::clone(&owners.site_workloads),
    ));
    let node_memory = Arc::new(crate::capacity::NodeMemoryRead::new(
        Arc::new(foundation.node_registry.clone()),
        Arc::clone(&owners.site_workloads),
    ));
    let diagnostic_service = crate::diagnostic::SiteDiagnosticService::new(
        crate::diagnostic::NodeDiagnostics::new(
            worker_channels.clone(),
            inputs.site_repository.clone(),
            foundation.node_control.clone(),
        )
        .with_local_node(
            foundation.bound_node.node_id.to_string(),
            manager_node.diagnostic_reader(),
        ),
    );
    let inference_router = InferenceRouter::new(RouterDependencies {
        serving_targets: routing.serving_targets.clone(),
        routes: routing.route_manager.clone(),
        activity: routing.activity.clone(),
        wakes: routing.wake_signals,
        peers: crate::router::adapters::peer::PeerInferenceClient::new(
            worker_channels,
            manager_node.exact_target_admission(),
        ),
        upstream_reach: foundation.upstream_reach.clone(),
        recorder: foundation.metric_store.recorder(),
        requests: foundation.recent_requests.recorder(),
        clock: Arc::clone(&foundation.clock),
        request_records: routing.request_records,
    })
    .with_friend_refresh(Arc::new(owners.model_controller.clone()));
    let model_controller = &owners.model_controller;
    let scheduler = ModelScheduler::new(
        inputs.site_repository.clone(),
        &routing.serving_targets,
        routing.activity,
        routing.wakes,
        Arc::new(ControllerLifecycle::new(
            Arc::new(model_controller.clone()),
            model_controller.deployment_projection(),
        )),
        scheduler_capacity,
        Arc::clone(&foundation.clock),
        timing.scheduling,
    )
    .map_err(|error| {
        CompositionError::composition_with_source("Model scheduler composition", error)
    })?;
    let access = crate::access::ShareManager::new(
        inputs.site_repository.clone(),
        Arc::new(foundation.tailcat_server.clone()),
        Arc::clone(&foundation.clock),
        timing.sharing,
    )
    .map_err(|error| {
        CompositionError::composition_with_source("Access manager composition", error)
    })?;
    let share_listener =
        crate::server::ShareListener::new(inference_router.clone(), access.clone(), timing.sharing);
    let sharing = foundation
        .tailcat_server
        .start(access.sharing(), move |connections, stop| {
            let listener = share_listener.clone();
            async move { listener.serve(connections, stop).await }
        });
    let resource_watch = crate::resource_watch::ResourceWatchHub::new(
        foundation
            .node_control
            .manager_session()
            .as_str()
            .to_owned(),
        crate::resource_watch::owner_reads(
            Arc::clone(&site_service),
            Arc::new(model_controller.clone()),
            Arc::new(owners.application_controller.clone()),
            routing.route_manager.clone(),
            scheduler.clone(),
            access.clone(),
            Arc::clone(&node_memory),
        ),
        Arc::clone(&foundation.clock),
        crate::resource_watch::ResourceWatchConfig::new(timing.watch),
    );
    Ok(ManagerBackendServices {
        catalog_service: CatalogService::new(Arc::clone(&inputs.catalog)),
        route_service: routing.route_service,
        scheduling_rule_service: SchedulingRuleService::new(scheduler.clone()),
        api_key_service: crate::access::ApiKeyService::new(
            inputs.site_repository.clone(),
            Arc::clone(&foundation.clock),
            sign_in.clone(),
            write_custody,
        ),
        model_share_service: crate::access::ModelShareService::new(access),
        session_service: crate::access::SessionService::new(sign_in.clone()),
        sign_in,
        scheduler_task: scheduler.start(),
        inference_router,
        sharing,
        site_service,
        diagnostic_service,
        metrics_service: crate::metrics::MetricsService::new(
            foundation.metric_store.clone(),
            crate::metrics::RecentRequests::new(
                Arc::clone(&foundation.recent_requests),
                inputs.site_repository.clone(),
            ),
        ),
        capacity_service: crate::capacity::CapacityService::new(node_memory),
        resource_watch,
        metric_buckets: Arc::clone(&foundation.metric_buckets),
        node_control_streams: node_views.control_streams,
        node_targets: node_views.node_targets,
        site_repository: inputs.site_repository.clone(),
    })
}

struct CompleteCompositionInputs {
    catalog: SharedCatalog,
    site_repository: SiteRepository,
    site: dotcore_proto::dotcore::site::v1::Site,
    current: FileCurrentState,

    /// Directory of the manager node's node store.
    node_store: std::path::PathBuf,
}

struct ManagerRoutingComposition {
    open_site: bool,
    /// Serving targets the model owner publishes, which routing and the scheduler read.
    serving_targets: ServingTargetsSource,
    route_manager: RouteManager,
    route_service: SelectedRouteService,

    /// Request activity the router records and the model scheduler reads.
    activity: ActivityTracker,

    /// The router's end of the wake channel.
    wake_signals: WakeSignals,

    /// The model scheduler's end of the wake channel whose other end the router signals.
    wakes: WakeInbox,

    /// Request batches the router writes; none when telemetry records aren't kept.
    request_records: Option<crate::telemetry::RequestRecords>,
}

fn complete_inputs(
    configuration: &SitePaths,
    current: Option<FileCurrentState>,
    catalog_revision: Option<String>,
) -> CompositionResult<CompleteCompositionInputs> {
    debug!(event_kind = "backend_inputs_loading", site_root = %configuration.root.display(), "loading backend catalog and site inputs");
    node_binding::require_full_site_manager(&configuration.root)?;
    let catalog = Arc::new(load_backend_catalog(configuration, catalog_revision)?);
    let current = match current {
        Some(current) => current,
        None => open_owner_state(configuration)?,
    };
    let node_store = prepare_site_node_store(&configuration.root)
        .map_err(|error| CompositionError::Composition(anyhow::Error::new(error)))?;
    let site_repository = load_backend_site(configuration)?;
    let site = site_repository.snapshot()?;
    info!(event_kind = "backend_inputs_loaded", site_id = %site.site_id, "backend catalog and site inputs loaded");
    Ok(CompleteCompositionInputs {
        catalog,
        site_repository,
        site,
        current,
        node_store,
    })
}

/// Declarations of every metric the site manager's store accepts, beyond those the store records
/// about itself. Metrics recorded once per hardware collection follow the site's
/// `refresh_interval`, the same one every node collects at.
fn metric_catalog(refresh_interval: Duration) -> Vec<MetricDescriptor> {
    let mut descriptors = hardware_metric_descriptors();
    descriptors.extend(forwarder_metric_descriptors());
    descriptors.extend(crate::router::metrics::router_metric_descriptors());
    descriptors
        .extend(crate::model::realizer::metrics::deployment_metric_descriptors(refresh_interval));
    descriptors.extend(crate::application::application_metric_descriptors(
        refresh_interval,
    ));
    descriptors
}

/// Composes the inference controller that owns model declarations, over the site's owner current
/// state, and the model service over it; both plan with the dependencies' planner.
fn model_owner_for(
    projection: DeploymentProjection,
    dependencies: ModelOwnerDependencies,
    log_admission: crate::management_logs::ManagementLogAdmission,
) -> CompositionResult<(InferenceController, SelectedModelService)> {
    let planner = dependencies.planner.clone();
    let controller = InferenceController::new(projection, dependencies)?;
    let service = ModelDeploymentService::new(
        Arc::new(controller.clone()),
        Arc::new(controller.clone()),
        planner,
        Arc::new(controller.clone()),
        log_admission,
    );
    Ok((controller, service))
}

/// The projection of model deployments over the site's declarations and owner current state,
/// reading node status from `node_status`.
fn model_projection_for(
    inputs: &CompleteCompositionInputs,
    node_status: ManagerNodeControlCoordinator,
    open_site: bool,
) -> DeploymentProjection {
    DeploymentProjection::new(
        Arc::new(
            crate::model::repository::SiteModelDeclarationRepository::new(
                inputs.site_repository.clone(),
                inputs.current.clone(),
            )
            .with_site_access(open_site),
        ),
        Arc::new(inputs.current.clone()),
        node_status,
    )
}

/// The execution targets of the manager's own SiteNode, which it realizes like any node.
fn manager_node_targets(
    site: &dotcore_proto::dotcore::site::v1::Site,
    bound_node: &BoundSiteNode,
) -> Vec<dotcore_proto::dotcore::site::v1::ExecutionTarget> {
    site.execution_targets
        .iter()
        .filter(|target| target.site_node_id == bound_node.node_id.as_str())
        .cloned()
        .collect()
}

/// Composes the route manager, the request activity, the wake channel and the request batches
/// the inference router is later built over, around the serving targets the model owner
/// publishes. Request batches go to `request_sink` when telemetry records are kept.
fn routing_for(
    site_repository: &SiteRepository,
    open_site: bool,
    serving_targets: ServingTargetsSource,
    clock: Arc<dyn Clock>,
    timing: &Timing,
    request_sink: Option<Arc<dyn crate::telemetry::TelemetrySink>>,
) -> CompositionResult<ManagerRoutingComposition> {
    let (wake_signals, wakes) = wake_channel(Arc::clone(&clock), timing.scheduling);
    let route_manager = RouteManager::new(
        RouteDeclarationRepository::new(site_repository.clone()).with_site_access(open_site),
        RouteAvailabilityTargetsSource::new(serving_targets.clone())
            .with_sleeping_members(wake_signals.wakeable()),
    )
    .map_err(|error| {
        CompositionError::composition_with_source("Route-manager composition", error)
    })?;
    let target_change_manager = route_manager.clone();
    serving_targets.register_change_observer(Arc::new(move || {
        target_change_manager.observe_serving_target_change();
    }));
    let request_records = request_sink.map(|sink| {
        crate::telemetry::RequestRecords::start(sink, Arc::clone(&clock), timing.telemetry)
    });
    let activity = ActivityTracker::new(clock);
    activity.follow_serving_targets(&serving_targets);
    let route_service = RouteService::new(route_manager.clone());
    Ok(ManagerRoutingComposition {
        open_site,
        serving_targets,
        route_manager,
        route_service,
        activity,
        wake_signals,
        wakes,
        request_records,
    })
}

/// Composes the apps-controller owner of application declarations, over the site's owner current
/// state, and the application service over its lifecycle and log boundaries. Composition keeps
/// the controller handle for the site workloads and the resource watch.
fn application_owner_for(
    inputs: &CompleteCompositionInputs,
    configuration: ApplicationControllerConfiguration,
    log_admission: crate::management_logs::ManagementLogAdmission,
) -> CompositionResult<(ApplicationController, ApplicationService)> {
    let controller = ApplicationController::new(
        Arc::clone(&inputs.catalog),
        inputs.site_repository.clone(),
        inputs.current.clone(),
        configuration,
    )
    .map_err(|error| CompositionError::composition_with_source("Application composition", error))?;
    let service = ApplicationService::new(
        Arc::new(controller.clone()),
        Arc::new(controller.clone()),
        Arc::new(controller.clone()),
        log_admission,
    );
    Ok((controller, service))
}

fn capture_observers(
    model_controller: &InferenceController,
    route_service: &SelectedRouteService,
    node: node::NodeStarters,
) -> ObserverStarters {
    let model_observer = model_controller.clone();
    let route_observer = route_service.clone();
    let node_model = node.model;
    ObserverStarters {
        reporter: node.reporter,
        node_control: node.control,
        model: Box::new(move || {
            model_observer.start_observer();
            node_model();
        }),
        application: node.application,
        route: Some(Box::new(move || route_observer.start_observer())),
    }
}

/// Loads the immutable catalog sources for the catalog service.
pub fn catalog_service_for(configuration: &SitePaths) -> CompositionResult<SelectedCatalogService> {
    Ok(CatalogService::new(Arc::new(load_backend_catalog(
        configuration,
        None,
    )?)))
}

/// Loads the complete desired site and its catalog without opening current state.
pub fn desired_site_for(configuration: &SitePaths) -> CompositionResult<SiteRepository> {
    let catalog = Arc::new(load_backend_catalog(configuration, None)?);
    desired_site_from_catalog(configuration, catalog)
}

/// Error raised while composing backend capabilities.
#[derive(Debug, thiserror::Error)]
pub enum CompositionError {
    #[error("Backend composition failed")]
    Composition(#[source] anyhow::Error),

    /// The SiteNode bound at a full site root is a worker, which starts only from its joined
    /// node folder.
    #[error(
        "Backend composition failed: node {node_id} is not the site manager and cannot start from \
         a full site; start it from its node folder after joining it to the site"
    )]
    NotSiteManager { node_id: String },

    /// The node host name does not resolve on this machine, usually because the network
    /// that provides it is not up, so the server can neither publish applications on it nor
    /// bind the private listener derived from it.
    #[error(
        "cannot resolve the node host {host}; start the network that provides it and start the \
         server again, or reset the site with another node host"
    )]
    UnresolvableNodeHost {
        host: dotcore_domain::SiteNodeHost,
        #[source]
        source: dotcore_domain::HostResolutionError,
    },

    #[error("Backend composition Server failure")]
    Server(#[from] crate::server::ServerError),

    /// The site manager removed this node from its site. Its workloads keep running until its
    /// node folder is cleaned up, and it can join the site again only as a new node.
    #[error(
        "this node is no longer a member of its site; clean up its node folder, then join the \
         site again as a new node"
    )]
    RemovedFromSite,

    #[error("Backend composition catalog failure")]
    Catalog(#[from] dotcore_catalog::CatalogError),

    #[error("Backend composition desired site failure")]
    SiteRepository(#[from] SiteRepositoryError),

    #[error("Backend composition site input lock failure")]
    SiteInputLock(#[from] SiteInputLockError),

    #[error("Backend composition node configuration failure: node.yaml")]
    NodeConfiguration(#[from] dotcore_proto::yaml::RestrictedYamlError),

    #[error("Backend composition logging failure")]
    Logging(#[from] crate::logging::LoggingError),

    #[error("Backend composition runtime target failure")]
    Runtime(#[from] crate::dispatch::model::RuntimeTargetError),

    #[error("Backend composition runtime backend failure")]
    RuntimeBackend(#[from] dotcore_runtime::RuntimeBackendError),

    #[error("Backend composition inference-controller failure")]
    Controller(#[from] crate::model::lifecycle::ModelLifecycleError),

    #[error(transparent)]
    CurrentState(#[from] crate::model::current_state::CurrentStateError),
}

/// Opens the site's owner current state for a full-site start after checking that the site keeps
/// node state in its node store. The check precedes the open, which may update `state.pb`.
pub(super) fn open_owner_state(configuration: &SitePaths) -> CompositionResult<FileCurrentState> {
    prepare_site_node_store(&configuration.root).map_err(|error| {
        error!(event_kind = "backend_preparation_failed", error_kind = "state_layout", error = %error, "backend preparation failed");
        CompositionError::Composition(anyhow::Error::new(error))
    })?;
    FileCurrentState::open_at_startup(configuration.root.join(SITE_FILE), &site_rules())
        .map_err(lifecycle_current_state_error)
}

pub(super) fn lifecycle_current_state_error(
    error: impl Into<crate::model::current_state::CurrentStateError>,
) -> CompositionError {
    match error.into() {
        crate::model::current_state::CurrentStateError::SiteInput(error) => {
            CompositionError::SiteRepository(error)
        }
        error => CompositionError::CurrentState(error),
    }
}
/// Result type owned by backend composition.
pub type CompositionResult<T> = Result<T, CompositionError>;

impl CompositionError {
    fn composition(message: impl Into<String>) -> Self {
        Self::Composition(anyhow!(message.into()))
    }

    pub(super) fn composition_with_source(
        message: &'static str,
        source: impl Into<anyhow::Error>,
    ) -> Self {
        Self::Composition(source.into().context(message))
    }
}

type SharedCatalog = Arc<Catalog>;

fn record_composition_result<T>(span: &Span, result: &CompositionResult<T>) {
    match result {
        Ok(_) => {
            span.record("outcome", "success");
        }
        Err(_) => {
            span.record("outcome", "failed");
            span.record("error_kind", "composition");
            error!(parent: span, error_kind = "composition", "backend composition failed");
        }
    }
}

/// Returns the bound SiteNode's declared host, the name or address other nodes reach it at.
fn bound_node_host(bound_node: &BoundSiteNode) -> CompositionResult<dotcore_domain::SiteNodeHost> {
    dotcore_domain::SiteNodeHost::parse(&bound_node.declaration.host).map_err(|error| {
        CompositionError::composition_with_source("bound node host is not valid", error)
    })
}

/// Resolves the manager's declared host to the IPv4 address its applications publish on. A host
/// name that resolves to a loopback address here is logged as a warning, since other machines
/// cannot reach what is published there.
async fn publication_host_for(
    bound_node: &BoundSiteNode,
    host: &dotcore_domain::SiteNodeHost,
    resolver: &dyn dotcore_domain::HostResolver,
) -> CompositionResult<Ipv4Addr> {
    let (address, loopback_warning) =
        host.resolve_with_loopback_warning(resolver)
            .await
            .map_err(|source| CompositionError::UnresolvableNodeHost {
                host: host.clone(),
                source,
            })?;
    if let Some(warning) = loopback_warning {
        warn!(event_kind = "site_node_host_loopback", node_id = %bound_node.node_id, host = %host, "{warning}");
    }
    Ok(address)
}

fn desired_site_from_catalog(
    configuration: &SitePaths,
    _catalog: SharedCatalog,
) -> Result<SiteRepository, CompositionError> {
    load_backend_site(configuration)
}

#[cfg(test)]
static CATALOG_LOAD_COUNTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
static SITE_LOAD_COUNTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
