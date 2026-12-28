//! Strict offline sizing comparisons against an explicit experiment manifest.
//!
//! Training and checking use the same named observations and eligibility rules. Each cell keeps
//! its evidence decision even when another cell is missing or contradicts the candidate.

use std::collections::BTreeMap;

use dotcore_catalog::{Catalog, HOST_MEMORY_RESOURCE};
use dotcore_proto::dotcore::telemetry::record::v1::{
    CapacityPolicy, CapacityPoolKind, DevelopmentLoad, DevelopmentScenario, EngineCacheState,
    LaunchInputs, LaunchKey, LaunchTimeSpan, Machine, MemoryMethod, MemoryPeak, MemoryQuantity,
    OptionValues, ParameterValue, RecordLine, StartedContext, Startup, StartupBound,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    FitEquation, FitReport, FitRequest, ObservedQuantity,
    candidate::{CandidateEvaluation, CandidateTarget, SizingCandidate},
    fit_selected,
};
use selection::select_cells;

mod allowance;
mod scoring;
mod selection;
pub mod serving;
mod startup;

#[cfg(test)]
pub(super) mod tests;

/// Selects the eligible observations without solving an equation.
pub(super) fn selection_report(
    catalog: &Catalog,
    manifest: &EvidenceManifest,
    lines: &[RecordLine],
) -> EvidenceReport {
    select_cells(catalog, manifest, lines).0
}

pub(super) use scoring::safety_observations;
pub(super) use selection::pool_covered;
pub(super) use startup::judge as startup_observations;

/// The immutable experiment criteria and custody of the attempted cells. No observations belong here.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EvidenceManifest {
    pub target: CandidateTarget,
    pub node_revision: String,
    pub development_build: bool,
    pub engine_artifact_id: String,
    pub engine_cache: EngineCacheState,
    pub memory_method: MemoryMethod,
    pub phase: EvidencePhase,
    pub quantity: EvidenceQuantity,
    pub maximum_skew_ms: u64,
    pub candidate_digest: Option<String>,
    pub training_manifest_digest: Option<String>,
    pub cells: Vec<ExpectedCell>,
}

impl EvidenceManifest {
    /// Identifies the exact experiment criteria and custody needed to reproduce a comparison.
    pub fn digest(&self) -> Result<String, serde_json::Error> {
        let mut digest = Sha256::new();
        digest.update(b"dotcore-sizing-training-manifest-v1\0");
        digest.update(serde_json::to_vec(self)?);
        Ok(hex::encode(digest.finalize()))
    }
}

/// One independent launch at fixed settings and, when applicable, a fixed load target.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExpectedCell {
    pub id: String,
    pub attempt: Option<CellAttempt>,
    pub profile_id: String,
    pub auxiliary_artifact_ids: Vec<String>,
    pub engine_parameter_values: Vec<ParameterValue>,
    pub option_values: Vec<OptionValues>,
    pub started_context: Option<StartedContext>,
    #[serde(default)]
    pub applied_settings: BTreeMap<AppliedSetting, u64>,
    pub load: Option<DevelopmentLoad>,
    pub claims: RequiredClaims,
}

/// Engine-applied settings that can differ from the launch request.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppliedSetting {
    BasaltServingSlots,
    StrataPrefillChunkTokens,
    StrataKvPageBytes,
    StrataKvPageCount,
}
/// The custodian's binding of a cell to one engine start and its original record IDs.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CellAttempt {
    pub launch_key: LaunchKey,
    pub launch_record_id: String,
    pub scenario: Option<ScenarioIdentity>,
    /// Additional memory or request records whose presence the custodian requires.
    #[serde(default)]
    pub serving_record_ids: Vec<String>,
}

/// Identifies a numbered load window by both its sequence and its record ID.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScenarioIdentity {
    pub record_id: String,
    pub number: u32,
}

/// The phase being compared. Each names one kind of window, and missing evidence of one phase
/// never falls back to another.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidencePhase {
    /// An ordinary deployment's reading once it was ready.
    Ready,

    /// The highest reading while a controlled launch's requests were verified to be running.
    Active,

    /// An ordinary deployment's highest reading from Ready until it stopped.
    ReadyToStop,

    /// The highest reading of a controlled launch's whole scenario, whatever ran when it peaked.
    /// The launch is not sampled outside its scenarios, so this is not a Ready to stop peak.
    Scenario,
}

impl EvidencePhase {
    /// Whether the phase reads ordinary deployments rather than controlled launches.
    pub fn is_ordinary(self) -> bool {
        matches!(self, Self::Ready | Self::ReadyToStop)
    }

    /// Whether the peak comes from a whole window, with no evidence of what ran when it occurred.
    fn is_whole_window(self) -> bool {
        matches!(self, Self::ReadyToStop | Self::Scenario)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Active => "active",
            Self::ReadyToStop => "ready_to_stop",
            Self::Scenario => "scenario",
        }
    }
}

/// The quantity the training equation predicts. Conservative safety is evaluated separately.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceQuantity {
    AttributedBytes,

    /// Host memory owned by the workload beside a dedicated GPU. On unified memory it is part of
    /// the synchronized total.
    HostBytes,
    SynchronizedTotal,
}

impl From<EvidenceQuantity> for ObservedQuantity {
    fn from(quantity: EvidenceQuantity) -> Self {
        match quantity {
            EvidenceQuantity::AttributedBytes => Self::AttributedBytes,
            EvidenceQuantity::HostBytes => Self::HostBytes,
            EvidenceQuantity::SynchronizedTotal => Self::TotalMemoryUse,
        }
    }
}

/// Claims required of a holdout, in addition to establishing its selected observation.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct RequiredClaims {
    pub prediction_tolerance_bytes: Option<u64>,
    pub window_safety: bool,
    /// At least one successful completion in a verified serving interval.
    pub serving_requests: bool,
    /// Uninterrupted request summaries from a witnessed opening through termination.
    pub request_continuity: bool,
    pub require_host: bool,
    pub startup_safety: bool,
    pub allowance_support: bool,
    pub projection: Option<CapacityPolicy>,
    pub product_offer: bool,
}

impl RequiredClaims {
    pub(super) fn names(&self) -> impl Iterator<Item = &'static str> {
        [
            (self.prediction_tolerance_bytes.is_some(), "prediction"),
            (self.window_safety || self.require_host, "window_safety"),
            (self.serving_requests, "serving_requests"),
            (self.request_continuity, "request_continuity"),
            (self.startup_safety, "startup_safety"),
            (self.allowance_support, "allowance_support"),
            (self.projection.is_some(), "candidate_projection"),
            (self.product_offer, "product_offer"),
        ]
        .into_iter()
        .filter_map(|(required, name)| required.then_some(name))
    }
}

/// Runs a fit only when every training cell supplied the named eligible observation.
pub fn fit_strict(
    catalog: &Catalog,
    request: &FitRequest,
    manifest: &EvidenceManifest,
    lines: &[RecordLine],
) -> StrictFitReport {
    let (mut evidence, selected) = select_cells(catalog, manifest, lines);
    let target = &manifest.target;
    let observed = ObservedQuantity::from(manifest.quantity);
    if request.model_id != target.model_id
        || request.configuration_id != target.configuration_id
        || request.binding_id != target.binding_id
        || request.hardware_class_id != target.hardware_class_id
        || request.observed != observed
    {
        evidence
            .errors
            .push("fit selection or quantity does not match the manifest".into());
    }
    if manifest.quantity == EvidenceQuantity::HostBytes
        && matches!(&request.equation, FitEquation::Estimate(resource) if resource != HOST_MEMORY_RESOURCE)
    {
        evidence.errors.push(format!(
            "host bytes can only fit the {HOST_MEMORY_RESOURCE} estimate"
        ));
    }
    let mut fit = None;
    if manifest
        .cells
        .iter()
        .any(|cell| cell.claims.names().next().is_some())
    {
        evidence.errors.push(
            "training cells do not score holdout claims; use a separate check manifest".into(),
        );
    }
    if manifest.phase != EvidencePhase::Ready
        && manifest.quantity == EvidenceQuantity::AttributedBytes
        && selected.iter().any(|cell| {
            cell.launch
                .and_then(|launch| launch.machine.as_ref())
                .is_some_and(|machine| machine.gpus.len() > 1)
        })
    {
        evidence.errors.push(
            "separate accelerator maxima cannot provide one observed multi-device fit quantity"
                .into(),
        );
    }
    if evidence.passed() {
        let readings = selected
            .into_iter()
            .filter_map(|cell| cell.reading)
            .collect::<Vec<_>>();
        let mut request = request.clone();
        request.series = super::SeriesSelection::AllRealizable;
        match fit_selected(
            catalog,
            &request,
            &readings,
            Vec::new(),
            Some(&target.engine_release_id),
        ) {
            Ok(mut report) => {
                report.proposal.block.clear();
                if manifest.phase == EvidencePhase::Ready {
                    report.warm_growth = serving::warm_growth(&evidence.cells);
                }
                fit = Some(report);
            }
            Err(error) => {
                if let super::FitError::NoUsableRecords { skipped } = &error {
                    for skipped in skipped {
                        for cell in &mut evidence.cells {
                            if cell
                                .scenario_record_id
                                .as_ref()
                                .or(cell.launch_record_id.as_ref())
                                == Some(&skipped.record_id)
                                || cell.serving_custody.contains_key(&skipped.record_id)
                            {
                                cell.selection = Decision::insufficient(skipped.reason.clone());
                            }
                        }
                    }
                }
                evidence.errors.push(format!("{error:#}"));
            }
        }
    }
    StrictFitReport {
        evidence,
        fit,
        allowance_support: Decision::insufficient(
            "training residuals do not establish a safety allowance",
        ),
    }
}

/// Checks a frozen candidate without loading it as a catalog or claiming an offer was made.
pub fn check_strict(
    catalog: &Catalog,
    candidate: &SizingCandidate,
    manifest: &EvidenceManifest,
    lines: &[RecordLine],
) -> StrictCheckReport {
    check_strict_with_training(catalog, candidate, manifest, None, lines)
}

/// Compares the frozen candidate against independent holdouts and optional pinned training evidence.
pub fn check_strict_with_training(
    catalog: &Catalog,
    candidate: &SizingCandidate,
    manifest: &EvidenceManifest,
    training: Option<&EvidenceManifest>,
    lines: &[RecordLine],
) -> StrictCheckReport {
    check_bound(
        catalog,
        candidate,
        manifest,
        training,
        lines,
        ComparisonPolicy::Records,
    )
}

/// Workloads freeze cell membership before launch. Other comparisons pin the exact record IDs too.
#[derive(Clone, Copy)]
pub(super) enum ComparisonPolicy {
    Records,

    Workload { whole_host: bool },
}

impl ComparisonPolicy {
    /// A host equation can describe only a cache, not the whole dedicated host charge.
    /// Remove that comparison before any pool is scored, retaining independent device evidence.
    pub(super) fn scope_mismatch(self, evaluation: &mut CandidateEvaluation) -> bool {
        let mismatch = matches!(self, Self::Workload { whole_host: false })
            && evaluation.direct_host_prediction
            && evaluation
                .pools
                .iter()
                .any(|p| p.kind == CapacityPoolKind::Device);
        if mismatch {
            evaluation.direct_host_prediction = false;
            evaluation.projection = None;
        }
        mismatch
    }
}

pub(super) fn check_bound(
    catalog: &Catalog,
    candidate: &SizingCandidate,
    manifest: &EvidenceManifest,
    training: Option<&EvidenceManifest>,
    lines: &[RecordLine],
    pin: ComparisonPolicy,
) -> StrictCheckReport {
    let (mut evidence, selected) = select_cells(catalog, manifest, lines);
    let digest = candidate.digest().ok();
    let mut training_report = None;
    if candidate.target != manifest.target
        || digest.is_none()
        || digest.as_ref() != manifest.candidate_digest.as_ref()
    {
        evidence
            .errors
            .push("candidate target or digest does not match the frozen manifest".into());
    } else {
        for ((cell, selection), report) in
            manifest.cells.iter().zip(selected).zip(&mut evidence.cells)
        {
            for claim in cell.claims.names() {
                report.claims.insert(
                    claim,
                    Decision::insufficient("claim has no eligible evidence"),
                );
            }
            if report.claims.is_empty() {
                report.claims.insert(
                    "required_claims",
                    Decision::insufficient("holdout cell declares no claims"),
                );
            }
            if cell.claims.projection == Some(CapacityPolicy::Unspecified) {
                report.claims.insert(
                    "required_claims",
                    Decision::contradicted("projection requires a known capacity policy"),
                );
            }
            let Some(launch) = selection.launch else {
                continue;
            };
            match candidate.evaluate_for_check(catalog, launch) {
                Ok((evaluation, projection_error)) => {
                    scoring::score(
                        &cell.claims,
                        manifest,
                        selection,
                        evaluation,
                        projection_error,
                        pin,
                        report,
                    );
                }
                Err(error) => {
                    report.claims.insert(
                        "candidate",
                        Decision::insufficient(format!("{:#}", anyhow::Error::new(error))),
                    );
                }
            }
        }
        training_report = allowance::apply(
            catalog,
            candidate,
            manifest,
            training,
            lines,
            &mut evidence,
            pin,
        );
    }
    // Actual offers need their own product observation. Stored sizing status does not prove one.
    let target = &manifest.target;
    let catalog_sized = catalog.sizing_status(
        &target.model_id,
        &target.configuration_id,
        &target.hardware_class_id,
        &target.binding_id,
        &target.engine_release_id,
    ) != dotcore_catalog::SizingStatus::NotSized;
    StrictCheckReport {
        evidence,
        candidate_digest: digest,
        training_manifest_digest: training.and_then(|manifest| manifest.digest().ok()),
        training: training_report,
        catalog_sized,
        product_offer: None,
    }
}

/// Selected evidence and, only if every cell qualifies and the equations solve, its fit.
#[derive(Debug, Serialize)]
pub struct StrictFitReport {
    pub evidence: EvidenceReport,
    pub fit: Option<FitReport>,
    pub allowance_support: Decision,
}

/// Holdout verdicts, frozen candidate identity, and separate catalog sizing status.
#[derive(Debug, Serialize)]
pub struct StrictCheckReport {
    pub evidence: EvidenceReport,
    pub training_manifest_digest: Option<String>,
    pub candidate_digest: Option<String>,
    pub catalog_sized: bool,
    pub product_offer: Option<u64>,
    pub training: Option<EvidenceReport>,
}

/// Every expected cell and conflicts in the comparison request.
#[derive(Debug, Serialize)]
pub struct EvidenceReport {
    pub target: CandidateTarget,
    pub node_revision: String,
    pub development_build: bool,
    pub memory_method: MemoryMethod,
    pub phase: EvidencePhase,
    pub quantity: EvidenceQuantity,
    pub cells: Vec<CellReport>,
    pub errors: Vec<String>,
}

impl EvidenceReport {
    /// A nonempty comparison passes only if every required cell and claim passed.
    pub fn passed(&self) -> bool {
        self.errors.is_empty()
            && !self.cells.is_empty()
            && self.cells.iter().all(CellReport::passed)
    }

    /// Malformed input may conceal an expected or conflicting record.
    pub fn note_malformed_lines(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let reason = format!("{count} malformed telemetry line(s) prevent strict comparison");
        self.errors.push(reason.clone());
        for cell in &mut self.cells {
            if let Some(claim) = cell.claims.get_mut("allowance_support")
                && claim.outcome == Verdict::Passed
            {
                *claim = Decision::insufficient(reason.clone());
            }
        }
    }
}

/// One cell's custody, exclusions, and measurements used to decide its claims.
#[derive(Debug, Serialize)]
pub struct CellReport {
    pub id: String,
    pub launch_key: Option<LaunchKey>,
    pub launch_record_id: Option<String>,
    pub scenario_record_id: Option<String>,
    pub scenario_number: Option<u32>,
    pub requested_load: Option<DevelopmentLoad>,
    pub observed_scenario: Option<DevelopmentScenario>,
    pub recorded_inputs: Option<LaunchInputs>,
    pub selected_bytes: Option<u64>,
    pub active_to_window_growth_bytes: Option<u64>,
    pub selected_source: Option<&'static str>,
    pub selection: Decision,
    pub claims: BTreeMap<&'static str, Decision>,
    pub observations: Vec<PoolComparison>,
    pub whole_window: Option<MemoryPeak>,
    pub serving: Option<serving::ServingReport>,
    pub serving_custody: BTreeMap<String, Decision>,
    pub startup: Option<Startup>,
    #[serde(skip)]
    hardware: Option<Machine>,
    pub startup_pools: Vec<StartupPoolReport>,
    pub allowance_range: Option<AllowanceRange>,
    pub candidate: Option<CandidateEvaluation>,
    #[serde(skip)]
    pub(super) host_scope_mismatch: bool,
}

impl CellReport {
    pub(super) fn passed(&self) -> bool {
        self.selection.outcome == Verdict::Passed
            && self
                .serving_custody
                .values()
                .all(|record| record.outcome == Verdict::Passed)
            && self
                .claims
                .values()
                .all(|claim| claim.outcome == Verdict::Passed)
    }
}

/// The measured training range and the holdout tested against it.
/// The allowance verdict remains separate; the span does not cover unmeasured cells.
#[derive(Debug, Serialize)]
pub struct AllowanceRange {
    pub phases: Vec<&'static str>,
    pub pool_indices: Vec<usize>,
    pub missing_contrasts: Vec<&'static str>,
    pub matched_training_cells: Vec<String>,
    pub unmatched_training_cells: Vec<String>,
    pub holdout_total_context_tokens: u64,
    pub holdout_context_per_request_tokens: u64,
    pub total_context_tokens: [u64; 2],
    pub context_per_request_tokens: [u64; 2],
    pub local_slopes: Vec<AllowanceSlope>,
    pub fixed_engine_parameters: Vec<ParameterValue>,
    pub fixed_option_values: Vec<OptionValues>,
    pub fixed_applied_settings: BTreeMap<AppliedSetting, u64>,
    pub limits: &'static str,
}

/// Signed observed bytes per token contrast, given as an exact numerator and denominator.
#[derive(Debug, Serialize)]
pub struct AllowanceSlope {
    pub pool_index: usize,
    pub from_cell: String,
    pub from_source: &'static str,
    pub to_cell: String,
    pub to_source: &'static str,
    pub delta_bytes: i128,
    pub delta_total_context_tokens: u64,
}

/// Startup safety evidence for one physical memory pool. Ready is a separate comparison.
#[derive(Debug, Serialize)]
pub struct StartupPoolReport {
    pub pool_index: usize,
    pub pool_kind: CapacityPoolKind,
    pub gpu_index: Option<u32>,
    pub demand_bytes: Option<u64>,
    pub coverage: StartupCoverage,
    pub decision: Decision,
    pub observed: Vec<StartupObservation>,
    /// Checks the independent hardware samples only, never workload coverage or a continuous bound.
    pub hardware_decision: Decision,
    pub missing_span: Option<LaunchTimeSpan>,
    pub non_execution: Option<LaunchTimeSpan>,
    pub bound: Option<StartupBound>,
    pub bound_status: Option<&'static str>,
    pub ready: Vec<StartupObservation>,
    pub ready_decision: Decision,
}

/// The extent of the established startup evidence, not a claim about unsampled spikes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupCoverage {
    Insufficient,
    FullySampled,
    SampledWithEnclosedGaps,
    ContinuouslyEnclosed,
}

/// An admissible observed value. Bounds are reported separately and never count as observations.
#[derive(Debug, Serialize)]
pub struct StartupObservation {
    pub quantity: MemoryQuantity,
    pub gpu_index: Option<u32>,
    pub source: &'static str,
    pub bytes: u64,
    pub offset_ms: Option<u64>,
}

/// The measured value of one pool, with no inferred zero when its reading is unavailable. A
/// scored prediction also carries the tolerance its signed residual was judged against.
#[derive(Debug, Serialize)]
pub struct PoolComparison {
    pub phase: &'static str,
    pub pool_index: usize,
    pub source: &'static str,
    pub observed_bytes: u64,
    pub residual_bytes: i128,
    pub tolerance_bytes: Option<u64>,
    pub headroom_bytes: Option<i128>,
    pub complete: bool,
}

/// A claim's result and the reason it was not established, if any.
#[derive(Clone, Debug, Serialize)]
pub struct Decision {
    pub outcome: Verdict,
    pub reason: Option<String>,
}

impl Decision {
    fn passed() -> Self {
        Self {
            outcome: Verdict::Passed,
            reason: None,
        }
    }

    fn insufficient(reason: impl Into<String>) -> Self {
        Self {
            outcome: Verdict::Insufficient,
            reason: Some(reason.into()),
        }
    }

    fn contradicted(reason: impl Into<String>) -> Self {
        Self {
            outcome: Verdict::Contradicted,
            reason: Some(reason.into()),
        }
    }
}

/// Whether a claim was established, disproved, or could not be decided.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Passed,
    Contradicted,
    Insufficient,
}
