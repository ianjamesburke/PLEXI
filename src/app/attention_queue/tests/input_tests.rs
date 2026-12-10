use super::*;

#[test]
fn enter_on_notice_opens_decision_overlay_and_records_acknowledged_resolution() {
    let mut h = HostHarness::new();
    let pane_id = h.add_test_pane();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();

    let notice_id = monitor
        .file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::Integrity,
            actor: crate::broker::principal::RecordOwner::Host("app-update".to_string()),
            resource: format!("pane:{pane_id}"),
            summary: "Plexi updated in the background".to_string(),
            expires_at: None,
            run_tag: Some(format!("pane:{pane_id}")),
        })
        .unwrap();

    h.app.toggle_attention_queue_list();
    assert!(h.app.attention_queue.open);
    assert!(h
        .app
        .attention_queue
        .items
        .iter()
        .any(|b| b.id == notice_id && b.category == QueueCategory::Notice));
    h.app.attention_queue.selected_bar_id = Some(notice_id.clone());

    let mut enter_input = PlexiInput::synthetic(
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    let disp = h.app.handle_attention_queue_list_input(&mut enter_input);
    assert!(matches!(disp, KeyDisposition::Consumed));

    // Enter on Notice must open Decision Overlay with acknowledge_options() (Acknowledge starred)
    // and NOT immediately acknowledge the notice in the store.
    let overlay = h
        .app
        .attention_queue
        .decision_overlay
        .as_ref()
        .expect("Enter on Notice must open decision overlay");
    assert_eq!(overlay.ask_id, notice_id);
    assert_eq!(overlay.options, acknowledge_options());
    assert!(overlay.options[0].recommended);
    assert_eq!(overlay.options[0].label, "Acknowledge");
    assert!(
        monitor
            .host_records()
            .open()
            .iter()
            .any(|r| r.id == notice_id),
        "notice must remain open while Decision Overlay is displayed"
    );

    // Picking Acknowledge in the overlay resolves the notice with resolution=acknowledged.
    let mut pick_input = PlexiInput::synthetic(
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    let disp = h.app.handle_decision_overlay_input(&mut pick_input);
    assert!(matches!(disp, KeyDisposition::Consumed));
    assert!(h.app.attention_queue.decision_overlay.is_none());

    let record = monitor
        .host_records()
        .question(&notice_id)
        .expect("resolved notice record");
    assert_eq!(
        record.resolution,
        Some(crate::broker::gate::NeedsYouResolution::Acknowledged)
    );
    assert_eq!(record.resolution.map(|r| r.as_str()), Some("acknowledged"));

    // Verify auto-clear-once-seen still works when opening & closing the list without Enter.
    let auto_notice_id = monitor
        .file_needs_you(NeedsYouFile {
            kind: NeedsYouKind::Integrity,
            actor: crate::broker::principal::RecordOwner::Host("app-update".to_string()),
            resource: "auto-clear-resource".to_string(),
            summary: "Background maintenance completed".to_string(),
            expires_at: None,
            run_tag: None,
        })
        .unwrap();
    h.app.toggle_attention_queue_list();
    assert!(h.app.attention_queue.open);
    h.app.toggle_attention_queue_list();
    assert!(!h.app.attention_queue.open);
    let auto_record = monitor
        .host_records()
        .question(&auto_notice_id)
        .expect("auto-cleared notice record");
    assert_eq!(
        auto_record.resolution,
        Some(crate::broker::gate::NeedsYouResolution::Acknowledged)
    );
}

fn press_queue_key(h: &mut HostHarness, key: Key) {
    let mut input = PlexiInput::synthetic(
        vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        egui::Modifiers::NONE,
    );
    assert!(matches!(
        h.app.handle_attention_queue_list_input(&mut input),
        KeyDisposition::Consumed
    ));
}

fn queue_with_results(count: usize) -> HostHarness {
    let mut h = HostHarness::new();
    h.app.attention_queue.synthetic_items = (0..count)
        .map(|i| QueueBar {
            ask: None,
            id: format!("row-{i}"),
            category: QueueCategory::Done,
            pane_id: 0,
            pane_name: format!("worker {i}"),
            context_id: 0,
            context_path: "workspace".into(),
            summary: "finished".into(),
            command_text: String::new(),
            options: vec![],
            created_at_ms: i as u64,
            locked: false,
            source: QueueSource::Synthetic {
                id: format!("row-{i}"),
            },
        })
        .collect();
    h.app.toggle_attention_queue_list();
    queue_frames(&mut h, Vec::new());
    h
}

fn queue_screen() -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0))
}

/// Deliver `events`, then settle: a scroll request shows on the next pass.
fn queue_frames(h: &mut HostHarness, events: Vec<egui::Event>) {
    for events in [events, Vec::new(), Vec::new()] {
        h.frame(egui::RawInput {
            screen_rect: Some(queue_screen()),
            events,
            ..Default::default()
        });
    }
}

/// Press and release: a key left down reads as a repeat, which `x` ignores.
fn queue_key_tap(key: Key) -> Vec<egui::Event> {
    [true, false]
        .map(|pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        })
        .into()
}

fn assert_row_visible(h: &HostHarness, id: &str) {
    let row = h
        .app
        .ctx
        .read_response(egui::Id::new(("queue_bar_activate", &id.to_string())))
        .unwrap_or_else(|| panic!("{id} not laid out"));
    assert!(
        queue_screen().contains_rect(row.rect)
            && row.interact_rect.height() >= row.rect.height() - 0.5,
        "{id} clipped: row {:?}, visible {:?}",
        row.rect,
        row.interact_rect
    );
}

#[test]
fn long_queue_list_fits_the_window_and_follows_the_selection() {
    let mut h = queue_with_results(40);
    let panel = h
        .app
        .ctx
        .memory(|m| m.area_rect(egui::Id::new("attention_queue_panel")))
        .expect("queue panel");
    assert!(queue_screen().contains_rect(panel), "{panel:?}");
    for (key, ids) in [(Key::J, 1..40), (Key::ArrowUp, 0..39)] {
        let mut ids: Vec<usize> = ids.collect();
        if key == Key::ArrowUp {
            ids.reverse();
        }
        for i in ids {
            queue_frames(&mut h, queue_key_tap(key));
            let id = format!("row-{i}");
            assert_eq!(h.app.attention_queue.selected_bar_id.as_ref(), Some(&id));
            assert_row_visible(&h, &id);
        }
    }

    // The wheel reaches the last row, and the selection does not snap it back.
    queue_frames(
        &mut h,
        vec![
            egui::Event::PointerMoved(panel.center()),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -10_000.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            },
        ],
    );
    for _ in 0..20 {
        queue_frames(&mut h, Vec::new());
    }
    assert_row_visible(&h, "row-39");
}

fn dismiss_by_key(h: &mut HostHarness) {
    queue_frames(h, queue_key_tap(Key::X));
}

fn dismiss_by_click(h: &mut HostHarness) {
    let id = h
        .app
        .attention_queue
        .selected_bar_id
        .clone()
        .expect("selection");
    let pos = h
        .app
        .ctx
        .read_response(egui::Id::new(("queue_bar_dismiss", &id)))
        .expect("dismiss badge")
        .rect
        .center();
    let button = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    queue_frames(h, vec![egui::Event::PointerMoved(pos)]);
    queue_frames(h, vec![button(true)]);
    queue_frames(h, vec![button(false)]);
}

#[test]
fn dismiss_selects_the_next_row_then_the_previous_then_closes() {
    for dismiss in [dismiss_by_key, dismiss_by_click] {
        let mut h = queue_with_results(3);
        queue_frames(&mut h, queue_key_tap(Key::J));
        for expected in ["row-2", "row-0"] {
            dismiss(&mut h);
            assert!(h.app.attention_queue.open);
            assert_eq!(
                h.app.attention_queue.selected_bar_id.as_deref(),
                Some(expected)
            );
        }
        dismiss(&mut h);
        assert!(h.app.attention_queue.items.is_empty());
        assert!(!h.app.attention_queue.open, "an emptied list closes");
    }
}

#[test]
fn dismissing_a_typed_question_selects_the_next_row() {
    let mut h = HostHarness::new();
    let panes = [h.add_focused_terminal(), h.add_focused_terminal()];
    for pane in panes {
        file_ask(&mut h, pane, &[]);
    }
    h.app.windows[0].focused_pane = None;
    h.app.toggle_attention_queue_list();
    let next = h.app.attention_queue.items[1].id.clone();
    press_queue_key(&mut h, Key::X);
    assert_eq!(h.app.attention_queue.selected_bar_id, Some(next));
}

#[test]
fn host_integrity_notice_is_acknowledged_by_x_overlay_or_having_been_seen() {
    use crate::app::notifications::{condition_notify_id, NotifySource, PendingNotification};
    let id = "notify-host-condition:agent-load-failures";
    for route in ["x", "acknowledge", "seen"] {
        let mut h = HostHarness::new();
        h.app.enqueue_notification(
            NotifySource::HostIntegrity,
            PendingNotification {
                notify_id: condition_notify_id("agent-load-failures"),
                title: "Agent not loaded".into(),
                body: "broken".into(),
                scope: plexi_protocol::NotifyScope::Global,
                required: true,
                ..Default::default()
            },
        );
        h.app.sync_attention_queue();
        let bar = h.app.attention_queue.items[0].clone();
        assert_eq!(bar.id, id);
        assert_eq!(bar.category, QueueCategory::Notice);
        assert_eq!(bar.options, acknowledge_options());
        assert_eq!(bar.pane_name, "Host: agent definitions");
        assert_eq!(h.app.attention_queue.ask_count(), 0);
        match route {
            "x" => press_x(&mut h, id),
            "acknowledge" => {
                assert!(h.app.open_decision_overlay_for_ask(id));
                assert!(h.app.pick_decision_overlay_option(0));
            }
            _ => {
                h.app.toggle_attention_queue_list();
                h.app.toggle_attention_queue_list();
            }
        }
        assert!(h.app.pending_notifications.is_empty(), "{route}");
        assert!(h.app.attention_queue.items.is_empty(), "{route}");
    }
}

#[test]
fn required_notification_with_no_answer_route_is_dismissible() {
    use crate::app::notifications::{
        load_pending_notifications_from, save_pending_notifications_to, PendingNotification,
    };
    let notice = |sender_pane_id| PendingNotification {
        notify_id: "orphan".into(),
        sender_pane_id,
        title: "Old request".into(),
        required: true,
        tombstoned: true,
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join("notifications.json");
    save_pending_notifications_to(&[notice(7)], &saved);
    // Restored after a restart, and left by a pane that closed this session.
    for pending in [
        load_pending_notifications_from(&saved),
        vec![notice(u64::MAX)],
    ] {
        let mut h = HostHarness::new();
        h.app.pending_notifications = pending;
        h.app.sync_attention_queue();
        let bar = &h.app.attention_queue.items[0];
        assert_eq!(bar.category, QueueCategory::Result);
        assert_eq!(bar.pane_id, 0);
        press_x(&mut h, "notify-orphan");
        assert!(h.app.pending_notifications.is_empty());
        assert!(h.app.attention_queue.items.is_empty());
    }
}

fn press_x(h: &mut HostHarness, id: &str) {
    h.app.attention_queue.open = true;
    h.app.sync_attention_queue();
    assert!(h.app.attention_queue.items.iter().any(|bar| bar.id == id));
    h.app.attention_queue.selected_bar_id = Some(id.to_string());
    press_queue_key(h, Key::X);
}

fn assert_dismissed(h: &HostHarness, id: &str) {
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    assert!(!is_open(h, id));
    let run = monitor.host_records().run(id).unwrap();
    assert_eq!(run.run_outcome.as_deref(), Some("dismissed"));
    assert_eq!(run.state, crate::broker::gate::ContinuationState::Canceled);
    assert!(h.app.attention_queue.items.iter().all(|bar| bar.id != id));
}

#[test]
fn queue_selection_x_keeps_its_target_after_insertion() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let other_pane = h.add_focused_terminal();
    file_ask(&mut h, pane, &[]);
    file_ask(&mut h, other_pane, &[]);
    h.app.windows[0].focused_pane = None;
    h.app.toggle_attention_queue_list();
    assert_eq!(h.app.attention_queue.items.len(), 2);
    let neighbor = h.app.attention_queue.items[0].id.clone();
    let target = h.app.attention_queue.items[1].id.clone();
    press_queue_key(&mut h, Key::J);

    h.app
        .enqueue_ask("arrival", 0, "New arrival", 0, Vec::new());
    assert_eq!(h.app.attention_queue.items[0].id, "arrival");
    assert_eq!(h.app.attention_queue.items[1].id, neighbor);
    assert_eq!(h.app.attention_queue.items[2].id, target);
    press_queue_key(&mut h, Key::X);

    assert!(is_open(&h, &neighbor), "the neighbor must remain open");
    assert_dismissed(&h, &target);
    assert_eq!(h.app.attention_queue.items[0].id, "arrival");
}

#[test]
fn queue_selection_enter_keeps_its_target_after_focus_lock_reorder() {
    let mut h = HostHarness::new();
    let target_pane = h.add_focused_terminal();
    let neighbor_pane = h.add_focused_terminal();
    let target = file_ask(&mut h, target_pane, &[]);
    let neighbor = file_ask(&mut h, neighbor_pane, &[]);
    h.focus_pane(target_pane);
    h.app.toggle_attention_queue_list();
    assert_eq!(h.app.attention_queue.items[0].id, target);
    assert!(h.app.attention_queue.items[0].locked);

    h.focus_pane(neighbor_pane);
    h.app.sync_attention_queue();
    assert_eq!(h.app.attention_queue.items[0].id, neighbor);
    assert!(h.app.attention_queue.items[0].locked);
    press_queue_key(&mut h, Key::Enter);

    assert_eq!(h.app.active_focused_pane_id(), Some(target_pane));
    assert!(is_open(&h, &target));
    assert!(is_open(&h, &neighbor));
}

#[test]
fn queue_selection_keys_refuse_a_vanished_target() {
    let mut h = HostHarness::new();
    let target_pane = h.add_focused_terminal();
    let neighbor_pane = h.add_focused_terminal();
    let target = file_ask(&mut h, target_pane, &[]);
    let neighbor = file_ask(&mut h, neighbor_pane, &[]);
    h.focus_pane(target_pane);
    h.app.toggle_attention_queue_list();
    assert_eq!(h.app.attention_queue.items[0].id, target);

    let canceled = serde_json::json!({"id": target, "state": "canceled"});
    let reply = needs_you_call(&mut h, target_pane, "complete", &canceled);
    assert_eq!(reply["ok"], true, "{reply}");
    for key in [Key::Enter, Key::X] {
        h.app.attention_queue.list_hint = None;
        press_queue_key(&mut h, key);
        assert_eq!(h.app.active_focused_pane_id(), Some(target_pane));
        assert!(h.app.attention_queue.open);
        assert!(is_open(&h, &neighbor));
        assert_eq!(
            h.app
                .attention_queue
                .list_hint
                .as_ref()
                .map(|(hint, _)| hint.as_str()),
            Some(MISSING_QUEUE_ROW_HINT)
        );
    }

    press_queue_key(&mut h, Key::J);
    press_queue_key(&mut h, Key::Enter);
    assert_eq!(h.app.active_focused_pane_id(), Some(neighbor_pane));
}

#[test]
fn x_dismisses_a_typed_question_and_tells_its_live_agent() {
    let mut h = HostHarness::new();
    let pane = add_unparented_agent(&mut h);
    ask_from_pane(&mut h, pane, "Which branch?");
    let monitor = PermissionMonitor::for_profile(h.profile_dir()).unwrap();
    let id = monitor.host_records().open()[0].id.clone();
    let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
    let typed = file_ask(&mut h, pane, &[]);

    h.app.synthetic_input_frame = true;
    press_x(&mut h, &id);
    assert!(is_open(&h, &id), "only the person dismisses a question");
    h.app.synthetic_input_frame = false;
    press_x(&mut h, &choice);
    assert!(is_open(&h, &choice), "choices are decided, not dismissed");

    press_x(&mut h, &id);
    assert_dismissed(&h, &id);
    assert!(is_open(&h, &choice));
    assert!(is_open(&h, &typed));
    let message: serde_json::Value =
        serde_json::from_str(&h.app.pane_mailboxes[&pane].back().unwrap().payload).unwrap();
    assert_eq!(message["status"], "dismissed");
    assert_eq!(message["needs_you_id"], id.as_str());
    let shown = needs_you_call(&mut h, pane, "show", &serde_json::json!({"id": id}));
    assert_eq!(shown["continuation"]["run_outcome"], "dismissed", "{shown}");
    assert!(
        h.app
            .attention_queue
            .items
            .iter()
            .all(|bar| bar.summary != "Which branch?"),
        "the waiting agent leaves no second row"
    );
}

#[test]
fn x_dismisses_a_typed_question_whose_pane_closed() {
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    h.add_test_pane();
    let typed = file_ask(&mut h, pane, &[]);
    let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
    h.app.close_pane_by_id(pane);
    h.hidden_frame();
    assert!(is_open(&h, &typed), "a question outlives its pane");
    press_x(&mut h, &typed);
    assert_dismissed(&h, &typed);
    assert!(is_open(&h, &choice));
    assert!(!h.app.pane_mailboxes.contains_key(&pane));
}

#[test]
fn restored_explicit_ask_keeps_its_marker_and_can_be_dismissed() {
    use plexi_protocol::AgentState;
    let mut h = HostHarness::new();
    let pane = h.add_focused_terminal();
    let typed = file_ask(&mut h, pane, &[]);
    let choice = file_ask(&mut h, pane, &["tea", "coffee"]);
    let restored = PermissionMonitor::reload_for_test(h.profile_dir());
    let row = restored.host_records().question(&typed).unwrap();
    assert!(
        row.details.unwrap().explicit_ask,
        "the marker survives a restart"
    );
    report_state(&mut h, pane, AgentState::Working, Some("PostToolUse"));
    assert!(is_open(&h, &typed));

    // A restart gives the restored pane a new incarnation.
    let terminal = h.app.windows[0]
        .panes
        .get_mut(&pane)
        .unwrap()
        .terminal_incarnation_mut()
        .unwrap();
    let grant = terminal.authority().unwrap().grant().clone();
    terminal.replace_grant_for_test(grant);
    press_x(&mut h, &typed);
    assert_dismissed(&h, &typed);
    assert!(is_open(&h, &choice));
    assert!(
        !h.app.pane_mailboxes.contains_key(&pane),
        "a later incarnation is not told"
    );
    let again = PermissionMonitor::reload_for_test(h.profile_dir());
    assert!(again
        .host_records()
        .open()
        .iter()
        .all(|row| row.id != typed));
}
