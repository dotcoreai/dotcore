//! Reads the figures vLLM prints while starting, for example
//! `GPU KV cache size: 172,480 tokens` or `Model loading took 21.34 GiB`,
//! into typed figures for telemetry records, and its KV cache size in
//! tokens. It also tells whether its compiled graphs came from the compile
//! cache and how long compiling the others took.
//!
//! Only fixed marker text is matched, so unrelated or reworded lines leave
//! the matching figure unset instead of failing. When a line repeats, the last
//! occurrence wins. GiB figures are printed with two decimals, so converted
//! byte values are accurate to about 5 MiB.

use std::{collections::BTreeMap, time::Duration};

use dotcore_domain::real_time;
use dotcore_proto::dotcore::telemetry::record::v1::{VllmFigures, startup::EngineFigures};

use crate::model::engine::{
    started_context::StartupOutput,
    startup_facts::{ExtractedStartupFacts, StartupFactExtractor, read_startup_facts},
};

/// Version of this extractor, recorded with every figure set it produces.
pub(crate) const EXTRACTOR_VERSION: u32 = 3;

const BYTES_PER_GIB: f64 = (1_u64 << 30) as f64;

// vLLM v0.34.0 `vllm/compilation/backends.py`, `CompilerManager.compile`: one line per compile
// range once its last graph is loaded from the cache or compiled.
const CACHE_LOAD_MARKER: &str = "Directly load the compiled graph(s) for compile range ";
const COMPILE_MARKER: &str = "Compiling a graph for compile range ";
// The AOT loader in vllm/compilation/decorators.py reports a successful read from disk.
const AOT_LOAD_MARKER: &str = "Directly load AOT compilation from ";

/// Bound on reading the startup output for the started context, a real runtime read that holds the
/// deployment from becoming ready while it runs.
const STARTED_CONTEXT_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Extracts vLLM startup memory facts from its engine output.
pub(crate) struct VllmStartupFactExtractor;

impl StartupFactExtractor for VllmStartupFactExtractor {
    fn extract(&self, output: &str) -> ExtractedStartupFacts {
        let compile = compile_figures(output);
        let facts = VllmFigures {
            extractor_version: EXTRACTOR_VERSION,
            kv_cache_token_capacity: last_value(output, "GPU KV cache size: ", " tokens")
                .and_then(tokens),
            kv_cache_reserved_bytes: last_value(output, ", reserved ", " GiB memory for KV Cache")
                .or_else(|| last_value(output, "Available KV cache memory: ", " GiB"))
                .and_then(gib_bytes),
            model_loading_bytes: last_value(output, "Model loading took ", " GiB")
                .and_then(gib_bytes),
            cuda_graph_bytes: last_value(output, "Graph capturing finished in ", " GiB")
                .and_then(|value| value.rsplit(", took ").next())
                .and_then(gib_bytes),
            startup_cuda_free_bytes: last_value(output, "Initial free memory ", " GiB")
                .and_then(gib_bytes),
            compile_cache_hit: compile.cache_hit,
            compile_ms: compile.compile_ms,
        };
        // vLLM compiles between loading the model and sizing its KV cache, so output holding the
        // figures below holds the compile lines too; a launch that compiles nothing prints none.
        let missing = [
            ("kv_cache_token_capacity", facts.kv_cache_token_capacity),
            ("kv_cache_reserved_bytes", facts.kv_cache_reserved_bytes),
            ("model_loading_bytes", facts.model_loading_bytes),
            ("cuda_graph_bytes", facts.cuda_graph_bytes),
            ("startup_cuda_free_bytes", facts.startup_cuda_free_bytes),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.is_none().then_some(name))
        .collect();
        ExtractedStartupFacts {
            facts: EngineFigures::Vllm(facts),
            missing,
        }
    }
}

/// Reads the tokens vLLM's KV cache holds from its startup output.
pub(super) async fn kv_cache_tokens(output: &dyn StartupOutput) -> anyhow::Result<u64> {
    let read = real_time::bound(
        STARTED_CONTEXT_READ_TIMEOUT,
        read_startup_facts(&VllmStartupFactExtractor, |query| output.read_page(query)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("vLLM startup output took too long to read"))??;
    match read.map(|read| read.extracted.facts) {
        Some(EngineFigures::Vllm(facts)) => facts.kv_cache_token_capacity,
        _ => None,
    }
    .ok_or_else(|| anyhow::anyhow!("vLLM printed no KV cache size while starting"))
}

/// Whether vLLM's compiled graphs came from its compile cache, and the time compiling took.
#[derive(Debug, Default, PartialEq)]
struct CompileFigures {
    /// True when vLLM reports reuse without any compile marker, false when it compiles a graph;
    /// none when neither is observed.
    cache_hit: Option<bool>,

    /// Time spent compiling the ranges that weren't cached; none when none was compiled.
    compile_ms: Option<u64>,
}

/// Reads vLLM's compile lines: one per compile range of each compiled model part, either loaded
/// from the cache or compiled. Every tensor parallel worker prints its own lines for the same
/// ranges at the same time, so a range's time is the longest any worker printed, and the ranges'
/// times add up.
fn compile_figures(output: &str) -> CompileFigures {
    let mut loaded = false;
    let mut compiled = BTreeMap::<(&str, &str), f64>::new();
    let mut unreadable = false;
    for line in output.lines() {
        if line.contains(CACHE_LOAD_MARKER) || line.contains(AOT_LOAD_MARKER) {
            loaded = true;
            continue;
        }
        let Some(start) = line.find(COMPILE_MARKER) else {
            continue;
        };
        let rest = &line[start + COMPILE_MARKER.len()..];
        let parsed = rest.split_once(" takes ").and_then(|(range, time)| {
            let seconds = time.strip_suffix(" s")?.trim().parse::<f64>().ok()?;
            (seconds.is_finite() && seconds >= 0.0).then_some((range, seconds))
        });
        match parsed {
            Some((range, seconds)) => {
                let longest = compiled.entry((part(&line[..start]), range)).or_default();
                *longest = longest.max(seconds);
            }
            None => unreadable = true,
        }
    }
    let any_compiled = unreadable || !compiled.is_empty();
    CompileFigures {
        cache_hit: (loaded || any_compiled).then_some(!any_compiled),
        compile_ms: (!unreadable && !compiled.is_empty())
            .then(|| (compiled.values().sum::<f64>() * 1_000.0).round() as u64),
    }
}

/// The compiled model part a compile line names in the brackets just before its message, or
/// nothing for the main model.
fn part(before_message: &str) -> &str {
    before_message
        .strip_suffix("] ")
        .and_then(|text| text.rfind('[').map(|start| &text[start + 1..]))
        .filter(|part| !part.contains(':'))
        .unwrap_or("")
}

/// Returns the text between the last `prefix` and the following `suffix` on the same line.
fn last_value<'a>(output: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    output.lines().rev().find_map(|line| {
        let start = line.rfind(prefix)? + prefix.len();
        let rest = &line[start..];
        rest.find(suffix).map(|end| rest[..end].trim())
    })
}

fn tokens(value: &str) -> Option<u64> {
    value.replace(',', "").parse().ok()
}

/// Converts a GiB figure vLLM printed into bytes, or none when it is not a non-negative number.
pub(super) fn gib_bytes(value: &str) -> Option<u64> {
    let gib = value.trim().parse::<f64>().ok()?;
    (gib.is_finite() && gib >= 0.0).then(|| (gib * BYTES_PER_GIB).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Startup lines cut from a real vLLM 0.1.dev19754 launch on an RTX 5090 (point V2).
    const V2_STARTUP: &str = "\
(EngineCore pid=364) INFO 09-25 16:03:41 [gpu_model_runner.py:5483] Model loading took 21.34 GiB memory and 12.040773 seconds
(EngineCore pid=364) INFO 09-25 16:05:36 [gpu_worker.py:492] Initial free memory 30.86 GiB, reserved 5.59 GiB memory for KV Cache as specified by kv_cache_memory_bytes config and skipped memory profiling. This does not respect the gpu_memory_utilization config.
(EngineCore pid=364) INFO 09-25 16:05:36 [kv_cache_utils.py:2044] Auto-fit max_model_len: reduced from 262144 to 172480 to fit in available GPU memory (5.59 GiB available for KV cache)
(EngineCore pid=364) INFO 09-25 16:05:36 [kv_cache_utils.py:1882] GPU KV cache size: 172,480 tokens, Maximum concurrency for 172,480 tokens per request: 1.00x
(EngineCore pid=364) INFO 09-25 16:05:48 [gpu_model_runner.py:6988] Graph capturing finished in 3 secs, took 0.56 GiB
(APIServer pid=1) INFO:     Application startup complete.";

    fn gib(value: f64) -> u64 {
        (value * BYTES_PER_GIB).round() as u64
    }

    fn extract(output: &str) -> ExtractedStartupFacts {
        VllmStartupFactExtractor.extract(output)
    }

    #[test]
    fn extracts_every_fact_from_real_startup_lines() {
        assert_eq!(
            extract(V2_STARTUP),
            ExtractedStartupFacts {
                facts: EngineFigures::Vllm(VllmFigures {
                    extractor_version: EXTRACTOR_VERSION,
                    kv_cache_token_capacity: Some(172_480),
                    kv_cache_reserved_bytes: Some(gib(5.59)),
                    model_loading_bytes: Some(gib(21.34)),
                    cuda_graph_bytes: Some(gib(0.56)),
                    startup_cuda_free_bytes: Some(gib(30.86)),
                    // The point V2 launch compiled nothing: it printed no compile line.
                    compile_cache_hit: None,
                    compile_ms: None,
                }),
                missing: Vec::new(),
            }
        );
    }

    #[test]
    fn truncated_output_yields_partial_facts() {
        let truncated = V2_STARTUP.lines().take(2).collect::<Vec<_>>().join("\n");

        assert_eq!(
            extract(&truncated),
            ExtractedStartupFacts {
                facts: EngineFigures::Vllm(VllmFigures {
                    extractor_version: EXTRACTOR_VERSION,
                    kv_cache_reserved_bytes: Some(gib(5.59)),
                    model_loading_bytes: Some(gib(21.34)),
                    startup_cuda_free_bytes: Some(gib(30.86)),
                    ..VllmFigures::default()
                }),
                missing: vec!["kv_cache_token_capacity", "cuda_graph_bytes"],
            }
        );
    }

    #[test]
    fn profiled_launch_reports_available_kv_memory() {
        let output =
            "(EngineCore pid=9) INFO [gpu_worker.py:400] Available KV cache memory: 12.25 GiB";

        let EngineFigures::Vllm(facts) = extract(output).facts else {
            panic!("vLLM figures expected");
        };

        assert_eq!(facts.kv_cache_reserved_bytes, Some(gib(12.25)));
    }

    #[tokio::test]
    async fn the_kv_cache_tokens_are_the_size_vllm_printed() {
        assert_eq!(
            kv_cache_tokens(&Output(V2_STARTUP))
                .await
                .expect("KV cache tokens"),
            172_480
        );

        let error = kv_cache_tokens(&Output(
            "(APIServer pid=1) INFO: Application startup complete.",
        ))
        .await
        .expect_err("output without a KV cache size");
        assert_eq!(
            format!("{error:#}"),
            "vLLM printed no KV cache size while starting"
        );
    }

    /// Compile lines in vLLM v0.34.0's format (`vllm/compilation/backends.py`), as two tensor
    /// parallel workers print them for a main model with two compile ranges and a vision encoder.
    const COLD_COMPILE: &str = "\
(Worker_TP0 pid=210) INFO 12-16 10:02:11 [backends.py:1110] Using cache directory: /var/cache/dotcore-engine/vllm/torch_compile_cache/5f1e2d3c4b/rank_0_0/backbone for vLLM's torch.compile
(Worker_TP0 pid=210) INFO 12-16 10:02:30 [backends.py:422] Compiling a graph for compile range (1, 8192) takes 18.42 s
(Worker_TP1 pid=211) INFO 12-16 10:02:30 [backends.py:422] Compiling a graph for compile range (1, 8192) takes 18.97 s
(Worker_TP0 pid=210) INFO 12-16 10:02:41 [backends.py:422] Compiling a graph for compile range (8193, 16384) takes 10.11 s
(Worker_TP1 pid=211) INFO 12-16 10:02:41 [backends.py:422] Compiling a graph for compile range (8193, 16384) takes 9.80 s
(Worker_TP0 pid=210) INFO 12-16 10:02:49 [backends.py:422] [encoder] Compiling a graph for compile range (1, 8192) takes 4.25 s
(Worker_TP1 pid=211) INFO 12-16 10:02:49 [backends.py:422] [encoder] Compiling a graph for compile range (1, 8192) takes 4.25 s
(Worker_TP0 pid=210) INFO 12-16 10:02:50 [monitor.py:62] torch.compile took 45.03 s in total";

    /// The same launch again, every graph loaded from the compile cache.
    const WARM_COMPILE: &str = "\
(Worker_TP0 pid=210) INFO 12-16 10:12:20 [backends.py:315] Directly load the compiled graph(s) for compile range (1, 8192) from the cache, took 2.118 s
(Worker_TP0 pid=210) INFO 12-16 10:12:21 [backends.py:315] Directly load the compiled graph(s) for compile range (8193, 16384) from the cache, took 1.020 s
(Worker_TP0 pid=210) INFO 12-16 10:12:22 [monitor.py:62] torch.compile took 4.31 s in total";

    #[test]
    fn a_cold_start_compiles_every_range_once_across_workers() {
        let EngineFigures::Vllm(facts) = extract(COLD_COMPILE).facts else {
            panic!("vLLM figures expected");
        };

        // 18.97 s, the slower worker's (1, 8192), plus 10.11 s and the encoder's 4.25 s.
        assert_eq!(
            (facts.compile_cache_hit, facts.compile_ms),
            (Some(false), Some(33_330))
        );
    }

    #[test]
    fn a_warm_start_loads_every_range_from_the_cache() {
        let EngineFigures::Vllm(facts) = extract(WARM_COMPILE).facts else {
            panic!("vLLM figures expected");
        };

        assert_eq!(
            (facts.compile_cache_hit, facts.compile_ms),
            (Some(true), None)
        );
    }

    #[test]
    fn a_warm_start_loads_aot_compilation_from_the_cache() {
        for hit in [
            "Directly load AOT compilation from path /cache/vllm/model",
            "Directly load AOT compilation from cache",
        ] {
            let output = format!(
                "(EngineCore pid=9) INFO [decorators.py:305] {hit}\n\
                 (EngineCore pid=9) INFO [monitor.py:62] torch.compile took 0.26 s in total"
            );
            let EngineFigures::Vllm(facts) = extract(&output).facts else {
                panic!("vLLM figures expected");
            };

            assert_eq!(
                (facts.compile_cache_hit, facts.compile_ms),
                (Some(true), None)
            );
        }
    }

    #[test]
    fn a_cache_directory_without_an_engine_hit_or_compile_marker_is_unknown() {
        let directory = COLD_COMPILE.lines().next().expect("cache directory line");
        let output = format!("{directory}\n[monitor.py:62] torch.compile took 1.5 s in total");
        let EngineFigures::Vllm(facts) = extract(&output).facts else {
            panic!("vLLM figures expected");
        };

        assert_eq!((facts.compile_cache_hit, facts.compile_ms), (None, None));
    }

    #[test]
    fn one_compiled_range_among_loaded_ones_is_a_cache_miss() {
        let output = format!(
            "{WARM_COMPILE}\nDirectly load AOT compilation from path /cache/vllm/model\n{}",
            COLD_COMPILE.lines().nth(3).expect("line")
        );

        let EngineFigures::Vllm(facts) = extract(&output).facts else {
            panic!("vLLM figures expected");
        };

        assert_eq!(
            (facts.compile_cache_hit, facts.compile_ms),
            (Some(false), Some(10_110))
        );
    }

    #[test]
    fn an_unreadable_compile_time_leaves_the_time_absent_but_still_misses() {
        let output = "(Worker_TP0 pid=210) INFO 12-16 10:02:30 [backends.py:422] Compiling a graph for compile range (1, 8192) takes many s";

        let EngineFigures::Vllm(facts) = extract(output).facts else {
            panic!("vLLM figures expected");
        };

        assert_eq!(
            (facts.compile_cache_hit, facts.compile_ms),
            (Some(false), None)
        );
    }

    #[test]
    fn last_occurrence_wins_and_malformed_values_are_ignored() {
        let output = "GPU KV cache size: 1,000 tokens\nGPU KV cache size: 2,000 tokens\nModel loading took lots GiB memory";

        let EngineFigures::Vllm(facts) = extract(output).facts else {
            panic!("vLLM figures expected");
        };

        assert_eq!(facts.kv_cache_token_capacity, Some(2_000));
        assert_eq!(facts.model_loading_bytes, None);
    }

    /// A workload whose whole output, one entry per line, fits in one page.
    struct Output(&'static str);

    impl StartupOutput for Output {
        fn read_page<'a>(
            &'a self,
            _query: dotcore_runtime::RuntimeLogQuery,
        ) -> crate::inference::InferenceFuture<'a, anyhow::Result<dotcore_runtime::RuntimeLogHistory>>
        {
            let entries = self
                .0
                .lines()
                .map(|line| dotcore_runtime::RuntimeLogEntry {
                    source: dotcore_runtime::RuntimeLogSource {
                        name: "model".to_owned(),
                        label: "Model".to_owned(),
                    },
                    timestamp: std::time::UNIX_EPOCH,
                    stream: dotcore_runtime::RuntimeLogStreamKind::Stdout,
                    content: line.as_bytes().to_vec(),
                    truncated: false,
                })
                .collect();
            Box::pin(std::future::ready(Ok(dotcore_runtime::RuntimeLogHistory {
                entries,
                has_older_output: false,
                candidate_budget_truncated: false,
            })))
        }
    }
}
