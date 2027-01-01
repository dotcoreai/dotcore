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

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::deployment::private::v1::DeploymentOwnerKind;
use dotcore_runtime::RuntimeLogSourceHistory;
use futures_util::future::BoxFuture;

use crate::model::log_sources::model_source;
use crate::model::owner::InferenceController;
use crate::{
    deployment_logs::{LogLocation, LogSelection, model_steps, step_source},
    management_logs::{
        DeploymentLogError, DeploymentLogFollowQuery, DeploymentLogReadQuery, DeploymentLogStreams,
        ProtectedLogValues,
    },
};

/// Read-only owner boundary for one model deployment's runtime diagnostics.
pub trait ModelDeploymentLogController: Send + Sync {
    fn read_deployment_logs(
        &self,
        deployment_id: ModelDeploymentId,
        query: DeploymentLogReadQuery,
    ) -> BoxFuture<'_, Result<Vec<RuntimeLogSourceHistory>, DeploymentLogError>>;

    fn follow_deployment_logs(
        &self,
        deployment_id: ModelDeploymentId,
        query: DeploymentLogFollowQuery,
    ) -> BoxFuture<'_, Result<DeploymentLogStreams, DeploymentLogError>>;

    fn protected_log_values(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> BoxFuture<'_, Result<ProtectedLogValues, DeploymentLogError>>;
}

impl ModelDeploymentLogController for InferenceController {
    fn read_deployment_logs(
        &self,
        deployment_id: ModelDeploymentId,
        query: DeploymentLogReadQuery,
    ) -> BoxFuture<'_, Result<Vec<RuntimeLogSourceHistory>, DeploymentLogError>> {
        let shared = self.inner.clone();
        Box::pin(async move {
            let location = locate(&shared, &deployment_id, query.source_names())?;
            location.read(&deployment_id.0, &query).await
        })
    }

    fn follow_deployment_logs(
        &self,
        deployment_id: ModelDeploymentId,
        query: DeploymentLogFollowQuery,
    ) -> BoxFuture<'_, Result<DeploymentLogStreams, DeploymentLogError>> {
        let shared = self.inner.clone();
        Box::pin(async move {
            let location = locate(&shared, &deployment_id, query.source_names())?;
            location.follow(&deployment_id.0, &query).await
        })
    }

    fn protected_log_values(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> BoxFuture<'_, Result<ProtectedLogValues, DeploymentLogError>> {
        let shared = self.inner.clone();
        Box::pin(async move {
            let snapshot = shared
                .desired
                .declaration_snapshot()
                .map_err(DeploymentLogError::configuration)?;
            let deployment = snapshot
                .deployments
                .iter()
                .find(|deployment| deployment.model_deployment_id == deployment_id.0)
                .ok_or(DeploymentLogError::NotFound)?;
            let private = shared
                .desired
                .private_values(deployment)
                .map_err(DeploymentLogError::configuration)?;
            let values = private
                .parameters
                .into_iter()
                .map(|p| p.value)
                .chain(
                    private
                        .upstream
                        .into_iter()
                        .flat_map(|c| c.api_key.into_iter().chain(c.tailcat_address)),
                )
                .chain(
                    deployment
                        .upstream_desired_configuration
                        .iter()
                        .filter_map(|c| c.endpoint.as_ref().map(|e| e.base_url.clone())),
                )
                .chain(private.launch_inputs.into_iter().flat_map(|inputs| {
                    dotcore_catalog::launch_argument_secrets(&inputs.custom_arguments, None)
                        .map(str::to_owned)
                        .chain(inputs.literals.iter().map(|l| l.value.clone()))
                        .collect::<Vec<_>>()
                }));
            Ok(ProtectedLogValues::new(values))
        })
    }
}

/// Resolves the hosting node of a declared node-hosted deployment and the sources selected among
/// its preparation steps and workload. Upstream deployments have no runtime logs.
fn locate(
    shared: &crate::model::owner::ModelOwner,
    deployment_id: &ModelDeploymentId,
    requested_sources: &[String],
) -> Result<LogLocation, DeploymentLogError> {
    let declared = shared
        .desired
        .model_deployments()
        .map_err(DeploymentLogError::configuration)?
        .into_iter()
        .find(|deployment| deployment.model_deployment_id == deployment_id.0)
        .ok_or(DeploymentLogError::NotFound)?;
    if crate::model::lifecycle::is_upstream_deployment(&declared) {
        return Err(DeploymentLogError::UnsupportedDeployment);
    }
    let known = model_steps()
        .iter()
        .map(step_source)
        .chain([model_source()])
        .collect::<Vec<_>>();
    let selection = LogSelection::new(known, vec![model_source()], requested_sources)?;
    let node_id = declared
        .placement
        .map(|placement| placement.site_node_id)
        .ok_or(DeploymentLogError::NotFound)?;
    Ok(LogLocation::new(
        shared.node_logs.clone(),
        DeploymentOwnerKind::Model,
        node_id,
        selection,
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use dotcore_domain::{clock::SystemClock, timing::Timing};

    use super::*;
    use crate::model::test_support::{
        TestCurrent, TestDesired, test_strata_desired_deployment_with_api_key,
        valid_upstream_desired_deployment,
    };

    #[tokio::test]
    async fn protected_values_are_fresh_owner_values_and_never_projected_as_identity() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let mut upstream = valid_upstream_desired_deployment();
        upstream.model_deployment_id = "private-upstream".to_owned();
        let mut input = crate::model::repository::public_upstream(
            upstream.upstream_desired_configuration.as_ref().unwrap(),
        );
        input.api_key = "first-secret".into();
        input.endpoint.as_mut().unwrap().base_url = "https://private.example/v1".into();
        desired.set_upstream(&mut upstream, &input);
        let mut friend = valid_upstream_desired_deployment();
        friend.model_deployment_id = "friend-model".into();
        let mut share = crate::model::owner::test_support::friend_configuration();
        share.api_key = "share-token".into();
        desired.set_upstream(&mut friend, &share);
        let (local, private) =
            test_strata_desired_deployment_with_api_key("fixture-model", "local-engine-key");
        desired.store(private);
        desired
            .state
            .lock()
            .unwrap()
            .model_deployments
            .extend([upstream, friend, local]);
        let controller = InferenceController::for_test(
            desired.clone(),
            TestCurrent::new(calls),
            crate::model::test_support::test_target_capability_source(),
            Timing::test().model,
            Arc::new(SystemClock),
        )
        .expect("model owner");
        let id = ModelDeploymentId("private-upstream".to_owned());

        let first = controller
            .protected_log_values(id.clone())
            .await
            .expect("protected values");
        input.api_key = "replacement-secret".into();
        desired.set_upstream(
            &mut desired.state.lock().unwrap().model_deployments[0],
            &input,
        );
        let replacement = controller
            .protected_log_values(id)
            .await
            .expect("fresh protected values");
        let local = controller
            .protected_log_values(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("local protected values");
        let friend = controller
            .protected_log_values(ModelDeploymentId("friend-model".to_owned()))
            .await
            .expect("friend protected values");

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
        assert_eq!(
            friend.values(),
            [b"tailcat-address-secret".to_vec(), b"share-token".to_vec()]
        );
    }
}
