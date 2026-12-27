# ninfer agentic instructions

## How it is built

* Each release is a pin folder, `releases/<key>/`, named after its catalog release (`ninfer-<key>`)
  and built as `engines.ninfer-<key>.docker`. Its `docker-image.pins.json` holds the source commit
  and hash, and its `docker-image.stored.json` the stored image record.
* [`docker-image.nix`](docker-image.nix) builds upstream's own Dockerfile at a release's commit; no
  Dockerfile is vendored here. It targets `sm_120a`, and the package exists only for
  `x86_64-linux`.
* The `nvidia-gb202` hardware class lists, by reported GPU name, the cards that build runs on. A
  card joins ninfer only through that list; GPU memory alone never qualifies it.
* The node loads the stored image when it has one, otherwise builds it locally. The build pulls the
  public `nvidia/cuda:13.1.2-devel-ubuntu24.04` and `-runtime-ubuntu24.04` images and the source
  from GitHub.
* A present build of the same recipe is reused. To force a rebuild when no stored image exists,
  remove its source tag (`dotcore-nix/ninfer-<key>:<recipe hash>`); with a stored image, the load
  copies it instead.
* The CUDA base images are tag-pinned, so one commit can build different bytes over time; a
  deployment keeps the loader store path it pinned.
* The image is never pushed; its recipes are not part of root `just build`, `test` or `check`
  (heavy, GPU-specific build).
* Shared parameters: [`engines/AGENTS.md`](../AGENTS.md) says where their flags and rules live.

## Release roles

* Each release has a role in the `ninfer` engine line (`catalog/engine-lines/ninfer.yaml`, which
  owns the roles); the `bump-engines` skill says how a release moves between roles.
* A release in the default, candidate or pinned role has a pin folder; a retired one has none.

## Update

1. Review upstream changes since the pin: the Dockerfile, `CMakeLists.txt`,
   `cmake/Dependencies.cmake`, the flag schema in `src/product/config/schema.cpp`,
   `docs/startup-configuration.md`. ninfer rejects unknown flags, so a renamed flag fails startup.
   * A force-pushed upstream branch can drop the pinned commit; pick one that still exists.
   * The adapter sizes the device context pool in bytes from the configuration's pool record
     sizes. Check them against upstream's pool layout (`src/core/context_pool.cpp` and the model's
     state and KV layout) when it changes.
2. Add a release folder keyed by the short SHA (`10fed7e`) with a `docker-image.pins.json`: `rev`
   is the full 40-character SHA and `hash` comes from `nix flake prefetch
   github:Neroued/ninfer/<sha>`.
3. `just image-store <key>` on an x86_64 Linux host: it updates the `linux/amd64` entry of the
   release's `docker-image.stored.json`; commit it.
4. Declare the release in `catalog/engines/ninfer-<key>.yaml`, with its id (`ninfer-<short-sha>`),
   version and package path, and make it the candidate of the `ninfer` engine line
   (`catalog/engine-lines/`); the `bump-engines` skill promotes it.

## Sizing

Check full parallel capacity only if the pool layout or reported capacity changed.

## Validate

1. Bump: `just image-test <key>`: prints the absolute `ninfer-serve` path and checks it is executable. It
   cannot launch it (that needs `libcuda.so.1` from a GPU host).
2. Bump: Run `ldd` on `ninfer-serve` inside the image: `libcuda.so.1` is the only library allowed to be
   missing.
3. Promotion: Launch the profile with `just dev::workload::launch` and the custom argument token
   `--log-level=debug`, and read its startup `context` lines with `dotc dev workload logs`: the
   block size must equal the configuration's state record size, and the device pool size must
   equal the context capacity the adapter passes. The `KV ~` token count is ninfer's own estimate
   and reads below the total context, since it counts a state block per context, so check capacity
   under load only for a changed layout or capacity: every parallel request at full context must run
   without pausing.
4. Promotion: `just backend::test-nvidia-5090` on an RTX 5090 that no other workload uses (from the root)
   deploys the engine from the workspace's development source through its loader and serves the
   profile. It needs the profile's `.ninfer` artifact in the shared cache and about 32 GB of free
   GPU memory.
