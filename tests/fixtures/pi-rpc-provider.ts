import { createAssistantMessageEventStream } from "@earendil-works/pi-ai";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

// Exercise Pi's live RPC runtime without using a network provider or user credentials.
export default function (pi: ExtensionAPI) {
    pi.on("tool_call", async (event, ctx) => {
        if (event.toolName !== "proof_confirm") return;
        const allowed = await ctx.ui.confirm("Run the fixture tool?", "RPC proof only");
        if (!allowed) return { block: true, reason: "Fixture declined" };
    });
    for (const name of ["proof_confirm", "proof_select"]) {
        pi.registerTool({
            name,
            label: name,
            description: "RPC proof only",
            parameters: { type: "object", properties: {} } as any,
            async execute(_id, _input, signal, _update, ctx) {
                const choice = name === "proof_select"
                    ? await ctx.ui.select("Choose a fixture color", ["Blue", "Green"], { signal })
                    : undefined;
                return { content: [{ type: "text", text: choice ?? "No selection" }], details: {} };
            },
        });
    }
    const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };
    pi.registerProvider("rpc-proof", {
        baseUrl: "http://localhost",
        apiKey: "rpc-proof-fixture",
        api: "rpc-proof",
        models: [{
            id: "fixture",
            name: "RPC proof fixture",
            reasoning: false,
            input: ["text"],
            cost,
            contextWindow: 8192,
            maxTokens: 1024,
        }],
        streamSimple(model, context, options) {
            const stream = createAssistantMessageEventStream();
            const request = context.messages.findLast(message =>
                message.role === "user" || message.role === "toolResult"
            );
            const content = request?.role === "user" ? JSON.stringify(request.content) : "";
            const pending = content.includes("wait for abort");
            const tool = content.includes("show confirm") ? "proof_confirm"
                : content.includes("show select") ? "proof_select"
                : content.includes("show native question") ? "plexi_needs_you_ask"
                : content.includes("show ls") ? "ls"
                : content.includes("show bash") ? "bash"
                : undefined;
            const args = tool === "plexi_needs_you_ask"
                ? { summary: "Which fixture color?", choices: ["Blue", "Green"] }
                : tool === "bash" ? { command: "true" }
                : {};
            const block = { type: "text" as const, text: "" };
            const message = {
                role: "assistant" as const,
                content: tool
                    ? [{ type: "toolCall" as const, id: `call_${tool}`, name: tool, arguments: args }]
                    : [block],
                api: model.api,
                provider: model.provider,
                model: model.id,
                usage: { ...cost, totalTokens: 0, cost: { ...cost, total: 0 } },
                stopReason: "pending" as const,
                timestamp: Date.now(),
            };
            queueMicrotask(() => {
                stream.push({ type: "start", partial: message });
                if (tool) {
                    stream.push({ type: "done", reason: "toolUse", message: { ...message, stopReason: "toolUse" } });
                    return;
                }
                stream.push({ type: "text_start", contentIndex: 0, partial: message });
                // Echo a built-in tool's outcome so a test can see what Pi ran.
                const builtin = request?.role === "toolResult" && ["ls", "bash"].includes(request.toolName)
                    ? `${request.toolName} ${request.isError ? "failed" : "ran"}: ${JSON.stringify(request.content)}`
                    : undefined;
                block.text = pending ? "Waiting for abort." : builtin ?? "Pi RPC fixture reply.";
                stream.push({ type: "text_delta", contentIndex: 0, delta: block.text, partial: message });
                stream.push({ type: "text_end", contentIndex: 0, content: block.text, partial: message });
                if (pending) {
                    const abort = () => {
                        stream.push({
                            type: "error",
                            reason: "aborted",
                            error: { ...message, stopReason: "aborted", errorMessage: "Aborted" },
                        });
                    };
                    if (options?.signal?.aborted) abort();
                    else options?.signal?.addEventListener("abort", abort, { once: true });
                } else {
                    stream.push({
                        type: "done",
                        reason: "stop",
                        message: { ...message, stopReason: "stop" },
                    });
                }
            });
            return stream;
        },
    });
}
