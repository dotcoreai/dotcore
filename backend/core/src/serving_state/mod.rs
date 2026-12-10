//! The serving targets that model deployments publish and the router and route manager read.
//!
//! This is the seam between the controllers that make deployments ready and the modules that
//! route requests to them: views of ready targets, their publisher and source, the leases that
//! revoke in-flight requests, and the declared input support of a deployment.

pub(crate) mod activity;
mod targets;
pub(crate) mod wake;

pub(crate) use targets::{
    LocalServingTarget, LocalServingTargetsPublisher, LocalServingTargetsSource, NodeDispatch,
    NodeServingTarget, NodeTransport, ServingTarget, ServingTargetEligibility, ServingTargetsLease,
    ServingTargetsPublisher, ServingTargetsSource, UpstreamDispatch, UpstreamServingTarget,
    declared_image_support, declared_request_kinds, declared_text_support,
};
#[cfg(test)]
pub(crate) use targets::{
    ServingTargetsRevocationReason, local_target_for_test, node_target_for_test,
    upstream_target_for_test, upstream_target_for_test_with_dispatch,
};
