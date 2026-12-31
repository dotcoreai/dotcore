//! Basalt-specific validation of catalog engine releases and model engine configurations.
//!
//! A Basalt release describes its Linux images, memory controls, and storage for logs and cache.
//! A configuration binds one self-contained pack and runs on one NVIDIA accelerator. Dense
//! packs have no expert cache; for other packs the launch settings describe the cache's slots
//! and memory budgets. Each declared option has an unambiguous realization supported by the pack.

use std::collections::BTreeSet;

use dotcore_catalog::{
    options::{SPECULATIVE_ENABLED_PARAMETER_ID, SPECULATIVE_TOKEN_COUNT_PARAMETER_ID},
    shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        TOTAL_CONTEXT_PARAMETER_ID, is_shared_parameter,
    },
};
use dotcore_domain::Accelerator;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineRelease, HardwareClass, Model, ModelConfigurationOption, ModelEngineConfiguration,
        ModelInputModality, ModelParallelShape, SpeculativeDecodingMethod, StoragePlacement,
        hugging_face_artifact_source::Content as HuggingFaceContent,
        model_option::Kind as ModelOptionKind,
        model_option_parameter_definition::ParameterType as ModelOptionParameterType,
        parameter_definition::ParameterType,
    },
    engine::{
        basalt::v1::{
            BasaltFixedModelSettings, BasaltModelConfiguration,
            basalt_option_realization::Realization,
        },
        v1::{EngineKind, engine_model_configuration::Configuration},
    },
    observation::v1::AcceleratorMemoryArchitecture,
};

use super::plan::{CONVERSATION_CACHE_PARAMETER_ID, KV_RESIDENT_PARAMETER_ID};
use crate::model::engine::{
    declaration::{classes_outside_vendors, offered_kv_cache_precisions, release_declares},
    release_host_cache_parameter_id,
};

/// Container folder where Basalt keeps the deployment's engine log and conversation cache.
const DATA_MOUNT_PATH: &str = "/data";

/// Accepts a release of non-empty unsigned-integer parameters that ships only Linux artifacts and
/// declares a deployment-scoped storage at the data folder. The catalog checks the shared
/// parameters' fixed shape, and each release declares Basalt's own bounds.
pub(crate) fn validate_engine_release(engine: &EngineRelease) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    if engine.engine_kind() != EngineKind::Basalt {
        errors.push(anyhow::anyhow!(
            "Basalt engine release has a mismatched engine kind"
        ));
    }
    let valid = engine.parameter_schema.as_ref().is_some_and(|schema| {
        !schema.parameters.is_empty()
            && schema.parameters.iter().all(|definition| {
                !definition.parameter_id.is_empty()
                    && matches!(
                        definition.parameter_type.as_ref(),
                        Some(ParameterType::UnsignedInteger(range)) if !range.unit.is_empty()
                    )
            })
    });
    if !valid {
        errors.push(anyhow::anyhow!(
            "Basalt engine release requires non-empty unsigned-integer parameter definitions"
        ));
    }
    let linux = engine.artifacts.iter().all(|artifact| {
        !artifact.selectors.is_empty()
            && artifact.selectors.iter().all(|selector| {
                selector
                    .platform
                    .as_ref()
                    .is_some_and(|platform| platform.operating_system == "linux")
            })
    });
    if !linux {
        errors.push(anyhow::anyhow!(
            "Basalt engine release supports only Linux artifacts"
        ));
    }
    let data_folder = engine.storage_bindings.iter().any(|binding| {
        binding.mount_path == DATA_MOUNT_PATH
            && binding
                .placements
                .iter()
                .map(|placement| StoragePlacement::try_from(*placement))
                .eq([Ok(StoragePlacement::Deployment)])
    });
    if !data_folder {
        errors.push(anyhow::anyhow!(
            "Basalt engine release must declare deployment-placed storage at {DATA_MOUNT_PATH}"
        ));
    }
    errors
}

/// Accepts supported hardware classes that select only NVIDIA accelerators. Selectors match
/// single-device targets only, so Basalt runs on exactly one NVIDIA accelerator. A configuration
/// with an expert memory budget, or one keeping context in host memory, runs on dedicated memory
/// only.
pub(crate) fn validate_hardware_support(
    configuration: &ModelEngineConfiguration,
    hardware_classes: &[&HardwareClass],
    engine: &EngineRelease,
) -> Vec<anyhow::Error> {
    let mut errors = classes_outside_vendors(hardware_classes, &[Accelerator::Nvidia])
        .into_iter()
        .map(|hardware_class_id| {
            anyhow::anyhow!(
                "configuration {:?} hardware class {hardware_class_id:?} must select only NVIDIA accelerators for Basalt",
                configuration.configuration_id
            )
        })
        .collect::<Vec<_>>();

    // On unified memory the expert cache already holds the experts in host memory: a host copy
    // would hold them twice, and Basalt also copies the experts a smaller cache leaves out.
    let unified = hardware_classes.iter().filter(|class| {
        class.selector.as_ref().is_some_and(|selector| {
            selector.memory_architecture() == AcceleratorMemoryArchitecture::Unified
        })
    });
    if let Some(fixed) = configured_fixed_settings(configuration) {
        for (parameter_id, budget) in [
            (&fixed.expert_vram_mib_parameter_id, "accelerator"),
            (&fixed.expert_host_memory_mib_parameter_id, "host"),
        ] {
            if parameter_id.is_empty() {
                continue;
            }
            errors.extend(unified.clone().map(|class| {
                anyhow::anyhow!(
                    "configuration {:?} hardware class {:?} shares host memory with the accelerator, which takes no expert {budget} memory budget; exclude that parameter",
                    configuration.configuration_id,
                    class.hardware_class_id
                )
            }));
        }
    }
    // Moving context from accelerator memory to host memory gains nothing when they are the same.
    if release_declares(engine, KV_RESIDENT_PARAMETER_ID) {
        errors.extend(unified.map(|class| {
            anyhow::anyhow!(
                "configuration {:?} hardware class {:?} shares host memory with the accelerator, so keeping context in host memory frees nothing; exclude {KV_RESIDENT_PARAMETER_ID:?}",
                configuration.configuration_id,
                class.hardware_class_id
            )
        }));
    }
    errors
}

pub(crate) fn validate_model_configuration(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    engine: &EngineRelease,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    if engine.engine_kind() != EngineKind::Basalt
        || configuration
            .engine_configuration
            .as_ref()
            .is_none_or(|wrapper| wrapper.engine_kind() != EngineKind::Basalt)
    {
        errors.push(anyhow::anyhow!(
            "Basalt configuration has a mismatched engine wrapper or release kind"
        ));
    }
    let Some(payload) = configuration.engine_configuration.as_ref() else {
        return errors;
    };
    let Some(Configuration::Basalt(payload)) = payload.configuration.as_ref() else {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has a payload that does not match Basalt",
            configuration.configuration_id
        ));
        return errors;
    };

    validate_payload(model, configuration, engine, payload, &mut errors);
    errors
}

fn validate_payload(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    engine: &EngineRelease,
    payload: &BasaltModelConfiguration,
    errors: &mut Vec<anyhow::Error>,
) {
    let Some(fixed) = payload.fixed_settings.as_ref() else {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires fixed Basalt settings",
            configuration.configuration_id
        ));
        return;
    };
    if !super::valid_fixed_settings(fixed) {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has invalid fixed Basalt settings: name a .basalt pack at a \
             plain relative path, with no expert settings for a dense pack or a positive expert \
             slot size for a pack with routed experts",
            configuration.configuration_id
        ));
    }

    if fixed.mistral5_pack && engine.engine_release_id != super::plan::GENERAL_RELEASE_ID {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires a Basalt release supporting Mistral 5, not {:?}",
            configuration.configuration_id,
            engine.engine_release_id
        ));
    }
    validate_parameters(configuration, engine, fixed, errors);
    validate_artifacts(model, configuration, fixed, errors);
    validate_execution_shape(configuration, errors);
    validate_inputs_and_options(model, configuration, payload, fixed, errors);
}

/// Every parameter of the configuration must reach the launch plan, so none can be set without
/// effect. The total context reaches it through the context per request and parallel requests by
/// context and as the pool Basalt sizes itself in full GPU, the host cache the release's context
/// behavior names is the conversation cache, and the fixed settings name the expert memory
/// parameters: distinct, declared and Basalt's own. A configuration caching every expert names the
/// pack's slot count instead of either.
fn validate_parameters(
    configuration: &ModelEngineConfiguration,
    engine: &EngineRelease,
    fixed: &BasaltFixedModelSettings,
    errors: &mut Vec<anyhow::Error>,
) {
    let declared = engine
        .parameter_schema
        .as_ref()
        .map(|schema| {
            schema
                .parameters
                .iter()
                .map(|definition| definition.parameter_id.as_str())
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    let host_cache = release_host_cache_parameter_id(engine);
    let mut launched = BTreeSet::from([
        TOTAL_CONTEXT_PARAMETER_ID,
        CONTEXT_PER_REQUEST_PARAMETER_ID,
        PARALLEL_REQUESTS_PARAMETER_ID,
    ]);
    launched.extend(
        host_cache
            .as_deref()
            .filter(|id| *id == CONVERSATION_CACHE_PARAMETER_ID),
    );
    if !fixed.dense_pack && !fixed.mistral5_pack {
        launched.extend(declared.get(KV_RESIDENT_PARAMETER_ID));
    }
    let expert_vram = fixed.expert_vram_mib_parameter_id.as_str();
    let expert_host = fixed.expert_host_memory_mib_parameter_id.as_str();
    // An expert pack without an accelerator budget caches every slot.
    if !fixed.dense_pack
        && (expert_vram.is_empty() != (fixed.expert_slot_count > 0)
            || (expert_vram.is_empty() && !expert_host.is_empty()))
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} must name an accelerator expert memory parameter, or instead the \
             pack's expert slot count and no host expert memory parameter",
            configuration.configuration_id
        ));
    }
    let references = [expert_vram, expert_host]
        .into_iter()
        .filter(|reference| !reference.is_empty())
        .collect::<Vec<_>>();
    if (!expert_vram.is_empty() && expert_vram == expert_host)
        || references.iter().any(|reference| {
            !declared.contains(reference)
                || is_shared_parameter(reference)
                || *reference == CONVERSATION_CACHE_PARAMETER_ID
                || *reference == KV_RESIDENT_PARAMETER_ID
        })
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has an invalid Basalt expert memory parameter reference",
            configuration.configuration_id
        ));
    }
    launched.extend(references);
    if declared != launched {
        errors.push(anyhow::anyhow!(
            "configuration {:?} must keep exactly the context and parallel request Basalt \
             parameters, the {CONVERSATION_CACHE_PARAMETER_ID} host cache when its context \
             behavior names it, the expert memory parameters its fixed settings name, and \
             {KV_RESIDENT_PARAMETER_ID} when its release declares it",
            configuration.configuration_id
        ));
    }
}

/// Accepts bindings that select no auxiliary artifact and whose model artifact is a snapshot
/// holding the pack the fixed settings name.
fn validate_artifacts(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    fixed: &BasaltFixedModelSettings,
    errors: &mut Vec<anyhow::Error>,
) {
    if configuration.artifact_bindings.is_empty() {
        errors.push(anyhow::anyhow!(
            "configuration {:?} binds no model artifact",
            configuration.configuration_id
        ));
    }
    for binding in &configuration.artifact_bindings {
        if !binding.auxiliary_artifact_ids.is_empty() {
            errors.push(anyhow::anyhow!(
                "configuration {:?} binding {:?} must select no auxiliary artifact, since Basalt \
                 reads every option from the pack",
                configuration.configuration_id,
                binding.binding_id
            ));
        }
        let holds_pack = model
            .artifacts
            .iter()
            .find(|artifact| artifact.artifact_id == binding.model_artifact_id)
            .and_then(|artifact| artifact.source.as_ref())
            .and_then(|source| source.content.as_ref())
            .is_some_and(|content| match content {
                HuggingFaceContent::Snapshot(snapshot) => snapshot
                    .files
                    .iter()
                    .any(|file| file.path == fixed.pack_path),
                HuggingFaceContent::File(_) => false,
            });
        if !holds_pack {
            errors.push(anyhow::anyhow!(
                "configuration {:?} binding {:?} requires a model artifact that is a snapshot \
                 holding the pack {:?}",
                configuration.configuration_id,
                binding.binding_id,
                fixed.pack_path
            ));
        }
    }
}

fn validate_execution_shape(
    configuration: &ModelEngineConfiguration,
    errors: &mut Vec<anyhow::Error>,
) {
    let one_target = configuration
        .execution_capabilities
        .as_ref()
        .is_some_and(|capabilities| {
            capabilities
                .supported_parallel_shapes
                .iter()
                .map(|shape| ModelParallelShape::try_from(*shape))
                .eq([Ok(ModelParallelShape::One)])
        });
    if !one_target {
        errors.push(anyhow::anyhow!(
            "configuration {:?} supports only one-target Basalt execution",
            configuration.configuration_id
        ));
    }
}

/// Each declared option is realized once: at most one vision option, which makes image input
/// available, at most one MTP drafting option drafting no more than the engine's window holds, at
/// most one DFlash drafting switch, and at most one KV cache precision option offering precisions
/// Basalt takes.
fn validate_inputs_and_options(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    payload: &BasaltModelConfiguration,
    fixed: &BasaltFixedModelSettings,
    errors: &mut Vec<anyhow::Error>,
) {
    let kv_precisions = super::plan::kv_precisions(fixed);
    let max_drafts = super::plan::max_draft_tokens(fixed);
    let mut option_ids = BTreeSet::new();
    let mut vision_count = 0;
    let mut mtp_count = 0;
    let mut dflash_count = 0;
    let mut kv_cache_precision_count = 0;
    for realization in &payload.option_realizations {
        let option = configuration
            .options
            .iter()
            .find(|option| option.option_id == realization.option_id);
        let model_kind = model
            .options
            .iter()
            .find(|option| option.option_id == realization.option_id)
            .and_then(|option| option.kind.as_ref());
        let valid = option_ids.insert(realization.option_id.as_str())
            && option.is_some_and(
                |option| match (model_kind, realization.realization.as_ref()) {
                    (Some(ModelOptionKind::Vision(_)), Some(Realization::Vision(vision))) => {
                        vision_count += 1;
                        boolean_parameter(option, &vision.enabled_parameter_id)
                    }
                    (
                        Some(ModelOptionKind::SpeculativeDecoding(kind)),
                        Some(Realization::Drafting(_)),
                    ) if !fixed.dense_pack && kind.method() == SpeculativeDecodingMethod::Mtp => {
                        mtp_count += 1;
                        token_count_maximum(option).is_some_and(|maximum| maximum <= max_drafts)
                    }
                    (
                        Some(ModelOptionKind::SpeculativeDecoding(kind)),
                        Some(Realization::Drafting(_)),
                    ) if !fixed.mistral5_pack
                        && kind.method() == SpeculativeDecodingMethod::Dflash =>
                    {
                        dflash_count += 1;
                        boolean_parameter(option, SPECULATIVE_ENABLED_PARAMETER_ID)
                    }
                    (
                        Some(ModelOptionKind::KvCachePrecision(_)),
                        Some(Realization::KvCachePrecision(_)),
                    ) => {
                        kv_cache_precision_count += 1;
                        offered_kv_cache_precisions(configuration, &option.option_id).is_some_and(
                            |precisions| {
                                precisions
                                    .iter()
                                    .all(|precision| kv_precisions.contains(&precision.as_str()))
                            },
                        )
                    }
                    _ => false,
                },
            );
        if !valid {
            if fixed.mistral5_pack {
                errors.push(anyhow::anyhow!(
                    "configuration {:?} has invalid Mistral 5 realization for option {:?}: use dynamic vision, native MTP up to {max_drafts} draft tokens, or KV precision {}",
                    configuration.configuration_id, realization.option_id, kv_precisions.join(", ")
                ));
                continue;
            }
            errors.push(anyhow::anyhow!(
                "configuration {:?} has invalid Basalt realization for option {:?}: vision needs \
                 a boolean switch, MTP drafting up to {max_drafts} speculative \
                 tokens, DFlash drafting a boolean switch, and KV cache precision offers only {}",
                configuration.configuration_id,
                realization.option_id,
                kv_precisions.join(", ")
            ));
        }
    }
    if configuration
        .options
        .iter()
        .any(|option| !option_ids.contains(option.option_id.as_str()))
        || vision_count > 1
        || mtp_count > 1
        || dflash_count > 1
        || kv_cache_precision_count > 1
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires one unambiguous Basalt realization per model option",
            configuration.configuration_id
        ));
    }

    let (image_modality, image_capacity) = configuration
        .input_capabilities
        .as_ref()
        .map(|capabilities| {
            (
                capabilities
                    .supported_modalities
                    .contains(&(ModelInputModality::Image as i32)),
                capabilities.image_input_capacity.is_some(),
            )
        })
        .unwrap_or_default();
    let vision = vision_count == 1;
    if image_modality != vision || image_capacity != vision {
        errors.push(anyhow::anyhow!(
            "configuration {:?} must declare image input with its limits exactly when a Basalt \
             vision option serves it",
            configuration.configuration_id
        ));
    }
}

pub(super) fn configured_fixed_settings(
    configuration: &ModelEngineConfiguration,
) -> Option<&BasaltFixedModelSettings> {
    match configuration
        .engine_configuration
        .as_ref()?
        .configuration
        .as_ref()?
    {
        Configuration::Basalt(payload) => payload.fixed_settings.as_ref(),
        _ => None,
    }
}

fn boolean_parameter(option: &ModelConfigurationOption, parameter_id: &str) -> bool {
    option
        .parameters
        .iter()
        .find(|parameter| parameter.parameter_id == parameter_id)
        .is_some_and(|parameter| {
            matches!(
                parameter.parameter_type,
                Some(ModelOptionParameterType::Boolean(_))
            )
        })
}

/// The declared maximum of an option's speculative-token count, when it declares one.
fn token_count_maximum(option: &ModelConfigurationOption) -> Option<u64> {
    option
        .parameters
        .iter()
        .find(|parameter| parameter.parameter_id == SPECULATIVE_TOKEN_COUNT_PARAMETER_ID)
        .and_then(|parameter| match parameter.parameter_type.as_ref() {
            Some(ModelOptionParameterType::UnsignedInteger(range)) => Some(range.maximum),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use dotcore_catalog::{CatalogModelId, test_support::vendor_hardware_class};
    use dotcore_domain::{ExecutionPlatform, MemoryArchitecture};
    use dotcore_proto::dotcore::{
        catalog::v1::{
            HuggingFaceFileArtifact, ParameterDefinition, UnsignedIntegerParameterSchema,
            model_option_parameter_definition::ParameterType as OptionParameterType,
        },
        model::v1::{
            LocalModelDeploymentConfiguration, ResolvedLocalModelDeploymentSnapshot,
            portable_model_launch_argument_token::Value as ArgumentValue,
        },
    };

    use super::*;
    use crate::{
        inference::memory_mode::MemoryMode,
        model::engine::test_support::{
            basalt::{
                CATALOG_ENGINE, CATALOG_MODEL, EXPERT_HOST_MEMORY_MIB_PARAMETER_ID,
                EXPERT_VRAM_MIB_PARAMETER_ID, configuration, load_catalog, mistral5_catalog, model,
                release,
            },
            unsigned_parameter_values,
        },
        model::resolution::{
            ModelLaunchResolutionError, apply_profile_defaults, resolve_local_launch,
        },
    };

    #[test]
    fn accepts_the_synthetic_release_and_configuration() {
        assert_eq!(
            messages(validate_engine_release(&release())),
            Vec::<String>::new()
        );
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration(),
                &release()
            )),
            Vec::<String>::new()
        );
    }

    #[test]
    fn rejects_a_release_of_another_kind_without_linux_artifacts_or_data_folder() {
        let mut release = release();
        release.engine_kind = EngineKind::Strata as i32;
        release
            .parameter_schema
            .as_mut()
            .expect("schema")
            .parameters[0]
            .parameter_type = Some(ParameterType::UnsignedInteger(
            UnsignedIntegerParameterSchema::default(),
        ));
        release.artifacts[0].selectors[0]
            .platform
            .as_mut()
            .expect("platform")
            .operating_system = "darwin".to_owned();
        release.storage_bindings.clear();

        assert_eq!(
            messages(validate_engine_release(&release)),
            [
                "Basalt engine release has a mismatched engine kind",
                "Basalt engine release requires non-empty unsigned-integer parameter definitions",
                "Basalt engine release supports only Linux artifacts",
                "Basalt engine release must declare deployment-placed storage at /data",
            ]
        );
    }

    #[test]
    fn hardware_classes_must_select_only_nvidia() {
        let nvidia = vendor_hardware_class("nvidia");
        let apple = vendor_hardware_class("apple");

        assert_eq!(
            messages(validate_hardware_support(
                &configuration(),
                &[&nvidia, &apple],
                &release()
            )),
            [
                "configuration \"basalt-nvidia\" hardware class \"apple\" must select only NVIDIA accelerators for Basalt"
            ]
        );
    }

    #[test]
    fn a_binding_holds_the_pack_and_selects_no_auxiliary_artifact() {
        let mut configuration = configuration();
        configuration.artifact_bindings[0]
            .auxiliary_artifact_ids
            .push("drafter".to_owned());
        let mut file = model();
        file.artifacts[0].source.as_mut().expect("source").content =
            Some(HuggingFaceContent::File(HuggingFaceFileArtifact {
                path: "Fixture-NVFP4.basalt".to_owned(),
                provenance_digest: String::new(),
            }));

        assert_eq!(
            messages(validate_model_configuration(
                &file,
                &configuration,
                &release()
            )),
            [
                "configuration \"basalt-nvidia\" binding \"fixture-basalt-pack\" must select no auxiliary artifact, since Basalt reads every option from the pack",
                "configuration \"basalt-nvidia\" binding \"fixture-basalt-pack\" requires a model artifact that is a snapshot holding the pack \"Fixture-NVFP4.basalt\"",
            ]
        );

        let mut elsewhere = super::super::realization::basalt_payload(&self::configuration())
            .expect("payload")
            .clone();
        elsewhere
            .fixed_settings
            .as_mut()
            .expect("fixed settings")
            .pack_path = "Other.basalt".to_owned();
        let mut configuration = self::configuration();
        configuration
            .engine_configuration
            .as_mut()
            .expect("wrapper")
            .configuration = Some(Configuration::Basalt(elsewhere));
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration,
                &release()
            )),
            [
                "configuration \"basalt-nvidia\" binding \"fixture-basalt-pack\" requires a model artifact that is a snapshot holding the pack \"Other.basalt\""
            ]
        );
    }

    #[test]
    fn keeps_exactly_the_context_and_parallel_request_parameters() {
        let mut release = release();
        release
            .parameter_schema
            .as_mut()
            .expect("schema")
            .parameters
            .push(ParameterDefinition {
                parameter_id: "expert-cache-slots".to_owned(),
                parameter_type: Some(ParameterType::UnsignedInteger(
                    UnsignedIntegerParameterSchema {
                        minimum: 1,
                        unit: "slots".to_owned(),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            });

        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration(),
                &release
            )),
            [
                "configuration \"basalt-nvidia\" must keep exactly the context and parallel request Basalt parameters, the conversation-cache-mib host cache when its context behavior names it, the expert memory parameters its fixed settings name, and kv-resident-tokens when its release declares it"
            ]
        );
    }

    #[test]
    fn rejects_expert_memory_references_that_are_missing_shared_or_the_same() {
        let reference_problem = "configuration \"basalt-nvidia\" has an invalid Basalt expert memory parameter reference";
        let keeps_problem = "configuration \"basalt-nvidia\" must keep exactly the context and parallel request Basalt parameters, the conversation-cache-mib host cache when its context behavior names it, the expert memory parameters its fixed settings name, and kv-resident-tokens when its release declares it";
        let slot_count_problem = "configuration \"basalt-nvidia\" must name an accelerator expert memory parameter, or instead the pack's expert slot count and no host expert memory parameter";
        for (vram, host, expected) in [
            (
                "missing",
                EXPERT_HOST_MEMORY_MIB_PARAMETER_ID,
                &[reference_problem, keeps_problem][..],
            ),
            (
                "",
                EXPERT_HOST_MEMORY_MIB_PARAMETER_ID,
                &[slot_count_problem, keeps_problem][..],
            ),
            (
                TOTAL_CONTEXT_PARAMETER_ID,
                EXPERT_HOST_MEMORY_MIB_PARAMETER_ID,
                &[reference_problem, keeps_problem][..],
            ),
            (
                EXPERT_VRAM_MIB_PARAMETER_ID,
                EXPERT_VRAM_MIB_PARAMETER_ID,
                &[reference_problem, keeps_problem][..],
            ),
            (
                EXPERT_VRAM_MIB_PARAMETER_ID,
                CONVERSATION_CACHE_PARAMETER_ID,
                &[reference_problem, keeps_problem][..],
            ),
            // The release still declares the host memory the configuration doesn't name.
            (EXPERT_VRAM_MIB_PARAMETER_ID, "", &[keeps_problem][..]),
        ] {
            let mut configuration = configuration();
            let fixed = fixed_settings(&mut configuration);
            fixed.expert_vram_mib_parameter_id = vram.to_owned();
            fixed.expert_host_memory_mib_parameter_id = host.to_owned();

            assert_eq!(
                messages(validate_model_configuration(
                    &model(),
                    &configuration,
                    &release()
                )),
                expected,
                "{vram:?}, {host:?}"
            );
        }

        // Excluded, the host memory leaves the release the configuration is validated against.
        let mut configuration = configuration();
        fixed_settings(&mut configuration)
            .expert_host_memory_mib_parameter_id
            .clear();
        let mut release = release();
        release
            .parameter_schema
            .as_mut()
            .expect("schema")
            .parameters
            .retain(|definition| definition.parameter_id != EXPERT_HOST_MEMORY_MIB_PARAMETER_ID);
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration,
                &release
            )),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_configuration_caching_every_expert_names_the_slot_count_instead_of_a_budget() {
        let slot_count_problem = "configuration \"basalt-nvidia\" must name an accelerator expert memory parameter, or instead the pack's expert slot count and no host expert memory parameter";
        for (vram, slot_count, expected) in [
            ("", 10_240, &[][..]),
            ("", 0, &[slot_count_problem][..]),
            (
                EXPERT_VRAM_MIB_PARAMETER_ID,
                10_240,
                &[slot_count_problem][..],
            ),
        ] {
            let mut configuration = configuration();
            let fixed = fixed_settings(&mut configuration);
            fixed.expert_vram_mib_parameter_id = vram.to_owned();
            fixed.expert_host_memory_mib_parameter_id.clear();
            fixed.expert_slot_count = slot_count;
            // The release keeps only the expert parameters the configuration names.
            let mut release = release();
            release
                .parameter_schema
                .as_mut()
                .expect("schema")
                .parameters
                .retain(|definition| {
                    definition.parameter_id != EXPERT_HOST_MEMORY_MIB_PARAMETER_ID
                        && (definition.parameter_id != EXPERT_VRAM_MIB_PARAMETER_ID
                            || !vram.is_empty())
                });

            assert_eq!(
                messages(validate_model_configuration(
                    &model(),
                    &configuration,
                    &release
                )),
                expected,
                "{vram:?}, {slot_count}"
            );
        }
    }

    #[test]
    fn fixed_settings_need_an_expert_slot_size() {
        let mut configuration = configuration();
        fixed_settings(&mut configuration).expert_slot_bytes = 0;

        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration,
                &release()
            )),
            [
                "configuration \"basalt-nvidia\" has invalid fixed Basalt settings: name a .basalt pack at a plain relative path, with no expert settings for a dense pack or a positive expert slot size for a pack with routed experts"
            ]
        );
    }

    #[test]
    fn only_dedicated_memory_takes_an_expert_budget() {
        let nvidia = vendor_hardware_class("nvidia");
        let mut unified = vendor_hardware_class("nvidia");
        unified.hardware_class_id = "nvidia-unified".to_owned();
        unified
            .selector
            .as_mut()
            .expect("selector")
            .memory_architecture = AcceleratorMemoryArchitecture::Unified as i32;

        assert_eq!(
            messages(validate_hardware_support(
                &configuration(),
                &[&nvidia, &unified],
                &release()
            )),
            [
                "configuration \"basalt-nvidia\" hardware class \"nvidia-unified\" shares host memory with the accelerator, which takes no expert accelerator memory budget; exclude that parameter",
                "configuration \"basalt-nvidia\" hardware class \"nvidia-unified\" shares host memory with the accelerator, which takes no expert host memory budget; exclude that parameter",
            ]
        );

        let mut without = configuration();
        let fixed = fixed_settings(&mut without);
        fixed.expert_vram_mib_parameter_id.clear();
        fixed.expert_host_memory_mib_parameter_id.clear();
        fixed.expert_slot_count = 10_240;
        assert!(validate_hardware_support(&without, &[&nvidia, &unified], &release()).is_empty());
    }

    #[test]
    fn only_dedicated_memory_keeps_context_in_host_memory() {
        let nvidia = vendor_hardware_class("nvidia");
        let mut unified = vendor_hardware_class("nvidia");
        unified.hardware_class_id = "nvidia-unified".to_owned();
        unified
            .selector
            .as_mut()
            .expect("selector")
            .memory_architecture = AcceleratorMemoryArchitecture::Unified as i32;
        let mut every_expert = configuration();
        let fixed = fixed_settings(&mut every_expert);
        fixed.expert_vram_mib_parameter_id.clear();
        fixed.expert_host_memory_mib_parameter_id.clear();
        fixed.expert_slot_count = 10_240;

        assert!(
            validate_hardware_support(&every_expert, &[&nvidia], &kv_resident_release()).is_empty()
        );
        assert_eq!(
            messages(validate_hardware_support(
                &every_expert,
                &[&nvidia, &unified],
                &kv_resident_release()
            )),
            [
                "configuration \"basalt-nvidia\" hardware class \"nvidia-unified\" shares host memory with the accelerator, so keeping context in host memory frees nothing; exclude \"kv-resident-tokens\""
            ]
        );
    }

    #[test]
    fn a_release_declaring_kv_resident_launches_it() {
        assert!(
            validate_model_configuration(&model(), &configuration(), &kv_resident_release())
                .is_empty()
        );
    }

    #[test]
    fn the_host_cache_is_the_conversation_cache_or_absent() {
        let validate = |release: &EngineRelease| {
            messages(validate_model_configuration(
                &model(),
                &configuration(),
                release,
            ))
        };
        let strip = |release: &mut EngineRelease, parameter_id: &str| {
            release
                .parameter_schema
                .as_mut()
                .expect("schema")
                .parameters
                .retain(|definition| definition.parameter_id != parameter_id);
        };

        // The fixture release declares the cache and names it.
        assert_eq!(validate(&release()), Vec::<String>::new());

        // A release with neither the parameter nor the host cache stays valid.
        let mut without = release();
        strip(&mut without, "conversation-cache-mib");
        without
            .parameter_schema
            .as_mut()
            .expect("schema")
            .context_behavior =
            Some(dotcore_domain::test_support::model::shared_context_behavior());
        assert_eq!(validate(&without), Vec::<String>::new());

        // The parameter declared without the context behavior naming it is never launched.
        let mut unnamed = release();
        unnamed
            .parameter_schema
            .as_mut()
            .expect("schema")
            .context_behavior =
            Some(dotcore_domain::test_support::model::shared_context_behavior());
        assert_eq!(validate(&unnamed).len(), 1);

        // A host cache under another name is not the conversation cache.
        let mut renamed = release();
        renamed
            .parameter_schema
            .as_mut()
            .expect("schema")
            .context_behavior = Some(
            dotcore_domain::test_support::model::host_cache_context_behavior("host-cache-mib"),
        );
        assert_eq!(validate(&renamed).len(), 1);
    }

    #[test]
    fn options_realize_what_basalt_takes() {
        let realization_problem = |option_id: &str| {
            format!(
                "configuration \"basalt-nvidia\" has invalid Basalt realization for option \
                 {option_id:?}: vision needs a boolean switch, MTP drafting up to 7 speculative \
                 tokens, DFlash drafting a boolean switch, and KV cache precision offers only \
                 int8, fp16"
            )
        };
        let set_parameter = |option_id: &str, parameter_type: OptionParameterType| {
            let mut configuration = configuration();
            configuration
                .options
                .iter_mut()
                .find(|option| option.option_id == option_id)
                .expect("option")
                .parameters[0]
                .parameter_type = Some(parameter_type);
            configuration
        };

        let fp8 = set_parameter(
            "kv-cache",
            OptionParameterType::StringEnum(
                dotcore_proto::dotcore::catalog::v1::StringEnumModelOptionParameterSchema {
                    values: vec!["int8".to_owned(), "fp8".to_owned()],
                },
            ),
        );
        let long_mtp = set_parameter(
            "mtp",
            OptionParameterType::UnsignedInteger(
                dotcore_proto::dotcore::catalog::v1::UnsignedIntegerModelOptionParameterSchema {
                    minimum: 0,
                    maximum: 8,
                    unit: "tokens".to_owned(),
                },
            ),
        );
        for (configuration, option_id) in [(fp8, "kv-cache"), (long_mtp, "mtp")] {
            assert_eq!(
                messages(validate_model_configuration(
                    &model(),
                    &configuration,
                    &release()
                )),
                [realization_problem(option_id)]
            );
        }

        let mut unrealized = configuration();
        let Some(Configuration::Basalt(payload)) = unrealized
            .engine_configuration
            .as_mut()
            .and_then(|wrapper| wrapper.configuration.as_mut())
        else {
            panic!("Basalt payload");
        };
        payload
            .option_realizations
            .retain(|realization| realization.option_id != "vision");
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &unrealized,
                &release()
            )),
            [
                "configuration \"basalt-nvidia\" requires one unambiguous Basalt realization per model option",
                "configuration \"basalt-nvidia\" must declare image input with its limits exactly when a Basalt vision option serves it",
            ]
        );
    }

    #[test]
    fn mistral5_sizes_the_request_cap_without_reserving_a_total() {
        let sizing = r#"        evidence: { level: FITTED, engineReleaseId: "basalt-0-12-0", date: "2026-12-30" }
        bindingSizing:
          - bindingId: "fixture-basalt-pack"
    sizing:
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "1000000000 + 6544 * ${context-per-request}"
        hostMemory:
          unit: bytes
          equation: "100000000 + 4096 * ${parallel-requests} + 1048576 * ${conversation-cache-mib}"
"#;
        let load = |mark: &str| {
            crate::model::engine::test_support::basalt::mistral5_catalog_with_sizing(
                "basalt-0-12-0",
                mark,
            )
            .unwrap()
        };
        let previous = load(&sizing.replace("basalt-0-12-0", "basalt-previous"));
        assert!(!previous.shares_sizing(
            "fixture-basalt-model",
            "basalt-nvidia",
            "basalt-previous",
            "basalt-0-12-0"
        ));
        assert!(matches!(
            launch(
                &previous,
                Some(MemoryMode::ByContext),
                &[],
                MemoryArchitecture::Unified
            ),
            Err(ModelLaunchResolutionError::ByContextUnsupported)
        ));
        let implicit = launch(&previous, None, &[], MemoryArchitecture::Unified).unwrap();
        assert_eq!(implicit.memory_mode, Some(MemoryMode::FullGpu.to_proto()));

        let catalog = load(sizing);
        let run = |mode, values: &[(&str, u64)]| {
            launch(&catalog, mode, values, MemoryArchitecture::Unified)
        };
        let default = run(None, &[]).unwrap();
        assert_eq!(default.memory_mode, Some(MemoryMode::FullGpu.to_proto()));
        assert_eq!(launch_argv(&default)[10], "262144");
        let by_context = run(Some(MemoryMode::ByContext), &[]).unwrap();
        assert_eq!(launch_argv(&by_context)[10], "32768");
        let solo = run(Some(MemoryMode::ByContext), &[("parallel-requests", 1)]).unwrap();
        assert!(!crate::model::engine::started_context::shared_context_contention(&solo));
        let sized = run(
            Some(MemoryMode::ByContext),
            &[(CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536)],
        )
        .unwrap();
        let sizing = sized.sizing.as_ref().unwrap();
        assert_eq!(
            sizing.accelerator_memory_bytes,
            Some(1_000_000_000 + 6544 * 65_536)
        );
        assert!(sizing.claim_while_running && !sizing.whole_pool_claim);
        assert_eq!(
            launch_argv(&sized)[9..13],
            ["--max-context", "65536", "--max-running", "4"]
        );
        assert!(crate::model::engine::started_context::shared_context_contention(&sized));
        assert!(run(None, &[(TOTAL_CONTEXT_PARAMETER_ID, 131_072)]).is_err());
    }

    #[test]
    fn mistral5_only_launches_with_a_whole_pool_claim_on_the_general_release() {
        for id in ["basalt-0-7-3", "basalt-0-11-0", "basalt-0-12-0"] {
            let loaded = mistral5_catalog(id);
            if id != "basalt-0-12-0" {
                let error = loaded.expect_err("unsupported release");
                assert!(format!("{error:#}").contains("Mistral 5"), "{error:#}");
                continue;
            }
            let catalog = loaded.expect("Mistral 5 catalog");
            let run = |mode: Option<MemoryMode>, values: &[(&str, u64)]| {
                launch(&catalog, mode, values, MemoryArchitecture::Unified)
            };

            let snapshot = run(None, &[]).expect("implicit full GPU");
            assert_eq!(snapshot.memory_mode, Some(MemoryMode::FullGpu.to_proto()));
            let sizing = snapshot.sizing.as_ref().unwrap();
            assert!(sizing.whole_pool_claim && sizing.claim_while_running);
            assert_eq!(
                launch_argv(&snapshot)[9..13],
                ["--max-context", "262144", "--max-running", "4"]
            );
            let explicit = run(
                Some(MemoryMode::FullGpu),
                &[(CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536)],
            )
            .expect("operator-selected limit");
            assert_eq!(
                launch_argv(&explicit)[9..13],
                ["--max-context", "65536", "--max-running", "4"]
            );
            assert!(matches!(
                run(Some(MemoryMode::ByContext), &[]),
                Err(ModelLaunchResolutionError::ByContextUnsupported)
            ));
            assert!(matches!(
                run(None, &[(TOTAL_CONTEXT_PARAMETER_ID, 131_072)]),
                Err(ModelLaunchResolutionError::ByContextUnsupported)
            ));
        }
    }

    #[test]
    fn by_context_without_sizing_is_refused_unless_the_expert_budgets_are_set() {
        let catalog = load_catalog(CATALOG_ENGINE, CATALOG_MODEL).expect("Basalt catalog");

        assert!(matches!(
            launch(
                &catalog,
                MemoryMode::ByContext,
                &[(EXPERT_VRAM_MIB_PARAMETER_ID, 17_283)],
                MemoryArchitecture::Dedicated
            ),
            Err(ModelLaunchResolutionError::ByContextNeedsSizing)
        ));

        let launched = launch(
            &catalog,
            MemoryMode::ByContext,
            &[
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 32_768),
                (EXPERT_VRAM_MIB_PARAMETER_ID, 17_283),
                (EXPERT_HOST_MEMORY_MIB_PARAMETER_ID, 8_192),
            ],
            MemoryArchitecture::Dedicated,
        )
        .expect("by-context launch with both expert budgets");
        let argv = launch_argv(&launched);
        assert_eq!(
            argv[argv.len() - 11..],
            [
                "--max-context",
                "32768",
                "--max-running",
                "4",
                "--vision",
                "off",
                "--expert-cache",
                "10240",
                "--vram-elastic",
                "--resident-budget-gib",
                "8"
            ]
        );
        assert_eq!(
            launched
                .engine_parameter_values
                .iter()
                .flat_map(|values| &values.values)
                .find(|value| value.parameter_id == TOTAL_CONTEXT_PARAMETER_ID)
                .and_then(|value| value.value.clone()),
            Some(
                dotcore_proto::dotcore::catalog::v1::parameter_value::Value::UnsignedInteger(
                    131_072
                )
            )
        );
    }

    #[test]
    fn full_gpu_without_a_context_per_request_starts_at_the_release_default() {
        let catalog = load_catalog(CATALOG_ENGINE, CATALOG_MODEL).expect("Basalt catalog");

        let launched = launch(
            &catalog,
            MemoryMode::FullGpu,
            &[],
            MemoryArchitecture::Dedicated,
        )
        .expect("full GPU launch");
        let argv = launch_argv(&launched);
        assert_eq!(
            argv[argv.len() - 6..],
            [
                "--max-context",
                "32768",
                "--max-running",
                "4",
                "--vision",
                "off"
            ]
        );
        assert_eq!(
            launched
                .sizing
                .as_ref()
                .map(|sizing| sizing.derived_engine_parameter_ids.as_slice()),
            Some([CONTEXT_PER_REQUEST_PARAMETER_ID.to_owned()].as_slice())
        );
    }

    #[test]
    fn full_gpu_launches_with_no_total_context_and_on_unified_memory_leaves_the_claim_margin() {
        let catalog = load_catalog(CATALOG_ENGINE, CATALOG_MODEL).expect("Basalt catalog");
        let values = [(CONTEXT_PER_REQUEST_PARAMETER_ID, 131_072)];

        let dedicated = launch(
            &catalog,
            MemoryMode::FullGpu,
            &values,
            MemoryArchitecture::Dedicated,
        )
        .expect("dedicated full GPU launch");
        let argv = launch_argv(&dedicated);
        assert_eq!(
            argv[argv.len() - 6..],
            [
                "--max-context",
                "131072",
                "--max-running",
                "4",
                "--vision",
                "off"
            ]
        );
        assert!(
            dedicated
                .engine_parameter_values
                .iter()
                .flat_map(|values| &values.values)
                .all(|value| value.parameter_id != TOTAL_CONTEXT_PARAMETER_ID)
        );

        let unified = launch(
            &catalog,
            MemoryMode::FullGpu,
            &values,
            MemoryArchitecture::Unified,
        )
        .expect("unified full GPU launch");
        let margin = unified
            .sizing
            .as_ref()
            .and_then(|sizing| sizing.engine_margin_bytes)
            .expect("the whole-pool claim's engine margin");
        let argv = launch_argv(&unified);
        assert_eq!(
            argv[argv.len() - 2..],
            [
                "--vram-reserve-mib".to_owned(),
                margin.div_ceil(1024 * 1024).to_string()
            ]
        );
    }

    /// Resolves the fixture profile in `mode` on an NVIDIA target of `architecture` with the
    /// supplied engine parameter values after the profile and engine defaults fill the rest, as the
    /// controller does.
    fn launch(
        catalog: &dotcore_catalog::Catalog,
        mode: impl Into<Option<MemoryMode>>,
        values: &[(&str, u64)],
        architecture: MemoryArchitecture,
    ) -> Result<ResolvedLocalModelDeploymentSnapshot, ModelLaunchResolutionError> {
        let model_id = CatalogModelId("fixture-basalt-model".to_owned());
        let configuration = apply_profile_defaults(
            catalog,
            &model_id,
            "basalt",
            &LocalModelDeploymentConfiguration {
                memory_mode: mode.into().map(MemoryMode::to_proto),
                engine_parameter_values: Some(unsigned_parameter_values(values.iter().copied())),
                ..Default::default()
            },
        )?;
        let (target, inventory) =
            crate::model::engine::test_support::execution_target_capabilities_with_memory(
                ExecutionPlatform::linux_amd64(),
                architecture,
            );

        resolve_local_launch(
            catalog,
            &model_id,
            "basalt",
            &configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.into_snapshot())
    }

    /// Literal arguments of the launch plan, without the model binding.
    fn launch_argv(launch: &ResolvedLocalModelDeploymentSnapshot) -> Vec<String> {
        launch
            .desired_launch_plan
            .as_ref()
            .expect("launch plan")
            .arguments
            .iter()
            .filter_map(|argument| match argument.value.as_ref() {
                Some(ArgumentValue::Literal(value)) => Some(value.clone()),
                _ => None,
            })
            .collect()
    }

    fn fixed_settings(
        configuration: &mut ModelEngineConfiguration,
    ) -> &mut BasaltFixedModelSettings {
        match configuration
            .engine_configuration
            .as_mut()
            .and_then(|wrapper| wrapper.configuration.as_mut())
        {
            Some(Configuration::Basalt(payload)) => {
                payload.fixed_settings.as_mut().expect("fixed settings")
            }
            _ => panic!("Basalt payload"),
        }
    }

    /// The synthetic release with the KV resident setting declared.
    fn kv_resident_release() -> EngineRelease {
        let mut release = release();
        let schema = release.parameter_schema.as_mut().expect("schema");
        let mut kv_resident = schema.parameters[0].clone();
        kv_resident.parameter_id = KV_RESIDENT_PARAMETER_ID.to_owned();
        kv_resident.parameter_type = Some(ParameterType::UnsignedInteger(
            UnsignedIntegerParameterSchema {
                unit: "tokens".to_owned(),
                ..Default::default()
            },
        ));
        schema.parameters.push(kv_resident);
        release
    }

    fn messages(errors: Vec<anyhow::Error>) -> Vec<String> {
        errors.into_iter().map(|error| error.to_string()).collect()
    }
}
