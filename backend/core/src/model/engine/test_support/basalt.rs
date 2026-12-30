//! In-code Basalt fixtures for backend unit tests, shaped like the Qwen4 35B-A3B Basalt profile.
//!
//! They provide a model whose snapshot holds one pack with vision, an MTP drafter and a DFlash 2
//! drafter inside it; a valid Basalt configuration realizing a vision option, a KV cache precision
//! option and both drafting options; a release with the shared context parameters and the expert
//! memory parameters it sizes itself; and an accepted
//! full GPU deployment snapshot on a dedicated GPU whose launch plan is the canonical plan for the
//! profile: a 65,536-token context per request for 4 parallel requests, vision off, `int8` KV cache
//! and no drafting.

use dotcore_catalog::{
    options::{
        KV_CACHE_PRECISION_PARAMETER_ID, SPECULATIVE_ENABLED_PARAMETER_ID,
        SPECULATIVE_TOKEN_COUNT_PARAMETER_ID,
    },
    shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        TOTAL_CONTEXT_PARAMETER_ID,
    },
};
use dotcore_proto::dotcore::{
    catalog::v1::{
        BooleanModelOptionParameterSchema, ContextAboveDerivedTotal, ContextBehavior,
        ContextHostCache, ContextPoolFull, EngineParameterSchema, EngineRelease,
        HardwareRequirements, HardwareSupport, HuggingFaceArtifactSource,
        HuggingFaceSnapshotArtifact, HuggingFaceSnapshotFile, InferenceRequestKind,
        KvCachePrecisionModelOption, MemoryPool, Model, ModelArtifact, ModelArtifactBinding,
        ModelConfigurationOption, ModelEngineConfiguration, ModelExecutionCapabilities,
        ModelImageInputCapacity, ModelInputCapabilities, ModelInputModality, ModelOption,
        ModelOptionParameterDefinition, ModelOptionParameterValue, ModelOptionValues,
        ModelParallelShape, ParameterDefinition, ParameterValue, ParameterValues,
        ParameterVisibility, SharedContextPool, SpeculativeDecodingMethod,
        SpeculativeDecodingModelOption, StorageBinding, StorageKind, StoragePlacement,
        StringEnumModelOptionParameterSchema, UnsignedIntegerModelOptionParameterSchema,
        UnsignedIntegerParameterSchema, VisionModelOption, context_behavior,
        hugging_face_artifact_source, model_option, model_option_parameter_definition,
        model_option_parameter_value, parameter_definition, parameter_value,
    },
    engine::{
        basalt::v1::{
            BasaltDraftingOptionRealization, BasaltFixedModelSettings,
            BasaltKvCachePrecisionOptionRealization, BasaltModelConfiguration,
            BasaltOptionRealization, BasaltVisionOptionRealization,
            basalt_option_realization::Realization,
        },
        v1::{
            EngineKind, EngineModelConfiguration, engine_model_configuration::Configuration,
            resolved_engine_model_state::State,
        },
    },
    model::v1::{
        ModelDeploymentSnapshot, ResolvedLocalModelDeploymentSnapshot, ResolvedModelOption,
        ResolvedSizing, model_deployment_snapshot,
    },
};

use crate::inference::memory_mode::MemoryMode;

/// Engine parameter of the host conversation cache.
pub(crate) const CONVERSATION_CACHE_PARAMETER_ID: &str = "conversation-cache-mib";

/// Path of the fixture's pack within its model artifact.
pub(crate) const PACK_PATH: &str = "Fixture-NVFP4.basalt";

/// Bytes one expert cache slot of the fixture's pack takes.
pub(crate) const EXPERT_SLOT_BYTES: u64 = 1_769_728;

/// Engine parameter of the expert cache's accelerator memory.
pub(crate) const EXPERT_VRAM_MIB_PARAMETER_ID: &str = "expert-vram-mib";

/// Engine parameter of the experts' host memory.
pub(crate) const EXPERT_HOST_MEMORY_MIB_PARAMETER_ID: &str = "expert-host-memory-mib";

/// How a fixture launch drafts, through the configuration's two drafting options.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Drafting {
    Off,
    Mtp(u64),
    Dflash,
}

/// Engine parameter values a full GPU snapshot resolves: a context per request for each parallel
/// request, no total context, which the engine sizes, and the conversation cache off.
const PROFILE_PARAMETERS: [(&str, u64); 3] = [
    (CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536),
    (PARALLEL_REQUESTS_PARAMETER_ID, 4),
    (CONVERSATION_CACHE_PARAMETER_ID, 0),
];

/// Returns an accepted full GPU snapshot on a dedicated GPU for the profile values and option
/// defaults, serving `model_id`.
pub(crate) fn local_model_snapshot(model_id: &str) -> ModelDeploymentSnapshot {
    let configuration = configuration();
    local_model_snapshot_with(
        model_id,
        &option_values(&configuration, false, "int8", Drafting::Off),
    )
}

/// Returns [`local_model_snapshot`] with `option_values` resolved.
pub(crate) fn local_model_snapshot_with(
    model_id: &str,
    option_values: &[ModelOptionValues],
) -> ModelDeploymentSnapshot {
    let model = model();
    let configuration = configuration();
    let binding = &configuration.artifact_bindings[0];
    let selection =
        crate::model::engine::basalt::realize_model(&model, &configuration, binding, option_values)
            .expect("Basalt fixture realization");

    let mut snapshot = super::local_model_snapshot(model_id);
    let Some(model_deployment_snapshot::Source::Local(local)) = snapshot.source.as_mut() else {
        panic!("local fixture snapshot");
    };
    let engine = local.engine_artifact.as_mut().expect("engine artifact");
    engine.engine_release_id = "fixture-basalt".to_owned();
    engine.engine_kind = EngineKind::Basalt as i32;
    local.model_artifact = model.artifacts.first().cloned();
    local.resolved_engine_state = Some(selection.state);
    local.input_capabilities = Some(selection.input_capabilities);
    local.engine_parameter_schema = release().parameter_schema;
    local.engine_parameter_values = Some(parameter_values(PROFILE_PARAMETERS));
    local.resolved_options = option_values
        .iter()
        .map(|values| ResolvedModelOption {
            values: Some(values.clone()),
        })
        .collect();
    local.memory_mode = Some(MemoryMode::FullGpu.to_proto());
    local.sizing = Some(ResolvedSizing {
        whole_pool_claim: true,
        claim_while_running: true,
        ..Default::default()
    });
    local.desired_launch_plan = None;
    refresh_launch_plan(local);
    snapshot
}

/// A routed pack whose slots share memory without a reported pool capacity.
pub(crate) fn mistral5_snapshot(
    vision: bool,
    precision: &str,
    drafting: Drafting,
) -> ResolvedLocalModelDeploymentSnapshot {
    let configuration = configuration();
    let fixture = local_model_snapshot_with(
        "fixture",
        &option_values(&configuration, vision, "int8", drafting),
    );
    let Some(model_deployment_snapshot::Source::Local(mut local)) = fixture.source else {
        panic!("local fixture");
    };
    local.engine_artifact.as_mut().unwrap().engine_release_id = "basalt-0-12-0".to_owned();
    let Some(State::Basalt(state)) = local.resolved_engine_state.as_mut().unwrap().state.as_mut()
    else {
        panic!("Basalt state");
    };
    state.fixed_settings = Some(BasaltFixedModelSettings {
        pack_path: PACK_PATH.to_owned(),
        mistral5_pack: true,
        expert_slot_bytes: 3_342_336,
        expert_slot_count: 14_848,
        ..Default::default()
    });
    let keep = |id: &str| id != "dflash" || matches!(drafting, Drafting::Dflash);
    state
        .option_realizations
        .retain(|option| keep(&option.option_id));
    local.resolved_options = option_values(&configuration, vision, precision, drafting)
        .into_iter()
        .filter(|option| keep(&option.option_id))
        .map(|values| ResolvedModelOption {
            values: Some(values),
        })
        .collect();
    local.desired_launch_plan = None;
    local
}

/// Recomputes the canonical launch plan after a test edits a Basalt snapshot.
pub(crate) fn refresh_launch_plan(local: &mut ResolvedLocalModelDeploymentSnapshot) {
    local.desired_launch_plan =
        Some(crate::model::engine::basalt::translate(local).expect("Basalt fixture plan"));
}

/// Returns resolved values of every [`configuration`] option: vision on or off, the KV cache
/// `precision`, and the drafting options as `drafting` says.
pub(crate) fn option_values(
    configuration: &ModelEngineConfiguration,
    vision: bool,
    precision: &str,
    drafting: Drafting,
) -> Vec<ModelOptionValues> {
    configuration
        .options
        .iter()
        .map(|option| {
            let mut values = option.default_values.clone().expect("fixture defaults");
            values.values[0].value = Some(match option.option_id.as_str() {
                "vision" => boolean(vision),
                "kv-cache" => model_option_parameter_value::Value::String(precision.to_owned()),
                "mtp" => model_option_parameter_value::Value::UnsignedInteger(match drafting {
                    Drafting::Mtp(count) => count,
                    Drafting::Off | Drafting::Dflash => 0,
                }),
                "dflash" => boolean(matches!(drafting, Drafting::Dflash)),
                other => panic!("unknown fixture option {other:?}"),
            });
            values
        })
        .collect()
}

/// Returns Basalt engine parameter values for the given pairs.
pub(crate) fn parameter_values<'a>(
    values: impl IntoIterator<Item = (&'a str, u64)>,
) -> ParameterValues {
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

/// Returns a Basalt engine release with the shared context parameters, their engine defaults and
/// Basalt's own bounds, the expert memory parameters it sizes itself, one shared context pool, and
/// the deployment's data folder.
pub(crate) fn release() -> EngineRelease {
    EngineRelease {
        engine_release_id: "fixture-basalt".to_owned(),
        engine_kind: EngineKind::Basalt as i32,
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
                    Some(8_192),
                ),
                (
                    PARALLEL_REQUESTS_PARAMETER_ID,
                    "Parallel requests",
                    1,
                    Some(64),
                    "requests",
                    Some(4),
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
                        visibility: ParameterVisibility::Basic as i32,
                        description: parameter_id.to_owned(),
                        enabled_by_parameter_id: None,
                        group_id: None,
                    }
                },
            )
            .chain(
                [
                    (
                        CONVERSATION_CACHE_PARAMETER_ID,
                        0,
                        Some(8_796_093_022_207),
                        Some(0),
                        MemoryPool::Host,
                    ),
                    (
                        EXPERT_VRAM_MIB_PARAMETER_ID,
                        1,
                        None,
                        None,
                        MemoryPool::Accelerator,
                    ),
                    (
                        EXPERT_HOST_MEMORY_MIB_PARAMETER_ID,
                        1,
                        Some(17_592_186_043_392),
                        None,
                        MemoryPool::Host,
                    ),
                ]
                .into_iter()
                .map(
                    |(parameter_id, minimum, maximum, default_value, memory_pool)| {
                        ParameterDefinition {
                            summary: "Summary.".into(),
                            parameter_id: parameter_id.to_owned(),
                            display_name: parameter_id.to_owned(),
                            parameter_type: Some(
                                parameter_definition::ParameterType::UnsignedInteger(
                                    UnsignedIntegerParameterSchema {
                                        minimum,
                                        maximum,
                                        unit: "MiB".to_owned(),
                                        default_value,
                                        memory_pool: Some(memory_pool as i32),
                                    },
                                ),
                            ),
                            visibility: ParameterVisibility::Advanced as i32,
                            description: parameter_id.to_owned(),
                            enabled_by_parameter_id: None,
                            group_id: None,
                        }
                    },
                ),
            )
            .collect(),
            parameter_groups: Vec::new(),
            context_behavior: Some(conversation_cache_context_behavior()),
            engine_sized_parameter_ids: vec![
                EXPERT_VRAM_MIB_PARAMETER_ID.to_owned(),
                EXPERT_HOST_MEMORY_MIB_PARAMETER_ID.to_owned(),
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
            "basalt",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "linux",
            "amd64",
            "nvidia",
        )],
        ..Default::default()
    }
}

/// Basalt's context behavior: one shared pool whose idle conversations the host cache keeps, and
/// whose full pool moves running requests to host memory.
fn conversation_cache_context_behavior() -> ContextBehavior {
    ContextBehavior {
        pool: Some(context_behavior::Pool::Shared(SharedContextPool {
            above_derived_total: ContextAboveDerivedTotal::KeepsPrefixes as i32,
            when_full: ContextPoolFull::RequestsSwapToHost as i32,
            host_cache: Some(ContextHostCache {
                parameter_id: CONVERSATION_CACHE_PARAMETER_ID.to_owned(),
                when_full: None,
            }),
        })),
    }
}

/// Returns a model whose snapshot holds the pack and a model card, with vision, KV cache precision,
/// MTP and DFlash options.
pub(crate) fn model() -> Model {
    let option = |option_id: &str, kind| ModelOption {
        option_id: option_id.to_owned(),
        display_name: option_id.to_owned(),
        description: "Fixture option.".to_owned(),
        summary: "Summary.".to_owned(),
        visibility: ParameterVisibility::Basic as i32,
        kind: Some(kind),
    };
    let speculative = |method: SpeculativeDecodingMethod| {
        model_option::Kind::SpeculativeDecoding(SpeculativeDecodingModelOption {
            method: method as i32,
        })
    };
    Model {
        model_id: "fixture-basalt-model".to_owned(),
        artifacts: vec![ModelArtifact {
            artifact_id: "fixture-basalt-pack".to_owned(),
            weight_quantization: "NVFP4".to_owned(),
            source: Some(HuggingFaceArtifactSource {
                repository: "dotcore/fixture-basalt".to_owned(),
                revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                content: Some(hugging_face_artifact_source::Content::Snapshot(
                    HuggingFaceSnapshotArtifact {
                        files: [PACK_PATH, "README.md"]
                            .map(|path| HuggingFaceSnapshotFile {
                                path: path.to_owned(),
                                provenance_digest:
                                    "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82"
                                        .to_owned(),
                            })
                            .to_vec(),
                    },
                )),
            }),
        }],
        options: vec![
            option("vision", model_option::Kind::Vision(VisionModelOption {})),
            option(
                "kv-cache",
                model_option::Kind::KvCachePrecision(KvCachePrecisionModelOption {}),
            ),
            option("mtp", speculative(SpeculativeDecodingMethod::Mtp)),
            option("dflash", speculative(SpeculativeDecodingMethod::Dflash)),
        ],
        ..Default::default()
    }
}

/// Returns a valid Basalt configuration for [`model`] and [`release`]: vision off, `int8` and
/// `fp16` KV cache with `int8` by default, MTP up to 7 draft tokens and DFlash, both off.
pub(crate) fn configuration() -> ModelEngineConfiguration {
    let realization = |option_id: &str, realization| BasaltOptionRealization {
        option_id: option_id.to_owned(),
        realization: Some(realization),
    };
    ModelEngineConfiguration {
        configuration_id: "basalt-nvidia".to_owned(),
        artifact_bindings: vec![ModelArtifactBinding {
            binding_id: "fixture-basalt-pack".to_owned(),
            model_artifact_id: "fixture-basalt-pack".to_owned(),
            auxiliary_artifact_ids: Vec::new(),
        }],
        hardware_support: vec![HardwareSupport {
            hardware_class_id: "nvidia".to_owned(),
            hardware_requirements: Some(HardwareRequirements {
                minimum_memory_bytes_per_device: 1,
                minimum_system_memory_bytes: 1,
            }),
        }],
        engine_configuration: Some(EngineModelConfiguration {
            engine_kind: EngineKind::Basalt as i32,
            configuration: Some(Configuration::Basalt(BasaltModelConfiguration {
                fixed_settings: Some(BasaltFixedModelSettings {
                    pack_path: PACK_PATH.to_owned(),
                    expert_slot_bytes: EXPERT_SLOT_BYTES,
                    expert_vram_mib_parameter_id: EXPERT_VRAM_MIB_PARAMETER_ID.to_owned(),
                    expert_host_memory_mib_parameter_id: EXPERT_HOST_MEMORY_MIB_PARAMETER_ID
                        .to_owned(),
                    expert_slot_count: 0,
                    dense_pack: false,
                    mistral5_pack: false,
                }),
                option_realizations: vec![
                    realization(
                        "vision",
                        Realization::Vision(BasaltVisionOptionRealization {
                            enabled_parameter_id: "enabled".to_owned(),
                        }),
                    ),
                    realization(
                        "kv-cache",
                        Realization::KvCachePrecision(BasaltKvCachePrecisionOptionRealization {}),
                    ),
                    realization(
                        "mtp",
                        Realization::Drafting(BasaltDraftingOptionRealization {}),
                    ),
                    realization(
                        "dflash",
                        Realization::Drafting(BasaltDraftingOptionRealization {}),
                    ),
                ],
            })),
        }),
        execution_capabilities: Some(ModelExecutionCapabilities {
            supported_parallel_shapes: vec![ModelParallelShape::One as i32],
        }),
        request_kinds: vec![InferenceRequestKind::Chat as i32],
        input_capabilities: Some(ModelInputCapabilities {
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
        }),
        options: vec![
            configuration_option("vision", "enabled", boolean_type(), boolean(false)),
            configuration_option(
                "kv-cache",
                KV_CACHE_PRECISION_PARAMETER_ID,
                model_option_parameter_definition::ParameterType::StringEnum(
                    StringEnumModelOptionParameterSchema {
                        values: vec!["int8".to_owned(), "fp16".to_owned()],
                    },
                ),
                model_option_parameter_value::Value::String("int8".to_owned()),
            ),
            configuration_option(
                "mtp",
                SPECULATIVE_TOKEN_COUNT_PARAMETER_ID,
                model_option_parameter_definition::ParameterType::UnsignedInteger(
                    UnsignedIntegerModelOptionParameterSchema {
                        minimum: 0,
                        maximum: 7,
                        unit: "tokens".to_owned(),
                    },
                ),
                model_option_parameter_value::Value::UnsignedInteger(0),
            ),
            configuration_option(
                "dflash",
                SPECULATIVE_ENABLED_PARAMETER_ID,
                boolean_type(),
                boolean(false),
            ),
        ],
        ..Default::default()
    }
}

/// Loads the synthetic Mistral 5 pack against one Basalt release.
/// It uses a fixed expert count rather than user-selected expert budgets.
pub(crate) fn mistral5_catalog(release_id: &str) -> anyhow::Result<dotcore_catalog::Catalog> {
    mistral5_catalog_with_sizing(release_id, "")
}

pub(crate) fn mistral5_catalog_with_sizing(
    release_id: &str,
    sizing: &str,
) -> anyhow::Result<dotcore_catalog::Catalog> {
    let engine = CATALOG_ENGINE.replace("fixture-basalt", release_id);
    let model = CATALOG_MODEL
        .replace("    engineConfiguration:", &format!("{sizing}    engineConfiguration:"))
        .replace(
            "engineLineId: \"fixture-basalt\"",
            &format!("engineLineId: \"{release_id}\""),
        )
        .replace(
            "    artifactBindings:",
            "    fullGpuDefaultContextTokensPerRequest: 262144\n    excludedEngineParameterIds: [expert-vram-mib, expert-host-memory-mib]\n    artifactBindings:",
        )
        .replace(
            "          expertVramMibParameterId: \"expert-vram-mib\"\n          expertHostMemoryMibParameterId: \"expert-host-memory-mib\"",
            "          mistral5Pack: true\n          expertSlotCount: \"14848\"",
        );
    let line = format!(
        r#"engineLineId: "{release_id}"
default: "{release_id}"
retired: ["basalt-previous"]
sameSizing:
  - release: "{release_id}"
    as: "basalt-previous"
    date: "2026-12-30"
"#
    );
    load_catalog_with_line(&engine, &model, Some(&line))
}

/// Loads the given engine and model declarations with the shared hardware classes.
pub(crate) fn load_catalog(engine: &str, model: &str) -> anyhow::Result<dotcore_catalog::Catalog> {
    load_catalog_with_line(engine, model, None)
}

fn load_catalog_with_line(
    engine: &str,
    model: &str,
    line: Option<&str>,
) -> anyhow::Result<dotcore_catalog::Catalog> {
    let root = tempfile::tempdir().expect("catalog root");
    for (path, content) in [
        ("engines/basalt.yaml", engine),
        ("models/basalt-model.yaml", model),
    ] {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("directory")).expect("directory");
        std::fs::write(path, content).expect("declaration");
    }
    dotcore_catalog::test_support::write_hardware_classes(root.path());
    if let Some(line) = line {
        let lines = root.path().join("engine-lines");
        std::fs::create_dir_all(&lines).expect("engine lines");
        std::fs::write(lines.join("basalt.yaml"), line).expect("engine line");
    }
    dotcore_catalog::test_support::write_single_release_lines(root.path());

    dotcore_catalog::Catalog::load_with_policy(
        root.path(),
        dotcore_catalog::OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .map_err(anyhow::Error::new)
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

/// The catalog declaration of [`release`], for tests that load a catalog.
pub(crate) const CATALOG_ENGINE: &str = r#"
engineReleaseId: "fixture-basalt"
engineKind: "ENGINE_KIND_BASALT"
version: "1"
releasedOn: "2026-11-01"
parameterSchema:
  contextBehavior:
    shared:
      aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_KEEPS_PREFIXES"
      whenFull: "CONTEXT_POOL_FULL_REQUESTS_SWAP_TO_HOST"
      hostCache: { parameterId: "conversation-cache-mib" }
  parameters:
    - { parameterId: "total-context", displayName: "Total context", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", description: "total-context", unsignedInteger: { minimum: "512", unit: "tokens" } }
    - { parameterId: "context-per-request", displayName: "Context per request", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", description: "context-per-request", unsignedInteger: { minimum: "8192", maximum: "2147483639", unit: "tokens", defaultValue: "32768" } }
    - { parameterId: "parallel-requests", displayName: "Parallel requests", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", description: "parallel-requests", unsignedInteger: { minimum: "1", maximum: "64", unit: "requests", defaultValue: "4" } }
    - { parameterId: "conversation-cache-mib", displayName: "Conversation cache", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_ADVANCED", description: "conversation-cache-mib", unsignedInteger: { minimum: "0", maximum: "8796093022207", unit: "MiB", defaultValue: "0", memoryPool: "MEMORY_POOL_HOST" } }
    - { parameterId: "expert-vram-mib", displayName: "Expert accelerator memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_ADVANCED", description: "expert-vram-mib", unsignedInteger: { minimum: "1", unit: "MiB", memoryPool: "MEMORY_POOL_ACCELERATOR" } }
    - { parameterId: "expert-host-memory-mib", displayName: "Expert host memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_ADVANCED", description: "expert-host-memory-mib", unsignedInteger: { minimum: "1", maximum: "17592186043392", unit: "MiB", memoryPool: "MEMORY_POOL_HOST" } }
  engineSizedParameterIds: ["expert-vram-mib", "expert-host-memory-mib"]
storageBindings:
  - { bindingName: "data", mountPath: "/data", kind: "STORAGE_KIND_CACHE", placements: ["STORAGE_PLACEMENT_DEPLOYMENT"] }
artifacts:
  - artifactId: "linux-amd64-cuda"
    oci:
      repository: { registry: { host: "registry.dotcore.test" }, name: "basalt" }
      digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - platform: { operatingSystem: "linux", architecture: "amd64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
"#;

/// The catalog declaration of a text-only model for [`CATALOG_ENGINE`] without sizing: profile
/// `basalt` runs its pack.
pub(crate) const CATALOG_MODEL: &str = r#"
modelId: "fixture-basalt-model"
displayName: "Fixture Basalt model"
version: "1"
maximumContextTokens: 262144
artifacts:
  - artifactId: "fixture-basalt-pack"
    weightQuantization: "NVFP4"
    source:
      repository: "dotcore/fixture-basalt"
      revision: "0123456789abcdef0123456789abcdef01234567"
      snapshot:
        files:
          - path: "Fixture-NVFP4.basalt"
            provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82"
configurations:
  - configurationId: "basalt-nvidia"
    engineLineId: "fixture-basalt"
    artifactBindings: [{ bindingId: "fixture-basalt-pack", modelArtifactId: "fixture-basalt-pack" }]
    hardwareSupport:
      - hardwareClassId: "nvidia"
    engineConfiguration:
      engineKind: "ENGINE_KIND_BASALT"
      basalt:
        fixedSettings:
          packPath: "Fixture-NVFP4.basalt"
          expertSlotBytes: "1769728"
          expertVramMibParameterId: "expert-vram-mib"
          expertHostMemoryMibParameterId: "expert-host-memory-mib"
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
profiles:
  - profileId: "basalt"
    displayName: "Basalt"
    description: "Runs the fixture through Basalt."
    configurationIds: ["basalt-nvidia"]
    defaultModelArtifactBindingId: "fixture-basalt-pack"
    engineParameterDefaults: {}
"#;
