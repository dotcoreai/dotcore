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
