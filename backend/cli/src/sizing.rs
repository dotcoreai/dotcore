//! `dotc dev sizing`: the maintainer's sizing work list, read from the master catalog.
//!
//! The list works without a site or a running server. It prints the catalog's support rows in
//! sizing work order: each model profile on each hardware class it runs on, with the binding whose
//! sizing it shows, the step that takes that sizing further, the release it runs and where it is
//! recommended. Rows that need no work are left out unless asked for.

use std::collections::BTreeMap;

use anyhow::Result;
use clap::{Args, Subcommand};
use dotcore_catalog::Catalog;
use dotcore_proto::dotcore::{
    catalog::v1::UseCase,
    model::v1::{
        CatalogRecommendationPosition, CatalogSupportRow, ListCatalogSupportResponse, SizingLevel,
        SizingWorkStep,
    },
};

use crate::{
    RootPathArgs,
    hardware::load_catalog,
    output::{OutputFormat, present, write_yaml},
    terminal::Message,
};

/// How many recommendation positions a row's table cell names before it counts the rest.
const POSITIONS_SHOWN: usize = 2;

/// Commands that read the catalog's sizing state, with no site involved.
#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub struct SizingCommand {
    #[command(subcommand)]
    command: Option<SizingSubcommand>,
}

/// Actions supported by the sizing command group.
#[derive(Debug, Subcommand)]
enum SizingSubcommand {
    /// List the catalog's sizing work in the order to do it
    ///
    /// Each row is one model profile on one hardware class, with the sizing of the profile's
    /// default weights. Rows with nothing left to do are hidden unless asked for.
    List(ListArgs),
}

/// Arguments of `dotc dev sizing list`.
#[derive(Debug, Args)]
struct ListArgs {
    /// Only rows whose configuration runs this engine line.
    #[arg(long, value_name = "ENGINE_LINE")]
    engine_line: Option<String>,

    /// Only rows on this hardware class or one related to it: narrower, wider or equal.
    #[arg(long, value_name = "HARDWARE_CLASS")]
    hardware_class: Option<String>,

    /// Also list rows that need no work.
    #[arg(long)]
    all: bool,
}

impl SizingCommand {
    pub(crate) fn dispatch(self, paths: &RootPathArgs, format: OutputFormat) -> Result<()> {
        match self.command {
            Some(SizingSubcommand::List(arguments)) => list(paths, &arguments, format),
            None => anyhow::bail!("dev sizing command requires an action"),
        }
    }
}

/// Prints the sizing work list of the master catalog on stdout.
fn list(paths: &RootPathArgs, arguments: &ListArgs, format: OutputFormat) -> Result<()> {
    let catalog = load_catalog(&paths.master_catalog()?)?;
    let work = work_list(&catalog, arguments);
    match format {
        OutputFormat::Yaml => write_yaml(&work),
        OutputFormat::Human => present(&[render(&catalog, &work)]),
    }
}

/// The catalog's support rows in work order, narrowed by the arguments. The declared
/// recommendation lists and the engine releases stay out: each row names where it is recommended
/// and the release it runs.
fn work_list(catalog: &Catalog, arguments: &ListArgs) -> ListCatalogSupportResponse {
    let rows = catalog
        .list_catalog_support()
        .rows
        .into_iter()
        .filter(|row| arguments.all || row.work_rank > 0)
        .filter(|row| {
            arguments
                .engine_line
                .as_ref()
                .is_none_or(|line| &row.engine_line_id == line)
        })
        .filter(|row| {
            arguments.hardware_class.as_ref().is_none_or(|class| {
                row.related_hardware_class_ids
                    .iter()
                    .any(|related| related == class)
            })
        })
        .collect();
    ListCatalogSupportResponse {
        rows,
        ..ListCatalogSupportResponse::default()
    }
}

/// Lays the rows out as one table, best work first.
fn render(catalog: &Catalog, work: &ListCatalogSupportResponse) -> Message {
    if work.rows.is_empty() {
        return Message::Info("No sizing work".to_owned());
    }
    let names = catalog
        .list_model_releases()
        .into_iter()
        .map(|model| (model.model_id, model.display_name))
        .collect::<BTreeMap<_, _>>();
    let rows = work
        .rows
        .iter()
        .map(|row| {
            let model = names
                .get(&row.model_id)
                .filter(|name| !name.is_empty())
                .unwrap_or(&row.model_id);
            vec![
                rank_label(row),
                step_label(row.next_step()).to_owned(),
                model.clone(),
                row.profile_id.clone(),
                row.binding_id.clone(),
                row.hardware_class_id.clone(),
                row.engine_release_id.clone(),
                level_label(row).to_owned(),
                date_label(row),
                recommended_label(&row.recommended_in),
            ]
        })
        .collect();
    Message::Table {
        header: [
            "RANK",
            "NEXT STEP",
            "MODEL",
            "PROFILE",
            "BINDING",
            "HARDWARE CLASS",
            "ENGINE RELEASE",
            "SIZING",
            "SIZING DATE",
            "RECOMMENDED IN",
        ]
        .map(str::to_owned)
        .to_vec(),
        rows,
    }
}

fn rank_label(row: &CatalogSupportRow) -> String {
    if row.work_rank == 0 {
        "-".to_owned()
    } else {
        row.work_rank.to_string()
    }
}

fn step_label(step: SizingWorkStep) -> &'static str {
    match step {
        SizingWorkStep::Size => "Size",
        SizingWorkStep::Fit => "Fit",
        SizingWorkStep::None | SizingWorkStep::Unspecified => "-",
    }
}

fn level_label(row: &CatalogSupportRow) -> &'static str {
    match row.sizing_status.as_ref().map(|status| status.level()) {
        Some(SizingLevel::Rough) => "rough",
        Some(SizingLevel::Fitted) => "fitted",
        Some(SizingLevel::NotSized | SizingLevel::Unspecified) | None => "not sized",
    }
}

/// The date of the row's sizing; a dash when it isn't sized.
fn date_label(row: &CatalogSupportRow) -> String {
    if row.sizing_date.is_empty() {
        "-".to_owned()
    } else {
        row.sizing_date.clone()
    }
}

/// The best recommendation positions of a row, as `<class> <use case> #<position>`.
fn recommended_label(positions: &[CatalogRecommendationPosition]) -> String {
    if positions.is_empty() {
        return "-".to_owned();
    }
    let mut shown = positions
        .iter()
        .take(POSITIONS_SHOWN)
        .map(|position| {
            format!(
                "{} {} #{}",
                position.hardware_class_id,
                use_case_label(position.use_case()),
                position.position
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    if positions.len() > POSITIONS_SHOWN {
        shown.push_str(&format!(" +{}", positions.len() - POSITIONS_SHOWN));
    }
    shown
}

fn use_case_label(use_case: UseCase) -> &'static str {
    match use_case {
        UseCase::Coding => "coding",
        UseCase::ChatAssistant => "chat",
        UseCase::ImageGeneration => "image",
        UseCase::Unspecified => "other",
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use dotcore_catalog::{
        OciArtifactPolicy,
        test_support::{
            ACCEPT_ENGINE_DECLARATIONS, FITTED_BINDING_SIZING, add_fast_sizing_profile,
            create_empty_catalog_source, temporary_catalog_root, write_hardware_classes,
            write_sizing_engine, write_sizing_model_with,
        },
    };

    use super::*;

    const SIZING: &str = "    sizing:\n      estimates:\n        acceleratorMemory:\n          unit: bytes\n          equation: \"${total-context}\"\n";
    const ROUGH: &str = "        evidence: { level: ROUGH, engineReleaseId: \"fixture-engine\", date: 2026-11-01 }\n        bindingSizing:\n          - bindingId: \"sized\"\n          - bindingId: \"second\"\n";

    fn arguments() -> ListArgs {
        ListArgs {
            engine_line: None,
            hardware_class: None,
            all: false,
        }
    }

    /// Writes one model with the fixture's configuration under `model_id`, its sizing marked by
    /// `support_sizing` on the `nvidia` class; with `fast`, a second profile defaults to the other
    /// binding.
    fn write_model(root: &std::path::Path, model_id: &str, support_sizing: &str, fast: bool) {
        let sizing = if support_sizing.is_empty() {
            ""
        } else {
            SIZING
        };
        write_sizing_model_with(
            root,
            sizing,
            support_sizing,
            &format!(
                "      values:\n{}",
                dotcore_catalog::test_support::SIZING_ENGINE_CACHE_DEFAULT
            ),
        );
        if fast {
            add_fast_sizing_profile(root);
        }
        let model = fs::read_to_string(root.join("models/fixture.yaml")).expect("fixture model");
        fs::remove_file(root.join("models/fixture.yaml")).expect("fixture model removal");
        fs::write(
            root.join(format!("models/{model_id}.yaml")),
            model
                .replace("fixture-model", model_id)
                .replace("Fixture model", &format!("Model {model_id}")),
        )
        .expect("renamed fixture model");
    }

    /// Models named so that identity order is the reverse of the work order; the rough one has two
    /// profiles, and the fitted one's record names a release its line retired.
    fn fixture() -> (std::path::PathBuf, Catalog) {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        fs::write(
            root.join("engine-lines/fixture-engine.yaml"),
            "engineLineId: \"fixture-engine\"\ndefault: \"fixture-engine\"\nretired: [\"retired-engine\"]\n",
        )
        .expect("engine line with a retired release");
        write_hardware_classes(&root);
        write_model(
            &root,
            "b-fitted",
            &FITTED_BINDING_SIZING.replace("\"fixture-engine\"", "\"retired-engine\""),
            false,
        );
        write_model(&root, "c-rough", ROUGH, true);
        write_model(&root, "d-not-sized", "", false);
        let catalog = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("sizing work fixture catalog");
        (root, catalog)
    }

    fn table(message: Message) -> (Vec<String>, Vec<Vec<String>>) {
        match message {
            Message::Table { header, rows } => (header, rows),
            other => panic!("expected a table, got {other:?}"),
        }
    }

    #[test]
    fn the_table_keeps_the_work_order_and_hides_rows_without_work() {
        let (root, catalog) = fixture();

        let work = work_list(&catalog, &arguments());
        let (header, rows) = table(render(&catalog, &work));

        assert_eq!(
            header,
            [
                "RANK",
                "NEXT STEP",
                "MODEL",
                "PROFILE",
                "BINDING",
                "HARDWARE CLASS",
                "ENGINE RELEASE",
                "SIZING",
                "SIZING DATE",
                "RECOMMENDED IN",
            ]
        );
        let row = |cells: [&str; 10]| cells.map(str::to_owned).to_vec();
        assert_eq!(
            rows,
            [
                row([
                    "1",
                    "Size",
                    "Model d-not-sized",
                    "balanced",
                    "sized",
                    "nvidia",
                    "fixture-engine",
                    "not sized",
                    "-",
                    "-",
                ]),
                // Two profiles of one model: one row each, by profile, with its default binding.
                row([
                    "2",
                    "Fit",
                    "Model c-rough",
                    "balanced",
                    "sized",
                    "nvidia",
                    "fixture-engine",
                    "rough",
                    "2026-11-01",
                    "-",
                ]),
                row([
                    "3",
                    "Fit",
                    "Model c-rough",
                    "fast",
                    "second",
                    "nvidia",
                    "fixture-engine",
                    "rough",
                    "2026-11-01",
                    "-",
                ]),
            ]
        );
        // Same rows, same order as the catalog's own work order.
        let catalog_order = catalog
            .list_catalog_support()
            .rows
            .into_iter()
            .filter(|row| row.work_rank > 0)
            .map(|row| row.model_id)
            .collect::<Vec<_>>();
        assert_eq!(
            work.rows
                .iter()
                .map(|row| row.model_id.clone())
                .collect::<Vec<_>>(),
            catalog_order
        );

        let everything = work_list(
            &catalog,
            &ListArgs {
                all: true,
                ..arguments()
            },
        );
        // Fitted on a release its line retired: no step, and the table doesn't name that release.
        let (_, all_rows) = table(render(&catalog, &everything));
        assert_eq!(
            all_rows.last(),
            Some(&row([
                "-",
                "-",
                "Model b-fitted",
                "balanced",
                "sized",
                "nvidia",
                "fixture-engine",
                "fitted",
                "2026-11-01",
                "-",
            ]))
        );
        // The YAML document keeps the release the record names.
        let yaml = dotcore_proto::yaml::to_string(&everything).expect("work list YAML");
        assert!(
            yaml.contains("establishedOnEngineReleaseId: retired-engine"),
            "{yaml}"
        );
        fs::remove_dir_all(root).expect("catalog fixture cleanup");
    }

    #[test]
    fn filters_narrow_by_engine_line_and_related_hardware_class() {
        let (root, catalog) = fixture();

        let ids = |arguments: ListArgs| {
            work_list(&catalog, &arguments)
                .rows
                .into_iter()
                .map(|row| row.model_id)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            ids(ListArgs {
                engine_line: Some("other".to_owned()),
                ..arguments()
            }),
            Vec::<String>::new()
        );
        assert_eq!(
            ids(ListArgs {
                engine_line: Some("fixture-engine".to_owned()),
                ..arguments()
            }),
            ["d-not-sized", "c-rough", "c-rough"]
        );
        assert_eq!(
            ids(ListArgs {
                hardware_class: Some("apple".to_owned()),
                ..arguments()
            }),
            Vec::<String>::new()
        );
        assert_eq!(
            ids(ListArgs {
                hardware_class: Some("nvidia".to_owned()),
                ..arguments()
            }),
            ["d-not-sized", "c-rough", "c-rough"]
        );
        fs::remove_dir_all(root).expect("catalog fixture cleanup");
    }

    #[test]
    fn a_deprecated_model_is_listed_only_with_all_and_has_no_step() {
        let (root, _) = fixture();
        write_model(&root, "e-deprecated", "", false);
        let path = root.join("models/e-deprecated.yaml");
        let model = fs::read_to_string(&path).expect("deprecated fixture model");
        fs::write(&path, format!("deprecated: true\n{model}")).expect("deprecated marker");
        let catalog = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("catalog with a deprecated model");

        let ids = |arguments: ListArgs| {
            work_list(&catalog, &arguments)
                .rows
                .into_iter()
                .map(|row| (row.model_id.clone(), row.next_step()))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            ids(arguments()),
            [
                ("d-not-sized".to_owned(), SizingWorkStep::Size),
                ("c-rough".to_owned(), SizingWorkStep::Fit),
                ("c-rough".to_owned(), SizingWorkStep::Fit),
            ]
        );
        assert!(
            ids(ListArgs {
                all: true,
                ..arguments()
            })
            .contains(&("e-deprecated".to_owned(), SizingWorkStep::None))
        );
        fs::remove_dir_all(root).expect("catalog fixture cleanup");
    }
}
