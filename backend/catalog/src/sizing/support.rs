//! Answers how well the catalog supports each model configuration on each hardware class, and in
//! which order its sizing work should be done.
//!
//! Each support row is one configuration on one hardware class it supports, with its bindings'
//! sizing rolled up to the weakest, the profiles and recommendation entries that reach it, and the
//! next sizing step. Rows that need work are ranked catalog-wide by step (size, re-check, fit),
//! then by best recommendation position, then by model intelligence, a model with no
//! score first. The declared recommendation lists come with the rows each entry resolves to, and
//! each live engine release with the setups it lists and their sizing on it, so a maintainer sees
//! what is left to size before a release can become the default. The answer reads the catalog
//! alone, so the same catalog always gives the same answer.

use std::{cmp::Ordering, collections::BTreeMap};

use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineLine, EngineRelease, HardwareClass, HardwareClassRecommendations,
        HardwareRequirements, Model, ModelEngineConfiguration, ModelRecommendation,
    },
    model::v1::{
        CatalogEngineRelease, CatalogRecommendationEntry, CatalogRecommendationList,
        CatalogRecommendationPosition, CatalogRecommendationTarget, CatalogReleaseSetup,
        CatalogSupportBinding, CatalogSupportRow, EngineReleaseRole, ListCatalogSupportResponse,
        SizingEstablishment, SizingWorkStep,
    },
};

use super::{SizingLevel, SizingStatus};
use crate::{
    Catalog,
    selector::{SelectorRelation, selector_relation},
};

/// Every support row of `catalog` in sizing work order, its declared recommendation lists with the
/// rows each entry resolves to, and its live engine releases with the setups each lists.
pub(crate) fn catalog_support(catalog: &Catalog) -> ListCatalogSupportResponse {
    let recommendation_lists = recommendation_lists(catalog);
    let positions = recommendation_positions(&recommendation_lists);

    let mut rows = Vec::new();
    for model in catalog.models.values() {
        for configuration in &model.configurations {
            for support in &configuration.hardware_support {
                rows.push(support_row(
                    catalog,
                    model,
                    configuration,
                    &support.hardware_class_id,
                    &positions,
                ));
            }
        }
    }
    rank(&mut rows);
    let rows = rows.into_iter().map(|row| row.row).collect::<Vec<_>>();
    let engine_releases = engine_releases(catalog, &rows);

    ListCatalogSupportResponse {
        rows,
        recommendation_lists,
        engine_releases,
    }
}

/// A support row with the model facts its work order reads.
struct RankedRow {
    row: CatalogSupportRow,
    step: WorkStep,
    intelligence: Option<f64>,
}

/// The sizing work a binding needs next, in work order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum WorkStep {
    Size,
    Recheck,
    Fit,
    None,
}

impl WorkStep {
    /// The step a sizing status needs: sizing established on another release is re-checked
    /// whatever its level, and sizing on no recorded release counts by its level.
    fn of(status: &SizingStatus) -> Self {
        let level = match status {
            SizingStatus::NotSized => return Self::Size,
            SizingStatus::CarriedOver {
                established_on: Some(_),
                ..
            } => return Self::Recheck,
            SizingStatus::Sized { level, .. } | SizingStatus::CarriedOver { level, .. } => level,
        };
        match level {
            SizingLevel::Rough => Self::Fit,
            SizingLevel::Fitted => Self::None,
        }
    }

    fn to_proto(self) -> SizingWorkStep {
        match self {
            Self::Size => SizingWorkStep::Size,
            Self::Recheck => SizingWorkStep::Recheck,
            Self::Fit => SizingWorkStep::Fit,
            Self::None => SizingWorkStep::None,
        }
    }
}

/// One configuration on one class: each binding's status on the release the configuration runs,
/// rolled up to the weakest, and where the row is offered and recommended.
fn support_row(
    catalog: &Catalog,
    model: &Model,
    configuration: &ModelEngineConfiguration,
    hardware_class_id: &str,
    positions: &BTreeMap<RowKey, Vec<CatalogRecommendationPosition>>,
) -> RankedRow {
    let model_id = &model.model_id;
    let configuration_id = &configuration.configuration_id;
    let engine_release_id = catalog
        .configuration_engine_release_id(model_id, configuration_id)
        .unwrap_or_default();
    let bindings = configuration
        .artifact_bindings
        .iter()
        .map(|binding| {
            let status = catalog.sizing_status(
                model_id,
                configuration_id,
                hardware_class_id,
                &binding.binding_id,
                engine_release_id,
            );
            (binding.binding_id.as_str(), status)
        })
        .collect::<Vec<_>>();

    let weakest = bindings
        .iter()
        .map(|(_, status)| status)
        .min_by_key(|status| (level_rank(status), WorkStep::of(status)))
        .cloned()
        .unwrap_or(SizingStatus::NotSized);
    let step = bindings
        .iter()
        .map(|(_, status)| WorkStep::of(status))
        .min()
        .unwrap_or(WorkStep::Size);
    let differ = bindings.iter().any(|(_, status)| *status != weakest);
    let date = |binding_id: &str| {
        catalog.sizing_date(model_id, configuration_id, hardware_class_id, binding_id)
    };
    let oldest = oldest_date(bindings.iter().map(|(binding_id, _)| date(binding_id)));

    let key = RowKey::new(model_id, configuration_id, hardware_class_id);
    RankedRow {
        row: CatalogSupportRow {
            model_id: model_id.clone(),
            configuration_id: configuration_id.clone(),
            hardware_class_id: hardware_class_id.to_owned(),
            related_hardware_class_ids: related_classes(catalog, hardware_class_id),
            engine_line_id: configuration.engine_line_id.clone(),
            engine_release_id: engine_release_id.to_owned(),
            pinned: configuration.pinned_engine_release_id.is_some(),
            sizing_status: Some(weakest.to_proto()),
            sizing_establishment: establishment(&weakest) as i32,
            established_on_engine_release_id: established_on(&weakest),
            sizing_date: oldest,
            bindings: if differ {
                bindings
                    .iter()
                    .map(|(binding_id, status)| CatalogSupportBinding {
                        binding_id: (*binding_id).to_owned(),
                        sizing_status: Some(status.to_proto()),
                        sizing_establishment: establishment(status) as i32,
                        established_on_engine_release_id: established_on(status),
                        sizing_date: date(binding_id).unwrap_or_default().to_owned(),
                        next_step: WorkStep::of(status).to_proto() as i32,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            profile_ids: model
                .profiles
                .iter()
                .filter(|profile| profile.configuration_ids.contains(configuration_id))
                .map(|profile| profile.profile_id.clone())
                .collect(),
            recommended_in: positions.get(&key).cloned().unwrap_or_default(),
            next_step: step.to_proto() as i32,
            work_rank: 0,
        },
        step,
        intelligence: model.intelligence.as_ref().map(|score| score.overall),
    }
}

/// Sorts rows into work order and numbers those that need work from 1; rows with no work follow
/// in identifier order.
fn rank(rows: &mut [RankedRow]) {
    rows.sort_by(|left, right| {
        left.step
            .cmp(&right.step)
            .then_with(|| {
                if left.step == WorkStep::None {
                    Ordering::Equal
                } else {
                    best_position(left)
                        .cmp(&best_position(right))
                        .then_with(|| intelligence_order(left.intelligence, right.intelligence))
                }
            })
            .then_with(|| left.row.model_id.cmp(&right.row.model_id))
            .then_with(|| left.row.configuration_id.cmp(&right.row.configuration_id))
            .then_with(|| left.row.hardware_class_id.cmp(&right.row.hardware_class_id))
    });
    for (rank, row) in rows
        .iter_mut()
        .filter(|row| row.step != WorkStep::None)
        .enumerate()
    {
        row.row.work_rank = u32::try_from(rank + 1).unwrap_or(u32::MAX);
    }
}

/// The row's best recommendation position; rows recommended nowhere sort after every recommended
/// one.
fn best_position(row: &RankedRow) -> u32 {
    row.row
        .recommended_in
        .iter()
        .map(|position| position.position)
        .min()
        .unwrap_or(u32::MAX)
}

/// Higher intelligence first; a model with no score sorts before every scored one, so new models
/// are sized early rather than forgotten at the end.
fn intelligence_order(left: Option<f64>, right: Option<f64>) -> Ordering {
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(left), Some(right)) => right.total_cmp(&left),
    }
}

/// Sizing levels from the weakest: not sized, rough, fitted.
fn level_rank(status: &SizingStatus) -> u8 {
    match status {
        SizingStatus::NotSized => 0,
        SizingStatus::Sized { level, .. } | SizingStatus::CarriedOver { level, .. } => {
            match level {
                SizingLevel::Rough => 1,
                SizingLevel::Fitted => 2,
            }
        }
    }
}

/// The oldest of the bindings' sizing dates, as the read names it: empty when any isn't sized.
/// Dates are validated as YYYY-MM-DD, so their text sorts as the dates do.
fn oldest_date<'a>(dates: impl Iterator<Item = Option<&'a str>>) -> String {
    dates
        .collect::<Option<Vec<_>>>()
        .and_then(|dates| dates.into_iter().min())
        .unwrap_or_default()
        .to_owned()
}

/// The release the status's evidence was established on, as the read names it: empty for none.
fn established_on(status: &SizingStatus) -> String {
    status.established_on().unwrap_or_default().to_owned()
}

fn establishment(status: &SizingStatus) -> SizingEstablishment {
    match status {
        SizingStatus::NotSized => SizingEstablishment::Unspecified,
        SizingStatus::Sized { .. } => SizingEstablishment::OnRelease,
        SizingStatus::CarriedOver {
            established_on: Some(_),
            ..
        } => SizingEstablishment::OnOtherRelease,
        SizingStatus::CarriedOver {
            established_on: None,
            ..
        } => SizingEstablishment::NoReleaseRecorded,
    }
}

/// Every live release of every engine line, newest upstream date first, each with the setups it
/// lists; `rows` are the support rows in work order.
fn engine_releases(catalog: &Catalog, rows: &[CatalogSupportRow]) -> Vec<CatalogEngineRelease> {
    let mut releases = catalog
        .engine_lines
        .values()
        .flat_map(|line| {
            std::iter::once((line.default.as_str(), EngineReleaseRole::Default))
                .chain(
                    line.candidate
                        .iter()
                        .map(|release_id| (release_id.as_str(), EngineReleaseRole::Candidate)),
                )
                .chain(
                    line.pinned
                        .iter()
                        .map(|release_id| (release_id.as_str(), EngineReleaseRole::Pinned)),
                )
                .filter_map(move |(release_id, role)| {
                    let release = catalog.engines.get(release_id)?;
                    Some(engine_release(catalog, line, release, role, rows))
                })
        })
        .collect::<Vec<_>>();
    // Release dates are validated as YYYY-MM-DD, so their text sorts as the dates do.
    releases.sort_by(|left, right| {
        right
            .released_on
            .cmp(&left.released_on)
            .then_with(|| left.engine_line_id.cmp(&right.engine_line_id))
            .then_with(|| left.engine_release_id.cmp(&right.engine_release_id))
    });
    releases
}

/// One release of `line` and the setups it lists: all of the line's when it is the candidate or
/// newer than the default, since they would move to it as the default; otherwise the setups that
/// run it. Setups are grouped from the least established on the release, each group in work order.
fn engine_release(
    catalog: &Catalog,
    line: &EngineLine,
    release: &EngineRelease,
    role: EngineReleaseRole,
    rows: &[CatalogSupportRow],
) -> CatalogEngineRelease {
    let release_id = release.engine_release_id.as_str();
    let default_released_on = catalog
        .engines
        .get(&line.default)
        .map(|default| default.released_on.as_str())
        .unwrap_or_default();
    let lists_every_setup = role == EngineReleaseRole::Candidate
        || (role == EngineReleaseRole::Pinned
            && release.released_on.as_str() > default_released_on);

    let mut setups = rows
        .iter()
        .filter(|row| row.engine_line_id == line.engine_line_id)
        .filter(|row| lists_every_setup || row.engine_release_id == release_id)
        .map(|row| release_setup(catalog, row, release_id))
        .collect::<Vec<_>>();
    setups.sort_by_key(|(_, status)| establishment_rank(status));

    CatalogEngineRelease {
        engine_release_id: release_id.to_owned(),
        engine_line_id: line.engine_line_id.clone(),
        role: role as i32,
        engine_version: release.version.clone(),
        released_on: release.released_on.clone(),
        setups: setups.into_iter().map(|(setup, _)| setup).collect(),
    }
}

/// A support row's setup as a release lists it: its bindings' sizing on that release, the weakest
/// establishment and the weakest level taken apart, with that establishment's status.
fn release_setup(
    catalog: &Catalog,
    row: &CatalogSupportRow,
    release_id: &str,
) -> (CatalogReleaseSetup, SizingStatus) {
    let binding_ids = catalog
        .model_configuration(&row.model_id, &row.configuration_id)
        .map(|configuration| {
            configuration
                .artifact_bindings
                .iter()
                .map(|binding| binding.binding_id.as_str())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let statuses = binding_ids
        .iter()
        .map(|binding_id| {
            catalog.sizing_status(
                &row.model_id,
                &row.configuration_id,
                &row.hardware_class_id,
                binding_id,
                release_id,
            )
        })
        .collect::<Vec<_>>();
    let weakest = |key: fn(&SizingStatus) -> u8| {
        statuses
            .iter()
            .min_by_key(|status| key(status))
            .cloned()
            .unwrap_or(SizingStatus::NotSized)
    };
    let established = weakest(establishment_rank);
    let level = weakest(level_rank);

    let setup = CatalogReleaseSetup {
        model_id: row.model_id.clone(),
        configuration_id: row.configuration_id.clone(),
        hardware_class_id: row.hardware_class_id.clone(),
        pinned_here: row.pinned && row.engine_release_id == release_id,
        sizing_level: level.to_proto().level,
        sizing_establishment: establishment(&established) as i32,
        established_on_engine_release_id: established_on(&established),
        sizing_date: row.sizing_date.clone(),
    };
    (setup, established)
}

/// Establishments on a release from the least: not sized, on another release, on no recorded
/// release, on the release.
fn establishment_rank(status: &SizingStatus) -> u8 {
    match status {
        SizingStatus::NotSized => 0,
        SizingStatus::CarriedOver {
            established_on: Some(_),
            ..
        } => 1,
        SizingStatus::CarriedOver {
            established_on: None,
            ..
        } => 2,
        SizingStatus::Sized { .. } => 3,
    }
}

/// Every declared list, by class then use case, each entry with the support rows it resolves to.
fn recommendation_lists(catalog: &Catalog) -> Vec<CatalogRecommendationList> {
    catalog
        .recommendations
        .values()
        .flat_map(|class_lists: &HardwareClassRecommendations| {
            class_lists
                .use_cases
                .iter()
                .map(|list| CatalogRecommendationList {
                    hardware_class_id: class_lists.hardware_class_id.clone(),
                    use_case: list.use_case,
                    entries: list
                        .entries
                        .iter()
                        .map(|entry| {
                            recommendation_entry(catalog, &class_lists.hardware_class_id, entry)
                        })
                        .collect(),
                })
        })
        .collect()
}

/// One entry and the rows it resolves to: each configuration of its profile on each supported
/// class related to the list's class, with the minimums the ranking compares there.
fn recommendation_entry(
    catalog: &Catalog,
    list_class_id: &str,
    entry: &ModelRecommendation,
) -> CatalogRecommendationEntry {
    let model = catalog.models.get(&entry.model_id);
    let configurations = model
        .and_then(|model| {
            model
                .profiles
                .iter()
                .find(|profile| profile.profile_id == entry.profile_id)
                .map(|profile| (model, profile))
        })
        .map(|(model, profile)| {
            profile
                .configuration_ids
                .iter()
                .filter_map(|configuration_id| {
                    model
                        .configurations
                        .iter()
                        .find(|configuration| &configuration.configuration_id == configuration_id)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let rows = configurations
        .into_iter()
        .flat_map(|configuration| {
            configuration
                .hardware_support
                .iter()
                .filter(|support| related(catalog, &support.hardware_class_id, list_class_id))
                .map(|support| CatalogRecommendationTarget {
                    configuration_id: configuration.configuration_id.clone(),
                    hardware_class_id: support.hardware_class_id.clone(),
                    compared_requirements: compared_minimums(
                        support.hardware_requirements.as_ref(),
                        entry.hardware_requirements.as_ref(),
                    ),
                })
        })
        .collect();

    CatalogRecommendationEntry {
        model_id: entry.model_id.clone(),
        profile_id: entry.profile_id.clone(),
        context_tokens_per_request: entry.context_tokens_per_request,
        hardware_requirements: entry.hardware_requirements,
        rows,
    }
}

/// Where each row is recommended, best position first, ties by class and use case.
fn recommendation_positions(
    lists: &[CatalogRecommendationList],
) -> BTreeMap<RowKey, Vec<CatalogRecommendationPosition>> {
    let mut positions = BTreeMap::<RowKey, Vec<CatalogRecommendationPosition>>::new();
    for list in lists {
        for (index, entry) in list.entries.iter().enumerate() {
            for target in &entry.rows {
                positions
                    .entry(RowKey::new(
                        &entry.model_id,
                        &target.configuration_id,
                        &target.hardware_class_id,
                    ))
                    .or_default()
                    .push(CatalogRecommendationPosition {
                        hardware_class_id: list.hardware_class_id.clone(),
                        use_case: list.use_case,
                        position: u32::try_from(index + 1).unwrap_or(u32::MAX),
                    });
            }
        }
    }
    for row_positions in positions.values_mut() {
        row_positions.sort_by(|left, right| {
            left.position
                .cmp(&right.position)
                .then_with(|| left.hardware_class_id.cmp(&right.hardware_class_id))
                .then_with(|| left.use_case.cmp(&right.use_case))
        });
    }
    positions
}

/// Identity of one support row: a model configuration on one hardware class.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct RowKey {
    model_id: String,
    configuration_id: String,
    hardware_class_id: String,
}

impl RowKey {
    fn new(model_id: &str, configuration_id: &str, hardware_class_id: &str) -> Self {
        Self {
            model_id: model_id.to_owned(),
            configuration_id: configuration_id.to_owned(),
            hardware_class_id: hardware_class_id.to_owned(),
        }
    }
}

/// The catalog's classes related to one class, itself included, in identifier order.
fn related_classes(catalog: &Catalog, hardware_class_id: &str) -> Vec<String> {
    catalog
        .hardware_classes
        .keys()
        .filter(|other| related(catalog, hardware_class_id, other))
        .cloned()
        .collect()
}

/// Whether two classes are the same, or one is nested in the other, the relation that lets a
/// recommendation on one class reach a configuration supporting the other.
fn related(catalog: &Catalog, hardware_class_id: &str, other_class_id: &str) -> bool {
    let selector = |id: &str| {
        catalog
            .hardware_classes
            .get(id)
            .and_then(|class: &HardwareClass| class.selector.as_ref())
    };
    match (selector(hardware_class_id), selector(other_class_id)) {
        (Some(selector), Some(other)) => matches!(
            selector_relation(selector, other),
            SelectorRelation::Equal | SelectorRelation::Narrower | SelectorRelation::Wider
        ),
        _ => hardware_class_id == other_class_id,
    }
}

/// The larger of the declared and the entry's minimum, per field; none when neither declares one.
fn compared_minimums(
    declared: Option<&HardwareRequirements>,
    entry: Option<&HardwareRequirements>,
) -> Option<HardwareRequirements> {
    match (declared, entry) {
        (None, None) => None,
        (Some(minimums), None) | (None, Some(minimums)) => Some(*minimums),
        (Some(declared), Some(entry)) => Some(HardwareRequirements {
            minimum_system_memory_bytes: declared
                .minimum_system_memory_bytes
                .max(entry.minimum_system_memory_bytes),
            minimum_memory_bytes_per_device: declared
                .minimum_memory_bytes_per_device
                .max(entry.minimum_memory_bytes_per_device),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use dotcore_proto::dotcore::{
        catalog::v1::{HardwareRequirements, UseCase},
        model::v1::{
            CatalogEngineRelease, CatalogRecommendationEntry, CatalogRecommendationList,
            CatalogRecommendationTarget, CatalogSupportRow, EngineReleaseRole, SizingEstablishment,
            SizingLevel, SizingWorkStep,
        },
    };

    use crate::{
        Catalog, CatalogModelId, OciArtifactPolicy, SizingStatus,
        test_support::{
            AcceptEngineDeclarations, create_empty_catalog_source, temporary_catalog_root,
            write_recommendations, write_sizing_engine,
        },
    };

    #[test]
    fn rows_follow_the_work_order_with_their_next_steps() {
        let root = support_fixture();
        let catalog = load(&root);

        let support = catalog.list_catalog_support();

        assert_eq!(
            support.rows.iter().map(RowSummary::of).collect::<Vec<_>>(),
            [
                // Size: a model with no intelligence score before a scored one.
                summary("beta", "apple", SizingWorkStep::Size, 1),
                summary("alpha", "nvidia", SizingWorkStep::Size, 2),
                // Re-check: a mark naming a retired release, then a binding whose mark names one.
                summary("gamma", "nvidia", SizingWorkStep::Recheck, 3),
                summary("delta", "nvidia", SizingWorkStep::Recheck, 4),
                // Fit: recommendation position before intelligence, then no score first.
                summary("epsilon", "nvidia", SizingWorkStep::Fit, 5),
                summary("zeta", "nvidia", SizingWorkStep::Fit, 6),
                summary("beta", "nvidia", SizingWorkStep::Fit, 7),
                summary("eta", "apple", SizingWorkStep::Fit, 8),
                // Fitted on the release it runs: no work.
                summary("alpha", "apple", SizingWorkStep::None, 0),
                summary("gamma", "apple", SizingWorkStep::None, 0),
            ]
        );
        fs::remove_dir_all(root).expect("catalog fixture cleanup");
    }

    #[test]
    fn a_row_rolls_its_bindings_up_to_the_weakest_and_names_the_release_to_recheck() {
        let root = support_fixture();
        let catalog = load(&root);

        let support = catalog.list_catalog_support();
        let row = |model_id: &str, hardware_class_id: &str| {
            support
                .rows
                .iter()
                .find(|row| row.model_id == model_id && row.hardware_class_id == hardware_class_id)
                .expect("support row")
        };

        // Bindings at different levels: the row takes the rough one, its next step the re-check.
        let delta = row("delta", "nvidia");
        assert_eq!(
            sizing(delta),
            (
                SizingLevel::Rough,
                "fixture-engine".to_owned(),
                SizingEstablishment::OnRelease
            )
        );
        assert_eq!(
            delta
                .bindings
                .iter()
                .map(|binding| (
                    binding.binding_id.as_str(),
                    binding.sizing_establishment(),
                    binding.next_step()
                ))
                .collect::<Vec<_>>(),
            [
                ("sized", SizingEstablishment::OnRelease, SizingWorkStep::Fit),
                (
                    "second",
                    SizingEstablishment::OnOtherRelease,
                    SizingWorkStep::Recheck
                ),
            ]
        );

        // The row shows its oldest binding date, each binding its own, and each release setup the
        // row's; an unsized row has none.
        assert_eq!(delta.sizing_date, "2026-11-05");
        assert_eq!(
            delta
                .bindings
                .iter()
                .map(|binding| binding.sizing_date.as_str())
                .collect::<Vec<_>>(),
            ["2026-11-20", "2026-11-05"]
        );
        assert_eq!(
            support
                .engine_releases
                .iter()
                .flat_map(|release| &release.setups)
                .filter(|setup| setup.model_id == "delta")
                .map(|setup| setup.sizing_date.as_str())
                .collect::<Vec<_>>(),
            ["2026-11-05"]
        );
        assert_eq!(row("alpha", "nvidia").sizing_date, "");

        // A class mark naming a retired release: both bindings agree, so none are listed.
        let gamma = row("gamma", "nvidia");
        assert_eq!(
            sizing(gamma),
            (
                SizingLevel::Fitted,
                "retired-engine".to_owned(),
                SizingEstablishment::OnOtherRelease
            )
        );
        assert!(gamma.bindings.is_empty());
        assert_eq!(
            sizing(row("beta", "nvidia")),
            (
                SizingLevel::Rough,
                String::new(),
                SizingEstablishment::NoReleaseRecorded
            )
        );

        assert_eq!(
            (
                delta.engine_line_id.as_str(),
                delta.engine_release_id.as_str(),
                delta.pinned,
                delta.profile_ids.as_slice(),
                delta.related_hardware_class_ids.as_slice(),
            ),
            (
                "fixture-engine",
                "fixture-engine",
                false,
                ["balanced".to_owned()].as_slice(),
                ["nvidia".to_owned(), "nvidia-dedicated".to_owned()].as_slice(),
            )
        );
        assert_eq!(row("eta", "apple").related_hardware_class_ids, ["apple"]);
        fs::remove_dir_all(root).expect("catalog fixture cleanup");
    }

    #[test]
    fn declared_lists_resolve_each_entry_to_rows_on_related_classes() {
        let root = support_fixture();
        let catalog = load(&root);

        let support = catalog.list_catalog_support();

        let requirements = |system: u64, per_device: u64| HardwareRequirements {
            minimum_system_memory_bytes: system,
            minimum_memory_bytes_per_device: per_device,
        };
        assert_eq!(
            support.recommendation_lists,
            [CatalogRecommendationList {
                hardware_class_id: "nvidia-dedicated".to_owned(),
                use_case: UseCase::Coding as i32,
                entries: vec![
                    CatalogRecommendationEntry {
                        model_id: "epsilon".to_owned(),
                        profile_id: "balanced".to_owned(),
                        context_tokens_per_request: Some(16384),
                        hardware_requirements: Some(requirements(0, 16_000_000_000)),
                        rows: vec![CatalogRecommendationTarget {
                            configuration_id: "local".to_owned(),
                            hardware_class_id: "nvidia".to_owned(),
                            compared_requirements: Some(requirements(0, 16_000_000_000)),
                        }],
                    },
                    CatalogRecommendationEntry {
                        model_id: "zeta".to_owned(),
                        profile_id: "balanced".to_owned(),
                        context_tokens_per_request: None,
                        hardware_requirements: Some(requirements(64_000_000_000, 0)),
                        rows: vec![CatalogRecommendationTarget {
                            configuration_id: "local".to_owned(),
                            hardware_class_id: "nvidia".to_owned(),
                            compared_requirements: Some(requirements(
                                64_000_000_000,
                                24_000_000_000
                            )),
                        }],
                    },
                ],
            }]
        );
        let epsilon = support
            .rows
            .iter()
            .find(|row| row.model_id == "epsilon")
            .expect("epsilon row");
        assert_eq!(
            epsilon
                .recommended_in
                .iter()
                .map(|position| (
                    position.hardware_class_id.as_str(),
                    position.use_case(),
                    position.position
                ))
                .collect::<Vec<_>>(),
            [("nvidia-dedicated", UseCase::Coding, 1)]
        );
        fs::remove_dir_all(root).expect("catalog fixture cleanup");
    }

    #[test]
    fn operators_see_sizing_on_releases_that_hold_memory_like_the_one_run_or_the_marks() {
        let root = release_fixture();
        fs::write(
            root.join("engine-lines/fixture-engine.yaml"),
            r#"engineLineId: "fixture-engine"
default: "fixture-engine"
pinned: ["older-engine", "newer-engine"]
retired: ["retired-engine"]
sameSizing:
  - release: "newer-engine"
    as: "fixture-engine"
    date: 2026-11-26
    except: [{ modelId: "mixed", configurationId: "local" }]
"#,
        )
        .expect("engine line with an excepted configuration");
        let catalog = load(&root);

        // Whether a setup counts as sized on the older, default and newer releases.
        let sized_on = |model_id: &str| {
            ["older-engine", "fixture-engine", "newer-engine"].map(|release_id| {
                catalog.operator_sizing_status(model_id, "local", "nvidia", "sized", release_id)
                    != SizingStatus::NotSized
            })
        };
        assert_eq!(sized_on("unsized"), [false, false, false]);
        // No release recorded: where it runs and on the release linked to that one.
        assert_eq!(sized_on("unrecorded"), [false, true, true]);
        // Established on a release its line retired: the same.
        assert_eq!(sized_on("retired-mark"), [false, true, true]);
        // The link excepts it.
        assert_eq!(sized_on("mixed"), [false, true, false]);
        // Pinned to the release its mark names, which nothing links to.
        assert_eq!(sized_on("old-pin"), [true, false, false]);
        // Pinned to a release the line links to the default.
        assert_eq!(sized_on("new-pin"), [false, true, true]);

        // A development launch that runs another release makes it the release the setup runs.
        let overridden = catalog
            .with_engine_release(
                &CatalogModelId("unrecorded".to_owned()),
                "older-engine",
                &AcceptEngineDeclarations,
            )
            .expect("development release override");
        assert_ne!(
            overridden.operator_sizing_status(
                "unrecorded",
                "local",
                "nvidia",
                "sized",
                "older-engine"
            ),
            SizingStatus::NotSized
        );
        fs::remove_dir_all(root).expect("catalog fixture cleanup");
    }

    #[test]
    fn each_release_lists_its_setups_with_their_sizing_on_that_release() {
        let root = release_fixture();
        let catalog = load(&root);

        let support = catalog.list_catalog_support();

        use SizingEstablishment::{NoReleaseRecorded, OnOtherRelease, OnRelease, Unspecified};
        assert_eq!(
            support
                .engine_releases
                .iter()
                .map(ReleaseSummary::of)
                .collect::<Vec<_>>(),
            [
                // Newer than the default: every setup of the line, as they would move to it.
                ReleaseSummary {
                    engine_release_id: "newer-engine".to_owned(),
                    role: EngineReleaseRole::Pinned,
                    engine_version: "newer".to_owned(),
                    released_on: "2026-11-20".to_owned(),
                    setups: vec![
                        setup("unsized", false, SizingLevel::NotSized, Unspecified, ""),
                        setup(
                            "retired-mark",
                            false,
                            SizingLevel::Rough,
                            OnOtherRelease,
                            "retired-engine"
                        ),
                        setup(
                            "old-pin",
                            false,
                            SizingLevel::Fitted,
                            OnOtherRelease,
                            "older-engine"
                        ),
                        // The weakest establishment and the weakest level come from different bindings.
                        setup("mixed", false, SizingLevel::Rough, NoReleaseRecorded, ""),
                        setup(
                            "unrecorded",
                            false,
                            SizingLevel::Rough,
                            NoReleaseRecorded,
                            ""
                        ),
                        // Established on the default, which the line says holds memory the same way.
                        setup(
                            "base",
                            false,
                            SizingLevel::Fitted,
                            OnRelease,
                            "fixture-engine"
                        ),
                        setup(
                            "new-pin",
                            true,
                            SizingLevel::Fitted,
                            OnRelease,
                            "newer-engine"
                        ),
                    ],
                },
                // The default: the setups not pinned to another release.
                ReleaseSummary {
                    engine_release_id: "fixture-engine".to_owned(),
                    role: EngineReleaseRole::Default,
                    engine_version: "fixture".to_owned(),
                    released_on: "2026-11-01".to_owned(),
                    setups: vec![
                        setup("unsized", false, SizingLevel::NotSized, Unspecified, ""),
                        setup(
                            "retired-mark",
                            false,
                            SizingLevel::Rough,
                            OnOtherRelease,
                            "retired-engine"
                        ),
                        setup("mixed", false, SizingLevel::Rough, NoReleaseRecorded, ""),
                        setup(
                            "unrecorded",
                            false,
                            SizingLevel::Rough,
                            NoReleaseRecorded,
                            ""
                        ),
                        setup(
                            "base",
                            false,
                            SizingLevel::Fitted,
                            OnRelease,
                            "fixture-engine"
                        ),
                    ],
                },
                // Older than the default: only the setups pinned to it.
                ReleaseSummary {
                    engine_release_id: "older-engine".to_owned(),
                    role: EngineReleaseRole::Pinned,
                    engine_version: "older".to_owned(),
                    released_on: "2026-10-01".to_owned(),
                    setups: vec![setup(
                        "old-pin",
                        true,
                        SizingLevel::Fitted,
                        OnRelease,
                        "older-engine"
                    )],
                },
            ]
        );
        fs::remove_dir_all(root).expect("catalog fixture cleanup");
    }

    /// The parts of a row its work order decides.
    #[derive(Debug, PartialEq)]
    struct RowSummary {
        model_id: String,
        hardware_class_id: String,
        next_step: SizingWorkStep,
        work_rank: u32,
    }

    impl RowSummary {
        fn of(row: &CatalogSupportRow) -> Self {
            summary(
                &row.model_id,
                &row.hardware_class_id,
                row.next_step(),
                row.work_rank,
            )
        }
    }

    fn summary(
        model_id: &str,
        hardware_class_id: &str,
        next_step: SizingWorkStep,
        work_rank: u32,
    ) -> RowSummary {
        RowSummary {
            model_id: model_id.to_owned(),
            hardware_class_id: hardware_class_id.to_owned(),
            next_step,
            work_rank,
        }
    }

    /// A release with its setups as the console shows them; every fixture setup is `local` on
    /// `nvidia`.
    #[derive(Debug, PartialEq)]
    struct ReleaseSummary {
        engine_release_id: String,
        role: EngineReleaseRole,
        engine_version: String,
        released_on: String,
        setups: Vec<SetupSummary>,
    }

    impl ReleaseSummary {
        fn of(release: &CatalogEngineRelease) -> Self {
            Self {
                engine_release_id: release.engine_release_id.clone(),
                role: release.role(),
                engine_version: release.engine_version.clone(),
                released_on: release.released_on.clone(),
                setups: release
                    .setups
                    .iter()
                    .inspect(|setup| {
                        assert_eq!(
                            (
                                setup.configuration_id.as_str(),
                                setup.hardware_class_id.as_str()
                            ),
                            ("local", "nvidia")
                        );
                    })
                    .map(|setup| {
                        self::setup(
                            &setup.model_id,
                            setup.pinned_here,
                            setup.sizing_level(),
                            setup.sizing_establishment(),
                            &setup.established_on_engine_release_id,
                        )
                    })
                    .collect(),
            }
        }
    }

    /// A setup's model, whether it pins the release, and its sizing on that release.
    type SetupSummary = (String, bool, SizingLevel, SizingEstablishment, String);

    fn setup(
        model_id: &str,
        pinned_here: bool,
        level: SizingLevel,
        establishment: SizingEstablishment,
        established_on: &str,
    ) -> SetupSummary {
        (
            model_id.to_owned(),
            pinned_here,
            level,
            establishment,
            established_on.to_owned(),
        )
    }

    fn sizing(row: &CatalogSupportRow) -> (SizingLevel, String, SizingEstablishment) {
        let status = row.sizing_status.as_ref().expect("sizing status");
        (
            status.level(),
            row.established_on_engine_release_id.clone(),
            row.sizing_establishment(),
        )
    }

    fn load(root: &std::path::Path) -> Catalog {
        Catalog::load_with_policy(
            root,
            OciArtifactPolicy::Development,
            &AcceptEngineDeclarations,
        )
        .expect("support fixture catalog")
    }

    /// A catalog whose rows cover every work step: one engine line with a retired release, the
    /// `nvidia` and `apple` classes plus `nvidia-dedicated` nested in `nvidia`, and one list on the
    /// nested class reaching rows declared on `nvidia`.
    fn support_fixture() -> std::path::PathBuf {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        fs::write(
            root.join("engine-lines/fixture-engine.yaml"),
            "engineLineId: \"fixture-engine\"\ndefault: \"fixture-engine\"\nretired: [\"retired-engine\"]\n",
        )
        .expect("engine line with a retired release");
        fs::write(
            root.join("hardware-classes/nvidia-dedicated.yaml"),
            "hardwareClassId: \"nvidia-dedicated\"\ndisplayName: \"NVIDIA dedicated\"\nselector:\n  accelerators: [\"nvidia\"]\n  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_DEDICATED\"\n",
        )
        .expect("nested hardware class");

        let mark = |level: &str, release: Option<&str>| {
            let release = release
                .map(|release| format!(", engineReleaseId: \"{release}\""))
                .unwrap_or_default();
            format!(
                "        evidence: {{ level: {level}, date: 2026-11-01{release} }}\n{BOTH_BINDINGS}"
            )
        };
        let on_release = Some("fixture-engine");
        write_model(
            &root,
            "alpha",
            Some(50),
            &[
                ("nvidia", String::new()),
                ("apple", mark("FITTED", on_release)),
            ],
        );
        write_model(
            &root,
            "beta",
            None,
            &[("nvidia", mark("ROUGH", None)), ("apple", String::new())],
        );
        write_model(
            &root,
            "gamma",
            Some(80),
            &[
                ("nvidia", mark("FITTED", Some("retired-engine"))),
                ("apple", mark("FITTED", on_release)),
            ],
        );
        write_model(
            &root,
            "delta",
            Some(30),
            &[(
                "nvidia",
                "        evidence: { level: ROUGH, date: 2026-11-20, engineReleaseId: \"fixture-engine\" }\n        bindingSizing:\n          - bindingId: \"sized\"\n          - bindingId: \"second\"\n            evidence: { level: FITTED, date: 2026-11-05, engineReleaseId: \"retired-engine\" }\n".to_owned(),
            )],
        );
        write_model(
            &root,
            "epsilon",
            Some(10),
            &[("nvidia", mark("ROUGH", on_release))],
        );
        write_model(
            &root,
            "zeta",
            Some(90),
            &[(
                "nvidia",
                format!(
                    "        hardwareRequirements: {{ minimumMemoryBytesPerDevice: \"24000000000\" }}\n{}",
                    mark("ROUGH", on_release)
                ),
            )],
        );
        write_model(&root, "eta", Some(95), &[("apple", mark("ROUGH", None))]);
        write_recommendations(
            &root,
            "nvidia-dedicated",
            r#"hardwareClassId: "nvidia-dedicated"
useCases:
  - useCase: "USE_CASE_CODING"
    entries:
      - modelId: "epsilon"
        profileId: "balanced"
        contextTokensPerRequest: "16384"
        hardwareRequirements:
          minimumMemoryBytesPerDevice: "16000000000"
      - modelId: "zeta"
        profileId: "balanced"
        hardwareRequirements:
          minimumSystemMemoryBytes: "64000000000"
"#,
        );
        root
    }

    /// A catalog whose engine line has an older pinned release, the default and a newer pinned
    /// release that holds memory the same way as the default, a retired name, and one `nvidia`
    /// setup per sizing case.
    fn release_fixture() -> std::path::PathBuf {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        let engine = fs::read_to_string(root.join("engines/fixture.yaml")).expect("sizing engine");
        for (release, released_on) in [("older", "2026-10-01"), ("newer", "2026-11-20")] {
            fs::write(
                root.join(format!("engines/{release}.yaml")),
                engine
                    .replace("\"fixture-engine\"", &format!("\"{release}-engine\""))
                    .replace("version: \"fixture\"", &format!("version: \"{release}\""))
                    .replace("\"2026-11-01\"", &format!("\"{released_on}\"")),
            )
            .expect("pinned engine release");
        }
        fs::write(
            root.join("engine-lines/fixture-engine.yaml"),
            r#"engineLineId: "fixture-engine"
default: "fixture-engine"
pinned: ["older-engine", "newer-engine"]
retired: ["retired-engine"]
sameSizing:
  - { release: "newer-engine", as: "fixture-engine", date: 2026-11-26 }
"#,
        )
        .expect("engine line with pinned releases");

        let mark = |level: &str, release: Option<&str>| {
            let release = release
                .map(|release| format!(", engineReleaseId: \"{release}\""))
                .unwrap_or_default();
            vec![(
                "nvidia",
                format!(
                    "        evidence: {{ level: {level}, date: 2026-11-01{release} }}\n{BOTH_BINDINGS}"
                ),
            )]
        };
        write_model(&root, "base", None, &mark("FITTED", Some("fixture-engine")));
        write_model(
            &root,
            "retired-mark",
            None,
            &mark("ROUGH", Some("retired-engine")),
        );
        write_model(&root, "unrecorded", None, &mark("ROUGH", None));
        write_model(&root, "unsized", None, &[("nvidia", String::new())]);
        write_model(
            &root,
            "mixed",
            None,
            &[(
                "nvidia",
                "        evidence: { level: ROUGH, date: 2026-11-01, engineReleaseId: \"fixture-engine\" }\n        bindingSizing:\n          - bindingId: \"sized\"\n          - bindingId: \"second\"\n            evidence: { level: FITTED, date: 2026-11-01 }\n".to_owned(),
            )],
        );
        for (model_id, release, level) in [
            ("old-pin", "older-engine", "FITTED"),
            ("new-pin", "newer-engine", "FITTED"),
        ] {
            write_model(&root, model_id, None, &mark(level, Some(release)));
            let path = root.join(format!("models/{model_id}.yaml"));
            let model = fs::read_to_string(&path).expect("pinned model");
            fs::write(
                &path,
                model.replace(
                    "    engineLineId: \"fixture-engine\"\n",
                    &format!("    engineLineId: \"fixture-engine\"\n    pinnedEngineReleaseId: \"{release}\"\n"),
                ),
            )
            .expect("model pinning a release");
        }
        root
    }

    const BOTH_BINDINGS: &str = "        bindingSizing:\n          - bindingId: \"sized\"\n          - bindingId: \"second\"\n";

    /// Writes model `model_id` with one llama.cpp configuration `local`, bindings `sized` and
    /// `second`, and a `balanced` profile; each support entry is a class and its sizing lines
    /// (eight-space indent, empty when not sized).
    fn write_model(
        root: &std::path::Path,
        model_id: &str,
        intelligence: Option<u32>,
        support: &[(&str, String)],
    ) {
        let intelligence = intelligence
            .map(|score| format!("intelligence: {{ overall: {score} }}\n"))
            .unwrap_or_default();
        let support = support
            .iter()
            .map(|(class, sizing)| format!("      - hardwareClassId: \"{class}\"\n{sizing}"))
            .collect::<String>();
        fs::write(
            root.join(format!("models/{model_id}.yaml")),
            format!(
                r#"modelId: "{model_id}"
displayName: "{model_id}"
version: "fixture"
maximumContextTokens: 262144
{intelligence}artifacts:
  - artifactId: "sized-weights"
    weightQuantization: "SIZED"
    source:
      repository: "fixture/{model_id}"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "sized.gguf"
        provenanceDigest: "2222222222222222222222222222222222222222222222222222222222222222"
  - artifactId: "second-weights"
    weightQuantization: "SECOND"
    source:
      repository: "fixture/{model_id}"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "second.gguf"
        provenanceDigest: "3333333333333333333333333333333333333333333333333333333333333333"
configurations:
  - configurationId: "local"
    engineLineId: "fixture-engine"
    artifactBindings:
      - bindingId: "sized"
        modelArtifactId: "sized-weights"
      - bindingId: "second"
        modelArtifactId: "second-weights"
    sizing:
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${{total-context}}"
    hardwareSupport:
{support}    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp:
        fixedSettings:
          gpuLayers: 1
          flashAttention: true
    executionCapabilities:
      supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"]
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
profiles:
  - profileId: "balanced"
    configurationIds: ["local"]
    defaultModelArtifactBindingId: "sized"
    engineParameterDefaults:
      values:
        - parameterId: "prompt-cache-memory-mib"
          unsignedInteger: "0"
"#
            ),
        )
        .expect("support fixture model");
    }
}
