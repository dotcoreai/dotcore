//! Development-only facade that lets a developer launch, inspect, log, and
//! tear down one transient local model workload outside any site.
//!
//! It reuses the same production path as the inference controller: Catalog
//! resolution, artifact-manager preparation, portable launch-plan translation,
//! and the Docker/NVIDIA runtime, but creates no product deployment state and
//! never touches the running backend. Every operation is fenced by ownership
//! custody so it acts only on the exact workload the developer launched.

mod coverage;
mod handle;
mod measurement;
mod qualification;
mod readings;
mod sampler;
mod telemetry;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeSet,
    future::Future,
    num::NonZeroU16,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use dotcore_artifact::{
    ArtifactManager, DockerOciClient, NixSources, OciImagePreparer, OciPreparer,
};
use dotcore_catalog::{Catalog, CatalogModelId};
use dotcore_domain::{
    ExecutionPlatform, ResolvedAccelerators,
    clock::{Clock, SystemClock},
    deployment::launch_pin::{LaunchPinResolver as _, RetainedArtifact, pin_source},
    hardware_observation::{AcceleratorProcessObservation, HardwareSnapshotSource},
    host_process::HostProcessIdentity,
    names_every_cdi_device, real_time,
    timing::{NativeTiming, Timing},
};
use dotcore_node_hardware::{hardware::SystemHardwareSnapshotCollector, vram::WorkloadHostMemory};
use dotcore_proto::dotcore::{
    catalog::v1::{
        ModelConfigurationOption, ParameterDefinition, ParameterValues,
        engine_artifact::Kind as EngineArtifactKind,
    },
    engine::v1::EngineKind,
    model::v1::{
        DeploymentMemoryMode, LocalModelDeploymentConfiguration, PortableModelLaunchPlan,
        ResolvedLocalModelDeploymentSnapshot, ResolvedModelOption, StartedContext,
    },
    site::v1::{
        ExecutionTarget as SiteExecutionTarget, ModelRuntimeBinding,
        execution_target::RuntimeBinding, model_runtime_binding,
    },
    telemetry::record::v1::{
        Build, CapacityDecisionInputs, CapacityPolicy, EngineCacheState, LaunchInputs, LaunchKey,
        Machine, PoolBytes, RecordLine, WorkloadPressure, WorkloadReading, startup::EngineFigures,
    },
};
use dotcore_runtime::{
    ExecutionTarget, RuntimeBackend, RuntimeBackendError, RuntimeBackendId, RuntimeFuture,
    RuntimeLogFollowQuery, RuntimeLogHistory, RuntimeLogQuery, RuntimeLogSource, RuntimeLogStream,
    RuntimeWorkloadLogFollowQuery, RuntimeWorkloadLogQuery, WorkloadArtifactBinding,
    WorkloadCorrelation, WorkloadId, WorkloadLaunch, WorkloadObservation,
};
use dotcore_runtime_backends::{docker::ContainerTokens, registry::DOCKER_RUNTIME_BACKEND_ID};
use dotcore_site::node::target_inventory::{
    NodeAcceleratorObservation, RuntimePlatformObservation, TargetCapabilityInventory,
    TargetCapabilityReconciler,
};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::SecretGenerator;
use crate::capacity::decision_inputs::ClaimInventory;
use crate::inference::EngineReadiness;
use crate::model::{
    engine::resolved_launch::ResolvedModelLaunch,
    engine::startup_refusal::StartupRefusal,
    engine::{self, EngineIntegrationRegistry, started_context::StartedContextRead},
    resolution::{
        apply_profile_defaults, resolve_local_launch, resolve_local_values_on_target,
        select_engine_artifact, select_local_model_on_target,
    },
};
use crate::workload_storage::deployment_storage_keys;
pub use handle::{DevelopmentOwnershipHandle, DevelopmentOwnershipState, OwnershipHandleError};
use handle::{OwnershipHandleFile, ScopeLock};
pub use measurement::{
    AfterActivity, ControlledMeasurement, MeasurementControl, MeasurementEvent, MeasurementResult,
    ScenarioReceipt,
};
pub use qualification::QualificationAttempt;
pub use readings::MeasurementReadings;
pub use telemetry::{Measurement, append_development_telemetry, launch_key, measurement_line};

const LAUNCH_FACTS_FORMAT_VERSION: u32 = 2;

/// Bound on reading a stopped engine's output for the refusal it printed; past it the failed start
/// is recorded without one.
const STOPPED_OUTPUT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const LOOPBACK_HOST: &str = "127.0.0.1";
const DEVELOPMENT_RUNTIME_SCOPE_DOMAIN: &[u8] = b"dotcore-development-runtime-scope-v1\0";
const DEVELOPMENT_RUNTIME_OWNER_DOMAIN: &[u8] = b"dotcore-development-runtime-owner-v1\0";

#[derive(Default)]
struct LaunchCustody {
    // Handle custody must be dropped before scope custody.
    sampler: Option<sampler::Sampler>,
    handle: Option<OwnershipHandleFile>,
    scope: Option<ScopeLock>,
    create_in_flight: bool,
    capacity_decision: Option<CapacityDecisionInputs>,
    preflight: Option<WorkloadReading>,
}

struct ControlledLaunch<'a> {
    planned: Option<&'a qualification::PlannedLaunch>,
    deadline: std::time::Instant,
    interval_ms: u64,
    capacity_comparison: Option<CapacityPolicy>,
}
/// Composes shared launch capabilities without creating product state or controller authority.
pub struct DirectWorkloadFacade {
    catalog: Catalog,
    artifacts: ArtifactManager,
    runtime: Arc<dyn DevelopmentRuntime>,
    namespace: DevelopmentRuntimeNamespace,
    secret_generator: Arc<dyn SecretGenerator>,

    /// This machine's hardware, read before a launch starts its engine and while a measurement
    /// reads its memory.
    hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
    host_memory: fn() -> dotcore_node_hardware::HostMemoryObservation,
    sample_clock: Arc<dyn Clock>,
    readers: Arc<sampler::Readers>,

    /// Timing of this process, read once when the facade connects.
    timing: Timing,

    /// Dotcore source revision of a packaged build; `None` on a development build.
    build_revision: Option<String>,
    #[cfg(test)]
    test_target_capabilities: Option<(
        dotcore_domain::ExecutionPlatform,
        dotcore_domain::NvidiaDriverVersion,
    )>,
}

impl DirectWorkloadFacade {
    /// Connects the private facade to catalog inputs and one local runtime: Docker with NVIDIA
    /// devices, or native host processes, whose workloads outlive the command that launched them.
    pub async fn connect(
        config: DirectWorkloadFacadeConfig,
    ) -> Result<Self, DirectWorkloadLaunchError> {
        let timing = Timing::for_process();
        let namespace = DevelopmentRuntimeNamespace::derive(&config.runtime_scope)?;
        validate_operation_path(&config.master_catalog_root)?;
        if let Some(development_catalog_root) = &config.development_catalog_root {
            validate_operation_path(development_catalog_root)?;
        }
        validate_operation_path(&config.cache_root)?;
        let catalog = match &config.development_catalog_root {
            Some(development_catalog_root) => Catalog::load_development_sources(
                &config.master_catalog_root,
                development_catalog_root,
                crate::model::engine::declaration_validator(),
            ),
            None => Catalog::load_with_policy(
                &config.master_catalog_root,
                dotcore_catalog::OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            ),
        }
        .map_err(DirectWorkloadLaunchError::catalog)?;
        // The bundled revision describes only the unlayered catalog this package supplied.
        let catalog = if config.development_catalog_root.is_none()
            && config.bundled_catalog_root.as_ref() == Some(&config.master_catalog_root)
        {
            catalog.with_revision(config.build_revision.clone())
        } else {
            catalog
        };
        let model_artifacts = dotcore_domain::CacheLayout(&config.cache_root).model_artifacts();
        // Only a Docker runtime prepares images, so a native facade needs no Docker daemon.
        let oci_preparer = match &config.runtime {
            DevelopmentRuntimeChoice::Docker { .. } => {
                let oci_client = DockerOciClient::connect()
                    .await
                    .map_err(DirectWorkloadLaunchError::oci_client)?;
                Some(Arc::new(OciPreparer::new(Arc::new(oci_client))) as Arc<dyn OciImagePreparer>)
            }
            DevelopmentRuntimeChoice::Native { .. } => None,
        };
        let artifacts = ArtifactManager::new(model_artifacts.clone(), oci_preparer)
            .map_err(DirectWorkloadLaunchError::model_artifacts)?
            .with_nix_sources(NixSources::new(dotcore_domain::nix::DotcoreSources {
                development: config
                    .development_source
                    .map(|source| source.trim().to_owned())
                    .filter(|source| !source.is_empty()),
                packaged: None,
            }));
        let runtime: Arc<dyn DevelopmentRuntime> = match config.runtime {
            DevelopmentRuntimeChoice::Docker {
                accelerator_transport,
            } => {
                let transport = match accelerator_transport {
                    DevelopmentAcceleratorTransport::Cdi => {
                        dotcore_runtime_backends::docker::DockerAcceleratorTransport::Cdi
                    }
                    DevelopmentAcceleratorTransport::LegacyNvidia => {
                        dotcore_runtime_backends::docker::DockerAcceleratorTransport::LegacyNvidia
                    }
                };
                Arc::new(
                    dotcore_runtime_backends::docker::DockerRuntimeBackend::connect_development(
                        namespace.runtime_scope.clone(),
                        &config.cache_root,
                        transport,
                    )
                    .await?,
                )
            }
            DevelopmentRuntimeChoice::Native { launcher } => Arc::new(native_development_runtime(
                &namespace,
                &config.cache_root,
                model_artifacts,
                launcher.as_deref(),
                timing.native,
            )?),
        };
        let clock = Arc::new(SystemClock);
        Ok(Self {
            catalog,
            artifacts,
            runtime,
            namespace,
            secret_generator: Arc::new(crate::RandomSecretGenerator),
            hardware: Arc::new(SystemHardwareSnapshotCollector::with_platform_accelerators(
                clock.clone(),
            )),
            readers: Arc::default(),
            host_memory: dotcore_node_hardware::HostMemoryObservation::read,
            sample_clock: clock,
            timing,
            build_revision: config.build_revision,
            #[cfg(test)]
            test_target_capabilities: None,
        })
    }

    #[cfg(test)]
    fn new(
        catalog: Catalog,
        artifacts: ArtifactManager,
        runtime: Arc<dyn DevelopmentRuntime>,
        namespace: DevelopmentRuntimeNamespace,
    ) -> Self {
        Self {
            catalog,
            artifacts,
            runtime,
            namespace,
            secret_generator: crate::test_support::test_secret_generator(),
            hardware: Arc::new(tests::FixedHardware::default()),
            host_memory: dotcore_node_hardware::HostMemoryObservation::default,
            sample_clock: Arc::new(SystemClock),
            readers: Arc::default(),
            timing: Timing::test(),
            build_revision: None,
            test_target_capabilities: Some((
                dotcore_domain::ExecutionPlatform::linux_amd64(),
                "580".parse().expect("valid test NVIDIA driver"),
            )),
        }
    }

    /// Makes this facade run one model on another release of its engine line: its line's default,
    /// candidate or a pinned release, checked against the model first. Defaults, validation and
    /// launch then all resolve the model on that release.
    pub fn with_engine_release(
        mut self,
        model_id: &CatalogModelId,
        engine_release_id: &str,
    ) -> Result<Self, DirectWorkloadLaunchError> {
        self.catalog = self
            .catalog
            .with_engine_release(
                model_id,
                engine_release_id,
                crate::model::engine::declaration_validator(),
            )
            .map_err(DirectWorkloadLaunchError::catalog)?;
        Ok(self)
    }

    /// Resolves the selected profile's catalog defaults for a direct launch. Engine parameters
    /// the profile omits take their engine defaults; resolution fills or derives the rest.
    pub fn local_launch_defaults(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
    ) -> Result<LocalModelDeploymentConfiguration, DirectWorkloadLaunchError> {
        let configuration = LocalModelDeploymentConfiguration {
            option_overrides: self
                .catalog
                .local_option_defaults_for(model_id, profile_id)
                .unwrap_or_default(),
            ..Default::default()
        };
        apply_profile_defaults(&self.catalog, model_id, profile_id, &configuration)
            .map_err(DirectWorkloadLaunchError::resolution)
    }

    /// Lists the engine parameters and model options the selected profile takes on one execution
    /// target, whose observed facts pick the engine, so callers can give override values their
    /// types before validating a launch.
    pub async fn local_launch_parameters(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
        model_artifact_binding_id: &str,
        execution_target: &ExecutionTarget,
    ) -> Result<DevelopmentLaunchParameters, DirectWorkloadLaunchError> {
        let (configured_target, target_inventory) = self
            .observe_direct_target_capabilities(execution_target)
            .await?;
        let selection = select_local_model_on_target(
            &self.catalog,
            model_id,
            profile_id,
            model_artifact_binding_id,
            &configured_target,
            &target_inventory,
        )
        .map_err(DirectWorkloadLaunchError::resolution)?;
        Ok(DevelopmentLaunchParameters {
            engine_parameters: selection
                .engine_release
                .parameter_schema
                .map(|schema| schema.parameters)
                .unwrap_or_default(),
            options: selection.configuration.options,
        })
    }

    /// Validates one complete local launch request on its execution target without preparing
    /// artifacts or calling runtime; the target's observed facts pick the hardware class.
    /// Development callers use this preflight after applying typed overrides and before launch.
    pub async fn validate_local_launch_configuration(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
        configuration: &LocalModelDeploymentConfiguration,
        execution_target: &ExecutionTarget,
    ) -> Result<(), DirectWorkloadLaunchError> {
        let (configured_target, target_inventory) = self
            .observe_direct_target_capabilities(execution_target)
            .await?;
        resolve_local_values_on_target(
            &self.catalog,
            model_id,
            profile_id,
            configuration,
            &configured_target,
            &target_inventory,
        )
        .map(|_| ())
        .map_err(DirectWorkloadLaunchError::resolution)
    }

    /// Observes the direct launch target's capabilities, read at the system wall time.
    async fn observe_direct_target_capabilities(
        &self,
        target: &ExecutionTarget,
    ) -> Result<(SiteExecutionTarget, TargetCapabilityInventory), DirectWorkloadLaunchError> {
        // Direct launches run outside a composed backend: the real hardware collection and its
        // stamps follow real wall time.
        #[cfg(test)]
        if let Some((platform, driver)) = &self.test_target_capabilities {
            let accelerator = NodeAcceleratorObservation::nvidia(
                target.managed_node_id.to_string(),
                driver.major().to_string(),
            )
            .with_memory_architecture(Some(dotcore_domain::MemoryArchitecture::Dedicated))
            .with_device_memory("0", Some(34_190_917_632), None)
            .with_host_memory(68_719_476_736, 68_719_476_736);
            return Ok(direct_target_capabilities(
                target,
                self.runtime_adapter(),
                platform.clone(),
                accelerator,
                self.timing.node_control.capability_max_age,
                real_time::wall_now(),
            ));
        }

        let platform = self
            .runtime
            .execution_platform()
            .await
            .map_err(DirectWorkloadLaunchError::resolution)?;
        let hardware = Arc::clone(&self.hardware);
        let snapshot = tokio::task::spawn_blocking(move || hardware.collect_snapshot())
            .await
            .map_err(DirectWorkloadLaunchError::resolution)?;
        Ok(direct_target_capabilities(
            target,
            self.runtime_adapter(),
            platform,
            NodeAcceleratorObservation::from_hardware_snapshot(
                target.managed_node_id.to_string(),
                &snapshot,
                false,
            ),
            self.timing.node_control.capability_max_age,
            real_time::wall_now(),
        ))
    }

    /// Rechecks the actual prepared workload and the pools it would use. No earlier inventory
    /// or capacity decision is a reservation, even while holding the development scope.
    async fn planned_reading(
        &self,
        planned: &qualification::PlannedLaunch,
        launch: &WorkloadLaunch,
        handle: &DevelopmentOwnershipHandle,
    ) -> Result<WorkloadReading, crate::telemetry::workload::Reason> {
        use crate::telemetry::workload::{Platform, Reason, Runtime};
        use dotcore_node_hardware::MemoryPressure;
        use dotcore_proto::dotcore::telemetry::record::v1::MemoryArchitecture;

        if !handle.build.as_ref().is_some_and(|build| {
            !build.development_build
                && build.node_revision == planned.node_revision
                && build.catalog_revision == planned.catalog_revision
        }) {
            return Err(Reason::ProvenanceMismatch);
        }
        let expected = &planned.attempt.expected;
        let machine = handle.machine.as_ref().ok_or(Reason::ReadingMissing)?;
        let (os, arch, architecture) = match expected.platform {
            Platform::DarwinArm64 => ("darwin", "arm64", MemoryArchitecture::Unified),
            Platform::LinuxArm64 => ("linux", "arm64", MemoryArchitecture::Unified),
            Platform::LinuxAmd64 => ("linux", "amd64", MemoryArchitecture::Dedicated),
        };
        if machine.os != os
            || machine.architecture != arch
            || (expected.runtime == Runtime::Native)
                != matches!(
                    self.runtime_adapter(),
                    model_runtime_binding::Adapter::NativeRuntime(_)
                )
            || !expected.matches_inputs(&handle.launch_inputs)
        {
            return Err(Reason::SettingsMismatch);
        }

        let hardware = self.hardware.clone();
        let observe = self.host_memory;
        let (snapshot, host) =
            tokio::task::spawn_blocking(move || (hardware.collect_snapshot(), observe()))
                .await
                .map_err(|_| Reason::ReadingMissing)?;
        let stamp = snapshot
            .observed_at
            .as_ref()
            .and_then(dotcore_site::node::target_inventory::timestamp_to_system_time)
            .ok_or(Reason::ReadingMissing)?;
        let age = real_time::wall_now()
            .duration_since(stamp)
            .map_err(|_| Reason::ReadingStale)?;
        let devices = ResolvedAccelerators::resolve(
            &launch.execution_target.accelerator_device_ids,
            Some(&snapshot),
        )
        .ids;
        let fresh = crate::model::realizer::snapshot_machine(Some(&snapshot), &devices);
        if fresh.gpus.is_empty()
            || fresh.gpus.iter().any(|gpu| {
                gpu.model.is_empty() || gpu.memory_architecture() == MemoryArchitecture::Unspecified
            })
        {
            return Err(Reason::ReadingMissing);
        }
        if fresh.gpus != machine.gpus
            || fresh.host_memory_bytes != machine.host_memory_bytes
            || fresh
                .gpus
                .iter()
                .any(|gpu| gpu.memory_architecture() != architecture)
        {
            return Err(Reason::SettingsMismatch);
        }
        let pools = crate::model::realizer::free_before_start(Some(&snapshot), &devices);
        Ok(WorkloadReading {
            age_ms: Some(
                u32::try_from(age.as_nanos().div_ceil(1_000_000))
                    .map_err(|_| Reason::ReadingStale)?,
            ),
            host_available_bytes: pools.host_bytes,
            device_free_bytes: pools.gpu_bytes.into_iter().min(),
            strict_free_bytes: host.strict_free_bytes,
            pressure: match host.pressure {
                Some(MemoryPressure::Normal) => WorkloadPressure::Normal,
                Some(MemoryPressure::Warning) => WorkloadPressure::Warning,
                Some(MemoryPressure::Critical) => WorkloadPressure::Critical,
                None => WorkloadPressure::Unspecified,
            }
            .into(),
            disk_free_bytes: None,
        })
    }

    /// Captures the workload's execution platform and free memory before startup.
    /// Unavailable hardware readings stay absent.
    async fn machine_before_start(&self, launch: &WorkloadLaunch) -> (PoolBytes, Machine) {
        let devices = &launch.execution_target.accelerator_device_ids;
        let platform = &launch.spec.required_platform;
        let hardware = Arc::clone(&self.hardware);
        let snapshot = tokio::task::spawn_blocking(move || hardware.collect_snapshot())
            .await
            .ok();
        let devices = ResolvedAccelerators::resolve(devices, snapshot.as_ref()).ids;
        let machine = Machine {
            node_id: telemetry::host_name(),
            os: platform.operating_system().to_owned(),
            architecture: platform.architecture().to_owned(),
            ..crate::model::realizer::snapshot_machine(snapshot.as_ref(), &devices)
        };
        (
            crate::model::realizer::free_before_start(snapshot.as_ref(), &devices),
            machine,
        )
    }

    /// Whether the engine caches `launch` attaches exist, by the check deployments use: `None`
    /// when it attaches none, or the runtime can't tell within a short bound, so the check never
    /// holds up the start for long.
    async fn engine_cache_state(&self, launch: &WorkloadLaunch) -> Option<EngineCacheState> {
        let runtime = &self.runtime;
        let check =
            crate::model::realizer::engine_cache_state(&launch.spec.storage, |key| async move {
                runtime.storage_exists(&key).await
            });
        match dotcore_domain::real_time::bound(
            crate::model::realizer::ENGINE_CACHE_CHECK_TIMEOUT,
            check,
        )
        .await
        {
            Ok(Ok(state)) => state,
            Ok(Err(_)) | Err(_) => None,
        }
    }

    /// This machine's hardware, which a measurement of a launched workload reads.
    pub fn hardware(&self) -> Arc<dyn HardwareSnapshotSource + Send + Sync> {
        Arc::clone(&self.hardware)
    }

    /// Pins a Nix engine artifact the snapshot leaves to its hosting node to the store path of this
    /// node's own Nix system, as a SiteNode pins it for a site deployment: the catalog store path
    /// of a locked artifact, or the evaluated path of a development-source package.
    async fn pin_nix_engine(
        &self,
        snapshot: &mut ResolvedLocalModelDeploymentSnapshot,
        cancellation: &CancellationToken,
    ) -> Result<(), DirectWorkloadLaunchError> {
        let Some(engine) = snapshot.engine_artifact.as_mut() else {
            return Ok(());
        };
        let Some(EngineArtifactKind::Nix(nix)) = engine
            .artifact
            .as_ref()
            .and_then(|artifact| artifact.kind.as_ref())
        else {
            return Ok(());
        };
        let Some(source) = pin_source(
            RetainedArtifact::Nix(nix),
            engine.preparation_policy,
            &engine.launch_identity,
        ) else {
            return Ok(());
        };
        let platform = engine.platform.clone().ok_or_else(|| {
            DirectWorkloadLaunchError::Resolution(anyhow::anyhow!(
                "resolved Nix engine artifact has no platform"
            ))
        })?;
        engine.launch_identity = self
            .artifacts
            .resolve_pin(&source, &platform, cancellation.child_token())
            .await
            .map_err(DirectWorkloadLaunchError::EngineArtifact)?;
        Ok(())
    }

    /// Resolves and prepares one workload, then establishes durable ownership before runtime mutation.
    pub async fn launch(
        &self,
        request: DirectWorkloadLaunchRequest,
        cancellation: CancellationToken,
        progress: DevelopmentLaunchProgress,
    ) -> Result<DevelopmentLaunchFacts, DirectWorkloadLaunchError> {
        self.launch_owned(
            request,
            cancellation,
            progress,
            &mut LaunchCustody::default(),
            None,
        )
        .await
    }

    async fn launch_owned(
        &self,
        request: DirectWorkloadLaunchRequest,
        cancellation: CancellationToken,
        progress: DevelopmentLaunchProgress,
        custody: &mut LaunchCustody,
        measurement: Option<ControlledLaunch<'_>>,
    ) -> Result<DevelopmentLaunchFacts, DirectWorkloadLaunchError> {
        let preparation = self.sample_clock.now();
        let measurement_interval_ms = measurement
            .as_ref()
            .map(|measurement| measurement.interval_ms);
        let runtime_owner_id = self.namespace.owner_id(&request.owner_id)?;
        self.validate_runtime()?;
        if request
            .execution_target
            .accelerator_device_ids
            .iter()
            .any(|id| names_every_cdi_device(id))
        {
            return Err(DirectWorkloadLaunchError::EveryAcceleratorDevice);
        }
        let (configured_target, target_inventory) = self
            .observe_direct_target_capabilities(&request.execution_target)
            .await?;
        let selection = select_engine_artifact(
            &self.catalog,
            &request.model_id,
            &request.profile_id,
            &request.configuration,
            &configured_target,
            &target_inventory,
        )
        .map_err(DirectWorkloadLaunchError::resolution)?;
        // The launch uses this reconciled inventory even if identifying the image takes time.
        let capacity_comparison = measurement
            .as_ref()
            .and_then(|measurement| measurement.capacity_comparison)
            .map(|policy| (policy, self.sample_clock.now()));
        let engine_identity = selection
            .resolve_launch_identity(&self.artifacts)
            .await
            .map_err(DirectWorkloadLaunchError::engine_artifact)?;
        let resolution = resolve_local_launch(
            &self.catalog,
            &request.model_id,
            &request.profile_id,
            &request.configuration,
            &configured_target,
            &target_inventory,
            engine_identity.as_ref(),
        )
        .and_then(|resolution| resolution.require_free_memory())
        .map_err(DirectWorkloadLaunchError::resolution)?;
        let capacity_decision = capacity_comparison.map(|(policy, decided_at)| {
            // A direct workload has no site claim authority; an empty namespace proves nothing
            // about competing deployments on the same host.
            let inputs = resolution.record_capacity_inputs(policy, ClaimInventory::Unavailable);
            (decided_at, inputs)
        });
        let (mut snapshot, private) = resolution
            .generate_missing_secrets(self.secret_generator.as_ref())
            .and_then(|resolution| resolution.into_parts())
            .map_err(DirectWorkloadLaunchError::resolution)?;
        self.pin_nix_engine(&mut snapshot, &cancellation).await?;
        let mut resolved = ResolvedModelLaunch::from_local_snapshot(&snapshot)
            .map_err(DirectWorkloadLaunchError::catalog)?;
        resolved
            .bind(private.launch_inputs.as_ref())
            .map_err(DirectWorkloadLaunchError::catalog)?;
        let prepared = self
            .artifacts
            .prepare_model(
                &resolved.artifacts,
                &cancellation,
                None,
                None,
                None,
                &dotcore_artifact::PreparationOutput::discard(),
            )
            .await
            .map_err(DirectWorkloadLaunchError::model_artifacts)?;
        self.artifacts
            .prepare_engine(
                &resolved.engine.preparation(),
                cancellation.clone(),
                &dotcore_artifact::PreparationOutput::discard(),
            )
            .await
            .map_err(DirectWorkloadLaunchError::engine_artifact)?;
        let registry = EngineIntegrationRegistry::production();
        let mut spec = registry
            .materialize_workload(
                &resolved,
                &request.execution_target,
                &prepared.artifacts,
                &runtime_owner_id,
            )
            .map_err(DirectWorkloadLaunchError::materialization)?;
        if measurement_interval_ms.is_some() {
            registry.configure_measurement(&resolved, &mut spec);
        }
        let starts_on_create = self.runtime.starts_on_create();
        // A container command is known before creation; a runtime that starts on create reports
        // the command it resolved with its own host ports.
        let container_command = if starts_on_create {
            None
        } else {
            let command = spec
                .resolve(&ContainerTokens)
                .map_err(DirectWorkloadLaunchError::materialization)?;
            Some(
                std::iter::once(command.executable)
                    .chain(command.arguments)
                    .collect::<Vec<_>>(),
            )
        };
        let mut launch_inputs = resolved.launch_inputs();
        let launch = WorkloadLaunch::new(runtime_owner_id, request.execution_target, spec);
        let before_start = if measurement_interval_ms.is_none() {
            Some(self.machine_before_start(&launch).await)
        } else {
            None
        };
        // Scope custody is always acquired before handle custody so lifecycle operations cannot deadlock.
        custody.scope = Some(if measurement_interval_ms.is_some() {
            ScopeLock::acquire_cancellable(&self.namespace.runtime_scope, cancellation.clone())
                .await?
        } else {
            ScopeLock::acquire(&self.namespace.runtime_scope).await?
        });
        let namespace_evidence = self.runtime.namespace_evidence_count().await?;
        let existing = self.runtime.discover_workloads().await?;
        if namespace_evidence != 0 || !existing.is_empty() {
            return Err(DirectWorkloadLaunchError::NamespaceNotEmpty);
        }
        // Only an engine whose launch keeps a cache waits for the state its start sees.
        if launch_inputs.engine_cache() == EngineCacheState::Unspecified
            && let Some(engine_cache) = self.engine_cache_state(&launch).await
        {
            launch_inputs.engine_cache = engine_cache.into();
        }
        let (free_before_start, machine) = match before_start {
            Some(baseline) => baseline,
            None => self.machine_before_start(&launch).await,
        };
        launch_inputs.free_before_start = Some(free_before_start);
        if measurement_interval_ms.is_some() && cancellation.is_cancelled() {
            return Err(OwnershipHandleError::Cancelled.into());
        }
        let mut prepared = DevelopmentOwnershipHandle::prepared(
            self.namespace.runtime_scope.clone(),
            self.runtime.backend_id().0,
            launch.correlation.owner_id.clone(),
            launch.correlation.reconcile_generation,
            launch.exact_intent_fingerprint(),
            launch_inputs,
            Some(handle::started_context_snapshot(&resolved.snapshot)),
        )?;
        // A measurement without the baseline still records the workload's own readings.
        prepared.host_used_before_launch_bytes =
            dotcore_node_hardware::vram::host_used_bytes().ok();
        prepared.build = Some(Build {
            node_revision: self.build_revision.clone().unwrap_or_default(),
            development_build: self.build_revision.is_none(),
            catalog_revision: snapshot.catalog_revision.clone().unwrap_or_default(),
        });
        prepared.machine = Some(machine);
        custody.handle = Some(if measurement_interval_ms.is_some() {
            OwnershipHandleFile::create_uncontended(&request.handle_path, prepared)?
        } else {
            OwnershipHandleFile::create(&request.handle_path, prepared)?
        });
        let handle = custody.handle.as_mut().expect("retained launch custody");
        progress.mark_ownership_established();
        transition(
            handle,
            DevelopmentOwnershipState::Creating,
            None,
            None,
            None,
        )?;
        if let Some(interval) = measurement_interval_ms {
            if cancellation.is_cancelled() {
                return Err(OwnershipHandleError::Cancelled.into());
            }
            let planned = measurement
                .as_ref()
                .and_then(|m| m.planned.map(|plan| (plan, m.deadline)));
            let reading_start = std::time::Instant::now();
            if let Some((plan, _)) = planned {
                custody.preflight = Some(
                    self.planned_reading(plan, &launch, handle.handle())
                        .await
                        .map_err(DirectWorkloadLaunchError::Withheld)?,
                );
            }
            let checked_at = std::time::Instant::now();
            let sampler = sampler::Sampler::arm(
                self.runtime.clone(),
                self.hardware.clone(),
                &launch,
                handle.handle(),
                interval,
                self.sample_clock.clone(),
                self.readers.clone(),
            )
            .map_err(DirectWorkloadLaunchError::MeasurementSampler)?;
            custody.capacity_decision = capacity_decision.map(|(decided_at, mut inputs)| {
                inputs.since_launch_ms = sampler
                    .epoch()
                    .checked_duration_since(decided_at)
                    .and_then(|elapsed| i64::try_from(elapsed.as_nanos().div_ceil(1_000_000)).ok())
                    .map(|elapsed_ms| -elapsed_ms);
                inputs
            });
            if let Some((plan, deadline)) = planned {
                use crate::telemetry::workload::Reason;
                let reading = custody.preflight.as_mut().expect("planned preflight");
                let elapsed = u32::try_from(reading_start.elapsed().as_nanos().div_ceil(1_000_000))
                    .map_err(|_| DirectWorkloadLaunchError::Withheld(Reason::ReadingStale))?;
                // A stale snapshot can predate this call. Count sampler setup against its
                // remaining freshness budget even when the wall clock changes.
                let setup = u32::try_from(checked_at.elapsed().as_nanos().div_ceil(1_000_000))
                    .map_err(|_| DirectWorkloadLaunchError::Withheld(Reason::ReadingStale))?;
                reading.age_ms = Some(
                    reading
                        .age_ms
                        .and_then(|age| age.checked_add(setup))
                        .ok_or(DirectWorkloadLaunchError::Withheld(Reason::ReadingStale))?
                        .max(elapsed),
                );
                plan.attempt
                    .limits
                    .check(reading)
                    .map_err(DirectWorkloadLaunchError::Withheld)?;
                if cancellation.is_cancelled() {
                    return Err(DirectWorkloadLaunchError::Withheld(Reason::Cancelled));
                }
                if std::time::Instant::now() >= deadline {
                    return Err(DirectWorkloadLaunchError::Withheld(Reason::Deadline));
                }
            }
            custody.sampler = Some(sampler);
        }
        if let Some(sampler) = &custody.sampler {
            sampler.submitting(preparation);
        }
        custody.create_in_flight = true;
        let observer = custody
            .sampler
            .as_mut()
            .filter(|_| starts_on_create)
            .map(|sampler| sampler as &mut dyn dotcore_runtime::WorkloadStartObserver);
        let created = self.runtime.create(&launch, observer).await;
        if let Some(sampler) = &custody.sampler {
            sampler.returned(created.is_ok());
        }
        custody.create_in_flight = measurement_interval_ms.is_some() && created.is_err();
        let (created, exited_on_create) = match created {
            Ok(WorkloadObservation::Stopped { workload, .. }) if !starts_on_create => {
                (workload, false)
            }
            Ok(WorkloadObservation::Running(workload)) if starts_on_create => (workload, false),
            Ok(WorkloadObservation::Stopped { workload, .. })
                if measurement_interval_ms.is_some() =>
            {
                (workload, true)
            }
            Ok(_) => {
                mark_dirty(
                    handle,
                    "Runtime did not report the workload in its created state",
                );
                return Err(DirectWorkloadLaunchError::IdentityMismatch);
            }
            Err(error) => {
                mark_dirty(handle, "Runtime create did not complete conclusively");
                return Err(error.into());
            }
        };
        if !matches_handle_identity(handle.handle(), &created) {
            mark_dirty(
                handle,
                "Runtime launch identity differs from the ownership handle",
            );
            return Err(DirectWorkloadLaunchError::IdentityMismatch);
        }
        transition(
            handle,
            DevelopmentOwnershipState::Created,
            Some(created.workload_id.0.clone()),
            None,
            None,
        )?;
        let created_process = match self.runtime.inspect_process(&created.workload_id).await {
            Ok(process)
                if !process.runtime_process_id.is_empty()
                    && process.process_id.is_some() == (starts_on_create && !exited_on_create)
                    && process.launch_fingerprint == handle.handle().launch_fingerprint =>
            {
                process
            }
            Ok(_) => {
                mark_dirty(
                    handle,
                    "Runtime created process facts differ from the created workload",
                );
                return Err(DirectWorkloadLaunchError::IdentityMismatch);
            }
            Err(error) => {
                mark_dirty(
                    handle,
                    "Runtime created process inspection was inconclusive",
                );
                return Err(error.into());
            }
        };
        transition(
            handle,
            DevelopmentOwnershipState::Created,
            None,
            Some(created_process.runtime_process_id),
            None,
        )?;
        transition(
            handle,
            DevelopmentOwnershipState::Starting,
            None,
            None,
            None,
        )?;
        if exited_on_create {
            return Err(DirectWorkloadLaunchError::NotRunning);
        }
        if measurement_interval_ms.is_some() && cancellation.is_cancelled() {
            return Err(OwnershipHandleError::Cancelled.into());
        }
        let started = if starts_on_create {
            Ok(WorkloadObservation::Running(created.clone()))
        } else {
            let observer = custody
                .sampler
                .as_mut()
                .map(|sampler| sampler as &mut dyn dotcore_runtime::WorkloadStartObserver);
            self.runtime
                .start_workload_observed(&created.workload_id, observer)
                .await
        };
        let observed = match started {
            Ok(WorkloadObservation::Running(observed)) => observed,
            Ok(_) => {
                mark_dirty(
                    handle,
                    "Runtime did not report the workload running after start",
                );
                return Err(DirectWorkloadLaunchError::NotRunning);
            }
            Err(error) => {
                mark_dirty(handle, "Runtime start did not complete conclusively");
                return Err(error.into());
            }
        };
        if !matches_handle_identity(handle.handle(), &observed)
            || observed.workload_id != created.workload_id
        {
            mark_dirty(handle, "Runtime start changed the workload identity");
            return Err(DirectWorkloadLaunchError::IdentityMismatch);
        }
        transition(handle, DevelopmentOwnershipState::Started, None, None, None)?;
        let process = match self.runtime.inspect_process(&observed.workload_id).await {
            Ok(process) => process,
            Err(error) => {
                mark_dirty(
                    handle,
                    "Runtime process inspection did not complete conclusively",
                );
                return Err(error.into());
            }
        };
        let observed_endpoints = development_endpoints(&observed);
        let process_id = process.process_id.ok_or_else(|| {
            mark_dirty(handle, "Runtime reported no running process identity");
            DirectWorkloadLaunchError::IdentityMismatch
        })?;
        if process.runtime_process_id.is_empty()
            || handle.handle().runtime_process_id.as_ref() != Some(&process.runtime_process_id)
            || process_id == 0
            || process.launch_fingerprint != handle.handle().launch_fingerprint
            || process.loopback_endpoints != observed_endpoints
        {
            mark_dirty(
                handle,
                "Runtime process facts differ from the launched workload",
            );
            return Err(DirectWorkloadLaunchError::IdentityMismatch);
        }
        if let Some(sampler) = &custody.sampler {
            sampler.note_running(
                &observed.workload_id,
                &process.runtime_process_id,
                process_id,
                observed.host_process.as_ref(),
            );
        }
        transition(
            handle,
            DevelopmentOwnershipState::Running,
            Some(observed.workload_id.0.clone()),
            Some(process.runtime_process_id.clone()),
            Some(process_id),
        )?;
        let engine = snapshot
            .engine_artifact
            .as_ref()
            .expect("resolved snapshot has an engine artifact");
        let engine_artifact = engine
            .artifact
            .as_ref()
            .expect("resolved snapshot has an engine artifact value");
        let model_artifact = snapshot
            .model_artifact
            .as_ref()
            .expect("resolved snapshot has a model artifact");

        Ok(DevelopmentLaunchFacts {
            format_version: LAUNCH_FACTS_FORMAT_VERSION,
            model_id: request.model_id,
            profile_id: snapshot.profile_id,
            configuration_id: snapshot.configuration_id,
            model_artifact_id: model_artifact.artifact_id.clone(),
            auxiliary_artifact_ids: snapshot
                .auxiliary_artifacts
                .iter()
                .map(|artifact| artifact.auxiliary_artifact_id.clone())
                .collect(),
            resolved_options: snapshot.resolved_options.clone(),
            engine_parameter_values: {
                use dotcore_proto::dotcore::catalog::v1::{ParameterValue, parameter_value};
                let mut values = snapshot.engine_parameter_values.clone().unwrap_or_default();
                values
                    .values
                    .extend(private.parameters.into_iter().map(|p| ParameterValue {
                        parameter_id: p.parameter_id,
                        value: Some(parameter_value::Value::String(p.value)),
                    }));
                values
            },
            engine_release_id: engine.engine_release_id.clone(),
            engine_artifact_id: engine_artifact.artifact_id.clone(),
            engine_version: engine.engine_version.clone(),
            desired_launch_plan: snapshot
                .desired_launch_plan
                .expect("resolved snapshot has a desired launch plan"),
            runtime_backend_id: observed.backend_id,
            workload_id: observed.workload_id,
            correlation: observed.correlation,
            runtime_process_id: process.runtime_process_id,
            process_id,
            materialized_argv: match (container_command, process.command) {
                (Some(command), _) | (None, Some(command)) => command,
                (None, None) => {
                    mark_dirty(handle, "Runtime reported no resolved workload command");
                    return Err(DirectWorkloadLaunchError::IdentityMismatch);
                }
            },
            materialized_mounts: launch.spec.artifacts,
            loopback_endpoints: process.loopback_endpoints,
        })
    }

    /// Re-proves one persisted handle against exact current runtime evidence without mutation.
    pub async fn inspect_handle(
        &self,
        handle_path: &Path,
    ) -> Result<DevelopmentWorkloadInspection, DirectWorkloadTeardownError> {
        let (_scope, transaction, observation) = self.prove_inspection_custody(handle_path).await?;
        let state = match &observation {
            Some((WorkloadObservation::Running(_), _))
                if transaction.handle().state == DevelopmentOwnershipState::Running =>
            {
                DevelopmentInspectionState::Running
            }
            Some((WorkloadObservation::Stopped { .. }, _))
                if transaction.handle().state != DevelopmentOwnershipState::Dirty =>
            {
                DevelopmentInspectionState::Stopped
            }
            None if transaction.handle().state == DevelopmentOwnershipState::Removed => {
                DevelopmentInspectionState::Removed
            }
            _ => DevelopmentInspectionState::Dirty,
        };
        let (workload_id, runtime_process_id, process_id) = observation
            .map(|(_, process)| {
                (
                    Some(process.workload_id),
                    Some(process.runtime_process_id),
                    process.process_id,
                )
            })
            .unwrap_or_default();
        Ok(DevelopmentWorkloadInspection {
            handle: transaction.handle().clone(),
            state,
            workload_id,
            runtime_process_id,
            process_id,
        })
    }

    /// Runs one read-only operation while retaining custody of an exact live workload process.
    /// Runtime and process identity are re-proven after the operation before its result is returned.
    pub async fn with_live_process<T, F, Fut>(
        &self,
        handle_path: &Path,
        cancellation: CancellationToken,
        operation: F,
    ) -> Result<(DevelopmentWorkloadProcessIdentity, T), DirectWorkloadTeardownError>
    where
        F: FnOnce(DevelopmentWorkloadProcessIdentity) -> Fut,
        Fut: Future<Output = T>,
    {
        let (_scope, transaction, observation) = self
            .prove_inspection_custody_cancellable(handle_path, cancellation)
            .await?;
        let identity = live_process_identity(transaction.handle(), observation)?;
        let output = operation(identity.clone()).await;
        let final_observation = self.prove_runtime_identity(transaction.handle()).await?;
        let final_identity = live_process_identity(transaction.handle(), final_observation)?;
        if final_identity != identity {
            return Err(DirectWorkloadTeardownError::Dirty(
                "Runtime workload or process identity changed during the read-only operation"
                    .to_owned(),
            ));
        }
        Ok((identity, output))
    }

    /// Reads bounded diagnostics only after reproving the exact owned runtime identity.
    pub async fn read_logs(
        &self,
        handle_path: &Path,
        maximum_entries: NonZeroU16,
    ) -> Result<RuntimeLogHistory, DirectWorkloadTeardownError> {
        let (scope, transaction, workload_id) = self.prove_log_custody(handle_path).await?;
        let query = RuntimeWorkloadLogQuery::new(
            RuntimeLogSource {
                name: "workload".to_owned(),
                label: "workload".to_owned(),
            },
            RuntimeLogQuery::new(maximum_entries, None)
                .map_err(|error| DirectWorkloadTeardownError::Dirty(error.to_string()))?,
        );
        let history = self
            .runtime
            .read_workload_logs(&workload_id, &query)
            .await
            .map_err(DirectWorkloadTeardownError::Runtime)?;
        drop(transaction);
        drop(scope);
        Ok(history)
    }

    /// Reads engine-reported startup memory facts for the launch of a measurement.
    /// Returns none when the workload's engine has no startup fact extractor.
    pub async fn read_engine_startup_facts(
        &self,
        handle_path: &Path,
        measured_launch: &LaunchKey,
    ) -> Result<Option<EngineFigures>, DirectWorkloadTeardownError> {
        let (scope, transaction, workload_id) = self.prove_log_custody(handle_path).await?;
        confirm_measured_launch(transaction.handle(), measured_launch)?;
        let facts = self
            .engine_startup_facts(transaction.handle(), &workload_id)
            .await;
        drop(transaction);
        drop(scope);
        facts
    }

    async fn engine_startup_facts(
        &self,
        handle: &DevelopmentOwnershipHandle,
        workload_id: &WorkloadId,
    ) -> Result<Option<EngineFigures>, DirectWorkloadTeardownError> {
        let engine_release_id = &handle.launch_inputs.engine_release_id;
        let Some(kind) = self
            .catalog
            .list_engine_releases()
            .into_iter()
            .find(|release| &release.engine_release_id == engine_release_id)
            .and_then(|release| EngineKind::try_from(release.engine_kind).ok())
        else {
            return Ok(None);
        };
        let registry = EngineIntegrationRegistry::production();
        let Some(extractor) = registry
            .integration(kind)
            .ok()
            .and_then(|integration| integration.startup_fact_extractor())
        else {
            return Ok(None);
        };
        let runtime = &self.runtime;
        let facts = engine::startup_facts::read_startup_facts(extractor, |history| async move {
            let query = RuntimeWorkloadLogQuery::new(
                RuntimeLogSource {
                    name: "workload".to_owned(),
                    label: "workload".to_owned(),
                },
                history,
            );
            runtime.read_workload_logs(workload_id, &query).await
        })
        .await
        .map_err(DirectWorkloadTeardownError::Runtime)?;
        Ok(facts.map(|read| read.extracted.facts))
    }

    /// Whether the owned workload's engine failed to start, read once it exited on its own: the
    /// launch line of its failed start when its own output shows it refused to start, with the
    /// typed reason and figures read from its exit and that output, never the output's text.
    /// Without that evidence the exit is left unrecorded with the reason, since the engine may
    /// have become ready first.
    pub async fn read_failed_start(
        &self,
        handle_path: &Path,
    ) -> Result<DevelopmentFailedStart, DirectWorkloadTeardownError> {
        let (scope, transaction, observation) = self.prove_inspection_custody(handle_path).await?;
        let handle = transaction.handle();
        // Only a launched workload that Dotcore never stopped ended on its own.
        let (
            Some((
                WorkloadObservation::Stopped {
                    exit_status,
                    out_of_memory_killed,
                    ..
                },
                process,
            )),
            DevelopmentOwnershipState::Running,
        ) = (observation, handle.state)
        else {
            return Ok(DevelopmentFailedStart::NotExited);
        };
        let refusal = match handle.launch_snapshot.as_ref() {
            Some(snapshot) if !handle.ready_observed => {
                self.startup_refusal(snapshot, &process.workload_id).await
            }
            _ => None,
        };
        let read = failed_start(handle, exit_status, out_of_memory_killed, refusal.as_ref());
        drop(transaction);
        drop(scope);
        Ok(read)
    }

    /// The refusal the stopped workload's engine printed, read from the newest page of its output
    /// within a short bound; none when it printed none or the output can't be read.
    async fn startup_refusal(
        &self,
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
        workload_id: &WorkloadId,
    ) -> Option<StartupRefusal> {
        let query = RuntimeWorkloadLogQuery::new(
            RuntimeLogSource {
                name: "workload".to_owned(),
                label: "workload".to_owned(),
            },
            RuntimeLogQuery::new(
                NonZeroU16::new(dotcore_runtime::MAX_RUNTIME_LOG_ENTRIES)
                    .expect("positive stopped output limit"),
                None,
            )
            .ok()?,
        );
        let history = dotcore_domain::real_time::bound(
            STOPPED_OUTPUT_READ_TIMEOUT,
            self.runtime.read_workload_logs(workload_id, &query),
        )
        .await
        .ok()?
        .ok()?;
        let lines = crate::management_logs::failure_output_lines(
            history.entries,
            &crate::management_logs::ProtectedLogValues::default(),
        );
        EngineIntegrationRegistry::production().startup_refusal(snapshot, &lines.join("\n"))
    }

    /// Reads the context the engine of the running workload started with and applies the
    /// deployment failure rule to it, next to the launch's memory mode and accelerator memory
    /// claim. An engine that isn't ready yet, or hasn't given a context it needs to serve, reads as
    /// pending. A failure is reported in the result so the caller can still show the mode and
    /// claim.
    pub async fn read_started_context(
        &self,
        handle_path: &Path,
    ) -> Result<DevelopmentStartedContext, DirectWorkloadTeardownError> {
        self.read_started_context_under_custody(handle_path, None)
            .await
    }

    /// Reads started context only from the launch the measurement belongs to.
    pub async fn read_measured_started_context(
        &self,
        handle_path: &Path,
        measured_launch: &LaunchKey,
    ) -> Result<DevelopmentStartedContext, DirectWorkloadTeardownError> {
        self.read_started_context_under_custody(handle_path, Some(measured_launch))
            .await
    }

    async fn read_started_context_under_custody(
        &self,
        handle_path: &Path,
        measured_launch: Option<&LaunchKey>,
    ) -> Result<DevelopmentStartedContext, DirectWorkloadTeardownError> {
        let (scope, mut transaction, observation) =
            self.prove_inspection_custody(handle_path).await?;
        if let Some(measured_launch) = measured_launch {
            confirm_measured_launch(transaction.handle(), measured_launch)?;
        }
        let Some((WorkloadObservation::Running(workload), _)) = observation else {
            return Err(DirectWorkloadTeardownError::Dirty(
                "ownership handle has no live running runtime workload".to_owned(),
            ));
        };
        let snapshot = transaction
            .handle()
            .launch_snapshot
            .clone()
            .ok_or_else(|| {
                DirectWorkloadTeardownError::Dirty(
                    "ownership handle records no resolved launch".to_owned(),
                )
            })?;
        let service = engine::http_service(&workload).ok_or_else(|| {
            DirectWorkloadTeardownError::Dirty(
                "runtime reports no http service for the workload".to_owned(),
            )
        })?;
        let registry = EngineIntegrationRegistry::local_engines();
        let binding = registry
            .bind_workload(&snapshot, &transaction.handle().owner_id, service)
            .map_err(|error| {
                DirectWorkloadTeardownError::Dirty(format!(
                    "the workload's engine can't be bound: {error}"
                ))
            })?;
        let (_, cancellation) = crate::inference::inference_cancellation();
        // A probe that can't tell yet is retried by the controller, so it reads as loading here.
        let ready = matches!(
            binding.probe().probe(cancellation).await,
            Ok(EngineReadiness::Ready { served_model_id }) if served_model_id == snapshot.model_id
        );
        if ready {
            note_ready(&mut transaction);
        }
        let read = if ready {
            let output = DevelopmentWorkloadOutput {
                runtime: self.runtime.as_ref(),
                workload_id: &workload.workload_id,
            };
            Some(
                engine::started_context::read_started_context(
                    &registry,
                    &snapshot,
                    &service.access,
                    &output,
                )
                .await,
            )
        } else {
            None
        };
        drop(transaction);
        drop(scope);
        let (pending, started, failure) = match read {
            None | Some(Ok(StartedContextRead::Pending(_))) => (true, None, None),
            Some(Ok(StartedContextRead::Started { context, .. })) => (false, context, None),
            Some(Ok(StartedContextRead::Refused(mismatch)) | Err(mismatch)) => {
                (false, None, Some(mismatch.to_string()))
            }
        };
        let sizing = snapshot.sizing.as_ref();
        Ok(DevelopmentStartedContext {
            memory_mode: snapshot.memory_mode,
            accelerator_memory_claim_bytes: sizing
                .and_then(|sizing| sizing.accelerator_memory_bytes),
            whole_pool_claim: sizing.is_some_and(|sizing| sizing.whole_pool_claim),
            pending,
            started,
            failure,
        })
    }

    /// Opens a cancellable diagnostic stream only after reproving exact runtime custody.
    pub async fn follow_logs(
        &self,
        handle_path: &Path,
        cancellation: CancellationToken,
    ) -> Result<RuntimeLogStream, DirectWorkloadTeardownError> {
        let (scope, transaction, workload_id) = self.prove_log_custody(handle_path).await?;
        let query = RuntimeWorkloadLogFollowQuery::new(
            RuntimeLogSource {
                name: "workload".to_owned(),
                label: "workload".to_owned(),
            },
            RuntimeLogFollowQuery::new(None, cancellation),
        );
        let stream = self
            .runtime
            .follow_workload_logs(&workload_id, query)
            .await
            .map_err(DirectWorkloadTeardownError::Runtime)?;
        let guarded = stream.map(move |event| {
            let _custody = (&scope, &transaction);
            event
        });
        Ok(Box::pin(guarded))
    }

    /// Recovers and removes only the workload proven by the complete ownership handle.
    pub async fn teardown(
        &self,
        handle_path: &Path,
    ) -> Result<DevelopmentOwnershipHandle, DirectWorkloadTeardownError> {
        self.validate_runtime()
            .map_err(|_| DirectWorkloadTeardownError::InvalidRuntime)?;
        let _scope = ScopeLock::acquire(&self.namespace.runtime_scope).await?;
        let mut transaction = OwnershipHandleFile::open(handle_path)?;
        self.teardown_owned(&mut transaction, false).await
    }

    async fn teardown_owned(
        &self,
        transaction: &mut OwnershipHandleFile,
        create_in_flight: bool,
    ) -> Result<DevelopmentOwnershipHandle, DirectWorkloadTeardownError> {
        if transaction.handle().runtime_scope != self.namespace.runtime_scope
            || transaction.handle().runtime_backend_id != self.runtime.backend_id().0
        {
            return Err(DirectWorkloadTeardownError::HandleNamespaceMismatch);
        }
        let namespace_evidence = self.runtime.namespace_evidence_count().await?;
        let observations = self.runtime.discover_workloads().await?;
        if namespace_evidence != observations.len() {
            return dirty_teardown(
                transaction,
                "Runtime scope contains foreign or incomplete ownership evidence",
            );
        }
        let observed = match observations.as_slice() {
            [] => {
                if create_in_flight {
                    return dirty_teardown(
                        transaction,
                        "Runtime create may still complete; recover with the ownership handle",
                    );
                }
                // A retry after an interrupted teardown still owes the runner's storage and network
                // removal.
                if transaction.handle().state != DevelopmentOwnershipState::Removed {
                    self.remove_runner_storage(transaction.handle()).await?;
                    self.runtime.remove_namespace_network().await?;
                }
                transition(
                    transaction,
                    DevelopmentOwnershipState::Removed,
                    None,
                    None,
                    None,
                )?;
                return Ok(transaction.handle().clone());
            }

            [observation] => match exact_observed(observation) {
                Some(observed) => observed,
                None => {
                    return dirty_teardown(
                        transaction,
                        "Runtime scope contains inconclusive ownership evidence",
                    );
                }
            },
            _ => {
                return dirty_teardown(
                    transaction,
                    "Runtime scope contains ambiguous workload evidence",
                );
            }
        };
        if matches!(
            transaction.handle().state,
            DevelopmentOwnershipState::Prepared | DevelopmentOwnershipState::Removed
        ) {
            return dirty_teardown(
                transaction,
                "Runtime evidence is impossible for the persisted ownership state",
            );
        }
        if !matches_handle_identity(transaction.handle(), observed)
            || transaction
                .handle()
                .workload_id
                .as_deref()
                .is_some_and(|id| id != observed.workload_id.0)
        {
            return dirty_teardown(
                transaction,
                "Runtime workload identity differs from the ownership handle",
            );
        }
        let process = match self.runtime.inspect_process(&observed.workload_id).await {
            Ok(process) => process,
            Err(error) => {
                mark_dirty(
                    transaction,
                    "Runtime process identity inspection did not complete conclusively",
                );
                return Err(error.into());
            }
        };
        let active = matches!(
            observations[0],
            WorkloadObservation::Starting(_)
                | WorkloadObservation::Running(_)
                | WorkloadObservation::Unusable { exit: None, .. }
        );
        if process.runtime_process_id.is_empty()
            || process.launch_fingerprint != transaction.handle().launch_fingerprint
            || active && process.process_id.is_none()
            || transaction
                .handle()
                .runtime_process_id
                .as_deref()
                .is_some_and(|id| id != process.runtime_process_id)
            || transaction.handle().process_id.is_some()
                && process.process_id.is_some()
                && transaction.handle().process_id != process.process_id
        {
            return dirty_teardown(
                transaction,
                "Runtime process identity differs from the ownership handle",
            );
        }
        let process_id = transaction.handle().process_id.or(process.process_id);
        transition(
            transaction,
            DevelopmentOwnershipState::Stopping,
            Some(observed.workload_id.0.clone()),
            Some(process.runtime_process_id.clone()),
            process_id,
        )?;
        if !observations[0].is_stopped()
            && !matches!(observations[0], WorkloadObservation::Stopping(_))
            && let Err(error) = self.runtime.stop_workload(&observed.workload_id).await
        {
            mark_dirty(transaction, "Runtime stop did not complete conclusively");
            return Err(error.into());
        }
        let stopped = match self.runtime.inspect_workload(&observed.workload_id).await {
            Ok(stopped) => stopped,
            Err(error) => {
                mark_dirty(
                    transaction,
                    "Runtime stop inspection did not complete conclusively",
                );
                return Err(error.into());
            }
        };
        let Some(stopped_observed) = exact_observed(&stopped)
            .filter(|candidate| matches_handle_identity(transaction.handle(), candidate))
        else {
            return dirty_teardown(
                transaction,
                "Runtime workload identity changed during stop inspection",
            );
        };
        if !stopped.is_stopped() {
            return dirty_teardown(
                transaction,
                "Runtime did not prove the exact workload stopped",
            );
        }
        let stopped_process = match self
            .runtime
            .inspect_process(&stopped_observed.workload_id)
            .await
        {
            Ok(process) => process,
            Err(error) => {
                mark_dirty(
                    transaction,
                    "Runtime stopped-process inspection did not complete conclusively",
                );
                return Err(error.into());
            }
        };
        if stopped_process.runtime_process_id != process.runtime_process_id
            || stopped_process.launch_fingerprint != transaction.handle().launch_fingerprint
        {
            return dirty_teardown(
                transaction,
                "Runtime container identity or launch intent changed after stop",
            );
        }
        transition(
            transaction,
            DevelopmentOwnershipState::Removing,
            Some(observed.workload_id.0.clone()),
            Some(process.runtime_process_id),
            process_id,
        )?;
        if let Err(error) = self.runtime.remove_workload(&observed.workload_id).await {
            mark_dirty(transaction, "Runtime removal did not complete conclusively");
            return Err(error.into());
        }
        let remaining_evidence = self.runtime.namespace_evidence_count().await?;
        let remaining = self.runtime.discover_workloads().await?;
        if remaining_evidence != 0 || !remaining.is_empty() {
            return dirty_teardown(
                transaction,
                "Runtime did not prove the owned workload absent after removal",
            );
        }
        self.remove_runner_storage(transaction.handle()).await?;
        self.runtime.remove_namespace_network().await?;
        transition(
            transaction,
            DevelopmentOwnershipState::Removed,
            Some(observed.workload_id.0.clone()),
            Some(stopped_process.runtime_process_id),
            process_id,
        )?;
        Ok(transaction.handle().clone())
    }

    /// Removes the runner's deployment-scoped storage, keyed by its runtime owner id exactly as
    /// launch attached it from its engine release's storage bindings. Engine-artifact storage is
    /// shared across runs and stays.
    async fn remove_runner_storage(
        &self,
        handle: &DevelopmentOwnershipHandle,
    ) -> Result<(), RuntimeBackendError> {
        let release_id = &handle.launch_inputs.engine_release_id;
        let Some(release) = self
            .catalog
            .list_engine_releases()
            .into_iter()
            .find(|release| &release.engine_release_id == release_id)
        else {
            return Err(RuntimeBackendError::invalid_launch(format!(
                "engine release {release_id:?} of the runner is not in the catalog, so its storage can't be named"
            )));
        };
        let storage = deployment_storage_keys(&release.storage_bindings, &handle.owner_id)
            .map_err(|error| RuntimeBackendError::InvalidLaunch(anyhow::Error::new(error)))?;
        for key in &storage {
            self.runtime.remove_storage(key).await?;
        }
        Ok(())
    }

    async fn prove_log_custody(
        &self,
        handle_path: &Path,
    ) -> Result<(ScopeLock, OwnershipHandleFile, WorkloadId), DirectWorkloadTeardownError> {
        let (scope, transaction, observation) = self.prove_inspection_custody(handle_path).await?;
        let workload_id = observation
            .map(|(_, process)| process.workload_id)
            .ok_or_else(|| {
                DirectWorkloadTeardownError::Dirty(
                    "ownership handle has no live runtime workload".to_owned(),
                )
            })?;
        Ok((scope, transaction, workload_id))
    }

    async fn prove_inspection_custody_cancellable(
        &self,
        handle_path: &Path,
        cancellation: CancellationToken,
    ) -> Result<
        (
            ScopeLock,
            OwnershipHandleFile,
            Option<(WorkloadObservation, ProvenDevelopmentProcess)>,
        ),
        DirectWorkloadTeardownError,
    > {
        self.validate_runtime()
            .map_err(|_| DirectWorkloadTeardownError::InvalidRuntime)?;
        let scope =
            ScopeLock::acquire_cancellable(&self.namespace.runtime_scope, cancellation).await?;
        let transaction = OwnershipHandleFile::open(handle_path)?;
        let observation = self.prove_runtime_identity(transaction.handle()).await?;
        Ok((scope, transaction, observation))
    }

    async fn prove_inspection_custody(
        &self,
        handle_path: &Path,
    ) -> Result<
        (
            ScopeLock,
            OwnershipHandleFile,
            Option<(WorkloadObservation, ProvenDevelopmentProcess)>,
        ),
        DirectWorkloadTeardownError,
    > {
        self.validate_runtime()
            .map_err(|_| DirectWorkloadTeardownError::InvalidRuntime)?;
        let scope = ScopeLock::acquire(&self.namespace.runtime_scope).await?;
        let transaction = OwnershipHandleFile::open(handle_path)?;
        let observation = self.prove_runtime_identity(transaction.handle()).await?;
        Ok((scope, transaction, observation))
    }

    async fn prove_runtime_identity(
        &self,
        handle: &DevelopmentOwnershipHandle,
    ) -> Result<Option<(WorkloadObservation, ProvenDevelopmentProcess)>, DirectWorkloadTeardownError>
    {
        if handle.runtime_scope != self.namespace.runtime_scope
            || handle.runtime_backend_id != self.runtime.backend_id().0
        {
            return Err(DirectWorkloadTeardownError::HandleNamespaceMismatch);
        }
        let namespace_evidence = self.runtime.namespace_evidence_count().await?;
        let observations = self.runtime.discover_workloads().await?;
        if namespace_evidence == 0 && observations.is_empty() {
            if matches!(
                handle.state,
                DevelopmentOwnershipState::Removed | DevelopmentOwnershipState::Dirty
            ) {
                return Ok(None);
            }
            return Err(DirectWorkloadTeardownError::Dirty(
                "Runtime workload is missing for the ownership handle".to_owned(),
            ));
        }
        let Some((observation, observed)) = (namespace_evidence == 1)
            .then_some(observations.as_slice())
            .and_then(|items| items.try_into().ok())
            .and_then(|[observation]: &[WorkloadObservation; 1]| {
                exact_observed(observation).map(|observed| (observation, observed))
            })
        else {
            return Err(DirectWorkloadTeardownError::Dirty(
                "Runtime scope contains missing, foreign, or ambiguous workload evidence"
                    .to_owned(),
            ));
        };
        if !matches_handle_identity(handle, observed)
            || handle.workload_id.as_deref() != Some(&observed.workload_id.0)
        {
            return Err(DirectWorkloadTeardownError::Dirty(
                "Runtime workload identity differs from the ownership handle".to_owned(),
            ));
        }
        let process = self.runtime.inspect_process(&observed.workload_id).await?;
        let active = matches!(
            observation,
            WorkloadObservation::Starting(_) | WorkloadObservation::Running(_)
        );
        if process.runtime_process_id.is_empty()
            || process.launch_fingerprint != handle.launch_fingerprint
            || handle.runtime_process_id.as_deref() != Some(&process.runtime_process_id)
            || active && process.process_id.is_none()
            || handle.process_id.is_some()
                && process.process_id.is_some()
                && handle.process_id != process.process_id
        {
            return Err(DirectWorkloadTeardownError::Dirty(
                "Runtime process identity differs from the ownership handle".to_owned(),
            ));
        }
        Ok(Some((
            observation.clone(),
            ProvenDevelopmentProcess {
                workload_id: observed.workload_id.clone(),
                runtime_process_id: process.runtime_process_id,
                process_id: process.process_id,
            },
        )))
    }

    /// Model runtime binding of the development target, which decides the artifact kinds it can
    /// launch: container images through Docker, or native Nix packages.
    fn runtime_adapter(&self) -> model_runtime_binding::Adapter {
        if self.runtime.backend_id().0 == dotcore_runtime_backends::native::BACKEND_ID {
            model_runtime_binding::Adapter::NativeRuntime(
                dotcore_proto::dotcore::site::v1::NativeRuntimeAdapter {
                    workload_lifetime:
                        dotcore_proto::dotcore::site::v1::NativeWorkloadLifetime::Persistent as i32,
                },
            )
        } else {
            model_runtime_binding::Adapter::DockerRuntime(Default::default())
        }
    }

    fn validate_runtime(&self) -> Result<(), DirectWorkloadLaunchError> {
        let backend = self.runtime.backend_id().0;
        if backend != DOCKER_RUNTIME_BACKEND_ID
            && backend != dotcore_runtime_backends::native::BACKEND_ID
        {
            return Err(DirectWorkloadLaunchError::InvalidRuntime);
        }
        Ok(())
    }
}

fn direct_target_capabilities(
    target: &ExecutionTarget,
    adapter: model_runtime_binding::Adapter,
    platform: dotcore_domain::ExecutionPlatform,
    accelerator: NodeAcceleratorObservation,
    capability_max_age: Duration,
    observed_at: SystemTime,
) -> (SiteExecutionTarget, TargetCapabilityInventory) {
    let execution_target_id = "development-target";
    let development_target = SiteExecutionTarget {
        execution_target_id: execution_target_id.to_owned(),
        display_name: "Development target".to_owned(),
        site_node_id: target.managed_node_id.to_string(),
        platform: Some(platform.to_oci_platform()),
        accelerator_device_ids: target.accelerator_device_ids.clone(),
        runtime_binding: Some(RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
            adapter: Some(adapter),
        })),
    };
    // The target's accelerator selectors pick the observed devices whose models and memory the
    // hardware class and capacity read.
    let inventory = TargetCapabilityReconciler::reconcile(
        [&development_target],
        [RuntimePlatformObservation::available_at(
            execution_target_id,
            platform,
            observed_at,
        )],
        [accelerator],
        capability_max_age,
        observed_at,
    );
    (development_target, inventory)
}

/// Invocation-local proof that the current launch established new handle custody.
#[derive(Clone, Debug, Default)]
pub struct DevelopmentLaunchProgress {
    ownership_established: Arc<AtomicBool>,
}

impl DevelopmentLaunchProgress {
    pub fn ownership_established(&self) -> bool {
        self.ownership_established.load(Ordering::Acquire)
    }

    fn mark_ownership_established(&self) {
        self.ownership_established.store(true, Ordering::Release);
    }
}

/// Exact current inspection state after runtime identity proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DevelopmentInspectionState {
    Running,

    Stopped,

    Removed,

    Dirty,
}

/// Persisted handle and exact current state for one inspected workload.
#[derive(Clone, Debug, PartialEq)]
pub struct DevelopmentWorkloadInspection {
    pub handle: DevelopmentOwnershipHandle,
    pub state: DevelopmentInspectionState,
    pub workload_id: Option<WorkloadId>,
    pub runtime_process_id: Option<String>,
    pub process_id: Option<u32>,
}

/// What a running development workload's engine started with, next to how its launch sized memory.
#[derive(Clone, Debug, PartialEq)]
pub struct DevelopmentStartedContext {
    pub memory_mode: Option<DeploymentMemoryMode>,

    /// Accelerator memory the launch claimed, from sizing or the whole pool.
    pub accelerator_memory_claim_bytes: Option<u64>,

    /// Whether the claim is the whole memory pool rather than an estimate from sizing.
    pub whole_pool_claim: bool,

    /// Whether the engine isn't ready yet, or hasn't given a context it needs to serve, so nothing
    /// was read yet.
    pub pending: bool,

    /// What the engine started with; none when it reports nothing or the read is pending.
    pub started: Option<StartedContext>,

    /// Why the engine can't serve the launch: it started below the launch's context per request.
    pub failure: Option<String>,
}

/// What a development workload's exit says about its start, read before teardown removes it.
#[derive(Clone, Debug, PartialEq)]
pub enum DevelopmentFailedStart {
    /// The engine still runs, Dotcore stopped it, or the workload is gone.
    NotExited,

    /// The engine refused to start: the launch line of its failed start.
    Failed(Box<RecordLine>),

    /// The engine exited on its own, but nothing shows it never became ready, so its exit is not
    /// recorded as a failed start.
    Unrecorded(&'static str),
}

/// Exact live workload and process identity held under development custody.
/// These facts are stable across one successful read-only operation.
#[derive(Clone, Debug, PartialEq)]
pub struct DevelopmentWorkloadProcessIdentity {
    pub runtime_scope: String,
    pub runtime_backend_id: String,
    pub owner_id: String,
    pub generation: u64,
    /// Independent of the workload's runtime generation; one value per development launch.
    pub telemetry_generation: u64,
    pub launch_fingerprint: String,
    pub workload_id: WorkloadId,
    pub runtime_process_id: String,
    pub process_id: u32,
    pub launch_inputs: LaunchInputs,
    /// The execution target, when recorded in the ownership handle.
    pub platform: Option<ExecutionPlatform>,
    /// The host's used memory read just before the launch, when it was read.
    pub host_used_before_launch_bytes: Option<u64>,
    /// Dotcore and catalog revisions behind the launch, when the handle holds them.
    pub build: Option<Build>,
}

impl DevelopmentWorkloadProcessIdentity {
    /// Where the workload's own host memory is read: its container's, under Docker.
    pub fn workload_host_memory(&self) -> WorkloadHostMemory {
        if self.runtime_backend_id == DOCKER_RUNTIME_BACKEND_ID {
            WorkloadHostMemory::Container
        } else {
            WorkloadHostMemory::Unread
        }
    }
}

/// Exact caller-selected inputs for one private development launch.
pub struct DirectWorkloadLaunchRequest {
    pub handle_path: PathBuf,
    pub owner_id: String,
    pub model_id: CatalogModelId,
    pub profile_id: String,
    pub configuration: LocalModelDeploymentConfiguration,
    pub execution_target: ExecutionTarget,
}

/// Engine parameters and model options one local launch takes, as its catalog declares them.
#[derive(Clone, Debug, PartialEq)]
pub struct DevelopmentLaunchParameters {
    /// Engine parameters of the selected engine release.
    pub engine_parameters: Vec<ParameterDefinition>,

    /// Options of the selected engine configuration.
    pub options: Vec<ModelConfigurationOption>,
}

/// Private construction inputs for a local development facade.
pub struct DirectWorkloadFacadeConfig {
    pub master_catalog_root: PathBuf,
    pub development_catalog_root: Option<PathBuf>,
    /// Flake `self` Nix engine artifacts are evaluated and built from, when any.
    pub development_source: Option<String>,

    /// Catalog path supplied by the package alongside its build revision.
    pub bundled_catalog_root: Option<PathBuf>,
    /// Dotcore source revision of the build running the workload.
    pub build_revision: Option<String>,
    pub cache_root: PathBuf,
    pub runtime_scope: String,
    pub runtime: DevelopmentRuntimeChoice,
}

/// Runtime a development facade launches its workload through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevelopmentRuntimeChoice {
    /// Docker containers, with NVIDIA devices passed through `accelerator_transport`.
    Docker {
        accelerator_transport: DevelopmentAcceleratorTransport,
    },

    /// Native host processes held by the launcher at `launcher`, or the one beside this
    /// executable.
    Native { launcher: Option<PathBuf> },
}

/// SiteNode id native development workloads record; a native development launch targets it.
pub const DEVELOPMENT_NODE_ID: &str = "local-node";

/// Opens the native runtime of a development scope: its own state directory under the cache,
/// its workloads recording the scope as site and execution target, and artifacts only from the
/// model cache. Workloads are persistent, so they outlive the command that launched them.
fn native_development_runtime(
    namespace: &DevelopmentRuntimeNamespace,
    cache_root: &Path,
    model_artifacts: PathBuf,
    launcher: Option<&Path>,
    timing: NativeTiming,
) -> Result<dotcore_runtime_backends::native::NativeRuntimeBackend, DirectWorkloadLaunchError> {
    let launcher =
        dotcore_runtime_backends::native::resolve_launcher(launcher).map_err(|error| {
            DirectWorkloadLaunchError::Runtime(RuntimeBackendError::native_with_source(
                "resolve the native workload launcher",
                error,
            ))
        })?;
    let config = dotcore_runtime_backends::native::NativeRuntimeConfig {
        state_root: dotcore_runtime_backends::native::NativeStateRoot::for_site(
            cache_root.join("development-native"),
        ),
        store_root: PathBuf::from(dotcore_runtime_backends::native::DEFAULT_STORE_ROOT),
        approved_artifact_root: model_artifacts,
        site_id: namespace.runtime_scope.clone(),
        site_node_id: dotcore_domain::SiteNodeId::parse(DEVELOPMENT_NODE_ID)
            .expect("valid development node id"),
        execution_target_id: namespace.runtime_scope.clone(),
        lifetime: dotcore_runtime_backends::native::NativeWorkloadLifetime::Persistent,
    };
    Ok(dotcore_runtime_backends::native::NativeRuntimeBackend::new(
        config, launcher, timing,
    )?)
}

/// NVIDIA device transport used by the private development Docker runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevelopmentAcceleratorTransport {
    Cdi,

    LegacyNvidia,
}

#[derive(Clone, Debug)]
struct ProvenDevelopmentProcess {
    workload_id: WorkloadId,
    runtime_process_id: String,
    process_id: Option<u32>,
}

#[derive(Clone, Debug)]
struct DevelopmentRuntimeNamespace {
    runtime_scope: String,
}

impl DevelopmentRuntimeNamespace {
    fn derive(runtime_scope: &str) -> Result<Self, DirectWorkloadLaunchError> {
        validate_development_identity(runtime_scope)?;
        Ok(Self {
            runtime_scope: format!(
                "development-{}",
                digest_prefix(DEVELOPMENT_RUNTIME_SCOPE_DOMAIN, &[runtime_scope], 48)
            ),
        })
    }

    fn owner_id(&self, owner_id: &str) -> Result<String, DirectWorkloadLaunchError> {
        validate_development_identity(owner_id)?;
        Ok(format!(
            "runner-{}",
            digest_prefix(
                DEVELOPMENT_RUNTIME_OWNER_DOMAIN,
                &[&self.runtime_scope, owner_id],
                56
            )
        ))
    }
}

/// Versioned private facts for the exact launched workload and process.
#[derive(Clone, Debug, PartialEq)]
pub struct DevelopmentLaunchFacts {
    pub format_version: u32,
    pub model_id: CatalogModelId,
    pub profile_id: String,
    pub configuration_id: String,
    pub model_artifact_id: String,
    pub auxiliary_artifact_ids: Vec<String>,
    pub resolved_options: Vec<ResolvedModelOption>,
    pub engine_parameter_values: ParameterValues,
    pub engine_release_id: String,
    pub engine_artifact_id: String,
    pub engine_version: String,
    pub desired_launch_plan: PortableModelLaunchPlan,
    pub runtime_backend_id: RuntimeBackendId,
    pub workload_id: WorkloadId,
    pub correlation: WorkloadCorrelation,
    pub runtime_process_id: String,
    pub process_id: u32,
    pub materialized_argv: Vec<String>,
    pub materialized_mounts: Vec<WorkloadArtifactBinding>,
    pub loopback_endpoints: Vec<DevelopmentLoopbackEndpoint>,
}

/// One exact loopback-only endpoint assigned to the transient workload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevelopmentLoopbackEndpoint {
    pub port_name: String,
    pub host: String,
    pub host_port: u16,
}

/// Runtime-specific process facts kept outside the owner-neutral runtime contract: a stable
/// runtime identity (a container ID, or a native workload's id), the host process while it runs,
/// the recorded launch intent, and, for runtimes that resolve it themselves, the command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DevelopmentProcessFacts {
    pub(crate) runtime_process_id: String,
    pub(crate) process_id: Option<u32>,
    pub(crate) launch_fingerprint: String,
    pub(crate) command: Option<Vec<String>>,
    pub(crate) loopback_endpoints: Vec<DevelopmentLoopbackEndpoint>,
}

pub(crate) trait DevelopmentRuntime: RuntimeBackend {
    fn namespace_evidence_count<'a>(&'a self) -> RuntimeFuture<'a, usize>;

    /// Proves accelerator process membership for one controlled sample.
    fn measurement_processes(
        &self,
        _runtime_id: &str,
        root: HostProcessIdentity,
        _rows: &mut AcceleratorProcessObservation,
    ) -> Option<BTreeSet<HostProcessIdentity>> {
        Some(BTreeSet::from([root]))
    }
    /// Reports memory from the exact launch before a runtime that starts on create returns.
    fn observe_creating_memory<'a>(
        &'a self,
        _correlation: &'a dotcore_runtime::WorkloadCorrelation,
        _fingerprint: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Option<dotcore_runtime::ProcessMemoryObservation>>
    {
        Box::pin(std::future::ready(None))
    }

    /// Whether creating a workload also starts it. A runtime that does not leaves the created
    /// workload stopped until an explicit start, so custody covers the stopped container first.
    fn starts_on_create(&self) -> bool {
        false
    }

    /// Creates the workload: stopped, or running when the runtime starts on create.
    fn create<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
        observer: Option<&'a mut dyn dotcore_runtime::WorkloadStartObserver>,
    ) -> RuntimeFuture<'a, WorkloadObservation>;

    fn inspect_process<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, DevelopmentProcessFacts>;

    /// Removes the network the namespace's workloads ran on, once none is left. A runtime that
    /// gives them no network of their own has nothing to remove.
    fn remove_namespace_network<'a>(&'a self) -> RuntimeFuture<'a, ()> {
        Box::pin(std::future::ready(Ok(())))
    }
}

impl DevelopmentRuntime for dotcore_runtime_backends::docker::DockerRuntimeBackend {
    fn measurement_processes(
        &self,
        container_id: &str,
        root: HostProcessIdentity,
        rows: &mut AcceleratorProcessObservation,
    ) -> Option<BTreeSet<HostProcessIdentity>> {
        dotcore_node_hardware::cgroup_memory::container_accelerator_members(
            container_id,
            &root,
            rows,
        )
    }
    fn namespace_evidence_count<'a>(&'a self) -> RuntimeFuture<'a, usize> {
        Box::pin(self.development_namespace_evidence_count())
    }

    fn create<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
        _: Option<&'a mut dyn dotcore_runtime::WorkloadStartObserver>,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        Box::pin(self.create_development_workload(workload))
    }

    fn inspect_process<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, DevelopmentProcessFacts> {
        Box::pin(async move {
            let process: dotcore_runtime_backends::docker::DockerDevelopmentProcess =
                self.inspect_development_process(workload_id).await?;
            Ok(DevelopmentProcessFacts {
                runtime_process_id: process.container_id,
                process_id: process.process_id,
                launch_fingerprint: process.launch_fingerprint,
                command: None,
                loopback_endpoints: process
                    .loopback_endpoints
                    .into_iter()
                    .map(|endpoint| DevelopmentLoopbackEndpoint {
                        port_name: endpoint.port_name,
                        host: LOOPBACK_HOST.to_owned(),
                        host_port: endpoint.host_port,
                    })
                    .collect(),
            })
        })
    }

    fn remove_namespace_network<'a>(&'a self) -> RuntimeFuture<'a, ()> {
        Box::pin(self.remove_development_network())
    }
}

impl DevelopmentRuntime for dotcore_runtime_backends::native::NativeRuntimeBackend {
    fn observe_creating_memory<'a>(
        &'a self,
        correlation: &'a dotcore_runtime::WorkloadCorrelation,
        fingerprint: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Option<dotcore_runtime::ProcessMemoryObservation>>
    {
        Box::pin(self.observe_development_launch_memory(correlation, fingerprint))
    }
    fn namespace_evidence_count<'a>(&'a self) -> RuntimeFuture<'a, usize> {
        Box::pin(self.workload_directory_count())
    }

    fn starts_on_create(&self) -> bool {
        true
    }

    fn create<'a>(
        &'a self,
        workload: &'a WorkloadLaunch,
        observer: Option<&'a mut dyn dotcore_runtime::WorkloadStartObserver>,
    ) -> RuntimeFuture<'a, WorkloadObservation> {
        self.create_workload_observed(workload, observer)
    }

    fn inspect_process<'a>(
        &'a self,
        workload_id: &'a WorkloadId,
    ) -> RuntimeFuture<'a, DevelopmentProcessFacts> {
        Box::pin(async move {
            let process = self.workload_process(workload_id).await?;
            Ok(DevelopmentProcessFacts {
                // A native workload's directory is its stable runtime identity while it exists.
                runtime_process_id: workload_id.0.clone(),
                process_id: process.process_id,
                launch_fingerprint: process.launch_fingerprint,
                command: Some(process.command),
                loopback_endpoints: process
                    .loopback_endpoints
                    .into_iter()
                    .map(|endpoint| DevelopmentLoopbackEndpoint {
                        port_name: endpoint.port_name,
                        host: LOOPBACK_HOST.to_owned(),
                        host_port: endpoint.host_port,
                    })
                    .collect(),
            })
        })
    }
}

/// Failures while launching one private transient development workload.
#[derive(Debug, thiserror::Error)]
pub enum DirectWorkloadLaunchError {
    #[error("planned launch withheld: {0:?}")]
    Withheld(crate::telemetry::workload::Reason),
    #[error("direct development scope and owner identities must be safe lowercase identifiers")]
    InvalidDevelopmentIdentity,

    #[error(
        "direct development path is not an absolute normal path with only real directory ancestors"
    )]
    UnsafePath,

    #[error("direct development workloads require the Docker or native runtime")]
    InvalidRuntime,

    #[error("could not start the controlled memory sampler")]
    MeasurementSampler(#[source] std::io::Error),

    #[error(
        "direct development workloads must name individual accelerator devices, not every device"
    )]
    EveryAcceleratorDevice,

    #[error("could not load or validate direct development catalog: {0}")]
    Catalog(#[source] anyhow::Error),

    #[error("could not resolve direct development launch: {0}")]
    Resolution(#[source] anyhow::Error),

    #[error("could not connect direct development OCI preparation: {0}")]
    OciClient(#[source] anyhow::Error),

    #[error("could not prepare direct development model artifacts: {0}")]
    ModelArtifacts(#[source] anyhow::Error),

    #[error("could not prepare direct development engine artifact: {0}")]
    EngineArtifact(#[source] anyhow::Error),

    #[error("could not materialize direct development workload: {0}")]
    Materialization(#[source] anyhow::Error),

    #[error("direct development runtime operation failed: {0}")]
    Runtime(#[from] RuntimeBackendError),

    #[error("reserved direct development runtime namespace is not empty")]
    NamespaceNotEmpty,

    #[error("direct development runtime did not report a running workload")]
    NotRunning,

    #[error("direct development runtime facts do not match the launched workload")]
    IdentityMismatch,

    #[error("direct development ownership handle failed: {0}")]
    OwnershipHandle(#[from] OwnershipHandleError),
}

/// Failures while recovering or tearing down one exact development workload.
#[derive(Debug, thiserror::Error)]
pub enum DirectWorkloadTeardownError {
    #[error("direct development workloads require the Docker or native runtime")]
    InvalidRuntime,

    #[error("ownership handle does not belong to this reserved runtime namespace")]
    HandleNamespaceMismatch,

    #[error("Runtime ownership evidence is missing, foreign, duplicate, or ambiguous")]
    AmbiguousEvidence,

    #[error("Runtime ownership evidence changed during exact teardown")]
    AlteredEvidence,

    #[error("cleanup remains dirty and requires inspection: {0}")]
    Dirty(String),

    #[error("direct development runtime operation failed: {0}")]
    Runtime(#[from] RuntimeBackendError),

    #[error("direct development ownership handle failed: {0}")]
    OwnershipHandle(#[from] OwnershipHandleError),
}

fn live_process_identity(
    handle: &DevelopmentOwnershipHandle,
    observation: Option<(WorkloadObservation, ProvenDevelopmentProcess)>,
) -> Result<DevelopmentWorkloadProcessIdentity, DirectWorkloadTeardownError> {
    let Some((WorkloadObservation::Running(_), process)) = observation else {
        return Err(DirectWorkloadTeardownError::Dirty(
            "ownership handle has no live running runtime process".to_owned(),
        ));
    };
    if handle.state != DevelopmentOwnershipState::Running {
        return Err(DirectWorkloadTeardownError::Dirty(
            "ownership handle is not in the running state".to_owned(),
        ));
    }
    let process_id = process.process_id.ok_or_else(|| {
        DirectWorkloadTeardownError::Dirty(
            "owned runtime workload has no live process identity".to_owned(),
        )
    })?;
    Ok(DevelopmentWorkloadProcessIdentity {
        runtime_scope: handle.runtime_scope.clone(),
        runtime_backend_id: handle.runtime_backend_id.clone(),
        owner_id: handle.owner_id.clone(),
        generation: handle.generation,
        telemetry_generation: handle.telemetry_generation(),
        launch_fingerprint: handle.launch_fingerprint.clone(),
        workload_id: process.workload_id,
        runtime_process_id: process.runtime_process_id,
        process_id,
        launch_inputs: handle.launch_inputs.clone(),
        platform: handle.machine.as_ref().and_then(|machine| {
            ExecutionPlatform::normalize(&machine.os, &machine.architecture).ok()
        }),
        host_used_before_launch_bytes: handle.host_used_before_launch_bytes,
        build: handle.build.clone(),
    })
}

fn confirm_measured_launch(
    handle: &DevelopmentOwnershipHandle,
    measured_launch: &LaunchKey,
) -> Result<(), DirectWorkloadTeardownError> {
    if telemetry::handle_launch_key(handle) != *measured_launch {
        return Err(DirectWorkloadTeardownError::Dirty(
            "ownership handle no longer describes the measured launch".to_owned(),
        ));
    }
    Ok(())
}

fn transition(
    transaction: &mut OwnershipHandleFile,
    state: DevelopmentOwnershipState,
    workload_id: Option<String>,
    runtime_process_id: Option<String>,
    process_id: Option<u32>,
) -> Result<(), OwnershipHandleError> {
    let mut next = transaction.handle().clone();
    next.state = state;
    next.workload_id = workload_id.or(next.workload_id);
    next.runtime_process_id = runtime_process_id.or(next.runtime_process_id);
    next.process_id = process_id.or(next.process_id);
    next.dirty_reason = None;
    transaction.replace(next)
}

/// The failed start an exit of the engine owned by `handle` reads as. Only the engine's own typed
/// refusal to start proves it never became ready: an exit code or an out-of-memory kill can come
/// as well after it served, and a missing record is better than a wrong one.
fn failed_start(
    handle: &DevelopmentOwnershipHandle,
    exit_status: Option<i64>,
    out_of_memory_killed: bool,
    refusal: Option<&StartupRefusal>,
) -> DevelopmentFailedStart {
    if handle.ready_observed {
        return DevelopmentFailedStart::Unrecorded(
            "the engine was seen ready before it exited, so it did not fail to start",
        );
    }
    let Some(refusal) = refusal else {
        return DevelopmentFailedStart::Unrecorded(
            "the engine exited without refusing to start in its output, so it may have become ready first",
        );
    };
    let failure =
        crate::model::realizer::startup_failure(exit_status, out_of_memory_killed, Some(refusal));
    DevelopmentFailedStart::Failed(Box::new(telemetry::failed_start_line(handle, failure)))
}

/// Keeps in the handle that a read saw the engine ready, so a later exit is never taken for a
/// failed start. A failed write leaves the exit unrecorded at worst, so it never fails the read.
fn note_ready(transaction: &mut OwnershipHandleFile) {
    if transaction.handle().ready_observed {
        return;
    }
    let mut ready = transaction.handle().clone();
    ready.ready_observed = true;
    let _ = transaction.replace(ready);
}

fn mark_dirty(transaction: &mut OwnershipHandleFile, reason: &str) {
    let mut dirty = transaction.handle().clone();
    dirty.state = DevelopmentOwnershipState::Dirty;
    dirty.dirty_reason = Some(reason.to_owned());
    let _ = transaction.replace(dirty);
}

fn dirty_teardown(
    transaction: &mut OwnershipHandleFile,
    reason: &str,
) -> Result<DevelopmentOwnershipHandle, DirectWorkloadTeardownError> {
    mark_dirty(transaction, reason);
    Err(DirectWorkloadTeardownError::Dirty(reason.to_owned()))
}

fn exact_observed(observation: &WorkloadObservation) -> Option<&dotcore_runtime::ObservedWorkload> {
    match observation {
        WorkloadObservation::Starting(observed)
        | WorkloadObservation::Running(observed)
        | WorkloadObservation::Stopping(observed)
        | WorkloadObservation::Absent(observed) => Some(observed),
        WorkloadObservation::Stopped { workload, .. }
        | WorkloadObservation::Unusable { workload, .. } => Some(workload),
        WorkloadObservation::Unknown { .. } => None,
    }
}

fn matches_handle_identity(
    handle: &DevelopmentOwnershipHandle,
    observed: &dotcore_runtime::ObservedWorkload,
) -> bool {
    observed.backend_id.0 == handle.runtime_backend_id
        && observed.correlation.owner_id == handle.owner_id
        && observed.correlation.reconcile_generation == handle.generation
}

fn development_endpoints(
    observed: &dotcore_runtime::ObservedWorkload,
) -> Vec<DevelopmentLoopbackEndpoint> {
    observed
        .loopback_endpoints
        .iter()
        .map(|endpoint| DevelopmentLoopbackEndpoint {
            port_name: endpoint.port_name.clone(),
            host: LOOPBACK_HOST.to_owned(),
            host_port: endpoint.host_port,
        })
        .collect()
}

fn validate_operation_path(path: &Path) -> Result<(), DirectWorkloadLaunchError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(DirectWorkloadLaunchError::UnsafePath);
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(DirectWorkloadLaunchError::UnsafePath);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return Err(DirectWorkloadLaunchError::UnsafePath),
        }
    }
    Ok(())
}

fn validate_development_identity(value: &str) -> Result<(), DirectWorkloadLaunchError> {
    if value.is_empty()
        || value.len() > 128
        || !value.as_bytes()[0].is_ascii_lowercase()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(DirectWorkloadLaunchError::InvalidDevelopmentIdentity);
    }
    Ok(())
}

fn digest_prefix(domain: &[u8], values: &[&str], length: usize) -> String {
    let mut digest = Sha256::new();
    digest.update(domain);
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            digest.update([0]);
        }
        digest.update(value.as_bytes());
    }
    hex::encode(digest.finalize())[..length].to_owned()
}

impl DirectWorkloadLaunchError {
    fn catalog(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Catalog(anyhow::Error::new(error))
    }

    fn resolution(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Resolution(anyhow::Error::new(error))
    }

    fn oci_client(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::OciClient(anyhow::Error::new(error))
    }

    fn model_artifacts(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::ModelArtifacts(anyhow::Error::new(error))
    }

    fn engine_artifact(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::EngineArtifact(anyhow::Error::new(error))
    }

    fn materialization(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Materialization(anyhow::Error::new(error))
    }
}

/// The log output of one development workload, read through its runtime.
struct DevelopmentWorkloadOutput<'a> {
    runtime: &'a dyn DevelopmentRuntime,
    workload_id: &'a WorkloadId,
}

impl engine::started_context::StartupOutput for DevelopmentWorkloadOutput<'_> {
    fn read_page<'a>(
        &'a self,
        query: RuntimeLogQuery,
    ) -> crate::inference::InferenceFuture<'a, anyhow::Result<RuntimeLogHistory>> {
        Box::pin(async move {
            let query = RuntimeWorkloadLogQuery::new(
                RuntimeLogSource {
                    name: "workload".to_owned(),
                    label: "workload".to_owned(),
                },
                query,
            );
            Ok(self
                .runtime
                .read_workload_logs(self.workload_id, &query)
                .await?)
        })
    }
}
