# Using Dotcore

This guide takes you from your first model to a site spread over several machines. It assumes Dotcore is [installed](install.md) and running.

## Run your first model

1. In the console, open **Get started**, pick what you want to use Dotcore for, and deploy. If you already know which model you want, browse **Models**, then **Catalog**.
2. Wait for it to start. The first time, the model has to download, which can take a while.
3. Say hi with **Chat** in the sidebar.

Or run `dotc model deploy` from a terminal.

## Use it from your tools

Any tool that speaks the OpenAI API can use your models. Each model you deploy gets a name that your tool uses as its `model`. You'll find it under **Routes**, where **Connect** shows how to hook up a tool.

For coding, `dotc code` starts a coding agent already set up with your models (install the agent first). [OpenCode](https://opencode.ai) and [Pi](https://github.com/earendil-works/pi) are fully supported, and [Codex](https://github.com/openai/codex) works with some limits.

## Add apps

Apps like Open WebUI and ComfyUI run next to your models and use them. Find them under **Apps**, then **Catalog**, or deploy one from a terminal with `dotc app deploy`.

## Add more machines

Got more than one machine? A site can use them all, as long as they can reach each other directly. The first machine is in charge, and the others join it.

To add one, use **Add machine** on the **Machines** page, or `dotc node add`. The machines talk to each other on port 50053, so if there's a firewall or NAT between them, open that port first.

To remove one, open it in **Machines** and choose **Remove**, or use `dotc node remove`.

## Command line

Prefer a terminal, or want to script things? `dotc` manages your site from the command line. Start with `dotc --help` to see what it can do, then `dotc <command> --help` for any command.

Using a coding agent? Tell it to run `dotc --skill` first. It prints instructions for every command, matching the `dotc` you have installed.

### Re-scan a machine's targets

When a machine's hardware or runtimes change, such as GPUs replaced or Docker installed, its targets go stale. A re-scan replaces one machine's whole target set; the machine keeps its identity and its place in the site.

1. In the console, open **Machines**, select the machine and pick **Re-scan targets**. The console shows the command to run on that machine.
2. Stop Dotcore on that machine and run `dotc node rescan` in its terminal. It re-checks the machine's own hardware and runtimes, asks which NVIDIA GPUs run models when the machine has several (the ones it already uses start checked) and proposes the replacement.
3. Back in the console, review what is added, changed or removed and approve. The re-scan is refused, naming the deployments, when it would remove or change a target they use, which includes changing the GPU set while an app runs there. A runtime the machine no longer offers keeps its targets, reported unavailable.
4. Start Dotcore on the machine again. It serves nothing until you do.

To re-scan the manager machine itself, run the same command in the site folder with Dotcore stopped, confirm the change in the terminal and start Dotcore again. `dotc node rescan --help` has the details.

## Free disk space

Models, engines and images add up fast. When you need space back:

- `dotc gc` removes Docker images, caches and app data that nothing uses anymore.
- `nix-collect-garbage` frees the engines and images no deployment uses.
- Model weights stay in `~/.cache/dotcore` until you delete them yourself.
