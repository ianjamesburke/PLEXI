//! One drag target behind the transcript's click targets. Read the galleys
//! produced by the actual layout so wrapping, markdown and links agree with
//! what the user sees.
use std::collections::BTreeMap;
use std::sync::Arc;

use egui::{text::CCursor, text_selection::CCursorRange, Id, PointerButton, Pos2, Ui};

use super::button::{self, CopyButtonLabel};
use super::foreground::{Role, Surface};
use super::{layout_report, style, theme::Colors};

pub(crate) struct Transcript<'a> {
    owner: egui::Response,
    origin: Pos2,
    first_shape: usize,
    messages: Vec<(usize, &'a str)>,
}

// Content coordinates survive scrolling even when egui culls the anchor.
// The message number orders left and right bubbles independently of x.
#[derive(Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
struct Key {
    message: usize,
    y: i32,
    x: i32,
}

#[derive(Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
struct Point(Key, usize);

struct Run {
    key: Key,
    shape: egui::layers::ShapeIdx,
    pos: Pos2,
    galley: Arc<egui::Galley>,
}

#[derive(Clone, Default)]
struct Selection {
    anchor: Option<Point>,
    head: Option<Point>,
    // Retain only during a drag. Labels outside the viewport aren't painted.
    fragments: BTreeMap<Key, (String, i32)>,
    copied_span: String,
    context_message: Option<usize>,
}

fn count(ui: &Ui) -> usize {
    ui.ctx()
        .graphics(|g| g.get(ui.layer_id()).map_or(0, |l| l.next_idx().0))
}

fn controls(ui: &Ui) -> Id {
    Id::new(("transcript_controls", ui.layer_id()))
}

type Controls = Vec<std::ops::Range<usize>>;

/// Keep an action clickable without treating its painted label as message text.
pub(crate) fn control<R>(ui: &mut Ui, draw: impl FnOnce(&mut Ui) -> R) -> R {
    let start = count(ui);
    let result = draw(ui);
    let end = count(ui);
    if start != end {
        let id = controls(ui);
        ui.data_mut(|d| {
            if let Some(mut ranges) = d.remove_temp::<Controls>(id) {
                ranges.push(start..end);
                d.insert_temp(id, ranges);
            }
        });
    }
    result
}

impl<'a> Transcript<'a> {
    pub(crate) fn begin(ui: &mut Ui, conversation: &str) -> Self {
        ui.style_mut().interaction.selectable_labels = false;
        let id = ui.make_persistent_id(("transcript_selection", conversation));
        let owner = ui
            // layout-raw: src/ui/transcript.rs: register the viewport below clickable descendants.
            .interact(ui.clip_rect(), id, egui::Sense::click_and_drag())
            .on_hover_and_drag_cursor(egui::CursorIcon::Text);
        ui.data_mut(|d| d.insert_temp(controls(ui), Controls::new()));
        let origin = ui.min_rect().min;
        // A wheel jump can leave a gap between successive viewports. Include
        // only that gap in this pass so the same layout supplies all text,
        // including parts of a message straddling either viewport.
        if owner.dragged_by(PointerButton::Primary) {
            let viewport = owner.rect.translate(-origin.to_vec2());
            let previous =
                ui.data_mut(|d| std::mem::replace(d.get_temp_mut_or(id, viewport), viewport));
            if !owner.drag_started() && !viewport.intersects(previous) {
                let mut capture = owner.rect;
                capture.min.y = capture.min.y.min(previous.bottom() + origin.y);
                capture.max.y = capture.max.y.max(previous.top() + origin.y);
                ui.set_clip_rect(capture);
            }
        }
        Self {
            owner,
            first_shape: count(ui),
            origin,
            messages: Vec::new(),
        }
    }

    pub(crate) fn message(&mut self, ui: &Ui, source: &'a str) {
        self.messages.push((count(ui), source));
    }

    fn runs(&self, ui: &Ui, excluded: &[std::ops::Range<usize>]) -> Vec<Run> {
        let mut runs = Vec::new();
        ui.ctx().graphics(|g| {
            let Some(list) = g.get(ui.layer_id()) else {
                return;
            };
            for (i, entry) in list.all_entries().enumerate().skip(self.first_shape) {
                let egui::Shape::Text(t) = &entry.shape else {
                    continue;
                };
                if t.galley.job.text.trim_matches('\n').is_empty()
                    || excluded.iter().any(|r| r.contains(&i))
                {
                    continue;
                }
                let Some(first) = t.galley.rows.first() else {
                    continue;
                };
                let message = self.messages.partition_point(|(end, _)| *end <= i);
                if message >= self.messages.len() {
                    continue;
                }
                let start = t.pos - self.origin + first.rect_without_leading_space().min.to_vec2();
                let key = Key {
                    message,
                    y: start.y.round() as i32,
                    x: start.x.round() as i32,
                };
                runs.push(Run {
                    key,
                    shape: egui::layers::ShapeIdx(i),
                    pos: t.pos,
                    galley: t.galley.clone(),
                });
            }
        });
        runs
    }

    pub(crate) fn finish(self, ui: &mut Ui, colors: &Colors) {
        let id = self.owner.id;
        let viewport = self.owner.rect;
        if ui.clip_rect() != viewport {
            // The extra galleys are for copying only. Re-clip every shape,
            // including frames and controls, before the layer is submitted.
            ui.set_clip_rect(viewport);
            ui.ctx().graphics_mut(|g| {
                if let Some(list) = g.get_mut(ui.layer_id()) {
                    for i in self.first_shape..list.next_idx().0 {
                        list.mutate_shape(egui::layers::ShapeIdx(i), |entry| {
                            entry.clip_rect = entry.clip_rect.intersect(viewport);
                        });
                    }
                }
            });
        }
        let excluded = ui
            .data_mut(|d| d.remove_temp::<Controls>(controls(ui)))
            .unwrap_or_default();
        let mut state = ui
            .data_mut(|d| d.remove_temp::<Selection>(id))
            .unwrap_or_default();
        let dragging = self.owner.dragged_by(PointerButton::Primary);
        let context = self.owner.secondary_clicked();
        let menu = self.owner.context_menu_opened();
        let clear = ui.input(|i| {
            i.key_pressed(egui::Key::Escape)
                || (!menu
                    && (i.pointer.primary_pressed()
                        || i.events
                            .iter()
                            .any(|e| matches!(e, egui::Event::Text(_) | egui::Event::Paste(_)))))
        });
        if clear
            || state
                .anchor
                .is_some_and(|a| a.0.message >= self.messages.len())
        {
            state = Selection::default();
        }
        if !dragging && !context && !menu && state.anchor.is_none() {
            return;
        }
        let mut runs = self.runs(ui, &excluded);
        if context {
            state.context_message = self
                .owner
                .interact_pointer_pos()
                .and_then(|p| hit(&runs, p))
                .map(|p| p.0.message);
        }
        if dragging {
            for run in &runs {
                state.fragments.entry(run.key).or_insert_with(|| {
                    (
                        run.galley.job.text.clone(),
                        run.galley.size().y.round() as i32,
                    )
                });
            }
            runs.retain(|run| viewport.intersects(run.galley.rect.translate(run.pos.to_vec2())));
            if state.anchor.is_none() {
                state.anchor = ui
                    .input(|i| i.pointer.press_origin())
                    .and_then(|p| hit(&runs, p));
            }
            if let Some(point) = self
                .owner
                .interact_pointer_pos()
                .and_then(|p| hit(&runs, p))
            {
                state.head = Some(point);
            }
        }
        if let (Some(a), Some(b)) = (state.anchor, state.head) {
            let (start, end) = (a.min(b), a.max(b));
            if !state.fragments.is_empty()
                && (!dragging || ui.input(|i| i.events.contains(&egui::Event::Copy)))
            {
                state.copied_span = selected(&state.fragments, start, end);
                if !dragging {
                    state.fragments.clear();
                }
            }
            paint(ui, &runs, start, end, colors);
        }
        if !state.copied_span.is_empty() && ui.input(|i| i.events.contains(&egui::Event::Copy)) {
            copy(ui, &state.copied_span, "selection");
        }
        self.owner.context_menu(|ui| {
            let selection = &state.copied_span;
            if ui
                .add_enabled_ui(!selection.is_empty(), |ui| {
                    button::menu_item(ui, "Copy", colors)
                })
                .inner
                .clicked()
            {
                copy(ui, selection, "selection");
                ui.close();
            }
            if let Some((_, source)) = state.context_message.and_then(|n| self.messages.get(n)) {
                if button::menu_item(ui, "Copy message", colors).clicked() {
                    copy(ui, source, "message");
                    ui.close();
                }
            }
        });
        ui.data_mut(|d| d.insert_temp(id, state));
    }
}

fn copy(ui: &Ui, text: &str, kind: &str) {
    ui.ctx().copy_text(text.to_owned());
    log::info!("assistant transcript: copied {kind}");
}

/// Vertical gaps snap to the preceding end or following start. Resolve
/// horizontal distance only within a line (including inline markdown runs).
fn hit(runs: &[Run], p: Pos2) -> Option<Point> {
    runs.iter()
        .flat_map(|run| {
            run.galley.rows.iter().map(move |row| {
                let rect = row
                    .rect_without_leading_space()
                    .translate(run.pos.to_vec2());
                let dy = (p.y - rect.bottom()).max(rect.top() - p.y).max(0.);
                (run, dy, rect.distance_sq_to_pos(p))
            })
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)))
        .map(|(run, _, _)| {
            let local = p - run.pos;
            let index = if local.y > run.galley.rect.bottom() {
                run.galley.end().index
            } else if local.y < run.galley.rect.top() {
                0
            } else {
                run.galley.cursor_from_pos(local).index
            };
            Point(run.key, index)
        })
}

fn selected(fragments: &BTreeMap<Key, (String, i32)>, start: Point, end: Point) -> String {
    let mut text = String::new();
    let mut previous = start.0.message;
    let mut bottom = i32::MIN;
    for (&key, (body, height)) in fragments.range(start.0..=end.0) {
        let from = if key == start.0 { start.1 } else { 0 };
        let to = if key == end.0 { end.1 } else { usize::MAX };
        if !text.is_empty() && (previous != key.message || bottom <= key.y) {
            text.push('\n');
        }
        text.extend(body.chars().skip(from).take(to.saturating_sub(from)));
        previous = key.message;
        bottom = key.y + height;
    }
    text.trim_matches('\n').to_owned()
}

fn paint(ui: &Ui, runs: &[Run], start: Point, end: Point, colors: &Colors) {
    let layer = ui.layer_id();
    // The default stroke is the accent itself, which disappears on a
    // tinted selection. Resolve one opaque pair over every bubble and fence.
    let mut visuals = ui.visuals().clone();
    visuals.selection.bg_fill = colors.accent;
    visuals.selection.stroke.color = colors.text_on(colors.accent);
    ui.ctx().graphics_mut(|g| {
        let Some(list) = g.get_mut(layer) else { return };
        for run in runs.iter().filter(|r| (start.0..=end.0).contains(&r.key)) {
            let a = if run.key == start.0 {
                CCursor::new(start.1)
            } else {
                run.galley.begin()
            };
            let b = if run.key == end.0 {
                CCursor::new(end.1)
            } else {
                run.galley.end()
            };
            list.mutate_shape(run.shape, |entry| {
                if let egui::Shape::Text(t) = &mut entry.shape {
                    egui::text_selection::visuals::paint_text_selection(
                        &mut t.galley,
                        &visuals,
                        &CCursorRange::two(a, b),
                        None,
                    );
                }
            });
        }
    });
}

/// The same inert, selectable content and separate action for fences and
/// literal audit reports. The button never occupies a code line.
pub(crate) fn copy_block(ui: &mut Ui, colors: &Colors, width: f32, mut job: egui::text::LayoutJob) {
    let surface = Surface::over(colors.bg_active, colors.code_bg);
    for section in &mut job.sections {
        section.format.color = surface.foreground(section.format.color, Role::SmallText);
    }
    let mut capture = layout_report::Capture::begin(ui.painter(), "assistant_transcript");
    capture.scrolling();
    let frame = egui::Frame::new()
        .inner_margin(style::SPACE_SM as i8)
        .corner_radius(style::RADIUS_MD)
        .fill(colors.code_bg)
        .stroke(egui::Stroke::new(1.0_f32, colors.border));
    let inner_width = (width.min(ui.available_width()) - frame.total_margin().sum().x).max(0.);
    let response = frame.show(ui, |ui| {
        ui.vertical(|ui| {
            ui.set_width(inner_width);
            ui.visuals_mut().override_text_color = None;
            let start = count(ui);
            let label = CopyButtonLabel {
                action: "Copy",
                surface: surface.fill,
                visible: true,
                focusable: false,
            };
            let id = ui.next_auto_id().with("copy_block");
            let action = control(ui, |ui| {
                ui.scope(|ui| {
                    if button::copy_button_with_label(ui, id, &job.text, colors, Some(label)) {
                        log::info!("assistant transcript: copied block");
                    }
                })
                .response
                .rect
            });
            let painted_label = ui.ctx().graphics(|g| {
                g.get(ui.layer_id())?
                    .all_entries()
                    .skip(start)
                    .find_map(|entry| {
                        if let egui::Shape::Text(t) = &entry.shape {
                            Some(t.galley.job.text.clone())
                        } else {
                            None
                        }
                    })
            });
            job.wrap.max_width = inner_width;
            let galley = ui.fonts_mut(|f| f.layout_job(job));
            let body = ui.add(egui::Label::new(galley.clone()).selectable(false));
            if body.rect.intersects(ui.clip_rect()) {
                capture.text_slot("body", &galley, body.rect);
            }
            (action, painted_label)
        })
        .inner
    });
    let (hit, painted_label) = response.inner;
    let mut actions = Vec::new();
    if hit.intersects(ui.clip_rect()) {
        actions.push(layout_report::Action {
            id: "copy".into(),
            name: "Copy".into(),
            painted_label: painted_label.unwrap_or_default(),
            hit,
            minimum: egui::Vec2::splat(style::BUTTON_H_MD),
            inactive: false,
        });
    }
    capture.finish(
        ui.painter(),
        response.response.rect,
        colors.bg_active,
        actions,
        vec![],
    );
}
