---
name: bump-engines
description: Bump Dotcore's inference engine pins to newer upstream versions and qualify them on every platform. Use when asked to bump, update or upgrade an engine or all engines.
---

# Bump engines

Each engine's `engines/<engine>/AGENTS.md` owns its pin folders, release id convention and update steps; read the ones in scope first. The engine's line in `catalog/engine-lines/` owns its roles (default, candidate, pinned, retired); [`catalog/AGENTS.md`](../../../catalog/AGENTS.md) says how its comments read.

A bump adds the release as the line's candidate, samples it, then decides by rule: promote, pin or hold. A bump creates no sizing work: a model either moves to the new default and stays sized there, or stays pinned on the old release and stays sized there. Wrong constants on a new engine are a pin, then a `model-sizing` task.

1. Pick each target per artifact, not per upstream release: an artifact can lag its release (a llama.cpp tag without its CUDA image, a ninfer commit its Dockerfile cannot build).

   * List the `CHECK` comments for each engine in scope (`rg -n '(#|//) CHECK\('`, per the root `AGENTS.md` "Code"). When the target release meets a comment's condition (a merged pull request, a fix), do its action in this bump, for example moving models off a pre-release engine. Report the ones still pending.

2. Audit upstream's changes against the flags the adapter emits (`backend/core/src/model/engine/<engine>/plan.rs`). Change a flag when upstream forces it, or when the release adds a capability the parity rule in [`engines/AGENTS.md`](../../../engines/AGENTS.md) asks for.

   * Re-read the upstream source behind each field of the release's `contextBehavior` block at the new pin and check each answer still holds. When the behavior changed, update the field, its comment, the tests that drive it and the catalog's total context and host cache descriptions.

3. Add the release as the candidate. Bump each engine per its `AGENTS.md`: a new release file, its pin folder, and `candidate` on the line. Nobody runs a candidate by default; the developer tool's release override selects it.

   * Set the release's `releasedOn` by the rule in `catalog/AGENTS.md`, looked up on the upstream repository.

   * Check the schema change against this table. When a new release needs a new line, stop and report; never edit every model's `engineLineId` in a bump.

     | Schema change in the release | Cost |
     |---|---|
     | Bound, default, description, group | None for models whose values stay in bounds |
     | New parameter with a release default | None for models |
     | New required parameter without a default | Give it a release default whenever the engine has one; else the affected profiles need a default |
     | Removed parameter that profiles or sizing use | Edit those model files to be valid on both releases |
     | A parameter changes type, unit or meaning, or the adapter can't serve both releases | A new line. Stop and report |

4. Sweep for the old release id, version and digest; a release kept for a pin stays. Keep measurement-provenance comments in model files. Plan sizing as a separate step after the bump, not inside it: keep sizing marks and constants as they are, so qualification measures the new release against the current sizing. The sweep leaves each mark's `engineReleaseId` and `date` alone; they record the release and the date the sizing was measured on. When the adapter changes in step 2, its tests change with it; a bump that changes no flag needs no test edits.

5. Qualify the candidate on every platform the engine runs on (root `AGENTS.md` "Platform scope"), macOS included. Flag audits miss default-behaviour changes, which only the hardware tests and real deployments catch, so this step is required:
   * Run the hardware tests in the engine's `AGENTS.md` "Validate" on a host of each platform.
   * Sample, per platform, at most 10 rows. Each row is one profile on a hardware class, its configuration launched once through the candidate with two completions: `dotc dev workload launch --engine-release-id <candidate>` (see `--help`). A sized row runs by context at profile defaults; a not-sized row runs full GPU. A row passes when it reaches Ready, answers both completions, shows draft acceptance above 0 where speculative, and launches with the argv the adapter produces. Rows sharing a model, binding and class read the same sizing record, so they are one piece of work; sample one of them. Pick:
     * the top recommended entry of each hardware class;
     * one configuration per memory-relevant feature in the line: speculative drafts, vision, decision requests, host cache, each KV layout family;
     * every configuration the audit (step 2) flags;
     * one configuration per release whose `contextBehavior` changed in this bump (step 2);
     * the largest and the smallest model.
   * Check each sized row against the estimate with `dotc dev telemetry check --engine-release-id <candidate>` (see `--help`) and the `model-sizing` skill's check, and the started context against the resolved total context. Without the flag, `check` and `fit` read the release the configuration resolves to.
   * Optional, report only: compare a not-sized row's started total with the one its smoke test or the last bump noted for the same hardware class and free memory before the launch, and report a drop beyond the tolerance. It never pins, holds or promotes: free memory at that instant and the engine's own headroom move it.
   * Decide by rule, with no discretion:
     * Every row reads within tolerance (not low by more than 5% or 500 MiB) and passes: promote. The candidate becomes the line's `default`, and a `sameSizing` entry, with the day of this check as its `date`, links it to the old default. Every model sized on the old default stays sized, at its level, on the new one.
     * A row reads low, fails to start or misbehaves: pin that configuration and the others of its feature family on the previous release (`pinnedEngineReleaseId`, under a `CHECK` comment that says what to watch and "unpin once the sample passes on the default"), list them in the `sameSizing` entry's `except`, and promote the rest. The previous release stays in the tree as `pinned`, and the pinned models stay sized on it. Unpin one only after it passes this same sample on the default: a model is sized on the release it runs.
     * More than a quarter of the rows fail: hold. Leave the candidate where it is, promote nothing and report the failing rows.
     * A row reads high: do nothing; that is margin.
   * Don't refit during the bump. Report the rows that read low and any new memory setting from step 2, and propose the `model-sizing` task that follows the bump. Updating a `contextBehavior` answer to the re-read upstream source (step 2) is not a sizing change.
   * Standing instruction: take the fastest safe path and leave memory margin on the table.
   * Run remote hosts one at a time, with one remote command per row: an ssh agent that prompts for approval rejects concurrent signing.
   * Check a host's free disk before each new model download, and free model cache space as `dev/AGENTS.md` (real hardware memory) says.

6. Verify every declared parameter bound in the candidate's `catalog/engines/*.yaml` against the new pin, per `catalog/AGENTS.md`: update a changed bound or its comment, and add or drop a maximum when the pin's limits change. The `contextBehavior` answers follow the same rule (step 2).

7. Retire, when promoting leaves the old default with no role.
   * A demoted default that a configuration pins moves to `pinned`. Otherwise delete its release file and pin folder and move its name to the line's `retired` list, so old marks and telemetry records still resolve. Running deployments keep the build they pinned.

8. Fix any `AGENTS.md` step that proved wrong.
