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

Use controlled measurement for qualification and sizing on both Apple and NVIDIA. The external caller drives requests on the recording host because remote recipes don't forward stdin.

1. Check free memory. Pick a fresh absolute result directory under the recording workspace's `.scratch/hardware-runs/`. For a remote workspace, sync first and get its root with `just dev::remote::exec <host> pwd`.
2. Cover every check the calling skill requires. Choose traffic that exercises the claim and report evidence gaps. Pass the binding, release, settings and device or native runtime as launch options.
   * For preset chat checks, run `just dev::workload::measure-chat <model> <profile> <cases> <directory> ...` on that host. Remotely, use `just dev::remote::run <host> dev::workload::measure-chat ...`. The runner sends one request at a time.
   * For depth, concurrent load, repeats or history changes, follow [planned experiments](../../../docs/development/README.md#planned-experiments). Run `just dev::workload::experiment` on each assigned host. Verify the combined evidence including receipts before cleanup. A host pass isn't a campaign pass.
   * Reserve [custom traffic](../../../docs/development/README.md#custom-traffic) for exploration outside the supported fixtures.
3. For sizing, freeze one full commit ID across hosts. Prepare it with `just dev::workload::package <revision>` before measuring. Use `just dev::workload::measure-chat-pinned <revision> ...` for presets. Verify the recorded build and catalog revisions before fitting.
4. Check startup, each result, cleanup and publication separately. A finished session alone isn't a pass. On unconfirmed cleanup, inspect and recover only the owned workload. Collect the plan and selected records before removing the workspace. Use `dotc dev telemetry assess --plan <directory>/plan.json --telemetry-dir <directory>` for the chat recipe. Verify the configuration, binding, artifact, settings, release and context sources.

### Exploratory launch

Standalone launch and inspect do not record successful measurements. Use them only for diagnostics. The examples use NVIDIA on Linux. On a Mac use `--runtime native` instead of the NVIDIA device and skip the NVIDIA recorder.

1. Keep handles, markers and logs in a run directory under the workspace's `.scratch/hardware-runs/`. Remotely, run `just dev::remote::sync <host>` first, then `just dev::remote::exec <host> pwd` for the remote root. Pick a fresh scope and unused absolute handle and marker paths. Check free memory before launch.
2. Run `dotc dev workload launch --model-id <model> --profile-id <profile> --device nvidia.com/gpu=0 --runtime-scope <scope> --handle <path>`. The calling skill supplies binding, release, memory mode and settings. On a remote host use `just dev::remote::run <host> dev::workload::launch <model> <profile> ...` with the same remaining flags.
3. Require a successful launch result. Save the JSON `payload` fields for configuration, artifact, release, resolved options and engine parameters. Use `payload.loopback_endpoints` on that host for the probe and requests. A launched process isn't proof of Ready.
4. If measuring NVIDIA memory, start the recorder below as soon as the process is measurable. Probe the returned host and port until Ready or the deadline. Follow the adapter's `readiness.rs`: llama.cpp needs healthy `/health` and the served alias in `/v1/models`, Strata needs the expected model loaded in `/health`.
   * For OpenAI chat, POST to `/v1/chat/completions` on that endpoint with the served alias, a short user message and bounded output. Check the completion content or the required tool call. For other request kinds use the engine's test fixture. Record request times, token counts and failures.
   * For example, for Strata or llama.cpp set `model` from `payload.model_id` and `base` to `http://<host>:<host_port>` from the engine's loopback endpoint. From local fish, with `host` the remote host name, probe until HTTP 200 and the fields match (Strata: `loaded: true` and `model` equals the alias). Send the request only after Ready:

     ```fish
     just dev::remote::exec "$host" curl -fsS --max-time "$probe_seconds" "$base/health"
     # llama.cpp also needs the alias in data[].id:
     just dev::remote::exec "$host" curl -fsS --max-time "$probe_seconds" "$base/v1/models"
     set body (jq -cn --arg model "$model" '{model:$model,messages:[{role:"user",content:"Name two birds."}],max_tokens:100}')
     just dev::remote::exec "$host" curl -fsS --max-time "$request_seconds" --json "'$body'" "$base/v1/chat/completions"
     ```

     Set both timeouts from the remaining budget. The extra quotes around this fixed JSON keep it one argument on the remote shell. For local calls drop the remote prefix and use `--json "$body"`.
5. Finish the recording before inspecting. Run `dotc dev workload inspect --runtime-scope <scope> --handle <path>` and read `payload.memory.started_context` where reported. Check pending or failed reads separately. Use `dotc dev workload logs` with the same scope and handle for startup flags, capacity and errors. Keep `--maximum-entries` at or below 200.
6. Even on failure, collect diagnostics and run `dotc dev workload teardown --runtime-scope <scope> --handle <path>` for the owned workload. Verify release before the next launch. Never reuse a stale handle.

   For steps 5 and 6 on a remote host, use the already synced workspace after the recorder exits:

   ```fish
   just dev::remote::exec "$host" dotc dev workload inspect --runtime-scope "$scope" --handle "$handle"
   just dev::remote::exec "$host" dotc dev workload logs --runtime-scope "$scope" --handle "$handle" --maximum-entries 200
   just dev::remote::exec "$host" dotc dev workload teardown --runtime-scope "$scope" --handle "$handle"
   ```

### NVIDIA recording

* In a separate terminal in the same dev workspace, run `dotc dev workload vram --runtime-scope <scope> --handle <path> --duration-ms <limit> --stop-file <marker>`. Use a fresh absent absolute marker path. Allow ample time for startup and load. The duration is a safety limit, not the intended recording length.
* Remotely, use `just dev::remote::run <host> --detach dev::workload::vram ...` with those flags and remote paths.
* While `vram` records, it holds the workload's runtime scope, so `inspect` and `logs` wait for it: detect Ready and send the load through the engine's endpoint, and read the started context and logs after the recording.
* After the last response create the marker with `touch <marker>` on the recording host (remotely, `just dev::remote::exec <host> touch <marker>`). Ctrl-C cancels and discards samples. Wait for the recorder to exit. For detached runs use the bounded wait above with the recorder's run ID, then `just dev::remote::logs <host> <id>`.
* Verify `payload.started_unix_millis` and `duration_millis` cover the intended load. A successful exit can still have `payload.telemetry.status` other than `recorded`. Check it, save `record_id` and `path`, or report the reason. Don't claim a startup peak if recording began too late.

### Collect

* Use the recording node's [telemetry directory](../../../dev/AGENTS.md#telemetry) on each host. Run `fit` or `check` there by default. Match the results to the planned launches by record ID.
* Collect remote evidence before site reset, site deletion or workspace removal. `remote::pull` retrieves a commit, not measurements. Day files can contain unrelated launches. For a cross-host comparison, select only the intended launch and memory lines on the source host by their shared `key`. Preserve the original lines and verify the expected IDs before using a copy.
* Keep each host's copy under `.scratch/hardware-runs/<run>/<host>/records/` as JSONL files. Pass the parent of `records/` as `--telemetry-dir` for each input. Stop on incomplete transfers.
* A host failure isn't a candidate failure: address the cause before rescheduling only missing evidence. A genuine failure is a result, not a retry.
* Keep host safety and recovery checks mandatory. Verify quiet, pressure, swap and release on the host as applicable. These checks and the use of planned receipts are not [telemetry failures](../../../AGENTS.md#telemetry-failures) by themselves. If a conclusion depends on a host fact, preserve its evidence for the reviewer. For example, attributing host-wide growth to a workload requires isolation. Withhold that conclusion if isolation is uncertain.
* Report the verdict, missing evidence, which checks changed the decision and actual versus estimated wall time. Keep per-host busy time and row timings (startup, load, recording and idle) with batch notes for future estimates. Fix small avoidable delays or record follow-up work.
