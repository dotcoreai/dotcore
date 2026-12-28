import assert from "node:assert/strict";
import test from "node:test";
import { experiment } from "./fake-driver.mjs";
import { chatEndpoint, countingStream } from "./fake-chat.mjs";
import { runPreset, runScenario } from "./generator.mjs";

test("preset timing starts at visible content across split frames and ends at DONE", async () => {
  const clock = scriptedStream([
    [1, 'data: {"choices":[{"delta":{"reasoning_content":"hidden"}}]}\n\n'],
    [2, 'data: {"choices":[{"delta":{"con'],
    [3.7, 'tent":"one"}}]}\r\n\r\n'],
    [5, 'data: {"usage":{"prompt_tokens":12,"completion_tokens":2}}\n\n'],
    [8.2, "data: [DONE]\n\n"],
  ]);
  const result = await runPreset({ model: "test", name: "stream_one", ...clock });
  assert.equal(result.outcome, "finished");
  assert.deepEqual(result.verdict.timing, {
    source: "TIMING_SOURCE_DIRECT_CALLER", firstContentUs: "4", finishUs: "8", remainingTokens: 1,
  });
});

test("a counted stream retains floored client offsets and distinguishes absent usage from zero", async () => {
  const clock = scriptedStream([
    [1, 'data: {"choices":[{"delta":{"reasoning_content":"hidden"}}]}\n\n'],
    [2.9, 'data: {"choices":[{"delta":{"content":"1 "}}]}\n\n'],
    [5.1, 'data: {"choices":[{"delta":{"content":"2"},"finish_reason":"length"}]}\n\n'],
    [6, 'data: {"usage":{"prompt_tokens":8,"completion_tokens":98,"prompt_tokens_details":{"cached_tokens":0}}}\n\n'],
    [7.8, "data: [DONE]\n\n"],
  ]);
  const result = await run({ ...counting(), countTo: 2 }, clock);
  assert.deepEqual(result, {
    observed: {
      started: 1, succeeded: 1, mostAtOnce: 1,
      largestContextTokens: "106", promptTokens: "8", completionTokens: "98",
    },
    report: { stop: "complete", requests: [{
      wave: 1, client: 1, role: "measured", relation: "distinct", group: 1, variant: 1, turns: 1,
      paddingUnits: 2, terminal: "succeeded", streamComplete: true, finishReason: "length",
      checks: { sequence: "pass" }, promptTokens: 8, completionTokens: 98, reusedTokens: 0,
      sendUs: 0, firstContentUs: 2, lastContentUs: 5, finishUs: 7,
    }] },
  });
});

for (const history of [false, true]) {
  test(history ? "six continuations and turn-two edit" : "warmup and three measured waves", { timeout: 15000 }, async (t) => {
    const scenario = counting(4, history ? 7 : 4);
    if (history) {
      for (const wave of scenario.waves.slice(1)) {
        Object.assign(wave, { variant: 1, turns: wave.number, relation: "continuation" });
      }
      Object.assign(scenario.waves.at(-1), { variant: 2, turns: 6, relation: "edit", editedTurn: 2 });
    } else {
      scenario.waves[0].role = "warmup";
    }

    const pending = [];
    const { bodies, port } = await chatEndpoint(t, (_, res) => {
      pending.push(res);
      if (pending.length === 4) {
        for (const response of pending.splice(0).reverse()) countingStream(response, 98);
      }
    });
    const url = "http://127.0.0.1:" + port + "/v1/chat/completions";
    const direct = await run(scenario, { url });
    const count = history ? 28 : 16;
    assert.equal(direct.report.stop, "complete");
    assert.deepEqual(direct.observed, {
      started: count, succeeded: count, mostAtOnce: 4, largestContextTokens: "106",
      promptTokens: String(count * 8), completionTokens: String(count * 98),
    });
    assert.deepEqual(direct.report.requests.map(({ wave, client, role }) => [wave, client, role]),
      scenario.waves.flatMap((w) => [1, 2, 3, 4].map((client) => [w.number, client, w.role])));
    assert.equal(bodies.length, count);
    const expected = [...bodies];
    for (const wave of scenario.waves) {
      const sent = bodies.slice((wave.number - 1) * 4, wave.number * 4);
      for (let client = 1; client <= 4; client++) {
        const header = "Group 1, client " + client + ", variant " + (history ? 1 : wave.variant) + ". ";
        const body = sent.find((b) => b.messages[0].content.startsWith(header));
        const messages = [];
        for (let turn = 1; turn <= wave.turns; turn++) {
          if (turn > 1) messages.push({ role: "assistant", content: "Acknowledged." });
          const variant = turn === wave.editedTurn ? 2 : history ? 1 : wave.variant;
          messages.push({
            role: "user",
            content: (turn === 1 ? header : "") + "Blue water. Blue water. " +
              "Turn " + turn + ", variant " + variant + ". Count from 1 through 36. Reply with space-separated integers only.",
          });
        }
        assert.deepEqual(body, {
          model: "test", temperature: 0, stream: true, max_tokens: 98, stream_options: { include_usage: true }, messages,
        });
      }
    }

    const driver = experiment(t, [scenario], port);
    const { code, output } = await driver.launch();
    assert.equal(code, 0, output);
    assert.equal(driver.receipt().copyVerified, true);
    const encode = (body) => JSON.stringify(body);
    assert.deepEqual(bodies.slice(count).map(encode).sort(), expected.map(encode).sort());
  });
}

test("a settled wrong answer withholds repeats without losing successful transport", async (t) => {
  const scenario = counting(4, 2);
  Object.assign(scenario.waves[1], { relation: "repeat", variant: 1 });
  const { bodies, port } = await chatEndpoint(t, (body, res) => {
    countingStream(res, 98, body.messages[0].content.includes("client 3,") ? "wrong" : undefined);
  });
  const result = await run(scenario, { url: "http://127.0.0.1:" + port + "/v1/chat/completions" });
  assert.equal(bodies.length, 4);
  assert.equal(result.observed.succeeded, 4);
  assert.equal(result.report.stop, "check_failed");
  const rows = result.report.requests;
  assert.deepEqual(rows.slice(0, 4).map((r) => r.checks.sequence), ["pass", "pass", "fail", "pass"]);
  assert.equal(rows[2].mismatch, "wrong_value");
  assert.equal(rows[2].mismatchPosition, 12);
  assert.deepEqual(rows.slice(4), [1, 2, 3, 4].map((client) => ({
    wave: 2, client, role: "measured", terminal: "unrun", checks: {},
  })));
  assert.doesNotMatch(JSON.stringify(result), /hidden|PRIVATE_SENTINEL|Blue water|http:|1 2 3/);
});

test("100 ending mid-number is not the separate successful 98-token trial", async (t) => {
  const { port, bodies } = await chatEndpoint(t, (body, res) => countingStream(res, body.max_tokens));
  const url = "http://127.0.0.1:" + port + "/v1/chat/completions";
  const first = counting();
  first.maxTokens = 100;
  first.waves[0].completionRange = [100, 100];
  const result = await run(first, { url });
  assert.equal(result.report.stop, "check_failed");
  assert.equal(result.report.requests[0].mismatch, "extra");
  assert.equal(result.report.requests[0].mismatchPosition, 37);
  assert.equal((await run(counting(), { url })).report.stop, "complete");
  assert.deepEqual(bodies.map((b) => b.max_tokens), [100, 98]);
});

test("fixed history, exact replay and a changed suffix differ only where requested", async () => {
  const scenario = counting(1, 3);
  Object.assign(scenario, { stream: false, fixture: "answer", checks: ["answerMatch"], finishReasons: ["stop"] });
  delete scenario.countTo;
  scenario.waves.forEach((w, i) => Object.assign(w, {
    turns: 2, relation: ["fixed", "repeat", "suffix"][i], variant: i === 2 ? 2 : 1,
  }));
  const sent = [];
  const result = await run(scenario, { fetch: async (_, { body }) => {
    sent.push(JSON.parse(body));
    return answer();
  } });
  assert.equal(result.report.stop, "complete");
  assert.deepEqual(sent[0], sent[1]);
  assert.equal(sent[0].messages.length, 3);
  const changed = structuredClone(sent[0]);
  changed.messages[2].content = changed.messages[2].content.replace("variant 1.", "variant 2.");
  assert.notDeepEqual(changed, sent[0]);
  assert.deepEqual(sent[2], changed);
  assert.deepEqual(result.report.requests.map((r) => r.relation), ["fixed", "repeat", "suffix"]);
  assert.ok(result.report.requests.every((r) => !("streamComplete" in r) && !("reusedTokens" in r)));
});

test("release together, drain in reverse order, stop before the next wave", async () => {
  const scenario = ordinary(3, 2);
  let now = 0n;
  const pending = [];
  const running = run(scenario, {
    now: () => now,
    fetch: () => {
      const request = Promise.withResolvers();
      pending.push(request);
      now += 1000n;
      return request.promise;
    },
  });
  assert.equal(pending.length, 3);
  for (const client of [3, 2, 1]) {
    now += 1000n;
    pending[client - 1].resolve(answer(client === 2 ? "PRIVATE_SENTINEL" : "42"));
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(pending.length, 3);
  }
  const { observed, report } = await running;
  assert.equal(report.stop, "check_failed");
  assert.equal(observed.mostAtOnce, 3);
  assert.equal(observed.succeeded, 3);
  assert.deepEqual(report.requests.slice(0, 3).map((r) =>
    [r.sendUs, r.firstContentUs, r.lastContentUs, r.finishUs, r.checks.answerMatch]), [
    [0, 6, 6, 6, "pass"], [1, 5, 5, 5, "fail"], [2, 4, 4, 4, "pass"],
  ]);
  assert.doesNotMatch(JSON.stringify(report), /PRIVATE_SENTINEL/);
});

test("ties do not establish overlap; warmup and failed clients remain in the load", async () => {
  const scenario = ordinary(1, 2);
  scenario.waves[0].role = "warmup";
  let time = 0n;
  const { observed, report } = await run(scenario, {
    now: () => time,
    fetch: async () => {
      time += 10000n;
      return time === 10000n ? answer() : new Response(null, { status: 500 });
    },
  });
  assert.equal(report.stop, "transport_failed");
  assert.deepEqual(report.requests.map((r) => [r.role, r.sendUs, r.finishUs, r.terminal]), [
    ["warmup", 0, 10, "succeeded"], ["measured", 10, 20, "other_error"],
  ]);
  assert.deepEqual(observed, {
    started: 2, mostAtOnce: 1, succeeded: 1, otherErrors: 1,
    promptTokens: "8", completionTokens: "98", largestContextTokens: "106",
  });
});

test("usage checks apply to each request, preserve partial counts and never fabricate reuse", async () => {
  for (const [usage, expected] of [
    [{ prompt_tokens: 0 }, { promptTokens: 0 }],
    [{ completion_tokens: 0 }, { completionTokens: 0 }],
    [{ prompt_tokens: 9, completion_tokens: 98 }, { promptTokens: 9, completionTokens: 98 }],
    [{ prompt_tokens: 8, completion_tokens: 97 }, { promptTokens: 8, completionTokens: 97 }],
    [{ prompt_tokens: 2 ** 32, completion_tokens: -1 }, {}],
  ]) {
    const { report } = await run(ordinary(), { fetch: async () => answer("42", usage) });
    assert.equal(report.stop, "usage_failed");
    const row = report.requests[0];
    assert.equal(row.terminal, "succeeded");
    assert.deepEqual(Object.fromEntries(Object.entries(row).filter(([k]) => k.endsWith("Tokens"))), expected);
  }
});

test("a missing reuse count is optional but an impossible count is malformed", async () => {
  const usage = { prompt_tokens: 8, completion_tokens: 98, prompt_tokens_details: { cached_tokens: 9 } };
  const { report, observed } = await run(ordinary(), { fetch: async () => answer("42", usage) });
  assert.equal(report.stop, "transport_failed");
  assert.equal(report.requests[0].terminal, "other_error");
  assert.equal(observed.otherErrors, 1);
  assert.equal(observed.promptTokens, "8");
  assert.equal(observed.completionTokens, "98");
  assert.ok(!("reusedTokens" in report.requests[0]));
});

test("the generation limit applies even without a requested completion range", async () => {
  const scenario = ordinary();
  delete scenario.waves[0].completionRange;
  const { report } = await run(scenario, {
    fetch: async () => answer("42", { prompt_tokens: 8, completion_tokens: 99 }),
  });
  assert.equal(report.stop, "usage_failed");
  assert.equal(report.requests[0].completionTokens, 99);
});

test("a cancellation overrides a sibling mismatch after all clients settle", async () => {
  const controller = new AbortController();
  let client = 0;
  const { report } = await run(ordinary(2), {
    signal: controller.signal,
    fetch: async () => {
      if (++client === 1) return answer("wrong");
      controller.abort();
      throw controller.signal.reason;
    },
  });
  assert.equal(report.stop, "cancelled");
  assert.equal(report.requests[0].checks.answerMatch, "fail");
  assert.equal(report.requests[1].terminal, "cancelled");
});

test("wrong termination, missing members and non-numeric output are not successful counts", async () => {
  const scenario = { ...counting(), countTo: 2, stream: false, finishReasons: ["stop"] };
  for (const [content, mismatch, position] of [["1", "missing", 2], ["1 secret", "malformed", 2]]) {
    const { report } = await run(scenario, { fetch: async () => answer(content) });
    assert.equal(report.stop, "check_failed");
    assert.equal(report.requests[0].mismatch, mismatch);
    assert.equal(report.requests[0].mismatchPosition, position);
    assert.doesNotMatch(JSON.stringify(report), /secret/);
  }
  scenario.finishReasons = ["length"];
  const { report } = await run(scenario, { fetch: async () => answer("1 2") });
  assert.equal(report.stop, "check_failed");
  assert.equal(report.requests[0].finishReason, "stop");
});

test("expected rejection, tool arguments and reasoning are independent of answer content", async () => {
  const scenario = ordinary();
  Object.assign(scenario, { fixture: "refusal", checks: ["expectedRefusal"], finishReasons: [] });
  const rejected = await run(scenario, { fetch: async (_, { body }) => {
    assert.equal(JSON.parse(body).max_tokens, -1);
    return new Response(null, { status: 422 });
  } });
  assert.equal(rejected.report.stop, "complete");
  assert.deepEqual(rejected.report.requests[0].checks, { expectedRefusal: "pass" });
  assert.equal(rejected.observed.rejected, 1);

  Object.assign(scenario, { fixture: "tool", checks: ["toolParsed", "argumentsMatch"], finishReasons: ["tool_calls"] });
  const message = { tool_calls: [{ function: { name: "weather", arguments: "PRIVATE_SENTINEL" } }] };
  const tool = await run(scenario, { fetch: async () => Response.json({
    choices: [{ message, finish_reason: "tool_calls" }], usage: { prompt_tokens: 8, completion_tokens: 98 },
  }) });
  assert.deepEqual(tool.report.requests[0].checks, { toolParsed: "pass", argumentsMatch: "fail" });
  assert.equal(tool.report.stop, "check_failed");
  assert.doesNotMatch(JSON.stringify(tool), /firstContentUs|PRIVATE_SENTINEL/);

  Object.assign(scenario, {
    fixture: "thinking_on", thinking: "on", checks: ["answerMatch", "thinkingControl", "reasoningSeparated"],
    finishReasons: ["stop"],
  });
  const thinking = await run(scenario, { fetch: async () => answer() });
  assert.deepEqual(thinking.report.requests[0].checks,
    { answerMatch: "pass", thinkingControl: "fail", reasoningSeparated: "fail" });
});

test("an explicit stream error after content and usage overrides DONE", async () => {
  for (const error of ['data: {"error":{"message":"PRIVATE_SENTINEL"}}', "event: error"]) {
    const stream = () => scriptedStream([
      [1, 'data: {"choices":[{"delta":{"content":"1"},"finish_reason":"length"}]}\n\n'],
      [2, 'data: {"usage":{"prompt_tokens":8,"completion_tokens":98}}\n\n'],
      [3, error + "\n\ndata: [DONE]\n\n"],
    ]);
    const { report } = await run({ ...counting(), countTo: 1 }, stream());
    assert.equal(report.stop, "transport_failed");
    assert.equal(report.requests[0].terminal, "other_error");
    assert.equal(report.requests[0].streamComplete, false);
    assert.doesNotMatch(JSON.stringify(report), /PRIVATE_SENTINEL/);
    const preset = await runPreset({ model: "test", name: "stream_one", ...stream() });
    assert.equal(preset.outcome, "failed");
  }
});

test("interrupted and oversized replies fail closed without exposing content", async () => {
  for (const data of [
    'data: {"choices":[{"delta":{"content":"1"}}]}\n\n',
    'data: {PRIVATE_SENTINEL}\n\n',
    'data: ' + "a".repeat(65537),
    'data: {"choices":[{"delta":{"content":42}}]}\n\ndata: [DONE]\n\n',
  ]) {
    const { report } = await run(counting(), scriptedStream([[1, data]]));
    assert.equal(report.stop, "transport_failed");
    assert.equal(report.requests[0].terminal, "other_error");
    assert.equal(report.requests[0].streamComplete, false);
    assert.doesNotMatch(JSON.stringify(report), /PRIVATE_SENTINEL/);
  }
  const { report } = await run(ordinary(), { fetch: async () => answer("a".repeat(1 << 20)) });
  assert.equal(report.stop, "transport_failed");
});

test("streamed thinking uses the answer fixture and never includes reasoning in timing", async () => {
  const scenario = {
    ...ordinary(), stream: true, fixture: "thinking_on", thinking: "on",
    checks: ["answerMatch", "thinkingControl", "reasoningSeparated"],
  };
  const clock = scriptedStream([
    [2, 'data: {"choices":[{"delta":{"reasoning":"PRIVATE_SENTINEL"}}]}\n\n'],
    [3, 'data: {"choices":[{"delta":{"tool_calls":[{}]}}]}\n\n'],
    [6, 'data: {"choices":[{"delta":{"content":"42"},"finish_reason":"stop"}]}\n\n'],
    [7, 'data: {"usage":{"prompt_tokens":8,"completion_tokens":98}}\n\ndata: [DONE]\n\n'],
  ]);
  let sent;
  const { report } = await run(scenario, {
    ...clock,
    fetch: (url, options) => {
      sent = JSON.parse(options.body);
      return clock.fetch(url, options);
    },
  });
  assert.match(sent.messages[0].content, /What is 6 times 7/);
  assert.deepEqual(sent.chat_template_kwargs, { enable_thinking: true });
  assert.equal(report.stop, "complete");
  assert.equal(report.requests[0].firstContentUs, 6);
  assert.doesNotMatch(JSON.stringify(report), /PRIVATE_SENTINEL/);
});

test("an exhausted attempt budget leaves every client unrun", async () => {
  let sent = false;
  const result = await run(ordinary(), { budgetMs: 0, fetch: async () => {
    sent = true;
    return answer();
  } });
  assert.equal(sent, false);
  assert.equal(result.report.stop, "deadline");
  assert.equal(result.report.requests[0].terminal, "unrun");
});

test("cancellation settles outstanding clients before reporting and withholds dependent waves", async () => {
  const controller = new AbortController();
  let time = 0n;
  const running = run(ordinary(2, 2), {
    signal: controller.signal, now: () => time,
    fetch: (_, { signal }) => new Promise((_, reject) => {
      signal.addEventListener("abort", () => {
        time += 10000n;
        reject(signal.reason);
      });
    }),
  });
  controller.abort();
  const { observed, report } = await running;
  assert.equal(report.stop, "cancelled");
  assert.equal(observed.cancelled, 2);
  assert.deepEqual(report.requests.map((r) => [r.terminal, r.finishUs]), [
    ["cancelled", 20], ["cancelled", 20], ["unrun", undefined], ["unrun", undefined],
  ]);
  const never = await run(ordinary(), { signal: controller.signal, fetch: assert.fail });
  assert.deepEqual(never.observed, {});
  assert.deepEqual(never.report.requests, [{ wave: 1, client: 1, role: "measured", terminal: "unrun", checks: {} }]);
});

test("request, wave and remaining attempt deadlines stop a stalled endpoint", { timeout: 10000 }, async (t) => {
  const { port } = await chatEndpoint(t, () => {});
  for (const [requestMs, waveMs, budgetMs] of [[10, 5000, 6000], [10, 10, 6000], [5000, 6000, 10]]) {
    const scenario = { ...ordinary(), requestMs, waveMs };
    const { report } = await run(scenario, { url: "http://127.0.0.1:" + port + "/v1/chat/completions", budgetMs });
    assert.equal(report.stop, "deadline");
    assert.equal(report.requests[0].terminal, "cancelled");
  }
});

test("invalid construction stops the entire scenario before dispatch", async () => {
  for (const change of [
    { turns: 33 }, { paddingUnits: 100001 }, { paddingUnits: 50000, turns: 2, relation: "fixed" },
    { clients: 17 }, { relation: "suffix", variant: 1 }, { relation: "repeat", variant: 2 },
    { relation: "edit", editedTurn: 1 }, { relation: "continuation", turns: 3 },
  ]) {
    const scenario = counting(1, 2);
    Object.assign(scenario.waves[1], change);
    await assert.rejects(run(scenario, { fetch: assert.fail }), /bounds|large|history/);
  }
  await assert.rejects(run(counting(11, 3), { fetch: assert.fail }), /bounds/);
  await assert.rejects(run({ ...ordinary(), checks: ["sequence"] }, { fetch: assert.fail }), /Unsupported/);
});

test("a full 32-row scenario drains a fast endpoint without losing observations", async (t) => {
  const { port, bodies } = await chatEndpoint(t, (_, res) => countingStream(res, 98));
  const { report, observed } = await run(counting(16, 2), { url: "http://127.0.0.1:" + port + "/v1/chat/completions" });
  assert.equal(report.stop, "complete");
  assert.equal(bodies.length, 32);
  assert.equal(report.requests.length, 32);
  assert.equal(observed.completionTokens, "3136");
});

function ordinary(clients = 1, waves = 1) {
  const scenario = counting(clients, waves);
  delete scenario.countTo;
  return { ...scenario, fixture: "answer", stream: false, checks: ["answerMatch"], finishReasons: ["stop"] };
}

function counting(clients = 1, waves = 1) {
  return {
    number: 1, requested: { contextTokens: "2048", parallelRequests: clients },
    fixture: "counting", stream: true, thinking: "default", temperature: 0, maxTokens: 98,
    countTo: 36, finishReasons: ["length"], checks: ["sequence"], requestMs: 5000, waveMs: 6000,
    waves: Array.from({ length: waves }, (_, i) => ({
      number: i + 1, role: "measured", clients, relation: "distinct", group: 1, variant: i + 1,
      turns: 1, paddingUnits: 2, promptRange: [8, 8], completionRange: [98, 98],
    })),
  };
}

function run(scenario, options) {
  return runScenario({ scenario, model: "test", budgetMs: 12000, ...options });
}


function answer(content = "42", usage = { prompt_tokens: 8, completion_tokens: 98 }) {
  return Response.json({ choices: [{ message: { content }, finish_reason: "stop" }], usage });
}

function scriptedStream(chunks) {
  let ns = 0n;
  return {
    now: () => ns,
    fetch: async () => new Response(new ReadableStream({
      pull(controller) {
        const next = chunks.shift();
        if (!next) return controller.close();
        ns = BigInt(next[0] * 1000);
        controller.enqueue(Buffer.from(next[1]));
      },
    }, { highWaterMark: 0 })),
  };
}
