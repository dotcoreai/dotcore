import { describe, expect, it } from "vitest";

import { buildModelConnectionExamples } from "./model-connection";

describe("buildModelConnectionExamples", () => {
  it("keeps coding-agent commands local and uses the public origin only for curl", () => {
    const examples = buildModelConnectionExamples(
      "https://inference.example.test:6407",
      "route/model-alpha",
    );

    expect(examples).toEqual({
      opencodeCommand: "dotc code opencode --model route/model-alpha",
      piCommand: "dotc code pi --model route/model-alpha",
      codexCommand: "dotc code codex --model route/model-alpha",
      curl: `curl --disable --fail-with-body --silent --show-error \\
  --request POST \\
  --url 'https://inference.example.test:6407/v1/chat/completions' \\
  --header 'Content-Type: application/json' \\
  --variable '%DOTCORE_API_KEY' \\
  --expand-header 'Authorization: Bearer {{DOTCORE_API_KEY}}' \\
  --data-raw '{"model":"route/model-alpha","messages":[{"role":"user","content":"Hello from Dotcore."}]}'`,
    });

    const generated = Object.values(examples).join("\n");
    expect(generated.match(/Authorization:/g)).toEqual(["Authorization:"]);
    expect(generated).not.toContain("OPENAI_API_KEY");
    expect(generated).not.toContain("127.0.0.1:50051");
    expect(generated).not.toContain("model_deployment_id");
  });

  it("calls open sites without importing an environment variable", () => {
    expect(buildModelConnectionExamples("http://localhost:50052", "chat", false).curl).toBe(
      `curl --disable --fail-with-body --silent --show-error \\
  --request POST \\
  --url 'http://localhost:50052/v1/chat/completions' \\
  --header 'Content-Type: application/json' \\
  --data-raw '{"model":"chat","messages":[{"role":"user","content":"Hello from Dotcore."}]}'`,
    );
  });

  it("quotes only values with characters outside the safe set", () => {
    const origin = "https://gateway.example.test:7443/route/'$(touch pwned)";
    const routeName = `route/quote'";\n$(touch pwned)`;
    const examples = buildModelConnectionExamples(origin, routeName);

    expect(examples.opencodeCommand).toBe(
      `dotc code opencode --model 'route/quote'"'"'";\n$(touch pwned)'`,
    );
    expect(examples.piCommand).toBe(`dotc code pi --model 'route/quote'"'"'";\n$(touch pwned)'`);
    expect(examples.codexCommand).toBe(
      `dotc code codex --model 'route/quote'"'"'";\n$(touch pwned)'`,
    );
    expect(examples.curl).toContain(
      "--url 'https://gateway.example.test:7443/route/'\"'\"'$(touch pwned)/v1/chat/completions'",
    );
    expect(examples.curl).toContain("--expand-header 'Authorization: Bearer {{DOTCORE_API_KEY}}'");
  });

  it("normalizes the trailing slash on the curl inference URL", () => {
    const examples = buildModelConnectionExamples("http://127.0.0.1:50052/", "chat-model");
    expect(examples.curl).toContain("--url 'http://127.0.0.1:50052/v1/chat/completions'");
  });
});
