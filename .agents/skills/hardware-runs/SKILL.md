---
name: hardware-runs
description: Plan, dispatch and collect hardware work across every host in parallel, without interference - model launches, smoke tests, memory measurements and hardware test suites. Use before any workflow that runs models on real hardware, local or remote, such as engine bumps and promotions, model sizing and adding a model.
---

# Hardware runs

## Context

Before launching anything, name the decision, the reference and what would change the answer. Use existing evidence first. The calling skill owns the minimum proof. Stop when it holds. Record unrelated findings separately.

The workflow's own skill (`bump-engines`, `model-sizing`, `add-model`) says what to run and how to judge it; this skill says how to run it. [`dev/AGENTS.md`](../../../dev/AGENTS.md) owns the remote host commands, memory safety on real hardware and host disk. Run `dotc --skill` first. The `dev` group has no separate guide. Use `dotc dev --help` and the subcommand's `--help` for launch, recording and telemetry flags.

## Instructions

### Scope and timing

* For one launch, work directly with a deadline. For a batch, write down the minimum launches first. A row is one configuration, hardware class and set of launch values, or one suite. Give each row a question and a stopping condition. Keep possible follow-ups out of the queue until a result warrants them.
* Estimate this job, not a standard allowance. Include builds, uncached bytes at available bandwidth, startup, requests, suites and cleanup. Use previous timings for similar work. Give the user a range before substantial work, with assumptions and the longest parallel queue. Ask before expanding scope.
* Measure prompt and decode speeds on the first short request. On GB10 and Apple especially, throughput falls at long context. Keep prefill under a minute and output around 100 tokens unless testing longer requests. Launching at large context does not require filling it. Exercise only allocations that grow with use.
* For a quick request, ask before adding expensive work such as a large download or long-context investigation. Record a finding outside the question rather than expanding the run.

### Plan and prepare

1. Check the local machine and `just dev::remote::list`. Split independent rows across available hosts of the right class. Keep rows sharing weights together to download once. Don't repeat a row just because a host is free.
2. Preflight hosts together: memory including OS headroom, disk, other sites' workloads, cached weights and images. Follow the development rules above. Use dev-release for model downloads and launches. If a debug suite needs uncached weights, use a planned release-build launch to cache them first.
3. Load required images before measuring. Run builds, image checks and catalog tests in parallel where they won't interfere. Recheck free memory before each launch.
4. Keep plans, scripts, logs and selected evidence copies under `.scratch/hardware-runs/<run>/` in each workspace. For a batch, share one plan with hosts, launch values, estimated finishes and result paths. Try the common procedure on the first useful short row. Share fixes before continuing.

### Dispatch and watch

* Give each host one owner for the round. A runner handles launch through teardown and records commands, record IDs, outcome, timings and evidence. Runners don't edit sources. Each remote sync reads the current working copy, so change queued inputs only between rounds.
* Use `just dev::remote::run <host> --detach <recipe>`, then `just dev::remote::wait <host> <id> --timeout <seconds>` to the next checkpoint. This bounds the remote wait, not transport. Check status and logs on timeout. Verify the actual exit status.
* Check progress at expected finishes, not just when runners report. Log start, Ready, load end and teardown. Inspect delays as they arise. At 1.5 times the estimate pause that queue, report the cause and revise or cut work. Never repeat a launch because its wait expired.

### Interference

* A measuring host runs only the measured workload on its device. On a dedicated GPU, work that takes no GPU memory (builds, catalog checks, unit tests) may run beside a memory measurement, but not beside a speed check. On unified memory (GB10, Apple) the page cache and every process count against the one pool, so nothing else runs there: no downloads, image loads, builds or other workloads.
* Workloads side by side on one host (a multi-GPU host, or a smoke test beside an engine whose allocation doesn't follow free memory) each need their own `--runtime-scope` and `--handle`: a runtime scope holds one workload.
* Hosts are shared with other sites. A device another site holds is busy: move its rows to another host of the class, and tell the user only when no host of the class is free.

### One launch

Use controlled measurement for qualification and sizing on both Apple and NVIDIA. The external caller drives requests on the recording host because remote recipes don't forward stdin. For standalone diagnostics only, follow [Exploratory launch](exploratory-launch.md), including the NVIDIA recorder when needed. Standalone launch and inspect don't replace controlled measurements.

1. Check free memory. Pick a fresh absolute result directory under the recording workspace's `.scratch/hardware-runs/`. For a remote workspace, sync first and get its root with `just dev::remote::exec <host> pwd`. Use a fresh runtime scope for each cold start and an unused handle path when supplying one. A finished launch can leave its handle behind.
2. Cover every check the calling skill requires. Choose traffic that exercises the claim and report evidence gaps. Pass the binding, release, settings and device or native runtime as launch options.
   * For preset chat checks, run `just dev::workload::measure-chat <model> <profile> <cases> <directory> ...` on that host. Remotely, use `just dev::remote::run <host> dev::workload::measure-chat ...`. The runner sends one request at a time.
   * For depth, concurrent load, repeats or history changes, follow [planned experiments](../../../docs/development/README.md#planned-experiments). Run `just dev::workload::experiment` on each assigned host. Verify the combined evidence including receipts before cleanup. A host pass isn't a campaign pass.
   * For behavior the presets don't cover, such as image order or a typed decision, use the engine's test fixture and verify the actual response. Use the [custom caller](../../../docs/development/README.md#custom-traffic) to measure that traffic without claiming a preset verdict. Run any required deployment check separately.
   * Keep exploratory results and functional checks distinct from controlled evidence. If the runner can't cover a required check, report the gap. A manual check cannot stand in for missing qualification records or a sizing measurement.
3. For sizing, freeze one full commit ID across hosts. Prepare it with `just dev::workload::package <revision>` before measuring. Use `just dev::workload::measure-chat-pinned <revision> ...` for presets. Verify the recorded build and catalog revisions before fitting.
4. Check startup, each result, cleanup and publication separately. A finished session alone isn't a pass. On unconfirmed cleanup, inspect and recover only the owned workload. Collect the plan and selected records before removing the workspace. Use `dotc dev telemetry assess --plan <directory>/plan.json --telemetry-dir <directory>` for the chat recipe. Verify the configuration, binding, artifact, settings, release and context sources.

### Collect

* Use the recording node's [telemetry directory](../../../dev/AGENTS.md#telemetry) on each host. Run `fit` or `check` there by default. Match the results to the planned launches by record ID.
* Collect remote evidence before site reset, site deletion or workspace removal. `remote::pull` retrieves a commit, not measurements. Day files can contain unrelated launches. For a cross-host comparison, select only the intended launch and memory lines on the source host by their shared `key`. Preserve the original lines and verify the expected IDs before using a copy.
* Keep each host's copy under `.scratch/hardware-runs/<run>/<host>/records/` as JSONL files. Pass the parent of `records/` as `--telemetry-dir` for each input. Stop on incomplete transfers.
* A host failure isn't a candidate failure: address the cause before rescheduling only missing evidence. A genuine failure is a result, not a retry.
* A refusal for lack of free memory doesn't prove the host was busy. Check other workloads,
  memory still being released and the engine's reason. Retry on free hardware only after
  confirming and resolving contention. Otherwise keep the failed start for the calling workflow.
  Never stop another site's workload.
* Keep host safety and recovery checks mandatory. Verify quiet, pressure, swap and release on the host as applicable. These checks and the use of planned receipts are not [telemetry failures](#telemetry-failures) by themselves. If a conclusion depends on a host fact, preserve its evidence for the reviewer. For example, attributing host-wide growth to a workload requires isolation. Withhold that conclusion if isolation is uncertain.
* Report the verdict, missing evidence, which checks changed the decision and actual versus estimated wall time. Keep per-host busy time and row timings (startup, load, recording and idle) with batch notes for future estimates. Fix small avoidable delays or record follow-up work.

### Telemetry failures

For model smoke tests, sizing decisions and engine qualification (including candidate smoke
tests), name the decisions before evaluating new or saved measurements. Include the section
below only for that work. Omit it for surveys, metadata-only edits, app checks and other tasks.

* Report a **telemetry failure** only when a maintainer without the host cannot establish
  a fact needed for one of those decisions from the original records and the workflow's expected
  inputs (matching catalog, test definition, plan, receipts and sizing inputs as applicable).
* A required fact found only in a log or private script still counts, even if it settled the
  question. A missing experiment, an independent cross-check or an unknown unrelated to the
  decision does not. Use other permitted evidence without lowering the criteria. Distinguish
  records alone from a replay with plans and receipts or a conclusion that needed outside evidence.
* Give **Telemetry failures** its own section in the final report. Write `None` if there are no
  decision-relevant gaps. Otherwise group by affected decision. Say what was missing, which runs
  it affected, what other evidence you used or what remains unknown, and what would close the gap.
  Save findings in active project docs. Fix telemetry only if authorized.
