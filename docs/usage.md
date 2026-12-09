# Using Dotcore

This guide takes you from your first model to a site spread over several machines. It assumes Dotcore is [installed](install.md) and running.

## Run your first model

1. In the console, open **Get started**, pick what you want to use Dotcore for, and deploy. If you already know which model you want, browse **Models**, then **Catalog**.
2. Wait for it to start. The first time, the model has to download, which can take a while.
3. Say hi with **Chat** in the sidebar.

Or run `dotc model deploy` from a terminal.

To pick an engine and how much memory the model takes, see [Engines and memory](engines.md).

## Schedule models

Scheduling rules pause and wake model deployments for you, so models you aren't using give their memory back. A rule targets model deployments by name or id and never changes their configuration. There are two kinds.

- **Idle rule**: pauses its deployments after they have had no requests for a set time, and can wake them when a request arrives. The request waits until the model is ready. A deployment belongs to at most one idle rule.
- **Swap group**: models take turns in memory. When a request needs a paused member, the group pauses the least recently used members that share its memory, after they finish their requests, then wakes the one that was asked for. Members on other machines are never paused. A deployment belongs to at most one swap group, and can also belong to an idle rule, which adds its idle pause.

- To set one up, open **Scheduling** under **Models** and use **New rule**, or run `dotc scheduler create`. Pick the kind and the deployments.
- To see what each rule does and which of its deployments are draining, sleeping or waking, look at the **Scheduling** page, or run `dotc scheduler list` or `dotc scheduler show`.
- To change or remove a rule, select it on the **Scheduling** page, or run `dotc scheduler edit` or `dotc scheduler delete`. A change is refused if someone else changed the rule since you read it; reopen the rule or run the command again. Removing a rule leaves its deployments running as they are.

In the terminal, run `dotc scheduler <command> --help` for the options.

## Use it from your tools

Any tool that speaks the OpenAI API can use your models. Each model you deploy gets a name that your tool uses as its `model`. You'll find it under **Routes**, where **Connect** shows how to hook up a tool.

In a route with fallbacks, **When an earlier model is sleeping** in the route editor can make requests wait for the sleeping model to wake instead of going to the next ready one. If it fails to wake or the wait runs out, the ready model answers, unless waking the sleeping one paused that model (both are in the same swap group).

For coding, `dotc code` starts a coding agent already set up with your models (install the agent first). [OpenCode](https://opencode.ai) and [Pi](https://github.com/earendil-works/pi) are fully supported, and [Codex](https://github.com/openai/codex) works with some limits.

## Add apps

Apps like Open WebUI and ComfyUI run next to your models and use them. Find them under **Apps**, then **Catalog**, or deploy one from a terminal with `dotc app deploy`. [Apps](apps.md) says how to use each one and what to watch for.

## Add more machines

Got more than one machine? A site can use them all, as long as they can reach each other directly. The first machine is in charge, and the others join it.

To add one, use **Add machine** on the **Machines** page, or `dotc node add`. The machines talk to each other on port 50053, so if there's a firewall or NAT between them, open that port first.

To remove one, open it in **Machines** and choose **Remove**, or use `dotc node remove`.

## Command line

Prefer a terminal, or want to script things? `dotc` manages your site from the command line. Start with `dotc --help` to see what it can do, then `dotc <command> --help` for any command.

Press Tab to complete commands, options, and the IDs of your deployments and catalog models and apps (those need the site running). The Nix install sets this up for bash, zsh and fish. If your shell doesn't pick it up, add this line to its startup file:

- fish, in `~/.config/fish/completions/dotc.fish`: `COMPLETE=fish dotc | source`
- bash, in `~/.bashrc`: `source <(COMPLETE=bash dotc)`
- zsh, in `~/.zshrc`: `source <(COMPLETE=zsh dotc)`

Using a coding agent? Tell it to run `dotc --skill` first. It prints instructions for every command, matching the `dotc` you have installed.

### Re-scan a machine's targets

After installing Docker or changing GPUs, re-scan the machine so Dotcore uses them: open **Machines**, select it and pick **Re-scan targets**, then follow the steps. For the manager machine, run `dotc node rescan` in the site folder with Dotcore stopped.

## Free disk space

Models, engines and images add up fast. When you need space back:

- `dotc gc` removes Docker images, caches and app data that nothing uses anymore.
- `nix-collect-garbage` frees the engines and images no deployment uses.
- Model weights stay in `~/.cache/dotcore` until you delete them yourself.
