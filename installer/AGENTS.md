# Installer agentic instructions

`install.sh` takes a Linux or macOS host from no Dotcore to a running node: it checks Docker and
Nix, adds Dotcore to the user's Nix profile, then explains how to start it. With `--add-share` it
also adds a friend's shared model, skipping the install when the installed Dotcore can already add
it. `install.sh uninstall` removes it again. [Installing Dotcore](../docs/install.md) is the user
guide; `just --list installer` lists the recipes.

## Script rules

- POSIX `sh` only: `curl | sh` runs under dash on Ubuntu, and macOS ships bash 3.2. Run
  `just installer::check` (shellcheck as `sh`) after every change.
- Keep all logic in functions and call `main "$@"` on the last line, so a partly downloaded script
  runs nothing.
- Prompts read from and write to `/dev/tty`: stdin is the script itself when piped from `curl`.
- Never print environment values.
- The share string is a secret: keep it in a variable, never print it or put it in another
  command's arguments, and write its private file only right before the hand-over. The cleanup
  traps set in `main` delete it on every exit; don't clear or replace them, since dash skips the
  EXIT trap on a signal with no trap.
- The installer probes `dotcore --help` for `--add-share-file`; the launcher's package tests and
  this folder's fake `dotcore` assert that literal.
- The installer only checks Docker. It never installs Docker, NVIDIA drivers or toolkits.
- Uninstall deletes the site only through `dotc site delete` or `dotc node leave`, which also
  remove the site's containers and native workloads, then offers `dotc gc` for the images the
  site used, before the downloads folder it reads. It removes the profile entry last because it
  holds `dotc`. It never removes the Nix store or Nix.

## Testing

- Never run a real install or uninstall against the user's own Nix profile or site. Run the
  installer regression cases with `just installer::test` (or `just installer::check`). They drive
  the real `install.sh` in a pseudo-terminal inside a throwaway `HOME` with a curated PATH: fake
  `nix`, `uname` and `pgrep`, fake bundles whose `dotc` and `dotcore` record their arguments and
  the share file they got, and real `curl` against a fake site manager on a free local port and a
  fake Unix socket. They stop before anything else is mutated. A real `nix profile add` is safe
  only with a throwaway `HOME`.
- A fake `uname` proves the probe takes a platform branch, never the real platform. End-to-end
  installs are checked by hand on a real host of each platform.
- A run from this repository's shell offers to use the environment's own `dotc` and `dotcore`
  instead of installing. Pick install only with a throwaway `HOME`, or stop and run the installer
  by path from a clean shell.
