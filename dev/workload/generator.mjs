import { isDeepStrictEqual } from "node:util";

export const streamCases = ["stream_warmup", "stream_one", "stream_two", "stream_three"];
export const caseId = (c) => "QUALIFICATION_CASE_" + c.toUpperCase();
const pass = "CHECK_OUTCOME_PASS";
const fail = "CHECK_OUTCOME_FAIL";
const unseen = "CHECK_OUTCOME_UNOBSERVED";

// Keep a single reply and each incomplete event bounded independently of token estimates.
const maxReplyBytes = 1 << 20;
const maxEventBytes = 64 << 10;

/** Runs a serial chat preset. Its verdict and rounded timing retain the ChatV1 contract. */
export async function runPreset({ name, model, ...options }) {
  const stream = streamCases.includes(name);
  const thinking = name.startsWith("thinking_");
  const tool = name === "tool";
  const verdict = { case: caseId(name) };
  if (tool) Object.assign(verdict, { toolParsed: unseen, argumentsMatch: unseen });
  else if (name === "refusal") verdict.expectedRefusal = unseen;
  else if (!stream) verdict.answerMatch = unseen;
  if (thinking) verdict.thinkingControl = unseen;
  if (name === "thinking_on") verdict.reasoningSeparated = unseen;
  const observed = { started: 1, mostAtOnce: 1 };
  const body = presetBody(model, name, stream, thinking, tool);
  const [reply] = await runWave([prepare(body)], options);
  try {
    if (name === "refusal" && [400, 422].includes(reply.status)) {
      observed.rejected = 1;
      verdict.expectedRefusal = pass;
    } else {
      if (reply.error) throw Error("Request failed");
      const { usage, choices } = reply;
      const prompt = usage?.prompt_tokens;
      const completion = usage?.completion_tokens;
      if (![prompt, completion].every((x) => Number.isSafeInteger(x) && x >= 0)) throw Error("Usage missing");
      if (stream) {
        if (reply.first === undefined || completion < 2 || completion > 100)
          throw Error("Incomplete stream");
        const elapsed = (time) => String(Math.round(Number(time - reply.sent) / 1000));
        verdict.timing = {
          source: "TIMING_SOURCE_DIRECT_CALLER",
          firstContentUs: elapsed(reply.first),
          finishUs: elapsed(reply.finished),
          remainingTokens: completion - 1,
        };
      }
      Object.assign(observed, {
        promptTokens: prompt,
        completionTokens: completion,
        largestContextTokens: prompt + completion,
        succeeded: 1,
      });
      if (!stream) judge(name, choices?.[0]?.message, verdict);
    }
  } catch {
    if (!observed.succeeded) observed.otherErrors = 1;
    delete verdict.timing;
    return { observed, verdict, outcome: "failed" };
  }
  const passed = Object.values(verdict).every((v) => v !== fail && v !== unseen);
  return { observed, verdict, outcome: passed ? "finished" : "failed" };
}

/** Runs one validated workload scenario against a supplied chat endpoint.
 * The caller owns the launch and budget. Only bounded observations leave this function.
 */
export async function runScenario({ scenario, model, budgetMs, signal, now = process.hrtime.bigint, ...endpoint }) {
  if (!inRange(budgetMs, 0, 3600000)) throw Error("Invalid remaining workload budget");
  const expires = now() + BigInt(budgetMs) * 1000000n;
  const deadline = AbortSignal.timeout(budgetMs);
  const attempt = signal ? AbortSignal.any([signal, deadline]) : deadline;
  const waves = prepareScenario(scenario, model);
  const requests = [];
  let stop = "complete";
  const origin = now();
  for (const { wave, jobs } of waves) {
    if (stop === "complete" && attempt.aborted) stop = abortStop(attempt);
    // Timers cannot fire during synchronous preparation or checks.
    if (stop === "complete" && now() >= expires) stop = "deadline";
    let replies = [];
    if (stop === "complete") {
      const limit = AbortSignal.any([attempt, AbortSignal.timeout(scenario.waveMs)]);
      replies = await runWave(jobs, { ...endpoint, signal: limit, now, requestMs: scenario.requestMs });
    }
    for (const [i, job] of jobs.entries()) {
      const reply = replies[i];
      const identity = { wave: wave.number, client: i + 1, role: wave.role };
      if (reply?.sent === undefined) {
        requests.push({ ...identity, terminal: "unrun", checks: {} });
        if (stop === "complete") stop = reply?.error === "timeout" ? "deadline" : "cancelled";
        continue;
      }
      const row = observation(scenario, job, reply, origin);
      requests.push({ ...identity, ...row });
      const reason = failure(scenario, wave, row, reply);
      if (reason && (stop === "complete" || row.terminal === "cancelled")) stop = reason;
    }
  }
  return { observed: aggregate(requests), report: { stop, requests } };
}

function abortStop(signal) {
  return signal.reason?.name === "TimeoutError" ? "deadline" : "cancelled";
}

// Prepare the entire schedule before the first dispatch, including any dependent history.
function prepareScenario(scenario, model) {
  const { waves, requestMs, waveMs, maxTokens, fixture, countTo, thinking, stream } = scenario;
  if (!inRange(requestMs, 1, waveMs) || !inRange(waveMs, 1, 3600000) ||
      !inRange(maxTokens, 1, 65536) || !inRange(waves.length, 1, 32) ||
      typeof model !== "string" || !model || model.length > 4096)
    throw Error("Invalid workload bounds");
  const checks = {
    counting: ["sequence"], answer: ["answerMatch"], tool: ["toolParsed", "argumentsMatch"],
    thinking_on: ["answerMatch", "thinkingControl", "reasoningSeparated"],
    thinking_off: ["answerMatch", "thinkingControl"], refusal: ["expectedRefusal"], stream: [],
  }[fixture];
  if (!Array.isArray(checks) || checks.length !== scenario.checks.length ||
      !checks.every((check) => scenario.checks.includes(check)) || scenario.temperature !== 0 ||
      !["default", "on", "off"].includes(thinking) || typeof stream !== "boolean" ||
      (fixture === "counting" ? !inRange(countTo, 1, 65536) : countTo !== undefined) ||
      (fixture === "stream" && !stream) || (stream && ["tool", "refusal"].includes(fixture)) ||
      (fixture.startsWith("thinking_") && fixture !== "thinking_" + thinking))
    throw Error("Unsupported workload fixture");
  const prepared = [];
  let rows = 0;
  for (const [index, wave] of waves.entries()) {
    rows += wave.clients;
    if (wave.number !== index + 1 || !inRange(wave.clients, 1, 16) || rows > 32 ||
        !inRange(wave.turns, 1, 32) || !inRange(wave.paddingUnits, 0, 65536) ||
        !inRange(wave.group, 1, 0xffffffff) || !inRange(wave.variant, 1, 0xffffffff) ||
        !["warmup", "measured", "diagnostic"].includes(wave.role))
      throw Error("Invalid wave bounds");
    const previous = sourceWave(prepared, wave);
    const jobs = Array.from({ length: wave.clients }, (_, i) =>
      construct(scenario, model, wave, i + 1, previous?.jobs[i]));
    prepared.push({ wave, jobs });
  }
  return prepared;
}

// Repeats can refer back past other variants. Edits and suffixes branch from the last matching group.
function sourceWave(prepared, wave) {
  const group = prepared.filter(({ wave: w }) => w.group === wave.group);
  const same = group.filter(({ wave: w }) => w.variant === wave.variant);
  if (wave.relation === "repeat" || wave.relation === "continuation") {
    const turns = wave.turns - Number(wave.relation === "continuation");
    const source = same.findLast(({ wave: w }) => w.clients >= wave.clients && w.turns === turns &&
      w.editedTurn === wave.editedTurn && w.paddingUnits === wave.paddingUnits);
    if (source) return source;
  } else if (!same.length) {
    if (wave.relation === "distinct" && wave.turns === 1 && wave.editedTurn === undefined) return;
    if (wave.relation === "fixed" && wave.editedTurn === undefined) return;
    const source = group.findLast(({ wave: w }) => w.clients >= wave.clients);
    if (source?.wave.turns === wave.turns && source.wave.paddingUnits === wave.paddingUnits) {
      if (wave.relation === "suffix" && wave.editedTurn === undefined) return source;
      if (wave.relation === "edit" && inRange(wave.editedTurn, 1, wave.turns - 1)) return source;
    }
  }
  throw Error("Invalid history relationship");
}

function inRange(value, low, high) {
  return Number.isInteger(value) && value >= low && value <= high;
}

function construct(scenario, model, wave, client, previous) {
  const { fixture, stream, countTo, maxTokens, temperature, thinking } = scenario;
  const { relation, group, variant, turns, paddingUnits, editedTurn } = wave;
  const shape = { relation, group, variant, turns, paddingUnits };
  if (editedTurn !== undefined) shape.editedTurn = editedTurn;
  if (relation === "repeat") return { ...previous, shape };
  const messages = previous ? previous.messages.slice() : [];
  const lastTurn = relation === "edit" ? editedTurn : turns;
  const firstTurn = previous ? lastTurn : 1;
  const body = presetBody(model, fixture, stream, false, fixture === "tool");
  const instruction = fixture === "counting"
    ? "Count from 1 through " + countTo + ". Reply with space-separated integers only."
    : body.messages[0].content;
  const header = previous?.header ?? "Group " + group + ", client " + client + ", variant " + variant + ". ";
  if (paddingUnits * turns > 65536) throw Error("Request too large");
  const padding = "Blue water. ".repeat(paddingUnits);
  for (let turn = firstTurn; turn <= lastTurn; turn++) {
    const position = 2 * (turn - 1);
    if (position > 0) messages[position - 1] = { role: "assistant", content: "Acknowledged." };
    const content = (turn === 1 ? header : "") + padding + "Turn " + turn + ", variant " + variant + ". " + instruction;
    messages[position] = { role: "user", content };
  }
  body.messages = messages;
  body.temperature = temperature;
  if (fixture !== "refusal") body.max_tokens = maxTokens;
  if (thinking === "default") delete body.chat_template_kwargs;
  else body.chat_template_kwargs = { enable_thinking: thinking === "on" };
  return { ...prepare(body), messages, header, shape };
}

function presetBody(model, name, stream, thinking, tool) {
  const body = {
    model,
    temperature: 0,
    stream,
    max_tokens: stream ? 100 : 512,
    messages: [
      {
        role: "user",
        content: tool
          ? "Call weather for Paris."
          : name === "stream" || streamCases.includes(name)
            ? name + ": " + "Blue water flows under a wide stone bridge. ".repeat(48) + "Count to 200."
            : "What is 6 times 7? Reply with only the number.",
      },
    ],
  };
  if (thinking || stream) body.chat_template_kwargs = { enable_thinking: name === "thinking_on" };
  if (stream) body.stream_options = { include_usage: true };
  if (name === "refusal") body.max_tokens = -1;
  if (tool)
    body.tools = [
      {
        type: "function",
        function: {
          name: "weather",
          parameters: {
            type: "object",
            properties: { city: { type: "string" } },
            required: ["city"],
          },
        },
      },
    ];
  return body;
}

function judge(name, message, verdict) {
  if (name === "refusal") {
    verdict.expectedRefusal = fail;
    return;
  }
  if (name === "tool") {
    const call = message?.tool_calls?.[0]?.function;
    verdict.toolParsed = message?.tool_calls?.length === 1 && call?.name === "weather" ? pass : fail;
    if (verdict.toolParsed === pass) {
      verdict.argumentsMatch = fail;
      if (isDeepStrictEqual(JSON.parse(call.arguments), { city: "Paris" })) verdict.argumentsMatch = pass;
    }
    return;
  }
  const answer = message?.content?.trim();
  verdict.answerMatch = answer === "42" ? pass : fail;
  const reasoning = (message?.reasoning_content ?? message?.reasoning)?.trim();
  if (name === "thinking_on") {
    verdict.thinkingControl = reasoning ? pass : fail;
    verdict.reasoningSeparated = reasoning && answer && !answer.includes("<think>") ? pass : fail;
  }
  if (name === "thinking_off")
    verdict.thinkingControl = !reasoning && !answer?.includes("<think>") ? pass : fail;
}

function observation(scenario, job, reply, origin) {
  const offset = (instant) => {
    const us = Number((instant - origin) / 1000n);
    if (!inRange(us, 0, 3600000000)) throw Error("Workload timing outside the recording window");
    return us;
  };
  const row = {
    ...job.shape, terminal: "succeeded", checks: {},
    sendUs: offset(reply.sent), finishUs: offset(reply.finished),
  };
  if (job.stream) row.streamComplete = reply.done === true;
  if (reply.first !== undefined) {
    row.firstContentUs = offset(reply.first);
    row.lastContentUs = offset(reply.last);
  }
  if (["length", "stop", "tool_calls"].includes(reply.finishReason)) row.finishReason = reply.finishReason;
  const usage = reply.usage;
  const prompt = usage?.prompt_tokens;
  const completion = usage?.completion_tokens;
  const reused = usage?.prompt_tokens_details?.cached_tokens;
  if (inRange(prompt, 0, 0xffffffff)) row.promptTokens = prompt;
  if (inRange(completion, 0, 0xffffffff)) row.completionTokens = completion;
  if (inRange(reused, 0, row.promptTokens)) row.reusedTokens = reused;

  if (["cancelled", "timeout"].includes(reply.error)) row.terminal = "cancelled";
  else if ([400, 422].includes(reply.status)) row.terminal = "rejected";
  else if (reply.error || (job.stream && reply.first === undefined) ||
      (reused !== undefined && row.reusedTokens === undefined)) row.terminal = "other_error";
  for (const check of scenario.checks) row.checks[check] = "unobserved";
  if (scenario.fixture === "refusal" && row.terminal === "rejected") row.checks.expectedRefusal = "pass";
  if (row.terminal !== "succeeded") return row;

  if (scenario.fixture === "counting") {
    const mismatch = compareSequence(reply.content, scenario.countTo);
    row.checks.sequence = mismatch ? "fail" : "pass";
    if (mismatch) Object.assign(row, mismatch);
  } else if (scenario.fixture !== "stream") {
    const verdict = {};
    try {
      const message = job.stream
        ? { content: reply.content, reasoning: reply.reasoning ? "present" : "" }
        : reply.choices?.[0]?.message;
      judge(scenario.fixture, message, verdict);
    } catch {
      // A malformed tool argument or message cannot satisfy its check.
    }
    for (const check of scenario.checks) {
      if (verdict[check]) row.checks[check] = verdict[check] === pass ? "pass" : "fail";
    }
  }
  return row;
}

function compareSequence(content, target) {
  if (typeof content !== "string") return { mismatch: "malformed", mismatchPosition: 1 };
  let position = 1;
  for (const [value] of content.matchAll(/\S+/g)) {
    if (position > target) return { mismatch: "extra", mismatchPosition: position };
    if (!/^\d+$/.test(value)) return { mismatch: "malformed", mismatchPosition: position };
    if (value !== String(position)) return { mismatch: "wrong_value", mismatchPosition: position };
    position++;
  }
  if (position <= target) return { mismatch: "missing", mismatchPosition: position };
}

function failure(scenario, wave, row, reply) {
  if (row.terminal === "cancelled") return reply.error === "timeout" ? "deadline" : "cancelled";
  if (row.terminal === "rejected" && row.checks.expectedRefusal === "pass") return;
  if (row.terminal !== "succeeded") return "transport_failed";
  if (!scenario.finishReasons.includes(row.finishReason) || Object.values(row.checks).some((v) => v !== "pass"))
    return "check_failed";
  if (row.promptTokens === undefined || row.completionTokens === undefined ||
      (wave.promptRange && !inRange(row.promptTokens, ...wave.promptRange)) ||
      row.completionTokens > scenario.maxTokens ||
      (wave.completionRange && !inRange(row.completionTokens, ...wave.completionRange)))
    return "usage_failed";
}

function aggregate(requests) {
  const sent = requests.filter((r) => r.sendUs !== undefined);
  if (!sent.length) return {};
  const counts = { started: sent.length };
  let prompt = 0, completion = 0, largest = 0;
  for (const row of sent) {
    const key = row.terminal === "other_error" ? "otherErrors" : row.terminal;
    counts[key] = (counts[key] ?? 0) + 1;
    const active = sent.filter((r) => r.sendUs <= row.sendUs && row.sendUs < r.finishUs);
    if (active.length) counts.mostAtOnce = Math.max(counts.mostAtOnce ?? 0, active.length);
    prompt += row.promptTokens ?? 0;
    completion += row.completionTokens ?? 0;
    if (row.promptTokens !== undefined && row.completionTokens !== undefined)
      largest = Math.max(largest, row.promptTokens + row.completionTokens);
  }
  if (prompt) counts.promptTokens = String(prompt);
  if (completion) counts.completionTokens = String(completion);
  if (largest) counts.largestContextTokens = String(largest);
  return counts;
}

function prepare(body) {
  const encoded = JSON.stringify(body);
  if (Buffer.byteLength(encoded) > 1 << 20) throw Error("Request too large");
  return { stream: body.stream, encoded };
}

// Every job is ready before release. Promise.all keeps client order even when the last client finishes first.
async function runWave(jobs, { url, signal, requestMs = 120000, now = process.hrtime.bigint, fetch = globalThis.fetch }) {
  const clients = jobs.map((job) => {
    const timeout = AbortSignal.timeout(requestMs);
    const cancelled = signal ? AbortSignal.any([signal, timeout]) : timeout;
    return () => request(job, url, fetch, cancelled, now);
  });
  return Promise.all(clients.map((start) => start()));
}

async function request(job, url, fetch, signal, now) {
  const reply = { content: "" };
  try {
    signal.throwIfAborted();
    reply.sent = now();
    const response = await fetch(url, {
      method: "POST",
      body: job.encoded,
      headers: { "Content-Type": "application/json" },
      redirect: "error",
      signal,
    });
    reply.status = response.status;
    if (!response.ok) {
      await response.body?.cancel();
      reply.error = "http";
    } else {
      await readReply(response, job.stream, reply, now);
    }
  } catch (error) {
    if (signal.aborted) reply.error = signal.reason?.name === "TimeoutError" ? "timeout" : "cancelled";
    else if (error instanceof InvalidReply) reply.error = error.message;
    else reply.error = error instanceof SyntaxError ? "malformed" : "transport";
  }
  reply.finished ??= now();
  return reply;
}

class InvalidReply extends Error {}

async function readReply(response, stream, reply, now) {
  const decoder = new TextDecoder();
  let bytes = 0;
  let pending = "";
  for await (const chunk of response.body) {
    bytes += chunk.byteLength;
    if (bytes > maxReplyBytes) throw new InvalidReply("oversize");
    pending += decoder.decode(chunk, { stream: true });
    if (!stream) continue;
    const lines = pending.split(/[\r\n]/);
    pending = lines.pop();
    for (const line of lines) {
      if (event(line, reply, now)) return;
    }
    if (Buffer.byteLength(pending) > maxEventBytes) throw new InvalidReply("oversize");
  }
  pending += decoder.decode();
  if (stream) {
    if (!event(pending, reply, now)) throw new InvalidReply("incomplete");
  } else {
    const { usage, choices } = JSON.parse(pending);
    reply.usage = usage;
    reply.choices = choices;
    reply.content = choices?.[0]?.message?.content;
    reply.finishReason = choices?.[0]?.finish_reason;
    reply.finished = now();
    if (reply.content) reply.first = reply.last = reply.finished;
  }
}

function event(line, reply, now) {
  if (Buffer.byteLength(line) > maxEventBytes) throw new InvalidReply("oversize");
  if (/^event:\s*error\s*$/.test(line)) throw new InvalidReply("stream error");
  if (!line.startsWith("data:")) return false;
  const data = line.slice(5).trim();
  if (data === "[DONE]") {
    reply.done = true;
    reply.finished = now();
    return true;
  }
  const chunk = JSON.parse(data);
  if (chunk.error != null) throw new InvalidReply("stream error");
  const choice = chunk.choices?.[0];
  const reasoning = choice?.delta?.reasoning_content ?? choice?.delta?.reasoning;
  if (typeof reasoning === "string" && reasoning.trim()) reply.reasoning = true;
  const content = choice?.delta?.content;
  if (content != null && typeof content !== "string") throw new InvalidReply("malformed");
  if (content) {
    reply.last = now();
    reply.first ??= reply.last;
    reply.content += choice.delta.content;
  }
  if (choice?.finish_reason) reply.finishReason = choice.finish_reason;
  if (chunk.usage) reply.usage = chunk.usage;
  return false;
}
