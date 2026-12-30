//! The context behavior of one engine configuration, read once from its release's declaration with
//! the engine's glue applied.
//!
//! Resolution, sizing and launch checks hold one of these per selection instead of reading the
//! declaration again, so every reader sees the same behavior and a declaration that can't be read
//! fails the selection once. A resolved snapshot gets the same behavior from the schema and engine
//! state it retains.

use dotcore_catalog::{
    context_behavior::{ContextBehavior, ContextBehaviorError, ContextValues},
    launch_rejection::LaunchRejection,
    shared_parameters::{self, maximum_context_tokens},
};
use dotcore_domain::Accelerator;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineParameterSchema, EngineRelease, Model, ModelEngineConfiguration, ModelOptionValues,
        ParameterValue, ParameterValues,
    },
    engine::v1::ResolvedEngineModelState,
    model::v1::ResolvedLocalModelDeploymentSnapshot,
};

use super::definition;

/// One engine configuration's context behavior, with the schema and maximum context its checks
/// read. An unsupported engine kind answers as an engine with no glue, by the engine definition's
/// defaults.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EngineContext {
    kind: i32,
    behavior: ContextBehavior,
    schema: EngineParameterSchema,
    maximum_context_tokens: u32,
    full_gpu_default_context_tokens_per_request: Option<u32>,
    sizes_context_per_request: bool,
    pub(crate) request_cap_only: bool,
}

impl EngineContext {
    /// Reads the context of a model's configuration on an engine release of raw kind `kind` with
    /// parameter schema `schema`.
    pub(crate) fn for_configuration(
        kind: i32,
        model: &Model,
        configuration: &ModelEngineConfiguration,
        schema: &EngineParameterSchema,
    ) -> Result<Self, ContextBehaviorError> {
        Ok(Self {
            kind,
            behavior: with_glue(
                kind,
                EngineSettings::Configuration(configuration),
                ContextBehavior::from_schema(schema)?,
            ),
            schema: schema.clone(),
            maximum_context_tokens: maximum_context_tokens(model, configuration),
            full_gpu_default_context_tokens_per_request: configuration
                .full_gpu_default_context_tokens_per_request,
            request_cap_only: Self::configuration_request_cap_only(kind, configuration),
            sizes_context_per_request: definition::definition(kind).is_none_or(|engine| {
                engine.sizes_context_per_request(EngineSettings::Configuration(configuration))
            }),
        })
    }

    pub(crate) fn configuration_request_cap_only(
        kind: i32,
        configuration: &ModelEngineConfiguration,
    ) -> bool {
        definition::definition(kind).is_some_and(|engine| {
            engine.request_cap_only(EngineSettings::Configuration(configuration))
        })
    }

    /// Whether the context of a configuration's engine path, on the engine of raw kind `kind`,
    /// takes more memory after it is ready. A ready reading cannot size that growth.
    pub(crate) fn configuration_grows_after_ready(
        kind: i32,
        configuration: &ModelEngineConfiguration,
    ) -> bool {
        definition::definition(kind).is_some_and(|engine| {
            engine.grows_after_ready(EngineSettings::Configuration(configuration))
        })
    }

    /// Whether a by-context launch of a configuration with these option values, on the engine of
    /// raw kind `kind`, keeps its estimate claimed for the deployment's whole life.
    pub(crate) fn claims_while_running(
        kind: i32,
        configuration: &ModelEngineConfiguration,
        accelerator: Option<Accelerator>,
        has_sizing_record: bool,
        option_values: &[ModelOptionValues],
    ) -> bool {
        definition::definition(kind).is_some_and(|engine| {
            engine.claims_while_running(
                configuration,
                accelerator,
                has_sizing_record,
                option_values,
            )
        })
    }

    /// Whether this engine grows its context after readiness in full GPU.
    /// Sizing excludes these launches because their initial allocation can grow under load.
    pub(crate) fn full_gpu_grows_after_ready(kind: i32) -> bool {
        definition::definition(kind).is_some_and(|engine| engine.grows_after_ready_in_full_gpu())
    }

    /// Whether a by-context launch on the engine needs the catalog's sizing.
    pub(crate) fn by_context_needs_sizing(&self) -> bool {
        definition::definition(self.kind).is_some_and(|engine| engine.by_context_needs_sizing())
    }

    pub(crate) fn behavior(&self) -> &ContextBehavior {
        &self.behavior
    }

    /// Largest context one request may use: the model's maximum, or the configuration's lower one.
    pub(crate) fn maximum_context_tokens(&self) -> u64 {
        u64::from(self.maximum_context_tokens)
    }

    /// The context values of engine parameter values, parallel requests left out at the engine
    /// default.
    pub(crate) fn values(&self, values: &ParameterValues) -> ContextValues {
        ContextValues::read(&self.schema, values)
    }

    /// Context values resolution derives for values that leave them out.
    pub(crate) fn derived_context_values(&self, values: &ParameterValues) -> Vec<ParameterValue> {
        if self.request_cap_only {
            // The model-local override belongs to full GPU only.
            return shared_parameters::full_gpu_context_values(
                &self.schema,
                values,
                self.maximum_context_tokens,
                &self.behavior,
                false,
                None,
            );
        }
        shared_parameters::derived_context_values(
            &self.schema,
            values,
            self.maximum_context_tokens,
            &self.behavior,
        )
    }

    /// Context values resolution derives for values that leave them out in full GPU, where the
    /// engine sizes its own memory. Only an engine that can't pick each request's context itself
    /// gets the default context per request.
    pub(crate) fn full_gpu_context_values(&self, values: &ParameterValues) -> Vec<ParameterValue> {
        shared_parameters::full_gpu_context_values(
            &self.schema,
            values,
            self.maximum_context_tokens,
            &self.behavior,
            self.sizes_context_per_request,
            self.full_gpu_default_context_tokens_per_request,
        )
    }

    /// Rejects complete engine parameter values a launch can't start: the context behavior's
    /// checks, then the engine's own launch limits.
    pub(crate) fn check_launch(&self, values: &ParameterValues) -> Result<(), LaunchRejection> {
        self.behavior
            .check_launch(&self.values(values), self.maximum_context_tokens())?;
        definition::definition(self.kind)
            .map_or(Ok(()), |engine| engine.validate_parameter_values(values))
    }
}

/// Whether the retained engine settings give a limit for one request but no pool total.
pub(super) fn request_cap_only(snapshot: &ResolvedLocalModelDeploymentSnapshot) -> bool {
    snapshot
        .resolved_engine_state
        .as_ref()
        .is_some_and(|state| {
            definition::definition(state.engine_kind)
                .is_some_and(|engine| engine.request_cap_only(EngineSettings::Resolved(state)))
        })
}

/// Reads the context behavior a resolved snapshot retains, with the engine's glue applied from its
/// resolved engine state.
pub(crate) fn snapshot_context_behavior(
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<ContextBehavior, ContextBehaviorError> {
    let schema = snapshot
        .engine_parameter_schema
        .as_ref()
        .ok_or(ContextBehaviorError::Missing)?;
    let kind = snapshot
        .engine_artifact
        .as_ref()
        .map_or(0, |artifact| artifact.engine_kind);
    let behavior = ContextBehavior::from_schema(schema)?;
    Ok(match snapshot.resolved_engine_state.as_ref() {
        Some(state) => with_glue(kind, EngineSettings::Resolved(state), behavior),
        None => behavior,
    })
}

/// The host cache parameter an engine release's context behavior names, which no glue changes;
/// none when it names none or its declaration can't be read.
pub(crate) fn release_host_cache_parameter_id(release: &EngineRelease) -> Option<String> {
    let schema = release.parameter_schema.as_ref()?;
    ContextBehavior::from_schema(schema)
        .ok()?
        .host_cache_parameter_id()
        .map(str::to_owned)
}

/// Where an engine reads the settings its context glue depends on.
pub(crate) enum EngineSettings<'a> {
    /// A catalog configuration's typed engine payload.
    Configuration(&'a ModelEngineConfiguration),

    /// A resolved snapshot's engine state.
    Resolved(&'a ResolvedEngineModelState),
}

/// The behavior with the glue of the engine of raw kind `kind` for its settings.
fn with_glue(
    kind: i32,
    settings: EngineSettings<'_>,
    behavior: ContextBehavior,
) -> ContextBehavior {
    match definition::definition(kind) {
        Some(engine) if engine.derived_total_capped_at_maximum_context(settings) => {
            behavior.with_derived_total_capped_at_maximum()
        }
        _ => behavior,
    }
}
