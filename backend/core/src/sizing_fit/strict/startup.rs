//! Checks startup memory against demand for each physical pool.
//!
//! Samples can establish coverage of a schedule, not a continuous peak. Upper bounds can
//! enclose missing intervals, but only workload observations can contradict demand.

use std::collections::BTreeSet;

use dotcore_proto::dotcore::telemetry::record::v1::{
    AttributedScope, CapacityPoolKind, GpuMemorySource, HostMemoryMethod, LaunchLine, LaunchSource,
    LaunchTimeSpan, Machine, MemoryArchitecture, MemoryMethod, MemoryPeak, MemoryQuantity,
    MemoryReading, PoolReadQuality, ReadGapReason, Startup, StartupBoundMethod, StartupBoundScope,
    StartupOutcome,
};

use crate::sizing_fit::candidate::CandidateEvaluation;

use super::{
    Decision, EvidenceManifest, StartupCoverage, StartupObservation, StartupPoolReport, Verdict,
};

pub(in crate::sizing_fit) fn judge(
    manifest: &EvidenceManifest,
    launch: &LaunchLine,
    evaluation: &CandidateEvaluation,
) -> Vec<StartupPoolReport> {
    let Some(machine) = launch.machine.as_ref() else {
        return Vec::new();
    };
    let controlled = launch
        .eligibility
        .as_ref()
        .is_some_and(|e| e.source() == LaunchSource::Development);
    let study = Study {
        manifest,
        machine,
        controlled,
        components_only: controlled && launch.memory_method.is_none(),
        controlled_end: launch
            .development
            .as_ref()
            .and_then(|d| d.controlled.as_ref())
            .and_then(|c| c.end_since_launch_ms),
        requested_stop: false,
    };
    let unified = matches!(evaluation.pools.as_slice(), [p] if p.kind == CapacityPoolKind::Host)
        && machine
            .gpus
            .iter()
            .all(|g| g.memory_architecture() == MemoryArchitecture::Unified);
    evaluation
        .pools
        .iter()
        .enumerate()
        .map(|(index, pool)| {
            let (quantity, gpu) = match pool.kind {
                CapacityPoolKind::Device => (MemoryQuantity::Gpu, u32::try_from(index).ok()),
                _ if unified => (MemoryQuantity::Total, None),
                _ => (MemoryQuantity::Host, None),
            };
            let demand =
                (quantity == MemoryQuantity::Gpu || unified || evaluation.direct_host_prediction)
                    .then_some(pool.demand_bytes);
            let mut row = StartupPoolReport {
                pool_index: index,
                pool_kind: pool.kind,
                gpu_index: gpu,
                demand_bytes: demand,
                coverage: StartupCoverage::Insufficient,
                decision: Decision::insufficient("startup evidence is absent"),
                observed: Vec::new(),
                missing_span: None,
                non_execution: None,
                bound: None,
                bound_status: None,
                hardware_decision: Decision::insufficient(
                    "independent startup samples are absent or ineligible",
                ),
                ready: Vec::new(),
                ready_decision: Decision::insufficient("no compatible Ready measurement"),
            };
            if let Some(startup) = &launch.startup {
                study.pool(startup, (quantity, gpu), &mut row);
            }
            row
        })
        .collect()
}

pub(super) fn verdict(pools: &[StartupPoolReport]) -> Decision {
    if let Some(overrun) = pools
        .iter()
        .filter_map(|row| overrun(&row.observed, row.demand_bytes))
        .max()
    {
        Decision::contradicted(format!(
            "observed startup demand shortfall of {overrun} bytes"
        ))
    } else if !pools.is_empty() && pools.iter().all(|p| p.decision.outcome == Verdict::Passed) {
        Decision::passed()
    } else {
        Decision::insufficient(
            "startup evidence does not establish safety on every applicable pool",
        )
    }
}

type Quantity = (MemoryQuantity, Option<u32>);
const TOTAL: Quantity = (MemoryQuantity::Total, None);
const HOST: Quantity = (MemoryQuantity::Host, None);
const GROWTH: Quantity = (MemoryQuantity::HostUsedIncrease, None);

pub(super) fn serving_samples(
    manifest: &EvidenceManifest,
    launch: &LaunchLine,
    peak: &MemoryPeak,
    duration: u64,
    requested_stop: bool,
) -> Vec<super::serving::ServingSample> {
    let Some(machine) = launch.machine.as_ref() else {
        return Vec::new();
    };
    let study = Study {
        manifest,
        machine,
        controlled: false,
        components_only: false,
        controlled_end: None,
        requested_stop,
    };
    let mut ready = Vec::new();
    if let Some(startup) = &launch.startup {
        study.ready_samples(startup, TOTAL, &mut ready);
    }
    study
        .quantities(TOTAL)
        .into_iter()
        .filter_map(|key| {
            let observation = study.sample(peak, duration, key)?;
            if key == TOTAL && study.accelerator() {
                let reading = peak.highest.as_ref()?;
                let sum = reading
                    .gpus
                    .iter()
                    .try_fold(reading.host_bytes?, |bytes, gpu| {
                        bytes.checked_add(gpu.bytes)
                    })?;
                if observation.bytes > sum {
                    return None;
                }
            }
            let pool = pool_quality(peak, key)?;
            let attempted = peak.read_quality.as_ref()?.attempted_reads?;
            let complete = peak.interval_ms > 0
                && peak.coverage.is_none()
                && study.gap(peak, pool, attempted, duration, true) == Ok(None);
            let growth_bytes = ready
                .iter()
                .find(|r| (r.quantity, r.gpu_index) == key)
                .map(|r| i128::from(observation.bytes) - i128::from(r.bytes));
            Some(super::serving::ServingSample {
                observation,
                complete,
                growth_bytes,
            })
        })
        .collect()
}

struct Study<'a> {
    manifest: &'a EvidenceManifest,
    machine: &'a Machine,
    controlled: bool,
    components_only: bool,
    controlled_end: Option<u64>,

    /// Whether the window ends with a stop Dotcore asked for, the only one that may hold slots
    /// where the engine had released a GPU.
    requested_stop: bool,
}

impl Study<'_> {
    fn pool(&self, startup: &Startup, target: Quantity, row: &mut StartupPoolReport) {
        self.ready(startup, target, row);
        let duration = startup.duration_ms;
        let Some(peak) = startup.start_peak.as_ref().filter(|p| {
            duration > 0
                && (!self.controlled || self.controlled_end.is_none_or(|end| duration <= end))
                && p.interval_ms > 0
                && match (self.controlled, &p.coverage) {
                    (true, Some(c)) => {
                        c.start_since_launch_ms == 0 && c.end_since_launch_ms == duration
                    }
                    (false, None) => true,
                    _ => false,
                }
        }) else {
            return;
        };
        for quantity in self.quantities(target) {
            if self.components_only && matches!(quantity, TOTAL | GROWTH) {
                continue;
            }
            if let Some(observed) = self.sample(peak, duration, quantity) {
                row.observed.push(observed);
            }
        }
        let result = self.coverage(startup, peak, target, row);
        if let Ok(coverage) = result {
            row.coverage = coverage;
        }
        row.decision = if let Some(overrun) = overrun(&row.observed, row.demand_bytes) {
            Decision::contradicted(format!(
                "observed startup demand shortfall of {overrun} bytes"
            ))
        } else if row.demand_bytes.is_none() {
            Decision::insufficient("no direct demand for this pool")
        } else {
            match result {
                Ok(_) => Decision::passed(),
                Err(reason) => Decision::insufficient(reason),
            }
        };
    }

    fn coverage(
        &self,
        startup: &Startup,
        peak: &MemoryPeak,
        target: Quantity,
        row: &mut StartupPoolReport,
    ) -> Result<StartupCoverage, &'static str> {
        let duration = startup.duration_ms;
        let quality = peak
            .read_quality
            .as_ref()
            .ok_or("startup acquisition quality is absent")?;
        let attempted = quality
            .attempted_reads
            .ok_or("startup acquisition counts are absent")?;
        let mut keys = BTreeSet::new();
        let quality_ok = quality.pools.iter().all(|p| {
            let key = (p.quantity(), p.gpu_index);
            self.valid_target(key) && keys.insert(key)
        });
        let stopped = self.non_execution(startup);
        row.non_execution = stopped.map(|end| span(0, end));
        let enclosing = self.bound(startup, peak, target, row)?;
        if !quality_ok
            || stopped.is_none()
                && startup
                    .evidence
                    .as_ref()
                    .is_some_and(|e| e.non_execution.is_some())
        {
            return Err("invalid or duplicate startup scope or pool quality");
        }
        if startup.outcome() != StartupOutcome::Ready || startup.failure.is_some() {
            return Err("launch did not reach verified readiness");
        }
        if let Some(coverage) = &peak.coverage {
            let summary =
                pool_quality(peak, TOTAL).ok_or("controlled startup has no total summary")?;
            let (usable, missed, late) = summary
                .usable_reads
                .zip(summary.missed_slots)
                .zip(summary.late_reads)
                .map(|((usable, missed), late)| (usable, missed, late))
                .ok_or("controlled startup total counts are absent")?;
            if usable != peak.reading_count
                || missed.checked_sub(late) != Some(coverage.missing_samples)
                || late != coverage.late_samples
                || summary.first_usable_offset_ms != coverage.first_sample_since_launch_ms
                || summary.last_usable_offset_ms != coverage.last_sample_since_launch_ms
                || summary.longest_gap_ms != coverage.longest_gap_ms
                || coverage.complete
                    != crate::telemetry::all_samples_on_time(usable, coverage.missing_samples, late)
            {
                return Err("controlled startup envelope disagrees with its total sample summary");
            }
        }
        let mut required = vec![target];
        if target == TOTAL
            && self.eligible_growth()
            && (peak
                .highest
                .as_ref()
                .is_some_and(|r| r.host_used_increase_bytes.is_some())
                || pool_quality(peak, GROWTH)
                    .is_some_and(|p| p.usable_reads.is_some_and(|count| count > 0)))
        {
            required.push(GROWTH);
        }
        let mut gap = None;
        for key in required {
            let pool = pool_quality(peak, key)
                .ok_or("per-pool startup sample quality is absent or ambiguous")?;
            let sampled = self.sample(peak, duration, key).is_some();
            if stopped.is_some_and(|end| pool.first_usable_offset_ms.is_some_and(|at| at < end)) {
                return Err("workload samples conflict with the verified stopped interval");
            }
            if let Some((start, end)) = self.gap(peak, pool, attempted, duration, sampled)? {
                let (first, last) = gap.get_or_insert((start, end));
                *first = (*first).min(start);
                *last = (*last).max(end);
            }
        }
        row.missing_span = gap.map(|(start, end)| span(start, end));
        row.hardware_decision = self.hardware_decision(peak, target, row, duration, attempted);
        let stopped = stopped.unwrap_or(0);
        if enclosing.is_some_and(|(start, end)| start <= stopped && end >= duration) {
            return Ok(StartupCoverage::ContinuouslyEnclosed);
        }
        let Some((start, end)) = gap else {
            return Ok(StartupCoverage::FullySampled);
        };
        // The recorder saves the outer envelope of missing slots, not their individual spans.
        // Enclose it without assuming a point inside that envelope was sampled.
        if end <= stopped
            || enclosing.is_some_and(|(open, close)| open <= start.max(stopped) && close >= end)
        {
            return Ok(StartupCoverage::SampledWithEnclosedGaps);
        }
        Err("startup has an unenclosed missing or late sampling interval")
    }

    fn gap(
        &self,
        peak: &MemoryPeak,
        pool: &PoolReadQuality,
        attempted: u32,
        duration: u64,
        sampled: bool,
    ) -> Result<Option<(u64, u64)>, &'static str> {
        let (Some(usable), Some(missed), Some(late)) =
            (pool.usable_reads, pool.missed_slots, pool.late_reads)
        else {
            return Err("startup pool counts are incomplete");
        };
        let released = self.released(peak, pool)?;
        let interval = u64::from(peak.interval_ms);
        let due = duration.div_ceil(interval);
        let measured = u64::from(usable.saturating_sub(late)) + u64::from(missed);
        let slots = measured + u64::from(released.map_or(0, |(count, _)| count));
        // The measured stretch ends where the engine was first seen gone.
        let measured_end = released.map_or(duration, |(_, first)| first);
        // The ordinary writer floors elapsed time, but closes the schedule at the exact instant.
        let rounded_final = !self.controlled
            && duration.is_multiple_of(interval)
            && due.checked_add(1) == Some(slots);
        if late > usable
            || late > missed
            || u64::from(usable) + (slots - measured) > u64::from(attempted)
            || u64::from(attempted) > slots
            || (slots != due && !rounded_final)
            || sampled != (usable != 0)
            || pool.gaps().any(|g| {
                matches!(
                    g,
                    ReadGapReason::Unspecified
                        | ReadGapReason::OwnershipLost
                        | ReadGapReason::MethodChanged
                        | ReadGapReason::RecorderGap
                )
            })
            || (usable == 0
                && (pool.method.is_some()
                    || pool.first_usable_offset_ms.is_some()
                    || pool.last_usable_offset_ms.is_some()
                    || pool.longest_gap_ms.is_some()))
            || (usable > 0
                && !pool
                    .first_usable_offset_ms
                    .zip(pool.last_usable_offset_ms)
                    .zip(pool.longest_gap_ms)
                    .is_some_and(|((first, last), longest)| {
                        let interior = last.saturating_sub(first);
                        let edges = first.max(measured_end.saturating_sub(last));
                        longest >= edges
                            && longest <= edges.max(interior)
                            && (usable == 1 || longest >= interior.div_ceil(u64::from(usable - 1)))
                    }))
        {
            return Err("startup counts, lifetime or measurement method do not establish coverage");
        }
        if missed == 0 {
            if !pool.gaps.is_empty()
                || pool.first_missed_offset_ms.is_some()
                || pool.last_missed_end_offset_ms.is_some()
                || pool
                    .first_usable_offset_ms
                    .is_none_or(|first| first >= interval)
                || pool
                    .last_usable_offset_ms
                    .is_none_or(|last| last < measured.saturating_sub(1) * interval)
                || pool
                    .longest_gap_ms
                    .is_none_or(|gap| gap >= interval.saturating_mul(2))
                || released.is_some_and(|(_, first)| {
                    first / interval != measured
                        || first > duration
                        || pool
                            .last_usable_offset_ms
                            .is_none_or(|last| last / interval >= measured)
                })
            {
                return Err("fully sampled startup has inconsistent slot offsets");
            }
            return Ok(None);
        }
        if released.is_some() {
            return Err("released slots beside missing ones do not establish coverage");
        }
        let (start, end) = pool
            .first_missed_offset_ms
            .zip(pool.last_missed_end_offset_ms)
            .filter(|&(a, b)| {
                a.is_multiple_of(interval)
                    && a <= b
                    && b <= duration
                    && (b == duration || b.is_multiple_of(interval))
            })
            .ok_or("startup missing-slot interval is malformed")?;
        let span_slots =
            (end - start).div_ceil(interval) + u64::from(rounded_final && end == duration);
        if span_slots < u64::from(missed) || (missed == 1 && span_slots != 1) {
            return Err("startup missing slots disagree with their enclosing interval");
        }
        if late == 0
            && let Some((first, last)) = pool.first_usable_offset_ms.zip(pool.last_usable_offset_ms)
        {
            let first = first / interval;
            let last = last / interval;
            let first_missed = start / interval;
            let last_missed = first_missed + span_slots - 1;
            if last >= slots
                || last - first + 1 < u64::from(usable)
                || [first, last]
                    .iter()
                    .any(|&slot| slot == first_missed || slot == last_missed)
                || (first > 0 && first_missed != 0)
                || (last < slots - 1 && last_missed != slots - 1)
                || first + (slots - 1 - last) > u64::from(missed)
            {
                return Err("on-time acquisitions disagree with the missing-slot interval");
            }
        }
        Ok(Some((start, end)))
    }

    /// The pool's slots where the engine had released its GPU memory, with the first one's offset.
    /// Only a requested stop explains them, and a total has them exactly where a GPU does.
    fn released(
        &self,
        peak: &MemoryPeak,
        pool: &PoolReadQuality,
    ) -> Result<Option<(u32, u64)>, &'static str> {
        let slots =
            |pool: &PoolReadQuality| match (pool.released_slots, pool.first_released_offset_ms) {
                (None, None) => Ok(None),
                (Some(count), Some(first)) if count > 0 => Ok(Some((count, first))),
                _ => Err("released slots are incomplete"),
            };
        let Some(released) = slots(pool)? else {
            return Ok(None);
        };
        let explained = match pool.quantity() {
            MemoryQuantity::Gpu => true,
            MemoryQuantity::Total => {
                let mut earliest = None;
                for gpu in peak
                    .read_quality
                    .iter()
                    .flat_map(|quality| &quality.pools)
                    .filter(|pool| pool.quantity() == MemoryQuantity::Gpu)
                {
                    earliest = earliest.max(slots(gpu)?);
                }
                earliest == Some(released)
            }
            _ => false,
        };
        if !self.requested_stop || !self.accelerator() || !explained {
            return Err("released slots without a requested stop or a GPU that explains them");
        }
        Ok(Some(released))
    }

    fn sample(
        &self,
        peak: &MemoryPeak,
        duration: u64,
        key: Quantity,
    ) -> Option<StartupObservation> {
        let pool = pool_quality(peak, key)?;
        let method = self.method(key)?;
        let count = pool.usable_reads?;
        if count == 0
            || count > peak.read_quality.as_ref()?.attempted_reads?
            || pool.method != Some(method)
        {
            return None;
        }
        let valid_end = |t| t < duration || (!self.controlled && t == duration);
        let (first, last) = pool
            .first_usable_offset_ms
            .zip(pool.last_usable_offset_ms)?;
        if first > last || !valid_end(last) || (count == 1 && first != last) {
            return None;
        }
        let mut offset_ms = None;
        if key == TOTAL || key == GROWTH {
            let total = pool_quality(peak, TOTAL)?;
            let offset = peak.highest_total_offset_ms;
            // A total that counts a released GPU as zero can still be the highest one.
            let last = match self.released(peak, total).ok()? {
                Some(_) => duration,
                None => total.last_usable_offset_ms?,
            };
            let range = total.first_usable_offset_ms?..=last;
            if total.usable_reads != Some(peak.reading_count)
                || total.usable_reads? < count
                || total.method != self.method(TOTAL)
                || !valid_end(offset)
                || !range.contains(&offset)
                || (self.accelerator()
                    && peak.read_quality.as_ref()?.max_synchronized_skew_ms?
                        > self.manifest.maximum_skew_ms)
            {
                return None;
            }
            if key == TOTAL {
                offset_ms = Some(offset);
            }
        }
        self.observation(peak.highest.as_ref()?, key, offset_ms)
    }

    fn ready(&self, startup: &Startup, target: Quantity, row: &mut StartupPoolReport) {
        self.ready_samples(startup, target, &mut row.ready);
        row.ready_decision = if let Some(overrun) = overrun(&row.ready, row.demand_bytes) {
            Decision::contradicted(format!(
                "observed Ready demand shortfall of {overrun} bytes"
            ))
        } else if row.demand_bytes.is_some()
            && row.ready.iter().any(|o| o.source == self.source(target))
        {
            Decision::passed()
        } else {
            Decision::insufficient("no compatible Ready measurement and demand for this pool")
        };
    }

    fn ready_samples(
        &self,
        startup: &Startup,
        target: Quantity,
        ready: &mut Vec<StartupObservation>,
    ) {
        if startup.outcome() != StartupOutcome::Ready || startup.failure.is_some() {
            return;
        }
        let Some((start, end)) = endpoints(startup.ready_acquisition.as_ref()) else {
            return;
        };
        let Some((reading, method)) = startup.ready.as_ref().zip(startup.ready_memory_method)
        else {
            return;
        };
        if start < startup.duration_ms
            || (self.controlled && self.controlled_end.is_some_and(|closed| end > closed))
        {
            return;
        }
        for key in self.quantities(target) {
            let recorded = project_method(method, key);
            if self.method(key) != Some(recorded) {
                continue;
            }
            if matches!(key, TOTAL | GROWTH) && self.accelerator() {
                // The full Ready acquisition span bounds skew independently of startup.
                if end - start > self.manifest.maximum_skew_ms || !self.ready_total(reading) {
                    continue;
                }
                if key == GROWTH && !reading.gpus.iter().all(|g| g.others_bytes == Some(0)) {
                    continue;
                }
            }
            if let Some(observed) = self.observation(reading, key, Some(end)) {
                ready.push(observed);
            }
        }
    }

    fn bound(
        &self,
        startup: &Startup,
        peak: &MemoryPeak,
        key: Quantity,
        row: &mut StartupPoolReport,
    ) -> Result<Option<(u64, u64)>, &'static str> {
        let Some(evidence) = startup.evidence.as_ref() else {
            return Ok(None);
        };
        let relevant = evidence.bounds.iter().find(|b| {
            (b.quantity(), b.gpu_index) == key
                || (key == TOTAL && self.eligible_growth() && (b.quantity(), b.gpu_index) == GROWTH)
        });
        let mut keys = BTreeSet::new();
        let valid_keys = evidence.bounds.iter().all(|b| {
            let target = (b.quantity(), b.gpu_index);
            self.valid_target(target) && keys.insert(target)
        });
        let Some(bound) = relevant else {
            return if valid_keys {
                Ok(None)
            } else {
                Err("invalid or duplicate startup bound target")
            };
        };
        row.bound = Some(*bound);
        row.bound_status = Some("invalid");
        if !valid_keys || (key == TOTAL && keys.contains(&TOTAL) && keys.contains(&GROWTH)) {
            return Err("invalid or duplicate startup bound target");
        }
        let duration = startup.duration_ms;
        let (start, end) =
            endpoints(bound.span.as_ref()).ok_or("startup bound interval is absent or reversed")?;
        let bytes = bound
            .upper_bytes
            .ok_or("startup bound has no enclosing byte count")?;
        match (bound.method(), bound.scope(), key) {
            (
                StartupBoundMethod::SampledDeviceUsed,
                StartupBoundScope::DedicatedDevice,
                (MemoryQuantity::Gpu, Some(index)),
            ) if self.machine.gpus.get(index as usize).is_some_and(|gpu| {
                gpu.memory_architecture() == MemoryArchitecture::Dedicated
                    && gpu.memory_bytes.is_some_and(|total| bytes <= total)
            }) && (end < duration || !self.controlled && end == duration)
                && bound.missed_sample_slots.is_some_and(|missed| {
                    let interval = u64::from(peak.interval_ms);
                    let due = duration.div_ceil(interval);
                    let possible_final = !self.controlled && duration.is_multiple_of(interval);
                    u64::from(missed) <= due.saturating_add(u64::from(possible_final))
                        && (missed != 0
                            || (start < interval && (end / interval).saturating_add(1) >= due))
                }) =>
            {
                row.bound_status = Some("sampled_only");
                Ok(None)
            }
            (
                StartupBoundMethod::SampledHostUsedIncrease,
                StartupBoundScope::UnifiedPool,
                TOTAL,
            ) if self.eligible_growth()
                && bound.quantity() == MemoryQuantity::HostUsedIncrease
                && bound.gpu_index.is_none()
                && self
                    .machine
                    .host_memory_bytes
                    .is_some_and(|total| bytes <= total)
                && end < duration =>
            {
                row.bound_status = Some("sampled_only");
                Ok(None)
            }
            (StartupBoundMethod::CgroupChargeHighWater, StartupBoundScope::WorkloadHost, HOST)
                if self.method(HOST).is_some()
                    && bound.samples.is_none()
                    && self
                        .non_execution(startup)
                        .is_none_or(|stopped| start >= stopped)
                    && start < duration
                    && end >= duration
                    && bound.missed_sample_slots.is_none()
                    && (if self.controlled {
                        self.controlled_end.is_none_or(|closed| end <= closed)
                    } else {
                        // A slot opening at the floored Ready timestamp proves that Ready
                        // actually fell after it, so an enclosure ending there is too short.
                        let interval = u64::from(peak.interval_ms);
                        let rounded_final = duration.is_multiple_of(interval)
                            && pool_quality(peak, HOST)
                                .and_then(|p| {
                                    Some(
                                        u64::from(p.usable_reads?.checked_sub(p.late_reads?)?)
                                            + u64::from(p.missed_slots?),
                                    )
                                })
                                .is_some_and(|slots| slots > duration / interval);
                        (!rounded_final || end > duration)
                            && endpoints(startup.ready_acquisition.as_ref())
                                .is_some_and(|(a, b)| a >= duration && (a..=b).contains(&end))
                    }) =>
            {
                if pool_quality(peak, HOST)
                    .is_some_and(|q| q.first_usable_offset_ms.is_some_and(|first| first >= start))
                    && row
                        .observed
                        .iter()
                        .any(|o| o.quantity == MemoryQuantity::Host && o.bytes > bytes)
                {
                    return Err("startup charge bound is below a contained host observation");
                }
                if row.demand_bytes.is_none_or(|demand| bytes > demand) {
                    row.bound_status = Some("above_demand_or_demand_unknown");
                    return Ok(None);
                }
                row.bound_status = Some("continuous_host_charge");
                // The producer rounds the enclosure inward and requires it to reach exact Ready.
                Ok(Some((start, end)))
            }
            _ => {
                row.bound_status = Some("unsupported_scope_or_interval");
                Err("startup bound method, scope or interval is unsupported for this pool")
            }
        }
    }

    fn hardware_decision(
        &self,
        peak: &MemoryPeak,
        target: Quantity,
        row: &StartupPoolReport,
        duration: u64,
        attempted: u32,
    ) -> Decision {
        let unavailable = Decision::insufficient("no comparable independent startup series");
        let Some(bound) = row.bound.as_ref() else {
            return unavailable;
        };
        let Some(samples) = bound.samples else {
            return unavailable;
        };
        if !self.controlled
            || self.components_only
            || !self.accelerator()
            || self.manifest.memory_method.gpu_source() != GpuMemorySource::ProcessObservations
            || row.bound_status != Some("sampled_only")
        {
            return unavailable;
        }
        let Some((first, last)) = endpoints(bound.span.as_ref()) else {
            return unavailable;
        };
        let interval = u64::from(peak.interval_ms);
        let due = duration.div_ceil(interval);
        if u64::from(attempted) != due
            || samples.usable_reads != Some(attempted)
            || bound.missed_sample_slots != Some(0)
            || samples.late_reads != Some(0)
            || first >= interval
            || last >= duration
            || last / interval != due - 1
            || (due == 1 && first != last)
            || samples.peak_offset_ms.is_none_or(|offset| {
                !(first..=last).contains(&offset)
                    || (offset / interval == 0 && offset != first)
                    || (offset / interval == due - 1 && offset != last)
            })
        {
            return Decision::insufficient("incomplete independent startup sample schedule");
        }
        let Some((bytes, demand)) = bound.upper_bytes.zip(row.demand_bytes) else {
            return unavailable;
        };
        let Some(count) = pool_quality(peak, target).and_then(|pool| pool.usable_reads) else {
            return unavailable;
        };
        if count == 0
            || samples.overlap_reads != Some(count)
            || samples.below_attributed_reads != Some(0)
            || row.observed.iter().any(|o| o.bytes > bytes)
            || (target == TOTAL
                && pool_quality(peak, GROWTH).and_then(|p| p.usable_reads) != Some(count))
        {
            return Decision::insufficient(
                "hardware samples lack consistent overlap with attributed startup readings",
            );
        }
        if bytes > demand {
            return Decision::insufficient(format!(
                "independent startup sample exceeds demand by {} bytes; not an attributed overrun",
                bytes - demand
            ));
        }
        Decision::passed()
    }

    fn non_execution(&self, startup: &Startup) -> Option<u64> {
        let evidence = startup.evidence.as_ref()?;
        let (start, end) = endpoints(evidence.non_execution.as_ref())?;
        // Only the controlled writer records this explicit stopped-workload interval. The
        // creation timestamp and PreCreate gap reason by themselves prove no such interval.
        (self.controlled
            && start == 0
            && end > 0
            && end <= startup.duration_ms
            && evidence
                .created_since_launch_ms
                .is_some_and(|created| created <= end))
        .then_some(end)
    }

    fn valid_target(&self, (quantity, gpu): Quantity) -> bool {
        match quantity {
            MemoryQuantity::Gpu => {
                self.accelerator() && gpu.is_some_and(|i| (i as usize) < self.machine.gpus.len())
            }
            MemoryQuantity::Host => self.accelerator() && gpu.is_none(),
            MemoryQuantity::Total => gpu.is_none(),
            MemoryQuantity::HostUsedIncrease => self.eligible_growth() && gpu.is_none(),
            _ => false,
        }
    }

    fn method(&self, key: Quantity) -> Option<MemoryMethod> {
        let method = self.manifest.memory_method;
        let measured_host = method.host() == HostMemoryMethod::CgroupChargedLessPageCache;
        let eligible = match key.0 {
            MemoryQuantity::Gpu => self.accelerator(),
            MemoryQuantity::Host => measured_host && self.accelerator(),
            MemoryQuantity::Total => {
                (self.accelerator() && measured_host)
                    || (method.gpu_scope() == AttributedScope::ProcessTree
                        && method.host() == HostMemoryMethod::NotApplicable)
            }
            MemoryQuantity::HostUsedIncrease => self.eligible_growth() && measured_host,
            _ => false,
        };
        eligible.then(|| project_method(method, key))
    }

    fn quantities(&self, key: Quantity) -> Vec<Quantity> {
        let mut quantities = vec![key];
        if key == TOTAL && self.accelerator() {
            if self.eligible_growth() {
                quantities.push(GROWTH);
            }
            // A component can contradict a unified demand, never prove it fits.
            quantities.push(HOST);
            quantities.extend(
                (0..self.machine.gpus.len()).map(|i| (MemoryQuantity::Gpu, Some(i as u32))),
            );
        }
        quantities
    }

    fn observation(
        &self,
        reading: &MemoryReading,
        key: Quantity,
        offset_ms: Option<u64>,
    ) -> Option<StartupObservation> {
        let bytes = match key.0 {
            MemoryQuantity::Gpu if reading.gpus.len() == self.machine.gpus.len() => {
                reading.gpus.get(key.1? as usize)?.bytes
            }
            MemoryQuantity::Host => reading.host_bytes?,
            MemoryQuantity::Total
                if self.accelerator()
                    && reading.gpus.len() == self.machine.gpus.len()
                    && reading.host_bytes.is_some() =>
            {
                reading.total_bytes?
            }
            MemoryQuantity::Total
                if !self.accelerator()
                    && reading.host_bytes.is_none()
                    && self.machine.gpus.len() == 1
                    && match reading.gpus.as_slice() {
                        [] => true,
                        [gpu] => Some(gpu.bytes) == reading.total_bytes,
                        _ => false,
                    } =>
            {
                reading.total_bytes?
            }
            MemoryQuantity::HostUsedIncrease
                if reading.total_bytes.is_some()
                    && reading.host_bytes.is_some()
                    && reading.gpus.len() == self.machine.gpus.len() =>
            {
                reading.host_used_increase_bytes?
            }
            _ => return None,
        };
        Some(StartupObservation {
            quantity: key.0,
            gpu_index: key.1,
            source: self.source(key),
            bytes,
            offset_ms,
        })
    }

    fn source(&self, key: Quantity) -> &'static str {
        match key.0 {
            MemoryQuantity::Gpu => "accelerator-bytes",
            MemoryQuantity::Host => "host-bytes",
            MemoryQuantity::Total if self.accelerator() => "synchronized-total",
            MemoryQuantity::Total => "process-tree-footprint",
            _ => "host-used-increase",
        }
    }

    fn ready_total(&self, reading: &MemoryReading) -> bool {
        let Some(host) = reading.host_bytes else {
            return false;
        };
        reading.gpus.len() == self.machine.gpus.len()
            && reading
                .gpus
                .iter()
                .try_fold(host, |sum, gpu| sum.checked_add(gpu.bytes))
                .is_some_and(|sum| Some(sum) == reading.total_bytes)
    }

    fn accelerator(&self) -> bool {
        self.manifest.memory_method.gpu_scope() == AttributedScope::Accelerator
    }

    fn eligible_growth(&self) -> bool {
        self.controlled
            && self.accelerator()
            && self
                .machine
                .gpus
                .iter()
                .all(|g| g.memory_architecture() == MemoryArchitecture::Unified)
    }
}

fn project_method(method: MemoryMethod, (quantity, _): Quantity) -> MemoryMethod {
    match quantity {
        MemoryQuantity::Gpu => MemoryMethod {
            host: HostMemoryMethod::Unspecified.into(),
            ..method
        },
        MemoryQuantity::Host => MemoryMethod {
            host: method.host,
            ..Default::default()
        },
        _ => method,
    }
}

fn pool_quality(peak: &MemoryPeak, key: Quantity) -> Option<&PoolReadQuality> {
    let mut pools = peak
        .read_quality
        .as_ref()?
        .pools
        .iter()
        .filter(|p| (p.quantity(), p.gpu_index) == key);
    let pool = pools.next()?;
    pools.next().is_none().then_some(pool)
}

fn endpoints(span: Option<&LaunchTimeSpan>) -> Option<(u64, u64)> {
    let (start, end) = span?.start_since_launch_ms.zip(span?.end_since_launch_ms)?;
    (start <= end).then_some((start, end))
}

fn span(start: u64, end: u64) -> LaunchTimeSpan {
    LaunchTimeSpan {
        start_since_launch_ms: Some(start),
        end_since_launch_ms: Some(end),
    }
}

fn overrun(values: &[StartupObservation], demand: Option<u64>) -> Option<u64> {
    let demand = demand?;
    values
        .iter()
        .filter_map(|v| v.bytes.checked_sub(demand))
        .filter(|&delta| delta > 0)
        .max()
}
