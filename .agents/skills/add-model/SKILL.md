---
name: add-model
description: Add a new model (or a new quantization tier of one) to the Dotcore master catalog, from finding its facts to a smoke-tested declaration. Use when asked to add, port or import a model from Hugging Face or a link to one.
---

# Add a model

## Context

A model is one YAML file in `catalog/models/`: artifacts (pinned weights), configurations (how an engine runs them, with sizing and hardware support) and profiles (named launch presets). Adding a model is a catalog-only change. The neighbouring model files are the reference: their header comments carry provenance and qualification notes, and their naming shows the conventions. Platform coverage follows the root "Platform scope" rule unless the user names a narrower target; record that scope in the change description.

Sizing is optional. A configuration may merge not sized: its `hardwareSupport` entries name the hardware classes and carry no sizing, only memory minimums from the weights (step 3), and it deploys in full GPU, where the engine sizes itself and the context is its answer. The default path ends at a full GPU smoke test on every engine the model declares. Sizing is a separate, later task owned by the `model-sizing` skill, and a not-sized model is never recommended. Catalog loading and validation live in `backend/catalog/`; `backend/AGENTS.md` says what catalog tests may assert.

## Instructions

1. Gather the facts from the Hugging Face repository, its card and `config.json`; the public HF API serves revisions, file digests and file metadata without credentials. A post or page link may block fetching, so follow it to the repository.
   * Collect what the declaration needs: architecture (dense or mixture of experts), maximum context (confirmed against the weight files' own metadata), license, modalities, sampling, and reasoning and tool-call parser needs.
   * Prefer official quantizations, then reputable third-party ones, and check which weight formats the target hardware and engines can run. Say when a source is new or from an individual uploader.

2. Choose artifacts by what fits the target hardware with some KV cache. Among builds of similar size, prefer the higher-quality quantization method, and leave out tiers that cannot load.
   * Pin every file to a full repository revision and a SHA-256 digest. HF reports digests only for LFS files, so hash the small files yourself; launches verify downloads against them.

3. Write the model file from the closest existing one by engine, weight format and features (vision, MTP, mixture of experts), following `catalog/AGENTS.md`.
   * Declare the model's `license` as `catalog/AGENTS.md` describes.
   * Give every option a `summary` as `catalog/AGENTS.md` describes.
   * Prefer the engine-embedded chat template; add a template artifact only when the smoke test shows the embedded one fails.
   * Leave sizing out of the declaration; hardware support entries list the classes the smoke test covers.
   * Give each hardware support entry `hardwareRequirements` from its smallest binding's weights, rounded up to the next GB: the device minimum is what the engine loads into GPU memory, the system minimum what it keeps in host memory, and on unified memory both count the one pool. Without them a not-sized model reads as fitting every machine and gets proposed where it can't load. Say in a comment that they are weight floors, not estimates; sizing replaces them (`model-sizing` step 9).

4. Do not add a not-sized model to `catalog/recommendations/`. Only when the model is already sized, decide whether it belongs in any hardware class's lists, for each use case, and place it by priority. An entry may set `contextTokensPerRequest`: coding entries carry the largest context per request that starts on an idle machine at the entry's minimum; the catalog test checks every entry fits. Lists stay short and best first; add a memory minimum only where the model fits but leaves too little room for context.

5. Validate the declaration and any list you changed with the catalog tests and the area gates.

6. Smoke-test one tier per engine on the target hardware in full GPU with `dotc dev workload` (remote hardware follows `dev/AGENTS.md`; pass `--full-gpu` to `launch`).
   * Free disk per `dev/AGENTS.md` (host disk) before each download or image load; never stop, switch hosts or ask for a full disk.
   * Set no context per request and no total context; ninfer, oMLX and Basalt then start at their engine release's default context per request. Check a plain chat, a reasoning request and a tool call, and note the context the engine started with.
   * On NVIDIA hosts, record one measurement per launch: set `DOTCORE_TELEMETRY_DIR` to a durable directory, run `dotc dev workload vram` after the first request, and check it reports the telemetry as recorded. It is the model's first sizing point, at no extra hardware time; `model-sizing` says what it counts for. Keep the directory.
   * Note the device's free memory before the launch. Where the model keeps data in host memory (a lookup table, a prompt cache), also note the host's available memory before the launch and after Ready: the record shows neither.
   * A started total equal to the model's maximum context stopped at the maximum, not at memory: say so next to that start.
   * A launch that fails because the engine refuses the free memory is a busy pool: free the hardware and relaunch, don't work around it.
   * A finished launch leaves its handle file behind; give each further launch a fresh handle path.
   * Stop and ask the user if the template, parser or load fails; do not improvise workarounds.

7. Record in the change description the chosen sources and why, tiers left out, and each smoke test with its hardware class, started context, free memory before the launch and any start capped at the maximum. Say the model is not sized, and offer the `model-sizing` skill as the optional next task.
