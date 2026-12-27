import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { join, resolve } from "node:path";
import test from "node:test";

// Exercise the recipe with no inherited stdin, as on the remote executor.
for (const mode of ["pass", "wrong", "eof", "deadline", "cleanup", "partial", "suite"]) {
  test(`controlled qualification: ${mode}`, { timeout: 15000 }, async (t) => {
    const scratch = resolve(import.meta.dirname, "../.scratch");
    mkdirSync(scratch, { recursive: true });
    const dir = mkdtempSync(join(scratch, "qualification-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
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
    writeFileSync(join(dir, "dotc"), fake(), { mode: 0o700 });
    const cases = mode === "suite" ? "thinking_on,thinking_off,tool,refusal,stream" : "answer";
    const child = spawn("just", ["dev::qualify", "model", "profile", cases, join(dir, "out"), "--full-gpu"], {
      cwd: resolve(import.meta.dirname, ".."),
      stdio: ["ignore", "pipe", "pipe"],
      env: {
        ...process.env,
        PATH: `${dir}:${process.env.PATH}`,
        MODE: mode,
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
    assert.equal(code === 0, mode === "pass" || mode === "suite", output);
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
    if (["pass", "wrong", "cleanup"].includes(mode)) {
      const lines = readFileSync(join(dir, "out/records/2026-12-01.jsonl"), "utf8")
        .trim()
        .split("\n")
        .map(JSON.parse);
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
const {MODE,PORT,DOTCORE_TELEMETRY_DIR:root}=process.env;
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
   lines.push({recordId:'l',key,launch:{development:{controlled:{attemptId}}}});
   fs.writeFileSync(record_path,lines.map(l=>JSON.stringify(l)).join('\\n')+'\\n');
   const scenarios = MODE==='suite'?8:1;
   send('terminal',{outcome:'finished',startup_outcome:'STARTUP_OUTCOME_READY',session_outcome:'finished',cleanup_confirmed:MODE!=='cleanup',publication_confirmed:true,launch_key:key,launch_record_id:'l',record_path,scenarios,scenario_records:Array.from({length:scenarios},(_,i)=>({number:i+1,record_id:'s'+(i+1),outcome:MODE==='wrong'?'failed':'finished'}))});
   process.exit(0);
 }
});
send('ready',{loopback_endpoints:[{host:'127.0.0.1',host_port:Number(PORT),port_name:'http'}]});`;
}
