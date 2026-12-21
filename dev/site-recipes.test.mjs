//! Verifies that development site recipes are thin workspace-scoped `dotc` delegations.

import assert from "node:assert/strict";
import { chmod, mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";
import test from "node:test";

const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

async function fixture(t) {
  const root = await mkdtemp(path.join(tmpdir(), "dotcore-site-recipes-"));
  t.after(() => rm(root, { force: true, recursive: true }));
  const bin = path.join(root, "bin");
  await mkdir(bin);
  const calls = path.join(root, "calls");
  const held = path.join(root, "backend-held");
  const site = path.join(root, "workspace-site");
  const catalog = path.join(root, "workspace-catalog");
  await writeFile(path.join(bin, "dotc"), `#!/bin/sh
printf 'dotc' >> "$TEST_CALLS"
printf ' <%s>' "$@" >> "$TEST_CALLS"
printf '\n' >> "$TEST_CALLS"
if test -f "$TEST_HELD"; then
  printf 'cannot reset site at %s; stop the backend and retry\n' "$DOTCORE_SITE_DIR" >&2
  exit 1
fi
printf 'Site reset\n'
`);
  await writeFile(path.join(bin, "process-compose"), `#!/bin/sh
# The guards probe the endpoint, and a probe is not a process control: it answers, and it is not
# recorded, so the call assertions stay about real controls.
case "$*" in
  *"project state"*) exit 0 ;;
esac
printf 'process-compose' >> "$TEST_CALLS"
printf ' <%s>' "$@" >> "$TEST_CALLS"
printf '\n' >> "$TEST_CALLS"
for argument in "$@"; do
  if test "$argument" = down; then rm -f "$TEST_HELD"; fi
done
`);
  await chmod(path.join(bin, "dotc"), 0o755);
  await chmod(path.join(bin, "process-compose"), 0o755);
  const environment = {
    ...process.env,
    PATH: `${bin}:${process.env.PATH}`,
    DOTCORE_SITE_DIR: site,
    DOTCORE_CATALOG_DIR: catalog,
    DOTCORE_MACHINE_HOST: "192.0.2.44",
    DOTCORE_BACKEND_RUN_MODE: "dev",
    PC_SOCKET_PATH: path.join(root, "process-compose.sock"),
    TEST_CALLS: calls,
    TEST_HELD: held,
  };
  delete environment.DOTCORE_YES;
  delete environment.DOTCORE_SKIP_RUNTIME_CLEANUP;
  const runWith = (overrides, ...arguments_) => spawnSync("just", ["dev", ...arguments_], {
    cwd: repositoryRoot,
    encoding: "utf8",
    env: { ...environment, ...overrides },
  });
  const run = (...arguments_) => runWith({}, ...arguments_);
  return { calls, catalog, environment, held, run, runWith, site };
}

test("site initialization and reset behave alike for every backend build", async (t) => {
  const { held, runWith } = await fixture(t);

  for (const command of ["site-init", "site-reset"]) {
    for (const mode of ["nix", "dev", "dev-release", undefined]) {
      const result = runWith({ DOTCORE_BACKEND_RUN_MODE: mode }, command, "simulated", "docker");
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stdout, "Site reset\n");
    }
  }

  await writeFile(held, "held");
  const failed = runWith({ DOTCORE_BACKEND_RUN_MODE: "nix" }, "site-reset", "simulated", "docker");
  assert.notEqual(failed.status, 0);
  assert.equal(failed.stdout, "");
});

test("site-reset delegates one exact workspace reset to dotc", async (t) => {
  const { calls, catalog, run, site } = await fixture(t);

  const reset = run("site-reset", "simulated", "docker");

  assert.equal(reset.status, 0, reset.stderr);
  assert.equal(reset.stdout, "Site reset\n");
  assert.equal(await readFile(calls, "utf8"), `dotc <site> <reset> <--site-dir> <${site}> <--catalog-dir> <${catalog}> <--host> <192.0.2.44> <--inference> <simulated> <--applications> <docker> <--non-interactive> <--no-auth>\n`);
});

test("site-init and site-reset declare Apple inference ephemeral and leave other choices untouched", async (t) => {
  const { calls, catalog, run, site } = await fixture(t);
  const prefix = (command) => `dotc <site> <${command}> <--site-dir> <${site}> <--catalog-dir> <${catalog}> <--host> <192.0.2.44>`;

  for (const command of ["site-init", "site-reset"]) {
    const result = run(command, "apple", "docker");
    assert.equal(result.status, 0, result.stderr);
  }
  const init = run("site-init", "simulated", "docker");
  assert.equal(init.status, 0, init.stderr);

  assert.equal(await readFile(calls, "utf8"), [
    `${prefix("init")} <--inference> <apple> <--applications> <docker> <--non-interactive> <--native-workload-lifetime> <ephemeral> <--no-auth>`,
    `${prefix("reset")} <--inference> <apple> <--applications> <docker> <--non-interactive> <--native-workload-lifetime> <ephemeral> <--no-auth>`,
    `${prefix("init")} <--inference> <simulated> <--applications> <docker> <--non-interactive> <--no-auth>`,
    "",
  ].join("\n"));
});

test("site-init and site-reset pass simulated hardware to dotc as inference choices", async (t) => {
  const { calls, catalog, run, site } = await fixture(t);
  const prefix = (command) => `dotc <site> <${command}> <--site-dir> <${site}> <--catalog-dir> <${catalog}> <--host> <192.0.2.44>`;

  assert.equal(run("site-init", "simulated:rtx-5090,simulated:rtx-4090", "docker").status, 0);
  assert.equal(run("site-reset", "simulated:mac-64g", "none").status, 0);

  assert.equal(await readFile(calls, "utf8"), [
    `${prefix("init")} <--inference> <simulated:rtx-5090> <--inference> <simulated:rtx-4090> <--applications> <docker> <--non-interactive> <--no-auth>`,
    `${prefix("reset")} <--inference> <simulated:mac-64g> <--applications> <none> <--non-interactive> <--no-auth>`,
    "",
  ].join("\n"));
});

test("site-init and site-reset expand comma-separated choices into repeated flags", async (t) => {
  const { calls, catalog, run, site } = await fixture(t);
  const prefix = (command) => `dotc <site> <${command}> <--site-dir> <${site}> <--catalog-dir> <${catalog}> <--host> <192.0.2.44>`;

  for (const [command, inference, applications] of [
    ["site-init", "nvidia, apple", "docker,simulated,"],
    ["site-reset", "simulated,", "none"],
  ]) {
    const result = run(command, inference, applications);
    assert.equal(result.status, 0, result.stderr);
  }

  assert.equal(await readFile(calls, "utf8"), [
    `${prefix("init")} <--inference> <nvidia> <--inference> <apple> <--applications> <docker> <--applications> <simulated> <--non-interactive> <--native-workload-lifetime> <ephemeral> <--no-auth>`,
    `${prefix("reset")} <--inference> <simulated> <--applications> <none> <--non-interactive> <--no-auth>`,
    "",
  ].join("\n"));
});

for (const [command, outcome] of [["site-init", "initialized"], ["site-reset", "reset"]]) {
  test(`${command} with no arguments configures a simulated site with the real CLI`, async (t) => {
    const { environment, site } = await isolatedSite(t);
    const marker = path.join(site, "retained-marker");
    if (command === "site-reset") {
      const initial = spawnSync("just", ["dev::site-init", "simulated:rtx-5090", "simulated"], {
        cwd: repositoryRoot,
        encoding: "utf8",
        env: environment,
        timeout: 300_000,
      });
      assert.equal(initial.status, 0, initial.stdout + initial.stderr);
      await writeFile(marker, "retained");
    }

    const result = runInTerminal(environment, ["just", "dev::" + command], [
      ["Inference (", "simulated:rtx-4090\n"],
      ["Applications (", "simulated\n"],
    ]);

    assert.equal(result.status, 0, result.stdout + result.stderr);
    assert.match(result.stdout, new RegExp(`Site ${outcome}`));
    assert.match(result.stdout, /\binference +simulated\r?\n/);
    assert.match(result.stdout, /\bapplications +simulated\r?\n/);
    assert.match(await readFile(path.join(site, "node.yaml"), "utf8"), /- rtx-4090\b/);
    await assert.rejects(readFile(marker, "utf8"), { code: "ENOENT" });
  });
}

test("guided product setup still rejects --no-auth in a terminal", async (t) => {
  const { environment, site } = await isolatedSite(t);
  const result = runInTerminal(environment, ["dotc", "site", "init", "--interactive", "--no-auth"], []);

  assert.equal(result.status, 2, result.stdout + result.stderr);
  assert.match(result.stdout, /guided setup requires an administrator/);
  await assert.rejects(readFile(path.join(site, "site.yaml"), "utf8"), { code: "ENOENT" });
});

test("no-argument recipes require a terminal before running dotc", async (t) => {
  const { calls, run } = await fixture(t);

  for (const command of ["site-init", "site-reset"]) {
    const result = run(command);
    assert.equal(result.status, 2, result.stderr);
    assert.match(result.stderr, /pass both inference and applications/);
  }
  await assert.rejects(readFile(calls, "utf8"), { code: "ENOENT" });
});

test("terminal recipes pass the selected Apple lifetime and leave reset confirmation to dotc", async (t) => {
  const { calls, catalog, environment, site } = await fixture(t);
  const prefix = (command) => `dotc <site> <${command}> <--site-dir> <${site}> <--catalog-dir> <${catalog}> <--host> <192.0.2.44>`;

  for (const [command, lifetime] of [["site-init", ""], ["site-reset", "ephemeral"]]) {
    const result = runInTerminal(environment, ["just", "dev::" + command], [
      ["Inference (", "apple\n"],
      ["Applications (", "none\n"],
      ["Native workloads (", `${lifetime}\n`],
    ]);
    assert.equal(result.status, 0, result.stdout + result.stderr);
  }

  assert.equal(await readFile(calls, "utf8"), [
    `${prefix("init")} <--inference> <apple> <--applications> <none> <--non-interactive> <--native-workload-lifetime> <persistent> <--no-auth>`,
    `${prefix("reset")} <--inference> <apple> <--applications> <none> <--native-workload-lifetime> <ephemeral> <--no-auth>`,
    "",
  ].join("\n"));
});

test("cancelling workload selection stops reset before any dotc call", async (t) => {
  const { calls, environment } = await fixture(t);
  const result = runInTerminal(environment, ["just", "dev::site-reset"], [
    ["Inference (", "simulated\n"],
    ["Applications (", "\u0004"],
  ]);

  assert.equal(result.status, 130, result.stdout + result.stderr);
  await assert.rejects(readFile(calls, "utf8"), { code: "ENOENT" });
});

test("site-init and site-reset refuse exactly one of the choices before running dotc", async (t) => {
  const { calls, run } = await fixture(t);

  for (const command of ["site-init", "site-reset"]) {
    for (const arguments_ of [["simulated"], ["", "docker"]]) {
      const result = run(command, ...arguments_);

      assert.equal(result.status, 2, `${command} ${arguments_.join(",")}`);
      assert.equal(result.stdout, "");
      assert.match(result.stderr, /pass both inference and applications, or neither to be asked/);
    }
  }
  await assert.rejects(readFile(calls, "utf8"), { code: "ENOENT" });
});

test("site-reset forwards --yes and --skip-runtime-cleanup only for the value 1", async (t) => {
  const { calls, catalog, runWith, site } = await fixture(t);
  const command = `dotc <site> <reset> <--site-dir> <${site}> <--catalog-dir> <${catalog}> <--host> <192.0.2.44> <--inference> <simulated> <--applications> <docker> <--non-interactive> <--no-auth>`;

  for (const value of ["1", "0"]) {
    const reset = runWith({ DOTCORE_YES: value, DOTCORE_SKIP_RUNTIME_CLEANUP: value }, "site-reset", "simulated", "docker");
    assert.equal(reset.status, 0, reset.stderr);
  }
  const invalid = runWith({ DOTCORE_SKIP_RUNTIME_CLEANUP: "true" }, "site-reset", "simulated", "docker");

  assert.equal(invalid.status, 2);
  assert.equal(invalid.stdout, "");
  assert.match(invalid.stderr, /DOTCORE_SKIP_RUNTIME_CLEANUP must be 1 or unset/);
  assert.equal(await readFile(calls, "utf8"), `${command} <--yes> <--skip-runtime-cleanup>\n${command}\n`);
});

test("a held backend is not stopped and retry succeeds only after dev down", async (t) => {
  const { calls, held, run, site } = await fixture(t);
  await writeFile(held, "held");

  const blocked = run("site-reset", "simulated", "docker");

  assert.notEqual(blocked.status, 0);
  assert.equal(blocked.stdout, "");
  assert.match(blocked.stderr, new RegExp(`cannot reset site at ${escapeRegex(site)}; stop the backend and retry`));
  assert.equal((await readFile(calls, "utf8")).match(/process-compose/g), null);

  const down = run("down");
  assert.equal(down.status, 0, down.stderr);
  const retried = run("site-reset", "simulated", "docker");
  assert.equal(retried.status, 0, retried.stderr);
  assert.equal(retried.stdout, "Site reset\n");

  const recorded = await readFile(calls, "utf8");
  assert.equal(recorded.match(/^dotc /gm)?.length, 2);
  assert.equal(recorded.match(/^process-compose /gm)?.length, 1);
});

async function isolatedSite(t) {
  const scratch = path.join(repositoryRoot, ".scratch");
  await mkdir(scratch, { recursive: true });
  const root = await mkdtemp(path.join(scratch, "site-recipes-"));
  t.after(() => rm(root, { force: true, recursive: true }));
  const site = path.join(root, "site");
  const catalog = path.join(root, "catalog");
  for (const directory of ["engines", "models"]) {
    await mkdir(path.join(catalog, directory), { recursive: true });
  }
  const environment = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith("DOTCORE_")));
  return {
    site,
    environment: {
      ...environment,
      DOTCORE_SITE_DIR: site,
      DOTCORE_CATALOG_DIR: catalog,
      DOTCORE_CACHE_DIR: path.join(root, "cache"),
      DOTCORE_MACHINE_HOST: "127.0.0.1",
      DOCKER_HOST: `unix://${path.join(root, "no-docker.sock")}`,
      PC_SOCKET_PATH: path.join(root, "stack.sock"),
    },
  };
}

function runInTerminal(environment, command, replies) {
  const result = spawnSync("python3", [path.join(repositoryRoot, "dev/recipe-test-pty.py"), ...command], {
    cwd: repositoryRoot,
    encoding: "utf8",
    env: { ...environment, TERM: "dumb" },
    input: JSON.stringify(replies),
  });
  if (result.error) throw result.error;
  return result;
}

function escapeRegex(value) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}
