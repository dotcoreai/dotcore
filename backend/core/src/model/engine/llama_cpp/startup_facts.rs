//! Extracts main-model layer placement from llama.cpp startup output.
//!
//! The draft can report its own complete offload even when the main model did not fit.
//! Only a unique placement inside the main load belongs to the measured model.

use dotcore_proto::dotcore::telemetry::record::v1::{LlamaCppFigures, startup::EngineFigures};

use crate::model::engine::startup_facts::{ExtractedStartupFacts, StartupFactExtractor};

/// Version of this extractor, recorded with every figure set it produces.
const EXTRACTOR_VERSION: u32 = 2;

// llama.cpp b12359, b12774 and b12977 `src/llama-model.cpp`, `llama_model_base::load_tensors`:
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

    fn measurement_arguments(&self, version: &str) -> &'static [&'static str] {
        // These releases print tensor placement at level 4. HTTP bodies are debug (5).
        match version {
            "b12359" | "b12774" | "b12977" => &["-lv", "4"],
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

#[cfg(test)]
mod tests {
    use super::*;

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
