# vLLM agentic instructions

## How it is built

* Each release is a pin folder, `releases/<key>/`, named after its catalog release (`vllm-<key>`)
  and built as `engines.vllm-<key>.docker`. Its `docker-image.lock.json` pins the upstream image by
  digest; nothing is built here. The node pulls it on first use or loads its stored image, and never
  pushes it. The release declares the driver floor.
* The one exception: a pinned release that waits on an upstream pull request may layer that pull
  request's file over a pinned upstream image. Its pin folder holds the file and
  `docker-image.pins.json` (the base image's index digest, the file's name, SHA-256 and path in the
  image, and its upstream origin) instead of a lock. The node builds it with
  [`overlay.Dockerfile`](overlay.Dockerfile), which checks the SHA-256. A pin folder holds exactly
  one of the two pin files.
  * Edit these pins by hand, and check the path against each new base image: it names the image's
    Python version.
  * It has no stored image record on purpose: a record would put the multi-GB image in the Nix store
    per platform, so nodes build it locally. Never run `image-lock` on its key.
* Model configurations name the `linux-amd64-cuda` and `linux-arm64-cuda` artifact ids; keep both.
* Nothing here is part of root `just build`, `test` or `check`.
* Shared parameters: [`engines/AGENTS.md`](../AGENTS.md) says where their flags and rules live.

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
3. `just image-lock <key> docker.io/vllm/vllm-openai:<tag> linux/amd64 linux/arm64` adds the release
   folder, keyed like the release id (`v<major>-<minor>-<patch>`); a new folder needs its platforms
   named. If the tag has no index covering both platforms, name each: `linux/amd64=<tag>
   linux/arm64=<arm64 tag>`.
4. Audit the flags the adapter emits (`backend/core/src/model/engine/vllm/plan.rs`) against the
   upstream changes; upstream can also change a default without touching a flag.
   Also check the KV block layout at the new tag: model sizing counts the blocks each request
   holds, and upstream can change block sizes or per-request blocks without a flag change. A
   launch's logged KV capacity in tokens must match what the model's sizing equation predicts.
5. Declare a new release `vllm-v<major>-<minor>-<patch>` with the new `version`, and make it the
   candidate of the `vllm` engine line in `catalog/engine-lines/`; the `bump-engines` skill promotes it.

## Sizing

* Write a rough estimate before launching by context. Compare KV bytes per token with reserved
  bytes divided by logged token capacity. Check logs for cold compilation and FlashInfer tuning.
* Count whole blocks. Each request needs its share of total context plus recurrent state on
  hybrids, one extra block per MTP draft token and any sliding window. Count window blocks for
  batches in flight once across requests.
* Check the layout for each parallelism and draft count, including one request holding the whole
  context for the startup check. Keep the larger of the derived size and the fit. Sliding-window
  logs charge in-flight blocks per request, so reported concurrency can be conservative.

## Validate

1. Bump: On an NVIDIA host: `just image-load <key>`, then from the root
   `just dev::workload::launch <model> <profile> --device nvidia.com/gpu=0 --engine-release-id <release>`
   with a small model; the workload answers a request.
2. Promotion: From the root, run the gated suites of each platform the release declares. They deploy the
   engine from the workspace's development source through its loader, as a node does:
   * linux/amd64: `just backend::test-nvidia` (text, images and tool calls, including forced calls
     to a tool without parameters), then `just backend::test-nvidia-5090` on an idle RTX 5090
   * linux/arm64: `just backend::test-nvidia` and `just backend::test-gb10` on a GB10 host
