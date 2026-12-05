//! Translation and validation of the portable Basalt launch plan for a resolved deployment.
//!
//! From a resolved deployment snapshot it builds the canonical command line of Basalt's server, run
//! under the image's init: the model artifact mounted read-only with its pack, the deployment's
//! model identity as the served name, the listen address, the context per request and the parallel
//! requests, then the realized options: vision on or off, the KV cache precision, and the drafter
//! or none. On unified memory, full GPU leaves the whole-pool claim's engine margin free, since
//! Basalt reserves nothing there by default. Basalt holds one elastic context pool it sizes itself,
//! so a snapshot carrying a total context is refused. Custom arguments are refused too, since the
//! server hands unknown words to its engine. It also checks that a retained plan exactly matches the
//! plan its resolved state would produce, and that image input is offered exactly while vision is on.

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
        basalt::v1::{BasaltResolvedModelState, basalt_option_realization::Realization},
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
use crate::model::memory_mode::MemoryMode;

pub(super) const PLAN_FORMAT_VERSION: u32 = 1;
pub(super) const MODEL_BINDING_ID: &str = "model";
/// KV cache precisions a KV cache precision option may offer, as Basalt names its KV cache types.
/// The engine takes others with their own accuracy and attention trade-offs.
pub(super) const KV_CACHE_PRECISIONS: [&str; 2] = ["int8", "fp16"];
/// Most draft tokens an MTP window holds: Basalt verifies at most 8 tokens a step, the last accepted
/// one and up to 7 drafts.
pub(super) const MAXIMUM_MTP_DRAFT_TOKENS: u64 = 7;
/// The image's init, run explicitly because the runtime replaces the image's entrypoint with the
/// workload's executable; it reaps the engine process and forwards stop signals to the server.
const INIT_BINARY: &str = "tini";
/// Engine parameter bounding the host conversation cache, in MiB; 0 leaves it off.
pub(super) const CONVERSATION_CACHE_PARAMETER_ID: &str = "conversation-cache-mib";
const SERVER_BINARY: &str = "basalt";
const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Produces the single portable desired plan for an accepted Basalt selection.
pub(crate) fn translate(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<PortableModelLaunchPlan, BasaltPlanError> {
    let state = resolved_state(snapshot)?;
    let fixed = state
        .fixed_settings
        .as_ref()
        .ok_or(BasaltPlanError::NoFixedSettings)?;
    if !valid_fixed_settings(fixed) {
        return Err(BasaltPlanError::InvalidResolvedState);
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
    if let Some(token) = snapshot.custom_argument_tokens.first() {
        return Err(BasaltPlanError::CustomArgument(
            crate::model::engine::custom_argument_flag(token).to_owned(),
        ));
    }
    if unsigned_parameter(snapshot, TOTAL_CONTEXT_PARAMETER_ID).is_some() {
        return Err(BasaltPlanError::TotalContext);
    }
    let context_per_request = positive_parameter(snapshot, CONTEXT_PER_REQUEST_PARAMETER_ID)?;
    let parallel_requests = positive_parameter(snapshot, PARALLEL_REQUESTS_PARAMETER_ID)?;
    let options = selected_options(snapshot, state)?;

    let mut arguments = literals([INIT_BINARY, "--", SERVER_BINARY, "serve", "--model"]);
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
        "--vision",
        if options.vision { "dynamic" } else { "off" },
    ]));
    if let Some(precision) = options.kv_cache_precision {
        arguments.extend(literals(["--kv", precision]));
    }
    match options.drafting {
        None => {}
        Some(Drafting::Off) => arguments.extend(literals(["--spec", "0"])),
        // The window holds the last accepted token and the drafts.
        Some(Drafting::Mtp { draft_tokens }) => arguments.extend(literals([
            "--drafter",
            "mtp",
            "--spec",
            &(draft_tokens + 1).to_string(),
        ])),
        Some(Drafting::Dflash2) => arguments.extend(literals(["--drafter", "dflash2"])),
    }
    if MemoryMode::of_snapshot(snapshot)? == MemoryMode::FullGpu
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
    let vision = selected_options(snapshot, resolved_state(snapshot)?)?.vision;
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

fn resolved_state(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<&BasaltResolvedModelState, BasaltPlanError> {
    snapshot
        .resolved_engine_state
        .as_ref()
        .filter(|state| {
            state.engine_kind == EngineKind::Basalt as i32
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

/// Reads each realized option's resolved values: vision's switch, the KV cache precision, which
/// must be one Basalt launches, and the drafting option that is on, an MTP count or a DFlash switch
/// by the parameter it declares.
fn selected_options<'a>(
    snapshot: &'a ResolvedLocalModelDeploymentSnapshot,
    state: &'a BasaltResolvedModelState,
) -> Result<SelectedOptions<'a>, BasaltPlanError> {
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
                    .filter(|precision| KV_CACHE_PRECISIONS.contains(precision))
                    .ok_or(BasaltPlanError::InvalidResolvedState)?;
                options.kv_cache_precision = Some(precision);
            }
            Some(Realization::Drafting(_)) => {
                let drafting = if !speculative_option_active(values) {
                    Drafting::Off
                } else if let Some(draft_tokens) =
                    unsigned_value(values, SPECULATIVE_TOKEN_COUNT_PARAMETER_ID)
                {
                    if draft_tokens > MAXIMUM_MTP_DRAFT_TOKENS {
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
        "Basalt takes no total context: it sizes its one context pool from the memory it finds \
         free; deploy in full GPU mode"
    )]
    TotalContext,

    #[error(
        "Basalt takes no custom arguments, but got {0:?}; its server hands unknown arguments to \
         its engine, where they could change options Dotcore sets"
    )]
    CustomArgument(String),

    #[error(transparent)]
    MemoryMode(#[from] crate::model::memory_mode::NoMemoryMode),
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::{
        ModelDeploymentSnapshot, ResolvedSizing, model_deployment_snapshot::Source,
    };

    use super::*;
    use crate::test_support::basalt::{
        Drafting, configuration, local_model_snapshot, local_model_snapshot_with, option_values,
        parameter_values, refresh_launch_plan,
    };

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
    fn a_total_context_is_refused_in_either_mode() {
        for mode in [MemoryMode::FullGpu, MemoryMode::ByContext] {
            let mut local = local(local_model_snapshot("qwen4-35b-a3b"));
            local.memory_mode = Some(mode.to_proto());
            local.engine_parameter_values = Some(parameter_values([
                (TOTAL_CONTEXT_PARAMETER_ID, 262_144),
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536),
                (PARALLEL_REQUESTS_PARAMETER_ID, 4),
            ]));

            assert_eq!(
                translate(&local).expect_err("total context").to_string(),
                "Basalt takes no total context: it sizes its one context pool from the memory it \
                 finds free; deploy in full GPU mode",
                "{mode:?}"
            );
            assert!(
                matches!(
                    validate_snapshot(&local),
                    Err(BasaltPlanError::TotalContext)
                ),
                "{mode:?}"
            );
        }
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
        let mut local = local(local_model_snapshot("qwen4-35b-a3b"));
        local.custom_argument_tokens = vec!["--ple-io=ram".to_owned()];

        assert!(matches!(
            translate(&local),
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

    fn local(snapshot: ModelDeploymentSnapshot) -> ResolvedLocalModelDeploymentSnapshot {
        let Some(Source::Local(local)) = snapshot.source else {
            panic!("local snapshot");
        };
        local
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
