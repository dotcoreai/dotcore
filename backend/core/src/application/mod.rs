//! Apps-controller deployment lifecycle, persistence, and management API boundaries.

mod binding;
mod controller;
mod deployment_state;
mod log_sources;
mod published_port;
mod realizer;
mod recommendation;
pub mod repository;
mod secret_form;
pub mod service;
pub(crate) mod workloads;

pub(crate) use controller::{
    APPLICATION_RESOURCES_SOURCE, ApplicationNodeViewSection, NodeApplicationComposition,
    NodeApplicationRealizer, application_metric_descriptors, application_resource_records,
    classify_application_assignment,
};
pub use controller::{
    ApplicationConfigurationSources, ApplicationController, ApplicationControllerConfiguration,
    ApplicationDeploymentLogController, ApplicationLifecycleController, ApplicationLifecycleError,
    InferenceRouteResolutionError, InferenceRouteResolver, ParameterRejection,
    ResolvedInferenceRoute, RetainedTargetMismatch, StorageChoiceRejection, TargetIneligibility,
};
pub(crate) use recommendation::recommend_application_targets;
