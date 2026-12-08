# src/host — Agent Contract

**Read before editing anything under `src/host/`:** this file, plus the root
`AGENTS.md`.

## The three scope models

Plexi has three scope models. They are not variants of one thing, and picking the
wrong one is how cross-context leaks and per-channel data forks get built. Decide
which class your resource is in *before* writing path or visibility code.

| Model | Owns | Keyed on | Channel | Tiers relate by |
|---|---|---|---|---|
| `scope.rs` — `ScopeOrigin` / `Scope` / `evaluate_reach` | in-memory and wire resources: connector tools, event streams, directed and typed pipes, notifications | `context_id` (runtime reachability) | n/a | nothing; a resource is owned in exactly one context |
| `state_scope.rs` — `StateScope` / `UserDataKind` | files a user owns: app state, notes | canonical context root (a file address) | **neutral** `.plexi` | accumulation; both tiers are real and both are read |
| `../app/registry.rs` — `RegistrySource` | layered config discovery: apps, agents | context root from the host in a pane, cwd walk outside one | **scoped** `workspace_channel_dir()` | shadowing; a local entry replaces a global one of the same id |

Three rules follow from the table, and each one has been violated at least once:

- **Config may fork per channel; user data must not.** An app definition is
  config, so it lives under `workspace_channel_dir()`. A note or an app's saved
  state is the user's, so it lives under the channel-neutral `.plexi` — otherwise
  running a beta or PR build silently splits their data in two.
- **Config entries shadow; documents accumulate.** Shadowing needs a stable id to
  shadow *by*. Notes have no such id, so a note present in two tiers is not a
  precedence question, and both tiers are listed. Where an ambiguity genuinely
  cannot be resolved (two notes with the same wiki name), withhold and report
  every candidate — never silently pick a winner. `ToolRegistry::snapshot_for_caller`
  is the precedent.
- **`evaluate_reach` is not a file-visibility predicate.** It answers "may a
  caller in this context see a resource owned in that one" for live, in-process
  resources. A file is addressed, not reached; `state_scope.rs` is deliberately
  outside `evaluate_reach` and that is not a gap.

### Adding a kind to `state_scope.rs`

Add a `UserDataKind` variant and route every path through `user_data_dir`. Do not
build a parallel resolver, and do not rename an existing kind's directory — those
names are user-data addresses. `assert_within_scope` is kind-aware and must be
called before any write: it rejects a symlinked `.plexi/` or `<kind>/` that would
redirect writes outside the scope.

### Do not resurrect the deleted layered-source resolver

`ResolvedSource<T>`, `resolve_layers`, and `Scope::{Global, Context, Window}` were
built in stint 0724 and deleted in the same PR under
`cargo clippy --bin plexi -- -D warnings` because nothing constructed them. Stint
0744 is archived "resolved by deletion," and its ruling stands: a future layered
-source consumer designs against its own requirements rather than restoring the
unused version. Two consequences for anyone adding scope code here:

- Run `cargo clippy --bin plexi -- -D warnings`, not just `cargo build`. Every
  phase of 0724 passed local builds and was caught by that gate at the end.
- Speculative generality in this module gets deleted, so add the variant when the
  consumer exists — not before.

## Why an env var can never carry current scope

`PLEXI_CONTEXT_ROOT` is stamped into a pane's environment when the pane spawns, and
a parent process cannot mutate a running child's environment. After
`plexi context set-root`, every long-lived pane shell holds a permanently stale
copy. Anything that must be *current* therefore has exactly two options:

- ask the host, which owns the live router; or
- derive it from the working directory, which is always current — the nearest
  ancestor holding a `.plexi` directory (`notes::anchored_root_for`).

Notes use the filesystem resolver. App state uses the host in a pane and file
scope outside one; the CLI contract lives in `src/cli/AGENTS.md`. `ScopeOrigin`'s
module doc bans env vars as authority inputs for the same reason.

## Experiment data

An experiment owns its storage in its own versioned location and never writes core state (config, layout, grants). There is no migration code for experiments: on a format change, move the old data aside and start fresh with a notice. Graduation to stable freezes the format. See `src/release.rs`.

## Traps

- **macOS can hide a system binary's process environment.** `sysinfo::Process::environ` and `ps eww` can both return no environment for pane shells and `sleep`, even when the host supplied a marker. Shutdown must retain root PID/start-time identity and walk descendants as well as matching `PLEXI_HOST_SESSION`. A fully reparented process with an unreadable or scrubbed marker cannot be safely attributed to the host.

- **The host's children get the host env, never the process env.** The login
  shell's PATH and vars are data in `crate::host::env`, merged with the launcher
  env; the process env is never mutated. Start every child with
  `host::env::helper`/`command` and read any variable the login shell could
  supply with `host::env::var`; `env_guard_tests` fails on a bypass. A pane
  starts from exactly `build_env_with_secrets` (`pane_pty` clears the inherited
  env). The launcher's `NO_COLOR` / `FORCE_COLOR` describe its own output and
  never reach a child: they turned panes monochrome despite
  `COLORTERM=truecolor`. A raw `std::env::var` is allowed only for `PLEXI_*`
  names and the skip list (`env::SKIP`) other than PATH, so a `PLEXI_*` variable
  set only in a shell rc does not reach a host launched from Finder.
- **A host reader can wait on the login shell.** The probe starts when a host
  launch is claimed and readers block until it answers (at most
  `LOGIN_SHELL_PROBE_LIMIT`); each wait is logged as `host_env: <caller> on
  thread <name> waited`. Do not read the host env on the UI thread before the
  window exists.
- **Agent pane env is scrubbed in `make_backend_settings`.** `scrub_pane_env`
  runs for every pane. Pass `agent_pane: true` from `PaneLaunchSpec.agent` or
  the profile path stays in the environment. The contract is in `src/cli/AGENTS.md`.
- **`shared_dir()`, never `home_dir().join(".plexi")`.** `crate::config::shared_dir()`
  carries a thread-local test override; re-deriving the path by hand produces a
  tier no test can isolate, so unit tests write into the developer's real
  `~/.plexi`.
- **A test that touches a user-data tier needs a `shared_dir` override, not just a
  profile override.** `set_test_profile_dir` isolates `config_dir()`, which is
  channel-scoped — it does nothing for the channel-neutral shared dir the tiers
  live in. `HostHarness` and `PlexiUiHarness` install
  `crate::config::set_test_shared_dir` for their lifetime; a plain unit test must
  install one itself. This is not theoretical: stint 0746's own test runs wrote
  files into a real `~/.plexi/notes/` before the guards existed. Any new kind added
  to `state_scope.rs` inherits the same hazard.
- **The symlink guard depends on canonicalizing only the base.** `scope_layout`
  returns a trusted base plus literal tail components on purpose: resolving the
  whole expected path would accept a symlinked `.plexi/` instead of rejecting it.
- **A context rooted at the home directory has the global tier as its context
  tier.** `new_context_empty` produces exactly that, so any code listing both
  tiers must dedupe canonically or it shows the same directory twice.
- **Live logs roll while the host runs; the in-memory windows are bounded.** `plexi.log`, `events.jsonl`, `effects.jsonl` and `sessions/<sess-id>.jsonl` are written through `platform::rolling::RollingFile` (10 MB or a calendar-day change, at a line boundary). Archives are `<stem>-<YYYY-MM-DD>[.<n>].<ext>` and `prune_controlled_logs` is the one pruner. `AppTimeline.events` and `PermissionMonitor.audit_mem` are rings; the durable record is the session trace, so nothing may rely on an old event still being in memory. Trace taps address the profile from the monitor (`record_in`), never `config_dir()`, on worker threads.
- **`WasmPythonRuntime::launch` returns before the guest can run any Python.**
  The Wasmtime compile of the CPython WASI module happens on the guest thread
  *after* `launch` returns, behind a process-global cache mutex, and costs
  seconds cold (measured ~5.9s on an M-series laptop, uncontended) — plus however
  long a parallel caller waits behind someone else's compile. Any deadline a
  caller sets for "the app answered" must therefore start at
  `WasmPythonRuntime::has_started`, never at `launch`: charge the compile to the
  app and a guest that crashes at import gets misreported as an unresponsive one,
  because the budget expires while the guest is still queued and there is no
  process exit to observe yet. `HeadlessDeadline` runs the two clocks separately
  for that reason. This hides locally and fires in CI, where the runners are
  roughly 4x slower (`PLEXI_SCENE_TIMEOUT_SCALE: '4'` in
  `.github/workflows/distribution.yml` is the standing measurement) and 2000+
  tests compete for cores.
- **CPython-WASM perf samples stay at debug.** `record_render_perf` writes one
  line per painted Python pane per sample window. The Logs app tails the same
  channel log and re-renders when the tail changes, so an info sample becomes a
  permanent self-refreshing row of that pane's own telemetry. Guest `log` lines
  must honor the SDK `level` field for the same reason: a debug inventory poll
  that the host rewrites as info refills the tail. Unrecognized guest message
  types warn once per type per window; repeats stay at debug.
- **A verified executable cannot be exec'd by descriptor on macOS.** `execve("/dev/fd/N")` returns EACCES (measured on macOS 14.5) and there is no `fexecve`, so `src/host/cli_ops/exec.rs` seals the exact approved bytes into a private `0700` copy cached by app id, program name and content digest (a superseded digest loses its copy; uninstalling the app removes all of its copies), re-verifies that copy from a descriptor immediately before spawn, and spawns only the copy. Because it runs a copy, a program that loads `@executable_path`, `@loader_path` or `@rpath` libraries fails with the typed `executable_not_self_contained` error. Never replace this with hash-then-spawn-by-path: the path can change between the two. A same-user process racing inside the random private directory is the recorded residual.
- **CLI operation grants bind package content and the operation binding, not the pane.** `TargetType::CliOperation` ignores instance and context ids in `GrantRecord::matches` on purpose, so a remembered grant survives a restart that renumbers panes. The binding digest in `resource_id` and the package digest in `package_id` carry the authority; a request that omits either matches nothing. Never name a CLI operation input key `operation_id`: the broker would treat a consumed one-shot grant as replayable for it.
- **Install staging lives outside `plugins/`.** The registry loads every manifest-bearing subdirectory of `plugins/`, so a leftover staging tree there would shadow the real app. `src/app/install_swap.rs` stages under `run/install-staging`, writes the completion marker last, and swaps in place.
- **Command handler data:** Store all required data in command fields; never look up from ambient state at dispatch time.
- **Context targeting:** `create_page_at` takes an explicit `context_id`. Never switch `active_window` or `router.active` to steer it.
- **Thread data through arguments:** Pass explicit parameters instead of mutating global focus/active state.
- **Login shell probes:** Host-spawned probes must be setsid-isolated (no controlling TTY, stdin=/dev/null, capture stdio). Use `run_login_shell_probe` in `src/host/env.rs`.

## Approval keyboard ownership

Permission-banner keyboard ownership lives in `src/app/approval_keyboard.rs` and
uses the existing focus stack. Route desktop decisions through
`PermissionMonitor::approve_pending`; its decision lock rejects duplicate answers
before grant or ledger mutation. Keybinding behavior is documented in
`docs/CONFIG.md`; never route pane-injected keys into desktop approvals.

## Inter-Pane Communication

Three disjoint planes with sanctioned transports:
- **Structured app-to-app data → event bus:** `DeclareEventStreams` / `EmitEvent` / `SubscribeAppEvents` (or `PipeOpenDirected` for exclusive duplex JSON channel).
- **Bulk binary data → typed pipes** (`src/host/typed_pipes.rs`): Unix socket + ring buffer for audio/video/MIDI frames.
- **Human-trust PTY injection → `plexi pane send`:** For human terminal driving only. Never route app-to-app data through PTY injection.
