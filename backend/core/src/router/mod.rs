//! Private inference request handling over route-manager snapshots and controller-published serving targets.

pub(crate) mod adapters;
pub(crate) mod cancellation;
mod concurrency;
pub(crate) mod decision_validation;
pub(crate) mod hold;
pub(crate) mod http;
pub(crate) mod images;
pub(crate) mod metrics;
pub(crate) mod openai;
pub(crate) mod peer_service;
pub(crate) mod selection;

pub(crate) use selection::{InferenceRouter, RouterDependencies};
