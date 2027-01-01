# Using Dotcore

This guide takes you from your first model to a site spread over several machines. It assumes Dotcore is [installed](install.md) and running.

## Run your first model

1. In the console, open **Get started**, pick what you want to use Dotcore for, and deploy. If you already know which model you want, browse **Models**, then **Catalog**.
2. Wait for it to start. The first time, the model has to download, which can take a while.
3. Say hi with **Chat** in the sidebar.

Or run `dotc model deploy` from a terminal.

[Models](models.md) says more about the catalog, and [Engines](engines.md) about picking an engine and a memory mode.

## Use it from your tools

Any tool that speaks the OpenAI API can use your models. Under **Routes**, pick a [route](models.md#routes) and open **Connect** for its model name and example request.

On a site with authentication enabled, choose **Routes** → **API keys** in the sidebar. Copy the key when you create it; it won't be shown again. Use it as the tool's OpenAI API key, or revoke it from the same page when you're done. From the command line on the site manager, see `dotc api-key --help`.

To allow anonymous calls, edit the route under **Routes** and turn off **Require API key**. Anyone who can reach your site can use that route and wake its models. Other routes and the console stay protected.

For anonymous calls, leave the tool's API key blank. If the tool requires a value, enter `placeholder`.

For coding, install your agent and run `dotc code` on the site manager. It sets up the agent to use the site's models without asking you for a key.

| Agent                                     | Support         |
| ----------------------------------------- | --------------- |
| [OpenCode](https://opencode.ai)           | Full            |
| [Pi](https://github.com/earendil-works/pi) | Full            |
| [Codex](https://github.com/openai/codex)  | Some limits     |

## Do more with models

- **Share with friends:** let a friend's Dotcore site use one of your models, and use theirs. See [Share models with friends](models.md#share-models-with-friends).
- **Connect other services:** use models from any OpenAI-compatible service next to your own. See [Upstream models](models.md#upstream-models).
- **Save memory:** pause models you aren't using and wake them when a request comes in. See [Scheduling](scheduling.md).

## Inference metrics

On **Overview**, **Models** and **Routes**, select an inference card to explore its history. Choose a time range and split the chart by model or route. For **Prompt processing**, **Time to first token** and **Token generation**, the readout shows the range average until you hover over a time slot, when it shows that slot's value. Select a slot to keep its value after moving the pointer away; clear the selection to return to the range average.

These averages include only measured requests or attempts, shown beside each value. Traffic counts can be higher: for example, non-streaming responses can count as requests without providing streaming timing measurements.

## Recent requests

On **Routes** or **Models**, open a route or a deployment and select the expand icon beside the range picker. **Show as panel** goes back.

- **Route:** one row per request, including time spent waiting for a sleeping model to wake. A request retried on another model keeps one row.
- **Model deployment:** one row per attempt, from every route that sent requests to it.
- **Chart:** select a time slot to list only the requests that finished in it.

The table holds the requests in progress and the latest 100 that finished. It starts empty after Dotcore restarts.

## Add apps

See [Apps](apps.md) to choose and deploy a chat interface, workflow editor or agent.

## Add more machines

The first machine manages the site. Other machines can join if they can reach each other directly.

On the **Machines** page, choose **Add machine**. Copy the command for a new machine or one that already has Dotcore and run it on that machine. Keep the dialog open. If the token expires during installation, get a new one and use **Has Dotcore** to join without reinstalling.

The command includes a short-lived token. To keep it out of shell history, use `dotc node add` instead and paste the token when the new machine asks for it.

The machines talk to each other on port 50053, so if there's a firewall or NAT between them, open that port first.

To remove one, open it in **Machines** and choose **Remove**, or use `dotc node remove`.

### Re-scan a machine

After installing Docker or changing GPUs, re-scan the machine so Dotcore uses them: open **Machines**, select it and pick **Re-scan targets**. For the machine in charge of the site, run `dotc node rescan` in the site folder with Dotcore stopped.

## Command line

`dotc` manages your site from a terminal and in scripts. Start with `dotc --help`, then `dotc <command> --help` for any command.

Press Tab to complete commands, options and the IDs of your deployments, models and apps (IDs need the site running). The Nix install sets this up. If your shell doesn't pick it up, add this line:

| Shell | File                                  | Line                              |
| ----- | ------------------------------------- | --------------------------------- |
| fish  | `~/.config/fish/completions/dotc.fish` | `COMPLETE=fish dotc \| source`    |
| bash  | `~/.bashrc`                           | `source <(COMPLETE=bash dotc)`    |
| zsh   | `~/.zshrc`                            | `source <(COMPLETE=zsh dotc)`     |

Using a coding agent? Tell it to run `dotc --skill` first. It prints instructions for every command, matching the `dotc` you have installed.

## Free disk space

Models, engines and images add up fast. To get space back:

| What                                            | How                                   |
| ----------------------------------------------- | ------------------------------------- |
| Docker images, caches and app data nothing uses | `dotc gc`                             |
| Engines and images no deployment uses           | `nix-collect-garbage`                 |
| Model weights                                   | Delete them from `~/.cache/dotcore`   |

---

Next: [Models](models.md).
