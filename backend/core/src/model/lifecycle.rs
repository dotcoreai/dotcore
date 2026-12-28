//! The shared boundary between the model owner, the node-local realizer and the model service:
//! the traits through which declarations, lifecycle operations and deployment logs reach them,
//! and the lifecycle error every side reports.

use anyhow::anyhow;
use dotcore_catalog::CatalogModelId;
use dotcore_domain::{deployment::ModelDeploymentId, diagnostic::truncate_utf8_with_ellipsis};
use dotcore_proto::dotcore::model::v1::{
    CreateUpstreamModelDeploymentRequest, ModelDeployment, UpstreamModelDesiredConfiguration,
    model_deployment_secret::Secret,
};
use dotcore_site::{persistence::SiteStorageError, repository::SiteRepositoryError};
use futures_util::future::BoxFuture;
use tracing::{Span, error, warn};

use crate::model::{
    ModelTeardownApplicationRouteBlocker, declaration_error::ModelDeclarationError,
    domain::ModelDeploymentExposureIntent, planner::PlanningInputs,
};

/// Active controller interface used by the model service edge.
pub trait ModelLifecycleController: Send + Sync {
    fn list_deployments(&self) -> BoxFuture<'_, Result<Vec<ModelDeployment>, ModelLifecycleError>>;

    fn load_model(
        &self,
        model_id: CatalogModelId,
        profile_id: String,
        placement: dotcore_proto::dotcore::deployment::v1::ExactPlacement,
        configuration: dotcore_proto::dotcore::model::v1::LocalModelDeploymentConfiguration,
        exposure: ModelDeploymentExposureIntent,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>>;

    fn load_upstream_model(
        &self,
        request: CreateUpstreamModelDeploymentRequest,
        exposure: ModelDeploymentExposureIntent,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>>;

    /// Adds a friend's model, unless the site already added the same share: then it saves
    /// nothing and answers the earlier deployment with its route, if any, whatever `exposure`
    /// asks for. Without an `exposure` the model is routed under its shared name, suffixed when
    /// the site already has that route.
    fn add_shared_model(
        &self,
        request: CreateUpstreamModelDeploymentRequest,
        exposure: Option<ModelDeploymentExposureIntent>,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<SharedModelAdd, ModelLifecycleError>>;

    /// Runs the check `add_shared_model` makes before accepting `request`, storing nothing and
    /// not marking the sharing site's share as added. A share the site already added is
    /// answered without reaching the sharing site.
    fn check_shared_model(
        &self,
        request: CreateUpstreamModelDeploymentRequest,
    ) -> BoxFuture<'_, Result<SharedModelCheck, ModelLifecycleError>>;

    fn update_metadata(
        &self,
        deployment_id: ModelDeploymentId,
        patch: dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>>;

    /// Returns the value of one secret the deployment holds, which its projection withholds. A
    /// friend's model never reveals its secrets.
    fn reveal_secret(
        &self,
        deployment_id: ModelDeploymentId,
        secret: Secret,
    ) -> BoxFuture<'_, Result<String, ModelLifecycleError>>;

    /// Checks the endpoint with the saved configuration as `replacement` changes it, then saves
    /// exactly what was checked. A part `replacement` leaves out keeps its saved value, and so
    /// does a blank API key unless `remove_api_key` is set. A friend's model is never updated, and
    /// a saved API key never goes to an address it wasn't saved for.
    fn update_upstream_model(
        &self,
        deployment_id: ModelDeploymentId,
        replacement: UpstreamModelDesiredConfiguration,
        remove_api_key: bool,
        confirmed_open_routes: std::collections::HashMap<String, u64>,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>>;

    fn unload_model(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>>;

    fn pause_model(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>>;

    fn resume_model(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>>;
}

/// Why an upstream model's saved configuration can't change as asked. The messages are safe to
/// show operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UpstreamUpdateRefusal {
    #[error("A friend's model can only be renamed.")]
    FriendsModel,

    #[error(
        "An upstream model can't move to a tailcat address. Add the friend's model from its share string."
    )]
    TailcatAddress,

    #[error(
        "The saved API key is only for the address it was saved with. Enter the key again, or remove it."
    )]
    KeySavedForAnotherAddress,
}

/// What adding a friend's model did.
pub enum SharedModelAdd {
    /// The model was saved.
    Added(ModelDeployment),

    /// The site had already added the same share; nothing was saved.
    AlreadyAdded(AddedShare),
}

/// What a check of a friend's model found.
pub enum SharedModelCheck {
    /// The share works and the site hasn't added it yet.
    Addable {
        /// An inference route name free on this site for the model.
        proposed_route_name: String,
    },

    /// The site already added the same share.
    AlreadyAdded(Box<AddedShare>),
}

/// A friend's model the site already added from a share.
pub struct AddedShare {
    /// The friend's model added before.
    pub deployment: ModelDeployment,

    /// The inference route serving it, when one does.
    pub route_name: Option<String>,
}

/// The planning read whose inputs are gathered, which decides whether it needs fresh target
/// observations and the operation lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlanningRead {
    /// A preview of a local deployment, gathered as a creation is.
    Preview,

    /// A resource estimate on one execution target.
    EstimateOnTarget,

    /// The profile compatibility read the console polls.
    Compatibility,

    /// The model recommendations read the console polls.
    Recommendations,
}

/// Gathers the planning inputs of one planning read from the model owner: the site, the target
/// observations, this lane's deployments and the memory the workloads hold.
pub(crate) trait ModelPlanningInputs: Send + Sync {
    fn planning_inputs(
        &self,
        read: PlanningRead,
    ) -> BoxFuture<'_, Result<PlanningInputs, ModelLifecycleError>>;
}

pub(crate) fn is_upstream_deployment(
    deployment: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
) -> bool {
    matches!(
        deployment
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.source.as_ref()),
        Some(dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source::Upstream(_))
    )
}

/// Typed controller failures with stable model service categories.
#[derive(Debug, thiserror::Error)]
pub enum ModelLifecycleError {
    #[error("Upstream endpoint preflight failed: {summary}")]
    UpstreamPreflight {
        summary: &'static str,
        primary_cause: &'static str,
        request_url: Box<str>,
        http_status: Option<u32>,

        #[source]
        source: Option<anyhow::Error>,
    },

    #[error(transparent)]
    UpstreamUpdateRefused(#[from] UpstreamUpdateRefusal),

    #[error("Model lifecycle configuration failed: {0}")]
    Configuration(#[source] anyhow::Error),

    #[error(transparent)]
    CatalogConfiguration(#[from] dotcore_catalog::CatalogError),

    #[error("Model lifecycle outcome is uncertain: {0}")]
    OutcomeUncertain(#[source] anyhow::Error),

    #[error("Upstream model replacement persistence failed: {0}")]
    DesiredPersistence(#[source] anyhow::Error),

    #[error(transparent)]
    SiteRepository(#[from] SiteRepositoryError),

    #[error(transparent)]
    ModelRepository(#[from] ModelDeclarationError),

    #[error(transparent)]
    CurrentState(#[from] crate::model::current_state::CurrentStateError),

    #[error(transparent)]
    Runtime(#[from] crate::dispatch::model::RuntimeTargetError),

    #[error(transparent)]
    Artifact(#[from] dotcore_artifact::ArtifactCacheError),

    #[error("Engine integration failed: {0}")]
    EngineIntegration(#[source] anyhow::Error),

    /// The engine started but can never serve the deployment, such as with less context per request
    /// than the deployment sets.
    #[error("Engine readiness failed: {0}")]
    EngineReadiness(#[source] anyhow::Error),

    #[error("Model artifact preparation task failed: {0}")]
    Task(#[from] tokio::task::JoinError),

    #[error("model lifecycle request contains an invalid ID")]
    InvalidArgument,

    #[error("Catalog model {0:?} was not found")]
    ModelNotFound(String),

    #[error("Catalog model {model_id:?} has no profile {profile_id:?}")]
    ModelProfileNotFound {
        model_id: String,
        profile_id: String,
    },

    #[error("site execution target {0:?} was not found")]
    ExecutionTargetNotFound(String),

    #[error("site execution target {0:?} is not a model execution target")]
    NotModelExecutionTarget(String),

    /// The selected execution target can't run the model profile's engine; the message is safe
    /// to show operators.
    #[error(transparent)]
    TargetIncompatible(Box<crate::model::resolution::ModelLaunchResolutionError>),

    /// The selected execution target's capability observation can't admit a deployment, such as
    /// one gone stale while its node is out of contact; the message is safe to show operators.
    #[error(transparent)]
    TargetCapability(Box<crate::hardware::selection::TargetCapabilitySelectionError>),

    /// The local deployment configuration breaks a launch rule the operator can fix by changing
    /// the request; the message is safe to show operators.
    #[error(transparent)]
    ConfigurationRejected(Box<crate::model::resolution::ModelLaunchResolutionError>),

    #[error("Model deployment name must be 1–128 non-control characters after trimming")]
    InvalidName,

    #[error("model lifecycle resource was not found")]
    NotFound,

    #[error("The model deployment has no value for this secret")]
    SecretNotSet,

    #[error("A friend's model never reveals its share token or address")]
    FriendsSecret,

    #[error("Confirm anonymous use of the upstream or friend's model on every affected route")]
    AnonymousConfirmationRequired,

    #[error("model lifecycle operation is not valid for the current state")]
    FailedPrecondition,

    #[error("Inference route name already exists: {0}")]
    RouteNameTaken(String),

    #[error("Inference routes shared with other deployments reference the model deployment: {0:?}")]
    SharedRouteReferences(Vec<String>),

    #[error(
        "Application deployments use inference routes that would be removed with the model deployment: {0:?}"
    )]
    ApplicationRouteReferences(Vec<ModelTeardownApplicationRouteBlocker>),

    /// The teardown would remove a route an active model share grants; the message is safe to
    /// show operators.
    #[error(transparent)]
    ModelShareConflict(dotcore_site::validation::ModelShareConflict),
}

/// Exhaustive transport-neutral lifecycle categories for service and controller boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelLifecycleErrorCategory {
    Configuration,

    OutcomeUncertain,

    InvalidArgument,

    NotFound,

    AlreadyExists,

    FailedPrecondition,
}

impl ModelLifecycleError {
    pub(crate) fn upstream_preflight(
        summary: &'static str,
        primary_cause: &'static str,
        request_url: impl Into<Box<str>>,
        http_status: Option<u32>,
        source: Option<anyhow::Error>,
    ) -> Self {
        let request_url = normalize_whitespace(&request_url.into());

        Self::UpstreamPreflight {
            summary,
            primary_cause,
            request_url: request_url.into_boxed_str(),
            http_status,
            source,
        }
    }

    pub(crate) fn upstream_preflight_message(&self) -> Option<String> {
        let Self::UpstreamPreflight {
            summary,
            primary_cause,
            request_url,
            http_status,
            ..
        } = self
        else {
            return None;
        };
        let summary = truncate_utf8_with_ellipsis(summary, 384);
        let request_url = if request_url.is_empty() {
            "unavailable".to_owned()
        } else {
            truncate_utf8_with_ellipsis(request_url, 768)
        };
        let message = match http_status {
            Some(status) => format!(
                "Upstream endpoint preflight failed: {summary}; request URL: {request_url}; HTTP status: {status}"
            ),
            None => format!(
                "Upstream endpoint preflight failed: {summary}; request URL: {request_url}; cause: {}",
                truncate_utf8_with_ellipsis(primary_cause, 192),
            ),
        };
        Some(truncate_utf8_with_ellipsis(&message, 2_048))
    }

    pub(crate) fn category(&self) -> ModelLifecycleErrorCategory {
        match self {
            Self::UpstreamPreflight { .. }
            | Self::Configuration(_)
            | Self::CatalogConfiguration(_)
            | Self::SiteRepository(_)
            | Self::ModelRepository(_)
            | Self::CurrentState(_)
            | Self::Runtime(_)
            | Self::Artifact(_)
            | Self::EngineIntegration(_)
            | Self::EngineReadiness(_)
            | Self::Task(_) => ModelLifecycleErrorCategory::Configuration,
            Self::OutcomeUncertain(_) | Self::DesiredPersistence(_) => {
                ModelLifecycleErrorCategory::OutcomeUncertain
            }
            Self::InvalidArgument
            | Self::InvalidName
            | Self::NotModelExecutionTarget(_)
            | Self::ConfigurationRejected(_) => ModelLifecycleErrorCategory::InvalidArgument,
            Self::ModelNotFound(_)
            | Self::ModelProfileNotFound { .. }
            | Self::ExecutionTargetNotFound(_)
            | Self::NotFound
            | Self::SecretNotSet => ModelLifecycleErrorCategory::NotFound,
            Self::RouteNameTaken(_) => ModelLifecycleErrorCategory::AlreadyExists,
            Self::FailedPrecondition
            | Self::UpstreamUpdateRefused(_)
            | Self::FriendsSecret
            | Self::AnonymousConfirmationRequired
            | Self::TargetIncompatible(_)
            | Self::TargetCapability(_)
            | Self::SharedRouteReferences(_)
            | Self::ApplicationRouteReferences(_)
            | Self::ModelShareConflict(_) => ModelLifecycleErrorCategory::FailedPrecondition,
        }
    }

    /// Whether reconciliation is only waiting for the node to accept a desired view from the site
    /// manager, which is an expected state after a manager restart rather than a failure.
    pub(super) fn awaits_desired_view(&self) -> bool {
        matches!(
            self,
            Self::SiteRepository(SiteRepositoryError::NoAcceptedView)
        )
    }

    pub(super) fn configuration(message: impl Into<String>) -> Self {
        Self::Configuration(anyhow!(message.into()))
    }
    pub(super) fn configuration_source(
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Configuration(anyhow::Error::new(source))
    }

    pub(super) fn from_declaration(error: ModelDeclarationError) -> Self {
        match error {
            ModelDeclarationError::Site(SiteRepositoryError::Storage(
                SiteStorageError::OutcomeUncertain(_),
            )) => Self::outcome_uncertain_with_source(
                "desired site persistence outcome is uncertain",
                error,
            ),
            ModelDeclarationError::ExposureRoute(
                crate::route_manager::RouteRepositoryError::NameAlreadyExists(name),
            ) => Self::RouteNameTaken(name),
            ModelDeclarationError::ExposureRoute(
                crate::route_manager::RouteRepositoryError::AnonymousConfirmationRequired,
            ) => Self::AnonymousConfirmationRequired,
            ModelDeclarationError::Site(SiteRepositoryError::ModelShareConflict(conflict)) => {
                Self::ModelShareConflict(conflict)
            }
            ModelDeclarationError::ExposureConflict(_)
            | ModelDeclarationError::ExposureRoute(
                crate::route_manager::RouteRepositoryError::IdCollision(_)
                | crate::route_manager::RouteRepositoryError::NotFound(_)
                | crate::route_manager::RouteRepositoryError::InvalidArgument(_)
                | crate::route_manager::RouteRepositoryError::InvalidShape(_)
                | crate::route_manager::RouteRepositoryError::FailedPrecondition(_),
            )
            | ModelDeclarationError::InvalidTransition { .. } => Self::FailedPrecondition,
            ModelDeclarationError::SharedRouteReferences(names) => {
                Self::SharedRouteReferences(names)
            }
            ModelDeclarationError::ApplicationRouteReferences(references) => {
                Self::ApplicationRouteReferences(references)
            }
            ModelDeclarationError::ModelNotFound(model_id) => Self::ModelNotFound(model_id),
            ModelDeclarationError::ModelProfileNotFound {
                model_id,
                profile_id,
            } => Self::ModelProfileNotFound {
                model_id,
                profile_id,
            },
            ModelDeclarationError::ExecutionTargetNotFound(execution_target_id) => {
                Self::ExecutionTargetNotFound(execution_target_id)
            }
            ModelDeclarationError::NotModelExecutionTarget(execution_target_id) => {
                Self::NotModelExecutionTarget(execution_target_id)
            }
            ModelDeclarationError::TargetIncompatible(error) => Self::TargetIncompatible(error),
            ModelDeclarationError::TargetCapability(error) => Self::TargetCapability(error),
            ModelDeclarationError::ConfigurationRejected(error) => {
                Self::ConfigurationRejected(error)
            }
            ModelDeclarationError::DeploymentNotFound(_) => Self::NotFound,
            ModelDeclarationError::InvalidName(_) => Self::InvalidName,
            other => Self::ModelRepository(other),
        }
    }

    pub(super) fn from_current_state(
        error: impl Into<crate::model::current_state::CurrentStateError>,
    ) -> Self {
        let error = error.into();
        match error {
            crate::model::current_state::CurrentStateError::OutcomeUncertain(_)
            | crate::model::current_state::CurrentStateError::Poisoned => {
                Self::outcome_uncertain_with_source(
                    "current-state persistence outcome is uncertain",
                    error,
                )
            }
            other => Self::CurrentState(other),
        }
    }

    pub(super) fn desired_persistence(source: impl Into<anyhow::Error>) -> Self {
        Self::DesiredPersistence(source.into().context("desired site persistence failed"))
    }

    pub(super) fn outcome_uncertain_with_source(
        message: impl Into<String>,
        source: impl Into<anyhow::Error>,
    ) -> Self {
        Self::OutcomeUncertain(source.into().context(message.into()))
    }
}

/// Records the outcome of one model operation on its span, with one event naming the cause of
/// a failure at the level its category warrants.
pub(crate) fn record_operation_result<T>(span: &Span, result: &Result<T, ModelLifecycleError>) {
    match result {
        Ok(_) => {
            span.record("outcome", "success");
        }
        Err(error) => {
            let cause = dotcore_domain::diagnostic::diagnostic_chain(error);
            match error.category() {
                ModelLifecycleErrorCategory::InvalidArgument
                | ModelLifecycleErrorCategory::NotFound
                | ModelLifecycleErrorCategory::AlreadyExists
                | ModelLifecycleErrorCategory::FailedPrecondition => {
                    span.record("outcome", "rejected");
                    span.record("error_kind", "request");
                    warn!(
                        parent: span,
                        error_kind = "request",
                        error = %cause,
                        "model request rejected"
                    );
                }
                ModelLifecycleErrorCategory::Configuration => {
                    span.record("outcome", "failed");
                    span.record("error_kind", "configuration");
                    error!(
                        parent: span,
                        error_kind = "configuration",
                        error = %cause,
                        "model configuration failed"
                    );
                }
                ModelLifecycleErrorCategory::OutcomeUncertain => {
                    span.record("outcome", "uncertain");
                    span.record("error_kind", "outcome_uncertain");
                    error!(
                        parent: span,
                        error_kind = "outcome_uncertain",
                        error = %cause,
                        "model outcome is uncertain"
                    );
                }
            }
        }
    }
}

fn normalize_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use std::{error::Error as _, io};

    use super::{ModelLifecycleError, ModelLifecycleErrorCategory};
    use crate::model::{
        ModelTeardownApplicationRouteBlocker, declaration_error::ModelDeclarationError,
    };

    #[test]
    fn application_route_references_preserve_facts_and_failed_precondition_category() {
        let blockers = vec![ModelTeardownApplicationRouteBlocker {
            application_deployment_id: "application-one".to_owned(),
            application_deployment_name: "Open WebUI".to_owned(),
            inference_route_id: "route-one".to_owned(),
            inference_route_name: "Gemma route".to_owned(),
        }];

        let error = ModelLifecycleError::from_declaration(
            ModelDeclarationError::ApplicationRouteReferences(blockers.clone()),
        );

        assert_eq!(
            error.category(),
            ModelLifecycleErrorCategory::FailedPrecondition
        );
        assert!(matches!(
            error,
            ModelLifecycleError::ApplicationRouteReferences(actual) if actual == blockers
        ));
    }

    #[test]
    fn target_incompatibility_keeps_its_typed_source_as_a_failed_precondition() {
        let error = ModelLifecycleError::from_declaration(
            ModelDeclarationError::TargetIncompatible(Box::new(
                crate::model::resolution::ModelLaunchResolutionError::AcceleratorDeviceCountMismatch {
                    execution_target_id: "gpu-pair".to_owned(),
                    device_count: 3,
                    required: 1,
                },
            )),
        );

        assert_eq!(
            error.category(),
            ModelLifecycleErrorCategory::FailedPrecondition
        );
        assert!(matches!(error, ModelLifecycleError::TargetIncompatible(_)));
        assert_eq!(
            error.to_string(),
            "execution target \"gpu-pair\" has 3 accelerator devices, but the profile's launch uses 1"
        );
    }

    #[test]
    fn route_name_collision_maps_to_route_name_taken_and_id_collision_stays_generic() {
        use crate::route_manager::RouteRepositoryError;

        let name_taken =
            ModelLifecycleError::from_declaration(ModelDeclarationError::ExposureRoute(
                RouteRepositoryError::NameAlreadyExists("public-model".to_owned()),
            ));
        assert_eq!(
            name_taken.category(),
            ModelLifecycleErrorCategory::AlreadyExists
        );
        assert!(matches!(
            name_taken,
            ModelLifecycleError::RouteNameTaken(name) if name == "public-model"
        ));

        let id_collision =
            ModelLifecycleError::from_declaration(ModelDeclarationError::ExposureRoute(
                RouteRepositoryError::IdCollision("route-1".to_owned()),
            ));
        assert!(matches!(
            id_collision,
            ModelLifecycleError::FailedPrecondition
        ));
    }

    #[test]
    fn upstream_preflight_error_preserves_compact_message_inputs() {
        let error = preflight_error(None);

        assert_eq!(
            error.to_string(),
            "Upstream endpoint preflight failed: The endpoint could not be reached"
        );
        let ModelLifecycleError::UpstreamPreflight {
            summary,
            primary_cause,
            request_url,
            http_status,
            source,
        } = error
        else {
            panic!("upstream preflight error")
        };
        assert_eq!(summary, "The endpoint could not be reached");
        assert_eq!(primary_cause, "network connection failed");
        assert_eq!(request_url.as_ref(), "https://provider.example/v1/models");
        assert_eq!(http_status, None);
        assert!(source.is_none());
    }

    #[test]
    fn upstream_preflight_error_retains_contextual_source_chain() {
        let source = anyhow::Error::new(io::Error::other("retained transport leaf"))
            .context("upstream preflight transport context");
        let error = preflight_error(Some(source));

        let context = error.source().expect("contextual source");
        assert_eq!(context.to_string(), "upstream preflight transport context");
        let leaf = context.source().expect("retained source");
        assert_eq!(leaf.to_string(), "retained transport leaf");
        assert!(leaf.downcast_ref::<io::Error>().is_some());
    }

    #[test]
    fn upstream_preflight_error_without_source_stays_source_less() {
        let error = preflight_error(None);

        assert!(error.source().is_none());
    }

    fn preflight_error(source: Option<anyhow::Error>) -> ModelLifecycleError {
        ModelLifecycleError::upstream_preflight(
            "The endpoint could not be reached",
            "network connection failed",
            "https://provider.example/v1/models",
            None,
            source,
        )
    }
}
