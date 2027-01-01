use super::*;











/// Dusk/Dawn at normal and narrow widths, a real PTY running `script`, shot to `evidence_png!`.
fn terminal_inset_screenshots(script: &str, ready: &str, name: impl Fn(&str, f32) -> String) {
    for theme in ["plexi-dusk", "plexi-dawn"] {
        for width in [480.0, 1200.0] {
            let mut h = PlexiUiHarness::new_sized(width, 500.0);
            h.step();
            let pane = add_focused_pane(&mut h);
            let root = h.workspace_root().to_path_buf();
            std::fs::write(
                crate::config::config_path(),
                format!("[theme]\npreset = \"{theme}\"\n"),
            )
            .unwrap();
            h.with_app_mut(|app| {
                app.reload_config();
                let cfg = crate::ui::theme::preset_colors(theme).unwrap();
                app.colors = crate::ui::theme::Colors::from_config(&cfg);
                app.theme = crate::ui::theme::terminal_theme(
                    &cfg,
                    crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
                );
                crate::ui::theme::setup_style(&app.ctx, &app.colors);
                app.sidebar_visible = false;
                let mut term = crate::host::pane::Pane::fixture(
                    pane,
                    app.ctx.clone(),
                    app.pty_event_tx.clone(),
                    egui_term::BackendSettings {
                        shell: "/bin/sh".into(),
                        args: vec!["-c".into(), script.into()],
                        working_directory: Some(root),
                        ..Default::default()
                    },
                    14.0,
                )
                .expect("spawn test terminal");
                term.name = Some("Claude Code".into());
                let win = app.active_window;
                app.windows[win].replace_pane_for_test(pane, term);
            });
            h.focus_pane(pane).unwrap();
            let deadline =
                Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
            loop {
                h.run_steps(3);
                if h.with_app_mut(|app| {
                    app.windows[app.active_window]
                        .panes
                        .get_mut(&pane)
                        .unwrap()
                        .backend
                        .capture_lines(50)
                        .iter()
                        .any(|line| line.contains(ready))
                }) {
                    h.run_steps(3);
                    break;
                }
                assert!(Instant::now() < deadline, "terminal fixture timed out");
                std::thread::sleep(Duration::from_millis(20));
            }
            h.with_app(|app| {
                assert_eq!(
                    app.colors.bg_darkest,
                    crate::ui::theme::Colors::from_config(
                        &crate::ui::theme::preset_colors(theme).unwrap()
                    )
                    .bg_darkest,
                    "fixture must retain requested theme"
                )
            });
            // Registered pane-header fixture: the provenance, agent title
            // and outside-workspace badge fit beside each other at both
            // widths and clear contrast in both themes.
            assert_layout_surface(&h, "pane_header");
            let path = name(theme, width);
            h.save_screenshot(&path).unwrap();
            println!("screenshot: {path}");
        }
    }
}

// layout-surface: src/render/terminal_pane.rs
// layout-surface: src/ui/pane_header.rs
#[test]
#[ignore = "requires-pty"]
fn screenshot_terminal_inset_and_provenance_matrix() {
    terminal_inset_screenshots(
        "printf '* Working on your request\\nWIDEGLYPH\\n'; sleep 300",
        "WIDEGLYPH",
        |theme, width| evidence_png!(&format!("_{theme}_{width}")),
    );
}

/// Full-screen TUI with non-default cell backgrounds: the theme-colored gutter around the
/// grid is intentional (matches iTerm/Ghostty); edge-cell bleed is a possible follow-up.
#[test]
#[ignore = "requires-pty"]
fn screenshot_terminal_inset_colored_background_tui() {
    let script = "i=0; while [ $i -lt 40 ]; do printf '\\033[4%dm%-300s\\033[0m\\n' $((i%6+1)) \"TUIROW $i colored background\"; i=$((i+1)); done; sleep 300";
    terminal_inset_screenshots(script, "TUIROW", |theme, width| {
        evidence_png!(&format!("_{theme}_{width}"))
    });
}




