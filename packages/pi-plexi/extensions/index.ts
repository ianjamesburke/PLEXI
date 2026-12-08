import { realpath } from "node:fs/promises";
import { isAbsolute, relative, resolve, sep } from "node:path";
import { registerOpenRouterProxy } from "../src/openrouter-proxy.ts";
import {
  detectAttachment,
  verifyLiveIdentity,
  type AttachConfig,
} from "../src/attach.ts";
import { PlexiCliClient, type ExecRunner } from "../src/cli-client.ts";
import { PlexiEventSubscriber } from "../src/events.ts";
import {
  registerPiLifecycle,
  sendPiHook,
  type PiHookPayload,
  resolveSessionIdFromContext,
} from "../src/lifecycle.ts";
import { buildAgentTools, buildPlexiTools } from "../src/tools.ts";
import { buildContainerContext, PLEXI_CONTAINER_SECTION } from "../src/container-context.ts";
import { applyWorkspaceUi } from "../src/ui.ts";

const TOOLS_WITHOUT_CONFIRMATION = new Set([
  "plexi_workspace_overview",
  "plexi_needs_you_ask",
]);

// Pi's built-in tools that only read below their path argument.
const READ_ONLY_BUILTINS = new Set(["read", "ls", "grep", "find"]);

const HOST_SCOPED_READS = new Set(["plexi_pane_inspect", "plexi_app_tools"]);

const NORMALIZED_BY_PI = /[\u00A0\u2000-\u200A\u202F\u205F\u3000]/u;

async function workspaceReadPath(root: unknown, cwd: unknown, path: unknown): Promise<string | undefined> {
  if (typeof root !== "string" || !isAbsolute(root)
      || typeof cwd !== "string" || !isAbsolute(cwd) || typeof path !== "string" || !path) {
    return;
  }
  // Pi expands these spellings and tries alternate filenames when its first
  // lookup fails. Only waive confirmation for a verified literal target.
  if (/^(?:[@~]|file:\/\/)/u.test(path) || NORMALIZED_BY_PI.test(path)
      || path.split(sep).includes("..")) {
    return;
  }
  try {
    const workspace = await realpath(root);
    const target = await realpath(resolve(cwd, path));
    const fromRoot = relative(workspace, target);
    if (!isAbsolute(fromRoot) && fromRoot !== ".." && !fromRoot.startsWith(`..${sep}`)
        && !NORMALIZED_BY_PI.test(target) && target === target.normalize("NFD")
        && !/'| (?:AM|PM)\./u.test(target)) {
      return target;
    }
  } catch {
    // An unverifiable path uses the ordinary read confirmation.
  }
}

export interface PiPlexiExtensionOptions {
  env?: Record<string, string | undefined>;
  runner?: ExecRunner;
  checkSocketExists?: (path: string) => boolean;
  reportHook?: (payload: PiHookPayload) => Promise<void>;
}

export function createPiPlexiExtension(options: PiPlexiExtensionOptions = {}) {
  return function registerPiPlexi(pi: any) {
    // Claim registration on Pi's runtime-local event bus so reload and
    // session replacement can rebind.
    const claimEvent = "plexi:claim-extension";
    let claimed = false;
    pi.events?.emit(claimEvent, () => { claimed = true; });
    if (claimed) return;
    pi.events?.on(claimEvent, (claim: () => void) => claim());
    const env = options.env ?? process.env;
    registerOpenRouterProxy(pi, env);

    let attachConfig: AttachConfig = detectAttachment(env, {
      checkSocketExists: options.checkSocketExists,
    });
    const client = new PlexiCliClient(attachConfig, options.runner);
    let lastContext: any = undefined;

    const refreshUi = async (ctx?: any) => {
      const targetCtx = ctx ?? lastContext;
      if (ctx) lastContext = ctx;
      const sid = resolveSessionIdFromContext(targetCtx);
      const snapshot = await client.fetchWorkspaceOverview(sid);
      applyWorkspaceUi(targetCtx, snapshot, events.getRecentEvents(5));
    };

    const events = new PlexiEventSubscriber(attachConfig, {
      onEvent: () => {
        if (lastContext) {
          void refreshUi(lastContext);
        }
      },
    });
    let active = false;

    const registerCommands = () => {
      pi.registerCommand?.("plexi-status", {
        description: "Refresh and display the live Plexi workspace overview and widget.",
        handler: async (_args: string, ctx: any) => {
          lastContext = ctx;
          const sid = resolveSessionIdFromContext(ctx);
          const snapshot = await client.fetchWorkspaceOverview(sid);
          applyWorkspaceUi(ctx, snapshot, events.getRecentEvents(5));
          ctx?.ui?.notify?.(
            snapshot.attached
              ? `Plexi attached (${snapshot.channel}) · pane #${snapshot.paneId} · ${snapshot.appTools.length} app tools`
              : `Plexi detached: ${snapshot.reason || snapshot.status}`,
            snapshot.attached ? "info" : "warning",
          );
        },
      });

      pi.registerCommand?.("plexi-reconcile", {
        description: "Reconcile open and resolved Needs you items and continuations for this session.",
        handler: async (_args: string, ctx: any) => {
          lastContext = ctx;
          const sid = resolveSessionIdFromContext(ctx);
          const res = await client.reconcileNeedsYou({
            sessionId: sid,
            paneId: client.getAttachConfig().paneId,
            contextId: client.getAttachConfig().contextId,
          });
          await refreshUi(ctx);
          const contCount = res.data?.continuations?.length ?? 0;
          const itemCount = res.data?.items?.length ?? 0;
          ctx?.ui?.notify?.(
            `Reconciled ${itemCount} Needs-you item(s) and ${contCount} continuation(s).`,
            "info",
          );
        },
      });

      pi.registerCommand?.("plexi-watch", {
        description: "Subscribe to an app event stream in the current context: /plexi-watch <app_id> <stream>",
        handler: async (args: string, ctx: any) => {
          lastContext = ctx;
          const [appId, stream] = (args || "").trim().split(/\s+/);
          if (!appId || !stream) {
            ctx?.ui?.notify?.("Usage: /plexi-watch <app_id> <stream>", "warning");
            return;
          }
          const sub = events.subscribe(appId, stream);
          ctx?.ui?.notify?.(
            sub.ok ? `Subscribed to ${sub.key}` : `Failed to subscribe: ${sub.reason}`,
            sub.ok ? "info" : "error",
          );
        },
      });
    };

    pi.on("session_start", async (_event: any, ctx: any) => {
      if (!active) {
        // Older pi-plexi versions register tools in their factory.
        if (pi.getAllTools().some((tool: { name: string }) => tool.name === "plexi_workspace_overview")) return;
        for (const tool of buildPlexiTools({ client, events, onUiRefresh: refreshUi })) {
          pi.registerTool(tool);
        }
        registerCommands();
        active = true;
      }
      lastContext = ctx;
      attachConfig = detectAttachment(env, {
        checkSocketExists: options.checkSocketExists,
      });
      client.setAttachConfig(attachConfig);
      events.setAttachConfig(attachConfig);

      if (attachConfig.attached) {
        const panesRes = await client.listPanes();
        attachConfig = verifyLiveIdentity(
          attachConfig,
          panesRes.ok ? panesRes.data : undefined,
          panesRes.error,
        );
        client.setAttachConfig(attachConfig);
        events.setAttachConfig(attachConfig);
      }

      if (attachConfig.attached && attachConfig.paneId !== undefined) {
        const panes = await client.listPanes();
        const pane = Array.isArray(panes.data) ? panes.data.find((p: any) => Number(p.id ?? p.pane_id) === attachConfig.paneId) : undefined;
        const role = pane?.agent_role;
        if (typeof role === "string" && role) {
          const definition = await client.runJson(["agent", "show", role, "--json"]);
          if (definition.ok) {
            const names = (value: unknown): string[] => Array.isArray(value) ? value.filter((v): v is string => typeof v === "string") : [];
            for (const tool of buildAgentTools(client, names(definition.data?.can_call), names(definition.data?.can_handoff))) {
              pi.registerTool(tool);
            }
          } else {
            ctx?.ui?.notify?.(`Agent tools unavailable: ${definition.error}`, "warning");
          }
        }
      }
      await refreshUi(ctx);
    });

    pi.on("tool_call", async (event: any, ctx: any) => {
      const input = event.input ?? event.args;
      const assistant = env.PLEXI_PI_ASSISTANT === "1";
      if (active && TOOLS_WITHOUT_CONFIRMATION.has(event.toolName)) return;
      // The Assistant's command socket owns consent for pane and tool
      // discovery. A Pi confirmation cannot authorize cross-context access.
      if (active && assistant && HOST_SCOPED_READS.has(event.toolName)) return;
      if (READ_ONLY_BUILTINS.has(event.toolName) && input
          && pi.getAllTools().some((tool: any) => tool.name === event.toolName && tool.sourceInfo?.source === "builtin")) {
        let root = env.PLEXI_CONTEXT_ROOT;
        if (assistant) {
          const pane = await client.getPaneInfo();
          root = pane.ok ? pane.data?.context_root : undefined;
        }
        // Pi's ls, grep and find default to the current directory; read requires a path.
        const requested = event.toolName === "read" ? input.path : input.path ?? ".";
        const path = await workspaceReadPath(root, ctx.cwd, requested);
        if (path) {
          if (assistant) input.path = path;
          return;
        }
      }
      const message = JSON.stringify(input, null, 2);
      const confirmed = ctx.hasUI && !ctx.signal?.aborted &&
        await ctx.ui.confirm(`Allow ${event.toolName}?`, message, {
          signal: ctx.signal,
          blockedKind: "permission",
        });
      if (confirmed !== true || ctx.signal?.aborted) {
        return { block: true, reason: "Tool call was not approved by the user." };
      }
    });

    pi.on("before_agent_start", (event: any, ctx: any) => {
      if (!active) return;
      lastContext = ctx;
      const containerContext = buildContainerContext(attachConfig);
      if (containerContext && event?.systemPromptOptions?.sections) {
        event.systemPromptOptions.sections[PLEXI_CONTAINER_SECTION] = containerContext;
      }
    });

    registerPiLifecycle(
      pi,
      () => active,
      options.reportHook ?? ((payload) =>
        sendPiHook(payload, attachConfig.plexiBin, { ...process.env, ...attachConfig.env })),
    );
    pi.on("agent_end", async (_event: any, ctx: any) => {
      if (active) await refreshUi(ctx);
    });
    pi.on("session_shutdown", () => {
      if (active) events.stopAll();
    });

    return {
      client,
      events,
      getAttachConfig: () => client.getAttachConfig(),
      refreshUi,
    };
  };
}

const defaultExtension = createPiPlexiExtension();
export default defaultExtension;
