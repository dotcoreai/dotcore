//! The inference controller boundary: it owns the desired and current state
//! of every model deployment and drives the running workloads to match the
//! desired state.
//!
//! It reads catalog data but owns no catalog, transport, or route manager
//! state, so model deployment product state is visible only through this
//! controller.

use dotcore_site::{repository::ApplicationRouteReference, validation::SiteDeclarationRules};

mod advisory;
pub(crate) mod compatibility;
pub(crate) mod controller;
pub(crate) mod domain;
pub mod engine;
pub(crate) mod engine_pin;
pub(crate) mod memory_mode;
mod memory_parameter_fit;
mod placement_preview;
mod recommendation;
pub(crate) mod repository;
pub mod resolution;
pub mod resolved;
pub(crate) mod selection;
pub(crate) mod service;
pub mod sizing_scenario;
pub(crate) mod state;
mod upstream;

pub(crate) use recommendation::recommend_models;
#[cfg(test)]
pub(crate) use recommendation::tests::{MAC_64G, NVIDIA_X_32G, catalog as recommendation_catalog};
pub use recommendation::{
    Recommendation, RecommendationFit, TargetRecommendation, UseCaseRecommendations,
};

/// Identifies one retained application binding that prevents model deployment teardown: the site
/// reports the application deployment that uses an inference route the teardown would remove.
pub type ModelTeardownApplicationRouteBlocker = ApplicationRouteReference;

/// The inference controller's rules for model declarations in the desired site, which site loading
/// and validation apply without naming the controller.
pub fn site_declaration_rules() -> SiteDeclarationRules {
    SiteDeclarationRules {
        validate_local_model_declaration: engine_pin::validate_node_resolved_declaration,
    }
}
