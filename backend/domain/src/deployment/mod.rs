//! Shared deployment value validation, metadata admission policy, secret values, node-side
//! launch identity pinning, the crash rule, and the failure diagnostics of every owner.
//!
//! This private capability contains owner-neutral rules only; model and application modules
//! retain deployment records, lifecycle, persistence, projection, and execution authority.

pub mod artifact;
pub mod crash;
pub mod declaration;
pub mod failure;
pub mod launch_pin;
pub mod metadata;
pub mod name;
pub mod secret;

/// Diagnostic lines one deployment failure may carry.
pub const MAX_FAILURE_DIAGNOSTICS: usize = 8;

/// Total bytes of one deployment failure's diagnostics, room for a workload's output tail.
pub const MAX_FAILURE_DIAGNOSTIC_BYTES: usize = 6 * 1024;

/// Identifies one controller-owned model deployment.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModelDeploymentId(pub String);

impl ModelDeploymentId {
    /// The identity as text, for logs, metrics and wire values.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Controller that owns a deployment's declarations, lifecycle generations, and teardown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeploymentOwner {
    Model,
    Application,
}
