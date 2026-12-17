# llama.cpp agentic instructions

## How it is built

* Each release is a pin folder, `releases/<key>/`, named after its catalog release
  (`llama-cpp-<key>`) and built as `engines.llama-cpp-<key>`. It holds only pins; the build files
  here read them.
* Linux: the release's `docker-image.lock.json` pins upstream's CUDA image by digest; see
  [`docker-image.nix`](docker-image.nix). The release declares the driver floor.
* macOS: [`package.nix`](package.nix) installs upstream's macOS arm64 release tarball unmodified,
  from the version and hash in the release's `package.lock.json`; rewriting its Mach-O files would
  break their signatures.
* The package builds with the repository flake's nixpkgs, so a root nixpkgs bump can change its
  store path; existing deployments keep the store path they pinned.
* Releases other than the line's default stay for the models that pin them; the `CHECK` comments in
  the `llama-cpp` engine line say why. Release `2026-11-13` (v1.0.0) is kept for Clef Flash: from
  v1.1.0 (#32754), clef's decision head is built for the micro-batch's maximum questions and
  options, so its memory grows with the square of the context.
* Nothing here is part of root `just build`, `test` or `check`.

## Release roles

* Each release has a role in the `llama-cpp` engine line (`catalog/engine-lines/llama-cpp.yaml`, which owns the roles): default, candidate (under evaluation, nobody runs it by default), pinned (kept for the configurations that pin it) or retired (a name only, no folder). The `bump-engines` skill says how a release moves between roles.
* A release in the default, candidate or pinned role has a pin folder; a retired one has none.

## Update

* Target upstream's newest stable release (`v<semver>`), not a nightly. It shares its commit with a
  nightly build tag (`b<build>`): both artifacts are published under that build, and it is the
  release `version` (note the semver in a comment).
* Add a release folder named after the new release's date: `just image-lock <key>
  ghcr.io/ggml-org/llama.cpp@sha256:… linux/amd64 linux/arm64` writes its CUDA lock, and its
  `package.lock.json` takes the build tag and the macOS tarball hash.
* Lock the release's CUDA image by its index digest, never by tag. Images can lag the tarballs, and
  not every nightly gets one.
* The macOS package `version` must equal its release's `version`; the catalog check fails
  otherwise.
* Releases are immutable: declare new ones with the date convention of the existing release files
  (one release holds the CUDA and Metal artifacts), and make the new one the candidate of the
  `llama-cpp` engine line (`catalog/engine-lines/`); the `bump-engines` skill promotes it.
* On each bump, read the `CHECK` comments on the pinned releases in the engine line. Once a release
  sizes clef's decision head by its spans again, test Clef Flash at promotion and re-check sizing
  (`model-sizing` skill), then delete the pinned release's folder and catalog release.

## Sizing

By context, test reserved context at startup with short requests for compute buffers and prompt cache. Use full GPU evidence only when logs confirm every layer stayed on the GPU.

## Validate

* Bump: `just smoke <key>` on a Mac checks the package and the build number it reports.
* Bump: `just image-load <key>` on Linux loads the CUDA image.
* Promotion: The backend's hardware test recipes on each platform in the root "Platform scope":
  `test-nvidia` (NVIDIA hosts), `test-gb10` (GB10) and `test-apple` (Mac).
