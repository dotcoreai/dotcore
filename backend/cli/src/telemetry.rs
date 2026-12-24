//! Telemetry record commands, exposed as `dotc dev telemetry`.
//!
//! `fit` reads the launch and memory lines of one or more telemetry directories, for example one copied from each
//! host, and fits a model binding's sizing equation on one hardware class: one joint solution,
//! one fit per group of option choices, and the constants proposed for the binding with their
//! margin and a block ready to paste. `check` compares the stored constants with the same records.
//! Both print one JSON envelope and change nothing.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use dotcore::{
    sizing_fit::{
        FitEquation, FitRequest, ObservedQuantity, SeriesSelection, check, fit,
        memory_lines_without_launch,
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
    /// Value to predict: attributed-bytes, total-memory-use, vllm.<fact>, or engine.<parameter>.
    /// Use total-memory-use to fit controlled unified memory when the GPU reading measures only
    /// accelerator allocations.
    #[arg(long, default_value = "attributed-bytes")]
    observed: String,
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
            None => bail!("telemetry command requires an action"),
        }
    }
}

fn fit_command(paths: &RootPathArgs, args: FitArgs) -> Result<()> {
    if args.equation.is_some() && args.parameters.is_empty() {
        bail!("an inline --equation requires at least one --parameter to fit");
    }
    let equation = match args.equation {
        Some(equation) => FitEquation::Inline(equation),
        None => FitEquation::Estimate(args.selection.estimate.clone()),
    };
    let request = request(&args.selection, equation, args.parameters)?;
    let (catalog, records) = read_inputs(paths, &args.selection)?;
    let report = fit(&catalog, &request, &records.lines).context("fit sizing constants")?;
    print_envelope("fit", "success", &records, json!(report));
    Ok(())
}

fn check_command(paths: &RootPathArgs, args: CheckArgs) -> Result<()> {
    let equation = FitEquation::Estimate(args.selection.estimate.clone());
    let request = request(&args.selection, equation, Vec::new())?;
    let (catalog, records) = read_inputs(paths, &args.selection)?;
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
        observed: selection.observed.parse::<ObservedQuantity>()?,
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
fn read_inputs(paths: &RootPathArgs, selection: &SelectionArgs) -> Result<(Catalog, ReadLines)> {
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
    let catalog = match &selection.engine_release_id {
        Some(engine_release_id) => catalog
            .with_engine_release(
                &CatalogModelId(selection.model_id.clone()),
                engine_release_id,
                dotcore::composition::catalog_validator(),
            )
            .context("select the engine release for the telemetry read")?,
        None => catalog,
    };
    let read =
        RecordLines::read_launches_and_memory(directories).context("read telemetry records")?;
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
                None => panic!("expected a telemetry action"),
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
