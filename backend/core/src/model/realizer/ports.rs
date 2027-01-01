//! The ports a node-local realizer consumes: its read-only model input and the completion
//! boundary that returns cleanup evidence.

use std::sync::Arc;

use dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration;
use dotcore_site::repository::{ModelSiteSnapshot, SiteRepositoryError};
use tokio::sync::Notify;

use crate::model::lifecycle::ModelLifecycleError;

/// Read-only, typed model-owner input consumed by a node-local reconciler.
///
/// Implementations expose only the exact execution targets and declarations assigned to the
/// reconciler. They cannot accept management mutations or project public status.
pub(crate) trait ModelRealizationInput: Send + Sync {
    fn assignment(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<dotcore_proto::dotcore::model::private::v1::ModelAssignment, SiteRepositoryError>;

    fn declaration_snapshot(&self) -> Result<ModelSiteSnapshot, SiteRepositoryError>;

    fn model_deployments(&self) -> Result<Vec<ModelDeploymentDeclaration>, SiteRepositoryError>;

    fn register_change_listener(&self) -> Arc<Notify>;

    /// Local deployments withheld from [`Self::model_deployments`] until their development engine
    /// is pinned on this node. Only a node input withholds any.
    fn withheld_deployments(&self) -> Result<Vec<ModelDeploymentDeclaration>, SiteRepositoryError> {
        Ok(Vec::new())
    }

    /// Node-local engine launch pinning of a node input; `None` where the owner retains every
    /// launch identity.
    fn launch_pinning(&self) -> Option<&crate::model::realizer::launch_pins::NodeLaunchPinning> {
        None
    }
}

/// Completion boundary through which a node-local reconciler returns cleanup evidence.
pub(crate) trait ModelRealizationResults: Send + Sync {
    fn confirm_cleanup(
        &self,
        deployment: &ModelDeploymentDeclaration,
        realization_generation: Option<u64>,
    ) -> Result<(), ModelLifecycleError>;

    /// Reports whether confirming cleanup also removes the deployment's current record in the
    /// same state transaction, so the reconciler must not remove that record separately first.
    fn cleanup_removes_current_state(&self) -> bool {
        false
    }

    /// Reports whether cleanup of this exact deployment generation is already confirmed and
    /// retained, so a teardown still present in the input needs no further operational state.
    fn cleanup_confirmed(
        &self,
        _deployment: &ModelDeploymentDeclaration,
    ) -> Result<bool, ModelLifecycleError> {
        Ok(false)
    }
}
