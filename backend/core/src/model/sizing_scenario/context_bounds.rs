//! Answers how far each context field of a configuration can go and why, the derived
//! total of its values, and whether those values are overcommitted.
//!
//! Each upper bound is the smallest of the limits that apply to the field: the model's maximum
//! context, the engine's maximum, what the engine can use, and the largest fit on the target. The
//! engine's part comes from its release's context behavior, so these answers hold no engine rule;
//! they are advice and never block a launch. Where the engine sizes itself, it decides the total
//! context, so the total has no bound.

use dotcore_catalog::{
    context_behavior::FullPool,
    shared_parameters::{CONTEXT_PER_REQUEST_PARAMETER_ID, TOTAL_CONTEXT_PARAMETER_ID},
};
use dotcore_proto::dotcore::{
    catalog::v1::{EngineParameterSchema, ParameterValues},
    model::v1::{
        ContextBound, ContextBoundReason, ContextOvercommit, ContextOvercommitConsequence,
    },
};

use super::LargestContexts;
use crate::model::{
    engine::{EngineContext, unsigned_parameter_range},
    memory_mode::MemoryMode,
    resolution::ResolvedLocalModelValues,
};

/// The context answers for one configuration.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ContextAnswers {
    /// Upper bound of the total context; none when nothing bounds it.
    pub(crate) total_context_bound: Option<ContextBound>,

    /// Upper bound of the context per request; none when nothing bounds it.
    pub(crate) context_per_request_bound: Option<ContextBound>,

    /// Derived total of the configuration's context per request and parallel requests.
    pub(crate) derived_total_context_tokens: Option<u64>,

    /// What the engine does when the pool fills, while the values are overcommitted.
    pub(crate) overcommit: Option<ContextOvercommit>,
}

/// Answers the context bounds, the derived total and the overcommit of `resolved`, with the
/// largest fits found on a target, if any. In full GPU the total context has no bound, since the
/// engine decides it.
pub(crate) fn context_answers(
    resolved: &ResolvedLocalModelValues,
    largest: &LargestContexts,
) -> ContextAnswers {
    values_context_answers(
        &resolved.selection.context,
        &resolved.engine_parameter_schema,
        &resolved.engine_parameter_values,
        resolved.memory.mode,
        largest,
    )
}

/// Answers the context bounds, the derived total and the overcommit of complete engine parameter
/// `values` on a configuration's engine `context`, in a memory mode, with the largest fits found on
/// a target, if any.
pub(super) fn values_context_answers(
    context: &EngineContext,
    schema: &EngineParameterSchema,
    engine_parameter_values: &ParameterValues,
    mode: MemoryMode,
    largest: &LargestContexts,
) -> ContextAnswers {
    let behavior = context.behavior();
    let values = context.values(engine_parameter_values);
    let maximum = context.maximum_context_tokens();
    let engine_maximum = |parameter_id| {
        unsigned_parameter_range(schema, parameter_id).and_then(|range| range.maximum)
    };

    // In full GPU the engine decides the total context, which can't be set. Only an engine that
    // splits its total into request shares resolves one, by arithmetic, so only it derives one.
    let total_context_bound = unsigned_parameter_range(schema, TOTAL_CONTEXT_PARAMETER_ID)
        .filter(|_| mode != MemoryMode::FullGpu)
        .and_then(|_| {
            smallest([
                (
                    engine_maximum(TOTAL_CONTEXT_PARAMETER_ID),
                    ContextBoundReason::EngineMaximum,
                ),
                (
                    behavior.usable_total(&values, maximum),
                    ContextBoundReason::EngineCannotUseMore,
                ),
                (largest.total_context_tokens, ContextBoundReason::LargestFit),
            ])
        });
    // A total context below the context per request is raised to fit rather than bounding it. A
    // pool that can't be overcommitted rejects a context per request whose derived total doesn't
    // fit, so its fit bounds the context per request too.
    let context_per_request_bound =
        unsigned_parameter_range(schema, CONTEXT_PER_REQUEST_PARAMETER_ID).and_then(|_| {
            smallest([
                (Some(maximum), ContextBoundReason::ModelMaximum),
                (
                    engine_maximum(CONTEXT_PER_REQUEST_PARAMETER_ID),
                    ContextBoundReason::EngineMaximum,
                ),
                (
                    largest
                        .all_at_once_context_tokens_per_request
                        .filter(|_| !behavior.can_be_overcommitted()),
                    ContextBoundReason::LargestFit,
                ),
            ])
        });
    ContextAnswers {
        total_context_bound,
        context_per_request_bound,
        derived_total_context_tokens: values.total_context.and(values.context_per_request).map(
            |per_request| behavior.derived_total(per_request, values.parallel_requests, maximum),
        ),
        overcommit: behavior
            .overcommit(
                &values,
                maximum,
                behavior.host_cache_active(engine_parameter_values),
            )
            .map(overcommit_message),
    }
}

/// The transport answer of an overcommitted start or configuration: what the engine then does.
pub(crate) fn overcommit_message(full_pool: FullPool) -> ContextOvercommit {
    let mut overcommit = ContextOvercommit::default();
    overcommit.set_consequence(match full_pool {
        FullPool::ActiveRequestsFail => ContextOvercommitConsequence::ActiveRequestsFail,
        FullPool::RequestsRecompute => ContextOvercommitConsequence::RequestsRecomputed,
        FullPool::RequestsSwapToHost => ContextOvercommitConsequence::RequestsSwapToHost,
    });
    overcommit
}

/// The smallest of the limits that apply, with its reason; on a tie, the lowest-numbered reason.
fn smallest<const N: usize>(
    limits: [(Option<u64>, ContextBoundReason); N],
) -> Option<ContextBound> {
    limits
        .into_iter()
        .filter_map(|(tokens, reason)| tokens.map(|tokens| (tokens, reason)))
        .min_by_key(|(tokens, reason)| (*tokens, *reason as i32))
        .map(|(tokens, reason)| {
            let mut bound = ContextBound {
                tokens,
                ..Default::default()
            };
            bound.set_reason(reason);
            bound
        })
}
