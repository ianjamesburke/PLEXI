// layout-gap: no layout-report matrix yet
//! The one theme-to-token color function and the LayoutJob builder for
//! highlighted code. Spans come from `editor::highlight::highlight_text`
//! (worker thread for the palette preview); this module only paints them.

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId};
use plexi_host_model::highlight::{HighlightSpan, TokenKind};

use crate::ui::foreground::{Role, Surface};
use crate::ui::theme::Colors;

/// The color of one token kind on a surface painted `fill`: the theme's
/// token color, corrected to clear `Role::SmallText` against `fill`.
pub(crate) fn token_color(kind: TokenKind, colors: &Colors, fill: Color32) -> Color32 {
    let preferred = match kind {
        TokenKind::Plain | TokenKind::Function => colors.text_primary,
        TokenKind::Keyword => colors.accent,
        TokenKind::String => colors.success,
        TokenKind::Comment => colors.text_dim,
        TokenKind::Number | TokenKind::Type => colors.warning,
        TokenKind::Punctuation => colors.text_section,
    };
    Surface { fill }.foreground(preferred, Role::SmallText)
}

/// A layout of `text` colored by `spans` (one entry per `\n`-split line; a
/// line with no spans is plain). With `numbered`, each line gets a plain
/// right-aligned line number first.
pub(crate) fn layout_job(
    text: &str,
    spans: &[Vec<HighlightSpan>],
    font: &FontId,
    colors: &Colors,
    fill: Color32,
    numbered: bool,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let plain = TextFormat::simple(font.clone(), token_color(TokenKind::Plain, colors, fill));
    let lines: Vec<&str> = text.split('\n').collect();
    let width = lines.len().to_string().len();
    for (index, line) in lines.iter().enumerate() {
        if numbered {
            let gutter =
                TextFormat::simple(font.clone(), token_color(TokenKind::Comment, colors, fill));
            job.append(&format!("{:>width$}  ", index + 1), 0.0, gutter);
        }
        match spans.get(index).filter(|line_spans| !line_spans.is_empty()) {
            Some(line_spans) => {
                for span in line_spans {
                    let (start, end) = (span.start.min(line.len()), span.end.min(line.len()));
                    if start < end && line.is_char_boundary(start) && line.is_char_boundary(end) {
                        let format =
                            TextFormat::simple(font.clone(), token_color(span.kind, colors, fill));
                        job.append(&line[start..end], 0.0, format);
                    }
                }
            }
            None => job.append(line, 0.0, plain.clone()),
        }
        if index + 1 < lines.len() {
            job.append("\n", 0.0, plain.clone());
        }
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme::{contrast, luminance, preset_names};

    fn preset_colors(name: &str) -> Colors {
        Colors::from_config(
            &crate::ui::theme::preset_colors(name)
                .unwrap_or_else(|| panic!("preset {name} resolves")),
        )
    }

    const KINDS: [TokenKind; 8] = [
        TokenKind::Plain,
        TokenKind::Keyword,
        TokenKind::String,
        TokenKind::Comment,
        TokenKind::Number,
        TokenKind::Type,
        TokenKind::Function,
        TokenKind::Punctuation,
    ];

    #[test]
    fn every_token_clears_small_text_contrast_on_the_preview_fill_for_every_preset() {
        for name in preset_names() {
            let colors = preset_colors(name);
            for kind in KINDS {
                let fg = token_color(kind, &colors, colors.bg_active);
                let ratio = contrast(luminance(fg), luminance(colors.bg_active));
                assert!(
                    ratio >= Role::SmallText.minimum(),
                    "{name} {kind:?} is {ratio:.2}:1 on bg_active"
                );
            }
        }
    }

    #[test]
    fn layout_job_reproduces_the_text_and_colors_spans() {
        let colors = preset_colors(preset_names()[0]);
        let text = "fn a()\n\nlet é = 1";
        let spans = crate::editor::highlight::highlight_text(text, "rs");
        let job = layout_job(
            text,
            &spans,
            &FontId::monospace(12.0),
            &colors,
            colors.bg_active,
            false,
        );
        assert_eq!(job.text, text);
        let keyword = token_color(TokenKind::Keyword, &colors, colors.bg_active);
        assert!(job.sections.iter().any(|s| s.format.color == keyword));
    }

    #[test]
    fn layout_job_numbers_lines_and_keeps_plain_lines_without_spans() {
        let colors = preset_colors(preset_names()[0]);
        let job = layout_job(
            "a\nb",
            &[],
            &FontId::monospace(12.0),
            &colors,
            colors.bg_active,
            true,
        );
        assert_eq!(job.text, "1  a\n2  b");
    }
}
