# Strata engine

[Strata](https://github.com/Niko1221/Strata), for large mixture-of-experts models on NVIDIA GPUs,
splitting the model between GPU memory, host memory and disk.

## Good to know

* An NVIDIA GPU and driver 580 or newer.
* Strata keeps the most used parts of the model (its experts) on the GPU. On a dedicated GPU, models
  that support it keep the next ones in host memory and read the rest from disk; other models keep
  everything else in host memory. Advanced deployment settings change how much goes where, and the
  defaults come from each model's sizing.
* A smaller host memory share saves memory but makes long prompts and decoding slower.
* Inkling models place their experts themselves: the GPU takes as many as fit, and the rest stay
  in host memory.
* The machine downloads the engine the first time a model uses it.
* Strata runs without an API key: anything that can reach its port can use the model.

Maintaining it: [`AGENTS.md`](AGENTS.md).
