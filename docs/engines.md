# Engines

An engine is the program that runs a model. Each model in the catalog lists the engines it can run on, and you pick one when you deploy it, in the console or with `dotc model deploy`.

| Engine                 | Best for                                                                | Runs on                                                          |
| ---------------------- | ----------------------------------------------------------------------- | ---------------------------------------------------------------- |
| [llama.cpp](#llamacpp) | Most models, on NVIDIA GPUs and Macs alike                              | NVIDIA GPUs on Linux, Apple Silicon Macs                         |
| [oMLX](#omlx)          | Chat models running natively on a Mac                                   | Apple Silicon Macs on macOS 26 or newer                          |
| [vLLM](#vllm)          | Many requests at once                                                   | NVIDIA GPUs on x86_64 and arm64 Linux                            |
| [ninfer](#ninfer)      | Speed, tuned for the RTX 5090 and RTX PRO 6000                          | RTX 5090, RTX PRO 6000 on x86_64 Linux                           |
| [Strata](#strata)      | Large mixture-of-experts models and supported GGUF models              | NVIDIA GPUs on x86_64 Linux, GB10 on arm64 Linux                 |
| [Basalt](#basalt)      | Models packed for Blackwell GPUs                                       | RTX 50 series, RTX PRO 6000 on x86_64 Linux, GB10 on arm64 Linux |

## Memory modes

The memory mode decides how much memory a model deployment takes. You pick it when you deploy.

| Mode                   | You set                                            | What happens                                                                   | Pick it when                                                            |
| ---------------------- | -------------------------------------------------- | ------------------------------------------------------------------------------ | ----------------------------------------------------------------------- |
| By context             | Context per request and parallel requests          | The engine gets exactly that, and Dotcore estimates the memory it needs        | You know the context you need, or the GPU is shared with other models   |
| Full GPU               | Parallel requests, and optionally context per request | The engine sizes itself to the GPU memory that is free, and holds all of it while it runs | The model has the machine to itself, or by context isn't available for it |
| Memory budget (coming) | How much GPU memory the model may use              | The engine fits itself in that amount                                          | You want to share a GPU without working out the context                 |

Which modes each engine supports:

| Engine    | By context        | Full GPU | Memory budget | Note                                                                           |
| --------- | ----------------- | -------- | ------------- | ------------------------------------------------------------------------------ |
| llama.cpp | Yes               | Yes      | No            | In full GPU, context per request isn't a limit; use by context to cap requests |
| oMLX      | Yes               | Yes      | No            |                                                                                |
| vLLM      | Yes               | Yes      | No            | Fits more than the estimate when requests start with the same prompt           |
| ninfer    | Yes               | Yes      | No            | Fits more than the estimate when requests start with the same prompt           |
| Strata    | Yes               | Yes      | No            | Each parallel request holds its full context, so each one adds memory          |
| Basalt    | Yes               | Yes      | No            |                                                                                |

## llama.cpp

Upstream: [llama.cpp](https://github.com/ggml-org/llama.cpp).

- On a Mac, it runs directly on the GPU, outside Docker.

## oMLX

Upstream: [oMLX](https://github.com/jundot/omlx).

- It runs directly on the GPU, outside Docker.
- It manages its own memory and can use a bit more than the estimate. It stays under a ceiling Dotcore sets and refuses prompts that would cross it.

## vLLM

Upstream: [vLLM](https://github.com/vllm-project/vllm).

## ninfer

Upstream: [ninfer](https://github.com/Neroued/ninfer).

- The first deployment may build the engine on the machine, which takes 3 to 9 minutes.
- The RTX PRO 6000 uses the same chip as the RTX 5090 but hasn't been tested on a real card yet.

## Strata

Upstream: [Strata](https://github.com/Niko1221/Strata).

- It keeps the most used experts on the GPU and the rest in host memory, or on disk for models that support it. **Advanced** settings change the split; a smaller host memory share saves memory but makes long prompts and replies slower.
- Inkling models place their experts themselves: the GPU takes as many as fit.
- Muse Glimmer 1.5 30B uses the context per request you set, or the engine default if you leave it blank. Full GPU does not raise that limit to fill available memory.
- Inkling models keep a conversation cache on disk, up to 8 GB per deployment, so a returning conversation skips reprocessing its prompt.
- On a GPU with its own memory, the **KV resident tokens** advanced setting keeps the context in host memory and only that many tokens of it on the GPU. It frees GPU memory at long context but uses host memory for every request's full context. To give the freed memory to experts, also raise their GPU share.
- It has no API key: anything that can reach its port can use the model.

## Basalt

Upstream: [Basalt](https://github.com/jesdga95/basalt), a fork of Strata.

- It runs only models packed for it, such as Qwen4 and Muse Glimmer 1.5 30B.
- NVIDIA driver 615 before 615.71.09 makes replies loop; use another version.
- It reads the model pack from disk as it runs, so keep model files on a fast local disk.
- On a GPU with its own memory, the **KV resident tokens** advanced setting keeps the context in host memory and only that many tokens of it on the GPU. It frees GPU memory at long context but uses host memory for every request's full context. It works only when the memory mode is by context.

---

Next: [Scheduling](scheduling.md).
