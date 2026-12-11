//! Lifecycle interface of the application owner that the application service calls.

use std::future::Future;

use dotcore_proto::dotcore::application::v1::{
    ApplicationDeployment, CreateApplicationDeploymentRequest, ListApplicationDeploymentsResponse,
    ListApplicationTargetsResponse,
};

use crate::application::errors::ApplicationLifecycleError;

/// Active apps-controller interface used by the application service edge.
pub trait ApplicationLifecycleController: Send + Sync {
    fn list_deployments(
        &self,
    ) -> impl Future<Output = Result<ListApplicationDeploymentsResponse, ApplicationLifecycleError>> + Send;

    fn get_deployment(
        &self,
        deployment_id: String,
    ) -> impl Future<Output = Result<ApplicationDeployment, ApplicationLifecycleError>> + Send;

    /// Lists the application targets that can take a catalog application now, best first. The
    /// read is advisory and never waits for a lifecycle operation in progress.
    fn list_targets(
        &self,
        application_id: String,
    ) -> impl Future<Output = Result<ListApplicationTargetsResponse, ApplicationLifecycleError>> + Send;

    fn create_deployment(
        &self,
        request: CreateApplicationDeploymentRequest,
    ) -> impl Future<Output = Result<ApplicationDeployment, ApplicationLifecycleError>> + Send;

    fn remove_deployment(
        &self,
        deployment_id: String,
    ) -> impl Future<Output = Result<ApplicationDeployment, ApplicationLifecycleError>> + Send;

    fn update_metadata(
        &self,
        deployment_id: String,
        patch: dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> impl Future<Output = Result<ApplicationDeployment, ApplicationLifecycleError>> + Send;

    fn pause_deployment(
        &self,
        deployment_id: String,
    ) -> impl Future<Output = Result<ApplicationDeployment, ApplicationLifecycleError>> + Send;

    fn resume_deployment(
        &self,
        deployment_id: String,
    ) -> impl Future<Output = Result<ApplicationDeployment, ApplicationLifecycleError>> + Send;
}
