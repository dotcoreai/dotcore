//! The schedule that controlled memory coverage describes.
//!
//! Readings are scheduled on a grid starting at engine launch. A window includes the slots
//! starting at or after its first instant and strictly before its end.

use std::{num::NonZeroU64, ops::Range};

/// The numbered intervals of a launch's memory sampling schedule.
#[derive(Clone, Copy)]
pub(crate) struct SamplingSlots(NonZeroU64);

impl SamplingSlots {
    pub(crate) fn new(interval_ms: u64) -> Option<Self> {
        Some(Self(NonZeroU64::new(interval_ms)?))
    }

    /// The slot numbers scheduled to start within the half-open window.
    pub(crate) fn scheduled(self, window: Range<u64>) -> Range<u64> {
        let interval = self.0.get();
        window.start.div_ceil(interval)..window.end.div_ceil(interval)
    }

    /// The slot containing an instant. A reading in a slot after its scheduled slot is late.
    pub(crate) fn containing(self, instant: u64) -> u64 {
        instant / self.0
    }
}

/// A window has enough samples to be complete only when every slot has an on-time reading.
pub(crate) fn all_samples_on_time(reading_count: u32, missing: u32, late: u32) -> bool {
    reading_count > 0 && missing == 0 && late == 0
}
