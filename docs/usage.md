# Using Dotcore

This guide starts with your first model and ends with a site on several machines. It assumes Dotcore is [installed](install.md) and running.

## Run your first model

1. In the console, open **Models**, then **Catalog**, and deploy a model. Dotcore fits it to your machine's memory.
2. Wait until it runs. The first deployment downloads the model, which can take a while.
3. Open **Routes**, select the model's route and use **Chat** to try it.

From a terminal, `dotc model deploy` asks the same choices step by step, with the memory estimate as you go.

## Command line

`dotc` manages your site from a terminal or a script. `dotc --help` lists its commands, and `dotc <command> --help` explains each one.

- `dotc site` sets up, resets or deletes a site.
- `dotc model catalog` lists the models you can deploy and where they fit. `dotc model deploy <model> --dry-run` shows the memory estimate and the parameters you can change with `--set`; `--yes` instead of `--dry-run` deploys.
- `dotc model` and `dotc app` list, pause, resume, observe and remove deployments.
- `dotc hardware` prints this machine's hardware for bug reports (`show`) and recommends models for it (`recommend`), without a site.

Commands print results on stdout and errors on stderr, and ask questions on the terminal.

- In scripts and agents, add `--yaml`: the result is one YAML document on stdout. The command never asks a question, so pass `--yes` where it would ask for confirmation. Commands with no result to print, such as `dotc server start`, `dotc code` and `dotc dev`, refuse `--yaml`.
- When a command fails, it says what went wrong and which commands can fix it.
- Name a deployment, node or route by its ID, its name, or any unique part of either: `27b` or `qwen` for `Qwen 3.8 27B`, or the last part of its ID. Case doesn't matter. If several match, the command lists them so you can pick one by ID.

To teach a coding agent `dotc`, save `dotc --skill` as a skill, for example `dotc --skill > .claude/skills/dotc/SKILL.md` for Claude Code. It lists every command and the conventions above, and matches the installed version.

## Use it from your tools

Each route is an OpenAI-compatible endpoint, and its route name is the `model` your client asks for.

- A route's **Connect** screen shows its address and commands to copy, for curl and coding agents.
- `dotc code` starts a coding agent set up with your models. The agent must be installed already.
- [OpenCode](https://opencode.ai) and [Pi](https://github.com/earendil-works/pi) have full support. [Codex](https://github.com/openai/codex) works with some limits.

## Add apps

Apps such as Open WebUI and ComfyUI run next to your models. Deploy them from **Apps**, then **Catalog**.

## Add more machines

A site can span several machines that reach each other directly. The first one is the manager, and the others join it as nodes.

- To add a machine, use **Add machine** in the console, or run `dotc node add` against the running manager. It shows a command to run on the new machine: the installer with a join token for a machine without Dotcore ([install guide](install.md#add-this-machine-to-a-site)), or `dotc node join` for one that has it. Then it shows the machine for your approval. Check that the key fingerprint and pattern match what the new machine printed before you approve. The manager keeps running.
- Once it joins, the new machine starts Dotcore by itself. If you skip that, start it later with `dotcore`.
- The new machine reaches the manager at its private port, and the manager connects back to the new machine at its host and private port. Set up any NAT or firewall forwarding for those ports first, or the join fails.
- When you deploy a model or an app, you pick the machine that runs it.
- To remove a machine, first remove its deployments, then remove the machine from the console or with `dotc node remove`. The manager keeps running, and the removed machine stops Dotcore by itself. Run `dotc node leave` on it to clean it up. A machine that is off can be removed with its deployments forgotten; they may still run on it until you clean it.

## Free disk space

- `dotc gc` removes engine and app images that no deployment needs anymore, and caches and app data shared across deployments that nothing has used for a week (`--unused-days` changes that). It asks before removing anything.
- Nix garbage collection (`nix-store --gc`) reclaims models and engines that no deployment uses.
