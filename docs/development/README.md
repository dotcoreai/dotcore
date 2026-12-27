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

For a chat smoke test, check free memory and disk on the recording host. Run
`just dev::qualify <model> <profile> answer,tool <directory>` there. Use a new absolute directory
under the workspace's `.scratch/hardware-runs/`. Append the model's launch options. For a remote
host use `just dev::remote::run <host> dev::qualify ...` with paths on that host.

For sizing, use `just dev::qualify-pinned <full-revision> <model> <profile> answer <directory>`
with the same launch options. Use the same full Git commit ID on every host, including remote
workspaces. Run `just dev::qualify-package <full-revision>` first to build that commit's CLI and
master catalog without launching a model. The pinned recipe rejects catalog overrides and keeps
the original records even if their build or catalog revision does not match.

- Choose supported checks from `just --list dev`. The thinking checks use the template's boolean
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

Use `dotc dev workload measure` to measure startup and memory under load without creating a deployment. Check free memory first and leave room for the OS. Your caller supplies the traffic. Keep both control streams open and follow the acknowledgements in `dotc dev workload measure --help`.

Keep the ownership handle until cleanup is confirmed. If the session stops unexpectedly, use `dotc dev workload inspect` and `dotc dev workload teardown` with the same handle and runtime scope.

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
- Workspaces take their ports from lock files in the main checkout's `.dotcore` folder. Don't delete them.

## Cleanup

`just clean` removes the development site, its containers and build output. Stop the stack first.

## Troubleshooting

- If two workspaces get the same ports, remove one's `.env.local` and run `direnv reload` there.
- If a new workspace doesn't load, run `direnv allow` in it.
- The stack shows `Launching` even for a running process. Check `just dev::logs <process>` instead.
