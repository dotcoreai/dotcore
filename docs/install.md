# Installing Dotcore

This guide gets Dotcore running on your first machine. It takes a few minutes, plus a longer build the first time.

## Requirements

|        | Linux (x86_64, arm64)                                                                                                                                        | macOS (Apple Silicon)                                                                                                                                                                    |
| ------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Nix    | [Nix](https://nixos.org/download/), which builds Dotcore, its engines and apps. The installer offers to install it                                           | Same                                                                                                                                                                                     |
| Docker | [Docker Engine](https://docs.docker.com/engine/install/)                                                                                                     | [Docker Desktop](https://docs.docker.com/desktop/setup/install/mac-install/), only for apps. In its Settings > Advanced, allow the default Docker socket                                  |
| GPU    | NVIDIA, with the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html)                     | The Mac's GPU, used directly                                                                                                                                                             |

OrbStack and Colima aren't supported yet. Installed Docker later? [Re-scan the machine](usage.md#re-scan-a-machine).

## Install

Open a terminal and run the installer. It adds Dotcore to your Nix profile and walks you through the rest:

```sh
curl -fsSL https://dotcore.ai/install.sh | sh
```

You get two commands:

- `dotcore` runs the console, the API and your models.
- `dotc` manages your site from the [command line](usage.md#command-line).

## First run

Run `dotcore` to start. The first time, it sets up your site, which is the group of machines Dotcore manages. It also asks which address to listen on, so pick one on a network you trust (more in [Security](#security)).

Once it's up, open the console at the address it prints. **Get started** is the quickest way to your first model.

## Add this machine to a site

Already have a site running on another machine? Don't install this one on its own, or you'll end up with a second site. Instead, go to that site's **Machines** page and use **Add machine**. It gives you the command to run here. See [adding machines](usage.md#add-more-machines).

## Security

Dotcore has no login yet. Anyone who can reach the address you picked during setup can use your models and change your site. Keep it on a network you trust, like your home or office network. [SECURITY.md](../SECURITY.md) has the details.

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
