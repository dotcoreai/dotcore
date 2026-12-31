---
name: bump-engines
description: Add an inference engine, bump an existing release to a smoke-tested candidate, or qualify and promote it separately.
---

# Engine changes

Each engine's `engines/<engine>/AGENTS.md` owns its pin folders, release id convention, update steps and "Validate" checks; read the ones in scope first. The engine's line in `catalog/engine-lines/` owns its roles (default, candidate, pinned, retired); [`catalog/AGENTS.md`](../../../catalog/AGENTS.md) says how its comments read.

Use `hardware-runs` for all hardware work. A candidate proves it runs. A separate promotion proves it can replace the default. Neither is a sizing campaign.

Report [telemetry failures](../../../AGENTS.md#telemetry-failures) separately from the engine verdict, including when you needed logs to explain a failed start.

## New engine

Follow [engine integration rules](../../../engines/AGENTS.md) for the adapter, lifecycle, parity and catalog, and [image rules](../../../apps/AGENTS.md) for packaging. Test launch plans, bounds, unsupported combinations and failure handling without hardware first. Validate packages, then use a small representative model on each supported platform. Cover declared request kinds, context behavior, readiness and shutdown. Reuse suite evidence for capabilities it exercises. Add a launch only for a distinct unproven path.

## Issues for bump and promotion PRs

For each engine, search open Dotcore issues by `engine-bump` label and separately by engine name. Read the matching threads. In the handoff and PR description, list each issue this PR fully resolves with `Closes #123`, one per line. If none qualify, say so. Report a failed search rather than claiming there are no matches.

Link partial work with `Refs #123` and say what remains. A candidate bump doesn't close an issue asking to change the default. Leave that for the promotion PR.

Once the PR is open, keep one progress comment per PR on the existing tracking issue. Link the PR and update that comment in place as validation results, blockers or remaining promotion work change. Preserve the original assessment and human contributions. Don't open a duplicate issue. If you lack approval to post, include the proposed update in the handoff.

## Bump

1. Pick each target per artifact, not per upstream release: an artifact can lag its release (a llama.cpp tag without its CUDA image, a ninfer commit its Dockerfile cannot build).

   * List the `CHECK` comments for each engine in scope (`rg -n '(#|//) CHECK\('`, per the root `AGENTS.md` "Code"). When the target release meets a comment's condition (a merged pull request, a fix), do its action in this bump when it needs no hardware sampling, for example dropping a workaround. List the others as pending for the promotion.

2. Audit upstream's changes against the flags the adapter emits (`backend/core/src/model/engine/<engine>/plan.rs`). Change a flag when upstream forces it, or when the release adds a capability the parity rule in [`engines/AGENTS.md`](../../../engines/AGENTS.md) asks for.

   * Re-read the upstream source behind each field of the release's `contextBehavior` block at the new pin and check each answer still holds. When the behavior changed, update the field, its comment, the tests that drive it and the catalog's total context and host cache descriptions.

3. Add the release as the candidate. Bump each engine per its `AGENTS.md`: a new release file, its pin folder, and `candidate` on the line. Nobody runs a candidate by default; the developer tool's release override selects it.

   * Set `releasedOn` from upstream. Verify each parameter bound at the new pin and correct the limit or its comment per `catalog/AGENTS.md`.
   * Give new required parameters a release default when upstream has one, otherwise set affected profile defaults. When removing a parameter, keep profiles and sizing valid on both releases. If its type, unit or meaning changes, or one adapter can't serve both releases, stop for a new line. Don't rewrite every model's `engineLineId`.
4. Sweep for the old release id, version and digest; a release kept for a pin stays. Keep measurement-provenance comments in model files. Keep sizing marks and constants as they are, so the promotion measures the new release against the current sizing. The sweep leaves each mark's `engineReleaseId` and `date` alone; they record the release and the date the sizing was measured on. When the adapter changes in step 2, its tests change with it; a bump that changes no flag needs no test edits.

5. Smoke-test each supported platform in parallel, including macOS where applicable.
   * Run the image or package checks from the engine's `AGENTS.md` "Validate" (image test, smoke, `ldd`). Its deploys and hardware test suites are the promotion's; the launch below replaces them.
   * Use **One launch** in `hardware-runs` for the smallest supported configuration at profile defaults. Add `--engine-release-id <candidate>` and verify the recorded release before counting a result. Reuse an equivalent launch from the engine's checks. Require Ready and two short completions.
   * Run `just dev::catalog-check` and `just backend::test -E 'package(dotcore-catalog) | test(catalog_contracts::)'`, plus the adapter's tests when step 2 changed a flag. The full `just check` runs once, on the finished stack of changes.

Never sample a deprecated model on hardware. When adding the candidate fails catalog validation for one, pin its configurations on the current default as [`catalog/AGENTS.md`](../../../catalog/AGENTS.md) says, instead of fixing it.

End the bump at smoke and keep its controlled records. Hold a failed candidate. Leave suites, deployments and flagged feature checks for promotion. No baseline launches or refits in the bump.

## Promote

When promotion is in scope, start once the candidate passes the bump checks. Work per engine in a separate change on the tested candidate revision. If the bump hasn't merged, stack the promotion on it. The question is whether the candidate can safely replace the default, not how to refit each model.

### Sample the candidate

1. Record today's default and any model pins before changing the line. Review pending `CHECK` actions. Identify affected configurations from the audit: changed context behavior, KV layout, host cache, vision, drafts or request kinds. These are reasons to target a check, not a list to run every time.
2. Sample one recommended configuration per hardware class (otherwise the smallest representative). Use profile defaults by context for sized models, full GPU otherwise. Send two short completions. Record peak memory and include the `stream` preset for decode speed. Request duration includes prompt processing. Count a suite launch only for evidence it actually captures at matching settings. Exercise changed context behavior and features flagged by the audit only where not covered.
   * When the audit flags a changed vision path, repeat the [vision checks](../../../catalog/AGENTS.md#vision) on the candidate. Confirm the declared count still works and report any room to raise it separately from promotion.
   * Find samples with `dotc --yaml dev sizing list --all --engine-line <engine> --hardware-class <class>`. Check the actual `hardwareClassId`, `recommendedIn` for the target class and `bindingId` (the profile default). The Inkling example below illustrates the selector, not a recommendation.
   * Follow `hardware-runs` **One launch**. Add `--engine-release-id <candidate>` and, for a non-default binding, `--model-artifact-binding-id <binding>`. Use `--full-gpu` only for the not-sized case. For a feature check, change just that setting with `--set`. Profiles sharing the same configuration, binding, class and launch values need one record.
   * A row passes when it reaches Ready, answers both completions, shows draft acceptance above 0 where speculative, its engine accepts and honors the adapter's flags, and it passes any per-launch check its engine's `AGENTS.md` names (vLLM's logged KV capacity). A deprecation notice alone isn't a failure. Check for unknown or ignored flags and changed behavior. A by-context row whose engine reports a started context also needs it at least the one it resolved; a lower one is a misbehaving row.
   * A row whose engine refuses to start in its own output records the failed start, with the typed reason, when its workload is torn down: report that reason with the row. Any other exit is not recorded, and teardown says why; read the engine log for it.
3. Compare with the release the configuration runs today. Reuse records with matching model, binding, class, launch settings, load and comparable free memory. Run that release only for missing or inconclusive evidence. Full GPU totals depend on free memory and are advisory. If a baseline launch is necessary, name the original release explicitly. Compare at equivalent load on the same host. Never run a known unsafe baseline.
4. For sized samples, use the [record selector](../model-sizing/SKILL.md#1-find-usable-records) with `dotc dev telemetry check` and `--engine-release-id <candidate>`. For example, for Inkling 2 Mini's `strata-sq-10` profile on GB10, select `--model-id inkling-2-mini --configuration-id strata-nvidia-gb10 --hardware-class-id nvidia-gb10 --binding-id sq-10`. Match the candidate record IDs to `payload.check.points`. Read headroom even on failure. If a record is skipped, inspect why rather than repeating the launch.
   * Compare each pool (combined total on unified memory). Investigate new shortfalls, peak growth above the larger of 5% or 500 MiB, or decode speed down over 25%. Vary one suspected cause at a time. Stop once the affected family is clear.
   * Never refit in a bump or a promotion. Report every row with negative headroom, within tolerance or not, and any new memory setting from the bump's audit, and record each as a planned `model-sizing` task, in the project's plan when there is one, else in a ticket the user approves, before reporting the promotion done. `dotc dev sizing list` never shows a fitted row that reads low, so an unrecorded one is lost. Updating a `contextBehavior` answer to the re-read upstream source is not a sizing change.

### Switch the default before the suites

A launch override selects one process. **The hardware suites load the catalog default.** A passing suite on the old release proves nothing about the candidate.

1. Finish the sample round. In `catalog/engine-lines/<engine>.yaml`, temporarily **swap** the values of `default` and `candidate`. Keep both releases, existing pins and sizing history. Don't put the old default in `pinned` without a model pin. Check the working catalog with `just dev::catalog-check`.
2. Run the engine's required promotion suites once per supported platform in parallel from that same working copy. Remote `run` syncs the change. For example, on Strata's GB10 host:
   `just dev::remote::run <host> backend::test-gb10 --success-output immediate strata`.
3. Verify the intended tests actually ran and passed. Reject skips, including `skipped:` in successful output. Check the synced default (`just dev::remote::exec <host> cat catalog/engine-lines/strata.yaml` for Strata) and the tested configurations' pins against the **original candidate ID**. Match any release printed by the suite too. Strata's tests don't print a release summary. Don't count tests on another release.

### Decide and finish

* Hold on failed required suites, unexplained regressions, unsafe memory use or insufficient evidence. An old estimation error is not a candidate regression.
* On a hold, swap the two values back. Otherwise promote if every configuration moving to the new default is safe and failures are isolated to families that can remain on a known safe release.
   * Keep the tested default and remove the temporary `candidate` field. Link the new default to the old with a `sameSizing` entry dated today. Unpinned models retain their evidence level.
   * Pin each configuration that failed on the candidate, with the others of its feature family, on the previous release (`pinnedEngineReleaseId`, under a `CHECK` comment that says what to watch and "unpin once the sample passes on the default"), and list them in the `sameSizing` entry's `except`. The previous release stays in the tree as `pinned`, and the pinned models stay sized on it. Unpin one only after it passes this same sample on the default: a model is sized on the release it runs.
* A demoted default that a configuration pins moves to `pinned`, and so does a release a deprecated model is pinned on: it stays through the promotion and is never unpinned. Otherwise delete its release file and pin folder and move its name to the line's `retired` list, so old marks and telemetry records still resolve. Running deployments keep the build they pinned.
* Apply pending unpins only after their checks pass. Repeat the bump's catalog and affected adapter checks. Report the decision, evidence, pins and sizing follow-ups.
