//! Compares allowance-inclusive demand with training and independent holdout measurements.
//!
//! A successful result covers the observed cells and phases, not unsampled launches. The candidate
//! is evaluated as supplied; evidence never changes its equations or allowances.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_catalog::{
    Catalog,
    shared_parameters::{CONTEXT_PER_REQUEST_PARAMETER_ID, TOTAL_CONTEXT_PARAMETER_ID},
};
use dotcore_proto::dotcore::telemetry::record::v1::{
    AttributedScope, CapacityPoolKind, DevelopmentScenario, ParameterValue, RecordLine,
    ScenarioWork, parameter_value::Value,
};

use crate::sizing_fit::candidate::SizingCandidate;

use super::{
    AllowanceRange, AllowanceSlope, AppliedSetting, CellReport, Decision, EvidenceManifest,
    EvidencePhase, EvidenceReport, ExpectedCell, PoolComparison, RequiredClaims, Verdict, scoring,
    selection,
};

pub(super) fn apply(
    catalog: &Catalog,
    candidate: &SizingCandidate,
    holdouts: &EvidenceManifest,
    training: Option<&EvidenceManifest>,
    lines: &[RecordLine],
    evidence: &mut EvidenceReport,
    pin: super::ComparisonPolicy,
) -> Option<EvidenceReport> {
    if !holdouts
        .cells
        .iter()
        .any(|cell| cell.claims.allowance_support)
    {
        return None;
    }
    if holdouts.phase.is_whole_window() {
        for (cell, report) in holdouts.cells.iter().zip(&mut evidence.cells) {
            if cell.claims.allowance_support {
                report.claims.insert(
                    "allowance_support",
                    Decision::insufficient("allowance support needs ready or active evidence"),
                );
            }
        }
        return None;
    }
    let serving_required = holdouts.phase == EvidencePhase::Ready
        && holdouts.cells.iter().any(|cell| {
            cell.claims.allowance_support && (cell.claims.window_safety || cell.claims.require_host)
        });
    let training_report = training
        .map(|manifest| score_training(catalog, candidate, manifest, lines, serving_required, pin));
    let cohort = training
        .zip(training_report.as_ref())
        .ok_or("no pinned training manifest was supplied")
        .and_then(|(manifest, report)| validate_training(holdouts, manifest, report, pin));
    let invalid_holdouts = !evidence.errors.is_empty();
    for (cell, report) in holdouts.cells.iter().zip(&mut evidence.cells) {
        if !cell.claims.allowance_support {
            continue;
        }
        add_ready(report);
        let overrun =
            shortfall(report).map(|(bytes, sample)| (bytes, sample.phase, sample.pool_index));
        let result = cohort
            .map_err(Decision::insufficient)
            .and_then(|(training, rows)| {
                if invalid_holdouts {
                    return Err(Decision::insufficient("the holdout manifest is ineligible"));
                }
                if rows
                    .cells
                    .iter()
                    .any(|row| row.hardware.is_some() && row.hardware != report.hardware)
                {
                    return Err(Decision::insufficient(
                        "training and holdout hardware differ",
                    ));
                }
                judge_range(cell, report, training, rows)
            });
        let decision = match (overrun, result) {
            (Some((bytes, phase, pool)), _) => Decision::contradicted(format!(
                "observed holdout demand shortfall of {bytes} bytes at {phase} on pool {pool}"
            )),
            (_, Ok(())) => Decision::passed(),
            (_, Err(decision)) => decision,
        };
        report.claims.insert("allowance_support", decision);
    }
    training_report
}

fn score_training(
    catalog: &Catalog,
    candidate: &SizingCandidate,
    manifest: &EvidenceManifest,
    lines: &[RecordLine],
    serving_required: bool,
    pin: super::ComparisonPolicy,
) -> EvidenceReport {
    let (mut report, selections) = selection::select_cells(catalog, manifest, lines);
    let required = RequiredClaims {
        window_safety: serving_required,
        ..Default::default()
    };
    for (row, selected) in report.cells.iter_mut().zip(selections) {
        if let Some(launch) = selected.launch {
            match candidate.evaluate_for_check(catalog, launch) {
                Ok((evaluation, projection_error)) => {
                    scoring::score(
                        &required,
                        manifest,
                        selected,
                        evaluation,
                        projection_error,
                        pin,
                        row,
                    );
                    add_ready(row);
                }
                Err(error) => {
                    row.claims.insert(
                        "candidate",
                        Decision::insufficient(format!("{:#}", anyhow::Error::new(error))),
                    );
                }
            }
        }
    }
    report
}

fn validate_training<'a>(
    holdouts: &EvidenceManifest,
    training: &'a EvidenceManifest,
    report: &'a EvidenceReport,
    pin: super::ComparisonPolicy,
) -> Result<(&'a EvidenceManifest, &'a EvidenceReport), &'static str> {
    let digest = match pin {
        super::ComparisonPolicy::Records => training.digest(),
        super::ComparisonPolicy::Workload { .. } => {
            let mut inventory = training.clone();
            for cell in &mut inventory.cells {
                cell.attempt = None;
            }
            inventory.digest()
        }
    };
    if digest.ok().as_ref() != holdouts.training_manifest_digest.as_ref()
        || holdouts.training_manifest_digest.is_none()
    {
        return Err("training manifest digest does not match the frozen comparison");
    }
    if training.target != holdouts.target
        || training.node_revision != holdouts.node_revision
        || training.development_build != holdouts.development_build
        || training.engine_artifact_id != holdouts.engine_artifact_id
        || training.engine_cache != holdouts.engine_cache
        || training.memory_method != holdouts.memory_method
        || training.phase != holdouts.phase
        || training.quantity != holdouts.quantity
        || training.maximum_skew_ms != holdouts.maximum_skew_ms
    {
        return Err("training and holdouts must use the same pinned cohort, quantity and phase");
    }
    let mut generations = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for cell in training.cells.iter().chain(&holdouts.cells) {
        if let Some(attempt) = &cell.attempt {
            let key = &attempt.launch_key;
            if !generations.insert((key.deployment_id.as_str(), key.lifecycle_generation))
                || !std::iter::once(attempt.launch_record_id.as_str())
                    .chain(attempt.scenario.as_ref().map(|s| s.record_id.as_str()))
                    .chain(attempt.serving_record_ids.iter().map(String::as_str))
                    .all(|id| ids.insert(id))
            {
                return Err(
                    "training and holdout custody reuses a record ID or deployment generation",
                );
            }
        }
    }
    if !report.errors.is_empty()
        || training
            .cells
            .iter()
            .any(|cell| cell.claims.names().next().is_some())
    {
        return Err("every declared training cell and bound record must be eligible");
    }
    Ok((training, report))
}

fn judge_range(
    cell: &ExpectedCell,
    holdout: &mut CellReport,
    training: &EvidenceManifest,
    report: &EvidenceReport,
) -> Result<(), Decision> {
    let phase = training.phase;
    if !eligible(holdout) {
        return Err(Decision::insufficient(
            "holdout is missing, ineligible or did not evaluate the frozen candidate",
        ));
    }
    let context = context(cell, holdout)
        .ok_or_else(|| Decision::insufficient("holdout lacks compatible reservation context"))?;
    let mut groups = BTreeMap::<(u64, u64), Vec<&CellReport>>::new();
    let mut unmatched_training_cells = Vec::new();
    let applied = fixed_applied_settings(cell, holdout);
    for (other, row) in training.cells.iter().zip(&report.cells) {
        if comparable_settings(cell, other)
            && comparable_load(holdout, row)
            && fixed_applied_settings(other, row) == applied
        {
            let setting = self::context(other, row).ok_or_else(|| {
                Decision::insufficient("training cell lacks compatible reservation context")
            })?;
            groups.entry(setting).or_default().push(row);
        } else {
            unmatched_training_cells.push(row.id.clone());
        }
    }
    if let Some((cell, bytes, measured)) = groups
        .values()
        .flatten()
        .filter_map(|row| shortfall(row).map(|(bytes, measured)| (&row.id, bytes, measured)))
        .max_by_key(|(_, bytes, _)| *bytes)
    {
        return Err(Decision::contradicted(format!(
            "observed training demand shortfall of {bytes} bytes in {cell} at {} on pool {}",
            measured.phase, measured.pool_index,
        )));
    }
    if report.cells.iter().any(|row| !eligible(row)) {
        return Err(Decision::insufficient(
            "every declared training cell and bound record must be eligible",
        ));
    }
    let (Some((&lo, _)), Some((&hi, _))) = (groups.first_key_value(), groups.last_key_value())
    else {
        return Err(Decision::insufficient(
            "no training cells match fixed options, parameters, applied facts and achieved load",
        ));
    };
    if lo.0 == hi.0 {
        return Err(Decision::insufficient(
            "missing contrast: training must vary total context at comparable settings",
        ));
    }
    if groups.keys().any(|&setting| !on_segment(lo, hi, setting)) {
        return Err(Decision::insufficient(
            "training contexts do not isolate one reservation contrast",
        ));
    }
    let required_window =
        phase == EvidencePhase::Active || cell.claims.window_safety || cell.claims.require_host;
    let mut phases = vec![if phase == EvidencePhase::Ready {
        "ready"
    } else {
        "whole_window"
    }];
    if required_window && phase == EvidencePhase::Ready {
        phases.push("serving");
    }
    if cell.claims.startup_safety {
        phases.push("startup");
    }
    let rows = groups.values().flatten().copied().collect::<Vec<_>>();
    let coverage = |row: &CellReport| {
        covered(
            row,
            phase,
            required_window,
            &cell.claims,
            training.memory_method.gpu_scope(),
        )
    };
    if !rows.iter().all(|row| coverage(row)) {
        return Err(Decision::insufficient(
            "a comparable training cell lacks compatible safety coverage or direct demand on an applicable pool",
        ));
    }
    holdout.allowance_range = Some(AllowanceRange {
        phases,
        pool_indices: holdout
            .startup_pools
            .iter()
            .filter(|p| p.demand_bytes.is_some())
            .map(|p| p.pool_index)
            .collect(),
        missing_contrasts: vec![
            "non-context parameters",
            "configured option values and recorded applied settings",
            "context per request independent of total context",
        ],
        matched_training_cells: rows.iter().map(|row| row.id.clone()).collect(),
        unmatched_training_cells,
        holdout_total_context_tokens: context.0,
        holdout_context_per_request_tokens: context.1,
        total_context_tokens: [lo.0, hi.0],
        context_per_request_tokens: [lo.1.min(hi.1), lo.1.max(hi.1)],
        local_slopes: slopes(groups, phase),
        fixed_engine_parameters: fixed_parameters(cell).cloned().collect(),
        fixed_option_values: cell.option_values.clone(),
        fixed_applied_settings: applied,
        limits: "observed cells only; configured options do not prove applied behavior; whole-window memory includes the closing tail; digests identify inputs but do not prove when they were frozen; no qualification of unsampled settings or a product offer",
    });
    if !on_segment(lo, hi, context) {
        return Err(Decision::insufficient(
            "holdout context is outside the measured reservation contrast",
        ));
    }
    if !coverage(holdout) {
        return Err(Decision::insufficient(
            "holdout lacks compatible safety coverage or direct demand on an applicable pool",
        ));
    }
    Ok(())
}

fn covered(
    row: &CellReport,
    phase: EvidencePhase,
    window: bool,
    claims: &RequiredClaims,
    scope: AttributedScope,
) -> bool {
    if row.host_scope_mismatch {
        return false;
    }
    let Some(candidate) = &row.candidate else {
        return false;
    };
    if matches!(candidate.pools.as_slice(), [p] if p.kind == CapacityPoolKind::Host)
        && scope == AttributedScope::Accelerator
        && !candidate.direct_host_prediction
    {
        return false;
    }
    let ready = row
        .startup_pools
        .iter()
        .filter(|pool| pool.demand_bytes.is_some())
        .collect::<Vec<_>>();
    let primary = |p: &PoolComparison| p.phase == "whole_window" && p.complete;
    let passed = |name| {
        row.claims
            .get(name)
            .is_some_and(|d| d.outcome == Verdict::Passed)
    };
    !ready.is_empty()
        && (!claims.require_host
            || ready
                .iter()
                .any(|pool| pool.pool_kind == CapacityPoolKind::Host))
        && (phase != EvidencePhase::Ready
            || ready
                .iter()
                .all(|pool| pool.ready_decision.outcome == Verdict::Passed))
        && (!window
            || if phase == EvidencePhase::Active {
                ready.iter().all(|pool| {
                    row.observations
                        .iter()
                        .any(|p| primary(p) && p.pool_index == pool.pool_index)
                })
            } else {
                passed("window_safety")
                    && row.serving.as_ref().is_some_and(|serving| {
                        serving
                            .windows
                            .iter()
                            .all(|window| row.serving_custody.contains_key(&window.record_id))
                    })
            })
        && (!claims.startup_safety
            || ready
                .iter()
                .all(|pool| pool.decision.outcome == Verdict::Passed))
        && candidate.pools.len() == row.startup_pools.len()
}

fn eligible(row: &CellReport) -> bool {
    row.selection.outcome == Verdict::Passed
        && row.candidate.is_some()
        && row.serving.as_ref().is_none_or(|serving| {
            serving.conflicting_ids.is_empty() && serving.timeline.outcome != Verdict::Contradicted
        })
        && row
            .serving_custody
            .values()
            .all(|d| d.outcome == Verdict::Passed)
}

fn shortfall(row: &CellReport) -> Option<(i128, &PoolComparison)> {
    row.observations
        .iter()
        .chain(
            row.serving
                .iter()
                .flat_map(|s| s.windows.iter().flat_map(|w| &w.comparisons)),
        )
        .filter_map(|p| p.headroom_bytes.filter(|&h| h < 0).map(|h| (-h, p)))
        .max_by_key(|(bytes, _)| *bytes)
}

fn add_ready(row: &mut CellReport) {
    let Some(candidate) = &row.candidate else {
        return;
    };
    for pool in &row.startup_pools {
        if row.host_scope_mismatch && pool.pool_kind == CapacityPoolKind::Host {
            continue;
        }
        for sample in &pool.ready {
            row.observations.push(PoolComparison::new(
                "ready",
                pool.pool_index,
                sample.source,
                sample.bytes,
                candidate.pools[pool.pool_index].raw_bytes,
                pool.demand_bytes,
                pool.ready_decision.outcome == Verdict::Passed,
            ));
        }
    }
}

fn context(cell: &ExpectedCell, row: &CellReport) -> Option<(u64, u64)> {
    let get = |id| {
        cell.engine_parameter_values
            .iter()
            .find(|p| p.parameter_id == id)
            .and_then(|p| match p.value {
                Some(Value::UnsignedInteger(v)) if v > 0 => Some(v),
                _ => None,
            })
    };
    let (total, per_request) =
        get(TOTAL_CONTEXT_PARAMETER_ID).zip(get(CONTEXT_PER_REQUEST_PARAMETER_ID))?;
    if row
        .startup
        .as_ref()
        .and_then(|s| s.started_context.as_ref())
        .is_some_and(|started| {
            started
                .total_context_tokens
                .is_some_and(|actual| actual != total)
                || started
                    .context_tokens_per_request
                    .is_some_and(|actual| actual != per_request)
        })
    {
        return None;
    }
    Some((total, per_request))
}

fn fixed_parameters(cell: &ExpectedCell) -> impl Iterator<Item = &ParameterValue> {
    cell.engine_parameter_values.iter().filter(|p| {
        !matches!(
            p.parameter_id.as_str(),
            TOTAL_CONTEXT_PARAMETER_ID | CONTEXT_PER_REQUEST_PARAMETER_ID
        )
    })
}

fn comparable_settings(left: &ExpectedCell, right: &ExpectedCell) -> bool {
    let parameters = |cell: &ExpectedCell| fixed_parameters(cell).cloned().collect::<Vec<_>>();
    left.profile_id == right.profile_id
        && left.auxiliary_artifact_ids == right.auxiliary_artifact_ids
        && left.applied_settings == right.applied_settings
        && left.load == right.load
        && selection::same_values(&parameters(left), &parameters(right), |a, b| a == b)
        && selection::same_values(&left.option_values, &right.option_values, |a, b| {
            a.option_id == b.option_id
                && selection::same_values(&a.values, &b.values, |a, b| a == b)
        })
}

// Page count can be a response to the reservation contrast, not a fixed engine setting.
fn fixed_applied_settings(cell: &ExpectedCell, row: &CellReport) -> BTreeMap<AppliedSetting, u64> {
    let fixed = [
        AppliedSetting::BasaltServingSlots,
        AppliedSetting::StrataPrefillChunkTokens,
        AppliedSetting::StrataKvPageBytes,
    ];
    fixed
        .into_iter()
        .chain(cell.applied_settings.keys().copied())
        .filter_map(|setting| {
            selection::applied_setting(row.startup.as_ref(), setting).map(|value| (setting, value))
        })
        .collect()
}

fn comparable_load(left: &CellReport, right: &CellReport) -> bool {
    let depths = |scenario: &DevelopmentScenario| {
        let mut contexts = scenario
            .active
            .iter()
            .flat_map(|active| &active.requests)
            .map(|request| request.context_tokens)
            .collect::<Vec<_>>();
        contexts.sort_unstable();
        contexts
    };
    // Elapsed time is a result of the workload, not part of the work it performed.
    let work_without_elapsed = |work: ScenarioWork| ScenarioWork {
        prefill_ms: None,
        decode_ms: None,
        ..work
    };
    match (&left.observed_scenario, &right.observed_scenario) {
        (Some(left), Some(right)) => {
            left.observed == right.observed
                && left.work.map(work_without_elapsed) == right.work.map(work_without_elapsed)
                && depths(left) == depths(right)
                && left.active.as_ref().map(|activity| activity.source)
                    == right.active.as_ref().map(|activity| activity.source)
        }
        (None, None) => true,
        _ => false,
    }
}

fn on_segment(lo: (u64, u64), hi: (u64, u64), point: (u64, u64)) -> bool {
    if !(lo.0..=hi.0).contains(&point.0) || !(lo.1.min(hi.1)..=lo.1.max(hi.1)).contains(&point.1) {
        return false;
    }
    u128::from(point.1.abs_diff(lo.1)) * u128::from(hi.0 - lo.0)
        == u128::from(hi.1.abs_diff(lo.1)) * u128::from(point.0 - lo.0)
}

fn slopes(
    groups: BTreeMap<(u64, u64), Vec<&CellReport>>,
    phase: EvidencePhase,
) -> Vec<AllowanceSlope> {
    let phase = if phase == EvidencePhase::Ready {
        "ready"
    } else {
        "whole_window"
    };
    let mut previous = BTreeMap::new();
    let mut slopes = Vec::new();
    for ((total, _), rows) in groups {
        let mut maxima = BTreeMap::<usize, (&PoolComparison, &str)>::new();
        for row in rows {
            for sample in row
                .observations
                .iter()
                .filter(|p| p.phase == phase && p.complete && p.headroom_bytes.is_some())
            {
                let entry = maxima.entry(sample.pool_index).or_insert((sample, &row.id));
                if (sample.observed_bytes, row.id.as_str()) > (entry.0.observed_bytes, entry.1) {
                    *entry = (sample, &row.id);
                }
            }
        }
        for (index, (sample, cell)) in maxima {
            if let Some((before, old, from)) = previous.insert(index, (total, sample, cell)) {
                slopes.push(AllowanceSlope {
                    pool_index: index,
                    from_cell: String::from(from),
                    from_source: old.source,
                    to_cell: cell.to_owned(),
                    to_source: sample.source,
                    delta_bytes: i128::from(sample.observed_bytes) - i128::from(old.observed_bytes),
                    delta_total_context_tokens: total - before,
                });
            }
        }
    }
    slopes
}
