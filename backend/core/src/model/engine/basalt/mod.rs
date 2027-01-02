//! The Basalt engine: catalog declaration validation, launch-plan translation, OCI workload
//! materialization, loopback readiness probing, and loopback inference binding.
//!
//! Basalt serves a self-contained pack on one NVIDIA Blackwell GPU. The server runs the engine as
//! a child process. By context requires backing every slot from the start. Packs that only
//! limit individual requests run in full GPU without a known total.

mod binding;
mod declaration;
mod plan;
mod readiness;
mod realization;
mod workload;

use std::sync::Arc;

use dotcore_artifact::PreparedModelArtifacts;
use dotcore_domain::WorkloadArtifactKind;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineRelease, HardwareClass, InferenceRequestKind, Model, ModelArtifactBinding,
        ModelEngineConfiguration, ModelOptionValues, ThinkingEffort,
    },
    engine::{
        basalt::v1::BasaltFixedModelSettings,
        v1::{EngineKind, ResolvedEngineModelState, resolved_engine_model_state::State},
    },
    model::v1::{PortableModelLaunchPlan, ResolvedLocalModelDeploymentSnapshot},
    telemetry::record::v1::{ContextValueSource, startup::EngineFigures},
};
use dotcore_runtime::{ExecutionTarget, LoopbackEndpoint, WorkloadSpec};

use super::{
    EngineSettings,
    definition::{CustomArgumentConflict, EngineDefinition},
    option_realization::ResolvedEngineSelection,
    started_context::StartupOutput,
    thinking,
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

/// The Basalt engine.
pub(crate) struct Basalt;

/// Container port Basalt's server listens on.
const SERVICE_PORT: u16 = 8080;

/// File extension of a Basalt model pack.
const PACK_EXTENSION: &str = ".basalt";

/// Inference request kinds Basalt serves: chat only.
const REQUEST_KINDS: &[InferenceRequestKind] = &[InferenceRequestKind::Chat];

impl EngineDefinition for Basalt {
    fn kind(&self) -> EngineKind {
        EngineKind::Basalt
    }

    fn name(&self) -> &'static str {
        "Basalt"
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
        engine: &EngineRelease,
    ) -> Vec<anyhow::Error> {
        declaration::validate_hardware_support(configuration, hardware_classes, engine)
    }

    // Basalt reads effort through its own name table, which knows the well-known names and `off`.
    fn uncarried_thinking_values<'a>(&self, effort: &'a ThinkingEffort) -> Vec<&'a str> {
        thinking::values_outside(
            thinking::declared_values(effort),
            &thinking::WELL_KNOWN_EFFORTS_AND_OFF,
        )
    }

    /// Basalt caps each request at the context it is given and never lowers it to what fits, so
    /// left empty it would run at its own small default whatever the memory holds.
    fn sizes_context_per_request(&self, _settings: EngineSettings<'_>) -> bool {
        false
    }

    fn request_cap_only(&self, settings: EngineSettings<'_>) -> bool {
        let fixed = match settings {
            EngineSettings::Configuration(configuration) => {
                declaration::configured_fixed_settings(configuration)
            }
            EngineSettings::Resolved(state) => match state.state.as_ref() {
                Some(State::Basalt(state)) => state.fixed_settings.as_ref(),
                _ => None,
            },
        };
        fixed.is_some_and(|fixed| fixed.mistral5_pack)
    }

    // Shared pages are backed as conversations grow, even with an explicit request cap.
    fn grows_after_ready(&self, settings: EngineSettings<'_>) -> bool {
        self.request_cap_only(settings)
    }

    fn grows_after_ready_in_full_gpu(&self) -> bool {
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
            plan::BasaltPlanError::CustomArgument(flag) => {
                CustomArgumentConflict::unsupported("Basalt", &flag).into()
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
        Arc::new(readiness::BasaltReadinessProbe::new(
            endpoint,
            served_model_id,
        ))
    }

    /// Reads context per request and the capacity of the context pool the launch plan starts.
    fn started_context<'a>(
        &'a self,
        endpoint: LoopbackEndpoint,
        snapshot: &'a ResolvedLocalModelDeploymentSnapshot,
        _output: &'a dyn StartupOutput,
    ) -> InferenceFuture<'a, Result<ReportedContext, StartedContextReadError>> {
        Box::pin(async move {
            let pool = plan::context_pool(snapshot)
                .map_err(|error| StartedContextReadError::Unavailable(anyhow::Error::new(error)))?;
            if let Some(slots) = plan::required_serving_slots(snapshot)
                .map_err(|error| StartedContextReadError::Required(anyhow::Error::new(error)))?
            {
                readiness::checked_started_context(endpoint, &snapshot.model_id, pool, slots).await
            } else {
                readiness::started_context(endpoint, &snapshot.model_id, pool).await
            }
        })
    }

    fn reported_total_context_source(
        &self,
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> ContextValueSource {
        // Dense status names a context per slot, not a pool total. The adapter multiplies
        // by the reported serving slots, which may differ from the resolved parallel requests.
        if matches!(
            plan::context_pool(snapshot),
            Ok(plan::ContextPool::Dense { .. })
        ) {
            ContextValueSource::Derived
        } else {
            ContextValueSource::EngineReported
        }
    }

    /// Reads optional cache figures without waiting for them before serving. Bounded expert
    /// pools already report their cache together with context.
    fn reported_figures(
        &self,
        endpoint: LoopbackEndpoint,
        snapshot: &ResolvedLocalModelDeploymentSnapshot,
    ) -> Option<InferenceFuture<'static, Option<EngineFigures>>> {
        let model_id = snapshot.model_id.clone();
        match plan::context_pool(snapshot).ok()? {
            plan::ContextPool::Dense { .. } => {
                Some(Box::pin(readiness::dense_figures(endpoint, model_id)))
            }
            plan::ContextPool::Elastic | plan::ContextPool::RequestCapOnly => {
                Some(Box::pin(readiness::started_figures(endpoint, model_id)))
            }
            plan::ContextPool::Bounded(_) => None,
        }
    }

    fn transport_factory(&self) -> Arc<dyn EngineTransportFactory> {
        Arc::new(binding::BasaltTransportFactory)
    }
}

/// Whether fixed settings name a pack Basalt can open, a `.basalt` file at a plain relative path
/// within the model artifact, and the size of its expert cache slots.
fn valid_fixed_settings(fixed: &BasaltFixedModelSettings) -> bool {
    let name = fixed.pack_path.rsplit('/').next().unwrap_or_default();
    plain_relative_path(&fixed.pack_path)
        && name.ends_with(PACK_EXTENSION)
        && name.len() > PACK_EXTENSION.len()
        && if fixed.dense_pack {
            !fixed.mistral5_pack
                && fixed.expert_slot_bytes == 0
                && fixed.expert_slot_count == 0
                && fixed.expert_vram_mib_parameter_id.is_empty()
                && fixed.expert_host_memory_mib_parameter_id.is_empty()
        } else {
            fixed.expert_slot_bytes > 0
                && (!fixed.mistral5_pack
                    || (fixed.expert_slot_count > 0
                        && fixed.expert_vram_mib_parameter_id.is_empty()
                        && fixed.expert_host_memory_mib_parameter_id.is_empty()))
        }
}

/// Whether `path` names a file below an artifact's root without leaving it. Basalt's server parses
/// its arguments with argparse, so a path starting with '-' would read as an option.
fn plain_relative_path(path: &str) -> bool {
    !path.starts_with('-')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::engine::EngineContext;

    #[test]
    fn basalt_needs_a_context_per_request_but_no_sizing_by_context() {
        assert!(
            !Basalt.sizes_context_per_request(EngineSettings::Configuration(
                &ModelEngineConfiguration::default()
            ))
        );
        assert!(!Basalt.by_context_needs_sizing());
    }

    #[test]
    fn basalt_grows_after_ready_in_full_gpu_only() {
        assert!(Basalt.grows_after_ready_in_full_gpu());
        assert!(!EngineContext::full_gpu_grows_after_ready(
            EngineKind::LlamaCpp as i32
        ));
        assert!(EngineContext::full_gpu_grows_after_ready(
            EngineKind::Basalt as i32
        ));
    }

    #[test]
    fn fixed_settings_name_a_pack_file_inside_the_artifact_and_its_slot_size() {
        for (pack_path, valid) in [
            ("Qwen4-35B-A3B-NVFP4.basalt", true),
            ("packs/Qwen4-35B-A3B-NVFP4.basalt", true),
            (".basalt", false),
            ("model.gguf", false),
            ("../model.basalt", false),
            ("-model.basalt", false),
            ("/model.basalt", false),
            ("", false),
        ] {
            assert_eq!(
                valid_fixed_settings(&BasaltFixedModelSettings {
                    pack_path: pack_path.to_owned(),
                    expert_slot_bytes: 1,
                    ..Default::default()
                }),
                valid,
                "{pack_path:?}"
            );
        }
        assert!(!valid_fixed_settings(&BasaltFixedModelSettings {
            pack_path: "model.basalt".to_owned(),
            expert_slot_bytes: 0,
            ..Default::default()
        }));
    }
}
