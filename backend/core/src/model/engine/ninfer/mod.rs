//! The ninfer engine: Catalog declaration validation, launch-plan translation, OCI workload
//! materialization, loopback readiness probing, and loopback inference binding.
//!
//! ninfer serves one pre-converted `.ninfer` weights file on one RTX 5090 through an
//! OpenAI-compatible HTTP server. Callers reach it only through its engine definition.
mod binding;
mod declaration;
mod plan;
mod readiness;
mod realization;
mod workload;

use std::sync::Arc;

use dotcore_artifact::PreparedModelArtifacts;
use dotcore_catalog::launch_rejection::LaunchRejection;
use dotcore_domain::WorkloadArtifactKind;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineRelease, HardwareClass, InferenceRequestKind, Model, ModelArtifactBinding,
        ModelEngineConfiguration, ModelOptionValues, ParameterValues, ThinkingEffort,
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
    thinking::{self, TemplateSettings, ThinkingChoice},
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
#[cfg(any(test, feature = "test-support"))]
pub(crate) use readiness::device_pool_capacity_bytes;
#[cfg(test)]
pub(crate) use realization::realize_model;

/// The ninfer engine.
pub(crate) struct Ninfer;

/// Inference request kinds ninfer serves: chat only.
const REQUEST_KINDS: &[InferenceRequestKind] = &[InferenceRequestKind::Chat];

impl EngineDefinition for Ninfer {
    fn kind(&self) -> EngineKind {
        EngineKind::Ninfer
    }

    fn name(&self) -> &'static str {
        "ninfer"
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

    // ninfer turns thinking off only for the well-known `none`, whatever the template calls it.
    fn thinking_template_settings(&self, choice: ThinkingChoice<'_>) -> TemplateSettings {
        match choice {
            ThinkingChoice::Off(_) => {
                thinking::template_settings(ThinkingChoice::Off(Some("none")))
            }
            choice => thinking::template_settings(choice),
        }
    }

    // ninfer takes only the well-known names as levels. Its writer turns thinking off its own way,
    // so a declared off value is never sent and any is carried.
    fn uncarried_thinking_values<'a>(&self, effort: &'a ThinkingEffort) -> Vec<&'a str> {
        thinking::values_outside(
            effort.levels.iter().map(|level| level.value.as_str()),
            &thinking::WELL_KNOWN_EFFORTS,
        )
    }

    // ninfer has no automatic per-request limit: left empty, it would fit one request at the
    // model's maximum context and fail to start when that doesn't fit beside the weights.
    fn sizes_context_per_request(&self, _settings: EngineSettings<'_>) -> bool {
        false
    }

    fn validate_parameter_values(&self, values: &ParameterValues) -> Result<(), LaunchRejection> {
        declaration::validate_parameter_values(values)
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
            plan::NinferPlanError::ConflictingCustomArgument(token) => {
                CustomArgumentConflict::new("ninfer", &token).into()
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
        Arc::new(readiness::NinferReadinessProbe::new(
            endpoint,
            served_model_id,
        ))
    }

    /// ninfer reports the device context pool it holds, which gives its total context.
    fn started_context<'a>(
        &'a self,
        endpoint: LoopbackEndpoint,
        snapshot: &'a ResolvedLocalModelDeploymentSnapshot,
        _output: &'a dyn StartupOutput,
    ) -> InferenceFuture<'a, Result<ReportedContext, StartedContextReadError>> {
        Box::pin(readiness::started_context(endpoint, snapshot))
    }

    fn transport_factory(&self) -> Arc<dyn EngineTransportFactory> {
        Arc::new(binding::NinferTransportFactory)
    }
}

/// Largest MTP speculative-token count ninfer accepts.
const MAXIMUM_MTP_TOKEN_COUNT: u64 = 5;
