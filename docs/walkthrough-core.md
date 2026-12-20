Stint: 1401
Status: active

# Workbench walkthrough on an installed build

Run the [v1 story](../NORTH_STAR.md#v1-scope-freeze) first. The numbered Workbench steps below also serve the earlier 0.7 milestone. Its named-agent checks require a separate run with an experiment enabled.

## Before you start

- An installed alpha, in a profile that has never run Plexi: a fresh macOS account, or no `~/.plexi-alpha`. Alpha publishes nothing: on a checkout of the audited revision of `alpha`, run `just install` (`scripts/RELEASE_CHANNELS.md`), then open a new Plexi pane. Run the CLI as `plexi-alpha`, never bare `plexi`. An agent's dry run uses a PR build instead: `just pr-install <N>` and `plexi-pr-<N>`, with that channel name in every command below.
- Start with default Plexi settings and the advertised CLI agents installed and signed in. Record the installed build, source revision, running host, agent versions and `plexi-alpha experiments list` in stint 1401. Use a disposable project with a nested folder and a second project for switching contexts.
- A workspace folder with a `README.md` in it. The terminal's working directory is that folder, and it is the context root: in that terminal press Cmd+Shift+I once. A fresh profile roots the Default context at your home folder; the Explorer refuses to open files outside the root ("The selected file is outside this context") and the palette's Files stop indexes the whole home folder.
- Every key press is yours. The host ignores synthetic input on consent and destructive prompts. Open the request, then use a fresh keypress or click. Holding the opening key leaves the request pending.

Record each step as pass, fail or blocked, with what you saw. A step passes only if every expected result happens. Capture any experiment, setup step or workaround needed to proceed. Requiring one outside the stated prerequisites fails the default run.

## V1 on default settings

An independent tester on a clean profile and Ian in daily use run this on the same installed candidate. Keep the original project open through the restart. Record the first point where you lose your place, even if you can recover.

1. **Tile two agents and a shell.** Use Cmd+\\ to split right and Cmd+Shift+\\ to split down. Start `claude` and `codex` in separate terminals in the project. Use Cmd+H/J/K/L to move left/down/up/right. Give each conversation a different marker and a distinct instruction for how to reply. Confirm each follows its own instruction.
2. **Finish typing.** Ask Claude Code to use `AskUserQuestion` with two choices while Codex waits. Type half of `echo still-here` in the shell before the request arrives and finish it afterward. The whole line must reach the shell once.
3. **Answer once.** Use Cmd+I to find the project and requester. Open the question, dismiss with Esc, find it again and answer. Verify Claude resumes with that answer, Codex receives nothing and you can continue editing where you left off. A missing question or missing answer controls fail this step. Record whether hooks were already installed or required setup. Test the reverse direction separately if available and record what the Codex integration actually offers.
4. **Work on files.** Run Workbench steps 3–6 below. Repeat the question and answer while typing in the editor. Check focus, caret and text. Save a distinctive edit and verify it from the shell. Close the file. While you type in the shell, have an agent run `plexi-alpha open README.md --no-focus`. The file opens and the rest of your typing stays in the shell. Switch to the second project and back. Check the shell, conversations and file are still in reach.
5. **Build one local tool.** Ask an agent to use the [public SDK](../sdk/python/AUTHORING.md) to make a panel listing this project's test commands. From the project run `plexi-alpha plugin init testpanel`. Use the directory printed by that command for both `plexi-alpha plugin check "<directory>"` and `plexi-alpha view open "<directory>"`. Review the folder trust request for your test project before proceeding. Include a button that requests a workspace write to an absent scratch file using `fs.write`. Trigger it and check that the prompt identifies the operation separately from agent questions. Close the requesting pane while it waits. Verify the stale request cannot approve anything and the file is still absent.
6. **Reopen and deny.** Reopen the panel and request the write again. Open the request from Attention, check the plugin name and workspace, then change the duration. Press Esc and verify the request stays pending. Reopen it, check that Once is selected and press X immediately to deny. Retry without granting access and check from the shell that the file is absent. Change a visible label, check again, close and reopen the panel in the same project. Verify the new label and repeat the denial check.
7. **Quit and return.** Run the unsaved edit and layout checks in Workbench step 12. Verify the saved text on disk. Ask both restored agents for their earlier markers without supplying them again. Check history, reply instructions and any configured persona. Record the actual resume result for each. A silent fresh chat fails. If a session is unavailable, check for an explanation and an explicit choice to start fresh, and record the missing successful resume.

## Named-agent setup for 0.7 only

Use a separate profile after the default run. Enable `agent_mesh` with `plexi-alpha experiments enable agent_mesh` and approve the request in Plexi. Create `walker` with `plexi-alpha agent create walker --cli claude --persona "You are a test agent."` and `pip` with `plexi-alpha agent create pip --cli pi --persona "Always end each reply with the word pip."`. Record the physical palette launches and named Pi restart in stints 1798 and 1891 respectively.

## 0.7 Workbench gate: steps 1 to 6 and 12

The numbers skip 10: Check spelling left the journey on 2026-11-29.

| # | Do | Expect |
|---|---|---|
| 1 | Cmd+P. Tab, Tab (chip reads Agents). Type `walker`. Enter. | The row shows `walker`, "not running". Enter opens a new chat beside the terminal. Close that pane, repeat: the last chat resumes. Repeat with the pane open: focus jumps to it. Repeat with an editor focused before Cmd+P: the agent pane has no banner about refused permissions. |
| 2 | In the agent pane, ask: "Ask me a question with two choices, then wait for my answer." Click the terminal pane. When the agent has asked, press Cmd+I. | Repeat for each harness you have. Nothing took focus when the question arrived. The queue lists the question. Enter on it opens the answer card. Press 1 or 2 (or move with J, K or the arrows, then Enter). The agent continues with your choice. Esc closes the card and leaves the question queued. |
| 3 | Focus the terminal. Cmd+E. Click the terminal, Cmd+E again. Type `rea`. Press Cmd+Shift+. . | Explorer opens as a split to the right of the terminal, in the terminal's folder, and the terminal stays in view. The second Cmd+E focuses the same Explorer; no second one opens. The field reads `rea` and the list shows only matching names, letters in order, with no key needed first. Cmd+Shift+. toggles hidden files. Close Explorer with Cmd+W, focus a terminal in another folder, Cmd+E: the hidden-files choice is the same. |
| 4 | Return to the original terminal, reopen Explorer and filter for `rea`. Select `README.md` and press Enter. Click the Explorer, press Esc twice. | The file opens in the editor to the right of the Explorer, the text shows, and the Explorer stays open on the same folder. The first Esc clears `rea`. The second goes up one folder, unless the Explorer is already at the context root, where it does nothing. The Explorer stays open after each. |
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

## Pass

Each gate step must pass for a tester on a clean profile and again for Ian. Record new failures in the stint for the affected area.

## Plugin steps: 7, 8, 9 and 11

These are additional plugin-release observations (ledger row 176). The v1 local tool check above is required independently of these steps.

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
