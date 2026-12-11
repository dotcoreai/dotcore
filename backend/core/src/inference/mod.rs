//! Engine-neutral inference contracts shared by the model engines and request routing.
//!
//! It holds what both sides of an inference request agree on: the types that bind a deployment
//! and invoke it once, the chat and decision wire codecs, the transport failures, and the
//! validation of request controls. It sits below the engines and the router, so both use it
//! without depending on each other.

mod binding;
mod cancellation;
pub(crate) mod decision;
mod invocation;
pub(crate) mod memory_mode;
pub(crate) mod openai_compatible_codec;
mod readiness;
mod request;
pub(crate) mod request_controls;
pub mod simulated;
pub(crate) mod systemone;
#[cfg(test)]
pub(crate) mod test_support;
mod transport;

use dotcore_proto::dotcore::catalog::v1::{ParameterValues, parameter_value};

pub(crate) use binding::{
    EngineBinding, EngineBindingError, EngineBindingIdentity, EngineBindingRequest,
    EngineBindingResolver, EngineServiceAccess, EngineServingIntegration, NativeInferenceProvider,
};
pub use cancellation::InferenceCancellationReason;
pub(crate) use cancellation::{InferenceCancellation, inference_cancellation};
#[cfg(test)]
pub(crate) use invocation::InferenceAttemptDisposition;
pub(crate) use invocation::{
    ChatResponse, DecisionResponse, EngineInvoker, EngineTransportFactory, InferenceAttempt,
    InferenceError, InferenceFuture, InferencePassthroughResponse, InferenceResponse,
};
pub(crate) use readiness::{
    EngineProbeError, EngineReadiness, EngineReadinessProbe, ReportedContext,
    StartedContextReadError,
};
pub use request::ResolvedModelImageInputCapacity;
pub(crate) use request::{
    InferenceRequest, InvalidRequest, InvalidRequestCategory, MAX_OPENAI_REQUEST_BODY_BYTES,
    PEER_INFERENCE_MESSAGE_LIMIT_BYTES,
};
pub(crate) use transport::TransportError;

/// Returns the unsigned value of one engine parameter, or none when it is absent or not unsigned.
pub(crate) fn unsigned_parameter_value(
    values: &ParameterValues,
    parameter_id: &str,
) -> Option<u64> {
    values
        .values
        .iter()
        .find(|value| value.parameter_id == parameter_id)
        .and_then(|value| match value.value {
            Some(parameter_value::Value::UnsignedInteger(value)) => Some(value),
            _ => None,
        })
}
