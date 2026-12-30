//! Checks a binding's stored sizing constants against telemetry records, fitting nothing.
//!
//! Each record's residual is measured against the estimate's equation, the measured footprint, and
//! its headroom against the whole estimate, equation plus allowance. Keeping them apart stops an
//! unused allowance budget, such as an empty prompt cache, from reading as slack in the model.
//!
//! On unified memory one pool holds the accelerator and host estimates, so a record from a unified
//! device checking the accelerator estimate is judged by its total memory use against both estimates
//! together. A partial observation can expose an overrun, but a record needs a total memory use
//! reading to establish headroom.
//!
//! A deployment's highest readings while its engine started are judged apart from its readings once
//! ready, since an engine can take warm-up memory then that it takes only when free. On dedicated
//! memory such a start peak above the estimate is reported for a person to judge from the engine's
//! log; on unified memory it comes out of what the host keeps for itself, so it fails the check.
//!
//! On dedicated memory the host estimate is compared with the host memory a record read, where the
//! catalog estimates it. That estimate leaves out the engine's own base host footprint, so the
//! comparison is reported and never fails the check.

use std::collections::BTreeMap;

use dotcore_catalog::{
    ACCELERATOR_MEMORY_RESOURCE, Catalog, HOST_MEMORY_RESOURCE, SizingFitEquation, SizingFitModel,
};
use dotcore_proto::dotcore::{
    catalog::v1::ModelEngineConfiguration,
    telemetry::record::v1::{DevelopmentScenario, RecordLine},
};
use serde::Serialize;

use super::{
    CustomArgumentRecord, DefaultedOptions, FitEquation, FitError, FitRequest, IncompleteStartPeak,
    ObservedQuantity, ResidualSummary, SeriesReport, SkippedRecord, admit,
    capped_at_maximum_context, defaulted_options,
    evidence::unknown_placement,
    fact_values, fit_target,
    groups::ContextRange,
    growth_exclusion,
    readings::{HOST_BYTES_READING, LaunchReading, ReadingKind, launch_readings},
    record_inputs, select, signed_difference, total_context,
};

/// Stored constants compared with every matching record.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CheckReport {
    pub observed: String,
    pub points: Vec<CheckPointReport>,
    pub groups: Vec<CheckGroupReport>,

    /// Readings above the whole estimate, including lower bounds, largest shortfall first.
    pub under_predictions: Vec<CheckPointReport>,

    /// Records from a unified device with no total memory use reading, which can't be judged.
    pub unread_total_memory_use: Vec<String>,

    /// Each judged launch's highest readings while its engine started, against the same estimate.
    pub start_peaks: Vec<CheckPointReport>,

    /// Startup peaks with valid measurements but incomplete windows, not used to judge headroom.
    pub incomplete_start_peaks: Vec<IncompleteStartPeak>,

    /// On dedicated memory, each record's host memory against the host estimate, for the records
    /// that read it where the catalog estimates it.
    pub host_points: Vec<CheckPointReport>,

    /// Checked records of full GPU starts whose total context stopped at the model's maximum,
    /// which say nothing of how far memory goes.
    pub capped_at_maximum_context: Vec<String>,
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
    pub launch_key: dotcore_proto::dotcore::telemetry::record::v1::LaunchKey,
    pub node_id: String,
    pub accelerator: String,
    pub kind: &'static str,

    /// Target and achieved load, for controlled scenarios only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario: Option<DevelopmentScenario>,
    pub choices: BTreeMap<String, String>,
    pub total_context: Option<u64>,

    /// The recorded quantity, which can be a lower bound on unified memory use.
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
    /// Why the stored constants fail the evidence. An incomplete peak can disprove the unified
    /// estimate but cannot show that startup stayed within it.
    pub fn failure(&self) -> Option<String> {
        if !self.under_predictions.is_empty() {
            return Some(format!(
                "{} record(s) read above the estimate",
                self.under_predictions.len()
            ));
        }
        let unified_start_peaks = self
            .start_peaks
            .iter()
            .filter(|point| point.host_estimate.is_some() && point.headroom < 0)
            .count();
        if unified_start_peaks > 0 {
            return Some(format!(
                "{unified_start_peaks} unified start peak(s) read above the estimate"
            ));
        }
        let incomplete_over_estimate = self
            .incomplete_start_peaks
            .iter()
            .filter(|peak| peak.above_unified_estimate_by_bytes.is_some())
            .count();
        if incomplete_over_estimate > 0 {
            return Some(format!(
                "{incomplete_over_estimate} incomplete unified startup peak(s) already read above the estimate"
            ));
        }
        if !self.unread_total_memory_use.is_empty() {
            return Some(format!(
                "{} unified record(s) have no total memory use reading",
                self.unread_total_memory_use.len()
            ));
        }
        self.points
            .iter()
            .all(|point| point.kind == ReadingKind::Ready.name())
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

/// Evaluates the request's catalog estimate with its stored constants for every matching reading of
/// the launch and memory lines. The request must name a catalog estimate and no parameter, since
/// nothing is fitted.
pub fn check(
    catalog: &Catalog,
    request: &FitRequest,
    lines: &[RecordLine],
) -> Result<CheckReport, FitError> {
    let FitEquation::Estimate(resource) = &request.equation else {
        return Err(FitError::CheckRequiresStoredEstimate);
    };
    if !request.parameters.is_empty() {
        return Err(FitError::CheckRequiresStoredEstimate);
    }
    let (readings, unpaired) = launch_readings(lines);
    let selection = select(
        catalog,
        request,
        SizingFitEquation::Stored(resource),
        &[],
        &readings,
        unpaired,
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

    let judged = |reading: &LaunchReading<'_>, lower_bound: bool| {
        if summed && reading.unified() {
            let (name, bytes) = if lower_bound && reading.controlled() {
                reading.unified_memory_lower_bound()?
            } else {
                let total = reading.total_memory_use()?;
                (total.name, total.bytes)
            };
            Some(Judged::Summed {
                name,
                bytes,
                host: host.as_ref(),
            })
        } else {
            Some(Judged::Alone(&request.observed))
        }
    };
    let mut points = Vec::new();
    let mut under_predictions = Vec::new();
    let mut unread_total_memory_use = Vec::new();
    let mut start_peaks = Vec::new();
    let mut incomplete_start_peaks = Vec::new();
    let mut host_points = Vec::new();
    let mut checked_readings = Vec::new();
    let mut skipped = selection.left_out.clone();
    for reading in selection.matching.iter().copied() {
        let admitted = admit(reading, false);
        if admitted.is_ok()
            && let Some(mut diagnostic) = IncompleteStartPeak::from_reading(reading)
        {
            // A lower bound can show a shortfall, but never positive startup headroom.
            if let Some(judged @ Judged::Summed { .. }) = judged(reading, true)
                && let Ok(point) = check_point(model, configuration, judged, reading)
                && point.headroom < 0
            {
                diagnostic.above_unified_estimate_by_bytes = Some(
                    point.observed
                        - point
                            .equation
                            .saturating_add(point.allowance)
                            .saturating_add(point.host_estimate.unwrap_or(0)),
                );
            }
            incomplete_start_peaks.push(diagnostic);
            continue;
        }
        let lower_bound = reading
            .scenario_exclusion
            .as_deref()
            .or_else(|| growth_exclusion(reading, &selection))
            .or_else(|| {
                (reading.kind == ReadingKind::Scenario)
                    .then(|| unknown_placement(&selection, reading))
                    .flatten()
            });
        let checked = admitted.and_then(|()| match judged(reading, lower_bound.is_some()) {
            Some(judged) => check_point(model, configuration, judged, reading).map(Some),
            None => Ok(None),
        });
        match (checked, lower_bound) {
            (Ok(point), Some(reason)) => {
                // An observed shortfall is real even when the window cannot establish headroom.
                if let Some(point) = point.filter(|point| point.headroom < 0) {
                    if reading.kind == ReadingKind::StartPeak {
                        start_peaks.push(point);
                    } else {
                        under_predictions.push(point);
                    }
                }
                skipped.push(SkippedRecord {
                    record_id: reading.record_id.to_owned(),
                    reason: reason.to_owned(),
                });
                continue;
            }
            (Ok(Some(point)), None) => {
                if reading.kind == ReadingKind::StartPeak {
                    start_peaks.push(point);
                    continue;
                }
                points.push(point);
                checked_readings.push(reading);
            }
            (Ok(None), None) => unread_total_memory_use.push(reading.record_id.to_owned()),
            (Err(reason), _) => {
                skipped.push(SkippedRecord {
                    record_id: reading.record_id.to_owned(),
                    reason,
                });
                continue;
            }
        }
        // A start peak without a reading it can be judged by is left out with no point.
        if let Some(start_peak) = reading.start_peak()
            && let Some(judged) = judged(&start_peak, false)
            && let Ok(point) = check_point(model, configuration, judged, &start_peak)
        {
            start_peaks.push(point);
        }
        if let Some(host) = host.as_ref().filter(|_| !reading.unified())
            && reading.host_bytes().is_some()
            && let Ok(point) = check_point(host, configuration, Judged::HostBytes, reading)
        {
            host_points.push(point);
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
    under_predictions.extend(points.iter().filter(|point| point.headroom < 0).cloned());
    under_predictions.sort_by_key(|point| point.headroom);
    Ok(CheckReport {
        observed: request.observed.name(),
        defaulted_options: defaulted_options(configuration, selection.matching.iter().copied()),
        points,
        groups,
        under_predictions,
        unread_total_memory_use,
        start_peaks,
        incomplete_start_peaks,
        host_points,
        capped_at_maximum_context: capped_at_maximum_context(checked_readings.into_iter()),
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

    /// A measurement compared with the host and accelerator estimates of the same unified pool.
    Summed {
        name: &'static str,
        bytes: u64,
        host: Option<&'a SizingFitModel>,
    },

    /// The launch's host memory against the host estimate.
    HostBytes,
}

fn check_point(
    model: &SizingFitModel,
    configuration: &ModelEngineConfiguration,
    judged: Judged<'_>,
    launch: &LaunchReading<'_>,
) -> Result<CheckPointReport, String> {
    let describe = |error| format!("{:#}", anyhow::Error::new(error));
    let (engine_values, option_values) = record_inputs(configuration, launch);
    let facts = fact_values(launch);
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
                .value(launch)
                .ok_or_else(|| format!("record has no {}", observed.name()))?,
            None,
        ),
        Judged::Summed { name, bytes, host } => {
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
            (name.to_owned(), bytes, Some(host_estimate))
        }
        Judged::HostBytes => (
            HOST_BYTES_READING.to_owned(),
            launch
                .host_bytes()
                .ok_or_else(|| format!("record has no {HOST_BYTES_READING}"))?,
            None,
        ),
    };
    let host_bytes = host_estimate.unwrap_or(0);
    let (owner_id, generation) = launch.realization();
    Ok(CheckPointReport {
        record_id: launch.record_id.to_owned(),
        owner_id,
        generation,
        launch_key: launch.key.clone(),
        node_id: launch.node_id(),
        accelerator: launch.accelerator(),
        kind: launch.kind.name(),
        scenario: launch.scenario.cloned(),
        choices: model.group(&option_values).map_err(describe)?,
        total_context: total_context(launch),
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
