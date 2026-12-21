//! Reads a development workload's memory while it is measured, the way a deployment's launch
//! records read theirs: the same reading pass over the machine's memory sample and the workload's
//! host memory, and the same peak over the readings.
//!
//! Both kinds of record therefore hold comparable values. A value one pass can't read stays
//! absent in that reading, never zero, and a failed read never fails the measurement.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use dotcore_domain::{
    ExecutionPlatform, SiteNodeId, hardware_observation::HardwareSnapshotSource,
    host_process::HostProcessIdentity,
};
use dotcore_host_process::read_process_start_token;
use dotcore_node_hardware::{
    cgroup_memory,
    vram::{VramGpuIdentity, VramGpuMemory, WorkloadHostMemory},
};
use dotcore_proto::dotcore::telemetry::record::v1::{HostMemoryMethod, MemoryPeak};
use dotcore_runtime::{HostMemory, ProcessMemory, ProcessMemoryUnavailable};

use super::DevelopmentWorkloadProcessIdentity;
use crate::hardware::{
    attribution::AttributionSource,
    memory_reading::{
        HostScope, PeakReadings, Reading, ReadingGpu, ReadingPass, host_memory_method,
        memory_reading,
    },
};

/// The readings of one development measurement and their peak.
pub struct MeasurementReadings {
    hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,

    /// The workload's root process, when its start could be read; its GPU memory is
    /// unattributed without it.
    process: Option<HostProcessIdentity>,

    host_memory: WorkloadHostMemory,
    host_scope: HostScope,
    host_used_before_start: Option<u64>,
    read_held_bytes: fn(u32) -> anyhow::Result<u64>,
    peak: PeakReadings,
}

impl MeasurementReadings {
    /// Starts the readings of the workload `identity` names, on this machine's `hardware`.
    pub fn new(
        hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
        identity: &DevelopmentWorkloadProcessIdentity,
    ) -> Self {
        // The memory sample reads only the accelerators a full collection discovered.
        hardware.collect_snapshot();
        let operating_system =
            ExecutionPlatform::normalize(std::env::consts::OS, std::env::consts::ARCH).map_or_else(
                |_| std::env::consts::OS.to_owned(),
                |platform| platform.operating_system().to_owned(),
            );
        let process = read_process_start_token(identity.process_id)
            .ok()
            .map(|process_start_token| root_process(identity.process_id, process_start_token));
        Self::from_parts(
            hardware,
            identity,
            process,
            HostScope::for_operating_system(&operating_system),
            cgroup_memory::process_held_bytes,
        )
    }

    /// Takes one reading on `gpu`, `offset` after the measurement began.
    pub fn read(&mut self, gpu: &VramGpuIdentity, offset: Duration) {
        let gpus = [ReadingGpu {
            device_id: gpu.uuid.clone(),
            unified: matches!(gpu.memory, VramGpuMemory::Unified { .. }),
        }];
        let sample = self.hardware.sample_memory();
        let host = self.host_memory();
        let identities = self.process.iter().cloned().collect::<BTreeSet<_>>();
        let reading = memory_reading(&ReadingPass {
            source: AttributionSource::ProcessObservations,
            gpus: &gpus,
            identities: &identities,
            sample: &sample,
            process: &ProcessMemory::NotReported,
            host: &host,
            host_scope: self.host_scope,
            host_used_before_start: self.host_used_before_start,
        });
        self.peak.add(
            &Reading {
                reading,
                host_method: host_memory_method(self.host_scope, &host),
            },
            u64::try_from(offset.as_millis()).unwrap_or(u64::MAX),
        );
    }

    /// The peak of the readings taken `interval` apart, or `None` before the first one.
    pub(super) fn peak(&self, interval: Duration) -> Option<MemoryPeak> {
        self.peak.peak(interval)
    }

    /// The method the workload's host memory was read by, or `None` when no reading named one.
    pub(super) fn host_method(&self) -> Option<HostMemoryMethod> {
        self.peak.host_method()
    }

    pub(super) fn from_parts(
        hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
        identity: &DevelopmentWorkloadProcessIdentity,
        process: Option<HostProcessIdentity>,
        host_scope: HostScope,
        read_held_bytes: fn(u32) -> anyhow::Result<u64>,
    ) -> Self {
        Self {
            hardware,
            process,
            host_memory: identity.workload_host_memory(),
            host_scope,
            host_used_before_start: identity.host_used_before_launch_bytes,
            read_held_bytes,
            peak: PeakReadings::default(),
        }
    }

    /// The workload's own host memory: its container's control group, as the Docker runtime
    /// reads a deployment's, or not measured outside a container.
    fn host_memory(&self) -> HostMemory {
        match self.host_memory {
            WorkloadHostMemory::Container => {
                let Some(process) = &self.process else {
                    return HostMemory::Unavailable(ProcessMemoryUnavailable::NotRunning);
                };
                match (self.read_held_bytes)(process.process_id) {
                    Ok(bytes) => HostMemory::ControlGroup { bytes },
                    Err(error) => HostMemory::Unavailable(ProcessMemoryUnavailable::Read(
                        error.context("read the workload container's held memory"),
                    )),
                }
            }
            WorkloadHostMemory::Unread => HostMemory::NotMeasured,
        }
    }
}

/// The workload's root process, named on a placeholder node since development workloads run
/// outside any site and attribution matches processes alone.
fn root_process(process_id: u32, process_start_token: u64) -> HostProcessIdentity {
    HostProcessIdentity {
        managed_node_id: SiteNodeId::parse("development").expect("valid node identity"),
        process_id,
        process_start_token,
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::telemetry::record::v1::{GpuReading, LaunchInputs, MemoryReading};
    use dotcore_runtime::WorkloadId;

    use super::*;
    use crate::development::tests::{GIB, memory_sample, readings_on};

    #[test]
    fn a_container_workload_reads_as_a_deployment_does_and_keeps_each_value_at_its_peak() {
        let readings = readings_on(
            &identity(),
            false,
            vec![
                // The engine and another process on the GPU, 30 GiB used on the host.
                memory_sample(
                    30 * GIB,
                    Some(20 * GIB),
                    &[(42, 1, 12 * GIB), (77, 5, 5 * GIB)],
                ),
                memory_sample(
                    26 * GIB,
                    Some(18 * GIB),
                    &[(42, 1, 13 * GIB), (77, 5, 2 * GIB)],
                ),
            ],
            |_| Ok(3 * GIB),
        );

        assert_eq!(
            readings.peak(Duration::from_millis(25)),
            Some(MemoryPeak {
                highest: Some(MemoryReading {
                    gpus: vec![GpuReading {
                        bytes: 13 * GIB,
                        others_bytes: Some(5 * GIB),
                        device_used_bytes: Some(20 * GIB),
                    }],
                    host_bytes: Some(3 * GIB),
                    total_bytes: Some(16 * GIB),
                    // A dedicated GPU takes nothing from the host pool.
                    host_used_increase_bytes: None,
                    others_host_bytes: Some(27 * GIB),
                }),
                highest_total_offset_ms: 25,
                reading_count: 2,
                interval_ms: 25,
                coverage: None,
            })
        );
        assert_eq!(
            readings.host_method(),
            Some(HostMemoryMethod::CgroupChargedLessPageCache)
        );
    }

    #[test]
    fn a_unified_workload_reads_what_it_added_to_the_host_pool_since_its_launch() {
        let readings = readings_on(
            &identity(),
            true,
            vec![memory_sample(50 * GIB, None, &[(42, 1, 30 * GIB)])],
            |_| Ok(4 * GIB),
        );

        assert_eq!(
            readings
                .peak(Duration::from_millis(25))
                .and_then(|peak| peak.highest),
            Some(MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 30 * GIB,
                    others_bytes: Some(0),
                    device_used_bytes: None,
                }],
                host_bytes: Some(4 * GIB),
                total_bytes: Some(34 * GIB),
                // 50 GiB used now, 20 GiB just before the launch.
                host_used_increase_bytes: Some(30 * GIB),
                others_host_bytes: Some(16 * GIB),
            })
        );
    }

    #[test]
    fn unreadable_parts_stay_absent_and_name_no_host_method() {
        let mut readings = MeasurementReadings::from_parts(
            Arc::new(crate::development::tests::FixedHardware::default()),
            &identity(),
            None,
            HostScope::Separate,
            |_| Err(anyhow::anyhow!("no control group")),
        );

        readings.read(&gpu(), Duration::ZERO);

        assert_eq!(
            readings
                .peak(Duration::from_millis(25))
                .and_then(|peak| peak.highest),
            Some(MemoryReading::default())
        );
        assert_eq!(readings.host_method(), None);
    }

    #[test]
    fn an_unreadable_container_group_leaves_host_memory_and_the_total_absent() {
        let readings = readings_on(
            &identity(),
            false,
            vec![memory_sample(
                30 * GIB,
                Some(20 * GIB),
                &[(42, 1, 12 * GIB)],
            )],
            |_| Err(anyhow::anyhow!("no control group")),
        );

        let highest = readings
            .peak(Duration::from_millis(25))
            .and_then(|peak| peak.highest)
            .expect("a reading");
        assert_eq!(highest.gpus[0].bytes, 12 * GIB);
        assert_eq!(highest.host_bytes, None);
        assert_eq!(highest.total_bytes, None);
        assert_eq!(highest.others_host_bytes, None);
        assert_eq!(readings.host_method(), None);
    }

    #[test]
    fn a_workload_outside_a_container_has_no_host_memory_reading() {
        let identity = DevelopmentWorkloadProcessIdentity {
            runtime_backend_id: "runtime/native".to_owned(),
            ..identity()
        };
        let readings = readings_on(
            &identity,
            false,
            vec![memory_sample(
                30 * GIB,
                Some(20 * GIB),
                &[(42, 1, 12 * GIB)],
            )],
            |_| Ok(3 * GIB),
        );

        let highest = readings
            .peak(Duration::from_millis(25))
            .and_then(|peak| peak.highest)
            .expect("a reading");
        assert_eq!(highest.host_bytes, None);
        assert_eq!(highest.total_bytes, None);
        assert_eq!(readings.host_method(), Some(HostMemoryMethod::Unavailable));
    }

    #[test]
    fn a_measurement_without_readings_has_no_peak() {
        let readings = readings_on(&identity(), false, Vec::new(), |_| Ok(3 * GIB));

        assert_eq!(readings.peak(Duration::from_millis(25)), None);
        assert_eq!(readings.host_method(), None);
    }

    fn gpu() -> VramGpuIdentity {
        VramGpuIdentity {
            index: 0,
            uuid: "GPU-a".to_owned(),
            name: "NVIDIA GPU".to_owned(),
            driver_version: "580.95".to_owned(),
            cuda_driver_version: 13_000,
            memory: VramGpuMemory::Dedicated {
                total_bytes: 32 * GIB,
            },
        }
    }

    fn identity() -> DevelopmentWorkloadProcessIdentity {
        DevelopmentWorkloadProcessIdentity {
            runtime_scope: "development-scope".to_owned(),
            runtime_backend_id: dotcore_runtime_backends::registry::DOCKER_RUNTIME_BACKEND_ID
                .to_owned(),
            owner_id: "runner-owner".to_owned(),
            generation: 7,
            telemetry_generation: 71,
            launch_fingerprint: "a".repeat(64),
            workload_id: WorkloadId("workload".to_owned()),
            runtime_process_id: "container".to_owned(),
            process_id: 42,
            launch_inputs: LaunchInputs::default(),
            host_used_before_launch_bytes: Some(20 * GIB),
            build: None,
        }
    }
}
