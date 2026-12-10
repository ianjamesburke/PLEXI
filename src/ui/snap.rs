// layout-gap: no layout-report matrix yet
//! Pixel-grid snapping for hand-painted text (stint 0530).
//!
//! Plain egui `Label`s land on the physical pixel grid via egui's own widget
//! layout; raw `painter.galley` / `painter.text` calls do not — centering
//! math like `(band_h - block_h) / 2.0` routinely produces half-pixel
//! origins that rasterize fuzzy on every display. All hand-painted chrome
//! text goes through these helpers so the galley origin is rounded to the
//! grid for the pane's actual `pixels_per_point`.

use std::sync::Arc;

use egui::emath::GuiRounding;
use egui::{Align2, Color32, FontId, Galley, Painter, Pos2, Rect};

/// `Painter::galley` with the origin snapped to the physical pixel grid.
pub fn galley_snapped(painter: &Painter, pos: Pos2, galley: Arc<Galley>, fallback_color: Color32) {
    painter.galley(
        pos.round_to_pixels(painter.pixels_per_point()),
        galley,
        fallback_color,
    );
}

/// `Painter::text` with the anchored galley origin snapped to the physical
/// pixel grid. Returns the rect the text was painted into.
pub fn text_snapped(
    painter: &Painter,
    pos: Pos2,
    anchor: Align2,
    text: impl ToString,
    font_id: FontId,
    color: Color32,
) -> Rect {
    let galley = painter.layout_no_wrap(text.to_string(), font_id, color);
    let min = anchor
        .anchor_size(pos, galley.size())
        .min
        .round_to_pixels(painter.pixels_per_point());
    let rect = Rect::from_min_size(min, galley.size());
    painter.galley(rect.min, galley, color);
    rect
}

/// Paint a single icon glyph with its drawn pixels centered on `center`.
/// Icon-font glyphs carry uneven side bearings, so centering the advance box
/// (as `text_snapped` does) leaves the ink off-center. Returns the ink rect.
pub fn glyph_ink_centered(
    painter: &Painter,
    center: Pos2,
    glyph: char,
    font_id: FontId,
    color: Color32,
) -> Rect {
    // layout-raw: src/ui/scope_switcher.rs: Icon-font side bearings are uneven, so the glyph is measured to center its ink. The scope switcher fixtures show the result inside its square cells.
    let galley = painter.layout_no_wrap(glyph.to_string(), font_id, color);
    let min = (center - galley.mesh_bounds.center().to_vec2())
        .round_to_pixels(painter.pixels_per_point());
    // layout-raw: src/ui/scope_switcher.rs: Paints the measured glyph at the pixel-snapped ink origin. The scope switcher fixtures show the result inside its square cells.
    painter.galley(min, galley.clone(), color);
    galley.mesh_bounds.translate(min.to_vec2())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The painted ink of an icon glyph is centered on the requested point,
    /// within a pixel, where the advance box alone is not.
    #[test]
    fn glyph_ink_is_centered_on_the_requested_point() {
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let target = egui::pos2(100.0, 50.0);
            for glyph in ['\u{ea85}', '\u{ea7b}', '\u{eb01}', '\u{ea83}'] {
                let ink = glyph_ink_centered(
                    ui.painter(),
                    target,
                    glyph,
                    FontId::proportional(20.0),
                    Color32::WHITE,
                );
                assert!(ink.width() > 1.0, "{glyph:?} drew no ink: {ink:?}");
                let off = ink.center() - target;
                assert!(
                    off.x.abs() <= 0.5 && off.y.abs() <= 0.5,
                    "{glyph:?} ink center {:?} vs {target:?}",
                    ink.center()
                );
            }
        });
    }

    /// Every anchor lands the galley origin on the physical pixel grid, at
    /// integer and HiDPI scales.
    #[test]
    fn snapped_text_origin_is_on_the_physical_pixel_grid() {
        for ppp in [1.0_f32, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(ppp);
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                let painter = ui.painter();
                for anchor in [
                    Align2::LEFT_TOP,
                    Align2::CENTER_CENTER,
                    Align2::RIGHT_BOTTOM,
                    Align2::LEFT_CENTER,
                ] {
                    let rect = text_snapped(
                        painter,
                        egui::pos2(10.3, 7.7),
                        anchor,
                        "workspace",
                        FontId::proportional(12.0),
                        Color32::WHITE,
                    );
                    for coord in [rect.min.x, rect.min.y] {
                        let phys = coord * ppp;
                        assert!(
                            (phys - phys.round()).abs() < 1e-3,
                            "origin {coord} not on the pixel grid at ppp {ppp} (anchor {anchor:?})"
                        );
                    }
                }
            });
        }
    }
}
