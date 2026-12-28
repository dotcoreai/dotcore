import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { join, resolve } from "node:path";
import test from "node:test";
import { pathToFileURL } from "node:url";

const cwd = resolve(import.meta.dirname, "../..");
const value = "relative path/'$HOME; $(false) *";
const measureArgs = ["--full-gpu", "--device", value];
const revision = "a".repeat(40);
const pinnedModes = ["pinned", "missing-build", "wrong-node", "wrong-catalog"];

function fakeNix(dir) {
  const source = `git+${pathToFileURL(cwd)}?rev=${revision}#dotcore`;
  return `#!/usr/bin/env node
require("node:assert/strict").deepEqual(process.argv.slice(2),
  ["build", "--no-link", "--print-out-paths", "--no-write-lock-file", ${JSON.stringify(source)}]);
console.log(${JSON.stringify(join(dir, "package"))});`;
}

function fixture(t) {
  mkdirSync(join(cwd, ".scratch"), { recursive: true });
  const dir = mkdtempSync(join(cwd, ".scratch/workload-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const run = (...args) =>
    spawnSync("just", args, { cwd, env: { ...process.env, PATH: `${dir}:${process.env.PATH}` }, encoding: "utf8" });
  return { dir, run };
}

test("workload recipes preserve relative paths and literal arguments", (t) => {
  const { dir, run } = fixture(t);
  writeFileSync(join(dir, "dotc"), `#!/usr/bin/env node
console.log(JSON.stringify([process.cwd(), ...process.argv.slice(2)]));`, { mode: 0o700 });

  for (const action of ["launch", "inspect", "vram", "teardown"]) {
    const ids = action === "launch" ? ["model name", "profile $1"] : [];
    const flags = action === "launch" ? ["--model-id", ids[0], "--profile-id", ids[1]] : [];
    const result = run(`dev::workload::${action}`, ...ids, "--handle", value);
    assert.equal(result.status, 0, result.stderr);
    assert.deepEqual(JSON.parse(result.stdout), [
      join(cwd, "dev"), "dev", "workload", action, ...flags, "--handle", value,
    ]);
  }
});

test("pinned preparation and rejected overrides never launch a workload", (t) => {
  const { dir, run } = fixture(t);
  writeFileSync(join(dir, "nix"), fakeNix(dir), { mode: 0o700 });

  const prepared = run("dev::workload::package", revision);
  assert.equal(prepared.status, 0, prepared.stderr);
  assert.equal(prepared.stdout.trim(), join(dir, "package"));
  assert.match(run("dev::workload::package", "HEAD").stderr, /full revision/);
  for (const flag of ["--catalog-dir=/other", "--development-catalog"]) {
    const result = run("dev::workload::measure-chat-pinned", revision, "model", "profile", "answer", join(dir, "out"), flag);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /catalog override/);
  }
});

// Exercise the recipe with no inherited stdin, as on the remote executor.
for (const mode of ["pass", "wrong", "eof", "deadline", "cleanup", "partial", "suite", ...pinnedModes]) {
  test(`controlled qualification: ${mode}`, { timeout: 15000 }, async (t) => {
    const { dir } = fixture(t);
    const server = createServer((req, res) => {
      let raw = "";
      req.on("data", (data) => {
        raw += data;
      });
      req.on("end", () => {
        const body = JSON.parse(raw);
        if (body.stream) {
          res.write('data: {"choices":[{"delta":{"content":""}}]}\n\n');
          res.write('data: {"choices":[{"delta":{"content":"hello"}}]}\n\n');
          res.end('data: {"usage":{"prompt_tokens":8,"completion_tokens":100}}\n\ndata: [DONE]\n\n');
          return;
        }
        if (body.max_tokens < 0) {
          res.writeHead(400);
          res.end();
          return;
        }
        const message = { content: mode === "wrong" ? "PRIVATE_SENTINEL" : "42" };
        if (body.chat_template_kwargs?.enable_thinking) message.reasoning_content = "PRIVATE_SENTINEL";
        if (body.tools)
          message.tool_calls = [{ function: { name: "weather", arguments: '{"city":"Paris"}' } }];
        res.end(
          JSON.stringify({ choices: [{ message }], usage: { prompt_tokens: 8, completion_tokens: 1 } }),
        );
      });
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    t.after(() => server.close());
    const pinned = pinnedModes.includes(mode);
    const bin = pinned ? join(dir, "package/bin") : dir;
    if (pinned) {
      mkdirSync(bin, { recursive: true });
      writeFileSync(join(dir, "nix"), fakeNix(dir), { mode: 0o700 });
      writeFileSync(join(dir, "dotc"), "#!/bin/sh\nexit 3\n", { mode: 0o700 });
    }
    writeFileSync(join(bin, "dotc"), fake(), { mode: 0o700 });
    const cases = mode === "suite" ? "thinking_on,thinking_off,tool,refusal,stream" : "answer";
    const recipe = pinned ? ["dev::workload::measure-chat-pinned", revision] : ["dev::workload::measure-chat"];
    const child = spawn("just", [...recipe, "model", "profile", cases, join(dir, "out"), ...measureArgs], {
      cwd,
      stdio: ["ignore", "pipe", "pipe"],
      env: {
        ...process.env,
        PATH: `${dir}:${process.env.PATH}`,
        MODE: mode,
        DOTCORE_CATALOG_DIR: "/override",
        DOTCORE_DEV_CATALOG_DIR: "/overlay",
        DOTCORE_SITE_DIR: join(dir, "site"),
        DOTCORE_CACHE_DIR: join(dir, "cache"),
        DOTCORE_DEV_SOURCE_FLAKE: "git+file:///workspace",
        PORT: server.address().port,
        DOTCORE_TELEMETRY_DIR: dir,
      },
    });
    let output = "";
    for (const stream of [child.stdout, child.stderr])
      stream.on("data", (chunk) => {
        output += chunk;
      });
    const [code] = await once(child, "close");
    assert.equal(code === 0, ["pass", "suite", "pinned"].includes(mode), output);
    if (pinned && mode !== "pinned") assert.match(output, /revision mismatch/);
    assert.doesNotMatch(output, /PRIVATE_SENTINEL/);
    const plan = JSON.parse(readFileSync(join(dir, "out/plan.json")));
    if (mode === "suite") {
      const records = readFileSync(join(dir, "out/records/2026-12-01.jsonl"), "utf8");
      assert.doesNotMatch(records, /PRIVATE_SENTINEL|Paris|weather/);
      const scenarios = records
        .trim()
        .split("\n")
        .map(JSON.parse)
        .slice(0, -1)
        .map((r) => r.memory.scenario);
      assert.deepEqual(
        scenarios.map((s) => s.verdict.case),
        plan[0].cases,
      );
      assert.deepEqual(
        scenarios.slice(4).map((s) => s.verdict.timing.remainingTokens),
        [99, 99, 99, 99],
      );
      return;
    }
    assert.deepEqual(plan[0].cases, ["QUALIFICATION_CASE_ANSWER"]);
    if (pinned || ["pass", "wrong", "cleanup"].includes(mode)) {
      const records = readFileSync(join(dir, "out/records/2026-12-01.jsonl"), "utf8");
      const original = readFileSync(join(dir, "2026-12-01.jsonl"), "utf8");
      assert.equal(records, original.slice(original.indexOf("\n") + 1));
      const lines = records.trim().split("\n").map(JSON.parse);
      assert.deepEqual(
        lines.map((line) => line.recordId),
        ["s1", "l"],
      );
      assert.equal(
        lines[0].memory.scenario.verdict.answerMatch,
        mode === "wrong" ? "CHECK_OUTCOME_FAIL" : "CHECK_OUTCOME_PASS",
      );
    }
  });
}

function fake() {
  return `#!/usr/bin/env node
const fs = require('node:fs');
const assert = require('node:assert/strict');
assert.equal(process.cwd(), ${JSON.stringify(join(cwd, "dev"))});
assert.deepEqual(process.argv.slice(-3), ${JSON.stringify(measureArgs)});
const {MODE,PORT,DOTCORE_TELEMETRY_DIR:root}=process.env;
if (${JSON.stringify(pinnedModes)}.includes(MODE)) {
  const env=process.env;
  if(env.DOTCORE_CATALOG_DIR || env.DOTCORE_DEV_CATALOG_DIR ||
    env.DOTCORE_SITE_DIR!==root+'/site' || env.DOTCORE_CACHE_DIR!==root+'/cache' ||
    env.DOTCORE_DEV_SOURCE_FLAKE!=='git+file:///workspace' || !process.argv.includes('--full-gpu'))process.exit(4);
}
const arg = flag => process.argv[process.argv.indexOf(flag)+1];
const send = (event,payload) => console.log(JSON.stringify({format_version:2,operation:'measure',event,payload}));
if(MODE==='eof')process.exit(2);
if(MODE==='deadline'){send('terminal',{reason:'deadline',cleanup_confirmed:true});process.exit(1);}
const key={deploymentId:'d',engineStart:'1',lifecycleGeneration:'2'};
const record_path=root+'/2026-12-01.jsonl';
const attemptId=arg('--attempt-id');
const lines=[{recordId:'unrelated',key:{deploymentId:'other'}}];
require('node:readline').createInterface({input:process.stdin}).on('line',line=>{
 const {command,number,verdict,outcome,observed}=JSON.parse(line);
 if(command==='begin')send('began',{number});
 if(command==='end'){
   if(MODE!=='suite' && (observed.promptTokens!=8 || observed.completionTokens!=1))process.exit(3);
   if(MODE!=='partial')lines.push({recordId:'s'+number,key,memory:{scenario:{number,verdict}}});
   send('ended',{number});
 }
 if(command==='finish'){
   const build=MODE==='missing-build'?undefined:{
     nodeRevision:MODE==='wrong-node'?'other':'${revision}',catalogRevision:MODE==='wrong-catalog'?'other':'${revision}'
   };
   lines.push({recordId:'l',key,launch:{build,development:{controlled:{attemptId}}}});
   fs.writeFileSync(record_path,lines.map(l=>JSON.stringify(l)).join('\\n')+'\\n');
   const scenarios = MODE==='suite'?8:1;
   send('terminal',{outcome:'finished',startup_outcome:'STARTUP_OUTCOME_READY',session_outcome:'finished',cleanup_confirmed:MODE!=='cleanup',publication_confirmed:true,launch_key:key,launch_record_id:'l',record_path,scenarios,scenario_records:Array.from({length:scenarios},(_,i)=>({number:i+1,record_id:'s'+(i+1),outcome:MODE==='wrong'?'failed':'finished'}))});
   process.exit(0);
 }
});
send('ready',{loopback_endpoints:[{host:'127.0.0.1',host_port:Number(PORT),port_name:'http'}]});`;
}
