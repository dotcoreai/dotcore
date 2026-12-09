# Engines

Dotcore runs models with the inference engines below. This folder holds how each one is built and
packaged for Dotcore.

**Using an engine?** The [engines guide](../docs/engines.md) says what each one is good at, where it
runs and which memory modes it supports.

| Engine    | Folder                     | In the guide                                 |
| --------- | -------------------------- | -------------------------------------------- |
| llama.cpp | [`llama-cpp/`](llama-cpp/) | [llama.cpp](../docs/engines.md#llamacpp)     |
| oMLX      | [`omlx/`](omlx/)           | [oMLX](../docs/engines.md#omlx)              |
| vLLM      | [`vllm/`](vllm/)           | [vLLM](../docs/engines.md#vllm)              |
| ninfer    | [`ninfer/`](ninfer/)       | [ninfer](../docs/engines.md#ninfer)          |
| Strata    | [`strata/`](strata/)       | [Strata](../docs/engines.md#strata)          |
| Basalt    | [`basalt/`](basalt/)       | [Basalt](../docs/engines.md#basalt)          |

**Working on an engine?** Each folder's `AGENTS.md` has its update and test steps, and
[`AGENTS.md`](AGENTS.md) here covers all of them. Engine releases and their settings are declared in
[`catalog/engines/`](../catalog/engines).
