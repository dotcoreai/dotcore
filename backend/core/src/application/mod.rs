//! Apps-controller deployment lifecycle, persistence, and management API boundaries.
//!
//! A manager owner holds application deployment intent and a node-local realizer drives runtime
//! workload groups. The owner accepts declarations, allocates never-reused lifecycle generations,
//! projects status that hosting nodes report, and removes a declaration only when the hosting
//! node's cleanup evidence matches the teardown. Every node, including the manager's own,
//! composes the same realizer over its installed node view and reports typed status instead of
//! writing owner state.

mod binding;
mod configuration_sources;
mod deployment_state;
mod errors;
mod lifecycle;
mod log_sources;
mod owner;
mod published_port;
mod realizer;
mod recommendation;
pub mod repository;
mod route_link;
mod secret_form;
pub mod service;
mod status_text;
#[cfg(test)]
mod test_support;
pub(crate) mod workloads;

pub use configuration_sources::ApplicationConfigurationSources;
pub use errors::{
    ApplicationLifecycleError, ParameterRejection, RetainedTargetMismatch, StorageChoiceRejection,
    TargetIneligibility,
};
pub use lifecycle::ApplicationLifecycleController;
pub(crate) use owner::ApplicationNodeViewSection;
pub use owner::{
    ApplicationController, ApplicationControllerConfiguration, ApplicationDeploymentLogController,
};
pub(crate) use realizer::{
    APPLICATION_RESOURCES_SOURCE, NodeApplicationComposition, NodeApplicationRealizer,
    application_metric_descriptors, application_resource_records, classify_application_assignment,
};
pub(crate) use recommendation::recommend_application_targets;
pub use route_link::{
    InferenceRouteResolutionError, InferenceRouteResolver, ResolvedInferenceRoute,
};
