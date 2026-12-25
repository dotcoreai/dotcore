//! In-code Strata fixtures for backend unit tests, shaped like the Qwen3.6 35B-A3B and Qwen3.8
//! Flash-Next Strata profiles.
//!
//! They provide a text-only model with a single GGUF, a split GGUF set, a ready-made pack, an
//! Inkling pack and an Inkling GGUF, plus a draft layer and an Inkling tokenizer; a valid Strata
//! configuration for each engine path, and an Inkling one with vision, DFlash and KV cache
//! precision options; and accepted deployment snapshots whose launch plan is the canonical plan for
//! the profile: a 32,768-token total context and context per request for one parallel request, and
//! an 8 GiB expert accelerator memory cap.

use dotcore_catalog::{
    options::{KV_CACHE_PRECISION_PARAMETER_ID, SPECULATIVE_ENABLED_PARAMETER_ID},
    shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        TOTAL_CONTEXT_PARAMETER_ID,
    },
};
use dotcore_proto::dotcore::{
    catalog::v1::{
        BooleanModelOptionParameterSchema, EngineParameterSchema, EngineRelease,
        HardwareRequirements, HardwareSupport, HuggingFaceArtifactSource, HuggingFaceFileArtifact,
        HuggingFaceSnapshotArtifact, HuggingFaceSnapshotFile, InferenceRequestKind,
        KvCachePrecisionModelOption, Model, ModelArtifact, ModelArtifactBinding,
        ModelAuxiliaryArtifact, ModelConfigurationOption, ModelEngineConfiguration,
        ModelExecutionCapabilities, ModelImageInputCapacity, ModelInputCapabilities,
        ModelInputModality, ModelOption, ModelOptionParameterDefinition, ModelOptionParameterValue,
        ModelOptionValues, ModelParallelShape, ParameterDefinition, ParameterValue,
        ParameterValues, ParameterVisibility, SecretParameterSchema, SpeculativeDecodingMethod,
        SpeculativeDecodingModelOption, StorageBinding, StorageKind, StoragePlacement,
        StringEnumModelOptionParameterSchema, UnsignedIntegerParameterSchema, VisionModelOption,
        hugging_face_artifact_source, model_option, model_option_parameter_definition,
        model_option_parameter_value, parameter_definition, parameter_value,
    },
    engine::{
        strata::v1::{
            StrataDflashOptionRealization, StrataFixedModelSettings, StrataInklingEngine,
            StrataKvCachePrecisionOptionRealization, StrataMainEngine, StrataModelConfiguration,
            StrataOptionRealization, StrataReadyPack, StrataSingleGguf, StrataSplitGguf,
            StrataVisionOptionRealization, strata_fixed_model_settings::EnginePath,
            strata_main_engine::ModelFiles, strata_option_realization::Realization,
        },
        v1::{EngineKind, EngineModelConfiguration, engine_model_configuration::Configuration},
    },
    model::v1::{
        ModelDeploymentSnapshot, ResolvedLocalModelDeploymentSnapshot, ResolvedModelOption,
        model_deployment_snapshot,
    },
};

/// Engine parameter holding the accelerator memory cap of the model's experts, in MiB.
pub(crate) const EXPERT_VRAM_MIB_PARAMETER_ID: &str = "expert-vram-mib";

/// Engine parameter holding the host memory pinned for the experts beyond the accelerator cap, in
/// MiB. The pack configurations keep it; the single-GGUF one excludes it.
pub(crate) const EXPERT_HOST_MEMORY_MIB_PARAMETER_ID: &str = "expert-host-memory-mib";

/// Host memory budget a pack configuration's snapshot resolves, in MiB.
const PACK_EXPERT_HOST_MEMORY_MIB: u64 = 4_096;

/// Auxiliary artifact holding the fixture model's separate draft layer.
pub(crate) const DRAFT_LAYER_ARTIFACT_ID: &str = "fixture-draft-layer";

/// Auxiliary artifact holding the tokenizer files every Inkling binding uses.
pub(crate) const INKLING_TOKENIZER_ARTIFACT_ID: &str = "fixture-inkling-tokenizer";

/// Secret engine parameter some fixtures add: the deployment's API key.
pub(crate) const API_KEY_PARAMETER_ID: &str = "api-key";

/// Length of a generated [`API_KEY_PARAMETER_ID`] value.
pub(crate) const API_KEY_GENERATED_LENGTH: u32 = 32;

/// Resolved engine parameter values of the profile: the engine's default context per request, the
/// total context derived from it for one parallel request, and the expert cap from sizing. A
/// snapshot keeps those its configuration doesn't exclude.
const PROFILE_PARAMETERS: [(&str, u64); 4] = [
    (TOTAL_CONTEXT_PARAMETER_ID, 32_768),
    (CONTEXT_PER_REQUEST_PARAMETER_ID, 32_768),
    (PARALLEL_REQUESTS_PARAMETER_ID, 1),
    (EXPERT_VRAM_MIB_PARAMETER_ID, 8_192),
];

/// Returns an accepted single-GGUF Strata snapshot for the profile values, serving `model_id`.
pub(crate) fn local_model_snapshot(model_id: &str) -> ModelDeploymentSnapshot {
    local_model_snapshot_with(model_id, &configuration())
}

/// Returns an accepted Strata snapshot of `configuration`'s first binding for the profile values,
/// serving `model_id`.
pub(crate) fn local_model_snapshot_with(
    model_id: &str,
    configuration: &ModelEngineConfiguration,
) -> ModelDeploymentSnapshot {
    local_model_snapshot_with_options(model_id, &model(), configuration, &[])
}

/// Returns [`local_model_snapshot_with`] for `model`, with `option_values` resolved.
pub(crate) fn local_model_snapshot_with_options(
    model_id: &str,
    model: &Model,
    configuration: &ModelEngineConfiguration,
    option_values: &[ModelOptionValues],
) -> ModelDeploymentSnapshot {
    let binding = &configuration.artifact_bindings[0];
    let selection =
        crate::model::engine::strata::realize_model(model, configuration, binding, option_values)
            .expect("Strata fixture realization");

    let mut snapshot = super::local_model_snapshot(model_id);
    let Some(model_deployment_snapshot::Source::Local(local)) = snapshot.source.as_mut() else {
        panic!("local fixture snapshot");
    };
    let engine = local.engine_artifact.as_mut().expect("engine artifact");
    engine.engine_release_id = "fixture-strata".to_owned();
    engine.engine_kind = EngineKind::Strata as i32;
    local.model_artifact = model
        .artifacts
        .iter()
        .find(|artifact| artifact.artifact_id == binding.model_artifact_id)
        .cloned();
    // Resolution keeps the realization's order, which the plan checks.
    local.auxiliary_artifacts = selection
        .auxiliary_artifact_ids
        .iter()
        .map(|id| {
            model
                .auxiliary_artifacts
                .iter()
                .find(|artifact| &artifact.auxiliary_artifact_id == id)
                .cloned()
                .expect("fixture auxiliary artifact")
        })
        .collect();
    local
        .hardware_support
        .as_mut()
        .expect("hardware support")
        .hardware_requirements = configuration.hardware_support[0].hardware_requirements;
    local.resolved_engine_state = Some(selection.state);
    local.input_capabilities = Some(selection.input_capabilities);
    let mut schema = release().parameter_schema.expect("fixture schema");
    schema.parameters.retain(|parameter| {
        !configuration
            .excluded_engine_parameter_ids
            .contains(&parameter.parameter_id)
    });
    let mut values = parameter_values(PROFILE_PARAMETERS);
    values.values.extend(
        parameter_values([(
            EXPERT_HOST_MEMORY_MIB_PARAMETER_ID,
            PACK_EXPERT_HOST_MEMORY_MIB,
        )])
        .values,
    );
    values.values.retain(|value| {
        schema
            .parameters
            .iter()
            .any(|parameter| parameter.parameter_id == value.parameter_id)
    });
    local.engine_parameter_schema = Some(schema);
    local.engine_parameter_values = Some(values);
    local.resolved_options = option_values
        .iter()
        .map(|values| ResolvedModelOption {
            values: Some(values.clone()),
        })
        .collect();
    local.desired_launch_plan = None;
    refresh_launch_plan(local);
    snapshot
}

/// Returns an accepted snapshot of [`inkling_options_declaration`] serving `inkling-2-mini` from the
/// binding `binding_id`, with vision and DFlash as given and the default KV cache precision.
pub(crate) fn inkling_model_snapshot(
    binding_id: &str,
    vision: bool,
    dflash: bool,
) -> ModelDeploymentSnapshot {
    let (model, mut configuration) = inkling_options_declaration();
    configuration
        .artifact_bindings
        .sort_by_key(|binding| binding.binding_id != binding_id);
    assert_eq!(configuration.artifact_bindings[0].binding_id, binding_id);
    let values = configuration
        .options
        .iter()
        .map(|option| {
            let mut values = option.default_values.clone().expect("fixture defaults");
            match option.option_id.as_str() {
                "vision" => values.values[0].value = Some(boolean(vision)),
                "dflash" => values.values[0].value = Some(boolean(dflash)),
                _ => {}
            }
            values
        })
        .collect::<Vec<_>>();
    local_model_snapshot_with_options("inkling-2-mini", &model, &configuration, &values)
}

/// Returns [`local_model_snapshot`] from [`release_with_api_key`], with `api_key` as the value of
/// its secret.
pub(crate) fn local_model_snapshot_with_api_key(
    model_id: &str,
    api_key: &str,
) -> ModelDeploymentSnapshot {
    let mut snapshot = local_model_snapshot(model_id);
    let Some(model_deployment_snapshot::Source::Local(local)) = snapshot.source.as_mut() else {
        panic!("local fixture snapshot");
    };
    // The single-GGUF configuration keeps every parameter of the release but the expert host
    // memory.
    let mut schema = release_with_api_key()
        .parameter_schema
        .expect("fixture schema");
    schema
        .parameters
        .retain(|parameter| parameter.parameter_id != EXPERT_HOST_MEMORY_MIB_PARAMETER_ID);
    local.engine_parameter_schema = Some(schema);
    local
        .engine_parameter_values
        .as_mut()
        .expect("engine parameter values")
        .values
        .push(ParameterValue {
            parameter_id: API_KEY_PARAMETER_ID.to_owned(),
            value: Some(parameter_value::Value::String(api_key.to_owned())),
        });
    refresh_launch_plan(local);
    snapshot
}

/// Recomputes the canonical launch plan after a test edits a Strata snapshot.
pub(crate) fn refresh_launch_plan(local: &mut ResolvedLocalModelDeploymentSnapshot) {
    local.desired_launch_plan =
        Some(crate::model::engine::strata::translate(local).expect("Strata fixture plan"));
}

/// Returns Strata engine parameter values for the given pairs.
pub(crate) fn parameter_values<const N: usize>(values: [(&str, u64); N]) -> ParameterValues {
    ParameterValues {
        values: values
            .into_iter()
            .map(|(parameter_id, value)| ParameterValue {
                parameter_id: parameter_id.to_owned(),
                value: Some(parameter_value::Value::UnsignedInteger(value)),
            })
            .collect(),
    }
}

/// Returns a Strata engine release with the shared context parameters, their engine defaults and
/// Strata's own bounds, the expert cap, and the deployment's data folder.
pub(crate) fn release() -> EngineRelease {
    EngineRelease {
        engine_release_id: "fixture-strata".to_owned(),
        engine_kind: EngineKind::Strata as i32,
        parameter_schema: Some(EngineParameterSchema {
            parameters: [
                (
                    TOTAL_CONTEXT_PARAMETER_ID,
                    "Total context",
                    512,
                    None,
                    "tokens",
                    None,
                ),
                (
                    CONTEXT_PER_REQUEST_PARAMETER_ID,
                    "Context per request",
                    512,
                    Some(2_147_483_639),
                    "tokens",
                    Some(32_768),
                ),
                (
                    PARALLEL_REQUESTS_PARAMETER_ID,
                    "Parallel requests",
                    1,
                    Some(8),
                    "requests",
                    Some(1),
                ),
                (
                    EXPERT_VRAM_MIB_PARAMETER_ID,
                    "Expert accelerator memory",
                    1,
                    None,
                    "MiB",
                    None,
                ),
                (
                    EXPERT_HOST_MEMORY_MIB_PARAMETER_ID,
                    "Expert host memory",
                    0,
                    None,
                    "MiB",
                    None,
                ),
            ]
            .into_iter()
            .map(
                |(parameter_id, display_name, minimum, maximum, unit, default_value)| {
                    ParameterDefinition {
                        summary: "Summary.".into(),
                        parameter_id: parameter_id.to_owned(),
                        display_name: display_name.to_owned(),
                        parameter_type: Some(parameter_definition::ParameterType::UnsignedInteger(
                            UnsignedIntegerParameterSchema {
                                minimum,
                                maximum,
                                unit: unit.to_owned(),
                                default_value,
                                memory_pool: None,
                            },
                        )),
                        visibility: match parameter_id {
                            "total-context" | "context-per-request" | "parallel-requests" => {
                                ParameterVisibility::Basic
                            }
                            _ => ParameterVisibility::Advanced,
                        } as i32,
                        description: parameter_id.to_owned(),
                        enabled_by_parameter_id: None,
                        group_id: None,
                    }
                },
            )
            .collect(),
            parameter_groups: Vec::new(),
            context_behavior: Some(dotcore_proto::dotcore::catalog::v1::ContextBehavior {
                pool: Some(
                    dotcore_proto::dotcore::catalog::v1::context_behavior::Pool::RequestShares(
                        dotcore_proto::dotcore::catalog::v1::RequestShareContextPool {},
                    ),
                ),
            }),
            engine_sized_parameter_ids: vec![
                "expert-vram-mib".to_owned(),
                "expert-host-memory-mib".to_owned(),
            ],
        }),
        storage_bindings: vec![StorageBinding {
            binding_name: "data".to_owned(),
            display_name: String::new(),
            description: String::new(),
            mount_path: "/data".to_owned(),
            kind: StorageKind::Cache as i32,
            placements: vec![StoragePlacement::Deployment as i32],
            environment: Vec::new(),
        }],
        artifacts: vec![dotcore_domain::test_support::oci::engine_artifact(
            "linux-amd64-cuda",
            Some("registry.dotcore.test"),
            "strata",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "linux",
            "amd64",
            "nvidia",
        )],
        ..Default::default()
    }
}

/// Returns [`release`] with the secret [`API_KEY_PARAMETER_ID`] added after its other parameters.
pub(crate) fn release_with_api_key() -> EngineRelease {
    let mut release = release();
    release
        .parameter_schema
        .as_mut()
        .expect("schema")
        .parameters
        .push(ParameterDefinition {
            summary: "Summary.".into(),
            parameter_id: API_KEY_PARAMETER_ID.to_owned(),
            display_name: "API key".to_owned(),
            parameter_type: Some(parameter_definition::ParameterType::Secret(
                SecretParameterSchema {
                    generated_length: API_KEY_GENERATED_LENGTH,
                    minimum_length: 16,
                    maximum_length: None,
                },
            )),
            visibility: ParameterVisibility::Advanced as i32,
            description: API_KEY_PARAMETER_ID.to_owned(),
            enabled_by_parameter_id: None,
            group_id: None,
        });
    release
}

/// Returns [`CATALOG_ENGINE`] with the secret [`API_KEY_PARAMETER_ID`] of
/// [`release_with_api_key`].
pub(crate) fn catalog_engine_with_api_key() -> String {
    CATALOG_ENGINE.replace(
        "storageBindings:\n",
        "    - { parameterId: \"api-key\", displayName: \"API key\", summary: \"Summary.\", visibility: \"PARAMETER_VISIBILITY_ADVANCED\", description: \"api-key\", secret: { generatedLength: 32, minimumLength: 16 } }\nstorageBindings:\n",
    )
}

/// Loads the given engine and model declarations with the shared hardware classes.
pub(crate) fn load_catalog(engine: &str, model: &str) -> anyhow::Result<dotcore_catalog::Catalog> {
    load_catalog_files(&[
        ("engines/strata.yaml", engine),
        ("models/strata-model.yaml", model),
    ])
}

/// Loads the declarations at their paths, each release not on a declared line on its own.
fn load_catalog_files(files: &[(&str, &str)]) -> anyhow::Result<dotcore_catalog::Catalog> {
    let root = tempfile::tempdir().expect("Catalog root");
    for (path, content) in files {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("directory")).expect("directory");
        std::fs::write(path, content).expect("declaration");
    }
    dotcore_catalog::test_support::write_hardware_classes(root.path());
    dotcore_catalog::test_support::write_single_release_lines(root.path());

    dotcore_catalog::Catalog::load_with_policy(
        root.path(),
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .map_err(anyhow::Error::new)
}

/// Returns a model with a single GGUF, a split GGUF set, a ready-made pack, an Inkling pack, an
/// Inkling GGUF, a draft layer and an Inkling tokenizer, and no options.
pub(crate) fn model() -> Model {
    Model {
        model_id: "fixture-strata-model".to_owned(),
        artifacts: vec![
            ModelArtifact {
                artifact_id: "fixture-strata-artifact".to_owned(),
                weight_quantization: "Q4_K_XL".to_owned(),
                source: Some(HuggingFaceArtifactSource {
                    repository: "dotcore/fixture-strata".to_owned(),
                    revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                    content: Some(hugging_face_artifact_source::Content::File(
                        HuggingFaceFileArtifact {
                            path: "fixture-Q4_K_XL.gguf".to_owned(),
                            provenance_digest:
                                "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82"
                                    .to_owned(),
                        },
                    )),
                }),
            },
            ModelArtifact {
                artifact_id: "fixture-split-gguf".to_owned(),
                weight_quantization: "IQ2_XS".to_owned(),
                source: Some(snapshot_source([
                    "IQ2_XS/fixture-IQ2_XS-00001-of-00002.gguf",
                    "IQ2_XS/fixture-IQ2_XS-00002-of-00002.gguf",
                ])),
            },
            ModelArtifact {
                artifact_id: "fixture-ready-pack".to_owned(),
                weight_quantization: "NVFP4".to_owned(),
                source: Some(snapshot_source([
                    "pack/dense.bin",
                    "pack/experts.bin",
                    "pack/index.txt",
                    "pack/native_experts.txt",
                    "pack/tokenizer/vocab.json",
                    "dense.gguf",
                    "lookup-table.gguf",
                    "token-embedding.gguf",
                ])),
            },
            ModelArtifact {
                artifact_id: "fixture-inkling-pack".to_owned(),
                weight_quantization: "SQ-10".to_owned(),
                source: Some(snapshot_source(["SQ-10.strata", "config.json"])),
            },
            ModelArtifact {
                artifact_id: "fixture-inkling-gguf".to_owned(),
                weight_quantization: "IQ3_S".to_owned(),
                source: Some(snapshot_source(["IQ3_S/Inkling-IQ3_S.gguf"])),
            },
        ],
        auxiliary_artifacts: vec![
            ModelAuxiliaryArtifact {
                auxiliary_artifact_id: DRAFT_LAYER_ARTIFACT_ID.to_owned(),
                source: Some(snapshot_source([
                    "mtp/dense.bin",
                    "mtp/dense.txt",
                    "mtp/experts.bin",
                ])),
            },
            ModelAuxiliaryArtifact {
                auxiliary_artifact_id: INKLING_TOKENIZER_ARTIFACT_ID.to_owned(),
                source: Some(snapshot_source(["chat_template.jinja", "tokenizer.json"])),
            },
        ],
        ..Default::default()
    }
}

/// Returns a valid text-only Strata configuration for [`model`] and [`release`].
pub(crate) fn configuration() -> ModelEngineConfiguration {
    ModelEngineConfiguration {
        configuration_id: "strata-nvidia".to_owned(),
        artifact_bindings: vec![ModelArtifactBinding {
            binding_id: "fixture-strata-artifact".to_owned(),
            model_artifact_id: "fixture-strata-artifact".to_owned(),
            auxiliary_artifact_ids: Vec::new(),
        }],
        hardware_support: vec![HardwareSupport {
            hardware_class_id: "nvidia".to_owned(),
            hardware_requirements: Some(HardwareRequirements {
                minimum_memory_bytes_per_device: 32_000_000_000,
                minimum_system_memory_bytes: 64_000_000_000,
            }),
        }],
        engine_configuration: Some(EngineModelConfiguration {
            engine_kind: EngineKind::Strata as i32,
            configuration: Some(Configuration::Strata(StrataModelConfiguration {
                fixed_settings: Some(StrataFixedModelSettings {
                    engine_path: Some(EnginePath::MainEngine(StrataMainEngine {
                        expert_vram_mib_parameter_id: EXPERT_VRAM_MIB_PARAMETER_ID.to_owned(),
                        expert_host_memory_mib_parameter_id: String::new(),
                        architecture: "qwen35moe".to_owned(),
                        mtp_draft_tokens: 2,
                        model_files: Some(ModelFiles::SingleGguf(StrataSingleGguf {})),
                    })),
                }),
                option_realizations: Vec::new(),
            })),
        }),
        execution_capabilities: Some(ModelExecutionCapabilities {
            supported_parallel_shapes: vec![ModelParallelShape::One as i32],
        }),
        request_kinds: vec![InferenceRequestKind::Chat as i32],
        input_capabilities: Some(ModelInputCapabilities {
            supported_modalities: vec![ModelInputModality::Text as i32],
            image_input_capacity: None,
        }),
        excluded_engine_parameter_ids: vec![EXPERT_HOST_MEMORY_MIB_PARAMETER_ID.to_owned()],
        ..Default::default()
    }
}

/// Returns a valid Strata configuration that packs the fixture's split GGUF set and drafts with
/// its draft layer.
pub(crate) fn split_gguf_configuration() -> ModelEngineConfiguration {
    pack_configuration(
        "fixture-split-gguf",
        ModelFiles::SplitGguf(StrataSplitGguf {
            draft_layer_auxiliary_artifact_id: DRAFT_LAYER_ARTIFACT_ID.to_owned(),
        }),
    )
}

/// Returns a valid Strata configuration that runs the fixture's ready-made pack and drafts with
/// its draft layer.
pub(crate) fn ready_pack_configuration() -> ModelEngineConfiguration {
    pack_configuration(
        "fixture-ready-pack",
        ModelFiles::ReadyPack(StrataReadyPack {
            draft_layer_auxiliary_artifact_id: DRAFT_LAYER_ARTIFACT_ID.to_owned(),
            pack_path: "pack".to_owned(),
            dense_gguf_path: "dense.gguf".to_owned(),
            lookup_table_gguf_path: "lookup-table.gguf".to_owned(),
            token_embedding_gguf_path: "token-embedding.gguf".to_owned(),
        }),
    )
}

/// Returns a valid Strata configuration that runs the fixture's Inkling pack, its first binding, or
/// its Inkling GGUF on Strata's Inkling engine, which takes neither expert parameter. Both bindings
/// select the Inkling tokenizer.
pub(crate) fn inkling_configuration() -> ModelEngineConfiguration {
    let mut configuration = configuration();
    configuration.configuration_id = "strata-fixture-inkling".to_owned();
    configuration.excluded_engine_parameter_ids = vec![
        EXPERT_VRAM_MIB_PARAMETER_ID.to_owned(),
        EXPERT_HOST_MEMORY_MIB_PARAMETER_ID.to_owned(),
    ];
    configuration.artifact_bindings = ["fixture-inkling-pack", "fixture-inkling-gguf"]
        .map(|artifact_id| ModelArtifactBinding {
            binding_id: artifact_id.to_owned(),
            model_artifact_id: artifact_id.to_owned(),
            auxiliary_artifact_ids: vec![INKLING_TOKENIZER_ARTIFACT_ID.to_owned()],
        })
        .to_vec();
    configuration.engine_configuration = Some(EngineModelConfiguration {
        engine_kind: EngineKind::Strata as i32,
        configuration: Some(Configuration::Strata(StrataModelConfiguration {
            fixed_settings: Some(StrataFixedModelSettings {
                engine_path: Some(EnginePath::InklingEngine(StrataInklingEngine {
                    tokenizer_auxiliary_artifact_id: INKLING_TOKENIZER_ARTIFACT_ID.to_owned(),
                })),
            }),
            option_realizations: Vec::new(),
        })),
    });
    configuration
}

/// Vision file of the fixture's Inkling model, a single-file auxiliary artifact.
pub(crate) const VISION_ARTIFACT_ID: &str = "fixture-vision";

/// DFlash drafter file of the fixture's Inkling model, a single-file auxiliary artifact.
pub(crate) const DFLASH_ARTIFACT_ID: &str = "fixture-dflash";

/// Returns [`model`] and [`inkling_configuration`] with a vision option, off by default, that loads
/// [`VISION_ARTIFACT_ID`], a KV cache precision option offering `fp16` and `fp8`, `fp16` by
/// default, and a DFlash switch, on by default, that loads [`DFLASH_ARTIFACT_ID`].
pub(crate) fn inkling_options_declaration() -> (Model, ModelEngineConfiguration) {
    let mut model = model();
    model.options = vec![
        ModelOption {
            option_id: "vision".to_owned(),
            display_name: "Vision".to_owned(),
            description: "Fixture option.".to_owned(),
            summary: "Summary.".to_owned(),
            visibility: ParameterVisibility::Basic as i32,
            kind: Some(model_option::Kind::Vision(VisionModelOption {})),
        },
        ModelOption {
            option_id: "kv-cache".to_owned(),
            display_name: "KV cache precision".to_owned(),
            description: "Fixture option.".to_owned(),
            summary: "Summary.".to_owned(),
            visibility: ParameterVisibility::Advanced as i32,
            kind: Some(model_option::Kind::KvCachePrecision(
                KvCachePrecisionModelOption {},
            )),
        },
        ModelOption {
            option_id: "dflash".to_owned(),
            display_name: "DFlash".to_owned(),
            description: "Fixture option.".to_owned(),
            summary: "Summary.".to_owned(),
            visibility: ParameterVisibility::Advanced as i32,
            kind: Some(model_option::Kind::SpeculativeDecoding(
                SpeculativeDecodingModelOption {
                    method: SpeculativeDecodingMethod::Dflash as i32,
                },
            )),
        },
    ];
    model.auxiliary_artifacts.extend(
        [
            (VISION_ARTIFACT_ID, "Vision.strata"),
            (DFLASH_ARTIFACT_ID, "DFlash2.safetensors"),
        ]
        .map(|(auxiliary_artifact_id, path)| ModelAuxiliaryArtifact {
            auxiliary_artifact_id: auxiliary_artifact_id.to_owned(),
            source: Some(file_source(path)),
        }),
    );

    let mut configuration = inkling_configuration();
    configuration.options = vec![
        configuration_option("vision", "enabled", boolean_type(), boolean(false)),
        configuration_option(
            "kv-cache",
            KV_CACHE_PRECISION_PARAMETER_ID,
            model_option_parameter_definition::ParameterType::StringEnum(
                StringEnumModelOptionParameterSchema {
                    values: vec!["fp16".to_owned(), "fp8".to_owned()],
                },
            ),
            model_option_parameter_value::Value::String("fp16".to_owned()),
        ),
        configuration_option(
            "dflash",
            SPECULATIVE_ENABLED_PARAMETER_ID,
            boolean_type(),
            boolean(true),
        ),
    ];
    let Some(Configuration::Strata(payload)) = configuration
        .engine_configuration
        .as_mut()
        .and_then(|wrapper| wrapper.configuration.as_mut())
    else {
        unreachable!("the Inkling configuration has a Strata payload");
    };
    payload.option_realizations = vec![
        StrataOptionRealization {
            option_id: "vision".to_owned(),
            realization: Some(Realization::Vision(StrataVisionOptionRealization {
                enabled_parameter_id: "enabled".to_owned(),
                auxiliary_artifact_id: VISION_ARTIFACT_ID.to_owned(),
            })),
        },
        StrataOptionRealization {
            option_id: "kv-cache".to_owned(),
            realization: Some(Realization::KvCachePrecision(
                StrataKvCachePrecisionOptionRealization {},
            )),
        },
        StrataOptionRealization {
            option_id: "dflash".to_owned(),
            realization: Some(Realization::Dflash(StrataDflashOptionRealization {
                auxiliary_artifact_id: DFLASH_ARTIFACT_ID.to_owned(),
            })),
        },
    ];
    configuration.input_capabilities = Some(ModelInputCapabilities {
        supported_modalities: vec![
            ModelInputModality::Text as i32,
            ModelInputModality::Image as i32,
        ],
        image_input_capacity: Some(ModelImageInputCapacity {
            maximum_image_count: 2,
            maximum_width: 1024,
            maximum_height: 1024,
            ..Default::default()
        }),
    });
    (model, configuration)
}

/// Returns [`configuration`] binding `artifact_id` with the draft layer, for the pack path.
fn pack_configuration(artifact_id: &str, model_files: ModelFiles) -> ModelEngineConfiguration {
    let mut configuration = configuration();
    configuration.configuration_id = format!("strata-{artifact_id}");
    configuration.excluded_engine_parameter_ids = Vec::new();
    configuration.artifact_bindings = vec![ModelArtifactBinding {
        binding_id: artifact_id.to_owned(),
        model_artifact_id: artifact_id.to_owned(),
        auxiliary_artifact_ids: vec![DRAFT_LAYER_ARTIFACT_ID.to_owned()],
    }];
    configuration.engine_configuration = Some(EngineModelConfiguration {
        engine_kind: EngineKind::Strata as i32,
        configuration: Some(Configuration::Strata(StrataModelConfiguration {
            fixed_settings: Some(StrataFixedModelSettings {
                engine_path: Some(EnginePath::MainEngine(StrataMainEngine {
                    expert_vram_mib_parameter_id: EXPERT_VRAM_MIB_PARAMETER_ID.to_owned(),
                    expert_host_memory_mib_parameter_id: EXPERT_HOST_MEMORY_MIB_PARAMETER_ID
                        .to_owned(),
                    architecture: "qwen4exp".to_owned(),
                    mtp_draft_tokens: 4,
                    model_files: Some(model_files),
                })),
            }),
            option_realizations: Vec::new(),
        })),
    });
    configuration
}

/// Returns a configuration option with one parameter and its default value.
fn configuration_option(
    option_id: &str,
    parameter_id: &str,
    parameter_type: model_option_parameter_definition::ParameterType,
    default: model_option_parameter_value::Value,
) -> ModelConfigurationOption {
    ModelConfigurationOption {
        option_id: option_id.to_owned(),
        parameters: vec![ModelOptionParameterDefinition {
            parameter_id: parameter_id.to_owned(),
            display_name: parameter_id.to_owned(),
            parameter_type: Some(parameter_type),
        }],
        default_values: Some(ModelOptionValues {
            option_id: option_id.to_owned(),
            values: vec![ModelOptionParameterValue {
                parameter_id: parameter_id.to_owned(),
                value: Some(default),
            }],
        }),
        ..Default::default()
    }
}

fn boolean_type() -> model_option_parameter_definition::ParameterType {
    model_option_parameter_definition::ParameterType::Boolean(BooleanModelOptionParameterSchema {})
}

fn boolean(value: bool) -> model_option_parameter_value::Value {
    model_option_parameter_value::Value::Boolean(value)
}

/// Returns a pinned single-file source of `path`.
fn file_source(path: &str) -> HuggingFaceArtifactSource {
    HuggingFaceArtifactSource {
        repository: "dotcore/fixture-strata".to_owned(),
        revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        content: Some(hugging_face_artifact_source::Content::File(
            HuggingFaceFileArtifact {
                path: path.to_owned(),
                provenance_digest:
                    "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82".to_owned(),
            },
        )),
    }
}

/// Returns a pinned snapshot source of `paths`.
fn snapshot_source<const N: usize>(paths: [&str; N]) -> HuggingFaceArtifactSource {
    HuggingFaceArtifactSource {
        repository: "dotcore/fixture-strata".to_owned(),
        revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        content: Some(hugging_face_artifact_source::Content::Snapshot(
            HuggingFaceSnapshotArtifact {
                files: paths
                    .into_iter()
                    .map(|path| HuggingFaceSnapshotFile {
                        path: path.to_owned(),
                        provenance_digest:
                            "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82"
                                .to_owned(),
                    })
                    .collect(),
            },
        )),
    }
}

/// The catalog declaration of [`release`], for tests that load a catalog.
pub(crate) const CATALOG_ENGINE: &str = r#"
engineReleaseId: "fixture-strata"
engineKind: "ENGINE_KIND_STRATA"
version: "1"
releasedOn: "2026-11-01"
parameterSchema:
  engineSizedParameterIds: ["expert-vram-mib", "expert-host-memory-mib"]
  contextBehavior:
    requestShares: {}
  parameters:
    - { parameterId: "total-context", displayName: "Total context", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", description: "total-context", unsignedInteger: { minimum: "512", unit: "tokens" } }
    - { parameterId: "context-per-request", displayName: "Context per request", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", description: "context-per-request", unsignedInteger: { minimum: "512", maximum: "2147483639", unit: "tokens", defaultValue: "32768" } }
    - { parameterId: "parallel-requests", displayName: "Parallel requests", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", description: "parallel-requests", unsignedInteger: { minimum: "1", maximum: "8", unit: "requests", defaultValue: "1" } }
    - { parameterId: "expert-vram-mib", displayName: "Expert accelerator memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_ADVANCED", description: "expert-vram-mib", unsignedInteger: { minimum: "1", unit: "MiB" } }
    - { parameterId: "expert-host-memory-mib", displayName: "Expert host memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_ADVANCED", description: "expert-host-memory-mib", unsignedInteger: { minimum: "0", unit: "MiB" } }
storageBindings:
  - { bindingName: "data", mountPath: "/data", kind: "STORAGE_KIND_CACHE", placements: ["STORAGE_PLACEMENT_DEPLOYMENT"] }
artifacts:
  - artifactId: "linux-amd64-cuda"
    oci:
      repository: { registry: { host: "registry.dotcore.test" }, name: "strata" }
      digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - platform: { operatingSystem: "linux", architecture: "amd64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
"#;

/// The catalog declaration of a profile-shaped model for [`CATALOG_ENGINE`]: profile `strata-q4`,
/// whose sizing derives the expert cap.
pub(crate) const CATALOG_MODEL: &str = r#"
modelId: "fixture-strata-model"
displayName: "Fixture Strata model"
version: "1"
maximumContextTokens: 262144
artifacts:
  - artifactId: "fixture-strata-artifact"
    weightQuantization: "Q4_K_XL"
    source:
      repository: "dotcore/fixture-strata"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file:
        path: "fixture-Q4_K_XL.gguf"
        provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82"
configurations:
  - configurationId: "strata-nvidia"
    excludedEngineParameterIds: ["expert-host-memory-mib"]
    engineLineId: "fixture-strata"
    artifactBindings: [{ bindingId: "fixture-strata-artifact", modelArtifactId: "fixture-strata-artifact" }]
    sizing:
      parameters: { baseBytes: 1000, bytesPerKvToken: 10, expertMib: 20000, expertVramMib: 8192 }
      derivedParameters:
        expert-vram-mib: "${expertVramMib}"
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + ${bytesPerKvToken} * ${total-context} + ${expert-vram-mib} * MiB"
        hostMemory:
          unit: bytes
          equation: "${expertMib} * MiB"
    hardwareSupport:
      - hardwareClassId: "nvidia"
        hardwareRequirements:
          minimumMemoryBytesPerDevice: "32000000000"
          minimumSystemMemoryBytes: "64000000000"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-strata"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "fixture-strata-artifact"
    engineConfiguration:
      engineKind: "ENGINE_KIND_STRATA"
      strata:
        fixedSettings:
          mainEngine:
            expertVramMibParameterId: "expert-vram-mib"
            architecture: "qwen35moe"
            mtpDraftTokens: 2
            singleGguf: {}
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
profiles:
  - profileId: "strata-q4"
    displayName: "Q4 Strata"
    description: "Runs the fixture through Strata."
    configurationIds: ["strata-nvidia"]
    defaultModelArtifactBindingId: "fixture-strata-artifact"
    engineParameterDefaults: {}
    "#;

/// Loads [`GLIMMER_CATALOG_MODEL`] with the Glimmer release, pinned on [`CATALOG_ENGINE`]'s line.
pub(crate) fn load_glimmer_catalog() -> dotcore_catalog::Catalog {
    let glimmer = CATALOG_ENGINE
        .replace("fixture-strata", "strata-0-2-41")
        .replace(
            "storageBindings:",
            r#"    - { parameterId: "prefill-chunk", displayName: "Prefill chunk", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_ADVANCED", description: "prefill-chunk", unsignedInteger: { minimum: "64", maximum: "4096", unit: "tokens", defaultValue: "4096" } }
storageBindings:"#,
        );
    load_catalog_files(&[
        ("engines/strata.yaml", CATALOG_ENGINE),
        ("engines/glimmer.yaml", &glimmer),
        (
            "engine-lines/strata.yaml",
            "engineLineId: \"fixture-strata\"\ndefault: \"fixture-strata\"\npinned: [\"strata-0-2-41\"]\n",
        ),
        ("models/glimmer.yaml", GLIMMER_CATALOG_MODEL),
    ])
    .expect("Glimmer catalog")
}

/// A sized model on Strata's Glimmer engine: profile `glimmer`, whose estimate is 1 GiB plus 10
/// bytes per token of the total context, and 5 GiB more with its vision option on.
const GLIMMER_CATALOG_MODEL: &str = r#"
modelId: "fixture-glimmer"
displayName: "Fixture Glimmer"
version: "1"
maximumContextTokens: 262144
options:
  - optionId: "vision"
    displayName: "Vision"
    summary: "Summary."
    description: "Fixture option."
    visibility: "PARAMETER_VISIBILITY_ADVANCED"
    vision: {}
artifacts:
  - artifactId: "fixture-glimmer-gguf"
    weightQuantization: "Q4_K"
    source:
      repository: "dotcore/fixture-glimmer"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file:
        path: "glimmer.gguf"
        provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82"
auxiliaryArtifacts:
  - auxiliaryArtifactId: "fixture-vision"
    source:
      repository: "dotcore/fixture-glimmer"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file:
        path: "vision.gguf"
        provenanceDigest: "7f332727f9a3f093dd452a39cc978e6757627e5dad1b0673aa4e75174f236dd6"
configurations:
  - configurationId: "strata-glimmer"
    engineLineId: "fixture-strata"
    pinnedEngineReleaseId: "strata-0-2-41"
    excludedEngineParameterIds: ["expert-vram-mib", "expert-host-memory-mib"]
    artifactBindings:
      - { bindingId: "fixture-glimmer-gguf", modelArtifactId: "fixture-glimmer-gguf" }
    sizing:
      parameters: { baseBytes: 1073741824, bytesPerToken: 10, visionBytes: 5368709120 }
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + ${bytesPerToken} * ${total-context} + if(${options.vision.enabled}, ${visionBytes}, 0)"
    hardwareSupport:
      - hardwareClassId: "nvidia"
        evidence: { level: FITTED, engineReleaseId: "strata-0-2-41", date: 2026-12-24 }
        bindingSizing: [{ bindingId: "fixture-glimmer-gguf" }]
    engineConfiguration:
      engineKind: "ENGINE_KIND_STRATA"
      strata:
        fixedSettings: { glimmerEngine: {} }
        optionRealizations:
          - optionId: "vision"
            vision: { enabledParameterId: "enabled", auxiliaryArtifactId: "fixture-vision" }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ["INFERENCE_REQUEST_KIND_CHAT"]
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT", "MODEL_INPUT_MODALITY_IMAGE"]
      imageInputCapacity:
        maximumImageCount: 1
        supportedMediaTypes: ["MODEL_IMAGE_MEDIA_TYPE_JPEG", "MODEL_IMAGE_MEDIA_TYPE_PNG"]
        maximumEncodedBytes: "20971520"
        maximumDecodedBytes: "67108864"
        maximumWidth: 8192
        maximumHeight: 8192
        maximumPixels: "16000000"
        fixedVisualTokens: 4096
        fixedDetail: "MODEL_IMAGE_DETAIL_AUTO"
    options:
      - optionId: "vision"
        parameters:
          - { parameterId: "enabled", displayName: "Enabled", boolean: {} }
        defaultValues:
          optionId: "vision"
          values: [{ parameterId: "enabled", boolean: false }]
profiles:
  - profileId: "glimmer"
    displayName: "Glimmer"
    description: "Runs the fixture on the Glimmer engine."
    configurationIds: ["strata-glimmer"]
    defaultModelArtifactBindingId: "fixture-glimmer-gguf"
    engineParameterDefaults: {}
"#;
