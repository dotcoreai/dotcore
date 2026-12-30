import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { createRequire } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as sleep } from "node:timers/promises";

const require = createRequire("/usr/local/lib/node_modules/n8n/package.json");
const app = require("yaml").parse(readFileSync("/app.yaml", "utf8"));
const [service] = app.graph.services;
// The container already runs under tini; keep the shell and its children in one killable group.
const [, , command, ...args] = service.command;
const data = service.storageBindings[0].mountPath;
const database = `${data}/database.sqlite`;
const marker = `${data}/.dotcore-initializing`;
const endpoint = `http://127.0.0.1:${service.ports[0].portNumber}`;
const env = { ...process.env };
for (const binding of service.configurationBindings) {
  env[binding.environmentVariable] = binding.literalValue ?? endpoint;
}
env.N8N_INSTANCE_OWNER_EMAIL = "owner@example.test";
env.N8N_INSTANCE_OWNER_PASSWORD_HASH = require("bcryptjs").hashSync(
  randomUUID(),
  10,
);
env.DOTCORE_INFERENCE_BASE_URL = "http://127.0.0.1:8080/v1";

// Interrupt after SQLite creates its file, so a file-existence check alone cannot recover.
await launch("interrupt");
await launch("recover");
verifyCredential();

// Refuse a real import into an established database. It must not serve the stale key.
const db = new DatabaseSync(database);
db.exec(`CREATE TRIGGER refuse_import BEFORE INSERT ON credentials_entity
  BEGIN SELECT RAISE(ABORT, 'test import failure'); END`);
await launch("refuse");
db.exec("DROP TRIGGER refuse_import");
db.close();
await launch("restart");
verifyCredential();
console.log("n8n credential startup checks passed");

async function launch(scenario) {
  console.log(`Checking ${scenario}`);
  env.DOTCORE_INFERENCE_API_KEY = randomUUID();
  const child = spawn(command, args, {
    env,
    detached: true,
    stdio: ["ignore", "pipe", "pipe"],
  });
  const closed = once(child, "close");
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.on("data", (chunk) => (output += chunk));
  }

  const deadline = Date.now() + 180_000;
  let ready = false;
  while (child.exitCode === null && child.signalCode === null) {
    assert(Date.now() < deadline, `Timed out during ${scenario}`);
    if (scenario === "interrupt" && existsSync(database)) {
      process.kill(-child.pid, "SIGKILL");
      break;
    }
    const response = await fetch(endpoint + service.readiness.httpGet.path, {
      signal: AbortSignal.timeout(1000),
    }).catch(() => null);
    if (response?.ok) {
      ready = true;
      child.kill("SIGTERM");
      break;
    }
    await sleep(100);
  }

  const [code, signal] = await Promise.race([
    closed,
    sleep(45_000, null, { ref: false }).then(() =>
      assert.fail("Shutdown timed out"),
    ),
  ]);
  assert(!output.includes(env.DOTCORE_INFERENCE_API_KEY), "Key leaked to logs");
  assert.equal(existsSync(marker), scenario === "interrupt");
  if (scenario === "interrupt") return assert.equal(signal, "SIGKILL");
  assert.equal(
    output.includes("n8n ready on 127.0.0.1"),
    scenario === "recover",
  );
  if (scenario === "refuse") {
    assert.equal(code, 1);
    assert(!output.includes("n8n ready on"));
    assert(output.includes("credential import failed"));
    return;
  }
  assert(ready, "Server exited before readiness");
  assert.equal(code, 0);
}

function verifyCredential() {
  for (const file of readdirSync(data, {
    recursive: true,
    withFileTypes: true,
  })) {
    if (!file.isFile()) continue;
    const bytes = readFileSync(`${file.parentPath}/${file.name}`);
    assert(
      !bytes.includes(env.DOTCORE_INFERENCE_API_KEY),
      "Key leaked to storage",
    );
  }
  // Keep decrypted output in a private pipe, never in assertion diffs, logs or files.
  const result = spawnSync(
    "n8n",
    ["export:credentials", "--all", "--decrypted"],
    {
      encoding: "utf8",
      timeout: 60_000,
    },
  );
  assert.equal(result.status, 0);
  let credentials;
  try {
    credentials = JSON.parse(result.stdout);
  } catch {
    assert.fail("Expected JSON from credential export");
  }
  assert.equal(credentials.length, 1);
  const [credential] = credentials;
  assert.equal(credential.id, "dotcoreInference");
  assert.equal(credential.type, "openAiApi");
  assert(
    credential.data.apiKey === env.DOTCORE_INFERENCE_API_KEY,
    "Wrong inference key",
  );
  assert.equal(credential.data.url, env.DOTCORE_INFERENCE_BASE_URL);
}
