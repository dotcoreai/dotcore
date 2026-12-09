# Engines and memory

An engine is the program that runs a model. Each model in the catalog lists the engines it can run on, and you pick one, and how its memory is decided, when you deploy it: in the console, or with `dotc model deploy`.

## Pick an engine

| Engine                  | Runs on                                                          | Good to know                                       |
| ----------------------- | ---------------------------------------------------------------- | -------------------------------------------------- |
| [llama.cpp](#llamacpp)  | NVIDIA GPUs on Linux, Apple Silicon Macs                         | Runs on every supported Mac                        |
| [oMLX](#omlx)           | Apple Silicon Macs on macOS 26 or newer                          | Manages its own memory; chat models only           |
| [vLLM](#vllm)           | NVIDIA GPUs on Linux                                             | Shares prompt prefixes between requests            |
| [ninfer](#ninfer)       | RTX 5090, RTX PRO 6000 on x86_64 Linux                           | Shares prompt prefixes; first deployment builds it |
| [Strata](#strata)       | NVIDIA GPUs on x86_64 Linux                                      | Splits large models between GPU and host memory    |
| [Basalt](#basalt)       | RTX 50 series, RTX PRO 6000 on x86_64 Linux; GB10 on arm64 Linux | Blackwell only; keep model files on a fast disk    |

On Linux, every engine needs an NVIDIA GPU with driver 580 or newer. A machine downloads an engine the first time a model uses it, unless its section below says otherwise.

## Choose a memory mode

The deploy screen offers two memory modes, and says why when one isn't available on the machine.

- **By context** fits when you know the context you need. You set the context per request and the parallel requests, and Dotcore estimates the memory from the model's sizing. Pick it to share a GPU with other deployments, or to put a hard limit on each request.
- **Full GPU** fits when the model has the machine to itself, or when the model isn't sized for that machine. The engine sizes itself to the GPU memory free when you deploy, and the deployment claims all of it while it runs, so the machine shows no free memory for other deployments.

Some engines change the choice:

- On llama.cpp in full GPU, the context per request you set isn't a limit: any request can grow past it. To limit each request, use by context.
- On llama.cpp in full GPU, parallel requests share one pool of at most the model's maximum context, so with several of them, not every request can reach that maximum at once.

Memory estimates assume requests share no prompt prefix. Engines that share prefixes, vLLM and ninfer, can fit more than the estimate.

A third mode is coming: you set how much GPU memory a deployment may use, and it fits itself in that.

## Engine notes

### llama.cpp

[llama.cpp](https://github.com/ggml-org/llama.cpp), for NVIDIA GPUs on Linux and Apple Silicon Macs.

- On a Mac, models run directly on the GPU, outside Docker.
- Some models stay on an older release, such as Clef Flash on v1.0.0: newer releases need far more memory for it at its usual contexts.

### oMLX

[oMLX](https://github.com/jundot/omlx), an MLX-based engine for Apple Silicon Macs. Chat models only.

- It needs macOS 26 or newer on an Apple Silicon Mac. Models run directly on the GPU, outside Docker.
- It manages its own memory, so it can use more than the estimate. Dotcore gives it a memory ceiling it respects, and it refuses prompts that would cross it.

### vLLM

[vLLM](https://github.com/vllm-project/vllm), for NVIDIA GPUs on Linux.

- Linux only, x86_64 and arm64.
- Looped-architecture models such as Inkling-2-Mini run an upstream nightly build until a stable release runs them; every other model runs the stable release.

### ninfer

[ninfer](https://github.com/Neroued/ninfer), for the RTX 5090 and the RTX PRO 6000 Blackwell.

- RTX 5090 or RTX PRO 6000 Blackwell on x86_64 Linux only. Both use the same chip; the RTX PRO 6000 has not run ninfer on a real card yet.
- The first deployment may build the engine on the machine, which takes about 3 to 9 minutes.

### Strata

[Strata](https://github.com/Niko1221/Strata), for large mixture-of-experts models on NVIDIA GPUs, splitting the model between GPU memory, host memory and disk.

- Strata keeps the most used parts of the model (its experts) on the GPU. On a dedicated GPU, models that support it keep the next ones in host memory and read the rest from disk; other models keep everything else in host memory. Advanced deployment settings change how much goes where, and the defaults come from each model's sizing.
- A smaller host memory share saves memory but makes long prompts and decoding slower.
- Inkling models place their experts themselves: the GPU takes as many as fit, and the rest stay in host memory.
- Strata runs without an API key: anything that can reach its port can use the model.

### Basalt

[Basalt](https://github.com/jesdga95/basalt), for Qwen4 and other models packed for it, on NVIDIA Blackwell GPUs.

- Blackwell GPUs only: RTX 50 series and RTX PRO 6000 on x86_64 Linux, GB10 on arm64 Linux.
- NVIDIA driver 580 or newer. Driver 615 before 615.71.09 makes replies loop; use a different version.
- Models come as packs, and Basalt reads the pack's n-gram table from disk as it runs. Keep model files on a fast local disk.
