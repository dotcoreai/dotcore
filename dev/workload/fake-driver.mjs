import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

const cwd = resolve(import.meta.dirname, "../..");
const revision = "a".repeat(40);
const planDigest = "b".repeat(64);
const campaignId = "c".repeat(32);

export function experiment(t, scenarios, port, count = 1) {
  mkdirSync(join(cwd, ".scratch"), { recursive: true });
  const dir = realpathSync(mkdtempSync(join(cwd, ".scratch/experiment-")));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const root = join(dir, "package");
  const owner = join(dir, "owner");
  for (const sub of [root, owner, join(dir, "build/bin"), join(dir, "site/telemetry/records")])
    mkdirSync(sub, { recursive: true, mode: 0o700 });
  const ids = Array.from({ length: count }, (_, i) => (i + 1).toString(16).repeat(32));
  const plan = {
    suite: "workload-v1", campaignId, assessmentRevision: revision, nodeVersion: process.version,
    nodeRevision: revision, catalogRevision: revision,
    generatorDigest: createHash("sha256").update(readFileSync(join(import.meta.dirname, "generator.mjs"))).digest("hex"),
    attempts: ids.map((attemptId, i) => ({
      attemptId, host: 1, purpose: "pilot", path: "direct", durationMs: 10000, intervalMs: 25,
      requiredClaims: ["behavior"], selectedScenario: 1, dependsOn: ids.slice(0, i), scenarios,
      limits: { maxAgeMs: 5000, minHostAvailableBytes: "1", minDiskFreeBytes: "1", minDeviceFreeBytes: "1" },
      expected: {
        platform: process.platform + "/" + (process.arch === "x64" ? "amd64" : process.arch),
        runtime: process.platform === "darwin" ? "native" : "docker",
        memoryMethod: { host: "HOST_MEMORY_METHOD_CGROUP_CHARGED_LESS_PAGE_CACHE", gpuScope: "ATTRIBUTED_SCOPE_ACCELERATOR",
          gpuSource: "GPU_MEMORY_SOURCE_PROCESS_OBSERVATIONS" },
        inputs: {
          modelId: "test", configurationId: "cfg", profileId: "profile", hardwareClassId: "class",
          modelArtifactBindingId: "binding", modelArtifactId: "artifact", engineReleaseId: "release",
          engineArtifactId: "build", memoryMode: "MEMORY_MODE_BY_CONTEXT", engineCache: "ENGINE_CACHE_STATE_NONE",
          engineParameterValues: [{ parameterId: "context-per-request", unsignedInteger: "4096" }],
          optionValues: [{ optionId: "custom", values: [{ parameterId: "enabled", boolean: false }] }],
        },
      },
    })),
  };
  if (process.platform === "darwin") {
    for (const { limits, expected } of plan.attempts) {
      delete limits.minDeviceFreeBytes;
      limits.requireNormalPressure = true;
      limits.minStrictFreeBytes = "1";
      expected.memoryMethod.host = "HOST_MEMORY_METHOD_NOT_APPLICABLE";
      expected.memoryMethod.gpuScope = "ATTRIBUTED_SCOPE_PROCESS_TREE";
    }
  }
  const subset = { campaignId, planDigest, host: 1, attemptIds: ids };
  const approval = { ...subset, exclusive: true, weightsReady: true, expiresAtMs: Date.now() + 120000 };
  const assign = join(dir, "subset.json");
  const permit = join(owner, "approval.json");
  const executable = (file, fn) => writeFileSync(join(dir, file),
    "#!/usr/bin/env node\n(" + fn.toString() + ")();", { mode: 0o700 });
  executable("nix", function () {
    const { ROOT, MODE } = process.env;
    if (MODE === "invalid-site") require("node:fs").writeFileSync(process.env.DOTCORE_SITE_DIR, "");
    if (MODE === "prepare-fail") process.exit(1);
    require("node:fs").writeFileSync(ROOT + "/prepared", "yes");
    console.log(ROOT + "/build");
  });
  executable("nvidia-smi", function () {
    const { ROOT, MODE } = process.env;
    if (process.argv.some((a) => a.startsWith("--query-compute-apps"))) {
      if (MODE === "busy") console.log("123");
    } else console.log(MODE === "reserve" && require("node:fs").existsSync(ROOT + "/prepared") ? "0" : "10000");
  });
  executable("sysctl", function () { console.log("1"); });
  executable("vm_stat", function () {
    console.log("Mach Virtual Memory Statistics: (page size of 16384 bytes)");
    console.log("Pages free: 100000.\nPages speculative: 100.\nPages inactive: 2000.");
  });
  executable("build/bin/dotc", fakeDotc);
  const write = (file, value) => writeFileSync(file, JSON.stringify(value), { mode: 0o600 });
  const receipt = (i = 0) => JSON.parse(readFileSync(join(root, "receipts", ids[i] + ".json")));
  const trace = () => readFileSync(join(dir, "trace"), "utf8").trim().split("\n").filter(Boolean).map(JSON.parse);
  writeFileSync(join(dir, "trace"), "");
  async function launch(mode = "ok", env = {}) {
    write(join(root, "plan.json"), plan);
    write(assign, subset);
    write(permit, approval);
    const child = spawn("just", ["dev::workload::experiment", root, assign, permit], {
      cwd, stdio: ["ignore", "pipe", "pipe"], timeout: 20000,
      env: { ...process.env, PATH: dir + ":" + process.env.PATH, ROOT: dir, MODE: mode, PORT: String(port),
        DOTCORE_SITE_DIR: join(dir, "site"), DOTCORE_CACHE_DIR: dir, DOTCORE_TELEMETRY_DIR: "",
        DOTCORE_DEV_SOURCE_FLAKE: "", DOTCORE_CATALOG_DIR: "", DOTCORE_DEV_CATALOG_DIR: "", ...env },
    });
    let output = "";
    for (const stream of [child.stdout, child.stderr]) stream.on("data", (data) => { output += data; });
    const [code] = await once(child, "close");
    return { code, output };
  }
  return { dir, root, owner, ids, subset, approval, plan, launch, receipt, trace };
}

function fakeDotc() {
  const fs = require("node:fs");
  const { ROOT, MODE, PORT, DOTCORE_SITE_DIR } = process.env;
  const args = process.argv.slice(2);
  const arg = (flag) => args[args.indexOf(flag) + 1];
  fs.appendFileSync(ROOT + "/trace", JSON.stringify(args) + "\n");
  const plan = JSON.parse(fs.readFileSync(arg("--plan")));
  const planDigest = "b".repeat(64);
  if (args[2] === "assess") {
    const assess = { suite: "workload-v1", planDigest };
    if (MODE === "unsupported") process.exit(2);
    if (args.includes("--before-attempt")) {
      const id = arg("--before-attempt");
      const allowed = !(MODE === "gate" && id === plan.attempts[1].attemptId);
      assess.gate = { attemptId: id, allowed, reason: allowed ? "allowed" : "prerequisite_failed" };
      if (!allowed) process.exitCode = 1;
    }
    if (args.includes("--validate-only")) {
      assess.valid = MODE !== "invalid";
    } else if (!assess.gate) {
      assess.issues = MODE === "package-issue" ? ["conflict"] : [];
      assess.unverifiedRecords = MODE === "unverified" ? 1 : 0;
      assess.attempts = plan.attempts.map(({ attemptId }) => {
        const path = arg("--receipts") + "/" + attemptId + ".json";
        const receipt = fs.existsSync(path) ? JSON.parse(fs.readFileSync(path)) : undefined;
        return {
          attemptId, passed: receipt?.reason === "finished" && MODE !== "forecast",
          cleanupConfirmed: MODE !== "uncertain" && receipt?.terminal?.cleanupConfirmed === true,
          publicationConfirmed: receipt?.terminal?.publicationConfirmed === true,
          copyVerified: receipt?.copyVerified === true,
        };
      });
      assess.passed = assess.attempts.every((a) => a.passed);
      if (MODE === "missing-row") assess.attempts.pop();
      if (!assess.passed) process.exitCode = 1;
    }
    console.log(JSON.stringify({ format_version: 1, operation: "assess", result: process.exitCode ? "not_passed" : "passed",
      payload: { assess, diagnostic: "PRIVATE_SENTINEL" } }));
    return;
  }
  if (args[2] !== "measure") process.exit(2);
  const attemptId = arg("--attempt-id");
  const identity = { suite: "WORKLOAD_SUITE_WORKLOAD_V1", campaignId: plan.campaignId, planDigest, attemptId };
  const key = { deploymentId: "runner-" + attemptId[0].repeat(56), lifecycleGeneration: "1", engineStart: "1" };
  if (MODE === "fresh") {
    if (fs.existsSync(DOTCORE_SITE_DIR)) process.exit(5);
    fs.mkdirSync(DOTCORE_SITE_DIR + "/telemetry/records", { recursive: true });
  }
  const path = DOTCORE_SITE_DIR + "/telemetry/records/2026-01-01.jsonl";
  const send = (event, payload) => console.log(JSON.stringify({ format_version: 2, operation: "measure", event, payload }));
  if (MODE.startsWith("pre-create:")) {
    const reason = MODE.slice("pre-create:".length);
    send("terminal", {
      outcome: "failed", reason, startup_outcome: null, session_outcome: "failed", session_reason: reason,
      cleanup_confirmed: true, publication_confirmed: false, launch_key: null, launch_record_id: null,
      scenario_records: [], scenarios: 0, record_path: null, handle: null,
    });
    process.exitCode = 1;
    return;
  }
  const scenarios = [];
  const id = (n) => attemptId.slice(0, 24) + n.toString(16).padStart(8, "0");
  const append = (line) => fs.appendFileSync(path, JSON.stringify(line) + "  \n");
  const input = require("node:readline").createInterface({ input: process.stdin });
  if (MODE === "timeout") return;
  if (MODE === "cancel") process.kill(process.ppid, "SIGTERM");
  input.on("line", (line) => {
    const { command, number, report } = JSON.parse(line);
    if (command === "begin") return send("began", { number });
    if (command === "end_workload") {
      if (!report || report.stop !== "complete") process.exit(3);
      scenarios.push({ number, record_id: id(number), outcome: "finished" });
      append({ key, recordId: id(number), memory: { scenario: { number, workload: { identity, report } } } });
      return send("ended", { number });
    }
    if (command !== "finish") process.exit(4);
    append({ recordId: "f".repeat(32), key: { deploymentId: "unrelated" } });
    if (MODE !== "partial") append({ key, recordId: id(0), launch: {
      build: { nodeRevision: plan.nodeRevision, catalogRevision: plan.catalogRevision },
      development: { controlled: { workload: { identity } } },
    } });
    if (MODE === "torn") fs.appendFileSync(path, '{"torn":');
    if (MODE === "conflict") append({ recordId: id(0), key, extra: "PRIVATE_SENTINEL" });
    if (MODE === "lost") process.exit(0);
    const ok = !["cleanup", "partial"].includes(MODE);
    send("terminal", {
      outcome: ok ? "finished" : "failed", session_outcome: "finished", startup_outcome: "STARTUP_OUTCOME_READY",
      cleanup_confirmed: MODE !== "cleanup", publication_confirmed: MODE !== "partial",
      reason: ok ? "finished" : MODE === "cleanup" ? "cleanup_unconfirmed" : "recording_unconfirmed",
      launch_key: key, launch_record_id: id(0), scenario_records: scenarios, scenarios: scenarios.length,
      record_path: path, handle: "PRIVATE_SENTINEL", hostname: "PRIVATE_SENTINEL",
    });
    input.close();
    if (!ok) process.exitCode = 1;
  });
  send("ready", { loopback_endpoints: [{ host: "127.0.0.1", host_port: Number(PORT) }] });
}
