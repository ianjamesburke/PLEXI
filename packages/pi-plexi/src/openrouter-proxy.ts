import type { ExtensionContext } from "@earendil-works/pi-coding-agent";

const PROXY_UNAVAILABLE = "ai_proxy_unavailable: Plexi's OpenRouter broker is unreachable. Open a new Plexi pane and set the host secret with `plexi secret set openrouter-api-key --global`.";

export function registerOpenRouterProxy(pi: any, env: Record<string, string | undefined>) {
  if (env.PLEXI_PI_ASSISTANT !== "1" || !env.PLEXI_PANE_ID) return;
  const port = Number(env.PLEXI_AI_PROXY_PORT);
  const credential = env.PLEXI_CALL_CREDENTIAL;
  const ready = Number.isInteger(port) && port > 0 && port <= 65535 && Boolean(credential);
  const proxy = {
    baseUrl: `http://127.0.0.1:${ready ? port : 0}/v1`,
    apiKey: "plexi-host-proxy",
    headers: ready ? { "X-Plexi-Pane-Credential": credential } : {},
  };
  pi.registerProvider("openrouter", proxy);
  // The host binds this credential to the entry's base_url; Pi only names the model.
  const compatibleModel = env.PLEXI_AI_PROXY_MODEL;
  if (compatibleModel) {
    pi.registerProvider("openai-compatible", {
      ...proxy,
      api: "openai-completions",
      // shortcut: a custom endpoint publishes no limits, so these are conservative defaults; upgrade with per-entry model metadata (stint 1248).
      models: [{
        id: compatibleModel, name: compatibleModel, reasoning: false, input: ["text"],
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }, contextWindow: 128000, maxTokens: 8192,
      }],
    });
  }
  pi.on("session_start", (_event: unknown, ctx: ExtensionContext) => {
    // Pi's URL override leaves each built-in model's protocol intact.
    // Build the chat-only proxy catalog from Pi's resolved OpenRouter models.
    const catalog = ctx.modelRegistry?.getModelsOfType("chat", "openrouter");
    if (!catalog?.length) return;
    pi.registerProvider("openrouter", {
      ...proxy,
      models: catalog.map((model) => ({
        ...model,
        baseUrl: proxy.baseUrl,
        api: "openai-completions",
        compat: model.api === "openai-completions" ? model.compat : undefined,
      })),
    });
  });
  pi.on("message_end", (event: any) => {
    const message = event.message;
    if (message.role === "assistant" && message.provider === "openrouter" &&
        message.stopReason === "error" && /connection error|fetch failed|ECONNREFUSED/i.test(message.errorMessage ?? "")) {
      return { message: { ...message, errorMessage: PROXY_UNAVAILABLE } };
    }
  });
}
