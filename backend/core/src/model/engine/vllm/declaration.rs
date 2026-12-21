//! vLLM-specific validation of catalog engine releases and model engine configurations.
//!
//! Each check returns the declarations that fail, covering the release engine kind and its parameter
//! schema, and for configurations the wrapper and release kinds, the fixed settings, the engine parameter
//! references, the snapshot artifact bindings, the one-target execution shape, and one unambiguous
//! realization per model option, including where an MTP head comes from, that a DSpark drafter
//! drafts a fixed token count, and that a KV cache precision option offers only precisions vLLM
//! takes and owns the KV-cache element type. The shared context
//! parameters need no reference: the plan reads them directly, and the catalog checks their shape.

use std::collections::BTreeSet;

use dotcore_catalog::{
    options::SPECULATIVE_ENABLED_PARAMETER_ID, shared_parameters::is_shared_parameter,
};
use dotcore_domain::Accelerator;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineRelease, HardwareClass, Model, ModelConfigurationOption, ModelEngineConfiguration,
        ModelInputModality, ModelParallelShape, SpeculativeDecodingMethod,
        hugging_face_artifact_source::Content as HuggingFaceContent,
        model_option::Kind as ModelOptionKind,
        model_option_parameter_definition::ParameterType as ModelOptionParameterType,
        parameter_definition::ParameterType,
    },
    engine::{
        v1::{EngineKind, engine_model_configuration::Configuration},
        vllm::v1::{
            VllmKvCacheDataType, VllmKvOffloadingBackend, VllmModelConfiguration,
            VllmReadinessMode, vllm_option_realization::Realization,
        },
    },
};

use crate::model::engine::{
    declaration::{classes_outside_vendors, offered_kv_cache_precisions},
    release_host_cache_parameter_id,
    speculative_draft::{self, SpeculativeDraft},
};

use super::plan::KV_CACHE_PRECISIONS;

/// Accepts a release of non-empty unsigned-integer or boolean parameters. The catalog checks the
/// shared parameters' fixed shape, and each release declares vLLM's own bounds.
pub(crate) fn validate_engine_release(engine: &EngineRelease) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    if engine.engine_kind() != EngineKind::Vllm {
        errors.push(anyhow::anyhow!(
            "vLLM engine release has a mismatched engine kind"
        ));
    }
    let valid = engine.parameter_schema.as_ref().is_some_and(|schema| {
        !schema.parameters.is_empty()
            && schema.parameters.iter().all(|definition| {
                !definition.parameter_id.is_empty()
                    && match definition.parameter_type.as_ref() {
                        Some(ParameterType::UnsignedInteger(range)) => !range.unit.is_empty(),
                        Some(ParameterType::Boolean(_)) => true,
                        Some(
                            ParameterType::StringEnum(_)
                            | ParameterType::Text(_)
                            | ParameterType::Secret(_),
                        )
                        | None => false,
                    }
            })
    });
    if !valid {
        errors.push(anyhow::anyhow!(
            "vLLM engine release requires non-empty supported parameter definitions"
        ));
    }
    errors
}

/// Accepts supported hardware classes that select only NVIDIA accelerators. Selectors match
/// single-device targets only, so vLLM runs on exactly one NVIDIA accelerator.
pub(crate) fn validate_hardware_support(
    configuration: &ModelEngineConfiguration,
    hardware_classes: &[&HardwareClass],
) -> Vec<anyhow::Error> {
    classes_outside_vendors(hardware_classes, &[Accelerator::Nvidia])
        .into_iter()
        .map(|hardware_class_id| {
            anyhow::anyhow!(
                "configuration {:?} hardware class {hardware_class_id:?} must select only NVIDIA accelerators for vLLM",
                configuration.configuration_id
            )
        })
        .collect()
}

pub(crate) fn validate_model_configuration(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    engine: &EngineRelease,
) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    if engine.engine_kind() != EngineKind::Vllm
        || configuration
            .engine_configuration
            .as_ref()
            .is_none_or(|wrapper| wrapper.engine_kind() != EngineKind::Vllm)
    {
        errors.push(anyhow::anyhow!(
            "vLLM configuration has a mismatched engine wrapper or release kind"
        ));
    }
    let Some(payload) = configuration.engine_configuration.as_ref() else {
        return errors;
    };
    let Some(Configuration::Vllm(payload)) = payload.configuration.as_ref() else {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has a payload that does not match vLLM",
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
    payload: &VllmModelConfiguration,
    errors: &mut Vec<anyhow::Error>,
) {
    let Some(fixed) = payload.fixed_settings.as_ref() else {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires fixed vLLM settings",
            configuration.configuration_id
        ));
        return;
    };

    if fixed.container_port == 0
        || fixed.container_port > u16::MAX as u32
        || !matches!(
            VllmKvOffloadingBackend::try_from(fixed.kv_offloading_backend),
            Ok(VllmKvOffloadingBackend::Native)
        )
        || !matches!(
            fixed
                .readiness_policy
                .as_ref()
                .and_then(|policy| VllmReadinessMode::try_from(policy.mode).ok()),
            Some(VllmReadinessMode::Models | VllmReadinessMode::ReadyAndModels)
        )
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has invalid fixed vLLM settings",
            configuration.configuration_id
        ));
    }

    // A KV cache precision option owns the KV-cache element type; without one it stays FP8.
    let option_sets_kv_type = payload.option_realizations.iter().any(|realization| {
        matches!(
            realization.realization,
            Some(Realization::KvCachePrecision(_))
        )
    });
    let fixed_kv_type = VllmKvCacheDataType::try_from(fixed.kv_cache_data_type);
    let valid_kv_type = if option_sets_kv_type {
        matches!(fixed_kv_type, Ok(VllmKvCacheDataType::Unspecified))
    } else {
        matches!(fixed_kv_type, Ok(VllmKvCacheDataType::Fp8))
    };
    if !valid_kv_type {
        errors.push(anyhow::anyhow!(
            "configuration {:?} must leave the fixed vLLM KV-cache data type unset when a KV cache \
             precision option sets it, and set it to FP8 otherwise",
            configuration.configuration_id
        ));
    }

    validate_parameters(configuration, engine, fixed, errors);
    validate_artifacts(model, configuration, fixed, errors);
    validate_execution_shape(configuration, errors);
    validate_realizations(model, configuration, payload, errors);
}

fn validate_parameters(
    configuration: &ModelEngineConfiguration,
    engine: &EngineRelease,
    fixed: &dotcore_proto::dotcore::engine::vllm::v1::VllmFixedModelSettings,
    errors: &mut Vec<anyhow::Error>,
) {
    // The KV offloading size, when the release offers it, is the host cache its context behavior
    // names.
    let host_cache = release_host_cache_parameter_id(engine);
    let referenced = [
        fixed.kv_cache_memory_bytes_parameter_id.as_str(),
        fixed.maximum_batched_tokens_parameter_id.as_str(),
        fixed.maximum_cuda_graph_capture_size_parameter_id.as_str(),
    ]
    .into_iter()
    .chain(host_cache.as_deref())
    .collect::<Vec<_>>();
    let schema = engine.parameter_schema.as_ref();
    let valid = referenced.iter().all(|id| {
        !id.is_empty()
            && !is_shared_parameter(id)
            && schema.is_some_and(|schema| {
                schema.parameters.iter().any(|definition| {
                    definition.parameter_id == *id
                        && matches!(
                            definition.parameter_type.as_ref(),
                            Some(ParameterType::UnsignedInteger(_))
                        )
                })
            })
    });
    if !valid {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has invalid vLLM engine parameter references",
            configuration.configuration_id
        ));
    }
}

fn validate_artifacts(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    fixed: &dotcore_proto::dotcore::engine::vllm::v1::VllmFixedModelSettings,
    errors: &mut Vec<anyhow::Error>,
) {
    // An empty template id leaves vLLM on the model's own chat handling.
    let template_id = fixed.chat_template_auxiliary_artifact_id.as_str();
    let template_valid = template_id.is_empty()
        || model
            .auxiliary_artifacts
            .iter()
            .any(|artifact| artifact.auxiliary_artifact_id == template_id);
    let bindings_valid = !configuration.artifact_bindings.is_empty()
        && configuration.artifact_bindings.iter().all(|binding| {
            let snapshot = model
                .artifacts
                .iter()
                .find(|artifact| artifact.artifact_id == binding.model_artifact_id)
                .and_then(|artifact| artifact.source.as_ref())
                .and_then(|source| source.content.as_ref())
                .is_some_and(|content| matches!(content, HuggingFaceContent::Snapshot(_)));
            snapshot
                && (template_id.is_empty()
                    || binding
                        .auxiliary_artifact_ids
                        .iter()
                        .any(|id| id == template_id))
        });
    if !template_valid || !bindings_valid {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires snapshot bindings that list its vLLM chat template, when it has one",
            configuration.configuration_id
        ));
    }
}

fn validate_execution_shape(
    configuration: &ModelEngineConfiguration,
    errors: &mut Vec<anyhow::Error>,
) {
    let valid = configuration
        .execution_capabilities
        .as_ref()
        .is_some_and(|capabilities| {
            capabilities
                .supported_parallel_shapes
                .iter()
                .map(|shape| ModelParallelShape::try_from(*shape))
                .eq([Ok(ModelParallelShape::One)])
        });
    if !valid {
        errors.push(anyhow::anyhow!(
            "configuration {:?} supports only one-target vLLM execution",
            configuration.configuration_id
        ));
    }
}

fn validate_realizations(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    payload: &VllmModelConfiguration,
    errors: &mut Vec<anyhow::Error>,
) {
    let mut option_ids = BTreeSet::new();
    let mut counts = RealizationCounts::default();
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
        let valid = option_ids.insert(realization.option_id.clone())
            && option.is_some_and(|option| {
                valid_realization(
                    model,
                    configuration,
                    realization.realization.as_ref(),
                    option,
                    model_kind,
                    &mut counts,
                )
            });
        if !valid {
            errors.push(anyhow::anyhow!(
                "configuration {:?} has invalid vLLM realization for option {:?}",
                configuration.configuration_id,
                realization.option_id
            ));
        }
    }
    if option_ids.len() != configuration.options.len()
        || configuration
            .options
            .iter()
            .any(|option| !option_ids.contains(&option.option_id))
        || counts.vision > 1
        || counts.speculative > 1
        || counts.kv_cache_precision > 1
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires one unambiguous vLLM realization per model option",
            configuration.configuration_id
        ));
    }

    let image_capable = configuration
        .input_capabilities
        .as_ref()
        .is_some_and(|capabilities| {
            capabilities
                .supported_modalities
                .contains(&(ModelInputModality::Image as i32))
                && capabilities.image_input_capacity.is_some()
        });
    if (counts.vision == 1) != image_capable {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has a vLLM vision capability mismatch",
            configuration.configuration_id
        ));
    }
}

/// Realizations of each kind seen in one configuration; each kind allows at most one.
#[derive(Default)]
struct RealizationCounts {
    vision: usize,
    speculative: usize,
    kv_cache_precision: usize,
}

fn valid_realization(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    realization: Option<&Realization>,
    option: &ModelConfigurationOption,
    model_kind: Option<&ModelOptionKind>,
    counts: &mut RealizationCounts,
) -> bool {
    match (model_kind, realization) {
        (Some(ModelOptionKind::Vision(_)), Some(Realization::Vision(vision))) => {
            counts.vision += 1;
            parameter_has_type(option, &vision.enabled_parameter_id, |kind| {
                matches!(kind, ModelOptionParameterType::Boolean(_))
            })
        }
        (Some(ModelOptionKind::KvCachePrecision(_)), Some(Realization::KvCachePrecision(_))) => {
            counts.kv_cache_precision += 1;
            offered_kv_cache_precisions(configuration, &option.option_id).is_some_and(
                |precisions| {
                    precisions
                        .iter()
                        .all(|precision| KV_CACHE_PRECISIONS.contains(&precision.as_str()))
                },
            )
        }
        (Some(ModelOptionKind::SpeculativeDecoding(kind)), Some(Realization::Dspark(dspark))) => {
            counts.speculative += 1;
            kind.method() == SpeculativeDecodingMethod::Dspark
                && dspark.speculative_token_count >= 1
                && parameter_has_type(option, SPECULATIVE_ENABLED_PARAMETER_ID, |kind| {
                    matches!(kind, ModelOptionParameterType::Boolean(_))
                })
                && drafter_in_supported_snapshots(
                    model,
                    configuration,
                    option,
                    &dspark.drafter_path,
                )
        }
        (Some(ModelOptionKind::SpeculativeDecoding(kind)), Some(Realization::Dflash(dflash))) => {
            counts.speculative += 1;
            kind.method() == SpeculativeDecodingMethod::Dflash
                && dflash.speculative_token_count > 0
                && option.parameters.len() == 1
                && parameter_has_type(option, SPECULATIVE_ENABLED_PARAMETER_ID, |kind| {
                    matches!(kind, ModelOptionParameterType::Boolean(_))
                })
                && valid_snapshot_draft(model, configuration, &dflash.auxiliary_artifact_id)
        }
        (Some(ModelOptionKind::SpeculativeDecoding(kind)), Some(Realization::Mtp(mtp))) => {
            counts.speculative += 1;
            kind.method() == SpeculativeDecodingMethod::Mtp
                && valid_mtp_draft(
                    model,
                    configuration,
                    speculative_draft::vllm(mtp.draft.as_ref()),
                )
        }
        _ => false,
    }
}

fn valid_mtp_draft(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    draft: Option<SpeculativeDraft<'_>>,
) -> bool {
    match draft {
        Some(SpeculativeDraft::Embedded) => true,
        Some(SpeculativeDraft::Artifact(artifact_id)) => {
            valid_snapshot_draft(model, configuration, artifact_id)
        }
        None => false,
    }
}

/// Validates a separate draft checkpoint. No binding may list it, so selecting a model binding
/// never fetches its draft with speculation off.
fn valid_snapshot_draft(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    artifact_id: &str,
) -> bool {
    !artifact_id.is_empty()
        && model
            .auxiliary_artifacts
            .iter()
            .find(|artifact| artifact.auxiliary_artifact_id == artifact_id)
            .and_then(|artifact| artifact.source.as_ref())
            .and_then(|source| source.content.as_ref())
            .is_some_and(|content| matches!(content, HuggingFaceContent::Snapshot(_)))
        && configuration.artifact_bindings.iter().all(|binding| {
            !binding
                .auxiliary_artifact_ids
                .iter()
                .any(|id| id == artifact_id)
        })
}

/// Accepts a drafter path that every snapshot the option supports lists: vLLM loads the DSpark
/// drafter from the model's weights, so a snapshot without it fails only when the engine starts.
fn drafter_in_supported_snapshots(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    option: &ModelConfigurationOption,
    drafter_path: &str,
) -> bool {
    !drafter_path.is_empty()
        && configuration
            .artifact_bindings
            .iter()
            .filter(|binding| {
                option.supported_binding_ids.is_empty()
                    || option.supported_binding_ids.contains(&binding.binding_id)
            })
            .all(|binding| {
                model
                    .artifacts
                    .iter()
                    .find(|artifact| artifact.artifact_id == binding.model_artifact_id)
                    .and_then(|artifact| artifact.source.as_ref())
                    .and_then(|source| source.content.as_ref())
                    .is_some_and(|content| {
                        matches!(content, HuggingFaceContent::Snapshot(snapshot)
                            if snapshot.files.iter().any(|file| file.path == drafter_path))
                    })
            })
}

fn parameter_has_type(
    option: &ModelConfigurationOption,
    parameter_id: &str,
    predicate: impl FnOnce(&ModelOptionParameterType) -> bool,
) -> bool {
    option
        .parameters
        .iter()
        .find(|parameter| parameter.parameter_id == parameter_id)
        .and_then(|parameter| parameter.parameter_type.as_ref())
        .is_some_and(predicate)
}

#[cfg(test)]
mod tests {
    use dotcore_catalog::{
        CatalogModelId,
        shared_parameters::{
            CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
            TOTAL_CONTEXT_PARAMETER_ID,
        },
        test_support::vendor_hardware_class,
    };
    use dotcore_domain::ExecutionPlatform;

    use dotcore_proto::dotcore::{
        catalog::v1::{
            BooleanParameterSchema, EngineParameterSchema, EngineRelease,
            HuggingFaceArtifactSource, HuggingFaceSnapshotArtifact, HuggingFaceSnapshotFile, Model,
            ModelArtifact, ModelArtifactBinding, ModelAuxiliaryArtifact,
            ModelExecutionCapabilities, ModelOptionParameterDefinition, ParameterDefinition,
            SpeculativeDecodingModelOption, StringEnumModelOptionParameterSchema,
            UnsignedIntegerModelOptionParameterSchema, UnsignedIntegerParameterSchema,
        },
        engine::v1::{
            EngineKind, EngineModelConfiguration, engine_model_configuration::Configuration,
        },
        engine::vllm::v1::{
            VllmDflashOptionRealization, VllmDsparkOptionRealization, VllmEmbeddedMtpHead,
            VllmFixedModelSettings, VllmKvCachePrecisionOptionRealization, VllmModelConfiguration,
            VllmMtpDraftSource, VllmMtpOptionRealization, VllmOptionRealization,
            vllm_mtp_draft_source::Source,
        },
        model::v1::{
            DeploymentMemoryMode, LocalModelDeploymentConfiguration,
            ResolvedLocalModelDeploymentSnapshot, ResolvedSizing,
            portable_model_launch_argument_token::Value as ArgumentValue,
        },
    };
    use dotcore_site::node::target_inventory::{
        NodeAcceleratorObservation, RuntimePlatformObservation, TargetCapabilityReconciler,
    };

    use super::*;
    use crate::{
        model::engine::test_support::unsigned_parameter_values,
        model::resolution::{
            ModelLaunchResolutionError, apply_profile_defaults, resolve_local_launch,
        },
    };

    fn release(kind: EngineKind) -> EngineRelease {
        let unsigned = |parameter_id: &str, maximum: Option<u64>, unit: &str| ParameterDefinition {
            parameter_id: parameter_id.to_owned(),
            parameter_type: Some(ParameterType::UnsignedInteger(
                UnsignedIntegerParameterSchema {
                    minimum: 1,
                    maximum,
                    unit: unit.to_owned(),
                    default_value: None,
                    memory_pool: None,
                },
            )),
            ..Default::default()
        };
        EngineRelease {
            engine_kind: kind as i32,
            parameter_schema: Some(EngineParameterSchema {
                parameters: vec![
                    unsigned("memory", Some(10), "bytes"),
                    unsigned(TOTAL_CONTEXT_PARAMETER_ID, None, "tokens"),
                    unsigned(CONTEXT_PER_REQUEST_PARAMETER_ID, None, "tokens"),
                    unsigned(PARALLEL_REQUESTS_PARAMETER_ID, None, "requests"),
                ],
                parameter_groups: Vec::new(),
                context_behavior: Some(
                    dotcore_domain::test_support::model::shared_context_behavior(),
                ),
                engine_sized_parameter_ids: Vec::new(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn accepts_synthetic_vllm_release_and_rejects_invalid_kind_or_schema() {
        assert!(validate_engine_release(&release(EngineKind::Vllm)).is_empty());
        let mut with_boolean = release(EngineKind::Vllm);
        with_boolean
            .parameter_schema
            .as_mut()
            .expect("schema")
            .parameters
            .push(ParameterDefinition {
                parameter_id: "feature-enabled".to_owned(),
                display_name: "Feature enabled".to_owned(),
                parameter_type: Some(ParameterType::Boolean(BooleanParameterSchema::default())),
                ..Default::default()
            });
        assert!(validate_engine_release(&with_boolean).is_empty());
        assert!(
            validate_engine_release(&release(EngineKind::LlamaCpp))
                .iter()
                .any(|error| error.to_string().contains("mismatched engine kind"))
        );
        let mut invalid = release(EngineKind::Vllm);
        invalid
            .parameter_schema
            .as_mut()
            .expect("schema")
            .parameters[0]
            .parameter_type = None;
        assert!(
            validate_engine_release(&invalid)
                .iter()
                .any(|error| error.to_string().contains("non-empty supported"))
        );
    }

    #[test]
    fn rejects_unsupported_references_parallel_shape_and_readiness() {
        let configuration = ModelEngineConfiguration {
            configuration_id: "synthetic-invalid".to_owned(),
            engine_configuration: Some(EngineModelConfiguration {
                engine_kind: EngineKind::Vllm as i32,
                configuration: Some(Configuration::Vllm(VllmModelConfiguration {
                    fixed_settings: Some(VllmFixedModelSettings::default()),
                    ..Default::default()
                })),
            }),
            execution_capabilities: Some(ModelExecutionCapabilities::default()),
            ..Default::default()
        };
        let errors = validate_model_configuration(
            &Model::default(),
            &configuration,
            &release(EngineKind::Vllm),
        );
        assert!(
            errors
                .iter()
                .any(|error| error.to_string().contains("invalid fixed vLLM settings"))
        );
        assert!(errors.iter().any(|error| {
            error
                .to_string()
                .contains("invalid vLLM engine parameter references")
        }));
        assert!(
            errors
                .iter()
                .any(|error| error.to_string().contains("only one-target vLLM execution"))
        );
    }

    #[test]
    fn hardware_classes_must_select_only_nvidia() {
        let configuration = ModelEngineConfiguration {
            configuration_id: "synthetic-config".to_owned(),
            ..Default::default()
        };
        let nvidia = vendor_hardware_class("nvidia");
        let apple = vendor_hardware_class("apple");
        let mut both = vendor_hardware_class("both");
        both.selector.as_mut().expect("selector").accelerators =
            vec!["nvidia".to_owned(), "apple".to_owned()];

        assert!(validate_hardware_support(&configuration, &[&nvidia]).is_empty());
        assert_eq!(
            validate_hardware_support(&configuration, &[&apple, &nvidia, &both])
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "configuration \"synthetic-config\" hardware class \"apple\" must select only NVIDIA accelerators for vLLM",
                "configuration \"synthetic-config\" hardware class \"both\" must select only NVIDIA accelerators for vLLM",
            ]
        );
    }

    #[test]
    fn mtp_realization_requires_an_mtp_speculative_option() {
        let valid = |method: SpeculativeDecodingMethod| {
            valid_mtp_realization(
                &Model::default(),
                &ModelEngineConfiguration::default(),
                method,
                embedded_draft(),
            )
        };

        assert!(valid(SpeculativeDecodingMethod::Mtp));
        assert!(!valid(SpeculativeDecodingMethod::Unspecified));
    }

    #[test]
    fn dspark_realization_requires_a_dspark_switch_and_the_drafter_in_every_supported_snapshot() {
        let snapshot = |artifact_id: &str, paths: &[&str]| ModelArtifact {
            artifact_id: artifact_id.to_owned(),
            source: Some(HuggingFaceArtifactSource {
                content: Some(HuggingFaceContent::Snapshot(HuggingFaceSnapshotArtifact {
                    files: paths
                        .iter()
                        .map(|path| HuggingFaceSnapshotFile {
                            path: (*path).to_owned(),
                            ..Default::default()
                        })
                        .collect(),
                })),
                ..Default::default()
            }),
            ..Default::default()
        };
        let model = Model {
            artifacts: vec![
                snapshot("with-drafter", &["model.safetensors", "mtp.safetensors"]),
                snapshot("without-drafter", &["model.safetensors"]),
            ],
            ..Default::default()
        };
        let configuration = ModelEngineConfiguration {
            artifact_bindings: ["with-drafter", "without-drafter"]
                .into_iter()
                .map(|id| ModelArtifactBinding {
                    binding_id: id.to_owned(),
                    model_artifact_id: id.to_owned(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let switch = ModelOptionParameterDefinition {
            parameter_id: "enabled".to_owned(),
            display_name: "Enabled".to_owned(),
            parameter_type: Some(ModelOptionParameterType::Boolean(Default::default())),
        };
        let count = ModelOptionParameterDefinition {
            parameter_id: "token-count".to_owned(),
            display_name: "Token count".to_owned(),
            parameter_type: Some(ModelOptionParameterType::UnsignedInteger(
                UnsignedIntegerModelOptionParameterSchema {
                    minimum: 0,
                    maximum: 7,
                    unit: "tokens".to_owned(),
                },
            )),
        };
        let valid = |method: SpeculativeDecodingMethod,
                     parameter: &ModelOptionParameterDefinition,
                     supported: &[&str],
                     tokens: u32| {
            let option = ModelConfigurationOption {
                parameters: vec![parameter.clone()],
                supported_binding_ids: supported.iter().map(|id| (*id).to_owned()).collect(),
                ..Default::default()
            };
            valid_realization(
                &model,
                &configuration,
                Some(&Realization::Dspark(VllmDsparkOptionRealization {
                    speculative_token_count: tokens,
                    drafter_path: "mtp.safetensors".to_owned(),
                })),
                &option,
                Some(&ModelOptionKind::SpeculativeDecoding(
                    SpeculativeDecodingModelOption {
                        method: method as i32,
                    },
                )),
                &mut RealizationCounts::default(),
            )
        };
        let dspark = SpeculativeDecodingMethod::Dspark;

        assert!(valid(dspark, &switch, &["with-drafter"], 7));
        assert!(
            !valid(dspark, &switch, &[], 7),
            "a supported snapshot lacks the drafter"
        );
        assert!(!valid(dspark, &switch, &["with-drafter"], 0));
        assert!(!valid(dspark, &count, &["with-drafter"], 7));
        assert!(!valid(
            SpeculativeDecodingMethod::Mtp,
            &switch,
            &["with-drafter"],
            7
        ));
    }

    #[test]
    fn dflash_requires_the_fixed_method_switch_and_unbound_snapshot() {
        let model = Model {
            auxiliary_artifacts: vec![
                auxiliary_artifact("draft", HuggingFaceContent::Snapshot(Default::default())),
                auxiliary_artifact("draft-file", HuggingFaceContent::File(Default::default())),
            ],
            ..Default::default()
        };
        let configuration = ModelEngineConfiguration::default();
        let bound = ModelEngineConfiguration {
            artifact_bindings: vec![ModelArtifactBinding {
                auxiliary_artifact_ids: vec!["draft".to_owned()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let switch = ModelConfigurationOption {
            parameters: vec![ModelOptionParameterDefinition {
                parameter_id: SPECULATIVE_ENABLED_PARAMETER_ID.to_owned(),
                parameter_type: Some(ModelOptionParameterType::Boolean(Default::default())),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut wrong_type = switch.clone();
        wrong_type.parameters[0].parameter_type = Some(ModelOptionParameterType::UnsignedInteger(
            UnsignedIntegerModelOptionParameterSchema::default(),
        ));
        let mut extra_parameter = switch.clone();
        extra_parameter
            .parameters
            .push(ModelOptionParameterDefinition::default());
        let valid = |method: SpeculativeDecodingMethod,
                     option: &ModelConfigurationOption,
                     count,
                     artifact: &str,
                     configuration: &ModelEngineConfiguration| {
            valid_realization(
                &model,
                configuration,
                Some(&Realization::Dflash(VllmDflashOptionRealization {
                    auxiliary_artifact_id: artifact.to_owned(),
                    speculative_token_count: count,
                })),
                option,
                Some(&ModelOptionKind::SpeculativeDecoding(
                    SpeculativeDecodingModelOption {
                        method: method as i32,
                    },
                )),
                &mut RealizationCounts::default(),
            )
        };
        let dflash = SpeculativeDecodingMethod::Dflash;

        assert!(valid(dflash, &switch, 15, "draft", &configuration));
        for artifact in ["", "missing", "draft-file"] {
            assert!(
                !valid(dflash, &switch, 15, artifact, &configuration),
                "{artifact:?}"
            );
        }
        assert!(!valid(dflash, &switch, 15, "draft", &bound));
        assert!(!valid(dflash, &switch, 0, "draft", &configuration));
        assert!(!valid(dflash, &wrong_type, 15, "draft", &configuration));
        assert!(!valid(
            dflash,
            &extra_parameter,
            15,
            "draft",
            &configuration
        ));
        assert!(!valid(
            SpeculativeDecodingMethod::Mtp,
            &switch,
            15,
            "draft",
            &configuration
        ));
    }

    #[test]
    fn dflash_cannot_duplicate_or_share_a_speculative_realization() {
        let option = |id: &str| ModelConfigurationOption {
            option_id: id.to_owned(),
            parameters: vec![ModelOptionParameterDefinition {
                parameter_id: SPECULATIVE_ENABLED_PARAMETER_ID.to_owned(),
                parameter_type: Some(ModelOptionParameterType::Boolean(Default::default())),
                ..Default::default()
            }],
            ..Default::default()
        };
        let model_option = |id: &str, method: SpeculativeDecodingMethod| {
            dotcore_proto::dotcore::catalog::v1::ModelOption {
                option_id: id.to_owned(),
                kind: Some(ModelOptionKind::SpeculativeDecoding(
                    SpeculativeDecodingModelOption {
                        method: method as i32,
                    },
                )),
                ..Default::default()
            }
        };
        let mut model = Model {
            options: vec![model_option("flash", SpeculativeDecodingMethod::Dflash)],
            auxiliary_artifacts: vec![auxiliary_artifact(
                "draft",
                HuggingFaceContent::Snapshot(Default::default()),
            )],
            ..Default::default()
        };
        let mut configuration = ModelEngineConfiguration {
            options: vec![option("flash")],
            ..Default::default()
        };
        let dflash = VllmOptionRealization {
            option_id: "flash".to_owned(),
            realization: Some(Realization::Dflash(VllmDflashOptionRealization {
                auxiliary_artifact_id: "draft".to_owned(),
                speculative_token_count: 15,
            })),
        };
        let mut payload = VllmModelConfiguration {
            option_realizations: vec![dflash.clone(), dflash],
            ..Default::default()
        };
        let mut errors = Vec::new();
        validate_realizations(&model, &configuration, &payload, &mut errors);
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .to_string()
                .contains("invalid vLLM realization for option \"flash\"")
        );

        model
            .options
            .push(model_option("mtp", SpeculativeDecodingMethod::Mtp));
        configuration.options.push(option("mtp"));
        payload.option_realizations[1] = VllmOptionRealization {
            option_id: "mtp".to_owned(),
            realization: Some(Realization::Mtp(VllmMtpOptionRealization {
                draft: embedded_draft(),
            })),
        };
        errors.clear();
        validate_realizations(&model, &configuration, &payload, &mut errors);
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .to_string()
                .contains("one unambiguous vLLM realization per model option")
        );
    }

    #[test]
    fn chat_template_is_optional_but_checked_when_set() {
        let snapshot_artifact = |id: &str| ModelArtifact {
            artifact_id: id.to_owned(),
            source: Some(HuggingFaceArtifactSource {
                content: Some(HuggingFaceContent::Snapshot(Default::default())),
                ..Default::default()
            }),
            ..Default::default()
        };
        let model = Model {
            artifacts: vec![snapshot_artifact("weights")],
            auxiliary_artifacts: vec![auxiliary_artifact(
                "template",
                HuggingFaceContent::File(Default::default()),
            )],
            ..Default::default()
        };
        let errors_for = |template: &str, bound: &[&str]| {
            let configuration = ModelEngineConfiguration {
                configuration_id: "local".to_owned(),
                artifact_bindings: vec![ModelArtifactBinding {
                    model_artifact_id: "weights".to_owned(),
                    auxiliary_artifact_ids: bound.iter().map(|id| (*id).to_owned()).collect(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let fixed = VllmFixedModelSettings {
                chat_template_auxiliary_artifact_id: template.to_owned(),
                ..Default::default()
            };
            let mut errors = Vec::new();
            validate_artifacts(&model, &configuration, &fixed, &mut errors);
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        let rejected = vec![
            "configuration \"local\" requires snapshot bindings that list its vLLM chat template, when it has one"
                .to_owned(),
        ];

        assert!(errors_for("", &[]).is_empty());
        assert!(errors_for("template", &["template"]).is_empty());
        assert_eq!(errors_for("template", &[]), rejected);
        assert_eq!(errors_for("missing", &["missing"]), rejected);
    }

    #[test]
    fn kv_cache_precision_option_offers_only_precisions_vllm_takes() {
        let realize = |precisions: &[&str]| {
            let (model, configuration) = kv_cache_precision_declaration(precisions);
            let payload = VllmModelConfiguration {
                option_realizations: vec![VllmOptionRealization {
                    option_id: "kv-cache".to_owned(),
                    realization: Some(Realization::KvCachePrecision(
                        VllmKvCachePrecisionOptionRealization {},
                    )),
                }],
                ..Default::default()
            };
            let mut errors = Vec::new();
            validate_realizations(&model, &configuration, &payload, &mut errors);
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        };

        assert!(realize(&["bfloat16", "fp8"]).is_empty());
        assert_eq!(
            realize(&["fp8", "float16"]),
            ["configuration \"local\" has invalid vLLM realization for option \"kv-cache\""]
        );
    }

    #[test]
    fn kv_cache_precision_option_needs_a_realization() {
        let (model, configuration) = kv_cache_precision_declaration(&["fp8"]);
        let mut errors = Vec::new();

        validate_realizations(
            &model,
            &configuration,
            &VllmModelConfiguration::default(),
            &mut errors,
        );

        assert_eq!(
            errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["configuration \"local\" requires one unambiguous vLLM realization per model option"]
        );
    }

    #[test]
    fn mtp_draft_is_embedded_or_an_unbound_snapshot_auxiliary_artifact() {
        let model = Model {
            auxiliary_artifacts: vec![
                auxiliary_artifact("draft", HuggingFaceContent::Snapshot(Default::default())),
                auxiliary_artifact("draft-file", HuggingFaceContent::File(Default::default())),
            ],
            ..Default::default()
        };
        let bound = |auxiliary_artifact_ids: &[&str]| ModelEngineConfiguration {
            artifact_bindings: vec![ModelArtifactBinding {
                auxiliary_artifact_ids: auxiliary_artifact_ids
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let valid = |configuration: &ModelEngineConfiguration,
                     draft: Option<VllmMtpDraftSource>| {
            valid_mtp_realization(&model, configuration, SpeculativeDecodingMethod::Mtp, draft)
        };

        assert!(valid(&bound(&["template"]), embedded_draft()));
        assert!(valid(&bound(&["template"]), artifact_draft("draft")));
        assert!(!valid(
            &bound(&["template", "draft"]),
            artifact_draft("draft")
        ));
        assert!(!valid(&bound(&["template"]), artifact_draft("missing")));
        assert!(!valid(&bound(&["template"]), artifact_draft("draft-file")));
        assert!(!valid(&bound(&["template"]), artifact_draft("")));
        assert!(!valid(&bound(&["template"]), None));
        assert!(!valid(
            &bound(&["template"]),
            Some(VllmMtpDraftSource::default())
        ));
    }

    #[test]
    fn rejects_mismatched_payload_wrapper_and_release_kinds() {
        let configuration = ModelEngineConfiguration {
            configuration_id: "synthetic-config".to_owned(),
            engine_configuration: Some(EngineModelConfiguration {
                engine_kind: EngineKind::LlamaCpp as i32,
                configuration: Some(Configuration::LlamaCpp(Default::default())),
            }),
            ..Default::default()
        };
        let errors = validate_model_configuration(
            &Model::default(),
            &configuration,
            &release(EngineKind::Vllm),
        );
        assert!(
            errors
                .iter()
                .any(|error| error.to_string().contains("mismatched engine wrapper"))
        );
        assert!(
            errors
                .iter()
                .any(|error| error.to_string().contains("does not match vLLM"))
        );
    }

    #[test]
    fn rejects_parameter_references_to_shared_parameters() {
        let catalog = profile_shaped_catalog();
        let model = catalog
            .list_model_releases()
            .into_iter()
            .find(|model| model.model_id == "fixture-vllm-model")
            .expect("vLLM model");
        let engine = &catalog.list_engine_releases()[0];
        let mut configuration = model.configurations[0].clone();
        assert!(validate_model_configuration(&model, &configuration, engine).is_empty());

        match configuration
            .engine_configuration
            .as_mut()
            .and_then(|wrapper| wrapper.configuration.as_mut())
        {
            Some(Configuration::Vllm(payload)) => {
                payload
                    .fixed_settings
                    .as_mut()
                    .expect("fixed settings")
                    .maximum_batched_tokens_parameter_id =
                    PARALLEL_REQUESTS_PARAMETER_ID.to_owned();
            }
            _ => panic!("vLLM configuration"),
        }

        assert_eq!(
            validate_model_configuration(&model, &configuration, engine)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["configuration \"vllm-nvidia\" has invalid vLLM engine parameter references"]
        );
    }

    #[test]
    fn by_context_without_sizing_is_rejected_for_the_kv_cache_size_full_gpu_leaves_to_vllm() {
        let start = CATALOG_MODEL.find("    sizing:\n").expect("sizing block");
        let end = CATALOG_MODEL
            .find("    hardwareSupport:\n")
            .expect("hardware support");
        let not_sized = format!("{}{}", &CATALOG_MODEL[..start], &CATALOG_MODEL[end..])
            .replace(
                "        evidence:\n          level: FITTED\n          engineReleaseId: \"fixture-vllm\"\n          date: 2026-11-01\n        bindingSizing: [{ bindingId: \"snapshot\" }]\n",
                "",
            );
        let catalog = catalog_with_model(&not_sized);
        let mode = |mode: crate::inference::memory_mode::MemoryMode| Some(mode.to_proto());

        assert!(matches!(
            launch_in(
                &catalog,
                "text",
                &[],
                mode(crate::inference::memory_mode::MemoryMode::ByContext)
            ),
            Err(ModelLaunchResolutionError::ByContextNeedsSizing)
        ));
        // Full GPU resolves without the size, and vLLM sizes its cache to the whole-pool claim
        // and picks the longest context per request that fits.
        let launch = launch_in(
            &catalog,
            "text",
            &[],
            mode(crate::inference::memory_mode::MemoryMode::FullGpu),
        )
        .expect("full GPU launch");
        let argv = launch_argv(&launch);
        let start = argv
            .iter()
            .position(|argument| *argument == "--max-model-len")
            .expect("maximum model length");
        assert_eq!(
            argv[start..],
            [
                "--max-model-len",
                "auto",
                "--max-num-seqs",
                "4",
                "--max-num-batched-tokens",
                "4096",
                "--max-cudagraph-capture-size",
                "32",
                "--kv-cache-dtype",
                "fp8",
                "--block-size",
                "64",
                "--gpu-memory-utilization",
                "0.9842",
            ]
        );
    }

    #[test]
    fn engine_defaults_launch_one_total_context_shared_by_four_requests() {
        let catalog = profile_shaped_catalog();

        let launch = launch(&catalog, "text", &[]).expect("vLLM launch at engine defaults");

        assert_eq!(
            launch_argv(&launch),
            [
                "vllm",
                "serve",
                "--host",
                "0.0.0.0",
                "--port",
                "15000",
                "--enable-chunked-prefill",
                "--enable-prefix-caching",
                "--language-model-only",
                "--served-model-name",
                "fixture-vllm-model",
                "--tool-call-parser",
                "qwen3_xml",
                "--tool-strict-level",
                "parameter",
                "--reasoning-parser",
                "qwen3",
                "--chat-template",
                "--max-model-len",
                "8192",
                "--max-num-seqs",
                "4",
                "--max-num-batched-tokens",
                "4096",
                "--max-cudagraph-capture-size",
                "32",
                "--kv-cache-dtype",
                "fp8",
                "--block-size",
                "64",
                "--kv-cache-memory-bytes",
                "2563768320",
                "--gpu-memory-utilization",
                "0.6443",
            ]
        );
        // 51380224 × (1 + 4 × 7) + 32768 × 32768 bytes of KV cache: the 32768-token total context
        // derived from the 8192-token default context per request for the 4 requests, plus their own
        // blocks.
        assert_eq!(
            launch.sizing,
            Some(ResolvedSizing {
                accelerator_memory_bytes: Some(22_563_768_320),
                derived_engine_parameter_ids: vec![
                    CONTEXT_PER_REQUEST_PARAMETER_ID.to_owned(),
                    "kv-cache-memory-bytes".to_owned(),
                    TOTAL_CONTEXT_PARAMETER_ID.to_owned(),
                ],
                host_memory_bytes: None,
                claim_while_running: false,
                engine_margin_bytes: None,
                whole_pool_claim: false,
                status: crate::model::engine::test_support::fitted(),
            })
        );
    }

    #[test]
    fn the_memory_utilization_divides_by_the_gpu_total_of_its_own_target() {
        const RTX_4090_TOTAL: u64 = 24 * 1024 * 1024 * 1024;
        const RTX_4080_TOTAL: u64 = 16 * 1024 * 1024 * 1024;
        let catalog = profile_shaped_catalog();
        let snapshot = dotcore_node_hardware::MachineDescription::simulated(
            &["rtx-4090".to_owned(), "rtx-4080".to_owned()],
            "amd64",
        )
        .expect("simulated machine")
        .render(&[], std::time::SystemTime::now())
        .expect("rendered snapshot");
        let launch_on = |devices: &[&str; 1]| {
            let (mut target, _) = crate::model::engine::test_support::execution_target_capabilities(
                ExecutionPlatform::linux_amd64(),
            );
            target.accelerator_device_ids = devices.iter().map(|id| (*id).to_owned()).collect();
            let inventory = TargetCapabilityReconciler::reconcile_now(
                [&target],
                [RuntimePlatformObservation::available(
                    &target.execution_target_id,
                    ExecutionPlatform::linux_amd64(),
                )],
                [NodeAcceleratorObservation::from_hardware_snapshot(
                    &target.site_node_id,
                    &snapshot,
                    false,
                )],
            );
            let model_id = CatalogModelId("fixture-vllm-model".to_owned());
            let configuration = apply_profile_defaults(
                &catalog,
                &model_id,
                "text",
                &LocalModelDeploymentConfiguration {
                    model_artifact_binding_id: "snapshot".to_owned(),
                    ..Default::default()
                },
            )
            .expect("profile defaults");
            let launch = resolve_local_launch(
                &catalog,
                &model_id,
                "text",
                &configuration,
                &target,
                &inventory,
                None,
            )
            .and_then(|resolution| {
                resolution.generate_missing_secrets(&crate::RandomSecretGenerator)
            })
            .and_then(|resolution| resolution.into_snapshot())
            .expect("vLLM launch on a GPU of a mixed machine");
            let total = launch
                .selected_target
                .as_ref()
                .and_then(|target| target.accelerator_memory_pool_total_bytes);
            let argv = launch_argv(&launch);
            let utilization = argv
                .windows(2)
                .find(|pair| pair[0] == "--gpu-memory-utilization")
                .map(|pair| pair[1].to_owned());
            (total, utilization)
        };

        // 22563768320 bytes less the memory held at startup over the 24 GiB GPU; over the 16 GiB one, it is capped at the whole
        // GPU.
        assert_eq!(
            launch_on(&["nvidia.com/gpu=0"]),
            (Some(RTX_4090_TOTAL), Some("0.8548".to_owned()))
        );
        assert_eq!(
            launch_on(&["nvidia.com/gpu=1"]),
            (Some(RTX_4080_TOTAL), Some("1.0000".to_owned()))
        );
    }

    #[test]
    fn engine_defaults_with_mtp_produce_the_exact_arguments() {
        let catalog = profile_shaped_catalog();

        let launch = launch(&catalog, "mtp", &[]).expect("vLLM MTP launch at engine defaults");

        // 57376768 × (1 + 4 × (7 + 3 × 3)) + 34816 × 32768 bytes of KV cache, plus the
        // 600000000-byte MTP head.
        assert_eq!(
            launch_argv(&launch),
            [
                "vllm",
                "serve",
                "--host",
                "0.0.0.0",
                "--port",
                "15000",
                "--enable-chunked-prefill",
                "--enable-prefix-caching",
                "--language-model-only",
                "--served-model-name",
                "fixture-vllm-model",
                "--speculative-config",
                r#"{"method":"mtp","num_speculative_tokens":3}"#,
                "--tool-call-parser",
                "qwen3_xml",
                "--tool-strict-level",
                "parameter",
                "--reasoning-parser",
                "qwen3",
                "--chat-template",
                "--max-model-len",
                "8192",
                "--max-num-seqs",
                "4",
                "--max-num-batched-tokens",
                "4096",
                "--max-cudagraph-capture-size",
                "32",
                "--kv-cache-dtype",
                "fp8",
                "--block-size",
                "64",
                "--kv-cache-memory-bytes",
                "4870340608",
                "--gpu-memory-utilization",
                "0.7293",
            ]
        );
        assert_eq!(
            launch
                .sizing
                .as_ref()
                .and_then(|sizing| sizing.accelerator_memory_bytes),
            Some(25_470_340_608)
        );
    }

    #[test]
    fn a_larger_total_context_grows_only_the_kv_cache_memory() {
        let catalog = profile_shaped_catalog();

        let launch = launch(
            &catalog,
            "text",
            &[
                (TOTAL_CONTEXT_PARAMETER_ID, 131_072),
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536),
            ],
        )
        .expect("vLLM launch with a larger total context");

        let argv = launch_argv(&launch);
        // 51380224 × (1 + 4 × 7) + 32768 × 131072 bytes of KV cache.
        for (flag, value) in [
            ("--max-model-len", "65536"),
            ("--max-num-seqs", "4"),
            ("--kv-cache-memory-bytes", "5784993792"),
        ] {
            assert!(
                argv.windows(2).any(|pair| pair == [flag, value]),
                "{flag} {value}: {argv:?}"
            );
        }
    }

    #[test]
    fn more_parallel_requests_grow_the_kv_cache_memory_with_the_derived_total_context() {
        let catalog = profile_shaped_catalog();

        let four = launch(&catalog, "text", &[]).expect("vLLM launch at 4 parallel requests");
        let eight = launch(&catalog, "text", &[(PARALLEL_REQUESTS_PARAMETER_ID, 8)])
            .expect("vLLM launch at 8 parallel requests");

        // The derived total context follows the parallel requests: each added request adds its own
        // 51380224 × 7 bytes of blocks and 32768 × 8192 bytes for its context per request.
        let changed: Vec<_> = launch_argv(&four)
            .windows(2)
            .zip(launch_argv(&eight).windows(2))
            .filter(|(before, after)| before[0].starts_with("--") && before[1] != after[1])
            .map(|(before, after)| (before[0], before[1], after[1]))
            .collect();
        assert_eq!(
            changed,
            [
                ("--max-num-seqs", "4", "8"),
                ("--kv-cache-memory-bytes", "2563768320", "5076156416"),
                ("--gpu-memory-utilization", "0.6443", "0.7178"),
            ]
        );
        let footprint = |launch: &ResolvedLocalModelDeploymentSnapshot| {
            launch
                .sizing
                .as_ref()
                .and_then(|sizing| sizing.accelerator_memory_bytes)
        };
        assert_eq!(
            (footprint(&four), footprint(&eight)),
            (Some(22_563_768_320), Some(25_076_156_416))
        );
    }

    #[test]
    fn rejects_a_context_per_request_above_the_total_context() {
        let catalog = profile_shaped_catalog();

        assert_eq!(
            launch(
                &catalog,
                "text",
                &[
                    (TOTAL_CONTEXT_PARAMETER_ID, 32_768),
                    (CONTEXT_PER_REQUEST_PARAMETER_ID, 32_769),
                ],
            )
            .expect_err("context per request above the total context")
            .to_string(),
            "engine parameter values can't launch: context per request of 32769 tokens is above the 32768 tokens one request can use of the total context; lower the context per request or raise the total context"
        );
    }

    const CATALOG_ENGINE: &str = r#"
engineReleaseId: "fixture-vllm"
engineKind: "ENGINE_KIND_VLLM"
version: "1"
releasedOn: "2026-11-01"
parameterSchema:
  engineSizedParameterIds: ["kv-cache-memory-bytes"]
  contextBehavior:
    shared:
      aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_KEEPS_PREFIXES"
      whenFull: "CONTEXT_POOL_FULL_REQUESTS_RECOMPUTE"
  parameters:
    - { parameterId: "total-context", displayName: "Total context", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "512", maximum: "16777216", unit: "tokens" } }
    - { parameterId: "context-per-request", displayName: "Context per request", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "512", maximum: "1048576", unit: "tokens", defaultValue: "8192" } }
    - { parameterId: "parallel-requests", displayName: "Parallel requests", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "1", maximum: "1024", unit: "requests", defaultValue: "4" } }
    - { parameterId: "maximum-batched-tokens", displayName: "Maximum batched tokens", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "1", maximum: "1048576", unit: "tokens" } }
    - { parameterId: "maximum-cudagraph-capture-size", displayName: "Maximum CUDA graph capture size", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "1", maximum: "1024", unit: "sequences" } }
    - { parameterId: "kv-cache-memory-bytes", displayName: "KV cache memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "1", maximum: "1099511627776", unit: "bytes" } }
    - { parameterId: "kv-offloading-size-gib", displayName: "KV offloading size", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_ADVANCED", unsignedInteger: { minimum: "0", maximum: "1024", unit: "GiB" } }
artifacts:
  - artifactId: "linux-amd64-cuda"
    oci:
      repository: { registry: { host: "registry.dotcore.test" }, name: "vllm" }
      digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - platform: { operatingSystem: "linux", architecture: "amd64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
"#;

    const CATALOG_MODEL: &str = r#"
modelId: "fixture-vllm-model"
displayName: "Fixture vLLM model"
version: "1"
maximumContextTokens: 262144
options:
  - { optionId: "mtp", displayName: "MTP", summary: "Summary.", description: "Fixture option.", visibility: "PARAMETER_VISIBILITY_ADVANCED", speculativeDecoding: { method: "SPECULATIVE_DECODING_METHOD_MTP" } }
artifacts:
  - artifactId: "snapshot"
    source:
      repository: "dotcore/fixture-vllm"
      revision: "0123456789abcdef0123456789abcdef01234567"
      snapshot:
        files:
          - { path: "config.json", provenanceDigest: "1111111111111111111111111111111111111111111111111111111111111111" }
          - { path: "model.safetensors", provenanceDigest: "2222222222222222222222222222222222222222222222222222222222222222" }
auxiliaryArtifacts:
  - auxiliaryArtifactId: "chat-template"
    source:
      repository: "dotcore/fixture-vllm"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file: { path: "chat_template.jinja", provenanceDigest: "3333333333333333333333333333333333333333333333333333333333333333" }
configurations:
  - configurationId: "vllm-nvidia"
    engineLineId: "fixture-vllm"
    artifactBindings: [{ bindingId: "snapshot", modelArtifactId: "snapshot", auxiliaryArtifactIds: ["chat-template"] }]
    sizing:
      parameters: { baseBytes: 20000000000, mtpBytes: 600000000, kvBlockBytes: 51380224, kvBytesPerToken: 32768, kvMtpBlockBytes: 57376768, kvMtpBytesPerToken: 34816 }
      derivedParameters:
        kv-cache-memory-bytes: >-
          if(${options.mtp.token-count} > 0, 1, 0) * (${kvMtpBlockBytes} * (1 + ${parallel-requests} * (7 + 3 * ${options.mtp.token-count})) + ${kvMtpBytesPerToken} * ${total-context})
          + if(${options.mtp.token-count} == 0, 1, 0) * (${kvBlockBytes} * (1 + ${parallel-requests} * 7) + ${kvBytesPerToken} * ${total-context})
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: >-
            ${baseBytes} + if(${options.mtp.token-count} > 0, 1, 0) * ${mtpBytes} + ${kv-cache-memory-bytes}
    hardwareSupport:
      - hardwareClassId: "nvidia"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-vllm"
          date: 2026-11-01
        bindingSizing: [{ bindingId: "snapshot" }]
    engineConfiguration:
      engineKind: "ENGINE_KIND_VLLM"
      vllm:
        fixedSettings:
          reasoningParser: "qwen3"
          toolCallParser: "qwen3_xml"
          chatTemplateAuxiliaryArtifactId: "chat-template"
          kvCacheDataType: "VLLM_KV_CACHE_DATA_TYPE_FP8"
          kvCacheMemoryBytesParameterId: "kv-cache-memory-bytes"
          maximumBatchedTokensParameterId: "maximum-batched-tokens"
          maximumCudaGraphCaptureSizeParameterId: "maximum-cudagraph-capture-size"
          kvOffloadingBackend: "VLLM_KV_OFFLOADING_BACKEND_NATIVE"
          containerPort: 15000
          readinessPolicy: { mode: "VLLM_READINESS_MODE_MODELS" }
          enableChunkedPrefill: true
          enablePrefixCaching: true
        optionRealizations:
          - optionId: "mtp"
            mtp: { draft: { embedded: {} } }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities: { supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }
    options:
      - optionId: "mtp"
        parameters:
          - { parameterId: "token-count", displayName: "Token count", unsignedInteger: { minimum: "0", maximum: "8", unit: "tokens" } }
        defaultValues:
          optionId: "mtp"
          values:
            - { parameterId: "token-count", unsignedInteger: "0" }
profiles:
  - profileId: "text"
    displayName: "Text"
    configurationIds: ["vllm-nvidia"]
    defaultModelArtifactBindingId: "snapshot"
    engineParameterDefaults:
      values:
        - { parameterId: "maximum-batched-tokens", unsignedInteger: "4096" }
        - { parameterId: "maximum-cudagraph-capture-size", unsignedInteger: "32" }
        - { parameterId: "kv-offloading-size-gib", unsignedInteger: "0" }
  - profileId: "mtp"
    displayName: "MTP"
    configurationIds: ["vllm-nvidia"]
    defaultModelArtifactBindingId: "snapshot"
    engineParameterDefaults:
      values:
        - { parameterId: "maximum-batched-tokens", unsignedInteger: "4096" }
        - { parameterId: "maximum-cudagraph-capture-size", unsignedInteger: "32" }
        - { parameterId: "kv-offloading-size-gib", unsignedInteger: "0" }
    optionDefaults:
      - optionId: "mtp"
        values:
          - { parameterId: "token-count", unsignedInteger: "3" }
"#;

    /// Loads the profile-shaped engine and model with the shared hardware classes.
    fn profile_shaped_catalog() -> dotcore_catalog::Catalog {
        catalog_with_model(CATALOG_MODEL)
    }

    /// Loads the profile-shaped engine and the given model with the shared hardware classes.
    fn catalog_with_model(model: &str) -> dotcore_catalog::Catalog {
        crate::model::engine::test_support::catalog_with_files(&[
            ("engines/vllm.yaml", CATALOG_ENGINE),
            ("models/vllm-model.yaml", model),
        ])
    }

    /// Resolves the profile on a 34190917632-byte NVIDIA target with the supplied engine
    /// parameter values after the profile and engine defaults fill the rest, as the controller
    /// does.
    fn launch(
        catalog: &dotcore_catalog::Catalog,
        profile_id: &str,
        values: &[(&str, u64)],
    ) -> Result<ResolvedLocalModelDeploymentSnapshot, ModelLaunchResolutionError> {
        launch_in(catalog, profile_id, values, None)
    }

    /// Resolves like [`launch`], in the memory mode the request names.
    fn launch_in(
        catalog: &dotcore_catalog::Catalog,
        profile_id: &str,
        values: &[(&str, u64)],
        memory_mode: Option<DeploymentMemoryMode>,
    ) -> Result<ResolvedLocalModelDeploymentSnapshot, ModelLaunchResolutionError> {
        let model_id = CatalogModelId("fixture-vllm-model".to_owned());
        let configuration = apply_profile_defaults(
            catalog,
            &model_id,
            profile_id,
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "snapshot".to_owned(),
                engine_parameter_values: Some(unsigned_parameter_values(values.iter().copied())),
                memory_mode,
                ..Default::default()
            },
        )?;
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );

        resolve_local_launch(
            catalog,
            &model_id,
            profile_id,
            &configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
    }

    /// Literal arguments of the launch plan, without the artifact bindings.
    fn launch_argv(launch: &ResolvedLocalModelDeploymentSnapshot) -> Vec<&str> {
        launch
            .desired_launch_plan
            .as_ref()
            .expect("launch plan")
            .arguments
            .iter()
            .filter_map(|argument| match argument.value.as_ref() {
                Some(ArgumentValue::Literal(value)) => Some(value.as_str()),
                _ => None,
            })
            .collect()
    }

    fn valid_mtp_realization(
        model: &Model,
        configuration: &ModelEngineConfiguration,
        method: SpeculativeDecodingMethod,
        draft: Option<VllmMtpDraftSource>,
    ) -> bool {
        valid_realization(
            model,
            configuration,
            Some(&Realization::Mtp(VllmMtpOptionRealization { draft })),
            &ModelConfigurationOption::default(),
            Some(&ModelOptionKind::SpeculativeDecoding(
                SpeculativeDecodingModelOption {
                    method: method as i32,
                },
            )),
            &mut RealizationCounts::default(),
        )
    }

    /// Model and configuration declaring one KV cache precision option offering `precisions`, and no
    /// realization.
    fn kv_cache_precision_declaration(precisions: &[&str]) -> (Model, ModelEngineConfiguration) {
        let model = Model {
            options: vec![dotcore_proto::dotcore::catalog::v1::ModelOption {
                summary: "Summary.".into(),
                option_id: "kv-cache".to_owned(),
                display_name: "KV cache precision".to_owned(),
                description: "Fixture option.".to_owned(),
                visibility: dotcore_proto::dotcore::catalog::v1::ParameterVisibility::Advanced
                    as i32,
                kind: Some(ModelOptionKind::KvCachePrecision(
                    dotcore_proto::dotcore::catalog::v1::KvCachePrecisionModelOption {},
                )),
            }],
            ..Default::default()
        };
        let configuration = ModelEngineConfiguration {
            configuration_id: "local".to_owned(),
            options: vec![ModelConfigurationOption {
                option_id: "kv-cache".to_owned(),
                parameters: vec![ModelOptionParameterDefinition {
                    parameter_id: "precision".to_owned(),
                    display_name: "Precision".to_owned(),
                    parameter_type: Some(ModelOptionParameterType::StringEnum(
                        StringEnumModelOptionParameterSchema {
                            values: precisions.iter().map(|&value| value.to_owned()).collect(),
                        },
                    )),
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        (model, configuration)
    }

    fn embedded_draft() -> Option<VllmMtpDraftSource> {
        Some(VllmMtpDraftSource {
            source: Some(Source::Embedded(VllmEmbeddedMtpHead {})),
        })
    }

    fn artifact_draft(artifact_id: &str) -> Option<VllmMtpDraftSource> {
        Some(VllmMtpDraftSource {
            source: Some(Source::AuxiliaryArtifactId(artifact_id.to_owned())),
        })
    }

    fn auxiliary_artifact(
        artifact_id: &str,
        content: HuggingFaceContent,
    ) -> ModelAuxiliaryArtifact {
        ModelAuxiliaryArtifact {
            auxiliary_artifact_id: artifact_id.to_owned(),
            source: Some(HuggingFaceArtifactSource {
                content: Some(content),
                ..Default::default()
            }),
        }
    }
}
