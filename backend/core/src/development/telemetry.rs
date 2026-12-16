//! Builds the workload resource telemetry record for one development workload VRAM
//! measurement, pairing the launch inputs kept with the workload's ownership
//! handle with the measured peak accelerator memory, the peak memory of other processes
//! sharing the device, on unified memory the workload's peak total memory use and the host's peak use
//! over its reading before the launch, the context the engine started with, and any engine
//! startup facts.
//!
//! The record names the measuring host instead of a site node, since development
//! workloads run outside any site, and has no time since readiness.

use std::time::SystemTime;

use dotcore_node_hardware::vram::{VramGpuMemory, VramObservation};
use dotcore_proto::dotcore::{
    model::v1::StartedContext,
    observation::v1::AcceleratorMemoryArchitecture,
    telemetry::{
        record::v1::startup::EngineFigures,
        v1::{
            AttributedMemoryScope, VllmStartupFacts, WorkloadRealizationKey,
            WorkloadResourceDevice, WorkloadResourceNode, WorkloadResourceObservation,
            WorkloadResourceObservationKind, WorkloadResourceRecord, WorkloadResourceSource,
            workload_resource_observation::EngineFacts,
        },
    },
};
use sysinfo::System;

use super::DevelopmentWorkloadProcessIdentity;

/// Builds the telemetry record of one development VRAM measurement on this host.
pub fn measurement_record(
    identity: &DevelopmentWorkloadProcessIdentity,
    observation: &VramObservation,
    started_context: Option<StartedContext>,
    engine_facts: Option<EngineFacts>,
    recorded_at: SystemTime,
) -> WorkloadResourceRecord {
    host_measurement_record(
        System::host_name().unwrap_or_default(),
        identity,
        observation,
        started_context,
        engine_facts,
        recorded_at,
    )
}

/// The engine facts a measurement record holds, from the figures its engine printed: the vLLM
/// figures the record format has fields for, under the extraction version that first read them,
/// since later versions only added figures it can't hold. Other engines' figures have no place in
/// it.
pub(super) fn record_engine_facts(figures: EngineFigures) -> Option<EngineFacts> {
    match figures {
        EngineFigures::Vllm(figures) => Some(EngineFacts::Vllm(VllmStartupFacts {
            extractor_version: FIRST_VLLM_EXTRACTOR_VERSION,
            kv_cache_token_capacity: figures.kv_cache_token_capacity,
            kv_cache_reserved_bytes: figures.kv_cache_reserved_bytes,
            model_loading_bytes: figures.model_loading_bytes,
            cuda_graph_bytes: figures.cuda_graph_bytes,
            startup_cuda_free_bytes: figures.startup_cuda_free_bytes,
        })),
        _ => None,
    }
}

/// The vLLM extraction version that read the figures measurement records hold.
const FIRST_VLLM_EXTRACTOR_VERSION: u32 = 1;

fn host_measurement_record(
    host_name: String,
    identity: &DevelopmentWorkloadProcessIdentity,
    observation: &VramObservation,
    started_context: Option<StartedContext>,
    engine_facts: Option<EngineFacts>,
    recorded_at: SystemTime,
) -> WorkloadResourceRecord {
    let (architecture, device_total, host_total, host_available) = match observation.gpu.memory {
        VramGpuMemory::Dedicated { total_bytes } => (
            AcceleratorMemoryArchitecture::Dedicated,
            Some(total_bytes),
            None,
            None,
        ),
        VramGpuMemory::Unified {
            host_total_bytes,
            host_available_bytes,
        } => (
            AcceleratorMemoryArchitecture::Unified,
            None,
            Some(host_total_bytes),
            Some(host_available_bytes),
        ),
    };
    WorkloadResourceRecord {
        realization: Some(WorkloadRealizationKey {
            owner_id: identity.owner_id.clone(),
            generation: identity.generation,
        }),
        inputs: Some(identity.launch_inputs.clone()),
        node: Some(WorkloadResourceNode {
            node_id: host_name,
            host_total_memory_bytes: host_total,
            host_available_memory_bytes: host_available,
            devices: vec![WorkloadResourceDevice {
                device_id: observation.gpu.uuid.clone(),
                model: observation.gpu.name.clone(),
                driver_version: observation.gpu.driver_version.clone(),
                memory_architecture: architecture.into(),
                total_memory_bytes: device_total,
                attributed_memory_bytes: observation.observed_max_bytes,
                unattributed_peak_memory_bytes: Some(observation.unattributed_max_bytes),
            }],
        }),
        observation: Some(WorkloadResourceObservation {
            kind: WorkloadResourceObservationKind::Measurement.into(),
            since_ready: None,
            attributed_memory_bytes: observation.observed_max_bytes,
            started_context,
            attributed_scope: AttributedMemoryScope::Accelerator.into(),
            total_memory_use_bytes: observation.total_memory_use_max_bytes,
            host_used_increase_bytes: observation
                .host_used_max_bytes
                .zip(identity.host_used_before_launch_bytes)
                .map(|(peak, before)| peak.saturating_sub(before)),
            engine_facts,
        }),
        ..crate::telemetry::new_workload_resource_record(
            WorkloadResourceSource::Development,
            recorded_at,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use dotcore_node_hardware::vram::{VramGpuIdentity, VramOtherProcess};
    use dotcore_proto::dotcore::{
        model::v1::{DeploymentMemoryMode, FullGpuMemoryMode, deployment_memory_mode::Mode},
        telemetry::v1::{VllmStartupFacts, WorkloadResourceInputs},
    };
    use dotcore_runtime::WorkloadId;

    use super::*;

    #[test]
    fn measurement_records_keep_only_the_vllm_figures_their_format_holds() {
        let vllm =
            EngineFigures::Vllm(dotcore_proto::dotcore::telemetry::record::v1::VllmFigures {
                extractor_version: 2,
                kv_cache_token_capacity: Some(172_480),
                model_loading_bytes: Some(22_913_486_684),
                compile_cache_hit: Some(false),
                compile_ms: Some(33_330),
                ..Default::default()
            });
        let llama_cpp = EngineFigures::LlamaCpp(
            dotcore_proto::dotcore::telemetry::record::v1::LlamaCppFigures {
                extractor_version: 1,
                layers_on_gpu: Some(49),
                layer_count: Some(49),
            },
        );

        assert_eq!(
            (record_engine_facts(vllm), record_engine_facts(llama_cpp)),
            (
                Some(EngineFacts::Vllm(VllmStartupFacts {
                    extractor_version: 1,
                    kv_cache_token_capacity: Some(172_480),
                    model_loading_bytes: Some(22_913_486_684),
                    ..VllmStartupFacts::default()
                })),
                None,
            )
        );
    }

    #[test]
    fn unified_measurement_records_host_memory_the_started_context_and_engine_facts() {
        let identity = identity();
        let started = StartedContext {
            total_context_tokens: Some(172_480),
            context_tokens_per_request: Some(43_120),
            overcommit: None,
        };
        let facts = EngineFacts::Vllm(VllmStartupFacts {
            extractor_version: 1,
            kv_cache_token_capacity: Some(172_480),
            ..VllmStartupFacts::default()
        });

        let record = host_measurement_record(
            "spark".to_owned(),
            &identity,
            &observation(VramGpuMemory::Unified {
                host_total_bytes: 130_000_000_000,
                host_available_bytes: 90_000_000_000,
            }),
            Some(started),
            Some(facts),
            UNIX_EPOCH + Duration::from_secs(10),
        );

        assert_eq!(record.source, WorkloadResourceSource::Development as i32);
        assert_eq!(
            record.realization,
            Some(WorkloadRealizationKey {
                owner_id: "runner-owner".to_owned(),
                generation: 7,
            })
        );
        assert_eq!(record.inputs, Some(identity.launch_inputs));
        assert_eq!(
            record.node,
            Some(WorkloadResourceNode {
                node_id: "spark".to_owned(),
                host_total_memory_bytes: Some(130_000_000_000),
                host_available_memory_bytes: Some(90_000_000_000),
                devices: vec![WorkloadResourceDevice {
                    device_id: "GPU-1".to_owned(),
                    model: "NVIDIA GB10".to_owned(),
                    driver_version: "580.95".to_owned(),
                    memory_architecture: AcceleratorMemoryArchitecture::Unified.into(),
                    total_memory_bytes: None,
                    attributed_memory_bytes: 30_000,
                    unattributed_peak_memory_bytes: Some(4_000),
                }],
            })
        );
        assert_eq!(
            record.observation,
            Some(WorkloadResourceObservation {
                kind: WorkloadResourceObservationKind::Measurement.into(),
                since_ready: None,
                attributed_memory_bytes: 30_000,
                started_context: Some(started),
                attributed_scope: AttributedMemoryScope::Accelerator.into(),
                total_memory_use_bytes: Some(45_000),
                host_used_increase_bytes: Some(40_000),
                engine_facts: Some(facts),
            })
        );
    }

    #[test]
    fn unified_measurement_without_a_baseline_records_no_host_increase() {
        let identity = DevelopmentWorkloadProcessIdentity {
            host_used_before_launch_bytes: None,
            ..identity()
        };

        let record = host_measurement_record(
            "spark".to_owned(),
            &identity,
            &observation(VramGpuMemory::Unified {
                host_total_bytes: 130_000_000_000,
                host_available_bytes: 90_000_000_000,
            }),
            None,
            None,
            UNIX_EPOCH,
        );

        let observation = record.observation.expect("observation");
        assert_eq!(observation.total_memory_use_bytes, Some(45_000));
        assert_eq!(observation.host_used_increase_bytes, None);
    }

    #[test]
    fn dedicated_measurement_records_device_total() {
        let record = host_measurement_record(
            "gpu1".to_owned(),
            &identity(),
            &observation(VramGpuMemory::Dedicated {
                total_bytes: 32_000,
            }),
            None,
            None,
            UNIX_EPOCH,
        );

        let node = record.node.expect("node");
        assert_eq!(node.host_total_memory_bytes, None);
        assert_eq!(node.devices[0].total_memory_bytes, Some(32_000));
        assert_eq!(
            node.devices[0].memory_architecture,
            AcceleratorMemoryArchitecture::Dedicated as i32
        );
        let observation = record.observation.expect("observation");
        assert_eq!(observation.engine_facts, None);
        assert_eq!(observation.total_memory_use_bytes, None);
        assert_eq!(observation.host_used_increase_bytes, None);
    }

    fn identity() -> DevelopmentWorkloadProcessIdentity {
        DevelopmentWorkloadProcessIdentity {
            runtime_scope: "development-scope".to_owned(),
            runtime_backend_id: "runtime/docker".to_owned(),
            owner_id: "runner-owner".to_owned(),
            generation: 7,
            launch_fingerprint: "a".repeat(64),
            workload_id: WorkloadId("workload".to_owned()),
            runtime_process_id: "container".to_owned(),
            process_id: 42,
            launch_inputs: WorkloadResourceInputs {
                model_id: "qwen3-8-27b".to_owned(),
                engine_release_id: "vllm".to_owned(),
                memory_mode: Some(DeploymentMemoryMode {
                    mode: Some(Mode::FullGpu(FullGpuMemoryMode {})),
                }),
                ..WorkloadResourceInputs::default()
            },
            host_used_before_launch_bytes: Some(20_000),
        }
    }

    fn observation(memory: VramGpuMemory) -> VramObservation {
        let unified = matches!(memory, VramGpuMemory::Unified { .. });
        VramObservation {
            process_id: 42,
            process_start_token: 1,
            started_unix_millis: 0,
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
            samples: Vec::new(),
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
