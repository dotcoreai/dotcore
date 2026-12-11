//! Why a model deployment declaration can't be resolved, accepted or changed.
//!
//! Resolving a catalog selection and writing the declaration to the site report their failures in
//! one error, so the model service maps every declaration failure to the same API categories. It
//! also turns launch resolution failures into those categories.

use dotcore_site::repository::SiteRepositoryError;

use super::ModelTeardownApplicationRouteBlocker;
use crate::route_manager::RouteRepositoryError;

/// Model-owned declaration rule failures over the shared site transaction boundary.
#[derive(Debug, thiserror::Error)]
pub enum ModelDeclarationRepositoryError {
    #[error(transparent)]
    Site(#[from] SiteRepositoryError),

    #[error("target capability selection failed: {0}")]
    TargetCapability(#[source] Box<crate::hardware::selection::TargetCapabilitySelectionError>),

    #[error("approved engine artifact selection failed: {0}")]
    EngineArtifactSelection(
        #[source] Box<crate::model::engine_artifact_selection::EngineArtifactSelectionError>,
    ),

    #[error(transparent)]
    TargetIncompatible(Box<crate::model::resolution::ModelLaunchResolutionError>),

    /// The local deployment configuration breaks a launch rule the operator can fix by changing
    /// the request, such as an engine parameter value above what the configuration allows.
    #[error(transparent)]
    ConfigurationRejected(Box<crate::model::resolution::ModelLaunchResolutionError>),

    #[error("could not resolve catalog model: {0}")]
    CatalogResolution(#[source] dotcore_catalog::CatalogError),

    #[error("could not realize local engine state: {0}")]
    EngineRealization(#[source] anyhow::Error),

    #[error("Catalog returned an invalid model snapshot: {0}")]
    CatalogSnapshotValidation(#[source] dotcore_catalog::CatalogError),

    #[error("could not translate local model launch plan: {0}")]
    LaunchPlan(#[source] anyhow::Error),

    #[error("could not size local model launch: {0}")]
    Sizing(#[source] Box<crate::model::resolution::ModelLaunchResolutionError>),

    #[error("could not pin the engine launch identity: {0}")]
    EngineLaunchIdentity(#[source] Box<crate::model::resolution::ModelLaunchResolutionError>),

    #[error(transparent)]
    SecretGeneration(Box<crate::model::resolution::ModelLaunchResolutionError>),

    #[error("Catalog model state is invalid: {0}")]
    InvalidState(&'static str),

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

    #[error("Catalog upstream model template {0:?} was not found")]
    UpstreamModelTemplateNotFound(String),

    #[error("Model deployment exposure conflicts with current site declarations: {0}")]
    ExposureConflict(#[source] anyhow::Error),

    #[error("Inference routes shared with other deployments reference the model deployment: {0:?}")]
    SharedRouteReferences(Vec<String>),

    #[error(
        "Application deployments use inference routes that would be removed with the model deployment: {0:?}"
    )]
    ApplicationRouteReferences(Vec<ModelTeardownApplicationRouteBlocker>),

    #[error("Direct-exposure route preparation failed: {0}")]
    ExposureRoute(#[source] RouteRepositoryError),

    #[error("deployment name is invalid: {0}")]
    InvalidName(#[source] dotcore_domain::deployment::name::DeploymentNameError),

    #[error("desired deployment {0:?} was not found")]
    DeploymentNotFound(String),

    #[error("teardown finalization does not match declaration {0:?}")]
    TeardownMismatch(String),

    #[error("lifecycle generation state failed: {0}")]
    LifecycleState(#[source] crate::model::current_state::CurrentStateError),

    #[error("desired deployment {0:?} is not an upstream model")]
    NotUpstreamDeployment(String),

    #[error("cannot {operation} model deployment {deployment_id:?} from its current desired state")]
    InvalidTransition {
        deployment_id: String,
        operation: &'static str,
    },
}

/// Maps a launch resolution failure to the declaration error category the operator sees.
pub(crate) fn launch_resolution_error(
    error: crate::model::resolution::ModelLaunchResolutionError,
) -> ModelDeclarationRepositoryError {
    match error {
        crate::model::resolution::ModelLaunchResolutionError::TargetCapability(error) => {
            ModelDeclarationRepositoryError::TargetCapability(Box::new(error))
        }
        crate::model::resolution::ModelLaunchResolutionError::EngineArtifactSelection(error) => {
            ModelDeclarationRepositoryError::EngineArtifactSelection(Box::new(error))
        }
        error @ (crate::model::resolution::ModelLaunchResolutionError::AcceleratorDeviceCountMismatch {
            ..
        }
        | crate::model::resolution::ModelLaunchResolutionError::HardwareClassSelection {
            ..
        }
        | crate::model::resolution::ModelLaunchResolutionError::BindingNotOnTarget {
            ..
        }
        | crate::model::resolution::ModelLaunchResolutionError::FreeMemoryUnknown
        | crate::model::resolution::ModelLaunchResolutionError::NoFreeGpuMemory
        | crate::model::resolution::ModelLaunchResolutionError::ClaimUnknown { .. }) => {
            ModelDeclarationRepositoryError::TargetIncompatible(Box::new(error))
        }
        crate::model::resolution::ModelLaunchResolutionError::CatalogResolution(error) => {
            ModelDeclarationRepositoryError::CatalogResolution(error)
        }
        crate::model::resolution::ModelLaunchResolutionError::InvalidConfiguration(message) => {
            ModelDeclarationRepositoryError::InvalidState(message)
        }
        error @ (crate::model::resolution::ModelLaunchResolutionError::ProfileDefaultsUnavailable {
            ..
        }
        | crate::model::resolution::ModelLaunchResolutionError::EngineReleaseNotRunnable(_)
        | crate::model::resolution::ModelLaunchResolutionError::InvalidParameterValues(_)
        | crate::model::resolution::ModelLaunchResolutionError::InvalidOptionValues(_)
        | crate::model::resolution::ModelLaunchResolutionError::ConflictingCustomArgument(_)
        | crate::model::resolution::ModelLaunchResolutionError::LaunchRejected(_)
        | crate::model::resolution::ModelLaunchResolutionError::ByContextNeedsSizing
        | crate::model::resolution::ModelLaunchResolutionError::DerivedParameterOutOfRange {
            ..
        }) => ModelDeclarationRepositoryError::ConfigurationRejected(Box::new(error)),
        crate::model::resolution::ModelLaunchResolutionError::EngineRealization(error) => {
            ModelDeclarationRepositoryError::EngineRealization(error)
        }
        crate::model::resolution::ModelLaunchResolutionError::LaunchPlan(error) => {
            ModelDeclarationRepositoryError::LaunchPlan(error)
        }
        error @ (crate::model::resolution::ModelLaunchResolutionError::EngineIdentityUnexpected {
            ..
        }
        | crate::model::resolution::ModelLaunchResolutionError::EngineImageIdentityMismatch {
            ..
        }
) => ModelDeclarationRepositoryError::EngineLaunchIdentity(Box::new(error)),
        error @ (crate::model::resolution::ModelLaunchResolutionError::SizingUnavailable {
            ..
        }
        | crate::model::resolution::ModelLaunchResolutionError::ContextBehavior(_)) => {
            ModelDeclarationRepositoryError::Sizing(Box::new(error))
        }
        error @ crate::model::resolution::ModelLaunchResolutionError::SecretGeneration {
            ..
        } => ModelDeclarationRepositoryError::SecretGeneration(Box::new(error)),
    }
}
