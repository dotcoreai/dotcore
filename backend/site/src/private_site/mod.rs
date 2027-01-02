//! The manager's on-disk site declarations and private configuration.
//!
//! The ordinary site selects one private generation. Staging preserves the version selected
//! on disk until the replacement is durable, even when accepted memory is several writes ahead.

use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use anyhow::{Context, anyhow, ensure};
use dotcore_proto::dotcore::site::manager::v1::{
    SecretGeneration as Generation, SiteSecrets, SiteSecretsFile,
};
use dotcore_proto::{dotcore::site::v1::Site, yaml};
use prost::Message;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{
    atomic::{self, FileSystem, StdFileSystem},
    persistence::{SiteFileWriter, SiteStorageError},
    repository::SiteRepositoryError,
    validation::{SiteDeclarationRules, validate_site},
};

const PRIVATE_FILE: &str = "secrets.yaml";
mod bindings;

pub use bindings::validate_application_inputs;
pub(crate) use bindings::{validate_model_inputs, validate_pair};

pub(crate) fn load(path: &Path) -> Result<(Site, SiteSecrets), SiteRepositoryError> {
    let loaded = read(path)?;
    Ok((
        loaded.site,
        loaded.selected.and_then(|g| g.secrets).unwrap_or_default(),
    ))
}

/// Selects the accepted version before publication. Ordinary changes keep the opaque selector.
pub(crate) fn select(
    site: &mut Site,
    previous: &SiteSecrets,
    secrets: &SiteSecrets,
) -> Result<(), SiteRepositoryError> {
    if previous != secrets {
        site.secret_generation = if secrets == &SiteSecrets::default() {
            None
        } else {
            Some(new_revision().map_err(SiteRepositoryError::InvalidSite)?)
        };
    }
    validate_pair(site, secrets).map_err(SiteRepositoryError::InvalidSite)
}

pub(crate) fn new_revision() -> anyhow::Result<String> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).context("generate private revision")?;
    Ok(hex::encode(nonce))
}

pub(crate) fn retained(site: &Site, previous: &SiteSecrets) -> SiteSecrets {
    let mut secrets = previous.clone();
    secrets.models.retain(|record| {
        site.model_deployments
            .iter()
            .any(|d| d.model_deployment_id == record.deployment_id)
    });
    secrets.applications.retain(|record| {
        site.application_deployments
            .iter()
            .any(|d| d.application_deployment_id == record.deployment_id)
    });
    secrets
}

pub(crate) fn decode(path: &Path) -> Result<Site, SiteRepositoryError> {
    Ok(read(path)?.site)
}

/// Initial publication includes only a new site's declarations, never a populated site.
pub(crate) fn initial_yaml(site: &Site) -> Result<String, SiteRepositoryError> {
    validate_pair(site, &SiteSecrets::default()).map_err(SiteRepositoryError::InvalidSite)?;
    yaml::to_string(site).map_err(SiteRepositoryError::SerializeYaml)
}

/// Publishes one whole site under the manager's write lock. A private staging failure never
/// changes the selected declarations; only the ordinary declaration can commit a change.
pub(crate) fn publish(
    path: &Path,
    site: &Site,
    secrets: &SiteSecrets,
    writer: &dyn SiteFileWriter,
) -> Result<(), SiteStorageError> {
    let fs = writer.filesystem();
    let (yaml, selected, compact) =
        stage(path, site, secrets, fs).map_err(SiteStorageError::Storage)?;
    writer.replace(path, &yaml)?;
    if compact {
        report_cleanup(compact_file(path, &site.site_id, selected, fs));
    }
    Ok(())
}

/// The manager calls this only after taking exclusive custody. Read-only inspections never
/// remove another writer's proposed generation or temporary files.
pub(crate) fn recover(
    path: &Path,
    rules: &SiteDeclarationRules,
) -> Result<Site, SiteRepositoryError> {
    let loaded = read(path)?;
    validate_site(&loaded.site, rules)?;
    if let Some(private) = loaded.selected.as_ref().and_then(|g| g.secrets.as_ref()) {
        rules.validate_private(&loaded.site, private)?;
    }
    report_cleanup(clean_temporary_files(path));
    if loaded.stale {
        report_cleanup((|| {
            confirm_selector(path, &StdFileSystem)?;
            compact_file(path, &loaded.site.site_id, loaded.selected, &StdFileSystem)
        })());
    }
    Ok(loaded.site)
}

struct Loaded {
    site: Site,
    selected: Option<Generation>,
    stale: bool,
}

fn read(path: &Path) -> Result<Loaded, SiteRepositoryError> {
    let input = yaml::value_from_file(path).map_err(|error| match error {
        // An invalid inline declaration can put arbitrary input in parser diagnostics.
        yaml::RestrictedYamlError::Tag { .. }
        | yaml::RestrictedYamlError::YamlScanError(_)
        | yaml::RestrictedYamlError::YamlCodecError(_)
        | yaml::RestrictedYamlError::NonStringMapKey { .. } => {
            SiteRepositoryError::invalid_site("site.yaml contains malformed or unsupported YAML")
        }
        other => SiteRepositoryError::Yaml(other),
    })?;
    let site = Site::deserialize(&input).map_err(|source| {
        // The schema decoder quotes unexpected values. Only retain its detailed diagnostic
        // when no part of the input could be an inline credential.
        if may_contain_inline_secrets(&input) {
            SiteRepositoryError::SchemaMismatch(serde::de::Error::custom(
                "details withheld because the site may contain private values",
            ))
        } else {
            SiteRepositoryError::SchemaMismatch(source)
        }
    })?;
    selected(path, site).map_err(SiteRepositoryError::InvalidSite)
}

fn may_contain_inline_secrets(input: &serde_json::Value) -> bool {
    match input {
        serde_json::Value::Object(fields) => fields.iter().any(|(name, value)| {
            let name = name.replace('_', "").to_ascii_lowercase();
            matches!(
                name.as_str(),
                "upstreamdesiredconfiguration"
                    | "engineparametervalues"
                    | "profileengineparameterdefaults"
                    | "customargumenttokens"
                    | "desiredlaunchplan"
                    | "parametervalues"
                    | "secretattachments"
                    | "secretgeneration"
                    | "huggingfacetoken"
            ) || may_contain_inline_secrets(value)
        }),
        serde_json::Value::Array(items) => items.iter().any(may_contain_inline_secrets),
        _ => false,
    }
}

fn selected(path: &Path, site: Site) -> anyhow::Result<Loaded> {
    let mut generations = read_private(path, &site.site_id)?;
    let selected = if let Some(id) = &site.secret_generation {
        let index = generations
            .iter()
            .position(|g| &g.id == id)
            .context("site requires a missing private generation")?;
        Some(generations.swap_remove(index))
    } else {
        None
    };
    validate_pair(
        &site,
        selected
            .as_ref()
            .and_then(|g| g.secrets.as_ref())
            .unwrap_or(&SiteSecrets::default()),
    )?;
    Ok(Loaded {
        site,
        selected,
        stale: !generations.is_empty(),
    })
}

fn read_private(path: &Path, site_id: &str) -> anyhow::Result<Vec<Generation>> {
    let private = path.with_file_name(PRIVATE_FILE);
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&private)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("open site secrets without following links"),
    };
    protected_directory(path)?;
    ensure!(
        private_metadata(&file.metadata().context("inspect site secrets")?, owner()),
        "site secrets must be a regular file owned by this account with mode 0600; check ownership and run chmod 600 on {PRIVATE_FILE}"
    );
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .context("read site secrets")?;
    // Decoder errors can include the offending input. Never retain one as a source.
    let private: SiteSecretsFile =
        yaml::from_str(&contents).map_err(|_| anyhow!("cannot decode site secrets"))?;
    ensure!(
        private.site_id == site_id,
        "private configuration belongs to another site"
    );
    ensure!(
        (1..=2).contains(&private.generations.len())
            && private.generations.iter().all(|g| g.id.len() == 32
                && g.id.bytes().all(|b| b.is_ascii_hexdigit())
                && g.secrets
                    .as_ref()
                    .is_some_and(|s| s != &SiteSecrets::default()))
            && private
                .generations
                .windows(2)
                .all(|pair| pair[0].id != pair[1].id)
            && private.checksum == checksum(&private),
        "site secrets are corrupt"
    );
    Ok(private.generations)
}

fn protected_directory(path: &Path) -> anyhow::Result<()> {
    let metadata = fs::symlink_metadata(path.parent().context("site has no directory")?)
        .context("inspect site directory")?;
    ensure!(
        metadata.is_dir() && metadata.uid() == owner() && metadata.mode() & 0o022 == 0,
        "site directory must belong to this account and not be writable by others"
    );
    Ok(())
}

fn private_metadata(metadata: &fs::Metadata, uid: u32) -> bool {
    metadata.is_file()
        && metadata.uid() == uid
        && metadata.nlink() == 1
        && metadata.mode() & 0o7777 == 0o600
}

fn owner() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

fn stage(
    path: &Path,
    site: &Site,
    secrets: &SiteSecrets,
    fs: &dyn FileSystem,
) -> anyhow::Result<(String, Option<Generation>, bool)> {
    // Accepted memory may be several failed saves ahead of disk. Only disk tells us which
    // generation a crash must preserve, particularly after an unconfirmed YAML rename.
    let loaded = read(path).context("resolve the current private generation")?;
    ensure!(
        loaded.site.site_id == site.site_id,
        "cannot publish a different site"
    );
    validate_pair(site, secrets)?;
    let mut generations = Vec::from_iter(loaded.selected);
    let mut compact = loaded.stale;
    if loaded.stale || site.secret_generation.is_some() || !generations.is_empty() {
        protected_directory(path)?;
        confirm_selector(path, fs)?;
    }
    let mut changed = false;
    if let Some(id) = &site.secret_generation {
        if let Some(old) = generations.first().filter(|old| old.id == *id) {
            ensure!(
                old.secrets.as_ref() == Some(secrets),
                "private generation reused with different values"
            );
        } else {
            changed = true;
            compact = !generations.is_empty();
            generations.push(Generation {
                id: id.clone(),
                secrets: Some(secrets.clone()),
            });
        }
    } else {
        compact |= !generations.is_empty();
        generations.clear();
    }
    let yaml = yaml::to_string(site).map_err(|_| anyhow!("cannot serialize site declaration"))?;
    if changed {
        write_private(path, &site.site_id, &generations, fs)?;
    }
    Ok((yaml, generations.pop(), compact))
}

fn confirm_selector(path: &Path, fs: &dyn FileSystem) -> anyhow::Result<()> {
    fs.sync_directory(path.parent().context("site has no directory")?)
        .context("confirm the current site generation")
}

fn compact_file(
    path: &Path,
    site_id: &str,
    selected: Option<Generation>,
    fs: &dyn FileSystem,
) -> anyhow::Result<()> {
    if let Some(generation) = selected {
        return write_private(path, site_id, &[generation], fs);
    }
    fs::remove_file(path.with_file_name(PRIVATE_FILE)).context("remove obsolete site secrets")?;
    confirm_selector(path, fs)
}

fn write_private(
    path: &Path,
    site_id: &str,
    generations: &[Generation],
    fs: &dyn FileSystem,
) -> anyhow::Result<()> {
    let mut file = SiteSecretsFile {
        site_id: site_id.to_owned(),
        generations: generations.to_vec(),
        checksum: String::new(),
    };
    file.checksum = checksum(&file);
    let contents = yaml::to_string(&file).map_err(|_| anyhow!("cannot serialize site secrets"))?;
    atomic::persist_bytes(fs, &path.with_file_name(PRIVATE_FILE), contents.as_bytes())
        .context("write site secrets")
}

fn checksum(file: &SiteSecretsFile) -> String {
    // No maps: the protobuf encoding preserves the ordered records across YAML decoding.
    let mut input = file.clone();
    input.checksum.clear();
    hex::encode(Sha256::digest(input.encode_to_vec()))
}

fn report_cleanup(result: anyhow::Result<()>) {
    if let Err(error) = result {
        tracing::warn!(event_kind = "site_secret_cleanup_failed", error = %error, "Obsolete site secrets could not be removed; cleanup will retry");
    }
}

fn clean_temporary_files(path: &Path) -> anyhow::Result<()> {
    let parent = path.parent().context("site has no directory")?;
    let private_prefix = format!(".{PRIVATE_FILE}.");
    for entry in fs::read_dir(parent).context("inspect interrupted site writes")? {
        let entry = entry.context("inspect interrupted site write")?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((pid, sequence)) = name
            .strip_prefix(&private_prefix)
            .or_else(|| name.strip_prefix(".site.yaml."))
            .and_then(|s| s.strip_suffix(".tmp"))
            .and_then(|s| s.split_once('.'))
        else {
            continue;
        };
        if pid.parse::<u32>().is_ok() && sequence.parse::<u64>().is_ok() {
            protected_directory(path)?;
            ensure!(
                private_metadata(&fs::symlink_metadata(entry.path())?, owner()),
                "unexpected site secret staging file"
            );
            fs::remove_file(entry.path()).context("remove interrupted site secrets")?;
        }
    }
    Ok(())
}
#[cfg(test)]
pub(crate) mod tests;
