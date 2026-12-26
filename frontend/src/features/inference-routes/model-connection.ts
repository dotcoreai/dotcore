export type CodingAgentCommands = ReturnType<typeof buildCodingAgentCommands>;

/** Builds the connection examples for a model route. Coding agents run locally; curl calls the configured inference endpoint. */
export function buildModelConnectionExamples(
  inferenceOrigin: string,
  modelId: string,
  requiresKey = true,
) {
  const baseUrl = `${inferenceOrigin.replace(/\/+$/, "")}/v1`;
  const requestBody = JSON.stringify({
    model: modelId,
    messages: [{ role: "user", content: "Hello from Dotcore." }],
  });

  return {
    ...buildCodingAgentCommands(modelId),
    curl: [
      "curl --disable --fail-with-body --silent --show-error \\",
      "  --request POST \\",
      "  --url " + shellString(`${baseUrl}/chat/completions`) + " \\",
      "  --header 'Content-Type: application/json' \\",
      ...(requiresKey
        ? [
            "  --variable '%DOTCORE_API_KEY' \\",
            "  --expand-header 'Authorization: Bearer {{DOTCORE_API_KEY}}' \\",
          ]
        : []),
      `  --data-raw ${shellString(requestBody)}`,
    ].join("\n"),
  };
}

/** Builds the commands to launch coding agents on a model route from the site manager. */
export function buildCodingAgentCommands(modelId: string) {
  return {
    opencodeCommand: codeCommand("opencode", modelId),
    piCommand: codeCommand("pi", modelId),
    codexCommand: codeCommand("codex", modelId),
  };
}

/** Launches a coding agent for a route from the site manager. */
function codeCommand(agent: string, modelId: string): string {
  return `dotc code ${agent} --model ${shellWord(modelId)}`;
}

/** A shell word, left bare when it only holds characters a shell never interprets. */
function shellWord(value: string): string {
  return /^[A-Za-z0-9._\-/:]+$/.test(value) ? value : shellString(value);
}

function shellString(value: string): string {
  return `'${value.replaceAll("'", `'"'"'`)}'`;
}
