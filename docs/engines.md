# Engines

Choose an engine when you deploy a model in the console or with `dotc model deploy`.

| Engine                 | Best for                                                                | Runs on                                                          |
| ---------------------- | ----------------------------------------------------------------------- | ---------------------------------------------------------------- |
| [llama.cpp](#llamacpp) | Most models, on NVIDIA GPUs and Macs alike                              | NVIDIA GPUs on Linux, Apple Silicon Macs                         |
| [oMLX](#omlx)          | Chat models running natively on a Mac                                   | Apple Silicon Macs on macOS 26 or newer                          |
| [vLLM](#vllm)          | Many requests at once                                                   | NVIDIA GPUs on x86_64 and arm64 Linux                            |
| [ninfer](#ninfer)      | Speed, tuned for the RTX 5090 and RTX PRO 6000                          | RTX 5090, RTX PRO 6000 on x86_64 Linux                           |
| [Strata](#strata)      | Large mixture-of-experts models and supported GGUF models              | NVIDIA GPUs on x86_64 Linux, GB10 on arm64 Linux                 |
| [Basalt](#basalt)      | Models packed for Blackwell GPUs                                       | RTX 50 series, RTX PRO 6000 on x86_64 Linux, GB10 on arm64 Linux |

## Memory modes

All engines support **By context** and **Full GPU**. The choices available depend on the model and machine.

| Mode | How it works | Pick it when |
| --- | --- | --- |
| By context | Context per request and parallel requests. Dotcore estimates the memory needed. | You know the context you need or share the GPU with other models. |
| Full GPU | Parallel requests and, optionally, context per request. The engine takes all available GPU memory while it runs. | The model has the GPU to itself or **By context** isn't available. |

- **llama.cpp:** To cap context per request, use **By context**. In **Full GPU**, the setting is a minimum.
- **vLLM and ninfer:** Requests that start with the same prompt can fit in less memory than estimated.
- **Strata:** Each parallel request needs memory for its full context.
- **Strata and Basalt:** On a dedicated GPU, use **KV resident tokens** under **Advanced** to keep only part of the context on the GPU. This saves GPU memory at long contexts but requires host memory for each request's full context. Basalt supports this only in **By context** mode.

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

- For models that use experts, Strata keeps the most used experts on the GPU and the rest in host memory or on disk. Where available, **Advanced** settings let you adjust the split. Using less host memory can slow down long prompts and replies.
- To give experts the memory freed by **KV resident tokens**, raise their GPU share.
- It has no API key: anything that can reach its port can use the model.

## Basalt

Upstream: [Basalt](https://github.com/jesdga95/basalt), a fork of Strata.

- NemoChonk Nano defaults to **Full GPU** on GB10. Parallel requests share context memory. Long requests may wait, slow down or fail. Lower **Parallel requests** to reduce contention.
- NVIDIA driver 615 before 615.71.09 makes replies loop; use another version.
- It reads the model pack from disk as it runs, so keep model files on a fast local disk.

---

Next: [Scheduling](scheduling.md).
