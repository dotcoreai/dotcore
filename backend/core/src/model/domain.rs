//! Stable inference-controller identity.

/// Identifies one controller-owned model deployment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelDeploymentId(pub String);

/// Explicit callable exposure requested for one model deployment load.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelDeploymentExposureIntent {
    Direct { route_name: String },

    Hidden,
}
