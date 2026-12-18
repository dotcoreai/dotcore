# Strata agentic instructions

## How it is built

* Each release is a pin folder, `releases/<key>/`, named after its catalog release (`strata-<key>`)
  and built as `engines.strata-<key>.docker`. Its `docker-image.pins.json` holds the release's pins,
  which the build passes to the shared [`Dockerfile`](Dockerfile) as build arguments, and its
  `docker-image.stored.json` the stored image records.
* The `Dockerfile` has a stage per platform: linux/amd64 is upstream's CUDA 13 image pinned by
  digest; linux/arm64 is upstream's signed control and engine packages on Ubuntu. Both run the same
  release, so they bump together. Every release shares the `Dockerfile` and [`start.py`](start.py),
  so a change to either makes every release's stored records stale.
* Upstream's entrypoint always turns an API key on, so the deployment's command is our wrapper,
  `start.py` (`dotcore-strata-start --help`). The adapter owns which arguments it gets.
* The wrapper has three engine paths, picked by its arguments, never guessed from the files. On
  the main engine: a single GGUF read in place, and a pack with a separate draft layer. With
  `--inkling`, the Inkling engine (`strata-inkling`) reads one Inkling model file in place, a
  ready-made pack or a GGUF, the same way; the main engine's options are refused there.
* The Inkling engine drafts only with DFlash 2, a separate drafter file the adapter passes while
  the deployment's switch is on. The server finds it through `STRATA_INK_DFLASH2` in its own
  environment, so the wrapper sets that before it starts the server; without the file, drafting is
  off.
* It packs split GGUF shards with upstream's `terminal/tools/iq_pack.py` without converting
  tensors, so it only takes files that store them as the engine reads them (ISTA-DASLab's GSQ-RCO
  files do, Unsloth's don't). It doesn't use upstream's converting mode, which needs the GGUF
  library both images ship in `terminal/third_party/strata-gguf-py`.
* The Inkling tokenizer is built from the `tokenizer.json` and `chat_template.jinja` of a separate
  tokenizer artifact, which every Inkling binding selects; the wrapper never looks beside the model
  file. Reading it from a pack needs a zstd module the image's Python lacks, and the GGUF
  repositories ship no tokenizer files.
* The Inkling engine lowers its context to what fits in free GPU memory without failing, and its
  `/health` reports the lowered value, which a request can fill. The wrapper
  turns its host-RAM KV spill and its smaller-chunk start retry off, so an undersized estimate
  shrinks the context or fails. The engine's own lines, such as its auto-sizing line, go to the
  engine log (`/data/strata-engine.log` in the container), not to the container output.
* Nothing here is part of root `just build`, `test` or `check`.
* Shared parameters: [`engines/AGENTS.md`](../AGENTS.md) says where their flags and rules live.

## Release roles

* Each release has a role in the `strata` engine line (`catalog/engine-lines/strata.yaml`, which
  owns the roles); the `bump-engines` skill says how a release moves between roles.
* A release in the default, candidate or pinned role has a pin folder; a retired one has none.

## Update

1. Read the digest of the release's `cuda13` tag:
   `docker buildx imagetools inspect ghcr.io/niko1221/strata:<version>-cuda13`.
2. Verify the release's `strata-feed-linux-aarch64.json` Ed25519 signature against the key in
   upstream's `terminal/strata_control/update_keys.json` (`nix run nixpkgs#openssl -- pkeyutl -verify -pubin -keyform DER -rawin` over the
   feed's exact bytes and its `.sig` file, since the dev shell has no `openssl`; or upstream's `tools/docker/fetch-engines.py`). The
   `.sig` file is JSON with the base64 signature in `value`; the key's raw bytes need the Ed25519
   DER prefix `302a300506032b6570032100` to form a PEM. A failing feed stops the bump. Take the arm64 package names and
   hashes from the verified feed only.
3. Review the upstream changes the wrapper depends on: the run configuration `setup.py` and
   `terminal/strata_control/setup_config.py` write for each engine path (`install_inkling2` for
   Inkling), `terminal/serve/server.py`'s arguments and `/health`, `terminal/serve/inkling_kind.py`,
   `terminal/tools/strata_tokenizer.py`, `terminal/tools/inkling_tokenizer.py`,
   `terminal/tools/iq_pack.py` and its `native_experts.txt`, the image's paths, data files and
   environment, and the pinned model files, including the Inkling packs' Hugging Face revision (a
   changed digest means a new artifact).
4. Add a release folder keyed like the release id (`0-2-31`) with a `docker-image.pins.json`
   holding the amd64 image digest and the arm64 packages (control, engine and the
   `strata-inkling` shape engine): their URLs, checksums and engine versions, together. The
   engine versions name the arm64 folders, which match the amd64 image's under `components/`.
   Copy the current default's file for the argument names; a new argument needs a matching `ARG`
   in the `Dockerfile`.
5. Run `just image-store <key>` on an x86_64 Linux host and on a GB10 host and commit both records;
   see [Dockerfile images](../../docs/development/images.md#dockerfile-images) for remote runs. A
   `Dockerfile` or `start.py` change does the same for every release. A remote
   `just dev::remote::run` leaves its record in the remote workspace, and the next run's sync
   overwrites it: copy its `linux/arm64` entry into the local file right away, then run
   `just dev::docker-images-check`.
6. Declare the release in `catalog/engines/strata-<key>.yaml`, with its package path, and make it
   the candidate of the `strata` engine line (`catalog/engine-lines/`); the `bump-engines` skill
   promotes it.

## Sizing

For a promotion sample, load the candidate with `just engines::strata::image-load <key>` on the host
before measuring. When DFlash 2 is enabled, check it during one of the two requests:
* Read `GET /metrics` on the engine endpoint before the request. Use a predictable prompt such
  as counting from 1 to 60 separated by spaces, temperature zero and bounded output.
* After the response, wait within the deadline for `totals.drafts_accepted` to increase.
  Require `engine.drafting` to be `dflash2` and reject a `DFlash 2 not loaded` note.
  See `assert_strata_drafts_accepted` in the backend's NVIDIA Docker tests.

To measure idle conversation memory, switch conversations and verify parking in metrics before attributing growth.

## Validate

1. Bump: `just image-test <key>` on both platforms: the wrapper's refusals, its run configuration for each
   model file layout ([`test_start.py`](test_start.py)), then the keyless mock engine.
2. Promotion: [Switch the default before the suites](../../.agents/skills/bump-engines/SKILL.md#switch-the-default-before-the-suites).
   From the root, through `just dev::remote::run`: `just backend::test-nvidia-5090 strata` and
   `just backend::test-gb10 strata`. Check the host's free memory first; the tests need it.
