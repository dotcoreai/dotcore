//! Synthetic site fixtures and failures at each durable publication boundary.
//!
//! These tests reopen real files after each interruption. No test needs a model, an account,
//! or a working credential.

use std::{
    fs::{self, File},
    io,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use dotcore_domain::test_support::{canonical_tempdir, tracing::capture_records};
use dotcore_proto::dotcore::{
    application::v1::{
        ApplicationDeploymentDeclaration, ApplicationSecretAttachment,
        ResolvedApplicationDeploymentSnapshot,
    },
    catalog::v1::{
        ApplicationGraph, EngineParameterSchema, ParameterDefinition, ParameterValue,
        ParameterValues, parameter_definition::ParameterType, parameter_value,
    },
    model::v1::{
        ModelDeploymentDeclaration, ModelDeploymentSnapshot, PortableModelLaunchArgumentToken,
        PortableModelLaunchPlan, ResolvedLocalModelDeploymentSnapshot,
        model_deployment_snapshot::Source, portable_model_launch_argument_token::Value,
    },
};

use super::*;
use crate::{
    SITE_FILE,
    atomic::{FileSystem, StdFileSystem},
    persistence::AtomicSiteFileWriter,
};

#[test]
fn secrets_round_trip_in_place_without_disclosing_copies() {
    let (_root, path) = fixture();
    let site = all_secrets();
    let (result, records, _) = capture_records(|| publish(&path, &site, &AtomicSiteFileWriter));
    result.unwrap();
    let ordinary = fs::read_to_string(&path).unwrap();
    assert!(!ordinary.contains("PRIVATE"));
    assert!(ordinary.contains("public-value"));
    assert!(ordinary.contains("after-symbol"));
    assert!(!format!("{records:?}").contains("PRIVATE"));
    assert_eq!(read(&path).unwrap().site, site);

    let private = path.with_file_name(PRIVATE_FILE);
    assert_eq!(fs::metadata(&private).unwrap().mode() & 0o777, 0o600);
    let before = fs::read(&private).unwrap();
    let mut changed = site;
    changed.model_deployments[0].model_deployment_name = "Renamed".into();
    publish(&path, &changed, &AtomicSiteFileWriter).unwrap();
    assert_eq!(fs::read(&private).unwrap(), before);
    assert_eq!(read(&path).unwrap().site, changed);

    publish(&path, &empty(), &AtomicSiteFileWriter).unwrap();
    assert!(!private.exists());
    assert_eq!(read(&path).unwrap().site, empty());
}

#[test]
fn private_write_failure_identifies_the_site_store_without_values() {
    let (_root, path) = fixture();
    let fault = Fault {
        failure: 1,
        after: false,
        calls: AtomicUsize::new(0),
    };
    let repository = crate::repository::SiteRepository::load_with_writer(
        &path,
        std::sync::Arc::new(fault),
        crate::test_support::site_declaration_rules(),
    )
    .unwrap();
    let (result, records, _) =
        capture_records(|| repository.update_hugging_face_token(Some("PRIVATE-hub".into())));
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("write site secrets")
    );
    assert!(!format!("{records:?}").contains("PRIVATE"));
    assert!(records.iter().any(|record| matches!(
        record,
        dotcore_domain::test_support::tracing::Record::Event { fields, .. }
            if fields.get("event_kind").is_some_and(|kind| kind == "\"site_store_write_failed\"")
                && fields.get("storage").is_some_and(|store| store == "\"site\"")
                && !fields.contains_key("path")
    )));
}

#[test]
fn missing_misbound_inline_and_corrupt_values_fail_closed_without_echoing_input() {
    let (_root, path) = fixture();
    let original = all_secrets();
    publish(&path, &original, &AtomicSiteFileWriter).unwrap();
    let ordinary = fs::read_to_string(&path).unwrap();
    let private = path.with_file_name(PRIVATE_FILE);
    let bytes = fs::read_to_string(&private).unwrap();
    let generation = read(&path).unwrap().selected.unwrap().id;
    for damaged in [
        ordinary.replace("@secret:0", "@secret:1"),
        ordinary.replace("@secret:1", ""),
        ordinary.replace("app-one", "different"),
        ordinary.replace("example-site", "different"),
        ordinary.replace(&generation, "missing"),
        ordinary.replace("@secret:0", "PRIVATE-inline"),
        yaml::to_string(&original).unwrap(),
        "siteId: example-site\nsecretGeneration: !PRIVATE-marker invalid".to_owned(),
    ] {
        assert_ne!(ordinary, damaged);
        fs::write(&path, damaged).unwrap();
        assert_rejected(&path);
    }
    // A number in a string field can otherwise appear verbatim in the schema diagnostic.
    let numeric = "983165083";
    let mut malformed = serde_json::to_value(&original).unwrap();
    malformed["modelDeployments"][0]["upstreamDesiredConfiguration"]["apiKey"] =
        serde_json::json!(983165083);
    fs::write(&path, yaml::to_string(&malformed).unwrap()).unwrap();
    let error = read(&path).err().expect("invalid inline key");
    assert!(!format!("{error:#?} {error}").contains(numeric));
    for field in ["huggingFaceToken", "hugging_face_token"] {
        fs::write(&path, format!("siteId: example-site\n{field}: {numeric}\n")).unwrap();
        let error = read(&path).err().expect("invalid inline token");
        assert!(!format!("{error:#?} {error}").contains(numeric));
    }
    fs::write(&path, &ordinary).unwrap();
    for damaged in [
        bytes.replace("PRIVATE-key", "PRIVATE-damaged"),
        "{\"PRIVATE-invalid\":1}".to_owned(),
        "{".to_owned(),
    ] {
        assert_ne!(bytes, damaged);
        fs::write(&private, damaged).unwrap();
        assert_rejected(&path);
        assert!(publish(&path, &empty(), &AtomicSiteFileWriter).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ordinary);
    }
    fs::remove_file(private).unwrap();
    assert_rejected(&path);
}

#[test]
fn invalid_declarations_and_duplicate_slots_never_publish_or_disclose_values() {
    let (_root, path) = fixture();
    let mut duplicate = all_secrets();
    let app = &mut duplicate.application_deployments[0];
    app.secret_attachments
        .push(app.secret_attachments[0].clone());
    let mut invalid = all_secrets();
    invalid.model_deployments[0].desired_state = i32::MAX;
    for site in [duplicate, invalid] {
        let error = publish(&path, &site, &AtomicSiteFileWriter).unwrap_err();
        assert!(!format!("{error:#?}").contains("PRIVATE"));
        assert_eq!(read(&path).unwrap().site, empty());
    }
}

#[test]
fn only_an_owner_private_regular_file_in_a_protected_directory_is_accepted() {
    let (root, path) = fixture();
    publish(&path, &all_secrets(), &AtomicSiteFileWriter).unwrap();
    let private = path.with_file_name(PRIVATE_FILE);
    let permissions =
        |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    permissions(root.path(), 0o777);
    assert_rejected(&path);
    permissions(root.path(), 0o700);
    permissions(&private, 0o640);
    assert_rejected(&path);
    permissions(&private, 0o600);
    let metadata = fs::metadata(&private).unwrap();
    assert!(!private_metadata(&metadata, metadata.uid().wrapping_add(1)));
    let other = root.path().join("other");
    fs::rename(&private, &other).unwrap();
    symlink(&other, &private).unwrap();
    assert_rejected(&path);
    fs::remove_file(&private).unwrap();
    fs::create_dir(&private).unwrap();
    assert_rejected(&path);
}

#[test]
fn interruption_at_every_io_boundary_keeps_exactly_the_old_or_new_pair() {
    // Recovery sync, then five steps for each replacement: stage, select and compact.
    for failure in 0..16 {
        for after in [false, true] {
            let (_root, path) = fixture();
            let old = upstream("PRIVATE-old");
            let new = upstream("PRIVATE-replacement");
            publish(&path, &old, &AtomicSiteFileWriter).unwrap();
            let fault = Fault {
                failure,
                after,
                calls: AtomicUsize::new(0),
            };
            let (result, records, _) = capture_records(|| publish(&path, &new, &fault));
            assert!(fault.calls.load(Ordering::Relaxed) > failure);
            assert!(!format!("{records:?}").contains("PRIVATE"));
            let committed = failure > 9 || (failure == 9 && after);
            let expected = if committed { &new } else { &old };
            assert_eq!(&read(&path).unwrap().site, expected);
            if failure > 10 {
                result.expect("a cleanup failure cannot reject a committed change");
                assert!(format!("{records:?}").contains("site_secret_cleanup_failed"));
            } else if committed {
                assert!(matches!(result, Err(SiteStorageError::OutcomeUncertain(_))));
            } else {
                assert!(matches!(result, Err(SiteStorageError::Storage(_))));
            }
            recover(&path, &crate::test_support::site_declaration_rules()).unwrap();
            assert_eq!(&read(&path).unwrap().site, expected);
            assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
            assert!(!read(&path).unwrap().stale);
        }
    }
}

#[test]
fn uncertain_removal_cannot_resurrect_values_or_prune_before_recovery_sync() {
    let (_root, path) = fixture();
    let private = path.with_file_name(PRIVATE_FILE);
    publish(&path, &upstream("PRIVATE-old"), &AtomicSiteFileWriter).unwrap();
    let before = fs::read(&private).unwrap();
    // No staging write for a removal. The YAML sync fails after its rename.
    let fail = |failure| Fault {
        failure,
        after: false,
        calls: AtomicUsize::new(0),
    };
    assert!(publish(&path, &empty(), &fail(5)).is_err());
    assert_eq!(read(&path).unwrap().site, empty());
    for _ in 0..2 {
        assert!(publish(&path, &upstream("PRIVATE-third"), &fail(0)).is_err());
        assert_eq!(fs::read(&private).unwrap(), before);
    }
    recover(&path, &crate::test_support::site_declaration_rules()).unwrap();
    assert!(!private.exists());
    assert_eq!(read(&path).unwrap().site, empty());
}

#[test]
fn private_publication_survives_a_restrictive_umask() {
    use std::os::unix::process::CommandExt;

    let (_root, path) = fixture();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--ignored",
            "--exact",
            "private_site::tests::restrictive_umask_helper",
        ])
        .env("DOTCORE_TEST_UMASK_SITE", &path);
    // SAFETY: umask is async-signal-safe and runs only in the forked child.
    unsafe {
        child.pre_exec(|| {
            libc::umask(0o277);
            Ok(())
        });
    }
    let output = child.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::metadata(path.with_file_name(PRIVATE_FILE))
            .unwrap()
            .mode()
            & 0o7777,
        0o600
    );
    assert_eq!(read(&path).unwrap().site, all_secrets());
}

#[test]
#[ignore = "runs in a child process with a restrictive umask"]
fn restrictive_umask_helper() {
    let path = PathBuf::from(std::env::var_os("DOTCORE_TEST_UMASK_SITE").unwrap());
    let writer = Fault {
        failure: usize::MAX,
        after: false,
        calls: AtomicUsize::new(0),
    };
    publish(&path, &all_secrets(), &writer).unwrap();
}

fn assert_rejected(path: &Path) {
    let error = read(path).err().expect("damaged record");
    assert!(!format!("{error:#?} {error}").contains("PRIVATE"));
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let root = canonical_tempdir().unwrap();
    let path = root.path().join(SITE_FILE);
    fs::write(&path, yaml::to_string(&empty()).unwrap()).unwrap();
    assert!(!path.with_file_name(PRIVATE_FILE).exists());
    (root, path)
}

fn empty() -> Site {
    Site {
        site_id: "example-site".into(),
        deployment_identity_allocator: Some(crate::test_support::identity_allocator()),
        nodes: vec![dotcore_proto::dotcore::site::v1::SiteNode {
            node_id: "manager".into(),
            display_name: "Manager".into(),
            host: "127.0.0.1".into(),
            site_manager: Some(Default::default()),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn upstream(value: &str) -> Site {
    let mut model = crate::test_support::upstream_model_deployment("upstream");
    model.model_deployment_name = format!("name-{}", value.len());
    model
        .upstream_desired_configuration
        .as_mut()
        .unwrap()
        .api_key = value.into();
    Site {
        model_deployments: vec![model],
        ..empty()
    }
}

fn all_secrets() -> Site {
    let mut site = upstream("PRIVATE-key");
    site.hugging_face_token = Some("PRIVATE-hub".into());
    let mut friend = crate::test_support::upstream_model_deployment("friend");
    let config = friend.upstream_desired_configuration.as_mut().unwrap();
    config.api_key = "PRIVATE-share".into();
    let endpoint = config.endpoint.as_mut().unwrap();
    endpoint.base_url.clear();
    endpoint.tailcat_address = "PRIVATE-address".into();
    site.model_deployments.push(friend);

    let definition = |id: &str| ParameterDefinition {
        parameter_id: id.into(),
        parameter_type: Some(ParameterType::Secret(Default::default())),
        ..Default::default()
    };
    let parameter = |id: &str, value: &str| ParameterValue {
        parameter_id: id.into(),
        value: Some(parameter_value::Value::String(value.into())),
    };
    let local = ResolvedLocalModelDeploymentSnapshot {
        engine_parameter_schema: Some(EngineParameterSchema {
            parameters: vec![definition("key")],
            ..Default::default()
        }),
        engine_parameter_values: Some(ParameterValues {
            values: vec![
                parameter("key", "PRIVATE-engine"),
                parameter("public", "public-value"),
            ],
        }),
        profile_engine_parameter_defaults: Some(ParameterValues {
            values: vec![parameter("key", "PRIVATE-default")],
        }),
        custom_argument_tokens: [
            "--api-key",
            "PRIVATE-custom",
            "PRIVATE-second",
            "-hft",
            "PRIVATE-short",
            "--copy=PRIVATE-plan-second",
            "--other=PRIVATE-engine",
            "--copy=PRIVATE-launch",
            "@secret:0",
            "--example=@secret:3",
        ]
        .map(str::to_owned)
        .into(),
        desired_launch_plan: Some(PortableModelLaunchPlan {
            arguments: [
                Value::Literal("--hf-token=PRIVATE-launch".into()),
                Value::Literal("--api-key".into()),
                Value::Literal("PRIVATE-first".into()),
                Value::Literal("PRIVATE-plan-second".into()),
                Value::Literal("-hft=PRIVATE-alias".into()),
                Value::Literal("--copy=PRIVATE-short".into()),
                Value::Literal("--secret".into()),
                Value::ServiceHost("host".into()),
                Value::Literal("after-symbol".into()),
                Value::Literal("repeat=PRIVATE-custom".into()),
                Value::Literal("copy=PRIVATE-engine".into()),
            ]
            .map(|value| PortableModelLaunchArgumentToken { value: Some(value) })
            .into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    site.model_deployments.push(ModelDeploymentDeclaration {
        model_deployment_id: "local".into(),
        snapshot: Some(ModelDeploymentSnapshot {
            source: Some(Source::Local(local)),
        }),
        ..Default::default()
    });
    for id in ["app-one", "app-two"] {
        site.application_deployments
            .push(ApplicationDeploymentDeclaration {
                application_deployment_id: id.into(),
                snapshot: Some(ResolvedApplicationDeploymentSnapshot {
                    graph: Some(ApplicationGraph {
                        parameters: vec![definition("key"), definition("password")],
                        ..Default::default()
                    }),
                    parameter_values: vec![
                        parameter("password", &format!("PRIVATE-password-{id}\n")),
                        parameter("label", "public-value"),
                        parameter("key", &format!("PRIVATE-inference-{id}")),
                    ],
                    ..Default::default()
                }),
                secret_attachments: ["one", "two"]
                    .map(|service| ApplicationSecretAttachment {
                        service_name: service.into(),
                        binding_name: "same-binding".into(),
                        environment_variable: "PASSWORD".into(),
                        value: format!("PRIVATE-hash-{id}-{service}"),
                    })
                    .into(),
                ..Default::default()
            });
    }
    site
}

struct Fault {
    failure: usize,
    after: bool,
    calls: AtomicUsize,
}

impl Fault {
    fn step<T>(&self, action: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let fail = self.calls.fetch_add(1, Ordering::Relaxed) == self.failure;
        let error = || io::Error::other("injected persistence failure");
        if fail && !self.after {
            return Err(error());
        }
        let result = action()?;
        if fail { Err(error()) } else { Ok(result) }
    }
}

impl SiteFileWriter for Fault {
    fn filesystem(&self) -> &dyn FileSystem {
        self
    }
}

impl FileSystem for Fault {
    fn create_temp(&self, path: &Path) -> io::Result<(PathBuf, File)> {
        self.step(|| {
            let (name, file) = StdFileSystem.create_temp(path)?;
            assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
            Ok((name, file))
        })
    }

    fn write_all(&self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        self.step(|| StdFileSystem.write_all(file, bytes))
    }

    fn sync_file(&self, file: &File) -> io::Result<()> {
        self.step(|| StdFileSystem.sync_file(file))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.step(|| StdFileSystem.rename(from, to))
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        self.step(|| StdFileSystem.sync_directory(path))
    }
}
