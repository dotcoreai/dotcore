//! Translation and validation of the portable Basalt launch plan for a resolved deployment.
//!
//! The plan binds a model pack and translates context, memory and the selected options into
//! arguments for Basalt's server. By context it holds each request's full context from the start
//! and bounds any expert cache. In full GPU the pack determines whether the engine reports a
//! pool ceiling, guarantees full windows, or only caps individual requests.
//! Full GPU leaves room for the whole-pool margin on unified memory.
//!
//! Every argument is owned by the plan, since the server hands unknown arguments to the engine.
//! The retained plan must match the resolved state, and only vision-enabled plans offer images.

use dotcore_catalog::{
    options::{
        KV_CACHE_PRECISION_PARAMETER_ID, SPECULATIVE_TOKEN_COUNT_PARAMETER_ID, boolean_value,
        speculative_option_active, string_value, unsigned_value,
    },
    shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        TOTAL_CONTEXT_PARAMETER_ID,
    },
};
use dotcore_proto::dotcore::{
    catalog::v1::parameter_value::Value as EngineParameterValueKind,
    engine::{
        basalt::v1::{
            BasaltFixedModelSettings, BasaltResolvedModelState,
            basalt_option_realization::Realization,
        },
        v1::{EngineKind, resolved_engine_model_state::State},
    },
    model::v1::{
        PortableModelArtifactBinding, PortableModelLaunchArgumentToken, PortableModelLaunchPlan,
        ResolvedLocalModelDeploymentSnapshot,
        portable_model_artifact_binding::Artifact as BoundArtifact,
        portable_model_launch_argument_token::Value as ArgumentValue,
    },
    observation::v1::AcceleratorMemoryArchitecture,
};

use super::{SERVICE_PORT, valid_fixed_settings};
use crate::inference::memory_mode::MemoryMode;

pub(super) const PLAN_FORMAT_VERSION: u32 = 1;
pub(super) const MODEL_BINDING_ID: &str = "model";
// TODO: Size additional routed KV precisions and host-resident modes before exposing them.
/// KV cache precisions a KV cache precision option may offer, as Basalt names its KV cache types.
/// The engine takes others with their own accuracy and attention trade-offs.
pub(super) const KV_CACHE_PRECISIONS: [&str; 2] = ["int8", "fp16"];
/// KV cache types the dense Glimmer pack can use.
pub(super) const DENSE_KV_CACHE_PRECISIONS: [&str; 4] = ["int8", "fp16", "fp8", "nvfp4"];
/// Release with the qualified dense Glimmer pack path.
pub(super) const GLIMMER_RELEASE_ID: &str = "basalt-0-11-0";
pub(super) const GENERAL_RELEASE_ID: &str = "basalt-0-12-0";
// TODO: Size wider drafting windows and validate them per release before exposing them.
/// Most draft tokens supported on the Qwen path, not counting the accepted token.
pub(super) const MAXIMUM_MTP_DRAFT_TOKENS: u64 = 7;
/// Initializes the server process tree for images without a dedicated launcher.
const INIT_BINARY: &str = "tini";
/// Engine parameter bounding the host conversation cache, in MiB. At 0 the cache keeps no extra
/// conversations, but each idle parallel request still keeps its last one in host memory.
pub(super) const CONVERSATION_CACHE_PARAMETER_ID: &str = "conversation-cache-mib";
/// Engine parameter keeping each request's context in host memory with only this many tokens in
/// accelerator memory; 0 leaves it off.
pub(super) const KV_RESIDENT_PARAMETER_ID: &str = "kv-resident-tokens";
const SERVER_BINARY: &str = "basalt";
const BYTES_PER_MIB: u64 = 1024 * 1024;
/// Most expert cache slots Basalt counts, as a 32-bit signed number.
const MAXIMUM_EXPERT_CACHE_SLOTS: u64 = i32::MAX as u64;

/// Produces the single portable desired plan for an accepted Basalt selection.
pub(crate) fn translate(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<PortableModelLaunchPlan, BasaltPlanError> {
    translate_with_custom(snapshot, &[])
}

pub(crate) fn translate_with_custom(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    custom: &[String],
) -> Result<PortableModelLaunchPlan, BasaltPlanError> {
    let state = resolved_state(snapshot)?;
    let fixed = state
        .fixed_settings
        .as_ref()
        .ok_or(BasaltPlanError::NoFixedSettings)?;
    if !valid_fixed_settings(fixed) {
        return Err(BasaltPlanError::InvalidResolvedState);
    }
    let release_id = release_id(snapshot);
    if fixed.dense_pack != (release_id == GLIMMER_RELEASE_ID)
        || (fixed.mistral5_pack && release_id != GENERAL_RELEASE_ID)
    {
        return Err(BasaltPlanError::IncompatibleRelease {
            release_id: release_id.to_owned(),
        });
    }
    let model = snapshot
        .model_artifact
        .as_ref()
        .ok_or(BasaltPlanError::NoModelArtifact)?;
    if snapshot.resolved_options.len() != state.option_realizations.len()
        || !snapshot.auxiliary_artifacts.is_empty()
    {
        return Err(BasaltPlanError::InvalidResolvedState);
    }
    // The server hands every word it doesn't know to its engine, where any token could set an
    // option the plan owns.
    if let Some(token) = custom.first() {
        return Err(BasaltPlanError::CustomArgument(
            crate::model::engine::custom_argument_flag(token).to_owned(),
        ));
    }
    let mode = MemoryMode::of_snapshot(snapshot)?;
    let context_per_request = positive_parameter(snapshot, CONTEXT_PER_REQUEST_PARAMETER_ID)?;
    let parallel_requests = positive_parameter(snapshot, PARALLEL_REQUESTS_PARAMETER_ID)?;
    check_total_context(snapshot, mode, context_per_request, parallel_requests)?;
    let options = selected_options(snapshot, state, fixed)?;

    let mut arguments = match release_id {
        GLIMMER_RELEASE_ID | GENERAL_RELEASE_ID => literals(["dotcore-basalt", "serve", "--model"]),
        _ => literals([INIT_BINARY, "--", SERVER_BINARY, "serve", "--model"]),
    };
    arguments.push(binding(MODEL_BINDING_ID));
    arguments.extend(literals([
        "--alias",
        &snapshot.model_id,
        "--host",
        "0.0.0.0",
        "--port",
        &SERVICE_PORT.to_string(),
        "--max-context",
        &context_per_request.to_string(),
        "--max-running",
        &parallel_requests.to_string(),
    ]));
    if options.vision || !fixed.mistral5_pack {
        arguments.extend(literals([
            "--vision",
            if options.vision { "dynamic" } else { "off" },
        ]));
    }
    if let Some(precision) = options.kv_cache_precision {
        arguments.extend(literals(["--kv", precision]));
    }
    match options.drafting {
        None => {}
        Some(Drafting::Off) => arguments.extend(literals(["--spec", "0"])),
        // The window holds the last accepted token and the drafts.
        Some(Drafting::Mtp { draft_tokens }) => {
            if !fixed.mistral5_pack {
                arguments.extend(literals(["--drafter", "mtp"]));
            }
            arguments.extend(literals(["--spec", &(draft_tokens + 1).to_string()]));
        }
        // The dense pack's only drafter is embedded, and the engine selects it from the window.
        Some(Drafting::Dflash2) if fixed.dense_pack => arguments.extend(literals(["--spec", "16"])),
        Some(Drafting::Dflash2) => arguments.extend(literals(["--drafter", "dflash2"])),
    }
    if (mode == MemoryMode::FullGpu || fixed.mistral5_pack)
        && uses_unified_memory(snapshot)?
        && let Some(margin) = snapshot
            .sizing
            .as_ref()
            .and_then(|sizing| sizing.engine_margin_bytes)
    {
        // The reserve is in whole MiB; rounding up never leaves less than the margin free.
        arguments.extend(literals([
            "--vram-reserve-mib",
            &margin.div_ceil(BYTES_PER_MIB).to_string(),
        ]));
    }

    if let Some(cache) =
        unsigned_parameter(snapshot, CONVERSATION_CACHE_PARAMETER_ID).filter(|cache| *cache > 0)
    {
        arguments.extend(literals(["--conversation-cache-mib", &cache.to_string()]));
    }
    if let Some(tokens) =
        unsigned_parameter(snapshot, KV_RESIDENT_PARAMETER_ID).filter(|tokens| *tokens > 0)
    {
        // The setting turns off the pool Basalt grows in full GPU, whose size is the only report
        // of the total context there.
        if fixed.dense_pack {
            return Err(BasaltPlanError::InvalidResolvedState);
        }
        if mode == MemoryMode::FullGpu {
            return Err(BasaltPlanError::KvResidentFullGpu);
        }
        arguments.extend(literals(["--kv-resident", &tokens.to_string()]));
    }
    match select_context_pool(snapshot, fixed, mode)? {
        ContextPool::Dense { full_floor: true } => {
            arguments.extend(literals(["--kv-pool", "full"]));
        }
        ContextPool::Bounded(cache) => {
            arguments.extend(memory_bound_arguments(snapshot, fixed, cache)?);
        }
        ContextPool::Dense { full_floor: false }
        | ContextPool::Elastic
        | ContextPool::RequestCapOnly => {}
    }

    Ok(PortableModelLaunchPlan {
        arguments,
        format_version: PLAN_FORMAT_VERSION,
        artifact_bindings: vec![PortableModelArtifactBinding {
            binding_id: MODEL_BINDING_ID.to_owned(),
            artifact: Some(BoundArtifact::ModelArtifactId(model.artifact_id.clone())),
            read_only: true,
        }],
    })
}

/// Validates that a retained plan is canonical for its versioned resolved state.
pub(crate) fn validate_snapshot(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<(), BasaltPlanError> {
    if let Some(plan) = snapshot.desired_launch_plan.as_ref() {
        let found = plan.format_version;
        if found < PLAN_FORMAT_VERSION {
            return Err(BasaltPlanError::RetainedPlanFormat { found });
        }
        if found > PLAN_FORMAT_VERSION {
            return Err(BasaltPlanError::NewerRetainedPlanFormat { found });
        }
    }
    let expected = translate(snapshot)?;
    // Image input is offered exactly while vision is on.
    let state = resolved_state(snapshot)?;
    let fixed = state
        .fixed_settings
        .as_ref()
        .ok_or(BasaltPlanError::NoFixedSettings)?;
    let vision = selected_options(snapshot, state, fixed)?.vision;
    let image_capable = snapshot
        .input_capabilities
        .as_ref()
        .and_then(|capabilities| capabilities.image_input_capacity.as_ref())
        .is_some();
    if vision != image_capable {
        return Err(BasaltPlanError::InvalidResolvedState);
    }
    if snapshot.desired_launch_plan.as_ref() != Some(&expected) {
        return Err(BasaltPlanError::NonCanonicalPlan);
    }
    Ok(())
}

/// A shared Mistral 5 pool needs a lifetime claim. Only the request limits and conversation
/// cache can be configured; expert placement belongs to the engine.
fn valid_mistral5_launch(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    parallel_requests: u64,
) -> bool {
    let Some(sizing) = snapshot.sizing.as_ref() else {
        return false;
    };
    let Some(parameters) = snapshot.engine_parameter_values.as_ref() else {
        return false;
    };
    (match MemoryMode::of_snapshot(snapshot) {
        Ok(MemoryMode::FullGpu) => sizing.whole_pool_claim,
        Ok(MemoryMode::ByContext) => {
            !sizing.whole_pool_claim
                && sizing.accelerator_memory_bytes.is_some()
                && sizing.host_memory_bytes.is_some()
        }
        Err(_) => false,
    }) && sizing.claim_while_running
        && parallel_requests <= 64
        && parameters.values.iter().all(|value| {
            matches!(
                value.parameter_id.as_str(),
                CONTEXT_PER_REQUEST_PARAMETER_ID
                    | PARALLEL_REQUESTS_PARAMETER_ID
                    | CONVERSATION_CACHE_PARAMETER_ID
            )
        })
}

/// Returns the requested slot count when the release's loaded status must confirm it.
pub(super) fn required_serving_slots(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<Option<u64>, BasaltPlanError> {
    (release_id(snapshot) == GENERAL_RELEASE_ID)
        .then(|| positive_parameter(snapshot, PARALLEL_REQUESTS_PARAMETER_ID))
        .transpose()
}

fn release_id(snapshot: &ResolvedLocalModelDeploymentSnapshot) -> &str {
    snapshot
        .engine_artifact
        .as_ref()
        .map_or("", |artifact| artifact.engine_release_id.as_str())
}

/// Selects the context pool the launch plan starts, so readiness checks the same guarantee.
pub(super) fn context_pool(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<ContextPool, BasaltPlanError> {
    let fixed = resolved_state(snapshot)?
        .fixed_settings
        .as_ref()
        .ok_or(BasaltPlanError::NoFixedSettings)?;
    select_context_pool(snapshot, fixed, MemoryMode::of_snapshot(snapshot)?)
}

/// How Basalt backs the context it can serve.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ContextPool {
    /// Slots share a pool without a reported total or a guarantee of full windows.
    RequestCapOnly,

    /// A shared pool that grows into free memory after the expert cache; Basalt reports its ceiling.
    Elastic,

    /// Every request's whole context held from the start beside a configured expert cache.
    Bounded(ExpertCache),

    /// A shared pool for a dense pack. It guarantees one full context, or one per serving slot
    /// when the full floor is held.
    Dense { full_floor: bool },
}

fn select_context_pool(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    fixed: &BasaltFixedModelSettings,
    mode: MemoryMode,
) -> Result<ContextPool, BasaltPlanError> {
    if fixed.mistral5_pack {
        return if valid_mistral5_launch(
            snapshot,
            positive_parameter(snapshot, PARALLEL_REQUESTS_PARAMETER_ID)?,
        ) {
            Ok(ContextPool::RequestCapOnly)
        } else {
            Err(BasaltPlanError::InvalidResolvedState)
        };
    }
    if fixed.dense_pack {
        // The growing dense pool guarantees one full request but doesn't report what can fit
        // across multiple slots. Hold the full floor when multiple slots need to be backed.
        let full_floor = mode == MemoryMode::ByContext
            || positive_parameter(snapshot, PARALLEL_REQUESTS_PARAMETER_ID)? > 1;
        return Ok(ContextPool::Dense { full_floor });
    }
    match mode {
        MemoryMode::FullGpu => Ok(ContextPool::Elastic),
        MemoryMode::ByContext => Ok(ContextPool::Bounded(expert_cache(snapshot, fixed)?)),
    }
}

/// The whole expert slots a by-context launch's accelerator budget holds, or every slot of the
/// pack without a budget.
fn expert_cache(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    fixed: &BasaltFixedModelSettings,
) -> Result<ExpertCache, BasaltPlanError> {
    let parameter_id = &fixed.expert_vram_mib_parameter_id;
    let slot_bytes = fixed.expert_slot_bytes;
    if parameter_id.is_empty() {
        if fixed.expert_slot_count == 0 {
            return Err(BasaltPlanError::InvalidResolvedState);
        }
        return Ok(ExpertCache {
            slots: fixed.expert_slot_count,
            slot_bytes,
        });
    }
    let budget_mib = positive_parameter(snapshot, parameter_id)?;
    let slots = budget_mib.saturating_mul(BYTES_PER_MIB) / slot_bytes.max(1);
    if slots == 0 {
        return Err(BasaltPlanError::ExpertBudgetBelowOneSlot {
            parameter_id: parameter_id.clone(),
            budget_mib,
            slot_bytes,
        });
    }
    if slots > MAXIMUM_EXPERT_CACHE_SLOTS {
        return Err(BasaltPlanError::ExpertBudgetAboveSlotCount {
            parameter_id: parameter_id.clone(),
            budget_mib,
        });
    }
    Ok(ExpertCache { slots, slot_bytes })
}

/// An expert cache of whole slots, as Basalt holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ExpertCache {
    pub(super) slots: u64,
    pub(super) slot_bytes: u64,
}

impl ExpertCache {
    /// Whole MiB the cache takes, rounded down as Basalt reports it.
    pub(super) fn mib(self) -> u64 {
        self.slots.saturating_mul(self.slot_bytes) / BYTES_PER_MIB
    }
}

/// Full GPU takes no total context. By context takes only the derived total because each request
/// holds its whole context from the start.
fn check_total_context(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    mode: MemoryMode,
    context_per_request: u64,
    parallel_requests: u64,
) -> Result<(), BasaltPlanError> {
    let Some(total) = unsigned_parameter(snapshot, TOTAL_CONTEXT_PARAMETER_ID) else {
        return Ok(());
    };
    let derived = context_per_request.saturating_mul(parallel_requests);
    match mode {
        MemoryMode::FullGpu => Err(BasaltPlanError::TotalContext),
        MemoryMode::ByContext if total != derived => {
            Err(BasaltPlanError::TotalContextNotDerived { total, derived })
        }
        MemoryMode::ByContext => Ok(()),
    }
}

/// The arguments that bound Basalt's memory by context: an exact expert cache, the whole context
/// of every request backed from the start, and the experts' host copy budget where the
/// configuration keeps one.
fn memory_bound_arguments(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    fixed: &BasaltFixedModelSettings,
    cache: ExpertCache,
) -> Result<Vec<PortableModelLaunchArgumentToken>, BasaltPlanError> {
    // The elastic setting also turns off the context pool that grows into free memory after the
    // start, so the memory at ready holds every request's whole context.
    let mut arguments = literals(["--expert-cache", &cache.slots.to_string(), "--vram-elastic"]);
    if !fixed.expert_host_memory_mib_parameter_id.is_empty() {
        let budget_mib = positive_parameter(snapshot, &fixed.expert_host_memory_mib_parameter_id)?;
        arguments.extend(literals(["--resident-budget-gib", &gib_text(budget_mib)]));
    }
    Ok(arguments)
}

/// Writes MiB as the exact GiB decimal Basalt reads back to the same bytes: 1024 divides into a
/// decimal of at most ten places, so no budget rounds to 0.
fn gib_text(mib: u64) -> String {
    const MIB_PER_GIB: u64 = 1024;
    // 10^10 / 1024: the ten-place decimal of one MiB in GiB.
    const TEN_PLACES_PER_MIB: u64 = 9_765_625;

    let whole = mib / MIB_PER_GIB;
    let fraction = mib % MIB_PER_GIB;
    if fraction == 0 {
        return whole.to_string();
    }
    let places = format!("{:010}", fraction * TEN_PLACES_PER_MIB);
    format!("{whole}.{}", places.trim_end_matches('0'))
}

fn resolved_state(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<&BasaltResolvedModelState, BasaltPlanError> {
    snapshot
        .resolved_engine_state
        .as_ref()
        .filter(|state| {
            state.engine_kind() == EngineKind::Basalt
                && state.semantics_version == super::realization::SEMANTICS_VERSION
        })
        .and_then(|state| state.state.as_ref())
        .and_then(|state| match state {
            State::Basalt(state) => Some(state),
            _ => None,
        })
        .ok_or(BasaltPlanError::InvalidResolvedState)
}

/// Options of a Basalt launch as resolved for one deployment.
struct SelectedOptions<'a> {
    /// Whether the engine reads images.
    vision: bool,

    /// KV cache precision to launch with, or none to keep the engine's default.
    kv_cache_precision: Option<&'a str>,

    /// Drafter to launch with, or none to keep the engine's default when no option realizes one.
    drafting: Option<Drafting>,
}

/// How a launch with drafting options drafts.
#[derive(Clone, Copy)]
enum Drafting {
    /// No drafting option is on.
    Off,

    /// The pack's MTP drafter proposes up to `draft_tokens` tokens a step.
    Mtp { draft_tokens: u64 },

    /// The pack's DFlash 2 block drafter proposes its fixed block.
    Dflash2,
}

pub(super) fn kv_precisions(fixed: &BasaltFixedModelSettings) -> &'static [&'static str] {
    if fixed.mistral5_pack {
        &["fp8", "int8"]
    } else if fixed.dense_pack {
        &DENSE_KV_CACHE_PRECISIONS
    } else {
        &KV_CACHE_PRECISIONS
    }
}

pub(super) fn max_draft_tokens(fixed: &BasaltFixedModelSettings) -> u64 {
    if fixed.mistral5_pack {
        3
    } else {
        MAXIMUM_MTP_DRAFT_TOKENS
    }
}

/// Reads each realized option's resolved values: vision's switch, the KV cache precision, which
/// must be one Basalt launches, and the drafting option that is on, an MTP count or a DFlash switch
/// by the parameter it declares.
fn selected_options<'a>(
    snapshot: &'a ResolvedLocalModelDeploymentSnapshot,
    state: &'a BasaltResolvedModelState,
    fixed: &BasaltFixedModelSettings,
) -> Result<SelectedOptions<'a>, BasaltPlanError> {
    let precisions = kv_precisions(fixed);
    let mut options = SelectedOptions {
        vision: false,
        kv_cache_precision: None,
        drafting: None,
    };
    for realization in &state.option_realizations {
        let values = snapshot
            .resolved_options
            .iter()
            .filter_map(|option| option.values.as_ref())
            .find(|values| values.option_id == realization.option_id)
            .ok_or(BasaltPlanError::InvalidResolvedState)?;
        match realization.realization.as_ref() {
            Some(Realization::Vision(vision)) => {
                options.vision = boolean_value(values, &vision.enabled_parameter_id)
                    .ok_or(BasaltPlanError::InvalidResolvedState)?;
            }
            Some(Realization::KvCachePrecision(_)) => {
                let precision = string_value(values, KV_CACHE_PRECISION_PARAMETER_ID)
                    .filter(|precision| precisions.contains(precision))
                    .ok_or(BasaltPlanError::InvalidResolvedState)?;
                options.kv_cache_precision = Some(precision);
            }
            Some(Realization::Drafting(_)) => {
                let count = unsigned_value(values, SPECULATIVE_TOKEN_COUNT_PARAMETER_ID);
                if fixed.mistral5_pack && count.is_none() {
                    return Err(BasaltPlanError::InvalidResolvedState);
                }
                let drafting = if !speculative_option_active(values) {
                    Drafting::Off
                } else if let Some(draft_tokens) = count {
                    if fixed.dense_pack || draft_tokens > max_draft_tokens(fixed) {
                        return Err(BasaltPlanError::InvalidResolvedState);
                    }
                    Drafting::Mtp { draft_tokens }
                } else {
                    Drafting::Dflash2
                };
                options.drafting = match (options.drafting, drafting) {
                    (None | Some(Drafting::Off), drafting) => Some(drafting),
                    (on, Drafting::Off) => on,
                    // The catalog lets at most one speculative decoding option be on.
                    _ => return Err(BasaltPlanError::InvalidResolvedState),
                };
            }
            None => return Err(BasaltPlanError::InvalidResolvedState),
        }
    }
    Ok(options)
}

fn uses_unified_memory(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<bool, BasaltPlanError> {
    match snapshot
        .selected_target
        .as_ref()
        .map(|target| target.accelerator_memory_architecture())
    {
        Some(AcceleratorMemoryArchitecture::Dedicated) => Ok(false),
        Some(AcceleratorMemoryArchitecture::Unified) => Ok(true),
        Some(AcceleratorMemoryArchitecture::Unspecified) | None => {
            Err(BasaltPlanError::NoMemoryArchitecture)
        }
    }
}

fn positive_parameter(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    parameter_id: &str,
) -> Result<u64, BasaltPlanError> {
    unsigned_parameter(snapshot, parameter_id)
        .filter(|value| *value > 0)
        .ok_or_else(|| BasaltPlanError::ParameterNotConfigured(parameter_id.to_owned()))
}

fn unsigned_parameter(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
    parameter_id: &str,
) -> Option<u64> {
    snapshot
        .engine_parameter_values
        .as_ref()
        .and_then(|values| {
            values
                .values
                .iter()
                .find(|value| value.parameter_id == parameter_id)
        })
        .and_then(|value| match value.value.as_ref() {
            Some(EngineParameterValueKind::UnsignedInteger(value)) => Some(*value),
            _ => None,
        })
}

fn literals<const N: usize>(values: [&str; N]) -> Vec<PortableModelLaunchArgumentToken> {
    values.into_iter().map(literal).collect()
}

fn literal(value: &str) -> PortableModelLaunchArgumentToken {
    PortableModelLaunchArgumentToken {
        value: Some(ArgumentValue::Literal(value.to_owned())),
    }
}

fn binding(binding_id: &str) -> PortableModelLaunchArgumentToken {
    PortableModelLaunchArgumentToken {
        value: Some(ArgumentValue::ArtifactBindingId(binding_id.to_owned())),
    }
}

/// Indicates that resolved values cannot produce a complete portable Basalt plan.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BasaltPlanError {
    #[error("Basalt launch plan has invalid resolved engine state")]
    InvalidResolvedState,

    #[error(
        "Basalt engine release {release_id:?} does not support this kind of pack; select the configuration's catalog release"
    )]
    IncompatibleRelease { release_id: String },

    #[error("Basalt launch plan is not canonical for its resolved state")]
    NonCanonicalPlan,

    #[error(
        "Basalt deployment was created with launch plan format {found}, which this Dotcore \
         version no longer supports; delete and recreate the deployment"
    )]
    RetainedPlanFormat { found: u32 },

    #[error(
        "Basalt deployment was created with launch plan format {found} by a newer Dotcore \
         version; upgrade Dotcore, or delete and recreate the deployment with this version"
    )]
    NewerRetainedPlanFormat { found: u32 },

    #[error("Basalt launch plan has no fixed settings")]
    NoFixedSettings,

    #[error("Basalt launch plan has no model artifact")]
    NoModelArtifact,

    #[error("Basalt launch plan has no selected target memory architecture")]
    NoMemoryArchitecture,

    #[error("Basalt launch plan has no valid value for engine parameter {0:?}")]
    ParameterNotConfigured(String),

    #[error(
        "Basalt takes no total context in full GPU mode, where it grows its one context pool into \
         the memory it finds free"
    )]
    TotalContext,

    #[error(
        "Basalt holds every request's whole context from the start in by-context mode, so its \
         total context is the context per request times the parallel requests, {derived} tokens, \
         not {total}"
    )]
    TotalContextNotDerived { total: u64, derived: u64 },

    #[error(
        "Basalt engine parameter {parameter_id:?} of {budget_mib} MiB holds no expert cache slot \
         of {slot_bytes} bytes; raise it"
    )]
    ExpertBudgetBelowOneSlot {
        parameter_id: String,
        budget_mib: u64,
        slot_bytes: u64,
    },

    #[error(
        "Basalt engine parameter {parameter_id:?} of {budget_mib} MiB holds more expert cache \
         slots than Basalt counts; lower it"
    )]
    ExpertBudgetAboveSlotCount {
        parameter_id: String,
        budget_mib: u64,
    },

    #[error(
        "Basalt keeps context in host memory with engine parameter \"kv-resident-tokens\" only \
         by context: in full GPU mode the setting turns off the context pool Basalt grows and \
         reports; set it to 0, or deploy by context"
    )]
    KvResidentFullGpu,

    #[error(
        "Basalt takes no custom arguments, but got {0:?}; its server hands unknown arguments to \
         its engine, where they could change options Dotcore sets"
    )]
    CustomArgument(String),

    #[error(transparent)]
    MemoryMode(#[from] crate::inference::memory_mode::NoMemoryMode),
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::{
        ModelDeploymentSnapshot, ResolvedSizing, model_deployment_snapshot::Source,
    };

    use super::*;
    use crate::model::engine::test_support::basalt::{
        Drafting, EXPERT_HOST_MEMORY_MIB_PARAMETER_ID, EXPERT_SLOT_BYTES,
        EXPERT_VRAM_MIB_PARAMETER_ID, configuration, local_model_snapshot,
        local_model_snapshot_with, option_values, parameter_values, refresh_launch_plan,
    };

    #[test]
    fn mistral5_uses_only_native_drafts_and_a_request_cap() {
        use crate::model::engine::test_support::basalt::mistral5_snapshot;

        for (slots, vision, precision, drafts, spec) in [
            (1, false, "fp8", 0, "0"),
            (2, true, "int8", 1, "2"),
            (64, true, "fp8", 3, "4"),
        ] {
            let mut local = mistral5_snapshot(vision, precision, Drafting::Mtp(drafts));
            local.engine_parameter_values = Some(parameter_values([
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 32_768),
                (PARALLEL_REQUESTS_PARAMETER_ID, slots),
            ]));
            refresh_launch_plan(&mut local);
            let mut expected = vec![
                "dotcore-basalt",
                "serve",
                "--model",
                "<model>",
                "--alias",
                "fixture",
                "--host",
                "0.0.0.0",
                "--port",
                "8080",
                "--max-context",
                "32768",
                "--max-running",
            ];
            let count = slots.to_string();
            expected.push(&count);
            if vision {
                expected.extend(["--vision", "dynamic"]);
            }
            expected.extend(["--kv", precision, "--spec", spec]);
            assert_eq!(argv(local.desired_launch_plan.as_ref().unwrap()), expected);
            validate_snapshot(&local).expect("canonical Mistral 5 plan");
            for release in ["basalt-0-7-3", GLIMMER_RELEASE_ID, "unknown"] {
                local.engine_artifact.as_mut().unwrap().engine_release_id = release.to_owned();
                assert!(matches!(
                    validate_snapshot(&local),
                    Err(BasaltPlanError::IncompatibleRelease { .. })
                ));
            }
        }
    }

    #[test]
    fn mistral5_rejects_unbacked_windows_and_unsupported_options() {
        use crate::model::engine::test_support::basalt::mistral5_snapshot;

        for (precision, drafting) in [
            ("fp16", Drafting::Off),
            ("fp8", Drafting::Dflash),
            ("fp8", Drafting::Mtp(4)),
        ] {
            assert!(translate(&mistral5_snapshot(false, precision, drafting)).is_err());
        }
        let mut local = mistral5_snapshot(false, "fp8", Drafting::Off);
        let sizing = local.sizing.take().unwrap();
        assert!(translate(&local).is_err());
        local.sizing = Some(sizing);
        local.sizing.as_mut().unwrap().claim_while_running = false;
        assert!(translate(&local).is_err());
        local.sizing.as_mut().unwrap().claim_while_running = true;
        local.memory_mode = Some(MemoryMode::ByContext.to_proto());
        assert!(translate(&local).is_err());
        local.memory_mode = Some(MemoryMode::FullGpu.to_proto());
        for (id, value) in [
            (PARALLEL_REQUESTS_PARAMETER_ID, 65),
            (KV_RESIDENT_PARAMETER_ID, 1),
            (TOTAL_CONTEXT_PARAMETER_ID, 65_536),
            (EXPERT_VRAM_MIB_PARAMETER_ID, 1),
            (EXPERT_HOST_MEMORY_MIB_PARAMETER_ID, 1),
        ] {
            let mut values = vec![(CONTEXT_PER_REQUEST_PARAMETER_ID, 32_768), (id, value)];
            if id != PARALLEL_REQUESTS_PARAMETER_ID {
                values.push((PARALLEL_REQUESTS_PARAMETER_ID, 2));
            }
            local.engine_parameter_values = Some(parameter_values(values));
            assert!(translate(&local).is_err(), "{id}");
        }
    }

    #[test]
    fn dense_pack_uses_its_embedded_drafter_and_only_the_applicable_memory_flags() {
        for (mode, parallel, vision, drafting, expected) in [
            (
                MemoryMode::FullGpu,
                1,
                false,
                Drafting::Dflash,
                &["--vision", "off", "--kv", "fp8", "--spec", "16"][..],
            ),
            (
                MemoryMode::FullGpu,
                4,
                false,
                Drafting::Dflash,
                &[
                    "--vision",
                    "off",
                    "--kv",
                    "fp8",
                    "--spec",
                    "16",
                    "--kv-pool",
                    "full",
                ][..],
            ),
            (
                MemoryMode::ByContext,
                1,
                true,
                Drafting::Off,
                &[
                    "--vision",
                    "dynamic",
                    "--kv",
                    "fp8",
                    "--spec",
                    "0",
                    "--kv-pool",
                    "full",
                ][..],
            ),
        ] {
            let mut local = dense_snapshot(vision, drafting);
            local.memory_mode = Some(mode.to_proto());
            local.engine_parameter_values = Some(parameter_values([
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536),
                (PARALLEL_REQUESTS_PARAMETER_ID, parallel),
            ]));
            refresh_launch_plan(&mut local);

            let plan = local.desired_launch_plan.as_ref().expect("dense plan");
            let command = argv(plan);
            assert_eq!(command[..3], ["dotcore-basalt", "serve", "--model"]);
            assert_eq!(command[14..], *expected);
            validate_snapshot(&local).expect("canonical dense plan");
        }
    }

    #[test]
    fn the_general_candidate_uses_the_storage_owner_launcher_with_the_same_routed_flags() {
        let mut local = local(local_model_snapshot("fixture"));
        local.engine_artifact.as_mut().unwrap().engine_release_id = "basalt-0-7-3".to_owned();
        let default = argv(&translate(&local).expect("default plan"));

        local.engine_artifact.as_mut().unwrap().engine_release_id = "basalt-0-12-0".to_owned();
        refresh_launch_plan(&mut local);
        let candidate = argv(local.desired_launch_plan.as_ref().unwrap());

        assert_eq!(default[..3], ["tini", "--", "basalt"]);
        assert_eq!(candidate[0], "dotcore-basalt");
        assert_eq!(candidate[1..], default[3..]);
        validate_snapshot(&local).expect("canonical candidate plan");
    }

    #[test]
    fn release_overrides_cannot_mix_the_general_and_glimmer_pack_paths() {
        let mut dense = dense_snapshot(false, Drafting::Dflash);
        for release in ["basalt-0-7-3", "basalt-0-12-0"] {
            dense.engine_artifact.as_mut().unwrap().engine_release_id = release.to_owned();
            assert!(matches!(
                translate(&dense),
                Err(BasaltPlanError::IncompatibleRelease { release_id }) if release_id == release
            ));
        }

        let mut routed = local(local_model_snapshot("fixture"));
        routed.engine_artifact.as_mut().unwrap().engine_release_id = GLIMMER_RELEASE_ID.to_owned();
        assert!(matches!(
            translate(&routed),
            Err(BasaltPlanError::IncompatibleRelease { release_id }) if release_id == GLIMMER_RELEASE_ID
        ));
    }

    fn dense_snapshot(vision: bool, drafting: Drafting) -> ResolvedLocalModelDeploymentSnapshot {
        let configuration = configuration();
        let mut local = local(local_model_snapshot_with(
            "muse-glimmer-1-5-30b",
            &option_values(&configuration, vision, "int8", drafting),
        ));
        local.engine_artifact.as_mut().unwrap().engine_release_id = GLIMMER_RELEASE_ID.to_owned();
        let Some(State::Basalt(state)) =
            local.resolved_engine_state.as_mut().unwrap().state.as_mut()
        else {
            panic!("Basalt state");
        };
        state.fixed_settings = Some(BasaltFixedModelSettings {
            pack_path: "Muse-Glimmer-1.5-30B-NVFP4.basalt".to_owned(),
            dense_pack: true,
            ..Default::default()
        });
        for (option, values) in local.resolved_options.iter_mut().zip(option_values(
            &configuration,
            vision,
            "fp8",
            drafting,
        )) {
            option.values = Some(values);
        }
        local
            .resolved_options
            .retain(|option| option.values.as_ref().unwrap().option_id != "mtp");
        state
            .option_realizations
            .retain(|option| option.option_id != "mtp");
        local.engine_parameter_values = Some(parameter_values([
            (CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536),
            (PARALLEL_REQUESTS_PARAMETER_ID, 4),
        ]));
        local
    }
    #[test]
    fn full_gpu_runs_the_server_under_init_with_its_context_and_option_defaults() {
        let local = local(local_model_snapshot("qwen4-35b-a3b"));

        let plan = translate(&local).expect("plan");

        assert_eq!(
            argv(&plan),
            [
                "tini",
                "--",
                "basalt",
                "serve",
                "--model",
                "<model>",
                "--alias",
                "qwen4-35b-a3b",
                "--host",
                "0.0.0.0",
                "--port",
                "8080",
                "--max-context",
                "65536",
                "--max-running",
                "4",
                "--vision",
                "off",
                "--kv",
                "int8",
                "--spec",
                "0",
            ]
        );
        assert_eq!(plan.format_version, PLAN_FORMAT_VERSION);
        assert_eq!(
            plan.artifact_bindings,
            [PortableModelArtifactBinding {
                binding_id: "model".to_owned(),
                artifact: Some(BoundArtifact::ModelArtifactId(
                    "fixture-basalt-pack".to_owned()
                )),
                read_only: true,
            }]
        );
        validate_snapshot(&local).expect("canonical profile plan");
    }

    #[test]
    fn each_option_value_selects_its_flags() {
        let configuration = configuration();
        for (vision, precision, drafting, expected) in [
            (
                true,
                "fp16",
                Drafting::Off,
                &["--vision", "dynamic", "--kv", "fp16", "--spec", "0"][..],
            ),
            (
                false,
                "int8",
                Drafting::Mtp(3),
                &[
                    "--vision",
                    "off",
                    "--kv",
                    "int8",
                    "--drafter",
                    "mtp",
                    "--spec",
                    "4",
                ][..],
            ),
            (
                false,
                "int8",
                Drafting::Mtp(7),
                &[
                    "--vision",
                    "off",
                    "--kv",
                    "int8",
                    "--drafter",
                    "mtp",
                    "--spec",
                    "8",
                ][..],
            ),
            (
                true,
                "int8",
                Drafting::Dflash,
                &[
                    "--vision",
                    "dynamic",
                    "--kv",
                    "int8",
                    "--drafter",
                    "dflash2",
                ][..],
            ),
        ] {
            let local = local(local_model_snapshot_with(
                "qwen4-35b-a3b",
                &option_values(&configuration, vision, precision, drafting),
            ));

            let plan = translate(&local).expect("plan");

            assert_eq!(
                argv(&plan)[16..],
                *expected,
                "vision {vision}, {precision}, {drafting:?}"
            );
            validate_snapshot(&local).expect("canonical plan");
        }
    }

    #[test]
    fn full_gpu_on_unified_memory_leaves_the_engine_margin_free_in_whole_mib() {
        // A margin a byte above 4 GiB rounds up to the next MiB.
        let margin = Some(4 * 1024 * 1024 * 1024 + 1);
        for (architecture, engine_margin_bytes, reserve) in [
            (AcceleratorMemoryArchitecture::Unified, margin, Some("4097")),
            (AcceleratorMemoryArchitecture::Unified, None, None),
            (AcceleratorMemoryArchitecture::Dedicated, margin, None),
        ] {
            let mut local = local(local_model_snapshot("qwen4-35b-a3b"));
            local
                .selected_target
                .as_mut()
                .expect("selected target")
                .accelerator_memory_architecture = architecture as i32;
            local.sizing = Some(ResolvedSizing {
                engine_margin_bytes,
                whole_pool_claim: true,
                claim_while_running: true,
                ..Default::default()
            });

            let plan = translate(&local).expect("plan");

            let argv = argv(&plan);
            let mut expected = vec!["--spec", "0"];
            expected.extend(
                reserve
                    .map(|reserve| ["--vram-reserve-mib", reserve])
                    .iter()
                    .flatten(),
            );
            assert_eq!(
                argv[argv.len() - expected.len()..],
                expected,
                "{architecture:?}, margin {engine_margin_bytes:?}"
            );
        }
    }

    #[test]
    fn the_conversation_cache_flag_is_emitted_only_above_zero() {
        let baseline =
            argv(&translate(&local(local_model_snapshot("qwen4-35b-a3b"))).expect("plan"));
        for (cache, expected) in [
            (None, &[][..]),
            (Some(0), &[][..]),
            (Some(8192), &["--conversation-cache-mib", "8192"][..]),
        ] {
            let mut local = local(local_model_snapshot("qwen4-35b-a3b"));
            let mut values = vec![
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536),
                (PARALLEL_REQUESTS_PARAMETER_ID, 4),
            ];
            values.extend(cache.map(|cache| (CONVERSATION_CACHE_PARAMETER_ID, cache)));
            local.engine_parameter_values = Some(parameter_values(values));

            let plan = translate(&local).expect("plan");

            let mut want = baseline.clone();
            want.extend(expected.iter().map(|flag| (*flag).to_owned()));
            assert_eq!(argv(&plan), want, "cache {cache:?}");
        }
    }

    #[test]
    fn the_kv_resident_flag_is_emitted_only_above_zero_and_only_by_context() {
        let baseline =
            argv(&translate(&by_context(131_072, 4, 17_283, Some(8_192))).expect("plan"));
        for (tokens, expected) in [
            (None, &[][..]),
            (Some(0), &[][..]),
            (Some(20_480), &["--kv-resident", "20480"][..]),
        ] {
            let mut local = by_context(131_072, 4, 17_283, Some(8_192));
            if let Some(tokens) = tokens {
                with_parameter(&mut local, KV_RESIDENT_PARAMETER_ID, tokens);
            }

            let argv = argv(&translate(&local).expect("plan"));

            // The memory bounds come last: the expert cache, the elastic setting, the host budget.
            let (head, bounds) = baseline.split_at(baseline.len() - 5);
            let mut want = head.to_vec();
            want.extend(expected.iter().map(|flag| (*flag).to_owned()));
            want.extend_from_slice(bounds);
            assert_eq!(argv, want, "tokens {tokens:?}");
        }

        let mut full_gpu = local(local_model_snapshot("qwen4-35b-a3b"));
        with_parameter(&mut full_gpu, KV_RESIDENT_PARAMETER_ID, 0);
        translate(&full_gpu).expect("full GPU with the setting off");
        with_parameter(&mut full_gpu, KV_RESIDENT_PARAMETER_ID, 20_480);
        assert_eq!(
            translate(&full_gpu).expect_err("full GPU").to_string(),
            "Basalt keeps context in host memory with engine parameter \"kv-resident-tokens\" only \
             by context: in full GPU mode the setting turns off the context pool Basalt grows and \
             reports; set it to 0, or deploy by context"
        );
    }

    #[test]
    fn by_context_bounds_the_expert_cache_the_host_copy_and_every_request_context() {
        let mut local = by_context(131_072, 4, 17_283, Some(8_192));

        let plan = translate(&local).expect("plan");

        let argv = argv(&plan);
        assert_eq!(
            argv[12..],
            [
                "--max-context",
                "131072",
                "--max-running",
                "4",
                "--vision",
                "off",
                "--kv",
                "int8",
                "--spec",
                "0",
                "--expert-cache",
                "10240",
                "--vram-elastic",
                "--resident-budget-gib",
                "8",
            ]
        );
        local.desired_launch_plan = Some(plan);
        validate_snapshot(&local).expect("canonical by-context plan");
        assert_eq!(
            context_pool(&local).expect("context pool"),
            ContextPool::Bounded(ExpertCache {
                slots: 10_240,
                slot_bytes: EXPERT_SLOT_BYTES,
            })
        );
    }

    #[test]
    fn a_configuration_without_expert_host_memory_passes_no_host_budget() {
        let mut local = by_context(32_768, 4, 17_283, None);
        let Some(State::Basalt(state)) = local
            .resolved_engine_state
            .as_mut()
            .and_then(|state| state.state.as_mut())
        else {
            panic!("Basalt state");
        };
        state
            .fixed_settings
            .as_mut()
            .expect("fixed settings")
            .expert_host_memory_mib_parameter_id
            .clear();

        let argv = argv(&translate(&local).expect("plan"));

        assert_eq!(
            argv[argv.len() - 3..],
            ["--expert-cache", "10240", "--vram-elastic"]
        );
    }

    #[test]
    fn a_configuration_without_an_expert_budget_caches_every_slot_of_the_pack() {
        let mut local = by_context(32_768, 4, 1, None);
        let Some(State::Basalt(state)) = local
            .resolved_engine_state
            .as_mut()
            .and_then(|state| state.state.as_mut())
        else {
            panic!("Basalt state");
        };
        let fixed = state.fixed_settings.as_mut().expect("fixed settings");
        fixed.expert_vram_mib_parameter_id.clear();
        fixed.expert_host_memory_mib_parameter_id.clear();
        fixed.expert_slot_count = 10_240;
        local
            .engine_parameter_values
            .as_mut()
            .expect("values")
            .values
            .retain(|value| value.parameter_id != EXPERT_VRAM_MIB_PARAMETER_ID);

        let plan = translate(&local).expect("plan");

        let argv = argv(&plan);
        assert_eq!(
            argv[argv.len() - 3..],
            ["--expert-cache", "10240", "--vram-elastic"]
        );
        local.desired_launch_plan = Some(plan);
        validate_snapshot(&local).expect("canonical by-context plan");
        assert_eq!(
            context_pool(&local).expect("context pool"),
            ContextPool::Bounded(ExpertCache {
                slots: 10_240,
                slot_bytes: EXPERT_SLOT_BYTES,
            })
        );
    }

    #[test]
    fn full_gpu_leaves_the_expert_cache_and_its_context_pool_to_the_engine() {
        let local = local(local_model_snapshot("qwen4-35b-a3b"));

        let argv = argv(&translate(&local).expect("plan"));

        for flag in ["--expert-cache", "--vram-elastic", "--resident-budget-gib"] {
            assert!(!argv.iter().any(|argument| argument == flag), "{flag}");
        }
        assert_eq!(
            context_pool(&local).expect("context pool"),
            ContextPool::Elastic
        );
    }

    #[test]
    fn the_expert_budget_rounds_down_to_whole_slots() {
        for (budget_mib, slots) in [(2, 1), (1_690, 1_001), (17_282, 10_239), (17_283, 10_240)] {
            let local = by_context(32_768, 4, budget_mib, Some(8_192));

            let argv = argv(&translate(&local).expect("plan"));

            assert_eq!(
                argv[argv.len() - 5..argv.len() - 3],
                ["--expert-cache".to_owned(), slots.to_string()],
                "{budget_mib} MiB"
            );
        }
    }

    #[test]
    fn an_expert_budget_below_one_slot_or_above_the_slot_count_has_no_plan() {
        let below = by_context(32_768, 4, 1, Some(8_192));
        assert_eq!(
            translate(&below).expect_err("below one slot").to_string(),
            "Basalt engine parameter \"expert-vram-mib\" of 1 MiB holds no expert cache slot of \
             1769728 bytes; raise it"
        );

        let above = by_context(32_768, 4, 4_000_000_000, Some(8_192));
        assert_eq!(
            translate(&above)
                .expect_err("above the slot count")
                .to_string(),
            "Basalt engine parameter \"expert-vram-mib\" of 4000000000 MiB holds more expert cache \
             slots than Basalt counts; lower it"
        );
    }

    #[test]
    fn the_host_budget_is_the_exact_gib_decimal() {
        for (mib, gib) in [
            (8_192, "8"),
            (1_536, "1.5"),
            (1, "0.0009765625"),
            (33_797, "33.0048828125"),
            (1_023, "0.9990234375"),
        ] {
            assert_eq!(gib_text(mib), gib, "{mib} MiB");
        }
    }

    #[test]
    fn by_context_takes_only_the_derived_total_and_full_gpu_none() {
        let derived = by_context(65_536, 4, 17_283, Some(8_192));
        translate(&derived).expect("the derived total");

        let mut other = derived.clone();
        other.engine_parameter_values = Some(parameter_values([
            (TOTAL_CONTEXT_PARAMETER_ID, 262_143),
            (CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536),
            (PARALLEL_REQUESTS_PARAMETER_ID, 4),
            (EXPERT_VRAM_MIB_PARAMETER_ID, 17_283),
            (EXPERT_HOST_MEMORY_MIB_PARAMETER_ID, 8_192),
        ]));
        assert_eq!(
            translate(&other).expect_err("another total").to_string(),
            "Basalt holds every request's whole context from the start in by-context mode, so its \
             total context is the context per request times the parallel requests, 262144 tokens, \
             not 262143"
        );

        let mut full_gpu = local(local_model_snapshot("qwen4-35b-a3b"));
        full_gpu.engine_parameter_values = Some(parameter_values([
            (TOTAL_CONTEXT_PARAMETER_ID, 262_144),
            (CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536),
            (PARALLEL_REQUESTS_PARAMETER_ID, 4),
        ]));
        assert_eq!(
            translate(&full_gpu).expect_err("total context").to_string(),
            "Basalt takes no total context in full GPU mode, where it grows its one context pool \
             into the memory it finds free"
        );
        assert!(matches!(
            validate_snapshot(&full_gpu),
            Err(BasaltPlanError::TotalContext)
        ));
    }

    #[test]
    fn a_launch_without_a_context_per_request_has_no_plan() {
        let mut local = local(local_model_snapshot("qwen4-35b-a3b"));
        local.engine_parameter_values =
            Some(parameter_values([(PARALLEL_REQUESTS_PARAMETER_ID, 4)]));

        assert_eq!(
            translate(&local)
                .expect_err("no context per request")
                .to_string(),
            "Basalt launch plan has no valid value for engine parameter \"context-per-request\""
        );
    }

    #[test]
    fn custom_arguments_are_refused() {
        let local = local(local_model_snapshot("qwen4-35b-a3b"));
        let custom = ["--ple-io=ram".to_owned()];

        assert!(matches!(
            super::translate_with_custom(&local,&custom),
            Err(BasaltPlanError::CustomArgument(flag)) if flag == "--ple-io"
        ));
    }

    #[test]
    fn validation_rejects_a_stale_plan_and_image_input_without_vision() {
        let mut stale = local(local_model_snapshot("qwen4-35b-a3b"));
        stale.model_id = "renamed".to_owned();
        assert!(matches!(
            validate_snapshot(&stale),
            Err(BasaltPlanError::NonCanonicalPlan)
        ));
        refresh_launch_plan(&mut stale);
        validate_snapshot(&stale).expect("refreshed plan");

        let mut older = stale.clone();
        older
            .desired_launch_plan
            .as_mut()
            .expect("plan")
            .format_version = 0;
        assert!(matches!(
            validate_snapshot(&older),
            Err(BasaltPlanError::RetainedPlanFormat { found: 0 })
        ));

        let mut images = stale;
        images.input_capabilities = configuration().input_capabilities;
        assert!(matches!(
            validate_snapshot(&images),
            Err(BasaltPlanError::InvalidResolvedState)
        ));
    }

    /// The fixture snapshot by context with `context_per_request` for `parallel_requests`, the
    /// derived total, and the expert budgets.
    fn by_context(
        context_per_request: u64,
        parallel_requests: u64,
        expert_vram_mib: u64,
        expert_host_memory_mib: Option<u64>,
    ) -> ResolvedLocalModelDeploymentSnapshot {
        let mut local = local(local_model_snapshot("qwen4-35b-a3b"));
        local.memory_mode = Some(MemoryMode::ByContext.to_proto());
        local.sizing = Some(ResolvedSizing::default());
        let mut values = vec![
            (
                TOTAL_CONTEXT_PARAMETER_ID,
                context_per_request * parallel_requests,
            ),
            (CONTEXT_PER_REQUEST_PARAMETER_ID, context_per_request),
            (PARALLEL_REQUESTS_PARAMETER_ID, parallel_requests),
            (EXPERT_VRAM_MIB_PARAMETER_ID, expert_vram_mib),
        ];
        values.extend(
            expert_host_memory_mib.map(|budget| (EXPERT_HOST_MEMORY_MIB_PARAMETER_ID, budget)),
        );
        local.engine_parameter_values = Some(parameter_values(values));
        local
    }

    fn local(snapshot: ModelDeploymentSnapshot) -> ResolvedLocalModelDeploymentSnapshot {
        let Some(Source::Local(local)) = snapshot.source else {
            panic!("local snapshot");
        };
        local
    }

    /// Sets one engine parameter of the deployment, replacing any value it had.
    fn with_parameter(
        local: &mut ResolvedLocalModelDeploymentSnapshot,
        parameter_id: &str,
        value: u64,
    ) {
        let values = local
            .engine_parameter_values
            .get_or_insert_with(Default::default);
        values
            .values
            .retain(|value| value.parameter_id != parameter_id);
        values
            .values
            .extend(parameter_values([(parameter_id, value)]).values);
    }

    /// The plan's arguments, with a binding shown as `<binding id>`.
    fn argv(plan: &PortableModelLaunchPlan) -> Vec<String> {
        plan.arguments
            .iter()
            .map(|argument| match argument.value.as_ref() {
                Some(ArgumentValue::Literal(value)) => value.clone(),
                Some(ArgumentValue::ArtifactBindingId(id)) => format!("<{id}>"),
                other => panic!("unexpected argument {other:?}"),
            })
            .collect()
    }
}
