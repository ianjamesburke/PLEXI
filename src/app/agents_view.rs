//! Native master/detail fleet pane. State comes from the host's pure projection.
use crate::agent::fleet::{filter_matches, AgentRow, AgentsView, DisplayState};
use plexi_protocol::FleetFilter;
use crate::app::view_trait::{KeyDisposition, View, ViewCommand, ViewRenderContext};
use crate::ui::button::{ButtonKind, KitButton};
use crate::ui::list::ListRow;

pub enum FleetAction {
    Seen(u64),
    Dismiss(u64),
    Reply {
        pane_id: u64,
        from_pane_id: u64,
        text: String,
    },
    ReviewAttention {
        pane_id: u64,
    },
}

#[derive(Default)]
pub struct AgentsPaneView {
    view: AgentsView,
    filter: FleetFilter,
    selected: Option<u64>,
    replying: bool,
    focus_reply: bool,
    reply: String,
    commands: Vec<ViewCommand>,
}
impl AgentsPaneView {
    fn rows(&self) -> Vec<&AgentRow> {
        self.view
            .tasks
            .iter()
            .flat_map(|t| &t.rows)
            .chain(self.view.older.iter())
            .filter(|r| filter_matches(self.filter, r))
            .collect()
    }
    fn jump(&mut self) {
        if let Some(pane_id) = self
            .selected
            .filter(|id| self.rows().iter().any(|r| r.pane_id == *id && r.live))
        {
            self.commands.push(ViewCommand::ForwardPaneRequest {
                request: plexi_protocol::HostRequest::FocusPane { pane_id },
                origin: crate::broker::caller::RequestOrigin::HostUi,
            });
        }
    }
    fn answer(&mut self) {
        let row = self
            .rows()
            .into_iter()
            .find(|r| Some(r.pane_id) == self.selected);
        match row.and_then(|r| r.blocked_on.as_ref()) {
            Some(
                crate::agent::fleet::BlockedOn::Agent { .. }
                | crate::agent::fleet::BlockedOn::Message { .. },
            ) => {
                self.replying = true;
                self.focus_reply = true;
            }
            Some(_) => {
                if let Some(pane_id) = self.selected {
                    self.commands
                        .push(ViewCommand::Fleet(FleetAction::ReviewAttention { pane_id }));
                }
            }
            None => {}
        }
    }
    fn dismiss(&mut self) {
        if let Some(row) = self
            .rows()
            .into_iter()
            .find(|r| Some(r.pane_id) == self.selected)
        {
            if row.display_state == DisplayState::DoneUnseen {
                self.commands
                    .push(ViewCommand::Fleet(FleetAction::Seen(row.pane_id)));
            } else if row.display_state.is_failure_like() {
                self.commands
                    .push(ViewCommand::Fleet(FleetAction::Dismiss(row.pane_id)));
            }
        }
    }
    fn indicator(
        row: &AgentRow,
        colors: &crate::ui::theme::Colors,
    ) -> (&'static str, egui::Color32) {
        match row.display_state {
            DisplayState::Blocked if row.needs_you => {
                ("!", crate::ui::activity::needs_you_color(colors))
            }
            DisplayState::Blocked => ("■", crate::ui::activity::blocked_color(colors)),
            DisplayState::Stalled | DisplayState::Failed => ("×", colors.state_error),
            DisplayState::ExitedUnreported => ("◇", colors.warning),
            DisplayState::DoneUnseen => ("○", colors.state_waiting),
            DisplayState::Working => ("◔", colors.state_working),
            DisplayState::Idle => ("○", colors.state_waiting),
        }
    }
}
/// What a row's stored value is: an agent that exited without `agent done`
/// left output, not a result.
fn result_heading(value: &serde_json::Value) -> &'static str {
    if value["unvalidated"] == true {
        "Unvalidated output (no result)"
    } else {
        "Result"
    }
}

impl View for AgentsPaneView {
    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn type_id(&self) -> &'static str {
        "agents"
    }
    fn display_name(&self) -> String {
        "Agents".into()
    }
    fn sync_agents_view(&mut self, view: &AgentsView) {
        self.view = view.clone();
        if !self.rows().iter().any(|r| Some(r.pane_id) == self.selected) {
            self.selected = self.rows().first().map(|r| r.pane_id);
            self.replying = false;
        }
    }
    fn semantic_state(&self) -> Option<serde_json::Value> {
        Some(
            serde_json::json!({"view":self.view, "selected":self.selected, "filter":self.filter, "replying":self.replying}),
        )
    }
    fn take_pending_commands(&mut self) -> Vec<ViewCommand> {
        std::mem::take(&mut self.commands)
    }
    fn handle_key(&mut self, input: &crate::app::input_router::PlexiInput) -> KeyDisposition {
        if self.replying && input.key_pressed(egui::Key::Escape) {
            self.replying = false;
            return KeyDisposition::Consumed;
        }
        if input.modifiers().command
            || input.modifiers().ctrl
            || input.modifiers().alt
            || self.replying
        {
            return KeyDisposition::Passthrough;
        }
        // Native pane driving can deliver a key event; printable scene/OS input
        // can arrive as text. Treat the pair as one shortcut, never two actions.
        let pressed = |key, text: &str| {
            input.key_pressed(key)
                || input
                    .events()
                    .iter()
                    .any(|event| matches!(event, egui::Event::Text(value) if value == text))
        };
        if pressed(egui::Key::J, "j") || pressed(egui::Key::K, "k") {
            let rows = self.rows();
            let at = rows
                .iter()
                .position(|r| Some(r.pane_id) == self.selected)
                .unwrap_or(0);
            let next = if pressed(egui::Key::J, "j") {
                (at + 1).min(rows.len().saturating_sub(1))
            } else {
                at.saturating_sub(1)
            };
            self.selected = rows.get(next).map(|r| r.pane_id);
        } else if input.key_pressed(egui::Key::Enter) {
            self.jump();
        } else if pressed(egui::Key::A, "a") {
            self.answer();
        } else if pressed(egui::Key::X, "x") {
            self.dismiss();
        } else if pressed(egui::Key::F, "f") {
            self.filter = self.filter.next();
            self.selected = self.rows().first().map(|r| r.pane_id);
        } else {
            return KeyDisposition::Passthrough;
        }
        KeyDisposition::Consumed
    }
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &ViewRenderContext<'_>) {
        let colors = ctx.colors;
        egui::Frame::new()
            .fill(colors.terminal_bg)
            .inner_margin(12)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Agents");
                    let filter_label = format!("{}  [f]", self.filter.label());
                    if ui
                        .add(KitButton::new(&filter_label, colors).kind(ButtonKind::Secondary))
                        .clicked()
                    {
                        self.filter = self.filter.next();
                    }
                });
                ui.colored_label(
                    colors.text_dim,
                    "j/k select · Enter jump · a answer · x dismiss",
                );
                ui.separator();
                if self.rows().is_empty() {
                    ui.label("No matching agents");
                    return;
                }
                let width = ui.available_width();
                let height = ui.available_height();
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2((width * 0.46).max(120.0), height),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_max_width((width * 0.46).max(120.0));
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                            egui::ScrollArea::vertical()
                                .id_salt("agents-tree")
                                .show(ui, |ui| {
                                    for task in &self.view.tasks {
                                        let rows: Vec<_> = task
                                            .rows
                                            .iter()
                                            .filter(|r| filter_matches(self.filter, r))
                                            .collect();
                                        if rows.is_empty() {
                                            continue;
                                        }
                                        ui.strong(&task.title);
                                        ui.colored_label(colors.text_dim, task.counts());
                                        for row in rows {
                                            let (shape, color) = Self::indicator(row, colors);
                                            let spawner_suffix =
                                                crate::host::pane::format_spawned_by_badge(
                                                    row.spawned_by.as_deref(),
                                                )
                                                .map(|b| format!(" · {b}"))
                                                .unwrap_or_default();
                                            let waiting_suffix =
                                                if row.pending_child_results_count > 0 {
                                                    if row.pending_child_results_count == 1 {
                                                        " · 1 result waiting".to_string()
                                                    } else {
                                                        format!(
                                                            " · {} results waiting",
                                                            row.pending_child_results_count
                                                        )
                                                    }
                                                } else {
                                                    String::new()
                                                };
                                            let label = format!(
                                                "{shape} {}  {} · {}{}{}{}  #{}",
                                                row.role,
                                                row.display_state.label(),
                                                row.age,
                                                if row.needs_you { " · needs you" } else { "" },
                                                spawner_suffix,
                                                waiting_suffix,
                                                row.pane_id
                                            );
                                            if agent_row(
                                                ui,
                                                self.selected == Some(row.pane_id),
                                                &label,
                                                color,
                                                colors,
                                            ) {
                                                self.selected = Some(row.pane_id);
                                                self.replying = false;
                                            }
                                            if let Some(reason) = &row.blocked_on {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(reason.label())
                                                            .color(colors.text_dim),
                                                    )
                                                    .truncate(),
                                                );
                                            }
                                            if let Some(reason) = &row.reason {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(reason)
                                                            .color(colors.text_dim),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(reason);
                                            }
                                            if !row.events.is_empty() {
                                                ui.small(format!(
                                                    "{} notifications",
                                                    row.events.len()
                                                ));
                                            }
                                        }
                                        ui.add_space(12.0);
                                    }
                                    let older_rows: Vec<_> = self
                                        .view
                                        .older
                                        .iter()
                                        .filter(|r| filter_matches(self.filter, r))
                                        .collect();
                                    if !older_rows.is_empty() {
                                        ui.collapsing(
                                            format!("Older ({})", older_rows.len()),
                                            |ui| {
                                                for row in older_rows {
                                                    let (shape, color) =
                                                        Self::indicator(row, colors);
                                                    let label = format!(
                                                        "{shape} {} · {}  {} · {}  #{}",
                                                        row.role,
                                                        row.task_title,
                                                        row.display_state.label(),
                                                        row.age,
                                                        row.pane_id
                                                    );
                                                    if agent_row(
                                                        ui,
                                                        self.selected == Some(row.pane_id),
                                                        &label,
                                                        color,
                                                        colors,
                                                    ) {
                                                        self.selected = Some(row.pane_id);
                                                        self.replying = false;
                                                    }
                                                    if let Some(reason) = &row.reason {
                                                        ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(reason)
                                                                    .color(colors.text_dim),
                                                            )
                                                            .truncate(),
                                                        )
                                                        .on_hover_text(reason);
                                                    }
                                                }
                                            },
                                        );
                                    }
                                });
                        },
                    );
                    ui.separator();
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), height),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            let selected = self
                                .rows()
                                .into_iter()
                                .find(|r| Some(r.pane_id) == self.selected)
                                .cloned();
                            if let Some(row) = selected {
                                egui::ScrollArea::vertical().id_salt("agents-detail").show(
                                    ui,
                                    |ui| {
                                        ui.heading(&row.role);
                                        ui.label(format!(
                                            "{} · {} · #{}",
                                            row.harness, row.task_title, row.pane_id
                                        ));
                                        ui.label(format!("Context: {}", row.context_name));
                                        if let Some(badge) =
                                            crate::host::pane::format_spawned_by_badge(
                                                row.spawned_by.as_deref(),
                                            )
                                        {
                                            ui.label(format!("Provenance: {badge}"));
                                        }
                                        if row.pending_child_results_count > 0 {
                                            ui.colored_label(
                                                colors.accent,
                                                if row.pending_child_results_count == 1 {
                                                    "1 result waiting".to_string()
                                                } else {
                                                    format!(
                                                        "{} results waiting",
                                                        row.pending_child_results_count
                                                    )
                                                },
                                            );
                                        }
                                        ui.label(format!(
                                            "Parent: {}",
                                            row.parent_pane_id
                                                .map(|p| format!("#{p}"))
                                                .unwrap_or_else(|| "none".into())
                                        ));
                                        ui.label(format!("Age: {}", row.age));
                                        if let Some(reason) = &row.blocked_on {
                                            ui.label(reason.label());
                                        }
                                        if let Some(reason) = &row.reason {
                                            ui.label(format!("Reason: {reason}"));
                                        }
                                        if let Some(hint) = &row.next_hint {
                                            ui.colored_label(
                                                colors.text_dim,
                                                format!("Next: {hint}"),
                                            );
                                        }
                                        ui.horizontal(|ui| {
                                            if ui
                                                .add_enabled(
                                                    row.live,
                                                    KitButton::new("Jump [Enter]", colors).kind(
                                                        if self.replying {
                                                            ButtonKind::Secondary
                                                        } else {
                                                            ButtonKind::Primary
                                                        },
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                self.jump();
                                            }
                                            if row.blocked_on.is_some()
                                                && ui
                                                    .add(
                                                        KitButton::new("Answer [a]", colors)
                                                            .kind(ButtonKind::Secondary),
                                                    )
                                                    .clicked()
                                            {
                                                self.answer();
                                            }
                                            if (row.display_state == DisplayState::DoneUnseen
                                                || row.display_state.is_failure_like())
                                                && ui
                                                    .add(
                                                        KitButton::new("Dismiss [x]", colors)
                                                            .kind(ButtonKind::Secondary),
                                                    )
                                                    .clicked()
                                            {
                                                self.dismiss();
                                            }
                                        });
                                        if self.replying {
                                            ui.label("Reply to worker");
                                            let response = ui.add(
                                                egui::TextEdit::multiline(&mut self.reply)
                                                    .hint_text("Your answer"),
                                            );
                                            let surface =
                                                crate::ui::focus::SurfaceKey::Pane(ctx.pane_id);
                                            crate::ui::focus::register_text_surface(
                                                ui.ctx(),
                                                surface,
                                                response.id,
                                            );
                                            if self.focus_reply {
                                                crate::ui::focus::claim_text_surface(
                                                    ui.ctx(),
                                                    surface,
                                                    response.id,
                                                );
                                                self.focus_reply = false;
                                            }
                                            if ui
                                                .add_enabled(
                                                    !self.reply.trim().is_empty(),
                                                    KitButton::new("Send reply", colors),
                                                )
                                                .clicked()
                                            {
                                                self.commands.push(ViewCommand::Fleet(
                                                    FleetAction::Reply {
                                                        pane_id: row.pane_id,
                                                        from_pane_id: ctx.pane_id,
                                                        text: std::mem::take(&mut self.reply),
                                                    },
                                                ));
                                                self.replying = false;
                                            }
                                        }
                                        if let Some(result) = &row.result {
                                            ui.separator();
                                            ui.strong(result_heading(result));
                                            ui.monospace(
                                                serde_json::to_string_pretty(result)
                                                    .unwrap_or_else(|e| {
                                                        format!("Result unavailable: {e}")
                                                    }),
                                            );
                                        }
                                        if let Some(tail) = &row.tail {
                                            ui.separator();
                                            ui.strong("Last output");
                                            ui.monospace(tail);
                                        }
                                        for event in &row.events {
                                            ui.separator();
                                            ui.strong(&event.title);
                                            ui.label(&event.body);
                                        }
                                    },
                                );
                            }
                        },
                    );
                });
            });
    }
}

/// One selectable agent row. The state colour (working, blocked, failed ...)
/// colours the primary line; the row itself is the shared list row.
fn agent_row(
    ui: &mut egui::Ui,
    selected: bool,
    label: &str,
    state_color: egui::Color32,
    colors: &crate::ui::theme::Colors,
) -> bool {
    ListRow::new(label)
        .dense()
        .selected(selected)
        .body_color(state_color)
        .show(ui, colors)
        .row_clicked()
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_exited_agents_output_is_not_headed_result() {
        use serde_json::json;
        assert_eq!(super::result_heading(&json!({"verdict":"PASS"})), "Result");
        assert_eq!(
            super::result_heading(&json!({"unvalidated":true,"text":"last words"})),
            "Unvalidated output (no result)"
        );
    }

    #[test]
    fn agent_rows_keep_their_state_colour() {
        let host = crate::testing::HostHarness::new();
        let colors = host.app.colors;
        let mut output = None;
        for frame in 0..2 {
            output = Some(host.app.ctx.run_ui(
                egui::RawInput {
                    time: Some(frame as f64),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        super::agent_row(ui, false, "Failed row", colors.danger, &colors);
                        super::agent_row(ui, false, "Working row", colors.accent, &colors);
                    });
                },
            ));
        }
        let painted = |label: &str| {
            output
                .as_ref()
                .unwrap()
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.job.text == label => {
                        Some(t.override_text_color.unwrap_or(t.fallback_color))
                    }
                    _ => None,
                })
                .expect("agent row text")
        };
        assert_ne!(painted("Failed row"), painted("Working row"));
        assert_ne!(painted("Failed row"), colors.text_primary);
    }
}
