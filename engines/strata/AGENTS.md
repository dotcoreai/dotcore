# Strata agentic instructions

## How it is built

* Each release is a pin folder, `releases/<key>/`, named after its catalog release (`strata-<key>`)
  and built as `engines.strata-<key>.docker`. Its `docker-image.pins.json` holds the release's pins,
  passed as build arguments, and its `docker-image.stored.json` holds the per-platform records.
* [`docker-image.nix`](docker-image.nix) selects the build context. The Glimmer-only release uses
  [`Glimmer.Dockerfile`](Glimmer.Dockerfile) and [`start_glimmer.py`](start_glimmer.py). The other
  releases use [`Dockerfile`](Dockerfile) and [`start.py`](start.py). Keep these contexts separate:
  a change to either pair makes only the records for releases that use that pair stale.
* Both contexts use a digest-pinned upstream CUDA image on amd64 and install packages from the
  signed release feed on arm64. The Glimmer-only arm64 image needs only the control and Glimmer
  packages. The bundled engine version can differ from the control package and across platforms.
* Dotcore launches its own wrapper to start a keyless server. For Glimmer, use
  `dotcore-strata-glimmer-start`: it exports the target GGUF's tokenizer into deployment storage
  and takes separate read-only files for DFlash 2 and the vision projector when enabled. Check
  context, parallel requests, prefill chunk, KV precision and the draft window against the
  [adapter and release declarations](../AGENTS.md). The Glimmer path does not grow the request
  limit to fill free memory in full GPU.
* The shared `dotcore-strata-start` wrapper selects the engine from its arguments. The main engine
  reads a GGUF in place or uses a pack with a separate draft layer. The Inkling engine reads a
  single pack or GGUF and refuses main-engine options. The wrapper passes the optional DFlash 2
  drafter through the server environment; without a drafter, drafting is off.
* The shared wrapper packs split GGUF shards with upstream's `terminal/tools/iq_pack.py` without
  converting tensors. Use only files that store tensors as the engine reads them.
* Each Inkling binding selects a separate tokenizer artifact. The wrapper builds the tokenizer from
  its `tokenizer.json` and `chat_template.jinja`, not from the model file or the files next to it.
* The Inkling engine lowers its context to what fits in free GPU memory without failing, and its
  `/health` reports the lowered value, which a request can fill. The wrapper
  turns its host-RAM KV spill and its smaller-chunk start retry off, so an undersized estimate
  shrinks the context or fails. The engine's own lines, such as its auto-sizing line, go to the
  engine log (`/data/strata-engine.log` in the container), not to the container output.

## Update

1. Read the digest of the release's `cuda13` tag:
   `docker buildx imagetools inspect ghcr.io/niko1221/strata:<version>-cuda13`.
2. Verify the exact bytes of `strata-feed-linux-aarch64.json` against the Ed25519 public key
   in `terminal/strata_control/update_keys.json` at the upstream tag. Decode `value` from the
   `.sig` JSON. Prepend hex `302a300506032b6570032100` to the matching decoded public key for DER.
   Verify with `openssl pkeyutl -verify -pubin -keyform DER -rawin`. Stop if verification fails.
   Take the arm64 package URLs and checksums from that feed only.
3. Review the upstream run configuration, server arguments and `/health` against the wrapper that
   the release uses. For the shared wrapper, also check upstream's tokenizer and pack tools and the
   pinned model files. For Glimmer, check tokenizer export from the target GGUF and the loading of
   the optional drafter and projector.
4. In `docker-image.pins.json`, pin the amd64 image digest and verify that image has the expected
   binaries. Use the signed feed's URLs and checksums for the arm64 control and engine packages the
   selected Dockerfile actually installs. Record component versions used in their install paths;
   don't add package pins just to match another release's pin file.
5. Run `just image-store <key>` on x86_64 Linux and GB10 for every release whose selected image
   inputs changed. [Dockerfile images](../../docs/development/images.md#dockerfile-images) explains
   how to collect remote records before the next sync. Run `just dev::docker-images-check` with both
   records present.
6. Declare `catalog/engines/strata-<key>.yaml` with the package path. Follow `bump-engines` for a
   candidate and promotion; keep a Glimmer-only release pinned to its model, not the line default.

## Validate

1. Run `just image-test <key>` on native x86_64 and arm64 Linux for each release with changed image
   inputs. It checks binaries and libraries, the selected wrapper, and a keyless mock server. For
   Glimmer it also verifies the bundled component version and manifest on each platform.
2. Follow `hardware-runs` to qualify the pinned Glimmer release on RTX 5090 and GB10. Check started
   context, reasoning, tool calls, vision with the projector, and actual DFlash 2 draft acceptance.
   Verify each optional file is omitted when its option is off. A passing suite on the line default
   does not qualify the pinned release.
3. For a promotion sample, load the candidate with `just image-load <key>` before measuring. On the
   shared wrapper's Inkling path, verify DFlash 2 is active and the engine's accepted-draft counter
   increases after a bounded request, as in `assert_strata_drafts_accepted` in the NVIDIA Docker
   tests. Confirm conversation parking before attributing growth to idle conversations.
4. For promotion suites, [switch the default before testing](../../.agents/skills/bump-engines/SKILL.md#switch-the-default-before-the-suites).
   Run `just backend::test-nvidia-5090 strata` and `just backend::test-gb10 strata` from the root
   on the matching hosts. Check free memory first.
