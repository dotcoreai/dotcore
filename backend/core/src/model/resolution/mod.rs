//! Resolves one local catalog selection into an immutable launch snapshot.
//!
//! Resolution is pure and controller-owned. It overlays generic values, dispatches
//! engine-owned realization and translation, then returns one self-contained snapshot.

pub(crate) mod memory_mode;

use dotcore_artifact::{ArtifactManager, LocalImageIdentityResolutionError};
use dotcore_catalog::{
    ACCELERATOR_MEMORY_RESOURCE, Catalog, CatalogError, CatalogLocalModelDeclarations,
    CatalogModelId, EngineReleaseNotRunnable, EngineReleasePick, HOST_MEMORY_RESOURCE,
    ScalarResourceEstimate, SizingStatus, SupportedHardwareClass,
    context_behavior::ContextBehaviorError,
    launch_rejection::{LaunchRejection, LaunchRejectionKind},
    options::resolve_model_option_values,
    overlay_parameter_defaults,
    typed_parameters::{unsigned_range_contains, unsigned_range_text},
    validate_parameter_values, validate_supplied_parameter_values,
};
use dotcore_domain::deployment::artifact::immutable_remote_launch_identity;
use dotcore_proto::dotcore::{
    catalog::v1::{
        EngineArtifact, EngineParameterSchema, EngineRelease, Model, ModelArtifact,
        ModelArtifactBinding, ModelEngineConfiguration, ModelOptionValues, ModelProfile,
        NixArtifact, ParameterValue, ParameterValues, engine_artifact::Kind as EngineArtifactKind,
        model_option_parameter_value::Value as OptionParameterValueKind,
        parameter_definition::ParameterType as EngineParameterType,
        parameter_value::Value as EngineParameterValueKind,
    },
    deployment::v1::ArtifactPreparationPolicy,
    model::private::v1::{EngineSecret, ModelLaunchInputs},
    model::v1::{
        HardwareClassResourceEstimate, LaunchRejection as ProtoLaunchRejection,
        LaunchRejectionReason, LocalModelDeploymentConfiguration, ModelDeploymentSnapshot,
        ResolvedEngineArtifact, ResolvedHardwareSupport, ResolvedLocalModelDeploymentSnapshot,
        ResolvedModelOption, ResolvedSelectedTarget, ResolvedSizing,
        ScalarResourceEstimate as ProtoScalarResourceEstimate, UpstreamModelDeploymentSnapshot,
        model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
    },
    site::manager::v1::ModelSecrets,
    telemetry::record::v1::{CapacityDecisionInputs, CapacityPolicy, CapacityScenarioInputs},
};
use dotcore_site::node::target_inventory::TargetCapabilityInventory;

use crate::{
    SecretGenerator,
    capacity::{Estimate, decision_inputs::ClaimInventory, whole_pool_claim},
    hardware::selection::{
        HardwareClassSelectionError, SelectedTargetCapabilities, TargetCapabilitySelectionError,
        select_hardware_class, select_target_capabilities,
    },
    inference::memory_mode::MemoryMode,
    model::{
        engine::resolved_launch::{ResolvedHardwareRequirementsValue, recorded_engine_value},
        engine::{
            CustomArgumentConflict, EngineContext, EngineIntegrationError,
            EngineIntegrationRegistry, engine_artifact_kinds,
        },
        engine_artifact_selection::{
            EngineArtifactSelectionError, MatchedEngineTarget, SelectedEngineArtifact,
            select_approved_engine_artifact,
        },
    },
};
use memory_mode::{
    AvailableModes, ResolvedMemory, TargetMemory, check_available, check_complete, check_supplied,
    resolve_memory, resolve_mode,
};

/// Generic catalog selection and normalized values resolved before engine realization.
///
/// Engine parameter values are complete for the memory mode: supplied values plus those derived
/// from the context behavior and catalog sizing, without the ones the mode leaves to the engine.
/// Estimates are evaluated over the complete values with the binding's artifacts, or are the
/// whole-pool claim where the catalog doesn't size the selection. Only resource estimates keep
/// values a launch would reject, with the reason beside them.
pub(crate) struct ResolvedLocalModelValues {
    pub(crate) selection: LocalModelSelection,
    pub(crate) engine_parameter_values: ParameterValues,
    pre_derivation_parameter_count: usize,
    pub(crate) derived_engine_parameter_values: ParameterValues,
    pub(crate) engine_parameter_schema: EngineParameterSchema,
    pub(crate) option_values: Vec<ModelOptionValues>,
    pub(crate) estimates: Vec<ScalarResourceEstimate>,
    pub(crate) memory: ResolvedMemory,

    /// The memory modes the selection can launch in on its target with the supplied values.
    pub(crate) available_modes: AvailableModes,

    /// Whether the catalog holds a sizing record for the selection's binding on its hardware
    /// class, so by context can derive values and estimates, whatever release it runs.
    pub(crate) has_sizing_record: bool,

    /// The sizing status on the release the selection runs, which snapshots retain and which
    /// decides the mode a request naming none prefers.
    pub(crate) sizing_status: SizingStatus,

    pub(crate) launch_rejection: Option<LaunchRejection>,
}

impl ResolvedLocalModelValues {
    /// These values, or the reason a launch rejects them.
    fn into_launchable(mut self) -> Result<Self, ModelLaunchResolutionError> {
        match self.launch_rejection.take() {
            Some(rejection) => Err(ModelLaunchResolutionError::LaunchRejected(rejection)),
            None => Ok(self),
        }
    }

    /// Engine-neutral memory estimate, claim and sizing status retained by snapshots.
    pub(crate) fn resolved_sizing(&self) -> ResolvedSizing {
        let estimate = |resource: &str| {
            self.estimates
                .iter()
                .find(|estimate| estimate.resource == resource)
                .map(|estimate| estimate.value)
        };
        let accelerator_memory_bytes = estimate(ACCELERATOR_MEMORY_RESOURCE);
        let host_memory_bytes = estimate(HOST_MEMORY_RESOURCE);
        let derived_engine_parameter_ids = self
            .derived_engine_parameter_values
            .values
            .iter()
            .map(|value| value.parameter_id.clone())
            .collect::<Vec<_>>();
        let ResolvedMemory {
            claim_while_running,
            engine_margin_bytes,
            whole_pool_claim,
            ..
        } = self.memory;
        ResolvedSizing {
            accelerator_memory_bytes,
            derived_engine_parameter_ids,
            host_memory_bytes,
            claim_while_running,
            engine_margin_bytes,
            whole_pool_claim,
            status: Some(self.sizing_status.to_proto()),
        }
    }

    /// The memory estimate the capacity component judges: the accelerator and host estimates,
    /// each absent when sizing gives none.
    pub(crate) fn estimate(&self) -> Estimate {
        memory_estimate(&self.estimates)
    }

    /// Whether the estimates come from catalog sizing, so they follow the context values: by
    /// context on a sized selection, rather than the whole-pool claim.
    pub(crate) fn estimates_from_sizing(&self) -> bool {
        self.memory.mode == MemoryMode::ByContext && self.has_sizing_record
    }

    /// Advisory estimate of these values on their hardware class, with the derived engine
    /// parameter values; `include_estimates` false leaves the resource estimates out, for
    /// configurations whose footprint they can't predict.
    pub(crate) fn into_hardware_class_estimate(
        self,
        include_estimates: bool,
    ) -> HardwareClassResourceEstimate {
        HardwareClassResourceEstimate {
            hardware_class_id: self
                .selection
                .hardware_support
                .hardware_class
                .hardware_class_id,
            estimates: if include_estimates {
                self.estimates
                    .into_iter()
                    .map(|estimate| ProtoScalarResourceEstimate {
                        resource: estimate.resource,
                        value: estimate.value,
                        unit: estimate.unit,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            derived_engine_parameter_values: Some(self.derived_engine_parameter_values),
            launch_rejection: self.launch_rejection.as_ref().map(launch_rejection_message),
            sizing_status: Some(self.sizing_status.to_proto()),
            // Only the resource estimate lists the releases the configuration can run.
            engine_release_choices: Vec::new(),
            resolved_engine_release_id: String::new(),
        }
    }
}

/// One local selection's evaluated values: [`ResolvedLocalModelValues`] without the selection.
pub(crate) struct EvaluatedValues {
    pub(crate) engine_parameter_values: ParameterValues,
    pre_derivation_parameter_count: usize,
    pub(crate) derived_engine_parameter_values: ParameterValues,
    pub(crate) engine_parameter_schema: EngineParameterSchema,
    pub(crate) option_values: Vec<ModelOptionValues>,
    pub(crate) estimates: Vec<ScalarResourceEstimate>,
    pub(crate) memory: ResolvedMemory,

    /// The memory modes the selection can launch in on its target with the supplied values.
    pub(crate) available_modes: AvailableModes,

    /// Whether the catalog holds a sizing record for the selection, as
    /// [`ResolvedLocalModelValues::has_sizing_record`].
    pub(crate) has_sizing_record: bool,

    /// The sizing status on the release the selection runs, which decides the mode a request
    /// naming none prefers.
    pub(crate) sizing_status: SizingStatus,

    pub(crate) launch_rejection: Option<LaunchRejection>,
}

impl EvaluatedValues {
    /// The memory estimate the capacity component judges, as [`ResolvedLocalModelValues::estimate`].
    pub(crate) fn estimate(&self) -> Estimate {
        memory_estimate(&self.estimates)
    }
}

/// Catalog declarations of one local selection with the one approved engine artifact and the
/// most specific supported hardware class chosen for the target. Without a target, it holds the
/// first approved artifact and one of the configuration's supported classes. The engine release
/// is the one declaring the chosen artifact.
pub(crate) struct LocalModelSelection {
    pub(crate) model: Model,
    pub(crate) profile: ModelProfile,
    pub(crate) configuration: ModelEngineConfiguration,
    pub(crate) binding: ModelArtifactBinding,
    pub(crate) engine_release: EngineRelease,
    /// The engine release pick the declarations were read with: the resolved release, or one the
    /// operator picked in its place.
    pub(crate) engine_release_pick: EngineReleasePick,
    pub(crate) engine_artifact: EngineArtifact,
    /// Concrete target facts the engine artifact matched; absent when no target is known.
    pub(crate) engine_target: Option<MatchedEngineTarget>,
    /// Supported hardware class whose sizing and requirements apply.
    pub(crate) hardware_support: SupportedHardwareClass,
    pub(crate) model_artifact: ModelArtifact,
    /// Context behavior of the configuration on the engine release.
    pub(crate) context: EngineContext,
    /// Memory of the target the selection runs on; absent when no target is known.
    pub(crate) target_memory: Option<TargetMemory>,
}

/// Resolves one local catalog selection up to its engine parameter values, the first step of its
/// immutable portable launch snapshot.
///
/// `engine_identity` is the local image ID a caller resolved for a selected tag-only image, which
/// may instead be left to the hosting SiteNode. It must name the selected image and is rejected
/// for a digest-pinned image or a Nix artifact.
pub fn resolve_local_launch<'a>(
    catalog: &'a Catalog,
    model_id: &'a CatalogModelId,
    profile_id: &'a str,
    configuration: &'a LocalModelDeploymentConfiguration,
    target: &'a dotcore_proto::dotcore::site::v1::ExecutionTarget,
    target_inventory: &TargetCapabilityInventory,
    engine_identity: Option<&'a EngineLaunchIdentity>,
) -> Result<LocalLaunchResolution<'a>, ModelLaunchResolutionError> {
    let selected_target = select_target_capabilities(target, target_inventory)
        .map_err(ModelLaunchResolutionError::TargetCapability)?;
    resolve_local_launch_on_selected_target(
        catalog,
        model_id,
        profile_id,
        configuration,
        target,
        &selected_target,
        engine_identity,
    )
}

/// Resolves one local catalog selection like [`resolve_local_launch`], on target capabilities the
/// caller already selected.
pub(crate) fn resolve_local_launch_on_selected_target<'a>(
    catalog: &'a Catalog,
    model_id: &'a CatalogModelId,
    profile_id: &'a str,
    configuration: &'a LocalModelDeploymentConfiguration,
    target: &'a dotcore_proto::dotcore::site::v1::ExecutionTarget,
    selected_target: &SelectedTargetCapabilities,
    engine_identity: Option<&'a EngineLaunchIdentity>,
) -> Result<LocalLaunchResolution<'a>, ModelLaunchResolutionError> {
    let selection = select_local_model(
        catalog,
        model_id,
        profile_id,
        &configuration.model_artifact_binding_id,
        &picked_engine_release(catalog, model_id, profile_id, configuration)?,
        selected_target,
    )?;
    // A target with the wrong device count fails on it before values are resolved, since a full
    // GPU claim on it can't be read from the devices it lacks.
    let engine_target = selection.engine_target.as_ref().ok_or(
        ModelLaunchResolutionError::InvalidConfiguration(
            "selected engine artifact matched no target",
        ),
    )?;
    validate_target_accelerator_devices(
        target,
        &ResolvedHardwareRequirementsValue::single_device(
            engine_target.accelerator.catalog_name(),
            selection.hardware_support.hardware_requirements.as_ref(),
        ),
    )?;
    let values = resolve_selected_values(catalog, profile_id, configuration, selection)?;
    Ok(LocalLaunchResolution {
        catalog,
        configuration,
        selected_target: selected_target.clone(),
        engine_identity,
        values,
    })
}

/// One local catalog selection resolved up to its engine parameter values: sizing is done and
/// supplied values are valid, but the launch plan is not built yet.
///
/// Secret engine parameters are generated only for a deployment that launches, so a creation
/// completes them with [`Self::generate_missing_secrets`] before [`Self::into_snapshot`] builds
/// the launch plan from the values. A preview builds the snapshot without them.
pub struct LocalLaunchResolution<'a> {
    catalog: &'a Catalog,
    configuration: &'a LocalModelDeploymentConfiguration,
    selected_target: SelectedTargetCapabilities,
    engine_identity: Option<&'a EngineLaunchIdentity>,
    values: ResolvedLocalModelValues,
}

impl LocalLaunchResolution<'_> {
    /// Records the selected capacity and validated settings a context comparison starts from.
    /// Values filled by the launch and secret or free-text inputs do not belong in the comparison.
    pub(crate) fn record_capacity_inputs(
        &self,
        policy: CapacityPolicy,
        claims: ClaimInventory,
    ) -> CapacityDecisionInputs {
        let values = &self.values;
        let mut engine_parameter_values = values.engine_parameter_values.values
            [..values.pre_derivation_parameter_count]
            .iter()
            .filter_map(|value| recorded_engine_value(&values.engine_parameter_schema, value))
            .collect::<Vec<_>>();
        engine_parameter_values.sort_by(|left, right| left.parameter_id.cmp(&right.parameter_id));
        CapacityDecisionInputs {
            since_launch_ms: None,
            pools: self.selected_target.capacity.record_pool_inputs(claims),
            policy: policy.into(),
            scenario: Some(CapacityScenarioInputs {
                engine_parameter_values,
            }),
        }
    }

    /// Generates a value for each secret engine parameter the operator did not supply, keeping
    /// each supplied one.
    pub fn generate_missing_secrets(
        mut self,
        generator: &dyn SecretGenerator,
    ) -> Result<Self, ModelLaunchResolutionError> {
        let values = &mut self.values.engine_parameter_values;
        for definition in &self.values.engine_parameter_schema.parameters {
            let Some(EngineParameterType::Secret(secret)) = definition.parameter_type.as_ref()
            else {
                continue;
            };
            let parameter_id = &definition.parameter_id;
            if values
                .values
                .iter()
                .any(|value| &value.parameter_id == parameter_id)
            {
                continue;
            }
            let secret_value = generator
                .generate(secret.generated_length as usize)
                .map_err(|source| ModelLaunchResolutionError::SecretGeneration {
                    parameter_id: parameter_id.clone(),
                    source,
                })?;
            values.values.push(ParameterValue {
                parameter_id: parameter_id.clone(),
                value: Some(EngineParameterValueKind::String(secret_value)),
            });
        }
        Ok(self)
    }

    /// Rejects a full GPU launch whose whole-pool claim is empty, since the target has no memory
    /// free for an engine that sizes itself to what it finds, or leaves out another workload's
    /// claim of unknown size. Only a launch checks it, so previews and fits still answer for a
    /// busy target.
    pub(crate) fn require_free_memory(self) -> Result<Self, ModelLaunchResolutionError> {
        let memory = self.values.memory;
        if memory.mode != MemoryMode::FullGpu || !memory.whole_pool_claim {
            return Ok(self);
        }
        if self.values.estimate().accelerator_bytes == Some(0) {
            return Err(ModelLaunchResolutionError::NoFreeGpuMemory);
        }
        if let Some(workload) = self
            .values
            .selection
            .target_memory
            .as_ref()
            .and_then(|target| target.whole_pool_claim.as_ref())
            .and_then(|claim| claim.unknown_claim.as_ref())
        {
            return Err(ModelLaunchResolutionError::ClaimUnknown {
                workload: workload.to_string(),
            });
        }
        Ok(self)
    }

    /// Builds the launch snapshot from the resolved values: engine realization, the launch plan
    /// and validation of the result.
    pub fn into_snapshot(
        self,
    ) -> Result<ResolvedLocalModelDeploymentSnapshot, ModelLaunchResolutionError> {
        self.into_parts().map(|(snapshot, _)| snapshot)
    }

    pub(crate) fn into_parts(
        self,
    ) -> Result<(ResolvedLocalModelDeploymentSnapshot, ModelSecrets), ModelLaunchResolutionError>
    {
        let Self {
            catalog,
            configuration,
            selected_target,
            engine_identity,
            values: resolved,
        } = self;
        let sizing = resolved.resolved_sizing();
        let memory_mode = resolved.memory.mode;
        let selection = resolved.selection;
        let mut parameter_values = resolved.engine_parameter_values;
        let engine_parameter_schema = resolved.engine_parameter_schema;
        let option_values = resolved.option_values;
        let mut profile_engine_parameter_defaults =
            selected_configuration_defaults(catalog, &selection)?;
        let private_parameters =
            |values: &mut dotcore_proto::dotcore::catalog::v1::ParameterValues| {
                let mut private = Vec::new();
                let mut public = Vec::new();
                for value in std::mem::take(&mut values.values) {
                    if engine_parameter_schema.parameters.iter().any(|d| {
                        d.parameter_id == value.parameter_id
                            && dotcore_catalog::typed_parameters::is_secret(d)
                    }) {
                        let Some(EngineParameterValueKind::String(secret)) = value.value else {
                            return Err(ModelLaunchResolutionError::InvalidConfiguration(
                                "invalid secret engine parameter",
                            ));
                        };
                        private.push(EngineSecret {
                            parameter_id: value.parameter_id,
                            value: secret,
                        });
                    } else {
                        public.push(value);
                    }
                }
                values.values = public;
                Ok(private)
            };
        let custom = &configuration.custom_argument_tokens;
        let private = ModelSecrets {
            parameters: private_parameters(&mut parameter_values)?,
            profile_defaults: private_parameters(&mut profile_engine_parameter_defaults)?,
            launch_inputs: (!custom.is_empty()).then(|| ModelLaunchInputs {
                custom_arguments: custom.clone(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let engine_target =
            selection
                .engine_target
                .ok_or(ModelLaunchResolutionError::InvalidConfiguration(
                    "selected engine artifact matched no target",
                ))?;
        let (engine_preparation_policy, engine_launch_identity, engine_artifact) =
            engine_launch_identity(selection.engine_artifact, engine_identity)?;
        let realized = crate::model::engine::realize_model(
            &selection.engine_release,
            &selection.model,
            &selection.configuration,
            &selection.binding,
            &option_values,
        )
        .map_err(ModelLaunchResolutionError::EngineRealization)?;
        let auxiliary_artifacts = realized
            .auxiliary_artifact_ids
            .iter()
            .map(|id| {
                selection
                    .model
                    .auxiliary_artifacts
                    .iter()
                    .find(|artifact| &artifact.auxiliary_artifact_id == id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("selected auxiliary artifact is stale"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(ModelLaunchResolutionError::EngineRealization)?;

        let maximum_context_tokens = selection.context.maximum_context_tokens();
        let catalog_source =
            catalog.model_source(&CatalogModelId(selection.model.model_id.clone())) as i32;
        let mut local = ResolvedLocalModelDeploymentSnapshot {
            model_id: selection.model.model_id,
            model_display_name: selection.model.display_name,
            model_version: selection.model.version,
            configuration_id: selection.configuration.configuration_id,
            profile_id: selection.profile.profile_id,
            engine_artifact: Some(ResolvedEngineArtifact {
                engine_release_id: selection.engine_release.engine_release_id,
                engine_kind: selection.engine_release.engine_kind,
                engine_version: selection.engine_release.version,
                artifact: Some(engine_artifact),
                platform: Some(engine_target.platform.to_oci_platform()),
                accelerator: engine_target.accelerator.catalog_name().to_owned(),
                minimum_nvidia_driver_major_version: engine_target
                    .minimum_nvidia_driver_major_version,
                preparation_policy: engine_preparation_policy as i32,
                launch_identity: engine_launch_identity,
                storage_bindings: selection.engine_release.storage_bindings,
            }),
            model_artifact_binding_id: Some(selection.binding.binding_id),
            model_artifact: Some(selection.model_artifact),
            auxiliary_artifacts,
            hardware_support: Some(ResolvedHardwareSupport {
                hardware_class_id: selection.hardware_support.hardware_class.hardware_class_id,
                selector: selection.hardware_support.hardware_class.selector,
                hardware_requirements: selection.hardware_support.hardware_requirements,
            }),
            resolved_engine_state: Some(realized.state),
            execution_capabilities: selection.configuration.execution_capabilities,
            input_capabilities: Some(realized.input_capabilities),
            engine_parameter_values: Some(parameter_values),
            engine_parameter_schema: Some(engine_parameter_schema),
            profile_engine_parameter_defaults: Some(profile_engine_parameter_defaults),
            profile_engine_parameter_visibility_overrides: selection
                .profile
                .engine_parameter_visibility_overrides,
            desired_launch_plan: None,
            private_profile_default_ids: private
                .profile_defaults
                .iter()
                .map(|p| p.parameter_id.clone())
                .collect(),
            disables_kv_offload: custom
                .iter()
                .any(|t| matches!(t.as_str(), "-nkvo" | "--no-kv-offload")),
            resolved_options: option_values
                .into_iter()
                .map(|values| ResolvedModelOption {
                    values: Some(values),
                })
                .collect(),
            selected_target: Some(ResolvedSelectedTarget {
                accelerator_memory_architecture: selected_target.memory_architecture.to_proto()
                    as i32,
                accelerator_memory_pool_total_bytes: selected_target.memory_pool_total_bytes(),
            }),
            memory_mode: Some(memory_mode.to_proto()),
            sizing: Some(sizing),
            request_kinds: selection.configuration.request_kinds,
            thinking: selection.configuration.thinking,
            maximum_context_tokens,
            catalog_source,
            catalog_revision: catalog.revision().map(str::to_owned),
        };
        local.desired_launch_plan = Some(
            EngineIntegrationRegistry::production()
                .translate(&local, custom)
                .map_err(|error| match error {
                    EngineIntegrationError::CustomArgumentConflict(conflict) => {
                        ModelLaunchResolutionError::ConflictingCustomArgument(conflict)
                    }
                    error => ModelLaunchResolutionError::LaunchPlan(anyhow::Error::new(error)),
                })?,
        );
        let resolution =
            dotcore_domain::deployment::artifact::LaunchIdentityResolution::NodeResolved;
        crate::model::engine::resolved_launch::validate_resolved_local_snapshot(&local, resolution)
            .map_err(ModelLaunchResolutionError::CatalogResolution)?;
        Ok((local, private))
    }
}

/// Rejects a target whose accelerator devices don't number exactly the devices the launch's
/// synthesized hardware requirements use, so admission refuses it instead of the workload failing
/// at realization.
fn validate_target_accelerator_devices(
    target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
    hardware: &ResolvedHardwareRequirementsValue,
) -> Result<(), ModelLaunchResolutionError> {
    let required = hardware.accelerator_device_count();
    let device_count = target.accelerator_device_ids.len();
    if device_count == required as usize {
        Ok(())
    } else {
        Err(ModelLaunchResolutionError::AcceleratorDeviceCountMismatch {
            execution_target_id: target.execution_target_id.clone(),
            device_count,
            required,
        })
    }
}

/// Selects the engine artifact one local catalog selection would launch on the target, without
/// resolving values or building a snapshot.
pub fn select_engine_artifact(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
    target_inventory: &TargetCapabilityInventory,
) -> Result<EngineArtifactSelection, ModelLaunchResolutionError> {
    let target = select_target_capabilities(target, target_inventory)
        .map_err(ModelLaunchResolutionError::TargetCapability)?;
    let selection = select_local_model(
        catalog,
        model_id,
        profile_id,
        &configuration.model_artifact_binding_id,
        &picked_engine_release(catalog, model_id, profile_id, configuration)?,
        &target,
    )?;
    match selection.engine_artifact.kind.as_ref() {
        Some(EngineArtifactKind::Oci(_)) => {
            let (reference, immutable_identity) =
                engine_image_reference(&selection.engine_artifact)?;
            Ok(EngineArtifactSelection::OciImage {
                reference,
                tag_only: immutable_identity.is_none(),
            })
        }
        Some(EngineArtifactKind::Nix(_)) => Ok(EngineArtifactSelection::Nix(
            NixEngineSelection::from_selected(&selection.engine_artifact)?,
        )),
        None => Err(ModelLaunchResolutionError::InvalidConfiguration(
            "selected engine artifact has no OCI or Nix source",
        )),
    }
}

/// Catalog engine artifact selected for one local deployment, before its launch identity is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineArtifactSelection {
    /// OCI image with its rendered catalog reference. A mutable local-development tag launches
    /// only from an image ID resolved on the node that runs it.
    OciImage { reference: String, tag_only: bool },

    /// Nix flake package, built for the hosting node's own Nix system.
    Nix(NixEngineSelection),
}

impl EngineArtifactSelection {
    /// Rendered catalog reference of the selected artifact, for diagnostics.
    pub fn reference(&self) -> &str {
        match self {
            Self::OciImage { reference, .. } => reference,
            Self::Nix(nix) => &nix.flake,
        }
    }

    /// Resolves the launch identity the selected image needs before resolution for the development
    /// workload facade: the current local image ID for a tag-only reference, and none for a
    /// digest-pinned one or a Nix artifact, whose store path the facade pins after resolution.
    pub(crate) async fn resolve_launch_identity(
        &self,
        artifacts: &ArtifactManager,
    ) -> Result<Option<EngineLaunchIdentity>, EngineLaunchIdentityError> {
        match self {
            Self::OciImage {
                tag_only: false, ..
            } => Ok(None),
            Self::OciImage { reference, .. } => {
                let image_id = artifacts
                    .resolve_local_image_identity(reference.clone())
                    .await
                    .map_err(EngineLaunchIdentityError::LocalImage)?;
                Ok(Some(EngineLaunchIdentity {
                    reference: reference.clone(),
                    image_id,
                }))
            }
            Self::Nix(_) => Ok(None),
        }
    }
}

/// Nix engine artifact selected for one target, built for the hosting node's own Nix system.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixEngineSelection {
    /// Catalog flake reference, for example `self`.
    pub flake: String,

    /// Package attribute path the hosting node builds for its own Nix system.
    pub package: String,
}

impl NixEngineSelection {
    fn from_selected(artifact: &EngineArtifact) -> Result<Self, ModelLaunchResolutionError> {
        let nix = dotcore_domain::nix::engine_artifact_nix(artifact).ok_or(
            ModelLaunchResolutionError::InvalidConfiguration(
                "selected engine artifact has no Nix source",
            ),
        )?;
        Ok(Self {
            flake: nix.flake.clone(),
            package: nix.package.clone().ok_or(
                ModelLaunchResolutionError::InvalidConfiguration(
                    "selected Nix engine artifact names no package",
                ),
            )?,
        })
    }
}

/// Local image identity a caller resolved for a tag-only engine image before resolution, as the
/// development workload facade does on the node that launches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineLaunchIdentity {
    /// Rendered catalog reference the image ID was resolved from.
    pub reference: String,

    /// Docker image ID, `sha256:` followed by 64 lowercase hex digits.
    pub image_id: String,
}

/// Returns the preparation policy, immutable launch identity, and retained form of the selected
/// engine artifact, from its OCI or Nix source. A Nix artifact is retained whole, with the catalog
/// store paths a locked one carries, and leaves its identity to the hosting SiteNode.
fn engine_launch_identity(
    artifact: EngineArtifact,
    identity: Option<&EngineLaunchIdentity>,
) -> Result<(ArtifactPreparationPolicy, String, EngineArtifact), ModelLaunchResolutionError> {
    let (policy, launch_identity) = match artifact.kind.as_ref() {
        Some(EngineArtifactKind::Nix(nix)) => nix_launch_identity(nix, identity)?,
        _ => oci_launch_identity(&artifact, identity)?,
    };
    Ok((policy, launch_identity, artifact))
}

/// Returns the preparation policy of a selected Nix engine artifact and its empty launch identity.
/// The hosting SiteNode pins the store path of its own Nix system: from the catalog store paths a
/// locked artifact retains, or by evaluating a development-source (`self`) package. Neither takes a
/// caller-resolved identity.
fn nix_launch_identity(
    nix: &NixArtifact,
    identity: Option<&EngineLaunchIdentity>,
) -> Result<(ArtifactPreparationPolicy, String), ModelLaunchResolutionError> {
    if identity.is_some() {
        return Err(ModelLaunchResolutionError::EngineIdentityUnexpected {
            reference: nix.flake.clone(),
        });
    }
    let policy = dotcore_domain::nix::NixFlakeReference::parse(&nix.flake)
        .map_err(|error| {
            ModelLaunchResolutionError::CatalogResolution(CatalogError::Invalid(
                anyhow::Error::new(error),
            ))
        })?
        .preparation_policy();
    Ok((policy, String::new()))
}

/// Returns the preparation policy and launch identity of a selected OCI engine image.
fn oci_launch_identity(
    artifact: &EngineArtifact,
    identity: Option<&EngineLaunchIdentity>,
) -> Result<(ArtifactPreparationPolicy, String), ModelLaunchResolutionError> {
    let (reference, immutable_identity) = engine_image_reference(artifact)?;
    match (immutable_identity, identity) {
        (Some(launch_identity), None) => {
            Ok((ArtifactPreparationPolicy::ImmutableRemote, launch_identity))
        }
        (Some(_), Some(_)) => {
            Err(ModelLaunchResolutionError::EngineIdentityUnexpected { reference })
        }
        // The SiteNode named by the exact placement resolves it once.
        (None, None) => Ok((ArtifactPreparationPolicy::LocalDevelopment, String::new())),
        (None, Some(identity)) if identity.reference != reference => {
            Err(ModelLaunchResolutionError::EngineImageIdentityMismatch {
                reference,
                resolved_reference: identity.reference.clone(),
            })
        }
        (None, Some(identity)) => Ok((
            ArtifactPreparationPolicy::LocalDevelopment,
            identity.image_id.clone(),
        )),
    }
}

/// Returns the rendered catalog reference of an engine artifact and, when it is digest-pinned,
/// its canonical digest reference.
fn engine_image_reference(
    artifact: &EngineArtifact,
) -> Result<(String, Option<String>), ModelLaunchResolutionError> {
    let reference = dotcore_domain::oci::engine_artifact_reference(artifact).ok_or(
        ModelLaunchResolutionError::InvalidConfiguration(
            "selected engine artifact has no OCI reference",
        ),
    )?;
    let invalid_reference = |error| {
        ModelLaunchResolutionError::CatalogResolution(CatalogError::Invalid(anyhow::Error::new(
            error,
        )))
    };
    Ok((
        dotcore_domain::oci::render_reference(reference).map_err(invalid_reference)?,
        immutable_remote_launch_identity(reference).map_err(invalid_reference)?,
    ))
}

/// Evaluates generic selection and values without a target, once per hardware class the profile's
/// configuration supports and in declaration order, without invoking engine semantics or building
/// a snapshot. Each result takes the first approved engine artifact, whose release shares the
/// parameter schema of every approved release, and keeps the estimates of values a launch would
/// reject, with the reason.
pub(crate) fn estimate_local_values_per_class(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
) -> Result<Vec<ResolvedLocalModelValues>, ModelLaunchResolutionError> {
    select_local_model_per_class(
        catalog,
        model_id,
        profile_id,
        &configuration.model_artifact_binding_id,
        &picked_engine_release(catalog, model_id, profile_id, configuration)?,
    )?
    .into_iter()
    .map(|selection| evaluate_selected_values(catalog, profile_id, configuration, selection))
    .collect()
}

/// Outcome of resolving one selection on one supported hardware class, with the class and how
/// well the catalog sizes the selection there, known even when resolution fails.
pub(crate) struct HardwareClassResolution {
    pub(crate) hardware_class_id: String,
    pub(crate) sizing_status: SizingStatus,
    pub(crate) resolved: Result<ResolvedLocalModelValues, ModelLaunchResolutionError>,
}

/// Resolves generic selection and values without a target like
/// [`estimate_local_values_per_class`], but rejects values a launch can't start and keeps each
/// supported hardware class's own outcome next to its identifier, so one class failing doesn't
/// hide the others. Fails only when the selection itself can't be read.
pub(crate) fn resolve_local_values_each_class(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
) -> Result<Vec<HardwareClassResolution>, ModelLaunchResolutionError> {
    Ok(select_local_model_per_class(
        catalog,
        model_id,
        profile_id,
        &configuration.model_artifact_binding_id,
        &picked_engine_release(catalog, model_id, profile_id, configuration)?,
    )?
    .into_iter()
    .map(|selection| HardwareClassResolution {
        hardware_class_id: selection
            .hardware_support
            .hardware_class
            .hardware_class_id
            .clone(),
        sizing_status: selection_sizing_status(catalog, &selection),
        resolved: resolve_selected_values(catalog, profile_id, configuration, selection),
    })
    .collect())
}

/// Resolves generic selection and values for one configured execution target, whose observed
/// facts pick the engine artifact and the hardware class, without building a snapshot.
pub(crate) fn resolve_local_values_on_target(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
    target_inventory: &TargetCapabilityInventory,
) -> Result<ResolvedLocalModelValues, ModelLaunchResolutionError> {
    let selected_target = select_target_capabilities(target, target_inventory)
        .map_err(ModelLaunchResolutionError::TargetCapability)?;
    resolve_local_values_for_target(
        catalog,
        model_id,
        profile_id,
        configuration,
        &selected_target,
    )
}

/// Selects the engine configuration and release one local selection launches with on one
/// configured execution target, whose observed facts pick them, before any value is evaluated.
pub(crate) fn select_local_model_on_target(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    binding_id: &str,
    target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
    target_inventory: &TargetCapabilityInventory,
) -> Result<LocalModelSelection, ModelLaunchResolutionError> {
    let selected_target = select_target_capabilities(target, target_inventory)
        .map_err(ModelLaunchResolutionError::TargetCapability)?;
    select_local_model(
        catalog,
        model_id,
        profile_id,
        binding_id,
        &EngineReleasePick::default(),
        &selected_target,
    )
}

/// Evaluates values for resource estimates on target capabilities the caller already selected,
/// like [`resolve_local_values_for_target`], keeping the estimates of values a launch would
/// reject, with the reason.
pub(crate) fn estimate_local_values_on_target(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    target: &SelectedTargetCapabilities,
) -> Result<ResolvedLocalModelValues, ModelLaunchResolutionError> {
    let selection = select_local_model(
        catalog,
        model_id,
        profile_id,
        &configuration.model_artifact_binding_id,
        &picked_engine_release(catalog, model_id, profile_id, configuration)?,
        target,
    )?;
    evaluate_selected_values(catalog, profile_id, configuration, selection)
}

/// Completes a local configuration with the selected profile's catalog defaults on the engine
/// release it runs before resolution. An empty binding ID takes the profile's default binding.
/// Engine parameter values merge per parameter, for an absent or supplied set alike: a supplied
/// value wins, then the profile default, then the engine default. The context values and
/// parameters with no default stay out for resolution to derive, from the engine release's context
/// behavior or from sizing.
pub(crate) fn apply_profile_defaults(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
) -> Result<LocalModelDeploymentConfiguration, ModelLaunchResolutionError> {
    let picked = picked_engine_release(catalog, model_id, profile_id, configuration)?;
    let mut configuration = configuration.clone();
    let (default_binding_id, default_parameter_values) = catalog
        .local_defaults_for(model_id, profile_id, &picked)
        .ok_or_else(|| ModelLaunchResolutionError::ProfileDefaultsUnavailable {
            model_id: model_id.0.clone(),
            profile_id: profile_id.to_owned(),
        })?;
    if configuration.model_artifact_binding_id.is_empty() {
        configuration.model_artifact_binding_id = default_binding_id;
    }
    configuration.engine_parameter_values = Some(overlay_parameter_defaults(
        &configuration.engine_parameter_values.unwrap_or_default(),
        &default_parameter_values,
    ));
    Ok(configuration)
}

/// Resolves generic selection and values on target capabilities the caller already selected,
/// whose facts pick the engine artifact and the hardware class, without building a snapshot.
pub(crate) fn resolve_local_values_for_target(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    target: &SelectedTargetCapabilities,
) -> Result<ResolvedLocalModelValues, ModelLaunchResolutionError> {
    let selection = select_local_model(
        catalog,
        model_id,
        profile_id,
        &configuration.model_artifact_binding_id,
        &picked_engine_release(catalog, model_id, profile_id, configuration)?,
        target,
    )?;
    resolve_selected_values(catalog, profile_id, configuration, selection)
}

/// Evaluates the selection's values and rejects those a launch can't start.
fn resolve_selected_values(
    catalog: &Catalog,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    selection: LocalModelSelection,
) -> Result<ResolvedLocalModelValues, ModelLaunchResolutionError> {
    evaluate_selected_values(catalog, profile_id, configuration, selection)?.into_launchable()
}

/// Validates the configuration's engine parameter values against the selection's release, decides
/// its memory mode and evaluates its memory: derived values, then estimates. Values each in range
/// that a launch rejects together still get estimates, with the rejection kept beside them.
fn evaluate_selected_values(
    catalog: &Catalog,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    selection: LocalModelSelection,
) -> Result<ResolvedLocalModelValues, ModelLaunchResolutionError> {
    let EvaluatedValues {
        engine_parameter_values,
        pre_derivation_parameter_count,
        derived_engine_parameter_values,
        engine_parameter_schema,
        option_values,
        estimates,
        memory,
        available_modes,
        has_sizing_record,
        sizing_status,
        launch_rejection,
    } = evaluate_values(catalog, profile_id, configuration, &selection)?;
    Ok(ResolvedLocalModelValues {
        selection,
        engine_parameter_values,
        pre_derivation_parameter_count,
        derived_engine_parameter_values,
        engine_parameter_schema,
        option_values,
        estimates,
        memory,
        available_modes,
        has_sizing_record,
        sizing_status,
        launch_rejection,
    })
}

/// Evaluates a selection's values as [`evaluate_selected_values`] does without taking the
/// selection, so a caller can evaluate it again with other values.
pub(crate) fn evaluate_values(
    catalog: &Catalog,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
    selection: &LocalModelSelection,
) -> Result<EvaluatedValues, ModelLaunchResolutionError> {
    let supplied = configuration.engine_parameter_values.as_ref().ok_or(
        ModelLaunchResolutionError::InvalidConfiguration(
            "local deployment configuration has no engine parameter values",
        ),
    )?;
    // Defaults of parameters only some of the profile's configurations carry join here, once the
    // target picked the configuration.
    let engine_parameter_values = &overlay_parameter_defaults(
        supplied,
        &selected_configuration_defaults(catalog, selection)?,
    );
    let schema = selection.engine_release.parameter_schema.clone().ok_or(
        ModelLaunchResolutionError::InvalidConfiguration(
            "selected engine release has no parameter schema",
        ),
    )?;
    let mut parameter_errors = Vec::new();
    validate_supplied_parameter_values(
        engine_parameter_values,
        &selection.engine_release,
        profile_id,
        &mut parameter_errors,
    );
    if let Some(error) = parameter_errors.into_iter().next() {
        return Err(ModelLaunchResolutionError::InvalidParameterValues(error));
    }

    let option_values = resolve_model_option_values(
        &selection.model.options,
        &selection.configuration,
        &selection.profile,
        &configuration.option_overrides,
    )
    .map_err(ModelLaunchResolutionError::InvalidOptionValues)?;
    let sizing_unavailable =
        |source: anyhow::Error| ModelLaunchResolutionError::SizingUnavailable {
            binding_id: selection.binding.binding_id.clone(),
            options: describe_options(&option_values),
            source,
        };

    let hardware_class_id = selection
        .hardware_support
        .hardware_class
        .hardware_class_id
        .clone();
    let sizing_record = catalog.sizing_record(
        &selection.model.model_id,
        &selection.configuration.configuration_id,
        &hardware_class_id,
        &selection.binding.binding_id,
    );
    let has_sizing_record = sizing_record.is_some_and(|record| {
        !selection.context.request_cap_only
            || record.engine_release_id == selection.engine_release.engine_release_id
    });
    let sizing_status = selection_sizing_status(catalog, selection);
    let available = AvailableModes::of(
        selection,
        &schema,
        has_sizing_record,
        engine_parameter_values,
    );
    let memory_mode = resolve_mode(
        configuration.memory_mode.as_ref(),
        available,
        !selection.context.request_cap_only && sizing_status != SizingStatus::NotSized,
        engine_parameter_values,
    );
    check_supplied(memory_mode, &schema, engine_parameter_values)
        .map_err(ModelLaunchResolutionError::InvalidParameterValues)?;
    check_available(memory_mode, available)?;
    if selection.context.request_cap_only
        && selection
            .context
            .values(engine_parameter_values)
            .total_context
            .is_some()
    {
        return Err(ModelLaunchResolutionError::InvalidParameterValues(
            anyhow::anyhow!("This configuration accepts context per request, not total context"),
        ));
    }

    // The derived context values count as derived, and sizing may read them. Where the engine
    // sizes itself, sizing derives nothing.
    let derived_context_values = match memory_mode {
        MemoryMode::ByContext => selection
            .context
            .derived_context_values(engine_parameter_values),
        MemoryMode::FullGpu => selection
            .context
            .full_gpu_context_values(engine_parameter_values),
    };
    let mut sizing_inputs = engine_parameter_values.clone();
    sizing_inputs
        .values
        .extend(derived_context_values.iter().cloned());
    let sizing_derived = match memory_mode {
        MemoryMode::ByContext => catalog
            .derive_local_parameters(
                &selection.model.model_id,
                &selection.configuration.configuration_id,
                &hardware_class_id,
                &selection.binding.binding_id,
                &sizing_inputs,
                &option_values,
            )
            .map_err(|error| sizing_unavailable(anyhow::Error::new(error)))?,
        MemoryMode::FullGpu => Vec::new(),
    };
    let mut derived_values = sizing_derived
        .into_iter()
        .map(|(parameter_id, value)| ParameterValue {
            parameter_id,
            value: Some(EngineParameterValueKind::UnsignedInteger(value)),
        })
        .chain(derived_context_values)
        .collect::<Vec<_>>();
    derived_values.sort_by(|left, right| left.parameter_id.cmp(&right.parameter_id));
    let derived_engine_parameter_values = ParameterValues {
        values: derived_values,
    };
    validate_derived_ranges(&derived_engine_parameter_values, &schema)?;
    let mut complete_values = engine_parameter_values.clone();
    // The prefix holds the validated supplied values and defaults, not the context or sizing
    // values appended for this particular launch.
    let pre_derivation_parameter_count = complete_values.values.len();
    complete_values
        .values
        .extend(derived_engine_parameter_values.values.iter().cloned());
    check_complete(memory_mode, &schema, &complete_values).map_err(sizing_unavailable)?;
    let optional = memory_mode.may_leave_to_engine(&schema, selection.context.request_cap_only);
    let mut parameter_errors = Vec::new();
    // Only creation completes secrets, after sizing, so previews and placement never need one.
    validate_parameter_values(
        &complete_values,
        &selection.engine_release,
        profile_id,
        &optional,
        &mut parameter_errors,
    );
    if let Some(error) = parameter_errors.into_iter().next() {
        return Err(ModelLaunchResolutionError::InvalidParameterValues(error));
    }
    let launch_rejection = selection.context.check_launch(&complete_values).err();

    let memory = resolve_memory(
        memory_mode,
        has_sizing_record,
        EngineContext::claims_while_running(
            selection.engine_release.engine_kind,
            &selection.configuration,
            selection
                .engine_target
                .as_ref()
                .map(|target| target.accelerator),
            has_sizing_record,
            &option_values,
        ),
        selection.target_memory.as_ref(),
        &schema,
        &complete_values,
        || {
            catalog
                .evaluate_local_sizing_inputs(
                    &selection.model.model_id,
                    &selection.configuration.configuration_id,
                    &hardware_class_id,
                    &selection.binding.binding_id,
                    Some(selection.model_artifact.artifact_id.as_str()),
                    &selection.binding.auxiliary_artifact_ids,
                    &complete_values,
                    &option_values,
                )
                .map_err(|error| sizing_unavailable(anyhow::Error::new(error)))
        },
    );
    // Values a launch rejects may have no sizing at all; their rejection says more.
    let ((estimates, memory), launch_rejection) = match (memory, launch_rejection) {
        (Ok(memory), launch_rejection) => (memory, launch_rejection),
        (Err(_), Some(rejection)) => {
            return Err(ModelLaunchResolutionError::LaunchRejected(rejection));
        }
        (Err(error), None) => return Err(error),
    };
    let mut memory = memory;
    if selection.context.request_cap_only && memory_mode == MemoryMode::ByContext {
        memory.engine_margin_bytes = selection
            .target_memory
            .as_ref()
            .and_then(|target| target.whole_pool_claim.as_ref())
            .and_then(|claim| claim.margin_bytes);
    }
    Ok(EvaluatedValues {
        engine_parameter_values: complete_values,
        pre_derivation_parameter_count,
        derived_engine_parameter_values,
        engine_parameter_schema: schema,
        option_values,
        estimates,
        memory,
        available_modes: available,
        has_sizing_record,
        sizing_status,
        launch_rejection,
    })
}

/// How well the catalog sizes a selection's binding on its hardware class for the engine release
/// it runs.
/// The profile's engine parameter defaults on the selected configuration and engine release,
/// including those of parameters the profile's other configurations exclude.
fn selected_configuration_defaults(
    catalog: &Catalog,
    selection: &LocalModelSelection,
) -> Result<ParameterValues, ModelLaunchResolutionError> {
    let model_id = CatalogModelId(selection.model.model_id.clone());
    catalog
        .local_configuration_defaults_for(
            &model_id,
            &selection.profile.profile_id,
            &selection.configuration.configuration_id,
            &selection.engine_release_pick,
        )
        .ok_or_else(|| ModelLaunchResolutionError::ProfileDefaultsUnavailable {
            model_id: model_id.0,
            profile_id: selection.profile.profile_id.clone(),
        })
}

fn selection_sizing_status(catalog: &Catalog, selection: &LocalModelSelection) -> SizingStatus {
    catalog.sizing_status(
        &selection.model.model_id,
        &selection.configuration.configuration_id,
        &selection.hardware_support.hardware_class.hardware_class_id,
        &selection.binding.binding_id,
        &selection.engine_release.engine_release_id,
    )
}

/// Reads one local selection's catalog declarations on the `picked` engine release and picks the
/// profile configuration, its approved engine artifact and the most specific supported hardware
/// class for the target.
fn select_local_model(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    binding_id: &str,
    picked: &EngineReleasePick,
    target: &SelectedTargetCapabilities,
) -> Result<LocalModelSelection, ModelLaunchResolutionError> {
    let PickedConfiguration {
        declarations,
        engine_artifact,
        hardware_support,
    } = pick_profile_configuration(catalog, model_id, profile_id, binding_id, picked, target)?;
    let SelectedEngineArtifact {
        artifact: engine_artifact,
        target: engine_target,
    } = engine_artifact;
    let engine_release = declarations.engine_release;

    let context = engine_context(
        &engine_release,
        &declarations.model,
        &declarations.configuration,
    )?;
    Ok(LocalModelSelection {
        model: declarations.model,
        profile: declarations.profile,
        configuration: declarations.configuration,
        binding: declarations.binding,
        engine_release,
        engine_release_pick: picked.clone(),
        engine_artifact,
        engine_target: Some(engine_target),
        hardware_support,
        model_artifact: declarations.model_artifact,
        context,
        target_memory: Some(TargetMemory {
            memory_architecture: target.memory_architecture,
            whole_pool_claim: whole_pool_claim(&target.capacity),
        }),
    })
}

/// Picks the configuration of a profile that one local selection runs on the target on the
/// `picked` engine release, and returns its catalog declarations.
pub(crate) fn select_profile_configuration(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    binding_id: &str,
    picked: &EngineReleasePick,
    target: &SelectedTargetCapabilities,
) -> Result<CatalogLocalModelDeclarations, ModelLaunchResolutionError> {
    pick_profile_configuration(catalog, model_id, profile_id, binding_id, picked, target)
        .map(|picked| picked.declarations)
}

/// One profile configuration picked for a target, with its engine artifact and hardware class.
struct PickedConfiguration {
    declarations: CatalogLocalModelDeclarations,
    engine_artifact: SelectedEngineArtifact,
    hardware_support: SupportedHardwareClass,
}

/// Picks the profile configuration for the target on the `picked` engine release. The candidates
/// are the profile's configurations holding the binding with an engine artifact for the target;
/// the one owning the most specific matching hardware class wins.
fn pick_profile_configuration(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    binding_id: &str,
    picked: &EngineReleasePick,
    target: &SelectedTargetCapabilities,
) -> Result<PickedConfiguration, ModelLaunchResolutionError> {
    let variants = catalog
        .local_model_declarations(model_id, profile_id, binding_id, picked)
        .map_err(ModelLaunchResolutionError::CatalogResolution)?;
    // Configurations without the binding are left out, and the failure names them.
    let without_binding = variants.first().map_or(0, |declarations| {
        declarations.profile.configuration_ids.len() - variants.len()
    });
    let mut candidates = Vec::new();
    let mut artifact_failure: Option<EngineArtifactSelectionError> = None;
    for declarations in variants {
        match select_approved_engine_artifact(
            declarations.engine_release.artifacts.iter().cloned(),
            target,
            engine_artifact_kinds(declarations.engine_release.engine_kind),
        ) {
            Ok(selected) => candidates.push((declarations, selected)),
            // A configuration whose artifact matched the platform explains more than one whose
            // artifacts didn't.
            Err(error) => {
                if artifact_failure
                    .as_ref()
                    .is_none_or(|kept| matches!(kept, EngineArtifactSelectionError::NoMatch { .. }))
                {
                    artifact_failure = Some(error);
                }
            }
        }
    }
    if candidates.is_empty() {
        let error = artifact_failure.ok_or(ModelLaunchResolutionError::InvalidConfiguration(
            "selected profile has no configuration",
        ))?;
        if without_binding == 0 {
            return Err(ModelLaunchResolutionError::EngineArtifactSelection(error));
        }
        return Err(ModelLaunchResolutionError::BindingNotOnTarget {
            model_id: model_id.0.clone(),
            profile_id: profile_id.to_owned(),
            binding_id: binding_id.to_owned(),
            source: Box::new(error),
        });
    }

    let supported = candidates
        .iter()
        .flat_map(|(declarations, _)| declarations.hardware_support.iter().cloned())
        .collect();
    let hardware_support = select_hardware_class(supported, target).map_err(|source| {
        ModelLaunchResolutionError::HardwareClassSelection {
            model_id: model_id.0.clone(),
            profile_id: profile_id.to_owned(),
            source: Box::new(source),
        }
    })?;
    let hardware_class_id = &hardware_support.hardware_class.hardware_class_id;
    // Catalog validation keeps hardware class ids unique across a profile's configurations.
    let (declarations, engine_artifact) = candidates
        .into_iter()
        .find(|(declarations, _)| {
            declarations
                .hardware_support
                .iter()
                .any(|support| &support.hardware_class.hardware_class_id == hardware_class_id)
        })
        .ok_or(ModelLaunchResolutionError::InvalidConfiguration(
            "selected hardware class belongs to no profile configuration",
        ))?;
    Ok(PickedConfiguration {
        declarations,
        engine_artifact,
        hardware_support,
    })
}

/// Reads one local selection's catalog declarations on the `picked` engine release without a
/// target: one selection per supported hardware class of each profile configuration holding the
/// binding, in declaration order, each with its configuration's first approved engine artifact.
fn select_local_model_per_class(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    binding_id: &str,
    picked: &EngineReleasePick,
) -> Result<Vec<LocalModelSelection>, ModelLaunchResolutionError> {
    let variants = catalog
        .local_model_declarations(model_id, profile_id, binding_id, picked)
        .map_err(ModelLaunchResolutionError::CatalogResolution)?;
    let mut selections = Vec::new();
    for declarations in variants {
        let first = declarations
            .engine_release
            .artifacts
            .first()
            .cloned()
            .ok_or(ModelLaunchResolutionError::InvalidConfiguration(
                "selected engine release has no artifacts",
            ))?;
        let context = engine_context(
            &declarations.engine_release,
            &declarations.model,
            &declarations.configuration,
        )?;
        selections.extend(
            declarations
                .hardware_support
                .into_iter()
                .map(|hardware_support| LocalModelSelection {
                    model: declarations.model.clone(),
                    profile: declarations.profile.clone(),
                    configuration: declarations.configuration.clone(),
                    binding: declarations.binding.clone(),
                    engine_release: declarations.engine_release.clone(),
                    engine_release_pick: picked.clone(),
                    engine_artifact: first.clone(),
                    engine_target: None,
                    hardware_support,
                    model_artifact: declarations.model_artifact.clone(),
                    context: context.clone(),
                    target_memory: None,
                }),
        );
    }
    Ok(selections)
}

/// Reads the context behavior of a model's configuration on an engine release.
fn engine_context(
    engine_release: &EngineRelease,
    model: &Model,
    configuration: &ModelEngineConfiguration,
) -> Result<EngineContext, ModelLaunchResolutionError> {
    let schema = engine_release.parameter_schema.as_ref().ok_or(
        ModelLaunchResolutionError::InvalidConfiguration(
            "selected engine release has no parameter schema",
        ),
    )?;
    EngineContext::for_configuration(engine_release.engine_kind, model, configuration, schema)
        .map_err(ModelLaunchResolutionError::ContextBehavior)
}

/// The engine release a local configuration runs: the one it names when its profile can run it,
/// else the one the profile resolves to.
pub(crate) fn picked_engine_release(
    catalog: &Catalog,
    model_id: &CatalogModelId,
    profile_id: &str,
    configuration: &LocalModelDeploymentConfiguration,
) -> Result<EngineReleasePick, ModelLaunchResolutionError> {
    catalog
        .pick_engine_release(model_id, profile_id, &configuration.engine_release_id)
        .map_err(ModelLaunchResolutionError::EngineReleaseNotRunnable)
}

/// Captures one upstream template in an immutable controller-owned deployment snapshot.
pub fn resolve_upstream_snapshot(
    catalog: &Catalog,
    upstream_model_template_id: &str,
) -> Option<ModelDeploymentSnapshot> {
    let template = catalog.upstream_model_template(upstream_model_template_id)?;
    Some(ModelDeploymentSnapshot {
        source: Some(ModelDeploymentSnapshotSource::Upstream(
            UpstreamModelDeploymentSnapshot {
                upstream_model_template: Some(template),
            },
        )),
    })
}

/// Failures while resolving the launch identity of a selected engine artifact for the
/// development workload facade.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EngineLaunchIdentityError {
    #[error(transparent)]
    LocalImage(LocalImageIdentityResolutionError),
}

/// Failures while producing one immutable local launch snapshot.
#[derive(Debug, thiserror::Error)]
pub enum ModelLaunchResolutionError {
    #[error("target capability selection failed: {0}")]
    TargetCapability(#[source] TargetCapabilitySelectionError),

    #[error("approved engine artifact selection failed: {0}")]
    EngineArtifactSelection(#[source] EngineArtifactSelectionError),

    #[error(
        "profile {profile_id:?} of catalog model {model_id:?} cannot run on the target: {source}"
    )]
    HardwareClassSelection {
        model_id: String,
        profile_id: String,
        #[source]
        source: Box<HardwareClassSelectionError>,
    },

    #[error(
        "execution target {execution_target_id:?} has {device_count} accelerator devices, but the profile's launch uses {required}"
    )]
    AcceleratorDeviceCountMismatch {
        execution_target_id: String,
        device_count: usize,
        required: u32,
    },

    #[error(
        "profile {profile_id:?} of catalog model {model_id:?} cannot run binding {binding_id:?} on the target: the configurations holding it have no engine artifact for the target ({source}), and the binding is not in the other configurations"
    )]
    BindingNotOnTarget {
        model_id: String,
        profile_id: String,
        binding_id: String,
        #[source]
        source: Box<EngineArtifactSelectionError>,
    },

    #[error("could not resolve catalog model: {0}")]
    CatalogResolution(#[source] CatalogError),

    /// The configuration names an engine release its profile can't run; the operator picks one
    /// of the releases the error lists.
    #[error(transparent)]
    EngineReleaseNotRunnable(EngineReleaseNotRunnable),

    #[error("local deployment configuration is invalid: {0}")]
    InvalidConfiguration(&'static str),

    #[error(
        "Catalog model {model_id:?} profile {profile_id:?} declares no defaults for the omitted engine configuration; supply the model artifact binding and engine parameter values"
    )]
    ProfileDefaultsUnavailable {
        model_id: String,
        profile_id: String,
    },

    #[error("could not realize local engine state: {0}")]
    EngineRealization(#[source] anyhow::Error),

    /// The configuration's engine parameter values break a rule of the engine release or the
    /// engine; the operator fixes it by changing the values.
    #[error("invalid engine parameter values: {0}")]
    InvalidParameterValues(#[source] anyhow::Error),

    /// The configuration's model option overrides don't fit the model's options; the operator
    /// fixes it by changing the overrides.
    #[error("invalid model option values: {0}")]
    InvalidOptionValues(#[source] anyhow::Error),

    /// A custom argument sets something the engine integration already resolves; the operator
    /// fixes it by removing the argument.
    #[error(transparent)]
    ConflictingCustomArgument(CustomArgumentConflict),

    #[error("could not translate local model launch plan: {0}")]
    LaunchPlan(#[source] anyhow::Error),

    #[error("could not generate secret engine parameter {parameter_id:?}: {source}")]
    SecretGeneration {
        parameter_id: String,
        #[source]
        source: anyhow::Error,
    },

    #[error(
        "Engine artifact {reference:?} is digest-pinned or a Nix artifact and takes no resolved launch identity"
    )]
    EngineIdentityUnexpected { reference: String },

    #[error(
        "Engine image {reference:?} was selected, but the local image identity was resolved for {resolved_reference:?}"
    )]
    EngineImageIdentityMismatch {
        reference: String,
        resolved_reference: String,
    },

    #[error(
        "Catalog sizing is unavailable for binding {binding_id:?} with options {options}: {source}"
    )]
    SizingUnavailable {
        binding_id: String,
        options: String,
        #[source]
        source: anyhow::Error,
    },

    #[error(
        "derived engine parameter {parameter_id:?} value {value} is outside its range {range}; adjust the parameters it derives from or supply it explicitly"
    )]
    DerivedParameterOutOfRange {
        parameter_id: String,
        value: u64,
        range: String,
    },

    /// A launch can't start the configuration's engine parameter values together; the operator
    /// fixes it by changing the value the rejection names.
    #[error("engine parameter values can't launch: {0}")]
    LaunchRejected(#[source] LaunchRejection),

    #[error("the engine release's context behavior can't be read: {0}")]
    ContextBehavior(#[source] ContextBehaviorError),

    /// By context, the launch needs a memory value only the catalog's sizing gives, and the
    /// catalog doesn't size this selection; the operator deploys it in full GPU instead.
    #[error(
        "by-context mode needs the catalog's sizing for this model on this hardware, and it has none; deploy in full GPU mode, where the engine's memory limit is the memory free on the target"
    )]
    ByContextNeedsSizing,

    #[error(
        "this engine configuration cannot guarantee a full context for each request; deploy in full GPU mode without a total context"
    )]
    ByContextUnsupported,

    /// Full GPU claims the target's whole memory pool, but the target's memory reading doesn't
    /// say how much that is; the operator retries once the node reports its memory.
    #[error(
        "full GPU mode claims the target's whole memory pool, but its memory reading doesn't give the pool's size or free memory"
    )]
    FreeMemoryUnknown,

    /// Full GPU claims the memory the target has free, and none is left; the operator frees
    /// memory there or picks another target.
    #[error(
        "no free GPU memory: full GPU mode claims the memory the target has free, and other workloads hold all of it"
    )]
    NoFreeGpuMemory,

    /// Full GPU claims the memory the target has free, but another workload's claim there is of
    /// unknown size; the operator retries once that workload's memory use is measured.
    #[error(
        "full GPU mode claims the memory the target has free, but how much {workload} claims there isn't known yet; retry once its memory use is measured"
    )]
    ClaimUnknown { workload: String },
}

/// The transport form of a launch rejection: the parameter, the reason and the values involved.
fn launch_rejection_message(rejection: &LaunchRejection) -> ProtoLaunchRejection {
    let reason = match &rejection.kind {
        LaunchRejectionKind::AboveModelMaximum { .. } => LaunchRejectionReason::AboveModelMaximum,
        LaunchRejectionKind::AboveTotalContext { .. } => LaunchRejectionReason::AboveTotalContext,
        LaunchRejectionKind::AboveDerivedTotal { .. } => LaunchRejectionReason::AboveDerivedTotal,
        LaunchRejectionKind::NotStepMultiple { .. } => LaunchRejectionReason::NotStepMultiple,
    };
    ProtoLaunchRejection {
        parameter_id: rejection.parameter_id.clone(),
        reason: reason as i32,
        value: rejection.kind.value(),
        limit: rejection.kind.limit(),
    }
}

/// Rejects derived values outside their unsigned schema range with the offending value.
fn validate_derived_ranges(
    derived: &ParameterValues,
    schema: &EngineParameterSchema,
) -> Result<(), ModelLaunchResolutionError> {
    for value in &derived.values {
        let Some(EngineParameterValueKind::UnsignedInteger(derived_value)) = value.value else {
            continue;
        };
        let Some(EngineParameterType::UnsignedInteger(range)) = schema
            .parameters
            .iter()
            .find(|definition| definition.parameter_id == value.parameter_id)
            .and_then(|definition| definition.parameter_type.as_ref())
        else {
            continue;
        };
        if !unsigned_range_contains(range, derived_value) {
            return Err(ModelLaunchResolutionError::DerivedParameterOutOfRange {
                parameter_id: value.parameter_id.clone(),
                value: derived_value,
                range: unsigned_range_text(range),
            });
        }
    }
    Ok(())
}

/// Renders option values as `option.parameter=value` pairs for sizing diagnostics.
fn describe_options(option_values: &[ModelOptionValues]) -> String {
    let pairs = option_values
        .iter()
        .flat_map(|option| {
            option.values.iter().map(move |parameter| {
                let value = match parameter.value.as_ref() {
                    Some(OptionParameterValueKind::Boolean(value)) => value.to_string(),
                    Some(OptionParameterValueKind::UnsignedInteger(value)) => value.to_string(),
                    Some(OptionParameterValueKind::String(value)) => value.clone(),
                    None => "unset".to_owned(),
                };
                format!("{}.{}={value}", option.option_id, parameter.parameter_id)
            })
        })
        .collect::<Vec<_>>();
    if pairs.is_empty() {
        "none".to_owned()
    } else {
        pairs.join(", ")
    }
}

/// The accelerator and host memory among sizing's `estimates`, each absent when sizing gives none.
fn memory_estimate(estimates: &[ScalarResourceEstimate]) -> Estimate {
    let bytes = |resource: &str| {
        estimates
            .iter()
            .find(|estimate| estimate.resource == resource)
            .map(|estimate| estimate.value)
    };
    Estimate {
        accelerator_bytes: bytes(ACCELERATOR_MEMORY_RESOURCE),
        host_bytes: bytes(HOST_MEMORY_RESOURCE),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use dotcore_catalog::test_support::FITTED_BINDING_SIZING;
    use dotcore_catalog::{
        ACCELERATOR_MEMORY_RESOURCE, Catalog, CatalogModelId, OciArtifactPolicy,
        shared_parameters::{
            CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
            TOTAL_CONTEXT_PARAMETER_ID,
        },
    };
    use dotcore_domain::test_support::nix;
    use dotcore_domain::{ExecutionPlatform, MemoryArchitecture};
    use dotcore_proto::dotcore::model::v1::portable_model_launch_argument_token::Value as LaunchArgumentValue;
    use dotcore_proto::dotcore::site::v1::{
        ModelRuntimeBinding, execution_target, model_runtime_binding,
    };
    use dotcore_proto::dotcore::{
        catalog::v1::{
            HardwareRequirements, ModelOptionParameterValue, ModelOptionValues, NixSystemStorePath,
            ParameterValue, ParameterValues, Selector, StorageBinding, StorageEnvironmentVariable,
            StorageKind, StoragePlacement, ThinkingDeclaration, ThinkingEffort,
            ThinkingEffortLevel, ThinkingLevel, model_option_parameter_value, parameter_value,
            thinking_declaration,
        },
        engine::{
            llama_cpp::v1::LlamaCppResolvedModelState, v1::resolved_engine_model_state::State,
        },
        model::v1::{
            DeploymentMemoryMode, LocalModelDeploymentConfiguration, ResolvedHardwareSupport,
            ResolvedSizing,
        },
    };
    use prost::Message;

    use super::{
        ArtifactPreparationPolicy, EngineArtifact, EngineArtifactKind, EngineArtifactSelection,
        EngineLaunchIdentity, ModelLaunchResolutionError, NixArtifact,
        ResolvedHardwareRequirementsValue, ResolvedLocalModelDeploymentSnapshot,
        ResolvedLocalModelValues, apply_profile_defaults, engine_launch_identity,
        estimate_local_values_per_class, resolve_local_launch, resolve_local_values_on_target,
        select_engine_artifact, validate_target_accelerator_devices,
    };
    use crate::inference::memory_mode::MemoryMode;
    use crate::model::engine::declaration_validator;
    use crate::model::engine::test_support::TAG_ONLY_ENGINE_REFERENCE;
    use crate::model::engine_artifact_selection::EngineArtifactSelectionError;

    #[test]
    fn resolved_snapshot_retains_the_selected_target_and_the_declared_request_kinds_and_thinking() {
        let catalog = thinking_catalog();
        let (target, inventory) =
            crate::model::engine::test_support::execution_target_capabilities_with_memory(
                dotcore_domain::ExecutionPlatform::linux_arm64(),
                dotcore_domain::MemoryArchitecture::Unified,
            );
        let snapshot = resolve_local_launch(
            &catalog,
            &CatalogModelId("fixture-model".to_owned()),
            "fixture-profile",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "fixture-artifact".to_owned(),
                engine_parameter_values: Some(ParameterValues {
                    values: [prompt_cache_value(30_000)]
                        .into_iter()
                        .chain(context_and_request_values())
                        .collect(),
                }),
                custom_argument_tokens: Vec::new(),
                option_overrides: Vec::new(),
                memory_mode: None,
                engine_release_id: String::new(),
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("unified snapshot");

        assert_eq!(
            snapshot
                .selected_target
                .expect("selected target")
                .accelerator_memory_architecture(),
            dotcore_proto::dotcore::observation::v1::AcceleratorMemoryArchitecture::Unified
        );
        assert_eq!(
            snapshot.request_kinds,
            [dotcore_proto::dotcore::catalog::v1::InferenceRequestKind::Chat as i32]
        );
        assert_eq!(
            snapshot.thinking,
            Some(ThinkingDeclaration {
                control: Some(thinking_declaration::Control::Effort(ThinkingEffort {
                    levels: vec![ThinkingEffortLevel {
                        level: ThinkingLevel::High as i32,
                        value: "deep".to_owned(),
                    }],
                    off: Some("quiet".to_owned()),
                })),
            })
        );
    }

    #[test]
    fn resolved_snapshot_is_the_same_whatever_memory_is_free() {
        let catalog = fixture_catalog(&fixture_catalog_root());
        let (target, _) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_arm64(),
        );
        let resolve =
            |free_bytes: u64| {
                let inventory =
                dotcore_site::node::target_inventory::TargetCapabilityReconciler::reconcile_now([(
                        target.execution_target_id.as_str(),
                        target.site_node_id.as_str(),
                    )], [
                        dotcore_site::node::target_inventory::RuntimePlatformObservation::available(
                            &target.execution_target_id,
                            dotcore_domain::ExecutionPlatform::linux_arm64(),
                        ),
                    ], [
                        dotcore_site::node::target_inventory::NodeAcceleratorObservation::nvidia(
                            &target.site_node_id,
                            "580.173.02",
                        )
                        .with_device_memory(
                            "GPU-0",
                            Some(34_190_917_632),
                            Some(34_190_917_632 - free_bytes),
                        ),
                    ]);
                resolve_local_launch(
                    &catalog,
                    &CatalogModelId("fixture-model".to_owned()),
                    "fixture-profile",
                    &LocalModelDeploymentConfiguration {
                        model_artifact_binding_id: "fixture-artifact".to_owned(),
                        engine_parameter_values: Some(ParameterValues {
                            values: [prompt_cache_value(30_000)]
                                .into_iter()
                                .chain(context_and_request_values())
                                .collect(),
                        }),
                        custom_argument_tokens: Vec::new(),
                        option_overrides: Vec::new(),
                        memory_mode: None,
                        engine_release_id: String::new(),
                    },
                    &target,
                    &inventory,
                    None,
                )
                .and_then(|resolution| {
                    resolution.generate_missing_secrets(&crate::RandomSecretGenerator)
                })
                .and_then(|resolution| resolution.into_snapshot())
                .expect("snapshot")
            };

        assert_eq!(resolve(1_000_000_000), resolve(30_000_000_000));
    }

    #[test]
    fn portable_launch_inputs_use_the_same_engine_validation_on_amd64_and_arm64() {
        let catalog = fixture_catalog(&fixture_catalog_root());
        let secret = "synthetic-required-launch-secret";
        for platform in [
            dotcore_domain::ExecutionPlatform::linux_amd64(),
            dotcore_domain::ExecutionPlatform::linux_arm64(),
        ] {
            let (target, inventory) =
                crate::model::engine::test_support::execution_target_capabilities(platform);
            let (snapshot, private) = resolve_local_launch(
                &catalog,
                &CatalogModelId("fixture-model".to_owned()),
                "fixture-profile",
                &LocalModelDeploymentConfiguration {
                    model_artifact_binding_id: "fixture-artifact".to_owned(),
                    engine_parameter_values: Some(ParameterValues {
                        values: [prompt_cache_value(30_000)]
                            .into_iter()
                            .chain(context_and_request_values())
                            .collect(),
                    }),
                    custom_argument_tokens: vec![
                        "--synthetic-secret".to_owned(),
                        secret.to_owned(),
                    ],
                    option_overrides: Vec::new(),
                    memory_mode: None,
                    engine_release_id: String::new(),
                },
                &target,
                &inventory,
                None,
            )
            .and_then(|resolution| {
                resolution.generate_missing_secrets(&crate::RandomSecretGenerator)
            })
            .and_then(|resolution| resolution.into_parts())
            .expect("manager admission");

            crate::model::engine::resolved_launch::validate_local_snapshot(&snapshot)
                .expect("worker retained-input validation");
            let encoded = snapshot.encode_to_vec();
            let round_trip =
                dotcore_proto::dotcore::model::v1::ResolvedLocalModelDeploymentSnapshot::decode(
                    encoded.as_slice(),
                )
                .expect("portable snapshot round trip");
            assert_eq!(round_trip, snapshot);
            let worker = crate::model::engine::resolved_launch::ResolvedModelLaunch::from_snapshot(
                &dotcore_proto::dotcore::model::v1::ModelDeploymentSnapshot {
                    source: Some(
                        dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source::Local(
                            round_trip,
                        ),
                    ),
                },
            )
            .expect("worker realization input");
            assert_eq!(
                private.launch_inputs.unwrap().custom_arguments,
                ["--synthetic-secret", secret]
            );
            assert!(
                !encoded
                    .windows(secret.len())
                    .any(|bytes| bytes == secret.as_bytes())
            );
            assert_eq!(
                worker.artifact,
                dotcore_artifact::ModelArtifactSource::HuggingFaceFile {
                    repository: "dotcore/fixture".to_owned(),
                    revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                    path: "fixture-Q8_0.gguf".to_owned(),
                    provenance_digest: "0".repeat(64),
                }
            );
        }
    }

    #[test]
    fn credential_free_snapshot_artifact_round_trips_for_worker_realization() {
        let catalog = split_snapshot_catalog();
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_arm64(),
        );
        let snapshot = resolve_local_launch(
            &catalog,
            &CatalogModelId("fixture-model".to_owned()),
            "fixture-profile",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "fixture-artifact".to_owned(),
                engine_parameter_values: Some(ParameterValues {
                    values: [prompt_cache_value(30_000)]
                        .into_iter()
                        .chain(context_and_request_values())
                        .collect(),
                }),
                ..Default::default()
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("snapshot artifact admission");

        let encoded = snapshot.encode_to_vec();
        let round_trip =
            dotcore_proto::dotcore::model::v1::ResolvedLocalModelDeploymentSnapshot::decode(
                encoded.as_slice(),
            )
            .expect("portable snapshot round trip");
        assert_eq!(round_trip, snapshot);
        let worker = crate::model::engine::resolved_launch::ResolvedModelLaunch::from_snapshot(
            &dotcore_proto::dotcore::model::v1::ModelDeploymentSnapshot {
                source: Some(
                    dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source::Local(
                        round_trip,
                    ),
                ),
            },
        )
        .expect("worker realization input");
        let dotcore_artifact::ModelArtifactSource::HuggingFaceSnapshot {
            repository,
            revision,
            files,
        } = worker.artifact
        else {
            panic!("snapshot artifact source")
        };
        assert_eq!(repository, "dotcore/fixture");
        assert_eq!(revision, "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(files.len(), 3);
        assert_eq!(
            files.get("fixture-Q8_0-00002-of-00003.gguf"),
            Some(&"2".repeat(64))
        );
        assert!(files.keys().all(|path| !Path::new(path).is_absolute()));
    }

    #[test]
    fn retained_launch_distinguishes_bindings_that_share_artifacts() {
        use crate::model::engine::resolved_launch::ResolvedModelLaunch;

        let catalog = variant_catalog(|model| {
            model.replace(
                "modelArtifactId: \"second-weights\"",
                "modelArtifactId: \"sized-weights\"",
            )
        });
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let resolve = |binding_id: &str| {
            resolve_local_launch(
                &catalog,
                &derived_model_id(),
                "balanced",
                &LocalModelDeploymentConfiguration {
                    model_artifact_binding_id: binding_id.to_owned(),
                    engine_parameter_values: Some(ParameterValues {
                        values: context_and_request_values(),
                    }),
                    ..Default::default()
                },
                &target,
                &inventory,
                None,
            )
            .and_then(|resolution| resolution.into_snapshot())
            .expect("selected binding resolves")
        };
        let first = resolve("sized");
        let second = resolve("second");
        assert_eq!(first.model_artifact, second.model_artifact);
        assert_eq!(first.auxiliary_artifacts, second.auxiliary_artifacts);
        let retained = |snapshot: &ResolvedLocalModelDeploymentSnapshot| {
            let yaml = dotcore_proto::yaml::to_string(snapshot).expect("serialize snapshot");
            let decoded = dotcore_proto::yaml::from_str(&yaml).expect("read retained snapshot");
            ResolvedModelLaunch::from_local_snapshot(&decoded).expect("reconstruct retained launch")
        };

        for (snapshot, binding_id) in [(&first, Some("sized")), (&second, Some("second"))] {
            assert_eq!(snapshot.model_artifact_binding_id.as_deref(), binding_id);
            let launch = retained(snapshot);
            let inputs = launch.launch_inputs();
            assert_eq!(inputs.model_artifact_binding_id.as_deref(), binding_id);
            assert_eq!(inputs.model_artifact_id, "sized-weights");
            assert_eq!(
                launch.artifact,
                ResolvedModelLaunch::from_local_snapshot(snapshot)
                    .expect("original launch")
                    .artifact,
            );
        }

        let old = ResolvedLocalModelDeploymentSnapshot {
            model_artifact_binding_id: None,
            ..second
        };
        let inputs = retained(&old).launch_inputs();
        assert_eq!(inputs.model_artifact_binding_id, None);
        assert_eq!(inputs.model_artifact_id, "sized-weights");
    }

    #[test]
    fn omitted_parameters_are_derived_retained_and_sized() {
        let catalog = derived_sizing_catalog("4096");
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );
        let configuration = LocalModelDeploymentConfiguration {
            model_artifact_binding_id: "sized".to_owned(),
            engine_parameter_values: Some(ParameterValues {
                values: context_and_request_values(),
            }),
            custom_argument_tokens: vec!["--verbose".to_owned()],
            option_overrides: Vec::new(),
            memory_mode: None,
            engine_release_id: String::new(),
        };

        let snapshot = resolve_local_launch(
            &catalog,
            &derived_model_id(),
            "balanced",
            &configuration,
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("derived snapshot");
        let values =
            resolve_local_values(&catalog, &derived_model_id(), "balanced", &configuration)
                .expect("derived values");

        let expected_values = ParameterValues {
            values: context_and_request_values()
                .into_iter()
                .chain([filled_context_per_request(), prompt_cache_value(4096)])
                .collect(),
        };
        assert_eq!(
            snapshot.engine_parameter_values,
            Some(expected_values.clone())
        );
        assert_eq!(
            snapshot.sizing,
            Some(ResolvedSizing {
                accelerator_memory_bytes: Some(100 + 3 * 4096),
                derived_engine_parameter_ids: vec![
                    "context-per-request".to_owned(),
                    "prompt-cache-memory-mib".to_owned(),
                ],
                host_memory_bytes: None,
                claim_while_running: false,
                engine_margin_bytes: None,
                whole_pool_claim: false,
                status: crate::model::engine::test_support::fitted(),
            })
        );
        assert_eq!(values.engine_parameter_values, expected_values);
        assert_eq!(
            values.derived_engine_parameter_values,
            ParameterValues {
                values: vec![filled_context_per_request(), prompt_cache_value(4096)],
            }
        );
        assert_eq!(Some(values.resolved_sizing()), snapshot.sizing);
    }

    #[test]
    fn the_snapshot_retains_the_matched_hardware_class_and_launches_on_one_device() {
        let catalog = hardware_class_catalog(
            r#"        hardwareRequirements:
          minimumMemoryBytesPerDevice: "8000000000"
          minimumSystemMemoryBytes: "16000000000"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "sized"
          - bindingId: "second"
      - hardwareClassId: "apple"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "sized"
          - bindingId: "second"
"#,
        );
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );

        let snapshot = resolve_local_launch(
            &catalog,
            &derived_model_id(),
            "balanced",
            &context_and_request_configuration(),
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("snapshot on the nvidia class");
        let launch = ResolvedHardwareRequirementsValue::single_device(
            "nvidia",
            Some(&HardwareRequirements {
                minimum_memory_bytes_per_device: 8_000_000_000,
                minimum_system_memory_bytes: 16_000_000_000,
            }),
        );

        assert_eq!(
            snapshot.hardware_support,
            Some(ResolvedHardwareSupport {
                hardware_class_id: "nvidia".to_owned(),
                selector: Some(Selector {
                    platform: None,
                    accelerators: vec!["nvidia".to_owned()],
                    minimum_nvidia_driver_major_version: 0,
                    ..Default::default()
                }),
                hardware_requirements: Some(HardwareRequirements {
                    minimum_memory_bytes_per_device: 8_000_000_000,
                    minimum_system_memory_bytes: 16_000_000_000,
                }),
            })
        );
        assert_eq!(
            snapshot.sizing,
            Some(ResolvedSizing {
                accelerator_memory_bytes: Some(100 + 3 * 4096),
                derived_engine_parameter_ids: vec![
                    "context-per-request".to_owned(),
                    "prompt-cache-memory-mib".to_owned(),
                ],
                host_memory_bytes: None,
                claim_while_running: false,
                engine_margin_bytes: None,
                whole_pool_claim: false,
                status: crate::model::engine::test_support::fitted(),
            })
        );
        assert_eq!(
            crate::model::engine::resolved_launch::ResolvedModelLaunch::from_local_snapshot(
                &snapshot
            )
            .expect("launch inputs")
            .hardware,
            launch
        );
        assert_eq!(
            launch.accelerator_requirements,
            [
                crate::model::engine::resolved_launch::ResolvedAcceleratorRequirementValue {
                    vendor: "nvidia".to_owned(),
                    minimum_count: 1,
                    minimum_memory_bytes_per_device: 8_000_000_000,
                }
            ]
        );
    }

    #[test]
    fn a_target_matching_no_supported_hardware_class_cannot_run_the_profile() {
        let catalog = hardware_class_catalog(FITTED_BINDING_SIZING);
        let unified_only =
            hardware_class_catalog_with_class("nvidia-unified", FITTED_BINDING_SIZING);
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );
        let resolve = |catalog: &Catalog| {
            resolve_local_launch(
                catalog,
                &derived_model_id(),
                "balanced",
                &context_and_request_configuration(),
                &target,
                &inventory,
                None,
            )
            .and_then(|resolution| {
                resolution.generate_missing_secrets(&crate::RandomSecretGenerator)
            })
            .and_then(|resolution| resolution.into_snapshot())
        };

        resolve(&catalog).expect("the nvidia class matches");
        let error =
            resolve(&unified_only).expect_err("a dedicated-memory target matches no unified class");

        assert!(matches!(
            error,
            ModelLaunchResolutionError::HardwareClassSelection { .. }
        ));
        assert_eq!(
            error.to_string(),
            "profile \"balanced\" of catalog model \"fixture-model\" cannot run on the target: no supported hardware class matches target platform linux/amd64 with nvidia accelerators and dedicated memory"
        );
    }

    #[test]
    fn target_independent_resolution_evaluates_every_supported_hardware_class_in_order() {
        let two_classes = hardware_class_catalog(
            r#"        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "sized"
          - bindingId: "second"
      - hardwareClassId: "apple"
        evidence:
          level: FITTED
          engineReleaseId: "fixture-engine"
          date: 2026-11-01
        bindingSizing:
          - bindingId: "sized"
          - bindingId: "second"
"#,
        );

        let per_class = estimate_local_values_per_class(
            &two_classes,
            &derived_model_id(),
            "balanced",
            &context_and_request_configuration(),
        )
        .expect("values per class")
        .into_iter()
        .map(|values| {
            (
                values
                    .selection
                    .hardware_support
                    .hardware_class
                    .hardware_class_id,
                values.derived_engine_parameter_values.values,
                values
                    .estimates
                    .into_iter()
                    .map(|estimate| (estimate.resource, estimate.value))
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();

        let expected = |class: &str| {
            (
                class.to_owned(),
                vec![filled_context_per_request(), prompt_cache_value(4096)],
                vec![(ACCELERATOR_MEMORY_RESOURCE.to_owned(), 100 + 3 * 4096)],
            )
        };
        assert_eq!(per_class, vec![expected("nvidia"), expected("apple")]);
    }

    #[test]
    fn only_sized_positive_metal_checkpoints_hold_the_running_estimate() {
        use dotcore_domain::Accelerator::{Apple, Nvidia};
        use dotcore_proto::dotcore::engine::v1::engine_model_configuration::Configuration;

        let sized = estimates_catalog(
            r#"        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + 1"
"#,
        );
        let unsized_catalog = unsized_catalog(false);
        for (catalog, accelerator, artifact, count, expected) in [
            (&sized, Some(Apple), "renamed", None, false),
            (&sized, Some(Apple), "renamed", Some(0), false),
            (&sized, Some(Apple), "renamed", Some(3), true),
            (&sized, Some(Nvidia), "metal", Some(3), false),
            (&sized, None, "metal", Some(3), false),
            (&unsized_catalog, Some(Apple), "renamed", Some(3), false),
        ] {
            let configuration = apply_profile_defaults(
                catalog,
                &derived_model_id(),
                "balanced",
                &LocalModelDeploymentConfiguration {
                    model_artifact_binding_id: "sized".to_owned(),
                    engine_parameter_values: Some(ParameterValues {
                        values: context_and_request_values(),
                    }),
                    memory_mode: memory_mode(MemoryMode::ByContext),
                    ..Default::default()
                },
            )
            .expect("defaults");
            let values =
                resolve_local_values(catalog, &derived_model_id(), "balanced", &configuration)
                    .expect("fixture");
            let mut expected_sizing = values.resolved_sizing();
            expected_sizing.claim_while_running = expected;
            let mut selection = values.selection;
            selection.engine_artifact.artifact_id = artifact.to_owned();
            selection.engine_target = accelerator.map(|accelerator| super::MatchedEngineTarget {
                platform: match accelerator {
                    Apple => ExecutionPlatform::darwin_arm64(),
                    Nvidia => ExecutionPlatform::linux_arm64(),
                },
                accelerator,
                minimum_nvidia_driver_major_version: 0,
            });
            let Some(Configuration::LlamaCpp(payload)) = selection
                .configuration
                .engine_configuration
                .as_mut()
                .and_then(|engine| engine.configuration.as_mut())
            else {
                panic!("llama.cpp fixture");
            };
            payload
                .fixed_settings
                .as_mut()
                .expect("fixed settings")
                .metal_context_checkpoints = count;
            let resolved =
                super::resolve_selected_values(catalog, "balanced", &configuration, selection)
                    .expect("checkpoint selection");
            assert_eq!(
                resolved.resolved_sizing(),
                expected_sizing,
                "{artifact} {count:?}"
            );
        }
    }

    #[test]
    fn resolved_sizing_retains_both_memory_estimates() {
        let sizing = resolved_sizing_for(
            r#"        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + 1"
        hostMemory:
          unit: bytes
          equation: "${baseBytes} * 2"
"#,
        );

        assert_eq!(
            sizing,
            ResolvedSizing {
                accelerator_memory_bytes: Some(101),
                derived_engine_parameter_ids: vec![
                    "context-per-request".to_owned(),
                    "prompt-cache-memory-mib".to_owned(),
                ],
                host_memory_bytes: Some(200),
                claim_while_running: false,
                engine_margin_bytes: None,
                whole_pool_claim: false,
                status: crate::model::engine::test_support::fitted(),
            }
        );
    }

    #[test]
    fn resolved_sizing_without_host_estimate_leaves_it_absent() {
        let sizing = resolved_sizing_for(
            r#"        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + 1"
"#,
        );

        assert_eq!(
            sizing,
            ResolvedSizing {
                accelerator_memory_bytes: Some(101),
                derived_engine_parameter_ids: vec![
                    "context-per-request".to_owned(),
                    "prompt-cache-memory-mib".to_owned(),
                ],
                host_memory_bytes: None,
                claim_while_running: false,
                engine_margin_bytes: None,
                whole_pool_claim: false,
                status: crate::model::engine::test_support::fitted(),
            }
        );
    }

    #[test]
    fn resolved_sizing_with_only_host_estimate_retains_host_value() {
        let sizing = resolved_sizing_for(
            r#"        hostMemory:
          unit: bytes
          equation: "${baseBytes} * 2"
"#,
        );

        assert_eq!(
            sizing,
            ResolvedSizing {
                accelerator_memory_bytes: None,
                derived_engine_parameter_ids: vec![
                    "context-per-request".to_owned(),
                    "prompt-cache-memory-mib".to_owned(),
                ],
                host_memory_bytes: Some(200),
                claim_while_running: false,
                engine_margin_bytes: None,
                whole_pool_claim: false,
                status: crate::model::engine::test_support::fitted(),
            }
        );
    }

    #[test]
    fn supplied_values_take_precedence_over_derivations() {
        let catalog = derived_sizing_catalog("4096");
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );

        let snapshot = resolve_local_launch(
            &catalog,
            &derived_model_id(),
            "balanced",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "sized".to_owned(),
                engine_parameter_values: Some(ParameterValues {
                    values: [prompt_cache_value(30_000)]
                        .into_iter()
                        .chain(context_and_request_values())
                        .collect(),
                }),
                ..Default::default()
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("supplied snapshot");

        assert_eq!(
            snapshot.engine_parameter_values,
            Some(ParameterValues {
                values: [prompt_cache_value(30_000)]
                    .into_iter()
                    .chain(context_and_request_values())
                    .chain([filled_context_per_request()])
                    .collect(),
            })
        );
        assert_eq!(
            snapshot.sizing,
            Some(ResolvedSizing {
                accelerator_memory_bytes: Some(100 + 3 * 30_000),
                derived_engine_parameter_ids: vec!["context-per-request".to_owned()],
                host_memory_bytes: None,
                claim_while_running: false,
                engine_margin_bytes: None,
                whole_pool_claim: false,
                status: crate::model::engine::test_support::fitted(),
            })
        );
    }

    #[test]
    fn derivation_failures_are_actionable() {
        for (derivation, expected) in [
            (
                "20000000",
                "derived engine parameter \"prompt-cache-memory-mib\" value 20000000 is outside its range 0..=65536; adjust the parameters it derives from or supply it explicitly",
            ),
            (
                "18446744073709551615 * 2",
                "Catalog sizing is unavailable for binding \"sized\" with options none: Catalog sizing arithmetic failed: sizing expression at byte 21: final result exceeds u64",
            ),
        ] {
            let error = resolve_local_values(
                &derived_sizing_catalog(derivation),
                &derived_model_id(),
                "balanced",
                &LocalModelDeploymentConfiguration {
                    model_artifact_binding_id: "sized".to_owned(),
                    engine_parameter_values: Some(ParameterValues {
                        values: context_and_request_values(),
                    }),
                    ..Default::default()
                },
            )
            .err()
            .expect("derivation must fail");

            assert_eq!(error.to_string(), expected, "{derivation}");
        }
    }

    #[test]
    fn omitted_engine_configuration_takes_the_profile_defaults_exactly() {
        let catalog = profile_defaults_catalog();
        let configuration = LocalModelDeploymentConfiguration {
            custom_argument_tokens: vec!["--verbose".to_owned()],
            ..Default::default()
        };

        let completed =
            apply_profile_defaults(&catalog, &derived_model_id(), "balanced", &configuration)
                .expect("profile defaults");
        let values = resolve_local_values(&catalog, &derived_model_id(), "balanced", &completed)
            .expect("default values");

        assert_eq!(
            completed,
            LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "sized".to_owned(),
                engine_parameter_values: Some(ParameterValues {
                    values: vec![prompt_cache_value(30_000), parallel_requests_value()],
                }),
                custom_argument_tokens: vec!["--verbose".to_owned()],
                option_overrides: Vec::new(),
                memory_mode: None,
                engine_release_id: String::new(),
            }
        );
        assert_eq!(
            values.engine_parameter_values,
            ParameterValues {
                values: [prompt_cache_value(30_000), parallel_requests_value()]
                    .into_iter()
                    .chain(default_context_values())
                    .collect(),
            }
        );
        assert_eq!(
            values.derived_engine_parameter_values,
            ParameterValues {
                values: default_context_values(),
            }
        );
    }

    #[test]
    fn capacity_comparison_omits_explicit_secret_parameter_values() {
        use dotcore_proto::dotcore::telemetry::record::v1::CapacityPolicy;

        use crate::{
            capacity::decision_inputs::ClaimInventory,
            model::engine::test_support::strata::{
                API_KEY_PARAMETER_ID, CATALOG_MODEL, catalog_engine_with_api_key, load_catalog,
            },
        };

        let catalog = load_catalog(&catalog_engine_with_api_key(), CATALOG_MODEL).expect("catalog");
        let model_id = CatalogModelId("fixture-strata-model".to_owned());
        let profile_id = "strata-q4";
        let secret = ParameterValue {
            parameter_id: API_KEY_PARAMETER_ID.to_owned(),
            value: Some(parameter_value::Value::String(
                "synthetic-fixture-api-key".to_owned(),
            )),
        };
        let configuration = apply_profile_defaults(
            &catalog,
            &model_id,
            profile_id,
            &LocalModelDeploymentConfiguration {
                engine_parameter_values: Some(ParameterValues {
                    values: vec![secret.clone()],
                }),
                ..Default::default()
            },
        )
        .expect("profile defaults");
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let resolution = resolve_local_launch(
            &catalog,
            &model_id,
            profile_id,
            &configuration,
            &target,
            &inventory,
            None,
        )
        .expect("validated launch");
        assert!(
            resolution
                .values
                .engine_parameter_values
                .values
                .contains(&secret)
        );
        let scenario = resolution
            .record_capacity_inputs(CapacityPolicy::Total, ClaimInventory::Unavailable)
            .scenario
            .expect("comparison settings");
        assert!(
            !scenario
                .engine_parameter_values
                .iter()
                .any(|value| value.parameter_id == API_KEY_PARAMETER_ID)
        );
    }

    #[test]
    fn supplied_values_overlay_the_profile_defaults_per_parameter() {
        let catalog = profile_defaults_catalog();
        let completed = |configuration: LocalModelDeploymentConfiguration| {
            apply_profile_defaults(&catalog, &derived_model_id(), "balanced", &configuration)
                .expect("supplied configuration")
        };

        let complete = LocalModelDeploymentConfiguration {
            model_artifact_binding_id: "second".to_owned(),
            engine_parameter_values: Some(ParameterValues {
                values: [prompt_cache_value(8)]
                    .into_iter()
                    .chain(context_and_request_values())
                    .collect(),
            }),
            ..Default::default()
        };
        assert_eq!(completed(complete.clone()), complete);

        let partial = completed(LocalModelDeploymentConfiguration {
            engine_parameter_values: Some(ParameterValues {
                values: vec![prompt_cache_value(8)],
            }),
            ..Default::default()
        });
        assert_eq!(
            partial,
            LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "sized".to_owned(),
                engine_parameter_values: Some(ParameterValues {
                    values: vec![prompt_cache_value(8), parallel_requests_value()],
                }),
                ..Default::default()
            }
        );
        assert_eq!(
            resolve_local_values(&catalog, &derived_model_id(), "balanced", &partial)
                .expect("overlaid values")
                .derived_engine_parameter_values,
            ParameterValues {
                values: default_context_values(),
            }
        );
    }

    #[test]
    fn a_profile_omitting_a_parameter_resolves_the_engine_default() {
        let catalog = shared_parameter_catalog("");
        let completed = apply_profile_defaults(
            &catalog,
            &derived_model_id(),
            "balanced",
            &LocalModelDeploymentConfiguration::default(),
        )
        .expect("engine defaults");

        assert_eq!(
            completed.engine_parameter_values,
            Some(unsigned_values(&[
                ("prompt-cache-memory-mib", 0),
                (PARALLEL_REQUESTS_PARAMETER_ID, 4),
            ]))
        );
        assert_eq!(
            resolve_local_values(&catalog, &derived_model_id(), "balanced", &completed)
                .expect("engine default values")
                .engine_parameter_values,
            unsigned_values(&[
                ("prompt-cache-memory-mib", 0),
                (PARALLEL_REQUESTS_PARAMETER_ID, 4),
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 8192),
                (TOTAL_CONTEXT_PARAMETER_ID, 32_768),
            ])
        );
    }

    #[test]
    fn a_parameter_the_configuration_excludes_gets_no_value_and_rejects_a_supplied_one() {
        let catalog = shared_parameter_catalog_with("", |model| {
            model
                .replace(
                    &format!(
                        "      values:\n{}",
                        dotcore_catalog::test_support::SIZING_ENGINE_CACHE_DEFAULT
                    ),
                    "      values: []\n",
                )
                .replace(
                    "    hardwareSupport:\n",
                    "    excludedEngineParameterIds: [\"prompt-cache-memory-mib\"]\n    hardwareSupport:\n",
                )
        });
        let completed = apply_profile_defaults(
            &catalog,
            &derived_model_id(),
            "balanced",
            &LocalModelDeploymentConfiguration::default(),
        )
        .expect("engine defaults");
        assert_eq!(
            resolve_local_values(&catalog, &derived_model_id(), "balanced", &completed)
                .expect("values without the excluded parameter")
                .engine_parameter_values,
            unsigned_values(&[
                (PARALLEL_REQUESTS_PARAMETER_ID, 4),
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 8192),
                (TOTAL_CONTEXT_PARAMETER_ID, 32_768),
            ])
        );

        let mut supplied = completed;
        supplied
            .engine_parameter_values
            .get_or_insert_default()
            .values
            .push(prompt_cache_value(512));
        let Err(error) = resolve_local_values(&catalog, &derived_model_id(), "balanced", &supplied)
        else {
            panic!("a value for an excluded parameter must reject");
        };
        let error = error.to_string();
        assert!(
            error.contains(
                "engine parameter \"prompt-cache-memory-mib\" is not a parameter of the configuration's engine release"
            ),
            "{error}"
        );
    }

    #[test]
    fn a_profile_with_two_configurations_resolves_the_one_matching_the_target() {
        let catalog = variant_catalog(|model| model);
        let configuration = context_and_request_configuration();
        let resolve = |platform: ExecutionPlatform, memory_architecture| {
            let (target, inventory) =
                crate::model::engine::test_support::execution_target_capabilities_with_memory(
                    platform,
                    memory_architecture,
                );
            resolve_local_values_on_target(
                &catalog,
                &derived_model_id(),
                "balanced",
                &configuration,
                &target,
                &inventory,
            )
        };
        for (platform, memory_architecture, expected) in [
            (
                ExecutionPlatform::linux_amd64(),
                MemoryArchitecture::Dedicated,
                ("local", "nvidia", "linux-amd64", 100 + 3 * 4096),
            ),
            (
                ExecutionPlatform::linux_arm64(),
                MemoryArchitecture::Unified,
                ("unified", "nvidia-unified", "linux-arm64", 200 + 3 * 4096),
            ),
            // Both configurations run every artifact of the release, so the most specific class
            // serves a unified target on amd64 too.
            (
                ExecutionPlatform::linux_amd64(),
                MemoryArchitecture::Unified,
                ("unified", "nvidia-unified", "linux-amd64", 200 + 3 * 4096),
            ),
        ] {
            let label = format!("{platform:?} {memory_architecture:?}");
            let resolved = resolve(platform, memory_architecture).expect(&label);
            let selection = &resolved.selection;
            assert_eq!(
                (
                    selection.configuration.configuration_id.as_str(),
                    selection
                        .hardware_support
                        .hardware_class
                        .hardware_class_id
                        .as_str(),
                    selection.engine_artifact.artifact_id.as_str(),
                    resolved
                        .estimate()
                        .accelerator_bytes
                        .expect("accelerator estimate"),
                ),
                expected,
                "{label}"
            );
        }

        // The release's arm64 artifact runs on unified memory only.
        let Err(error) = resolve(
            ExecutionPlatform::linux_arm64(),
            MemoryArchitecture::Dedicated,
        ) else {
            panic!("no artifact serves a dedicated arm64 target");
        };
        assert!(
            matches!(
                &error,
                ModelLaunchResolutionError::EngineArtifactSelection(
                    EngineArtifactSelectionError::NoMatch { .. }
                )
            ),
            "{error}"
        );

        let classes = estimate_local_values_per_class(
            &catalog,
            &derived_model_id(),
            "balanced",
            &configuration,
        )
        .expect("estimates per class");
        assert_eq!(
            classes
                .iter()
                .map(|values| (
                    values.selection.configuration.configuration_id.as_str(),
                    values
                        .selection
                        .hardware_support
                        .hardware_class
                        .hardware_class_id
                        .as_str(),
                    values
                        .estimate()
                        .accelerator_bytes
                        .expect("accelerator estimate"),
                ))
                .collect::<Vec<_>>(),
            [
                ("local", "nvidia", 100 + 3 * 4096),
                ("unified", "nvidia-unified", 200 + 3 * 4096),
            ]
        );
    }

    #[test]
    fn a_parameter_one_configuration_excludes_takes_its_default_only_where_carried() {
        let catalog = excluded_cache_variant_catalog();
        let configuration = apply_profile_defaults(
            &catalog,
            &derived_model_id(),
            "balanced",
            &context_and_request_configuration(),
        )
        .expect("profile defaults");
        assert_eq!(
            configuration.engine_parameter_values,
            Some(ParameterValues {
                values: context_and_request_values(),
            }),
            "the target-independent defaults leave the excluded parameter out"
        );

        for (platform, memory_architecture, expected) in [
            (
                ExecutionPlatform::linux_amd64(),
                MemoryArchitecture::Dedicated,
                ("local", Some(prompt_cache_value(512)), 100 + 3 * 512),
            ),
            (
                ExecutionPlatform::linux_arm64(),
                MemoryArchitecture::Unified,
                ("unified", None, 200),
            ),
        ] {
            let label = format!("{platform:?} {memory_architecture:?}");
            let (target, inventory) =
                crate::model::engine::test_support::execution_target_capabilities_with_memory(
                    platform,
                    memory_architecture,
                );
            let resolved = resolve_local_values_on_target(
                &catalog,
                &derived_model_id(),
                "balanced",
                &configuration,
                &target,
                &inventory,
            )
            .expect(&label);
            assert_eq!(
                (
                    resolved.selection.configuration.configuration_id.as_str(),
                    resolved
                        .engine_parameter_values
                        .values
                        .iter()
                        .find(|value| value.parameter_id == "prompt-cache-memory-mib")
                        .cloned(),
                    resolved
                        .estimate()
                        .accelerator_bytes
                        .expect("accelerator estimate"),
                ),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn a_binding_only_another_configuration_holds_names_both_reasons_on_the_target() {
        let catalog = variant_catalog(|model| {
            let unified = model
                .rfind("  - configurationId: \"unified\"")
                .expect("unified");
            let (local, unified) = model.split_at(unified);
            let unified = unified
                .replacen(
                    "      - bindingId: \"second\"\n        modelArtifactId: \"second-weights\"\n",
                    "",
                    1,
                )
                .replacen("          - bindingId: \"second\"\n", "", 1);
            format!("{local}{unified}")
        });
        // The release's arm64 artifact runs on unified memory only.
        let (target, inventory) =
            crate::model::engine::test_support::execution_target_capabilities_with_memory(
                ExecutionPlatform::linux_arm64(),
                MemoryArchitecture::Dedicated,
            );
        let configuration = LocalModelDeploymentConfiguration {
            model_artifact_binding_id: "second".to_owned(),
            ..context_and_request_configuration()
        };

        let Err(error) = resolve_local_values_on_target(
            &catalog,
            &derived_model_id(),
            "balanced",
            &configuration,
            &target,
            &inventory,
        ) else {
            panic!(
                "a binding only the nvidia configuration holds must not resolve on arm64 dedicated memory"
            );
        };
        assert_eq!(
            error.to_string(),
            "profile \"balanced\" of catalog model \"fixture-model\" cannot run binding \"second\" on the target: the configurations holding it have no engine artifact for the target (no approved engine artifact supports target platform linux/arm64 with nvidia accelerators in an artifact kind the target's runtime can realize), and the binding is not in the other configurations"
        );
    }

    #[test]
    fn a_supplied_value_wins_over_profile_and_engine_defaults() {
        let catalog = shared_parameter_catalog(
            "        - parameterId: \"parallel-requests\"\n          unsignedInteger: \"2\"\n",
        );
        let defaults = |configuration: &LocalModelDeploymentConfiguration| {
            apply_profile_defaults(&catalog, &derived_model_id(), "balanced", configuration)
                .expect("profile and engine defaults")
                .engine_parameter_values
        };

        assert_eq!(
            defaults(&LocalModelDeploymentConfiguration::default()),
            Some(unsigned_values(&[
                ("prompt-cache-memory-mib", 0),
                (PARALLEL_REQUESTS_PARAMETER_ID, 2),
            ]))
        );
        assert_eq!(
            defaults(&LocalModelDeploymentConfiguration {
                engine_parameter_values: Some(unsigned_values(&[
                    (PARALLEL_REQUESTS_PARAMETER_ID, 8),
                    (TOTAL_CONTEXT_PARAMETER_ID, 65_536),
                ])),
                ..Default::default()
            }),
            Some(unsigned_values(&[
                (PARALLEL_REQUESTS_PARAMETER_ID, 8),
                (TOTAL_CONTEXT_PARAMETER_ID, 65_536),
                ("prompt-cache-memory-mib", 0),
            ]))
        );
    }

    #[test]
    fn omitted_context_per_request_is_filled_from_the_maximum_and_the_total_context() {
        let catalog = shared_parameter_catalog("");
        let lowered = shared_parameter_catalog_with("", |model| {
            model.replacen(
                "  - configurationId: \"local\"\n",
                "  - configurationId: \"local\"\n    maximumContextTokens: 131072\n",
                1,
            )
        });
        let resolve = |catalog: &Catalog, total_context: u64| {
            let configuration = apply_profile_defaults(
                catalog,
                &derived_model_id(),
                "balanced",
                &LocalModelDeploymentConfiguration {
                    engine_parameter_values: Some(unsigned_values(&[(
                        TOTAL_CONTEXT_PARAMETER_ID,
                        total_context,
                    )])),
                    ..Default::default()
                },
            )
            .expect("defaults");
            let values =
                resolve_local_values(catalog, &derived_model_id(), "balanced", &configuration)
                    .expect("filled values");
            (
                values.derived_engine_parameter_values.clone(),
                values.resolved_sizing().derived_engine_parameter_ids,
            )
        };
        let filled = |context_per_request: u64| {
            (
                unsigned_values(&[(CONTEXT_PER_REQUEST_PARAMETER_ID, context_per_request)]),
                vec![CONTEXT_PER_REQUEST_PARAMETER_ID.to_owned()],
            )
        };

        assert_eq!(resolve(&catalog, 65_536), filled(65_536));
        assert_eq!(resolve(&catalog, 1_048_576), filled(262_144));
        assert_eq!(resolve(&lowered, 1_048_576), filled(131_072));
        assert_eq!(resolve(&lowered, 65_536), filled(65_536));
    }

    #[test]
    fn a_total_context_left_out_follows_the_context_per_request_times_the_parallel_requests() {
        let catalog = shared_parameter_catalog("");
        let resolve = |values: &[(&str, u64)]| {
            let configuration = apply_profile_defaults(
                &catalog,
                &derived_model_id(),
                "balanced",
                &LocalModelDeploymentConfiguration {
                    engine_parameter_values: Some(unsigned_values(values)),
                    ..Default::default()
                },
            )
            .expect("defaults");
            resolve_local_values(&catalog, &derived_model_id(), "balanced", &configuration)
                .expect("derived values")
                .derived_engine_parameter_values
        };

        assert_eq!(
            resolve(&[
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 16_384),
                (PARALLEL_REQUESTS_PARAMETER_ID, 3),
            ]),
            unsigned_values(&[(TOTAL_CONTEXT_PARAMETER_ID, 49_152)])
        );
        assert_eq!(
            resolve(&[(CONTEXT_PER_REQUEST_PARAMETER_ID, 16_384)]),
            unsigned_values(&[(TOTAL_CONTEXT_PARAMETER_ID, 65_536)])
        );
        // A supplied total context stays as given, even below the product.
        assert_eq!(
            resolve(&[
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 16_384),
                (TOTAL_CONTEXT_PARAMETER_ID, 20_000),
            ]),
            ParameterValues::default()
        );
    }

    #[test]
    fn without_either_context_value_the_context_per_request_starts_at_the_engine_default_capped_by_the_maximum()
     {
        let lowered = shared_parameter_catalog_with("", |model| {
            model.replacen(
                "  - configurationId: \"local\"\n",
                "  - configurationId: \"local\"\n    maximumContextTokens: 4096\n",
                1,
            )
        });
        let derived = |catalog: &Catalog| {
            let configuration = apply_profile_defaults(
                catalog,
                &derived_model_id(),
                "balanced",
                &LocalModelDeploymentConfiguration::default(),
            )
            .expect("defaults");
            resolve_local_values(catalog, &derived_model_id(), "balanced", &configuration)
                .expect("default values")
                .derived_engine_parameter_values
        };

        assert_eq!(
            derived(&shared_parameter_catalog("")),
            ParameterValues {
                values: default_context_values(),
            }
        );
        assert_eq!(
            derived(&lowered),
            unsigned_values(&[
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 4096),
                (TOTAL_CONTEXT_PARAMETER_ID, 16_384),
            ])
        );
    }

    #[test]
    fn single_micro_batch_total_context_is_derived_within_the_configuration_maximum_and_may_be_set_above_it()
     {
        let resolved = |catalog: &Catalog| {
            let defaults = apply_profile_defaults(
                catalog,
                &derived_model_id(),
                "balanced",
                &LocalModelDeploymentConfiguration::default(),
            )
            .expect("engine defaults");
            resolve_local_values(catalog, &derived_model_id(), "balanced", &defaults)
                .expect("default values")
                .engine_parameter_values
        };

        // Four parallel requests at the default context per request would need twice the maximum.
        let catalog = single_micro_batch_catalog(true, 16_384, "");
        assert_eq!(
            resolved(&catalog),
            unsigned_values(&[
                ("prompt-cache-memory-mib", 0),
                (PARALLEL_REQUESTS_PARAMETER_ID, 4),
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 8192),
                (TOTAL_CONTEXT_PARAMETER_ID, 16_384),
            ])
        );
        // A maximum below the engine default and one parallel request, as a decision model runs.
        assert_eq!(
            resolved(&single_micro_batch_catalog(
                true,
                4096,
                "        - parameterId: \"parallel-requests\"\n          unsignedInteger: \"1\"\n",
            )),
            unsigned_values(&[
                ("prompt-cache-memory-mib", 0),
                (PARALLEL_REQUESTS_PARAMETER_ID, 1),
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 4096),
                (TOTAL_CONTEXT_PARAMETER_ID, 4096),
            ])
        );
        assert_eq!(
            resolve_total_context(&catalog, 16_384).expect("the maximum"),
            16_384
        );
        // Above the maximum the engine can't use more, but the excess only costs memory, so it
        // launches; the capacity component answers it as the total context's bound.
        assert_eq!(
            resolve_total_context(&catalog, 16_385).expect("above the maximum"),
            16_385
        );
    }

    #[test]
    fn without_a_single_micro_batch_the_total_context_follows_the_parallel_requests_and_the_release_range_applies()
     {
        let catalog = single_micro_batch_catalog(false, 16_384, "");
        let defaults = apply_profile_defaults(
            &catalog,
            &derived_model_id(),
            "balanced",
            &LocalModelDeploymentConfiguration::default(),
        )
        .expect("engine defaults");

        assert_eq!(
            resolve_local_values(&catalog, &derived_model_id(), "balanced", &defaults)
                .expect("default values")
                .derived_engine_parameter_values,
            ParameterValues {
                values: default_context_values(),
            }
        );
        for total_context in [16_384, 16_385] {
            assert_eq!(
                resolve_total_context(&catalog, total_context).expect("accepted total context"),
                total_context
            );
        }
    }
    #[test]
    fn supplied_binding_with_omitted_parameters_takes_the_profile_parameter_defaults() {
        let catalog = profile_defaults_catalog();
        let completed = apply_profile_defaults(
            &catalog,
            &derived_model_id(),
            "balanced",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "second".to_owned(),
                ..Default::default()
            },
        )
        .expect("profile parameter defaults");
        let values = resolve_local_values(&catalog, &derived_model_id(), "balanced", &completed)
            .expect("non-default binding values");
        assert_eq!(values.selection.binding.binding_id, "second");
        assert_eq!(
            values.engine_parameter_values,
            ParameterValues {
                values: [prompt_cache_value(30_000), parallel_requests_value()]
                    .into_iter()
                    .chain(default_context_values())
                    .collect(),
            }
        );

        let unsupported = apply_profile_defaults(
            &catalog,
            &derived_model_id(),
            "balanced",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "other".to_owned(),
                ..Default::default()
            },
        )
        .expect("profile parameter defaults");
        let error = resolve_local_values(&catalog, &derived_model_id(), "balanced", &unsupported)
            .err()
            .expect("unsupported binding");
        assert_eq!(
            error.to_string(),
            "could not resolve catalog model: Invalid catalog: selected model artifact binding is not supported by any profile configuration"
        );
    }

    #[test]
    fn omitted_engine_configuration_of_a_missing_profile_is_actionable() {
        let error = apply_profile_defaults(
            &profile_defaults_catalog(),
            &derived_model_id(),
            "missing",
            &LocalModelDeploymentConfiguration::default(),
        )
        .expect_err("missing profile");
        assert_eq!(
            error.to_string(),
            "Catalog model \"fixture-model\" profile \"missing\" declares no defaults for the omitted engine configuration; supply the model artifact binding and engine parameter values"
        );
    }

    #[test]
    fn request_false_overrides_profile_true_without_vision_effects() {
        let catalog = development_catalog();
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );
        let snapshot = resolve_local_launch(
            &catalog,
            &CatalogModelId("fixture-vision-model".to_owned()),
            "fixture-profile",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "fixture-artifact".to_owned(),
                engine_parameter_values: Some(ParameterValues {
                    values: [prompt_cache_value(30_000)]
                        .into_iter()
                        .chain(context_and_request_values())
                        .collect(),
                }),
                custom_argument_tokens: Vec::new(),
                option_overrides: vec![ModelOptionValues {
                    option_id: "vision".to_owned(),
                    values: vec![ModelOptionParameterValue {
                        parameter_id: "enabled".to_owned(),
                        value: Some(model_option_parameter_value::Value::Boolean(false)),
                    }],
                }],
                memory_mode: None,
                engine_release_id: String::new(),
            },
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("disabled vision snapshot");

        assert_eq!(
            snapshot
                .auxiliary_artifacts
                .iter()
                .map(|artifact| artifact.auxiliary_artifact_id.as_str())
                .collect::<Vec<_>>(),
            ["mtp-draft"]
        );
        assert_eq!(
            snapshot
                .input_capabilities
                .as_ref()
                .expect("input capabilities")
                .supported_modalities,
            [dotcore_proto::dotcore::catalog::v1::ModelInputModality::Text as i32]
        );
        assert_eq!(
            llama_state(&snapshot)
                .option_realizations
                .iter()
                .map(|realization| realization.option_id.as_str())
                .collect::<Vec<_>>(),
            ["vision", "mtp"]
        );
        assert!(
            !snapshot
                .desired_launch_plan
                .as_ref()
                .expect("portable plan")
                .arguments
                .iter()
                .any(|argument| matches!(
                    argument.value.as_ref(),
                    Some(LaunchArgumentValue::Literal(value)) if value == "--mmproj"
                ))
        );
    }

    fn llama_state(
        snapshot: &dotcore_proto::dotcore::model::v1::ResolvedLocalModelDeploymentSnapshot,
    ) -> &LlamaCppResolvedModelState {
        match snapshot
            .resolved_engine_state
            .as_ref()
            .and_then(|state| state.state.as_ref())
            .expect("resolved llama.cpp state")
        {
            State::LlamaCpp(state) => state,
            _ => {
                panic!("resolved llama.cpp state")
            }
        }
    }

    #[test]
    fn digest_pinned_engine_retains_its_canonical_digest_reference_as_launch_identity() {
        let catalog = fixture_catalog(&fixture_catalog_root());
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );

        let snapshot = resolve_local_launch(
            &catalog,
            &CatalogModelId("fixture-model".to_owned()),
            "fixture-profile",
            &crate::test_support::local_model_configuration(),
            &target,
            &inventory,
            None,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
        .expect("digest-pinned snapshot");

        let engine = snapshot.engine_artifact.expect("engine artifact");
        assert_eq!(
            engine.preparation_policy,
            dotcore_proto::dotcore::deployment::v1::ArtifactPreparationPolicy::ImmutableRemote
                as i32
        );
        assert_eq!(
            engine.launch_identity,
            "registry.dotcore.test/fixture@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
    }

    #[test]
    fn the_resolved_engine_artifact_retains_the_release_storage_bindings_exactly() {
        let snapshot =
            resolve_fixture(&engine_storage_catalog(), None).expect("engine storage snapshot");

        assert_eq!(
            snapshot
                .engine_artifact
                .expect("engine artifact")
                .storage_bindings,
            [
                StorageBinding {
                    binding_name: "compile-cache".to_owned(),
                    display_name: String::new(),
                    description: String::new(),
                    mount_path: "/cache".to_owned(),
                    kind: StorageKind::Cache as i32,
                    placements: vec![StoragePlacement::EngineArtifact as i32],
                    environment: vec![
                        StorageEnvironmentVariable {
                            name: "CACHE_HOME".to_owned(),
                            relative_path: "home".to_owned(),
                        },
                        StorageEnvironmentVariable {
                            name: "CACHE_ROOT".to_owned(),
                            relative_path: String::new(),
                        },
                    ],
                },
                StorageBinding {
                    binding_name: "scratch".to_owned(),
                    display_name: String::new(),
                    description: String::new(),
                    mount_path: "/scratch".to_owned(),
                    kind: StorageKind::Cache as i32,
                    placements: vec![StoragePlacement::Deployment as i32],
                    environment: Vec::new(),
                },
            ]
        );
    }

    #[test]
    fn tag_only_engine_selection_names_its_reference_and_digest_selection_does_not_need_an_identity()
     {
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );
        let select = |catalog: &Catalog| {
            select_engine_artifact(
                catalog,
                &CatalogModelId("fixture-model".to_owned()),
                "fixture-profile",
                &crate::test_support::local_model_configuration(),
                &target,
                &inventory,
            )
            .expect("engine artifact selection")
        };

        assert_eq!(
            select(&crate::test_support::tag_only_engine_catalog()),
            EngineArtifactSelection::OciImage {
                reference: TAG_ONLY_ENGINE_REFERENCE.to_owned(),
                tag_only: true,
            }
        );
        assert_eq!(
            select(&fixture_catalog(&fixture_catalog_root())),
            EngineArtifactSelection::OciImage {
                reference: ENGINE_DIGEST_REFERENCE.to_owned(),
                tag_only: false,
            }
        );
    }

    #[test]
    fn tag_only_engine_with_a_resolved_image_id_retains_it_as_a_local_development_identity() {
        let snapshot = resolve_fixture(
            &crate::test_support::tag_only_engine_catalog(),
            Some(&EngineLaunchIdentity {
                reference: TAG_ONLY_ENGINE_REFERENCE.to_owned(),
                image_id: ENGINE_IMAGE_ID.to_owned(),
            }),
        )
        .expect("pinned tag-only snapshot");

        let engine = snapshot.engine_artifact.expect("engine artifact");
        assert_eq!(
            engine.preparation_policy(),
            ArtifactPreparationPolicy::LocalDevelopment
        );
        assert_eq!(engine.launch_identity, ENGINE_IMAGE_ID);
        assert_eq!(
            engine
                .artifact
                .as_ref()
                .and_then(dotcore_domain::oci::engine_artifact_reference)
                .and_then(|reference| reference.tag.clone()),
            Some("dev".to_owned())
        );
    }

    #[test]
    fn tag_only_engine_without_an_identity_is_left_for_the_hosting_node() {
        let local = resolve_fixture(&crate::test_support::tag_only_engine_catalog(), None)
            .expect("tag-only engine left for its node");

        let engine = local.engine_artifact.clone().expect("engine artifact");
        assert_eq!(
            engine.preparation_policy,
            ArtifactPreparationPolicy::LocalDevelopment as i32
        );
        assert_eq!(engine.launch_identity, "");
        assert!(crate::model::engine::resolved_launch::validate_local_snapshot(&local).is_err());
    }

    #[test]
    fn identity_resolved_for_another_reference_is_rejected() {
        let error = resolve_fixture(
            &crate::test_support::tag_only_engine_catalog(),
            Some(&EngineLaunchIdentity {
                reference: "registry.dotcore.test/other:dev".to_owned(),
                image_id: ENGINE_IMAGE_ID.to_owned(),
            }),
        )
        .expect_err("identity resolved for another selection");

        assert!(matches!(
            &error,
            ModelLaunchResolutionError::EngineImageIdentityMismatch {
                reference,
                resolved_reference,
            } if reference == TAG_ONLY_ENGINE_REFERENCE
                && resolved_reference == "registry.dotcore.test/other:dev"
        ));
    }

    #[test]
    fn digest_pinned_engine_rejects_a_resolved_local_identity() {
        let error = resolve_fixture(
            &fixture_catalog(&fixture_catalog_root()),
            Some(&EngineLaunchIdentity {
                reference: ENGINE_DIGEST_REFERENCE.to_owned(),
                image_id: ENGINE_IMAGE_ID.to_owned(),
            }),
        )
        .expect_err("digest-pinned engine with a local identity");

        assert!(matches!(
            &error,
            ModelLaunchResolutionError::EngineIdentityUnexpected { reference }
                if reference == ENGINE_DIGEST_REFERENCE
        ));
    }

    #[test]
    fn malformed_resolved_image_id_is_rejected_by_snapshot_validation() {
        let error = resolve_fixture(
            &crate::test_support::tag_only_engine_catalog(),
            Some(&EngineLaunchIdentity {
                reference: TAG_ONLY_ENGINE_REFERENCE.to_owned(),
                image_id: TAG_ONLY_ENGINE_REFERENCE.to_owned(),
            }),
        )
        .expect_err("tag retained as identity");

        let ModelLaunchResolutionError::CatalogResolution(source) = &error else {
            panic!("expected snapshot validation failure, got {error:?}");
        };
        let root_cause = std::iter::successors(Some(source as &dyn std::error::Error), |error| {
            error.source()
        })
        .last()
        .expect("error chain");
        assert_eq!(
            root_cause.to_string(),
            "local-development launch identity is not a SHA-256 image ID"
        );
    }

    #[test]
    fn locked_nix_engine_retains_its_catalog_store_paths_for_the_hosting_node() {
        let mut artifact = nix_artifact(&nix::locked_flake());
        let Some(EngineArtifactKind::Nix(source)) = artifact.kind.as_mut() else {
            panic!("Nix artifact");
        };
        source.store_paths = vec![NixSystemStorePath {
            system: "aarch64-darwin".to_owned(),
            store_path: nix::STORE_PATH.to_owned(),
        }];

        let (policy, launch_identity, retained) =
            engine_launch_identity(artifact.clone(), None).expect("locked launch");

        assert_eq!(policy, ArtifactPreparationPolicy::ImmutableRemote);
        assert_eq!(launch_identity, "");
        assert_eq!(retained, artifact);
    }

    #[test]
    fn development_source_nix_engine_leaves_its_launch_identity_for_the_hosting_node() {
        let (policy, launch_identity, retained) =
            engine_launch_identity(nix_artifact("self"), None).expect("development-source launch");

        assert_eq!(policy, ArtifactPreparationPolicy::DevelopmentSource);
        assert_eq!(launch_identity, "");
        assert_eq!(
            retained.kind,
            Some(EngineArtifactKind::Nix(NixArtifact {
                flake: "self".to_owned(),
                package: Some("engines.llama-cpp.native".to_owned()),
                provides: Some(
                    dotcore_proto::dotcore::catalog::v1::nix_artifact::Provides::Executable(
                        "llama-server".to_owned()
                    )
                ),
                store_paths: Vec::new(),
            }))
        );
    }

    #[test]
    fn docker_delivered_nix_engines_leave_their_store_path_to_the_hosting_node() {
        let docker_image = |flake: &str| {
            let mut artifact = nix_artifact(flake);
            let Some(EngineArtifactKind::Nix(nix)) = artifact.kind.as_mut() else {
                unreachable!("Nix fixture artifact");
            };
            nix.package = Some("engines.llama-cpp.docker".to_owned());
            nix.provides = Some(
                dotcore_proto::dotcore::catalog::v1::nix_artifact::Provides::DockerImage(
                    dotcore_proto::dotcore::catalog::v1::NixDockerImage {},
                ),
            );
            nix.store_paths = if flake == "self" {
                Vec::new()
            } else {
                ["x86_64-linux", "aarch64-linux", "aarch64-darwin"]
                    .map(
                        |system| dotcore_proto::dotcore::catalog::v1::NixSystemStorePath {
                            system: system.to_owned(),
                            store_path: nix::DOCKER_IMAGE_STORE_PATH.to_owned(),
                        },
                    )
                    .to_vec()
            };
            artifact
        };

        let locked = docker_image(&nix::locked_flake());
        assert_eq!(
            engine_launch_identity(locked.clone(), None).expect("locked launch"),
            (
                ArtifactPreparationPolicy::ImmutableRemote,
                String::new(),
                locked
            )
        );
        let development = docker_image("self");
        assert_eq!(
            engine_launch_identity(development.clone(), None).expect("development-source launch"),
            (
                ArtifactPreparationPolicy::DevelopmentSource,
                String::new(),
                development
            )
        );
    }

    #[test]
    fn nix_engine_identity_rejections_are_typed() {
        let image = EngineLaunchIdentity {
            reference: "self".to_owned(),
            image_id: format!("sha256:{}", "a".repeat(64)),
        };

        for flake in ["self".to_owned(), nix::locked_flake()] {
            assert!(matches!(
                engine_launch_identity(
                    nix_artifact(&flake),
                    Some(&image),
                ),
                Err(ModelLaunchResolutionError::EngineIdentityUnexpected { reference })
                    if reference == flake
            ));
        }
    }

    #[tokio::test]
    async fn facade_launch_identity_leaves_nix_engine_artifacts_to_be_pinned_after_resolution() {
        let cache_root = tempfile::tempdir().expect("cache root");
        let manager = dotcore_artifact::ArtifactManager::new(cache_root.path().to_path_buf(), None)
            .expect("manager")
            .with_nix_sources(dotcore_artifact::NixSources::new(
                dotcore_domain::nix::DotcoreSources {
                    development: Some("git+file:///src/dotcore".to_owned()),
                    packaged: None,
                },
            ));

        let identity = EngineArtifactSelection::Nix(super::NixEngineSelection {
            flake: "self".to_owned(),
            package: "engines.llama-cpp.native".to_owned(),
        })
        .resolve_launch_identity(&manager)
        .await
        .expect("Nix engine artifact");

        assert_eq!(identity, None);
    }

    #[test]
    fn targets_whose_device_count_differs_from_the_launch_are_rejected() {
        let catalog = fixture_catalog(&fixture_catalog_root());
        let (mut target, inventory) =
            crate::model::engine::test_support::execution_target_capabilities(
                dotcore_domain::ExecutionPlatform::linux_amd64(),
            );
        let resolve = |target: &dotcore_proto::dotcore::site::v1::ExecutionTarget| {
            resolve_local_launch(
                &catalog,
                &CatalogModelId("fixture-model".to_owned()),
                "fixture-profile",
                &crate::test_support::local_model_configuration(),
                target,
                &inventory,
                None,
            )
            .and_then(|resolution| {
                resolution.generate_missing_secrets(&crate::RandomSecretGenerator)
            })
            .and_then(|resolution| resolution.into_snapshot())
        };

        for (devices, device_count) in [(vec!["0", "1"], 2), (Vec::new(), 0)] {
            target.accelerator_device_ids = devices.iter().map(ToString::to_string).collect();
            let error = resolve(&target).expect_err("mismatched device count");
            assert!(matches!(
                &error,
                ModelLaunchResolutionError::AcceleratorDeviceCountMismatch {
                    execution_target_id,
                    device_count: actual,
                    required: 1,
                } if execution_target_id == "fixture-target" && *actual == device_count
            ));
            assert_eq!(
                error.to_string(),
                format!(
                    "execution target \"fixture-target\" has {device_count} accelerator devices, but the profile's launch uses 1"
                )
            );
        }

        target.accelerator_device_ids = vec!["0".to_owned()];
        resolve(&target).expect("one-device target");
    }

    #[test]
    fn the_launch_device_count_comes_from_the_synthesized_requirements_for_every_runtime() {
        let single_device = ResolvedHardwareRequirementsValue::single_device("nvidia", None);
        let mut two_devices = single_device.clone();
        two_devices.accelerator_requirements[0].minimum_count = 2;
        let docker = |devices: &[&str]| dotcore_proto::dotcore::site::v1::ExecutionTarget {
            execution_target_id: "target".to_owned(),
            accelerator_device_ids: devices.iter().map(ToString::to_string).collect(),
            runtime_binding: Some(execution_target::RuntimeBinding::ModelRuntime(
                ModelRuntimeBinding {
                    adapter: Some(model_runtime_binding::Adapter::DockerRuntime(
                        Default::default(),
                    )),
                },
            )),
            ..Default::default()
        };
        let simulated = |devices: &[&str]| dotcore_proto::dotcore::site::v1::ExecutionTarget {
            runtime_binding: Some(execution_target::RuntimeBinding::ModelRuntime(
                ModelRuntimeBinding {
                    adapter: Some(model_runtime_binding::Adapter::SimulatedRuntime(
                        Default::default(),
                    )),
                },
            )),
            ..docker(devices)
        };

        validate_target_accelerator_devices(&docker(&["0"]), &single_device)
            .expect("one-device target for a hardware class launch");
        assert!(matches!(
            validate_target_accelerator_devices(&docker(&["0", "1"]), &single_device),
            Err(ModelLaunchResolutionError::AcceleratorDeviceCountMismatch {
                device_count: 2,
                required: 1,
                ..
            })
        ));
        validate_target_accelerator_devices(&docker(&["0", "1"]), &two_devices)
            .expect("pair target for a two-device launch");

        // A simulated target names its declared machine's GPUs and passes the same check.
        validate_target_accelerator_devices(&simulated(&["GPU-0"]), &single_device)
            .expect("simulated target on one declared GPU");
        assert!(matches!(
            validate_target_accelerator_devices(&simulated(&[]), &single_device),
            Err(ModelLaunchResolutionError::AcceleratorDeviceCountMismatch {
                device_count: 0,
                required: 1,
                ..
            })
        ));
    }

    /// Nix artifact with one darwin/arm64 Apple selector.
    fn nix_artifact(flake: &str) -> EngineArtifact {
        nix::engine_artifact("metal", flake, "darwin", "arm64", "apple")
    }

    fn resolve_fixture(
        catalog: &Catalog,
        engine_identity: Option<&EngineLaunchIdentity>,
    ) -> Result<ResolvedLocalModelDeploymentSnapshot, ModelLaunchResolutionError> {
        let (target, inventory) = crate::model::engine::test_support::execution_target_capabilities(
            dotcore_domain::ExecutionPlatform::linux_amd64(),
        );
        resolve_local_launch(
            catalog,
            &CatalogModelId("fixture-model".to_owned()),
            "fixture-profile",
            &crate::test_support::local_model_configuration(),
            &target,
            &inventory,
            engine_identity,
        )
        .and_then(|resolution| resolution.generate_missing_secrets(&crate::RandomSecretGenerator))
        .and_then(|resolution| resolution.into_snapshot())
    }

    const ENGINE_DIGEST_REFERENCE: &str = "registry.dotcore.test/fixture@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const ENGINE_IMAGE_ID: &str =
        "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    #[test]
    fn full_gpu_claims_the_whole_pool_and_leaves_the_context_to_the_engine_on_every_target() {
        let catalog = unsized_catalog(false);
        let resolve = |memory: &FixtureMemory| {
            resolve_unsized(&catalog, memory, memory_mode(MemoryMode::FullGpu), &[])
                .expect("full GPU values")
        };
        // No context value is supplied or derived: the engine sizes the context.
        let values = unsigned_values(&[(PROMPT_CACHE, 512), (PARALLEL_REQUESTS_PARAMETER_ID, 4)]);

        for (memory, accelerator_bytes, host_bytes, margin_bytes) in [
            // One idle GPU: its free memory less the device headroom.
            (
                FixtureMemory::Dedicated(vec![32 * GIB]),
                32 * GIB - 32 * GIB / 100,
                Some(512 * MIB),
                None,
            ),
            // Two GPUs: the smaller one's room on each, since an estimate splits evenly.
            (
                FixtureMemory::Dedicated(vec![24 * GIB, 16 * GIB]),
                2 * (16 * GIB - 16 * GIB / 100),
                Some(512 * MIB),
                None,
            ),
            // Unified: the host memory free now less the host reserve, an eighth of a small host,
            // which the engine leaves free; the claim already covers the host.
            (
                FixtureMemory::Unified {
                    total: 64 * GIB,
                    available: Some(40 * GIB),
                },
                40 * GIB - 8 * GIB,
                None,
                Some(8 * GIB),
            ),
        ] {
            let resolved = resolve(&memory);

            assert_eq!(resolved.engine_parameter_values, values, "{memory:?}");
            assert_eq!(
                resolved.derived_engine_parameter_values,
                ParameterValues::default(),
                "{memory:?}"
            );
            assert_eq!(resolved.memory.mode, MemoryMode::FullGpu, "{memory:?}");
            assert_eq!(
                resolved.resolved_sizing(),
                ResolvedSizing {
                    accelerator_memory_bytes: Some(accelerator_bytes),
                    derived_engine_parameter_ids: Vec::new(),
                    host_memory_bytes: host_bytes,
                    claim_while_running: true,
                    engine_margin_bytes: margin_bytes,
                    whole_pool_claim: true,
                    status: crate::model::engine::test_support::not_sized(),
                },
                "{memory:?}"
            );
        }
    }

    #[test]
    fn full_gpu_keeps_a_supplied_context_per_request_without_a_total() {
        let catalog = unsized_catalog(false);

        let resolved = resolve_unsized(
            &catalog,
            &FixtureMemory::Dedicated(vec![32 * GIB]),
            memory_mode(MemoryMode::FullGpu),
            &[(CONTEXT_PER_REQUEST_PARAMETER_ID, 16_384)],
        )
        .expect("full GPU values");

        assert_eq!(
            resolved.engine_parameter_values,
            unsigned_values(&[
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 16_384),
                (PROMPT_CACHE, 512),
                (PARALLEL_REQUESTS_PARAMETER_ID, 4),
            ])
        );
        assert_eq!(
            resolved.derived_engine_parameter_values,
            ParameterValues::default()
        );
    }

    #[test]
    fn an_empty_context_per_request_stays_empty_through_the_defaults_both_callers_merge() {
        let catalog = unsized_catalog(false);
        let model_id = CatalogModelId("fixture-model".to_owned());
        // The server's create path and the developer tool both merge these defaults.
        let completed = apply_profile_defaults(
            &catalog,
            &model_id,
            "balanced",
            &LocalModelDeploymentConfiguration {
                memory_mode: memory_mode(MemoryMode::FullGpu),
                ..Default::default()
            },
        )
        .expect("profile defaults");
        assert_eq!(
            completed.engine_parameter_values,
            Some(unsigned_values(&[
                (PROMPT_CACHE, 512),
                (PARALLEL_REQUESTS_PARAMETER_ID, 4),
            ]))
        );

        let (target, inventory) = fixture_memory_target(&FixtureMemory::Dedicated(vec![32 * GIB]));
        let resolved = resolve_local_values_on_target(
            &catalog, &model_id, "balanced", &completed, &target, &inventory,
        )
        .expect("full GPU values");
        assert!(
            !resolved
                .engine_parameter_values
                .values
                .iter()
                .any(|value| value.parameter_id == CONTEXT_PER_REQUEST_PARAMETER_ID),
            "{:?}",
            resolved.engine_parameter_values
        );
    }

    #[test]
    fn full_gpu_rejects_a_total_context_and_parameters_the_engine_sizes_itself() {
        let dedicated = FixtureMemory::Dedicated(vec![32 * GIB]);
        let message = |catalog: &Catalog, values: &[(&str, u64)]| {
            resolve_unsized(
                catalog,
                &dedicated,
                memory_mode(MemoryMode::FullGpu),
                values,
            )
            .err()
            .map(|error| error.to_string())
        };

        assert_eq!(
            message(&unsized_catalog(false), &[(TOTAL_CONTEXT_PARAMETER_ID, 32_768)]),
            Some(
                "invalid engine parameter values: engine parameter \"total-context\" can't be set in full GPU mode, where the engine sizes its own context"
                    .to_owned()
            )
        );
        let engine_sized = unsized_catalog(true);
        assert_eq!(
            message(&engine_sized, &[(PROMPT_CACHE, 512)]),
            Some(
                "invalid engine parameter values: engine parameter \"prompt-cache-memory-mib\" can't be set in full GPU mode, which leaves it unset"
                    .to_owned()
            )
        );

        // Left out, the engine-sized parameter stays unset, and has no host memory to estimate.
        let resolved = resolve_unsized(
            &engine_sized,
            &dedicated,
            memory_mode(MemoryMode::FullGpu),
            &[],
        )
        .expect("full GPU values");
        assert_eq!(
            resolved.engine_parameter_values,
            unsigned_values(&[(PARALLEL_REQUESTS_PARAMETER_ID, 4)])
        );
        assert_eq!(resolved.resolved_sizing().host_memory_bytes, None);
    }

    #[test]
    fn by_context_without_sizing_derives_its_context_and_claims_the_whole_pool_until_measured() {
        let catalog = unsized_catalog(false);
        let resolve = |memory: &FixtureMemory| {
            resolve_unsized(&catalog, memory, memory_mode(MemoryMode::ByContext), &[])
                .expect("by-context values")
        };

        let resolved = resolve(&FixtureMemory::Dedicated(vec![32 * GIB]));
        assert_eq!(
            resolved.derived_engine_parameter_values,
            unsigned_values(&[
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 8192),
                (TOTAL_CONTEXT_PARAMETER_ID, 32_768),
            ])
        );
        assert_eq!(
            resolved.resolved_sizing(),
            ResolvedSizing {
                accelerator_memory_bytes: Some(32 * GIB - 32 * GIB / 100),
                derived_engine_parameter_ids: vec![
                    CONTEXT_PER_REQUEST_PARAMETER_ID.to_owned(),
                    TOTAL_CONTEXT_PARAMETER_ID.to_owned(),
                ],
                host_memory_bytes: Some(512 * MIB),
                claim_while_running: false,
                engine_margin_bytes: None,
                whole_pool_claim: true,
                status: crate::model::engine::test_support::not_sized(),
            }
        );

        // Without a reading of the pool, by context runs with no accelerator estimate.
        let unknown = resolve(&FixtureMemory::Unified {
            total: 64 * GIB,
            available: None,
        });
        assert_eq!(
            {
                let sizing = unknown.resolved_sizing();
                (sizing.accelerator_memory_bytes, sizing.whole_pool_claim)
            },
            (None, false)
        );
    }

    #[test]
    fn full_gpu_on_a_pool_whose_free_memory_is_unknown_is_rejected() {
        let error = resolve_unsized(
            &unsized_catalog(false),
            &FixtureMemory::Unified {
                total: 64 * GIB,
                available: None,
            },
            memory_mode(MemoryMode::FullGpu),
            &[],
        )
        .err()
        .expect("unknown free memory");

        assert!(matches!(
            error,
            ModelLaunchResolutionError::FreeMemoryUnknown
        ));
        assert_eq!(
            error.to_string(),
            "full GPU mode claims the target's whole memory pool, but its memory reading doesn't give the pool's size or free memory"
        );
    }

    #[test]
    fn a_full_gpu_launch_on_a_target_with_no_free_memory_is_rejected_while_its_preview_resolves() {
        let catalog = unsized_catalog(false);
        let model_id = CatalogModelId("fixture-model".to_owned());
        // The accelerator claim a preview resolves, and why a launch is refused, if it is.
        let launch = |available: u64, mode: MemoryMode| {
            let configuration = apply_profile_defaults(
                &catalog,
                &model_id,
                "balanced",
                &LocalModelDeploymentConfiguration {
                    memory_mode: memory_mode(mode),
                    ..Default::default()
                },
            )
            .expect("profile defaults");
            // 64 GiB of unified memory keeps an 8 GiB host reserve free.
            let (target, inventory) = fixture_memory_target(&FixtureMemory::Unified {
                total: 64 * GIB,
                available: Some(available),
            });
            let resolution = resolve_local_launch(
                &catalog,
                &model_id,
                "balanced",
                &configuration,
                &target,
                &inventory,
                None,
            )
            .expect("resolved launch");
            let claim = resolution.values.estimate().accelerator_bytes;
            (claim, resolution.require_free_memory().err())
        };

        let (claim, refusal) = launch(8 * GIB, MemoryMode::FullGpu);
        assert_eq!(claim, Some(0));
        let refusal = refusal.expect("no free memory");
        assert!(matches!(
            refusal,
            ModelLaunchResolutionError::NoFreeGpuMemory
        ));
        assert_eq!(
            refusal.to_string(),
            "no free GPU memory: full GPU mode claims the memory the target has free, and other workloads hold all of it"
        );

        // One byte above the reserve is a claim, and by context never needs free memory to run.
        let (claim, refusal) = launch(8 * GIB + 1, MemoryMode::FullGpu);
        assert_eq!((claim, refusal.is_none()), (Some(1), true));
        let (claim, refusal) = launch(8 * GIB, MemoryMode::ByContext);
        assert_eq!((claim, refusal.is_none()), (Some(0), true));
    }

    #[test]
    fn a_full_gpu_launch_beside_a_claim_of_unknown_size_is_refused_naming_it_while_its_preview_resolves()
     {
        use crate::capacity::{Estimate, Workload, WorkloadKey, WorkloadPhase};

        let catalog = unsized_catalog(false);
        let model_id = CatalogModelId("fixture-model".to_owned());
        let configuration = apply_profile_defaults(
            &catalog,
            &model_id,
            "balanced",
            &LocalModelDeploymentConfiguration {
                memory_mode: memory_mode(MemoryMode::FullGpu),
                ..Default::default()
            },
        )
        .expect("profile defaults");
        let (target, inventory) = fixture_memory_target(&FixtureMemory::Dedicated(vec![32 * GIB]));
        let mut selected =
            crate::hardware::selection::select_target_capabilities(&target, &inventory)
                .expect("selected target");
        // A deployment starting on the GPU whose estimate isn't known, beside one claiming 2 GiB.
        let starting = |id: &str, accelerator_bytes| Workload {
            key: WorkloadKey::inference(id),
            phase: WorkloadPhase::Starting,
            expects_use: true,
            memory_architecture: MemoryArchitecture::Dedicated,
            device_ids: vec!["GPU-0".to_owned()],
            estimate: Estimate {
                accelerator_bytes,
                host_bytes: None,
            },
            claim_while_running: false,
            attributed: None,
        };
        selected.capacity = std::mem::take(&mut selected.capacity).with_workloads(&[
            starting("sized-deployment", Some(2 * GIB)),
            starting("unknown-deployment", None),
        ]);

        let resolution = super::resolve_local_launch_on_selected_target(
            &catalog,
            &model_id,
            "balanced",
            &configuration,
            &target,
            &selected,
            None,
        )
        .expect("the preview resolves");

        assert_eq!(
            resolution.values.estimate().accelerator_bytes,
            Some(32 * GIB - 2 * GIB - 32 * GIB / 100)
        );
        let refusal = resolution
            .require_free_memory()
            .err()
            .expect("a claim of unknown size");
        assert!(matches!(
            refusal,
            ModelLaunchResolutionError::ClaimUnknown { .. }
        ));
        assert_eq!(
            refusal.to_string(),
            "full GPU mode claims the memory the target has free, but how much model deployment \
             \"unknown-deployment\" claims there isn't known yet; retry once its memory use is \
             measured"
        );
    }

    #[test]
    fn the_snapshot_always_holds_the_resolved_memory_mode() {
        let catalog = unsized_catalog(false);
        let model_id = CatalogModelId("fixture-model".to_owned());
        let (target, inventory) = fixture_memory_target(&FixtureMemory::Dedicated(vec![32 * GIB]));
        let snapshot = |mode: Option<DeploymentMemoryMode>, values: &[(&str, u64)]| {
            let configuration = apply_profile_defaults(
                &catalog,
                &model_id,
                "balanced",
                &LocalModelDeploymentConfiguration {
                    engine_parameter_values: Some(unsigned_values(values)),
                    memory_mode: mode,
                    ..Default::default()
                },
            )
            .expect("profile defaults");
            resolve_local_launch(
                &catalog,
                &model_id,
                "balanced",
                &configuration,
                &target,
                &inventory,
                None,
            )
            .and_then(|resolution| resolution.into_snapshot())
        };

        // A request naming no mode retains the one the server picked.
        assert_eq!(
            snapshot(None, &[(TOTAL_CONTEXT_PARAMETER_ID, 32_768)])
                .expect("by-context snapshot")
                .memory_mode,
            memory_mode(MemoryMode::ByContext)
        );
        assert_eq!(
            snapshot(memory_mode(MemoryMode::ByContext), &[])
                .expect("by-context snapshot")
                .memory_mode,
            memory_mode(MemoryMode::ByContext)
        );
        assert_eq!(
            snapshot(memory_mode(MemoryMode::FullGpu), &[])
                .expect("full GPU snapshot")
                .memory_mode,
            memory_mode(MemoryMode::FullGpu)
        );
        assert_eq!(
            snapshot(None, &[]).expect("full GPU snapshot").memory_mode,
            memory_mode(MemoryMode::FullGpu)
        );
    }

    fn fixture_catalog_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site/catalog")
    }

    fn fixture_catalog(root: &Path) -> Catalog {
        Catalog::load_with_policy(
            root,
            OciArtifactPolicy::Development,
            declaration_validator(),
        )
        .expect("fixture catalog")
    }

    fn estimates_catalog(estimates: &str) -> Catalog {
        let root = dotcore_catalog::test_support::temporary_catalog_root();
        dotcore_catalog::test_support::create_empty_catalog_source(&root);
        dotcore_catalog::test_support::write_sizing_engine(&root);
        dotcore_catalog::test_support::size_sizing_engine_cache_itself(&root);
        let sizing = format!(
            "    sizing:\n      parameters:\n        baseBytes: 100\n      derivedParameters:\n        prompt-cache-memory-mib: \"4096\"\n      estimates:\n{estimates}"
        );
        dotcore_catalog::test_support::write_sizing_model_with(
            &root,
            &sizing,
            dotcore_catalog::test_support::FITTED_BINDING_SIZING,
            "      values: []\n",
        );
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            declaration_validator(),
        )
        .expect("estimates catalog")
    }

    fn resolved_sizing_for(estimates: &str) -> ResolvedSizing {
        resolve_local_values(
            &estimates_catalog(estimates),
            &derived_model_id(),
            "balanced",
            &LocalModelDeploymentConfiguration {
                model_artifact_binding_id: "sized".to_owned(),
                engine_parameter_values: Some(ParameterValues {
                    values: context_and_request_values(),
                }),
                ..Default::default()
            },
        )
        .expect("estimate values")
        .resolved_sizing()
    }

    /// Derived sizing catalog whose `nvidia` support entry carries `support_sizing`, which may
    /// also declare further support entries.
    /// Resolves a profile supporting one hardware class without a target, by context unless the
    /// configuration names a mode, since without a target there is no pool for full GPU to claim.
    fn resolve_local_values(
        catalog: &Catalog,
        model_id: &CatalogModelId,
        profile_id: &str,
        configuration: &LocalModelDeploymentConfiguration,
    ) -> Result<ResolvedLocalModelValues, ModelLaunchResolutionError> {
        let configuration = LocalModelDeploymentConfiguration {
            memory_mode: configuration
                .memory_mode
                .or_else(|| memory_mode(MemoryMode::ByContext)),
            ..configuration.clone()
        };
        estimate_local_values_per_class(catalog, model_id, profile_id, &configuration).and_then(
            |values| match <[ResolvedLocalModelValues; 1]>::try_from(values) {
                Ok([values]) => values.into_launchable(),
                Err(values) => panic!("expected one hardware class, got {}", values.len()),
            },
        )
    }

    fn hardware_class_catalog(support_sizing: &str) -> Catalog {
        hardware_class_catalog_with_class("nvidia", support_sizing)
    }

    /// Derived sizing catalog whose first support entry references `hardware_class_id`, among the
    /// fixture classes and an NVIDIA unified-memory class. A configuration supporting the `apple`
    /// class also approves the engine's Apple artifact.
    fn hardware_class_catalog_with_class(hardware_class_id: &str, support_sizing: &str) -> Catalog {
        let root = dotcore_catalog::test_support::temporary_catalog_root();
        dotcore_catalog::test_support::create_empty_catalog_source(&root);
        dotcore_catalog::test_support::write_sizing_engine(&root);
        dotcore_catalog::test_support::size_sizing_engine_cache_itself(&root);
        std::fs::write(
            root.join("hardware-classes/nvidia-unified.yaml"),
            "hardwareClassId: \"nvidia-unified\"\ndisplayName: \"NVIDIA unified\"\nselector:\n  accelerators: [\"nvidia\"]\n  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_UNIFIED\"\n",
        )
        .expect("unified hardware class fixture");
        dotcore_catalog::test_support::write_sizing_model_with(
            &root,
            r#"    sizing:
      parameters:
        baseBytes: 100
      derivedParameters:
        prompt-cache-memory-mib: "4096"
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + 3 * ${prompt-cache-memory-mib}"
"#,
            support_sizing,
            "      values: []\n",
        );
        let model_path = root.join("models/fixture.yaml");
        let model = std::fs::read_to_string(&model_path).expect("fixture model");
        std::fs::write(
            &model_path,
            model.replacen(
                "      - hardwareClassId: \"nvidia\"\n",
                &format!("      - hardwareClassId: \"{hardware_class_id}\"\n"),
                1,
            ),
        )
        .expect("fixture model class");
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            declaration_validator(),
        )
        .expect("hardware class catalog")
    }

    /// The `sized` binding with the total context and parallel requests, deriving the prompt cache.
    fn context_and_request_configuration() -> LocalModelDeploymentConfiguration {
        LocalModelDeploymentConfiguration {
            model_artifact_binding_id: "sized".to_owned(),
            engine_parameter_values: Some(ParameterValues {
                values: context_and_request_values(),
            }),
            ..Default::default()
        }
    }

    fn derived_sizing_catalog(derivation: &str) -> Catalog {
        let root = dotcore_catalog::test_support::temporary_catalog_root();
        dotcore_catalog::test_support::create_empty_catalog_source(&root);
        dotcore_catalog::test_support::write_sizing_engine(&root);
        dotcore_catalog::test_support::size_sizing_engine_cache_itself(&root);
        let sizing = format!(
            r#"    sizing:
      parameters:
        baseBytes: 100
      derivedParameters:
        prompt-cache-memory-mib: "{derivation}"
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${{baseBytes}} + 3 * ${{prompt-cache-memory-mib}}"
"#
        );
        dotcore_catalog::test_support::write_sizing_model_with(
            &root,
            &sizing,
            dotcore_catalog::test_support::FITTED_BINDING_SIZING,
            "      values: []\n",
        );
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            declaration_validator(),
        )
        .expect("derived sizing catalog")
    }

    /// Derived sizing catalog whose `balanced` profile names the `local` configuration and its
    /// `unified` copy for arm64 on unified memory, which adds 100 more base bytes. `edit` changes
    /// the model YAML.
    fn variant_catalog(edit: impl FnOnce(String) -> String) -> Catalog {
        let root = dotcore_catalog::test_support::temporary_catalog_root();
        dotcore_catalog::test_support::create_empty_catalog_source(&root);
        dotcore_catalog::test_support::write_sizing_engine(&root);
        dotcore_catalog::test_support::size_sizing_engine_cache_itself(&root);
        dotcore_catalog::test_support::write_sizing_model_with(
            &root,
            r#"    sizing:
      parameters:
        baseBytes: 100
      derivedParameters:
        prompt-cache-memory-mib: "4096"
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + 3 * ${prompt-cache-memory-mib}"
"#,
            dotcore_catalog::test_support::FITTED_BINDING_SIZING,
            "      values: []\n",
        );
        dotcore_catalog::test_support::add_unified_sizing_variant(&root);
        let model_path = root.join("models/fixture.yaml");
        let model = fs::read_to_string(&model_path).expect("fixture model");
        let unified = model.rfind("baseBytes: 100").expect("unified sizing");
        let model = format!(
            "{}baseBytes: 200{}",
            &model[..unified],
            &model[unified + "baseBytes: 100".len()..]
        );
        fs::write(&model_path, edit(model)).expect("fixture model");
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            declaration_validator(),
        )
        .expect("variant catalog")
    }

    /// Variant catalog whose engine defaults the prompt cache to 512 MiB: the `local`
    /// configuration sizes it, while its `unified` copy excludes it and sizes 200 base bytes.
    fn excluded_cache_variant_catalog() -> Catalog {
        let root = dotcore_catalog::test_support::temporary_catalog_root();
        dotcore_catalog::test_support::create_empty_catalog_source(&root);
        dotcore_catalog::test_support::write_sizing_engine(&root);
        let engine_path = root.join("engines/fixture.yaml");
        let engine = fs::read_to_string(&engine_path).expect("sizing engine fixture");
        fs::write(
            &engine_path,
            engine.replace(
                "        unit: \"MiB\"\n",
                "        unit: \"MiB\"\n        defaultValue: \"512\"\n",
            ),
        )
        .expect("sizing engine fixture with a cache default");
        dotcore_catalog::test_support::write_sizing_model_with(
            &root,
            r#"    sizing:
      parameters:
        baseBytes: 100
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + 3 * ${prompt-cache-memory-mib}"
"#,
            dotcore_catalog::test_support::FITTED_BINDING_SIZING,
            "      values: []\n",
        );
        dotcore_catalog::test_support::add_unified_sizing_variant(&root);
        let model_path = root.join("models/fixture.yaml");
        let model = fs::read_to_string(&model_path).expect("fixture model");
        let unified = model
            .find("  - configurationId: \"unified\"\n")
            .expect("unified configuration");
        let (local, unified) = model.split_at(unified);
        let unified = unified
            .replacen(
                "  - configurationId: \"unified\"\n",
                "  - configurationId: \"unified\"\n    excludedEngineParameterIds: [\"prompt-cache-memory-mib\"]\n",
                1,
            )
            .replacen("baseBytes: 100", "baseBytes: 200", 1)
            .replacen(
                "\"${baseBytes} + 3 * ${prompt-cache-memory-mib}\"",
                "\"${baseBytes}\"",
                1,
            );
        fs::write(&model_path, format!("{local}{unified}")).expect("fixture model");
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            declaration_validator(),
        )
        .expect("excluded cache variant catalog")
    }

    /// Profile `balanced` defaults to binding `sized` with a prompt cache of 30000 MiB;
    /// bindings `sized` and `second` both derive the prompt cache.
    fn profile_defaults_catalog() -> Catalog {
        let root = dotcore_catalog::test_support::temporary_catalog_root();
        dotcore_catalog::test_support::create_empty_catalog_source(&root);
        dotcore_catalog::test_support::write_sizing_engine(&root);
        dotcore_catalog::test_support::write_sizing_model_with(
            &root,
            r#"    sizing:
      parameters:
        baseBytes: 100
      derivedParameters:
        prompt-cache-memory-mib: "4096"
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + 3 * ${prompt-cache-memory-mib}"
"#,
            dotcore_catalog::test_support::FITTED_BINDING_SIZING,
            "      values:\n        - parameterId: \"prompt-cache-memory-mib\"\n          unsignedInteger: \"30000\"\n",
        );
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            declaration_validator(),
        )
        .expect("profile defaults catalog")
    }

    /// Profile `balanced` sets the prompt cache plus `profile_defaults` (eight-space list
    /// entries) on the sizing engine, which defaults the context per request to 8192 tokens
    /// and the parallel requests to 4, in an unsized configuration of a 262144-token model.
    fn shared_parameter_catalog(profile_defaults: &str) -> Catalog {
        shared_parameter_catalog_with(profile_defaults, |model| model)
    }

    /// The shared parameter catalog under the engines' own declaration rules, with the profile
    /// defaults and configuration maximum given and, when `single_micro_batch` is set, the single
    /// micro-batch llama.cpp fixed setting.
    fn single_micro_batch_catalog(
        single_micro_batch: bool,
        maximum_context_tokens: u32,
        profile_defaults: &str,
    ) -> Catalog {
        let root = shared_parameter_root(profile_defaults, |model| {
            let model = model.replacen(
                "  - configurationId: \"local\"\n",
                &format!(
                    "  - configurationId: \"local\"\n    maximumContextTokens: {maximum_context_tokens}\n"
                ),
                1,
            );
            if single_micro_batch {
                model.replacen(
                    "          flashAttention: true\n",
                    "          flashAttention: true\n          singleMicroBatch: true\n",
                    1,
                )
            } else {
                model
            }
        });
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            declaration_validator(),
        )
        .expect("single micro-batch catalog")
    }

    /// Resolves the shared parameter fixture's profile with a supplied total context and returns
    /// the resolved total context.
    fn resolve_total_context(
        catalog: &Catalog,
        total_context: u64,
    ) -> Result<u64, ModelLaunchResolutionError> {
        let configuration = apply_profile_defaults(
            catalog,
            &derived_model_id(),
            "balanced",
            &LocalModelDeploymentConfiguration {
                engine_parameter_values: Some(unsigned_values(&[(
                    TOTAL_CONTEXT_PARAMETER_ID,
                    total_context,
                )])),
                ..Default::default()
            },
        )?;
        let values =
            resolve_local_values(catalog, &derived_model_id(), "balanced", &configuration)?;
        Ok(values
            .engine_parameter_values
            .values
            .iter()
            .find(|value| value.parameter_id == TOTAL_CONTEXT_PARAMETER_ID)
            .and_then(|value| match value.value {
                Some(parameter_value::Value::UnsignedInteger(value)) => Some(value),
                _ => None,
            })
            .expect("resolved total context"))
    }

    /// The shared parameter catalog with its model file rewritten by `edit`.
    fn shared_parameter_catalog_with(
        profile_defaults: &str,
        edit: impl FnOnce(String) -> String,
    ) -> Catalog {
        Catalog::load_with_policy(
            &shared_parameter_root(profile_defaults, edit),
            OciArtifactPolicy::Development,
            &dotcore_catalog::test_support::ACCEPT_ENGINE_DECLARATIONS,
        )
        .expect("shared parameter catalog")
    }

    /// Writes the shared parameter catalog source, with its model file rewritten by `edit`, and
    /// returns its root.
    fn shared_parameter_root(
        profile_defaults: &str,
        edit: impl FnOnce(String) -> String,
    ) -> std::path::PathBuf {
        let root = dotcore_catalog::test_support::temporary_catalog_root();
        dotcore_catalog::test_support::create_empty_catalog_source(&root);
        dotcore_catalog::test_support::write_sizing_engine(&root);
        dotcore_catalog::test_support::write_sizing_model_with(
            &root,
            "",
            "",
            &format!(
                "      values:\n{}{profile_defaults}",
                dotcore_catalog::test_support::SIZING_ENGINE_CACHE_DEFAULT
            ),
        );
        let model_path = root.join("models/fixture.yaml");
        let model = fs::read_to_string(&model_path).expect("shared parameter model");
        fs::write(&model_path, edit(model)).expect("edited shared parameter model");
        root
    }

    fn unsigned_values(values: &[(&str, u64)]) -> ParameterValues {
        ParameterValues {
            values: values
                .iter()
                .map(|(parameter_id, value)| ParameterValue {
                    parameter_id: (*parameter_id).to_owned(),
                    value: Some(parameter_value::Value::UnsignedInteger(*value)),
                })
                .collect(),
        }
    }

    fn derived_model_id() -> CatalogModelId {
        CatalogModelId("fixture-model".to_owned())
    }

    fn prompt_cache_value(value: u64) -> ParameterValue {
        ParameterValue {
            parameter_id: "prompt-cache-memory-mib".to_owned(),
            value: Some(parameter_value::Value::UnsignedInteger(value)),
        }
    }

    /// The parallel requests the sizing engine defaults to.
    fn parallel_requests_value() -> ParameterValue {
        ParameterValue {
            parameter_id: "parallel-requests".to_owned(),
            value: Some(parameter_value::Value::UnsignedInteger(4)),
        }
    }

    /// The context values resolution derives without either one: the sizing engine's default
    /// context per request and the total context for its default parallel requests.
    fn default_context_values() -> Vec<ParameterValue> {
        unsigned_values(&[
            (CONTEXT_PER_REQUEST_PARAMETER_ID, 8192),
            (TOTAL_CONTEXT_PARAMETER_ID, 32_768),
        ])
        .values
    }

    /// The context per request resolution fills from the fixtures' total context.
    fn filled_context_per_request() -> ParameterValue {
        ParameterValue {
            parameter_id: "context-per-request".to_owned(),
            value: Some(parameter_value::Value::UnsignedInteger(32_768)),
        }
    }

    /// Total context and parallel request values the derivation fixtures supply, since their
    /// sizing derives the prompt cache instead.
    fn context_and_request_values() -> Vec<ParameterValue> {
        [("total-context", 32_768), ("parallel-requests", 4)]
            .into_iter()
            .map(|(parameter_id, value)| ParameterValue {
                parameter_id: parameter_id.to_owned(),
                value: Some(parameter_value::Value::UnsignedInteger(value)),
            })
            .collect()
    }

    fn development_catalog() -> Catalog {
        fixture_catalog(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/development-catalog"),
        )
    }

    /// The simulated-site fixture catalog with its model artifact declared as a three-shard
    /// snapshot of one repository instead of a single file.
    fn split_snapshot_catalog() -> Catalog {
        let root = copied_fixture_catalog();
        let model_path = root.path().join("models/fixture-model.yaml");
        let model = fs::read_to_string(&model_path).expect("fixture model");
        let single_file = format!(
            "      file:\n        path: \"fixture-Q8_0.gguf\"\n        provenanceDigest: \"{}\"\n",
            "0".repeat(64)
        );
        assert!(
            model.contains(&single_file),
            "fixture model single file source"
        );
        let shards = (1..=3)
            .map(|shard| {
                format!(
                    "          - path: \"fixture-Q8_0-0000{shard}-of-00003.gguf\"\n            provenanceDigest: \"{}\"\n",
                    shard.to_string().repeat(64)
                )
            })
            .collect::<String>();
        fs::write(
            &model_path,
            model.replace(
                &single_file,
                &format!("      snapshot:\n        files:\n{shards}"),
            ),
        )
        .expect("snapshot model fixture");

        fixture_catalog(root.path())
    }

    /// The simulated-site fixture catalog with its configuration declaring one effort level and an
    /// off value.
    fn thinking_catalog() -> Catalog {
        let root = copied_fixture_catalog();
        let model_path = root.path().join("models/fixture-model.yaml");
        let model = fs::read_to_string(&model_path).expect("fixture model");
        let request_kinds = "    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']\n";
        assert!(model.contains(request_kinds), "fixture model request kinds");
        fs::write(
            &model_path,
            model.replace(
                request_kinds,
                &format!(
                    "{request_kinds}    thinking:\n      effort:\n        levels: [{{ level: THINKING_LEVEL_HIGH, value: deep }}]\n        off: quiet\n"
                ),
            ),
        )
        .expect("thinking model fixture");

        fixture_catalog(root.path())
    }

    /// The simulated-site fixture catalog with its engine release declaring two storage bindings.
    fn engine_storage_catalog() -> Catalog {
        let root = copied_fixture_catalog();
        let engine_path = root.path().join("engines/fixture.yaml");
        let engine = fs::read_to_string(&engine_path).expect("fixture engine");
        fs::write(
            &engine_path,
            format!(
                "{engine}storageBindings:\n  - bindingName: \"compile-cache\"\n    mountPath: \"/cache\"\n    kind: \"STORAGE_KIND_CACHE\"\n    placements: [\"STORAGE_PLACEMENT_ENGINE_ARTIFACT\"]\n    environment:\n      - name: \"CACHE_HOME\"\n        relativePath: \"home\"\n      - name: \"CACHE_ROOT\"\n  - bindingName: \"scratch\"\n    mountPath: \"/scratch\"\n    kind: \"STORAGE_KIND_CACHE\"\n    placements: [\"STORAGE_PLACEMENT_DEPLOYMENT\"]\n"
            ),
        )
        .expect("engine storage fixture");

        fixture_catalog(root.path())
    }

    /// A writable copy of the simulated-site fixture catalog.
    fn copied_fixture_catalog() -> tempfile::TempDir {
        let fixture = fixture_catalog_root();
        let root = tempfile::tempdir().expect("catalog root");
        for directory in ["engine-lines", "engines", "hardware-classes", "models"] {
            let target = root.path().join(directory);
            fs::create_dir_all(&target).expect("catalog directory");
            for entry in fs::read_dir(fixture.join(directory)).expect("fixture directory") {
                let entry = entry.expect("fixture entry");
                fs::copy(entry.path(), target.join(entry.file_name())).expect("fixture file");
            }
        }
        root
    }

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    const PROMPT_CACHE: &str = "prompt-cache-memory-mib";

    /// The memory one fixture target reports: dedicated GPUs of the given totals beside 64 GiB of
    /// host memory, all idle, or a unified host pool with its total and available bytes.
    #[derive(Debug)]
    enum FixtureMemory {
        Dedicated(Vec<u64>),
        Unified { total: u64, available: Option<u64> },
    }

    /// A linux/amd64 NVIDIA target holding one device per GPU of `memory`, or one on unified
    /// memory, with a fresh observation of it.
    fn fixture_memory_target(
        memory: &FixtureMemory,
    ) -> (
        dotcore_proto::dotcore::site::v1::ExecutionTarget,
        dotcore_site::node::target_inventory::TargetCapabilityInventory,
    ) {
        use dotcore_site::node::target_inventory::{
            NodeAcceleratorObservation, RuntimePlatformObservation, TargetCapabilityReconciler,
        };

        let (mut target, _) = crate::model::engine::test_support::execution_target_capabilities(
            ExecutionPlatform::linux_amd64(),
        );
        let accelerator = NodeAcceleratorObservation::nvidia(&target.site_node_id, "580.173.02");
        let accelerator = match memory {
            FixtureMemory::Dedicated(totals) => {
                target.accelerator_device_ids =
                    (0..totals.len()).map(|index| index.to_string()).collect();
                totals
                    .iter()
                    .enumerate()
                    .fold(accelerator, |accelerator, (index, total)| {
                        accelerator.with_device_memory(
                            format!("GPU-{index}"),
                            Some(*total),
                            Some(0),
                        )
                    })
                    .with_host_memory(64 * GIB, 64 * GIB)
            }
            FixtureMemory::Unified { total, available } => {
                let accelerator =
                    accelerator.with_memory_architecture(Some(MemoryArchitecture::Unified));
                match available {
                    Some(available) => accelerator.with_host_memory(*total, *available),
                    None => accelerator,
                }
            }
        };
        let inventory = TargetCapabilityReconciler::reconcile_now(
            [&target],
            [RuntimePlatformObservation::available(
                &target.execution_target_id,
                ExecutionPlatform::linux_amd64(),
            )],
            [accelerator],
        );
        (target, inventory)
    }

    /// The sizing fixture without any sizing, its prompt cache a host memory parameter the
    /// profile sets to 512 MiB; when `engine_sized`, one the engine sizes itself that the profile
    /// leaves out.
    fn unsized_catalog(engine_sized: bool) -> Catalog {
        let root = dotcore_catalog::test_support::temporary_catalog_root();
        dotcore_catalog::test_support::create_empty_catalog_source(&root);
        dotcore_catalog::test_support::write_sizing_engine(&root);
        let engine_path = root.join("engines/fixture.yaml");
        let engine = fs::read_to_string(&engine_path).expect("sizing engine fixture");
        fs::write(
            &engine_path,
            engine.replace(
                "        maximum: \"65536\"\n        unit: \"MiB\"\n",
                "        maximum: \"65536\"\n        unit: \"MiB\"\n        memoryPool: \"MEMORY_POOL_HOST\"\n",
            ),
        )
        .expect("host memory prompt cache");
        let profile_defaults = if engine_sized {
            dotcore_catalog::test_support::size_sizing_engine_cache_itself(&root);
            "      values: []\n".to_owned()
        } else {
            "      values:\n        - { parameterId: \"prompt-cache-memory-mib\", unsignedInteger: \"512\" }\n".to_owned()
        };
        dotcore_catalog::test_support::write_sizing_model_with(&root, "", "", &profile_defaults);
        Catalog::load_with_policy(
            &root,
            OciArtifactPolicy::Development,
            declaration_validator(),
        )
        .expect("unsized catalog")
    }

    /// Resolves the unsized fixture's profile with `values` in `mode` on a target with `memory`,
    /// after the profile and engine defaults fill the rest.
    fn resolve_unsized(
        catalog: &Catalog,
        memory: &FixtureMemory,
        mode: Option<DeploymentMemoryMode>,
        values: &[(&str, u64)],
    ) -> Result<ResolvedLocalModelValues, ModelLaunchResolutionError> {
        let model_id = CatalogModelId("fixture-model".to_owned());
        let completed = apply_profile_defaults(
            catalog,
            &model_id,
            "balanced",
            &LocalModelDeploymentConfiguration {
                engine_parameter_values: Some(unsigned_values(values)),
                memory_mode: mode,
                ..Default::default()
            },
        )?;
        let (target, inventory) = fixture_memory_target(memory);
        resolve_local_values_on_target(
            catalog, &model_id, "balanced", &completed, &target, &inventory,
        )
    }

    fn memory_mode(mode: MemoryMode) -> Option<DeploymentMemoryMode> {
        Some(mode.to_proto())
    }
}
