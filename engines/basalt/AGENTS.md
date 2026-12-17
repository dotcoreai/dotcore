# Basalt agentic instructions

## How it is built

* Each release is a pin folder, `releases/<key>/`, named after its catalog release (`basalt-<key>`)
  and built as `engines.basalt-<key>.docker`. Its `docker-image.pins.json` holds the source commit
  and hash, and its `docker-image.stored.json` the stored image records.
* [`docker-image.nix`](docker-image.nix) builds upstream's own Dockerfile at a release's commit; no
  Dockerfile is vendored here. The pin is a release tag's commit. JSON holds no comments, so an
  unreleased `main` commit's `CHECK` goes in its catalog release file.
* Upstream's CMake compiles for one chip per build: sm_121 on arm64 (GB10), sm_120 elsewhere. Each
  platform therefore needs its own build, on its own architecture. Every model is built in
  (upstream's `BASALT_MODELS=all` default).
* Upstream's image has no init process, and `basalt serve` runs the native engine as a child, so
  the deployment's command runs under `tini`. The recipe appends one `RUN` that installs it to the
  final stage of upstream's Dockerfile instead of vendoring a Dockerfile. The deployment replaces
  upstream's entrypoint.
* The CUDA base images are tag-pinned, so one commit can build different bytes over time; a
  deployment keeps the loader store path it pinned.
* The image is never pushed; its recipes are not part of root `just build`, `test` or `check`
  (heavy, GPU-specific build).
* Shared parameters: [`engines/AGENTS.md`](../AGENTS.md) says where their flags and rules live.

## Release roles

* Each release has a role in the `basalt` engine line (`catalog/engine-lines/basalt.yaml`, which
  owns the roles); the `bump-engines` skill says how a release moves between roles.
* A release in the default, candidate or pinned role has a pin folder; a retired one has none.

## Update

1. Review upstream changes since the pin: `Dockerfile` (its final stage must still end in a layer
   where `apt-get` works), `cmake/target_arch.cmake`, `serve/config.py` (`build_parser`),
   `src/program/cli/arguments.cpp`. Basalt rejects unknown flags, so a renamed flag fails startup.
   * By context the adapter bounds Basalt's memory with flags upstream documents only in its
     source and model notes. Re-check at the new pin that `--expert-cache N` still starts exactly
     N slots or stops, and that `--vram-elastic` still backs every request's whole context from
     the start instead of growing the context pool after it.
   * A configuration's `expertSlotBytes` is its pack's largest expert, padded as Basalt lays out
     its slots. Recompute it when the engine's slot layout or the model's pack changes; a
     by-context start logs a warning when the cache Basalt reports differs.
   * A force-pushed upstream branch can drop the pinned commit; pick one that still exists.
   * When a release has the models this repository needs, pin its tag and remove the `CHECK`.
2. Add a release folder keyed like the release id (`0-7-3`, or the short SHA for an unreleased
   commit) with a `docker-image.pins.json`: set `rev` to the full 40-character SHA and `hash` to a
   fake one, then build `engines.basalt-<key>.docker` and copy the hash from the mismatch error.
   Don't use `nix flake prefetch`: the recipe's `postFetch` appends the `tini` layer, so the real
   hash differs, and with the prefetch hash Nix silently reuses the plain source and builds an
   image without `tini`.
3. `just image-store <key>` on an x86_64 Linux host and on a GB10 host: each updates its platform's
   entry in the release's `docker-image.stored.json`; commit both. See
   [Dockerfile images](../../docs/development/images.md#dockerfile-images) for remote runs.
4. Declare the release in `catalog/engines/basalt-<key>.yaml`, with its id (`basalt-<version>` with
   dashes, such as `basalt-0-7-3`, or `basalt-<short-sha>` for an unreleased commit), version and
   package path, and make it the candidate of the `basalt` engine line (`catalog/engine-lines/`);
   the `bump-engines` skill promotes it.

## Sizing

Distinguish context reserved at startup from idle conversations that grow with use. Bound the host copy of borrowed experts at its plateau.

## Validate

1. Bump: `just image-test <key>` on both platforms: `tini` and `basalt serve --help` run without a GPU. It
   cannot start the engine (that needs `libcuda.so.1` from a GPU host).
2. Bump: Run `ldd` on the binaries in `/opt/basalt/bin` inside the image: `libcuda.so.1` is the only
   library allowed to be missing.
3. Promotion: From the root, through `just dev::remote::run` for the GB10: deploy a Basalt model on an RTX
   5090 and on a GB10. Check the host's free memory first.
