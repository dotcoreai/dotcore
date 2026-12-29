//! Engine readiness and the context a started engine reports.
//!
//! A probe gives bounded evidence of whether an engine is loading, ready or stopped, which the
//! owning controller interprets; it never publishes product state. A started engine may also
//! report the context it holds, with figures about itself for its launch record, which are read
//! once per realization.

use dotcore_proto::dotcore::telemetry::record::v1::startup::EngineFigures;

use super::{InferenceCancellation, InferenceFuture};

/// Produces engine-health evidence without publishing product state.
///
/// A deployment's engine must not outlive its workload unnoticed, so every engine integration is
/// one of three kinds: the engine is the workload's main process; or the service in front of it
/// exits when the engine stops; or its probe reports the engine stopped while the service keeps
/// running. The controller only learns of a stop through the workload ending or that report.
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

    Ready {
        served_model_id: String,
    },

    /// The engine reports that it stopped while its workload keeps running, as when a server
    /// outlives the engine process it supervises.
    Stopped,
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

    /// Figures about itself the engine gave in the same answers, kept for its launch record and
    /// never used to serve.
    pub(crate) engine_figures: Option<EngineFigures>,
}

/// Why an engine's report of the context it started with could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StartedContextReadError {
    /// The engine can't be served correctly without its report, so the read runs again.
    #[error("engine started context is unavailable and the engine needs it to serve")]
    Required(#[source] anyhow::Error),

    /// A finished start reported a different number of serving slots than the launch requires.
    #[error("engine started with {started} serving slots instead of {requested}")]
    ServingSlotsMismatch { started: u64, requested: u64 },

    /// The report is missing or unreadable; the deployment serves without a started context.
    #[error("engine started context is unavailable")]
    Unavailable(#[source] anyhow::Error),
}
