//! Bounded startup observations shared by memory recorders.
//!
//! Each launch keeps one summary per stage, reader and measured quantity. Repeated problems
//! retain the first runs and the longest omitted run without storing individual samples.

use std::{ops::Range, time::Duration};

use dotcore_proto::dotcore::telemetry::record::v1::{
    LaunchTimeSpan, MemoryQuantity, StartupDiagnostics, StartupGap, StartupGapReason,
    StartupGapSummary, StartupObservationStatus, StartupReadSource, StartupSourceQuality,
    StartupStage, StartupStageKind, StartupTimingSource,
};

/// Observations of one attempt, in launch-relative time. Each reader reports settled slots
/// in order, so only the last operation can still intersect the startup cutoff.
#[derive(Default)]
pub(crate) struct StartupTrace {
    diagnostics: StartupDiagnostics,
    pending: Vec<Option<Operation>>,
    gaps: Gaps,
}

impl StartupTrace {
    /// Records a milestone or activity. Repeated observations count separately but only
    /// the slowest occurrence supplies the recorded timing.
    pub(crate) fn stage(&mut self, mut stage: StartupStage) {
        if stage.kind() == StartupStageKind::Unspecified {
            return;
        }
        // Both launch recorders floor monotonic offsets to whole milliseconds.
        if stage.source() == StartupTimingSource::RecorderMonotonic && elapsed(stage.span).is_some()
        {
            stage.timing_uncertainty_ms.get_or_insert(1);
        }
        if stage.status() == StartupObservationStatus::Observed {
            stage.count.get_or_insert(1);
        }
        let stages = &mut self.diagnostics.stages;
        if let Some(previous) = stages.iter_mut().find(|s| s.kind() == stage.kind()) {
            let count = match (previous.count, stage.count) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (a, b) => a.or(b),
            };
            if elapsed(stage.span).or(stage.duration_ms)
                > elapsed(previous.span).or(previous.duration_ms)
                || (previous.status() != StartupObservationStatus::Observed
                    && stage.status() == StartupObservationStatus::Observed)
            {
                *previous = stage;
            }
            previous.count = count;
        } else {
            stages.push(stage);
        }
    }

    /// Records one scheduled operation. Missing start means skipped; missing completion
    /// means the physical operation was still outstanding when the reader gave up.
    pub(crate) fn source(
        &mut self,
        source: StartupReadSource,
        gpu_index: Option<u32>,
        slot: Range<Duration>,
        started: Option<Duration>,
        completed: Option<Duration>,
        reason: Option<StartupGapReason>,
    ) {
        self.push(
            source,
            gpu_index,
            Operation {
                slot,
                started,
                completed,
                reason,
                slots: 1,
                repeated: false,
            },
        );
    }

    /// Records a run of full grid slots with no operation without iterating over elapsed ticks.
    pub(crate) fn skip(
        &mut self,
        source: StartupReadSource,
        gpu_index: Option<u32>,
        span: Range<Duration>,
        slots: u32,
        reason: StartupGapReason,
    ) {
        self.push(
            source,
            gpu_index,
            Operation {
                slot: span,
                started: None,
                completed: None,
                reason: Some(reason),
                repeated: false,
                slots,
            },
        );
    }

    /// Seals all physical operations at the exclusive startup boundary.
    pub(crate) fn finish(self, end: Duration) -> StartupDiagnostics {
        self.finish_at(end, end)
    }

    /// Controlled windows round their reported duration up. Only gap endpoints use
    /// that representation; the exact cutoff still determines which reads count.
    pub(crate) fn finish_controlled(self, end: Duration) -> StartupDiagnostics {
        let rounded = end.as_nanos().div_ceil(1_000_000);
        self.finish_at(
            end,
            Duration::from_millis(rounded.try_into().unwrap_or(u64::MAX)),
        )
    }

    fn finish_at(mut self, end: Duration, gap_end: Duration) -> StartupDiagnostics {
        for (source, pending) in self.diagnostics.sources.iter_mut().zip(self.pending) {
            if let Some(op) = pending {
                op.record(source, &mut self.gaps, end);
            }
        }
        self.diagnostics
            .sources
            .retain(|s| s.skipped_slots != Some(0) || s.attempted_reads != Some(0));
        self.gaps.finish(gap_end, &mut self.diagnostics);
        self.diagnostics
    }

    fn push(
        &mut self,
        source: StartupReadSource,
        gpu_index: Option<u32>,
        mut operation: Operation,
    ) {
        if source == StartupReadSource::Unspecified
            || operation.slot.is_empty()
            || operation.slots == 0
        {
            return;
        }
        let sources = &mut self.diagnostics.sources;
        let index = sources
            .iter()
            .position(|s| s.source() == source && s.gpu_index == gpu_index)
            .unwrap_or_else(|| {
                self.pending.push(None);
                sources.push(StartupSourceQuality {
                    source: source.into(),
                    gpu_index,
                    attempted_reads: Some(0),
                    completed_reads: Some(0),
                    skipped_slots: Some(0),
                    late_reads: Some(0),
                    ..Default::default()
                });
                sources.len() - 1
            });
        if let Some(previous) = self.pending[index].as_ref() {
            if previous.slot == operation.slot && previous.slots == 1 && operation.slots == 1 {
                // A prompt identity read can repeat a settled physical operation.
                // Count both costs, but only a slot with no attempts is skipped.
                if operation.started.is_none() && previous.started.is_some() {
                    return;
                }
                if previous.started.is_some() {
                    let _ = previous.record_cost(&mut sources[index], Duration::MAX);
                    operation.repeated = true;
                }
                self.pending[index] = Some(operation);
                return;
            }
            if previous.slot.end > operation.slot.start {
                return;
            }
        }
        if let Some(previous) = self.pending[index].replace(operation) {
            previous.record(&mut sources[index], &mut self.gaps, Duration::MAX);
        }
    }
}

/// Maximum possible separation between two physical reads on the same clock.
/// Reversed spans provide no timing evidence.
pub(crate) fn physical_skew(a: Range<Duration>, b: Range<Duration>) -> Option<Duration> {
    (a.start <= a.end && b.start <= b.end).then(|| a.end.max(b.end) - a.start.min(b.start))
}

struct Operation {
    repeated: bool,
    slot: Range<Duration>,
    started: Option<Duration>,
    completed: Option<Duration>,
    reason: Option<StartupGapReason>,
    slots: u32,
}

impl Operation {
    fn record(self, reader: &mut StartupSourceQuality, gaps: &mut Gaps, end: Duration) {
        if self.slot.start >= end {
            return;
        }
        // Runs use full grid boundaries. A cutoff can remove whole slots as well as
        // shorten the last one, so clip the count before coalescing the interval.
        let slots = if self.slots > 1 && end < self.slot.end {
            let elapsed = (end - self.slot.start).as_nanos();
            let width = (self.slot.end - self.slot.start).as_nanos();
            (elapsed * u128::from(self.slots)).div_ceil(width) as u32
        } else {
            self.slots
        };
        let mut reason = self.record_cost(reader, end);
        if self.repeated && self.started.is_some_and(|start| start >= end) {
            return;
        }
        if self
            .started
            .is_none_or(|start| start < self.slot.start || start >= end)
        {
            add(&mut reader.skipped_slots, slots);
            reason.get_or_insert(if self.started.is_some() {
                StartupGapReason::Cutoff
            } else {
                StartupGapReason::SchedulerSkipped
            });
        }
        if let Some(reason) = reason {
            gaps.record(
                MemoryQuantity::Unspecified,
                reader.source(),
                reader.gpu_index,
                self.slot,
                slots,
                reason,
            );
        }
    }

    fn record_cost(
        &self,
        reader: &mut StartupSourceQuality,
        end: Duration,
    ) -> Option<StartupGapReason> {
        let mut reason = self.reason;
        if let Some(start) = self.started.filter(|t| *t >= self.slot.start && *t < end) {
            add(&mut reader.attempted_reads, 1);
            let lag = micros(start - self.slot.start);
            if reader.max_scheduling_lag_us.is_none_or(|max| lag > max) {
                reader.max_scheduling_lag_us = Some(lag);
                reader.worst_scheduling_lag = Some(span(self.slot.start..start));
            }
            if let Some(done) = self.completed.filter(|t| *t >= start && *t < end) {
                add(&mut reader.completed_reads, 1);
                let cost = micros(done - start);
                let acquisition = span(start..done);
                reader.first_acquisition.get_or_insert(acquisition);
                reader.total_acquisition_us = Some(
                    reader
                        .total_acquisition_us
                        .unwrap_or(0)
                        .saturating_add(cost),
                );
                if reader.max_acquisition_us.is_none_or(|max| cost > max) {
                    reader.max_acquisition_us = Some(cost);
                    reader.worst_acquisition = Some(acquisition);
                }
                if done >= self.slot.end {
                    add(&mut reader.late_reads, 1);
                    reason.get_or_insert(StartupGapReason::Late);
                }
            } else {
                reason.get_or_insert(StartupGapReason::Cutoff);
            }
        }
        reason
    }
}

/// The open run stays separate until the next discontinuity or cutoff. This lets a run
/// grow beyond the retained prefix without keeping every omitted interval in memory.
#[derive(Default)]
pub(super) struct Gaps(Vec<(StartupGapSummary, StartupGap)>);

impl Gaps {
    pub(super) fn record(
        &mut self,
        quantity: MemoryQuantity,
        source: StartupReadSource,
        gpu_index: Option<u32>,
        interval: Range<Duration>,
        slots: u32,
        reason: StartupGapReason,
    ) {
        let next = StartupGap {
            span: Some(span(interval)),
            slots,
            reason: reason.into(),
        };
        if let Some((summary, open)) = self.0.iter_mut().find(|(s, _)| {
            s.quantity() == quantity && s.source() == source && s.gpu_index == gpu_index
        }) {
            let same_reason = open.reason() == reason;
            let current = open.span.as_mut().unwrap();
            if same_reason
                && current.end_since_launch_ms == next.span.unwrap().start_since_launch_ms
            {
                current.end_since_launch_ms = next.span.unwrap().end_since_launch_ms;
                open.slots = open.slots.saturating_add(slots);
            } else {
                retain(summary, std::mem::replace(open, next));
            }
        } else {
            self.0.push((
                StartupGapSummary {
                    quantity: quantity.into(),
                    source: source.into(),
                    gpu_index,
                    overflow_spans: Some(0),
                    ..Default::default()
                },
                next,
            ));
        }
    }

    pub(super) fn finish(self, end: Duration, diagnostics: &mut StartupDiagnostics) {
        for (mut summary, mut open) in self.0 {
            let last = open.span.as_mut().unwrap();
            last.end_since_launch_ms = last.end_since_launch_ms.min(Some(millis(end)));
            retain(&mut summary, open);
            diagnostics.gaps.push(summary);
        }
    }
}

fn retain(summary: &mut StartupGapSummary, gap: StartupGap) {
    if summary.spans.len() < 16 {
        summary.spans.push(gap);
    } else {
        add(&mut summary.overflow_spans, 1);
        if elapsed(gap.span) > elapsed(summary.worst_omitted.and_then(|g| g.span)) {
            summary.worst_omitted = Some(gap);
        }
    }
}

fn add(count: &mut Option<u32>, amount: u32) {
    *count = Some(count.unwrap_or_default().saturating_add(amount));
}

fn elapsed(span: Option<LaunchTimeSpan>) -> Option<u64> {
    let span = span?;
    span.end_since_launch_ms?
        .checked_sub(span.start_since_launch_ms?)
}

fn span(range: Range<Duration>) -> LaunchTimeSpan {
    LaunchTimeSpan {
        start_since_launch_ms: Some(millis(range.start)),
        end_since_launch_ms: Some(millis(range.end)),
    }
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().try_into().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_process_reads_keep_costs_without_creating_extra_skipped_slots() {
        let ms = Duration::from_millis;
        let process = StartupReadSource::RuntimeProcess;
        let mut trace = StartupTrace::default();
        let slot = ms(0)..ms(250);
        trace.source(process, None, slot.clone(), Some(ms(3)), Some(ms(7)), None);
        trace.source(
            process,
            None,
            slot.clone(),
            Some(ms(17)),
            Some(ms(19)),
            None,
        );
        trace.source(
            process,
            None,
            slot.clone(),
            None,
            None,
            Some(StartupGapReason::ReaderBusy),
        );
        trace.source(process, None, slot, Some(ms(25)), Some(ms(28)), None);
        let record = trace.finish(ms(25));
        let [reader] = record.sources.as_slice() else {
            panic!("one physical source")
        };
        assert_eq!(reader.attempted_reads, Some(2));
        assert_eq!(reader.completed_reads, Some(2));
        assert_eq!(reader.skipped_slots, Some(0));
        assert_eq!(reader.first_acquisition, Some(span(ms(3)..ms(7))));
        assert_eq!(reader.total_acquisition_us, Some(6_000));
        assert_eq!(reader.max_acquisition_us, Some(4_000));
        assert!(record.gaps.is_empty());
    }

    #[test]
    fn source_cost_is_separate_from_lag_and_unfinished_reads() {
        let ms = Duration::from_millis;
        let source = StartupReadSource::HardwareSnapshot;
        let mut trace = StartupTrace::default();
        trace.source(source, None, ms(0)..ms(25), Some(ms(2)), Some(ms(5)), None);
        trace.source(
            source,
            None,
            ms(25)..ms(50),
            Some(ms(26)),
            None,
            Some(StartupGapReason::Timeout),
        );
        trace.skip(
            source,
            None,
            ms(50)..ms(100),
            2,
            StartupGapReason::ReaderBusy,
        );
        trace.source(
            source,
            None,
            ms(100)..ms(125),
            Some(ms(100)),
            Some(ms(121)),
            None,
        );
        let record = trace.finish(ms(103));
        let [reader] = record.sources.as_slice() else {
            panic!()
        };
        assert_eq!(
            (
                reader.attempted_reads,
                reader.completed_reads,
                reader.skipped_slots,
                reader.late_reads
            ),
            (Some(3), Some(1), Some(2), Some(0))
        );
        assert_eq!(reader.max_scheduling_lag_us, Some(2000));
        assert_eq!(reader.total_acquisition_us, Some(3000));
        assert_eq!(reader.worst_acquisition, Some(span(ms(2)..ms(5))));
        let [gaps] = record.gaps.as_slice() else {
            panic!()
        };
        assert_eq!(
            gaps.spans
                .iter()
                .map(|g| (g.reason(), g.slots))
                .collect::<Vec<_>>(),
            [
                (StartupGapReason::Timeout, 1),
                (StartupGapReason::ReaderBusy, 2),
                (StartupGapReason::Cutoff, 1)
            ]
        );
        assert_eq!(gaps.spans[2].span, Some(span(ms(100)..ms(103))));
    }

    #[test]
    fn overflow_counts_runs_even_when_the_worst_omitted_run_changes() {
        let ms = Duration::from_millis;
        let mut trace = StartupTrace::default();
        for i in 0..48 {
            let reason = if i % 2 == 0 && i < 36 {
                StartupGapReason::ReaderBusy
            } else {
                StartupGapReason::SchedulerSkipped
            };
            trace.skip(
                StartupReadSource::RuntimeProcess,
                None,
                ms(i)..ms(i + 1),
                1,
                reason,
            );
        }
        let record = trace.finish(ms(48));
        let [summary] = record.gaps.as_slice() else {
            panic!()
        };
        assert_eq!(summary.spans.len(), 16);
        assert_eq!(summary.overflow_spans, Some(20));
        let worst = summary.worst_omitted.unwrap();
        assert_eq!(worst.slots, 13);
        assert_eq!(worst.span, Some(span(ms(35)..ms(48))));
    }

    #[test]
    fn skipped_source_runs_count_only_slots_due_before_cutoff() {
        let ms = Duration::from_millis;
        let mut trace = StartupTrace::default();
        trace.skip(
            StartupReadSource::HardwareSnapshot,
            None,
            ms(0)..ms(125),
            5,
            StartupGapReason::SchedulerSkipped,
        );
        let diagnostics = trace.finish(ms(53));
        assert_eq!(diagnostics.sources[0].skipped_slots, Some(3));
        let gap = diagnostics.gaps[0].spans[0];
        assert_eq!(gap.slots, 3);
        assert_eq!(gap.span, Some(span(ms(0)..ms(53))));
    }

    #[test]
    fn coincident_completions_do_not_establish_physical_synchronization() {
        let ms = Duration::from_millis;
        assert_eq!(physical_skew(ms(1)..ms(30), ms(29)..ms(30)), Some(ms(29)));
        assert_eq!(physical_skew(ms(7)..ms(6), ms(6)..ms(7)), None);
    }

    #[test]
    fn repeated_probes_keep_only_the_slowest_span_and_count() {
        let mut trace = StartupTrace::default();
        let ms = Duration::from_millis;
        for (a, b) in [(0, 2), (4, 13), (15, 16)] {
            trace.stage(StartupStage {
                kind: StartupStageKind::ReadinessProbe.into(),
                status: StartupObservationStatus::Observed.into(),
                span: Some(span(ms(a)..ms(b))),
                ..Default::default()
            });
        }
        let record = trace.finish(ms(20));
        let [probe] = record.stages.as_slice() else {
            panic!()
        };
        assert_eq!(probe.count, Some(3));
        assert_eq!(probe.span, Some(span(ms(4)..ms(13))));
    }
}
