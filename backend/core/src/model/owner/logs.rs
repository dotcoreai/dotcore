//! Serves read-only deployment logs for model deployments to the model
//! service, and to the site manager from the node that hosts them.
//!
//! The manager reads a deployment's logs from its hosting node, whatever its
//! lifecycle state and whether that node shares the manager process. The node
//! serves the output of each preparation step it ran for the deployment, then
//! reads or tails the runtime logs of the workload launch rebuilt from its
//! installed view and prepared artifacts, addressed by the launch's container
//! correlation. The configured upstream API keys and base URLs, and the
//! secret engine parameter values of local deployments, are also returned so
//! the caller can redact them from returned log lines.

use std::future::Future;

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::deployment::private::v1::DeploymentOwnerKind;
use dotcore_runtime::{RuntimeLogSource, RuntimeLogSourceHistory, RuntimeLogSourceSelection};

use crate::model::controller::DesiredDeploymentRepository;
use crate::model::owner::InferenceController;
use crate::model::state::CurrentStateRepository;
use crate::{
    deployment_logs::{
        NodeDeploymentLogs, NodeLogRequest, NodeLogSelection, model_steps, step_source,
    },
    management_logs::{
        DeploymentLogError, DeploymentLogFollowQuery, DeploymentLogReadQuery, DeploymentLogStreams,
        ProtectedLogValues,
    },
};

pub(crate) const MODEL_LOG_SOURCE_NAME: &str = "model";

pub(crate) const MODEL_LOG_SOURCE_LABEL: &str = "Model";

/// Read-only owner boundary for one model deployment's runtime diagnostics.
pub trait ModelDeploymentLogController: Send + Sync {
    fn read_deployment_logs(
        &self,
        deployment_id: ModelDeploymentId,
        query: DeploymentLogReadQuery,
    ) -> impl Future<Output = Result<Vec<RuntimeLogSourceHistory>, DeploymentLogError>> + Send;

    fn follow_deployment_logs(
        &self,
        deployment_id: ModelDeploymentId,
        query: DeploymentLogFollowQuery,
    ) -> impl Future<Output = Result<DeploymentLogStreams, DeploymentLogError>> + Send;

    fn protected_log_values(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> impl Future<Output = Result<ProtectedLogValues, DeploymentLogError>> + Send;
}

impl<D, S> ModelDeploymentLogController for InferenceController<D, S>
where
    D: DesiredDeploymentRepository + 'static,
    S: CurrentStateRepository + 'static,
{
    fn read_deployment_logs(
        &self,
        deployment_id: ModelDeploymentId,
        query: DeploymentLogReadQuery,
    ) -> impl Future<Output = Result<Vec<RuntimeLogSourceHistory>, DeploymentLogError>> + Send {
        let shared = self.inner.clone();
        async move {
            let location = locate(&shared, &deployment_id, query.source_names())?;
            location
                .logs
                .read(location.request(&deployment_id), &query)
                .await
        }
    }

    fn follow_deployment_logs(
        &self,
        deployment_id: ModelDeploymentId,
        query: DeploymentLogFollowQuery,
    ) -> impl Future<Output = Result<DeploymentLogStreams, DeploymentLogError>> + Send {
        let shared = self.inner.clone();
        async move {
            let location = locate(&shared, &deployment_id, query.source_names())?;
            location
                .logs
                .follow(location.request(&deployment_id), &query)
                .await
        }
    }

    fn protected_log_values(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> impl Future<Output = Result<ProtectedLogValues, DeploymentLogError>> + Send {
        let shared = self.inner.clone();
        async move {
            let snapshot = shared
                .desired
                .declaration_snapshot()
                .map_err(DeploymentLogError::configuration)?;
            let deployment = snapshot
                .deployments
                .iter()
                .find(|deployment| deployment.model_deployment_id == deployment_id.0)
                .ok_or(DeploymentLogError::NotFound)?;
            let values = deployment
                .upstream_desired_configuration
                .as_ref()
                .into_iter()
                .flat_map(|configuration| {
                    std::iter::once(configuration.api_key.clone()).chain(
                        configuration
                            .endpoint
                            .as_ref()
                            .map(|endpoint| endpoint.base_url.clone()),
                    )
                })
                .chain(
                    crate::model::engine::resolved_launch::secret_engine_parameter_values(
                        deployment,
                    ),
                );
            Ok(ProtectedLogValues::new(values))
        }
    }
}

impl<D, S> InferenceController<D, S> {
    /// Installs the manager's reader of deployment logs on their hosting nodes.
    pub(crate) fn set_node_log_source(&self, logs: NodeDeploymentLogs) {
        *self
            .inner
            .node_logs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(logs);
    }
}

/// The hosting node a deployment's logs are read from, with the owner's selected sources.
struct LogLocation {
    logs: NodeDeploymentLogs,
    node_id: String,

    /// Every source the deployment may have.
    known: Vec<RuntimeLogSource>,

    /// The requested sources, or the workload source when the request names none.
    sources: Vec<RuntimeLogSource>,

    /// Whether the request names no source, so the node answers with every source it holds.
    all: bool,
}

impl LogLocation {
    fn request<'a>(&'a self, deployment_id: &'a ModelDeploymentId) -> NodeLogRequest<'a> {
        NodeLogRequest {
            node_id: &self.node_id,
            owner_kind: DeploymentOwnerKind::Model,
            deployment_id: &deployment_id.0,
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

/// Resolves the hosting node of a declared node-hosted deployment. Upstream deployments have no
/// runtime logs.
fn locate<D, S>(
    shared: &crate::model::owner::ManagerInferenceControllerInner<D, S>,
    deployment_id: &ModelDeploymentId,
    requested_sources: &[String],
) -> Result<LogLocation, DeploymentLogError>
where
    D: DesiredDeploymentRepository,
    S: CurrentStateRepository,
{
    let declared = shared
        .desired
        .model_deployments()
        .map_err(DeploymentLogError::configuration)?
        .into_iter()
        .find(|deployment| deployment.model_deployment_id == deployment_id.0)
        .ok_or(DeploymentLogError::NotFound)?;
    if crate::model::controller::is_upstream_deployment(&declared) {
        return Err(DeploymentLogError::UnsupportedDeployment);
    }
    let known = model_steps()
        .iter()
        .map(step_source)
        .chain([model_source()])
        .collect::<Vec<_>>();
    let all = requested_sources.is_empty();
    let sources = if all {
        vec![model_source()]
    } else {
        select_sources(requested_sources, &known)?
            .sources()
            .to_vec()
    };
    let Some(logs) = shared
        .node_logs
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    else {
        return Err(DeploymentLogError::NotFound);
    };
    let node_id = declared
        .placement
        .map(|placement| placement.site_node_id)
        .ok_or(DeploymentLogError::NotFound)?;
    Ok(LogLocation {
        logs,
        node_id,
        known,
        sources,
        all,
    })
}

pub(in crate::model) fn model_source() -> RuntimeLogSource {
    RuntimeLogSource {
        name: MODEL_LOG_SOURCE_NAME.to_owned(),
        label: MODEL_LOG_SOURCE_LABEL.to_owned(),
    }
}

pub(in crate::model) fn select_sources(
    requested: &[String],
    declared: &[RuntimeLogSource],
) -> Result<RuntimeLogSourceSelection, DeploymentLogError> {
    let selected = if requested.is_empty() {
        declared.to_vec()
    } else {
        requested
            .iter()
            .map(|name| {
                declared
                    .iter()
                    .find(|source| source.name == *name)
                    .cloned()
                    .ok_or(DeploymentLogError::InvalidSource)
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    RuntimeLogSourceSelection::new(selected).map_err(DeploymentLogError::configuration)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use dotcore_domain::{clock::SystemClock, timing::Timing};

    use super::*;
    use crate::model::controller::test_support::{
        TestCurrent, TestDesired, test_strata_desired_deployment_with_api_key,
        valid_upstream_desired_deployment,
    };

    #[tokio::test]
    async fn protected_values_are_fresh_owner_values_and_never_projected_as_identity() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let mut upstream = valid_upstream_desired_deployment();
        upstream.model_deployment_id = "private-upstream".to_owned();
        let configuration = upstream
            .upstream_desired_configuration
            .as_mut()
            .expect("configuration");
        configuration.api_key = "first-secret".to_owned();
        configuration.endpoint.as_mut().expect("endpoint").base_url =
            "https://private.example/v1".to_owned();
        desired
            .state
            .lock()
            .expect("desired")
            .model_deployments
            .extend([
                upstream,
                test_strata_desired_deployment_with_api_key("fixture-model", "local-engine-key"),
            ]);
        let controller = InferenceController::new(
            desired.clone(),
            TestCurrent::new(calls),
            crate::model::controller::test_support::test_target_capability_source(),
            Timing::test().model,
            Arc::new(SystemClock),
        )
        .expect("model owner");
        let id = ModelDeploymentId("private-upstream".to_owned());

        let first = controller
            .protected_log_values(id.clone())
            .await
            .expect("protected values");
        desired.state.lock().expect("desired").model_deployments[0]
            .upstream_desired_configuration
            .as_mut()
            .expect("configuration")
            .api_key = "replacement-secret".to_owned();
        let replacement = controller
            .protected_log_values(id)
            .await
            .expect("fresh protected values");
        let local = controller
            .protected_log_values(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("local protected values");

        // Protected values are kept longest first.
        assert_eq!(
            first.values(),
            [
                b"https://private.example/v1".to_vec(),
                b"first-secret".to_vec()
            ]
        );
        assert_eq!(
            replacement.values(),
            [
                b"https://private.example/v1".to_vec(),
                b"replacement-secret".to_vec()
            ]
        );
        assert!(
            replacement
                .values()
                .iter()
                .all(|value| value != b"private-upstream")
        );
        assert_eq!(local.values(), [b"local-engine-key".to_vec()]);
    }
}
