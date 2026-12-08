Stint: 1401
Status: active

# Workbench walkthrough on an installed build

Step numbers follow `.stint/runs/workbench-plan/PLAN.md` section 1 (ledger row 176). Keys come from `KeyBindings::default` in `src/host/keys.rs`, the Explorer's `EXPLORER_KEYS` in `src/file_browser/mod.rs` and the palette's `picker_key` in `src/ui/picker.rs`.

## Before you start

- An installed alpha, in a profile that has never run Plexi: a fresh macOS account, or no `~/.plexi-alpha`. Alpha publishes nothing: on a checkout of the audited revision of `alpha`, run `just install` (`scripts/RELEASE_CHANNELS.md`), then open a new Plexi pane. Run the CLI as `plexi-alpha`, never bare `plexi`. An agent's dry run uses a PR build instead: `just pr-install <N>` and `plexi-pr-<N>`, with that channel name in every command below.
- Agent definitions need the `agent_mesh` experiment: `plexi-alpha experiments enable agent_mesh`. It is read at each use, no restart.
- One defined agent: `plexi-alpha agent create walker --cli claude --persona "You are a test agent."` (any harness you have installed). Use the same name in steps 1, 2 and 12. For the Pi persona check in step 12, also `plexi-alpha agent create pip --cli pi --persona "Always end each reply with the word pip."`.
- A workspace folder with a `README.md` in it. The terminal's working directory is that folder, and it is the context root: in that terminal press Cmd+Shift+I once. A fresh profile roots the Default context at your home folder; the Explorer refuses to open files outside the root ("The selected file is outside this context") and the palette's Files stop indexes the whole home folder.
- Every key press is yours. The host ignores synthetic input on consent and destructive prompts. A press that lands too early on one reads "Wait a moment, then press again."

Record each step as pass, fail or blocked, with what you saw. A step passes only if every expected result happens.

## 0.7 Workbench gate: steps 1 to 6 and 12

The numbers skip 10: Check spelling left the journey on 2026-11-29.

| # | Do | Expect |
|---|---|---|
| 1 | Cmd+P. Tab, Tab (chip reads Agents). Type `walker`. Enter. | The row shows `walker`, "not running". Enter opens a new chat beside the terminal. Close that pane, repeat: the last chat resumes. Repeat with the pane open: focus jumps to it. Repeat with an editor focused before Cmd+P: the agent pane has no banner about refused permissions. |
| 2 | In the agent pane, ask: "Ask me a question with two choices, then wait for my answer." Click the terminal pane. When the agent has asked, press Cmd+I. | Repeat for each harness you have. Nothing took focus when the question arrived. The queue lists the question. Enter on it opens the answer card. Press 1 or 2 (or move with J, K or the arrows, then Enter). The agent continues with your choice. Esc closes the card and leaves the question queued. |
| 3 | Focus the terminal. Cmd+E. Click the terminal, Cmd+E again. Type `rea`. Press Cmd+Shift+. . | Explorer opens as a split to the right of the terminal, in the terminal's folder, and the terminal stays in view. The second Cmd+E focuses the same Explorer; no second one opens. The field reads `rea` and the list shows only matching names, letters in order, with no key needed first. Cmd+Shift+. toggles hidden files. Close Explorer with Cmd+W, focus a terminal in another folder, Cmd+E: the hidden-files choice is the same. |
| 4 | With `rea` still filtering, select `README.md` and press Enter. Click the Explorer, press Esc twice. | The file opens in the editor to the right of the Explorer, the text shows, and the Explorer stays open on the same folder. The first Esc clears `rea`. The second goes up one folder, unless the Explorer is already at the context root, where it does nothing. The Explorer stays open after each. |
| 5 | Close the Explorer. Cmd+P. Tab (chip reads Files). Type `readme`. | The list shows files under the workspace folder with a preview on the right, and no Explorer is open. Enter opens the file in the editor beside the focused pane. Tab again is Agents, a third Tab is Commands, Shift+Tab goes back. The query stays across stops. |
| 6 | In a nested Explorer folder, Cmd+P, New File, type `t.md`, Return. | That file exists and opens beside the Explorer. Cmd+N opens a new window: the host reserves that chord. |
| | Cmd+P, New File, type `cancel.md`, Esc. Then Cmd+P, New File, `t.md`, Return. | Esc creates nothing: no `cancel.md` exists. The existing name reports a collision: the form says `t.md already exists` and stays open, and the file's contents do not change. |
| 12 | Type some text in the editor holding `README.md` and leave it unsaved. Cmd+Q three times (`confirm_quit` is on by default). | A dialog asks about the unsaved text. Choose Save, then Plexi quits. A Scratch Pad saves as you type and asks nothing. |
| | Open Plexi again. | The layout returns: terminal, agent pane and editor where they were. |
| | Cmd+P, Tab, Tab, `walker`, Enter. | The same chat resumes, with its earlier messages, and the agent still follows its persona. Check both the pane that reopened by itself and one reopened from Cmd+P. |
| | Repeat the reopen with `pip`. | The restored Pi pane still ends each reply with "pip" (stint 1891). |
| | Cmd+P, Tab, Tab, `walker`, Cmd+Return, New chat. The CLI form is `plexi-alpha agent new-chat walker`. | The old chat is archived and a new, empty one opens. The memory folder is untouched: ask the agent for something you told it before. |

## Where a step depends on this build

- Step 2: the installed two-choice round trip needs a person. If the queue shows the question but offers no choices, record that.
- Step 6: the journey says Cmd+N. The Explorer's command line is the only file-creation entry until inline palette fields exist (stint 1393).

## Pass

Each gate step must pass for a tester on a clean profile and again for Ian. Record new failures in the stint for the affected area.

## Plugin steps: 7, 8, 9 and 11

These belong to the plugin release (ledger row 176). Run them to record the gap; they do not block the gate.

| # | Do | Expect |
|---|---|---|
| 7 | Cmd+0, type a thought, Enter. Cmd+O. | The note is saved, and the notes picker lists it with a preview. |
| 8 | Cmd+P, type `todo`, Enter. | The to-do list opens as a right split. Shift+Enter opens it below. |
| 9 | Ask an agent to build a word-count plugin with one command. Open its view. Cmd+P, type the command's name. | `plugin init`, `plugin check` and the local install work from the CLI alone. The command row names the plugin and runs. With the view closed the row is absent until stint 1823. |
| 11 | Cmd+P, `Plugins`. Turn the word-count plugin off, then on. | Off: its command leaves the palette. On: it returns. Needs stints 1370 and 1399. |

## New on alpha since 0.6.12

Observations for the release notes. They do not block the gate.

| # | Do | Expect |
|---|---|---|
| A | `plexi-alpha experiments enable assistant`, restart Plexi. Cmd+Ctrl+A. Ask a question. | The Assistant opens in its own pane on Pi and answers. Its model comes from `[agents.default]` (`docs/CONFIG.md`). Needs an OpenRouter key. Without the experiment Cmd+Ctrl+A does nothing visible. |
| B | Focus the terminal. Cmd+Shift+Space. | A Scratch Pad editor opens as a split right of the terminal. |
| C | `plexi-alpha pane new --agent nope`. | Refused, with a paste-ready `[agents.nope]` entry and the entries that exist. |
| D | In a terminal: `plexi-alpha context sub kid`, then `plexi-alpha pane move <id> --into kid`. | The pane leaves this context and shows in the child. |
| E | `pi` in a Plexi terminal. | Pi starts with pi-plexi loaded: its header shows `Plexi Workspace [<channel>]` and the pane list. |

## Release notes draft

Draft from alpha `42f5dd13e` (32 commits after 0.6.12) and the installed run on PR #3570. Finish it from Ian's run.

**0.7 Workbench (draft)**

New
- The Assistant runs on Pi in its own pane, behind the `assistant` experiment. Cmd+Ctrl+A opens it. Its requests go through Plexi, which holds the OpenRouter key and applies your spend caps.
- One `[agents]` table in `config.toml`. Each `[agents.<name>]` entry is a Pi model or a launch command, and `default` is used when no name is given. The Assistant, plugin AI and `pane new --agent <name>` all read it. An unknown name prints a ready-to-paste entry.
- Any Pi started in a Plexi pane loads the Plexi tools.
- Cmd+Shift+Space opens a Scratch Pad as a split beside the focused pane.
- `plexi pane move <pane> --into <context>` moves a pane into a child context.
- `agent_children` experiment: an agent started from a pane opens as that pane's child.

Fixed
- The editor keeps keys typed in the frame it gains focus.
- `agent create` and `agent spawn` use the calling pane's workspace.
- Bundled plugins install with a working Python interpreter.
- Claude agents launched by Plexi run the shared state hooks of the global install.
- A key OpenRouter refuses, and a keychain refusal, now say so instead of reporting a missing key.
- `plexi doctor` checks the OpenRouter key without asking you to approve anything, and its wait is bounded.

Changed, check before you upgrade
- `[models.fast]`, `[models.slow]` and the `[agents]` low/medium/high keys are gone. Plexi refuses them and names the replacement.
- An agent definition with `default_tier` in `settings.toml` is skipped until you replace it with `agent = "<name>"`.
- `plexi note open` is retired. Notes are files: open them with `plexi open`.
- More permission sealing: permission files are bound to the profile, revokes are never given back on reload, and conflicting plugin IDs are refused.

Not in this release yet (roadmap items still planned): Notes as a plugin, the Plugins manager, plugin views in the picker, view placement, the single permission broker, and code identity.
