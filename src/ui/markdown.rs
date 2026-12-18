// layout-gap: no layout-report matrix yet
//! Shared markdown rendering style for host and PGAP surfaces.

use crate::ui::style;
use crate::ui::theme::Colors;

/// Convert chat-style soft breaks to CommonMark hard breaks outside fenced
/// code blocks, preserving single newlines in assistant replies.
pub fn harden_soft_breaks(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.lines().count() * 2);
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        }
        out.push_str(line);
        if !in_fence && !line.trim().is_empty() {
            out.push_str("  ");
        }
        out.push('\n');
    }
    out
}

/// Trusted host markdown (assistant replies): links open, images load.
pub fn show(
    ui: &mut egui::Ui,
    cache: &mut egui_commonmark::CommonMarkCache,
    colors: &Colors,
    text: &str,
    text_color: egui::Color32,
    base_size: f32,
    selectable_transcript: bool,
) {
    // Replies sit in a `bg_active` bubble, so code takes the terminal surface.
    styled(ui, colors, colors.code_bg, text_color, base_size, |ui| {
        let viewer = egui_commonmark::CommonMarkViewer::new();
        if selectable_transcript {
            viewer
                .render_code_fn(&|ui, width, job| {
                    super::transcript::copy_block(ui, colors, width, job);
                })
                .show(ui, cache, text);
        } else {
            viewer.show(ui, cache, text);
        }
    });
}

/// Untrusted markdown (plugin text), inert by construction: the viewer never
/// builds an image or a link, so images draw their alt text, links their
/// text, no loader is asked for a URI and no URL can be opened. Raw HTML draws
/// as literal text. The text stays selectable.
pub fn show_inert(
    ui: &mut egui::Ui,
    colors: &Colors,
    text: &str,
    text_color: egui::Color32,
    base_size: f32,
) {
    // Plugin text sits on the pane's terminal surface, so code takes `bg_active`.
    styled(ui, colors, colors.bg_active, text_color, base_size, |ui| {
        ui.style_mut().interaction.selectable_labels = true;
        // Inert drawing installs no loaders and registers no link hooks, so a
        // per-draw cache holds nothing worth keeping.
        egui_commonmark::CommonMarkViewer::new().inert().show(
            ui,
            &mut egui_commonmark::CommonMarkCache::default(),
            text,
        );
    });
}

fn styled(
    ui: &mut egui::Ui,
    colors: &Colors,
    code_fill: egui::Color32,
    text_color: egui::Color32,
    base_size: f32,
    draw: impl FnOnce(&mut egui::Ui),
) {
    ui.scope(|ui| {
        let s = ui.style_mut();
        s.visuals.override_text_color = Some(text_color);
        // Code blocks clear the override and fall back to this stroke.
        s.visuals.widgets.noninteractive.fg_stroke.color = text_color;
        s.visuals.extreme_bg_color = code_fill;
        s.visuals.code_bg_color = code_fill;
        s.visuals.hyperlink_color = colors.accent;
        s.visuals.faint_bg_color = colors.bg_hover;
        s.visuals.widgets.noninteractive.corner_radius = style::RADIUS_MD;
        s.visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, colors.border);
        s.spacing.item_spacing.y = style::SPACE_SM;
        s.text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(base_size));
        s.text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::proportional(base_size * 1.3),
        );
        s.text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::monospace(base_size * 0.9),
        );
        s.text_styles.insert(
            egui::TextStyle::Small,
            egui::FontId::proportional(base_size * 0.85),
        );
        draw(ui);
    });
}

#[cfg(test)]
mod tests {
    use super::harden_soft_breaks;

    #[test]
    fn harden_soft_breaks_makes_single_breaks_hard_outside_fences() {
        let out = harden_soft_breaks("line one\nline two\n\nline three");
        assert_eq!(out, "line one  \nline two  \n\nline three  \n");
    }

    #[test]
    fn harden_soft_breaks_leaves_fenced_code_untouched() {
        let out = harden_soft_breaks("before\n```\nlet x = 1;\nlet y = 2;\n```\nafter");
        assert!(out.contains("before  \n"));
        assert!(
            out.contains("let x = 1;\nlet y = 2;\n"),
            "code lines must stay byte-identical"
        );
        assert!(out.contains("after  \n"));
    }

    /// Stint 2161: an Assistant reply sits in a `bg_active` bubble; its fenced
    /// and inline code must stand apart from that bubble and stay legible, in
    /// every preset. Reads the colours egui actually painted.
    #[test]
    fn reply_code_separates_from_bubble_and_reads_on_every_preset() {
        use crate::ui::theme::{contrast, luminance, preset_colors, preset_names, Colors};
        // House floor for fills that carry no information alone; the code
        // block also keeps its 1px border.
        const SEPARATION: f32 = 1.2;
        let ratio = |a: egui::Color32, b: egui::Color32| contrast(luminance(a), luminance(b));
        let mut failures = Vec::new();
        for name in preset_names() {
            let colors = Colors::from_config(&preset_colors(name).unwrap());
            let ctx = egui::Context::default();
            crate::ui::theme::setup_style(&ctx, &colors);
            let mut cache = egui_commonmark::CommonMarkCache::default();
            let out = ctx.run_ui(egui::RawInput::default(), |ui| {
                super::show(
                    ui,
                    &mut cache,
                    &colors,
                    "Run:\n\n```\nls -la src/\n```\n\n```sh\necho hi\n```\n\nIt accepts `--color`.",
                    colors.text_primary,
                    16.0,
                    false,
                );
            });
            let mut rects = Vec::new();
            let mut texts = Vec::new();
            for clipped in &out.shapes {
                collect(&clipped.shape, &mut rects, &mut texts);
            }
            // An untagged fence and one in a language egui_extras doesn't know.
            for needle in ["ls -la", "echo hi"] {
                let text = texts
                    .iter()
                    .find(|t| t.galley.text().contains(needle))
                    .unwrap_or_else(|| panic!("{name}: fenced `{needle}` not painted"));
                let block = rects
                    .iter()
                    .find(|r| r.rect.contains_rect(text.visual_bounding_rect()))
                    .unwrap_or_else(|| panic!("{name}: no code block fill behind `{needle}`"));
                let sep = ratio(block.fill, colors.bg_active);
                if sep < SEPARATION {
                    failures.push(format!("{name}: `{needle}` block on bubble {sep:.2}"));
                }
                for section in &text.galley.job.sections {
                    let fg = text.override_text_color.unwrap_or(section.format.color);
                    let fg = if fg == egui::Color32::PLACEHOLDER {
                        text.fallback_color
                    } else {
                        fg
                    };
                    let r = ratio(fg, block.fill);
                    if r < 4.5 {
                        failures.push(format!("{name}: `{needle}` text on its block {r:.2}"));
                    }
                }
            }
            let inline_bg = texts
                .iter()
                .flat_map(|t| t.galley.job.sections.iter().map(|s| s.format.background))
                .find(|bg| *bg != egui::Color32::TRANSPARENT)
                .unwrap_or_else(|| panic!("{name}: inline code has no background"));
            let sep = ratio(inline_bg, colors.bg_active);
            if sep < SEPARATION {
                failures.push(format!("{name}: inline code on bubble {sep:.2}"));
            }
        }
        assert!(
            failures.is_empty(),
            "reply code contrast:\n{}",
            failures.join("\n")
        );
    }

    fn collect(
        shape: &egui::Shape,
        rects: &mut Vec<egui::epaint::RectShape>,
        texts: &mut Vec<egui::epaint::TextShape>,
    ) {
        match shape {
            egui::Shape::Rect(r) => rects.push(r.clone()),
            egui::Shape::Text(t) => texts.push(t.clone()),
            egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, rects, texts)),
            _ => {}
        }
    }
}
