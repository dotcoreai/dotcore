---
name: bump-engines
description: Bump Dotcore's inference engine pins to newer upstream versions as a quick, mergeable smoke-tested candidate, and promote a candidate to default after sampling it. Use when asked to bump, update, upgrade or promote an engine or all engines.
---

# Bump engines

Each engine's `engines/<engine>/AGENTS.md` owns its pin folders, release id convention, update steps and "Validate" checks; read the ones in scope first. The engine's line in `catalog/engine-lines/` owns its roles (default, candidate, pinned, retired); [`catalog/AGENTS.md`](../../../catalog/AGENTS.md) says how its comments read.

Two separate changes per engine:

* A bump adds the release as the line's candidate and smoke-tests it. It merges fast: no hardware suites and no full test run; the heavy qualification waits for the promotion.
* A promotion samples the candidate, then decides by rule: promote, pin or hold. Run it later, when chosen.

Neither creates sizing work: a model either moves to the new default and stays sized there, or stays pinned on the old release and stays sized there. Wrong constants on a new engine are a pin, then a `model-sizing` task.

Run every hardware step, in a bump or a promotion, through the `hardware-runs` skill: one plan for every engine and platform in scope, every host at once.

## Bump

1. Pick each target per artifact, not per upstream release: an artifact can lag its release (a llama.cpp tag without its CUDA image, a ninfer commit its Dockerfile cannot build).

   * List the `CHECK` comments for each engine in scope (`rg -n '(#|//) CHECK\('`, per the root `AGENTS.md` "Code"). When the target release meets a comment's condition (a merged pull request, a fix), do its action in this bump when it needs no hardware sampling, for example dropping a workaround. List the others as pending for the promotion.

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

4. Sweep for the old release id, version and digest; a release kept for a pin stays. Keep measurement-provenance comments in model files. Keep sizing marks and constants as they are, so the promotion measures the new release against the current sizing. The sweep leaves each mark's `engineReleaseId` and `date` alone; they record the release and the date the sizing was measured on. When the adapter changes in step 2, its tests change with it; a bump that changes no flag needs no test edits.

5. Smoke test the candidate on each platform the engine runs on (root `AGENTS.md` "Platform scope"), macOS included, all platforms at once. Default-behaviour changes the flag audit misses are the promotion's to find; this step only proves the candidate runs.
   * Run the image or package checks from the engine's `AGENTS.md` "Validate" (image test, smoke, `ldd`). Its deploys and hardware test suites are the promotion's; the launch below replaces them.
   * Launch one configuration through the candidate: `dotc dev workload launch --engine-release-id <candidate>` (see `--help`), at profile defaults, for the smallest configuration the engine runs on that platform's hardware class. It passes when it reaches Ready and answers two completions.
   * Run `just dev::catalog-check` and the catalog tests (`just backend::test` narrowed to the catalog crate and the catalog contract tests), plus the adapter's tests when step 2 changed a flag. The full `just check` runs once, on the finished stack of changes.

6. Verify every declared parameter bound in the candidate's `catalog/engines/*.yaml` against the new pin, per `catalog/AGENTS.md`: update a changed bound or its comment, and add or drop a maximum when the pin's limits change. The `contextBehavior` answers follow the same rule (step 2).

Outcome: the candidate merges. A smoke failure caused by the candidate holds the bump: report it.

Don't, in a bump:
* run the hardware test suites or telemetry checks;
* sample more rows or re-run anything on the previous release;
* investigate failures in other engines' tests; report them.

## Promote

Run per engine, in its own change, after its bump merged. Qualify the candidate on every platform the engine runs on (root `AGENTS.md` "Platform scope"), macOS included. Flag audits miss default-behaviour changes, which only the hardware tests and real deployments catch.

1. Do the `CHECK` actions the bump listed as pending.

2. Run the hardware tests in the engine's `AGENTS.md` "Validate" on a host of each platform, narrowed to the engine. The suites deploy the line's default and take no release override, so point the default at the candidate in the working copy first; the decision in step 5 keeps or reverts it.

3. Sample, per platform, at most 10 rows. Each row is one profile on a hardware class, its configuration launched once through the candidate with two completions and, for a sized row, a memory record (`model-sizing` step 3): `dotc dev workload launch --engine-release-id <candidate>` (see `--help`). A sized row runs by context at profile defaults; a not-sized row runs full GPU. A feature row turns its feature on with `--set` and keeps the other defaults. Rows sharing a model, binding and class read the same sizing record, so they are one piece of work; sample one of them.

   A row passes when it reaches Ready, answers both completions, shows draft acceptance above 0 where speculative, its engine's log shows no unknown, deprecated or ignored flag from the adapter, and it passes any per-launch check its engine's `AGENTS.md` names (vLLM's logged KV capacity). A by-context row whose engine reports a started context also needs it at least the one it resolved; a lower one is a misbehaving row.

   Pick:

   * on each hardware class, the top recommended entry that runs on this engine, when there is one;
   * one configuration per memory-relevant feature in the line, with the feature on: speculative drafts, vision, decision requests, host cache, each KV cache layout the line's configurations use (full attention, sliding window, recurrent hybrid);
   * every configuration the bump's audit flagged;
   * one configuration per release whose `contextBehavior` changed in the bump;
   * the largest and the smallest model.

4. Check each sized row against the estimate with `dotc dev telemetry check --engine-release-id <candidate>` (see `--help`); without the flag, `check` and `fit` read the release the configuration resolves to. On unified memory it judges total memory use against both estimates (`model-sizing` "Unified memory"). This is the check only, never `model-sizing`'s run at the line. Read each row's headroom, not the exit status: the check fails on any negative headroom, and step 5 decides with a tolerance.

   * Optional, report only: compare a not-sized row's started total with the one its smoke test or the last promotion noted for the same hardware class and free memory before the launch, and report a drop beyond the tolerance. It never pins, holds or promotes: free memory at that instant and the engine's own headroom move it.

5. Decide by rule, with no discretion, for each engine over all its platforms. A row reads low when its headroom is below zero by more than the larger of 5% of its estimate and 500 MiB; less than that is within tolerance. First settle each row:

   * Passes and reads within tolerance, or reads high (that is margin): it moves to the new default.
   * Reads low: re-run it on the release its configuration runs today (`--engine-release-id <that release>`). If it reads no better there, the under-read predates the candidate: it moves to the new default, with a `model-sizing` follow-up (step 6). Don't re-run rows that pass.
   * Reads low on the candidate and within tolerance on today's release, fails to start or misbehaves: it fails on the candidate.

   Then decide:

   * More than a quarter of the engine's rows fail on the candidate: hold. Leave the candidate where it is, promote nothing and report the failing rows.
   * Otherwise promote. The candidate becomes the line's `default`, and a `sameSizing` entry, with the day of this check as its `date`, links it to the old default. Every model sized on the old default stays sized, at its level, on the new one.
   * Pin each configuration that failed on the candidate, with the others of its feature family, on the previous release (`pinnedEngineReleaseId`, under a `CHECK` comment that says what to watch and "unpin once the sample passes on the default"), and list them in the `sameSizing` entry's `except`. The previous release stays in the tree as `pinned`, and the pinned models stay sized on it. Unpin one only after it passes this same sample on the default: a model is sized on the release it runs.

6. Never refit in a bump or a promotion. Report every row with negative headroom, within tolerance or not, and any new memory setting from the bump's audit, and record each as a planned `model-sizing` task, in the project's plan when there is one, else in a ticket the user approves, before reporting the promotion done. `dotc dev sizing list` never shows a fitted row that reads low, so an unrecorded one is lost. Updating a `contextBehavior` answer to the re-read upstream source is not a sizing change.

7. Retire, when promoting leaves the old default with no role.

   * A demoted default that a configuration pins moves to `pinned`. Otherwise delete its release file and pin folder and move its name to the line's `retired` list, so old marks and telemetry records still resolve. Running deployments keep the build they pinned.
   * Then run the checks from the bump's smoke-test step (its last bullet) on the change.

8. Fix any `AGENTS.md` step that proved wrong.

## Standing rules

* Take the fastest safe path and leave memory margin on the table.
