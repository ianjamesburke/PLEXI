Stint: 1390 (design), built by 1391, 1392, 1396, the Agents view stint, 1623, 1770
Status: active

# The palette: commands, then files, then agents

Release 0.6 Palette. Rulings: ledger rows 68, 69, 70, 75, and Ian's slice ruling of 2026-11-13. Checked against `alpha` on 2026-11-13.

## The journey

The things you do every day live on shortcuts. The palette is for everything past your shortcuts: Cmd+P opens the command list you know. Two things have no key at all, a file somewhere in this workspace and an agent somewhere in this machine, so Tab reaches them: Tab once for Files, Tab again for Agents.

## What 0.6 ships

| Stop | Shows | Order | Preview |
|---|---|---|---|
| Commands (Cmd+P) | Today's rows: host commands, user commands, contexts, plugins, notes, update ready. Plugin commands from stint 1151 join, labelled with their plugin. Files and agents never appear here. | as today (`score_candidate`, group order) | none |
| Files (Tab) | Files under the active context root, respecting Git ignore rules and the shared search prune list | filename relevance and depth, then match score and usage. Empty query: usage, then newest modified | always: `text` or `image` |
| Agents (Tab again) | Every agent, waiting on you first | waiting on you, then last interaction; a query puts printed-text-only matches last (see Agents) | always: `text` |

Tab past Agents returns to Commands; Shift+Tab goes back. The query is kept across stops. Nothing here is configured: no palette table in `config.toml`, no pins, no per-view settings. The Explorer, the notes picker and Cmd+O are untouched in 0.6.

```
Commands (Cmd+P)                                 Files (Tab)
 rel|                        [>_]  doc  bot       pick|                        >_  [doc]  bot
 Reload configuration          Cmd+Shift+,        src/host/picker.rs     2m | //! Picker reducer
 plexi-release           context, 2 panes         docs/palette-picker.md 1h | Stint: 1390 (design)
 GitHub Tree               plugin: gh-tree        Indexing files...  (rows above came from the cache)
 enter run   tab files   esc close                enter open   tab agents   esc close
Agents (Tab again)
 |                           >_  doc  [bot]
 reviewer  waiting on you  2m | Ship 0.6 today?
 builder   working         5m | cargo test ...
 planner   not running        |
 enter focus   cmd+enter actions   esc close
```

## Prior art: Raycast

| Learning | Source | Applied |
|---|---|---|
| Ranking is learned from picks (frequency and recency, last after match quality), not configured; "Reset Ranking" forgets one item. | [Search Bar](https://manual.raycast.com/search-bar), [Action Panel](https://manual.raycast.com/action-panel) | Files rank by usage after match score; a "Reset ranking" action. |
| Enter runs the first action; one key lists every action for the selected item (Cmd+K there). | [Action Panel API](https://developers.raycast.com/api-reference/user-interface/action-panel), [Keyboard Shortcuts](https://manual.raycast.com/keyboard-shortcuts) | Cmd+Enter lists actions; Cmd+K already moves the selection here. |
| A list's detail area belongs to the list and shows for the selected item. | [List API](https://developers.raycast.com/api-reference/user-interface/list) | Preview is part of the stop, always on; no toggle. |
| Per-item settings are set in place, not in files. | [Command Aliases & Hotkeys](https://manual.raycast.com/command-aliases-and-hotkeys) | No palette config. |
| Ranking history is synced and cannot be turned off. | [Search Bar](https://manual.raycast.com/search-bar) | Usage history is channel-neutral user data. |

## Binding commands to keys

The host command registry supplies stable IDs, search labels, argument
requirements and bindings. Cmd+P and keyboard shortcuts dispatch the same
host action and open the existing form when input is needed. See [keybinding
configuration](CONFIG.md#keybindings) for assignment.

Context, pane and note results open named destinations. User commands retain
workspace scoping and use the existing `[keys]` configuration.

## The component underneath

Built properly once, so the Explorer, Notes and plugins can move onto it later without a rewrite.

The picker is a pure reducer in the `picker` module of `crates/plexi-host-model` with no egui types. `HostModel` holds one `PickerState` per `PickerId` (`Palette` in 0.6; `Pane(pane_id)` and `PluginNode(pane_id, node_id)` are reserved for Later), reached through `HostAction::Picker(id, PickerCommand)` and answered with `HostEffect::Picker(id, PickerEffect)`. Today the palette is `PlexiApp.palette_*` fields mutated inside `draw_command_palette`, and `command_palette_handle_key` is an empty stub. `PickerState`: the stop list and active stop; one `query`; `step` (`Results`, or `Actions` with the row's action list); ranked rows; `selected` as a row key, never an index; a query generation; loading and preview status.

| Commands in | Effects out |
|---|---|
| `Open(stop)`, `Close`, `NextStop`, `PrevStop`, `SetStop` (scope icon click) | `Query { stop, text, generation }` for the source runner |
| `QueryEdited(text)`, sent only by the text field | `LoadPreview(row key)` |
| `Move(delta)`, `Hover(row key)`, `ShowActions`, `Accept(action id)`, `Back` | `Activate { row key, action id }`, `Closed`, `Notice(text)` |
| `Rows { generation, rows, done }`, `Preview { row key, body }`, `SourceFailed` | |

Rules the reducer enforces:
- No key command edits `query`. Arrow, Enter, Tab and Esc never append or pop characters. The field is the default text surface (`register_default_text_surface`). In the `Actions` step the field filters the action list and the results query is kept behind it.
- Selection follows the row key across re-ranks. If the selected row disappears, nothing is selected until the person moves (today's `reconcile_palette_selection` rule).
- `Rows` from an older generation are dropped. Switching stops keeps the query and re-emits `Query`. A `Preview` for a row no longer selected is dropped.
- Actions never run in the reducer. `Activate` is resolved outside the model by the stop's source.

A stop is data defined in code: id, icon, scope name, source ids, ranking preset, whether it carries a preview, placeholder. A source is host code outside the model that answers `Query` with rows. Commands and Agents answer in the same `App::logic` pass. Files answer from a background worker drained in `App::logic`; cached rows show at once. Each answer says how much it covers (`Coverage`): `Partial` shows the stop's progress line, also over an empty cold list, `Capped` says the index stopped at a walk budget, `Complete` shows neither.

A row carries: `key` (`<source id>:<stable id>`, split on the first `:`), title, secondary text, chips, search text, score from `search::score_candidate`, modified time, group, an optional unavailable reason, a preview reference, and actions (id, label, optional chord; the first is Enter). Unavailable rows stay listed, show the reason and refuse Enter. A source may return at most `MAX_SOURCE_ROWS` rows per query; a larger answer is refused with a typed error and a visible notice. Rows, keys, action ids, preset names and preview kind names hold no host paths, egui types or host enums, so 1395 can carry them across WIT unchanged.

`src/ui/picker.rs` has painters that read a `PickerState` and return `PickerCommand`s: `Field` (`TextField` with the scope icons, action list), `Results` (`ListRow`s with group headers, scroll to selection, hover and click) and `Preview`. Keys are translated in the focus owner's `handle_key`, never in a draw function. The palette shell stays `ModalShell::centered` with `FocusKind::CommandPalette`; opening keeps the invoking pane and selection as the command target.

## Files

If indexing fails or the walk panics, the Files stop shows the reason (`Coverage::Failed`) in place of the empty result message. Cached rows remain available. The next query retries the walk.

- One index per context root, kept by the host and refreshed in the background when the palette opens. The host keeps the `MAX_CACHED_ROOTS` most recently used roots; an older one is walked again. A file row's stable id is its canonical absolute path. The Explorer keeps its own `SearchSession` until it moves onto the picker.
- Exact filenames and stems lead. Within the same basename match tier, shallower paths lead, and shorter completions lead among prefixes at the same depth.
- Every `Activate` records usage for the row key. "Reset ranking" removes one row's entry.
- Usage lives in one file, `palette-usage.json` in `shared_dir()` (`~/.plexi`, channel-neutral, as `src/host/AGENTS.md` requires of user data), holding row key, pick count and last pick time; entries unused for `USAGE_FORGET_AFTER` drop out. Only `src/host/picker_sources` reads or writes it, off the UI thread, debounced, by atomic replace. Each save merges its changes into the file under a lock, so two channels running at once keep each other's picks, and a quit saves what is pending.

## Preview

The source sets each row's preview reference: a kind and a target only it understands. The `Preview` painter draws by kind and never guesses from a file name. One classifier decides a file's kind; the Explorer adopts it when it moves (Later). A row with no supported kind shows one dim line: the source's reason, else "No preview".

| Kind | Shown | Limits |
|---|---|---|
| `text` | wrapped monospace, scrollable; Markdown as source text, as the notes picker shows it today | `TEXT_PREVIEW_MAX_BYTES`, then a "truncated" line (`read_text_preview`). A NUL byte means "Binary file". |
| `image` | fitted to the preview half, aspect kept | decoded and downscaled off the UI thread to the longest edge `ensure_image_preview` uses today, made a named constant. Over `PREVIEW_IMAGE_MAX_BYTES`: "Too large to preview". |

- `LoadPreview` goes to the row's source, which reads on a preview worker, never the UI thread. Results drain in `App::logic`; an image texture is uploaded there too. Agent previews are already in memory and need no worker.
- While loading, the half shows the row title and a dim "Loading". Past `PREVIEW_TIMEOUT`: "Preview timed out". A failed read: "Could not read: <error>", logged with the path at `warn`. None of these blocks the results.
- Below `MODAL_WIDTH_MD` the preview half is dropped, as `draw_notes_picker` does today.

Stint 1116 (0.8 Writing Desk, images in the notes picker preview) should load its images through this `image` loader rather than decode on the UI thread.

## Agents

One stop over the roster the Agents pane already builds; no second roster.

| Field | Comes from |
|---|---|
| Rows | `PlexiApp::agent_inputs`: every live agent pane in every context, `context_name` as secondary text. Named definitions with no pane (`AgentRegistry`) show as "not running" through the 1396 resolver. Closed runs in `fleet_history` stay in the Agents pane. |
| Name | `AgentRow.role` (`resolve_agent_label`); search text also holds the pane name, harness and task title. A query also matches a live pane's printed text (scrollback plus screen, capped by `max_scroll_limit`), copied once per pane when the snapshot refreshes so queries never take the terminal lock. A name, harness or task-title match outranks a printed-text-only match; printed-text-only matches rank by matching rows and preview the newest matched lines with a row of context. Standby panes are not searched. |
| State | `DisplayState` with `AgentRow.needs_you`: waiting on you (`Blocked` with `needs_you`), blocked, working, idle, done (`DoneUnseen`), failed (`Failed`, `Stalled`, `ExitedUnreported`), not running. `needs_you` already folds in `PermissionMonitor::open_needs_you`. |
| Latest message and preview | `BlockedOn::label` when waiting, else the newest `AgentEvent`, else `tail` (`capture_palette_preview`: the newest `PALETTE_PREVIEW_ROWS` non-blank rows, so output shows above an inline TUI's input box and status lines). |
| Time | `format_age` of the last interaction (see Missing). |

Actions, listed by Cmd+Enter:
- **Focus** (Enter): focus the pane and `mark_agent_seen`; a not-running row runs the 1396 `agent open` resolver.
- **Answer** (first while waiting on you): opens the Decision Overlay through `open_decision_overlay_for_ask`. The palette never resolves a permission itself.
- **New chat**: stint 1397.
- **Close pane**: the normal close path.

Missing, built by the Agents view stint:
- **Last interaction time.** `fleet_since` is the last agent state change, not the last time the person typed into, focused or answered the agent. Add a per-pane `last_interaction_at` set on those three events and persisted like `fleet_since`; without it a busy agent sorts first.
- **Snapshot.** `agent_inputs` loads `PermissionMonitor` from disk on every call. The source answers from a snapshot refreshed when agent state or the needs-you set changes.
- **Stop.** No typed action stops a turn and keeps the session; Close pane ends it. A harness-aware stop needs its own stint and is not in 0.6.

## Keyboard map

Chords checked in `KeyBindings::default`.

| Key | Results | Action list |
|---|---|---|
| Cmd+P | open on Commands; close | close |
| Tab, Shift+Tab | next stop, previous stop | none |
| Up, Down, Cmd+K, Cmd+J | move selection | move in the list |
| Enter | first action | run the action |
| Cmd+Enter | list the selected row's actions | none |
| Esc | close | back to results, query and selection kept |

`/` and `>` are ordinary characters; no prefix switches a stop. Cmd+Enter is the global `zoom_in` host binding. While the palette owns input, its handler claims that chord before host dispatch.

### Scope switcher

Decision (stint 1623, ruled by Ian): scopes are icons inside the search box at its right end, the same in Cmd+P and Notes. There is no chip row above or below the box. `ui::scope_switcher::ScopeSwitcher` draws them from data, so no picker draws its own scope UI.

- The active icon is lit; the others are quiet. Each is a clickable Tab with its scope name as hover tooltip and accessible name, inside a TabList. The search field stays the only keyboard focus stop.
- Cmd+P: Commands is a terminal prompt (chevron and line), Files is a portrait page with a folded corner, Agents is the robot head `paint_provenance_icon` draws for agent provenance. Notes: All notes is a globe, Current project is a folder.
- Typed text never runs under the icons: `TextField::end_inset` keeps text, hint and caret clear of them at any width and UI scale.
- The footer hint row names where Tab goes next, lowercase, and updates on each switch: `tab files`, `tab agents`, `tab commands` in Cmd+P; `tab current project`, `tab all notes` in Notes. Shift+Tab goes back and has no visible hint. The hint is absent in the Actions step, where Tab does not switch stops.
- Quick Note (stint 2265) puts the same icons on the line that names its destination: a folder for the current context, a globe for Global and a folder library for the other contexts, which share one icon. Tab and Shift+Tab go through every destination.
- A structured input step under ruling 126 reuses the hint row for its own Enter and Tab bindings.

## Deleted

Stint 1391: `PaletteEntry::Agent`, `PaletteAction`, `action_for_palette_entry`, `sort_palette_entries`, `reconcile_palette_selection`, the key block in `draw_command_palette`, `command_palette_handle_key`, and the `palette_query`, `palette_selected`, `palette_selected_key` and `palette_scroll_reset` fields. Stint 1151 replaces the separate `PaletteCommand` enum and `PALETTE_COMMANDS` list with declarations in the [host command registry](../src/host/command_registry.rs).

## Build order

| Stint | Lands | Tests that must pass |
|---|---|---|
| 1396 named agent launch (first) | One `agent open` resolver (focus if running, else resume last chat, else new) shared by CLI and the Agents stop | `named_agent_focuses_when_running`, `named_agent_resumes_last_chat_when_stopped`, `named_agent_starts_new_when_never_run`, `cli_agent_open_matches_palette` |
| 1391 picker core | Reducer, painters, Commands stop on the component, Tab between stops | `tab_cycles_stops_and_shift_tab_goes_back`, `query_survives_stop_switch`, `no_key_command_edits_the_query`, `selection_follows_row_key_and_clears_on_removal`, `stale_generation_rows_are_dropped`, `mouse_and_enter_resolve_the_same_action`, `commands_stop_never_lists_files_or_agents`, `ui_tests::tests::palette::typing_abc_reads_abc`, `ui_tests::tests::palette::commands_stop` |
| 1151 command registry | Every command bindable; plugin commands join Commands with their plugin label | its own done-when, plus `every_palette_command_is_bindable` naming the variants above |
| 1392 files | File index, Files stop, usage ranking, `Preview` painter and worker with `text` and `image` | `file_walk_never_runs_on_the_ui_thread`, `palette_opens_a_file_with_no_explorer_open`, `files_stay_inside_the_active_context_root`, `cached_rows_show_before_the_walk_finishes`, `empty_query_orders_files_by_usage`, `usage_breaks_ties_after_score`, `reset_ranking_forgets_the_row`, `usage_file_is_channel_neutral`, `preview_never_loads_on_the_ui_thread`, `preview_for_a_moved_selection_is_dropped`, `oversized_image_shows_no_preview_with_reason`, `oversized_source_answer_is_refused`, `ui_tests::tests::palette::files_stop_with_preview` |
| Agents view (new; after 1391 and 1396) | Agents stop, `attention` order, `last_interaction_at`, snapshot source, action list, Focus, Answer, Close pane | `agents_waiting_on_you_sort_first`, `agents_sort_by_last_interaction_not_state_change`, `answer_opens_the_decision_overlay_and_never_resolves_in_the_palette`, `cmd_enter_lists_actions_and_keeps_the_query`, `agents_source_does_not_read_disk_per_query`, `ui_tests::tests::palette::agents_stop_with_preview` |
| 1397 agent memory and New chat | "New chat" as an Agents action and a command | `new_chat_archives_the_current_chat`, `archived_chat_reopens_from_history`, `new_chat_preserves_named_agent_memory_files` |

## Later

Each waits on one trigger: Ian's daily use of this slice says the palette is good enough to replace the surface in question.
- **Explorer on the picker** (was stint 1394): docked picker in a right split, typing always filters, chord claim. Stint 1394 deleted the Explorer's slash bar and `intent.rs`; its commands are registry commands.
- **Notes on the picker**: a Notes stop replaces the notes picker modal and Cmd+O lands on it.
- **Plugins** (stint 1395, 0.7 Workbench): a public Picker node and plugin-contributed stops, using the row seam above.
- **Inline fields** (stint 1393): commands that take input collect it under the field. Trigger: the first command that needs typed input, or the Explorer move.

## Fields that check their values

A row's fields (stint 1393) are answered by the row's runner before anything runs (stint 1394). The last field's Enter emits `CheckForm`; the runner answers `FormChecked`. An accepted form activates as before; a refusal stays in the form with its reason under the fields, and an edit clears it. A field marked `completes` sends `CompleteField` on Tab instead of moving to the next field. `OpenForm` opens the palette straight into one row's fields with no query, for a menu entry or key whose command has fields: that row and the target it captured are the only answer, and Esc closes. A view command declares its fields in its offer and gets the values in `View::run_command`; `View::check_command` and `View::complete_command_field` answer the form. Both are answered from `App::logic`, never the draw pass.

## Decisions

Inline fields (stint 1393) are out of 0.6 Palette (lead ruling, 2026-11-13, within Ian's slice ruling). Stint 1151 records argument schemas; commands that take input keep their current entry UI until 1393 lands. No open decisions remain.
