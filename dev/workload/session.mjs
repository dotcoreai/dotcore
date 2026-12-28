import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { isAbsolute, join } from "node:path";
import { pathToFileURL } from "node:url";

export function preparePackage(revision, quiet = false) {
  if (!/^[a-f0-9]{40}$/.test(revision)) throw Error("Expected a full revision (40 lowercase hex digits)");
  // Use the pinned package's catalog and engine sources, not development shell overrides.
  for (const key of ["DOTCORE_CATALOG_DIR", "DOTCORE_DEV_CATALOG_DIR", "DOTCORE_DEV_SOURCE_FLAKE"])
    delete process.env[key];
  const source = `git+${pathToFileURL(join(import.meta.dirname, "../.."))}?rev=${revision}#dotcore`;
  const path = execFileSync("nix", ["build", "--no-link", "--print-out-paths", "--no-write-lock-file", source], {
    encoding: "utf8",
    timeout: 900000, killSignal: "SIGKILL",
    stdio: ["ignore", "pipe", quiet ? "ignore" : "inherit"],
  }).trim();
  if (!isAbsolute(path) || path.includes("\n")) throw Error("Expected one absolute Dotcore package path");
  return path;
}

/** Drives one owned measurement through acknowledged windows and child exit.
 * A terminal receipt remains useful even when the protocol or process fails.
 */
export async function measure({ dotc, args, duration, scenarios, run, signal, legacy = false }) {
  signal?.throwIfAborted();
  const expires = performance.now() + duration;
  const child = spawn(dotc, ["dev", "workload", "measure", ...args], {
    stdio: ["pipe", "pipe", legacy ? "inherit" : "ignore"],
  });
  const closed = once(child, "close").catch(() => [null]);
  const input = events(child.stdout);
  const abort = new AbortController();
  const results = [];
  let terminal, error, watchdog;
  const stop = () => {
    abort.abort();
    child.stdin.end();
    // Give the owner time to tear down and publish before escalating.
    watchdog ??= setTimeout(() => child.kill("SIGKILL"), 45000);
  };
  const deadline = setTimeout(stop, duration);
  child.stdin.on("error", stop);
  child.on("exit", () => abort.abort());
  signal?.addEventListener("abort", stop, { once: true });

  async function receive(event, number) {
    const { value, done } = await input.next();
    if (done) throw Error("EOF before " + event);
    if (value.event === "terminal") terminal = value.payload;
    if (value.event !== event || (number && value.payload.number !== number)) throw Error("Expected " + event);
    return value.payload;
  }

  function send(control) {
    abort.signal.throwIfAborted();
    const line = JSON.stringify(control);
    if (Buffer.byteLength(line) > (control.command === "end_workload" ? 22003 : 4096))
      throw Error("Oversize measurement control");
    child.stdin.write(line + "\n");
  }

  try {
    const { loopback_endpoints: endpoints } = await receive("ready");
    const endpoint = endpoints.length === 1 ? endpoints[0] : endpoints.find((e) => e.port_name === "http");
    if (!["127.0.0.1", "::1"].includes(endpoint?.host) || !Number.isInteger(endpoint.host_port) ||
        endpoint.host_port < 1 || endpoint.host_port > 65535) throw Error("No proven loopback endpoint");
    const host = endpoint.host === "::1" ? "[::1]" : endpoint.host;
    const url = "http://" + host + ":" + endpoint.host_port + "/v1/chat/completions";
    for (const scenario of scenarios) {
      const { number, requested } = scenario;
      send({ command: "begin", number, requested });
      await receive("began", number);
      const budgetMs = Math.max(0, Math.floor(expires - performance.now()));
      const result = await run({ url, signal: abort.signal, scenario, budgetMs });
      results.push(result);
      send({ command: legacy ? "end" : "end_workload", number, ...result });
      await receive("ended", number);
      if (!legacy && result.report.stop !== "complete") break;
    }
    send({ command: "finish" });
    await receive("terminal");
  } catch (cause) {
    error = cause;
    stop();
  } finally {
    child.stdin.end();
    try {
      for await (const message of input) {
        if (!terminal && message.event === "terminal") terminal = message.payload;
        else error ??= Error("Unexpected measurement event");
      }
    } catch (cause) {
      error ??= cause;
      stop();
    }
  }
  const [code] = await closed;
  clearTimeout(deadline);
  clearTimeout(watchdog);
  signal?.removeEventListener("abort", stop);
  return { code, terminal, results, error, timedOut: performance.now() >= expires };
}

async function* events(stream) {
  let pending = "";
  let total = 0;
  stream.setEncoding("utf8");
  for await (const chunk of stream) {
    total += Buffer.byteLength(chunk);
    if (total > 1024 * 1024) throw Error("Oversize measurement output");
    const lines = (pending + chunk).split("\n");
    pending = lines.pop();
    for (const line of lines) {
      if (Buffer.byteLength(line) > 128 * 1024) throw Error("Oversize measurement event");
      const event = JSON.parse(line);
      if (event.operation !== "measure" || event.format_version !== 2 || !event.payload)
        throw Error("Unknown measurement protocol");
      yield event;
    }
    if (Buffer.byteLength(pending) > 128 * 1024) throw Error("Oversize measurement event");
  }
  if (pending) throw Error("Incomplete measurement event");
}
