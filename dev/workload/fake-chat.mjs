import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";

export async function chatEndpoint(t, reply) {
  const bodies = [];
  const server = createServer(async (req, res) => {
    assert.equal(req.method, "POST");
    assert.equal(req.url, "/v1/chat/completions");
    assert.equal(req.headers["content-type"], "application/json");
    req.setEncoding("utf8");
    let raw = "";
    for await (const chunk of req) raw += chunk;
    const body = JSON.parse(raw);
    const index = bodies.push(body) - 1;
    await reply(body, res, index);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => {
    server.close();
    server.closeAllConnections();
  });
  return { port: server.address().port, bodies };
}

export function countingStream(res, tokens, fault) {
  // One synthetic token per digit or space: 98 ends at 36, 100 partway through 37.
  const sequence = Array.from({ length: 37 }, (_, i) => i + 1);
  if (fault === "wrong") sequence[11] = 13;
  const frame = (data) => res.write("data: " + JSON.stringify(data) + "\n\n");
  res.writeHead(200, { "Content-Type": "text/event-stream" });
  frame({ choices: [{ delta: { reasoning_content: "PRIVATE_SENTINEL", content: "" } }] });
  if (fault === "malformed") res.write("data: {\n\n");
  if (fault !== "reasoning-only")
    frame({ choices: [{ delta: { content: sequence.join(" ").slice(0, tokens) }, finish_reason: "length" }] });
  if (fault !== "no-usage") frame({ usage: { prompt_tokens: 8, completion_tokens: tokens } });
  res.end(fault === "no-done" ? "" : "data: [DONE]\n\n");
}
