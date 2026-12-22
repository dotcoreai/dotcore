//! Combines one pass of a workload's memory evidence into one telemetry memory reading: its memory
//! on each GPU it runs on, the host memory it holds, their total at that instant, and what other
//! workloads use on the same memory pools.
//!
//! Every part is read in the same pass, so the total is a sum taken at one instant rather than a
//! sum of separate maxima. A part that could not be read stays absent, never zero, and a total
//! needs every part it sums. Whether host memory applies is decided here from the execution
//! target's platform, never by the runtime: on an Apple machine the workload's footprint already
//! holds its host memory, so the GPU reading is the whole total.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use dotcore_domain::{
    hardware_observation::{
        AcceleratorProcessObservation, AcceleratorVendorProcessResult, MemorySample,
        ObservedAcceleratorProcess,
    },
    host_process::HostProcessIdentity,
};
use dotcore_host_process::ProcessLifetime;
use dotcore_proto::dotcore::telemetry::record::v1::{
    GpuReading, HostMemoryMethod, MemoryPeak, MemoryReading,
};
use dotcore_runtime::{HostMemory, ProcessMemory};

use super::attribution::AttributionSource;

/// One GPU a workload runs on, in the order its readings list them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReadingGpu {
    pub(crate) device_id: String,

    /// Whether the GPU allocates from the host's memory rather than its own.
    pub(crate) unified: bool,
}

/// Whether a workload's host memory is measured apart from its GPU memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostScope {
    /// Host memory is its own part of the total.
    Separate,

    /// The GPU reading already holds the workload's host memory, as an Apple footprint does.
    WithinGpu,
}

impl HostScope {
    /// The host scope on a target platform's operating system: Apple machines measure each
    /// workload's footprint, which holds its host memory.
    pub(crate) fn for_operating_system(operating_system: &str) -> Self {
        if operating_system == "darwin" {
            Self::WithinGpu
        } else {
            Self::Separate
        }
    }
}

/// The evidence of one reading pass of a workload.
pub(crate) struct ReadingPass<'a> {
    /// How the hosting node attributes the workload's GPU memory.
    pub(crate) source: AttributionSource,

    /// The GPUs the workload runs on.
    pub(crate) gpus: &'a [ReadingGpu],

    /// The workload's engine processes, whose rows and descendants' rows are its own.
    pub(crate) identities: &'a BTreeSet<HostProcessIdentity>,

    /// Host and accelerator memory with the processes on each device.
    pub(crate) sample: &'a MemorySample,

    /// Process memory the runtime reported for the workload.
    pub(crate) process: &'a ProcessMemory,

    /// Host memory the runtime reported for the workload.
    pub(crate) host: &'a HostMemory,

    pub(crate) host_scope: HostScope,

    /// The host's used memory just before the workload started, for a workload measured alone;
    /// `None` when it wasn't read or other workloads share the host, as a deployment's do.
    pub(crate) host_used_before_start: Option<u64>,
}

/// Combines one reading pass into a memory reading. GPU readings are listed for every GPU or for
/// none, when the workload's GPU memory could not be attributed in this pass.
pub(crate) fn memory_reading(pass: &ReadingPass<'_>) -> MemoryReading {
    let rows = process_rows(&pass.sample.accelerator_processes);
    let attributed = attributed_gpu_bytes(pass, rows.as_deref());
    let host_bytes = match (pass.host_scope, pass.host) {
        (
            HostScope::Separate,
            HostMemory::ControlGroup { bytes } | HostMemory::Estimate { bytes },
        ) => Some(*bytes),
        _ => None,
    };
    let host_part = match pass.host_scope {
        HostScope::WithinGpu => Some(0),
        HostScope::Separate => host_bytes,
    };
    let gpus = attributed
        .as_ref()
        .map(|attributed| {
            pass.gpus
                .iter()
                .zip(attributed)
                .map(|(gpu, bytes)| GpuReading {
                    bytes: *bytes,
                    others_bytes: rows
                        .as_deref()
                        .map(|rows| others_bytes(rows, &gpu.device_id, pass.identities)),
                    device_used_bytes: pass
                        .sample
                        .accelerators
                        .iter()
                        .find(|sample| sample.device_id == gpu.device_id)
                        .and_then(|sample| sample.memory_used_bytes),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let gpu_total = attributed.as_ref().map(|bytes| bytes.iter().sum::<u64>());
    let total_bytes = gpu_total.zip(host_part).map(|(gpu, host)| gpu + host);

    // What the workload takes from the host pool: its host memory and its unified GPUs' memory.
    let unified = pass.gpus.iter().any(|gpu| gpu.unified);
    let unified_gpu_bytes = match &attributed {
        Some(attributed) => Some(
            pass.gpus
                .iter()
                .zip(attributed)
                .filter(|(gpu, _)| gpu.unified)
                .map(|(_, bytes)| *bytes)
                .sum::<u64>(),
        ),
        None if !unified => Some(0),
        None => None,
    };
    let host_pool_use = unified_gpu_bytes
        .zip(host_part)
        .map(|(gpu, host)| gpu + host);
    let host_used = pass
        .sample
        .host
        .as_ref()
        .map(|host| host.total_bytes.saturating_sub(host.available_bytes));
    MemoryReading {
        gpus,
        host_bytes,
        total_bytes,
        host_used_increase_bytes: unified
            .then(|| host_used.zip(pass.host_used_before_start))
            .flatten()
            .map(|(now, before)| now.saturating_sub(before)),
        others_host_bytes: host_used
            .zip(host_pool_use)
            .map(|(used, own)| used.saturating_sub(own)),
    }
}

/// The method a runtime's host memory answer was measured by, or `None` when the answer names
/// none, as an unavailable reading of a runtime that does measure it.
pub(crate) fn host_memory_method(
    host_scope: HostScope,
    host: &HostMemory,
) -> Option<HostMemoryMethod> {
    match (host_scope, host) {
        (HostScope::WithinGpu, _) => Some(HostMemoryMethod::NotApplicable),
        (HostScope::Separate, HostMemory::ControlGroup { .. }) => {
            Some(HostMemoryMethod::CgroupChargedLessPageCache)
        }
        (HostScope::Separate, HostMemory::Estimate { .. }) => Some(HostMemoryMethod::Estimate),
        (HostScope::Separate, HostMemory::NotMeasured) => Some(HostMemoryMethod::Unavailable),
        (HostScope::Separate, HostMemory::Unavailable(_)) => None,
    }
}

/// One reading pass of a workload, with the host method the runtime's answer names.
pub(crate) struct Reading {
    pub(crate) reading: MemoryReading,
    pub(crate) host_method: Option<HostMemoryMethod>,
}

/// The highest readings over a stretch: each value its own maximum, the total the highest sum
/// taken at one instant, and the host method the readings named. A value no reading held stays
/// absent.
#[derive(Default)]
pub(crate) struct PeakReadings {
    highest: MemoryReading,
    highest_total_offset_ms: u64,
    reading_count: u32,
    host_method: Option<HostMemoryMethod>,
}

impl PeakReadings {
    /// Adds one reading taken `offset_ms` after the stretch began.
    pub(crate) fn add(&mut self, reading: &Reading, offset_ms: u64) {
        let reading_value = &reading.reading;
        self.reading_count = self.reading_count.saturating_add(1);
        self.host_method = self.host_method.or(reading.host_method);
        let highest = &mut self.highest;
        if highest.gpus.is_empty() {
            highest.gpus.clone_from(&reading_value.gpus);
        } else if highest.gpus.len() == reading_value.gpus.len() {
            for (highest, gpu) in highest.gpus.iter_mut().zip(&reading_value.gpus) {
                *highest = GpuReading {
                    bytes: highest.bytes.max(gpu.bytes),
                    others_bytes: highest.others_bytes.max(gpu.others_bytes),
                    device_used_bytes: highest.device_used_bytes.max(gpu.device_used_bytes),
                };
            }
        }
        if reading_value.total_bytes > highest.total_bytes {
            highest.total_bytes = reading_value.total_bytes;
            self.highest_total_offset_ms = offset_ms;
        }
        highest.host_bytes = highest.host_bytes.max(reading_value.host_bytes);
        highest.host_used_increase_bytes = highest
            .host_used_increase_bytes
            .max(reading_value.host_used_increase_bytes);
        highest.others_host_bytes = highest
            .others_host_bytes
            .max(reading_value.others_host_bytes);
    }

    /// The peak of the readings taken, or `None` before the first one.
    pub(crate) fn peak(&self, interval: Duration) -> Option<MemoryPeak> {
        (self.reading_count > 0).then(|| MemoryPeak {
            coverage: None,
            highest: Some(self.highest.clone()),
            highest_total_offset_ms: self.highest_total_offset_ms,
            reading_count: self.reading_count,
            interval_ms: u32::try_from(interval.as_millis()).unwrap_or(u32::MAX),
        })
    }

    /// The host method the first reading that named one gave.
    pub(crate) fn host_method(&self) -> Option<HostMemoryMethod> {
        self.host_method
    }
}

/// The workload's bytes on each of its GPUs, or `None` when this pass can't attribute them: no
/// engine process, unreadable process rows, a row of its own without bytes, or no row of its own
/// at all, since a process holding no GPU memory is never seen on a GPU.
fn attributed_gpu_bytes(
    pass: &ReadingPass<'_>,
    rows: Option<&[&ObservedAcceleratorProcess]>,
) -> Option<Vec<u64>> {
    if pass.source == AttributionSource::RuntimeReported
        && let ProcessMemory::Available { bytes } = pass.process
    {
        // The runtime measures the workload as one figure, which a single GPU holds.
        return (pass.gpus.len() == 1).then(|| vec![*bytes]);
    }
    if pass.identities.is_empty() {
        return None;
    }
    let mut usage = BTreeMap::<&str, u64>::new();
    let mut matched = false;
    for row in rows? {
        if !owned(row, pass.identities) {
            continue;
        }
        matched = true;
        *usage.entry(row.device_id.as_str()).or_default() += row.used_memory_bytes?;
    }
    matched.then(|| {
        pass.gpus
            .iter()
            .map(|gpu| usage.get(gpu.device_id.as_str()).copied().unwrap_or(0))
            .collect()
    })
}

/// Summed bytes of the rows on `device_id` that aren't the workload's, a lower bound since a row
/// can lack its bytes.
fn others_bytes(
    rows: &[&ObservedAcceleratorProcess],
    device_id: &str,
    identities: &BTreeSet<HostProcessIdentity>,
) -> u64 {
    rows.iter()
        .filter(|row| row.device_id == device_id && !owned(row, identities))
        .filter_map(|row| row.used_memory_bytes)
        .sum()
}

/// Whether a row is one of the workload's processes or a descendant of one, such as a vLLM engine
/// child.
fn owned(row: &ObservedAcceleratorProcess, identities: &BTreeSet<HostProcessIdentity>) -> bool {
    std::iter::once(ProcessLifetime {
        process_id: row.process_id,
        start_token: row.process_start_token,
    })
    .chain(row.ancestors.iter().copied())
    .any(|lifetime| {
        identities.iter().any(|identity| {
            identity.process_id == lifetime.process_id
                && identity.process_start_token == lifetime.start_token
        })
    })
}

/// Every vendor's process rows, or `None` when any vendor's rows couldn't be read.
fn process_rows(
    observation: &AcceleratorProcessObservation,
) -> Option<Vec<&ObservedAcceleratorProcess>> {
    let AcceleratorProcessObservation::Observed(vendors) = observation else {
        return None;
    };
    let mut rows = Vec::new();
    for vendor in vendors {
        match &vendor.result {
            AcceleratorVendorProcessResult::Observed(observed) => rows.extend(observed),
            AcceleratorVendorProcessResult::Unavailable(_) => return None,
        }
    }
    Some(rows)
}

#[cfg(test)]
mod tests {
    use dotcore_domain::{
        SiteNodeId,
        hardware_observation::{
            AcceleratorSample, AcceleratorVendorProcessObservation, HostMemorySample,
        },
    };
    use dotcore_proto::dotcore::observation::v1::{AcceleratorVendor, ObservationUnavailable};
    use dotcore_runtime::ProcessMemoryUnavailable;

    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn a_dedicated_gpu_reading_counts_the_engine_and_its_children_apart_from_others() {
        let sample = sample(
            vec![
                row(41, 700, &[], Some(10 * GIB)),
                // A vLLM engine child of the launched process.
                row(57, 3, &[(41, 700)], Some(6 * GIB)),
                row(99, 1, &[], Some(2 * GIB)),
            ],
            Some(20 * GIB),
            false,
        );
        let gpus = [gpu(false)];
        let host = HostMemory::ControlGroup { bytes: 3 * GIB };

        assert_eq!(
            memory_reading(&pass(
                AttributionSource::ProcessObservations,
                &gpus,
                &sample,
                &host
            )),
            MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 16 * GIB,
                    others_bytes: Some(2 * GIB),
                    device_used_bytes: Some(20 * GIB),
                }],
                host_bytes: Some(3 * GIB),
                total_bytes: Some(19 * GIB),
                host_used_increase_bytes: None,
                // 40 GiB used on the host less the workload's own 3 GiB.
                others_host_bytes: Some(37 * GIB),
            }
        );
        assert_eq!(
            host_memory_method(HostScope::Separate, &host),
            Some(HostMemoryMethod::CgroupChargedLessPageCache)
        );
    }

    #[test]
    fn a_unified_gpu_reading_takes_the_engine_from_the_host_pool() {
        let sample = sample(vec![row(41, 700, &[], Some(30 * GIB))], None, true);
        let gpus = [gpu(true)];
        let host = HostMemory::Estimate { bytes: 4 * GIB };

        assert_eq!(
            memory_reading(&pass(
                AttributionSource::ProcessObservations,
                &gpus,
                &sample,
                &host
            )),
            MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 30 * GIB,
                    others_bytes: Some(0),
                    device_used_bytes: None,
                }],
                host_bytes: Some(4 * GIB),
                total_bytes: Some(34 * GIB),
                // 40 GiB used now, 6 GiB before the start.
                host_used_increase_bytes: Some(34 * GIB),
                others_host_bytes: Some(6 * GIB),
            }
        );
        assert_eq!(
            host_memory_method(HostScope::Separate, &host),
            Some(HostMemoryMethod::Estimate)
        );
    }

    #[test]
    fn an_apple_footprint_is_the_whole_total_and_host_memory_does_not_apply() {
        let sample = MemorySample {
            host: None,
            accelerators: Vec::new(),
            accelerator_processes: AcceleratorProcessObservation::Unavailable(
                ObservationUnavailable::default(),
            ),
        };
        let gpus = [gpu(true)];
        let host = HostMemory::NotMeasured;
        let reading = memory_reading(&ReadingPass {
            process: &ProcessMemory::Available { bytes: 12 * GIB },
            host_scope: HostScope::WithinGpu,
            ..pass(AttributionSource::RuntimeReported, &gpus, &sample, &host)
        });

        assert_eq!(
            reading,
            MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 12 * GIB,
                    others_bytes: None,
                    device_used_bytes: None,
                }],
                host_bytes: None,
                total_bytes: Some(12 * GIB),
                host_used_increase_bytes: None,
                others_host_bytes: None,
            }
        );
        assert_eq!(
            host_memory_method(HostScope::WithinGpu, &host),
            Some(HostMemoryMethod::NotApplicable)
        );
    }

    #[test]
    fn unreadable_parts_stay_absent_and_leave_no_total() {
        let host = HostMemory::Unavailable(ProcessMemoryUnavailable::NotRunning);
        let unreadable_rows = MemorySample {
            accelerator_processes: AcceleratorProcessObservation::Unavailable(
                ObservationUnavailable::default(),
            ),
            ..sample(Vec::new(), Some(20 * GIB), false)
        };
        let row_without_bytes = sample(vec![row(41, 700, &[], None)], Some(20 * GIB), false);
        let no_row = sample(vec![row(99, 1, &[], Some(2 * GIB))], Some(20 * GIB), false);
        let gpus = [gpu(false)];

        let readings = [&unreadable_rows, &row_without_bytes, &no_row].map(|sample| {
            memory_reading(&pass(
                AttributionSource::ProcessObservations,
                &gpus,
                sample,
                &host,
            ))
        });

        assert_eq!(readings, [(); 3].map(|()| MemoryReading::default()));
        assert_eq!(host_memory_method(HostScope::Separate, &host), None);
        assert_eq!(
            host_memory_method(HostScope::Separate, &HostMemory::NotMeasured),
            Some(HostMemoryMethod::Unavailable)
        );
    }

    #[test]
    fn an_unread_unified_host_charge_keeps_gpu_bytes_but_has_no_total() {
        let sample = sample(vec![row(41, 700, &[], Some(30 * GIB))], None, true);
        let gpus = [gpu(true)];
        let host = HostMemory::Unavailable(ProcessMemoryUnavailable::NotRunning);

        assert_eq!(
            memory_reading(&ReadingPass {
                host_used_before_start: None,
                ..pass(
                    AttributionSource::ProcessObservations,
                    &gpus,
                    &sample,
                    &host
                )
            }),
            MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 30 * GIB,
                    others_bytes: Some(0),
                    device_used_bytes: None,
                }],
                ..MemoryReading::default()
            }
        );
    }

    fn pass<'a>(
        source: AttributionSource,
        gpus: &'a [ReadingGpu],
        sample: &'a MemorySample,
        host: &'a HostMemory,
    ) -> ReadingPass<'a> {
        ReadingPass {
            source,
            gpus,
            identities: identities(),
            sample,
            process: &ProcessMemory::NotReported,
            host,
            host_scope: HostScope::Separate,
            host_used_before_start: Some(6 * GIB),
        }
    }

    fn identities() -> &'static BTreeSet<HostProcessIdentity> {
        static IDENTITIES: std::sync::LazyLock<BTreeSet<HostProcessIdentity>> =
            std::sync::LazyLock::new(|| {
                BTreeSet::from([HostProcessIdentity {
                    managed_node_id: SiteNodeId::for_test("node-a"),
                    process_id: 41,
                    process_start_token: 700,
                }])
            });
        &IDENTITIES
    }

    fn gpu(unified: bool) -> ReadingGpu {
        ReadingGpu {
            device_id: "GPU-a".to_owned(),
            unified,
        }
    }

    /// A sample with 40 of 64 GiB used on the host.
    fn sample(
        rows: Vec<ObservedAcceleratorProcess>,
        device_used: Option<u64>,
        unified: bool,
    ) -> MemorySample {
        MemorySample {
            host: Some(HostMemorySample {
                total_bytes: 64 * GIB,
                available_bytes: 24 * GIB,
                cached_bytes: None,
            }),
            accelerators: vec![AcceleratorSample {
                memory_total_bytes: (!unified).then_some(32 * GIB),
                memory_used_bytes: device_used,
                ..AcceleratorSample::new("GPU-a".to_owned())
            }],
            accelerator_processes: AcceleratorProcessObservation::Observed(vec![
                AcceleratorVendorProcessObservation {
                    vendor: AcceleratorVendor::Nvidia,
                    result: AcceleratorVendorProcessResult::Observed(rows),
                },
            ]),
        }
    }

    fn row(
        process_id: u32,
        start_token: u64,
        ancestors: &[(u32, u64)],
        bytes: Option<u64>,
    ) -> ObservedAcceleratorProcess {
        ObservedAcceleratorProcess {
            device_id: "GPU-a".to_owned(),
            process_id,
            process_start_token: start_token,
            ancestors: ancestors
                .iter()
                .map(|&(process_id, start_token)| ProcessLifetime {
                    process_id,
                    start_token,
                })
                .collect(),
            used_memory_bytes: bytes,
        }
    }
}
