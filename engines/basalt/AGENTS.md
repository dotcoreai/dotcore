# Basalt agentic instructions

## How it is built

* Each release is a pin folder, `releases/<key>/`, named after its catalog release (`basalt-<key>`)
  and built as `engines.basalt-<key>.docker`. Its `docker-image.pins.json` holds the source commit
  and hash, and its `docker-image.stored.json` the stored image records.
* [`docker-image.nix`](docker-image.nix) patches the upstream Dockerfile at the pinned commit.
  The pin's `models` field can restrict what CMake builds; the Glimmer-only release builds
  `museglimmer`, while pins without that field use upstream's model selection. Build each Linux
  platform natively: arm64 targets sm_121 (GB10), amd64 targets sm_120.
* The deployment replaces the image entrypoint. Keep the adapter's launch plan and the image's
  launcher in sync: images with `useStorageOwner` run `dotcore-basalt`, which adopts the owner of
  the writable `/data` mount and drops capabilities before starting Basalt under `tini`. Other
  images invoke `tini` directly. Don't assume a fixed user ID can write the node's storage.
* The CUDA base images use tags. Keep the stored records: rebuilding the same source pin can
  produce different image bytes.

## Update

1. Review the pinned upstream Dockerfile, architecture selection, server parser and engine argument
   parser against [`plan.rs`](../../backend/core/src/model/engine/basalt/plan.rs). Basalt rejects
   unknown flags. Check how the final stage installs `tini` and, where used, drops to the storage
   owner.
   * For dense packs such as Glimmer, check the KV precisions, embedded DFlash 2, optional vision,
     and started-context reporting in both memory modes. The dense path does not take expert cache
     settings. Use the [adapter and release declarations](../AGENTS.md) for flags and limits.
   * For routed packs, check the [memory mode contract](../../docs/specs/models.md#memory-modes).
     Test shared pools under concurrent load. Don't require upfront reservation unless the pack
     promises it. Check configured expert limits where supported. Recompute `expertSlotBytes` if the
     pack or engine slot layout changes; the adapter warns when the reported cache differs.
2. Add the release's pin folder, keyed like its catalog release. Set `rev` to the full commit SHA
   and `hash` to a placeholder. Run `just image-store <key>` and use the hash from the mismatch.
   Don't use `nix flake prefetch`: the hash must cover the patched source, not just the upstream tree.
   Put any `CHECK` for an unreleased commit in the catalog release file, not the pin JSON.
3. Run `just image-store <key>` on x86_64 Linux and GB10 to refresh both platform records. See
   [Dockerfile images](../../docs/development/images.md#dockerfile-images) for remote runs.
4. Declare `catalog/engines/basalt-<key>.yaml` with the package path. Follow `bump-engines` for a
   candidate and promotion; keep a Glimmer-only release pinned to its model, not the line default.

## Validate

1. Run `just image-test <key>` on both native platforms. It checks `tini`, server help through the
   release's launcher, and binary dependencies without loading a model. The storage-owner path uses
   a private `/data` bind mount. Only the host-provided `libcuda.so.1` may be missing.
2. For hardware qualification, follow `hardware-runs` on RTX 5090 and GB10. Check free memory and
   verify the deployment resolved the intended release. On Glimmer, check started context and
   exercise reasoning, tools, vision, and actual DFlash 2 draft acceptance. For sizing samples,
   distinguish reserved context from idle conversations, and measure borrowed experts at their
   host-memory plateau.
