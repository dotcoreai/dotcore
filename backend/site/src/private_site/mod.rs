//! The manager's on-disk site declarations and private configuration.
//!
//! One ordinary declaration selects the complete set of secret values it needs. The repository
//! and owners see only the joined site, never the storage references or a second authority.

use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use anyhow::{Context, anyhow, ensure};
use dotcore_proto::{dotcore::site::v1::Site, yaml};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    atomic::{self, FileSystem, StdFileSystem},
    persistence::{SiteFileWriter, SiteStorageError},
    repository::SiteRepositoryError,
    validation::{SiteDeclarationRules, validate_site},
};

const PRIVATE_FILE: &str = "secrets.json";
const REFERENCE: &str = "@secret:";

mod slots;

pub(crate) fn decode(path: &Path) -> Result<Site, SiteRepositoryError> {
    Ok(read(path)?.site)
}

/// Initial publication includes only a new site's declarations, never a populated site.
pub(crate) fn initial_yaml(site: &Site) -> Result<String, SiteRepositoryError> {
    let mut initial = site.clone();
    slots::join(&mut initial, &[]).map_err(SiteRepositoryError::InvalidSite)?;
    yaml::to_string(&initial).map_err(SiteRepositoryError::SerializeYaml)
}

/// Publishes one whole site under the manager's write lock. A private staging failure never
/// changes the selected declarations; only the ordinary declaration can commit a change.
pub(crate) fn publish(
    path: &Path,
    site: &Site,
    writer: &dyn SiteFileWriter,
) -> Result<(), SiteStorageError> {
    let fs = writer.filesystem();
    let (yaml, selected, compact) = stage(path, site, fs).map_err(SiteStorageError::Storage)?;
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
    let declaration = Declaration::deserialize(&input).map_err(|source| {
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
    join(path, declaration).map_err(SiteRepositoryError::InvalidSite)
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

fn join(path: &Path, mut declaration: Declaration) -> anyhow::Result<Loaded> {
    let mut generations = read_private(path, &declaration.site.site_id)?;
    let selected = if let Some(id) = declaration.generation {
        let index = generations
            .iter()
            .position(|generation| generation.id == id)
            .context("site requires a missing private generation")?;
        Some(generations.swap_remove(index))
    } else {
        None
    };
    slots::join(
        &mut declaration.site,
        selected
            .as_ref()
            .map_or(&[], |generation| generation.entries.as_slice()),
    )?;
    Ok(Loaded {
        site: declaration.site,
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
        "site secrets must be a regular file owned by this account with mode 0600; check ownership and run chmod 600 on secrets.json"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).context("read site secrets")?;
    // Decoder errors can include the offending input. Never retain one as a source.
    let private: PrivateFile =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("cannot decode site secrets"))?;
    ensure!(
        private.site_id == site_id,
        "private configuration belongs to another site"
    );
    ensure!(
        (1..=2).contains(&private.generations.len())
            && private.generations.iter().all(|g| g.id.len() == 32
                && g.id.bytes().all(|b| b.is_ascii_hexdigit())
                && !g.entries.is_empty())
            && private
                .generations
                .windows(2)
                .all(|pair| pair[0].id != pair[1].id)
            && private.checksum == checksum(site_id, &private.generations)?,
        "site secrets are corrupt"
    );
    for generation in &private.generations {
        unique(&generation.entries)?;
    }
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

fn unique(entries: &[Entry]) -> anyhow::Result<()> {
    let mut locations = BTreeSet::new();
    ensure!(
        entries
            .iter()
            .all(|entry| locations.insert(&entry.location)),
        "duplicate site secret reference"
    );
    Ok(())
}

fn stage(
    path: &Path,
    site: &Site,
    fs: &dyn FileSystem,
) -> anyhow::Result<(String, Option<Generation>, bool)> {
    // Accepted memory may be several failed saves ahead of disk. Only disk tells us which
    // generation a crash must preserve, particularly after an unconfirmed YAML rename.
    let loaded = read(path).context("resolve the current private generation")?;
    ensure!(
        loaded.site.site_id == site.site_id,
        "cannot publish a different site"
    );
    let mut declaration = Declaration {
        site: site.clone(),
        generation: None,
    };
    let entries = slots::split(&mut declaration.site)?;
    unique(&entries)?;
    let mut generations = Vec::from_iter(loaded.selected);
    let mut compact = loaded.stale;
    if loaded.stale || !entries.is_empty() || !generations.is_empty() {
        protected_directory(path)?;
        confirm_selector(path, fs)?;
    }
    let changed =
        !entries.is_empty() && generations.first().is_none_or(|old| old.entries != entries);
    if entries.is_empty() {
        compact |= !generations.is_empty();
        generations.clear();
    } else if changed {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).context("generate private site generation")?;
        let generation = Generation {
            id: hex::encode(nonce),
            entries,
        };
        ensure!(
            generations.iter().all(|g| g.id != generation.id),
            "duplicate private generation"
        );
        compact = !generations.is_empty();
        generations.push(generation);
    }
    declaration.generation = generations.last().map(|g| g.id.clone());
    let yaml =
        yaml::to_string(&declaration).map_err(|_| anyhow!("cannot serialize site declaration"))?;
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
    let bytes = serde_json::to_vec(&PrivateFile {
        site_id: site_id.to_owned(),
        generations,
        checksum: checksum(site_id, generations)?,
    })
    .map_err(|_| anyhow!("cannot serialize site secrets"))?;
    atomic::persist_bytes(fs, &path.with_file_name(PRIVATE_FILE), &bytes)
        .context("write site secrets")
}

fn checksum(site_id: &str, generations: &[Generation]) -> anyhow::Result<String> {
    let bytes = serde_json::to_vec(&(site_id, generations))
        .map_err(|_| anyhow!("cannot check site secrets"))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn report_cleanup(result: anyhow::Result<()>) {
    if let Err(error) = result {
        tracing::warn!(event_kind = "site_secret_cleanup_failed", error = %error, "Obsolete site secrets could not be removed; cleanup will retry");
    }
}

fn clean_temporary_files(path: &Path) -> anyhow::Result<()> {
    let parent = path.parent().context("site has no directory")?;
    for entry in fs::read_dir(parent).context("inspect interrupted site writes")? {
        let entry = entry.context("inspect interrupted site write")?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((pid, sequence)) = name
            .strip_prefix(".secrets.json.")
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

/// Storage-only extension to the ordinary declaration. A site without secrets has no selector.
#[derive(Serialize, Deserialize)]
struct Declaration {
    #[serde(rename = "secretGeneration", skip_serializing_if = "Option::is_none")]
    generation: Option<String>,
    #[serde(flatten)]
    site: Site,
}

/// The selected values and, during publication, at most one other generation.
/// The integrity check stays private and is never used as an identifier.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateFile<G = Vec<Generation>> {
    site_id: String,
    generations: G,
    checksum: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Generation {
    id: String,
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Entry {
    location: Location,
    value: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct Location {
    deployment: Option<String>,
    field: Field,
}

/// Each secret belongs to the site or to a specific field of one deployment.
/// New fields need a slot in both directions and protection in malformed-input diagnostics.
#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
enum Field {
    HuggingFaceToken,
    UpstreamKey,

    TailcatAddress,

    EngineParameter(String),

    ProfileDefault(String),

    CustomArgument(usize),

    LaunchLiteral(usize),

    ApplicationParameter(String),

    SecretAttachment {
        service: String,
        binding: String,
        environment: String,
    },
}

#[cfg(test)]
mod tests;
