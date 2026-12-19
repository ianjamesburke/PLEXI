use super::*;

/// Host Assistant pane smoke: open → step → assert visible (epic Phase D).
#[test]
fn assistant_pane_opens_and_renders() {
    let ws = tempfile::tempdir().unwrap();
    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    h.step();
    h.open_assistant(ws.path().to_path_buf());
    h.run_steps(2);

    let assistant_panes = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .values()
            .filter(|p| {
                p.as_view()
                    .map(|a| a.runtime.type_id() == "assistant")
                    .unwrap_or(false)
            })
            .count()
    });
    assert_eq!(assistant_panes, 1, "assistant pane should be open");
    h.save_screenshot(&evidence_png!()).expect("render failed");
    println!("Screenshot saved to {}", evidence_png!());
}

fn with_pi_approval_fixture(check: impl FnOnce(&mut PlexiUiHarness)) {
    let profile = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    let context_id = h.with_app(|app| app.windows[app.active_window].context_id);
    // A context that already chose Ask: no first-open trust offer.
    h.with_app_mut(|app| {
        app.assistant_tool_modes
            .insert(context_id, crate::config::AssistantToolMode::Ask);
    });
    let mut assistant = crate::assistant::AssistantView::new_pi(
        workspace.path().into(),
        profile.path(),
        context_id,
    );
    assistant.seed_pi_approval();
    h.open_assistant_built(assistant, workspace.path().into());
    h.run_steps(4);
    check(&mut h);
}

#[test]
fn queued_pi_approval_leaves_enter_in_the_composer() {
    with_pi_approval_fixture(|h| {
        let review = h.harness().get_by_label("Review permission request").rect();
        let click = injected_click(h, review);
        injected(h, click);
        h.harness().key_press(egui::Key::Enter);
        h.run_steps(2);
        assert!(h.host_has_label("Review permission request"), "composer Enter lost the request");
        assert!(!h.host_has_label("Allow once"));
    });
}

#[test]
fn holding_escape_after_pi_review_preserves_the_pending_turn() {
    with_pi_approval_fixture(|h| {
        review_permission(h);
        for _ in 0..3 {
            h.harness().key_down(egui::Key::Escape);
            h.run_steps(2);
            assert!(h.host_has_label("Review permission request"), "held Esc aborted the turn");
        }
        h.harness().key_up(egui::Key::Escape);
        h.run_steps(2);
        review_permission(h);
    });
}

#[test]
fn pi_assistant_approval_uses_action_modal() {
    with_pi_approval_fixture(|h| {
        review_permission(h);
        let texts = painted_texts(h);
        painted_rect(&texts, "I’ll put the outline");
        painted_rect(&texts, "Allow write?");
        painted_rect(&texts, "Allow once");
        assert!(
            h.with_app(|app| crate::ui::layout_report::snapshot(&app.ctx)
                .iter()
                .any(|row| row.surface == "modal_action" && row.actions.len() == 2))
        );
    });
}

/// Stint 2185: the approval's buttons carry their keys, Deny `X` and Allow once Enter.
#[test]
fn screenshot_pi_assistant_approval_key_hints() {
    let enter = crate::ui::shortcuts::display_tokens(&["Enter"]).concat();
    for theme in ["plexi-dawn", "plexi-dusk"] {
        with_pi_approval_fixture(|h| {
            review_permission(h);
            apply_fixture_theme(h, theme);
            h.run_steps(2);
            h.save_screenshot(&evidence_png!(&format!("_{theme}")))
                .expect("render failed");
            assert_layout_surface(h, "modal_action");
            let texts = painted_texts(h);
            let hinted = |label: &str, hint: &str| {
                let label = painted_rect(&texts, label);
                texts.iter().any(|(rect, text)| {
                    text == hint
                        && label.y_range().contains(rect.center().y)
                        && rect.left() > label.right()
                })
            };
            assert!(hinted("Deny", "X"), "Deny has no X hint: {texts:?}");
            assert!(
                hinted("Allow once", &enter),
                "Allow once has no {enter} hint: {texts:?}"
            );
        });
    }
}

#[test]
fn screenshot_pi_assistant_waiting_for_approval() {
    let path = evidence_png!();
    with_pi_approval_fixture(|h| h.save_screenshot(&path).expect("render failed"));
}

/// Visual review for stints 0466/0380: a tool row whose input/output carry
/// nested JSON strings must show decoded text (real newlines, real quotes)
/// rather than `\n` / `\"` literals, and a shared slash-command row must
/// render like an ordinary assistant row.
#[test]
fn screenshot_assistant_decoded_tool_rows_and_command_output() {
    use crate::assistant::model::{Turn, TurnRole};

    let ws = tempfile::tempdir().unwrap();
    let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
        std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
    let mut assistant =
        crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);
    let row = |role: TurnRole, text: &str, at: &str| Turn {
        role,
        text: text.to_string(),
        created_at: at.to_string(),
        status: None,
        thoughts: None,
        detail: None,
        input_summary: None,
        output_preview: None,
    };
    let mut tool = row(TurnRole::Tool, "host.files.write", "2026-07-27T00:00:02Z");
    tool.status = Some(crate::assistant::model::ToolStatus::Succeeded);
    tool.input_summary = Some(
        r#"{path: notes/log.md, body: line one line two, note: he said "hi"}"#.to_string(),
    );
    tool.output_preview = Some("stdout: wrote 2 lines\nline one\nline two".to_string());

    assistant.model.turns = vec![
        row(TurnRole::User, "/context", "2026-07-27T00:00:00Z"),
        row(
            TurnRole::Command,
            "Assistant context:\n- Estimated transcript tokens: ~180 (4 turns)\n- Enabled tools: host.files.write, host.build.run",
            "2026-07-27T00:00:01Z",
        ),
        tool,
        row(
            TurnRole::Assistant,
            "Wrote both lines to `notes/log.md`.",
            "2026-07-27T00:00:03Z",
        ),
    ];

    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    h.step();
    h.open_assistant_built(assistant, ws.path().to_path_buf());
    h.run_steps(3);
    let texts = painted_texts(&mut h);
    painted_rect(&texts, "Wrote both lines");
    painted_rect(&texts, "Assistant context");
    let escaped: Vec<_> = texts
        .iter()
        .filter(|(_, text)| text.contains("\\n") || text.contains("\\\""))
        .collect();
    assert!(
        escaped.is_empty(),
        "escape sequences painted literally: {escaped:?}"
    );
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// Visual regression for stints 0435/0442: a real multi-turn conversation
/// (short + long messages on both sides) rendered end-to-end through the
/// actual assistant pane path, screenshotted for human/agent eyeball
/// review — not just the isolated `draw_turn_row` geometry assertions in
/// `assistant::render::tests`. Catches whole-conversation regressions
/// (e.g. every row rendering identically) that a single-turn unit test
/// cannot.
#[test]
fn screenshot_assistant_conversation_bubbles() {
    use crate::assistant::model::{Turn, TurnRole};

    let ws = tempfile::tempdir().unwrap();
    let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
        std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
    let mut assistant =
        crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);
    assistant.model.turns = vec![
        Turn {
            role: TurnRole::User,
            text: "hi there big boii".to_string(),
            created_at: "2026-07-18T00:00:00Z".to_string(),
            status: None,
            thoughts: None,
            detail: None,
            input_summary: None,
            output_preview: None,
        },
        Turn {
            role: TurnRole::Assistant,
            text: "Hey hey! What's up? 👋".to_string(),
            created_at: "2026-07-18T00:00:01Z".to_string(),
            status: None,
            thoughts: None,
            detail: None,
            input_summary: None,
            output_preview: None,
        },
        Turn {
            role: TurnRole::User,
            text: "can you use markdown in your responses, just as an example so I can see."
                .to_string(),
            created_at: "2026-07-18T00:00:02Z".to_string(),
            status: None,
            thoughts: None,
            detail: None,
            input_summary: None,
            output_preview: None,
        },
        Turn {
            role: TurnRole::Assistant,
            text: "Sure — here's **bold**, *italic*, and a list:\n\n- one\n- two\n- three"
                .to_string(),
            created_at: "2026-07-18T00:00:03Z".to_string(),
            status: None,
            thoughts: None,
            detail: None,
            input_summary: None,
            output_preview: None,
        },
    ];

    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    h.step();
    h.open_assistant_built(assistant, ws.path().to_path_buf());
    h.run_steps(3);
    // User bubbles hug the right edge and shrink to their text; assistant
    // rows start at the left. Identical rows would put both at one x.
    let texts = painted_texts(&mut h);
    let user = painted_rect(&texts, "hi there big boii");
    let assistant = painted_rect(&texts, "Hey hey!");
    assert!(
        user.min.x > assistant.min.x + 100.0 && user.max.x > assistant.max.x,
        "user bubble {user:?} must sit right of assistant row {assistant:?}"
    );
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// Stint 2124: `/model` lists the `[agents.<name>]` Pi entries by name, with
/// the current entry marked, above the agent personas.
#[test]
fn screenshot_assistant_model_picker_lists_agent_entries() {
    use crate::assistant::model::AgentChoice;

    let ws = tempfile::tempdir().unwrap();
    let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
        std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
    let mut assistant =
        crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);
    assistant.model.open_model_picker(
        "default".to_string(),
        vec![
            "deep".to_string(),
            "default".to_string(),
            "quick".to_string(),
        ],
        vec![AgentChoice {
            id: "default".to_string(),
            display_name: "Plexi Assistant".to_string(),
        }],
    );

    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    h.step();
    h.open_assistant_built(assistant, ws.path().to_path_buf());
    h.run_steps(3);
    let texts = painted_texts(&mut h);
    let heading = painted_rect(&texts, "Model");
    let deep = painted_rect(&texts, "deep");
    let quick = painted_rect(&texts, "quick");
    painted_rect(&texts, "current");
    assert!(
        heading.max.y <= deep.min.y && deep.max.y < quick.min.y,
        "entries list under the Model heading in name order: {heading:?} {deep:?} {quick:?}"
    );
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// Stint 0467, never-frozen rule: while a turn is in flight the
/// transcript always shows an animated element. Two screenshots: (1) the
/// model streamed a sentence and is now generating a tool call — the
/// generation row (`⠹ writing host.files.write · 3.4k chars`) renders
/// under the text; (2) same state with no generation info — the thinking
/// dots render under the text instead of the pre-0467 frozen bubble.
#[test]
fn screenshot_assistant_streaming_never_frozen() {
    use crate::assistant::model::{Turn, TurnRole};

    let ws = tempfile::tempdir().unwrap();
    let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
        std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
    let mut assistant =
        crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);
    assistant.model.turns = vec![Turn {
        role: TurnRole::User,
        text: "build me a tictactoe plugin".to_string(),
        created_at: "2026-07-19T00:00:00Z".to_string(),
        status: None,
        thoughts: None,
        detail: None,
        input_summary: None,
        output_preview: None,
    }];
    assistant.model.streaming.in_flight = true;
    assistant.model.streaming.partial_answer =
        "The SDK uses state.get() from plexi_sdk. Let me fix all the issues.".to_string();
    assistant
        .model
        .apply_tool_progress(Some("host.files.write".to_string()), 3400);

    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    h.step();
    h.open_assistant_built(assistant, ws.path().to_path_buf());
    h.run_steps(3);
    // The generation row names the tool being written and its size.
    let texts = painted_texts(&mut h);
    painted_rect(&texts, "writing host.files.write · 3.4k chars");
    h.save_screenshot(&evidence_png!("_tool_progress"))
        .expect("render failed");

    // State 2: same turn with no generation info — a fresh pane, since
    // the harness has no post-open mutable assistant accessor. The dots
    // must take over under the text.
    let broker2: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
        std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
    let mut assistant2 =
        crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker2, ws.path(), 1);
    assistant2.model.streaming.in_flight = true;
    assistant2.model.streaming.partial_answer =
        "The SDK uses state.get() from plexi_sdk. Let me fix all the issues.".to_string();
    let mut h2 = PlexiUiHarness::new_sized(1000.0, 720.0);
    h2.step();
    h2.open_assistant_built(assistant2, ws.path().to_path_buf());
    h2.run_steps(2);
    // Without generation info nothing names a tool: the dots carry it.
    let texts = painted_texts(&mut h2);
    painted_rect(&texts, "Let me fix all the issues.");
    assert!(
        !texts
            .iter()
            .any(|(_, text)| text.contains("writing ") && text.contains(" chars")),
        "no generation row without tool progress: {texts:?}"
    );
    h2.save_screenshot(&evidence_png!("_dots_after_text"))
        .expect("render failed");
}

/// Stint 0455: a plugin-build turn's transcript renders chronologically —
/// user message, first assistant segment, individual caret-dropdown tool
/// rows (never a collapsed "N tool calls" trail), a failed row in the
/// danger hue, and the final reply as its own bubble below the tools.
/// Screenshot is for eyeball review of the caret rows and ordering.
#[test]
fn screenshot_assistant_transcript_with_tool_rows() {
    use crate::assistant::model::{ToolStatus, Turn, TurnRole};

    let ws = tempfile::tempdir().unwrap();
    let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
        std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
    let mut assistant =
        crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);

    let mut write_tool = Turn::tool("host.files.write", ToolStatus::Succeeded);
    write_tool.input_summary = Some("path: main.py".to_string());
    write_tool.output_preview = Some("{\n  \"ok\": true,\n  \"bytes\": 512\n}".to_string());
    write_tool.detail = Some(
        "--- a/main.py\n+++ b/main.py\n@@ -1,1 +1,2 @@\n-pass\n+print(\"hi\")\n".to_string(),
    );
    let mut check_tool = Turn::tool("plexi.plugin_check", ToolStatus::Succeeded);
    check_tool.input_summary = Some(r#"{"plugin": "guessing-game"}"#.to_string());
    check_tool.output_preview = Some(r#"{"ok": true}"#.to_string());
    let mut failed_tool = Turn::tool("host.build.run — exit 1: mypy error", ToolStatus::Failed);
    failed_tool.input_summary = Some(r#"{"cmd": "plugin check"}"#.to_string());
    // Multi-line output preview (stint 0460): real newlines render as a
    // framed block, so a command's output reads as the lines it printed.
    failed_tool.output_preview = Some(
        "stdout: ✓ manifest — fish-game\n✗ types — mypy found errors:\nmain.py:12: error: \"UiValueChange\" has no attribute \"payload\"\n✗ plugin check failed — 1 error(s)".to_string(),
    );

    assistant.model.turns = vec![
        Turn::now(
            TurnRole::User,
            "Build a simple number guessing game as a Plexi plugin.",
        ),
        Turn::now(
            TurnRole::Assistant,
            "Let me build this for you. Starting with scaffolding the plugin.",
        ),
        write_tool,
        check_tool,
        failed_tool,
        Turn::now(
            TurnRole::Assistant,
            "The Guessing Game plugin is open! Type a number and press Enter.",
        ),
    ];
    // An in-flight tool call so the animated running row (spinner +
    // elapsed seconds, stint 0460) is on the screenshot too.
    assistant.model.streaming.in_flight = true;
    assistant.model.tool_call_started(
        "host.build.run",
        r#"{"args": ["plugin", "check", "fish-game"]}"#,
    );

    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    h.step();
    h.open_assistant_built(assistant, ws.path().to_path_buf());
    h.run_steps(3);
    // Chronological: first segment, each tool row, then the final reply.
    let texts = painted_texts(&mut h);
    let tops: Vec<f32> = [
        "Starting with scaffolding the plugin.",
        "host.files.write",
        "plexi.plugin_check",
        "host.build.run — exit 1",
        "The Guessing Game plugin is open!",
    ]
    .iter()
    .map(|needle| painted_rect(&texts, needle).min.y)
    .collect();
    assert!(
        tops.windows(2).all(|pair| pair[0] < pair[1]),
        "transcript rows out of order: {tops:?}"
    );
    assert!(
        !texts.iter().any(|(_, text)| text.contains("tool calls")),
        "tool rows must never collapse into a summary: {texts:?}"
    );
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// Stint 0451: emoji in an assistant reply must rasterize as monochrome
/// glyphs, not tofu boxes. Before the Noto Emoji fallback was bound in
/// `theme::font_definitions`, none of the bundled fonts covered the emoji
/// planes, so these codepoints drew as empty boxes. Screenshot is for
/// eyeball review — confirm each emoji draws a distinct shape.
#[test]
fn screenshot_assistant_emoji_render() {
    use crate::assistant::model::{Turn, TurnRole};

    let ws = tempfile::tempdir().unwrap();
    let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
        std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
    let mut assistant =
        crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);
    assistant.model.turns = vec![
        Turn {
            role: TurnRole::User,
            text: "show me some emoji".to_string(),
            created_at: "2026-07-18T00:00:00Z".to_string(),
            status: None,
            thoughts: None,
            detail: None,
            input_summary: None,
            output_preview: None,
        },
        Turn {
            role: TurnRole::Assistant,
            // Exact transcript codepoints from stint 0451: U+1F44B U+1F604
            // U+1F6D2 U+2728 U+1F3AE.
            text: "Here you go: 👋 😄 🛒 ✨ 🎮".to_string(),
            created_at: "2026-07-18T00:00:01Z".to_string(),
            status: None,
            thoughts: None,
            detail: None,
            input_summary: None,
            output_preview: None,
        },
    ];

    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    h.step();
    h.open_assistant_built(assistant, ws.path().to_path_buf());
    h.run_steps(3);
    // Tofu means no bound face covers the codepoint; the fallback chain
    // must cover every one at the transcript's proportional face.
    let covered = h.with_app(|app| {
        app.ctx.fonts_mut(|fonts| {
            fonts.has_glyphs(&egui::FontId::proportional(14.0), "👋😄🛒✨🎮")
        })
    });
    assert!(
        covered,
        "an emoji in the reply has no glyph in the font chain"
    );
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

#[test]
fn semantic_label_lookup_is_scoped_to_the_target_pane() {
    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    let workspace = h.workspace_root().to_path_buf();
    let assistant = h
        .open_target(HarnessOpenTarget::Builtin {
            id: "assistant",
            cwd: &workspace,
            args: &[],
        })
        .expect("open Assistant");
    h.step();
    let files = h
        .open_target(HarnessOpenTarget::Builtin {
            id: "file_browser",
            cwd: &workspace,
            args: &[],
        })
        .expect("open File Browser");
    h.run_steps(2);

    // Stint 0424 removed the header bar (which used to carry "Assistant"/
    // the session name); the default footer hint bar's "commands" label
    // is the stable, assistant-only text left to scope against.
    assert!(h.pane_has_label(assistant, "commands"));
    assert!(!h.pane_has_label(files, "commands"));
}

#[test]
fn native_builtin_pane_state_retains_committed_semantics() {
    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    let workspace = h.workspace_root().to_path_buf();
    let assistant = h
        .open_target(HarnessOpenTarget::Builtin {
            id: "assistant",
            cwd: &workspace,
            args: &[],
        })
        .expect("open Assistant");
    let files = h
        .open_target(HarnessOpenTarget::Builtin {
            id: "file_browser",
            cwd: &workspace,
            args: &[],
        })
        .expect("open File Browser");
    h.run_steps(2);

    let (assistant_state, files_state) = h.with_app(|host| {
        let state = |pane_id| {
            host.windows
                .iter()
                .find_map(|window| window.panes.get(&pane_id))
                .and_then(Pane::as_view)
                .map(|pane| pane.semantic_state())
                .expect("builtin pane state")
        };
        (state(assistant), state(files))
    });

    assert_eq!(assistant_state.runtime_kind, "builtin");
    // Stint 0424 removed the header bar (which used to carry "Assistant"
    // as a committed semantic node); the footer hint bar's "commands"
    // label is the stable text left to check committed-semantics against.
    assert!(assistant_state.nodes.iter().any(|node| {
        node.label.as_deref() == Some("commands") || node.value.as_deref() == Some("commands")
    }));
    assert_eq!(files_state.runtime_kind, "builtin");
    assert!(!files_state.nodes.is_empty());
}

fn queued_assistant_permission() -> (tempfile::TempDir, PlexiUiHarness) {
    let ws = tempfile::tempdir().unwrap();
    let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
    h.step();

    let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
        std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
    let mut assistant =
        crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);
    assistant
        .model
        .permission_requested("csv.write_range", r#"{"range": "A1:B2"}"#);
    h.open_assistant_built(assistant, ws.path().to_path_buf());
    h.run_steps(2);

    (ws, h)
}

fn permission_assistant<R>(
    h: &mut PlexiUiHarness,
    f: impl FnOnce(&mut crate::assistant::AssistantView) -> R,
) -> R {
    h.with_app_mut(|app| {
        let id = app.active_focused_pane_id().expect("focused Assistant");
        let pane = app.windows[app.active_window]
            .panes
            .get_mut(&id)
            .unwrap()
            .as_view_mut()
            .unwrap();
        let ViewRuntime::Builtin(view) = &mut pane.runtime else {
            panic!("expected builtin")
        };
        f(view
            .as_any_mut()
            .downcast_mut()
            .expect("expected Assistant"))
    })
}

fn review_permission(h: &mut PlexiUiHarness) {
    assert!(h.harness().query_by_label("Allow once").is_none());
    let review = h.harness().get_by_label("Review permission request").rect();
    click_at(h, review.center());
    // read_response uses the previous layout. Let the bottom panel grow
    // before comparing the focused widget with the accessibility tree.
    h.step();
    h.harness().get_by_label("Allow once");
}

#[test]
fn assistant_permission_requires_fresh_enter() {
    let (ws, mut h) = queued_assistant_permission();
    let audit = crate::assistant::audit::AuditLog::new(ws.path().join("audit.jsonl"));
    let review = h.harness().get_by_label("Review permission request").rect();
    let click = injected_click(&h, review);
    injected(&mut h, click);
    // Hold Enter in the composer across the pointer opening the sheet.
    h.harness().key_down(egui::Key::Enter);
    h.run_steps(2);
    review_permission(&mut h);
    h.harness().key_press(egui::Key::ArrowRight);
    h.run_steps(2);
    h.harness().key_down(egui::Key::Enter);
    h.run_steps(2);
    assert!(
        permission_assistant(&mut h, |a| a.model.pending_permission.is_some()),
        "held Enter answered the request"
    );
    h.harness().key_up(egui::Key::Enter);
    h.run_steps(2);
    h.harness()
        .key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Enter);
    h.run_steps(2);
    injected(&mut h, key_tap(egui::Key::Enter));
    assert!(permission_assistant(&mut h, |a| a
        .model
        .pending_permission
        .is_some()));
    assert!(audit.tail(1).is_empty());
    assert_eq!(
        focused_label(&mut h, &["Allow once"]).as_deref(),
        Some("Allow once")
    );
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    assert!(permission_assistant(&mut h, |a| a
        .model
        .pending_permission
        .is_none()));
    let decisions = audit.tail(2);
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].decision, "allow_once");
}

#[test]
fn assistant_permission_traps_focus_only_during_review() {
    let (_ws, mut h) = queued_assistant_permission();
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::Text("draft".into()));
    h.run_steps(2);
    assert_eq!(
        permission_assistant(&mut h, |a| a.model.composer.clone()),
        "draft"
    );
    review_permission(&mut h);
    let labels = [
        "Allow once",
        "Allow this session",
        "Always allow",
        "Always deny",
        "Deny",
        "UI",
    ];
    assert_eq!(focused_label(&mut h, &labels).as_deref(), Some("Deny"));
    for (reverse, index) in [
        (false, 0),
        (true, 4),
        (true, 3),
        (true, 2),
        (true, 1),
        (true, 0),
        (true, 4),
        (false, 0),
    ] {
        tab(&mut h, reverse);
        let focused = focused_label(&mut h, &labels);
        h.harness().key_press(egui::Key::Space);
        h.run_steps(2);
        assert!(
            !h.with_app(|app| app.show_ui_gallery),
            "Space opened the toolbar gallery after Tab focused {focused:?}"
        );
        assert_eq!(focused.as_deref(), Some(labels[index]));
        assert_eq!(
            focused_label(&mut h, &labels).as_deref(),
            Some(labels[index])
        );
    }
    for (key, expected) in [
        (egui::Key::ArrowLeft, "Deny"),
        (egui::Key::ArrowUp, "Deny"),
        (egui::Key::ArrowRight, "Allow once"),
        (egui::Key::ArrowDown, "Allow once"),
    ] {
        h.harness().key_press(key);
        h.run_steps(2);
        assert_eq!(focused_label(&mut h, &labels).as_deref(), Some(expected));
    }
    h.harness().key_press(egui::Key::Escape);
    h.run_steps(2);
    h.harness()
        .input_mut()
        .events
        .push(egui::Event::Text(" text".into()));
    h.run_steps(2);
    assert_eq!(
        permission_assistant(&mut h, |a| a.model.composer.clone()),
        "draft text"
    );
    review_permission(&mut h);
    assert_eq!(focused_label(&mut h, &labels).as_deref(), Some("Deny"));
}

#[test]
fn assistant_permission_sheet_renders() {
    let (_ws, mut h) = queued_assistant_permission();
    review_permission(&mut h);

    let assistant_panes = h.with_app(|app| {
        app.windows[app.active_window]
            .panes
            .values()
            .filter(|p| {
                p.as_view()
                    .map(|a| a.runtime.type_id() == "assistant")
                    .unwrap_or(false)
            })
            .count()
    });
    assert_eq!(assistant_panes, 1, "assistant pane should be open");
    h.save_screenshot(&evidence_png!()).expect("render failed");
    println!("Screenshot saved to {}", evidence_png!());

    let allow = h.harness().get_by_label("Allow once").rect();
    let click = injected_click(&h, allow);
    injected(&mut h, click);
    assert!(permission_assistant(&mut h, |a| a
        .model
        .pending_permission
        .is_some()));
    click_at(&mut h, allow.center());
    assert!(permission_assistant(&mut h, |a| a
        .model
        .pending_permission
        .is_none()));
}

/// Seeded transcript (user bubble right, assistant plain left) with the
/// slash-command picker open above the bottom-pinned composer.
#[test]
fn assistant_transcript_and_picker_render() {
    let ws = tempfile::tempdir().unwrap();
    let mut h = PlexiUiHarness::new_sized(1280.0, 900.0);
    h.step();

    let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
        std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
    let mut assistant =
        crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);
    let turn = |role, text: &str| crate::assistant::model::Turn {
        role,
        text: text.to_string(),
        created_at: "2026-06-12T00:00:00Z".to_string(),
        status: None,
        thoughts: None,
        detail: None,
        input_summary: None,
        output_preview: None,
    };
    assistant.model.turns = vec![
        turn(
            crate::assistant::model::TurnRole::User,
            "Summarize the open PRs for this repo, please.",
        ),
        turn(
            crate::assistant::model::TurnRole::Assistant,
            "There are **3 open PRs**:\n\n\
                 - [#2224](https://github.com/x/x/pull/2224) overhauls the assistant UI\n\
                 - #2220 fixes `IPC` socket recovery\n\
                 - #2218 regenerates docs",
        ),
        turn(crate::assistant::model::TurnRole::User, "Thanks!"),
        // A tool row carrying a file-edit diff payload (stint 0421) —
        // exercises draw_diff_block through the real transcript path.
        crate::assistant::model::Turn {
            status: Some(crate::assistant::model::ToolStatus::Succeeded),
            detail: Some(
                "--- a/main.py\n+++ b/main.py\n@@ -1,2 +1,2 @@\n-count = 0\n+count = 5\n print(count)\n"
                    .to_string(),
            ),
            ..turn(crate::assistant::model::TurnRole::Tool, "host.files.edit")
        },
    ];
    assistant.model.composer = "/".to_string();
    h.open_assistant_built(assistant, ws.path().to_path_buf());
    h.run_steps(10);
    // A bare "/" opens the command picker over the seeded transcript,
    // listing the built-in commands as ListRows.
    let texts = painted_texts(&mut h);
    painted_rect(&texts, "/help");
    assert_layout_surface(&h, "list");
    painted_rect(&texts, "Summarize the open PRs for this repo, please.");
    h.save_screenshot(&evidence_png!()).expect("render failed");
}

/// Stint 2134: replies to the same "echo hello" request must render at their
/// natural width; the bubble was sized from the raw markdown source, so a
/// fenced or inline-code reply measured only the narrow backticks and the
/// rendered `hello` wrapped one character per line.
#[test]
fn screenshot_assistant_short_replies_keep_natural_width() {
    use crate::assistant::model::{Turn, TurnRole};

    const REPLIES: [&str; 5] = [
        "Command output: hello",
        "Command output: hello",
        "```\nhello\n```",
        "`hello`",
        "**hello**",
    ];
    let ws = tempfile::tempdir().unwrap();
    let row = |role: TurnRole, text: &str, at: String| Turn {
        role,
        text: text.to_string(),
        created_at: at,
        status: None,
        thoughts: None,
        detail: None,
        input_summary: None,
        output_preview: None,
    };
    let mut turns = Vec::new();
    for (i, reply) in REPLIES.iter().enumerate() {
        let at = |n: usize| format!("2026-12-08T00:00:{:02}Z", i * 3 + n);
        turns.push(row(
            TurnRole::User,
            "run the shell command: echo hello",
            at(0),
        ));
        let mut tool = row(TurnRole::Tool, "host.shell.run", at(1));
        tool.status = Some(crate::assistant::model::ToolStatus::Succeeded);
        tool.input_summary = Some("{command: echo hello}".to_string());
        tool.output_preview = Some("hello".to_string());
        turns.push(tool);
        turns.push(row(TurnRole::Assistant, reply, at(2)));
    }

    for (width, height) in [(800.0, 600.0), (1280.0, 800.0)] {
        let mut h = PlexiUiHarness::new_sized(width, height);
        h.step();
        let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
            std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
        let mut assistant =
            crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);
        assistant.model.turns = turns.clone();
        h.open_assistant_built(assistant, ws.path().to_path_buf());
        h.run_steps(3);
        let line = painted_rect(&painted_texts(&mut h), "run the shell command").height();
        h.save_screenshot(&evidence_png!(format!("{width}x{height}")))
            .expect("render failed");
        let wrapped: Vec<_> = painted_texts(&mut h)
            .into_iter()
            .filter(|(rect, text)| text.trim() == "hello" && rect.height() > line * 1.5)
            .collect();
        assert!(
            wrapped.is_empty(),
            "short reply wrapped narrower than its text at {width}x{height} \
             (one line is {line:.1}px tall): {wrapped:?}"
        );
    }
}

/// Stint 2161: a reply's code block and the composer read cleanly in a
/// light and a dark preset.
#[test]
fn screenshot_assistant_code_block_and_composer_light_and_dark() {
    use crate::assistant::model::{Turn, TurnRole};

    let row = |role: TurnRole, text: &str| Turn {
        role,
        text: text.to_string(),
        created_at: "2026-12-08T00:00:00Z".to_string(),
        status: None,
        thoughts: None,
        detail: None,
        input_summary: None,
        output_preview: None,
    };
    for theme in ["plexi-day", "plexi-night"] {
        let ws = tempfile::tempdir().unwrap();
        let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
        h.with_app_mut(|app| {
            let cfg = crate::ui::theme::preset_colors(theme).unwrap();
            app.colors = crate::ui::theme::Colors::from_config(&cfg);
            app.theme = crate::ui::theme::terminal_theme(
                &cfg,
                crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
            );
            crate::ui::theme::setup_style(&app.ctx, &app.colors);
        });
        h.step();
        let broker: std::sync::Arc<dyn crate::plexi_ai::broker::AiBroker> =
            std::sync::Arc::new(crate::plexi_ai::broker::LiveAiBroker::new(None));
        let mut assistant =
            crate::assistant::AssistantView::new(ws.path().to_path_buf(), broker, ws.path(), 1);
        assistant.model.turns = vec![
            row(TurnRole::User, "How do I list the files here?"),
            row(
                TurnRole::Assistant,
                "Run this in the pane:\n\n```sh\nls -la src/\n```\n\nIt also accepts `--color`.",
            ),
        ];
        assistant.model.composer = "Thanks, and hidden files?".to_string();
        h.open_assistant_built(assistant, ws.path().to_path_buf());
        h.run_steps(3);
        let texts = painted_texts(&mut h);
        painted_rect(&texts, "ls -la src/");
        h.save_screenshot(&evidence_png!(&format!("_{theme}")))
            .expect("render failed");
    }
}

/// Stint 2187: Cmd+Ctrl+A splits the Assistant to the right of the open pane.
#[test]
fn screenshot_assistant_opens_beside_the_pane() {
    let _channel = crate::config::set_test_channel("alpha");
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    for theme in ["plexi-dawn", "plexi-dusk"] {
        let mut h = PlexiUiHarness::new_sized(1200.0, 720.0);
        add_focused_pane(&mut h);
        h.with_app_mut(|app| {
            let cfg = crate::ui::theme::preset_colors(theme).unwrap();
            app.colors = crate::ui::theme::Colors::from_config(&cfg);
            app.theme = crate::ui::theme::terminal_theme(
                &cfg,
                crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
            );
            crate::ui::theme::setup_style(&app.ctx, &app.colors);
            let ctx = app.ctx.clone();
            app.dispatch_host_action(crate::host::keys::Action::OpenAssistant, &ctx);
        });
        h.run_steps(3);
        let path = evidence_png!(&format!("_{theme}"));
        h.save_screenshot(&path).expect("render failed");
        println!("Screenshot saved to {path}");
    }
}

/// A real pointer press and release at `pos`, each in its own frame.
fn click_at(h: &mut PlexiUiHarness, pos: egui::Pos2) {
    for pressed in [true, false] {
        h.harness().input_mut().events.extend([
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        h.step();
    }
    h.run_steps(2);
}

/// Stint 2135: recorded Pi tool calls render as collapsible traces. A
/// successful call starts closed and opens on click to its input and
/// output; a failed call starts open.
#[test]
fn screenshot_pi_tool_traces_open_on_click_light_and_dark() {
    for theme in ["plexi-day", "plexi-night"] {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
        h.with_app_mut(|app| {
            let cfg = crate::ui::theme::preset_colors(theme).unwrap();
            app.colors = crate::ui::theme::Colors::from_config(&cfg);
            app.theme = crate::ui::theme::terminal_theme(
                &cfg,
                crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
            );
            crate::ui::theme::setup_style(&app.ctx, &app.colors);
            // A context with a kept mode gets no trust offer over the transcript.
            let context = app.windows[app.active_window].context_id;
            app.assistant_tool_modes
                .insert(context, crate::config::AssistantToolMode::Ask);
        });
        let context_id = h.with_app(|app| app.windows[app.active_window].context_id);
        let mut assistant = crate::assistant::AssistantView::new_pi(
            workspace.path().into(),
            profile.path(),
            context_id,
        );
        assistant.seed_pi_tool_traces();
        h.open_assistant_built(assistant, workspace.path().into());
        h.run_steps(4);

        let texts = painted_texts(&mut h);
        painted_rect(&texts, "path: missing.txt");
        painted_rect(&texts, "ENOENT: no such file or directory");
        assert!(
            !texts.iter().any(|(_, text)| text.contains("path: notes.txt")),
            "the successful trace must start closed: {texts:?}"
        );
        h.save_screenshot(&evidence_png!(&format!("_closed_{theme}")))
            .expect("render failed");

        let header = painted_rect(&texts, "✓ read");
        click_at(&mut h, header.center());
        let texts = painted_texts(&mut h);
        painted_rect(&texts, "path: notes.txt");
        painted_rect(&texts, "alpha");
        h.save_screenshot(&evidence_png!(&format!("_open_{theme}")))
            .expect("render failed");
    }
}

/// Stint 2120: the first open in a context offers Trust this context, and the
/// mode control in the header shows the context's mode. Both themes.
#[test]
fn screenshot_pi_assistant_trust_offer_and_mode_control() {
    for theme in ["catppuccin-latte", "plexi-night"] {
        for trusted in [false, true] {
            let profile = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let mut h = PlexiUiHarness::new_sized(1000.0, 720.0);
            h.with_app_mut(|app| {
                let cfg = crate::ui::theme::preset_colors(theme).unwrap();
                app.colors = crate::ui::theme::Colors::from_config(&cfg);
                crate::ui::theme::setup_style(&app.ctx, &app.colors);
                let context = app.windows[app.active_window].context_id;
                if trusted {
                    app.assistant_tool_modes
                        .insert(context, crate::config::AssistantToolMode::TrustContext);
                }
            });
            let context_id = h.with_app(|app| app.windows[app.active_window].context_id);
            let mut assistant = crate::assistant::AssistantView::new_pi(
                workspace.path().into(),
                profile.path(),
                context_id,
            );
            assistant
                .model
                .turns
                .push(crate::assistant::model::Turn::now(
                    crate::assistant::model::TurnRole::User,
                    "Run the tests and fix what fails.",
                ));
            h.open_assistant_built(assistant, workspace.path().into());
            h.run_steps(6);
            let texts = painted_texts(&mut h);
            painted_rect(&texts, "Tool calls");
            if trusted {
                painted_rect(&texts, "Trust this context");
                assert!(!texts.iter().any(|(_, text)| text == "Trust this context?"));
            } else {
                painted_rect(&texts, "Trust this context?");
                painted_rect(&texts, "Keep asking");
                painted_rect(&texts, "Ask");
            }
            let shot = if trusted {
                "mode_control"
            } else {
                "trust_offer"
            };
            h.save_screenshot(&evidence_png!(&format!("_{shot}_{theme}")))
                .unwrap();
        }
    }
}

// A solo builtin returning None skips the title bar altogether. Reserve the
// same band without a picker so the real name bar gets its full width.
struct TitleOnly(crate::assistant::AssistantView);

impl crate::app::view_trait::View for TitleOnly {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        &mut self.0
    }

    fn type_id(&self) -> &'static str {
        self.0.type_id()
    }

    fn display_name(&self) -> String {
        self.0.display_name()
    }

    fn show_assistant_tool_mode(&mut self, mode: Option<crate::config::AssistantToolMode>) {
        self.0.show_assistant_tool_mode(mode);
    }

    fn pane_header(
        &mut self,
        ui: &mut egui::Ui,
        _: &crate::app::view_trait::ViewRenderContext<'_>,
        _: usize,
        _: Option<&plexi_protocol::AgentState>,
        _: bool,
    ) -> Option<egui::Rect> {
        let size = egui::vec2(ui.available_width(), crate::ui::style::PANE_HEADER_HEIGHT);
        Some(ui.allocate_space(size).1)
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &crate::app::view_trait::ViewRenderContext<'_>) {
        self.0.ui(ui, ctx);
    }
}

enum HeaderCase {
    Normal,
    Overlay,
    Attention,
    AttentionWithoutPicker,
}

fn tool_header_fixture(width: f32, theme: &str, tabbed: bool, case: HeaderCase) -> PlexiUiHarness {
    use crate::assistant::model::{Turn, TurnRole};
    let mut h = PlexiUiHarness::new_sized(width, 520.0);
    h.step();
    let sibling = tabbed.then(|| add_focused_pane(&mut h));
    let context = h.with_app_mut(|app| {
        app.sidebar_visible = false;
        app.colors =
            crate::ui::theme::Colors::from_config(&crate::ui::theme::preset_colors(theme).unwrap());
        crate::ui::theme::setup_style(&app.ctx, &app.colors);
        let context = app.windows[app.active_window].context_id;
        app.assistant_tool_modes
            .insert(context, crate::config::AssistantToolMode::TrustContext);
        context
    });
    let workspace = h.workspace.path().to_path_buf();
    let mut assistant =
        crate::assistant::AssistantView::new_pi(workspace.clone(), &workspace, context);
    assistant.model.turns = vec![
        Turn::now(TurnRole::User, "What changed in the notes editor?"),
        Turn::now(TurnRole::Assistant, "Search now wraps to the first match. Press Escape to close the search bar and return to your note."),
    ];
    assistant.model.composer = "And what about shortcuts?".into();
    if matches!(case, HeaderCase::Overlay) {
        assistant
            .model
            .open_model_picker("default".into(), vec!["default".into()], vec![]);
    }
    if matches!(case, HeaderCase::AttentionWithoutPicker) {
        h.with_app_mut(|app| {
            app.open_builtin_view_pane(
                Box::new(TitleOnly(assistant)),
                crate::app::permissions::PluginPermissions::builtin(),
                workspace,
                None,
                Some("split_v"),
                None,
            );
        });
    } else {
        h.open_assistant_built(assistant, workspace);
    }
    h.with_app_mut(|app| {
        let id = app.active_focused_pane_id().unwrap();
        let win = &mut app.windows[app.active_window];
        if matches!(
            case,
            HeaderCase::Attention | HeaderCase::AttentionWithoutPicker
        ) {
            win.panes
                .get_mut(&id)
                .unwrap()
                .set_agent(Some(plexi_protocol::PaneAgentState {
                    pane_id: id,
                    state: plexi_protocol::AgentState::NeedsYou,
                    agent: "fixture".into(),
                    detail: None,
                    session_id: None,
                }));
        }
        if let Some(sibling) = sibling {
            let a = win.tree.tiles.find_pane(&id).unwrap();
            let b = win.tree.tiles.find_pane(&sibling).unwrap();
            win.tree.root = Some(win.tree.tiles.insert_tab_tile(vec![a, b]));
            win.focused_pane = Some(a);
        }
    });
    h.run_steps(6);
    h
}

#[test]
fn assistant_tool_header_retains_narrow_attention() {
    let mut missing = Vec::new();
    for theme in ["plexi-dawn", "plexi-dusk"] {
        for (kind, tabbed) in [("solo", false), ("tabs", true)] {
            for (variant, case) in [
                ("baseline", HeaderCase::AttentionWithoutPicker),
                ("picker", HeaderCase::Attention),
            ] {
                let mut h = tool_header_fixture(360.0, theme, tabbed, case);
                let texts = painted_texts(&mut h);
                let mut bar = h.with_app(|app| {
                    app.visible_pane_rect(app.active_focused_pane_id().unwrap())
                        .unwrap()
                });
                bar.set_height(crate::ui::style::PANE_HEADER_HEIGHT);
                let picker = variant == "picker";
                let label = format!("{kind}_{theme}_{variant}");
                h.save_screenshot(&evidence_png!(format!("_{label}")))
                    .unwrap();
                assert_layout_surface(&h, "pane_header");
                let count = |name: &str| texts.iter().filter(|(_, text)| text == name).count();
                assert_eq!(count("Tool calls"), usize::from(picker), "{label}");
                if picker {
                    assert_layout_surface(&h, "pane_header_control");
                }
                let badges = count("NEEDS YOU");
                println!("{label} NEEDS YOU={badges}");
                if picker && badges == 0 {
                    missing.push(label);
                    continue;
                }
                assert_eq!(badges, 1, "{label}: {texts:?}");
                let attention = painted_rect(&texts, "NEEDS YOU");
                assert!(bar.contains_rect(attention), "{label}: {attention:?}");
                if picker {
                    bar.set_height(2.0 * crate::ui::style::PANE_HEADER_HEIGHT);
                    for name in ["Tool calls", "Trust this context"] {
                        let rect = painted_rect(&texts, name);
                        assert!(
                            bar.contains_rect(rect) && !attention.intersects(rect),
                            "{label}"
                        );
                    }
                }
            }
        }
    }
    assert!(missing.is_empty(), "selector hid NEEDS YOU: {missing:?}");
}

#[test]
fn assistant_tool_header_placement() {
    for theme in ["plexi-dawn", "plexi-dusk"] {
        for (width, tabbed) in [(900.0, false), (360.0, false), (900.0, true), (360.0, true)] {
            let attention = tabbed || width == 900.0;
            let case = if attention {
                HeaderCase::Attention
            } else {
                HeaderCase::Normal
            };
            let mut h = tool_header_fixture(width, theme, tabbed, case);
            let tile = h.with_app(|app| {
                app.visible_pane_rect(app.active_focused_pane_id().unwrap())
                    .unwrap()
            });
            let mut bar = tile;
            let rows = if tabbed && width < 400.0 { 2.0 } else { 1.0 };
            bar.set_height(rows * crate::ui::style::PANE_HEADER_HEIGHT);
            let texts = painted_texts(&mut h);
            for label in ["Tool calls", "Trust this context"] {
                let hits: Vec<_> = texts.iter().filter(|(_, text)| text == label).collect();
                assert_eq!(hits.len(), 1, "{label}: {texts:?}");
                assert!(
                    bar.contains_rect(hits[0].0),
                    "{label} at {:?} outside header {bar:?}",
                    hits[0].0
                );
            }
            assert_layout_surface(&h, "pane_header");
            assert_layout_surface(&h, "pane_header_control");
            let kind = if tabbed { "tabs" } else { "solo" };
            h.save_screenshot(&evidence_png!(format!("_{width}_{kind}_{theme}")))
                .unwrap();
            if attention {
                let attention = painted_rect(&texts, "NEEDS YOU");
                assert!(bar.contains_rect(attention));
                assert!(!attention.intersects(painted_rect(&texts, "Tool calls")));
            }
            if tabbed {
                click_at(&mut h, painted_rect(&texts, "Test App").center());
                assert!(!painted_texts(&mut h)
                    .iter()
                    .any(|(_, text)| text == "Tool calls"));
            }
        }
    }
}

#[test]
fn assistant_tool_header_refuses_under_overlay() {
    let mut h = tool_header_fixture(900.0, "plexi-dusk", false, HeaderCase::Overlay);
    let texts = painted_texts(&mut h);
    painted_rect(&texts, "Model");
    click_at(&mut h, painted_rect(&texts, "Trust this context").center());
    assert!(!painted_texts(&mut h)
        .iter()
        .any(|(_, text)| text == "Full auto"));
    painted_rect(&painted_texts(&mut h), "Model");
}

#[test]
fn assistant_tool_header_is_inert_under_pi_approval_and_host_palette() {
    let assert_inert = |h: &PlexiUiHarness| {
        h.with_app(|app| {
            let reports = crate::ui::layout_report::snapshot(&app.ctx);
            let picker = reports
                .iter()
                .find(|r| r.surface == "pane_header_control")
                .unwrap();
            assert_eq!(picker.actions.len(), 1);
            assert!(picker.actions[0].inactive);
        });
    };
    with_pi_approval_fixture(|h| {
        review_permission(h);
        painted_rect(&painted_texts(h), "Allow write?");
        assert_inert(h);
    });
    let mut h = tool_header_fixture(900.0, "plexi-dusk", false, HeaderCase::Normal);
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::P);
    h.run_steps(5);
    assert!(h.with_app(|app| app.command_palette_open()));
    assert_inert(&h);
}

#[test]
fn assistant_tool_header_routes_physical_and_rejects_injected_choice() {
    use crate::config::AssistantToolMode::{Ask, TrustContext};
    for (width, tabbed, theme, synthetic) in [
        (900.0, false, "plexi-dusk", true),
        (900.0, false, "plexi-dusk", false),
        (360.0, false, "plexi-dusk", true),
        (360.0, false, "plexi-dusk", false),
        (360.0, true, "plexi-dawn", true),
        (360.0, true, "plexi-dawn", false),
    ] {
        let case = if width == 360.0 {
            HeaderCase::Attention
        } else {
            HeaderCase::Normal
        };
        let mut h = tool_header_fixture(width, theme, tabbed, case);
        let pane = h.with_app(|app| app.active_focused_pane_id().unwrap());
        let trigger = painted_rect(&painted_texts(&mut h), "Trust this context");
        click_at(&mut h, trigger.center());
        let menu = painted_texts(&mut h);
        painted_rect(&menu, "Full auto");
        let pos = painted_rect(&menu, "Ask").center();
        if synthetic {
            for pressed in [true, false] {
                injected(
                    &mut h,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        } else {
            h.save_screenshot(&evidence_png!(format!("_{width}_{theme}")))
                .unwrap();
            click_at(&mut h, pos);
        }
        h.run_steps(3);
        let mode =
            h.with_app(|app| app.assistant_tool_modes[&app.windows[app.active_window].context_id]);
        assert_eq!(mode, if synthetic { TrustContext } else { Ask });
        assert_eq!(h.with_app(|app| app.active_focused_pane_id()), Some(pane));
        assert!(!painted_texts(&mut h)
            .iter()
            .any(|(_, text)| text == "Full auto"));
        painted_rect(&painted_texts(&mut h), "And what about shortcuts?");
    }
}
