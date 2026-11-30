---
name: bump-engines
description: Bump Dotcore's inference engine pins to newer upstream versions and qualify them on every platform. Use when asked to bump, update or upgrade an engine or all engines.
---

# Bump engines

Each engine's `engines/<engine>/AGENTS.md` owns its pin, release id convention and update steps; read the ones in scope first.

1. Pick each target per artifact, not per upstream release: an artifact can lag its release (a llama.cpp tag without its CUDA image, a ninfer commit its Dockerfile cannot build).

   * List the `CHECK` comments for each engine in scope (`rg -n '(#|//) CHECK\('`, per the root `AGENTS.md` "Code"). When the target release meets a comment's condition (a merged pull request, a fix), do its action in this bump, for example moving models off a pre-release engine. Report the ones still pending.

2. Audit upstream's changes against the flags the adapter emits (`backend/core/src/model/engine/<engine>/plan.rs`). Change a flag only when upstream forces it.

   * Re-read the upstream source behind each field of the release's `contextBehavior` block at the new pin and check each answer still holds. When the behavior changed, update the field, its comment, the tests that drive it and the catalog's total context and host cache descriptions.

3. Bump each engine per its `AGENTS.md`. A new pin is a new release id, and it replaces the old release, except where step 5 pins a configuration to it.

4. Sweep for the old release id, version and digest; a release kept for a pin stays. Keep measurement-provenance comments in model files, and never edit a sizing `evidence` mark: its release id is where the sizing was established. A bump that changes no flag never needs backend test edits; if one does, the test asserts a committed declaration, which is a coupling bug to fix. When upstream forces an adapter change (step 2), its tests change with it.

5. Qualify on every platform the engine runs on (root `AGENTS.md` "Platform scope"), macOS included. Flag audits miss default-behaviour changes, which only the hardware tests and real deployments catch, so this step is required:
   * Run the hardware tests in the engine's `AGENTS.md` "Validate" on a host of each platform.
   * Sample, per platform, at most 10 configurations, each launched once at its profile defaults with two completions. A row passes when it reaches Ready, answers both completions, shows draft acceptance above 0 where speculative, and launches with the argv the adapter produces. Pick:
     * the top recommended entry of each hardware class;
     * one configuration per memory-relevant feature: speculative drafts, vision, decision requests, host cache, each KV layout family;
     * every configuration the audit (step 2) flags;
     * one configuration per release whose `contextBehavior` changed in this bump (step 2);
     * the largest and the smallest model.
   * Check each sized row with the `model-sizing` skill's check against the estimate, and the started context against the resolved total context. A not-sized row is only launched and answered.
   * Decide by rule, with no discretion:
     * Every row reads within tolerance (not low by more than 5% or 500 MiB) and passes: the bump stands.
     * A row reads low, fails to start or misbehaves: pin that configuration and the others of its feature family on the previous release, with a `CHECK` comment, and bump the rest. A pin keeps the previous release's engine file in `catalog/engines/` and leaves that model's configuration on its release id. When the previous release cannot stay in the tree (the shared parameter schema or adapter changed), report the failing rows and do not bump.
     * More than a quarter of the rows fail: do not bump. Report the failing rows.
     * A row reads high: do nothing; that is margin.
   * Never refit, never change a constant and never lower a margin in a bump, whatever the rows show; report what reads low and leave refitting to a `model-sizing` task. Updating a `contextBehavior` answer to the re-read upstream source (step 2) is not a constant change.
   * Standing instruction: take the fastest safe path and leave memory margin on the table.
   * Run remote hosts one at a time, with one remote command per row: an ssh agent that prompts for approval rejects concurrent signing.
   * Check a host's free disk before each new model download. The model cache is shared with other workspaces, so report a nearly full disk to the user instead of pruning it.

6. Re-check every declared parameter bound in the bumped engine's `catalog/engines/*.yaml` against the new pin, per `catalog/AGENTS.md`: update a changed bound or its comment, and add or drop a maximum when the pin's limits change. The `contextBehavior` answers follow the same rule (step 2).

7. Fix any `AGENTS.md` step that proved wrong.
