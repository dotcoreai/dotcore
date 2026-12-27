// The caller owns all inference traffic. Only closed verdicts and usage enter controls.
import { execFileSync, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { Readable } from "node:stream";
import { once } from "node:events";
import { createReadStream, mkdirSync, writeFileSync } from "node:fs";
import { basename, isAbsolute, join } from "node:path";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";

if (process.argv[2] === "--prepare") {
  console.log(preparePackage(process.argv[3]));
  process.exit(0);
}

const pinned = process.argv[2] === "--pinned";
const revision = pinned ? process.argv[3] : undefined;
const [model, profile, requested, directory, ...args] = process.argv.slice(pinned ? 4 : 2);
let dotc = "dotc";
if (pinned) {
  if (args.some((arg) => /^--(catalog-dir|development-catalog)(=|$)/.test(arg)))
    throw Error("Pinned qualification does not accept a catalog override");
  dotc = join(preparePackage(revision), "bin/dotc");
  // Let the package wrapper select its own unlayered catalog.
  delete process.env.DOTCORE_CATALOG_DIR;
  delete process.env.DOTCORE_DEV_CATALOG_DIR;
}
const streamCases = ["stream_warmup", "stream_one", "stream_two", "stream_three"];
const cases = requested.split(",").flatMap((c) => (c === "stream" ? streamCases : [c]));
const caseId = (c) => "QUALIFICATION_CASE_" + c.toUpperCase();
const attempt = randomBytes(16).toString("hex");
const duration = Number(process.env.QUALIFICATION_DURATION_MS ?? 3600000);
const target = Number(process.env.QUALIFICATION_CONTEXT ?? 1);
const pass = "CHECK_OUTCOME_PASS";
const fail = "CHECK_OUTCOME_FAIL";
const unseen = "CHECK_OUTCOME_UNOBSERVED";

if (
  !isAbsolute(directory) ||
  new Set(cases).size !== cases.length ||
  requested
    .split(",")
    .some((c) => !["answer", "thinking_off", "thinking_on", "tool", "refusal", "stream"].includes(c)) ||
  !Number.isSafeInteger(duration) ||
  duration < 1 ||
  duration > 3600000 ||
  !Number.isSafeInteger(target) ||
  target < 1
) {
  throw Error("Expected known distinct cases, absolute output directory and positive measurement bounds");
}
mkdirSync(directory, { mode: 0o700 });
mkdirSync(join(directory, "records"), { mode: 0o700 });
writeFileSync(
  join(directory, "plan.json"),
  JSON.stringify([
    {
      attempt_id: attempt,
      model_id: model,
      profile_id: profile,
      suite: "QUALIFICATION_SUITE_CHAT_V1",
      cases: cases.map(caseId),
    },
  ]) + "\n",
  { flag: "wx", mode: 0o600 },
);

const child = spawn(
  dotc,
  [
    "dev",
    "workload",
    "measure",
    "--suite",
    "chat-v1",
    "--attempt-id",
    attempt,
    "--model-id",
    model,
    "--profile-id",
    profile,
    "--runtime-scope",
    "q-" + attempt,
    "--handle",
    join(directory, "handle"),
    "--duration-ms",
    String(duration),
    ...args,
  ],
  { stdio: ["pipe", "pipe", "inherit"] },
);
const closed = once(child, "close");
const input = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
const abort = new AbortController();
const stop = () => {
  abort.abort();
  child.stdin.end();
};
child.stdin.on("error", stop);
child.on("exit", () => abort.abort());
process.once("SIGTERM", stop);
process.once("SIGINT", stop);
const deadline = setTimeout(stop, duration);
const watchdog = setTimeout(() => child.kill("SIGKILL"), duration + 45000);
let terminal;
const results = [];
try {
  const { loopback_endpoints: endpoints } = await receive("ready");
  const endpoint = endpoints.length === 1 ? endpoints[0] : endpoints.find((e) => e.port_name === "http");
  if (!["127.0.0.1", "::1"].includes(endpoint?.host) || !Number.isInteger(endpoint.host_port))
    throw Error("No proven loopback endpoint");
  const host = endpoint.host === "::1" ? "[::1]" : endpoint.host;
  const url = "http://" + host + ":" + endpoint.host_port + "/v1/chat/completions";
  for (const [index, name] of cases.entries()) {
    const number = index + 1;
    send({ command: "begin", number, requested: { contextTokens: target, parallelRequests: 1 } });
    await receive("began", number);
    const result = await check(url, name);
    results.push(result);
    if (result.outcome !== "finished") process.exitCode = 1;
    send({ command: "end", number, ...result });
    await receive("ended", number);
  }
  send({ command: "finish" });
  await receive("terminal");
} catch (error) {
  console.error("Qualification interrupted:", error.message);
  process.exitCode = 1;
} finally {
  child.stdin.end();
  const [code] = await closed;
  clearTimeout(deadline);
  clearTimeout(watchdog);
  if (terminal?.publication_confirmed) await preserve(terminal);
  if (
    code !== 0 ||
    terminal?.outcome !== "finished" ||
    !terminal.cleanup_confirmed ||
    !terminal.publication_confirmed ||
    terminal.session_outcome !== "finished" ||
    terminal.startup_outcome !== "STARTUP_OUTCOME_READY" ||
    terminal.scenarios !== cases.length ||
    terminal.scenario_records.some((r) => r.outcome !== "finished")
  )
    process.exitCode = 1;
  if (!terminal?.cleanup_confirmed) console.error("Cleanup unconfirmed; inspect owned handle in", directory);
}

function send(control) {
  child.stdin.write(JSON.stringify(control) + "\n");
}

async function receive(event, number) {
  const line = await input.next();
  if (line.done) throw Error("EOF before " + event);
  const message = JSON.parse(line.value);
  if (message.operation !== "measure" || message.format_version !== 2)
    throw Error("Unknown measurement protocol");
  if (message.event === "terminal") {
    terminal = message.payload;
    console.log(JSON.stringify(terminal));
  }
  if (message.event !== event || (number && number !== message.payload.number))
    throw Error("Expected " + event);
  return message.payload;
}

async function preserve(receipt) {
  const ids = new Map(receipt.scenario_records.map((r) => [r.record_id, r.number]));
  ids.set(receipt.launch_record_id, 0);
  const selected = new Map();
  const file = receipt.record_path;
  for await (const raw of createInterface({ input: createReadStream(file) })) {
    if (!raw.trim()) continue;
    let line;
    try {
      line = JSON.parse(raw);
    } catch {
      throw Error("Malformed measurement day file");
    }
    const matches = isDeepStrictEqual(line.key, receipt.launch_key);
    if (!matches && !ids.has(line.recordId)) continue;
    const number = ids.get(line.recordId);
    if (
      !matches ||
      number === undefined ||
      (number === 0
        ? line.launch?.development?.controlled?.attemptId !== attempt
        : line.memory?.scenario?.number !== number) ||
      (selected.has(line.recordId) && selected.get(line.recordId) !== raw)
    )
      throw Error("Conflicting controlled record");
    if (
      number &&
      (!results[number - 1] || !isDeepStrictEqual(line.memory.scenario.verdict, results[number - 1].verdict))
    ) {
      console.error("Unconfirmed checks for scenario", number);
      process.exitCode = 1;
    }
    selected.set(line.recordId, raw);
  }
  if (selected.size !== receipt.scenarios + 1 || selected.size !== ids.size)
    throw Error("Missing controlled records");
  writeFileSync(join(directory, "records", basename(file)), [...selected.values()].join("\n") + "\n", {
    flag: "wx",
    mode: 0o600,
  });

  // Preserve the original lines even when the launch cannot be used for sizing.
  if (pinned) {
    const { build } = JSON.parse(selected.get(receipt.launch_record_id)).launch;
    if (build?.nodeRevision !== revision || build.catalogRevision !== revision || build.developmentBuild) {
      console.error("Launch revision mismatch: expected", revision, "but recorded", build);
      process.exitCode = 1;
    }
  }
}

function preparePackage(revision) {
  if (!/^[a-f0-9]{40}$/.test(revision)) throw Error("Expected a full revision (40 lowercase hex digits)");
  const source = `git+${pathToFileURL(join(import.meta.dirname, "../.."))}?rev=${revision}#dotcore`;
  const path = execFileSync("nix", ["build", "--no-link", "--print-out-paths", "--no-write-lock-file", source], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "inherit"],
  }).trim();
  if (!isAbsolute(path) || path.includes("\n")) throw Error("Expected one absolute Dotcore package path");
  return path;
}

async function check(url, name) {
  const stream = streamCases.includes(name);
  const thinking = name.startsWith("thinking_");
  const tool = name === "tool";
  const verdict = { case: caseId(name) };
  if (tool) Object.assign(verdict, { toolParsed: unseen, argumentsMatch: unseen });
  else if (name === "refusal") verdict.expectedRefusal = unseen;
  else if (!stream) verdict.answerMatch = unseen;
  if (thinking) verdict.thinkingControl = unseen;
  if (name === "thinking_on") verdict.reasoningSeparated = unseen;
  const observed = { started: 1, mostAtOnce: 1 };
  const body = {
    model,
    temperature: 0,
    stream,
    max_tokens: stream ? 100 : 512,
    messages: [
      {
        role: "user",
        content: tool
          ? "Call weather for Paris."
          : stream
            ? name + ": " + "Blue water flows under a wide stone bridge. ".repeat(48) + "Count to 200."
            : "What is 6 times 7? Reply with only the number.",
      },
    ],
  };
  if (thinking || stream) body.chat_template_kwargs = { enable_thinking: name === "thinking_on" };
  if (stream) body.stream_options = { include_usage: true };
  if (name === "refusal") body.max_tokens = -1;
  if (tool)
    body.tools = [
      {
        type: "function",
        function: {
          name: "weather",
          parameters: {
            type: "object",
            properties: { city: { type: "string" } },
            required: ["city"],
          },
        },
      },
    ];
  const start = performance.now();
  try {
    const response = await fetch(url, {
      method: "POST",
      body: JSON.stringify(body),
      headers: { "Content-Type": "application/json" },
      redirect: "error",
      signal: AbortSignal.any([abort.signal, AbortSignal.timeout(120000)]),
    });
    if (name === "refusal" && [400, 422].includes(response.status)) {
      await response.body?.cancel();
      observed.rejected = 1;
      verdict.expectedRefusal = pass;
    } else {
      if (!response.ok) throw Error("Request failed");
      const { usage, choices } = stream ? await readStream(response, start, verdict) : await response.json();
      const prompt = usage?.prompt_tokens;
      const completion = usage?.completion_tokens;
      if (![prompt, completion].every((x) => Number.isSafeInteger(x) && x >= 0)) throw Error("Usage missing");
      Object.assign(observed, {
        promptTokens: prompt,
        completionTokens: completion,
        largestContextTokens: prompt + completion,
        succeeded: 1,
      });
      if (!stream) judge(name, choices?.[0]?.message, verdict);
    }
  } catch {
    if (!observed.succeeded) observed.otherErrors = 1;
    delete verdict.timing;
    return { observed, verdict, outcome: "failed" };
  }
  const passed = Object.values(verdict).every((v) => v !== fail && v !== unseen);
  return { observed, verdict, outcome: passed ? "finished" : "failed" };
}

function judge(name, message, verdict) {
  if (name === "refusal") {
    verdict.expectedRefusal = fail;
    return;
  }
  if (name === "tool") {
    const call = message?.tool_calls?.[0]?.function;
    verdict.toolParsed = message?.tool_calls?.length === 1 && call?.name === "weather" ? pass : fail;
    if (verdict.toolParsed === pass) {
      verdict.argumentsMatch = fail;
      if (isDeepStrictEqual(JSON.parse(call.arguments), { city: "Paris" })) verdict.argumentsMatch = pass;
    }
    return;
  }
  const answer = message?.content?.trim();
  verdict.answerMatch = answer === "42" ? pass : fail;
  const reasoning = (message?.reasoning_content ?? message?.reasoning)?.trim();
  if (name === "thinking_on") {
    verdict.thinkingControl = reasoning ? pass : fail;
    verdict.reasoningSeparated = reasoning && answer && !answer.includes("<think>") ? pass : fail;
  }
  if (name === "thinking_off")
    verdict.thinkingControl = !reasoning && !answer?.includes("<think>") ? pass : fail;
}

async function readStream(response, start, verdict) {
  let first, usage, done;
  const elapsed = () => Math.round((performance.now() - start) * 1000);
  for await (const line of createInterface({ input: Readable.fromWeb(response.body) })) {
    if (!line.startsWith("data:")) continue;
    const data = line.slice(5).trim();
    if (data === "[DONE]") {
      done = elapsed();
      break;
    }
    const chunk = JSON.parse(data);
    if (chunk.choices?.[0]?.delta?.content) first ??= elapsed();
    if (chunk.usage) usage = chunk.usage;
  }
  if (
    first === undefined ||
    !done ||
    !Number.isInteger(usage?.completion_tokens) ||
    usage.completion_tokens < 2 ||
    usage.completion_tokens > 100
  )
    throw Error("Incomplete stream");
  verdict.timing = {
    source: "TIMING_SOURCE_DIRECT_CALLER",
    firstContentUs: String(first),
    finishUs: String(done),
    remainingTokens: usage.completion_tokens - 1,
  };
  return { usage };
}
