# llama.cpp engine

[llama.cpp](https://github.com/ggml-org/llama.cpp), for NVIDIA GPUs on Linux and Apple Silicon
Macs.

## Good to know

* On a Mac, models run directly on the GPU, outside Docker.
* Some models stay on an older release, such as Clef Flash on v1.0.0: newer releases need far more
  memory for it at its usual contexts.

Maintaining it: [`AGENTS.md`](AGENTS.md).
