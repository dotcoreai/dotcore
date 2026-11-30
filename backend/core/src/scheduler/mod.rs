//! The model scheduler: owner of scheduling rules and of every automatic pause decision.
//!
//! It accepts, stores and serves rules that target local model deployments, and runs one decision
//! task that pauses a targeted deployment once it has been idle for its rule's idle time. It acts
//! on deployments only through the inference controller's lifecycle requests, and reads request
//! activity from the router's shared tracker, so neither the router nor the controller reads rules.

mod decision;
mod idle;
mod lifecycle;
mod repository;
mod service;
#[cfg(test)]
pub(crate) mod test_support;

pub(crate) use decision::SchedulerTask;
pub(crate) use lifecycle::ControllerLifecycle;
pub(crate) use service::{ModelScheduler, SchedulingRuleService};
