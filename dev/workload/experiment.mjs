// The host owner supplies authorization. Rust owns plan semantics, comparison and dispatch gates.
import { spawnSync } from "node:child_process";
import { existsSync, lstatSync, realpathSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname, isAbsolute, join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { bounded, collect, digest, privateDirectory, publish, sync, terminalReceipt } from "./evidence.mjs";
import { runScenario } from "./generator.mjs";
import { preflight } from "./preflight.mjs";
import { measure, preparePackage } from "./session.mjs";

const cancellation = new AbortController();
for (const name of ["SIGTERM", "SIGINT", "SIGHUP"]) process.on(name, () => cancellation.abort());
const actual = { generatorDigest: digest(bounded(join(import.meta.dirname, "generator.mjs"))), nodeVersion: process.version };
let summary;
try {
  summary = await run(inventory(process.argv.slice(2)));
} catch {
  // Neither process diagnostics nor filesystem paths are portable evidence.
  console.error("Experiment stopped: invalid input, occupied reservation or unavailable evidence.");
}
console.log(JSON.stringify(summary ?? { localPassed: false, campaignPassed: null }));
if (!summary?.localPassed) process.exitCode = 1;

async function run(context) {
  const { root, permit, attempts, plan, subset } = context;
  const owner = dirname(permit);
  privateDirectory(owner);
  const lock = join(owner, "active");
  if (existsSync(lock)) {
    recover(context, lock);
    return;
  }
  const reservation = JSON.stringify({ subset, pid: process.pid });
  writeFileSync(lock, reservation, { mode: 0o600, flag: "wx", flush: true });
  sync(owner);
  let uncertain = false;
  try {
    const pending = [];
    let blocked = false;
    for (const attempt of attempts) {
      const id = attempt.attemptId;
      const local = join(root, "local", id);
      const path = join(root, "receipts", id + ".json");
      if (existsSync(path)) {
        const prior = JSON.parse(bounded(path, 128 * 1024));
        if (prior.campaignId !== plan.campaignId || prior.attemptId !== id || prior.planDigest !== subset.planDigest)
          throw Error("Different reservation");
        if (existsSync(local) && prior.terminal?.cleanupConfirmed !== true) uncertain = true;
        if (prior.reason !== "finished" || !prior.copyVerified || !prior.terminal?.publicationConfirmed) blocked = true;
      } else if (existsSync(local)) {
        uncertain = true;
        collect(root, identity(context, id), attempt.scenarios.length, lstatSync(local).birthtimeMs);
      } else {
        pending.push(attempt);
      }
    }
    if (uncertain) return;

    let failure = blocked ? "prior_result" : prepare(context, pending[0]);
    let assessment;
    if (!failure && pending.length !== attempts.length) {
      assessment = assess(context);
      const completed = attempts.filter((a) => !pending.includes(a));
      if (!completed.every((a) => passed(assessment, a.attemptId))) failure = "prior_result";
    }
    for (const attempt of pending) {
      const receipt = { ...identity(context, attempt.attemptId), actual };
      if (!failure) {
        const gate = assess(context, attempt.attemptId);
        if (!gate) failure = "prior_result";
      }
      if (!failure) {
        const check = preflight(context, attempt);
        receipt.preflight = check.reading;
        failure = check.reason;
      }
      // Deliver cancellation queued during synchronous preparation before reserving a launch.
      await new Promise((resolve) => setImmediate(resolve));
      if (cancellation.signal.aborted && !failure) failure = "cancelled";
      if (failure) {
        receipt.reason = failure;
        receipt.disposition = failure === "prior_result" ? "stopped_by_prior_result"
          : failure === "preparation_failed" ? "preparation_failed" : "withheld";
      } else {
        const local = join(root, "local", attempt.attemptId);
        privateDirectory(local, true);
        uncertain = true;
        await dispatch(context, attempt, receipt, local);
      }
      const bytes = JSON.stringify(receipt) + "\n";
      if (Buffer.byteLength(bytes) > 128 * 1024) throw Error("Oversize receipt");
      publish(join(root, "receipts", attempt.attemptId + ".json"), bytes);
      if (receipt.terminal?.cleanupConfirmed) uncertain = false;
      console.log(JSON.stringify({ attemptId: receipt.attemptId, disposition: receipt.disposition, reason: receipt.reason }));
      if (receipt.reason !== "finished") failure = "prior_result";
      if (receipt.terminal || receipt.disposition === "interrupted") {
        assessment = assess(context);
        console.log(JSON.stringify({ attemptId: attempt.attemptId, passed: passed(assessment, attempt.attemptId) }));
        if (!passed(assessment, attempt.attemptId)) failure = "prior_result";
      } else {
        assessment = undefined;
      }
    }
    if (context.dotc && !assessment) assessment = assess(context);
    const localPassed = !failure && !uncertain && attempts.every((a) => passed(assessment, a.attemptId));
    return { localPassed, campaignPassed: assessment?.passed ?? null };
  } finally {
    if (!uncertain && bounded(lock).toString() === reservation) {
      unlinkSync(lock);
      sync(owner);
    }
  }
}

// A dead driver is not proof that its child or runtime stopped. Preserve orphans but leave the interlock in place.
function recover(context, lock) {
  const { subset, pid } = JSON.parse(bounded(lock));
  if (!isDeepStrictEqual(context.subset, subset) || !Number.isSafeInteger(pid) || pid <= 0) return;
  try {
    process.kill(pid, 0);
    return;
  } catch (error) {
    if (error.code !== "ESRCH") return;
  }
  for (const { attemptId, scenarios } of context.attempts) {
    const local = join(context.root, "local", attemptId);
    if (existsSync(local) && !existsSync(join(context.root, "receipts", attemptId + ".json")))
      collect(context.root, identity(context, attemptId), scenarios.length, lstatSync(local).birthtimeMs);
  }
}

function inventory(args) {
  if (args.length !== 3 || !args.every(isAbsolute)) throw Error("Expected absolute paths");
  const [root, assignment, permit] = args.map((path) => realpathSync(path));
  privateDirectory(root);
  const planPath = join(root, "plan.json");
  const bytes = bounded(planPath);
  const plan = JSON.parse(bytes);
  const subset = JSON.parse(bounded(assignment));
  const attempts = plan.attempts.filter((a) => a.host === subset.host);
  const attemptIds = attempts.map((a) => a.attemptId);
  if (plan.suite !== "workload-v1" || typeof plan.nodeRevision !== "string" || !/^[a-f0-9]{40}$/.test(plan.nodeRevision) ||
      typeof plan.campaignId !== "string" || typeof subset.planDigest !== "string" ||
      !/^[a-f0-9]{32}$/.test(plan.campaignId) || !/^[a-f0-9]{64}$/.test(subset.planDigest) ||
      !Number.isSafeInteger(subset.host) || subset.host < 1 || !attempts.length || plan.attempts.length > 256 ||
      new Set(attemptIds).size !== attempts.length ||
      attemptIds.some((id) => typeof id !== "string" || !/^[a-f0-9]{32}$/.test(id)) ||
      !isDeepStrictEqual(subset, { campaignId: plan.campaignId, planDigest: subset.planDigest, host: subset.host, attemptIds }))
    throw Error("Invalid assignment");
  for (const name of ["local", "records", "receipts"]) privateDirectory(join(root, name));
  return { root, subset, plan, bytes, permit, attempts, planPath };
}

function identity({ subset }, attemptId) {
  return { attemptId, campaignId: subset.campaignId, planDigest: subset.planDigest };
}

function prepare(context, first) {
  const { plan } = context;
  if (plan.nodeVersion !== actual.nodeVersion || plan.generatorDigest !== actual.generatorDigest ||
      plan.catalogRevision !== plan.nodeRevision || plan.assessmentRevision !== plan.nodeRevision)
    return "provenance_mismatch";
  if (first) {
    const initial = preflight(context, first);
    if (initial.reason) return initial.reason;
  }
  try {
    context.dotc = join(preparePackage(plan.nodeRevision, true), "bin/dotc");
  } catch {
    return "preparation_failed";
  }
  if (!assess(context, undefined, true)) {
    delete context.dotc;
    return "unsupported";
  }
}

function passed(assessment, id) {
  const rows = assessment?.attempts.filter((row) => row.attemptId === id);
  return rows?.length === 1 && rows[0].passed === true && rows[0].cleanupConfirmed === true &&
    rows[0].publicationConfirmed === true && rows[0].copyVerified === true;
}

function assess(context, before, validate = false) {
  const { dotc, root, subset, planPath, bytes } = context;
  if (!bounded(planPath).equals(bytes)) throw Error("Plan changed");
  const args = ["dev", "telemetry", "assess", "--plan", planPath];
  if (validate) args.push("--validate-only");
  else args.push("--telemetry-dir", root, "--receipts", join(root, "receipts"));
  if (before) args.push("--before-attempt", before);
  const result = spawnSync(dotc, args, {
    encoding: "utf8", stdio: ["ignore", "pipe", "ignore"], timeout: 60000, killSignal: "SIGKILL", maxBuffer: 4 << 20,
  });
  try {
    const envelope = JSON.parse(result.stdout);
    const report = envelope.payload.assess;
    if (result.error || envelope.operation !== "assess" || envelope.format_version !== 1 ||
        report.suite !== "workload-v1" || report.planDigest !== subset.planDigest) return;
    const ok = result.status === 0 && envelope.result === "passed";
    if (validate) return ok && report.valid === true;
    if (before) return ok && report.gate?.attemptId === before &&
      report.gate.allowed === true && report.gate.reason === "allowed";
    // A future row without a receipt makes the campaign negative, not the completed attempt.
    if (!ok && !(result.status === 1 && envelope.result === "not_passed")) return;
    if (report.passed !== ok || !Array.isArray(report.issues) || report.issues.length ||
        report.unverifiedRecords !== 0 || !Array.isArray(report.attempts) ||
        report.attempts.length !== context.plan.attempts.length ||
        !report.attempts.every((row, i) => row.attemptId === context.plan.attempts[i].attemptId &&
          typeof row.passed === "boolean") || report.attempts.every((row) => row.passed) !== ok) return;
    return report;
  } catch {
    return;
  }
}

async function dispatch(context, attempt, receipt, local) {
  const { root, dotc, planPath, subset } = context;
  const { attemptId, durationMs, intervalMs, scenarios, expected: { runtime, inputs } } = attempt;
  const args = [
    "--suite", "workload-v1", "--attempt-id", attemptId, "--plan", planPath, "--plan-digest", subset.planDigest,
    "--runtime-scope", "q-" + attemptId, "--handle", join(local, "handle"), "--runtime", runtime,
    "--duration-ms", String(durationMs), "--interval-ms", String(intervalMs),
    "--model-id", inputs.modelId, "--profile-id", inputs.profileId,
    "--model-artifact-binding-id", inputs.modelArtifactBindingId, "--engine-release-id", inputs.engineReleaseId,
  ];
  if (runtime === "docker") args.push("--device", "nvidia.com/gpu=0");
  if (inputs.memoryMode === "MEMORY_MODE_FULL_GPU") args.push("--full-gpu");
  else if (inputs.memoryMode === "MEMORY_MODE_BY_CONTEXT") args.push("--by-context");
  function settings(prefix, values = []) {
    for (const v of values) args.push("--set", prefix + v.parameterId + "=" + (v.unsignedInteger ?? v.boolean ?? v.choice));
  }
  settings("", inputs.engineParameterValues);
  for (const option of inputs.optionValues ?? []) settings("option." + option.optionId + ".", option.values);

  const since = Date.now();
  const session = await measure({
    dotc, args, duration: durationMs, scenarios, signal: cancellation.signal,
    run: (options) => runScenario({ ...options, model: inputs.modelId }),
  });
  const terminal = terminalReceipt(session.terminal, scenarios.length);
  receipt.terminal = terminal;
  const post = preflight(context, attempt);
  receipt.postflight = post.reading;
  Object.assign(receipt, collect(root, receipt, scenarios.length, since));
  const stop = session.results.at(-1)?.report.stop;
  if (terminal?.outcome === "failed" && !terminal.publicationConfirmed && [
    "reserve", "pressure", "reading_stale", "reading_missing", "settings_mismatch",
    "provenance_mismatch", "preparation_failed",
  ].includes(terminal.reason)) {
    receipt.disposition = "preparation_failed";
    receipt.reason = terminal.reason;
    return;
  }

  receipt.disposition = !terminal || terminal.outcome === "interrupted" ? "interrupted" : "completed";
  if (cancellation.signal.aborted) receipt.reason = "cancelled";
  else if (session.timedOut) receipt.reason = "deadline";
  else if (!terminal) receipt.reason = "missing_terminal";
  else if (!terminal.cleanupConfirmed) receipt.reason = "cleanup_unconfirmed";
  else if (terminal.reason !== "finished") receipt.reason = terminal.reason;
  else if (!terminal.publicationConfirmed) receipt.reason = "recording_unconfirmed";
  else if (!receipt.copyVerified) receipt.reason = "copy_failed";
  else if (stop && stop !== "complete") receipt.reason = stop;
  else if (session.error || session.code !== 0 || terminal.outcome !== "finished" ||
      session.terminal.startup_outcome !== "STARTUP_OUTCOME_READY" ||
      terminal.scenarioRecords.length !== scenarios.length || session.results.length !== scenarios.length)
    receipt.reason = "invalid_control";
  else receipt.reason = post.reason ?? "finished";
}
