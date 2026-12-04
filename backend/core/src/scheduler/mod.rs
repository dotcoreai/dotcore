//! The model scheduler: owner of scheduling rules and of every automatic pause and wake decision.
//!
//! It accepts, stores and serves rules that target local model deployments, and runs one decision
//! task that pauses a targeted deployment once it has been idle for its rule's idle time and wakes
//! a sleeping one when a request needs it. It acts on deployments only through the inference
//! controller's lifecycle requests, reads request activity from the router's shared tracker and
//! takes wake signals through a channel the router holds the other end of, so neither the router
//! nor the controller reads rules.

mod capacity;
mod decision;
mod idle;
mod lifecycle;
mod policy;
mod repository;
mod service;
mod swap;
#[cfg(test)]
pub(crate) mod test_support;
mod wake;

pub(crate) use capacity::{CapacityReadError, CapacitySnapshot, SchedulerCapacity};
pub(crate) use decision::SchedulerTask;
pub(crate) use lifecycle::ControllerLifecycle;
pub(crate) use service::{ModelScheduler, SchedulingRuleService};
pub(crate) use wake::{WakeEnd, WakeInbox, WakeSignals, WakeableDeployments, wake_channel};
