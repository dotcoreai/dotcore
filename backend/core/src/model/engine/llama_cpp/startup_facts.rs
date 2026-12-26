//! Reads the layer placement llama.cpp prints while loading a model, for example
//! `load_tensors: offloaded 49/49 layers to GPU`, into typed figures for telemetry records.
//!
//! Only fixed marker text is matched, so an unrelated or reworded line leaves the figures unset
//! instead of failing, and a figure that isn't a whole number is never guessed. When the line
//! repeats, the last occurrence wins.

use dotcore_proto::dotcore::telemetry::record::v1::{LlamaCppFigures, startup::EngineFigures};

use crate::model::engine::startup_facts::{ExtractedStartupFacts, StartupFactExtractor};

/// Version of this extractor, recorded with every figure set it produces.
const EXTRACTOR_VERSION: u32 = 1;

// llama.cpp b12359, b12774 and b12977 `src/llama-model.cpp`, `llama_model_base::load_tensors`:
// "%s: offloaded %d/%d layers to GPU", the layers on the GPU over the model's layers plus its
// output layer.
const PREFIX: &str = "offloaded ";
const SUFFIX: &str = " layers to GPU";

/// Extracts llama.cpp's layer placement from its startup output.
pub(super) struct LlamaCppStartupFactExtractor;

impl StartupFactExtractor for LlamaCppStartupFactExtractor {
    fn extract(&self, output: &str) -> ExtractedStartupFacts {
        let layers = output.lines().rev().find_map(|line| {
            let start = line.rfind(PREFIX)? + PREFIX.len();
            let rest = &line[start..];
            rest.find(SUFFIX).map(|end| &rest[..end])
        });
        let (on_gpu, count) = layers
            .and_then(|layers| layers.split_once('/'))
            .and_then(|(on_gpu, count)| Some((on_gpu.parse().ok()?, count.parse().ok()?)))
            .unzip();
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Load lines in the format llama.cpp b12774 prints, for a 48-layer model on one CUDA GPU.
    const LOAD: &str = "\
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
        let output = "0.01.204.118 I load_tensors: offloaded 30/63 layers to GPU";

        assert_eq!(
            figures(output).facts,
            EngineFigures::LlamaCpp(LlamaCppFigures {
                extractor_version: EXTRACTOR_VERSION,
                layers_on_gpu: Some(30),
                layer_count: Some(63),
            })
        );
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
