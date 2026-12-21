//! Host memory a Linux control group holds for its processes, the figure a container's host
//! memory is measured by.
//!
//! The figure is the group's charged memory less its page cache, with shared memory kept: the
//! memory the host can't take back. Page cache of a model file read through the cache would
//! otherwise read as tens of GB held, while shared memory sits in the page cache but can't be
//! reclaimed. Both control group versions give the same figure, from the group's own files or
//! from statistics a container engine reports for it.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use dotcore_domain::{
    hardware_observation::{AcceleratorProcessObservation, AcceleratorVendorProcessResult},
    host_process::HostProcessIdentity,
};
use dotcore_host_process::read_process_start_token;

/// Returns the memory the control group holding `process_id` holds: its charge less page cache,
/// shared memory kept. Reads the group's own files; fails when the process is gone or its group
/// has no memory accounting.
pub fn process_held_bytes(process_id: u32) -> Result<u64> {
    process_held_bytes_under(Path::new("/"), process_id)
}

/// Proves the membership of accelerator processes in one exact container's memory group.
/// Processes in nested groups belong to the container; siblings and reused process IDs do not.
/// A missing member lifetime or ambiguous memory group leaves the pass without attribution.
pub fn container_accelerator_members(
    container_id: &str,
    root: &HostProcessIdentity,
    processes: &mut AcceleratorProcessObservation,
) -> Option<BTreeSet<HostProcessIdentity>> {
    let AcceleratorProcessObservation::Observed(vendors) = processes else {
        return None;
    };
    let group = process_membership(root.process_id, root.process_start_token)?;
    let parent = memory_group(&group)?;
    if !parent.names_container(container_id) {
        return None;
    }
    let mut members = BTreeSet::new();
    for vendor in vendors {
        let AcceleratorVendorProcessResult::Observed(rows) = &mut vendor.result else {
            return None;
        };
        for row in rows {
            let group = process_membership(row.process_id, row.process_start_token)?;
            if parent.contains(&memory_group(&group)?) {
                members.insert(HostProcessIdentity {
                    managed_node_id: root.managed_node_id.clone(),
                    process_id: row.process_id,
                    process_start_token: row.process_start_token,
                });
            }
            // Container membership, not ancestry, is the proof for these rows.
            row.ancestors.clear();
        }
    }
    (process_membership(root.process_id, root.process_start_token).as_deref() == Some(&group))
        .then_some(members)
}

/// Returns the memory a control group holds from its charged bytes and its memory statistics,
/// whichever control group version named them: version 2 names page cache `file` and shared
/// memory `shmem`, version 1 counts the whole hierarchy as `total_cache` and `total_shmem`.
pub fn held_bytes(charged_bytes: u64, statistics: &BTreeMap<String, u64>) -> Result<u64> {
    let (cache, shared) = if statistics.contains_key("file") {
        ("file", "shmem")
    } else if statistics.contains_key("total_cache") {
        ("total_cache", "total_shmem")
    } else {
        bail!("memory statistics have no file");
    };
    let value = |key: &str| {
        statistics
            .get(key)
            .copied()
            .with_context(|| format!("memory statistics have no {key}"))
    };
    Ok(charged_bytes
        .saturating_sub(value(cache)?)
        .saturating_add(value(shared)?))
}

/// Reads the held memory of `process_id`'s control group from the `proc` and control group trees
/// under `root`.
fn process_held_bytes_under(root: &Path, process_id: u32) -> Result<u64> {
    let membership = fs::read_to_string(root.join(format!("proc/{process_id}/cgroup")))
        .context("read the process's control groups")?;
    let (directory, charged_file) = match memory_group(&membership)
        .context("the process is in no control group with memory accounting")?
    {
        MemoryGroup::V1(path) => (
            root.join("sys/fs/cgroup/memory").join(relative(path)),
            "memory.usage_in_bytes",
        ),
        MemoryGroup::V2(path) => (
            root.join("sys/fs/cgroup").join(relative(path)),
            "memory.current",
        ),
    };
    let read = |file: &str| {
        fs::read_to_string(directory.join(file))
            .with_context(|| format!("read {file} of control group {}", directory.display()))
    };
    let charged = read(charged_file)?
        .trim()
        .parse::<u64>()
        .context("parse the charged memory")?;
    let statistics = parse_statistics(&read("memory.stat")?)?;
    held_bytes(charged, &statistics)
        .with_context(|| format!("parse the memory of control group {}", directory.display()))
}

/// The control group that accounts a process's memory, by version, with its path in that
/// version's hierarchy.
#[derive(Debug, PartialEq, Eq)]
enum MemoryGroup<'a> {
    V1(&'a str),
    V2(&'a str),
}

impl MemoryGroup<'_> {
    fn names_container(&self, container_id: &str) -> bool {
        let path = match self {
            Self::V1(path) | Self::V2(path) => Path::new(path),
        };
        let scope = format!("docker-{container_id}.scope");
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == container_id || name == scope)
    }

    fn contains(&self, candidate: &Self) -> bool {
        match (self, candidate) {
            (Self::V1(root), Self::V1(path)) | (Self::V2(root), Self::V2(path)) => {
                Path::new(path).starts_with(root)
            }
            _ => false,
        }
    }
}

fn process_membership(process_id: u32, start_token: u64) -> Option<String> {
    let same_process = || read_process_start_token(process_id).ok() == Some(start_token);
    if !same_process() {
        return None;
    }
    let membership = fs::read_to_string(format!("/proc/{process_id}/cgroup")).ok()?;
    same_process().then_some(membership)
}
/// Returns the group accounting a process's memory from its membership. A version 1 `memory`
/// controller wins over the unified entry: on a hybrid host the unified hierarchy then has no
/// memory accounting.
fn memory_group(membership: &str) -> Option<MemoryGroup<'_>> {
    let v1 = membership.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        let (_, controllers, path) = (fields.next()?, fields.next()?, fields.next()?);
        controllers
            .split(',')
            .any(|controller| controller == "memory")
            .then_some(MemoryGroup::V1(path))
    });
    v1.or_else(|| {
        membership
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .map(MemoryGroup::V2)
    })
    .filter(|group| match group {
        MemoryGroup::V1(path) | MemoryGroup::V2(path) => path.starts_with('/'),
    })
}

/// Parses a `memory.stat` file into its named values.
fn parse_statistics(text: &str) -> Result<BTreeMap<String, u64>> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let (key, value) = line
                .split_once(' ')
                .with_context(|| format!("memory statistic line {line:?} has no value"))?;
            let value = value
                .trim()
                .parse::<u64>()
                .with_context(|| format!("parse the {key} memory statistic"))?;
            Ok((key.to_owned(), value))
        })
        .collect()
}

/// A hierarchy path relative to its mount, so joining it keeps the mount.
fn relative(path: &str) -> PathBuf {
    PathBuf::from(path.trim_start_matches('/'))
}

#[cfg(test)]
mod tests {
    #[test]
    fn container_groups_require_an_exact_name_and_match_only_their_own_hierarchy() {
        let docker = MemoryGroup::V2("/system.slice/docker-abc.scope");
        let nested = MemoryGroup::V2("/system.slice/docker-abc.scope/worker");
        assert!(docker.names_container("abc"));
        assert!(docker.contains(&nested));
        assert!(MemoryGroup::V1("/docker/abc").names_container("abc"));
        assert!(!MemoryGroup::V2("/system.slice/docker-abcd.scope").names_container("abc"));
        assert!(!docker.contains(&MemoryGroup::V2("/system.slice/docker-abcd.scope/worker")));
        assert!(!docker.contains(&MemoryGroup::V1("/system.slice/docker-abc.scope/worker")));
        assert!(!MemoryGroup::V2("/").names_container("abc"));
    }
    use super::*;

    // A llama.cpp container on a GB10 at Ready, its model file in the cache.
    const V2_STAT: &str = "anon 11942961152\nfile 22873169920\nkernel 92798976\nshmem 678744064\nfile_mapped 175554560\n";
    const V2_HELD: u64 = 34_911_694_848 - 22_873_169_920 + 678_744_064;

    #[test]
    fn version_2_holds_the_charge_less_page_cache_with_shared_memory_kept() {
        let statistics = parse_statistics(V2_STAT).expect("statistics");

        assert_eq!(
            held_bytes(34_911_694_848, &statistics).expect("held"),
            V2_HELD
        );
    }

    #[test]
    fn version_1_holds_the_hierarchy_charge_less_its_page_cache_with_shared_memory_kept() {
        let statistics = parse_statistics(
            "cache 100\nshmem 10\ntotal_cache 6000\ntotal_shmem 500\ntotal_rss 3000\n",
        )
        .expect("statistics");

        assert_eq!(held_bytes(10_000, &statistics).expect("held"), 4_500);
    }

    #[test]
    fn statistics_without_page_cache_or_shared_memory_have_no_figure() {
        let error = |text: &str| {
            held_bytes(10, &parse_statistics(text).expect("statistics"))
                .expect_err("no figure")
                .to_string()
        };

        assert_eq!(error("anon 1\n"), "memory statistics have no file");
        assert_eq!(error("file 1\n"), "memory statistics have no shmem");
        assert_eq!(
            error("total_cache 1\n"),
            "memory statistics have no total_shmem"
        );
    }

    #[test]
    fn membership_picks_the_group_accounting_memory() {
        assert_eq!(
            memory_group("0::/system.slice/docker-abc.scope\n"),
            Some(MemoryGroup::V2("/system.slice/docker-abc.scope"))
        );
        assert_eq!(
            memory_group("12:memory:/docker/abc\n0::/docker/abc\n"),
            Some(MemoryGroup::V1("/docker/abc"))
        );
        assert_eq!(
            memory_group("4:cpu,memory:/docker/abc\n"),
            Some(MemoryGroup::V1("/docker/abc"))
        );
        assert_eq!(memory_group("3:cpu:/docker/abc\n"), None);
    }

    #[test]
    fn a_process_reads_its_own_group_files_in_either_version() {
        let root = tempfile::tempdir().expect("root");
        write(
            root.path(),
            "proc/41/cgroup",
            "0::/system.slice/docker-a.scope\n",
        );
        write(
            root.path(),
            "sys/fs/cgroup/system.slice/docker-a.scope/memory.current",
            "34911694848\n",
        );
        write(
            root.path(),
            "sys/fs/cgroup/system.slice/docker-a.scope/memory.stat",
            V2_STAT,
        );
        write(root.path(), "proc/42/cgroup", "9:memory:/docker/b\n0::/\n");
        write(
            root.path(),
            "sys/fs/cgroup/memory/docker/b/memory.usage_in_bytes",
            "10000\n",
        );
        write(
            root.path(),
            "sys/fs/cgroup/memory/docker/b/memory.stat",
            "total_cache 6000\ntotal_shmem 500\n",
        );

        assert_eq!(
            process_held_bytes_under(root.path(), 41).expect("v2"),
            V2_HELD
        );
        assert_eq!(
            process_held_bytes_under(root.path(), 42).expect("v1"),
            4_500
        );
        assert_eq!(
            process_held_bytes_under(root.path(), 43)
                .expect_err("gone")
                .to_string(),
            "read the process's control groups"
        );
    }

    fn write(root: &Path, path: &str, contents: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("directories");
        fs::write(path, contents).expect("write");
    }
}
