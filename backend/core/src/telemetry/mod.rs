//! Observability's local telemetry dataset: the record lines the hosting node writes for each
//! engine start, the request batches the site manager's router writes for the starts it serves,
//! and those development workload measurement writes, which the sizing fit reads back to fit
//! catalog sizing constants.
//!
//! Each line is appended as one JSON line to a per-day file under the telemetry directory, for
//! example `<dir>/records/2026-12-16.jsonl`. Recording is best-effort: a failed write is logged and
//! never fails the launch, measurement, or reconciliation that produced it. Writers only emit;
//! retention and reading stay inside this module. Only a running node's own site folder is
//! pruned, by age and size, and never the day files holding development measurements; any other
//! directory is only appended to and read.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use dotcore_domain::{real_time, timing::TelemetryTiming};
use dotcore_proto::dotcore::telemetry::record::v1::RecordLine;
use tracing::{debug, warn};

pub(crate) mod qualification;
mod reader;
mod records;
mod requests;
mod retention;
mod sampling;
pub mod workload;

pub use reader::{MalformedTelemetryLine, TelemetryReadError};
pub(crate) use records::RecordCopy;
pub use records::{RecordLines, RecordedLine, record_day};
pub(crate) use requests::{RequestLaunch, RequestRecords};
pub use retention::{PruneReport, RecordPruner, RetentionPolicy};
pub(crate) use sampling::{SamplingSlots, all_samples_on_time};

/// Environment variable selecting the telemetry directory; composition roots read it, this module never does.
pub const TELEMETRY_DIR: &str = "DOTCORE_TELEMETRY_DIR";

const SITE_TELEMETRY_CHILD: &str = "telemetry";
const RECORD_FILE_EXTENSION: &str = "jsonl";

/// Receives telemetry record lines and hands back the ones already written; implementations
/// never fail their caller on storage errors.
pub trait TelemetrySink: Send + Sync {
    /// Appends one record line to the file of UTC day `day`, best-effort.
    fn record_line(&self, line: &RecordLine, day: &str);

    /// Reads back every launch and memory line written so far; a line or file that can't be read
    /// is left out, and the newest day file left out is named.
    fn recorded_launches_and_memory(&self) -> ReadBackLines;

    /// The highest engine start number given out in each deployment's lifecycle generation, kept
    /// apart from the day files, so later starts number after it even when its lines were pruned,
    /// can't be read or were never written.
    fn start_floors(&self) -> BTreeMap<(String, u64), u64> {
        BTreeMap::new()
    }

    /// Reserves a fresh number at or above the requested minimum. A sink that cannot
    /// guarantee the reservation must not allow the launch to be published.
    fn reserve_start(&self, _: &str, _: u64, _: u64) -> Option<u64> {
        None
    }

    /// The pruner of this sink's directory; only a node's own site folder has one.
    fn record_pruner(&self) -> Option<RecordPruner> {
        None
    }
}

/// Launch and memory lines a sink read back.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReadBackLines {
    pub lines: Vec<RecordedLine>,

    /// UTC day, as `YYYY-MM-DD`, of the newest day file left out because it couldn't be read, so
    /// lines written that day or before may be missing.
    pub newest_unread_day: Option<String>,
}

impl From<Vec<RecordedLine>> for ReadBackLines {
    fn from(lines: Vec<RecordedLine>) -> Self {
        Self {
            lines,
            newest_unread_day: None,
        }
    }
}

/// Appends record lines to per-day JSON-lines files under one local telemetry directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileTelemetrySink {
    directory: PathBuf,
    retention: Option<RetentionPolicy>,
}

impl FileTelemetrySink {
    /// A sink over `directory` that is only appended to and read, never pruned.
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            retention: None,
        }
    }

    /// A sink over the telemetry directory of a running node. It is pruned only when
    /// `directory` is the telemetry folder of the node's own site folder `site_root`, never an
    /// explicitly chosen one that measurements write to or sizing reads.
    pub fn for_site(directory: PathBuf, site_root: &Path, timing: &TelemetryTiming) -> Self {
        let own = directory == site_root.join(SITE_TELEMETRY_CHILD);
        Self {
            directory,
            retention: own.then(|| RetentionPolicy::site(timing)),
        }
    }

    /// Appends one record line to the file of UTC day `day` and returns the file, reporting
    /// failures to the caller.
    pub fn append(&self, line: &RecordLine, day: &str) -> Result<PathBuf, TelemetryWriteError> {
        records::append_record_line(&self.directory, line, day)
    }
}

impl TelemetrySink for FileTelemetrySink {
    fn record_line(&self, line: &RecordLine, day: &str) {
        match self.append(line, day) {
            Ok(path) => debug!(
                event_kind = "telemetry_recorded",
                record_id = %line.record_id,
                path = %path.display(),
                "telemetry record line recorded"
            ),
            Err(error) => warn!(
                event_kind = "telemetry_record_failed",
                record_id = %line.record_id,
                error = %error,
                "telemetry record line was not recorded"
            ),
        }
    }

    fn recorded_launches_and_memory(&self) -> ReadBackLines {
        if !self.directory.is_dir() {
            return ReadBackLines::default();
        }
        match RecordLines::read_launches_and_memory_skipping(&self.directory) {
            Ok((read, unread)) => {
                for malformed in &read.malformed {
                    warn!(
                        event_kind = "telemetry_line_unreadable",
                        path = %malformed.path.display(),
                        line = malformed.line,
                        error = %malformed.message,
                        "telemetry record line could not be read back"
                    );
                }
                for unread in &unread {
                    warn!(
                        event_kind = "telemetry_file_unreadable",
                        day = %unread.day,
                        error = %unread.error,
                        "telemetry day file could not be read back; the others are read"
                    );
                }
                ReadBackLines {
                    lines: read.lines,
                    newest_unread_day: unread.into_iter().map(|unread| unread.day).max(),
                }
            }
            Err(error) => {
                warn!(
                    event_kind = "telemetry_lines_unreadable",
                    error = %error,
                    "telemetry record lines could not be read back"
                );
                ReadBackLines::default()
            }
        }
    }

    fn start_floors(&self) -> BTreeMap<(String, u64), u64> {
        retention::read_start_floors(&self.directory)
    }

    fn reserve_start(&self, deployment_id: &str, generation: u64, minimum: u64) -> Option<u64> {
        match retention::reserve_start(
            &self.directory,
            (deployment_id.to_owned(), generation),
            minimum,
        ) {
            Ok(start) => Some(start),
            Err(error) => {
                warn!(
                    event_kind = "telemetry_start_floor_unwritten",
                    deployment_id,
                    generation,
                    minimum,
                    error = %error,
                    "telemetry engine start number could not be reserved"
                );
                None
            }
        }
    }

    fn record_pruner(&self) -> Option<RecordPruner> {
        self.retention
            .map(|policy| RecordPruner::new(self.directory.clone(), policy))
    }
}

/// Failure to append one telemetry record.
#[derive(Debug, thiserror::Error)]
pub enum TelemetryWriteError {
    #[error("telemetry record could not be encoded")]
    Encode(#[source] serde_json::Error),

    #[error("telemetry file {path} could not be written")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Resolves the telemetry directory from an explicit value, else the site directory's `telemetry` child.
pub fn resolve_directory(explicit: Option<&Path>, site_root: Option<&Path>) -> Option<PathBuf> {
    match explicit.filter(|value| !value.as_os_str().is_empty()) {
        Some(value) => Some(value.to_path_buf()),
        None => site_root.map(|root| root.join(SITE_TELEMETRY_CHILD)),
    }
}

/// Returns a fresh unique record identity.
pub(crate) fn new_record_id() -> String {
    let mut bytes = [0_u8; 16];
    // A clock-derived id still dedupes correctly when entropy is unavailable.
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = real_time::wall_now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        bytes = nanos.to_le_bytes();
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Appends one encoded line to `path` as a single write, creating its folder.
fn append_line(path: &Path, mut line: Vec<u8>) -> Result<(), TelemetryWriteError> {
    line.push(b'\n');
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| TelemetryWriteError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    // One append-mode write per complete line keeps concurrent writers from interleaving.
    let written = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write(&line));
    match written {
        Ok(count) if count == line.len() => Ok(()),
        Ok(count) => Err(TelemetryWriteError::Io {
            path: path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::WriteZero,
                format!("short append of {count} of {} bytes", line.len()),
            ),
        }),
        Err(source) => Err(TelemetryWriteError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dotcore_proto::dotcore::telemetry::record::v1::{LaunchKey, LaunchLine, record_line::Line};

    use super::*;

    #[test]
    fn explicit_directory_wins_over_site_fallback() {
        let site = Path::new("/srv/site");

        assert_eq!(
            resolve_directory(Some(Path::new("/data/telemetry")), Some(site)),
            Some(PathBuf::from("/data/telemetry"))
        );
        assert_eq!(
            resolve_directory(None, Some(site)),
            Some(PathBuf::from("/srv/site/telemetry"))
        );
        assert_eq!(
            resolve_directory(Some(Path::new("")), Some(site)),
            Some(PathBuf::from("/srv/site/telemetry"))
        );
        assert_eq!(resolve_directory(None, None), None);
    }

    #[test]
    fn lines_land_in_their_day_file() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let sink = FileTelemetrySink::new(directory.path().to_path_buf());
        let line = launch_line("day-file");

        let path = sink.append(&line, "2026-09-25").expect("line appends");

        assert_eq!(
            path,
            directory.path().join("records").join("2026-09-25.jsonl")
        );
        let read = RecordLines::read(&[directory.path().to_path_buf()]).expect("lines read");
        assert_eq!(
            read.lines,
            vec![RecordedLine {
                line,
                last_day: "2026-09-25".to_owned(),
            }]
        );
    }

    #[test]
    fn concurrent_writers_produce_only_complete_lines() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let sink = Arc::new(FileTelemetrySink::new(directory.path().to_path_buf()));
        let writers = (0..8)
            .map(|writer| {
                let sink = Arc::clone(&sink);
                std::thread::spawn(move || {
                    for index in 0..50 {
                        sink.append(&launch_line(&format!("{writer}-{index}")), "2026-12-16")
                            .expect("line appends");
                    }
                })
            })
            .collect::<Vec<_>>();
        for writer in writers {
            writer.join().expect("writer finishes");
        }

        let read = RecordLines::read(&[directory.path().to_path_buf()]).expect("lines read");

        assert_eq!(read.lines.len(), 400);
        assert_eq!(read.malformed, Vec::new());
    }

    #[test]
    fn unwritable_directory_is_reported_without_panicking() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let blocker = directory.path().join("blocker");
        fs::write(&blocker, b"not a directory").expect("blocker file");
        let sink = FileTelemetrySink::new(blocker);

        assert!(matches!(
            sink.append(&launch_line("blocked"), "2026-12-16"),
            Err(TelemetryWriteError::Io { .. })
        ));
        sink.record_line(&RecordLine::default(), "2026-12-16");
        assert_eq!(
            sink.recorded_launches_and_memory(),
            ReadBackLines::default()
        );
    }

    #[test]
    fn an_unreadable_day_file_is_left_out_and_named_while_the_others_are_read() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let sink = FileTelemetrySink::new(directory.path().to_path_buf());
        let line = launch_line("kept");
        sink.append(&line, "2026-12-16").expect("line appends");
        // A folder where a day file should be can't be read as one.
        fs::create_dir(directory.path().join("records/2026-12-15.jsonl")).expect("unreadable day");

        assert_eq!(
            sink.recorded_launches_and_memory(),
            ReadBackLines {
                lines: vec![RecordedLine {
                    line,
                    last_day: "2026-12-16".to_owned(),
                }],
                newest_unread_day: Some("2026-12-15".to_owned()),
            }
        );
        assert!(
            matches!(
                RecordLines::read(&[directory.path().to_path_buf()]),
                Err(TelemetryReadError::Io { .. })
            ),
            "a sizing read still fails on it"
        );
    }

    #[test]
    fn a_start_number_kept_as_given_out_is_never_lowered() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let sink = FileTelemetrySink::new(directory.path().join("telemetry"));

        assert_eq!(sink.reserve_start("deployment-1", 7, 3), Some(3));
        assert_eq!(sink.reserve_start("deployment-1", 7, 2), Some(4));
        assert_eq!(sink.reserve_start("deployment-2", 1, 1), Some(1));

        assert_eq!(
            sink.start_floors(),
            BTreeMap::from([
                (("deployment-1".to_owned(), 7), 4),
                (("deployment-2".to_owned(), 1), 1),
            ])
        );
    }

    #[test]
    fn new_record_ids_are_unique() {
        let first = new_record_id();
        let second = new_record_id();

        assert_ne!(first, second);
        assert_eq!(first.len(), 32);
    }

    fn launch_line(record_id: &str) -> RecordLine {
        RecordLine {
            record_id: record_id.to_owned(),
            key: Some(LaunchKey {
                deployment_id: "deployment-1".to_owned(),
                lifecycle_generation: 7,
                engine_start: 1,
            }),
            line: Some(Line::Launch(LaunchLine::default())),
        }
    }
}
