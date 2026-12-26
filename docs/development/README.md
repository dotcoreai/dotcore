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
- Simulated models run on simulated hardware instead of the real GPUs: any set of GPUs on one simulated host, or a whole machine such as a GB10 or a Mac. Pass it as the inference choice, such as `just dev::site-reset simulated:rtx-5090,simulated:rtx-4090 docker`; `dotc site init --help` lists the names. Bare `simulated` is one RTX 5090. Asked interactively, the recipes list it beside the real GPUs.

## Adding models and apps

Models and apps are added with the `add-model` and `add-app` skills in `.agents/skills/`. Coding agents find them on their own. They're plain Markdown, so you can also follow them by hand.

## Controlled development measurements

`dotc dev workload measure` launches one transient model workload, measures startup and caller-driven
load, then attempts to remove it. It doesn't create a deployment or generate requests. Run
`dotc dev workload measure --help` for launch inputs and the JSON line control protocol. Choose a
model, profile, devices and runtime for that machine. Give the launch an ownership handle path you
can use for recovery. Check free memory and leave room for the OS and other workloads.

Deployments and development workloads record measurements in the recording node's
`$DOTCORE_SITE_DIR/telemetry/`. You can measure before initializing the site. Initialization
keeps those measurements. Copy what you need before resetting or deleting an initialized site.

`dotc dev telemetry fit` and `check` read the same directory by default. To analyze only copied
records, pass `--telemetry-dir` once per input directory. For an isolated test, set
`DOTCORE_TELEMETRY_DIR` for both recording and analysis.

Use a caller that keeps the command's standard input and output open and reads each event before
sending the next control:

1. Wait for the ready event. Use its loopback endpoint for requests to this launch.
2. Begin a scenario with its target context and concurrency. Number scenarios consecutively from one.
   Wait for the began event before sending requests. Supply your own traffic; the command sends none.
   If the engine can verify progress and held context for the same requests, use the activity
   controls in the command help while those requests run. Wait for both acknowledgements and
   check for fresh progress after closing the interval. Otherwise omit the activity proof.
3. Once requests end, send the end control with actual counts, peak concurrent requests and largest
   achieved context. Include prompt and completion token counts consistent with that context. Wait
   for the ended event before beginning another scenario. For fitting, all started requests must
   succeed, and achieved context and concurrency must be nonzero.
4. Send finish after the last scenario. Read the terminal event for the outcome, record location and
   cleanup confirmation. Startup or interrupted sessions may have no record. If the command ends
   abruptly or cleanup isn't confirmed, use `dotc dev workload inspect --help` and
   `dotc dev workload teardown --help` with the same runtime scope and ownership handle to inspect
   and recover the exact workload.

Records contain startup and separate scenario peaks, sampling coverage and caller-supplied load
summaries, never request content. Use `dotc dev telemetry fit --help` and
`dotc dev telemetry check --help` to read the records. The fit uses at most one usable scenario per
launch; inspect the report for skipped evidence and compare achieved load to your intended scenario.
Missing or late samples and incomplete attribution can make a measurement unusable. On unified
memory, choose the observed quantity described in telemetry help for the memory method used.

### Checking a proposed sizing equation

Use the original record files and the matching catalog. For ordinary deployments, copy memory
records from the hosting node and request batches from the site manager. Keep separate directories
for each source. To replay capacity on a controlled launch, choose the comparison policy with
`--capacity-comparison` when recording. A standalone measurement may lack site claims needed
to calculate what fits now.

1. List the training settings and independent test settings in separate manifests before measuring.
   Add the actual launch keys and record identities to their expected entries. Keep failed and
   missing attempts visible. See the [manifest types](../../backend/core/src/sizing_fit/strict/mod.rs)
   and [command examples](../../backend/cli/tests/command_contract.rs) for the JSON format.
2. Run `dotc dev telemetry fit --manifest training.json` with the training records and equation
   inputs. Choose the equation and allowances before looking at the test measurements.
3. Run `dotc dev telemetry check --candidate candidate.json --print-candidate-digest --training-manifest training.json`.
   Pin both digests in the test manifest. To check support for the allowances, request
   `allowanceSupport` on the relevant test entries.
4. Run `dotc dev telemetry check --candidate candidate.json --manifest holdouts.json --training-manifest training.json`
   with both sets of records. Read the exclusions, prediction errors and remaining bytes per
   memory pool separately. A missing measurement is not spare memory. A passing comparison
   does not change the catalog or qualify untested settings.

For startup, read each pool's hardware comparison separately from workload coverage. It checks
whole-device use on a dedicated GPU or growth in host use on a unified machine. Run the measurement
alone and verify isolation separately. A pass requires every scheduled sample through readiness,
agreement with overlapping workload readings and no excess. It cannot fill attribution gaps,
rule out spikes between samples or justify a smaller allowance.

## Workspaces

Each checkout, jj workspace or Git worktree is its own workspace. Each one gets its own ports, site and stack, so several can run side by side.

- direnv writes the workspace's settings to `.env.local`, which is ignored by version control. Run `direnv allow` in each new one.
- `DOTCORE_BACKEND_RUN_MODE` in `.env.local` picks how the backend is built, `dev` by default. Use `dev-release` when the site downloads models, since it checks their weights much faster.
- To reach a workspace from another machine, set `DOTCORE_MACHINE_HOST` in `.env.local` to this machine's address.
- Workspaces take their ports from lock files in the main checkout's `.dotcore` folder. Don't delete them.

## Cleanup

`just clean` removes the development site, its containers and build output. Stop the stack first.

## Troubleshooting

- If two workspaces get the same ports, remove one's `.env.local` and run `direnv reload` there.
- If a new workspace doesn't load, run `direnv allow` in it.
- The stack shows `Launching` even for a running process. Check `just dev::logs <process>` instead.
