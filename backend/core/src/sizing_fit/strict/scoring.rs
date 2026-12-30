//! Scores a comparison without treating any candidate result as a product offer.

use dotcore_proto::dotcore::telemetry::record::v1::{
    AttributedScope, CapacityPoolKind, HostMemoryMethod, MemoryPeak, MemoryQuantity,
};

use crate::sizing_fit::{
    candidate::{CandidateError, CandidateEvaluation, CandidatePoolEstimate, ProjectionOutcome},
    controlled::sampled_peak,
    readings::{HOST_BYTES_READING, LaunchReading},
};

use super::{
    CellReport, Decision, EvidenceManifest, EvidenceQuantity, PoolComparison, RequiredClaims,
    selection::{Selected, pool_covered, usable_pool},
};
pub(super) fn score(
    required: &RequiredClaims,
    manifest: &EvidenceManifest,
    selection: Selected<'_>,
    mut evaluation: CandidateEvaluation,
    projection_error: Option<CandidateError>,
    pin: super::ComparisonPolicy,
    report: &mut CellReport,
) {
    report.host_scope_mismatch = pin.scope_mismatch(&mut evaluation);
    if let Some(tolerance) = required.prediction_tolerance_bytes {
        let observations = selection.reading.as_ref().map_or_else(Vec::new, |reading| {
            prediction_observations(manifest, tolerance, reading, &evaluation)
        });
        let verdict = if observations.is_empty() {
            Decision::insufficient("no eligible observation for the frozen equation")
        } else if observations
            .iter()
            .any(|o| o.residual_bytes.unsigned_abs() > u128::from(tolerance))
        {
            Decision::contradicted("signed residual exceeds the declared absolute tolerance")
        } else {
            Decision::passed()
        };
        report.observations.extend(observations);
        report.claims.insert("prediction", verdict);
    }

    let mut window = Vec::new();
    if let Some((peak, machine)) = report
        .whole_window
        .as_ref()
        .zip(selection.launch.and_then(|launch| launch.machine.as_ref()))
    {
        window = safety_observations(manifest, peak, &evaluation, machine.gpus.len());
        if !selection.window_verified {
            for observation in &mut window {
                observation.complete = false;
            }
        }
    }
    if report.serving.is_none() && (required.window_safety || required.require_host) {
        let unified =
            matches!(evaluation.pools.as_slice(), [pool] if pool.kind == CapacityPoolKind::Host);
        let pool_count = if unified
            || evaluation.direct_host_prediction
            || report.host_scope_mismatch
            || required.require_host
        {
            evaluation.pools.len()
        } else {
            evaluation
                .pools
                .iter()
                .filter(|pool| pool.kind == CapacityPoolKind::Device)
                .count()
        };
        let verdict = safety_verdict(
            &window,
            pool_count,
            "missing compatible coverage of the whole window on an applicable pool",
        );
        report.claims.insert("window_safety", verdict);
    }
    report.observations.extend(window);

    if let Some(launch) = selection.launch {
        report.startup_pools = super::startup::judge(manifest, launch, &evaluation);
    }
    if let Some(serving) = &mut report.serving {
        serving.score(required, &evaluation, &mut report.claims);
        if (required.window_safety || required.require_host)
            && let Some(overrun) = report
                .startup_pools
                .iter()
                .find(|pool| pool.ready_decision.outcome == super::Verdict::Contradicted)
        {
            report
                .claims
                .insert("window_safety", overrun.ready_decision.clone());
        }
    }
    if required.startup_safety {
        report.claims.insert(
            "startup_safety",
            super::startup::verdict(&report.startup_pools),
        );
    }
    for pool in &report.startup_pools {
        if report.host_scope_mismatch && pool.pool_kind == CapacityPoolKind::Host {
            continue;
        }
        let estimate = &evaluation.pools[pool.pool_index];
        if let Some(observed) = pool.observed.iter().rev().max_by_key(|o| o.bytes) {
            report.observations.push(PoolComparison::new(
                "startup",
                pool.pool_index,
                observed.source,
                observed.bytes,
                estimate.raw_bytes,
                pool.demand_bytes,
                false,
            ));
        }
    }

    if required.product_offer {
        report.claims.insert(
            "product_offer",
            Decision::insufficient("no actual product sizing offer is recorded"),
        );
    }
    if !selection.startup_components_only
        && let Some(policy) = required.projection
    {
        let verdict = match (&evaluation.projection, projection_error) {
            (_, Some(error)) => Decision::insufficient(format!("{:#}", anyhow::Error::new(error))),
            (Some(projection), None) if projection.policy == policy => match &projection.outcome {
                ProjectionOutcome::Bounded { .. } | ProjectionOutcome::RequestCap { .. } => {
                    Decision::passed()
                }
                ProjectionOutcome::NoFit => {
                    Decision::contradicted("no context fits the recorded capacity")
                }
                ProjectionOutcome::Unknown { reason } => Decision::insufficient(reason.clone()),
                ProjectionOutcome::Unbounded => {
                    Decision::insufficient("no finite context bound was established")
                }
            },
            _ => Decision::insufficient(
                "the required decision-time capacity policy was not recorded",
            ),
        };
        report.claims.insert("candidate_projection", verdict);
    }
    report.candidate = Some(evaluation);
}

fn prediction_observations(
    manifest: &EvidenceManifest,
    tolerance: u64,
    reading: &LaunchReading<'_>,
    evaluation: &CandidateEvaluation,
) -> Vec<PoolComparison> {
    let mut result = Vec::new();
    let phase = manifest.phase.name();
    // Only a whole window's peak can be compared with demand here. The other phases leave headroom
    // to their window comparisons.
    let demand = |pool: &CandidatePoolEstimate| {
        manifest
            .phase
            .is_whole_window()
            .then_some(pool.demand_bytes)
    };
    let unified = reading.unified();
    if unified {
        match manifest.quantity {
            EvidenceQuantity::AttributedBytes
                if manifest.memory_method.gpu_scope() == AttributedScope::Accelerator =>
            {
                // No synchronized accelerator-only aggregate is recorded for multiple devices.
                if let Some([gpu]) = reading.reading.as_ref().ok().map(|r| r.gpus.as_slice())
                    && let Some(raw) = evaluation.raw_accelerator_bytes
                {
                    result.push(PoolComparison::new(
                        phase,
                        0,
                        "accelerator-bytes",
                        gpu.bytes,
                        raw,
                        None,
                        true,
                    ));
                }
            }
            _ => {
                if let Some(total) = reading.total_memory_use()
                    && let Some(pool) = evaluation.pools.first()
                {
                    result.push(PoolComparison::new(
                        phase,
                        0,
                        total.name,
                        total.bytes,
                        pool.raw_bytes,
                        demand(pool),
                        true,
                    ));
                }
            }
        }
    } else if manifest.quantity == EvidenceQuantity::HostBytes {
        // Without a host equation the pool's estimate is not a prediction of host memory.
        if let Some(bytes) = reading.owned_host_bytes()
            && evaluation.direct_host_prediction
            && let Some((index, pool)) = evaluation
                .pools
                .iter()
                .enumerate()
                .find(|(_, pool)| pool.kind == CapacityPoolKind::Host)
        {
            result.push(PoolComparison::new(
                phase,
                index,
                HOST_BYTES_READING,
                bytes,
                pool.raw_bytes,
                demand(pool),
                true,
            ));
        }
    } else if let Ok(memory) = &reading.reading {
        for (index, (gpu, pool)) in memory
            .gpus
            .iter()
            .zip(
                evaluation
                    .pools
                    .iter()
                    .filter(|pool| pool.kind == CapacityPoolKind::Device),
            )
            .enumerate()
        {
            result.push(PoolComparison::new(
                phase,
                index,
                "accelerator-bytes",
                gpu.bytes,
                pool.raw_bytes,
                demand(pool),
                true,
            ));
        }
    }
    for comparison in &mut result {
        comparison.tolerance_bytes = Some(tolerance);
    }
    result
}

pub(super) fn safety_verdict(
    observations: &[PoolComparison],
    pool_count: usize,
    insufficient: &'static str,
) -> Decision {
    if let Some(overrun) = observations
        .iter()
        .filter_map(|o| o.headroom_bytes)
        .filter(|headroom| *headroom < 0)
        .min()
    {
        Decision::contradicted(format!("observed demand shortfall of {} bytes", -overrun))
    } else if pool_count > 0 && observations.iter().filter(|o| o.complete).count() == pool_count {
        Decision::passed()
    } else {
        Decision::insufficient(insufficient)
    }
}

pub(in crate::sizing_fit) fn safety_observations(
    manifest: &EvidenceManifest,
    peak: &MemoryPeak,
    evaluation: &CandidateEvaluation,
    device_count: usize,
) -> Vec<PoolComparison> {
    let Some(reading) = &peak.highest else {
        return Vec::new();
    };
    // A bad total schedule cannot establish safety. Independently attributed components
    // can still contradict demand even when the total summary is unavailable.
    let total_sampled = sampled_peak(Some(peak)).is_ok();
    let phase = "whole_window";
    let unified =
        matches!(evaluation.pools.as_slice(), [pool] if pool.kind == CapacityPoolKind::Host);
    let mut observations = Vec::new();
    if unified {
        let pool = &evaluation.pools[0];
        let mut best = None;
        let mut consider = |quantity, index, source, bytes| {
            let aggregate = matches!(
                quantity,
                MemoryQuantity::Total | MemoryQuantity::HostUsedIncrease
            );
            if let Some(bytes) = bytes
                && (!aggregate || total_sampled)
                && usable_pool(manifest, peak, quantity, index).is_some()
            {
                let complete = aggregate && pool_covered(manifest, peak, quantity, index);
                if best.is_none_or(|(_, high, _)| bytes > high) {
                    best = Some((source, bytes, complete));
                }
            }
        };
        if manifest.memory_method.gpu_scope() == AttributedScope::ProcessTree {
            consider(
                MemoryQuantity::Total,
                None,
                "process-tree-footprint",
                reading.total_bytes,
            );
        } else {
            consider(
                MemoryQuantity::Total,
                None,
                "synchronized-total",
                reading.total_bytes,
            );
            consider(
                MemoryQuantity::HostUsedIncrease,
                None,
                "host-used-increase",
                reading.host_used_increase_bytes,
            );
            if manifest.memory_method.host() == HostMemoryMethod::CgroupChargedLessPageCache {
                consider(MemoryQuantity::Host, None, "host-bytes", reading.host_bytes);
            }
            if reading.gpus.len() == device_count {
                for (index, gpu) in reading.gpus.iter().enumerate() {
                    consider(
                        MemoryQuantity::Gpu,
                        Some(index as u32),
                        "accelerator-bytes",
                        Some(gpu.bytes),
                    );
                }
            }
        }
        if let Some((source, bytes, complete)) = best {
            let applicable = if manifest.memory_method.gpu_scope() == AttributedScope::Accelerator {
                pool_covered(manifest, peak, MemoryQuantity::Total, None)
                    && (reading.host_used_increase_bytes.is_none()
                        || pool_covered(manifest, peak, MemoryQuantity::HostUsedIncrease, None))
            } else {
                true
            };
            observations.push(PoolComparison::new(
                phase,
                0,
                source,
                bytes,
                pool.raw_bytes,
                Some(pool.demand_bytes),
                complete && applicable,
            ));
        }
        return observations;
    }

    for (index, pool) in evaluation.pools.iter().enumerate() {
        let (quantity, device, source, bytes) = if pool.kind == CapacityPoolKind::Device {
            (
                MemoryQuantity::Gpu,
                Some(index as u32),
                "accelerator-bytes",
                (reading.gpus.len() == device_count).then(|| reading.gpus[index].bytes),
            )
        } else if evaluation.direct_host_prediction
            && manifest.memory_method.host() == HostMemoryMethod::CgroupChargedLessPageCache
        {
            (MemoryQuantity::Host, None, "host-bytes", reading.host_bytes)
        } else {
            continue;
        };
        if let Some(bytes) = bytes
            && usable_pool(manifest, peak, quantity, device).is_some()
        {
            observations.push(PoolComparison::new(
                phase,
                index,
                source,
                bytes,
                pool.raw_bytes,
                Some(pool.demand_bytes),
                total_sampled && pool_covered(manifest, peak, quantity, device),
            ));
        }
    }
    observations
}

impl PoolComparison {
    pub(super) fn new(
        phase: &'static str,
        pool_index: usize,
        source: &'static str,
        observed_bytes: u64,
        raw: u64,
        demand: Option<u64>,
        complete: bool,
    ) -> Self {
        Self {
            phase,
            pool_index,
            source,
            observed_bytes,
            complete,
            residual_bytes: i128::from(observed_bytes) - i128::from(raw),
            tolerance_bytes: None,
            headroom_bytes: demand.map(|bytes| i128::from(bytes) - i128::from(observed_bytes)),
        }
    }
}
