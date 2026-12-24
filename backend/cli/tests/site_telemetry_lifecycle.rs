//! Exercises site lifecycle commands over development measurements without running a server.
//!
//! The normal and if-missing paths both publish a complete site without replacing the dataset.

use std::{fs, os::unix::fs::MetadataExt, path::Path, process::Output};

use dotcore::telemetry::{FileTelemetrySink, RecordLines};
use dotcore_proto::dotcore::telemetry::record::v1::record_line::Line;
use serde_json::json;

mod support;

#[test]
fn site_init_and_if_missing_keep_standalone_measurements_until_site_removal() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/sizing-fit");
    let measurement = RecordLines::read(&[fixtures.join("telemetry")])
        .expect("sizing records")
        .lines
        .into_iter()
        .map(|record| record.line)
        .find(
            |line| matches!(&line.line, Some(Line::Launch(launch)) if launch.development.is_some()),
        )
        .expect("workload measurement");
    for first_if_missing in [false, true] {
        let root = support::canonical_tempdir().expect("disposable site root");
        let site = root.path().join("site");
        let directory = site.join("telemetry");
        let record = FileTelemetrySink::new(directory.clone())
            .append(&measurement, "2026-12-23")
            .expect("append development record before initialization");
        let bytes = fs::read(&record).expect("measurement bytes");
        let inode = fs::metadata(&record).expect("measurement identity").ino();
        let read_measurement =
            || RecordLines::read(std::slice::from_ref(&directory)).expect("read measurement");
        let before = read_measurement();
        assert_eq!(before.lines[0].line, measurement);
        assert!(!site.join("site.yaml").exists());
        assert!(!site.join("node.yaml").exists());

        let command = |action, args: &[&str]| {
            let mut command = support::command::isolated_dotc();
            command.env("HOME", root.path());
            command
                .args(["--yaml", "site", action, "--site-dir"])
                .arg(&site)
                .args(args);
            command.output().expect("run site command")
        };
        let mut preserve_args = vec!["--yes", "--preserve-uninitialized-telemetry"];
        if first_if_missing {
            preserve_args.push("--skip-runtime-cleanup");
        }
        let unrelated = site.join("notes.txt");
        fs::write(&unrelated, b"unrelated data").expect("mixed root");
        let refused = command("delete", &preserve_args);
        assert!(!refused.status.success());
        assert!(refused.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&refused.stderr)
                .contains("cannot safely identify a site or node folder")
        );
        assert_eq!(
            fs::read(&unrelated).expect("preserved unrelated data"),
            b"unrelated data"
        );
        fs::remove_file(unrelated).expect("restore telemetry-only fixture");

        let preserve = command("delete", &preserve_args);
        let preserved = document(&preserve);
        assert_eq!(
            preserved,
            json!({"outcome": "preservedTelemetry", "siteDir": site})
        );
        assert_eq!(read_measurement().lines, before.lines);

        let mut args = vec![
            "--host",
            "127.0.0.1",
            "--site-id",
            "site-test",
            "--node-id",
            "node-test",
            "--inference",
            "simulated",
            "--applications",
            "simulated",
            "--non-interactive",
        ];
        if first_if_missing {
            args.push("--if-missing");
        }
        let initialized = command("init", &args);
        let result = document(&initialized);
        assert_eq!(result["outcome"], "initialized");
        assert_eq!(result["siteId"], "site-test");
        assert_eq!(result["nodeId"], "node-test");
        assert_eq!(document(&command("validate", &[]))["outcome"], "valid");
        assert_eq!(
            document(&command(
                "init",
                &[
                    "--if-missing",
                    "--inference",
                    "none",
                    "--applications",
                    "none"
                ]
            ))["outcome"],
            "alreadyInitialized"
        );
        assert_eq!(fs::metadata(&record).expect("same day file").ino(), inode);
        assert_eq!(fs::read(&record).expect("preserved day bytes"), bytes);
        assert_eq!(read_measurement().lines, before.lines);

        if first_if_missing {
            args.pop();
            args.push("--yes");
            assert_eq!(document(&command("reset", &args))["outcome"], "reset");
            assert!(!directory.exists());
        }
        assert_eq!(
            document(&command(
                "delete",
                &["--yes", "--preserve-uninitialized-telemetry"]
            ))["outcome"],
            "deleted"
        );
        assert!(!site.exists());
    }
}

fn document(output: &Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let documents = support::yaml_documents(std::str::from_utf8(&output.stdout).expect("stdout"));
    assert_eq!(documents.len(), 1);
    documents.into_iter().next().expect("site result")
}
