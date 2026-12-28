//! Reads the original record copies in a closed experiment package.
//!
//! Receipts describe complete lines, including their final newline. Only matching originals
//! enter assessment, while partial publication and conflicting copies remain visible.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, CString},
    fs::File,
    io::{self, BufRead, BufReader, Read},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path},
};

use dotcore_proto::dotcore::telemetry::record::v1::{RecordLine, record_line::Line};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::sizing_fit::memory_lines_without_launch;

pub(super) struct Evidence {
    pub(super) lines: Vec<RecordLine>,
    /// Diagnostic only: no receipt establishes custody of these rows.
    pub(super) unverified: Vec<RecordLine>,
    pub(super) issues: BTreeSet<Issue>,
}

/// Closed diagnoses carry neither filesystem paths nor decoder input.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Issue {
    UnsafePath,

    Unreadable,

    Limit,

    Missing,

    Torn,

    Malformed,

    Conflict,

    Digest,

    Unverified,

    Orphan,

    Unrelated,
}

#[derive(Clone, Copy)]
pub(super) struct Limits {
    files: usize,
    lines: usize,
    file: usize,
    line: usize,
    total: usize,
}

pub(super) const LIMITS: Limits = Limits {
    files: 512,
    lines: 8192,
    file: 16 * 1024 * 1024,
    line: 256 * 1024,
    total: 64 * 1024 * 1024,
};

pub(super) fn read(
    root: &Path,
    expected: &BTreeMap<String, String>,
    mut limits: Limits,
) -> Result<Evidence, Issue> {
    let mut issues = BTreeSet::new();
    let mut copies = BTreeMap::<String, Option<Vec<u8>>>::new();
    let directory = directory(&root.join("records"))?;
    for name in names(&directory, limits.files, ".jsonl")? {
        let file = open(&directory, &name, 0)?;
        collect(file, &mut limits, &mut copies, &mut issues)?;
    }
    if expected.keys().any(|id| !copies.contains_key(id)) {
        issues.insert(Issue::Missing);
    }

    let mut lines = Vec::new();
    for (id, bytes) in copies {
        let Some(bytes) = bytes else { continue };
        match expected.get(&id) {
            Some(hash) if hex::encode(Sha256::digest(&bytes)) != *hash => {
                issues.insert(Issue::Digest);
                continue;
            }
            None => {
                issues.insert(Issue::Unverified);
            }
            Some(_) => {}
        }
        // Keep unreceipted records for diagnosis only, never as verified observations.
        let Ok(record) = serde_json::from_slice::<RecordLine>(&bytes) else {
            issues.insert(Issue::Malformed);
            continue;
        };
        if record.record_id != id
            || record.key.as_ref().is_none_or(|key| {
                key.deployment_id.is_empty()
                    || key.lifecycle_generation == 0
                    || key.engine_start == 0
            })
        {
            issues.insert(Issue::Malformed);
            continue;
        }
        match &record.line {
            Some(Line::Launch(_)) => {}
            Some(Line::Memory(memory)) if memory.scenario.is_some() => {}
            _ => {
                issues.insert(Issue::Unrelated);
                continue;
            }
        }
        lines.push(record);
    }
    if memory_lines_without_launch(&lines) > 0 {
        issues.insert(Issue::Orphan);
    }
    let (lines, unverified) = lines
        .into_iter()
        .partition(|line| expected.contains_key(&line.record_id));
    Ok(Evidence {
        lines,
        unverified,
        issues,
    })
}

fn collect(
    file: File,
    limits: &mut Limits,
    copies: &mut BTreeMap<String, Option<Vec<u8>>>,
    issues: &mut BTreeSet<Issue>,
) -> Result<(), Issue> {
    let meta = file.metadata().map_err(|_| Issue::Unreadable)?;
    if !meta.is_file() {
        return Err(Issue::UnsafePath);
    }
    if meta.len() > limits.file.min(limits.total) as u64 {
        return Err(Issue::Limit);
    }

    let mut input = BufReader::new(file);
    let mut remaining = meta.len() as usize;
    while !input.fill_buf().map_err(|_| Issue::Unreadable)?.is_empty() {
        limits.lines = limits.lines.checked_sub(1).ok_or(Issue::Limit)?;
        let mut bytes = Vec::new();
        let cap = remaining.min(limits.line);
        let count = input
            .by_ref()
            .take(cap as u64 + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(|_| Issue::Unreadable)?;
        if count > cap {
            return Err(Issue::Limit);
        }
        remaining -= count;
        limits.total -= count;
        if !bytes.ends_with(b"\n") {
            issues.insert(Issue::Torn);
            break;
        }
        // Extract only the lookup key. A decoded proto can discard differing unknown fields.
        let Ok(Id { record_id }) = serde_json::from_slice(&bytes) else {
            issues.insert(Issue::Malformed);
            continue;
        };
        if !valid_id(&record_id) {
            issues.insert(Issue::Malformed);
            continue;
        }
        copies
            .entry(record_id)
            .and_modify(|existing| {
                if existing.as_ref() != Some(&bytes) {
                    *existing = None;
                    issues.insert(Issue::Conflict);
                }
            })
            .or_insert(Some(bytes));
    }
    if remaining != 0 {
        return Err(Issue::Unreadable);
    }
    Ok(())
}

#[derive(Deserialize)]
struct Id {
    #[serde(rename = "recordId", alias = "record_id")]
    record_id: String,
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && id.bytes().any(|b| b != b'0')
}

/// Reads the caller-selected plan with the same path and size checks as its references.
/// The bytes are parsed by the suite's own decoder.
pub fn read_plan(path: &Path) -> Result<Vec<u8>, &'static str> {
    let dir =
        directory(path.parent().ok_or("invalid_plan_path")?).map_err(|_| "invalid_plan_path")?;
    let name = CString::new(path.file_name().ok_or("invalid_plan_path")?.as_bytes())
        .map_err(|_| "invalid_plan_path")?;
    bounded(&dir, &name, crate::telemetry::workload::MAX_PLAN_BYTES).map_err(|issue| match issue {
        Issue::Limit => "plan_limit",
        Issue::Missing => "missing_plan",
        _ => "invalid_plan_file",
    })
}

pub(super) fn receipts(root: &Path) -> Result<BTreeMap<String, Vec<u8>>, Issue> {
    use crate::telemetry::workload::MAX_RECEIPT_BYTES;
    let dir = directory(&root.join("receipts"))?;
    let mut receipts = BTreeMap::new();
    for name in names(&dir, 256, ".json")? {
        let id = name
            .to_str()
            .map_err(|_| Issue::UnsafePath)?
            .trim_end_matches(".json");
        receipts.insert(id.to_owned(), bounded(&dir, &name, MAX_RECEIPT_BYTES)?);
    }
    Ok(receipts)
}

pub(super) fn reference(root: &Path, folder: &str, digest: &str) -> Result<Vec<u8>, Issue> {
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Issue::UnsafePath);
    }
    let name = CString::new(format!("{digest}.json")).map_err(|_| Issue::UnsafePath)?;
    bounded(&directory(&root.join(folder))?, &name, 1024 * 1024)
}

fn bounded(dir: &File, name: &CStr, limit: usize) -> Result<Vec<u8>, Issue> {
    let file = open(dir, name, 0)?;
    let metadata = file.metadata().map_err(|_| Issue::Unreadable)?;
    if !metadata.is_file() {
        return Err(Issue::UnsafePath);
    }
    if metadata.len() > limit as u64 {
        return Err(Issue::Limit);
    }
    let mut bytes = Vec::new();
    file.take(metadata.len() + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Issue::Unreadable)?;
    if bytes.len() as u64 != metadata.len() {
        return Err(Issue::Unreadable);
    }
    Ok(bytes)
}

fn directory(root: &Path) -> Result<File, Issue> {
    let mut dir =
        File::open(if root.is_absolute() { "/" } else { "." }).map_err(|_| Issue::Unreadable)?;
    for component in root.components() {
        match component {
            Component::CurDir | Component::RootDir => continue,
            Component::Normal(name) => {
                let name = CString::new(name.as_bytes()).map_err(|_| Issue::UnsafePath)?;
                dir = open(&dir, &name, libc::O_DIRECTORY)?;
            }
            _ => return Err(Issue::UnsafePath),
        }
    }
    Ok(dir)
}

fn open(parent: &File, name: &CStr, flags: i32) -> Result<File, Issue> {
    // Pin each component so a rename cannot redirect subsequent opens through a symlink.
    let flags = flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: The parent descriptor and NUL-terminated single component live through openat.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(match io::Error::last_os_error().raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => Issue::UnsafePath,
            Some(libc::ENOENT) => Issue::Missing,
            _ => Issue::Unreadable,
        });
    }
    // SAFETY: openat returned a new descriptor whose ownership passes to File.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn names(dir: &File, limit: usize, suffix: &str) -> Result<Vec<CString>, Issue> {
    let duplicate = dir.try_clone().map_err(|_| Issue::Unreadable)?;
    // SAFETY: fdopendir takes ownership of the duplicate only on success.
    let stream = unsafe { libc::fdopendir(duplicate.as_raw_fd()) };
    if stream.is_null() {
        return Err(Issue::Unreadable);
    }
    let _ = duplicate.into_raw_fd();
    let mut names = Vec::new();
    let result = loop {
        // SAFETY: errno is thread-local; readdir returns an entry valid until the next call.
        let entry = unsafe {
            #[cfg(target_os = "linux")]
            let errno = libc::__errno_location();
            #[cfg(target_os = "macos")]
            let errno = libc::__error();
            *errno = 0;
            let entry = libc::readdir(stream);
            if entry.is_null() {
                break if *errno == 0 {
                    Ok(names)
                } else {
                    Err(Issue::Unreadable)
                };
            }
            CStr::from_ptr((*entry).d_name.as_ptr())
        };
        if matches!(entry.to_bytes(), b"." | b"..") {
            continue;
        }
        if names.len() == limit {
            break Err(Issue::Limit);
        }
        let Some(stem) = entry.to_str().ok().and_then(|s| s.strip_suffix(suffix)) else {
            break Err(Issue::UnsafePath);
        };
        if !valid_id(stem) {
            break Err(Issue::UnsafePath);
        }
        names.push(entry.to_owned());
    };
    // SAFETY: This is the sole close of the successful fdopendir stream.
    unsafe { libc::closedir(stream) };
    result
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    const LAUNCH: &str = "11111111111111111111111111111111";
    const SCENARIO: &str = "22222222222222222222222222222222";

    #[test]
    fn verification_uses_original_bytes_including_the_lf_and_ignores_only_exact_copies() {
        let dir = package();
        let path = dir.path().join(format!("records/{LAUNCH}.jsonl"));
        let launch = line(LAUNCH, r#""launch":{}"#);
        let scenario = line(SCENARIO, r#""memory":{"scenario":{"number":1}}"#);
        let expected = originals(&[(&launch, LAUNCH), (&scenario, SCENARIO)]);
        fs::write(&path, format!("{scenario}{launch}{launch}")).unwrap();
        let evidence = read(dir.path(), &expected, LIMITS).unwrap();
        assert_eq!(
            evidence
                .lines
                .iter()
                .map(|line| line.record_id.as_str())
                .collect::<Vec<_>>(),
            [LAUNCH, SCENARIO]
        );
        assert_eq!(evidence.issues, BTreeSet::new());

        let without_lf = originals(&[(launch.trim_end(), LAUNCH), (&scenario, SCENARIO)]);
        let evidence = read(dir.path(), &without_lf, LIMITS).unwrap();
        assert_eq!(
            evidence.issues,
            BTreeSet::from([Issue::Digest, Issue::Orphan])
        );
        assert_eq!(evidence.lines[0].record_id, SCENARIO);

        let changed = launch.replace("\"launch\":{}", "\"launch\":{},\"future\":42");
        for rows in [format!("{launch}{changed}"), format!("{changed}{launch}")] {
            fs::write(&path, rows).unwrap();
            let evidence = read(dir.path(), &expected, LIMITS).unwrap();
            assert_eq!(
                evidence.issues,
                BTreeSet::from([Issue::Conflict, Issue::Missing])
            );
            assert!(evidence.lines.is_empty());
        }
    }

    #[test]
    fn partial_publication_preserves_orphans_without_granting_custody() {
        let dir = package();
        let path = dir.path().join(format!("records/{LAUNCH}.jsonl"));
        let scenario = line(SCENARIO, r#""memory":{"scenario":{"number":1}}"#);
        let launch = line(LAUNCH, r#""launch":{}"#);
        let expected = originals(&[(&launch, LAUNCH), (&scenario, SCENARIO)]);
        fs::write(&path, format!("{scenario}{}", launch.trim_end())).unwrap();
        let evidence = read(dir.path(), &expected, LIMITS).unwrap();
        assert_eq!(
            evidence.issues,
            BTreeSet::from([Issue::Torn, Issue::Missing, Issue::Orphan])
        );
        assert_eq!(evidence.lines[0].record_id, SCENARIO);

        fs::write(&path, format!("{scenario}PRIVATE_SENTINEL\n")).unwrap();
        let evidence = read(dir.path(), &BTreeMap::new(), LIMITS).unwrap();
        assert_eq!(
            evidence.issues,
            BTreeSet::from([Issue::Malformed, Issue::Unverified, Issue::Orphan])
        );
        assert!(evidence.lines.is_empty());
        assert_eq!(evidence.unverified[0].record_id, SCENARIO);
        assert_eq!(
            serde_json::to_string(&evidence.issues).unwrap(),
            r#"["malformed","unverified","orphan"]"#
        );
    }

    #[test]
    fn a_wrong_digest_is_rejected_before_decoding_the_record_payload() {
        let dir = package();
        let invalid = line(LAUNCH, r#""launch":42"#);
        let unrelated = line(SCENARIO, r#""memory":{}"#);
        fs::write(
            dir.path().join(format!("records/{LAUNCH}.jsonl")),
            format!("{invalid}{unrelated}"),
        )
        .unwrap();
        let expected = originals(&[(&invalid, LAUNCH), (&unrelated, SCENARIO)]);
        let evidence = read(dir.path(), &expected, LIMITS).unwrap();
        assert_eq!(
            evidence.issues,
            BTreeSet::from([Issue::Malformed, Issue::Unrelated])
        );
        assert!(evidence.lines.is_empty());

        let expected = originals(&[("different\n", LAUNCH), (&unrelated, SCENARIO)]);
        let evidence = read(dir.path(), &expected, LIMITS).unwrap();
        assert_eq!(
            evidence.issues,
            BTreeSet::from([Issue::Digest, Issue::Unrelated])
        );
        assert!(evidence.lines.is_empty());
    }

    #[test]
    fn limits_include_copies_and_framing() {
        let dir = package();
        let launch = line(LAUNCH, r#""launch":{}"#);
        let expected = originals(&[(&launch, LAUNCH)]);
        for day in [1, 2] {
            fs::write(
                dir.path().join(format!("records/{day:032x}.jsonl")),
                &launch,
            )
            .unwrap();
        }
        let size = launch.len();
        let exact = Limits {
            files: 2,
            lines: 2,
            file: size,
            line: size,
            total: 2 * size,
        };
        assert_eq!(read(dir.path(), &expected, exact).unwrap().lines.len(), 1);
        for limits in [
            Limits { files: 1, ..exact },
            Limits { lines: 1, ..exact },
            Limits {
                file: size - 1,
                ..exact
            },
            Limits {
                line: size - 1,
                ..exact
            },
            Limits {
                total: 2 * size - 1,
                ..exact
            },
        ] {
            assert_eq!(
                read(dir.path(), &expected, limits).err(),
                Some(Issue::Limit)
            );
        }
    }

    #[test]
    fn only_regular_files_inside_the_closed_directory_are_read() {
        let dir = package();
        let expected = BTreeMap::new();
        let outside = dir.path().join("PRIVATE_SENTINEL");
        fs::write(&outside, "not a record").unwrap();
        let alias = dir.path().join("alias");
        symlink(dir.path(), &alias).unwrap();
        assert_eq!(
            read(&alias, &expected, LIMITS).err(),
            Some(Issue::UnsafePath)
        );
        let path = dir.path().join(format!("records/{LAUNCH}.jsonl"));
        symlink(&outside, &path).unwrap();
        assert_eq!(read_plan(&path), Err("invalid_plan_file"));
        assert_eq!(
            read(dir.path(), &expected, LIMITS).err(),
            Some(Issue::UnsafePath)
        );
        let other = package();
        fs::write(other.path().join("records/PRIVATE_SENTINEL.jsonl"), "").unwrap();
        assert_eq!(
            read(other.path(), &expected, LIMITS).err(),
            Some(Issue::UnsafePath)
        );
    }

    fn package() -> tempfile::TempDir {
        let dir = tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        fs::create_dir(dir.path().join("records")).unwrap();
        dir
    }

    fn line(id: &str, body: &str) -> String {
        format!(
            r#"{{"recordId":"{id}","key":{{"deploymentId":"test","lifecycleGeneration":"1","engineStart":"1"}},{body}}}"#
        ) + "\n"
    }

    fn originals(rows: &[(&str, &str)]) -> BTreeMap<String, String> {
        rows.iter()
            .map(|(line, id)| (id.to_string(), hex::encode(Sha256::digest(line.as_bytes()))))
            .collect()
    }
}
