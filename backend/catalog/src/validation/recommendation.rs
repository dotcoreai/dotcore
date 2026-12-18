//! Validates the master catalog's model recommendations against the models and hardware classes
//! they name.
//!
//! Each hardware class's file lists, per use case, models and profiles that must be able to run
//! on that class, be sized there and accept the requests the use case sends, each with an
//! optional context per request within its configuration's context limits. The classes that
//! declare recommendations must be disjoint or strictly nested, so the list a target uses is never
//! ambiguous. Every problem is reported rather than only the first.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_proto::dotcore::catalog::v1::{
    HardwareClass, HardwareClassRecommendations, HardwareRequirements, HardwareSupport,
    InferenceRequestKind, Model, ModelEngineConfiguration, ModelRecommendation, UseCase,
    parameter_definition::ParameterType,
};

use super::{
    CatalogDiagnostic, EngineCatalog, configuration_engine_release, model::non_nested_classes,
};
use crate::{
    selector::{SelectorRelation, selector_relation},
    shared_parameters::{CONTEXT_PER_REQUEST_PARAMETER_ID, maximum_context_tokens},
    sizing::{CompiledSizing, SizingKey},
};

pub(super) fn validate_recommendations(
    recommendations: &HardwareClassRecommendations,
    indexes: &RecommendationIndexes<'_>,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    let class_id = &recommendations.hardware_class_id;
    let Some(hardware_class) = indexes.hardware_classes.get(class_id) else {
        errors.push(anyhow::anyhow!(
            "model recommendations reference unknown hardware class {class_id:?}"
        ));
        return errors;
    };
    let mut use_cases = BTreeSet::new();
    for list in &recommendations.use_cases {
        let use_case = match UseCase::try_from(list.use_case) {
            Ok(UseCase::Unspecified) | Err(_) => {
                errors.push(anyhow::anyhow!(
                    "model recommendations for hardware class {class_id:?} require a use case on every list"
                ));
                continue;
            }
            Ok(use_case) => use_case,
        };
        if !use_cases.insert(use_case) {
            errors.push(anyhow::anyhow!(
                "model recommendations for hardware class {class_id:?} list use case {} more than once",
                use_case.as_str_name()
            ));
        }
        let mut seen = BTreeSet::new();
        for (index, entry) in list.entries.iter().enumerate() {
            let label = format!(
                "model recommendations for hardware class {class_id:?} use case {} entry {} (model {:?} profile {:?})",
                use_case.as_str_name(),
                index + 1,
                entry.model_id,
                entry.profile_id
            );
            if !seen.insert((entry.model_id.as_str(), entry.profile_id.as_str())) {
                errors.push(anyhow::anyhow!("{label} repeats an earlier entry"));
                continue;
            }
            validate_entry(entry, hardware_class, indexes, &label, &mut errors);
        }
    }
    errors
}

/// The validated catalog declarations a recommendation is checked against, by id.
pub(super) struct RecommendationIndexes<'a> {
    pub(super) models: &'a BTreeMap<String, Model>,
    pub(super) engines: EngineCatalog<'a>,
    pub(super) hardware_classes: &'a BTreeMap<String, HardwareClass>,
    pub(super) sizing: &'a BTreeMap<SizingKey, CompiledSizing>,
}

/// Reports every recommendation file whose hardware class overlaps an earlier one's without one
/// nesting in the other, since a target matching both would have no single most specific list.
pub(super) fn report_overlapping_recommendation_classes(
    recommendations: &[(String, HardwareClassRecommendations)],
    hardware_classes: &BTreeMap<String, HardwareClass>,
    diagnostics: &mut Vec<CatalogDiagnostic>,
) {
    let mut earlier: Vec<&HardwareClass> = Vec::new();
    for (location, recommendations) in recommendations {
        let Some(hardware_class) = hardware_classes.get(&recommendations.hardware_class_id) else {
            continue;
        };
        for known in &earlier {
            if let Some((first, second)) = non_nested_classes(&[known, hardware_class])
                && first != second
            {
                diagnostics.push(CatalogDiagnostic::new(
                    location,
                    anyhow::anyhow!(
                        "model recommendations for hardware classes {first:?} and {second:?} overlap without one nesting in the other"
                    ),
                ));
            }
        }
        earlier.push(hardware_class);
    }
}

fn validate_entry(
    entry: &ModelRecommendation,
    hardware_class: &HardwareClass,
    indexes: &RecommendationIndexes<'_>,
    label: &str,
    errors: &mut Vec<anyhow::Error>,
) {
    let Some(model) = indexes.models.get(&entry.model_id) else {
        errors.push(anyhow::anyhow!("{label} references an unknown model"));
        return;
    };
    if model.deprecated {
        errors.push(anyhow::anyhow!("{label} names a deprecated model"));
        return;
    }
    let Some(profile) = model
        .profiles
        .iter()
        .find(|profile| profile.profile_id == entry.profile_id)
    else {
        errors.push(anyhow::anyhow!("{label} references an unknown profile"));
        return;
    };
    // A recommendation runs the profile's defaults, so only configurations holding its default
    // binding can serve it.
    let variants = profile
        .configuration_ids
        .iter()
        .filter_map(|configuration_id| {
            model
                .configurations
                .iter()
                .find(|configuration| &configuration.configuration_id == configuration_id)
        })
        .filter(|configuration| {
            configuration
                .artifact_bindings
                .iter()
                .any(|binding| binding.binding_id == profile.default_model_artifact_binding_id)
        })
        .collect::<Vec<_>>();
    if variants.is_empty() {
        errors.push(anyhow::anyhow!(
            "{label} references a profile without a configuration holding its default binding"
        ));
        return;
    }

    let related = variants
        .iter()
        .map(|configuration| {
            (
                *configuration,
                related_hardware_support(configuration, hardware_class, indexes.hardware_classes),
            )
        })
        .filter(|(_, support)| !support.is_empty())
        .collect::<Vec<_>>();
    if related.is_empty() {
        errors.push(anyhow::anyhow!(
            "{label} runs a configuration that supports neither this hardware class, a class containing it, nor a class nested in it"
        ));
    }

    // A recommendation runs by context at the profile's defaults, which needs the catalog's sizing
    // wherever the entry may land.
    for (configuration, support) in &related {
        for support in support {
            let key = SizingKey {
                model_id: model.model_id.clone(),
                configuration_id: configuration.configuration_id.clone(),
                hardware_class_id: support.hardware_class_id.clone(),
                binding_id: profile.default_model_artifact_binding_id.clone(),
            };
            if !indexes.sizing.contains_key(&key) {
                errors.push(anyhow::anyhow!(
                    "{label} runs configuration {:?}, whose default binding is not sized on hardware class {:?}; a recommendation needs a sized entry",
                    configuration.configuration_id,
                    support.hardware_class_id
                ));
            }
        }
    }

    if variants.iter().any(|configuration| {
        !configuration
            .request_kinds
            .contains(&(InferenceRequestKind::Chat as i32))
    }) {
        errors.push(anyhow::anyhow!(
            "{label} runs a configuration that doesn't accept {} requests",
            InferenceRequestKind::Chat.as_str_name()
        ));
    }

    if let Some(context_tokens) = entry.context_tokens_per_request
        && let Some(problem) = related.iter().find_map(|(configuration, _)| {
            context_problem(model, configuration, indexes.engines, context_tokens)
        })
    {
        errors.push(anyhow::anyhow!("{label} {problem}"));
    }

    let related_support = related
        .iter()
        .flat_map(|(_, support)| support.iter().copied())
        .collect::<Vec<_>>();
    if let Some(requirements) = entry.hardware_requirements.as_ref()
        && !related_support.is_empty()
    {
        validate_entry_minimums(requirements, &related_support, label, errors);
    }
}

/// Why a context per request doesn't fit the configuration's context limits; none when it does.
fn context_problem(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    engines: EngineCatalog<'_>,
    context_tokens: u64,
) -> Option<String> {
    let maximum = maximum_context_tokens(model, configuration);
    if let Some(minimum) = context_per_request_minimum(configuration, engines)
        && context_tokens < minimum
    {
        Some(format!(
            "sets context per request {context_tokens} tokens, below the minimum of {minimum} tokens its engine release accepts"
        ))
    } else if context_tokens > u64::from(maximum) {
        Some(format!(
            "sets context per request {context_tokens} tokens, above its configuration's maximum context of {maximum} tokens"
        ))
    } else {
        None
    }
}

/// Smallest context per request the configuration's engine release accepts, in tokens; none when
/// the release is unknown or declares no unsigned context per request, which its own validation
/// reports.
fn context_per_request_minimum(
    configuration: &ModelEngineConfiguration,
    engines: EngineCatalog<'_>,
) -> Option<u64> {
    configuration_engine_release(configuration, engines)?
        .parameter_schema
        .as_ref()?
        .parameters
        .iter()
        .find(|definition| definition.parameter_id == CONTEXT_PER_REQUEST_PARAMETER_ID)
        .and_then(|definition| match definition.parameter_type.as_ref() {
            Some(ParameterType::UnsignedInteger(range)) => Some(range.minimum),
            _ => None,
        })
}

/// Returns the configuration's hardware support entries on classes equal to, containing, or
/// nested in the recommendation's class.
fn related_hardware_support<'a>(
    configuration: &'a ModelEngineConfiguration,
    hardware_class: &HardwareClass,
    hardware_classes: &BTreeMap<String, HardwareClass>,
) -> Vec<&'a HardwareSupport> {
    let Some(selector) = hardware_class.selector.as_ref() else {
        return Vec::new();
    };
    configuration
        .hardware_support
        .iter()
        .filter(|support| {
            hardware_classes
                .get(&support.hardware_class_id)
                .and_then(|class| class.selector.as_ref())
                .is_some_and(|supported| {
                    matches!(
                        selector_relation(supported, selector),
                        SelectorRelation::Equal
                            | SelectorRelation::Narrower
                            | SelectorRelation::Wider
                    )
                })
        })
        .collect()
}

/// Rejects an entry minimum below every related support's declared minimum: the configuration's
/// own minimum applies anyway, so the entry's would never separate machine sizes.
fn validate_entry_minimums(
    requirements: &HardwareRequirements,
    related_support: &[&HardwareSupport],
    label: &str,
    errors: &mut Vec<anyhow::Error>,
) {
    let lowest_declared = |field: fn(&HardwareRequirements) -> u64| {
        related_support
            .iter()
            .map(|support| support.hardware_requirements.as_ref().map_or(0, field))
            .min()
            .unwrap_or(0)
    };
    let mut check = |name: &str, entry_minimum: u64, configuration_minimum: u64| {
        if entry_minimum != 0 && entry_minimum < configuration_minimum {
            errors.push(anyhow::anyhow!(
                "{label} sets {name} {entry_minimum} bytes, below its configuration's {configuration_minimum} bytes"
            ));
        }
    };
    check(
        "minimum system memory",
        requirements.minimum_system_memory_bytes,
        lowest_declared(|requirements| requirements.minimum_system_memory_bytes),
    );
    check(
        "minimum memory per device",
        requirements.minimum_memory_bytes_per_device,
        lowest_declared(|requirements| requirements.minimum_memory_bytes_per_device),
    );
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{
        Catalog, OciArtifactPolicy,
        test_support::{
            ACCEPT_ENGINE_DECLARATIONS, create_empty_catalog_source, temporary_catalog_root,
            write_recommendations, write_sizing_engine, write_sizing_model,
        },
    };

    const SIZING: &str = "    sizing:\n      estimates:\n        acceleratorMemory:\n          unit: bytes\n          equation: \"${total-context}\"\n";

    #[test]
    fn an_entry_naming_a_deprecated_model_is_rejected_until_the_marker_is_removed() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        write_sizing_model(&root, SIZING);
        write_recommendations(
            &root,
            "nvidia",
            "hardwareClassId: \"nvidia\"\nuseCases:\n  - useCase: \"USE_CASE_CHAT_ASSISTANT\"\n    entries:\n      - modelId: \"fixture-model\"\n        profileId: \"balanced\"\n",
        );
        let load = || {
            Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
        };
        load().expect("a current model validates");

        let path = root.join("models/fixture.yaml");
        let model = fs::read_to_string(&path).expect("fixture model");
        fs::write(&path, format!("deprecated: true\n{model}")).expect("deprecated marker");

        let error = load()
            .expect_err("a deprecated model must reject")
            .to_string();

        assert_eq!(
            error,
            "Catalog diagnostics: recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" use case USE_CASE_CHAT_ASSISTANT entry 1 (model \"fixture-model\" profile \"balanced\") names a deprecated model"
        );

        fs::write(&path, model).expect("marker removed");
        load().expect("the same entry validates without the marker");
        fs::remove_dir_all(root).expect("catalog fixture cleanup");
    }
}
