//! The llama.cpp engine: Catalog declaration validation, launch-plan translation, OCI and Nix
//! workload materialization, loopback readiness probing, and loopback inference binding.
//!
//! llama.cpp serves GGUF model artifacts and may keep KV cache in host memory. Callers reach the
//! engine only through its engine definition.

mod binding;
mod declaration;
mod plan;
mod readiness;
mod realization;
mod startup_facts;
mod workload;

use std::sync::Arc;

use dotcore_artifact::PreparedModelArtifacts;
use dotcore_domain::{Accelerator, WorkloadArtifactKind};
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineRelease, HardwareClass, InferenceRequestKind, Model, ModelArtifactBinding,
        ModelEngineConfiguration, ModelOptionValues,
    },
    engine::{
        llama_cpp::v1::LlamaCppFixedModelSettings,
        v1::{EngineKind, ResolvedEngineModelState},
    },
    model::v1::{PortableModelLaunchPlan, ResolvedLocalModelDeploymentSnapshot},
};
use dotcore_runtime::{ExecutionTarget, LoopbackEndpoint, WorkloadSpec};

use super::{
    EngineSettings,
    definition::{CustomArgumentConflict, EngineDefinition},
    option_realization::ResolvedEngineSelection,
    started_context::StartupOutput,
    startup_facts::StartupFactExtractor,
};
use crate::{
    inference::{
        EngineReadinessProbe, EngineTransportFactory, InferenceFuture, ReportedContext,
        StartedContextReadError,
    },
    model::engine::resolved_launch::ResolvedModelLaunch,
};

/// The llama.cpp engine.
pub(crate) struct LlamaCpp;

/// Inference request kinds llama.cpp serves: chat and decisions (System One).
const REQUEST_KINDS: &[InferenceRequestKind] =
    &[InferenceRequestKind::Chat, InferenceRequestKind::Decision];

impl EngineDefinition for LlamaCpp {
    fn kind(&self) -> EngineKind {
        EngineKind::LlamaCpp
    }

    fn name(&self) -> &'static str {
        "llama.cpp"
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
        _engine: &EngineRelease,
    ) -> Vec<anyhow::Error> {
        declaration::validate_model_configuration(model, configuration)
    }

    fn validate_hardware_support(
        &self,
        configuration: &ModelEngineConfiguration,
        hardware_classes: &[&HardwareClass],
        _engine: &EngineRelease,
    ) -> Vec<anyhow::Error> {
        declaration::validate_hardware_support(configuration, hardware_classes)
    }

    /// A single micro-batch spans the total context while no request can use more than the
    /// maximum context.
    fn derived_total_capped_at_maximum_context(&self, settings: EngineSettings<'_>) -> bool {
        declaration::fixed_settings(settings).is_some_and(|fixed| fixed.single_micro_batch)
    }

    /// Checkpoints accumulate after readiness. Keep the sized estimate, not a fallback whole-pool claim.
    fn claims_while_running(
        &self,
        configuration: &ModelEngineConfiguration,
        accelerator: Option<Accelerator>,
        has_sizing_record: bool,
        _option_values: &[ModelOptionValues],
    ) -> bool {
        has_sizing_record
            && declaration::fixed_settings(EngineSettings::Configuration(configuration))
                .and_then(|fixed| context_checkpoints(accelerator, fixed))
                .is_some_and(|count| count > 0)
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

    fn selectable_auxiliary_artifact_sets(
        &self,
        configuration: &ModelEngineConfiguration,
    ) -> Vec<std::collections::BTreeSet<String>> {
        realization::selectable_auxiliary_artifact_sets(configuration)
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
            plan::LlamaCppPlanError::ConflictingCustomArgument(token) => {
                CustomArgumentConflict::new("llama.cpp", &token).into()
            }
            error => error.into(),
        })
    }

    fn custom_arguments_hold_context_in_host(
        &self,
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> bool {
        plan::custom_arguments_keep_kv_in_host(snapshot)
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
        Arc::new(readiness::LlamaCppReadinessProbe::new(
            endpoint,
            served_model_id,
        ))
    }

    /// In full GPU, llama.cpp reports the total context its fit picked.
    fn started_context<'a>(
        &'a self,
        endpoint: LoopbackEndpoint,
        snapshot: &'a ResolvedLocalModelDeploymentSnapshot,
        _output: &'a dyn StartupOutput,
    ) -> InferenceFuture<'a, Result<ReportedContext, StartedContextReadError>> {
        Box::pin(readiness::started_context(endpoint, snapshot))
    }

    fn transport_factory(&self) -> Arc<dyn EngineTransportFactory> {
        Arc::new(binding::LlamaCppTransportFactory)
    }

    fn startup_fact_extractor(&self) -> Option<&dyn StartupFactExtractor> {
        Some(&startup_facts::LlamaCppStartupFactExtractor)
    }
}

fn context_checkpoints(
    accelerator: Option<Accelerator>,
    fixed: &LlamaCppFixedModelSettings,
) -> Option<u32> {
    fixed
        .metal_context_checkpoints
        .filter(|_| accelerator == Some(Accelerator::Apple))
}
