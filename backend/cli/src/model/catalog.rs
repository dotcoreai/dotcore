//! Lists the catalog models the running site can deploy, with whether each profile fits each
//! model target.
//!
//! Fit comes from the site's profile compatibility read, which estimates each profile's defaults
//! against every configured target: it fits now, needs memory freed, is too large, or can't run.
//! Asked for YAML, it prints the catalog models and the compatibility response as returned.
//! Deprecated models are listed only when asked for or named; a model's own `deprecated` field
//! marks them in YAML and the table adds a "Deprecated" tag.

use std::collections::BTreeSet;

use clap::Args;
use dotcore_proto::dotcore::{
    catalog::v1::Model,
    deployment::v1::MemoryFit,
    model::v1::{
        ListModelProfileCompatibilityRequest, ListModelProfileCompatibilityResponse,
        ModelCompatibilityStatus, ModelProfileCompatibility,
    },
};
use serde::Serialize;

use super::site::DeploySite;
use crate::{
    management::{DeploymentGroup, ManagerArgs, NodeNames, call_failed, single_line},
    output::{OutputFormat, present, write_yaml},
    reference::{Referable, ReferenceKind, resolve},
    terminal::Message,
};

/// Arguments for listing the deployable catalog models.
#[derive(Debug, Args)]
pub struct ModelCatalogArgs {
    /// Catalog model to show alone: its ID, name, or a unique part of either.
    #[arg(value_name = "MODEL")]
    model: Option<String>,

    /// Also list deprecated models.
    #[arg(long)]
    all: bool,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Lists the catalog models and their profiles' fit, as YAML when asked, else as a table.
pub(crate) async fn model_catalog(
    arguments: ModelCatalogArgs,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let mut catalog = SiteCatalog::read(&manager, arguments.model.as_deref()).await?;
    let hidden = if arguments.all || arguments.model.is_some() {
        0
    } else {
        catalog.hide_deprecated()
    };
    render(&catalog, hidden, format)
}

/// Prints the catalog models and the count of deprecated ones left out.
fn render(catalog: &SiteCatalog, hidden: usize, format: OutputFormat) -> anyhow::Result<()> {
    if format == OutputFormat::Yaml {
        return write_yaml(&document(catalog, hidden));
    }
    present(&messages(catalog, hidden))
}

/// The table, or a note when no model is listed, then the note on hidden deprecated models.
fn messages(catalog: &SiteCatalog, hidden: usize) -> Vec<Message> {
    let mut messages = if catalog.models.is_empty() {
        vec![Message::Info("No catalog models".to_owned())]
    } else {
        vec![table(catalog)]
    };
    if hidden > 0 {
        messages.push(Message::Hint(hidden_note(hidden)));
    }
    messages
}

fn document(catalog: &SiteCatalog, hidden: usize) -> CatalogDocument<'_> {
    CatalogDocument {
        models: &catalog.models,
        compatibility: &catalog.compatibility,
        hidden_deprecated_models: hidden,
    }
}

/// The note naming how many deprecated models the listing left out and how to show them.
fn hidden_note(hidden: usize) -> String {
    let models = if hidden == 1 {
        "1 deprecated model".to_owned()
    } else {
        format!("{hidden} deprecated models")
    };
    format!("Hid {models}; use --all to list them")
}

/// The catalog models the site can deploy, with their profiles' compatibility on every model
/// target, read together so every model command decides from one view.
pub(super) struct SiteCatalog {
    /// Local catalog models, one when a model was named.
    pub(super) models: Vec<Model>,

    /// Each profile's compatibility on each configured model target.
    pub(super) compatibility: ListModelProfileCompatibilityResponse,

    /// Display names of the nodes and their targets.
    pub(super) nodes: NodeNames,
}

impl SiteCatalog {
    /// Reads the catalog and the compatibility of every profile, narrowed to the model `reference`
    /// names when given.
    pub(super) async fn read(
        site: &dyn DeploySite,
        reference: Option<&str>,
    ) -> anyhow::Result<Self> {
        let mut models = site.list_models().await.map_err(call_failed(
            DeploymentGroup::Model,
            "read the model catalog",
        ))?;
        if let Some(reference) = reference {
            let model = resolve(ReferenceKind::CatalogModel, reference, &models)?.clone();
            models = vec![model];
        }
        let model_id = reference
            .and(models.first())
            .map(|model| model.model_id.clone());
        let compatibility = site
            .compatibility(ListModelProfileCompatibilityRequest {
                model_id,
                target: None,
                scenario: None,
            })
            .await
            .map_err(call_failed(
                DeploymentGroup::Model,
                "read where the catalog models fit",
            ))?;
        Ok(Self {
            models,
            compatibility,
            nodes: site.node_names().await,
        })
    }

    /// Drops the deprecated models and their compatibility entries from the listing, returning how
    /// many models it dropped.
    fn hide_deprecated(&mut self) -> usize {
        let before = self.models.len();
        self.models.retain(|model| !model.deprecated);
        let kept = self
            .models
            .iter()
            .map(|model| model.model_id.as_str())
            .collect::<BTreeSet<_>>();
        self.compatibility
            .entries
            .retain(|entry| kept.contains(entry.model_id.as_str()));
        before - self.models.len()
    }

    /// The compatibility entries of one profile, one per target that runs models, in node then
    /// target order.
    pub(super) fn entries(
        &self,
        model_id: &str,
        profile_id: &str,
    ) -> impl Iterator<Item = &ModelProfileCompatibility> {
        let (model_id, profile_id) = (model_id.to_owned(), profile_id.to_owned());
        self.compatibility
            .entries
            .iter()
            .filter(move |entry| entry.model_id == model_id && entry.profile_id == profile_id)
    }
}

/// The YAML document of the catalog: the models and the compatibility response as returned, and
/// how many deprecated models were left out.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CatalogDocument<'a> {
    models: &'a [Model],

    compatibility: &'a ListModelProfileCompatibilityResponse,

    /// How many deprecated models the listing left out; absent when none.
    #[serde(skip_serializing_if = "is_zero")]
    hidden_deprecated_models: usize,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// The operator words for whether a profile fits a target now.
pub(super) fn fit_label(entry: &ModelProfileCompatibility) -> &'static str {
    match entry.status() {
        ModelCompatibilityStatus::Runs => match (entry.memory_fit(), entry.free_memory_fit()) {
            (_, MemoryFit::Fits) => "fits now",
            (MemoryFit::Fits, MemoryFit::Exceeds) => "needs memory freed",
            (MemoryFit::Exceeds, _) => "too large",
            (MemoryFit::Unspecified, _) => "unsupported sizing",
            _ => "fit unknown",
        },
        ModelCompatibilityStatus::CannotRun => "can't run",
        ModelCompatibilityStatus::Unknown | ModelCompatibilityStatus::Unspecified => "unknown",
    }
}

/// Why a profile can't run on a target, or can't be judged there, in operator words; `machine` is
/// the target's node as the operator knows it.
pub(super) fn reason_words(entry: &ModelProfileCompatibility, machine: &str) -> String {
    use dotcore_proto::dotcore::model::v1::ModelCompatibilityReasonCode as Code;

    let reason = entry.reason.clone().unwrap_or_default();
    match reason.code() {
        Code::TargetNotReporting => format!("{machine} isn't reporting"),
        Code::NvidiaDriverUnknown => format!("{machine}'s NVIDIA driver version is unknown"),
        Code::AcceleratorMemoryUnknown => format!("{machine}'s GPU memory type is unknown"),
        Code::TargetPlatformInvalid => format!("{machine} has no supported platform configured"),
        Code::PlatformMismatch => {
            format!("{machine} reports another platform than the configured one")
        }
        Code::NoAccelerator => format!("{machine} reports no usable GPU"),
        Code::NoMatchingEngineArtifact => {
            format!("no engine build of this profile runs on {machine}")
        }
        Code::NoSupportedHardwareClass => format!("not supported on {machine}'s hardware"),
        Code::NvidiaDriverBelowMinimum => format!(
            "needs NVIDIA driver {} or later (has {})",
            reason.minimum_nvidia_driver_major_version, reason.observed_nvidia_driver_major_version
        ),
        Code::AcceleratorDeviceCountMismatch => format!(
            "needs {} GPUs, the target has {}",
            reason.required_accelerator_device_count, reason.accelerator_device_count
        ),
        Code::ProfileUnresolvable => format!("its launch settings don't resolve on {machine}"),
        Code::Unspecified => match entry.status() {
            ModelCompatibilityStatus::CannotRun => format!("can't run on {machine}"),
            _ => format!("can't check {machine} right now"),
        },
    }
}

/// The best fit among compatibility entries, in the words of [`fit_label`]: fitting now first,
/// then needing memory freed, too large, and any other word; none without an entry.
pub(super) fn best_fit<'a>(
    entries: impl IntoIterator<Item = &'a ModelProfileCompatibility>,
) -> Option<&'static str> {
    const ORDER: [&str; 7] = [
        "fits now",
        "needs memory freed",
        "too large",
        "unsupported sizing",
        "fit unknown",
        "can't run",
        "unknown",
    ];
    entries
        .into_iter()
        .map(fit_label)
        .min_by_key(|label| ORDER.iter().position(|word| word == label))
}

fn table(catalog: &SiteCatalog) -> Message {
    let mut rows = Vec::new();
    for model in &catalog.models {
        for profile in &model.profiles {
            let row = |target: String, fit: &str| {
                vec![
                    model_label(model),
                    single_line(&model.model_id),
                    single_line(&profile.profile_id),
                    target,
                    fit.to_owned(),
                ]
            };
            let mut entries = catalog
                .entries(&model.model_id, &profile.profile_id)
                .peekable();
            if entries.peek().is_none() {
                rows.push(row("-".to_owned(), "no model target"));
            }
            for entry in entries {
                let target = entry.target.as_ref().map_or_else(
                    || "-".to_owned(),
                    |target| {
                        single_line(&format!(
                            "{} {}",
                            catalog.nodes.display(&target.site_node_id),
                            catalog
                                .nodes
                                .target_display(&target.site_node_id, &target.execution_target_id)
                        ))
                    },
                );
                rows.push(row(target, fit_label(entry)));
            }
        }
    }

    Message::Table {
        header: ["MODEL", "ID", "PROFILE", "TARGET", "FIT"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        rows,
    }
}

/// The model's display name, tagged when it is deprecated.
fn model_label(model: &Model) -> String {
    let name = single_line(&model.display_name);
    if model.deprecated {
        format!("{name} (Deprecated)")
    } else {
        name
    }
}

impl Referable for Model {
    fn id(&self) -> &str {
        &self.model_id
    }

    fn name(&self) -> &str {
        &self.display_name
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{catalog::v1::ModelProfile, model::v1::ModelProfileCompatibility};

    use super::*;
    use crate::output::plain_text;

    fn model(model_id: &str, deprecated: bool) -> Model {
        Model {
            model_id: model_id.to_owned(),
            display_name: format!("Model {model_id}"),
            deprecated,
            profiles: vec![ModelProfile {
                profile_id: "balanced".to_owned(),
                ..ModelProfile::default()
            }],
            ..Model::default()
        }
    }

    fn site_catalog() -> SiteCatalog {
        SiteCatalog {
            models: vec![model("current", false), model("old", true)],
            compatibility: ListModelProfileCompatibilityResponse {
                entries: ["current", "old"]
                    .into_iter()
                    .map(|model_id| ModelProfileCompatibility {
                        model_id: model_id.to_owned(),
                        profile_id: "balanced".to_owned(),
                        ..ModelProfileCompatibility::default()
                    })
                    .collect(),
                ..ListModelProfileCompatibilityResponse::default()
            },
            nodes: NodeNames::of_targets(&[]),
        }
    }

    #[test]
    fn the_default_listing_drops_deprecated_models_and_says_how_many() {
        let mut catalog = site_catalog();

        let hidden = catalog.hide_deprecated();

        assert_eq!(hidden, 1);
        let text = plain_text(&messages(&catalog, hidden));
        assert!(text.contains("Model current"), "{text}");
        assert!(!text.contains("Model old"), "{text}");
        assert!(
            text.contains("Hid 1 deprecated model; use --all to list them"),
            "{text}"
        );
        let yaml = dotcore_proto::yaml::to_string(&document(&catalog, hidden)).expect("YAML");
        assert!(yaml.contains("hiddenDeprecatedModels: 1"), "{yaml}");
        assert!(yaml.contains("modelId: current"), "{yaml}");
        assert!(!yaml.contains("modelId: old"), "{yaml}");
    }

    #[test]
    fn the_full_listing_marks_deprecated_models() {
        let catalog = site_catalog();

        let text = plain_text(&messages(&catalog, 0));
        assert!(text.contains("Model old (Deprecated)"), "{text}");
        assert!(!text.contains("Model current (Deprecated)"), "{text}");
        assert!(!text.contains("Hid "), "{text}");
        let yaml = dotcore_proto::yaml::to_string(&document(&catalog, 0)).expect("YAML");
        assert!(yaml.contains("deprecated: true"), "{yaml}");
        assert!(!yaml.contains("hiddenDeprecatedModels"), "{yaml}");
    }

    #[test]
    fn a_deprecated_model_still_resolves_by_name_and_id() {
        let catalog = site_catalog();

        for reference in ["old", "Model old"] {
            let found = resolve(ReferenceKind::CatalogModel, reference, &catalog.models)
                .expect("a deprecated model resolves");
            assert_eq!(found.model_id, "old");
        }
    }
}
