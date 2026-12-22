//! Picker painters and the input state of the palette's session over
//! `host::picker::PickerState`.
//!
//! The field is egui's own text edit and the rows are egui's own buttons, so
//! editing, selection, clicks and accessibility behave as everywhere else.
//! Order is kept by the host: `PlexiApp::route_palette_input` lets the field
//! see only the edits that precede the delivery's first picker command, and
//! applies that command after the field has drawn (stint 1391).

use plexi_host_model::picker::{
    Hit, InputOrigin, PickerCommand, PickerState, PreviewBody, PreviewStatus, RowKey, Step,
    StopIcon,
};
use crate::ui::{
    list::{self, ListRow, ListRowPips},
    scope_switcher::{ScopeChoice, ScopeIcon, ScopeSwitcher},
    style,
    text_field::TextField,
    theme::Colors,
};

/// The palette's input state across passes: the field's draft, keyboard
/// input waiting for the field, and the pointer gestures its sessions own.
#[derive(Debug, Default)]
pub(crate) struct PickerInput {
    /// The native field's buffer. During IME composition it holds preedit,
    /// so it is published as the query only while nothing is composing.
    pub(crate) draft: String,
    /// An IME composition is open in the field.
    pub(crate) composing: bool,
    /// This delivery's keyboard input that follows a field edit or a pointer
    /// activation, with its position: applied after the field and rows drew.
    pub(crate) after_draw: Vec<(usize, egui::Event, InputOrigin)>,
    /// Where this delivery released a button or asked for an accessibility
    /// action while the palette owned input: a row or scrim activation, if
    /// the draw finds one, acts there.
    pub(crate) activation_at: Option<(usize, InputOrigin)>,
    /// This delivery's edits left for the field, removed once it has drawn.
    pub(crate) fed: Vec<egui::Event>,
    /// Where this delivery last moved the pointer while the palette owned it.
    pub(crate) hover_at: Option<usize>,
    /// Keyboard input whose edit needs another field pass, in order. It
    /// precedes the next delivery and expires with the session.
    pub(crate) waiting: Vec<(egui::Event, InputOrigin)>,
    /// The field's text was replaced (a Tab completion): the caret moves to
    /// its end on the next draw.
    pub(crate) caret_to_end: bool,
    /// The focus-stack opening this session's palette stands for.
    pub(crate) opening: Option<crate::host::focus_stack::OpeningId>,
    /// The pass whose input the open session owned when `App::logic` began.
    pub(crate) owned_pass: Option<u64>,
    /// A Cmd+P found in this delivery: the host actions it resolved to, run
    /// once the old owner has finished the input before it.
    pub(crate) opener: Option<Vec<crate::host::keys::Action>>,
    /// The keyboard input after that Cmd+P, for the session it opens.
    pub(crate) opening_tail: Vec<(egui::Event, InputOrigin)>,
    /// Buttons a session pressed and has not released: that gesture's moves
    /// and release stay the session's after it closes.
    pub(crate) held: Vec<egui::PointerButton>,
    /// Buttons pressed while the palette did not own input, not yet
    /// released: the press's owner keeps its moves and release.
    pub(crate) pane_held: Vec<egui::PointerButton>,
    /// A session began a phased scroll that has not ended.
    pub(crate) scrolling: bool,
    /// The rows as drawn and the modal frame, for tests that point at what
    /// the person saw.
    #[cfg(test)]
    pub(crate) drawn: Option<(Vec<(egui::Rect, RowKey)>, egui::Rect)>,
}

impl PickerInput {
    /// A new session over `query`.
    pub(crate) fn reset(&mut self, query: &str) {
        self.draft = query.to_owned();
        self.opening = None;
        self.caret_to_end = false;
        self.composing = false;
        self.after_draw.clear();
        self.fed.clear();
        self.activation_at = None;
        self.hover_at = None;
        self.waiting.clear();
        #[cfg(test)]
        {
            self.drawn = None;
        }
    }

    /// The drawn rows' centers and the modal frame.
    #[cfg(test)]
    pub(crate) fn presented_layout(&self) -> Option<(Vec<egui::Pos2>, egui::Rect)> {
        self.drawn
            .as_ref()
            .map(|(rows, modal)| (rows.iter().map(|(rect, _)| rect.center()).collect(), *modal))
    }
}

/// The picker command a key press means, or `None` for a key the field
/// edits with (or nobody wants). Host chords are resolved before this.
pub(crate) fn picker_key<C>(event: &egui::Event, composing: bool) -> Option<PickerCommand<C>> {
    use egui::{Event, Key, Modifiers};
    let Event::Key {
        key,
        pressed: true,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    // The host's platform-aware exact matcher: a native Cmd chord also sets
    // `mac_cmd`, and Shift+Tab must not read as Tab.
    let is = |pattern: Modifiers| {
        crate::host::keys::modifiers_match_exact_for_os(
            modifiers,
            &pattern,
            cfg!(target_os = "macos"),
        )
    };
    match key {
        Key::Escape if is(Modifiers::NONE) => Some(PickerCommand::Back),
        Key::Tab if is(Modifiers::SHIFT) => Some(PickerCommand::PrevStop),
        Key::Tab if is(Modifiers::NONE) => Some(PickerCommand::NextStop),
        Key::ArrowDown if is(Modifiers::NONE) => Some(PickerCommand::Move(Step::Down)),
        Key::ArrowUp if is(Modifiers::NONE) => Some(PickerCommand::Move(Step::Up)),
        Key::J if is(Modifiers::COMMAND) => Some(PickerCommand::Move(Step::Down)),
        Key::K if is(Modifiers::COMMAND) => Some(PickerCommand::Move(Step::Up)),
        Key::Enter if is(Modifiers::COMMAND) && !composing => Some(PickerCommand::ShowActions),
        // Enter during composition confirms it and belongs to the IME.
        Key::Enter if is(Modifiers::NONE) && !composing => {
            Some(PickerCommand::Accept(None, Default::default()))
        }
        _ => None,
    }
}

/// Input the field edits with: text, clipboard, IME and key presses that
/// are no picker command.
pub(crate) fn is_field_input(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::Text(_)
            | egui::Event::Paste(_)
            | egui::Event::Copy
            | egui::Event::Cut
            | egui::Event::Ime(_)
            | egui::Event::Key { pressed: true, .. }
    )
}

/// The scope icons for the picker's stops, in Tab order.
fn stop_choices<C: Clone + Eq + std::fmt::Debug>(state: &PickerState<C>) -> Vec<ScopeChoice<'static>> {
    state
        .stops()
        .iter()
        .map(|stop| ScopeChoice {
            label: stop.label,
            icon: match stop.icon {
                StopIcon::Commands => ScopeIcon::Commands,
                StopIcon::Files => ScopeIcon::Files,
                StopIcon::Agents => ScopeIcon::Agents,
            },
        })
        .collect()
}

fn active_stop_index<C: Clone + Eq + std::fmt::Debug>(state: &PickerState<C>) -> Option<usize> {
    state
        .stops()
        .iter()
        .position(|stop| stop.id == state.active_stop().id)
}

/// The lowercase name of the stop Tab goes to next, for the footer hint.
/// `None` where Tab does not switch stops: one stop, or the actions step.
pub(crate) fn next_stop_label<C: Clone + Eq + std::fmt::Debug>(
    state: &PickerState<C>,
) -> Option<String> {
    if state.showing_actions() || state.stops().len() < 2 {
        return None;
    }
    let choices = stop_choices(state);
    Some(ScopeSwitcher::new(&choices, active_stop_index(state)?).next_label())
}

/// The query field, the owner's default text surface: egui's own single-line
/// text edit over `draft` in either picker step. In the stop step the stops'
/// scope icons sit at its right end; the stop clicked, if any, is returned.
pub(crate) fn field<C: Clone + Eq + std::fmt::Debug>(
    ui: &mut egui::Ui,
    state: &PickerState<C>,
    draft: &mut String,
    id: egui::Id,
    surface: crate::ui::focus::SurfaceKey,
    colors: &Colors,
) -> Option<&'static str> {
    let choices = stop_choices(state);
    let switcher = (!state.showing_actions() && choices.len() > 1)
        .then(|| active_stop_index(state))
        .flatten()
        .map(|active| ScopeSwitcher::new(&choices, active));
    // The field paints above the scroll body so its caret is never covered.
    let stop = ui
        .scope_builder(
            egui::UiBuilder::new().layer_id(egui::LayerId::new(
                egui::Order::Tooltip,
                id.with("paint_layer"),
            )),
            |ui| {
                let placeholder = if state.showing_actions() {
                    "Search actions..."
                } else {
                    state.active_stop().placeholder
                };
                let mut field = TextField::singleline(id, placeholder)
                    .surface(surface)
                    .log_name("command_palette");
                if let Some(switcher) = &switcher {
                    field = field.end_inset(switcher.end_inset(ui));
                }
                let response = field.show(ui, draft, colors);
                switcher
                    .and_then(|switcher| switcher.show(ui, response.rect, colors.bg_active, colors))
                    .map(|index| state.stops()[index].id)
            },
        )
        .inner;
    // The field is the picker's only focus stop: Tab and Shift+Tab are
    // picker keys and must never walk egui focus to a widget behind it.
    crate::ui::focus::register_focus_trap(ui.ctx(), surface, &[id]);
    stop
}

/// The fields of the row Enter moved into, under the kept query (none for a
/// form opened on its own). The focused field is the picker's one text field
/// (`id`), so editing and input order stay the field's; the others show their
/// values and take no focus. A refused value's reason sits under the fields.
pub(crate) fn form<C: Clone + Eq + std::fmt::Debug>(
    ui: &mut egui::Ui,
    state: &PickerState<C>,
    input: &mut PickerInput,
    id: egui::Id,
    surface: crate::ui::focus::SurfaceKey,
    colors: &Colors,
) {
    let Some(form) = state.form() else {
        return;
    };
    let shown = |ui: &mut egui::Ui, salt: egui::Id, hint: &str, value: &str| {
        let mut value = value.to_owned();
        ui.add_enabled_ui(false, |ui| {
            TextField::singleline(salt, hint).show(ui, &mut value, colors);
        });
    };
    if !form.alone() {
        let placeholder = state.active_stop().placeholder;
        shown(ui, id.with("kept_query"), placeholder, state.query());
        ui.add_space(style::SPACE_MD);
    }
    if let Some(row) = state.selected_row() {
        crate::ui::typography::body_strong(ui, row.title.as_str(), colors);
        if !row.secondary.is_empty() {
            crate::ui::typography::caption(ui, row.secondary.as_str(), colors);
        }
    }
    if std::mem::take(&mut input.caret_to_end) {
        let mut text_state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
        let end = egui::text::CCursor::new(input.draft.chars().count());
        text_state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(end)));
        text_state.store(ui.ctx(), id);
    }
    for (index, (field, value)) in form.fields().iter().zip(form.values()).enumerate() {
        ui.add_space(style::SPACE_SM);
        crate::ui::typography::caption_strong(ui, field.label.as_str(), colors);
        if index == form.focused() {
            TextField::singleline(id, field.label.as_str())
                .surface(surface)
                .log_name("command_palette")
                .show(ui, &mut input.draft, colors);
        } else {
            shown(ui, id.with(("field", index)), field.label.as_str(), value);
        }
    }
    if let Some(reason) = form.error() {
        ui.add_space(style::SPACE_SM);
        crate::ui::typography::body(ui, reason, colors);
    }
    crate::ui::focus::register_focus_trap(ui.ctx(), surface, &[id]);
}

/// What the person did to the drawn rows this pass.
#[derive(Debug, Default)]
pub(crate) struct RowsResponse {
    /// A row egui reports clicked (pointer or accessibility), with the
    /// stamp of the answer that drew it.
    pub clicked: Option<Hit>,
    /// The row under the pointer; it selects only if the pointer moved in
    /// this delivery.
    pub hovered: Option<Hit>,
    pub action: Option<(Hit, u64, &'static str)>,
    pub stop: Option<&'static str>,
    /// Every actionable row's clipped rect, for tests.
    #[cfg(test)]
    pub rects: Vec<(egui::Rect, RowKey)>,
}

/// Result rows with group headers, each egui's own clickable row. A row's
/// widget id is its key plus the stamp of the answer that drew it, so a
/// press or accessibility target from an earlier answer can never click the
/// row that now holds its place. `pips` decorates a row by key with the
/// shared pane-state lane.
pub(crate) fn results<C: Clone + Eq + std::fmt::Debug>(
    ui: &mut egui::Ui,
    state: &PickerState<C>,
    max_height: f32,
    pips: &dyn Fn(&RowKey) -> Option<ListRowPips>,
    colors: &Colors,
) -> RowsResponse {
    let mut out = RowsResponse::default();
    if state.showing_actions() {
        return actions(ui, state, max_height, colors);
    }
    let notice = if state.is_partial() {
        Some(state.active_stop().progress_text)
    } else if state.is_capped() {
        Some(CAPPED_TEXT)
    } else {
        state.source_error()
    };
    if state.rows().is_empty() {
        let top = ui.cursor().top();
        if !state.is_loading() && state.source_error().is_none() {
            line(ui, state.active_stop().empty_text, colors);
        }
        if let Some(notice) = notice {
            line(ui, notice, colors);
        }
        if state.is_loading() {
            // Rows may still arrive: hold the list's height so the modal
            // does not jump when they land.
            let used = ui.cursor().top() - top;
            ui.add_space((max_height - used).max(0.0));
        }
        return out;
    }
    // The notice line comes out of the list's height, so the modal keeps its
    // size when the notice comes and goes.
    let list_height = match notice {
        Some(_) => {
            let row_height = ui.fonts_mut(|fonts| {
                fonts.row_height(&egui::FontId::proportional(style::TEXT_HINT))
            });
            max_height - row_height - ui.spacing().item_spacing.y
        }
        None => max_height,
    };
    let reveal_id = ui.id().with("picker_reveal_epoch");
    let last_reveal = ui.ctx().data(|d| d.get_temp::<u64>(reveal_id));
    // Spent only when the selected row receives it: while a new query
    // loads, the old rows have no selection and the reveal waits for one.
    let reveal = last_reveal != Some(state.reveal_epoch());
    let stamp = state.rows_stamp();
    let content_width = list::scroll_content_width(ui);
    egui::ScrollArea::vertical()
        // animated(false): required by scroll_row_into_view — see src/ui/list.rs.
        .animated(false)
        .id_salt("picker_results")
        .max_height(list_height)
        .min_scrolled_height(list_height)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(content_width);
            let mut group: Option<&str> = None;
            for row in state.rows() {
                if group != Some(row.group) {
                    group = Some(row.group);
                    if !row.group.is_empty() {
                        ui.add_space(style::SPACE_XS);
                        crate::ui::typography::caption(ui, row.group, colors);
                        ui.add_space(style::SPACE_XS);
                    }
                }
                let is_selected = state.selected() == Some(&row.key);
                let secondary = row.unavailable.as_deref().unwrap_or(row.secondary.as_str());
                let age = row
                    .attention
                    .filter(|rank| rank.last_interaction_at != 0)
                    .map(|rank| {
                        crate::agent::fleet::format_age(
                            crate::platform::clock::now_secs(),
                            rank.last_interaction_at / 1000,
                        )
                    });
                let chips: Vec<_> = row.chips.iter().copied().chain(age.as_deref()).collect();
                let mut list_row = ListRow::new(&row.title)
                    .metadata_chips(&chips)
                    .secondary(secondary)
                    .selected(is_selected);
                if let Some(row_pips) = pips(&row.key) {
                    list_row = list_row.pane_pips(row_pips);
                }
                let response = ui
                    .push_id((&row.key, stamp.generation, stamp.revision), |ui| {
                        list_row.show(ui, colors)
                    })
                    .inner;
                if is_selected {
                    response.scroll_into_view(ui, reveal);
                    if reveal && !ui.ctx().will_discard() {
                        ui.ctx()
                            .data_mut(|d| d.insert_temp(reveal_id, state.reveal_epoch()));
                    }
                }
                let hit = || Hit {
                    stamp,
                    key: row.key.clone(),
                };
                // A click on an unavailable row reaches the picker, which says why it is refused.
                if response.row_clicked() {
                    out.clicked = Some(hit());
                }
                if row.unavailable.is_some() {
                    continue;
                }
                if response.row_hovered() {
                    out.hovered = Some(hit());
                }
                #[cfg(test)]
                {
                    let clipped = response.rect().intersect(ui.clip_rect());
                    if clipped.is_positive() {
                        out.rects.push((clipped, row.key.clone()));
                    }
                }
            }
        });
    if let Some(notice) = notice {
        line(ui, notice, colors);
    }
    out
}

/// The picker's footer: the key hints, or in their place the reason the
/// last activation was refused while its selection and query stand.
pub(crate) fn footer<C: Clone + Eq + std::fmt::Debug>(
    ui: &mut egui::Ui,
    state: &PickerState<C>,
    hints: &[crate::ui::hints::HintGroup],
    colors: &Colors,
) {
    let Some(notice) = state.notice() else {
        crate::ui::hints::HintBar::new(hints).show(ui, colors);
        return;
    };
    // The same gap above as the hint bar, so the modal does not jump.
    ui.add_space(style::SPACE_MD);
    let surface = crate::ui::foreground::Surface::over(colors.bg_darkest, colors.bg_sidebar);
    let color = surface.foreground(colors.warning, crate::ui::foreground::Role::SmallText);
    ui.vertical_centered(|ui| {
        ui.set_min_height(crate::ui::shortcuts::chip_row_height(ui));
        ui.add(
            egui::Label::new(
                egui::RichText::new(notice)
                    .size(style::TEXT_HINT)
                    .color(color),
            )
            .wrap(),
        );
    });
}

/// Shown below an answer whose source stopped at a limit.
const CAPPED_TEXT: &str = "Index limit reached; some files may be missing";

/// One line of dim text in the results column.
fn line(ui: &mut egui::Ui, text: &str, colors: &Colors) {
    ui.scope(|ui| {
        ui.set_max_width(ui.available_width());
        crate::ui::labels::description_label(ui, text, colors);
    });
}

/// The font a text preview paints in: the terminals' monospace face at the
/// global `font_size` (never a pane's zoom).
fn preview_font(font_size: f32) -> egui::FontId {
    crate::ui::theme::terminal_font(font_size).font_type()
}

/// The selected row's preview, filling the half it is given. `image` is the
/// uploaded texture of the selected row, when it has one. `font_size` is the
/// global config font size.
pub(crate) fn preview<C: Clone + Eq + std::fmt::Debug>(
    ui: &mut egui::Ui,
    state: &PickerState<C>,
    image: Option<&egui::TextureHandle>,
    height: f32,
    font_size: f32,
    colors: &Colors,
) {
    let Some(status) = state.preview() else {
        return;
    };
    let title = state
        .selected()
        .and_then(|key| state.rows().iter().find(|row| row.key == *key))
        .map_or("", |row| row.title.as_str());
    egui::Frame::new()
        .fill(colors.bg_active)
        .stroke(style::hairline_border(colors.border))
        .corner_radius(style::RADIUS_MD)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let inner_height = (height - style::SPACE_XL).max(style::LIST_ROW_H);
            ui.set_min_height(inner_height);
            match status {
                PreviewStatus::Loading => {
                    crate::ui::typography::body_strong(ui, title, colors);
                    crate::ui::typography::caption(ui, "Loading", colors);
                }
                PreviewStatus::Ready(PreviewBody::Note(note)) => {
                    crate::ui::typography::caption(ui, note.as_str(), colors);
                }
                PreviewStatus::Ready(PreviewBody::Text {
                    text,
                    truncated,
                    spans,
                    ..
                }) => {
                    let content_width = list::scroll_content_width(ui);
                    // Salted by the selected row so each file keeps its own scroll offset.
                    let scroll_salt = format!("picker_preview:{:?}", state.selected());
                    egui::ScrollArea::vertical()
                        .id_salt(scroll_salt)
                        .max_height(inner_height)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(content_width);
                            let job = crate::ui::syntax::layout_job(
                                text,
                                spans,
                                &preview_font(font_size),
                                colors,
                                colors.bg_active,
                                false,
                            );
                            ui.add(egui::Label::new(job).wrap());
                            if *truncated {
                                crate::ui::typography::caption(ui, "truncated", colors);
                            }
                        });
                }
                PreviewStatus::Ready(PreviewBody::Image { width, height }) => {
                    let Some(texture) = image else {
                        crate::ui::typography::caption(ui, "Loading", colors);
                        return;
                    };
                    let size = egui::vec2(*width as f32, *height as f32);
                    ui.add(
                        egui::Image::from_texture(egui::load::SizedTexture::new(
                            texture.id(),
                            size,
                        ))
                        .max_size(egui::vec2(ui.available_width(), inner_height))
                        .maintain_aspect_ratio(true),
                    );
                }
            }
        });
}

fn actions<C: Clone + Eq + std::fmt::Debug>(
    ui: &mut egui::Ui,
    state: &PickerState<C>,
    max_height: f32,
    colors: &Colors,
) -> RowsResponse {
    let mut out = RowsResponse::default();
    let (Some(key), Some(opening)) = (state.selected(), state.actions_opening()) else {
        return out;
    };
    let stamp = state.rows_stamp();
    let reveal_id = ui.id().with("picker_action_reveal");
    let reveal = ui.ctx().data(|d| d.get_temp::<u64>(reveal_id)) != Some(state.reveal_epoch());
    let content_width = list::scroll_content_width(ui);
    egui::ScrollArea::vertical()
        .animated(false)
        .id_salt("picker_actions")
        .max_height(max_height)
        .min_scrolled_height(max_height)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(content_width);
            let actions = state.visible_actions();
            if actions.is_empty() {
                crate::ui::typography::caption(ui, "No matching actions", colors);
            }
            let selected = state.selected_action();
            for action in actions {
                let selected = selected == Some(action);
                let response = ui
                    .push_id((key, stamp, opening, action.id), |ui| {
                        ListRow::new(action.label)
                            .secondary(action.chord.unwrap_or_default())
                            .selected(selected)
                            .show(ui, colors)
                    })
                    .inner;
                if selected && reveal {
                    response.scroll_into_view(ui, true);
                    if !ui.ctx().will_discard() {
                        ui.ctx()
                            .data_mut(|d| d.insert_temp(reveal_id, state.reveal_epoch()));
                    }
                }
                if response.row_clicked() {
                    out.action = Some((
                        Hit {
                            stamp,
                            key: key.clone(),
                        },
                        opening,
                        action.id,
                    ));
                }
            }
        });
    out
}

#[cfg(test)]
#[path = "picker_tests.rs"]
mod tests;
