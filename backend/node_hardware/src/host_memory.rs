//! Host memory sampling for node hardware collection.
//!
//! It reports the host's total memory and the memory a workload can obtain without evicting other
//! applications' working memory. Reclaimable file cache counts as available, so used memory is the
//! total minus available: application, wired and compressed memory.
//!
//! Example: a host with 64 GiB total, 20 GiB of application memory and 30 GiB of file cache
//! reports 44 GiB available and 30 GiB cached.

use sysinfo::System;

/// Physical memory free without reclaiming pages and the host's memory pressure.
/// Each reading is absent independently if the operating system cannot supply it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostMemoryObservation {
    pub strict_free_bytes: Option<u64>,
    pub pressure: Option<MemoryPressure>,
}

impl HostMemoryObservation {
    /// Reads the local host synchronously. Linux has no equivalent pressure classification.
    pub fn read() -> Self {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string("/proc/meminfo")
                .map(|text| Self::from_meminfo(&text))
                .unwrap_or_default()
        }

        #[cfg(target_os = "macos")]
        {
            Self {
                strict_free_bytes: read_strict_free_bytes(),
                pressure: read_pressure(),
            }
        }
    }

    #[cfg(any(target_os = "linux", test))]
    fn from_meminfo(meminfo: &str) -> Self {
        Self {
            strict_free_bytes: meminfo_kib(meminfo, "MemFree")
                .and_then(|kib| kib.checked_mul(1024)),
            pressure: None,
        }
    }
}

/// The operating system's assessment of physical memory pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryPressure {
    Normal,

    Warning,

    Critical,
}

/// Total and available host memory in bytes, with the reclaimable file cache when the host reports
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HostMemory {
    pub(crate) total_bytes: u64,
    pub(crate) available_bytes: u64,
    pub(crate) cached_bytes: Option<u64>,
}

impl HostMemory {
    /// Samples the host memory with a freshly refreshed memory reading, or `None` when the host
    /// reports no total memory.
    pub(crate) fn read() -> Option<Self> {
        let mut system = System::new().ok()?;
        system.refresh_memory();

        Self::from_system(&system)
    }

    /// Derives the host memory from a system whose memory was refreshed.
    pub(crate) fn from_system(system: &System) -> Option<Self> {
        // `used_memory` is the operating system's own used figure: total minus MemAvailable on
        // Linux and app, wired and compressed memory on macOS. Deriving available from it keeps
        // active file cache available on both platforms.
        Self::from_used(
            system.total_memory(),
            system.used_memory(),
            read_cached_bytes(),
        )
    }

    fn from_used(total_bytes: u64, used_bytes: u64, cached_bytes: Option<u64>) -> Option<Self> {
        if total_bytes == 0 {
            return None;
        }

        Some(Self {
            total_bytes,
            available_bytes: total_bytes.saturating_sub(used_bytes),
            cached_bytes,
        })
    }
}

#[cfg(target_os = "linux")]
fn read_cached_bytes() -> Option<u64> {
    parse_cached_bytes(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

// macOS exposes no file cache figure through sysinfo.
#[cfg(not(target_os = "linux"))]
fn read_cached_bytes() -> Option<u64> {
    None
}

#[cfg(target_os = "macos")]
fn read_strict_free_bytes() -> Option<u64> {
    use std::sync::LazyLock;

    // Keep one Mach send right for the process rather than acquiring one per sample.
    #[expect(
        deprecated,
        reason = "libc provides the host port for host_statistics64"
    )]
    static HOST: LazyLock<libc::mach_port_t> = LazyLock::new(|| unsafe { libc::mach_host_self() });

    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: The zeroed statistics contain only integers. The flavor and word count
    // describe the exact writable buffer, and the host port stays live throughout.
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::host_statistics64(
            *HOST,
            libc::HOST_VM_INFO64,
            (&raw mut stats).cast(),
            &mut count,
        )
    };
    if result != libc::KERN_SUCCESS || count != libc::HOST_VM_INFO64_COUNT {
        return None;
    }

    // SAFETY: The page size query takes no pointers.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    strict_free_bytes(stats.free_count, stats.speculative_count, page_size)
}

#[cfg(any(target_os = "macos", test))]
fn strict_free_bytes(free: u32, speculative: u32, page_size: i64) -> Option<u64> {
    // Mach includes speculative file reads in free_count even though they still hold data.
    let pages = free.checked_sub(speculative)?;
    let bytes = u64::try_from(page_size).ok().filter(|size| *size > 0)?;
    u64::from(pages).checked_mul(bytes)
}

#[cfg(target_os = "macos")]
fn read_pressure() -> Option<MemoryPressure> {
    let mut level = 0_u32;
    let mut len = size_of::<u32>();
    // SAFETY: The name is terminated, the output buffer matches len and no input is supplied.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&raw mut level).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || len != size_of::<u32>() {
        return None;
    }

    mac_pressure(level)
}

#[cfg(any(target_os = "macos", test))]
fn mac_pressure(level: u32) -> Option<MemoryPressure> {
    // The sysctl reports NOTE_MEMORYSTATUS_PRESSURE_* flags, not an ordinal.
    match level {
        1 => Some(MemoryPressure::Normal),
        2 => Some(MemoryPressure::Warning),
        4 => Some(MemoryPressure::Critical),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
fn meminfo_kib(meminfo: &str, name: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?;
    line.trim().strip_suffix("kB")?.trim().parse().ok()
}

/// Returns the file cache in bytes from `/proc/meminfo` text: page cache and buffers plus
/// reclaimable slab, minus shared memory that the page cache also holds.
#[cfg(any(target_os = "linux", test))]
fn parse_cached_bytes(meminfo: &str) -> Option<u64> {
    let field = |name| meminfo_kib(meminfo, name).map(|kib| kib.saturating_mul(1024));

    let cached = field("Cached")?;
    let buffers = field("Buffers").unwrap_or(0);
    let reclaimable = field("SReclaimable").unwrap_or(0);
    let shared = field("Shmem").unwrap_or(0);

    Some(
        cached
            .saturating_add(buffers)
            .saturating_add(reclaimable)
            .saturating_sub(shared),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_strict_free_excludes_reclaimable_memory_and_has_no_pressure_class() {
        let reading = HostMemoryObservation::from_meminfo(MEMINFO);
        assert_eq!(reading.strict_free_bytes, Some(1_000_000 * 1024));
        assert_eq!(reading.pressure, None);
        assert_eq!(
            HostMemoryObservation::from_meminfo("MemFree: 0 kB").strict_free_bytes,
            Some(0)
        );

        for invalid in [
            "MemAvailable: 10 kB",
            "MemFree: 10 MB",
            "MemFree: 18446744073709551615 kB",
        ] {
            assert_eq!(
                HostMemoryObservation::from_meminfo(invalid).strict_free_bytes,
                None
            );
        }
    }

    #[test]
    fn mac_strict_free_excludes_speculative_pages() {
        assert_eq!(strict_free_bytes(10, 3, 16_384), Some(114_688));
        assert_eq!(strict_free_bytes(3, 3, 16_384), Some(0));
        assert_eq!(strict_free_bytes(2, 3, 16_384), None);
        assert_eq!(strict_free_bytes(10, 3, 0), None);
        assert_eq!(strict_free_bytes(10, 3, -1), None);
    }

    #[test]
    fn mac_pressure_requires_a_known_os_class() {
        assert_eq!(mac_pressure(1), Some(MemoryPressure::Normal));
        assert_eq!(mac_pressure(2), Some(MemoryPressure::Warning));
        assert_eq!(mac_pressure(4), Some(MemoryPressure::Critical));
        assert_eq!(mac_pressure(0), None);
        assert_eq!(mac_pressure(3), None);
    }

    const MEMINFO: &str = "MemTotal:       65536000 kB\n\
        MemFree:         1000000 kB\n\
        MemAvailable:   50000000 kB\n\
        Buffers:          500000 kB\n\
        Cached:         30000000 kB\n\
        SReclaimable:    2000000 kB\n\
        Shmem:           1000000 kB\n";

    #[test]
    fn cached_bytes_add_cache_buffers_and_reclaimable_slab_minus_shared() {
        // (30_000_000 + 500_000 + 2_000_000 - 1_000_000) kB
        assert_eq!(parse_cached_bytes(MEMINFO), Some(31_500_000 * 1024));
    }

    #[test]
    fn cached_bytes_saturate_when_shared_memory_exceeds_cache() {
        let meminfo = "Cached: 100 kB\nShmem: 900 kB\n";

        assert_eq!(parse_cached_bytes(meminfo), Some(0));
    }

    #[test]
    fn cached_bytes_are_unknown_without_a_cache_line() {
        assert_eq!(parse_cached_bytes("MemTotal: 10 kB\n"), None);
    }

    #[test]
    fn available_is_total_minus_used() {
        let memory = HostMemory::from_used(64_000, 20_000, Some(30_000)).unwrap();

        assert_eq!(
            memory,
            HostMemory {
                total_bytes: 64_000,
                available_bytes: 44_000,
                cached_bytes: Some(30_000),
            }
        );
    }

    #[test]
    fn available_never_goes_negative_when_used_exceeds_total() {
        let memory = HostMemory::from_used(1_000, 1_500, None).unwrap();

        assert_eq!(memory.available_bytes, 0);
    }

    #[test]
    fn missing_total_is_unavailable() {
        assert_eq!(HostMemory::from_used(0, 0, None), None);
    }
}
