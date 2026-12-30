# Installing Dotcore

This guide gets Dotcore running on your first machine. It takes a few minutes, plus a longer build the first time.

## Requirements

|        | Linux (x86_64, arm64)                                                                                                                    | macOS (Apple Silicon)                                                                                                                                    |
| ------ | ---------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Nix    | [Nix](https://nixos.org/download/), which builds Dotcore, its engines and apps. The installer offers to install it                       | Same                                                                                                                                                     |
| Docker | [Docker Engine](https://docs.docker.com/engine/install/)                                                                                 | [Docker Desktop](https://docs.docker.com/desktop/setup/install/mac-install/), only for apps. In its Settings > Advanced, allow the default Docker socket |
| GPU    | NVIDIA, with the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html) | The Mac's GPU, used directly                                                                                                                             |

OrbStack and Colima aren't supported yet. Installed Docker later? [Re-scan the machine](usage.md#re-scan-a-machine).

## Install

Open a terminal and run the installer. It adds Dotcore to your Nix profile and walks you through the rest:

```sh
curl -fsSL https://dotcore.ai/install.sh | sh
```

Did a friend send you a command with a shared model? It installs Dotcore if needed and adds the model. See [Use a friend's model](models.md#use-a-friends-model).

You get two commands:

- `dotcore` runs the console, the API and your models.
- `dotc` manages your site from the [command line](usage.md#command-line).

## First run

Run `dotcore` to set up and start your site, the group of machines Dotcore manages. **By default, anyone who can reach the site can manage it and use its models.** Choose an address on a trusted network.

To require sign-in from the start, run `dotcore --auth` instead. The wizard asks you to create an administrator. If the site is already open, this command stops before starting it. [Enable sign-in](#security) on the stopped site first.

If your site predates sign-in, choose whether to start without authentication. You can also run
`dotcore --no-auth` to save that choice. This keeps your deployments and never disables an existing
administrator. If you expected a protected site, restore your account instead.

Open the console at the address it prints. **Get started** is the quickest way to your first model.

## Add this machine to a site

Already have a site running on another machine? Don't install this one on its own, or you'll end up with a second site. Instead, go to that site's **Machines** page and use **Add machine**. It gives you the command to run here and, separately, a join token to paste when asked. See [adding machines](usage.md#add-more-machines).

## Security

With authentication enabled, sign in to manage your site. The console uses your session to call models. Other tools need an [API key](usage.md#use-it-from-your-tools). Plain HTTP does not encrypt your password, key or other traffic. Use a trusted network or provide HTTPS through a trusted proxy. See [Security](../SECURITY.md).

To reset the administrator password, stop the site and run `dotc site administrator` on the machine that hosts it. This ends every session but keeps your API keys. You can also use this command to enable sign-in on a site created without it.

If the administrator account is missing or damaged, the same command recreates it without removing your deployments. **Recreating the account revokes its API keys.** After restarting the site, create replacement keys for your tools. Apps keep their keys. API keys created while sign-in was disabled also keep working.

**Reset creates a new site and leaves it open by default**, even if the old site required sign-in. Use `dotc site reset --auth` to protect the replacement. For scripted creation or reset, `--administrator-password-stdin` enables authentication. The saved choice survives restarts and upgrades.

### Reverse proxy

To reach the console and management API through your own proxy, set `DOTCORE_PROXY_ORIGINS=https://console.example.org` in the environment that starts Dotcore, then restart it. Separate multiple addresses with commas. Use HTTP or HTTPS, a lowercase hostname or IPv4 address, and the port if nonstandard. Leave out paths and trailing slashes.

Forward the whole site to Dotcore's public port. Preserve the original `Host` and browser `Origin`. The proxy must enforce HTTPS and accept only hostnames you control.

**Inference only:** Point your client at the proxy's `/v1` URL. No address registration is needed. Send POST requests with `Content-Type: application/json`.

A website could use a browser on your network to call anonymous routes through DNS rebinding. This includes routes you open on a protected site. To restrict hostnames, enforce them at the proxy and block direct access to Dotcore's ports. Require credentials on routes where unwanted use could cost you money.

**Restrict access before a reset.** The proxy setting survives, but an ordinary reset turns off sign-in. Anyone who can reach the site can then manage it. Use `dotc site reset --auth` to keep the replacement protected.

## Update

To update, run the [install command](#install) again and choose to update. If you want a clean slate, choose to reinstall instead. Until the first stable release, an update can break your saved site.

## Data folders

Dotcore keeps its files in two places:

- Your site lives in `~/.local/state/dotcore/site`. It holds the site's settings, keys and app data.
- Downloads, such as model weights, go to `~/.cache/dotcore`. You can delete them, they'll be downloaded again when needed.

## Uninstall

Stop `dotcore`, then run:

```sh
curl -fsSL https://dotcore.ai/install.sh | sh -s -- uninstall
```

## Install without the installer

If you'd rather skip the installer, enable flakes in Nix (`experimental-features = nix-command flakes` in `~/.config/nix/nix.conf`), then add Dotcore to your Nix profile yourself and start it. Before Nix 2.30, use `nix profile install`:

```sh
nix profile add github:dotcoreai/dotcore
dotcore
```

---

Next: [Using Dotcore](usage.md).
