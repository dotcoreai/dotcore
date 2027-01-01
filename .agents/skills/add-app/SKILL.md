---
name: add-app
description: Add a new application to the Dotcore master catalog, with the Docker image it runs, from the image folder to a deployed and tested app. Use when asked to add, port or package an app, or to add a new app or engine image.
---

# Add an app

## Context

An application is one YAML file in `catalog/applications/`: a graph of services, each running a Docker image that Nix builds, with its ports, configuration and storage bindings, readiness check and primary endpoint. The neighbouring files are the reference: `n8n.yaml` runs an unmodified upstream image, `hermes.yaml` an image built from a Dockerfile. Their comments show how a service reaches the inference endpoint and other values the site resolves.

Each image has a folder under `apps/` (or `engines/` for an engine image) with a `docker-image.nix`, a `Justfile`, a `README.md` and an `AGENTS.md`. `apps/AGENTS.md` owns the image rules and the folder doc templates, `nix/AGENTS.md` the image derivation rules, and `docs/development/images.md` explains how images are locked, stored and loaded. Platform coverage follows the root "Platform scope" rule unless the user names a narrower target.

## Image packaging

For a new app, follow this section and **App declaration and deployment** below. For a new engine
image, follow this section and use [bump-engines](../bump-engines/SKILL.md#new-engine) for
the adapter, catalog release and qualification. A new release of an existing engine needs a
pin folder, not a new image folder.

1. Check the upstream image, tags, supported platforms, ports, data folders, health endpoint,
   configuration and license. For apps, check login and how the app reaches an OpenAI-compatible
   endpoint.
   * Prefer the unmodified upstream image. Build from a Dockerfile only when the catalog can't express the changes the app or engine needs (a start wrapper, missing tools).
2. Create `apps/<name>/` or `engines/<name>/`. Image names must be unique across both.
   Copy the `Justfile` and follow the `docker-image.nix` of a similar folder.
   * App: see `n8n` for a registry image or `hermes` for a Dockerfile. Recipes take the image name
     from the folder. Add the module to `apps/Justfile`, include it in `image-load` and, if it
     has an `image-test`, in `test`. List it in `appImages` in `flake.nix`.
   * Engine: register the module in `engines/Justfile` and include its image tests where applicable.
     Use [release pin folders](../../../nix/AGENTS.md#docker-images). The flake discovers
     `engines.<release-id>.docker` from those folders.
   * Run a `jj` command so the flake sees the new files.
3. Pin the image from its folder. For engines, pass the release key first. Check
   [host disk](../../../dev/AGENTS.md#host-disk) before each download or image load.
   * Upstream image: `just image-lock <repository>:<tag> linux/amd64 linux/arm64` for an app. For an engine, use its supported platforms. The image package can't evaluate without the lock.
   * Dockerfile image: `just image-store` on a host of each platform (remote hosts follow `dev/AGENTS.md`).
4. Write the folder's `README.md` and `AGENTS.md` and the app or engine guide section and table
   row per [Folder docs](../../../apps/AGENTS.md#folder-docs).
5. Run `just image-load` and, where available, `just image-test` with the release key for engines.
   Record the image source, version, platforms and validation results in the change description.

## App declaration and deployment

1. Write `catalog/applications/<name>.yaml` from the closest neighbour, following `catalog/AGENTS.md`.
   * Reference the package `apps.<name>.docker` with `dockerImage: {}`, and list the platforms the image was pinned for.
   * Bind the inference endpoint and published URLs with resolved values rather than literals, and keep `notes` to what the parameters, storage choices and console don't say; never repeat them.
   * Declare the upstream `license` as `catalog/AGENTS.md` describes.
   * Group related parameters, and put a parameter that only matters when another is on (a login's email and password) behind it. Give every parameter and plain group a `summary` as `catalog/AGENTS.md` describes.
   * Declare `useCases` when the app is the master catalog's app for a use case (one app per use case), and `preferredAccelerators` (vendor names) when it runs best on one vendor's GPUs. Both are advisory metadata.

2. Run `just backend::test` to load the whole catalog.
3. Deploy the app on a development site that runs apps on Docker (`dev/AGENTS.md`), open its
   endpoint and check that it reaches a deployed model. Include the result in the change description.
   If the image fails to start or cannot reach the inference endpoint, pause work on that app and ask
   the user before proceeding with it. Do not improvise workarounds.
