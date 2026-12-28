//! Telemetry record commands, exposed as `dotc dev telemetry`.
//!
//! `fit` reads the launch and memory lines of one or more telemetry directories, for example one copied from each
//! host, and fits a model binding's sizing equation on one hardware class: one joint solution,
//! one fit per group of option choices, and the constants proposed for the binding with their
//! margin and a block ready to paste. `check` compares the stored constants with the same records.
//! Both print one JSON envelope and change nothing.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use dotcore::{
    sizing_fit::{
        FitEquation, FitRequest, ObservedQuantity, SeriesSelection,
        candidate::SizingCandidate,
        check, fit, memory_lines_without_launch,
        strict::{EvidenceManifest, check_strict_with_training, fit_strict},
    },
    telemetry::{MalformedTelemetryLine, RecordLines, TELEMETRY_DIR},
};
use dotcore_catalog::{Catalog, CatalogModelId, OciArtifactPolicy};
use dotcore_proto::dotcore::telemetry::record::v1::RecordLine;
use serde_json::json;

use crate::RootPathArgs;

const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub(crate) struct TelemetryCommand {
    #[command(subcommand)]
    command: Option<TelemetryAction>,
}

#[derive(Debug, Subcommand)]
enum TelemetryAction {
    /// Assess planned measurements and explain which results can support sizing
    ///
    /// Supply the saved chat plan and telemetry directories or a frozen workload package.
    Assess {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long = "telemetry-dir", required_unless_present = "validate_only")]
        directories: Vec<PathBuf>,
        /// Check a frozen workload plan without reading receipts or measurements.
        #[arg(long, conflicts_with_all = ["directories","receipts","before_attempt"])]
        validate_only: bool,
        /// Closed receipt directory under the workload package root.
        #[arg(long)]
        receipts: Option<PathBuf>,
        /// Check only prerequisites and cleanup before this attempt.
        #[arg(long, requires = "receipts")]
        before_attempt: Option<String>,
        #[arg(long, env = "DOTCORE_DEV_CATALOG_DIR")]
        development_catalog: Option<PathBuf>,
    },
    /// Fit a model binding's sizing constants from recorded launch and memory lines
    ///
    /// Fit controlled scenarios separately from readings at ready. A controlled launch needs one
    /// fully sampled scenario with verified load. Use check to see overruns in other observations.
    Fit(FitArgs),

    /// Check a model binding's sizing constants against recorded launch and memory lines
    ///
    /// Fails when a record reads above the estimate, a unified memory record has no total memory use
    /// reading, or no usable sizing evidence is found.
    Check(CheckArgs),
}

#[derive(Debug, Args)]
struct FitArgs {
    #[command(flatten)]
    selection: SelectionArgs,
    /// Ad hoc equation to fit instead of a catalog estimate; may use `${vllm.<fact>}`.
    #[arg(long, conflicts_with = "estimate")]
    equation: Option<String>,
    /// Parameter to fit; repeat for each. Defaults to the binding constants the estimate's equation
    /// uses, leaving out those no record exercises.
    #[arg(long = "parameter", action = clap::ArgAction::Append)]
    parameters: Vec<String>,
}

#[derive(Debug, Args)]
struct CheckArgs {
    /// Read a frozen sizing-only candidate instead of checking catalog constants.
    #[arg(long, required_if_eq("print_candidate_digest", "true"))]
    candidate: Option<PathBuf>,
    /// Print the candidate digest and, if supplied, the training manifest digest without reading records.
    #[arg(long, conflicts_with = "manifest")]
    print_candidate_digest: bool,
    /// Read the separate training experiment for a scoped allowance check or print its digest.
    #[arg(long, requires = "candidate")]
    training_manifest: Option<PathBuf>,
    #[command(flatten)]
    selection: SelectionArgs,
}

/// Records, catalog, and binding a fit or check reads.
#[derive(Debug, Args)]
struct SelectionArgs {
    /// Read this directory instead of DOTCORE_TELEMETRY_DIR or the configured site's telemetry.
    /// Repeat to merge directories.
    #[arg(long = "telemetry-dir")]
    telemetry_dirs: Vec<PathBuf>,
    /// Strict experiment criteria and the exact record IDs assigned to each expected cell. Its
    /// phase is ready or ready_to_stop for ordinary deployments, active or scenario for controlled
    /// launches, and its quantity is attributed_bytes, host_bytes (dedicated GPUs) or
    /// synchronized_total (unified memory).
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Independently verified revision of a copied master catalog. The bundled catalog can
    /// use its packaged revision. A manifest or candidate cannot establish catalog provenance.
    #[arg(long, requires = "manifest")]
    catalog_revision: Option<String>,
    #[arg(long, env = "DOTCORE_DEV_CATALOG_DIR")]
    development_catalog: Option<PathBuf>,
    #[arg(long)]
    model_id: String,
    #[arg(long)]
    configuration_id: String,
    /// Supported hardware class of the configuration whose sizing to read; records that name no
    /// hardware class are left out.
    #[arg(long)]
    hardware_class_id: String,
    #[arg(long)]
    binding_id: String,
    /// Engine release of the configuration's line to fit or check on: its default, candidate or a
    /// pinned release. Records count on it and on the releases its line says hold memory the same
    /// way. Without it, the release the configuration resolves to.
    #[arg(long)]
    engine_release_id: Option<String>,
    /// Catalog estimate of the binding.
    #[arg(long, default_value = "acceleratorMemory")]
    estimate: String,
    /// Value to predict: attributed-bytes, host-bytes, total-memory-use, vllm.<fact>, or
    /// engine.<parameter>. Use host-bytes with the hostMemory estimate on dedicated GPUs.
    /// Use total-memory-use to fit controlled unified memory when the GPU reading measures only
    /// accelerator allocations.
    #[arg(long)]
    observed: Option<String>,
    /// Series of the binding to read: `none`, `all`, or comma-separated auxiliary artifact ids.
    /// Repeat once per named series.
    #[arg(long = "series", action = clap::ArgAction::Append, value_name = "ARTIFACT_IDS|ALL")]
    series: Vec<String>,
    /// Read records launched with custom arguments too; they are skipped and listed by default.
    #[arg(long)]
    include_custom_argument_records: bool,
}

impl TelemetryCommand {
    pub(crate) async fn dispatch(self, paths: &RootPathArgs) -> Result<()> {
        match self.command {
            Some(TelemetryAction::Fit(args)) => fit_command(paths, args),
            Some(TelemetryAction::Check(args)) => check_command(paths, args),
            Some(TelemetryAction::Assess {
                plan,
                directories,
                validate_only,
                receipts,
                before_attempt,
                development_catalog,
            }) => {
                use dotcore::sizing_fit::assessment::{Attempt, assess, read_plan};
                let bytes = read_plan(&plan);
                if validate_only
                    || before_attempt.is_some()
                    || receipts.is_some()
                    || !bytes.as_ref().is_ok_and(|bytes| {
                        bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'[')
                    })
                {
                    let result = bytes.and_then(|bytes| {
                        workload_assessment(
                            paths,
                            &plan,
                            &bytes,
                            &directories,
                            receipts.as_deref(),
                            before_attempt.as_deref(),
                            development_catalog.is_some(),
                        )
                    });
                    let report = result.unwrap_or_else(
                        |reason| json!({"suite":"workload-v1","reason":reason,"passed":false}),
                    );
                    let passed = if validate_only {
                        report["valid"] == true
                    } else if before_attempt.is_some() {
                        report["gate"]["allowed"] == true
                    } else {
                        report["passed"] == true
                    };
                    println!(
                        "{}",
                        json!({"format_version":FORMAT_VERSION,"operation":"assess","result":if passed {"passed"} else {"not_passed"},"payload":{"assess":report}})
                    );
                    if !passed {
                        bail!("workload assessment did not pass");
                    }
                    return Ok(());
                }
                let attempts: Vec<Attempt> =
                    serde_json::from_slice(&bytes.map_err(anyhow::Error::msg)?)
                        .context("invalid chat measurement plan")?;
                let catalog = dotcore::composition::load_catalog(
                    &paths.master_catalog()?,
                    development_catalog.as_deref(),
                    OciArtifactPolicy::Development,
                )
                .context("load catalog for measurement assessment")?;
                let read =
                    RecordLines::read_evidence(&directories).context("read controlled evidence")?;
                let records = ReadLines {
                    lines: read.lines.into_iter().map(|r| r.line).collect(),
                    malformed: read.malformed,
                };
                let report =
                    assess(&catalog, &attempts, &records.lines).map_err(anyhow::Error::msg)?;
                let passed = records.malformed.is_empty()
                    && memory_lines_without_launch(&records.lines) == 0
                    && report.iter().all(|r| r["status"] == "passed");
                print_envelope(
                    "assess",
                    if passed { "passed" } else { "not_passed" },
                    &records,
                    json!(report),
                );
                if !passed {
                    bail!("planned measurements failed or evidence is incomplete");
                }
                Ok(())
            }
            None => bail!("telemetry command requires an action"),
        }
    }
}

fn workload_assessment(
    paths: &RootPathArgs,
    plan_path: &Path,
    bytes: &[u8],
    directories: &[PathBuf],
    receipts: Option<&Path>,
    before: Option<&str>,
    development_catalog: bool,
) -> Result<serde_json::Value, &'static str> {
    use dotcore::{sizing_fit::assessment::assess_workload, telemetry::workload::Plan};
    let plan = Plan::parse(bytes).map_err(|_| "invalid_plan")?;
    let root = match directories {
        [] => plan_path.parent().unwrap_or(Path::new(".")),
        [root] if receipts == Some(root.join("receipts").as_path()) => root,
        _ => return Err("invalid_package"),
    };
    let (revision, bundled) = crate::config::workload_provenance();
    let revision = revision.ok_or("unknown_build")?;
    let master = paths.master_catalog().map_err(|_| "missing_catalog")?;
    if development_catalog
        || !bundled
            .and_then(|p| p.canonicalize().ok())
            .is_some_and(|p| master.canonicalize().is_ok_and(|m| p == m))
    {
        return Err("catalog_override");
    }
    let catalog = dotcore::composition::load_catalog(&master, None, OciArtifactPolicy::Development)
        .map_err(|_| "invalid_catalog")?
        .with_revision(Some(revision.clone()));
    Ok(assess_workload(
        &catalog,
        &revision,
        &plan,
        root,
        before,
        directories.is_empty(),
    ))
}

fn fit_command(paths: &RootPathArgs, args: FitArgs) -> Result<()> {
    if args.equation.is_some() && args.parameters.is_empty() {
        bail!("an inline --equation requires at least one --parameter to fit");
    }
    let equation = match args.equation {
        Some(equation) => FitEquation::Inline(equation),
        None => FitEquation::Estimate(args.selection.estimate.clone()),
    };
    let manifest = read_manifest(&args.selection)?;
    let mut request = request(&args.selection, equation, args.parameters)?;
    if let Some(manifest) = manifest.as_ref() {
        request.observed = manifest.quantity.into();
    }
    let (catalog, records) = read_inputs(paths, &args.selection, manifest.as_ref())?;
    if let Some(manifest) = manifest {
        let mut report = fit_strict(&catalog, &request, &manifest, &records.lines);
        report
            .evidence
            .note_malformed_lines(records.malformed.len());
        if !report.evidence.passed() {
            report.fit = None;
        }
        return print_strict("fit", report.evidence.passed(), &records, json!(report));
    }
    let report = fit(&catalog, &request, &records.lines).context("fit sizing constants")?;
    print_envelope("fit", "success", &records, json!(report));
    Ok(())
}

fn check_command(paths: &RootPathArgs, args: CheckArgs) -> Result<()> {
    let training: Option<EvidenceManifest> = args
        .training_manifest
        .as_deref()
        .map(read_json)
        .transpose()?;
    if args.print_candidate_digest {
        let path = args
            .candidate
            .as_deref()
            .context("--print-candidate-digest requires --candidate")?;
        let candidate: SizingCandidate = read_json(path)?;
        println!(
            "{}",
            json!({
                "format_version": FORMAT_VERSION, "operation": "check", "result": "success",
                "payload": { "candidate_digest": candidate.digest()?,
                    "training_manifest_digest": training.as_ref().map(EvidenceManifest::digest).transpose()? },
            })
        );
        return Ok(());
    }
    let manifest = read_manifest(&args.selection)?;
    if let (Some(manifest), Some(candidate)) = (manifest.as_ref(), args.candidate.as_deref()) {
        let candidate: SizingCandidate = read_json(candidate)?;
        let (catalog, records) = read_inputs(paths, &args.selection, Some(manifest))?;
        let mut report = check_strict_with_training(
            &catalog,
            &candidate,
            manifest,
            training.as_ref(),
            &records.lines,
        );
        let malformed = records.malformed.len();
        report.evidence.note_malformed_lines(malformed);
        if let Some(training) = &mut report.training {
            training.note_malformed_lines(malformed);
        }
        return print_strict("check", report.evidence.passed(), &records, json!(report));
    }
    if manifest.is_some() || args.candidate.is_some() {
        bail!("strict check requires both --manifest and --candidate");
    }
    let equation = FitEquation::Estimate(args.selection.estimate.clone());
    let request = request(&args.selection, equation, Vec::new())?;
    let (catalog, records) = read_inputs(paths, &args.selection, None)?;
    let report =
        check(&catalog, &request, &records.lines).context("check stored sizing constants")?;
    let failure = report.failure();
    let result = if failure.is_some() {
        "failure"
    } else {
        "success"
    };
    print_envelope("check", result, &records, json!(report));
    match failure {
        Some(failure) => bail!("the stored sizing constants fail the records: {failure}"),
        None => Ok(()),
    }
}

fn read_manifest(selection: &SelectionArgs) -> Result<Option<EvidenceManifest>> {
    let Some(path) = selection.manifest.as_deref() else {
        return Ok(None);
    };
    let manifest: EvidenceManifest = read_json(path)?;
    let target = &manifest.target;
    if selection.model_id != target.model_id
        || selection.configuration_id != target.configuration_id
        || selection.binding_id != target.binding_id
        || selection.hardware_class_id != target.hardware_class_id
        || selection
            .engine_release_id
            .as_ref()
            .is_some_and(|release| *release != target.engine_release_id)
    {
        bail!("command selection does not match the manifest target");
    }
    if selection.development_catalog.is_some() || selection.include_custom_argument_records {
        bail!("strict comparisons require an unmodified master catalog and no custom arguments");
    }
    if !selection.series.is_empty() {
        bail!("strict comparison takes artifact series from the manifest, not --series");
    }
    if let Some(observed) = selection.observed.as_deref()
        && observed.parse::<ObservedQuantity>()? != manifest.quantity.into()
    {
        bail!("--observed does not match the manifest quantity");
    }
    Ok(Some(manifest))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Result<T> {
    let input = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    serde_json::from_reader(std::io::BufReader::new(input))
        .with_context(|| format!("read {}", path.display()))
}

fn print_strict(
    operation: &str,
    passed: bool,
    records: &ReadLines,
    report: serde_json::Value,
) -> Result<()> {
    print_envelope(
        operation,
        if passed { "success" } else { "failure" },
        records,
        report,
    );
    if !passed {
        bail!("strict sizing {operation} did not establish every expected claim");
    }
    Ok(())
}

fn request(
    selection: &SelectionArgs,
    equation: FitEquation,
    parameters: Vec<String>,
) -> Result<FitRequest> {
    Ok(FitRequest {
        model_id: selection.model_id.clone(),
        configuration_id: selection.configuration_id.clone(),
        hardware_class_id: selection.hardware_class_id.clone(),
        binding_id: selection.binding_id.clone(),
        equation,
        parameters,
        observed: selection
            .observed
            .as_deref()
            .unwrap_or("attributed-bytes")
            .parse::<ObservedQuantity>()?,
        series: SeriesSelection::from_values(&selection.series)?,
        include_custom_argument_records: selection.include_custom_argument_records,
        include_simulated_records: false,
    })
}

/// Launch and memory lines a fit or check reads, and the lines that couldn't be read.
struct ReadLines {
    lines: Vec<RecordLine>,
    malformed: Vec<MalformedTelemetryLine>,
}

/// Loads the catalog and reads the launch and memory lines, reporting malformed lines on stderr.
fn read_inputs(
    paths: &RootPathArgs,
    selection: &SelectionArgs,
    manifest: Option<&EvidenceManifest>,
) -> Result<(Catalog, ReadLines)> {
    let default_dir;
    let directories = if selection.telemetry_dirs.is_empty() {
        default_dir = paths.telemetry_dir()?.with_context(|| {
            format!(
                "no telemetry directory: pass --telemetry-dir, set {TELEMETRY_DIR}, or configure a site with --site-dir or DOTCORE_SITE_DIR"
            )
        })?;
        std::slice::from_ref(&default_dir)
    } else {
        &selection.telemetry_dirs
    };

    let master_catalog = paths.master_catalog()?;
    let catalog = dotcore::composition::load_catalog(
        &master_catalog,
        selection.development_catalog.as_deref(),
        OciArtifactPolicy::Development,
    )
    .context("load catalog for the telemetry read")?;
    let strict = manifest.is_some();
    let catalog = if strict {
        let (bundled_revision, bundled_root) = crate::config::workload_provenance();
        let bundled_revision = bundled_revision.filter(|_| {
            bundled_root
                .and_then(|root| root.canonicalize().ok())
                .is_some_and(|root| {
                    master_catalog
                        .canonicalize()
                        .is_ok_and(|selected| selected == root)
                })
        });
        if let (Some(explicit), Some(bundled)) = (&selection.catalog_revision, &bundled_revision)
            && explicit != bundled
        {
            bail!("--catalog-revision disagrees with the selected bundled catalog");
        }
        let revision = bundled_revision.or_else(|| selection.catalog_revision.clone())
            .filter(|value| !value.trim().is_empty())
            .context("strict comparison needs the bundled catalog or --catalog-revision for an independently verified copy")?;
        catalog.with_revision(Some(revision))
    } else if let Some(engine_release_id) = &selection.engine_release_id {
        catalog
            .with_engine_release(
                &CatalogModelId(selection.model_id.clone()),
                engine_release_id,
                dotcore::composition::catalog_validator(),
            )
            .context("select the engine release for the telemetry read")?
    } else {
        catalog
    };
    let read = if manifest.is_some_and(|m| m.phase.is_ordinary()) {
        RecordLines::read_serving_evidence(directories)
    } else if strict {
        RecordLines::read_evidence(directories)
    } else {
        RecordLines::read_launches_and_memory(directories)
    }
    .context("read telemetry records")?;
    let records = ReadLines {
        lines: read
            .lines
            .into_iter()
            .map(|recorded| recorded.line)
            .collect(),
        malformed: read.malformed,
    };
    for malformed in &records.malformed {
        eprintln!(
            "skipped malformed telemetry line {}:{}: {}",
            malformed.path.display(),
            malformed.line,
            malformed.message
        );
    }
    Ok((catalog, records))
}

/// Prints the envelope with its result, the report under the operation's name. Memory lines whose
/// launch line wasn't read can't be matched to a binding, so they are counted apart.
fn print_envelope(operation: &str, result: &str, records: &ReadLines, report: serde_json::Value) {
    let mut payload = json!({
        "record_count": records.lines.len(),
        "malformed_line_count": records.malformed.len(),
        "memory_lines_without_launch": memory_lines_without_launch(&records.lines),
    });
    payload[operation] = report;
    println!(
        "{}",
        json!({
            "format_version": FORMAT_VERSION,
            "operation": operation,
            "result": result,
            "payload": payload,
        })
    );
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{TelemetryAction, TelemetryCommand};

    #[derive(Parser)]
    struct Telemetry {
        #[command(flatten)]
        command: TelemetryCommand,
    }

    #[test]
    fn assessment_validation_is_distinct_from_replay_and_dispatch_gates() {
        let parse = |args: &[&str]| {
            Telemetry::try_parse_from(
                ["telemetry", "assess", "--plan", "plan.json"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        assert!(parse(&["--validate-only"]).is_ok());
        assert!(parse(&["--telemetry-dir", "run"]).is_ok());
        assert!(
            parse(&[
                "--telemetry-dir",
                "run",
                "--receipts",
                "run/receipts",
                "--before-attempt",
                "id"
            ])
            .is_ok()
        );
        assert!(parse(&["--validate-only", "--before-attempt", "id"]).is_err());
        assert!(parse(&["--before-attempt", "id"]).is_err());
    }

    #[test]
    fn fit_and_check_accept_default_and_explicit_directories() {
        let selection = |arguments: &[&str]| {
            let parsed = Telemetry::try_parse_from(
                [
                    "telemetry",
                    arguments[0],
                    "--model-id",
                    "model",
                    "--configuration-id",
                    "local",
                    "--hardware-class-id",
                    "nvidia",
                    "--binding-id",
                    "default",
                ]
                .into_iter()
                .chain(arguments[1..].iter().copied()),
            )
            .expect("telemetry arguments");
            match parsed.command.command {
                Some(TelemetryAction::Fit(args)) => args.selection,
                Some(TelemetryAction::Check(args)) => args.selection,
                None | Some(TelemetryAction::Assess { .. }) => {
                    panic!("expected a telemetry action")
                }
            }
        };

        for action in ["fit", "check"] {
            let defaults = selection(&[action]);
            assert!(defaults.telemetry_dirs.is_empty(), "{action}");
            assert_eq!(defaults.engine_release_id, None, "{action}");

            let explicit = selection(&[
                action,
                "--telemetry-dir",
                "/telemetry",
                "--telemetry-dir",
                "/other",
                "--engine-release-id",
                "release-two",
            ]);
            assert_eq!(
                explicit.telemetry_dirs,
                ["/telemetry", "/other"].map(std::path::PathBuf::from),
                "{action}"
            );
            assert_eq!(
                explicit.engine_release_id.as_deref(),
                Some("release-two"),
                "{action}"
            );
        }
    }
}
