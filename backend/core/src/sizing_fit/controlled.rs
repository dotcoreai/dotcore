//! Classifies evidence from a controlled development launch.
//!
//! A scenario is evidence only when its engine and requests finished, its sampling covered its
//! own window, and its memory measures the right resource. A startup peak and a reading at ready
//! describe different phases from the scenarios; neither stands in for load.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_proto::dotcore::telemetry::record::v1::{
    AttributedScope, ControlledDevelopmentRun, DevelopmentScenario, HostMemoryMethod, LaunchLine,
    LaunchSource, MeasurementOutcome, MemoryArchitecture, MemoryLine, MemoryPeak, MemoryReading,
    RecordLine, SamplingCoverage, Startup, StartupOutcome, record_line::Line,
};

use crate::telemetry::{SamplingSlots, all_samples_on_time};

use super::readings::{KeyOf, LaunchReading, ReadingKind, TotalMemoryUseReading, key_of};

const PARTIAL_COVERAGE: &str =
    "partial sampling coverage (the window did not complete or readings were missed or late)";

pub(super) struct Sessions<'a>(BTreeMap<KeyOf, Session<'a>>);

impl<'a> Sessions<'a> {
    pub(super) fn of(lines: &[&'a RecordLine], conflicting_ids: &BTreeSet<&str>) -> Self {
        let mut by_key = BTreeMap::<KeyOf, SessionLines<'_>>::new();
        for line in lines {
            let Some(key) = line.key.as_ref() else {
                continue;
            };
            match &line.line {
                Some(Line::Launch(launch)) => by_key
                    .entry(key_of(key))
                    .or_default()
                    .launches
                    .push((*line, launch)),
                Some(Line::Memory(memory)) if memory.scenario.is_some() => {
                    by_key
                        .entry(key_of(key))
                        .or_default()
                        .scenarios
                        .push((*line, memory));
                }
                _ => {}
            }
        }
        Self(
            by_key
                .into_iter()
                .filter_map(|(key, lines)| {
                    Session::new(lines, conflicting_ids).map(|session| (key, session))
                })
                .collect(),
        )
    }

    pub(super) fn get(&self, key: &KeyOf) -> Option<&Session<'a>> {
        self.0.get(key)
    }
}

pub(super) struct Session<'a> {
    launch: &'a LaunchLine,
    bounds: Result<(u64, u64), &'static str>,
    has_scenarios: bool,
    duplicates: BTreeSet<u32>,
    missing_number: bool,
    overlaps: BTreeSet<&'a str>,
}

impl<'a> Session<'a> {
    fn new(lines: SessionLines<'a>, conflicting_ids: &BTreeSet<&str>) -> Option<Self> {
        let (record, launch, run) = lines.launches.iter().find_map(|(record, launch)| {
            Some((
                *record,
                *launch,
                launch.development.as_ref()?.controlled.as_ref()?,
            ))
        })?;
        let bounds =
            if lines.launches.len() > 1 || conflicting_ids.contains(record.record_id.as_str()) {
                Err("conflicting launch records for this controlled session")
            } else if record.record_id.is_empty()
                || record.key.as_ref().is_none_or(|key| {
                    key.deployment_id.is_empty()
                        || key.lifecycle_generation == 0
                        || key.engine_start == 0
                })
            {
                Err("controlled launch is missing its identity")
            } else {
                session_bounds(launch, run)
            };
        let mut numbers = BTreeSet::new();
        let duplicates = lines
            .scenarios
            .iter()
            .filter_map(|(_, memory)| {
                let number = memory.scenario.as_ref()?.number;
                (!numbers.insert(number)).then_some(number)
            })
            .collect();
        Some(Self {
            launch,
            bounds,
            has_scenarios: !lines.scenarios.is_empty(),
            duplicates,
            missing_number: numbers
                .iter()
                .copied()
                .filter(|&number| number != 0)
                .zip(1..)
                .any(|(number, expected)| number != expected),
            overlaps: overlapping_windows(&lines.scenarios),
        })
    }

    pub(super) fn readings(
        &self,
        line: &'a RecordLine,
        ambiguous_id: bool,
    ) -> Vec<LaunchReading<'a>> {
        let Some(key) = line.key.as_ref() else {
            return Vec::new();
        };
        let make = |launch, kind, scenario, reading: Result<_, &'static str>| LaunchReading {
            record_id: &line.record_id,
            key,
            launch,
            kind,
            on_launch_line: matches!(kind, ReadingKind::StartPeak | ReadingKind::Ready),
            scenario,
            scenario_exclusion: None,
            reading: reading.map_err(|reason| format!("{}: {reason}", kind.name())),
        };
        match &line.line {
            Some(Line::Launch(launch)) => {
                let mut readings = vec![
                    make(launch, ReadingKind::StartPeak, None, self.startup_peak()),
                    make(launch, ReadingKind::Ready, None, self.ready()),
                ];
                if !self.has_scenarios {
                    readings.push(make(
                        launch,
                        ReadingKind::Scenario,
                        None,
                        Err("controlled launch has no scenario lines"),
                    ));
                }
                readings
            }
            Some(Line::Memory(memory)) => match &memory.scenario {
                Some(scenario) => {
                    let measured = self.scenario(line, memory, scenario, ambiguous_id);
                    let mut reading = make(
                        self.launch,
                        ReadingKind::Scenario,
                        Some(scenario),
                        measured.map(|(reading, _)| reading),
                    );
                    if let Ok((_, coverage)) = measured {
                        reading.scenario_exclusion = scenario_evidence(scenario, coverage)
                            .err()
                            .map(|reason| format!("scenario: {reason}"));
                    }
                    vec![reading]
                }
                None => vec![make(
                    self.launch,
                    ReadingKind::Unsupported,
                    None,
                    Err("hourly memory cannot describe controlled load"),
                )],
            },
            Some(Line::Requests(_)) | None => Vec::new(),
        }
    }

    fn startup_peak(&self) -> Result<&'a MemoryReading, &'static str> {
        let (ready, _) = self.bounds?;
        let startup = self.startup()?;
        let (reading, coverage) = sampled_peak(startup.start_peak.as_ref())?;
        if coverage.start_since_launch_ms != 0 || coverage.end_since_launch_ms != ready {
            return Err("startup coverage does not span launch to readiness");
        }
        valid_memory(self.launch, reading, Some(coverage))
    }

    fn ready(&self) -> Result<&'a MemoryReading, &'static str> {
        self.bounds?;
        let reading = self
            .startup()?
            .ready
            .as_ref()
            .ok_or("launch has no reading at ready")?;
        valid_memory(self.launch, reading, None)
    }

    fn startup(&self) -> Result<&'a Startup, &'static str> {
        self.launch
            .startup
            .as_ref()
            .ok_or("controlled launch is missing startup")
    }

    fn scenario(
        &self,
        line: &RecordLine,
        memory: &'a MemoryLine,
        scenario: &DevelopmentScenario,
        ambiguous_id: bool,
    ) -> Result<(&'a MemoryReading, &'a SamplingCoverage), &'static str> {
        let (ready, end) = self.bounds?;
        if scenario.workload.is_some() {
            return Err("planned scenario requires verified custody");
        }
        if ambiguous_id {
            return Err("missing or conflicting scenario record identity");
        }
        if memory.stop.is_some() || memory.hour_since_ready != 0 {
            return Err("scenario line contains deployment stop or hourly data");
        }
        if scenario.number == 0 {
            return Err("scenario number is missing");
        }
        if self.duplicates.contains(&scenario.number) {
            return Err("duplicate scenario number for this controlled launch");
        }
        if self.missing_number {
            return Err("controlled launch is missing an earlier scenario number");
        }
        if self.overlaps.contains(line.record_id.as_str()) {
            return Err("scenario sampling windows overlap");
        }
        let peak = memory.peak.as_ref();
        let (reading, coverage) = sampled_peak(peak).map_err(|reason| {
            if peak
                .and_then(|peak| peak.coverage.as_ref())
                .is_some_and(|coverage| !coverage.complete)
            {
                PARTIAL_COVERAGE
            } else {
                reason
            }
        })?;
        if coverage.start_since_launch_ms < ready || coverage.end_since_launch_ms > end {
            return Err("scenario sampling window is outside the launch's ready lifetime");
        }
        Ok((
            valid_memory(self.launch, reading, Some(coverage))?,
            coverage,
        ))
    }
}

/// The whole unified pool from a validated reading, not just its accelerator allocations.
pub(super) fn total_memory_use(
    launch: &LaunchLine,
    reading: &MemoryReading,
    allow_host_increase: bool,
) -> Option<TotalMemoryUseReading> {
    let method = launch.memory_method.as_ref()?;
    match (method.gpu_scope(), method.host()) {
        (AttributedScope::ProcessTree, HostMemoryMethod::NotApplicable) => {
            Some(TotalMemoryUseReading {
                name: "process-tree-footprint",
                bytes: gpu_bytes(reading)?,
            })
        }
        (AttributedScope::Accelerator, HostMemoryMethod::CgroupChargedLessPageCache) => {
            let total = reading.total_bytes?;
            let (name, bytes) = match reading.host_used_increase_bytes {
                Some(increase) if allow_host_increase && increase > total => {
                    ("host-used-increase", increase)
                }
                _ => ("total-memory-use", total),
            };
            Some(TotalMemoryUseReading { name, bytes })
        }
        _ => None,
    }
}

#[derive(Default)]
struct SessionLines<'a> {
    launches: Vec<(&'a RecordLine, &'a LaunchLine)>,
    scenarios: Vec<(&'a RecordLine, &'a MemoryLine)>,
}

fn session_bounds(
    launch: &LaunchLine,
    run: &ControlledDevelopmentRun,
) -> Result<(u64, u64), &'static str> {
    if !launch
        .eligibility
        .as_ref()
        .is_some_and(|eligibility| eligibility.source() == LaunchSource::Development)
    {
        return Err("controlled launch does not identify a development workload");
    }
    if run.workload.is_some() {
        return Err("planned workload requires verified custody");
    }
    match run.outcome() {
        MeasurementOutcome::Finished => {}
        MeasurementOutcome::Interrupted => {
            return Err("controlled launch did not finish: interrupted");
        }
        MeasurementOutcome::Failed => return Err("controlled launch did not finish: failed"),
        MeasurementOutcome::Unknown => return Err("controlled launch end was not observed"),
        MeasurementOutcome::Unspecified => return Err("controlled launch outcome is missing"),
    }
    let end = run
        .end_since_launch_ms
        .ok_or("controlled launch end is missing")?;
    let startup = launch
        .startup
        .as_ref()
        .ok_or("controlled launch is missing startup")?;
    if startup.outcome() != StartupOutcome::Ready {
        return Err("controlled launch did not become ready");
    }
    if startup.duration_ms >= end {
        return Err("controlled launch end does not follow readiness");
    }
    Ok((startup.duration_ms, end))
}

fn overlapping_windows<'a>(scenarios: &[(&'a RecordLine, &'a MemoryLine)]) -> BTreeSet<&'a str> {
    let mut windows = scenarios
        .iter()
        .filter_map(|(line, memory)| {
            let coverage = memory.peak.as_ref()?.coverage.as_ref()?;
            let start = coverage.start_since_launch_ms;
            let end = coverage.end_since_launch_ms;
            (start < end).then_some((start, end, line.record_id.as_str()))
        })
        .collect::<Vec<_>>();
    windows.sort_unstable();
    let mut furthest = None::<(u64, &str)>;
    let mut overlaps = BTreeSet::new();
    for (start, end, id) in windows {
        if let Some((previous_end, previous_id)) =
            furthest.filter(|(previous_end, _)| start < *previous_end)
        {
            overlaps.extend([previous_id, id]);
            if end <= previous_end {
                continue;
            }
        }
        furthest = Some((end, id));
    }
    overlaps
}

fn scenario_evidence(
    scenario: &DevelopmentScenario,
    coverage: &SamplingCoverage,
) -> Result<(), &'static str> {
    match scenario.outcome() {
        MeasurementOutcome::Finished => {}
        MeasurementOutcome::Interrupted => return Err("scenario did not finish: interrupted"),
        MeasurementOutcome::Failed => return Err("scenario did not finish: failed"),
        MeasurementOutcome::Unknown => return Err("scenario end was not observed"),
        MeasurementOutcome::Unspecified => return Err("scenario outcome is missing"),
    }
    valid_load(scenario)?;
    if !coverage.complete {
        return Err(PARTIAL_COVERAGE);
    }
    Ok(())
}

fn valid_load(scenario: &DevelopmentScenario) -> Result<(), &'static str> {
    let requested = scenario
        .requested
        .as_ref()
        .filter(|load| load.context_tokens > 0 && load.parallel_requests > 0)
        .ok_or("scenario target context or concurrency is missing")?;
    let load = scenario
        .observed
        .as_ref()
        .ok_or("scenario has no achieved load or request counts")?;
    if load.started == 0
        || load.started != load.succeeded
        || load.cancelled != 0
        || load.memory_refused != 0
        || load.other_errors != 0
        || load.rejected != 0
        || load.timed_out_waiting != 0
    {
        return Err("not all started requests succeeded");
    }
    if load.largest_context_tokens == 0
        || load.most_at_once == 0
        || load.most_at_once > load.started
    {
        return Err("achieved context or concurrency is missing or invalid");
    }
    if load.largest_context_tokens < requested.context_tokens {
        return Err("achieved load did not reach the requested context");
    }
    if load.most_at_once < requested.parallel_requests {
        return Err("achieved load did not reach the requested concurrency");
    }
    // Independent maxima do not say how deep the requests were while they ran together.
    if requested.parallel_requests > 1 || load.most_at_once > 1 {
        return Err("separate context and concurrency maxima do not verify joint load");
    }
    Ok(())
}

pub(super) fn sampled_peak(
    peak: Option<&MemoryPeak>,
) -> Result<(&MemoryReading, &SamplingCoverage), &'static str> {
    let peak = peak.ok_or("missing sampling coverage and peak")?;
    let coverage = peak.coverage.as_ref().ok_or("missing sampling coverage")?;
    let start = coverage.start_since_launch_ms;
    let end = coverage.end_since_launch_ms;
    let interval = u64::from(peak.interval_ms);
    let invalid_bounds = "invalid sampling coverage bounds, reading count or interval";
    let slots = SamplingSlots::new(interval).ok_or(invalid_bounds)?;
    let scheduled = slots.scheduled(start..end);
    if peak.reading_count == 0 {
        // A window may contain only partial readings. They do not cover any scheduled slot.
        if start >= end
            || scheduled.is_empty()
            || coverage.complete
            || coverage.first_sample_since_launch_ms.is_some()
            || coverage.last_sample_since_launch_ms.is_some()
            || coverage.longest_gap_ms.is_some()
            || coverage.late_samples != 0
            || scheduled.end - scheduled.start != u64::from(coverage.missing_samples)
        {
            return Err(invalid_bounds);
        }
        let reading = peak
            .highest
            .as_ref()
            .ok_or("sampling window has no peak memory reading")?;
        if reading.total_bytes.is_some() || peak.highest_total_offset_ms != 0 {
            return Err("window with no whole readings cannot have a total memory peak");
        }
        return Ok((reading, coverage));
    }
    let (Some(first), Some(last), Some(gap)) = (
        coverage.first_sample_since_launch_ms,
        coverage.last_sample_since_launch_ms,
        coverage.longest_gap_ms,
    ) else {
        return Err("missing sampling coverage timestamps or gap");
    };
    if !(start..end).contains(&first) || !(first..end).contains(&last) {
        return Err(invalid_bounds);
    }
    if coverage.complete
        && !all_samples_on_time(
            peak.reading_count,
            coverage.missing_samples,
            coverage.late_samples,
        )
    {
        return Err(PARTIAL_COVERAGE);
    }
    if u64::from(peak.reading_count) + u64::from(coverage.missing_samples)
        != scheduled.end - scheduled.start
    {
        return Err(
            "sampling coverage: reading count does not cover the scheduled window with its missing slots",
        );
    }
    let first_slot = slots.containing(first);
    let last_slot = slots.containing(last);
    if coverage.late_samples > peak.reading_count || first_slot < scheduled.start {
        return Err("invalid sampling coverage: sample timing or late count is inconsistent");
    }
    if coverage.complete && (first_slot != scheduled.start || last_slot != scheduled.end - 1) {
        return Err("invalid sampling coverage: first or last slot is missing");
    }
    let between_samples = u64::from(peak.reading_count - 1);
    if between_samples > last_slot - first_slot {
        return Err("reading count does not fit between the first and last sample slots");
    }
    let minimum_gap = if between_samples == 0 {
        if first != last {
            return Err("first and last samples disagree with the sampling count");
        }
        0
    } else {
        (last - first).div_ceil(between_samples)
    };
    // Check edge and internal gaps. A complete window covers consecutive slots, whose readings
    // can be almost two intervals apart when they land on opposite edges of their slots.
    if gap < (first - start).max(end - last).max(minimum_gap)
        || gap > (first - start).max(end - last).max(last - first)
        || (coverage.complete && gap > 2 * interval)
    {
        return Err("invalid sampling coverage: longest gap is inconsistent or too large");
    }
    let reading = peak
        .highest
        .as_ref()
        .ok_or("sampling window has no peak memory reading")?;
    if reading.total_bytes.is_some()
        && !start
            .checked_add(peak.highest_total_offset_ms)
            .is_some_and(|peak_at| (first..=last).contains(&peak_at))
    {
        return Err("highest total memory offset is outside the sampled window");
    }
    Ok((reading, coverage))
}

pub(super) fn valid_memory<'a>(
    launch: &LaunchLine,
    reading: &'a MemoryReading,
    coverage: Option<&SamplingCoverage>,
) -> Result<&'a MemoryReading, &'static str> {
    let machine = launch
        .machine
        .as_ref()
        .ok_or("controlled launch has no machine description")?;
    let method = launch
        .memory_method
        .as_ref()
        .ok_or("controlled launch has no memory attribution scope")?;
    let gpu_bytes = gpu_bytes(reading).filter(|_| reading.gpus.len() == machine.gpus.len());
    let host_only = coverage
        .is_some_and(|coverage| coverage.first_sample_since_launch_ms.is_none())
        && reading.gpus.is_empty()
        && reading.host_bytes.is_some()
        && method.host() == HostMemoryMethod::CgroupChargedLessPageCache;
    if machine.gpus.is_empty() || (gpu_bytes.is_none() && !host_only) {
        return Err("window has no valid per-GPU memory for the launch's devices");
    }
    if machine
        .gpus
        .iter()
        .all(|gpu| gpu.memory_architecture() == MemoryArchitecture::Dedicated)
    {
        if method.gpu_scope() != AttributedScope::Accelerator {
            return Err("dedicated memory requires accelerator attribution");
        }
    } else if machine
        .gpus
        .iter()
        .all(|gpu| gpu.memory_architecture() == MemoryArchitecture::Unified)
    {
        if method.gpu_scope() == AttributedScope::ProcessTree && machine.gpus.len() != 1 {
            return Err("process-tree footprint cannot be split across several unified GPUs");
        }
        let valid = match (method.gpu_scope(), method.host()) {
            (AttributedScope::ProcessTree, HostMemoryMethod::NotApplicable) => gpu_bytes.is_some(),
            (AttributedScope::Accelerator, HostMemoryMethod::CgroupChargedLessPageCache) => {
                valid_cgroup_total(reading, gpu_bytes, coverage)
            }
            _ => false,
        };
        if !valid {
            return Err("unified memory requires valid total memory or a process-tree footprint");
        }
    } else {
        return Err("controlled memory on mixed or unknown device architectures is unsupported");
    }
    Ok(reading)
}

fn valid_cgroup_total(
    reading: &MemoryReading,
    gpu_bytes: Option<u64>,
    coverage: Option<&SamplingCoverage>,
) -> bool {
    let Some(total) = reading.total_bytes else {
        return coverage.is_some_and(|coverage| coverage.first_sample_since_launch_ms.is_none());
    };
    let Some((gpu, host)) = gpu_bytes.zip(reading.host_bytes) else {
        return false;
    };
    // A peak combines independent maxima. A partial reading can raise one of those maxima
    // above every whole reading; even with complete coverage, GPU maxima may not coincide.
    let minimum = match coverage {
        None => gpu.max(host),
        Some(coverage) if coverage.complete => reading
            .gpus
            .iter()
            .fold(host, |largest, gpu| largest.max(gpu.bytes)),
        Some(_) => 0,
    };
    (minimum..=gpu.saturating_add(host)).contains(&total)
}

fn gpu_bytes(reading: &MemoryReading) -> Option<u64> {
    reading
        .gpus
        .iter()
        .try_fold(0_u64, |sum, gpu| sum.checked_add(gpu.bytes))
        .filter(|total| *total > 0)
}
