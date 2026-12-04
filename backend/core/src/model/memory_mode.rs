//! The memory mode of a local deployment: whether its context values size the engine, or the
//! engine sizes itself to the target's whole memory pool.
//!
//! Resolution decides the mode before it derives any context value, so every caller that resolves a
//! launch applies one rule. The mode says which values an operator may set and which stay for the
//! engine, what memory a deployment that the catalog can't estimate claims, and whether that claim
//! holds while the deployment runs.

use dotcore_catalog::{
    ACCELERATOR_MEMORY_RESOURCE, Catalog, HOST_MEMORY_RESOURCE, ScalarResourceEstimate,
    SizingStatus,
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
        FullGpuMemoryModeOffer, LocalModelDeploymentConfiguration, MemoryModes,
        ResolvedLocalModelDeploymentSnapshot, deployment_memory_mode::Mode,
    },
};

use crate::{
    hardware::capacity::WholePoolClaim,
    model::{
        engine::unsigned_parameter_value,
        resolution::{ModelLaunchResolutionError, ResolvedLocalModelValues, evaluate_values},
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
    /// The mode `requested` names or, when it names none, the server's pick: by context when the
    /// selection is `sized` or `values` supply a total context, full GPU otherwise.
    pub(crate) fn resolve(
        requested: Option<&DeploymentMemoryMode>,
        sized: bool,
        values: &ParameterValues,
    ) -> Self {
        let supplies_total = unsigned_parameter_value(values, TOTAL_CONTEXT_PARAMETER_ID).is_some();
        match requested.and_then(|mode| mode.mode.as_ref()) {
            Some(Mode::ByContext(_)) => Self::ByContext,
            Some(Mode::FullGpu(_)) => Self::FullGpu,
            None if sized || supplies_total => Self::ByContext,
            None => Self::FullGpu,
        }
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

    /// Rejects supplied values the mode leaves to the engine: in full GPU, the total context and
    /// every parameter the engine release sizes itself.
    pub(crate) fn check_supplied(
        self,
        schema: &EngineParameterSchema,
        values: &ParameterValues,
    ) -> anyhow::Result<()> {
        if self == Self::ByContext {
            return Ok(());
        }
        if unsigned_parameter_value(values, TOTAL_CONTEXT_PARAMETER_ID).is_some() {
            anyhow::bail!(
                "engine parameter {TOTAL_CONTEXT_PARAMETER_ID:?} can't be set in full GPU mode, where the engine sizes its own context"
            );
        }
        if let Some(value) = values.values.iter().find(|value| {
            schema
                .engine_sized_parameter_ids
                .contains(&value.parameter_id)
        }) {
            anyhow::bail!(
                "engine parameter {:?} can't be set in full GPU mode, where the engine sizes it itself",
                value.parameter_id
            );
        }
        Ok(())
    }

    /// Rejects a by-context launch of a selection that isn't `sized` on an engine whose launch
    /// needs sizing by context (`by_context_needs_sizing`).
    pub(crate) fn check_sized(
        self,
        sized: bool,
        by_context_needs_sizing: bool,
    ) -> Result<(), ModelLaunchResolutionError> {
        if self == Self::ByContext && !sized && by_context_needs_sizing {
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

    /// Parameters the mode may leave unset for the engine to set: in full GPU the context values
    /// and the parameters the engine release sizes itself, none by context.
    pub(crate) fn may_leave_to_engine(self, schema: &EngineParameterSchema) -> Vec<&str> {
        match self {
            Self::ByContext => Vec::new(),
            Self::FullGpu => [TOTAL_CONTEXT_PARAMETER_ID, CONTEXT_PER_REQUEST_PARAMETER_ID]
                .into_iter()
                .chain(schema.engine_sized_parameter_ids.iter().map(String::as_str))
                .collect(),
        }
    }
}

/// The memory modes a configuration offers on the target it was `resolved` on, from its complete
/// `configuration`, and the mode a request naming none gets there. Full GPU is offered where the
/// target's memory reading gives a whole-pool claim of some memory. By context is offered where the selection is
/// sized, or where its engine launches by context without sizing.
pub(crate) fn memory_modes(
    catalog: &Catalog,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    resolved: &ResolvedLocalModelValues,
) -> MemoryModes {
    let sized = resolved.sizing_status != SizingStatus::NotSized;
    let default_mode = MemoryMode::resolve(
        None,
        sized,
        &configuration
            .engine_parameter_values
            .clone()
            .unwrap_or_default(),
    );
    // Values that by context rejects for another reason still leave the mode to pick.
    let by_context = sized
        || resolved.memory.mode == MemoryMode::ByContext
        || !matches!(
            evaluate_values(
                catalog,
                profile_id,
                &LocalModelDeploymentConfiguration {
                    memory_mode: Some(MemoryMode::ByContext.to_proto()),
                    ..configuration.clone()
                },
                &resolved.selection,
            ),
            Err(ModelLaunchResolutionError::ByContextNeedsSizing
                | ModelLaunchResolutionError::SizingUnavailable { .. })
        );
    let whole_pool_claim = resolved
        .selection
        .target_memory
        .as_ref()
        .and_then(|target| target.whole_pool_claim.as_ref())
        // A claim of nothing leaves the engine nothing to size itself into.
        .filter(|claim| claim.bytes > 0);
    MemoryModes {
        default_mode: Some(default_mode.to_proto()),
        by_context: by_context.then_some(ByContextMemoryModeOffer {}),
        full_gpu: whole_pool_claim.map(|claim| FullGpuMemoryModeOffer {
            whole_pool_claim_bytes: claim.bytes,
        }),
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
    fn an_unset_mode_picks_by_context_when_sized_or_given_a_total_and_full_gpu_otherwise() {
        let total = ParameterValues {
            values: vec![ParameterValue {
                parameter_id: TOTAL_CONTEXT_PARAMETER_ID.to_owned(),
                value: Some(parameter_value::Value::UnsignedInteger(32_768)),
            }],
        };
        let none = ParameterValues::default();
        let pick = |requested: Option<DeploymentMemoryMode>, sized, values| {
            MemoryMode::resolve(requested.as_ref(), sized, values)
        };

        assert_eq!(pick(None, true, &none), MemoryMode::ByContext);
        assert_eq!(pick(None, false, &total), MemoryMode::ByContext);
        assert_eq!(pick(None, false, &none), MemoryMode::FullGpu);
        // A mode with nothing set names none.
        assert_eq!(
            pick(Some(DeploymentMemoryMode::default()), false, &none),
            MemoryMode::FullGpu
        );
        // A named mode wins over the pick.
        assert_eq!(
            pick(Some(MemoryMode::FullGpu.to_proto()), true, &total),
            MemoryMode::FullGpu
        );
        assert_eq!(
            pick(Some(MemoryMode::ByContext.to_proto()), false, &none),
            MemoryMode::ByContext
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
    fn by_context_without_sizing_is_refused_only_on_an_engine_that_needs_sizing() {
        let refused = |mode: MemoryMode, sized, needs_sizing| {
            matches!(
                mode.check_sized(sized, needs_sizing),
                Err(ModelLaunchResolutionError::ByContextNeedsSizing)
            )
        };

        assert!(refused(MemoryMode::ByContext, false, true));
        assert!(!refused(MemoryMode::ByContext, true, true));
        assert!(!refused(MemoryMode::FullGpu, false, true));
        assert!(!refused(MemoryMode::ByContext, false, false));
    }
}
