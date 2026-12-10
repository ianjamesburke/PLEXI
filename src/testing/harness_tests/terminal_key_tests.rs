use super::*;

// -- Stint 0505: focused-terminal keyboard ownership --------------------------
//
// After the s3 editor sprint (egui 0.34 upgrade + shared editor core), plain
// Tab stopped reaching terminal panes: egui 0.34's built-in focus traversal
// claimed Tab/arrows/Escape from the focused terminal because the terminal
// widget carried the default `EventFilter` (nothing locked). The reconciler
// restores egui focus at frame end, so the *final* focus state looks correct —
// the only observable difference is whether the keystroke's bytes actually
// reached the PTY writer. These tests assert exactly that via the backend's
// input tap, so they fail on the regression (bytes dropped) and pass once the
// reconciler locks the traversal keys to the focused terminal.

/// Failing-first regression guard for stint 0505: a plain Tab pressed while a
/// terminal pane is focused must reach the PTY as `\x09`. Before the fix the
/// byte is dropped (egui steals Tab for focus traversal); after, it arrives.
#[test]
fn plain_tab_reaches_focused_terminal_pty() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let wid = egui_term::terminal_widget_id(term);
    assert_eq!(
        h.ctx.memory(|m| m.focused()),
        Some(wid),
        "terminal must hold egui focus before the Tab press"
    );

    h.terminal_backend(term).enable_input_tap();
    h.press_key(egui::Key::Tab, egui::Modifiers::NONE);

    let written = h.terminal_backend(term).take_input_tap();
    assert_eq!(
        written, b"\x09",
        "plain Tab must reach the focused terminal's PTY as 0x09, got {written:?}"
    );
}

/// The other keys a TUI depends on must survive the same host consumer chain
/// and reach the PTY unmodified: Escape (`\x1b`, e.g. leaving vim insert mode),
/// Enter (`\r`), Shift+Tab (`\x1b[Z`, which already worked — a guard against
/// regressing the backward-traversal case), and a bare arrow (`\x1b[A`).
#[test]
fn traversal_and_control_keys_reach_focused_terminal_pty() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();

    let cases: &[(egui::Key, egui::Modifiers, &[u8])] = &[
        (egui::Key::Escape, egui::Modifiers::NONE, b"\x1b"),
        (egui::Key::Enter, egui::Modifiers::NONE, b"\r"),
        (egui::Key::Tab, egui::Modifiers::SHIFT, b"\x1b[Z"),
        (egui::Key::ArrowUp, egui::Modifiers::NONE, b"\x1b[A"),
    ];
    for (key, modifiers, expected) in cases {
        h.terminal_backend(term).enable_input_tap();
        h.press_key(*key, *modifiers);
        let written = h.terminal_backend(term).take_input_tap();
        assert_eq!(
            written, *expected,
            "{key:?} (mods={modifiers:?}) must reach the PTY as {expected:?}, got {written:?}"
        );
    }
}

// -- Stint 1096: `plexi pane key` terminal key contract -----------------------
//
// `HostRequest::KeyPane` against a terminal pane must write exactly the bytes
// the named key or chord encodes, or reject it with an error and write
// nothing. Before the fix an unknown name such as `alt+m` was typed into the
// PTY as the literal text `alt+m` and the reply said `ok`.

/// Send `key` to terminal `term` through the production `KeyPane` dispatch and
/// return the JSON reply plus every byte handed to the PTY writer.
fn key_pane_terminal_bytes(
    h: &mut HostHarness,
    term: PaneId,
    key: &str,
) -> (serde_json::Value, Vec<u8>) {
    h.terminal_backend(term).enable_input_tap();
    let response = crate::testing::reply::expect("terminal-key");
    h.app.handle_pane_ipc_request(
        crate::broker::caller::RequestOrigin::HostSystem,
        HostRequest::KeyPane {
            pane_id: term,
            key: key.to_string(),
            response_file: Some(response.clone()),
        },
    );
    let written = h.terminal_backend(term).take_input_tap();
    (crate::testing::reply::json(&response), written)
}

/// The incident chord: `alt+m` must reach the PTY as the legacy meta encoding
/// (ESC then `m`, the same bytes a physical Alt+M writes through
/// `egui_term`'s Alt bindings), never as the five characters `alt+m`.
#[test]
fn key_pane_alt_chord_reaches_terminal_as_meta_escape() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();

    for (key, expected) in [
        ("alt+m", b"\x1bm".as_slice()),
        ("ALT+M", b"\x1bM".as_slice()),
        ("alt+.", b"\x1b.".as_slice()),
        ("alt+backspace", b"\x1b\x7f".as_slice()),
        ("ctrl+alt+c", b"\x1b\x03".as_slice()),
    ] {
        let (response, written) = key_pane_terminal_bytes(&mut h, term, key);
        assert_eq!(
            response["ok"], true,
            "{key:?} must be accepted, got {response}"
        );
        assert_eq!(
            written, expected,
            "{key:?} must reach the PTY as {expected:?}, got {written:?}"
        );
    }
}

/// Unknown names and malformed chords fail with an error reply and write
/// zero bytes, so whatever the user already typed on the line is untouched.
#[test]
fn key_pane_rejects_unsupported_terminal_chords_without_writing() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();

    for key in [
        "notakey", "ctrl+cc", "ctrl+", "ctrl+c+d", "ctrl+1", "hyper+a", "cmd+c", "alt+up",
        "shift+a", "",
    ] {
        let (response, written) = key_pane_terminal_bytes(&mut h, term, key);
        assert!(
            response.get("ok").is_none(),
            "{key:?} must not report ok, got {response}"
        );
        let error = response["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("nothing was sent"),
            "{key:?} must explain the rejection, got {response}"
        );
        assert!(
            written.is_empty(),
            "{key:?} must write zero bytes to the PTY, got {written:?}"
        );
    }
}

/// Guard: the vocabulary that already worked keeps its exact bytes.
#[test]
fn key_pane_terminal_named_keys_and_characters_keep_their_bytes() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();

    for (key, expected) in [
        ("enter", b"\r".as_slice()),
        ("escape", b"\x1b".as_slice()),
        ("esc", b"\x1b".as_slice()),
        ("tab", b"\t".as_slice()),
        ("space", b" ".as_slice()),
        ("backspace", b"\x7f".as_slice()),
        ("up", b"\x1b[A".as_slice()),
        ("down", b"\x1b[B".as_slice()),
        ("right", b"\x1b[C".as_slice()),
        ("ArrowLeft", b"\x1b[D".as_slice()),
        ("ctrl+c", b"\x03".as_slice()),
        ("ctrl+d", b"\x04".as_slice()),
        ("ctrl+[", b"\x1b".as_slice()),
        ("h", b"h".as_slice()),
        ("H", b"H".as_slice()),
        ("+", b"+".as_slice()),
        ("\u{e9}", "\u{e9}".as_bytes()),
    ] {
        let (response, written) = key_pane_terminal_bytes(&mut h, term, key);
        assert_eq!(
            response["ok"], true,
            "{key:?} must be accepted, got {response}"
        );
        assert_eq!(
            written, expected,
            "{key:?} must reach the PTY as {expected:?}, got {written:?}"
        );
    }
}

/// Editor-scoped chords must not hijack a focused terminal. The editor's
/// link-activation (Ctrl+Enter) and find (Cmd+F) live in editor/notes plugin
/// panes; with a terminal focused, no editor renders, so these must leave the
/// terminal as the input owner with egui focus intact — never surrender it to
/// an editor surface or overlay. Guards the broader stint 0505 invariant that
/// key scoping is focus-scoped.
#[test]
fn editor_chords_do_not_hijack_focused_terminal() {
    use crate::app::input_owner::InputOwner;
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    let wid = egui_term::terminal_widget_id(term);

    for (key, modifiers) in [
        (egui::Key::Enter, egui::Modifiers::CTRL),
        (egui::Key::F, egui::Modifiers::COMMAND),
    ] {
        h.press_key(key, modifiers);
        let ctx = h.ctx.clone();
        assert_eq!(
            h.app.input_owner(&ctx),
            InputOwner::Pane(term),
            "{key:?}+{modifiers:?} must leave the terminal as input owner"
        );
        assert_eq!(
            h.ctx.memory(|m| m.focused()),
            Some(wid),
            "{key:?}+{modifiers:?} must not steal egui focus from the terminal"
        );
    }
}
