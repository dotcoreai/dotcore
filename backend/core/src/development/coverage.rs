//! Coverage of a controlled memory measurement.
//!
//! Each window accounts for scheduled opportunities as well as the samples that made it back.
//! Memory values are reduced online, so a long window does not grow the recorder's memory use.

use std::time::Duration;

use dotcore_proto::dotcore::telemetry::record::v1::{MemoryPeak, SamplingCoverage};

use crate::hardware::memory_reading::{PeakReadings, Reading};

pub(super) struct Window {
    start: u64,
    peak: PeakReadings,
    first: Option<u64>,
    last: Option<u64>,
    count: u32,
    late: u32,
    longest_gap: u64,
    pending: Option<(u64, u64, Reading)>,
}

impl Window {
    pub(super) fn new(start: u64) -> Self {
        Self {
            start,
            peak: PeakReadings::default(),
            first: None,
            last: None,
            count: 0,
            late: 0,
            longest_gap: 0,
            pending: None,
        }
    }

    pub(super) fn add(&mut self, scheduled: u64, completed: u64, reading: Reading, interval: u64) {
        if scheduled < self.start {
            return;
        }
        if let Some(previous) = self.pending.replace((scheduled, completed, reading)) {
            self.record(previous, interval);
        }
    }

    pub(super) fn close(mut self, end: u64, interval: u64, normal: bool) -> MemoryPeak {
        // A completion at the same recorded millisecond as the end is outside [start, end).
        if let Some(pending) = self.pending.take().filter(|p| p.1 < end) {
            self.record(pending, interval);
        }
        let scheduled = end
            .div_ceil(interval)
            .saturating_sub(self.start.div_ceil(interval));
        let missing = u32::try_from(scheduled)
            .unwrap_or(u32::MAX)
            .saturating_sub(self.count);
        let coverage = SamplingCoverage {
            start_since_launch_ms: self.start,
            end_since_launch_ms: end,
            first_sample_since_launch_ms: self.first,
            last_sample_since_launch_ms: self.last,
            missing_samples: missing,
            late_samples: self.late,
            longest_gap_ms: self.last.map(|last| self.longest_gap.max(end - last)),
            complete: normal && self.count > 0 && missing == 0 && self.late == 0,
        };
        let mut peak = self
            .peak
            .peak(Duration::from_millis(interval))
            .unwrap_or_else(|| MemoryPeak {
                interval_ms: u32::try_from(interval).unwrap_or(u32::MAX),
                ..MemoryPeak::default()
            });
        peak.coverage = Some(coverage);
        peak
    }

    fn record(&mut self, (scheduled, completed, reading): (u64, u64, Reading), interval: u64) {
        self.first.get_or_insert(completed);
        self.longest_gap = self
            .longest_gap
            .max(completed - self.last.unwrap_or(self.start));
        self.last = Some(completed);
        self.count += 1;
        self.late += u32::from(completed >= scheduled + interval);
        self.peak.add(&reading, completed - self.start);
    }
}
#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::telemetry::record::v1::{MemoryReading, SamplingCoverage};

    use super::*;
    use crate::hardware::memory_reading::Reading;

    #[test]
    fn startup_records_unobserved_slots_lateness_and_the_highest_synchronized_reading() {
        let mut window = Window::new(0);
        window.add(0, 28, reading(8), 25);
        window.add(50, 54, reading(4), 25);
        let peak = window.close(80, 25, true);
        assert_eq!(peak.reading_count, 2);
        assert_eq!(peak.highest.as_ref().and_then(|r| r.total_bytes), Some(8));
        assert_eq!(peak.highest_total_offset_ms, 28);
        assert_eq!(
            peak.coverage,
            Some(SamplingCoverage {
                start_since_launch_ms: 0,
                end_since_launch_ms: 80,
                first_sample_since_launch_ms: Some(28),
                last_sample_since_launch_ms: Some(54),
                missing_samples: 2,
                late_samples: 1,
                longest_gap_ms: Some(28),
                complete: false,
            })
        );
    }

    #[test]
    fn a_read_scheduled_before_a_window_or_finishing_at_its_end_does_not_enter_it() {
        let mut window = Window::new(31);
        window.add(25, 35, reading(99), 25);
        window.add(50, 55, reading(5), 25);
        window.add(75, 100, reading(100), 25);
        let peak = window.close(100, 25, true);
        let coverage = peak.coverage.expect("coverage");
        assert_eq!(peak.highest.as_ref().and_then(|r| r.total_bytes), Some(5));
        assert_eq!(
            (
                coverage.first_sample_since_launch_ms,
                coverage.last_sample_since_launch_ms
            ),
            (Some(55), Some(55))
        );
        assert_eq!(
            (
                coverage.missing_samples,
                coverage.late_samples,
                coverage.complete
            ),
            (1, 0, false)
        );
    }

    #[test]
    fn uninterrupted_windows_need_usable_readings_and_no_gaps() {
        let mut window = Window::new(31);
        window.add(50, 52, reading(5), 25);
        window.add(75, 79, reading(7), 25);
        let peak = window.close(100, 25, true);
        assert!(peak.coverage.expect("coverage").complete);
        let peak = Window::new(31).close(100, 25, false);
        assert_eq!(peak.highest, None);
        assert_eq!(peak.coverage.expect("coverage").missing_samples, 2);
    }

    fn reading(total: u64) -> Reading {
        Reading {
            reading: MemoryReading {
                total_bytes: Some(total),
                ..Default::default()
            },
            host_method: None,
        }
    }
}
