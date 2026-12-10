//! Checks a binding's stored sizing constants against workload resource records, fitting nothing.
//!
//! Each record's residual is measured against the estimate's equation, the measured footprint, and
//! its headroom against the whole estimate, equation plus allowance. Keeping them apart stops an
//! unused allowance budget, such as an empty prompt cache, from reading as slack in the model.
//!
//! On unified memory one pool holds the accelerator and host estimates, so a record from a unified
//! device checking the accelerator estimate is judged by its total memory use against both estimates
//! together. A unified record without a total memory use reading can't be judged, and is reported apart
//! from the skipped records.

use std::collections::BTreeMap;

use dotcore_catalog::{
    ACCELERATOR_MEMORY_RESOURCE, Catalog, HOST_MEMORY_RESOURCE, SizingFitEquation, SizingFitModel,
};
use dotcore_proto::dotcore::{
    catalog::v1::ModelEngineConfiguration, observation::v1::AcceleratorMemoryArchitecture,
    telemetry::v1::WorkloadResourceRecord,
};
use serde::Serialize;

use super::{
    CustomArgumentRecord, DefaultedOptions, FitEquation, FitError, FitRequest, ObservedQuantity,
    ResidualSummary, SeriesReport, SkippedRecord, TotalMemoryUseReading, admit, defaulted_options,
    fact_values, fit_target, groups::ContextRange, point_identity, record_inputs, select,
    signed_difference, total_context, total_memory_use,
};

/// Stored constants compared with every matching record.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CheckReport {
    pub observed: String,
    pub points: Vec<CheckPointReport>,
    pub groups: Vec<CheckGroupReport>,

    /// Points the whole estimate under-predicts, largest shortfall first.
    pub under_predictions: Vec<CheckPointReport>,

    /// Records from a unified device with no total memory use reading, which can't be judged.
    pub unread_total_memory_use: Vec<String>,
    pub skipped: Vec<SkippedRecord>,
    pub series: SeriesReport,
    pub defaulted_options: Vec<DefaultedOptions>,
    pub custom_argument_records: Vec<CustomArgumentRecord>,
}

/// One record against the stored constants. A positive residual is an under-prediction of the
/// equation; a negative headroom is an under-prediction of the whole estimate.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CheckPointReport {
    pub record_id: String,
    pub owner_id: String,
    pub generation: u64,
    pub node_id: String,
    pub accelerator: String,
    pub kind: &'static str,
    pub choices: BTreeMap<String, String>,
    pub total_context: Option<u64>,

    /// The record value read: the requested quantity, or on unified memory the total memory use reading.
    pub reading: String,
    pub observed: u64,
    pub equation: u64,
    pub allowance: u64,

    /// On unified memory, the host estimate, equation plus allowance, counted with the
    /// accelerator estimate; zero where the host estimate is unavailable.
    pub host_estimate: Option<u64>,
    pub residual: i64,
    pub headroom: i64,
}

impl CheckReport {
    /// Why the stored constants fail the records, or none when every record is judged and covered.
    pub fn failure(&self) -> Option<String> {
        if !self.under_predictions.is_empty() {
            return Some(format!(
                "{} record(s) read above the estimate",
                self.under_predictions.len()
            ));
        }
        if !self.unread_total_memory_use.is_empty() {
            return Some(format!(
                "{} unified record(s) have no total memory use reading",
                self.unread_total_memory_use.len()
            ));
        }
        self.points
            .is_empty()
            .then(|| "no record was checked".to_owned())
    }
}

/// Residuals and the smallest headroom of the records sharing one set of option choices.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CheckGroupReport {
    pub choices: BTreeMap<String, String>,
    pub point_count: usize,
    pub context_range: Option<ContextRange>,
    pub residuals: ResidualSummary,
    pub minimum_headroom: i64,
}

/// Evaluates the request's catalog estimate with its stored constants for every matching record.
/// The request must name a catalog estimate and no parameter, since nothing is fitted.
pub fn check(
    catalog: &Catalog,
    request: &FitRequest,
    records: &[WorkloadResourceRecord],
) -> Result<CheckReport, FitError> {
    let FitEquation::Estimate(resource) = &request.equation else {
        return Err(FitError::CheckRequiresStoredEstimate);
    };
    if !request.parameters.is_empty() {
        return Err(FitError::CheckRequiresStoredEstimate);
    }
    let selection = select(
        catalog,
        request,
        SizingFitEquation::Stored(resource),
        &[],
        records,
    )?;
    let model = &selection.target.model;
    let configuration = &selection.target.configuration;
    let summed = resource == ACCELERATOR_MEMORY_RESOURCE
        && request.observed == ObservedQuantity::AttributedBytes;
    let host = if summed
        && catalog.declares_sizing_estimate(
            &request.model_id,
            &request.configuration_id,
            &request.hardware_class_id,
            &request.binding_id,
            HOST_MEMORY_RESOURCE,
        ) {
        Some(
            fit_target(
                catalog,
                request,
                SizingFitEquation::Stored(HOST_MEMORY_RESOURCE),
                &[],
            )?
            .model,
        )
    } else {
        None
    };

    let mut points = Vec::new();
    let mut unread_total_memory_use = Vec::new();
    let mut skipped = selection.other_releases.clone();
    for record in selection.matching.iter().copied() {
        let judged = if summed && unified(record) {
            total_memory_use(record).map(|reading| Judged::Summed {
                reading,
                host: host.as_ref(),
            })
        } else {
            Some(Judged::Alone(&request.observed))
        };
        let checked = admit(record, selection.grows_after_ready).and_then(|()| match judged {
            Some(judged) => check_point(model, configuration, judged, record).map(Some),
            None => Ok(None),
        });
        match checked {
            Ok(Some(point)) => points.push(point),
            Ok(None) => unread_total_memory_use.push(record.record_id.clone()),
            Err(reason) => skipped.push(SkippedRecord {
                record_id: record.record_id.clone(),
                reason,
            }),
        }
    }

    let mut grouped = BTreeMap::<&BTreeMap<String, String>, Vec<&CheckPointReport>>::new();
    for point in &points {
        grouped.entry(&point.choices).or_default().push(point);
    }
    let groups = grouped
        .into_iter()
        .filter_map(|(choices, points)| {
            Some(CheckGroupReport {
                choices: choices.clone(),
                point_count: points.len(),
                context_range: context_range_of(&points),
                residuals: ResidualSummary::of(
                    &points
                        .iter()
                        .map(|point| point.residual)
                        .collect::<Vec<_>>(),
                )?,
                minimum_headroom: points.iter().map(|point| point.headroom).min()?,
            })
        })
        .collect();
    let mut under_predictions = points
        .iter()
        .filter(|point| point.headroom < 0)
        .cloned()
        .collect::<Vec<_>>();
    under_predictions.sort_by_key(|point| point.headroom);

    Ok(CheckReport {
        observed: request.observed.name(),
        defaulted_options: defaulted_options(configuration, selection.matching.iter().copied()),
        points,
        groups,
        under_predictions,
        unread_total_memory_use,
        skipped,
        series: selection.series,
        custom_argument_records: selection.custom_argument_records,
    })
}

/// What one record is judged on.
#[derive(Clone, Copy)]
enum Judged<'a> {
    /// The requested quantity against the checked estimate.
    Alone(&'a ObservedQuantity),

    /// A total memory use reading against the checked estimate and the host estimate together.
    Summed {
        reading: TotalMemoryUseReading,
        host: Option<&'a SizingFitModel>,
    },
}

fn check_point(
    model: &SizingFitModel,
    configuration: &ModelEngineConfiguration,
    judged: Judged<'_>,
    record: &WorkloadResourceRecord,
) -> Result<CheckPointReport, String> {
    let describe = |error| format!("{:#}", anyhow::Error::new(error));
    let (engine_values, option_values) = record_inputs(configuration, record);
    let facts = fact_values(record);
    if model
        .point(&engine_values, &option_values, &facts)
        .map_err(describe)?
        .is_none()
    {
        return Err("the estimate is unavailable for these inputs".to_owned());
    }
    let equation = model
        .predict(&BTreeMap::new(), &engine_values, &option_values, &facts)
        .map_err(describe)?;
    let allowance = model
        .allowance(&engine_values, &option_values, &facts)
        .map_err(describe)?;
    let (reading, value, host_estimate) = match judged {
        Judged::Alone(observed) => (
            observed.name(),
            observed
                .value(record)
                .ok_or_else(|| format!("record has no {}", observed.name()))?,
            None,
        ),
        Judged::Summed { reading, host } => {
            let host_estimate = match host {
                Some(host)
                    if host
                        .point(&engine_values, &option_values, &facts)
                        .map_err(describe)?
                        .is_some() =>
                {
                    host.predict(&BTreeMap::new(), &engine_values, &option_values, &facts)
                        .map_err(describe)?
                        .saturating_add(
                            host.allowance(&engine_values, &option_values, &facts)
                                .map_err(describe)?,
                        )
                }
                // An unavailable host estimate counts its memory in the accelerator estimate.
                _ => 0,
            };
            (reading.name.to_owned(), reading.bytes, Some(host_estimate))
        }
    };
    let host_bytes = host_estimate.unwrap_or(0);
    let identity = point_identity(record);
    Ok(CheckPointReport {
        record_id: record.record_id.clone(),
        owner_id: identity.owner_id,
        generation: identity.generation,
        node_id: identity.node_id,
        accelerator: identity.accelerator,
        kind: identity.kind,
        choices: model.group(&option_values).map_err(describe)?,
        total_context: total_context(record),
        reading,
        observed: value,
        equation,
        allowance,
        host_estimate,
        residual: signed_difference(value, equation.saturating_add(host_bytes)),
        headroom: signed_difference(
            equation
                .saturating_add(allowance)
                .saturating_add(host_bytes),
            value,
        ),
    })
}

/// Whether a record's workload ran on a unified device.
fn unified(record: &WorkloadResourceRecord) -> bool {
    record.node.as_ref().is_some_and(|node| {
        node.devices.iter().any(|device| {
            device.memory_architecture == AcceleratorMemoryArchitecture::Unified as i32
        })
    })
}

fn context_range_of(points: &[&CheckPointReport]) -> Option<ContextRange> {
    let contexts = points
        .iter()
        .filter_map(|point| point.total_context)
        .collect::<Vec<_>>();
    Some(ContextRange {
        minimum: *contexts.iter().min()?,
        maximum: *contexts.iter().max()?,
    })
}
