use std::{fs, path::Path};

use dotcore_domain::{clock::VirtualClock, timing::Timing};
use dotcore_proto::dotcore::telemetry::record::v1::{
    Eligibility, LaunchKey, LaunchLine, LaunchSource, MemoryLine, RecordLine, record_line::Line,
};

use super::*;
use crate::telemetry::{FileTelemetrySink, TelemetrySink};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[test]
fn the_age_limit_removes_exactly_the_files_whose_day_ended_over_the_retention_ago() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    for day in [
        "2026-11-10",
        "2026-11-15",
        "2026-11-16",
        "2026-12-01",
        "2026-12-15",
        "2026-12-16",
    ] {
        write_day(directory.path(), day, 10);
    }
    let pruner = pruner(directory.path(), 30 * DAY, u64::MAX);
    let before = listing(directory.path());

    let report = pruner.prune(noon("2026-12-16"));

    assert_eq!(
        before,
        [
            "2026-11-10.jsonl",
            "2026-11-15.jsonl",
            "2026-11-16.jsonl",
            "2026-12-01.jsonl",
            "2026-12-15.jsonl",
            "2026-12-16.jsonl",
        ]
    );
    // 2026-11-15 ended 2026-11-16 00:00, exactly 30 days and 12 hours before the pass.
    assert_eq!(report.removed, ["2026-11-10.jsonl", "2026-11-15.jsonl"]);
    assert_eq!(
        listing(directory.path()),
        [
            "2026-11-16.jsonl",
            "2026-12-01.jsonl",
            "2026-12-15.jsonl",
            "2026-12-16.jsonl",
            "start-floors.json",
        ]
    );
    assert_eq!(report.failed, Vec::<String>::new());
}

#[test]
fn the_size_cap_removes_the_oldest_files_until_the_total_fits() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    for day in [
        "2026-12-12",
        "2026-12-13",
        "2026-12-14",
        "2026-12-15",
        "2026-12-16",
    ] {
        write_day(directory.path(), day, 100);
    }
    let pruner = pruner(directory.path(), 30 * DAY, 250);

    let report = pruner.prune(noon("2026-12-16"));

    assert_eq!(
        report.removed,
        ["2026-12-12.jsonl", "2026-12-13.jsonl", "2026-12-14.jsonl"]
    );
    assert!(!report.over_cap);
    assert_eq!(
        listing(directory.path()),
        ["2026-12-15.jsonl", "2026-12-16.jsonl", "start-floors.json"]
    );
}

#[test]
fn the_current_day_and_the_newest_files_stay_even_when_they_alone_exceed_the_cap() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    write_day(directory.path(), "2026-12-16", 1_000);
    let pruner = pruner(directory.path(), 30 * DAY, 10);

    let alone = pruner.prune(noon("2026-12-16"));

    assert_eq!(alone.removed, Vec::<String>::new());
    assert!(alone.over_cap);
    assert_eq!(listing(directory.path()), ["2026-12-16.jsonl"]);

    // Two newer days later, the big file is no longer among the newest and goes.
    write_day(directory.path(), "2026-12-17", 4);
    write_day(directory.path(), "2026-12-18", 4);
    let later = pruner.prune(noon("2026-12-18"));

    assert_eq!(later.removed, ["2026-12-16.jsonl"]);
    assert!(!later.over_cap);
    assert_eq!(
        listing(directory.path()),
        ["2026-12-17.jsonl", "2026-12-18.jsonl", "start-floors.json"]
    );
}

#[test]
fn only_exact_day_files_are_touched() {
    let site = crate::test_support::canonical_tempdir().expect("temporary directory");
    let telemetry = site.path().join("telemetry");
    let records = telemetry.join("records");
    for day in ["2026-01-01", "2026-12-15", "2026-12-16"] {
        write_day(&telemetry, day, 10);
    }
    let others = [
        "notes.jsonl",
        "2026-01-02.jsonl.bak",
        "2026-13-40.jsonl",
        "2026-1-3.jsonl",
        "2026-01-04.json",
        " 2026-01-05.jsonl",
    ];
    for name in others {
        fs::write(records.join(name), b"keep").expect("other file");
    }
    fs::create_dir(records.join("2026-01-06.jsonl")).expect("folder named like a day");
    let outside = site.path().join("outside.jsonl");
    fs::write(&outside, b"outside").expect("link target");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, records.join("2026-01-07.jsonl")).expect("link");
    // The older measurement folder and the telemetry folder's own files are never entered.
    let legacy = telemetry.join("workload-resources");
    fs::create_dir_all(&legacy).expect("legacy folder");
    fs::write(legacy.join("2026-01-01.jsonl"), b"measurement").expect("legacy file");
    let pruner = pruner(&telemetry, 30 * DAY, u64::MAX);

    let report = pruner.prune(noon("2026-12-16"));

    assert_eq!(report.removed, ["2026-01-01.jsonl"]);
    let mut expected = vec![
        "2026-01-06.jsonl".to_owned(),
        "2026-12-15.jsonl".to_owned(),
        "2026-12-16.jsonl".to_owned(),
    ];
    expected.extend(others.iter().map(|name| (*name).to_owned()));
    #[cfg(unix)]
    expected.push("2026-01-07.jsonl".to_owned());
    expected.sort();
    assert_eq!(
        names(&telemetry),
        ["records", "start-floors.json", "workload-resources"]
    );
    assert_eq!(names(&records), expected);
    assert_eq!(fs::read(&outside).expect("target"), b"outside");
    assert_eq!(
        fs::read(legacy.join("2026-01-01.jsonl")).expect("legacy"),
        b"measurement"
    );
}

#[test]
fn a_clock_that_jumps_forward_or_back_removes_no_recent_file() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let days = [
        "2026-12-10",
        "2026-12-11",
        "2026-12-12",
        "2026-12-14",
        "2026-12-15",
        "2026-12-16",
    ];
    for day in days {
        write_day(directory.path(), day, 10);
    }
    let pruner = pruner(directory.path(), 30 * DAY, u64::MAX);

    // A year ahead: every file looks expired and nothing recent confirms it.
    let forward = pruner.prune(noon("2027-12-16"));
    // Back before every file: none is old.
    let back = pruner.prune(noon("2026-01-01"));

    assert!(forward.clock_suspect);
    assert_eq!(forward.removed, Vec::<String>::new());
    assert_eq!(back.removed, Vec::<String>::new());
    assert_eq!(listing(directory.path()).len(), days.len());
}

#[test]
fn old_files_go_after_a_long_stop_once_a_second_recent_day_confirms_the_clock() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    for day in ["2026-09-01", "2026-10-05", "2026-12-16"] {
        write_day(directory.path(), day, 10);
    }
    let pruner = pruner(directory.path(), 30 * DAY, u64::MAX);

    let first = pruner.prune(noon("2026-12-16"));
    write_day(directory.path(), "2026-12-17", 10);
    let second = pruner.prune(noon("2026-12-17"));

    assert_eq!(first.removed, Vec::<String>::new());
    assert!(first.clock_suspect);
    assert_eq!(second.removed, ["2026-09-01.jsonl", "2026-10-05.jsonl"]);
    assert_eq!(
        listing(directory.path()),
        ["2026-12-16.jsonl", "2026-12-17.jsonl", "start-floors.json"]
    );
}

#[test]
fn a_failed_pass_removes_nothing_is_reported_and_the_next_pass_retries_while_recording_goes_on() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let sink = FileTelemetrySink::new(directory.path().to_path_buf());
    for day in ["2026-01-01", "2026-12-15", "2026-12-16"] {
        write_day(directory.path(), day, 10);
    }
    // A folder where the start numbers are staged makes the pass fail before any removal.
    fs::create_dir(directory.path().join("start-floors.json.tmp")).expect("blocker");
    let pruner = pruner(directory.path(), 30 * DAY, u64::MAX);

    let failed = pruner.prune(noon("2026-12-16"));
    sink.append(&launch_line("still-recording", 1), "2026-12-16")
        .expect("recording continues");
    fs::remove_dir(directory.path().join("start-floors.json.tmp")).expect("unblock");
    let retried = pruner.prune(noon("2026-12-16"));

    assert_eq!(failed.removed, Vec::<String>::new());
    assert_eq!(failed.failed.len(), 1, "{:?}", failed.failed);
    assert_eq!(retried.removed, ["2026-01-01.jsonl"]);
    assert_eq!(retried.failed, Vec::<String>::new());
}

#[test]
fn development_measurements_survive_the_age_limit_even_when_a_later_one_is_in_another_file() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let sink = FileTelemetrySink::new(directory.path().to_path_buf());
    let mixed_day = sink
        .append(&launch_line("ordinary-launch", 2), "2026-10-01")
        .expect("ordinary launch on a shared day");
    sink.append(&development_launch("dev-launch"), "2026-10-01")
        .expect("development launch");
    let mixed_records = fs::read(&mixed_day).expect("mixed day before pruning");
    sink.append(&memory_line("dev-memory", "dev-owner"), "2026-10-02")
        .expect("later development measurement");
    sink.append(&launch_line("deployment-launch", 1), "2026-10-03")
        .expect("deployment launch");
    sink.append(
        &memory_line("deployment-memory", "deployment-1"),
        "2026-10-04",
    )
    .expect("deployment memory");
    for day in ["2026-12-14", "2026-12-15", "2026-12-16"] {
        write_day(directory.path(), day, 10);
    }
    let pruner = pruner(directory.path(), 30 * DAY, u64::MAX);
    let before = listing(directory.path());

    let report = pruner.prune(noon("2026-12-16"));

    assert_eq!(
        fs::read(mixed_day).expect("mixed day after pruning"),
        mixed_records
    );
    assert_eq!(before.len(), 7);
    assert_eq!(report.removed, ["2026-10-03.jsonl", "2026-10-04.jsonl"]);
    assert_eq!(
        listing(directory.path()),
        [
            "2026-10-01.jsonl",
            "2026-10-02.jsonl",
            "2026-12-14.jsonl",
            "2026-12-15.jsonl",
            "2026-12-16.jsonl",
            "start-floors.json",
        ]
    );
}

#[test]
fn development_files_neither_go_to_the_size_cap_nor_count_toward_it() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let sink = FileTelemetrySink::new(directory.path().to_path_buf());
    sink.append(&development_launch("dev-launch"), "2026-12-01")
        .expect("development launch");
    sink.append(&memory_line("dev-memory", "dev-owner"), "2026-12-02")
        .expect("later development measurement");
    for day in ["2026-12-01", "2026-12-02"] {
        pad_day(directory.path(), day, 1_000);
    }
    for day in [
        "2026-12-03",
        "2026-12-04",
        "2026-12-05",
        "2026-12-06",
        "2026-12-07",
    ] {
        write_day(directory.path(), day, 100);
    }
    let pruner = pruner(directory.path(), 30 * DAY, 250);

    let report = pruner.prune(noon("2026-12-07"));

    assert_eq!(
        report.removed,
        ["2026-12-03.jsonl", "2026-12-04.jsonl", "2026-12-05.jsonl"]
    );
    assert!(!report.over_cap);
    assert_eq!(
        listing(directory.path()),
        [
            "2026-12-01.jsonl",
            "2026-12-02.jsonl",
            "2026-12-06.jsonl",
            "2026-12-07.jsonl",
            "start-floors.json",
        ]
    );
}

#[test]
fn a_file_that_cannot_be_read_well_enough_is_kept_and_reported() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    write_day(directory.path(), "2026-01-01", 10);
    let damaged = directory.path().join("records/2026-01-02.jsonl");
    fs::write(&damaged, b"{damaged\n").expect("damaged file");
    for day in ["2026-12-15", "2026-12-16"] {
        write_day(directory.path(), day, 10);
    }
    let pruner = pruner(directory.path(), 30 * DAY, u64::MAX);

    let report = pruner.prune(noon("2026-12-16"));

    assert_eq!(report.removed, ["2026-01-01.jsonl"]);
    assert_eq!(report.unreadable.len(), 1, "{:?}", report.unreadable);
    assert!(report.unreadable[0].starts_with("2026-01-02.jsonl"));
    assert_eq!(fs::read(&damaged).expect("kept"), b"{damaged\n");
}

#[test]
fn unreadable_start_numbers_stop_the_removal_and_stay_as_they_are() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    for day in ["2026-01-01", "2026-12-15", "2026-12-16"] {
        write_day(directory.path(), day, 10);
    }
    let floors = directory.path().join(START_FLOORS_FILE);
    fs::write(&floors, b"[{\"deploymentId\": cut").expect("damaged numbers");
    let pruner = pruner(directory.path(), 30 * DAY, u64::MAX);

    let report = pruner.prune(noon("2026-12-16"));

    assert_eq!(report.removed, Vec::<String>::new());
    assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
    assert_eq!(
        fs::read(&floors).expect("numbers"),
        b"[{\"deploymentId\": cut"
    );
    assert_eq!(
        listing(directory.path()),
        [
            "2026-01-01.jsonl",
            "2026-12-15.jsonl",
            "2026-12-16.jsonl",
            "start-floors.json"
        ]
    );
}

#[test]
fn start_numbers_of_removed_launches_keep_counting() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    let sink = FileTelemetrySink::new(directory.path().to_path_buf());
    sink.append(&launch_line("first", 1), "2026-01-01")
        .expect("line");
    sink.append(&launch_line("second", 4), "2026-01-01")
        .expect("line");
    write_day(directory.path(), "2026-12-15", 10);
    write_day(directory.path(), "2026-12-16", 10);
    let pruner = pruner(directory.path(), 30 * DAY, u64::MAX);

    let report = pruner.prune(noon("2026-12-16"));

    assert_eq!(report.removed, ["2026-01-01.jsonl"]);
    assert!(sink.recorded_launches_and_memory().lines.is_empty());
    assert_eq!(
        sink.start_floors(),
        BTreeMap::from([(("deployment-1".to_owned(), 7), 4)])
    );
}

#[test]
fn only_a_sink_over_the_nodes_own_site_folder_can_prune() {
    let site = Path::new("/srv/site");
    let timing = Timing::production().telemetry;

    let own = FileTelemetrySink::for_site(site.join("telemetry"), site, &timing);
    let explicit = FileTelemetrySink::for_site(PathBuf::from("/data/sizing"), site, &timing);
    let development = FileTelemetrySink::new(site.join("telemetry"));

    assert!(own.record_pruner().is_some());
    assert!(explicit.record_pruner().is_none());
    assert!(development.record_pruner().is_none());
}

#[tokio::test]
async fn a_running_pruner_prunes_at_start_and_at_each_pass_on_its_clock() {
    let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
    for day in ["2026-10-01", "2026-12-14", "2026-12-15", "2026-12-16"] {
        write_day(directory.path(), day, 10);
    }
    let clock = VirtualClock::starting_at(noon("2026-12-16"));
    let pruner = pruner(directory.path(), 30 * DAY, u64::MAX);
    let task = tokio::spawn(pruner.run(Arc::new(clock.clone())));

    clock.next_wake().await;
    let first = listing(directory.path());
    write_day(directory.path(), "2027-01-19", 10);
    write_day(directory.path(), "2027-01-20", 10);
    clock.advance(Duration::from_secs(35 * 24 * 60 * 60));
    clock.next_wake().await;
    let second = listing(directory.path());
    task.abort();

    assert_eq!(
        first,
        [
            "2026-12-14.jsonl",
            "2026-12-15.jsonl",
            "2026-12-16.jsonl",
            "start-floors.json"
        ]
    );
    // 2026-12-16 is now the oldest of the three kept by the age limit, 35 days on.
    assert_eq!(
        second,
        ["2027-01-19.jsonl", "2027-01-20.jsonl", "start-floors.json"]
    );
}

fn pruner(directory: &Path, max_age: Duration, max_bytes: u64) -> RecordPruner {
    RecordPruner::new(
        directory.to_path_buf(),
        RetentionPolicy {
            max_age,
            max_bytes,
            pass_interval: Duration::from_secs(60 * 60),
        },
    )
}

/// A day file of `bytes` bytes of complete (blank) lines, created with its folder.
fn write_day(directory: &Path, day: &str, bytes: usize) {
    let records = directory.join(RECORDS_CHILD);
    fs::create_dir_all(&records).expect("records folder");
    fs::write(
        records.join(format!("{day}.{RECORD_FILE_EXTENSION}")),
        vec![b'\n'; bytes],
    )
    .expect("day file");
}

/// The day files of a telemetry directory, and its start numbers file when present.
fn listing(directory: &Path) -> Vec<String> {
    let mut all = names(&directory.join(RECORDS_CHILD));
    if directory.join(START_FLOORS_FILE).exists() {
        all.push(START_FLOORS_FILE.to_owned());
    }
    all.sort();
    all
}

/// Names in `folder`, in order.
fn names(folder: &Path) -> Vec<String> {
    let mut names = fs::read_dir(folder)
        .expect("folder")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn noon(day: &str) -> SystemTime {
    let date = day_of_name(&format!("{day}.{RECORD_FILE_EXTENSION}")).expect("a day");
    SystemTime::from(date.midnight().assume_utc()) + Duration::from_secs(12 * 60 * 60)
}

fn launch_line(record_id: &str, engine_start: u64) -> RecordLine {
    RecordLine {
        record_id: record_id.to_owned(),
        key: Some(LaunchKey {
            deployment_id: "deployment-1".to_owned(),
            lifecycle_generation: 7,
            engine_start,
        }),
        line: Some(Line::Launch(LaunchLine::default())),
    }
}

fn development_launch(record_id: &str) -> RecordLine {
    RecordLine {
        record_id: record_id.to_owned(),
        key: Some(LaunchKey {
            deployment_id: "dev-owner".to_owned(),
            lifecycle_generation: 1,
            engine_start: 1,
        }),
        line: Some(Line::Launch(LaunchLine {
            eligibility: Some(Eligibility {
                source: LaunchSource::Development.into(),
                ..Eligibility::default()
            }),
            ..LaunchLine::default()
        })),
    }
}

/// A memory line of the launch of `deployment_id`'s first generation and start.
fn memory_line(record_id: &str, deployment_id: &str) -> RecordLine {
    RecordLine {
        record_id: record_id.to_owned(),
        key: Some(LaunchKey {
            deployment_id: deployment_id.to_owned(),
            lifecycle_generation: if deployment_id == "dev-owner" { 1 } else { 7 },
            engine_start: 1,
        }),
        line: Some(Line::Memory(MemoryLine::default())),
    }
}

/// Grows a day file by `bytes` blank lines, which readers ignore.
fn pad_day(directory: &Path, day: &str, bytes: usize) {
    use std::io::Write as _;
    fs::OpenOptions::new()
        .append(true)
        .open(directory.join(RECORDS_CHILD).join(format!("{day}.jsonl")))
        .and_then(|mut file| file.write_all(&vec![b'\n'; bytes]))
        .expect("padding");
}
