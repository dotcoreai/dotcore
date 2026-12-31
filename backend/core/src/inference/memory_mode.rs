//! The memory mode value of a local deployment: whether its context values size the engine, or the
//! engine sizes itself to the target's whole memory pool.
//!
//! Engines read the mode a resolved snapshot retains; deciding it is the model resolution's job.

use dotcore_catalog::shared_parameters::{
    CONTEXT_PER_REQUEST_PARAMETER_ID, TOTAL_CONTEXT_PARAMETER_ID,
};
use dotcore_proto::dotcore::{
    catalog::v1::EngineParameterSchema,
    model::v1::{
        ByContextMemoryMode, DeploymentMemoryMode, FullGpuMemoryMode,
        ResolvedLocalModelDeploymentSnapshot, deployment_memory_mode::Mode,
    },
};

/// How a local deployment's memory is sized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryMode {
    /// The context values size the engine; catalog sizing estimates its memory where it applies.
    ByContext,

    /// The engine sizes itself to the target's whole memory pool, with no size passed.
    FullGpu,
}

impl MemoryMode {
    /// The mode a resolved snapshot retains; resolution always sets one.
    pub(crate) fn of_snapshot(
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> Result<Self, NoMemoryMode> {
        match snapshot
            .memory_mode
            .as_ref()
            .and_then(|mode| mode.mode.as_ref())
        {
            Some(Mode::ByContext(_)) => Ok(Self::ByContext),
            Some(Mode::FullGpu(_)) => Ok(Self::FullGpu),
            None => Err(NoMemoryMode),
        }
    }

    pub(crate) fn to_proto(self) -> DeploymentMemoryMode {
        DeploymentMemoryMode {
            mode: Some(match self {
                Self::ByContext => Mode::ByContext(ByContextMemoryMode {}),
                Self::FullGpu => Mode::FullGpu(FullGpuMemoryMode {}),
            }),
        }
    }

    /// Parameters a request may not set in the mode: in full GPU the total context and the
    /// parameters only sizing supplies, which the engine or its adapter then decides; none by
    /// context.
    pub(crate) fn engine_decided(self, schema: &EngineParameterSchema) -> Vec<&str> {
        match self {
            Self::ByContext => Vec::new(),
            Self::FullGpu => std::iter::once(TOTAL_CONTEXT_PARAMETER_ID)
                .chain(schema.engine_sized_parameter_ids.iter().map(String::as_str))
                .collect(),
        }
    }

    /// Parameters the mode may leave unset for the engine to set: the ones it leaves to the
    /// engine and, in full GPU, the context per request, none by context.
    pub(crate) fn may_leave_to_engine(
        self,
        schema: &EngineParameterSchema,
        request_cap_only: bool,
    ) -> Vec<&str> {
        let mut parameters = self.engine_decided(schema);
        if request_cap_only && self == Self::ByContext {
            parameters.push(TOTAL_CONTEXT_PARAMETER_ID);
        }
        if self == Self::FullGpu {
            parameters.push(CONTEXT_PER_REQUEST_PARAMETER_ID);
        }
        parameters
    }
}

/// A resolved snapshot without a memory mode, which resolution always sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("local deployment snapshot has no memory mode")]
pub(crate) struct NoMemoryMode;
