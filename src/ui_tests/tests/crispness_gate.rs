// ── Text-crispness gate (stint 0531) ────────────────────────────────────
//
// Freezes the pixel-grid and typography work (stints 0527–0530) as
// mechanical assertions on the composited host state: plugin-surface
// texture dims scale with ppp (0527), the editor's row metric is
// integer-physical after a real render (0529), chrome labels clear the
// WCAG AA contrast floor (0528), and hand-painted chrome galley origins
// land on the physical pixel grid (0530). Each calls the production code
// path; none re-implements the invariant.
//
// The `paint_surface_header` title+subtitle band is painted only from
// `wasm_render`; its two crispness invariants are frozen below: the
// subtitle color clears the contrast floor on `bg_toolbar`, and its
// `font_medium` galleys snap to the grid.


/// The two display scales every text surface must stay crisp at: 1.0
/// (integer) and 2.0 (HiDPI, where off-grid galleys and half-resolution
/// plugin surfaces surface as fuzz).
const GATE_PPP: [f32; 2] = [1.0, 2.0];



// ── Seeding ─────────────────────────────────────────────────────────


// ── Mechanical assertions on composited state ───────────────────────



/// Stint 0528: the labels the host hand-paints in `text_secondary`
/// (sidebar context names, surface-header subtitles, pane-name bars) clear the
/// WCAG AA 4.5:1 floor against every background they actually sit on —
/// mirroring the contrast check plugins get. Reuses the production WCAG
/// math and the default theme.
#[test]
fn gate_chrome_labels_meet_wcag_aa_floor() {
    use crate::ui::theme::{contrast, luminance};
    let colors =
        crate::ui::theme::colors_from_config(&crate::config::PlexiConfig::default());
    let backgrounds = [
        ("bg_sidebar", colors.bg_sidebar),
        ("bg_toolbar", colors.bg_toolbar),
        ("pane_header_bg", colors.pane_header_bg()),
        ("bg_darkest", colors.bg_darkest),
    ];
    for (name, bg) in backgrounds {
        let fg = colors.text_secondary(bg);
        let ratio = contrast(luminance(fg), luminance(bg));
        assert!(
            ratio >= 4.5,
            "chrome label on {name} has contrast {ratio:.2} < 4.5 AA floor"
        );
    }
}

/// Stint 0530: the hand-painted-text snapping helper lands every galley
/// origin on the physical pixel grid, for the whole UI text size range
/// and from fractional layout positions, at both display scales. Drives
/// the production `snap::text_snapped` path all chrome text routes
/// through.
#[test]
fn gate_chrome_galley_origins_snap_to_physical_grid() {
    for ppp in GATE_PPP {
        let ctx = egui::Context::default();
        // Bind the real UI faces so `font_medium` ("ui-medium") resolves.
        crate::ui::theme::setup_fonts(&ctx);
        ctx.set_pixels_per_point(ppp);
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            for size in 8..=16 {
                let rect = crate::ui::snap::text_snapped(
                    painter,
                    egui::pos2(12.3, 9.7),
                    egui::Align2::LEFT_TOP,
                    "context / subtitle",
                    crate::ui::theme::font_medium(size as f32),
                    egui::Color32::WHITE,
                );
                for coord in [rect.min.x, rect.min.y] {
                    let phys = coord * ppp;
                    assert!(
                        (phys - phys.round()).abs() < 1e-3,
                        "galley origin {coord} off the grid at ppp {ppp} (size {size})"
                    );
                }
            }
        });
    }
}
