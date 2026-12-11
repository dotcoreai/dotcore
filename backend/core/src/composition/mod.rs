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
    SitePaths,
    clock::{Clock, SystemClock},
    hardware_observation::HardwareSnapshotSource,
    timing::{SchedulingTiming, Timing},
};
use dotcore_observability::{
    InMemoryMetricStore, InMemoryStoreConfig, InProcessBucketTransport, MetricBucketIngest,
    MetricDescriptor, forwarder_metric_descriptors,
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
        service::ApplicationService,
    },
    model::{
        owner::{DeploymentProjection, InferenceController, ModelOwnerDependencies},
        service::ModelDeploymentService,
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
use backend::ObserverStarters;
pub use backend::{Backend, BackendTestSupport};
#[cfg(feature = "test-support")]
pub use backend::{MetricRecorderSlot, NodeLiveness};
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

    /// The model scheduler's decision task, stopped with this composition.
    scheduler_task: SchedulerTask,
    inference_router: InferenceRouter,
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
        let test_support = BackendTestSupport::test();
        let collector = system_collector(backend_clock(&test_support));
        let worker_channels = WorkerChannels::trusting_no_worker(test_support.timing.private);
        let services = compose_capabilities_with_current(
            configuration,
            ManagerProcessInputs {
                telemetry_sink: None,
                dotcore_sources,
                timing: checked_timing(&test_support)?,
            },
            0,
            test_support,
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
        let test_support = BackendTestSupport::test();
        let collector = system_collector(backend_clock(&test_support));
        let worker_channels = WorkerChannels::trusting_no_worker(test_support.timing.private);
        let services = compose_capabilities_with_current(
            configuration,
            ManagerProcessInputs {
                telemetry_sink: None,
                dotcore_sources: Default::default(),
                timing: checked_timing(&test_support)?,
            },
            inference_port,
            test_support,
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
    test_support: BackendTestSupport,
    collector: C,
) -> CompositionResult<BackendServices>
where
    C: HardwareSnapshotSource + Send + Sync + 'static,
{
    let worker_channels = WorkerChannels::trusting_no_worker(test_support.timing.private);
    compose_capabilities_with_current(
        configuration,
        ManagerProcessInputs {
            telemetry_sink,
            dotcore_sources: Default::default(),
            timing: checked_timing(&test_support)?,
        },
        inference_port,
        test_support,
        collector,
        None,
        worker_channels,
    )
    .await
}

/// Inputs of the site manager and its own SiteNode taken from the process rather than the site.
struct ManagerProcessInputs {
    telemetry_sink: Option<Arc<dyn crate::telemetry::TelemetrySink>>,

    /// Dotcore sources the manager node builds Nix artifacts from, when it hosts them.
    dotcore_sources: dotcore_domain::nix::DotcoreSources,

    /// Timing policy the manager and its node run, already checked.
    timing: Timing,
}

async fn compose_capabilities_with_current<C>(
    configuration: &SitePaths,
    process: ManagerProcessInputs,
    inference_port: u16,
    test_support: BackendTestSupport,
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
    let result = async {
        let inputs = complete_inputs(configuration, current)?;
        let log_admission = crate::management_logs::ManagementLogAdmission::new();
        let bound_node = node_binding::node_configuration_for(&configuration.root, &inputs.site)?;
        let manager_session = ManagerSession::generate().map_err(|error| {
            CompositionError::composition_with_source(
                "generate manager process lifecycle session",
                error,
            )
        })?;
        let manager_node_control = ManagerNodeControlCoordinator::new(
            manager_session,
            timing.node_control,
            backend_clock(&test_support),
        );
        // Site-wide metric history lives with the site manager for this process's lifetime.
        let clock = backend_clock(&test_support);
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
        let metric_buckets = Arc::new(MetricBucketIngest::new(
            metric_store.ingestor(),
            timing.metrics,
            Arc::clone(&clock),
        ));
        #[cfg(feature = "test-support")]
        if let Some(slot) = &test_support.metric_recorder {
            slot.fill(metric_store.recorder());
        }
        let manager_node_registry = NodeRegistry::with_coordinator(
            Arc::new(inputs.site_repository.clone()),
            manager_node_control.clone(),
        );
        // One incarnation names the manager node's observations, views, and status.
        let node_incarnation = NodeIncarnation::generate().map_err(|error| {
            CompositionError::composition_with_source(
                "generate the manager node's process incarnation",
                error,
            )
        })?;
        let declared_machine = bound_node.declared_machine.clone().map(|machine| {
            dotcore_runtime_backends::simulated::DeclaredMachine::new(machine, Arc::clone(&clock))
        });
        // The manager's own node reports like any node, in process, before any owner composes,
        // so admission reads its target capabilities from the first request served.
        let manager_node_observation = node::compose_manager_node_observation(
            &inputs.site,
            &bound_node.node_id,
            node_incarnation.clone(),
            manager_node_registry.clone(),
            node::hardware_collector(declared_machine.as_ref(), || Box::new(collector)),
            configuration,
            &test_support,
        )
        .await?;
        let target_capabilities: Arc<dyn TargetCapabilitySource> = Arc::new(
            controllers::RegistryTargetCapabilitySource::new(manager_node_registry.clone()),
        );
        // Built before the owners; the local node is bound once it is composed.
        let node_logs = crate::deployment_logs::NodeDeploymentLogs::new(
            worker_channels.clone(),
            inputs.site_repository.clone(),
            manager_node_control.clone(),
        );
        #[cfg(test)]
        let model_pointers = (
            Arc::as_ptr(&inputs.catalog),
            inputs.site_repository.state_pointer(),
        );
        let (serving_targets_publisher, serving_targets) = ServingTargetsPublisher::new();
        let routing = routing_for(
            &inputs.site_repository,
            &serving_targets,
            Arc::clone(&clock),
            timing.scheduling,
        )?;
        let manager_host = bound_node_host(&bound_node)?;
        let publication_host = publication_host_for(
            &bound_node,
            &manager_host,
            &dotcore_domain::SystemHostResolver,
        )
        .await?;
        let (application_controller, application_service) = application_owner_for(
            &inputs,
            ApplicationControllerConfiguration {
                configuration_sources: ApplicationConfigurationSources::new(
                    manager_host,
                    inference_port,
                ),
                inference_route_resolver: inference_route_resolver(routing.route_manager.clone()),
                target_capabilities: Arc::clone(&target_capabilities),
                secret_generator: Arc::new(crate::RandomSecretGenerator),
                node_status: manager_node_control.clone(),
                node_logs: node_logs.clone(),
            },
            log_admission.clone(),
        )?;
        let model_projection = model_projection_for(&inputs, manager_node_control.clone());
        // One join of every lane's workloads: the model owner's estimates, the scheduler's
        // capacity read and node memory all read it.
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
                serving_targets: serving_targets_publisher,
                site_workloads: Arc::clone(&site_workloads),
                timing: timing.model,
                clock: Arc::clone(&clock),
            },
            log_admission,
        )?;
        let site_service = Arc::new(SiteService::new(
            Arc::new(inputs.site_repository.clone()),
            Arc::new(inputs.site_repository.clone()),
            bound_node.node_id.clone(),
            manager_node_registry.clone(),
        ));
        let coordinator = manager_node_control.clone();
        let scheduler_capacity = Arc::new(crate::scheduler::SchedulerCapacityRead::new(
            Arc::new(manager_node_registry.clone()),
            Arc::clone(&site_workloads),
        ));
        let node_memory = Arc::new(crate::capacity::NodeMemoryRead::new(
            Arc::new(manager_node_registry.clone()),
            site_workloads,
        ));
        let node_targets = model_controller.start_node_targets(
            inputs.site_repository.clone(),
            coordinator.clone(),
            bound_node.node_id.to_string(),
        );
        let desired_view_publisher = ManagerNodeViewPublisher::new(
            inputs.site_repository.clone(),
            coordinator.clone(),
            Arc::new(
                model_controller
                    .status_acceptance(inputs.site_repository.clone(), inputs.current.clone()),
            ),
            Arc::new(crate::application::ApplicationNodeViewSection::new(
                inference_route_resolver(routing.route_manager.clone()),
                inputs.site_repository.clone(),
                inputs.current.clone(),
            )),
        );
        let node_control_streams = ManagerNodeControlStreams::new(
            manager_node_registry.clone(),
            desired_view_publisher,
            NodeControlStreamConfiguration::default(),
        );
        let manager_node = node::compose_node(
            node::NodeInputs {
                site_id: inputs.site.site_id.clone(),
                node_id: bound_node.node_id.to_string(),
                installed_targets: manager_node_targets(&inputs.site, &bound_node),
                incarnation: node_incarnation,
                observation: manager_node_observation,
                paths: configuration.clone(),
                node_store: inputs.node_store.clone(),
                publication_host: Some(publication_host),
                telemetry_sink: process.telemetry_sink,
                dotcore_sources: process.dotcore_sources,
                declared_machine,
                timing,
                test_support,
            },
            node::NodeTransports {
                control: Arc::new(InProcessNodeControlTransport::new(
                    inputs.site.site_id.clone(),
                    bound_node.node_id.to_string(),
                    node_control_streams.clone(),
                )),
                metrics: Arc::new(InProcessBucketTransport::new(Arc::clone(&metric_buckets))),
            },
        )
        .await?;
        let forgetting = worker_channels.clone();
        inputs
            .site_repository
            .register_change_observer(Arc::new(move |site| forgetting.forget_undeclared(site)));
        node_logs.bind_local_node(bound_node.node_id.to_string(), manager_node.log_reader());
        let diagnostic_service = crate::diagnostic::SiteDiagnosticService::new(
            crate::diagnostic::NodeDiagnostics::new(
                worker_channels.clone(),
                inputs.site_repository.clone(),
                coordinator,
            )
            .with_local_node(
                bound_node.node_id.to_string(),
                manager_node.diagnostic_reader(),
            ),
        );
        let inference_router = InferenceRouter::new(RouterDependencies {
            serving_targets: serving_targets.clone(),
            routes: routing.route_manager.clone(),
            activity: routing.activity.clone(),
            wakes: routing.wake_signals,
            peers: crate::router::adapters::peer::PeerInferenceClient::new(
                worker_channels,
                manager_node.exact_target_admission(),
            ),
            recorder: metric_store.recorder(),
            clock: Arc::clone(&clock),
        });
        let scheduler = ModelScheduler::new(
            inputs.site_repository.clone(),
            &serving_targets,
            routing.activity,
            routing.wakes,
            Arc::new(ControllerLifecycle::new(
                Arc::new(model_controller.clone()),
                model_controller.deployment_projection(),
            )),
            scheduler_capacity,
            Arc::clone(&clock),
            timing.scheduling,
        )
        .map_err(|error| {
            CompositionError::composition_with_source("Model scheduler composition", error)
        })?;
        let resource_watch = crate::resource_watch::ResourceWatchHub::new(
            manager_node_control.manager_session().as_str().to_owned(),
            crate::resource_watch::owner_reads(
                Arc::clone(&site_service),
                Arc::new(model_controller.clone()),
                Arc::new(application_controller.clone()),
                routing.route_manager.clone(),
                scheduler.clone(),
                Arc::clone(&node_memory),
            ),
            clock,
            crate::resource_watch::ResourceWatchConfig::new(timing.watch),
        );
        let manager = ManagerBackendServices {
            catalog_service: CatalogService::new(Arc::clone(&inputs.catalog)),
            route_service: routing.route_service,
            scheduling_rule_service: SchedulingRuleService::new(scheduler.clone()),
            scheduler_task: scheduler.start(),
            inference_router,
            site_service,
            diagnostic_service,
            metrics_service: crate::metrics::MetricsService::new(metric_store),
            capacity_service: crate::capacity::CapacityService::new(node_memory),
            resource_watch,
            metric_buckets,
            node_control_streams,
            node_targets,
            site_repository: inputs.site_repository.clone(),
        };
        let (node_starters, node_lifecycle) = manager_node.into_starters(None);
        let observers = capture_observers(&model_controller, &manager.route_service, node_starters);
        let execution_target_count = inputs.site.execution_targets.len();
        let services = BackendServices {
            #[cfg(test)]
            model_pointers,
            #[cfg(test)]
            application_controller,
            model_service,
            application_service,
            manager,
            observers,
            node_lifecycle: manager_node_control,
            node: node_lifecycle,
        };
        span.record("execution_target_count", execution_target_count);
        Ok(services)
    }
    .instrument(span.clone())
    .await;
    record_composition_result(&span, &result);
    result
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
    route_manager: RouteManager,
    route_service: SelectedRouteService,

    /// Request activity the router records and the model scheduler reads.
    activity: ActivityTracker,

    /// The router's end of the wake channel.
    wake_signals: WakeSignals,

    /// The model scheduler's end of the wake channel whose other end the router signals.
    wakes: WakeInbox,
}

fn complete_inputs(
    configuration: &SitePaths,
    current: Option<FileCurrentState>,
) -> CompositionResult<CompleteCompositionInputs> {
    debug!(event_kind = "backend_inputs_loading", site_root = %configuration.root.display(), "loading backend catalog and site inputs");
    node_binding::require_full_site_manager(&configuration.root)?;
    let catalog = Arc::new(load_backend_catalog(configuration)?);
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

/// The backend's timing policy, once its relations hold, including those with the inference
/// listener's own bounds, so a policy that would let a live node lapse or held requests crowd out
/// ready models fails composition instead of misbehaving at run time.
fn checked_timing(test_support: &BackendTestSupport) -> CompositionResult<Timing> {
    test_support.timing.check().map_err(|error| {
        CompositionError::composition_with_source("check the backend timing policy", error)
    })?;
    crate::server::check_hold_bounds(&test_support.timing.scheduling).map_err(|error| {
        CompositionError::composition_with_source("check the backend timing policy", error)
    })?;
    Ok(test_support.timing)
}

/// Chooses the clock of one composed backend: the test's manual clock when it supplies one,
/// otherwise system time.
fn backend_clock(test_support: &BackendTestSupport) -> Arc<dyn Clock> {
    #[cfg(feature = "test-support")]
    if let Some(clock) = &test_support.clock {
        return Arc::clone(clock);
    }
    #[cfg(not(feature = "test-support"))]
    let _ = test_support;
    Arc::new(SystemClock)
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
) -> DeploymentProjection {
    DeploymentProjection::new(
        Arc::new(
            crate::model::repository::SiteModelDeclarationRepository::new(
                inputs.site_repository.clone(),
                inputs.current.clone(),
            ),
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

/// Composes the route manager, the request activity and the wake channel the inference router
/// is later built over, around the serving targets the model owner publishes.
fn routing_for(
    site_repository: &SiteRepository,
    serving_targets: &ServingTargetsSource,
    clock: Arc<dyn Clock>,
    timing: SchedulingTiming,
) -> CompositionResult<ManagerRoutingComposition> {
    let (wake_signals, wakes) = wake_channel(Arc::clone(&clock), timing);
    let route_manager = RouteManager::new(
        RouteDeclarationRepository::new(site_repository.clone()),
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
    let activity = ActivityTracker::new(clock);
    activity.follow_serving_targets(serving_targets);
    let route_service = RouteService::new(route_manager.clone());
    Ok(ManagerRoutingComposition {
        route_manager,
        route_service,
        activity,
        wake_signals,
        wakes,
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
    )?)))
}

/// Loads the complete desired site and its catalog without opening current state.
pub fn desired_site_for(configuration: &SitePaths) -> CompositionResult<SiteRepository> {
    let catalog = Arc::new(load_backend_catalog(configuration)?);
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
