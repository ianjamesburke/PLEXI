# src — rules that are easy to break

Plexi here is a terminal: contexts hold pages, pages hold split and tabbed panes, and every pane is a terminal.

## Ian's work survives

- `WorkspaceFile::repair` runs before every save. A save must not be refused because the layout is inconsistent; it is put right, with every pane kept.
- A workspace file that cannot be read is never overwritten. `workspace_save_block` holds for the whole session.
- Full Plexi's version 3 workspaces still open. The first save keeps the original file beside the new one.
- Every quit path ends in `app::quit::exit_host`. A failed last save is shown, never skipped.

## Which Plexi a command reaches

- `--socket`, then `--profile <name>`, then the binary's own name (`plexi-alpha`), then `PLEXI_SOCKET`. Only the bare `plexi` reads `PLEXI_SOCKET` and `PLEXI_CHANNEL`.
- `PLEXI_PANE_ID` and `PLEXI_CONTEXT_*` say where the caller is. They fill in defaults and never choose a host; they are not sent to a host other than the caller's own.
- CLI commands do not create or lock a profile. Only a host launch does.
- Use `config::config_dir()`; never spell a profile path.
- Read the environment through `host::env`, and start helpers with `host::env::command`.

## Settings

One file, `config.toml`, read whole. `scripts/default-config.toml` is its template and is compiled in; `config::settings` holds every key with its description. A key this version does not know is reported and left in the file.

## The window

- macOS and Windows stop calling `App::ui` for a hidden window. Requests, terminal output, saves and shutdown belong in `App::logic`.
- Never call egui `request_focus` or `surrender_focus`. Register the widget with `ui::focus`; `app::input_owner` gives focus to the one owner of each frame.
- Keyboard input goes through `app::input_router`. What an overlay consumes must not reach the shell.
- Spacing, type sizes, radii and heights come from `ui::style`; text colors are resolved against the painted background with `ui::foreground::Surface`.
- Frequent keyboard actions have no animation.

## Tests

- `testing::HostHarness` runs the real app with real shells and no window. `ui_tests::PlexiUiHarness` also lays out and paints it.
- Each harness has its own profile. A test that needs a second launch uses `HostHarness::from_profile_dir`.
- Tests marked `requires-pty` and the other ignored tests run with `-- --ignored`.
