//! Lifecycle interface of the application owner that the application service calls, and the
//! port through which the service gathers what the application targets read needs.

use dotcore_proto::dotcore::{
    application::v1::{ApplicationDeployment, CreateApplicationDeploymentRequest},
    catalog::v1::{Application, ParameterValue},
    site::v1::ExecutionTarget,
};
use dotcore_site::node::target_inventory::TargetCapabilityInventory;
use futures_util::future::BoxFuture;

use crate::application::errors::ApplicationLifecycleError;

/// Active apps-controller interface used by the application service edge.
pub trait ApplicationLifecycleController: Send + Sync {
    fn list_deployments(
        &self,
    ) -> BoxFuture<'_, Result<Vec<ApplicationDeployment>, ApplicationLifecycleError>>;

    fn get_deployment(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>>;

    /// Returns the value of one secret parameter the deployment holds, which its projection
    /// withholds.
    fn reveal_secret(
        &self,
        deployment_id: String,
        parameter_id: String,
    ) -> BoxFuture<'_, Result<String, ApplicationLifecycleError>>;

    fn create_deployment(
        &self,
        request: CreateApplicationDeploymentRequest,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>>;

    fn remove_deployment(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>>;

    fn update_metadata(
        &self,
        deployment_id: String,
        patch: dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>>;

    fn pause_deployment(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>>;

    fn resume_deployment(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>>;
}

/// What the application targets read needs from the application owner: the catalog application,
/// the site's execution targets and manager node, the current target observations and the
/// application deployments.
pub(crate) struct ApplicationTargetInputs {
    pub(crate) application: Application,
    pub(crate) execution_targets: Vec<ExecutionTarget>,

    /// The node of the site manager, when the site has one.
    pub(crate) site_manager_node_id: Option<String>,
    pub(crate) inventory: TargetCapabilityInventory,
    pub(crate) deployments: Vec<ApplicationDeployment>,
}

/// Gathers the inputs of the application targets read from the application owner. The read is
/// advisory and never waits for a lifecycle operation in progress.
pub(crate) trait ApplicationPlanningInputs: Send + Sync {
    /// Returns how the declared app login will start at this site, without resolving secrets.
    fn deployment_login(
        &self,
        application_id: &str,
    ) -> Result<ApplicationDeploymentLogin, ApplicationLifecycleError>;
    /// Returns the inputs for the catalog application `application_id`, or `None` when the target
    /// observations are unavailable, which leaves nothing to list.
    fn planning_inputs<'a>(
        &'a self,
        application_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ApplicationTargetInputs>, ApplicationLifecycleError>>;
}

/// The app's own login capability, resolved to the switch's default when configurable.
pub(crate) enum ApplicationDeploymentLogin {
    Switch(ParameterValue),

    AlwaysOn,

    None,
}
