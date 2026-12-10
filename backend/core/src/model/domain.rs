//! Stable inference-controller identity.

/// Explicit callable exposure requested for one model deployment load.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelDeploymentExposureIntent {
    Direct { route_name: String },

    Hidden,
}
