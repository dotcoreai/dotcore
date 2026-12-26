// Pi extension that registers the site's inference API as Pi's `dotcore` provider, with one
// model per enabled inference route. Every model offers all thinking levels and allows long
// answers; Dotcore adapts the level to each model. Routes do not expose their context size, so
// the context window is a placeholder.
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

export default function (pi: ExtensionAPI) {
  const raw = process.env.DOTCORE_PI_PROVIDER;
  if (!raw) return;
  const { baseUrl, models, id = "dotcore", keyEnv } = JSON.parse(raw);
  // Pi's OpenAI client requires a key. Make its generated header visible to the hook
  // so only this launch's placeholder is removed, never a key supplied by the caller.
  const placeholder = keyEnv ? undefined : crypto.randomUUID();
  if (placeholder) {
    pi.on("before_provider_headers", ({ headers }) => {
      if (headers.Authorization === `Bearer ${placeholder}`) {
        headers.Authorization = null;
      }
    });
  }

  pi.registerProvider(id, {
    name: "Dotcore",
    baseUrl,
    apiKey: keyEnv ? `$${keyEnv}` : placeholder,
    authHeader: !keyEnv,
    api: "openai-completions",
    models: models.map((id: string) => ({
      id,
      name: id,
      reasoning: true,
      // Pi sends nothing for "off" unless it maps to a value; other levels go by name.
      thinkingLevelMap: { off: "none", xhigh: "xhigh", max: "max" },
      input: ["text"],
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow: 128000,
      maxTokens: 32000,
    })),
  });
}
