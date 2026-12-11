//! Read-only application deployment-log resolution from current immutable launch declarations.
//!
//! The manager reads a deployment's logs from its hosting node, in process for the node sharing
//! its process and over the private deployment-log service otherwise.

use std::sync::Arc;

use anyhow::anyhow;
use dotcore_proto::dotcore::deployment::private::v1::DeploymentOwnerKind;
use dotcore_runtime::{RuntimeLogSource, RuntimeLogSourceHistory};
use futures_util::future::BoxFuture;

use super::{ApplicationController, ApplicationOwner};
use crate::application::log_sources::{select_sources, service_sources, step_sources};
use crate::{
    deployment_logs::{NodeDeploymentLogs, NodeLogRequest, NodeLogSelection, step_source},
    management_logs::{
        DeploymentLogError, DeploymentLogFollowQuery, DeploymentLogReadQuery, DeploymentLogStreams,
        ProtectedLogValues,
    },
};

/// Read-only owner boundary for one application deployment's runtime diagnostics.
pub trait ApplicationDeploymentLogController: Send + Sync {
    fn read_deployment_logs(
        &self,
        deployment_id: String,
        query: DeploymentLogReadQuery,
    ) -> BoxFuture<'_, Result<Vec<RuntimeLogSourceHistory>, DeploymentLogError>>;

    fn follow_deployment_logs(
        &self,
        deployment_id: String,
        query: DeploymentLogFollowQuery,
    ) -> BoxFuture<'_, Result<DeploymentLogStreams, DeploymentLogError>>;

    fn protected_log_values(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ProtectedLogValues, DeploymentLogError>>;
}

impl ApplicationDeploymentLogController for ApplicationController {
    fn read_deployment_logs(
        &self,
        deployment_id: String,
        query: DeploymentLogReadQuery,
    ) -> BoxFuture<'_, Result<Vec<RuntimeLogSourceHistory>, DeploymentLogError>> {
        let shared = Arc::clone(&self.owner);
        Box::pin(async move {
            let location = locate(&shared, &deployment_id, query.source_names())?;
            location
                .logs
                .read(location.request(&deployment_id), &query)
                .await
        })
    }

    fn follow_deployment_logs(
        &self,
        deployment_id: String,
        query: DeploymentLogFollowQuery,
    ) -> BoxFuture<'_, Result<DeploymentLogStreams, DeploymentLogError>> {
        let shared = Arc::clone(&self.owner);
        Box::pin(async move {
            let location = locate(&shared, &deployment_id, query.source_names())?;
            location
                .logs
                .follow(location.request(&deployment_id), &query)
                .await
        })
    }

    /// The hosting node redacts its secret values before entries leave it, so the owner adds
    /// none.
    fn protected_log_values(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ProtectedLogValues, DeploymentLogError>> {
        let shared = Arc::clone(&self.owner);
        Box::pin(async move {
            locate(&shared, &deployment_id, &[])?;
            Ok(ProtectedLogValues::default())
        })
    }
}

/// The hosting node of a deployment, the reader that reaches it, and the selected sources.
struct LogLocation {
    logs: NodeDeploymentLogs,
    node_id: String,

    /// Every source the deployment may have: its services and their preparation steps.
    known: Vec<RuntimeLogSource>,

    /// The requested sources, or the services when the request names none.
    sources: Vec<RuntimeLogSource>,

    /// Whether the request names no source, so the node answers with every source it holds.
    all: bool,
}

impl LogLocation {
    fn request<'a>(&'a self, deployment_id: &'a str) -> NodeLogRequest<'a> {
        NodeLogRequest {
            node_id: &self.node_id,
            owner_kind: DeploymentOwnerKind::Application,
            deployment_id,
            selection: if self.all {
                NodeLogSelection::All {
                    known: &self.known,
                    defaults: &self.sources,
                }
            } else {
                NodeLogSelection::Named(&self.sources)
            },
        }
    }
}

/// Resolves the node hosting a deployment and the sources selected among its services.
fn locate(
    shared: &ApplicationOwner,
    deployment_id: &str,
    requested_sources: &[String],
) -> Result<LogLocation, DeploymentLogError> {
    let snapshot = shared
        .desired
        .snapshot()
        .map_err(DeploymentLogError::configuration)?;
    let deployment = snapshot
        .deployments
        .iter()
        .find(|deployment| deployment.application_deployment_id == deployment_id)
        .ok_or(DeploymentLogError::NotFound)?;
    let node_id = deployment
        .placement
        .as_ref()
        .ok_or_else(|| {
            DeploymentLogError::configuration(anyhow!("Application exact placement is missing"))
        })?
        .site_node_id
        .clone();
    let services = service_sources(deployment)?;
    let known = services
        .iter()
        .cloned()
        .chain(step_sources(&services).iter().map(step_source))
        .collect::<Vec<_>>();
    let all = requested_sources.is_empty();
    let sources = if all {
        services
    } else {
        select_sources(&known, requested_sources)?
            .sources()
            .to_vec()
    };
    let logs = shared.node_logs.clone();
    Ok(LogLocation {
        logs,
        node_id,
        known,
        sources,
        all,
    })
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU16, path::Path};

    use dotcore_proto::dotcore::application::v1::ApplicationDeploymentDesiredState;
    use dotcore_runtime::RuntimeBackendError;
    use dotcore_site::store::InMemoryCurrentState;

    use super::*;
    use crate::application::test_support::{
        TestApplicationDeclarationRepository, deployment, owner_controller,
    };

    #[tokio::test]
    async fn logs_are_read_from_the_hosting_node() {
        let desired = TestApplicationDeclarationRepository::open(Path::new("/unused"), "site-one")
            .expect("desired repository");
        let controller = owner_controller(
            desired.clone(),
            InMemoryCurrentState::new("site-one").expect("current state"),
        );
        let mut remote = deployment(ApplicationDeploymentDesiredState::Present);
        remote.placement.as_mut().expect("placement").site_node_id = "node-two".to_owned();
        desired.seed(remote);
        let query = || {
            DeploymentLogReadQuery::new(
                Vec::new(),
                dotcore_runtime::RuntimeLogQuery::new(NonZeroU16::new(2).expect("limit"), None)
                    .expect("query"),
            )
        };

        let histories = controller
            .read_deployment_logs("open-webui-1".to_owned(), query())
            .await
            .expect("a disconnected node is not an error");
        let follow = controller
            .follow_deployment_logs(
                "open-webui-1".to_owned(),
                DeploymentLogFollowQuery::new(
                    Vec::new(),
                    Default::default(),
                    tokio_util::sync::CancellationToken::new(),
                ),
            )
            .await;
        let invalid = controller
            .read_deployment_logs(
                "open-webui-1".to_owned(),
                DeploymentLogReadQuery::new(
                    vec!["node".to_owned()],
                    dotcore_runtime::RuntimeLogQuery::new(NonZeroU16::new(2).expect("limit"), None)
                        .expect("query"),
                ),
            )
            .await;
        let protected = controller
            .protected_log_values("open-webui-1".to_owned())
            .await
            .expect("protected values");

        assert_eq!(
            histories
                .iter()
                .map(|history| (
                    history.source.name.as_str(),
                    matches!(
                        history.result,
                        Err(RuntimeBackendError::RemoteLogUnavailable)
                    )
                ))
                .collect::<Vec<_>>(),
            [("web", true)]
        );
        assert!(
            matches!(follow, Err(DeploymentLogError::NodeUnavailable)),
            "a follow fails while its node is unreachable"
        );
        assert!(matches!(invalid, Err(DeploymentLogError::InvalidSource)));
        assert_eq!(protected, ProtectedLogValues::default());
    }
}
