//! Inference-owned engine integrations.

mod context;
mod declaration;
mod definition;
mod instruction_roles;
mod probe;
mod realization;
mod registry;
mod speculative_draft;
mod split_gguf;
pub(crate) mod startup_facts;
pub(crate) mod startup_refusal;

pub(crate) use context::{
    EngineContext, EngineSettings, release_host_cache_parameter_id, snapshot_context_behavior,
};
pub use declaration::EngineFacade;
pub(crate) use definition::{
    CustomArgumentConflict, custom_argument_flag, unsigned_parameter_range,
    unsigned_parameter_value,
};
pub(crate) use realization::{realize_model, validate_snapshot};
pub(crate) use registry::{
    EngineIntegrationError, EngineIntegrationRegistry, EngineTransportFactories,
};

pub(crate) mod llama_cpp;
pub(crate) mod loopback_http;
pub(crate) mod ninfer;
pub(crate) mod omlx;
pub(crate) mod openai_compatible_transport;
pub(crate) mod strata;
mod system_one_transport;
pub(crate) mod vllm;

static ENGINE_FACADE: EngineFacade = EngineFacade;

/// Returns the backend's static engine declaration validator.
pub fn declaration_validator() -> &'static dyn dotcore_catalog::EngineDeclarationValidator {
    &ENGINE_FACADE
}

/// Returns the sets of auxiliary artifacts a configuration's options can add for a raw engine kind,
/// or none for an unsupported kind.
pub(crate) fn selectable_auxiliary_artifact_sets(
    kind: i32,
    configuration: &dotcore_proto::dotcore::catalog::v1::ModelEngineConfiguration,
) -> Option<Vec<std::collections::BTreeSet<String>>> {
    definition::definition(kind)
        .map(|engine| engine.selectable_auxiliary_artifact_sets(configuration))
}

/// Returns the executable artifact kinds the engine of a raw engine kind launches from, or none
/// for an unsupported kind.
pub(crate) fn engine_artifact_kinds(kind: i32) -> &'static [dotcore_domain::WorkloadArtifactKind] {
    definition::definition(kind).map_or(&[], |engine| engine.artifact_kinds())
}

/// Returns whether the deployments of the engine of a raw engine kind grow into their estimate
/// after they are ready; an unsupported kind doesn't.
pub(crate) fn grows_into_estimate_after_ready(kind: i32) -> bool {
    definition::definition(kind).is_some_and(|engine| engine.grows_into_estimate_after_ready())
}
