//! Composes the node-local realization of one SiteNode: its accepted node view, leased runtime
//! action fencing, model and application realizers, launch-identity pins, cleanup evidence,
//! deployment logs, serving admission, the observation reporter, and the metric forwarder.
//!
//! The node reads owner intent and reports status, cleanup evidence, and observations only
//! through its control-stream and metric transports, so the same composition serves any
//! node whatever carries its control-plane traffic. It receives no site, owner repository, or
//! owner current state, and keeps its own realization state in its node store.

use std::{
    future::Future,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

use dotcore_domain::{
    SitePaths,
    background_loop::log_unexpected_loop_end,
    clock::Clock,
    hardware_observation::HardwareSnapshotSource,
    timing::{ApplicationTiming, Timing},
};
use dotcore_node_hardware::LocalNodeCapability;
use dotcore_observability::{
    ForwarderConfig, MetricBucketTransport, MetricForwarder, MetricForwarderTask,
};
use dotcore_proto::dotcore::{
    node::v1::NodeObservationConfiguration,
    site::v1::{ExecutionTarget, execution_target},
};
use dotcore_runtime::RuntimeCapabilityProbes;
use dotcore_runtime_backends::simulated::DeclaredMachine;
use dotcore_site::{
    node::{
        agent::{
            InProcessObservationSink, NodeObservationCollector, NodeObservationFeed,
            NodeReportIdentity, NodeReporter, NodeReporterTask, ObservationReportSink,
        },
        capabilities::NodeTargetCapabilitySource,
        hardware_inventory::{HardwareInventorySource, NodeObservationInventory},
        observation_configuration::{
            NodeObservationConfigurationDigest, node_observation_configuration,
        },
        registry::NodeRegistry,
        session::{
            NodeControlObservations, NodeControlSession, NodeControlSessionTask,
            NodeControlTransport,
        },
        target_inventory::TargetCapabilitySource,
    },
    store::FileNodeState,
    view::{
        desired::{NodeViewInstaller, NodeViewOwnerRules},
        fencing::{AcceptedNodeViewAuthority, ManagerSession, NodeIncarnation},
    },
};
use tracing::{info, warn};

use super::{BackendSettings, CompositionError, runtime_adapters::RuntimeAdapterRegistry};
use crate::workload_metrics::{WorkloadMetricsSource, WorkloadMetricsWriter};

/// Node-local inputs of one SiteNode composition.
pub(super) struct NodeInputs {
    pub(super) site_id: String,
    pub(super) node_id: String,

    /// Execution targets installed on this node; the node realizes workloads only on these.
    pub(super) installed_targets: Vec<ExecutionTarget>,

    /// Process incarnation that fences this node's view and status; the same incarnation names
    /// its observation reports.
    pub(super) incarnation: NodeIncarnation,

    /// The node's observation reporter, composed with the same incarnation.
    pub(super) observation: NodeObservation,

    /// Cache and workload paths of the node's site or node folder root.
    pub(super) paths: SitePaths,

    /// Directory of the node store holding this node's realization state.
    pub(super) node_store: PathBuf,

    /// Specific IPv4 address on which the node publishes application endpoints; required only
    /// when the node has application targets.
    pub(super) publication_host: Option<Ipv4Addr>,

    pub(super) telemetry_sink: Option<Arc<dyn crate::telemetry::TelemetrySink>>,

    /// Dotcore sources this node builds Nix artifacts from: its development checkout, which also
    /// pins development-source artifacts, and the packaged runtime's own source.
    pub(super) dotcore_sources: dotcore_domain::nix::DotcoreSources,

    /// Machine the node declares, which its observation reports and its simulated model workloads
    /// take memory on; `None` when the node reads its real hardware.
    pub(super) declared_machine: Option<DeclaredMachine>,

    /// Timing policy the node runs, already checked.
    pub(super) timing: Timing,

    /// Options the node runs and, in test builds, the parts a test replaces.
    pub(super) settings: BackendSettings,
}

/// Control-plane transports of one SiteNode composition.
pub(super) struct NodeTransports {
    /// Carries the node's control stream: observations, status and view acknowledgements up,
    /// desired views down.
    pub(super) control: Arc<dyn NodeControlTransport>,
    pub(super) downloads: dotcore_site::node::download::ModelDownloadTransport,

    /// Streams the node's metric buckets to the site manager.
    pub(super) metrics: Arc<dyn MetricBucketTransport>,
}

/// Composed SiteNode, prepared but not yet started.
pub(super) struct NodeServices {
    view: AcceptedNodeViewAuthority,
    serving_targets: crate::serving_state::LocalServingTargetsSource,
    log_owners: crate::deployment_logs::DeploymentLogOwners,
    log_removal_grace: Duration,
    diagnostics: crate::diagnostic::NodeDiagnosticReader,
    observation: NodeObservation,
    workload_metrics: WorkloadMetricsWriter,
    model_start: Box<dyn FnOnce() + Send>,
    application_start: Box<dyn FnOnce() + Send>,
    session: NodeControlSession,
    lifecycle: NodeLifecycle,
}

impl NodeServices {
    /// Returns the peer-facing serving and deployment-log services a node with a private listener
    /// mounts for the manager.
    pub(super) fn private_services(&self) -> crate::server::private::PrivateServiceAssembly {
        super::routes::worker_private_services(
            self.view.clone(),
            self.serving_targets.clone(),
            self.log_reader(),
            self.diagnostics.clone(),
        )
    }

    /// Returns the node's exact-target admission, through which a router in the same process
    /// dispatches the node's targets.
    pub(super) fn exact_target_admission(
        &self,
    ) -> crate::router::peer_service::ExactTargetAdmission {
        crate::router::peer_service::ExactTargetAdmission::new(
            self.view.clone(),
            self.serving_targets.clone(),
        )
    }

    /// Returns the node's deployment-log reader, through which owners in the same process read
    /// the node's deployment logs.
    pub(super) fn log_reader(&self) -> crate::deployment_logs::DeploymentLogReader {
        crate::deployment_logs::DeploymentLogReader::new(
            self.view.clone(),
            self.log_owners.clone(),
            crate::management_logs::ManagementLogAdmission::new(),
            self.log_removal_grace,
        )
    }

    /// Returns the node's retained-diagnostic reader, through which the Site manager in the same
    /// process reads the node's backend logs.
    pub(super) fn diagnostic_reader(&self) -> crate::diagnostic::NodeDiagnosticReader {
        self.diagnostics.clone()
    }

    /// Splits the node into its observer starters and the handles that keep its realization
    /// alive. Every observation report names `private_port` as the node's private listener.
    pub(super) fn into_starters(self, private_port: Option<u16>) -> (NodeStarters, NodeLifecycle) {
        let observation = self.observation;
        let reporter = observation.reporter.with_private_port(private_port);
        let reported_initial = observation.reported_initial;
        let session = self.session;
        let workload_metrics = self.workload_metrics;
        let workload_metrics_task = Arc::clone(&self.lifecycle._workload_metrics.0);
        (
            NodeStarters {
                reporter: Box::new(move || {
                    // Records each collection the reporter publishes, including one already
                    // published by the node's first report.
                    let writer = tokio::spawn(log_unexpected_loop_end(
                        "workload_metrics_writer",
                        workload_metrics.run(),
                    ));
                    *workload_metrics_task
                        .lock()
                        .expect("node workload metrics writer lock") = Some(writer.abort_handle());
                    if reported_initial {
                        reporter.start_after_initial()
                    } else {
                        reporter.start()
                    }
                }),
                model: self.model_start,
                application: self.application_start,
                control: Box::new(move || session.start()),
            },
            self.lifecycle,
        )
    }
}

/// Starters of one node's observer, realizer, and control-stream tasks.
pub(super) struct NodeStarters {
    pub(super) reporter: Box<dyn FnOnce() -> NodeReporterTask + Send>,
    pub(super) model: Box<dyn FnOnce() + Send>,
    pub(super) application: Box<dyn FnOnce() + Send>,
    pub(super) control: Box<dyn FnOnce() -> NodeControlSessionTask + Send>,
}

/// Handles that keep a node's incarnation and realizers alive; dropping them stops the node's
/// realization and releases its node store.
pub(super) struct NodeLifecycle {
    _incarnation: NodeIncarnation,
    _metric_forwarder: MetricForwarderTask,
    _workload_metrics: WorkloadMetricsTask,
    _model: NodeModelLifecycle,
    _application: Option<Arc<crate::application::NodeApplicationRealizer>>,

    /// Model runtime targets of the node, whose action authority tests inspect.
    #[cfg(test)]
    pub(super) model_runtimes: crate::dispatch::model::RuntimeTargetMap,

    /// The node store, which tests inspect for retained cleanup evidence.
    #[cfg(test)]
    pub(super) node_state: FileNodeState,
}

/// Composes one SiteNode's realization from node-local `inputs` and control-plane `transports`.
/// Nothing runs until the returned starters are invoked.
pub(super) async fn compose_node(
    inputs: NodeInputs,
    transports: NodeTransports,
) -> Result<NodeServices, CompositionError> {
    let clock = inputs.settings.clock();
    let timing = inputs.timing;
    let (metric_forwarder, metric_forwarder_task) =
        metric_forwarder_for(&inputs.node_id, transports.metrics, &timing, &clock)?;
    let runtime = node_runtime_for(&inputs, &clock).await?;
    #[cfg(test)]
    let node_state_for_tests = runtime.state.clone();
    let observation = inputs
        .observation
        .with_sampling(metric_forwarder.recorder(dotcore_site::node::metrics::HARDWARE_SOURCE));
    let (nix, nix_root_keeper) = node_nix_for(
        &inputs.node_store,
        inputs.dotcore_sources,
        &runtime.state,
        &timing,
        &clock,
    );
    let fixed_pins = FixedLaunchPins {
        store_paths: inputs.settings.fixed_store_paths(),
    };
    let downloads = transports.downloads.bind(
        runtime.accepted_view.clone(),
        observation.control.clone(),
        timing.private,
    );
    let (model, observation) = node_model_for(
        &inputs.installed_targets,
        observation,
        NodeModelSources {
            downloads,
            #[cfg(feature = "test-support")]
            model_cache: inputs.settings.overrides.model_cache.clone(),
            node_id: inputs.node_id.clone(),
            state: runtime.state.clone(),
            projected_input: runtime.installer.projected_input(),
            runtimes: runtime.runtimes.clone(),
            telemetry_sink: inputs.telemetry_sink,
            engine_integrations: super::controllers::engine_integrations(
                &inputs.settings,
                Arc::clone(&clock),
            ),
            nix: nix.clone(),
            nix_root_keeper,
            preparation_logs: runtime.preparation_logs.clone(),
            artifact_cache_root: inputs.paths.model_artifact_cache_root(),
            fixed_pins: fixed_pins.clone(),
            timing,
            clock: Arc::clone(&clock),
        },
    )
    .await?;
    let (application, observation) = node_application_for(
        &inputs.installed_targets,
        &runtime.registry,
        &runtime.accepted_view,
        ApplicationRealizerSources {
            state: runtime.state.clone(),
            artifact_cache_root: inputs.paths.model_artifact_cache_root(),
            nix,
            fixed_pins,
            preparation_logs: runtime.preparation_logs,
            inventory: observation.inventory(),
            timing: timing.application,
            crash_window: timing.deployment.crash_window,
            clock: Arc::clone(&clock),
        },
        inputs.publication_host,
        observation,
    )
    .await?;
    let workload_metrics = workload_metrics_writer(
        &inputs.node_id,
        &observation,
        &metric_forwarder,
        Arc::clone(&model.status) as _,
        application.as_deref(),
        Arc::clone(&clock),
    );
    let session = NodeControlSession::new(
        inputs.site_id,
        inputs.node_id,
        transports.control,
        runtime.accepted_view.clone(),
        runtime.installer,
        observation.control.clone(),
        observation.inventory(),
        runtime.state,
        model.status,
        application
            .as_ref()
            .map(|application| application.status_owner()),
        timing.node_control,
        clock,
    );
    Ok(NodeServices {
        view: runtime.accepted_view.clone(),
        serving_targets: model.serving_targets,
        log_owners: crate::deployment_logs::DeploymentLogOwners {
            model: model.logs,
            application: application
                .as_ref()
                .map(|application| application.log_owner()),
        },
        log_removal_grace: timing.deployment.log_removal_grace,
        diagnostics: crate::diagnostic::NodeDiagnosticReader::new(
            &inputs.paths.root,
            runtime.accepted_view,
        ),
        observation,
        workload_metrics,
        model_start: model.start,
        application_start: application_start_for(application.clone()),
        session,
        lifecycle: NodeLifecycle {
            _incarnation: inputs.incarnation,
            _metric_forwarder: metric_forwarder_task,
            _workload_metrics: WorkloadMetricsTask::default(),
            _model: model.lifecycle,
            _application: application,
            #[cfg(test)]
            model_runtimes: runtime.runtimes,
            #[cfg(test)]
            node_state: node_state_for_tests,
        },
    })
}

/// The node's runtime footing: the accepted view that fences its runtime actions, the installer
/// of the desired views it receives, its node store, and its runtimes.
struct NodeRuntime {
    accepted_view: AcceptedNodeViewAuthority,
    installer: NodeViewInstaller,
    state: FileNodeState,

    /// Preparation output, realization data the node keeps beside its node state.
    preparation_logs: crate::deployment_logs::PreparationLogs,
    registry: RuntimeAdapterRegistry,
    runtimes: crate::dispatch::model::RuntimeTargetMap,
}

/// What the node's model realizer and the status and log readers serving it are composed from.
struct NodeModelSources {
    #[cfg(feature = "test-support")]
    model_cache: Option<dotcore_artifact::ModelArtifactCache>,
    downloads: dotcore_site::node::download::NodeModelDownloads,
    node_id: String,
    state: FileNodeState,

    /// The model owner's part of the accepted node view.
    projected_input: dotcore_site::view::fencing::AcceptedModelOwnerInput,
    runtimes: crate::dispatch::model::RuntimeTargetMap,
    telemetry_sink: Option<Arc<dyn crate::telemetry::TelemetrySink>>,
    engine_integrations: Arc<crate::model::engine::EngineIntegrationRegistry>,
    nix: dotcore_artifact::NixSources,

    /// Keeps the Nix artifacts the node pins rooted once the realizer starts.
    nix_root_keeper: dotcore_artifact::NixRootKeeper,
    preparation_logs: crate::deployment_logs::PreparationLogs,
    artifact_cache_root: PathBuf,
    fixed_pins: FixedLaunchPins,
    timing: Timing,
    clock: Arc<dyn Clock>,
}

/// The node's model realization: its starter, the status and logs it serves, the serving targets
/// it publishes, and the handles that keep it alive.
struct NodeModel {
    start: Box<dyn FnOnce() + Send>,
    status: Arc<crate::model::realizer::NodeModelStatus>,
    logs: Arc<crate::model::realizer::NodeModelLogs>,
    serving_targets: crate::serving_state::LocalServingTargetsSource,
    lifecycle: NodeModelLifecycle,
}

/// Starts the node's metric forwarder, which opens its stream to the manager once the node's
/// hardware sampler records into it.
fn metric_forwarder_for(
    node_id: &str,
    transport: Arc<dyn MetricBucketTransport>,
    timing: &Timing,
    clock: &Arc<dyn Clock>,
) -> Result<(MetricForwarder, MetricForwarderTask), CompositionError> {
    MetricForwarder::start(
        node_id,
        transport,
        ForwarderConfig::default(),
        timing.metrics,
        Arc::clone(clock),
    )
    .map_err(|error| {
        CompositionError::composition_with_source("start the node metric forwarder", error)
    })
}

/// Composes the node's accepted view and view installer, opens its node store, and builds the
/// runtimes of its installed targets.
async fn node_runtime_for(
    inputs: &NodeInputs,
    clock: &Arc<dyn Clock>,
) -> Result<NodeRuntime, CompositionError> {
    let manager_session = ManagerSession::parse("0".repeat(32)).map_err(|error| {
        CompositionError::composition_with_source("prepare node manager-session discovery", error)
    })?;
    let accepted_view = AcceptedNodeViewAuthority::new(
        inputs.site_id.clone(),
        inputs.node_id.clone(),
        inputs.incarnation.clone(),
        manager_session,
        inputs.timing.node_control.action_lease,
    )
    .map_err(|error| {
        CompositionError::composition_with_source("prepare accepted node view", error)
    })?;
    let installer = NodeViewInstaller::new(
        accepted_view.clone(),
        &inputs.installed_targets,
        node_view_owner_rules(),
    );
    let state = FileNodeState::open(&inputs.node_store, &inputs.site_id, &inputs.node_id)
        .map_err(super::lifecycle_current_state_error)?;
    let preparation_logs =
        crate::deployment_logs::PreparationLogs::new(&inputs.node_store, Arc::clone(clock));
    let registry = runtime_registry_for(inputs, clock)?;
    let runtimes = super::runtime::node_runtime_targets_for(
        &inputs.installed_targets,
        &registry,
        accepted_view.clone(),
    )
    .await?;
    Ok(NodeRuntime {
        accepted_view,
        installer,
        state,
        preparation_logs,
        registry,
        runtimes,
    })
}

/// The node's runtime adapters: native, simulated on its declared machine, and Docker.
fn runtime_registry_for(
    inputs: &NodeInputs,
    clock: &Arc<dyn Clock>,
) -> Result<RuntimeAdapterRegistry, CompositionError> {
    let site_node_id = dotcore_domain::SiteNodeId::parse(&inputs.node_id).map_err(|error| {
        CompositionError::composition_with_source(
            "node composition has invalid node identity",
            error,
        )
    })?;
    let settings = &inputs.settings;
    super::runtime::runtime_adapter_registry_for_site_id(
        &inputs.paths,
        &inputs.site_id,
        &site_node_id,
        settings.native_launcher().as_deref(),
        inputs.timing.native,
        super::runtime::SimulatedRuntimeInputs {
            #[cfg(feature = "test-support")]
            test_support: settings.overrides.simulated_runtime.clone(),
            machine: inputs.declared_machine.clone(),
            representative_startup: settings.options.simulated_startup,
            timing: inputs.timing.simulated,
            clock: Arc::clone(clock),
        },
        settings.docker_factory().unwrap_or_else(|| {
            Arc::new(super::runtime::docker_factory(
                &inputs.paths,
                &inputs.site_id,
                Arc::clone(clock),
                inputs.timing.application.docker_reconnect_interval,
            ))
        }),
    )
}

/// The Nix sources the node pins and builds from, and the keeper of the roots it pins.
fn node_nix_for(
    node_store: &Path,
    dotcore_sources: dotcore_domain::nix::DotcoreSources,
    state: &FileNodeState,
    timing: &Timing,
    clock: &Arc<dyn Clock>,
) -> (
    dotcore_artifact::NixSources,
    dotcore_artifact::NixRootKeeper,
) {
    // One set of sources serves both pinning and building, so a node always builds the store
    // path it evaluated from the same development checkout. Roots sit beside the node store, so
    // resetting the site or leaving it drops them with the folder.
    let nix_roots = node_store
        .parent()
        .unwrap_or(node_store)
        .join(dotcore_artifact::NIX_ROOTS_DIRECTORY);
    let nix = dotcore_artifact::NixSources::new(dotcore_sources).with_roots(nix_roots.clone());
    let keeper = dotcore_artifact::NixRootKeeper::new(
        nix_roots,
        Arc::new(NodeStorePins {
            state: state.clone(),
        }),
        timing.artifact,
        Arc::clone(clock),
    );
    (nix, keeper)
}

/// Composes the node's model realization once its model targets' runtimes match their installed
/// platforms, and returns `observation` reading its workloads' memory with each collection. Its
/// status and logs serve at once; the realizer is built when the node starts.
async fn node_model_for(
    installed_targets: &[ExecutionTarget],
    observation: NodeObservation,
    sources: NodeModelSources,
) -> Result<(NodeModel, NodeObservation), CompositionError> {
    // The node attributes accelerator memory from its reporter's own collections, so no second
    // hardware collector runs on the node.
    let record_pruner = sources
        .telemetry_sink
        .as_ref()
        .and_then(|sink| sink.record_pruner());
    let launch_recording =
        sources
            .telemetry_sink
            .map(|sink| crate::model::realizer::LaunchRecording {
                sink,
                memory: observation.memory_source(),
                node_revision: sources
                    .nix
                    .sources
                    .packaged
                    .as_ref()
                    .map(|source| source.revision().to_owned()),
                timing: sources.timing.telemetry,
                clock: Arc::clone(&sources.clock),
            });
    let accelerator_attribution =
        crate::model::realizer::AcceleratorAttribution::new(observation.inventory())
            .with_process_memory(Arc::new(sources.runtimes.clone()))
            .with_launch_recording(launch_recording);
    // Runtime-reported workload memory is read with each collection, tagged with its revision.
    let observation =
        observation.with_collection_reading(Arc::new(accelerator_attribution.clone()));
    let target_capabilities = target_capability_source(
        installed_targets,
        &sources.runtimes,
        observation.reporter.observations(),
        sources.timing.node_control.capability_max_age,
        Arc::clone(&sources.clock),
    )
    .await?;
    let model_input =
        crate::model::realizer::NodeViewModelInput::new(sources.projected_input.clone());
    let composition = crate::model::realizer::ModelControllerDependencies {
        artifacts: crate::model::realizer::ArtifactDependencies {
            #[cfg(feature = "test-support")]
            model_cache: sources.model_cache,
            downloads: crate::model::realizer::DownloadCredentials::Site(Arc::new(
                sources.downloads,
            )),
            oci_preparer: super::controllers::oci_preparer_for(
                installed_targets,
                dotcore_artifact::DockerOciClient::connect,
            )
            .await?,
            nix: sources.nix.clone(),
        },
        target_capabilities,
        engine_integrations: sources.engine_integrations,
        accelerator_attribution: Some(accelerator_attribution.clone()),
        workload_processes: crate::model::realizer::WorkloadProcesses::default(),
    };
    // Created once at startup so status reporting reads the same view the lazily built realizer
    // publishes, before and across realizer construction.
    let (serving_targets, serving_targets_source) =
        crate::serving_state::LocalServingTargetsPublisher::new();
    let model_cache = super::filesystem::model_artifact_cache_path(&sources.artifact_cache_root)?;
    // Node logs resolve workloads exactly as the realizer launches them, and read as not created
    // until the realizer has discovered its workloads.
    let realizer_started = Arc::new(AtomicBool::new(false));
    let pinned_input = crate::model::realizer::NodePinnedModelInput::new(
        model_input.clone(),
        sources.state.clone(),
        sources.node_id.clone(),
        launch_pin_resolver(
            sources.fixed_pins,
            &model_cache,
            composition.artifacts.oci_preparer.clone(),
            sources.nix,
        )?,
    )
    .map_err(super::lifecycle_current_state_error)?;
    // The realizer publishes its engine workload changes to the follows the node logs serve.
    let workload_lifecycle = crate::deployment_logs::WorkloadLifecycle::new();
    let logs = Arc::new(crate::model::realizer::NodeModelLogs::new(
        pinned_input.clone(),
        sources.runtimes.clone(),
        dotcore_artifact::ArtifactManager::new(model_cache.clone(), None).map_err(|error| {
            CompositionError::composition_with_source(
                "prepare node deployment-log artifact paths",
                error,
            )
        })?,
        Arc::clone(&realizer_started),
        sources.preparation_logs.clone(),
        workload_lifecycle.clone(),
    ));
    let status = Arc::new(crate::model::realizer::NodeModelStatus::new(
        sources.node_id,
        sources.projected_input,
        sources.state.clone(),
        serving_targets_source.clone(),
        accelerator_attribution,
        composition.workload_processes.clone(),
    ));
    let lifecycle = NodeModelLifecycle::new();
    let start = ModelRealizerStart {
        model_input,
        pinned_input,
        composition,
        serving_targets,
        preparation_logs: sources.preparation_logs,
        workload_lifecycle,
        state: sources.state,
        runtimes: sources.runtimes,
        model_cache,
        nix_root_keeper: sources.nix_root_keeper,
        realizer_started,
        record_pruner,
        timing: sources.timing,
        clock: sources.clock,
    }
    .into_starter(&lifecycle);
    let model = NodeModel {
        start,
        status,
        logs,
        serving_targets: serving_targets_source,
        lifecycle,
    };
    Ok((model, observation))
}

/// What constructing the node's model realizer takes, held until the node starts.
struct ModelRealizerStart {
    model_input: crate::model::realizer::NodeViewModelInput,
    pinned_input: NodeModelInput,
    composition: crate::model::realizer::ModelControllerDependencies,
    serving_targets: crate::serving_state::LocalServingTargetsPublisher,
    preparation_logs: crate::deployment_logs::PreparationLogs,
    workload_lifecycle: crate::deployment_logs::WorkloadLifecycle,
    state: FileNodeState,
    runtimes: crate::dispatch::model::RuntimeTargetMap,
    model_cache: PathBuf,
    nix_root_keeper: dotcore_artifact::NixRootKeeper,

    /// Set once the realizer has discovered its workloads, which the node logs wait for.
    realizer_started: Arc<AtomicBool>,

    /// Removes the node's record day files over the retention limits; only a node's own site
    /// folder has one.
    record_pruner: Option<crate::telemetry::RecordPruner>,
    timing: Timing,
    clock: Arc<dyn Clock>,
}

impl ModelRealizerStart {
    /// The node's model starter: it keeps the pinned Nix roots, then constructs the realizer,
    /// retrying until the accepted view lets it, and starts it. Its tasks and the realizer are
    /// held by `lifecycle`.
    fn into_starter(self, lifecycle: &NodeModelLifecycle) -> Box<dyn FnOnce() + Send> {
        let model_slot = Arc::clone(&lifecycle.realizer);
        let model_construction = Arc::clone(&lifecycle.construction);
        let model_shutdown = lifecycle.shutdown.clone();
        let model_root_keeper = Arc::clone(&lifecycle.root_keeper);
        let model_record_pruner = Arc::clone(&lifecycle.record_pruner);
        Box::new(move || {
            // Pruning runs on its own task, apart from reconciliation and requests.
            if let Some(pruner) = self.record_pruner.clone() {
                let pruning = tokio::spawn(pruner.run(Arc::clone(&self.clock)));
                *model_record_pruner.lock().expect("node record pruner lock") =
                    Some(pruning.abort_handle());
            }
            // The node keeps the Nix artifacts it pins rooted for as long as it realizes
            // deployments.
            let keeper = tokio::spawn(log_unexpected_loop_end(
                "nix_root_keeper",
                self.nix_root_keeper.run(),
            ));
            *model_root_keeper.lock().expect("node Nix root keeper lock") =
                Some(keeper.abort_handle());
            let listener = crate::model::realizer::ModelRealizationInput::register_change_listener(
                &self.model_input,
            );
            let construction = tokio::spawn(async move {
                let timing = self.timing;
                let retry = timing.model.construction_retry_interval;
                let realizer =
                    construct_with_retry(listener, Arc::clone(&self.clock), retry, || {
                        construct_model_realizer(
                            crate::model::realizer::NodeModelRealizerDependencies {
                                input: self.pinned_input.clone(),
                                composition: self.composition.clone(),
                                serving_targets: self.serving_targets.clone(),
                                shutdown: model_shutdown.clone(),
                                preparation_logs: self.preparation_logs.clone(),
                                workload_lifecycle: self.workload_lifecycle.clone(),
                                timing: timing.model,
                                clock: Arc::clone(&self.clock),
                                crash_window: timing.deployment.crash_window,
                            },
                            self.state.clone(),
                            self.runtimes.clone(),
                            self.model_cache.clone(),
                        )
                    })
                    .await;
                // Set before the observer can start a workload, so a follow re-resolving the
                // workload when the realizer publishes its start always reads it.
                self.realizer_started
                    .store(true, std::sync::atomic::Ordering::Release);
                realizer.start_observer();
                *model_slot.lock().expect("node model lifecycle lock") = Some(realizer);
                info!(
                    event_kind = "node_model_composition",
                    outcome = "started",
                    "Node model realizer started from an authenticated complete view"
                );
            });
            *model_construction
                .lock()
                .expect("node model construction lock") = Some(construction.abort_handle());
        })
    }
}

/// Composes the node's application realizer when it has application targets, and returns
/// `observation` reading the realizer's group resources with each collection, beside the
/// runtime-reported workload memory.
async fn node_application_for(
    targets: &[ExecutionTarget],
    runtime_adapters: &RuntimeAdapterRegistry,
    view: &AcceptedNodeViewAuthority,
    sources: ApplicationRealizerSources,
    publication_host: Option<Ipv4Addr>,
    observation: NodeObservation,
) -> Result<
    (
        Option<Arc<crate::application::NodeApplicationRealizer>>,
        NodeObservation,
    ),
    CompositionError,
> {
    let application =
        application_realizer_for(targets, runtime_adapters, view, sources, publication_host)
            .await?
            .map(Arc::new);
    let observation = match &application {
        Some(application) => observation.with_collection_reading(application.resource_reading()),
        None => observation,
    };
    Ok((application, observation))
}

/// Starts the node's application realizer, when it has one.
fn application_start_for(
    application: Option<Arc<crate::application::NodeApplicationRealizer>>,
) -> Box<dyn FnOnce() + Send> {
    match application {
        Some(application) => Box::new(move || {
            application.start_observer();
            info!(
                event_kind = "node_application_composition",
                outcome = "started",
                "Node application realizer started"
            );
        }),
        None => Box::new(|| {}),
    }
}

/// The node's per-collection metrics writer task once started, aborted with the node.
#[derive(Default)]
struct WorkloadMetricsTask(Arc<Mutex<Option<tokio::task::AbortHandle>>>);

impl Drop for WorkloadMetricsTask {
    fn drop(&mut self) {
        if let Some(task) = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

/// The writer recording, once per collection of SiteNode `node_id`, the memory its model status
/// and the resources its application status attribute, so their history never diverges from the
/// current values.
fn workload_metrics_writer(
    node_id: &str,
    observation: &NodeObservation,
    forwarder: &MetricForwarder,
    models: Arc<dyn crate::model::realizer::metrics::HostedAcceleratorMemory>,
    applications: Option<&crate::application::NodeApplicationRealizer>,
    clock: Arc<dyn dotcore_domain::clock::Clock>,
) -> WorkloadMetricsWriter {
    let model_node = node_id.to_owned();
    let mut sources = vec![WorkloadMetricsSource::new(
        move |at| {
            crate::model::realizer::metrics::deployment_memory_records(
                &model_node,
                models.as_ref(),
                at,
            )
        },
        forwarder.recorder(crate::model::realizer::metrics::DEPLOYMENT_MEMORY_SOURCE),
    )];
    if let Some(applications) = applications {
        let hosted = applications.hosted_resources();
        let application_node = node_id.to_owned();
        sources.push(WorkloadMetricsSource::new(
            move |at| {
                crate::application::application_resource_records(
                    &application_node,
                    hosted.as_ref(),
                    at,
                )
            },
            forwarder.recorder(crate::application::APPLICATION_RESOURCES_SOURCE),
        ));
    }
    WorkloadMetricsWriter::new(observation.reporter.observations(), sources, clock)
}

/// Composes the observation part of the SiteNode that shares the manager process: the same
/// reporter as any node, whose first observation registers with the manager's `registry` in
/// process and whose later ones travel on the node's in-process control stream, so it needs no
/// private listener or site trust. Its first collection and registration complete before this
/// returns, so admission reads the node's capabilities from the first request served.
pub(super) async fn compose_manager_node_observation(
    site: &dotcore_proto::dotcore::site::v1::Site,
    node_id: &dotcore_domain::SiteNodeId,
    incarnation: NodeIncarnation,
    registry: NodeRegistry,
    hardware_collector: Box<dyn HardwareSnapshotSource + Send + Sync>,
    paths: &dotcore_domain::SitePaths,
    settings: &BackendSettings,
) -> Result<NodeObservation, CompositionError> {
    let observation_configuration = node_observation_configuration(site, node_id.as_str())
        .map_err(|error| {
            CompositionError::composition_with_source(
                "derive the manager node's observation configuration",
                error,
            )
        })?;
    let observation_configuration_sha256 = NodeObservationConfigurationDigest::for_configuration(
        &observation_configuration,
    )
    .map_err(|error| {
        CompositionError::composition_with_source(
            "digest the manager node's observation configuration",
            error,
        )
    })?;
    let control = NodeControlObservations::new();
    let mut observation = NodeObservation::compose(
        NodeObservationInputs {
            site_id: site.site_id.clone(),
            node_id: node_id.clone(),
            observation_configuration,
            observation_configuration_sha256: observation_configuration_sha256.as_str().to_owned(),
            incarnation,
            hardware_collector,
            probes: capability_probes(paths, settings),
            clock: settings.clock(),
        },
        control.clone(),
        Arc::new(InProcessObservationSink::new(
            site.site_id.clone(),
            node_id.clone(),
            registry,
            control,
        )),
    )?;
    observation.report_initial().await?;
    info!(
        event_kind = "manager_node_observation",
        outcome = "registered",
        node_id = %node_id,
        "Manager node registered its first observation in process"
    );
    Ok(observation)
}

/// Observation part of one SiteNode: the reporter of its hardware and runtime collections, the
/// latest observation its control stream sends, and the inventory its realizers attribute
/// accelerator memory from.
pub(super) struct NodeObservation {
    reporter: SiteNodeReporter,
    control: NodeControlObservations,
    inventory: Arc<NodeObservationInventory>,

    /// The hardware collector the reporter collects from, for light memory reads between its
    /// collections.
    memory: Arc<dyn HardwareSnapshotSource + Send + Sync>,

    /// Whether the first report already completed, so the report loop starts one interval later.
    reported_initial: bool,
}

impl NodeObservation {
    /// Composes the reporter that delivers this node's collections to `sink`, which hands them
    /// to the control stream through `control`. Nothing is collected until it reports or starts.
    pub(super) fn compose(
        inputs: NodeObservationInputs,
        control: NodeControlObservations,
        sink: Arc<dyn ObservationReportSink + Send + Sync>,
    ) -> Result<Self, CompositionError> {
        let NodeObservationInputs {
            site_id,
            node_id,
            observation_configuration,
            observation_configuration_sha256,
            incarnation,
            hardware_collector,
            probes,
            clock,
        } = inputs;
        let interval = Duration::from_secs(u64::from(observation_configuration.interval_seconds));
        let memory: Arc<dyn HardwareSnapshotSource + Send + Sync> = Arc::from(hardware_collector);
        let reporter = NodeReporter::new(
            NodeObservationCollector::new(
                observation_configuration,
                Arc::new(LocalNodeCapability::new(Arc::clone(&memory))),
                probes,
                Arc::clone(&clock),
            )
            .map_err(|error| {
                CompositionError::composition_with_source(
                    "prepare node observation collector",
                    error,
                )
            })?,
            sink,
            NodeReportIdentity {
                site_id,
                node_id: node_id.as_str().to_owned(),
                incarnation,
                observation_configuration_sha256,
            },
            interval,
            clock,
        );
        let inventory = Arc::new(NodeObservationInventory::new(
            node_id,
            reporter.observations(),
        ));
        Ok(Self {
            reporter,
            control,
            inventory,
            memory,
            reported_initial: false,
        })
    }

    /// Also samples the node's hardware memory every second once its reporter starts,
    /// recording through `recorder`.
    fn with_sampling(mut self, recorder: Arc<dyn dotcore_observability::MetricRecorder>) -> Self {
        self.reporter = self.reporter.with_sampling(recorder);
        self
    }

    /// Also takes `reading` with every collection of this node, before it is published.
    fn with_collection_reading(
        mut self,
        reading: Arc<dyn dotcore_site::node::agent::CollectionReading>,
    ) -> Self {
        self.reporter = self.reporter.with_collection_reading(reading);
        self
    }

    /// The node's hardware collector, for light memory reads between collections.
    fn memory_source(&self) -> Arc<dyn HardwareSnapshotSource + Send + Sync> {
        Arc::clone(&self.memory)
    }

    /// Hardware inventory read from this node's own collections.
    pub(super) fn inventory(&self) -> Arc<dyn HardwareInventorySource> {
        Arc::clone(&self.inventory) as Arc<dyn HardwareInventorySource>
    }

    /// Completes the node's first collection and report, failing when the control plane does not
    /// accept it.
    async fn report_initial(&mut self) -> Result<(), CompositionError> {
        self.reporter.report_initial().await.map_err(|error| {
            CompositionError::composition_with_source(
                "register the node's first observation",
                error,
            )
        })?;
        self.reported_initial = true;
        Ok(())
    }
}

/// Identity and collection inputs of one node's observation reporter.
pub(super) struct NodeObservationInputs {
    pub(super) site_id: String,
    pub(super) node_id: dotcore_domain::SiteNodeId,
    pub(super) observation_configuration: NodeObservationConfiguration,
    pub(super) observation_configuration_sha256: String,
    pub(super) incarnation: NodeIncarnation,
    pub(super) hardware_collector: Box<dyn HardwareSnapshotSource + Send + Sync>,
    pub(super) probes: RuntimeCapabilityProbes,

    /// Backend clock the reporter and sampler schedule, time out, and stamp on.
    pub(super) clock: Arc<dyn Clock>,
}

/// Builds the node's runtime capability probes: the local Docker daemon, and the native host
/// checks over the site's native state root, with the launcher native workloads start with.
pub(super) fn capability_probes(
    paths: &dotcore_domain::SitePaths,
    settings: &BackendSettings,
) -> RuntimeCapabilityProbes {
    RuntimeCapabilityProbes {
        docker: Arc::new(
            dotcore_runtime_backends::docker::capabilities::SystemDockerCapabilityProbe,
        ),
        native: Arc::new(dotcore_runtime_backends::native::NativeProbe::new(
            dotcore_runtime_backends::native::NativeStateRoot::for_site(&paths.root),
            settings.native_launcher(),
        )),
    }
}

/// Returns the hardware collector of a node: its declared machine when it declares one, so the
/// node never reads its real hardware, else `system`.
pub(super) fn hardware_collector(
    declared_machine: Option<&DeclaredMachine>,
    system: impl FnOnce() -> Box<dyn HardwareSnapshotSource + Send + Sync>,
) -> Box<dyn HardwareSnapshotSource + Send + Sync> {
    match declared_machine {
        Some(machine) => {
            info!(
                event_kind = "declared_machine_selected",
                machine = machine.description().name(),
                "node reports its declared machine instead of its real hardware"
            );
            Box::new(machine.clone())
        }
        None => system(),
    }
}

type SiteNodeReporter = NodeReporter<
    Arc<dyn HardwareSnapshotSource + Send + Sync>,
    Arc<dyn ObservationReportSink + Send + Sync>,
>;

/// Waits for the first accepted-view notification, then runs `attempt` until it succeeds. After
/// a failure the next attempt starts on the next view change or after `retry` on `clock`,
/// whichever comes first, and only one attempt is ever in flight. Retrying after `retry` even on
/// an unchanged view recovers from transient failures.
async fn construct_with_retry<T, F, A>(
    listener: Arc<tokio::sync::Notify>,
    clock: Arc<dyn Clock>,
    retry: Duration,
    mut attempt: A,
) -> T
where
    A: FnMut() -> F,
    F: Future<Output = anyhow::Result<T>>,
{
    listener.notified().await;
    loop {
        match attempt().await {
            Ok(value) => return value,
            Err(error) => {
                warn!(
                    event_kind = "node_model_composition",
                    outcome = "retrying",
                    error = %dotcore_domain::diagnostic::diagnostic_chain(error.as_ref()),
                    retry_seconds = retry.as_secs(),
                    "Node model realizer construction failed; retrying"
                );
            }
        }
        tokio::select! {
            () = listener.notified() => {}
            () = clock.sleep(retry) => {}
        }
    }
}

/// Discovers runtime workloads and constructs the node model realizer from the accepted view.
async fn construct_model_realizer(
    node: crate::model::realizer::NodeModelRealizerDependencies<NodeModelInput>,
    state: FileNodeState,
    runtimes: crate::dispatch::model::RuntimeTargetMap,
    cache: PathBuf,
) -> anyhow::Result<crate::model::realizer::ModelRealizer> {
    let observations = runtimes
        .discover_workloads()
        .await
        .map_err(|error| anyhow::Error::new(error).context("discover node runtime workloads"))?;
    crate::model::realizer::ModelRealizer::new_node_realizer(
        node,
        state,
        runtimes,
        observations,
        cache,
    )
    .map_err(|error| anyhow::Error::new(error).context("construct node model realizer"))
}

/// Confirms every installed model target's runtime platform matches its installed configuration,
/// then returns capabilities refreshed by each completed infrastructure collection and reported
/// stale once the latest collection is older than `max_age` on `clock`.
async fn target_capability_source(
    targets: &[ExecutionTarget],
    runtimes: &crate::dispatch::model::RuntimeTargetMap,
    observations: NodeObservationFeed,
    max_age: Duration,
    clock: Arc<dyn Clock>,
) -> Result<Arc<dyn TargetCapabilitySource>, CompositionError> {
    for target in targets.iter().filter(|target| {
        matches!(
            target.runtime_binding,
            Some(execution_target::RuntimeBinding::ModelRuntime(_))
        )
    }) {
        let observed = runtimes
            .execution_platform(&target.execution_target_id)
            .await
            .map_err(|source| {
                CompositionError::composition_with_source(
                    "node runtime platform validation failed",
                    source,
                )
            })?;
        let configured = target.platform.as_ref().ok_or_else(|| {
            CompositionError::composition("node execution target has no platform")
        })?;
        let configured =
            dotcore_domain::ExecutionPlatform::try_from(configured).map_err(|source| {
                CompositionError::composition_with_source(
                    "node execution-target platform is unsupported",
                    source,
                )
            })?;
        if observed != configured {
            return Err(CompositionError::composition(format!(
                "node execution target {:?} runtime platform does not match installed configuration",
                target.execution_target_id
            )));
        }
    }
    Ok(Arc::new(NodeTargetCapabilitySource::new(
        targets,
        observations,
        max_age,
        clock,
    )))
}

/// Composes the apps-controller realizer when the node has application targets; it publishes
/// application endpoints on `publication_host` and pins and builds development-source services
/// from `nix`, the source the node's model realization uses.
struct ApplicationRealizerSources {
    state: FileNodeState,
    artifact_cache_root: PathBuf,
    nix: dotcore_artifact::NixSources,
    fixed_pins: FixedLaunchPins,
    preparation_logs: crate::deployment_logs::PreparationLogs,
    inventory: Arc<dyn HardwareInventorySource>,
    timing: ApplicationTiming,
    crash_window: Duration,
    clock: Arc<dyn Clock>,
}

async fn application_realizer_for(
    targets: &[ExecutionTarget],
    runtime_adapters: &RuntimeAdapterRegistry,
    view: &AcceptedNodeViewAuthority,
    sources: ApplicationRealizerSources,
    publication_host: Option<Ipv4Addr>,
) -> Result<Option<crate::application::NodeApplicationRealizer>, CompositionError> {
    let ApplicationRealizerSources {
        state,
        artifact_cache_root,
        nix,
        fixed_pins,
        preparation_logs,
        inventory,
        timing,
        crash_window,
        clock,
    } = sources;
    let application_targets = targets
        .iter()
        .filter(|target| {
            matches!(
                target.runtime_binding,
                Some(execution_target::RuntimeBinding::ApplicationRuntime(_))
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    if application_targets.is_empty() {
        return Ok(None);
    }
    let publication_host = publication_host.ok_or_else(|| {
        CompositionError::composition(
            "the node's application targets require a specific IPv4 publication host for their endpoints",
        )
    })?;
    let oci_preparer =
        super::services::application_oci_preparer_for_targets(&application_targets, || {
            Box::pin(async move {
                let client = dotcore_artifact::DockerOciClient::connect().await?;
                Ok::<Arc<dyn dotcore_artifact::OciImagePreparer>, dotcore_artifact::OciClientError>(
                    Arc::new(dotcore_artifact::OciPreparer::new(Arc::new(client)))
                        as Arc<dyn dotcore_artifact::OciImagePreparer>,
                )
            })
        });
    // Pins need no Docker for Nix sources, so every node resolves them; only a node with a Docker
    // application target prepares images.
    let launch_pins = launch_pin_resolver(
        fixed_pins,
        &artifact_cache_root,
        oci_preparer.clone(),
        nix.clone(),
    )?;
    let artifact_manager = oci_preparer
        .map(|preparer| {
            dotcore_artifact::ArtifactManager::new(artifact_cache_root, Some(preparer))
                .map(|artifacts| artifacts.with_nix_sources(nix))
                .map_err(|source| {
                    CompositionError::composition_with_source(
                        "Application artifact manager initialization failed",
                        source,
                    )
                })
        })
        .transpose()?;
    let runtimes = super::runtime::node_application_runtimes_for(
        &application_targets,
        runtime_adapters,
        view.clone(),
    )
    .await?;
    crate::application::NodeApplicationRealizer::new(
        crate::application::NodeApplicationComposition {
            input: view.application_input(),
            state,
            runtimes,
            launch_pins: Some(launch_pins),
            artifact_manager,
            publication_host,
            preparation_logs,
            inventory,
            timing,
            crash_window,
            clock,
        },
    )
    .map(Some)
    .map_err(|error| {
        CompositionError::composition_with_source("node application composition", error)
    })
}

/// Model realization input of a node: the installed view with this node's engine pins applied.
type NodeModelInput =
    crate::model::realizer::NodePinnedModelInput<crate::model::realizer::NodeViewModelInput>;

/// Slot holding the node model realizer once its first construction succeeds, the tasks that
/// construct it and keep its Nix roots, aborted with the node, and the realizer's shutdown,
/// cancelled with the node.
struct NodeModelLifecycle {
    realizer: Arc<Mutex<Option<crate::model::realizer::ModelRealizer>>>,
    construction: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    root_keeper: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    record_pruner: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    shutdown: tokio_util::sync::CancellationToken,
}

impl NodeModelLifecycle {
    fn new() -> Self {
        Self {
            realizer: Arc::new(Mutex::new(None)),
            construction: Arc::new(Mutex::new(None)),
            root_keeper: Arc::new(Mutex::new(None)),
            record_pruner: Arc::new(Mutex::new(None)),
            shutdown: tokio_util::sync::CancellationToken::new(),
        }
    }
}

impl Drop for NodeModelLifecycle {
    fn drop(&mut self) {
        self.shutdown.cancel();
        for task in [&self.construction, &self.root_keeper, &self.record_pruner] {
            if let Some(task) = task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                task.abort();
            }
        }
    }
}

/// Returns the node's resolver of launch identities for engines or application services: its
/// Docker image store and Nix sources, or the fixed store paths injected by integration fixtures.
fn launch_pin_resolver(
    fixed: FixedLaunchPins,
    cache: &Path,
    oci_preparer: Option<Arc<dyn dotcore_artifact::OciImagePreparer>>,
    nix: dotcore_artifact::NixSources,
) -> Result<Arc<dyn dotcore_domain::deployment::launch_pin::LaunchPinResolver>, CompositionError> {
    if !fixed.store_paths.is_empty() {
        return Ok(Arc::new(fixed));
    }
    let artifacts = dotcore_artifact::ArtifactManager::new(cache.to_path_buf(), oci_preparer)
        .map_err(|error| {
            CompositionError::composition_with_source(
                "prepare node launch identity resolution",
                error,
            )
        })?
        .with_nix_sources(nix);
    Ok(Arc::new(artifacts))
}

/// Integration-fixture launch identities standing in for a node's development source, by package.
#[derive(Clone)]
struct FixedLaunchPins {
    store_paths: std::collections::BTreeMap<String, String>,
}

impl dotcore_domain::deployment::launch_pin::LaunchPinResolver for FixedLaunchPins {
    fn resolve_pin<'a>(
        &'a self,
        source: &'a dotcore_domain::deployment::launch_pin::PinSource,
        _platform: &'a dotcore_proto::dotcore::catalog::v1::OciPlatform,
        _cancellation: tokio_util::sync::CancellationToken,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send + 'a>> {
        use dotcore_domain::deployment::launch_pin::PinSource;

        let resolved = match source {
            PinSource::LocalImage { reference } => {
                Err(anyhow::anyhow!("local image {reference:?} is not present"))
            }
            PinSource::NixDevelopmentSource { package, .. } => {
                self.store_paths.get(package).cloned().ok_or_else(|| {
                    anyhow::Error::new(
                        dotcore_artifact::NixPinError::DevelopmentSourceUnavailable {
                            package: package.clone(),
                        },
                    )
                })
            }
            PinSource::NixLocked { .. } => {
                let system = dotcore_domain::nix::host_system();
                system
                    .and_then(|system| source.locked_store_path(system))
                    .map(str::to_owned)
                    .ok_or_else(|| anyhow::anyhow!("no locked store path for {system:?}"))
            }
        };
        Box::pin(std::future::ready(resolved))
    }
}

/// Timing of the node's control stream: production defaults, or the test overrides.
/// The Nix store paths a node pins, read from its node store: the launch identities resolved for
/// its model deployments and application services that are store paths.
struct NodeStorePins {
    state: FileNodeState,
}

impl dotcore_artifact::PinnedStorePaths for NodeStorePins {
    fn pinned_store_paths(&self) -> anyhow::Result<std::collections::BTreeSet<String>> {
        let models = self
            .state
            .node_model_resolved_launch_identities()
            .map_err(|error| anyhow::Error::new(error).context("read model launch pins"))?;
        let applications = self
            .state
            .node_application_realizations()
            .map_err(|error| anyhow::Error::new(error).context("read application launch pins"))?;
        Ok(models
            .into_iter()
            .flat_map(|record| record.resolved_launch_identities)
            .chain(
                applications
                    .into_iter()
                    .flat_map(|record| record.resolved_launch_identities),
            )
            .map(|pin| pin.launch_identity)
            .filter(|identity| dotcore_domain::nix::valid_store_path(identity))
            .collect())
    }

    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.state.subscribe_changes()
    }
}

/// The model and application rules the node installer applies to each accepted view.
pub(super) fn node_view_owner_rules() -> NodeViewOwnerRules {
    NodeViewOwnerRules {
        valid_model_assignment: crate::model::engine::engine_pin::valid_node_view_assignment,
        classify_application_assignment: crate::application::classify_application_assignment,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use dotcore_domain::{ExecutionPlatform, SiteNodeId, clock::SystemClock, timing::Timing};
    use dotcore_proto::dotcore::{
        catalog::v1::OciPlatform,
        site::v1::{
            ExecutionTarget, ModelRuntimeBinding, SimulatedRuntimeAdapter,
            SimulatedRuntimeScenario, execution_target, model_runtime_binding,
        },
    };
    use dotcore_runtime_backends::simulated::InMemoryRuntimeBackend;
    use dotcore_site::node::agent::{NodeCollection, NodeObservationFeed};
    use tokio::sync::Notify;

    use super::{NodeStorePins, construct_with_retry, target_capability_source};
    use crate::dispatch::model::RuntimeTargetMapBuilder;

    #[test]
    fn node_store_pins_are_its_store_paths_until_every_cleanup_is_confirmed() {
        use dotcore_artifact::PinnedStorePaths as _;
        use dotcore_proto::dotcore::{
            deployment::v1::NodeResolvedLaunchIdentity,
            site::store::v1::{NodeApplicationRealization, NodeResolvedLaunchIdentities},
        };

        const SHARED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-docker-image-vllm";
        const SERVICE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxza-docker-image-n8n";
        let pin = |selection_key: &str, launch_identity: &str| NodeResolvedLaunchIdentity {
            selection_key: selection_key.to_owned(),
            launch_identity: launch_identity.to_owned(),
        };
        let directory = tempfile::tempdir().expect("node store");
        let state = dotcore_site::store::FileNodeState::open(directory.path(), "site", "node")
            .expect("node store");
        let pins = NodeStorePins {
            state: state.clone(),
        };
        let mut changes = pins.subscribe();
        for deployment_id in ["first", "second"] {
            state
                .retain_node_model_resolved_launch_identities(NodeResolvedLaunchIdentities {
                    deployment_id: deployment_id.to_owned(),
                    resolved_launch_identities: vec![
                        pin("engine", SHARED),
                        pin("image", &format!("sha256:{}", "0".repeat(64))),
                    ],
                })
                .expect("model pins");
        }
        state
            .record_node_application_realization(NodeApplicationRealization {
                application_deployment_id: "app".to_owned(),
                realization_generation: None,
                resolved_launch_identities: vec![pin("service", SERVICE)],
            })
            .expect("application pins");
        assert!(
            changes.has_changed().expect("node store"),
            "pins signal a change"
        );
        changes.borrow_and_update();

        let pinned = |pins: &NodeStorePins| pins.pinned_store_paths().expect("pins");
        assert_eq!(pinned(&pins), [SHARED, SERVICE].map(str::to_owned).into());

        state
            .confirm_node_model_cleanup("first", 2, None)
            .expect("first cleanup");
        assert_eq!(pinned(&pins), [SHARED, SERVICE].map(str::to_owned).into());
        state
            .confirm_node_model_cleanup("second", 2, None)
            .expect("second cleanup");
        state
            .confirm_node_application_cleanup("app", 2)
            .expect("application cleanup");
        assert!(pinned(&pins).is_empty());
        assert!(
            changes.has_changed().expect("node store"),
            "cleanup signals a change"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failed_construction_retries_on_the_timer_with_an_unchanged_view() {
        let listener = Arc::new(Notify::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let construction = tokio::spawn(construct_with_retry(
            Arc::clone(&listener),
            Arc::new(SystemClock),
            Duration::from_secs(5),
            {
                let attempts = Arc::clone(&attempts);
                move || {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    async move {
                        if attempt == 1 {
                            Err(anyhow::anyhow!("transient runtime discovery failure"))
                        } else {
                            Ok(attempt)
                        }
                    }
                }
            },
        ));
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 0);

        listener.notify_one();
        let constructed = tokio::time::timeout(Duration::from_secs(60), construction)
            .await
            .expect("construction recovers without a view change")
            .expect("construction task");
        tokio::time::advance(Duration::from_secs(60)).await;

        assert_eq!(constructed, 2);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn node_capabilities_follow_each_completed_collection() {
        let node_target = target("worker-target");
        let mut builder = RuntimeTargetMapBuilder::new();
        builder
            .insert(
                "worker-target",
                InMemoryRuntimeBackend::new(ExecutionPlatform::linux_amd64()),
            )
            .expect("node target");
        let observations = NodeObservationFeed::default();
        let source = target_capability_source(
            std::slice::from_ref(&node_target),
            &builder.build().expect("node targets"),
            observations.clone(),
            Timing::test().node_control.capability_max_age,
            Arc::new(SystemClock),
        )
        .await
        .expect("node capability source");
        // The node declares an RTX 5090 desktop, so its collection is that machine's snapshot.
        let machine =
            dotcore_node_hardware::MachineDescription::simulated(&["rtx-5090".to_owned()], "amd64")
                .expect("named machine")
                .render(&[], std::time::SystemTime::now())
                .expect("rendered snapshot");
        let snapshot = dotcore_proto::dotcore::site::private::v1::NodeObservationSnapshot {
            hardware: Some(
                dotcore_proto::dotcore::site::private::v1::NodeHardwareObservation {
                    result: Some(
                        dotcore_proto::dotcore::site::private::v1::node_hardware_observation::Result::Snapshot(
                            machine,
                        ),
                    ),
                },
            ),
            runtimes: vec![dotcore_proto::dotcore::observation::v1::RuntimeObservation {
                execution_target_id: "worker-target".to_owned(),
                result: Some(
                    dotcore_proto::dotcore::observation::v1::runtime_observation::Result::Available(
                        dotcore_proto::google::protobuf::Empty {},
                    ),
                ),
                ..Default::default()
            }],
        };
        observations.publish(
            NodeCollection::without_processes(snapshot.clone()),
            1,
            std::time::SystemTime::now()
                - Timing::test().node_control.capability_max_age
                - Duration::from_secs(1),
        );

        assert_eq!(
            crate::hardware::selection::select_target_capabilities(
                &node_target,
                &source.observe().await.expect("aged inventory")
            ),
            Err(
                crate::hardware::selection::TargetCapabilitySelectionError::StalePlatform {
                    execution_target_id: "worker-target".to_owned(),
                }
            )
        );

        observations.publish(
            NodeCollection::without_processes(snapshot),
            2,
            std::time::SystemTime::now(),
        );
        let refreshed = crate::hardware::selection::select_target_capabilities(
            &node_target,
            &source.observe().await.expect("refreshed inventory"),
        )
        .expect("refreshed node capabilities");

        assert_eq!(refreshed.platform, ExecutionPlatform::linux_amd64());
        assert_eq!(
            refreshed.memory_architecture,
            dotcore_domain::MemoryArchitecture::Dedicated
        );
        assert_eq!(
            refreshed.memory_pool_total_bytes(),
            Some(32_607 * 1024 * 1024)
        );
        assert_eq!(
            refreshed
                .capacity
                .accelerator_pools()
                .next()
                .and_then(crate::capacity::Pool::free_bytes),
            Some((32_607 - 497) * 1024 * 1024)
        );
    }

    fn target(id: &str) -> ExecutionTarget {
        ExecutionTarget {
            execution_target_id: id.to_owned(),
            display_name: id.to_owned(),
            site_node_id: SiteNodeId::for_test("node-one").to_string(),
            platform: Some(OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "amd64".to_owned(),
                variant: None,
            }),
            accelerator_device_ids: vec!["GPU-00000000-0000-0000-0000-000000005090".to_owned()],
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
        }
    }
}
