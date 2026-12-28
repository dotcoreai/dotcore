//! Strata-specific validation of catalog engine releases and model engine configurations.
//!
//! A release declares its parameters, Linux artifacts and a deployment data folder. A configuration
//! binds the right files for its engine path, runs on one NVIDIA accelerator and offers only the
//! settings its launcher accepts. Inkling and Glimmer can select vision and DFlash files separately
//! and let operators choose the KV cache precision.

use std::collections::BTreeSet;

use dotcore_catalog::{
    options::SPECULATIVE_ENABLED_PARAMETER_ID,
    shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        TOTAL_CONTEXT_PARAMETER_ID, is_shared_parameter,
    },
    typed_parameters::is_secret,
};
use dotcore_domain::Accelerator;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineRelease, HardwareClass, HuggingFaceArtifactSource, HuggingFaceSnapshotArtifact,
        Model, ModelConfigurationOption, ModelEngineConfiguration, ModelInputModality,
        ModelParallelShape, SpeculativeDecodingMethod, StoragePlacement,
        hugging_face_artifact_source::Content as HuggingFaceContent,
        model_option::Kind as ModelOptionKind,
        model_option_parameter_definition::ParameterType as ModelOptionParameterType,
        parameter_definition::ParameterType,
    },
    engine::{
        strata::v1::{
            StrataFixedModelSettings, StrataMainEngine, StrataModelConfiguration, StrataReadyPack,
            strata_fixed_model_settings::EnginePath, strata_main_engine::ModelFiles,
            strata_option_realization::Realization,
        },
        v1::{
            EngineKind, engine_model_configuration::Configuration,
            resolved_engine_model_state::State as ResolvedState,
        },
    },
};

use dotcore_proto::dotcore::observation::v1::AcceleratorMemoryArchitecture;

use super::{
    GLIMMER_RELEASE_ID,
    plan::{
        GLIMMER_KV_CACHE_PRECISIONS, KV_CACHE_PRECISIONS, KV_RESIDENT_PARAMETER_ID,
        PREFILL_CHUNK_PARAMETER_ID,
    },
};
use crate::model::engine::{
    EngineSettings,
    declaration::{classes_outside_vendors, offered_kv_cache_precisions, release_declares},
    split_gguf::split_gguf_entry,
};

/// Container folder where Strata's start wrapper keeps the deployment's tokenizer, run
/// configuration and engine log.
const DATA_MOUNT_PATH: &str = "/data";
const MODEL_FILE_EXTENSION: &str = ".gguf";
/// Files Strata's engine reads from a draft layer's folder.
const DRAFT_LAYER_FILES: [&str; 3] = ["dense.bin", "dense.txt", "experts.bin"];
/// Files within a ready-made pack's folder the start wrapper needs.
const READY_PACK_FILES: [&str; 2] = ["native_experts.txt", "tokenizer/vocab.json"];
/// Files at the root of an Inkling tokenizer artifact the start wrapper builds the tokenizer from.
const INKLING_TOKENIZER_FILES: [&str; 2] = ["tokenizer.json", "chat_template.jinja"];

/// Accepts a release of non-empty unsigned-integer or secret parameters that ships only Linux
/// artifacts and declares a deployment-scoped storage at the wrapper's data folder. The catalog
/// checks the shared parameters' fixed shape, and each release declares Strata's own bounds.
pub(crate) fn validate_engine_release(engine: &EngineRelease) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    if engine.engine_kind() != EngineKind::Strata {
        errors.push(anyhow::anyhow!(
            "Strata engine release has a mismatched engine kind"
        ));
    }
    let valid = engine.parameter_schema.as_ref().is_some_and(|schema| {
        !schema.parameters.is_empty()
            && schema.parameters.iter().all(|definition| {
                !definition.parameter_id.is_empty()
                    && match definition.parameter_type.as_ref() {
                        Some(ParameterType::UnsignedInteger(range)) => !range.unit.is_empty(),
                        Some(ParameterType::Secret(_)) => true,
                        _ => false,
                    }
            })
    });
    if !valid {
        errors.push(anyhow::anyhow!(
            "Strata engine release requires non-empty unsigned-integer or secret parameter definitions"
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
            "Strata engine release supports only Linux artifacts"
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
            "Strata engine release must declare deployment-placed storage at {DATA_MOUNT_PATH}"
        ));
    }
    errors
}

/// Accepts supported hardware classes that select only NVIDIA accelerators. Selectors match
/// single-device targets only, so Strata runs on exactly one NVIDIA accelerator. A configuration
/// with an expert host memory budget, or one keeping context in host memory, runs on dedicated
/// memory only.
pub(crate) fn validate_hardware_support(
    configuration: &ModelEngineConfiguration,
    hardware_classes: &[&HardwareClass],
    engine: &EngineRelease,
) -> Vec<anyhow::Error> {
    let mut errors = classes_outside_vendors(hardware_classes, &[Accelerator::Nvidia])
        .into_iter()
        .map(|hardware_class_id| {
            anyhow::anyhow!(
                "configuration {:?} hardware class {hardware_class_id:?} must select only NVIDIA accelerators for Strata",
                configuration.configuration_id
            )
        })
        .collect::<Vec<_>>();

    let unified = hardware_classes.iter().filter(|class| {
        class.selector.as_ref().is_some_and(|selector| {
            selector.memory_architecture() == AcceleratorMemoryArchitecture::Unified
        })
    });
    // On unified memory the accelerator's expert cache already holds the experts in host memory,
    // so a pinned copy would hold them twice.
    if configured_fixed_settings(configuration)
        .and_then(super::main_engine)
        .is_some_and(|main| !main.expert_host_memory_mib_parameter_id.is_empty())
    {
        errors.extend(unified.clone().map(|class| {
            anyhow::anyhow!(
                "configuration {:?} hardware class {:?} shares host memory with the accelerator, which takes no expert host memory; exclude that parameter",
                configuration.configuration_id,
                class.hardware_class_id
            )
        }));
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
    if engine.engine_kind() != EngineKind::Strata
        || configuration
            .engine_configuration
            .as_ref()
            .is_none_or(|wrapper| wrapper.engine_kind() != EngineKind::Strata)
    {
        errors.push(anyhow::anyhow!(
            "Strata configuration has a mismatched engine wrapper or release kind"
        ));
    }
    let Some(payload) = configuration.engine_configuration.as_ref() else {
        return errors;
    };
    let Some(Configuration::Strata(payload)) = payload.configuration.as_ref() else {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has a payload that does not match Strata",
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
    payload: &StrataModelConfiguration,
    errors: &mut Vec<anyhow::Error>,
) {
    let Some(fixed) = payload.fixed_settings.as_ref() else {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires fixed Strata settings",
            configuration.configuration_id
        ));
        return;
    };
    if !super::valid_fixed_settings(fixed) {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has invalid fixed Strata settings: the engine path is declared; for \
             the main engine, the architecture takes lowercase letters, digits and '_', the MTP \
             draft depth is 1 to {}, the model files are declared, a pack path names its draft \
             layer, and a ready-made pack names plain relative paths; the Inkling engine names its \
             tokenizer",
            configuration.configuration_id,
            super::MAXIMUM_MTP_DRAFT_TOKENS
        ));
    }

    let glimmer = matches!(fixed.engine_path, Some(EnginePath::GlimmerEngine(_)));
    if glimmer != (configuration.pinned_engine_release_id.as_deref() == Some(GLIMMER_RELEASE_ID)) {
        errors.push(anyhow::anyhow!(
            "configuration {:?} must pin {GLIMMER_RELEASE_ID:?} exactly when it selects the Strata Glimmer engine",
            configuration.configuration_id,
        ));
    }
    validate_parameters(configuration, engine, fixed, errors);
    validate_artifacts(model, configuration, fixed, errors);
    validate_execution_shape(configuration, errors);
    validate_inputs_and_options(model, configuration, payload, fixed, errors);
}

fn validate_parameters(
    configuration: &ModelEngineConfiguration,
    engine: &EngineRelease,
    fixed: &StrataFixedModelSettings,
    errors: &mut Vec<anyhow::Error>,
) {
    // Secret parameters never enter the launch plan, so the reference rule below leaves them
    // out.
    let declared = engine
        .parameter_schema
        .as_ref()
        .map(|schema| {
            schema
                .parameters
                .iter()
                .filter(|definition| !is_secret(definition))
                .map(|definition| definition.parameter_id.as_str())
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    // Every other parameter of the configuration must reach the launch plan, so none can be set
    // without effect. The total context reaches it through the parallel requests and the context
    // per request.
    let mut launched = BTreeSet::from([
        TOTAL_CONTEXT_PARAMETER_ID,
        CONTEXT_PER_REQUEST_PARAMETER_ID,
        PARALLEL_REQUESTS_PARAMETER_ID,
    ]);
    match fixed.engine_path.as_ref() {
        Some(EnginePath::MainEngine(main)) => {
            launched.extend(validate_main_engine_parameters(
                configuration,
                &declared,
                main,
                errors,
            ));
        }
        // The Inkling engine places its experts itself and takes no expert budgets.
        Some(EnginePath::InklingEngine(_)) => {
            if declared != launched {
                errors.push(anyhow::anyhow!(
                    "configuration {:?} runs Strata's Inkling engine, which takes only the context and parallel request parameters; exclude the others",
                    configuration.configuration_id
                ));
            }
            return;
        }
        Some(EnginePath::GlimmerEngine(_)) => {
            // The catalog also checks older releases on the line. Those schemas only retain the
            // controls they declare; the launch plan refuses selecting their image for Glimmer.
            if engine.engine_release_id == GLIMMER_RELEASE_ID {
                launched.insert(PREFILL_CHUNK_PARAMETER_ID);
            }
        }
        None => return,
    }
    if declared != launched {
        errors.push(anyhow::anyhow!(
            "configuration {:?} must reference every Strata engine parameter it keeps",
            configuration.configuration_id
        ));
    }
}

/// Checks the main engine's expert parameter references and the KV resident setting the release
/// declares, and returns them, as they reach the launch plan.
fn validate_main_engine_parameters<'a>(
    configuration: &ModelEngineConfiguration,
    declared: &BTreeSet<&str>,
    main: &'a StrataMainEngine,
    errors: &mut Vec<anyhow::Error>,
) -> Vec<&'a str> {
    let expert_vram = main.expert_vram_mib_parameter_id.as_str();
    let expert_host = main.expert_host_memory_mib_parameter_id.as_str();
    let mut references = vec![expert_vram];
    references.extend((!expert_host.is_empty()).then_some(expert_host));
    if expert_vram == expert_host
        || references
            .iter()
            .any(|reference| !declared.contains(reference) || is_shared_parameter(reference))
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} has an invalid Strata engine parameter reference",
            configuration.configuration_id
        ));
    }
    // A single GGUF runs on Strata's engine for that format, which copies every expert outside the
    // accelerator into host memory and takes no budget for them.
    if !expert_host.is_empty() && matches!(main.model_files, Some(ModelFiles::SingleGguf(_))) {
        errors.push(anyhow::anyhow!(
            "configuration {:?} runs a single GGUF, whose engine path takes no expert host memory; exclude that parameter",
            configuration.configuration_id
        ));
    }
    // Only the pack path's engine keeps context in host memory, as Strata's own setup offers it.
    if declared.contains(KV_RESIDENT_PARAMETER_ID) {
        if matches!(main.model_files, Some(ModelFiles::SingleGguf(_))) {
            errors.push(anyhow::anyhow!(
                "configuration {:?} runs a single GGUF, whose engine path doesn't keep context in host memory; exclude {KV_RESIDENT_PARAMETER_ID:?}",
                configuration.configuration_id
            ));
        }
        references.push(KV_RESIDENT_PARAMETER_ID);
    }
    references
}

/// Accepts bindings whose model artifacts have the shape the fixed settings' engine path declares,
/// each selecting exactly the draft layer or tokenizer the settings name, if any.
fn validate_artifacts(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    fixed: &StrataFixedModelSettings,
    errors: &mut Vec<anyhow::Error>,
) {
    let Some(engine_path) = fixed.engine_path.as_ref() else {
        return;
    };
    let bound = super::bound_auxiliary_artifact_id(fixed);
    if configuration.artifact_bindings.is_empty() {
        errors.push(anyhow::anyhow!(
            "configuration {:?} binds no model artifact",
            configuration.configuration_id
        ));
    }
    for binding in &configuration.artifact_bindings {
        if binding
            .auxiliary_artifact_ids
            .iter()
            .map(String::as_str)
            .ne(bound)
        {
            errors.push(anyhow::anyhow!(
                "configuration {:?} binding {:?} must select exactly the draft layer or tokenizer \
                 its fixed Strata settings name, if any",
                configuration.configuration_id,
                binding.binding_id
            ));
        }
        let content = model
            .artifacts
            .iter()
            .find(|artifact| artifact.artifact_id == binding.model_artifact_id)
            .and_then(|artifact| artifact.source.as_ref())
            .and_then(|source| source.content.as_ref());
        let Some((valid, shape)) = artifact_shape(engine_path, content) else {
            continue;
        };
        if !valid {
            errors.push(anyhow::anyhow!(
                "configuration {:?} binding {:?} requires a model artifact that is {shape}",
                configuration.configuration_id,
                binding.binding_id
            ));
        }
    }
    if let Some(draft_layer) = super::draft_layer_artifact_id(fixed)
        && !model
            .auxiliary_artifacts
            .iter()
            .find(|artifact| artifact.auxiliary_artifact_id == draft_layer)
            .and_then(|artifact| artifact.source.as_ref())
            .is_some_and(valid_draft_layer)
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} draft layer {draft_layer:?} must be a model auxiliary artifact \
             holding {} in one folder",
            configuration.configuration_id,
            DRAFT_LAYER_FILES.join(", ")
        ));
    }
    if let Some(inkling) = super::inkling_engine(fixed)
        && !model
            .auxiliary_artifacts
            .iter()
            .find(|artifact| {
                artifact.auxiliary_artifact_id == inkling.tokenizer_auxiliary_artifact_id
            })
            .and_then(|artifact| artifact.source.as_ref())
            .is_some_and(valid_inkling_tokenizer)
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} tokenizer {:?} must be a model auxiliary artifact holding {} at its \
             root",
            configuration.configuration_id,
            inkling.tokenizer_auxiliary_artifact_id,
            INKLING_TOKENIZER_FILES.join(", ")
        ));
    }
}

/// Whether a model artifact's content has the shape the engine path declares, and that shape in
/// words; none when the main engine declares no model files, which the settings check reports.
fn artifact_shape(
    engine_path: &EnginePath,
    content: Option<&HuggingFaceContent>,
) -> Option<(bool, &'static str)> {
    let snapshot = match content {
        Some(HuggingFaceContent::Snapshot(snapshot)) => Some(snapshot),
        _ => None,
    };
    Some(match engine_path {
        EnginePath::MainEngine(main) => match main.model_files.as_ref()? {
            ModelFiles::SingleGguf(_) => {
                let gguf = match content {
                    Some(HuggingFaceContent::File(file)) => {
                        file.path.ends_with(MODEL_FILE_EXTENSION)
                    }
                    _ => false,
                };
                (gguf, "a single GGUF file")
            }
            ModelFiles::SplitGguf(_) => (
                snapshot.is_some_and(|snapshot| {
                    split_gguf_entry(snapshot.files.iter().map(|file| file.path.as_str())).is_ok()
                }),
                "one complete set of split GGUF shards",
            ),
            ModelFiles::ReadyPack(pack) => (
                snapshot.is_some_and(|snapshot| holds_files(snapshot, ready_pack_files(pack))),
                "a snapshot holding the ready-made pack and the GGUF files its fixed settings name",
            ),
        },
        EnginePath::GlimmerEngine(_) => (
            matches!(content, Some(HuggingFaceContent::File(file)) if file.path.ends_with(MODEL_FILE_EXTENSION)),
            "a single Glimmer GGUF file",
        ),
        EnginePath::InklingEngine(_) => (
            super::inkling_model_path(content).is_some(),
            "a snapshot holding exactly one Inkling model file, a .strata pack or a .gguf",
        ),
    })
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
            "configuration {:?} supports only one-target Strata execution",
            configuration.configuration_id
        ));
    }
}

/// Strata's main engine fixes speculative decoding and serves text only, so its configurations
/// declare no options and no image input. The Inkling engine realizes each declared option once:
/// at most one vision option, which loads a separate vision file and makes image input available,
/// at most one speculative-decoding option, a DFlash switch loading a separate drafter file, and at
/// most one KV cache precision option offering precisions the engine takes.
fn validate_inputs_and_options(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    payload: &StrataModelConfiguration,
    fixed: &StrataFixedModelSettings,
    errors: &mut Vec<anyhow::Error>,
) {
    let glimmer = matches!(fixed.engine_path, Some(EnginePath::GlimmerEngine(_)));
    let supports_options =
        glimmer || matches!(fixed.engine_path, Some(EnginePath::InklingEngine(_)));
    let precisions_for_engine = if glimmer {
        &GLIMMER_KV_CACHE_PRECISIONS
    } else {
        &KV_CACHE_PRECISIONS
    };
    if !supports_options
        && (!configuration.options.is_empty() || !payload.option_realizations.is_empty())
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} declares options, which Strata realizes only on its Inkling and Glimmer engines",
            configuration.configuration_id
        ));
    }

    let mut option_ids = BTreeSet::new();
    // Each option mounts its own file, so two options naming one artifact would mount it twice.
    let mut option_files = BTreeSet::new();
    let mut vision_count = 0;
    let mut speculative_count = 0;
    let mut kv_cache_precision_count = 0;
    for realization in payload
        .option_realizations
        .iter()
        .filter(|_| supports_options)
    {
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
                            && option_files.insert(vision.auxiliary_artifact_id.as_str())
                            && valid_option_file(
                                model,
                                configuration,
                                &vision.auxiliary_artifact_id,
                                glimmer,
                            )
                    }
                    (
                        Some(ModelOptionKind::SpeculativeDecoding(kind)),
                        Some(Realization::Dflash(dflash)),
                    ) => {
                        speculative_count += 1;
                        kind.method() == SpeculativeDecodingMethod::Dflash
                            && boolean_parameter(option, SPECULATIVE_ENABLED_PARAMETER_ID)
                            && option_files.insert(dflash.auxiliary_artifact_id.as_str())
                            && valid_option_file(
                                model,
                                configuration,
                                &dflash.auxiliary_artifact_id,
                                glimmer,
                            )
                    }
                    (
                        Some(ModelOptionKind::KvCachePrecision(_)),
                        Some(Realization::KvCachePrecision(_)),
                    ) => {
                        kv_cache_precision_count += 1;
                        offered_kv_cache_precisions(configuration, &option.option_id).is_some_and(
                            |precisions| {
                                precisions.iter().all(|precision| {
                                    precisions_for_engine.contains(&precision.as_str())
                                })
                            },
                        )
                    }
                    _ => false,
                },
            );
        if !valid {
            errors.push(anyhow::anyhow!(
                "configuration {:?} has invalid Strata realization for option {:?}",
                configuration.configuration_id,
                realization.option_id
            ));
        }
    }
    if supports_options
        && (configuration
            .options
            .iter()
            .any(|option| !option_ids.contains(option.option_id.as_str()))
            || vision_count > 1
            || speculative_count > 1
            || kv_cache_precision_count > 1)
    {
        errors.push(anyhow::anyhow!(
            "configuration {:?} requires one unambiguous Strata realization per model option",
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
            "configuration {:?} must declare image input with its limits exactly when a Strata \
             vision option serves it",
            configuration.configuration_id
        ));
    }
}

/// Whether an option's file is a single-file model auxiliary artifact that no binding selects: the
/// option selects it only while it is on.
fn valid_option_file(
    model: &Model,
    configuration: &ModelEngineConfiguration,
    artifact_id: &str,
    requires_gguf: bool,
) -> bool {
    let single_file = model
        .auxiliary_artifacts
        .iter()
        .find(|artifact| artifact.auxiliary_artifact_id == artifact_id)
        .and_then(|artifact| artifact.source.as_ref())
        .is_some_and(|source| {
            matches!(source.content.as_ref(), Some(HuggingFaceContent::File(file))
                if !requires_gguf || file.path.ends_with(MODEL_FILE_EXTENSION))
        });
    let unbound = configuration.artifact_bindings.iter().all(|binding| {
        !binding
            .auxiliary_artifact_ids
            .iter()
            .any(|id| id == artifact_id)
    });
    single_file && unbound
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

/// The files a ready-made pack's snapshot must hold: its GGUF files and its pack's own files.
fn ready_pack_files(pack: &StrataReadyPack) -> impl Iterator<Item = String> + '_ {
    [
        &pack.dense_gguf_path,
        &pack.lookup_table_gguf_path,
        &pack.token_embedding_gguf_path,
    ]
    .into_iter()
    .cloned()
    .chain(
        READY_PACK_FILES
            .iter()
            .map(|file| format!("{}/{file}", pack.pack_path)),
    )
}

/// Whether `snapshot` holds every one of `paths`.
fn holds_files(
    snapshot: &HuggingFaceSnapshotArtifact,
    mut paths: impl Iterator<Item = String>,
) -> bool {
    paths.all(|path| snapshot.files.iter().any(|file| file.path == path))
}

/// Whether a draft layer is a snapshot whose files sit in one folder and include every file the
/// engine reads from it.
fn valid_draft_layer(source: &HuggingFaceArtifactSource) -> bool {
    let Some(HuggingFaceContent::Snapshot(snapshot)) = source.content.as_ref() else {
        return false;
    };
    let (folders, names): (BTreeSet<_>, BTreeSet<_>) = snapshot
        .files
        .iter()
        .map(|file| file.path.rsplit_once('/').unwrap_or(("", &file.path)))
        .unzip();
    folders.len() == 1 && DRAFT_LAYER_FILES.iter().all(|name| names.contains(name))
}

/// Whether an Inkling tokenizer is a snapshot holding the tokenizer files at its root.
fn valid_inkling_tokenizer(source: &HuggingFaceArtifactSource) -> bool {
    let Some(HuggingFaceContent::Snapshot(snapshot)) = source.content.as_ref() else {
        return false;
    };
    holds_files(
        snapshot,
        INKLING_TOKENIZER_FILES
            .iter()
            .map(|file| (*file).to_owned()),
    )
}

/// Whether the settings run Strata's Inkling engine, which plans its memory against what is free
/// and keeps growing its context after it is ready.
pub(super) fn runs_inkling_engine(settings: EngineSettings<'_>) -> bool {
    matches!(engine_path(settings), Some(EnginePath::InklingEngine(_)))
}

/// Whether the settings run Strata's Glimmer engine, which takes a context limit at startup.
pub(super) fn runs_glimmer_engine(settings: EngineSettings<'_>) -> bool {
    matches!(engine_path(settings), Some(EnginePath::GlimmerEngine(_)))
}

fn engine_path(settings: EngineSettings<'_>) -> Option<&EnginePath> {
    let fixed = match settings {
        EngineSettings::Configuration(configuration) => configured_fixed_settings(configuration),
        EngineSettings::Resolved(state) => match state.state.as_ref() {
            Some(ResolvedState::Strata(state)) => state.fixed_settings.as_ref(),
            _ => None,
        },
    }?;
    fixed.engine_path.as_ref()
}

/// Returns the fixed Strata settings of a configuration's engine payload, if it has them.
fn configured_fixed_settings(
    configuration: &ModelEngineConfiguration,
) -> Option<&StrataFixedModelSettings> {
    match configuration
        .engine_configuration
        .as_ref()?
        .configuration
        .as_ref()?
    {
        Configuration::Strata(payload) => payload.fixed_settings.as_ref(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use dotcore_catalog::{CatalogModelId, test_support::vendor_hardware_class};
    use dotcore_domain::ExecutionPlatform;
    use dotcore_proto::dotcore::{
        catalog::v1::{
            BooleanParameterSchema, HuggingFaceArtifactSource, HuggingFaceFileArtifact,
            HuggingFaceSnapshotFile, ModelConfigurationOption, ModelImageInputCapacity,
            ModelInputCapabilities, ModelOptionParameterValue, ModelOptionValues,
            ParameterDefinition, SpeculativeDecodingModelOption,
            StringEnumModelOptionParameterSchema, UnsignedIntegerParameterSchema,
            model_option_parameter_value,
        },
        model::v1::{
            LocalModelDeploymentConfiguration, ResolvedLocalModelDeploymentSnapshot,
            ResolvedSizing, portable_model_launch_argument_token::Value as ArgumentValue,
        },
    };

    use super::*;
    use crate::{
        inference::memory_mode::MemoryMode,
        model::engine::test_support::{
            strata::{
                API_KEY_PARAMETER_ID, CATALOG_ENGINE, CATALOG_MODEL, DFLASH_ARTIFACT_ID,
                DRAFT_LAYER_ARTIFACT_ID, EXPERT_HOST_MEMORY_MIB_PARAMETER_ID,
                EXPERT_VRAM_MIB_PARAMETER_ID, VISION_ARTIFACT_ID, catalog_engine_with_api_key,
                configuration, inkling_configuration, inkling_options_declaration, load_catalog,
                model, ready_pack_configuration, release, release_with_api_key,
                split_gguf_configuration,
            },
            unsigned_parameter_values,
        },
        model::resolution::{
            ModelLaunchResolutionError, apply_profile_defaults, resolve_local_launch,
        },
    };

    #[test]
    fn only_the_inkling_engine_grows_after_ready_by_its_configuration_or_its_snapshot() {
        use dotcore_proto::dotcore::{
            engine::strata::v1::StrataGlimmerEngine,
            model::v1::{ModelDeploymentSnapshot, model_deployment_snapshot::Source},
        };

        use crate::model::engine::{EngineContext, test_support::strata};

        let configured = |configuration: &ModelEngineConfiguration| {
            EngineContext::configuration_grows_after_ready(EngineKind::Strata as i32, configuration)
        };
        let resolved = |snapshot: ModelDeploymentSnapshot| match snapshot.source {
            Some(Source::Local(local)) => runs_inkling_engine(EngineSettings::Resolved(
                local.resolved_engine_state.as_ref().expect("engine state"),
            )),
            _ => panic!("local Strata snapshot"),
        };
        let mut glimmer = configuration();
        fixed_settings(&mut glimmer).engine_path =
            Some(EnginePath::GlimmerEngine(StrataGlimmerEngine {}));

        assert!(configured(&inkling_configuration()));
        assert!(!configured(&configuration()));
        assert!(!configured(&glimmer));
        assert!(resolved(strata::inkling_model_snapshot(
            "fixture-inkling-pack",
            false,
            false
        )));
        assert!(!resolved(strata::local_model_snapshot(
            "fixture-strata-model"
        )));
    }

    #[test]
    fn an_inkling_configuration_claims_its_memory_while_running_with_vision_on_or_off() {
        let (_, configuration) = inkling_options_declaration();

        for vision in [false, true] {
            assert!(
                crate::model::engine::EngineContext::claims_while_running(
                    EngineKind::Strata as i32,
                    &configuration,
                    None,
                    true,
                    &[vision_option(vision)],
                ),
                "vision {vision}"
            );
        }
    }

    #[test]
    fn a_glimmer_launch_claims_its_memory_while_running_only_with_vision_on() {
        const GIB: u64 = 1 << 30;
        const BASE: u64 = GIB + 10 * 32_768;

        for (mode, vision, expected) in [
            (MemoryMode::ByContext, false, (false, Some(BASE))),
            (MemoryMode::ByContext, true, (true, Some(BASE + 5 * GIB))),
            (MemoryMode::FullGpu, false, (true, Some(34_190_917_632))),
        ] {
            let sizing = glimmer_launch(mode, vision).sizing.expect("sizing");
            assert_eq!(
                (sizing.claim_while_running, sizing.accelerator_memory_bytes),
                expected,
                "{mode:?}, vision {vision}"
            );
        }
    }

    #[test]
    fn full_gpu_derives_a_capped_context_default_for_glimmer_only() {
        use dotcore_proto::dotcore::engine::strata::v1::StrataGlimmerEngine;

        let schema = release().parameter_schema.expect("Strata schema");
        let mut model = model();
        let mut glimmer = configuration();
        fixed_settings(&mut glimmer).engine_path =
            Some(EnginePath::GlimmerEngine(StrataGlimmerEngine {}));
        let without_context = unsigned_parameter_values([(PARALLEL_REQUESTS_PARAMETER_ID, 2)]);

        for (configuration, maximum, expected) in [
            (&glimmer, 1_048_576, Some((32_768, 65_536))),
            (&glimmer, 16_384, Some((16_384, 32_768))),
            (&configuration(), 1_048_576, None),
            (&inkling_configuration(), 1_048_576, None),
        ] {
            model.maximum_context_tokens = maximum;
            let context = crate::model::engine::EngineContext::for_configuration(
                EngineKind::Strata as i32,
                &model,
                configuration,
                &schema,
            )
            .expect("Strata context");
            let expected = expected.map_or_else(Vec::new, |(per_request, total)| {
                unsigned_parameter_values([
                    (CONTEXT_PER_REQUEST_PARAMETER_ID, per_request),
                    (TOTAL_CONTEXT_PARAMETER_ID, total),
                ])
                .values
            });
            assert_eq!(context.full_gpu_context_values(&without_context), expected);
        }

        let context = crate::model::engine::EngineContext::for_configuration(
            EngineKind::Strata as i32,
            &model,
            &glimmer,
            &schema,
        )
        .expect("Glimmer context");
        let explicit = unsigned_parameter_values([
            (CONTEXT_PER_REQUEST_PARAMETER_ID, 65_536),
            (PARALLEL_REQUESTS_PARAMETER_ID, 2),
        ]);
        assert_eq!(
            context.full_gpu_context_values(&explicit),
            unsigned_parameter_values([(TOTAL_CONTEXT_PARAMETER_ID, 131_072)]).values
        );
    }

    #[test]
    fn accepts_the_synthetic_release_and_configuration() {
        assert!(
            validate_engine_release(&release()).is_empty(),
            "{:?}",
            validate_engine_release(&release())
        );
        for configuration in [
            configuration(),
            split_gguf_configuration(),
            ready_pack_configuration(),
            inkling_configuration(),
        ] {
            assert_eq!(
                messages(validate_model_configuration(
                    &model(),
                    &configuration,
                    &release()
                )),
                Vec::<String>::new(),
                "{}",
                configuration.configuration_id
            );
        }
    }

    #[test]
    fn rejects_release_with_wrong_kind_or_unsupported_parameter_schema() {
        let mut wrong_kind = release();
        wrong_kind.engine_kind = EngineKind::Ninfer as i32;
        assert_eq!(
            messages(validate_engine_release(&wrong_kind)),
            ["Strata engine release has a mismatched engine kind"]
        );

        let mut boolean = release();
        parameter(&mut boolean, EXPERT_VRAM_MIB_PARAMETER_ID).parameter_type =
            Some(ParameterType::Boolean(BooleanParameterSchema::default()));
        assert_eq!(
            messages(validate_engine_release(&boolean)),
            [
                "Strata engine release requires non-empty unsigned-integer or secret parameter definitions"
            ]
        );
    }

    #[test]
    fn rejects_release_artifacts_other_than_linux() {
        let mut release = release();
        release
            .artifacts
            .push(dotcore_domain::test_support::oci::engine_artifact(
                "darwin",
                Some("registry.dotcore.test"),
                "strata",
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "darwin",
                "arm64",
                "apple",
            ));

        assert_eq!(
            messages(validate_engine_release(&release)),
            ["Strata engine release supports only Linux artifacts"]
        );
    }

    #[test]
    fn rejects_release_without_deployment_storage_at_the_data_folder() {
        let mut elsewhere = release();
        elsewhere.storage_bindings[0].mount_path = "/cache".to_owned();
        let mut shared = release();
        shared.storage_bindings[0].placements = vec![StoragePlacement::EngineArtifact as i32];
        let mut none = release();
        none.storage_bindings.clear();

        for release in [elsewhere, shared, none] {
            assert_eq!(
                messages(validate_engine_release(&release)),
                ["Strata engine release must declare deployment-placed storage at /data"]
            );
        }
    }

    #[test]
    fn rejects_expert_vram_references_that_are_missing_or_shared() {
        for reference in ["missing", TOTAL_CONTEXT_PARAMETER_ID] {
            let mut configuration = configuration();
            main_engine(&mut configuration).expert_vram_mib_parameter_id = reference.to_owned();

            assert_eq!(
                messages(validate_model_configuration(
                    &model(),
                    &configuration,
                    &release()
                )),
                [
                    "configuration \"strata-nvidia\" has an invalid Strata engine parameter reference",
                    "configuration \"strata-nvidia\" must reference every Strata engine parameter it keeps",
                ],
                "{reference}"
            );
        }
    }

    #[test]
    fn accepts_a_secret_parameter_beyond_the_launched_ones() {
        let release = release_with_api_key();

        assert_eq!(
            messages(validate_engine_release(&release)),
            Vec::<String>::new()
        );
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration(),
                &release
            )),
            Vec::<String>::new()
        );
        load_catalog(&catalog_engine_with_api_key(), CATALOG_MODEL)
            .expect("a profile leaving the secret to creation");

        let mut configuration = configuration();
        main_engine(&mut configuration).expert_vram_mib_parameter_id =
            API_KEY_PARAMETER_ID.to_owned();
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration,
                &release
            )),
            [
                "configuration \"strata-nvidia\" has an invalid Strata engine parameter reference",
                "configuration \"strata-nvidia\" must reference every Strata engine parameter it keeps",
            ]
        );
    }

    #[test]
    fn rejects_release_parameters_the_configuration_does_not_reference() {
        let mut release = release();
        release
            .parameter_schema
            .as_mut()
            .expect("schema")
            .parameters
            .push(ParameterDefinition {
                parameter_id: "kv-bits".to_owned(),
                parameter_type: Some(unsigned(4, Some(16), "bits")),
                ..Default::default()
            });

        assert!(validate_engine_release(&release).is_empty());
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration(),
                &release
            )),
            [
                "configuration \"strata-nvidia\" must reference every Strata engine parameter it keeps"
            ]
        );
    }

    #[test]
    fn rejects_model_artifacts_outside_the_declared_model_files() {
        let mut ninfer = model();
        ninfer.artifacts[0].source = Some(file_source("weights.ninfer"));
        assert_eq!(
            messages(validate_model_configuration(
                &ninfer,
                &configuration(),
                &release()
            )),
            [
                "configuration \"strata-nvidia\" binding \"fixture-strata-artifact\" requires a model artifact that is a single GGUF file"
            ]
        );

        let mut single_bound_to_split = configuration();
        single_bound_to_split.artifact_bindings[0].model_artifact_id =
            "fixture-split-gguf".to_owned();
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &single_bound_to_split,
                &release()
            )),
            [
                "configuration \"strata-nvidia\" binding \"fixture-strata-artifact\" requires a model artifact that is a single GGUF file"
            ]
        );

        let mut missing_shard = model();
        snapshot_files(&mut missing_shard.artifacts[1].source).pop();
        assert_eq!(
            messages(validate_model_configuration(
                &missing_shard,
                &split_gguf_configuration(),
                &release()
            )),
            [
                "configuration \"strata-fixture-split-gguf\" binding \"fixture-split-gguf\" requires a model artifact that is one complete set of split GGUF shards"
            ]
        );

        let mut no_tokenizer = model();
        snapshot_files(&mut no_tokenizer.artifacts[2].source)
            .retain(|file| file.path != "pack/tokenizer/vocab.json");
        assert_eq!(
            messages(validate_model_configuration(
                &no_tokenizer,
                &ready_pack_configuration(),
                &release()
            )),
            [
                "configuration \"strata-fixture-ready-pack\" binding \"fixture-ready-pack\" requires a model artifact that is a snapshot holding the ready-made pack and the GGUF files its fixed settings name"
            ]
        );
    }

    #[test]
    fn the_inkling_engine_keeps_no_expert_parameter() {
        for kept in [
            EXPERT_VRAM_MIB_PARAMETER_ID,
            EXPERT_HOST_MEMORY_MIB_PARAMETER_ID,
        ] {
            let mut configuration = inkling_configuration();
            configuration
                .excluded_engine_parameter_ids
                .retain(|parameter_id| parameter_id != kept);

            assert_eq!(
                messages(validate_model_configuration(
                    &model(),
                    &configuration,
                    &release()
                )),
                [
                    "configuration \"strata-fixture-inkling\" runs Strata's Inkling engine, which takes only the context and parallel request parameters; exclude the others"
                ],
                "{kept}"
            );
        }
    }

    #[test]
    fn an_inkling_binding_holds_one_pack_or_gguf_file() {
        let wrong_shape = [
            "configuration \"strata-fixture-inkling\" binding \"fixture-inkling-pack\" requires a model artifact that is a snapshot holding exactly one Inkling model file, a .strata pack or a .gguf",
        ];
        for (edit, case) in [
            (
                |files: &mut Vec<_>| {
                    files.retain(|file: &HuggingFaceSnapshotFile| file.path != "SQ-10.strata")
                },
                "no model file",
            ),
            (|files: &mut Vec<_>| add(files, "SQ-15.strata"), "two packs"),
            (
                |files: &mut Vec<_>| add(files, "SQ-15.gguf"),
                "a pack and a GGUF",
            ),
        ] as [(fn(&mut Vec<HuggingFaceSnapshotFile>), &str); 3]
        {
            let mut model = model();
            edit(snapshot_files(&mut model.artifacts[3].source));

            assert_eq!(
                messages(validate_model_configuration(
                    &model,
                    &inkling_configuration(),
                    &release()
                )),
                wrong_shape,
                "{case}"
            );
        }

        let mut nested = model();
        for file in snapshot_files(&mut nested.artifacts[3].source).iter_mut() {
            file.path = format!("SQ-10/{}", file.path);
        }
        assert_eq!(
            messages(validate_model_configuration(
                &nested,
                &inkling_configuration(),
                &release()
            )),
            Vec::<String>::new()
        );

        let mut single_file = model();
        single_file.artifacts[3].source = Some(file_source("SQ-10.strata"));
        assert_eq!(
            messages(validate_model_configuration(
                &single_file,
                &inkling_configuration(),
                &release()
            )),
            wrong_shape
        );

        fn add(files: &mut Vec<HuggingFaceSnapshotFile>, path: &str) {
            let mut file = files[0].clone();
            file.path = path.to_owned();
            files.push(file);
        }
    }

    #[test]
    fn the_inkling_tokenizer_holds_its_files_at_its_root() {
        let mut missing = model();
        snapshot_files(&mut missing.auxiliary_artifacts[1].source)
            .retain(|file| file.path != "chat_template.jinja");
        let mut nested = model();
        for file in snapshot_files(&mut nested.auxiliary_artifacts[1].source).iter_mut() {
            file.path = format!("tokenizer/{}", file.path);
        }
        let mut file = model();
        file.auxiliary_artifacts[1].source = Some(file_source("tokenizer.json"));

        for model in [missing, nested, file] {
            assert_eq!(
                messages(validate_model_configuration(
                    &model,
                    &inkling_configuration(),
                    &release()
                )),
                [
                    "configuration \"strata-fixture-inkling\" tokenizer \"fixture-inkling-tokenizer\" must be a model auxiliary artifact holding tokenizer.json, chat_template.jinja at its root"
                ]
            );
        }

        let mut unnamed = inkling_configuration();
        let Some(EnginePath::InklingEngine(inkling)) =
            fixed_settings(&mut unnamed).engine_path.as_mut()
        else {
            panic!("Inkling engine settings");
        };
        inkling.tokenizer_auxiliary_artifact_id.clear();
        unnamed.artifact_bindings.truncate(1);
        unnamed.artifact_bindings[0].auxiliary_artifact_ids.clear();
        assert_eq!(
            messages(validate_model_configuration(&model(), &unnamed, &release())),
            [
                "configuration \"strata-fixture-inkling\" has invalid fixed Strata settings: the engine path is declared; for the main engine, the architecture takes lowercase letters, digits and '_', the MTP draft depth is 1 to 8, the model files are declared, a pack path names its draft layer, and a ready-made pack names plain relative paths; the Inkling engine names its tokenizer",
                "configuration \"strata-fixture-inkling\" binding \"fixture-inkling-pack\" must select exactly the draft layer or tokenizer its fixed Strata settings name, if any",
                "configuration \"strata-fixture-inkling\" tokenizer \"\" must be a model auxiliary artifact holding tokenizer.json, chat_template.jinja at its root",
            ]
        );
    }

    #[test]
    fn bindings_select_exactly_the_declared_draft_layer_or_tokenizer() {
        let mut single_with_draft = configuration();
        single_with_draft.artifact_bindings[0]
            .auxiliary_artifact_ids
            .push(DRAFT_LAYER_ARTIFACT_ID.to_owned());
        let mut split_without_draft = split_gguf_configuration();
        split_without_draft.artifact_bindings[0]
            .auxiliary_artifact_ids
            .clear();
        let mut inkling_without_tokenizer = inkling_configuration();
        inkling_without_tokenizer.artifact_bindings.truncate(1);
        inkling_without_tokenizer.artifact_bindings[0]
            .auxiliary_artifact_ids
            .clear();

        for configuration in [
            single_with_draft,
            split_without_draft,
            inkling_without_tokenizer,
        ] {
            let binding = &configuration.artifact_bindings[0].binding_id;
            assert_eq!(
                messages(validate_model_configuration(
                    &model(),
                    &configuration,
                    &release()
                )),
                [format!(
                    "configuration {:?} binding {binding:?} must select exactly the draft layer or tokenizer its fixed Strata settings name, if any",
                    configuration.configuration_id
                )]
            );
        }
    }

    #[test]
    fn the_draft_layer_holds_the_engine_files_in_one_folder() {
        let mut missing = model();
        snapshot_files(&mut missing.auxiliary_artifacts[0].source)
            .retain(|file| file.path != "mtp/dense.txt");
        let mut two_folders = model();
        snapshot_files(&mut two_folders.auxiliary_artifacts[0].source)[0].path =
            "other/dense.bin".to_owned();
        let mut file = model();
        file.auxiliary_artifacts[0].source = Some(file_source("mtp/experts.bin"));

        for model in [missing, two_folders, file] {
            assert_eq!(
                messages(validate_model_configuration(
                    &model,
                    &split_gguf_configuration(),
                    &release()
                )),
                [
                    "configuration \"strata-fixture-split-gguf\" draft layer \"fixture-draft-layer\" must be a model auxiliary artifact holding dense.bin, dense.txt, experts.bin in one folder"
                ]
            );
        }
    }

    #[test]
    fn rejects_other_than_one_target_options_and_image_input() {
        let mut two_targets = configuration();
        two_targets
            .execution_capabilities
            .as_mut()
            .expect("execution capabilities")
            .supported_parallel_shapes = Vec::new();
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &two_targets,
                &release()
            )),
            ["configuration \"strata-nvidia\" supports only one-target Strata execution"]
        );

        let mut options = configuration();
        options.options.push(ModelConfigurationOption {
            option_id: "mtp".to_owned(),
            ..Default::default()
        });
        assert_eq!(
            messages(validate_model_configuration(&model(), &options, &release())),
            [
                "configuration \"strata-nvidia\" declares options, which Strata realizes only on its Inkling and Glimmer engines"
            ]
        );

        let mut image = configuration();
        let inputs = image.input_capabilities.as_mut().expect("inputs");
        inputs
            .supported_modalities
            .push(ModelInputModality::Image as i32);
        inputs.image_input_capacity = Some(ModelImageInputCapacity::default());
        assert_eq!(
            messages(validate_model_configuration(&model(), &image, &release())),
            [
                "configuration \"strata-nvidia\" must declare image input with its limits exactly when a Strata vision option serves it"
            ]
        );
    }

    #[test]
    fn inkling_engine_realizes_vision_and_kv_cache_precision() {
        let (model, configuration) = inkling_options_declaration();
        assert!(
            messages(validate_model_configuration(
                &model,
                &configuration,
                &release()
            ))
            .is_empty()
        );

        let mut unsupported = configuration.clone();
        unsupported.options[1].parameters[0].parameter_type = Some(
            ModelOptionParameterType::StringEnum(StringEnumModelOptionParameterSchema {
                values: vec!["fp16".to_owned(), "k8v4".to_owned()],
            }),
        );
        assert_eq!(
            messages(validate_model_configuration(
                &model,
                &unsupported,
                &release()
            )),
            [
                "configuration \"strata-fixture-inkling\" has invalid Strata realization for option \"kv-cache\""
            ]
        );

        let mut bound_vision = configuration.clone();
        bound_vision.artifact_bindings[0]
            .auxiliary_artifact_ids
            .push(VISION_ARTIFACT_ID.to_owned());
        assert!(
            messages(validate_model_configuration(&model, &bound_vision, &release()))
                .contains(&"configuration \"strata-fixture-inkling\" has invalid Strata realization for option \"vision\"".to_owned())
        );

        let mut text_only = configuration;
        text_only.input_capabilities = configuration_text_inputs();
        assert_eq!(
            messages(validate_model_configuration(&model, &text_only, &release())),
            [
                "configuration \"strata-fixture-inkling\" must declare image input with its limits exactly when a Strata vision option serves it"
            ]
        );
    }

    #[test]
    fn inkling_engine_realizes_at_most_one_dflash_switch_with_its_drafter_file() {
        let (model, configuration) = inkling_options_declaration();
        let invalid_dflash = [
            "configuration \"strata-fixture-inkling\" has invalid Strata realization for option \"dflash\"",
        ];

        let mut other_method = model.clone();
        other_method.options[2].kind = Some(ModelOptionKind::SpeculativeDecoding(
            SpeculativeDecodingModelOption {
                method: SpeculativeDecodingMethod::Dspark as i32,
            },
        ));
        assert_eq!(
            messages(validate_model_configuration(
                &other_method,
                &configuration,
                &release()
            )),
            invalid_dflash
        );

        let mut folder = model.clone();
        folder.auxiliary_artifacts[3].source = model.auxiliary_artifacts[1].source.clone();
        assert_eq!(
            messages(validate_model_configuration(
                &folder,
                &configuration,
                &release()
            )),
            invalid_dflash
        );

        let mut bound = configuration.clone();
        bound.artifact_bindings[0]
            .auxiliary_artifact_ids
            .push(DFLASH_ARTIFACT_ID.to_owned());
        assert!(
            messages(validate_model_configuration(&model, &bound, &release()))
                .contains(&invalid_dflash[0].to_owned())
        );

        let mut shared = configuration.clone();
        let Some(Configuration::Strata(payload)) = shared
            .engine_configuration
            .as_mut()
            .and_then(|wrapper| wrapper.configuration.as_mut())
        else {
            panic!("Strata payload");
        };
        let Some(Realization::Vision(vision)) = payload.option_realizations[0].realization.clone()
        else {
            panic!("vision realization");
        };
        let Some(Realization::Dflash(dflash)) = payload.option_realizations[2].realization.as_mut()
        else {
            panic!("DFlash realization");
        };
        dflash.auxiliary_artifact_id = vision.auxiliary_artifact_id;
        assert_eq!(
            messages(validate_model_configuration(&model, &shared, &release())),
            invalid_dflash
        );

        let mut two = model.clone();
        let mut second = two.options[2].clone();
        second.option_id = "dflash-2".to_owned();
        two.options.push(second);
        let mut two_configuration = configuration.clone();
        let mut option = two_configuration.options[2].clone();
        option.option_id = "dflash-2".to_owned();
        option.default_values.as_mut().expect("defaults").option_id = "dflash-2".to_owned();
        two_configuration.options.push(option);
        let Some(Configuration::Strata(payload)) = two_configuration
            .engine_configuration
            .as_mut()
            .and_then(|wrapper| wrapper.configuration.as_mut())
        else {
            panic!("Strata payload");
        };
        let mut realization = payload.option_realizations[2].clone();
        realization.option_id = "dflash-2".to_owned();
        payload.option_realizations.push(realization);
        assert_eq!(
            messages(validate_model_configuration(
                &two,
                &two_configuration,
                &release()
            )),
            [
                "configuration \"strata-fixture-inkling\" has invalid Strata realization for option \"dflash-2\"",
                "configuration \"strata-fixture-inkling\" requires one unambiguous Strata realization per model option"
            ]
        );
    }

    fn configuration_text_inputs() -> Option<ModelInputCapabilities> {
        configuration().input_capabilities
    }

    #[test]
    fn hardware_classes_must_select_only_nvidia() {
        let nvidia = vendor_hardware_class("nvidia");
        let apple = vendor_hardware_class("apple");

        assert!(validate_hardware_support(&configuration(), &[&nvidia], &release()).is_empty());
        assert_eq!(
            messages(validate_hardware_support(
                &configuration(),
                &[&nvidia, &apple],
                &release()
            )),
            [
                "configuration \"strata-nvidia\" hardware class \"apple\" must select only NVIDIA accelerators for Strata"
            ]
        );
    }

    #[test]
    fn kv_resident_runs_on_the_pack_path_on_dedicated_memory_only() {
        let mut unified = vendor_hardware_class("nvidia");
        unified.hardware_class_id = "nvidia-unified".to_owned();
        unified
            .selector
            .as_mut()
            .expect("selector")
            .memory_architecture = AcceleratorMemoryArchitecture::Unified as i32;
        let mut release = release();
        let schema = release.parameter_schema.as_mut().expect("schema");
        let mut kv_resident = schema.parameters[0].clone();
        kv_resident.parameter_id = KV_RESIDENT_PARAMETER_ID.to_owned();
        schema.parameters.push(kv_resident);
        let mut pack_on_unified = split_gguf_configuration();
        main_engine(&mut pack_on_unified)
            .expert_host_memory_mib_parameter_id
            .clear();

        assert!(
            validate_model_configuration(&model(), &split_gguf_configuration(), &release)
                .is_empty()
        );
        assert_eq!(
            messages(validate_hardware_support(
                &pack_on_unified,
                &[&unified],
                &release
            )),
            [
                "configuration \"strata-fixture-split-gguf\" hardware class \"nvidia-unified\" shares host memory with the accelerator, so keeping context in host memory frees nothing; exclude \"kv-resident-tokens\""
            ]
        );
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration(),
                &release
            )),
            [
                "configuration \"strata-nvidia\" runs a single GGUF, whose engine path doesn't keep context in host memory; exclude \"kv-resident-tokens\""
            ]
        );
    }

    #[test]
    fn only_pack_paths_on_dedicated_memory_take_expert_host_memory() {
        let mut unified = vendor_hardware_class("nvidia");
        unified.hardware_class_id = "nvidia-unified".to_owned();
        unified
            .selector
            .as_mut()
            .expect("selector")
            .memory_architecture = AcceleratorMemoryArchitecture::Unified as i32;
        let nvidia = vendor_hardware_class("nvidia");

        assert!(
            validate_hardware_support(&split_gguf_configuration(), &[&nvidia], &release())
                .is_empty()
        );
        assert!(validate_hardware_support(&configuration(), &[&unified], &release()).is_empty());
        assert!(
            validate_hardware_support(&inkling_configuration(), &[&nvidia, &unified], &release())
                .is_empty()
        );
        assert_eq!(
            messages(validate_hardware_support(
                &split_gguf_configuration(),
                &[&nvidia, &unified],
                &release()
            )),
            [
                "configuration \"strata-fixture-split-gguf\" hardware class \"nvidia-unified\" shares host memory with the accelerator, which takes no expert host memory; exclude that parameter"
            ]
        );

        let mut single_gguf = configuration();
        single_gguf.excluded_engine_parameter_ids.clear();
        main_engine(&mut single_gguf).expert_host_memory_mib_parameter_id =
            EXPERT_HOST_MEMORY_MIB_PARAMETER_ID.to_owned();
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &single_gguf,
                &release()
            )),
            [
                "configuration \"strata-nvidia\" runs a single GGUF, whose engine path takes no expert host memory; exclude that parameter"
            ]
        );

        let mut unreferenced = split_gguf_configuration();
        main_engine(&mut unreferenced)
            .expert_host_memory_mib_parameter_id
            .clear();
        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &unreferenced,
                &release()
            )),
            [
                "configuration \"strata-fixture-split-gguf\" must reference every Strata engine parameter it keeps"
            ]
        );
    }

    #[test]
    fn rejects_mismatched_payload() {
        let mut configuration = configuration();
        configuration
            .engine_configuration
            .as_mut()
            .expect("wrapper")
            .configuration = Some(Configuration::Vllm(Default::default()));

        assert_eq!(
            messages(validate_model_configuration(
                &model(),
                &configuration,
                &release()
            )),
            ["configuration \"strata-nvidia\" has a payload that does not match Strata"]
        );
    }

    #[test]
    fn catalog_loads_a_profile_shaped_strata_declaration() {
        let catalog = profile_shaped_catalog();

        let model = catalog
            .list_model_releases()
            .into_iter()
            .find(|model| model.model_id == "fixture-strata-model")
            .expect("Strata model");
        assert_eq!(
            model.configurations[0].engine_configuration,
            configuration().engine_configuration
        );
        let releases = catalog.list_engine_releases();
        assert_eq!(releases[0].parameter_schema, release().parameter_schema);
        assert_eq!(releases[0].storage_bindings, release().storage_bindings);
    }

    #[test]
    fn a_sized_binding_derives_the_expert_cap_and_one_without_sizing_leaves_it_to_strata() {
        let model = CATALOG_MODEL.replace(
            "      derivedParameters:\n        expert-vram-mib: \"${expertVramMib}\"\n",
            "",
        );
        assert_ne!(model, CATALOG_MODEL);

        let error = load_catalog(CATALOG_ENGINE, &model).expect_err("no expert cap");

        assert!(
            format!("{error:#}").contains(
                "profile \"strata-q4\" omits engine parameter \"expert-vram-mib\", which binding \"fixture-strata-artifact\" is sized on hardware class \"nvidia\" but does not derive"
            ),
            "{error:#}"
        );

        let start = CATALOG_MODEL.find("    sizing:\n").expect("sizing block");
        let end = CATALOG_MODEL
            .find("    hardwareSupport:\n")
            .expect("hardware support");
        let not_sized = format!("{}{}", &CATALOG_MODEL[..start], &CATALOG_MODEL[end..]).replace(
            "        evidence:\n          level: FITTED\n          engineReleaseId: \"fixture-strata\"\n          date: 2026-11-01\n        bindingSizing:\n          - bindingId: \"fixture-strata-artifact\"\n",
            "",
        );
        load_catalog(CATALOG_ENGINE, &not_sized).expect("a Strata model without sizing loads");
    }

    #[test]
    fn engine_defaults_launch_one_request_with_the_expert_cap_from_sizing() {
        let catalog = profile_shaped_catalog();

        let launch = launch(&catalog, &[]).expect("Strata launch at engine defaults");

        assert_eq!(
            launch_argv(&launch),
            [
                "/usr/bin/tini",
                "--",
                "/usr/local/bin/dotcore-strata-start",
                "--model",
                "--model-name",
                "fixture-strata-model",
                "--arch",
                "qwen35moe",
                "--mtp",
                "2",
                "--context",
                "32768",
                "--parallel",
                "1",
                "--expert-vram-mib",
                "8192",
                "--port",
                "8080",
            ]
        );
        // 1000 + 10 × 32768 + 8192 MiB of experts on the accelerator; the host pins all experts.
        assert_eq!(
            launch.sizing,
            Some(ResolvedSizing {
                accelerator_memory_bytes: Some(1_000 + 10 * 32_768 + 8_192 * 1_048_576),
                derived_engine_parameter_ids: vec![
                    CONTEXT_PER_REQUEST_PARAMETER_ID.to_owned(),
                    EXPERT_VRAM_MIB_PARAMETER_ID.to_owned(),
                    TOTAL_CONTEXT_PARAMETER_ID.to_owned(),
                ],
                host_memory_bytes: Some(20_000 * 1_048_576),
                claim_while_running: false,
                engine_margin_bytes: None,
                whole_pool_claim: false,
                status: crate::model::engine::test_support::fitted(),
            })
        );
    }

    #[test]
    fn total_context_of_every_parallel_request_launches_with_a_supplied_expert_cap() {
        let catalog = profile_shaped_catalog();

        let launch = launch(
            &catalog,
            &[
                (TOTAL_CONTEXT_PARAMETER_ID, 262_144),
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 131_072),
                (PARALLEL_REQUESTS_PARAMETER_ID, 2),
                (EXPERT_VRAM_MIB_PARAMETER_ID, 4_096),
            ],
        )
        .expect("two requests at their full context");

        assert_eq!(
            launch_flags(&launch),
            [
                ("--context", "131072".to_owned()),
                ("--parallel", "2".to_owned()),
                ("--expert-vram-mib", "4096".to_owned()),
            ]
        );
        assert_eq!(
            launch
                .sizing
                .as_ref()
                .map(|sizing| sizing.derived_engine_parameter_ids.clone()),
            Some(Vec::new())
        );
    }

    #[test]
    fn rejects_a_context_per_request_other_than_the_total_split_among_parallel_requests() {
        let catalog = profile_shaped_catalog();

        for (context_per_request, rejection) in [
            (
                16_384,
                "total context of 65536 tokens is above the 32768 tokens the parallel requests use at this context per request; lower the total context, or raise the parallel requests or the context per request",
            ),
            (
                65_536,
                "context per request of 65536 tokens is above the 32768 tokens one request can use of the total context; lower the context per request or raise the total context",
            ),
        ] {
            assert_eq!(
                launch(
                    &catalog,
                    &[
                        (TOTAL_CONTEXT_PARAMETER_ID, 65_536),
                        (CONTEXT_PER_REQUEST_PARAMETER_ID, context_per_request),
                        (PARALLEL_REQUESTS_PARAMETER_ID, 2),
                    ],
                )
                .expect_err("context per request unlike the split")
                .to_string(),
                format!("engine parameter values can't launch: {rejection}")
            );
        }
    }

    #[test]
    fn a_left_out_context_per_request_splits_the_total_context_among_parallel_requests() {
        let catalog = profile_shaped_catalog();

        let split = launch(
            &catalog,
            &[
                (TOTAL_CONTEXT_PARAMETER_ID, 32_768),
                (PARALLEL_REQUESTS_PARAMETER_ID, 2),
            ],
        )
        .expect("a total context for two requests");
        assert_eq!(
            launch_flags(&split),
            [
                ("--context", "16384".to_owned()),
                ("--parallel", "2".to_owned()),
                ("--expert-vram-mib", "8192".to_owned()),
            ]
        );

        // 32,768 doesn't divide by 3: each request holds 10,922 tokens and sizing counts all 32,768.
        let uneven = launch(
            &catalog,
            &[
                (TOTAL_CONTEXT_PARAMETER_ID, 32_768),
                (PARALLEL_REQUESTS_PARAMETER_ID, 3),
            ],
        )
        .expect("a split rounded down");
        assert_eq!(
            launch_flags(&uneven),
            [
                ("--context", "10922".to_owned()),
                ("--parallel", "3".to_owned()),
                ("--expert-vram-mib", "8192".to_owned()),
            ]
        );
        assert_eq!(
            uneven
                .sizing
                .as_ref()
                .and_then(|sizing| sizing.accelerator_memory_bytes),
            Some(1_000 + 10 * 32_768 + 8_192 * 1_048_576)
        );
        launch(
            &catalog,
            &[
                (TOTAL_CONTEXT_PARAMETER_ID, 32_768),
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 10_922),
                (PARALLEL_REQUESTS_PARAMETER_ID, 3),
            ],
        )
        .expect("the rounded-down split supplied explicitly");
    }

    #[test]
    fn a_left_out_total_context_holds_exactly_the_context_per_request_for_each_parallel_request() {
        let catalog = profile_shaped_catalog();
        let accelerator_memory = |launch: &ResolvedLocalModelDeploymentSnapshot| {
            launch
                .sizing
                .as_ref()
                .and_then(|sizing| sizing.accelerator_memory_bytes)
        };

        // The engine default context per request for each of two requests.
        let doubled = launch(&catalog, &[(PARALLEL_REQUESTS_PARAMETER_ID, 2)])
            .expect("the engine default context per request for two requests");
        assert_eq!(
            launch_flags(&doubled),
            [
                ("--context", "32768".to_owned()),
                ("--parallel", "2".to_owned()),
                ("--expert-vram-mib", "8192".to_owned()),
            ]
        );
        assert_eq!(
            accelerator_memory(&doubled),
            Some(1_000 + 10 * 65_536 + 8_192 * 1_048_576)
        );

        let supplied = launch(
            &catalog,
            &[
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 16_384),
                (PARALLEL_REQUESTS_PARAMETER_ID, 3),
            ],
        )
        .expect("a context per request for three requests");
        assert_eq!(
            launch_flags(&supplied),
            [
                ("--context", "16384".to_owned()),
                ("--parallel", "3".to_owned()),
                ("--expert-vram-mib", "8192".to_owned()),
            ]
        );
        assert_eq!(
            accelerator_memory(&supplied),
            Some(1_000 + 10 * 49_152 + 8_192 * 1_048_576)
        );
    }

    #[test]
    fn rejects_a_total_context_whose_split_exceeds_the_maximum_context() {
        let catalog = profile_shaped_catalog();

        assert_eq!(
            launch(
                &catalog,
                &[
                    (TOTAL_CONTEXT_PARAMETER_ID, 1_048_576),
                    (PARALLEL_REQUESTS_PARAMETER_ID, 2),
                ],
            )
            .expect_err("half the total context above the maximum context")
            .to_string(),
            "engine parameter values can't launch: total context of 1048576 tokens is above the 524288 tokens the parallel requests use at this context per request; lower the total context, or raise the parallel requests or the context per request"
        );
    }

    #[test]
    fn an_inkling_configuration_claims_its_memory_while_running_in_every_mode() {
        let catalog = load_catalog(CATALOG_ENGINE, INKLING_CATALOG_MODEL).expect("Inkling catalog");
        let model_id = CatalogModelId("fixture-inkling".to_owned());
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );

        // By context it asks for the engine's default context per request; in full GPU, for the
        // maximum context, which the engine lowers to what fits.
        for (mode, context) in [
            (MemoryMode::ByContext, "32768"),
            (MemoryMode::FullGpu, "1048576"),
        ] {
            let configuration = apply_profile_defaults(
                &catalog,
                &model_id,
                "inkling",
                &LocalModelDeploymentConfiguration {
                    memory_mode: Some(mode.to_proto()),
                    ..Default::default()
                },
            )
            .expect("profile defaults");
            let launch = resolve_local_launch(
                &catalog,
                &model_id,
                "inkling",
                &configuration,
                &target,
                &inventory,
                None,
            )
            .and_then(|resolution| resolution.into_snapshot())
            .unwrap_or_else(|error| panic!("{mode:?} Inkling launch: {error:#}"));

            assert_eq!(
                launch.sizing.as_ref().map(|sizing| (
                    sizing.claim_while_running,
                    sizing.whole_pool_claim,
                    sizing.accelerator_memory_bytes
                )),
                Some((true, true, Some(34_190_917_632))),
                "{mode:?}"
            );
            let argv = launch_argv(&launch);
            let position = argv
                .iter()
                .position(|argument| *argument == "--context")
                .expect("context in the launch plan");
            assert_eq!(
                argv[position..position + 4],
                ["--context", context, "--parallel", "1"]
            );
        }
    }

    /// Resolves the Glimmer fixture on an NVIDIA target with its vision option as given.
    fn glimmer_launch(mode: MemoryMode, vision: bool) -> ResolvedLocalModelDeploymentSnapshot {
        let catalog = crate::model::engine::test_support::strata::load_glimmer_catalog();
        let model_id = CatalogModelId("fixture-glimmer".to_owned());
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let configuration = apply_profile_defaults(
            &catalog,
            &model_id,
            "glimmer",
            &LocalModelDeploymentConfiguration {
                memory_mode: Some(mode.to_proto()),
                option_overrides: vec![vision_option(vision)],
                ..Default::default()
            },
        )
        .expect("profile defaults");

        resolve_local_launch(
            &catalog,
            &model_id,
            "glimmer",
            &configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.into_snapshot())
        .expect("Glimmer launch")
    }

    /// The vision option's resolved values.
    fn vision_option(enabled: bool) -> ModelOptionValues {
        ModelOptionValues {
            option_id: "vision".to_owned(),
            values: vec![ModelOptionParameterValue {
                parameter_id: "enabled".to_owned(),
                value: Some(model_option_parameter_value::Value::Boolean(enabled)),
            }],
        }
    }

    /// Loads the profile-shaped engine and model with the shared hardware classes.
    fn profile_shaped_catalog() -> dotcore_catalog::Catalog {
        load_catalog(CATALOG_ENGINE, CATALOG_MODEL).expect("Strata catalog")
    }

    /// Resolves the profile on an NVIDIA target with the supplied engine parameter values after
    /// the profile and engine defaults fill the rest, as the controller does.
    fn launch(
        catalog: &dotcore_catalog::Catalog,
        values: &[(&str, u64)],
    ) -> Result<ResolvedLocalModelDeploymentSnapshot, ModelLaunchResolutionError> {
        let model_id = CatalogModelId("fixture-strata-model".to_owned());
        let configuration = apply_profile_defaults(
            catalog,
            &model_id,
            "strata-q4",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "fixture-strata-artifact".to_owned(),
                engine_parameter_values: Some(unsigned_parameter_values(values.iter().copied())),
                ..Default::default()
            },
        )?;
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );

        resolve_local_launch(
            catalog,
            &model_id,
            "strata-q4",
            &configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
    }

    /// Literal arguments of the launch plan, without the model binding.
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

    /// Context per request, parallel request and expert cap options of the launch plan, each with
    /// its value.
    fn launch_flags(launch: &ResolvedLocalModelDeploymentSnapshot) -> Vec<(&'static str, String)> {
        let argv = launch_argv(launch);
        ["--context", "--parallel", "--expert-vram-mib"]
            .into_iter()
            .map(|flag| {
                let position = argv
                    .iter()
                    .position(|argument| *argument == flag)
                    .unwrap_or_else(|| panic!("{flag} in the launch plan"));
                (flag, argv[position + 1].to_owned())
            })
            .collect()
    }

    fn messages(errors: Vec<anyhow::Error>) -> Vec<String> {
        errors.into_iter().map(|error| error.to_string()).collect()
    }

    fn parameter<'a>(
        release: &'a mut EngineRelease,
        parameter_id: &str,
    ) -> &'a mut ParameterDefinition {
        release
            .parameter_schema
            .as_mut()
            .expect("schema")
            .parameters
            .iter_mut()
            .find(|definition| definition.parameter_id == parameter_id)
            .expect("parameter")
    }

    fn unsigned(minimum: u64, maximum: Option<u64>, unit: &str) -> ParameterType {
        ParameterType::UnsignedInteger(UnsignedIntegerParameterSchema {
            minimum,
            maximum,
            unit: unit.to_owned(),
            default_value: None,
            memory_pool: None,
        })
    }

    fn file_source(path: &str) -> HuggingFaceArtifactSource {
        HuggingFaceArtifactSource {
            repository: "example/weights".to_owned(),
            revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            content: Some(HuggingFaceContent::File(HuggingFaceFileArtifact {
                path: path.to_owned(),
                provenance_digest: "0".repeat(64),
            })),
        }
    }

    fn snapshot_files(
        source: &mut Option<HuggingFaceArtifactSource>,
    ) -> &mut Vec<HuggingFaceSnapshotFile> {
        match source.as_mut().and_then(|source| source.content.as_mut()) {
            Some(HuggingFaceContent::Snapshot(snapshot)) => &mut snapshot.files,
            _ => panic!("snapshot source"),
        }
    }

    fn fixed_settings(
        configuration: &mut ModelEngineConfiguration,
    ) -> &mut StrataFixedModelSettings {
        match configuration
            .engine_configuration
            .as_mut()
            .and_then(|wrapper| wrapper.configuration.as_mut())
        {
            Some(Configuration::Strata(payload)) => {
                payload.fixed_settings.as_mut().expect("fixed settings")
            }
            _ => panic!("Strata payload"),
        }
    }

    fn main_engine(configuration: &mut ModelEngineConfiguration) -> &mut StrataMainEngine {
        match fixed_settings(configuration).engine_path.as_mut() {
            Some(EnginePath::MainEngine(main)) => main,
            _ => panic!("main engine settings"),
        }
    }

    /// Validates `configuration` against `engine` without the parameters it excludes, as the
    /// catalog hands a configuration its release.
    fn validate_model_configuration(
        model: &Model,
        configuration: &ModelEngineConfiguration,
        engine: &EngineRelease,
    ) -> Vec<anyhow::Error> {
        let mut engine = engine.clone();
        if let Some(schema) = engine.parameter_schema.as_mut() {
            schema.parameters.retain(|parameter| {
                !configuration
                    .excluded_engine_parameter_ids
                    .contains(&parameter.parameter_id)
            });
        }
        super::validate_model_configuration(model, configuration, &engine)
    }

    /// An Inkling model for [`CATALOG_ENGINE`] without sizing: profile `inkling` runs one pack on
    /// the Inkling engine.
    const INKLING_CATALOG_MODEL: &str = r#"
modelId: "fixture-inkling"
displayName: "Fixture Inkling"
version: "1"
maximumContextTokens: 1048576
artifacts:
  - artifactId: "fixture-inkling-pack"
    weightQuantization: "SQ-10"
    source:
      repository: "dotcore/fixture-inkling"
      revision: "0123456789abcdef0123456789abcdef01234567"
      snapshot:
        files:
          - path: "SQ-10.strata"
            provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82"
auxiliaryArtifacts:
  - auxiliaryArtifactId: "fixture-tokenizer"
    source:
      repository: "dotcore/fixture-inkling"
      revision: "0123456789abcdef0123456789abcdef01234567"
      snapshot:
        files:
          - path: "chat_template.jinja"
            provenanceDigest: "53a9035f3255945704b5857657cfb00c1165090c0641c4f782a0cbf268cc16dc"
          - path: "tokenizer.json"
            provenanceDigest: "7f332727f9a3f093dd452a39cc978e6757627e5dad1b0673aa4e75174f236dd6"
configurations:
  - configurationId: "strata-inkling"
    excludedEngineParameterIds: ["expert-vram-mib", "expert-host-memory-mib"]
    engineLineId: "fixture-strata"
    artifactBindings:
      - { bindingId: "fixture-inkling-pack", modelArtifactId: "fixture-inkling-pack", auxiliaryArtifactIds: ["fixture-tokenizer"] }
    hardwareSupport:
      - hardwareClassId: "nvidia"
    engineConfiguration:
      engineKind: "ENGINE_KIND_STRATA"
      strata:
        fixedSettings:
          inklingEngine: { tokenizerAuxiliaryArtifactId: "fixture-tokenizer" }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities:
      supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"]
profiles:
  - profileId: "inkling"
    displayName: "Inkling"
    description: "Runs the fixture on the Inkling engine."
    configurationIds: ["strata-inkling"]
    defaultModelArtifactBindingId: "fixture-inkling-pack"
    engineParameterDefaults: {}
"#;
}
