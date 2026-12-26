//! The serving state of model deployments: which are ready to serve, how busy each is, and which
//! a request can wake.
//!
//! This is the seam between the components that make deployments ready or put them to sleep and
//! the ones that route requests to them. Ready deployments publish serving targets, the router
//! records each request's activity on the deployment serving it, and a request for a sleeping
//! deployment signals a wake and follows it until the deployment is ready.
//!
//! Only state that the model controller, the route manager, the router and the scheduler share
//! about which deployments can serve, how busy they are and which can be woken belongs here;
//! anything one of them alone reads stays with it.

pub(crate) mod activity;
mod targets;
pub(crate) mod wake;

pub(crate) use targets::{
    LocalServingTarget, LocalServingTargetsPublisher, LocalServingTargetsSource, NodeDispatch,
    NodeServingTarget, NodeTransport, ServedLaunch, ServedLaunches, ServingTarget,
    ServingTargetEligibility, ServingTargetsLease, ServingTargetsPublisher, ServingTargetsSource,
    UpstreamDispatch, UpstreamServingTarget,
};
#[cfg(test)]
pub(crate) use targets::{
    ServingTargetsRevocationReason,
    test_support::{
        local_target_for_test, node_target_for_test, upstream_target_for_test,
        upstream_target_for_test_with_dispatch,
    },
};

/// A deployment identity from its text, for tests that name deployments.
#[cfg(test)]
pub(crate) fn deployment_id_for_test(id: &str) -> dotcore_domain::deployment::ModelDeploymentId {
    dotcore_domain::deployment::ModelDeploymentId(id.to_owned())
}
