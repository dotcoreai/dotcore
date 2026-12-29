//! The site reads and writes that deploying one application makes, behind one seam.
//!
//! Every app deploy command reaches the site manager through this seam: the catalog
//! applications, the targets that can take one now, the site's configured targets for their
//! names and devices, the inference routes an app can link, and the deployment's creation. The
//! running manager serves them; tests drive the deploy flows against a fake site instead.

use dotcore_proto::dotcore::{
    application::v1::{
        ApplicationDeployment, ApplicationTargetOption, CreateApplicationDeploymentRequest,
        GetApplicationDeploymentDefaultsRequest, GetApplicationDeploymentDefaultsResponse,
        ListApplicationTargetsRequest,
    },
    catalog::v1::{Application, ListApplicationsRequest},
    inference::v1::{InferenceRouteView, ListRoutesRequest},
    site::v1::{ConfiguredExecutionTarget, ListConfiguredExecutionTargetsRequest},
};
use futures_util::future::BoxFuture;
use tonic::Status;

use crate::management::Manager;

/// What an application deployment asks of the site, each call answering as the management API
/// does.
pub(super) trait AppSite: Sync {
    /// The catalog applications.
    fn list_applications(&self) -> BoxFuture<'_, Result<Vec<Application>, Status>>;

    /// The targets that can take the application now, best first.
    fn application_targets(
        &self,
        application_id: String,
    ) -> BoxFuture<'_, Result<Vec<ApplicationTargetOption>, Status>>;

    /// Site-resolved deployment defaults and warnings.
    fn deployment_defaults(
        &self,
        application_id: String,
    ) -> BoxFuture<'_, Result<GetApplicationDeploymentDefaultsResponse, Status>>;
    /// Every configured execution target, with its names and devices.
    fn configured_targets(&self) -> BoxFuture<'_, Result<Vec<ConfiguredExecutionTarget>, Status>>;

    /// The site's inference routes.
    fn list_routes(&self) -> BoxFuture<'_, Result<Vec<InferenceRouteView>, Status>>;

    /// Creates the deployment and returns it as accepted.
    fn create(
        &self,
        request: CreateApplicationDeploymentRequest,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, Status>>;
}

impl AppSite for Manager {
    fn list_applications(&self) -> BoxFuture<'_, Result<Vec<Application>, Status>> {
        Box::pin(async move {
            Ok(self
                .catalog()
                .list_applications(ListApplicationsRequest {})
                .await?
                .into_inner()
                .applications)
        })
    }

    fn application_targets(
        &self,
        application_id: String,
    ) -> BoxFuture<'_, Result<Vec<ApplicationTargetOption>, Status>> {
        Box::pin(async move {
            Ok(self
                .applications()
                .list_application_targets(ListApplicationTargetsRequest { application_id })
                .await?
                .into_inner()
                .targets)
        })
    }

    fn deployment_defaults(
        &self,
        application_id: String,
    ) -> BoxFuture<'_, Result<GetApplicationDeploymentDefaultsResponse, Status>> {
        Box::pin(async move {
            Ok(self
                .applications()
                .get_application_deployment_defaults(GetApplicationDeploymentDefaultsRequest {
                    application_id,
                })
                .await?
                .into_inner())
        })
    }
    fn configured_targets(&self) -> BoxFuture<'_, Result<Vec<ConfiguredExecutionTarget>, Status>> {
        Box::pin(async move {
            Ok(self
                .site()
                .list_configured_execution_targets(ListConfiguredExecutionTargetsRequest {})
                .await?
                .into_inner()
                .execution_targets)
        })
    }

    fn list_routes(&self) -> BoxFuture<'_, Result<Vec<InferenceRouteView>, Status>> {
        Box::pin(async move {
            Ok(self
                .routes()
                .list_routes(ListRoutesRequest {})
                .await?
                .into_inner()
                .routes)
        })
    }

    fn create(
        &self,
        request: CreateApplicationDeploymentRequest,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, Status>> {
        Box::pin(async move {
            self.applications()
                .create_application_deployment(request)
                .await?
                .into_inner()
                .deployment
                .ok_or_else(|| Status::internal("the manager returned no created deployment"))
        })
    }
}
