//! Joins telemetry record lines into the memory readings a sizing fit and check evaluate.
//!
//! Each reading is paired with the engine start that identifies what ran. Controlled launches
//! keep startup, readiness and every scenario separate from deployment hours and legacy
//! measurements. A line that cannot give a usable reading is named with its reason.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_proto::dotcore::telemetry::record::v1::{
    AttributedScope, DevelopmentObservation, DevelopmentScenario, HostMemoryMethod, LaunchInputs,
    LaunchKey, LaunchLine, LaunchSource, MemoryArchitecture, MemoryMode, MemoryPeak, MemoryReading,
    RecordLine, StartupOutcome, VllmFigures, record_line::Line, startup::EngineFigures,
};

use crate::telemetry::RecordCopy;

use super::{SkippedRecord, controlled};

/// The paired readings and the controlled scenario lines no launch can identify.
pub(super) fn launch_readings(
    lines: &[RecordLine],
) -> (Vec<LaunchReading<'_>>, Vec<SkippedRecord>) {
    let (unique, conflicting_ids) = unique_records(lines);
    let controlled = controlled::Sessions::of(&unique, &conflicting_ids);
    let launches = launch_lines(unique.iter().copied());
    let mut readings = Vec::new();
    let mut unpaired = Vec::new();
    for line in unique {
        let key = line.key.as_ref().map(key_of);
        if let Some(session) = key.as_ref().and_then(|key| controlled.get(key)) {
            let ambiguous_id =
                line.record_id.is_empty() || conflicting_ids.contains(line.record_id.as_str());
            readings.extend(session.readings(line, ambiguous_id));
        } else if matches!(&line.line, Some(Line::Memory(memory)) if memory.scenario.is_some()) {
            unpaired.push(SkippedRecord {
                record_id: line.record_id.clone(),
                reason: "scenario has no matching controlled launch".to_owned(),
            });
        } else if key.is_none()
            && matches!(&line.line, Some(Line::Launch(launch)) if launch.development.as_ref().is_some_and(|run| run.controlled.is_some()))
        {
            unpaired.push(SkippedRecord {
                record_id: line.record_id.clone(),
                reason: "controlled launch is missing its launch key".to_owned(),
            });
        } else {
            readings.extend(legacy_reading(line, &launches, &conflicting_ids));
        }
    }
    (readings, unpaired)
}

fn legacy_reading<'a>(
    line: &'a RecordLine,
    launches: &BTreeMap<KeyOf, Vec<(&str, &'a LaunchLine)>>,
    conflicting_ids: &BTreeSet<&str>,
) -> Option<LaunchReading<'a>> {
    let key = line.key.as_ref()?;
    let launch_lines = launches.get(&key_of(key))?;
    let launch = launch_lines[0].1;
    let shared = if conflicting_ids.contains(line.record_id.as_str())
        || launch_lines
            .iter()
            .any(|(id, _)| conflicting_ids.contains(id))
    {
        Some("conflicting copies of a controlled telemetry record share this reading's identity or launch".to_owned())
    } else {
        (launch_lines.len() > 1).then(|| {
            format!(
                "{} launch lines share the launch key of deployment {:?}, generation {}, engine start {}, so their readings can't be told apart",
                launch_lines.len(), key.deployment_id, key.lifecycle_generation, key.engine_start,
            )
        })
    };
    let development = launch.development.as_ref();
    let (kind, on_launch_line, reading) = match &line.line {
        Some(Line::Launch(own)) => match development {
            Some(run) => (
                ReadingKind::Measurement,
                true,
                development_reading(run.observation(), run.peak.as_ref()),
            ),
            None => {
                let startup = own.startup.as_ref()?;
                (
                    ReadingKind::Startup,
                    true,
                    ready_reading(startup.outcome(), startup.ready.as_ref()),
                )
            }
        },
        Some(Line::Memory(memory)) => (
            if development.is_some() {
                ReadingKind::Measurement
            } else {
                ReadingKind::Peak
            },
            false,
            memory
                .peak
                .as_ref()
                .and_then(|peak| peak.highest.as_ref())
                .ok_or_else(|| "stop line has no reading of its last hour".to_owned()),
        ),
        Some(Line::Requests(_)) | None => return None,
    };
    Some(LaunchReading {
        record_id: &line.record_id,
        key,
        launch,
        kind,
        on_launch_line,
        scenario: None,
        scenario_exclusion: None,
        reading: match shared {
            Some(reason) => Err(reason),
            None => reading,
        },
    })
}

/// Counts distinct memory lines whose launch is absent, so no selection can match them.
pub fn memory_lines_without_launch(lines: &[RecordLine]) -> usize {
    let (unique, _) = unique_records(lines);
    let launches = launch_lines(unique.iter().copied());
    unique
        .iter()
        .filter(|line| matches!(line.line, Some(Line::Memory(_))))
        .filter(|line| {
            line.key
                .as_ref()
                .is_none_or(|key| !launches.contains_key(&key_of(key)))
        })
        .count()
}

/// One memory reading of an engine start, joined with the launch line that says what ran.
pub(super) struct LaunchReading<'a> {
    /// Identity of the line holding the reading.
    pub(super) record_id: &'a str,
    pub(super) key: &'a LaunchKey,
    pub(super) launch: &'a LaunchLine,
    pub(super) kind: ReadingKind,

    /// Whether the reading is the launch line's own, which a fit may take as its point.
    pub(super) on_launch_line: bool,
    pub(super) scenario: Option<&'a DevelopmentScenario>,
    pub(super) scenario_exclusion: Option<String>,

    /// The reading, or why its line holds none a fit can use.
    pub(super) reading: Result<&'a MemoryReading, String>,
}

/// What a reading observed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ReadingKind {
    /// A deployment's engine start once it was ready.
    Startup,

    /// The highest readings of an hour since a deployment's engine was ready.
    Peak,

    /// A development measurement: the highest readings under the load it sent.
    Measurement,

    /// The highest readings of a deployment's engine from its start until it was ready, which can
    /// hold warm-up memory an engine takes only when it is free.
    StartPeak,

    /// The first reading after a controlled launch became ready.
    Ready,

    /// The highest readings of a controlled scenario.
    Scenario,

    /// The peak during a scenario's verified active work.
    Active,

    /// The highest readings of a whole window a strict comparison verified: Ready to stop, or one
    /// controlled scenario. It says nothing of what ran when the memory peaked.
    Window,

    /// An hourly memory line that cannot describe a controlled scenario.
    Unsupported,
}

impl ReadingKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Peak => "peak",
            Self::Measurement => "measurement",
            Self::StartPeak => "start-peak",
            Self::Ready => "ready",
            Self::Scenario => "scenario",
            Self::Active => "active",
            Self::Window => "window",
            Self::Unsupported => "unsupported",
        }
    }
}

impl<'a> LaunchReading<'a> {
    pub(super) fn controlled(&self) -> bool {
        self.launch
            .development
            .as_ref()
            .is_some_and(|run| run.controlled.is_some())
    }
    pub(super) fn inputs(&self) -> Option<&'a LaunchInputs> {
        self.launch.inputs.as_ref()
    }

    /// A validated controlled startup peak whose window was not fully sampled.
    pub(super) fn incomplete_start_peak(&self) -> Option<&'a MemoryPeak> {
        if self.kind != ReadingKind::StartPeak || !self.controlled() || self.reading.is_err() {
            return None;
        }
        let peak = self.launch.startup.as_ref()?.start_peak.as_ref()?;
        (!peak.coverage.as_ref()?.complete).then_some(peak)
    }

    /// The highest readings of this launch line's engine while it started, as a reading of their
    /// own; none on other readings, or when the engine never became ready or none was taken.
    pub(super) fn start_peak(&self) -> Option<Self> {
        if !self.on_launch_line || self.kind != ReadingKind::Startup || self.reading.is_err() {
            return None;
        }
        let startup = self.launch.startup.as_ref()?;
        if startup.outcome() != StartupOutcome::Ready {
            return None;
        }
        let highest = startup.start_peak.as_ref()?.highest.as_ref()?;
        Some(Self {
            record_id: self.record_id,
            key: self.key,
            launch: self.launch,
            kind: ReadingKind::StartPeak,
            on_launch_line: true,
            scenario: None,
            scenario_exclusion: None,
            reading: Ok(highest),
        })
    }

    /// Whether the launch was a simulated realization, whose readings are its own estimate.
    pub(super) fn simulated(&self) -> bool {
        self.launch
            .eligibility
            .as_ref()
            .is_some_and(|eligibility| eligibility.simulated)
    }

    pub(super) fn layer_placement(&self) -> LayerPlacement {
        let figures = self
            .launch
            .startup
            .as_ref()
            .and_then(|startup| startup.engine_figures.as_ref());
        match figures {
            Some(EngineFigures::LlamaCpp(figures)) => {
                match (figures.layers_on_gpu, figures.layer_count) {
                    (Some(on_gpu), Some(count)) if on_gpu < count => LayerPlacement::Partial {
                        off_gpu: count - on_gpu,
                        count,
                    },
                    (Some(on_gpu), Some(count)) if count > 0 && on_gpu == count => {
                        LayerPlacement::Full
                    }
                    _ => LayerPlacement::Unknown,
                }
            }
            _ => LayerPlacement::Unknown,
        }
    }

    /// Whether a full GPU start's total context stopped at the model's maximum context rather
    /// than at its memory.
    pub(super) fn capped_at_maximum_context(&self) -> bool {
        self.is_full_gpu()
            && self.started_total_context().is_some()
            && self.started_total_context()
                == self
                    .inputs()
                    .and_then(|inputs| inputs.maximum_context_tokens)
    }

    /// The launch's host memory in the reading; none when it wasn't read.
    pub(super) fn host_bytes(&self) -> Option<u64> {
        self.reading.as_ref().ok()?.host_bytes
    }

    /// Host memory the launch owns beside its dedicated GPUs. None on unified memory, where it is
    /// part of the total use, or when the launch's method doesn't attribute host memory.
    pub(super) fn owned_host_bytes(&self) -> Option<u64> {
        let method = self.launch.memory_method.as_ref()?;
        (!self.unified() && method.host() == HostMemoryMethod::CgroupChargedLessPageCache)
            .then(|| self.host_bytes())
            .flatten()
    }

    /// The deployment generation the reading belongs to, shared by all its engine starts.
    pub(super) fn realization(&self) -> (String, u64) {
        (
            self.key.deployment_id.clone(),
            self.key.lifecycle_generation,
        )
    }

    pub(super) fn node_id(&self) -> String {
        self.launch
            .machine
            .as_ref()
            .map(|machine| machine.node_id.clone())
            .unwrap_or_default()
    }

    /// Model of the launch's first GPU.
    pub(super) fn accelerator(&self) -> String {
        self.launch
            .machine
            .as_ref()
            .and_then(|machine| machine.gpus.first())
            .map(|gpu| gpu.model.clone())
            .unwrap_or_default()
    }

    /// Whether the launch ran on a GPU that shares the host's memory.
    pub(super) fn unified(&self) -> bool {
        self.launch.machine.as_ref().is_some_and(|machine| {
            machine
                .gpus
                .iter()
                .any(|gpu| gpu.memory_architecture() == MemoryArchitecture::Unified)
        })
    }

    /// Whether the launch left its memory to the engine; a launch without a mode was sized by
    /// context.
    pub(super) fn is_full_gpu(&self) -> bool {
        self.inputs()
            .is_some_and(|inputs| inputs.memory_mode() == MemoryMode::FullGpu)
    }

    /// The total context the launch's engine reported it started with.
    pub(super) fn started_total_context(&self) -> Option<u64> {
        self.launch
            .startup
            .as_ref()?
            .started_context
            .as_ref()?
            .total_context_tokens
    }

    /// Startup figures belong to the launch itself and can also describe an admitted scenario
    /// joined to that exact launch. Hourly and legacy follow-up peaks do not carry startup facts.
    pub(super) fn vllm_figures(&self) -> Option<&'a VllmFigures> {
        if !self.on_launch_line
            && (!matches!(
                self.kind,
                ReadingKind::Scenario | ReadingKind::Active | ReadingKind::Window
            ) || self.reading.is_err()
                || self.scenario_exclusion.is_some())
        {
            return None;
        }
        match self.launch.startup.as_ref()?.engine_figures.as_ref()? {
            EngineFigures::Vllm(figures) => Some(figures),
            _ => None,
        }
    }

    /// GPU memory attributed to the launch over all its GPUs; none when the reading has no GPU
    /// part, since an unread GPU is not an empty one.
    pub(super) fn attributed_bytes(&self) -> Option<u64> {
        let reading = self.reading.as_ref().ok()?;
        (!reading.gpus.is_empty()).then(|| reading.gpus.iter().map(|gpu| gpu.bytes).sum())
    }

    /// All the memory the launch took from a unified host pool: the largest of its readings, since
    /// each one can miss memory the others see. None on dedicated memory or without a reading.
    /// The host's used memory increase counts only for a development measurement, which runs
    /// alone; on a deployment it also holds whatever else started since.
    pub(super) fn total_memory_use(&self) -> Option<TotalMemoryUseReading> {
        if !self.unified() {
            return None;
        }
        let reading = self.reading.as_ref().ok()?;
        if matches!(self.kind, ReadingKind::Active | ReadingKind::Window) {
            return controlled::total_memory_use(self.launch, reading, false);
        }
        if self.controlled() {
            // A host-wide delta cannot establish a startup lower bound for the owned workload.
            let allow_host_increase =
                self.incomplete_start_peak().is_none() && self.scenario_exclusion.is_none();
            return controlled::total_memory_use(self.launch, reading, allow_host_increase);
        }
        let whole_tree = self
            .launch
            .memory_method
            .as_ref()
            .is_some_and(|method| method.gpu_scope() == AttributedScope::ProcessTree);
        let ran_alone = self
            .launch
            .eligibility
            .as_ref()
            .is_some_and(|eligibility| eligibility.source() == LaunchSource::Development);
        [
            ran_alone
                .then_some(reading.host_used_increase_bytes)
                .flatten()
                .map(|bytes| ("host-used-increase", bytes)),
            reading.total_bytes.map(|bytes| ("total-memory-use", bytes)),
            whole_tree
                .then(|| self.attributed_bytes())
                .flatten()
                .map(|bytes| ("attributed-bytes", bytes)),
        ]
        .into_iter()
        .flatten()
        .max_by_key(|(_, bytes)| *bytes)
        .map(|(name, bytes)| TotalMemoryUseReading { name, bytes })
    }

    /// The largest workload-owned bound measured in a unified memory window. Independent maxima
    /// cannot be added, and a node-wide increase does not identify this workload's bytes.
    pub(super) fn unified_memory_lower_bound(&self) -> Option<(&'static str, u64)> {
        let reading = self.reading.as_ref().ok()?;
        let method = self.launch.memory_method.as_ref()?;
        let separate_host = method.gpu_scope() == AttributedScope::Accelerator
            && method.host() == HostMemoryMethod::CgroupChargedLessPageCache;
        let largest_gpu = reading.gpus.iter().map(|gpu| gpu.bytes).max();
        [
            largest_gpu.map(|bytes| ("maximum-per-gpu-bytes", bytes)),
            reading
                .host_bytes
                .filter(|_| separate_host)
                .map(|bytes| (HOST_BYTES_READING, bytes)),
            controlled::total_memory_use(self.launch, reading, false)
                .map(|total| (total.name, total.bytes)),
        ]
        .into_iter()
        .flatten()
        .max_by_key(|(_, bytes)| *bytes)
    }
}

/// What the engine reported about layer placement, independent of what was requested.
pub(super) enum LayerPlacement {
    Full,

    Partial { off_gpu: u32, count: u32 },

    Unknown,
}

/// One reading's total memory use and the value it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TotalMemoryUseReading {
    pub(super) name: &'static str,
    pub(super) bytes: u64,
}

/// Name of an independently attributed host memory reading.
pub(super) const HOST_BYTES_READING: &str = "host-bytes";

/// Launch key as an ordered map key.
pub(super) type KeyOf = (String, u64, u64);

pub(super) fn key_of(key: &LaunchKey) -> KeyOf {
    (
        key.deployment_id.clone(),
        key.lifecycle_generation,
        key.engine_start,
    )
}

/// Keeps one copy of each payload. Competing copies stay visible to launch-key joins so an
/// ambiguous controlled identity cannot become evidence under any of the keys it names.
fn unique_records(lines: &[RecordLine]) -> (Vec<&RecordLine>, BTreeSet<&str>) {
    let mut identities = BTreeMap::<&str, Vec<&RecordLine>>::new();
    let mut unique = Vec::new();
    let mut conflicting_ids = BTreeSet::new();
    for line in lines {
        let id = line.record_id.as_str();
        let copies = identities.entry(id).or_default();
        if let Some(first) = copies.first() {
            match RecordCopy::of(first, line) {
                RecordCopy::Exact => continue,
                RecordCopy::ControlledConflict => {
                    conflicting_ids.insert(id);
                }
                RecordCopy::UncontrolledConflict => {}
            }
            if copies[1..].contains(&line) {
                continue;
            }
        }
        copies.push(line);
        unique.push(line);
    }
    (unique, conflicting_ids)
}

/// The launch lines of each launch key with their record identities, each identity once.
fn launch_lines<'a>(
    lines: impl Iterator<Item = &'a RecordLine>,
) -> BTreeMap<KeyOf, Vec<(&'a str, &'a LaunchLine)>> {
    let mut launches = BTreeMap::<KeyOf, Vec<(&str, &LaunchLine)>>::new();
    for line in lines {
        let (Some(key), Some(Line::Launch(launch))) = (line.key.as_ref(), &line.line) else {
            continue;
        };
        let held = launches.entry(key_of(key)).or_default();
        if !held
            .iter()
            .any(|(record_id, _)| *record_id == line.record_id)
        {
            held.push((&line.record_id, launch));
        }
    }
    launches
}

/// The reading at ready of a deployment's engine start, or why there is none.
fn ready_reading(
    outcome: StartupOutcome,
    ready: Option<&MemoryReading>,
) -> Result<&MemoryReading, String> {
    match outcome {
        StartupOutcome::Ready => {
            ready.ok_or_else(|| "launch became ready with no reading at ready".to_owned())
        }
        StartupOutcome::Failed => {
            Err("launch failed to start, so it has no reading at ready".to_owned())
        }
        StartupOutcome::Stopped => {
            Err("launch was stopped before it was ready, so it has no reading at ready".to_owned())
        }
        StartupOutcome::Unknown => Err(
            "launch was replaced before its startup end was seen, so it has no reading at ready"
                .to_owned(),
        ),
        StartupOutcome::Unspecified => {
            Err("launch line doesn't say how its startup ended".to_owned())
        }
    }
}

/// The peak of a development measurement, or why there is none a fit can use.
fn development_reading(
    observation: DevelopmentObservation,
    peak: Option<&MemoryPeak>,
) -> Result<&MemoryReading, String> {
    if observation != DevelopmentObservation::PeakUnderLoad {
        return Err("development measurement doesn't say what it observed".to_owned());
    }
    peak.and_then(|peak| peak.highest.as_ref())
        .ok_or_else(|| "development measurement has no reading".to_owned())
}
