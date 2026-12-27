//! Memory lines of a launch: one per hour since its engine became ready, and a stop line for the
//! last partial hour that says why the engine stopped.
//!
//! Hours count from the ready time, so a launch continued after a backend restart keeps its hour
//! numbers and loses only the open hour's earlier readings. Ready launches the records on disk
//! leave without a stop line are closed once the node's workloads show how they ended: an engine
//! that ended while the backend was down gets one stop line saying so, with no end time, and a
//! closed launch is never closed again, whatever restarts follow.

use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, SystemTime},
};

use dotcore_domain::timing::TelemetryTiming;
use dotcore_proto::dotcore::telemetry::record::v1::{
    LaunchKey, MemoryLine, RecordLine, Stop, StopReason, record_line::Line,
};
use tokio::time::Instant;

use super::{
    AttributedGpus, Capture, LaunchEnd, LaunchFacts, ScheduledPeak, WorkloadInstance,
    acquisition::millis, ready_at,
};
use crate::telemetry::{RecordedLine, new_record_id};

/// The hours of one ready launch: the open hour's highest readings, and the hours an earlier
/// backend already wrote lines for.
pub(super) struct MemoryHours {
    ready: Instant,
    resumed: bool,
    timing: TelemetryTiming,

    /// Highest hour a line of the launch is already on disk for.
    written_through: Option<u32>,

    open: Option<OpenHour>,

    /// When the last pass that found the engine's process completed.
    last_attributed: Option<Instant>,

    /// What the passes found on each of the engine's GPUs; `None` before the first one.
    gpus: Option<AttributedGpus>,
}

impl MemoryHours {
    pub(super) fn new(
        ready: Instant,
        timing: TelemetryTiming,
        written_through: Option<u32>,
    ) -> Self {
        Self {
            ready,
            resumed: false,
            timing,
            written_through,
            open: None,
            last_attributed: None,
            gpus: None,
        }
    }

    /// A pass belongs to the hour it started in only if it completed there too.
    /// The first pass after a restart cannot recover the lost part of the open hour.
    pub(super) fn add(&mut self, facts: &LaunchFacts, mut capture: Capture) -> Option<MemoryLine> {
        let started = capture.started.checked_duration_since(self.ready)?;
        let completed = capture.completed.checked_duration_since(self.ready)?;
        let interrupted = capture.interrupted;
        let hour = self.hour_of(started);
        let closed = self.close_before(hour);
        if Some(hour) <= self.written_through {
            return closed;
        }
        let found = capture.attributed && !interrupted;
        if found {
            capture.absent = self
                .gpus
                .get_or_insert_with(|| AttributedGpus::new(&facts.profile.gpus))
                .absent_from(&capture.read, capture.stopping);
        }
        let interval = self.timing.ready_reading_interval;
        let open = self.open.get_or_insert_with(|| {
            let mut peak = facts.profile.peak(interval);
            if std::mem::take(&mut self.resumed) {
                peak.recorder_gap();
            }
            OpenHour {
                hour,
                peak,
                unsettled: Vec::new(),
            }
        });
        if found {
            self.last_attributed = Some(capture.completed);
        }
        let settled = found && !(capture.stopping && capture.absent.contains(&true));
        open.unsettled.push(capture);
        if settled {
            open.settle(self.ready, self.timing, None, None);
        }
        // A terminal signal can precede the return of a blocked read. Only the signal
        // can close that last hour; the late return cannot move it into a later one.
        if interrupted {
            closed
        } else {
            closed.or_else(|| self.close_before(self.hour_of(completed)))
        }
    }

    /// The start of the sampling slot after the one holding `now`. Following the slots rather than
    /// the last reading keeps late wakes from adding up until a slot has no reading.
    pub(super) fn next_reading(&self, now: Instant) -> Instant {
        let interval = self.timing.ready_reading_interval;
        let into_slot = self.since_ready(now).as_nanos() % interval.as_nanos();
        now + interval - Duration::from_nanos(u64::try_from(into_slot).expect("sampling interval"))
    }

    /// The stop line holds only its own hour's observations, never a previous hour's peak. No
    /// reading is due once the engine `exited`, so its hour ends there; without a usable exit time
    /// it ends when the stop was `seen`, and a slot without a reading counts as missed. A slot
    /// after `stop_requested`, when the runtime was asked for this stop, may instead find a GPU
    /// already released.
    pub(super) fn stop(
        &mut self,
        end: &LaunchEnd,
        seen: Instant,
        exited: Option<Instant>,
        stop_requested: Option<Instant>,
    ) -> (Option<MemoryLine>, MemoryLine) {
        let exited = exited.filter(|&exited| self.can_end_at(exited, seen));
        let mut stop = stop_of(end, self.since_ready(seen));
        stop.exit_since_ready_ms = exited.map(|exited| millis(self.since_ready(exited)));
        if let Some(open) = &mut self.open {
            open.settle(self.ready, self.timing, exited, stop_requested);
        }
        let elapsed = self.since_ready(exited.unwrap_or(seen));
        let hour = self.hour_of(elapsed);
        let closed = self.close_before(hour);
        let peak = self
            .open
            .take()
            .filter(|open| open.hour == hour)
            .map(|open| {
                open.peak
                    .finish(elapsed - self.timing.memory_line_interval * hour)
                    .0
            });
        (
            closed,
            MemoryLine {
                scenario: None,
                hour_since_ready: hour,
                peak,
                stop: Some(stop),
            },
        )
    }

    /// Whether the last hour can end at `exited` instead of when the stop was `seen`: no pass found
    /// the engine later, and the exit's own hour can't already be closed.
    fn can_end_at(&self, exited: Instant, seen: Instant) -> bool {
        (self.ready..=seen).contains(&exited)
            && self.last_attributed.is_none_or(|last| last <= exited)
            && self.hour_of(self.since_ready(exited)) == self.hour_of(self.since_ready(seen))
    }

    fn close_before(&mut self, hour: u32) -> Option<MemoryLine> {
        if self.open.as_ref()?.hour >= hour {
            return None;
        }
        let mut open = self.open.take()?;
        open.settle(self.ready, self.timing, None, None);
        self.written_through = Some(open.hour);
        Some(MemoryLine {
            scenario: None,
            hour_since_ready: open.hour,
            peak: Some(open.peak.finish(self.timing.memory_line_interval).0),
            stop: None,
        })
    }

    fn since_ready(&self, at: Instant) -> Duration {
        at.saturating_duration_since(self.ready)
    }

    fn hour_of(&self, elapsed: Duration) -> u32 {
        hour_of(elapsed, self.timing)
    }
}

fn hour_of(elapsed: Duration, timing: TelemetryTiming) -> u32 {
    u32::try_from(elapsed.as_nanos() / timing.memory_line_interval.as_nanos().max(1))
        .unwrap_or(u32::MAX)
}

struct OpenHour {
    hour: u32,
    peak: ScheduledPeak,

    /// Passes, in order, that only the rest of the launch can explain: those that didn't find the
    /// engine's process, whose slots were due only if it still ran, and those since a requested
    /// stop that found it gone from a GPU, which holds only if no later pass shows it there again.
    unsettled: Vec<Capture>,
}

impl OpenHour {
    /// Counts the unsettled passes, except those started once the engine had `exited`. One started
    /// after the engine's completed stop was requested counts the GPUs it proved the engine gone
    /// from as released, unless a later pass shows the engine there.
    fn settle(
        &mut self,
        ready: Instant,
        timing: TelemetryTiming,
        exited: Option<Instant>,
        stop_requested: Option<Instant>,
    ) {
        let captures = std::mem::take(&mut self.unsettled);
        for (index, capture) in captures.iter().enumerate() {
            if exited.is_some_and(|exited| capture.started >= exited) {
                continue;
            }
            let released = stop_requested
                .filter(|&requested| requested < capture.started && !capture.absent.is_empty())
                .map(|_| {
                    let later = &captures[index + 1..];
                    capture
                        .absent
                        .iter()
                        .enumerate()
                        .map(|(gpu, &absent)| {
                            absent && !later.iter().any(|pass| pass.read.shows_workload_on(gpu))
                        })
                        .collect::<Vec<_>>()
                });
            self.record(capture, ready, timing, released.as_deref());
        }
    }

    fn record(
        &mut self,
        capture: &Capture,
        ready: Instant,
        timing: TelemetryTiming,
        released: Option<&[bool]>,
    ) {
        let start = ready + timing.memory_line_interval * self.hour;
        if capture.interrupted || capture.completed >= start + timing.memory_line_interval {
            self.peak.omit_attempt();
        } else {
            capture.add_released(
                &mut self.peak,
                start,
                timing.ready_reading_interval,
                released,
            );
        }
    }
}

/// Why a launch's engine stopped, as its end says, with the time from ready until the stop was
/// seen.
fn stop_of(end: &LaunchEnd, since_ready: Duration) -> Stop {
    let since_ready_ms = Some(millis(since_ready));
    match end {
        LaunchEnd::Stopped => Stop {
            reason: StopReason::Stopped.into(),
            since_ready_ms,
            exit_code: None,
            exit_since_ready_ms: None,
        },
        LaunchEnd::Unknown | LaunchEnd::ReadinessRejected(_) => Stop {
            reason: StopReason::Unknown.into(),
            since_ready_ms,
            exit_code: None,
            exit_since_ready_ms: None,
        },
        LaunchEnd::Exited {
            exit_status,
            out_of_memory_killed,
            ..
        } => Stop {
            reason: if *out_of_memory_killed {
                StopReason::OutOfMemoryKill
            } else {
                StopReason::EngineExit
            }
            .into(),
            since_ready_ms,
            exit_code: exit_status.and_then(|status| i32::try_from(status).ok()),
            exit_since_ready_ms: None,
        },
    }
}

/// Ready launches the records on disk leave without a stop line, by launch key. A launch leaves
/// this set once, either to the task that continues it or with the stop line written here, so its
/// stop line is written exactly once.
#[derive(Default)]
pub(super) struct OpenLaunches {
    launches: Mutex<BTreeMap<(String, u64, u64), OpenLaunch>>,
}

impl OpenLaunches {
    /// Finds the open launches among the launch and memory lines on disk. A launch line repeated
    /// in several day files is one launch, and only a ready one with a known ready time is open.
    /// A launch whose newest launch line is no later than `newest_unread_day`, a day file that
    /// couldn't be read, may have its stop line there, so it is never taken as open.
    pub(super) fn index(lines: &[RecordedLine], newest_unread_day: Option<&str>) -> Self {
        let mut launches = BTreeMap::new();
        let mut hours = BTreeMap::<(String, u64, u64), Option<u32>>::new();
        let mut stopped = Vec::new();
        for recorded in lines {
            let Some(key) = &recorded.line.key else {
                continue;
            };
            let id = launch_id(key);
            match &recorded.line.line {
                Some(Line::Launch(line)) => {
                    if newest_unread_day.is_some_and(|unread| recorded.last_day.as_str() <= unread)
                    {
                        continue;
                    }
                    if let Some(ready_at) = ready_at(line) {
                        launches.insert(
                            id,
                            OpenLaunch {
                                key: key.clone(),
                                ready_at,
                                instance: line.workload_instance_id.clone(),
                                written_through: None,
                                seen_running: false,
                            },
                        );
                    }
                }
                Some(Line::Memory(memory)) if memory.stop.is_some() => stopped.push(id),
                Some(Line::Memory(memory)) => {
                    let highest = hours.entry(id).or_default();
                    *highest = (*highest).max(Some(memory.hour_since_ready));
                }
                _ => {}
            }
        }
        for id in stopped {
            launches.remove(&id);
        }
        for (id, highest) in hours {
            if let Some(launch) = launches.get_mut(&id) {
                launch.written_through = highest;
            }
        }
        Self {
            launches: Mutex::new(launches),
        }
    }

    /// Hands the open launch of `key` to the task that continues it, if it is still open.
    pub(super) fn take(&self, key: &LaunchKey) -> Option<OpenLaunch> {
        self.lock().remove(&launch_id(key))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Closes the open launches `closing` decides, returning their stop lines.
    pub(super) fn close(&self, closing: &Closing, timing: TelemetryTiming) -> Vec<RecordLine> {
        let mut launches = self.lock();
        let mut closed = Vec::new();
        launches.retain(|_, launch| match launch.decide(closing) {
            Decision::Keep => true,
            Decision::Close(stop, at) => {
                closed.push(launch.stop_line(stop, at, timing));
                false
            }
        });
        closed
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, u64, u64), OpenLaunch>> {
        self.launches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A ready launch with no stop line on disk.
pub(super) struct OpenLaunch {
    key: LaunchKey,
    ready_at: SystemTime,

    /// Workload instance its launch line recorded.
    instance: String,

    /// Highest hour a memory line of the launch is on disk for.
    written_through: Option<u32>,

    /// Whether this backend saw its engine running, so a later end is one it saw happen.
    seen_running: bool,
}

impl OpenLaunch {
    /// The hours of the launch a continuing task records from.
    pub(super) fn hours(
        &self,
        timing: TelemetryTiming,
        clock: &dyn dotcore_domain::clock::Clock,
    ) -> Option<MemoryHours> {
        let elapsed = clock.wall_now().duration_since(self.ready_at).ok()?;
        let ready = clock.now().checked_sub(elapsed)?;
        let mut hours = MemoryHours::new(ready, timing, self.written_through);
        hours.resumed = true;
        Some(hours)
    }

    /// Whether `closing` ends this launch, and how. A launch whose engine this backend never saw
    /// running and that no workload shows still running or unknown ended while the backend was
    /// down; an orphaned engine is stopped by Dotcore in the same pass; a hook's end counts only
    /// for an engine this backend saw running.
    fn decide(&mut self, closing: &Closing) -> Decision {
        match closing {
            Closing::Discovered { workloads, at } => {
                let mut exit_code = None;
                for workload in workloads.iter().filter(|workload| {
                    workload.deployment_id == self.key.deployment_id
                        && recorded_matches(&self.instance, &workload.instance)
                }) {
                    match (&workload.state, workload.declared) {
                        (DiscoveredState::Running, true) => {
                            self.seen_running = true;
                            return Decision::Keep;
                        }
                        (DiscoveredState::Running, false) => {
                            let since_ready = at.duration_since(self.ready_at).unwrap_or_default();
                            return Decision::Close(stop_of(&LaunchEnd::Stopped, since_ready), *at);
                        }
                        (DiscoveredState::Unknown, _) => return Decision::Keep,
                        (DiscoveredState::Stopped { exit_status }, _) => {
                            exit_code = exit_code.or(*exit_status);
                        }
                        (DiscoveredState::Absent, _) => {}
                    }
                }
                if self.seen_running {
                    return Decision::Keep;
                }
                Decision::Close(
                    Stop {
                        reason: StopReason::BackendDown.into(),
                        since_ready_ms: None,
                        exit_code: exit_code.and_then(|status| i32::try_from(status).ok()),
                        exit_since_ready_ms: None,
                    },
                    *at,
                )
            }
            Closing::Ended {
                deployment_id,
                end,
                at,
            } if *deployment_id == self.key.deployment_id && self.seen_running => {
                let since_ready = at.duration_since(self.ready_at).unwrap_or_default();
                Decision::Close(stop_of(end, since_ready), *at)
            }
            Closing::Ended { .. } => Decision::Keep,
        }
    }

    /// The stop line closing this launch: in the hour of the stop when it was seen, else in the
    /// first hour no line on disk covers, since the engine still ran when that line was written.
    fn stop_line(&self, stop: Stop, at: SystemTime, timing: TelemetryTiming) -> RecordLine {
        let line = if stop.since_ready_ms.is_some() {
            MemoryLine {
                scenario: None,
                hour_since_ready: hour_of(
                    at.duration_since(self.ready_at).unwrap_or_default(),
                    timing,
                ),
                peak: None,
                stop: Some(stop),
            }
        } else {
            MemoryLine {
                scenario: None,
                hour_since_ready: self
                    .written_through
                    .map_or(0, |hour| hour.saturating_add(1)),
                peak: None,
                stop: Some(stop),
            }
        };
        RecordLine {
            record_id: new_record_id(),
            key: Some(self.key.clone()),
            line: Some(Line::Memory(line)),
        }
    }
}

/// What tells the open launches on disk how their engines ended.
#[derive(Clone, Debug)]
pub(super) enum Closing {
    /// The workloads a reconciliation pass discovered on the node, at `at`.
    Discovered {
        workloads: Vec<DiscoveredWorkload>,
        at: SystemTime,
    },

    /// A deployment's engine ended at `at` while no launch of this backend tracked it.
    Ended {
        deployment_id: String,
        end: LaunchEnd,
        at: SystemTime,
    },
}

/// One workload a reconciliation pass discovered.
#[derive(Clone, Debug)]
pub(super) struct DiscoveredWorkload {
    pub(super) deployment_id: String,

    /// Whether its deployment is declared, rather than an orphan the pass removes.
    pub(super) declared: bool,

    pub(super) instance: WorkloadInstance,
    pub(super) state: DiscoveredState,
}

/// What a pass saw of a workload's engine.
#[derive(Clone, Debug)]
pub(super) enum DiscoveredState {
    /// Starting, running or stopping.
    Running,

    /// Seen, but whether its engine runs is unknown.
    Unknown,

    Stopped {
        exit_status: Option<i64>,
    },

    Absent,
}

/// What a closing decides for one open launch: keep it open, or close it with a stop seen at a
/// time.
enum Decision {
    Keep,
    Close(Stop, SystemTime),
}

/// Whether a workload instance a launch line recorded may be `observed`: the same workload, and
/// the same process when both name one.
fn recorded_matches(recorded: &str, observed: &WorkloadInstance) -> bool {
    match recorded.rsplit_once('#') {
        Some((workload_id, process)) => {
            workload_id == observed.workload_id
                && observed.process.as_ref().is_none_or(|observed| {
                    process == format!("{}-{}", observed.process_id, observed.process_start_token)
                })
        }
        None => recorded == observed.workload_id,
    }
}

fn launch_id(key: &LaunchKey) -> (String, u64, u64) {
    (
        key.deployment_id.clone(),
        key.lifecycle_generation,
        key.engine_start,
    )
}
