//! Fits a catalog sizing equation's constants from telemetry records, and checks stored constants
//! against them, for development sizing work.
//!
//! The records are launch and memory lines: each memory reading counts with the launch line of its
//! engine start, which says what ran. Only readings of the requested model configuration, hardware
//! class and artifact binding count, on the engine release the configuration runs or one its engine
//! line says holds memory the same way for it; a reading of another release is named with the
//! reason. A launch that names no hardware class never counts, since its sizing is unknown.
//! A fit uses one verified scenario per independent controlled launch, or readings at ready if
//! there are no matching controlled launches. The fit points must share recorded build, catalog,
//! hardware and cache conditions. Other readings may expose an overrun without establishing fit.
//! An absent reading is named with its reason, never counted as zero. A fit solves the estimate's
//! measured equation, not its allowance, jointly over the fit points and per group of points sharing
//! the option choices the equation branches on.
//! It proposes the constants a binding stores, or names why the fit is unsolvable and which
//! parameters these points could solve instead.
//!
//! A binding whose configuration options realize different auxiliary artifacts has several
//! measurement series, and a fit reads the ones its selection names. The report states which
//! series it read, which realizable series it left out, and how many records each holds. A record
//! launched before its configuration declared an option is evaluated at the configuration's
//! default for that option, and the report names it.
//!
//! Which records a fit admits follows each launch's memory mode and its engine path, never whether
//! the configuration is already sized. A record of an engine path that takes more memory after it
//! is ready is left out, since its memory at ready is not what its context needs; in full GPU that
//! includes an engine whose context pool grows into free memory. Otherwise a by-context record
//! counts at the total context it resolved, and a full GPU record at the total context its engine
//! started with. A record left out is named in the report with the reason.
//!
//! Some launches are no evidence of what their configuration needs. A simulated launch reports its
//! own estimate, and a llama.cpp start that left layers off the GPU holds less GPU memory than its
//! context needs there, so both are left out. A full GPU start whose total context stopped at the
//! model's maximum context says nothing of how far its memory goes: it is never a fit point, and
//! the report names it.

use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use dotcore_catalog::{
    Catalog, CatalogModelId, EngineReleasePick, SizingFitEquation, SizingFitModel, SizingFitTarget,
    shared_parameters::TOTAL_CONTEXT_PARAMETER_ID,
};
use dotcore_proto::dotcore::{
    catalog::v1::{
        ModelEngineConfiguration, ModelOptionParameterValue, ModelOptionValues, ParameterValue,
        ParameterValues, model_option_parameter_value, parameter_value,
    },
    engine::v1::EngineKind,
    telemetry::record::v1::{self as record, RecordLine, VllmFigures},
};
use serde::Serialize;

use self::{
    evidence::is_fit_point,
    readings::{
        HOST_BYTES_READING, KeyOf, LaunchReading, LayerPlacement, ReadingKind, launch_readings,
    },
};
use crate::model::engine::{EngineContext, selectable_auxiliary_artifact_sets};

pub mod assessment;
pub mod candidate;
mod check;
mod controlled;
mod evidence;
mod groups;
mod proposal;
mod readings;
mod solve;
pub mod strict;

pub use check::{CheckGroupReport, CheckPointReport, CheckReport, check};
pub use groups::{ContextRange, GroupReport, LocalSlope};
pub use proposal::{Proposal, ProposedConstant};
pub use readings::memory_lines_without_launch;
pub use solve::UnsolvableCause;

/// Selection, equation, and observed quantity of one sizing fit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FitRequest {
    pub model_id: String,
    pub configuration_id: String,
    /// Supported hardware class of the configuration whose sizing is fitted.
    pub hardware_class_id: String,
    pub binding_id: String,
    pub equation: FitEquation,
    /// Parameters to fit; empty fits the binding constants a catalog estimate uses.
    pub parameters: Vec<String>,
    pub observed: ObservedQuantity,
    /// Measurement series to read; the binding's declared series by default.
    pub series: SeriesSelection,
    /// Whether to read diagnostics from launches with custom arguments. They are skipped by
    /// default. Only verified, matching custom arguments can contribute to a fit.
    pub include_custom_argument_records: bool,

    /// Whether records of simulated launches are read; they are skipped otherwise, since a
    /// simulated realization reports its own estimate. Only tests of the reading path read them.
    pub include_simulated_records: bool,
}

/// Equation whose constants are fitted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FitEquation {
    /// The binding's declared catalog estimate for this resource, such as `acceleratorMemory`.
    Estimate(String),

    /// An ad hoc equation that may also use `${vllm.<fact>}` symbols.
    Inline(String),
}

/// Record value the equation must predict.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ObservedQuantity {
    /// Accelerator memory attributed to the workload.
    AttributedBytes,

    /// Host memory the workload owns beside dedicated GPUs.
    HostBytes,

    /// All the memory the workload took from a unified host pool, by its largest reading.
    TotalMemoryUse,

    /// One vLLM startup fact.
    VllmFact(VllmFact),

    /// One unsigned engine parameter value of the launch, such as `kv-cache-memory-bytes`.
    EngineParameter(String),
}

impl FromStr for ObservedQuantity {
    type Err = FitError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "attributed-bytes" {
            return Ok(Self::AttributedBytes);
        }
        if value == HOST_BYTES_READING {
            return Ok(Self::HostBytes);
        }
        if value == "total-memory-use" {
            return Ok(Self::TotalMemoryUse);
        }
        if let Some(parameter) = value.strip_prefix("engine.") {
            return Ok(Self::EngineParameter(parameter.to_owned()));
        }
        VllmFact::ALL
            .into_iter()
            .find(|fact| fact.symbol() == value)
            .map(Self::VllmFact)
            .ok_or_else(|| FitError::UnknownQuantity(value.to_owned()))
    }
}

impl ObservedQuantity {
    fn name(&self) -> String {
        match self {
            Self::AttributedBytes => "attributed-bytes".to_owned(),
            Self::HostBytes => HOST_BYTES_READING.to_owned(),
            Self::TotalMemoryUse => "total-memory-use".to_owned(),
            Self::VllmFact(fact) => fact.symbol().to_owned(),
            Self::EngineParameter(parameter) => format!("engine.{parameter}"),
        }
    }

    /// The reading's value of this quantity; none when the reading doesn't hold it.
    fn value(&self, reading: &LaunchReading<'_>) -> Option<u64> {
        reading.reading.as_ref().ok()?;
        match self {
            Self::AttributedBytes => reading.attributed_bytes(),
            Self::HostBytes => reading.owned_host_bytes(),
            Self::TotalMemoryUse => reading.total_memory_use().map(|total| total.bytes),
            Self::VllmFact(fact) => fact.value(reading.vllm_figures()?),
            Self::EngineParameter(parameter) => reading
                .inputs()?
                .engine_parameter_values
                .iter()
                .find(|value| &value.parameter_id == parameter)
                .and_then(|value| match value.value {
                    Some(record::parameter_value::Value::UnsignedInteger(value)) => Some(value),
                    _ => None,
                }),
        }
    }
}

/// Which measurement series of a binding a fit reads.
///
/// A series is the set of auxiliary artifacts a launch's options add to the binding's declared ones,
/// so a configuration with two boolean option realizations has up to four series.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SeriesSelection {
    /// The one series whose realized auxiliary artifacts equal the binding's declared set.
    Declared,

    /// The named series, each named by the option-selected auxiliary artifacts it adds.
    Named(BTreeSet<BTreeSet<String>>),

    /// Every series the binding's configuration can realize.
    AllRealizable,
}

impl SeriesSelection {
    /// Parses the repeated series arguments; no argument keeps the binding's declared series.
    pub fn from_values(values: &[String]) -> Result<Self, FitError> {
        if values.is_empty() {
            return Ok(Self::Declared);
        }
        let mut named = BTreeSet::new();
        let mut all = false;
        for value in values {
            match parse_series(value)? {
                SeriesArgument::All => all = true,
                SeriesArgument::Named(series) => {
                    named.insert(series);
                }
            }
        }
        match (all, named.is_empty()) {
            (true, true) => Ok(Self::AllRealizable),
            (true, false) => Err(FitError::AllWithNamedSeries),
            (false, _) => Ok(Self::Named(named)),
        }
    }

    fn mode(&self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::Named(_) => "named",
            Self::AllRealizable => "all",
        }
    }
}

/// vLLM startup facts usable as observed quantities and as `${vllm.<fact>}` equation symbols.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VllmFact {
    KvTokenCapacity,

    KvCacheReservedBytes,

    ModelLoadingBytes,

    CudaGraphBytes,

    StartupCudaFreeBytes,
}

impl VllmFact {
    pub const ALL: [Self; 5] = [
        Self::KvTokenCapacity,
        Self::KvCacheReservedBytes,
        Self::ModelLoadingBytes,
        Self::CudaGraphBytes,
        Self::StartupCudaFreeBytes,
    ];

    pub fn symbol(self) -> &'static str {
        match self {
            Self::KvTokenCapacity => "vllm.kv-token-capacity",
            Self::KvCacheReservedBytes => "vllm.kv-cache-reserved-bytes",
            Self::ModelLoadingBytes => "vllm.model-loading-bytes",
            Self::CudaGraphBytes => "vllm.cuda-graph-bytes",
            Self::StartupCudaFreeBytes => "vllm.startup-cuda-free-bytes",
        }
    }

    fn value(self, facts: &VllmFigures) -> Option<u64> {
        match self {
            Self::KvTokenCapacity => facts.kv_cache_token_capacity,
            Self::KvCacheReservedBytes => facts.kv_cache_reserved_bytes,
            Self::ModelLoadingBytes => facts.model_loading_bytes,
            Self::CudaGraphBytes => facts.cuda_graph_bytes,
            Self::StartupCudaFreeBytes => facts.startup_cuda_free_bytes,
        }
    }
}

/// Fitted constants, per-group fits, the proposed binding constants, and the evidence behind them.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FitReport {
    pub observed: String,
    pub point_count: usize,

    /// Parameters fitted by default that no fit point exercises, left at their stored values.
    pub unfitted_parameters: Vec<String>,

    /// One solution of every fitted parameter shared by all points.
    pub joint: JointFit,

    /// Fits of each group of points sharing the option choices the equation branches on.
    pub groups: Vec<GroupReport>,

    /// Constants proposed for the binding from the groups, with the margin.
    pub proposal: Proposal,
    pub warm_growth: WarmGrowthReport,

    /// Attributed startup readings kept apart from the fit and its margin because coverage is incomplete.
    pub incomplete_start_peaks: Vec<IncompleteStartPeak>,
    pub skipped: Vec<SkippedRecord>,

    /// Measurement series the fit read, and the realizable ones it left out.
    pub series: SeriesReport,

    /// Evaluated records that lack values for options of the configuration, which the fit took at
    /// the configuration's defaults.
    pub defaulted_options: Vec<DefaultedOptions>,

    /// Records skipped because reading launches with custom arguments was not requested.
    /// Fit exclusions after opt-in are reported with the other skipped records.
    pub custom_argument_records: Vec<CustomArgumentRecord>,

    /// Evaluated records of full GPU starts whose total context stopped at the model's maximum,
    /// which are never fit points.
    pub capped_at_maximum_context: Vec<String>,
}

/// The observed startup peak and its gaps. The measured values are lower bounds for the launch,
/// not an estimate of unobserved memory or evidence of startup headroom.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct IncompleteStartPeak {
    pub record_id: String,
    pub launch_key: record::LaunchKey,
    pub sampled_peak: record::MemoryPeak,

    /// Bytes by which the samples alone exceeded the combined unified memory estimate, if measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub above_unified_estimate_by_bytes: Option<u64>,
}

impl IncompleteStartPeak {
    fn from_reading(reading: &LaunchReading<'_>) -> Option<Self> {
        Some(Self {
            record_id: reading.record_id.to_owned(),
            launch_key: reading.key.clone(),
            sampled_peak: reading.incomplete_start_peak()?.clone(),
            above_unified_estimate_by_bytes: None,
        })
    }
}

/// The fitted parameters solved over every fit point at once, with one shared intercept, and
/// every evaluated record compared with that solution.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct JointFit {
    pub parameters: BTreeMap<String, u64>,
    pub points: Vec<FitPointReport>,
    pub residuals_by_accelerator: BTreeMap<String, ResidualSummary>,
    pub largest_under_prediction: Option<FitPointReport>,
}

/// One record compared with the fitted equation; a positive residual is an under-prediction.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FitPointReport {
    pub record_id: String,
    pub owner_id: String,
    pub generation: u64,
    pub launch_key: record::LaunchKey,
    pub node_id: String,
    pub accelerator: String,
    pub kind: &'static str,

    /// Target and achieved load, for controlled scenarios only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario: Option<record::DevelopmentScenario>,

    /// The recorded allocation input, distinct from a controlled scenario's achieved load.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_context: Option<u64>,

    /// Option choices of the record's group.
    pub choices: BTreeMap<String, String>,

    /// Whether the record was a fit point rather than a margin-only observation.
    pub fitted: bool,
    pub observed: u64,
    pub predicted: u64,
    pub residual: i64,
}

/// A matching record that could not be used, with the reason.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SkippedRecord {
    pub record_id: String,
    pub reason: String,
}

/// A matching record launched with custom arguments. Only verified settings are shown.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CustomArgumentRecord {
    pub record_id: String,
    pub custom_argument_tokens: Vec<String>,
}

/// Projects custom arguments to safe local evidence, not a copy of the launch command.
/// Unrecognized lists keep only a marker so they cannot look like launches without overrides.
pub(crate) fn safe_custom_argument_tokens(kind: EngineKind, tokens: &[String]) -> Vec<String> {
    match RecordedCustomArguments::classify(kind, tokens) {
        RecordedCustomArguments::None => Vec::new(),
        RecordedCustomArguments::LogVerbosity(level) => {
            vec![LLAMA_CPP_LOG_VERBOSITY.to_owned(), level.to_string()]
        }
        RecordedCustomArguments::Unverifiable => vec!["<omitted>".to_owned()],
    }
}

const LLAMA_CPP_LOG_VERBOSITY: &str = "--log-verbosity";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RecordedCustomArguments {
    None,

    LogVerbosity(u8),

    Unverifiable,
}

impl RecordedCustomArguments {
    fn classify(kind: EngineKind, tokens: &[String]) -> Self {
        if tokens.is_empty() {
            return Self::None;
        }
        if kind != EngineKind::LlamaCpp {
            return Self::Unverifiable;
        }

        // The flag and a small numeric value describe logging only. An extra token, duplicate
        // flag, or any other value makes the whole list unverifiable.
        let value = match tokens {
            [flag, value] if flag == LLAMA_CPP_LOG_VERBOSITY => Some(value.as_str()),
            [token] => token
                .strip_prefix(LLAMA_CPP_LOG_VERBOSITY)
                .and_then(|value| value.strip_prefix('=')),
            _ => None,
        };
        match value.map(str::as_bytes) {
            Some([digit @ b'0'..=b'4']) => Self::LogVerbosity(*digit - b'0'),
            _ => Self::Unverifiable,
        }
    }
}

/// A record evaluated at the configuration's defaults for the options it carries no value for,
/// such as one launched before the configuration declared them.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DefaultedOptions {
    pub record_id: String,
    pub option_ids: Vec<String>,
}

/// Residual range of one accelerator model's points.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ResidualSummary {
    pub count: usize,
    pub minimum: i64,
    pub maximum: i64,
    pub mean: f64,
}

impl ResidualSummary {
    /// Summarizes the residuals, or none when there are none.
    pub(super) fn of(residuals: &[i64]) -> Option<Self> {
        Some(Self {
            count: residuals.len(),
            minimum: *residuals.iter().min()?,
            maximum: *residuals.iter().max()?,
            mean: residuals.iter().map(|value| *value as f64).sum::<f64>() / residuals.len() as f64,
        })
    }
}

/// Growth of the fitted memory after the fit point, driven by request load the records do not describe.
/// It lists every fitted launch, including those whose growth is unknown.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WarmGrowthReport {
    pub observational: bool,

    /// Largest growth over all the fitted launches; none while any of them has unknown growth.
    pub maximum_growth_bytes: Option<u64>,
    pub realizations: Vec<RealizationGrowth>,
}

impl WarmGrowthReport {
    fn new(realizations: Vec<RealizationGrowth>) -> Self {
        let growth = realizations
            .iter()
            .map(|launch| launch.growth_bytes)
            .collect::<Option<Vec<_>>>();
        Self {
            observational: true,
            maximum_growth_bytes: growth.and_then(|growth| growth.into_iter().max()),
            realizations,
        }
    }
}

/// Growth of one launch from its fit point to its largest later observation. A fit point that is
/// itself a peak under load counts as that observation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RealizationGrowth {
    pub owner_id: String,
    pub generation: u64,
    pub launch_key: record::LaunchKey,

    /// None when the fit point holds no comparable memory.
    pub fit_point_bytes: Option<u64>,

    /// None when no later reading can be compared with the fit point, so growth is unknown.
    pub maximum_bytes: Option<u64>,
    pub growth_bytes: Option<u64>,
}

impl RealizationGrowth {
    fn new(launch_key: record::LaunchKey, fit_point: Option<u64>, later: Option<u64>) -> Self {
        let maximum = fit_point.zip(later).map(|(fit, later)| fit.max(later));
        Self {
            owner_id: launch_key.deployment_id.clone(),
            generation: launch_key.lifecycle_generation,
            launch_key,
            fit_point_bytes: fit_point,
            maximum_bytes: maximum,
            growth_bytes: maximum.zip(fit_point).map(|(maximum, fit)| maximum - fit),
        }
    }
}

/// Which measurement series a fit read, and what its selection left behind.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SeriesReport {
    /// How the series were selected: `declared`, `named`, or `all`.
    pub mode: &'static str,

    /// Series the fit read, in sorted order.
    pub read: Vec<SeriesRecords>,

    /// Realizable series the selection left out, in sorted order.
    pub ignored: Vec<SeriesRecords>,

    /// Records matching the binding whose realized artifacts are no series of it.
    pub unmatched_record_count: usize,
}

/// One series of a binding and the records it holds.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SeriesRecords {
    /// Option-selected auxiliary artifacts of the series, without the binding's declared ones.
    pub auxiliary_artifact_ids: Vec<String>,

    pub record_count: usize,
}

/// Failure to fit a sizing equation.
#[derive(Debug, thiserror::Error)]
pub enum FitError {
    #[error(
        "unknown observed quantity {0:?}; use attributed-bytes, host-bytes, total-memory-use, vllm.<fact>, or engine.<parameter>"
    )]
    UnknownQuantity(String),

    #[error("sizing fit is invalid")]
    Sizing(#[source] anyhow::Error),

    #[error("engine kind of model configuration {configuration_id:?} is not supported")]
    UnsupportedEngineKind { configuration_id: String },

    #[error("sizing fit is unsolvable: {cause}; {}", solvable_hint(.solvable))]
    Unsolvable {
        cause: UnsolvableCause,
        /// Parameters, in order, that the same fit points determine.
        solvable: Vec<String>,
    },

    #[error("fitted parameter {parameter:?} is negative ({value})")]
    NegativeParameter { parameter: String, value: f64 },

    #[error("series {0:?} must be `all`, `none`, or comma-separated auxiliary artifact ids")]
    InvalidSeries(String),

    #[error("series `all` cannot be combined with named series")]
    AllWithNamedSeries,

    #[error(
        "series {series:?} names {unknown}, which configuration {configuration_id:?} cannot realize"
    )]
    UnrealizableSeries {
        configuration_id: String,
        series: String,
        unknown: String,
    },

    #[error(
        "no telemetry record matches {selection}; refusing to fit a different series ({custom_argument_record_count} matching records with custom arguments were skipped)"
    )]
    NoMatchingRecords {
        selection: String,
        custom_argument_record_count: usize,
    },

    #[error(
        "every matching record was left out of the fit: {}",
        distinct_reasons(.skipped)
    )]
    NoUsableRecords {
        /// Each matching record with the reason it was left out.
        skipped: Vec<SkippedRecord>,
    },

    #[error(
        "a sizing check evaluates a catalog estimate's stored constants, so it takes no inline equation or fitted parameter"
    )]
    CheckRequiresStoredEstimate,
}

/// Fits the request's parameters from the launch and memory lines: one joint solution, a fit per
/// group of option choices, and the constants proposed for the binding, with residuals, margin, and
/// growth.
pub fn fit(
    catalog: &Catalog,
    request: &FitRequest,
    lines: &[RecordLine],
) -> Result<FitReport, FitError> {
    let (readings, unpaired) = launch_readings(lines);
    fit_selected(catalog, request, &readings, unpaired, None)
}

fn fit_selected(
    catalog: &Catalog,
    request: &FitRequest,
    readings: &[LaunchReading<'_>],
    unpaired: Vec<SkippedRecord>,
    strict: Option<&str>,
) -> Result<FitReport, FitError> {
    let equation = match &request.equation {
        FitEquation::Estimate(resource) => SizingFitEquation::Estimate(resource),
        FitEquation::Inline(equation) => SizingFitEquation::Inline(equation),
    };
    let picked = match strict {
        Some(release) => {
            let profile = &readings
                .first()
                .and_then(LaunchReading::inputs)
                .ok_or_else(|| FitError::NoUsableRecords {
                    skipped: Vec::new(),
                })?
                .profile_id;
            catalog
                .pick_engine_release(&CatalogModelId(request.model_id.clone()), profile, release)
                .map_err(|error| FitError::Sizing(error.into()))?
        }
        None => EngineReleasePick::default(),
    };
    let target = fit_target_on_release(catalog, request, equation, &request.parameters, &picked)?;
    let mut selection = select_target(
        catalog,
        request,
        target,
        readings,
        unpaired,
        strict.is_some(),
    )?;
    let (mut evaluated, mut skipped) = evaluate_records(&selection, &request.observed);
    if evaluated.is_empty() {
        return Err(FitError::NoUsableRecords { skipped });
    }
    let mut fit_records = if strict.is_some() {
        evaluated
            .iter()
            .map(|(reading, _)| readings::key_of(reading.key))
            .collect()
    } else {
        evidence::fit_launches(&selection, &evaluated, &mut skipped)
    };
    if fit_records.is_empty() {
        if skipped.is_empty() {
            for (reading, _) in &evaluated {
                skipped.push(SkippedRecord {
                    record_id: reading.record_id.to_owned(),
                    reason: format!(
                        "{} is a diagnostic observation, not a fit point",
                        reading.kind.name()
                    ),
                });
            }
        }
        return Err(FitError::NoUsableRecords { skipped });
    }
    if strict.is_some() && fit_records.len() != readings.len() {
        return Err(FitError::NoUsableRecords { skipped });
    }
    // A default parameter no fit point exercises, such as the slope of an option choice no record
    // made, keeps its stored value instead of making the fit unsolvable.
    let mut unfitted_parameters = Vec::new();
    if request.parameters.is_empty() && strict.is_none() {
        let unknowns = selection.target.model.unknowns().to_vec();
        let (without_data, with_data): (Vec<_>, Vec<_>) =
            unknowns.iter().enumerate().partition(|(column, _)| {
                fit_points(&evaluated, &fit_records).all(|point| point.coefficients[*column] == 0.0)
            });
        if !without_data.is_empty() && !with_data.is_empty() {
            let fitted = with_data
                .into_iter()
                .map(|(_, name)| name.clone())
                .collect::<Vec<_>>();
            selection.target = fit_target_on_release(catalog, request, equation, &fitted, &picked)?;
            (evaluated, skipped) = evaluate_records(&selection, &request.observed);
            fit_records = evidence::fit_launches(&selection, &evaluated, &mut skipped);
            if fit_records.is_empty() {
                return Err(FitError::NoUsableRecords { skipped });
            }
            unfitted_parameters = without_data
                .into_iter()
                .map(|(_, name)| name.clone())
                .collect();
        }
    }

    let model = &selection.target.model;
    let configuration = &selection.target.configuration;
    let rows = fit_points(&evaluated, &fit_records)
        .map(|point| solve::Row {
            target: point.target(),
            coefficients: point.coefficients.clone(),
        })
        .collect::<Vec<_>>();
    let parameters = model
        .unknowns()
        .iter()
        .cloned()
        .zip(solve::solve(model.unknowns(), &rows)?)
        .collect::<BTreeMap<_, _>>();

    let mut points = Vec::new();
    for (reading, point) in &evaluated {
        match predict(model, configuration, &parameters, reading) {
            Ok(predicted) => points.push(point_report(
                reading,
                &point.choices,
                is_fit_point(reading, &fit_records),
                point.observed,
                predicted,
            )),
            Err(reason) => skipped.push(SkippedRecord {
                record_id: reading.record_id.to_owned(),
                reason,
            }),
        }
    }
    let largest_under_prediction = points
        .iter()
        .filter(|point| point.residual > 0)
        .max_by_key(|point| point.residual)
        .cloned();

    let default_choices = model.group(&default_option_values(configuration)).ok();
    let groups = groups::fit_groups(
        model.unknowns(),
        &evaluated
            .iter()
            .map(|(reading, point)| (point, is_fit_point(reading, &fit_records)))
            .collect::<Vec<_>>(),
        default_choices.as_ref(),
    );
    // Follow-up readings can widen this fit's margin only when tied to one of its launches.
    let proposal_readings = evaluated
        .iter()
        .filter(|(reading, _)| fit_records.contains(&readings::key_of(reading.key)))
        .collect::<Vec<_>>();
    let proposal = proposal::propose(&proposal::ProposalInputs {
        target: &selection.target,
        hardware_class_id: &request.hardware_class_id,
        binding_id: &request.binding_id,
        groups: &groups,
        default_parameters: &default_parameters(model, configuration, &evaluated),
        evaluated: &proposal_readings,
    });
    Ok(FitReport {
        observed: request.observed.name(),
        point_count: rows.len(),
        unfitted_parameters,
        joint: JointFit {
            parameters,
            residuals_by_accelerator: residual_summaries(&points),
            points,
            largest_under_prediction,
        },
        groups,
        proposal,
        // Legacy peaks lack engine facts and may not evaluate. Controlled readings still need to
        // pass eligibility checks before they can inform growth.
        warm_growth: warm_growth(
            selection.matching.iter().copied().filter(|reading| {
                !reading.controlled() || fit_admission(reading, &selection).is_ok()
            }),
            &fit_records,
            &request.observed,
        ),
        incomplete_start_peaks: selection
            .matching
            .iter()
            .copied()
            .filter_map(|reading| {
                fit_admission(reading, &selection).ok()?;
                IncompleteStartPeak::from_reading(reading)
            })
            .collect(),
        skipped,
        series: selection.series,
        defaulted_options: defaulted_options(
            configuration,
            evaluated.iter().map(|(reading, _)| *reading),
        ),
        custom_argument_records: selection.custom_argument_records,
        capped_at_maximum_context: capped_at_maximum_context(
            evaluated.iter().map(|(reading, _)| *reading),
        ),
    })
}

/// The catalog sizing a request names and the readings it reads.
struct Selection<'a> {
    target: SizingFitTarget,
    matching: Vec<&'a LaunchReading<'a>>,

    /// Records of the selection left out before they are evaluated, with the reason: simulated
    /// launches, and those on an engine release that shares no sizing with the target's.
    left_out: Vec<SkippedRecord>,

    /// Whether the configuration's engine path takes more memory after it is ready.
    grows_after_ready: bool,

    /// Whether the configuration's engine takes more memory after it is ready in full GPU.
    full_gpu_grows_after_ready: bool,
    series: SeriesReport,
    custom_argument_records: Vec<CustomArgumentRecord>,
}

/// Resolves the request's catalog sizing, then keeps the readings of its model configuration,
/// hardware class, binding and selected series, on an engine release sharing the target's sizing.
fn select<'a>(
    catalog: &Catalog,
    request: &FitRequest,
    equation: SizingFitEquation<'_>,
    unknowns: &[String],
    readings: &'a [LaunchReading<'a>],
    unpaired: Vec<SkippedRecord>,
) -> Result<Selection<'a>, FitError> {
    let target = fit_target(catalog, request, equation, unknowns)?;
    select_target(catalog, request, target, readings, unpaired, false)
}

fn select_target<'a>(
    catalog: &Catalog,
    request: &FitRequest,
    target: SizingFitTarget,
    readings: &'a [LaunchReading<'a>],
    unpaired: Vec<SkippedRecord>,
    strict: bool,
) -> Result<Selection<'a>, FitError> {
    let binding_auxiliaries = target
        .binding
        .auxiliary_artifact_ids
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    let realizable = selectable_auxiliary_artifact_sets(target.engine_kind, &target.configuration)
        .ok_or_else(|| FitError::UnsupportedEngineKind {
            configuration_id: request.configuration_id.clone(),
        })?
        .into_iter()
        .collect::<BTreeSet<_>>();
    let accepted = accepted_series(&request.series, &realizable, &request.configuration_id)?;
    let mut resolved = accepted
        .iter()
        .cloned()
        .map(|series| (series, 0_usize))
        .collect::<BTreeMap<_, _>>();
    let mut ignored = BTreeMap::<BTreeSet<String>, usize>::new();
    let mut unmatched_record_count = 0;
    let mut matching = Vec::new();
    let mut custom_argument_records = Vec::new();
    let mut left_out = unpaired;
    for reading in readings {
        let Some(inputs) = reading.inputs() else {
            continue;
        };
        if inputs.model_id != request.model_id
            || inputs.configuration_id != request.configuration_id
            || inputs.model_artifact_id != target.binding.model_artifact_id
        {
            continue;
        }
        if inputs.hardware_class_id != request.hardware_class_id {
            if reading.controlled() {
                left_out.push(SkippedRecord {
                    record_id: reading.record_id.to_owned(),
                    reason: format!(
                        "hardware class {:?} does not match {:?}",
                        inputs.hardware_class_id, request.hardware_class_id
                    ),
                });
            }
            continue;
        }
        if !request.include_simulated_records && reading.simulated() {
            left_out.push(SkippedRecord {
                record_id: reading.record_id.to_owned(),
                reason: "simulated launch, whose readings are its own estimate rather than a measurement"
                    .to_owned(),
            });
            continue;
        }
        if !strict
            && !catalog.shares_sizing(
                &request.model_id,
                &request.configuration_id,
                &target.engine_release_id,
                &inputs.engine_release_id,
            )
        {
            left_out.push(SkippedRecord {
                record_id: reading.record_id.to_owned(),
                reason: format!(
                    "engine release {:?} shares no sizing with {:?} for this configuration",
                    inputs.engine_release_id, target.engine_release_id
                ),
            });
            continue;
        }
        if !request.include_custom_argument_records && !inputs.custom_argument_tokens.is_empty() {
            custom_argument_records.push(CustomArgumentRecord {
                record_id: reading.record_id.to_owned(),
                custom_argument_tokens: safe_custom_argument_tokens(
                    EngineKind::try_from(target.engine_kind).unwrap_or_default(),
                    &inputs.custom_argument_tokens,
                ),
            });
            continue;
        }
        let realized = inputs
            .auxiliary_artifact_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        let Some(added) = added_artifacts(&realized, &binding_auxiliaries) else {
            unmatched_record_count += 1;
            continue;
        };
        if accepted.contains(&added) {
            *resolved.entry(added).or_insert(0) += 1;
            matching.push(reading);
        } else if realizable.contains(&added) {
            *ignored.entry(added).or_insert(0) += 1;
        } else {
            unmatched_record_count += 1;
        }
    }
    if matching.is_empty() && !left_out.is_empty() {
        return Err(FitError::NoUsableRecords { skipped: left_out });
    }
    if matching.is_empty() {
        return Err(FitError::NoMatchingRecords {
            selection: accepted_series_label(&accepted),
            custom_argument_record_count: custom_argument_records.len(),
        });
    }
    Ok(Selection {
        grows_after_ready: EngineContext::configuration_grows_after_ready(
            target.engine_kind,
            &target.configuration,
        ),
        full_gpu_grows_after_ready: EngineContext::full_gpu_grows_after_ready(target.engine_kind),
        target,
        matching,
        left_out,
        series: SeriesReport {
            mode: request.series.mode(),
            read: series_records(resolved),
            ignored: series_records(ignored),
            unmatched_record_count,
        },
        custom_argument_records,
    })
}

fn fit_target(
    catalog: &Catalog,
    request: &FitRequest,
    equation: SizingFitEquation<'_>,
    unknowns: &[String],
) -> Result<SizingFitTarget, FitError> {
    fit_target_on_release(
        catalog,
        request,
        equation,
        unknowns,
        &EngineReleasePick::default(),
    )
}

fn fit_target_on_release(
    catalog: &Catalog,
    request: &FitRequest,
    equation: SizingFitEquation<'_>,
    unknowns: &[String],
    picked: &EngineReleasePick,
) -> Result<SizingFitTarget, FitError> {
    let extra_symbols = VllmFact::ALL
        .into_iter()
        .map(|fact| fact.symbol().to_owned())
        .collect::<Vec<_>>();
    catalog
        .sizing_fit_on_release(
            &request.model_id,
            &request.configuration_id,
            &request.hardware_class_id,
            &request.binding_id,
            equation,
            unknowns,
            &extra_symbols,
            picked,
        )
        .map_err(|error| FitError::Sizing(anyhow::Error::new(error)))
}

/// One selected reading with its evaluated point.
type Evaluated<'a> = (&'a LaunchReading<'a>, EvaluatedPoint);

/// Evaluates every selected reading, keeping the reason for each one that does not evaluate.
fn evaluate_records<'a>(
    selection: &Selection<'a>,
    observed: &ObservedQuantity,
) -> (Vec<Evaluated<'a>>, Vec<SkippedRecord>) {
    let mut evaluated = Vec::new();
    let mut skipped = selection.left_out.clone();
    for reading in selection.matching.iter().copied() {
        let admitted = fit_admission(reading, selection);
        if admitted.is_ok() && reading.incomplete_start_peak().is_some() {
            continue;
        }
        match admitted.and_then(|()| {
            evaluate(
                &selection.target.model,
                &selection.target.configuration,
                observed,
                reading,
            )
        }) {
            Ok(point) => evaluated.push((reading, point)),
            Err(reason) => skipped.push(SkippedRecord {
                record_id: reading.record_id.to_owned(),
                reason,
            }),
        }
    }
    (evaluated, skipped)
}

fn fit_points<'a>(
    evaluated: &'a [Evaluated<'_>],
    fit_records: &'a BTreeSet<KeyOf>,
) -> impl Iterator<Item = &'a EvaluatedPoint> {
    evaluated
        .iter()
        .filter(|(reading, _)| is_fit_point(reading, fit_records))
        .map(|(_, point)| point)
}

/// Every option's configuration default, the choices a deployment makes unless it overrides them.
fn default_option_values(configuration: &ModelEngineConfiguration) -> Vec<ModelOptionValues> {
    configuration
        .options
        .iter()
        .filter_map(|option| option.default_values.clone())
        .collect()
}

/// Fitted parameters the configuration's default choices use: those with a non-zero coefficient
/// when the first evaluated reading's inputs are taken at the default option values.
fn default_parameters(
    model: &SizingFitModel,
    configuration: &ModelEngineConfiguration,
    evaluated: &[Evaluated<'_>],
) -> BTreeSet<String> {
    let Some((reading, _)) = evaluated.first() else {
        return BTreeSet::new();
    };
    let (engine_values, _) = record_inputs(configuration, reading);
    let Ok(Some(point)) = model.point(
        &engine_values,
        &default_option_values(configuration),
        &fact_values(reading),
    ) else {
        return BTreeSet::new();
    };
    model
        .unknowns()
        .iter()
        .zip(point.coefficients)
        .filter(|(_, coefficient)| *coefficient != 0)
        .map(|(name, _)| name.clone())
        .collect()
}

/// The readings evaluated at the configuration's default for options they carry no value for.
fn defaulted_options<'a>(
    configuration: &ModelEngineConfiguration,
    readings: impl Iterator<Item = &'a LaunchReading<'a>>,
) -> Vec<DefaultedOptions> {
    readings
        .filter_map(|reading| {
            let option_ids = defaulted_option_ids(configuration, reading);
            (!option_ids.is_empty()).then(|| DefaultedOptions {
                record_id: reading.record_id.to_owned(),
                option_ids,
            })
        })
        .collect()
}

/// Series the selection reads, refusing a named series the configuration cannot realize.
fn accepted_series(
    selection: &SeriesSelection,
    realizable: &BTreeSet<BTreeSet<String>>,
    configuration_id: &str,
) -> Result<BTreeSet<BTreeSet<String>>, FitError> {
    match selection {
        SeriesSelection::Declared => Ok(BTreeSet::from([BTreeSet::new()])),
        SeriesSelection::AllRealizable => Ok(realizable.clone()),
        SeriesSelection::Named(named) => named
            .iter()
            .map(|series| {
                if realizable.contains(series) {
                    return Ok(series.clone());
                }
                let realizable_artifacts = realizable.iter().flatten().collect::<BTreeSet<_>>();
                let unknown = series
                    .iter()
                    .filter(|artifact| !realizable_artifacts.contains(artifact))
                    .cloned()
                    .collect::<Vec<_>>();
                Err(FitError::UnrealizableSeries {
                    configuration_id: configuration_id.to_owned(),
                    series: series_label(series),
                    unknown: if unknown.is_empty() {
                        "no combination of its option realizations".to_owned()
                    } else {
                        unknown.join(", ")
                    },
                })
            })
            .collect(),
    }
}

/// The auxiliary artifacts a record's realized set adds to the binding's declared set.
fn added_artifacts(
    realized: &BTreeSet<String>,
    declared: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    declared
        .is_subset(realized)
        .then(|| realized.difference(declared).cloned().collect())
}

/// Reserved series argument selecting every series a binding can realize.
const SERIES_ALL: &str = "all";

/// Reserved series argument selecting the series that adds no option-selected artifact.
const SERIES_NONE: &str = "none";

/// One series argument: the `all` keyword, or the artifacts a named series adds.
enum SeriesArgument {
    All,

    Named(BTreeSet<String>),
}

/// Parses one series argument, reserving `all` and `none` for the selection grammar.
fn parse_series(value: &str) -> Result<SeriesArgument, FitError> {
    if value == SERIES_ALL {
        return Ok(SeriesArgument::All);
    }
    if value == SERIES_NONE {
        return Ok(SeriesArgument::Named(BTreeSet::new()));
    }
    let mut artifacts = BTreeSet::new();
    for artifact in value.split(',') {
        if artifact.is_empty() {
            return Err(FitError::InvalidSeries(value.to_owned()));
        }
        artifacts.insert(artifact.to_owned());
    }
    Ok(SeriesArgument::Named(artifacts))
}

/// Renders each series with the number of records read for it.
fn series_records(counts: BTreeMap<BTreeSet<String>, usize>) -> Vec<SeriesRecords> {
    counts
        .into_iter()
        .map(|(series, record_count)| SeriesRecords {
            auxiliary_artifact_ids: series.into_iter().collect(),
            record_count,
        })
        .collect()
}

/// Renders the series a selection looked for, so a failure names them.
fn accepted_series_label(accepted: &BTreeSet<BTreeSet<String>>) -> String {
    format!(
        "the series {}",
        accepted
            .iter()
            .map(series_label)
            .collect::<Vec<_>>()
            .join(" ")
    )
}

/// Renders one series as the auxiliary artifacts it adds.
fn series_label(series: &BTreeSet<String>) -> String {
    format!("[{}]", series.iter().cloned().collect::<Vec<_>>().join(","))
}

/// One record's equation row, observed value, option choices and total context.
struct EvaluatedPoint {
    observed: u64,
    constant: f64,
    coefficients: Vec<f64>,
    choices: BTreeMap<String, String>,
    total_context: Option<u64>,
    request_cap: Option<u64>,
}

impl EvaluatedPoint {
    /// The observed value the fitted parameters must explain once the known terms are removed.
    fn target(&self) -> f64 {
        self.observed as f64 - self.constant
    }
}

fn evaluate(
    model: &SizingFitModel,
    configuration: &ModelEngineConfiguration,
    observed: &ObservedQuantity,
    reading: &LaunchReading<'_>,
) -> Result<EvaluatedPoint, String> {
    if reading.controlled()
        && reading.unified()
        && *observed == ObservedQuantity::AttributedBytes
        && reading
            .launch
            .memory_method
            .as_ref()
            .is_none_or(|method| method.gpu_scope() != record::AttributedScope::ProcessTree)
    {
        return Err(
            "accelerator-only bytes do not measure controlled unified memory; use total-memory-use"
                .to_owned(),
        );
    }
    if reading.unified() && *observed == ObservedQuantity::HostBytes {
        return Err(
            "host memory is part of a unified pool's total use; use total-memory-use".to_owned(),
        );
    }
    let value = observed
        .value(reading)
        .ok_or_else(|| format!("record has no {}", observed.name()))?;
    let (engine_values, option_values) = record_inputs(configuration, reading);
    let describe = |error| format!("{:#}", anyhow::Error::new(error));
    let point = model
        .point(&engine_values, &option_values, &fact_values(reading))
        .map_err(describe)?
        .ok_or_else(|| "the estimate is unavailable for these inputs".to_owned())?;
    Ok(EvaluatedPoint {
        observed: value,
        constant: point.constant as f64,
        coefficients: point
            .coefficients
            .into_iter()
            .map(|value| value as f64)
            .collect(),
        choices: model.group(&option_values).map_err(describe)?,
        total_context: total_context(reading),
        request_cap: if matches!(reading.kind, ReadingKind::Window | ReadingKind::Active)
            && total_context(reading).is_none()
        {
            reading
                .launch
                .startup
                .as_ref()
                .and_then(|s| s.started_context.as_ref())
                .and_then(|s| s.context_tokens_per_request)
        } else {
            None
        },
    })
}

fn predict(
    model: &SizingFitModel,
    configuration: &ModelEngineConfiguration,
    solution: &BTreeMap<String, u64>,
    reading: &LaunchReading<'_>,
) -> Result<u64, String> {
    let (engine_values, option_values) = record_inputs(configuration, reading);
    model
        .predict(
            solution,
            &engine_values,
            &option_values,
            &fact_values(reading),
        )
        .map_err(|error| format!("{:#}", anyhow::Error::new(error)))
}

/// Whether the reading can be compared with the launch's estimate at all.
fn admit(reading: &LaunchReading<'_>, verified_request_cap: bool) -> Result<(), String> {
    reading.reading.as_ref().map_err(Clone::clone)?;
    if reading.kind == ReadingKind::Scenario
        && ((!verified_request_cap && total_context(reading).is_none_or(|tokens| tokens == 0))
            || reading
                .inputs()
                .is_none_or(|inputs| inputs.memory_mode() == record::MemoryMode::Unspecified))
    {
        return Err(
            "controlled scenario has no known launch memory mode or total context".to_owned(),
        );
    }
    if let LayerPlacement::Partial { off_gpu, count } = reading.layer_placement() {
        return Err(format!(
            "llama.cpp start left {off_gpu} of {count} layers off the GPU, so its GPU memory is not what its context needs there"
        ));
    }
    if reading.is_full_gpu() && reading.started_total_context().is_none() {
        return Err("full GPU record has no total context its engine started with".to_owned());
    }
    Ok(())
}

fn fit_admission(reading: &LaunchReading<'_>, selection: &Selection<'_>) -> Result<(), String> {
    admit(reading, false)?;
    if let Some(reason) = growth_exclusion(reading, selection) {
        return Err(reason.to_owned());
    }
    if let Some(reason) = &reading.scenario_exclusion {
        return Err(reason.clone());
    }
    Ok(())
}

fn growth_exclusion(
    reading: &LaunchReading<'_>,
    selection: &Selection<'_>,
) -> Option<&'static str> {
    // Only strict selection constructs these readings after verifying the applied cap and slots.
    if matches!(reading.kind, ReadingKind::Active | ReadingKind::Window)
        && !reading.is_full_gpu()
        && EngineContext::configuration_request_cap_only(
            selection.target.engine_kind,
            &selection.target.configuration,
        )
    {
        return (!loaded_request_window(reading)).then_some(
            "shared context fit requires verified load within one percent of a full request window",
        );
    }
    if selection.grows_after_ready {
        Some(
            "record of an engine path that takes more memory after it is ready, so its memory at ready is not what its context needs",
        )
    } else if reading.is_full_gpu() && selection.full_gpu_grows_after_ready {
        Some(
            "full GPU record of an engine whose context pool grows into free memory after it is ready, so its memory at ready is not what its context needs",
        )
    } else {
        None
    }
}

/// A short prompt cannot measure the cost of backing a growing window. Allow a small
/// gap for the final stop and prompt framing, using joint depth only inside verified activity.
fn loaded_request_window(reading: &LaunchReading<'_>) -> bool {
    let Some(cap) = reading
        .launch
        .startup
        .as_ref()
        .and_then(|startup| startup.started_context.as_ref())
        .and_then(|started| started.context_tokens_per_request)
        .filter(|cap| *cap > 0)
    else {
        return false;
    };
    let Some(scenario) = reading.scenario else {
        return false;
    };
    let depth = match reading.kind {
        ReadingKind::Active => scenario.active.as_ref().and_then(|active| {
            active
                .requests
                .iter()
                .map(|request| {
                    request
                        .context_tokens
                        .filter(|tokens| *tokens <= cap)
                        .map(u128::from)
                })
                .sum::<Option<u128>>()
        }),
        ReadingKind::Window => scenario
            .observed
            .as_ref()
            .filter(|load| load.most_at_once == 1 && load.largest_context_tokens <= cap)
            .map(|load| u128::from(load.largest_context_tokens)),
        _ => None,
    };
    depth.is_some_and(|tokens| tokens * 100 >= u128::from(cap) * 99)
}

/// A reading's engine parameter values and option values, as the catalog evaluates them, completed
/// with the configuration's defaults for the options the launch carries no value for. A full GPU
/// launch's total context is the one its engine started with.
/// Scenario memory is compared with the engine's recorded allocation inputs. Requested load and
/// achieved peaks describe the scenario, not its allocation or simultaneous token count.
fn record_inputs(
    configuration: &ModelEngineConfiguration,
    reading: &LaunchReading<'_>,
) -> (ParameterValues, Vec<ModelOptionValues>) {
    let (mut engine_values, mut option_values) = reading
        .inputs()
        .map(|inputs| {
            (
                ParameterValues {
                    values: inputs
                        .engine_parameter_values
                        .iter()
                        .map(catalog_engine_value)
                        .collect(),
                },
                inputs
                    .option_values
                    .iter()
                    .map(catalog_option_values)
                    .collect::<Vec<_>>(),
            )
        })
        .unwrap_or_default();
    if reading.is_full_gpu()
        && let Some(started) = reading.started_total_context()
    {
        engine_values
            .values
            .retain(|value| value.parameter_id != TOTAL_CONTEXT_PARAMETER_ID);
        engine_values.values.push(ParameterValue {
            parameter_id: TOTAL_CONTEXT_PARAMETER_ID.to_owned(),
            value: Some(parameter_value::Value::UnsignedInteger(started)),
        });
    }
    let defaulted = defaulted_option_ids(configuration, reading);
    option_values.extend(
        configuration
            .options
            .iter()
            .filter(|option| defaulted.contains(&option.option_id))
            .filter_map(|option| option.default_values.clone()),
    );
    (engine_values, option_values)
}

/// A recorded engine parameter value as the catalog holds it; a choice is the catalog's string.
fn catalog_engine_value(value: &record::ParameterValue) -> ParameterValue {
    ParameterValue {
        parameter_id: value.parameter_id.clone(),
        value: value.value.as_ref().map(|value| match value {
            record::parameter_value::Value::Boolean(value) => {
                parameter_value::Value::Boolean(*value)
            }
            record::parameter_value::Value::UnsignedInteger(value) => {
                parameter_value::Value::UnsignedInteger(*value)
            }
            record::parameter_value::Value::Choice(value) => {
                parameter_value::Value::String(value.clone())
            }
        }),
    }
}

/// A recorded option's values as the catalog holds them; a choice is the catalog's string.
fn catalog_option_values(option: &record::OptionValues) -> ModelOptionValues {
    ModelOptionValues {
        option_id: option.option_id.clone(),
        values: option
            .values
            .iter()
            .map(|value| ModelOptionParameterValue {
                parameter_id: value.parameter_id.clone(),
                value: value.value.as_ref().map(|value| match value {
                    record::parameter_value::Value::Boolean(value) => {
                        model_option_parameter_value::Value::Boolean(*value)
                    }
                    record::parameter_value::Value::UnsignedInteger(value) => {
                        model_option_parameter_value::Value::UnsignedInteger(*value)
                    }
                    record::parameter_value::Value::Choice(value) => {
                        model_option_parameter_value::Value::String(value.clone())
                    }
                }),
            })
            .collect(),
    }
}

/// Options of the configuration the launch carries no value for, in declaration order. Launches
/// always carry every option they resolved, so a missing one was declared afterwards.
fn defaulted_option_ids(
    configuration: &ModelEngineConfiguration,
    reading: &LaunchReading<'_>,
) -> Vec<String> {
    let recorded = reading
        .inputs()
        .map(|inputs| inputs.option_values.as_slice())
        .unwrap_or_default();
    configuration
        .options
        .iter()
        .filter(|option| {
            !recorded
                .iter()
                .any(|values| values.option_id == option.option_id)
        })
        .map(|option| option.option_id.clone())
        .collect()
}

fn fact_values(reading: &LaunchReading<'_>) -> BTreeMap<String, u64> {
    let Some(figures) = reading.vllm_figures() else {
        return BTreeMap::new();
    };
    VllmFact::ALL
        .into_iter()
        .filter_map(|fact| Some((fact.symbol().to_owned(), fact.value(figures)?)))
        .collect()
}

fn point_report(
    reading: &LaunchReading<'_>,
    choices: &BTreeMap<String, String>,
    fitted: bool,
    observed: u64,
    predicted: u64,
) -> FitPointReport {
    let (owner_id, generation) = reading.realization();
    FitPointReport {
        record_id: reading.record_id.to_owned(),
        owner_id,
        generation,
        launch_key: reading.key.clone(),
        node_id: reading.node_id(),
        accelerator: reading.accelerator(),
        kind: reading.kind.name(),
        scenario: reading.scenario.cloned(),
        total_context: reading
            .controlled()
            .then(|| total_context(reading))
            .flatten(),
        choices: choices.clone(),
        fitted,
        observed,
        predicted,
        residual: signed_difference(observed, predicted),
    }
}

/// The record ids of the readings whose full GPU start stopped at the model's maximum context, each
/// once in reading order.
fn capped_at_maximum_context<'a>(
    readings: impl Iterator<Item = &'a LaunchReading<'a>>,
) -> Vec<String> {
    let mut capped = Vec::<String>::new();
    for reading in readings.filter(|reading| reading.capped_at_maximum_context()) {
        if !capped
            .iter()
            .any(|record_id| record_id == reading.record_id)
        {
            capped.push(reading.record_id.to_owned());
        }
    }
    capped
}

/// The total context a reading's memory holds: the one its engine started with in full GPU, else
/// its launch's total context engine value, when it carries one.
fn total_context(reading: &LaunchReading<'_>) -> Option<u64> {
    if reading.is_full_gpu() {
        return reading.started_total_context();
    }
    reading
        .inputs()?
        .engine_parameter_values
        .iter()
        .find(|value| value.parameter_id == TOTAL_CONTEXT_PARAMETER_ID)
        .and_then(|value| match value.value {
            Some(record::parameter_value::Value::UnsignedInteger(value)) => Some(value),
            _ => None,
        })
}

/// `left - right`, saturated to the signed range.
fn signed_difference(left: u64, right: u64) -> i64 {
    (i128::from(left) - i128::from(right)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// The distinct reasons records were left out, in first-seen order.
fn distinct_reasons(skipped: &[SkippedRecord]) -> String {
    let mut reasons = Vec::<&str>::new();
    for record in skipped {
        if !reasons.contains(&record.reason.as_str()) {
            reasons.push(&record.reason);
        }
    }
    reasons.join("; ")
}

fn solvable_hint(solvable: &[String]) -> String {
    if solvable.is_empty() {
        "no parameter can be fitted from these points".to_owned()
    } else {
        format!("fitting only {} would solve it", solvable.join(", "))
    }
}

fn residual_summaries(points: &[FitPointReport]) -> BTreeMap<String, ResidualSummary> {
    let mut by_accelerator = BTreeMap::<String, Vec<i64>>::new();
    for point in points {
        by_accelerator
            .entry(point.accelerator.clone())
            .or_default()
            .push(point.residual);
    }
    by_accelerator
        .into_iter()
        .filter_map(|(accelerator, residuals)| {
            Some((accelerator, ResidualSummary::of(&residuals)?))
        })
        .collect()
}

fn warm_growth<'a>(
    readings: impl Iterator<Item = &'a LaunchReading<'a>>,
    fit_records: &BTreeSet<KeyOf>,
    observed: &ObservedQuantity,
) -> WarmGrowthReport {
    let mut launches = fit_records
        .iter()
        .map(|key| (key.clone(), (None, None)))
        .collect::<BTreeMap<KeyOf, (Option<u64>, Option<u64>)>>();
    for reading in readings {
        if matches!(reading.kind, ReadingKind::StartPeak | ReadingKind::Ready) {
            continue;
        }
        let bytes = if *observed == ObservedQuantity::HostBytes {
            reading.owned_host_bytes()
        } else if reading.controlled() && reading.unified() {
            reading.total_memory_use().map(|reading| reading.bytes)
        } else {
            reading.attributed_bytes()
        };
        let Some((fit_point, later)) = launches.get_mut(&readings::key_of(reading.key)) else {
            continue;
        };
        if is_fit_point(reading, fit_records) {
            *fit_point = bytes;
        }
        // The reading at ready says nothing of memory taken after it.
        if reading.kind != ReadingKind::Startup {
            *later = (*later).max(bytes);
        }
    }
    WarmGrowthReport::new(
        launches
            .into_iter()
            .map(
                |((deployment_id, lifecycle_generation, engine_start), (fit_point, later))| {
                    let key = record::LaunchKey {
                        deployment_id,
                        lifecycle_generation,
                        engine_start,
                    };
                    RealizationGrowth::new(key, fit_point, later)
                },
            )
            .collect(),
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod custom_argument_tests;
