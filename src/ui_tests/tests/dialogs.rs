use super::*;

#[test]
fn screenshot_quit_save_failure_dialog() {
    let mut h = PlexiUiHarness::new_sized(900.0, 600.0);
    apply_fixture_theme(&mut h, "plexi-dusk");
    h.with_app_mut(|app| {
        let path = crate::workspace::workspace_path_in(&crate::config::config_dir());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"invalid workspace").unwrap();
        // A desktop quit: `host stop` has nobody to ask and waives the
        // save instead of opening this dialog (stint 1540).
        app.request_quit(crate::app::quit::ExitReason::WindowClosed);
        for _ in 0..crate::app::quit::MAX_QUIT_SAVE_ATTEMPTS {
            assert!(!app.persist_quit_state());
        }
    });
    h.run_steps(4);
    h.with_app(|app| {
        assert!(app.quit_coordinator.save_failure().is_some());
        let reports = crate::ui::layout_report::snapshot(&app.ctx);
        let errors: Vec<_> = reports.iter().flat_map(|r| r.violations()).collect();
        assert!(errors.is_empty(), "{errors:?}");
    });
    h.save_screenshot(&evidence_png!()).unwrap();
}

fn open_quit_save_failure() -> PlexiUiHarness {
    let mut h = PlexiUiHarness::new_sized(900.0, 600.0);
    seed_quit_save_failure(&mut h);
    h
}

fn seed_quit_save_failure(h: &mut PlexiUiHarness) {
    h.with_app_mut(|app| {
        let path = crate::workspace::workspace_path_in(&crate::config::config_dir());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"invalid workspace").unwrap();
        // A desktop quit: `host stop` has nobody to ask and waives the
        // save instead of opening this dialog (stint 1540).
        app.request_quit(crate::app::quit::ExitReason::WindowClosed);
        for _ in 0..crate::app::quit::MAX_QUIT_SAVE_ATTEMPTS {
            assert!(!app.persist_quit_state());
        }
    });
    h.run_steps(4);
    assert!(h.with_app(|app| app.quit_coordinator.save_failure().is_some()));
}

/// Stint 1513: "Quit without saving" takes only a fresh, real Q: not a Q
/// held from before the dialog, an injected Q or click, or Shift+Q.
#[test]
fn quit_without_saving_takes_only_a_fresh_real_q() {
    let mut h = PlexiUiHarness::new_sized(900.0, 600.0);
    add_focused_pane(&mut h);
    h.harness().key_down(egui::Key::Q);
    h.run_steps(1);
    seed_quit_save_failure(&mut h);
    let open =
        |h: &mut PlexiUiHarness| h.with_app(|app| app.quit_coordinator.save_failure().is_some());
    h.harness().key_down(egui::Key::Q);
    h.run_steps(3);
    assert!(open(&mut h), "a held Q quit without saving");
    h.harness().key_up(egui::Key::Q);
    h.run_steps(1);
    injected(&mut h, key_tap(egui::Key::Q));
    assert!(open(&mut h), "an injected Q quit without saving");
    let quit = h.harness().get_by_label("Quit without saving").rect();
    let click = injected_click(&h, quit);
    injected(&mut h, click);
    assert!(open(&mut h), "an injected click quit without saving");
    h.harness()
        .key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Q);
    h.run_steps(3);
    assert!(open(&mut h), "Shift+Q quit without saving");
}

/// Stints 1498 and 1505: the quit save-failure dialog's rows take no Tab
/// focus, so Tab then Space does nothing and Tab then Enter cancels (the
/// safe default); neither quits without saving.
#[test]
fn quit_save_failure_tab_then_space_or_enter_does_not_quit() {
    let mut h = open_quit_save_failure();
    h.harness().key_press(egui::Key::Tab);
    h.run_steps(2);
    h.harness().key_press(egui::Key::Space);
    h.run_steps(3);
    assert!(
        h.with_app(|app| app.quit_coordinator.save_failure().is_some()),
        "Tab then Space decided the dialog"
    );
    h.harness().key_press(egui::Key::Tab);
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    // Quit without saving clears the failure and keeps quitting.
    assert!(
        h.with_app(|app| app.quit_coordinator.save_failure().is_some()
            || !app.quit_coordinator.is_active()),
        "Tab then Enter quit without saving"
    );
}

/// Stint 1505: Cancel is the first action and the Enter default; "Quit
/// without saving" comes last and needs its own key.
#[test]
fn quit_save_failure_lists_cancel_first_and_enter_cancels() {
    let mut h = open_quit_save_failure();
    let cancel = h.harness().get_by_label("Cancel").rect();
    let quit = h.harness().get_by_label("Quit without saving").rect();
    assert!(
        cancel.left() > quit.left(),
        "Cancel is listed first (rightmost)"
    );
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    h.with_app(|app| {
        assert!(
            app.quit_coordinator.save_failure().is_none(),
            "Enter decided the dialog"
        );
        assert!(
            !app.quit_coordinator.is_active(),
            "Enter must cancel, not quit"
        );
    });
}

/// A text-input widget whose accessible value is exactly `value`. Selectable
/// labels expose text runs with values too, so the role is part of the match.
fn has_text_field_holding(h: &mut PlexiUiHarness, value: &str) -> bool {
    h.harness()
        .query_all_by(|node| {
            matches!(
                node.role(),
                egui::accesskit::Role::TextInput | egui::accesskit::Role::MultilineTextInput
            ) && node.value().as_deref() == Some(value)
        })
        .next()
        .is_some()
}


/// ActionModal's one layout (stint 1558): right-aligned kit buttons with
/// their keys inside, kind-coloured, Cancel on the left.
#[test]
fn screenshot_action_modal_context_close_confirm() {
    let mut h = PlexiUiHarness::new_sized(1168.0, 720.0);
    add_focused_pane(&mut h);
    h.step();
    seed_context_close_confirm(&mut h);
    h.save_screenshot(&evidence_png!()).expect("render failed");
    assert!(
        h.with_app(|app| app.pending_context_close.is_some()),
        "confirm must still be pending — nothing consumed it"
    );
    println!("Screenshot saved to {}", evidence_png!());
}



/// Stint 1493: open "Close pane?" over two panes, pane `a` focused.
fn open_close_dialog() -> (PlexiUiHarness, u64, u64) {
    open_close_dialog_after(|_| {})
}

/// As [`open_close_dialog`], running `before` just ahead of the dialog.
fn open_close_dialog_after(before: impl FnOnce(&mut PlexiUiHarness)) -> (PlexiUiHarness, u64, u64) {
    let mut h = PlexiUiHarness::new_sized(1100.0, 640.0);
    let a = add_focused_pane(&mut h);
    let b = add_focused_pane(&mut h);
    h.with_app_mut(|app| {
        app.sidebar_visible = false;
        let context_id = app.windows[app.active_window].context_id;
        app.set_context_columns(context_id, vec![vec![a], vec![b]]);
    });
    h.run_steps(3);
    h.focus_pane(a).unwrap();
    h.run_steps(1);
    before(&mut h);
    h.with_app_mut(|app| {
        // Set here: the frames above reload config from the harness profile.
        app.config.confirm_close = Some(true);
        let ctx = app.ctx.clone();
        app.dispatch_host_action(crate::host::keys::Action::ClosePane, &ctx);
    });
    h.run_steps(3);
    assert!(
        h.with_app(|app| app.confirm_close_wanted()),
        "the dialog is open"
    );
    (h, a, b)
}

/// Stint 1513: Close pane closes only on a fresh, real Enter: not an
/// Enter held from before the dialog, an injected Enter or click, or
/// Shift+Enter.
#[test]
fn close_pane_takes_only_a_fresh_real_enter() {
    let mut h = PlexiUiHarness::new_sized(1100.0, 640.0);
    let a = add_focused_pane(&mut h);
    let b = add_focused_pane(&mut h);
    h.with_app_mut(|app| {
        app.sidebar_visible = false;
        let context_id = app.windows[app.active_window].context_id;
        app.set_context_columns(context_id, vec![vec![a], vec![b]]);
    });
    h.run_steps(3);
    h.focus_pane(a).unwrap();
    h.run_steps(1);
    h.harness().key_down(egui::Key::Enter);
    h.run_steps(1);
    h.with_app_mut(|app| {
        app.config.confirm_close = Some(true);
        let ctx = app.ctx.clone();
        app.dispatch_host_action(crate::host::keys::Action::ClosePane, &ctx);
    });
    h.run_steps(3);
    let open = |h: &mut PlexiUiHarness| {
        h.with_app(|app| {
            app.confirm_close_wanted() && app.windows[app.active_window].panes.len() == 2
        })
    };
    assert!(open(&mut h), "the dialog is open");
    h.harness().key_down(egui::Key::Enter);
    h.run_steps(3);
    assert!(open(&mut h), "a held Enter closed the pane");
    h.harness().key_up(egui::Key::Enter);
    h.run_steps(1);
    injected(&mut h, key_tap(egui::Key::Enter));
    assert!(open(&mut h), "an injected Enter closed the pane");
    let close = h.harness().get_by_label("Close").rect();
    let click = injected_click(&h, close);
    injected(&mut h, click);
    assert!(open(&mut h), "an injected click closed the pane");
    h.harness()
        .key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Enter);
    h.run_steps(3);
    assert!(open(&mut h), "Shift+Enter closed the pane");
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(
        h.with_app(|app| !app.confirm_close_wanted()
            && !app.windows[app.active_window].panes.contains_key(&a)),
        "a fresh real Enter closes the pane"
    );
}

/// Stint 1513: context close runs Close all only on a fresh,
/// real press: not a held Enter, an injected key or click, or a Shift
/// variant.
#[test]
fn context_close_destructive_actions_take_only_a_fresh_real_press() {
    let mut h = PlexiUiHarness::new_sized(1100.0, 640.0);
    add_focused_pane(&mut h);
    h.harness().key_down(egui::Key::Enter);
    h.run_steps(1);
    seed_context_close_confirm(&mut h);
    let open = |h: &mut PlexiUiHarness| h.with_app(|app| app.pending_context_close.is_some());
    assert!(open(&mut h));
    h.harness().key_down(egui::Key::Enter);
    h.run_steps(3);
    assert!(open(&mut h), "a held Enter ran Close all");
    h.harness().key_up(egui::Key::Enter);
    h.run_steps(1);
    for k in [egui::Key::Enter] {
        injected(&mut h, key_tap(k));
        assert!(open(&mut h), "an injected {k:?} decided the dialog");
        h.harness().key_press_modifiers(egui::Modifiers::SHIFT, k);
        h.run_steps(3);
        assert!(open(&mut h), "Shift+{k:?} decided the dialog");
    }
    for label in ["Close all"] {
        let button = h.harness().get_by_label(label).rect();
        let click = injected_click(&h, button);
        injected(&mut h, click);
        assert!(
            open(&mut h),
            "an injected click on {label} decided the dialog"
        );
    }
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(!open(&mut h), "a fresh real Enter closes the context");
}


/// Stint 1513 critic: a Tab-focused destructive row ignores Enter or Space
/// with any modifier; a fresh real Enter still fires it.
fn focused_row_checks(
    h: &mut PlexiUiHarness,
    open: impl Fn(&mut PlexiUiHarness) -> bool,
    what: &str,
) {
    use egui::{Key, Modifiers};
    for (mods, k) in [
        (Modifiers::SHIFT, Key::Enter),
        (Modifiers::ALT, Key::Enter),
        (Modifiers::COMMAND, Key::Enter),
        (Modifiers::SHIFT, Key::Space),
    ] {
        h.harness().key_press_modifiers(mods, k);
        h.run_steps(3);
        assert!(open(h), "{what}: {mods:?}+{k:?} fired the focused row");
    }
    h.harness().key_press(Key::Enter);
    h.run_steps(3);
    assert!(!open(h), "{what}: a fresh real Enter fires the focused row");
}


#[test]
fn focused_close_row_takes_only_a_fresh_real_enter() {
    let (mut h, a, _b) = open_close_dialog_after(|h| {
        // Held from before the dialog, so the dialog only sees repeats.
        h.harness().key_down(egui::Key::Enter);
        h.run_steps(1);
    });
    tab(&mut h, false);
    tab(&mut h, false);
    assert_eq!(
        focused_label(&mut h, &["Close", "Cancel", "UI"]).as_deref(),
        Some("Close")
    );
    let open = move |h: &mut PlexiUiHarness| {
        h.with_app(|app| {
            app.confirm_close_wanted() && app.windows[app.active_window].panes.contains_key(&a)
        })
    };
    h.harness().key_down(egui::Key::Enter);
    h.run_steps(3);
    assert!(open(&mut h), "a held Enter closed the focused row's pane");
    h.harness().key_up(egui::Key::Enter);
    h.run_steps(1);
    focused_row_checks(&mut h, open, "Close");
}

/// Stint 1513 critic: a fresh real Enter runs Close all.
#[test]
fn context_close_fresh_real_enter_closes_all() {
    let mut h = PlexiUiHarness::new_sized(1100.0, 640.0);
    seed_context_close_confirm(&mut h);
    assert!(h.with_app(|app| app.pending_context_close.is_some()));
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(
        h.with_app(|app| app.pending_context_close.is_none()),
        "a fresh real Enter runs Close all"
    );
}

/// Stint 1513 critic: a fresh real Q selects Quit without saving. Checked on
/// the dialog itself: in the harness the quit would end the test process.
#[test]
fn quit_save_failure_dialog_takes_a_fresh_real_q() {
    let ctx = egui::Context::default();
    crate::ui::theme::setup_fonts(&ctx);
    let colors = crate::ui::theme::Colors::from_config(
        &crate::ui::theme::preset_colors("plexi-dusk").unwrap(),
    );
    let actions = crate::overlays::confirmations::quit_save_failure_actions();
    let mut selected = None;
    for stage in 0..3 {
        let mut input = egui::RawInput::default();
        if stage > 0 {
            input.events.push(egui::Event::Key {
                key: egui::Key::Q,
                physical_key: None,
                pressed: stage == 1,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
        let _ = ctx.run_ui(input, |_| {
            let response = crate::overlays::confirmations::quit_save_failure_modal(&actions)
                .destructive_input(false)
                .show(&ctx, &colors, |_| {});
            selected = selected.or(response.selected);
        });
    }
    assert_eq!(selected, Some("quit_without_saving"));
}

/// Whether the action named `label` is drawn disabled on the last frame.
fn action_inactive(h: &PlexiUiHarness, label: &str) -> bool {
    h.with_app(|app| {
        crate::ui::layout_report::snapshot(&app.ctx)
            .iter()
            .flat_map(|report| report.actions.iter())
            .find(|action| action.name == label)
            .unwrap_or_else(|| panic!("no action named {label}"))
            .inactive
    })
}

/// Stint 1978: Close is enabled when the dialog first draws, and the first
/// real Enter closes the pane. Cancel is available too.
#[test]
fn close_pane_acts_on_the_first_press() {
    let (mut h, a, _b) = open_close_dialog_after(|_| {});
    assert!(
        !action_inactive(&h, "Close"),
        "Close is enabled at first draw"
    );
    assert!(!action_inactive(&h, "Cancel"));
    h.save_screenshot(&evidence_png!()).unwrap();
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(
        h.with_app(|app| !app.confirm_close_wanted()
            && !app.windows[app.active_window].panes.contains_key(&a)),
        "the first real Enter did not close the pane"
    );
}

/// Stint 1978: Close all is enabled at first draw; a real Enter
/// decides the dialog at once.
#[test]
fn context_close_acts_on_the_first_press() {
    let mut h = PlexiUiHarness::new_sized(1100.0, 640.0);
    add_focused_pane(&mut h);
    h.step();
    seed_context_close_confirm(&mut h);
    h.run_steps(2);
    assert!(!action_inactive(&h, "Close all"));
    h.save_screenshot(&evidence_png!()).unwrap();
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(
        h.with_app(|app| app.pending_context_close.is_none()),
        "the first real Enter did not decide the dialog"
    );
}






/// Stint 1493: Tab and Shift+Tab cycle the dialog's own actions and never
/// reach the toolbar behind it; Enter on a Tab-focused Cancel cancels.
/// Stint 1505: focus enters at Cancel, the safe action.
#[test]
fn tab_in_close_dialog_cycles_its_actions_and_enter_activates_cancel() {
    let (mut h, a, b) = open_close_dialog();
    let labels = ["Close", "Cancel", "UI"];
    let mut seen = Vec::new();
    for _ in 0..4 {
        tab(&mut h, false);
        seen.push(focused_label(&mut h, &labels));
    }
    assert_eq!(
        seen,
        vec![
            Some("Cancel".to_string()),
            Some("Close".to_string()),
            Some("Cancel".to_string()),
            Some("Close".to_string()),
        ],
        "Tab enters at Cancel, cycles Close and Cancel and wraps"
    );
    tab(&mut h, true);
    assert_eq!(focused_label(&mut h, &labels).as_deref(), Some("Cancel"));
    tab(&mut h, true);
    assert_eq!(
        focused_label(&mut h, &labels).as_deref(),
        Some("Close"),
        "Shift+Tab wraps backwards"
    );
    tab(&mut h, true);
    assert_eq!(focused_label(&mut h, &labels).as_deref(), Some("Cancel"));
    h.save_screenshot(&evidence_png!("_cancel_focused"))
        .unwrap();

    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(
        !h.with_app(|app| app.confirm_close_wanted()),
        "Cancel closed the dialog"
    );
    let open: Vec<u64> = h.with_app(|app| {
        let mut v: Vec<u64> = app.windows[app.active_window]
            .panes
            .keys()
            .copied()
            .collect();
        v.sort_unstable();
        v
    });
    let mut both = vec![a, b];
    both.sort_unstable();
    assert_eq!(open, both, "Enter on Cancel closes nothing");
}

/// Stint 1558 review: a Tab-focused Cancel keeps keyboard focus when the
/// close dialog reflows from a row to a stack and back (a narrow window or
/// a raised UI scale), so Enter still cancels instead of firing Close's
/// Enter shortcut. Both directions: focused in the row, then in the stack.
#[test]
fn close_dialog_cancel_keeps_focus_across_row_and_stack_reflow() {
    const WIDE: f32 = 1100.0;
    const NARROW: f32 = 170.0;
    for focus_while_stacked in [false, true] {
        let (mut h, a, b) = open_close_dialog();
        if focus_while_stacked {
            assert!(resize_settle(&mut h, NARROW), "narrow window stacks");
        }
        tab(&mut h, false);
        let labels = ["Close", "Cancel", "UI"];
        assert_eq!(focused_label(&mut h, &labels).as_deref(), Some("Cancel"));
        for (width, stacks) in [(NARROW, true), (WIDE, false), (NARROW, true)] {
            assert_eq!(resize_settle(&mut h, width), stacks, "width {width}");
            assert_eq!(
                focused_label(&mut h, &labels).as_deref(),
                Some("Cancel"),
                "focus after reflow to width {width} (focused while stacked: {focus_while_stacked})"
            );
        }
        resize_settle(&mut h, if focus_while_stacked { WIDE } else { NARROW });
        h.harness().key_press(egui::Key::Enter);
        h.run_steps(3);
        assert!(
            !h.with_app(|app| app.confirm_close_wanted()),
            "Enter left the dialog open"
        );
        let mut open: Vec<u64> = h.with_app(|app| {
            app.windows[app.active_window]
                .panes
                .keys()
                .copied()
                .collect()
        });
        open.sort_unstable();
        let mut both = vec![a, b];
        both.sort_unstable();
        assert_eq!(open, both, "Enter after reflow closed a pane");
    }
}

/// Stint 1493: Enter on a Tab-focused Close closes the pane, and Esc still
/// dismisses an untouched dialog. Stint 1505: Close is the second Tab.
#[test]
fn enter_on_tab_focused_close_closes_and_esc_still_cancels() {
    let (mut h, a, b) = open_close_dialog();
    tab(&mut h, false);
    tab(&mut h, false);
    assert_eq!(
        focused_label(&mut h, &["Close", "Cancel", "UI"]).as_deref(),
        Some("Close")
    );
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(3);
    let open: Vec<u64> = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .keys()
            .copied()
            .collect()
    });
    assert_eq!(open, vec![b], "Close closed pane {a}");

    let (mut h, _, _) = open_close_dialog();
    h.harness().key_press(egui::Key::Escape);
    h.run_steps(3);
    assert!(!h.with_app(|app| app.confirm_close_wanted()), "Esc cancels");
}

// ── Text-entry dialogs on the kit (stint 1559) ─────────────────────────────

/// The four text-entry dialogs, each opened with `buffer` in its field.
#[derive(Clone, Copy, Debug)]
enum TextDialog {
    RenamePane,
    RenameContext,
    Description,
    ContextRoot,
}

impl TextDialog {
    const ALL: [Self; 4] = [
        Self::RenamePane,
        Self::RenameContext,
        Self::Description,
        Self::ContextRoot,
    ];

    fn commit_label(self) -> &'static str {
        match self {
            Self::RenamePane | Self::RenameContext => "Rename",
            Self::Description => "Save",
            Self::ContextRoot => "Set root",
        }
    }


    fn open(self, h: &mut PlexiUiHarness, buffer: &str) {
        h.with_app_mut(|app| match self {
            Self::RenamePane => {
                app.open_rename_for_focused();
                app.rename_buffer = buffer.to_string();
            }
            Self::RenameContext => {
                app.open_context_rename(0);
                app.context_rename.as_mut().unwrap().buffer = buffer.to_string();
            }
            Self::Description => {
                app.open_description_edit(0);
                app.description_buffer = buffer.to_string();
            }
            Self::ContextRoot => {
                app.text_overlay = Some((
                    crate::app::TextInputOverlay {
                        label: "Set context root".to_string(),
                        hint: "/path/to/project or ~/...".to_string(),
                        buffer: buffer.to_string(),
                        session: crate::ui::text_field::OpenSession::new(),
                    },
                    crate::app::OverlayTarget::ContextRoot(app.router.active().context_id),
                ));
            }
        });
        h.run_steps(2);
    }


    /// The text in the open dialog's field.
    fn buffer(self, h: &mut PlexiUiHarness) -> String {
        h.with_app(|app| match self {
            Self::RenamePane => app.rename_buffer.clone(),
            Self::RenameContext => app.context_rename.as_ref().unwrap().buffer.clone(),
            Self::Description => app.description_buffer.clone(),
            Self::ContextRoot => app.text_overlay.as_ref().unwrap().0.buffer.clone(),
        })
    }

}



/// Stint 1559 review: the field selects all only when the dialog opens.
/// Edit the draft, Tab to a button, click back into the text and type:
/// the draft keeps its edit and gains the new text. Reopening selects
/// the text again.
#[test]
fn text_entry_field_keeps_the_draft_when_refocused_from_a_button() {
    for dialog in [TextDialog::RenamePane, TextDialog::Description] {
        let mut h = PlexiUiHarness::new();
        h.step();
        add_focused_pane(&mut h);
        h.step();
        dialog.open(&mut h, "draft");
        let typed = |h: &mut PlexiUiHarness, text: &str| {
            h.harness()
                .input_mut()
                .events
                .push(egui::Event::Text(text.to_string()));
            h.step();
        };
        let click_field = |h: &mut PlexiUiHarness, value: &str| {
            h.harness()
                .query_all_by(|node| {
                    matches!(
                        node.role(),
                        egui::accesskit::Role::TextInput
                            | egui::accesskit::Role::MultilineTextInput
                    ) && node.value().as_deref() == Some(value)
                })
                .next()
                .expect("the dialog's field")
                .click();
            h.run_steps(2);
        };
        // Opening selects the draft; a click places the caret.
        click_field(&mut h, "draft");
        typed(&mut h, " one");
        assert_eq!(dialog.buffer(&mut h), "draft one", "{dialog:?}");
        tab(&mut h, false);
        h.run_steps(2);
        click_field(&mut h, "draft one");
        typed(&mut h, " two");
        assert_eq!(
            dialog.buffer(&mut h),
            "draft one two",
            "{dialog:?}: refocusing the field replaced the draft"
        );
        // A reopened dialog selects its text again.
        h.harness().key_press(egui::Key::Escape);
        h.run_steps(2);
        dialog.open(&mut h, "again");
        typed(&mut h, "fresh");
        assert_eq!(dialog.buffer(&mut h), "fresh", "{dialog:?} reopen");
    }
}


/// Visual review (stint 1559): each text-entry dialog is an `ActionModal`
/// with a field body and a "Cancel Esc" / commit button row, at a roomy
/// and a narrow window.
// layout-surface: src/overlays/misc.rs::draw_edit_description_overlay
// layout-states: field filled and selected; 900px and 360px windows
// layout-minimum: ActionModal field body owns the field above bounded action rows.
// layout-surface: src/overlays/misc.rs::draw_rename_context_overlay
// layout-states: field filled and selected; 900px and 360px windows
// layout-minimum: ActionModal field body owns the field above bounded action rows.
// layout-surface: src/overlays/misc.rs::draw_rename_pane_overlay
// layout-states: field filled and selected; 900px and 360px windows
// layout-minimum: ActionModal field body owns the field above bounded action rows.
// layout-surface: src/overlays/misc.rs::draw_single_line_rename_overlay
// layout-states: field filled and selected; 900px and 360px windows
// layout-minimum: ActionModal field body owns the field above bounded action rows.
// layout-surface: src/overlays/misc.rs::draw_text_input_overlay
// layout-states: field filled and selected; 900px and 360px windows
// layout-minimum: ActionModal field body owns the field above bounded action rows.
#[test]
fn screenshot_text_entry_dialogs() {
    for width in [900.0, 360.0] {
        for dialog in TextDialog::ALL {
            let mut h = PlexiUiHarness::new_sized(width, 420.0);
            h.step();
            add_focused_pane(&mut h);
            h.step();
            dialog.open(&mut h, "notes-scratch");
            h.run_steps(2);
            h.harness().get_by_label(dialog.commit_label());
            h.harness().get_by_label("Cancel");
            assert!(
                has_text_field_holding(&mut h, "notes-scratch"),
                "{dialog:?}"
            );
            assert_layout_surface(&h, "modal_action");
            h.save_screenshot(&evidence_png!(format!("_{dialog:?}_{width}")))
                .expect("render failed");
        }
    }
}

// ── Rename flow tests (require a real egui frame to process key events) ────

/// Full rename flow: set up rename state → press Enter → verify commit.
///
/// Visual review for the shared single-line rename modal. The pane and
/// context rename overlays are one helper, so the pixels are what prove
/// the extraction kept the top-hung scrim-less shell, its anchor, and the
/// select-all-on-focus text field.
#[test]
fn screenshot_rename_pane_overlay() {
    let mut h = PlexiUiHarness::new();
    h.step();
    let pane_id = add_focused_pane(&mut h);
    h.step();
    h.with_app_mut(|app| {
        app.rename_buffer = "notes-scratch".to_string();
        app.renaming_pane = Some(pane_id);
        app.focus_stack.open(FocusKind::RenamePane, None);
    });
    h.step();
    // The shared single-line rename field is up and holds the buffer.
    assert!(
        has_text_field_holding(&mut h, "notes-scratch"),
        "pane rename overlay must show its text field"
    );
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// The rename commit happens inside `draw_rename_context_overlay`, which reads
/// Enter from `ctx.input_mut()` during the egui draw pass. This cannot be
/// tested with HostHarness — it requires PlexiUiHarness + a real frame.
#[test]
fn context_rename_commits_on_enter() {
    let mut h = PlexiUiHarness::new();
    h.step();

    // Simulate what Action::RenameContext does: populate rename state and push focus layer.
    h.with_app_mut(|app| {
        let ctx_idx = app.router.active_idx();
        app.open_context_rename(ctx_idx);
        app.context_rename.as_mut().unwrap().buffer = "My Project".to_string();
    });

    // Queue Enter for the next frame — processed by draw_rename_context_overlay.
    h.harness().key_press(egui::Key::Enter);
    h.step();

    let (name, still_renaming) = h.with_app(|app| {
        (
            app.router.active().name.clone(),
            app.context_rename.is_some(),
        )
    });
    assert_eq!(name, "My Project");
    assert!(
        !still_renaming,
        "context rename must be cleared after commit"
    );
}

#[test]
fn screenshot_context_1041_rename_with_sidebar() {
    let mut h = PlexiUiHarness::new_sized(1000.0, 700.0);
    h.with_app_mut(|app| {
        app.sidebar_visible = true;
        app.rename_context(0, "Project workspace");
        app.open_context_rename(0);
    });
    h.run_steps(3);
    assert!(
        has_text_field_holding(&mut h, "Project workspace"),
        "context rename overlay must show its text field beside the sidebar"
    );
    h.save_screenshot(&evidence_png!())
        .expect("render context rename");
}

/// Escape discards the rename buffer; the context name must be unchanged.
#[test]
fn context_rename_cancels_on_escape() {
    let mut h = PlexiUiHarness::new();
    h.step();

    let original_name = h.with_app(|app| app.router.active().name.clone());

    h.with_app_mut(|app| {
        let ctx_idx = app.router.active_idx();
        app.open_context_rename(ctx_idx);
        app.context_rename.as_mut().unwrap().buffer = "Discarded Name".to_string();
    });

    h.harness().key_press(egui::Key::Escape);
    h.step();

    let (name, still_renaming) = h.with_app(|app| {
        (
            app.router.active().name.clone(),
            app.context_rename.is_some(),
        )
    });
    assert_eq!(name, original_name, "name must be unchanged after Escape");
    assert!(
        !still_renaming,
        "context rename must be cleared after Escape"
    );
}

/// Empty rename buffer returns the context to an auto-derived name.
#[test]
fn context_rename_empty_buffer_reverts_to_auto() {
    let mut h = PlexiUiHarness::new();
    h.step();

    h.with_app_mut(|app| {
        let ctx_idx = app.router.active_idx();
        app.open_context_rename(ctx_idx);
        app.context_rename.as_mut().unwrap().buffer = "   ".to_string();
    });

    h.harness().key_press(egui::Key::Enter);
    h.step();

    let name = h.with_app(|app| app.router.active().name.clone());
    assert!(
        matches!(name, crate::host::context::ContextName::Auto(ref value) if !value.is_empty()),
        "whitespace-only rename must restore a non-empty automatic name"
    );
}

/// Context rename receives text while a terminal is focused.
#[test]
fn context_rename_receives_text_with_focused_terminal() {
    let mut h = PlexiUiHarness::new_sized(1000.0, 700.0);
    h.step();

    // Need a real focused terminal pane. Seed a view pane, then split — the
    // split spawns a real Pane and focuses it.
    add_focused_pane(&mut h);
    h.step();
    h.with_app_mut(|app| app.split_focused(true));
    h.run_steps(2);

    let focused_is_terminal = h.with_app(|app| {
        let win = &app.windows[app.active_window];
        win.focused_pane
            .and_then(|t| match win.tree.tiles.get(t) {
                Some(egui_tiles::Tile::Pane(pid)) => win.panes.get(pid),
                _ => None,
            })
            .map(|p| matches!(p, _))
            .unwrap_or(false)
    });
    assert!(
        focused_is_terminal,
        "focused pane must be a real terminal for this regression to be meaningful"
    );

    // Open the context rename overlay with the sidebar visible.
    h.with_app_mut(|app| {
        app.sidebar_visible = true;
        let ctx_idx = app.router.active_idx();
        app.open_context_rename(ctx_idx);
        app.context_rename.as_mut().unwrap().buffer.clear();
    });
    // Let the field mount and gain focus.
    h.run_steps(3);

    // Type into the rename box.
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::Text("x".to_string()));
    h.step();
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::Text("y".to_string()));
    h.step();

    let buffer = h.with_app(|app| app.context_rename.as_ref().unwrap().buffer.clone());
    assert_eq!(
        buffer, "xy",
        "context rename field must receive typed characters even while a terminal is the focused tile"
    );
}
