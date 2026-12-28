import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import { chatEndpoint, countingStream } from "./fake-chat.mjs";
import { experiment } from "./fake-driver.mjs";
import * as preflight from "./preflight.mjs";

async function setup(t, count = 2) {
  const { port, bodies } = await chatEndpoint(t, (_, res) => countingStream(res, 98));
  const driver = experiment(t, [{
    number: 1, requested: { contextTokens: "2048", parallelRequests: 1 },
    fixture: "counting", stream: true, thinking: "default", temperature: 0, maxTokens: 98, countTo: 36,
    finishReasons: ["length"], checks: ["sequence"], requestMs: 1000, waveMs: 2000,
    waves: [{ number: 1, role: "measured", clients: 1, relation: "distinct", group: 1, variant: 1,
      turns: 1, paddingUnits: 0, completionRange: [98, 98] }],
  }], port, count);
  return { ...driver, bodies };
}

test("the recipe rechecks the assessor before a dependent launch and never replaces a receipt", async (t) => {
  const x = await setup(t);
  const { code, output } = await x.launch("gate");
  assert.notEqual(code, 0);
  assert.doesNotMatch(output, /PRIVATE_SENTINEL|\.scratch|127\.0\.0\.1/);
  const first = x.receipt();
  assert.equal(first.reason, "finished");
  assert.equal(first.terminal.cleanupConfirmed, true);
  assert.equal(first.terminal.publicationConfirmed, true);
  assert.equal(first.copyVerified, true);
  assert.equal(first.records.length, 2);
  assert.doesNotMatch(JSON.stringify(first), /PRIVATE_SENTINEL|\.scratch|127\.0\.0\.1/);
  assert.equal(x.receipt(1).disposition, "stopped_by_prior_result");
  const selected = readFileSync(join(x.root, "records", x.ids[0] + ".jsonl"), "utf8");
  assert.doesNotMatch(selected, /unrelated/);
  assert.deepEqual(selected.trimEnd().split("\n").map((line) => JSON.parse(line).recordId),
    first.records.map((r) => r.recordId));
  const hashes = selected.split("\n").slice(0, -1).map((line) => createHash("sha256").update(line + "\n").digest("hex"));
  assert.deepEqual(first.records.map((r) => r.sha256), hashes);
  const commands = x.trace();
  assert.deepEqual(commands.filter((a) => a[2] === "measure").map((a) => a[a.indexOf("--attempt-id") + 1]), [x.ids[0]]);
  const args = commands.find((a) => a[2] === "measure");
  for (const flag of ["--model-artifact-binding-id", "--engine-release-id", "--runtime", "--plan-digest",
    "context-per-request=4096", "option.custom.enabled=false"]) assert.ok(args.includes(flag), flag);
  assert.ok(commands.at(-1).includes("--receipts"));
  assert.ok(commands.some((a) => a.includes("--before-attempt") && a.includes(x.ids[1])));
  assert.notEqual((await x.launch()).code, 0);
  assert.deepEqual(x.receipt(), first);
  assert.equal(x.trace().filter((a) => a[2] === "measure").length, 1);
});

test("a fresh nested site is created only by the recorder", async (t) => {
  const x = await setup(t, 1);
  const site = join(x.dir, "fresh/site");
  const { code, output } = await x.launch("fresh", { DOTCORE_SITE_DIR: site });
  assert.equal(code, 0, output);
  const receipt = x.receipt();
  assert.equal(receipt.copyVerified, true);
  assert.ok(BigInt(receipt.preflight.diskFreeBytes) > 0n);
  assert.ok(BigInt(receipt.postflight.diskFreeBytes) > 0n);
});

for (const [name, env] of [
  ["unset site", () => ({ DOTCORE_SITE_DIR: undefined })],
  ["empty cache", () => ({ DOTCORE_CACHE_DIR: "" })],
  ["absent cache", (dir) => ({ DOTCORE_CACHE_DIR: join(dir, "missing") })],
  ["regular file", (dir) => ({ DOTCORE_SITE_DIR: join(dir, "trace") })],
  ["dangling symlink", (dir) => ({ DOTCORE_SITE_DIR: join(dir, "broken") + "/" })],
  ["dangling ancestor", (dir) => ({ DOTCORE_SITE_DIR: join(dir, "broken") + "//site" })],
]) {
  test("disk preflight withholds before preparation: " + name, async (t) => {
    const x = await setup(t, 1);
    symlinkSync("missing", join(x.dir, "broken"));
    assert.notEqual((await x.launch("ok", env(x.dir))).code, 0);
    assert.equal(x.receipt().reason, "reading_missing");
    assert.equal(existsSync(join(x.dir, "prepared")), false);
  });
}

test("a fresh site cannot skip a non-writable parent", { skip: process.getuid() === 0 }, async (t) => {
  const x = await setup(t, 1);
  const parent = join(x.dir, "readonly");
  mkdirSync(parent, { mode: 0o500 });
  try {
    assert.notEqual((await x.launch("ok", { DOTCORE_SITE_DIR: join(parent, "site") })).code, 0);
    assert.equal(x.receipt().reason, "reading_missing");
    assert.equal(existsSync(join(x.dir, "prepared")), false);
  } finally {
    chmodSync(parent, 0o700);
  }
});

test("disk preflight checks the actual site path again after preparation", async (t) => {
  const x = await setup(t, 1);
  const { code } = await x.launch("invalid-site", { DOTCORE_SITE_DIR: join(x.dir, "fresh") });
  assert.notEqual(code, 0);
  assert.equal(existsSync(join(x.dir, "prepared")), true);
  assert.equal(x.receipt().reason, "reading_missing");
  assert.equal(x.trace().some((args) => args[2] === "measure"), false);
});

test("vm_stat already excludes speculative pages from Pages free", () => {
  const stats = (pageSize) => [
    "Mach Virtual Memory Statistics: (page size of " + pageSize + " bytes)",
    "Pages free: 3.",
    "Pages inactive: 7.",
    "Pages speculative: 12.",
  ].join("\n");
  assert.deepEqual(preflight.appleMemory(stats(16384)), {
    strictFreeBytes: "49152", hostAvailableBytes: "163840",
  });
  for (const size of [0, -1]) assert.throws(() => preflight.appleMemory(stats(size)), /page size/);
});

test("an unassigned future launch does not fail the completed host or pass the campaign", async (t) => {
  const x = await setup(t, 3);
  x.plan.attempts[2].host = 2;
  x.subset.attemptIds = x.approval.attemptIds = x.ids.slice(0, 2);
  for (let i = 0; i < 2; ++i) {
    const { code, output } = await x.launch();
    assert.equal(code, 0, output);
    assert.deepEqual(JSON.parse(output.trim().split("\n").at(-1)), { localPassed: true, campaignPassed: false });
  }
  assert.deepEqual(x.trace().filter((a) => a[2] === "measure").map((a) => a[a.indexOf("--attempt-id") + 1]),
    x.subset.attemptIds);
  assert.equal(existsSync(join(x.root, "receipts", x.ids[2] + ".json")), false);
});

for (const mode of ["package-issue", "unverified", "uncertain", "missing-row"]) {
  test("a positive local row cannot excuse " + mode, async (t) => {
    const x = await setup(t);
    x.plan.attempts[1].host = 2;
    x.subset.attemptIds = x.approval.attemptIds = [x.ids[0]];
    const { code, output } = await x.launch(mode);
    assert.notEqual(code, 0);
    assert.match(output, /"localPassed":false/);
    assert.doesNotMatch(output, /"campaignPassed":true/);
  });
}

test("a partial campaign can advance only after the completed row and next prefix both pass", async (t) => {
  const x = await setup(t);
  const { code, output } = await x.launch();
  assert.equal(code, 0, output);
  assert.deepEqual(JSON.parse(output.trim().split("\n").at(-1)), { localPassed: true, campaignPassed: true });
  assert.deepEqual(x.trace().map((args) =>
    args[2] === "measure" ? "measure" : args.includes("--before-attempt") ? "gate"
      : args.includes("--validate-only") ? "validate" : "assess"),
    ["validate", "gate", "measure", "assess", "gate", "measure", "assess"]);
  assert.equal((await x.launch()).code, 0);
  assert.equal(x.trace().filter((a) => a[2] === "measure").length, 2);
});

for (const reason of [
  "reserve", "pressure", "reading_stale", "reading_missing", "settings_mismatch",
  "provenance_mismatch", "preparation_failed",
]) {
  test("an unpublished pre-create failure retains the terminal: " + reason, async (t) => {
    const x = await setup(t);
    const { code } = await x.launch("pre-create:" + reason);
    assert.notEqual(code, 0);
    const receipt = x.receipt();
    assert.equal(receipt.disposition, "preparation_failed");
    assert.equal(receipt.reason, reason);
    assert.deepEqual(receipt.terminal, {
      outcome: "failed", sessionOutcome: "failed", reason,
      cleanupConfirmed: true, publicationConfirmed: false, scenarioRecords: [],
    });
    assert.equal(receipt.copyVerified, false);
    assert.equal(receipt.records, undefined);
    assert.equal(x.receipt(1).disposition, "stopped_by_prior_result");
    assert.deepEqual(x.bodies, []);
    assert.equal(x.trace().filter((args) => args[2] === "measure").length, 1);
  });
}

test("a contradicted forecast stops the sequence even if a later gate would allow dispatch", async (t) => {
  const x = await setup(t);
  assert.notEqual((await x.launch("forecast")).code, 0);
  assert.equal(x.receipt(1).reason, "prior_result");
  assert.equal(x.trace().filter((a) => a[2] === "measure").length, 1);
});

for (const mode of ["lost", "cleanup", "partial", "torn", "conflict", "timeout", "cancel"]) {
  test("preserve negative evidence and stop: " + mode, { timeout: 15000 }, async (t) => {
    const x = await setup(t);
    if (mode === "timeout") {
      x.plan.attempts[0].durationMs = 250;
      Object.assign(x.plan.attempts[0].scenarios[0], { requestMs: 100, waveMs: 150 });
    }
    const { code, output } = await x.launch(mode);
    assert.notEqual(code, 0);
    assert.doesNotMatch(output, /PRIVATE_SENTINEL|\.scratch|127\.0\.0\.1/);
    assert.match(output, /"localPassed":false,"campaignPassed":false/);
    const receipt = x.receipt();
    assert.equal(receipt.reason, {
      lost: "missing_terminal", cleanup: "cleanup_unconfirmed", partial: "recording_unconfirmed",
      torn: "copy_failed", conflict: "copy_failed", timeout: "deadline", cancel: "cancelled",
    }[mode]);
    if (mode === "lost") {
      assert.equal(receipt.terminal, undefined);
      assert.equal(receipt.records.length, 2);
    }
    if (mode === "partial") {
      assert.equal(receipt.terminal.publicationConfirmed, false);
      assert.equal(receipt.terminal.launchKey, undefined);
      assert.equal(receipt.records.length, 1);
    }
    if (["torn", "conflict"].includes(mode)) assert.equal(receipt.copyVerified, false);
    assert.equal(x.receipt(1).disposition, "stopped_by_prior_result");
    assert.notEqual((await x.launch()).code, 0);
    assert.equal(x.trace().filter((a) => a[2] === "measure").length, 1);
  });
}

for (const mode of ["subset", "provenance", "unauthorized", "missing", "prepare-fail", "unsupported",
  ...(process.platform === "linux" ? ["busy", "reserve"] : [])]) {
  test("no measure child after " + mode, async (t) => {
    const x = await setup(t);
    if (mode === "subset") x.subset.attemptIds = x.ids.slice(1);
    if (mode === "provenance") x.plan.generatorDigest = "e".repeat(64);
    if (mode === "unauthorized") x.approval.expiresAtMs = 1;
    if (mode === "missing") x.approval.weightsReady = false;
    const { code } = await x.launch(mode);
    assert.notEqual(code, 0);
    assert.equal(x.trace().filter((a) => a[2] === "measure").length, 0);
    if (mode === "subset") return;
    assert.equal(x.receipt().reason, {
      provenance: "provenance_mismatch", unauthorized: "unauthorized", missing: "missing_weights",
      "prepare-fail": "preparation_failed", unsupported: "unsupported", busy: "interference", reserve: "reserve",
    }[mode]);
    if (mode === "reserve") assert.ok(existsSync(join(x.dir, "prepared")));
  });
}

test("an occupied owner cannot launch; recovery preserves orphaned bytes without inventing a receipt", async (t) => {
  const x = await setup(t);
  const attemptId = x.ids[0];
  mkdirSync(join(x.root, "local", attemptId), { recursive: true, mode: 0o700 });
  const identity = { attemptId, campaignId: x.plan.campaignId, planDigest: x.subset.planDigest,
    suite: "WORKLOAD_SUITE_WORKLOAD_V1" };
  const line = { recordId: "e".repeat(32), key: { deploymentId: "runner-" + "a".repeat(56),
    lifecycleGeneration: "1", engineStart: "1" }, memory: { scenario: { number: 1, workload: { identity } } } };
  const bytes = JSON.stringify(line) + "   \n";
  writeFileSync(join(x.dir, "site/telemetry/records/2026-01-01.jsonl"), bytes);
  const lock = join(x.owner, "active");
  writeFileSync(lock, JSON.stringify({ subset: x.subset, pid: 2147483647 }));
  assert.notEqual((await x.launch()).code, 0);
  assert.equal(readFileSync(join(x.root, "records", attemptId + ".jsonl"), "utf8"), bytes);
  assert.equal(existsSync(join(x.root, "receipts", attemptId + ".json")), false);
  assert.ok(existsSync(lock));
  assert.equal(x.trace().length, 0);
});

test("on restart only an untouched row can run, after re-assessing the earlier launch", async (t) => {
  const x = await setup(t);
  mkdirSync(join(x.root, "receipts"), { mode: 0o700 });
  const first = { campaignId: x.plan.campaignId, planDigest: x.subset.planDigest, attemptId: x.ids[0],
    reason: "finished", disposition: "completed", terminal: { cleanupConfirmed: true, publicationConfirmed: true },
    copyVerified: true };
  const file = join(x.root, "receipts", x.ids[0] + ".json");
  writeFileSync(file, JSON.stringify(first));
  const { code, output } = await x.launch();
  assert.equal(code, 0, output);
  assert.equal(readFileSync(file, "utf8"), JSON.stringify(first));
  assert.deepEqual(x.trace().filter((a) => a[2] === "measure").map((a) => a[a.indexOf("--attempt-id") + 1]), [x.ids[1]]);
  assert.ok(x.trace()[1].includes("--receipts"));
  assert.ok(x.trace()[2].includes("--before-attempt"));
});

test("a crash after reservation cannot dispatch a replacement or imply cleanup", async (t) => {
  const x = await setup(t);
  mkdirSync(join(x.root, "local", x.ids[0]), { recursive: true, mode: 0o700 });
  writeFileSync(join(x.root, "local", x.ids[0], "handle"), "PRIVATE_SENTINEL");
  const { code, output } = await x.launch();
  assert.notEqual(code, 0);
  assert.doesNotMatch(output, /PRIVATE_SENTINEL/);
  assert.equal(x.trace().filter((a) => a[2] === "measure").length, 0);
  assert.ok(!existsSync(join(x.root, "receipts", x.ids[0] + ".json")));
});
