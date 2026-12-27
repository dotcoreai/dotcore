//! Coverage of a controlled memory measurement.
//!
//! A window keeps both partial and whole-workload peaks, but only whole-workload readings cover
//! scheduled slots. Memory values are reduced as they arrive, so long windows use bounded memory.

use std::time::Duration;

use dotcore_proto::dotcore::telemetry::record::v1::{
    LaunchTimeSpan, MemoryPeak, MemoryQuantity, ReadGapReason, SamplingCoverage, StartupBound,
    StartupDiagnostics, StartupGapReason,
};

use crate::hardware::memory_reading::{Acquisition, HostScope, ReadingGpu, ScheduledPeak};
use crate::telemetry::all_samples_on_time;

pub(super) struct Window {
    start: u64,
    peak: ScheduledPeak,
    pending: Option<WindowReading>,
    before_identity: Option<WindowReading>,
    startup: bool,
    acquisitions: Option<(Duration, Duration)>,
}

impl Window {
    pub(super) fn new(start: u64, interval: u64, gpus: &[ReadingGpu], scope: HostScope) -> Self {
        Self {
            start,
            peak: ScheduledPeak::new(
                gpus,
                scope,
                true,
                Duration::from_millis(start.next_multiple_of(interval) - start),
                Duration::from_millis(interval),
            ),
            pending: None,
            before_identity: None,
            startup: false,
            acquisitions: None,
        }
    }

    pub(super) fn startup(interval: u64, gpus: &[ReadingGpu], scope: HostScope) -> Self {
        let mut window = Self::new(0, interval, gpus, scope);
        window.peak.track_startup();
        window.startup = true;
        window
    }
    pub(super) fn add(
        &mut self,
        scheduled: u64,
        completed: Duration,
        reading: Acquisition,
        hardware: Option<Duration>,
    ) {
        self.push(WindowReading {
            scheduled,
            started: None,
            completed,
            reading,
            hardware,
        });
    }

    pub(super) fn omit(&mut self, scheduled: u64, cutoff: Duration) {
        if scheduled >= self.start && Duration::from_millis(scheduled) < cutoff {
            if self.startup {
                if let Some(previous) = self.pending.take() {
                    self.record(previous);
                }
                self.peak
                    .omit_startup(Duration::from_millis(scheduled), StartupGapReason::Cutoff);
            } else {
                self.peak.omit_attempt();
            }
        }
    }

    pub(super) fn close(self, cutoff: Duration, normal: bool) -> MemoryPeak {
        self.seal(cutoff, normal).peak
    }

    fn push(&mut self, sample: WindowReading) {
        if sample.scheduled < self.start {
            return;
        }
        let slot = sample.scheduled;
        if let Some(previous) = self.pending.replace(sample) {
            if self.startup && previous.scheduled == slot {
                // Identity can arrive between ticks. Keep the earlier device counter,
                // but never attribute it to the workload or use it in a total.
                self.before_identity.get_or_insert(previous);
            } else {
                self.record(previous);
            }
        }
    }

    pub(super) fn seal(self, cutoff: Duration, normal: bool) -> WindowSummary {
        self.seal_with(cutoff, normal, &mut StartupDiagnostics::default())
    }

    pub(super) fn seal_with(
        mut self,
        cutoff: Duration,
        normal: bool,
        diagnostics: &mut StartupDiagnostics,
    ) -> WindowSummary {
        // Only the latest publication can land on an immediate close's exact boundary.
        if let Some(mut pending) = self.pending.take() {
            if Duration::from_millis(pending.scheduled) < cutoff && pending.completed < cutoff {
                self.record(pending);
            } else if self.startup
                && let Some(at) = pending.hardware.filter(|&at| {
                    (Duration::from_millis(pending.scheduled)..cutoff).contains(&at)
                        && at <= pending.completed
                })
            {
                // A verified workload pass can end at the cutoff even when its
                // independent device counter was acquired strictly before it.
                pending.reading.omit_workload(ReadGapReason::MissedOrLate);
                pending.completed = at;
                self.record(pending);
            } else if let Some(before) = self
                .before_identity
                .take()
                .filter(|before| before.completed < cutoff)
            {
                self.record(before);
            } else {
                self.omit(pending.scheduled, cutoff);
            }
        }
        let end = ceil_millis(cutoff);
        let duration = Duration::from_millis(end.saturating_sub(self.start));
        let (mut peak, bounds) = if self.startup {
            self.peak.finish_startup(duration, diagnostics)
        } else {
            self.peak.finish(duration)
        };
        let total = peak
            .read_quality
            .as_ref()
            .unwrap()
            .pools
            .iter()
            .find(|p| p.quantity() == MemoryQuantity::Total)
            .expect("total coverage");
        // A late total is a measured sample, but did not cover its scheduled slot on time.
        let late = total.late_reads.unwrap_or_default();
        let missing = total.missed_slots.unwrap_or_default().saturating_sub(late);
        peak.coverage = Some(SamplingCoverage {
            start_since_launch_ms: self.start,
            end_since_launch_ms: end,
            first_sample_since_launch_ms: total.first_usable_offset_ms.map(|t| self.start + t),
            last_sample_since_launch_ms: total.last_usable_offset_ms.map(|t| self.start + t),
            missing_samples: missing,
            late_samples: late,
            longest_gap_ms: total.longest_gap_ms,
            complete: normal && all_samples_on_time(peak.reading_count, missing, late),
        });
        WindowSummary {
            peak,
            bounds,
            acquisitions: self.acquisitions.map(|(start, end)| LaunchTimeSpan {
                start_since_launch_ms: Some(millis(start)),
                end_since_launch_ms: Some(ceil_millis(end)),
            }),
        }
    }

    fn record(&mut self, mut sample: WindowReading) {
        if let Some(before) = self.before_identity.take()
            && before.hardware.is_some()
            && sample.hardware.is_none()
            && sample.reading.reading.total_bytes.is_none()
        {
            sample.reading.retain_prior_counters(before.reading);
            sample.hardware = before.hardware;
        }
        if let Some(start) = sample.started {
            let (first, last) = self.acquisitions.get_or_insert((start, sample.completed));
            *first = (*first).min(start);
            *last = (*last).max(sample.completed);
        }
        let origin = Duration::from_millis(self.start);
        self.peak.add(
            Duration::from_millis(sample.scheduled) - origin,
            sample.completed - origin,
            sample.hardware.and_then(|at| at.checked_sub(origin)),
            &sample.reading,
        );
    }
}

/// The peak and the envelope of acquisitions that contributed to it.
pub(super) struct WindowSummary {
    pub(super) peak: MemoryPeak,
    pub(super) acquisitions: Option<LaunchTimeSpan>,
    pub(super) bounds: Vec<StartupBound>,
}

/// Samples taken entirely between two activity marks. The marks do not prove engine activity.
/// A captured pass may publish after the end mark, but never joins if it straddled either mark.
pub(super) struct ActivityWindow {
    start: Duration,
    end: Option<Duration>,
    window: Window,
}

impl ActivityWindow {
    pub(super) fn new(start: Duration, window: Window) -> Self {
        Self {
            start,
            end: None,
            window,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.end.is_none()
    }

    pub(super) fn mark_end(&mut self, end: Duration) -> bool {
        if !self.is_open() {
            return false;
        }
        self.end = Some(end);
        true
    }

    pub(super) fn add(
        &mut self,
        scheduled: u64,
        started: Duration,
        completed: Duration,
        reading: &Acquisition,
    ) {
        if started < self.start
            || completed < started
            || self.end.is_some_and(|end| completed >= end)
            || scheduled < self.window.start
        {
            return;
        }

        self.window.push(WindowReading {
            scheduled,
            started: Some(started),
            completed,
            reading: reading.clone(),
            hardware: None,
        });
    }

    pub(super) fn seal(self) -> WindowSummary {
        self.window.seal(self.end.expect("closed activity"), true)
    }
}

struct WindowReading {
    scheduled: u64,
    started: Option<Duration>,
    completed: Duration,
    reading: Acquisition,
    hardware: Option<Duration>,
}

pub(super) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn ceil_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::telemetry::record::v1::{
        GpuReading, MemoryReading, SamplingCoverage,
    };

    use super::*;
    fn window_at(start: u64) -> Window {
        Window::new(
            start,
            25,
            &[ReadingGpu {
                device_id: "gpu".into(),
                unified: false,
            }],
            HostScope::Separate,
        )
    }

    #[test]
    fn startup_records_unobserved_slots_lateness_and_the_highest_synchronized_reading() {
        let mut window = window_at(0);
        window.add(0, Duration::from_millis(25), reading(8), None);
        window.add(50, Duration::from_millis(54), reading(4), None);
        let peak = window.close(Duration::from_millis(80), true);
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
            let mut window = window_at(31);
            window.add(25, Duration::from_millis(35), reading(99), None);
            window.add(50, Duration::from_millis(55), reading(5), None);
            window.add(75, Duration::from_millis(completed), reading(100), None);
            let peak = window.close(Duration::from_millis(end), true);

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
    fn hardware_before_ready_survives_attribution_completed_exactly_at_ready() {
        let mut window = Window::startup(
            25,
            &[ReadingGpu {
                device_id: "gpu".into(),
                unified: true,
            }],
            HostScope::Separate,
        );
        let ms = Duration::from_millis;
        let reading = Acquisition::fixture(MemoryReading {
            total_bytes: Some(80),
            host_used_increase_bytes: Some(91),
            ..Default::default()
        });
        window.add(0, ms(10), reading, Some(ms(9)));
        let summary = window.seal(ms(10), true);
        assert_eq!(summary.peak.highest, None);
        assert_eq!(summary.peak.coverage.unwrap().missing_samples, 1);
        assert_eq!(summary.bounds[0].upper_bytes, Some(91));
        assert_eq!(summary.bounds[0].samples.unwrap().overlap_reads, Some(0));
    }

    #[test]
    fn a_submillisecond_capture_is_checked_before_rounding_the_cutoff() {
        let cut = Duration::from_micros(75_500);
        let mut before = window_at(51);
        before.add(75, Duration::from_micros(75_499), reading(7), None);
        let peak = before.close(cut, true);
        assert_eq!(peak.reading_count, 1);
        assert_eq!(peak.highest_total_offset_ms, 24);
        let coverage = peak.coverage.unwrap();
        assert_eq!(coverage.end_since_launch_ms, 76);
        assert_eq!(coverage.last_sample_since_launch_ms, Some(75));
        assert!(coverage.complete);

        for capture in [cut, cut + Duration::from_micros(1)] {
            let mut outside = window_at(51);
            outside.add(75, capture, reading(99), None);
            let peak = outside.close(cut, true);
            assert_eq!(peak.highest, None);
            assert_eq!(peak.reading_count, 0);
            assert_eq!(peak.coverage.unwrap().missing_samples, 1);
        }
    }

    #[test]
    fn uninterrupted_windows_need_usable_readings_and_no_gaps() {
        let mut window = window_at(31);
        window.add(50, Duration::from_millis(52), reading(5), None);
        window.add(75, Duration::from_millis(79), reading(7), None);
        let peak = window.close(Duration::from_millis(100), true);
        assert!(peak.coverage.expect("coverage").complete);
        let peak = window_at(31).close(Duration::from_millis(100), false);
        assert_eq!(peak.highest, None);
        assert_eq!(peak.coverage.expect("coverage").missing_samples, 2);
    }

    #[test]
    fn partial_slots_contribute_peaks_but_are_missing_from_whole_workload_coverage() {
        let host_only = Acquisition::fixture(MemoryReading {
            host_bytes: Some(20),
            ..MemoryReading::default()
        });
        let gpu_only = Acquisition::fixture(MemoryReading {
            gpus: vec![GpuReading {
                bytes: 18,
                ..GpuReading::default()
            }],
            ..MemoryReading::default()
        });
        let mut window = window_at(0);
        window.add(0, Duration::from_millis(1), host_only, None);
        window.add(25, Duration::from_millis(26), reading(15), None);
        window.add(50, Duration::from_millis(51), gpu_only, None);
        let peak = window.close(Duration::from_millis(70), true);
        let highest = peak.highest.unwrap();
        assert_eq!(highest.host_bytes, Some(20));
        assert_eq!(highest.gpus[0].bytes, 18);
        assert_eq!(highest.total_bytes, Some(15));
        assert_eq!(peak.highest_total_offset_ms, 26);
        assert_eq!(peak.reading_count, 1);
        let quality = peak.read_quality.unwrap();
        assert_eq!(quality.attempted_reads, Some(3));
        let total = quality
            .pools
            .iter()
            .find(|pool| pool.quantity() == MemoryQuantity::Total)
            .unwrap();
        assert_eq!(total.missed_slots, Some(2));
        assert_eq!(total.first_missed_offset_ms, Some(0));
        assert_eq!(total.last_missed_end_offset_ms, Some(70));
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
        let mut window = window_at(0);
        window.add(
            0,
            Duration::from_millis(1),
            Acquisition::fixture(MemoryReading {
                host_bytes: Some(20),
                ..MemoryReading::default()
            }),
            None,
        );
        let peak = window.close(Duration::from_millis(30), true);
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

    fn reading(total: u64) -> Acquisition {
        Acquisition::fixture(MemoryReading {
            total_bytes: Some(total),
            ..Default::default()
        })
    }
}
