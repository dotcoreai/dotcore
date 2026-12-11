//! Lifecycle interface of the application owner that the application service calls.

use dotcore_proto::dotcore::application::v1::{
    ApplicationDeployment, ApplicationTargetOption, CreateApplicationDeploymentRequest,
};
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

    /// Lists the application targets that can take a catalog application now, best first. The
    /// read is advisory and never waits for a lifecycle operation in progress.
    fn list_targets(
        &self,
        application_id: String,
    ) -> BoxFuture<'_, Result<Vec<ApplicationTargetOption>, ApplicationLifecycleError>>;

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
