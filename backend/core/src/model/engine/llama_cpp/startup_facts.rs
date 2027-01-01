//! Extracts main-model placement and startup milestones from llama.cpp output.
//!
//! Only a unique placement inside the main load belongs to the measured model.
//! Engine and runtime log clocks help check ordering but neither locates work on the launch clock.

use dotcore_proto::dotcore::telemetry::record::v1::{
    LlamaCppFigures, StartupExtractionOutcome as Outcome, StartupObservationStatus as Status,
    StartupStage, StartupStageKind as Kind, StartupTimingSource as Source, startup::EngineFigures,
};
use dotcore_runtime::RuntimeLogEntry;

use crate::model::engine::startup_facts::{ExtractedStartupFacts, StartupFactExtractor};

/// Version of this extractor, recorded with every figure set it produces.
const EXTRACTOR_VERSION: u32 = 2;

// llama.cpp b12359, b12774, b12977 and b13368 `src/llama-model.cpp`, `llama_model_base::load_tensors`:
// "%s: offloaded %d/%d layers to GPU", the layers on the GPU over the model's layers plus its
// output layer.
const PREFIX: &str = "load_tensors: offloaded ";
const SUFFIX: &str = " layers to GPU";

/// Extracts llama.cpp's layer placement from its startup output.
pub(super) struct LlamaCppStartupFactExtractor;

impl StartupFactExtractor for LlamaCppStartupFactExtractor {
    fn extract(&self, output: &str) -> ExtractedStartupFacts {
        let (on_gpu, count) = main_placement(output).unzip();
        ExtractedStartupFacts {
            facts: EngineFigures::LlamaCpp(LlamaCppFigures {
                extractor_version: EXTRACTOR_VERSION,
                layers_on_gpu: on_gpu,
                layer_count: count,
            }),
            missing: if on_gpu.is_some() {
                Vec::new()
            } else {
                vec!["layers_on_gpu"]
            },
        }
    }

    fn activities(
        &self,
        version: &str,
        entries: &[RuntimeLogEntry],
    ) -> (Outcome, Vec<StartupStage>) {
        if version != "b12977" {
            return (Outcome::Unsupported, Vec::new());
        }

        let mut stages = Vec::new();
        let mut first_capture = None;
        let mut previous = None;
        let mut engine_time = None;
        let mut milestone = None;
        for entry in entries {
            let Ok(line) = std::str::from_utf8(&entry.content) else {
                continue;
            };
            let (timestamp, message) = log_message(line.trim_end());
            let Some((kind, duration_ms)) = marker(message) else {
                continue;
            };

            // The runtime stamps captured lines, while common/log.cpp stamps enqueue time
            // relative to logger initialization. Neither bounds delivery delay.
            if previous.is_some_and(|prior: &RuntimeLogEntry| {
                entry.source != prior.source
                    || entry.timestamp < prior.timestamp
                    || (entry.timestamp == prior.timestamp && entry.stream != prior.stream)
            }) || timestamp.is_some_and(|time| Some(time) < engine_time)
                || milestone == Some(Kind::EngineReady)
            {
                return (Outcome::Ambiguous, Vec::new());
            }
            previous = Some(entry);
            engine_time = timestamp.or(engine_time);

            // server-context.cpp loads the target (including warmup), draft and projector
            // in that order. Allocation and Metal compilation may recur across these loads.
            if !matches!(kind, Kind::Allocation | Kind::Compilation) {
                if !ordered(milestone, kind) {
                    return (Outcome::Ambiguous, Vec::new());
                }
                milestone = Some(kind);
            }

            // Only compare runtime captures. The launcher uses the epoch on clock failure;
            // never rebase later markers onto a different origin or the engine's clock.
            let origin = *first_capture.get_or_insert(entry.timestamp);
            let runtime_log_offset_ms = if origin > std::time::UNIX_EPOCH {
                entry
                    .timestamp
                    .duration_since(origin)
                    .ok()
                    .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
            } else {
                None
            };
            record_stage(&mut stages, kind, duration_ms, runtime_log_offset_ms);
        }

        let outcome = if milestone == Some(Kind::EngineReady)
            && stages.iter().any(|stage| stage.kind() == Kind::MainLoad)
        {
            Outcome::Complete
        } else {
            Outcome::Missing
        };
        (outcome, stages)
    }

    fn measurement_arguments(&self, version: &str) -> &'static [&'static str] {
        // These releases print tensor placement at level 4. HTTP bodies are debug (5).
        match version {
            "b12359" | "b12774" | "b12977" | "b13368" => &["-lv", "4"],
            _ => &[],
        }
    }

    fn requires_complete_history(&self) -> bool {
        true
    }
}

fn main_placement(output: &str) -> Option<(u32, u32)> {
    let mut loading = false;
    let mut draft = false;
    let mut placement = None;
    for line in output.lines() {
        if line.contains("load_model: loading model '") {
            if loading || draft {
                return None;
            }
            loading = true;
        } else if line.contains(": loading draft model") {
            draft = true;
        } else if !draft && let Some((_, layers)) = line.split_once(PREFIX) {
            if !loading || placement.is_some() {
                return None;
            }
            let (on_gpu, count) = layers.trim_end().strip_suffix(SUFFIX)?.split_once('/')?;
            let on_gpu = on_gpu.parse().ok()?;
            let count = count.parse().ok()?;
            if count == 0 || on_gpu > count {
                return None;
            }
            placement = Some((on_gpu, count));
        }
    }
    placement
}

fn ordered(previous: Option<Kind>, next: Kind) -> bool {
    let sequence = [
        Kind::MainLoad,
        Kind::Warmup,
        Kind::DraftLoad,
        Kind::ProjectorLoad,
        Kind::EngineReady,
    ];
    let position = |kind| sequence.iter().position(|&stage| stage == kind);
    previous.and_then(position) < position(next)
}

fn record_stage(
    stages: &mut Vec<StartupStage>,
    kind: Kind,
    duration_ms: Option<u64>,
    runtime_log_offset_ms: Option<u64>,
) {
    if let Some(stage) = stages.iter_mut().find(|stage| stage.kind() == kind) {
        stage.count = stage.count.map(|n| n.saturating_add(1));
        stage.duration_ms = stage.duration_ms.max(duration_ms);
        return;
    }

    stages.push(StartupStage {
        kind: kind.into(),
        source: Source::EngineReported.into(),
        status: if duration_ms.is_some() {
            Status::Observed.into()
        } else {
            Status::Uncertain.into()
        },
        count: Some(1),
        duration_ms,
        runtime_log_offset_ms,
        ..Default::default()
    });
}

fn log_message(line: &str) -> (Option<[u64; 4]>, &str) {
    let Some((prefix, message)) = line.split_once(" I ") else {
        return (None, line.strip_prefix("I ").unwrap_or(line));
    };
    let mut parts = prefix.split('.');
    let mut time = [0; 4];
    for value in &mut time {
        let Some(part) = parts.next().and_then(|v| v.parse().ok()) else {
            return (None, line);
        };
        *value = part;
    }
    if parts.next().is_some() || time[1] >= 60 || time[2] >= 1000 || time[3] >= 1000 {
        return (None, line);
    }
    (Some(time), message)
}

// b12977's server-common.h and common.h truncate function names to twelve characters.
// server.cpp sets is_ready immediately before model loaded, not when the socket listens.
fn marker(message: &str) -> Option<(Kind, Option<u64>)> {
    let kind = match message {
        "srv  server_run_i: model loaded" => Kind::EngineReady,
        "cmn  common_init_: warming up the model with an empty run - please wait ... (--no-warmup to disable)" => {
            Kind::Warmup
        }
        line if line.starts_with("srv    load_model: loading model '") && line.ends_with('\'') => {
            Kind::MainLoad
        }
        line if line.starts_with("common_speculative_init_result: loading draft model '")
            && line.ends_with('\'') =>
        {
            Kind::DraftLoad
        }
        line if line.starts_with("srv    load_model: loaded multimodal model, '")
            && line.ends_with('\'') =>
        {
            Kind::ProjectorLoad
        }
        // llama-context.cpp reports this buffer only after successful allocation. Scheduler
        // reservation also runs in no-allocation mode, so its duration is not evidence here.
        line if line.starts_with("llama_context: ")
            && line.contains("  output buffer size = ")
            && line.ends_with(" MiB") =>
        {
            Kind::Allocation
        }
        _ => return Some((Kind::Compilation, Some(compilation_ms(message)?))),
    };
    Some((kind, None))
}

// ggml-metal-device.m calls newLibraryWithSource for both source origins. Neither the
// presence of a metallib nor loading a prebuilt library proves a compiler cache hit.
fn compilation_ms(message: &str) -> Option<u64> {
    if let Some(seconds) = message.strip_prefix("ggml_metal_library_init_from_source: compiled in ")
    {
        return seconds_ms(seconds.strip_suffix(" sec")?);
    }
    let (libraries, summary) = message
        .strip_prefix("ggml_metal_library_compile_all: loaded ")?
        .split_once(" libraries from ")?;
    libraries.parse::<std::num::NonZeroU32>().ok()?;
    let (total, single) = summary
        .strip_prefix("embedded data in ")
        .or_else(|| summary.strip_prefix("source in "))?
        .split_once(" sec (max single = ")?;
    seconds_ms(single.strip_suffix(" sec)")?)?;
    seconds_ms(total)
}

fn seconds_ms(seconds: &str) -> Option<u64> {
    let (whole, fraction) = seconds.split_once('.')?;
    if fraction.len() != 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(fraction.parse().ok()?)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use dotcore_runtime::{RuntimeLogHistory, RuntimeLogSource, RuntimeLogStreamKind};

    use super::*;
    use crate::model::engine::startup_facts::{StartupFactsDiagnostics, read_startup_diagnostics};

    const MAIN: &str = "srv    load_model: loading model 'private-sentinel'";
    const READY: &str = "srv  server_run_i: model loaded";
    const DRAFT: &str = "common_speculative_init_result: loading draft model 'private-sentinel'";
    const ALLOCATION: &str = "llama_context:  CUDA_Host  output buffer size =     0.50 MiB";
    const WARMUP: &str = "cmn  common_init_: warming up the model with an empty run - please wait ... (--no-warmup to disable)";
    const PROJECTOR: &str = "srv    load_model: loaded multimodal model, 'private-sentinel'";

    fn history(lines: &[&str]) -> RuntimeLogHistory {
        RuntimeLogHistory {
            entries: lines
                .iter()
                .enumerate()
                .map(|(index, line)| RuntimeLogEntry {
                    source: RuntimeLogSource {
                        name: "workload".to_owned(),
                        label: "workload".to_owned(),
                    },
                    timestamp: UNIX_EPOCH + Duration::from_secs(index as u64),
                    stream: RuntimeLogStreamKind::Stderr,
                    content: format!("{line}\n").into_bytes(),
                    truncated: false,
                })
                .collect(),
            has_older_output: false,
            candidate_budget_truncated: false,
        }
    }

    async fn diagnostics(history: RuntimeLogHistory) -> StartupFactsDiagnostics {
        read_startup_diagnostics(&LlamaCppStartupFactExtractor, "b12977", |_| {
            std::future::ready(Ok(history.clone()))
        })
        .await
    }

    #[tokio::test]
    async fn first_marker_offsets_use_capture_time_not_engine_time_or_the_slowest_occurrence() {
        let mut page = history(&[
            "unrelated output",
            "0.00.001.111 I srv    load_model: loading model 'private-sentinel'",
            ALLOCATION,
            "ggml_metal_library_init_from_source: compiled in 0.012 sec",
            "ggml_metal_library_init_from_source: compiled in 0.915 sec",
            WARMUP,
            PROJECTOR,
            "0.00.002.111 I srv  server_run_i: model loaded",
        ]);
        let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let micros = [
            0, 100_900, 100_900, 303_800, 1_500_000, 1_700_000, 5_000_000, 6_715_000,
        ];
        for (entry, micros) in page.entries.iter_mut().zip(micros) {
            entry.timestamp = base + Duration::from_micros(micros);
        }

        let result = diagnostics(page).await;
        assert_eq!(result.extraction, Outcome::Complete);
        assert_eq!(
            result
                .stages
                .iter()
                .map(|s| (s.kind(), s.runtime_log_offset_ms, s.duration_ms))
                .collect::<Vec<_>>(),
            [
                (Kind::MainLoad, Some(0), None),
                (Kind::Allocation, Some(0), None),
                (Kind::Compilation, Some(202), Some(915)),
                (Kind::Warmup, Some(1599), None),
                (Kind::ProjectorLoad, Some(4899), None),
                (Kind::EngineReady, Some(6614), None),
            ]
        );
        for stage in result.stages {
            assert_eq!(stage.span, None);
            assert_eq!(stage.timing_uncertainty_ms, None);
            assert_eq!(stage.source(), Source::EngineReported);
        }
    }

    #[tokio::test]
    async fn an_unavailable_capture_origin_is_not_replaced_with_an_engine_clock() {
        let result = diagnostics(history(&[
            "0.00.001.111 I srv    load_model: loading model 'x'",
            "0.12.000.000 I srv  server_run_i: model loaded",
        ]))
        .await;
        assert_eq!(result.extraction, Outcome::Complete);
        assert_eq!(result.stages.len(), 2);
        for stage in result.stages {
            assert_eq!(stage.runtime_log_offset_ms, None);
        }

        let mut mixed = history(&["noise", MAIN, READY]);
        mixed.entries[2].source.name = "another workload".to_owned();
        let result = diagnostics(mixed).await;
        assert_eq!(result.extraction, Outcome::Ambiguous);
        assert!(result.stages.is_empty());
    }

    #[tokio::test]
    async fn preserves_only_supported_engine_evidence_without_aligning_log_clocks() {
        let result = diagnostics(history(&[
            "ggml_metal_library_compile_all: loaded 8 libraries from embedded data in 1.245 sec (max single = 1.101 sec)",
            "0.00.001.111 I srv    load_model: loading model 'private-sentinel'",
            "load_tensors: offloaded 4/6 layers to GPU",
            ALLOCATION,
            WARMUP,
            DRAFT,
            "load_tensors: offloaded 6/6 layers to GPU",
            ALLOCATION,
            PROJECTOR,
            "ggml_metal_library_init_from_source: compiled in 0.012 sec",
            "0.23.123.001 I srv  server_run_i: model loaded",
        ]))
        .await;

        assert_eq!(result.extraction, Outcome::Complete);
        assert!(!format!("{result:?}").contains("private-sentinel"));
        assert_eq!(
            result.read.unwrap().extracted,
            figures(&format!(
                "{MAIN}\nload_tensors: offloaded 4/6 layers to GPU"
            ))
        );
        assert_eq!(result.stages.len(), 7);
        for kind in [
            Kind::MainLoad,
            Kind::DraftLoad,
            Kind::ProjectorLoad,
            Kind::Allocation,
            Kind::Warmup,
            Kind::Compilation,
            Kind::EngineReady,
        ] {
            let compiled = kind == Kind::Compilation;
            let count = if compiled || kind == Kind::Allocation {
                2
            } else {
                1
            };
            let stage = result.stages.iter().find(|s| s.kind() == kind).unwrap();
            assert_eq!(stage.count, Some(count));
            assert_eq!(stage.duration_ms, compiled.then_some(1245));
            assert_eq!(
                stage.status(),
                if compiled {
                    Status::Observed
                } else {
                    Status::Uncertain
                }
            );
            assert_eq!(stage.source(), Source::EngineReported);
            assert_eq!(stage.span, None);
            assert_eq!(stage.timing_uncertainty_ms, None);
        }
    }

    #[tokio::test]
    async fn no_inference_from_listening_cache_files_or_missing_markers() {
        let mut delayed = history(&[MAIN, READY, "health check"]);
        delayed.entries[2].timestamp += Duration::from_secs(120);
        let result = diagnostics(delayed).await;
        assert_eq!(result.extraction, Outcome::Complete);
        assert_eq!(result.stages.len(), 2);
        assert_eq!(result.stages[1].kind(), Kind::EngineReady);
        assert_eq!(result.stages[1].span, None);
        assert_eq!(result.stages[1].duration_ms, None);

        let result = diagnostics(history(&[
            MAIN,
            "srv  server_on_li: listening on 127.0.0.1",
            "ggml_metal_library_init: loading 'default.metallib'",
            "ggml_metal_library_init: loaded in 0.124 sec",
            "ggml_metal_library_init_from_source: compiled in NaN sec",
            "sched_reserve: reserve took 10.25 ms, sched copies = 1",
            "payload: srv  server_run_i: model loaded",
        ]))
        .await;
        assert_eq!(result.extraction, Outcome::Missing);
        assert_eq!(result.stages.len(), 1);
        assert_eq!(result.stages[0].kind(), Kind::MainLoad);
        assert_eq!(diagnostics(history(&[])).await.extraction, Outcome::Missing);
        let unsupported = read_startup_diagnostics(&LlamaCppStartupFactExtractor, "b12774", |_| {
            std::future::ready(Ok(history(&[MAIN, READY])))
        })
        .await;
        assert_eq!(unsupported.extraction, Outcome::Unsupported);
        assert!(unsupported.stages.is_empty());
    }

    #[tokio::test]
    async fn ambiguous_order_does_not_change_independent_placement_extraction() {
        let mut simultaneous = history(&[MAIN, READY]);
        simultaneous.entries[1].timestamp = UNIX_EPOCH;
        simultaneous.entries[1].stream = RuntimeLogStreamKind::Stdout;
        assert_eq!(
            diagnostics(simultaneous).await.extraction,
            Outcome::Ambiguous
        );
        for lines in [
            vec![MAIN, MAIN, READY],
            vec![READY, MAIN],
            vec![MAIN, READY, DRAFT],
            vec![MAIN, PROJECTOR, DRAFT, READY],
            vec![
                "0.02.000.000 I srv    load_model: loading model 'x'",
                "0.01.000.000 I srv  server_run_i: model loaded",
            ],
        ] {
            assert_eq!(
                diagnostics(history(&lines)).await.extraction,
                Outcome::Ambiguous
            );
        }
        let mut page = history(&[MAIN, "load_tensors: offloaded 4/6 layers to GPU", READY]);
        page.entries[2].timestamp = UNIX_EPOCH;
        assert_eq!(
            diagnostics(page.clone()).await.extraction,
            Outcome::Complete
        );

        page.entries[0].timestamp = UNIX_EPOCH + Duration::from_secs(1);
        let result = diagnostics(page).await;
        assert_eq!(result.extraction, Outcome::Ambiguous);
        assert!(result.stages.is_empty());
        assert!(result.read.unwrap().extracted.complete());
    }

    #[tokio::test]
    async fn clipped_history_and_failed_reads_cannot_supply_launch_evidence() {
        for reason in 0..3 {
            let mut page = history(&[MAIN, "load_tensors: offloaded 4/6 layers to GPU", READY]);
            page.entries[0].timestamp = UNIX_EPOCH + Duration::from_millis(500);
            match reason {
                0 => page.entries[1].truncated = true,
                1 => page.has_older_output = true,
                _ => page.candidate_budget_truncated = true,
            }
            let result = diagnostics(page).await;
            assert_eq!(result.extraction, Outcome::Truncated);
            assert!(result.stages.is_empty());
            assert!(result.read.is_none());
        }
        for failure in [
            Outcome::Timeout,
            Outcome::IdentityMismatch,
            Outcome::Unavailable,
        ] {
            let result = read_startup_diagnostics(&LlamaCppStartupFactExtractor, "b12977", |_| {
                std::future::ready(Err(failure))
            })
            .await;
            assert_eq!(result.extraction, failure);
            assert!(result.stages.is_empty());
            assert!(result.read.is_none());
        }
    }

    /// Load lines in the format llama.cpp b12774 prints, for a 48-layer model on one CUDA GPU.
    const LOAD: &str = "\
srv    load_model: loading model 'model.gguf'
load_tensors: loading model tensors, this can take a while... (mmap = true, direct_io = false)
load_tensors: offloading output layer to GPU
load_tensors: offloading 47 repeating layers to GPU
load_tensors: offloaded 49/49 layers to GPU
load_tensors:        CUDA0 model buffer size = 19114.29 MiB
load_tensors:   CPU_Mapped model buffer size =   515.31 MiB";

    fn figures(output: &str) -> ExtractedStartupFacts {
        LlamaCppStartupFactExtractor.extract(output)
    }

    #[test]
    fn reads_the_layers_loaded_on_the_gpu() {
        assert_eq!(
            figures(LOAD),
            ExtractedStartupFacts {
                facts: EngineFigures::LlamaCpp(LlamaCppFigures {
                    extractor_version: EXTRACTOR_VERSION,
                    layers_on_gpu: Some(49),
                    layer_count: Some(49),
                }),
                missing: Vec::new(),
            }
        );
    }

    #[test]
    fn a_partial_offload_keeps_both_numbers() {
        let output = "srv    load_model: loading model 'model.gguf'\n\
                      0.01.204.118 I load_tensors: offloaded 40/49 layers to GPU";

        assert_eq!(
            figures(output).facts,
            EngineFigures::LlamaCpp(LlamaCppFigures {
                extractor_version: EXTRACTOR_VERSION,
                layers_on_gpu: Some(40),
                layer_count: Some(49),
            })
        );
    }

    #[test]
    fn only_the_main_load_can_supply_placement() {
        let draft = "common_speculative_init_result: loading draft model 'draft.gguf'\nload_tensors: offloaded 5/5 layers to GPU";
        let partial = LOAD.replace("49/49", "40/49");
        assert_eq!(figures(&format!("{partial}\n{draft}")), figures(&partial));
        assert_eq!(figures(&format!("{LOAD}\n{draft}")), figures(LOAD));

        let absent = figures("");
        for output in [
            draft.to_owned(),
            "load_tensors: offloaded 5/5 layers to GPU".to_owned(),
            format!("srv load_model: loading model 'model.gguf'\n{draft}"),
            format!("{LOAD}\nload_tensors: offloaded 5/5 layers to GPU"),
            format!("{LOAD}\n{LOAD}"),
            LOAD.replace("49/49", "50/49"),
            LOAD.replace("49/49", "0/0"),
        ] {
            assert_eq!(figures(&output), absent, "{output}");
        }
    }

    #[test]
    fn output_without_the_line_or_with_an_unreadable_one_leaves_both_absent() {
        let absent = ExtractedStartupFacts {
            facts: EngineFigures::LlamaCpp(LlamaCppFigures {
                extractor_version: EXTRACTOR_VERSION,
                layers_on_gpu: None,
                layer_count: None,
            }),
            missing: vec!["layers_on_gpu"],
        };

        assert_eq!(figures(&LOAD.replace("offloaded 49/49", "kept")), absent);
        assert_eq!(
            figures("load_tensors: offloaded -1/49 layers to GPU"),
            absent
        );
        assert_eq!(figures("load_tensors: offloaded all layers to GPU"), absent);
    }
}
