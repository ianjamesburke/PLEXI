use super::*;

/// Stint 0456: end-to-end typing contract for the declarative `TextInput`,
/// against a REAL process plugin (`plugins/dev/text-input-probe`). Keystrokes
/// with no field focused route to the plugin's raw `KeyEvent` path; after a
/// node-targeted click focuses the field, the dispatch gate
/// (`focused_pane_text_surface`) keeps keystrokes with the host TextEdit —
/// the guest's `keys:` counter must stay frozen — while `on_change`
/// round-trips the draft and Enter fires `on_submit` without dropping
/// focus.
#[test]
fn focused_text_input_receives_typing_and_enter_submits() {
    let mut h = HostHarness::new();

    let pane_id = h.launch_dev_view("text-input-probe");
    h.focus_pane(pane_id);
    h.run_frames(2);

    // Baseline: no field focused — a keystroke routes to the plugin's raw
    // KeyEvent path and bumps the guest's counter.
    frame_with_events(&mut h, vec![pressed_key(egui::Key::X)]);
    wait_for_text_label(&mut h, pane_id, "keys:", "keys:1");

    // Focus the TextInput by its ref, exactly as `plexi pane click --node`
    // would. The claim routes through the focus reconciler at frame end.
    let input_node_id = h.app.windows[h.app.active_window]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .map(|pane| pane.semantic_state())
        .and_then(|state| {
            state
                .nodes
                .iter()
                .find(|n| n.role == "text_input")
                .and_then(|n| n.r#ref.clone())
        })
        .expect("semantic tree exposes the TextInput node ref");
    h.inject_node_click(pane_id, &input_node_id, None);
    h.run_frames(2);

    // Typing now lands in the host TextEdit: the draft round-trips through
    // on_change while the guest's raw-key counter stays frozen.
    frame_with_events(
        &mut h,
        vec![
            pressed_key(egui::Key::H),
            egui::Event::Text("h".to_string()),
        ],
    );
    wait_for_text_label(&mut h, pane_id, "draft:", "draft:h");
    assert_eq!(
        text_label_with_prefix(&h, pane_id, "keys:").as_deref(),
        Some("keys:1"),
        "keystrokes into the focused TextInput must not reach the plugin's KeyEvent path"
    );

    // Enter fires on_submit (the probe records the draft and clears it).
    frame_with_events(&mut h, vec![pressed_key(egui::Key::Enter)]);
    wait_for_text_label(&mut h, pane_id, "submitted:", "submitted:h");
    wait_for_text_label(&mut h, pane_id, "draft:", "draft:");

    // Focus survives the submit: more typing lands without another click.
    frame_with_events(
        &mut h,
        vec![
            pressed_key(egui::Key::I),
            egui::Event::Text("i".to_string()),
        ],
    );
    wait_for_text_label(&mut h, pane_id, "draft:", "draft:i");
    assert_eq!(
        text_label_with_prefix(&h, pane_id, "keys:").as_deref(),
        Some("keys:1"),
        "post-submit typing must stay with the still-focused TextInput"
    );

    // Escape leaves the field without closing the plugin (the ViewActive
    // CloseView binding must not fire); the next keystroke routes to the
    // plugin's raw KeyEvent path again.
    let panes_before = h.pane_count();
    frame_with_events(&mut h, vec![pressed_key(egui::Key::Escape)]);
    h.run_frames(2);
    assert_eq!(
        h.pane_count(),
        panes_before,
        "Escape in a focused TextInput must not close the view pane"
    );
    frame_with_events(&mut h, vec![pressed_key(egui::Key::Z)]);
    wait_for_text_label(&mut h, pane_id, "keys:", "keys:3");
}

/// Stint 0720: typing faster than the guest's render round trip must not lose
/// characters. The plugin path re-renders the last *committed* guest tree every
/// host frame, and a real subprocess can never echo a keystroke in the same
/// frame it was typed — so between the keystroke and the echo there are frames
/// whose tree still carries the stale value. Those frames must leave the local
/// draft alone. `focused_text_input_receives_typing_and_enter_submits` types one
/// character and then waits, so it never enters that window; this drives two
/// keystrokes on consecutive frames, then a keystroke on the frame right after
/// Enter, where the guest has cleared the draft but its committed tree has not
/// caught up.
#[test]
fn text_input_keeps_the_draft_while_the_guest_echo_is_in_flight() {
    let mut h = HostHarness::new();

    let pane_id = h.launch_dev_view("text-input-probe");
    h.focus_pane(pane_id);
    h.run_frames(2);

    let input_node_id = h.app.windows[h.app.active_window]
        .panes
        .get(&pane_id)
        .and_then(Pane::as_view)
        .map(|pane| pane.semantic_state())
        .and_then(|state| {
            state
                .nodes
                .iter()
                .find(|n| n.role == "text_input")
                .and_then(|n| n.r#ref.clone())
        })
        .expect("semantic tree exposes the TextInput node ref");
    h.inject_node_click(pane_id, &input_node_id, None);
    h.run_frames(2);

    // Two keystrokes on two consecutive host frames, with no wait between —
    // the second lands while the first is still round-tripping to the guest.
    frame_with_events(
        &mut h,
        vec![
            pressed_key(egui::Key::H),
            egui::Event::Text("h".to_string()),
        ],
    );
    frame_with_events(
        &mut h,
        vec![
            pressed_key(egui::Key::I),
            egui::Event::Text("i".to_string()),
        ],
    );
    wait_for_text_label(&mut h, pane_id, "draft:", "draft:hi");

    // Enter submits, then a keystroke on the very next frame — before the
    // guest's cleared-draft tree arrives. The new character must start a fresh
    // draft, never re-extend the submitted text.
    frame_with_events(&mut h, vec![pressed_key(egui::Key::Enter)]);
    frame_with_events(
        &mut h,
        vec![
            pressed_key(egui::Key::Z),
            egui::Event::Text("z".to_string()),
        ],
    );
    wait_for_text_label(&mut h, pane_id, "submitted:", "submitted:hi");
    wait_for_text_label(&mut h, pane_id, "draft:", "draft:z");
}

// -- Declarative TextInput key routing -------------------------------------

/// Escape that releases a real process plugin's focused `FormField` must also
/// reach the guest exactly once, then stay consumed by the host so CloseView
/// cannot reclaim the pane. This drives the full physical-key route:
/// focus -> egui TextInput focus-loss -> router -> Python bridge -> guest
/// update -> host reconciliation.
#[test]
fn escape_leaving_todo_form_field_cancels_form_without_closing_or_reclaiming_pane() {
    let mut h = HostHarness::new();
    let pane_id = h.launch_bundled_view("todo", &[]);

    let plugin_text = |h: &HostHarness| {
        h.app.windows[h.app.active_window]
            .panes
            .get(&pane_id)
            .and_then(Pane::as_view)
            .map(|pane| {
                pane.semantic_state()
                    .nodes
                    .iter()
                    .flat_map(|node| node.label.clone().into_iter().chain(node.value.clone()))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    };
    let wait_for = |h: &mut HostHarness, expected: &str| {
        let start = std::time::Instant::now();
        while !plugin_text(h).contains(expected) {
            assert!(
                start.elapsed()
                    < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
                "todo never rendered {expected:?}:\n{}",
                plugin_text(h)
            );
            h.run_frames(1);
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };

    h.focus_pane(pane_id);
    h.run_frames(2);
    frame_with_events(&mut h, vec![pressed_key(egui::Key::A)]);
    wait_for(&mut h, "What needs doing?");
    h.run_frames(2); // autofocus commits through a real render/reconcile pass.

    frame_with_events(&mut h, vec![egui::Event::Text("draft".to_string())]);
    wait_for(&mut h, "draft");

    // Physical bare Escape: egui has already dropped focus by dispatch time.
    // The dedicated bridge must deliver it to todo, which exits the form;
    // dispatch must consume it before ViewActive can fire CloseView.
    frame_with_events(&mut h, vec![pressed_key(egui::Key::Escape)]);
    let start = std::time::Instant::now();
    while plugin_text(&h).contains("What needs doing?") {
        assert!(
            start.elapsed()
                < crate::testing::load_aware_timeout(std::time::Duration::from_secs(30)),
            "todo form remained open after Escape:\n{}",
            plugin_text(&h)
        );
        h.run_frames(1);
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        h.app.windows[h.app.active_window]
            .panes
            .contains_key(&pane_id),
        "Escape leaving a focused TextInput must not close the pane"
    );
    h.run_frames(3);
    assert!(
        !plugin_text(&h).contains("What needs doing?"),
        "the canceled form must not reclaim focus or reopen on later reconciliation passes"
    );
}

// -- Stint 0729 follow-up: vertical-arrow list nav through a focused TextInput --

/// End-to-end contract for `dispatch_plugin_key_events`'s arrow-forwarding gate,
/// against a REAL process plugin (`plugins/dev/search-nav-probe`) whose `TextInput`
/// is `autofocus=True` — the same shape as `wikipedia.py`'s search box. Before
/// this fix, `text_surface_focused` unconditionally returned early and the
/// plugin's KeyEvent-driven `selected` never advanced; the box holds focus
/// permanently (nothing else in the plugin is focusable), so this was
/// permanently dead code. Confirms ArrowDown/ArrowUp still reach the plugin and
/// move `selected`, while a plain letter keystroke — routed to the host
/// TextEdit exactly as before this fix — updates the `query` draft via
/// `on_change` and leaves `selected`/`keys` untouched.
#[test]
fn arrow_keys_reach_view_through_a_focused_text_input() {
    let mut h = HostHarness::new();

    let pane_id = h.launch_dev_view("search-nav-probe");

    // The TextInput is autofocus — focusing the pane and letting it render is
    // enough to claim the text surface, exactly as wikipedia.py's search box
    // does. No node click needed. Fresh pane state starts at selected:0.
    h.focus_pane(pane_id);
    h.run_frames(2);
    wait_for_text_label(&mut h, pane_id, "selected:", "selected:0");

    // ArrowDown while the box holds focus must still advance `selected` — the
    // regression this test guards against.
    frame_with_events(&mut h, vec![pressed_key(egui::Key::ArrowDown)]);
    wait_for_text_label(&mut h, pane_id, "selected:", "selected:1");
    assert_eq!(
        text_label_with_prefix(&h, pane_id, "keys:").as_deref(),
        Some("keys:1"),
        "ArrowDown must reach the plugin's KeyEvent path exactly once"
    );

    // ArrowUp moves it back down.
    frame_with_events(&mut h, vec![pressed_key(egui::Key::ArrowUp)]);
    wait_for_text_label(&mut h, pane_id, "selected:", "selected:0");

    // A plain letter keystroke must still land in the host TextEdit, not the
    // plugin: `query` round-trips via `on_change` (proof the event arrived at
    // all), while `selected`/`keys` — the plugin-visible tells — stay frozen.
    frame_with_events(
        &mut h,
        vec![
            pressed_key(egui::Key::X),
            egui::Event::Text("x".to_string()),
        ],
    );
    wait_for_text_label(&mut h, pane_id, "query:", "query:x");
    assert_eq!(
        text_label_with_prefix(&h, pane_id, "selected:").as_deref(),
        Some("selected:0"),
        "typing a letter into the focused TextInput must not move the selection"
    );
    assert_eq!(
        text_label_with_prefix(&h, pane_id, "keys:").as_deref(),
        Some("keys:2"),
        "typing a letter into the focused TextInput must not reach the plugin's KeyEvent path"
    );
}
