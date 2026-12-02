//! Terminals are the stated exception to Ctrl+Enter opening the actions
//! menu (stint 1940): the key goes to the running program as every other key
//! does. In legacy keyboard mode the terminal encodes nothing for Ctrl+Enter
//! (egui_term has no binding for it), so a program sees it only once it asks
//! for kitty's report-all-keys flag.

use super::terminal_page_scroll_tests::terminal_with_fixture;
use crate::testing::HostHarness;

fn tap(h: &mut HostHarness, id: plexi_host_model::model::PaneId) -> String {
    String::from_utf8_lossy(&h.terminal_backend(id).take_input_tap()).into_owned()
}

fn assert_no_menu(h: &HostHarness) {
    assert!(
        h.app.actions_menu.is_none(),
        "a terminal opens no actions menu"
    );
    assert_eq!(h.app.focus_stack.top(), None);
}

/// Legacy mode: no menu, and the terminal writes what it always wrote for
/// Ctrl+Enter, which is nothing.
#[test]
fn ctrl_enter_in_a_terminal_opens_no_menu() {
    let mut h = HostHarness::new();
    let term = h.add_focused_terminal();
    h.terminal_backend(term).enable_input_tap();
    h.press_key(egui::Key::Enter, egui::Modifiers::CTRL);
    h.run_frames(2);
    assert_no_menu(&h);
    assert_eq!(tap(&mut h, term), "");
}

/// A program that asked for every key as an escape code receives Ctrl+Enter.
#[test]
#[ignore = "requires-pty"]
fn ctrl_enter_reaches_a_kitty_report_all_program() {
    let mut h = HostHarness::new();
    let term = terminal_with_fixture(&mut h, "kitty-all");
    assert!(h
        .terminal_backend(term)
        .sync()
        .terminal_mode
        .contains(egui_term::TerminalMode::REPORT_ALL_KEYS_AS_ESC));
    h.terminal_backend(term).enable_input_tap();
    h.press_key(egui::Key::Enter, egui::Modifiers::CTRL);
    h.run_frames(2);
    assert_no_menu(&h);
    assert_eq!(tap(&mut h, term), "\x1b[13;5u");
}
