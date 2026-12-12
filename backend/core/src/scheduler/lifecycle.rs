//! The lifecycle requests the model scheduler makes, and the deployment state it reads, through
//! the inference controller.
//!
//! The scheduler pauses and resumes deployments only through this interface, so every automatic
//! change is an ordinary lifecycle change the controller accepts or refuses. A request the
//! controller accepted in memory counts as accepted even when writing the site failed.

use std::{collections::BTreeMap, sync::Arc};

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::model::v1::{ModelDeploymentDesiredState, ModelDeploymentStatus};
use futures_util::future::BoxFuture;
use tracing::warn;

use crate::model::lifecycle::{ModelLifecycleController, ModelLifecycleError};
use crate::model::memory_evidence::ProjectedDeployment;
use crate::model::owner::DeploymentProjection;

/// Pause, resume and state reads of model deployments, as the model scheduler needs them.
pub(crate) trait DeploymentLifecycle: Send + Sync {
    /// Reads the lifecycle state of every model deployment, by identity, without waiting for a
    /// lifecycle operation in progress.
    fn deployment_states(
        &self,
    ) -> Result<BTreeMap<ModelDeploymentId, DeploymentState>, LifecycleError>;

    /// Asks the controller to pause one deployment.
    fn pause<'a>(
        &'a self,
        deployment_id: &'a ModelDeploymentId,
    ) -> BoxFuture<'a, Result<(), LifecycleError>>;

    /// Asks the controller to resume one paused deployment.
    fn resume<'a>(
        &'a self,
        deployment_id: &'a ModelDeploymentId,
    ) -> BoxFuture<'a, Result<(), LifecycleError>>;

    /// Registers `observer`, called each time a deployment's observed state may have changed,
    /// such as when it reports paused or failed. It only signals; states are read afterwards.
    fn register_status_observer(&self, observer: Arc<dyn Fn() + Send + Sync>);
}

/// What the scheduler reads of one deployment's lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DeploymentState {
    /// Whether the deployment should run, stay paused or be torn down.
    pub(crate) desired: ModelDeploymentDesiredState,

    /// What the controller last observed of the deployment, such as loading or failed.
    pub(crate) status: ModelDeploymentStatus,

    /// Whether its node confirmed its process stopped for the current intent, so it holds no
    /// memory. The confirmation stays true when the node goes silent.
    pub(crate) stopped: bool,
}

/// A lifecycle request or read that failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LifecycleError {
    /// The controller refused or failed it.
    #[error("model deployment lifecycle request failed")]
    Controller(#[source] ModelLifecycleError),

    /// It ended without an answer, such as when its task panicked.
    #[error("model deployment lifecycle request ended without an answer")]
    Abandoned,
}

/// [`DeploymentLifecycle`] over the inference controller.
pub(crate) struct ControllerLifecycle {
    controller: Arc<dyn ModelLifecycleController>,
    projection: DeploymentProjection,
}

impl ControllerLifecycle {
    /// Requests lifecycle changes from `controller` and reads states from its `projection`.
    pub(crate) fn new(
        controller: Arc<dyn ModelLifecycleController>,
        projection: DeploymentProjection,
    ) -> Self {
        Self {
            controller,
            projection,
        }
    }

    /// Settles a refused or failed request: when the deployment already holds the requested
    /// desired state in memory, only writing the site failed, so the request counts as accepted.
    fn settle(
        &self,
        deployment_id: &ModelDeploymentId,
        requested: ModelDeploymentDesiredState,
        result: Result<(), ModelLifecycleError>,
    ) -> Result<(), LifecycleError> {
        let Err(error) = result else {
            return Ok(());
        };
        let accepted = self
            .deployment_states()
            .ok()
            .and_then(|states| states.get(deployment_id).copied())
            .is_some_and(|state| state.desired == requested);
        if !accepted {
            return Err(LifecycleError::Controller(error));
        }
        warn!(
            event_kind = "scheduler_lifecycle_persistence_failed",
            deployment_id = deployment_id.0.as_str(),
            requested = requested.as_str_name(),
            error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
            "model deployment lifecycle change accepted but the site was not written"
        );
        Ok(())
    }
}

impl DeploymentLifecycle for ControllerLifecycle {
    fn deployment_states(
        &self,
    ) -> Result<BTreeMap<ModelDeploymentId, DeploymentState>, LifecycleError> {
        let deployments = self
            .projection
            .projected()
            .map_err(LifecycleError::Controller)?;
        Ok(deployments
            .into_iter()
            .map(|ProjectedDeployment { deployment, memory }| {
                let desired = ModelDeploymentDesiredState::try_from(deployment.desired_state)
                    .unwrap_or(ModelDeploymentDesiredState::Unspecified);
                let status = deployment
                    .state
                    .and_then(|state| ModelDeploymentStatus::try_from(state.status).ok())
                    .unwrap_or(ModelDeploymentStatus::Unspecified);
                (
                    ModelDeploymentId(deployment.model_deployment_id),
                    DeploymentState {
                        desired,
                        status,
                        stopped: memory.is_some_and(|memory| memory.confirmed_stop),
                    },
                )
            })
            .collect())
    }

    fn pause<'a>(
        &'a self,
        deployment_id: &'a ModelDeploymentId,
    ) -> BoxFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            let result = self
                .controller
                .pause_model(deployment_id.clone())
                .await
                .map(|_| ());
            self.settle(deployment_id, ModelDeploymentDesiredState::Paused, result)
        })
    }

    fn resume<'a>(
        &'a self,
        deployment_id: &'a ModelDeploymentId,
    ) -> BoxFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            let result = self
                .controller
                .resume_model(deployment_id.clone())
                .await
                .map(|_| ());
            self.settle(deployment_id, ModelDeploymentDesiredState::Present, result)
        })
    }

    fn register_status_observer(&self, observer: Arc<dyn Fn() + Send + Sync>) {
        self.projection.register_status_observer(observer);
    }
}
