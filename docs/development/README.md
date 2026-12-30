# Developing Dotcore

How to build and run Dotcore from source. Every workflow is a `just` recipe: `just --list` shows the root ones, and `just --list <module>` those of a module, such as `just --list dev`. The [root `AGENTS.md`](../../AGENTS.md) holds the coding and documentation rules, and [CONTRIBUTING.md](../../CONTRIBUTING.md) how to send a change.

More guides:

- [Testing](testing.md)
- [Remote hosts](remote-hosts.md), to run commands on machines with hardware you lack
- [Development cluster](cluster.md), to spread a development site over several machines
- [Images](images.md), how app and engine images are built and pinned

## Setup

You need [Nix](https://nixos.org/download/), [direnv](https://direnv.net/) and Docker (see [Installing Dotcore](../install.md)). Then, from the repository root:

```sh
direnv allow
just dev::up
```

- direnv loads the development shell and this checkout's settings, and prints the console's address.
- `just dev::up` starts the backend, the frontend and the web server in front of them. On first use it installs the frontend dependencies and sets up a development site with simulated models and apps; `just bootstrap` does that up front.

## Stack and logs

- `just dev::up` runs the stack in the foreground, `just dev::up-daemon` in the background, and `just dev::attach` opens it.
- `just dev::logs <process>` shows recent logs. They go away with the stack. The backend also writes them to `logs/` in the site folder.
- `dotc model logs <deployment>` and `dotc app logs <deployment>` show a deployment's own logs, whichever node runs it. Add `--follow` to keep watching.
- `just dev::pc` controls the stack's processes.

## Development site

- `just dev::site-init` and `just dev::site-reset` set up or reset the site. They ask what it runs: simulated models and apps work on any machine.
- Stop the stack with `just dev::down` before a reset.
- New and reset sites default to open access. Anyone who can reach the site can manage it and use its models.
- To set an administrator password during setup, run `just dev::site-init --auth` or `just dev::site-reset --auth` in a terminal.
- To enable authentication without resetting the site, stop the stack and run `just dev::site-enable-auth`.
- Simulated models run on simulated hardware instead of the real GPUs: any set of GPUs on one simulated host, or a whole machine such as a GB10 or a Mac. Pass it as the inference choice, such as `just dev::site-reset simulated:rtx-5090,simulated:rtx-4090 docker`; `dotc site init --help` lists the names. Bare `simulated` is one RTX 5090. Asked interactively, the recipes list it beside the real GPUs.

## Adding models and apps

Models and apps are added with the `add-model` and `add-app` skills in `.agents/skills/`. Coding agents find them on their own. They're plain Markdown, so you can also follow them by hand.

## Controlled development measurements

Use `just --list dev::workload` to see the [standalone workload recipes](../../dev/workload/README.md).
Check free memory and disk on the recording host first. Leave room for the OS and other workloads.

### Preset chat checks

Run `just dev::workload::measure-chat <model> <profile> answer,tool <directory>` to check an
answer and a tool call. Use a new absolute directory under the workspace's
`.scratch/hardware-runs/`. Append the model's launch options. For a remote host use
`just dev::remote::run <host> dev::workload::measure-chat ...` with paths on that host.

For sizing, use the same full Git commit ID on every host. Prepare the CLI and master catalog
with `just dev::workload::package <revision>` before measuring. Run
`just dev::workload::measure-chat-pinned <revision> <model> <profile> answer <directory>`
with the same launch options. The pinned recipe rejects catalog overrides and keeps the original
records even if their build or catalog revision does not match.

- The runner sends one request at a time. The thinking checks use the template's boolean
  switch. The stream check runs one warmup and three measured requests. Compare like settings:
  the rate counts completion tokens less one from first nonempty content to stream end.
- The recipe saves the expected run in `plan.json` before starting and verifies the selected
  original lines in `records/` after recording. Keep both privately before workspace cleanup.
  If cleanup is unconfirmed, use the `handle` in that directory and the runtime scope `q-` followed
  by the attempt ID to inspect and tear down only that workload.
- Run `dotc dev telemetry assess --plan <directory>/plan.json --telemetry-dir <directory>`.
  Check each caller verdict and the measured load. A passing check can still be excluded from
  sizing. Use one scenario per independent fit launch. The sizing assessment uses the selected
  catalog; it does not certify comparability between separate experiments.

### Planned experiments

Use `just dev::workload::experiment <directory> <assignment> <approval>` on the recording host
for controlled prompt lengths, concurrent clients, prefix changes and conversation edits. Use
absolute paths. The caller sends synthetic messages directly to the verified engine endpoint.

Start from the [plan types](../../backend/core/src/telemetry/workload/plan.rs). Use the same full
commit ID for the node, catalog and assessment. Pin the Node version including `v` and the SHA-256
of [generator.mjs](../../dev/workload/generator.mjs). The assignment is a JSON object with
`campaignId`, `planDigest`, `host` (a number) and `attemptIds` in plan order. The approval repeats
those fields and adds `exclusive`, `weightsReady` and `expiresAtMs` (Unix milliseconds). Set the
two flags only after verifying those conditions on the host.

1. Prepare a private directory under `.scratch/hardware-runs/`. Freeze the complete `plan.json`
   before dispatch. Pin the build, catalog and caller, the settings, expected traffic and checks.
   Use separate launches if the next workload depends on the first one's memory result.
   On dedicated GPUs, specify whether the host forecast covers the whole workload or only its
   cache. A measurement of the whole process can't establish how much its cache used.
2. Validate the plan with the pinned `dotc dev telemetry assess --plan <directory>/plan.json
   --validate-only`. Bind each host's ordered assignment to the returned plan digest. Check the
   cached artifacts and that the host is free for the run. Keep the time-limited local approval
   in one private owner directory shared by all runs on that host, outside the evidence package.
3. Run the recipe. If interrupted, keep the directory. Check the owned workload with its handle
   under `local/<attempt-id>/` and scope `q-<attempt-id>`. Recover only that workload. Never
   clear the host lock on the assumption that a missing receipt means nothing started.
4. Before removing a workspace, verify private copies of `plan.json`, `records/`, `receipts/`
   and any referenced sizing inputs. Do not transfer the approval, handles or owner directory.
   Assess the combined package with the same pinned CLI, passing `--plan`, `--telemetry-dir`
   (the parent of `records/`) and `--receipts` to `dotc dev telemetry assess`.

Check each result separately. A correct answer doesn't establish that a memory window was complete.
Overlapping streams show what the clients saw, not which requests the engine executed together.
The timings include measurement overhead. They are not production benchmarks.

### Custom traffic

For traffic outside the supported fixtures, use `dotc dev workload measure` for exploration.
It measures startup and the traffic your caller sends without creating a deployment. Keep both
control streams open and follow the acknowledgements in `dotc dev workload measure --help`.
Report actual load, not just the configured context and parallelism.

For sizing, use `bin/dotc` from the package printed by `just dev::workload::package <revision>`.
Omit `DOTCORE_CATALOG_DIR` and `DOTCORE_DEV_CATALOG_DIR` from the child environment so the CLI
selects its bundled catalog. Verify both revisions in the launch record.

Keep the ownership handle until cleanup is confirmed. If the session stops unexpectedly, use
`dotc dev workload inspect` and `dotc dev workload teardown` with the same handle and runtime scope.

### Saved measurements

The recording node keeps measurements in `$DOTCORE_SITE_DIR/telemetry/`. Initialization keeps
earlier measurements. To analyze copied records, pass `--telemetry-dir` once per input directory.
For isolated tests, set `DOTCORE_TELEMETRY_DIR` for both recording and analysis.

### Checking a proposed sizing equation

1. Collect the original records and matching catalog. Measurements go to the recording node's site folder, even before initialization. For ordinary deployments, include request batches from the site manager. Copy records before resetting or deleting a site.
2. Separate training launches from independent checks before measuring. Use `dotc dev telemetry fit` to choose the equation and safety margins. Pin the candidate and training data in the test manifest before inspecting the independent results.
3. Use `dotc dev telemetry check` to compare predictions with each pool's measured use. Check exclusions and gaps before drawing conclusions. A missing reading isn't spare memory.

Both commands read local records by default. See their `--help` for copied inputs and manifests, and [Reading the records](../specs/telemetry.md#reading-the-records) for what the measurements can prove.

## Workspaces

Each checkout, jj workspace or Git worktree is its own workspace. Each one gets its own ports, site and stack, so several can run side by side.

- direnv writes the workspace's settings to `.env.local`, which is ignored by version control. Run `direnv allow` in each new one.
- `DOTCORE_BACKEND_RUN_MODE` in `.env.local` picks how the backend is built, `dev` by default. Use `dev-release` when the site downloads models, since it checks their weights much faster.
- To reach a workspace from another machine, set `DOTCORE_MACHINE_HOST` in `.env.local` to this machine's address.
- For [console access through a reverse proxy](../install.md#reverse-proxy), set `DOTCORE_PROXY_ORIGINS` in the workspace's `.env.local`. Run `direnv reload` and restart the stack. Forward WebSockets too for live updates. Leave the generated public and frontend origins alone. Inference clients do not need this setting.
- Workspaces take their ports from lock files in the main checkout's `.dotcore` folder. Don't delete them.

## Cleanup

`just clean` removes the development site, its containers and build output. Stop the stack first.

## Troubleshooting

- If two workspaces get the same ports, remove one's `.env.local` and run `direnv reload` there.
- If a new workspace doesn't load, run `direnv allow` in it.
- The stack shows `Launching` even for a running process. Check `just dev::logs <process>` instead.
