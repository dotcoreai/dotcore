//! Bounds the record day files a node keeps: by age and by total size, oldest day first.
//!
//! Only the sink's own day files, recognized by their exact `YYYY-MM-DD.jsonl` name as plain files
//! in the records folder, are ever removed; anything else there, and every other folder of the
//! telemetry directory, is left alone. The newest day files, and the file of the current day, are
//! never removed, so a running engine's repeated launch line survives any size cap. Before a file
//! goes, the highest engine start number of each launch it holds is kept with the numbers launches
//! keep as they are given out, so later starts keep numbering after it, and an unreadable record
//! of those numbers stops the removal.
//!
//! The site's telemetry folder is also where `dotc dev` measurements land when no other folder is
//! chosen, and people keep that evidence. A day file holding a development launch line, or a
//! memory line of a development launch (which may sit in another day's file), is never removed
//! and its size does not count toward the cap. A file that can't be read well enough to tell is
//! kept and reported. Each file is scanned once per size and modification time.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use dotcore_domain::{clock::Clock, fs_sync, timing::TelemetryTiming};
use dotcore_proto::dotcore::telemetry::record::v1::{LaunchSource, record_line::Line};
use serde::{Deserialize, Serialize};
use time::{Date, OffsetDateTime};
use tracing::{info, warn};

use super::{RECORD_FILE_EXTENSION, records::RECORDS_CHILD};

/// Total size of the day files a node keeps, beyond which the oldest are removed.
const MAX_RECORD_BYTES: u64 = 200 * 1024 * 1024;

/// How many of the newest day files a pass never removes. Two cover the window between midnight
/// and the moment a running engine repeats its launch line in the new day's file.
const NEWEST_KEPT: usize = 2;

/// File of the telemetry directory holding the highest engine start number given out in each
/// deployment's lifecycle generation.
const START_FLOORS_FILE: &str = "start-floors.json";

/// Held while the start numbers file is read and replaced, so a launch keying and a pruning pass
/// never drop each other's number.
static START_FLOORS_WRITE: Mutex<()> = Mutex::new(());

/// Limits one pruner keeps day files within.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetentionPolicy {
    /// Time a day file is kept after its day ends.
    pub max_age: Duration,

    /// Total size of all day files, above which the oldest go.
    pub max_bytes: u64,

    /// Time between passes of a running pruner.
    pub pass_interval: Duration,
}

impl RetentionPolicy {
    /// The limits of a node's own site folder: the timing policy's retention and pass interval,
    /// and the size cap.
    pub fn site(timing: &TelemetryTiming) -> Self {
        Self {
            max_age: timing.record_retention,
            max_bytes: MAX_RECORD_BYTES,
            pass_interval: timing.record_prune_interval,
        }
    }
}

/// Removes day files of one telemetry directory that are over the limits. It exists only for a
/// running node's own site folder; a directory that development measurements write to or that
/// sizing reads is never given one.
#[derive(Clone, Debug)]
pub struct RecordPruner {
    directory: PathBuf,
    policy: RetentionPolicy,

    /// What each day file held when last scanned, by file name, reused while it is unchanged.
    scans: Arc<Mutex<BTreeMap<String, CachedScan>>>,
}

impl RecordPruner {
    pub(super) fn new(directory: PathBuf, policy: RetentionPolicy) -> Self {
        Self {
            directory,
            policy,
            scans: Arc::default(),
        }
    }

    /// A pruner over `directory` with `policy`, for tests of what keeps running engines recorded.
    #[cfg(test)]
    pub(crate) fn for_test(directory: PathBuf, policy: RetentionPolicy) -> Self {
        Self::new(directory, policy)
    }

    /// Prunes once at start and then at each pass interval, until the task is dropped. A failed
    /// removal is logged and retried by the next pass; recording never waits for it.
    pub async fn run(self, clock: Arc<dyn Clock>) {
        loop {
            let pruner = self.clone();
            let now = clock.wall_now();
            match tokio::task::spawn_blocking(move || pruner.prune(now)).await {
                Ok(report) => report.log(&self.directory),
                Err(error) => warn!(
                    event_kind = "telemetry_prune_failed",
                    error = %error,
                    "telemetry pruning pass did not finish"
                ),
            }
            clock.sleep(self.policy.pass_interval).await;
        }
    }

    /// Removes the day files over the limits as of `now`, and reports what it did.
    pub fn prune(&self, now: SystemTime) -> PruneReport {
        let records = self.directory.join(RECORDS_CHILD);
        let files = match day_files(&records) {
            Ok(files) => files,
            Err(error) => {
                return PruneReport {
                    failed: vec![format!("{}: {error}", records.display())],
                    ..PruneReport::default()
                };
            }
        };
        let mut files = files;
        let unreadable = self.mark_development(&mut files);
        let selection = select(&files, &self.policy, now);
        let mut report = PruneReport {
            over_cap: selection.over_cap,
            clock_suspect: selection.clock_suspect,
            unreadable,
            ..PruneReport::default()
        };
        if selection.remove.is_empty() {
            return report;
        }
        let doomed = selection
            .remove
            .iter()
            .map(|&index| &files[index])
            .collect::<Vec<_>>();
        if let Err(error) = keep_start_floors(&self.directory, &doomed) {
            report.failed.push(format!("start numbers: {error}"));
            return report;
        }
        for file in doomed {
            match fs::remove_file(&file.path) {
                Ok(()) => report.removed.push(file.name.clone()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    report.removed.push(file.name.clone());
                }
                Err(error) => report.failed.push(format!("{}: {error}", file.name)),
            }
        }
        report
    }

    /// Flags the files that hold development measurements and returns those that could not be
    /// read well enough to tell, which are flagged too.
    fn mark_development(&self, files: &mut [DayFile]) -> Vec<String> {
        let mut scans = self
            .scans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        scans.retain(|name, _| files.iter().any(|file| &file.name == name));
        let mut unreadable = Vec::new();
        for file in files.iter() {
            let current = (file.bytes, file.modified);
            let reusable = file.modified.is_some()
                && scans
                    .get(&file.name)
                    .is_some_and(|cached| cached.stamp == current);
            if !reusable {
                scans.insert(
                    file.name.clone(),
                    CachedScan {
                        stamp: current,
                        scan: scan_file(&file.path),
                    },
                );
            }
        }
        let launches = files
            .iter()
            .filter_map(|file| scans.get(&file.name)?.scan.as_ref().ok())
            .flat_map(|scan| scan.development_launches.iter().cloned())
            .collect::<BTreeSet<_>>();
        for file in files.iter_mut() {
            match &scans[&file.name].scan {
                Ok(scan) => {
                    file.development = !scan.development_launches.is_empty()
                        || scan.memory.iter().any(|key| launches.contains(key));
                }
                Err(reason) => {
                    file.development = true;
                    unreadable.push(format!("{}: {reason}", file.name));
                }
            }
        }
        unreadable
    }
}

/// What one pruning pass did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PruneReport {
    /// Names of the day files removed, oldest first.
    pub removed: Vec<String>,

    /// Files kept because they could not be read well enough to tell whether they hold
    /// development measurements, with the reason.
    pub unreadable: Vec<String>,

    /// Files that could not be removed, with the reason; the next pass tries them again.
    pub failed: Vec<String>,

    /// The files that must stay alone still exceed the size cap.
    pub over_cap: bool,

    /// Every file the age limit would remove looked expired only against the clock, with no
    /// other recent file to confirm it, so the age limit was not applied.
    pub clock_suspect: bool,
}

impl PruneReport {
    fn log(&self, directory: &Path) {
        if !self.removed.is_empty() {
            info!(
                event_kind = "telemetry_pruned",
                directory = %directory.display(),
                removed = ?self.removed,
                "telemetry day files removed over the retention limits"
            );
        }
        for failure in &self.failed {
            warn!(
                event_kind = "telemetry_prune_failed",
                directory = %directory.display(),
                error = %failure,
                "telemetry day file could not be removed, retried by the next pass"
            );
        }
        for file in &self.unreadable {
            warn!(
                event_kind = "telemetry_unreadable_kept",
                directory = %directory.display(),
                file = %file,
                "telemetry day file kept: it could not be read to tell whether it holds development measurements"
            );
        }
        if self.over_cap {
            warn!(
                event_kind = "telemetry_over_cap",
                directory = %directory.display(),
                "the newest telemetry day files exceed the size cap and are kept"
            );
        }
        if self.clock_suspect {
            warn!(
                event_kind = "telemetry_clock_suspect",
                directory = %directory.display(),
                "no recent telemetry day file confirms the clock, age limit skipped"
            );
        }
    }
}

/// Highest engine start number given out or removed in each deployment's lifecycle generation.
pub(super) fn read_start_floors(directory: &Path) -> BTreeMap<(String, u64), u64> {
    checked_start_floors(directory).unwrap_or_else(|error| {
        warn!(
            event_kind = "telemetry_start_floors_unreadable",
            directory = %directory.display(),
            error = %error,
            "telemetry start numbers could not be read"
        );
        BTreeMap::new()
    })
}

/// Like [`read_start_floors`], but a file that exists and can't be read or decoded is an error,
/// so a pass never replaces numbers it could not read.
fn checked_start_floors(directory: &Path) -> io::Result<BTreeMap<(String, u64), u64>> {
    let content = match fs::read(directory.join(START_FLOORS_FILE)) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let floors = serde_json::from_slice::<Vec<StartFloor>>(&content).map_err(io::Error::other)?;
    Ok(floors
        .into_iter()
        .map(|floor| {
            (
                (floor.deployment_id, floor.lifecycle_generation),
                floor.engine_start,
            )
        })
        .collect())
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StartFloor {
    deployment_id: String,
    lifecycle_generation: u64,
    engine_start: u64,
}

/// One day file of the records folder.
struct DayFile {
    date: Date,
    name: String,
    path: PathBuf,
    bytes: u64,
    modified: Option<SystemTime>,

    /// Holds development measurements, or can't be told not to: never removed, and not counted
    /// toward the size cap.
    development: bool,
}

/// What a day file's lines say about development measurements.
#[derive(Debug, Default)]
struct FileScan {
    /// Launch keys of its development launch lines.
    development_launches: BTreeSet<LaunchKeyOf>,

    /// Launch keys of its memory lines.
    memory: BTreeSet<LaunchKeyOf>,
}

type LaunchKeyOf = (String, u64, u64);

#[derive(Debug)]
struct CachedScan {
    /// Size and modification time the scan was made at.
    stamp: (u64, Option<SystemTime>),
    scan: Result<FileScan, String>,
}

/// Scans one day file; a file that can't be read in full gives the reason.
fn scan_file(path: &Path) -> Result<FileScan, String> {
    let read = super::RecordLines::read_launches_and_memory_of(vec![path.to_path_buf()])
        .map_err(|error| error.to_string())?;
    if !read.malformed.is_empty() {
        return Err(format!(
            "{} lines could not be decoded",
            read.malformed.len()
        ));
    }
    let mut scan = FileScan::default();
    for recorded in read.lines {
        let Some(key) = recorded.line.key else {
            continue;
        };
        let key = (
            key.deployment_id,
            key.lifecycle_generation,
            key.engine_start,
        );
        match recorded.line.line {
            Some(Line::Launch(launch))
                if launch.eligibility.is_some_and(|eligibility| {
                    eligibility.source == i32::from(LaunchSource::Development)
                }) =>
            {
                scan.development_launches.insert(key);
            }
            Some(Line::Memory(_)) => {
                scan.memory.insert(key);
            }
            _ => {}
        }
    }
    Ok(scan)
}

/// The files a pass removes, by index, and what it noticed on the way.
#[derive(Debug, Default, Eq, PartialEq)]
struct Selection {
    remove: Vec<usize>,
    over_cap: bool,
    clock_suspect: bool,
}

/// Lists the day files of `records`, oldest day first. A name that is not exactly a UTC day with
/// the record extension, and anything that is not a plain file (links included), is skipped.
fn day_files(records: &Path) -> io::Result<Vec<DayFile>> {
    let entries = match fs::read_dir(records) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        // The entry's own type and size, never a link's target.
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(date) = day_of_name(&name) else {
            continue;
        };
        files.push(DayFile {
            date,
            name,
            path: entry.path(),
            bytes: metadata.len(),
            modified: metadata.modified().ok(),
            development: false,
        });
    }
    files.sort_by_key(|file| file.date);
    Ok(files)
}

/// The UTC day a file name is exactly the day file name of.
fn day_of_name(name: &str) -> Option<Date> {
    let day = name.strip_suffix(&format!(".{RECORD_FILE_EXTENSION}"))?;
    let bytes = day.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        day.get(range)
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))?
            .parse()
            .ok()
    };
    let month = time::Month::try_from(u8::try_from(number(5..7)?).ok()?).ok()?;
    Date::from_calendar_date(
        i32::try_from(number(0..4)?).ok()?,
        month,
        u8::try_from(number(8..10)?).ok()?,
    )
    .ok()
}

/// Picks the files to remove: those whose day ended longer ago than the age limit, then the
/// oldest ones while the total is over the size cap.
fn select(files: &[DayFile], policy: &RetentionPolicy, now: SystemTime) -> Selection {
    let now_seconds = unix_seconds(now);
    let today = OffsetDateTime::from(now).date();
    let kept_from = files.len().saturating_sub(NEWEST_KEPT);
    let protected =
        |index: usize| index >= kept_from || files[index].date == today || files[index].development;
    let expired = |file: &DayFile| {
        file.date.next_day().is_some_and(|next| {
            let ended = next.midnight().assume_utc().unix_timestamp();
            now_seconds.saturating_sub(ended)
                >= i64::try_from(policy.max_age.as_secs()).unwrap_or(i64::MAX)
        })
    };
    let mut selection = Selection::default();
    let mut removed = vec![false; files.len()];

    // A wall clock that jumped forward would expire every file at once. The age limit applies
    // only when another file than the newest is recent, which a forward jump can't produce.
    let confirmed = files
        .iter()
        .take(files.len().saturating_sub(1))
        .any(|file| !expired(file));
    let expired_removable = files
        .iter()
        .enumerate()
        .filter(|&(index, file)| !protected(index) && expired(file))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if confirmed {
        for index in expired_removable {
            removed[index] = true;
        }
    } else if !expired_removable.is_empty() {
        selection.clock_suspect = true;
    }

    let mut total = files
        .iter()
        .zip(&removed)
        .filter(|(file, removed)| !**removed && !file.development)
        .map(|(file, _)| file.bytes)
        .sum::<u64>();
    for (index, file) in files.iter().enumerate() {
        if total <= policy.max_bytes {
            break;
        }
        if !removed[index] && !protected(index) {
            removed[index] = true;
            total -= file.bytes;
        }
    }
    selection.over_cap = total > policy.max_bytes;
    selection.remove = removed
        .iter()
        .enumerate()
        .filter(|(_, removed)| **removed)
        .map(|(index, _)| index)
        .collect();
    selection
}

fn unix_seconds(at: SystemTime) -> i64 {
    match at.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

/// Chooses and persists a fresh launch number under the same lock used by pruning.
/// Re-read the floor here because another recorder may have advanced it since discovery.
pub(super) fn reserve_start(directory: &Path, key: (String, u64), minimum: u64) -> io::Result<u64> {
    let _write = START_FLOORS_WRITE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut floors = checked_start_floors(directory)?;
    let floor = floors.entry(key).or_insert(0);
    let start = floor
        .checked_add(1)
        .ok_or_else(|| io::Error::other("engine start numbers exhausted"))?
        .max(minimum);
    *floor = start;
    write_start_floors(directory, floors)?;
    Ok(start)
}

/// Merges the highest start number of each launch in `doomed` into the start numbers file,
/// replacing it in one step.
fn keep_start_floors(directory: &Path, doomed: &[&DayFile]) -> io::Result<()> {
    let read = super::RecordLines::read_launches_and_memory_of(
        doomed.iter().map(|file| file.path.clone()).collect(),
    )
    .map_err(io::Error::other)?;
    let _write = START_FLOORS_WRITE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut floors = checked_start_floors(directory)?;
    for recorded in &read.lines {
        let (Some(key), Some(Line::Launch(_))) = (&recorded.line.key, &recorded.line.line) else {
            continue;
        };
        let floor = floors
            .entry((key.deployment_id.clone(), key.lifecycle_generation))
            .or_insert(0);
        *floor = (*floor).max(key.engine_start);
    }
    write_start_floors(directory, floors)
}

/// Replaces the start numbers file with `floors` in one step.
fn write_start_floors(directory: &Path, floors: BTreeMap<(String, u64), u64>) -> io::Result<()> {
    let encoded = serde_json::to_vec(
        &floors
            .into_iter()
            .map(
                |((deployment_id, lifecycle_generation), engine_start)| StartFloor {
                    deployment_id,
                    lifecycle_generation,
                    engine_start,
                },
            )
            .collect::<Vec<_>>(),
    )
    .map_err(io::Error::other)?;
    let target = directory.join(START_FLOORS_FILE);
    let staging = directory.join(format!("{START_FLOORS_FILE}.tmp"));
    fs::create_dir_all(directory)?;
    let mut file = fs::File::create(&staging)?;
    file.write_all(&encoded)?;
    fs_sync::sync(&file)?;
    fs::rename(&staging, &target)?;
    fs_sync::sync_directory(directory)?;
    if let Some(parent) = directory.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs_sync::sync_directory(parent)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
