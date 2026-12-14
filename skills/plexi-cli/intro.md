# Plexi CLI

Start with `plexi --help`, then `plexi <command> --help` for arguments and
flags. When the target channel is known, use its `plexi-<channel>` shim for
every command (`plexi-alpha` reads `~/.plexi-alpha/` and `<repo>/.plexi-alpha/`;
`plexi-beta` reads `~/.plexi-beta/` and `<repo>/.plexi-beta/`; stable `plexi`
reads `~/.plexi/` and `<repo>/.plexi/`). Bare `plexi` inherits the calling
pane's routing and may target a different host. Run host commands from a Plexi
pane so the host supplies its context and connection. Use the CLI or plugin SDK
for state.

If the selected profile directory is a symlink, Plexi refuses to run commands
that initialize the profile. Replace the link with a real directory and retry.

This binary carries the skill. Install it for your agent:

```bash
plexi skill install --agent claude
plexi skill install --agent codex
plexi skill install --agent pi
```

## Use a configured MCP server

For a configured MCP server, `plexi view open --mcp <server-id>` opens its tools,
resources and prompts when the MCP client experiment is enabled. Supply the
configured id, such as `filesystem`. Approve connection and endpoint requests
in Needs You, then retry in the pane. Use j/k, Enter, Tab and Esc to operate the
generated lists and forms; Copy copies the displayed result.

<!-- experiment: assistant, voice_speak -->
## Spoken Assistant replies

For a spoken prompt from a desktop terminal, use
`plexi assistant send --desktop --voice --text "$transcript"`. The host reads
the final answer aloud. If the reply says `waiting_for_permission`, read the
result with `plexi assistant send --status-for "$turn_id"`. A poll never
submits or speaks a second time. Use `plexi host stop-speaking` to silence
the host. Agent panes cannot request or stop speech.
<!-- /experiment -->

## Coordinate workers

<!-- experiment: agent_mesh -->
Reuse an existing registry role when it fits. Inspect its settings before
spawning. Spawn returns a pane id immediately; collect its result separately.

```bash
plexi agent list
plexi agent show <slug>
plexi agent start <slug>
plexi agent create <slug> --cli pi --persona "<markdown>" --result-schema '<json>' --ephemeral
plexi agent spawn <slug> --task "<brief>" --subcontext "<name>"
plexi pane result wait <pane_id> --timeout 300
```

Keep each wait below your tool harness call limit. Exit 0 prints the result;
exit 2 means the slice expired, so report progress and repeat the same wait.
Inspect errors on exit 1. A timeout does not call for a replacement worker.

`settings.toml` `[permissions]` posture (`default_posture`, `allow`, `ask`, `deny`) is snapshotted onto each spawned worker pane (intersected with its parent's posture) and enforced by the host permission monitor on Plexi CLI and host-brokered capabilities (`secret.get`, `secret.list`, `pane.send`, `plugin call`). Harness-native tools (such as `pi` `bash`/`read`/`write`/`edit`, `claude -p` with no permission mode, `codex` workspace-write and network, and `agy`) execute inside the harness process and are outside Plexi's permission gate.

<!-- /experiment -->

For an interactive agent without a registry role, use the host-confirmed
launch and submit sequence:

```bash
ID=$(plexi pane new --agent [<entry>] -n "<name>" --no-focus)
plexi pane send "$ID" "<brief>" --submit
```

The first command waits until the agent is idle; the second confirms the
prompt left its input line. Avoid sleeps, capture polling, and manual Enter.
`pane state` reports both claimed and observed state; an idle agent has not
necessarily completed its task. Use `--stale-after` to detect a stale claim.
A non-null `inactive_claim` means the `status` slot is not backed by a working
agent (the turn ended, the agent is waiting, or the process exited): treat a
slot that still says working as inconsistent, never as progress, and never as
completion. Completion is `plexi pane result wait <id>`.

<!-- experiment: agent_mesh -->
Print-mode workers ask their parent, wait for a mailbox reply in bounded
slices, and finish with a validated result:

```bash
plexi agent ask "<question>"
plexi pane message recv --timeout 300
plexi pane message send <worker-pane> "<answer>"
plexi agent done --result '<json>' --summary "<text>"
```

Mailbox receive exits 0 with a JSON array, 2 on timeout, and 1 on error.
The parent sends the reply. Role-scoped `agent call` and `agent handoff` use
`can_call` and `can_handoff` allowlists. Handoff completes and closes the
caller only after a compatible successor launches. Tool children attach to
the parent's child strip; Cmd+Down opens that view and Cmd+Escape returns.

## Run a stored team

`agent team run <name>` looks for a team in the nearest workspace, then the
active channel profile, then built-ins. A global or built-in team can run from
any directory; its default `RESULT.md` is written under the active profile's
`sessions/teams/` directory. Pass a relative `--out` to place the report under
the current directory instead.

```bash
plexi agent team show consult-experts
plexi agent team run consult-experts --question "Which option is safest?"
```

<!-- /experiment -->

## Inspect plugins and request human decisions

Discover live tools and their schemas before calling them. A mutating call
may return `permission_required` and a `pending_request_id`; show it to the
person and wait for the desktop decision. Agents cannot approve their own
requests. Creative answers settle questions but never grant permissions.
After an answer, re-read resource state before retrying a mutation.

```bash
plexi plugin tools --json
plexi plugin call <plugin_id> <tool> --input '<json object>' --json
plexi needs-you list --json
plexi needs-you show <id>
plexi needs-you reconcile
```

If `pane send` returns `approval_wait_timeout`, the send did not run. Use
`plexi needs-you reconcile --id <operation-id>` to inspect the decision.
After approval, retry the same text and target with `--operation-id
<operation-id>`. A one-time approval applies only to that operation and its
exact text. If the outcome is unknown, check the target before taking further
action; an automatic retry could repeat an effect.

Explicit `--operation-id` requires a brokered agent caller. Human or
unidentified callers receive an error before any text is sent; ordinary sends
without the flag remain available. A completed operation reported as a
duplicate does not send text again.

Completed continuations must not repeat their mutation. For plugin-to-plugin data,
use event streams or typed binary pipes. `pane send` is for driving a terminal
a person is watching.

`pane key` sends one key, never text. Terminal panes accept a single
character, the named keys, `ctrl+<key>`, `shift+tab` and `alt+<key>`; view
panes add their own chords. `plexi pane key --help` lists the exact set. Any
other name or chord exits 1 and sends nothing, so a failed key never types
its own name into the pane. Exit 0 means the host delivered the key, not that
the program in the pane acted on it, so check the pane when it matters. Hosts
built before this rule typed unknown chords such as `alt+m` as literal text;
do not rely on Alt chords against an older host.

## Open files and native surfaces

You run inside a pane, so prefer a Plexi surface over an OS plugin or an external
editor. To open a file for the human: `plexi open <path>` (prints the pane
id; `--json` for the receipt). Never shell out to the OS `open`. In a desktop
pane, plain `open <path>` already routes to `plexi open` when Plexi has a view for it. Built-in pane types open any file:

```bash
plexi view open text-editor <path>     # text, markdown, code (.md gets live preview)
plexi view open image-viewer <path>
plexi view open video-player <path>
plexi view open audio-player <path>
plexi view open file_browser           # no path: browses the pane's directory
```

Built-in pane types do not appear in `plexi plugin list` (that lists installed
plugins only), and `text-editor` with no path opens a fresh scratch note. Read an
open plugin pane with `plexi pane state <id>`; `pane capture` is terminal-only.
`pane state|status|wait|heartbeat` with no id act on the calling pane
(`PLEXI_PANE_ID`); outside a pane they exit 1 and ask for an id.

## Capture and handle notes

Plexi has a built-in notes editor. A note is a Markdown file in the tier of the
current directory (its nearest ancestor holding `.plexi/`, else the global
tier), and the CLI is the sanctioned way to read and retire it. Never read or
delete a note through its backing file path directly.

```bash
plexi note "a thought"            # capture (shorthand for `plexi note add`)
plexi note list                   # print every visible note path, newest first
plexi note show <path>            # print one note's contents
plexi open <path>                 # open one in Plexi's editor (a note is a file)
```

To handle a person's notes: run `plexi note list`, then `plexi note show` each
path and act on what it says. After a note has been addressed, tell the person
it can likely be deleted and run `plexi note rm <path>` only on their yes —
`rm` is irreversible. `show` and `rm` refuse any path outside a notes tier
visible from the current directory, so pass exactly the paths `list` printed.

To open a note in a pane, run `plexi open` on the path that `plexi note list`
or `plexi note "text"` prints. A file outside a notes tier is not a note, so
never write one by hand to stand in for it.

## Inspect the host and manage capacity

Use `host status --json` to check readiness after a startup timeout before
retrying. Capture rendered pixels with `host screenshot`; use `pane state`
for semantics. Use `pane layout` for the active strip's membership, widths,
bounds, geometry generation, and input owner without pane content. Updates
preserve the channel; restart after rollback to run
the restored package.

Use `pane status <id>` for an agent's reported state and supporting terminal
evidence. A tool-like output line can suggest work only after the pane has an
identified agent. General OSC program status remains available in
`program_status` and is labeled with its source. Use `pane state` to inspect
process liveness separately from agent state.

```bash
plexi host start --ephemeral --timeout-secs 15
plexi host status --json
plexi host screenshot --output <path>
plexi pane state <id> --stale-after 60
plexi lease acquire lanes --max 3 --pid $$
plexi lease release lanes --pid $$
```

A lease acquire exits 2 with `status: paused` when admission must wait; do
not spawn work until it succeeds. Exit 1 is an error. Leases belong to the
holder process and are reclaimed when it exits. Use one host for all lanes
sharing a capacity limit.

## Draft a workflow from a session

The host captures CLI argv with caller pane, agent session, timestamps and the
CLI exit code. [Logging for plugin developers](https://plexiapp.com/docs/plugins/#logging)
describes content and secret redaction and the content-capture opt-in. Ordinary
grants such as `agents.ping=allow` remain readable. Interrupted calls, including
a host shutdown, retain an unknown exit status. This diagnostic trace is not an
authorization log.

```bash
plexi debug session show --cli
plexi debug session show --cli --pane <id> --utc
plexi debug session show --cli --pane <id> --json
plexi skill draft --from-session latest --pane <id>
plexi skill draft --from-session latest --as command --out <path>
```

Session text uses shell-quoted commands with the executable basename, clips long
arguments, and shows local timestamps with a zone and a date for older rows.
The header identifies the resolved session and its full recorded time range.
Use `--utc` for UTC timestamps or `--json` for complete recorded argv.

Drafts default to the calling pane (`PLEXI_PANE_ID`). Use `--pane` to target a
different pane or `--all-panes` to include the whole session; outside a pane,
omitting both includes all panes. Agent bookkeeping and pane polling are omitted
unless `--include-internal` is set. Consecutive identical calls collapse with a
repeat note. Failed and incomplete calls are omitted unless `--include-failed`
is set, which keeps them as review comments. Redacted calls always stay comments.

Drafts print to stdout unless `--out` names a new file. They never install a skill
or edit `<repo>/.plexi-<channel>/commands.toml` / `~/.plexi-<channel>/commands.toml`
(stable: `<repo>/.plexi/commands.toml` / `~/.plexi/commands.toml`). Review pane ids
and paths, replace redacted values through the secret workflow, and choose a
task-specific name for suggested `--subcontext` arguments. Session inspection and
drafting do not add calls to the trace they are reading.

The command map below comes from this binary's CLI and experiment ownership.
Use each command's `--help` for its full argument contract. Installed skills
omit entries for experiments that are off.

## Inspect secret names and restart

`plexi secret list --json` returns `entries` and `skipped`. An out-of-scope cwd
still returns user-scope names. Use `--global`, change directory into the pane's
context, or select an owned context with `--context <id|name|root>`. An agent
needs a `secret.list` approval to use an explicit context; ask the human to
review the request in Needs you, then retry. Listing never returns values.

For `secret get`, retry once after the human approves the pending request.
A not-set or Keychain authentication error ends that request: follow the printed
repair guidance instead of repeatedly asking for approval. A changed binary
signature may require authorizing Plexi in Keychain Access or re-running
`secret set NAME` with the current channel binary. Keychain authentication may
show a system dialog; it does not always use Touch ID.

`plexi host restart` restores the saved workspace. From a pane of the host being restarted,
`--yes` confirms that the pane will close; a detached coordinator completes the
restart. From another host or terminal, restart waits and prints the new pid and
pane count (`--json` is supported).

### Choose a context folder

Use `plexi context open /path/to/project` to focus the context for that folder,
or create one if needed. The reply identifies the selected context; the calling
pane stays in its original context. An view opened from a pane uses that pane's
owning context even while another context is visible.

`plexi context set-root /path/to/project` changes the caller's shared context
root. `plexi plugin state get <plugin> --scope context` then uses the current host root,
even from a shell whose launch-time environment still names the old folder.
Outside a pane, context state uses the nearest `.plexi` ancestor of cwd.
