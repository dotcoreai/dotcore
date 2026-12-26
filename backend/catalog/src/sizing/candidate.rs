//! Compiles memory equations that have no catalog evidence mark.
//!
//! They use the same expression and schema checks as catalog estimates. The compiled result
//! can report bytes for supplied values, but cannot become a catalog declaration or record.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_proto::dotcore::catalog::v1::{ModelOptionValues, ParameterValues};
use serde::{Deserialize, Serialize};

use super::{
    ACCELERATOR_MEMORY_RESOURCE, CompiledEstimate, EstimateSource, HOST_MEMORY_RESOURCE,
    SizingError, compile_estimates, evaluate_allowance, expression, insert_engine_values,
    insert_option_values, sizing_symbols, validate_equation_counts,
};
use crate::{CatalogLocalModelDeclarations, shared_parameters::TOTAL_CONTEXT_PARAMETER_ID};

/// Memory equations and constants to compare off line, for one selected binding and class.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CandidateSizingEquations {
    #[serde(default)]
    pub constants: BTreeMap<String, u64>,
    pub accelerator_memory: CandidateMemoryEquation,
    pub host_memory: Option<CandidateMemoryEquation>,
}

impl CandidateSizingEquations {
    /// Checks these byte equations against the selected release's immutable parameter schema.
    pub fn compile(
        &self,
        declarations: &CatalogLocalModelDeclarations,
    ) -> Result<CompiledCandidateSizing, SizingError> {
        let schema = declarations
            .engine_release
            .parameter_schema
            .as_ref()
            .ok_or_else(|| SizingError::declaration("engine release has no parameter schema"))?;
        let estimates = BTreeMap::from_iter(
            [(ACCELERATOR_MEMORY_RESOURCE, &self.accelerator_memory)]
                .into_iter()
                .chain(
                    self.host_memory
                        .iter()
                        .map(|host| (HOST_MEMORY_RESOURCE, host)),
                )
                .map(|(resource, equation)| {
                    (
                        resource.to_owned(),
                        EstimateSource {
                            unit: "bytes".to_owned(),
                            equation: equation.equation.clone(),
                            allowance: equation.allowance.clone(),
                            available_when: None,
                        },
                    )
                }),
        );
        validate_equation_counts(&self.constants, estimates.len())?;
        let symbols = sizing_symbols(schema, &declarations.configuration, &self.constants)?;
        Ok(CompiledCandidateSizing {
            estimates: compile_estimates(&estimates, &self.constants, schema, &symbols)?,
            constants: self.constants.clone(),
        })
    }
}

/// A byte prediction and a separate byte allowance for the same memory component.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CandidateMemoryEquation {
    pub equation: String,
    pub allowance: Option<String>,
}

/// Checked candidate equations, without an evidence level or any route to catalog resolution.
#[derive(Debug)]
pub struct CompiledCandidateSizing {
    estimates: Vec<CompiledEstimate>,
    constants: BTreeMap<String, u64>,
}

impl CompiledCandidateSizing {
    /// Evaluates each prediction and allowance independently, in resource-name order.
    pub fn evaluate(
        &self,
        engine_values: &ParameterValues,
        option_values: &[ModelOptionValues],
    ) -> Result<Vec<CandidateResourceEstimate>, SizingError> {
        let mut values = self
            .constants
            .iter()
            .map(|(name, value)| (name.clone(), expression::Value::Unsigned(*value)))
            .collect();
        insert_engine_values(&mut values, engine_values)?;
        insert_option_values(&mut values, option_values)?;
        self.estimates
            .iter()
            .map(|estimate| {
                let raw_bytes = estimate
                    .expression
                    .evaluate_unsigned(&values)
                    .map_err(SizingError::Arithmetic)?;
                let allowance_bytes = evaluate_allowance(estimate.allowance.as_ref(), &values)?;
                let demand_bytes = raw_bytes.checked_add(allowance_bytes).ok_or_else(|| {
                    SizingError::evaluation(format!(
                        "estimate {:?} overflows adding its allowance",
                        estimate.resource
                    ))
                })?;
                Ok(CandidateResourceEstimate {
                    resource: estimate.resource.clone(),
                    raw_bytes,
                    allowance_bytes,
                    demand_bytes,
                })
            })
            .collect()
    }

    /// Checks that the equations can be projected from two probes with the listed values changing.
    /// A non-affine equation can still predict bytes at a measured point.
    pub fn supports_context_projection(
        &self,
        varying_parameters: impl IntoIterator<Item = String>,
    ) -> bool {
        let varying = varying_parameters
            .into_iter()
            .chain([TOTAL_CONTEXT_PARAMETER_ID.to_owned()])
            .collect::<BTreeSet<_>>();
        self.estimates.iter().all(|estimate| {
            estimate.expression.is_affine(&varying)
                && estimate
                    .allowance
                    .as_ref()
                    .is_none_or(|allowance| allowance.is_affine(&varying))
        })
    }

    /// Tests whether any estimate or allowance reads a given symbol.
    pub fn reads_parameter(&self, id: &str) -> bool {
        let symbol = BTreeSet::from([id.to_owned()]);
        self.estimates.iter().any(|estimate| {
            estimate.expression.references_any(&symbol)
                || estimate
                    .allowance
                    .as_ref()
                    .is_some_and(|allowance| allowance.references_any(&symbol))
        })
    }
}

/// One memory component's raw prediction, allowance, and checked sum, all in bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CandidateResourceEstimate {
    pub resource: String,
    pub raw_bytes: u64,
    pub allowance_bytes: u64,
    pub demand_bytes: u64,
}
