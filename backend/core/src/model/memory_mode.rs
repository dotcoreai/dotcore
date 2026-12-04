//! The memory mode of a local deployment: whether its context values size the engine, or the
//! engine sizes itself to the target's whole memory pool.
//!
//! Resolution decides the mode before it derives any context value, so every caller that resolves a
//! launch applies one rule. The mode says which values an operator may set and which stay for the
//! engine, what memory a deployment that the catalog can't estimate claims, and whether that claim
//! holds while the deployment runs.

use dotcore_catalog::{
    ACCELERATOR_MEMORY_RESOURCE, HOST_MEMORY_RESOURCE, ScalarResourceEstimate, SizingStatus,
    launch_rejection::{LaunchRejection, LaunchRejectionKind},
    shared_parameters::{CONTEXT_PER_REQUEST_PARAMETER_ID, TOTAL_CONTEXT_PARAMETER_ID},
    typed_parameters::memory_bytes,
};
use dotcore_domain::MemoryArchitecture;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineParameterSchema, MemoryPool, ParameterValues, parameter_definition::ParameterType,
    },
    model::v1::{
        ByContextMemoryMode, ByContextMemoryModeOffer, DeploymentMemoryMode, FullGpuMemoryMode,
        FullGpuMemoryModeOffer, LocalModelDeploymentConfiguration, MemoryModeUnavailableReason,
        MemoryModes, ResolvedLocalModelDeploymentSnapshot, deployment_memory_mode::Mode,
    },
};

use crate::{
    hardware::capacity::WholePoolClaim,
    model::{
        engine::unsigned_parameter_value,
        resolution::{LocalModelSelection, ModelLaunchResolutionError, ResolvedLocalModelValues},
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
    /// The mode `requested` names or, when it names none, by context where `values` supply a total
    /// context, else the server's pick among the `available` modes. With neither available, the
    /// pick a launch then rejects with its reason: by context when `sized`, full GPU otherwise.
    pub(crate) fn resolve(
        requested: Option<&DeploymentMemoryMode>,
        available: AvailableModes,
        sized: bool,
        values: &ParameterValues,
    ) -> Self {
        if let Some(mode) = requested.and_then(|mode| mode.mode.as_ref()) {
            return match mode {
                Mode::ByContext(_) => Self::ByContext,
                Mode::FullGpu(_) => Self::FullGpu,
            };
        }
        // Only by context takes a total context, so a set one asks for it even where it isn't
        // available, and the launch then says why rather than refusing the total in full GPU.
        if unsigned_parameter_value(values, TOTAL_CONTEXT_PARAMETER_ID).is_some() {
            return Self::ByContext;
        }
        available.pick(sized, values).unwrap_or(if sized {
            Self::ByContext
        } else {
            Self::FullGpu
        })
    }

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

    /// Rejects supplied values the mode leaves to the engine, the ones [`Self::engine_decided`]
    /// names.
    pub(crate) fn check_supplied(
        self,
        schema: &EngineParameterSchema,
        values: &ParameterValues,
    ) -> anyhow::Result<()> {
        let decided = self.engine_decided(schema);
        let Some(value) = values
            .values
            .iter()
            .find(|value| decided.contains(&value.parameter_id.as_str()))
        else {
            return Ok(());
        };
        if value.parameter_id == TOTAL_CONTEXT_PARAMETER_ID {
            anyhow::bail!(
                "engine parameter {TOTAL_CONTEXT_PARAMETER_ID:?} can't be set in full GPU mode, where the engine sizes its own context"
            );
        }
        anyhow::bail!(
            "engine parameter {:?} can't be set in full GPU mode, where the engine sizes it itself",
            value.parameter_id
        )
    }

    /// Parameters the mode leaves to the engine, which a request may not set: in full GPU the
    /// total context and the parameters the engine release sizes itself, none by context.
    pub(crate) fn engine_decided(self, schema: &EngineParameterSchema) -> Vec<&str> {
        match self {
            Self::ByContext => Vec::new(),
            Self::FullGpu => std::iter::once(TOTAL_CONTEXT_PARAMETER_ID)
                .chain(schema.engine_sized_parameter_ids.iter().map(String::as_str))
                .collect(),
        }
    }

    /// Rejects a by-context launch where the `available` modes don't hold by context: the
    /// selection isn't sized, and only sizing could give a value its engine needs.
    pub(crate) fn check_available(
        self,
        available: AvailableModes,
    ) -> Result<(), ModelLaunchResolutionError> {
        if self == Self::ByContext && !available.by_context {
            return Err(ModelLaunchResolutionError::ByContextNeedsSizing);
        }
        Ok(())
    }

    /// Rejects complete values that leave out a parameter the mode needs: by context, every
    /// parameter the engine release would size itself, which only sizing then supplies.
    pub(crate) fn check_complete(
        self,
        schema: &EngineParameterSchema,
        values: &ParameterValues,
    ) -> anyhow::Result<()> {
        if self == Self::FullGpu {
            return Ok(());
        }
        if let Some(parameter_id) = schema
            .engine_sized_parameter_ids
            .iter()
            .find(|id| !values.values.iter().any(|value| &value.parameter_id == *id))
        {
            anyhow::bail!(
                "engine parameter {parameter_id:?} comes from sizing in by-context mode; deploy in full GPU mode, where the engine sizes it itself"
            );
        }
        Ok(())
    }

    /// Rejects a launch that leaves the engine a value it can't decide: in full GPU, an empty
    /// context per request on an engine that can't pick each request's context itself
    /// (`sizes_context_per_request`). The rejection names the field that fixes it.
    pub(crate) fn check_left_to_engine(
        self,
        sizes_context_per_request: bool,
        values: &ParameterValues,
    ) -> Result<(), LaunchRejection> {
        if self == Self::FullGpu
            && !sizes_context_per_request
            && unsigned_parameter_value(values, CONTEXT_PER_REQUEST_PARAMETER_ID).is_none()
        {
            return Err(LaunchRejection::new(
                CONTEXT_PER_REQUEST_PARAMETER_ID,
                LaunchRejectionKind::Required,
            ));
        }
        Ok(())
    }

    /// Parameters the mode may leave unset for the engine to set: the ones it leaves to the
    /// engine and, in full GPU, the context per request, none by context.
    pub(crate) fn may_leave_to_engine(self, schema: &EngineParameterSchema) -> Vec<&str> {
        let mut parameters = self.engine_decided(schema);
        if self == Self::FullGpu {
            parameters.push(CONTEXT_PER_REQUEST_PARAMETER_ID);
        }
        parameters
    }
}

/// The memory modes a configuration offers on the target it was `resolved` on, with why each
/// other mode isn't offered, the parameters full GPU leaves to the engine, and the offered mode a
/// request naming none gets there, none when it offers neither. The complete `configuration`
/// supplies the values the pick reads.
pub(crate) fn memory_modes(
    configuration: &LocalModelDeploymentConfiguration,
    resolved: &ResolvedLocalModelValues,
) -> MemoryModes {
    let available = resolved.available_modes;
    let sized = resolved.sizing_status != SizingStatus::NotSized;
    let values = configuration
        .engine_parameter_values
        .clone()
        .unwrap_or_default();
    let claim = resolved.selection.target_memory.as_ref().map_or(
        Err(UnavailableMode::FreeMemoryUnknown),
        TargetMemory::full_gpu_claim,
    );
    let mut modes = MemoryModes {
        default_mode: available.pick(sized, &values).map(MemoryMode::to_proto),
        ..MemoryModes::default()
    };
    if available.by_context {
        modes.by_context = Some(ByContextMemoryModeOffer {});
    } else {
        modes.set_by_context_unavailable_reason(UnavailableMode::NeedsSizing.to_proto());
    }
    match claim {
        Ok(bytes) => {
            modes.full_gpu = Some(FullGpuMemoryModeOffer {
                whole_pool_claim_bytes: bytes,
                engine_decided_parameter_ids: MemoryMode::FullGpu
                    .engine_decided(&resolved.engine_parameter_schema)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            });
        }
        Err(reason) => modes.set_full_gpu_unavailable_reason(reason.to_proto()),
    }
    modes
}

/// The memory modes a selection can launch in on its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AvailableModes {
    /// The selection is sized, or its engine launches by context with the supplied values and no
    /// sizing.
    pub(crate) by_context: bool,

    /// The target's memory reading gives a whole-pool claim of some memory, or no target is
    /// known to judge it on.
    pub(crate) full_gpu: bool,
}

impl AvailableModes {
    /// The modes a `selection`, `sized` or not, can launch in on its target with the supplied
    /// `values` of its engine release's `schema`.
    pub(crate) fn of(
        selection: &LocalModelSelection,
        schema: &EngineParameterSchema,
        sized: bool,
        values: &ParameterValues,
    ) -> Self {
        // Without sizing, by context derives only context values, so the supplied values must
        // hold every parameter sizing would derive.
        let launches_without_sizing = !selection.context.by_context_needs_sizing()
            && MemoryMode::ByContext.check_complete(schema, values).is_ok();
        Self {
            by_context: sized || launches_without_sizing,
            full_gpu: selection
                .target_memory
                .as_ref()
                .is_none_or(|target| target.full_gpu_claim().is_ok()),
        }
    }

    /// The available mode a request naming none gets: by context when the selection is `sized`
    /// or `values` supply a total context, else full GPU, else by context; none when neither is
    /// available.
    fn pick(self, sized: bool, values: &ParameterValues) -> Option<MemoryMode> {
        let prefers_by_context =
            sized || unsigned_parameter_value(values, TOTAL_CONTEXT_PARAMETER_ID).is_some();
        if prefers_by_context && self.by_context {
            Some(MemoryMode::ByContext)
        } else if self.full_gpu {
            Some(MemoryMode::FullGpu)
        } else if self.by_context {
            Some(MemoryMode::ByContext)
        } else {
            None
        }
    }
}

/// Why a selection doesn't offer a memory mode on its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnavailableMode {
    /// By context: the selection isn't sized, and only sizing could give a value its engine
    /// needs.
    NeedsSizing,

    /// Full GPU: what runs on the target holds all its free memory.
    NoFreeMemory,

    /// Full GPU: the target's memory reading doesn't give its free memory, so no claim.
    FreeMemoryUnknown,
}

impl UnavailableMode {
    fn to_proto(self) -> MemoryModeUnavailableReason {
        match self {
            Self::NeedsSizing => MemoryModeUnavailableReason::NeedsSizing,
            Self::NoFreeMemory => MemoryModeUnavailableReason::NoFreeMemory,
            Self::FreeMemoryUnknown => MemoryModeUnavailableReason::FreeMemoryUnknown,
        }
    }
}

/// A resolved snapshot without a memory mode, which resolution always sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("local deployment snapshot has no memory mode")]
pub(crate) struct NoMemoryMode;

/// How resolution sizes one selection's memory: its mode, and how the capacity component counts
/// its estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedMemory {
    pub(crate) mode: MemoryMode,

    /// Whether the estimate counts for the deployment's whole life rather than only until it is
    /// ready and measured.
    pub(crate) claim_while_running: bool,

    /// Memory the engine is told to leave free in its pool, absent when it is told none.
    pub(crate) engine_margin_bytes: Option<u64>,

    /// Whether the accelerator estimate is the whole-pool claim rather than one from sizing.
    pub(crate) whole_pool_claim: bool,
}

/// The estimates and memory of a selection resolved in `mode` on `target` with its complete
/// `values`. By context on a `sized` selection, the estimates come from `sizing`; otherwise they
/// are those of a not-sized selection, whose accelerator estimate is the whole-pool claim. Full
/// GPU holds its claim while running and, on unified memory, leaves free the margin the claim
/// names; by context holds it only for an engine path that `grows_after_ready`.
pub(crate) fn resolve_memory(
    mode: MemoryMode,
    sized: bool,
    grows_after_ready: bool,
    target: Option<&TargetMemory>,
    schema: &EngineParameterSchema,
    values: &ParameterValues,
    sizing: impl FnOnce() -> Result<Vec<ScalarResourceEstimate>, ModelLaunchResolutionError>,
) -> Result<(Vec<ScalarResourceEstimate>, ResolvedMemory), ModelLaunchResolutionError> {
    let sized_estimates = mode == MemoryMode::ByContext && sized;
    let estimates = if sized_estimates {
        sizing()?
    } else {
        not_sized_estimates(mode, target, schema, values)?
    };
    let whole_pool_claim = !sized_estimates
        && estimates
            .iter()
            .any(|estimate| estimate.resource == ACCELERATOR_MEMORY_RESOURCE);
    let memory = match mode {
        MemoryMode::ByContext => ResolvedMemory {
            mode,
            claim_while_running: grows_after_ready,
            engine_margin_bytes: None,
            whole_pool_claim,
        },
        MemoryMode::FullGpu => ResolvedMemory {
            mode,
            claim_while_running: true,
            engine_margin_bytes: target
                .and_then(|target| target.whole_pool_claim.as_ref())
                .and_then(|claim| claim.margin_bytes),
            whole_pool_claim,
        },
    };
    Ok((estimates, memory))
}

/// The memory facts of the target a selection runs on that estimates without sizing read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TargetMemory {
    pub(crate) memory_architecture: MemoryArchitecture,

    /// What a deployment taking the target's whole pool claims there, absent when its memory
    /// reading doesn't give it.
    pub(crate) whole_pool_claim: Option<WholePoolClaim>,
}

impl TargetMemory {
    /// The bytes full GPU claims on the target, or why it can't run there: the memory reading
    /// gives no claim, or one of nothing, which leaves the engine nothing to size itself into.
    fn full_gpu_claim(&self) -> Result<u64, UnavailableMode> {
        match &self.whole_pool_claim {
            None => Err(UnavailableMode::FreeMemoryUnknown),
            Some(claim) if claim.bytes == 0 => Err(UnavailableMode::NoFreeMemory),
            Some(claim) => Ok(claim.bytes),
        }
    }
}

/// Estimates of a selection the catalog doesn't size, or one in full GPU: the whole-pool claim as
/// its accelerator estimate, and on dedicated memory the host memory its resolved host memory
/// parameters hold as its host estimate. On unified memory the claim already covers the host.
/// Without a target there is nothing to claim; full GPU on a target whose claim is unknown is
/// rejected, while by context leaves the accelerator estimate out.
fn not_sized_estimates(
    mode: MemoryMode,
    target: Option<&TargetMemory>,
    schema: &EngineParameterSchema,
    values: &ParameterValues,
) -> Result<Vec<ScalarResourceEstimate>, ModelLaunchResolutionError> {
    let Some(target) = target else {
        return Ok(Vec::new());
    };
    let mut estimates = Vec::new();
    match &target.whole_pool_claim {
        Some(claim) => estimates.push(bytes_estimate(ACCELERATOR_MEMORY_RESOURCE, claim.bytes)),
        None if mode == MemoryMode::FullGpu => {
            return Err(ModelLaunchResolutionError::FreeMemoryUnknown);
        }
        None => {}
    }
    if target.memory_architecture == MemoryArchitecture::Dedicated
        && let Some(host_bytes) = host_parameter_bytes(schema, values)
    {
        estimates.push(bytes_estimate(HOST_MEMORY_RESOURCE, host_bytes));
    }
    Ok(estimates)
}

/// Host memory the values of the schema's host memory parameters hold, absent when no such
/// parameter has a value.
fn host_parameter_bytes(schema: &EngineParameterSchema, values: &ParameterValues) -> Option<u64> {
    schema
        .parameters
        .iter()
        .filter_map(|definition| match definition.parameter_type.as_ref() {
            Some(ParameterType::UnsignedInteger(range))
                if range.memory_pool == Some(MemoryPool::Host as i32) =>
            {
                let value = unsigned_parameter_value(values, &definition.parameter_id)?;
                // A size too large for bytes still holds at least all the memory there is.
                Some(memory_bytes(&range.unit, value).unwrap_or(u64::MAX))
            }
            _ => None,
        })
        .reduce(u64::saturating_add)
}

fn bytes_estimate(resource: &str, value: u64) -> ScalarResourceEstimate {
    ScalarResourceEstimate {
        resource: resource.to_owned(),
        value,
        unit: "bytes".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::catalog::v1::{ParameterValue, parameter_value};

    use super::*;

    #[test]
    fn an_unset_mode_takes_by_context_for_a_total_else_picks_an_available_mode_by_context_first_when_sized()
     {
        let total = ParameterValues {
            values: vec![ParameterValue {
                parameter_id: TOTAL_CONTEXT_PARAMETER_ID.to_owned(),
                value: Some(parameter_value::Value::UnsignedInteger(32_768)),
            }],
        };
        let none = ParameterValues::default();
        let both = AvailableModes {
            by_context: true,
            full_gpu: true,
        };
        let by_context_only = AvailableModes {
            full_gpu: false,
            ..both
        };
        let full_gpu_only = AvailableModes {
            by_context: false,
            ..both
        };
        let neither = AvailableModes {
            by_context: false,
            full_gpu: false,
        };
        let pick = |requested: Option<DeploymentMemoryMode>, available, sized, values| {
            MemoryMode::resolve(requested.as_ref(), available, sized, values)
        };

        assert_eq!(pick(None, both, true, &none), MemoryMode::ByContext);
        assert_eq!(pick(None, both, false, &total), MemoryMode::ByContext);
        assert_eq!(pick(None, both, false, &none), MemoryMode::FullGpu);
        // A mode with nothing set names none.
        assert_eq!(
            pick(Some(DeploymentMemoryMode::default()), both, false, &none),
            MemoryMode::FullGpu
        );
        // Where full GPU has no memory to claim, a not-sized selection gets by context.
        assert_eq!(
            pick(None, by_context_only, false, &none),
            MemoryMode::ByContext
        );
        // A total asks for by context even where it needs sizing, so the launch says why.
        assert_eq!(
            pick(None, full_gpu_only, false, &total),
            MemoryMode::ByContext
        );
        // With neither available, the pick is the one a launch rejects with its reason.
        assert_eq!(pick(None, neither, true, &none), MemoryMode::ByContext);
        assert_eq!(pick(None, neither, false, &none), MemoryMode::FullGpu);
        // A named mode wins over the pick, available or not.
        assert_eq!(
            pick(
                Some(MemoryMode::FullGpu.to_proto()),
                by_context_only,
                true,
                &total
            ),
            MemoryMode::FullGpu
        );
        assert_eq!(
            pick(
                Some(MemoryMode::ByContext.to_proto()),
                full_gpu_only,
                false,
                &none
            ),
            MemoryMode::ByContext
        );
    }

    #[test]
    fn full_gpu_claims_the_whole_pool_or_says_why_it_cant() {
        let target = |bytes: Option<u64>| TargetMemory {
            memory_architecture: MemoryArchitecture::Dedicated,
            whole_pool_claim: bytes.map(|bytes| WholePoolClaim {
                bytes,
                margin_bytes: None,
                unknown_claim: None,
            }),
        };

        assert_eq!(target(Some(4096)).full_gpu_claim(), Ok(4096));
        assert_eq!(
            target(Some(0)).full_gpu_claim(),
            Err(UnavailableMode::NoFreeMemory)
        );
        assert_eq!(
            target(None).full_gpu_claim(),
            Err(UnavailableMode::FreeMemoryUnknown)
        );
    }

    #[test]
    fn full_gpu_requires_a_context_per_request_only_from_an_engine_that_cant_pick_one() {
        let per_request = ParameterValues {
            values: vec![ParameterValue {
                parameter_id: CONTEXT_PER_REQUEST_PARAMETER_ID.to_owned(),
                value: Some(parameter_value::Value::UnsignedInteger(32_768)),
            }],
        };
        let none = ParameterValues::default();
        let check = |mode: MemoryMode, sizes_context_per_request, values| {
            mode.check_left_to_engine(sizes_context_per_request, values)
        };

        assert_eq!(
            check(MemoryMode::FullGpu, false, &none),
            Err(LaunchRejection::new(
                CONTEXT_PER_REQUEST_PARAMETER_ID,
                LaunchRejectionKind::Required
            ))
        );
        assert_eq!(check(MemoryMode::FullGpu, false, &per_request), Ok(()));
        assert_eq!(check(MemoryMode::FullGpu, true, &none), Ok(()));
        assert_eq!(check(MemoryMode::ByContext, false, &none), Ok(()));
    }

    #[test]
    fn by_context_is_refused_only_where_it_isnt_available() {
        let refused = |mode: MemoryMode, by_context| {
            matches!(
                mode.check_available(AvailableModes {
                    by_context,
                    full_gpu: true,
                }),
                Err(ModelLaunchResolutionError::ByContextNeedsSizing)
            )
        };

        assert!(refused(MemoryMode::ByContext, false));
        assert!(!refused(MemoryMode::ByContext, true));
        assert!(!refused(MemoryMode::FullGpu, false));
    }
}
