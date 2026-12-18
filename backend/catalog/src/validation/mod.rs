//! Validates the raw catalog records loaded from YAML and turns them into the
//! deterministic, indexed view the catalog is built from.
//!
//! The models, engine releases and lines, hardware classes, model recommendations, applications,
//! and upstream model templates are checked against each other, and each configuration's sizing is
//! compiled for every hardware class and binding. Every failure is surfaced as a located diagnostic rather than
//! stopping the pass, so all problems are reported and the load fails only as a whole, never
//! publishing a partial catalog.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use dotcore_proto::dotcore::catalog::v1::{
    Application, EngineLine, EngineRelease, HardwareClass, HardwareClassRecommendations, Model,
    ModelEngineConfiguration, ParameterValues, UpstreamModelTemplate,
};

use super::{
    shared_parameters::{CONTEXT_PER_REQUEST_PARAMETER_ID, TOTAL_CONTEXT_PARAMETER_ID},
    sizing::{self, CompiledSizing, SizingKey},
    source::CatalogSourceRecords,
};
pub use application::{
    valid_configuration_value, valid_environment_variable, validate_application_with_policy,
};
pub(crate) use engine_line::{
    EngineCatalog, held_release, holds_release, release_outside_model_lines, values_applying_to,
};
pub use model::{
    overlay_parameter_defaults, valid_pinned_hugging_face_artifact, validate_parameter_values,
    validate_supplied_parameter_values,
};
pub(super) use sensitive_literal::validate_sensitive_literals;
pub use upstream_model_template::{
    OPENAI_COMPATIBLE_TEMPLATE_ID, validate_upstream_model_template,
};

mod application;
mod common;
mod engine_line;
mod engine_release;
mod graph;
mod hardware_class;
mod model;
mod nix;
mod recommendation;
mod sensitive_literal;
mod service;
mod storage;
mod upstream_model_template;

/// Validates engine-owned declaration semantics during catalog loading.
///
/// Implementations must return every independent problem they find so catalog loading can
/// report complete diagnostics without publishing a partially validated view.
pub trait EngineDeclarationValidator: Send + Sync {
    fn validate_engine_release(&self, engine: &EngineRelease) -> Vec<anyhow::Error>;

    /// Validates one configuration's engine payload. `hardware_classes` are the shared classes
    /// its hardware support entries reference, in entry order, so the engine can check the
    /// accelerator vendors their selectors name.
    fn validate_model_configuration(
        &self,
        model: &Model,
        configuration: &ModelEngineConfiguration,
        hardware_classes: &[&HardwareClass],
        engine: &EngineRelease,
    ) -> Vec<anyhow::Error>;
}

pub(super) fn validate_catalog(
    records: CatalogSourceRecords,
    oci_artifact_policy: super::OciArtifactPolicy,
    engine_validator: &dyn EngineDeclarationValidator,
    diagnostics: &mut Vec<CatalogDiagnostic>,
) -> ValidatedCatalog {
    let CatalogSourceRecords {
        models,
        sizing_sources,
        engines,
        engine_lines,
        hardware_classes,
        master_hardware_class_ids,
        recommendations,
        applications,
        upstream_model_templates,
    } = records;
    let duplicate_models =
        report_duplicates(&models, "model", |value| &value.model_id, diagnostics);
    report_duplicates(
        &engines,
        "engine release",
        |value| &value.engine_release_id,
        diagnostics,
    );
    let duplicate_applications = report_duplicates(
        &applications,
        "application",
        |value| &value.application_id,
        diagnostics,
    );
    let engine_index = validate_declarations(
        engines,
        |engine| engine.engine_release_id.clone(),
        |engine| {
            let mut errors =
                engine_release::validate_engine_release_with_policy(engine, oci_artifact_policy);
            errors.extend(engine_validator.validate_engine_release(engine));
            errors
        },
        &BTreeSet::new(),
        diagnostics,
    );
    let duplicate_engine_lines = report_duplicates(
        &engine_lines,
        "engine line",
        |value| &value.engine_line_id,
        diagnostics,
    );
    engine_line::report_release_membership(&engine_index, &engine_lines, diagnostics);
    let engine_line_index = validate_declarations(
        engine_lines,
        |line| line.engine_line_id.clone(),
        |line| engine_line::validate_engine_line(line, &engine_index),
        &duplicate_engine_lines,
        diagnostics,
    );
    let engine_catalog = EngineCatalog {
        releases: &engine_index,
        lines: &engine_line_index,
    };
    let duplicate_hardware_classes = report_duplicates(
        &hardware_classes,
        "hardware class",
        |value| &value.hardware_class_id,
        diagnostics,
    );
    hardware_class::report_classes_outside_the_hierarchy(
        &hardware_classes,
        &master_hardware_class_ids,
        diagnostics,
    );
    let hardware_class_index = validate_declarations(
        hardware_classes,
        |hardware_class| hardware_class.hardware_class_id.clone(),
        hardware_class::validate_hardware_class,
        &duplicate_hardware_classes,
        diagnostics,
    );
    // Every declared model counts, so a model that fails validation still pins its release.
    engine_line::validate_line_configurations(
        &engine_line_index,
        models.iter().map(|(_, model)| model),
        diagnostics,
    );
    let model_index = validate_declarations(
        models,
        |model| model.model_id.clone(),
        |model| {
            model::validate_model(
                model,
                engine_catalog,
                &hardware_class_index,
                engine_validator,
            )
        },
        &duplicate_models,
        diagnostics,
    );
    let sizing = compile_sizing(
        sizing_sources,
        &model_index,
        engine_catalog,
        &hardware_class_index,
        diagnostics,
    );
    let engine_defaults = configuration_engine_defaults(&model_index, engine_catalog);
    validate_sizing_coverage(&model_index, engine_catalog, &sizing, diagnostics);
    let pinned_release_problems = pinned_release_problems(
        &model_index,
        engine_catalog,
        &hardware_class_index,
        &sizing,
        engine_validator,
    );
    let duplicate_recommendations = report_duplicates(
        &recommendations,
        "model recommendations for hardware class",
        |value| &value.hardware_class_id,
        diagnostics,
    );
    recommendation::report_overlapping_recommendation_classes(
        &recommendations,
        &hardware_class_index,
        diagnostics,
    );
    let recommendation_index = validate_declarations(
        recommendations,
        |value| value.hardware_class_id.clone(),
        |value| {
            recommendation::validate_recommendations(
                value,
                &recommendation::RecommendationIndexes {
                    models: &model_index,
                    engines: engine_catalog,
                    hardware_classes: &hardware_class_index,
                    sizing: &sizing,
                },
            )
        },
        &duplicate_recommendations,
        diagnostics,
    );
    application::report_shared_use_cases(&applications, diagnostics);
    let application_index = validate_declarations(
        applications,
        |application| application.application_id.clone(),
        |application| {
            application::validate_application_with_policy(application, oci_artifact_policy)
        },
        &duplicate_applications,
        diagnostics,
    );
    let duplicate_upstream_model_templates = report_duplicates(
        &upstream_model_templates,
        "upstream model template",
        |value| &value.upstream_model_template_id,
        diagnostics,
    );
    let upstream_model_template_index = validate_declarations(
        upstream_model_templates,
        |template| template.upstream_model_template_id.clone(),
        upstream_model_template::validate_upstream_model_template,
        &duplicate_upstream_model_templates,
        diagnostics,
    );
    let hardware_class_parents =
        hardware_class::parent_classes(&hardware_class_index, &master_hardware_class_ids);
    ValidatedCatalog {
        hardware_class_parents,
        models: model_index,
        engines: engine_index,
        engine_lines: engine_line_index,
        hardware_classes: hardware_class_index,
        recommendations: recommendation_index,
        applications: application_index,
        upstream_model_templates: upstream_model_template_index,
        sizing,
        engine_defaults,
        pinned_release_problems,
    }
}

/// Engine parameter defaults of each configuration, keyed by model and configuration id.
pub(super) type ConfigurationEngineDefaults = BTreeMap<(String, String), ParameterValues>;

/// Why a model can't run each pinned release of the engine lines its configurations name, in place
/// of the releases they resolve to, keyed by model and release id; no problems when it can. Lines
/// only held configurations name have no entry.
pub(super) type PinnedReleaseProblems = BTreeMap<(String, String), Vec<String>>;

pub(super) struct ValidatedCatalog {
    pub(super) models: BTreeMap<String, Model>,
    pub(super) engines: BTreeMap<String, EngineRelease>,
    pub(super) engine_lines: BTreeMap<String, EngineLine>,
    pub(super) hardware_classes: BTreeMap<String, HardwareClass>,
    pub(super) hardware_class_parents: BTreeMap<String, String>,
    pub(super) recommendations: BTreeMap<String, HardwareClassRecommendations>,
    pub(super) applications: BTreeMap<String, Application>,
    pub(super) upstream_model_templates: BTreeMap<String, UpstreamModelTemplate>,
    pub(super) sizing: BTreeMap<SizingKey, CompiledSizing>,
    pub(super) engine_defaults: ConfigurationEngineDefaults,
    pub(super) pinned_release_problems: PinnedReleaseProblems,
}

#[derive(Debug)]
pub struct CatalogDiagnostic {
    pub location: String,
    pub error: anyhow::Error,
}

impl CatalogDiagnostic {
    pub(super) fn new(location: impl Into<String>, error: anyhow::Error) -> Self {
        Self {
            location: location.into(),
            error,
        }
    }
}

impl std::fmt::Display for CatalogDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.location, self.error)
    }
}

/// Merges each configuration's sizing layers per marked hardware class and binding and compiles
/// the result against every release the configuration can resolve to, keeping the resolved
/// release's, and checks that each evidence mark has a calendar date and names a release of the
/// configuration's engine line. Layers of a configuration that failed validation, or of an unknown hardware class, are
/// skipped; their problems are already reported.
fn compile_sizing(
    sources: Vec<(String, sizing::CatalogSizingSource)>,
    models: &BTreeMap<String, Model>,
    engines: EngineCatalog<'_>,
    hardware_classes: &BTreeMap<String, HardwareClass>,
    diagnostics: &mut Vec<CatalogDiagnostic>,
) -> BTreeMap<SizingKey, CompiledSizing> {
    let mut compiled = BTreeMap::new();
    for (location, source) in sources {
        let Some((model, configuration)) = models.get(&source.model_id).and_then(|model| {
            model
                .configurations
                .iter()
                .find(|configuration| configuration.configuration_id == source.configuration_id)
                .map(|configuration| (model, configuration))
        }) else {
            continue;
        };
        let Some(line) = engines.line(configuration) else {
            continue;
        };
        let releases = engines.resolvable_releases(model, configuration);
        if releases.is_empty() {
            continue;
        }
        let binding_ids = configuration
            .artifact_bindings
            .iter()
            .map(|binding| binding.binding_id.as_str())
            .collect::<Vec<_>>();
        let (flattened, errors) = source.flatten(&binding_ids, |hardware_class_id| {
            hardware_classes.contains_key(hardware_class_id)
        });
        diagnostics.extend(
            errors
                .into_iter()
                .map(|error| CatalogDiagnostic::new(&location, error)),
        );
        // A mark's release may be one the catalog no longer holds, so it is checked against the
        // line's names, retired ones included.
        for (context, evidence) in source.marks() {
            if !common::is_calendar_date(&evidence.date) {
                diagnostics.push(CatalogDiagnostic::new(
                    &location,
                    anyhow::anyhow!(
                        "{context} evidence mark has date {:?}, which must be a calendar date as YYYY-MM-DD",
                        evidence.date
                    ),
                ));
            }
            let release_id = &evidence.engine_release_id;
            if release_id.trim().is_empty() {
                diagnostics.push(CatalogDiagnostic::new(
                    &location,
                    anyhow::anyhow!(
                        "{context} evidence mark names no engine release; name the release the configuration ran when the sizing was established"
                    ),
                ));
            } else if !engine_line::is_line_name(line, release_id) {
                diagnostics.push(CatalogDiagnostic::new(
                    &location,
                    anyhow::anyhow!(
                        "{context} evidence mark names engine release {release_id:?}, which is not a name of the configuration's engine line {:?}",
                        line.engine_line_id
                    ),
                ));
            }
        }
        for flat in flattened {
            let key = SizingKey {
                model_id: source.model_id.clone(),
                configuration_id: source.configuration_id.clone(),
                hardware_class_id: flat.hardware_class_id,
                binding_id: flat.binding_id,
            };
            let mut resolved = None;
            let errors = engine_line::check_resolvable_releases(&releases, |release| {
                let release = release_for_configuration(release, configuration);
                let Some(schema) = release.parameter_schema.as_ref() else {
                    return vec![anyhow::anyhow!(
                        "containing engine release has no parameter schema"
                    )];
                };
                match sizing::compile(&flat.source, schema, configuration) {
                    Ok(sizing) => {
                        // The resolved release is checked first, and its sizing is the one kept.
                        resolved.get_or_insert(sizing);
                        Vec::new()
                    }
                    Err(error) => vec![anyhow::Error::new(error)],
                }
            });
            if !errors.is_empty() {
                diagnostics.extend(
                    errors
                        .into_iter()
                        .map(|error| CatalogDiagnostic::new(&location, error)),
                );
                continue;
            }
            if let Some(sizing) = resolved
                && compiled.insert(key, sizing).is_some()
            {
                diagnostics.push(CatalogDiagnostic::new(
                    &location,
                    anyhow::anyhow!("duplicate catalog sizing declaration"),
                ));
            }
        }
    }
    compiled
}

/// Checks that every launch resolves on every release a configuration can resolve to: no
/// parameter both has an engine default and is derived, no profile defaults a parameter the engine
/// sizes itself, and every engine parameter a profile omits without an engine default, other than
/// the context values and secrets, is one the engine release sizes itself. Such a parameter stays
/// unset where the engine sizes its own memory, and every binding sized on a hardware class derives
/// it there.
fn validate_sizing_coverage(
    models: &BTreeMap<String, Model>,
    engines: EngineCatalog<'_>,
    sizing: &BTreeMap<SizingKey, CompiledSizing>,
    diagnostics: &mut Vec<CatalogDiagnostic>,
) {
    for model in models.values() {
        let location = format!("model {:?}", model.model_id);
        for configuration in &model.configurations {
            let releases = engines.resolvable_releases(model, configuration);
            let errors = engine_line::check_resolvable_releases(&releases, |release| {
                launch_coverage_problems(
                    model,
                    configuration,
                    &release_for_configuration(release, configuration),
                    &releases,
                    sizing,
                )
            });
            diagnostics.extend(
                errors
                    .into_iter()
                    .map(|error| CatalogDiagnostic::new(&location, error)),
            );
        }
    }
}

/// The launch coverage problems of one configuration on one of its releases, narrowed to the
/// parameters it keeps; `releases` are all the releases it can resolve to.
fn launch_coverage_problems(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    engine: &EngineRelease,
    releases: &[&EngineRelease],
    sizing: &BTreeMap<SizingKey, CompiledSizing>,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    let engine_sized = engine
        .parameter_schema
        .iter()
        .flat_map(|schema| &schema.engine_sized_parameter_ids)
        .collect::<BTreeSet<_>>();
    let binding_sizing = |hardware_class_id: &str, binding_id: &str| {
        sizing.get(&SizingKey {
            model_id: model.model_id.clone(),
            configuration_id: configuration.configuration_id.clone(),
            hardware_class_id: hardware_class_id.to_owned(),
            binding_id: binding_id.to_owned(),
        })
    };
    let class_bindings = || {
        configuration.hardware_support.iter().flat_map(|support| {
            configuration
                .artifact_bindings
                .iter()
                .map(move |binding| (support.hardware_class_id.as_str(), binding))
        })
    };

    let engine_defaults = model::engine_default_values(engine);
    for default in &engine_defaults.values {
        if class_bindings().any(|(hardware_class_id, binding)| {
            binding_sizing(hardware_class_id, &binding.binding_id)
                .is_some_and(|sizing| sizing.derives(&default.parameter_id))
        }) {
            errors.push(anyhow::anyhow!(
                "configuration {:?} sizing derives engine parameter {:?}, which its engine release also defaults; drop one of them",
                configuration.configuration_id,
                default.parameter_id
            ));
        }
    }

    for profile in model.profiles.iter().filter(|profile| {
        profile
            .configuration_ids
            .contains(&configuration.configuration_id)
    }) {
        let Some(values) = profile.engine_parameter_defaults.as_ref() else {
            continue;
        };
        let values = values_applying_to(values, engine, releases);
        for value in values
            .values
            .iter()
            .filter(|value| engine_sized.contains(&value.parameter_id))
        {
            errors.push(anyhow::anyhow!(
                "profile {:?} defaults engine parameter {:?}, which its engine release sizes itself",
                profile.profile_id,
                value.parameter_id
            ));
        }
        let defaulted = model::overlay_parameter_defaults(&values, &engine_defaults);
        // Resolution derives both context values and deployment creation generates secrets, so
        // neither needs a default.
        for parameter_id in model::missing_parameter_ids(&defaulted, engine)
            .into_iter()
            .filter(|parameter_id| {
                parameter_id != CONTEXT_PER_REQUEST_PARAMETER_ID
                    && parameter_id != TOTAL_CONTEXT_PARAMETER_ID
                    && !model::is_secret_parameter(engine, parameter_id)
            })
        {
            if !engine_sized.contains(&parameter_id) {
                errors.push(anyhow::anyhow!(
                    "profile {:?} omits engine parameter {parameter_id:?}, which has no default and which its engine release doesn't size itself",
                    profile.profile_id
                ));
                continue;
            }
            for (hardware_class_id, binding) in class_bindings() {
                if binding_sizing(hardware_class_id, &binding.binding_id)
                    .is_some_and(|sizing| !sizing.derives(&parameter_id))
                {
                    errors.push(anyhow::anyhow!(
                        "profile {:?} omits engine parameter {parameter_id:?}, which binding {:?} is sized on hardware class {hardware_class_id:?} but does not derive",
                        profile.profile_id,
                        binding.binding_id
                    ));
                }
            }
        }
    }
    errors
}

/// Returns the engine parameter defaults the default merge applies to every configuration, from
/// the release it resolves to.
fn configuration_engine_defaults(
    models: &BTreeMap<String, Model>,
    engines: EngineCatalog<'_>,
) -> ConfigurationEngineDefaults {
    models
        .values()
        .flat_map(|model| {
            model
                .configurations
                .iter()
                .filter_map(move |configuration| {
                    let release = engines.resolved_release(configuration)?;
                    let defaults = release_engine_defaults(release, configuration);
                    Some((
                        (
                            model.model_id.clone(),
                            configuration.configuration_id.clone(),
                        ),
                        defaults,
                    ))
                })
        })
        .collect()
}

/// Returns the release a configuration resolves to without an override, its pin or its line's
/// default, narrowed to the configuration's engine parameters.
pub(crate) fn configuration_engine_release<'a>(
    configuration: &ModelEngineConfiguration,
    engines: EngineCatalog<'a>,
) -> Option<Cow<'a, EngineRelease>> {
    engines
        .resolved_release(configuration)
        .map(|release| release_for_configuration(release, configuration))
}

/// Checks that a model runs another release of its engine line the way catalog loading checks it
/// against the releases it resolves to: each configuration that can run the release in place is
/// checked against it, with the profiles naming that configuration and its launch coverage. The
/// sizing stays the one compiled for the release the configuration resolves to.
pub(crate) fn validate_release_override(
    model: &Model,
    release_id: &str,
    engines: EngineCatalog<'_>,
    hardware_classes: &BTreeMap<String, HardwareClass>,
    sizing: &BTreeMap<SizingKey, CompiledSizing>,
    engine_validator: &dyn EngineDeclarationValidator,
) -> Vec<CatalogDiagnostic> {
    // The overriding release stands in as the line's default for unpinned copies of the
    // configurations, so every existing check runs on it first. A held configuration already runs
    // its pin, the only release it takes in place, so it stays as declared.
    let stands_in = model
        .configurations
        .iter()
        .map(|configuration| {
            held_release(model, configuration).is_none()
                && engines.runs_in_place(model, configuration, release_id)
        })
        .collect::<Vec<_>>();
    let mut lines = engines.lines.clone();
    let mut model = model.clone();
    for (configuration, stands_in) in model.configurations.iter_mut().zip(stands_in) {
        if let Some(line) = lines
            .get_mut(&configuration.engine_line_id)
            .filter(|_| stands_in)
        {
            line.default = release_id.to_owned();
            configuration.pinned_engine_release_id = None;
        }
    }
    let engines = EngineCatalog {
        releases: engines.releases,
        lines: &lines,
    };

    let location = format!("model {:?}", model.model_id);
    let mut diagnostics =
        model::validate_model(&model, engines, hardware_classes, engine_validator)
            .into_iter()
            .map(|error| CatalogDiagnostic::new(&location, error))
            .collect::<Vec<_>>();
    validate_sizing_coverage(
        &BTreeMap::from([(model.model_id.clone(), model)]),
        engines,
        sizing,
        &mut diagnostics,
    );
    diagnostics
}

/// Checks every model against each pinned release of the engine lines its configurations name, the
/// way a development override is checked, so an operator can pick a pin of another configuration.
/// A configuration held on its pin names no line here, since it runs no other release. The default
/// and the candidate need no check: loading validates every configuration against them.
fn pinned_release_problems(
    models: &BTreeMap<String, Model>,
    engines: EngineCatalog<'_>,
    hardware_classes: &BTreeMap<String, HardwareClass>,
    sizing: &BTreeMap<SizingKey, CompiledSizing>,
    engine_validator: &dyn EngineDeclarationValidator,
) -> PinnedReleaseProblems {
    let mut problems = BTreeMap::new();
    for model in models.values() {
        // A held configuration runs no other pin, so its pins are never checked or offered.
        let pinned = model
            .configurations
            .iter()
            .filter(|configuration| held_release(model, configuration).is_none())
            .filter_map(|configuration| engines.line(configuration))
            .flat_map(|line| &line.pinned)
            .collect::<BTreeSet<_>>();
        for release_id in pinned {
            let mut model_problems = validate_release_override(
                model,
                release_id,
                engines,
                hardware_classes,
                sizing,
                engine_validator,
            )
            .into_iter()
            .map(|diagnostic| format!("{:#}", diagnostic.error))
            .collect::<Vec<_>>();
            model_problems.sort();
            problems.insert((model.model_id.clone(), release_id.clone()), model_problems);
        }
    }
    problems
}

/// Returns the engine parameter defaults a configuration takes from a release, narrowed to the
/// parameters it keeps.
pub(crate) fn release_engine_defaults(
    release: &EngineRelease,
    configuration: &ModelEngineConfiguration,
) -> ParameterValues {
    model::engine_default_values(&release_for_configuration(release, configuration))
}

/// Returns `release` with only the engine parameters `configuration` keeps: its parameter schema
/// without the parameters the configuration excludes, wherever the schema lists them, nor the
/// groups left with no member. Borrows
/// the release when it excludes none.
pub(crate) fn release_for_configuration<'a>(
    release: &'a EngineRelease,
    configuration: &ModelEngineConfiguration,
) -> Cow<'a, EngineRelease> {
    if configuration.excluded_engine_parameter_ids.is_empty() {
        return Cow::Borrowed(release);
    }

    let mut narrowed = release.clone();
    if let Some(schema) = narrowed.parameter_schema.as_mut() {
        let excluded = &configuration.excluded_engine_parameter_ids;
        schema
            .parameters
            .retain(|parameter| !excluded.contains(&parameter.parameter_id));
        schema
            .engine_sized_parameter_ids
            .retain(|parameter_id| !excluded.contains(parameter_id));
        let parameters = &schema.parameters;
        schema.parameter_groups.retain(|group| {
            parameters
                .iter()
                .any(|parameter| parameter.group_id.as_ref() == Some(&group.group_id))
        });
    }
    Cow::Owned(narrowed)
}

fn report_duplicates<T>(
    declarations: &[(String, T)],
    kind: &str,
    id: impl Fn(&T) -> &String,
    diagnostics: &mut Vec<CatalogDiagnostic>,
) -> BTreeSet<String> {
    let mut first = BTreeMap::new();
    let mut duplicates = BTreeSet::new();
    for (location, declaration) in declarations {
        let id = id(declaration);
        if let Some(first_location) = first.get(id) {
            duplicates.insert(id.clone());
            diagnostics.push(CatalogDiagnostic::new(
                location,
                anyhow::anyhow!("duplicate {kind} id {id:?}; first declared by {first_location}"),
            ));
        } else {
            first.insert(id, location);
        }
    }
    duplicates
}

fn validate_declarations<T>(
    declarations: Vec<(String, T)>,
    id: impl Fn(&T) -> String,
    validate: impl Fn(&T) -> Vec<anyhow::Error>,
    duplicates: &BTreeSet<String>,
    diagnostics: &mut Vec<CatalogDiagnostic>,
) -> BTreeMap<String, T> {
    let mut index = BTreeMap::new();
    for (location, declaration) in declarations {
        let errors = validate(&declaration);
        let declaration_id = id(&declaration);
        if errors.is_empty() && !duplicates.contains(&declaration_id) {
            index.entry(declaration_id).or_insert(declaration);
        } else {
            diagnostics.extend(
                errors
                    .into_iter()
                    .map(|error| CatalogDiagnostic::new(&location, error)),
            );
        }
    }
    index
}
