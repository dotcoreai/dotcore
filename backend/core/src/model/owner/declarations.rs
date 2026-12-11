//! The owner's declaration authority: the repository trait through which the owner accepts and
//! mutates model declarations, and its implementations for the site's declaration repository.

use std::{collections::BTreeSet, sync::Arc};

use dotcore_proto::dotcore::model::v1::{
    CreateUpstreamModelDeploymentRequest, ModelDeploymentDeclaration,
    UpstreamModelDesiredConfiguration,
};
use dotcore_site::{
    node::target_inventory::TargetCapabilityInventory,
    repository::{ModelSiteSnapshot, SiteRepositoryError},
};
use tokio::sync::Notify;

use crate::model::{
    declaration_error::ModelDeclarationRepositoryError, domain::ModelDeploymentExposureIntent,
};
use crate::model::{lifecycle::ModelLifecycleError, realizer::ModelRealizationInput};

/// Receives every deployment ID declared by the complete authoritative intent.
pub(crate) type DeclaredDeploymentIds<'a> =
    dyn FnMut(&BTreeSet<String>) -> Result<(), ModelLifecycleError> + 'a;

/// Manager-owned model declaration acceptance and mutation authority.
///
/// Implementations persist accepted declarations in the authoritative site. Node-local
/// reconciliation receives only [`ModelRealizationInput`] and cannot call these methods.
pub(crate) trait DesiredDeploymentRepository: ModelRealizationInput {
    fn replace_target_capabilities(&self, _inventory: TargetCapabilityInventory) {}

    /// Runs `read` with every declared deployment ID while holding the declaration guard, so no
    /// declaration mutation can interleave with it.
    fn with_declared_deployment_ids(
        &self,
        read: &mut DeclaredDeploymentIds<'_>,
    ) -> Result<(), ModelLifecycleError>;

    /// Accepts a local deployment, resolved beside what `workloads` hold of each node's memory.
    #[expect(
        clippy::too_many_arguments,
        reason = "a creation names the selection, its placement, exposure and name, and the memory in use"
    )]
    fn load_model(
        &self,
        model_id: &str,
        profile_id: &str,
        placement: &dotcore_proto::dotcore::deployment::v1::ExactPlacement,
        configuration: &dotcore_proto::dotcore::model::v1::LocalModelDeploymentConfiguration,
        exposure: &ModelDeploymentExposureIntent,
        name: Option<&str>,
        workloads: &crate::capacity::NodeWorkloads,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError>;

    fn load_upstream_model(
        &self,
        _request: &CreateUpstreamModelDeploymentRequest,
        _exposure: &ModelDeploymentExposureIntent,
        _name: Option<&str>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        Err(ModelDeclarationRepositoryError::InvalidState(
            "Upstream model declarations are unavailable",
        ))
    }

    fn update_metadata(
        &self,
        _deployment_id: &str,
        _patch: &dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        Err(ModelDeclarationRepositoryError::InvalidState(
            "Model deployment metadata updates are unavailable",
        ))
    }

    fn update_upstream_model(
        &self,
        _deployment_id: &str,
        _replacement: &UpstreamModelDesiredConfiguration,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        Err(ModelDeclarationRepositoryError::InvalidState(
            "Upstream model declarations are unavailable",
        ))
    }

    fn unload_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError>;

    fn pause_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError>;

    fn resume_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError>;

    /// Removes a deployment whose teardown is finalized only while its declaration still matches
    /// that exact teardown; no path removes a deployment by identity alone.
    fn finalize_teardown(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<(), ModelDeclarationRepositoryError>;
}

impl ModelRealizationInput for crate::model::repository::ModelDeclarationRepository {
    fn declaration_snapshot(&self) -> Result<ModelSiteSnapshot, SiteRepositoryError> {
        self.snapshot()
    }

    fn model_deployments(&self) -> Result<Vec<ModelDeploymentDeclaration>, SiteRepositoryError> {
        Ok(self.snapshot()?.deployments)
    }

    fn register_change_listener(&self) -> Arc<Notify> {
        self.site_repository().register_change_listener()
    }
}

impl DesiredDeploymentRepository for crate::model::repository::ModelDeclarationRepository {
    fn replace_target_capabilities(&self, inventory: TargetCapabilityInventory) {
        self.replace_target_capabilities(inventory);
    }

    fn with_declared_deployment_ids(
        &self,
        read: &mut DeclaredDeploymentIds<'_>,
    ) -> Result<(), ModelLifecycleError> {
        self.site_repository()
            .with_model_deployments(|deployments| {
                read(
                    &deployments
                        .iter()
                        .map(|deployment| deployment.model_deployment_id.clone())
                        .collect(),
                )
            })
            .map_err(ModelLifecycleError::SiteRepository)?
    }

    fn load_model(
        &self,
        model_id: &str,
        profile_id: &str,
        placement: &dotcore_proto::dotcore::deployment::v1::ExactPlacement,
        configuration: &dotcore_proto::dotcore::model::v1::LocalModelDeploymentConfiguration,
        exposure: &ModelDeploymentExposureIntent,
        name: Option<&str>,
        workloads: &crate::capacity::NodeWorkloads,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        self.load_model(
            model_id,
            profile_id,
            placement,
            configuration,
            exposure,
            name,
            workloads,
        )
    }

    fn load_upstream_model(
        &self,
        request: &CreateUpstreamModelDeploymentRequest,
        exposure: &ModelDeploymentExposureIntent,
        name: Option<&str>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        self.load_upstream_model(request, exposure, name)
    }

    fn update_metadata(
        &self,
        deployment_id: &str,
        patch: &dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        self.update_metadata(deployment_id, patch)
    }

    fn update_upstream_model(
        &self,
        deployment_id: &str,
        replacement: &UpstreamModelDesiredConfiguration,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        self.update_upstream_model(deployment_id, replacement)
    }

    fn unload_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        self.unload_model(deployment_id)
    }

    fn pause_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        self.pause_model(deployment_id)
    }

    fn resume_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationRepositoryError> {
        self.resume_model(deployment_id)
    }

    fn finalize_teardown(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<(), ModelDeclarationRepositoryError> {
        self.finalize_teardown(declaration)
    }
}
