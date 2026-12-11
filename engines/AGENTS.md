# Engine agentic instructions

An engine has three parts: its folder here (image or package, plus an `AGENTS.md` with update and
validate steps), its releases in [`catalog/engines/`](../catalog/engines), which declare its
parameters and context behavior, and its adapter in `backend/core/src/model/engine/<engine>/`,
which turns the shared parameters into engine flags and rejects configurations the engine can't
run.

## Where things live

- Image and package rules: [`apps/AGENTS.md`](../apps/AGENTS.md). Engine bumps: the `bump-engines`
  skill.
- Shared parameter ids and their shape: `backend/catalog/src/shared_parameters.rs`.
- Defaults, minimums, maximums, groups and the descriptions people see: each release's parameters
  in `catalog/engines/*.yaml`, declared per [`catalog/AGENTS.md`](../catalog/AGENTS.md).
- How the engine uses total context (pool layout, a total above the derived total, a full pool,
  its host cache): the release's `contextBehavior` block. Resolution, launch checks and capacity
  derive from it; the adapter never re-implements it.
- Flag mapping and pool sizing in bytes: the adapter's `plan.rs`. Payload validation and engine
  limits the block can't express: its `declaration.rs`.
- Release parameters a configuration can't use: excluded in the model YAML; the adapter's
  `declaration.rs` says which ones an engine path requires.

## Rules

- Read the adapter before reasoning about how a parameter reaches an engine or why a configuration
  is rejected. Don't infer flags or limits from upstream docs; the adapter decides what the engine
  receives.
- Don't copy flags, defaults or limits into docs or comments: point to the adapter or the YAML.
- Before claiming how an engine shares, evicts or queues its KV cache, read its upstream source at
  the pinned version, and declare it in the release's `contextBehavior`
  ([`catalog/AGENTS.md`](../catalog/AGENTS.md) says how its comments read). Memory estimates assume requests share no prompt
  prefix.
- Keep engines at parity. When adding an engine or a release, compare what upstream offers with
  what Dotcore drives on the other engines: the `EngineDefinition` hooks, `contextBehavior` (host
  cache, when full), model options (vision, speculative decoding, KV precision), request kinds,
  startup facts and refusals, and the started context reported. Wire each capability upstream
  supports the way the other engines do, rather than leaving upstream's default. Mark one you leave
  out in the adapter: `CHECK` when it waits on upstream, `TODO` otherwise. A new memory setting also
  needs its estimate (`model-sizing` skill).
- Make every engine integration one of: the engine is the workload's main process, the service
  exits with its engine (read upstream to confirm), or its readiness probe reports stopped (see
  `EngineReadinessProbe`). Otherwise an engine that dies behind a running service shows as loading
  forever.
- Before an engine bump, list the `CHECK` comments for that engine (root
  [`AGENTS.md`](../AGENTS.md), "Code"): if the new upstream release meets one's condition, do its
  action as part of the bump.
- After an engine bump, check the adapter's flags, the release's `contextBehavior` and the catalog
  descriptions against the new upstream behavior; upstream can change a default without touching a
  flag.
- When a shared parameter's meaning changes, update the glossary in the root
  [`AGENTS.md`](../AGENTS.md) and the catalog descriptions in the same change.
- When a change makes something in [`docs/engines.md`](../docs/engines.md) false (an engine, a
  memory mode, a limit users notice), rewrite it in the same change. Its rules are in
  [`apps/AGENTS.md`](../apps/AGENTS.md), "Folder docs".
