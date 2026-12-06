// Plexi-managed agent state extension.
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";

// Older hook installs check this marker when they receive an event.
const PACKAGE_ACTIVE = "__PLEXI_PI_PACKAGE_ACTIVE__";

export function markPiPlexiPackageActive(): void {
  (globalThis as Record<string, unknown>)[PACKAGE_ACTIVE] = true;
}

function contextSessionId(ctx: any): string {
  try {
    const id = ctx?.sessionManager?.getSessionId?.();
    if (typeof id === "string" && id.trim()) return id.trim();
    const file = ctx?.sessionManager?.getSessionFile?.();
    if (typeof file === "string" && file.trim()) return file.trim();
  } catch {
    // Session data may be unavailable during teardown.
  }
  return "";
}

export interface ResolveSessionIdOptions {
  requirePersisted?: boolean;
  turnStarted?: boolean;
  checkFileExists?: (path: string) => boolean;
}

export function isPiSessionPersisted(
  ctx: any,
  options: { turnStarted?: boolean; checkFileExists?: (path: string) => boolean } = {},
): boolean {
  if (options.turnStarted) return true;
  try {
    const fromFile = ctx?.sessionManager?.getSessionFile?.();
    if (typeof fromFile === "string" && fromFile.trim()) {
      const exists = options.checkFileExists ?? existsSync;
      return exists(fromFile.trim());
    }
  } catch {
    // ignore
  }
  return false;
}

export function resolveSessionIdFromContext(ctx: any): string;
export function resolveSessionIdFromContext(
  ctx: any,
  options: ResolveSessionIdOptions,
): string | undefined;
export function resolveSessionIdFromContext(
  ctx: any,
  options?: ResolveSessionIdOptions,
): string | undefined {
  if (options?.requirePersisted && !isPiSessionPersisted(ctx, options)) {
    return undefined;
  }
  const id = contextSessionId(ctx);
  if (id) return id;
  if (options?.requirePersisted) {
    return process.env.PLEXI_PI_SESSION_ID?.trim() || undefined;
  }
  return process.env.PLEXI_PI_SESSION_ID?.trim() || `pi-pane-${process.env.PLEXI_PANE_ID ?? "local"}`;
}

const HOOK_EVENTS = [
  "session_start", "before_agent_start", "agent_start", "tool_call",
  "tool_result", "agent_end", "session_shutdown",
] as const;

export type PiHookPayload = {
  hook_event_name: typeof HOOK_EVENTS[number];
  session_id: string;
  reason?: string;
  tool_name?: string;
  tool_input?: unknown;
  tool_use_id?: string;
  is_error?: boolean;
};

export async function sendPiHook(
  payload: PiHookPayload,
  bin: string,
  env: NodeJS.ProcessEnv,
): Promise<void> {
  if (!env.PLEXI_SOCKET || !env.PLEXI_PANE_ID) return;
  await new Promise<void>((resolve) => {
    const child = spawn(bin, ["agent", "hook-event", "--agent", "pi"], {
      env: { ...env, PLEXI_AGENT_NAME: "pi" },
      stdio: ["pipe", "ignore", "ignore"],
      // Pi awaits this handler, so a hung CLI must not hang the turn.
      timeout: 5_000,
    });
    child.once("error", (error) => {
      console.warn(`[pi-plexi] could not send ${payload.hook_event_name}: ${error.message}`);
      resolve();
    });
    child.stdin.on("error", (error) => {
      console.warn(`[pi-plexi] could not write ${payload.hook_event_name}: ${error.message}`);
    });
    child.once("close", (_code, signal) => {
      if (signal) console.warn(`[pi-plexi] ${payload.hook_event_name} report ended by ${signal}`);
      resolve();
    });
    child.stdin.end(JSON.stringify(payload));
  });
}

export function registerPiLifecycle(
  pi: any,
  isActive: () => boolean,
  report: (payload: PiHookPayload) => Promise<void>,
): void {
  let turnStarted = false;
  for (const name of HOOK_EVENTS) {
    pi.on(name, async (event: any, ctx: any) => {
      if (!isActive()) return;
      if (name === "session_start") turnStarted = false;
      else if (name !== "session_shutdown") turnStarted = true;

      const sessionBoundary = name === "session_start" || name === "session_shutdown";
      const payload: PiHookPayload = {
        hook_event_name: name,
        session_id: !sessionBoundary || isPiSessionPersisted(ctx, { turnStarted })
          ? contextSessionId(ctx)
          : "",
      };
      if (name === "session_start") payload.reason = event?.reason;
      if (name === "tool_call" || name === "tool_result") {
        payload.tool_name = event.toolName;
        payload.tool_input = name === "tool_call" ? event.args : event.input;
        payload.tool_use_id = event.toolCallId;
      }
      if (name === "tool_result") payload.is_error = event.isError;
      await report(payload);
    });
  }
}

// Explicit `hook install --pi` installs this same module as a standalone extension.
export default function installPiLifecycle(pi: any): void {
  const env = process.env;
  registerPiLifecycle(
    pi,
    () => !(globalThis as Record<string, unknown>)[PACKAGE_ACTIVE],
    (payload) => sendPiHook(payload, env.PLEXI_CLI_BIN || "plexi", env),
  );
}
