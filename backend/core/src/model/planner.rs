//! Model planning: turns an operator's catalog selection into the deployment a preview shows or a
//! creation accepts, without changing any state.
//!
//! The planner holds only the catalog. Every call takes the planning inputs gathered for it (the
//! site's declarations and targets, what the targets were observed to have, and what each node's
//! memory already holds), so the same inputs always give the same answer.

use std::sync::Arc;

use dotcore_catalog::{Catalog, CatalogModelId};
use dotcore_proto::dotcore::{
    catalog::v1::ModelParallelShape,
    deployment::v1::ExactPlacement,
    model::v1::{
        LocalModelDeploymentConfiguration, ModelDeploymentDeclaration, ModelDeploymentDesiredState,
        ModelDeploymentLifecycleTransition, ModelDeploymentSnapshot,
        ResolvedLocalModelDeploymentSnapshot,
        model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
    },
    site::v1::ExecutionTarget,
};
use dotcore_site::{
    node::target_inventory::TargetCapabilityInventory, repository::ModelSiteSnapshot,
};

use super::declaration_error::{ModelDeclarationRepositoryError, launch_resolution_error};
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
/// capabilities observed for it when there are any, and what the workloads of each node hold of
/// its memory.
pub(crate) struct PlanningInputs {
    pub(crate) site: ModelSiteSnapshot,
    pub(crate) inventory: Option<TargetCapabilityInventory>,
    pub(crate) workloads: NodeWorkloads,
}

impl ModelPlanner {
    pub(crate) fn new(catalog: Arc<Catalog>) -> Self {
        Self { catalog }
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
        let inventory = inputs.inventory.as_ref().ok_or_else(|| {
            ModelDeclarationRepositoryError::TargetCapability(Box::new(
                TargetCapabilitySelectionError::MissingObservation {
                    execution_target_id: target.execution_target_id.clone(),
                },
            ))
        })?;
        let mut selected = select_target_capabilities(target, inventory)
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
}

/// What a deployment declaration is resolved for.
enum ResolutionPurpose<'a> {
    /// A deployment being created, which launches and gets its missing secrets from the
    /// generator.
    Creation(&'a dyn SecretGenerator),

    /// A preview of one, which never launches.
    Preview,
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
