# Development agentic instructions

The development stack runs Dotcore from source, one isolated copy per workspace: a Nix dev shell
that direnv loads, a Process Compose stack (backend, frontend, ingress) and a development site.
`just --list dev` and each command's `--help` own the details, and
[docs/development/](../docs/development/README.md) explains the workflows for people. These rules
cover what agents get wrong.

## Workspace sandbox

An extra workspace is a jj workspace other than `default`, or a Git linked worktree. Its development
state is your sandbox: isolated from other workspaces and rebuilt by the recipes, so changing or
removing it is not an irreversible action and needs no approval.

- In an extra workspace, run any `dev` recipe, its submodules included, without asking: start,
  stop, restart, reset and clean its stack, development site, workloads, and scratch and build
  output, and its copies, sites, clusters and workers on remote hosts.
- You own your assigned extra workspace's development state, including `.scratch/` and isolated
  remote copies. Use the `dev` recipes to clean managed state, including remote workspaces.
- If no recipe covers a disposable file or directory your run created, remove it directly without
  asking after verifying its exact path, ownership and that it is no longer in use. This includes
  isolated remote scratch. Save needed evidence first. Leave shared, mixed or uncertain contents
  alone. This does not authorize deleting the checkout.
- In the `default` workspace (the main checkout), ask first: its stack and site are likely the
  user's own. `jj workspace list` marks the current workspace.
- Ask before touching another workspace's stack or site, anything outside your sandbox, or any
  external resource. The shared-state rules below still apply: real hardware memory, the model
  cache, and other sites' workloads on shared hosts.
- Ask before saturating the host's CPU with busy loops, stress runs or full suites run in a loop:
  other workspaces, agents and the user share it. Propose the load, its scope and duration first.
- Leave the stack running when you finish so the user can review it.

- Keep temporary run data and scripts in the workspace's `.scratch/`, never in the home directory.
  Keep [telemetry](#telemetry) in the site folder so later runs can use it.

## Nix and the environment

- Run every command in the workspace's direnv shell. Nix provides the tools there, plus `dotc` and
  its launcher; never install tools globally or run binaries from `backend/target/` directly.
- Outside that shell, `dotc` resolves to an older installed build from the user profile, which fails
  newer recipe flags with `unexpected argument`. Check `command -v dotc` points into the workspace's
  shell before blaming a recipe.
- direnv reloads the shell when `flake.nix`, `flake.lock` or `.env.local` change.
- [nix/AGENTS.md](../nix/AGENTS.md) owns the Nix rules, including the one agents miss most: the
  flake sees only files version control knows about.
- Each checkout, jj workspace and Git worktree gets its own `.env.local`, ports, site and stack. Run
  `direnv allow` in every new one.
- Recipes that need the frontend dependencies or the development site bootstrap them on first use,
  and again when `package-lock.json` changes. `just bootstrap` does it up front. A lock change
  under a running stack stops with a request to run `just dev::down` first, since the reinstall
  replaces the folder the stack reads.
- `DOTCORE_BACKEND_RUN_MODE` picks how the stack builds the backend: `dev` (default),
  `dev-release` or `nix`. Before deploying a model whose weights aren't cached, set every backend
  that will download them, local or remote, to `dev-release` in its `.env.local`, then reload
  direnv and restart the stack: the `dev` build verifies multi-GB downloads so slowly that they look
  stuck. Changing the mode of a running stack needs `just dev::down` first.

## Stack

- Start it with `just dev::up-daemon`. `just dev::up` is the interactive terminal UI, not for
  agents.
- Reuse a running stack.
- `just dev::pc` runs any Process Compose command against this workspace's stack.
- A running process shows `Launching`, since the stack defines no readiness probe. Judge readiness
  by `is_running` in `just dev::pc process get <process> -o json`, the listening ports and the
  logs.
- Nothing hot-reloads backend changes: restart with `just dev::pc process restart <process>`.
- `just dev::logs <process>` shows recent logs, which are lost when the stack stops. The backend
  also writes durable logs to `$DOTCORE_SITE_DIR/logs/`.
- Open the console at `DOTCORE_PUBLIC_ORIGIN`, which direnv prints, never at
  `DOTCORE_FRONTEND_ORIGIN`: only the public origin serves the APIs.

## Telemetry

- Use the recording node's site folder for deployments and development workloads, including
  before site initialization. Leave `DOTCORE_TELEMETRY_DIR` unset unless a test needs isolation.
  Keep handles, logs and temporary copies in `.scratch/`.
- Copy evidence you need before resetting or deleting an initialized site or removing a remote
  workspace. Routine pruning keeps development measurements. A site reset removes them.

## Development site

- Change the site with the dev recipes (`site-init`, `site-reset`, `clean`), never with lifecycle
  helpers or by hand-editing its files.
- Simulated inference runs on simulated hardware, chosen as `simulated:<name>` inference choices (`dotc site init --help` lists the names). Compose the GPUs a check needs rather than defaulting to a whole machine. It replaces the node's real GPUs, so never pair it with `nvidia` or `apple` inference on one node; use a cluster with a simulated worker.
- Stop the stack with `just dev::down` before a reset, then retry if the site lock is held.
- Development sites start open by default. Use `--auth` with `site-init` or `site-reset` for protected
  setup, or `just dev::site-enable-auth` on an existing stopped site. Both require a terminal.
- Run destructive recipes non-interactively: `DOTCORE_YES=1` plus both runtime choices, such as
  `DOTCORE_YES=1 just dev::site-reset simulated docker`.

## Real hardware memory

- Before starting a model or other memory-heavy workload on a real machine, local or remote, make
  sure it fits in the memory free there now, counting what already runs and what is still being
  released. On unified-memory machines (GB10, Apple Silicon) the OS shares that memory, so a load
  that doesn't fit freezes the whole machine until someone power-cycles it: leave the OS room.

## Host disk

- You own disk space on every host you use, local or remote. Adding engines or models, sizing and
  bumping all fill disks. A full disk is never a reason to stop, switch hosts or ask the user: free
  space and continue.
- Check free disk before every model download and image load, and free enough for it with room to
  spare. When a task ends, remove your own leftovers.
- You may free without asking:
  - Model folders in the Dotcore model cache (`model-artifacts` under the cache directory), oldest
    first because the oldest are the least likely to be reused. Delete a model's
    `.dotcore-snapshots` hardlinked copies too, or the space isn't freed.
  - Docker images of Dotcore engine releases (`dotcore-nix/<engine>:<tag>`) that no container uses.
  - Your own leftovers: stopped workloads, remote workspace copies, temp files.
- Never delete anything a running deployment of any site uses: models and images are shared across
  workspaces and sites. Check running containers and processes first.
- Never delete other caches, other Docker data or any other files.

## Remote hosts

Use a remote development host whenever work needs hardware or an OS this machine lacks, such as
NVIDIA on Linux arm64 or a Mac. It runs your uncommitted workspace state.
[remote-hosts.md](../docs/development/remote-hosts.md) owns setup and behavior, and
`just --list dev::remote` lists the commands. These tools exist for agents to run work on remote
hosts by themselves, within the [workspace sandbox](#workspace-sandbox).

- Run `just dev::remote::list` first. If no host is usable, stop and report its output; don't retry
  or edit the host configuration.
- `just dev::remote::ssh <host>` without a command is an interactive session for people: never run
  it. When `list` says ssh doesn't trust a host key, ask the user to run it and accept the key. With
  a command, it may read a host's state outside the remote workspace, such as diagnosing a failing
  `list` check.
- Use several hosts at once: they are independent. Your workspace has one remote workspace per
  host, and a `run` holds it until it ends, so give each host one owner. The `hardware-runs` skill
  plans and splits hardware work across hosts.
- `just dev::remote::run <group>[:<host>] <recipe...>` syncs your workspace and runs a recipe
  there. Exit status 125 means the tool failed, any other status is the recipe's.
- Let the tool move code. Never rsync, push to `origin`, or touch a host's own checkout or its
  `default` workspace.
- `exec` runs in the last synced state, so `sync` again after local edits. Use it instead of raw
  `ssh`, and read remote settings with it: a remote workspace derives its own ports and site.
- For a long run, use `run <host> --detach <recipe>`, then `wait` or `logs`. Start long-lived
  services with a recipe that daemonizes them (`dev::up-daemon`, `dev::cluster::up`); otherwise a
  foreground `run` waits on them.
- Remove your workspace from a host when done: `DOTCORE_YES=1 just dev::remote::clean <host>`.
- A host configured without a `key` signs through the user's ssh agent. A run that stalls on its
  prompt means the user is away: stop, don't retry, and tell the user.

## Development cluster

- Read [cluster.md](../docs/development/cluster.md) before starting a cluster, on one machine or
  several. It owns the workflow.
- Pick join arguments and deployments for what you test. Default to simulated or small model
  profiles, and deploy apps only when the task needs them: their data can block worker cleanup.
- Leave a cluster running when you finish so the user can review it.
- Remote hosts are shared: never stop or remove workloads that belong to another site.

## Changing the development tooling

- Keep `just dev::test` independent of the backend build. Use a fake `dotc` to check the arguments a
  recipe passes. The dev shell's `dotc` runs `nix run .#dotc`, which can trigger a release build in
  CI. Test real CLI behavior in `backend/cli/tests/`, where Cargo already builds the binary.
- Run `just dev::test` after changing anything in `dev/`.
