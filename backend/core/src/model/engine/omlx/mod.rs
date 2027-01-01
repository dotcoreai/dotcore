//! The oMLX engine: catalog declaration validation, launch-plan translation, native Nix workload
//! materialization, loopback readiness probing, loopback inference binding, and startup refusals.
//!
//! oMLX serves MLX-format weights from one pinned Hugging Face snapshot on an Apple Silicon Mac as
//! a native host process, started through its package launcher, which writes oMLX's own settings
//! into the workload's working directory. oMLX manages its own memory under a whole-process
//! ceiling derived from the deployment's estimate, and grows into that estimate as requests arrive.
//! Callers reach it only through its engine definition.

mod binding;
mod declaration;
mod plan;
mod readiness;
mod realization;
mod startup_refusal;
mod workload;

use std::sync::Arc;

use dotcore_artifact::PreparedModelArtifacts;
use dotcore_domain::WorkloadArtifactKind;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineRelease, HardwareClass, InferenceRequestKind, Model, ModelArtifactBinding,
        ModelEngineConfiguration, ModelOptionValues,
    },
    engine::v1::{EngineKind, ResolvedEngineModelState},
    model::v1::{PortableModelLaunchPlan, ResolvedLocalModelDeploymentSnapshot},
};
use dotcore_runtime::{ExecutionTarget, LoopbackEndpoint, WorkloadSpec};

use super::{
    EngineSettings,
    definition::{CustomArgumentConflict, EngineDefinition},
    option_realization::ResolvedEngineSelection,
    started_context::StartupOutput,
    startup_refusal::StartupRefusal,
};
use crate::{
    inference::{
        EngineReadinessProbe, EngineTransportFactory, InferenceFuture, ReportedContext,
        StartedContextReadError,
    },
    model::engine::resolved_launch::ResolvedModelLaunch,
};
#[cfg(test)]
pub(crate) use plan::translate;
#[cfg(test)]
pub(crate) use realization::realize_model;

/// The oMLX engine.
pub(crate) struct Omlx;

/// Inference request kinds oMLX serves: chat only.
const REQUEST_KINDS: &[InferenceRequestKind] = &[InferenceRequestKind::Chat];

impl EngineDefinition for Omlx {
    fn kind(&self) -> EngineKind {
        EngineKind::Omlx
    }

    fn name(&self) -> &'static str {
        "oMLX"
    }

    fn request_kinds(&self) -> &'static [InferenceRequestKind] {
        REQUEST_KINDS
    }

    fn validate_engine_release(&self, engine: &EngineRelease) -> Vec<anyhow::Error> {
        declaration::validate_engine_release(engine)
    }

    fn validate_model_configuration(
        &self,
        model: &Model,
        configuration: &ModelEngineConfiguration,
        engine: &EngineRelease,
    ) -> Vec<anyhow::Error> {
        declaration::validate_model_configuration(model, configuration, engine)
    }

    fn validate_hardware_support(
        &self,
        configuration: &ModelEngineConfiguration,
        hardware_classes: &[&HardwareClass],
        _engine: &EngineRelease,
    ) -> Vec<anyhow::Error> {
        declaration::validate_hardware_support(configuration, hardware_classes)
    }

    /// oMLX allocates its KV cache and prompt cache as requests arrive, so a ready deployment holds
    /// only its weights until load fills the rest of its estimate.
    fn grows_after_ready(&self, _settings: EngineSettings<'_>) -> bool {
        true
    }

    /// oMLX caps each request at the context it is given and never fits one to memory, so left
    /// empty it would advertise the model's maximum, which a Mac may not hold.
    fn sizes_context_per_request(&self, _settings: EngineSettings<'_>) -> bool {
        false
    }

    /// oMLX's memory ceiling comes from the deployment's estimate, which by context only sizing
    /// gives.
    fn by_context_needs_sizing(&self) -> bool {
        true
    }

    fn realize_model(
        &self,
        model: &Model,
        configuration: &ModelEngineConfiguration,
        binding: &ModelArtifactBinding,
        option_values: &[ModelOptionValues],
    ) -> anyhow::Result<ResolvedEngineSelection> {
        realization::realize_model(model, configuration, binding, option_values)
    }

    fn validate_snapshot(
        &self,
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> anyhow::Result<()> {
        Ok(plan::validate_snapshot(snapshot)?)
    }

    fn translate(
        &self,
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
        custom: &[String],
    ) -> anyhow::Result<PortableModelLaunchPlan> {
        plan::translate_with_custom(snapshot, custom).map_err(|error| match error {
            plan::OmlxPlanError::CustomArgument(flag) => {
                CustomArgumentConflict::unsupported("oMLX", &flag).into()
            }
            error => error.into(),
        })
    }

    fn artifact_kinds(&self) -> &'static [WorkloadArtifactKind] {
        workload::ARTIFACT_KINDS
    }

    fn workload(
        &self,
        model: &ResolvedModelLaunch,
        target: &ExecutionTarget,
        artifacts: &PreparedModelArtifacts,
    ) -> anyhow::Result<WorkloadSpec> {
        Ok(workload::workload(model, target, artifacts)?)
    }

    fn readiness_probe(
        &self,
        endpoint: LoopbackEndpoint,
        served_model_id: String,
        _resolved_engine_state: &ResolvedEngineModelState,
    ) -> Arc<dyn EngineReadinessProbe> {
        Arc::new(readiness::OmlxReadinessProbe::new(
            endpoint,
            served_model_id,
        ))
    }

    fn started_context<'a>(
        &'a self,
        endpoint: LoopbackEndpoint,
        snapshot: &'a ResolvedLocalModelDeploymentSnapshot,
        _output: &'a dyn StartupOutput,
    ) -> InferenceFuture<'a, Result<ReportedContext, StartedContextReadError>> {
        Box::pin(readiness::started_context(endpoint, &snapshot.model_id))
    }

    fn transport_factory(&self) -> Arc<dyn EngineTransportFactory> {
        Arc::new(binding::OmlxTransportFactory)
    }

    fn startup_refusal(&self, output: &str) -> Option<StartupRefusal> {
        startup_refusal::startup_refusal(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::engine::test_support::omlx::configuration;

    #[test]
    fn omlx_grows_after_ready() {
        assert!(Omlx.grows_after_ready(EngineSettings::Configuration(&configuration())));
    }

    #[test]
    fn omlx_needs_a_context_per_request_and_sizing_by_context() {
        assert!(!Omlx.sizes_context_per_request(EngineSettings::Configuration(&configuration())));
        assert!(Omlx.by_context_needs_sizing());
    }
}
