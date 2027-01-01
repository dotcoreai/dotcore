# Exploratory launch

Standalone launch and inspect do not record successful measurements. Use them only for diagnostics. The examples use NVIDIA on Linux. On a Mac use `--runtime native` instead of the NVIDIA device and skip the NVIDIA recorder.

1. Keep handles, markers and logs in a run directory under the workspace's `.scratch/hardware-runs/`. Remotely, run `just dev::remote::sync <host>` first, then `just dev::remote::exec <host> pwd` for the remote root. Pick a fresh scope and unused absolute handle and marker paths. Check free memory before launch.
2. Run `dotc dev workload launch --model-id <model> --profile-id <profile> --device nvidia.com/gpu=0 --runtime-scope <scope> --handle <path>`. The calling skill supplies binding, release, memory mode and settings. On a remote host use `just dev::remote::run <host> dev::workload::launch <model> <profile> ...` with the same remaining flags.
3. Require a successful launch result. Save the JSON `payload` fields for configuration, artifact, release, resolved options and engine parameters. Use `payload.loopback_endpoints` on that host for the probe and requests. A launched process isn't proof of Ready.
4. If measuring NVIDIA memory, start the recorder below as soon as the process is measurable. Probe the returned host and port until Ready or the deadline. Follow the adapter's `readiness.rs`: llama.cpp needs healthy `/health` and the served alias in `/v1/models`, Strata needs the expected model loaded in `/health`.
   * For OpenAI chat, POST to `/v1/chat/completions` on that endpoint with the served alias, a short user message and bounded output. Check the completion content or the required tool call. For other request kinds use the engine's test fixture. Record request times, token counts and failures.
   * For example, for Strata or llama.cpp set `model` from `payload.model_id` and `base` to `http://<host>:<host_port>` from the engine's loopback endpoint. From local fish, with `host` the remote host name, probe until HTTP 200 and the fields match (Strata: `loaded: true` and `model` equals the alias). Send the request only after Ready:

     ```fish
     just dev::remote::exec "$host" curl -fsS --max-time "$probe_seconds" "$base/health"
     # llama.cpp also needs the alias in data[].id:
     just dev::remote::exec "$host" curl -fsS --max-time "$probe_seconds" "$base/v1/models"
     set body (jq -cn --arg model "$model" '{model:$model,messages:[{role:"user",content:"Name two birds."}],max_tokens:100}')
     just dev::remote::exec "$host" curl -fsS --max-time "$request_seconds" --json "'$body'" "$base/v1/chat/completions"
     ```

     Set both timeouts from the remaining budget. The extra quotes around this fixed JSON keep it one argument on the remote shell. For local calls drop the remote prefix and use `--json "$body"`.
5. Finish the recording before inspecting. Run `dotc dev workload inspect --runtime-scope <scope> --handle <path>` and read `payload.memory.started_context` where reported. Check pending or failed reads separately. Use `dotc dev workload logs` with the same scope and handle for startup flags, capacity and errors. Keep `--maximum-entries` at or below 200.
6. Even on failure, collect diagnostics and run `dotc dev workload teardown --runtime-scope <scope> --handle <path>` for the owned workload. Verify release before the next launch. Never reuse a stale handle.

   For steps 5 and 6 on a remote host, use the already synced workspace after the recorder exits:

   ```fish
   just dev::remote::exec "$host" dotc dev workload inspect --runtime-scope "$scope" --handle "$handle"
   just dev::remote::exec "$host" dotc dev workload logs --runtime-scope "$scope" --handle "$handle" --maximum-entries 200
   just dev::remote::exec "$host" dotc dev workload teardown --runtime-scope "$scope" --handle "$handle"
   ```

## NVIDIA recording

* In a separate terminal in the same dev workspace, run `dotc dev workload vram --runtime-scope <scope> --handle <path> --duration-ms <limit> --stop-file <marker>`. Use a fresh absent absolute marker path. Allow ample time for startup and load. The duration is a safety limit, not the intended recording length.
* Remotely, use `just dev::remote::run <host> --detach dev::workload::vram ...` with those flags and remote paths.
* While `vram` records, it holds the workload's runtime scope, so `inspect` and `logs` wait for it: detect Ready and send the load through the engine's endpoint, and read the started context and logs after the recording.
* After the last response create the marker with `touch <marker>` on the recording host (remotely, `just dev::remote::exec <host> touch <marker>`). Ctrl-C cancels and discards samples. Wait for the recorder to exit. For detached runs use the [bounded wait](SKILL.md#dispatch-and-watch) with the recorder's run ID, then `just dev::remote::logs <host> <id>`.
* Verify `payload.started_unix_millis` and `duration_millis` cover the intended load. A successful exit can still have `payload.telemetry.status` other than `recorded`. Check it, save `record_id` and `path`, or report the reason. Don't claim a startup peak if recording began too late.
