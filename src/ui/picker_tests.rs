//! Stint 1391: the picker's key map. Ordering against the field and the
//! rows lives in `app::tests::command_palette_oracle_tests` and the
//! `ui_tests::tests::palette*` cases.

use super::*;

fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

/// Review round 3: a native macOS Cmd chord sets `mac_cmd` too; Cmd+J and
/// Cmd+K still move, and an extra modifier is no picker key.
#[test]
fn command_palette_native_command_chords_move() {
    let native_cmd = egui::Modifiers {
        command: true,
        mac_cmd: cfg!(target_os = "macos"),
        ctrl: !cfg!(target_os = "macos"),
        ..Default::default()
    };
    assert_eq!(
        picker_key::<()>(&key(egui::Key::J, native_cmd), false),
        Some(PickerCommand::Move(Step::Down))
    );
    assert_eq!(
        picker_key::<()>(&key(egui::Key::K, native_cmd), false),
        Some(PickerCommand::Move(Step::Up))
    );
    let mut with_alt = native_cmd;
    with_alt.alt = true;
    assert_eq!(picker_key::<()>(&key(egui::Key::J, with_alt), false), None);
    assert_eq!(
        picker_key::<()>(&key(egui::Key::Tab, egui::Modifiers::SHIFT), false),
        Some(PickerCommand::PrevStop)
    );
}

/// An Enter during IME composition confirms the composition: it is field
/// input, never the picker's Accept.
#[test]
fn command_palette_enter_while_composing_is_the_fields() {
    let enter = key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(
        picker_key::<()>(&enter, false),
        Some(PickerCommand::Accept(None, Default::default()))
    );
    assert_eq!(picker_key::<()>(&enter, true), None);
    assert!(is_field_input(&enter));
    assert!(is_field_input(&key(egui::Key::A, egui::Modifiers::CTRL)));
    assert!(!is_field_input(&egui::Event::PointerGone));
}

const PREVIEW_STOP: &[plexi_host_model::picker::Stop] = &[plexi_host_model::picker::Stop {
    id: "files",
    icon: StopIcon::Files,
    label: "Files",
    source: "files",
    ranking: plexi_host_model::picker::RankingPreset::Grouped,
    placeholder: "",
    empty_text: "",
    progress_text: "Working",
    preview: true,
}];

const PREVIEW_MARKER: &str = "preview-first-line";

/// A picker answered with more rows than the list holds, the first row
/// carrying a preview longer than its half.
fn overflowing_picker() -> PickerState<()> {
    let mut state = PickerState::new(PREVIEW_STOP);
    state.apply(PickerCommand::Open {
        stop: "files",
        query: String::new(),
    });
    let text = std::iter::once(PREVIEW_MARKER.to_owned())
        .chain((0..200).map(|i| format!("line {i}")))
        .collect::<Vec<_>>()
        .join("\n");
    let rows = (0..40)
        .map(|i| plexi_host_model::picker::PickerRow {
            key: RowKey::new("files", &format!("row{i}")),
            title: format!("row {i}"),
            secondary: String::new(),
            chips: Vec::new(),
            group: "",
            group_rank: 0,
            score: None,
            file_match: None,
            pinned: false,
            unavailable: None,
            attention: None,
            inline_preview: Some(PreviewBody::plain_text(text.clone(), false)),
            actions: Vec::new(),
            usage: None,
            modified: None,
            preview: Some(plexi_host_model::picker::PreviewRef::Text),
            fields: Vec::new(),
        })
        .collect();
    let generation = state.generation();
    state.apply(PickerCommand::Rows {
        generation,
        rows,
        coverage: plexi_host_model::picker::Coverage::Complete,
    });
    state
}

/// One bare pass of the results and preview halves: the widths a row and
/// the preview text were laid out at.
fn halves_pass(ctx: &egui::Context, state: &PickerState<()>, colors: &Colors) -> (f32, f32) {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0));
    let input = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    let mut row_width = 0.0;
    let output = ctx.run_ui(input, |ui| {
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(400.0);
                let rows = results(ui, state, 300.0, &|_| None, colors);
                row_width = rows.rects.first().expect("a drawn row").0.width();
            });
            ui.vertical(|ui| {
                ui.set_width(400.0);
                preview(ui, state, None, 300.0, crate::ui::theme::FONT_SIZE, colors);
            });
        });
    });
    let wrap = output
        .shapes
        .iter()
        .find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) if text.galley.text().starts_with(PREVIEW_MARKER) => {
                Some(text.galley.job.wrap.max_width)
            }
            _ => None,
        })
        .expect("the preview text was painted");
    (row_width, wrap)
}

/// Overflowing rows and preview text are laid out at their final width on
/// the first frame: the scrollbar gutter never pops in once the content
/// has been measured.
#[test]
fn picker_scrollbar_gutter_is_reserved_before_content_is_measured() {
    let ctx = egui::Context::default();
    crate::ui::theme::setup_fonts(&ctx);
    let colors = Colors::from_config(&crate::config::ThemeConfig::default());
    crate::ui::theme::setup_style(&ctx, &colors);
    let state = overflowing_picker();
    let first = halves_pass(&ctx, &state, &colors);
    let mut settled = first;
    for _ in 0..5 {
        settled = halves_pass(&ctx, &state, &colors);
    }
    assert_eq!(
        first.0, settled.0,
        "a result row changed width after the first frame"
    );
    assert_eq!(
        first.1, settled.1,
        "the preview text rewrapped after the first frame"
    );
}

/// Stint 1942: the preview paints at the terminals' font and size, for a
/// non-default config value too.
#[test]
fn preview_font_is_the_terminal_font_at_the_config_size() {
    for size in [crate::ui::theme::FONT_SIZE, 17.5] {
        assert_eq!(
            preview_font(size),
            crate::ui::theme::terminal_font(size).font_type()
        );
        assert_eq!(preview_font(size).size, size);
    }
}

/// One bare pass of the preview alone: how far down the screen the preview
/// text starts.
fn preview_text_y(ctx: &egui::Context, state: &PickerState<()>, events: Vec<egui::Event>) -> f32 {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 800.0));
    let input = egui::RawInput {
        screen_rect: Some(screen),
        events,
        ..Default::default()
    };
    let colors = Colors::from_config(&crate::config::ThemeConfig::default());
    let output = ctx.run_ui(input, |ui| {
        preview(ui, state, None, 300.0, crate::ui::theme::FONT_SIZE, &colors);
    });
    output
        .shapes
        .iter()
        .find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) if text.galley.text().starts_with(PREVIEW_MARKER) => {
                Some(text.pos.y)
            }
            _ => None,
        })
        .expect("the preview text was painted")
}

/// Stint 1943: scrolling one file's preview does not move another's, and
/// coming back finds the first where it was left.
#[test]
fn picker_preview_scroll_offset_belongs_to_the_selected_row() {
    let ctx = egui::Context::default();
    crate::ui::theme::setup_fonts(&ctx);
    let mut state = overflowing_picker();
    let settle = |state: &PickerState<()>| {
        let mut y = 0.0;
        for _ in 0..60 {
            y = preview_text_y(&ctx, state, Vec::new());
        }
        y
    };
    let top = settle(&state);
    preview_text_y(
        &ctx,
        &state,
        vec![
            egui::Event::PointerMoved(egui::pos2(100.0, 100.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -200.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    let scrolled = settle(&state);
    assert!(scrolled < top, "the first preview did not scroll");
    state.apply(PickerCommand::Move(Step::Down));
    assert_eq!(
        settle(&state),
        top,
        "the next file did not start at its top"
    );
    state.apply(PickerCommand::Move(Step::Up));
    assert_eq!(settle(&state), scrolled, "the first file lost its offset");
}
