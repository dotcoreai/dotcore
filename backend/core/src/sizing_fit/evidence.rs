//! Selects comparable and independent observations for a sizing fit.
//!
//! Diagnostic readings can challenge an estimate without contributing a fitted row. The reader
//! does not resolve an ambiguous experiment by picking whichever input it encountered first.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_proto::dotcore::{
    engine::v1::EngineKind,
    telemetry::record::v1::{EngineCacheState, Machine},
};

use super::readings::{KeyOf, LaunchReading, LayerPlacement, ReadingKind, key_of};
use super::{Evaluated, RecordedCustomArguments, Selection, SkippedRecord};

pub(super) fn fit_launches(
    selection: &Selection<'_>,
    evaluated: &[Evaluated<'_>],
    skipped: &mut Vec<SkippedRecord>,
) -> BTreeSet<KeyOf> {
    let controlled = selection
        .matching
        .iter()
        .any(|reading| reading.controlled());
    let mut readings_per_launch = BTreeMap::<_, usize>::new();
    for reading in &selection.matching {
        if reading.scenario.is_some() || reading.kind == ReadingKind::Startup {
            *readings_per_launch.entry(key_of(reading.key)).or_default() += 1;
        }
    }

    let mut candidates = Vec::new();
    for (reading, _) in evaluated {
        let key = key_of(reading.key);
        let reason = match reading.kind {
            ReadingKind::Startup if controlled => {
                Some("deployment readings at ready are not comparable with controlled scenarios")
            }
            ReadingKind::Measurement if reading.on_launch_line => {
                Some("legacy measurement has no verified scenario; use it to check the estimate")
            }
            ReadingKind::Startup | ReadingKind::Scenario | ReadingKind::Active => {
                if readings_per_launch
                    .get(&key)
                    .is_some_and(|count| *count > 1)
                {
                    Some(if reading.controlled() {
                        "multiple scenario windows for this launch; no single fit reading is identified"
                    } else {
                        "multiple readings at ready for this launch; no single fit reading is identified"
                    })
                } else {
                    fit_exclusion(selection, reading)
                }
            }
            _ => continue,
        };
        match reason {
            Some(reason) => skip(skipped, reading, reason),
            None => candidates.push(*reading),
        }
    }

    if let Some((first, others)) = candidates.split_first()
        && let Some(reason) = incompatible(selection, first, others)
    {
        for reading in candidates {
            skip(skipped, reading, reason);
        }
        return BTreeSet::new();
    }
    candidates
        .into_iter()
        .map(|reading| key_of(reading.key))
        .collect()
}

pub(super) fn is_fit_point(reading: &LaunchReading<'_>, chosen: &BTreeSet<KeyOf>) -> bool {
    matches!(
        reading.kind,
        ReadingKind::Startup | ReadingKind::Scenario | ReadingKind::Active | ReadingKind::Window
    ) && chosen.contains(&key_of(reading.key))
}

pub(super) fn unknown_placement(
    selection: &Selection<'_>,
    reading: &LaunchReading<'_>,
) -> Option<&'static str> {
    (EngineKind::try_from(selection.target.engine_kind) == Ok(EngineKind::LlamaCpp)
        && matches!(reading.layer_placement(), LayerPlacement::Unknown))
    .then_some("llama.cpp start has no verified full GPU layer placement")
}

fn fit_exclusion(selection: &Selection<'_>, reading: &LaunchReading<'_>) -> Option<&'static str> {
    if reading.capped_at_maximum_context() {
        return Some(if reading.controlled() {
            "scenario's full GPU launch stopped at the model's maximum context"
        } else {
            "full GPU launch stopped at the model's maximum context"
        });
    }
    if reading.key.engine_start > 1 {
        return Some("later engine start of this deployment generation");
    }
    if reading.record_id.is_empty()
        || reading.key.deployment_id.is_empty()
        || reading.key.lifecycle_generation == 0
        || reading.key.engine_start == 0
    {
        return Some("record has no complete launch identity");
    }
    if let Some(reason) = unknown_placement(selection, reading) {
        return Some(reason);
    }
    let build = reading.launch.build.as_ref();
    if build.is_none_or(|build| build.node_revision.trim().is_empty()) {
        return Some("record has no build revision");
    }
    if build.is_none_or(|build| build.catalog_revision.trim().is_empty()) {
        return Some("record has no catalog revision");
    }
    if reading.launch.machine.as_ref().is_none_or(|machine| {
        machine.gpus.is_empty() || machine.gpus.iter().any(|gpu| gpu.model.is_empty())
    }) {
        return Some("record has no comparable GPU hardware description");
    }
    let inputs = reading.inputs().expect("matching record has launch inputs");
    if inputs.engine_artifact_id.is_empty() {
        return Some("record has no engine artifact identity");
    }
    let engine_kind = EngineKind::try_from(selection.target.engine_kind).unwrap_or_default();
    if inputs.engine_cache() == EngineCacheState::Unspecified
        || (engine_kind == EngineKind::Vllm
            && inputs.engine_cache() == EngineCacheState::Existing
            && compile_cache_hit(reading).is_none())
    {
        return Some("record has no verified engine cache condition");
    }
    if RecordedCustomArguments::classify(engine_kind, &inputs.custom_argument_tokens)
        == RecordedCustomArguments::Unverifiable
    {
        return Some("record has unverifiable custom arguments");
    }
    None
}

fn incompatible<'a>(
    selection: &Selection<'_>,
    first: &LaunchReading<'a>,
    others: &[&LaunchReading<'a>],
) -> Option<&'static str> {
    let build = |reading: &LaunchReading<'a>| {
        reading
            .launch
            .build
            .as_ref()
            .expect("fit candidate has build")
    };
    let inputs = |reading: &LaunchReading<'a>| reading.inputs().expect("fit candidate has inputs");
    let first_build = build(first);
    let first_inputs = inputs(first);
    let engine_kind = EngineKind::try_from(selection.target.engine_kind).unwrap_or_default();
    let first_arguments =
        RecordedCustomArguments::classify(engine_kind, &first_inputs.custom_argument_tokens);
    if others.iter().any(|reading| {
        let other = build(reading);
        other.node_revision != first_build.node_revision
            || other.development_build != first_build.development_build
    }) {
        Some("recorded build revisions differ")
    } else if others
        .iter()
        .any(|reading| build(reading).catalog_revision != first_build.catalog_revision)
    {
        Some("recorded catalog revisions differ")
    } else if others
        .iter()
        .any(|reading| inputs(reading).engine_artifact_id != first_inputs.engine_artifact_id)
    {
        Some("recorded engine artifacts differ")
    } else if others.iter().any(|reading| {
        inputs(reading).engine_cache() != first_inputs.engine_cache()
            || compile_cache_hit(reading) != compile_cache_hit(first)
    }) {
        Some("recorded engine cache conditions differ")
    } else if others.iter().any(|reading| {
        first.launch.memory_method != reading.launch.memory_method
            || hardware(first) != hardware(reading)
    }) {
        Some("recorded hardware or memory methods differ")
    } else if others.iter().any(|reading| {
        RecordedCustomArguments::classify(engine_kind, &inputs(reading).custom_argument_tokens)
            != first_arguments
    }) {
        Some("recorded custom arguments differ")
    } else {
        None
    }
}

fn hardware(reading: &LaunchReading<'_>) -> Machine {
    let mut machine = reading
        .launch
        .machine
        .clone()
        .expect("fit candidate has hardware");
    // Machine and device identities distinguish hosts, not otherwise equivalent hardware.
    machine.node_id.clear();
    for gpu in &mut machine.gpus {
        gpu.device_id.clear();
    }
    machine
}

fn compile_cache_hit(reading: &LaunchReading<'_>) -> Option<bool> {
    reading.vllm_figures()?.compile_cache_hit
}

fn skip(skipped: &mut Vec<SkippedRecord>, reading: &LaunchReading<'_>, reason: &str) {
    skipped.push(SkippedRecord {
        record_id: reading.record_id.to_owned(),
        reason: reason.to_owned(),
    });
}
