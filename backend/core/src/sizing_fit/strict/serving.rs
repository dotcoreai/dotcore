//! Ordinary memory hours and router summaries for one verified engine start.
//!
//! Only a closed batch wholly inside a known interval can place completions in that hour.
//! Even then the summary says nothing about which request caused a peak or joint progress.

use std::collections::BTreeMap;

use dotcore_proto::dotcore::telemetry::record::v1::{
    CapacityPoolKind, LaunchLine, MemoryPeak, MemoryQuantity, RecordLine, RequestBatch,
    RequestContinuity, RequestLoad, Stop, StopReason, TimingSource, record_line::Line,
};
use serde::Serialize;

use super::{
    CandidateEvaluation, CellReport, Decision, EvidenceManifest, PoolComparison, RequiredClaims,
    StartupObservation, Verdict, startup,
};
use crate::sizing_fit::{RealizationGrowth, WarmGrowthReport, readings::HOST_BYTES_READING};

const HOUR_MS: u64 = 3_600_000;

/// Evidence after readiness, never additional independent training observations.
#[derive(Debug, Serialize)]
pub struct ServingReport {
    pub windows: Vec<ServingWindow>,
    pub batches: Vec<Batch>,
    pub conflicting_ids: Vec<String>,
    pub timeline: Decision,
    pub continuity: Decision,
}

/// One ordinary memory hour, possibly shortened by an observed stop.
#[derive(Debug, Serialize)]
pub struct ServingWindow {
    pub record_id: String,
    pub hour: u32,
    pub start_since_ready_ms: u64,
    pub end_since_ready_ms: Option<u64>,

    /// Where the readings end: the engine's reported exit when known, else the window's end.
    pub measured_end_since_ready_ms: Option<u64>,
    pub stop: Option<Stop>,
    pub peak: Option<MemoryPeak>,
    pub samples: Vec<ServingSample>,
    pub comparisons: Vec<PoolComparison>,
}

impl ServingWindow {
    /// Whether the engine stopped as the hour opened, so there was nothing to measure in it.
    pub(super) fn is_empty(&self) -> bool {
        self.measured_end_since_ready_ms == Some(self.start_since_ready_ms) && self.peak.is_none()
    }
}

/// A workload observation compared only to a compatible Ready reading.
#[derive(Debug, Serialize)]
pub struct ServingSample {
    #[serde(flatten)]
    pub observation: StartupObservation,
    pub growth_bytes: Option<i128>,
    pub complete: bool,
}

/// An unthinned load summary and evidence of its scope, without individual samples.
#[derive(Debug, Serialize)]
pub struct Batch {
    pub record_id: String,
    pub start_since_ready_ms: i64,
    pub via_peer: bool,
    pub clock_uncertainty_ms: Option<u64>,
    pub load: Option<RequestLoad>,
    pub continuity: Option<RequestContinuity>,
    pub dropped_samples: u32,
    pub retained_samples: usize,
    pub window_record_id: Option<String>,
    pub association: Decision,
}

pub(super) fn collect<'a>(
    manifest: &EvidenceManifest,
    launch: &LaunchLine,
    records: impl Iterator<Item = (&'a str, &'a [&'a RecordLine])>,
) -> ServingReport {
    let mut windows = Vec::new();
    let mut requests = Vec::new();
    let mut conflicting_ids = Vec::new();
    let mut memory_conflict = false;
    for (id, copies) in records {
        if id.is_empty() || copies.len() != 1 {
            memory_conflict |= copies
                .iter()
                .any(|line| matches!(line.line, Some(Line::Memory(_))));
            conflicting_ids.push(id.to_owned());
            continue;
        }
        match copies[0].line.as_ref() {
            Some(Line::Memory(memory)) => {
                let start = u64::from(memory.hour_since_ready) * HOUR_MS;
                let end = match memory.stop {
                    None => Some(start + HOUR_MS),
                    Some(stop)
                        if !matches!(
                            stop.reason(),
                            StopReason::Unspecified | StopReason::BackendDown
                        ) =>
                    {
                        stop.since_ready_ms.filter(|&seen| {
                            let exit = stop.exit_since_ready_ms.unwrap_or(seen);
                            start <= exit && exit <= seen && seen < start + HOUR_MS
                        })
                    }
                    _ => None,
                };
                // A stopped engine holds no memory, so its readings are due only until its exit.
                let measured_end = memory
                    .stop
                    .and_then(|stop| stop.exit_since_ready_ms)
                    .filter(|_| end.is_some())
                    .or(end);
                let samples = memory.peak.as_ref().map_or_else(Vec::new, |peak| {
                    // An unobserved stop leaves only lower bounds from the enclosing hour.
                    let duration = measured_end.unwrap_or(start + HOUR_MS) - start;
                    let mut samples = startup::serving_samples(
                        manifest,
                        launch,
                        peak,
                        duration,
                        memory
                            .stop
                            .is_some_and(|stop| stop.reason() == StopReason::Stopped),
                    );
                    for sample in &mut samples {
                        sample.complete &= end.is_some();
                    }
                    samples
                });
                windows.push(ServingWindow {
                    record_id: id.into(),
                    hour: memory.hour_since_ready,
                    start_since_ready_ms: start,
                    end_since_ready_ms: end,
                    measured_end_since_ready_ms: measured_end,
                    stop: memory.stop,
                    peak: memory.peak.clone(),
                    samples,
                    comparisons: Vec::new(),
                });
            }
            Some(Line::Requests(batch)) => requests.push((id, batch)),
            _ => conflicting_ids.push(id.to_owned()),
        }
    }
    windows.sort_by_key(|w| w.hour);
    requests.sort_by_key(|(_, batch)| batch.start_since_ready_ms);
    let ambiguous = memory_conflict
        || windows
            .windows(2)
            .any(|w| w[0].hour == w[1].hour || w[0].stop.is_some());
    let timeline = if ambiguous {
        Decision::contradicted("conflicting records, duplicate hour or observations after stop")
    } else if !windows
        .iter()
        .enumerate()
        .all(|(i, w)| i == w.hour as usize)
    {
        Decision::insufficient("missing memory hour since Ready")
    } else if windows
        .last()
        .is_none_or(|w| w.stop.is_none() || w.end_since_ready_ms.is_none())
    {
        Decision::insufficient("missing stop or unknown end since Ready")
    } else {
        Decision::passed()
    };
    let mut batches = Vec::new();
    for (i, &(id, batch)) in requests.iter().enumerate() {
        let overlaps = i > 0 && overlaps(requests[i - 1].1, batch)
            || requests
                .get(i + 1)
                .is_some_and(|(_, next)| overlaps(batch, next));
        let result = if ambiguous || overlaps || !conflicting_ids.is_empty() {
            Err("conflicting record or overlapping router batches")
        } else {
            associate(batch, &windows)
        };
        batches.push(Batch {
            record_id: id.into(),
            start_since_ready_ms: batch.start_since_ready_ms,
            via_peer: batch.via_peer,
            clock_uncertainty_ms: batch.clock_uncertainty_ms,
            load: batch.load,
            continuity: batch.continuity,
            retained_samples: batch.samples.len(),
            dropped_samples: batch.dropped_samples,
            window_record_id: result.ok().map(str::to_owned),
            association: result.map_or_else(Decision::insufficient, |_| Decision::passed()),
        });
    }
    let continuity = if timeline.outcome != Verdict::Passed {
        Decision::insufficient("memory timeline has no verified uninterrupted extent")
    } else if batches.windows(2).any(|pair| {
        pair[0]
            .continuity
            .zip(pair[1].continuity)
            .is_some_and(|(a, b)| {
                a.epoch != b.epoch || a.next_attempt_sequence != b.first_attempt_sequence
            })
    }) {
        Decision::insufficient("router epoch changed or attempt sequences are not consecutive")
    } else if continuous(&batches, &windows) {
        Decision::passed()
    } else {
        Decision::insufficient(
            "request summaries lack a witnessed opening, uninterrupted sequence or terminal closure",
        )
    };
    ServingReport {
        windows,
        batches,
        conflicting_ids,
        timeline,
        continuity,
    }
}

fn overlaps(first: &RequestBatch, second: &RequestBatch) -> bool {
    first.start_since_ready_ms == second.start_since_ready_ms
        || first
            .continuity
            .and_then(|c| c.end_since_ready_ms)
            .is_some_and(|end| end > second.start_since_ready_ms)
}

fn associate<'a>(
    batch: &RequestBatch,
    windows: &'a [ServingWindow],
) -> Result<&'a str, &'static str> {
    let facts = batch.continuity.ok_or("no router continuity evidence")?;
    let load = batch.load.ok_or("missing load summary")?;
    let finished: u64 = [
        load.succeeded,
        load.cancelled,
        load.memory_refused,
        load.rejected,
        load.timed_out_waiting,
        load.other_errors,
    ]
    .into_iter()
    .map(u64::from)
    .sum();
    if batch.timing_source() != TimingSource::Router
        || facts.epoch.is_none()
        || facts.lost_attempts != Some(0)
        || facts.unmatched_attempts != Some(0)
        || !facts
            .first_attempt_sequence
            .zip(facts.next_attempt_sequence)
            .is_some_and(|(first, next)| first > 0 && next.checked_sub(first) == Some(finished))
        || finished != batch.samples.len() as u64 + u64::from(batch.dropped_samples)
    {
        return Err("missing, lost, unmatched or inconsistent attempt counts");
    }
    let error = batch
        .clock_uncertainty_ms
        .ok_or("unknown router clock error")?;
    let start = u64::try_from(batch.start_since_ready_ms).ok();
    let end = facts
        .end_since_ready_ms
        .and_then(|at| u64::try_from(at).ok());
    let (start, end) = start
        .zip(end)
        .filter(|(start, end)| start < end)
        .ok_or("unclosed or invalid batch interval")?;
    let index = windows
        .binary_search_by_key(&(start / HOUR_MS), |w| u64::from(w.hour))
        .map_err(|_| "missing memory hour")?;
    let window = &windows[index];
    if start
        .checked_sub(error)
        .is_none_or(|at| at < window.start_since_ready_ms)
        || !end
            .checked_add(error)
            .zip(window.end_since_ready_ms)
            .is_some_and(|(at, limit)| at <= limit)
        || window.samples.is_empty()
    {
        return Err("batch not contained in one measured memory interval");
    }
    Ok(&window.record_id)
}

fn continuous(batches: &[Batch], windows: &[ServingWindow]) -> bool {
    let mut outstanding = 0_u64;
    let mut next = 1;
    let mut at = 0;
    let mut epoch = None;
    for (i, batch) in batches.iter().enumerate() {
        let Some(facts) = batch.continuity else {
            return false;
        };
        if batch.window_record_id.is_none()
            || batch.clock_uncertainty_ms != Some(0)
            || batch.start_since_ready_ms != at
            || facts.first_attempt_sequence != Some(next)
            || facts.terminal != Some(i + 1 == batches.len())
            || epoch.is_some() && epoch != facts.epoch
        {
            return false;
        }
        let Some(load) = batch.load else { return false };
        let Some(remaining) = outstanding
            .checked_add(u64::from(load.started))
            .and_then(|count| {
                count.checked_sub(batch.retained_samples as u64 + u64::from(batch.dropped_samples))
            })
        else {
            return false;
        };
        outstanding = remaining;
        epoch = facts.epoch;
        at = facts.end_since_ready_ms.unwrap();
        next = facts.next_attempt_sequence.unwrap();
    }
    !batches.is_empty()
        && outstanding == 0
        && windows.last().and_then(|w| w.end_since_ready_ms) == Some(at as u64)
}

impl ServingReport {
    pub(super) fn score(
        &mut self,
        required: &RequiredClaims,
        evaluation: &CandidateEvaluation,
        claims: &mut BTreeMap<&'static str, Decision>,
    ) {
        if required.serving_requests {
            let witnessed = self.batches.iter().any(|b| {
                b.window_record_id.is_some() && b.load.is_some_and(|load| load.succeeded > 0)
            });
            claims.insert(
                "serving_requests",
                if witnessed {
                    Decision::passed()
                } else {
                    Decision::insufficient("no successful completion in a verified memory interval")
                },
            );
        }
        if required.request_continuity {
            claims.insert("request_continuity", self.continuity.clone());
        }
        let unified =
            matches!(evaluation.pools.as_slice(), [pool] if pool.kind == CapacityPoolKind::Host);
        let mut complete = self.timeline.outcome == Verdict::Passed;
        let mut shortfall = None;
        for window in &mut self.windows {
            if window.is_empty() {
                continue;
            }
            for (index, pool) in evaluation.pools.iter().enumerate() {
                let (quantity, device) = match pool.kind {
                    CapacityPoolKind::Device => (MemoryQuantity::Gpu, Some(index as u32)),
                    _ if unified => (MemoryQuantity::Total, None),
                    _ if evaluation.direct_host_prediction => (MemoryQuantity::Host, None),
                    _ => {
                        complete &= !required.require_host;
                        continue;
                    }
                };
                let mut covered = false;
                for sample in &window.samples {
                    let o = &sample.observation;
                    let primary = (o.quantity, o.gpu_index) == (quantity, device);
                    if !primary && !unified {
                        continue;
                    }
                    covered |= primary && sample.complete;
                    // A component on unified memory can disprove a fit, never prove one.
                    if primary || o.bytes > pool.demand_bytes {
                        window.comparisons.push(PoolComparison::new(
                            "serving",
                            index,
                            o.source,
                            o.bytes,
                            pool.raw_bytes,
                            Some(pool.demand_bytes),
                            primary && sample.complete,
                        ));
                    }
                    if o.bytes > pool.demand_bytes {
                        shortfall = shortfall.max(Some(o.bytes - pool.demand_bytes));
                    }
                }
                complete &= covered;
            }
        }
        if required.window_safety || required.require_host {
            let decision = if let Some(bytes) = shortfall {
                Decision::contradicted(format!(
                    "observed serving demand shortfall of {bytes} bytes"
                ))
            } else if complete && self.windows.iter().any(|w| !w.comparisons.is_empty()) {
                Decision::passed()
            } else {
                Decision::insufficient(
                    "missing stop, hour or compatible coverage of a serving pool",
                )
            };
            claims.insert("window_safety", decision);
        }
    }
}

/// Growth of each selected launch from its reading at ready to its largest comparable serving
/// reading, unknown where the launch has none.
pub(super) fn warm_growth(cells: &[CellReport]) -> WarmGrowthReport {
    WarmGrowthReport::new(
        cells
            .iter()
            .filter_map(|cell| {
                Some(RealizationGrowth::new(
                    cell.launch_key.clone()?,
                    cell.selected_bytes,
                    largest_serving_bytes(cell),
                ))
            })
            .collect(),
    )
}

fn largest_serving_bytes(cell: &CellReport) -> Option<u64> {
    let serving = cell.serving.as_ref()?;
    if serving.timeline.outcome == Verdict::Contradicted {
        return None;
    }
    let multi = cell
        .startup
        .as_ref()
        .and_then(|s| s.ready.as_ref())
        .is_some_and(|r| r.gpus.len() > 1);
    serving
        .windows
        .iter()
        .flat_map(|w| &w.samples)
        .filter(|s| {
            s.growth_bytes.is_some()
                && match cell.selected_source {
                    Some("accelerator-bytes") => {
                        !multi && s.observation.quantity == MemoryQuantity::Gpu
                    }
                    Some(HOST_BYTES_READING) => s.observation.quantity == MemoryQuantity::Host,
                    _ => s.observation.quantity == MemoryQuantity::Total,
                }
        })
        .map(|s| s.observation.bytes)
        .max()
}
