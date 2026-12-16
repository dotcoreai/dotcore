# Using Dotcore

This guide takes you from your first model to a site spread over several machines. It assumes Dotcore is [installed](install.md) and running.

## Run your first model

1. In the console, open **Get started**, pick what you want to use Dotcore for, and deploy. If you already know which model you want, browse **Models**, then **Catalog**.
2. Wait for it to start. The first time, the model has to download, which can take a while.
3. Say hi with **Chat** in the sidebar.

Or run `dotc model deploy` from a terminal.

To pick an engine and a memory mode, see [Engines](engines.md).

## Schedule models

Pause models you aren't using and wake them when a request comes in, so they share memory. See [Scheduling](scheduling.md).

## Use it from your tools

Any tool that speaks the OpenAI API can use your models. It asks for a model by its route: the name each model you deploy gets. Find your routes under **Routes**, where **Connect** shows how to hook up a tool.

A route can list fallback models: when the first one can't answer, the next one does. [Scheduling](scheduling.md#using-both-and-routes) says what happens when the first one is asleep.

For coding, `dotc code` starts a coding agent already set up with your models. Install the agent first.

| Agent                                     | Support         |
| ----------------------------------------- | --------------- |
| [OpenCode](https://opencode.ai)           | Full            |
| [Pi](https://github.com/earendil-works/pi) | Full            |
| [Codex](https://github.com/openai/codex)  | Some limits     |

## Share models with friends

You can let a friend's Dotcore site use one of your models, and use theirs. Neither of you opens a port or makes an account: the two sites connect through public relays, and the traffic is encrypted.

| You want to               | Console                                                                              | Command                                            |
| ------------------------- | ------------------------------------------------------------------------------------ | -------------------------------------------------- |
| Share a model             | **Share a model** on the **Shares** page, or **Share** on a model or route            | `dotc model share create`                          |
| See or revoke your shares | **Shares**, under **Models**; a model or route also lists its shares                 | `dotc model share list`, `dotc model share revoke` |
| Use a friend's model      | **Add from a friend**, next to **Connect upstream**, in **Models**, then **Catalog** | `dotc model share add <share-string>`              |

### Share a model

- Say who it's for, so you can tell your shares apart.
- You get a share string, shown once. Copy it and send it to your friend privately: anyone holding it can use the model until you revoke the share. If you lose it, revoke the share and create a new one.
- A share reaches that one model. Your other models and your console stay out of reach.
- Your friend's requests wake the model like any other request, and can pause other models that share its memory. See [Scheduling](scheduling.md).
- Only models running on your own machines can be shared, not models you connected from elsewhere. While a model is shared, you can't delete its route. Revoke the share first.

A share is **Waiting** until your friend adds it, then **Added**. Open it in **Shares** to see its use or revoke it. Revoking is permanent, and your friend's copy of the model shows as revoked.

### Use a friend's model

1. Paste the share string in **Add from a friend**. It is checked as soon as you paste it, before anything is added. Name the route your tools use for it, or keep the name your friend picked.
2. Use it like any of your models, from **Chat** or from your tools. See [Use it from your tools](#use-it-from-your-tools).

Open the model to see its **Source**: who shared it, whether you're connected, and what it can do, such as its context size and image input. It also shows whether your friend's model is ready, asleep or starting. If the model isn't usable, it says why and what to do, such as asking for a new share string after a revoke.

A request that stays silent for a minute is cut. If your friend's model has to wake up first, the first request can fail; send it again once the model is ready.

Run `dotc model share --help` for the rest.

## Add apps

Apps like Open WebUI and ComfyUI run next to your models and use them. Find them under **Apps**, then **Catalog**, or deploy one from a terminal with `dotc app deploy`. [Apps](apps.md) says how to use each one and what to watch for.

## Add more machines

Got more than one machine? A site can use them all, as long as they can reach each other directly. The first machine is in charge, and the others join it.

To add one, use **Add machine** on the **Machines** page, or `dotc node add`. The machines talk to each other on port 50053, so if there's a firewall or NAT between them, open that port first.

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

Next: [Engines](engines.md).
