//! Evaluates frozen candidates against historical model launches.
//!
//! The matching catalog supplies the launch rules, never an evidence mark for the candidate.
//! A capacity projection is a separate answer from the launch's memory prediction.

use dotcore_catalog::{
    ACCELERATOR_MEMORY_RESOURCE, CandidateResourceEstimate, CandidateSizingEquations, Catalog,
    CatalogLocalModelDeclarations, CatalogModelId, CompiledCandidateSizing, HOST_MEMORY_RESOURCE,
    SizingError,
    options::{resolve_model_option_values, valid_option_values},
    shared_parameters::{CONTEXT_PER_REQUEST_PARAMETER_ID, TOTAL_CONTEXT_PARAMETER_ID},
    typed_parameters::unsigned_range_contains,
    validate_parameter_values, validate_supplied_parameter_values,
};
use dotcore_domain::MemoryArchitecture as TargetMemoryArchitecture;
use dotcore_proto::dotcore::{
    catalog::v1::{HardwareRequirements, ModelOptionValues, ParameterValues},
    deployment::v1::MemoryFit,
    telemetry::record::v1::{
        CapacityDecisionInputs, CapacityPolicy, CapacityPoolInput, CapacityPoolKind, LaunchInputs,
        LaunchLine, Machine, MemoryArchitecture, MemoryMode,
        ParameterValue as RecordedParameterValue,
    },
};
use dotcore_site::node::target_inventory::{
    CapabilityObservation, DeviceMemoryFacts, HostMemoryFacts, NodeMemoryFacts,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{catalog_engine_value, catalog_option_values};
use crate::{
    capacity::{
        Estimate, LargestTotalContext, NodeHardware, PoolKind, SegmentSource, TargetCapacity,
        decision_inputs::{CapacityReplayError, ClaimInventory},
        demand, fit, preview,
    },
    model::{
        engine::{
            EngineContext, realize_model, resolved_launch::recorded_engine_value,
            unsigned_parameter_range,
        },
        sizing_scenario::{ContextProbeError, solve_total_context},
    },
};

/// A sizing-only hypothesis that can be scored without marking a catalog binding as sized.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SizingCandidate {
    pub target: CandidateTarget,
    pub sizing: CandidateSizingEquations,
    pub minimums: Option<CandidateMinimums>,
}

impl SizingCandidate {
    /// Hashes the typed candidate, including its target and minimums, in deterministic field order.
    pub fn digest(&self) -> Result<String, serde_json::Error> {
        let mut digest = Sha256::new();
        digest.update(b"dotcore-sizing-candidate-v1\0");
        digest.update(serde_json::to_vec(self)?);
        Ok(hex::encode(digest.finalize()))
    }

    /// Predicts memory for the recorded allocation and, separately, replays a capacity decision.
    /// This checks launch inputs, not the suitability or coverage of the memory observations.
    pub fn evaluate(
        &self,
        catalog: &Catalog,
        launch: &LaunchLine,
    ) -> Result<CandidateEvaluation, CandidateError> {
        let (evaluation, projection_error) = self.evaluate_for_check(catalog, launch)?;
        if let Some(error) = projection_error {
            return Err(error);
        }
        Ok(evaluation)
    }

    pub(super) fn evaluate_for_check(
        &self,
        catalog: &Catalog,
        launch: &LaunchLine,
    ) -> Result<(CandidateEvaluation, Option<CandidateError>), CandidateError> {
        let inputs = launch
            .inputs
            .as_ref()
            .ok_or(CandidateError::InvalidLaunch("launch inputs are absent"))?;
        let declarations = self.target.declarations(catalog, launch, inputs)?;
        let scenario = LaunchScenario::new(catalog, &self.target, &declarations, inputs)?;
        let machine = launch
            .machine
            .as_ref()
            .ok_or(CandidateError::InvalidLaunch("machine is absent"))?;
        let topology = target_topology(machine)?;
        let equations = self.sizing.compile(&declarations)?;
        let require_host = topology
            .accelerator_pools()
            .all(|pool| pool.kind == PoolKind::Host)
            && declarations.hardware_support.iter().any(|support| {
                support.hardware_class.hardware_class_id == self.target.hardware_class_id
                    && support
                        .hardware_class
                        .selector
                        .as_ref()
                        .is_some_and(|selector| {
                            selector
                                .accelerators
                                .iter()
                                .any(|vendor| vendor == "nvidia")
                        })
            });

        let resources = equations.evaluate(&scenario.values, &scenario.options)?;
        let (raw, inclusive) = estimates(&resources, require_host, &topology)?;
        let raw_accelerator_bytes = raw.accelerator_bytes;
        let direct_host_prediction = raw.host_bytes.is_some();
        let raw = pool_bytes(&raw, &topology);
        let pools = raw
            .into_iter()
            .zip(pool_bytes(&inclusive, &topology))
            .map(
                |((kind, raw_bytes), (_, demand_bytes))| CandidatePoolEstimate {
                    kind,
                    raw_bytes,
                    demand_bytes,
                    allowance_delta_bytes: i128::from(demand_bytes) - i128::from(raw_bytes),
                },
            )
            .collect();
        let minimums = self.minimums.as_ref().map(|minimums| HardwareRequirements {
            minimum_system_memory_bytes: minimums.minimum_system_memory_bytes,
            minimum_memory_bytes_per_device: minimums.minimum_memory_bytes_per_device,
        });
        let projection = launch
            .development
            .as_ref()
            .and_then(|development| development.controlled.as_ref())
            .and_then(|controlled| controlled.capacity_decision.as_ref())
            .map(|decision| {
                scenario.project(
                    decision,
                    &topology,
                    &equations,
                    minimums.as_ref(),
                    require_host,
                )
            })
            .transpose();
        let (projection, projection_error) = match projection {
            Ok(projection) => (projection, None),
            Err(error) => (None, Some(error)),
        };
        Ok((
            CandidateEvaluation {
                candidate_digest: self.digest()?,
                raw_accelerator_bytes,
                direct_host_prediction,
                pools,
                projection,
            },
            projection_error,
        ))
    }
}

/// Identity of the immutable catalog declarations a candidate evaluates.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CandidateTarget {
    pub catalog_revision: String,
    pub model_id: String,
    pub configuration_id: String,
    pub hardware_class_id: String,
    pub binding_id: String,
    pub engine_release_id: String,
}

impl CandidateTarget {
    pub(super) fn validate_launch<'a>(
        &'a self,
        catalog: &'a Catalog,
        launch: &LaunchLine,
    ) -> Result<CatalogLocalModelDeclarations, CandidateError> {
        let inputs = launch
            .inputs
            .as_ref()
            .ok_or(CandidateError::InvalidLaunch("launch inputs are absent"))?;
        let declarations = self.declarations(catalog, launch, inputs)?;
        LaunchScenario::new(catalog, self, &declarations, inputs)?;
        Ok(declarations)
    }
    pub(super) fn declarations(
        &self,
        catalog: &Catalog,
        launch: &LaunchLine,
        inputs: &LaunchInputs,
    ) -> Result<CatalogLocalModelDeclarations, CandidateError> {
        if self.catalog_revision.trim().is_empty()
            || catalog.revision() != Some(&self.catalog_revision)
            || launch.build.as_ref().map(|build| &build.catalog_revision)
                != Some(&self.catalog_revision)
        {
            return Err(CandidateError::InvalidLaunch(
                "launch, candidate and catalog revisions must match",
            ));
        }
        if inputs.model_id != self.model_id
            || inputs.configuration_id != self.configuration_id
            || inputs.hardware_class_id != self.hardware_class_id
            || inputs.engine_release_id != self.engine_release_id
            || inputs.model_artifact_binding_id.as_deref() != Some(&self.binding_id)
        {
            return Err(CandidateError::InvalidLaunch(
                "launch selector does not match the candidate",
            ));
        }
        let model_id = CatalogModelId(self.model_id.clone());
        let picked = catalog
            .pick_engine_release(&model_id, &inputs.profile_id, &inputs.engine_release_id)
            .map_err(|error| CandidateError::LaunchValues(error.into()))?;
        let declarations = catalog
            .local_model_declarations(&model_id, &inputs.profile_id, &self.binding_id, &picked)?
            .into_iter()
            .find(|declarations| {
                declarations.configuration.configuration_id == self.configuration_id
            })
            .ok_or(CandidateError::InvalidLaunch(
                "configuration does not belong to the recorded profile and binding",
            ))?;
        if !declarations
            .hardware_support
            .iter()
            .any(|support| support.hardware_class.hardware_class_id == self.hardware_class_id)
            || inputs.model_artifact_id != declarations.model_artifact.artifact_id
            || inputs.engine_release_id != declarations.engine_release.engine_release_id
            || inputs.engine_version != declarations.engine_release.version
            || !declarations
                .engine_release
                .artifacts
                .iter()
                .any(|artifact| artifact.artifact_id == inputs.engine_artifact_id)
        {
            return Err(CandidateError::InvalidLaunch(
                "recorded artifacts or hardware class disagree with the catalog",
            ));
        }
        Ok(declarations)
    }
}

/// Advisory pool minimums in bytes, independent of the catalog's declared values.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CandidateMinimums {
    pub minimum_system_memory_bytes: u64,
    pub minimum_memory_bytes_per_device: u64,
}

/// Candidate bytes in launch pool order and the outcome of the separately recorded comparison.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CandidateEvaluation {
    pub candidate_digest: String,
    pub raw_accelerator_bytes: Option<u64>,
    pub direct_host_prediction: bool,
    pub pools: Vec<CandidatePoolEstimate>,
    pub projection: Option<CandidateProjection>,
}

/// Prediction and demand for one pool. The allowance delta includes redistribution from rounding
/// device shares of the prediction and of the allowance-inclusive demand independently.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CandidatePoolEstimate {
    pub kind: CapacityPoolKind,
    pub raw_bytes: u64,
    pub demand_bytes: u64,
    pub allowance_delta_bytes: i128,
}

/// A replay of one recorded capacity policy, not a product offer or a fit verdict on observations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CandidateProjection {
    pub policy: CapacityPolicy,
    pub outcome: ProjectionOutcome,
}

/// What the recorded settings and capacity establish about a candidate's largest fit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ProjectionOutcome {
    Bounded { total_context_tokens: u64 },
    RequestCap { context_tokens_per_request: u64 },
    Unbounded,
    NoFit,
    Unknown { reason: String },
}

/// A candidate or launch whose inputs cannot support evaluation.
#[derive(Debug, thiserror::Error)]
pub enum CandidateError {
    #[error("candidate launch is invalid: {0}")]
    InvalidLaunch(&'static str),

    #[error("recorded launch values do not resolve")]
    LaunchValues(#[source] anyhow::Error),

    #[error("candidate cannot resolve the immutable catalog selection")]
    Catalog(#[from] dotcore_catalog::CatalogError),

    #[error("candidate sizing is invalid")]
    Sizing(#[from] SizingError),

    #[error("candidate capacity inputs are invalid: {0}")]
    InvalidCapacity(&'static str),

    #[error("candidate cannot replay the recorded pools")]
    Capacity(#[source] anyhow::Error),

    #[error("candidate cannot be encoded for its digest")]
    Digest(#[from] serde_json::Error),
}

struct LaunchScenario<'a> {
    catalog: &'a Catalog,
    target: &'a CandidateTarget,
    declarations: &'a CatalogLocalModelDeclarations,
    context: EngineContext,
    options: Vec<ModelOptionValues>,
    values: ParameterValues,
}

impl<'a> LaunchScenario<'a> {
    fn new(
        catalog: &'a Catalog,
        target: &'a CandidateTarget,
        declarations: &'a CatalogLocalModelDeclarations,
        inputs: &LaunchInputs,
    ) -> Result<Self, CandidateError> {
        // Full GPU does not record the allocation inputs a by-context candidate needs.
        if inputs.memory_mode() != MemoryMode::ByContext
            || !inputs.custom_argument_tokens.is_empty()
        {
            return Err(CandidateError::InvalidLaunch(
                "candidate evaluation requires by-context inputs without custom arguments",
            ));
        }
        let schema = declarations
            .engine_release
            .parameter_schema
            .as_ref()
            .ok_or(CandidateError::InvalidLaunch("engine schema is absent"))?;
        let context = EngineContext::for_configuration(
            declarations.engine_release.engine_kind,
            &declarations.model,
            &declarations.configuration,
            schema,
        )
        .map_err(|error| CandidateError::LaunchValues(error.into()))?;
        if inputs.maximum_context_tokens != Some(context.maximum_context_tokens()) {
            return Err(CandidateError::InvalidLaunch(
                "maximum context differs from the catalog",
            ));
        }
        let options = inputs
            .option_values
            .iter()
            .map(catalog_option_values)
            .collect::<Vec<_>>();
        if options.len() != declarations.configuration.options.len()
            || !declarations.configuration.options.iter().all(|definition| {
                options
                    .iter()
                    .any(|option| valid_option_values(option, definition, true))
            })
        {
            return Err(CandidateError::InvalidLaunch(
                "recorded option values are incomplete or invalid",
            ));
        }
        let options = resolve_model_option_values(
            &declarations.model.options,
            &declarations.configuration,
            &declarations.profile,
            &options,
        )
        .map_err(CandidateError::LaunchValues)?;
        let realization = realize_model(
            &declarations.engine_release,
            &declarations.model,
            &declarations.configuration,
            &declarations.binding,
            &options,
        )
        .map_err(CandidateError::LaunchValues)?;
        if realization.auxiliary_artifact_ids != inputs.auxiliary_artifact_ids {
            return Err(CandidateError::InvalidLaunch(
                "recorded auxiliary artifacts disagree with resolved options",
            ));
        }
        let values = recorded_values(
            &inputs.engine_parameter_values,
            declarations,
            Some(context.request_cap_only),
        )?;
        context
            .check_launch(&values)
            .map_err(|error| CandidateError::LaunchValues(error.into()))?;
        Ok(Self {
            catalog,
            target,
            declarations,
            context,
            options,
            values,
        })
    }

    fn project(
        &self,
        decision: &CapacityDecisionInputs,
        topology: &TargetCapacity,
        equations: &CompiledCandidateSizing,
        minimums: Option<&HardwareRequirements>,
        require_host: bool,
    ) -> Result<CandidateProjection, CandidateError> {
        let policy = decision.policy();
        let result = |outcome| Ok(CandidateProjection { policy, outcome });
        let unknown = |reason: String| result(ProjectionOutcome::Unknown { reason });
        if decision.since_launch_ms.is_some_and(|instant| instant > 0) {
            return Err(CandidateError::InvalidCapacity(
                "decision occurs after launch",
            ));
        }
        if decision.pools.is_empty() || decision.since_launch_ms.is_none() {
            return unknown("decision-time capacity inputs are missing".into());
        }
        verify_pool_topology(topology, &decision.pools)?;
        let Some(scenario) = &decision.scenario else {
            return unknown("pre-derivation values are missing".into());
        };
        let (capacity, fit_policy) =
            match TargetCapacity::replay_pool_inputs(&decision.pools, policy) {
                Ok(replay) => replay,
                Err(error @ CapacityReplayError::InsufficientPool { .. }) => {
                    return unknown(error.to_string());
                }
                Err(error) => return Err(CandidateError::Capacity(error.into())),
            };
        let values = recorded_values(&scenario.engine_parameter_values, self.declarations, None)?;
        let schema = self
            .declarations
            .engine_release
            .parameter_schema
            .as_ref()
            .expect("checked launch schema");
        let (complete, derived) = self.derive(values.clone())?;
        if complete.values.len() != self.values.values.len()
            || complete
                .values
                .iter()
                .any(|value| !self.values.values.contains(value))
        {
            return Err(CandidateError::InvalidCapacity(
                "pre-derivation values do not reproduce the launch",
            ));
        }
        if !self.context.request_cap_only
            && unsigned_parameter_range(schema, TOTAL_CONTEXT_PARAMETER_ID).is_none()
        {
            return unknown("engine does not expose a total context bound".into());
        }
        let has_fixed_per_request = values
            .values
            .iter()
            .any(|value| value.parameter_id == CONTEXT_PER_REQUEST_PARAMETER_ID);
        if (!self.context.request_cap_only
            && !has_fixed_per_request
            && equations.reads_parameter(CONTEXT_PER_REQUEST_PARAMETER_ID))
            || !equations.supports_context_projection(
                derived
                    .values
                    .into_iter()
                    .map(|value| value.parameter_id)
                    .chain(
                        self.context
                            .request_cap_only
                            .then(|| CONTEXT_PER_REQUEST_PARAMETER_ID.to_owned()),
                    ),
            )
        {
            return unknown(
                "candidate does not have affine demand as the total context varies".into(),
            );
        }
        let evaluate = |values| {
            let (complete, derived) = self.derive(values).map_err(ContextProbeError::Evaluation)?;
            if derived.values.iter().any(|value| {
                crate::inference::unsigned_parameter_value(&derived, &value.parameter_id)
                    .is_some_and(|value_bytes| {
                        unsigned_parameter_range(schema, &value.parameter_id)
                            .is_some_and(|range| !unsigned_range_contains(range, value_bytes))
                    })
            }) {
                return Err(ContextProbeError::DerivedOutOfRange);
            }
            let resources = equations
                .evaluate(&complete, &self.options)
                .map_err(CandidateError::from)
                .map_err(ContextProbeError::Evaluation)?;
            let (_, estimate) = estimates(&resources, require_host, topology)
                .map_err(ContextProbeError::Evaluation)?;
            Ok((estimate, derived))
        };
        if self.context.request_cap_only {
            return match crate::model::sizing_scenario::solve_request_cap(
                &self.context,
                schema,
                &values,
                &capacity,
                minimums,
                fit_policy,
                evaluate,
            )? {
                Some(context_tokens_per_request) => result(ProjectionOutcome::RequestCap {
                    context_tokens_per_request,
                }),
                None => result(ProjectionOutcome::NoFit),
            };
        }
        match solve_total_context(
            &self.context,
            schema,
            &values,
            &capacity,
            minimums,
            fit_policy,
            evaluate,
        ) {
            Ok(Some(LargestTotalContext::Bounded(total_context_tokens))) => {
                // Pool apportionment rounds independently of the equation. Confirm the projected point.
                let mut settings = values;
                crate::model::sizing_scenario::set_unsigned_value(
                    &mut settings,
                    TOTAL_CONTEXT_PARAMETER_ID,
                    total_context_tokens,
                );
                match evaluate(settings) {
                    Ok((estimate, _))
                        if fit(
                            demand(&estimate, &capacity).as_ref(),
                            &capacity,
                            minimums,
                            fit_policy,
                        ) == MemoryFit::Fits =>
                    {
                        result(ProjectionOutcome::Bounded {
                            total_context_tokens,
                        })
                    }
                    Ok(_) | Err(ContextProbeError::DerivedOutOfRange) => {
                        unknown("projected context does not fit on its own estimate".into())
                    }
                    Err(ContextProbeError::Evaluation(error)) => Err(error),
                }
            }
            Ok(Some(LargestTotalContext::Unbounded)) => result(ProjectionOutcome::Unbounded),
            Ok(None) => result(ProjectionOutcome::NoFit),
            Err(error) => Err(error),
        }
    }

    fn derive(
        &self,
        mut complete: ParameterValues,
    ) -> Result<(ParameterValues, ParameterValues), CandidateError> {
        let derived_context = self.context.derived_context_values(&complete);
        complete.values.extend(derived_context);
        let derived = self.catalog.derive_local_parameters(
            &self.target.model_id,
            &self.target.configuration_id,
            &self.target.hardware_class_id,
            &self.target.binding_id,
            &complete,
            &self.options,
        )?;
        let derived = ParameterValues { values: derived.into_iter().map(|(parameter_id, value)| {
            dotcore_proto::dotcore::catalog::v1::ParameterValue {
                parameter_id, value: Some(dotcore_proto::dotcore::catalog::v1::parameter_value::Value::UnsignedInteger(value)),
            }
        }).collect() };
        complete.values.extend(derived.values.iter().cloned());
        Ok((complete, derived))
    }
}

fn recorded_values(
    recorded: &[RecordedParameterValue],
    declarations: &CatalogLocalModelDeclarations,
    complete: Option<bool>,
) -> Result<ParameterValues, CandidateError> {
    let schema = declarations
        .engine_release
        .parameter_schema
        .as_ref()
        .expect("checked launch schema");
    let mut errors = Vec::new();
    let values = ParameterValues {
        values: recorded.iter().map(catalog_engine_value).collect(),
    };
    if !values
        .values
        .iter()
        .zip(recorded)
        .all(|(value, recorded)| recorded_engine_value(schema, value).as_ref() == Some(recorded))
    {
        return Err(CandidateError::InvalidLaunch(
            "engine values contain an unknown or unrecordable parameter",
        ));
    }
    if let Some(request_cap_only) = complete {
        let optional = if request_cap_only {
            &[TOTAL_CONTEXT_PARAMETER_ID][..]
        } else {
            &[]
        };
        if request_cap_only
            && values
                .values
                .iter()
                .any(|value| value.parameter_id == TOTAL_CONTEXT_PARAMETER_ID)
        {
            return Err(CandidateError::InvalidLaunch(
                "unexpected total for shared context",
            ));
        }
        validate_parameter_values(
            &values,
            &declarations.engine_release,
            &declarations.profile.profile_id,
            optional,
            &mut errors,
        );
    } else {
        validate_supplied_parameter_values(
            &values,
            &declarations.engine_release,
            &declarations.profile.profile_id,
            &mut errors,
        );
    }
    if let Some(error) = errors.into_iter().next() {
        return Err(CandidateError::LaunchValues(error));
    }
    Ok(values)
}

fn target_topology(machine: &Machine) -> Result<TargetCapacity, CandidateError> {
    let Some(first) = machine.gpus.first() else {
        return Err(CandidateError::InvalidLaunch(
            "accelerator inventory is absent",
        ));
    };
    let architecture = match first.memory_architecture() {
        MemoryArchitecture::Dedicated => TargetMemoryArchitecture::Dedicated,
        MemoryArchitecture::Unified => TargetMemoryArchitecture::Unified,
        _ => {
            return Err(CandidateError::InvalidLaunch(
                "accelerator memory architecture is unknown",
            ));
        }
    };
    let mut ids = Vec::new();
    let mut devices = Vec::new();
    for (index, gpu) in machine.gpus.iter().enumerate() {
        if gpu.memory_architecture != first.memory_architecture {
            return Err(CandidateError::InvalidLaunch(
                "accelerators have mixed memory architectures",
            ));
        }
        // Pool order is recorded even when device identities are stripped.
        let device_id = index.to_string();
        ids.push(device_id.clone());
        devices.push(DeviceMemoryFacts {
            device_id,
            model: String::new(),
            vendor_index: None,
            total_bytes: gpu.memory_bytes,
            used_bytes: None,
            working_set_limit_bytes: gpu.working_set_limit_bytes,
        });
    }
    let node = NodeHardware::observed(&CapabilityObservation::Stale(NodeMemoryFacts {
        devices,
        host: machine
            .host_memory_bytes
            .map(|total_bytes| HostMemoryFacts {
                total_bytes,
                available_bytes: 0,
            }),
    }));
    Ok(TargetCapacity::for_target(architecture, &node, Some(&ids)))
}

fn verify_pool_topology(
    topology: &TargetCapacity,
    recorded: &[CapacityPoolInput],
) -> Result<(), CandidateError> {
    let expected = topology.record_pool_inputs(ClaimInventory::Unavailable);
    if expected.len() != recorded.len()
        || expected.iter().zip(recorded).any(|(expected, recorded)| {
            expected.kind != recorded.kind
                || expected
                    .total_bytes
                    .zip(recorded.total_bytes)
                    .is_some_and(|(expected, recorded)| expected != recorded)
                || expected
                    .working_set_limit_bytes
                    .zip(recorded.working_set_limit_bytes)
                    .is_some_and(|(expected, recorded)| expected != recorded)
        })
    {
        return Err(CandidateError::InvalidCapacity(
            "decision pools disagree with the launch's ordered pools",
        ));
    }
    Ok(())
}

fn estimates(
    resources: &[CandidateResourceEstimate],
    require_host: bool,
    topology: &TargetCapacity,
) -> Result<(Estimate, Estimate), CandidateError> {
    let resource = |name| resources.iter().find(|resource| resource.resource == name);
    let estimate = |value: fn(&CandidateResourceEstimate) -> u64| Estimate {
        accelerator_bytes: resource(ACCELERATOR_MEMORY_RESOURCE).map(value),
        host_bytes: resource(HOST_MEMORY_RESOURCE).map(value),
    };
    let raw = estimate(|resource| resource.raw_bytes);
    let inclusive = estimate(|resource| resource.demand_bytes);
    if require_host && !raw.host_bytes.is_some_and(|bytes| bytes > 0) {
        return Err(SizingError::Evaluation(
            "unified NVIDIA requires a direct host prediction".into(),
        )
        .into());
    }
    if topology
        .accelerator_pools()
        .all(|pool| pool.kind == PoolKind::Host)
        && inclusive
            .accelerator_bytes
            .zip(inclusive.host_bytes)
            .is_some_and(|(gpu, host)| gpu.checked_add(host).is_none())
    {
        return Err(SizingError::Evaluation("combined pool demand overflows".into()).into());
    }
    Ok((raw, inclusive))
}

fn pool_bytes(estimate: &Estimate, topology: &TargetCapacity) -> Vec<(CapacityPoolKind, u64)> {
    let demand = demand(estimate, topology).expect("candidate always has an accelerator equation");
    preview(Some(&demand), topology, None)
        .pools
        .into_iter()
        .map(|pool| {
            let kind = match pool.pool.kind {
                PoolKind::Device => CapacityPoolKind::Device,
                PoolKind::Host => CapacityPoolKind::Host,
            };
            let bytes = pool
                .pool
                .segments
                .into_iter()
                .find(|segment| segment.source == SegmentSource::Previewed)
                .map_or(0, |segment| segment.bytes);
            (kind, bytes)
        })
        .collect()
}
#[cfg(test)]
pub(super) mod tests {
    use dotcore_catalog::{
        CandidateMemoryEquation, OciArtifactPolicy, SizingStatus,
        test_support::{create_empty_catalog_source, write_sizing_engine, write_sizing_model},
    };
    use dotcore_proto::dotcore::telemetry::record::v1::{
        Build, CapacityScenarioInputs, ControlledDevelopmentRun, DevelopmentRun, Gpu, LaunchInputs,
        MemoryMode, ParameterValue, parameter_value::Value,
    };

    use super::*;

    const REVISION: &str = "fixture-revision";

    #[test]
    fn an_unsized_launch_gets_a_reproducible_projection_but_no_sizing_record() {
        let catalog = catalog();
        let candidate = candidate();
        let launch = launch(CapacityPolicy::Total, None);
        let evaluation = candidate.evaluate(&catalog, &launch).unwrap();
        assert_eq!(evaluation, candidate.evaluate(&catalog, &launch).unwrap());
        assert_eq!(evaluation.pools[0].raw_bytes, 32_960);
        assert_eq!(evaluation.pools[0].demand_bytes, 33_960);
        assert_eq!(evaluation.pools[1].demand_bytes, 0);
        assert_eq!(
            evaluation.projection,
            Some(CandidateProjection {
                policy: CapacityPolicy::Total,
                outcome: ProjectionOutcome::Bounded {
                    total_context_tokens: 98_304
                },
            })
        );
        assert_eq!(
            catalog.sizing_status(
                "fixture-model",
                "local",
                "nvidia",
                "sized",
                "fixture-engine"
            ),
            SizingStatus::NotSized
        );
        assert!(
            catalog
                .sizing_record("fixture-model", "local", "nvidia", "sized")
                .is_none()
        );
    }

    #[test]
    fn missing_claims_only_block_free_now_and_known_claims_reduce_it() {
        let catalog = catalog();
        let candidate = candidate();
        let missing = candidate
            .evaluate(&catalog, &launch(CapacityPolicy::FreeNow, None))
            .unwrap();
        let empty = candidate
            .evaluate(&catalog, &launch(CapacityPolicy::FreeNow, Some(0)))
            .unwrap();
        let competing = candidate
            .evaluate(&catalog, &launch(CapacityPolicy::FreeNow, Some(10_000)))
            .unwrap();
        let total = candidate
            .evaluate(&catalog, &launch(CapacityPolicy::Total, Some(10_000)))
            .unwrap();
        assert_eq!(missing.pools, total.pools);
        assert!(matches!(
            missing.projection.unwrap().outcome,
            ProjectionOutcome::Unknown { .. }
        ));
        assert_eq!(
            empty.projection.unwrap().outcome,
            ProjectionOutcome::Bounded {
                total_context_tokens: 95_232
            }
        );
        assert_eq!(
            competing.projection.unwrap().outcome,
            ProjectionOutcome::Bounded {
                total_context_tokens: 84_992
            }
        );
        assert_eq!(
            total.projection.unwrap().outcome,
            ProjectionOutcome::Bounded {
                total_context_tokens: 98_304
            }
        );
    }

    #[test]
    fn topology_and_launch_identity_must_match() {
        let catalog = catalog();
        let candidate = candidate();
        let mut launch = launch(CapacityPolicy::Total, None);
        launch.machine.as_mut().unwrap().gpus[0].memory_bytes = Some(99_999);
        assert!(matches!(
            candidate.evaluate(&catalog, &launch),
            Err(CandidateError::InvalidCapacity(_))
        ));
        launch.machine.as_mut().unwrap().gpus[0].memory_bytes = Some(100_000);
        launch.inputs.as_mut().unwrap().model_artifact_binding_id = Some("second".into());
        assert!(matches!(
            candidate.evaluate(&catalog, &launch),
            Err(CandidateError::InvalidLaunch(_))
        ));
        launch.inputs.as_mut().unwrap().model_artifact_binding_id = Some("sized".into());
        launch.build.as_mut().unwrap().catalog_revision = "other".into();
        assert!(matches!(
            candidate.evaluate(&catalog, &launch),
            Err(CandidateError::InvalidLaunch(_))
        ));
    }

    pub(in super::super) fn catalog() -> Catalog {
        let root = tempfile::tempdir().unwrap();
        create_empty_catalog_source(root.path());
        write_sizing_engine(root.path());
        write_sizing_model(root.path(), "");
        Catalog::load_with_policy(
            root.path(),
            OciArtifactPolicy::Development,
            crate::model::engine::declaration_validator(),
        )
        .unwrap()
        .with_revision(Some(REVISION.into()))
    }

    pub(in super::super) fn candidate() -> SizingCandidate {
        SizingCandidate {
            target: CandidateTarget {
                catalog_revision: REVISION.into(),
                model_id: "fixture-model".into(),
                configuration_id: "local".into(),
                hardware_class_id: "nvidia".into(),
                binding_id: "sized".into(),
                engine_release_id: "fixture-engine".into(),
            },
            sizing: CandidateSizingEquations {
                constants: [("base".into(), 192)].into(),
                accelerator_memory: CandidateMemoryEquation {
                    equation: "${base} + ${total-context}".into(),
                    allowance: Some("1000".into()),
                },
                host_memory: None,
            },
            minimums: None,
        }
    }

    pub(in super::super) fn launch(policy: CapacityPolicy, claims: Option<u64>) -> LaunchLine {
        let parameter = |id: &str, value| ParameterValue {
            parameter_id: id.to_owned(),
            value: Some(Value::UnsignedInteger(value)),
        };
        let request_values = vec![
            parameter("parallel-requests", 4),
            parameter("prompt-cache-memory-mib", 0),
        ];
        let mut actual_values = request_values.clone();
        actual_values.extend([
            parameter("context-per-request", 8192),
            parameter("total-context", 32768),
        ]);
        LaunchLine {
            build: Some(Build {
                catalog_revision: REVISION.into(),
                ..Default::default()
            }),
            inputs: Some(LaunchInputs {
                model_id: "fixture-model".into(),
                configuration_id: "local".into(),
                profile_id: "balanced".into(),
                hardware_class_id: "nvidia".into(),
                model_artifact_binding_id: Some("sized".into()),
                model_artifact_id: "sized-weights".into(),
                engine_release_id: "fixture-engine".into(),
                engine_artifact_id: "linux-amd64".into(),
                engine_version: "fixture".into(),
                maximum_context_tokens: Some(262_144),
                memory_mode: MemoryMode::ByContext.into(),
                engine_parameter_values: actual_values,
                ..Default::default()
            }),
            machine: Some(Machine {
                host_memory_bytes: Some(200_000),
                gpus: vec![Gpu {
                    device_id: "gpu0".into(),
                    memory_architecture: MemoryArchitecture::Dedicated.into(),
                    memory_bytes: Some(100_000),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            development: Some(DevelopmentRun {
                controlled: Some(ControlledDevelopmentRun {
                    capacity_decision: Some(CapacityDecisionInputs {
                        since_launch_ms: Some(-5),
                        policy: policy.into(),
                        pools: vec![
                            CapacityPoolInput {
                                kind: CapacityPoolKind::Device.into(),
                                total_bytes: Some(100_000),
                                measured_used_bytes: Some(2_000),
                                known_claimed_bytes: claims,
                                has_unknown_claims: claims.map(|_| false),
                                ..Default::default()
                            },
                            CapacityPoolInput {
                                kind: CapacityPoolKind::Host.into(),
                                total_bytes: Some(200_000),
                                measured_used_bytes: Some(0),
                                known_claimed_bytes: Some(0),
                                has_unknown_claims: Some(false),
                                ..Default::default()
                            },
                        ],
                        scenario: Some(CapacityScenarioInputs {
                            engine_parameter_values: request_values,
                        }),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}
