// The caller owns all inference traffic. Only closed verdicts and usage enter controls.
import { measure, preparePackage } from "./session.mjs";
import { randomBytes } from "node:crypto";
import { caseId, runPreset, streamCases } from "./generator.mjs";
import { createReadStream, mkdirSync, writeFileSync } from "node:fs";
import { basename, isAbsolute, join } from "node:path";
import { createInterface } from "node:readline";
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
  if (args.some((arg) => /^--development-source(=|$)/.test(arg)))
    throw Error("Pinned qualification does not accept a development source override");
  dotc = join(preparePackage(revision), "bin/dotc");
}
const cases = requested.split(",").flatMap((c) => (c === "stream" ? streamCases : [c]));
const attempt = randomBytes(16).toString("hex");
const duration = Number(process.env.QUALIFICATION_DURATION_MS ?? 3600000);
const target = Number(process.env.QUALIFICATION_CONTEXT ?? 1);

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

const abort = new AbortController();
process.once("SIGTERM", () => abort.abort());
process.once("SIGINT", () => abort.abort());
const { code, terminal, results, error, timedOut } = await measure({
  dotc, duration, signal: abort.signal, legacy: true,
  args: [
    "--suite", "chat-v1", "--attempt-id", attempt, "--model-id", model, "--profile-id", profile,
    "--runtime-scope", "q-" + attempt, "--handle", join(directory, "handle"),
    "--duration-ms", String(duration), ...args,
  ],
  scenarios: cases.map((name, i) => ({
    name, number: i + 1, requested: { contextTokens: target, parallelRequests: 1 },
  })),
  run: ({ url, signal, scenario }) => runPreset({ url, signal, name: scenario.name, model }),
});
if (terminal) console.log(JSON.stringify(terminal));
if (error) console.error("Qualification interrupted:", error.message);
if (terminal?.publication_confirmed) await preserve(terminal);
if (
  error || timedOut || code !== 0 || results.some((r) => r.outcome !== "finished") ||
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


