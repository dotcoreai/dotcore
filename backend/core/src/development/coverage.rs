//! Coverage of a controlled memory measurement.
//!
//! A window keeps both partial and whole-workload peaks, but only whole-workload readings cover
//! scheduled slots. Memory values are reduced as they arrive, so long windows use bounded memory.

use std::time::Duration;

use dotcore_proto::dotcore::telemetry::record::v1::{MemoryPeak, SamplingCoverage};

use crate::hardware::memory_reading::{PeakReadings, Reading};
use crate::telemetry::{SamplingSlots, all_samples_on_time};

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
        if let Some(pending) = self
            .pending
            .take()
            .filter(|p| (self.start..end).contains(&p.1))
        {
            self.record(pending, interval);
        }
        let slots = SamplingSlots::new(interval)
            .expect("positive sampling interval")
            .scheduled(self.start..end);
        let missing = u32::try_from(slots.end.saturating_sub(slots.start))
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
            complete: normal && all_samples_on_time(self.count, missing, self.late),
        };
        let mut peak = self
            .peak
            .peak(Duration::from_millis(interval))
            .unwrap_or_else(|| MemoryPeak {
                interval_ms: u32::try_from(interval).unwrap_or(u32::MAX),
                ..MemoryPeak::default()
            });
        peak.reading_count = self.count;
        peak.coverage = Some(coverage);
        peak
    }

    fn record(&mut self, (scheduled, completed, reading): (u64, u64, Reading), interval: u64) {
        self.peak.add(&reading, completed - self.start);
        // Coverage describes the whole workload. Partial bytes can raise a measured peak, but
        // they cannot fill a gap in the synchronized readings.
        if reading.reading.total_bytes.is_none() {
            return;
        }
        self.first.get_or_insert(completed);
        self.longest_gap = self
            .longest_gap
            .max(completed - self.last.unwrap_or(self.start));
        self.last = Some(completed);
        self.count += 1;
        let slots = SamplingSlots::new(interval).expect("positive sampling interval");
        self.late += u32::from(slots.containing(completed) > slots.containing(scheduled));
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::telemetry::record::v1::{
        GpuReading, MemoryReading, SamplingCoverage,
    };

    use super::*;
    use crate::hardware::memory_reading::Reading;

    #[test]
    fn startup_records_unobserved_slots_lateness_and_the_highest_synchronized_reading() {
        let mut window = Window::new(0);
        window.add(0, 25, reading(8), 25);
        window.add(50, 54, reading(4), 25);
        let peak = window.close(80, 25, true);
        assert_eq!(peak.reading_count, 2);
        assert_eq!(peak.highest.as_ref().and_then(|r| r.total_bytes), Some(8));
        assert_eq!(peak.highest_total_offset_ms, 25);
        assert_eq!(
            peak.coverage,
            Some(SamplingCoverage {
                start_since_launch_ms: 0,
                end_since_launch_ms: 80,
                first_sample_since_launch_ms: Some(25),
                last_sample_since_launch_ms: Some(54),
                missing_samples: 2,
                late_samples: 1,
                longest_gap_ms: Some(29),
                complete: false,
            })
        );
    }

    #[test]
    fn a_read_scheduled_before_a_window_or_finishing_at_its_end_does_not_enter_it() {
        for (end, completed, missing) in [(75, 76, 0), (76, 76, 1), (100, 100, 1)] {
            let mut window = Window::new(31);
            window.add(25, 35, reading(99), 25);
            window.add(50, 55, reading(5), 25);
            window.add(75, completed, reading(100), 25);
            let peak = window.close(end, 25, true);

            assert_eq!(peak.reading_count, 1);
            assert_eq!(peak.highest.as_ref().and_then(|r| r.total_bytes), Some(5));
            assert_eq!(peak.highest_total_offset_ms, 24);
            assert_eq!(
                peak.coverage,
                Some(SamplingCoverage {
                    start_since_launch_ms: 31,
                    end_since_launch_ms: end,
                    first_sample_since_launch_ms: Some(55),
                    last_sample_since_launch_ms: Some(55),
                    longest_gap_ms: Some(24.max(end - 55)),
                    missing_samples: missing,
                    late_samples: 0,
                    complete: missing == 0,
                })
            );
        }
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

    #[test]
    fn partial_slots_contribute_peaks_but_are_missing_from_whole_workload_coverage() {
        let host_only = Reading {
            reading: MemoryReading {
                host_bytes: Some(20),
                ..MemoryReading::default()
            },
            host_method: None,
        };
        let gpu_only = Reading {
            reading: MemoryReading {
                gpus: vec![GpuReading {
                    bytes: 18,
                    ..GpuReading::default()
                }],
                ..MemoryReading::default()
            },
            host_method: None,
        };
        let mut window = Window::new(0);
        window.add(0, 1, host_only, 25);
        window.add(25, 26, reading(15), 25);
        window.add(50, 51, gpu_only, 25);
        let peak = window.close(70, 25, true);
        let highest = peak.highest.unwrap();
        assert_eq!(highest.host_bytes, Some(20));
        assert_eq!(highest.gpus[0].bytes, 18);
        assert_eq!(highest.total_bytes, Some(15));
        assert_eq!(peak.highest_total_offset_ms, 26);
        assert_eq!(peak.reading_count, 1);
        assert_eq!(
            peak.coverage,
            Some(SamplingCoverage {
                start_since_launch_ms: 0,
                end_since_launch_ms: 70,
                first_sample_since_launch_ms: Some(26),
                last_sample_since_launch_ms: Some(26),
                missing_samples: 2,
                late_samples: 0,
                longest_gap_ms: Some(44),
                complete: false,
            })
        );
    }

    #[test]
    fn a_window_with_only_host_evidence_has_no_total_or_covered_slots() {
        let mut window = Window::new(0);
        window.add(
            0,
            1,
            Reading {
                reading: MemoryReading {
                    host_bytes: Some(20),
                    ..MemoryReading::default()
                },
                host_method: None,
            },
            25,
        );
        let peak = window.close(30, 25, true);
        assert_eq!(
            peak.highest,
            Some(MemoryReading {
                host_bytes: Some(20),
                ..MemoryReading::default()
            })
        );
        assert_eq!(peak.reading_count, 0);
        assert_eq!(
            peak.coverage,
            Some(SamplingCoverage {
                end_since_launch_ms: 30,
                missing_samples: 2,
                ..SamplingCoverage::default()
            })
        );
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
