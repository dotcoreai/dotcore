//! Immutable catalog declarations for models, engine releases and lines, hardware classes,
//! applications, and upstream model templates, plus the read-only view the workload controllers query.
//!
//! Declarations are read from one or two YAML roots and validated before they are frozen
//! into an immutable value, so callers always read one complete, validated source rather
//! than the raw files. Lookups against that value are deterministic, and a captured
//! deployment snapshot is a fully resolved, immutable view of one selected profile and
//! artifact binding.
//!
//! The catalog sits below every controller: it imports only domain primitives and protocol
//! bindings, and engine-owned payload rules reach it through an injected validator.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("Dotcore supports only Linux and macOS targets");

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error as StdError,
    fmt,
    path::Path,
};

use dotcore_proto::dotcore::catalog::v1::{
    Application, EngineLine, EngineRelease, HardwareClass, HardwareClassRecommendations,
    HardwareRequirements, Model, ModelArtifact, ModelArtifactBinding, ModelEngineConfiguration,
    ModelOptionValues, ModelProfile, ParameterValues, UpstreamModelTemplate,
};
#[cfg(test)]
use dotcore_proto::dotcore::model::v1::ResolvedLocalModelDeploymentSnapshot;
use dotcore_proto::dotcore::model::v1::{
    EngineReleaseChoice, ListCatalogSupportResponse, ModelCatalogSource,
};

pub mod context_behavior;
pub mod launch_rejection;
pub mod options;
pub mod parameter_groups;
mod selector;
mod sensitive_names;
pub mod service;
pub mod shared_parameters;
mod sizing;
mod source;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod typed_parameters;
mod validation;

pub use selector::{SelectorRelation, selector_relation};
pub use sensitive_names::{
    is_sensitive_name, launch_argument_secrets, may_carry_secret, sensitive_argument_values,
};
pub use sizing::{
    ACCELERATOR_MEMORY_RESOURCE, CandidateMemoryEquation, CandidateResourceEstimate,
    CandidateSizingEquations, CompiledCandidateSizing, HOST_MEMORY_RESOURCE,
    ScalarResourceEstimate, SizingError, SizingFitModel, SizingLevel, SizingRecord, SizingStatus,
};
use sizing::{CompiledSizing, SizingKey};
use source::{CatalogSourceRecords, CatalogSourceRole, load_catalog_source};
pub use validation::CatalogDiagnostic;
pub use validation::EngineDeclarationValidator;
pub use validation::{
    OPENAI_COMPATIBLE_TEMPLATE_ID, overlay_parameter_defaults, valid_configuration_value,
    valid_environment_variable, valid_pinned_hugging_face_artifact,
    validate_application_with_policy, validate_parameter_values,
    validate_supplied_parameter_values, validate_upstream_model_template,
};

/// A complete, immutable catalog validated before it is exposed.
#[derive(Clone)]
pub struct Catalog {
    models: BTreeMap<String, Model>,
    engines: BTreeMap<String, EngineRelease>,
    engine_lines: BTreeMap<String, EngineLine>,
    hardware_classes: BTreeMap<String, HardwareClass>,
    hardware_class_parents: BTreeMap<String, String>,
    recommendations: BTreeMap<String, HardwareClassRecommendations>,
    applications: BTreeMap<String, Application>,
    upstream_model_templates: BTreeMap<String, UpstreamModelTemplate>,
    sizing: BTreeMap<SizingKey, CompiledSizing>,
    engine_defaults: validation::ConfigurationEngineDefaults,

    /// Why each model can't run each pinned release of its engine lines, which an operator may
    /// pick; no problems when it can.
    pinned_release_problems: validation::PinnedReleaseProblems,

    /// Releases configurations run in place of the one they resolve to, keyed by model and
    /// configuration id; empty outside development launches and fits.
    engine_release_overrides: BTreeMap<(String, String), String>,

    /// Which source declared each model.
    model_sources: BTreeMap<String, ModelCatalogSource>,

    /// Revision of the master catalog build, when known.
    revision: Option<String>,
}

impl Catalog {
    /// Loads and validates one catalog root into an immutable read view.
    pub fn load(
        catalog_root: &Path,
        engine_validator: &dyn EngineDeclarationValidator,
    ) -> Result<Self, CatalogError> {
        Self::load_with_policy(
            catalog_root,
            OciArtifactPolicy::DigestRequired,
            engine_validator,
        )
    }

    /// Loads one catalog root under an explicit OCI artifact policy.
    pub fn load_with_policy(
        catalog_root: &Path,
        oci_artifact_policy: OciArtifactPolicy,
        engine_validator: &dyn EngineDeclarationValidator,
    ) -> Result<Self, CatalogError> {
        Self::load_from_sources(
            &[(
                "",
                catalog_root,
                CatalogSourceRole::Master,
                ModelCatalogSource::Master,
            )],
            oci_artifact_policy,
            engine_validator,
        )
    }

    /// Builds one catalog view from the master and site declaration sources.
    pub fn load_sources(
        master_catalog_root: &Path,
        site_catalog_root: &Path,
        engine_validator: &dyn EngineDeclarationValidator,
    ) -> Result<Self, CatalogError> {
        Self::load_sources_with_policy(
            master_catalog_root,
            site_catalog_root,
            OciArtifactPolicy::DigestRequired,
            engine_validator,
        )
    }

    /// Builds one catalog view from both sources under an explicit OCI artifact policy.
    pub fn load_sources_with_policy(
        master_catalog_root: &Path,
        site_catalog_root: &Path,
        oci_artifact_policy: OciArtifactPolicy,
        engine_validator: &dyn EngineDeclarationValidator,
    ) -> Result<Self, CatalogError> {
        Self::load_from_sources(
            &[
                (
                    "master catalog",
                    master_catalog_root,
                    CatalogSourceRole::Master,
                    ModelCatalogSource::Master,
                ),
                (
                    "site catalog",
                    site_catalog_root,
                    CatalogSourceRole::Layer,
                    ModelCatalogSource::Site,
                ),
            ],
            oci_artifact_policy,
            engine_validator,
        )
    }

    /// Builds one private development catalog view from immutable master and additive declarations.
    pub fn load_development_sources(
        master_catalog_root: &Path,
        development_catalog_root: &Path,
        engine_validator: &dyn EngineDeclarationValidator,
    ) -> Result<Self, CatalogError> {
        Self::load_from_sources(
            &[
                (
                    "master catalog",
                    master_catalog_root,
                    CatalogSourceRole::Master,
                    ModelCatalogSource::Master,
                ),
                (
                    "development catalog",
                    development_catalog_root,
                    CatalogSourceRole::Layer,
                    ModelCatalogSource::Development,
                ),
            ],
            OciArtifactPolicy::Development,
            engine_validator,
        )
    }

    /// Returns this catalog with one model running another release of its engine line, for
    /// development launches and sizing fits. Each configuration of the model whose line holds the
    /// release as its default, candidate or a pinned release runs it in place of the release it
    /// resolves to, except that a deprecated model's pinned configuration takes only its pin. The
    /// model is checked against the release first, as loading checks it against the releases it
    /// resolves to; a release none of its configurations can run is rejected with the reason.
    pub fn with_engine_release(
        &self,
        model_id: &CatalogModelId,
        engine_release_id: &str,
        engine_validator: &dyn EngineDeclarationValidator,
    ) -> Result<Self, CatalogError> {
        let model = self.models.get(&model_id.0).ok_or_else(|| {
            CatalogError::Invalid(anyhow::anyhow!(
                "model {:?} is not in the catalog",
                model_id.0
            ))
        })?;
        let engines = self.engine_catalog();
        let configurations = model
            .configurations
            .iter()
            .filter(|configuration| engines.runs_in_place(model, configuration, engine_release_id))
            .collect::<Vec<_>>();
        let Some(release) = self
            .engines
            .get(engine_release_id)
            .filter(|_| !configurations.is_empty())
        else {
            return Err(CatalogError::Invalid(
                validation::release_outside_model_lines(engines, model, engine_release_id),
            ));
        };

        let mut diagnostics = validation::validate_release_override(
            model,
            engine_release_id,
            engines,
            &self.hardware_classes,
            &self.sizing,
            engine_validator,
        );
        if !diagnostics.is_empty() {
            diagnostics.sort_by_key(|diagnostic| diagnostic.to_string());
            return Err(CatalogError::diagnostics(diagnostics));
        }

        let mut catalog = self.clone();
        for configuration in configurations {
            let key = (
                model.model_id.clone(),
                configuration.configuration_id.clone(),
            );
            catalog.engine_defaults.insert(
                key.clone(),
                validation::release_engine_defaults(release, configuration),
            );
            catalog
                .engine_release_overrides
                .insert(key, engine_release_id.to_owned());
        }
        Ok(catalog)
    }

    /// Returns this catalog stamped with the revision of the master catalog build it was loaded
    /// from; `None` when the build has no known revision.
    pub fn with_revision(mut self, revision: Option<String>) -> Self {
        self.revision = revision;
        self
    }

    /// Revision of the master catalog build, or `None` when unknown.
    pub fn revision(&self) -> Option<&str> {
        self.revision.as_deref()
    }

    /// Which catalog declared the model; unspecified when the catalog doesn't hold it.
    pub fn model_source(&self, model_id: &CatalogModelId) -> ModelCatalogSource {
        self.model_sources
            .get(&model_id.0)
            .copied()
            .unwrap_or(ModelCatalogSource::Unspecified)
    }

    /// Returns a protobuf-only declaration projection for read-only consumers.
    ///
    /// This projection intentionally excludes private sizing. Clone the catalog or reload its YAML
    /// sources when a complete catalog copy is required.
    pub fn protobuf_records_without_sizing(&self) -> ProtobufCatalogRecords {
        ProtobufCatalogRecords {
            models: self.models.values().cloned().collect(),
            engine_releases: self.engines.values().cloned().collect(),
            hardware_classes: self.hardware_classes.values().cloned().collect(),
            applications: self.applications.values().cloned().collect(),
            upstream_model_templates: self.upstream_model_templates.values().cloned().collect(),
        }
    }

    /// Returns cloned model declarations in deterministic identity order.
    pub fn list_model_releases(&self) -> Vec<Model> {
        self.models.values().cloned().collect()
    }

    /// Returns cloned engine release declarations in deterministic identity order.
    pub fn list_engine_releases(&self) -> Vec<EngineRelease> {
        self.engines.values().cloned().collect()
    }

    /// Returns cloned engine line declarations in deterministic identity order.
    pub fn list_engine_lines(&self) -> Vec<EngineLine> {
        self.engine_lines.values().cloned().collect()
    }

    /// Returns cloned hardware class declarations in deterministic identity order.
    pub fn list_hardware_classes(&self) -> Vec<HardwareClass> {
        self.hardware_classes.values().cloned().collect()
    }

    /// The narrowest master catalog class wider than each hardware class, keyed by class id; a
    /// class no master class is wider than has none.
    pub fn hardware_class_parents(&self) -> &BTreeMap<String, String> {
        &self.hardware_class_parents
    }

    /// Returns the model recommendations of every hardware class that declares them, ordered by
    /// class id, each list in its declared priority order.
    pub fn list_hardware_class_recommendations(&self) -> Vec<HardwareClassRecommendations> {
        self.recommendations.values().cloned().collect()
    }

    /// How well the catalog supports each model configuration on each hardware class it supports,
    /// in sizing work order, with the declared recommendation lists and the rows each entry
    /// resolves to. Advisory, and read from the catalog alone.
    pub fn list_catalog_support(&self) -> ListCatalogSupportResponse {
        sizing::catalog_support(self)
    }

    /// Returns cloned application declarations in deterministic identity order.
    pub fn list_application_releases(&self) -> Vec<Application> {
        self.applications.values().cloned().collect()
    }

    /// Returns cloned upstream model templates in deterministic identity order.
    pub fn list_upstream_model_templates(&self) -> Vec<UpstreamModelTemplate> {
        self.upstream_model_templates.values().cloned().collect()
    }

    /// Returns one cloned upstream model template for controller-owned snapshot construction.
    pub fn upstream_model_template(
        &self,
        upstream_model_template_id: &str,
    ) -> Option<UpstreamModelTemplate> {
        self.upstream_model_templates
            .get(upstream_model_template_id)
            .cloned()
    }

    /// Returns model-local profiles for candidate selection.
    pub fn profiles_for_model(&self, model_id: &CatalogModelId) -> Vec<ModelProfile> {
        self.models
            .get(&model_id.0)
            .map(|model| model.profiles.clone())
            .unwrap_or_default()
    }

    /// Picks the engine release a local selection of a profile runs: the one its configurations
    /// resolve to when `engine_release_id` is empty or names it, else the named release when they
    /// can run it, as a live release of their engine line the model fits. Validation keeps one
    /// line and pin for every configuration of a profile, so the pick doesn't depend on the target.
    pub fn pick_engine_release(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
        engine_release_id: &str,
    ) -> Result<EngineReleasePick, EngineReleaseNotRunnable> {
        if engine_release_id.is_empty() {
            return Ok(EngineReleasePick::default());
        }
        let configuration = self
            .selected_model_profile(model_id, profile_id)
            .and_then(|(model, profile)| self.profile_configuration(model, profile));
        let releases = configuration
            .map(|configuration| {
                self.configuration_releases(
                    &model_id.0,
                    configuration,
                    &EngineReleasePick::default(),
                )
            })
            .unwrap_or_default();
        match releases
            .iter()
            .position(|release| release.engine_release_id == engine_release_id)
        {
            Some(0) => Ok(EngineReleasePick::default()),
            Some(_) => Ok(EngineReleasePick {
                named_release: Some(engine_release_id.to_owned()),
            }),
            None => Err(EngineReleaseNotRunnable {
                model_id: model_id.0.clone(),
                profile_id: profile_id.to_owned(),
                engine_release_id: engine_release_id.to_owned(),
                reason: Box::new(self.release_refusal(
                    &model_id.0,
                    configuration,
                    engine_release_id,
                )),
                runnable_engine_release_ids: releases
                    .iter()
                    .map(|release| release.engine_release_id.clone())
                    .collect(),
            }),
        }
    }

    /// The engine release a profile's configurations resolve to when no release is picked; none
    /// when the catalog doesn't hold the profile or its release.
    pub fn profile_engine_release_id(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
    ) -> Option<&str> {
        let (model, profile) = self.selected_model_profile(model_id, profile_id)?;
        let configuration = self.profile_configuration(model, profile)?;
        self.configuration_releases(
            &model.model_id,
            configuration,
            &EngineReleasePick::default(),
        )
        .first()
        .map(|release| release.engine_release_id.as_str())
    }

    /// The engine release a model configuration resolves to when no release is picked; none when
    /// the catalog doesn't hold the configuration or its release.
    pub fn configuration_engine_release_id(
        &self,
        model_id: &str,
        configuration_id: &str,
    ) -> Option<&str> {
        let configuration = self.model_configuration(model_id, configuration_id)?;
        self.configuration_releases(model_id, configuration, &EngineReleasePick::default())
            .first()
            .map(|release| release.engine_release_id.as_str())
    }

    /// The engine releases a configuration can run, newest upstream date first and ties by release
    /// ID, each with the sizing status of the configuration's binding on one hardware class when it
    /// runs it. Empty when the catalog doesn't hold the configuration or its line.
    pub fn engine_release_choices(
        &self,
        model_id: &str,
        configuration_id: &str,
        hardware_class_id: &str,
        binding_id: &str,
    ) -> Vec<EngineReleaseChoice> {
        let Some(configuration) = self.model_configuration(model_id, configuration_id) else {
            return Vec::new();
        };
        if self.engine_catalog().line(configuration).is_none() {
            return Vec::new();
        }
        let mut releases =
            self.configuration_releases(model_id, configuration, &EngineReleasePick::default());
        // Release dates are validated as YYYY-MM-DD, so their text sorts as the dates do.
        releases.sort_by(|left, right| {
            right
                .released_on
                .cmp(&left.released_on)
                .then_with(|| left.engine_release_id.cmp(&right.engine_release_id))
        });
        releases
            .into_iter()
            .map(|release| EngineReleaseChoice {
                engine_release_id: release.engine_release_id.clone(),
                engine_version: release.version.clone(),
                released_on: release.released_on.clone(),
                sizing_status: Some(
                    self.sizing_status(
                        model_id,
                        configuration_id,
                        hardware_class_id,
                        binding_id,
                        &release.engine_release_id,
                    )
                    .to_proto(),
                ),
            })
            .collect()
    }

    /// Returns the profile-selected artifact binding and the engine parameter defaults that hold on
    /// every configuration the profile names, on the `picked` engine release: the profile's
    /// defaults the release declares, then the release's engine default of each parameter the
    /// profile leaves out. A parameter one configuration excludes stays out, for resolution to add
    /// on the configurations that carry it. The context values and parameters with no default stay
    /// out for resolution to derive.
    pub fn local_defaults_for(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
        picked: &EngineReleasePick,
    ) -> Option<(String, ParameterValues)> {
        let (model, profile) = self.selected_model_profile(model_id, profile_id)?;
        let configuration = self.profile_configuration(model, profile)?;
        let mut defaults = self.configuration_defaults(model, profile, configuration, picked)?;
        let excluded = profile
            .configuration_ids
            .iter()
            .filter_map(|configuration_id| {
                self.model_configuration(&model.model_id, configuration_id)
            })
            .flat_map(|configuration| &configuration.excluded_engine_parameter_ids)
            .collect::<BTreeSet<_>>();
        defaults
            .values
            .retain(|value| !excluded.contains(&value.parameter_id));
        Some((profile.default_model_artifact_binding_id.clone(), defaults))
    }

    /// Returns the engine parameter defaults of one configuration a profile names, on the `picked`
    /// engine release: the defaults every configuration shares, with those of the parameters only
    /// some configurations carry. Validation keeps the shared ones identical in every
    /// configuration, so they don't depend on the target.
    pub fn local_configuration_defaults_for(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
        configuration_id: &str,
        picked: &EngineReleasePick,
    ) -> Option<ParameterValues> {
        let (model, profile) = self.selected_model_profile(model_id, profile_id)?;
        if !profile
            .configuration_ids
            .iter()
            .any(|named| named == configuration_id)
        {
            return None;
        }
        let configuration = self.model_configuration(&model.model_id, configuration_id)?;
        self.configuration_defaults(model, profile, configuration, picked)
    }

    /// Returns sparse option defaults declared by one profile.
    pub fn local_option_defaults_for(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
    ) -> Option<Vec<ModelOptionValues>> {
        let (_, profile) = self.selected_model_profile(model_id, profile_id)?;
        Some(profile.option_defaults.clone())
    }

    /// Returns the validated immutable declarations of one local selection, one per configuration
    /// of the profile that holds the binding, in profile order. Each has the `picked` engine
    /// release and every supported hardware class. Choosing one configuration, one artifact of
    /// its release and one class for a target is the inference controller's selection.
    pub fn local_model_declarations(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
        binding_id: &str,
        picked: &EngineReleasePick,
    ) -> Result<Vec<CatalogLocalModelDeclarations>, CatalogError> {
        let (model, profile) = self
            .selected_model_profile(model_id, profile_id)
            .ok_or_else(|| {
                CatalogError::Invalid(anyhow::anyhow!("selected model profile is stale"))
            })?;
        let mut variants = Vec::new();
        for configuration_id in &profile.configuration_ids {
            let configuration = model
                .configurations
                .iter()
                .find(|value| &value.configuration_id == configuration_id)
                .ok_or_else(|| {
                    CatalogError::Invalid(anyhow::anyhow!("selected engine configuration is stale"))
                })?;
            let Some(binding) = configuration
                .artifact_bindings
                .iter()
                .find(|value| value.binding_id == binding_id)
            else {
                continue;
            };
            variants.push(self.local_configuration_declarations(
                model,
                profile,
                configuration,
                binding,
                picked,
            )?);
        }
        if variants.is_empty() {
            return Err(CatalogError::Invalid(anyhow::anyhow!(
                "selected model artifact binding is not supported by any profile configuration"
            )));
        }
        Ok(variants)
    }

    /// Derives the engine parameter values a local selection omitted on one hardware class, in
    /// parameter id order. A binding without sizing derives nothing.
    pub fn derive_local_parameters(
        &self,
        model_id: &str,
        configuration_id: &str,
        hardware_class_id: &str,
        binding_id: &str,
        engine_parameter_values: &ParameterValues,
        option_values: &[ModelOptionValues],
    ) -> Result<Vec<(String, u64)>, SizingError> {
        let key = SizingKey {
            model_id: model_id.to_owned(),
            configuration_id: configuration_id.to_owned(),
            hardware_class_id: hardware_class_id.to_owned(),
            binding_id: binding_id.to_owned(),
        };
        match self.sizing.get(&key) {
            Some(sizing) => sizing.derive(engine_parameter_values, option_values),
            None => Ok(Vec::new()),
        }
    }

    /// The sizing record of a configuration's binding on one hardware class: its level, date and
    /// the release it was set on; none when it isn't sized. Whether estimates exist depends on it
    /// alone, whatever release the configuration runs.
    pub fn sizing_record(
        &self,
        model_id: &str,
        configuration_id: &str,
        hardware_class_id: &str,
        binding_id: &str,
    ) -> Option<SizingRecord<'_>> {
        let key = SizingKey {
            model_id: model_id.to_owned(),
            configuration_id: configuration_id.to_owned(),
            hardware_class_id: hardware_class_id.to_owned(),
            binding_id: binding_id.to_owned(),
        };
        self.sizing.get(&key).map(CompiledSizing::record)
    }

    /// How well a configuration's binding is sized on one hardware class when it runs an engine
    /// release. Sizing counts on the releases that hold memory the same way as the one the
    /// configuration runs, or as the one the sizing was set on; on any other release the binding
    /// is not sized.
    pub fn sizing_status(
        &self,
        model_id: &str,
        configuration_id: &str,
        hardware_class_id: &str,
        binding_id: &str,
        engine_release_id: &str,
    ) -> SizingStatus {
        let Some(record) =
            self.sizing_record(model_id, configuration_id, hardware_class_id, binding_id)
        else {
            return SizingStatus::NotSized;
        };
        if record.engine_release_id != engine_release_id
            && self
                .model_configuration(model_id, configuration_id)
                .is_some_and(sizes_request_cap)
        {
            return SizingStatus::NotSized;
        }
        // Sizing compiles only for a configuration whose engine line the catalog holds.
        let Some(line) = self.configuration_line(model_id, configuration_id) else {
            return SizingStatus::NotSized;
        };
        sizing::sizing_status(
            &record,
            line,
            model_id,
            configuration_id,
            self.configuration_engine_release_id(model_id, configuration_id),
            engine_release_id,
        )
    }

    /// Whether two engine releases hold memory the same way for a configuration: they are the same
    /// release, or its engine line links them by same-sizing entries that don't except it.
    pub fn shares_sizing(
        &self,
        model_id: &str,
        configuration_id: &str,
        engine_release_id: &str,
        other_engine_release_id: &str,
    ) -> bool {
        if self
            .model_configuration(model_id, configuration_id)
            .is_some_and(sizes_request_cap)
        {
            return engine_release_id == other_engine_release_id;
        }
        engine_release_id == other_engine_release_id
            || self
                .configuration_line(model_id, configuration_id)
                .is_some_and(|line| {
                    sizing::shares_sizing(
                        line,
                        model_id,
                        configuration_id,
                        engine_release_id,
                        other_engine_release_id,
                    )
                })
    }

    /// Evaluates private sizing from a concrete local selection on one hardware class and its
    /// normalized values.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_local_sizing_inputs(
        &self,
        model_id: &str,
        configuration_id: &str,
        hardware_class_id: &str,
        binding_id: &str,
        resolved_model_artifact_id: Option<&str>,
        resolved_auxiliary_artifact_ids: &[String],
        engine_parameter_values: &ParameterValues,
        option_values: &[ModelOptionValues],
    ) -> Result<Vec<ScalarResourceEstimate>, SizingError> {
        let key = SizingKey {
            model_id: model_id.to_owned(),
            configuration_id: configuration_id.to_owned(),
            hardware_class_id: hardware_class_id.to_owned(),
            binding_id: binding_id.to_owned(),
        };
        let Some(sizing) = self.sizing.get(&key) else {
            return Ok(Vec::new());
        };
        let binding = self
            .models
            .get(model_id)
            .and_then(|model| {
                model
                    .configurations
                    .iter()
                    .find(|configuration| configuration.configuration_id == configuration_id)
            })
            .and_then(|configuration| {
                configuration
                    .artifact_bindings
                    .iter()
                    .find(|binding| binding.binding_id == binding_id)
            })
            .ok_or_else(|| SizingError::evaluation("resolved sizing binding is unavailable"))?;
        if resolved_model_artifact_id != Some(binding.model_artifact_id.as_str())
            || !binding
                .auxiliary_artifact_ids
                .iter()
                .all(|id| resolved_auxiliary_artifact_ids.contains(id))
        {
            return Err(SizingError::evaluation(
                "resolved local selection does not match sizing binding",
            ));
        }

        sizing.evaluate(engine_parameter_values, option_values)
    }

    /// Whether a sized binding declares an estimate of `resource` on a hardware class.
    pub fn declares_sizing_estimate(
        &self,
        model_id: &str,
        configuration_id: &str,
        hardware_class_id: &str,
        binding_id: &str,
        resource: &str,
    ) -> bool {
        self.sizing
            .get(&SizingKey {
                model_id: model_id.to_owned(),
                configuration_id: configuration_id.to_owned(),
                hardware_class_id: hardware_class_id.to_owned(),
                binding_id: binding_id.to_owned(),
            })
            .is_some_and(|sizing| sizing.declares_estimate(resource))
    }

    /// Builds a linear fit model for one binding's sizing on one hardware class, for fitting
    /// constants from telemetry or checking the stored ones against it. An inline equation may
    /// also use the binding's declared parameters and the extra symbols.
    #[allow(clippy::too_many_arguments)]
    pub fn sizing_fit(
        &self,
        model_id: &str,
        configuration_id: &str,
        hardware_class_id: &str,
        binding_id: &str,
        equation: SizingFitEquation<'_>,
        unknowns: &[String],
        extra_symbols: &[String],
    ) -> Result<SizingFitTarget, SizingError> {
        self.sizing_fit_on_release(
            model_id,
            configuration_id,
            hardware_class_id,
            binding_id,
            equation,
            unknowns,
            extra_symbols,
            &EngineReleasePick::default(),
        )
    }

    /// Builds the fit against the engine schema of a catalog selection, without overriding it.
    #[allow(clippy::too_many_arguments)]
    pub fn sizing_fit_on_release(
        &self,
        model_id: &str,
        configuration_id: &str,
        hardware_class_id: &str,
        binding_id: &str,
        equation: SizingFitEquation<'_>,
        unknowns: &[String],
        extra_symbols: &[String],
        picked: &EngineReleasePick,
    ) -> Result<SizingFitTarget, SizingError> {
        let configuration = self
            .models
            .get(model_id)
            .and_then(|model| {
                model
                    .configurations
                    .iter()
                    .find(|configuration| configuration.configuration_id == configuration_id)
            })
            .ok_or_else(|| SizingError::evaluation("model configuration is not in the catalog"))?;
        if !configuration
            .hardware_support
            .iter()
            .any(|support| support.hardware_class_id == hardware_class_id)
        {
            return Err(SizingError::evaluation(
                "model configuration does not support the hardware class",
            ));
        }
        let binding = configuration
            .artifact_bindings
            .iter()
            .find(|binding| binding.binding_id == binding_id)
            .ok_or_else(|| SizingError::evaluation("artifact binding is not in the catalog"))?;
        let compiled = self.sizing.get(&SizingKey {
            model_id: model_id.to_owned(),
            configuration_id: configuration_id.to_owned(),
            hardware_class_id: hardware_class_id.to_owned(),
            binding_id: binding_id.to_owned(),
        });
        let engine_release = self
            .configuration_release(model_id, configuration, picked)
            .ok_or_else(|| SizingError::evaluation("model configuration has no engine release"))?;

        let model = match equation {
            SizingFitEquation::Estimate(resource) => compiled
                .ok_or_else(|| SizingError::evaluation("artifact binding declares no sizing"))?
                .fit_model(resource, unknowns)?,
            SizingFitEquation::Stored(resource) => compiled
                .ok_or_else(|| SizingError::evaluation("artifact binding declares no sizing"))?
                .check_model(resource)?,
            SizingFitEquation::Inline(equation) => sizing::inline_fit_model(
                equation,
                engine_release.parameter_schema.as_ref().ok_or_else(|| {
                    SizingError::evaluation("model configuration has no engine parameter schema")
                })?,
                configuration,
                compiled
                    .map(|sizing| sizing.parameters().clone())
                    .unwrap_or_default(),
                unknowns,
                extra_symbols,
            )?,
        };
        Ok(SizingFitTarget {
            model,
            binding: binding.clone(),
            configuration: configuration.clone(),
            engine_release_id: engine_release.engine_release_id.clone(),
            engine_kind: engine_release.engine_kind,
        })
    }

    #[cfg(test)]
    fn evaluate_local_sizing(
        &self,
        local: &ResolvedLocalModelDeploymentSnapshot,
        binding_id: &str,
    ) -> Result<Vec<ScalarResourceEstimate>, SizingError> {
        let values = local.engine_parameter_values.as_ref().ok_or_else(|| {
            SizingError::evaluation("resolved local selection has no engine parameter values")
        })?;
        let option_values = local
            .resolved_options
            .iter()
            .map(|option| {
                option
                    .values
                    .clone()
                    .ok_or_else(|| SizingError::evaluation("resolved model option has no values"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let auxiliary_ids = local
            .auxiliary_artifacts
            .iter()
            .map(|artifact| artifact.auxiliary_artifact_id.clone())
            .collect::<Vec<_>>();
        let hardware_class_id = local
            .hardware_support
            .as_ref()
            .map(|support| support.hardware_class_id.as_str())
            .unwrap_or_default();
        self.evaluate_local_sizing_inputs(
            &local.model_id,
            &local.configuration_id,
            hardware_class_id,
            binding_id,
            local
                .model_artifact
                .as_ref()
                .map(|artifact| artifact.artifact_id.as_str()),
            &auxiliary_ids,
            values,
            &option_values,
        )
    }

    fn load_from_sources(
        sources: &[(&str, &Path, CatalogSourceRole, ModelCatalogSource)],
        oci_artifact_policy: OciArtifactPolicy,
        engine_validator: &dyn EngineDeclarationValidator,
    ) -> Result<Self, CatalogError> {
        let mut diagnostics = Vec::new();
        let mut records = CatalogSourceRecords::default();
        let mut model_sources = BTreeMap::new();
        for (source, catalog_root, role, declared_by) in sources {
            let earlier_models = records.models.len();
            load_catalog_source(catalog_root, source, *role, &mut records, &mut diagnostics);
            for (_, model) in &records.models[earlier_models..] {
                model_sources
                    .entry(model.model_id.clone())
                    .or_insert(*declared_by);
            }
        }
        let validated = validation::validate_catalog(
            records,
            oci_artifact_policy,
            engine_validator,
            &mut diagnostics,
        );
        if diagnostics.is_empty() {
            Ok(Self {
                models: validated.models,
                engines: validated.engines,
                engine_lines: validated.engine_lines,
                hardware_classes: validated.hardware_classes,
                hardware_class_parents: validated.hardware_class_parents,
                recommendations: validated.recommendations,
                applications: validated.applications,
                upstream_model_templates: validated.upstream_model_templates,
                sizing: validated.sizing,
                engine_defaults: validated.engine_defaults,
                pinned_release_problems: validated.pinned_release_problems,
                engine_release_overrides: BTreeMap::new(),
                model_sources,
                revision: None,
            })
        } else {
            diagnostics.sort_by_key(|diagnostic| diagnostic.to_string());
            Err(CatalogError::diagnostics(diagnostics))
        }
    }

    fn selected_model_profile(
        &self,
        model_id: &CatalogModelId,
        profile_id: &str,
    ) -> Option<(&Model, &dotcore_proto::dotcore::catalog::v1::ModelProfile)> {
        let model = self.models.get(&model_id.0)?;
        let profile = model
            .profiles
            .iter()
            .find(|value| value.profile_id == profile_id)?;
        Some((model, profile))
    }

    /// The configuration a profile's selection reads its engine release and shared defaults from:
    /// its first, since validation keeps them identical in every configuration the profile names.
    fn profile_configuration<'a>(
        &self,
        model: &'a Model,
        profile: &ModelProfile,
    ) -> Option<&'a ModelEngineConfiguration> {
        let configuration_id = profile.configuration_ids.first()?;
        model
            .configurations
            .iter()
            .find(|configuration| &configuration.configuration_id == configuration_id)
    }

    /// The profile's engine parameter defaults over one configuration's engine defaults on the
    /// `picked` engine release; none when the configuration doesn't resolve to it.
    fn configuration_defaults(
        &self,
        model: &Model,
        profile: &ModelProfile,
        configuration: &ModelEngineConfiguration,
        picked: &EngineReleasePick,
    ) -> Option<ParameterValues> {
        let profile_defaults = profile.engine_parameter_defaults.as_ref()?;
        let releases = self.configuration_releases(&model.model_id, configuration, picked);
        let release = *releases.first()?;
        if picked
            .named_release
            .as_ref()
            .is_some_and(|picked| picked != &release.engine_release_id)
        {
            return None;
        }
        // Loading computes the engine defaults of the release a configuration resolves to.
        let engine_defaults = match picked.named_release {
            Some(_) => validation::release_engine_defaults(release, configuration),
            None => self
                .engine_defaults
                .get(&(
                    model.model_id.clone(),
                    configuration.configuration_id.clone(),
                ))
                .cloned()
                .unwrap_or_default(),
        };
        let profile_defaults = validation::values_applying_to(profile_defaults, release, &releases);
        Some(overlay_parameter_defaults(
            &profile_defaults,
            &engine_defaults,
        ))
    }

    /// The engine line a model configuration names, when the catalog holds both.
    fn configuration_line(&self, model_id: &str, configuration_id: &str) -> Option<&EngineLine> {
        let configuration = self.model_configuration(model_id, configuration_id)?;
        self.engine_catalog().line(configuration)
    }

    /// A model's configuration, when the catalog holds both.
    fn model_configuration(
        &self,
        model_id: &str,
        configuration_id: &str,
    ) -> Option<&ModelEngineConfiguration> {
        self.models
            .get(model_id)?
            .configurations
            .iter()
            .find(|configuration| configuration.configuration_id == configuration_id)
    }

    /// The catalog's engine releases with the lines that give each its role.
    fn engine_catalog(&self) -> validation::EngineCatalog<'_> {
        validation::EngineCatalog {
            releases: &self.engines,
            lines: &self.engine_lines,
        }
    }

    /// The release a model configuration runs, narrowed to its engine parameters: the `picked`
    /// one, else its development override, else its pin, else its line's default.
    fn configuration_release(
        &self,
        model_id: &str,
        configuration: &ModelEngineConfiguration,
        picked: &EngineReleasePick,
    ) -> Option<std::borrow::Cow<'_, EngineRelease>> {
        self.configuration_releases(model_id, configuration, picked)
            .first()
            .map(|release| validation::release_for_configuration(release, configuration))
    }

    /// Every release a model configuration can run, the one it runs first: the `picked` one when
    /// the others hold it, then its development override, then the releases it resolves to
    /// without one, then the other pinned releases of its line the model fits. A deprecated
    /// model's pinned configuration runs its pin alone. Empty when the catalog doesn't hold the
    /// model.
    fn configuration_releases(
        &self,
        model_id: &str,
        configuration: &ModelEngineConfiguration,
        picked: &EngineReleasePick,
    ) -> Vec<&EngineRelease> {
        let Some(model) = self.models.get(model_id) else {
            return Vec::new();
        };
        let engines = self.engine_catalog();
        let mut releases = engines.resolvable_releases(model, configuration);
        let other_pins = engines
            .line(configuration)
            .filter(|_| validation::held_release(model, configuration).is_none())
            .map(|line| line.pinned.as_slice())
            .unwrap_or_default();
        for release_id in other_pins {
            let fits = self
                .pinned_release_problems
                .get(&(model_id.to_owned(), release_id.clone()))
                .is_some_and(Vec::is_empty);
            if let Some(release) = self.engines.get(release_id).filter(|_| fits)
                && !releases
                    .iter()
                    .any(|known| known.engine_release_id == release.engine_release_id)
            {
                releases.push(release);
            }
        }
        if let Some(release) = self
            .engine_release_overrides
            .get(&(model_id.to_owned(), configuration.configuration_id.clone()))
            .and_then(|release_id| self.engines.get(release_id))
        {
            releases.retain(|known| known.engine_release_id != release.engine_release_id);
            releases.insert(0, release);
        }
        if let Some(position) = picked.named_release.as_ref().and_then(|picked| {
            releases
                .iter()
                .position(|release| &release.engine_release_id == picked)
        }) {
            let release = releases.remove(position);
            releases.insert(0, release);
        }
        releases
    }

    /// Why a model's configuration can't run a release it names: the line retired it, the line
    /// holds it but the model is deprecated and held on its pin or doesn't fit it, another line
    /// holds it, or the catalog doesn't.
    fn release_refusal(
        &self,
        model_id: &str,
        configuration: Option<&ModelEngineConfiguration>,
        engine_release_id: &str,
    ) -> EngineReleaseRefusal {
        let line =
            configuration.and_then(|configuration| self.engine_catalog().line(configuration));
        let retired_by = |line: &&EngineLine| line.retired.iter().any(|id| id == engine_release_id);
        if let Some(line) = line {
            if retired_by(&line) {
                return EngineReleaseRefusal::Retired {
                    engine_line_id: line.engine_line_id.clone(),
                };
            }
            if validation::holds_release(line, engine_release_id) {
                if let Some(pin) = self.models.get(model_id).zip(configuration).and_then(
                    |(model, configuration)| validation::held_release(model, configuration),
                ) {
                    return EngineReleaseRefusal::Deprecated {
                        pinned_engine_release_id: pin.to_owned(),
                    };
                }
                return EngineReleaseRefusal::DoesNotFit {
                    problems: self
                        .pinned_release_problems
                        .get(&(model_id.to_owned(), engine_release_id.to_owned()))
                        .cloned()
                        .unwrap_or_default(),
                };
            }
        }
        let lines = || self.engine_lines.values();
        if let Some(other) =
            lines().find(|other| validation::holds_release(other, engine_release_id))
        {
            return EngineReleaseRefusal::OtherLine {
                engine_line_id: other.engine_line_id.clone(),
                expected_engine_line_id: line
                    .map(|line| line.engine_line_id.clone())
                    .unwrap_or_default(),
            };
        }
        match lines().find(retired_by) {
            Some(other) => EngineReleaseRefusal::Retired {
                engine_line_id: other.engine_line_id.clone(),
            },
            None => EngineReleaseRefusal::NotInCatalog,
        }
    }

    /// Reads the declarations of one configuration of a profile with one of its bindings on the
    /// `picked` engine release.
    fn local_configuration_declarations(
        &self,
        model: &Model,
        profile: &ModelProfile,
        configuration: &ModelEngineConfiguration,
        binding: &ModelArtifactBinding,
        picked: &EngineReleasePick,
    ) -> Result<CatalogLocalModelDeclarations, CatalogError> {
        let engine_release = self
            .configuration_release(&model.model_id, configuration, picked)
            .filter(|release| {
                picked
                    .named_release
                    .as_ref()
                    .is_none_or(|picked| picked == &release.engine_release_id)
            })
            .ok_or_else(|| {
                CatalogError::Invalid(anyhow::anyhow!("selected engine release is stale"))
            })?
            .into_owned();
        let model_artifact = model
            .artifacts
            .iter()
            .find(|value| value.artifact_id == binding.model_artifact_id)
            .ok_or_else(|| {
                CatalogError::Invalid(anyhow::anyhow!("selected model artifact is stale"))
            })?;
        let hardware_support = configuration
            .hardware_support
            .iter()
            .map(|support| {
                let hardware_class = self
                    .hardware_classes
                    .get(&support.hardware_class_id)
                    .ok_or_else(|| {
                        CatalogError::Invalid(anyhow::anyhow!(
                            "selected configuration's hardware class is stale"
                        ))
                    })?;
                Ok(SupportedHardwareClass {
                    hardware_class: hardware_class.clone(),
                    hardware_requirements: support.hardware_requirements,
                })
            })
            .collect::<Result<Vec<_>, CatalogError>>()?;

        Ok(CatalogLocalModelDeclarations {
            model: model.clone(),
            profile: profile.clone(),
            configuration: configuration.clone(),
            binding: binding.clone(),
            engine_release,
            hardware_support,
            model_artifact: model_artifact.clone(),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_test_model_artifact_digests_omitted(mut self, model_id: &str) -> Self {
        let clear =
            |source: &mut dotcore_proto::dotcore::catalog::v1::HuggingFaceArtifactSource| {
                use dotcore_proto::dotcore::catalog::v1::hugging_face_artifact_source::Content;
                match source.content.as_mut().expect("test artifact content") {
                    Content::File(file) => file.provenance_digest.clear(),
                    Content::Snapshot(snapshot) => {
                        for file in &mut snapshot.files {
                            file.provenance_digest.clear();
                        }
                    }
                }
            };
        let model = self.models.get_mut(model_id).expect("test catalog model");
        for artifact in &mut model.artifacts {
            clear(
                artifact
                    .source
                    .as_mut()
                    .expect("test model artifact source"),
            );
        }
        for artifact in &mut model.auxiliary_artifacts {
            clear(
                artifact
                    .source
                    .as_mut()
                    .expect("test auxiliary artifact source"),
            );
        }
        self
    }
}

impl fmt::Debug for Catalog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Catalog")
            .field("model_ids", &self.models.keys().collect::<Vec<_>>())
            .field(
                "engine_release_ids",
                &self.engines.keys().collect::<Vec<_>>(),
            )
            .field(
                "engine_line_ids",
                &self.engine_lines.keys().collect::<Vec<_>>(),
            )
            .field(
                "hardware_class_ids",
                &self.hardware_classes.keys().collect::<Vec<_>>(),
            )
            .field(
                "recommendation_hardware_class_ids",
                &self.recommendations.keys().collect::<Vec<_>>(),
            )
            .field(
                "application_ids",
                &self.applications.keys().collect::<Vec<_>>(),
            )
            .field(
                "upstream_model_template_ids",
                &self.upstream_model_templates.keys().collect::<Vec<_>>(),
            )
            .field("sizing_keys", &self.sizing.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Immutable catalog declarations of one local selection on one of its profile's configurations,
/// for controller-owned resolution.
///
/// The engine release is the one the configuration runs, the operator's pick, its override, pin or
/// line's default, narrowed to the configuration's engine parameters; every artifact of it is a
/// candidate for the target. The supported hardware classes keep the configuration's order and are never empty.
pub struct CatalogLocalModelDeclarations {
    pub model: Model,
    pub profile: ModelProfile,
    pub configuration: ModelEngineConfiguration,
    pub binding: ModelArtifactBinding,
    pub engine_release: EngineRelease,
    pub hardware_support: Vec<SupportedHardwareClass>,
    pub model_artifact: ModelArtifact,
}

/// The engine release a local selection runs: the one its profile's configurations resolve to,
/// or another live release of their line the model fits, picked by the operator in its place. The
/// default runs the resolved release; [`Catalog::pick_engine_release`] makes the others, so a pick
/// always names a release the profile can run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EngineReleasePick {
    /// Release the operator picked; absent when the selection runs the resolved one.
    named_release: Option<String>,
}

/// A release named for a local selection that its profile's configurations can't run, with the
/// reason and the releases they can run.
#[derive(Debug, thiserror::Error)]
#[error(
    "engine release {engine_release_id:?} is not one profile {profile_id:?} of model {model_id:?} can run: {reason}; it runs {}",
    quoted_list(runnable_engine_release_ids)
)]
pub struct EngineReleaseNotRunnable {
    pub model_id: String,
    pub profile_id: String,
    pub engine_release_id: String,
    pub reason: Box<EngineReleaseRefusal>,

    /// Releases the profile can run, the one it resolves to first.
    pub runnable_engine_release_ids: Vec<String>,
}

/// Why a profile's configurations can't run a named engine release.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EngineReleaseRefusal {
    /// The model is deprecated, and its configurations stay on the release they pin.
    #[error("the model is deprecated and stays on its pinned release {pinned_engine_release_id:?}")]
    Deprecated { pinned_engine_release_id: String },

    /// The release is on their line, but the model fails the checks it would pass to run it.
    #[error("the model doesn't fit it ({})", problems.join("; "))]
    DoesNotFit { problems: Vec<String> },

    /// A line keeps the release's name, but the catalog no longer holds the release.
    #[error("it is retired from engine line {engine_line_id:?}")]
    Retired { engine_line_id: String },

    /// The release belongs to a line other than the one they run.
    #[error("it belongs to engine line {engine_line_id:?}, not {expected_engine_line_id:?}")]
    OtherLine {
        engine_line_id: String,
        expected_engine_line_id: String,
    },

    /// No line names the release.
    #[error("it is not in the catalog")]
    NotInCatalog,
}

/// One hardware support entry of a configuration, with the shared hardware class it references.
#[derive(Clone, Debug, PartialEq)]
pub struct SupportedHardwareClass {
    pub hardware_class: HardwareClass,

    /// Advisory memory minimums of the entry, absent when it declares none.
    pub hardware_requirements: Option<HardwareRequirements>,
}

/// Equation fitted by a catalog sizing fit.
#[derive(Clone, Copy, Debug)]
pub enum SizingFitEquation<'a> {
    /// The binding's declared estimate for this resource.
    Estimate(&'a str),

    /// An ad hoc equation over the binding's sizing symbols.
    Inline(&'a str),

    /// The binding's declared estimate for this resource with every constant at its declared
    /// value, so nothing is fitted.
    Stored(&'a str),
}

/// A sizing fit model and the catalog selection whose telemetry it applies to.
#[derive(Clone, Debug)]
pub struct SizingFitTarget {
    pub model: SizingFitModel,
    pub binding: ModelArtifactBinding,
    pub configuration: ModelEngineConfiguration,

    /// Engine release the configuration runs, whose records the fit admits with those of the
    /// releases its line says hold memory the same way.
    pub engine_release_id: String,

    /// Raw engine kind of the configuration's engine release.
    pub engine_kind: i32,
}

/// The immutable identity of one catalog model release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogModelId(pub String);

/// A deterministic protobuf-only view of typed catalog declarations.
///
/// Private catalog extensions such as compiled sizing are intentionally absent.
#[derive(Clone, Debug, PartialEq)]
pub struct ProtobufCatalogRecords {
    pub models: Vec<Model>,
    pub engine_releases: Vec<EngineRelease>,
    pub hardware_classes: Vec<HardwareClass>,
    pub applications: Vec<Application>,
    pub upstream_model_templates: Vec<UpstreamModelTemplate>,
}

/// Builds a concrete catalog through the same validation path used by sources.
#[derive(Default)]
pub struct CatalogBuilder {
    oci_artifact_policy: OciArtifactPolicy,
    engine_validator: Option<&'static dyn EngineDeclarationValidator>,
    models: Vec<(String, Model)>,
    engines: Vec<(String, EngineRelease)>,
    engine_lines: Vec<(String, EngineLine)>,
    hardware_classes: Vec<(String, HardwareClass)>,
    recommendations: Vec<(String, HardwareClassRecommendations)>,
    applications: Vec<(String, Application)>,
    upstream_model_templates: Vec<(String, UpstreamModelTemplate)>,
}

struct RejectEngineDeclarations;

impl EngineDeclarationValidator for RejectEngineDeclarations {
    fn validate_engine_release(&self, engine: &EngineRelease) -> Vec<anyhow::Error> {
        vec![anyhow::anyhow!(
            "engine release {:?} requires an engine declaration validator",
            engine.engine_release_id
        )]
    }

    fn validate_model_configuration(
        &self,
        _model: &Model,
        configuration: &ModelEngineConfiguration,
        _hardware_classes: &[&HardwareClass],
        _engine: &EngineRelease,
    ) -> Vec<anyhow::Error> {
        vec![anyhow::anyhow!(
            "configuration {:?} requires an engine declaration validator",
            configuration.configuration_id
        )]
    }
}

static REJECT_ENGINE_DECLARATIONS: RejectEngineDeclarations = RejectEngineDeclarations;

impl CatalogBuilder {
    /// Starts an empty catalog declaration builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Selects the OCI artifact policy used when the catalog is built.
    pub fn oci_artifact_policy(mut self, policy: OciArtifactPolicy) -> Self {
        self.oci_artifact_policy = policy;
        self
    }

    /// Supplies validation for engine-owned declaration payloads.
    pub fn engine_validator(mut self, validator: &'static dyn EngineDeclarationValidator) -> Self {
        self.engine_validator = Some(validator);
        self
    }

    /// Adds one model declaration identified by a deterministic source location.
    pub fn model(mut self, location: impl Into<String>, model: Model) -> Self {
        self.models.push((location.into(), model));
        self
    }

    /// Adds one engine release declaration identified by a deterministic source location.
    pub fn engine_release(mut self, location: impl Into<String>, release: EngineRelease) -> Self {
        self.engines.push((location.into(), release));
        self
    }

    /// Adds one engine line declaration identified by a deterministic source location.
    pub fn engine_line(mut self, location: impl Into<String>, line: EngineLine) -> Self {
        self.engine_lines.push((location.into(), line));
        self
    }

    /// Adds one hardware class declaration identified by a deterministic source location.
    pub fn hardware_class(
        mut self,
        location: impl Into<String>,
        hardware_class: HardwareClass,
    ) -> Self {
        self.hardware_classes
            .push((location.into(), hardware_class));
        self
    }

    /// Adds one hardware class's model recommendations identified by a deterministic source
    /// location.
    pub fn recommendations(
        mut self,
        location: impl Into<String>,
        recommendations: HardwareClassRecommendations,
    ) -> Self {
        self.recommendations
            .push((location.into(), recommendations));
        self
    }

    /// Adds one application declaration identified by a deterministic source location.
    pub fn application(mut self, location: impl Into<String>, application: Application) -> Self {
        self.applications.push((location.into(), application));
        self
    }

    /// Adds one upstream model template declaration identified by a deterministic source location.
    pub fn upstream_model_template(
        mut self,
        location: impl Into<String>,
        template: UpstreamModelTemplate,
    ) -> Self {
        self.upstream_model_templates
            .push((location.into(), template));
        self
    }

    /// Validates all declarations and returns an immutable catalog only when complete.
    pub fn build(self) -> Result<Catalog, CatalogError> {
        let mut diagnostics = Vec::new();
        let engine_validator = self.engine_validator.unwrap_or(&REJECT_ENGINE_DECLARATIONS);
        let master_hardware_class_ids = self
            .hardware_classes
            .iter()
            .map(|(_, class)| class.hardware_class_id.clone())
            .collect();
        let validated = validation::validate_catalog(
            CatalogSourceRecords {
                master_hardware_class_ids,
                models: self.models,
                sizing_sources: Vec::new(),
                engines: self.engines,
                engine_lines: self.engine_lines,
                hardware_classes: self.hardware_classes,
                recommendations: self.recommendations,
                applications: self.applications,
                upstream_model_templates: self.upstream_model_templates,
            },
            self.oci_artifact_policy,
            engine_validator,
            &mut diagnostics,
        );
        if diagnostics.is_empty() {
            let model_sources = validated
                .models
                .keys()
                .map(|model_id| (model_id.clone(), ModelCatalogSource::Master))
                .collect();
            Ok(Catalog {
                models: validated.models,
                engines: validated.engines,
                engine_lines: validated.engine_lines,
                hardware_classes: validated.hardware_classes,
                hardware_class_parents: validated.hardware_class_parents,
                recommendations: validated.recommendations,
                applications: validated.applications,
                upstream_model_templates: validated.upstream_model_templates,
                sizing: validated.sizing,
                engine_defaults: validated.engine_defaults,
                pinned_release_problems: validated.pinned_release_problems,
                engine_release_overrides: BTreeMap::new(),
                model_sources,
                revision: None,
            })
        } else {
            diagnostics.sort_by_key(|diagnostic| diagnostic.to_string());
            Err(CatalogError::diagnostics(diagnostics))
        }
    }
}

/// Catalog admission policy for structured OCI artifact references.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OciArtifactPolicy {
    /// Accept local mutable tags as well as immutable digest references.
    Development,

    /// Require every OCI artifact declaration to include an immutable digest.
    #[default]
    DigestRequired,
}

/// Failures produced while loading, validating, or resolving immutable catalog data.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("Catalog diagnostics: {0}")]
    Diagnostics(#[source] anyhow::Error),

    #[error("Invalid catalog: {0}")]
    Invalid(#[source] anyhow::Error),
}

impl CatalogError {
    fn diagnostics(diagnostics: Vec<CatalogDiagnostic>) -> Self {
        Self::Diagnostics(anyhow::Error::new(CatalogDiagnostics::new(diagnostics)))
    }
}

/// Ordered validation diagnostics retained by one catalog failure.
///
/// Its error implementation intentionally selects the first diagnostic as the
/// source while its display preserves every diagnostic in deterministic multiline order.
#[derive(Debug)]
pub struct CatalogDiagnostics {
    diagnostics: Vec<CatalogDiagnostic>,
}

impl CatalogDiagnostics {
    /// Iterates over every diagnostic and its retained error.
    pub fn iter(&self) -> impl Iterator<Item = &CatalogDiagnostic> {
        self.diagnostics.iter()
    }

    fn new(diagnostics: Vec<CatalogDiagnostic>) -> Self {
        Self { diagnostics }
    }
}

impl fmt::Display for CatalogDiagnostics {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, diagnostic) in self.diagnostics.iter().enumerate() {
            if index > 0 {
                formatter.write_str("\n")?;
            }
            write!(formatter, "{diagnostic}")?;
        }
        Ok(())
    }
}

impl StdError for CatalogDiagnostics {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.diagnostics
            .first()
            .map(|diagnostic| diagnostic.error.as_ref())
    }
}

impl<'a> IntoIterator for &'a CatalogDiagnostics {
    type Item = &'a CatalogDiagnostic;
    type IntoIter = std::slice::Iter<'a, CatalogDiagnostic>;

    fn into_iter(self) -> Self::IntoIter {
        self.diagnostics.iter()
    }
}

/// Quotes each identifier and joins them for a message; "none" when there are none.
fn quoted_list(ids: &[String]) -> String {
    if ids.is_empty() {
        return "none".to_owned();
    }
    ids.iter()
        .map(|id| format!("{id:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether sizing varies the request cap instead of a configurable total.
/// These packs need measurements from the exact release whose sharing policy they use.
fn sizes_request_cap(configuration: &ModelEngineConfiguration) -> bool {
    use dotcore_proto::dotcore::engine::v1::engine_model_configuration::Configuration;

    matches!(
        configuration.engine_configuration.as_ref().and_then(|engine| engine.configuration.as_ref()),
        Some(Configuration::Basalt(pack)) if pack.fixed_settings.as_ref().is_some_and(|fixed| fixed.mistral5_pack)
    )
}

#[cfg(test)]
mod tests {
    use crate::ModelCatalogSource;
    use std::{error::Error, fs};

    use anyhow::anyhow;
    use dotcore_domain::test_support::oci::ServiceArtifactOci as _;
    use dotcore_proto::dotcore::{
        catalog::v1::{
            ApplicationDependencyCondition, ApplicationServiceDependency, EngineRelease,
            ParameterValue, ParameterValues, UpstreamWireProtocol, UseCase, parameter_value::Value,
        },
        engine::v1::EngineKind,
        model::v1::ResolvedLocalModelDeploymentSnapshot,
    };
    use dotcore_proto::yaml::RestrictedYamlError;

    use super::{
        Catalog, CatalogBuilder, CatalogDiagnostics, CatalogError, CatalogModelId,
        EngineDeclarationValidator, OciArtifactPolicy, SizingLevel, SizingStatus,
        test_support::{
            FITTED_BINDING_SIZING, SIZING_ENGINE_CACHE_DEFAULT, UNPARAMETERIZED_BINDING_SIZING,
            add_unified_sizing_variant, create_empty_catalog_source,
            sizing_not_linear_in_total_context, temporary_catalog_root, write_sizing_engine,
            write_sizing_model, write_sizing_model_with,
        },
        validation::CatalogDiagnostic,
    };

    struct SyntheticEngineValidator;

    impl EngineDeclarationValidator for SyntheticEngineValidator {
        fn validate_engine_release(
            &self,
            engine: &dotcore_proto::dotcore::catalog::v1::EngineRelease,
        ) -> Vec<anyhow::Error> {
            vec![anyhow::anyhow!(
                "synthetic validator rejected {:?}",
                engine.engine_release_id
            )]
        }

        fn validate_model_configuration(
            &self,
            _model: &dotcore_proto::dotcore::catalog::v1::Model,
            _configuration: &dotcore_proto::dotcore::catalog::v1::ModelEngineConfiguration,
            _hardware_classes: &[&dotcore_proto::dotcore::catalog::v1::HardwareClass],
            _engine: &dotcore_proto::dotcore::catalog::v1::EngineRelease,
        ) -> Vec<anyhow::Error> {
            Vec::new()
        }
    }

    static SYNTHETIC_ENGINE_VALIDATOR: SyntheticEngineValidator = SyntheticEngineValidator;

    /// Accepts every engine-owned payload, so tests exercise only the catalog's own rules.
    struct AcceptEngineDeclarations;

    impl EngineDeclarationValidator for AcceptEngineDeclarations {
        fn validate_engine_release(
            &self,
            _engine: &dotcore_proto::dotcore::catalog::v1::EngineRelease,
        ) -> Vec<anyhow::Error> {
            Vec::new()
        }

        fn validate_model_configuration(
            &self,
            _model: &dotcore_proto::dotcore::catalog::v1::Model,
            _configuration: &dotcore_proto::dotcore::catalog::v1::ModelEngineConfiguration,
            _hardware_classes: &[&dotcore_proto::dotcore::catalog::v1::HardwareClass],
            _engine: &dotcore_proto::dotcore::catalog::v1::EngineRelease,
        ) -> Vec<anyhow::Error> {
            Vec::new()
        }
    }

    static ACCEPT_ENGINE_DECLARATIONS: AcceptEngineDeclarations = AcceptEngineDeclarations;

    /// Rejects every engine release as an unknown engine kind, like an engine validator that
    /// knows no engine.
    struct UnsupportedEngineKindValidator;

    impl EngineDeclarationValidator for UnsupportedEngineKindValidator {
        fn validate_engine_release(
            &self,
            _engine: &dotcore_proto::dotcore::catalog::v1::EngineRelease,
        ) -> Vec<anyhow::Error> {
            vec![anyhow!("engine release has an unsupported engine kind")]
        }

        fn validate_model_configuration(
            &self,
            _model: &dotcore_proto::dotcore::catalog::v1::Model,
            _configuration: &dotcore_proto::dotcore::catalog::v1::ModelEngineConfiguration,
            _hardware_classes: &[&dotcore_proto::dotcore::catalog::v1::HardwareClass],
            _engine: &dotcore_proto::dotcore::catalog::v1::EngineRelease,
        ) -> Vec<anyhow::Error> {
            Vec::new()
        }
    }

    static UNSUPPORTED_ENGINE_KIND_VALIDATOR: UnsupportedEngineKindValidator =
        UnsupportedEngineKindValidator;

    #[test]
    fn catalog_builder_uses_the_supplied_engine_validator() {
        let engine = fixture_release("linux");

        let error = CatalogBuilder::new()
            .engine_validator(&SYNTHETIC_ENGINE_VALIDATOR)
            .engine_release("synthetic", engine.clone())
            .build()
            .expect_err("synthetic validator must reject")
            .to_string();

        assert!(
            error.contains(&format!(
                "synthetic validator rejected {:?}",
                engine.engine_release_id
            )),
            "unexpected validation error: {error}"
        );
    }

    #[test]
    fn a_configuration_runs_its_override_else_its_pin_else_its_line_default() {
        let catalog = override_fixture_catalog();
        let run = |catalog: &Catalog, model_id: &str| {
            let declarations = catalog
                .local_model_declarations(
                    &CatalogModelId(model_id.to_owned()),
                    "balanced",
                    "default",
                    &crate::EngineReleasePick::default(),
                )
                .expect("local declarations")
                .remove(0);
            (
                declarations.engine_release.engine_release_id,
                declarations
                    .engine_release
                    .artifacts
                    .iter()
                    .map(|artifact| artifact.artifact_id.clone())
                    .collect::<Vec<_>>(),
            )
        };
        let overridden = |model_id: &str, release_id: &str| {
            catalog
                .with_engine_release(
                    &CatalogModelId(model_id.to_owned()),
                    release_id,
                    &ACCEPT_ENGINE_DECLARATIONS,
                )
                .expect("an override within the line")
        };
        let resolved = |release_id: &str| {
            (
                release_id.to_owned(),
                vec![format!("{release_id}-artifact")],
            )
        };

        assert_eq!(run(&catalog, "fixture-model"), resolved("linux"));
        assert_eq!(run(&catalog, "pinned-model"), resolved("second"));
        for (model_id, release_id) in [
            ("fixture-model", "candidate"),
            ("fixture-model", "second"),
            ("pinned-model", "linux"),
            ("pinned-model", "candidate"),
        ] {
            let overridden = overridden(model_id, release_id);
            assert_eq!(
                run(&overridden, model_id),
                resolved(release_id),
                "{model_id} on {release_id}"
            );
        }
        // The override is the model's alone.
        assert_eq!(
            run(&overridden("fixture-model", "candidate"), "pinned-model"),
            resolved("second")
        );
        assert_eq!(
            catalog
                .list_engine_lines()
                .iter()
                .map(|line| (line.engine_line_id.as_str(), line.default.as_str()))
                .collect::<Vec<_>>(),
            [("fixture-line", "linux"), ("other-line", "other")]
        );
    }

    #[test]
    fn an_override_outside_the_models_lines_is_rejected_with_the_reason() {
        let catalog = override_fixture_catalog();
        let rejection = |release_id: &str| {
            catalog
                .with_engine_release(
                    &CatalogModelId("fixture-model".to_owned()),
                    release_id,
                    &ACCEPT_ENGINE_DECLARATIONS,
                )
                .expect_err("an override outside the line")
                .to_string()
        };

        assert_eq!(
            rejection("retired"),
            "Invalid catalog: engine release \"retired\" is retired from engine line \"fixture-line\"; run its default, candidate or a pinned release"
        );
        assert_eq!(
            rejection("other"),
            "Invalid catalog: engine release \"other\" belongs to engine line \"other-line\", which no configuration of model \"fixture-model\" runs"
        );
        assert_eq!(
            rejection("unknown"),
            "Invalid catalog: engine release \"unknown\" is not in the catalog"
        );
    }

    #[test]
    fn an_override_is_checked_against_the_model_before_it_runs() {
        /// Rejects every configuration on release `second` only.
        struct RejectSecond;

        impl EngineDeclarationValidator for RejectSecond {
            fn validate_engine_release(&self, _engine: &EngineRelease) -> Vec<anyhow::Error> {
                Vec::new()
            }

            fn validate_model_configuration(
                &self,
                _model: &dotcore_proto::dotcore::catalog::v1::Model,
                configuration: &dotcore_proto::dotcore::catalog::v1::ModelEngineConfiguration,
                _hardware_classes: &[&dotcore_proto::dotcore::catalog::v1::HardwareClass],
                engine: &EngineRelease,
            ) -> Vec<anyhow::Error> {
                (engine.engine_release_id == "second")
                    .then(|| {
                        anyhow!(
                            "configuration {:?} can't run on {:?}",
                            configuration.configuration_id,
                            engine.engine_release_id
                        )
                    })
                    .into_iter()
                    .collect()
            }
        }

        let catalog = override_fixture_catalog();
        let override_on = |release_id: &str| {
            catalog.with_engine_release(
                &CatalogModelId("fixture-model".to_owned()),
                release_id,
                &RejectSecond,
            )
        };

        assert_eq!(
            override_on("second")
                .expect_err("a release the model fails on")
                .to_string(),
            "Catalog diagnostics: model \"fixture-model\": configuration \"local\" can't run on \"second\""
        );
        assert!(override_on("candidate").is_ok());
    }

    #[test]
    fn release_choices_list_the_newest_first_wherever_the_resolved_release_sits() {
        let catalog = override_fixture_catalog();
        let choices = |model_id: &str| {
            catalog
                .engine_release_choices(model_id, "local", "nvidia", "default")
                .into_iter()
                .map(|choice| (choice.engine_release_id, choice.released_on))
                .collect::<Vec<_>>()
        };
        let choice = |id: &str, released_on: &str| (id.to_owned(), released_on.to_owned());

        // The candidate is newest; the default and the pin share a date, so their IDs order them.
        let newest_first = [
            choice("candidate", "2026-11-20"),
            choice("linux", "2026-11-01"),
            choice("second", "2026-11-01"),
        ];
        assert_eq!(choices("fixture-model"), newest_first);
        assert_eq!(
            catalog.configuration_engine_release_id("fixture-model", "local"),
            Some("linux")
        );
        assert_eq!(choices("pinned-model"), newest_first);
        assert_eq!(
            catalog.configuration_engine_release_id("pinned-model", "local"),
            Some("second")
        );
        assert_eq!(
            catalog.configuration_engine_release_id("fixture-model", "unknown"),
            None
        );
    }

    #[test]
    fn a_profile_runs_any_live_release_of_its_line_it_fits_and_refuses_the_others() {
        /// Rejects model `fixture-model` on release `second`, which model `pinned-model` pins.
        struct RejectFixtureModelOnSecond;

        impl EngineDeclarationValidator for RejectFixtureModelOnSecond {
            fn validate_engine_release(&self, _engine: &EngineRelease) -> Vec<anyhow::Error> {
                Vec::new()
            }

            fn validate_model_configuration(
                &self,
                model: &dotcore_proto::dotcore::catalog::v1::Model,
                configuration: &dotcore_proto::dotcore::catalog::v1::ModelEngineConfiguration,
                _hardware_classes: &[&dotcore_proto::dotcore::catalog::v1::HardwareClass],
                engine: &EngineRelease,
            ) -> Vec<anyhow::Error> {
                (model.model_id == "fixture-model" && engine.engine_release_id == "second")
                    .then(|| {
                        anyhow!(
                            "configuration {:?} can't run on {:?}",
                            configuration.configuration_id,
                            engine.engine_release_id
                        )
                    })
                    .into_iter()
                    .collect()
            }
        }

        static REJECT_FIXTURE_MODEL_ON_SECOND: RejectFixtureModelOnSecond =
            RejectFixtureModelOnSecond;

        let pick = |catalog: &Catalog, model_id: &str, release_id: &str| {
            catalog
                .pick_engine_release(&CatalogModelId(model_id.to_owned()), "balanced", release_id)
                .map(|picked| picked != crate::EngineReleasePick::default())
                .map_err(|error| error.to_string())
        };
        let choices = |catalog: &Catalog, model_id: &str| {
            catalog
                .engine_release_choices(model_id, "local", "nvidia", "default")
                .into_iter()
                .map(|choice| choice.engine_release_id)
                .collect::<Vec<_>>()
        };
        let refusal = |release_id: &str, reason: &str, runs: &str| {
            Err(format!(
                "engine release {release_id:?} is not one profile \"balanced\" of model \"fixture-model\" can run: {reason}; it runs {runs}"
            ))
        };

        // The unpinned model can run another model's pin, which reads pinned.
        let catalog = override_fixture_catalog();
        assert_eq!(
            choices(&catalog, "fixture-model"),
            ["candidate", "linux", "second"]
        );
        assert_eq!(pick(&catalog, "fixture-model", "linux"), Ok(false));
        assert_eq!(pick(&catalog, "fixture-model", "candidate"), Ok(true));
        assert_eq!(pick(&catalog, "fixture-model", "second"), Ok(true));
        let picked = catalog
            .pick_engine_release(
                &CatalogModelId("fixture-model".to_owned()),
                "balanced",
                "second",
            )
            .expect("another model's pin");
        let declarations = catalog
            .local_model_declarations(
                &CatalogModelId("fixture-model".to_owned()),
                "balanced",
                "default",
                &picked,
            )
            .expect("declarations on another model's pin")
            .remove(0);
        assert_eq!(
            (
                declarations.engine_release.engine_release_id.as_str(),
                declarations.configuration.pinned_engine_release_id
            ),
            ("second", None)
        );

        // A retired release, another line's and one the catalog doesn't hold are refused with
        // the reason.
        let runs = "\"linux\", \"candidate\", \"second\"";
        assert_eq!(
            pick(&catalog, "fixture-model", "retired"),
            refusal(
                "retired",
                "it is retired from engine line \"fixture-line\"",
                runs
            )
        );
        assert_eq!(
            pick(&catalog, "fixture-model", "other"),
            refusal(
                "other",
                "it belongs to engine line \"other-line\", not \"fixture-line\"",
                runs
            )
        );
        assert_eq!(
            pick(&catalog, "fixture-model", "unknown"),
            refusal("unknown", "it is not in the catalog", runs)
        );

        // A pin the model doesn't fit is neither offered nor picked; the model pinning it still
        // runs it.
        let catalog = override_fixture_catalog_with(&REJECT_FIXTURE_MODEL_ON_SECOND);
        assert_eq!(choices(&catalog, "fixture-model"), ["candidate", "linux"]);
        assert_eq!(
            pick(&catalog, "fixture-model", "second"),
            refusal(
                "second",
                "the model doesn't fit it (configuration \"local\" can't run on \"second\")",
                "\"linux\", \"candidate\""
            )
        );
        assert_eq!(pick(&catalog, "pinned-model", "second"), Ok(false));
    }

    #[test]
    fn a_deprecated_pinned_configuration_runs_its_pin_alone() {
        let choices = |catalog: &Catalog, model_id: &str| {
            catalog
                .engine_release_choices(model_id, "local", "nvidia", "default")
                .into_iter()
                .map(|choice| choice.engine_release_id)
                .collect::<Vec<_>>()
        };
        let pick = |catalog: &Catalog, model_id: &str, release_id: &str| {
            catalog
                .pick_engine_release(&CatalogModelId(model_id.to_owned()), "balanced", release_id)
                .map(|picked| picked != crate::EngineReleasePick::default())
                .map_err(|error| error.to_string())
        };
        let overridden = |catalog: &Catalog, release_id: &str| {
            catalog
                .with_engine_release(
                    &CatalogModelId("pinned-model".to_owned()),
                    release_id,
                    &ACCEPT_ENGINE_DECLARATIONS,
                )
                .map_err(|error| error.to_string())
        };
        let every_release = ["candidate", "linux", "second", "third"];

        // Not deprecated, the pinned model can run every live release of its line.
        let current = deprecation_fixture_catalog(false);
        assert_eq!(choices(&current, "pinned-model"), every_release);
        assert_eq!(pick(&current, "pinned-model", "linux"), Ok(true));

        // Deprecated, it runs its pin alone: no default, candidate or other pin, and no override
        // unless it names the pin.
        let deprecated = deprecation_fixture_catalog(true);
        assert_eq!(choices(&deprecated, "pinned-model"), ["second"]);
        assert_eq!(
            deprecated.configuration_engine_release_id("pinned-model", "local"),
            Some("second")
        );
        assert_eq!(pick(&deprecated, "pinned-model", "second"), Ok(false));
        for release_id in ["linux", "candidate", "third"] {
            assert_eq!(
                pick(&deprecated, "pinned-model", release_id),
                Err(format!(
                    "engine release {release_id:?} is not one profile \"balanced\" of model \"pinned-model\" can run: the model is deprecated and stays on its pinned release \"second\"; it runs \"second\""
                )),
                "{release_id}"
            );
            assert_eq!(
                overridden(&deprecated, release_id).map(|_| ()),
                Err(
                    "Invalid catalog: model \"pinned-model\" is deprecated and stays on its pinned engine release \"second\""
                        .to_owned()
                ),
                "{release_id}"
            );
        }
        // A release the line doesn't hold keeps its more exact reason.
        assert_eq!(
            pick(&deprecated, "pinned-model", "retired"),
            Err(
                "engine release \"retired\" is not one profile \"balanced\" of model \"pinned-model\" can run: it is retired from engine line \"fixture-line\"; it runs \"second\""
                    .to_owned()
            )
        );
        assert_eq!(
            pick(&deprecated, "pinned-model", "unknown"),
            Err(
                "engine release \"unknown\" is not one profile \"balanced\" of model \"pinned-model\" can run: it is not in the catalog; it runs \"second\""
                    .to_owned()
            )
        );
        let on_pin = overridden(&deprecated, "second").expect("an override naming the pin");
        assert_eq!(choices(&on_pin, "pinned-model"), ["second"]);

        // An unpinned deprecated model runs what it runs when current.
        assert_eq!(choices(&current, "fixture-model"), every_release);
        assert_eq!(choices(&deprecated, "fixture-model"), every_release);
        assert_eq!(pick(&deprecated, "fixture-model", "candidate"), Ok(true));
    }

    #[test]
    fn catalog_builder_fails_closed_and_accepts_tags_only_under_explicit_development_policy() {
        let mut application = super::test_support::application();
        let reference = application
            .graph
            .as_mut()
            .expect("application graph")
            .services[0]
            .artifact
            .as_mut()
            .expect("OCI artifact")
            .oci_mut()
            .expect("OCI reference");
        reference.tag = Some("dev".to_owned());
        reference.digest = None;

        let strict_error = CatalogBuilder::new()
            .application("application", application.clone())
            .build()
            .expect_err("default catalog policy must require a digest")
            .to_string();
        assert!(strict_error.contains("OCI artifact policy requires a digest"));

        CatalogBuilder::new()
            .oci_artifact_policy(OciArtifactPolicy::Development)
            .application("application", application)
            .build()
            .expect("explicit development catalog policy must accept a local tag");
    }

    #[test]
    fn development_source_compiles_class_keyed_sizing_and_clone_preserves_it() {
        let root = temporary_catalog_root();
        let master = root.join("master");
        let development = root.join("development");
        create_empty_catalog_source(&master);
        create_empty_catalog_source(&development);
        write_sizing_engine(&master);
        write_sizing_model_with(
            &development,
            r#"    sizing:
      bindingParameters: ["baseBytes"]
      parameters:
        bytesPerToken: 3
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + ${bytesPerToken} * ${total-context}"
        hostMemory:
          unit: bytes
          equation: "${baseBytes}"
"#,
            r#"        evidence: { level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }
        bindingSizing:
          - bindingId: "sized"
            parameters:
              baseBytes: 100
          - bindingId: "second"
            parameters:
              baseBytes: 200
"#,
            &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
        );

        let catalog =
            Catalog::load_development_sources(&master, &development, &ACCEPT_ENGINE_DECLARATIONS)
                .expect("development dynamic sizing catalog");
        let site_catalog = Catalog::load_sources_with_policy(
            &master,
            &development,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("Master and site dynamic sizing catalog");
        assert_eq!(catalog.sizing.len(), 2);
        assert_eq!(site_catalog.sizing.len(), 2);

        let model_id = super::CatalogModelId("fixture-model".to_owned());
        let (_, mut defaults) = catalog
            .local_defaults_for(&model_id, "balanced", &crate::EngineReleasePick::default())
            .expect("profile defaults");
        // Resolution derives the total context, which sizing reads.
        defaults
            .values
            .extend(unsigned_values(&[("total-context", 32_768)]).values);
        let local = resolved_fixture_snapshot("sized-weights", "nvidia", defaults.clone());

        let expected = vec![
            super::ScalarResourceEstimate {
                resource: "acceleratorMemory".to_owned(),
                value: 98_404,
                unit: "bytes".to_owned(),
            },
            super::ScalarResourceEstimate {
                resource: "hostMemory".to_owned(),
                value: 100,
                unit: "bytes".to_owned(),
            },
        ];
        assert_eq!(
            catalog
                .evaluate_local_sizing(&local, "sized")
                .expect("sizing evaluates"),
            expected
        );
        assert_eq!(
            catalog
                .clone()
                .evaluate_local_sizing(&local, "sized")
                .expect("cloned sizing evaluates"),
            expected
        );

        let second_local = resolved_fixture_snapshot("second-weights", "nvidia", defaults.clone());
        assert_eq!(
            catalog
                .evaluate_local_sizing(&second_local, "second")
                .expect("second binding evaluates"),
            vec![
                super::ScalarResourceEstimate {
                    resource: "acceleratorMemory".to_owned(),
                    value: 98_504,
                    unit: "bytes".to_owned(),
                },
                super::ScalarResourceEstimate {
                    resource: "hostMemory".to_owned(),
                    value: 200,
                    unit: "bytes".to_owned(),
                },
            ]
        );
        let unsupported_class = resolved_fixture_snapshot("sized-weights", "apple", defaults);
        assert_eq!(
            catalog
                .evaluate_local_sizing(&unsupported_class, "sized")
                .expect("an unsupported class has no sizing"),
            Vec::new()
        );
        assert_eq!(
            catalog
                .evaluate_local_sizing(&second_local, "sized")
                .expect_err("resolved binding mismatch must reject")
                .to_string(),
            "Catalog sizing evaluation: resolved local selection does not match sizing binding"
        );

        let expanded = ParameterValues {
            values: vec![ParameterValue {
                parameter_id: "total-context".to_owned(),
                value: Some(Value::UnsignedInteger(50_177)),
            }],
        };
        let expanded_local = resolved_fixture_snapshot("sized-weights", "nvidia", expanded);
        assert_eq!(
            catalog
                .evaluate_local_sizing(&expanded_local, "sized")
                .expect("sizing evaluates"),
            vec![
                super::ScalarResourceEstimate {
                    resource: "acceleratorMemory".to_owned(),
                    value: 150_631,
                    unit: "bytes".to_owned(),
                },
                super::ScalarResourceEstimate {
                    resource: "hostMemory".to_owned(),
                    value: 100,
                    unit: "bytes".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn class_and_binding_constants_merge_into_sizing_per_hardware_class() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        write_sizing_model_with(
            &root,
            r#"    sizing:
      classParameters: ["offsetBytes"]
      bindingParameters: ["baseBytes"]
      parameters:
        bytesPerToken: 2
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + ${offsetBytes} + ${bytesPerToken} * ${total-context}"
"#,
            r#"        evidence: { level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }
        parameters:
          offsetBytes: 7
        bindingSizing:
          - bindingId: "sized"
            parameters:
              baseBytes: 100
          - bindingId: "second"
            parameters:
              baseBytes: 200
      - hardwareClassId: "apple"
        evidence: { level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }
        parameters:
          offsetBytes: 1000
        bindingSizing:
          - bindingId: "sized"
            parameters:
              baseBytes: 300
          - bindingId: "second"
            parameters:
              baseBytes: 400
"#,
            &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
        );
        let catalog = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("layered sizing catalog");
        let (_, mut defaults) = catalog
            .local_defaults_for(
                &super::CatalogModelId("fixture-model".to_owned()),
                "balanced",
                &crate::EngineReleasePick::default(),
            )
            .expect("profile defaults");
        // Resolution derives the total context, which sizing reads.
        defaults
            .values
            .extend(unsigned_values(&[("total-context", 32_768)]).values);

        let accelerator_memory = |class: &str, artifact: &str, binding: &str| {
            catalog
                .evaluate_local_sizing(
                    &resolved_fixture_snapshot(artifact, class, defaults.clone()),
                    binding,
                )
                .expect("layered sizing evaluates")
                .into_iter()
                .map(|estimate| estimate.value)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            accelerator_memory("nvidia", "sized-weights", "sized"),
            [65_643]
        );
        assert_eq!(
            accelerator_memory("nvidia", "second-weights", "second"),
            [65_743]
        );
        assert_eq!(
            accelerator_memory("apple", "sized-weights", "sized"),
            [66_836]
        );
        assert_eq!(
            accelerator_memory("apple", "second-weights", "second"),
            [66_936]
        );

        let default_fit = catalog
            .sizing_fit(
                "fixture-model",
                "local",
                "apple",
                "sized",
                super::SizingFitEquation::Estimate("acceleratorMemory"),
                &[],
                &[],
            )
            .expect("default fit over class and shared constants");
        assert_eq!(default_fit.model.unknowns(), ["baseBytes"]);
    }

    #[test]
    fn a_catalog_root_holds_its_directories_and_instructions_only() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        fs::write(root.join("AGENTS.md"), "# Catalog agentic instructions\n")
            .expect("instructions");
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("instructions file is allowed");

        fs::write(root.join("notes.md"), "notes\n").expect("stray file");
        let error = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("stray root file must reject")
        .to_string();

        assert_eq!(
            error,
            "Catalog diagnostics: notes.md: unexpected catalog root entry; expected \"models\", \"engines\", \"engine-lines\", \"hardware-classes\", \"recommendations\", or \"applications\" directory"
        );
    }

    #[test]
    fn misplaced_sizing_constants_fail_the_catalog_load() {
        for (case, support_sizing, expected) in [
            (
                "undeclared",
                r#"        evidence: { level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }
        bindingSizing:
          - bindingId: "sized"
            parameters:
              baseBytes: 100
              extraBytes: 1
          - bindingId: "second"
            parameters:
              baseBytes: 200
"#,
                "models/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" binding \"sized\" sets undeclared sizing constant \"extraBytes\"",
            ),
            (
                "missing-binding-constant",
                r#"        evidence: { level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }
        bindingSizing:
          - bindingId: "sized"
            parameters:
              baseBytes: 100
          - bindingId: "second"
"#,
                "models/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" binding \"second\" does not set binding sizing constant \"baseBytes\"",
            ),
            (
                "binding-without-sizing",
                r#"        evidence: { level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }
        bindingSizing:
          - bindingId: "sized"
            parameters:
              baseBytes: 100
"#,
                "models/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" has no sizing for binding \"second\"",
            ),
            (
                "support-entry-without-constants",
                "        evidence: { level: FITTED, engineReleaseId: \"fixture-engine\", date: 2026-11-01 }\n",
                "models/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" has no sizing for binding \"second\"\nmodels/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" has no sizing for binding \"sized\"",
            ),
        ] {
            let root = temporary_catalog_root().join(case);
            create_empty_catalog_source(&root);
            write_sizing_engine(&root);
            write_sizing_model_with(
                &root,
                r#"    sizing:
      bindingParameters: ["baseBytes"]
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + ${total-context}"
"#,
                support_sizing,
                &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
            );

            let error = Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
            .expect_err("misplaced sizing constants must reject")
            .to_string();

            assert_eq!(error, format!("Catalog diagnostics: {expected}"), "{case}");
        }
    }

    #[test]
    fn an_evidence_mark_requires_a_calendar_date() {
        let rejected = |date: &str| {
            Err(format!(
                "Catalog diagnostics: models/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" evidence mark has date {date:?}, which must be a calendar date as YYYY-MM-DD"
            ))
        };

        assert_eq!(
            load_mark_date(
                r#"{ level: ROUGH, engineReleaseId: "fixture-engine", date: 2026-11-30 }"#
            ),
            Ok(Some("2026-11-30".to_owned()))
        );
        assert_eq!(
            load_mark_date(r#"{ level: ROUGH, engineReleaseId: "fixture-engine" }"#),
            rejected("")
        );
        assert_eq!(
            load_mark_date(
                r#"{ level: ROUGH, engineReleaseId: "fixture-engine", date: 2026-11-31 }"#
            ),
            rejected("2026-11-31")
        );
    }

    #[test]
    fn an_evidence_mark_without_an_engine_release_is_rejected_naming_the_mark() {
        assert_eq!(
            load_mark_date("{ level: ROUGH, date: 2026-11-30 }"),
            Err("Catalog diagnostics: models/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" evidence mark names no engine release; name the release the configuration ran when the sizing was established".to_owned())
        );
    }

    #[test]
    fn an_evidence_mark_names_a_release_of_the_configurations_engine_line() {
        let not_a_line_name = |release: &str| {
            format!(
                "models/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" evidence mark names engine release \"{release}\", which is not a name of the configuration's engine line \"fixture-engine\""
            )
        };
        for (release, expected) in [
            ("fixture-engine", None),
            ("retired-engine", None),
            (
                "",
                Some(
                    "models/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" evidence mark names no engine release; name the release the configuration ran when the sizing was established"
                        .to_owned(),
                ),
            ),
            (
                " ",
                Some(
                    "models/fixture.yaml: model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" evidence mark names no engine release; name the release the configuration ran when the sizing was established"
                        .to_owned(),
                ),
            ),
            ("other-engine", Some(not_a_line_name("other-engine"))),
            ("unknown-engine", Some(not_a_line_name("unknown-engine"))),
        ] {
            let root = temporary_catalog_root().join(format!("mark-{release}"));
            create_empty_catalog_source(&root);
            write_sizing_engine(&root);
            fs::write(
                root.join("engine-lines/fixture-engine.yaml"),
                "engineLineId: \"fixture-engine\"\ndefault: \"fixture-engine\"\nretired: [\"retired-engine\"]\n",
            )
            .expect("engine line with a retired release");
            let engine = fs::read_to_string(root.join("engines/fixture.yaml")).expect("engine");
            fs::write(
                root.join("engines/other.yaml"),
                engine.replace("\"fixture-engine\"", "\"other-engine\""),
            )
            .expect("release of another line");
            super::test_support::write_engine_line(&root, "other-line", "other-engine");
            write_sizing_model_with(
                &root,
                RECOMMENDED_MODEL_SIZING,
                &format!(
                    "        evidence: {{ level: ROUGH, date: 2026-11-01, engineReleaseId: \"{release}\" }}\n{UNPARAMETERIZED_BINDING_SIZING}"
                ),
                &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
            );

            let loaded = Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            );

            match expected {
                None => {
                    let catalog = loaded.expect(release);
                    let status = |hardware_class_id: &str| {
                        catalog.sizing_status(
                            "fixture-model",
                            "local",
                            hardware_class_id,
                            "sized",
                            "fixture-engine",
                        )
                    };
                    // The record names its release; the binding is sized on the release it runs
                    // whichever one that is.
                    assert_eq!(
                        catalog
                            .sizing_record("fixture-model", "local", "nvidia", "sized")
                            .map(|record| record.engine_release_id),
                        Some(release),
                        "{release}"
                    );
                    assert_eq!(
                        status("nvidia"),
                        SizingStatus::Sized(SizingLevel::Rough),
                        "{release}"
                    );
                    assert_eq!(status("apple"), SizingStatus::NotSized, "{release}");
                }
                Some(expected) => assert_eq!(
                    loaded.expect_err(release).to_string(),
                    format!("Catalog diagnostics: {expected}"),
                ),
            }
            fs::remove_dir_all(root).expect("Catalog fixture cleanup");
        }
    }

    #[test]
    fn hardware_support_must_reference_known_disjoint_or_nested_classes() {
        let unknown = support_errors(
            r#"      - hardwareClassId: "nvidia"
      - hardwareClassId: "tpu"
"#,
            &[],
        );
        assert_eq!(
            unknown,
            "Catalog diagnostics: models/fixture.yaml: model \"fixture-model\" configuration \"local\" references unknown hardware class \"tpu\""
        );

        // Only a layer's class can overlap a master one.
        let root = temporary_catalog_root();
        let (master, layer) = (root.join("master"), root.join("layer"));
        create_empty_catalog_source(&master);
        write_sizing_engine(&master);
        write_support_model(
            &master,
            r#"      - hardwareClassId: "nvidia"
      - hardwareClassId: "linux-gpu"
"#,
        );
        create_empty_catalog_source(&layer);
        fs::create_dir_all(layer.join("hardware-classes")).expect("layer hardware classes");
        write_hardware_class(
            &layer,
            "linux-gpu",
            "selector:\n  platform: { operatingSystem: \"linux\", architecture: \"amd64\" }\n  accelerators: [\"nvidia\", \"apple\"]\n",
        );
        assert_eq!(
            Catalog::load_development_sources(&master, &layer, &ACCEPT_ENGINE_DECLARATIONS)
                .expect_err("overlapping supported classes must reject")
                .to_string(),
            "Catalog diagnostics: master catalog models/fixture.yaml: model \"fixture-model\" configuration \"local\" supports hardware classes \"nvidia\" and \"linux-gpu\", whose selectors overlap without one nesting in the other"
        );
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");

        let repeated = support_errors(
            r#"      - hardwareClassId: "nvidia"
      - hardwareClassId: "nvidia"
"#,
            &[],
        );
        assert_eq!(
            repeated,
            "Catalog diagnostics: models/fixture.yaml: model \"fixture-model\" configuration \"local\" supports hardware class \"nvidia\" more than once"
        );

        let duplicate_class = support_errors(
            "      - hardwareClassId: \"nvidia\"\n",
            &[("copy", "selector:\n  accelerators: [\"nvidia\"]\n")],
        );
        assert!(
            duplicate_class.contains(
                "hardware-classes/nvidia.yaml: duplicate hardware class id \"nvidia\"; first declared by hardware-classes/copy.yaml"
            ),
            "{duplicate_class}"
        );

        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        write_hardware_class(
            &root,
            "gpu",
            "selector:\n  accelerators: [\"nvidia\", \"apple\"]\n",
        );
        write_support_model(
            &root,
            r#"      - hardwareClassId: "gpu"
      - hardwareClassId: "nvidia"
"#,
        );
        let catalog = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("nested classes are accepted");
        assert_eq!(
            catalog
                .list_hardware_classes()
                .into_iter()
                .map(|class| class.hardware_class_id)
                .collect::<Vec<_>>(),
            ["apple", "gpu", "nvidia"]
        );
        let declarations = catalog
            .local_model_declarations(
                &super::CatalogModelId("fixture-model".to_owned()),
                "balanced",
                "sized",
                &crate::EngineReleasePick::default(),
            )
            .expect("local declarations")
            .remove(0);
        assert_eq!(
            declarations
                .hardware_support
                .iter()
                .map(|support| support.hardware_class.hardware_class_id.as_str())
                .collect::<Vec<_>>(),
            ["gpu", "nvidia"]
        );
    }

    #[test]
    fn dynamic_sizing_keeps_restricted_yaml_and_unknown_field_rejection() {
        for (case, sizing, expected) in [
            (
                "duplicate-parameter",
                r#"    sizing:
      parameters:
        baseBytes: 100
        baseBytes: 101
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes}"
"#,
                "YAML codec error",
            ),
            (
                "removed-valid-for",
                r#"    sizing:
      parameters:
        baseBytes: 100
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes}"
      validFor:
        total-context: [1024, 2048]
"#,
                "invalid catalog sizing block",
            ),
            (
                "unknown-sizing-field",
                r#"    sizing:
      parameters:
        baseBytes: 100
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes}"
      unexpected: true
"#,
                "invalid catalog sizing block",
            ),
            (
                "unknown-model-field",
                r#"    sizing:
      parameters:
        baseBytes: 100
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes}"
    unexpected: true
"#,
                "ProtoJSON codec error",
            ),
        ] {
            let root = temporary_catalog_root().join(case);
            create_empty_catalog_source(&root);
            write_sizing_engine(&root);
            write_sizing_model(&root, sizing);

            let error = Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
            .expect_err("invalid dynamic sizing must reject")
            .to_string();
            assert!(error.contains(expected), "{case}: {error}");
        }
    }

    #[test]
    fn a_profile_omits_only_parameters_its_engine_release_sizes_itself() {
        let load = |case: &str, engine_sized: bool, sizing: &str, profile_defaults: &str| {
            let root = temporary_catalog_root().join(case);
            create_empty_catalog_source(&root);
            write_sizing_engine(&root);
            if engine_sized {
                super::test_support::size_sizing_engine_cache_itself(&root);
            }
            let support_sizing = if sizing.is_empty() {
                ""
            } else {
                super::test_support::FITTED_BINDING_SIZING
            };
            write_sizing_model_with(&root, sizing, support_sizing, profile_defaults);
            Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
        };
        let omitted = "      values: []\n";
        let sized_without_derivation = r#"    sizing:
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${total-context}"
"#;
        let sized_with_derivation = r#"    sizing:
      derivedParameters:
        prompt-cache-memory-mib: "4096"
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${prompt-cache-memory-mib}"
"#;

        // A parameter with no default that the engine doesn't size has no value to launch with,
        // sized or not, hidden as the fixture's is.
        for (case, sizing) in [
            ("not-engine-sized", ""),
            ("not-engine-sized-derived", sized_with_derivation),
        ] {
            let error = load(case, false, sizing, omitted)
                .expect_err("an omission the engine doesn't size must reject")
                .to_string();
            assert!(
                error.contains(
                    "profile \"balanced\" omits engine parameter \"prompt-cache-memory-mib\", which has no default and which sizing doesn't supply alone"
                ),
                "{case}: {error}"
            );
        }

        // Without sizing, the engine sizes the omitted parameter itself.
        load("not-sized", true, "", omitted).expect("the engine sizes the omitted parameter");

        // A sized binding derives it for its estimate.
        let error = load(
            "sized-without-derivation",
            true,
            sized_without_derivation,
            omitted,
        )
        .expect_err("a sized binding without the derivation must reject the omission")
        .to_string();
        for binding_id in ["sized", "second"] {
            assert!(
                error.contains(&format!(
                    "profile \"balanced\" omits engine parameter \"prompt-cache-memory-mib\", which binding \"{binding_id}\" is sized on hardware class \"nvidia\" but does not derive"
                )),
                "{binding_id}: {error}"
            );
        }
        let catalog = load(
            "sized-with-derivation",
            true,
            sized_with_derivation,
            omitted,
        )
        .expect("every sized binding derives the omitted parameter");
        assert_eq!(
            catalog
                .derive_local_parameters(
                    "fixture-model",
                    "local",
                    "nvidia",
                    "second",
                    &ParameterValues::default(),
                    &[],
                )
                .expect("derivation evaluates"),
            vec![("prompt-cache-memory-mib".to_owned(), 4096)]
        );

        // A profile can't set what the engine sizes itself, since those launches leave it unset.
        let error = load(
            "engine-sized-defaulted",
            true,
            "",
            &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
        )
        .expect_err("a profile default for an engine-sized parameter must reject")
        .to_string();
        assert!(
            error.contains(
                "profile \"balanced\" defaults engine parameter \"prompt-cache-memory-mib\", which only sizing supplies"
            ),
            "{error}"
        );
    }

    #[test]
    fn an_excluded_parameter_has_no_value_and_no_place_in_the_configuration() {
        const EXCLUDED: &str = "    excludedEngineParameterIds: [\"prompt-cache-memory-mib\"]\n";
        let load = |case: &str, sizing: &str, profile_defaults: &str| {
            let root = temporary_catalog_root().join(case);
            create_empty_catalog_source(&root);
            write_sizing_engine(&root);
            // An engine default would otherwise fill the excluded parameter in every deployment.
            let engine = root.join("engines/fixture.yaml");
            let release = std::fs::read_to_string(&engine).expect("sizing engine fixture");
            std::fs::write(
                &engine,
                release.replace(
                    "        unit: \"MiB\"\n",
                    "        unit: \"MiB\"\n        defaultValue: \"512\"\n",
                ),
            )
            .expect("sizing engine fixture with a cache default");
            let support_sizing = if sizing.contains("sizing:") {
                FITTED_BINDING_SIZING
            } else {
                ""
            };
            write_sizing_model_with(&root, sizing, support_sizing, profile_defaults);
            Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
        };

        let catalog = load("excluded", EXCLUDED, "      values: []\n")
            .expect("an excluded parameter needs no value");
        let model_id = CatalogModelId("fixture-model".to_owned());
        let (_, defaults) = catalog
            .local_defaults_for(&model_id, "balanced", &crate::EngineReleasePick::default())
            .expect("profile defaults");
        assert_eq!(
            defaults
                .values
                .iter()
                .map(|value| value.parameter_id.as_str())
                .collect::<Vec<_>>(),
            vec!["parallel-requests"]
        );
        let declarations = catalog
            .local_model_declarations(
                &model_id,
                "balanced",
                "sized",
                &crate::EngineReleasePick::default(),
            )
            .expect("local declarations")
            .remove(0);
        let schema = declarations
            .engine_release
            .parameter_schema
            .as_ref()
            .expect("parameter schema");
        assert_eq!(
            schema
                .parameters
                .iter()
                .map(|parameter| parameter.parameter_id.as_str())
                .collect::<Vec<_>>(),
            vec!["total-context", "context-per-request", "parallel-requests"]
        );
        assert_eq!(schema.parameter_groups, []);
        assert_eq!(
            catalog
                .list_engine_releases()
                .iter()
                .flat_map(|release| &release
                    .parameter_schema
                    .as_ref()
                    .expect("schema")
                    .parameter_groups)
                .map(|group| group.group_id.as_str())
                .collect::<Vec<_>>(),
            ["prompt-cache"],
            "the release itself keeps the group"
        );

        let error = load(
            "profile-default",
            EXCLUDED,
            &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
        )
        .expect_err("a profile can't default an excluded parameter")
        .to_string();
        assert!(
            error.contains(
                "profile \"balanced\" engine parameter \"prompt-cache-memory-mib\" is not a parameter of the configuration's engine release"
            ),
            "{error}"
        );

        let error = load(
            "derived",
            &format!(
                "{EXCLUDED}    sizing:\n      derivedParameters:\n        prompt-cache-memory-mib: \"4096\"\n      estimates:\n        acceleratorMemory:\n          unit: bytes\n          equation: \"1\"\n"
            ),
            "      values: []\n",
        )
        .expect_err("sizing can't derive an excluded parameter")
        .to_string();
        assert!(
            error.contains(
                "derived parameter \"prompt-cache-memory-mib\" is not an unsigned parameter of the configuration's engine release"
            ),
            "{error}"
        );
    }

    #[test]
    fn a_profile_variant_may_exclude_a_parameter_the_others_default() {
        let root = temporary_catalog_root().join("variant-exclusion");
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        let engine = root.join("engines/fixture.yaml");
        let release = std::fs::read_to_string(&engine).expect("sizing engine fixture");
        std::fs::write(
            &engine,
            release.replace(
                "        unit: \"MiB\"\n",
                "        unit: \"MiB\"\n        defaultValue: \"512\"\n",
            ),
        )
        .expect("sizing engine fixture with a cache default");
        write_sizing_model_with(&root, "", "", "      values: []\n");
        add_unified_sizing_variant(&root);
        let model_path = root.join("models/fixture.yaml");
        let model = std::fs::read_to_string(&model_path).expect("sizing model fixture");
        std::fs::write(
            &model_path,
            model.replacen(
                "  - configurationId: \"unified\"\n",
                "  - configurationId: \"unified\"\n    excludedEngineParameterIds: [\"prompt-cache-memory-mib\"]\n",
                1,
            ),
        )
        .expect("sizing model fixture excluding the cache on unified memory");

        let catalog = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("a variant may leave out a defaulted parameter");
        let model_id = CatalogModelId("fixture-model".to_owned());
        let picked = crate::EngineReleasePick::default();
        let ids = |values: &ParameterValues| {
            values
                .values
                .iter()
                .map(|value| value.parameter_id.clone())
                .collect::<Vec<_>>()
        };
        let (_, shared) = catalog
            .local_defaults_for(&model_id, "balanced", &picked)
            .expect("shared defaults");
        assert_eq!(ids(&shared), ["parallel-requests"]);
        for (configuration_id, expected) in [
            (
                "local",
                vec!["parallel-requests", "prompt-cache-memory-mib"],
            ),
            ("unified", vec!["parallel-requests"]),
        ] {
            let defaults = catalog
                .local_configuration_defaults_for(&model_id, "balanced", configuration_id, &picked)
                .expect("configuration defaults");
            assert_eq!(ids(&defaults), expected, "{configuration_id}");
        }
        assert_eq!(
            catalog.local_configuration_defaults_for(&model_id, "balanced", "other", &picked),
            None
        );
    }

    #[test]
    fn a_configuration_excludes_only_its_release_parameters_other_than_shared_ones() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        write_sizing_model_with(
            &root,
            "    excludedEngineParameterIds: [\"prompt-cache-memory-mib\", \"prompt-cache-memory-mib\", \"missing\", \"parallel-requests\"]\n",
            "",
            "      values: []\n",
        );

        let error = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("invalid exclusions must reject")
        .to_string();
        for problem in [
            "\"prompt-cache-memory-mib\" more than once",
            "\"missing\" which its engine releases don't declare",
            "\"parallel-requests\" which every configuration keeps",
        ] {
            assert!(
                error.contains(&format!(
                    "configuration \"local\" excludes engine parameter {problem}"
                )),
                "{error}"
            );
        }
    }

    #[test]
    fn a_configuration_keeps_the_host_cache_its_context_behavior_reads() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        let engine = root.join("engines/fixture.yaml");
        let declaration = std::fs::read_to_string(&engine)
            .expect("sizing engine")
            .replace(
                "        maximum: \"65536\"\n        unit: \"MiB\"\n",
                "        maximum: \"65536\"\n        unit: \"MiB\"\n        memoryPool: \"MEMORY_POOL_HOST\"\n",
            )
            .replace(
                "      whenFull: \"CONTEXT_POOL_FULL_ACTIVE_REQUESTS_FAIL\"\n",
                "      whenFull: \"CONTEXT_POOL_FULL_ACTIVE_REQUESTS_FAIL\"\n      hostCache: { parameterId: \"prompt-cache-memory-mib\" }\n",
            );
        std::fs::write(&engine, declaration).expect("host cache engine");
        write_sizing_model_with(
            &root,
            "    excludedEngineParameterIds: [\"prompt-cache-memory-mib\"]\n",
            "",
            "      values: []\n",
        );

        let error = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("excluding the host cache must reject")
        .to_string();
        assert!(
            error.contains(
                "configuration \"local\" excludes engine parameter \"prompt-cache-memory-mib\" which engine release \"fixture-engine\" names as its host cache in its context behavior"
            ),
            "{error}"
        );
        assert!(!error.contains("host-memory integer"), "{error}");
    }

    #[test]
    fn a_profile_may_hide_the_context_values_resolution_derives() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        write_sizing_model_with(
            &root,
            "",
            "",
            &format!(
                "      values:\n{SIZING_ENGINE_CACHE_DEFAULT}    engineParameterVisibilityOverrides:\n      - {{ parameterId: \"total-context\", visibility: \"PARAMETER_VISIBILITY_HIDDEN\" }}\n      - {{ parameterId: \"context-per-request\", visibility: \"PARAMETER_VISIBILITY_HIDDEN\" }}\n"
            ),
        );

        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("hidden context values take their derived values");
    }

    #[test]
    fn profile_defaults_overlay_the_engine_defaults_per_parameter() {
        let load = |profile_defaults: &str| {
            shared_parameter_catalog(
                "",
                "",
                &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}{profile_defaults}"),
            )
            .expect("profile omissions with engine defaults load")
        };
        let defaults = |catalog: &Catalog| {
            catalog
                .local_defaults_for(
                    &CatalogModelId("fixture-model".to_owned()),
                    "balanced",
                    &crate::EngineReleasePick::default(),
                )
                .expect("profile defaults")
        };

        assert_eq!(
            defaults(&load("")),
            (
                "sized".to_owned(),
                unsigned_values(&[("prompt-cache-memory-mib", 0), ("parallel-requests", 4),])
            )
        );
        assert_eq!(
            defaults(&load(
                "        - parameterId: \"parallel-requests\"\n          unsignedInteger: \"2\"\n"
            )),
            (
                "sized".to_owned(),
                unsigned_values(&[("prompt-cache-memory-mib", 0), ("parallel-requests", 2),])
            )
        );
    }

    #[test]
    fn profiles_cannot_default_the_total_context_or_the_context_per_request() {
        for parameter_id in ["total-context", "context-per-request"] {
            let error = shared_parameter_catalog(
                "",
                "",
                &format!(
                    "      values:\n{SIZING_ENGINE_CACHE_DEFAULT}        - parameterId: \"{parameter_id}\"\n          unsignedInteger: \"8192\"\n"
                ),
            )
            .expect_err("a profile default for context")
            .to_string();

            assert!(
                error.contains(&format!(
                    "profile \"balanced\" sets engine parameter \"{parameter_id}\", which profiles leave to the engine default and the deployment"
                )),
                "{error}"
            );
        }
    }

    #[test]
    fn an_engine_default_on_a_derived_parameter_is_rejected() {
        let error = shared_parameter_catalog(
            r#"    sizing:
      derivedParameters:
        parallel-requests: "2"
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${total-context}"
"#,
            FITTED_BINDING_SIZING,
            &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
        )
        .expect_err("an engine default on a derived parameter")
        .to_string();

        assert!(
            error.contains(
                "configuration \"local\" sizing derives engine parameter \"parallel-requests\", which its engine release also defaults; drop one of them"
            ),
            "{error}"
        );
    }

    #[test]
    fn a_secret_engine_parameter_needs_no_default_and_takes_no_profile_default_or_sizing() {
        let load = |sizing: &str, profile_defaults: &str| {
            let root = temporary_catalog_root();
            create_empty_catalog_source(&root);
            write_sizing_engine(&root);
            let engine_path = root.join("engines/fixture.yaml");
            let engine = std::fs::read_to_string(&engine_path).expect("sizing engine");
            std::fs::write(
                &engine_path,
                engine.replace(
                    "  parameterGroups:\n",
                    "    - parameterId: \"api-key\"\n      displayName: \"API key\"\n      summary: \"Summary.\"\n      visibility: \"PARAMETER_VISIBILITY_ADVANCED\"\n      secret: { generatedLength: 32, minimumLength: 16 }\n  parameterGroups:\n",
                ),
            )
            .expect("sizing engine with a secret");
            write_sizing_model_with(&root, sizing, FITTED_BINDING_SIZING, profile_defaults);
            Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
        };
        let sizing = |estimate: &str, derived: &str| {
            format!(
                "    sizing:\n{derived}      estimates:\n        acceleratorMemory:\n          unit: bytes\n          equation: \"{estimate}\"\n"
            )
        };
        let defaults = format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}");

        let catalog = load(&sizing("${total-context}", ""), &defaults).expect("secret engine");
        assert_eq!(
            catalog
                .local_defaults_for(
                    &CatalogModelId("fixture-model".to_owned()),
                    "balanced",
                    &crate::EngineReleasePick::default()
                )
                .expect("profile defaults")
                .1,
            unsigned_values(&[("prompt-cache-memory-mib", 0), ("parallel-requests", 4),])
        );

        let error = load(
            &sizing("${total-context}", ""),
            &format!(
                "{defaults}        - parameterId: \"api-key\"\n          string: \"catalog-literal-key\"\n"
            ),
        )
        .expect_err("a profile default on a secret")
        .to_string();
        assert!(
            error.contains(
                "profile \"balanced\" sets secret engine parameter \"api-key\", which each deployment generates or receives"
            ),
            "{error}"
        );
        assert!(!error.contains("catalog-literal-key"), "{error}");

        let error = load(&sizing("${total-context} + ${api-key}", ""), &defaults)
            .expect_err("an estimate reading a secret")
            .to_string();
        assert!(error.contains("api-key"), "{error}");

        let error = load(
            &sizing(
                "${total-context}",
                "      derivedParameters:\n        api-key: \"1\"\n",
            ),
            &defaults,
        )
        .expect_err("a derivation of a secret")
        .to_string();
        assert!(
            error.contains("derived parameter \"api-key\" is not an unsigned parameter of the configuration's engine release"),
            "{error}"
        );
    }

    #[test]
    fn the_linearity_guard_reports_sizing_that_bends_with_the_total_context() {
        let guard = |case: &str, equation: &str, allowance: &str| {
            let root = temporary_catalog_root().join(case);
            create_empty_catalog_source(&root);
            write_sizing_engine(&root);
            let allowance = if allowance.is_empty() {
                String::new()
            } else {
                format!("          allowance: \"{allowance}\"\n")
            };
            write_sizing_model(
                &root,
                &format!(
                    "    sizing:\n      estimates:\n        acceleratorMemory:\n          unit: bytes\n          equation: \"{equation}\"\n{allowance}"
                ),
            );
            sizing_not_linear_in_total_context(
                &Catalog::load_with_policy(
                    &root,
                    OciArtifactPolicy::Development,
                    &ACCEPT_ENGINE_DECLARATIONS,
                )
                .expect("sizing catalog"),
            )
        };
        let problem = |binding: &str, values: &str| {
            format!(
                "model \"fixture-model\" profile \"balanced\" hardware class \"nvidia\" binding \"{binding}\" \"acceleratorMemory\" isn't linear in the total context: {values} at 1024, 262144 and 524288 tokens"
            )
        };

        assert_eq!(
            guard(
                "linear",
                "1000 + 3 * ${total-context} + 2 * ${parallel-requests}",
                "500 + ${total-context}"
            ),
            Vec::<String>::new()
        );
        for (case, equation, allowance, values) in [
            (
                "square",
                "${total-context} * ${total-context}",
                "",
                "1048576, 68719476736 and 274877906944",
            ),
            (
                "condition",
                "if(${total-context} > 300000, 1000, 0) + ${total-context}",
                "",
                "1024, 262144 and 525288",
            ),
            // The context per request stops growing at the 262144-token maximum context.
            (
                "per-request",
                "${context-per-request} + ${total-context}",
                "",
                "2048, 524288 and 786432",
            ),
            (
                "allowance",
                "${total-context}",
                "if(${total-context} > 300000, 1000, 0)",
                "1024, 262144 and 525288",
            ),
        ] {
            assert_eq!(
                guard(case, equation, allowance),
                [problem("second", values), problem("sized", values)],
                "{case}"
            );
        }
    }

    #[test]
    fn the_linearity_guard_reports_sizing_that_bends_once_another_value_moves() {
        let root = temporary_catalog_root().join("moved");
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        write_sizing_model(
            &root,
            "    sizing:\n      estimates:\n        acceleratorMemory:\n          unit: bytes\n          equation: \"if(${parallel-requests} > 4, ${total-context} * ${total-context}, ${total-context})\"\n",
        );
        let problems = sizing_not_linear_in_total_context(
            &Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
            .expect("sizing catalog"),
        );

        // Linear at the defaults' four parallel requests and at one; it bends only at eight.
        let problem = |binding: &str| {
            format!(
                "model \"fixture-model\" profile \"balanced\" with \"parallel-requests\" at 8 hardware class \"nvidia\" binding \"{binding}\" \"acceleratorMemory\" isn't linear in the total context: 1048576, 68719476736 and 274877906944 at 1024, 262144 and 524288 tokens"
            )
        };
        assert_eq!(problems, [problem("second"), problem("sized")]);
    }

    #[test]
    fn the_linearity_guard_evaluates_every_declared_option_choice() {
        let guard = |case: &str, equation: &str, compatible_when: &str| {
            let root = temporary_catalog_root().join(case);
            create_empty_catalog_source(&root);
            write_sizing_engine(&root);
            write_sizing_model(
                &root,
                &format!(
                    "    sizing:\n      estimates:\n        acceleratorMemory:\n          unit: bytes\n          equation: '{equation}'\n"
                ),
            );
            let path = root.join("models/fixture.yaml");
            let model = std::fs::read_to_string(&path)
                .expect("sizing model fixture")
                .replace(
                    "maximumContextTokens: 262144\n",
                    "maximumContextTokens: 262144\noptions:\n  - { optionId: \"kv-cache\", displayName: \"KV cache precision\", summary: \"Summary.\", description: \"Stores the cache at lower precision.\", visibility: PARAMETER_VISIBILITY_ADVANCED, kvCachePrecision: {} }\n",
                )
                .replace(
                    "      supportedModalities: [\"MODEL_INPUT_MODALITY_TEXT\"]\n",
                    r#"      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
    options:
      - optionId: "kv-cache"
        parameters:
          - { parameterId: "precision", displayName: "Precision", stringEnum: { values: ["f16", "q8_0"] } }
        defaultValues:
          optionId: "kv-cache"
          values:
            - { parameterId: "precision", string: "f16" }
        compatibleWhen: 'COMPATIBLE_WHEN'
"#
                    .replace("COMPATIBLE_WHEN", compatible_when)
                    .as_str(),
                );
            std::fs::write(&path, model).expect("sizing model fixture with an option");
            sizing_not_linear_in_total_context(
                &Catalog::load_with_policy(
                    &root,
                    OciArtifactPolicy::Development,
                    &ACCEPT_ENGINE_DECLARATIONS,
                )
                .expect("sizing catalog"),
            )
        };

        assert_eq!(
            guard(
                "linear",
                r#"if(${options.kv-cache.precision} == "q8_0", 2, 3) * ${total-context}"#,
                "true"
            ),
            Vec::<String>::new()
        );
        let problem = |binding: &str| {
            format!(
                "model \"fixture-model\" profile \"balanced\" with kv-cache.precision = \"q8_0\" hardware class \"nvidia\" binding \"{binding}\" \"acceleratorMemory\" isn't linear in the total context: 1048576, 68719476736 and 274877906944 at 1024, 262144 and 524288 tokens"
            )
        };
        assert_eq!(
            guard(
                "quantized-square",
                r#"if(${options.kv-cache.precision} == "q8_0", ${total-context} * ${total-context}, ${total-context})"#,
                "true"
            ),
            [problem("second"), problem("sized")]
        );

        // A choice the compatibility rule rejects can't be deployed, so its sizing isn't checked.
        assert_eq!(
            guard(
                "incompatible-square",
                r#"if(${options.kv-cache.precision} == "q8_0", ${total-context} * ${total-context}, ${total-context})"#,
                r#"${options.kv-cache.precision} == "f16""#
            ),
            Vec::<String>::new()
        );

        // A choice whose compatibility rule fails to evaluate is reported, not skipped.
        let unresolved = |binding: &str| {
            format!(
                "model \"fixture-model\" profile \"balanced\" with kv-cache.precision = \"q8_0\" hardware class \"nvidia\" binding \"{binding}\" options don't resolve: Catalog sizing arithmetic failed: sizing expression at byte 88: multiplication overflow: sizing expression at byte 88: multiplication overflow"
            )
        };
        assert_eq!(
            guard(
                "overflowing-rule",
                "${total-context}",
                r#"if(${options.kv-cache.precision} == "q8_0", 18446744073709551615 * 18446744073709551615 * 18446744073709551615, 0) == 0"#
            ),
            [unresolved("second"), unresolved("sized")]
        );
    }

    /// Configuration-level sizing that lets the sizing fixture model's bindings be sized.
    const RECOMMENDED_MODEL_SIZING: &str = "    sizing:\n      estimates:\n        acceleratorMemory:\n          unit: bytes\n          equation: \"${total-context}\"\n";

    const NVIDIA_RECOMMENDATIONS: &str = r#"hardwareClassId: "nvidia"
useCases:
  - useCase: "USE_CASE_CODING"
    entries:
      - modelId: "fixture-model"
        profileId: "balanced"
        hardwareRequirements:
          minimumMemoryBytesPerDevice: "32000000000"
      - modelId: "fixture-model"
        profileId: "fast"
  - useCase: "USE_CASE_CHAT_ASSISTANT"
    entries:
      - modelId: "fixture-model"
        profileId: "fast"
"#;

    #[test]
    fn master_catalog_recommendations_load_in_declared_order() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        super::test_support::write_sizing_engine(&root);
        super::test_support::write_sizing_model(&root, RECOMMENDED_MODEL_SIZING);
        super::test_support::add_fast_sizing_profile(&root);
        super::test_support::write_recommendations(&root, "nvidia", NVIDIA_RECOMMENDATIONS);

        let catalog = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("catalog with recommendations loads");

        let recommendations = catalog.list_hardware_class_recommendations();
        let lists = recommendations
            .iter()
            .flat_map(|class| {
                class.use_cases.iter().map(|list| {
                    (
                        class.hardware_class_id.as_str(),
                        list.use_case(),
                        list.entries
                            .iter()
                            .map(|entry| {
                                (
                                    entry.profile_id.as_str(),
                                    entry.hardware_requirements.as_ref().map(|requirements| {
                                        requirements.minimum_memory_bytes_per_device
                                    }),
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lists,
            [
                (
                    "nvidia",
                    UseCase::Coding,
                    vec![("balanced", Some(32_000_000_000)), ("fast", None)]
                ),
                ("nvidia", UseCase::ChatAssistant, vec![("fast", None)]),
            ]
        );
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn catalog_without_recommendations_loads_with_none() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        super::test_support::write_sizing_engine(&root);
        super::test_support::write_sizing_model(&root, "");

        let catalog = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("catalog without recommendations loads");

        assert_eq!(catalog.list_hardware_class_recommendations(), []);
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn thinking_declarations_load_from_yaml_with_one_control() {
        use dotcore_proto::dotcore::catalog::v1::{
            ThinkingDeclaration, ThinkingEffort, ThinkingEffortLevel, ThinkingLevel,
            ThinkingToggle, thinking_declaration::Control,
        };

        let load = |thinking: &str| {
            let root = temporary_catalog_root();
            create_empty_catalog_source(&root);
            super::test_support::write_sizing_engine(&root);
            super::test_support::write_sizing_model(&root, "");
            let path = root.join("models/fixture.yaml");
            let request_kinds = "    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']\n";
            let model = fs::read_to_string(&path).expect("fixture model");
            assert!(model.contains(request_kinds), "fixture model request kinds");
            fs::write(
                &path,
                model.replace(request_kinds, &format!("{request_kinds}{thinking}")),
            )
            .expect("thinking fixture model");
            let loaded = Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
            .map(|catalog| {
                catalog.list_model_releases()[0].configurations[0]
                    .thinking
                    .clone()
            })
            .map_err(|error| format!("{:#}", anyhow::Error::new(error)));
            fs::remove_dir_all(root).expect("Catalog fixture cleanup");
            loaded
        };

        assert_eq!(
            load(
                "    thinking:\n      effort:\n        levels:\n          - { level: THINKING_LEVEL_LOW, value: low }\n          - { level: THINKING_LEVEL_XHIGH, value: deep }\n        off: \"off\"\n"
            ),
            Ok(Some(ThinkingDeclaration {
                control: Some(Control::Effort(ThinkingEffort {
                    levels: vec![
                        ThinkingEffortLevel {
                            level: ThinkingLevel::Low as i32,
                            value: "low".to_owned(),
                        },
                        ThinkingEffortLevel {
                            level: ThinkingLevel::Xhigh as i32,
                            value: "deep".to_owned(),
                        },
                    ],
                    off: Some("off".to_owned()),
                })),
            }))
        );
        assert_eq!(
            load("    thinking: { toggle: {} }\n"),
            Ok(Some(ThinkingDeclaration {
                control: Some(Control::Toggle(ThinkingToggle {})),
            }))
        );
        let both = load(
            "    thinking:\n      toggle: {}\n      effort: { levels: [{ level: THINKING_LEVEL_LOW, value: low }] }\n",
        )
        .expect_err("a declaration with both controls must reject");
        assert!(
            both.ends_with("ProtoJSON codec error: duplicate field `toggle`"),
            "{both}"
        );
    }

    #[test]
    fn catalog_layers_cannot_declare_recommendations() {
        let root = temporary_catalog_root();
        let master = root.join("master");
        let layer = root.join("layer");
        create_empty_catalog_source(&master);
        super::test_support::write_sizing_engine(&master);
        super::test_support::write_sizing_model(&master, "");
        create_empty_catalog_source(&layer);
        super::test_support::write_recommendations(&layer, "nvidia", NVIDIA_RECOMMENDATIONS);

        let development =
            Catalog::load_development_sources(&master, &layer, &ACCEPT_ENGINE_DECLARATIONS)
                .expect_err("a development layer must not declare recommendations");
        let site = Catalog::load_sources_with_policy(
            &master,
            &layer,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("a site layer must not declare recommendations");

        assert_eq!(
            development.to_string(),
            "Catalog diagnostics: development catalog recommendations/nvidia.yaml: model recommendations can only be declared by the master catalog"
        );
        assert_eq!(
            site.to_string(),
            "Catalog diagnostics: site catalog recommendations/nvidia.yaml: model recommendations can only be declared by the master catalog"
        );
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn master_catalog_applications_serve_distinct_use_cases() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        let mut chat = super::test_support::application();
        chat.use_cases = vec![UseCase::ChatAssistant as i32];
        let mut images = super::test_support::application();
        images.application_id = "fixture-images".to_owned();
        images.use_cases = vec![UseCase::ImageGeneration as i32];
        images.preferred_accelerators = vec!["nvidia".to_owned()];
        write_application(&root, "chat.yaml", &chat);
        write_application(&root, "images.yaml", &images);

        let catalog = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("applications serving distinct use cases load");
        assert_eq!(
            catalog
                .list_application_releases()
                .iter()
                .map(|application| (
                    application.application_id.as_str(),
                    application.use_cases().collect::<Vec<_>>(),
                    application.preferred_accelerators.clone(),
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "fixture-application",
                    vec![UseCase::ChatAssistant],
                    Vec::new()
                ),
                (
                    "fixture-images",
                    vec![UseCase::ImageGeneration],
                    vec!["nvidia".to_owned()]
                ),
            ]
        );

        let mut second_chat = images;
        second_chat.use_cases = vec![
            UseCase::ImageGeneration as i32,
            UseCase::ChatAssistant as i32,
        ];
        write_application(&root, "images.yaml", &second_chat);
        let error = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("a use case served by two applications is rejected");
        assert_eq!(
            error.to_string(),
            "Catalog diagnostics: applications/images.yaml: application \"fixture-images\" serves use case USE_CASE_CHAT_ASSISTANT, already served by application \"fixture-application\" in applications/chat.yaml"
        );
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn catalog_layers_cannot_declare_application_use_cases() {
        let root = temporary_catalog_root();
        let master = root.join("master");
        let layer = root.join("layer");
        create_empty_catalog_source(&master);
        create_empty_catalog_source(&layer);
        let mut application = super::test_support::application();
        application.use_cases = vec![UseCase::Coding as i32];
        write_application(&layer, "coding.yaml", &application);

        let development =
            Catalog::load_development_sources(&master, &layer, &ACCEPT_ENGINE_DECLARATIONS)
                .expect_err("a development layer must not declare application use cases");
        let site = Catalog::load_sources_with_policy(
            &master,
            &layer,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("a site layer must not declare application use cases");

        assert_eq!(
            development.to_string(),
            "Catalog diagnostics: development catalog applications/coding.yaml: application use cases can only be declared by the master catalog"
        );
        assert_eq!(
            site.to_string(),
            "Catalog diagnostics: site catalog applications/coding.yaml: application use cases can only be declared by the master catalog"
        );

        // A layer application that serves no use case still loads.
        application.use_cases.clear();
        application.preferred_accelerators = vec!["nvidia".to_owned()];
        write_application(&layer, "coding.yaml", &application);
        Catalog::load_development_sources(&master, &layer, &ACCEPT_ENGINE_DECLARATIONS)
            .expect("a layer application without use cases loads");
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn recommendations_on_wider_and_narrower_classes_than_the_supported_one_are_valid() {
        let root = recommendation_fixture("      - hardwareClassId: \"nvidia\"\n");
        for (class, selector) in [
            (
                "gpu",
                "selector:\n  accelerators: [\"nvidia\", \"apple\"]\n",
            ),
            (
                "nvidia-dedicated",
                "selector:\n  accelerators: [\"nvidia\"]\n  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_DEDICATED\"\n",
            ),
        ] {
            write_hardware_class(&root, class, selector);
            super::test_support::write_recommendations(
                &root,
                class,
                &format!(
                    "hardwareClassId: \"{class}\"\nuseCases:\n  - useCase: \"USE_CASE_CHAT_ASSISTANT\"\n    entries:\n      - modelId: \"fixture-model\"\n        profileId: \"balanced\"\n"
                ),
            );
        }

        let catalog = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("recommendations on related classes are valid");

        assert_eq!(
            catalog
                .list_hardware_class_recommendations()
                .into_iter()
                .map(|class| class.hardware_class_id)
                .collect::<Vec<_>>(),
            ["gpu", "nvidia-dedicated"]
        );
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn invalid_recommendations_are_rejected_with_their_file_use_case_and_entry() {
        let list = |use_case: &str, entries: &[(&str, &str)]| {
            let mut list = String::new();
            if !use_case.is_empty() {
                list.push_str(&format!("  - useCase: \"{use_case}\"\n    entries:\n"));
            } else {
                list.push_str("  - entries:\n");
            }
            for (model, profile) in entries {
                list.push_str(&format!(
                    "      - modelId: \"{model}\"\n        profileId: \"{profile}\"\n"
                ));
            }
            list
        };
        let file = |class: &str, lists: &[String]| {
            format!(
                "hardwareClassId: \"{class}\"\nuseCases:\n{}",
                lists.concat()
            )
        };
        let assistant = |entries: &[(&str, &str)]| list("USE_CASE_CHAT_ASSISTANT", entries);
        let balanced = [("fixture-model", "balanced")];
        let entry = "use case USE_CASE_CHAT_ASSISTANT entry 1 (model \"fixture-model\" profile \"balanced\")";
        let nvidia_support = "      - hardwareClassId: \"nvidia\"\n";
        let minimum_support = "      - hardwareClassId: \"nvidia\"\n        hardwareRequirements:\n          minimumMemoryBytesPerDevice: \"16000000000\"\n";

        for (case, support, files, expected) in [
            (
                "unknown class",
                nvidia_support,
                vec![("missing", file("missing", &[assistant(&balanced)]))],
                "recommendations/missing.yaml: model recommendations reference unknown hardware class \"missing\"".to_owned(),
            ),
            (
                "unspecified use case",
                nvidia_support,
                vec![("nvidia", file("nvidia", &[list("", &balanced)]))],
                "recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" require a use case on every list".to_owned(),
            ),
            (
                "repeated use case",
                nvidia_support,
                vec![("nvidia", file("nvidia", &[assistant(&balanced), assistant(&[("fixture-model", "fast")])]))],
                "recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" list use case USE_CASE_CHAT_ASSISTANT more than once".to_owned(),
            ),
            (
                "unknown model",
                nvidia_support,
                vec![("nvidia", file("nvidia", &[assistant(&[("missing", "balanced")])]))],
                "recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" use case USE_CASE_CHAT_ASSISTANT entry 1 (model \"missing\" profile \"balanced\") references an unknown model".to_owned(),
            ),
            (
                "unknown profile",
                nvidia_support,
                vec![("nvidia", file("nvidia", &[assistant(&[("fixture-model", "missing")])]))],
                "recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" use case USE_CASE_CHAT_ASSISTANT entry 1 (model \"fixture-model\" profile \"missing\") references an unknown profile".to_owned(),
            ),
            (
                "unrelated class",
                nvidia_support,
                vec![("apple", file("apple", &[assistant(&balanced)]))],
                format!("recommendations/apple.yaml: model recommendations for hardware class \"apple\" {entry} runs a configuration that supports neither this hardware class, a class containing it, nor a class nested in it"),
            ),
            (
                "entry minimum below the configuration's",
                minimum_support,
                vec![(
                    "nvidia",
                    file("nvidia", &[assistant(&balanced)]).replace(
                        "profileId: \"balanced\"\n",
                        "profileId: \"balanced\"\n        hardwareRequirements:\n          minimumMemoryBytesPerDevice: \"8000000000\"\n",
                    ),
                )],
                format!("recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" {entry} sets minimum memory per device 8000000000 bytes, below its configuration's 16000000000 bytes"),
            ),
            (
                "context per request above the maximum context",
                nvidia_support,
                vec![(
                    "nvidia",
                    file("nvidia", &[assistant(&balanced)]).replace(
                        "profileId: \"balanced\"\n",
                        "profileId: \"balanced\"\n        contextTokensPerRequest: 262145\n",
                    ),
                )],
                format!("recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" {entry} sets context per request 262145 tokens, above its configuration's maximum context of 262144 tokens"),
            ),
            (
                "context per request below the engine release minimum",
                nvidia_support,
                vec![(
                    "nvidia",
                    file("nvidia", &[assistant(&balanced)]).replace(
                        "profileId: \"balanced\"\n",
                        "profileId: \"balanced\"\n        contextTokensPerRequest: 511\n",
                    ),
                )],
                format!("recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" {entry} sets context per request 511 tokens, below the minimum of 512 tokens its engine release accepts"),
            ),
            (
                "repeated entry",
                nvidia_support,
                vec![("nvidia", file("nvidia", &[assistant(&[balanced[0], balanced[0]])]))],
                "recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" use case USE_CASE_CHAT_ASSISTANT entry 2 (model \"fixture-model\" profile \"balanced\") repeats an earlier entry".to_owned(),
            ),
            (
                "class declared twice",
                nvidia_support,
                vec![
                    ("copy", file("nvidia", &[assistant(&balanced)])),
                    ("nvidia", file("nvidia", &[assistant(&balanced)])),
                ],
                "recommendations/nvidia.yaml: duplicate model recommendations for hardware class id \"nvidia\"; first declared by recommendations/copy.yaml".to_owned(),
            ),
        ] {
            let root = recommendation_fixture(support);
            for (file_name, body) in &files {
                super::test_support::write_recommendations(&root, file_name, body);
            }

            let error = Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
            .expect_err(case)
            .to_string();

            assert_eq!(error, format!("Catalog diagnostics: {expected}"), "{case}");
            fs::remove_dir_all(root).expect("Catalog fixture cleanup");
        }

        // Only a layer's class can overlap a master one.
        let master = recommendation_fixture(nvidia_support);
        for (file_name, body) in [
            ("mixed", "hardwareClassId: \"mixed\"\n".to_owned()),
            ("nvidia", file("nvidia", &[assistant(&balanced)])),
        ] {
            super::test_support::write_recommendations(&master, file_name, &body);
        }
        let layer = temporary_catalog_root();
        create_empty_catalog_source(&layer);
        fs::create_dir_all(layer.join("hardware-classes")).expect("layer hardware classes");
        write_hardware_class(
            &layer,
            "mixed",
            "selector:\n  accelerators: [\"nvidia\", \"apple\"]\n  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_DEDICATED\"\n",
        );
        assert_eq!(
            Catalog::load_development_sources(&master, &layer, &ACCEPT_ENGINE_DECLARATIONS)
                .expect_err("overlapping recommendation classes must reject")
                .to_string(),
            "Catalog diagnostics: master catalog recommendations/nvidia.yaml: model recommendations for hardware classes \"mixed\" and \"nvidia\" overlap without one nesting in the other"
        );
        fs::remove_dir_all(master).expect("Catalog fixture cleanup");
        fs::remove_dir_all(layer).expect("Catalog fixture cleanup");
    }

    #[test]
    fn a_recommendation_on_a_not_sized_entry_is_rejected() {
        let root = recommendation_fixture("      - hardwareClassId: \"nvidia\"\n");
        let path = root.join("models/fixture.yaml");
        let model = fs::read_to_string(&path).expect("fixture model");
        fs::write(&path, model.replace(FITTED_BINDING_SIZING, ""))
            .expect("not-sized fixture model");
        super::test_support::write_recommendations(
            &root,
            "nvidia",
            "hardwareClassId: \"nvidia\"\nuseCases:\n  - useCase: \"USE_CASE_CHAT_ASSISTANT\"\n    entries:\n      - modelId: \"fixture-model\"\n        profileId: \"balanced\"\n",
        );

        let error = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("a recommendation on a not-sized entry must reject")
        .to_string();

        assert_eq!(
            error,
            "Catalog diagnostics: recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" use case USE_CASE_CHAT_ASSISTANT entry 1 (model \"fixture-model\" profile \"balanced\") runs configuration \"local\", whose default binding is not sized on hardware class \"nvidia\"; a recommendation needs a sized entry"
        );
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn a_recommendation_needs_sizing_on_every_related_class_containing_or_nested_in_its_own() {
        for (class, selector) in [
            (
                "gpu",
                "selector:\n  accelerators: [\"nvidia\", \"apple\"]\n",
            ),
            (
                "nvidia-dedicated",
                "selector:\n  accelerators: [\"nvidia\"]\n  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_DEDICATED\"\n",
            ),
        ] {
            let support = format!("      - hardwareClassId: \"{class}\"\n");
            let root =
                recommendation_fixture(&format!("      - hardwareClassId: \"nvidia\"\n{support}"));
            write_hardware_class(&root, class, selector);
            let path = root.join("models/fixture.yaml");
            let model = fs::read_to_string(&path).expect("fixture model");
            fs::write(
                &path,
                model.replace(&format!("{support}{FITTED_BINDING_SIZING}"), &support),
            )
            .expect("fixture model with a not-sized related class");
            super::test_support::write_recommendations(
                &root,
                "nvidia",
                "hardwareClassId: \"nvidia\"\nuseCases:\n  - useCase: \"USE_CASE_CHAT_ASSISTANT\"\n    entries:\n      - modelId: \"fixture-model\"\n        profileId: \"balanced\"\n",
            );

            let error = Catalog::load_with_policy(
                &root,
                OciArtifactPolicy::Development,
                &ACCEPT_ENGINE_DECLARATIONS,
            )
            .expect_err(class)
            .to_string();

            assert_eq!(
                error,
                format!(
                    "Catalog diagnostics: recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" use case USE_CASE_CHAT_ASSISTANT entry 1 (model \"fixture-model\" profile \"balanced\") runs configuration \"local\", whose default binding is not sized on hardware class \"{class}\"; a recommendation needs a sized entry"
                ),
                "{class}"
            );
            fs::remove_dir_all(root).expect("Catalog fixture cleanup");
        }
    }

    #[test]
    fn coding_entries_require_a_configuration_accepting_chat_requests() {
        let root = recommendation_fixture("      - hardwareClassId: \"nvidia\"\n");
        let path = root.join("models/fixture.yaml");
        let model = fs::read_to_string(&path).expect("fixture model");
        fs::write(
            &path,
            model.replace(
                "requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']",
                "requestKinds: ['INFERENCE_REQUEST_KIND_DECISION']",
            ),
        )
        .expect("decision-only fixture model");
        super::test_support::write_recommendations(
            &root,
            "nvidia",
            "hardwareClassId: \"nvidia\"\nuseCases:\n  - useCase: \"USE_CASE_CODING\"\n    entries:\n      - modelId: \"fixture-model\"\n        profileId: \"balanced\"\n",
        );

        let error = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("a coding entry on a decision-only configuration must reject")
        .to_string();

        assert_eq!(
            error,
            "Catalog diagnostics: recommendations/nvidia.yaml: model recommendations for hardware class \"nvidia\" use case USE_CASE_CODING entry 1 (model \"fixture-model\" profile \"balanced\") runs a configuration that doesn't accept INFERENCE_REQUEST_KIND_CHAT requests"
        );
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    /// Writes a catalog with the sizing fixture model, its `balanced` and `fast` profiles and the
    /// given hardware support entries, ready for recommendation files.
    fn recommendation_fixture(hardware_support: &str) -> std::path::PathBuf {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        write_sized_support_model(&root, hardware_support);
        super::test_support::add_fast_sizing_profile(&root);
        root
    }

    /// Writes the sizing fixture model with its hardware support entries replaced, each marked and
    /// sizing both bindings, since a recommendation needs a sized entry.
    fn write_sized_support_model(root: &std::path::Path, hardware_support: &str) {
        write_sizing_model(root, RECOMMENDED_MODEL_SIZING);
        let path = root.join("models/fixture.yaml");
        let model = fs::read_to_string(&path).expect("fixture model");
        let start = model
            .find("    hardwareSupport:\n")
            .expect("hardware support");
        let end = model
            .find("    engineConfiguration:\n")
            .expect("engine configuration");
        let entries = hardware_support
            .split("      - hardwareClassId")
            .filter(|entry| !entry.is_empty())
            .map(|entry| format!("      - hardwareClassId{entry}{FITTED_BINDING_SIZING}"))
            .collect::<String>();
        fs::write(
            &path,
            format!(
                "{}    hardwareSupport:\n{entries}{}",
                &model[..start],
                &model[end..]
            ),
        )
        .expect("sized fixture model with hardware support");
    }

    #[test]
    fn models_report_the_catalog_that_declared_them_and_the_build_revision() {
        let root = temporary_catalog_root();
        let master = root.join("master");
        let layer = root.join("layer");
        create_empty_catalog_source(&master);
        create_empty_catalog_source(&layer);
        write_sizing_engine(&master);
        write_sizing_model(&master, "");
        write_sizing_model(&layer, "");
        let layer_file = layer.join("models/fixture.yaml");
        fs::write(
            &layer_file,
            fs::read_to_string(&layer_file)
                .expect("layer model")
                .replace("fixture-model", "layer-model"),
        )
        .expect("layer model rename");
        let sources = |catalog: &Catalog| {
            ["fixture-model", "layer-model", "absent-model"]
                .map(|id| catalog.model_source(&CatalogModelId(id.to_owned())))
        };

        let site = Catalog::load_sources_with_policy(
            &master,
            &layer,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("master and site catalog");
        let development =
            Catalog::load_development_sources(&master, &layer, &ACCEPT_ENGINE_DECLARATIONS)
                .expect("master and development catalog");
        let master_only = Catalog::load_with_policy(
            &master,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("master catalog");

        assert_eq!(
            sources(&site),
            [
                ModelCatalogSource::Master,
                ModelCatalogSource::Site,
                ModelCatalogSource::Unspecified
            ]
        );
        assert_eq!(
            sources(&development),
            [
                ModelCatalogSource::Master,
                ModelCatalogSource::Development,
                ModelCatalogSource::Unspecified
            ]
        );
        assert_eq!(sources(&master_only)[0], ModelCatalogSource::Master);
        assert_eq!(master_only.revision(), None);
        let stamped = master_only.with_revision(Some("0123456789abcdef".to_owned()));
        assert_eq!(stamped.revision(), Some("0123456789abcdef"));
        assert_eq!(stamped.clone().revision(), Some("0123456789abcdef"));
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn development_source_cannot_shadow_a_master_catalog_identity() {
        let root = temporary_catalog_root();
        let master = root.join("master");
        let development = root.join("development");
        create_empty_catalog_source(&master);
        create_empty_catalog_source(&development);
        let model = line_model(None);
        write_model(&master, "master.yaml", &model);
        write_model(&development, "development.yaml", &model);

        let error =
            Catalog::load_development_sources(&master, &development, &ACCEPT_ENGINE_DECLARATIONS)
                .expect_err("development catalog must not replace a master catalog identity");

        assert!(error.to_string().contains(
            "development catalog models/development.yaml: duplicate model id \"fixture-model\"; first declared by master catalog models/master.yaml"
        ));
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn source_precedence_rejects_a_site_declaration_that_replaces_a_master_identity() {
        let root = temporary_catalog_root();
        let master = root.join("master");
        let site = root.join("site");
        create_empty_catalog_source(&master);
        create_empty_catalog_source(&site);
        let application = super::test_support::application();
        write_application(&master, "master.yaml", &application);
        write_application(&site, "site.yaml", &application);

        let error = Catalog::load_sources_with_policy(
            &master,
            &site,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("Site catalog must not replace a master catalog identity");

        assert!(error.to_string().contains(
            "site catalog applications/site.yaml: duplicate application id \"fixture-application\"; first declared by master catalog applications/master.yaml"
        ));
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn only_the_master_catalog_rejects_literals_on_sensitive_variables() {
        let root = temporary_catalog_root();
        let master = root.join("master");
        let layer = root.join("layer");
        create_empty_catalog_source(&master);
        create_empty_catalog_source(&layer);
        let mut application = super::test_support::application();
        let binding =
            &mut application.graph.as_mut().expect("graph").services[0].configuration_bindings[0];
        binding.environment_variable = "FIXTURE_TOKEN".to_owned();
        binding.source = Some(
            dotcore_proto::dotcore::catalog::v1::application_configuration_binding::Source::LiteralValue(
                "fixture-literal".to_owned(),
            ),
        );
        write_application(&layer, "layer.yaml", &application);

        let development =
            Catalog::load_development_sources(&master, &layer, &ACCEPT_ENGINE_DECLARATIONS)
                .expect("a development catalog may bind a literal to a sensitive variable");
        let site = Catalog::load_sources_with_policy(
            &master,
            &layer,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("a site catalog may bind a literal to a sensitive variable");
        write_application(&master, "master.yaml", &application);
        let error = Catalog::load_with_policy(
            &master,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("the master catalog must not bind a literal to a sensitive variable")
        .to_string();

        assert_eq!(development.list_application_releases().len(), 1);
        assert_eq!(site.list_application_releases().len(), 1);
        assert_eq!(
            error,
            "Catalog diagnostics: applications/master.yaml: application \"fixture-application\" service \"web\" configuration binding \"fixture-flag\" sets a catalog value on sensitive variable \"FIXTURE_TOKEN\"; bind a secret parameter instead"
        );
        assert!(!error.contains("fixture-literal"));
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn complete_validation_prevents_partial_catalog_publication() {
        let valid = super::test_support::application();
        let mut invalid = valid.clone();
        invalid.application_id = "Invalid".to_owned();

        let result = CatalogBuilder::new()
            .application("valid", valid)
            .application("invalid", invalid)
            .build();

        assert!(matches!(result, Err(CatalogError::Diagnostics(_))));
    }

    #[test]
    fn diagnostic_output_is_deterministic_across_declaration_order() {
        let mut first = super::test_support::application();
        first.application_id = "Invalid-first".to_owned();
        let mut second = super::test_support::application();
        second.application_id = "Invalid-second".to_owned();

        let forward = CatalogBuilder::new()
            .application("z-location", first.clone())
            .application("a-location", second.clone())
            .build()
            .expect_err("invalid catalog")
            .to_string();
        let reverse = CatalogBuilder::new()
            .application("a-location", second)
            .application("z-location", first)
            .build()
            .expect_err("invalid catalog")
            .to_string();

        assert_eq!(forward, reverse);
    }

    #[test]
    fn invalid_profile_ids_and_missing_references_are_both_reported() {
        let mut model = line_model(None);
        let profile = model.profiles.first_mut().expect("model profile");
        profile.profile_id = "Invalid-profile".to_owned();
        model.configurations[0].engine_line_id = "missing-line".to_owned();

        let error = builder_with_engines(&[])
            .model("invalid-model", model)
            .build()
            .expect_err("invalid profile")
            .to_string();

        assert!(error.contains("profile \"Invalid-profile\" has invalid provenance"));
        assert!(error.contains("references a missing engine line \"missing-line\""));
    }

    #[test]
    fn duplicate_profiles_report_duplicate_and_nested_profile_errors() {
        let mut model = line_model(None);
        let mut duplicate = model.profiles[0].clone();
        duplicate
            .engine_parameter_defaults
            .as_mut()
            .expect("parameter defaults")
            .values[0]
            .value = Some(
            dotcore_proto::dotcore::catalog::v1::parameter_value::Value::UnsignedInteger(1_000_000),
        );
        model.profiles.push(duplicate);

        let error = builder_with_engines(&[])
            .model("duplicate-profile", model)
            .build()
            .expect_err("duplicate profile")
            .to_string();

        assert!(error.contains("has invalid provenance"));
        assert!(error.contains(
            "profile \"balanced\" engine parameter \"cache-mib\" value 1000000 is outside its range 0..=65536"
        ));
    }

    #[test]
    fn duplicate_bindings_and_services_preserve_independent_nested_errors() {
        let mut application = super::test_support::application();
        let graph = application.graph.as_mut().expect("Application graph");
        let service = &mut graph.services[0];
        service
            .configuration_bindings
            .push(service.configuration_bindings[0].clone());
        let mut duplicate = service.clone();
        let reference = duplicate
            .artifact
            .as_mut()
            .expect("artifact")
            .oci_mut()
            .expect("reference");
        reference.tag = Some("latest".to_owned());
        reference.digest = None;
        graph.services.push(duplicate);

        let error = CatalogBuilder::new()
            .application("duplicate-application", application)
            .build()
            .expect_err("duplicate nested declarations")
            .to_string();

        assert!(error.contains("duplicate application service name"));
        assert!(error.contains("duplicate application binding name"));
        assert!(error.contains("OCI artifact policy requires a digest"));
    }

    #[test]
    fn duplicate_services_suppress_only_ambiguous_cross_reference_diagnostics() {
        let mut application = super::test_support::application();
        let graph = application.graph.as_mut().expect("Application graph");
        let mut duplicate = graph.services[0].clone();
        duplicate.dependencies.push(ApplicationServiceDependency {
            service_name: "missing-service".to_owned(),
            condition: ApplicationDependencyCondition::Started as i32,
        });
        graph.services.push(duplicate);
        graph
            .primary_endpoint
            .as_mut()
            .expect("primary endpoint")
            .port_name = "missing-port".to_owned();

        let error = CatalogBuilder::new()
            .application("ambiguous-application", application)
            .build()
            .expect_err("duplicate services")
            .to_string();

        assert!(error.contains("duplicate application service name"));
        assert!(!error.contains("missing dependency service"));
        assert!(!error.contains("primary endpoint references missing port"));
        assert!(!error.contains("dependencies must be acyclic"));
    }

    #[test]
    fn engine_release_validation_aggregates_all_independent_errors() {
        let mut engine = fixture_release("linux");
        engine.engine_release_id = "Invalid-engine".to_owned();
        engine.engine_kind = EngineKind::Unspecified as i32;
        engine.version.clear();
        let artifact = engine.artifacts.first_mut().expect("Engine artifact");
        artifact.artifact_id = "Invalid-artifact".to_owned();
        artifact.kind = None;

        let error = CatalogBuilder::new()
            .engine_validator(&UNSUPPORTED_ENGINE_KIND_VALIDATOR)
            .engine_release("invalid-engine", engine)
            .build()
            .expect_err("invalid engine release")
            .to_string();

        for message in [
            "engine release id",
            "unsupported engine kind",
            "engine release version must not be empty",
            "engine artifact id",
            "requires an OCI or Nix artifact",
        ] {
            assert!(error.contains(message), "missing diagnostic: {message}");
        }
    }

    #[test]
    fn upstream_model_template_validation_accepts_the_openai_compatible_template() {
        let template = super::test_support::openai_compatible_template();

        CatalogBuilder::new()
            .upstream_model_template("openai-compatible.yaml", template)
            .build()
            .expect("OpenAI-compatible upstream model template");
    }

    #[test]
    fn upstream_model_template_validation_rejects_invalid_generic_template_fields() {
        let mut template = super::test_support::openai_compatible_template();
        template.upstream_model_template_id = "different-template".to_owned();
        template.display_name = "Different Endpoint".to_owned();
        template.wire_protocol = UpstreamWireProtocol::Unspecified as i32;

        let error = CatalogBuilder::new()
            .upstream_model_template("invalid.yaml", template)
            .build()
            .expect_err("invalid upstream model template")
            .to_string();

        assert!(error.contains("template id must be \"openai-compatible\""));
        assert!(error.contains("template displayName must be \"OpenAI-compatible\""));
        assert!(error.contains("wireProtocol must be OPENAI_COMPATIBLE"));
    }

    #[test]
    fn catalog_source_rejects_the_removed_top_level_template_directory() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        fs::create_dir(root.join("upstream-provider-templates"))
            .expect("legacy template directory");

        let error = Catalog::load(&root, &ACCEPT_ENGINE_DECLARATIONS)
            .expect_err("legacy top-level template directory must fail")
            .to_string();

        assert!(error.contains("upstream-provider-templates"));
        assert!(error.contains(
            "expected \"models\", \"engines\", \"engine-lines\", \"hardware-classes\", \"recommendations\", or \"applications\" directory"
        ));
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn catalog_source_rejects_unrecognized_model_subdirectories() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        fs::create_dir(root.join("models/other")).expect("unsupported model directory");

        let error = Catalog::load(&root, &ACCEPT_ENGINE_DECLARATIONS)
            .expect_err("unsupported model subdirectory must fail")
            .to_string();

        assert!(error.contains("models: unsupported catalog entry \"other\""));
        assert!(error.contains("expected a .yaml file or \"upstream\" directory"));
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn upstream_model_template_source_rejects_old_yaml_fields() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        fs::create_dir(root.join("models/upstream")).expect("upstream model template directory");
        fs::write(
            root.join("models/upstream/legacy.yaml"),
            "providerTemplateId: openai-compatible\ndisplayName: OpenAI-compatible\nwireProtocol: UPSTREAM_WIRE_PROTOCOL_OPENAI_COMPATIBLE\n",
        )
        .expect("legacy upstream model template");

        let error = Catalog::load(&root, &ACCEPT_ENGINE_DECLARATIONS)
            .expect_err("legacy template field must fail");
        let diagnostics = error
            .source()
            .and_then(|source| source.downcast_ref::<CatalogDiagnostics>())
            .expect("Catalog diagnostics aggregate");

        assert!(error.to_string().contains("models/upstream/legacy.yaml"));
        assert!(diagnostics.iter().any(|diagnostic| {
            diagnostic
                .error
                .chain()
                .filter_map(|source| source.downcast_ref::<RestrictedYamlError>())
                .any(|source| source.to_string() == "ProtoJSON codec error")
        }));
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn model_source_names_the_replaced_engine_artifacts_field() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        fs::write(
            root.join("models/legacy.yaml"),
            "modelId: legacy\nconfigurations:\n  - configurationId: legacy-config\n    engineArtifacts: []\n",
        )
        .expect("legacy model");

        let error = Catalog::load(&root, &ACCEPT_ENGINE_DECLARATIONS)
            .expect_err("legacy engine artifacts must fail")
            .to_string();

        assert_eq!(
            error,
            "Catalog diagnostics: models/legacy.yaml: configuration \"legacy-config\": `engineArtifacts` was replaced by `engineLineId`; name the engine line this configuration runs on, and give each sized hardware class an `evidence` mark"
        );
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn upstream_model_template_source_rejects_non_yaml_entries() {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        fs::create_dir(root.join("models/upstream")).expect("upstream model template directory");
        fs::write(root.join("models/upstream/readme.txt"), "unsupported")
            .expect("unsupported template source");

        let error = Catalog::load(&root, &ACCEPT_ENGINE_DECLARATIONS)
            .expect_err("non-YAML upstream template source must fail")
            .to_string();

        assert!(error.contains("models/upstream: unsupported catalog entry \"readme.txt\""));
        assert!(error.contains("expected a .yaml file"));
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn catalog_yaml_failures_retain_the_yaml_source_chain() {
        let root = temporary_catalog_root();
        fs::create_dir_all(root.join("models")).expect("model directory");
        fs::create_dir_all(root.join("engines")).expect("engine directory");
        fs::write(root.join("models/broken.yaml"), "modelId: [\n")
            .expect("broken model declaration");

        let error = Catalog::load(&root, &ACCEPT_ENGINE_DECLARATIONS)
            .expect_err("broken catalog YAML must fail");
        let diagnostics = error
            .source()
            .and_then(|source| source.downcast_ref::<CatalogDiagnostics>())
            .expect("Catalog diagnostics aggregate");
        let found_yaml_error = diagnostics.iter().any(|diagnostic| {
            let mut cause: Option<&(dyn std::error::Error + 'static)> =
                Some(diagnostic.error.as_ref());
            while let Some(value) = cause {
                if value.downcast_ref::<RestrictedYamlError>().is_some() {
                    return true;
                }
                cause = value.source();
            }
            false
        });
        assert!(
            found_yaml_error,
            "Catalog source chain must retain YAML failure"
        );
        assert!(error.to_string().contains("models/broken.yaml"));
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
    }

    #[test]
    fn catalog_errors_retain_all_diagnostic_sources() {
        let error = CatalogError::diagnostics(vec![
            CatalogDiagnostic::new("first", anyhow!("first diagnostic")),
            CatalogDiagnostic::new("second", anyhow!("second diagnostic")),
        ]);

        assert_eq!(
            error.to_string(),
            "Catalog diagnostics: first: first diagnostic\nsecond: second diagnostic"
        );
        assert_eq!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<CatalogDiagnostics>())
                .expect("Catalog diagnostics aggregate")
                .iter()
                .map(|diagnostic| diagnostic.error.to_string())
                .collect::<Vec<_>>(),
            ["first diagnostic", "second diagnostic"]
        );
        assert!(error.source().is_some_and(|source| {
            source
                .downcast_ref::<CatalogDiagnostics>()
                .is_some_and(|diagnostics| diagnostics.iter().count() == 2)
        }));

        let aggregate = error
            .source()
            .and_then(|source| source.downcast_ref::<CatalogDiagnostics>())
            .expect("Catalog diagnostics aggregate");
        assert_eq!(
            aggregate
                .source()
                .expect("first diagnostic source")
                .to_string(),
            "first diagnostic"
        );
        assert_eq!(aggregate.iter().count(), 2);
    }

    #[test]
    fn catalog_fallback_display_does_not_render_anyhow_chain_or_backtrace() {
        let error = CatalogError::diagnostics(vec![CatalogDiagnostic::new(
            "catalog.yaml",
            anyhow!("leaf failure").context("catalog fallback context"),
        )]);

        let display = error.to_string();
        assert_eq!(
            display,
            "Catalog diagnostics: catalog.yaml: catalog fallback context"
        );
        assert!(!display.contains("leaf failure"));
        assert!(!display.contains("Caused by"));
        assert!(!display.contains("backtrace"));
        assert!(!display.contains("Backtrace"));
    }

    #[test]
    fn invalid_catalog_errors_name_the_catalog_category() {
        let error = CatalogError::Invalid(anyhow!("invalid catalog declaration"));

        assert_eq!(
            error.to_string(),
            "Invalid catalog: invalid catalog declaration"
        );
    }

    /// Engine release `id` with one Linux NVIDIA artifact named after it, so releases never share
    /// an artifact id, and the shared parameters beside a cache. The candidate is the newest; the
    /// others share one date.
    fn fixture_release(id: &str) -> EngineRelease {
        let architecture = if id == "linux" { "amd64" } else { "arm64" };
        let released_on = if id == "candidate" {
            "2026-11-20"
        } else {
            "2026-11-01"
        };
        dotcore_proto::yaml::from_str(&format!(
            r#"engineReleaseId: "{id}"
engineKind: "ENGINE_KIND_LLAMA_CPP"
version: "{id}-version"
releasedOn: "{released_on}"
parameterSchema:
  contextBehavior:
    shared:
      aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_UNUSED"
      whenFull: "CONTEXT_POOL_FULL_ACTIVE_REQUESTS_FAIL"
  parameters:
    - parameterId: "total-context"
      displayName: "Total context"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger: {{ minimum: "512", maximum: "131072", unit: "tokens" }}
      summary: "Summary."
    - parameterId: "context-per-request"
      displayName: "Context per request"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger: {{ minimum: "512", maximum: "131072", unit: "tokens", defaultValue: "8192" }}
      summary: "Summary."
    - parameterId: "parallel-requests"
      displayName: "Parallel requests"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      unsignedInteger: {{ minimum: "1", maximum: "64", unit: "requests", defaultValue: "4" }}
      summary: "Summary."
    - parameterId: "cache-mib"
      displayName: "Cache"
      visibility: "PARAMETER_VISIBILITY_HIDDEN"
      unsignedInteger: {{ minimum: "0", maximum: "65536", unit: "MiB" }}
      summary: "Summary."
artifacts:
  - artifactId: "{id}-artifact"
    oci:
      repository:
        registry:
          host: "example.invalid"
        name: "fixture/engine"
      digest:
        algorithm: "sha256"
        encoded: "1111111111111111111111111111111111111111111111111111111111111111"
    selectors:
      - platform: {{ operatingSystem: "linux", architecture: "{architecture}" }}
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
"#
        ))
        .expect("synthetic engine release")
    }

    /// Engine line `fixture-line` whose default is release `linux`, pinning `pinned`.
    fn fixture_line(pinned: &[&str]) -> dotcore_proto::dotcore::catalog::v1::EngineLine {
        dotcore_proto::dotcore::catalog::v1::EngineLine {
            engine_line_id: "fixture-line".to_owned(),
            default: "linux".to_owned(),
            pinned: pinned.iter().map(|&release| release.to_owned()).collect(),
            ..Default::default()
        }
    }

    /// Model whose one configuration runs engine line `fixture-line`, pinned to `pin` when given.
    fn line_model(pin: Option<&str>) -> dotcore_proto::dotcore::catalog::v1::Model {
        let mut model: dotcore_proto::dotcore::catalog::v1::Model = dotcore_proto::yaml::from_str(
            r#"modelId: "fixture-model"
displayName: "Fixture model"
version: "fixture"
maximumContextTokens: 262144
artifacts:
  - artifactId: "weights"
    weightQuantization: "FIXTURE"
    source:
      repository: "fixture/model"
      revision: "1111111111111111111111111111111111111111"
      file:
        path: "weights.gguf"
        provenanceDigest: "2222222222222222222222222222222222222222222222222222222222222222"
configurations:
  - configurationId: "local"
    engineLineId: "fixture-line"
    artifactBindings:
      - bindingId: "default"
        modelArtifactId: "weights"
    hardwareSupport:
      - hardwareClassId: "nvidia"
    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp:
        fixedSettings:
          gpuLayers: 1
    executionCapabilities:
      supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"]
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
profiles:
  - profileId: "balanced"
    configurationIds: ["local"]
    defaultModelArtifactBindingId: "default"
    engineParameterDefaults:
      values:
        - parameterId: "cache-mib"
          unsignedInteger: "0"
"#,
        )
        .expect("synthetic model");
        model.configurations[0].pinned_engine_release_id = pin.map(str::to_owned);
        model
    }

    /// Loads the sizing fixture model on the sizing engine, accepting every engine
    /// declaration.
    fn shared_parameter_catalog(
        sizing: &str,
        support_sizing: &str,
        profile_defaults: &str,
    ) -> Result<Catalog, CatalogError> {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        write_sizing_model_with(&root, sizing, support_sizing, profile_defaults);
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
    }

    fn unsigned_values(values: &[(&str, u64)]) -> ParameterValues {
        ParameterValues {
            values: values
                .iter()
                .map(|(parameter_id, value)| ParameterValue {
                    parameter_id: (*parameter_id).to_owned(),
                    value: Some(Value::UnsignedInteger(*value)),
                })
                .collect(),
        }
    }

    /// A builder with release `linux` and the `pinned` releases, all in engine line
    /// `fixture-line` whose default is `linux`.
    fn builder_with_engines(pinned: &[&str]) -> CatalogBuilder {
        std::iter::once(&"linux").chain(pinned).fold(
            CatalogBuilder::new()
                .engine_validator(&ACCEPT_ENGINE_DECLARATIONS)
                .engine_line("engine-lines/fixture.yaml", fixture_line(pinned)),
            |builder, id| builder.engine_release(format!("engine/{id}"), fixture_release(id)),
        )
    }

    /// Engine line `fixture-line` with default `linux`, candidate `candidate`, release `second`
    /// pinned by model `pinned-model` and release `retired` retired; engine line `other-line` holds
    /// release `other`. Model `fixture-model` runs the line unpinned.
    fn override_fixture_catalog() -> Catalog {
        override_fixture_catalog_with(&ACCEPT_ENGINE_DECLARATIONS)
    }

    /// [`override_fixture_catalog`] validated by `engine_validator`.
    fn override_fixture_catalog_with(
        engine_validator: &'static dyn EngineDeclarationValidator,
    ) -> Catalog {
        let mut line = fixture_line(&["second"]);
        line.candidate = Some("candidate".to_owned());
        line.retired = vec!["retired".to_owned()];
        let mut pinned = line_model(Some("second"));
        pinned.model_id = "pinned-model".to_owned();
        ["linux", "candidate", "second", "other"]
            .into_iter()
            .fold(
                CatalogBuilder::new()
                    .engine_validator(engine_validator)
                    .engine_line("engine-lines/fixture.yaml", line)
                    .engine_line(
                        "engine-lines/other.yaml",
                        dotcore_proto::dotcore::catalog::v1::EngineLine {
                            engine_line_id: "other-line".to_owned(),
                            default: "other".to_owned(),
                            ..Default::default()
                        },
                    ),
                |builder, id| builder.engine_release(format!("engine/{id}"), fixture_release(id)),
            )
            .hardware_class(
                "hardware-classes/nvidia.yaml",
                super::test_support::vendor_hardware_class("nvidia"),
            )
            .model("models/default.yaml", line_model(None))
            .model("models/pinned.yaml", pinned)
            .build()
            .expect("lines with a candidate, a pinned and a retired release")
    }

    /// A line with default `linux`, a candidate and pinned releases `second` and `third`, run by
    /// `fixture-model` unpinned, `pinned-model` pinned on `second` and `third-model` pinned on
    /// `third`; the first two are deprecated when `deprecated` is set.
    fn deprecation_fixture_catalog(deprecated: bool) -> Catalog {
        let mut line = fixture_line(&["second", "third"]);
        line.candidate = Some("candidate".to_owned());
        line.retired = vec!["retired".to_owned()];
        let model = |model_id: &str, pin: Option<&str>, deprecated: bool| {
            let mut model = line_model(pin);
            model.model_id = model_id.to_owned();
            model.deprecated = deprecated;
            model
        };
        ["linux", "candidate", "second", "third"]
            .into_iter()
            .fold(
                CatalogBuilder::new()
                    .engine_validator(&ACCEPT_ENGINE_DECLARATIONS)
                    .engine_line("engine-lines/fixture.yaml", line),
                |builder, id| builder.engine_release(format!("engine/{id}"), fixture_release(id)),
            )
            .hardware_class(
                "hardware-classes/nvidia.yaml",
                super::test_support::vendor_hardware_class("nvidia"),
            )
            .model(
                "models/default.yaml",
                model("fixture-model", None, deprecated),
            )
            .model(
                "models/pinned.yaml",
                model("pinned-model", Some("second"), deprecated),
            )
            .model(
                "models/third.yaml",
                model("third-model", Some("third"), false),
            )
            .build()
            .expect("a line with a candidate and two pinned releases")
    }

    /// Builds the resolved snapshot fields sizing evaluation reads for the fixture model's
    /// `local` configuration on one hardware class, without auxiliary artifacts or options.
    fn resolved_fixture_snapshot(
        model_artifact_id: &str,
        hardware_class_id: &str,
        engine_parameter_values: ParameterValues,
    ) -> ResolvedLocalModelDeploymentSnapshot {
        ResolvedLocalModelDeploymentSnapshot {
            model_id: "fixture-model".to_owned(),
            configuration_id: "local".to_owned(),
            hardware_support: Some(dotcore_proto::dotcore::model::v1::ResolvedHardwareSupport {
                hardware_class_id: hardware_class_id.to_owned(),
                ..Default::default()
            }),
            model_artifact: Some(dotcore_proto::dotcore::catalog::v1::ModelArtifact {
                artifact_id: model_artifact_id.to_owned(),
                ..Default::default()
            }),
            engine_parameter_values: Some(engine_parameter_values),
            ..Default::default()
        }
    }

    /// Loads the sizing fixture model with the given hardware support entries and extra hardware
    /// classes, and returns the load error.
    fn support_errors(hardware_support: &str, extra_classes: &[(&str, &str)]) -> String {
        let root = temporary_catalog_root();
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        for (file_name, selector) in extra_classes {
            write_hardware_class(&root, file_name, selector);
        }
        write_support_model(&root, hardware_support);
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect_err("invalid hardware support must reject")
        .to_string()
    }

    /// Writes the unsized fixture model with its hardware support entries replaced.
    fn write_support_model(root: &std::path::Path, hardware_support: &str) {
        write_sizing_model(root, "");
        let path = root.join("models/fixture.yaml");
        let model = fs::read_to_string(&path).expect("fixture model");
        fs::write(
            &path,
            model.replace(
                "    hardwareSupport:\n      - hardwareClassId: \"nvidia\"\n",
                &format!("    hardwareSupport:\n{hardware_support}"),
            ),
        )
        .expect("fixture model with hardware support");
    }

    /// Writes one extra hardware class file whose id is `nvidia` for a `copy` file and the file
    /// name otherwise.
    fn write_hardware_class(root: &std::path::Path, file_name: &str, selector: &str) {
        let id = if file_name == "copy" {
            "nvidia"
        } else {
            file_name
        };
        fs::write(
            root.join(format!("hardware-classes/{file_name}.yaml")),
            format!("hardwareClassId: \"{id}\"\ndisplayName: \"{id}\"\n{selector}"),
        )
        .expect("hardware class fixture");
    }

    fn write_model(
        root: &std::path::Path,
        name: &str,
        model: &dotcore_proto::dotcore::catalog::v1::Model,
    ) {
        fs::write(
            root.join("models").join(name),
            serde_yaml_ng::to_string(model).expect("Model YAML"),
        )
        .expect("write model");
    }

    fn write_application(
        root: &std::path::Path,
        name: &str,
        application: &dotcore_proto::dotcore::catalog::v1::Application,
    ) {
        fs::write(
            root.join("applications").join(name),
            dotcore_proto::yaml::to_string(application).expect("Application YAML"),
        )
        .expect("Application fixture");
    }
    /// Loads the sizing fixture with `mark` as its class evidence mark and returns the mark's date,
    /// or the load error.
    fn load_mark_date(mark: &str) -> Result<Option<String>, String> {
        let root = temporary_catalog_root().join("mark-date");
        create_empty_catalog_source(&root);
        write_sizing_engine(&root);
        write_sizing_model_with(
            &root,
            RECOMMENDED_MODEL_SIZING,
            &format!("        evidence: {mark}\n{UNPARAMETERIZED_BINDING_SIZING}"),
            &format!("      values:\n{SIZING_ENGINE_CACHE_DEFAULT}"),
        );
        let loaded = Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            &ACCEPT_ENGINE_DECLARATIONS,
        )
        .map(|catalog| {
            catalog
                .sizing_record("fixture-model", "local", "nvidia", "sized")
                .map(|record| record.date.to_owned())
        })
        .map_err(|error| error.to_string());
        fs::remove_dir_all(root).expect("Catalog fixture cleanup");
        loaded
    }
}
