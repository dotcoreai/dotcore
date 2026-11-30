# Using Dotcore

This guide takes you from your first model to a site spread over several machines. It assumes Dotcore is [installed](install.md) and running.

## Run your first model

1. In the console, open **Get started**, pick what you want to use Dotcore for, and deploy. If you already know which model you want, browse **Models**, then **Catalog**.
2. Wait for it to start. The first time, the model has to download, which can take a while.
3. Say hi with **Chat** in the sidebar.

From a terminal, `dotc model deploy` asks the same choices step by step, with the memory estimate as you go.

## Command line

Prefer a terminal, or want to script things? `dotc` manages your site from the command line. Start with `dotc --help` to see what it can do, then `dotc <command> --help` for any command.

Commands print results on stdout and errors on stderr, and ask questions on the terminal.

- In scripts and agents, add `--yaml`: the result is one YAML document on stdout. The command never asks a question, so pass `--yes` where it would ask for confirmation. Commands with no result to print, such as `dotc server start`, `dotc code` and `dotc dev`, refuse `--yaml`.
- When a command fails, it says what went wrong and which commands can fix it.
- Name a deployment, node or route by its ID, its name, or any unique part of either: `27b` or `qwen` for `Qwen 3.8 27B`, or the last part of its ID. Case doesn't matter. If several match, the command lists them so you can pick one by ID.

Want a coding agent to drive `dotc`? Save `dotc --skill` as a skill, for example `dotc --skill > .claude/skills/dotc/SKILL.md` for Claude Code. It covers every command and the conventions above, and matches the version you installed.

## Use it from your tools

Any tool that speaks the OpenAI API can use your models. Each model you deploy gets a route, and the route name is what your tool passes as `model`. To hook a tool up, open the route in **Routes** and use **Connect**.

For coding, `dotc code` starts a coding agent already set up with your models (install the agent first). [OpenCode](https://opencode.ai) and [Pi](https://github.com/earendil-works/pi) are fully supported, and [Codex](https://github.com/openai/codex) works with some limits.

## Add apps

Apps like Open WebUI and ComfyUI run next to your models and use them. Find them under **Apps**, then **Catalog**.

## Add more machines

Got more than one machine? A site can use them all, as long as they can reach each other directly. The first machine is the manager, and the others join it as nodes.

To add one, use **Add machine** on the **Machines** page, or `dotc node add`. The machines talk to each other on their private port, so if there's a firewall or NAT between them, open that port first.

To remove one, open it in **Machines** and choose **Remove**, or use `dotc node remove`.

## Free disk space

Models, engines and images add up fast. When you need space back:

- `dotc gc` removes engine and app images, caches and shared app data that nothing uses anymore.
- `nix-collect-garbage` frees the engines and images no deployment uses.
- Model weights stay in `~/.cache/dotcore` until you delete them yourself.
