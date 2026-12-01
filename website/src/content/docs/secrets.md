---
title: Secrets
description: Store API keys per workspace, and control which terminals, agents and plugins can read them.
order: 6
---

Plexi has a built-in secrets store scoped to each workspace. On macOS, secrets
are stored through the system keychain. On Linux, global, workspace, and
folder secrets share the backend described under [Linux storage](#linux-storage).
For plugin access, see [Using Secrets in a Plugin](#using-secrets-in-a-plugin).

## Set a Secret

Open **Secrets** with Cmd+Shift+S or choose **Open Secrets** in the command
palette. The plugin lists global and current-workspace secrets. Folder secrets
appear when the `folder_secrets` experiment is on.

Use `j`/`k` to select, `Enter` to replace a value, `a` to add, and `d` to
delete. Deletion asks for confirmation; press `d` or `y` to confirm, or Esc
to cancel. Values stay masked, and editing starts with an empty replacement
field.

Each row shows its scope, last audited successful read, and current
actor-specific grants for that resource. Older reads without timestamps show
**unknown**. The grant list reports existing decisions; agent and plugin-tool
reads retain their existing permission gates.

Usage timestamps cover successful permission-audited reads for that scope.
Direct clipboard copies of global/workspace secrets and terminal-environment
injection do not add usage timestamps.

When the list is empty, choose the destination scope and **Import .env…**
(`i`). Pick a file containing literal `NAME=value` assignments. The importer
accepts comments, an `export` prefix, and single- or double-quoted values.
Shell expansion and multiline values are unsupported. Import replaces
matching names in the selected scope and leaves the source file unchanged.
The complete file is validated before writing; a storage failure reports
how many entries were saved.

From a terminal:

```sh
plexi secret set MY_API_KEY
```

Plexi prompts once for the value and hides it as you type. To read the value
from an existing environment variable, use `--from-env`.

```sh
plexi secret set MY_API_KEY --from-env
```

A stored secret is not added to terminal environments. To give one to the
terminals you open in this workspace, turn on terminal injection for it in
Secrets (Cmd+Shift+S). Plexi does not inject workspace or folder secrets into
panes it opens for an agent.

Terminal workspace secrets come from the pane's own context. A nested context
with no `workspace.toml` of its own receives nothing from a parent, and starting a
terminal in a folder outside its context does not change that.
If a project folder is moved or its link retargeted while Plexi is closed, its
restored terminals get no workspace secrets until you approve the new location.

To make a secret available across all projects (not just the current workspace):

```sh
plexi secret set MY_API_KEY --global
```

## Get a Secret

```sh
plexi secret get MY_API_KEY
```

Looks up the secret for the current project first, then falls back to the global store.

## Approve a terminal command

When a workspace or global `secret get`, `secret set`, or `secret delete`
needs approval, the command waits for up to two minutes. Open **Needs you** in
the Plexi window and choose **Allow once** to let that one command finish.
Choosing **Deny**, closing the terminal, or letting the request expire ends
the waiting command without reading or changing the secret.

## List Secrets

```sh
plexi secret list
```

The running host lists global and current-workspace secret names, plus
folder entries when `folder_secrets` is enabled. It marks workspace names
injected into human terminals. Use `--global` for global names only.

From a pane whose current directory is outside its context root, the default
list still shows global names. It skips workspace and folder entries and says
which context was skipped and why. JSON includes this in `skipped` metadata.

To inspect a specific live context by name, id, or root:

```sh
plexi secret list --context my-project
```

From a Plexi pane, listing requires a `secret.list` grant. If approval is
needed, approve the request in **Needs you** and rerun the command. From an
outside terminal, the command waits for **Allow once** and receives the
inventory on the same connection. The grant covers names and usage metadata.

`plexi secret list --json` returns the plugin's names-only inventory, including
`scope`, `last_used` (Unix seconds or `null` when unknown), and `grant`
(actor-specific permission descriptions). Add `--global` to restrict it to
global secrets.

## Folder Secrets (Experiment)

Folder secrets are an experiment, off by default in V1. To try them:

```sh
plexi experiments enable folder_secrets
plexi host restart
```

When restarting from a pane on that host, use `plexi host restart --yes`.
Restart closes that pane and restores the saved workspace in a new host
process. You can also stop and start the host from an outside terminal.

Set a secret for a directory (the command prompts for the value):

```sh
plexi secret set MY_API_KEY --folder /path/to/project
plexi secret list
plexi secret rm MY_API_KEY --folder /path/to/project
```

A folder secret applies to that directory and its descendants. Listing from
a subdirectory includes matching ancestor-folder names within the pane's
context boundary. With the experiment off, stored folder secrets stay stored;
the list reports matching entries as hidden and explains how to turn the
experiment on. `--global` excludes folder entries.

Folder-secret grants are not supported in V1. The experimental `secret grant`
and `secret read` commands exist behind the off-by-default `folder_secrets`
gate, but they are not a supported V1 agent/plugin access flow. The experimental
`secret rm` and `secret exec` commands are gated too. Grant/read support is
post-V1.

## Delete a Secret

```sh
plexi secret delete MY_API_KEY
```

To update a secret, run `plexi secret set` again with the new value. The old value is overwritten.

## Using Secrets in a Plugin

Declaring `secrets.get` reserves the capability in the manifest and protocol:

```toml
[plugin.capabilities]
capabilities = ["secrets.get"]
```

The Python SDK does not expose a guest secret-read effect in V1. Declaring the
capability alone does not give a Python plugin a way to read a secret. AI keys
resolve host-side in the broker. Human terminals can receive workspace secrets
through the injection setting described above; agent panes have those values
withheld and must use permission-controlled reads.

## Workspace Scoping

A workspace's secrets are used only in folders you approved. Copying, moving or cloning a project asks once in Needs you; until you allow it, that folder gets no Plexi secrets and cannot change them.

A git worktree of an approved checkout is approved without asking, when git's own records in the approved repository name that folder. The workspace must be at the top of the checkout. A separate clone always asks.

**Approved folders** at the end of Secrets (Cmd+Shift+S) lists every approved folder, worktrees included. Select one and press `d` to remove it. A removed folder gets no Plexi secrets and asks on its next use. Saved values are not deleted, and terminals already open in that folder keep what they have.

To stop a copied project from sharing the original's secrets, give it its own workspace id:

```sh
plexi workspace init --new-id
```

The copy starts with no saved workspace secrets and exports none to terminals. The original keeps its id and its values.

Secrets are scoped by workspace. A secret set inside one project is not handed to terminals of another workspace. Use `--global` to share a secret across all workspaces on the machine.

### Human Pane Authority and Context Boundary

A human-owned terminal pane (a shell opened by the host for you, with no agent role attached and not spawned by an agent) carries your user authority by default, **scoped to that pane's context root**:

- **Context isolation (including nested directories):** Subdirectory contexts are isolated units. A pane in context A has no authority over context B's secrets, agents, or grants, including when context B is nested inside A's directory. Implicit workspace-secret reads and agent operations outside that boundary are refused (`permission_denied`). The explicit names-only `secret list --context` inspection described above is a separate user-authorized operation; it does not widen value access.
- **Agents are narrowed by grants:** Agents created from a human-owned pane receive only the grants explicitly passed with `--grant` (checked as a subset of the human pane's context authority). An agent-spawned pane (including a plain shell created by an agent via `plexi pane new`) never inherits human authority and requires explicit grants.
- **Same-user access on macOS:** Context scoping limits what Plexi hands out through its API and terminal environment. It does not isolate programs run as your macOS user, which keep that user's access to files and other processes.

## Linux storage

Global, workspace, and folder secrets use Secret Service through `secret-tool`
when available, or a labeled AES-256-GCM encrypted-file fallback. The selected
backend is recorded in `folder-secrets-backend.txt` in the channel profile and
reused; a later service outage does not silently select a different backend.

The fallback stores ciphertext in `folder-secrets.enc` in the channel profile.
Its key is `folder-secret.key` under the operating system's local data directory
in `plexi`, outside the profile. This is encrypted file storage, not an OS
keyring or isolation from other processes running as the same user.

`PLEXI_FOLDER_SECRETS_BACKEND=encrypted-file-fallback` forces the fallback for
the process without probing Secret Service or changing the recorded choice.
An unsupported override logs a warning and also uses the fallback without
contacting Secret Service. The override applies to global and workspace
secrets as well as folder secrets; `folder_secrets` controls the folder scope,
not the backend used by global or workspace secrets.

On the first global or workspace store operation in a process, Plexi attempts
to copy a legacy plaintext `secrets.json` into the selected backend. These are
upserts: a legacy account replaces the same account in the destination. Plexi
removes the legacy file only after every write succeeds. A read or write failure
is logged and leaves the source intact; partial destination writes may remain.
A removal failure is logged and also leaves the source. Migration is attempted
once per process, so retrying requires a new process. New secrets use the
selected backend, never the legacy plaintext file.
