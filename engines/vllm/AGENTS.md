# vLLM agentic instructions

## How it is built

* Each release is a pin folder, `releases/<key>/`, named after its catalog release (`vllm-<key>`)
  and built as `engines.vllm-<key>.docker`. Its `docker-image.lock.json` pins the upstream image by
  digest; nothing is built here. The node pulls it on first use or loads its stored image, and never
  pushes it. The release declares the driver floor.
* Model configurations name the `linux-amd64-cuda` and `linux-arm64-cuda` artifact ids; keep both.
* Nothing here is part of root `just build`, `test` or `check`.
* Shared parameters: [`engines/AGENTS.md`](../AGENTS.md) says where their flags and rules live.

## Inkling release

* Release `inkling-2-mini` pins upstream's official `vllm/vllm-openai` nightly (the plain
  `nightly-<commit>` tag, never `cu135-nightly`, whose Triton breaks Inkling) by index digest, for
  the models that pin it in the `vllm` engine line.
* The image is a nightly, not a stable release. Its labels carry the source commit
  (`ai.vllm.build.commit`), and the installed vLLM package version carries a short commit prefix.
* Its prebuilt kernels cover datacenter and consumer Blackwell (`TORCH_CUDA_ARCH_LIST` in the image
  config), and a model whose kernels are missing for a card fails with `no kernel image is
  available for execution on the device`; the models pinned to this release are the ones known to
  run on it.
* The release is temporary. Its `CHECK` comments say which upstream release it waits for. Once a
  stable image runs the same models and passes the same qualification, move the models to the stable
  release, then delete its pin folder and its catalog release.
* To update it while no stable release runs its models:
  1. Pick the newest plain `nightly-<commit>` tag on Docker Hub (both architectures published) whose
     commit contains vLLM PR #69028, for example with the GitHub compare API from merge commit
     `ab18334`, and lock its index digest, not the tag:
     `just image-lock inkling-2-mini docker.io/vllm/vllm-openai@sha256:… linux/amd64 linux/arm64`.
  2. Confirm each platform's `CUDA_VERSION` and `NVIDIA_REQUIRE_CUDA` and the vLLM build inside, as
     "Update" steps 1 and 2 do, and audit the adapter and KV block layout as step 4 does.
  3. Set the release's `version` to that vLLM build, with the measured driver floors.

## Release roles

* Each release has a role in the `vllm` engine line (`catalog/engine-lines/vllm.yaml`, which owns the roles): default, candidate (under evaluation, nobody runs it by default), pinned (kept for the configurations that pin it) or retired (a name only, no folder). The `bump-engines` skill says how a release moves between roles.
* A release in the default, candidate or pinned role has a pin folder; a retired one has none.

## Update

1. Pick a stable release tag. Use the unsuffixed `v<version>` tag, a CUDA 13 build. Confirm from the
   image config, not the name:
   `docker buildx imagetools inspect --format '{{json .Image}}' vllm/vllm-openai:<tag>`
   (`CUDA_VERSION`, `NVIDIA_REQUIRE_CUDA` per platform).
2. Confirm the vLLM version inside (development builds report `0.1.dev…`):
   `docker run --rm --entrypoint python3 vllm/vllm-openai:<tag> -c 'import vllm; print(vllm.__version__)'`.
3. `just image-lock <key> docker.io/vllm/vllm-openai:<tag>` adds the release folder, keyed like the
   release id (`v<major>-<minor>-<patch>`). If the tag has no index covering both platforms, name
   each: `linux/amd64=<tag> linux/arm64=<arm64 tag>`.
4. Audit the flags the adapter emits (`backend/core/src/model/engine/vllm/plan.rs`) against the
   upstream changes; upstream can also change a default without touching a flag.
   Also check the KV block layout at the new tag: model sizing counts the blocks each request
   holds, and upstream can change block sizes or per-request blocks without a flag change. A
   launch's logged KV capacity in tokens must match what the model's sizing equation predicts.
5. Declare a new release `vllm-v<major>-<minor>-<patch>` with the new `version`, and make it the
   candidate of the `vllm` engine line in `catalog/engine-lines/`; the `bump-engines` skill promotes it.

## Validate

1. On an NVIDIA host: `just image-load <key>`, then from the root
   `just dev::workload-launch <model> <profile> --device nvidia.com/gpu=0` with a small model
   running the new release; the workload answers a request.
2. From the root, run the gated suites of each platform the release declares. They deploy the
   engine from the workspace's development source through its loader, as a node does:
   * linux/amd64: `just backend::test-nvidia` (text, images and tool calls, including forced calls
     to a tool without parameters), then `just backend::test-nvidia-5090` on an idle RTX 5090
   * linux/arm64: `just backend::test-nvidia` and `just backend::test-gb10` on a GB10 host
