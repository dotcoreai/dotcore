//! Engine readiness and the context a started engine reports.
//!
//! A probe gives bounded evidence of whether an engine is loading or ready, which the owning
//! controller interprets; it never publishes product state. A started engine may also report the
//! context it holds, which is read once per realization.

use super::{InferenceCancellation, InferenceFuture};

/// Produces engine-health evidence without publishing product state.
pub(crate) trait EngineReadinessProbe: Send + Sync {
    fn probe<'a>(
        &'a self,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, Result<EngineReadiness, EngineProbeError>>;
}

/// Bounded engine-health evidence interpreted by the owning controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EngineReadiness {
    Loading,

    Ready { served_model_id: String },
}

/// Bounded readiness-probe failure independent of product status.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EngineProbeError {
    #[error("engine readiness is transiently unavailable")]
    Transient,

    /// An unexpected answer or failure of the probe. The engine may still become ready, so the
    /// controller retries.
    #[error("engine readiness probe failed: {0}")]
    Unexpected(#[source] anyhow::Error),
}

/// The context figures one started engine reports about itself, each absent when the engine
/// doesn't report it. They are never derived from one another here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReportedContext {
    /// Context pool the engine holds for its parallel requests.
    pub(crate) total_context_tokens: Option<u64>,

    /// Largest context one request can use.
    pub(crate) context_tokens_per_request: Option<u64>,
}

/// Why an engine's report of the context it started with could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StartedContextReadError {
    /// The engine can't be served correctly without its report, so the read runs again.
    #[error("engine started context is unavailable and the engine needs it to serve")]
    Required(#[source] anyhow::Error),

    /// The report is missing or unreadable; the deployment serves without a started context.
    #[error("engine started context is unavailable")]
    Unavailable(#[source] anyhow::Error),
}
