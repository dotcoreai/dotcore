//! Joins the exact records claimed by a manifest and tests their suitability for either reader.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_catalog::Catalog;
use dotcore_proto::dotcore::{
    engine::v1::EngineKind,
    telemetry::record::v1::{
        AttributedScope, DevelopmentScenario, EngineCacheState, EngineFactSource, GpuMemorySource,
        HostMemoryMethod, LaunchKey, LaunchLine, LaunchSource, Machine, MeasurementOutcome,
        MemoryArchitecture, MemoryLine, MemoryMethod, MemoryMode, MemoryPeak, MemoryQuantity,
        MemoryReading, PoolReadQuality, RecordLine, Startup, StartupOutcome, record_line::Line,
        startup::EngineFigures,
    },
};

use crate::sizing_fit::{
    ObservedQuantity, admit,
    controlled::{sampled_peak, total_memory_use, valid_memory},
    readings::{
        HOST_BYTES_READING, KeyOf, LaunchReading, LayerPlacement, ReadingKind, key_of,
        launch_readings,
    },
};

use super::{
    AppliedSetting, CellReport, Decision, EvidenceManifest, EvidencePhase, EvidenceQuantity,
    EvidenceReport, ExpectedCell, Verdict,
};
#[derive(Default)]
pub(super) struct Selected<'a> {
    pub(super) launch: Option<&'a LaunchLine>,
    pub(super) startup_components_only: bool,
    pub(super) window_verified: bool,
    pub(super) reading: Option<LaunchReading<'a>>,
}

pub(super) fn select_cells<'a>(
    catalog: &Catalog,
    manifest: &EvidenceManifest,
    lines: &'a [RecordLine],
) -> (EvidenceReport, Vec<Selected<'a>>) {
    let mut evidence = EvidenceReport {
        target: manifest.target.clone(),
        node_revision: manifest.node_revision.clone(),
        development_build: manifest.development_build,
        memory_method: manifest.memory_method,
        phase: manifest.phase,
        quantity: manifest.quantity,
        cells: Vec::new(),
        errors: Vec::new(),
    };
    if manifest.cells.is_empty()
        || manifest.node_revision.trim().is_empty()
        || manifest.target.catalog_revision.trim().is_empty()
        || catalog.revision() != Some(manifest.target.catalog_revision.as_str())
        || manifest.engine_artifact_id.trim().is_empty()
        || manifest.engine_cache == EngineCacheState::Unspecified
        || !matches!(
            manifest.memory_method.gpu_source(),
            GpuMemorySource::ProcessObservations | GpuMemorySource::RuntimeReported
        )
        || !matches!(
            manifest.memory_method.gpu_scope(),
            AttributedScope::Accelerator | AttributedScope::ProcessTree
        )
    {
        evidence.errors.push(
            "manifest has no cells or lacks pinned catalog, build, artifact, cache or memory provenance"
                .into(),
        );
    }
    let mut index = RecordIndex::default();
    for line in lines {
        index.insert(line);
    }
    let diagnostics = if manifest.phase.is_ordinary() {
        Vec::new()
    } else {
        launch_readings(lines).0
    };
    let diagnostics = diagnostics
        .iter()
        .filter(|reading| reading.kind == ReadingKind::Scenario)
        .map(|reading| ((key_of(reading.key), reading.record_id), reading))
        .collect::<BTreeMap<_, _>>();
    let mut cell_ids = BTreeSet::new();
    let mut record_ids = BTreeSet::new();
    let mut independent = BTreeSet::new();
    let mut selected = Vec::new();
    let mut hardware = None;
    for cell in &manifest.cells {
        let attempt = cell.attempt.as_ref();
        let scenario = attempt.and_then(|attempt| attempt.scenario.as_ref());
        let mut report = CellReport {
            id: cell.id.clone(),
            launch_key: attempt.map(|a| a.launch_key.clone()),
            launch_record_id: attempt.map(|a| a.launch_record_id.clone()),
            scenario_record_id: scenario.map(|s| s.record_id.clone()),
            scenario_number: scenario.map(|s| s.number),
            requested_load: cell.load,
            observed_scenario: None,
            recorded_inputs: None,
            selection: Decision::passed(),
            selected_bytes: None,
            active_to_window_growth_bytes: None,
            selected_source: None,
            claims: BTreeMap::new(),
            observations: Vec::new(),
            whole_window: None,
            serving: None,
            serving_custody: BTreeMap::new(),
            startup: None,
            hardware: None,
            startup_pools: Vec::new(),
            candidate: None,
            host_scope_mismatch: false,
            allowance_range: None,
        };
        let mut chosen = if cell.id.is_empty()
            || !cell_ids.insert(cell.id.as_str())
            || attempt.is_some_and(|a| {
                !independent.insert((
                    &a.launch_key.deployment_id,
                    a.launch_key.lifecycle_generation,
                )) || !record_ids.insert(a.launch_record_id.as_str())
                    || a.scenario
                        .as_ref()
                        .is_some_and(|s| !record_ids.insert(s.record_id.as_str()))
            }) {
            report.selection =
                Decision::contradicted("duplicate cell ID, record ID or deployment generation");
            Selected::default()
        } else {
            select_cell(catalog, manifest, cell, &index, &diagnostics, &mut report)
        };
        if let Some(machine) = chosen.launch.and_then(|launch| launch.machine.as_ref()) {
            let comparable = comparable_hardware(machine);
            if comparable != *hardware.get_or_insert_with(|| comparable.clone()) {
                chosen.reading = None;
                report.selected_bytes = None;
                report.selected_source = None;
                report.selection =
                    Decision::contradicted("recorded hardware differs from the experiment cohort");
            }
        }
        evidence.cells.push(report);
        selected.push(chosen);
    }
    (evidence, selected)
}

fn comparable_hardware(machine: &Machine) -> Machine {
    let mut machine = machine.clone();
    machine.node_id.clear();
    for gpu in &mut machine.gpus {
        gpu.device_id.clear();
    }
    machine
}
#[derive(Default)]
struct RecordIndex<'a> {
    by_id: BTreeMap<&'a str, Vec<&'a RecordLine>>,
    launches: BTreeMap<KeyOf, BTreeSet<&'a str>>,
    scenarios: BTreeMap<(KeyOf, u32), BTreeSet<&'a str>>,
    serving: BTreeMap<KeyOf, BTreeSet<&'a str>>,
}

impl<'a> RecordIndex<'a> {
    fn insert(&mut self, line: &'a RecordLine) {
        let copies = self.by_id.entry(&line.record_id).or_default();
        if copies.contains(&line) {
            return;
        }
        copies.push(line);
        if let Some(key) = &line.key {
            match &line.line {
                Some(Line::Launch(_)) => {
                    self.launches
                        .entry(key_of(key))
                        .or_default()
                        .insert(&line.record_id);
                }
                Some(Line::Memory(MemoryLine {
                    scenario: Some(scenario),
                    ..
                })) => {
                    self.scenarios
                        .entry((key_of(key), scenario.number))
                        .or_default()
                        .insert(&line.record_id);
                }
                Some(Line::Memory(_) | Line::Requests(_)) => {
                    self.serving
                        .entry(key_of(key))
                        .or_default()
                        .insert(&line.record_id);
                }
                None => {}
            }
        }
    }

    fn exact(&self, id: &str, key: &LaunchKey) -> Result<&'a RecordLine, Decision> {
        match self.by_id.get(id).map(Vec::as_slice) {
            None => Err(Decision::insufficient(format!("missing record {id:?}"))),
            Some([line]) if line.key.as_ref() == Some(key) => Ok(line),
            Some([_]) => Err(Decision::contradicted(format!(
                "record {id:?} has a different launch key"
            ))),
            Some(_) => Err(Decision::contradicted(format!(
                "conflicting copies of record {id:?}"
            ))),
        }
    }
}

fn select_cell<'a>(
    catalog: &Catalog,
    manifest: &EvidenceManifest,
    cell: &ExpectedCell,
    index: &RecordIndex<'a>,
    diagnostics: &BTreeMap<(KeyOf, &'a str), &LaunchReading<'a>>,
    report: &mut CellReport,
) -> Selected<'a> {
    let mut chosen = Selected::default();
    let prepare = || -> Result<_, Decision> {
        let attempt = cell
            .attempt
            .as_ref()
            .ok_or_else(|| Decision::insufficient("cell has no bound attempt"))?;
        let key = &attempt.launch_key;
        if key.deployment_id.is_empty()
            || key.lifecycle_generation == 0
            || key.engine_start == 0
            || attempt.launch_record_id.is_empty()
        {
            return Err(Decision::contradicted(
                "attempt has incomplete launch identity",
            ));
        }
        let launch_line = index.exact(&attempt.launch_record_id, key)?;
        let Some(Line::Launch(launch)) = &launch_line.line else {
            return Err(Decision::contradicted(
                "expected launch record is not a launch",
            ));
        };
        if index
            .launches
            .get(&key_of(key))
            .is_some_and(|ids| ids.len() != 1)
        {
            return Err(Decision::contradicted(
                "multiple launch IDs name the same engine start",
            ));
        }
        let startup_components_only = validate_launch(catalog, manifest, cell, launch)?;
        Ok((launch_line, launch, attempt, startup_components_only))
    };
    let (line, launch, attempt, startup_components_only) = match prepare() {
        Ok(value) => value,
        Err(reason) => {
            report.selection = reason;
            return chosen;
        }
    };
    chosen.launch = Some(launch);
    let key = line.key.as_ref().expect("exact validated key");
    report.hardware = launch.machine.as_ref().map(comparable_hardware);
    report.recorded_inputs = launch.inputs.clone();
    report.startup = launch.startup.clone();
    if startup_components_only {
        chosen.startup_components_only = true;
        report.selection = Decision::insufficient(
            "failed startup has no launch-wide memory method; only attributed components can be checked",
        );
        return chosen;
    }
    for id in &attempt.serving_record_ids {
        let decision = if !manifest.phase.is_ordinary()
            || id.is_empty()
            || report.serving_custody.contains_key(id)
        {
            Decision::contradicted("invalid or repeated serving record ID")
        } else {
            match index.exact(id, key) {
                Err(error) => error,
                Ok(record)
                    if matches!(
                        &record.line,
                        Some(Line::Requests(_) | Line::Memory(MemoryLine { scenario: None, .. }))
                    ) =>
                {
                    Decision::passed()
                }
                Ok(_) => Decision::contradicted("expected an ordinary memory or request record"),
            }
        };
        report.serving_custody.insert(id.clone(), decision);
    }
    if manifest.phase.is_ordinary() {
        let records = index
            .serving
            .get(&key_of(key))
            .into_iter()
            .flatten()
            .map(|id| (*id, index.by_id[*id].as_slice()));
        report.serving = Some(super::serving::collect(manifest, launch, records));
    }
    let reading = match manifest.phase {
        EvidencePhase::Ready => ready_reading(manifest, cell, line, launch),
        EvidencePhase::ReadyToStop => {
            ready_to_stop_reading(manifest, cell, line, launch, index, report)
        }
        EvidencePhase::Active | EvidencePhase::Scenario => {
            let result = active_line(cell, index, key);
            match result {
                Ok((line, memory)) => {
                    let diagnostic = diagnostics
                        .get(&(key_of(key), line.record_id.as_str()))
                        .copied();
                    chosen.window_verified = diagnostic.is_some_and(|reading| {
                        admit(reading, verified_request_limits(launch)).is_ok()
                    }) && memory
                        .scenario
                        .as_ref()
                        .is_some_and(|scenario| scenario.outcome() == MeasurementOutcome::Finished);
                    report.observed_scenario = memory.scenario.clone();
                    report.whole_window = memory.peak.clone();
                    scenario_reading(manifest, line, memory, launch, diagnostic)
                }
                Err(decision) => Err(decision),
            }
        }
    };
    match reading {
        Ok(reading) => {
            (report.selected_source, report.selected_bytes) = match manifest.quantity {
                EvidenceQuantity::AttributedBytes
                    if manifest.memory_method.gpu_scope() == AttributedScope::Accelerator
                        && reading.reading.as_ref().is_ok_and(|m| m.gpus.len() > 1)
                        && manifest.phase != EvidencePhase::Ready =>
                {
                    (Some("independent-device-maxima"), None)
                }
                EvidenceQuantity::AttributedBytes => (
                    Some(
                        if manifest.memory_method.gpu_scope() == AttributedScope::ProcessTree {
                            "process-tree-footprint"
                        } else {
                            "accelerator-bytes"
                        },
                    ),
                    reading.attributed_bytes(),
                ),
                EvidenceQuantity::HostBytes => {
                    (Some(HOST_BYTES_READING), reading.owned_host_bytes())
                }
                EvidenceQuantity::SynchronizedTotal => reading
                    .total_memory_use()
                    .map_or((None, None), |total| (Some(total.name), Some(total.bytes))),
            };
            if manifest.phase == EvidencePhase::Active
                && chosen.window_verified
                && let Some((active, window)) = report.selected_bytes.zip(
                    report
                        .whole_window
                        .as_ref()
                        .and_then(|peak| comparable_window_bytes(manifest, launch, peak)),
                )
            {
                if window < active {
                    report.selection = Decision::contradicted(
                        "active peak exceeds the enclosing window peak for the same quantity",
                    );
                    return chosen;
                }
                report.active_to_window_growth_bytes = Some(window - active);
            }
            chosen.reading = Some(reading);
        }
        Err(decision) => report.selection = decision,
    }
    chosen
}

fn comparable_window_bytes(
    manifest: &EvidenceManifest,
    launch: &LaunchLine,
    peak: &MemoryPeak,
) -> Option<u64> {
    if !complete_quantity(manifest, launch, peak) {
        return None;
    }
    let (reading, coverage) = sampled_peak(Some(peak)).ok()?;
    valid_memory(launch, reading, Some(coverage)).ok()?;
    match manifest.quantity {
        EvidenceQuantity::AttributedBytes => match reading.gpus.as_slice() {
            [gpu] => Some(gpu.bytes),
            _ => None,
        },
        EvidenceQuantity::HostBytes => reading.host_bytes,
        EvidenceQuantity::SynchronizedTotal => {
            total_memory_use(launch, reading, false).map(|value| value.bytes)
        }
    }
}

fn validate_launch(
    catalog: &Catalog,
    manifest: &EvidenceManifest,
    cell: &ExpectedCell,
    launch: &LaunchLine,
) -> Result<bool, Decision> {
    if launch
        .development
        .as_ref()
        .and_then(|d| d.controlled.as_ref())
        .is_some_and(|c| c.workload.is_some())
    {
        return Err(Decision::insufficient(
            "planned workload requires verified custody",
        ));
    }
    let build = launch
        .build
        .as_ref()
        .ok_or_else(|| Decision::insufficient("missing build provenance"))?;
    if build.node_revision != manifest.node_revision
        || build.development_build != manifest.development_build
        || build.catalog_revision != manifest.target.catalog_revision
    {
        return Err(Decision::contradicted(
            "launch build or catalog revision differs from the pinned cohort",
        ));
    }
    let eligibility = launch
        .eligibility
        .as_ref()
        .ok_or_else(|| Decision::insufficient("missing launch origin"))?;
    let origin = if manifest.phase.is_ordinary() {
        LaunchSource::Deployment
    } else {
        LaunchSource::Development
    };
    if eligibility.simulated || eligibility.source() != origin {
        return Err(Decision::contradicted(
            "simulated launch or wrong observation origin",
        ));
    }
    let inputs = launch
        .inputs
        .as_ref()
        .ok_or_else(|| Decision::insufficient("missing launch settings"))?;
    let declarations = manifest
        .target
        .validate_launch(catalog, launch)
        .map_err(|error| Decision::contradicted(format!("{:#}", anyhow::Error::new(error))))?;
    // A failed start can have attributed device samples even without a launch-wide method.
    let startup_components_only = launch.memory_method.is_none()
        && origin == LaunchSource::Development
        && launch
            .startup
            .as_ref()
            .is_some_and(|startup| startup.outcome() == StartupOutcome::Failed);
    if inputs.profile_id != cell.profile_id
        || inputs.engine_artifact_id != manifest.engine_artifact_id
        || inputs.engine_cache() != manifest.engine_cache
        || (!startup_components_only
            && launch.memory_method.as_ref() != Some(&manifest.memory_method))
        || !same_values(
            &inputs.engine_parameter_values,
            &cell.engine_parameter_values,
            |a, b| a == b,
        )
        || !same_values(&inputs.option_values, &cell.option_values, |a, b| {
            a.option_id == b.option_id && same_values(&a.values, &b.values, |a, b| a == b)
        })
        || inputs.auxiliary_artifact_ids != cell.auxiliary_artifact_ids
        || inputs.memory_mode() != MemoryMode::ByContext
        || cell.started_context.as_ref().is_some_and(|expected| {
            launch
                .startup
                .as_ref()
                .and_then(|s| s.started_context.as_ref())
                .is_some_and(|actual| actual != expected)
        })
    {
        return Err(Decision::contradicted(
            "recorded settings, artifact series, memory method or started context differ from the expected cell",
        ));
    }
    for (&setting, &expected) in &cell.applied_settings {
        match applied_setting(launch.startup.as_ref(), setting) {
            None => {
                return Err(Decision::insufficient(format!(
                    "required engine fact {setting:?} was not observed"
                )));
            }
            Some(actual) if actual != expected => {
                return Err(Decision::contradicted(format!(
                    "applied setting {setting:?} was {actual}, not {expected} as declared"
                )));
            }
            Some(_) => {}
        }
    }
    if cell.started_context.is_some()
        && launch
            .startup
            .as_ref()
            .and_then(|s| s.started_context.as_ref())
            .is_none()
    {
        return Err(Decision::insufficient(
            "required started context has no engine evidence",
        ));
    }
    if launch.started_at_unix_ms.is_none()
        || launch.machine.as_ref().is_none_or(|machine| {
            machine.gpus.is_empty() || machine.gpus.iter().any(|gpu| gpu.model.is_empty())
        })
    {
        return Err(Decision::insufficient(
            "missing engine start or comparable machine description",
        ));
    }
    if manifest.quantity == EvidenceQuantity::HostBytes
        && launch.machine.as_ref().is_some_and(|machine| {
            machine
                .gpus
                .iter()
                .any(|gpu| gpu.memory_architecture() != MemoryArchitecture::Dedicated)
        })
    {
        return Err(Decision::contradicted(
            "host_bytes applies only beside dedicated GPUs; unified memory is scored as synchronized_total",
        ));
    }
    let request_cap_only = crate::model::engine::EngineContext::configuration_request_cap_only(
        declarations.engine_release.engine_kind,
        &declarations.configuration,
    );
    if request_cap_only {
        if !matches!(
            manifest.phase,
            EvidencePhase::Active | EvidencePhase::Scenario
        ) || !verified_request_limits(launch)
        {
            return Err(Decision::insufficient(
                "shared context requires a loaded measurement with verified request limit and serving slots",
            ));
        }
    } else if crate::model::engine::EngineContext::configuration_grows_after_ready(
        declarations.engine_release.engine_kind,
        &declarations.configuration,
    ) {
        return Err(Decision::insufficient(
            "engine grows after readiness; no verified allocation comparison",
        ));
    }
    if declarations.engine_release.engine_kind() == EngineKind::LlamaCpp {
        let probe = LaunchReading {
            record_id: "",
            key: &LaunchKey::default(),
            launch,
            kind: ReadingKind::Ready,
            on_launch_line: true,
            scenario: None,
            scenario_exclusion: None,
            reading: Err(String::new()),
        };
        match probe.layer_placement() {
            LayerPlacement::Full => {}
            LayerPlacement::Partial { .. } => {
                return Err(Decision::contradicted("engine placed some layers off GPU"));
            }
            // Unknown placement cannot prove a fit, but cannot undo an attributed overrun.
            LayerPlacement::Unknown if startup_components_only => {}
            LayerPlacement::Unknown => {
                return Err(Decision::insufficient(
                    "full GPU layer placement is unknown",
                ));
            }
        }
    }
    Ok(startup_components_only)
}

/// A request-only observation must match the applied controls, not a hypothetical pool total.
fn verified_request_limits(launch: &LaunchLine) -> bool {
    use dotcore_catalog::shared_parameters::{
        CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        TOTAL_CONTEXT_PARAMETER_ID,
    };
    use dotcore_proto::dotcore::telemetry::record::v1::{
        ContextValueSource, parameter_value::Value,
    };

    let Some(inputs) = &launch.inputs else {
        return false;
    };
    let Some(started) = launch
        .startup
        .as_ref()
        .and_then(|startup| startup.started_context.as_ref())
    else {
        return false;
    };
    let requested = |id: &str| {
        inputs
            .engine_parameter_values
            .iter()
            .find(|value| value.parameter_id == id)
            .and_then(|value| match value.value {
                Some(Value::UnsignedInteger(n)) if n > 0 => Some(n),
                _ => None,
            })
    };
    let slots = applied_setting(launch.startup.as_ref(), AppliedSetting::BasaltServingSlots);
    inputs.memory_mode() == MemoryMode::ByContext
        && !inputs
            .engine_parameter_values
            .iter()
            .any(|v| v.parameter_id == TOTAL_CONTEXT_PARAMETER_ID)
        && started.total_context_tokens.is_none()
        && started.per_request_source() == ContextValueSource::EngineReported
        && started.context_tokens_per_request.is_some()
        && started.context_tokens_per_request == requested(CONTEXT_PER_REQUEST_PARAMETER_ID)
        && slots.is_some()
        && slots == requested(PARALLEL_REQUESTS_PARAMETER_ID)
}

pub(super) fn applied_setting(startup: Option<&Startup>, setting: AppliedSetting) -> Option<u64> {
    let figures = startup?.engine_figures.as_ref()?;
    let value = match (setting, figures) {
        (AppliedSetting::BasaltServingSlots, EngineFigures::Basalt(figures)) => {
            figures.serving_slots.as_ref()?
        }
        (AppliedSetting::StrataPrefillChunkTokens, EngineFigures::Strata(figures)) => {
            figures.prefill_chunk_tokens.as_ref()?
        }
        (AppliedSetting::StrataKvPageBytes, EngineFigures::Strata(figures)) => {
            figures.kv_page_bytes.as_ref()?
        }
        (AppliedSetting::StrataKvPageCount, EngineFigures::Strata(figures)) => {
            figures.kv_page_count.as_ref()?
        }
        _ => return None,
    };
    engine_fact_source(value.source())
        .then_some(value.value)
        .flatten()
}

fn engine_fact_source(source: EngineFactSource) -> bool {
    matches!(
        source,
        EngineFactSource::EngineStatus
            | EngineFactSource::EngineMetric
            | EngineFactSource::EngineDiagnostic
    )
}

pub(super) fn same_values<T>(actual: &[T], expected: &[T], eq: impl Fn(&T, &T) -> bool) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .all(|value| expected.iter().filter(|other| eq(value, other)).count() == 1)
        && expected
            .iter()
            .all(|value| actual.iter().filter(|other| eq(other, value)).count() == 1)
}

fn active_line<'a>(
    cell: &ExpectedCell,
    index: &RecordIndex<'a>,
    key: &LaunchKey,
) -> Result<(&'a RecordLine, &'a MemoryLine), Decision> {
    let scenario = cell
        .attempt
        .as_ref()
        .and_then(|a| a.scenario.as_ref())
        .filter(|s| s.number > 0 && !s.record_id.is_empty())
        .ok_or_else(|| Decision::insufficient("cell has no exact scenario identity"))?;
    let line = index.exact(&scenario.record_id, key)?;
    let Some(Line::Memory(memory)) = &line.line else {
        return Err(Decision::contradicted(
            "expected scenario record is not a memory line",
        ));
    };
    if memory.stop.is_some() || memory.hour_since_ready != 0 {
        return Err(Decision::contradicted(
            "scenario record is also marked as a deployment memory line",
        ));
    }
    if memory
        .scenario
        .as_ref()
        .is_none_or(|s| s.number != scenario.number)
        || index
            .scenarios
            .get(&(key_of(key), scenario.number))
            .is_some_and(|ids| ids.len() != 1)
    {
        return Err(Decision::contradicted(
            "expected numbered scenario is missing or ambiguous",
        ));
    }
    if cell.load.is_none()
        || memory.scenario.as_ref().and_then(|s| s.requested.as_ref()) != cell.load.as_ref()
    {
        return Err(Decision::contradicted(
            "scenario target differs from the expected load",
        ));
    }
    Ok((line, memory))
}

fn ready_reading<'a>(
    manifest: &EvidenceManifest,
    cell: &ExpectedCell,
    line: &'a RecordLine,
    launch: &'a LaunchLine,
) -> Result<LaunchReading<'a>, Decision> {
    if cell.load.is_some()
        || cell.attempt.as_ref().is_some_and(|a| a.scenario.is_some())
        || launch.development.is_some()
    {
        return Err(Decision::contradicted(
            "ready comparison does not admit controlled load",
        ));
    }
    let startup = launch
        .startup
        .as_ref()
        .filter(|s| s.outcome() == StartupOutcome::Ready && s.failure.is_none())
        .ok_or_else(|| Decision::insufficient("ready outcome not recorded"))?;
    if startup.ready_memory_method.as_ref() != Some(&manifest.memory_method)
        || startup
            .ready_acquisition
            .as_ref()
            .and_then(|s| s.start_since_launch_ms.zip(s.end_since_launch_ms))
            .is_none_or(|(start, end)| {
                start < startup.duration_ms
                    || start > end
                    || (manifest.quantity == EvidenceQuantity::SynchronizedTotal
                        && manifest.memory_method.gpu_scope() == AttributedScope::Accelerator
                        && end - start > manifest.maximum_skew_ms)
            })
    {
        return Err(Decision::insufficient(
            "ready acquisition time or attribution is not verified",
        ));
    }
    let reading = startup
        .ready
        .as_ref()
        .ok_or_else(|| Decision::insufficient("missing ready memory"))?;
    valid_memory(launch, reading, None).map_err(Decision::insufficient)?;
    selected_reading(manifest, line, launch, ReadingKind::Startup, None, reading)
}

/// The launch's highest reading from Ready on, once every hour up to an observed stop completely
/// covers the selected quantity.
fn ready_to_stop_reading<'a>(
    manifest: &EvidenceManifest,
    cell: &ExpectedCell,
    line: &'a RecordLine,
    launch: &'a LaunchLine,
    index: &RecordIndex<'a>,
    report: &CellReport,
) -> Result<LaunchReading<'a>, Decision> {
    let ready = ready_reading(manifest, cell, line, launch)?;
    let serving = report.serving.as_ref().expect("ordinary phase");
    if serving.timeline.outcome != Verdict::Passed {
        return Err(serving.timeline.clone());
    }

    let pools = selected_pools(manifest, launch);
    let mut readings = vec![LaunchReading {
        kind: ReadingKind::Window,
        on_launch_line: false,
        ..ready
    }];
    for window in serving.windows.iter().filter(|window| !window.is_empty()) {
        if !report.serving_custody.contains_key(&window.record_id) {
            return Err(Decision::insufficient(format!(
                "memory record {:?} is not bound to this cell",
                window.record_id
            )));
        }
        let covered = pools.iter().all(|pool| {
            window.samples.iter().any(|sample| {
                sample.complete
                    && (sample.observation.quantity, sample.observation.gpu_index) == *pool
            })
        });
        let record = index.exact(&window.record_id, ready.key)?;
        let Some(Line::Memory(MemoryLine {
            peak:
                Some(MemoryPeak {
                    highest: Some(reading),
                    ..
                }),
            ..
        })) = record.line.as_ref().filter(|_| covered)
        else {
            return Err(Decision::insufficient(format!(
                "hour {} since Ready lacks complete coverage of the selected quantity",
                window.hour
            )));
        };
        valid_memory(launch, reading, None).map_err(Decision::insufficient)?;
        readings.push(selected_reading(
            manifest,
            record,
            launch,
            ReadingKind::Window,
            None,
            reading,
        )?);
    }
    if readings.len() == 1 {
        return Err(Decision::insufficient("no memory reading after Ready"));
    }

    let device_bytes = |reading: &LaunchReading<'_>| {
        reading
            .reading
            .as_ref()
            .map(|memory| memory.gpus.iter().map(|gpu| gpu.bytes).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let quantity = ObservedQuantity::from(manifest.quantity);
    let devices = readings.iter().map(device_bytes).collect::<Vec<_>>();
    let highest = readings
        .into_iter()
        .max_by_key(|reading| quantity.value(reading))
        .expect("at least one reading");
    // Devices can peak in different hours, and one reading then misses some device's maximum.
    if manifest.quantity == EvidenceQuantity::AttributedBytes
        && devices.iter().any(|bytes| {
            bytes
                .iter()
                .zip(device_bytes(&highest))
                .any(|(bytes, highest)| *bytes > highest)
        })
    {
        return Err(Decision::insufficient(
            "no single record holds the highest reading of every device",
        ));
    }
    Ok(highest)
}

/// The peak of a controlled scenario: during its verified activity, or over its whole window.
fn scenario_reading<'a>(
    manifest: &EvidenceManifest,
    line: &'a RecordLine,
    memory: &'a MemoryLine,
    launch: &'a LaunchLine,
    diagnostic: Option<&LaunchReading<'a>>,
) -> Result<LaunchReading<'a>, Decision> {
    let diagnostic = diagnostic
        .ok_or_else(|| Decision::insufficient("scenario is not joined to a controlled session"))?;
    admit(diagnostic, verified_request_limits(launch)).map_err(Decision::insufficient)?;
    let scenario = memory.scenario.as_ref().expect("checked scenario");
    let peak = if manifest.phase == EvidencePhase::Active {
        verified_activity(memory, scenario).map_err(Decision::insufficient)?
    } else {
        if let Some(reason) = &diagnostic.scenario_exclusion {
            return Err(Decision::insufficient(reason.clone()));
        }
        memory
            .peak
            .as_ref()
            .ok_or_else(|| Decision::insufficient("scenario has no memory peak"))?
    };
    let (reading, coverage) = sampled_peak(Some(peak)).map_err(Decision::insufficient)?;
    valid_memory(launch, reading, Some(coverage)).map_err(Decision::insufficient)?;
    if !complete_quantity(manifest, launch, peak) {
        return Err(Decision::insufficient(format!(
            "{} window has incomplete or incompatible pool acquisitions",
            manifest.phase.name()
        )));
    }
    selected_reading(
        manifest,
        line,
        launch,
        if manifest.phase == EvidencePhase::Active {
            ReadingKind::Active
        } else {
            ReadingKind::Window
        },
        Some(scenario),
        reading,
    )
}

fn selected_reading<'a>(
    manifest: &EvidenceManifest,
    line: &'a RecordLine,
    launch: &'a LaunchLine,
    kind: ReadingKind,
    scenario: Option<&'a DevelopmentScenario>,
    reading: &'a MemoryReading,
) -> Result<LaunchReading<'a>, Decision> {
    let reading = LaunchReading {
        record_id: &line.record_id,
        key: line.key.as_ref().expect("verified key"),
        launch,
        kind,
        on_launch_line: kind == ReadingKind::Startup,
        scenario,
        scenario_exclusion: None,
        reading: Ok(reading),
    };
    if ObservedQuantity::from(manifest.quantity)
        .value(&reading)
        .is_none()
    {
        return Err(Decision::insufficient("selected quantity is not available"));
    }
    Ok(reading)
}

fn verified_activity<'a>(
    memory: &MemoryLine,
    scenario: &'a DevelopmentScenario,
) -> Result<&'a MemoryPeak, &'static str> {
    let requested = scenario.requested.as_ref().ok_or("missing load target")?;
    let load = scenario.observed.as_ref().ok_or("missing achieved load")?;
    if scenario.outcome() != MeasurementOutcome::Finished
        || load.started == 0
        || load.started != load.succeeded
        || [
            load.cancelled,
            load.memory_refused,
            load.other_errors,
            load.rejected,
            load.timed_out_waiting,
        ]
        .into_iter()
        .any(|count| count != 0)
    {
        return Err("scenario did not finish with successful requests");
    }
    let active = scenario
        .active
        .as_ref()
        .ok_or("no verified activity; whole-window peaks cannot stand in for it")?;
    let peak = active.peak.as_ref().ok_or("no active memory peak")?;
    let (_, covered) = sampled_peak(Some(peak))?;
    let outer = memory
        .peak
        .as_ref()
        .and_then(|peak| peak.coverage.as_ref())
        .ok_or("missing whole-window bounds")?;
    let received = scenario
        .end_received_since_launch_ms
        .ok_or("missing caller End receipt")?;
    let (first, last) = active
        .acquisitions
        .as_ref()
        .and_then(|span| span.start_since_launch_ms.zip(span.end_since_launch_ms))
        .ok_or("missing active acquisition bounds")?;
    if !engine_fact_source(active.source())
        || active
            .timing_uncertainty_ms
            .is_none_or(|error| error > u64::from(peak.interval_ms))
        || !covered.complete
        || outer.start_since_launch_ms > covered.start_since_launch_ms
        || covered.end_since_launch_ms > received
        || received > outer.end_since_launch_ms
        || first < covered.start_since_launch_ms
        || last > covered.end_since_launch_ms
        || first >= last
        || covered
            .first_sample_since_launch_ms
            .is_none_or(|sample| sample < first)
        || covered
            .last_sample_since_launch_ms
            .is_none_or(|sample| sample > last)
    {
        return Err("active timing, coverage or acquisition boundary is not verified");
    }
    if requested.parallel_requests == 0
        || requested.context_tokens == 0
        || active.requests.len() != requested.parallel_requests as usize
        || load.most_at_once < requested.parallel_requests
        || load.most_at_once > load.started
        || !active
            .requests
            .windows(2)
            .all(|pair| pair[0].request_index < pair[1].request_index)
        || active.requests.iter().any(|request| {
            request.request_index == 0
                || request.request_index > load.started
                || request.progress_before_tokens == 0
                || request.progress_after_tokens == 0
                || request.context_tokens.is_none_or(|depth| {
                    depth < requested.context_tokens || depth > load.largest_context_tokens
                })
        })
        || active
            .requests
            .iter()
            .map(|r| u128::from(r.progress_before_tokens) + u128::from(r.progress_after_tokens))
            .sum::<u128>()
            > u128::from(load.completion_tokens)
        || active
            .requests
            .iter()
            .map(|r| u128::from(r.context_tokens.unwrap_or_default()))
            .sum::<u128>()
            > u128::from(load.prompt_tokens) + u128::from(load.completion_tokens)
    {
        return Err("progress does not establish the requested joint context depth");
    }
    Ok(peak)
}

fn complete_quantity(manifest: &EvidenceManifest, launch: &LaunchLine, peak: &MemoryPeak) -> bool {
    selected_pools(manifest, launch)
        .into_iter()
        .all(|(quantity, index)| pool_covered(manifest, peak, quantity, index))
}

/// The recorded pools that together measure the manifest's quantity on a validated launch.
fn selected_pools(
    manifest: &EvidenceManifest,
    launch: &LaunchLine,
) -> Vec<(MemoryQuantity, Option<u32>)> {
    match manifest.quantity {
        EvidenceQuantity::AttributedBytes
            if manifest.memory_method.gpu_scope() == AttributedScope::Accelerator =>
        {
            let machine = launch.machine.as_ref().expect("validated machine");
            (0..machine.gpus.len())
                .map(|index| (MemoryQuantity::Gpu, Some(index as u32)))
                .collect()
        }
        EvidenceQuantity::HostBytes => vec![(MemoryQuantity::Host, None)],
        _ => vec![(MemoryQuantity::Total, None)],
    }
}

pub(in crate::sizing_fit) fn pool_covered(
    manifest: &EvidenceManifest,
    peak: &MemoryPeak,
    quantity: MemoryQuantity,
    index: Option<u32>,
) -> bool {
    let (Some(coverage), Some(quality)) = (&peak.coverage, &peak.read_quality) else {
        return false;
    };
    if !coverage.complete || quality.attempted_reads != Some(peak.reading_count) {
        return false;
    }
    // The producer records one acquisition per scheduled slot. Every complete pool shares
    // the total's completion timestamps and gap, including the edges of the window.
    let matches_schedule = |pool: &PoolReadQuality| {
        let at = |offset: Option<u64>| {
            offset.and_then(|ms| coverage.start_since_launch_ms.checked_add(ms))
        };
        pool.usable_reads == Some(peak.reading_count)
            && pool.missed_slots == Some(0)
            && pool.late_reads == Some(0)
            && pool.first_missed_offset_ms.is_none()
            && pool.last_missed_end_offset_ms.is_none()
            && pool.gaps.is_empty()
            && at(pool.first_usable_offset_ms) == coverage.first_sample_since_launch_ms
            && at(pool.last_usable_offset_ms) == coverage.last_sample_since_launch_ms
            && pool.longest_gap_ms == coverage.longest_gap_ms
    };
    unique_pool(peak, MemoryQuantity::Total, None).is_some_and(matches_schedule)
        && usable_pool(manifest, peak, quantity, index).is_some_and(matches_schedule)
}

pub(super) fn usable_pool<'a>(
    manifest: &EvidenceManifest,
    peak: &'a MemoryPeak,
    quantity: MemoryQuantity,
    index: Option<u32>,
) -> Option<&'a PoolReadQuality> {
    let quality = peak.read_quality.as_ref()?;
    let coverage = peak.coverage.as_ref()?;
    let pool = unique_pool(peak, quantity, index)?;
    let method = match quantity {
        MemoryQuantity::Gpu => MemoryMethod {
            host: HostMemoryMethod::Unspecified.into(),
            ..manifest.memory_method
        },
        MemoryQuantity::Host => MemoryMethod {
            host: manifest.memory_method.host,
            ..Default::default()
        },
        _ => manifest.memory_method,
    };
    if peak.interval_ms == 0
        || pool.method.as_ref() != Some(&method)
        || !pool
            .usable_reads
            .zip(quality.attempted_reads)
            .is_some_and(|(count, attempted)| count > 0 && count <= attempted)
        || !pool
            .first_usable_offset_ms
            .zip(pool.last_usable_offset_ms)
            .is_some_and(|(first, last)| {
                first <= last
                    && (pool.usable_reads != Some(1) || first == last)
                    && last
                        < coverage
                            .end_since_launch_ms
                            .saturating_sub(coverage.start_since_launch_ms)
            })
        || (quantity == MemoryQuantity::Total
            && manifest.memory_method.gpu_scope() == AttributedScope::Accelerator
            && manifest.memory_method.host() == HostMemoryMethod::CgroupChargedLessPageCache
            && quality
                .max_synchronized_skew_ms
                .is_none_or(|skew| skew > manifest.maximum_skew_ms))
    {
        return None;
    }
    Some(pool)
}

fn unique_pool(
    peak: &MemoryPeak,
    quantity: MemoryQuantity,
    index: Option<u32>,
) -> Option<&PoolReadQuality> {
    let mut pools = peak
        .read_quality
        .as_ref()?
        .pools
        .iter()
        .filter(|pool| pool.quantity() == quantity && pool.gpu_index == index);
    let pool = pools.next()?;
    pools.next().is_none().then_some(pool)
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::telemetry::record::v1::{
        AppliedUnsigned, BasaltFigures, ContextValueSource, EngineFactSource, LaunchInputs,
        LaunchLine, MemoryMode, ParameterValue, StartedContext, Startup, parameter_value::Value,
        startup::EngineFigures,
    };

    use super::verified_request_limits;

    #[test]
    fn shared_context_evidence_needs_applied_slots_and_cap_without_a_total() {
        let parameter = |name: &str, n| ParameterValue {
            parameter_id: name.into(),
            value: Some(Value::UnsignedInteger(n)),
        };
        let mut launch = LaunchLine {
            inputs: Some(LaunchInputs {
                memory_mode: MemoryMode::ByContext.into(),
                engine_parameter_values: vec![
                    parameter("parallel-requests", 2),
                    parameter("context-per-request", 8192),
                ],
                ..Default::default()
            }),
            startup: Some(Startup {
                started_context: Some(StartedContext {
                    context_tokens_per_request: Some(8192),
                    per_request_source: ContextValueSource::EngineReported.into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!verified_request_limits(&launch));
        launch.startup.as_mut().unwrap().engine_figures =
            Some(EngineFigures::Basalt(BasaltFigures {
                serving_slots: Some(AppliedUnsigned {
                    value: Some(2),
                    source: EngineFactSource::EngineStatus.into(),
                }),
                ..Default::default()
            }));
        assert!(verified_request_limits(&launch));
        let depth_qualifies = |tokens, concurrent| {
            let scenario = super::DevelopmentScenario {
                observed: Some(dotcore_proto::dotcore::telemetry::record::v1::RequestLoad {
                    largest_context_tokens: tokens,
                    most_at_once: concurrent,
                    ..Default::default()
                }),
                ..Default::default()
            };
            crate::sizing_fit::loaded_request_window(&super::LaunchReading {
                record_id: "test",
                key: &super::LaunchKey::default(),
                launch: &launch,
                kind: super::ReadingKind::Window,
                on_launch_line: false,
                scenario: Some(&scenario),
                scenario_exclusion: None,
                reading: Ok(&super::MemoryReading::default()),
            })
        };
        assert!(!depth_qualifies(128, 1));
        assert!(!depth_qualifies(8192, 2));
        assert!(depth_qualifies(8191, 1));
        launch.inputs.as_mut().unwrap().engine_parameter_values[0] =
            parameter("parallel-requests", 4);
        assert!(!verified_request_limits(&launch));
        launch.inputs.as_mut().unwrap().engine_parameter_values[0] =
            parameter("parallel-requests", 2);
        launch
            .startup
            .as_mut()
            .unwrap()
            .started_context
            .as_mut()
            .unwrap()
            .total_context_tokens = Some(16384);
        assert!(!verified_request_limits(&launch));
    }
}
