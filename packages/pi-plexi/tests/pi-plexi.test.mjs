import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, readdirSync, realpathSync, rmSync, symlinkSync, writeFileSync, existsSync } from "node:fs";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";

import {
  detectAttachment,
  inferChannelFromSocketPath,
  verifyLiveIdentity,
  PlexiEventSubscriber,
  PlexiCliClient,
  formatStatusText,
  formatWidgetLines,
  createPiPlexiExtension as createExtension,
  buildContainerContext,
  PLEXI_CONTAINER_SECTION,
} from "../index.ts";

function createPiPlexiExtension(options) {
  return createExtension({ reportHook: async () => {}, ...options });
}

function makeFakePiHarness() {
  const tools = new Map();
  const commands = new Map();
  const listeners = new Map();
  const virtualModels = [];
  const providers = new Map();

  const pi = {
    events: {
      on(name, fn) { listeners.set(name, [...(listeners.get(name) ?? []), fn]); },
      emit(name, payload) { for (const fn of listeners.get(name) ?? []) fn(payload); },
    },
    getAllTools() { return [...tools.values()]; },
    registerVirtualModel(model) { virtualModels.push(model); },
    registerProvider(name, config) { providers.set(name, config); },
    registerTool(def) {
      assert.equal(tools.has(def.name), false, `duplicate tool ${def.name}`);
      tools.set(def.name, def);
    },
    registerCommand(name, def) {
      assert.equal(commands.has(name), false, `duplicate command ${name}`);
      commands.set(name, def);
    },
    on(event, handler) {
      if (!listeners.has(event)) listeners.set(event, []);
      listeners.get(event).push(handler);
    },
    async emit(event, payload, ctx) {
      for (const fn of listeners.get(event) ?? []) {
        await fn(payload, ctx);
      }
    },
  };

  return { pi, tools, commands, listeners, virtualModels, providers };
}

test("Assistant Pi redirects OpenRouter without its provider key", () => {
  const { pi, providers } = makeFakePiHarness();
  createPiPlexiExtension({
    env: {
      PLEXI_PI_ASSISTANT: "1", PLEXI_PANE_ID: "42", PLEXI_AI_PROXY_PORT: "41234",
      PLEXI_CALL_CREDENTIAL: "fake-pane-credential",
      OPENROUTER_API_KEY: "fake-provider-key",
    },
    runner: async () => ({ exitCode: 0, stdout: "{}", stderr: "" }),
  })(pi);
  const config = providers.get("openrouter");
  assert.equal(config?.baseUrl, "http://127.0.0.1:41234/v1");
  assert.equal(config.headers["X-Plexi-Pane-Credential"], "fake-pane-credential");
  assert.equal(JSON.stringify(config).includes("fake-provider-key"), false);
});

test("Assistant Pi on an openai-compatible entry registers only the launch model at the proxy", () => {
  const { pi, providers } = makeFakePiHarness();
  createPiPlexiExtension({
    env: {
      PLEXI_PI_ASSISTANT: "1", PLEXI_PANE_ID: "42", PLEXI_AI_PROXY_PORT: "41234",
      PLEXI_CALL_CREDENTIAL: "fake-pane-credential", PLEXI_AI_PROXY_MODEL: "qwen2.5-coder:7b",
    },
    runner: async () => ({ exitCode: 0, stdout: "{}", stderr: "" }),
  })(pi);
  const config = providers.get("openai-compatible");
  assert.equal(config?.baseUrl, "http://127.0.0.1:41234/v1");
  assert.equal(config.api, "openai-completions");
  assert.equal(config.headers["X-Plexi-Pane-Credential"], "fake-pane-credential");
  assert.deepEqual(config.models.map((model) => model.id), ["qwen2.5-coder:7b"]);
});

test("unmarked pane Pi registers no providers with or without a proxy port", () => {
  for (const proxyEnv of [{}, { PLEXI_AI_PROXY_PORT: "41234" }]) {
    const { pi, providers } = makeFakePiHarness();
    createPiPlexiExtension({
      env: { PLEXI_PANE_ID: "42", PLEXI_CALL_CREDENTIAL: "fake-pane-credential", ...proxyEnv },
      runner: async () => ({ exitCode: 0, stdout: "{}", stderr: "" }),
    })(pi);
    assert.equal(providers.size, 0);
  }
});

const piTestCli = process.env.PLEXI_PI_TEST_CLI;
test("Pi 1.7 streams an Anthropic model through chat completions with a clean child environment and agent dir", {
  skip: !piTestCli,
}, async () => {
  const root = mkdtempSync(join(tmpdir(), "pi-plexi-proxy-"));
  const home = join(root, "home"), agentDir = join(root, "agent");
  const fakeProviderKey = "fixture-provider-key-2107";
  const paneCredential = "fake-pane-credential";
  const model = "anthropic/claude-sonnet-4.6";
  let observed;
  const proxy = createServer(async (request, response) => {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    observed = { url: request.url, headers: request.headers, body: Buffer.concat(chunks).toString() };
    const event = {
      id: "fake", object: "chat.completion.chunk", created: 1, model: model,
      choices: [{ index: 0, delta: { role: "assistant", content: "fake proxy response" }, finish_reason: "stop" }],
    };
    response.writeHead(200, { "Content-Type": "text/event-stream" });
    response.end(`data: ${JSON.stringify(event)}\n\ndata: [DONE]\n\n`);
  });
  try {
    await new Promise((resolve, reject) => proxy.once("error", reject).listen(0, "127.0.0.1", resolve));
    mkdirSync(home);
    mkdirSync(agentDir);
    const cliFixture = join(root, "plexi-cli-fixture");
    writeFileSync(cliFixture, `#!/bin/sh\nprintf '%s\\n' '[]'\n`, { mode: 0o700 });
    const env = {
      PATH: process.env.PATH, HOME: home, PI_CODING_AGENT_DIR: agentDir, PLEXI_CLI_BIN: cliFixture,
      PLEXI_PI_ASSISTANT: "1", PLEXI_PANE_ID: "42",
      PLEXI_AI_PROXY_PORT: `${proxy.address().port}`, PLEXI_CALL_CREDENTIAL: paneCredential,
    };
    assert.ok(!Object.values(env).includes(fakeProviderKey));
    const extension = fileURLToPath(new URL("../extensions/index.ts", import.meta.url));
    const child = spawn(process.execPath, [piTestCli, "--offline", "--agent-dir", agentDir, "--no-extensions", "--no-mcp", "-e", extension, "--provider", "openrouter", "--model", model, "--thinking", "off", "-p", "hello"], {
      cwd: root, env, stdio: ["ignore", "pipe", "pipe"], timeout: 15_000,
    });
    let output = "";
    child.stdout.on("data", (chunk) => { output += chunk; });
    child.stderr.on("data", (chunk) => { output += chunk; });
    const status = await new Promise((resolve, reject) => child.once("error", reject).once("close", resolve));
    assert.equal(status, 0, output);
    assert.match(output, /fake proxy response/);
    assert.equal(observed.url, "/v1/chat/completions");
    assert.equal(observed.headers["x-plexi-pane-credential"], paneCredential);
    assert.equal(JSON.parse(observed.body).model, model);
    assert.ok(!JSON.stringify(observed).includes(fakeProviderKey));
    const files = readdirSync(agentDir, { recursive: true, withFileTypes: true }).filter((entry) => entry.isFile());
    assert.ok(files.length > 0);
    for (const file of files) assert.ok(!readFileSync(join(file.parentPath, file.name)).includes(fakeProviderKey));
  } finally {
    proxy.close();
    rmSync(root, { recursive: true, force: true });
  }
});

test("the global loader gives a pane's Pi the channel package and leaves Pi outside a pane alone", {
  skip: !piTestCli,
}, async () => {
  const root = mkdtempSync(join(tmpdir(), "pi-plexi-loader-"));
  const home = join(root, "home"), agentDir = join(root, "agent");
  mkdirSync(home);
  mkdirSync(join(agentDir, "extensions"), { recursive: true });
  writeFileSync(join(agentDir, "extensions", "plexi-agent-state.ts"), readFileSync(new URL("../loader.ts", import.meta.url)));
  const pkg = fileURLToPath(new URL("..", import.meta.url));
  // Records each lifecycle report; a doubly loaded package would report twice.
  const cli = join(root, "plexi-fixture"), reports = join(root, "reports");
  writeFileSync(cli, `#!/bin/sh\nif [ "$2" = hook-event ]; then head -c 200 >> "${reports}"; echo >> "${reports}"; else echo '{}'; fi\n`, { mode: 0o700 });
  const sessionStarts = () => existsSync(reports)
    ? readFileSync(reports, "utf8").split("\n").filter((line) => line.includes('"session_start"')).length
    : 0;
  const commandsFor = async (paneEnv, extraArgs = []) => {
    rmSync(reports, { force: true });
    const child = spawn(process.execPath, [piTestCli, "--offline", "--mode", "rpc", "--agent-dir", agentDir, "--no-builtin-tools", ...extraArgs], {
      cwd: root, stdio: ["pipe", "pipe", "pipe"], timeout: 15_000,
      env: { PATH: process.env.PATH, HOME: home, PI_CODING_AGENT_DIR: agentDir, PLEXI_CLI_BIN: cli, ...paneEnv },
    });
    let stdout = "", stderr = "";
    child.stderr.on("data", (chunk) => { stderr += chunk; });
    const response = await new Promise((resolve, reject) => {
      child.once("error", reject).once("close", () => reject(new Error(`Pi exited before get_commands: ${stderr}`)));
      child.stdout.on("data", (chunk) => {
        stdout += chunk;
        for (const line of stdout.split("\n")) {
          if (line.includes('"command":"get_commands"')) resolve(JSON.parse(line));
        }
      });
      child.stdin.write(`${JSON.stringify({ type: "get_commands" })}\n`);
    });
    await new Promise((resolve) => setTimeout(resolve, 1_000));
    child.kill();
    assert.equal(response.success, true, stderr);
    assert.doesNotMatch(stderr, /conflict|already registered|duplicate/i);
    return response.data.commands.map(({ name }) => name);
  };
  try {
    const paneEnv = { PLEXI_SOCKET: join(root, "missing.sock"), PLEXI_PANE_ID: "7", PLEXI_PI_PACKAGE: pkg };
    const inPane = await commandsFor(paneEnv);
    for (const name of ["plexi-status", "plexi-reconcile", "skill:plexi", "plexi-orient"]) assert.ok(inPane.includes(name), `${name} in ${inPane}`);
    assert.equal(sessionStarts(), 1);
    // A launcher's `-e <package>` beside the loader registers everything once.
    const both = await commandsFor(paneEnv, ["-e", pkg]);
    for (const name of ["plexi-status", "plexi-reconcile", "skill:plexi", "plexi-orient"]) {
      assert.equal(both.filter((command) => command === name).length, 1, `${name} in ${both}`);
    }
    assert.equal(sessionStarts(), 1);
    for (const outside of [{}, { PLEXI_PI_PACKAGE: pkg }, { PLEXI_SOCKET: join(root, "missing.sock"), PLEXI_PANE_ID: "7" }]) {
      const commands = await commandsFor(outside);
      assert.ok(!commands.some((name) => name.includes("plexi")), `${JSON.stringify(outside)}: ${commands}`);
      assert.equal(sessionStarts(), 0);
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("loading leaves the legacy hook untouched and a second package stays dormant", async () => {
  const tempHome = mkdtempSync(join(tmpdir(), "pi-plexi-home-"));
  const extDir = join(tempHome, ".pi", "agent", "extensions");
  mkdirSync(extDir, { recursive: true });
  const extFile = join(extDir, "plexi-agent-state.ts");
  const legacyContent = "// Plexi-managed agent state extension.\nexport default function () {}\n";
  writeFileSync(extFile, legacyContent);
  const runner = async () => ({ exitCode: 0, stdout: "{}", stderr: "" });
  const { pi, tools, commands, virtualModels } = makeFakePiHarness();
  const previousHome = process.env.HOME;
  process.env.HOME = tempHome;
  try {
    createPiPlexiExtension({ env: {}, runner })(pi);
    const { createPiPlexiExtension: secondCopy } = await import("../extensions/index.ts?second-copy");
    secondCopy({ env: {}, runner })(pi);
    await pi.emit("session_start", {}, {});
  } finally {
    process.env.HOME = previousHome;
  }
  assert.equal(readFileSync(extFile, "utf8"), legacyContent);
  assert.equal(existsSync(`${extFile}.plexi-hook.bak`), false);
  assert.deepEqual(virtualModels, []);

  const expectedTools = [
    "plexi_workspace_overview",
    "plexi_pane_inspect",
    "plexi_app_tools",
    "plexi_app_call",
    "plexi_events_poll",
    "plexi_needs_you_ask",
    "plexi_needs_you_reconcile",
    "plexi_host_screenshot",
    "plexi_run",
  ];
  for (const name of expectedTools) {
    assert.equal(tools.has(name), true, `missing tool ${name}`);
  }
  assert.equal(commands.has("plexi-status"), true);
  assert.equal(commands.has("plexi-reconcile"), true);
  assert.equal(commands.has("plexi-watch"), true);
});

test("Acceptance 10: detached, wrong-channel, missing-socket, and stale-identity states degrade cleanly", async () => {
  assert.equal(
    inferChannelFromSocketPath("/Users/u/.plexi-alpha/plexi.sock"),
    "alpha",
  );
  assert.equal(inferChannelFromSocketPath("/Users/u/.plexi/plexi.sock"), "stable");

  // Outside Plexi
  const outside = detectAttachment({});
  assert.equal(outside.attached, false);
  assert.equal(outside.status, "detached_outside_plexi");

  // Wrong channel
  const mismatch = detectAttachment(
    {
      PLEXI_SOCKET: "/Users/u/.plexi-beta/plexi.sock",
      PLEXI_PANE_ID: "3",
      PLEXI_CONTEXT_ID: "1",
      PLEXI_CHANNEL: "alpha",
    },
    { checkSocketExists: () => true },
  );
  assert.equal(mismatch.attached, false);
  assert.equal(mismatch.status, "detached_channel_mismatch");

  // Missing socket
  const missingSock = detectAttachment(
    {
      PLEXI_SOCKET: "/tmp/nonexistent-plexi.sock",
      PLEXI_PANE_ID: "3",
    },
    { checkSocketExists: () => false },
  );
  assert.equal(missingSock.attached, false);
  assert.equal(missingSock.status, "detached_socket_missing");

  // Stale identity when pane is absent from live host
  const attached = detectAttachment(
    {
      PLEXI_SOCKET: "/Users/u/.plexi-alpha/plexi.sock",
      PLEXI_PANE_ID: "99",
      PLEXI_CONTEXT_ID: "1",
    },
    { checkSocketExists: () => true },
  );
  assert.equal(attached.attached, true);
  const verified = verifyLiveIdentity(attached, [{ id: 1, context_id: 1 }]);
  assert.equal(verified.attached, false);
  assert.equal(verified.status, "detached_stale_identity");
});

test("Acceptance 2, 3, 4, 5, 6, 7: workspace overview, app tool calls, event stream buffer, Needs-you ask/reconcile, and screenshot", async () => {
  const calls = [];
  const runner = async (_bin, args) => {
    calls.push(args);
    const cmd = args.slice(0, 2).join(" ");
    if (cmd === "pane list") {
      return {
        exitCode: 0,
        stdout: JSON.stringify([
          { id: 1, type: "terminal", title: "pi-agent", context_id: 10, context_name: "Video Edit" },
          { id: 2, type: "app", app_id: "clip-editor-probe", title: "Clip Editor Probe", context_id: 10 },
        ]),
        stderr: "",
      };
    }
    if (cmd === "context list") {
      return {
        exitCode: 0,
        stdout: JSON.stringify([{ context_id: 10, name: "Video Edit", is_active: true }]),
        stderr: "",
      };
    }
    if (cmd === "plugin tools") {
      return {
        exitCode: 0,
        stdout: JSON.stringify({
          ok: true,
          context_id: 10,
          tools: [
            { name: "clip.state", plugin_id: "clip-editor-probe", pane_id: 2, read_only: true },
            { name: "clip.crop", plugin_id: "clip-editor-probe", pane_id: 2, read_only: false },
          ],
        }),
        stderr: "",
      };
    }
    if (cmd === "needs-you reconcile") {
      return {
        exitCode: 0,
        stdout: JSON.stringify({
          ok: true,
          items: [
            {
              id: "ny_q1",
              kind: "question",
              summary: "Which crop preset for intro?",
              choices: ["16:9", "9:16", "1:1"],
              preview_refs: ["clip:intro@0..3000ms"],
              resolution: null,
            },
          ],
          continuations: [
            {
              run_id: "corr-crop-intro",
              state: "waiting_user",
              target_resource: "intro",
              expected_revision: "rev-1",
              needs_you_id: "ny_q1",
            },
          ],
        }),
        stderr: "",
      };
    }
    if (cmd === "plugin call") {
      return {
        exitCode: 0,
        stdout: JSON.stringify({
          ok: true,
          output: {
            ok: true,
            clip_id: "intro",
            crop_preset: "9:16",
            revision_before: "rev-1",
            revision_after: "rev-2",
          },
        }),
        stderr: "",
      };
    }
    if (cmd === "needs-you complete") {
      return {
        exitCode: 0,
        stdout: JSON.stringify({
          ok: true,
          continuation: {
            run_id: args[2],
            state: "completed",
          },
        }),
        stderr: "",
      };
    }
    if (cmd === "host screenshot") {
      return {
        exitCode: 0,
        stdout: "",
        stderr: "",
      };
    }
    if (cmd === "run --json") {
      return {
        exitCode: 0,
        stdout: JSON.stringify([
          {
            name: "hello",
            scope: "workspace",
            description: "Say hello",
            run: "echo hi",
            secrets: ["API_KEY"],
          },
          {
            name: "deploy-global",
            scope: "global",
            description: null,
            run: null,
            secrets: [],
          },
        ]),
        stderr: "",
      };
    }
    if (args[0] === "run" && args[1] === "hello") {
      return {
        exitCode: 0,
        stdout: "hi\n",
        stderr: "",
      };
    }
    return { exitCode: 0, stdout: JSON.stringify({ ok: true }), stderr: "" };
  };

  const { pi, tools } = makeFakePiHarness();
  const statusUpdates = [];
  const widgetUpdates = [];
  const fakeCtx = {
    hasUI: true,
    sessionManager: {
      getSessionId: () => "sess-pi-test",
    },
    ui: {
      setStatus(key, text) {
        statusUpdates.push({ key, text });
      },
      setWidget(key, lines) {
        widgetUpdates.push({ key, lines });
      },
    },
  };

  const ext = createPiPlexiExtension({
    env: {
      PLEXI_SOCKET: "/Users/u/.plexi-alpha/plexi.sock",
      PLEXI_PANE_ID: "1",
      PLEXI_CONTEXT_ID: "10",
      PLEXI_CHANNEL: "alpha",
    },
    checkSocketExists: () => true,
    runner,
  });
  const handle = ext(pi);

  await pi.emit("session_start", { reason: "startup" }, fakeCtx);
  assert.ok(statusUpdates.length > 0, "status bar should be updated on session_start");
  assert.match(statusUpdates.at(-1).text, /plexi\[alpha\] Video Edit#10 pane:1/);
  assert.ok(widgetUpdates.length > 0, "workspace widget should be updated on session_start");

  // Push a simulated event into the event subscriber and verify widget lines include it
  handle.events.ingestLine(
    JSON.stringify({
      event: "clip.updated",
      summary: "Cropped intro to 9:16",
      resource_id: "intro",
      revision_after: "rev-2",
    }),
  );
  const pollRes = await tools
    .get("plexi_events_poll")
    .execute("call-1", { stream: "clip.updated" }, undefined, undefined, fakeCtx);
  assert.equal(pollRes.details.events.length, 1);
  assert.equal(pollRes.details.events[0].revision_after, "rev-2");

  // Call mutating app tool with operation_id and verify continuation completion is recorded
  const callRes = await tools.get("plexi_app_call").execute(
    "call-3",
    {
      app_id: "clip-editor-probe",
      tool: "clip.crop",
      args: {
        clip_id: "intro",
        crop_preset: "9:16",
        expected_revision: "rev-1",
        operation_id: "op-crop-1",
      },
      wait_approved: true,
    },
    undefined,
    undefined,
    fakeCtx,
  );
  assert.equal(callRes.isError, false);
  assert.equal(callRes.details.output.revision_after, "rev-2");
  assert.ok(
    calls.some((c) => c[0] === "needs-you" && c[1] === "complete" && c[2] === "op-crop-1"),
    "completing app tool call with operation_id should mark continuation completed",
  );

  // List and run commands via plexi_run (shells to `plexi run --json` and `plexi run <name>`)
  const listRunRes = await tools
    .get("plexi_run")
    .execute("call-4", {}, undefined, undefined, fakeCtx);
  assert.equal(listRunRes.isError, false);
  assert.equal(listRunRes.details.commands.length, 2);
  assert.equal(listRunRes.details.commands[0].name, "hello");
  assert.equal(listRunRes.details.commands[0].scope, "workspace");
  assert.deepEqual(listRunRes.details.commands[0].secrets, ["API_KEY"]);

  const execRunRes = await tools
    .get("plexi_run")
    .execute("call-5", { command: "hello", args: ["world"] }, undefined, undefined, fakeCtx);
  assert.equal(execRunRes.isError, false);
  assert.equal(execRunRes.details.stdout, "hi\n");
  assert.ok(
    calls.some(
      (c) => c[0] === "run" && c[1] === "hello" && c[2] === "--" && c[3] === "world",
    ),
    "plexi_run with command and args should shell to `plexi run <name> -- <args>`",
  );
});

test("asks through Pi select and input without running a Plexi command", async () => {
  const { pi, tools } = makeFakePiHarness();
  const calls = [];
  const runner = async (_bin, args) => {
    calls.push(args);
    return { exitCode: 0, stdout: "{}", stderr: "" };
  };
  createPiPlexiExtension({ env: {}, runner })(pi);
  await pi.emit("session_start", {}, {});
  calls.length = 0;

  const tool = tools.get("plexi_needs_you_ask");
  const ctx = { hasUI: true, ui: {
    async select(title, choices, options) {
      assert.equal(title, "Tea or coffee?");
      assert.deepEqual(choices, ["Tea", "Coffee"]);
      assert.equal(options.blockedKind, "question");
      return "Coffee";
    },
    async input(title, _placeholder, options) {
      assert.equal(title, "How do you take it?");
      assert.equal(options.blockedKind, "question");
      return "Black";
    },
  } };
  for (const [params, answer] of [
    [{ summary: "Tea or coffee?", choices: ["Tea", "Coffee"] }, "Coffee"],
    [{ summary: "How do you take it?" }, "Black"],
  ]) {
    const result = await tool.execute("ask", params, undefined, undefined, ctx);
    assert.equal(result.details.answer, answer);
  }
  assert.deepEqual(calls, []);
});

test("Pi confirms side-effecting tools and blocks a denied call", async () => {
  const { pi, listeners } = makeFakePiHarness();
  createPiPlexiExtension({ env: {}, runner: async () => ({ exitCode: 0, stdout: "{}", stderr: "" }) })(pi);
  const dialogs = [];
  const ctx = { hasUI: true, ui: { async confirm(title, message, options) {
    dialogs.push([title, message, options.blockedKind]);
    return false;
  } } };
  await pi.emit("session_start", {}, ctx);
  const offer = { toolName: "write", input: { path: "notes.md", content: "draft" } };
  const decisions = await Promise.all((listeners.get("tool_call") ?? []).map((handle) => handle(offer, ctx)));
  assert.ok(decisions.some((decision) => decision?.block));
  assert.equal(dialogs.length, 1);
  assert.match(dialogs[0][1], /notes\.md/);
  assert.equal(dialogs[0][2], "permission");
});

test("Pi tool gate asks for reads outside the pane workspace", async (t) => {
  const base = mkdtempSync(join(tmpdir(), "pi-tool-scope-"));
  t.after(() => rmSync(base, { recursive: true, force: true }));
  const cwd = join(base, "workspace");
  const outside = join(base, "workspace-other");
  mkdirSync(cwd);
  mkdirSync(outside);
  writeFileSync(join(cwd, "notes.md"), "within scope");
  writeFileSync(join(outside, "notes.md"), "outside scope");
  symlinkSync(join(outside, "notes.md"), join(cwd, "link.md"));

  const { call, dialogs } = await toolGate(cwd, false, true);
  await call("read", { path: "notes.md" });
  assert.deepEqual(dialogs, []);
  for (const path of [join(outside, "notes.md"), "../workspace-other/notes.md", "link.md"]) {
    assert.equal(await call("read", { path }), true, path);
  }
  assert.deepEqual(dialogs, Array(3).fill("Allow read?"));
});

test("Pi tool gate lets Pi's own ls, grep and find search inside the workspace", async (t) => {
  const base = mkdtempSync(join(tmpdir(), "pi-tool-scope-"));
  t.after(() => rmSync(base, { recursive: true, force: true }));
  const cwd = join(base, "workspace");
  const outside = join(base, "workspace-other");
  mkdirSync(join(cwd, "src"), { recursive: true });
  mkdirSync(outside);
  symlinkSync(outside, join(cwd, "link"));

  const { call, dialogs } = await toolGate(cwd);
  for (const [tool, input] of [
    ["ls", {}],
    ["ls", { path: "src" }],
    ["grep", { pattern: "todo" }],
    ["grep", { pattern: "todo", path: "src", glob: "*.ts" }],
    ["find", { pattern: "*.md" }],
    ["find", { pattern: "*.md", path: "." }],
  ]) {
    assert.equal(await call(tool, input), false, `${tool} ${JSON.stringify(input)}`);
  }
  assert.deepEqual(dialogs, []);
  for (const [tool, path] of [["ls", outside], ["grep", "../workspace-other"], ["find", "link"]]) {
    assert.equal(await call(tool, { pattern: "x", path }), true, `${tool} ${path}`);
  }
  assert.deepEqual(dialogs, ["Allow ls?", "Allow grep?", "Allow find?"]);
});

test("Assistant ls, grep and find run unprompted only inside the live context root", async (t) => {
  const base = mkdtempSync(join(tmpdir(), "pi-assistant-scope-"));
  t.after(() => rmSync(base, { recursive: true, force: true }));
  const root = join(base, "workspace");
  const outside = join(base, "workspace-other");
  mkdirSync(join(root, "src"), { recursive: true });
  mkdirSync(outside);
  symlinkSync(outside, join(root, "link"));

  const inside = await toolGate(root, false, true, root);
  for (const tool of ["ls", "grep", "find"]) {
    const input = { pattern: "x", path: "src" };
    assert.equal(await inside.call(tool, input), false, tool);
    assert.equal(input.path, realpathSync(join(root, "src")), tool);
    assert.equal(await inside.call(tool, { pattern: "x" }), false, `${tool} default`);
  }
  assert.deepEqual(inside.dialogs, []);
  for (const [tool, path] of [["ls", "../workspace-other"], ["grep", "link"], ["find", outside]]) {
    assert.equal(await inside.call(tool, { pattern: "x", path }), true, `${tool} ${path}`);
  }
  assert.deepEqual(inside.dialogs, ["Allow ls?", "Allow grep?", "Allow find?"]);

  // Launched from outside the live root, the default "." search is outside too.
  const away = await toolGate(outside, false, true, root);
  for (const tool of ["ls", "grep", "find"]) {
    assert.equal(await away.call(tool, { pattern: "x" }), true, tool);
  }
  assert.deepEqual(away.dialogs, ["Allow ls?", "Allow grep?", "Allow find?"]);
});

test("Pi tool gate asks for read-only tools that an extension replaced", async (t) => {
  const cwd = mkdtempSync(join(tmpdir(), "pi-tool-scope-"));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const { call, dialogs } = await toolGate(cwd, undefined, false, cwd, { source: "extension" });
  for (const tool of ["read", "ls", "grep", "find"]) {
    assert.equal(await call(tool, { pattern: "x", path: "." }), true, tool);
  }
  assert.deepEqual(dialogs, ["Allow read?", "Allow ls?", "Allow grep?", "Allow find?"]);
});

test("Pi tool gate asks for plexi_run and unlisted tools", async () => {
  const { call, dialogs } = await toolGate();
  assert.equal(await call("plexi_run", { command: "hello" }), true);
  assert.equal(await call("new_extension_tool", {}), true);
  assert.deepEqual(dialogs, ["Allow plexi_run?", "Allow new_extension_tool?"]);
});

test("terminal Pi resolves relative reads from its own working directory", async (t) => {
  const root = mkdtempSync(join(tmpdir(), "pi-terminal-read-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const cwd = join(root, "app");
  mkdirSync(cwd);
  writeFileSync(join(root, "README.md"), "workspace readme");
  writeFileSync(join(cwd, "README.md"), "app readme");

  const { call, dialogs } = await toolGate(cwd, false, false, root);
  const input = { path: "README.md" };
  assert.equal(await call("read", input), false);
  assert.deepEqual(dialogs, []);
  assert.equal(readFileSync(resolve(cwd, input.path), "utf8"), "app readme");
});

test("Pi native read uses the live root and passes Pi the canonical file", async (t) => {
  const base = mkdtempSync(join(tmpdir(), "pi-tool-live-scope-"));
  t.after(() => rmSync(base, { recursive: true, force: true }));
  const launchRoot = join(base, "launch");
  const newRoot = join(base, "current");
  mkdirSync(launchRoot);
  mkdirSync(newRoot);
  const original = join(launchRoot, "original.md");
  const current = join(newRoot, "current.md");
  const alias = join(newRoot, "alias.md");
  writeFileSync(original, "launch scope");
  writeFileSync(current, "current scope");
  symlinkSync(current, alias);

  const { pi } = makeFakePiHarness();
  pi.registerTool({ name: "read", sourceInfo: { source: "builtin" } });
  let liveRoot = launchRoot;
  createPiPlexiExtension({
    env: { PLEXI_CONTEXT_ROOT: launchRoot, PLEXI_PANE_ID: "1", PLEXI_CONTEXT_ID: "10", PLEXI_SOCKET: "/tmp/isolated.sock", PLEXI_PI_ASSISTANT: "1" },
    checkSocketExists: () => true,
    runner: async (_bin, args) => ({
      exitCode: 0,
      stdout: JSON.stringify(args[1] === "list" && args[0] === "pane"
        ? [{ id: 1, context_id: 10 }]
        : { context_root: liveRoot }),
      stderr: "",
    }),
  })(pi);
  const dialogs = [];
  const ctx = { cwd: launchRoot, hasUI: true, ui: { async confirm(title) {
    dialogs.push(title);
    return false;
  } } };
  await pi.emit("session_start", {}, ctx);
  await pi.emit("tool_call", { toolName: "read", input: { path: original } }, ctx);
  assert.deepEqual(dialogs, []);

  liveRoot = newRoot;
  await pi.emit("tool_call", { toolName: "read", input: { path: "original.md" } }, ctx);
  assert.deepEqual(dialogs, ["Allow read?"]);
  const input = { path: alias, offset: 2 };
  await pi.emit("tool_call", { toolName: "read", input }, ctx);
  assert.deepEqual(dialogs, ["Allow read?"]);
  assert.deepEqual(input, { path: realpathSync(current), offset: 2 });
});

test("Pi tool gate approves only boolean true", async () => {
  for (const response of ["false", "true", 1, {}, undefined, null, false, true]) {
    const { call } = await toolGate(undefined, response);
    assert.equal(await call("write", { path: "notes.md" }), response !== true, String(response));
  }
});

test("Assistant pane inspection uses host consent while terminal Pi still prompts", async () => {
  const assistant = await toolGate("/workspace", false, true);
  assert.equal(await assistant.call("plexi_pane_inspect", { pane_id: 2 }), false);
  assert.equal(await assistant.call("write", { path: "notes.md" }), true);
  assert.deepEqual(assistant.dialogs, ["Allow write?"]);
  const terminal = await toolGate("/workspace", false);
  assert.equal(await terminal.call("plexi_pane_inspect", { pane_id: 2 }), true);
});

test("Pi pane inspection requests state and capture together", async () => {
  const { pi, tools } = makeFakePiHarness();
  const calls = [];
  createPiPlexiExtension({
    env: { PLEXI_PANE_ID: "1", PLEXI_CONTEXT_ID: "10", PLEXI_SOCKET: "/tmp/isolated.sock", PLEXI_PI_ASSISTANT: "1" },
    checkSocketExists: () => true,
    runner: async (_bin, args) => {
      if (args[0] === "pane" && ["state", "capture"].includes(args[1])) calls.push(args);
      const payload = args[1] === "list" && args[0] === "pane" ? [{ id: 1, context_id: 10 }]
        : args.includes("--capture-lines") ? { pane_id: 2, type: "terminal", capture: { lines: ["hello"] } }
        : { pane_id: 2, type: "terminal" };
      return { exitCode: 0, stdout: JSON.stringify(payload), stderr: "" };
    },
  })(pi);
  await pi.emit("session_start", {}, {});
  const result = await tools.get("plexi_pane_inspect").execute("inspect", { pane_id: 2, capture: true, last_lines: 10 });
  assert.deepEqual(calls, [["pane", "state", "2", "--capture-lines", "10"]]);
  assert.deepEqual(result.details, {
    ok: true, pane_id: 2, state: { pane_id: 2, type: "terminal" },
    capture: `${JSON.stringify({ lines: ["hello"] }, null, 2)}\n`,
    error: undefined, error_code: undefined,
  });
});

async function toolGate(cwd, response, assistant = false, contextRoot = cwd, sourceInfo = { source: "builtin" }) {
  const { pi, listeners } = makeFakePiHarness();
  for (const name of ["read", "ls", "grep", "find"]) pi.registerTool({ name, sourceInfo });
  createPiPlexiExtension({
    env: cwd ? {
      PLEXI_PANE_ID: "1", PLEXI_CONTEXT_ID: "10", PLEXI_SOCKET: "/tmp/isolated.sock",
      PLEXI_CONTEXT_ROOT: contextRoot,
      ...(assistant ? { PLEXI_PI_ASSISTANT: "1" } : {}),
    } : {},
    checkSocketExists: () => true,
    runner: async (_bin, args) => ({
      exitCode: 0,
      stdout: JSON.stringify(args[1] === "list" && args[0] === "pane"
        ? [{ id: 1, context_id: 10 }]
        : { context_root: contextRoot }),
      stderr: "",
    }),
  })(pi);
  const dialogs = [];
  const ctx = { cwd, hasUI: true, ui: { async confirm(title) {
    dialogs.push(title);
    return response;
  } } };
  await pi.emit("session_start", {}, ctx);
  return {
    dialogs,
    async call(toolName, input) {
      const decisions = await Promise.all(listeners.get("tool_call").map((fn) => fn({ toolName, input }, ctx)));
      return decisions.some((decision) => decision?.block);
    },
  };
}

test("the native Pi lifecycle reports each event once with its original payload", async () => {
  const tempDir = mkdtempSync(join(tmpdir(), "pi-plexi-sessions-"));
  const sessionFile = join(tempDir, "session.jsonl");
  const reports = [];
  const runner = async (_bin, args) => ({
    exitCode: 0,
    stdout: JSON.stringify(args[0] === "pane" ? [{ id: 1, context_id: 10 }] : {}),
    stderr: "",
  });
  const { pi } = makeFakePiHarness();
  const options = {
    env: { PLEXI_SOCKET: "/tmp/isolated.sock", PLEXI_PANE_ID: "1", PLEXI_CONTEXT_ID: "10" },
    checkSocketExists: () => true,
    runner,
    reportHook: async (payload) => { reports.push(payload); },
  };
  createPiPlexiExtension(options)(pi);
  const { createPiPlexiExtension: secondCopy } = await import("../extensions/index.ts?hook-copy");
  secondCopy(options)(pi);

  const ctx = { sessionManager: {
    getSessionId: () => "pi-session",
    getSessionFile: () => sessionFile,
  } };
  const tool = { toolName: "read", toolCallId: "call-1" };
  await pi.emit("session_start", { reason: "startup" }, ctx);
  await pi.emit("session_shutdown", {}, ctx);
  await pi.emit("session_start", { reason: "new" }, ctx);
  await pi.emit("before_agent_start", {}, ctx);
  await pi.emit("agent_start", {}, ctx);
  await pi.emit("tool_call", { ...tool, args: { path: "notes" } }, ctx);
  await pi.emit("tool_result", { ...tool, input: { path: "notes" }, isError: false }, ctx);
  await pi.emit("agent_end", {}, ctx);
  await pi.emit("session_shutdown", {}, ctx);
  writeFileSync(sessionFile, "");
  await pi.emit("session_start", { reason: "resume" }, ctx);
  await pi.emit("session_shutdown", {}, ctx);

  assert.deepEqual(reports.map(({ hook_event_name, session_id }) => [hook_event_name, session_id]), [
    ["session_start", ""], ["session_shutdown", ""], ["session_start", ""],
    ["before_agent_start", "pi-session"], ["agent_start", "pi-session"],
    ["tool_call", "pi-session"], ["tool_result", "pi-session"],
    ["agent_end", "pi-session"], ["session_shutdown", "pi-session"],
    ["session_start", "pi-session"], ["session_shutdown", "pi-session"],
  ]);
  assert.equal(reports[0].reason, "startup");
  assert.deepEqual(reports[5], {
    hook_event_name: "tool_call", session_id: "pi-session",
    tool_name: "read", tool_input: { path: "notes" }, tool_use_id: "call-1",
  });
  assert.deepEqual(reports[6], {
    ...reports[5], hook_event_name: "tool_result", is_error: false,
  });
});

test("a workspace snapshot failure does not suppress Pi lifecycle hooks", async () => {
  const { pi } = makeFakePiHarness();
  const reports = [];
  const handle = createPiPlexiExtension({
    env: { PLEXI_SOCKET: "/tmp/isolated.sock", PLEXI_PANE_ID: "1" },
    checkSocketExists: () => true,
    runner: async () => ({ exitCode: 1, stdout: "", stderr: "host unavailable" }),
    reportHook: async ({ hook_event_name }) => { reports.push(hook_event_name); },
  })(pi);
  await pi.emit("session_start", {}, {});
  await pi.emit("session_shutdown", {}, {});
  assert.equal(handle.getAttachConfig().attached, false);
  assert.deepEqual(reports, ["session_start", "session_shutdown"]);
});

test("an older package's factory tools make the bundled copy dormant", async () => {
  const { pi, commands } = makeFakePiHarness();
  const oldTool = { name: "plexi_workspace_overview" };
  let reports = 0;
  // Test the order in which Pi loads the explicit bundle before user packages.
  createPiPlexiExtension({
    env: { PLEXI_SOCKET: "/tmp/isolated.sock", PLEXI_PANE_ID: "1" },
    checkSocketExists: () => true,
    runner: async () => ({ exitCode: 0, stdout: "{}", stderr: "" }),
    reportHook: async () => { reports++; },
  })(pi);
  pi.registerTool(oldTool);
  pi.registerCommand("plexi-status", { handler() {} });
  await pi.emit("session_start", {}, {});
  await pi.emit("before_agent_start", {}, {});
  await pi.emit("session_shutdown", {}, {});
  assert.deepEqual(pi.getAllTools(), [oldTool]);
  assert.deepEqual([...commands.keys()], ["plexi-status"]);
  assert.equal(reports, 0);
});

test("agent tool synthesis binds allowed roles and preserves structured question replies", async () => {
  const { buildAgentTools } = await import("../src/tools.ts");
  const calls = [];
  const client = { async runJson(args, timeout) {
    calls.push({ args, timeout });
    return { ok: true, data: { status: "question", pane_id: 81, question: "Which branch?" } };
  } };
  const tools = buildAgentTools(client, ["tester", "code-review"], ["writer"]);
  assert.deepEqual(tools.map(t => t.name), ["agent_call_tester", "agent_call_code-review", "agent_message", "agent_handoff"]);
  const result = await tools[0].execute("call", { task: "Verify", worktree: "feature/check" });
  assert.equal(result.details.status, "question");
  assert.deepEqual(calls[0].args, ["agent", "call", "tester", "--task", "Verify", "--worktree", "feature/check"]);
  await tools[2].execute("reply", { pane_id: 81, text: "alpha", wait: true });
  assert.deepEqual(calls[1].args, ["agent", "message", "81", "alpha", "--wait"]);
  const refused = await tools[3].execute("handoff", { role: "tester", task: "Continue" });
  assert.equal(refused.isError, true);
  assert.equal(calls.length, 2);
  await tools[3].execute("handoff", { role: "writer", task: "Continue" });
  assert.deepEqual(calls[2].args, ["agent", "handoff", "writer", "--task", "Continue"]);
});

test("session start synthesizes agent tools from the live pane role", async () => {
  const { pi, tools } = makeFakePiHarness();
  const calls = [];
  const runner = async (_bin, args) => {
    calls.push(args);
    let data = [];
    if (args[0] === "pane" && args[1] === "list") data = [{ id: 1, type: "terminal", context_id: 10, agent_role: "lead" }];
    if (args[0] === "agent" && args[1] === "show") data = { can_call: ["tester"], can_handoff: ["writer"] };
    return { exitCode: 0, stdout: JSON.stringify(data), stderr: "" };
  };
  createPiPlexiExtension({
    env: { PLEXI_RUNNING: "1", PLEXI_PANE_ID: "1", PLEXI_CONTEXT_ID: "10", PLEXI_SOCKET: "/tmp/plexi-alpha/notify.sock", PLEXI_CHANNEL: "alpha" },
    runner, checkSocketExists: () => true,
  })(pi);
  await pi.emit("session_start", {}, {});
  assert.equal(tools.has("agent_call_tester"), true);
  assert.equal(tools.has("agent_call_writer"), false);
  assert.equal(tools.has("agent_message"), true);
  assert.ok(calls.some(args => args.join(" ") === "agent show lead --json"));
  await pi.emit("session_shutdown", {}, {});
});

test("buildContainerContext describes the pane and the native surfaces", () => {
  const attached = buildContainerContext({
    status: "attached",
    attached: true,
    paneId: 7,
    contextId: 10,
    channel: "alpha",
    plexiBin: "plexi",
    env: {},
  });
  assert.match(attached, /pane #7/);
  assert.match(attached, /channel: alpha/);
  assert.match(attached, /plexi view open text-editor/);
  assert.match(attached, /image-viewer/);
  assert.match(attached, /video-player/);
  assert.match(attached, /audio-player/);
  assert.match(attached, /file_browser/);

  assert.equal(
    buildContainerContext({
      status: "detached_outside_plexi",
      attached: false,
      channel: "stable",
      plexiBin: "plexi",
      env: {},
    }),
    undefined,
  );
});

test("an attached session injects the Plexi container section into the system prompt", async () => {
  const { pi } = makeFakePiHarness();
  const runner = async (_bin, args) => ({
    exitCode: 0, stdout: args[0] === "pane" ? '[{"id":7,"context_id":10}]' : "[]", stderr: "",
  });
  createPiPlexiExtension({
    env: {
      PLEXI_SOCKET: "/tmp/plexi-alpha/notify.sock",
      PLEXI_PANE_ID: "7",
      PLEXI_CONTEXT_ID: "10",
      PLEXI_CHANNEL: "alpha",
    },
    checkSocketExists: () => true,
    runner,
  })(pi);

  const event = { systemPromptOptions: { sections: {} } };
  await pi.emit("session_start", {}, {});
  await pi.emit("before_agent_start", event, {});
  const text = event.systemPromptOptions.sections[PLEXI_CONTAINER_SECTION];
  assert.equal(typeof text, "string");
  assert.match(text, /pane #7/);
  assert.match(text, /plexi view open text-editor/);
  // Stint 1050: an attached agent must know the notes editor exists without
  // having to load the (model-invocation-disabled) `plexi-cli` skill.
  assert.match(text, /plexi open <path>/);
  assert.match(text, /plexi note rm/);
});

test("a detached session injects no Plexi container section", async () => {
  const { pi } = makeFakePiHarness();
  const runner = async () => ({ exitCode: 0, stdout: "[]", stderr: "" });
  createPiPlexiExtension({
    env: {},
    runner,
  })(pi);

  const event = { systemPromptOptions: { sections: {} } };
  await pi.emit("session_start", {}, {});
  await pi.emit("before_agent_start", event, {});
  assert.deepEqual(event.systemPromptOptions.sections, {});
});

test("before_agent_start tolerates a prompt event with no system prompt options", async () => {
  const { pi } = makeFakePiHarness();
  const runner = async () => ({ exitCode: 0, stdout: "[]", stderr: "" });
  createPiPlexiExtension({
    env: {
      PLEXI_SOCKET: "/tmp/plexi-alpha/notify.sock",
      PLEXI_PANE_ID: "7",
      PLEXI_CONTEXT_ID: "10",
      PLEXI_CHANNEL: "alpha",
    },
    checkSocketExists: () => true,
    runner,
  })(pi);
  await pi.emit("session_start", {}, {});
  await pi.emit("before_agent_start", {}, {});
});

test("Stint 1026: orient reports registered agents from the one gather it already runs", async () => {
  const calls = [];
  const seen = new Set();
  const batch = new Set([
    "pane list",
    "context list",
    "agent list",
    "plugin tools",
    "needs-you reconcile",
  ]);
  let releaseBatch;
  const batchIssued = new Promise((resolve) => {
    releaseBatch = resolve;
  });
  // Every call must be in flight before any of them resolves: `agent list`
  // rides the existing Promise.all instead of becoming a sequential
  // round-trip. A sequential implementation never releases the barrier.
  const barrier = Promise.race([
    batchIssued,
    new Promise((_resolve, reject) =>
      setTimeout(
        () =>
          reject(
            new Error(
              `orient did not issue its whole batch concurrently (missing: ${[...batch]
                .filter((cmd) => !seen.has(cmd))
                .join(", ")})`,
            ),
          ),
        5000,
      ),
    ),
  ]);
  const runner = async (_bin, args) => {
    calls.push(args);
    const cmd = args.slice(0, 2).join(" ");
    seen.add(cmd);
    if (seen.size === batch.size) releaseBatch();
    await barrier;
    if (cmd === "pane list") {
      return {
        exitCode: 0,
        stdout: JSON.stringify([
          { id: 1, type: "terminal", title: "pi-agent", context_id: 10, context_name: "Work" },
        ]),
        stderr: "",
      };
    }
    if (cmd === "context list") {
      return {
        exitCode: 0,
        stdout: JSON.stringify([{ context_id: 10, name: "Work", is_active: true }]),
        stderr: "",
      };
    }
    if (cmd === "agent list") {
      return {
        exitCode: 0,
        stdout: JSON.stringify({
          agents: [
            { name: "default", tier: "built-in", harness: "pi" },
            { name: "paul", display_name: "Paul", tier: "global", harness: "claude" },
            { name: "paul", display_name: "Paul", tier: "workspace", harness: "pi" },
            { name: "researcher", display_name: "Researcher", tier: "workspace", harness: "pi" },
          ],
          unrecognised_agent_directories: [],
        }),
        stderr: "",
      };
    }
    if (cmd === "plugin tools") {
      return {
        exitCode: 0,
        stdout: JSON.stringify({ ok: true, context_id: 10, tools: [] }),
        stderr: "",
      };
    }
    if (cmd === "needs-you reconcile") {
      return {
        exitCode: 0,
        stdout: JSON.stringify({ ok: true, items: [], continuations: [] }),
        stderr: "",
      };
    }
    return { exitCode: 0, stdout: "[]", stderr: "" };
  };

  const client = new PlexiCliClient(
    {
      status: "attached",
      attached: true,
      channel: "alpha",
      paneId: 1,
      contextId: 10,
      socketPath: "/tmp/plexi-alpha/notify.sock",
      plexiBin: "plexi",
      env: { PLEXI_PANE_ID: "1" },
    },
    runner,
  );

  const snapshot = await client.fetchWorkspaceOverview("sess-1");
  assert.deepEqual(
    snapshot.agents,
    [
      { name: "default", tier: "built-in", harness: "pi" },
      { name: "paul", tier: "workspace", harness: "pi" },
      { name: "researcher", tier: "workspace", harness: "pi" },
    ],
    "a workspace definition shadows the global one and is reported once",
  );
  assert.equal(
    calls.filter((args) => args.slice(0, 2).join(" ") === "agent list").length,
    1,
    "`agent list --json` is issued exactly once",
  );
  assert.equal(calls.length, batch.size, "orient issues no extra CLI invocation");

  const { pi, tools } = makeFakePiHarness();
  createPiPlexiExtension({
    env: {
      PLEXI_SOCKET: "/tmp/plexi-alpha/notify.sock",
      PLEXI_PANE_ID: "1",
      PLEXI_CONTEXT_ID: "10",
      PLEXI_CHANNEL: "alpha",
    },
    checkSocketExists: () => true,
    runner,
  })(pi);
  await pi.emit("session_start", {}, {});
  assert.match(
    tools.get("plexi_workspace_overview").description,
    /registered agents/i,
    "the tool declaration must name what it returns",
  );

  // The skill that opens with `plexi agent list` must select on a bare agent name.
  const skill = readFileSync(new URL("../skills/plexi/SKILL.md", import.meta.url), "utf8");
  const description = skill.match(/^description: "(.*)"$/m)?.[1] ?? "";
  assert.match(description, /registered agents/i);
  assert.match(skill, /agent registry/, "Orient first must name the registry step");
});

test("abort cancels an open Pi question", async () => {
  const { pi, tools } = makeFakePiHarness();
  createPiPlexiExtension({ env: {}, runner: async () => ({ exitCode: 0, stdout: "{}", stderr: "" }) })(pi);
  await pi.emit("session_start", {}, {});
  const controller = new AbortController();
  const answer = tools.get("plexi_needs_you_ask").execute(
    "ask", { summary: "Name this file" }, controller.signal, undefined,
    { hasUI: true, ui: { input(_title, _placeholder, options) {
      assert.equal(options.signal, controller.signal);
      return new Promise((resolve) => options.signal.addEventListener("abort", () => resolve(undefined)));
    } } },
  );
  controller.abort();
  assert.equal((await answer).details.status, "canceled");
});
