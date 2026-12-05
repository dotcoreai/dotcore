//! One node's memory, read once, to ask what would fit there as if some of its workloads released
//! what they hold.
//!
//! It keeps one reading and one list of the node's workloads, so every question asked of it sees
//! the same facts however the node changes meanwhile. It tells which pools each workload draws
//! from, so a caller knows whose release can make room for whom, and judges a workload's estimate
//! against its own target's pools with others released. Like every capacity answer it is advice:
//! an unknown or stale fact gives an unknown answer.

use std::collections::BTreeSet;

use dotcore_domain::MemoryArchitecture;
use dotcore_proto::dotcore::deployment::v1::MemoryFit;
use dotcore_site::node::target_inventory::{CapabilityObservation, NodeMemoryReading};

use super::{NodeHardware, Policy, TargetCapacity, Workload, WorkloadKey, demand, fit};

/// One node's memory reading and the workloads it holds, kept as read.
#[derive(Clone, Debug)]
pub(crate) struct NodeSnapshot {
    hardware: NodeHardware,
    workloads: Vec<Workload>,
}

impl NodeSnapshot {
    /// Keeps the node's memory report and its `workloads`.
    pub(crate) fn new(
        memory: &CapabilityObservation<NodeMemoryReading>,
        workloads: Vec<Workload>,
    ) -> Self {
        Self {
            hardware: NodeHardware::reported(memory),
            workloads,
        }
    }

    /// The node's pools `workload` draws from, absent when it isn't one of the node's workloads.
    /// A dedicated workload draws from its own devices, or from every device of the node when its
    /// devices don't resolve, and from the host when it has a host estimate; a unified one draws
    /// from the host. Unknown when its devices don't resolve and the node reports none.
    pub(crate) fn drawn_pools(&self, workload: &WorkloadKey) -> Option<DrawnPools> {
        let workload = self.workload(workload)?;
        let mut pools = BTreeSet::new();
        match workload.memory_architecture {
            MemoryArchitecture::Dedicated => {
                let device_ids = if workload.device_ids.is_empty() {
                    let node_devices = self
                        .hardware
                        .devices
                        .iter()
                        .map(|device| device.device.id.clone())
                        .collect::<Vec<_>>();
                    if node_devices.is_empty() {
                        return Some(DrawnPools::Unknown);
                    }
                    node_devices
                } else {
                    workload.device_ids.clone()
                };
                pools.extend(device_ids.into_iter().map(PoolIdentity::Device));
                if workload.estimate.host_bytes.is_some_and(|bytes| bytes > 0) {
                    pools.insert(PoolIdentity::Host);
                }
            }
            MemoryArchitecture::Unified => {
                pools.insert(PoolIdentity::Host);
            }
        }
        Some(DrawnPools::Known(pools))
    }

    /// Whether `workload`'s estimate fits its own target's pools, in what is free now less the
    /// headroom, as if the `released` workloads and `workload` itself released what they hold.
    /// Unknown when it isn't one of the node's workloads, its estimate is unknown, or a pool fact
    /// it needs is unknown or stale.
    pub(crate) fn fit_if_released(
        &self,
        workload: &WorkloadKey,
        released: &[WorkloadKey],
    ) -> MemoryFit {
        let Some(requested) = self.workload(workload) else {
            return MemoryFit::Unknown;
        };
        let released = released
            .iter()
            .chain([workload])
            .cloned()
            .collect::<Vec<_>>();
        let target = TargetCapacity::for_target(
            requested.memory_architecture,
            &self.hardware,
            Some(&requested.device_ids),
        )
        .with_workloads(&self.workloads)
        .released(&released);
        fit(
            demand(&requested.estimate, &target).as_ref(),
            &target,
            None,
            Policy::FREE_NOW,
        )
    }

    /// The node's workload with `key`.
    fn workload(&self, key: &WorkloadKey) -> Option<&Workload> {
        self.workloads.iter().find(|workload| workload.key == *key)
    }
}

/// The pools of one node a workload draws from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DrawnPools {
    /// These pools.
    Known(BTreeSet<PoolIdentity>),

    /// Pools that can't be told, which may be any of the node's.
    Unknown,
}

impl DrawnPools {
    /// Whether two workloads of one node may draw from a common pool, so one's release can make
    /// room for the other; unknown pools may share any.
    pub(crate) fn shares(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Known(pools), Self::Known(others)) => !pools.is_disjoint(others),
            _ => true,
        }
    }
}

/// A memory pool of one node, named by whose memory it is.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PoolIdentity {
    /// The dedicated memory of the device with this vendor-native id.
    Device(String),

    /// The node's host memory.
    Host,
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        time::SystemTime,
    };

    use dotcore_domain::MemoryArchitecture::{self, Dedicated, Unified};
    use dotcore_node_hardware::{MachineDescription, MachineWorkload};
    use dotcore_proto::dotcore::deployment::v1::MemoryFit::{Exceeds, Fits, Unknown};
    use dotcore_site::node::target_inventory::{CapabilityObservation, NodeMemoryObservation};

    use super::{DrawnPools, NodeSnapshot, PoolIdentity};
    use crate::hardware::capacity::{Estimate, Workload, WorkloadKey, WorkloadPhase};

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn a_paused_workload_fits_once_the_running_one_releases_its_measured_use() {
        let machine = named("rtx-5090");
        let gpu = gpu_of(&machine);
        let snapshot = NodeSnapshot::new(
            &reading(&machine, &[on_gpu(&gpu, 20 * GIB)], false),
            vec![
                workload(
                    "running",
                    WorkloadPhase::Ready,
                    Dedicated,
                    &gpu,
                    Some(20 * GIB),
                ),
                workload("paused", WorkloadPhase::Other, Dedicated, &gpu, None),
                Workload {
                    estimate: Estimate::default(),
                    ..workload("unsized", WorkloadPhase::Other, Dedicated, &gpu, None)
                },
            ],
        );
        let key = WorkloadKey::inference;

        assert_eq!(snapshot.fit_if_released(&key("paused"), &[]), Exceeds);
        assert_eq!(
            snapshot.fit_if_released(&key("paused"), &[key("running")]),
            Fits
        );
        // Without an estimate or as a workload the node doesn't hold, nothing can be judged.
        assert_eq!(
            snapshot.fit_if_released(&key("unsized"), &[key("running")]),
            Unknown
        );
        assert_eq!(
            snapshot.fit_if_released(&key("elsewhere"), &[key("running")]),
            Unknown
        );
    }

    #[test]
    fn a_stale_reading_gives_unknown_even_with_every_workload_released() {
        let machine = named("rtx-5090");
        let gpu = gpu_of(&machine);
        let snapshot = NodeSnapshot::new(
            &reading(&machine, &[on_gpu(&gpu, 20 * GIB)], true),
            vec![
                workload(
                    "running",
                    WorkloadPhase::Ready,
                    Dedicated,
                    &gpu,
                    Some(20 * GIB),
                ),
                workload("paused", WorkloadPhase::Other, Dedicated, &gpu, None),
            ],
        );
        let key = WorkloadKey::inference;

        assert_eq!(snapshot.fit_if_released(&key("paused"), &[]), Unknown);
        assert_eq!(
            snapshot.fit_if_released(&key("paused"), &[key("running")]),
            Unknown
        );
    }

    #[test]
    fn unified_workloads_release_room_in_the_host_pool_they_share() {
        let machine = named("mac-64g");
        let gpu = gpu_of(&machine);
        let snapshot = NodeSnapshot::new(
            &reading(&machine, &[on_gpu(&gpu, 30 * GIB)], false),
            vec![
                Workload {
                    estimate: estimate(30 * GIB, None),
                    ..workload(
                        "running",
                        WorkloadPhase::Ready,
                        Unified,
                        &gpu,
                        Some(30 * GIB),
                    )
                },
                Workload {
                    estimate: estimate(30 * GIB, None),
                    ..workload("paused", WorkloadPhase::Other, Unified, &gpu, None)
                },
            ],
        );
        let key = WorkloadKey::inference;

        assert_eq!(
            snapshot.drawn_pools(&key("paused")),
            Some(known([PoolIdentity::Host]))
        );
        assert_eq!(snapshot.fit_if_released(&key("paused"), &[]), Exceeds);
        assert_eq!(
            snapshot.fit_if_released(&key("paused"), &[key("running")]),
            Fits
        );
    }

    #[test]
    fn workloads_share_pools_on_common_devices_or_the_host() {
        let machine = named("rtx-4090+rtx-4080");
        let gpus = machine.gpu_ids().map(str::to_owned).collect::<Vec<_>>();
        let first = Workload {
            estimate: estimate(8 * GIB, None),
            ..workload("first", WorkloadPhase::Ready, Dedicated, &gpus[0], None)
        };
        let second = workload("second", WorkloadPhase::Other, Dedicated, &gpus[1], None);
        let unresolved = Workload {
            device_ids: Vec::new(),
            estimate: estimate(8 * GIB, None),
            ..workload(
                "unresolved",
                WorkloadPhase::Other,
                Dedicated,
                &gpus[0],
                None,
            )
        };
        let workloads = vec![first, second, unresolved];
        let snapshot = NodeSnapshot::new(&reading(&machine, &[], false), workloads.clone());
        let pools = |id| snapshot.drawn_pools(&WorkloadKey::inference(id));

        let device = |index: usize| PoolIdentity::Device(gpus[index].clone());
        assert_eq!(pools("first"), Some(known([device(0)])));
        // A host estimate beside a dedicated device draws from the host too.
        assert_eq!(
            pools("second"),
            Some(known([device(1), PoolIdentity::Host]))
        );
        // Devices that don't resolve may be any of the node's.
        assert_eq!(pools("unresolved"), Some(known([device(0), device(1)])));
        assert_eq!(pools("elsewhere"), None);

        let shares = |a, b| pools(a).expect("pools").shares(&pools(b).expect("pools"));
        assert!(!shares("first", "second"));
        assert!(shares("first", "unresolved"));
        assert!(shares("second", "unresolved"));

        // Without a reading, unresolved devices can't be told and may share any pool.
        let unread = NodeSnapshot::new(&CapabilityObservation::Unavailable, workloads);
        let unknown = unread
            .drawn_pools(&WorkloadKey::inference("unresolved"))
            .expect("pools");
        assert_eq!(unknown, DrawnPools::Unknown);
        assert!(unknown.shares(&known([PoolIdentity::Host])));
        assert_eq!(
            unread.drawn_pools(&WorkloadKey::inference("first")),
            Some(known([device(0)]))
        );
    }

    /// A workload on `gpu` estimated at 20 GiB of accelerator memory and 1 GiB of host memory, with
    /// `attributed` accelerator memory there.
    fn workload(
        id: &str,
        phase: WorkloadPhase,
        memory_architecture: MemoryArchitecture,
        gpu: &str,
        attributed: Option<u64>,
    ) -> Workload {
        Workload {
            key: WorkloadKey::inference(id),
            phase,
            expects_use: phase != WorkloadPhase::Other,
            memory_architecture,
            device_ids: vec![gpu.to_owned()],
            estimate: estimate(20 * GIB, Some(GIB)),
            claim_while_running: false,
            attributed: attributed.map(|bytes| BTreeMap::from([(gpu.to_owned(), bytes)])),
        }
    }

    fn estimate(accelerator_bytes: u64, host_bytes: Option<u64>) -> Estimate {
        Estimate {
            accelerator_bytes: Some(accelerator_bytes),
            host_bytes,
        }
    }

    fn known<const N: usize>(pools: [PoolIdentity; N]) -> DrawnPools {
        DrawnPools::Known(BTreeSet::from(pools))
    }

    fn named(spec: &str) -> MachineDescription {
        let choices: Vec<_> = spec.split('+').map(str::to_owned).collect();
        MachineDescription::simulated(&choices, "amd64").expect("simulated machine")
    }

    fn gpu_of(machine: &MachineDescription) -> String {
        machine.gpu_ids().next().expect("a GPU").to_owned()
    }

    /// The memory reading of a machine running `running`, stale or fresh.
    fn reading(
        machine: &MachineDescription,
        running: &[MachineWorkload],
        stale: bool,
    ) -> CapabilityObservation<dotcore_site::node::target_inventory::NodeMemoryReading> {
        let snapshot = machine
            .render(running, SystemTime::now())
            .expect("rendered snapshot");
        NodeMemoryObservation::from_hardware_snapshot("node-a", &snapshot, stale).reading
    }

    fn on_gpu(gpu: &str, bytes: u64) -> MachineWorkload {
        MachineWorkload {
            gpu_bytes: [(gpu.to_owned(), bytes)].into(),
            host_bytes: 0,
        }
    }
}
