Plexi reads config.toml from the active channel profile. Alpha uses ~/.plexi-alpha/config.toml, beta uses ~/.plexi-beta/config.toml, main uses ~/.plexi/config.toml, and PR builds use ~/.plexi-pr-<N>/config.toml.

Changes take effect on the next launch unless a command says otherwise.

The plugin rename preserves permanent user-data keys: workspace secrets use
`[apps.<plugin-id>]`, agent event subscriptions use `app`, connector authority
targets keep `app.<tool>`, and AI budgets keep `per_app_daily_usd`. These are the
single stored representations, not alternate plugin command or manifest forms.
Existing routes, subscriptions, sealed grants and denials remain bound to the
same identities.

## Channel discipline

See the [configuration reference](../website/src/content/docs/config.md#channel-discipline) for channel profiles and installation behavior.

## Core-only startup

Set `core_only = true` at the top level of the channel-global config to start
with every plugin disabled. The default is false. Workspace overrides are
ignored for this key. Changes require a host restart, including changes made
with config reload.

For a PR profile, use `plexi-pr-<N> config set -g core_only=true`, then restart
that PR host. `plexi-pr-<N> host status --json` reports the running value in
`core_only` and `running.core_only`; a stopped host reports null.
Use `plexi-pr-<N> config set -g core_only=false` and restart to return to normal.
The terminal remains available to edit config with `$EDITOR`.

Core-only startup skips plugin seeding, registry discovery and every plugin
launch, including native views and direct paths. Plugin commands and shortcuts
report which plugin is unavailable. Notes capture/picker and UI gallery are
also withheld; trusted attention and consent remain host services.

Restored plugin panes show an inert “Core-only mode” view. Saving preserves the
original plugin identity, launch arguments, working folder and serialized state.
A later normal startup restores the original plugin. Closing a placeholder is
an explicit layout edit and removes that pane, as closing a normal pane would.
Plugin packages and user documents stay on disk.

## Experiments

Features outside the stable v1 surface are experiments. Every experiment is off by default on every channel, including alpha. Channels decide update cadence and profile directory, never features.

The running host holds the enabled set in its sealed policy (`broker::host_policy`), not in config.toml. `plexi experiments list` asks the host; with no host running, every experiment is off. `plexi experiments enable <name>` files a request ("Request filed. Approve it in the Plexi window.") and exits 2; a click in the Needs you queue turns it on. `disable` applies at once. When the host reads an experiment only at startup, enabling it prints `restart required: run `plexi host restart``.

An `[experiments]` table in config.toml turns nothing on. At host start, names it lists that the sealed policy lacks are filed as one Needs you request, so you can approve them with one click.

`plexi skill install` and `plexi completions` snapshot the enabled set when they run; rerun them after changing an experiment.

## Commands

```
plexi config list                  Print all known keys with type, value, and description.
plexi config list --json           Same, as a JSON array.
plexi config get KEY               Print a value from the selected config file.
plexi config get --json agents     Print the merged [agents.<name>] entries as JSON.
plexi config set KEY=VALUE ...     Write one or more keys in-place (e.g. theme.preset=dracula).
plexi config edit                  Open config.toml in Plexi's text editor (from a pane) or $EDITOR.
plexi config check                 Validate known keys and TOML syntax.
plexi config reset                 Back up config.toml → config.toml.bak and write the default template.
```

`config list` is the canonical way to discover valid keys before writing. Every `config` subcommand defaults to the workspace config when inside a workspace and the channel-global config otherwise. Override with `-g`/`--global` or `-w`/`--workspace`.

## Theme

Pick a preset and optionally override individual colors under `[theme]`:

```toml
[theme]
preset       = "catppuccin-mocha"
accent       = "#89b4fa"
terminal_bg  = "#292a44"
text_primary = "#cdd6f4"
```

Available presets: catppuccin-mocha, catppuccin-latte, dracula, tokyo-night, tokyo-day, gruvbox-dark, gruvbox-light, nord, solarized-dark, solarized-light, matrix, bios, plexi-night, plexi-dusk, plexi-dawn, plexi-day. A fresh profile starts in `plexi-dusk` (dark, the default); `plexi-night` is the near-black dark theme, and `plexi-dawn` and `plexi-day` are the light themes. All four share the Plexi violet accent, tuned per background to keep at least 3:1 contrast.

Known color keys: bg_darkest, bg_sidebar, bg_toolbar, terminal_bg, bg_hover, bg_sidebar_hover, bg_active, text_primary, text_dim, text_section, accent, border, foreground, background, black, red, green, yellow, blue, magenta, cyan, white, bright_black, bright_red, bright_green, bright_yellow, bright_blue, bright_magenta, bright_cyan, bright_white, bright_foreground.

Agent state colors are independent of the overall theme and default to the `okabe-ito` preset. Search **Settings: agent states** in the command palette to select a preset, or set `theme.state_preset`. State glyphs remain distinct even in the mono preset. Individual `theme.state_*` overrides take precedence; legacy `pip_working`, `pip_idle`, and `pip_blocked` overrides remain supported.

The `[attention]` table controls NeedsYou emphasis and Dock delivery. Changes apply through the config watcher. Reduce Motion keeps the attention ring static; Working alone does not animate. For accepted values and defaults, see the [generated configuration reference](../website/src/content/docs/config.md).

## AI

Plexi's own AI (the Assistant and plugin AI) runs on a Pi entry in the
`[agents]` table; see [Agents](#agents).

OpenRouter is the default cloud backend. Store the key in the global Plexi secret store:

```
plexi secret set OPENROUTER_API_KEY --global
```

The broker also reads `OPENROUTER_API_KEY` from the host process environment:

```
export OPENROUTER_API_KEY=...
```

Do not paste API keys into config.toml; no API-key config knob is supported.

Optional AI spend caps, and the default ledger client tag. A run can override `client`; when both are unset the ledger row stores null. `kind` is not a config key — it defaults to `output` per run.

```toml
[ai]
per_app_daily_usd = 1.00
global_daily_usd  = 10.00
# client = "personal"
```

## Keybindings

Add only the shortcuts you want to override:

```toml
[keybindings]
toggle_command_palette = "cmd+p"
open_config            = "cmd+comma"
```

`ui_scale_up` / `ui_scale_down` (Cmd+= / Cmd+-) step one global UI scale that
scales everything together: terminal text, UI text, spacing, cards, overlays and
modals. `ui_scale_reset` (Cmd+Shift+0) returns to 100%. The scale persists as
top-level `ui_scale` (0.6-2.0, default 1.0; out-of-range values are clamped).
`increase_font_size` (Cmd+=) / `decrease_font_size` (Cmd+-) adjust the focused
pane's text size independently of global interface scale.

`focus_approval` defaults to Cmd+Alt+P and focuses the oldest pending permission
banner. After its dimmed hint arms, `a` allows once, `d` denies, and Escape leaves
the request pending and returns keyboard focus. Typing in a pane never decides a
request. Shift+A opens confirmation for the banner's **Always deny** choice;
Enter confirms after a fresh arm delay, and Escape leaves it pending. Session
approval has no default decision key. See `ApprovalKeyboard` in
`src/app/approval_keyboard.rs` for the delay and focus contract.

Pane selection uses Cmd+Shift+H/J/K/L, or Cmd+Shift+click on a pane (again to
take it out), to extend from the focused pane. The first pane remains the anchor. Cmd+Enter wraps two or
more selected panes into a child context and enters it; with fewer selected, it
keeps the usual zoom or portal behavior. `close_pane` (Cmd+W) with two or more
selected closes them all, one at a time in selection order; a pane with unsaved
work, a `confirm_close` prompt or a non-empty portal shows its usual dialog, and
Cancel stops there, leaving the rest open and selected. The palette explains that "Close selected panes" needs at least two selected panes. Escape, plain Cmd+H/J/K/L, a
plain click, closing a selected pane, zooming, a tab switch that hides a
selected pane, or any other focus move (split, new pane, palette or CLI jump)
clears selection, so the close shortcut never acts on panes not drawn as
selected. A paused close ends when focus leaves the pane that asked.
Portals cannot be wrapped, and at least one pane must remain outside the child.
Cmd+D on a zoomed pane wraps it and creates a second pane beside it in the child.

`context_zoom_out` (Cmd+Escape) closes an open Plexi surface first, then moves
up one context level. The sidebar shows the active ancestry under its root; clicking an ancestor breadcrumb uses the same parent-return restoration and folds deeper rows. Closing a parent's last own pane unpacks its sole subcontext into the parent. At the root it stays in panes. The `tree_atlas` experiment
is off by default; when enabled, Cmd+Escape at the root opens the context tree
and Enter or Cmd+Enter opens the selected context directly.

Next/previous tab use Cmd+] / Cmd+[. `next_context`, `prev_context`, `nav_back`,
and `focus_history_forward` have no default shortcuts; they can be assigned in
`[keybindings]`.

Modifiers: cmd, shift, ctrl, alt. Aliases: command, control, opt, option.

Keys: a-z, 0-9, enter, escape, tab, space, backspace, delete, up, down, left, right, open_bracket, close_bracket, backslash, slash, comma, period, equals, minus.

For an unbound command, open its Actions menu in Cmd+P and choose **Assign
shortcut in config**. The editor shows the command ID. Set that ID in
`[keybindings]`, then save to reload. Use the [generated configuration
reference](https://plexiapp.com/docs/config/#keybindings-keybindings) for the
complete command ID table.

Unknown keys such as `hide_pane` are reported and ignored. Invalid chords keep
the default binding. `plexi config check` reports conflicts. `force_reload_plugin`
continues to work as an alias for `force_reload_view`.

## Notifications

```toml
[notifications]
enabled = true
focus_mode = false
# sound = "/System/Library/Sounds/Ping.aiff"
```

`sound` is an optional path to an audio file (WAV, MP3, FLAC, OGG) played once when a notification arrives, so an agent waiting on input can pull you back while Plexi is in the background. Unset means no sound; `sound = ""` also means no sound, so a workspace overlay can silence a globally configured cue. The cue only fires for a notification that would also be allowed to open the modal: `enabled = false` drops the notification before the cue ever runs, `focus_mode = true` suppresses it, and a notification that is not visible in the active context arrives silently — the cue and the modal share one interruption decision, so nothing ever beeps with nothing on screen.

### Notification scope

Scope decides which contexts a notification is visible in: `window` (only the originating window), `context` (only the context that produced it), or `global` (everywhere).

**A notification that does not request a scope is `context`.** It belongs to the context that produced it; following the user into unrelated contexts is the deliberate, opt-in case. Precedence, highest first:

1. An explicitly requested scope — `plexi notify --scope global|context|window`.
2. For plugin panes, the plugin's own `manifest.toml` `[launch] notification_scope`, which is a per-plugin policy declared by the plugin author and defaults to `window`.
3. Otherwise the shared default, `context`.

A `context`- or `window`-scoped notification needs a sender to attach to. `plexi notify` stamps the caller's own identity (`PLEXI_CONTEXT_ID` / `PLEXI_PANE_ID`) onto the request; the host attaches the notification to that context — never to whichever context happens to be active when the request is handled. When the sender cannot support the requested scope, the host resolves to the nearest wider scope it can honor (logged): `window` with a resolvable context but no live window narrows to `context`; a caller with no resolvable identity at all (a script running outside any pane with `PLEXI_SOCKET` exported, or a stale id) has no home context, so an explicit `--scope context|window` fails with an error at the CLI and an unscoped notification escalates to `global` — reachable everywhere rather than attached to a context that never produced it.

Host-raised config errors are the one deliberate exception: they are workspace-wide rather than a property of any one context, so they are explicitly `global`.

## Agents

```toml
[agents]
os_notifications = true
restore_mode = "lazy"

[agents.default]
harness = "pi"
provider = "openrouter"
model = "deepseek/deepseek-v4.1-flash"
thinking = "low"

[agents.claude]
command = "claude"
```

Each `[agents.<name>]` table is a named agent. A Pi entry (`harness = "pi"`) names the provider, model and thinking level Plexi routes through its proxy and secret store. Any other entry is a launch command only; Plexi keeps no model id for it. The Assistant and plugin AI route two providers: `openrouter`, with the host's OpenRouter key, and `openai-compatible`, which sends requests to the entry's `base_url` (the API root that serves `chat/completions`, e.g. `http://localhost:11434/v1` for Ollama, `http://localhost:1234/v1` for LM Studio). An `openai-compatible` entry is keyless for now: `api_key_secret` is refused until a key can be bound to a confirmed endpoint (stint 1288). The Assistant sends no thinking level to an `openai-compatible` endpoint. Any other provider is launched by Pi itself in a terminal pane and cannot run the Assistant or plugin AI. The Assistant, plugin AI and `plexi pane new --agent` use `default` unless a name is given (`/model <name>` in the Assistant, `--agent <name>`). Field rules are in the [generated configuration reference](../website/src/content/docs/config.md).

`restore_mode` controls how persisted agent sessions (`SavedAgentSession` in `workspace.toml`) are restored on host startup:

- `"lazy"` (default): active-context agent panes with a `session_id` auto-resume in their restored `cwd` via their Harness Adapter (`claude --resume <id>`, `codex resume <id>`, `pi --session <id>`, `agy --resume <id>`), while background and sub-context agent panes restore their status dots, slots, and `Blocked` / `NeedsYou` badges into a lightweight `[Plexi Standby]` view. It resumes only when Enter is pressed or explicit input is sent with `plexi pane send`.
- `"eager"`: all persisted non-ephemeral agent panes with a `session_id` auto-resume immediately on startup.
- `"off"`: persisted agent panes restore as plain shell terminals without running harness resume commands.

In all modes, mid-turn `Working` panes restore as `Interrupted` with their `tail_preview`, and ephemeral `Completed` squad worker panes are skipped on startup. Set `[agents].standby_scrollback_lines` (default `20`) to control how many scrollback lines a Standby view saves and shows.

## Assistant tool mode

```toml
[permissions]
assistant_mode = "ask"
```

How the Assistant answers Pi's own tool prompts in a context where nobody has chosen a mode in the Assistant pane: `ask` (default), `trust_context` or `full_auto`. The pane's Tool calls control picks a mode per context and wins over this key; the first open in a context offers Trust this context when the default is `ask`. Global config only: a workspace config's value is reported by `config check` and ignored. Secrets, cross-context access and sensitive plugin permissions ask in every mode. The authority rules are in [`assistant-authority-model.md`](assistant-authority-model.md).

## CLI

```toml
[cli]
tips = true
```

Set `tips = false` to hide contextual tips after CLI commands.

## MCP servers

MCP servers live in their own file next to `config.toml` in the active channel
profile: `mcp_servers.toml`. It is user-owned — Plexi reads it and never writes
it — and it is the only source of a server's command line.

```toml
[servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/Users/you/projects"]

[servers.git]
command = "uvx"
args = ["mcp-server-git"]
env = { GIT_AUTHOR_NAME = "plexi" }
cwd = "/Users/you/projects/repo"
```

`command` is required; `args`, `env`, and `cwd` are optional, and an unknown key
is an error rather than a silent no-op. `cwd` defaults to the calling pane's
workspace root. A server child gets `PATH` and `HOME` plus whatever `env`
declares — nothing else from the host environment.

A server runs in its own process group and is killed — including anything an
`npx`/`uvx` launcher spawned — when the pane that opened it closes. A server
that never produces output, or never completes the MCP handshake, is
disconnected after a deadline with a visible error rather than left running.

A plugin never supplies a command: it names a server id and the host resolves the
rest here, so the `mcp.client` capability means "talk to a server you
configured", not "run this command". Servers reach the assistant through the
bridge plugin (`plugins/dev/mcp-bridge`), which re-exposes their tools as ordinary
connector tools. Format and process contract: `src/host/mcp_client.rs`.

## Default config.toml

This is the built-in template Plexi writes when it creates or resets the active channel config.

```toml
# Plexi Configuration — full reference: https://plexiapp.com/docs/config | docs/CONFIG.md
# Edit: plexi config edit  |  Check: plexi config check  |  Reset: plexi config reset

config_version = 1

font_size = 14.0
# ui_scale = 1.0               # host-wide UI scale (0.6-2.0); Cmd+= / Cmd+- / Cmd+Shift+0
# pane_gap = 4                 # inter-pane gap in pixels (0-20)
# pane_corner_radius = 6        # shared pane corner radius in points (0-255)
# pane_title_font_size = 12    # pane title bar font size (6-32)

confirm_quit  = true
confirm_close = false
confirm_context_close = true

# focus_history_depth = 100
osc_pane_title = true

[theme]
preset = "plexi-dusk"
# Presets: catppuccin-mocha, catppuccin-latte, dracula, tokyo-night, tokyo-day, gruvbox-dark, gruvbox-light, nord, solarized-dark, solarized-light, matrix, bios, plexi-night, plexi-dusk, plexi-dawn, plexi-day
# Uncomment to override individual colors:
# accent       = "#89b4fa"
# bg_darkest   = "#11111b"
# terminal_bg  = "#292a44"
# text_primary = "#cdd6f4"
# foreground   = "#e8e6ed"

[effects]
crt           = false
ghost         = true
ghost_opacity = 0.75

[terminal]
# Lowest allowed contrast ratio (1.0-21.0) between text and its cell background.
# Colors a program picks for itself are moved toward black or white until they
# reach it. 1.0 turns it off. 3.0 is the WCAG floor for readable text.
minimum_contrast = 3.0
# Plain `open PATH` in a pane shows PATH in a Plexi pane when Plexi has a view
# for it (text, media, folders); apps, flags, URLs and other files go to macOS
# `open`. false keeps `open` as the plain macOS command in new panes.
open_in_plexi = true

[notifications]
# enabled = true
# focus_mode = false
# sound = "/System/Library/Sounds/Ping.aiff"   # cue played on arrival; unset = silent

[ai]
# client = "personal"          # default AI ledger tag; a run can override it

# [log]
# level = "info"               # error | warn | info | debug — applies live on save, no restart
# retention_days = 30          # dated plexi-YYYY-MM-DD.log archives. The live plexi.log stays.

# [cloud]
# Local use never needs an account. Signing in only links this desktop to
# cloud features. Unset, local ledger rows and assistant conversations are kept.
# The log archives above are still pruned.
# retain_local_history = false

# [keybindings]
# toggle_command_palette = "cmd+p"
# open_config            = "cmd+comma"
# close_context          = "cmd+shift+w"

[agents]
os_notifications = true
# restore_mode = "lazy"        # "lazy" (active context resumes, background enters Standby), "eager", or "off"

[agents.default]
harness = "pi"
provider = "openrouter"
model = "deepseek/deepseek-v4.1-flash"
thinking = "low"               # off | minimal | low | medium | high | xhigh

[cli]
tips = true

[marketplace]
# Hosted plugin catalog + CDN. Defaults point at the official plexiapp.com registry,
# so leave these unset to use it. Override only to point at a private registry.
# registry_url    = "https://plexiapp.com/registry/v1/index.json"
# cdn_url         = "https://plexiapp.com/registry/v1/packages"
# Publisher submission endpoint. Unset = `plexi plugin publish` prepares the package
# locally but does not upload it.
# submit_url      = "https://plexiapp.com/registry/v1/submit"
# Account/auth backend. "plexi" enables plexiapp.com accounts; unset / "none" =
# login fails closed. An account is optional: local use never needs one. A
# session only links this desktop to cloud features.
# account_backend = "plexi"
# Default email pre-filled by `plexi account login`.
# account_email   = "you@example.com"
```
