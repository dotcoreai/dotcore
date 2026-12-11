//! Apps-controller lifecycle error categories and public diagnostic text.

use super::InferenceRouteResolutionError;

/// The result categories exposed by apps-controller operations.
#[derive(Debug, thiserror::Error)]
pub enum ApplicationLifecycleError {
    #[error("Application lifecycle configuration failed: {0}")]
    Configuration(#[source] anyhow::Error),

    #[error("Application lifecycle outcome is uncertain: {0}")]
    OutcomeUncertain(#[source] anyhow::Error),

    #[error("Application lifecycle request contains an invalid ID")]
    InvalidArgument,

    #[error("Application deployment name must be 1–128 non-control characters after trimming")]
    InvalidName,

    #[error("Application parameter {parameter_id:?} {reason}")]
    InvalidParameter {
        parameter_id: String,
        reason: ParameterRejection,
    },

    #[error("Application storage binding {binding_name:?} of service {service_name:?} {reason}")]
    InvalidStorageChoice {
        service_name: String,
        binding_name: String,
        reason: StorageChoiceRejection,
    },

    #[error("Application deployment was not found")]
    NotFound,

    #[error("Application lifecycle operation is not valid for the current state")]
    FailedPrecondition,

    #[error(
        "Application execution target {execution_target_id:?} on node {site_node_id:?} is not eligible: {reason}"
    )]
    IneligibleTarget {
        site_node_id: String,
        execution_target_id: String,
        reason: TargetIneligibility,
    },

    #[error("Application execution target {execution_target_id:?} has no platform observation")]
    MissingTargetObservation { execution_target_id: String },

    #[error(
        "Application execution target {execution_target_id:?} platform observation is unavailable"
    )]
    UnavailableTargetObservation { execution_target_id: String },

    #[error("Application execution target {execution_target_id:?} platform observation is stale")]
    StaleTargetObservation { execution_target_id: String },

    #[error(
        "Application execution target {execution_target_id:?} declared platform {declared} but runtime observed {observed}"
    )]
    TargetPlatformMismatch {
        execution_target_id: String,
        declared: String,
        observed: String,
    },

    #[error("Application service {service_name:?} does not support selected platform {platform}")]
    UnsupportedServicePlatform {
        service_name: String,
        platform: String,
    },

    #[error("Retained application target is incompatible with current site configuration: {0}")]
    RetainedTargetIncompatible(RetainedTargetMismatch),

    #[error("Every application published host port is taken; tear down a deployment to free one")]
    PublishedPortsExhausted,

    #[error("{0}")]
    InferenceRoute(InferenceRouteResolutionError),
}

/// Why a deployment creation request's parameter value was rejected.
#[derive(Debug, thiserror::Error)]
pub enum ParameterRejection {
    #[error("is not declared by the application")]
    Unknown,

    #[error("is supplied more than once")]
    Duplicate,

    #[error("has no value")]
    MissingValue,

    #[error("is disabled while parameter {enabled_by:?} is off, so it takes no value")]
    Disabled { enabled_by: String },

    // The schema reason is the leaf of this message rather than a source, so the API message
    // carries it and full error chains do not repeat it.
    #[error("has an invalid value: {0}")]
    InvalidValue(anyhow::Error),
}

/// Why a deployment creation request's storage choice was rejected.
#[derive(Debug, thiserror::Error)]
pub enum StorageChoiceRejection {
    #[error("is not declared by the application")]
    Unknown,

    #[error("is chosen more than once")]
    Duplicate,

    #[error("does not allow placement {0}")]
    NotAllowed(String),
}

/// What differs between a deployment's retained target facts and the current site configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RetainedTargetMismatch {
    #[error("the retained placement no longer names a declared target on the same node")]
    Placement,

    #[error("the target's platform differs from the retained platform")]
    Platform,

    #[error("the target's accelerator devices differ from the retained devices")]
    Devices,
}

/// Why an exact placement names no eligible application execution target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TargetIneligibility {
    #[error("the site declares no such execution target")]
    Undeclared,

    #[error("the execution target belongs to another node")]
    OwnedByAnotherNode,

    #[error("the execution target does not run applications")]
    NotApplicationTarget,
}

/// One deployment's failed reconciliation: the stage it failed in, its stable failure code when it
/// has one, the diagnostics its failure summary shows, and the error behind it.
pub(in crate::application) struct DeploymentReconcileFailure {
    pub(in crate::application) stage: &'static str,
    pub(in crate::application) failure: Option<DeploymentFailureCode>,
    pub(super) diagnostics: Vec<String>,
    pub(in crate::application) source: Box<dyn std::error::Error + Send + Sync>,
}

impl DeploymentReconcileFailure {
    /// Reports whether the node view lease refused a runtime action, so the deployment's
    /// observed state stays as it was instead of becoming a failure.
    pub(in crate::application) fn action_refused(&self) -> bool {
        matches!(
            self.source.downcast_ref(),
            Some(crate::dispatch::application::ApplicationRuntimeError::ActionRejected)
        )
    }

    /// The failure summary of a coded failure, with its diagnostics.
    pub(in crate::application) fn summary(
        &self,
    ) -> Option<dotcore_proto::dotcore::application::v1::ApplicationDeploymentFailure> {
        self.failure.map(|failure| {
            dotcore_proto::dotcore::application::v1::ApplicationDeploymentFailure {
                diagnostics: self.diagnostics.clone(),
                ..failure.summary()
            }
        })
    }
}

/// Stable failure categories a realizer records on one deployment's state, beyond its stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::application) enum DeploymentFailureCode {
    /// Retained node state or unowned application data needs an explicit pause and resume.
    RecoveryRequired,

    /// A local-development tag did not resolve to a local image for the retained platform.
    LaunchIdentityUnresolved,

    /// The image of a pinned launch identity is not available on the node.
    ImageMissing,

    /// The node could not prepare an image yet, such as while its container daemon is
    /// unreachable; preparation is retried.
    ArtifactPreparationFailed,

    /// An image failed to build, load, or finish loading in time.
    ImageBuildFailed,

    /// A prepared image is not the one its pinned identity or the retained platform names.
    ImageIdentityMismatch,

    /// The deployment's published host port is held by something else on the node.
    PublishedPortInUse,
}

impl DeploymentFailureCode {
    /// Stable code stored in the deployment failure summary.
    pub(in crate::application) fn code(self) -> &'static str {
        match self {
            Self::RecoveryRequired => "RecoveryRequired",
            Self::LaunchIdentityUnresolved => "LaunchIdentityUnresolved",
            Self::ImageMissing => "ImageMissing",
            Self::ArtifactPreparationFailed => "ArtifactPreparationFailed",
            Self::ImageBuildFailed => "ImageBuildFailed",
            Self::ImageIdentityMismatch => "ImageIdentityMismatch",
            Self::PublishedPortInUse => "PublishedPortInUse",
        }
    }

    /// Whether the failure fails the deployment until it is paused and resumed or deployed
    /// again, instead of being retried on the next pass.
    pub(in crate::application) fn is_terminal(self) -> bool {
        matches!(self, Self::ImageBuildFailed | Self::ImageIdentityMismatch)
    }

    fn message(self) -> &'static str {
        match self {
            Self::RecoveryRequired => {
                "Application deployment requires recovery; pause and resume it to retry"
            }
            Self::LaunchIdentityUnresolved => {
                "Application development artifact did not resolve on this node"
            }
            Self::ImageMissing => "Application image is not available locally",
            Self::ArtifactPreparationFailed => {
                "Application image could not be prepared on this node; retrying"
            }
            Self::ImageBuildFailed => {
                "Application image failed to build; check its output, then pause and resume the \
                 deployment or deploy it again"
            }
            Self::ImageIdentityMismatch => {
                "Application image did not match its pinned identity or this node's platform; \
                 pause and resume the deployment or deploy it again"
            }
            Self::PublishedPortInUse => {
                "Application published port is in use on this node; free the port or delete the deployment"
            }
        }
    }

    /// Failure summary recorded on the deployment state.
    pub(in crate::application) fn summary(
        self,
    ) -> dotcore_proto::dotcore::application::v1::ApplicationDeploymentFailure {
        dotcore_proto::dotcore::application::v1::ApplicationDeploymentFailure {
            code: self.code().to_owned(),
            message: self.message().to_owned(),
            diagnostics: Vec::new(),
        }
    }
}

pub(in crate::application) fn configuration(
    message: impl Into<String>,
) -> ApplicationLifecycleError {
    ApplicationLifecycleError::Configuration(anyhow::anyhow!(message.into()))
}

pub(in crate::application) fn configuration_with_source(
    context: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> ApplicationLifecycleError {
    ApplicationLifecycleError::Configuration(anyhow::Error::new(source).context(context.into()))
}

pub(in crate::application) fn outcome_uncertain_with_source(
    context: impl Into<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> ApplicationLifecycleError {
    ApplicationLifecycleError::OutcomeUncertain(anyhow::Error::new(source).context(context.into()))
}

pub(in crate::application) fn deployment_failure(
    stage: &'static str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> DeploymentReconcileFailure {
    DeploymentReconcileFailure {
        stage,
        failure: None,
        diagnostics: Vec::new(),
        source: Box::new(source),
    }
}

pub(in crate::application) fn coded_deployment_failure(
    stage: &'static str,
    failure: DeploymentFailureCode,
    source: impl std::error::Error + Send + Sync + 'static,
) -> DeploymentReconcileFailure {
    DeploymentReconcileFailure {
        stage,
        failure: Some(failure),
        diagnostics: Vec::new(),
        source: Box::new(source),
    }
}

/// A coded failure whose summary shows `diagnostics`.
pub(in crate::application) fn diagnosed_deployment_failure(
    stage: &'static str,
    failure: DeploymentFailureCode,
    diagnostics: Vec<String>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> DeploymentReconcileFailure {
    DeploymentReconcileFailure {
        stage,
        failure: Some(failure),
        diagnostics,
        source: Box::new(source),
    }
}
