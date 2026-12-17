//! Builds the telemetry record line of one development workload VRAM measurement: the peak of its
//! readings under the load the run sent, with the launch inputs kept with the workload's ownership
//! handle, the measuring host and GPU, the context the engine started with, and the figures it
//! reported while starting.
//!
//! The first measurement of a launch is its launch line; a later one of the same launch is a
//! memory line, since a development launch has one launch line. A launch whose engine refused to
//! start, by its own output, gets a failed start's launch line instead; another exit gets none,
//! since the engine may have become ready before it. The line names the measuring
//! host instead of a site node, since development workloads run outside any site, and has no
//! ready time.

use std::time::Duration;

use dotcore_domain::ExecutionPlatform;
use dotcore_node_hardware::vram::{VramGpuMemory, VramObservation};
use dotcore_proto::dotcore::{
    model::v1::StartedContext as ModelStartedContext,
    telemetry::record::v1::{
        AttributedScope, CatalogOrigin, DevelopmentObservation, DevelopmentRun, Eligibility, Gpu,
        HostMemoryMethod, LaunchKey, LaunchLine, LaunchSource, Machine, MemoryArchitecture,
        MemoryLine, MemoryMethod, MemoryPeak, RecordLine, StartedContext, Startup, StartupFailure,
        StartupOutcome, record_line::Line, startup::EngineFigures,
    },
};
use sysinfo::System;

use super::{
    DevelopmentOwnershipHandle, DevelopmentWorkloadProcessIdentity, readings::MeasurementReadings,
};

/// Engine start number of a development launch: each generation starts its engine once.
const DEVELOPMENT_ENGINE_START: u64 = 1;

/// What one development measurement adds to the launch's record line.
pub struct Measurement<'a> {
    /// The sampler's observation, which names the measured GPU and the reading interval.
    pub observation: &'a VramObservation,

    /// The readings taken at each of the observation's samples.
    pub readings: &'a MeasurementReadings,

    /// The context the engine reported it started with, when it was read.
    pub started_context: Option<ModelStartedContext>,

    /// The figures the engine reported while starting, when its engine reports any.
    pub engine_figures: Option<EngineFigures>,
}

/// Builds the record line of one development measurement on this host: the launch's line when
/// `launch_recorded` is false, else a memory line of the launch already recorded.
pub fn measurement_line(
    identity: &DevelopmentWorkloadProcessIdentity,
    measurement: Measurement<'_>,
    launch_recorded: bool,
) -> RecordLine {
    host_measurement_line(&HostFacts::read(), identity, measurement, launch_recorded)
}

/// The launch key of a development workload's measurements.
pub fn launch_key(identity: &DevelopmentWorkloadProcessIdentity) -> LaunchKey {
    key(&identity.owner_id, identity.generation)
}

/// The launch line of a development launch whose engine refused to start, with the inputs, build
/// and machine its ownership handle kept from the launch.
pub(super) fn failed_start_line(
    handle: &DevelopmentOwnershipHandle,
    failure: StartupFailure,
) -> RecordLine {
    RecordLine {
        record_id: crate::telemetry::new_record_id(),
        key: Some(key(&handle.owner_id, handle.generation)),
        line: Some(Line::Launch(LaunchLine {
            started_at_unix_ms: None,
            eligibility: Some(eligibility()),
            build: handle.build.clone(),
            inputs: Some(handle.launch_inputs.clone()),
            machine: handle.machine.clone(),
            memory_method: None,
            startup: Some(Startup {
                outcome: StartupOutcome::Failed.into(),
                failure: Some(failure),
                ..Startup::default()
            }),
            development: None,
            workload_instance_id: String::new(),
        })),
    }
}

/// Name of the host development launches run on; empty when it can't be read.
pub(super) fn host_name() -> String {
    System::host_name().unwrap_or_default()
}

fn key(owner_id: &str, generation: u64) -> LaunchKey {
    LaunchKey {
        deployment_id: owner_id.to_owned(),
        lifecycle_generation: generation,
        engine_start: DEVELOPMENT_ENGINE_START,
    }
}

/// A development launch's eligibility. The catalog that declared the model may be the master
/// catalog or a development one, so its origin stays unknown.
fn eligibility() -> Eligibility {
    Eligibility {
        source: LaunchSource::Development.into(),
        catalog_origin: CatalogOrigin::Unspecified.into(),
        simulated: false,
    }
}

/// Facts of the measuring host a launch line names.
struct HostFacts {
    host_name: String,
    os_version: String,
    kernel_version: String,
}

impl HostFacts {
    fn read() -> Self {
        let os_version = System::long_os_version().unwrap_or_default();
        let kernel_version = System::kernel_version()
            .ok()
            .filter(|kernel| *kernel != os_version)
            .unwrap_or_default();
        Self {
            host_name: host_name(),
            os_version,
            kernel_version,
        }
    }
}

fn host_measurement_line(
    host: &HostFacts,
    identity: &DevelopmentWorkloadProcessIdentity,
    measurement: Measurement<'_>,
    launch_recorded: bool,
) -> RecordLine {
    let interval = u64::try_from(measurement.observation.interval_millis).unwrap_or(u64::MAX);
    let peak = measurement.readings.peak(Duration::from_millis(interval));
    let line = if launch_recorded {
        Line::Memory(MemoryLine {
            hour_since_ready: 0,
            peak,
            stop: None,
        })
    } else {
        Line::Launch(launch_line(host, identity, measurement, peak))
    };
    RecordLine {
        record_id: crate::telemetry::new_record_id(),
        key: Some(launch_key(identity)),
        line: Some(line),
    }
}

fn launch_line(
    host: &HostFacts,
    identity: &DevelopmentWorkloadProcessIdentity,
    measurement: Measurement<'_>,
    peak: Option<MemoryPeak>,
) -> LaunchLine {
    let observation = measurement.observation;
    let host_method = measurement
        .readings
        .host_method()
        .unwrap_or(HostMemoryMethod::Unspecified);
    // A started context is read only once the engine is ready.
    let startup = (measurement.started_context.is_some() || measurement.engine_figures.is_some())
        .then(|| Startup {
            outcome: if measurement.started_context.is_some() {
                StartupOutcome::Ready
            } else {
                StartupOutcome::Unspecified
            }
            .into(),
            started_context: measurement.started_context.map(|started| StartedContext {
                total_context_tokens: started.total_context_tokens,
                context_tokens_per_request: started.context_tokens_per_request,
            }),
            engine_figures: measurement.engine_figures,
            ..Startup::default()
        });
    // The measurement starts after the engine did, so the engine's start time stays unknown.
    LaunchLine {
        started_at_unix_ms: None,
        eligibility: Some(eligibility()),
        build: identity.build.clone(),
        inputs: Some(identity.launch_inputs.clone()),
        machine: Some(machine(host, observation)),
        memory_method: Some(MemoryMethod {
            host: host_method.into(),
            gpu_scope: AttributedScope::Accelerator.into(),
        }),
        startup,
        development: Some(DevelopmentRun {
            observation: DevelopmentObservation::PeakUnderLoad.into(),
            peak,
            load: None,
        }),
        ..LaunchLine::default()
    }
}

fn machine(host: &HostFacts, observation: &VramObservation) -> Machine {
    let platform = ExecutionPlatform::normalize(std::env::consts::OS, std::env::consts::ARCH).ok();
    let gpu = &observation.gpu;
    let (architecture, memory_bytes, host_memory_bytes) = match gpu.memory {
        VramGpuMemory::Dedicated { total_bytes } => {
            (MemoryArchitecture::Dedicated, Some(total_bytes), None)
        }
        VramGpuMemory::Unified {
            host_total_bytes, ..
        } => (MemoryArchitecture::Unified, None, Some(host_total_bytes)),
    };
    Machine {
        node_id: host.host_name.clone(),
        os: platform.as_ref().map_or_else(String::new, |platform| {
            platform.operating_system().to_owned()
        }),
        architecture: platform
            .as_ref()
            .map_or_else(String::new, |platform| platform.architecture().to_owned()),
        os_version: host.os_version.clone(),
        kernel_version: host.kernel_version.clone(),
        host_memory_bytes,
        gpus: vec![Gpu {
            device_id: gpu.uuid.clone(),
            model: gpu.name.clone(),
            memory_architecture: architecture.into(),
            memory_bytes,
            driver_version: gpu.driver_version.clone(),
            cuda_driver_version: cuda_driver_version(gpu.cuda_driver_version),
            working_set_limit_bytes: None,
        }],
    }
}

/// The CUDA version the driver supports, as major and minor; empty when it reports none.
fn cuda_driver_version(version: i32) -> String {
    // NVML encodes it as 1000 times the major version plus 10 times the minor.
    if version > 0 {
        format!("{}.{}", version / 1000, version % 1000 / 10)
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use dotcore_node_hardware::vram::{VramGpuIdentity, VramOtherProcess, VramSample};
    use dotcore_proto::dotcore::telemetry::record::v1::{
        Build, GpuReading, LaunchInputs, MemoryMode, MemoryReading, StartupFailureReason,
        VllmFigures,
    };
    use dotcore_runtime::WorkloadId;

    use super::*;
    use crate::development::tests::{GIB, memory_sample, readings_on};

    #[test]
    fn first_unified_measurement_is_the_launch_line_with_its_peak_context_and_figures() {
        let identity = identity();
        let figures = EngineFigures::Vllm(VllmFigures {
            extractor_version: 2,
            kv_cache_token_capacity: Some(172_480),
            ..VllmFigures::default()
        });

        let readings = readings_on(
            &identity,
            true,
            vec![
                memory_sample(50 * GIB, None, &[(42, 1, 30 * GIB), (99, 3, 2 * GIB)]),
                memory_sample(45 * GIB, None, &[(42, 1, 28 * GIB), (99, 3, 2 * GIB)]),
            ],
            |_| Ok(4 * GIB),
        );

        let line = host_measurement_line(
            &host(),
            &identity,
            Measurement {
                observation: &observation(VramGpuMemory::Unified {
                    host_total_bytes: 130_000_000_000,
                    host_available_bytes: 90_000_000_000,
                }),
                readings: &readings,
                started_context: Some(ModelStartedContext {
                    total_context_tokens: Some(172_480),
                    context_tokens_per_request: Some(43_120),
                    overcommit: None,
                }),
                engine_figures: Some(figures),
            },
            false,
        );

        assert_eq!(line.record_id.len(), 32);
        assert_eq!(
            line.key,
            Some(LaunchKey {
                deployment_id: "runner-owner".to_owned(),
                lifecycle_generation: 7,
                engine_start: 1,
            })
        );
        assert_eq!(
            line.line,
            Some(Line::Launch(LaunchLine {
                started_at_unix_ms: None,
                eligibility: Some(Eligibility {
                    source: LaunchSource::Development.into(),
                    catalog_origin: CatalogOrigin::Unspecified.into(),
                    simulated: false,
                }),
                build: Some(build()),
                inputs: Some(identity.launch_inputs.clone()),
                machine: Some(Machine {
                    node_id: "spark".to_owned(),
                    os: "linux".to_owned(),
                    architecture: ExecutionPlatform::normalize("linux", std::env::consts::ARCH)
                        .map(|platform| platform.architecture().to_owned())
                        .unwrap_or_default(),
                    os_version: "Linux 24.04".to_owned(),
                    kernel_version: "6.11.0".to_owned(),
                    host_memory_bytes: Some(130_000_000_000),
                    gpus: vec![Gpu {
                        device_id: "GPU-1".to_owned(),
                        model: "NVIDIA GB10".to_owned(),
                        memory_architecture: MemoryArchitecture::Unified.into(),
                        memory_bytes: None,
                        driver_version: "580.95".to_owned(),
                        cuda_driver_version: "13.0".to_owned(),
                        working_set_limit_bytes: None,
                    }],
                }),
                memory_method: Some(MemoryMethod {
                    host: HostMemoryMethod::CgroupChargedLessPageCache.into(),
                    gpu_scope: AttributedScope::Accelerator.into(),
                }),
                startup: Some(Startup {
                    outcome: StartupOutcome::Ready.into(),
                    started_context: Some(StartedContext {
                        total_context_tokens: Some(172_480),
                        context_tokens_per_request: Some(43_120),
                    }),
                    engine_figures: Some(figures),
                    ..Startup::default()
                }),
                development: Some(DevelopmentRun {
                    observation: DevelopmentObservation::PeakUnderLoad.into(),
                    peak: Some(MemoryPeak {
                        highest: Some(MemoryReading {
                            gpus: vec![GpuReading {
                                bytes: 30 * GIB,
                                others_bytes: Some(2 * GIB),
                                device_used_bytes: None,
                            }],
                            host_bytes: Some(4 * GIB),
                            total_bytes: Some(34 * GIB),
                            host_used_increase_bytes: Some(30 * GIB),
                            others_host_bytes: Some(16 * GIB),
                        }),
                        highest_total_offset_ms: 0,
                        reading_count: 2,
                        interval_ms: 25,
                    }),
                    load: None,
                }),
                ..LaunchLine::default()
            }))
        );
    }

    #[test]
    fn a_later_measurement_of_the_launch_is_a_memory_line() {
        let readings = readings_on(
            &identity(),
            false,
            vec![memory_sample(
                30 * GIB,
                Some(20 * GIB),
                &[(42, 1, 12 * GIB)],
            )],
            |_| Ok(3 * GIB),
        );

        let line = host_measurement_line(
            &host(),
            &identity(),
            Measurement {
                observation: &observation(VramGpuMemory::Dedicated {
                    total_bytes: 32 * GIB,
                }),
                readings: &readings,
                started_context: None,
                engine_figures: None,
            },
            true,
        );

        assert_eq!(line.key, Some(launch_key(&identity())));
        let Some(Line::Memory(memory)) = line.line else {
            panic!("expected a memory line, got {:?}", line.line);
        };
        assert_eq!(memory.hour_since_ready, 0);
        assert_eq!(memory.stop, None);
        assert_eq!(
            memory.peak,
            Some(MemoryPeak {
                highest: Some(MemoryReading {
                    gpus: vec![GpuReading {
                        bytes: 12 * GIB,
                        others_bytes: Some(0),
                        device_used_bytes: Some(20 * GIB),
                    }],
                    host_bytes: Some(3 * GIB),
                    total_bytes: Some(15 * GIB),
                    host_used_increase_bytes: None,
                    others_host_bytes: Some(27 * GIB),
                }),
                highest_total_offset_ms: 0,
                reading_count: 1,
                interval_ms: 25,
            })
        );
    }

    #[test]
    fn a_measurement_without_readings_or_build_leaves_them_absent() {
        let identity = DevelopmentWorkloadProcessIdentity {
            build: None,
            ..identity()
        };
        let readings = readings_on(&identity, false, Vec::new(), |_| Ok(3 * GIB));

        let line = host_measurement_line(
            &host(),
            &identity,
            Measurement {
                observation: &observation(VramGpuMemory::Dedicated {
                    total_bytes: 32 * GIB,
                }),
                readings: &readings,
                started_context: None,
                engine_figures: None,
            },
            false,
        );

        let Some(Line::Launch(launch)) = line.line else {
            panic!("expected a launch line, got {:?}", line.line);
        };
        assert_eq!(launch.startup, None);
        assert_eq!(launch.build, None);
        assert_eq!(
            launch.memory_method.map(|method| method.host()),
            Some(HostMemoryMethod::Unspecified)
        );
        let machine = launch.machine.expect("machine");
        assert_eq!(machine.host_memory_bytes, None);
        assert_eq!(machine.gpus[0].memory_bytes, Some(32 * GIB));
        assert_eq!(
            launch.development,
            Some(DevelopmentRun {
                observation: DevelopmentObservation::PeakUnderLoad.into(),
                peak: None,
                load: None,
            })
        );
    }

    #[test]
    fn a_failed_start_is_the_launch_line_with_its_reason_and_what_the_handle_kept() {
        let machine = Machine {
            node_id: "spark".to_owned(),
            os: "linux".to_owned(),
            host_memory_bytes: Some(130_000_000_000),
            ..Machine::default()
        };
        let mut handle = DevelopmentOwnershipHandle::prepared(
            "development-scope".to_owned(),
            "runtime/docker".to_owned(),
            "runner-owner".to_owned(),
            7,
            "a".repeat(64),
            identity().launch_inputs,
            None,
        );
        handle.build = Some(build());
        handle.machine = Some(machine.clone());
        let failure = StartupFailure {
            reason: StartupFailureReason::InsufficientKvCacheMemory.into(),
            needed_bytes: Some(4 * GIB),
            available_bytes: Some(3 * GIB),
            context_tokens: Some(131_072),
            exit_code: Some(1),
        };

        let line = failed_start_line(&handle, failure);

        assert_eq!(line.record_id.len(), 32);
        assert_eq!(line.key, Some(launch_key(&identity())));
        assert_eq!(
            line.line,
            Some(Line::Launch(LaunchLine {
                started_at_unix_ms: None,
                eligibility: Some(Eligibility {
                    source: LaunchSource::Development.into(),
                    catalog_origin: CatalogOrigin::Unspecified.into(),
                    simulated: false,
                }),
                build: Some(build()),
                inputs: Some(identity().launch_inputs),
                machine: Some(machine),
                memory_method: None,
                startup: Some(Startup {
                    outcome: StartupOutcome::Failed.into(),
                    failure: Some(failure),
                    ..Startup::default()
                }),
                development: None,
                workload_instance_id: String::new(),
            }))
        );
    }

    #[test]
    fn a_failed_start_of_a_handle_without_build_or_machine_leaves_them_absent() {
        let handle = DevelopmentOwnershipHandle::prepared(
            "development-scope".to_owned(),
            "runtime/docker".to_owned(),
            "runner-owner".to_owned(),
            7,
            "a".repeat(64),
            LaunchInputs::default(),
            None,
        );

        let line = failed_start_line(&handle, StartupFailure::default());

        let Some(Line::Launch(launch)) = line.line else {
            panic!("expected a launch line, got {:?}", line.line);
        };
        assert_eq!((launch.build, launch.machine), (None, None));
    }

    fn host() -> HostFacts {
        HostFacts {
            host_name: "spark".to_owned(),
            os_version: "Linux 24.04".to_owned(),
            kernel_version: "6.11.0".to_owned(),
        }
    }

    fn identity() -> DevelopmentWorkloadProcessIdentity {
        DevelopmentWorkloadProcessIdentity {
            runtime_scope: "development-scope".to_owned(),
            runtime_backend_id: dotcore_runtime_backends::registry::DOCKER_RUNTIME_BACKEND_ID
                .to_owned(),
            owner_id: "runner-owner".to_owned(),
            generation: 7,
            launch_fingerprint: "a".repeat(64),
            workload_id: WorkloadId("workload".to_owned()),
            runtime_process_id: "container".to_owned(),
            process_id: 42,
            launch_inputs: LaunchInputs {
                model_id: "qwen3-8-27b".to_owned(),
                engine_release_id: "vllm".to_owned(),
                memory_mode: MemoryMode::FullGpu.into(),
                ..LaunchInputs::default()
            },
            host_used_before_launch_bytes: Some(20 * GIB),
            build: Some(build()),
        }
    }

    fn build() -> Build {
        Build {
            node_revision: REVISION.to_owned(),
            development_build: false,
            catalog_revision: REVISION.to_owned(),
        }
    }

    const REVISION: &str = "3f1c2a9e8b7d6c5e4f3a2b1c0d9e8f7a6b5c4d3e";

    fn observation(memory: VramGpuMemory) -> VramObservation {
        let unified = matches!(memory, VramGpuMemory::Unified { .. });
        let sample = VramSample {
            elapsed_millis: 0,
            used_bytes: 30_000,
            unattributed_bytes: 4_000,
            host_used_bytes: None,
            total_memory_use_bytes: None,
        };
        VramObservation {
            process_id: 42,
            process_start_token: 1,
            started_unix_millis: 5_000,
            duration_millis: 1_000,
            interval_millis: 25,
            gpu: VramGpuIdentity {
                index: 0,
                uuid: "GPU-1".to_owned(),
                name: "NVIDIA GB10".to_owned(),
                driver_version: "580.95".to_owned(),
                cuda_driver_version: 13_000,
                memory,
            },
            isolated: false,
            samples: vec![sample.clone(), sample],
            observed_max_bytes: 30_000,
            unattributed_max_bytes: 4_000,
            host_used_max_bytes: unified.then_some(60_000),
            total_memory_use_max_bytes: unified.then_some(45_000),
            processes: Vec::new(),
            other_processes: vec![VramOtherProcess {
                process_id: 99,
                memory_known: true,
            }],
        }
    }
}
