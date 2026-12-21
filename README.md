# Dotcore

[![CI](https://github.com/dotcoreai/dotcore/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/dotcoreai/dotcore/actions/workflows/ci.yml)
[![Discord](https://img.shields.io/badge/chat-on%20Discord-5865F2?logo=discord&logoColor=white)](https://discord.gg/5DejjWecd3)

**Local AI, without the setup.**

Dotcore runs AI on hardware you own. Its models come from a vetted catalog, measured on real hardware, so Dotcore knows what fits on your machines before it loads anything. It starts them for you and puts a single endpoint in front of everything.

- **A vetted catalog, measured on real hardware.** See how much memory a model needs and the largest context that fits each machine, before you deploy it.
- **Recommendations for your machines.** Say what you want, such as a chat assistant, coding or images, and **Get started** proposes the models and apps that fit the machines you have, ready to deploy in one step.
- **Pick a model, get a running endpoint.** Dotcore starts it for you, on llama.cpp, vLLM, Strata, oMLX, etc.
- **One endpoint in front of everything.** Call every model through one OpenAI-compatible API. If a deployment is down, requests move to another one.
- **Many machines, working as one.** Start on one machine, then add more.
- **Share models with friends.** Let a friend's Dotcore use one of your models, and use theirs. Sites connect through tailcat tunnels, so there's nothing to set up.
- **Apps next to your models.** Run apps on the same machines, for example Open WebUI for chat or ComfyUI for images.
- **Protected site management.** Create an administrator during setup and sign in to the console. Model calls remain open to anyone who can reach them; see [Security](SECURITY.md).

> [!IMPORTANT]
> Dotcore is in alpha. Expect breaking changes, including to saved sites. Security is best effort for now. See [SECURITY.md](SECURITY.md).

## Quick start

Dotcore runs on Linux (x86_64, arm64) and macOS (Apple Silicon). Models run on NVIDIA GPUs on Linux, or on the GPU of an Apple Silicon Mac. Other accelerators, starting with AMD, are on the [roadmap](#roadmap).

You'll need:

- [Nix](https://nixos.org/download/), which builds Dotcore and the engines on your machine. The installer offers to install it if it's missing.
- Docker:
  - Linux: [Docker Engine](https://docs.docker.com/engine/install/), plus the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html) for NVIDIA GPUs.
  - macOS: [Docker Desktop](https://docs.docker.com/desktop/setup/install/mac-install/).

Run this in a terminal and follow the installer's instructions:

```sh
curl -fsSL https://dotcore.ai/install.sh | sh
```

See [docs/install.md](docs/install.md) for the full steps, then [Run your first model](docs/usage.md#run-your-first-model).

## Roadmap

- **More access controls** Protect model calls and control access for more users and apps.
- **Sizing from more machines** Opt in to share how models perform and how much memory they use on your hardware, so the catalog covers more machines.
- **Memory budget** Set how much GPU memory a model may use, and it fits itself in that.
- **Models across GPUs and machines** Split one model over several GPUs, or several machines.
- **More accelerators** AMD first, then others such as Intel.
- **Binary cache** Prebuilt downloads, so installs don't build everything on your machine.
- **Desktop apps** Manage Dotcore from a native app, not just the web console.
- **Docker all-in-one** Run Dotcore from a single Docker image, with no Nix install. Some trade-offs apply.
- **Windows support**
- **More models, engines and apps** Grow what you can run.

Catalog models are measured on the hardware we test on today. Performance tuning for each machine is still best effort; shared data from more machines will help there.

Have hardware Dotcore doesn't support yet? Get in touch through [Discussions](https://github.com/dotcoreai/dotcore/discussions) and we'll work with you to add it.

## Documentation

- [Installing Dotcore](docs/install.md)
- [Using Dotcore](docs/usage.md)
- [Models](docs/models.md)
- [Engines](docs/engines.md)
- [Scheduling](docs/scheduling.md)
- [Apps](docs/apps.md)
- [Developing Dotcore](docs/development/README.md)
- [Product and architecture](docs/specs/README.md)

## Contributing

Questions, ideas and bug reports go to [Discussions](https://github.com/dotcoreai/dotcore/discussions). Pull requests fix an accepted issue. See [CONTRIBUTING.md](CONTRIBUTING.md).

## You are an agent?

- To install Dotcore, tell your user to run the [install command](#quick-start).
- Once installed, run `dotc --skill` for CLI instructions.
- To contribute to Dotcore, read [AGENTS.md](AGENTS.md).

## Security

Report a vulnerability privately, as described in [SECURITY.md](SECURITY.md).

## License

Copyright 2026 Dotcore Inc. and contributors. Licensed under Apache-2.0, see [LICENSE](LICENSE).
