//! Recognizes vLLM's refusals to start for lack of memory: when the device has less free memory
//! than its startup memory budget, for example `Free memory on device cuda:0 (111.66/121.63 GiB)
//! on startup is less than desired GPU memory utilization (0.97, 117.98 GiB)`; when the memory
//! left for its KV cache can't hold one request at the maximum model length, for example `To serve
//! at least one request with the model's max seq len (262144), (32.00 GiB KV cache is needed,
//! which is larger than the available KV cache memory (5.59 GiB)`; and when no memory is left for
//! its KV cache at all, `No available memory for the cache blocks`.
//!
//! The first two are reported with the memory vLLM needed and the memory it found, the first with
//! or without weights held by another process; the last prints no figures. Only fixed marker text
//! is matched, so reworded or malformed lines are not recognized. When the line repeats, the last
//! occurrence wins.

use super::startup_facts::gib_bytes;
use crate::model::engine::startup_refusal::StartupRefusal;

/// Start of vLLM's refusal when free device memory is below its startup memory budget.
const MEMORY_REFUSAL_MARKER: &str = "Free memory on device ";

/// Text between the free memory figures and the budget in that refusal.
const MEMORY_REFUSAL_COMPARISON: &str = " GiB) on startup is less than ";

/// Start of vLLM's refusal when its KV cache can't hold one request at the maximum model length.
const KV_CACHE_REFUSAL_MARKER: &str =
    "To serve at least one request with the model's max seq len (";

/// Text between the KV cache memory one request needs and the memory available for it.
const KV_CACHE_REFUSAL_COMPARISON: &str =
    " GiB KV cache is needed, which is larger than the available KV cache memory (";

/// vLLM's refusal when no memory is left for its KV cache once the model is loaded.
const NO_KV_CACHE_MEMORY_MARKER: &str = "No available memory for the cache blocks.";

/// Returns vLLM's refusal in startup output, in chronological order with one entry per line.
pub(super) fn startup_refusal(output: &str) -> Option<StartupRefusal> {
    output.lines().rev().find_map(|line| {
        memory_refusal(line)
            .or_else(|| kv_cache_refusal(line))
            .or_else(|| no_kv_cache_memory_refusal(line))
    })
}

/// Reads the free figure from `(free/total GiB)` and the budget from the last
/// `(utilization, budget GiB)` of one refusal line.
fn memory_refusal(line: &str) -> Option<StartupRefusal> {
    let refusal = &line[line.find(MEMORY_REFUSAL_MARKER)?..];
    let (free, budget) = refusal.split_once(MEMORY_REFUSAL_COMPARISON)?;
    let free_bytes = gib_bytes(free.rsplit_once('(')?.1.split_once('/')?.0)?;
    let needed_bytes = gib_bytes(budget.split_once(" GiB)")?.0.rsplit_once(", ")?.1)?;
    Some(StartupRefusal::InsufficientFreeMemory {
        needed_bytes,
        free_bytes,
        line: line.trim().to_owned(),
    })
}

/// Reads the maximum model length from `max seq len (N), (`, the KV cache memory one request needs
/// before the comparison and the memory available for it after.
fn kv_cache_refusal(line: &str) -> Option<StartupRefusal> {
    let refusal = &line[line.find(KV_CACHE_REFUSAL_MARKER)? + KV_CACHE_REFUSAL_MARKER.len()..];
    let (context, rest) = refusal.split_once("), (")?;
    let (needed, available) = rest.split_once(KV_CACHE_REFUSAL_COMPARISON)?;
    Some(StartupRefusal::InsufficientKvCacheMemory {
        context_tokens: context.parse().ok()?,
        needed_bytes: gib_bytes(needed)?,
        available_bytes: gib_bytes(available.split_once(" GiB)")?.0)?,
        line: line.trim().to_owned(),
    })
}

fn no_kv_cache_memory_refusal(line: &str) -> Option<StartupRefusal> {
    line.contains(NO_KV_CACHE_MEMORY_MARKER)
        .then(|| StartupRefusal::NoRoomForKvCache {
            line: line.trim().to_owned(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The refusal captured from vLLM 0.32 on a DGX Spark, as raised in its engine core process,
    /// followed by the traceback and shutdown warnings it prints after.
    const MEMORY_REFUSAL: &str = "\
(EngineCore pid=212) INFO 11-04 09:12:40 [gpu_model_runner.py:5483] Model loading took 52.18 GiB memory and 41.204417 seconds
(EngineCore pid=212) ERROR 11-04 09:12:52 [core.py:1080] EngineCore failed to start.
(EngineCore pid=212) ERROR 11-04 09:12:52 [core.py:1080] Traceback (most recent call last):
(EngineCore pid=212) ERROR 11-04 09:12:52 [core.py:1080]   File \"[REDACTED]\", line 260, in determine_available_memory
(EngineCore pid=212) ERROR 11-04 09:12:52 [core.py:1080]     self.requested_memory = request_memory(init_snapshot, self.cache_config)
(EngineCore pid=212) ERROR 11-04 09:12:52 [core.py:1080] ValueError: Free memory on device cuda:0 (111.66/121.63 GiB) on startup is less than desired GPU memory utilization (0.97, 117.98 GiB). Decrease GPU memory utilization or reduce GPU memory used by other processes.
(APIServer pid=1) RuntimeError: Engine core initialization failed. See root cause above. Failed core proc(s): {}";

    fn gib(value: &str) -> u64 {
        gib_bytes(value).expect("GiB figure")
    }

    #[test]
    fn memory_refusal_reports_needed_and_free_memory() {
        assert_eq!(
            startup_refusal(MEMORY_REFUSAL),
            Some(StartupRefusal::InsufficientFreeMemory {
                needed_bytes: gib("117.98"),
                free_bytes: gib("111.66"),
                line: MEMORY_REFUSAL
                    .lines()
                    .nth(5)
                    .expect("refusal line")
                    .to_owned(),
            })
        );
    }

    #[test]
    fn memory_refusal_with_externally_held_weights_reports_the_engine_budget() {
        let line = "ValueError: Free memory on device cuda:0 (20.10/31.36 GiB) on startup is less than the engine's budget after excluding external process's weights (0.9, 24.50 GiB). Decrease GPU memory utilization or reduce GPU memory used by other processes.";

        assert_eq!(
            startup_refusal(line),
            Some(StartupRefusal::InsufficientFreeMemory {
                needed_bytes: gib("24.50"),
                free_bytes: gib("20.10"),
                line: line.to_owned(),
            })
        );
    }

    #[test]
    fn a_kv_cache_too_small_for_one_request_reports_its_needed_and_available_memory() {
        // vLLM 0.34.0's wording (`v1/core/kv_cache_planning.py`, `_check_enough_kv_cache_memory`)
        // under the extensible KV cache, which a launch without a KV cache size uses.
        let line = "(EngineCore pid=212) ERROR 11-29 10:02:11 [core.py:1080] ValueError: To serve at least one request with the model's max seq len (262144), (32.00 GiB KV cache is needed, which is larger than the available KV cache memory (5.59 GiB). Based on the available memory, the estimated maximum model length is 45792. The extensible KV cache already takes all device memory left after the model, its activations, CUDA graphs and warmup; decrease `max_model_len` or `max_num_seqs`, or the model needs a device with more memory. Decreasing `max_model_len` also reduces what is needed. See https://docs.vllm.ai/en/latest/configuration/conserving_memory/ for more details.";

        assert_eq!(
            startup_refusal(&format!(
                "{line}\nRuntimeError: Engine core initialization failed."
            )),
            Some(StartupRefusal::InsufficientKvCacheMemory {
                context_tokens: 262_144,
                needed_bytes: gib("32.00"),
                available_bytes: gib("5.59"),
                line: line.to_owned(),
            })
        );
    }

    #[test]
    fn no_memory_left_for_the_kv_cache_is_a_refusal_without_figures() {
        // vLLM 0.34.0's wording (`v1/core/kv_cache_planning.py`, `_check_enough_kv_cache_memory`)
        // when the extensible KV cache finds no memory left after warm-up on a busy device.
        let line = "(EngineCore pid=212) ERROR 11-29 10:14:37 [core.py:1080] ValueError: No available memory for the cache blocks. The extensible KV cache already takes all device memory left after the model, its activations, CUDA graphs and warmup; decrease `max_model_len` or `max_num_seqs`, or the model needs a device with more memory. See https://docs.vllm.ai/en/latest/configuration/conserving_memory/ for more details.";

        assert_eq!(
            startup_refusal(&format!(
                "{line}\nRuntimeError: Engine core initialization failed."
            )),
            Some(StartupRefusal::NoRoomForKvCache {
                line: line.to_owned(),
            })
        );
    }

    #[test]
    fn other_startup_failures_have_no_refusal() {
        let output = "ValueError: Free memory on device cuda:0 (lots/31.36 GiB) on startup is less than desired GPU memory utilization (0.9, 24.50 GiB).\nRuntimeError: Engine core initialization failed. See root cause above.";

        assert_eq!(startup_refusal(output), None);
    }
}
