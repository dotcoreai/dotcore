//! Checks hardware readings against the current host and measures sampling latency.
//!
//! Independent OS and driver readings describe the live host. Fixed machine descriptions
//! exercise idle snapshot rendering without requiring a particular physical machine.
//!
//! A node takes this sample every second, so its p99 time must stay well under 100 ms; each test
//! prints p50, p99 and the maximum for the qualification record, and the filesystems it read.

use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use dotcore_domain::{
    clock::SystemClock,
    hardware_observation::{HardwareSample, HardwareSnapshotSource},
};
use dotcore_node_hardware::{MachineDescription, hardware::SystemHardwareSnapshotCollector};
use dotcore_proto::dotcore::observation::v1::{
    AcceleratorFacts, AcceleratorMemoryArchitecture, AcceleratorVendor, HardwareSnapshot,
    accelerator_observation, host_observation,
};

#[cfg(target_os = "linux")]
#[test]
#[ignore = "hardware: just backend::test-nvidia"]
fn hw_nvidia_sample_records_device_signals_with_p99_well_under_100_ms() {
    use dotcore_proto::dotcore::observation::v1::AcceleratorSignal;

    let collector =
        SystemHardwareSnapshotCollector::with_platform_accelerators(Arc::new(SystemClock));
    // Accelerators are discovered by the full snapshot, as on a node before its first sample.
    let snapshot = collector.collect_snapshot();
    let devices = vendor_facts(&snapshot, AcceleratorVendor::Nvidia);
    assert!(!devices.is_empty(), "an NVIDIA device is discovered");
    for device in &devices {
        assert_eq!(
            device.supported_signals,
            [
                AcceleratorSignal::Utilization as i32,
                AcceleratorSignal::Temperature as i32,
                AcceleratorSignal::Power as i32,
            ],
            "{} supports every signal",
            device.device_id
        );
    }

    let samples = sample_with_p99_well_under_100_ms(&collector, &snapshot);

    let last = samples.last().expect("samples");
    assert_eq!(
        last.accelerators
            .iter()
            .map(|device| device.device_id.as_str())
            .collect::<Vec<_>>(),
        devices
            .iter()
            .map(|device| device.device_id.as_str())
            .collect::<Vec<_>>()
    );
    for device in &last.accelerators {
        eprintln!(
            "device {}: utilization {:?}, temperature {:?} °C, power {:?} W",
            device.device_id, device.utilization, device.temperature_celsius, device.power_watts
        );
        let utilization = device.utilization.expect("utilization is sampled");
        assert!((0.0..=1.0).contains(&utilization), "{utilization}");
        let temperature = device.temperature_celsius.expect("temperature is sampled");
        assert!((1.0..=120.0).contains(&temperature), "{temperature}");
        let power = device.power_watts.expect("power is sampled");
        assert!((1.0..=2_000.0).contains(&power), "{power}");
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "hardware: just backend::test-nvidia-5090"]
fn hw_nvidia5090_readings_match_the_host() {
    check_nvidia(
        "NVIDIA GeForce RTX 5090",
        AcceleratorMemoryArchitecture::Dedicated,
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "hardware: just backend::test-gb10"]
fn hw_gb10_readings_match_the_host() {
    check_nvidia("NVIDIA GB10", AcceleratorMemoryArchitecture::Unified);
}

#[cfg(target_os = "linux")]
fn check_nvidia(model: &str, architecture: AcceleratorMemoryArchitecture) {
    let cpus = output("getconf", &["_NPROCESSORS_ONLN"]).parse().unwrap();
    let memory = || {
        let info = std::fs::read_to_string("/proc/meminfo").expect("read Linux memory counters");
        let bytes = |field: &str| {
            let value = info
                .lines()
                .find_map(|line| line.strip_prefix(field))
                .unwrap();
            value
                .split_whitespace()
                .next()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                * 1024
        };
        (bytes("MemTotal:"), bytes("MemAvailable:"))
    };
    let collector =
        SystemHardwareSnapshotCollector::with_platform_accelerators(Arc::new(SystemClock));
    let (total, before) = memory();
    let observation = collector.collect_observation();
    let read = &observation.snapshot;
    assert_live_host(read, cpus, total, before, memory().1);

    let inventory = output(
        "nvidia-smi",
        &[
            "--query-gpu=uuid,name,memory.total,memory.free",
            "--format=csv,noheader,nounits",
        ],
    );
    let devices = vendor_facts(read, AcceleratorVendor::Nvidia);
    assert_eq!(devices.len(), inventory.lines().count(), "GPU count");
    assert!(
        devices.iter().any(|gpu| gpu.model == model),
        "expected {model}: {inventory}"
    );
    for line in inventory.lines() {
        let fields = line.split(',').map(str::trim).collect::<Vec<_>>();
        let [uuid, name, total, free] = fields.as_slice() else {
            panic!("unexpected nvidia-smi GPU row: {line}");
        };
        let device = devices
            .iter()
            .find(|gpu| gpu.device_id == *uuid)
            .expect("GPU UUID matches");
        assert_eq!(device.vendor(), AcceleratorVendor::Nvidia);
        assert_eq!(device.model, *name, "GPU model");
        assert_eq!(device.memory_architecture(), architecture);
        assert_eq!(device.working_set_limit_bytes, None);
        if architecture == AcceleratorMemoryArchitecture::Unified {
            assert_eq!((*total, *free), ("[N/A]", "[N/A]"));
            assert_eq!(
                (device.total_memory_bytes, device.used_memory_bytes),
                (None, None)
            );
        } else {
            let mib = 1024 * 1024;
            let total = total.parse::<u64>().expect("dedicated GPU total") * mib;
            let free = free.parse::<u64>().expect("dedicated GPU free") * mib;
            // nvidia-smi truncates to MiB. Total minus free includes driver reservations.
            assert_eq!(device.total_memory_bytes.unwrap() / mib, total / mib);
            let used = device.used_memory_bytes.unwrap();
            // The compositor can allocate between the snapshot and the driver query.
            assert!(
                used.abs_diff(total - free) <= 64 * mib,
                "GPU use {used} vs {line}"
            );
        }
    }
    if architecture == AcceleratorMemoryArchitecture::Dedicated {
        let gpu = crate::nvidia_qualification::GpuObservation::from_hardware(&observation)
            .expect("observe the GPU processes");
        assert_eq!(gpu.processes, [], "the GPU runs no process");
    }
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "hardware: just backend::test-apple"]
fn hw_apple_readings_match_the_host() {
    let metal = output(
        "/usr/bin/osascript",
        &[
            "-l",
            "JavaScript",
            "-e",
            r#"
            ObjC.import("Metal");
            const gpu = $.MTLCreateSystemDefaultDevice();
            if (!gpu.hasUnifiedMemory) throw Error("Expected unified memory");
            [ObjC.unwrap(gpu.name), gpu.recommendedMaxWorkingSetSize].join("\n")
        "#,
        ],
    );
    let (name, limit) = metal.split_once('\n').expect("Metal device name and limit");
    let cpus = output("sysctl", &["-n", "hw.logicalcpu"]).parse().unwrap();
    let total = output("sysctl", &["-n", "hw.memsize"]).parse().unwrap();
    let page_size = output("sysctl", &["-n", "hw.pagesize"])
        .parse::<u64>()
        .unwrap();
    let available = || {
        let stats = output("vm_stat", &[]);
        let pages = |field: &str| {
            stats
                .lines()
                .find_map(|line| line.strip_prefix(field))
                .unwrap_or_else(|| panic!("missing {field} in vm_stat"))
                .trim()
                .trim_end_matches('.')
                .parse::<u64>()
                .unwrap()
        };
        // Match app, wired and compressed memory, not just pages on the free list.
        let used = pages("Anonymous pages:").saturating_sub(pages("Pages purgeable:"))
            + pages("Pages wired down:")
            + pages("Pages occupied by compressor:");
        total - used * page_size
    };
    let collector =
        SystemHardwareSnapshotCollector::with_platform_accelerators(Arc::new(SystemClock));
    let before = available();
    let snapshot = collector.collect_snapshot();
    assert_live_host(&snapshot, cpus, total, before, available());
    let devices = vendor_facts(&snapshot, AcceleratorVendor::Apple);
    assert_eq!(devices.len(), 1);
    let gpu = &devices[0];
    assert_eq!(gpu.vendor(), AcceleratorVendor::Apple);
    assert_eq!(gpu.model, name);
    assert_eq!(
        gpu.memory_architecture(),
        AcceleratorMemoryArchitecture::Unified
    );
    assert_eq!(gpu.working_set_limit_bytes, Some(limit.parse().unwrap()));
    assert_eq!(
        (gpu.total_memory_bytes, gpu.used_memory_bytes),
        (None, None)
    );
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "hardware: just backend::test-apple"]
fn hw_apple_sample_records_host_signals_and_no_gpu_signal_with_p99_well_under_100_ms() {
    let collector =
        SystemHardwareSnapshotCollector::with_platform_accelerators(Arc::new(SystemClock));
    let snapshot = collector.collect_snapshot();
    let devices = vendor_facts(&snapshot, AcceleratorVendor::Apple);
    assert_eq!(devices.len(), 1, "the Apple GPU is discovered");
    assert_eq!(devices[0].supported_signals, Vec::<i32>::new());

    let samples = sample_with_p99_well_under_100_ms(&collector, &snapshot);

    assert!(
        samples.iter().all(|sample| sample.accelerators.is_empty()),
        "the Apple GPU has no per-second signal"
    );
}

fn output(program: &str, args: &[&str]) -> String {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("run {program}: {error}"));
    assert!(
        output.status.success(),
        "{program}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn assert_live_host(snapshot: &HardwareSnapshot, cpus: u32, total: u64, before: u64, after: u64) {
    // Bracket the sample and allow short-lived allocations between the two OS reads.
    let midpoint = u64::midpoint(before, after);
    let margin = before.abs_diff(after).div_ceil(2) + 64 * 1024 * 1024;
    assert_host(snapshot, cpus, total, midpoint, margin);
}

fn assert_host(snapshot: &HardwareSnapshot, cpus: u32, total: u64, available: u64, margin: u64) {
    let Some(host_observation::Result::Facts(host)) =
        snapshot.host.as_ref().and_then(|host| host.result.as_ref())
    else {
        panic!("missing host facts");
    };
    assert_eq!(host.cpu_count, cpus, "CPU count");
    assert_eq!(host.total_memory_bytes, total, "host total");
    assert!(
        host.available_memory_bytes.abs_diff(available) <= margin,
        "host available {} vs {available} ± {margin}",
        host.available_memory_bytes
    );
}

#[test]
fn reference_descriptions_render_their_own_idle_readings() {
    for (name, yaml) in REAL_MACHINES {
        let machine = MachineDescription::from_yaml(name, yaml).expect("parse reference machine");
        let stored = machine.to_stored();
        let snapshot = machine
            .render(&[], SystemTime::UNIX_EPOCH)
            .expect("render idle machine");
        assert_host(
            &snapshot,
            stored.cpu_count,
            stored.host_memory_total_bytes,
            stored.host_memory_total_bytes - stored.host_memory_idle_used_bytes,
            0,
        );
        for gpu in stored.gpus {
            use dotcore_proto::dotcore::node::v1::gpu_description::Memory;

            let facts = vendor_facts(&snapshot, gpu.vendor());
            let device = facts
                .iter()
                .find(|d| d.device_id == gpu.id)
                .expect("rendered GPU");
            assert_eq!(device.model, gpu.model, "{name}");
            assert_eq!(
                device.working_set_limit_bytes, gpu.working_set_limit_bytes,
                "{name}"
            );
            let expected = match gpu.memory.expect("GPU memory") {
                Memory::Dedicated(memory) => {
                    (Some(memory.total_bytes), Some(memory.reserved_bytes))
                }
                Memory::Unified(_) => (None, None),
            };
            assert_eq!(
                (device.total_memory_bytes, device.used_memory_bytes),
                expected,
                "{name}"
            );
        }
    }
}

#[test]
#[should_panic(expected = "CPU count")]
fn different_cpu_count_is_a_mismatch_even_on_the_same_platform() {
    let (_, yaml) = REAL_MACHINES[0];
    let machine = MachineDescription::from_yaml("example", yaml).unwrap();
    let snapshot = machine.render(&[], SystemTime::UNIX_EPOCH).unwrap();
    assert_host(
        &snapshot,
        machine.to_stored().cpu_count + 1,
        machine.host_memory_bytes(),
        0,
        0,
    );
}

const REAL_MACHINES: &[(&str, &str)] = &[
    ("gb10", include_str!("machines/gb10.yaml")),
    (
        "mac-m3-max-36g",
        include_str!("machines/mac-m3-max-36g.yaml"),
    ),
    (
        "rtx-5090-desktop",
        include_str!("machines/rtx-5090-desktop.yaml"),
    ),
];

/// Samples taken to measure the latency distribution.
const SAMPLES: usize = 1_000;

/// Times [`SAMPLES`] samples, prints their p50, p99 and maximum and the filesystems read, and
/// asserts the p99 stays under 100 ms. Every sample reads host memory and the snapshot's
/// filesystems, and every one after the first reads CPU utilization.
fn sample_with_p99_well_under_100_ms(
    collector: &SystemHardwareSnapshotCollector,
    snapshot: &HardwareSnapshot,
) -> Vec<HardwareSample> {
    let Some(host_observation::Result::Facts(host)) =
        snapshot.host.as_ref().and_then(|host| host.result.clone())
    else {
        panic!("host facts are observed");
    };
    assert!(!host.filesystems.is_empty(), "a real filesystem is listed");
    for filesystem in &host.filesystems {
        eprintln!(
            "filesystem {} ({}): {} bytes",
            filesystem.mountpoint, filesystem.fstype, filesystem.size_bytes
        );
    }

    let mut durations = Vec::with_capacity(SAMPLES);
    let mut samples = Vec::with_capacity(SAMPLES);
    for index in 0..SAMPLES {
        let started = Instant::now();
        let sample = collector.sample();
        durations.push(started.elapsed());

        assert!(sample.host.memory.is_some(), "host memory is sampled");
        assert_eq!(sample.host.cpu_utilization.is_some(), index > 0, "{index}");
        assert_eq!(
            sample
                .host
                .filesystems
                .iter()
                .map(|filesystem| (filesystem.mountpoint.as_str(), filesystem.fstype.as_str()))
                .collect::<Vec<_>>(),
            host.filesystems
                .iter()
                .map(|filesystem| (filesystem.mountpoint.as_str(), filesystem.fstype.as_str()))
                .collect::<Vec<_>>()
        );
        for filesystem in &sample.host.filesystems {
            assert!(
                filesystem.used_bytes + filesystem.available_bytes <= filesystem.size_bytes,
                "{filesystem:?}"
            );
        }
        samples.push(sample);
    }
    durations.sort();
    let p50 = durations[SAMPLES / 2];
    let p99 = durations[SAMPLES * 99 / 100];
    let max = durations[SAMPLES - 1];
    eprintln!("hardware sample over {SAMPLES} runs: p50 {p50:?}, p99 {p99:?}, max {max:?}");

    assert!(p99 < Duration::from_millis(100), "p99 {p99:?}");
    samples
}

/// Device facts the snapshot reports for `vendor`.
fn vendor_facts(snapshot: &HardwareSnapshot, vendor: AcceleratorVendor) -> Vec<AcceleratorFacts> {
    snapshot
        .accelerators
        .iter()
        .filter(|observation| observation.vendor == vendor as i32)
        .find_map(|observation| match &observation.result {
            Some(accelerator_observation::Result::Facts(facts)) => Some(facts.facts.clone()),
            _ => None,
        })
        .unwrap_or_default()
}
