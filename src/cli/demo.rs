use super::install_hint::InstallPlatform;
use super::notes::{print_step_complete, print_step_header};

const TOTAL_STEPS: u8 = 11;
const CMD: &str = "\u{2318}";

pub fn demo_cli() -> i32 {
    if !demo_supported_on(InstallPlatform::current()) {
        eprintln!("error: `plexi demo` is not supported on this OS until its keymap is set");
        log::info!("demo_cli: refused because this OS has no supported demo keymap");
        return 1;
    }

    let pane_id_str = match std::env::var("PLEXI_PANE_ID") {
        Ok(v) => v,
        Err(_) => {
            eprintln!("error: run `plexi demo` inside a Plexi terminal pane");
            eprintln!("hint: open Plexi, then run this command from a pane");
            return 1;
        }
    };
    let my_pane_id: u64 = match pane_id_str.parse() {
        Ok(n) => n,
        Err(_) => {
            eprintln!("error: PLEXI_PANE_ID is not a valid number: {pane_id_str}");
            return 1;
        }
    };

    log::info!("demo_cli: starting interactive tutorial for pane_id={my_pane_id}");

    let events_path = crate::config::config_dir().join("events.jsonl");
    let start_offset = file_offset(&events_path).unwrap_or(0);

    print_intro();

    step(1, "Split right");
    explain(&["Press Command-D. Plexi splits this pane to the right and focuses the new pane."]);
    key(&format!("{CMD}D"), "split right");
    let mut right_pane_id = 0;
    let after_right_split = match poll_event(&events_path, start_offset, |kind, obj| {
        capture_pane_split(kind, obj, "horizontal", &mut right_pane_id)
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(1);

    step(2, "Split below");
    explain(&[
        "The pane on the right should be focused now.",
        "Press Command-Shift-D to split that pane below.",
    ]);
    key(&format!("{CMD}+Shift+D"), "split below");
    let mut lower_pane_id = 0;
    let after_lower_split = match poll_event(&events_path, after_right_split, |kind, obj| {
        capture_pane_split(kind, obj, "vertical", &mut lower_pane_id)
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(2);

    step(3, "Move with HJKL");
    explain(&[
        "Hold Command and use H J K L to move between panes.",
        "Your hand naturally rests there during normal typing. Arrow keys work too, but HJKL is worth learning if you spend the day in panes.",
        "Move around for a moment. Focus each pane at least twice, then come back to this demo pane and press Enter.",
    ]);
    eprintln!("        left  down   up  right");
    eprintln!("          <-    v     ^     ->");
    eprintln!("          H     J     K     L");
    eprintln!();
    wait_for_enter();
    done(3);
    let after_move = file_offset(&events_path).unwrap_or(after_lower_split);

    step(4, "Close the extra panes");
    explain(&[
        "Close the two panes you created with Command-W.",
        "Do not close this demo pane. Move back here after each close if you need to.",
    ]);
    key(&format!("{CMD}W"), "close the focused extra pane");
    let mut closed_right = false;
    let mut closed_lower = false;
    let after_close = match poll_event(&events_path, after_move, |kind, obj| {
        if kind != "pane_closed" {
            return false;
        }
        let Some(id) = obj.get("pane_id").and_then(|v| v.as_u64()) else {
            return false;
        };
        if id == right_pane_id {
            closed_right = true;
        }
        if id == lower_pane_id {
            closed_lower = true;
        }
        closed_right && closed_lower
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(4);

    step(5, "Open a plugin from the palette");
    explain(&[
        "Split to a fresh terminal, open the command palette, type Balls, and choose the Balls plugin.",
        "The plugin should take over that pane. This demo waits for the Balls plugin to spawn.",
    ]);
    key(&format!("{CMD}D"), "open a new terminal pane");
    key(&format!("{CMD}P"), "open the command palette");
    eprintln!("    Type Balls, choose the Balls plugin, and press Enter.");
    eprintln!();
    let mut balls_pane_id = 0;
    let after_plugin_split = match poll_event(&events_path, after_close, |kind, obj| {
        capture_pane_split(kind, obj, "horizontal", &mut balls_pane_id)
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    let after_balls = match poll_event(&events_path, after_plugin_split, |kind, obj| {
        if !matches_catalog_plugin(kind, obj, "view_opened", "balls") {
            return false;
        }
        // Capture from view_opened so the pane_id is always the pane Balls actually ran in,
        // regardless of which split the user had focused when they opened the palette.
        if let Some(id) = obj.get("pane_id").and_then(|v| v.as_u64()) {
            balls_pane_id = id;
        }
        true
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(5);

    step(6, "Return to the terminal");
    explain(&[
        "Congrats, you can press Escape or Command-W to exit and return back to the regular terminal pane.",
    ]);
    key("Esc", "exit the plugin");
    let after_balls_close = match poll_event(&events_path, after_balls, |kind, obj| {
        matches_catalog_view_on_pane(kind, obj, "view_closed", "balls", balls_pane_id)
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(6);

    step(7, "Rename the right pane");
    explain(&[
        "Rename the pane on the right, the one that just held Balls.",
        "It should already be focused after you leave Balls.",
        "Use the rename shortcut, enter Demo, and confirm it.",
    ]);
    key(&format!("{CMD}R"), "rename the pane to the right");
    let after_plugin_rename = match poll_event(&events_path, after_balls_close, |kind, obj| {
        kind == "pane_renamed"
            && obj
                .get("pane_id")
                .and_then(|v| v.as_u64())
                .is_some_and(|pid| pid == balls_pane_id)
            && obj
                .get("name")
                .and_then(|v| v.as_str())
                .is_some_and(|name| name.trim().eq_ignore_ascii_case("demo"))
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(7);

    step(8, "Open File Browser");
    explain(&[
        "File Browser opens on the current pane.",
        "Use H J K L, or the arrow keys, to move through the file tree and view files.",
    ]);
    key(&format!("{CMD}E"), "open File Browser");
    let after_file = match poll_event(&events_path, after_plugin_rename, |kind, obj| {
        matches_catalog_plugin(kind, obj, "view_opened", "file_browser")
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(8);

    step(9, "Split below File Browser");
    explain(&[
        "Keep File Browser open and add a terminal underneath it.",
        "The new terminal should be focused after the split.",
    ]);
    key(&format!("{CMD}+Shift+D"), "split below");
    let mut _note_terminal_pane_id = 0;
    let after_file_split = match poll_event(&events_path, after_file, |kind, obj| {
        capture_pane_split(kind, obj, "vertical", &mut _note_terminal_pane_id)
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(9);

    step(10, "Write a scratch note");
    explain(&[
        "Scratch notes land in your Plexi notes inbox.",
        "Open one from the terminal under File Browser.",
    ]);
    key(&format!("{CMD}+Shift+Space"), "open a scratch note");
    let mut scratch_note_path = String::new();
    let after_scratch_open = match poll_event(&events_path, after_file_split, |kind, obj| {
        if kind != "scratchpad_opened" {
            return false;
        }
        if let Some(path) = obj.get("path").and_then(|v| v.as_str()) {
            scratch_note_path = path.to_string();
            true
        } else {
            false
        }
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(10);

    step(11, "Open your notes");
    explain(&[
        "Type hello world in the note, then press Escape to return to the terminal.",
        "From there, Command-O opens your notes.",
        "Press Enter in the picker to return to the scratch note you just wrote.",
    ]);
    key(&format!("{CMD}O"), "open your notes");
    let after_notes_picker = match poll_event(&events_path, after_scratch_open, |kind, _obj| {
        kind == "notes_picker_opened"
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    let _after_note_open = match poll_event(&events_path, after_notes_picker, |kind, obj| {
        kind == "note_opened"
            && obj
                .get("path")
                .and_then(|v| v.as_str())
                .is_some_and(|path| path == scratch_note_path)
    }) {
        Ok(offset) => offset,
        Err(e) => return watch_error(&events_path, e),
    };
    done(11);

    eprintln!("  Great work.");
    explain(&[
        "You covered maybe 10% of what Plexi can do.",
        "For a full deep dive, Command-click this link:",
        "Watch this full breakdown [working on the video now lol]",
    ]);
    eprintln!();
    log::info!("demo_cli: tutorial completed for pane_id={my_pane_id}");
    0
}

fn demo_supported_on(platform: InstallPlatform) -> bool {
    platform == InstallPlatform::Macos
}

fn print_intro() {
    eprintln!("\x1b[1;36mPlexi - Quick Tutorial\x1b[0m");
    explain(&[
        "Plexi is a local plugin workspace for terminals, view panes, notes, contexts, notifications, and agent-driven work.",
        "This demo watches Plexi events and advances as you try the core host controls. Keep this terminal visible when you can.",
    ]);
}

fn step(step: u8, title: &str) {
    print_step_header(step, TOTAL_STEPS, title);
    progress(step - 1);
}

fn done(step: u8) {
    print_step_complete(step, TOTAL_STEPS);
}

fn progress(done: u8) {
    let mut dots = String::with_capacity(TOTAL_STEPS as usize);
    for idx in 0..TOTAL_STEPS {
        dots.push(if idx < done { '●' } else { '○' });
    }
    eprintln!("    \x1b[2m{dots} {done}/{TOTAL_STEPS}\x1b[0m");
    eprintln!();
}

fn explain(lines: &[&str]) {
    for line in lines {
        wrapped("    ", line);
    }
    eprintln!();
}

fn key(keys: &str, action: &str) {
    wrapped("    ", &format!("Press [ {keys} ] to {action}."));
    eprintln!();
}

fn wrapped(prefix: &str, text: &str) {
    wrapped_styled(prefix, "", text, "");
}

fn wrapped_styled(prefix: &str, style_start: &str, text: &str, style_end: &str) {
    let width = terminal_width().clamp(46, 72);
    let content_width = width.saturating_sub(visible_len(prefix)).max(24);
    let mut line = String::new();
    for word in text.split_whitespace() {
        let next_len = if line.is_empty() {
            visible_len(word)
        } else {
            visible_len(&line) + 1 + visible_len(word)
        };
        if next_len > content_width && !line.is_empty() {
            eprintln!("{prefix}{style_start}{line}{style_end}");
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        eprintln!("{prefix}{style_start}{line}{style_end}");
    }
}

fn wait_for_enter() {
    use std::io::BufRead;
    let _ = std::io::stdin().lock().lines().next();
}

fn terminal_width() -> usize {
    terminal_width_from_tty().unwrap_or_else(|| {
        crate::host::env::var("COLUMNS")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(72)
    })
}

#[cfg(unix)]
fn terminal_width_from_tty() -> Option<usize> {
    use std::os::fd::AsRawFd;

    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let fd = std::io::stderr().as_raw_fd();
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) };
    if rc == 0 && size.ws_col > 0 {
        Some(size.ws_col as usize)
    } else {
        None
    }
}

#[cfg(not(unix))]
fn terminal_width_from_tty() -> Option<usize> {
    None
}

fn visible_len(text: &str) -> usize {
    let mut len = 0;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for code_ch in chars.by_ref() {
                if code_ch.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            len += 1;
        }
    }
    len
}

fn file_offset(path: &std::path::Path) -> Option<u64> {
    std::fs::metadata(path).map(|m| m.len()).ok()
}

/// `plugin_id` is the catalog id (`balls`, `file_browser`). `type_id` is the
/// runtime (`python-wasm`, `wasm`) or, for builtins, often the same catalog
/// id. A `type_id == "balls"` check never sees a WASM spawn.
fn matches_catalog_plugin(
    kind: &str,
    obj: &serde_json::Value,
    expected_kind: &str,
    plugin_id: &str,
) -> bool {
    kind == expected_kind
        && obj
            .get("plugin_id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id == plugin_id)
}

fn matches_catalog_view_on_pane(
    kind: &str,
    obj: &serde_json::Value,
    expected_kind: &str,
    plugin_id: &str,
    pane_id: u64,
) -> bool {
    matches_catalog_plugin(kind, obj, expected_kind, plugin_id)
        && obj
            .get("pane_id")
            .and_then(|v| v.as_u64())
            .is_some_and(|id| id == pane_id)
}

fn capture_pane_split(kind: &str, obj: &serde_json::Value, direction: &str, out: &mut u64) -> bool {
    if kind != "pane_split" {
        return false;
    }
    if !obj
        .get("direction")
        .and_then(|v| v.as_str())
        .is_some_and(|d| d == direction)
    {
        return false;
    }
    if let Some(id) = obj.get("pane_id").and_then(|v| v.as_u64()) {
        *out = id;
        return true;
    }
    false
}

fn watch_error(path: &std::path::Path, error: std::io::Error) -> i32 {
    eprintln!("error watching {}: {error}", path.display());
    1
}

#[cfg(test)]
mod tests {
    use super::{demo_supported_on, matches_catalog_plugin, matches_catalog_view_on_pane};
    use crate::cli::install_hint::InstallPlatform;

    #[test]
    fn demo_requires_the_macos_keymap() {
        assert!(demo_supported_on(InstallPlatform::Macos));
        assert!(!demo_supported_on(InstallPlatform::Linux));
        assert!(!demo_supported_on(InstallPlatform::Windows));
        assert!(!demo_supported_on(InstallPlatform::Other));
    }

    /// Live Balls spawn from alpha 2026-10-06:
    /// `{"kind":"view_opened","plugin_id":"balls","type_id":"python-wasm","pane_id":178}`.
    /// Matching `type_id == "balls"` never advances the demo.
    #[test]
    fn wasm_lifecycle_events_match_catalog_plugin_id() {
        let spawned = serde_json::json!({
            "kind": "view_opened",
            "plugin_id": "balls",
            "type_id": "python-wasm",
            "pane_id": 178
        });
        assert!(matches_catalog_plugin(
            "view_opened",
            &spawned,
            "view_opened",
            "balls"
        ));
        assert!(
            !matches_catalog_plugin("view_opened", &spawned, "view_opened", "python-wasm"),
            "the runtime kind is not the catalog id"
        );
        assert_ne!(
            spawned.get("type_id").and_then(|v| v.as_str()),
            Some("balls"),
            "type_id is the runtime, so a type_id == balls check misses WASM plugins"
        );

        let closed = serde_json::json!({
            "kind": "view_closed",
            "plugin_id": "balls",
            "type_id": "python-wasm",
            "pane_id": 178
        });
        assert!(matches_catalog_view_on_pane(
            "view_closed",
            &closed,
            "view_closed",
            "balls",
            178
        ));
        assert!(!matches_catalog_view_on_pane(
            "view_closed",
            &closed,
            "view_closed",
            "balls",
            99
        ));
        assert!(!matches_catalog_view_on_pane(
            "view_closed",
            &closed,
            "view_closed",
            "python-wasm",
            178
        ));

        let file_browser = serde_json::json!({
            "kind": "view_opened",
            "plugin_id": "file_browser",
            "type_id": "file_browser",
            "pane_id": 12
        });
        assert!(matches_catalog_plugin(
            "view_opened",
            &file_browser,
            "view_opened",
            "file_browser"
        ));
    }

    /// Stint 1928: step 6 waits for Balls to close. Drive the demo's own flow
    /// (Balls covering a terminal, as the palette opens it) and feed every
    /// event the host logs, serialized as `events.jsonl` holds it, to step 6.
    fn balls_close_advances_step_6(close: egui::Event, modifiers: egui::Modifiers) {
        let mut h = crate::testing::HostHarness::new();
        let term = h.add_focused_terminal();
        let workspace = h.workspace_root();
        // An overlay reuses the covered pane's id, so the helper sees no new pane.
        let opened = crate::testing::open_bundled_view(&mut h.app, "balls", &[], workspace);
        let balls = term;
        assert!(
            h.app.windows[0]
                .panes
                .get(&balls)
                .and_then(|pane| pane.as_view())
                .is_some_and(|view| view.manifest_id == "balls" && view.overlay_replaced.is_some()),
            "Balls must cover terminal {term} as the palette opens it ({opened:?})"
        );
        h.wait_for_first_render(balls);
        crate::host::event_log::test_capture_events();
        h.frame(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            modifiers,
            events: vec![close],
            ..Default::default()
        });
        h.run_frames(3);
        let lines: Vec<serde_json::Value> = crate::host::event_log::test_take_events()
            .iter()
            .map(|event| serde_json::to_value(event).unwrap())
            .collect();
        assert!(
            lines.iter().any(|obj| matches_catalog_view_on_pane(
                obj["kind"].as_str().unwrap_or_default(),
                obj,
                "view_closed",
                "balls",
                balls
            )),
            "step 6 never sees Balls close on pane {balls} (terminal {term}); host logged {lines:?}"
        );
    }

    #[test]
    fn escape_on_balls_advances_step_6() {
        balls_close_advances_step_6(
            egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Modifiers::NONE,
        );
    }

    #[test]
    fn cmd_w_on_balls_advances_step_6() {
        balls_close_advances_step_6(
            egui::Event::Key {
                key: egui::Key::W,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            },
            egui::Modifiers::COMMAND,
        );
    }
}

/// Tails `path` from `offset`, advancing the cursor as lines are consumed.
/// Returns the byte offset immediately after the matched line when the predicate fires.
/// Handles missing files gracefully; only processes complete newline-terminated lines.
fn poll_event<F>(path: &std::path::Path, mut offset: u64, mut predicate: F) -> std::io::Result<u64>
where
    F: FnMut(&str, &serde_json::Value) -> bool,
{
    use std::io::{Read, Seek, SeekFrom};
    loop {
        match std::fs::File::open(path) {
            Ok(mut f) => {
                let file_len = f.seek(SeekFrom::End(0))?;
                if file_len > offset {
                    f.seek(SeekFrom::Start(offset))?;
                    let mut buf = String::new();
                    f.read_to_string(&mut buf)?;
                    let process_len = match buf.rfind('\n') {
                        Some(pos) => pos + 1,
                        None => {
                            std::thread::sleep(std::time::Duration::from_millis(100));
                            continue;
                        }
                    };
                    let complete = &buf[..process_len];
                    let mut byte_pos: u64 = 0;
                    for line in complete.split_inclusive('\n') {
                        let line_bytes = line.len() as u64;
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            if let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) {
                                if let Some(kind) = obj.get("kind").and_then(|v| v.as_str()) {
                                    if predicate(kind, &obj) {
                                        return Ok(offset + byte_pos + line_bytes);
                                    }
                                }
                            }
                        }
                        byte_pos += line_bytes;
                    }
                    offset += process_len as u64;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
