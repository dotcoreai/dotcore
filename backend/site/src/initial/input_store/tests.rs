use std::{
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::{Arc, Barrier, Mutex},
    time::{Duration, Instant},
};

use super::{
    DirectoryTransactionFileSystem, InitialSiteInputWriter, InitialSitePresence,
    InitialSiteWriteError, InitialSiteWriteOutcome, SITE_FILE, SiteInputLockError,
    SiteRepositoryError, StdDirectoryTransactionFileSystem, acquire_shared_site_lock, backup_path,
    reject_provisioned_worker_topology_change, try_acquire_exclusive_site_lock,
};
use crate::initial::{
    request::{InitialApplicationRuntime, InitialInferenceRuntime, InitialSiteRequest},
    validation::SiteInputBundleValidator,
};
use crate::test_support::initial_site_inputs;

#[test]
fn creates_only_validated_site_and_node_inputs() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");

    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&root, &initial_site_inputs())
        .expect("new site inputs");

    assert!(root.join("site.yaml").is_file());
    assert!(root.join("node.yaml").is_file());
    assert_eq!(
        directory_entries(&root),
        ["node.yaml", "site.yaml", "trust"]
    );
}

#[test]
fn simultaneous_site_roots_are_distinct_and_independently_owned() {
    let first = SiteRoot::new();
    let second = SiteRoot::new();
    let first_path = first.root.clone();
    let second_marker = second.root.join("retained");
    fs::write(&second_marker, b"second fixture").expect("second fixture marker");

    assert_ne!(first.root, second.root);
    drop(first);

    assert!(!first_path.exists());
    assert_eq!(
        fs::read(&second_marker).expect("retained second fixture marker"),
        b"second fixture"
    );
}

#[test]
fn if_missing_inspection_accepts_an_absent_parent_without_mutation() {
    let fixture = SiteRoot::new();
    let parent = fixture.root.join("missing-parent");
    let site_root = parent.join("site");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    assert!(matches!(
        writer
            .inspect_if_missing(&site_root)
            .expect("inspect site with missing parent"),
        InitialSitePresence::Missing
    ));
    assert!(!parent.exists());
    assert!(!PathBuf::from(format!("{}.lock", site_root.display())).exists());

    fs::create_dir(&parent).expect("create site parent");
    let backup = parent.join(".site.init-backup-site-0");
    fs::write(&backup, "recoverable").expect("create recovery backup");
    assert!(matches!(
        writer
            .inspect_if_missing(&site_root)
            .expect_err("recovery backup must be rejected"),
        InitialSiteWriteError::RecoverableBackup { path, .. } if path == backup
    ));
    assert_eq!(fs::read(&backup).expect("backup bytes"), b"recoverable");
    assert!(!site_root.exists());

    let not_directory = fixture.root.join("not-a-directory");
    fs::write(&not_directory, "unchanged").expect("create non-directory parent");
    assert!(matches!(
        writer
            .inspect_if_missing(&not_directory.join("site"))
            .expect_err("non-directory parent must be rejected"),
        InitialSiteWriteError::Storage(_)
    ));
    assert_eq!(
        fs::read(&not_directory).expect("non-directory bytes"),
        b"unchanged"
    );
}

#[test]
fn if_missing_inspection_is_read_only_and_rejects_invalid_or_running_sites() {
    let fixture = SiteRoot::new();
    let missing = fixture.root.join("missing-site");
    assert!(matches!(
        InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
            .inspect_if_missing(&missing)
            .expect("missing site inspection"),
        InitialSitePresence::Missing
    ));
    assert!(!missing.exists());
    assert!(!PathBuf::from(format!("{}.lock", missing.display())).exists());

    let valid = fixture.root.join("valid-site");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer
        .create(&valid, &initial_site_inputs())
        .expect("create valid site");
    let site_before = fs::read(valid.join("site.yaml")).expect("Site bytes");
    let node_before = fs::read(valid.join("node.yaml")).expect("node bytes");
    assert!(matches!(
        writer
            .inspect_if_missing(&valid)
            .expect("valid site inspection"),
        InitialSitePresence::Initialized
    ));
    assert_eq!(
        fs::read(valid.join("site.yaml")).expect("Site bytes after"),
        site_before
    );
    assert_eq!(
        fs::read(valid.join("node.yaml")).expect("node bytes after"),
        node_before
    );

    let running_lock = acquire_shared_site_lock(&valid, Duration::ZERO).expect("running site lock");
    assert!(matches!(
        writer.inspect_if_missing(&valid).expect_err("running site"),
        InitialSiteWriteError::SiteRunning
    ));
    drop(running_lock);

    let partial = fixture.root.join("partial-site");
    fs::create_dir(&partial).expect("partial site root");
    fs::write(partial.join("site.yaml"), &site_before).expect("partial site file");
    let partial_before = fs::read(partial.join("site.yaml")).expect("partial bytes");
    assert!(matches!(
        writer
            .inspect_if_missing(&partial)
            .expect_err("partial site"),
        InitialSiteWriteError::ExistingInputsInvalid(_)
    ));
    assert_eq!(
        fs::read(partial.join("site.yaml")).expect("partial bytes after"),
        partial_before
    );
    assert!(!PathBuf::from(format!("{}.lock", partial.display())).exists());
}

#[test]
fn first_initialization_preserves_existing_telemetry_and_refuses_replacement() {
    use std::os::unix::fs::MetadataExt;

    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let telemetry = root.join("telemetry");
    let day = telemetry.join("2026-12-23.jsonl");
    fs::create_dir_all(&telemetry).expect("telemetry directory");
    fs::write(&day, b"first measurement\n").expect("measurement");
    let identity = |path: &Path| fs::metadata(path).expect("metadata").ino();
    let before = (identity(&root), identity(&telemetry), identity(&day));
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    let inputs = initial_site_inputs();
    let request = InitialSiteRequest::new(
        [InitialInferenceRuntime::Simulated],
        [InitialApplicationRuntime::Simulated],
    );

    assert!(matches!(
        writer.inspect_if_missing(&root),
        Ok(InitialSitePresence::Missing)
    ));
    assert_eq!(directory_entries(&root), ["telemetry"]);
    assert!(!root.with_extension("lock").exists());
    assert!(matches!(
        writer.initialize(&root, &inputs, &request, false),
        Ok(InitialSiteWriteOutcome::Created(_))
    ));
    assert_eq!(
        directory_entries(&root),
        ["node.yaml", "site.yaml", "telemetry", "trust"]
    );
    assert_eq!(
        before,
        (identity(&root), identity(&telemetry), identity(&day))
    );
    assert_eq!(fs::read(&day).expect("measurement"), b"first measurement\n");
    let trust = manager_certificate(&root);
    assert!(matches!(
        writer.inspect_if_missing(&root),
        Ok(InitialSitePresence::Initialized)
    ));
    assert!(matches!(
        writer.initialize(&root, &inputs, &request, false),
        Ok(InitialSiteWriteOutcome::AlreadyInitialized(_))
    ));
    assert!(matches!(
        writer.initialize(&root, &inputs, &request, true),
        Err(InitialSiteWriteError::RetainedStateResetRequired)
    ));
    assert_eq!(manager_certificate(&root), trust);
}

#[test]
fn telemetry_name_does_not_make_symlinks_or_mixed_roots_initializable() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let telemetry = root.join("telemetry");
    let outside = fixture.root.join("outside");
    fs::create_dir(&root).expect("root");
    fs::create_dir(&outside).expect("unrelated directory");
    symlink(&outside, &telemetry).expect("telemetry symlink");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    assert!(writer.inspect_if_missing(&root).is_err());
    assert!(writer.create(&root, &initial_site_inputs()).is_err());
    assert_eq!(
        fs::read_link(&telemetry).expect("unchanged symlink"),
        outside
    );

    fs::remove_file(&telemetry).expect("remove fixture symlink");
    fs::create_dir(&telemetry).expect("telemetry directory");
    for name in ["worker.yaml", "node.yaml", ".unrecognized"] {
        let file = root.join(name);
        fs::write(&file, b"unrelated data").expect("mixed root");
        assert!(writer.inspect_if_missing(&root).is_err());
        assert!(writer.create(&root, &initial_site_inputs()).is_err());
        assert_eq!(
            fs::read(&file).expect("unchanged unrelated file"),
            b"unrelated data"
        );
        fs::remove_file(file).expect("remove fixture file");
    }
}

#[test]
fn interrupted_telemetry_initialization_keeps_evidence_and_retries_at_every_publication() {
    use crate::reset::transaction::{
        SiteResetIdentityError, SiteResetSession, SiteResetTransactionError,
    };

    for (name, after) in [
        ("trust", false),
        ("trust", true),
        ("node.yaml", false),
        ("node.yaml", true),
        ("site.yaml", false),
        ("site.yaml", true),
    ] {
        let fixture = SiteRoot::new();
        let root = fixture.root.join("site");
        let telemetry = root.join("telemetry");
        let day = telemetry.join("2026-12-23.jsonl");
        fs::create_dir_all(&telemetry).expect("telemetry directory");
        fs::write(&day, b"first measurement\n").expect("measurement");
        let inputs = initial_site_inputs();
        let request = InitialSiteRequest::new(
            [InitialInferenceRuntime::Simulated],
            [InitialApplicationRuntime::Simulated],
        );
        let writer = writer_with_failure(FailurePoint::InterruptPublication { name, after });
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            writer.initialize(&root, &inputs, &request, false)
        }));
        assert!(
            stopped.is_err(),
            "expected interruption at {name}, after={after}"
        );
        let committed = name == "site.yaml" && after;
        assert_eq!(root.join("site.yaml").exists(), committed);
        assert!(!committed || root.join("node.yaml").is_file());
        let trust = committed.then(|| manager_certificate(&root));

        let cleanups = crate::test_support::site_runtime_cleanups();
        for result in [0, 1, 2].into_iter().map(|kind| match kind {
            0 => SiteResetSession::begin(&root, Arc::clone(&cleanups)),
            1 => SiteResetSession::begin_unidentified(&root, Arc::clone(&cleanups)),
            _ => SiteResetSession::begin_unidentified_site(&root, Arc::clone(&cleanups)),
        }) {
            if committed {
                drop(result.expect("committed site can be reset or deleted"));
            } else {
                assert!(matches!(
                    result,
                    Err(SiteResetTransactionError::ExistingSiteIdentity(
                        SiteResetIdentityError::InitializationIncomplete
                    ))
                ));
            }
        }
        assert_eq!(
            fs::read(&day).expect("telemetry retained"),
            b"first measurement\n"
        );

        let retry = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
        let inspection = retry
            .inspect_if_missing(&root)
            .expect("read-only inspection after interruption");
        assert_eq!(
            matches!(inspection, InitialSitePresence::Initialized),
            committed
        );
        let outcome = retry
            .initialize(&root, &inputs, &request, false)
            .expect("retry incomplete publication");
        assert_eq!(
            matches!(outcome, InitialSiteWriteOutcome::AlreadyInitialized(_)),
            committed
        );
        if let Some(trust) = trust {
            assert_eq!(manager_certificate(&root), trust);
        }
        assert_eq!(
            fs::read(&day).expect("telemetry retained"),
            b"first measurement\n"
        );
        assert_eq!(
            directory_entries(&root),
            ["node.yaml", "site.yaml", "telemetry", "trust"]
        );
    }
}

#[test]
fn retry_refuses_nested_trust_additions_or_in_place_node_edits() {
    use std::os::unix::fs::MetadataExt;

    for nested in [true, false] {
        let fixture = SiteRoot::new();
        let root = fixture.root.join("site");
        let telemetry = root.join("telemetry");
        fs::create_dir_all(&telemetry).expect("telemetry directory");
        let day = telemetry.join("2026-12-23.jsonl");
        fs::write(&day, b"measurement\n").expect("measurement");
        let inputs = initial_site_inputs();
        let writer = writer_with_failure(FailurePoint::InterruptPublication {
            name: "node.yaml",
            after: true,
        });
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            writer.create(&root, &inputs)
        }));
        assert!(
            stopped.is_err(),
            "publish node input before the interruption"
        );
        let certificate = manager_certificate(&root);
        let pending = root.join(".initial-site-publication");
        let before = directory_entries(&pending);

        let (changed, bytes) = if nested {
            let path = root.join("trust").join("worker-pins").join("operator-note");
            let bytes = b"must not disappear during recovery".to_vec();
            fs::write(&path, &bytes).expect("new nested file");
            (path, bytes)
        } else {
            let path = root.join("node.yaml");
            let previous = fs::metadata(&path).expect("published node metadata");
            let mut bytes = fs::read(&path).expect("published node bytes");
            bytes[0] = b'#';
            fs::write(&path, &bytes).expect("rewrite node input in place");
            fs::File::options()
                .write(true)
                .open(&path)
                .expect("open modified node")
                .set_modified(previous.modified().expect("mtime"))
                .expect("restore node mtime");
            let modified = fs::metadata(&path).expect("modified node metadata");
            assert_eq!(modified.ino(), previous.ino());
            assert_eq!(modified.modified().unwrap(), previous.modified().unwrap());
            (path, bytes)
        };

        let retry = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
        assert!(matches!(
            retry.create(&root, &inputs),
            Err(InitialSiteWriteError::PublicationConflict { .. })
        ));
        assert_eq!(fs::read(changed).expect("retained change"), bytes);
        assert_eq!(manager_certificate(&root), certificate);
        assert_eq!(directory_entries(&pending), before);
        assert!(!root.join("site.yaml").exists());
        assert_eq!(
            fs::read(day).expect("retained measurement"),
            b"measurement\n"
        );
    }
}

#[test]
fn trailing_slash_uses_the_same_sibling_site_lock_for_writes_and_inspection() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let alias = root.join("");
    assert_ne!(root.as_os_str(), alias.as_os_str());
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer
        .create(&root, &initial_site_inputs())
        .expect("initialize site");

    let running = acquire_shared_site_lock(&root, Duration::ZERO).expect("running site lock");
    assert!(
        try_acquire_exclusive_site_lock(&alias)
            .expect("probe writer lock")
            .is_none()
    );
    assert!(matches!(
        writer.inspect_if_missing(&alias),
        Err(InitialSiteWriteError::SiteRunning)
    ));
    drop(running);

    let writer_lock = try_acquire_exclusive_site_lock(&alias)
        .expect("acquire writer lock")
        .expect("lock is free");
    assert!(
        matches!(acquire_shared_site_lock(&root, Duration::ZERO), Err(SiteInputLockError::Held { path, .. }) if path == fixture.root.join("site.lock"))
    );
    drop(writer_lock);
    assert!(matches!(
        writer.inspect_if_missing(&alias),
        Ok(InitialSitePresence::Initialized)
    ));
    assert_eq!(
        directory_entries(&root),
        ["node.yaml", "site.yaml", "trust"]
    );
}

#[test]
fn stale_staging_names_do_not_block_preparation_or_receipt_retirement() {
    for before_commit in [false, true] {
        let fixture = SiteRoot::new();
        let root = fixture.root.join("site");
        fs::create_dir_all(root.join("telemetry")).expect("telemetry directory");
        let inputs = initial_site_inputs();
        if before_commit {
            let interrupted = writer_with_failure(FailurePoint::InterruptPublication {
                name: "site.yaml",
                after: false,
            });
            let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                interrupted.create(&root, &inputs)
            }));
            assert!(stopped.is_err());
        }

        let writer = writer_with_failure(FailurePoint::StaleStagingNames);
        writer
            .create(&root, &inputs)
            .expect("pick exclusive names past stale directories");
        let siblings = fs::read_dir(&fixture.root).expect("fixture contents");
        let mut stale = Vec::new();
        for entry in siblings {
            let path = entry.expect("fixture entry").path();
            if is_staging_path(&path) {
                stale.push(fs::read(path.join("marker")).expect("stale directory remains intact"));
            }
        }
        stale.sort();
        let mut expected = vec![b"preparation".to_vec(), b"retirement".to_vec()];
        if before_commit {
            expected.push(b"retirement".to_vec());
        }
        assert_eq!(stale, expected);
        assert_eq!(
            directory_entries(&root),
            ["node.yaml", "site.yaml", "telemetry", "trust"]
        );
    }
}

#[test]
fn a_nested_addition_during_rollback_retirement_is_not_swept() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    fs::create_dir_all(root.join("telemetry")).expect("telemetry directory");
    let inputs = initial_site_inputs();
    let interrupted = writer_with_failure(FailurePoint::InterruptPublication {
        name: "site.yaml",
        after: false,
    });
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        interrupted.create(&root, &inputs)
    }));
    assert!(stopped.is_err());

    let writer = writer_with_failure(FailurePoint::AddEntryOnRetirement);
    let Err(InitialSiteWriteError::PublicationConflict { path }) = writer.create(&root, &inputs)
    else {
        panic!("an unexpected retirement entry must stop initialization");
    };
    assert!(is_staging_path(&path));
    assert_eq!(
        fs::read(path).expect("preserved retirement entry"),
        b"new entry during retirement"
    );
    assert_eq!(directory_entries(&root), ["telemetry"]);
}

#[test]
fn a_concurrent_append_and_unrelated_node_input_survive_failed_publication() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let telemetry = root.join("telemetry");
    let day = telemetry.join("2026-12-23.jsonl");
    fs::create_dir_all(&telemetry).expect("telemetry directory");
    fs::write(&day, b"first measurement\n").expect("measurement");
    let inputs = initial_site_inputs();
    let writer = writer_with_failure(FailurePoint::AppendAndConflict);

    assert!(writer.create(&root, &inputs).is_err());
    let retry = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    assert!(retry.create(&root, &inputs).is_err());
    assert_eq!(
        fs::read(&day).expect("both records"),
        b"first measurement\nsecond measurement\n"
    );
    assert_eq!(
        fs::read(root.join("node.yaml")).expect("foreign node input"),
        b"unrelated contents"
    );
    assert!(!root.join("site.yaml").exists());

    fs::remove_file(root.join("node.yaml")).expect("remove fixture conflict");
    let trust = root.join("trust");
    let quarantined = fixture.root.join("original-trust");
    fs::rename(&trust, &quarantined).expect("keep the published trust inode alive");
    fs::create_dir(&trust).expect("unrelated trust directory");
    fs::write(trust.join("marker"), b"unrelated contents").expect("unrelated file");
    assert!(retry.create(&root, &inputs).is_err());
    assert_eq!(
        fs::read(trust.join("marker")).expect("foreign trust data"),
        b"unrelated contents"
    );
    fs::remove_dir_all(&trust).expect("remove unrelated fixture directory");
    fs::rename(quarantined, trust).expect("restore the published trust inode");
    retry
        .create(&root, &inputs)
        .expect("roll back owned trust and retry");
    assert_eq!(
        fs::read(&day).expect("both records after retry"),
        b"first measurement\nsecond measurement\n"
    );
    assert_eq!(
        directory_entries(&root),
        ["node.yaml", "site.yaml", "telemetry", "trust"]
    );
}
#[test]
fn an_empty_site_folder_is_initialized_as_a_new_site() {
    let fixture = SiteRoot::new();
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    let request = InitialSiteRequest::new(
        [InitialInferenceRuntime::Simulated],
        [InitialApplicationRuntime::Simulated],
    );

    let inspected = fixture.root.join("inspected");
    fs::create_dir(&inspected).expect("empty inspected folder");
    assert!(matches!(
        writer
            .inspect_if_missing(&inspected)
            .expect("inspect empty folder"),
        InitialSitePresence::Missing
    ));
    assert_eq!(directory_entries(&inspected), Vec::<String>::new());

    let initialized = fixture.root.join("initialized");
    fs::create_dir(&initialized).expect("empty initialized folder");
    let publication = writer
        .initialize(&initialized, &initial_site_inputs(), &request, false)
        .expect("initialize empty folder");
    assert!(matches!(publication, InitialSiteWriteOutcome::Created(_)));
    assert!(
        super::try_acquire_exclusive_manager_site_lock(&initialized)
            .expect("competing administrator")
            .is_none()
    );
    drop(publication);
    assert!(
        super::try_acquire_exclusive_manager_site_lock(&initialized)
            .expect("setup finished")
            .is_some()
    );
    assert_eq!(
        directory_entries(&initialized),
        ["node.yaml", "site.yaml", "trust"]
    );

    let created = fixture.root.join("created");
    fs::create_dir(&created).expect("empty created folder");
    writer
        .create(&created, &initial_site_inputs())
        .expect("create in empty folder");
    assert_eq!(
        directory_entries(&created),
        ["node.yaml", "site.yaml", "trust"]
    );
}

#[test]
fn a_site_folder_with_any_entry_is_not_treated_as_empty() {
    let fixture = SiteRoot::new();
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    let root = fixture.root.join("site");
    fs::create_dir(&root).expect("site folder");
    fs::write(root.join(".hidden"), "kept").expect("hidden entry");

    assert!(matches!(
        writer
            .inspect_if_missing(&root)
            .expect_err("non-empty inspection"),
        InitialSiteWriteError::ExistingInputsInvalid(_)
    ));
    assert!(matches!(
        writer
            .create(&root, &initial_site_inputs())
            .expect_err("non-empty creation"),
        InitialSiteWriteError::TargetExists
    ));
    assert_eq!(directory_entries(&root), [".hidden"]);
    assert_eq!(
        fs::read_to_string(root.join(".hidden")).expect("hidden entry"),
        "kept"
    );
}

#[test]
fn clean_create_creates_missing_parents_through_symlinked_ancestors_and_rejects_symlink_locks() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("missing-parent/site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&root, &initial_site_inputs())
        .expect("create with missing parent");
    assert!(root.join(SITE_FILE).is_file());

    let external = fixture.root.join("external");
    fs::create_dir(&external).expect("external directory");
    let linked_parent = fixture.root.join("linked-parent");
    symlink(&external, &linked_parent).expect("symlink ancestor");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&linked_parent.join("site"), &initial_site_inputs())
        .expect("create through symlinked ancestor");
    assert!(external.join("site").join(SITE_FILE).is_file());

    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&linked_parent.join("missing/site"), &initial_site_inputs())
        .expect("create missing folders below a symlinked ancestor");
    assert!(external.join("missing/site").join(SITE_FILE).is_file());

    let shared_root = linked_parent.join("shared/site");
    drop(
        acquire_shared_site_lock(&shared_root, Duration::ZERO)
            .expect_err("shared lock never creates a missing parent"),
    );
    fs::create_dir(external.join("shared")).expect("shared parent");
    drop(
        acquire_shared_site_lock(&shared_root, Duration::ZERO)
            .expect("shared lock through symlinked ancestor"),
    );

    let dangling_parent = fixture.root.join("dangling-parent");
    symlink(fixture.root.join("nowhere"), &dangling_parent).expect("dangling symlink ancestor");
    let dangling_error = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&dangling_parent.join("site"), &initial_site_inputs())
        .expect_err("dangling symlink ancestor refusal");
    assert!(matches!(dangling_error, InitialSiteWriteError::Lock(_)));
    assert!(!fixture.root.join("nowhere").exists());

    let lock_target = fixture.root.join("lock-target");
    fs::write(&lock_target, "unchanged").expect("lock target");
    let lock_site = fixture.root.join("locked-site");
    symlink(
        &lock_target,
        PathBuf::from(format!("{}.lock", lock_site.display())),
    )
    .expect("symlink lock");
    let lock_error = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&lock_site, &initial_site_inputs())
        .expect_err("symlink lock refusal");
    assert!(matches!(lock_error, InitialSiteWriteError::Lock(_)));
    assert_eq!(
        fs::read_to_string(lock_target).expect("lock target"),
        "unchanged"
    );
}

#[test]
fn concurrent_matching_initializations_are_one_idempotent_transaction() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = Arc::new(InitialSiteInputWriter::new(
        SiteInputBundleValidator::for_test(),
    ));
    let barrier = Arc::new(Barrier::new(2));
    let mut threads = Vec::new();
    for _ in 0..2 {
        let writer = Arc::clone(&writer);
        let barrier = Arc::clone(&barrier);
        let root = root.clone();
        threads.push(std::thread::spawn(move || {
            let request = InitialSiteRequest::new(
                [InitialInferenceRuntime::Simulated],
                [InitialApplicationRuntime::Simulated],
            );
            let inputs = initial_site_inputs();
            barrier.wait();
            writer
                .initialize(&root, &inputs, &request, false)
                .map(|outcome| match outcome {
                    InitialSiteWriteOutcome::Created(_) => true,
                    InitialSiteWriteOutcome::AlreadyInitialized(_) => false,
                    InitialSiteWriteOutcome::Replaced => panic!("unexpected replacement"),
                })
        }));
    }
    let outcomes = threads
        .into_iter()
        .map(|thread| {
            thread
                .join()
                .expect("initialization thread")
                .expect("transaction")
        })
        .collect::<Vec<_>>();
    assert_eq!(outcomes.iter().filter(|created| **created).count(), 1);
    assert_eq!(
        directory_entries(&root),
        ["node.yaml", "site.yaml", "trust"]
    );
}

#[test]
fn matching_initialization_preserves_the_hugging_face_token_but_replacement_refuses_it() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let inputs = initial_site_inputs();
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer.create(&root, &inputs).unwrap();
    let request = InitialSiteRequest::new(
        [InitialInferenceRuntime::Simulated],
        [InitialApplicationRuntime::Simulated],
    );
    let path = root.join(SITE_FILE);
    let repository = crate::repository::SiteRepository::load(
        &path,
        crate::test_support::site_declaration_rules(),
    )
    .unwrap();
    repository
        .update_hugging_face_token(Some("PRIVATE-hub".into()))
        .unwrap();
    let site = repository.snapshot().unwrap();

    assert!(matches!(
        writer.initialize(&root, &inputs, &request, false).unwrap(),
        InitialSiteWriteOutcome::AlreadyInitialized(_)
    ));
    assert!(matches!(
        writer.initialize(&root, &inputs, &request, true),
        Err(InitialSiteWriteError::RetainedStateResetRequired)
    ));
    assert!(matches!(
        writer.replace(&root, &inputs),
        Err(InitialSiteWriteError::DeploymentDeclarations)
    ));
    assert_eq!(crate::validation::decode_site(&path).unwrap(), site);
}

#[test]
fn matching_initialization_preserves_api_keys_but_replacement_refuses_them() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let inputs = initial_site_inputs();
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer.create(&root, &inputs).expect("initial site");
    let request = InitialSiteRequest::new(
        [InitialInferenceRuntime::Simulated],
        [InitialApplicationRuntime::Simulated],
    );
    let path = root.join(SITE_FILE);
    let original = fs::read_to_string(&path).unwrap();
    for revoked in ["", "    revokedAt: {seconds: 1767312000, nanos: 0}\n"] {
        let declared = format!(
            "{original}apiKeys:\n- key:\n    apiKeyId: key-test\n    name: Test\n    ownerUserId: user-test\n    createdAt: {{seconds: 1767225600, nanos: 0}}\n{revoked}  tokenSha256: '{}'\n",
            "a".repeat(64)
        );
        fs::write(&path, &declared).unwrap();
        assert!(matches!(
            writer
                .initialize(&root, &inputs, &request, false)
                .expect("same site"),
            InitialSiteWriteOutcome::AlreadyInitialized(_)
        ));
        let other = request.clone().with_node_id_override("different-node");
        assert!(writer.initialize(&root, &inputs, &other, false).is_err());
        assert!(matches!(
            writer.initialize(&root, &inputs, &request, true),
            Err(InitialSiteWriteError::RetainedStateResetRequired)
        ));
        assert!(matches!(
            writer.replace(&root, &inputs),
            Err(InitialSiteWriteError::DeploymentDeclarations)
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), declared);
    }
    fs::write(&path, format!("{original}apiKeys:\n- {{}}\n")).unwrap();
    assert!(matches!(
        writer.initialize(&root, &inputs, &request, false),
        Err(InitialSiteWriteError::ExistingInputsInvalid(_))
    ));
}

#[test]
fn matching_initialization_and_input_replacement_preserve_trust() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let inputs = initial_site_inputs();
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer.create(&root, &inputs).expect("initial site");
    let trust_anchor = fs::read(root.join("trust/site-ca.der")).expect("trust anchor");
    let manager_certificate = fs::read(root.join("trust/node.der")).expect("manager node identity");
    let request = InitialSiteRequest::new(
        [InitialInferenceRuntime::Simulated],
        [InitialApplicationRuntime::Simulated],
    );

    assert!(matches!(
        writer
            .initialize(&root, &inputs, &request, false)
            .expect("matching site"),
        InitialSiteWriteOutcome::AlreadyInitialized(_)
    ));
    writer.replace(&root, &inputs).expect("replace site inputs");

    assert_eq!(
        fs::read(root.join("trust/site-ca.der")).unwrap(),
        trust_anchor
    );
    assert_eq!(
        fs::read(root.join("trust/node.der")).unwrap(),
        manager_certificate
    );
    fs::remove_dir(root.join("trust/worker-pins")).expect("remove empty registry");
    assert!(matches!(
        writer.initialize(&root, &inputs, &request, false),
        Err(InitialSiteWriteError::ExistingTrustInvalid(_))
    ));
    assert!(matches!(
        writer.replace(&root, &inputs),
        Err(InitialSiteWriteError::ExistingTrustInvalid(_))
    ));
}

#[test]
fn replacement_refuses_state_a_backend_run_left_and_otherwise_keeps_trust() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let inputs = initial_site_inputs();
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer.create(&root, &inputs).expect("initial site");
    let trust_anchor = fs::read(root.join("trust/site-ca.der")).expect("trust anchor");
    let site_before = fs::read(root.join(SITE_FILE)).expect("Site bytes");
    let request = InitialSiteRequest::new(
        [InitialInferenceRuntime::Simulated],
        [InitialApplicationRuntime::Simulated],
    );

    for (name, directory) in [
        ("state.pb", false),
        ("node", true),
        ("applications-data", true),
        ("logs", true),
        ("telemetry", true),
    ] {
        let path = root.join(name);
        if directory {
            fs::create_dir(&path).expect("retained directory");
        } else {
            fs::write(&path, b"retained").expect("retained file");
        }

        let result = writer.initialize(&root, &inputs, &request, true);

        assert!(
            matches!(
                result,
                Err(InitialSiteWriteError::RetainedStateResetRequired)
            ),
            "{name} must require a reset"
        );
        assert_eq!(fs::read(root.join(SITE_FILE)).unwrap(), site_before);
        if directory {
            fs::remove_dir(&path).expect("remove retained directory");
        } else {
            fs::remove_file(&path).expect("remove retained file");
        }
    }

    assert!(matches!(
        writer
            .initialize(&root, &inputs, &request, true)
            .expect("input-only replacement"),
        InitialSiteWriteOutcome::Replaced
    ));
    assert_eq!(
        fs::read(root.join("trust/site-ca.der")).unwrap(),
        trust_anchor
    );
}

#[test]
fn replacement_rejects_provisioned_worker_topology_without_mutating_site_or_trust() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    let inputs = initial_site_inputs();
    writer.create(&root, &inputs).expect("initial site");

    let site_path = root.join(SITE_FILE);
    let mut site: dotcore_proto::dotcore::site::v1::Site =
        dotcore_proto::yaml::from_file(&site_path).expect("read site");
    let mut worker = site.nodes[0].clone();
    worker.node_id = "worker-one".to_owned();
    worker.host = "127.0.0.2".to_owned();
    worker.display_name = "Worker one".to_owned();
    worker.site_manager = None;
    site.nodes.push(worker);
    let mut target = site.execution_targets[0].clone();
    target.execution_target_id = "worker-one-target".to_owned();
    target.site_node_id = "worker-one".to_owned();
    site.execution_targets.push(target);
    fs::write(
        &site_path,
        dotcore_proto::yaml::to_string(&site).expect("serialize provisioned site"),
    )
    .expect("write provisioned site");
    fs::write(
        root.join("trust/worker-pins/worker-one.sha256"),
        b"provisioned-worker-pin\n",
    )
    .expect("worker pin");
    let site_before = fs::read(&site_path).expect("Site bytes");
    let trust_before = trust_bytes(&root);

    let error = writer
        .replace(&root, &inputs)
        .expect_err("provisioned topology replacement refusal");

    assert!(matches!(
        error,
        InitialSiteWriteError::ProvisionedWorkerTopology
    ));
    assert_eq!(fs::read(&site_path).expect("Site bytes after"), site_before);
    assert_eq!(trust_bytes(&root), trust_before);
}

#[test]
fn topology_guard_covers_each_pinned_node_manager_host() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&root, &initial_site_inputs())
        .expect("initial site");
    let mut existing: dotcore_proto::dotcore::site::v1::Site =
        dotcore_proto::yaml::from_file(&root.join(SITE_FILE)).expect("read site");
    let mut worker = existing.nodes[0].clone();
    worker.node_id = "worker-one".to_owned();
    worker.host = "127.0.0.2".to_owned();
    worker.display_name = "Worker one".to_owned();
    worker.site_manager = None;
    existing.nodes.push(worker);
    let mut target = existing.execution_targets[0].clone();
    target.execution_target_id = "worker-one-target".to_owned();
    target.site_node_id = "worker-one".to_owned();
    existing.execution_targets.push(target);
    fs::write(
        root.join("trust/worker-pins/worker-one.sha256"),
        b"provisioned-worker-pin\n",
    )
    .expect("worker pin");

    reject_provisioned_worker_topology_change(&root, &existing, &existing.clone())
        .expect("unchanged topology");
    let mut moved = existing.clone();
    moved.nodes[1].manager_host = "100.64.0.10".to_owned();
    assert!(matches!(
        reject_provisioned_worker_topology_change(&root, &existing, &moved),
        Err(InitialSiteWriteError::ProvisionedWorkerTopology)
    ));
}

#[test]
fn replacement_rejects_controller_owned_deployment_declarations() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer
        .create(&root, &initial_site_inputs())
        .expect("initial site");
    let site_path = root.join(SITE_FILE);
    let original = fs::read_to_string(&site_path).expect("site YAML");
    for declaration in [
        "modelDeployments:\n- modelDeploymentId: model-test\n",
        "applicationDeployments:\n- applicationDeploymentId: app-test\n",
        "inferenceRoutes:\n- inferenceRouteId: route-test\n",
    ] {
        let declared = format!("{original}{declaration}");
        fs::write(&site_path, &declared).expect("controller declaration");
        let error = writer
            .replace(&root, &initial_site_inputs())
            .expect_err("deployment replacement refusal");
        assert!(matches!(
            error,
            InitialSiteWriteError::DeploymentDeclarations
        ));
        assert_eq!(
            fs::read_to_string(&site_path).expect("preserved site YAML"),
            declared
        );
    }
}

#[test]
fn replacement_names_the_schema_mismatch_and_the_reset_for_an_outdated_site_yaml() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer
        .create(&root, &initial_site_inputs())
        .expect("initial site");
    let site_path = root.join(SITE_FILE);
    let outdated = format!(
        "{}applicationDeployments:\n- applicationDeploymentId: app-test\n  snapshot:\n    serviceSelections:\n    - serviceName: web\n      preparationPolicy: APPLICATION_ARTIFACT_PREPARATION_POLICY_LOCAL_DEVELOPMENT\n",
        fs::read_to_string(&site_path).expect("site YAML")
    );
    fs::write(&site_path, &outdated).expect("outdated site YAML");

    let error = writer
        .replace(&root, &initial_site_inputs())
        .expect_err("outdated site YAML");

    assert!(matches!(
        error,
        InitialSiteWriteError::DeploymentInspection(SiteRepositoryError::SchemaMismatch(_))
    ));
    assert_eq!(
        error.to_string(),
        "existing site deployment declarations could not be inspected: site.yaml does not match the site schema of this build (unknown variant `APPLICATION_ARTIFACT_PREPARATION_POLICY_LOCAL_DEVELOPMENT`, expected one of `ARTIFACT_PREPARATION_POLICY_UNSPECIFIED`, `ARTIFACT_PREPARATION_POLICY_IMMUTABLE_REMOTE`, `ARTIFACT_PREPARATION_POLICY_LOCAL_DEVELOPMENT`, `ARTIFACT_PREPARATION_POLICY_DEVELOPMENT_SOURCE`); correct the named value or reset the site"
    );
    assert_eq!(
        fs::read_to_string(&site_path).expect("preserved site YAML"),
        outdated
    );
}

#[test]
fn replacement_preserves_schema_mismatch_without_inline_values_on_a_populated_site() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer.create(&root, &initial_site_inputs()).unwrap();
    let path = root.join(SITE_FILE);
    let site = fs::read_to_string(&path).unwrap();
    let outdated = format!(
        "{site}secretGeneration: selected\nhuggingFaceToken: PRIVATE-inline\napplicationDeployments:\n- applicationDeploymentId: app-test\n  snapshot:\n    serviceSelections:\n    - serviceName: web\n      preparationPolicy: PRIVATE-obsolete\n"
    );
    fs::write(&path, &outdated).unwrap();

    let error = writer.replace(&root, &initial_site_inputs()).unwrap_err();
    assert!(matches!(
        error,
        InitialSiteWriteError::DeploymentInspection(SiteRepositoryError::SchemaMismatch(_))
    ));
    assert!(error.to_string().contains("reset the site"));
    assert!(!format!("{error:#?} {error}").contains("PRIVATE"));
    assert_eq!(fs::read_to_string(path).unwrap(), outdated);
}

#[test]
fn validation_failure_never_makes_a_new_target_visible() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = InitialSiteInputWriter::new(
        SiteInputBundleValidator::for_test()
            .with_platform_catalog_root(fixture.root.join("missing-platform-catalog")),
    );

    let error = writer
        .create(&root, &initial_site_inputs())
        .expect_err("platform catalog validation");

    assert!(matches!(error, InitialSiteWriteError::InvalidInputs(_)));
    assert!(!root.exists());
    assert!(
        directory_entries(&fixture.root)
            .iter()
            .all(|entry| { entry == "site.lock" || !entry.starts_with(".site.init-stage-") })
    );
}

#[test]
fn retained_state_requires_explicit_reset_confirmation() {
    let error = InitialSiteWriteError::RetainedStateResetRequired;

    assert_eq!(
        error.to_string(),
        "retained site state requires explicit reset confirmation"
    );
}

#[test]
fn preserves_existing_targets_and_replaces_only_exact_owned_inputs() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer
        .create(&root, &initial_site_inputs())
        .expect("initial site");

    let create_error = writer
        .create(&root, &initial_site_inputs())
        .expect_err("preserve site");
    assert!(matches!(create_error, InitialSiteWriteError::TargetExists));

    writer
        .replace(&root, &initial_site_inputs())
        .expect("guarded replacement");
    fs::create_dir(root.join("catalog")).expect("non-owned catalog");
    writer
        .replace(&root, &initial_site_inputs())
        .expect("preserve non-owned catalog");
    assert!(root.join("catalog").is_dir());
}

#[test]
fn replacement_rejects_unsafe_or_unknown_access_entries() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer.create(&root, &initial_site_inputs()).expect("site");
    let access = root.join("access");
    let refused = |expected: &Path| {
        let error = writer
            .replace(&root, &initial_site_inputs())
            .expect_err("unsafe access store");
        assert!(
            matches!(error, InitialSiteWriteError::UnexpectedEntry { path } | InitialSiteWriteError::Symlink { path } if path == expected)
        );
    };

    symlink(root.join("trust"), &access).expect("linked directory");
    refused(&access);
    fs::remove_file(&access).expect("unlink");
    fs::write(&access, []).expect("not a directory");
    refused(&access);
    fs::remove_file(&access).expect("remove file");
    fs::create_dir(&access).expect("directory");
    fs::set_permissions(&access, fs::Permissions::from_mode(0o755)).expect("public");
    refused(&access);
    fs::set_permissions(&access, fs::Permissions::from_mode(0o700)).expect("private");
    let users = access.join("users.json");
    symlink(root.join("site.yaml"), &users).expect("linked file");
    refused(&users);
    fs::remove_file(&users).expect("unlink");
    fs::write(&users, []).expect("account");
    fs::set_permissions(&users, fs::Permissions::from_mode(0o644)).expect("public");
    refused(&users);
    fs::set_permissions(&users, fs::Permissions::from_mode(0o600)).expect("private");
    let link = fixture.root.join("linked");
    fs::hard_link(&users, &link).expect("shared account");
    refused(&users);
    fs::remove_file(link).expect("unlink");
    let unknown = access.join("other");
    fs::rename(&users, &unknown).expect("unknown entry");
    refused(&unknown);
}

#[test]
fn rejects_symlinks_unknown_state_and_recoverable_backups_without_mutation() {
    let fixture = SiteRoot::new();
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    let unknown = fixture.root.join("unknown");
    writer
        .create(&unknown, &initial_site_inputs())
        .expect("initial site");
    fs::write(unknown.join("state-not-interpreted"), "retained state").expect("state");

    let unknown_error = writer
        .replace(&unknown, &initial_site_inputs())
        .expect_err("unknown state");
    assert!(matches!(
        unknown_error,
        InitialSiteWriteError::UnexpectedEntry { .. }
    ));

    let recovery = fixture.root.join("recovery");
    writer
        .create(&recovery, &initial_site_inputs())
        .expect("initial site");
    let backup = fixture.root.join(".recovery.init-backup-test");
    fs::rename(&recovery, &backup).expect("simulated crash backup");
    let recovery_error = writer
        .create(&recovery, &initial_site_inputs())
        .expect_err("backup recovery");
    assert!(matches!(
        recovery_error,
        InitialSiteWriteError::RecoverableBackup { .. }
    ));

    let symlink_root = fixture.root.join("symlink");
    symlink(&backup, &symlink_root).expect("Site root symlink");
    let symlink_error = writer
        .create(&symlink_root, &initial_site_inputs())
        .expect_err("symlink");
    assert!(matches!(
        symlink_error,
        InitialSiteWriteError::Symlink { .. }
    ));
}

#[test]
fn shared_site_lock_excludes_initialization_and_lock_file_is_not_stale_state() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let shared = acquire_shared_site_lock(&root, Duration::ZERO).expect("shared backend lock");
    let lock_path = PathBuf::from(format!("{}.lock", root.display()));
    let contender = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("lock contender");

    assert!(matches!(
        contender.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(shared);
    contender.try_lock().expect("released exclusive lock");
    drop(contender);

    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&root, &initial_site_inputs())
        .expect("unlocked lock file does not imply stale ownership");
}

#[test]
fn shared_site_lock_refuses_linked_roots_and_shares_custody_through_linked_parents() {
    let fixture = SiteRoot::new();
    let parent = fixture.root.join("parent");
    let root = parent.join("site");
    fs::create_dir_all(&root).expect("site folder");
    let alias = fixture.root.join("alias");
    symlink(&root, &alias).expect("linked site root");
    let linked_parent = fixture.root.join("linked-parent");
    symlink(&parent, &linked_parent).expect("linked parent");
    let root_under_link = linked_parent.join("site/");

    for linked_root in [&alias, &alias.join("."), &alias.join("")] {
        let error = acquire_shared_site_lock(linked_root, Duration::ZERO)
            .expect_err("never lock a linked site root");
        assert!(error.to_string().contains("must not be a symbolic link"));
    }
    assert!(!fixture.root.join("alias.lock").exists());

    let running = acquire_shared_site_lock(&root_under_link, Duration::ZERO)
        .expect("start under a linked parent");
    assert!(
        super::try_acquire_exclusive_site_lock(&root)
            .expect("site lock probe")
            .is_none()
    );
    assert!(!root.join(".lock").exists());
    drop(running);
    assert!(
        super::try_acquire_exclusive_site_lock(&root)
            .expect("site lock probe")
            .is_some()
    );
}

#[test]
fn site_writers_refuse_a_running_site_without_waiting() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let inputs = initial_site_inputs();
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer.create(&root, &inputs).expect("initial site");
    let site_before = fs::read(root.join(SITE_FILE)).expect("site bytes");
    let request = InitialSiteRequest::new(
        [InitialInferenceRuntime::Simulated],
        [InitialApplicationRuntime::Simulated],
    );
    let _running = acquire_shared_site_lock(&root, Duration::ZERO).expect("running site lock");

    assert!(matches!(
        writer.initialize(&root, &inputs, &request, true),
        Err(InitialSiteWriteError::SiteRunning)
    ));
    assert!(matches!(
        writer.replace(&root, &inputs),
        Err(InitialSiteWriteError::SiteRunning)
    ));
    assert!(matches!(
        writer.create(&root, &inputs),
        Err(InitialSiteWriteError::SiteRunning)
    ));
    assert_eq!(
        fs::read(root.join(SITE_FILE)).expect("site bytes after"),
        site_before
    );
}

#[test]
fn shared_site_lock_waits_for_a_writer_then_reports_the_held_lock() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = super::try_acquire_exclusive_site_lock(&root)
        .expect("writer lock")
        .expect("uncontended writer lock");
    let wait = Duration::from_millis(100);

    let started = Instant::now();
    let error = acquire_shared_site_lock(&root, wait).expect_err("held writer lock");

    assert!(started.elapsed() >= wait);
    let SiteInputLockError::Held { path, waited } = error else {
        panic!("expected held lock, got {error:?}");
    };
    assert_eq!(path, PathBuf::from(format!("{}.lock", root.display())));
    assert_eq!(waited, wait);

    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        drop(writer);
    });
    acquire_shared_site_lock(&root, Duration::from_secs(30))
        .expect("shared lock after the writer finishes");
    release.join().expect("writer thread");
}

#[test]
fn rollback_restores_the_backup_after_a_swap_failure() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    let writer = InitialSiteInputWriter::new(SiteInputBundleValidator::for_test());
    writer
        .create(&root, &initial_site_inputs())
        .expect("initial site");
    let backup = backup_path(&root).expect("backup path");
    fs::rename(&root, &backup).expect("backup move");

    let error = writer
        .rollback_backup(
            &root,
            &backup,
            std::io::Error::other("simulated replacement failure"),
        )
        .expect_err("rollback reports original failure");

    assert!(matches!(error, InitialSiteWriteError::Storage(_)));
    assert!(root.join("site.yaml").is_file());
    assert!(!backup.exists());
}

#[test]
fn temporary_creation_write_and_file_sync_failures_leave_no_target() {
    for failure in [
        FailurePoint::CreateDirectory,
        FailurePoint::Write,
        FailurePoint::FileSync,
    ] {
        let fixture = SiteRoot::new();
        let root = fixture.root.join("site");

        let error = writer_with_failure(failure)
            .create(&root, &initial_site_inputs())
            .expect_err("staging failure");

        assert!(matches!(error, InitialSiteWriteError::Storage(_)));
        assert!(!root.exists());
        assert_no_staging_directory(&fixture.root);
    }
}

#[test]
fn staging_directory_sync_failure_leaves_no_target() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");

    let error = writer_with_failure(FailurePoint::StagingSync)
        .create(&root, &initial_site_inputs())
        .expect_err("staging sync failure");

    assert!(matches!(error, InitialSiteWriteError::Storage(_)));
    assert!(!root.exists());
    assert_no_staging_directory(&fixture.root);
}

#[test]
fn install_rename_and_parent_sync_failures_expose_safe_states() {
    let install_fixture = SiteRoot::new();
    let install_root = install_fixture.root.join("site");
    let install_error = writer_with_failure(FailurePoint::InstallRename)
        .create(&install_root, &initial_site_inputs())
        .expect_err("install rename failure");
    assert!(matches!(install_error, InitialSiteWriteError::Storage(_)));
    assert!(!install_root.exists());
    assert_no_staging_directory(&install_fixture.root);

    let sync_fixture = SiteRoot::new();
    let sync_root = sync_fixture.root.join("site");
    let sync_error = writer_with_failure(FailurePoint::ParentSync(1))
        .create(&sync_root, &initial_site_inputs())
        .expect_err("parent sync failure");
    assert!(matches!(
        sync_error,
        InitialSiteWriteError::OutcomeUncertain(_)
    ));
    assert_eq!(
        directory_entries(&sync_root),
        ["node.yaml", "site.yaml", "trust"]
    );
}

#[test]
fn backup_and_swap_failures_preserve_or_restore_the_old_target() {
    let backup_fixture = SiteRoot::new();
    let backup_root = backup_fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&backup_root, &initial_site_inputs())
        .expect("initial site");
    let backup_error = writer_with_failure(FailurePoint::BackupRename)
        .replace(&backup_root, &initial_site_inputs())
        .expect_err("backup rename failure");
    assert!(matches!(backup_error, InitialSiteWriteError::Storage(_)));
    assert_eq!(
        directory_entries(&backup_root),
        ["node.yaml", "site.yaml", "trust"]
    );
    assert_no_staging_directory(&backup_fixture.root);

    let swap_fixture = SiteRoot::new();
    let swap_root = swap_fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&swap_root, &initial_site_inputs())
        .expect("initial site");
    let swap_error = writer_with_failure(FailurePoint::InstallRename)
        .replace(&swap_root, &initial_site_inputs())
        .expect_err("swap rename failure");
    assert!(matches!(swap_error, InitialSiteWriteError::Storage(_)));
    assert_eq!(
        directory_entries(&swap_root),
        ["node.yaml", "site.yaml", "trust"]
    );
    assert_no_backup_directory(&swap_fixture.root);
}

#[test]
fn rollback_rename_failure_retains_recoverable_backup() {
    let fixture = SiteRoot::new();
    let root = fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&root, &initial_site_inputs())
        .expect("initial site");

    let error = writer_with_failure(FailurePoint::InstallRename)
        .replace(&root, &initial_site_inputs())
        .expect_err("replacement rename failure");

    assert!(matches!(error, InitialSiteWriteError::Storage(_)));
    assert!(root.exists());
    assert_no_backup_directory(&fixture.root);
}

#[test]
fn replacement_parent_sync_failures_retain_recovery_material() {
    let backup_fixture = SiteRoot::new();
    let backup_root = backup_fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&backup_root, &initial_site_inputs())
        .expect("initial site");
    let backup_error = writer_with_failure(FailurePoint::ParentSync(1))
        .replace(&backup_root, &initial_site_inputs())
        .expect_err("backup parent sync failure");
    assert!(matches!(
        backup_error,
        InitialSiteWriteError::OutcomeUncertain(_)
    ));
    assert!(backup_root.exists());
    assert_no_backup_directory(&backup_fixture.root);

    let target_fixture = SiteRoot::new();
    let target_root = target_fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&target_root, &initial_site_inputs())
        .expect("initial site");
    let target_error = writer_with_failure(FailurePoint::ParentSync(1))
        .replace(&target_root, &initial_site_inputs())
        .expect_err("target parent sync failure");
    assert!(matches!(
        target_error,
        InitialSiteWriteError::OutcomeUncertain(_)
    ));
    assert_eq!(
        directory_entries(&target_root),
        ["node.yaml", "site.yaml", "trust"]
    );
    assert_no_backup_directory(&target_fixture.root);
}

#[test]
fn rollback_and_backup_cleanup_directory_sync_failures_are_uncertain() {
    let rollback_fixture = SiteRoot::new();
    let rollback_root = rollback_fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&rollback_root, &initial_site_inputs())
        .expect("initial site");
    let rollback_error = writer_with_failure(FailurePoint::ParentSync(1))
        .replace(&rollback_root, &initial_site_inputs())
        .expect_err("rollback directory sync failure");
    assert!(matches!(
        rollback_error,
        InitialSiteWriteError::OutcomeUncertain(_)
    ));
    assert_eq!(
        directory_entries(&rollback_root),
        ["node.yaml", "site.yaml", "trust"]
    );

    let cleanup_fixture = SiteRoot::new();
    let cleanup_root = cleanup_fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&cleanup_root, &initial_site_inputs())
        .expect("initial site");
    let cleanup_error = writer_with_failure(FailurePoint::ParentSync(1))
        .replace(&cleanup_root, &initial_site_inputs())
        .expect_err("backup cleanup directory sync failure");
    assert!(matches!(
        cleanup_error,
        InitialSiteWriteError::OutcomeUncertain(_)
    ));
    assert_eq!(
        directory_entries(&cleanup_root),
        ["node.yaml", "site.yaml", "trust"]
    );
    assert_no_backup_directory(&cleanup_fixture.root);
}

#[test]
fn backup_cleanup_failure_is_recoverable_and_cross_filesystem_is_refused() {
    let cleanup_fixture = SiteRoot::new();
    let cleanup_root = cleanup_fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&cleanup_root, &initial_site_inputs())
        .expect("initial site");
    let cleanup_error = writer_with_failure(FailurePoint::BackupRemoval)
        .replace(&cleanup_root, &initial_site_inputs())
        .expect_err("backup cleanup failure");
    assert!(matches!(
        cleanup_error,
        InitialSiteWriteError::RecoverableBackup { .. }
    ));
    assert_eq!(
        directory_entries(&cleanup_root),
        ["node.yaml", "site.yaml", "trust"]
    );
    assert_backup_directory(&cleanup_fixture.root);

    let cross_fixture = SiteRoot::new();
    let cross_root = cross_fixture.root.join("site");
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .create(&cross_root, &initial_site_inputs())
        .expect("initial site");
    let cross_error = writer_with_failure(FailurePoint::CrossFilesystem)
        .replace(&cross_root, &initial_site_inputs())
        .expect_err("cross-filesystem replacement");
    assert!(matches!(
        cross_error,
        InitialSiteWriteError::CrossFilesystem
    ));
    assert_eq!(
        directory_entries(&cross_root),
        ["node.yaml", "site.yaml", "trust"]
    );
}

fn writer_with_failure(failure: FailurePoint) -> InitialSiteInputWriter {
    InitialSiteInputWriter::new(SiteInputBundleValidator::for_test())
        .with_filesystem(Arc::new(FailingFileSystem::new(failure)))
}

fn assert_no_staging_directory(root: &Path) {
    assert!(
        directory_entries(root)
            .iter()
            .all(|entry| !entry.starts_with(".site.init-stage-"))
    );
}

fn assert_backup_directory(root: &Path) {
    assert!(
        directory_entries(root)
            .iter()
            .any(|entry| entry.starts_with(".site.init-backup-"))
    );
}

fn assert_no_backup_directory(root: &Path) {
    assert!(
        directory_entries(root)
            .iter()
            .all(|entry| !entry.starts_with(".site.init-backup-"))
    );
}

#[derive(Clone, Copy)]
enum FailurePoint {
    InterruptPublication { name: &'static str, after: bool },

    AppendAndConflict,
    StaleStagingNames,
    AddEntryOnRetirement,
    CreateDirectory,

    Write,

    FileSync,

    StagingSync,

    BackupRename,

    InstallRename,

    ParentSync(usize),

    BackupRemoval,

    CrossFilesystem,
}

struct FailingFileSystem {
    failure: FailurePoint,
    inner: StdDirectoryTransactionFileSystem,
    parent_syncs: Mutex<usize>,
    staging_collision_injected: Mutex<bool>,
}

impl FailingFileSystem {
    fn new(failure: FailurePoint) -> Self {
        Self {
            failure,
            inner: StdDirectoryTransactionFileSystem,
            parent_syncs: Mutex::new(0),
            staging_collision_injected: Mutex::new(false),
        }
    }

    fn inject_stale_staging_name(&self, path: &Path, operation: &str) -> io::Result<()> {
        if matches!(self.failure, FailurePoint::StaleStagingNames) {
            let mut injected = self
                .staging_collision_injected
                .lock()
                .expect("collision flag");
            if !*injected {
                fs::create_dir(path)?;
                fs::write(path.join("marker"), operation)?;
            }
            *injected = !*injected;
        }
        Ok(())
    }

    fn fail_rename(&self, from: &Path, to: &Path) -> bool {
        match self.failure {
            FailurePoint::BackupRename => is_backup_path(to),
            FailurePoint::InstallRename => is_staging_path(from),
            _ => false,
        }
    }
}

impl DirectoryTransactionFileSystem for FailingFileSystem {
    fn create_directory(&self, path: &Path) -> io::Result<()> {
        if matches!(self.failure, FailurePoint::CreateDirectory) {
            return Err(io::Error::other(
                "injected staging directory creation failure",
            ));
        }
        self.inject_stale_staging_name(path, "preparation")?;
        self.inner.create_directory(path)
    }

    fn create_file(&self, path: &Path) -> io::Result<fs::File> {
        self.inner.create_file(path)
    }

    fn write_all(&self, file: &mut fs::File, contents: &[u8]) -> io::Result<()> {
        if matches!(self.failure, FailurePoint::Write) {
            return Err(io::Error::other("injected staging write failure"));
        }
        self.inner.write_all(file, contents)
    }

    fn sync_file(&self, file: &fs::File) -> io::Result<()> {
        if matches!(self.failure, FailurePoint::FileSync) {
            return Err(io::Error::other("injected staging file sync failure"));
        }
        self.inner.sync_file(file)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if self.fail_rename(from, to) {
            return Err(io::Error::other("injected rename failure"));
        }
        self.inner.rename(from, to)
    }

    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        use std::io::Write;

        if let FailurePoint::InterruptPublication { name, after } = self.failure
            && to.file_name().is_some_and(|target| target == name)
        {
            if after {
                self.inner.rename_noreplace(from, to)?;
            }
            panic!("interrupted at {name}");
        }
        if matches!(self.failure, FailurePoint::AppendAndConflict)
            && to.file_name().is_some_and(|name| name == "node.yaml")
        {
            fs::OpenOptions::new()
                .append(true)
                .open(to.with_file_name("telemetry").join("2026-12-23.jsonl"))?
                .write_all(b"second measurement\n")?;
            fs::write(to, b"unrelated contents")?;
        }
        if is_staging_path(to) {
            self.inject_stale_staging_name(to, "retirement")?;
        }
        self.inner.rename_noreplace(from, to)?;
        if is_staging_path(to) && matches!(self.failure, FailurePoint::AddEntryOnRetirement) {
            fs::write(
                to.join(super::SITE_TRUST_DIRECTORY)
                    .join(super::WORKER_PIN_DIRECTORY)
                    .join("addition"),
                b"new entry during retirement",
            )?;
        }
        Ok(())
    }
    fn remove_directory_all(&self, path: &Path) -> io::Result<()> {
        if matches!(self.failure, FailurePoint::BackupRemoval) && is_backup_path(path) {
            return Err(io::Error::other("injected backup cleanup failure"));
        }
        self.inner.remove_directory_all(path)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        if matches!(self.failure, FailurePoint::BackupRemoval) && is_backup_path(path) {
            return Err(io::Error::other("injected backup cleanup failure"));
        }
        self.inner.remove_file(path)
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        if matches!(self.failure, FailurePoint::StagingSync) && is_staging_path(path) {
            return Err(io::Error::other("injected staging directory sync failure"));
        }
        let expected_parent_sync = match self.failure {
            FailurePoint::ParentSync(expected) if !is_staging_path(path) => Some(expected),
            _ => None,
        };
        if let Some(expected) = expected_parent_sync {
            let mut parent_syncs = self.parent_syncs.lock().expect("parent sync count");
            *parent_syncs += 1;
            if *parent_syncs == expected {
                return Err(io::Error::other("injected parent directory sync failure"));
            }
        }
        self.inner.sync_directory(path)
    }

    fn same_filesystem(&self, target: &Path, parent: &Path) -> io::Result<bool> {
        if matches!(self.failure, FailurePoint::CrossFilesystem) {
            return Ok(false);
        }
        self.inner.same_filesystem(target, parent)
    }
}

fn is_staging_path(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_string_lossy()
            .starts_with(".site.init-stage-")
    })
}

fn is_backup_path(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_string_lossy()
            .starts_with(".site.init-backup-")
    })
}

fn manager_certificate(site_root: &Path) -> Vec<u8> {
    fs::read(
        site_root
            .join("trust")
            .join(crate::node::folder::NODE_CERTIFICATE_FILE),
    )
    .expect("public manager certificate")
}
fn trust_bytes(site_root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let trust_root = site_root.join("trust");
    let mut bytes = std::collections::BTreeMap::new();
    for name in ["node.der", "node-key.pk8", "site-ca.der", "site-ca-key.pk8"] {
        bytes.insert(
            name.to_owned(),
            fs::read(trust_root.join(name)).expect("trust bytes"),
        );
    }
    for entry in fs::read_dir(trust_root.join("worker-pins")).expect("worker pins") {
        let entry = entry.expect("worker pin");
        bytes.insert(
            format!("worker-pins/{}", entry.file_name().to_string_lossy()),
            fs::read(entry.path()).expect("worker pin bytes"),
        );
    }
    bytes
}

fn directory_entries(root: &std::path::Path) -> Vec<String> {
    let mut entries = fs::read_dir(root)
        .expect("Site root")
        .map(|entry| {
            entry
                .expect("Site entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

struct SiteRoot {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl SiteRoot {
    fn new() -> Self {
        let directory = dotcore_domain::test_support::canonical_tempdir().expect("fixture root");
        let root = directory.path().to_owned();
        Self {
            _directory: directory,
            root,
        }
    }
}
