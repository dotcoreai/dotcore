import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { chatEndpoint, countingStream } from "./fake-chat.mjs";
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
  for (const flag of ["--catalog-dir=/other", "--development-catalog", "--development-source=/other", "--development-source"]) {
    const result = run("dev::workload::measure-chat-pinned", revision, "model", "profile", "answer", join(dir, "out"), flag);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, flag.startsWith("--development-source") ? /source override/ : /catalog override/);
  }
});

// Exercise the recipe with no inherited stdin, as on the remote executor.
for (const mode of [
  "pass", "wrong", "eof", "deadline", "cleanup", "partial", "unpublished", "lost-terminal",
  "suite", "incomplete-streams", ...pinnedModes,
]) {
  test(`controlled qualification: ${mode}`, { timeout: 15000 }, async (t) => {
    const { dir } = fixture(t);
    const { port, bodies } = await chatEndpoint(t, (body, res, index) => {
      if (body.stream) {
        if (mode === "incomplete-streams") {
          const fault = ["reasoning-only", "no-usage", "no-done", "malformed"][index];
          return countingStream(res, 100, fault);
        }
        // ChatV1 checks delivery and usage, not the sequence or an exact token target.
        return countingStream(res, [100, 98, 98, 100][index - 4], index === 6 ? "wrong" : undefined);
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
      res.end(JSON.stringify({ choices: [{ message }], usage: { prompt_tokens: 8, completion_tokens: 1 } }));
    });
    const pinned = pinnedModes.includes(mode);
    const bin = pinned ? join(dir, "package/bin") : dir;
    if (pinned) {
      mkdirSync(bin, { recursive: true });
      writeFileSync(join(dir, "nix"), fakeNix(dir), { mode: 0o700 });
      writeFileSync(join(dir, "dotc"), "#!/bin/sh\nexit 3\n", { mode: 0o700 });
    }
    writeFileSync(join(bin, "dotc"), fake(), { mode: 0o700 });
    const cases = mode === "suite" ? "thinking_on,thinking_off,tool,refusal,stream"
      : mode === "incomplete-streams" ? "stream" : "answer";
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
        PORT: port,
        QUALIFICATION_CONTEXT: "2048",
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
    const streams = ["STREAM_WARMUP", "STREAM_ONE", "STREAM_TWO", "STREAM_THREE"];
    const names = mode === "suite" ? ["THINKING_ON", "THINKING_OFF", "TOOL", "REFUSAL", ...streams]
      : mode === "incomplete-streams" ? streams : ["ANSWER"];
    assert.equal(plan[0].suite, "QUALIFICATION_SUITE_CHAT_V1");
    assert.deepEqual(plan[0].cases, names.map((name) => "QUALIFICATION_CASE_" + name));

    const copies = join(dir, "out/records");
    if (mode === "eof" || mode === "deadline") {
      assert.deepEqual(bodies, []);
      assert.match(output, mode === "eof" ? /EOF before ready/ : /"reason":"deadline"/);
      assert.deepEqual(readdirSync(copies), []);
      return;
    }
    assert.deepEqual(bodies, names.map(presetBody));

    const file = "2026-12-01.jsonl";
    const original = readFileSync(join(dir, file), "utf8");
    if (["lost-terminal", "unpublished", "partial"].includes(mode)) {
      assert.deepEqual(original.trim().split("\n").map((line) => JSON.parse(line).recordId),
        mode === "partial" ? ["unrelated", "l"] : ["unrelated", "s1", "l"]);
      if (mode === "lost-terminal") assert.match(output, /EOF before terminal/);
      if (mode === "unpublished") assert.match(output, /"publication_confirmed":false/);
      if (mode === "partial") assert.match(output, /Missing controlled records/);
      assert.deepEqual(readdirSync(copies), []);
      return;
    }
    if (mode === "cleanup") assert.match(output, /Cleanup unconfirmed/);
    const records = readFileSync(join(copies, file), "utf8");
    assert.equal(records, original.slice(original.indexOf("\n") + 1));
    assert.doesNotMatch(records, /PRIVATE_SENTINEL|Paris|weather|Blue water/);
    const lines = records.trim().split("\n").map(JSON.parse);
    assert.deepEqual(lines.map((line) => line.recordId), [...names.map((_, i) => "s" + (i + 1)), "l"]);
    assert.equal(lines.at(-1).launch.development.controlled.attemptId, plan[0].attempt_id);
    const scenarios = lines.slice(0, -1).map((r) => r.memory.scenario);
    assert.deepEqual(scenarios.map((s) => s.verdict.case), plan[0].cases);

    const pass = "CHECK_OUTCOME_PASS";
    const started = { started: 1, mostAtOnce: 1 };
    const success = { ...started, succeeded: 1, promptTokens: 8, completionTokens: 1, largestContextTokens: 9 };
    if (mode === "incomplete-streams") {
      for (const { outcome, observed, verdict } of scenarios) {
        assert.equal(outcome, "failed");
        assert.deepEqual(observed, { ...started, otherErrors: 1 });
        assert.equal(verdict.timing, undefined);
      }
    } else if (mode === "suite") {
      assert.deepEqual(scenarios.map((s) => s.outcome), Array(8).fill("finished"));
      assert.deepEqual(scenarios.slice(0, 4).map((s) => s.observed),
        [success, success, success, { ...started, rejected: 1 }]);
      assert.deepEqual(scenarios.slice(0, 4).map(({ verdict: { case: _, ...checks } }) => checks), [
        { answerMatch: pass, thinkingControl: pass, reasoningSeparated: pass },
        { answerMatch: pass, thinkingControl: pass },
        { toolParsed: pass, argumentsMatch: pass },
        { expectedRefusal: pass },
      ]);
      for (const [i, { observed, verdict }] of scenarios.slice(4).entries()) {
        const completionTokens = [100, 98, 98, 100][i];
        assert.deepEqual(observed, { ...success, completionTokens, largestContextTokens: 8 + completionTokens });
        const { timing } = verdict;
        assert.equal(timing.source, "TIMING_SOURCE_DIRECT_CALLER");
        assert.equal(timing.remainingTokens, completionTokens - 1);
        assert.match(timing.firstContentUs, /^\d+$/);
        assert.match(timing.finishUs, /^\d+$/);
        assert.ok(BigInt(timing.finishUs) >= BigInt(timing.firstContentUs));
      }
    } else {
      const [answer] = scenarios;
      assert.deepEqual(answer.observed, success);
      assert.equal(answer.outcome, mode === "wrong" ? "failed" : "finished");
      assert.equal(answer.verdict.answerMatch, mode === "wrong" ? "CHECK_OUTCOME_FAIL" : pass);
    }
  });
}

function presetBody(name) {
  const messages = (content) => [{ role: "user", content }];
  const base = {
    model: "model", temperature: 0, stream: false, max_tokens: 512,
    messages: messages("What is 6 times 7? Reply with only the number."),
  };
  if (name === "ANSWER") return base;
  if (name === "REFUSAL") return { ...base, max_tokens: -1 };
  if (name === "TOOL") {
    return {
      ...base,
      messages: messages("Call weather for Paris."),
      tools: [{
        type: "function",
        function: {
          name: "weather",
          parameters: { type: "object", properties: { city: { type: "string" } }, required: ["city"] },
        },
      }],
    };
  }
  if (name.startsWith("THINKING_"))
    return { ...base, chat_template_kwargs: { enable_thinking: name === "THINKING_ON" } };

  const padding = "Blue water flows under a wide stone bridge. ".repeat(48);
  return {
    ...base,
    stream: true,
    max_tokens: 100,
    messages: messages(name.toLowerCase() + ": " + padding + "Count to 200."),
    chat_template_kwargs: { enable_thinking: false },
    stream_options: { include_usage: true },
  };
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
    env.DOTCORE_DEV_SOURCE_FLAKE !== undefined || !process.argv.includes('--full-gpu'))process.exit(4);
} else {
  assert.equal(process.env.DOTCORE_DEV_SOURCE_FLAKE, 'git+file:///workspace');
}
const arg = flag => process.argv[process.argv.indexOf(flag)+1];
const send = (event,payload) => console.log(JSON.stringify({format_version:2,operation:'measure',event,payload}));
if(MODE==='eof')process.exit(2);
if(MODE==='deadline'){send('terminal',{reason:'deadline',cleanup_confirmed:true});process.exit(1);}
const key={deploymentId:'d',engineStart:'1',lifecycleGeneration:'2'};
const record_path=root+'/2026-12-01.jsonl';
const attemptId=arg('--attempt-id');
const lines=[{recordId:'unrelated',key:{deploymentId:'other'}}];
const scenario_records=[];
require('node:readline').createInterface({input:process.stdin}).on('line',line=>{
 const {command,number,requested,verdict,outcome,observed}=JSON.parse(line);
 if(command==='begin'){
   assert.deepEqual(requested,{contextTokens:2048,parallelRequests:1});
   send('began',{number});
 }
 if(command==='end'){
   if(MODE==='partial')assert.deepEqual([observed.promptTokens,observed.completionTokens],[8,1]);
   scenario_records.push({number,record_id:'s'+number,outcome});
   if(MODE!=='partial')lines.push({recordId:'s'+number,key,memory:{scenario:{number,verdict,outcome,observed}}});
   send('ended',{number});
 }
 if(command==='finish'){
   const build=MODE==='missing-build'?undefined:{
     nodeRevision:MODE==='wrong-node'?'other':'${revision}',catalogRevision:MODE==='wrong-catalog'?'other':'${revision}'
   };
   lines.push({recordId:'l',key,launch:{build,development:{controlled:{attemptId}}}});
   fs.writeFileSync(record_path,lines.map(l=>JSON.stringify(l)).join('\\n')+'\\n');
   if(MODE==='lost-terminal')process.exit(0);
   send('terminal',{outcome:'finished',startup_outcome:'STARTUP_OUTCOME_READY',session_outcome:'finished',
     cleanup_confirmed:MODE!=='cleanup',publication_confirmed:MODE!=='unpublished',
     launch_key:key,launch_record_id:'l',record_path,scenarios:scenario_records.length,scenario_records});
   process.exit(0);
 }
});
send('ready',{loopback_endpoints:[{host:'127.0.0.1',host_port:Number(PORT),port_name:'http'}]});`;
}
