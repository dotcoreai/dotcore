# Engines

The inference engines Dotcore runs models with. Each model in the catalog lists the engines it can
use, and you pick one when you deploy it.

| Engine                  | Runs on                                                          | Good to know                                       |
| ----------------------- | ---------------------------------------------------------------- | -------------------------------------------------- |
| [llama.cpp](llama-cpp/) | NVIDIA GPUs on Linux, Apple Silicon Macs                         | Runs on every supported Mac                        |
| [oMLX](omlx/)           | Apple Silicon Macs on macOS 26 or newer                          | Manages its own memory; chat models only           |
| [vLLM](vllm/)           | NVIDIA GPUs on Linux                                             | Shares prompt prefixes between requests            |
| [ninfer](ninfer/)       | RTX 5090, RTX PRO 6000 on x86_64 Linux                           | Shares prompt prefixes; first deployment builds it |
| [Strata](strata/)       | NVIDIA GPUs on x86_64 Linux                                      | Splits large models between GPU and host memory    |
| [Basalt](basalt/)       | RTX 50 series, RTX PRO 6000 on x86_64 Linux; GB10 on arm64 Linux | Blackwell only; keep model files on a fast disk    |

On Linux, every engine needs an NVIDIA GPU with driver 580 or newer. A machine downloads an engine
the first time a model uses it, unless the engine's page says otherwise.

## Shared settings

Every engine takes the same three settings, which you pick when you deploy a model:

* **Total context** (`total-context`): tokens of context the engine allocates at start for its
  requests. When you leave it empty, it holds every parallel request's full context per request.
* **Context per request** (`context-per-request`): the most tokens one request may use. When you
  leave it empty, it is the engine's default, or the most one request can take from the total
  context you set.
* **Parallel requests** (`parallel-requests`): how many requests the engine serves at once. More
  wait in a queue.

Each engine release declares how its engine uses total context, and Dotcore tells you what that
means for your values when you deploy:

* A larger total context keeps prompt prefixes or goes unused, depending on the engine.
* A smaller one is overcommitted: not every request fits at once. Requests then fail, are
  recomputed or swap to host memory, depending on the engine and its host memory settings.

Memory estimates assume requests share no prompt prefix. Engines that share prefixes (vLLM, ninfer)
can fit more than the estimate.

Maintaining the engines: [`AGENTS.md`](AGENTS.md).
