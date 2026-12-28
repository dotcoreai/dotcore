use std::{collections::BTreeMap, time::SystemTime};

use dotcore_catalog::context_behavior::{ContextBehavior, FullPool};
use dotcore_domain::MemoryArchitecture::{self, Dedicated, Unified};
use dotcore_node_hardware::{MachineDescription, MachineWorkload};
use dotcore_proto::dotcore::{
    catalog::v1::HardwareRequirements,
    deployment::v1::MemoryFit::{self, Exceeds, Fits, Unknown},
    observation::v1::{
        AcceleratorFacts, AcceleratorFactsSet, AcceleratorMemoryArchitecture,
        AcceleratorObservation, AcceleratorVendor, HardwareSnapshot, HostFacts, HostObservation,
        ObservationUnavailable, accelerator_observation, host_observation,
    },
};
use dotcore_site::node::target_inventory::{
    CapabilityObservation, NodeAcceleratorObservation, TargetCapabilityReconciler,
};

use super::evaluation::{Preview, host_reserve_bytes};
use super::{
    DeviceMemory, Estimate, EstimatePart, HostMemory,
    LargestTotalContext::{Bounded, Unbounded},
    MemoryParameterRange, NodeHardware, Occupancy, Policy, Pool, PoolDevice, PoolKind, PoolPreview,
    PoolView, Segment, SegmentSource, StartingContext, StartingContextRequest,
    StartingTotalContext::{DerivedTotal, LargestFit, Requested},
    TargetCapacity, WholePoolClaim, Workload, WorkloadKey, WorkloadPhase, combined_minimums,
    demand, fit, largest_fitting_value, largest_total_context, preview, starting_context,
    whole_pool_claim,
};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const POOL: u64 = 24_000;

/// Total of a synthetic unified pool, large enough to leave room beyond the host reserve.
const UNIFIED_POOL: u64 = 16 * GIB;

/// Host memory beside a synthetic dedicated device, idle and large enough to leave room for every
/// host estimate the synthetic cases make beyond the host reserve.
const HOST: u64 = 16 * GIB;

/// Driver-reserved memory of each named NVIDIA GPU at idle.
const RESERVED: u64 = 497 * MIB;

/// Expected answers for the target on one GPU of a named machine under one occupancy.
struct MachineCase {
    machine: &'static str,
    gpu: usize,
    occupancy: &'static str,
    pools: Vec<Pool>,
    fit_on_free: MemoryFit,
    fit_on_total: MemoryFit,
    largest_on_free: Option<u64>,
    largest_on_total: Option<u64>,
}

#[test]
fn named_machines_give_exact_pools_verdicts_and_largest_fits_under_each_occupancy() {
    const RTX_5090_TOTAL: u64 = 32_607 * MIB;
    const RTX_PRO_6000_TOTAL: u64 = 97_887 * MIB;
    const RTX_4090_TOTAL: u64 = 24 * GIB;
    const RTX_4080_TOTAL: u64 = 16 * GIB;
    const GB10_TOTAL: u64 = 130_596_048_896;
    const GB10_IDLE_USED: u64 = 7_938_146_304;
    const MAC_TOTAL: u64 = 64 * GIB;
    const MAC_WORKING_SET_LIMIT: u64 = 48 * GIB;
    let device = |id: &str, total, used| Pool {
        kind: PoolKind::Device,
        device: Some(named_gpu(id)),
        total_bytes: Some(total),
        working_set_limit_bytes: None,
        occupancy: Occupancy {
            measured_bytes: Some(used),
            ..Occupancy::default()
        },
    };
    let host = |total, used| Pool {
        kind: PoolKind::Host,
        device: None,
        ..device("5090", total, used)
    };
    let mac_host = |used| Pool {
        working_set_limit_bytes: Some(MAC_WORKING_SET_LIMIT),
        ..host(MAC_TOTAL, used)
    };
    let case = |machine, gpu, occupancy, pools, fits: [MemoryFit; 2], largest: [Option<u64>; 2]| {
        MachineCase {
            machine,
            gpu,
            occupancy,
            pools,
            fit_on_free: fits[0],
            fit_on_total: fits[1],
            largest_on_free: largest[0],
            largest_on_total: largest[1],
        }
    };
    let cases = [
        // One RTX 5090: the model and the desktop's GPU use count on the GPU, the desktop's host
        // use on the host.
        case(
            "rtx-5090",
            0,
            "idle",
            vec![
                device("5090", RTX_5090_TOTAL, RESERVED),
                host(64 * GIB, 4 * GIB),
            ],
            [Fits, Fits],
            [Some(222_527), Some(229_112)],
        ),
        case(
            "rtx-5090",
            0,
            "one running model",
            vec![
                device("5090", RTX_5090_TOTAL, RESERVED + 10 * GIB),
                host(64 * GIB, 4 * GIB),
            ],
            [Fits, Fits],
            [Some(140_607), Some(229_112)],
        ),
        case(
            "rtx-5090",
            0,
            "busy desktop",
            vec![
                device("5090", RTX_5090_TOTAL, RESERVED + 12 * GIB),
                host(64 * GIB, 12 * GIB),
            ],
            [Exceeds, Fits],
            [Some(124_223), Some(229_112)],
        ),
        case(
            "rtx-pro-6000",
            0,
            "idle",
            vec![
                device("6000", RTX_PRO_6000_TOTAL, RESERVED),
                host(64 * GIB, 4 * GIB),
            ],
            [Fits, Fits],
            [Some(739_545), Some(751_352)],
        ),
        case(
            "rtx-pro-6000",
            0,
            "one running model",
            vec![
                device("6000", RTX_PRO_6000_TOTAL, RESERVED + 10 * GIB),
                host(64 * GIB, 4 * GIB),
            ],
            [Fits, Fits],
            [Some(657_625), Some(751_352)],
        ),
        case(
            "rtx-pro-6000",
            0,
            "busy desktop",
            vec![
                device("6000", RTX_PRO_6000_TOTAL, RESERVED + 12 * GIB),
                host(64 * GIB, 12 * GIB),
            ],
            [Fits, Fits],
            [Some(641_241), Some(751_352)],
        ),
        // GB10 and the Mac: every byte, GPU or host, counts in the host pool.
        case(
            "gb10",
            0,
            "idle",
            vec![host(GB10_TOTAL, GB10_IDLE_USED)],
            [Fits, Fits],
            [Some(813_949), Some(956_432)],
        ),
        case(
            "gb10",
            0,
            "one running model",
            vec![host(GB10_TOTAL, GB10_IDLE_USED + 10 * GIB)],
            [Fits, Fits],
            [Some(732_029), Some(956_432)],
        ),
        case(
            "gb10",
            0,
            "busy desktop",
            vec![host(GB10_TOTAL, GB10_IDLE_USED + 20 * GIB)],
            [Fits, Fits],
            [Some(650_109), Some(956_432)],
        ),
        case(
            "mac-64g",
            0,
            "idle",
            vec![mac_host(8 * GIB)],
            [Fits, Fits],
            [Some(353_280), Some(484_352)],
        ),
        case(
            "mac-64g",
            0,
            "one running model",
            vec![mac_host(18 * GIB)],
            [Fits, Fits],
            [Some(271_360), Some(484_352)],
        ),
        case(
            "mac-64g",
            0,
            "busy desktop",
            vec![mac_host(28 * GIB)],
            [Fits, Fits],
            [Some(189_440), Some(484_352)],
        ),
        // Two GPUs of different sizes: each target is judged on its own GPU, so what runs on the
        // 24 GiB GPU never moves the 16 GiB target's answers.
        case(
            "rtx-4090+rtx-4080",
            0,
            "idle",
            vec![
                device("4090", RTX_4090_TOTAL, RESERVED),
                host(64 * GIB, 4 * GIB),
            ],
            [Fits, Fits],
            [Some(158_921), Some(164_864)],
        ),
        case(
            "rtx-4090+rtx-4080",
            0,
            "one running model",
            vec![
                device("4090", RTX_4090_TOTAL, RESERVED + 10 * GIB),
                host(64 * GIB, 4 * GIB),
            ],
            [Exceeds, Fits],
            [Some(77_001), Some(164_864)],
        ),
        case(
            "rtx-4090+rtx-4080",
            0,
            "busy desktop",
            vec![
                device("4090", RTX_4090_TOTAL, RESERVED + 12 * GIB),
                host(64 * GIB, 12 * GIB),
            ],
            [Exceeds, Fits],
            [Some(60_617), Some(164_864)],
        ),
        case(
            "rtx-4090+rtx-4080",
            1,
            "idle",
            vec![
                device("4080", RTX_4080_TOTAL, RESERVED),
                host(64 * GIB, 4 * GIB),
            ],
            [Exceeds, Exceeds],
            [Some(94_041), Some(99_328)],
        ),
        case(
            "rtx-4090+rtx-4080",
            1,
            "busy desktop",
            vec![
                device("4080", RTX_4080_TOTAL, RESERVED),
                host(64 * GIB, 12 * GIB),
            ],
            [Exceeds, Exceeds],
            [Some(94_041), Some(99_328)],
        ),
    ];

    // 20 GiB of accelerator memory and 2 GiB of host memory; for the largest fit, 4 GiB at the
    // smallest 1024-token total plus 128 KiB per token, and 1 GiB of host memory.
    let estimate = Estimate {
        accelerator_bytes: Some(20 * GIB),
        host_bytes: Some(2 * GIB),
    };
    let at = |tokens: u64| Estimate {
        accelerator_bytes: Some(4 * GIB + (tokens - 1024) * 128 * 1024),
        host_bytes: Some(GIB),
    };
    for case in cases {
        let target = machine_capacity(case.machine, case.gpu, case.occupancy);
        let label = format!("{} GPU {} {}", case.machine, case.gpu, case.occupancy);
        assert_eq!(target.pools, case.pools, "{label}");

        let demand_of = |estimate: Estimate| demand(&estimate, &target).expect("demand");
        let judge = |policy| fit(Some(&demand_of(estimate)), &target, None, policy);
        let largest = |policy| {
            largest_total_context(
                &target,
                None,
                policy,
                Some(1_048_576),
                (1024, &demand_of(at(1024))),
                (1025, &demand_of(at(1025))),
            )
            .map(|largest| match largest {
                Bounded(tokens) => tokens,
                Unbounded => panic!("{label}: the highest total bounds the largest fit"),
            })
        };
        assert_eq!(
            (judge(Policy::FREE_NOW), judge(Policy::TOTAL)),
            (case.fit_on_free, case.fit_on_total),
            "{label}"
        );
        assert_eq!(
            (largest(Policy::FREE_NOW), largest(Policy::TOTAL)),
            (case.largest_on_free, case.largest_on_total),
            "{label}"
        );
    }
}

#[test]
fn dedicated_demand_holds_the_accelerator_estimate_and_unified_demand_adds_the_host_estimate() {
    let estimate = Estimate {
        accelerator_bytes: Some(20 * GIB),
        host_bytes: Some(2 * GIB),
    };
    for (machine, expected) in [
        ("rtx-5090", vec![20 * GIB, 2 * GIB]),
        ("rtx-4090+rtx-4080", vec![20 * GIB, 2 * GIB]),
        ("gb10", vec![22 * GIB]),
        ("mac-64g", vec![22 * GIB]),
    ] {
        let target = machine_capacity(machine, 0, "idle");
        assert_eq!(
            demand(&estimate, &target).map(|demand| demand.bytes().to_vec()),
            Some(expected),
            "{machine}"
        );
        assert_eq!(
            demand(
                &Estimate {
                    accelerator_bytes: None,
                    ..estimate
                },
                &target
            ),
            None,
            "{machine}: no accelerator estimate, no demand"
        );
    }
}

#[test]
fn a_target_holding_both_mixed_gpus_splits_its_demand_and_divides_by_the_smaller_gpu() {
    let description = described("rtx-4090+rtx-4080");
    let snapshot = description
        .render(&[], SystemTime::now())
        .expect("rendered snapshot");
    let target = snapshot_capacity(&snapshot, description.gpu_ids().collect());
    let estimate = Estimate {
        accelerator_bytes: Some(20 * GIB + 1),
        host_bytes: Some(2 * GIB),
    };

    assert_eq!(
        demand(&estimate, &target).map(|demand| demand.bytes().to_vec()),
        Some(vec![10 * GIB + 1, 10 * GIB, 2 * GIB])
    );
    assert_eq!(target.accelerator_total_bytes(), Some(16 * GIB));
    assert_eq!(
        fit(
            demand(&estimate, &target).as_ref(),
            &target,
            None,
            Policy::FREE_NOW
        ),
        Fits
    );
}

#[test]
fn a_dedicated_target_whose_gpus_dont_resolve_reads_unknown() {
    let snapshot = described("rtx-4090+rtx-4080")
        .render(&[], SystemTime::now())
        .expect("rendered snapshot");
    let estimate = Estimate {
        accelerator_bytes: Some(GIB),
        host_bytes: None,
    };
    for selectors in [vec!["nvidia.com/gpu=2"], Vec::new()] {
        let target = snapshot_capacity(&snapshot, selectors.clone());
        let demand = demand(&estimate, &target);

        assert_eq!(target.accelerator_total_bytes(), None, "{selectors:?}");
        assert_eq!(
            (
                fit(demand.as_ref(), &target, None, Policy::FREE_NOW),
                fit(demand.as_ref(), &target, None, Policy::TOTAL),
            ),
            (Unknown, Unknown),
            "{selectors:?}"
        );
    }
}

#[test]
fn a_starting_workload_counts_its_accelerator_memory_once_and_holds_its_host_estimate_until_ready()
{
    const RTX_5090_FREE: [u64; 2] = [(32_607 - 497 - 3072) * MIB, (65_536 - 4096 - 256) * MIB];
    const GB10_IDLE_USED: u64 = 7_938_146_304;
    const GB10_FREE: u64 = 130_596_048_896 - GB10_IDLE_USED - 3328 * MIB;
    const MAC_FREE: u64 = (65_536 - 8192 - 3328) * MIB;
    let estimate = Estimate {
        accelerator_bytes: Some(3 * GIB),
        host_bytes: Some(256 * MIB),
    };
    for (machine, memory_architecture, running) in [
        ("rtx-5090", Dedicated, RTX_5090_FREE.to_vec()),
        ("gb10", Unified, vec![GB10_FREE]),
        ("mac-64g", Unified, vec![MAC_FREE]),
    ] {
        let description = described(machine);
        let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
        let claim = |attributed: Option<u64>| Workload {
            key: WorkloadKey::inference("starting"),
            expects_use: true,
            claim_while_running: false,
            phase: WorkloadPhase::Starting,
            memory_architecture,
            device_ids: vec![gpu.clone()],
            estimate,
            attributed: attributed.map(|bytes| BTreeMap::from([(gpu.clone(), bytes)])),
        };
        let loaded = |gpu_bytes| MachineWorkload {
            gpu_bytes: [(gpu.clone(), gpu_bytes)].into(),
            host_bytes: 256 * MIB,
        };
        let free = |workloads: &[MachineWorkload], claims: &[Workload]| {
            let snapshot = description
                .render(workloads, SystemTime::now())
                .expect("rendered snapshot");
            snapshot_capacity(&snapshot, vec![gpu.as_str()])
                .with_workloads(claims)
                .pools
                .iter()
                .map(Pool::free_bytes)
                .collect::<Vec<_>>()
        };
        // While it loads, its host estimate stays claimed beside the host memory it already uses.
        let holding_host = |free: Vec<Option<u64>>| {
            let host = free.len() - 1;
            free.into_iter()
                .enumerate()
                .map(|(index, bytes)| {
                    bytes.map(|bytes| bytes - u64::from(index == host) * 256 * MIB)
                })
                .collect::<Vec<_>>()
        };
        let running = running.into_iter().map(Some).collect::<Vec<_>>();

        // Ready, the workload counts its measured use only.
        assert_eq!(free(&[loaded(3 * GIB)], &[]), running, "{machine} ready");
        // Not loaded yet, its whole estimate is claimed.
        assert_eq!(
            free(&[], &[claim(None)]),
            running,
            "{machine} before loading"
        );
        // Loading, its accelerator claim counts only what its attributed use hasn't reached yet.
        assert_eq!(
            free(&[loaded(GIB)], &[claim(Some(GIB))]),
            holding_host(running.clone()),
            "{machine} partly loaded"
        );
        assert_eq!(
            free(&[loaded(3 * GIB)], &[claim(Some(3 * GIB))]),
            holding_host(running.clone()),
            "{machine} loaded"
        );
        // Measured above its estimate, it counts what it uses.
        assert_eq!(
            free(&[loaded(4 * GIB)], &[claim(Some(4 * GIB))]),
            holding_host(free(&[loaded(4 * GIB)], &[])),
            "{machine} above its estimate"
        );
    }
}

#[test]
fn a_whole_pool_claim_takes_the_free_memory_less_the_headroom_on_either_memory_architecture() {
    const RTX_5090_TOTAL: u64 = 32_607 * MIB;
    const GB10_TOTAL: u64 = 130_596_048_896;
    const GB10_IDLE_USED: u64 = 7_938_146_304;
    const MAC_TOTAL: u64 = 64 * GIB;
    const MAC_IDLE_USED: u64 = 8 * GIB;
    const MAC_WORKING_SET_LIMIT: u64 = 48 * GIB;
    let target = |machine: &str, claims: &[Workload]| {
        let description = described(machine);
        let snapshot = description
            .render(&[], SystemTime::now())
            .expect("rendered snapshot");
        snapshot_capacity(&snapshot, description.gpu_ids().collect()).with_workloads(claims)
    };
    let dedicated = |bytes| {
        Some(WholePoolClaim {
            bytes,
            margin_bytes: None,
            unknown_claim: None,
        })
    };
    let starting = |memory_architecture, gpu: &str, bytes| Workload {
        key: WorkloadKey::inference("starting"),
        phase: WorkloadPhase::Starting,
        expects_use: true,
        memory_architecture,
        device_ids: vec![gpu.to_owned()],
        estimate: Estimate {
            accelerator_bytes: Some(bytes),
            host_bytes: None,
        },
        claim_while_running: false,
        attributed: None,
    };

    // Dedicated: the smallest device's free memory less its headroom, on each device.
    assert_eq!(
        whole_pool_claim(&target("rtx-5090", &[])),
        dedicated(RTX_5090_TOTAL - RESERVED - RTX_5090_TOTAL / 100)
    );
    assert_eq!(
        whole_pool_claim(&target("rtx-4090+rtx-4080", &[])),
        dedicated(2 * (16 * GIB - RESERVED - 16 * GIB / 100))
    );

    // A deployment created before another loads claims only what the first leaves.
    let gpu_5090 = described("rtx-5090")
        .gpu_ids()
        .next()
        .expect("a GPU")
        .to_owned();
    assert_eq!(
        whole_pool_claim(&target(
            "rtx-5090",
            &[starting(Dedicated, &gpu_5090, 10 * GIB)]
        )),
        dedicated(RTX_5090_TOTAL - RESERVED - 10 * GIB - RTX_5090_TOTAL / 100)
    );

    // Without a fresh reading of the device's use, its total stands for its free memory.
    assert_eq!(
        whole_pool_claim(&capacity(Dedicated, Some(24 * GIB), None)),
        dedicated(24 * GIB)
    );

    // Unified: what is free now, starting claims included, less the host reserve the engine is
    // told to leave free.
    let gb10 = target("gb10", &[]);
    let gpu = described("gb10")
        .gpu_ids()
        .next()
        .expect("a GPU")
        .to_owned();
    assert_eq!(
        whole_pool_claim(&gb10),
        Some(WholePoolClaim {
            bytes: GB10_TOTAL - GB10_IDLE_USED - 10 * GIB,
            margin_bytes: Some(10 * GIB),
            unknown_claim: None,
        })
    );
    assert_eq!(
        whole_pool_claim(&target("gb10", &[starting(Unified, &gpu, 20 * GIB)])),
        Some(WholePoolClaim {
            bytes: GB10_TOTAL - GB10_IDLE_USED - 20 * GIB - 10 * GIB,
            margin_bytes: Some(10 * GIB),
            unknown_claim: None,
        })
    );

    // Apple: the same, at most the Metal working-set limit, which the engine sizes itself
    // against, so it is told to leave free what the limit holds beyond the claim.
    let mac_gpu = described("mac-64g")
        .gpu_ids()
        .next()
        .expect("a GPU")
        .to_owned();
    assert_eq!(
        whole_pool_claim(&target("mac-64g", &[starting(Unified, &mac_gpu, 20 * GIB)])),
        Some(WholePoolClaim {
            bytes: MAC_TOTAL - MAC_IDLE_USED - 20 * GIB - 8 * GIB,
            margin_bytes: Some(MAC_WORKING_SET_LIMIT - 28 * GIB),
            unknown_claim: None,
        })
    );
    let roomy_mac = NodeHardware {
        devices: vec![DeviceMemory {
            device: PoolDevice {
                id: mac_gpu,
                ..PoolDevice::default()
            },
            total_bytes: None,
            used_bytes: None,
            working_set_limit_bytes: Some(40 * GIB),
        }],
        host: Some(HostMemory {
            total_bytes: MAC_TOTAL,
            available_bytes: Some(60 * GIB),
        }),
    };
    assert_eq!(
        whole_pool_claim(&TargetCapacity::for_target(Unified, &roomy_mac, None)),
        Some(WholePoolClaim {
            bytes: 40 * GIB,
            margin_bytes: Some(0),
            unknown_claim: None,
        })
    );

    // Unknown without free unified memory or a device total.
    assert_eq!(
        whole_pool_claim(&capacity(Unified, Some(UNIFIED_POOL), None)),
        None
    );
    assert_eq!(whole_pool_claim(&capacity(Dedicated, None, None)), None);
}

#[test]
fn a_whole_pool_claim_leaves_out_a_claim_of_unknown_size_and_names_its_workload() {
    const GB10_TOTAL: u64 = 130_596_048_896;
    const GB10_IDLE_USED: u64 = 7_938_146_304;
    let target = |machine: &str, claims: &[Workload]| {
        let description = described(machine);
        let snapshot = description
            .render(&[], SystemTime::now())
            .expect("rendered snapshot");
        snapshot_capacity(&snapshot, description.gpu_ids().collect()).with_workloads(claims)
    };
    let gpu = |machine: &str| {
        described(machine)
            .gpu_ids()
            .next()
            .expect("a GPU")
            .to_owned()
    };
    let starting = |key: &str, memory_architecture, gpu: String, bytes| Workload {
        key: WorkloadKey::inference(key),
        phase: WorkloadPhase::Starting,
        expects_use: true,
        memory_architecture,
        device_ids: vec![gpu],
        estimate: Estimate {
            accelerator_bytes: bytes,
            host_bytes: None,
        },
        claim_while_running: false,
        attributed: None,
    };

    // Dedicated: the claims that are known still count; the first unknown one is named.
    let gpu_5090 = gpu("rtx-5090");
    assert_eq!(
        whole_pool_claim(&target(
            "rtx-5090",
            &[
                starting("known", Dedicated, gpu_5090.clone(), Some(10 * GIB)),
                starting("unknown", Dedicated, gpu_5090.clone(), None),
                starting("also-unknown", Dedicated, gpu_5090, None),
            ]
        )),
        Some(WholePoolClaim {
            bytes: 32_607 * MIB - RESERVED - 10 * GIB - 32_607 * MIB / 100,
            margin_bytes: None,
            unknown_claim: Some(WorkloadKey::inference("unknown")),
        })
    );

    // Unified: the same, where a claim of unknown size used to leave the claim unknown.
    assert_eq!(
        whole_pool_claim(&target(
            "gb10",
            &[starting("unknown", Unified, gpu("gb10"), None)]
        )),
        Some(WholePoolClaim {
            bytes: GB10_TOTAL - GB10_IDLE_USED - 10 * GIB,
            margin_bytes: Some(10 * GIB),
            unknown_claim: Some(WorkloadKey::inference("unknown")),
        })
    );
}

#[test]
fn a_whole_pool_claim_on_a_stale_device_reading_takes_its_total_less_the_known_claims() {
    let workload = |key: &str, phase, bytes, claim_while_running| Workload {
        key: WorkloadKey::inference(key),
        phase,
        expects_use: true,
        memory_architecture: Dedicated,
        device_ids: vec!["GPU-a".to_owned()],
        estimate: Estimate {
            accelerator_bytes: bytes,
            host_bytes: None,
        },
        claim_while_running,
        attributed: None,
    };
    let stale = capacity(Dedicated, Some(24 * GIB), None);

    // A starting claim and a claim held while running both come off the device's total, with no
    // headroom, as before any claim.
    assert_eq!(
        whole_pool_claim(&stale.clone().with_workloads(&[
            workload("starting", WorkloadPhase::Starting, Some(10 * GIB), false),
            workload("growing", WorkloadPhase::Ready, Some(6 * GIB), true),
        ])),
        Some(WholePoolClaim {
            bytes: 8 * GIB,
            margin_bytes: None,
            unknown_claim: None,
        })
    );

    // A ready workload without such a claim has no measured use to count, so nothing comes off.
    assert_eq!(
        whole_pool_claim(&stale.clone().with_workloads(&[workload(
            "ready",
            WorkloadPhase::Ready,
            Some(6 * GIB),
            false
        )])),
        Some(WholePoolClaim {
            bytes: 24 * GIB,
            margin_bytes: None,
            unknown_claim: None,
        })
    );

    // A claim of unknown size is still left out and named.
    assert_eq!(
        whole_pool_claim(&stale.with_workloads(&[
            workload("known", WorkloadPhase::Starting, Some(10 * GIB), false),
            workload("unknown", WorkloadPhase::Starting, None, false),
        ])),
        Some(WholePoolClaim {
            bytes: 14 * GIB,
            margin_bytes: None,
            unknown_claim: Some(WorkloadKey::inference("unknown")),
        })
    );
}

#[test]
fn a_whole_pool_claim_across_a_read_device_and_a_stale_one_takes_the_smaller_room_on_each() {
    let device = |id: &str, used_bytes| DeviceMemory {
        device: PoolDevice {
            id: id.to_owned(),
            ..PoolDevice::default()
        },
        total_bytes: Some(24 * GIB),
        used_bytes,
        working_set_limit_bytes: None,
    };
    let target = |used_on_a, claims: &[Workload]| {
        let node = NodeHardware {
            devices: vec![device("GPU-a", Some(used_on_a)), device("GPU-b", None)],
            host: Some(HostMemory {
                total_bytes: HOST,
                available_bytes: Some(HOST),
            }),
        };
        let device_ids = ["GPU-a".to_owned(), "GPU-b".to_owned()];
        TargetCapacity::for_target(Dedicated, &node, Some(&device_ids)).with_workloads(claims)
    };
    let starting_on_b = Workload {
        key: WorkloadKey::inference("starting"),
        phase: WorkloadPhase::Starting,
        expects_use: true,
        memory_architecture: Dedicated,
        device_ids: vec!["GPU-b".to_owned()],
        estimate: Estimate {
            accelerator_bytes: Some(10 * GIB),
            host_bytes: None,
        },
        claim_while_running: false,
        attributed: None,
    };
    let claim = |bytes| {
        Some(WholePoolClaim {
            bytes,
            margin_bytes: None,
            unknown_claim: None,
        })
    };

    // The read device has less room: its free memory less its headroom, on each device.
    assert_eq!(
        whole_pool_claim(&target(16 * GIB, &[])),
        claim(2 * (8 * GIB - 24 * GIB / 100))
    );

    // The stale device has less room: its total less the claim known there, on each device.
    assert_eq!(
        whole_pool_claim(&target(4 * GIB, &[starting_on_b])),
        claim(2 * 14 * GIB)
    );
}

#[test]
fn a_not_sized_deployment_claims_the_whole_pool_until_measured_then_its_measured_use() {
    const TOTAL: u64 = 32_607 * MIB;
    let description = described("rtx-5090");
    let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
    let pools = |gpu_bytes: u64, workload: &Workload| {
        let snapshot = description
            .render(
                &[MachineWorkload {
                    gpu_bytes: [(gpu.clone(), gpu_bytes)].into(),
                    host_bytes: 0,
                }],
                SystemTime::now(),
            )
            .expect("rendered snapshot");
        snapshot_capacity(&snapshot, vec![gpu.as_str()])
            .with_workloads(std::slice::from_ref(workload))
    };
    let idle = pools(
        0,
        &Workload {
            key: WorkloadKey::inference("unused"),
            phase: WorkloadPhase::Other,
            expects_use: false,
            memory_architecture: Dedicated,
            device_ids: Vec::new(),
            estimate: Estimate::default(),
            claim_while_running: false,
            attributed: None,
        },
    );
    let claim = whole_pool_claim(&idle).expect("whole-pool claim");
    let deployment = |phase, gpu_bytes: u64| Workload {
        key: WorkloadKey::inference("not-sized"),
        phase,
        expects_use: true,
        memory_architecture: Dedicated,
        device_ids: vec![gpu.clone()],
        estimate: Estimate {
            accelerator_bytes: Some(claim.bytes),
            host_bytes: None,
        },
        claim_while_running: false,
        attributed: (gpu_bytes > 0).then(|| BTreeMap::from([(gpu.clone(), gpu_bytes)])),
    };

    // The claim is the idle device's free memory less its headroom, which stays free.
    assert_eq!(claim.bytes, TOTAL - RESERVED - TOTAL / 100);
    let loading = pools(2 * GIB, &deployment(WorkloadPhase::Starting, 2 * GIB));
    assert_eq!(loading.pools[0].free_bytes(), Some(TOTAL / 100));
    assert_eq!(
        loading.pools[0].occupancy.workloads,
        vec![
            segment(SegmentSource::Measured, "not-sized", 2 * GIB),
            segment(SegmentSource::Claimed, "not-sized", claim.bytes - 2 * GIB),
        ]
    );
    let measured = pools(6 * GIB, &deployment(WorkloadPhase::Ready, 6 * GIB));
    assert_eq!(
        measured.pools[0].free_bytes(),
        Some(TOTAL - 497 * MIB - 6 * GIB)
    );
    assert_eq!(
        measured.pools[0].occupancy.workloads,
        vec![segment(SegmentSource::Measured, "not-sized", 6 * GIB)]
    );
}

#[test]
fn a_unified_claim_subtracts_all_of_its_attributed_memory_whatever_the_device_id() {
    const GB10_IDLE_USED: u64 = 7_938_146_304;
    const GB10_FREE: u64 = 130_596_048_896 - GB10_IDLE_USED - (3328 + 256) * MIB;
    const MAC_FREE: u64 = (65_536 - 8192 - 3328 - 256) * MIB;
    for (machine, free_while_loading) in [("gb10", GB10_FREE), ("mac-64g", MAC_FREE)] {
        let description = described(machine);
        let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
        let snapshot = description
            .render(
                &[MachineWorkload {
                    gpu_bytes: [(gpu.clone(), GIB)].into(),
                    host_bytes: 256 * MIB,
                }],
                SystemTime::now(),
            )
            .expect("rendered snapshot");
        // A native runtime may attribute memory to no device, and the claim's devices may not
        // resolve.
        let claim = Workload {
            key: WorkloadKey::inference("starting"),
            expects_use: true,
            claim_while_running: false,
            phase: WorkloadPhase::Starting,
            memory_architecture: Unified,
            device_ids: Vec::new(),
            estimate: Estimate {
                accelerator_bytes: Some(3 * GIB),
                host_bytes: Some(256 * MIB),
            },
            attributed: Some(BTreeMap::from([(String::new(), GIB)])),
        };

        assert_eq!(
            snapshot_capacity(&snapshot, vec![gpu.as_str()])
                .with_workloads(&[claim])
                .pools
                .iter()
                .map(Pool::free_bytes)
                .collect::<Vec<_>>(),
            vec![Some(free_while_loading)],
            "{machine}"
        );
    }
}

#[test]
fn an_unsized_starting_workload_makes_the_pools_it_may_use_unknown() {
    const GPU_1_FREE: u64 = 16 * GIB - 497 * MIB;
    const HOST_FREE: u64 = (60 - 2) * GIB;
    let description = described("rtx-4090+rtx-4080");
    let gpus = description.gpu_ids().map(str::to_owned).collect::<Vec<_>>();
    let snapshot = description
        .render(&[], SystemTime::now())
        .expect("rendered snapshot");
    let unsized_claim = |memory_architecture, device_ids: Vec<String>| Workload {
        key: WorkloadKey::inference("starting"),
        expects_use: true,
        claim_while_running: false,
        phase: WorkloadPhase::Starting,
        memory_architecture,
        device_ids,
        estimate: Estimate {
            accelerator_bytes: None,
            host_bytes: Some(2 * GIB),
        },
        attributed: None,
    };
    let judged = |gpu: &str, claim: &Workload| {
        let target =
            snapshot_capacity(&snapshot, vec![gpu]).with_workloads(std::slice::from_ref(claim));
        let estimate = Estimate {
            accelerator_bytes: Some(GIB),
            host_bytes: None,
        };
        (
            target
                .pools
                .iter()
                .map(Pool::free_bytes)
                .collect::<Vec<_>>(),
            fit(
                demand(&estimate, &target).as_ref(),
                &target,
                None,
                Policy::FREE_NOW,
            ),
        )
    };

    // Its own GPU reads unknown; the other GPU and its host estimate still count.
    let claim = unsized_claim(Dedicated, vec![gpus[0].clone()]);
    assert_eq!(
        judged(&gpus[0], &claim),
        (vec![None, Some(HOST_FREE)], Unknown)
    );
    assert_eq!(
        judged(&gpus[1], &claim),
        (vec![Some(GPU_1_FREE), Some(HOST_FREE)], Fits)
    );

    // On unified memory its accelerator memory comes from the host pool, which reads unknown.
    let gb10 = described("gb10");
    let gb10_gpu = gb10.gpu_ids().next().expect("a GPU").to_owned();
    let gb10_snapshot = gb10
        .render(&[], SystemTime::now())
        .expect("rendered snapshot");
    assert_eq!(
        snapshot_capacity(&gb10_snapshot, vec![gb10_gpu.as_str()])
            .with_workloads(&[unsized_claim(Unified, vec![gb10_gpu.clone()])])
            .pools
            .iter()
            .map(Pool::free_bytes)
            .collect::<Vec<_>>(),
        vec![None]
    );
}

#[test]
fn a_starting_workload_with_an_unknown_claim_keeps_its_measured_use() {
    let description = described("rtx-5090");
    let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
    let snapshot = description
        .render(
            &[MachineWorkload {
                gpu_bytes: [(gpu.clone(), 3 * GIB)].into(),
                host_bytes: 0,
            }],
            SystemTime::now(),
        )
        .expect("rendered snapshot");
    let starting = |device_ids: Vec<String>| Workload {
        key: WorkloadKey::inference("starting"),
        expects_use: true,
        claim_while_running: false,
        phase: WorkloadPhase::Starting,
        memory_architecture: Dedicated,
        device_ids,
        estimate: Estimate {
            accelerator_bytes: None,
            host_bytes: None,
        },
        attributed: Some(BTreeMap::from([(gpu.clone(), 3 * GIB)])),
    };

    // Without an accelerator estimate, or with devices that don't resolve, its claim on the GPU is
    // unknown, but the use attributed to it there is still its own.
    for device_ids in [vec![gpu.clone()], Vec::new()] {
        let gpu_pool = &snapshot_capacity(&snapshot, vec![gpu.as_str()])
            .with_workloads(&[starting(device_ids.clone())])
            .pools[0];
        assert_eq!(gpu_pool.free_bytes(), None, "{device_ids:?}");
        assert_eq!(
            gpu_pool.occupancy.workloads,
            vec![segment(SegmentSource::Measured, "starting", 3 * GIB)],
            "{device_ids:?}"
        );
        assert_eq!(
            gpu_pool.occupancy.other_bytes(),
            Some(RESERVED),
            "{device_ids:?}"
        );
    }
}

#[test]
fn a_starting_workload_whose_gpus_dont_resolve_makes_its_nodes_gpu_pools_unknown() {
    const HOST_FREE: u64 = (60 - 2) * GIB;
    let description = described("rtx-4090+rtx-4080");
    let snapshot = description
        .render(&[], SystemTime::now())
        .expect("rendered snapshot");
    let claim = Workload {
        key: WorkloadKey::inference("starting"),
        expects_use: true,
        claim_while_running: false,
        phase: WorkloadPhase::Starting,
        memory_architecture: Dedicated,
        device_ids: Vec::new(),
        estimate: Estimate {
            accelerator_bytes: Some(10 * GIB),
            host_bytes: Some(2 * GIB),
        },
        attributed: None,
    };

    // It could be on either GPU, so neither target's GPU is judged; its host estimate counts.
    for gpu in description.gpu_ids() {
        assert_eq!(
            snapshot_capacity(&snapshot, vec![gpu])
                .with_workloads(std::slice::from_ref(&claim))
                .pools
                .iter()
                .map(Pool::free_bytes)
                .collect::<Vec<_>>(),
            vec![None, Some(HOST_FREE)],
            "{gpu}"
        );
    }
}

#[test]
fn attribution_newer_than_the_gpu_reading_subtracts_at_most_its_measured_use() {
    const TOTAL: u64 = 32_607 * MIB;
    let description = described("rtx-5090");
    let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
    let claim = |estimate_bytes: u64, attributed: u64| Workload {
        key: WorkloadKey::inference("starting"),
        expects_use: true,
        claim_while_running: false,
        phase: WorkloadPhase::Starting,
        memory_architecture: Dedicated,
        device_ids: vec![gpu.clone()],
        estimate: Estimate {
            accelerator_bytes: Some(estimate_bytes),
            host_bytes: None,
        },
        attributed: Some(BTreeMap::from([(gpu.clone(), attributed)])),
    };
    let gpu_free = |gpu_bytes: u64, claims: &[Workload]| {
        let workloads = (gpu_bytes > 0)
            .then(|| MachineWorkload {
                gpu_bytes: [(gpu.clone(), gpu_bytes)].into(),
                host_bytes: 0,
            })
            .into_iter()
            .collect::<Vec<_>>();
        let snapshot = description
            .render(&workloads, SystemTime::now())
            .expect("rendered snapshot");
        snapshot_capacity(&snapshot, vec![gpu.as_str()])
            .with_workloads(claims)
            .pools[0]
            .free_bytes()
    };

    // The GPU reading shows only the driver's 497 MiB, older than the 3 GiB attributed: the claim
    // still takes the 3 GiB the reading doesn't show.
    assert_eq!(
        gpu_free(0, &[claim(3 * GIB, 3 * GIB)]),
        Some(TOTAL - 3 * GIB)
    );
    // Two loading workloads subtract together at most the GPU's 1 GiB and 497 MiB measured use.
    assert_eq!(
        gpu_free(GIB, &[claim(GIB, GIB), claim(3 * GIB, 3 * GIB)]),
        Some(TOTAL - 4 * GIB)
    );
}

#[test]
fn a_claim_counts_only_in_the_pools_it_shares_with_the_target() {
    let description = described("rtx-4090+rtx-4080");
    let gpus = description.gpu_ids().map(str::to_owned).collect::<Vec<_>>();
    let snapshot = description
        .render(&[], SystemTime::now())
        .expect("rendered snapshot");
    let claim = Workload {
        key: WorkloadKey::inference("starting"),
        expects_use: true,
        claim_while_running: false,
        phase: WorkloadPhase::Starting,
        memory_architecture: Dedicated,
        device_ids: vec![gpus[0].clone()],
        estimate: Estimate {
            accelerator_bytes: Some(10 * GIB),
            host_bytes: Some(2 * GIB),
        },
        attributed: None,
    };
    let claimed = |gpu: &str| {
        snapshot_capacity(&snapshot, vec![gpu])
            .with_workloads(std::slice::from_ref(&claim))
            .pools
            .iter()
            .map(|pool| pool.occupancy.claimed_bytes())
            .collect::<Vec<_>>()
    };

    // The 24 GiB GPU's target sees the claim on its GPU and the host; the 16 GiB one on the host.
    assert_eq!(claimed(&gpus[0]), vec![Some(10 * GIB), Some(2 * GIB)]);
    assert_eq!(claimed(&gpus[1]), vec![Some(0), Some(2 * GIB)]);
}

#[test]
fn a_preview_draws_each_pool_with_the_verdicts_the_evaluator_gives_on_named_machines() {
    const RTX_5090_TOTAL: u64 = 32_607 * MIB;
    // A device pool's total less its 1% headroom, rounded down to whole bytes.
    const RTX_5090_LINE: u64 = 33_849_008_456;
    // A host pool's total less its reserve: 8 GiB on 64 GiB, 10 GiB on GB10.
    const HOST_64G_LINE: u64 = 64 * GIB - 8 * GIB;
    const GB10_TOTAL: u64 = 130_596_048_896;
    const GB10_IDLE_USED: u64 = 7_938_146_304;
    const GB10_LINE: u64 = GB10_TOTAL - 10 * GIB;
    let rtx_5090 = named_gpu("5090");
    let estimate = |accelerator_bytes, host_bytes| Estimate {
        accelerator_bytes: Some(accelerator_bytes),
        host_bytes: Some(host_bytes),
    };
    let ready = |gpu: &str, memory_architecture, estimate, attributed: Option<u64>| Workload {
        key: WorkloadKey::inference("running"),
        expects_use: true,
        claim_while_running: false,
        phase: WorkloadPhase::Ready,
        memory_architecture,
        device_ids: vec![gpu.to_owned()],
        estimate,
        attributed: attributed.map(|bytes| BTreeMap::from([(gpu.to_owned(), bytes)])),
    };
    let device_pool = |segments, free_memory_fit, over_by_bytes, beyond_total| PoolPreview {
        pool: PoolView {
            kind: PoolKind::Device,
            device: Some(rtx_5090.clone()),
            total_bytes: Some(RTX_5090_TOTAL),
            segments,
            over_total_bytes: if beyond_total { over_by_bytes } else { 0 },
        },
        fit_line_bytes: Some(RTX_5090_LINE),
        free_memory_fit,
        over_by_bytes,
        beyond_total,
    };
    let host_pool = |total, line, segments, free_memory_fit| PoolPreview {
        pool: PoolView {
            kind: PoolKind::Host,
            device: None,
            total_bytes: Some(total),
            segments,
            over_total_bytes: 0,
        },
        fit_line_bytes: Some(line),
        free_memory_fit,
        over_by_bytes: 0,
        beyond_total: false,
    };
    let rtx_5090_desktop = described("rtx-5090");
    let rtx_5090_gpu = rtx_5090.id.as_str();
    let model = MachineWorkload {
        gpu_bytes: [(rtx_5090_gpu.to_owned(), 10 * GIB)].into(),
        host_bytes: GIB,
    };
    let running = ready(
        rtx_5090_gpu,
        Dedicated,
        estimate(10 * GIB, GIB),
        Some(10 * GIB),
    );
    let gb10 = described("gb10");
    let gb10_gpu = gb10.gpu_ids().next().expect("a GPU").to_owned();
    let mac = described("mac-64g");
    let mac_gpu = mac.gpu_ids().next().expect("a GPU").to_owned();
    let starting = Workload {
        key: WorkloadKey::inference("starting"),
        expects_use: true,
        phase: WorkloadPhase::Starting,
        ..ready(&gb10_gpu, Unified, estimate(3 * GIB, 256 * MIB), None)
    };
    let cases = [
        (
            "rtx-5090 idle",
            &rtx_5090_desktop,
            Vec::new(),
            Vec::new(),
            estimate(20 * GIB, GIB),
            vec![
                device_pool(vec![other(497 * MIB), previewed(20 * GIB)], Fits, 0, false),
                host_pool(
                    64 * GIB,
                    HOST_64G_LINE,
                    vec![other(4 * GIB), previewed(GIB)],
                    Fits,
                ),
            ],
        ),
        // The running model's GPU use is attributed to it; its host estimate stands for its host
        // use.
        (
            "rtx-5090 past the total",
            &rtx_5090_desktop,
            vec![model.clone()],
            vec![running.clone()],
            estimate(22 * GIB, 0),
            vec![
                device_pool(
                    vec![
                        segment(SegmentSource::Measured, "running", 10 * GIB),
                        other(497 * MIB),
                        previewed(22 * GIB),
                    ],
                    Exceeds,
                    32 * GIB + 497 * MIB - RTX_5090_TOTAL,
                    true,
                ),
                host_pool(
                    64 * GIB,
                    HOST_64G_LINE,
                    vec![
                        segment(SegmentSource::Estimated, "running", GIB),
                        other(4 * GIB),
                    ],
                    Fits,
                ),
            ],
        ),
        // A running model claimed while running keeps claiming what its attributed use hasn't
        // reached yet.
        (
            "rtx-5090 with a model claimed while running",
            &rtx_5090_desktop,
            vec![MachineWorkload {
                gpu_bytes: [(rtx_5090_gpu.to_owned(), 4 * GIB)].into(),
                host_bytes: GIB,
            }],
            vec![Workload {
                claim_while_running: true,
                ..ready(
                    rtx_5090_gpu,
                    Dedicated,
                    estimate(10 * GIB, GIB),
                    Some(4 * GIB),
                )
            }],
            estimate(8 * GIB, 0),
            vec![
                device_pool(
                    vec![
                        segment(SegmentSource::Measured, "running", 4 * GIB),
                        segment(SegmentSource::Claimed, "running", 6 * GIB),
                        other(497 * MIB),
                        previewed(8 * GIB),
                    ],
                    Fits,
                    0,
                    false,
                ),
                host_pool(
                    64 * GIB,
                    HOST_64G_LINE,
                    vec![
                        segment(SegmentSource::Estimated, "running", GIB),
                        other(4 * GIB),
                    ],
                    Fits,
                ),
            ],
        ),
        // One byte past the line, the demand still fits under the total but not the headroom.
        (
            "rtx-5090 within the headroom",
            &rtx_5090_desktop,
            vec![model],
            vec![running],
            estimate(RTX_5090_LINE - 10 * GIB - 497 * MIB + 1, 0),
            vec![
                device_pool(
                    vec![
                        segment(SegmentSource::Measured, "running", 10 * GIB),
                        other(497 * MIB),
                        previewed(RTX_5090_LINE - 10 * GIB - 497 * MIB + 1),
                    ],
                    Exceeds,
                    1,
                    false,
                ),
                host_pool(
                    64 * GIB,
                    HOST_64G_LINE,
                    vec![
                        segment(SegmentSource::Estimated, "running", GIB),
                        other(4 * GIB),
                    ],
                    Fits,
                ),
            ],
        ),
        // Nothing of the starting deployment is measured yet: its whole estimate is claimed.
        (
            "gb10 with a starting deployment",
            &gb10,
            Vec::new(),
            vec![starting],
            estimate(20 * GIB, 2 * GIB),
            vec![host_pool(
                GB10_TOTAL,
                GB10_LINE,
                vec![
                    segment(SegmentSource::Claimed, "starting", 3 * GIB + 256 * MIB),
                    other(GB10_IDLE_USED),
                    previewed(22 * GIB),
                ],
                Fits,
            )],
        ),
        // A native runtime attributes nothing: the ready model's estimate stands for its use.
        (
            "mac-64g with an unattributed model",
            &mac,
            vec![MachineWorkload {
                gpu_bytes: [(mac_gpu.clone(), 4 * GIB)].into(),
                host_bytes: 0,
            }],
            vec![ready(&mac_gpu, Unified, estimate(4 * GIB, 0), None)],
            estimate(20 * GIB, 0),
            vec![host_pool(
                64 * GIB,
                HOST_64G_LINE,
                vec![
                    segment(SegmentSource::Estimated, "running", 4 * GIB),
                    other(8 * GIB),
                    previewed(20 * GIB),
                ],
                Fits,
            )],
        ),
    ];
    for (case, machine, running, workloads, estimate, pools) in cases {
        let gpu = machine.gpu_ids().next().expect("a GPU");
        let snapshot = machine
            .render(&running, SystemTime::now())
            .expect("rendered snapshot");
        let target = snapshot_capacity(&snapshot, vec![gpu]).with_workloads(&workloads);
        let demand = demand(&estimate, &target);

        let previewed = preview(demand.as_ref(), &target, None);

        // Its verdict is the evaluator's, and each pool draws its measured and claimed use with
        // the demand added.
        let verdict = fit(demand.as_ref(), &target, None, Policy::FREE_NOW);
        assert_eq!(
            previewed,
            Preview {
                pools,
                free_memory_fit: verdict,
            },
            "{case}"
        );
        let demand = demand.expect("demand");
        for (index, pool) in target.pools.iter().enumerate() {
            let drawn = previewed.pools[index]
                .pool
                .segments
                .iter()
                .map(|segment| segment.bytes)
                .sum::<u64>();
            assert_eq!(
                drawn,
                pool.occupancy.measured_bytes.expect("measured")
                    + pool.occupancy.claimed_bytes().expect("claimed")
                    + demand.bytes()[index],
                "{case}"
            );
        }
    }
}

#[test]
fn a_preview_of_an_unknown_pool_draws_what_is_known_and_judges_nothing() {
    let description = described("rtx-4090+rtx-4080");
    let gpus = description.gpu_ids().map(str::to_owned).collect::<Vec<_>>();
    let snapshot = description
        .render(&[], SystemTime::now())
        .expect("rendered snapshot");
    // A starting deployment of unknown size on the GPU leaves its claim there unknown.
    let unsized_workload = Workload {
        key: WorkloadKey::inference("starting"),
        expects_use: true,
        claim_while_running: false,
        phase: WorkloadPhase::Starting,
        memory_architecture: Dedicated,
        device_ids: vec![gpus[0].clone()],
        estimate: Estimate {
            accelerator_bytes: None,
            host_bytes: Some(2 * GIB),
        },
        attributed: None,
    };
    let target = snapshot_capacity(&snapshot, vec![gpus[0].as_str()])
        .with_workloads(std::slice::from_ref(&unsized_workload));
    let estimate = Estimate {
        accelerator_bytes: Some(GIB),
        host_bytes: None,
    };

    let previewed_on_gpu = preview(demand(&estimate, &target).as_ref(), &target, None);

    assert_eq!(
        previewed_on_gpu.pools[0],
        PoolPreview {
            pool: PoolView {
                kind: PoolKind::Device,
                device: Some(named_gpu("4090")),
                total_bytes: Some(24 * GIB),
                segments: vec![other(497 * MIB), previewed(GIB)],
                over_total_bytes: 0,
            },
            fit_line_bytes: Some(24 * GIB - 257_698_037),
            free_memory_fit: Unknown,
            over_by_bytes: 0,
            beyond_total: false,
        }
    );
    assert_eq!(previewed_on_gpu.free_memory_fit, Unknown);

    // A target whose GPUs don't resolve has one pool of unknown size, drawn empty but for its
    // demand.
    let unresolved = snapshot_capacity(&snapshot, Vec::new());
    assert_eq!(
        preview(demand(&estimate, &unresolved).as_ref(), &unresolved, None).pools[0],
        PoolPreview {
            pool: PoolView {
                kind: PoolKind::Device,
                device: None,
                total_bytes: None,
                segments: vec![previewed(GIB)],
                over_total_bytes: 0,
            },
            fit_line_bytes: None,
            free_memory_fit: Unknown,
            over_by_bytes: 0,
            beyond_total: false,
        }
    );
}

#[test]
fn ready_and_stopping_workloads_split_measured_use_without_changing_what_is_free() {
    const TOTAL: u64 = 32_607 * MIB;
    let description = described("rtx-5090");
    let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
    let snapshot = description
        .render(
            &[MachineWorkload {
                gpu_bytes: [(gpu.clone(), 4 * GIB)].into(),
                host_bytes: 0,
            }],
            SystemTime::now(),
        )
        .expect("rendered snapshot");
    let workload = |workload_id: &str, phase, attributed: Option<u64>| Workload {
        key: WorkloadKey::inference(workload_id),
        expects_use: true,
        claim_while_running: false,
        phase,
        memory_architecture: Dedicated,
        device_ids: vec![gpu.clone()],
        estimate: Estimate {
            accelerator_bytes: Some(3 * GIB),
            host_bytes: None,
        },
        attributed: attributed.map(|bytes| BTreeMap::from([(gpu.clone(), bytes)])),
    };
    // A stopping deployment counts only its attributed use; a ready one without attribution its
    // estimate, capped by what attributed use leaves of the reading, whatever their order.
    let target = snapshot_capacity(&snapshot, vec![gpu.as_str()]).with_workloads(&[
        workload("ready", WorkloadPhase::Ready, None),
        workload("stopping", WorkloadPhase::Other, Some(2 * GIB)),
        workload("unattributed stopping", WorkloadPhase::Other, None),
    ]);

    let gpu_pool = &target.pools[0];
    assert_eq!(gpu_pool.free_bytes(), Some(TOTAL - 4 * GIB - 497 * MIB));
    assert_eq!(
        gpu_pool.occupancy.workloads,
        vec![
            segment(SegmentSource::Estimated, "ready", 2 * GIB + 497 * MIB),
            segment(SegmentSource::Measured, "stopping", 2 * GIB),
        ]
    );
    assert_eq!(gpu_pool.occupancy.other_bytes(), Some(0));
}

#[test]
fn a_workload_claimed_while_running_holds_the_larger_of_its_estimate_and_its_measured_use() {
    const RTX_5090_TOTAL: u64 = 32_607 * MIB;
    const MAC_TOTAL: u64 = 64 * GIB;
    const MAC_IDLE_USED: u64 = 8 * GIB;
    let ready = |gpu: &str, memory_architecture, claim_while_running, attributed: u64| Workload {
        key: WorkloadKey::inference("ready"),
        expects_use: true,
        claim_while_running,
        phase: WorkloadPhase::Ready,
        memory_architecture,
        device_ids: vec![gpu.to_owned()],
        estimate: Estimate {
            accelerator_bytes: Some(10 * GIB),
            host_bytes: Some(GIB),
        },
        attributed: (attributed > 0).then(|| BTreeMap::from([(gpu.to_owned(), attributed)])),
    };
    let pools = |machine: &str, gpu_bytes: u64, workload: &dyn Fn(&str) -> Workload| {
        let description = described(machine);
        let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
        let snapshot = description
            .render(
                &[MachineWorkload {
                    gpu_bytes: [(gpu.clone(), gpu_bytes)].into(),
                    host_bytes: 0,
                }],
                SystemTime::now(),
            )
            .expect("rendered snapshot");
        snapshot_capacity(&snapshot, vec![gpu.as_str()])
            .with_workloads(&[workload(&gpu)])
            .pools
    };

    // On a dedicated GPU it claims the rest of its accelerator estimate; its host estimate stands
    // for its host use.
    let growing = pools("rtx-5090", 4 * GIB, &|gpu| {
        ready(gpu, Dedicated, true, 4 * GIB)
    });
    assert_eq!(
        growing[0].occupancy.workloads,
        vec![
            segment(SegmentSource::Measured, "ready", 4 * GIB),
            segment(SegmentSource::Claimed, "ready", 6 * GIB),
        ]
    );
    assert_eq!(growing[0].occupancy.claimed_bytes(), Some(6 * GIB));
    assert_eq!(
        growing[0].free_bytes(),
        Some(RTX_5090_TOTAL - RESERVED - 10 * GIB)
    );
    assert_eq!(
        growing[1].occupancy.workloads,
        vec![segment(SegmentSource::Estimated, "ready", GIB)]
    );
    assert_eq!(growing[1].occupancy.claimed_bytes(), Some(0));

    // An engine that doesn't grow claims nothing once ready.
    let holding = pools("rtx-5090", 4 * GIB, &|gpu| {
        ready(gpu, Dedicated, false, 4 * GIB)
    });
    assert_eq!(
        holding[0].occupancy.workloads,
        vec![segment(SegmentSource::Measured, "ready", 4 * GIB)]
    );
    assert_eq!(holding[0].occupancy.claimed_bytes(), Some(0));
    assert_eq!(
        holding[0].free_bytes(),
        Some(RTX_5090_TOTAL - RESERVED - 4 * GIB)
    );

    // Measured past its estimate, it claims nothing and all of its use is its own.
    let past = pools("rtx-5090", 12 * GIB, &|gpu| {
        ready(gpu, Dedicated, true, 12 * GIB)
    });
    assert_eq!(
        past[0].occupancy.workloads,
        vec![segment(SegmentSource::Measured, "ready", 12 * GIB)]
    );
    assert_eq!(past[0].occupancy.claimed_bytes(), Some(0));

    // On unified memory it claims the rest of both estimates in the host pool.
    let unified = pools("mac-64g", 4 * GIB, &|gpu| {
        ready(gpu, Unified, true, 4 * GIB)
    });
    assert_eq!(
        unified[0].occupancy.workloads,
        vec![
            segment(SegmentSource::Measured, "ready", 4 * GIB),
            segment(SegmentSource::Claimed, "ready", 7 * GIB),
        ]
    );
    assert_eq!(unified[0].occupancy.claimed_bytes(), Some(7 * GIB));
    assert_eq!(
        unified[0].free_bytes(),
        Some(MAC_TOTAL - MAC_IDLE_USED - 11 * GIB)
    );

    // A second placement must fit alongside the ready workload's remaining claim.
    let second = MAC_TOTAL - MAC_IDLE_USED - 10 * GIB - host_reserve_bytes(MAC_TOTAL);
    for (claim, verdict) in [(false, Fits), (true, Exceeds)] {
        let pools = pools("mac-64g", 4 * GIB, &|gpu| {
            ready(gpu, Unified, claim, 4 * GIB)
        });
        assert_eq!(
            on_free(
                Unified,
                Some(MAC_TOTAL),
                pools[0].free_bytes(),
                Some(second),
                None,
                None
            ),
            verdict
        );
    }

    // With nothing attributed, its estimate stands for its use and it claims nothing.
    let unattributed = pools("mac-64g", 4 * GIB, &|gpu| ready(gpu, Unified, true, 0));
    assert_eq!(
        unattributed[0].occupancy.workloads,
        vec![segment(SegmentSource::Estimated, "ready", 11 * GIB)]
    );
    assert_eq!(unattributed[0].occupancy.claimed_bytes(), Some(0));
}

#[test]
fn an_application_named_in_a_preview_splits_other_use_without_changing_its_verdicts() {
    const TOTAL: u64 = 32_607 * MIB;
    let description = described("rtx-5090");
    let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
    let on_gpu = |bytes| MachineWorkload {
        gpu_bytes: [(gpu.clone(), bytes)].into(),
        host_bytes: 0,
    };
    let snapshot = description
        .render(&[on_gpu(10 * GIB), on_gpu(3 * GIB)], SystemTime::now())
        .expect("rendered snapshot");
    let model = Workload {
        key: WorkloadKey::inference("model"),
        phase: WorkloadPhase::Ready,
        expects_use: true,
        claim_while_running: false,
        memory_architecture: Dedicated,
        device_ids: vec![gpu.clone()],
        estimate: Estimate::default(),
        attributed: Some(BTreeMap::from([(gpu.clone(), 10 * GIB)])),
    };
    let application = Workload {
        key: WorkloadKey::applications("app"),
        phase: WorkloadPhase::Other,
        attributed: Some(BTreeMap::from([(gpu.clone(), 3 * GIB)])),
        ..model.clone()
    };
    let estimate = Estimate {
        accelerator_bytes: Some(20 * GIB),
        host_bytes: None,
    };
    let previewed_with = |workloads: &[Workload]| {
        let target = snapshot_capacity(&snapshot, vec![gpu.as_str()]).with_workloads(workloads);
        preview(demand(&estimate, &target).as_ref(), &target, None)
    };

    let models_only = previewed_with(std::slice::from_ref(&model));
    let named = previewed_with(&[model, application]);

    assert_eq!(
        models_only.pools[0].pool.segments,
        vec![
            segment(SegmentSource::Measured, "model", 10 * GIB),
            other(3 * GIB + 497 * MIB),
            previewed(20 * GIB),
        ]
    );
    assert_eq!(
        named.pools[0].pool.segments,
        vec![
            segment(SegmentSource::Measured, "model", 10 * GIB),
            Segment {
                source: SegmentSource::Measured,
                workload: Some(WorkloadKey::applications("app")),
                bytes: 3 * GIB,
            },
            other(497 * MIB),
            previewed(20 * GIB),
        ]
    );
    // 33 GiB and 497 MiB are drawn either way, past the GPU's total.
    assert_eq!(named.free_memory_fit, Exceeds);
    assert_eq!(named.pools[0].over_by_bytes, 33 * GIB + 497 * MIB - TOTAL);
    let verdicts = |preview: &Preview| {
        preview
            .pools
            .iter()
            .map(|pool| {
                (
                    pool.free_memory_fit,
                    pool.over_by_bytes,
                    pool.beyond_total,
                    pool.pool.over_total_bytes,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(verdicts(&named), verdicts(&models_only));
    assert_eq!(named.free_memory_fit, models_only.free_memory_fit);
}

#[test]
fn a_deployment_starts_from_the_derived_total_capped_at_the_largest_fit() {
    let request = |context_tokens_per_request| StartingContextRequest {
        context_tokens_per_request,
        parallel_requests: 4,
        total_context_tokens: None,
        maximum_context_tokens: 262_144,
        host_cache_active: false,
    };
    let behavior = ContextBehavior::shared_unused();
    let start = |per_request, largest| {
        let starting = starting_context(request(per_request), largest, &behavior);
        (
            starting.context_tokens_per_request,
            starting.lowered,
            starting.total_context,
            starting.overcommit,
        )
    };

    // The derived total fits, or no largest fit is known.
    assert_eq!(
        start(32_768, Some(222_527)),
        (32_768, false, DerivedTotal(131_072), None)
    );
    assert_eq!(
        start(32_768, None),
        (32_768, false, DerivedTotal(131_072), None)
    );
    // Four requests don't fit, one does: the total is capped at the largest fit, overcommitted.
    assert_eq!(
        start(32_768, Some(100_000)),
        (
            32_768,
            false,
            LargestFit(100_000),
            Some(FullPool::ActiveRequestsFail)
        )
    );
    // Even one request doesn't fit: the context per request drops to the largest fit.
    assert_eq!(
        start(32_768, Some(20_000)),
        (
            20_000,
            true,
            LargestFit(20_000),
            Some(FullPool::ActiveRequestsFail)
        )
    );

    // A requested total stays as asked when it fits, and is capped at the largest fit otherwise.
    let with_total = |total_context, largest| {
        let starting = starting_context(
            StartingContextRequest {
                total_context_tokens: Some(total_context),
                ..request(8192)
            },
            largest,
            &behavior,
        );
        (starting.total_context, starting.overcommit)
    };
    assert_eq!(with_total(40_000, Some(222_527)), (Requested(40_000), None));
    assert_eq!(
        with_total(20_000, None),
        (Requested(20_000), Some(FullPool::ActiveRequestsFail))
    );
    assert_eq!(
        with_total(300_000, Some(222_527)),
        (LargestFit(222_527), None)
    );
}

#[test]
fn a_per_request_share_behavior_lowers_the_context_per_request_instead_of_the_total() {
    let start = |largest| {
        starting_context(
            StartingContextRequest {
                context_tokens_per_request: 32_768,
                parallel_requests: 4,
                total_context_tokens: None,
                maximum_context_tokens: 262_144,
                host_cache_active: false,
            },
            largest,
            &ContextBehavior::request_shares(),
        )
    };

    assert_eq!(
        start(Some(100_000)),
        StartingContext {
            context_tokens_per_request: 25_000,
            lowered: true,
            total_context: DerivedTotal(100_000),
            overcommit: None,
        }
    );
    assert_eq!(
        start(Some(200_000)),
        StartingContext {
            context_tokens_per_request: 32_768,
            lowered: false,
            total_context: DerivedTotal(131_072),
            overcommit: None,
        }
    );
}

#[test]
fn the_largest_total_context_stays_within_the_highest_total_and_needs_a_growing_demand() {
    let target = capacity(Dedicated, Some(POOL), Some(POOL));
    let demand_of = |bytes| {
        demand(
            &Estimate {
                accelerator_bytes: Some(bytes),
                host_bytes: None,
            },
            &target,
        )
        .expect("demand")
    };
    let largest = |first, next| {
        largest_total_context(
            &target,
            None,
            Policy::TOTAL,
            Some(4096),
            (1024, &first),
            (1025, &next),
        )
    };

    assert_eq!(
        largest(demand_of(0), demand_of(0)),
        Some(Bounded(4096)),
        "zero slope"
    );
    assert_eq!(largest(demand_of(0), demand_of(10)), Some(Bounded(3424)));
    assert_eq!(
        largest(demand_of(POOL), demand_of(POOL + 1)),
        Some(Bounded(1024))
    );
    assert_eq!(largest(demand_of(POOL + 1), demand_of(POOL + 2)), None);
    assert_eq!(
        largest(demand_of(10), demand_of(9)),
        None,
        "a shrinking demand"
    );
    assert_eq!(
        largest_total_context(
            &TargetCapacity::default(),
            None,
            Policy::TOTAL,
            Some(4096),
            (1024, &demand_of(0)),
            (1025, &demand_of(0))
        ),
        None,
        "no pools"
    );
    assert_eq!(
        largest_total_context(
            &target,
            None,
            Policy::TOTAL,
            Some(4096),
            (1024, &demand_of(0)),
            (1152, &demand_of(1280))
        ),
        Some(Bounded(3424)),
        "a slope sampled across 128 tokens"
    );
}

#[test]
fn without_a_highest_total_memory_bounds_the_largest_total_context_or_nothing_does() {
    let target = capacity(Dedicated, Some(POOL), Some(POOL));
    let demand_of = |bytes| {
        demand(
            &Estimate {
                accelerator_bytes: Some(bytes),
                host_bytes: None,
            },
            &target,
        )
        .expect("demand")
    };
    let largest = |lowest, first, next| {
        largest_total_context(
            &target,
            None,
            Policy::TOTAL,
            None,
            (lowest, &first),
            (lowest + 1, &next),
        )
    };

    assert_eq!(largest(1, demand_of(0), demand_of(10)), Some(Bounded(2401)));
    assert_eq!(
        largest(1, demand_of(0), demand_of(0)),
        Some(Unbounded),
        "zero slope"
    );
    assert_eq!(
        largest(u64::MAX - 1, demand_of(0), demand_of(1)),
        Some(Bounded(u64::MAX)),
        "saturates at the largest integer"
    );
}

#[test]
fn no_total_context_fits_a_target_below_a_catalog_minimum() {
    let largest = |memory_architecture, minimums: HardwareRequirements| {
        let pool = match memory_architecture {
            Dedicated => POOL,
            Unified => UNIFIED_POOL,
        };
        let target = capacity(memory_architecture, Some(pool), Some(pool));
        let demand_of = |bytes| {
            demand(
                &Estimate {
                    accelerator_bytes: Some(bytes),
                    host_bytes: None,
                },
                &target,
            )
            .expect("demand")
        };
        [Policy::FREE_NOW, Policy::TOTAL].map(|policy| {
            largest_total_context(
                &target,
                Some(&minimums),
                policy,
                Some(4096),
                (1024, &demand_of(0)),
                (1025, &demand_of(1)),
            )
        })
    };

    // The estimates alone would fit every total; the minimums decide.
    assert_eq!(
        largest(Dedicated, minimums(POOL, HOST)),
        [Some(Bounded(4096)), Some(Bounded(4096))]
    );
    assert_eq!(largest(Dedicated, minimums(POOL + 1, 0)), [None, None]);
    assert_eq!(largest(Dedicated, minimums(0, HOST + 1)), [None, None]);
    assert_eq!(
        largest(Unified, minimums(UNIFIED_POOL, UNIFIED_POOL)),
        [Some(Bounded(4096)), Some(Bounded(4096))]
    );
    assert_eq!(
        largest(Unified, minimums(UNIFIED_POOL + 1, 0)),
        [None, None]
    );
    assert_eq!(
        largest(Unified, minimums(0, UNIFIED_POOL + 1)),
        [None, None]
    );
}

#[test]
fn a_memory_parameter_growing_linearly_fills_exactly_the_room_left() {
    let target = capacity(Dedicated, Some(GIB), Some(GIB));
    let usable = usable_free_bytes(GIB, GIB);
    let base = 100 * MIB + 5;
    let mut probes = 0;
    let largest = largest_fitting_value(
        &target,
        None,
        Policy::FREE_NOW,
        memory_range(0, None, None),
        |value| {
            probes += 1;
            accelerator(base + value * MIB)
        },
    );

    assert_eq!(largest, Some((usable - base) / MIB));
    assert!(probes <= 32, "{probes} probes");
}

#[test]
fn a_memory_parameter_stops_at_its_plateau_but_never_below_its_sized_value() {
    let target = capacity(Dedicated, Some(GIB), Some(GIB));
    let plateau = 300;
    let probe = |value: u64| accelerator(100 * MIB + value.min(plateau) * MIB);
    let largest = |sized| {
        largest_fitting_value(
            &target,
            None,
            Policy::FREE_NOW,
            memory_range(1, None, sized),
            probe,
        )
    };

    assert_eq!(largest(None), Some(plateau), "a plateau that fits");
    assert_eq!(largest(Some(200)), Some(plateau), "sized below the plateau");
    assert_eq!(
        largest(Some(4096)),
        Some(4096),
        "sized above the plateau, where demand stays the same"
    );
}

#[test]
fn a_unified_step_down_at_the_plateau_makes_the_plateau_fit() {
    // Like expert memory on unified memory: below the expert bytes, the experts held on the
    // accelerator are pinned in host memory too; at the expert bytes, only once.
    const EXPERTS: u64 = 4096;
    let target = capacity(Unified, Some(UNIFIED_POOL), Some(UNIFIED_POOL));
    let usable = UNIFIED_POOL - host_reserve_bytes(UNIFIED_POOL);
    let base = usable - EXPERTS * MIB - 500 * MIB;
    let probe = |value: u64| {
        Some(Estimate {
            accelerator_bytes: Some(base + value.min(EXPERTS) * MIB),
            host_bytes: Some(if value < EXPERTS { EXPERTS * MIB } else { 0 }),
        })
    };
    assert!(
        base + 2 * EXPERTS * MIB > usable,
        "doesn't fit below the step"
    );

    assert_eq!(
        largest_fitting_value(
            &target,
            None,
            Policy::FREE_NOW,
            memory_range(1, None, None),
            probe,
        ),
        Some(EXPERTS)
    );
}

#[test]
fn a_plateau_within_the_last_step_before_a_limit_still_stops_the_fit() {
    let target = capacity(Dedicated, Some(16 * GIB), Some(16 * GIB));
    let plateau = 5120;
    let probe = |value: u64| accelerator(value.min(plateau) * MIB);

    assert_eq!(
        largest_fitting_value(
            &target,
            None,
            Policy::FREE_NOW,
            memory_range(0, Some(8192), None),
            probe,
        ),
        Some(plateau),
        "before the declared maximum"
    );
    assert_eq!(
        largest_fitting_value(
            &target,
            None,
            Policy::FREE_NOW,
            memory_range(0, None, None),
            |value| (value <= 8191).then(|| probe(value)).flatten(),
        ),
        Some(plateau),
        "before an estimate that can't be evaluated"
    );
}

#[test]
fn a_memory_parameter_whose_estimate_overflows_stops_below_the_overflow() {
    let target = capacity(Dedicated, Some(GIB), Some(GIB));
    let largest = largest_fitting_value(
        &target,
        None,
        Policy::FREE_NOW,
        memory_range(0, None, None),
        |value| (value <= 77).then(|| accelerator(value * MIB)).flatten(),
    );

    assert_eq!(largest, Some(77));
}

#[test]
fn a_memory_parameter_stays_within_its_range() {
    let target = capacity(Dedicated, Some(GIB), Some(GIB));
    let largest = |minimum, maximum, base| {
        largest_fitting_value(
            &target,
            None,
            Policy::FREE_NOW,
            memory_range(minimum, maximum, None),
            |value| accelerator(base + value * MIB),
        )
    };

    assert_eq!(largest(0, Some(100), 0), Some(100), "the declared maximum");
    assert_eq!(largest(10, None, GIB), None, "none when nothing fits");
    assert_eq!(
        largest_fitting_value(
            &target,
            Some(&minimums(GIB + 1, 0)),
            Policy::FREE_NOW,
            memory_range(10, None, None),
            |value| accelerator(value * MIB),
        ),
        None,
        "none below a catalog minimum"
    );
}

#[test]
fn a_memory_parameter_has_no_fit_without_a_change_or_known_room() {
    let largest = |target: &TargetCapacity, probe: fn(u64) -> Option<Estimate>| {
        largest_fitting_value(
            target,
            None,
            Policy::FREE_NOW,
            memory_range(0, None, None),
            probe,
        )
    };
    let known = capacity(Dedicated, Some(GIB), Some(GIB));

    assert_eq!(largest(&known, |_| accelerator(MIB)), None, "never changes");
    assert_eq!(largest(&known, |_| None), None, "never evaluates");
    assert_eq!(
        largest_fitting_value(
            &known,
            None,
            Policy::FREE_NOW,
            memory_range(4, Some(4), None),
            |_| accelerator(MIB),
        ),
        None,
        "a single value"
    );
    assert_eq!(
        largest(&capacity(Dedicated, Some(GIB), None), |value| {
            accelerator(value * MIB)
        }),
        None,
        "unknown free memory"
    );
    assert_eq!(
        largest(&TargetCapacity::default(), |value| accelerator(value * MIB)),
        None,
        "no pools"
    );
}

#[test]
fn dedicated_memory_compares_the_accelerator_estimate_with_the_per_device_total() {
    assert_eq!(
        on_total(Dedicated, Some(POOL), Some(POOL), None, None),
        Fits
    );
    assert_eq!(
        on_total(Dedicated, Some(POOL), Some(POOL + 1), Some(0), None),
        Exceeds
    );

    // The host estimate lives outside the device: it counts on the host pool only.
    assert_eq!(
        on_total(Dedicated, Some(POOL), Some(POOL), Some(HOST), None),
        Fits
    );
    assert_eq!(
        on_total(Dedicated, Some(POOL), Some(POOL), Some(HOST + 1), None),
        Exceeds
    );
    assert_eq!(
        demand_bytes(Dedicated, Some(10), Some(POOL)),
        Some(vec![10, POOL])
    );
}

#[test]
fn unified_memory_compares_both_estimates_together_with_the_shared_pool() {
    assert_eq!(
        on_total(Unified, Some(POOL), Some(POOL - 10), Some(10), None),
        Fits
    );
    assert_eq!(
        on_total(Unified, Some(POOL), Some(POOL - 10), Some(11), None),
        Exceeds
    );
    assert_eq!(
        demand_bytes(Unified, Some(u64::MAX), Some(1)),
        Some(vec![u64::MAX]),
        "the sum saturates"
    );
}

#[test]
fn a_missing_host_estimate_adds_no_host_footprint() {
    assert_eq!(on_total(Unified, Some(POOL), Some(POOL), None, None), Fits);
    assert_eq!(
        on_total(Unified, Some(POOL), Some(POOL + 1), None, None),
        Exceeds
    );
    assert_eq!(demand_bytes(Unified, Some(10), None), Some(vec![10]));
}

#[test]
fn a_missing_accelerator_estimate_or_total_reads_unknown() {
    assert_eq!(
        on_total(Dedicated, Some(POOL), None, Some(0), None),
        Unknown
    );
    assert_eq!(
        on_total(Unified, Some(POOL), None, Some(POOL + 1), None),
        Unknown
    );
    assert_eq!(demand_bytes(Unified, None, Some(10)), None);
    assert_eq!(on_total(Dedicated, None, Some(0), Some(0), None), Unknown);
    assert_eq!(
        on_total(Unified, None, Some(0), Some(0), Some(&minimums(POOL, POOL))),
        Unknown,
        "a minimum needs a total to compare"
    );
}

#[test]
fn extra_minimums_raise_each_declared_minimum_they_exceed() {
    let declared = minimums(16 * GIB, 64 * GIB);
    assert_eq!(combined_minimums(None, None), None);
    assert_eq!(combined_minimums(Some(&declared), None), Some(declared));
    assert_eq!(combined_minimums(None, Some(&declared)), Some(declared));
    // Each field keeps the larger value; a zero sets none.
    assert_eq!(
        combined_minimums(Some(&declared), Some(&minimums(24 * GIB, 0))),
        Some(minimums(24 * GIB, 64 * GIB))
    );
    assert_eq!(
        combined_minimums(Some(&declared), Some(&minimums(8 * GIB, 96 * GIB))),
        Some(minimums(16 * GIB, 96 * GIB))
    );
}

#[test]
fn a_minimum_above_the_compared_total_exceeds_it() {
    // The per-device minimum compares with the per-device total on dedicated memory, even
    // without an estimate, and the system minimum with the host total.
    assert_eq!(
        on_total(
            Dedicated,
            Some(POOL),
            Some(1),
            Some(1),
            Some(&minimums(POOL + 1, 0))
        ),
        Exceeds
    );
    assert_eq!(
        on_total(
            Dedicated,
            Some(POOL),
            None,
            None,
            Some(&minimums(POOL + 1, 0))
        ),
        Exceeds
    );
    assert_eq!(
        on_total(
            Dedicated,
            Some(POOL),
            Some(1),
            Some(1),
            Some(&minimums(POOL, HOST))
        ),
        Fits
    );
    assert_eq!(
        on_total(
            Dedicated,
            Some(POOL),
            Some(1),
            Some(1),
            Some(&minimums(POOL, HOST + 1))
        ),
        Exceeds
    );

    // Both minimums compare with the shared pool on unified memory.
    assert_eq!(
        on_total(
            Unified,
            Some(POOL),
            Some(1),
            Some(1),
            Some(&minimums(POOL + 1, 0))
        ),
        Exceeds
    );
    assert_eq!(
        on_total(
            Unified,
            Some(POOL),
            Some(1),
            Some(1),
            Some(&minimums(0, POOL + 1))
        ),
        Exceeds
    );
    assert_eq!(
        on_total(
            Unified,
            Some(POOL),
            Some(1),
            Some(1),
            Some(&minimums(POOL, POOL))
        ),
        Fits
    );
}

#[test]
fn free_memory_fit_compares_with_free_memory_less_a_headroom_of_the_total() {
    let total = 32_607 * MIB;
    let free = 20_000 * MIB;
    // 1% of the total, 326.07 MiB, comes off the free memory.
    assert_eq!(usable_free_bytes(total, free), free - total / 100);
    assert_eq!(usable_free_bytes(total, total / 200), 0, "never below zero");

    for (estimate, expected_on_free, expected_on_total) in [
        (19_600 * MIB, Fits, Fits),
        (19_700 * MIB, Exceeds, Fits),
        (free - total / 100, Fits, Fits),
        (free - total / 100 + 1, Exceeds, Fits),
    ] {
        assert_eq!(
            (
                on_free(
                    Dedicated,
                    Some(total),
                    Some(free),
                    Some(estimate),
                    None,
                    None
                ),
                on_total(Dedicated, Some(total), Some(estimate), None, None),
            ),
            (expected_on_free, expected_on_total),
            "{estimate} bytes"
        );
    }
}

#[test]
fn a_host_pool_leaves_a_fixed_reserve_where_a_device_pool_leaves_a_share_of_its_total() {
    const DEVICE_TOTAL: u64 = 32_607 * MIB;
    const HOST_TOTAL: u64 = 64 * GIB;
    let node = NodeHardware {
        devices: vec![DeviceMemory {
            device: PoolDevice {
                id: "GPU-a".to_owned(),
                ..PoolDevice::default()
            },
            total_bytes: Some(DEVICE_TOTAL),
            used_bytes: Some(0),
            working_set_limit_bytes: None,
        }],
        host: Some(HostMemory {
            total_bytes: HOST_TOTAL,
            available_bytes: Some(HOST_TOTAL),
        }),
    };
    let target = TargetCapacity::for_target(Dedicated, &node, Some(&["GPU-a".to_owned()]));
    let estimate = Estimate {
        accelerator_bytes: Some(GIB),
        host_bytes: Some(GIB),
    };
    let demand = demand(&estimate, &target);

    let lines = preview(demand.as_ref(), &target, None)
        .pools
        .iter()
        .map(|pool| (pool.pool.kind, pool.fit_line_bytes))
        .collect::<Vec<_>>();

    // 1% of the device total, rounded down, against 8 GiB of the host total.
    assert_eq!(
        lines,
        [
            (PoolKind::Device, Some(33_849_008_456)),
            (PoolKind::Host, Some(60_129_542_144)),
        ]
    );
}

#[test]
fn a_host_reserve_is_capped_at_an_eighth_of_the_pool() {
    let line = |total: u64| {
        let target = capacity(Unified, Some(total), Some(total));
        let demand = demand(
            &Estimate {
                accelerator_bytes: Some(GIB),
                host_bytes: None,
            },
            &target,
        );
        preview(demand.as_ref(), &target, None).pools[0].fit_line_bytes
    };

    assert_eq!(line(16 * GIB), Some(14 * GIB), "16 GiB keeps 2 GiB");
    assert_eq!(line(32 * GIB), Some(28 * GIB), "32 GiB keeps 4 GiB");
    assert_eq!(line(128 * GIB), Some(118 * GIB), "128 GiB keeps 10 GiB");
}

#[test]
fn unified_memory_exceeds_a_demand_that_fits_within_a_share_but_not_the_host_reserve() {
    const GB10_TOTAL: u64 = 130_596_048_896;
    let line = GB10_TOTAL - 10 * GIB;
    assert_eq!(line, 119_858_630_656);
    // The 1% share this reserve replaced would have admitted up to 129_290_088_408 bytes.
    for (estimate, expected) in [
        (line, Fits),
        (line + 1, Exceeds),
        (129_290_088_408, Exceeds),
    ] {
        assert_eq!(
            on_free(
                Unified,
                Some(GB10_TOTAL),
                Some(GB10_TOTAL),
                Some(estimate),
                None,
                None
            ),
            expected,
            "{estimate} bytes"
        );
    }
}

#[test]
fn free_memory_fit_counts_the_host_estimate_on_unified_memory_only() {
    let free = UNIFIED_POOL / 2 + host_reserve_bytes(UNIFIED_POOL);
    let accelerator = UNIFIED_POOL / 2 - 10;
    assert_eq!(
        on_free(
            Unified,
            Some(UNIFIED_POOL),
            Some(free),
            Some(accelerator),
            Some(10),
            None
        ),
        Fits
    );
    assert_eq!(
        on_free(
            Unified,
            Some(UNIFIED_POOL),
            Some(free),
            Some(accelerator),
            Some(11),
            None
        ),
        Exceeds
    );
    assert_eq!(
        on_free(
            Dedicated,
            Some(POOL),
            Some(POOL / 2 + POOL / 100),
            Some(POOL / 2),
            Some(POOL),
            None
        ),
        Fits
    );
}

#[test]
fn free_memory_fit_is_unknown_without_free_memory_a_total_or_an_estimate() {
    assert_eq!(
        on_free(Dedicated, Some(POOL), None, Some(1), None, None),
        Unknown
    );
    assert_eq!(
        on_free(Dedicated, None, Some(POOL), Some(1), None, None),
        Unknown
    );
    assert_eq!(
        on_free(Dedicated, Some(POOL), Some(POOL), None, None, None),
        Unknown
    );
}

#[test]
fn free_memory_fit_compares_minimums_with_the_total() {
    // A minimum above the total exceeds even with free memory unknown.
    for free in [Some(POOL), None] {
        assert_eq!(
            on_free(
                Dedicated,
                Some(POOL),
                free,
                Some(1),
                None,
                Some(&minimums(POOL + 1, 0))
            ),
            Exceeds,
            "{free:?}"
        );
        assert_eq!(
            on_free(
                Unified,
                Some(UNIFIED_POOL),
                free.map(|_| UNIFIED_POOL),
                Some(1),
                None,
                Some(&minimums(0, UNIFIED_POOL + 1))
            ),
            Exceeds,
            "{free:?}"
        );
    }

    // A minimum within the total but above free memory doesn't exceed by itself.
    assert_eq!(
        on_free(
            Dedicated,
            Some(POOL),
            Some(POOL / 2),
            Some(1),
            None,
            Some(&minimums(POOL, 0))
        ),
        Fits
    );
    assert_eq!(
        on_free(
            Unified,
            Some(UNIFIED_POOL),
            Some(UNIFIED_POOL * 3 / 4),
            Some(1),
            Some(1),
            Some(&minimums(UNIFIED_POOL, UNIFIED_POOL))
        ),
        Fits
    );
}

#[test]
fn node_snapshot_memory_pool_total_follows_the_memory_architecture() {
    use AcceleratorMemoryArchitecture::{Dedicated, Unified};

    const DEVICE_TOTAL: u64 = 34_190_917_632;
    const SMALLER_TOTAL: u64 = 25_769_803_776;
    const HOST_TOTAL: u64 = 130_596_225_024;
    let total = |devices: &[(AcceleratorMemoryArchitecture, Option<u64>)],
                 host_total,
                 selectors: Vec<&str>| {
        snapshot_capacity(&memory_snapshot(devices, host_total), selectors)
            .accelerator_total_bytes()
    };
    let mixed = [
        (Dedicated, Some(DEVICE_TOTAL)),
        (Dedicated, Some(SMALLER_TOTAL)),
    ];

    assert_eq!(
        total(
            &[(Dedicated, Some(DEVICE_TOTAL))],
            Some(HOST_TOTAL),
            vec!["nvidia.com/gpu=0"]
        ),
        Some(DEVICE_TOTAL)
    );
    assert_eq!(
        total(&mixed, Some(HOST_TOTAL), vec!["nvidia.com/gpu=0"]),
        Some(DEVICE_TOTAL)
    );
    assert_eq!(
        total(&mixed, Some(HOST_TOTAL), vec!["nvidia.com/gpu=1"]),
        Some(SMALLER_TOTAL)
    );
    assert_eq!(
        total(
            &mixed,
            Some(HOST_TOTAL),
            vec!["nvidia.com/gpu=0", "nvidia.com/gpu=1"]
        ),
        Some(SMALLER_TOTAL),
        "the smaller device of the two"
    );
    assert_eq!(
        total(
            &[(Dedicated, None)],
            Some(HOST_TOTAL),
            vec!["nvidia.com/gpu=0"]
        ),
        None
    );
    assert_eq!(
        total(&[(Unified, None)], Some(HOST_TOTAL), Vec::new()),
        Some(HOST_TOTAL)
    );
    assert_eq!(total(&[(Unified, None)], None, Vec::new()), None);
}

#[test]
fn node_snapshot_free_memory_follows_the_memory_architecture() {
    use AcceleratorMemoryArchitecture::{Dedicated, Unified};

    let free = |snapshot: &HardwareSnapshot, selectors: Vec<&str>| {
        snapshot_capacity(snapshot, selectors)
            .accelerator_pools()
            .map(Pool::free_bytes)
            .collect::<Vec<_>>()
    };
    let with_used = |used: &[Option<u64>]| {
        let devices = vec![(Dedicated, Some(32 * GIB)); used.len()];
        let mut snapshot = memory_snapshot(&devices, Some(64 * GIB));
        let Some(accelerator_observation::Result::Facts(set)) =
            snapshot.accelerators[0].result.as_mut()
        else {
            unreachable!("NVIDIA snapshot has facts");
        };
        for (fact, used) in set.facts.iter_mut().zip(used) {
            fact.used_memory_bytes = *used;
        }
        snapshot
    };

    // Each target reads its own device, whatever the other one uses.
    let two = with_used(&[Some(GIB), Some(5 * GIB)]);
    assert_eq!(free(&two, vec!["nvidia.com/gpu=0"]), vec![Some(31 * GIB)]);
    assert_eq!(free(&two, vec!["nvidia.com/gpu=1"]), vec![Some(27 * GIB)]);
    let one_unknown = with_used(&[Some(GIB), None]);
    assert_eq!(
        free(&one_unknown, vec!["nvidia.com/gpu=0"]),
        vec![Some(31 * GIB)]
    );
    assert_eq!(free(&one_unknown, vec!["nvidia.com/gpu=1"]), vec![None]);

    let mut unified = memory_snapshot(&[(Unified, None)], Some(64 * GIB));
    unified.host = Some(HostObservation {
        result: Some(host_observation::Result::Facts(HostFacts {
            total_memory_bytes: 64 * GIB,
            available_memory_bytes: 40 * GIB,
            ..Default::default()
        })),
    });
    assert_eq!(free(&unified, Vec::new()), vec![Some(40 * GIB)]);

    let no_host = memory_snapshot(&[(Unified, None)], None);
    assert_eq!(free(&no_host, Vec::new()), vec![None]);
}

#[test]
fn a_stale_observation_keeps_its_totals_without_measured_use() {
    let description = described("rtx-5090");
    let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
    let rendered = description
        .render(&[], SystemTime::now())
        .expect("rendered snapshot");
    let stale = NodeAcceleratorObservation::from_hardware_snapshot("node-a", &rendered, true);
    let inventory = TargetCapabilityReconciler::reconcile_now(
        [("target-a", "node-a", [gpu.clone()])],
        [],
        [stale],
    );
    let capabilities = inventory.for_target("target-a").expect("target");
    assert!(matches!(
        capabilities.memory,
        CapabilityObservation::Stale(_)
    ));

    let unmeasured = |kind, device, total| Pool {
        kind,
        device,
        total_bytes: Some(total),
        working_set_limit_bytes: None,
        occupancy: Occupancy::default(),
    };
    assert_eq!(
        TargetCapacity::for_target(
            Dedicated,
            &NodeHardware::observed(&capabilities.memory),
            capabilities.accelerator_device_ids.as_deref(),
        )
        .pools,
        vec![
            unmeasured(PoolKind::Device, Some(named_gpu("5090")), 32_607 * MIB),
            unmeasured(PoolKind::Host, None, 64 * GIB),
        ]
    );
}

#[test]
fn releasing_a_ready_workload_frees_its_attributed_and_estimated_use_and_leaves_the_rest() {
    let gpu = "GPU-a".to_owned();
    let ready = |workload_id: &str, attributed: Option<u64>| Workload {
        key: WorkloadKey::inference(workload_id),
        phase: WorkloadPhase::Ready,
        expects_use: true,
        claim_while_running: false,
        memory_architecture: Dedicated,
        device_ids: vec![gpu.clone()],
        estimate: Estimate {
            accelerator_bytes: Some(8 * GIB),
            host_bytes: Some(GIB),
        },
        attributed: attributed.map(|bytes| BTreeMap::from([(gpu.clone(), bytes)])),
    };
    let mut target = capacity(Dedicated, Some(24 * GIB), Some(13 * GIB));
    target.pools[1].occupancy.measured_bytes = Some(3 * GIB);
    let target = target.with_workloads(&[
        ready("measured", Some(7 * GIB)),
        ready("estimated", None),
        ready("kept", Some(GIB)),
    ]);
    let demand = demand(
        &Estimate {
            accelerator_bytes: Some(14 * GIB),
            host_bytes: None,
        },
        &target,
    );
    assert_eq!(
        fit(demand.as_ref(), &target, None, Policy::FREE_NOW),
        Exceeds
    );

    let released = target.released(&[WorkloadKey::inference("measured")]);

    // Its 7 GiB leave the GPU's measured use and its host estimate the host's; the others keep
    // their segments.
    assert_eq!(released.pools[0].occupancy.measured_bytes, Some(4 * GIB));
    assert_eq!(released.pools[0].free_bytes(), Some(20 * GIB));
    assert_eq!(
        released.pools[0].occupancy.workloads,
        vec![
            segment(SegmentSource::Estimated, "estimated", 3 * GIB),
            segment(SegmentSource::Measured, "kept", GIB),
        ]
    );
    assert_eq!(released.pools[1].occupancy.measured_bytes, Some(2 * GIB));
    assert_eq!(
        released.pools[1].occupancy.workloads,
        vec![
            segment(SegmentSource::Estimated, "estimated", GIB),
            segment(SegmentSource::Estimated, "kept", GIB),
        ]
    );
    assert_eq!(
        fit(demand.as_ref(), &released, None, Policy::FREE_NOW),
        Fits
    );

    // A ready workload with nothing attributed frees the estimate standing for its use.
    let both = released.released(&[WorkloadKey::inference("estimated")]);
    assert_eq!(both.pools[0].occupancy.measured_bytes, Some(GIB));
    assert_eq!(both.pools[1].occupancy.measured_bytes, Some(GIB));
}

#[test]
fn releasing_a_claiming_workload_frees_its_claim_known_or_unknown() {
    let gpu = "GPU-a".to_owned();
    let claiming = |workload_id: &str, phase, claim_while_running, accelerator_bytes| Workload {
        key: WorkloadKey::inference(workload_id),
        phase,
        expects_use: true,
        claim_while_running,
        memory_architecture: Dedicated,
        device_ids: vec![gpu.clone()],
        estimate: Estimate {
            accelerator_bytes,
            host_bytes: Some(GIB),
        },
        attributed: Some(BTreeMap::from([(gpu.clone(), 2 * GIB)])),
    };
    let target = capacity(Dedicated, Some(24 * GIB), Some(18 * GIB)).with_workloads(&[
        claiming("starting", WorkloadPhase::Starting, false, Some(6 * GIB)),
        claiming("growing", WorkloadPhase::Ready, true, Some(5 * GIB)),
        claiming("unsized", WorkloadPhase::Starting, false, None),
    ]);
    assert_eq!(
        target.pools[0].occupancy.known_claimed_bytes,
        4 * GIB + 3 * GIB
    );
    assert_eq!(
        target.pools[0].occupancy.unknown_claims,
        vec![WorkloadKey::inference("unsized")]
    );
    assert_eq!(target.pools[0].free_bytes(), None);

    // The starting workload's claim and attributed use leave; the unknown claim still hides
    // what is free.
    let starting = target
        .clone()
        .released(&[WorkloadKey::inference("starting")]);
    assert_eq!(starting.pools[0].occupancy.measured_bytes, Some(4 * GIB));
    assert_eq!(starting.pools[0].occupancy.known_claimed_bytes, 3 * GIB);
    assert_eq!(starting.pools[0].free_bytes(), None);
    // Its host estimate, held whole while it starts, leaves the host's claims.
    assert_eq!(target.pools[1].occupancy.known_claimed_bytes, 2 * GIB);
    assert_eq!(starting.pools[1].occupancy.known_claimed_bytes, GIB);

    // Releasing the unknown claim too makes the pool known again, with only the growing
    // workload's measured use and claim left.
    let all_but_growing = target.released(&[
        WorkloadKey::inference("starting"),
        WorkloadKey::inference("unsized"),
    ]);
    assert_eq!(all_but_growing.pools[0].occupancy.unknown_claims, vec![]);
    assert_eq!(
        all_but_growing.pools[0].occupancy.workloads,
        vec![
            segment(SegmentSource::Measured, "growing", 2 * GIB),
            segment(SegmentSource::Claimed, "growing", 3 * GIB),
        ]
    );
    assert_eq!(all_but_growing.pools[0].free_bytes(), Some(19 * GIB));
    let growing = all_but_growing.released(&[WorkloadKey::inference("growing")]);
    assert_eq!(growing.pools[0].free_bytes(), Some(24 * GIB));
}

#[test]
fn releasing_a_unified_workload_frees_the_shared_host_pool() {
    let unified = |workload_id: &str, attributed: u64| Workload {
        key: WorkloadKey::inference(workload_id),
        phase: WorkloadPhase::Ready,
        expects_use: true,
        claim_while_running: false,
        memory_architecture: Unified,
        device_ids: vec!["GPU-a".to_owned()],
        estimate: Estimate {
            accelerator_bytes: Some(6 * GIB),
            host_bytes: Some(GIB),
        },
        attributed: Some(BTreeMap::from([("GPU-a".to_owned(), attributed)])),
    };
    let target = capacity(Unified, Some(64 * GIB), Some(40 * GIB))
        .with_workloads(&[unified("first", 7 * GIB), unified("second", 5 * GIB)]);
    let demand = demand(
        &Estimate {
            accelerator_bytes: Some(36 * GIB),
            host_bytes: Some(GIB),
        },
        &target,
    );
    assert_eq!(
        fit(demand.as_ref(), &target, None, Policy::FREE_NOW),
        Exceeds
    );

    let released = target.released(&[WorkloadKey::inference("first")]);

    assert_eq!(released.pools.len(), 1);
    assert_eq!(released.pools[0].free_bytes(), Some(47 * GIB));
    assert_eq!(
        released.pools[0].occupancy.workloads,
        vec![segment(SegmentSource::Measured, "second", 5 * GIB)]
    );
    assert_eq!(
        fit(demand.as_ref(), &released, None, Policy::FREE_NOW),
        Fits
    );
}

#[test]
fn releasing_on_a_pool_without_measured_use_stays_unknown() {
    let ready = Workload {
        key: WorkloadKey::inference("ready"),
        phase: WorkloadPhase::Ready,
        expects_use: true,
        claim_while_running: false,
        memory_architecture: Dedicated,
        device_ids: vec!["GPU-a".to_owned()],
        estimate: Estimate {
            accelerator_bytes: Some(8 * GIB),
            host_bytes: None,
        },
        attributed: Some(BTreeMap::from([("GPU-a".to_owned(), 8 * GIB)])),
    };
    let target = capacity(Dedicated, Some(24 * GIB), None)
        .with_workloads(&[ready])
        .released(&[WorkloadKey::inference("ready")]);

    assert_eq!(target.pools[0].occupancy.measured_bytes, None);
    let demand = demand(&accelerator(GIB).expect("estimate"), &target);
    assert_eq!(
        fit(demand.as_ref(), &target, None, Policy::FREE_NOW),
        Unknown
    );
}

/// The GPU of a named machine whose id ends in `suffix`, as its pool names it.
fn named_gpu(suffix: &str) -> PoolDevice {
    let (model, vendor_index) = match suffix {
        "5090" => ("NVIDIA GeForce RTX 5090", 0),
        "6000" => ("NVIDIA RTX PRO 6000 Blackwell Workstation Edition", 0),
        "4090" => ("NVIDIA GeForce RTX 4090", 0),
        "4080" => ("NVIDIA GeForce RTX 4080", 1),
        other => panic!("no named GPU {other}"),
    };
    PoolDevice {
        id: format!("GPU-00000000-0000-0000-0000-00000000{suffix}"),
        model: model.to_owned(),
        vendor_index: Some(vendor_index),
    }
}

/// `bytes` of a workload's segment.
fn segment(source: SegmentSource, workload_id: &str, bytes: u64) -> Segment {
    Segment {
        source,
        workload: Some(WorkloadKey::inference(workload_id)),
        bytes,
    }
}

/// `bytes` of other use.
fn other(bytes: u64) -> Segment {
    Segment {
        source: SegmentSource::Other,
        workload: None,
        bytes,
    }
}

/// `bytes` of the previewed demand.
fn previewed(bytes: u64) -> Segment {
    Segment {
        source: SegmentSource::Previewed,
        workload: None,
        bytes,
    }
}

/// Pools of the target on GPU `gpu` of a named machine with `occupancy` running on its first GPU:
/// nothing, one 10 GiB model, or that model beside a desktop using 2 GiB of GPU and 8 GiB of host
/// memory.
fn machine_capacity(machine: &str, gpu: usize, occupancy: &str) -> TargetCapacity {
    let description = described(machine);
    let target_gpu = description.gpu_ids().nth(gpu).expect("the GPU").to_owned();
    let gpu = description.gpu_ids().next().expect("a GPU").to_owned();
    let model = MachineWorkload {
        gpu_bytes: [(gpu.clone(), 10 * GIB)].into(),
        host_bytes: 0,
    };
    let desktop = MachineWorkload {
        gpu_bytes: [(gpu, 2 * GIB)].into(),
        host_bytes: 8 * GIB,
    };
    let workloads = match occupancy {
        "idle" => vec![],
        "one running model" => vec![model],
        "busy desktop" => vec![model, desktop],
        other => panic!("unknown occupancy {other}"),
    };
    let snapshot = description
        .render(&workloads, SystemTime::now())
        .expect("rendered snapshot");
    snapshot_capacity(&snapshot, vec![target_gpu.as_str()])
}

/// Pools of one target holding the devices `selectors` name on a node that reported `snapshot`,
/// through the site's reconciliation.
fn snapshot_capacity(snapshot: &HardwareSnapshot, selectors: Vec<&str>) -> TargetCapacity {
    let inventory = TargetCapabilityReconciler::reconcile_now(
        [("target-a", "node-a", selectors)],
        [],
        [NodeAcceleratorObservation::from_hardware_snapshot(
            "node-a", snapshot, false,
        )],
    );
    let capabilities = inventory.for_target("target-a").expect("target");
    let CapabilityObservation::Available(memory_architecture) = capabilities.accelerator_memory
    else {
        panic!("classified memory architecture");
    };
    TargetCapacity::for_target(
        memory_architecture,
        &NodeHardware::observed(&capabilities.memory),
        capabilities.accelerator_device_ids.as_deref(),
    )
}

/// Pools of a target holding one device beside an idle host, or a host on unified memory, with
/// `total` and `free` memory.
fn capacity(
    memory_architecture: MemoryArchitecture,
    total: Option<u64>,
    free: Option<u64>,
) -> TargetCapacity {
    let node = match memory_architecture {
        Dedicated => NodeHardware {
            devices: vec![DeviceMemory {
                device: PoolDevice {
                    id: "GPU-a".to_owned(),
                    ..PoolDevice::default()
                },
                total_bytes: total,
                used_bytes: total.zip(free).map(|(total, free)| total - free),
                working_set_limit_bytes: None,
            }],
            host: Some(HostMemory {
                total_bytes: HOST,
                available_bytes: Some(HOST),
            }),
        },
        Unified => NodeHardware {
            devices: Vec::new(),
            host: total.map(|total_bytes| HostMemory {
                total_bytes,
                available_bytes: free,
            }),
        },
    };
    TargetCapacity::for_target(memory_architecture, &node, Some(&["GPU-a".to_owned()]))
}

fn on_total(
    memory_architecture: MemoryArchitecture,
    total: Option<u64>,
    accelerator_bytes: Option<u64>,
    host_bytes: Option<u64>,
    minimums: Option<&HardwareRequirements>,
) -> MemoryFit {
    judge(
        memory_architecture,
        total,
        None,
        accelerator_bytes,
        host_bytes,
        minimums,
        Policy::TOTAL,
    )
}

fn on_free(
    memory_architecture: MemoryArchitecture,
    total: Option<u64>,
    free: Option<u64>,
    accelerator_bytes: Option<u64>,
    host_bytes: Option<u64>,
    minimums: Option<&HardwareRequirements>,
) -> MemoryFit {
    judge(
        memory_architecture,
        total,
        free,
        accelerator_bytes,
        host_bytes,
        minimums,
        Policy::FREE_NOW,
    )
}

fn judge(
    memory_architecture: MemoryArchitecture,
    total: Option<u64>,
    free: Option<u64>,
    accelerator_bytes: Option<u64>,
    host_bytes: Option<u64>,
    minimums: Option<&HardwareRequirements>,
    policy: Policy,
) -> MemoryFit {
    let target = capacity(memory_architecture, total, free);
    let demand = demand(
        &Estimate {
            accelerator_bytes,
            host_bytes,
        },
        &target,
    );
    fit(demand.as_ref(), &target, minimums, policy)
}

fn demand_bytes(
    memory_architecture: MemoryArchitecture,
    accelerator_bytes: Option<u64>,
    host_bytes: Option<u64>,
) -> Option<Vec<u64>> {
    demand(
        &Estimate {
            accelerator_bytes,
            host_bytes,
        },
        &capacity(memory_architecture, Some(POOL), None),
    )
    .map(|demand| demand.bytes().to_vec())
}

/// Free memory an estimate may use on a device pool with `total` and `free` memory.
fn usable_free_bytes(total: u64, free: u64) -> u64 {
    Policy::FREE_NOW
        .usable_bytes(&capacity(Dedicated, Some(total), Some(free)).pools[0])
        .expect("known pool")
}

fn minimums(per_device: u64, system: u64) -> HardwareRequirements {
    HardwareRequirements {
        minimum_system_memory_bytes: system,
        minimum_memory_bytes_per_device: per_device,
    }
}

fn memory_snapshot(
    devices: &[(AcceleratorMemoryArchitecture, Option<u64>)],
    host_total: Option<u64>,
) -> HardwareSnapshot {
    HardwareSnapshot {
        observed_at: Some(dotcore_proto::google::protobuf::Timestamp {
            seconds: 1_725_000_000,
            nanos: 0,
        }),
        accelerators: vec![AcceleratorObservation {
            vendor: AcceleratorVendor::Nvidia as i32,
            result: Some(accelerator_observation::Result::Facts(
                AcceleratorFactsSet {
                    facts: devices
                        .iter()
                        .enumerate()
                        .map(|(index, (architecture, total))| AcceleratorFacts {
                            vendor: AcceleratorVendor::Nvidia as i32,
                            device_id: format!("GPU-{index}"),
                            vendor_index: u32::try_from(index).ok(),
                            memory_architecture: *architecture as i32,
                            total_memory_bytes: *total,
                            driver_or_runtime_version: "580.173.02".to_owned(),
                            ..Default::default()
                        })
                        .collect(),
                },
            )),
        }],
        host: Some(HostObservation {
            result: Some(match host_total {
                Some(total_memory_bytes) => host_observation::Result::Facts(HostFacts {
                    total_memory_bytes,
                    ..Default::default()
                }),
                None => host_observation::Result::Unavailable(ObservationUnavailable::default()),
            }),
        }),
    }
}

/// The machine `spec` describes: named GPUs joined by `+` on the simulated host, or one named
/// machine.
fn described(spec: &str) -> MachineDescription {
    let choices: Vec<_> = spec.split('+').map(str::to_owned).collect();
    MachineDescription::simulated(&choices, "amd64").expect("simulated machine")
}

/// An estimate of `bytes` of accelerator memory and no host memory.
fn accelerator(bytes: u64) -> Option<Estimate> {
    Some(Estimate {
        accelerator_bytes: Some(bytes),
        host_bytes: None,
    })
}

/// The range of an accelerator memory parameter.
fn memory_range(minimum: u64, maximum: Option<u64>, sized: Option<u64>) -> MemoryParameterRange {
    MemoryParameterRange {
        minimum,
        maximum,
        sized,
        declared: EstimatePart::Accelerator,
    }
}
