//! The behavior every supported inference engine provides, and the single list of those engines.
//!
//! Each engine package (llama.cpp, vLLM, ninfer, Strata, oMLX, Basalt) describes itself once: how
//! its catalog declarations are validated, how options become a launch plan and container workload,
//! how readiness is probed, and which transport reaches it. Catalog validation, deployment
//! realization, and the engine integration registry all look engines up here by kind, so adding
//! an engine means adding its package and one entry to the list.

use std::{collections::BTreeSet, sync::Arc};

use dotcore_artifact::PreparedModelArtifacts;
use dotcore_catalog::launch_rejection::LaunchRejection;
use dotcore_domain::{Accelerator, WorkloadArtifactKind};
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineParameterSchema, EngineRelease, HardwareClass, InferenceRequestKind, Model,
        ModelArtifactBinding, ModelEngineConfiguration, ModelOptionValues, ParameterValues,
        ThinkingEffort, UnsignedIntegerParameterSchema, parameter_definition,
    },
    engine::v1::{EngineKind, ResolvedEngineModelState},
    model::v1::{PortableModelLaunchPlan, ResolvedLocalModelDeploymentSnapshot},
    telemetry::record::v1::{ContextValueSource, startup::EngineFigures},
};
use dotcore_runtime::{ExecutionTarget, LoopbackEndpoint, WorkloadSpec};

use super::{
    EngineSettings, basalt, llama_cpp, ninfer, omlx,
    option_realization::ResolvedEngineSelection,
    started_context::StartupOutput,
    startup_facts::StartupFactExtractor,
    startup_refusal::StartupRefusal,
    strata,
    thinking::{self, TemplateSettings, ThinkingChoice},
    vllm,
};
use crate::{
    inference::{
        EngineBindingError, EngineReadinessProbe, EngineTransportFactory, InferenceFuture,
        ReportedContext, StartedContextReadError,
    },
    model::engine::resolved_launch::ResolvedModelLaunch,
};

/// Every supported engine, keyed by its unique engine kind.
pub(crate) static ENGINES: [&dyn EngineDefinition; 6] = [
    &llama_cpp::LlamaCpp,
    &vllm::Vllm,
    &ninfer::Ninfer,
    &strata::Strata,
    &omlx::Omlx,
    &basalt::Basalt,
];

/// Stateless, engine-owned behavior selected by engine kind.
pub(crate) trait EngineDefinition: Send + Sync {
    fn kind(&self) -> EngineKind;

    /// Engine name used in diagnostics, for example `llama.cpp`.
    fn name(&self) -> &'static str;

    /// Inference request kinds the engine serves; catalog configurations of this engine and its
    /// loopback bindings accept only these.
    fn request_kinds(&self) -> &'static [InferenceRequestKind];

    fn validate_engine_release(&self, engine: &EngineRelease) -> Vec<anyhow::Error>;

    fn validate_model_configuration(
        &self,
        model: &Model,
        configuration: &ModelEngineConfiguration,
        engine: &EngineRelease,
    ) -> Vec<anyhow::Error>;

    /// Checks the accelerator vendors the configuration's supported hardware classes select
    /// against the vendors the engine runs on, and the parameters the configuration keeps from the
    /// release against the memory those classes have.
    fn validate_hardware_support(
        &self,
        configuration: &ModelEngineConfiguration,
        hardware_classes: &[&HardwareClass],
        engine: &EngineRelease,
    ) -> Vec<anyhow::Error>;

    /// Writes a request's thinking choice as the chat template settings the engine takes. Most
    /// engines take the shared form.
    fn thinking_template_settings(&self, choice: ThinkingChoice<'_>) -> TemplateSettings {
        thinking::template_settings(choice)
    }

    /// Template values of a configuration's thinking effort levels the engine's writer can't send,
    /// in declaration order. Engines that pass template values through unchanged carry them all.
    fn uncarried_thinking_values<'a>(&self, _effort: &'a ThinkingEffort) -> Vec<&'a str> {
        Vec::new()
    }

    /// Whether a configuration with these settings can't use more than one request's context in
    /// total, so its derived total stops at the maximum context; glue for what the release's
    /// context behavior can't express per configuration.
    fn derived_total_capped_at_maximum_context(&self, _settings: EngineSettings<'_>) -> bool {
        false
    }

    /// Whether the context of an engine path with these settings takes more memory after it is
    /// ready, so its ready reading cannot establish what the context needs; glue for what the
    /// release's declaration can't express per configuration.
    fn grows_after_ready(&self, _settings: EngineSettings<'_>) -> bool {
        false
    }

    /// Whether a by-context launch of the configuration with these option values may take part of
    /// its estimate only after it is ready, so the estimate stays claimed for the deployment's
    /// whole life. An engine path that grows always does; one that only loads an enabled option
    /// on first use does too, while its ready reading can still be sized from.
    fn claims_while_running(
        &self,
        configuration: &ModelEngineConfiguration,
        _accelerator: Option<Accelerator>,
        _has_sizing_record: bool,
        _option_values: &[ModelOptionValues],
    ) -> bool {
        self.grows_after_ready(EngineSettings::Configuration(configuration))
    }

    /// Whether the engine grows its context into free memory after it is ready in full GPU.
    /// For such engines, the ready reading cannot establish what the full context needs.
    fn grows_after_ready_in_full_gpu(&self) -> bool {
        false
    }

    /// Whether an engine with these settings picks each request's context limit in full GPU.
    /// Otherwise a deployment without a limit uses the release default, capped by maximum context.
    fn sizes_context_per_request(&self, _settings: EngineSettings<'_>) -> bool {
        true
    }

    /// Whether this configuration can only cap individual requests, without guaranteeing
    /// a total or a full window for every slot.
    fn request_cap_only(&self, _settings: EngineSettings<'_>) -> bool {
        false
    }

    /// Whether a by-context launch needs the catalog's sizing, because the engine is told a memory
    /// figure only sizing gives. A configuration that isn't sized then deploys in full GPU.
    fn by_context_needs_sizing(&self) -> bool {
        false
    }

    /// Rejects complete engine parameter values by the engine's own launch limits, beyond the
    /// context behavior's checks and each value's range. Launch resolution applies it after sizing
    /// derivations.
    fn validate_parameter_values(&self, _values: &ParameterValues) -> Result<(), LaunchRejection> {
        Ok(())
    }

    /// Selects the concrete engine state and artifacts for a configuration's option values.
    fn realize_model(
        &self,
        model: &Model,
        configuration: &ModelEngineConfiguration,
        binding: &ModelArtifactBinding,
        option_values: &[ModelOptionValues],
    ) -> anyhow::Result<ResolvedEngineSelection>;

    /// Sets of auxiliary artifacts the configuration's options can add to one launch, one set per
    /// combination and the empty set for a launch that selects none. A launch realizes the binding's
    /// declared artifacts plus one of these sets, so a binding whose configuration offers several
    /// sets has several measurement series. Engines whose options add no auxiliary artifact answer
    /// with the single empty set.
    fn selectable_auxiliary_artifact_sets(
        &self,
        _configuration: &ModelEngineConfiguration,
    ) -> Vec<BTreeSet<String>> {
        vec![BTreeSet::new()]
    }

    fn validate_snapshot(
        &self,
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> anyhow::Result<()>;

    fn translate(
        &self,
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
        custom: &[String],
    ) -> anyhow::Result<PortableModelLaunchPlan>;

    /// Whether the snapshot's custom arguments keep active requests' context in host memory, which
    /// only the engine can read from its own flags.
    fn custom_arguments_hold_context_in_host(
        &self,
        _snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> bool {
        false
    }

    /// Executable artifact kinds this engine's workloads can launch from.
    fn artifact_kinds(&self) -> &'static [WorkloadArtifactKind];

    fn workload(
        &self,
        model: &ResolvedModelLaunch,
        target: &ExecutionTarget,
        artifacts: &PreparedModelArtifacts,
    ) -> anyhow::Result<WorkloadSpec>;

    /// Returns the probe that tells when the service is ready under `served_model_id`.
    fn readiness_probe(
        &self,
        endpoint: LoopbackEndpoint,
        served_model_id: String,
        resolved_engine_state: &ResolvedEngineModelState,
    ) -> Arc<dyn EngineReadinessProbe>;

    /// Reads what the engine reports about the context it started with, from its service on
    /// `endpoint` or its startup `output`, once it is ready. It answers only figures the engine
    /// itself reports, in tokens. The adapter may normalize engine figures; the shared reader
    /// fills missing values using the release's context behavior.
    fn started_context<'a>(
        &'a self,
        _endpoint: LoopbackEndpoint,
        _snapshot: &'a ResolvedLocalModelDeploymentSnapshot,
        _output: &'a dyn StartupOutput,
    ) -> InferenceFuture<'a, Result<ReportedContext, StartedContextReadError>> {
        Box::pin(std::future::ready(Ok(ReportedContext::default())))
    }

    /// How the adapter obtained the total it returns as part of a context report.
    fn reported_total_context_source(
        &self,
        _snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> ContextValueSource {
        ContextValueSource::EngineReported
    }

    /// Rejects resolved engine state this engine cannot bind a service with.
    fn validate_binding_state(
        &self,
        _resolved_engine_state: &ResolvedEngineModelState,
    ) -> Result<(), EngineBindingError> {
        Ok(())
    }

    /// Returns the transport that reaches this engine's service on a loopback port.
    fn transport_factory(&self) -> Arc<dyn EngineTransportFactory>;

    /// Returns the parser for engine-reported startup memory facts, when the engine has one.
    fn startup_fact_extractor(&self) -> Option<&dyn StartupFactExtractor> {
        None
    }

    /// Reads the figures a ready engine reports about its own start from its service on
    /// `endpoint`, for its launch record; none for an engine that doesn't report them this way.
    /// The read runs apart from readiness and never holds up serving.
    fn reported_figures(
        &self,
        _endpoint: LoopbackEndpoint,
        _snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> Option<InferenceFuture<'static, Option<EngineFigures>>> {
        None
    }

    /// Recognizes the engine's own reason for stopping during startup in its output, in
    /// chronological order with one entry per line. Returns none when no known reason is found.
    fn startup_refusal(&self, _output: &str) -> Option<StartupRefusal> {
        None
    }
}

/// A custom argument the operator supplied that the engine integration cannot accept: either it
/// sets the same option from the resolved configuration, or the engine takes no custom arguments.
/// It names only the flag, because the argument's value may be sensitive.
#[derive(Debug, thiserror::Error)]
pub struct CustomArgumentConflict {
    engine: &'static str,
    flag: String,
    engine_takes_none: bool,
}

impl CustomArgumentConflict {
    /// The argument collides with an option the engine integration sets itself.
    pub(crate) fn new(engine: &'static str, token: &str) -> Self {
        Self {
            engine,
            flag: custom_argument_flag(token).to_owned(),
            engine_takes_none: false,
        }
    }

    /// The engine accepts no custom arguments at all.
    pub(crate) fn unsupported(engine: &'static str, token: &str) -> Self {
        Self {
            engine_takes_none: true,
            ..Self::new(engine, token)
        }
    }
}

impl std::fmt::Display for CustomArgumentConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.engine_takes_none {
            write!(
                f,
                "{} takes no custom arguments, but got {:?}",
                self.engine, self.flag
            )
        } else {
            write!(
                f,
                "{} custom argument {:?} conflicts with resolved settings",
                self.engine, self.flag
            )
        }
    }
}

/// Returns the flag part of a custom argument token, without any `=value` suffix.
pub(crate) fn custom_argument_flag(token: &str) -> &str {
    token.split_once('=').map_or(token, |(flag, _)| flag)
}

/// Returns the engine declared with the given raw engine kind, if it is supported.
pub(crate) fn definition(kind: i32) -> Option<&'static dyn EngineDefinition> {
    ENGINES
        .iter()
        .copied()
        .find(|engine| EngineKind::try_from(kind) == Ok(engine.kind()))
}

/// Returns the range an unsigned engine parameter of the schema accepts, or none when the schema
/// doesn't declare it as unsigned.
pub(crate) fn unsigned_parameter_range<'a>(
    schema: &'a EngineParameterSchema,
    parameter_id: &str,
) -> Option<&'a UnsignedIntegerParameterSchema> {
    schema
        .parameters
        .iter()
        .find(|definition| definition.parameter_id == parameter_id)
        .and_then(|definition| match definition.parameter_type.as_ref() {
            Some(parameter_definition::ParameterType::UnsignedInteger(range)) => Some(range),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn engine_kinds_are_unique_and_specified() {
        let kinds = ENGINES
            .iter()
            .map(|engine| engine.kind())
            .collect::<BTreeSet<_>>();

        assert_eq!(kinds.len(), ENGINES.len());
        assert!(!kinds.contains(&EngineKind::Unspecified));
    }

    #[test]
    fn definition_selects_each_engine_and_rejects_unknown_kinds() {
        for kind in [
            EngineKind::LlamaCpp,
            EngineKind::Vllm,
            EngineKind::Ninfer,
            EngineKind::Strata,
            EngineKind::Omlx,
            EngineKind::Basalt,
        ] {
            assert_eq!(
                definition(kind as i32).map(|engine| engine.kind()),
                Some(kind)
            );
        }
        assert!(definition(EngineKind::Unspecified as i32).is_none());
        assert!(definition(i32::MAX).is_none());
    }

    #[test]
    fn engines_declare_the_artifact_kinds_they_launch_from() {
        for engine in ENGINES {
            let expected: &[WorkloadArtifactKind] = match engine.kind() {
                EngineKind::LlamaCpp => &[WorkloadArtifactKind::Oci, WorkloadArtifactKind::Nix],
                EngineKind::Omlx => &[WorkloadArtifactKind::Nix],
                _ => &[WorkloadArtifactKind::Oci],
            };
            assert_eq!(engine.artifact_kinds(), expected, "{}", engine.name());
        }
    }
}
