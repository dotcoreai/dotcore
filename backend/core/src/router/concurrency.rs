//! Counts the attempts running on each model deployment and, for each one, the most attempts that
//! ran on its deployment at once while it ran.
//!
//! Starting and ending an attempt each take one short lock and no I/O, and the answer is exact:
//! overlaps that came and went while an attempt ran are counted, ones before it started are not.
//! An attempt releases its count exactly once, when it ends or when it is dropped unended, and a
//! deployment with nothing running holds no memory.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
};

/// Running attempts per deployment, shared by every attempt of one router.
#[derive(Clone, Default)]
pub(crate) struct DeploymentConcurrency {
    deployments: Arc<Mutex<HashMap<String, Overlaps>>>,
}

impl DeploymentConcurrency {
    /// Counts an attempt starting now on `deployment_id` until the returned guard ends or drops.
    pub(crate) fn start(&self, deployment_id: &str) -> RunningAttempt {
        let mut deployments = self.lock();
        let overlaps = deployments.entry(deployment_id.to_owned()).or_default();
        let (start, running) = overlaps.start();
        RunningAttempt {
            concurrency: self.clone(),
            deployment_id: deployment_id.to_owned(),
            start,
            running_at_start: running,
            ended: false,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Overlaps>> {
        self.deployments
            .lock()
            .unwrap_or_else(|value| value.into_inner())
    }

    /// Ends the attempt numbered `start` and returns its overlap, or nothing when the deployment
    /// no longer counts it.
    fn end(&self, deployment_id: &str, start: u64) -> Option<AttemptOverlap> {
        let mut deployments = self.lock();
        let overlaps = deployments.get_mut(deployment_id)?;
        let overlap = overlaps.end(start);
        if overlaps.running == 0 {
            deployments.remove(deployment_id);
        }
        overlap
    }
}

/// One attempt counted running on its deployment; dropping it unended releases its count.
pub(crate) struct RunningAttempt {
    concurrency: DeploymentConcurrency,
    deployment_id: String,

    /// The attempt's number among its deployment's starts.
    start: u64,
    running_at_start: u32,
    ended: bool,
}

impl RunningAttempt {
    /// Attempts running on the deployment right after this one started, itself included.
    pub(crate) fn running_at_start(&self) -> u32 {
        self.running_at_start
    }

    /// Ends the attempt and returns its overlap.
    pub(crate) fn end(mut self) -> AttemptOverlap {
        self.ended = true;
        self.concurrency
            .end(&self.deployment_id, self.start)
            .unwrap_or(AttemptOverlap {
                most_at_once: self.running_at_start,
                running_before_end: self.running_at_start,
            })
    }
}

impl Drop for RunningAttempt {
    fn drop(&mut self) {
        if !self.ended {
            self.concurrency.end(&self.deployment_id, self.start);
        }
    }
}

/// How much one ended attempt overlapped others on its deployment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AttemptOverlap {
    /// Most attempts running at once while it ran, itself included.
    pub(crate) most_at_once: u32,

    /// Attempts running just before it ended, itself included.
    pub(crate) running_before_end: u32,
}

/// One deployment's running attempts and the running count after each start that a running
/// attempt may still ask about.
#[derive(Default)]
struct Overlaps {
    running: u32,

    /// Attempts started so far; each start takes the next number.
    starts: u64,

    /// Numbers of the attempts still running.
    open: BTreeSet<u64>,

    /// Start numbers with the running count right after them, the counts strictly decreasing:
    /// a start whose count a later start matches or exceeds can never be an attempt's highest.
    /// The highest count since an attempt started is the first entry at or after its number.
    highs: Vec<(u64, u32)>,
}

impl Overlaps {
    fn start(&mut self) -> (u64, u32) {
        self.running += 1;
        self.starts += 1;
        let start = self.starts;
        while self
            .highs
            .last()
            .is_some_and(|(_, running)| *running <= self.running)
        {
            self.highs.pop();
        }
        self.highs.push((start, self.running));
        self.open.insert(start);
        (start, self.running)
    }

    fn end(&mut self, start: u64) -> Option<AttemptOverlap> {
        if !self.open.remove(&start) {
            return None;
        }
        let first = self.highs.partition_point(|(number, _)| *number < start);
        let most_at_once = self.highs.get(first).map_or(1, |(_, running)| *running);
        let running_before_end = self.running;
        self.running -= 1;
        // Entries before the oldest running attempt can never be asked about again.
        let oldest = self.open.first().copied().unwrap_or(u64::MAX);
        let stale = self.highs.partition_point(|(number, _)| *number < oldest);
        self.highs.drain(..stale);
        Some(AttemptOverlap {
            most_at_once,
            running_before_end,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_overlapping_attempts_each_peak_at_two() {
        let concurrency = DeploymentConcurrency::default();

        let first = concurrency.start("a");
        let second = concurrency.start("a");

        assert_eq!(
            (first.running_at_start(), second.running_at_start()),
            (1, 2)
        );
        assert_eq!(
            second.end(),
            AttemptOverlap {
                most_at_once: 2,
                running_before_end: 2,
            }
        );
        assert_eq!(
            first.end(),
            AttemptOverlap {
                most_at_once: 2,
                running_before_end: 1,
            }
        );
    }

    #[test]
    fn three_overlapping_attempts_each_peak_at_three() {
        let concurrency = DeploymentConcurrency::default();

        let first = concurrency.start("a");
        let second = concurrency.start("a");
        let third = concurrency.start("a");

        assert_eq!(
            [second.end(), first.end(), third.end()].map(|overlap| overlap.most_at_once),
            [3, 3, 3]
        );
    }

    #[test]
    fn overlaps_that_came_and_went_count_and_earlier_ones_do_not() {
        let concurrency = DeploymentConcurrency::default();

        // A runs throughout; B and C each run alone beside it, one after the other.
        let early = concurrency.start("a");
        let a = concurrency.start("a");
        assert_eq!(early.end().most_at_once, 2);
        let b = concurrency.start("a");
        assert_eq!(b.end().most_at_once, 2);
        let c = concurrency.start("a");
        // D starts after C, so it never sees the early attempt that ran before it.
        let d = concurrency.start("a");

        assert_eq!(c.end().most_at_once, 3);
        assert_eq!(a.end().most_at_once, 3);
        assert_eq!(d.end().most_at_once, 3);
        let later = concurrency.start("a");
        assert_eq!(later.end().most_at_once, 1);
    }

    #[test]
    fn other_deployments_do_not_count() {
        let concurrency = DeploymentConcurrency::default();

        let a = concurrency.start("a");
        let b = concurrency.start("b");

        assert_eq!(b.running_at_start(), 1);
        assert_eq!(b.end().most_at_once, 1);
        assert_eq!(a.end().most_at_once, 1);
    }

    #[test]
    fn a_dropped_attempt_releases_its_count_once_and_leaves_nothing_behind() {
        let concurrency = DeploymentConcurrency::default();

        let kept = concurrency.start("a");
        drop(concurrency.start("a"));
        let next = concurrency.start("a");

        assert_eq!(next.running_at_start(), 2);
        drop(next);
        assert_eq!(kept.end().running_before_end, 1);
        assert!(concurrency.lock().is_empty());
    }
}
