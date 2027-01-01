---
name: bump-engines
description: Add an inference engine, bump an existing release to a smoke-tested candidate, or qualify and promote it separately.
---

# Engine changes

Each engine's `engines/<engine>/AGENTS.md` owns its pin folders, release id convention, update steps and "Validate" checks; read the ones in scope first. The engine's line in `catalog/engine-lines/` owns its roles (default, candidate, pinned, retired); [`catalog/AGENTS.md`](../../../catalog/AGENTS.md) says how its comments read.

Use `hardware-runs` for hardware work. A bump proves a candidate runs. A separate promotion proves it can replace the default. The automated update workflow only proposes unverified drafts under its own permissions; it defers hardware checks.

When qualifying a release, report [telemetry failures](../hardware-runs/SKILL.md#telemetry-failures) separately from the engine verdict, including when you needed logs to explain a failed start.

## New engine

Follow [engine integration rules](../../../engines/AGENTS.md) for the adapter, lifecycle, parity and catalog, and [image rules](../../../apps/AGENTS.md) for packaging. Use [add-app](../add-app/SKILL.md#image-packaging) for a new engine image. Test launch plans, bounds, unsupported combinations and failure handling without hardware first. Validate packages, then use a small representative model on each supported platform. Cover declared request kinds, context behavior, readiness and shutdown. Reuse suite evidence for capabilities it exercises. Add a launch only for a distinct unproven path.

## Issues for bump and promotion PRs

For each engine, search open Dotcore issues by `engine-bump` label and separately by engine name. Read the matching threads. In the handoff and PR description, list each issue this PR fully resolves with `Closes #123`, one per line. If none qualify, say so. Report a failed search rather than claiming there are no matches.

Link partial work with `Refs #123` and say what remains. A candidate bump doesn't close an issue asking to change the default. Leave that for the promotion PR.

With approval, keep one progress comment per PR on the tracking issue. Link the PR and update your own comment with results, blockers and remaining work. Preserve others' comments and the original assessment. Without approval, include the proposed update in the handoff.

## Bump

1. Aim for the newest release that can pass qualification. Verify the actual artifacts on each platform, not just the tag. Test a pending candidate before proposing a replacement.

   * If the latest release is blocked, consider intermediate releases newer than the default. Prefer the newest with useful fixes or performance gains and a reason to expect a different result. Compare the affected components, not every intervening tag.
   * Within the agreed scope, test the failing case first on each alternative. Require the same bump and promotion checks. Record the remaining upstream blocker and what to retest on the tracking issue.

   * List the `CHECK` comments for each engine in scope (`rg -n '(#|//) CHECK\('`, per the root `AGENTS.md` "Code"). When the target release meets a comment's condition (a merged pull request, a fix), do its action in this bump when it needs no hardware sampling, for example dropping a workaround. List the others as pending for the promotion.

2. Audit upstream's changes against the flags the adapter emits (`backend/core/src/model/engine/<engine>/plan.rs`). Check defaults and all affected catalog descriptions too. Upstream can change behavior without changing a flag. Change a flag when upstream forces it, or when the release adds a capability the parity rule in [`engines/AGENTS.md`](../../../engines/AGENTS.md) asks for.

   * Re-read the upstream source behind each field of the release's `contextBehavior` block at the new pin and check each answer still holds. When the behavior changed, update the field, its comment, the tests that drive it and the catalog's total context and host cache descriptions.

3. Add the release as the candidate. Bump each engine per its `AGENTS.md`: a new release file, its pin folder, and `candidate` on the line. Nobody runs a candidate by default; the developer tool's release override selects it.

   * Set `releasedOn` from upstream. Verify each parameter bound at the new pin and correct the limit or its comment per `catalog/AGENTS.md`.
   * Give new required parameters a release default when upstream has one, otherwise set affected profile defaults. When removing a parameter, keep profiles and sizing valid on both releases. If its type, unit or meaning changes, or one adapter can't serve both releases, stop for a new line. Don't rewrite every model's `engineLineId`.
4. Sweep for the old release ID, version and digest. Preserve pins, sizing constants, evidence and provenance comments. Update adapter tests for changed flags.

5. Smoke-test each supported platform in parallel, including macOS where applicable.
   * Run the image or package checks from the engine's `AGENTS.md` "Validate" (image test, smoke, `ldd`). Its deploys and hardware test suites are the promotion's; the launch below replaces them.
   * Use **One launch** in `hardware-runs` for the smallest supported configuration at profile defaults. Add `--engine-release-id <candidate>` and verify the recorded release before counting a result. Reuse an equivalent launch from the engine's checks. Require Ready and two short successful requests: chat completions for chat, or the [typed fixture](../hardware-runs/SKILL.md#one-launch) for a decision-only model.
   * Run `just dev::catalog-check` and `just backend::test -E 'package(dotcore-catalog) | test(catalog_contracts::)'`, plus the adapter's tests when step 2 changed a flag. The full `just check` runs once, on the finished stack of changes.

Never sample a deprecated model on hardware. If adding a candidate fails catalog validation for one, preserve its working release. If that requires pinning the still-current default, report the bump as blocked: the [catalog](../../../catalog/AGENTS.md#declarations) cannot give it both roles. Don't change the model to fit the candidate.

End each bump at smoke and keep its controlled records. Don't advance a failed candidate. Leave suites, deployments and flagged feature checks for promotion. Don't call a failure a regression without a matching comparison against the current release. Outside promotion, use existing evidence unless a diagnostic run is authorized.

## Promote

When promotion is in scope, start once the candidate passes the bump checks. Work per engine in a separate change on the tested candidate revision. If the bump hasn't merged, stack the promotion on it. The question is whether the candidate can safely replace the default, not how to refit each model.

### Sample the candidate

1. Record today's default and any model pins before changing the line. Review pending `CHECK` actions. Identify affected configurations from the audit: changed context behavior, KV layout, host cache, vision, drafts or request kinds. These are reasons to target a check, not a list to run every time.
   * Check which bindings need [exact-release sizing](../../../docs/specs/catalog.md#sizing). If a shared pool controlled only by a request cap needs evidence the candidate lacks, keep that configuration on its verified release and flag separate sizing work. Neither a smoke test nor a `sameSizing` link qualifies it.
2. Among configurations that would move, sample one recommended configuration per hardware class, or the smallest representative if none. Use profile defaults. Test a binding sized on its current release by context against its existing estimate. Test an unsized binding in full GPU mode. Record peak memory. Reuse matching suite evidence and test uncovered behavior flagged by the audit.
   * Send two short correctness requests. For chat, verify both completions and run the `stream` preset for decode speed. For decision-only models, use the [typed fixture with a custom caller](../hardware-runs/SKILL.md#one-launch) and verify both results. Keep the same memory and sizing checks, including when testing an unpin.
   * When the audit flags a changed vision path, repeat the [vision checks](../add-model/vision.md) on the candidate. Confirm the declared count still works and report any room to raise it separately from promotion.
   * Find samples with `dotc --yaml dev sizing list --all --engine-line <engine> --hardware-class <class>`. Verify the actual hardware class, recommendation and default binding.
   * Follow [One launch](../hardware-runs/SKILL.md#one-launch). Pass `--engine-release-id <candidate>` and, for a non-default binding, `--model-artifact-binding-id <binding>`. Select `--by-context` or `--full-gpu` explicitly and verify the recorded mode. A candidate can default to full GPU even when the current release is sized.
   * For a feature check, change just that setting with `--set`. Profiles sharing the same configuration, binding, class and launch values need one record.
   * A row passes when it reaches Ready, passes both correctness checks, shows draft acceptance above 0 where speculative, its engine accepts and honors the adapter's flags, and it passes any per-launch check its engine's `AGENTS.md` names (vLLM's logged KV capacity). A deprecation notice alone isn't a failure. Check for unknown or ignored flags and changed behavior. A by-context row whose engine reports a started context also needs it at least the one it resolved; a lower one is a misbehaving row.
   * A row whose engine refuses to start in its own output records the failed start, with the typed reason, when its workload is torn down: report that reason with the row. Any other exit is not recorded, and teardown says why; read the engine log for it.
3. Compare with the release the configuration runs today. Reuse records with matching model, binding, class, launch settings, load and comparable free memory. Run that release only for missing or inconclusive evidence. Full GPU totals depend on free memory and are advisory. If a baseline launch is necessary, name the original release explicitly. Compare at equivalent load on the same host. Never run a known unsafe baseline.
4. For sized samples, use the [record selector](../model-sizing/SKILL.md#1-find-usable-records) with `dotc dev telemetry check --engine-release-id <candidate>`. Match record IDs to `payload.check.points`. Read headroom even on failure. Investigate skipped records instead of repeating the launch.
   * Compare each pool (combined total on unified memory). Investigate new shortfalls and peak growth above the larger of 5% or 500 MiB. For chat, also investigate a drop in decode speed over 25%. Vary one suspected cause at a time. Stop once the affected family is clear.
   * Never refit during a bump or promotion. Report every negative headroom, even within tolerance, and new memory settings found in the audit. Before completing promotion, record these as `model-sizing` tasks in the project plan or, without one, a user-approved ticket. Correcting `contextBehavior` isn't a refit.

### Switch the default before the suites

A launch override selects one process. **The hardware suites load the catalog default.** A passing suite on the old release proves nothing about the candidate.

1. Finish sampling. In `catalog/engine-lines/<engine>.yaml`, temporarily make the candidate the default. Preserve both releases, existing pins and sizing history.
   * If no configuration needs to pin the previous default, make it the temporary candidate.
   * Otherwise remove `candidate` and put the previous default in `pinned` instead. Pin the affected configurations, including those awaiting exact-release sizing. Keep all variants of each profile together under the [catalog rules](../../../catalog/AGENTS.md#declarations).
   * Run `just dev::catalog-check` before dispatching the suites.
2. Run the engine's required promotion suites once per supported platform in parallel from that same working copy. Remote `run` syncs the change. For example, on Strata's GB10 host:
   `just dev::remote::run <host> backend::test-gb10 --success-output immediate strata`.
3. Verify the intended tests actually ran and passed. Reject skips, including `skipped:` in successful output. Check the synced default (`just dev::remote::exec <host> cat catalog/engine-lines/strata.yaml` for Strata) and the tested configurations' pins against the **original candidate ID**. Match any release printed by the suite too. Strata's tests don't print a release summary. Don't count tests on another release.

### Decide and finish

* For each failure, name the affected configurations, hardware and behavior. Compare the same case on the release each runs today. A new or worse failure is a regression. The same failure at the same severity is an existing defect, not evidence that the old release works.
* Hold if a required suite failed or didn't run on the candidate, memory use is unsafe for a configuration that would move, the failure is widespread, or evidence is insufficient. Never count a failed sample as a pass.
* For an isolated regression, keep the affected family on its verified working release. Hold if there is no safe fallback.
* An unchanged, isolated defect need not block other models. Report it under the issue rules above. Don't pin to a release with the same defect. Proceed only if all required checks pass and every configuration moving is safe. An old estimation error isn't a candidate regression, but still needs the sizing follow-up above.
* On a hold, restore the original engine line and configuration pins. Otherwise promote:
   * Keep the tested default and remove any temporary `candidate` field. Link the new default to the old with a `sameSizing` entry dated today. Carry evidence forward only where the [catalog sizing rules](../../../docs/specs/catalog.md#sizing) allow it.
   * Pin every configuration in a family that needs the verified previous default (`pinnedEngineReleaseId`) and list it in the `sameSizing` entry's `except`. Keep that release as `pinned`. Follow the [permanent pin rule](../../../catalog/AGENTS.md#declarations) for deprecated models.
   * For temporary pins, add a `CHECK` comment naming what to watch and when to unpin. Unpin only after the sample passes on the new default and any required exact-release sizing is established.
* A demoted default that a configuration pins moves to `pinned`, and so does a release a deprecated model is pinned on: it stays through the promotion and is never unpinned. Otherwise delete its release file and pin folder and move its name to the line's `retired` list, so old marks and telemetry records still resolve. Running deployments keep the build they pinned.
* Apply pending unpins only after their checks pass. Repeat the bump's catalog and affected adapter checks. Report the decision, evidence, pins and sizing follow-ups.
