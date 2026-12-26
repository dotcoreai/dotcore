//! Docker implementation of the runtime's owner-neutral workload and workload-group
//! lifecycle contracts: it runs model workload containers on the local Docker host and
//! turns launch requests into container operations.
//!
//! Workload identity comes from the `com.dotcore.*` ownership labels stamped at creation
//! time, so a restarted backend re-adopts its existing containers under the same stable
//! identity, such as `dotcore_<site>_<owner>_<generation>`.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use dotcore_domain::ExecutionPlatform;
use dotcore_domain::{
    HostResolver, SiteNodeId, SystemHostResolver, clock::Clock, host_process::HostProcessIdentity,
    real_time,
};
use dotcore_node_hardware::cgroup_memory;
use dotcore_runtime::{
    HostMemory, LoopbackEndpoint, ObservedWorkload, ObservedWorkloadGroup, ProcessMemory,
    ProcessMemoryObservation, ProcessMemoryUnavailable, RuntimeBackend, RuntimeBackendError,
    RuntimeBackendId, RuntimeFuture, RuntimeGroupLogFollowQuery, RuntimeLogFuture,
    RuntimeLogHistory, RuntimeLogSourceHistory, RuntimeLogSourceSelection, RuntimeLogSourceStream,
    RuntimeLogStream, RuntimeWorkloadLogFollowQuery, RuntimeWorkloadLogQuery, WorkloadCorrelation,
    WorkloadGroupBackend, WorkloadGroupId, WorkloadGroupLaunch, WorkloadGroupObservation,
    WorkloadId, WorkloadLaunch, WorkloadObservation, WorkloadServiceBinding, WorkloadStartObserver,
    WorkloadStorageKey, WorkloadUnitName, WorkloadUnitResourceObservation,
};
use tokio::time::Instant;
use tracing::{debug, warn};

pub(super) use super::configuration::{DockerAcceleratorTransport, DockerRuntimeConfig};
use super::{
    client::{ClientError, DockerClient, DockerContainer, LocalDockerClient},
    configuration::DockerBackendFuture,
    request::{DockerPort, PreparedWorkload},
    site_data::remove_folder_tree,
    storage::{materialize_storage_observed, retained_storage_folders, storage_key_path},
    workload_network::runs_on_network,
};

pub const BACKEND_ID: &str = "runtime/docker";

/// Docker implementation of the runtime's owner-neutral workload and workload-group
/// lifecycle contracts: it runs model workload containers on the local Docker host.
///
/// A backend either opens its daemon connection up front, failing when the daemon can't be
/// reached, or opens it on the first call that needs the daemon. A lazily connected backend
/// stays usable while its daemon is down: calls that need the daemon report the outage, try
/// to connect again once a retry window has passed, and keep the connection once it is made.
/// Removing a storage folder never needs the daemon.
pub struct DockerRuntimeBackend {
    config: DockerRuntimeConfig,
    connection: DaemonConnection,
}

/// Opens connections to the Docker daemon a backend works through.
pub trait DockerConnector: Send + Sync {
    /// Connects to the daemon and reads the platform its containers run on.
    fn connect(&self) -> DockerBackendFuture<'_, DockerConnection>;
}

/// An open connection to a Docker daemon and the platform its containers run on.
pub struct DockerConnection {
    client: LocalDockerClient,
    execution_platform: ExecutionPlatform,
}

/// Connects to the local Docker daemon the host configures.
pub(super) struct LocalDockerConnector;

/// How a backend reaches its daemon: already connected, or connecting on first use.
enum DaemonConnection {
    Open(ConnectedDaemon),

    Lazy(LazyDaemonConnection),
}

struct ConnectedDaemon {
    adapter: DockerAdapter<LocalDockerClient>,
    execution_platform: ExecutionPlatform,
}

/// A daemon connection opened by the first call that needs it. After a failed attempt, calls
/// within the retry window report that failure without connecting again.
struct LazyDaemonConnection {
    connector: Arc<dyn DockerConnector>,
    daemon: tokio::sync::OnceCell<ConnectedDaemon>,
    clock: Arc<dyn Clock>,
    retry_interval: Duration,

    /// When the last connection attempt failed and why.
    last_failure: Mutex<Option<ConnectFailure>>,
}

struct ConnectFailure {
    at: Instant,
    cause: ConnectCause,
}

/// Why a daemon connection failed, shared by every call reporting that failure.
type ConnectCause = Arc<dyn std::error::Error + Send + Sync>;

/// A failed daemon connection, reported to the call that attempted it and to every call
/// within the retry window after it.
#[derive(Debug, thiserror::Error)]
#[error("Docker daemon connection failed")]
struct DaemonUnreachable(#[source] ConnectCause);

pub(super) struct DockerAdapter<C> {
    pub(super) client: C,
    pub(super) config: DockerRuntimeConfig,
    managed_node_id: Option<SiteNodeId>,
    known: Mutex<BTreeMap<String, KnownWorkload>>,

    /// The main process each running container had when its memory was last read, by container,
    /// so later reads skip the Engine while that process lives.
    main_processes: Mutex<BTreeMap<String, HostProcessIdentity>>,

    /// Held while the workload network is looked up and created, so concurrent first launches
    /// share one.
    pub(super) network_creation: tokio::sync::Mutex<()>,
    pub(super) groups: std::sync::OnceLock<Mutex<BTreeMap<String, super::group::KnownGroup>>>,
    /// Resolves the site host names group containers get as host entries.
    pub(super) host_resolver: Arc<dyn HostResolver>,
}

impl DockerRuntimeBackend {
    /// Opens a backend connected to its daemon through `connector`, failing when the daemon
    /// can't be reached.
    pub(super) async fn connect(
        config: DockerRuntimeConfig,
        managed_node_id: Option<SiteNodeId>,
        connector: &dyn DockerConnector,
    ) -> Result<Self, RuntimeBackendError> {
        let connection = connector.connect().await?;
        Ok(Self {
            connection: DaemonConnection::Open(ConnectedDaemon::new(
                connection,
                &config,
                managed_node_id,
            )),
            config,
        })
    }

    /// Opens a backend that connects to its daemon through `connector` on the first call
    /// needing it. After a failed attempt it connects again only once `retry_interval` has
    /// passed on `clock`.
    pub(super) fn lazy(
        config: DockerRuntimeConfig,
        connector: Arc<dyn DockerConnector>,
        clock: Arc<dyn Clock>,
        retry_interval: Duration,
    ) -> Self {
        Self {
            config,
            connection: DaemonConnection::Lazy(LazyDaemonConnection {
                connector,
                daemon: tokio::sync::OnceCell::new(),
                clock,
                retry_interval,
                last_failure: Mutex::new(None),
            }),
        }
    }

    pub async fn connect_development(
        scope: String,
        cache_root: &std::path::Path,
        accelerator_transport: DockerAcceleratorTransport,
    ) -> Result<Self, RuntimeBackendError> {
        let cache = dotcore_domain::CacheLayout(cache_root);
        let application_data_root = cache.development_applications();
        let workload_cache_root = cache.workloads();
        for (root, context) in [
            (
                &application_data_root,
                "Development application data root creation failed",
            ),
            (&workload_cache_root, "Workload cache root creation failed"),
        ] {
            std::fs::create_dir_all(root)
                .map_err(|error| RuntimeBackendError::docker_with_source(context, error))?;
        }
        Self::connect(
            DockerRuntimeConfig {
                site_id: scope,
                execution_target_id: "development-target".to_owned(),
                approved_mount_root: cache.model_artifacts(),
                application_data_root,
                workload_cache_root,
                accelerator_transport,
                source_stream_permits: super::configuration::DockerLogSourcePermits::new(),
            },
            None,
            &LocalDockerConnector,
        )
        .await
    }

    /// Counts every Docker container carrying this reserved development scope.
    pub async fn development_namespace_evidence_count(&self) -> Result<usize, RuntimeBackendError> {
        self.adapter()
            .await?
            .development_namespace_evidence_count()
            .await
    }

    /// Creates but does not start one workload for exact development recovery boundaries.
    pub async fn create_development_workload(
        &self,
        workload: &WorkloadLaunch,
    ) -> Result<WorkloadObservation, RuntimeBackendError> {
        self.adapter()
            .await?
            .create_stopped_workload(workload, &mut None)
            .await
    }

    /// Inspects Docker-native facts for the private development workload facade.
    pub async fn inspect_development_process(
        &self,
        workload_id: &WorkloadId,
    ) -> Result<DockerDevelopmentProcess, RuntimeBackendError> {
        self.adapter()
            .await?
            .inspect_development_process(workload_id)
            .await
    }

    /// Removes the network this development scope's workloads ran on, once none is left on it.
    pub async fn remove_development_network(&self) -> Result<(), RuntimeBackendError> {
        self.adapter().await?.remove_workload_network().await
    }

    /// Returns the connected daemon, connecting a lazy backend on first use.
    async fn connected(&self) -> Result<&ConnectedDaemon, RuntimeBackendError> {
        match &self.connection {
            DaemonConnection::Open(daemon) => Ok(daemon),
            DaemonConnection::Lazy(lazy) => lazy.connected(&self.config).await,
        }
    }

    async fn adapter(&self) -> Result<&DockerAdapter<LocalDockerClient>, RuntimeBackendError> {
        Ok(&self.connected().await?.adapter)
    }
}

impl RuntimeBackend for DockerRuntimeBackend {
    fn backend_id(&self) -> RuntimeBackendId {
        RuntimeBackendId(BACKEND_ID.to_owned())
    }

    fn execution_platform<'a>(&'a self) -> RuntimeFuture<'a, ExecutionPlatform> {
        Box::pin(async move { Ok(self.connected().await?.execution_platform.clone()) })
    }

    // Docker shares the host IPC namespace with any container that asks for it.
    fn supports_host_shared_ipc(&self) -> bool {
        true
    }

    fn discover_workloads<'a>(&'a self) -> RuntimeFuture<'a, Vec<WorkloadObservation>> {
        Box::pin(async move { self.adapter().await?.discover_workloads().await })
    }

    fn create_workload<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        self.create_workload_observed(workload, None)
    }

    fn create_workload_observed<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
        observer: Option<&'a mut dyn WorkloadStartObserver>,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(async move {
            let daemon = self.connected().await?;
            workload
                .spec
                .validate_runtime_platform(&daemon.execution_platform)?;
            daemon
                .adapter
                .create_workload_observed(workload, observer)
                .await
        })
    }

    fn start_workload<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        self.start_workload_observed(workload_id, None)
    }

    fn start_workload_observed<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
        observer: Option<&'a mut dyn WorkloadStartObserver>,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(async move {
            self.adapter()
                .await?
                .start_workload_observed(workload_id, observer)
                .await
        })
    }

    fn inspect_workload<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(async move { self.adapter().await?.inspect_workload(workload_id).await })
    }

    fn observe_process_memory<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, ProcessMemoryObservation> {
        Box::pin(async move {
            self.adapter()
                .await?
                .observe_process_memory(workload_id)
                .await
        })
    }

    fn stop_workload<'a>(&'a self, workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        Box::pin(async move { self.adapter().await?.stop_workload(workload_id).await })
    }

    fn remove_workload<'a>(&'a self, workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        Box::pin(async move { self.adapter().await?.remove_workload(workload_id).await })
    }

    // Unlike a group's data, an engine's storage is only checked, so the daemon isn't needed. The
    // lookup runs off the async workers, since a stalled filesystem would block one.
    fn storage_exists<'a>(&'a self, storage: &'a WorkloadStorageKey) -> RuntimeFuture<'a, bool> {
        let (config, storage) = (self.config.clone(), storage.clone());
        Box::pin(async move {
            tokio::task::spawn_blocking(move || storage_folder_exists(&config, &storage))
                .await
                .map_err(|error| {
                    RuntimeBackendError::docker_with_source(
                        "Workload storage existence check stopped",
                        error,
                    )
                })?
        })
    }

    fn remove_storage<'a>(&'a self, storage: &'a WorkloadStorageKey) -> RuntimeFuture<'a, ()> {
        Box::pin(remove_storage_folder(&self.config, storage))
    }

    fn read_workload_logs<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
        query: &'a RuntimeWorkloadLogQuery,
    ) -> RuntimeLogFuture<'a, RuntimeLogHistory> {
        Box::pin(async move { self.adapter().await?.read_logs(workload_id, query).await })
    }

    fn follow_workload_logs<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
        query: RuntimeWorkloadLogFollowQuery,
    ) -> RuntimeLogFuture<'a, RuntimeLogStream> {
        Box::pin(async move { self.adapter().await?.follow_logs(workload_id, query).await })
    }

    fn read_workload_logs_by_correlation<'a>(
        &'a self,
        correlation: &'a WorkloadCorrelation,
        query: &'a RuntimeWorkloadLogQuery,
    ) -> RuntimeLogFuture<'a, RuntimeLogHistory> {
        Box::pin(async move {
            self.adapter()
                .await?
                .read_workload_logs_by_correlation(correlation, query)
                .await
        })
    }

    fn follow_workload_logs_by_correlation<'a>(
        &'a self,
        correlation: &'a WorkloadCorrelation,
        query: RuntimeWorkloadLogFollowQuery,
    ) -> RuntimeLogFuture<'a, RuntimeLogStream> {
        Box::pin(async move {
            self.adapter()
                .await?
                .follow_workload_logs_by_correlation(correlation, query)
                .await
        })
    }
}

impl WorkloadGroupBackend for DockerRuntimeBackend {
    fn backend_id(&self) -> RuntimeBackendId {
        RuntimeBackendId(BACKEND_ID.to_owned())
    }

    fn execution_platform<'a>(
        &'a self,
        _execution_target_id: &'a str,
    ) -> RuntimeFuture<'a, ExecutionPlatform> {
        Box::pin(async move { Ok(self.connected().await?.execution_platform.clone()) })
    }

    // Discovery runs over every application target of the node in one pass, so a daemon that
    // can't be reached observes no groups here instead of failing the pass and stopping the
    // node's other targets from reconciling. The empty answer is not evidence that groups are
    // gone only because every call that would act on it fails with the outage too: lifecycle
    // calls and the storage existence check that guards a first realization.
    fn discover_workload_groups<'a>(&'a self) -> RuntimeFuture<'a, Vec<WorkloadGroupObservation>> {
        Box::pin(async move {
            let adapter = match self.adapter().await {
                Ok(adapter) => adapter,
                Err(error) => {
                    warn!(
                        event_kind = "runtime_target_unavailable",
                        owner = "application",
                        execution_target_id = %self.config.execution_target_id,
                        error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                        "Application target's Docker daemon connection failed during discovery; observing no workload groups"
                    );
                    return Ok(Vec::new());
                }
            };
            adapter.discover_workload_groups().await
        })
    }

    // Existence alone needs no daemon, but a first realization reads existing data without an
    // owned group as foreign. While the daemon is down discovery sees no groups, so the check
    // fails with the outage rather than answer for data whose group it can't see.
    fn storage_exists<'a>(&'a self, storage: &'a WorkloadStorageKey) -> RuntimeFuture<'a, bool> {
        Box::pin(async move {
            self.connected().await?;
            storage_folder_exists(&self.config, storage)
        })
    }

    fn remove_storage<'a>(&'a self, storage: &'a WorkloadStorageKey) -> RuntimeFuture<'a, ()> {
        Box::pin(remove_storage_folder(&self.config, storage))
    }

    fn ensure_workload_group_absent<'a>(
        &'a self,
        group_id: &'a WorkloadGroupId,
        owner_id: &'a str,
    ) -> RuntimeFuture<'a, ()> {
        Box::pin(async move {
            self.adapter()
                .await?
                .ensure_workload_group_absent(group_id, owner_id)
                .await
        })
    }

    fn create_workload_group<'a>(
        &'a self,
        group: &'a WorkloadGroupLaunch,
    ) -> RuntimeFuture<'a, WorkloadGroupObservation> {
        Box::pin(async move { self.adapter().await?.create_workload_group(group).await })
    }

    fn start_workload_group<'a>(
        &'a self,
        group: &'a WorkloadGroupLaunch,
    ) -> RuntimeFuture<'a, WorkloadGroupObservation> {
        Box::pin(async move { self.adapter().await?.start_workload_group(group).await })
    }

    fn inspect_workload_group<'a>(
        &'a self,
        group: &'a WorkloadGroupLaunch,
    ) -> RuntimeFuture<'a, WorkloadGroupObservation> {
        Box::pin(async move { self.adapter().await?.inspect_workload_group(group).await })
    }

    fn observe_group_resources<'a>(
        &'a self,
        group: &'a WorkloadGroupLaunch,
    ) -> RuntimeFuture<'a, BTreeMap<WorkloadUnitName, WorkloadUnitResourceObservation>> {
        Box::pin(async move { self.adapter().await?.observe_group_resources(group).await })
    }

    fn remove_workload_group<'a>(
        &'a self,
        group: &'a WorkloadGroupLaunch,
    ) -> RuntimeFuture<'a, ()> {
        Box::pin(async move { self.adapter().await?.remove_workload_group(group).await })
    }

    fn remove_observed_workload_group<'a>(
        &'a self,
        group: &'a ObservedWorkloadGroup,
    ) -> RuntimeFuture<'a, ()> {
        Box::pin(async move { self.adapter().await?.remove_observed_group(group).await })
    }

    fn stop_workload_group<'a>(&'a self, group: &'a WorkloadGroupLaunch) -> RuntimeFuture<'a, ()> {
        Box::pin(async move { self.adapter().await?.stop_workload_group(group).await })
    }

    fn read_workload_group_logs<'a>(
        &'a self,
        group: &'a WorkloadGroupLaunch,
        sources: &'a RuntimeLogSourceSelection,
        query: &'a dotcore_runtime::RuntimeLogQuery,
    ) -> RuntimeLogFuture<'a, Vec<RuntimeLogSourceHistory>> {
        Box::pin(async move {
            self.adapter()
                .await?
                .read_workload_group_logs(group, sources, query)
                .await
        })
    }

    fn follow_workload_group_logs<'a>(
        &'a self,
        group: &'a WorkloadGroupLaunch,
        sources: &'a RuntimeLogSourceSelection,
        query: RuntimeGroupLogFollowQuery,
    ) -> RuntimeLogFuture<'a, Vec<RuntimeLogSourceStream>> {
        Box::pin(async move {
            self.adapter()
                .await?
                .follow_workload_group_logs(group, sources, query)
                .await
        })
    }
}

impl DockerConnector for LocalDockerConnector {
    fn connect(&self) -> DockerBackendFuture<'_, DockerConnection> {
        Box::pin(async {
            let docker = LocalDockerClient::connect().map_err(|error| {
                RuntimeBackendError::docker_with_source("Docker client connection failed", error)
            })?;
            let docker = docker.negotiate_version().await.map_err(|error| {
                RuntimeBackendError::docker_with_source(
                    "Docker API version negotiation failed",
                    error,
                )
            })?;
            let execution_platform = super::capabilities::probe_connected_daemon(&docker)
                .await
                .map_err(|error| {
                    error
                        .downcast_ref::<dotcore_domain::ExecutionPlatformError>()
                        .cloned()
                        .map(RuntimeBackendError::ExecutionPlatform)
                        .unwrap_or_else(|| {
                            RuntimeBackendError::Docker(
                                error.context("Docker daemon capability probe failed"),
                            )
                        })
                })?
                .execution_platform;
            Ok(DockerConnection {
                client: docker,
                execution_platform,
            })
        })
    }
}

impl ConnectedDaemon {
    fn new(
        connection: DockerConnection,
        config: &DockerRuntimeConfig,
        managed_node_id: Option<SiteNodeId>,
    ) -> Self {
        Self {
            adapter: DockerAdapter::new_with_node(
                connection.client,
                config.clone(),
                managed_node_id,
            ),
            execution_platform: connection.execution_platform,
        }
    }
}

impl LazyDaemonConnection {
    /// Returns the connected daemon, connecting on the first attempt that reaches it and
    /// keeping it for every later call. Within the retry window after a failed attempt it
    /// reports that failure without connecting again.
    async fn connected(
        &self,
        config: &DockerRuntimeConfig,
    ) -> Result<&ConnectedDaemon, RuntimeBackendError> {
        self.daemon
            .get_or_try_init(|| async {
                if let Some(cause) = self.recent_failure() {
                    return Err(daemon_unreachable(cause));
                }
                match self.connector.connect().await {
                    Ok(connection) => {
                        *self
                            .last_failure
                            .lock()
                            .expect("Docker connection failure lock") = None;
                        Ok(ConnectedDaemon::new(connection, config, None))
                    }
                    Err(error) => {
                        let cause = connect_cause(error);
                        *self
                            .last_failure
                            .lock()
                            .expect("Docker connection failure lock") = Some(ConnectFailure {
                            at: self.clock.now(),
                            cause: Arc::clone(&cause),
                        });
                        Err(daemon_unreachable(cause))
                    }
                }
            })
            .await
    }

    /// The last failed attempt's error while its retry window is still open.
    fn recent_failure(&self) -> Option<ConnectCause> {
        self.last_failure
            .lock()
            .expect("Docker connection failure lock")
            .as_ref()
            .filter(|failure| {
                self.clock.now().saturating_duration_since(failure.at) < self.retry_interval
            })
            .map(|failure| Arc::clone(&failure.cause))
    }
}

fn daemon_unreachable(cause: ConnectCause) -> RuntimeBackendError {
    RuntimeBackendError::Docker(anyhow::Error::new(DaemonUnreachable(cause)))
}

/// The cause of a failed connection. A Docker failure gives its own cause, so the outage
/// doesn't name the Docker runtime twice.
fn connect_cause(error: RuntimeBackendError) -> ConnectCause {
    match error {
        RuntimeBackendError::Docker(cause) => {
            Arc::from(Box::<dyn std::error::Error + Send + Sync>::from(cause))
        }
        other => Arc::new(other),
    }
}

/// Removes the folder one storage key names under the backend's data root; it needs no daemon.
/// Whether the storage folder of one owner key exists on the host.
fn storage_folder_exists(
    config: &DockerRuntimeConfig,
    storage: &WorkloadStorageKey,
) -> Result<bool, RuntimeBackendError> {
    match std::fs::symlink_metadata(storage_key_path(config, storage)?) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(RuntimeBackendError::docker_with_source(
            "Workload storage existence check failed",
            error,
        )),
    }
}

async fn remove_storage_folder(
    config: &DockerRuntimeConfig,
    storage: &WorkloadStorageKey,
) -> Result<(), RuntimeBackendError> {
    let path = storage_key_path(config, storage)?;
    remove_folder_tree(&path).await.map_err(|error| {
        RuntimeBackendError::Docker(error.context("Workload storage removal failed"))
    })
}

impl<C> DockerAdapter<C> {
    #[cfg(test)]
    pub(super) fn new(client: C, config: DockerRuntimeConfig) -> Self {
        Self::new_with_node(client, config, None)
    }

    pub(super) fn new_with_node(
        client: C,
        config: DockerRuntimeConfig,
        managed_node_id: Option<SiteNodeId>,
    ) -> Self {
        Self {
            client,
            config,
            managed_node_id,
            known: Mutex::new(BTreeMap::new()),
            main_processes: Mutex::new(BTreeMap::new()),
            network_creation: tokio::sync::Mutex::new(()),
            groups: std::sync::OnceLock::new(),
            host_resolver: Arc::new(SystemHostResolver),
        }
    }

    #[cfg(test)]
    pub(super) fn with_host_resolver(mut self, host_resolver: Arc<dyn HostResolver>) -> Self {
        self.host_resolver = host_resolver;
        self
    }
}

impl<C: DockerClient> RuntimeBackend for DockerAdapter<C> {
    fn backend_id(&self) -> RuntimeBackendId {
        RuntimeBackendId(BACKEND_ID.to_owned())
    }

    fn supports_host_shared_ipc(&self) -> bool {
        true
    }

    fn discover_workloads<'a>(&'a self) -> RuntimeFuture<'a, Vec<WorkloadObservation>> {
        Box::pin(async move {
            let containers = self
                .client
                .list_managed_containers()
                .await
                .map_err(|error| {
                    RuntimeBackendError::docker_with_source(
                        "Docker owned-container discovery failed",
                        error,
                    )
                })?;
            let mut discovered = BTreeMap::new();
            let mut correlations = BTreeMap::<String, String>::new();
            for container in containers {
                let Some(mut known) =
                    container.classify_owned(&self.config, RuntimeBackend::backend_id(self))?
                else {
                    continue;
                };
                known.managed_node_id.clone_from(&self.managed_node_id);
                let workload_id = known.identity.workload_id.0.clone();
                if discovered
                    .insert(workload_id.clone(), known.clone())
                    .is_some()
                {
                    return Err(RuntimeBackendError::invalid_launch(format!(
                        "Docker ownership state contains duplicate workload {workload_id}"
                    )));
                }
                if let Some(previous) = correlations.insert(
                    known.identity.correlation.owner_id.clone(),
                    workload_id.clone(),
                ) {
                    return Err(RuntimeBackendError::invalid_launch(format!(
                        "Docker ownership state contains duplicate workload correlation {} in workloads {previous} and {workload_id}",
                        known.identity.correlation.owner_id
                    )));
                }
            }
            let workload_ids = {
                let mut registry = self.known.lock().expect("Docker workload registry");
                for (id, previous) in registry.iter() {
                    if let Some(current) = discovered.get_mut(id)
                        && current.container_id == previous.container_id
                        && current.identity == previous.identity
                        && current.launch_fingerprint == previous.launch_fingerprint
                    {
                        // Development has no adapter-wide node. Only the original launch
                        // supplies it; inspection still resolves the live process afresh.
                        if current.managed_node_id.is_none() {
                            current
                                .managed_node_id
                                .clone_from(&previous.managed_node_id);
                        }
                    } else {
                        self.main_processes
                            .lock()
                            .expect("Docker container main processes")
                            .remove(&previous.container_id);
                    }
                }
                *registry = discovered;
                registry.keys().cloned().collect::<Vec<_>>()
            };
            if workload_ids.is_empty() {
                return Ok(Vec::new());
            }
            let network_id = self.usable_workload_network_id().await?;
            let mut observations = Vec::with_capacity(workload_ids.len());
            for workload_id in workload_ids {
                observations.push(
                    self.inspect_known_workload_on(&WorkloadId(workload_id), network_id.as_deref())
                        .await?,
                );
            }
            Ok(observations)
        })
    }

    fn create_workload<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        self.create_workload_observed(workload, None)
    }

    fn create_workload_observed<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
        mut observer: Option<&'a mut dyn WorkloadStartObserver>,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(async move {
            let observation = self
                .create_stopped_workload(workload, &mut observer)
                .await?;
            match observation {
                WorkloadObservation::Stopped {
                    workload: observed, ..
                } => match self
                    .start_retained_container(&observed.workload_id, &mut observer)
                    .await
                {
                    Ok(started) => Ok(started),
                    Err(error) => {
                        self.discard_unstarted_workload(&observed.workload_id).await;
                        Err(error)
                    }
                },
                observation => Ok(observation),
            }
        })
    }

    fn start_workload<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        self.start_workload_observed(workload_id, None)
    }

    fn start_workload_observed<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
        mut observer: Option<&'a mut dyn WorkloadStartObserver>,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(async move {
            self.start_retained_container(workload_id, &mut observer)
                .await
        })
    }

    fn inspect_workload<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(self.inspect_known_workload(workload_id))
    }

    fn observe_process_memory<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, ProcessMemoryObservation> {
        Box::pin(self.process_memory(workload_id, cgroup_memory::container_held_bytes))
    }

    fn stop_workload<'a>(&'a self, workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        Box::pin(async move {
            let known = self.live_known_workload(workload_id).await?;
            self.client
                .stop_container(&known.container_id)
                .await
                .or_else(|error| {
                    if error.is_not_found() {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
                .map_err(|error| {
                    RuntimeBackendError::docker_with_source(
                        format!(
                            "Docker container stop failed for workload {}",
                            known.container_id
                        ),
                        error,
                    )
                })
        })
    }

    fn read_workload_logs<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
        query: &'a RuntimeWorkloadLogQuery,
    ) -> RuntimeLogFuture<'a, RuntimeLogHistory> {
        Box::pin(self.read_logs(workload_id, query))
    }

    fn follow_workload_logs<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
        query: RuntimeWorkloadLogFollowQuery,
    ) -> RuntimeLogFuture<'a, RuntimeLogStream> {
        Box::pin(self.follow_logs(workload_id, query))
    }

    fn read_workload_logs_by_correlation<'a>(
        &'a self,
        correlation: &'a WorkloadCorrelation,
        query: &'a RuntimeWorkloadLogQuery,
    ) -> RuntimeLogFuture<'a, RuntimeLogHistory> {
        Box::pin(async move {
            let workload_id = self.workload_id_for_correlation(correlation)?;
            self.read_logs(&workload_id, query).await
        })
    }

    fn follow_workload_logs_by_correlation<'a>(
        &'a self,
        correlation: &'a WorkloadCorrelation,
        query: RuntimeWorkloadLogFollowQuery,
    ) -> RuntimeLogFuture<'a, RuntimeLogStream> {
        Box::pin(async move {
            let workload_id = self.workload_id_for_correlation(correlation)?;
            self.follow_logs(&workload_id, query).await
        })
    }

    fn remove_workload<'a>(&'a self, workload_id: &'a WorkloadId) -> RuntimeFuture<'a, ()> {
        Box::pin(async move {
            let known = self.live_known_workload(workload_id).await?;
            if let Err(error) = self.client.remove_container(&known.container_id).await
                && !error.is_not_found()
            {
                return Err(RuntimeBackendError::docker_with_source(
                    format!(
                        "Docker container removal failed for workload {}",
                        known.container_id
                    ),
                    error,
                ));
            }
            // The workload stays known until Docker confirms its container is gone, so an
            // inspection after the removal still has a container to ask about.
            Ok(())
        })
    }

    fn remove_storage<'a>(&'a self, storage: &'a WorkloadStorageKey) -> RuntimeFuture<'a, ()> {
        Box::pin(remove_storage_folder(&self.config, storage))
    }
}

impl<C: DockerClient> DockerAdapter<C> {
    async fn create_stopped_workload(
        &self,
        workload: &WorkloadLaunch,
        observer: &mut Option<&mut dyn WorkloadStartObserver>,
    ) -> Result<WorkloadObservation, RuntimeBackendError> {
        let prepared = PreparedWorkload::from_launch(
            workload,
            &self.config,
            RuntimeBackend::backend_id(self),
        )?;
        if self
            .known
            .lock()
            .expect("Docker workload registry")
            .contains_key(&prepared.request.name)
        {
            let observation = self
                .inspect_known_workload(&prepared.identity.workload_id)
                .await?;
            if !matches!(observation, WorkloadObservation::Absent(_)) {
                return Ok(observation);
            }
        }
        if self
            .client
            .container_exists(&prepared.request.name)
            .await
            .map_err(|error| {
                RuntimeBackendError::docker_with_source(
                    format!(
                        "Docker container name preflight failed for workload {}",
                        prepared.request.name
                    ),
                    error,
                )
            })?
        {
            return Err(RuntimeBackendError::invalid_launch(format!(
                "Docker workload name {} is already in use by an unowned container",
                prepared.request.name
            )));
        }
        materialize_storage_observed(
            &self.config,
            workload.spec.storage.iter().map(Into::into),
            observer,
        )?;
        self.ensure_workload_network().await?;
        let container_id = self
            .client
            .create_container(&prepared.request)
            .await
            .map_err(|error| {
                RuntimeBackendError::docker_with_source(
                    format!(
                        "Docker container creation failed for workload {}",
                        prepared.request.name
                    ),
                    error,
                )
            })?;
        self.known.lock().expect("Docker workload registry").insert(
            prepared.request.name.clone(),
            KnownWorkload {
                container_id,
                identity: prepared.identity.clone(),
                ports: prepared.request.ports,
                launch_fingerprint: workload.exact_intent_fingerprint(),
                managed_node_id: Some(prepared.managed_node_id),
            },
        );
        Ok(WorkloadObservation::stopped(prepared.identity))
    }

    /// Validates the retained mounts and starts the workload's container.
    async fn start_retained_container(
        &self,
        workload_id: &WorkloadId,
        observer: &mut Option<&mut dyn WorkloadStartObserver>,
    ) -> Result<WorkloadObservation, RuntimeBackendError> {
        let known = self.live_known_workload(workload_id).await?;
        let inspection = self
            .client
            .inspect_container(&known.container_id)
            .await
            .map_err(|error| {
                RuntimeBackendError::docker_with_source(
                    format!(
                        "Docker container mount inspection failed for workload {}",
                        known.container_id
                    ),
                    error,
                )
            })?;
        let network_id = self.usable_workload_network_id().await?;
        if !runs_on_network(
            &inspection,
            &self.workload_network_request().name,
            network_id.as_deref(),
        ) {
            return Err(RuntimeBackendError::invalid_launch(format!(
                "Docker workload {} is not on its site's workload network and must be replaced",
                workload_id.0
            )));
        }
        materialize_storage_observed(
            &self.config,
            retained_storage_folders(&self.config, &inspection.bind_sources)?,
            observer,
        )?;
        if !inspection.running
            && let Some(observer) = observer
        {
            observer.before_start();
        }
        self.client
            .start_container(&known.container_id)
            .await
            .map_err(|error| {
                RuntimeBackendError::docker_with_source(
                    format!(
                        "Docker container start failed for workload {}",
                        known.container_id
                    ),
                    error,
                )
            })?;
        self.inspect_known_workload_on(workload_id, network_id.as_deref())
            .await
    }

    /// Removes a created workload that failed to start, so a failed launch leaves no container. One
    /// that can't be removed, such as one whose start took effect after all, stays known and is
    /// recovered like any other.
    async fn discard_unstarted_workload(&self, workload_id: &WorkloadId) {
        let removal = async {
            RuntimeBackend::remove_workload(self, workload_id).await?;
            self.inspect_known_workload(workload_id).await
        };
        if let Err(error) = removal.await {
            warn!(
                event_kind = "docker_unstarted_workload_kept",
                workload_id = %workload_id.0,
                error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                "Docker workload that failed to start could not be removed"
            );
        }
    }

    #[cfg(test)]
    async fn ensure_development_namespace_empty(&self) -> Result<(), RuntimeBackendError> {
        if self.development_namespace_evidence_count().await? != 0 {
            return Err(RuntimeBackendError::invalid_launch(
                "Docker runtime rejected existing ownership evidence in the reserved development namespace",
            ));
        }
        Ok(())
    }

    async fn development_namespace_evidence_count(&self) -> Result<usize, RuntimeBackendError> {
        self.client
            .list_site_containers(&self.config.site_id)
            .await
            .map(|containers| containers.len())
            .map_err(|error| {
                RuntimeBackendError::docker_with_source(
                    "Docker reserved development namespace inspection failed",
                    error,
                )
            })
    }

    fn workload_id_for_correlation(
        &self,
        correlation: &WorkloadCorrelation,
    ) -> Result<WorkloadId, RuntimeBackendError> {
        let matches = self
            .known
            .lock()
            .expect("Docker workload registry")
            .values()
            .filter(|known| known.identity.correlation == *correlation)
            .map(|known| known.identity.workload_id.clone())
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [workload_id] => Ok(workload_id.clone()),
            [] => Err(RuntimeBackendError::workload_not_created()),
            _ => Err(RuntimeBackendError::invalid_launch(
                "Docker has ambiguous correlated workloads",
            )),
        }
    }

    async fn inspect_development_process(
        &self,
        workload_id: &WorkloadId,
    ) -> Result<DockerDevelopmentProcess, RuntimeBackendError> {
        let known = self.live_known_workload(workload_id).await?;
        let inspection = self
            .client
            .inspect_container(&known.container_id)
            .await
            .map_err(|error| {
                RuntimeBackendError::docker_with_source(
                    format!(
                        "Docker container inspection failed for workload {}",
                        known.container_id
                    ),
                    error,
                )
            })?;
        if inspection.running && inspection.process_id.is_none() {
            return Err(RuntimeBackendError::invalid_launch(
                "Docker development workload has no running process identity",
            ));
        }
        let loopback_endpoints = if inspection.running {
            loopback_endpoints(&known, &inspection)?
        } else {
            Vec::new()
        };
        Ok(DockerDevelopmentProcess {
            container_id: known.container_id,
            process_id: inspection.process_id,
            launch_fingerprint: known.launch_fingerprint,
            loopback_endpoints,
        })
    }

    /// Measures a workload container's host memory: its control group's charge less page cache,
    /// read with `read_group` from the group files of the container's main process. Process memory
    /// stays with node attribution, which reads the accelerator process rows.
    async fn process_memory(
        &self,
        workload_id: &WorkloadId,
        read_group: fn(&str, &HostProcessIdentity) -> anyhow::Result<u64>,
    ) -> Result<ProcessMemoryObservation, RuntimeBackendError> {
        if let Some(observation) = self.main_process_memory(workload_id, read_group).await {
            return Ok(observation);
        }
        let known = self.live_known_workload(workload_id).await?;
        let inspection = self
            .client
            .inspect_container(&known.container_id)
            .await
            .map_err(|error| {
                RuntimeBackendError::docker_with_source(
                    format!(
                        "Docker container inspect failed for workload {}",
                        known.container_id
                    ),
                    error,
                )
            })?;
        let process = known
            .managed_node_id
            .filter(|_| inspection.running)
            .zip(inspection.process_id)
            .and_then(|(node, process_id)| container_host_process(node, process_id));
        let host = if inspection.running {
            self.container_host_memory(&known.container_id, process.as_ref(), read_group)
                .await
        } else {
            HostMemory::Unavailable(ProcessMemoryUnavailable::NotRunning)
        };
        let mut main_processes = self
            .main_processes
            .lock()
            .expect("Docker container main processes");
        match (&host, &process) {
            (HostMemory::LocalControlGroup { .. }, Some(process)) => {
                main_processes.insert(known.container_id.clone(), process.clone());
            }
            _ => {
                main_processes.remove(&known.container_id);
            }
        }
        drop(main_processes);
        Ok(ProcessMemoryObservation {
            observed_at: real_time::wall_now(),
            memory: ProcessMemory::NotReported,
            host,
            process,
        })
    }

    /// Reads a container's memory from its control group alone when its main process is the one
    /// an earlier read found and still lives, so frequent reads cost a few file reads and no
    /// Engine request. `None` when the process changed or the group can't be read, which the
    /// Engine then answers.
    async fn main_process_memory(
        &self,
        workload_id: &WorkloadId,
        read_group: fn(&str, &HostProcessIdentity) -> anyhow::Result<u64>,
    ) -> Option<ProcessMemoryObservation> {
        let known = self.known_workload(workload_id).ok()?;
        let container_id = known.container_id;
        let process = self
            .main_processes
            .lock()
            .expect("Docker container main processes")
            .get(&container_id)
            .filter(|process| Some(&process.managed_node_id) == known.managed_node_id.as_ref())
            .cloned()?;
        let (process, container_id, bytes) = tokio::task::spawn_blocking(move || {
            let bytes = read_group(&container_id, &process).ok()?;
            Some((process, container_id, bytes))
        })
        .await
        .ok()??;
        Some(ProcessMemoryObservation {
            observed_at: real_time::wall_now(),
            memory: ProcessMemory::NotReported,
            host: HostMemory::LocalControlGroup {
                bytes,
                container_id,
            },
            process: Some(process),
        })
    }

    /// Reads a running container's held memory from its control group files, which cost a few
    /// file reads, falling back to the Engine's statistics when no host process names the group,
    /// as under Docker Desktop, or its files can't be read.
    async fn container_host_memory(
        &self,
        container_id: &str,
        process: Option<&HostProcessIdentity>,
        read_group: fn(&str, &HostProcessIdentity) -> anyhow::Result<u64>,
    ) -> HostMemory {
        if let Some(process) = process {
            let process_id = process.process_id;
            let root = process.clone();
            let id = container_id.to_owned();
            match tokio::task::spawn_blocking(move || read_group(&id, &root)).await {
                Ok(Ok(bytes)) => {
                    return HostMemory::LocalControlGroup {
                        bytes,
                        container_id: container_id.to_owned(),
                    };
                }
                Ok(Err(error)) => debug!(
                    event_kind = "docker_container_group_memory_unreadable",
                    container_id,
                    process_id,
                    error = %format!("{error:#}"),
                    "container control group memory unreadable; asking the Docker Engine"
                ),
                Err(error) => debug!(
                    event_kind = "docker_container_group_memory_unreadable",
                    container_id,
                    process_id,
                    error = %error,
                    "container control group memory read failed; asking the Docker Engine"
                ),
            }
        }
        // The inspection still supplies a process identity. Engine statistics alone do not
        // establish its local memory group.
        let stats = match self.client.container_stats(container_id).await {
            Ok(stats) => stats,
            Err(error) => {
                return HostMemory::Unavailable(ProcessMemoryUnavailable::Read(
                    anyhow::Error::new(error).context("read the container's Docker Engine stats"),
                ));
            }
        };
        // The Engine answers a container that stopped meanwhile with empty statistics.
        let Some(charged) = stats.memory_usage_bytes else {
            return HostMemory::Unavailable(ProcessMemoryUnavailable::NotRunning);
        };
        match cgroup_memory::held_bytes(charged, &stats.memory_stat) {
            Ok(bytes) => HostMemory::ControlGroup { bytes },
            Err(error) => HostMemory::Unavailable(ProcessMemoryUnavailable::Read(
                error.context("derive held memory from the container's Docker Engine stats"),
            )),
        }
    }

    /// Asks Docker about a known workload. It is absent, and no longer known, only once Docker
    /// answers that its container doesn't exist; an unknown workload is an error.
    async fn inspect_known_workload(
        &self,
        workload_id: &WorkloadId,
    ) -> Result<WorkloadObservation, RuntimeBackendError> {
        let network_id = self.usable_workload_network_id().await?;
        self.inspect_known_workload_on(workload_id, network_id.as_deref())
            .await
    }

    /// Observes a known workload, which is usable only on the workload network `network_id`.
    async fn inspect_known_workload_on(
        &self,
        workload_id: &WorkloadId,
        network_id: Option<&str>,
    ) -> Result<WorkloadObservation, RuntimeBackendError> {
        let known = self.known_workload(workload_id)?;
        match self
            .client
            .inspect_owned_container(&known.container_id)
            .await
        {
            Ok(container) => self.verify_ownership(&known, &container)?,
            Err(error) if error.is_not_found() => {
                self.forget_workload(workload_id);
                return Ok(WorkloadObservation::Absent(known.identity));
            }
            Err(error) => return Err(ownership_inspection_failed(&known, error)),
        }
        let inspection = match self.client.inspect_container(&known.container_id).await {
            Ok(inspection) => inspection,
            Err(error) if error.is_not_found() => {
                self.forget_workload(workload_id);
                return Ok(WorkloadObservation::Absent(known.identity));
            }
            Err(error) => {
                return Err(RuntimeBackendError::docker_with_source(
                    format!(
                        "Docker container inspection failed for workload {}",
                        known.container_id
                    ),
                    error,
                ));
            }
        };
        let usable = runs_on_network(
            &inspection,
            &self.workload_network_request().name,
            network_id,
        );
        if !inspection.running {
            return Ok(if usable {
                WorkloadObservation::Stopped {
                    workload: known.identity,
                    exit_status: inspection.exit_status,
                    out_of_memory_killed: inspection.out_of_memory_killed,
                    exited_at: inspection.exited_at,
                }
            } else {
                WorkloadObservation::Unusable {
                    workload: known.identity,
                    exit: Some(dotcore_runtime::WorkloadExit {
                        exit_status: inspection.exit_status,
                        out_of_memory_killed: inspection.out_of_memory_killed,
                        exited_at: inspection.exited_at,
                    }),
                }
            });
        }
        let host_process = known.managed_node_id.clone().and_then(|managed_node_id| {
            inspection
                .process_id
                .and_then(|process_id| container_host_process(managed_node_id, process_id))
        });
        if !usable {
            return Ok(WorkloadObservation::Unusable {
                workload: ObservedWorkload {
                    host_process,
                    ..known.identity
                },
                exit: None,
            });
        }
        let loopback_endpoints = loopback_endpoints(&known, &inspection)?;
        let mut identity = known.identity;
        identity.loopback_endpoints = loopback_endpoints;
        identity.services = identity
            .loopback_endpoints
            .iter()
            .cloned()
            .map(|endpoint| {
                WorkloadServiceBinding::loopback(
                    identity.workload_id.0.clone(),
                    endpoint.port_name.clone(),
                    u64::from(endpoint.host_port),
                    endpoint,
                )
            })
            .collect();
        identity.host_process = host_process;
        Ok(WorkloadObservation::Running(identity))
    }

    fn known_workload(
        &self,
        workload_id: &WorkloadId,
    ) -> Result<KnownWorkload, RuntimeBackendError> {
        self.known
            .lock()
            .expect("Docker workload registry")
            .get(&workload_id.0)
            .cloned()
            .ok_or_else(|| {
                RuntimeBackendError::invalid_launch(format!(
                    "Docker workload {} is unknown",
                    workload_id.0
                ))
            })
    }

    pub(super) async fn live_known_workload(
        &self,
        workload_id: &WorkloadId,
    ) -> Result<KnownWorkload, RuntimeBackendError> {
        let known = self.known_workload(workload_id)?;
        let container = self
            .client
            .inspect_owned_container(&known.container_id)
            .await
            .map_err(|error| ownership_inspection_failed(&known, error))?;
        self.verify_ownership(&known, &container)?;
        Ok(known)
    }

    /// Fails unless the container still carries the ownership evidence the workload is known by.
    fn verify_ownership(
        &self,
        known: &KnownWorkload,
        container: &DockerContainer,
    ) -> Result<(), RuntimeBackendError> {
        let workload_id = &known.identity.workload_id;
        let live = container
            .classify_owned(&self.config, RuntimeBackend::backend_id(self))?
            .ok_or_else(|| {
                RuntimeBackendError::invalid_launch(format!(
                    "Docker workload {} no longer has local Dotcore ownership labels",
                    workload_id.0
                ))
            })?;
        if live.container_id != known.container_id
            || live.identity.workload_id != known.identity.workload_id
            || live.identity.correlation != known.identity.correlation
            || live.identity.backend_id != known.identity.backend_id
            || live.ports != known.ports
        {
            return Err(RuntimeBackendError::invalid_launch(format!(
                "Docker workload {} ownership changed after discovery",
                workload_id.0
            )));
        }
        Ok(())
    }

    fn forget_workload(&self, workload_id: &WorkloadId) {
        let known = self
            .known
            .lock()
            .expect("Docker workload registry")
            .remove(&workload_id.0);
        if let Some(known) = known {
            self.main_processes
                .lock()
                .expect("Docker container main processes")
                .remove(&known.container_id);
        }
    }
}

fn ownership_inspection_failed(known: &KnownWorkload, error: ClientError) -> RuntimeBackendError {
    RuntimeBackendError::docker_with_source(
        format!(
            "Docker container ownership inspection failed for workload {}",
            known.container_id
        ),
        error,
    )
}

fn loopback_endpoints(
    known: &KnownWorkload,
    inspection: &super::client::ContainerInspection,
) -> Result<Vec<LoopbackEndpoint>, RuntimeBackendError> {
    known
        .ports
        .iter()
        .map(|port| {
            let host_port = inspection
                .host_ports
                .get(&port.container_port)
                .copied()
                .ok_or_else(|| {
                    RuntimeBackendError::invalid_launch(format!(
                        "Docker workload {} has no loopback port mapping for declared port {}",
                        known.container_id, port.name
                    ))
                })?;
            if host_port == 0 {
                return Err(RuntimeBackendError::invalid_launch(format!(
                    "Docker workload {} has invalid zero loopback host port for declared port {}",
                    known.container_id, port.name
                )));
            }
            Ok(LoopbackEndpoint {
                port_name: port.name.clone(),
                host_port,
            })
        })
        .collect()
}

/// Returns the host identity of a running container's main process, or `None` when it is
/// unavailable.
///
/// On macOS, Docker runs containers in a Linux virtual machine, so a container PID names a process
/// of that machine rather than of the Mac host and must never be read from the host table.
pub(super) fn container_host_process(
    managed_node_id: SiteNodeId,
    process_id: u32,
) -> Option<dotcore_domain::host_process::HostProcessIdentity> {
    if cfg!(target_os = "macos") {
        return None;
    }
    dotcore_host_process::start_token(process_id)
        .ok()
        .flatten()
        .map(
            |process_start_token| dotcore_domain::host_process::HostProcessIdentity {
                managed_node_id,
                process_id,
                process_start_token,
            },
        )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerDevelopmentProcess {
    pub container_id: String,
    pub process_id: Option<u32>,
    pub launch_fingerprint: String,
    pub loopback_endpoints: Vec<LoopbackEndpoint>,
}

#[derive(Clone)]
pub(super) struct KnownWorkload {
    pub(super) container_id: String,
    pub(super) identity: ObservedWorkload,
    pub(super) ports: Vec<DockerPort>,
    pub(super) launch_fingerprint: String,
    pub(super) managed_node_id: Option<SiteNodeId>,
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        error::Error,
        future::ready,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    use anyhow::anyhow;
    use dotcore_domain::{clock::VirtualClock, timing::Timing};
    use dotcore_runtime::{
        RuntimeLogQuery, RuntimeLogSource, RuntimeWorkloadLogQuery, WorkloadArtifactBinding,
        WorkloadCorrelation, WorkloadExecutable, WorkloadExecutableArtifact, WorkloadPort,
        WorkloadSpec, WorkloadValue,
    };

    use super::super::{
        client::{
            ContainerInspection, DockerContainerStats, DockerLogOutput, DockerLogRequest,
            DockerLogStream, DockerNetwork,
        },
        ownership::{
            LABEL_CORRELATION, LABEL_EXECUTION_TARGET, LABEL_GENERATION, LABEL_LAUNCH_FINGERPRINT,
            LABEL_MANAGED, LABEL_PORTS, LABEL_SCHEMA, LABEL_SITE, LABEL_WORKLOAD, OWNERSHIP_SCHEMA,
        },
        request::{DockerCreateRequest, DockerNetworkRequest},
    };
    use super::*;

    #[test]
    fn runtime_owns_lifecycle_and_never_pulls_images() {
        let runtime_source = include_str!("adapter.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("Docker runtime production source");

        assert!(!runtime_source.contains("fn pull("));
        assert!(!runtime_source.contains("create_image"));
    }

    #[tokio::test]
    async fn storage_removal_deletes_only_the_folder_of_its_key() {
        let directory = tempfile::tempdir_in(dotcore_domain::test_support::canonical_temp_dir())
            .expect("data root");
        let data_root = directory.path().to_path_buf();
        let socket = PlaceholderSocket::new();
        let daemon = Arc::new(ScriptedDaemon::answering_from_attempt(1, &socket));
        let backend = lazy_backend(
            DockerRuntimeConfig {
                application_data_root: data_root.clone(),
                ..config()
            },
            &daemon,
            &Arc::new(VirtualClock::starting_at(UNIX_EPOCH)),
        );
        let group = deployment_data("open-webui-1");
        let removed = data_root.join("deployment/open-webui-1/web-data");
        let kept = [
            data_root.join("deployment/open-webui-2/web-data"),
            data_root.join("application/open-webui-1/web-data"),
        ];
        for folder in kept.iter().chain([&removed]) {
            std::fs::create_dir_all(folder).expect("data folder");
        }

        assert!(
            WorkloadGroupBackend::storage_exists(&backend, &group)
                .await
                .expect("probe")
        );
        RuntimeBackend::remove_storage(&backend, &group)
            .await
            .expect("data removal");

        assert!(!data_root.join("deployment/open-webui-1").exists());
        assert!(
            !WorkloadGroupBackend::storage_exists(&backend, &group)
                .await
                .expect("probe")
        );
        for folder in kept {
            assert!(folder.is_dir(), "{}", folder.display());
        }
    }

    #[tokio::test]
    async fn storage_removal_and_a_workload_storage_check_need_no_daemon_and_a_group_check_reports_the_outage()
     {
        let directory = tempfile::tempdir_in(dotcore_domain::test_support::canonical_temp_dir())
            .expect("data root");
        let data_root = directory.path().to_path_buf();
        let daemon = Arc::new(ScriptedDaemon::unreachable());
        let backend = lazy_backend(
            DockerRuntimeConfig {
                application_data_root: data_root.clone(),
                ..config()
            },
            &daemon,
            &Arc::new(VirtualClock::starting_at(UNIX_EPOCH)),
        );
        let group = deployment_data("open-webui-1");
        let data = data_root.join("deployment/open-webui-1/web-data");
        std::fs::create_dir_all(&data).expect("data folder");

        WorkloadGroupBackend::remove_storage(&backend, &group)
            .await
            .expect("data removal while the daemon is down");
        assert!(!data_root.join("deployment/open-webui-1").exists());
        assert_eq!(daemon.attempts(), 0, "removal never reaches the daemon");

        let error = WorkloadGroupBackend::storage_exists(&backend, &group)
            .await
            .expect_err("existence can't be answered while the daemon is down");
        assert_eq!(
            format!("{:#}", anyhow::Error::from(error)),
            UNREACHABLE_CHAIN
        );
        assert_eq!(daemon.attempts(), 1, "the existence check tried the daemon");

        // A workload's storage check answers from the folders alone.
        std::fs::create_dir_all(&data).expect("data folder");
        assert!(
            RuntimeBackend::storage_exists(&backend, &group)
                .await
                .expect("existence without the daemon")
        );
        assert!(
            !RuntimeBackend::storage_exists(&backend, &deployment_data("open-webui-2"))
                .await
                .expect("absence without the daemon")
        );
        assert_eq!(
            daemon.attempts(),
            1,
            "the workload check never reaches the daemon"
        );
    }

    #[tokio::test]
    async fn a_lazy_backend_opens_without_its_daemon_and_reports_the_outage_on_calls() {
        let daemon = Arc::new(ScriptedDaemon::unreachable());
        let backend = lazy_backend(
            config(),
            &daemon,
            &Arc::new(VirtualClock::starting_at(UNIX_EPOCH)),
        );
        assert_eq!(
            daemon.attempts(),
            0,
            "opening the backend reaches no daemon"
        );
        assert_eq!(WorkloadGroupBackend::backend_id(&backend).0, BACKEND_ID);

        let error = backend
            .ensure_workload_group_absent(&group_id(), "deployment-one")
            .await
            .expect_err("an unreachable daemon reports its outage");
        assert_eq!(
            format!("{:#}", anyhow::Error::from(error)),
            UNREACHABLE_CHAIN
        );
        assert_eq!(daemon.attempts(), 1, "the call tried the daemon");
    }

    #[tokio::test]
    async fn a_lazy_backend_serves_once_its_daemon_answers_and_keeps_the_connection() {
        let clock = Arc::new(VirtualClock::starting_at(UNIX_EPOCH));
        let socket = PlaceholderSocket::new();
        let daemon = Arc::new(ScriptedDaemon::answering_from_attempt(2, &socket));
        let backend = lazy_backend(config(), &daemon, &clock);

        WorkloadGroupBackend::execution_platform(&backend, "test-target")
            .await
            .expect_err("the backend is unavailable while the daemon is down");
        clock.advance(Timing::test().application.docker_reconnect_interval);
        assert_eq!(
            WorkloadGroupBackend::execution_platform(&backend, "test-target")
                .await
                .expect("the backend recovered with its daemon"),
            ExecutionPlatform::linux_arm64()
        );
        assert_eq!(daemon.attempts(), 2, "one reconnect served again");

        clock.advance(Timing::test().application.docker_reconnect_interval);
        assert_eq!(
            WorkloadGroupBackend::execution_platform(&backend, "test-target")
                .await
                .expect("the recovered connection is kept"),
            ExecutionPlatform::linux_arm64()
        );
        assert_eq!(
            daemon.attempts(),
            2,
            "a connected backend stops reopening its connection"
        );
    }

    #[tokio::test]
    async fn calls_within_the_retry_window_fail_fast_and_a_call_after_it_reconnects() {
        let clock = Arc::new(VirtualClock::starting_at(UNIX_EPOCH));
        let interval = Timing::test().application.docker_reconnect_interval;
        let socket = PlaceholderSocket::new();
        let daemon = Arc::new(ScriptedDaemon::answering_from_attempt(3, &socket));
        let backend = lazy_backend(config(), &daemon, &clock);

        let first = backend
            .ensure_workload_group_absent(&group_id(), "deployment-one")
            .await
            .expect_err("the first call reaches the outage");
        assert_eq!(
            format!("{:#}", anyhow::Error::from(first)),
            UNREACHABLE_CHAIN
        );
        assert_eq!(daemon.attempts(), 1);

        // Within the window, calls report the same outage without reconnecting.
        clock.advance(interval - Duration::from_millis(1));
        for _ in 0..3 {
            let error = backend
                .ensure_workload_group_absent(&group_id(), "deployment-one")
                .await
                .expect_err("the outage is reported inside the retry window");
            assert_eq!(
                format!("{:#}", anyhow::Error::from(error)),
                UNREACHABLE_CHAIN
            );
        }
        assert_eq!(
            daemon.attempts(),
            1,
            "calls inside the window do not reconnect"
        );

        // After the window, one call reconnects; it fails again and opens a new window.
        clock.advance(Duration::from_millis(1));
        WorkloadGroupBackend::execution_platform(&backend, "test-target")
            .await
            .expect_err("the daemon is still down");
        assert_eq!(daemon.attempts(), 2);
        WorkloadGroupBackend::execution_platform(&backend, "test-target")
            .await
            .expect_err("a failed reconnect opens a new window");
        assert_eq!(daemon.attempts(), 2);

        // After the next window the daemon answers and the backend serves again.
        clock.advance(interval);
        assert_eq!(
            WorkloadGroupBackend::execution_platform(&backend, "test-target")
                .await
                .expect("the backend recovered with its daemon"),
            ExecutionPlatform::linux_arm64()
        );
        assert_eq!(daemon.attempts(), 3);
    }

    #[tokio::test]
    async fn discovery_observes_no_groups_while_the_daemon_is_unreachable() {
        let daemon = Arc::new(ScriptedDaemon::unreachable());
        let backend = lazy_backend(
            config(),
            &daemon,
            &Arc::new(VirtualClock::starting_at(UNIX_EPOCH)),
        );

        assert_eq!(
            backend
                .discover_workload_groups()
                .await
                .expect("discovery answers through the outage"),
            Vec::new()
        );
        assert_eq!(daemon.attempts(), 1, "discovery tried the daemon");
        let error = backend
            .ensure_workload_group_absent(&group_id(), "deployment-one")
            .await
            .expect_err("lifecycle calls still report the outage");
        assert_eq!(
            format!("{:#}", anyhow::Error::from(error)),
            UNREACHABLE_CHAIN
        );
    }

    #[tokio::test]
    async fn a_connected_backend_fails_to_open_with_the_daemon_error() {
        let daemon = ScriptedDaemon::unreachable();

        let error = DockerRuntimeBackend::connect(config(), None, &daemon)
            .await
            .err()
            .expect("an unreachable daemon fails a connected backend");

        assert_eq!(
            format!("{:#}", anyhow::Error::from(error)),
            "Docker runtime failure: Docker client connection failed: Docker client connection failed: docker socket is not listening"
        );
        assert_eq!(daemon.attempts(), 1);
    }

    #[tokio::test]
    #[ignore = "hardware: just backend::test-docker"]
    async fn hw_docker_storage_removal_deletes_root_owned_content_and_tolerates_absence() {
        let directory = tempfile::tempdir_in(dotcore_domain::test_support::canonical_temp_dir())
            .expect("data root");
        let data_root = directory.path().join("applications-data");
        let backend = DockerRuntimeBackend::connect(
            DockerRuntimeConfig {
                application_data_root: data_root.clone(),
                ..config()
            },
            None,
            &LocalDockerConnector,
        )
        .await
        .expect("Docker runtime");
        let group = deployment_data("worker-app-1");
        let storage = data_root.join("deployment/worker-app-1/web-data");
        std::fs::create_dir_all(&storage).expect("storage directory");
        let written = std::process::Command::new("docker")
            .args([
                "run",
                "--rm",
                "--network",
                "none",
                "--volume",
                &format!("{}:/data", storage.display()),
                super::super::SITE_DATA_CLEANUP_IMAGE,
                "sh",
                "-c",
                "mkdir /data/private && echo secret > /data/private/file && chmod 700 /data/private",
            ])
            .status()
            .expect("docker run");
        assert!(written.success(), "root-owned content written");
        // Docker Desktop's file sharing maps container-root files to the host user, so only
        // native Linux bind mounts leave content this process cannot delete; elsewhere the
        // attempt would remove the data itself.
        if cfg!(target_os = "linux") {
            assert!(
                std::fs::remove_dir_all(data_root.join("deployment/worker-app-1")).is_err(),
                "this process cannot remove root-owned content itself"
            );
        }

        assert!(
            WorkloadGroupBackend::storage_exists(&backend, &group)
                .await
                .expect("probe")
        );
        RuntimeBackend::remove_storage(&backend, &group)
            .await
            .expect("root-owned data removal");
        assert!(
            !WorkloadGroupBackend::storage_exists(&backend, &group)
                .await
                .expect("probe")
        );
        WorkloadGroupBackend::remove_storage(&backend, &group)
            .await
            .expect("absent data is already removed");
    }

    #[tokio::test]
    #[ignore = "hardware: just backend::test-docker"]
    async fn hw_docker_a_removed_workload_is_confirmed_absent() {
        struct RemoveContainer(String);

        impl Drop for RemoveContainer {
            fn drop(&mut self) {
                let _ = std::process::Command::new("docker")
                    .args(["rm", "--force", &self.0])
                    .output();
            }
        }

        let client = LocalDockerClient::connect()
            .expect("Docker client")
            .negotiate_version()
            .await
            .expect("Docker API version");
        let mut launch = workload();
        launch.spec.required_platform = client.execution_platform().await.expect("platform");
        launch.spec.executable = WorkloadExecutable {
            artifact: WorkloadExecutableArtifact::OciImage(
                super::super::SITE_DATA_CLEANUP_IMAGE.to_owned(),
            ),
            path: "/bin/true".to_owned(),
        };
        launch.spec.artifacts.clear();
        launch.spec.accelerator_device_ids.clear();
        launch.spec.required_accelerator_device_count = 0;
        launch.execution_target.accelerator_device_ids.clear();
        let adapter = DockerAdapter::new(
            client,
            DockerRuntimeConfig {
                site_id: format!("removal-{}", dotcore_domain::test_support::unique_suffix()),
                ..config()
            },
        );
        let _cleanup = RemoveContainer(format!(
            "dotcore_{}_{}_{}",
            adapter.config.site_id,
            launch.correlation.owner_id,
            launch.correlation.reconcile_generation
        ));
        let WorkloadObservation::Stopped { workload, .. } = adapter
            .create_stopped_workload(&launch, &mut None)
            .await
            .expect("create")
        else {
            panic!("created workload must be stopped");
        };

        adapter
            .remove_workload(&workload.workload_id)
            .await
            .expect("remove");

        assert_eq!(
            adapter
                .inspect_workload(&workload.workload_id)
                .await
                .expect("absence confirmation"),
            WorkloadObservation::Absent(workload)
        );
    }

    fn deployment_data(key: &str) -> WorkloadStorageKey {
        WorkloadStorageKey {
            kind: dotcore_runtime::WorkloadStorageKind::Data,
            namespace: "deployment".to_owned(),
            key: key.to_owned(),
        }
    }

    fn config() -> DockerRuntimeConfig {
        DockerRuntimeConfig {
            site_id: "site-one".to_owned(),
            execution_target_id: "test-target".to_owned(),
            approved_mount_root: dotcore_domain::test_support::canonical_temp_dir(),
            application_data_root: dotcore_domain::test_support::canonical_temp_dir(),
            workload_cache_root: dotcore_domain::test_support::canonical_temp_dir(),
            accelerator_transport: DockerAcceleratorTransport::LegacyNvidia,
            source_stream_permits: crate::docker::configuration::DockerLogSourcePermits::new(),
        }
    }

    fn workload() -> WorkloadLaunch {
        WorkloadLaunch {
            correlation: WorkloadCorrelation { owner_id: "deployment-one".to_owned(), reconcile_generation: 1 },
            execution_target: dotcore_runtime::ExecutionTarget { managed_node_id: SiteNodeId::for_test("node-one"), accelerator_device_ids: vec!["0".to_owned()] },
            spec: WorkloadSpec {
                executable: WorkloadExecutable { artifact: WorkloadExecutableArtifact::OciImage("example.test/workload@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()), path: "/bin/server".to_owned() },
                required_platform: dotcore_domain::ExecutionPlatform::linux_amd64(),
                arguments: vec![WorkloadValue::literal("--serve")],
                environment: BTreeMap::from([("EXPLICIT_VALUE".to_owned(), WorkloadValue::literal("value"))]),
                artifacts: vec![WorkloadArtifactBinding { name: "data".to_owned(), source: dotcore_domain::test_support::canonical_temp_dir(), destination: "/var/lib/workload".to_owned(), read_only: true }],
                storage: Vec::new(),
                ports: vec![WorkloadPort { name: "http".to_owned(), container_port: 8080 }],
                accelerator_device_ids: vec!["0".to_owned()],
                required_accelerator_device_count: 1,
                ipc_mode: dotcore_runtime::WorkloadIpcMode::Isolated,
                expected_memory: Default::default(),
            },
        }
    }

    #[tokio::test]
    async fn reserved_development_namespace_rejects_existing_site_owned_evidence() {
        let mutations = Arc::new(Mutex::new(0));
        let adapter = DockerAdapter::new(
            TestDockerClient::with_discovered(mutations.clone(), vec![owned_container()]),
            config(),
        );

        let error = adapter
            .ensure_development_namespace_empty()
            .await
            .expect_err("existing site-owned namespace evidence");

        assert_eq!(
            error.to_string(),
            "Invalid runtime launch: Docker runtime rejected existing ownership evidence in the reserved development namespace"
        );
        assert_eq!(*mutations.lock().expect("mutations"), 0);
    }

    #[tokio::test]
    async fn rejects_transport_identifier_mismatch_before_docker_mutation() {
        for (transport, device_id) in [
            (DockerAcceleratorTransport::Cdi, "0"),
            (DockerAcceleratorTransport::LegacyNvidia, "nvidia.com/gpu=0"),
        ] {
            let mutations = Arc::new(Mutex::new(0));
            let mut config = config();
            config.accelerator_transport = transport;
            let mut workload = workload();
            workload.execution_target.accelerator_device_ids = vec![device_id.to_owned()];
            workload.spec.accelerator_device_ids = vec![device_id.to_owned()];
            let adapter = DockerAdapter::new(TestDockerClient::new(mutations.clone()), config);

            assert!(adapter.create_workload(&workload).await.is_err());
            assert_eq!(*mutations.lock().expect("mutations"), 0);
        }
    }

    #[tokio::test]
    async fn rejects_malformed_transport_identifiers_before_docker_mutation() {
        for (transport, device_id) in [
            (DockerAcceleratorTransport::Cdi, "nvidia.com/gpu"),
            (DockerAcceleratorTransport::Cdi, "gpu=0"),
            (DockerAcceleratorTransport::LegacyNvidia, "-1"),
            (DockerAcceleratorTransport::LegacyNvidia, "gpu0"),
        ] {
            let mutations = Arc::new(Mutex::new(0));
            let mut config = config();
            config.accelerator_transport = transport;
            let mut workload = workload();
            workload.execution_target.accelerator_device_ids = vec![device_id.to_owned()];
            workload.spec.accelerator_device_ids = vec![device_id.to_owned()];
            let adapter = DockerAdapter::new(TestDockerClient::new(mutations.clone()), config);

            assert!(adapter.create_workload(&workload).await.is_err());
            assert_eq!(*mutations.lock().expect("mutations"), 0);
        }
    }

    #[tokio::test]
    async fn accepts_a_tagged_image_at_the_docker_adapter_boundary() {
        let mutations = Arc::new(Mutex::new(0));
        let original = ClientError::InvalidResponse(anyhow!("stop after create boundary"));
        let adapter = DockerAdapter::new(
            TestDockerClient::create_failure(mutations.clone(), original),
            config(),
        );
        let mut workload = workload();
        workload.spec.executable.artifact =
            WorkloadExecutableArtifact::OciImage("example.test/workload:dev".to_owned());

        let error = adapter
            .create_workload(&workload)
            .await
            .expect_err("test client stops at Docker create");

        assert!(matches!(error, RuntimeBackendError::Docker(_)));
        assert_eq!(*mutations.lock().expect("mutations"), 1);
    }

    #[tokio::test]
    async fn validates_launch_before_docker_mutation() {
        let mutations = Arc::new(Mutex::new(0));
        let adapter = DockerAdapter::new(TestDockerClient::new(mutations.clone()), config());
        let mut workload = workload();
        workload.spec.executable.artifact =
            WorkloadExecutableArtifact::OciImage("Example.test/workload:dev".to_owned());

        assert!(adapter.create_workload(&workload).await.is_err());
        assert_eq!(*mutations.lock().expect("mutations"), 0);
    }

    #[tokio::test]
    async fn create_error_keeps_workload_context_and_original_docker_error() {
        let mutations = Arc::new(Mutex::new(0));
        let original = ClientError::InvalidResponse(anyhow!("daemon rejected the image"));
        let adapter = DockerAdapter::new(
            TestDockerClient::create_failure(mutations.clone(), original),
            config(),
        );

        let error = adapter
            .create_workload(&workload())
            .await
            .expect_err("Docker creation should fail");

        assert_eq!(
            error.to_string(),
            "Docker runtime failure: Docker container creation failed for workload dotcore_site-one_deployment-one_1"
        );
        let RuntimeBackendError::Docker(docker_error) = &error else {
            unreachable!("Docker runtime error");
        };
        assert_eq!(
            docker_error.to_string(),
            "Docker container creation failed for workload dotcore_site-one_deployment-one_1"
        );
        let contextual = Error::source(&error).expect("contextual anyhow error");
        assert_eq!(
            contextual.to_string(),
            "Docker container creation failed for workload dotcore_site-one_deployment-one_1"
        );
        assert_eq!(
            contextual
                .source()
                .expect("original Docker client error")
                .to_string(),
            "Invalid Docker Engine response: daemon rejected the image"
        );
        assert!(
            docker_error
                .chain()
                .any(|source| source.is::<ClientError>())
        );
        assert_eq!(*mutations.lock().expect("mutations"), 1);
    }

    #[tokio::test]
    async fn concurrent_first_launches_share_one_network() {
        let client = TestDockerClient::with_networks(Arc::new(Mutex::new(0)), Vec::new());
        let (networks, creations) = (client.networks.clone(), client.network_creations.clone());
        let adapter = DockerAdapter::new(client, config());

        let (first, second) = tokio::join!(
            adapter.ensure_workload_network(),
            adapter.ensure_workload_network()
        );

        first.expect("first launch's network");
        second.expect("second launch's network");
        assert_eq!(creations.load(Ordering::SeqCst), 1);
        assert_eq!(
            *networks.lock().expect("networks"),
            [workload_network()],
            "the created network keeps its containers from reaching each other"
        );
    }

    #[tokio::test]
    async fn a_network_another_creator_made_first_is_used_only_when_it_is_the_expected_one() {
        let mutations = Arc::new(Mutex::new(0));
        let adapter = DockerAdapter::new(
            TestDockerClient {
                another_creator_wins: true,
                live: created_container(),
                ..TestDockerClient::with_networks(mutations.clone(), Vec::new())
            },
            config(),
        );

        adapter
            .create_workload(&workload())
            .await
            .expect("launch on the other creator's network");
        assert_eq!(*mutations.lock().expect("mutations"), 2, "created, started");

        for foreign in [
            DockerNetwork {
                container_traffic: true,
                ..workload_network()
            },
            DockerNetwork {
                labels: BTreeMap::new(),
                ..workload_network()
            },
        ] {
            let mutations = Arc::new(Mutex::new(0));
            let adapter = DockerAdapter::new(
                TestDockerClient::with_networks(mutations.clone(), vec![foreign]),
                config(),
            );

            let error = adapter
                .create_workload(&workload())
                .await
                .expect_err("a network that isn't the expected one is never used");

            assert_eq!(
                error.to_string(),
                "Invalid runtime launch: Docker network dotcore_site-one_workloads_test-target exists with other settings or ownership; remove it so workloads can start"
            );
            assert_eq!(*mutations.lock().expect("mutations"), 0);
        }
    }

    #[tokio::test]
    async fn a_workload_that_fails_to_start_is_removed_and_can_be_created_again() {
        let mutations = Arc::new(Mutex::new(0));
        let adapter = DockerAdapter::new(
            TestDockerClient {
                start_error: Arc::new(Mutex::new(Some(ClientError::new("no such device")))),
                live: created_container(),
                ..TestDockerClient::new(mutations.clone())
            },
            config(),
        );

        let error = adapter
            .create_workload(&workload())
            .await
            .expect_err("injected start failure");

        assert_eq!(
            error.to_string(),
            "Docker runtime failure: Docker container start failed for workload created"
        );
        assert_eq!(
            *mutations.lock().expect("mutations"),
            3,
            "created, failed to start, removed"
        );
        assert!(adapter.known.lock().expect("known").is_empty());

        assert!(matches!(
            adapter.create_workload(&workload()).await,
            Ok(WorkloadObservation::Running(_))
        ));
    }

    #[tokio::test]
    async fn a_workload_not_on_the_current_workload_network_alone_is_unusable_and_never_started() {
        let on_network = TestDockerClient::new(Arc::new(Mutex::new(0))).attached;
        let bridge = ("bridge".to_owned(), Some("bridge-id".to_owned()));
        for (case, attached, networks) in [
            (
                "on the default network",
                BTreeMap::from([bridge.clone()]),
                vec![workload_network()],
            ),
            (
                "also on the default network",
                on_network.clone().into_iter().chain([bridge]).collect(),
                vec![workload_network()],
            ),
            (
                "on a removed network of the same name",
                BTreeMap::from([(workload_network().name, Some("removed-id".to_owned()))]),
                vec![workload_network()],
            ),
            ("without its network", on_network.clone(), Vec::new()),
            (
                "on a network whose containers reach each other",
                on_network,
                vec![DockerNetwork {
                    container_traffic: true,
                    ..workload_network()
                }],
            ),
        ] {
            for running in [true, false] {
                let mutations = Arc::new(Mutex::new(0));
                let adapter = DockerAdapter::new(
                    TestDockerClient {
                        attached: attached.clone(),
                        discovered: vec![owned_container()],
                        stopped_exit_status: (!running).then_some(137),
                        out_of_memory_killed: !running,
                        exited_at: (!running).then_some(std::time::UNIX_EPOCH),
                        ..TestDockerClient::with_networks(mutations.clone(), networks.clone())
                    },
                    config(),
                );

                let observations = adapter.discover_workloads().await.expect("discovery");

                let [WorkloadObservation::Unusable { workload, exit }] = observations.as_slice()
                else {
                    panic!("{case}: {observations:?}");
                };
                assert_eq!(
                    *exit,
                    (!running).then_some(dotcore_runtime::WorkloadExit {
                        exit_status: Some(137),
                        out_of_memory_killed: true,
                        exited_at: Some(std::time::UNIX_EPOCH),
                    }),
                    "{case}"
                );
                assert_eq!(
                    workload.workload_id.0, "dotcore_site-one_deployment-one_1",
                    "{case}"
                );
                adapter
                    .start_workload(&workload.workload_id)
                    .await
                    .expect_err(case);
                assert_eq!(*mutations.lock().expect("mutations"), 0, "{case}");
            }
        }
    }

    #[tokio::test]
    async fn discovery_ignores_foreign_malformed_runtime_containers() {
        let mutations = Arc::new(Mutex::new(0));
        let mut foreign = owned_container();
        foreign.id.clear();
        foreign.name.clear();
        foreign.name_is_unambiguous = false;
        foreign
            .labels
            .insert(LABEL_SITE.to_owned(), "other-site".to_owned());
        foreign.labels.remove(LABEL_SCHEMA);

        let adapter = DockerAdapter::new(
            TestDockerClient::with_discovered(mutations, vec![owned_container(), foreign]),
            config(),
        );

        let observations = adapter
            .discover_workloads()
            .await
            .expect("foreign managed containers are outside this site");
        assert_eq!(observations.len(), 1);
        assert!(matches!(
            &observations[0],
            WorkloadObservation::Running(observed)
                if observed.workload_id.0 == "dotcore_site-one_deployment-one_1"
        ));
    }

    #[test]
    fn correlation_lookup_requires_one_full_match_without_exposing_private_identity() {
        let adapter =
            DockerAdapter::new(TestDockerClient::unowned(Arc::new(Mutex::new(0))), config());
        for (workload_id, generation) in [("private-first", 1), ("private-second", 2)] {
            let workload_id = WorkloadId(workload_id.to_owned());
            let mut identity = observed(&workload_id);
            identity.correlation.reconcile_generation = generation;
            adapter.known.lock().expect("registry").insert(
                workload_id.0.clone(),
                KnownWorkload {
                    container_id: format!("container-{generation}"),
                    identity,
                    ports: Vec::new(),
                    launch_fingerprint: "a".repeat(64),
                    managed_node_id: None,
                },
            );
        }

        assert_eq!(
            adapter
                .workload_id_for_correlation(&WorkloadCorrelation {
                    owner_id: "deployment-one".to_owned(),
                    reconcile_generation: 2,
                })
                .expect("full correlation"),
            WorkloadId("private-second".to_owned())
        );
        let error = adapter
            .workload_id_for_correlation(&WorkloadCorrelation {
                owner_id: "private-owner-value".to_owned(),
                reconcile_generation: 2,
            })
            .expect_err("owner mismatch");
        assert!(matches!(error, RuntimeBackendError::WorkloadNotCreated));
        assert_eq!(
            error.to_string(),
            "Runtime workload has not been created yet"
        );
        assert!(!error.to_string().contains("private-owner-value"));
        assert!(!error.to_string().contains("private-second"));

        let duplicate = WorkloadId("private-duplicate".to_owned());
        let mut identity = observed(&duplicate);
        identity.correlation.reconcile_generation = 2;
        adapter.known.lock().expect("registry").insert(
            duplicate.0.clone(),
            KnownWorkload {
                container_id: "container-duplicate".to_owned(),
                identity,
                ports: Vec::new(),
                launch_fingerprint: "a".repeat(64),
                managed_node_id: None,
            },
        );
        let ambiguous = adapter
            .workload_id_for_correlation(&WorkloadCorrelation {
                owner_id: "deployment-one".to_owned(),
                reconcile_generation: 2,
            })
            .expect_err("ambiguous correlation");
        assert!(matches!(ambiguous, RuntimeBackendError::InvalidLaunch(_)));
    }

    #[tokio::test]
    async fn unowned_same_name_replacement_is_never_reported_or_mutated() {
        let mutations = Arc::new(Mutex::new(0));
        let workload_id = WorkloadId("dotcore_site-one_deployment-one_1".to_owned());
        let adapter = DockerAdapter::new(TestDockerClient::unowned(mutations.clone()), config());
        adapter.known.lock().expect("registry").insert(
            workload_id.0.clone(),
            KnownWorkload {
                container_id: "owned".to_owned(),
                identity: observed(&workload_id),
                ports: vec![DockerPort {
                    name: "http".to_owned(),
                    container_port: 8080,
                }],
                launch_fingerprint: "a".repeat(64),
                managed_node_id: None,
            },
        );

        assert!(adapter.inspect_workload(&workload_id).await.is_err());
        assert!(adapter.stop_workload(&workload_id).await.is_err());
        assert!(adapter.remove_workload(&workload_id).await.is_err());
        assert_eq!(*mutations.lock().expect("mutations"), 0);
    }

    #[tokio::test]
    async fn a_removed_workload_is_absent_once_docker_no_longer_finds_its_container() {
        let (adapter, workload_id) =
            adapter_with_known_workload(TestDockerClient::new(Arc::new(Mutex::new(0))));

        adapter.remove_workload(&workload_id).await.expect("remove");
        let inspected = adapter.client.inspections.load(Ordering::SeqCst);
        let confirmation = adapter.inspect_workload(&workload_id).await;

        assert_eq!(
            confirmation.expect("absence confirmation"),
            WorkloadObservation::Absent(observed(&workload_id))
        );
        assert_eq!(
            adapter.client.inspections.load(Ordering::SeqCst),
            inspected + 1,
            "Docker answers the confirmation"
        );
        // Without a known container, nothing can be asked, so the workload is never called absent.
        assert!(matches!(
            adapter.inspect_workload(&workload_id).await,
            Err(RuntimeBackendError::InvalidLaunch(_))
        ));
    }

    #[tokio::test]
    async fn a_removal_docker_does_not_confirm_is_never_reported_absent() {
        for after_removal in [AfterRemoval::StillThere, AfterRemoval::Error] {
            let (adapter, workload_id) = adapter_with_known_workload(TestDockerClient {
                after_removal,
                stopped_exit_status: Some(0),
                ..TestDockerClient::new(Arc::new(Mutex::new(0)))
            });
            adapter.remove_workload(&workload_id).await.expect("remove");

            let confirmation = adapter.inspect_workload(&workload_id).await;

            match after_removal {
                AfterRemoval::StillThere => assert!(matches!(
                    confirmation,
                    Ok(WorkloadObservation::Stopped { workload, .. })
                        if workload.workload_id == workload_id
                )),
                _ => assert!(matches!(confirmation, Err(RuntimeBackendError::Docker(_)))),
            }
        }
    }

    #[tokio::test]
    async fn a_removed_workload_relaunches_under_the_same_identity() {
        let (adapter, workload_id) =
            adapter_with_known_workload(TestDockerClient::new(Arc::new(Mutex::new(0))));
        adapter.remove_workload(&workload_id).await.expect("remove");

        let relaunched = adapter
            .create_stopped_workload(&workload(), &mut None)
            .await
            .expect("relaunch");

        assert!(matches!(
            relaunched,
            WorkloadObservation::Stopped { workload, .. } if workload.workload_id == workload_id
        ));
        assert_eq!(
            adapter
                .known_workload(&workload_id)
                .expect("relaunched workload")
                .container_id,
            "created"
        );
    }

    #[tokio::test]
    async fn startup_history_keeps_a_crowded_second_but_not_the_ready_boundary() {
        let timestamp = std::time::UNIX_EPOCH + std::time::Duration::from_millis(10_250);
        let ready = timestamp + std::time::Duration::from_nanos(1);
        let mut logs = (0..496)
            .map(|n| {
                Ok(DockerLogOutput::stderr(
                    timestamp,
                    format!("{n}\n").into_bytes(),
                ))
            })
            .collect::<Vec<_>>();
        logs.push(Ok(DockerLogOutput::stderr(ready, b"late\n".to_vec())));
        let (adapter, workload_id) = adapter_with_known_workload(TestDockerClient::with_logs(logs));
        let query = RuntimeWorkloadLogQuery::new(
            RuntimeLogSource {
                name: "workload".into(),
                label: "workload".into(),
            },
            RuntimeLogQuery::startup_before(ready),
        );

        let history = adapter
            .read_workload_logs(&workload_id, &query)
            .await
            .expect("startup history");
        assert!(!history.has_older_output);
        assert_eq!(history.entries.len(), 496);
        assert_eq!(history.entries[0].content, b"0");
        assert_eq!(history.entries[495].content, b"495");
    }

    #[tokio::test]
    async fn reads_exact_owned_docker_source_with_public_descriptor_and_bounded_history() {
        let workload_id = WorkloadId("dotcore_site-one_deployment-one_1".to_owned());
        let timestamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_704_067_200);
        let mut oversized = vec![b'x'; super::super::logs::MAX_LOG_LINE_BYTES + 7];
        oversized.extend_from_slice(b"\nlast\n");
        let adapter = DockerAdapter::new(
            TestDockerClient::with_logs(vec![
                Ok(DockerLogOutput::stdout(timestamp, b"first\npar".to_vec())),
                Ok(DockerLogOutput::stdout(timestamp, b"tial\n".to_vec())),
                Ok(DockerLogOutput::stderr(timestamp, oversized)),
            ]),
            config(),
        );
        adapter.known.lock().expect("registry").insert(
            workload_id.0.clone(),
            KnownWorkload {
                container_id: "owned".to_owned(),
                identity: observed(&workload_id),
                ports: vec![DockerPort {
                    name: "http".to_owned(),
                    container_port: 8080,
                }],
                launch_fingerprint: "a".repeat(64),
                managed_node_id: None,
            },
        );
        let source = RuntimeLogSource {
            name: "model-primary".to_owned(),
            label: "Primary model".to_owned(),
        };
        let query = RuntimeWorkloadLogQuery::new(
            source.clone(),
            RuntimeLogQuery::new(std::num::NonZeroU16::new(4).expect("non-zero"), None)
                .expect("bounded query"),
        );

        let history = adapter
            .read_workload_logs(&workload_id, &query)
            .await
            .expect("owned source history");

        assert_eq!(history.entries.len(), 4);
        assert!(history.entries.iter().all(|entry| entry.source == source));
        assert_eq!(history.entries[0].content, b"first");
        assert_eq!(history.entries[1].content, b"partial");
        assert_eq!(
            history.entries[2].stream,
            dotcore_runtime::RuntimeLogStreamKind::Stderr
        );
        assert_eq!(
            history.entries[2].content,
            vec![b'x'; super::super::logs::MAX_LOG_LINE_BYTES]
        );
        assert!(history.entries[2].truncated);
        assert_eq!(history.entries[3].content, b"last");
    }

    #[tokio::test]
    async fn rejects_cancelled_follow_before_opening_an_owned_docker_source() {
        let workload_id = WorkloadId("dotcore_site-one_deployment-one_1".to_owned());
        let adapter = DockerAdapter::new(TestDockerClient::new(Arc::new(Mutex::new(0))), config());
        adapter.known.lock().expect("registry").insert(
            workload_id.0.clone(),
            KnownWorkload {
                container_id: "owned".to_owned(),
                identity: observed(&workload_id),
                ports: vec![DockerPort {
                    name: "http".to_owned(),
                    container_port: 8080,
                }],
                launch_fingerprint: "a".repeat(64),
                managed_node_id: None,
            },
        );
        let cancellation = tokio_util::sync::CancellationToken::new();
        cancellation.cancel();
        let query = dotcore_runtime::RuntimeWorkloadLogFollowQuery::new(
            RuntimeLogSource {
                name: "model-primary".to_owned(),
                label: "Primary model".to_owned(),
            },
            dotcore_runtime::RuntimeLogFollowQuery::new(None, cancellation),
        );

        let error = match adapter.follow_workload_logs(&workload_id, query).await {
            Ok(_) => panic!("cancelled follow must not open Docker logs"),
            Err(error) => error,
        };

        assert!(error.is_log_cancelled());
        assert_eq!(
            error.to_string(),
            "Runtime direct diagnostics request was cancelled"
        );
    }

    #[tokio::test]
    async fn development_rediscovery_keeps_the_running_workloads_host_identity() {
        let launch = workload();
        let mut client = TestDockerClient::new(Arc::new(Mutex::new(0)));
        client.live.id = "created".to_owned();
        client.live.labels.insert(
            LABEL_LAUNCH_FINGERPRINT.to_owned(),
            launch.exact_intent_fingerprint(),
        );
        client.discovered.push(client.live.clone());
        let adapter = DockerAdapter::new(client, config());
        let id = known_workload_id();
        adapter
            .create_stopped_workload(&launch, &mut None)
            .await
            .expect("development creation");
        adapter
            .start_retained_container(&id, &mut None)
            .await
            .expect("development start");
        let ready = adapter.inspect_workload(&id).await.expect("ready workload");
        let WorkloadObservation::Running(running) = &ready else {
            panic!("expected a running workload");
        };
        assert_eq!(running.host_process, expected_host_process("node-one"));

        let discovered = adapter.discover_workloads().await.expect("rediscovery");
        assert_eq!(discovered.as_slice(), std::slice::from_ref(&ready));
        assert_eq!(
            adapter.inspect_workload(&id).await.expect("inspection"),
            ready
        );
        assert_eq!(
            adapter.known_workload(&id).expect("known").managed_node_id,
            Some(launch.execution_target.managed_node_id)
        );
    }

    #[tokio::test]
    async fn development_rediscovery_never_attributes_a_different_launch_to_the_old_node() {
        let mut client = TestDockerClient::new(Arc::new(Mutex::new(0)));
        client.discovered.push(client.live.clone());
        let adapter = DockerAdapter::new(client, config());
        let id = known_workload_id();
        let mut prior = adapter
            .client
            .live
            .classify_owned(&adapter.config, RuntimeBackend::backend_id(&adapter))
            .expect("valid ownership")
            .expect("owned");
        prior.managed_node_id = Some(SiteNodeId::for_test("node-one"));
        let mut replaced = prior.clone();
        replaced.container_id = "replaced".to_owned();
        let mut changed_owner = prior.clone();
        changed_owner.identity.correlation.reconcile_generation += 1;
        let mut changed_workload = prior.clone();
        changed_workload.identity.workload_id = WorkloadId("other".to_owned());
        let mut changed_launch = prior;
        changed_launch.launch_fingerprint = "b".repeat(64);

        for previous in [replaced, changed_owner, changed_workload, changed_launch] {
            if let Some(process) = expected_host_process("node-one") {
                adapter
                    .main_processes
                    .lock()
                    .expect("processes")
                    .insert(previous.container_id.clone(), process);
            }
            adapter
                .known
                .lock()
                .expect("registry")
                .insert(id.0.clone(), previous);
            let discovered = adapter.discover_workloads().await.expect("rediscovery");
            let [WorkloadObservation::Running(running)] = discovered.as_slice() else {
                panic!("expected one running workload");
            };
            assert_eq!(running.host_process, None);
            assert_eq!(
                adapter.known_workload(&id).expect("known").managed_node_id,
                None
            );
            assert!(adapter.main_processes.lock().expect("processes").is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn discovery_restores_managed_node_process_identity() {
        let client =
            TestDockerClient::with_discovered(Arc::new(Mutex::new(0)), vec![owned_container()]);
        let adapter =
            DockerAdapter::new_with_node(client, config(), Some(SiteNodeId::for_test("node-test")));

        let observations = adapter
            .discover_workloads()
            .await
            .expect("owned workload discovery");

        let WorkloadObservation::Running(workload) = &observations[0] else {
            panic!("owned running workload must be observed as running");
        };
        assert_eq!(
            workload.host_process,
            Some(dotcore_domain::host_process::HostProcessIdentity {
                managed_node_id: SiteNodeId::for_test("node-test"),
                process_id: std::process::id(),
                process_start_token: dotcore_host_process::read_process_start_token(
                    std::process::id(),
                )
                .expect("current process start token"),
            })
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_discovery_reports_no_host_process_for_a_running_host_pid() {
        let client =
            TestDockerClient::with_discovered(Arc::new(Mutex::new(0)), vec![owned_container()]);
        let adapter =
            DockerAdapter::new_with_node(client, config(), Some(SiteNodeId::for_test("node-test")));

        let observations = adapter
            .discover_workloads()
            .await
            .expect("owned workload discovery");

        let WorkloadObservation::Running(workload) = &observations[0] else {
            panic!("owned running workload must be observed as running");
        };
        // The fixture container PID is this test process, which runs on the Mac host.
        assert!(dotcore_host_process::read_process_start_token(std::process::id()).is_ok());
        assert_eq!(workload.host_process, None);
    }

    #[tokio::test]
    async fn known_workload_recovery_keeps_the_typed_node_process_identity() {
        let mutations = Arc::new(Mutex::new(0));
        let workload_id = WorkloadId("dotcore_site-one_deployment-one_1".to_owned());
        let adapter = DockerAdapter::new_with_node(
            TestDockerClient::new(mutations.clone()),
            config(),
            Some(SiteNodeId::for_test("node-test")),
        );
        adapter.known.lock().expect("registry").insert(
            workload_id.0.clone(),
            KnownWorkload {
                container_id: "owned".to_owned(),
                identity: observed(&workload_id),
                ports: vec![DockerPort {
                    name: "http".to_owned(),
                    container_port: 8080,
                }],
                launch_fingerprint: "a".repeat(64),
                managed_node_id: Some(SiteNodeId::for_test("node-test")),
            },
        );

        let observation = adapter
            .create_workload(&workload())
            .await
            .expect("known workload recovery");

        let WorkloadObservation::Running(recovered) = observation else {
            panic!("recovered owned workload must be observed as running");
        };
        assert_eq!(recovered.workload_id, workload_id);
        assert_eq!(recovered.host_process, expected_host_process("node-test"));
        assert_eq!(*mutations.lock().expect("mutations"), 0);
    }

    #[tokio::test]
    async fn inspection_reports_declared_loopback_endpoints_and_private_process_facts() {
        let adapter = DockerAdapter::new(TestDockerClient::new(Arc::new(Mutex::new(0))), config());
        let workload_id = WorkloadId("dotcore_site-one_deployment-one_1".to_owned());
        adapter.known.lock().expect("registry").insert(
            workload_id.0.clone(),
            KnownWorkload {
                container_id: "owned".to_owned(),
                identity: observed(&workload_id),
                ports: vec![DockerPort {
                    name: "http".to_owned(),
                    container_port: 8080,
                }],
                launch_fingerprint: "a".repeat(64),
                managed_node_id: Some(SiteNodeId::for_test("node-test")),
            },
        );

        let endpoints = vec![LoopbackEndpoint {
            port_name: "http".to_owned(),
            host_port: 50000,
        }];
        assert_eq!(
            adapter
                .inspect_workload(&workload_id)
                .await
                .expect("loopback endpoint observation"),
            WorkloadObservation::Running(ObservedWorkload {
                loopback_endpoints: endpoints.clone(),
                services: vec![WorkloadServiceBinding::loopback(
                    workload_id.0.clone(),
                    "http",
                    50000,
                    endpoints[0].clone(),
                )],
                host_process: expected_host_process("node-test"),
                ..observed(&workload_id)
            })
        );
        assert_eq!(
            adapter
                .inspect_development_process(&workload_id)
                .await
                .expect("private process facts"),
            DockerDevelopmentProcess {
                container_id: "owned".to_owned(),
                process_id: Some(std::process::id()),
                launch_fingerprint: "a".repeat(64),
                loopback_endpoints: endpoints,
            }
        );
    }

    #[tokio::test]
    async fn retained_workload_restart_rebinds_a_reassigned_loopback_port() {
        let client = TestDockerClient::new(Arc::new(Mutex::new(0)));
        let host_port = client.host_port.clone();
        let (adapter, workload_id) = adapter_with_known_workload(client);

        let WorkloadObservation::Running(initial) = adapter
            .inspect_workload(&workload_id)
            .await
            .expect("initial workload inspection")
        else {
            panic!("initial workload must be running");
        };
        assert_eq!(
            initial.services,
            vec![WorkloadServiceBinding::loopback(
                workload_id.0.clone(),
                "http",
                50000,
                LoopbackEndpoint {
                    port_name: "http".to_owned(),
                    host_port: 50000,
                },
            )]
        );

        adapter
            .stop_workload(&workload_id)
            .await
            .expect("retained workload stop without remapping");
        let WorkloadObservation::Running(retained) = adapter
            .start_workload(&workload_id)
            .await
            .expect("retained workload restart without remapping")
        else {
            panic!("restarted workload must be running");
        };
        assert_eq!(retained.services, initial.services);

        adapter
            .stop_workload(&workload_id)
            .await
            .expect("retained workload stop");
        *host_port.lock().expect("host port") = 50001;
        let WorkloadObservation::Running(resumed) = adapter
            .start_workload(&workload_id)
            .await
            .expect("retained workload restart")
        else {
            panic!("restarted workload must be running");
        };
        assert_eq!(resumed.workload_id, initial.workload_id);
        assert_eq!(
            resumed.services,
            vec![WorkloadServiceBinding::loopback(
                workload_id.0.clone(),
                "http",
                50001,
                LoopbackEndpoint {
                    port_name: "http".to_owned(),
                    host_port: 50001,
                },
            )]
        );

        let WorkloadObservation::Running(unchanged) = adapter
            .inspect_workload(&workload_id)
            .await
            .expect("unchanged resumed workload inspection")
        else {
            panic!("resumed workload must remain running");
        };
        assert_eq!(unchanged.services, resumed.services);
    }

    #[tokio::test]
    async fn retained_workload_start_recreates_its_deleted_cache_folder() {
        let root = dotcore_domain::test_support::canonical_temp_dir().join(format!(
            "dotcore-adapter-workload-cache-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("cache root");
        let root = root.canonicalize().expect("canonical cache root");
        let cache = root.join("site-one/deployment/deployment-one/engine-cache");
        let mut client = TestDockerClient::new(Arc::new(Mutex::new(0)));
        client.stopped_exit_status = Some(0);
        client.bind_sources = vec![
            dotcore_domain::test_support::canonical_temp_dir(),
            cache.clone(),
        ];
        let (mut adapter, workload_id) = adapter_with_known_workload(client);
        adapter.config.workload_cache_root = root.clone();
        assert!(!cache.exists());

        let key = WorkloadStorageKey {
            kind: dotcore_runtime::WorkloadStorageKind::Cache,
            namespace: "deployment".to_owned(),
            key: "deployment-one".to_owned(),
        };
        for existed in [false, true] {
            let mut observed = StartStorageEvidence::default();
            adapter
                .start_workload_observed(&workload_id, Some(&mut observed))
                .await
                .expect("retained workload start");
            assert!(cache.is_dir());
            assert_eq!(observed.before_start, Some((key.clone(), existed)));
        }
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[derive(Default)]
    struct StartStorageEvidence {
        checked: Option<(WorkloadStorageKey, bool)>,
        before_start: Option<(WorkloadStorageKey, bool)>,
    }

    impl WorkloadStartObserver for StartStorageEvidence {
        fn storage_checked(&mut self, key: WorkloadStorageKey, existed: bool) {
            self.checked = Some((key, existed));
        }

        fn before_start(&mut self) {
            self.before_start = self.checked.take();
        }
    }

    #[tokio::test]
    async fn inspection_rejects_a_zero_loopback_host_port() {
        let client = TestDockerClient::new(Arc::new(Mutex::new(0)));
        *client.host_port.lock().expect("host port") = 0;
        let (adapter, workload_id) = adapter_with_known_workload(client);

        let error = adapter
            .inspect_workload(&workload_id)
            .await
            .expect_err("zero host port must not produce a service binding");

        assert_eq!(
            error.to_string(),
            "Invalid runtime launch: Docker workload owned has invalid zero loopback host port for declared port http"
        );
    }

    fn adapter_with_known_workload(
        client: TestDockerClient,
    ) -> (DockerAdapter<TestDockerClient>, WorkloadId) {
        let adapter = DockerAdapter::new(client, config());
        let workload_id = WorkloadId("dotcore_site-one_deployment-one_1".to_owned());
        adapter.known.lock().expect("registry").insert(
            workload_id.0.clone(),
            KnownWorkload {
                container_id: "owned".to_owned(),
                identity: observed(&workload_id),
                ports: vec![DockerPort {
                    name: "http".to_owned(),
                    container_port: 8080,
                }],
                launch_fingerprint: "a".repeat(64),
                managed_node_id: None,
            },
        );

        (adapter, workload_id)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn host_memory_reads_the_container_group_of_its_main_process() {
        let adapter = known_adapter(TestDockerClient::new(Arc::new(Mutex::new(0))));

        let observation = adapter
            .process_memory(&known_workload_id(), |id, root| {
                assert_eq!(id, "owned");
                assert_eq!(root.process_id, std::process::id());
                Ok(4_500)
            })
            .await
            .expect("memory");

        assert!(
            matches!(&observation.host, HostMemory::LocalControlGroup { bytes: 4_500, container_id } if container_id == "owned"),
            "{observation:?}"
        );
        assert!(matches!(observation.memory, ProcessMemory::NotReported));
        assert_eq!(observation.process, expected_host_process("node-test"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn host_memory_asks_the_engine_again_only_when_the_main_process_changed() {
        let client = TestDockerClient::new(Arc::new(Mutex::new(0)));
        let inspections = Arc::clone(&client.inspections);
        let adapter = known_adapter(client);
        let read = || async {
            let observation = adapter
                .process_memory(&known_workload_id(), |_, root| {
                    anyhow::ensure!(
                        Some(root.clone()) == expected_host_process("node-test"),
                        "stale root"
                    );
                    Ok(4_500)
                })
                .await
                .expect("memory");
            (
                matches!(&observation.host, HostMemory::LocalControlGroup { bytes: 4_500, container_id } if container_id == "owned"),
                inspections.load(std::sync::atomic::Ordering::SeqCst),
            )
        };

        let first = read().await;
        let second = read().await;
        // Another process now holds the remembered process id.
        let main = expected_host_process("node-test").expect("main process");
        adapter
            .main_processes
            .lock()
            .expect("main processes")
            .insert(
                "owned".to_owned(),
                HostProcessIdentity {
                    process_start_token: main.process_start_token + 1,
                    ..main
                },
            );
        let replaced = read().await;
        let after = read().await;

        // Each Engine read is an ownership inspect and a container inspect.
        assert_eq!(
            [first, second, replaced, after],
            [(true, 2), (true, 2), (true, 4), (true, 4)]
        );
    }

    #[tokio::test]
    async fn host_memory_falls_back_to_engine_stats_of_either_group_version() {
        let host = |memory_stat: &[(&str, u64)]| {
            let mut client = TestDockerClient::new(Arc::new(Mutex::new(0)));
            client.stats = Some(stats(Some(10_000), memory_stat));
            known_adapter(client)
        };
        let v2 = host(&[("anon", 3_000), ("file", 6_000), ("shmem", 500)]);
        let v1 = host(&[
            ("cache", 6_000),
            ("total_cache", 6_000),
            ("total_shmem", 500),
        ]);

        for adapter in [v2, v1] {
            let observation = adapter
                .process_memory(&known_workload_id(), unreadable_group)
                .await
                .expect("memory");
            assert_eq!(observation.process, expected_host_process("node-test"));
            assert!(
                matches!(observation.host, HostMemory::ControlGroup { bytes: 4_500 }),
                "{observation:?}"
            );
        }
    }

    #[tokio::test]
    async fn docker_stats_without_a_host_process_do_not_supply_a_local_group_scope() {
        let mut client = TestDockerClient::new(Arc::new(Mutex::new(0)));
        client.stats = Some(stats(Some(10_000), &[("file", 6_000), ("shmem", 500)]));
        let adapter = known_adapter(client);

        // A Docker Desktop guest PID does not supply a local host process identity.
        let host = adapter
            .container_host_memory("owned", None, |_, _| Ok(123))
            .await;
        assert!(
            matches!(host, HostMemory::ControlGroup { bytes: 4_500 }),
            "{host:?}"
        );
    }

    #[tokio::test]
    async fn host_memory_without_a_complete_figure_is_unavailable() {
        let observe = |stats: Option<DockerContainerStats>, stopped: bool| async move {
            let mut client = TestDockerClient::new(Arc::new(Mutex::new(0)));
            client.stats = stats;
            client.stopped_exit_status = stopped.then_some(0);
            known_adapter(client)
                .process_memory(&known_workload_id(), unreadable_group)
                .await
                .expect("memory")
                .host
        };

        assert!(matches!(
            observe(None, false).await,
            HostMemory::Unavailable(ProcessMemoryUnavailable::Read(_))
        ));
        assert!(matches!(
            observe(Some(stats(Some(10_000), &[("anon", 3_000)])), false).await,
            HostMemory::Unavailable(ProcessMemoryUnavailable::Read(_))
        ));
        assert!(matches!(
            observe(Some(stats(None, &[])), false).await,
            HostMemory::Unavailable(ProcessMemoryUnavailable::NotRunning)
        ));
        assert!(matches!(
            observe(
                Some(stats(Some(10_000), &[("file", 1), ("shmem", 1)])),
                true
            )
            .await,
            HostMemory::Unavailable(ProcessMemoryUnavailable::NotRunning)
        ));
    }

    #[tokio::test]
    async fn stopped_inspection_exposes_how_and_when_the_container_ended() {
        let ended = UNIX_EPOCH + Duration::from_secs(1_704_067_200);
        for (killed, exited_at) in [(false, Some(ended)), (true, None)] {
            assert_eq!(
                stopped_inspection(Some(17), killed, exited_at).await,
                (Some(17), killed, exited_at)
            );
        }
    }

    /// The exit status, out-of-memory kill and end a stopped container's inspection reports.
    async fn stopped_inspection(
        exit_status: Option<i64>,
        killed: bool,
        exited_at: Option<SystemTime>,
    ) -> (Option<i64>, bool, Option<SystemTime>) {
        let mut client = TestDockerClient::new(Arc::new(Mutex::new(0)));
        client.stopped_exit_status = exit_status;
        client.exited_at = exited_at;
        client.out_of_memory_killed = killed;
        let adapter = DockerAdapter::new(client, config());
        let workload_id = WorkloadId("dotcore_site-one_deployment-one_1".to_owned());
        adapter.known.lock().expect("registry").insert(
            workload_id.0.clone(),
            KnownWorkload {
                container_id: "owned".to_owned(),
                identity: observed(&workload_id),
                ports: vec![DockerPort {
                    name: "http".to_owned(),
                    container_port: 8080,
                }],
                launch_fingerprint: "a".repeat(64),
                managed_node_id: None,
            },
        );
        let observation = adapter
            .inspect_workload(&workload_id)
            .await
            .expect("inspection");
        let WorkloadObservation::Stopped {
            workload,
            exit_status,
            out_of_memory_killed,
            exited_at,
        } = observation
        else {
            panic!("expected a stopped workload");
        };
        assert_eq!(workload.workload_id, workload_id);
        (exit_status, out_of_memory_killed, exited_at)
    }

    fn known_workload_id() -> WorkloadId {
        WorkloadId("dotcore_site-one_deployment-one_1".to_owned())
    }

    /// An adapter that knows the test client's owned container as a node's workload.
    fn known_adapter(client: TestDockerClient) -> DockerAdapter<TestDockerClient> {
        let adapter = DockerAdapter::new(client, config());
        let workload_id = known_workload_id();
        adapter.known.lock().expect("registry").insert(
            workload_id.0.clone(),
            KnownWorkload {
                container_id: "owned".to_owned(),
                identity: observed(&workload_id),
                ports: vec![DockerPort {
                    name: "http".to_owned(),
                    container_port: 8080,
                }],
                launch_fingerprint: "a".repeat(64),
                managed_node_id: Some(SiteNodeId::for_test("node-test")),
            },
        );
        adapter
    }

    fn unreadable_group(_: &str, _: &HostProcessIdentity) -> anyhow::Result<u64> {
        Err(anyhow!("control group files are unreadable"))
    }

    fn stats(usage: Option<u64>, memory_stat: &[(&str, u64)]) -> DockerContainerStats {
        DockerContainerStats {
            cpu_time_ns: Some(1),
            memory_usage_bytes: usage,
            memory_stat: memory_stat
                .iter()
                .map(|(key, value)| ((*key).to_owned(), *value))
                .collect(),
        }
    }

    /// The test process identity the adapter reports for a node. Only Linux resolves it; on macOS
    /// container PIDs belong to Docker's Linux virtual machine, so no host process is reported.
    #[cfg(target_os = "linux")]
    fn expected_host_process(
        node_id: &str,
    ) -> Option<dotcore_domain::host_process::HostProcessIdentity> {
        Some(dotcore_domain::host_process::HostProcessIdentity {
            managed_node_id: SiteNodeId::for_test(node_id),
            process_id: std::process::id(),
            process_start_token: dotcore_host_process::read_process_start_token(std::process::id())
                .expect("current process start token"),
        })
    }

    #[cfg(target_os = "macos")]
    fn expected_host_process(
        _node_id: &str,
    ) -> Option<dotcore_domain::host_process::HostProcessIdentity> {
        None
    }

    fn observed(workload_id: &WorkloadId) -> ObservedWorkload {
        ObservedWorkload {
            workload_id: workload_id.clone(),
            correlation: dotcore_runtime::WorkloadCorrelation {
                owner_id: "deployment-one".to_owned(),
                reconcile_generation: 1,
            },
            backend_id: RuntimeBackendId(BACKEND_ID.to_owned()),
            loopback_endpoints: Vec::new(),
            services: vec![WorkloadServiceBinding::loopback(
                workload_id.0.clone(),
                "http",
                1,
                LoopbackEndpoint {
                    port_name: "http".to_owned(),
                    host_port: 50000,
                },
            )],
            host_process: None,
        }
    }

    struct TestDockerClient {
        mutations: Arc<Mutex<usize>>,
        live: DockerContainer,
        discovered: Vec<DockerContainer>,
        create_error: Arc<Mutex<Option<ClientError>>>,
        start_error: Arc<Mutex<Option<ClientError>>>,
        logs: Arc<Mutex<Vec<Result<DockerLogOutput, ClientError>>>>,
        host_port: Arc<Mutex<u16>>,
        stopped_exit_status: Option<i64>,
        out_of_memory_killed: bool,
        exited_at: Option<SystemTime>,
        bind_sources: Vec<std::path::PathBuf>,
        networks: Arc<Mutex<Vec<DockerNetwork>>>,

        /// Networks an inspected container reports, by name with their ID.
        attached: BTreeMap<String, Option<String>>,

        network_creations: Arc<AtomicUsize>,

        /// Whether a network creation fails because another creator just made that network.
        another_creator_wins: bool,
        stats: Option<DockerContainerStats>,
        inspections: Arc<std::sync::atomic::AtomicUsize>,
        removed: Arc<AtomicBool>,
        after_removal: AfterRemoval,
    }

    /// What Docker answers about a container once it accepted its removal.
    #[derive(Clone, Copy)]
    enum AfterRemoval {
        NotFound,

        StillThere,

        Error,
    }

    impl TestDockerClient {
        fn new(mutations: Arc<Mutex<usize>>) -> Self {
            Self {
                mutations,
                live: owned_container(),
                discovered: Vec::new(),
                create_error: Arc::new(Mutex::new(None)),
                start_error: Arc::new(Mutex::new(None)),
                logs: Arc::new(Mutex::new(Vec::new())),
                host_port: Arc::new(Mutex::new(50000)),
                stopped_exit_status: None,
                out_of_memory_killed: false,
                exited_at: None,
                bind_sources: Vec::new(),
                networks: Arc::new(Mutex::new(vec![workload_network()])),
                attached: BTreeMap::from([(workload_network().name, Some(workload_network().id))]),
                network_creations: Arc::new(AtomicUsize::new(0)),
                another_creator_wins: false,
                stats: None,
                inspections: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                removed: Arc::new(AtomicBool::new(false)),
                after_removal: AfterRemoval::NotFound,
            }
        }

        /// Every inspection asks Docker about the same container, so all of them fail alike.
        fn inspected<T>(&self, found: T) -> Result<T, ClientError> {
            self.inspections.fetch_add(1, Ordering::SeqCst);
            if !self.removed.load(Ordering::SeqCst) {
                return Ok(found);
            }
            match self.after_removal {
                AfterRemoval::NotFound => Err(ClientError::not_found("No such container")),
                AfterRemoval::StillThere => Ok(found),
                AfterRemoval::Error => Err(ClientError::new("Docker Engine is unavailable")),
            }
        }

        fn with_logs(logs: Vec<Result<DockerLogOutput, ClientError>>) -> Self {
            Self {
                logs: Arc::new(Mutex::new(logs)),
                ..Self::new(Arc::new(Mutex::new(0)))
            }
        }

        fn with_discovered(mutations: Arc<Mutex<usize>>, discovered: Vec<DockerContainer>) -> Self {
            Self {
                discovered,
                ..Self::new(mutations)
            }
        }

        fn create_failure(mutations: Arc<Mutex<usize>>, error: ClientError) -> Self {
            Self {
                create_error: Arc::new(Mutex::new(Some(error))),
                ..Self::new(mutations)
            }
        }

        /// A daemon that has only `networks`.
        fn with_networks(mutations: Arc<Mutex<usize>>, networks: Vec<DockerNetwork>) -> Self {
            Self {
                networks: Arc::new(Mutex::new(networks)),
                ..Self::new(mutations)
            }
        }

        fn unowned(mutations: Arc<Mutex<usize>>) -> Self {
            Self {
                live: DockerContainer {
                    id: "replacement".to_owned(),
                    name: "dotcore_site-one_deployment-one_1".to_owned(),
                    name_is_unambiguous: true,
                    labels: BTreeMap::new(),
                },
                ..Self::new(mutations)
            }
        }
    }

    impl DockerClient for TestDockerClient {
        fn list_managed_containers(
            &self,
        ) -> impl Future<Output = Result<Vec<DockerContainer>, ClientError>> + Send {
            ready(Ok(self.discovered.clone()))
        }

        fn list_site_containers(
            &self,
            site_id: &str,
        ) -> impl Future<Output = Result<Vec<DockerContainer>, ClientError>> + Send {
            ready(Ok(self
                .discovered
                .iter()
                .filter(|container| {
                    container.labels.get(LABEL_SITE).map(String::as_str) == Some(site_id)
                })
                .cloned()
                .collect()))
        }

        fn create_container(
            &self,
            _request: &DockerCreateRequest,
        ) -> impl Future<Output = Result<String, ClientError>> + Send {
            *self.mutations.lock().expect("mutations") += 1;
            if let Some(error) = self.create_error.lock().expect("create error").take() {
                return ready(Err(error));
            }
            self.removed.store(false, Ordering::SeqCst);
            ready(Ok("created".to_owned()))
        }
        fn container_logs(&self, _request: DockerLogRequest) -> DockerLogStream {
            Box::pin(futures_util::stream::iter(std::mem::take(
                &mut *self.logs.lock().expect("logs"),
            )))
        }
        fn inspect_owned_container(
            &self,
            _container_id: &str,
        ) -> impl Future<Output = Result<DockerContainer, ClientError>> + Send {
            ready(self.inspected(self.live.clone()))
        }
        fn container_exists(
            &self,
            _workload_id: &str,
        ) -> impl Future<Output = Result<bool, ClientError>> + Send {
            ready(Ok(false))
        }
        fn image_exists(
            &self,
            _image: &str,
        ) -> impl Future<Output = Result<bool, ClientError>> + Send {
            ready(Ok(true))
        }
        fn start_container(
            &self,
            _workload_id: &str,
        ) -> impl Future<Output = Result<(), ClientError>> + Send {
            *self.mutations.lock().expect("mutations") += 1;
            ready(match self.start_error.lock().expect("start error").take() {
                Some(error) => Err(error),
                None => Ok(()),
            })
        }
        fn list_networks_named(
            &self,
            network_name: &str,
        ) -> impl Future<Output = Result<Vec<DockerNetwork>, ClientError>> + Send {
            let networks = self.networks.lock().expect("networks");
            ready(Ok(networks
                .iter()
                .filter(|network| network.name == network_name)
                .cloned()
                .collect()))
        }
        async fn create_network(
            &self,
            request: &DockerNetworkRequest,
        ) -> Result<String, ClientError> {
            self.network_creations.fetch_add(1, Ordering::SeqCst);
            // Lets a concurrent launch run between the lookup and the creation.
            tokio::task::yield_now().await;
            let network = DockerNetwork {
                name: request.name.clone(),
                labels: request.labels.clone(),
                container_traffic: request.container_traffic,
                ..workload_network()
            };
            let id = network.id.clone();
            self.networks.lock().expect("networks").push(network);
            if self.another_creator_wins {
                return Err(ClientError::new("network name already exists"));
            }
            Ok(id)
        }
        fn inspect_container(
            &self,
            _workload_id: &str,
        ) -> impl Future<Output = Result<ContainerInspection, ClientError>> + Send {
            ready(self.inspected(ContainerInspection {
                running: self.stopped_exit_status.is_none(),
                exit_status: self.stopped_exit_status,
                out_of_memory_killed: self.out_of_memory_killed,
                exited_at: self.exited_at,
                process_id: self.stopped_exit_status.is_none().then(std::process::id),
                host_ports: BTreeMap::from([(8080, *self.host_port.lock().expect("host port"))]),
                networks: self.attached.clone(),
                bind_sources: self.bind_sources.clone(),
            }))
        }
        fn container_stats(
            &self,
            _container_id: &str,
        ) -> impl Future<Output = Result<DockerContainerStats, ClientError>> + Send {
            ready(
                self.stats
                    .clone()
                    .ok_or_else(|| ClientError::new("Docker container stats are unavailable")),
            )
        }
        fn stop_container(
            &self,
            _workload_id: &str,
        ) -> impl Future<Output = Result<(), ClientError>> + Send {
            *self.mutations.lock().expect("mutations") += 1;
            ready(Ok(()))
        }
        fn remove_container(
            &self,
            _workload_id: &str,
        ) -> impl Future<Output = Result<(), ClientError>> + Send {
            *self.mutations.lock().expect("mutations") += 1;
            self.removed.store(true, Ordering::SeqCst);
            ready(Ok(()))
        }
    }

    fn owned_container() -> DockerContainer {
        DockerContainer {
            id: "owned".to_owned(),
            name: "dotcore_site-one_deployment-one_1".to_owned(),
            name_is_unambiguous: true,
            labels: BTreeMap::from([
                (LABEL_MANAGED.to_owned(), "true".to_owned()),
                (LABEL_SITE.to_owned(), "site-one".to_owned()),
                (LABEL_EXECUTION_TARGET.to_owned(), "test-target".to_owned()),
                (LABEL_SCHEMA.to_owned(), OWNERSHIP_SCHEMA.to_owned()),
                (LABEL_CORRELATION.to_owned(), "deployment-one".to_owned()),
                (
                    LABEL_WORKLOAD.to_owned(),
                    "dotcore_site-one_deployment-one_1".to_owned(),
                ),
                (LABEL_GENERATION.to_owned(), "1".to_owned()),
                (LABEL_PORTS.to_owned(), "http=8080".to_owned()),
                (LABEL_LAUNCH_FINGERPRINT.to_owned(), "a".repeat(64)),
            ]),
        }
    }

    /// The container the test daemon creates for [`workload`].
    fn created_container() -> DockerContainer {
        DockerContainer {
            id: "created".to_owned(),
            ..owned_container()
        }
    }

    /// The network the test configuration's workloads run on.
    fn workload_network() -> DockerNetwork {
        let request =
            super::super::workload_network::workload_network_request("site-one", "test-target");
        DockerNetwork {
            id: "workload-network-id".to_owned(),
            name: request.name,
            labels: request.labels,
            internal: false,
            attachable: false,
            driver: "bridge".to_owned(),
            container_traffic: request.container_traffic,
            attached_container_ids: BTreeSet::new(),
        }
    }

    /// Error chain of a call on a lazy backend whose daemon could not be reached.
    const UNREACHABLE_CHAIN: &str = "Docker runtime failure: Docker daemon connection failed: Docker daemon connection failed: Docker client connection failed: docker socket is not listening";

    fn lazy_backend(
        config: DockerRuntimeConfig,
        daemon: &Arc<ScriptedDaemon>,
        clock: &Arc<VirtualClock>,
    ) -> DockerRuntimeBackend {
        DockerRuntimeBackend::lazy(
            config,
            daemon.clone(),
            clock.clone(),
            Timing::test().application.docker_reconnect_interval,
        )
    }

    fn group_id() -> WorkloadGroupId {
        WorkloadGroupId("deployment-one".to_owned())
    }

    /// A Docker daemon that can't be reached until a chosen connection attempt, from which on
    /// every attempt connects.
    struct ScriptedDaemon {
        attempts: AtomicUsize,
        answers: Option<(usize, String)>,
    }

    impl ScriptedDaemon {
        fn unreachable() -> Self {
            Self {
                attempts: AtomicUsize::new(0),
                answers: None,
            }
        }

        /// Answers from attempt `attempt` on, counting attempts from one, through `socket`.
        fn answering_from_attempt(attempt: usize, socket: &PlaceholderSocket) -> Self {
            Self {
                attempts: AtomicUsize::new(0),
                answers: Some((attempt, socket.path())),
            }
        }

        fn attempts(&self) -> usize {
            self.attempts.load(Ordering::SeqCst)
        }
    }

    impl DockerConnector for ScriptedDaemon {
        fn connect(&self) -> DockerBackendFuture<'_, DockerConnection> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            let result = match &self.answers {
                Some((answers_from, socket)) if attempt >= *answers_from => Ok(DockerConnection {
                    client: LocalDockerClient::connect_at(socket).expect("Docker client"),
                    execution_platform: ExecutionPlatform::linux_arm64(),
                }),
                _ => Err(RuntimeBackendError::docker_with_source(
                    "Docker client connection failed",
                    std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "docker socket is not listening",
                    ),
                )),
            };
            Box::pin(ready(result))
        }
    }

    /// A file standing in for the daemon socket: the Docker client connects lazily and only
    /// checks that its socket path exists, so calls that never reach the daemon work through it.
    struct PlaceholderSocket {
        directory: tempfile::TempDir,
    }

    impl PlaceholderSocket {
        fn new() -> Self {
            let directory =
                tempfile::tempdir_in(dotcore_domain::test_support::canonical_temp_dir())
                    .expect("socket directory");
            std::fs::write(directory.path().join("docker.sock"), b"")
                .expect("placeholder Docker socket");
            Self { directory }
        }

        fn path(&self) -> String {
            self.directory
                .path()
                .join("docker.sock")
                .to_str()
                .expect("UTF-8 socket path")
                .to_owned()
        }
    }
}
