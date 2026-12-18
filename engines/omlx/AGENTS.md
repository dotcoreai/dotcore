# oMLX agentic instructions

## How it is built

* Each release is a pin folder, `releases/<key>/`, named after its catalog release (`omlx-<key>`)
  and built as `engines.omlx-<key>.native`. Its `package.lock.json` holds the version and DMG hash.
* [`package.nix`](package.nix) installs upstream's macOS 26-27 release app unmodified; rewriting its
  Mach-O files would break their signatures. It is unpacked with `7zz`, since `undmg` can't read
  the image.
* [`launcher.py`](launcher.py) is the package launcher, installed as `bin/omlx-launcher` and run by
  the bundle's Python. Adapters emit plain flags only; the launcher writes oMLX's settings files
  into the workload's working directory, links the model snapshot, sets the environment and execs
  the server. Its flags are `--help`; keep every oMLX quirk here or in the adapter.
* The package builds with the repository flake's nixpkgs.
* Nothing here is part of root `just build`, `test` or `check`.

## Memory modes

* oMLX takes a whole-process memory ceiling, not a context pool, and only caps each request's
  context. The [models spec](../../docs/specs/models.md#memory-modes) holds what each memory mode
  gives it.

## macOS floor

* The pinned release is the macOS 26-27 build and the launcher refuses to start below macOS 26.
  Artifact selectors carry no OS version, so only one build can be pinned.
* Moving the floor means a different upstream build: change the DMG name in `package.nix`, the
  launcher's default minimum, and every doc that names macOS 26.

## Release roles

* Each release has a role in the `omlx` engine line (`catalog/engine-lines/omlx.yaml`, which owns the roles): default, candidate (under evaluation, nobody runs it by default), pinned (kept for the configurations that pin it) or retired (a name only, no folder). The `bump-engines` skill says how a release moves between roles.
* A release in the default, candidate or pinned role has a pin folder; a retired one has none.

## Update

* Take upstream's newest stable release that still publishes a `macos26-27` DMG.
* Add a release folder keyed like the release id (`0-8-5`) with the new `version` and DMG `hash`;
  the version must equal the catalog release's version (the catalog check fails otherwise).
* At promotion, check the candidate on a Mac under a cleared environment from an empty
  directory like Dotcore's launcher: the server starts and `/health` turns healthy, a chat request
  streams, a too-long prompt returns `context_length_exceeded`, and no file is written outside
  the working directory.
* Check that the settings keys and server flags the launcher writes still exist in the new
  release, and that `ssd_cache_max_size` must still be positive.
* Releases are immutable: declare the new one in `catalog/engines/omlx-<key>.yaml` and make it the
  candidate of the `omlx` engine line (`catalog/engine-lines/`); the `bump-engines` skill promotes it.
* A bump leaves the batch-change spike, the refusal margin and the refusal forms to the promotion.

## Promote

Run these on a Mac with the candidate, besides the `bump-engines` skill's promotion steps. They
need a forced low memory ceiling, so keep them short and never run a long full-load test on a
personal laptop.

* Re-measure the batch-change spike: oMLX's footprint passes its ceiling for a fraction of a second
  when a request joins or leaves the running batch. Run several requests with long prompts, under a
  forced low ceiling and well under one, and compare each spike to the KV cache the running
  requests hold. Each oMLX configuration derives a reserve per token of context for it, and the
  adapter sets the ceiling to the estimate less that reserve
  (`backend/core/src/model/engine/omlx/plan.rs`).
* Sample `phys_footprint` of the whole process tree every 0.1 s: the spikes last 0.1 to 0.4 s, so
  1 s sampling misses them.
* Re-check the refusal margin: oMLX refuses a prompt that would cross a share of its ceiling (an
  upstream setting to re-check at the candidate's release), and each model's estimate must still
  cover its engine memory and prompt cache under that share and the reserve.
* A promotion changes neither the adapter nor any catalog sizing. A smaller spike is margin: leave
  it. A spike above the reserve, or a refusal margin that no longer holds, holds the candidate:
  report the measurements, and a `model-sizing` task updates the reserves and the sizing before the
  release is promoted.
* Re-check the memory guard's refusal forms (HTTP 400 and the in-stream error frame) and the
  adapter's error classification.

## Sizing

Use the short low-ceiling checks above for growth under load.

## Validate

* Bump: `just smoke <key>` on a Mac checks the package version, the launcher's generated settings and its
  macOS refusal. It loads no model.
* Promotion: The backend's `test-apple` recipe on a Mac, in the root "Platform scope".
