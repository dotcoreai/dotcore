---
name: model-sizing
description: Size a Dotcore catalog model, from a first estimate for a new configuration, measurements and an evidence-backed sizing equation, and re-sizing after an engine or equation change. Use for model sizing, profiling, or equation work.
---

# Model sizing

For a sizing change, write the resulting equation back to the model's catalog declaration. For an assessment or survey, stop at the findings. `dotc dev workload` launches, measures and tears down transient workloads, each measurement writes a telemetry record, `dotc dev telemetry fit` fits equation constants from those records, and `dotc dev telemetry check` compares stored constants with them; their `--help` owns the flags.

Do only the tier asked for. Fastest safe path: stop at the lowest tier that answers the request, and leave memory margin on the table rather than spending launches to win it back. Never refit outside a sizing task: an engine promotion samples constants (see `bump-engines`) and reports what reads low.

Apply the [telemetry failure test](../hardware-runs/SKILL.md#telemetry-failures) to the sizing decision even when reusing records, not every unknown about the engine.

## Identify the work

1. Run `dotc dev sizing list` for the worklist; it omits deprecated models, which are never sized (`catalog/AGENTS.md`). Use `--all` to include already fitted rows when investigating a discrepancy. Narrow by `--engine-line` or `--hardware-class`. Check the actual class in the result: related classes can match. A fitted row disappears from the normal list even if a later release reads low.
2. In `catalog/models/<model>.yaml`, follow the requested profile's `configurationIds` to the configuration supporting the target class. Note the default binding, engine line, resolved release or pin, option defaults and auxiliary artifacts. Profiles sharing a configuration, binding and class share the sizing work. Check existing evidence, equations, allowances and class overrides before adding a term.
3. Read [catalog sizing](../../../catalog/AGENTS.md#sizing) and the engine's sizing notes in `engines/<engine>/AGENTS.md`. Use a similar model for the equation shape, not as measured evidence. Work in bytes. Use actual capacity (on NVIDIA, `nvidia-smi`), not marketed size.

## Rough estimate

Derive weights, runtime overhead and KV bytes per token. Document the assumptions and set requirements from the smallest binding. Check against an existing matching start, or one short [controlled launch](../hardware-runs/SKILL.md#one-launch) if necessary. Follow the engine's sizing checks, including [vLLM's capacity comparison](../../../engines/vllm/AGENTS.md#sizing) where applicable. A single point, derived term or copy from another class stays rough. Write back and validate as below, then stop. Don't run the fitted confirmation for a rough estimate.

## Fit a model or revisit a term

### 1. Find usable records

* Start with [site telemetry](../../../dev/AGENTS.md#telemetry) on the recording node. Use explicit inputs for measurements copied from elsewhere.
* Select one configuration, class and binding. For example, for the GPU profile in [Gemma 4 12B](../../../catalog/models/gemma-4-12b-it-qat.yaml), use the following selector after either `dotc dev telemetry fit` or `dotc dev telemetry check`:

  ```text
  --model-id gemma-4-12b-it-qat --configuration-id llama-cpp --hardware-class-id nvidia-unified --binding-id primary --series all
  ```

* An explicit `--telemetry-dir` replaces the default directory. Repeat it for every directory to merge, including the local one if needed. The resolved release and its same-sizing equivalents count. Use `--engine-release-id <release>` to target another release on that line. Select additional artifact combinations with `--series <ids>` (comma-separated), `none` for no extras or `all` for all realizable series.
* For an existing estimate, run `check` first. Match record IDs and settings in `payload.check.points`. Inspect `skipped`, `series`, `defaulted_options` and `custom_argument_records`. A record missing an option takes its default, so interpret old records before changing that default. Include custom arguments only when demonstrably representative. If existing evidence answers the question, stop.
* For engines that grow after Ready, a startup reading cannot establish headroom. Check for overruns even on partial evidence. A full GPU start without a started total cannot establish a fit point.
* For a shared pool with only a request cap, use the exact release and explicit by-context mode. Use strict loaded windows with verified limits and synchronized unified peaks. Vary request cap and parallelism separately. Confirm the largest offered request cap under load instead of the total in the confirmation step. Never infer simultaneous depth from client overlap.
* A full GPU record, from a smoke test or a live deployment, counts at the total its engine started with; `fit` lists the records it leaves out and why. Use it as one cheap measurement point and a cross-check only: it never sets an evidence level on its own, never stands in for by-context confirmation, and never feeds placement. Its engine kept its own headroom, not Dotcore's, and vLLM sized from the memory free at that instant, so two starts on one host can differ. Settings that take activation memory move the started total, such as vLLM's maximum batched tokens: note them with the record. A start capped at the model's maximum context says nothing about how far memory goes: `fit` never takes it as a fit point, and `fit` and `check` name it.

### 2. Decide what to measure

* List each term, which pool holds it, whether it grows with context or load and where it's counted. Derive costs fixed by engine layout instead of fitting them. Separate the equation from budgets filled later (prompt cache, margin) in the allowance. Don't count either twice.
* On dedicated hardware include explicit host features, not the engine's base process footprint. On unified hardware follow the [catalog rules for NVIDIA and Apple](../../../catalog/AGENTS.md#sizing) when separating host and accelerator costs. Keep unified hosts quiet and step up from small contexts.
* For a missing linear term, start at profile defaults and choose one well-separated safe value of the same variable. Prefer a smaller context if the larger point already exists. Hold parallelism, binding and options fixed. Compare the change in bytes after subtracting known terms, divided by the change in total tokens. Don't sweep a grid.
* To isolate a changed option, compare off and on at the same context. Confirm new memory pools above zero even if disabled by default. Vary another input only if the difference depends on it. For example, a similar shortfall at two contexts suggests a missing base, not a steeper slope. A shortfall only with MTP enabled belongs in its option term.
* For a shared term across models, start with two different layouts. Check remaining models once at defaults where records are missing. Add a second short point for recommended models and widen only in families that differ. Mark extrapolated results rough.

### 3. Collect the missing points

1. Follow `hardware-runs` **One launch** for each missing point. Use the profile ID for launch and `--model-artifact-binding-id <binding>` to select weights. Check the engine's sizing prerequisites before launching by context. `fit` and `check` leave out a llama.cpp start that left layers off the GPU, and say so.
2. For Gemma above, use `--model-id gemma-4-12b-it-qat --profile-id gpu --model-artifact-binding-id primary --set parallel-requests=4 --set context-per-request=32768`. To isolate MTP, compare `--set option.mtp.token-count=0` with `--set option.mtp.token-count=3`, keeping vision fixed (for example `--set option.vision.enabled=false`). MTP adds a draft artifact, so keep `--series all` on the telemetry commands to see both sides. Inspect the resolved total instead of assuming every engine multiplies those values. Don't combine context settings with `--full-gpu`.
3. Separate calibration from workload challenges.
   * For `fit` and `check`, use eligible records from independent launches. For controlled calibration use one fully measured scenario per launch, such as a pinned chat preset. Include warmup and representative traffic in that window when needed. A context reserved at start needs no full prefill.
   * For depth, concurrency, repeats or history changes, use [planned experiments](../../../docs/development/README.md#planned-experiments). Freeze the prediction before dispatch. Use `assess` with the plan, receipts and originals. It can check a frozen prediction and report fit eligibility, not fit new constants. Raw planned records cannot go straight into `fit` or `check`.
   * For terms that grow with use compare two depths before considering a long prompt. A measured overrun counts without knowing which allocation caused it. Require verified engine activity for simultaneous depth, not for a client-window comparison. Client overlap does not prove simultaneous execution. Cache hits do not measure resident bytes.
   * Compare a dedicated host's whole process charge only to a whole-workload host estimate, never to a cache or feature allowance. Check available host memory separately. [Collect the records](../hardware-runs/SKILL.md#collect) before fitting.
4. Check the records for cold compilation or tuning. If only logs can confirm it, use them and report the gap. Exclude opportunistic first-start memory on dedicated hardware only after confirming a cold start at the largest fit at normal speed. On unified memory reserve it because it competes with the OS. Keep the highest supported value per class term across comparable hosts.

### 4. Fit and interpret

1. Run `dotc dev telemetry fit` with the selector above. By default it fits the accelerator equation against attributed bytes. Repeat `--parameter <name>` for just the unknowns. An inline `--equation` requires explicit parameters. For a separate total-use fit use `--observed total-memory-use` with an equation representing the whole pool, not the accelerator alone. Only for a whole-workload estimate on dedicated memory, fit the host term with `--estimate hostMemory --observed host-bytes`.
2. Check `payload.fit.point_count`, `joint.points`, exclusions and `unfitted_parameters`. A stored value no record exercised is not a measurement. Read each group's choices, context range, slopes, local slopes and intercept delta from defaults. Use a conservative slope where it drifts. Check `warm_growth` for peaks the fitted points missed; a null growth means the launch has no comparable reading after ready, so its growth is unknown, not zero.
3. If the solver can't separate terms, look for inputs that always changed together. Hold a known layout cost fixed and fit only the remaining parameters, or add one point breaking the tie. Check group errors and `proposal.undetermined`. Never substitute zero for missing evidence. Refit after changing a known constant.
4. Start from the fit's proposal block (`.payload.fit.proposal.block`): the base from the default group, each slope from its group, and a margin covering the largest under-prediction, warm peaks included. Raise the margin for load the sweep didn't show, include records under representative load, and report that load.
   * The margin covers only what the engine uses beyond the equation. Never add memory the fit already counts (driver-reserved memory, which reads as used, and the fit's own headroom) or a startup headroom the engine holds back from an explicit pool: the adapter turns that one off.
   * For a GB10 host-only change, use the default `check` for total use and a separate accelerator fit to rule out GPU drift where needed. `host-bytes` is refused on unified memory. Do not fit total use against `hostMemory` alone or subtract independent total and GPU peaks as if simultaneous.
   * For example, compare the MTP-on and off headroom at matching contexts. If GPU predictions hold and cache use is comparable, a repeatable extra shortfall only with MTP points to `mtpHostBytes`. Check another existing context before calling it flat. If the evidence can't distinguish cache growth from the option, measure only that contrast.

5. To score a frozen prediction of the highest memory while serving, use the strict comparison (`--manifest`, with `--candidate` on `check`). Pick the phase that matches the prediction: `ready_to_stop` for an ordinary deployment, `scenario` for a controlled launch, which is sampled only inside its scenarios. Use `active` only for memory at a verified request depth. Every phase needs complete sampling: when `ready_to_stop` refuses a window that missed a slot, such as at teardown, report its `serving` comparison as a lower bound, not a pass.

## Write back and verify

1. Update the configuration's sizing in the model catalog file: equations and constants shared by every class and binding go in the configuration's `sizing` block, and measured constants go in the hardware support entry of the class they were measured on. Each constant has exactly one home. A support entry whose comment says its values copy another class's takes the same update until it is measured on its own class.
   * Put binding-specific values in the class's `bindingSizing` entry. In the Gemma example, `baseHostBytes` belongs to `primary`, whereas `hostBytesPerContextToken` and `mtpHostBytes` belong to the class. Keep other classes unchanged unless they explicitly copy this one.
   * Express each option, or each option value that changes memory, with an indicator term, for example `+ if(${options.vision.enabled}, 1, 0) * ${visionBytes}`. The fit groups points by the option choices the equation branches on and fits each group with its own intercept. Options that add an artifact form separate measurement series; select them explicitly.
   * Count an explicit memory pool at its declared size unless the engine and measurements show otherwise, or exclude the setting. Bound plateau costs at their highest value. If variation exceeds the margin, model the dependency instead of padding every launch.
   * Set each class's minimum memory to the smallest profile's default estimate on that class, so a machine that meets it starts that profile at its defaults. Set evidence level, measurement date and release per the [catalog rules](../../../catalog/AGENTS.md#sizing).
2. Run `dotc dev telemetry check` against the same records and edited catalog. Use the default accelerator selection for the unified check: it automatically compares total memory use with both estimates. A positive residual means the equation alone fell short. Negative headroom means the whole estimate fell short. Inspect `under_predictions` and `unread_total_memory_use`. Require exit zero and the intended records: an empty check fails, but a partial selection can pass.
   * Judge startup, Ready and load separately. A partial peak is a lower bound. Never use it to fit, shrink a margin or pass that window. Missing startup samples alone do not invalidate an independently complete load window. Record the limitation with the measurement. Do not repeat a launch just to fill startup gaps unless the decision requires startup coverage.
   * Investigate comparable overruns even on partial windows. A unified startup overrun fails `check`. On dedicated memory it is listed separately: confirm from the engine log that the excess was opportunistic before excluding it. Keep the cold-start checks above and stop dependent launches on applicable forecast misses.
3. For fitted changes, confirm the largest total context the wizard offers on a free device. Without the console use `largest_total_context` in [capacity evaluation](../../../backend/core/src/capacity/evaluation.rs): check minimums, subtract headroom from available bytes, evaluate demand including allowances at two valid totals, and bound growth by the tightest pool and model limits. Don't confuse the per-request maximum with the total.
   * Use a fresh by-context start at that total and a short load. Reuse matching evidence. Confirm changed option terms not already covered. For shared changes confirm representative layouts, not every permutation. Check Ready, context where reported, normal speed and peak coverage. Recheck the confirmation records.
   * Investigate only the term that reads low. Record an engine refusing a valid offered context separately rather than padding around its free-memory check. Report excess headroom and any full GPU comparison already available. Don't chase slack or change feature defaults to win context.
4. Run `just dev::catalog-check` and `just backend::test -E 'package(dotcore-catalog) | test(catalog_contracts::)'`. Report the equation, limitations, measured range, load, startup and warm peaks, offered context and remaining headroom. Distinguish rough or extrapolated values from measurements.
