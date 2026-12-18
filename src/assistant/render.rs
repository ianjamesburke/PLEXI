//! egui rendering for the host Assistant pane: header bar, transcript,
//! streaming row, slash-command picker, and multiline composer. Pure view
//! over `AssistantModel` — all state transitions go back through the model.
//!
//! Layout: the composer (plus permission sheet and hint bar) lives in a
//! content-sized bottom panel so it stays glued to the pane's bottom edge.
//! The slash-command picker is a floating `Area` popup anchored to the top
//! edge of the composer — it grows and shrinks upward without resizing the
//! panel or the transcript, so filtering never shifts surrounding layout.
//! Enter/Tab/arrow keys are consumed *before* the composer TextEdit renders,
//! so completion and submit never flash an intermediate buffer state.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use egui::RichText;

use crate::ui::button::{ButtonKind, KitButton};
use crate::ui::hints::{HintBar, HintGroup};
use crate::ui::list::ListRow;
use crate::ui::style;
use crate::ui::text_field::TextArea;
use crate::ui::theme::Colors;
use crate::ui::transcript::Transcript;

use crate::broker::Decision;

use super::commands;

/// Stable accessibility label for a chess-style `move` field in a tool summary.
fn move_label(summary: &str) -> Option<String> {
    let mv = if let Some(start) = summary.find("move: ") {
        let rest = &summary[start + "move: ".len()..];
        let end = rest.find([',', '}', '\n']).unwrap_or(rest.len());
        rest[..end].trim().trim_matches('"').to_string()
    } else {
        let start = summary.find("\"move\"")?;
        let rest = summary[start + "\"move\"".len()..].trim_start();
        let rest = rest.strip_prefix(':')?.trim_start();
        let rest = rest.strip_prefix('"')?;
        let end = rest.find('"')?;
        rest[..end].to_string()
    };
    if mv.is_empty() {
        None
    } else {
        Some(format!("move {mv}"))
    }
}
use super::model::{
    AssistantModel, AssistantOverlay, CompactionState, PermissionChoice, ToolStatus, TurnRole,
};

/// Braille beat shared by every animated activity row (running tool,
/// tool-call generation). Keyed to wall clock at 100ms per frame.
const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// What the composer asked the pane shell to do this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerEvent {
    Submit,
    /// The user decided the pending permission sheet.
    Permission(PermissionChoice),
    /// Open the Permissions plugin from a denied tool row.
    ReviewPermissions,
    /// Enter pressed in an open picker/manager overlay: apply the selection.
    OverlayConfirm,
    /// The person chose a Pi tool mode in the mode control.
    ToolMode(crate::config::AssistantToolMode),
}

/// The mode control's label for each Pi tool mode.
pub(crate) fn tool_mode_label(mode: crate::config::AssistantToolMode) -> &'static str {
    use crate::config::AssistantToolMode::{Ask, FullAuto, TrustContext};
    match mode {
        Ask => "Ask",
        TrustContext => "Trust this context",
        FullAuto => "Full auto",
    }
}

/// Row label for a permission decision — "block" reads clearer than "deny" in
/// the manager (matches the Space-cycle affordance).
fn decision_label(decision: Decision) -> &'static str {
    match decision {
        Decision::Allow => "allow",
        Decision::Ask => "ask",
        Decision::Deny => "block",
    }
}

/// Which edge of the transcript a chat bubble anchors to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BubbleSide {
    /// Assistant replies and the streaming row — grow from the left edge.
    Left,
    /// User messages — pinned to the right edge, iMessage/Slack-style.
    Right,
}

/// Stateless renderer for the Assistant pane.
pub struct AssistantRenderer;

struct TurnRenderContext<'a> {
    md_cache: &'a mut egui_commonmark::CommonMarkCache,
    text_cache: &'a mut MarkdownTextCache,
    conversation_id: &'a str,
    colors: &'a Colors,
    show_thoughts: bool,
    selectable_transcript: bool,
}

#[derive(Default)]
pub(crate) struct MarkdownTextCache {
    softened_by_turn: HashMap<u64, CachedMarkdownText>,
}

struct CachedMarkdownText {
    source_len: usize,
    softened: String,
}

impl MarkdownTextCache {
    fn softened_turn_text<'a>(
        &'a mut self,
        conversation_id: &str,
        turn_index: usize,
        turn: &super::model::Turn,
    ) -> &'a str {
        let key = Self::turn_key(conversation_id, turn_index, turn);
        let entry = self
            .softened_by_turn
            .entry(key)
            .or_insert_with(|| CachedMarkdownText {
                source_len: 0,
                softened: String::new(),
            });
        if entry.source_len != turn.text.len() {
            entry.source_len = turn.text.len();
            entry.softened = crate::ui::markdown::harden_soft_breaks(&turn.text);
        }
        &entry.softened
    }

    fn turn_key(conversation_id: &str, turn_index: usize, turn: &super::model::Turn) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        conversation_id.hash(&mut hasher);
        turn_index.hash(&mut hasher);
        turn.created_at.hash(&mut hasher);
        match turn.role {
            TurnRole::User => 0_u8,
            TurnRole::Assistant => 1,
            TurnRole::Tool => 2,
            TurnRole::Error => 3,
            TurnRole::Event => 4,
            TurnRole::Command => 5,
            TurnRole::Local => 6,
        }
        .hash(&mut hasher);
        hasher.finish()
    }
}

impl AssistantRenderer {
    /// Composer grows until it reaches this fraction of the pane height, then
    /// scrolls — generous on purpose so long drafts get room to breathe.
    const COMPOSER_MAX_FRACTION: f32 = 0.75;
    /// Chat bubbles cap at this fraction of the transcript width.
    const BUBBLE_MAX_FRACTION: f32 = 0.72;

    pub fn draw(
        ui: &mut egui::Ui,
        model: &mut AssistantModel,
        md_cache: &mut egui_commonmark::CommonMarkCache,
        text_cache: &mut MarkdownTextCache,
        colors: &Colors,
        host_pane_id: u64,
        tool_mode: Option<crate::config::AssistantToolMode>,
    ) -> Option<ComposerEvent> {
        // Match the terminal/editor surface, not the darker plugin-pane base
        // fill — the assistant is host chrome, same as the scratchpad.
        ui.painter()
            .rect_filled(ui.available_rect_before_wrap(), 0.0, colors.terminal_bg);
        ui.visuals_mut().extreme_bg_color = colors.terminal_bg;

        // Egui ids are salted by the pane's own ui id — NOT the conversation
        // id. A conversation-salted id would reset the bottom panel's stored
        // height on /new and /clear, making the composer visibly re-converge
        // (flash) the moment the conversation switches.
        let pane_id = ui.id();
        let te_id = pane_id.with("assistant_composer");
        // The composer is this pane's default text surface: the post-frame
        // reconciler (stint 0429) grants it egui focus while the pane owns
        // input and surrenders it the moment ownership moves elsewhere.
        crate::ui::focus::register_default_text_surface(
            ui.ctx(),
            crate::ui::focus::SurfaceKey::Pane(host_pane_id),
            te_id,
        );

        // Picker shows up to 10 command rows, clamped so it never overruns
        // the transcript area in a short pane (but always fits at least 3).
        let total_h = ui.available_rect_before_wrap().height();
        let picker_max_h =
            (style::LIST_ROW_H * 10.0).min((total_h * 0.8).max(style::LIST_ROW_H * 3.0));
        let mut event = None;
        let mut composer_rect = None;

        // Bottom-anchored, content-sized: composer pinned to the pane bottom.
        // Stable height (composer + hints only) — the picker floats above it.
        egui::Panel::bottom(pane_id.with("assistant_bottom"))
            .show_separator_line(false)
            .frame(egui::Frame::new().inner_margin(egui::Margin {
                left: style::SPACE_MD as i8,
                right: style::SPACE_MD as i8,
                top: style::SPACE_XS as i8,
                bottom: style::SPACE_SM as i8,
            }))
            .show_inside(ui, |ui| {
                // Keys first: Enter/Tab/arrows must be consumed before the
                // TextEdit processes input, or completion renders a one-frame
                // stale buffer (the autocomplete "glitch"). While the
                // permission sheet or an overlay is open, it owns navigation
                // keys and the composer stays inert. The sheet takes
                // priority over the overlay — a permission ask can interrupt
                // an open overlay's underlying turn.
                let permission_pending = model.pending_permission.is_some();
                if permission_pending {
                    if let Some(perm_event) = Self::handle_permission_keys(ui, model) {
                        event = Some(perm_event);
                    }
                } else if model.overlay_active() {
                    if let Some(overlay_event) = Self::handle_overlay_keys(ui, model) {
                        event = Some(overlay_event);
                    }
                } else if let Some(key_event) = Self::handle_composer_keys(ui, model, te_id) {
                    event = Some(key_event);
                }
                if let Some(choice) = Self::draw_permission_sheet(ui, model, colors) {
                    event = Some(ComposerEvent::Permission(choice));
                }
                composer_rect = Some(Self::draw_composer(
                    ui,
                    model,
                    te_id,
                    colors,
                    total_h * Self::COMPOSER_MAX_FRACTION,
                ));
                if permission_pending {
                    HintBar::new(&[
                        HintGroup::new(&["\u{21e5}"], "navigate"),
                        HintGroup::new(&["\u{21b5}"], "confirm"),
                        HintGroup::new(&["Esc"], "deny"),
                    ])
                    .show(ui, colors);
                } else if model.overlay_active() {
                    let mut hints = vec![
                        HintGroup::new(&["\u{2191}", "\u{2193}"], "navigate"),
                        HintGroup::new(&["\u{21b5}"], "confirm"),
                        HintGroup::new(&["Esc"], "cancel"),
                    ];
                    if matches!(model.overlay, AssistantOverlay::PermissionsManager { .. }) {
                        hints.push(HintGroup::new(&["Space"], "cycle"));
                    }
                    HintBar::new(&hints).show(ui, colors);
                } else {
                    let mut hints = vec![
                        HintGroup::new(&["\u{21b5}"], "send"),
                        HintGroup::new(&["\u{21e7}", "\u{21b5}"], "newline"),
                        HintGroup::new(&["/"], "commands"),
                    ];
                    if model.streaming.in_flight {
                        hints.push(HintGroup::new(&["Esc"], "stop"));
                    }
                    HintBar::new(&hints).show(ui, colors);
                }
                if let Some(mut mode) = tool_mode {
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        crate::ui::typography::caption(ui, "Tool calls", colors);
                        let changed = crate::ui::dropdown::select_value(
                            ui,
                            pane_id.with("assistant_tool_mode"),
                            tool_mode_label(mode),
                            &mut mode,
                            || {
                                use crate::config::AssistantToolMode::{
                                    Ask, FullAuto, TrustContext,
                                };
                                [Ask, TrustContext, FullAuto]
                                    .map(|mode| (mode, tool_mode_label(mode)))
                            },
                            colors,
                        )
                        .changed();
                        if changed {
                            event = Some(ComposerEvent::ToolMode(mode));
                        }
                    });
                }
            });

        let mut transcript_event = None;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new().inner_margin(egui::Margin::symmetric(style::SPACE_MD as i8, 0)),
            )
            .show_inside(ui, |ui| {
                transcript_event = Self::draw_transcript(ui, model, md_cache, text_cache, colors);
            });
        if event.is_none() {
            event = transcript_event;
        }

        if let Some(rect) = composer_rect {
            if model.overlay_active() {
                Self::draw_overlay_popup(ui, model, pane_id, colors, rect, picker_max_h);
            } else if model.picker_active() {
                Self::draw_picker_popup(ui, model, te_id, pane_id, colors, rect, picker_max_h);
            }
        }

        event
    }

    fn draw_transcript(
        ui: &mut egui::Ui,
        model: &AssistantModel,
        md_cache: &mut egui_commonmark::CommonMarkCache,
        text_cache: &mut MarkdownTextCache,
        colors: &Colors,
    ) -> Option<ComposerEvent> {
        // Native cross-widget text selection: a drag started in one bubble must
        // extend through the gaps into the next, so the user can copy a span
        // across several messages. egui's multi-widget selection is already on
        // by default; the only thing that breaks it here is the scroll area
        // stealing the drag in the inter-bubble margins — `drag_to_scroll(false)`
        // hands those drags to the selection instead. Wheel and the scrollbar
        // still scroll.
        ui.style_mut().interaction.selectable_labels = true;
        ui.style_mut().interaction.multi_widget_text_select = true;
        egui::ScrollArea::vertical()
            .id_salt("assistant_transcript")
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource {
                drag: false,
                ..Default::default()
            })
            // Follow new content (streamed chunks, command output) whenever
            // the view is already at the bottom; egui releases the stick as
            // soon as the user scrolls up to read history.
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.add_space(style::SPACE_SM);
                let enabled = crate::release::feature_enabled(
                    crate::release::ReleaseFeature::AssistantTranscript,
                );
                let mut transcript = enabled.then(|| Transcript::begin(ui, &model.conversation_id));
                // The in-flight turn renders at its anchor — right after the
                // message that started it — so rows appended mid-turn
                // (slash-view output, queued messages) appear below it, in
                // the position the committed reply will land in.
                Self::forward_selection_wheel_scroll(ui);
                let anchor = model
                    .turn_anchor
                    .unwrap_or(model.turns.len())
                    .min(model.turns.len());
                let mut review = Self::draw_turn_range(
                    ui,
                    &mut TurnRenderContext {
                        md_cache,
                        text_cache,
                        conversation_id: &model.conversation_id,
                        colors,
                        show_thoughts: model.show_thoughts,
                        selectable_transcript: enabled,
                    },
                    transcript.as_mut(),
                    0,
                    &model.turns[..anchor],
                );
                for active in &model.active_tools {
                    Self::draw_active_tool_row(ui, colors, active);
                    if let Some(column) = &mut transcript {
                        column.message(ui, &active.input_summary);
                    }
                }
                if matches!(model.compaction, CompactionState::Compacting) {
                    ui.label(
                        RichText::new("⟳ compacting…")
                            .size(style::TEXT_CAPTION)
                            .monospace()
                            .color(colors.accent),
                    );
                    ui.add_space(style::SPACE_SM);
                }
                if model.streaming.in_flight {
                    ui.push_id("streaming", |ui| {
                        Self::draw_streaming_row(ui, model, md_cache, colors, enabled);
                        if let Some(column) = &mut transcript {
                            column.message(ui, &model.streaming.partial_answer);
                        }
                    });
                }
                review = review.or(Self::draw_turn_range(
                    ui,
                    &mut TurnRenderContext {
                        md_cache,
                        text_cache,
                        conversation_id: &model.conversation_id,
                        colors,
                        show_thoughts: model.show_thoughts,
                        selectable_transcript: enabled,
                    },
                    transcript.as_mut(),
                    anchor,
                    &model.turns[anchor..],
                ));
                ui.add_space(style::SPACE_SM);
                if let Some(transcript) = transcript {
                    transcript.finish(ui, colors);
                }
                review
            })
            .inner
    }

    /// Egui intentionally ignores wheel input while a child widget owns a
    /// drag. That is normally right for a scroll area's own drag gesture, but
    /// transcript labels own the drag for text selection. Forward the wheel
    /// delta to the enclosing scroll area so a selection can continue beyond
    /// the visible page without handing drag ownership back to the area.
    fn forward_selection_wheel_scroll(ui: &egui::Ui) {
        if ui.ctx().dragged_id().is_some() {
            let delta = ui.input(|input| input.smooth_scroll_delta());
            if delta != egui::Vec2::ZERO {
                ui.scroll_with_delta(delta);
            }
        }
    }

    /// Render a contiguous slice of `model.turns` in order — one row per
    /// turn, in strict chronological order (stint 0455). `index_offset` is
    /// the slice's absolute start index into `model.turns`, so cross-frame
    /// widget/cache keys stay stable.
    fn draw_turn_range<'a>(
        ui: &mut egui::Ui,
        ctx: &mut TurnRenderContext<'_>,
        mut transcript: Option<&mut Transcript<'a>>,
        index_offset: usize,
        turns: &'a [super::model::Turn],
    ) -> Option<ComposerEvent> {
        let mut event = None;
        for (i, turn) in turns.iter().enumerate() {
            ui.push_id(index_offset + i, |ui| {
                let row = Self::draw_turn_row(ui, ctx, index_offset + i, turn);
                if let Some(column) = &mut transcript {
                    column.message(ui, &turn.text);
                }
                if event.is_none() {
                    event = row;
                }
            });
        }
        event
    }

    /// One completed tool call: a caret dropdown headed by status icon +
    /// tool name, closed by default, whose body shows the call's input
    /// summary, output preview, and file-edit diff where present (stint
    /// 0455). Failures open by default and render in the danger hue — a
    /// failure must never hide. Rows persisted before the dropdown payloads
    /// existed render as a plain line (no caret over an empty body).
    fn draw_tool_call_row(
        ui: &mut egui::Ui,
        colors: &Colors,
        turn: &super::model::Turn,
    ) -> Option<ComposerEvent> {
        let failed = turn.status == Some(ToolStatus::Failed);
        let (icon, color) = if failed {
            ("✗", colors.danger)
        } else {
            ("✓", colors.text_dim)
        };
        if turn.text.contains("stale revision") {
            ui.label(
                RichText::new("stale revision")
                    .size(style::TEXT_CAPTION)
                    .color(colors.danger),
            );
        }
        if let Some(preview) = &turn.output_preview {
            if let Some(line) = preview.lines().find(|line| line.starts_with("actor:")) {
                ui.label(
                    RichText::new(line)
                        .size(style::TEXT_CAPTION)
                        .monospace()
                        .color(colors.text_primary),
                );
            }
        }
        let header = RichText::new(format!("{icon} {}", turn.text))
            .size(style::TEXT_CAPTION)
            .monospace()
            .color(color);
        let has_body =
            turn.input_summary.is_some() || turn.output_preview.is_some() || turn.detail.is_some();
        if !has_body {
            ui.label(header);
        } else {
            egui::CollapsingHeader::new(header)
                .id_salt("tool_call")
                .default_open(failed)
                .show(ui, |ui| {
                    if let Some(input) = &turn.input_summary {
                        Self::draw_preview_block(ui, colors, "in", input);
                    }
                    if let Some(output) = &turn.output_preview {
                        Self::draw_preview_block(ui, colors, "out", output);
                    }
                    if let Some(diff) = &turn.detail {
                        Self::draw_diff_block(ui, colors, diff);
                    }
                });
        }
        let review = if turn.text.contains("plexi permissions list") {
            let response = crate::ui::transcript::control(ui, |ui| {
                ui.add(KitButton::new("Review permissions", colors).kind(ButtonKind::Secondary))
            });
            response
                .clicked()
                .then_some(ComposerEvent::ReviewPermissions)
        } else {
            None
        };
        ui.add_space(style::SPACE_SM);
        review
    }

    /// A labeled multi-line preview (tool input/output, stint 0460): real
    /// newlines render as separate rows inside a framed block that fills the
    /// available width, and long rows wrap instead of clipping at the pane
    /// edge.
    fn draw_preview_block(ui: &mut egui::Ui, colors: &Colors, label: &str, body: &str) {
        ui.label(
            RichText::new(label)
                .size(style::TEXT_HINT)
                .monospace()
                .color(colors.text_dim),
        );
        egui::Frame::new()
            .fill(colors.bg_active)
            .corner_radius(style::RADIUS_MD)
            .inner_margin(egui::Margin::symmetric(
                style::SPACE_SM as i8,
                style::SPACE_XS as i8,
            ))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                for line in body.lines() {
                    ui.label(
                        RichText::new(line)
                            .size(style::TEXT_CAPTION)
                            .monospace()
                            .color(colors.text_dim),
                    );
                }
            });
        ui.add_space(style::SPACE_XS);
    }

    /// A unified diff rendered line-by-line: additions in the success hue,
    /// removals in the danger hue, headers and context dimmed.
    fn draw_diff_block(ui: &mut egui::Ui, colors: &Colors, diff: &str) {
        egui::Frame::new()
            .fill(colors.bg_active)
            .corner_radius(style::RADIUS_MD)
            .inner_margin(egui::Margin::symmetric(
                style::SPACE_SM as i8,
                style::SPACE_XS as i8,
            ))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for line in diff.lines() {
                    let color = match line.as_bytes().first() {
                        Some(b'+') if !line.starts_with("+++") => colors.success,
                        Some(b'-') if !line.starts_with("---") => colors.danger,
                        _ => colors.text_dim,
                    };
                    ui.label(
                        RichText::new(line)
                            .size(style::TEXT_CAPTION)
                            .monospace()
                            .color(color),
                    );
                }
            });
    }

    /// Render `text` as markdown (links, emphasis, inline code, fenced
    /// blocks) sized to the chat body scale. Hyperlinks open through egui's
    /// native `open_url`. Raw inline HTML is not interpreted — it renders as
    /// literal text, which is the honest behavior for an immediate-mode UI.
    fn markdown_body(
        ui: &mut egui::Ui,
        md_cache: &mut egui_commonmark::CommonMarkCache,
        colors: &Colors,
        markdown: &str,
        selectable_transcript: bool,
    ) {
        crate::ui::markdown::show(
            ui,
            md_cache,
            colors,
            markdown,
            colors.text_primary,
            style::TEXT_BODY,
            selectable_transcript,
        );
    }

    fn draw_turn_row(
        ui: &mut egui::Ui,
        ctx: &mut TurnRenderContext<'_>,
        turn_index: usize,
        turn: &super::model::Turn,
    ) -> Option<ComposerEvent> {
        let TurnRenderContext {
            ref mut md_cache,
            ref mut text_cache,
            conversation_id,
            colors,
            show_thoughts,
            selectable_transcript,
        } = *ctx;
        let text = turn.text.as_str();
        match turn.role {
            // Delivered plugin events are compact single-line rows.
            TurnRole::Event => {
                ui.label(
                    RichText::new(text)
                        .size(style::TEXT_CAPTION)
                        .monospace()
                        .color(colors.accent),
                );
                ui.add_space(style::SPACE_SM);
            }
            // Completed tool calls are caret-dropdown rows (stint 0455).
            TurnRole::Tool => {
                return Self::draw_tool_call_row(ui, colors, turn);
            }
            // User turns sit right-aligned in an outlined bubble, like every
            // mainstream chat client. The body is a galley measured up-front at
            // the bubble cap and painted as-is: the frame shrinks to exactly
            // that galley, `Align::Max` pins the shrunk frame to the right edge,
            // and the galley's own `LEFT` halign keeps wrapped lines left-read.
            TurnRole::User => {
                let cap = Self::bubble_content_cap(ui, 1.0);
                let galley = ui.fonts_mut(|f| {
                    f.layout(
                        text.to_owned(),
                        egui::FontId::proportional(style::TEXT_BODY),
                        colors.text_primary,
                        cap,
                    )
                });
                Self::chat_bubble(ui, colors, BubbleSide::Right, true, |ui| {
                    ui.add(egui::Label::new(galley));
                });
                ui.add_space(style::SPACE_MD);
            }
            // Assistant replies sit left-aligned in a soft unstroked bubble —
            // visible against the terminal surface — and render as markdown.
            TurnRole::Assistant => {
                if show_thoughts {
                    if let Some(thoughts) = &turn.thoughts {
                        Self::draw_thoughts_section(ui, colors, thoughts);
                    }
                }
                let markdown = text_cache.softened_turn_text(conversation_id, turn_index, turn);
                Self::assistant_bubble(ui, colors, md_cache, markdown, selectable_transcript);
                ui.add_space(style::SPACE_MD);
            }
            // Slash-command output reads like an assistant reply either way;
            // the split is who receives it, not how it looks (stint 0380).
            TurnRole::Command if selectable_transcript && super::audit::is_report(text) => {
                let cap = Self::bubble_content_cap(ui, 0.0);
                Self::chat_bubble(ui, colors, BubbleSide::Left, false, |ui| {
                    let job = egui::text::LayoutJob::simple(
                        text.to_owned(),
                        egui::FontId::monospace(style::TEXT_BODY),
                        colors.text_primary,
                        cap,
                    );
                    crate::ui::transcript::copy_block(ui, colors, cap, job);
                });
                ui.add_space(style::SPACE_MD);
            }
            TurnRole::Command | TurnRole::Local => {
                let markdown = text_cache.softened_turn_text(conversation_id, turn_index, turn);
                Self::assistant_bubble(ui, colors, md_cache, markdown, selectable_transcript);
                ui.add_space(style::SPACE_MD);
            }
            TurnRole::Error => {
                ui.label(
                    RichText::new("error")
                        .size(style::TEXT_HINT)
                        .color(colors.danger),
                );
                ui.label(
                    RichText::new(text)
                        .size(style::TEXT_BODY)
                        .color(colors.danger),
                );
                ui.add_space(style::SPACE_MD);
            }
        }
        None
    }

    /// A tool call currently running inside the in-flight turn. The input
    /// summary shows what the call is doing (which file, which command)
    /// while it runs.
    fn draw_active_tool_row(
        ui: &mut egui::Ui,
        colors: &Colors,
        active: &super::model::ActiveToolCall,
    ) {
        // Braille spinner keyed to wall clock — the assistant already
        // repaints continuously while a turn is in flight, so this animates
        // without extra repaint requests. Elapsed seconds make a long tool
        // call (a 60s+ `plugin check`) read as progress, not a hang.
        let elapsed = active.started.elapsed();
        let frame = SPINNER_FRAMES[(elapsed.as_millis() / 100) as usize % SPINNER_FRAMES.len()];
        let elapsed_label = if elapsed.as_secs() >= 2 {
            format!(" · {}s", elapsed.as_secs())
        } else {
            String::new()
        };
        let line = if active.input_summary.is_empty() {
            format!("{frame} {}{elapsed_label}", active.tool)
        } else {
            format!(
                "{frame} {} {}{elapsed_label}",
                active.tool, active.input_summary
            )
        };
        ui.scope(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            ui.label(
                RichText::new(line)
                    .size(style::TEXT_CAPTION)
                    .monospace()
                    .color(colors.accent),
            );
        });
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
        ui.add_space(style::SPACE_SM);
    }

    /// Permission sheet for the pending ask-gated tool call, rendered above
    /// the composer. Returns the user's decision, if any, this frame.
    ///
    /// Sizing is responsive: the action row wraps onto a second line
    /// instead of overflowing once the pane is too narrow to fit all four
    /// buttons, and the summary text wraps within the available width
    /// rather than clipping — so the sheet scales down to a small pane and
    /// up to an ultra-wide one without layout breakage.
    fn draw_permission_sheet(
        ui: &mut egui::Ui,
        model: &AssistantModel,
        colors: &Colors,
    ) -> Option<PermissionChoice> {
        let pending = model.pending_permission.as_ref()?;
        let selected = pending.selected;
        let mut choice = None;
        egui::Frame::new()
            .fill(colors.bg_active)
            .stroke(egui::Stroke::new(1.0_f32, colors.accent))
            .corner_radius(style::RADIUS_MD)
            .inner_margin(egui::Margin::same(style::SPACE_SM as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Permission required")
                        .size(style::TEXT_CAPTION)
                        .color(colors.accent),
                );
                ui.scope(|ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                    ui.set_max_width(ui.available_width());
                    ui.label(
                        RichText::new(pending.prompt_line())
                            .size(style::TEXT_BODY)
                            .color(colors.text_primary),
                    );
                    if let Some(mv) = move_label(&pending.input_summary) {
                        ui.label(
                            RichText::new(mv)
                                .size(style::TEXT_BODY)
                                .color(colors.text_primary),
                        );
                    }
                });
                if !pending.input_summary.is_empty() {
                    ui.scope(|ui| {
                        ui.set_max_width(ui.available_width());
                        crate::ui::labels::description_label(ui, &pending.input_summary, colors);
                    });
                }
                ui.add_space(style::SPACE_XS);
                let actions: [(&str, ButtonKind, PermissionChoice); 5] = [
                    (
                        "Allow once",
                        ButtonKind::Primary,
                        PermissionChoice::AllowOnce,
                    ),
                    (
                        "Allow this session",
                        ButtonKind::Secondary,
                        PermissionChoice::AllowSession,
                    ),
                    (
                        "Always allow",
                        ButtonKind::Secondary,
                        PermissionChoice::AllowAlways,
                    ),
                    (
                        "Always deny",
                        ButtonKind::Danger,
                        PermissionChoice::DenyAlways,
                    ),
                    ("Deny", ButtonKind::Danger, PermissionChoice::Deny),
                ];
                // `Ui::horizontal_wrapped` reflows buttons onto additional
                // rows instead of clipping or forcing the frame wider than
                // the pane, so the sheet stays usable at small window sizes.
                let mut painted: Vec<(&str, [f64; 4])> = Vec::new();
                ui.horizontal_wrapped(|ui| {
                    for (i, (label, kind, value)) in actions.into_iter().enumerate() {
                        let resp = ui.add(KitButton::new(label, colors).kind(kind));
                        let rect = resp.rect;
                        // Pane state reads accesskit. The chrome button's
                        // glyph runs are not a labeled button, so the click
                        // driver cannot see "Allow once" unless we publish it.
                        ui.ctx().accesskit_node_builder(resp.id, |node| {
                            node.set_role(egui::accesskit::Role::Button);
                            node.set_label(label);
                            node.set_bounds(egui::accesskit::Rect {
                                x0: f64::from(rect.left()),
                                y0: f64::from(rect.top()),
                                x1: f64::from(rect.right()),
                                y1: f64::from(rect.bottom()),
                            });
                        });
                        painted.push((
                            label,
                            [
                                f64::from(rect.left()),
                                f64::from(rect.top()),
                                f64::from(rect.right()),
                                f64::from(rect.bottom()),
                            ],
                        ));
                        if i == selected {
                            ui.painter().rect_stroke(
                                resp.rect.expand(2.0),
                                style::RADIUS_MD,
                                egui::Stroke::new(2.0_f32, colors.accent),
                                egui::StrokeKind::Outside,
                            );
                        }
                        if resp.clicked() {
                            choice = Some(value);
                        }
                    }
                });
                // The click driver reads these bounds from `assistant permission
                // list` when pane state has no labeled button. Window points,
                // same space as the accesskit rect above.
                if let Some(monitor) =
                    crate::broker::gate::PermissionMonitor::loaded(&crate::config::config_dir())
                {
                    monitor.publish_sheet_buttons(&painted);
                }
            });
        ui.add_space(style::SPACE_XS);
        choice
    }

    /// Consume the permission sheet's keyboard-nav keys before the composer
    /// TextEdit renders, mirroring `handle_overlay_keys`: Tab/Shift-Tab and
    /// the arrow keys move the focused action, Enter activates it, and Esc
    /// denies outright (the safe default) rather than merely dismissing the
    /// sheet, since a pending ask-gated tool call has nothing safe to fall
    /// back to.
    fn handle_permission_keys(
        ui: &mut egui::Ui,
        model: &mut AssistantModel,
    ) -> Option<ComposerEvent> {
        let mut next = false;
        let mut prev = false;
        let mut confirm = false;
        let mut deny = false;
        ui.input_mut(|input| {
            next = input.consume_key(egui::Modifiers::NONE, egui::Key::Tab)
                || input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight);
            prev = input.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab)
                || input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft);
            confirm = input.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
            deny = input.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        });
        if next {
            model.permission_move_next();
        }
        if prev {
            model.permission_move_prev();
        }
        if deny {
            return Some(ComposerEvent::Permission(PermissionChoice::Deny));
        }
        if confirm {
            return model
                .permission_selected_choice()
                .map(ComposerEvent::Permission);
        }
        None
    }

    /// "thoughts" section: the model's reasoning tokens, rendered open and
    /// dim above the answer. `/thoughts` is the visibility switch — when the
    /// user opted in, the thoughts just show; no per-turn disclosure
    /// triangle to click. Used both for the in-flight turn and for persisted
    /// assistant turns.
    fn draw_thoughts_section(ui: &mut egui::Ui, colors: &Colors, thoughts: &str) {
        ui.label(
            RichText::new("thoughts")
                .size(style::TEXT_HINT)
                .color(colors.text_dim),
        );
        ui.label(
            RichText::new(thoughts)
                .size(style::TEXT_CAPTION)
                .italics()
                .color(colors.text_dim),
        );
        ui.add_space(style::SPACE_XS);
    }

    /// The soft, left-aligned assistant reply bubble, rendered as markdown.
    /// Shared by committed turns (`draw_turn_row`) and the in-flight streaming
    /// row so the background is identical from the first frame of a turn — it
    /// must not pop in only once the turn commits. Shrinks to fit: egui sizes
    /// the frame to what the markdown renderer actually lays out, capped at
    /// the bubble max; never measure the markdown source, whose backticks and
    /// markers are not what gets painted (stint 2134).
    fn assistant_bubble(
        ui: &mut egui::Ui,
        colors: &Colors,
        md_cache: &mut egui_commonmark::CommonMarkCache,
        markdown: &str,
        selectable_transcript: bool,
    ) {
        let cap = Self::bubble_content_cap(ui, 0.0);
        Self::chat_bubble(ui, colors, BubbleSide::Left, false, |ui| {
            ui.set_max_width(cap);
            Self::markdown_body(ui, md_cache, colors, markdown, selectable_transcript);
        });
    }

    /// The one chat-row primitive both roles use: a padded, rounded bubble
    /// frame anchored to the given side of the transcript. A right bubble is
    /// pinned to the pane edge by the row's `Align::Max` cross-align and must
    /// shrink to a fixed-size child (the caller paints a pre-measured galley);
    /// a left bubble shares the row's left origin, so the caller may
    /// `set_max_width` to cap its content. The frame chrome is
    /// identical bar the outline — `stroke` gives the user bubble its border.
    fn chat_bubble(
        ui: &mut egui::Ui,
        colors: &Colors,
        side: BubbleSide,
        stroke: bool,
        add_contents: impl FnOnce(&mut egui::Ui),
    ) {
        let outline = if stroke {
            egui::Stroke::new(1.0_f32, colors.border)
        } else {
            egui::Stroke::NONE
        };
        let frame = egui::Frame::new()
            .fill(colors.bg_active)
            .stroke(outline)
            .corner_radius(style::RADIUS_MD)
            .inner_margin(egui::Margin::symmetric(
                style::SPACE_SM as i8,
                style::SPACE_XS as i8,
            ));
        let row_align = match side {
            BubbleSide::Left => egui::Align::Min,
            BubbleSide::Right => egui::Align::Max,
        };
        ui.with_layout(egui::Layout::top_down(row_align), |ui| {
            frame.show(ui, add_contents);
        });
    }

    /// The content-area width cap for a chat bubble: the bubble frame caps at
    /// `BUBBLE_MAX_FRACTION` of the row, and the content sits inside the
    /// horizontal padding on each edge.
    fn bubble_content_cap(ui: &egui::Ui, stroke_width: f32) -> f32 {
        (ui.available_width() * Self::BUBBLE_MAX_FRACTION - 2.0 * (style::SPACE_SM + stroke_width))
            .max(0.0)
    }

    fn draw_streaming_row(
        ui: &mut egui::Ui,
        model: &AssistantModel,
        md_cache: &mut egui_commonmark::CommonMarkCache,
        colors: &Colors,
        selectable_transcript: bool,
    ) {
        if model.show_thoughts && !model.streaming.partial_reasoning.is_empty() {
            Self::draw_thoughts_section(ui, colors, &model.streaming.partial_reasoning);
        }
        // Same bubble as a committed reply, present from the first frame —
        // the thinking-dots beat and every streamed token sit on the
        // background, so it never appears only after streaming ends.
        if !model.streaming.partial_answer.is_empty() {
            let markdown = crate::ui::markdown::harden_soft_breaks(&model.streaming.partial_answer);
            Self::assistant_bubble(ui, colors, md_cache, &markdown, selectable_transcript);
        }
        // Never-frozen rule (stint 0467): while a turn is in flight,
        // something on screen always animates. Priority: the tool-generation
        // row when the model is writing a call, the running-tool row (drawn
        // by the caller) while one executes, the thinking dots otherwise —
        // including after streamed text, which previously sat static for the
        // whole argument stream.
        if let Some(progress) = &model.streaming.tool_progress {
            Self::draw_tool_progress_row(ui, colors, progress);
        } else if model.active_tools.is_empty() {
            // The dots allocate an exact size, so the bubble self-sizes to
            // them — no width measurement needed.
            Self::chat_bubble(ui, colors, BubbleSide::Left, false, |ui| {
                Self::draw_thinking_dots(ui, colors);
            });
        }
        ui.add_space(style::SPACE_MD);
    }

    /// The model is writing a tool call — the longest otherwise-silent
    /// stretch of a plugin-build turn. Spinner + tool name + cumulative
    /// argument size + elapsed, so a 60s code generation reads as progress.
    fn draw_tool_progress_row(
        ui: &mut egui::Ui,
        colors: &Colors,
        progress: &super::model::ToolArgProgress,
    ) {
        let elapsed = progress.started.elapsed();
        let frame = SPINNER_FRAMES[(elapsed.as_millis() / 100) as usize % SPINNER_FRAMES.len()];
        let chars = if progress.arg_chars >= 1000 {
            format!("{:.1}k chars", progress.arg_chars as f64 / 1000.0)
        } else {
            format!("{} chars", progress.arg_chars)
        };
        let elapsed_label = if elapsed.as_secs() >= 2 {
            format!(" · {}s", elapsed.as_secs())
        } else {
            String::new()
        };
        let name = progress.name.as_deref().unwrap_or("tool call");
        let line = format!("{frame} writing {name} · {chars}{elapsed_label}");
        ui.scope(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            ui.label(
                RichText::new(line)
                    .size(style::TEXT_CAPTION)
                    .monospace()
                    .color(colors.accent),
            );
        });
        ui.add_space(style::SPACE_SM);
    }

    /// Three dots pulsing in sequence — the "assistant is thinking" beat
    /// shown before the first answer token arrives. The pane already
    /// requests repaints every 50ms while a turn is in flight.
    fn draw_thinking_dots(ui: &mut egui::Ui, colors: &Colors) {
        const DOT_R: f32 = 2.5;
        const DOT_GAP: f32 = 11.0;
        const EDGE_PAD: f32 = 3.5;
        const DOTS_W: f32 = EDGE_PAD * 2.0 + DOT_R * 2.0 + DOT_GAP * 2.0;

        let t = ui.input(|i| i.time);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(DOTS_W, 18.0), egui::Sense::hover());
        for k in 0..3 {
            let phase = ((t * 2.2 - k as f64 * 0.45).sin() * 0.5 + 0.5) as f32;
            let color = colors.text_dim.gamma_multiply(0.35 + 0.65 * phase);
            ui.painter().circle_filled(
                egui::pos2(
                    rect.left() + EDGE_PAD + DOT_R + k as f32 * DOT_GAP,
                    rect.center().y,
                ),
                DOT_R,
                color,
            );
        }
    }

    /// Move the composer caret to the end of `text` — used after picker
    /// completion replaces the buffer, so typing continues after the
    /// inserted trailing space instead of mid-command.
    fn set_caret_to_end(ctx: &egui::Context, te_id: egui::Id, text: &str) {
        let mut state = egui::TextEdit::load_state(ctx, te_id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(text.chars().count()),
            )));
        state.store(ctx, te_id);
    }

    /// Replace the composer with the completed slash command plus a trailing
    /// space, caret at the end ready for arguments.
    fn complete_command(
        ctx: &egui::Context,
        model: &mut AssistantModel,
        te_id: egui::Id,
        name: &str,
        via: &str,
    ) {
        model.composer = format!("/{name} ");
        Self::set_caret_to_end(ctx, te_id, &model.composer);
        model.picker_selected = 0;
        log::info!("assistant: picker completed '/{name}' via {via}");
    }

    /// Consume composer keyboard input ahead of the TextEdit: picker
    /// navigation (arrows), Tab-complete and Enter-send while picking, and
    /// plain Enter submit otherwise. Shift+Enter is left for the TextEdit to
    /// insert a newline natively.
    fn handle_composer_keys(
        ui: &mut egui::Ui,
        model: &mut AssistantModel,
        te_id: egui::Id,
    ) -> Option<ComposerEvent> {
        if !ui.memory(|m| m.has_focus(te_id)) {
            return None;
        }
        if model.picker_active() {
            let matches = commands::filter_commands(&model.picker_query(), model.pi_mode);
            if !matches.is_empty() {
                if model.picker_selected >= matches.len() {
                    model.picker_selected = matches.len() - 1;
                }
                // Tab completes the selection into the composer for further
                // editing; Enter completes it AND sends it in the same frame.
                let mut complete = false;
                let mut send = false;
                ui.input_mut(|input| {
                    if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
                        && model.picker_selected + 1 < matches.len()
                    {
                        model.picker_selected += 1;
                    }
                    if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)
                        && model.picker_selected > 0
                    {
                        model.picker_selected -= 1;
                    }
                    if input.consume_key(egui::Modifiers::NONE, egui::Key::Tab) {
                        complete = true;
                    }
                    // Plain Enter completes + sends; Shift+Enter is left for the
                    // TextEdit to insert a newline. `consume_key` matches
                    // logically (ignores extra Shift), so guard on `!shift`
                    // first — otherwise Shift+Enter would be eaten here.
                    if !input.modifiers.shift
                        && input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    {
                        complete = true;
                        send = true;
                    }
                });
                if complete {
                    let (name, _) = matches[model.picker_selected];
                    Self::complete_command(
                        ui.ctx(),
                        model,
                        te_id,
                        name,
                        if send { "enter" } else { "tab" },
                    );
                    if send {
                        return Some(ComposerEvent::Submit);
                    }
                }
                return None;
            }
            // No matches: fall through so Enter submits the raw text.
        }
        let mut submit = false;
        ui.input_mut(|input| {
            // Shift+Enter inserts a newline (handled natively by the TextEdit's
            // `return_key`); only plain Enter submits. `consume_key` ignores
            // extra Shift, so guard on `!shift` before consuming.
            if !input.modifiers.shift && input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
            {
                submit = true;
            }
        });
        submit.then_some(ComposerEvent::Submit)
    }

    /// Slash-command picker as a floating popup anchored to the composer's
    /// top edge, growing upward over the transcript. Floating keeps the
    /// bottom panel's height fixed, so opening/filtering the picker never
    /// resizes the transcript or moves the composer.
    fn draw_picker_popup(
        ui: &egui::Ui,
        model: &mut AssistantModel,
        te_id: egui::Id,
        pane_id: egui::Id,
        colors: &Colors,
        composer_rect: egui::Rect,
        max_h: f32,
    ) {
        let matches = commands::filter_commands(&model.picker_query(), model.pi_mode);
        if matches.is_empty() {
            return;
        }
        if model.picker_selected >= matches.len() {
            model.picker_selected = matches.len() - 1;
        }
        let selected_idx = model.picker_selected;
        let mut clicked: Option<&'static str> = None;
        let mut hover_select: Option<usize> = None;

        // Command-palette scroll/hover discipline: scroll-to-selected only
        // when the selection actually changed (a per-frame scroll_to_me
        // fights the user's wheel and snaps the list back), and hover moves
        // the selection only when the mouse itself moved (so rows sliding
        // under a stationary cursor during scroll don't steal selection).
        let prev_selected_id = pane_id.with("assistant_picker_prev_selected");
        let prev_selected = ui
            .ctx()
            .data(|d| d.get_temp::<usize>(prev_selected_id))
            .unwrap_or(selected_idx);
        let should_scroll = selected_idx != prev_selected;
        let mouse_moved = ui.ctx().input(|i| i.pointer.delta().length_sq() > 0.5);

        // The popup rect is computed here, not by egui: a bottom-pivoted Area
        // positions itself from its own last-frame size, and the ScrollArea
        // clamps to the space below that position — a feedback loop with a
        // stable collapsed state (the "one visible row" bug). Deriving the
        // height from the row count breaks the loop.
        let row_gap = ui.spacing().item_spacing.y;
        let content_h = matches.len() as f32 * style::LIST_ROW_H
            + matches.len().saturating_sub(1) as f32 * row_gap;
        let list_h = content_h.min(max_h.max(0.0));
        let margin = style::SPACE_XS;
        let popup_h = list_h + 2.0 * margin + 2.0;
        let pos = composer_rect.left_top() - egui::vec2(0.0, style::SPACE_XS + popup_h);

        egui::Area::new(pane_id.with("assistant_picker"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .show(ui.ctx(), |ui| {
                ui.set_width(composer_rect.width());
                egui::Frame::new()
                    .fill(colors.bg_active)
                    .stroke(egui::Stroke::new(1.0_f32, colors.border))
                    .corner_radius(style::RADIUS_MD)
                    .inner_margin(egui::Margin::same(margin as i8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_salt("assistant_picker_scroll")
                            .max_height(list_h)
                            .min_scrolled_height(list_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for (i, (name, purpose)) in matches.iter().enumerate() {
                                    let row = ListRow::new(&format!("/{name}"))
                                        .secondary(purpose)
                                        .selected(i == selected_idx)
                                        .show(ui, colors);
                                    if i == selected_idx {
                                        row.scroll_into_view(ui, should_scroll);
                                    }
                                    if row.row_clicked() {
                                        clicked = Some(*name);
                                    }
                                    if row.row_hovered() {
                                        hover_select = Some(i);
                                    }
                                }
                            });
                    });
            });

        if let Some(i) = hover_select {
            if mouse_moved {
                model.picker_selected = i;
            }
        }
        ui.ctx()
            .data_mut(|d| d.insert_temp(prev_selected_id, model.picker_selected));
        if let Some(name) = clicked {
            Self::complete_command(ui.ctx(), model, te_id, name, "click");
        }
    }

    /// Consume overlay navigation keys before the composer TextEdit renders.
    /// Arrows move the cursor, Enter confirms (returned to the shell), Esc
    /// cancels, and Space cycles a decision — but only in the permissions
    /// manager, so Space keeps inserting literal spaces everywhere else.
    fn handle_overlay_keys(ui: &mut egui::Ui, model: &mut AssistantModel) -> Option<ComposerEvent> {
        let is_perms = matches!(model.overlay, AssistantOverlay::PermissionsManager { .. });
        let mut up = false;
        let mut down = false;
        let mut confirm = false;
        let mut cancel = false;
        let mut cycle = false;
        ui.input_mut(|input| {
            up = input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp);
            down = input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown);
            confirm = input.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
            cancel = input.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
            if is_perms {
                cycle = input.consume_key(egui::Modifiers::NONE, egui::Key::Space);
            }
        });
        if up {
            model.overlay_move_up();
        }
        if down {
            model.overlay_move_down();
        }
        if cycle {
            model.overlay_cycle_decision();
        }
        if cancel {
            model.cancel_overlay();
            return None;
        }
        confirm.then_some(ComposerEvent::OverlayConfirm)
    }

    /// The model/agent picker and permissions manager share the slash-command
    /// picker's floating geometry: an `Area` anchored above the composer,
    /// growing upward, with a scrollable `ListRow` body clamped to `max_h`.
    fn draw_overlay_popup(
        ui: &egui::Ui,
        model: &AssistantModel,
        pane_id: egui::Id,
        colors: &Colors,
        composer_rect: egui::Rect,
        max_h: f32,
    ) {
        let row_count = model.overlay_len().max(1);
        let selected = model.overlay_selected();
        let row_gap = ui.spacing().item_spacing.y;
        let content_h =
            row_count as f32 * style::LIST_ROW_H + row_count.saturating_sub(1) as f32 * row_gap;
        let list_h = content_h.min(max_h.max(0.0));
        let margin = style::SPACE_XS;
        let popup_h = list_h + 2.0 * margin + 2.0;
        let pos = composer_rect.left_top() - egui::vec2(0.0, style::SPACE_XS + popup_h);

        egui::Area::new(pane_id.with("assistant_overlay"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .show(ui.ctx(), |ui| {
                ui.set_width(composer_rect.width());
                egui::Frame::new()
                    .fill(colors.bg_active)
                    .stroke(egui::Stroke::new(1.0_f32, colors.border))
                    .corner_radius(style::RADIUS_MD)
                    .inner_margin(egui::Margin::same(margin as i8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_salt("assistant_overlay_scroll")
                            .max_height(list_h)
                            .min_scrolled_height(list_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| match &model.overlay {
                                AssistantOverlay::ModelPicker {
                                    current_entry,
                                    active_agent_id,
                                    entries,
                                    agents,
                                    ..
                                } => Self::draw_model_picker_rows(
                                    ui,
                                    colors,
                                    selected,
                                    current_entry,
                                    active_agent_id,
                                    entries,
                                    agents,
                                ),
                                AssistantOverlay::PermissionsManager { grants, .. } => {
                                    Self::draw_permissions_rows(ui, colors, selected, grants)
                                }
                                AssistantOverlay::None => {}
                            });
                    });
            });
    }

    fn draw_model_picker_rows(
        ui: &mut egui::Ui,
        colors: &Colors,
        selected: usize,
        current_entry: &str,
        active_agent_id: &str,
        entries: &[String],
        agents: &[super::model::AgentChoice],
    ) {
        Self::overlay_section_label(ui, colors, "Model");
        for (i, entry) in entries.iter().enumerate() {
            let mut row = ListRow::new(entry).selected(i == selected);
            if entry == current_entry {
                row = row.chip("current");
            }
            let resp = row.show(ui, colors);
            if i == selected {
                resp.scroll_into_view(ui, true);
            }
        }
        Self::overlay_section_label(ui, colors, "Agent");
        for (j, agent) in agents.iter().enumerate() {
            let idx = entries.len() + j;
            let mut row = ListRow::new(&agent.display_name)
                .secondary(&agent.id)
                .selected(idx == selected);
            if agent.id == active_agent_id {
                row = row.chip("active");
            }
            let resp = row.show(ui, colors);
            if idx == selected {
                resp.scroll_into_view(ui, true);
            }
        }
    }

    fn draw_permissions_rows(
        ui: &mut egui::Ui,
        colors: &Colors,
        selected: usize,
        grants: &[super::model::GrantRow],
    ) {
        if grants.is_empty() {
            ui.label(
                RichText::new("No grants yet — tool calls will ask.")
                    .size(style::TEXT_HINT)
                    .color(colors.text_dim),
            );
            return;
        }
        for (i, grant) in grants.iter().enumerate() {
            let resp = ListRow::new(&grant.target_id)
                .secondary(decision_label(grant.decision))
                .selected(i == selected)
                .show(ui, colors);
            if i == selected {
                resp.scroll_into_view(ui, true);
            }
        }
    }

    fn overlay_section_label(ui: &mut egui::Ui, colors: &Colors, label: &str) {
        ui.add_space(style::SPACE_XS);
        ui.label(
            RichText::new(label)
                .size(style::TEXT_HINT)
                .color(colors.text_dim),
        );
    }

    /// The growable composer; returns its outer rect so the picker popup can
    /// anchor to it. Key handling happens in `handle_composer_keys` before
    /// this runs.
    fn draw_composer(
        ui: &mut egui::Ui,
        model: &mut AssistantModel,
        te_id: egui::Id,
        colors: &Colors,
        max_h: f32,
    ) -> egui::Rect {
        let font_id = egui::FontId::proportional(style::TEXT_BODY);
        let row_height = ui.fonts_mut(|f| f.row_height(&font_id));
        // Grow up to `max_h` (75% of the pane) before scrolling, never below a
        // single row even in a very short pane.
        let max_text_h = max_h.max(row_height);

        // Accent outline while the composer holds keyboard focus — same
        // affordance as the host text fields.
        let has_kb_focus = ui.memory(|m| m.has_focus(te_id));
        let stroke_color = if has_kb_focus {
            colors.accent
        } else {
            colors.border
        };

        // The field is the pane's own surface, outlined: a `bg_active` fill
        // reads as a dark box in light presets.
        let frame_response = egui::Frame::new()
            .fill(colors.terminal_bg)
            .stroke(egui::Stroke::new(1.0_f32, stroke_color))
            .corner_radius(style::RADIUS_MD)
            .inner_margin(egui::Margin::symmetric(
                style::SPACE_SM as i8,
                style::SPACE_XS as i8,
            ))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                // TextArea owns multiline growth, overflow scrolling, focus
                // lock, newline semantics, and the shared glyph-height caret.
                let response = TextArea::composer(
                    te_id,
                    RichText::new("Message the assistant — / for commands")
                        .size(style::TEXT_CAPTION)
                        .color(colors.text_dim),
                )
                .max_height(max_text_h)
                .font(font_id)
                .hint_color(colors.text_dim)
                .show(ui, &mut model.composer, colors);
                if response.changed() {
                    model.reset_history_recall();
                }
            });
        frame_response.response.rect
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::model::{Turn, TurnRole};
    use std::sync::Arc;

    /// Walk a paint shape tree, collecting every text galley emitted.
    fn collect_galleys(shape: &egui::Shape, out: &mut Vec<Arc<egui::Galley>>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.clone()),
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    collect_galleys(s, out);
                }
            }
            _ => {}
        }
    }

    /// Walk a paint shape tree, collecting every filled rectangle as
    /// `(fill, rect)` — the bubble frame is found by its `bg_active` fill.
    fn collect_rects(shape: &egui::Shape, out: &mut Vec<(egui::Color32, egui::Rect)>) {
        match shape {
            egui::Shape::Rect(r) => out.push((r.fill, r.rect)),
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    collect_rects(s, out);
                }
            }
            _ => {}
        }
    }

    struct Rendered {
        /// The transcript row's content rect at the moment the turn was drawn.
        row_rect: egui::Rect,
        galleys: Vec<Arc<egui::Galley>>,
        rects: Vec<(egui::Color32, egui::Rect)>,
        colors: crate::ui::theme::Colors,
    }

    /// Render a single user turn of `msg` into a `width`-wide pane, collecting
    /// the painted galleys, filled rects, and the row's content rect. Bare
    /// `egui::Context` needs `setup_fonts` or `ListRow`/galley layout panics.
    fn render_user_turn(msg: &str, width: f32) -> Rendered {
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);
        let colors = crate::ui::theme::Colors::from_config(
            &crate::ui::theme::preset_colors("catppuccin-mocha").expect("preset"),
        );
        let mut md_cache = egui_commonmark::CommonMarkCache::default();
        let mut text_cache = MarkdownTextCache::default();

        let turn = Turn {
            role: TurnRole::User,
            text: msg.to_string(),
            created_at: "2026-07-18T00:00:00Z".to_string(),
            status: None,
            thoughts: None,
            detail: None,
            input_summary: None,
            output_preview: None,
        };

        let mut raw_input = egui::RawInput::default();
        raw_input.screen_rect = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(width, 600.0),
        ));

        let mut row_rect = egui::Rect::NOTHING;
        let output = ctx.run_ui(raw_input, |ui| {
            egui::CentralPanel::default().show_inside(ui, |ui| {
                row_rect = ui.available_rect_before_wrap();
                AssistantRenderer::draw_turn_row(
                    ui,
                    &mut TurnRenderContext {
                        md_cache: &mut md_cache,
                        text_cache: &mut text_cache,
                        conversation_id: "test-conversation",
                        colors: &colors,
                        show_thoughts: false,
                        selectable_transcript: false,
                    },
                    0,
                    &turn,
                );
            });
        });

        let mut galleys = Vec::new();
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            collect_galleys(&clipped.shape, &mut galleys);
            collect_rects(&clipped.shape, &mut rects);
        }
        Rendered {
            row_rect,
            galleys,
            rects,
            colors,
        }
    }

    /// The single filled bubble frame — identified by its `bg_active` fill,
    /// which nothing else in an isolated user turn paints.
    fn bubble_rect(r: &Rendered) -> egui::Rect {
        r.rects
            .iter()
            .find(|(fill, _)| *fill == r.colors.bg_active)
            .map(|(_, rect)| *rect)
            .expect("user bubble frame must be painted with the bg_active fill")
    }

    fn selection_scroll_frame(ctx: &egui::Context, input: egui::RawInput) -> f32 {
        let mut offset = 0.0;
        let _ = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show_inside(ui, |ui| {
                let output = egui::ScrollArea::vertical()
                    .id_salt("assistant_transcript")
                    .auto_shrink([false, false])
                    .scroll_source(egui::scroll_area::ScrollSource {
                        drag: false,
                        ..Default::default()
                    })
                    .show(ui, |ui| {
                        ui.style_mut().interaction.selectable_labels = true;
                        AssistantRenderer::forward_selection_wheel_scroll(ui);
                        for row in 0..100 {
                            ui.label(format!("transcript row {row}"));
                        }
                    });
                offset = output.state.offset.y;
            });
        });
        offset
    }

    fn transcript_input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(240.0, 120.0),
            )),
            events,
            ..Default::default()
        }
    }

    #[test]
    fn transcript_wheel_scrolls_while_text_selection_drag_is_active() {
        let ctx = egui::Context::default();
        let pointer = egui::pos2(20.0, 10.0);
        selection_scroll_frame(&ctx, transcript_input(vec![]));
        selection_scroll_frame(
            &ctx,
            transcript_input(vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::PointerButton {
                    pos: pointer,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]),
        );
        selection_scroll_frame(
            &ctx,
            transcript_input(vec![egui::Event::PointerMoved(egui::pos2(20.0, 32.0))]),
        );
        assert!(
            ctx.dragged_id().is_some(),
            "test setup must start a label-owned selection drag"
        );

        selection_scroll_frame(
            &ctx,
            transcript_input(vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -80.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            }]),
        );
        let offset = selection_scroll_frame(&ctx, transcript_input(vec![]));

        assert!(
            offset > 0.0,
            "a wheel event must advance the transcript while a label owns the selection drag"
        );
    }

    /// A wrapped user message renders left-justified: even though the bubble
    /// frame is right-anchored (`Align::Max`), the text galley inside lays out
    /// with `halign == LEFT`, or every wrapped line ragged-lefts against the
    /// bubble's right edge (stints 0435, 0442).
    #[test]
    fn user_bubble_wrapped_text_is_left_justified() {
        // Long enough to wrap several times inside a narrow bubble.
        const MSG: &str = "This is a deliberately long user message that absolutely \
             must wrap across several lines inside the narrow chat bubble so the test \
             can confirm each wrapped line stays left-justified.";
        let r = render_user_turn(MSG, 320.0);
        let bubble = r
            .galleys
            .iter()
            .find(|g| g.text().contains("absolutely"))
            .expect("user message galley must be painted");

        assert!(
            bubble.rows.len() > 1,
            "message must wrap so justification is observable (got {} row)",
            bubble.rows.len()
        );
        assert_eq!(
            bubble.job.halign,
            egui::Align::LEFT,
            "wrapped user-bubble text must be left-justified, not right-anchored"
        );
    }

    /// A short user message shrinks to fit: the bubble frame is far narrower
    /// than the row, and its right edge is pinned to the row's right edge —
    /// the standard right-anchored chat bubble (stint 0442).
    #[test]
    fn short_user_bubble_shrinks_and_right_anchors() {
        let r = render_user_turn("Hi", 320.0);
        let bubble = bubble_rect(&r);

        assert!(
            bubble.width() < r.row_rect.width() * 0.4,
            "short bubble ({:.1}) must be far narrower than the row ({:.1})",
            bubble.width(),
            r.row_rect.width()
        );
        assert!(
            (r.row_rect.right() - bubble.right()).abs() < 2.0,
            "bubble right edge ({:.1}) must sit at the row's right edge ({:.1})",
            bubble.right(),
            r.row_rect.right()
        );
    }

    /// A long user message wraps at the cap: the bubble fills the bubble-max
    /// fraction of the row (never wider), while its text stays left-justified
    /// across the wrapped rows (stint 0442).
    #[test]
    fn long_user_bubble_wraps_at_cap_left_justified() {
        const MSG: &str = "Another long user message engineered to wrap onto several \
             rows so we can confirm the bubble grows to the cap and no further, with \
             every wrapped line still reading from the left edge of the bubble.";
        let r = render_user_turn(MSG, 320.0);
        let bubble = bubble_rect(&r);
        let cap = r.row_rect.width() * AssistantRenderer::BUBBLE_MAX_FRACTION;

        assert!(
            bubble.width() <= cap + 1.0,
            "bubble ({:.1}) must not exceed the cap ({:.1})",
            bubble.width(),
            cap
        );
        assert!(
            bubble.width() > cap * 0.6,
            "a wrapping bubble ({:.1}) should fill most of the cap ({:.1})",
            bubble.width(),
            cap
        );

        let galley = r
            .galleys
            .iter()
            .find(|g| g.text().contains("engineered"))
            .expect("user message galley must be painted");
        assert!(
            galley.rows.len() > 1,
            "message must wrap (got {} row)",
            galley.rows.len()
        );
        assert_eq!(
            galley.job.halign,
            egui::Align::LEFT,
            "wrapped user-bubble text must be left-justified"
        );
    }
}

#[cfg(test)]
mod transcript_tests {
    use super::*;
    use crate::assistant::model::Turn;
    use egui::{Event, OutputCommand, PointerButton, Pos2};

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            pressed,
            button: PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn transcript_parent_owns_gaps_and_preserves_child_clicks() {
        let _gate = crate::release::set_test_experiments(&[
            crate::release::ReleaseFeature::AssistantTranscript,
        ]);
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);
        let colors = Colors::from_config(&crate::ui::theme::preset_colors("plexi-night").unwrap());
        let mut md = egui_commonmark::CommonMarkCache::default();
        let mut text = MarkdownTextCache::default();
        let model = AssistantModel::resume(
            "spike".into(),
            vec![
                Turn::now(TurnRole::Assistant, "[Documentation](https://plexiapp.com)"),
                Turn::tool("plexi permissions list", ToolStatus::Succeeded),
                Turn::now(TurnRole::User, "What changed?"),
                Turn::now(TurnRole::Assistant, "Two files.\nLast line."),
            ],
        );
        let mut frame = |events| {
            let mut event = None;
            let out = ctx.run_ui(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        egui::vec2(640., 480.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        event = AssistantRenderer::draw_transcript(
                            ui, &model, &mut md, &mut text, &colors,
                        );
                    });
                },
            );
            (out, event)
        };
        frame(vec![]);
        let out = frame(vec![]).0;
        let rect = |needle: &str| {
            out.shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text().contains(needle) => {
                        Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {needle}"))
        };
        let link = rect("Documentation").center();
        frame(vec![Event::PointerMoved(link), button(link, true)]);
        let commands = frame(vec![button(link, false)]).0.platform_output.commands;
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, OutputCommand::OpenUrl(u) if u.url == "https://plexiapp.com")),
            "{commands:?}"
        );
        println!("link click {commands:?}");
        let review = rect("Review permissions").center();
        frame(vec![Event::PointerMoved(review), button(review, true)]);
        let event = frame(vec![button(review, false)]).1;
        assert_eq!(event, Some(ComposerEvent::ReviewPermissions));
        println!("button click {event:?}");
        let last = rect("Last line.");
        let first = rect("What changed?");
        let padding = last.center_bottom() + egui::vec2(0., style::SPACE_XS / 2.);
        let mut owner = None;
        for (from, to, expected) in [
            (padding, last.left_center(), "Last line."),
            (
                padding,
                first.left_center(),
                "What changed?\nTwo files.\nLast line.",
            ),
            (
                egui::pos2(
                    first.center().x,
                    (first.bottom() + rect("Two files.").top()) / 2.,
                ),
                last.right_center(),
                "Two files.\nLast line.",
            ),
        ] {
            frame(vec![Event::PointerMoved(from), button(from, true)]);
            frame(vec![Event::PointerMoved(to)]);
            let drag = ctx.dragged_id();
            frame(vec![button(to, false)]);
            let commands = frame(vec![Event::Copy]).0.platform_output.commands;
            println!("drag {from:?} -> {to:?} owner={drag:?} clipboard={commands:?}");
            assert!(
                matches!(commands.as_slice(), [OutputCommand::CopyText(s)] if s == expected),
                "expected {expected:?}, got {commands:?}"
            );
            assert_eq!(*owner.get_or_insert(drag.unwrap()), drag.unwrap());
        }
    }
}
