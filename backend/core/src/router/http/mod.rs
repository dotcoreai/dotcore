//! Router-owned raw inference HTTP facade.

mod connection;
mod errors;
mod policy;
mod public;
mod request;
mod response;
mod share;
mod stream;
mod watchers;

#[cfg(test)]
mod tests;

pub(crate) use connection::{admit_inference_connection, handle_inference_connection};
pub use errors::ConnectionError;
pub(crate) use public::PublicInferencePolicy;
pub(crate) use share::{ShareConnectionPolicy, SharePolicy};
