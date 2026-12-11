//! Model planning: turns an operator's catalog selection into the deployment a preview shows or a
//! creation accepts, without changing any state.
//!
//! The planner holds only the catalog. Every call takes the planning inputs gathered for it (the
//! site's declarations and targets, what the targets were observed to have, and what each node's
//! memory already holds), so the same inputs always give the same answer.

use std::sync::Arc;

use dotcore_catalog::{Catalog, CatalogModelId};
use dotcore_proto::dotcore::{
    catalog::v1::{ModelParallelShape, UseCase},
    deployment::v1::ExactPlacement,
    model::v1::{
        EstimateLocalModelResourcesResponse, ListCatalogSupportResponse,
        ListModelProfileCompatibilityResponse, ListModelRecommendationsResponse,
        LocalModelDeploymentConfiguration, ModelDeployment, ModelDeploymentDeclaration,
        ModelDeploymentDesiredState, ModelDeploymentLifecycleTransition, ModelDeploymentSnapshot,
        ModelRecommendationFit, RecommendedModelProfile, RecommendedProfileTarget,
        ResolvedLocalModelDeploymentSnapshot, UseCaseModelRecommendations,
        model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
    },
    site::v1::{ExecutionTarget, execution_target},
};
use dotcore_site::{
    node::target_inventory::TargetCapabilityInventory, repository::ModelSiteSnapshot,
};

use super::{
    declaration_error::{ModelDeclarationRepositoryError, launch_resolution_error},
    recommendation::{RecommendationFit, UseCaseRecommendations, recommend_models},
    sizing_scenario::SizingScenario,
};
use crate::{
    SecretGenerator,
    capacity::NodeWorkloads,
    hardware::selection::{TargetCapabilitySelectionError, select_target_capabilities},
};

/// Resolves model selections against the catalog and the planning inputs of one read.
#[derive(Clone)]
pub(crate) struct ModelPlanner {
    catalog: Arc<Catalog>,
}

/// What one planning read sees: the site's model declarations and execution targets, the target
/// capabilities observed for it when there are any, this lane's deployments, and what the
/// workloads of each node hold of its memory.
pub(crate) struct PlanningInputs {
    pub(crate) site: ModelSiteSnapshot,
    pub(crate) inventory: Option<TargetCapabilityInventory>,
    pub(crate) deployments: Vec<ModelDeployment>,
    pub(crate) workloads: NodeWorkloads,
}

/// The target a resource estimate is evaluated on: its placement and the planning inputs that
/// observe it and hold what each node's memory already holds.
#[derive(Clone, Copy)]
pub(crate) struct EstimateTarget<'a> {
    pub(crate) placement: &'a ExactPlacement,
    pub(crate) inputs: &'a PlanningInputs,
}

impl ModelPlanner {
    pub(crate) fn new(catalog: Arc<Catalog>) -> Self {
        Self { catalog }
    }

    /// Evaluates advisory resources and derived engine parameter values for a local selection,
    /// per hardware class. On a target, its observed facts pick the one class, and the response
    /// previews the configuration on the target's memory beside what the workloads hold there;
    /// without one, every class the profile's configuration supports is evaluated. Custom
    /// arguments hide estimates and the preview's demand, since they may change the footprint,
    /// but derived values still apply to the launch.
    pub(crate) fn estimate(
        &self,
        model_id: &str,
        profile_id: &str,
        supplied: &LocalModelDeploymentConfiguration,
        target: Option<EstimateTarget<'_>>,
    ) -> Result<EstimateLocalModelResourcesResponse, ModelDeclarationRepositoryError> {
        let catalog_model_id = CatalogModelId(model_id.to_owned());
        validate_model_profile(
            &catalog_model_id,
            profile_id,
            self.catalog.profiles_for_model(&catalog_model_id),
        )?;
        let completed = crate::model::resolution::apply_profile_defaults(
            &self.catalog,
            &catalog_model_id,
            profile_id,
            supplied,
        )
        .map_err(launch_resolution_error)?;
        let Some(target) = target else {
            let estimates_apply = completed.custom_argument_tokens.is_empty();
            let resolved = crate::model::resolution::estimate_local_values_per_class(
                &self.catalog,
                &catalog_model_id,
                profile_id,
                &completed,
            )
            .map_err(launch_resolution_error)?;
            // Context values and their bounds don't depend on the hardware class.
            let answers = resolved
                .first()
                .map(|resolved| {
                    crate::model::sizing_scenario::context_answers(resolved, &Default::default())
                })
                .unwrap_or_default();
            return Ok(EstimateLocalModelResourcesResponse {
                hardware_class_estimates: resolved
                    .into_iter()
                    .map(|resolved| class_estimate(&self.catalog, resolved, estimates_apply))
                    .collect(),
                placement_preview: None,
                memory_parameter_fits: Vec::new(),
                total_context_bound: answers.total_context_bound,
                context_per_request_bound: answers.context_per_request_bound,
                derived_total_context_tokens: answers.derived_total_context_tokens,
                overcommit: answers.overcommit,
                memory_modes: None,
            });
        };

        let execution_target = placement_target(&target.inputs.site, target.placement)?;
        estimate_on_execution_target(
            &self.catalog,
            &catalog_model_id,
            profile_id,
            supplied,
            &completed,
            execution_target,
            observed_inventory(target.inputs, execution_target)?,
            &target.inputs.workloads,
        )
    }

    /// Resolves a local deployment on its exact placement as a creation would, beside the memory
    /// in use, but without needing free memory and with secret engine parameter values removed.
    pub(crate) fn preview(
        &self,
        inputs: &PlanningInputs,
        model_id: &str,
        profile_id: &str,
        placement: &ExactPlacement,
        configuration: &LocalModelDeploymentConfiguration,
    ) -> Result<ResolvedLocalModelDeploymentSnapshot, ModelDeclarationRepositoryError> {
        let deployment = self.resolve(
            inputs,
            model_id,
            profile_id,
            placement,
            configuration,
            ResolutionPurpose::Preview,
        )?;
        match deployment.snapshot.and_then(|snapshot| snapshot.source) {
            Some(ModelDeploymentSnapshotSource::Local(mut local)) => {
                crate::model::engine::resolved_launch::strip_secret_engine_parameter_values(
                    &mut local,
                );
                Ok(local)
            }
            Some(ModelDeploymentSnapshotSource::Upstream(_)) | None => {
                Err(ModelDeclarationRepositoryError::InvalidState(
                    "local preview resolved a non-local snapshot",
                ))
            }
        }
    }

    /// Resolves the declaration of a local deployment being created on its exact placement: its
    /// claim must fit in the memory the workloads leave, and once sized, `secrets` completes its
    /// missing secret engine parameter values. Identity, name and lifecycle are left for the
    /// acceptance to fill in.
    pub(crate) fn resolve_creation(
        &self,
        inputs: &PlanningInputs,
        model_id: &str,
        profile_id: &str,
        placement: &ExactPlacement,
        configuration: &LocalModelDeploymentConfiguration,
        secrets: &dyn SecretGenerator,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        self.resolve(
            inputs,
            model_id,
            profile_id,
            placement,
            configuration,
            ResolutionPurpose::Creation(secrets),
        )
    }

    /// Evaluates which catalog model profiles can run on which configured model execution targets
    /// against the observed capabilities and what the workloads hold of each node's memory,
    /// narrowed to one model and one target when given, and sizes each profile for `scenario`.
    /// Without observations every target is unknown.
    pub(crate) fn profile_compatibility(
        &self,
        inputs: &PlanningInputs,
        model_id: Option<&str>,
        target: Option<&ExactPlacement>,
        scenario: Option<&SizingScenario>,
    ) -> Result<ListModelProfileCompatibilityResponse, ModelDeclarationRepositoryError> {
        let models = self
            .catalog
            .list_model_releases()
            .into_iter()
            .filter(|model| model_id.is_none_or(|model_id| model.model_id == model_id))
            .collect::<Vec<_>>();
        if let Some(model_id) = model_id
            && models.is_empty()
        {
            return Err(ModelDeclarationRepositoryError::ModelNotFound(
                model_id.to_owned(),
            ));
        }
        let targets = match target {
            Some(placement) => {
                let target = placement_target(&inputs.site, placement)?;
                if !is_model_target(target) {
                    return Err(ModelDeclarationRepositoryError::NotModelExecutionTarget(
                        target.execution_target_id.clone(),
                    ));
                }
                vec![target.clone()]
            }
            None => model_targets(&inputs.site),
        };

        Ok(crate::model::compatibility::evaluate_profile_compatibility(
            &self.catalog,
            &models,
            &targets,
            scenario,
            inputs.inventory.as_ref(),
            &inputs.workloads,
        ))
    }

    /// Ranks the catalog's recommended model profiles for each of `use_cases` on the site's
    /// configured model execution targets against the observed capabilities and this lane's
    /// deployments, keeping only what can start now when `can_start_now` is set. Without
    /// observations nothing is recommended.
    pub(crate) fn recommendations(
        &self,
        inputs: &PlanningInputs,
        use_cases: &[UseCase],
        can_start_now: bool,
    ) -> ListModelRecommendationsResponse {
        let recommendations = recommend_models(
            &self.catalog,
            &model_targets(&inputs.site),
            inputs.inventory.as_ref(),
            &inputs.deployments,
            use_cases,
            can_start_now,
        );
        recommendations_response(recommendations)
    }

    /// How well the catalog supports each model configuration on each hardware class, in sizing
    /// work order, with its declared recommendation lists.
    pub(crate) fn catalog_support(&self) -> ListCatalogSupportResponse {
        self.catalog.list_catalog_support()
    }

    /// The snapshot an upstream deployment of the catalog's upstream model template takes.
    pub(crate) fn upstream_snapshot(
        &self,
        template_id: &str,
    ) -> Result<ModelDeploymentSnapshot, ModelDeclarationRepositoryError> {
        crate::model::resolution::resolve_upstream_snapshot(&self.catalog, template_id).ok_or_else(
            || {
                ModelDeclarationRepositoryError::UpstreamModelTemplateNotFound(
                    template_id.to_owned(),
                )
            },
        )
    }

    fn resolve(
        &self,
        inputs: &PlanningInputs,
        model_id: &str,
        profile_id: &str,
        placement: &ExactPlacement,
        configuration: &LocalModelDeploymentConfiguration,
        purpose: ResolutionPurpose<'_>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        let catalog_model_id = CatalogModelId(model_id.to_owned());
        validate_model_profile(
            &catalog_model_id,
            profile_id,
            self.catalog.profiles_for_model(&catalog_model_id),
        )?;
        let target = placement_target(&inputs.site, placement)?;
        let configuration = crate::model::resolution::apply_profile_defaults(
            &self.catalog,
            &catalog_model_id,
            profile_id,
            configuration,
        )
        .map_err(launch_resolution_error)?;
        let mut selected = select_target_capabilities(target, observed_inventory(inputs, target)?)
            .map_err(|error| ModelDeclarationRepositoryError::TargetCapability(Box::new(error)))?;
        if let Some(workloads) = inputs.workloads.get(&target.site_node_id) {
            selected.capacity = std::mem::take(&mut selected.capacity).with_workloads(workloads);
        }
        let local = crate::model::resolution::resolve_local_launch_on_selected_target(
            &self.catalog,
            &catalog_model_id,
            profile_id,
            &configuration,
            target,
            &selected,
            // The SiteNode named by the exact placement pins a local-development engine itself.
            None,
        )
        .and_then(|resolution| match purpose {
            ResolutionPurpose::Creation(secrets) => resolution
                .require_free_memory()?
                .generate_missing_secrets(secrets),
            ResolutionPurpose::Preview => Ok(resolution),
        })
        .and_then(|resolution| resolution.into_snapshot())
        .map_err(launch_resolution_error)?;
        if local.model_id != model_id || local.profile_id != profile_id {
            return Err(ModelDeclarationRepositoryError::InvalidState(
                "Catalog snapshot does not match the selected model profile",
            ));
        }
        Ok(ModelDeploymentDeclaration {
            model_deployment_id: next_deployment_id(&inputs.site.deployments),
            placement: Some(placement.clone()),
            model_deployment_name: String::new(),
            requested_parallel_shape: ModelParallelShape::One as i32,
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(ModelDeploymentSnapshotSource::Local(local)),
            }),
            desired_state: ModelDeploymentDesiredState::Present as i32,
            upstream_desired_configuration: None,
            lifecycle_generation: 0,
            lifecycle_transition: ModelDeploymentLifecycleTransition::Unspecified as i32,
            lifecycle_recovery_required: false,
            node_resolved_launch_identities: Vec::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn catalog(&self) -> &Arc<Catalog> {
        &self.catalog
    }
}

/// What a deployment declaration is resolved for.
enum ResolutionPurpose<'a> {
    /// A deployment being created, which launches and gets its missing secrets from the
    /// generator.
    Creation(&'a dyn SecretGenerator),

    /// A preview of one, which never launches.
    Preview,
}

/// Estimates a configuration, `completed` with its profile defaults from the operator's
/// `supplied` one, on one execution target as `inventory` observes it, beside what `workloads`
/// hold there: the class estimate, the placement preview, the largest fits and the context answers
/// of the resource estimate. Custom arguments hide estimates and fits, which they may change.
#[expect(
    clippy::too_many_arguments,
    reason = "one estimate reads the selection, both configurations and the target's observations"
)]
pub(crate) fn estimate_on_execution_target(
    catalog: &Catalog,
    catalog_model_id: &CatalogModelId,
    profile_id: &str,
    supplied: &LocalModelDeploymentConfiguration,
    completed: &LocalModelDeploymentConfiguration,
    execution_target: &ExecutionTarget,
    inventory: &TargetCapabilityInventory,
    workloads: &NodeWorkloads,
) -> Result<EstimateLocalModelResourcesResponse, ModelDeclarationRepositoryError> {
    let estimates_apply = completed.custom_argument_tokens.is_empty();
    let mut selected =
        crate::hardware::selection::select_target_capabilities(execution_target, inventory)
            .map_err(|error| ModelDeclarationRepositoryError::TargetCapability(Box::new(error)))?;
    if let Some(workloads) = workloads.get(&execution_target.site_node_id) {
        selected.capacity = std::mem::take(&mut selected.capacity).with_workloads(workloads);
    }
    let resolved = crate::model::resolution::estimate_local_values_on_target(
        catalog,
        catalog_model_id,
        profile_id,
        completed,
        &selected,
    )
    .map_err(launch_resolution_error)?;
    let observed_at = inventory
        .for_target(&execution_target.execution_target_id)
        .and_then(|capabilities| capabilities.accelerator_observed_at);
    let placement_preview = crate::model::placement_preview::placement_preview(
        &resolved,
        &selected,
        estimates_apply,
        observed_at,
    );
    let memory_modes = crate::model::resolution::memory_mode::memory_modes(completed, &resolved);
    let (memory_parameter_fits, largest) = if estimates_apply {
        let fits = crate::model::memory_parameter_fit::memory_parameter_fits(
            catalog, profile_id, supplied, completed, &resolved, &selected,
        );
        // The whole-pool claim doesn't follow the context values, so no context fits in it.
        let largest = if resolved.estimates_from_sizing() {
            crate::model::sizing_scenario::configuration_largest_contexts(
                catalog,
                catalog_model_id,
                profile_id,
                completed,
                &selected,
                resolved
                    .selection
                    .hardware_support
                    .hardware_requirements
                    .as_ref(),
            )
        } else {
            Default::default()
        };
        (fits, largest)
    } else {
        (Vec::new(), Default::default())
    };
    let answers = crate::model::sizing_scenario::context_answers(&resolved, &largest);
    Ok(EstimateLocalModelResourcesResponse {
        hardware_class_estimates: vec![class_estimate(catalog, resolved, estimates_apply)],
        placement_preview: Some(placement_preview),
        memory_parameter_fits,
        total_context_bound: answers.total_context_bound,
        context_per_request_bound: answers.context_per_request_bound,
        derived_total_context_tokens: answers.derived_total_context_tokens,
        overcommit: answers.overcommit,
        memory_modes: Some(memory_modes),
    })
}

/// The class estimate of `resolved`, with the engine releases its configuration can run on the
/// class and the one it resolves to.
fn class_estimate(
    catalog: &Catalog,
    resolved: crate::model::resolution::ResolvedLocalModelValues,
    estimates_apply: bool,
) -> dotcore_proto::dotcore::model::v1::HardwareClassResourceEstimate {
    let selection = &resolved.selection;
    let engine_release_choices = catalog.engine_release_choices(
        &selection.model.model_id,
        &selection.configuration.configuration_id,
        &selection.hardware_support.hardware_class.hardware_class_id,
        &selection.binding.binding_id,
    );
    let resolved_engine_release_id = catalog
        .configuration_engine_release_id(
            &selection.model.model_id,
            &selection.configuration.configuration_id,
        )
        .unwrap_or_default()
        .to_owned();
    dotcore_proto::dotcore::model::v1::HardwareClassResourceEstimate {
        engine_release_choices,
        resolved_engine_release_id,
        ..resolved.into_hardware_class_estimate(estimates_apply)
    }
}

/// The wire form of ranked recommendations, in the order the recommender ranked them.
fn recommendations_response(
    recommendations: Vec<UseCaseRecommendations>,
) -> ListModelRecommendationsResponse {
    ListModelRecommendationsResponse {
        use_cases: recommendations
            .into_iter()
            .map(|recommendations| UseCaseModelRecommendations {
                use_case: recommendations.use_case.into(),
                rows: recommendations
                    .rows
                    .into_iter()
                    .map(|row| RecommendedModelProfile {
                        model_id: row.model_id,
                        profile_id: row.profile_id,
                        context_tokens_per_request: row.context_tokens_per_request,
                        targets: row
                            .targets
                            .into_iter()
                            .map(|target| RecommendedProfileTarget {
                                target: Some(target.placement),
                                fit: match target.fit {
                                    RecommendationFit::FitsNow => ModelRecommendationFit::FitsNow,
                                    RecommendationFit::NeedsMemoryFreed => {
                                        ModelRecommendationFit::NeedsMemoryFreed
                                    }
                                    RecommendationFit::Unknown => ModelRecommendationFit::Unknown,
                                    RecommendationFit::Unreachable => {
                                        ModelRecommendationFit::Unreachable
                                    }
                                }
                                .into(),
                                model_deployment_id: target.model_deployment_id,
                                starting_total_context_tokens: target.starting_total_context_tokens,
                                starting_context_tokens_per_request: target
                                    .starting_context_tokens_per_request,
                                starting_overcommit: target
                                    .starting_overcommit
                                    .map(crate::model::engine::started_context::overcommit_message),
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn is_model_target(target: &ExecutionTarget) -> bool {
    matches!(
        target.runtime_binding,
        Some(execution_target::RuntimeBinding::ModelRuntime(_))
    )
}

/// The site's model execution targets.
fn model_targets(site: &ModelSiteSnapshot) -> Vec<ExecutionTarget> {
    site.execution_targets
        .iter()
        .filter(|target| is_model_target(target))
        .cloned()
        .collect()
}

/// The target capabilities `inputs` observed, which a read on `target` needs; without any, the
/// target has no observation.
fn observed_inventory<'a>(
    inputs: &'a PlanningInputs,
    target: &ExecutionTarget,
) -> Result<&'a TargetCapabilityInventory, ModelDeclarationRepositoryError> {
    inputs.inventory.as_ref().ok_or_else(|| {
        ModelDeclarationRepositoryError::TargetCapability(Box::new(
            TargetCapabilitySelectionError::MissingObservation {
                execution_target_id: target.execution_target_id.clone(),
            },
        ))
    })
}

/// Returns the execution target named by an exact placement when its SiteNode owns it.
pub(super) fn placement_target<'a>(
    site: &'a ModelSiteSnapshot,
    placement: &ExactPlacement,
) -> Result<&'a ExecutionTarget, ModelDeclarationRepositoryError> {
    site.execution_targets
        .iter()
        .find(|target| target.execution_target_id == placement.execution_target_id)
        .filter(|target| target.site_node_id == placement.site_node_id)
        .ok_or_else(|| {
            ModelDeclarationRepositoryError::ExecutionTargetNotFound(
                placement.execution_target_id.clone(),
            )
        })
}

pub(super) fn validate_model_profile(
    model_id: &CatalogModelId,
    profile_id: &str,
    profiles: Vec<dotcore_proto::dotcore::catalog::v1::ModelProfile>,
) -> Result<(), ModelDeclarationRepositoryError> {
    if profiles.is_empty() {
        return Err(ModelDeclarationRepositoryError::ModelNotFound(
            model_id.0.clone(),
        ));
    }
    if profiles
        .iter()
        .any(|profile| profile.profile_id == profile_id)
    {
        Ok(())
    } else {
        Err(ModelDeclarationRepositoryError::ModelProfileNotFound {
            model_id: model_id.0.clone(),
            profile_id: profile_id.to_owned(),
        })
    }
}

fn next_deployment_id(deployments: &[ModelDeploymentDeclaration]) -> String {
    for sequence in 1.. {
        let candidate = format!("deployment-{sequence}");
        if deployments
            .iter()
            .all(|deployment| deployment.model_deployment_id != candidate)
        {
            return candidate;
        }
    }
    unreachable!("unbounded deployment ID sequence must find an unused ID")
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, sync::Arc};

    use dotcore_catalog::{Catalog, CatalogModelId, OciArtifactPolicy};
    use dotcore_proto::dotcore::{
        catalog::v1::{
            ParameterValue, ParameterValues, parameter_value::Value as EngineParameterValueKind,
        },
        deployment::v1::ExactPlacement,
        model::{
            private::v1::{ModelAssignment, ModelDesiredViewSection},
            v1::{
                EstimateLocalModelResourcesResponse, HardwareClassResourceEstimate,
                LocalModelDeploymentConfiguration, MemoryParameterFit, ModelDeploymentDeclaration,
                ModelDeploymentLifecycleTransition, ScalarResourceEstimate,
                model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
            },
        },
    };
    use dotcore_site::{
        node::target_inventory::{
            NodeAcceleratorFacts, NodeAcceleratorObservation, RuntimePlatformObservation,
            TargetCapabilityInventory, TargetCapabilityReconciler,
        },
        repository::SiteRepository,
        view::fencing::NodeViewProjection,
    };
    use prost::Message;

    use super::validate_model_profile;
    use crate::model::{
        declaration_error::ModelDeclarationRepositoryError,
        domain::ModelDeploymentExposureIntent,
        test_support::{
            ObservedTarget, PlanningFixture, engine_values, fixture_catalog_with_upstream_template,
            fixture_target_capabilities, owner_state, test_directory, two_node_target_capabilities,
            unsigned_values, upstream_request,
        },
    };

    #[test]
    fn model_profile_validation_rejects_missing_model_or_profile() {
        let model_id = CatalogModelId("model-one".to_owned());
        assert!(matches!(
            validate_model_profile(&model_id, "profile-one", Vec::new()),
            Err(ModelDeclarationRepositoryError::ModelNotFound(id)) if id == "model-one"
        ));
        assert!(matches!(
            validate_model_profile(
                &model_id,
                "stale-profile",
                vec![dotcore_proto::dotcore::catalog::v1::ModelProfile {
                    profile_id: "profile-one".to_owned(),
                    ..Default::default()
                }],
            ),
            Err(ModelDeclarationRepositoryError::ModelProfileNotFound { model_id, profile_id })
                if model_id == "model-one" && profile_id == "stale-profile"
        ));
    }

    #[test]
    fn creation_never_generates_a_secret_of_a_parameter_the_configuration_excludes() {
        use crate::model::engine::test_support::strata::{
            API_KEY_GENERATED_LENGTH, API_KEY_PARAMETER_ID, CATALOG_MODEL,
        };

        let excluding_model = CATALOG_MODEL.replace(
            r#"excludedEngineParameterIds: ["expert-host-memory-mib"]"#,
            r#"excludedEngineParameterIds: ["expert-host-memory-mib", "api-key"]"#,
        );
        assert_ne!(
            excluding_model, CATALOG_MODEL,
            "the fixture excludes api-key"
        );
        let created = |model: &str| {
            let directory = test_directory();
            let site_path = strata_site(directory.path());
            let generator = Arc::new(CountingSecretGenerator::default());
            let planning = strata_planning_with(&site_path, model, generator.clone());
            let deployment = planning
                .create(
                    "fixture-strata-model",
                    "strata-q4",
                    &fixture_placement(),
                    &LocalModelDeploymentConfiguration::default(),
                    &ModelDeploymentExposureIntent::Hidden,
                    None,
                    &crate::capacity::NodeWorkloads::new(),
                )
                .expect("deployment");
            (generator.calls(), local_snapshot(&deployment))
        };

        // The same fixture without the exclusion generates the key, so the exclusion is what
        // keeps it out below.
        let (calls, included) = created(CATALOG_MODEL);
        assert_eq!(calls, 1);
        assert_eq!(
            secret_of(&included, API_KEY_PARAMETER_ID),
            Some(crate::test_support::sequential_secret(
                1,
                API_KEY_GENERATED_LENGTH as usize
            ))
        );

        let (calls, excluded) = created(&excluding_model);
        assert_eq!(calls, 0);
        let stored = excluded
            .engine_parameter_values
            .iter()
            .flat_map(|values| &values.values)
            .map(|value| value.parameter_id.as_str())
            .collect::<Vec<_>>();
        assert!(!stored.contains(&API_KEY_PARAMETER_ID), "{stored:?}");
    }

    #[test]
    fn creation_generates_a_missing_engine_secret_once_after_sizing_and_keeps_a_typed_one() {
        use crate::model::engine::test_support::strata::{
            API_KEY_GENERATED_LENGTH, API_KEY_PARAMETER_ID, EXPERT_VRAM_MIB_PARAMETER_ID,
        };

        let directory = test_directory();
        let site_path = strata_site(directory.path());
        let planning = strata_planning(
            &site_path,
            crate::model::engine::test_support::strata::CATALOG_MODEL,
        );
        let placement = fixture_placement();
        let configuration = LocalModelDeploymentConfiguration::default();
        let typed_key = "typed-api-key-0123456789";
        let typed = LocalModelDeploymentConfiguration {
            engine_parameter_values: Some(ParameterValues {
                values: vec![secret_value(API_KEY_PARAMETER_ID, typed_key)],
            }),
            ..Default::default()
        };

        // Advisory reads size and preview the launch without any secret value.
        let estimate = planning
            .estimate("fixture-strata-model", "strata-q4", &typed, None)
            .expect("estimate without a generated secret");
        assert_eq!(estimate.hardware_class_estimates.len(), 1);
        let preview = planning
            .preview(
                "fixture-strata-model",
                "strata-q4",
                &placement,
                &typed,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("preview without a secret value");
        assert_eq!(
            secret_of(&preview, API_KEY_PARAMETER_ID),
            None,
            "a preview withholds even a typed secret"
        );

        let ((generated, kept), records, output) =
            dotcore_domain::test_support::tracing::capture_records(|| {
                let load = |configuration| {
                    planning.create(
                        "fixture-strata-model",
                        "strata-q4",
                        &placement,
                        configuration,
                        &ModelDeploymentExposureIntent::Hidden,
                        None,
                        &crate::capacity::NodeWorkloads::new(),
                    )
                };
                (
                    load(&configuration).expect("deployment with a generated secret"),
                    load(&typed).expect("deployment with a typed secret"),
                )
            });

        // The previews and estimate drew nothing: the first generated value is the first call.
        let generated_local = local_snapshot(&generated);
        assert_eq!(
            secret_of(&generated_local, API_KEY_PARAMETER_ID),
            Some(crate::test_support::sequential_secret(
                1,
                API_KEY_GENERATED_LENGTH as usize
            ))
        );
        assert_eq!(
            generated_local
                .sizing
                .as_ref()
                .map(|sizing| sizing.derived_engine_parameter_ids.clone()),
            Some(vec![
                "context-per-request".to_owned(),
                EXPERT_VRAM_MIB_PARAMETER_ID.to_owned(),
                "total-context".to_owned(),
            ])
        );
        let kept_local = local_snapshot(&kept);
        assert_eq!(
            secret_of(&kept_local, API_KEY_PARAMETER_ID),
            Some(typed_key.to_owned())
        );
        assert_eq!(
            generated_local.desired_launch_plan, kept_local.desired_launch_plan,
            "the secret never reaches the launch plan"
        );
        assert_eq!(
            generated_local.desired_launch_plan,
            preview.desired_launch_plan
        );
        for secret in [typed_key, &crate::test_support::sequential_secret(1, 32)] {
            assert!(!output.contains(secret), "{output}");
            assert!(!format!("{records:?}").contains(secret), "{records:#?}");
        }

        // A relaunch reads the retained snapshot, which a reloaded site keeps as created.
        let reloaded =
            SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                .expect("reloaded site");
        let retained = reloaded
            .model_snapshot()
            .expect("reloaded deployments")
            .deployments;
        for created in [&generated, &kept] {
            let retained = retained
                .iter()
                .find(|deployment| deployment.model_deployment_id == created.model_deployment_id)
                .expect("retained deployment");
            assert_eq!(retained.snapshot, created.snapshot);
            crate::model::engine::resolved_launch::ResolvedModelLaunch::from_declaration(retained)
                .expect("relaunch from the retained snapshot");
        }
    }

    #[test]
    fn a_typed_engine_secret_is_checked_without_being_quoted() {
        use crate::model::engine::test_support::strata::API_KEY_PARAMETER_ID;

        let directory = test_directory();
        let site_path = strata_site(directory.path());
        let planning = strata_planning(
            &site_path,
            crate::model::engine::test_support::strata::CATALOG_MODEL,
        );

        for (value, reason) in [
            (
                "short-key",
                "it has fewer bytes than the minimum length of 16",
            ),
            (
                "unsafe\napi-key-0123456789",
                "it contains a control character",
            ),
        ] {
            let error = planning
                .create(
                    "fixture-strata-model",
                    "strata-q4",
                    &fixture_placement(),
                    &LocalModelDeploymentConfiguration {
                        engine_parameter_values: Some(ParameterValues {
                            values: vec![secret_value(API_KEY_PARAMETER_ID, value)],
                        }),
                        ..Default::default()
                    },
                    &ModelDeploymentExposureIntent::Hidden,
                    None,
                    &crate::capacity::NodeWorkloads::new(),
                )
                .expect_err("invalid typed secret")
                .to_string();

            assert_eq!(
                error,
                format!(
                    "invalid engine parameter values: profile \"strata-q4\" engine parameter \"api-key\" value is invalid: {reason}"
                )
            );
        }
    }

    #[test]
    fn the_snapshot_retains_the_profile_engine_parameter_defaults_and_visibility_overrides() {
        use dotcore_proto::dotcore::catalog::v1::{
            ParameterVisibility, ParameterVisibilityOverride,
        };

        let directory = test_directory();
        let site_path = strata_site(directory.path());
        let model = crate::model::engine::test_support::strata::CATALOG_MODEL.replace(
            "    engineParameterDefaults: {}\n",
            r#"    engineParameterDefaults:
      values:
        - { parameterId: "parallel-requests", unsignedInteger: "2" }
    engineParameterVisibilityOverrides:
      - { parameterId: "expert-vram-mib", visibility: "PARAMETER_VISIBILITY_HIDDEN" }
      - { parameterId: "api-key", visibility: "PARAMETER_VISIBILITY_BASIC" }
"#,
        );
        assert_ne!(
            model,
            crate::model::engine::test_support::strata::CATALOG_MODEL
        );
        let planning = strata_planning(&site_path, &model);

        let created = planning
            .create(
                "fixture-strata-model",
                "strata-q4",
                &fixture_placement(),
                &LocalModelDeploymentConfiguration::default(),
                &ModelDeploymentExposureIntent::Hidden,
                None,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("deployment");

        let local = local_snapshot(&created);
        assert_eq!(
            local.profile_engine_parameter_defaults,
            Some(ParameterValues {
                values: vec![unsigned_value("parallel-requests", 2),],
            })
        );
        assert_eq!(
            local.profile_engine_parameter_visibility_overrides,
            [
                ParameterVisibilityOverride {
                    parameter_id: "expert-vram-mib".to_owned(),
                    visibility: ParameterVisibility::Hidden as i32,
                },
                ParameterVisibilityOverride {
                    parameter_id: "api-key".to_owned(),
                    visibility: ParameterVisibility::Basic as i32,
                },
            ]
        );
    }

    #[test]
    fn tag_only_engine_is_created_unpinned_for_its_hosting_node_to_pin() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let planning = PlanningFixture::new(
            site,
            Arc::new(crate::test_support::tag_only_engine_catalog()),
            fixture_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );
        let configuration = crate::test_support::local_model_configuration();
        let placement = dotcore_proto::dotcore::deployment::v1::ExactPlacement {
            site_node_id: "fixture-node".to_owned(),
            execution_target_id: "fixture-target".to_owned(),
        };

        let preview = planning
            .preview(
                "fixture-model",
                "fixture-profile",
                &placement,
                &configuration,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("unpinned preview");
        let created = planning
            .create(
                "fixture-model",
                "fixture-profile",
                &placement,
                &configuration,
                &ModelDeploymentExposureIntent::Hidden,
                None,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("accepted unpinned deployment on the manager's node");

        let Some(ModelDeploymentSnapshotSource::Local(accepted)) =
            created.snapshot.and_then(|snapshot| snapshot.source)
        else {
            panic!("local snapshot");
        };
        assert_eq!(accepted, preview);
        let engine = accepted.engine_artifact.expect("engine artifact");
        assert_eq!(engine.launch_identity, "");
        assert_eq!(
            engine.preparation_policy,
            dotcore_proto::dotcore::deployment::v1::ArtifactPreparationPolicy::LocalDevelopment
                as i32
        );
    }

    #[test]
    fn development_source_engine_is_created_unpinned_on_a_remote_node_by_a_manager_without_nix() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/two-node-site");
        let linux_worker = "  siteNodeId: worker-node\n  displayName: Simulated models\n  platform: { operatingSystem: linux, architecture: amd64 }\n  acceleratorDeviceIds: [GPU-00000000-0000-0000-0000-000000005090]\n  modelRuntime:";
        let site_yaml = fs::read_to_string(fixture_root.join("site.yaml")).expect("two-node site");
        assert!(
            site_yaml.contains(linux_worker),
            "worker model target fixture"
        );
        fs::write(
            &site_path,
            site_yaml.replace(
                linux_worker,
                "  siteNodeId: worker-node\n  displayName: Simulated models\n  platform: { operatingSystem: darwin, architecture: arm64 }\n  acceleratorDeviceIds: [apple-gpu-0]\n  modelRuntime:",
            ),
        )
        .expect("darwin worker site");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated darwin worker site");
        let planning = PlanningFixture::new(
            site,
            Arc::new(development_source_darwin_catalog(directory.path())),
            TargetCapabilityReconciler::reconcile_now(
                [("worker-target", "worker-node")],
                [RuntimePlatformObservation::available(
                    "worker-target",
                    dotcore_domain::ExecutionPlatform::darwin_arm64(),
                )],
                [NodeAcceleratorObservation::available(
                    "worker-node",
                    NodeAcceleratorFacts::apple(),
                )
                .with_host_memory(34_190_917_632, 34_190_917_632)],
            ),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );
        let configuration = crate::test_support::local_model_configuration();
        let placement = dotcore_proto::dotcore::deployment::v1::ExactPlacement {
            site_node_id: "worker-node".to_owned(),
            execution_target_id: "worker-target".to_owned(),
        };

        let preview = planning
            .preview(
                "fixture-model",
                "fixture-profile",
                &placement,
                &configuration,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("unpinned preview");
        let created = planning
            .create(
                "fixture-model",
                "fixture-profile",
                &placement,
                &configuration,
                &ModelDeploymentExposureIntent::Hidden,
                None,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("accepted unpinned deployment on the worker node");

        let Some(ModelDeploymentSnapshotSource::Local(accepted)) =
            created.snapshot.and_then(|snapshot| snapshot.source)
        else {
            panic!("local snapshot");
        };
        assert_eq!(accepted, preview);
        assert!(created.node_resolved_launch_identities.is_empty());
        let engine = accepted.engine_artifact.expect("engine artifact");
        assert_eq!(
            (engine.preparation_policy, engine.launch_identity.as_str()),
            (
                dotcore_proto::dotcore::deployment::v1::ArtifactPreparationPolicy::DevelopmentSource
                    as i32,
                ""
            )
        );
        assert_eq!(
            engine.artifact.and_then(|artifact| artifact.kind),
            Some(
                dotcore_proto::dotcore::catalog::v1::engine_artifact::Kind::Nix(
                    dotcore_proto::dotcore::catalog::v1::NixArtifact {
                        flake: "self".to_owned(),
                        package: Some("engines.llama-cpp.native".to_owned()),
                        provides: Some(
                            dotcore_proto::dotcore::catalog::v1::nix_artifact::Provides::Executable(
                                "llama-server".to_owned()
                            )
                        ),
                        store_paths: Vec::new(),
                    }
                )
            )
        );
    }

    #[test]
    fn preview_is_pure_and_creation_reuses_the_exact_resolved_snapshot() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog = Arc::new(
            Catalog::load_with_policy(
                &fixture_root.join("catalog"),
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("fixture catalog"),
        );
        let planning = PlanningFixture::new(
            site.clone(),
            catalog.clone(),
            fixture_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );
        let mut configuration = crate::test_support::local_model_configuration();
        configuration.custom_argument_tokens = vec![
            "--port=9000".to_owned(),
            "--port".to_owned(),
            "8081".to_owned(),
            "  $(printf inert)  ".to_owned(),
        ];
        let before = site.snapshot().expect("Site before preview");

        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );
        let direct = crate::model::resolution::resolve_local_launch(
            catalog.as_ref(),
            &CatalogModelId("fixture-model".to_owned()),
            "fixture-profile",
            &configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("direct launch resolution");

        let preview = planning
            .preview(
                "fixture-model",
                "fixture-profile",
                &dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                    site_node_id: "fixture-node".to_owned(),
                    execution_target_id: "fixture-target".to_owned(),
                },
                &configuration,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("resolved preview");

        assert_eq!(site.snapshot().expect("Site after preview"), before);
        assert_eq!(preview, direct);
        assert_eq!(preview.encode_to_vec(), direct.encode_to_vec());
        assert_eq!(
            preview
                .desired_launch_plan
                .as_ref()
                .map(Message::encode_to_vec),
            direct
                .desired_launch_plan
                .as_ref()
                .map(Message::encode_to_vec),
        );
        assert_eq!(preview.configuration_id, "fixture-configuration");
        assert_eq!(preview.profile_id, "fixture-profile");
        let engine = preview
            .engine_artifact
            .as_ref()
            .expect("resolved engine artifact");
        let selected_engine = engine.artifact.as_ref().expect("selected engine artifact");
        assert_eq!(selected_engine.artifact_id, "fixture-linux");
        assert_eq!(selected_engine.selectors, []);
        assert_eq!(
            (
                engine.platform.clone(),
                engine.accelerator.as_str(),
                engine.minimum_nvidia_driver_major_version
            ),
            (
                Some(dotcore_domain::ExecutionPlatform::linux_amd64().to_oci_platform()),
                "nvidia",
                580
            )
        );
        assert_eq!(
            dotcore_domain::oci::engine_artifact_reference(selected_engine)
                .and_then(|reference| reference.digest.as_ref())
                .map(|digest| digest.encoded.as_str()),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            preview
                .model_artifact
                .as_ref()
                .map(|artifact| artifact.artifact_id.as_str()),
            Some("fixture-artifact")
        );
        assert_eq!(
            preview
                .desired_launch_plan
                .as_ref()
                .expect("desired plan")
                .format_version,
            4
        );
        assert_eq!(
            preview.custom_argument_tokens,
            ["--port=9000", "--port", "8081", "  $(printf inert)  ",]
        );
        assert_eq!(
            preview
                .desired_launch_plan
                .as_ref()
                .expect("desired plan")
                .arguments[18..]
                .iter()
                .map(|argument| argument.value.clone().expect("argument value"))
                .collect::<Vec<_>>(),
            [
                dotcore_proto::dotcore::model::v1::portable_model_launch_argument_token::Value::Literal("--port=9000".to_owned()),
                dotcore_proto::dotcore::model::v1::portable_model_launch_argument_token::Value::Literal("--port".to_owned()),
                dotcore_proto::dotcore::model::v1::portable_model_launch_argument_token::Value::Literal("8081".to_owned()),
                dotcore_proto::dotcore::model::v1::portable_model_launch_argument_token::Value::Literal("  $(printf inert)  ".to_owned()),
            ]
        );

        let created = planning
            .create(
                "fixture-model",
                "fixture-profile",
                &dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                    site_node_id: "fixture-node".to_owned(),
                    execution_target_id: "fixture-target".to_owned(),
                },
                &configuration,
                &ModelDeploymentExposureIntent::Hidden,
                Some("Preview parity"),
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("created deployment");
        assert_eq!(created.model_deployment_id, "fixture-model-e9dcf");
        assert_eq!(created.lifecycle_generation, 1);
        assert_eq!(
            created.lifecycle_transition,
            ModelDeploymentLifecycleTransition::Create as i32
        );
        let created_snapshot = match created.snapshot.expect("created snapshot").source {
            Some(ModelDeploymentSnapshotSource::Local(local)) => local,
            _ => panic!("created local snapshot"),
        };
        assert_eq!(created_snapshot, preview);
        assert_eq!(created.model_deployment_name, "Preview parity");
        let after = site.snapshot().expect("Site after creation");
        assert_eq!(
            after.model_deployments.len(),
            before.model_deployments.len() + 1
        );
        assert_eq!(
            after
                .deployment_identity_allocator
                .expect("persisted identity allocator")
                .next_sequence,
            2
        );
    }

    #[test]
    fn preview_and_creation_require_the_target_device_count_the_launch_uses() {
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        let simulated = "  acceleratorDeviceIds: [GPU-00000000-0000-0000-0000-000000005090]
  modelRuntime:
    simulatedRuntime:
      defaultScenario:
        readyDelayMillis: '2000'
        stopDelayMillis: '2000'
";
        let fixture = fs::read_to_string(fixture_root.join("site.yaml")).expect("site fixture");
        assert!(
            fixture.contains(simulated),
            "simulated model target fixture"
        );
        let placement = dotcore_proto::dotcore::deployment::v1::ExactPlacement {
            site_node_id: "fixture-node".to_owned(),
            execution_target_id: "fixture-target".to_owned(),
        };
        let configuration = crate::test_support::local_model_configuration();

        for (devices, device_count) in [
            ("[nvidia.com/gpu=0, nvidia.com/gpu=1]", Some(2)),
            ("[]", Some(0)),
            ("[nvidia.com/gpu=1]", None),
        ] {
            let directory = test_directory();
            let site_path = directory.path().join("site.yaml");
            let docker = format!(
                "  acceleratorDeviceIds: {devices}
  modelRuntime:
    dockerRuntime:
      acceleratorTransport: DOCKER_ACCELERATOR_TRANSPORT_CDI
"
            );
            fs::write(&site_path, fixture.replace(simulated, &docker)).expect("Docker site");
            let site =
                SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                    .expect("validated Docker site");
            let catalog = Arc::new(
                Catalog::load_with_policy(
                    &fixture_root.join("catalog"),
                    OciArtifactPolicy::Development,
                    crate::model::engine::declaration_validator(),
                )
                .expect("fixture catalog"),
            );
            let planning = PlanningFixture::new(
                site.clone(),
                catalog,
                fixture_target_capabilities(),
                owner_state(&site_path),
                crate::test_support::test_secret_generator(),
            );
            let before = site.snapshot().expect("site before");

            let preview = planning.preview(
                "fixture-model",
                "fixture-profile",
                &placement,
                &configuration,
                &crate::capacity::NodeWorkloads::new(),
            );
            let Some(device_count) = device_count else {
                preview.expect("one-device preview");
                continue;
            };
            let created = planning
                .create(
                    "fixture-model",
                    "fixture-profile",
                    &placement,
                    &configuration,
                    &ModelDeploymentExposureIntent::Hidden,
                    None,
                    &crate::capacity::NodeWorkloads::new(),
                )
                .expect_err("mismatched creation");

            for error in [preview.expect_err("mismatched preview"), created] {
                assert!(
                    matches!(
                        error,
                        ModelDeclarationRepositoryError::TargetIncompatible(_)
                    ),
                    "{error:?}"
                );
                assert_eq!(
                    error.to_string(),
                    format!(
                        "execution target \"fixture-target\" has {device_count} accelerator devices, but the profile's launch uses 1"
                    )
                );
            }
            assert_eq!(
                site.snapshot().expect("site after").model_deployments,
                before.model_deployments
            );
        }
    }

    #[test]
    fn profile_compatibility_narrows_to_model_targets_and_rejects_unknown_selections() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog = Arc::new(
            Catalog::load_with_policy(
                &fixture_root.join("catalog"),
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("fixture catalog"),
        );
        let planning = PlanningFixture::new(
            site,
            catalog,
            TargetCapabilityInventory::empty_now(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );
        let inventory = fixture_target_capabilities();
        let model_target = dotcore_proto::dotcore::deployment::v1::ExactPlacement {
            site_node_id: "fixture-node".to_owned(),
            execution_target_id: "fixture-target".to_owned(),
        };
        let read = |model_id: Option<&str>, target: Option<&ExactPlacement>| {
            planning.profile_compatibility(
                model_id,
                target,
                None,
                Some(&inventory),
                &Default::default(),
            )
        };
        let summary =
            |response: dotcore_proto::dotcore::model::v1::ListModelProfileCompatibilityResponse| {
                (
                    response
                        .targets
                        .into_iter()
                        .map(|target| (target.target, target.status))
                        .collect::<Vec<_>>(),
                    response
                        .entries
                        .into_iter()
                        .map(|entry| (entry.model_id, entry.profile_id, entry.status))
                        .collect::<Vec<_>>(),
                )
            };
        let runs = dotcore_proto::dotcore::model::v1::ModelCompatibilityStatus::Runs as i32;
        let expected = (
            vec![(Some(model_target.clone()), runs)],
            vec![(
                "fixture-model".to_owned(),
                "fixture-profile".to_owned(),
                runs,
            )],
        );

        assert_eq!(summary(read(None, None).expect("whole site")), expected);
        assert_eq!(
            summary(read(Some("fixture-model"), Some(&model_target)).expect("narrowed read")),
            expected
        );
        assert!(matches!(
            read(Some("missing-model"), None),
            Err(ModelDeclarationRepositoryError::ModelNotFound(model_id)) if model_id == "missing-model"
        ));
        assert!(matches!(
            read(
                None,
                Some(&ExactPlacement {
                    site_node_id: "fixture-node".to_owned(),
                    execution_target_id: "missing-target".to_owned(),
                })
            ),
            Err(ModelDeclarationRepositoryError::ExecutionTargetNotFound(target_id)) if target_id == "missing-target"
        ));
        assert!(matches!(
            read(
                None,
                Some(&ExactPlacement {
                    site_node_id: "fixture-node".to_owned(),
                    execution_target_id: "fixture-application-target".to_owned(),
                })
            ),
            Err(ModelDeclarationRepositoryError::NotModelExecutionTarget(target_id)) if target_id == "fixture-application-target"
        ));
    }

    #[test]
    fn profile_compatibility_of_a_site_without_model_targets_has_only_profile_sizing() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/docker-apps-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("application site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated application site");
        let catalog = Arc::new(
            Catalog::load_with_policy(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site/catalog"),
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("fixture catalog"),
        );
        let planning = PlanningFixture::new(
            site,
            catalog,
            TargetCapabilityInventory::empty_now(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );

        assert_eq!(
            planning
                .profile_compatibility(None, None, None, None, &Default::default())
                .expect("empty site"),
            dotcore_proto::dotcore::model::v1::ListModelProfileCompatibilityResponse {
                targets: Vec::new(),
                entries: Vec::new(),
                profiles: vec![dotcore_proto::dotcore::model::v1::ModelProfileSizing {
                    model_id: "fixture-model".to_owned(),
                    profile_id: "fixture-profile".to_owned(),
                    engine_parameter_values: Some(resolved_values(profile_default_values())),
                    derived_total_context_tokens: Some(32_768),
                    total_context_bound: Some(dotcore_proto::dotcore::model::v1::ContextBound {
                        tokens: 32_768,
                        reason: dotcore_proto::dotcore::model::v1::ContextBoundReason::EngineCannotUseMore
                            as i32,
                    }),
                    hardware_class_estimates: vec![
                        dotcore_proto::dotcore::model::v1::HardwareClassResourceEstimate {
                            hardware_class_id: "fixture-nvidia".to_owned(),
                            estimates: Vec::new(),
                            derived_engine_parameter_values: Some(default_context_values()),
                            launch_rejection: None,
                            sizing_status: crate::model::engine::test_support::not_sized(),
                            engine_release_choices: Vec::new(),
                            resolved_engine_release_id: String::new(),
                        }
                    ],
                    unsupported_reason: 0,
                    unsupported_hardware_class_ids: Vec::new(),
                    engine_release_id: "fixture-engine".to_owned(),
                }],
            }
        );
    }

    #[test]
    fn remote_node_target_is_accepted_from_exact_retained_capabilities() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/two-node-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("two-node site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated two-node site");
        let catalog = Arc::new(fixture_catalog_with_upstream_template());
        let planning = PlanningFixture::new(
            site.clone(),
            catalog,
            two_node_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );
        let required_secret = "synthetic-required-launch-secret";
        let configuration = dotcore_proto::dotcore::model::v1::LocalModelDeploymentConfiguration {
            model_artifact_binding_id: "fixture-artifact".to_owned(),
            engine_parameter_values: Some(engine_values(30_000)),
            custom_argument_tokens: vec![
                "--synthetic-secret".to_owned(),
                required_secret.to_owned(),
            ],
            option_overrides: Vec::new(),
            memory_mode: None,
            engine_release_id: String::new(),
        };

        let declaration = planning
            .create(
                "fixture-model",
                "fixture-profile",
                &dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                    site_node_id: "worker-node".to_owned(),
                    execution_target_id: "worker-target".to_owned(),
                },
                &configuration,
                &ModelDeploymentExposureIntent::Hidden,
                Some("Remote fixture"),
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("remote node admission");

        assert_eq!(
            declaration.placement,
            Some(dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                site_node_id: "worker-node".to_owned(),
                execution_target_id: "worker-target".to_owned(),
            })
        );
        let accepted = site.snapshot().expect("accepted site");
        assert_eq!(
            accepted.model_deployments.as_slice(),
            std::slice::from_ref(&declaration)
        );

        let other_node_secret = "other-node-only-secret";
        let mut other_configuration = configuration;
        other_configuration.custom_argument_tokens = vec![other_node_secret.to_owned()];
        planning
            .create(
                "fixture-model",
                "fixture-profile",
                &dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                    site_node_id: "manager-node".to_owned(),
                    execution_target_id: "manager-target".to_owned(),
                },
                &other_configuration,
                &ModelDeploymentExposureIntent::Hidden,
                Some("Other node fixture"),
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("other-node admission");
        let upstream_secret = "unrelated-upstream-api-secret";
        let mut upstream = upstream_request("unrelated.example");
        upstream
            .desired_configuration
            .as_mut()
            .expect("upstream configuration")
            .api_key = upstream_secret.to_owned();
        planning
            .create_upstream(&upstream, &ModelDeploymentExposureIntent::Hidden, None)
            .expect("unrelated upstream admission");
        let authoritative = site.snapshot().expect("authoritative site");
        let authoritative_bytes = authoritative.encode_to_vec();
        assert!(
            authoritative_bytes
                .windows(other_node_secret.len())
                .any(|window| window == other_node_secret.as_bytes())
        );
        assert!(
            authoritative_bytes
                .windows(upstream_secret.len())
                .any(|window| window == upstream_secret.as_bytes())
        );
        assert!(authoritative.model_deployments.iter().any(|candidate| {
            candidate
                .upstream_desired_configuration
                .as_ref()
                .is_some_and(|configuration| configuration.api_key == upstream_secret)
        }));

        let projection = NodeViewProjection::for_site_node(&authoritative, "worker-node")
            .expect("node desired view projection");
        assert_eq!(
            projection.model_deployments(),
            std::slice::from_ref(&declaration)
        );
        let encoded = ModelDesiredViewSection {
            assignments: projection
                .model_deployments()
                .iter()
                .cloned()
                .map(|declaration| ModelAssignment {
                    declaration: Some(declaration),
                })
                .collect(),
        }
        .encode_to_vec();
        assert!(
            encoded
                .windows(required_secret.len())
                .any(|window| window == required_secret.as_bytes())
        );
        assert!(
            !encoded
                .windows(other_node_secret.len())
                .any(|window| { window == other_node_secret.as_bytes() })
        );
        assert!(
            !encoded
                .windows(upstream_secret.len())
                .any(|window| { window == upstream_secret.as_bytes() })
        );
        let decoded =
            ModelDesiredViewSection::decode(encoded.as_slice()).expect("node desired view codec");
        assert_eq!(decoded.assignments.len(), 1);
        assert_eq!(decoded.assignments[0].declaration, Some(declaration));
    }

    #[test]
    fn failed_model_creation_consumes_reserved_identity_across_restart() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog = Arc::new(
            Catalog::load_with_policy(
                &fixture_root.join("catalog"),
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("fixture catalog"),
        );
        let planning = PlanningFixture::new(
            site.clone(),
            catalog,
            fixture_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );

        assert!(matches!(
            planning.create(
                "missing-model",
                "missing-profile",
                &dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                    site_node_id: "fixture-node".to_owned(),
                    execution_target_id: "fixture-target".to_owned(),
                },
                &crate::test_support::local_model_configuration(),
                &ModelDeploymentExposureIntent::Hidden,
                None,
                &crate::capacity::NodeWorkloads::new()
            ),
            Err(ModelDeclarationRepositoryError::ModelNotFound(_))
        ));
        assert!(
            site.snapshot()
                .expect("Site after failed creation")
                .model_deployments
                .is_empty()
        );
        drop(planning);
        drop(site);

        let restarted =
            SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                .expect("Site after restart");
        assert_eq!(
            restarted
                .reserve_deployment_id(&["fixture-model"])
                .expect("next durable reservation"),
            "fixture-model-m3ggc"
        );
    }

    #[test]
    fn estimates_answer_each_context_bound_with_its_reason_the_derived_total_and_overcommit() {
        use dotcore_proto::dotcore::model::v1::{
            ContextBound, ContextBoundReason, ContextOvercommitConsequence,
        };

        let directory = test_directory();
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        let site_path = directory.path().join("site.yaml");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let lifecycle = owner_state(&site_path);
        let catalog_root = write_sizing_catalog(directory.path(), &fixture_root);
        let planning = |catalog_root: &Path| {
            PlanningFixture::new(
                site.clone(),
                Arc::new(
                    Catalog::load_with_policy(
                        catalog_root,
                        OciArtifactPolicy::Development,
                        crate::model::engine::declaration_validator(),
                    )
                    .expect("sizing catalog"),
                ),
                fixture_target_capabilities(),
                lifecycle.clone(),
                crate::test_support::test_secret_generator(),
            )
        };
        let estimate = |planning: &PlanningFixture, values: &[(&str, u64)]| {
            let mut configuration = crate::test_support::local_model_configuration();
            configuration.engine_parameter_values = Some(unsigned_values(values));
            planning
                .estimate("fixture-model", "fixture-profile", &configuration, None)
                .expect("resource estimates")
        };
        let bound = |tokens, reason: ContextBoundReason| {
            Some(ContextBound {
                tokens,
                reason: reason as i32,
            })
        };
        let consequence = |response: &EstimateLocalModelResourcesResponse| {
            response
                .overcommit
                .as_ref()
                .map(|overcommit| overcommit.consequence())
        };

        // The fixture's pool leaves a total above the derived total unused and fails active
        // requests when full. With the total following, it is the derived total.
        let shared = planning(&catalog_root);
        let following = estimate(
            &shared,
            &[
                ("context-per-request", 8192),
                ("parallel-requests", 4),
                ("prompt-cache-memory-mib", 0),
            ],
        );
        assert_eq!(
            (
                following.total_context_bound,
                following.context_per_request_bound,
                following.derived_total_context_tokens,
                consequence(&following),
            ),
            (
                bound(32_768, ContextBoundReason::EngineCannotUseMore),
                bound(262_144, ContextBoundReason::ModelMaximum),
                Some(32_768),
                None,
            )
        );
        // A total the operator sets doesn't bound the context per request, since a larger one
        // raises it, and below the derived total it is overcommitted.
        let set = estimate(
            &shared,
            &[
                ("total-context", 16_384),
                ("context-per-request", 8192),
                ("parallel-requests", 4),
                ("prompt-cache-memory-mib", 0),
            ],
        );
        assert_eq!(
            (
                set.context_per_request_bound,
                set.derived_total_context_tokens,
                consequence(&set),
                set.hardware_class_estimates[0].launch_rejection.clone(),
            ),
            (
                bound(262_144, ContextBoundReason::ModelMaximum),
                Some(32_768),
                Some(ContextOvercommitConsequence::ActiveRequestsFail),
                None,
            )
        );

        // A canary behavior no llama.cpp engine declares: a pool that keeps prefixes above the
        // derived total and whose host cache swaps requests to host memory while it is above 0.
        let engine = catalog_root.join("engines/fixture.yaml");
        let canary = fs::read_to_string(&engine)
            .expect("engine fixture")
            .replace(
                "      aboveDerivedTotal: \"CONTEXT_ABOVE_DERIVED_TOTAL_UNUSED\"\n      whenFull: \"CONTEXT_POOL_FULL_ACTIVE_REQUESTS_FAIL\"\n",
                "      aboveDerivedTotal: \"CONTEXT_ABOVE_DERIVED_TOTAL_KEEPS_PREFIXES\"\n      whenFull: \"CONTEXT_POOL_FULL_REQUESTS_RECOMPUTE\"\n      hostCache:\n        parameterId: \"prompt-cache-memory-mib\"\n        whenFull: \"CONTEXT_POOL_FULL_REQUESTS_SWAP_TO_HOST\"\n",
            );
        fs::write(&engine, canary).expect("canary engine");
        let canary = planning(&catalog_root);
        let overcommitted = |cache_mib| {
            consequence(&estimate(
                &canary,
                &[
                    ("total-context", 16_384),
                    ("context-per-request", 8192),
                    ("parallel-requests", 4),
                    ("prompt-cache-memory-mib", cache_mib),
                ],
            ))
        };
        assert_eq!(
            overcommitted(0),
            Some(ContextOvercommitConsequence::RequestsRecomputed)
        );
        assert_eq!(
            overcommitted(1024),
            Some(ContextOvercommitConsequence::RequestsSwapToHost)
        );
        let above = estimate(
            &canary,
            &[
                ("total-context", 40_000),
                ("context-per-request", 8192),
                ("parallel-requests", 4),
                ("prompt-cache-memory-mib", 0),
            ],
        );
        // Above the derived total the pool keeps prefixes, so only the engine's maximum bounds it.
        assert_eq!(
            (
                above.total_context_bound,
                consequence(&above),
                above.hardware_class_estimates[0].launch_rejection.clone(),
            ),
            (
                bound(16_777_216, ContextBoundReason::EngineMaximum),
                None,
                None
            )
        );
    }

    #[test]
    fn resource_estimation_is_pure_and_omits_missing_or_custom_argument_sizing() {
        let directory = test_directory();
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        let site_path = directory.path().join("site.yaml");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let lifecycle = owner_state(&site_path);
        let catalog_root = write_sizing_catalog(directory.path(), &fixture_root);
        let catalog = Arc::new(
            Catalog::load_with_policy(
                &catalog_root,
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("sizing catalog"),
        );
        let planning = PlanningFixture::new(
            site.clone(),
            catalog,
            fixture_target_capabilities(),
            lifecycle.clone(),
            crate::test_support::test_secret_generator(),
        );
        let before = site.snapshot().expect("Site before estimate");
        let mut configuration = crate::test_support::local_model_configuration();
        configuration.engine_parameter_values = Some(engine_values(4096));

        let response = planning
            .estimate("fixture-model", "fixture-profile", &configuration, None)
            .map(only_class)
            .expect("resource estimates");
        assert_eq!(
            response.derived_engine_parameter_values,
            Some(filled_context_per_request(4096))
        );
        assert_eq!(
            response.estimates,
            vec![
                ScalarResourceEstimate {
                    resource: "acceleratorMemory".to_owned(),
                    value: 12_388,
                    unit: "bytes".to_owned(),
                },
                ScalarResourceEstimate {
                    resource: "hostMemory".to_owned(),
                    value: 50,
                    unit: "bytes".to_owned(),
                },
            ]
        );
        assert_eq!(site.snapshot().expect("Site after estimate"), before);

        // Values a launch rejects keep their estimates, with the reason.
        let rejected = |total_context: u64, context_per_request: u64| {
            let mut configuration = configuration.clone();
            configuration.engine_parameter_values = Some(unsigned_values(&[
                ("total-context", total_context),
                ("context-per-request", context_per_request),
                ("prompt-cache-memory-mib", 0),
                ("parallel-requests", 4),
            ]));
            planning
                .estimate("fixture-model", "fixture-profile", &configuration, None)
                .map(only_class)
                .expect("estimates of rejected values")
        };
        let above_total = rejected(4096, 8192);
        assert_eq!(
            above_total.launch_rejection,
            Some(dotcore_proto::dotcore::model::v1::LaunchRejection {
                parameter_id: "context-per-request".to_owned(),
                reason: dotcore_proto::dotcore::model::v1::LaunchRejectionReason::AboveTotalContext
                    as i32,
                value: 8192,
                limit: 4096,
            })
        );
        assert_eq!(above_total.estimates[0].value, 12_388);
        let above_maximum = rejected(300_000, 300_000);
        assert_eq!(
            above_maximum.launch_rejection,
            Some(dotcore_proto::dotcore::model::v1::LaunchRejection {
                parameter_id: "context-per-request".to_owned(),
                reason: dotcore_proto::dotcore::model::v1::LaunchRejectionReason::AboveModelMaximum
                    as i32,
                value: 300_000,
                limit: 262_144,
            })
        );
        assert_eq!(above_maximum.estimates[0].resource, "acceleratorMemory");

        configuration.custom_argument_tokens = vec!["--override".to_owned()];
        assert_eq!(
            planning
                .estimate("fixture-model", "fixture-profile", &configuration, None)
                .map(only_class)
                .expect("custom arguments omit estimates")
                .estimates,
            Vec::new()
        );
        configuration.custom_argument_tokens.clear();
        configuration
            .engine_parameter_values
            .as_mut()
            .expect("parameter values")
            .values[0]
            .value = Some(EngineParameterValueKind::UnsignedInteger(5000));
        assert_eq!(
            planning
                .estimate("fixture-model", "fixture-profile", &configuration, None)
                .map(only_class)
                .expect("resource estimates")
                .estimates,
            vec![
                ScalarResourceEstimate {
                    resource: "acceleratorMemory".to_owned(),
                    value: 15_100,
                    unit: "bytes".to_owned(),
                },
                ScalarResourceEstimate {
                    resource: "hostMemory".to_owned(),
                    value: 50,
                    unit: "bytes".to_owned(),
                },
            ]
        );

        let catalog_without_sizing = Arc::new(
            Catalog::load_with_policy(
                &fixture_root.join("catalog"),
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("fixture catalog"),
        );
        let planning_without_sizing = PlanningFixture::new(
            site.clone(),
            catalog_without_sizing,
            fixture_target_capabilities(),
            lifecycle.clone(),
            crate::test_support::test_secret_generator(),
        );
        assert_eq!(
            planning_without_sizing
                .estimate(
                    "fixture-model",
                    "fixture-profile",
                    &crate::test_support::local_model_configuration(),
                    None,
                )
                .map(only_class)
                .expect("missing sizing omits estimates")
                .estimates,
            Vec::new()
        );
        assert_eq!(site.snapshot().expect("unchanged site"), before);
    }

    #[test]
    fn resource_estimation_returns_derived_values_even_with_custom_arguments() {
        let directory = test_directory();
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        let site_path = directory.path().join("site.yaml");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog_root = write_sizing_catalog(directory.path(), &fixture_root);
        size_fixture_engine_cache_itself(&catalog_root);
        let model_path = catalog_root.join("models/fixture-model.yaml");
        let source = fs::read_to_string(&model_path).expect("sizing model fixture");
        // The profile leaves the prompt cache out, so sizing derives it.
        fs::write(
            &model_path,
            source
                .replace(
                    "      estimates:\n",
                    "      derivedParameters:\n        prompt-cache-memory-mib: \"4\"\n      estimates:\n",
                )
                .replace(
                    "      values:\n        - { parameterId: \"prompt-cache-memory-mib\", unsignedInteger: \"0\" }\n",
                    "      values: []\n",
                ),
        )
        .expect("derived sizing model fixture");
        let catalog = Arc::new(
            Catalog::load_with_policy(
                &catalog_root,
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("derived sizing catalog"),
        );
        let planning = PlanningFixture::new(
            site,
            catalog,
            fixture_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );
        let mut configuration = crate::test_support::local_model_configuration();
        configuration.engine_parameter_values = Some(unsigned_values(&[
            ("total-context", 4096),
            ("parallel-requests", 4),
        ]));
        let derived = Some(unsigned_values(&[
            ("context-per-request", 4096),
            ("prompt-cache-memory-mib", 4),
        ]));

        let response = planning
            .estimate("fixture-model", "fixture-profile", &configuration, None)
            .map(only_class)
            .expect("derived estimates");
        assert_eq!(response.derived_engine_parameter_values, derived);
        assert_eq!(
            response.estimates[0],
            ScalarResourceEstimate {
                resource: "acceleratorMemory".to_owned(),
                value: 12_388,
                unit: "bytes".to_owned(),
            }
        );

        configuration.custom_argument_tokens = vec!["--override".to_owned()];
        let response = planning
            .estimate("fixture-model", "fixture-profile", &configuration, None)
            .map(only_class)
            .expect("custom argument estimates");
        assert_eq!(response.derived_engine_parameter_values, derived);
        assert_eq!(response.estimates, Vec::new());
    }

    #[test]
    fn resource_estimation_on_a_target_uses_its_memory_architecture_class() {
        let directory = test_directory();
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        let site_path = directory.path().join("site.yaml");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog_root = write_sizing_catalog(directory.path(), &fixture_root);
        for (id, architecture) in [("unified", "UNIFIED"), ("dedicated", "DEDICATED")] {
            fs::write(
                catalog_root.join(format!("hardware-classes/fixture-{id}.yaml")),
                format!(
                    "hardwareClassId: \"fixture-{id}\"\ndisplayName: \"Fixture {id}\"\nselector:\n  accelerators: [\"nvidia\"]\n  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_{architecture}\"\n"
                ),
            )
            .expect("memory architecture class fixture");
        }
        let model_path = catalog_root.join("models/fixture-model.yaml");
        let source = fs::read_to_string(&model_path).expect("sizing model fixture");
        let sized = source
            .split("    sizing:\n")
            .next()
            .expect("model head")
            .to_owned()
            + r#"    sizing:
      classParameters: ["cacheOnAccelerator"]
      parameters:
        base: 100
        rate: 3
        host: 50
      estimates:
        acceleratorMemory:
          unit: "bytes"
          equation: "${base} + ${rate} * ${total-context} + ${cacheOnAccelerator} * ${host}"
        hostMemory:
          unit: "bytes"
          availableWhen: "${cacheOnAccelerator} == 0"
          equation: "${host} + ${prompt-cache-memory-mib} * MiB"
    hardwareSupport:
      - hardwareClassId: "fixture-unified"
        parameters:
          cacheOnAccelerator: 1
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "fixture-artifact"
      - hardwareClassId: "fixture-dedicated"
        parameters:
          cacheOnAccelerator: 0
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "fixture-artifact"
"# + source
            .split("          - bindingId: \"fixture-artifact\"\n")
            .nth(1)
            .expect("model tail");
        fs::write(&model_path, sized).expect("two-class sizing model fixture");
        let catalog = Arc::new(
            Catalog::load_with_policy(
                &catalog_root,
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("two-class sizing catalog"),
        );
        let placement = ExactPlacement {
            site_node_id: "fixture-node".to_owned(),
            execution_target_id: "fixture-target".to_owned(),
        };
        let mut configuration = crate::test_support::local_model_configuration();
        configuration.engine_parameter_values = Some(engine_values(4096));
        let estimate = |memory_architecture| {
            let (_, inventory) =
                crate::model::engine::test_support::execution_target_capabilities_with_memory(
                    dotcore_domain::ExecutionPlatform::linux_amd64(),
                    memory_architecture,
                );
            PlanningFixture::new(
                site.clone(),
                catalog.clone(),
                inventory.clone(),
                owner_state(&site_path),
                crate::test_support::test_secret_generator(),
            )
            .estimate(
                "fixture-model",
                "fixture-profile",
                &configuration,
                Some(ObservedTarget {
                    placement: &placement,
                    inventory: &inventory,
                    workloads: &Default::default(),
                }),
            )
            .map(|response| {
                only_class(response)
                    .estimates
                    .into_iter()
                    .map(|estimate| (estimate.resource, estimate.value))
                    .collect::<Vec<_>>()
            })
        };
        let bytes = |resource: &str, value| (resource.to_owned(), value);

        // Unified memory counts the host term in accelerator memory.
        assert_eq!(
            estimate(dotcore_domain::MemoryArchitecture::Unified).expect("unified estimate"),
            vec![bytes("acceleratorMemory", 12_438)]
        );
        // Dedicated memory keeps it in a separate host memory estimate.
        assert_eq!(
            estimate(dotcore_domain::MemoryArchitecture::Dedicated).expect("dedicated estimate"),
            vec![bytes("acceleratorMemory", 12_388), bytes("hostMemory", 50)]
        );
        // Without a target, every supported class is estimated, in declaration order.
        let per_class = PlanningFixture::new(
            site,
            catalog,
            fixture_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        )
        .estimate("fixture-model", "fixture-profile", &configuration, None)
        .expect("estimates per class")
        .hardware_class_estimates
        .into_iter()
        .map(|class| {
            (
                class.hardware_class_id,
                class
                    .estimates
                    .into_iter()
                    .map(|estimate| (estimate.resource, estimate.value))
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
        assert_eq!(
            per_class,
            vec![
                (
                    "fixture-unified".to_owned(),
                    vec![bytes("acceleratorMemory", 12_438)]
                ),
                (
                    "fixture-dedicated".to_owned(),
                    vec![bytes("acceleratorMemory", 12_388), bytes("hostMemory", 50)]
                ),
            ]
        );
    }

    #[test]
    fn resource_estimation_on_a_target_reports_each_memory_parameters_largest_fit() {
        use dotcore_domain::MemoryArchitecture::{Dedicated, Unified};

        const MIB: u64 = 1024 * 1024;
        const GIB: u64 = 1024 * MIB;
        let mut configuration = crate::test_support::local_model_configuration();
        configuration.engine_parameter_values = Some(engine_values(4096));
        let prompt_cache = |largest_fit| {
            vec![MemoryParameterFit {
                parameter_id: "prompt-cache-memory-mib".to_owned(),
                largest_fit,
            }]
        };

        // On a dedicated GPU, the prompt cache fills the host room: 16 GiB less its 2 GiB reserve.
        let host_cache = r#"      parameters: { base: 100, rate: 3, host: 50 }
      estimates:
        acceleratorMemory: { unit: "bytes", equation: "${base} + ${rate} * ${total-context}" }
        hostMemory: { unit: "bytes", equation: "${host} + ${prompt-cache-memory-mib} * MiB" }
"#;
        assert_eq!(
            memory_parameter_fits(Dedicated, host_cache, &configuration),
            prompt_cache((14 * GIB - 50) / MIB)
        );

        // On unified memory, a prompt cache counted in accelerator memory, with no host estimate,
        // fills the shared room: 8 GiB less its 1 GiB reserve.
        let accelerator_cache = r#"      parameters: { base: 100, rate: 3 }
      estimates:
        acceleratorMemory:
          unit: "bytes"
          equation: "${base} + ${rate} * ${total-context} + ${prompt-cache-memory-mib} * MiB"
"#;
        assert_eq!(
            memory_parameter_fits(Unified, accelerator_cache, &configuration),
            prompt_cache((7 * GIB - 100 - 3 * 4096) / MIB)
        );

        // Shaped like expert memory on unified memory: below 4 GiB the value is held twice, so
        // only the plateau fits, and sizing picks 5 GiB beyond it, which fits too, whether the
        // value is left empty or supplied.
        let experts = r#"      parameters: { base: 100, experts: 4294967296 }
      derivedParameters:
        prompt-cache-memory-mib: "5120"
      estimates:
        acceleratorMemory:
          unit: "bytes"
          equation: "${base} + if(${prompt-cache-memory-mib} * MiB < ${experts}, ${prompt-cache-memory-mib} * MiB, ${experts})"
        hostMemory:
          unit: "bytes"
          equation: "if(${prompt-cache-memory-mib} * MiB < ${experts}, ${experts}, 0)"
"#;
        let mut left_empty = configuration.clone();
        left_empty.engine_parameter_values = Some(unsigned_values(&[
            ("total-context", 4096),
            ("parallel-requests", 4),
        ]));
        assert_eq!(
            memory_parameter_fits(Unified, experts, &left_empty),
            prompt_cache(5120)
        );
        assert_eq!(
            memory_parameter_fits(Unified, experts, &configuration),
            prompt_cache(5120)
        );

        // No fit when the value never changes the estimate or when custom arguments replace the
        // launch.
        let ignored = r#"      parameters: { base: 100, rate: 3, host: 50 }
      estimates:
        acceleratorMemory: { unit: "bytes", equation: "${base} + ${rate} * ${total-context}" }
        hostMemory: { unit: "bytes", equation: "${host} + 0 * ${prompt-cache-memory-mib}" }
"#;
        assert_eq!(
            memory_parameter_fits(Dedicated, ignored, &configuration),
            Vec::new()
        );
        let mut custom = configuration.clone();
        custom.custom_argument_tokens = vec!["--override".to_owned()];
        assert_eq!(
            memory_parameter_fits(Dedicated, host_cache, &custom),
            Vec::new()
        );

        // No fit when the rest of the configuration exceeds the GPU, even with no prompt cache.
        let over_gpu = r#"      parameters: { base: 1099511627776, host: 50 }
      estimates:
        acceleratorMemory: { unit: "bytes", equation: "${base}" }
        hostMemory: { unit: "bytes", equation: "${host} + ${prompt-cache-memory-mib} * MiB" }
"#;
        assert_eq!(
            memory_parameter_fits(Dedicated, over_gpu, &configuration),
            Vec::new()
        );
    }

    #[test]
    fn resource_estimation_on_a_target_reports_the_total_contexts_largest_fit_from_its_values() {
        use dotcore_domain::MemoryArchitecture::Dedicated;

        const MIB: u64 = 1024 * 1024;
        // 4 KiB per token: the GPU's room ends well below the engine's maximum total context, and
        // 1 GiB of prompt cache is a whole number of tokens.
        let sizing = r#"      parameters: { base: 100, rate: 4096, host: 50 }
      estimates:
        acceleratorMemory:
          unit: "bytes"
          equation: "${base} + ${rate} * ${total-context} + ${prompt-cache-memory-mib} * MiB"
        hostMemory: { unit: "bytes", equation: "${host}" }
"#;
        let target = sized_fixture_target(Dedicated, sizing);
        // Requests at the model's maximum context that derive the engine's maximum total, so only
        // memory bounds the total context below it.
        let with_cache = |prompt_cache_mib| {
            let mut configuration = crate::test_support::local_model_configuration();
            configuration.engine_parameter_values = Some(unsigned_values(&[
                ("context-per-request", 262_144),
                ("prompt-cache-memory-mib", prompt_cache_mib),
                ("parallel-requests", 64),
            ]));
            configuration
        };
        // The estimate's largest fit, when it is what bounds the total context.
        let largest_fit = |configuration: &LocalModelDeploymentConfiguration| {
            target
                .estimate(configuration)
                .total_context_bound
                .filter(|bound| {
                    bound.reason()
                        == dotcore_proto::dotcore::model::v1::ContextBoundReason::LargestFit
                })
                .map(|bound| bound.tokens)
        };

        // The estimate's fit is the compatibility read's at the profile's values, since sizing
        // reads only the total context. The largest total split among the 4 parallel requests is
        // above the model's 262144-token maximum context, which bounds the largest context per
        // request. The profile's 8192 tokens per request for 4 requests fit, so a deployment
        // starts from them.
        let at_defaults = largest_fit(&with_cache(0)).expect("a fit bounding the total");
        let compatibility = target.compatibility();
        assert_eq!(
            (
                compatibility.largest_total_context_tokens,
                compatibility.all_at_once_context_tokens_per_request,
                compatibility.starting_context_tokens_per_request,
                compatibility.starting_total_context_tokens,
            ),
            (Some(at_defaults), Some(262_144), None, Some(32_768))
        );

        // A larger prompt cache takes its bytes from the context: 1 GiB is 262144 tokens.
        assert_eq!(
            largest_fit(&with_cache(1024)),
            Some(at_defaults - 1024 * MIB / 4096)
        );

        // No fit when custom arguments replace the launch, or a context per request leaves no
        // total that fits.
        let mut custom = with_cache(0);
        custom.custom_argument_tokens = vec!["--override".to_owned()];
        assert_eq!(largest_fit(&custom), None);
        let mut too_long = with_cache(0);
        too_long
            .engine_parameter_values
            .get_or_insert_default()
            .values
            .retain(|value| value.parameter_id != "context-per-request");
        too_long
            .engine_parameter_values
            .get_or_insert_default()
            .values
            .push(ParameterValue {
                parameter_id: "total-context".to_owned(),
                value: Some(EngineParameterValueKind::UnsignedInteger(16_777_216)),
            });
        too_long
            .engine_parameter_values
            .get_or_insert_default()
            .values
            .push(ParameterValue {
                parameter_id: "context-per-request".to_owned(),
                value: Some(EngineParameterValueKind::UnsignedInteger(16_777_216)),
            });
        assert_eq!(largest_fit(&too_long), None);
    }

    #[test]
    fn estimates_and_profile_sizing_carry_each_class_sizing_status() {
        use dotcore_domain::MemoryArchitecture::Dedicated;
        use dotcore_proto::dotcore::model::v1::SizingLevel;

        use crate::model::engine::test_support::{not_sized, sizing_status};

        // Rough on the release the configuration runs, fitted on no recorded release, validated
        // on a retired release, and no mark.
        let support = r#"    sizing:
      parameters: { base: 100, rate: 3, host: 50 }
      estimates:
        acceleratorMemory: { unit: "bytes", equation: "${base} + ${rate} * ${total-context}" }
        hostMemory: { unit: "bytes", equation: "${host} + ${prompt-cache-memory-mib} * MiB" }
    hardwareSupport:
      - hardwareClassId: "fixture-dedicated"
        evidence: { level: ROUGH, date: 2026-11-01, engineReleaseId: "fixture-engine" }
        bindingSizing: [{ bindingId: "fixture-artifact" }]
      - hardwareClassId: "fixture-unified"
        evidence: { level: FITTED, engineReleaseId: "fixture-engine", date: 2026-11-01 }
        bindingSizing: [{ bindingId: "fixture-artifact" }]
      - hardwareClassId: "fixture-device-model"
        evidence: { level: FITTED, date: 2026-11-01, engineReleaseId: "fixture-engine-0" }
        bindingSizing: [{ bindingId: "fixture-artifact" }]
      - hardwareClassId: "fixture-nvidia"
"#;
        let dedicated = fixture_target(Dedicated, support);
        let classes = |estimates: Vec<HardwareClassResourceEstimate>| {
            estimates
                .into_iter()
                .map(|class| {
                    (
                        class.hardware_class_id,
                        class.sizing_status,
                        class
                            .estimates
                            .iter()
                            .map(|estimate| estimate.value)
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        // 100 + 3 × the profile's 32768-token derived total on the accelerator, 50 on the host.
        let sized = vec![98_404, 50];
        let expected = vec![
            (
                "fixture-dedicated".to_owned(),
                sizing_status(SizingLevel::Rough),
                sized.clone(),
            ),
            (
                "fixture-unified".to_owned(),
                sizing_status(SizingLevel::Fitted),
                sized.clone(),
            ),
            (
                "fixture-device-model".to_owned(),
                sizing_status(SizingLevel::Fitted),
                sized,
            ),
            ("fixture-nvidia".to_owned(), not_sized(), Vec::new()),
        ];

        // Every class is listed, with no estimates where it isn't sized, both in the estimate
        // without a target and in the profile sizing of the compatibility read.
        let without_target = dedicated
            .planning
            .estimate(
                "fixture-model",
                "fixture-profile",
                &LocalModelDeploymentConfiguration::default(),
                None,
            )
            .expect("estimate without a target");
        assert_eq!(classes(without_target.hardware_class_estimates), expected);
        let profile = dedicated
            .compatibility_read()
            .profiles
            .into_iter()
            .find(|profile| profile.profile_id == "fixture-profile")
            .expect("fixture profile sizing");
        assert_eq!(classes(profile.hardware_class_estimates), expected);
    }

    #[test]
    fn estimates_offer_memory_modes_and_answer_contexts_in_full_gpu_and_without_sizing() {
        use dotcore_domain::MemoryArchitecture::{Dedicated, Unified};
        use dotcore_proto::dotcore::model::v1::{
            ByContextMemoryMode, ByContextMemoryModeOffer, ContextBound, ContextBoundReason,
            ContextOvercommitConsequence, DeploymentMemoryMode, FullGpuMemoryMode,
            FullGpuMemoryModeOffer, MemoryModeUnavailableReason, MemoryModes,
            deployment_memory_mode::Mode,
        };

        // 4 KiB per token: the GPU's room ends well below the engine's maximum total context.
        let sizing = r#"      parameters: { base: 100, rate: 4096, host: 50 }
      estimates:
        acceleratorMemory:
          unit: "bytes"
          equation: "${base} + ${rate} * ${total-context} + ${prompt-cache-memory-mib} * MiB"
        hostMemory: { unit: "bytes", equation: "${host}" }
"#;
        let configuration = |mode: Option<Mode>, values: &[(&str, u64)]| {
            let mut configuration = crate::test_support::local_model_configuration();
            configuration.engine_parameter_values = Some(unsigned_values(values));
            configuration.memory_mode = mode.map(|mode| DeploymentMemoryMode { mode: Some(mode) });
            configuration
        };
        let by_context = || Some(Mode::ByContext(ByContextMemoryMode {}));
        let full_gpu = || Some(Mode::FullGpu(FullGpuMemoryMode {}));
        let bound = |tokens, reason: ContextBoundReason| {
            Some(ContextBound {
                tokens,
                reason: reason as i32,
            })
        };
        let defaults = [
            ("context-per-request", 8192),
            ("parallel-requests", 4),
            ("prompt-cache-memory-mib", 0),
        ];
        // Requests at the model's maximum context that derive the engine's maximum total, so only
        // memory, where it is sized, bounds the total below it.
        let long = [
            ("context-per-request", 262_144),
            ("parallel-requests", 64),
            ("prompt-cache-memory-mib", 0),
        ];
        let overcommitted = [
            ("total-context", 16_384),
            ("context-per-request", 8192),
            ("parallel-requests", 4),
            ("prompt-cache-memory-mib", 0),
        ];

        // The whole-pool claim is what is free less fit's headroom: 1% of the dedicated GPU, and
        // an eighth of the unified pool. The largest total fitting there at 4 KiB per token, in whole
        // 1024-token steps, leaves out the base, and on unified memory the host estimate too.
        const GIB: u64 = 1024 * 1024 * 1024;
        for (memory_architecture, whole_pool_claim_bytes, largest_fit) in [
            (Dedicated, 32 * GIB - 32 * GIB / 100, 8_304_640),
            (Unified, 7 * GIB, 1_833_984),
        ] {
            for sized in [true, false] {
                let label = format!("{memory_architecture:?}, sized: {sized}");
                let target = if sized {
                    sized_fixture_target(memory_architecture, sizing)
                } else {
                    unsized_fixture_target(memory_architecture)
                };

                // Both modes are offered, full GPU with the target's whole-pool claim and the
                // total context it leaves to the engine; a request naming none gets by context
                // where the binding is sized, full GPU otherwise.
                let at_defaults = target.estimate(&configuration(None, &defaults));
                let default_mode = if sized { by_context() } else { full_gpu() };
                assert_eq!(
                    at_defaults.memory_modes,
                    Some(MemoryModes {
                        default_mode: Some(DeploymentMemoryMode { mode: default_mode }),
                        by_context: Some(ByContextMemoryModeOffer {}),
                        by_context_unavailable_reason: MemoryModeUnavailableReason::Unspecified
                            as i32,
                        full_gpu: Some(FullGpuMemoryModeOffer {
                            whole_pool_claim_bytes,
                            engine_decided_parameter_ids: vec!["total-context".to_owned()],
                        }),
                        full_gpu_unavailable_reason: MemoryModeUnavailableReason::Unspecified
                            as i32,
                    }),
                    "{label}"
                );

                // In full GPU the engine decides the total context: only the context per request
                // is bounded, by the model's maximum, and nothing is derived or overcommitted.
                // Its estimate is the whole-pool claim.
                let in_full_gpu = target.estimate(&configuration(full_gpu(), &defaults));
                assert_eq!(
                    (
                        in_full_gpu.total_context_bound,
                        in_full_gpu.context_per_request_bound,
                        in_full_gpu.derived_total_context_tokens,
                        in_full_gpu.overcommit,
                        in_full_gpu.hardware_class_estimates[0]
                            .estimates
                            .first()
                            .map(|estimate| estimate.value),
                    ),
                    (
                        None,
                        bound(262_144, ContextBoundReason::ModelMaximum),
                        None,
                        None,
                        Some(whole_pool_claim_bytes),
                    ),
                    "{label}"
                );

                // By context, only sized memory bounds the total below the engine's maximum.
                let following = target.estimate(&configuration(by_context(), &long));
                assert_eq!(
                    following.total_context_bound,
                    if sized {
                        bound(largest_fit, ContextBoundReason::LargestFit)
                    } else {
                        bound(16_777_216, ContextBoundReason::EngineMaximum)
                    },
                    "{label}"
                );

                // By context, a total below the derived total is overcommitted, sized or not.
                let set = target.estimate(&configuration(by_context(), &overcommitted));
                assert_eq!(
                    (
                        set.derived_total_context_tokens,
                        set.overcommit.map(|overcommit| overcommit.consequence()),
                    ),
                    (
                        Some(32_768),
                        Some(ContextOvercommitConsequence::ActiveRequestsFail)
                    ),
                    "{label}"
                );

                // The compatibility read answers context values only where the profile is
                // sized; without sizing nor a device minimum, its fits are unknown.
                let compatibility = target.compatibility();
                assert_eq!(
                    (
                        compatibility.memory_fit(),
                        compatibility.free_memory_fit(),
                        compatibility.starting_total_context_tokens,
                    ),
                    if sized {
                        (
                            dotcore_proto::dotcore::deployment::v1::MemoryFit::Fits,
                            dotcore_proto::dotcore::deployment::v1::MemoryFit::Fits,
                            Some(32_768),
                        )
                    } else {
                        (
                            dotcore_proto::dotcore::deployment::v1::MemoryFit::Unknown,
                            dotcore_proto::dotcore::deployment::v1::MemoryFit::Unknown,
                            None,
                        )
                    },
                    "{label}"
                );

                // With all its memory in use, the target has no memory to give the engine, so full
                // GPU isn't offered, for that reason, and a request naming no mode gets by
                // context, sized or not.
                let full = fixture_target_with_free(
                    memory_architecture,
                    &if sized {
                        sized_support(sizing)
                    } else {
                        UNSIZED_SUPPORT.to_owned()
                    },
                    false,
                );
                let unnamed = full.estimate(&configuration(None, &defaults));
                assert_eq!(
                    unnamed.memory_modes,
                    Some(MemoryModes {
                        default_mode: Some(DeploymentMemoryMode { mode: by_context() }),
                        by_context: Some(ByContextMemoryModeOffer {}),
                        by_context_unavailable_reason: MemoryModeUnavailableReason::Unspecified
                            as i32,
                        full_gpu: None,
                        full_gpu_unavailable_reason: MemoryModeUnavailableReason::NoFreeMemory
                            as i32,
                    }),
                    "{label}, full"
                );
                assert_eq!(
                    unnamed,
                    full.estimate(&configuration(by_context(), &defaults)),
                    "{label}, full"
                );
            }
        }
    }

    #[test]
    fn a_configuration_runs_a_release_its_profile_can_run_and_refuses_any_other() {
        let target = release_fixture_target();

        // Each live release of its line a profile can run resolves on it, another configuration's
        // pin included; naming the one it resolves to anyway is no pick.
        for (profile_id, named, expected) in [
            ("fixture-profile", "", ("fixture-engine", "1")),
            (
                "fixture-profile",
                "fixture-engine-pinned",
                ("fixture-engine-pinned", "0"),
            ),
            ("fixture-profile", "fixture-engine", ("fixture-engine", "1")),
            (
                "fixture-profile",
                "fixture-engine-candidate",
                ("fixture-engine-candidate", "2"),
            ),
            ("fixture-pinned-profile", "", ("fixture-engine-pinned", "0")),
            (
                "fixture-pinned-profile",
                "fixture-engine-pinned",
                ("fixture-engine-pinned", "0"),
            ),
            (
                "fixture-pinned-profile",
                "fixture-engine",
                ("fixture-engine", "1"),
            ),
            (
                "fixture-pinned-profile",
                "fixture-engine-candidate",
                ("fixture-engine-candidate", "2"),
            ),
        ] {
            let artifact = target
                .preview(profile_id, &release_configuration(named))
                .engine_artifact
                .expect("resolved engine artifact");
            assert_eq!(
                (
                    artifact.engine_release_id.as_str(),
                    artifact.engine_version.as_str(),
                ),
                expected,
                "{profile_id} naming {named:?}"
            );
        }

        // Another line's release, a retired release and one the catalog doesn't hold are refused
        // with the reason, naming the releases the profile runs.
        for (named, reason) in [
            (
                "other-engine",
                "it belongs to engine line \"other-engine\", not \"fixture-engine\"",
            ),
            (
                "fixture-engine-0",
                "it is retired from engine line \"fixture-engine\"",
            ),
            ("missing-engine", "it is not in the catalog"),
        ] {
            let error = target
                .planning
                .estimate(
                    "fixture-model",
                    "fixture-profile",
                    &release_configuration(named),
                    None,
                )
                .expect_err(named);
            let ModelDeclarationRepositoryError::ConfigurationRejected(rejection) = &error else {
                panic!("{named}: {error:?}");
            };
            assert!(
                matches!(
                    **rejection,
                    crate::model::resolution::ModelLaunchResolutionError::EngineReleaseNotRunnable(
                        _
                    )
                ),
                "{named}: {rejection:?}"
            );
            assert_eq!(
                rejection.to_string(),
                format!(
                    "engine release {named:?} is not one profile \"fixture-profile\" of model \"fixture-model\" can run: {reason}; it runs \"fixture-engine\", \"fixture-engine-candidate\", \"fixture-engine-pinned\""
                )
            );
        }
    }

    #[test]
    fn estimates_list_the_releases_a_configuration_can_run_per_class() {
        use dotcore_proto::dotcore::model::v1::{EngineReleaseChoice, SizingLevel};

        use crate::model::engine::test_support::{not_sized, sizing_status};

        let target = release_fixture_target();
        let choice = |id: &str, version: &str, status| EngineReleaseChoice {
            engine_release_id: id.to_owned(),
            engine_version: version.to_owned(),
            released_on: if id == "fixture-engine-candidate" {
                "2026-11-20"
            } else {
                "2026-11-01"
            }
            .to_owned(),
            sizing_status: status,
        };
        let sized = || sizing_status(SizingLevel::Fitted);
        let releases = |profile_id: &str| {
            target
                .planning
                .estimate(
                    "fixture-model",
                    profile_id,
                    &release_configuration(""),
                    None,
                )
                .expect("estimate per class")
                .hardware_class_estimates
                .into_iter()
                .map(|class| {
                    (
                        class.hardware_class_id,
                        class.resolved_engine_release_id,
                        class.engine_release_choices,
                    )
                })
                .collect::<Vec<_>>()
        };

        // Newest first: the candidate, then the default and the pin, which share a date, by ID.
        // The sizing established on the default is not sized on the other releases, another
        // configuration's pin included; the other class isn't sized on any.
        assert_eq!(
            releases("fixture-profile"),
            [
                (
                    "fixture-dedicated".to_owned(),
                    "fixture-engine".to_owned(),
                    vec![
                        choice("fixture-engine-candidate", "2", not_sized()),
                        choice("fixture-engine", "1", sized()),
                        choice("fixture-engine-pinned", "0", not_sized()),
                    ]
                ),
                (
                    "fixture-unified".to_owned(),
                    "fixture-engine".to_owned(),
                    vec![
                        choice("fixture-engine-candidate", "2", not_sized()),
                        choice("fixture-engine", "1", not_sized()),
                        choice("fixture-engine-pinned", "0", not_sized()),
                    ]
                ),
            ]
        );

        // A pinned configuration runs its pin, listed last by its date, and can also run the
        // default and the candidate. It is sized on the release it runs and on the one its mark
        // names.
        assert_eq!(
            releases("fixture-pinned-profile"),
            [
                (
                    "fixture-dedicated".to_owned(),
                    "fixture-engine-pinned".to_owned(),
                    vec![
                        choice("fixture-engine-candidate", "2", not_sized()),
                        choice("fixture-engine", "1", sized()),
                        choice("fixture-engine-pinned", "0", sized()),
                    ]
                ),
                (
                    "fixture-unified".to_owned(),
                    "fixture-engine-pinned".to_owned(),
                    vec![
                        choice("fixture-engine-candidate", "2", not_sized()),
                        choice("fixture-engine", "1", not_sized()),
                        choice("fixture-engine-pinned", "0", not_sized()),
                    ]
                ),
            ]
        );
    }

    #[test]
    fn a_pick_that_holds_memory_like_the_release_run_defaults_to_by_context() {
        use dotcore_proto::dotcore::model::v1::deployment_memory_mode::Mode;

        // Established on a retired release, so only a link to the release run sizes a pick.
        let target = release_fixture_target_with(
            &RELEASE_SIZING.replace(
                "engineReleaseId: \"fixture-engine\"",
                "engineReleaseId: \"fixture-engine-0\"",
            ),
            "sameSizing:\n  - release: \"fixture-engine\"\n    as: \"fixture-engine-pinned\"\n    date: 2026-11-26\n    except: [{ modelId: \"fixture-model\", configurationId: \"fixture-pinned-configuration\" }]\n",
        );
        let default_mode = |named| {
            target
                .estimate_profile("fixture-profile", &release_configuration(named))
                .memory_modes
                .and_then(|modes| modes.default_mode)
                .and_then(|mode| mode.mode)
        };

        // The previous release the line links to the default, then one nothing links.
        assert!(matches!(
            default_mode("fixture-engine-pinned"),
            Some(Mode::ByContext(_))
        ));
        assert!(matches!(
            default_mode("fixture-engine-candidate"),
            Some(Mode::FullGpu(_))
        ));
    }

    #[test]
    fn a_pick_it_is_not_sized_on_still_offers_by_context_where_that_needs_sizing() {
        use dotcore_proto::dotcore::model::v1::{
            ByContextMemoryModeOffer, SizingLevel, deployment_memory_mode::Mode,
        };

        // By context needs the cache value only sizing derives.
        let target = release_fixture_target_with(
            &RELEASE_SIZING.replace(
                "      estimates:\n",
                "      derivedParameters:\n        prompt-cache-memory-mib: \"4\"\n      estimates:\n",
            ),
            "",
        );

        let response = target.estimate_profile(
            "fixture-profile",
            &release_configuration("fixture-engine-candidate"),
        );

        let statuses = response
            .hardware_class_estimates
            .iter()
            .map(|class| class.sizing_status)
            .collect::<Vec<_>>();
        assert_eq!(
            statuses,
            [crate::model::engine::test_support::sizing_status(
                SizingLevel::NotSized
            )]
        );
        let modes = response.memory_modes.expect("memory modes");
        assert!(matches!(
            modes.default_mode.and_then(|mode| mode.mode),
            Some(Mode::FullGpu(_))
        ));
        assert_eq!(modes.by_context, Some(ByContextMemoryModeOffer {}));

        // Asked for by context, it estimates like the release the sizing was established on.
        let by_context = |named| {
            let mut configuration = release_configuration(named);
            configuration.memory_mode =
                Some(crate::inference::memory_mode::MemoryMode::ByContext.to_proto());
            target
                .estimate_profile("fixture-profile", &configuration)
                .hardware_class_estimates
                .remove(0)
                .estimates
        };
        assert!(!by_context("fixture-engine-candidate").is_empty());
        assert_eq!(by_context("fixture-engine-candidate"), by_context(""));
    }

    #[test]
    fn each_class_reads_not_sized_on_a_picked_release_the_sizing_does_not_count_on() {
        use dotcore_catalog::{SizingLevel, SizingStatus};

        let target = release_fixture_target();
        let statuses = |named| {
            crate::model::resolution::resolve_local_values_each_class(
                target.planning.planner.catalog(),
                &CatalogModelId("fixture-model".to_owned()),
                "fixture-profile",
                &LocalModelDeploymentConfiguration {
                    model_artifact_binding_id: "fixture-artifact".to_owned(),
                    ..release_configuration(named)
                },
            )
            .expect("resolution per class")
            .into_iter()
            .map(|class| (class.hardware_class_id, class.sizing_status))
            .collect::<Vec<_>>()
        };

        // The class with a record is sized on the release it runs, and not sized on a candidate
        // nothing links to it; the class without one is never sized.
        assert_eq!(
            statuses(""),
            [
                (
                    "fixture-dedicated".to_owned(),
                    SizingStatus::Sized(SizingLevel::Fitted)
                ),
                ("fixture-unified".to_owned(), SizingStatus::NotSized),
            ]
        );
        assert_eq!(
            statuses("fixture-engine-candidate"),
            [
                ("fixture-dedicated".to_owned(), SizingStatus::NotSized),
                ("fixture-unified".to_owned(), SizingStatus::NotSized),
            ]
        );
    }

    #[test]
    fn a_release_pick_the_sizing_does_not_count_on_defaults_to_full_gpu() {
        use dotcore_proto::dotcore::model::v1::{
            ByContextMemoryMode, ByContextMemoryModeOffer, DeploymentMemoryMode, FullGpuMemoryMode,
            FullGpuMemoryModeOffer, MemoryModeUnavailableReason, MemoryModes,
            deployment_memory_mode::Mode,
        };

        const GIB: u64 = 1024 * 1024 * 1024;
        let target = release_fixture_target();
        let modes = |default_mode| {
            Some(MemoryModes {
                default_mode: Some(DeploymentMemoryMode {
                    mode: Some(default_mode),
                }),
                by_context: Some(ByContextMemoryModeOffer {}),
                by_context_unavailable_reason: MemoryModeUnavailableReason::Unspecified as i32,
                full_gpu: Some(FullGpuMemoryModeOffer {
                    whole_pool_claim_bytes: 32 * GIB - 32 * GIB / 100,
                    engine_decided_parameter_ids: vec!["total-context".to_owned()],
                }),
                full_gpu_unavailable_reason: MemoryModeUnavailableReason::Unspecified as i32,
            })
        };
        let by_context = || Mode::ByContext(ByContextMemoryMode {});
        let full_gpu = || Mode::FullGpu(FullGpuMemoryMode {});
        let memory_modes = |profile_id: &str, configuration| {
            target
                .estimate_profile(profile_id, &configuration)
                .memory_modes
        };

        // Without a pick, a sized profile defaults to by context, on its pin too; so does a pick
        // onto a release the sizing was established on.
        for (profile_id, named) in [
            ("fixture-profile", ""),
            ("fixture-pinned-profile", ""),
            ("fixture-pinned-profile", "fixture-engine"),
        ] {
            assert_eq!(
                memory_modes(profile_id, release_configuration(named)),
                modes(by_context()),
                "{profile_id} naming {named:?}"
            );
        }

        // A pick onto a release it isn't sized on defaults to full GPU, and still offers by
        // context, another configuration's pin included.
        for (profile_id, named) in [
            ("fixture-profile", "fixture-engine-candidate"),
            ("fixture-profile", "fixture-engine-pinned"),
            ("fixture-pinned-profile", "fixture-engine-candidate"),
        ] {
            assert_eq!(
                memory_modes(profile_id, release_configuration(named)),
                modes(full_gpu()),
                "{profile_id} naming {named:?}"
            );
        }

        // A supplied total context still asks for by context under the pick.
        let mut with_total = release_configuration("fixture-engine-candidate");
        with_total.engine_parameter_values = Some(unsigned_values(&[("total-context", 32_768)]));
        assert_eq!(
            memory_modes("fixture-profile", with_total),
            modes(by_context())
        );

        // Naming the release the profile resolves to keeps the estimate as it is without a pick.
        for (profile_id, resolved) in [
            ("fixture-profile", "fixture-engine"),
            ("fixture-pinned-profile", "fixture-engine-pinned"),
        ] {
            assert_eq!(
                target.estimate_profile(profile_id, &release_configuration(resolved)),
                target.estimate_profile(profile_id, &release_configuration("")),
                "{profile_id}"
            );
        }
    }

    #[test]
    fn a_release_pick_bounds_the_context_fits_by_the_picked_release() {
        use dotcore_proto::dotcore::model::v1::{
            ByContextMemoryMode, ContextBound, ContextBoundReason, DeploymentMemoryMode,
            deployment_memory_mode::Mode,
        };

        let target = release_fixture_target();
        let total_context_bound = |named: &str, context_per_request: u64| {
            let mut configuration = release_configuration(named);
            configuration.engine_parameter_values = Some(unsigned_values(&[
                ("context-per-request", context_per_request),
                ("parallel-requests", 64),
                ("prompt-cache-memory-mib", 0),
            ]));
            configuration.memory_mode = Some(DeploymentMemoryMode {
                mode: Some(Mode::ByContext(ByContextMemoryMode {})),
            });
            target
                .estimate_profile("fixture-profile", &configuration)
                .total_context_bound
        };
        let bound = |tokens, reason: ContextBoundReason| {
            Some(ContextBound {
                tokens,
                reason: reason as i32,
            })
        };

        // The default's own maximum bounds its total below what memory fits.
        assert_eq!(
            total_context_bound("", 65_536),
            bound(4_194_304, ContextBoundReason::EngineMaximum)
        );

        // The picked candidate holds more, so memory bounds its total: 4 KiB per token in what
        // the 32 GiB GPU has free less the headroom.
        assert_eq!(
            total_context_bound("fixture-engine-candidate", 262_144),
            bound(8_304_640, ContextBoundReason::LargestFit)
        );
    }

    #[test]
    fn profile_sizing_answers_each_profile_resolved_release() {
        let target = release_fixture_target();

        let releases = target
            .planning
            .profile_compatibility(Some("fixture-model"), None, None, None, &Default::default())
            .expect("compatibility")
            .profiles
            .into_iter()
            .map(|profile| (profile.profile_id, profile.engine_release_id))
            .collect::<Vec<_>>();

        assert_eq!(
            releases,
            [
                ("fixture-profile".to_owned(), "fixture-engine".to_owned()),
                (
                    "fixture-pinned-profile".to_owned(),
                    "fixture-engine-pinned".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn profile_sizing_without_a_scenario_matches_the_profile_default_estimate() {
        let directory = test_directory();
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        let site_path = directory.path().join("site.yaml");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog = Arc::new(
            Catalog::load_with_policy(
                &write_sizing_catalog(directory.path(), &fixture_root),
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("sizing catalog"),
        );
        let planning = PlanningFixture::new(
            site,
            catalog,
            fixture_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );

        let estimate = planning
            .estimate(
                "fixture-model",
                "fixture-profile",
                &LocalModelDeploymentConfiguration::default(),
                None,
            )
            .expect("profile default estimate");
        let compatibility = planning
            .profile_compatibility(Some("fixture-model"), None, None, None, &Default::default())
            .expect("profile compatibility");

        // The fixture sizes 100 + 3 × the 32768-token total context derived for the default context
        // per request and parallel requests on the accelerator, and 50 on the host.
        assert_eq!(
            estimate
                .hardware_class_estimates
                .iter()
                .flat_map(|class| class.estimates.iter().map(|estimate| estimate.value))
                .collect::<Vec<_>>(),
            [98_404, 50]
        );
        assert_eq!(
            compatibility
                .profiles
                .into_iter()
                .map(|profile| (
                    profile.profile_id,
                    profile.engine_parameter_values,
                    profile.hardware_class_estimates
                ))
                .collect::<Vec<_>>(),
            [(
                "fixture-profile".to_owned(),
                Some(resolved_values(profile_default_values())),
                estimate
                    .hardware_class_estimates
                    .into_iter()
                    // Only the resource estimate lists the releases the configuration can run.
                    .map(|class| HardwareClassResourceEstimate {
                        engine_release_choices: Vec::new(),
                        resolved_engine_release_id: String::new(),
                        ..class
                    })
                    .collect::<Vec<_>>()
            )]
        );
    }

    #[test]
    fn omitted_engine_configuration_resolves_the_profile_defaults_in_estimate_preview_and_create() {
        let directory = test_directory();
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        let site_path = directory.path().join("site.yaml");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let lifecycle = owner_state(&site_path);
        let catalog_root = write_sizing_catalog(directory.path(), &fixture_root);
        let load_catalog = || {
            Arc::new(
                Catalog::load_with_policy(
                    &catalog_root,
                    OciArtifactPolicy::Development,
                    crate::model::engine::declaration_validator(),
                )
                .expect("sizing catalog"),
            )
        };
        let planning = PlanningFixture::new(
            site.clone(),
            load_catalog(),
            fixture_target_capabilities(),
            lifecycle.clone(),
            crate::test_support::test_secret_generator(),
        );
        let placement = ExactPlacement {
            site_node_id: "fixture-node".to_owned(),
            execution_target_id: "fixture-target".to_owned(),
        };
        let omitted = LocalModelDeploymentConfiguration::default();
        let profile_defaults = Some(resolved_values(profile_default_values()));

        let estimate = planning
            .estimate("fixture-model", "fixture-profile", &omitted, None)
            .map(only_class)
            .expect("estimate with profile defaults");
        let preview = planning
            .preview(
                "fixture-model",
                "fixture-profile",
                &placement,
                &omitted,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("preview with profile defaults");
        let explicit = planning
            .preview(
                "fixture-model",
                "fixture-profile",
                &placement,
                &LocalModelDeploymentConfiguration {
                    engine_parameter_values: Some(profile_default_values()),
                    ..crate::test_support::local_model_configuration()
                },
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("preview with the explicit profile defaults");
        let created = planning
            .create(
                "fixture-model",
                "fixture-profile",
                &placement,
                &omitted,
                &ModelDeploymentExposureIntent::Hidden,
                None,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("create with profile defaults");
        let created_snapshot = |deployment: &ModelDeploymentDeclaration| match deployment
            .snapshot
            .clone()
            .and_then(|snapshot| snapshot.source)
        {
            Some(ModelDeploymentSnapshotSource::Local(local)) => local,
            _ => panic!("created local snapshot"),
        };

        assert_eq!(preview, explicit);
        assert_eq!(preview.engine_parameter_values, profile_defaults);
        assert_eq!(
            preview
                .model_artifact
                .as_ref()
                .map(|artifact| artifact.artifact_id.as_str()),
            Some("fixture-artifact")
        );
        assert_eq!(created_snapshot(&created), preview);
        assert_eq!(
            estimate.derived_engine_parameter_values,
            Some(default_context_values())
        );
        assert_eq!(
            estimate.estimates,
            vec![
                ScalarResourceEstimate {
                    resource: "acceleratorMemory".to_owned(),
                    value: 98_404,
                    unit: "bytes".to_owned(),
                },
                ScalarResourceEstimate {
                    resource: "hostMemory".to_owned(),
                    value: 50,
                    unit: "bytes".to_owned(),
                },
            ]
        );
        assert_eq!(
            preview
                .sizing
                .as_ref()
                .and_then(|sizing| sizing.accelerator_memory_bytes),
            Some(98_404)
        );

        let model_path = catalog_root.join("models/fixture-model.yaml");
        let source = fs::read_to_string(&model_path).expect("sizing model fixture");
        let edited = source.replace(
            r#"{ parameterId: "prompt-cache-memory-mib", unsignedInteger: "0" }"#,
            r#"{ parameterId: "prompt-cache-memory-mib", unsignedInteger: "7" }"#,
        );
        assert_ne!(edited, source, "profile default edit");
        fs::write(&model_path, edited).expect("edited model fixture");
        let edited_planning = PlanningFixture::new(
            site.clone(),
            load_catalog(),
            fixture_target_capabilities(),
            lifecycle.clone(),
            crate::test_support::test_secret_generator(),
        );
        assert_eq!(
            edited_planning
                .preview(
                    "fixture-model",
                    "fixture-profile",
                    &placement,
                    &omitted,
                    &crate::capacity::NodeWorkloads::new()
                )
                .expect("preview with edited defaults")
                .engine_parameter_values,
            Some(resolved_values(unsigned_values(&[
                ("prompt-cache-memory-mib", 7),
                ("parallel-requests", 4),
            ])))
        );
        let retained = edited_planning
            .repository
            .snapshot()
            .expect("Site after the catalog edit")
            .deployments
            .into_iter()
            .find(|deployment| deployment.model_deployment_id == created.model_deployment_id)
            .expect("retained deployment");
        assert_eq!(created_snapshot(&retained), preview);
    }

    #[test]
    fn omitted_engine_configuration_of_a_missing_profile_is_not_found() {
        let directory = test_directory();
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        let site_path = directory.path().join("site.yaml");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog = Arc::new(
            Catalog::load_with_policy(
                &fixture_root.join("catalog"),
                OciArtifactPolicy::Development,
                crate::model::engine::declaration_validator(),
            )
            .expect("fixture catalog"),
        );
        let planning = PlanningFixture::new(
            site,
            catalog,
            fixture_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );

        let error = planning
            .estimate(
                "fixture-model",
                "missing-profile",
                &LocalModelDeploymentConfiguration::default(),
                None,
            )
            .expect_err("missing profile");
        assert_eq!(
            error.to_string(),
            "Catalog model \"fixture-model\" has no profile \"missing-profile\""
        );
    }

    /// The one hardware class result of an estimate for a single-class profile or a target.
    fn only_class(response: EstimateLocalModelResourcesResponse) -> HardwareClassResourceEstimate {
        let [class] =
            <[HardwareClassResourceEstimate; 1]>::try_from(response.hardware_class_estimates)
                .expect("exactly one hardware class estimate");
        class
    }

    /// The fixture profile's engine parameter defaults: its prompt cache, then the engine defaults
    /// of the total context and the parallel requests.
    fn profile_default_values() -> ParameterValues {
        unsigned_values(&[("prompt-cache-memory-mib", 0), ("parallel-requests", 4)])
    }

    /// The context per request resolution fills from the total context, within the fixture
    /// model's maximum context.
    fn filled_context_per_request(total_context: u64) -> ParameterValues {
        unsigned_values(&[("context-per-request", total_context.min(262_144))])
    }

    /// The context values resolution derives without either one: the fixture engine's default
    /// context per request and the total context for its 4 parallel requests.
    fn default_context_values() -> ParameterValues {
        unsigned_values(&[("context-per-request", 8192), ("total-context", 32_768)])
    }

    /// Values in the given order, followed by the derived default context values, as a resolved
    /// snapshot retains them.
    fn resolved_values(mut values: ParameterValues) -> ParameterValues {
        values.values.extend(default_context_values().values);
        values
    }

    /// Makes the copied fixture engine list its prompt cache among the parameters the engine sizes
    /// itself, so sizing may derive it where the profile leaves it out.
    fn size_fixture_engine_cache_itself(catalog_root: &Path) {
        let path = catalog_root.join("engines/fixture.yaml");
        let release = fs::read_to_string(&path).expect("engine fixture");
        let sized = release.replace(
            "parameterSchema:\n",
            "parameterSchema:\n  engineSizedParameterIds: [\"prompt-cache-memory-mib\"]\n",
        );
        assert_ne!(sized, release, "engine fixture schema");
        fs::write(&path, sized).expect("engine fixture sizing its cache");
    }

    fn write_sizing_catalog(directory: &Path, fixture_root: &Path) -> std::path::PathBuf {
        let catalog_root = directory.join("catalog");
        let models = catalog_root.join("models");
        let engines = catalog_root.join("engines");
        let hardware_classes = catalog_root.join("hardware-classes");
        for fixture_directory in [&models, &engines, &hardware_classes] {
            fs::create_dir_all(fixture_directory).expect("catalog fixture directory");
        }
        fs::copy(
            fixture_root.join("catalog/engines/fixture.yaml"),
            engines.join("fixture.yaml"),
        )
        .expect("Engine fixture");
        dotcore_catalog::test_support::write_single_release_lines(&catalog_root);
        fs::copy(
            fixture_root.join("catalog/hardware-classes/fixture-nvidia.yaml"),
            hardware_classes.join("fixture-nvidia.yaml"),
        )
        .expect("hardware class fixture");
        let source = fs::read_to_string(fixture_root.join("catalog/models/fixture-model.yaml"))
            .expect("model fixture");
        let support = "    hardwareSupport:\n      - hardwareClassId: \"fixture-nvidia\"\n        hardwareRequirements:\n          minimumSystemMemoryBytes: \"1\"\n";
        let sized_support = r#"    sizing:
      parameters:
        base: 100
        rate: 3
        host: 50
      estimates:
        acceleratorMemory:
          unit: "bytes"
          equation: "${base} + ${rate} * ${total-context}"
        hostMemory:
          unit: "bytes"
          equation: "${host} + ${prompt-cache-memory-mib} * MiB"
    hardwareSupport:
      - hardwareClassId: "fixture-nvidia"
        hardwareRequirements:
          minimumSystemMemoryBytes: "1"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "fixture-artifact"
"#;
        let source = source.replace(support, sized_support);
        assert!(source.contains("sizing:"), "fixture support replacement");
        fs::write(models.join("fixture-model.yaml"), source).expect("sizing model fixture");
        catalog_root
    }

    /// The memory parameter fits an estimate of `configuration` reports on the idle target of
    /// `sized_fixture_target`.
    fn memory_parameter_fits(
        memory_architecture: dotcore_domain::MemoryArchitecture,
        sizing: &str,
        configuration: &LocalModelDeploymentConfiguration,
    ) -> Vec<MemoryParameterFit> {
        sized_fixture_target(memory_architecture, sizing)
            .estimate(configuration)
            .memory_parameter_fits
    }

    /// An idle target running the fixture model, and the planning fixture that reads it.
    struct SizedFixtureTarget {
        _directory: tempfile::TempDir,
        planning: PlanningFixture,
        inventory: TargetCapabilityInventory,
        placement: ExactPlacement,
    }

    impl SizedFixtureTarget {
        /// The resource estimate of `configuration` on the target.
        fn estimate(
            &self,
            configuration: &LocalModelDeploymentConfiguration,
        ) -> EstimateLocalModelResourcesResponse {
            self.estimate_profile("fixture-profile", configuration)
        }

        /// The resource estimate of `configuration` of one fixture model profile on the target.
        fn estimate_profile(
            &self,
            profile_id: &str,
            configuration: &LocalModelDeploymentConfiguration,
        ) -> EstimateLocalModelResourcesResponse {
            self.planning
                .estimate(
                    "fixture-model",
                    profile_id,
                    configuration,
                    Some(ObservedTarget {
                        placement: &self.placement,
                        inventory: &self.inventory,
                        workloads: &Default::default(),
                    }),
                )
                .expect("estimate on the target")
        }

        /// The resolution preview of `configuration` of one fixture model profile on the target.
        fn preview(
            &self,
            profile_id: &str,
            configuration: &LocalModelDeploymentConfiguration,
        ) -> dotcore_proto::dotcore::model::v1::ResolvedLocalModelDeploymentSnapshot {
            self.planning
                .preview(
                    "fixture-model",
                    profile_id,
                    &self.placement,
                    configuration,
                    &Default::default(),
                )
                .expect("preview on the target")
        }

        /// The compatibility read of the fixture profile's defaults on the target.
        fn compatibility(&self) -> dotcore_proto::dotcore::model::v1::ModelProfileCompatibility {
            self.compatibility_read()
                .entries
                .into_iter()
                .find(|entry| entry.profile_id == "fixture-profile")
                .expect("fixture profile entry")
        }

        /// The compatibility read of the fixture model's profiles on the target.
        fn compatibility_read(
            &self,
        ) -> dotcore_proto::dotcore::model::v1::ListModelProfileCompatibilityResponse {
            self.planning
                .profile_compatibility(
                    Some("fixture-model"),
                    Some(&self.placement),
                    None,
                    Some(&self.inventory),
                    &Default::default(),
                )
                .expect("compatibility on the target")
        }
    }

    /// An idle target running the fixture model: a 32 GiB GPU beside 16 GiB of host memory, or
    /// 8 GiB of unified memory. The model is sized by `sizing`, the body of its sizing block, with
    /// fitted marks on its dedicated and unified classes, and its profile sets a prompt cache of 0
    /// unless sizing derives it.
    fn sized_fixture_target(
        memory_architecture: dotcore_domain::MemoryArchitecture,
        sizing: &str,
    ) -> SizedFixtureTarget {
        fixture_target(memory_architecture, &sized_support(sizing))
    }

    /// The sizing block `sizing` with fitted marks on the dedicated and unified classes.
    fn sized_support(sizing: &str) -> String {
        format!(
            "    sizing:\n{sizing}    hardwareSupport:\n      - hardwareClassId: \"fixture-unified\"\n        evidence:\n          level: FITTED\n          engineReleaseId: \"fixture-engine\"\n          date: 2026-11-01\n        bindingSizing: [{{ bindingId: \"fixture-artifact\" }}]\n      - hardwareClassId: \"fixture-dedicated\"\n        evidence:\n          level: FITTED\n          engineReleaseId: \"fixture-engine\"\n          date: 2026-11-01\n        bindingSizing: [{{ bindingId: \"fixture-artifact\" }}]\n"
        )
    }

    /// Like [`sized_fixture_target`], with no sizing on either class.
    fn unsized_fixture_target(
        memory_architecture: dotcore_domain::MemoryArchitecture,
    ) -> SizedFixtureTarget {
        fixture_target(memory_architecture, UNSIZED_SUPPORT)
    }

    /// Hardware support on the dedicated and unified classes, without sizing.
    const UNSIZED_SUPPORT: &str = "    hardwareSupport:\n      - hardwareClassId: \"fixture-unified\"\n      - hardwareClassId: \"fixture-dedicated\"\n";

    /// The idle target of [`sized_fixture_target`] with `sizing_and_support`, the model's sizing
    /// and hardware support blocks. Beside the dedicated and unified classes, the catalog has a
    /// class for one dedicated device model, and the fixture engine's line keeps a retired release
    /// name.
    fn fixture_target(
        memory_architecture: dotcore_domain::MemoryArchitecture,
        sizing_and_support: &str,
    ) -> SizedFixtureTarget {
        fixture_target_with_free(memory_architecture, sizing_and_support, true)
    }

    /// The target of [`fixture_target`], idle when `free`, or with all its accelerator memory in
    /// use.
    fn fixture_target_with_free(
        memory_architecture: dotcore_domain::MemoryArchitecture,
        sizing_and_support: &str,
        free: bool,
    ) -> SizedFixtureTarget {
        fixture_target_with_catalog(memory_architecture, sizing_and_support, free, |_| {})
    }

    /// The target of [`fixture_target_with_free`], whose catalog `edit_catalog` changes in its
    /// root before it loads.
    fn fixture_target_with_catalog(
        memory_architecture: dotcore_domain::MemoryArchitecture,
        sizing_and_support: &str,
        free: bool,
        edit_catalog: impl FnOnce(&Path),
    ) -> SizedFixtureTarget {
        const GIB: u64 = 1024 * 1024 * 1024;
        let directory = test_directory();
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        let site_path = directory.path().join("site.yaml");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog_root = write_sizing_catalog(directory.path(), &fixture_root);
        for (id, architecture, extra) in [
            ("unified", "UNIFIED", ""),
            ("dedicated", "DEDICATED", ""),
            (
                "device-model",
                "DEDICATED",
                "  deviceModels: [\"fixture-gpu\"]\n",
            ),
        ] {
            fs::write(
                catalog_root.join(format!("hardware-classes/fixture-{id}.yaml")),
                format!(
                    "hardwareClassId: \"fixture-{id}\"\ndisplayName: \"Fixture {id}\"\nselector:\n  accelerators: [\"nvidia\"]\n  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_{architecture}\"\n{extra}"
                ),
            )
            .expect("memory architecture class fixture");
        }
        fs::write(
            catalog_root.join("engine-lines/fixture-engine.yaml"),
            "engineLineId: \"fixture-engine\"\ndefault: \"fixture-engine\"\nretired: [\"fixture-engine-0\"]\n",
        )
        .expect("engine line fixture");
        let source = fs::read_to_string(fixture_root.join("catalog/models/fixture-model.yaml"))
            .expect("model fixture");
        let support = "    hardwareSupport:\n      - hardwareClassId: \"fixture-nvidia\"\n        hardwareRequirements:\n          minimumSystemMemoryBytes: \"1\"\n";
        let profile_values = "      values:\n        - { parameterId: \"prompt-cache-memory-mib\", unsignedInteger: \"0\" }\n";
        assert!(
            source.contains(support) && source.contains(profile_values),
            "model fixture"
        );
        let model = source.replace(support, sizing_and_support).replace(
            profile_values,
            if sizing_and_support.contains("derivedParameters") {
                "      values: []\n"
            } else {
                profile_values
            },
        );
        fs::write(catalog_root.join("models/fixture-model.yaml"), model)
            .expect("memory sizing model fixture");
        if sizing_and_support.contains("derivedParameters") {
            size_fixture_engine_cache_itself(&catalog_root);
        }
        edit_catalog(&catalog_root);
        let catalog = Catalog::load_with_policy(
            &catalog_root,
            OciArtifactPolicy::Development,
            crate::model::engine::declaration_validator(),
        )
        .expect("memory sizing catalog");

        let platform = dotcore_domain::ExecutionPlatform::linux_amd64();
        let (target, _) =
            crate::model::engine::test_support::execution_target_capabilities_with_memory(
                platform.clone(),
                memory_architecture,
            );
        let accelerator = NodeAcceleratorObservation::nvidia("fixture-node", "580.173.02")
            .with_memory_architecture(Some(memory_architecture));
        let accelerator = match memory_architecture {
            dotcore_domain::MemoryArchitecture::Dedicated => accelerator
                .with_device_memory(
                    "GPU-0",
                    Some(32 * GIB),
                    Some(if free { 0 } else { 32 * GIB }),
                )
                .with_host_memory(16 * GIB, 16 * GIB),
            dotcore_domain::MemoryArchitecture::Unified => {
                accelerator.with_host_memory(8 * GIB, if free { 8 * GIB } else { 0 })
            }
        };
        let inventory = TargetCapabilityReconciler::reconcile_now(
            [&target],
            [RuntimePlatformObservation::available(
                "fixture-target",
                platform,
            )],
            [accelerator],
        );
        let placement = ExactPlacement {
            site_node_id: "fixture-node".to_owned(),
            execution_target_id: "fixture-target".to_owned(),
        };
        let planning = PlanningFixture::new(
            site,
            Arc::new(catalog),
            inventory.clone(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );
        SizedFixtureTarget {
            _directory: directory,
            planning,
            inventory,
            placement,
        }
    }

    /// A configuration of a fixture profile's defaults that names `engine_release_id`, none when
    /// empty.
    fn release_configuration(engine_release_id: &str) -> LocalModelDeploymentConfiguration {
        LocalModelDeploymentConfiguration {
            engine_release_id: engine_release_id.to_owned(),
            ..Default::default()
        }
    }

    /// Sizing of [`release_fixture_target`]: 4 KiB per token, established on the line's default
    /// on the dedicated class, and none on the unified class.
    const RELEASE_SIZING: &str = r#"    sizing:
      parameters: { base: 100, rate: 4096, host: 50 }
      estimates:
        acceleratorMemory:
          unit: "bytes"
          equation: "${base} + ${rate} * ${total-context} + ${prompt-cache-memory-mib} * MiB"
        hostMemory: { unit: "bytes", equation: "${host}" }
    hardwareSupport:
      - hardwareClassId: "fixture-dedicated"
        evidence: { level: FITTED, date: 2026-11-01, engineReleaseId: "fixture-engine" }
        bindingSizing: [{ bindingId: "fixture-artifact" }]
      - hardwareClassId: "fixture-unified"
"#;

    /// An idle dedicated target of the fixture model whose engine line holds a default (version
    /// 1, its total context capped below what the target fits), a candidate (version 2) and a release (version 0) that a second profile's
    /// configuration pins, and keeps a retired name. Another line holds a release no
    /// configuration of the model runs. The model is sized by [`RELEASE_SIZING`].
    fn release_fixture_target() -> SizedFixtureTarget {
        release_fixture_target_with(RELEASE_SIZING, "")
    }

    /// [`release_fixture_target`] with the model sized by `sizing` and `line_entries` added to
    /// its engine line.
    fn release_fixture_target_with(sizing: &str, line_entries: &str) -> SizedFixtureTarget {
        fixture_target_with_catalog(
            dotcore_domain::MemoryArchitecture::Dedicated,
            sizing,
            true,
            |root| {
                let release =
                    fs::read_to_string(root.join("engines/fixture.yaml")).expect("engine fixture");
                // The candidate is newer than the default; the pin shares the default's date.
                for (id, version, released_on, digest) in [
                    ("fixture-engine-candidate", "2", "2026-11-20", "a"),
                    ("fixture-engine-pinned", "0", "2026-11-01", "b"),
                    ("other-engine", "1", "2026-11-01", "c"),
                ] {
                    let declaration = release
                        .replace(
                            "engineReleaseId: \"fixture-engine\"",
                            &format!("engineReleaseId: \"{id}\""),
                        )
                        .replace("version: \"1\"", &format!("version: \"{version}\""))
                        .replace(
                            "releasedOn: \"2026-11-01\"",
                            &format!("releasedOn: \"{released_on}\""),
                        )
                        .replace(
                            "artifactId: \"fixture-linux\"",
                            &format!("artifactId: \"{id}-linux\""),
                        )
                        .replace(
                            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                            &digest.repeat(64),
                        );
                    assert_ne!(declaration, release, "engine release fixture");
                    fs::write(root.join(format!("engines/{id}.yaml")), declaration)
                        .expect("engine release fixture");
                }
                // The default holds a smaller total context than the target fits.
                let total_context = "unsignedInteger: { minimum: \"512\", maximum: \"16777216\", unit: \"tokens\" }";
                assert!(release.contains(total_context), "default release fixture");
                fs::write(
                    root.join("engines/fixture.yaml"),
                    release.replace(
                        total_context,
                        "unsignedInteger: { minimum: \"512\", maximum: \"4194304\", unit: \"tokens\" }",
                    ),
                )
                .expect("default engine release fixture");
                fs::write(
                    root.join("engine-lines/fixture-engine.yaml"),
                    format!("engineLineId: \"fixture-engine\"\ndefault: \"fixture-engine\"\ncandidate: \"fixture-engine-candidate\"\npinned: [\"fixture-engine-pinned\"]\nretired: [\"fixture-engine-0\"]\n{line_entries}"),
                )
                .expect("engine line fixture");
                fs::write(
                    root.join("engine-lines/other-engine.yaml"),
                    "engineLineId: \"other-engine\"\ndefault: \"other-engine\"\n",
                )
                .expect("other engine line fixture");

                let path = root.join("models/fixture-model.yaml");
                let model = fs::read_to_string(&path).expect("model fixture");
                let configuration = model
                    .find("  - configurationId: \"fixture-configuration\"")
                    .expect("fixture configuration");
                let profiles = model.find("profiles:\n").expect("fixture profiles");
                let profile = model
                    .find("  - profileId: \"fixture-profile\"")
                    .expect("fixture profile");
                let pinned_configuration = model[configuration..profiles]
                    .replace(
                        "configurationId: \"fixture-configuration\"",
                        "configurationId: \"fixture-pinned-configuration\"",
                    )
                    .replace(
                        "    engineLineId: \"fixture-engine\"\n",
                        "    engineLineId: \"fixture-engine\"\n    pinnedEngineReleaseId: \"fixture-engine-pinned\"\n",
                    );
                let pinned_profile = model[profile..]
                    .replace(
                        "profileId: \"fixture-profile\"",
                        "profileId: \"fixture-pinned-profile\"",
                    )
                    .replace(
                        "configurationIds: [\"fixture-configuration\"]",
                        "configurationIds: [\"fixture-pinned-configuration\"]",
                    );
                assert!(
                    pinned_configuration.contains("pinnedEngineReleaseId")
                        && pinned_profile.contains("fixture-pinned-configuration"),
                    "pinned configuration fixture"
                );
                fs::write(
                    &path,
                    format!(
                        "{}{pinned_configuration}{}{pinned_profile}",
                        &model[..profiles],
                        &model[profiles..]
                    ),
                )
                .expect("pinned model fixture");
            },
        )
    }

    /// Copies the simulated-site fixture, whose NVIDIA target runs Strata, into `directory`.
    fn strata_site(directory: &Path) -> std::path::PathBuf {
        let site_path = directory.join("site.yaml");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site/site.yaml"),
            &site_path,
        )
        .expect("simulated site fixture");
        site_path
    }

    /// A planning fixture over the site at `site_path` and the Strata engine with an API key secret
    /// beside `model`, generating predictable secrets.
    fn strata_planning(site_path: &Path, model: &str) -> PlanningFixture {
        strata_planning_with(
            site_path,
            model,
            crate::test_support::test_secret_generator(),
        )
    }

    /// Like [`strata_planning`], generating secrets with `generator`.
    fn strata_planning_with(
        site_path: &Path,
        model: &str,
        generator: Arc<dyn crate::SecretGenerator>,
    ) -> PlanningFixture {
        let catalog = crate::model::engine::test_support::strata::load_catalog(
            &crate::model::engine::test_support::strata::catalog_engine_with_api_key(),
            model,
        )
        .expect("Strata catalog with an API key");
        PlanningFixture::new(
            SiteRepository::load(site_path, crate::test_support::site_declaration_rules())
                .expect("validated simulated site"),
            Arc::new(catalog),
            fixture_target_capabilities(),
            owner_state(site_path),
            generator,
        )
    }

    /// Counts the secrets requested and returns predictable values.
    #[derive(Default)]
    struct CountingSecretGenerator {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl CountingSecretGenerator {
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl crate::SecretGenerator for CountingSecretGenerator {
        fn generate(&self, length: usize) -> anyhow::Result<String> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Ok(crate::test_support::sequential_secret(n, length))
        }
    }

    fn fixture_placement() -> ExactPlacement {
        ExactPlacement {
            site_node_id: "fixture-node".to_owned(),
            execution_target_id: "fixture-target".to_owned(),
        }
    }

    fn local_snapshot(
        deployment: &ModelDeploymentDeclaration,
    ) -> dotcore_proto::dotcore::model::v1::ResolvedLocalModelDeploymentSnapshot {
        match deployment
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.source.as_ref())
        {
            Some(ModelDeploymentSnapshotSource::Local(local)) => local.clone(),
            _ => panic!("local snapshot"),
        }
    }

    /// The retained string value of `parameter_id`, if any.
    fn secret_of(
        local: &dotcore_proto::dotcore::model::v1::ResolvedLocalModelDeploymentSnapshot,
        parameter_id: &str,
    ) -> Option<String> {
        local
            .engine_parameter_values
            .iter()
            .flat_map(|values| &values.values)
            .find(|value| value.parameter_id == parameter_id)
            .and_then(|value| match value.value.as_ref() {
                Some(EngineParameterValueKind::String(secret)) => Some(secret.clone()),
                _ => None,
            })
    }

    fn secret_value(parameter_id: &str, value: &str) -> ParameterValue {
        ParameterValue {
            parameter_id: parameter_id.to_owned(),
            value: Some(EngineParameterValueKind::String(value.to_owned())),
        }
    }

    fn unsigned_value(parameter_id: &str, value: u64) -> ParameterValue {
        ParameterValue {
            parameter_id: parameter_id.to_owned(),
            value: Some(EngineParameterValueKind::UnsignedInteger(value)),
        }
    }

    /// Loads the simulated-site fixture catalog with its engine declared as package
    /// `engines.llama-cpp.native` of the development source for darwin/arm64 with Apple, and its model
    /// requiring an Apple accelerator.
    fn development_source_darwin_catalog(root: &Path) -> Catalog {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site/catalog");
        let catalog = root.join("catalog");
        let rewrite = |file: &str, from: &str, to: &str| {
            let source = fs::read_to_string(fixture.join(file)).expect("fixture catalog file");
            assert!(source.contains(from), "{file} fixture");
            fs::create_dir_all(catalog.join(file).parent().expect("Catalog directory"))
                .expect("Catalog directory");
            fs::write(catalog.join(file), source.replace(from, to)).expect("Catalog file");
        };
        rewrite(
            "engines/fixture.yaml",
            r#"    oci:
      repository:
        registry: { host: "registry.dotcore.test" }
        name: "fixture"
      digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - platform: { operatingSystem: "linux", architecture: "amd64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580"#,
            r#"    nix: { flake: "self", package: "engines.llama-cpp.native", executable: "llama-server" }
    selectors:
      - platform: { operatingSystem: "darwin", architecture: "arm64" }
        accelerators: ["apple"]"#,
        );
        rewrite(
            "models/fixture-model.yaml",
            r#"hardwareClassId: "fixture-nvidia""#,
            r#"hardwareClassId: "fixture-apple""#,
        );
        rewrite(
            "hardware-classes/fixture-nvidia.yaml",
            r#"hardwareClassId: "fixture-nvidia"
displayName: "Fixture NVIDIA"
selector:
  accelerators: ["nvidia"]"#,
            r#"hardwareClassId: "fixture-apple"
displayName: "Fixture Apple"
selector:
  accelerators: ["apple"]"#,
        );
        dotcore_catalog::test_support::write_single_release_lines(&catalog);
        Catalog::load_with_policy(
            &catalog,
            OciArtifactPolicy::Development,
            crate::model::engine::declaration_validator(),
        )
        .expect("development-source darwin catalog")
    }
}
