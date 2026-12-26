//! Telemetry record lines in the one record format: launch lines, memory lines and request
//! batches, appended one JSON line each to a file per UTC day under the telemetry directory, for
//! example `<dir>/records/2026-12-16.jsonl`.
//!
//! A line written again, such as a running engine's launch line repeated in each day file, keeps
//! its record identity, so a reader counts it once.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use dotcore_proto::dotcore::telemetry::record::v1::{RecordLine, record_line::Line};
use time::OffsetDateTime;

use super::{
    MalformedTelemetryLine, RECORD_FILE_EXTENSION, TelemetryReadError, TelemetryWriteError,
    append_line,
    reader::{for_each_line, record_files},
};

/// Folder of the record line day files under the telemetry directory.
pub(super) const RECORDS_CHILD: &str = "records";

/// One record line as read back, with the newest day file holding it.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedLine {
    pub line: RecordLine,

    /// UTC day, as `YYYY-MM-DD`, of the newest day file the line is in.
    pub last_day: String,
}

/// Record lines read from telemetry directories, in day order, each record identity once.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecordLines {
    pub lines: Vec<RecordedLine>,
    pub malformed: Vec<MalformedTelemetryLine>,
}

impl RecordLines {
    /// Reads every record line under the given directories. A line in several files counts once,
    /// at its first position, and names the newest day it was written in.
    pub fn read(directories: &[PathBuf]) -> Result<Self, TelemetryReadError> {
        Self::read_kept(directories, |_| Ok(true), RepeatedRecord::KeepFirst)
    }

    /// Reads only the launch and memory lines under the given directories, like [`Self::read`].
    /// Request batches are skipped without being decoded. Conflicting copies of a controlled
    /// launch or scenario make the folder read fail instead of providing ambiguous evidence.
    pub fn read_launches_and_memory(directories: &[PathBuf]) -> Result<Self, TelemetryReadError> {
        Self::read_kept(
            directories,
            launch_or_memory,
            RepeatedRecord::RejectControlledConflicts,
        )
    }

    /// Reads launches and memory for strict comparisons, preserving conflicting copies.
    pub fn read_evidence(directories: &[PathBuf]) -> Result<Self, TelemetryReadError> {
        Self::read_kept(directories, launch_or_memory, RepeatedRecord::KeepConflicts)
    }

    /// Includes router summaries in an ordinary comparison. The strict reader needs
    /// conflicting copies to remain visible even when they occur in different folders.
    pub fn read_serving_evidence(directories: &[PathBuf]) -> Result<Self, TelemetryReadError> {
        Self::read_kept(directories, |_| Ok(true), RepeatedRecord::KeepConflicts)
    }
    /// Reads launch and memory lines under one directory, preserving the first copy of each
    /// record. A day file that cannot be read is returned separately instead of failing the read.
    pub(super) fn read_launches_and_memory_skipping(
        directory: &Path,
    ) -> Result<(Self, Vec<UnreadDayFile>), TelemetryReadError> {
        let files = record_files(&directory.join(RECORDS_CHILD))?;
        Ok(Self::read_files(
            files,
            launch_or_memory,
            RepeatedRecord::KeepFirst,
        ))
    }

    /// Reads the lines `keep` selects from their raw JSON, decoding only those.
    fn read_kept(
        directories: &[PathBuf],
        keep: impl Fn(&[u8]) -> serde_json::Result<bool>,
        repeated: RepeatedRecord,
    ) -> Result<Self, TelemetryReadError> {
        let mut files = Vec::new();
        for directory in directories {
            if !directory.is_dir() {
                return Err(TelemetryReadError::MissingDirectory(directory.clone()));
            }
            files.extend(record_files(&directory.join(RECORDS_CHILD))?);
        }
        strict(Self::read_files(files, keep, repeated))
    }

    /// Reads the launch and memory lines of the given day files, like [`Self::read`]. A file
    /// that is removed while the read runs is skipped.
    pub(super) fn read_launches_and_memory_of(
        files: Vec<PathBuf>,
    ) -> Result<Self, TelemetryReadError> {
        strict(Self::read_files(
            files,
            launch_or_memory,
            RepeatedRecord::KeepFirst,
        ))
    }

    /// Reads the files in day order; a file that can't be read is left out and returned apart.
    fn read_files(
        mut files: Vec<PathBuf>,
        keep: impl Fn(&[u8]) -> serde_json::Result<bool>,
        repeated: RepeatedRecord,
    ) -> (Self, Vec<UnreadDayFile>) {
        // Day order across directories, so a repeated line's newest day is the last one seen.
        files.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
        let mut result = Self::default();
        let mut unread = Vec::new();
        let mut positions = BTreeMap::<String, usize>::new();
        let mut evidence_copies = BTreeMap::<String, Vec<usize>>::new();
        for path in files {
            let day = day_of_file(&path);
            let lines = &mut result.lines;
            let malformed = &mut result.malformed;
            let mut conflict = None;
            let read = for_each_line(&path, |number, raw| {
                if conflict.is_some() || raw.iter().all(u8::is_ascii_whitespace) {
                    return;
                }
                let line = match keep(raw).and_then(|kept| {
                    kept.then(|| serde_json::from_slice::<RecordLine>(raw))
                        .transpose()
                }) {
                    Ok(Some(line)) => line,
                    Ok(None) => return,
                    Err(error) => {
                        malformed.push(MalformedTelemetryLine {
                            path: path.clone(),
                            line: number,
                            message: error.to_string(),
                        });
                        return;
                    }
                };
                if repeated == RepeatedRecord::KeepConflicts {
                    let copies = evidence_copies.entry(line.record_id.clone()).or_default();
                    if let Some(index) = copies.iter().copied().find(|&i| lines[i].line == line) {
                        lines[index].last_day.clone_from(&day);
                        return;
                    }
                    copies.push(lines.len());
                    lines.push(RecordedLine {
                        line,
                        last_day: day.clone(),
                    });
                    return;
                }
                match positions.get(&line.record_id) {
                    Some(position) => {
                        let first = &mut lines[*position];
                        if repeated == RepeatedRecord::RejectControlledConflicts
                            && RecordCopy::of(&first.line, &line) == RecordCopy::ControlledConflict
                        {
                            conflict = Some(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "conflicting copies of controlled telemetry record {:?} at {}:{number}; reread using only the authoritative records",
                                    line.record_id,
                                    path.display(),
                                ),
                            ));
                        } else {
                            first.last_day.clone_from(&day);
                        }
                    }
                    None => {
                        positions.insert(line.record_id.clone(), lines.len());
                        lines.push(RecordedLine {
                            line,
                            last_day: day.clone(),
                        });
                    }
                }
            });
            if let Some(source) = conflict {
                unread.push(UnreadDayFile {
                    day,
                    error: TelemetryReadError::Io { path, source },
                });
                break;
            }
            match read {
                Ok(()) => {}
                // A day file pruned after it was listed has nothing left to read.
                Err(TelemetryReadError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => unread.push(UnreadDayFile { day, error }),
            }
        }
        (result, unread)
    }
}

/// A day file a read left out because it could not be read.
#[derive(Debug)]
pub(super) struct UnreadDayFile {
    /// UTC day, as `YYYY-MM-DD`, the file holds.
    pub(super) day: String,

    pub(super) error: TelemetryReadError,
}

/// Fails a read that left out a day file it couldn't read, with that file's error.
fn strict(
    (lines, unread): (RecordLines, Vec<UnreadDayFile>),
) -> Result<RecordLines, TelemetryReadError> {
    match unread.into_iter().next() {
        Some(unread) => Err(unread.error),
        None => Ok(lines),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepeatedRecord {
    KeepFirst,

    RejectControlledConflicts,
    KeepConflicts,
}

/// How a record compares with the first copy of its identity.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordCopy {
    Exact,

    UncontrolledConflict,

    ControlledConflict,
}

impl RecordCopy {
    /// Classifies a repeat without deciding how a reader handles conflicts.
    pub(crate) fn of(first: &RecordLine, repeated: &RecordLine) -> Self {
        if first == repeated {
            Self::Exact
        } else if controlled_payload(first) || controlled_payload(repeated) {
            Self::ControlledConflict
        } else {
            Self::UncontrolledConflict
        }
    }
}

fn controlled_payload(line: &RecordLine) -> bool {
    match &line.line {
        Some(Line::Launch(launch)) => launch
            .development
            .as_ref()
            .is_some_and(|run| run.controlled.is_some()),
        Some(Line::Memory(memory)) => memory.scenario.is_some(),
        Some(Line::Requests(_)) | None => false,
    }
}

fn launch_or_memory(line: &[u8]) -> serde_json::Result<bool> {
    serde_json::from_slice::<LineKind>(line)
        .map(|kind| kind.launch.is_some() || kind.memory.is_some())
}

/// The kind of a raw record line, from the field its line kind is written under; every other
/// field is skipped unread.
#[derive(serde::Deserialize)]
struct LineKind {
    launch: Option<serde::de::IgnoredAny>,
    memory: Option<serde::de::IgnoredAny>,
}

/// Returns the UTC day, as `YYYY-MM-DD`, a line written at `at` belongs to.
pub fn record_day(at: SystemTime) -> String {
    OffsetDateTime::from(at).date().to_string()
}

/// Returns the day file of `day` under the telemetry `directory`.
pub(super) fn record_path(directory: &Path, day: &str) -> PathBuf {
    directory
        .join(RECORDS_CHILD)
        .join(format!("{day}.{RECORD_FILE_EXTENSION}"))
}

/// Appends one record line to the day file of `day` and returns the file.
pub(super) fn append_record_line(
    directory: &Path,
    line: &RecordLine,
    day: &str,
) -> Result<PathBuf, TelemetryWriteError> {
    let path = record_path(directory, day);
    let encoded = serde_json::to_vec(line).map_err(TelemetryWriteError::Encode)?;
    append_line(&path, encoded)?;
    Ok(path)
}

fn day_of_file(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write as _};

    use dotcore_proto::dotcore::telemetry::record::v1::{
        ControlledDevelopmentRun, DevelopmentRun, DevelopmentScenario, LaunchKey, LaunchLine,
        MemoryLine, RequestBatch, record_line::Line,
    };

    use super::*;

    #[test]
    fn lines_repeated_across_days_and_folders_read_once_with_their_newest_day() {
        let first = crate::test_support::canonical_tempdir().expect("first directory");
        let second = crate::test_support::canonical_tempdir().expect("second directory");
        let launch = line("launch", Line::Launch(LaunchLine::default()));
        let memory = line("memory", Line::Memory(MemoryLine::default()));
        append_record_line(first.path(), &launch, "2026-12-15").expect("first day");
        append_record_line(first.path(), &memory, "2026-12-15").expect("memory");
        append_record_line(second.path(), &launch, "2026-12-16").expect("repeat");

        let read = RecordLines::read(&[first.path().to_path_buf(), second.path().to_path_buf()])
            .expect("lines read");

        assert_eq!(
            read.lines,
            vec![
                RecordedLine {
                    line: launch,
                    last_day: "2026-12-16".to_owned(),
                },
                RecordedLine {
                    line: memory,
                    last_day: "2026-12-15".to_owned(),
                },
            ]
        );
        assert_eq!(read.malformed, Vec::new());
    }

    #[test]
    fn a_damaged_line_is_reported_and_the_rest_still_read() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let launch = line("launch", Line::Launch(LaunchLine::default()));
        let path =
            append_record_line(directory.path(), &launch, "2026-12-16").expect("line appends");
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(b"{damaged\n{\"recordId\":\"cut"))
            .expect("damage appends");

        let read = RecordLines::read(&[directory.path().to_path_buf()]).expect("lines read");

        assert_eq!(read.lines.len(), 1);
        assert_eq!(read.lines[0].line, launch);
        assert_eq!(read.malformed.len(), 1);
        assert_eq!(read.malformed[0].line, 2);
    }

    #[test]
    fn a_launch_and_memory_read_skips_request_batches() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let launch = line("launch", Line::Launch(LaunchLine::default()));
        let memory = line("memory", Line::Memory(MemoryLine::default()));
        let requests = line("requests", Line::Requests(RequestBatch::default()));
        for line in [&memory, &launch, &requests] {
            append_record_line(directory.path(), line, "2026-12-16").expect("line appends");
        }
        let path = record_path(directory.path(), "2026-12-16");
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(b"{damaged\n"))
            .expect("damage appends");

        let read = RecordLines::read_launches_and_memory(&[directory.path().to_path_buf()])
            .expect("lines read");

        assert_eq!(
            read.lines,
            vec![
                RecordedLine {
                    line: memory,
                    last_day: "2026-12-16".to_owned(),
                },
                RecordedLine {
                    line: launch,
                    last_day: "2026-12-16".to_owned(),
                },
            ]
        );
        assert_eq!(
            read.malformed
                .iter()
                .map(|malformed| malformed.line)
                .collect::<Vec<_>>(),
            [4]
        );
    }

    #[test]
    fn identical_controlled_lines_keep_their_first_position_and_newest_day() {
        let first = crate::test_support::canonical_tempdir().expect("first directory");
        let copied = crate::test_support::canonical_tempdir().expect("copied directory");
        let launch = controlled_launch();
        let scenario = controlled_scenario();
        for row in [&launch, &scenario] {
            append_record_line(first.path(), row, "2026-12-15").expect("original line");
            append_record_line(copied.path(), row, "2026-12-16").expect("copied line");
        }
        let folders = [first.path().to_path_buf(), copied.path().to_path_buf()];

        let read = RecordLines::read_launches_and_memory(&folders).expect("identical copies read");

        assert_eq!(
            read.lines,
            vec![
                RecordedLine {
                    line: launch,
                    last_day: "2026-12-16".to_owned()
                },
                RecordedLine {
                    line: scenario,
                    last_day: "2026-12-16".to_owned()
                },
            ]
        );
        assert_eq!(read.malformed, Vec::new());
    }

    #[test]
    fn conflicting_controlled_copies_abort_the_folder_read_in_either_order() {
        let launch = controlled_launch();
        let legacy = line(&launch.record_id, Line::Launch(LaunchLine::default()));
        let scenario = controlled_scenario();
        let mut changed = scenario.clone();
        let Some(Line::Memory(memory)) = &mut changed.line else {
            panic!("scenario memory line")
        };
        memory.scenario.as_mut().expect("scenario").number = 2;
        for (original, conflicting) in [
            (&launch, &legacy),
            (&legacy, &launch),
            (&scenario, &changed),
        ] {
            let first = crate::test_support::canonical_tempdir().expect("first directory");
            let copied = crate::test_support::canonical_tempdir().expect("copied directory");
            append_record_line(first.path(), original, "2026-12-15").expect("original line");
            append_record_line(
                copied.path(),
                &line("unrelated", Line::Launch(LaunchLine::default())),
                "2026-12-16",
            )
            .expect("unrelated line");
            let path = append_record_line(copied.path(), conflicting, "2026-12-16")
                .expect("conflicting line");
            let folders = [first.path().to_path_buf(), copied.path().to_path_buf()];

            let error = RecordLines::read_launches_and_memory(&folders)
                .expect_err("no evidence on conflicting read");

            let TelemetryReadError::Io {
                path: reported_path,
                source,
            } = error
            else {
                panic!("{error:?}")
            };
            assert_eq!(reported_path, path);
            assert_eq!(source.kind(), std::io::ErrorKind::InvalidData);
            assert_eq!(
                source.to_string(),
                format!(
                    "conflicting copies of controlled telemetry record {:?} at {}:2; reread using only the authoritative records",
                    original.record_id,
                    path.display(),
                )
            );
        }
    }

    #[test]
    fn serving_reads_and_legacy_folder_repeats_keep_the_first_payload() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let folders = [directory.path().to_path_buf()];
        let original = line("legacy", Line::Memory(MemoryLine::default()));
        let repeated = line(
            "legacy",
            Line::Memory(MemoryLine {
                hour_since_ready: 2,
                ..MemoryLine::default()
            }),
        );
        append_record_line(directory.path(), &original, "2026-12-15").expect("original line");
        append_record_line(directory.path(), &repeated, "2026-12-16").expect("legacy repeat");
        let legacy = RecordLines::read_launches_and_memory(&folders).expect("legacy read");
        assert_eq!(
            legacy.lines,
            vec![RecordedLine {
                line: original,
                last_day: "2026-12-16".to_owned()
            }]
        );

        let controlled = controlled_launch();
        let conflicting = line(&controlled.record_id, Line::Launch(LaunchLine::default()));
        append_record_line(directory.path(), &controlled, "2026-12-15").expect("controlled line");
        append_record_line(directory.path(), &conflicting, "2026-12-16").expect("conflicting line");
        let (serving, unread) =
            RecordLines::read_launches_and_memory_skipping(directory.path()).expect("serving read");
        assert!(unread.is_empty());
        assert_eq!(
            serving.lines[1],
            RecordedLine {
                line: controlled,
                last_day: "2026-12-16".to_owned()
            }
        );
    }

    #[test]
    fn a_missing_directory_fails_and_an_empty_one_reads_nothing() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");

        assert_eq!(
            RecordLines::read(&[directory.path().to_path_buf()]).expect("empty directory reads"),
            RecordLines::default()
        );
        assert!(matches!(
            RecordLines::read(&[directory.path().join("absent")]),
            Err(TelemetryReadError::MissingDirectory(_))
        ));
    }

    #[test]
    fn a_line_belongs_to_the_utc_day_it_was_written() {
        let late = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_797_465_599);

        assert_eq!(record_day(late), "2026-12-16");
        assert_eq!(
            record_day(late + std::time::Duration::from_secs(1)),
            "2026-12-17"
        );
    }

    fn controlled_launch() -> RecordLine {
        line(
            "controlled-launch",
            Line::Launch(LaunchLine {
                development: Some(DevelopmentRun {
                    controlled: Some(ControlledDevelopmentRun::default()),
                    ..DevelopmentRun::default()
                }),
                ..LaunchLine::default()
            }),
        )
    }

    fn controlled_scenario() -> RecordLine {
        line(
            "controlled-scenario",
            Line::Memory(MemoryLine {
                scenario: Some(DevelopmentScenario {
                    number: 1,
                    ..DevelopmentScenario::default()
                }),
                ..MemoryLine::default()
            }),
        )
    }

    fn line(record_id: &str, line: Line) -> RecordLine {
        RecordLine {
            record_id: record_id.to_owned(),
            key: Some(LaunchKey {
                deployment_id: "deployment-1".to_owned(),
                lifecycle_generation: 2,
                engine_start: 1,
            }),
            line: Some(line),
        }
    }
}
