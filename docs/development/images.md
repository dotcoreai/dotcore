# Images

Every Docker image the catalog uses is built by Nix. Each one has a folder under `apps/` or `engines/` with a `docker-image.nix` and a `Justfile`. [Engines](../engines.md) and [Apps](../apps.md) say what to know when using it, and the folder's `AGENTS.md` how to update and test the image. The `add-app` skill in `.agents/skills/` says how to add one.

Each image is a `just` module, such as `apps::open-webui`; `just --list apps` and `just --list engines` show their names, and `just --list <module>` an image's recipes. An engine has one module whose recipes take the release key, such as `just engines::vllm::image-load v0-35-0`; each release is a folder under the engine's `releases/`. The common ones, written for an `<image>` module:

- `just <image>::image-load` loads the image into Docker.
- `just <image>::image-info` shows what it is pinned to.
- `just <image>::image-lock <repository>:<tag>` moves an upstream image to a new tag.
- `just <image>::image-store` stores a Dockerfile image for other machines to copy. See [Dockerfile images](#dockerfile-images).

## Upstream images

An upstream image is pinned in `docker-image.lock.json`, per platform, in the image's folder or, for an engine, in the release's folder under `releases/`. Change it only with `image-lock`, never by hand.

## Dockerfile images

A Dockerfile image is built from a pinned source. `image-store` builds it with Docker on this machine, saves it into the Nix store, and records its hash for this platform in `docker-image.stored.json`, in the image's folder or, for an engine, in the release's folder. Other machines then get that copy from a binary cache instead of building it.

- After changing a Dockerfile image's inputs, run `image-store` on an x86_64 Linux machine and on an arm64 one (a Mac works), and commit both records. A [remote host](remote-hosts.md) can run it for you; copy its record into your checkout before the next remote run, whose sync replaces it.
- Until then, `just check` fails and loads fall back to a local build.
- Local builds can take long, such as ninfer's CUDA build, and give each machine different bytes.

## How a load works

A node loads an image when it prepares a deployment. It uses the first of these that works:

1. The image already in Docker.
2. The stored image, from the Nix store or a binary cache.
3. The upstream image, pulled by digest, or a local build of the Dockerfile.

Images load as `linux/amd64` on x86_64 Linux and `linux/arm64` on arm64 Linux and macOS.

## Nix artifacts from your checkout

In a development checkout, engines and apps are built from the checkout itself. A node only sees files that version control tracks, so run any `jj` command after adding a file.

## Nix artifacts from another repository

A site or development catalog may point a Nix artifact at a locked revision of any GitHub flake. The flake exposes the package as `legacyPackages.<system>.<package>`, an image package follows the loader conventions of [`nix/docker-images/`](../../nix/docker-images/) (a `docker-image-<name>` loader), and the catalog entry lists each system's store path, printed by `nix eval --raw <flake>#legacyPackages.<system>.<package>.outPath`.

## Disk use

- A stored image takes space twice, in the Nix store and in Docker. CUDA images take 10 to 20 GB each.
- `image-store` keeps its stored image from garbage collection until `just dev::clean` runs in that checkout or the checkout is removed, a remote host's workspace included. A new `image-store` of the same image in the same checkout replaces the previous one.
- Once a stored image is gone, a load builds it again locally, which can take an hour for CUDA images. Run `image-store` from a checkout you keep to keep it longer.

To reclaim disk, start with [Free disk space](../usage.md#free-disk-space). In development, also know that:

- `dotc gc` counts an image you loaded by hand with `image-load` as unused.
- `docker buildx prune` clears Docker's build cache.

## Troubleshooting

- If a load says the image doesn't match its platform or identity, remove it with `docker image rm <reference>`, using the reference from `image-info`, then load again.
- If a load can't reach Docker, check `DOCKER_HOST` and `docker context ls`.
