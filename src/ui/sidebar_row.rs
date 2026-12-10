//! The sidebar context row.
//!
//! `SidebarRow` is the context list's counterpart to [`crate::ui::list::ListRow`]:
//! same shared internals (selection painting, text elision, pixel snapping),
//! plus the affordances a list row has no business carrying — a leading index
//! gutter aligned to the title, a numeric badge slot distinct from the trailing
//! action, drag-reorder sensing, and pane pips grouped into per-window capsules.
//!
//! The row is two tiers, the same convention [`crate::ui::list::ListRow`] uses
//! when it has a secondary line: identity on top (index gutter, context name,
//! and the close action pinned to the row's top-right corner), pane state
//! below (per-window pip capsules, the overflow count, the notification badge,
//! and the root path filling whatever is left).
//!
//! Geometry is resolved exactly once, by [`RowGeometry::measure`], into explicit
//! slot rects in row-local space; [`RowGeometry::translated`] moves the whole set
//! onto the allocated rect. Painting and hit testing both read those rects, so no
//! position is ever reconstructed from a captured height after the fact, and the
//! row's width is a fixed budget that cannot exceed what the panel offered.

use crate::ui::list::{paint_selection, paint_text_centered, selection_inset};
use crate::ui::style;
use crate::ui::theme::Colors;
use egui::emath::GuiRounding;
use egui::{Color32, CornerRadius, CursorIcon, Id, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};

/// Left inset before the index gutter. Every sidebar row is a top-level
/// context, so there is no nesting level to indent for.
const ROW_INDENT: f32 = 4.0;
/// Fixed-width left gutter that holds the context index number.
const GUTTER_W: f32 = 18.0;
/// Top and bottom padding added inside each row for vertical breathing room.
const ROW_PAD_V: f32 = style::SPACE_MD;
/// Right margin for row content, measured from the row edge. The selection
/// card insets by `SPACE_XS`, so this leaves visible air inside its outline.
const ROW_PAD_RIGHT: f32 = style::SPACE_MD;
/// Vertical gap between the identity tier and the pane-state tier. The two
/// tiers are separate readings of the row, so the gap has to be wide enough
/// that they do not scan as one wrapped line.
const TIER_GAP: f32 = style::SPACE_SM;

/// The close action is the row's card-level dismiss, pinned to the top-right
/// corner of the identity tier — a touch larger than body chrome so it reads
/// as closing the whole card, not editing a field.
const CLOSE_SLOT_W: f32 = 26.0;
const CLOSE_GLYPH_SIZE: f32 = style::TEXT_TITLE;
/// Gap between the pip strip and the notification badge. The badge is a
/// separate kind of thing from the pips and must never look glued to them.
const PIP_BADGE_GAP: f32 = style::SPACE_SM;
/// Gap before the root path, which fills whatever the pane state leaves.
const PATH_GAP: f32 = style::SPACE_SM;
/// Below this the path is dropped rather than elided down to a stub — pane
/// state is the tier's job, and "/pro…" is noise, not information.
const PATH_MIN_W: f32 = 48.0;
/// Gap between the last capsule and the "+N" overflow count.
const PIP_TEXT_GAP: f32 = style::SPACE_SM;

/// Status-pip radius. Sized as a click target: each pip jumps to its pane.
const PANE_DOT_RADIUS: f32 = 7.0;
const PANE_DOT_SPACING: f32 = 24.0;
const PANE_DOT_MAX: usize = 8;
/// Air between the dots and the capsule's stroke, on each axis.
const WINDOW_GROUP_PAD_X: f32 = 7.0;
const WINDOW_GROUP_PAD_Y: f32 = 6.0;
const WINDOW_GROUP_GAP: f32 = 5.0;
const WINDOW_GROUP_RADIUS: CornerRadius = crate::ui::style::RADIUS_SMALL;
/// Width reserved for the "+N" label when the pane count exceeds the cap.
const PIP_OVERFLOW_W: f32 = 20.0;
const GROUP_STROKE_W: f32 = 1.0;
const GROUP_STROKE_W_RETURN: f32 = 1.5;
/// Return-target marker: a small triangle whose base sits flush on the
/// capsule's inner top edge and whose tip points down at the dots. It is a
/// fixed size rather than a fraction of the capsule's padding — the marker
/// should not grow when the capsule gets roomier — and the assertion below is
/// what keeps its tip clear of the dot row.
const PIN_HALF_W: f32 = 2.5;
const PIN_H: f32 = 3.0;
/// Height the pane-state tier always occupies, whether or not this row has
/// any panes to show pips for. A row with no pips still reserves this box —
/// it just paints nothing inside it — so every row's pane-state tier
/// measures the same height. Derived from the same geometry `PipLayout`
/// uses to size a populated strip, so the two can never drift apart.
const PIP_STRIP_H: f32 = PANE_DOT_RADIUS * 2.0 + WINDOW_GROUP_PAD_Y * 2.0;
const _: () = assert!(
    PIN_H > 0.0 && PIN_H < WINDOW_GROUP_PAD_Y,
    "the pin must fit inside the capsule's top padding without touching the dot row"
);
const _: () = assert!(
    PIN_HALF_W * 2.0 < PANE_DOT_SPACING,
    "the pin must not reach the neighbouring dot"
);

pub(crate) fn with_alpha(c: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (c.a() as f32 * alpha) as u8)
}

static HOME_DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Collapse `$HOME` to `~`. Truncation is not this function's job: the
/// caller elides the result against the width it actually has.
fn abbreviate_home(path: &str) -> String {
    let home = HOME_DIR.get_or_init(|| std::env::var("HOME").unwrap_or_default());
    if home.is_empty() {
        return path.to_string();
    }
    path.strip_prefix(home.as_str())
        .map_or_else(|| path.to_string(), |rest| format!("~{rest}"))
}

pub enum SidebarAction {
    None,
    Activate,
    Ancestor { source: u64, target: u64 },
    Rename,
    Delete,
    DragStart,
    DragEnd,
    /// A pane pip was clicked: navigate to this pane id.
    PaneJump(u64),
}

/// The pane behind one pip: its id for navigation, its name for hover.
pub struct PanePip {
    pub id: u64,
    pub name: String,
}

pub struct PaneDots {
    /// Pane behind each pip (parallel to dot index). Empty when the caller
    /// has no panes to jump to; the pips are then paint only.
    pub panes: Vec<PanePip>,
    /// Route portal (or current leaf focus), retained individually through overflow.
    pub route_idx: Option<usize>,
    pub count: usize,
    pub focused_idx: Option<usize>,
    /// Per-dot agent state (parallel to dot index). `None` means no agent.
    pub activities: Vec<Option<plexi_protocol::AgentState>>,
    pub static_health_pips: std::collections::HashSet<usize>,
    /// Contiguous pane ranges, one per spatial window in this context.
    pub windows: Vec<PaneDotWindow>,
}

pub struct PaneDotWindow {
    pub start: usize,
    pub count: usize,
    /// The window this context will restore when it is activated.
    pub is_return_target: bool,
    /// Whether this is also the globally active window right now.
    pub is_active: bool,
}

pub struct AncestryLevel {
    pub context_id: u64,
    pub name: String,
    pub dots: Option<PaneDots>,
}

pub struct SidebarRow {
    pub ancestry: Vec<AncestryLevel>,
    pub is_active: bool,
    pub is_dragging: bool,
    pub any_dragging: bool,
    pub action_enabled: bool,
    pub ctx_name: String,
    pub ctx_index: Option<usize>,
    pub badge_count: usize,
    /// Root path, trailing the pane-state tier.
    pub subtitle: Option<String>,
    /// Pane pips, leading the pane-state tier.
    pub pane_dots: Option<PaneDots>,
    /// Whether this row supports drag reordering. When false, hover shows
    /// PointingHand instead of Grab and drag actions are suppressed.
    pub draggable: bool,
}

/// One window's capsule inside the pip strip, in strip-local coordinates.
struct PipGroup {
    /// Dot range this capsule covers, already clamped to the visible cap.
    indices: Vec<usize>,
    is_return_target: bool,
    is_active: bool,
    x: f32,
    width: f32,
}

/// The measured pip strip: the single source of truth for its width, used both
/// to budget the title text and to paint the capsules.
struct PipLayout {
    width: f32,
    height: f32,
    groups: Vec<PipGroup>,
    /// Number of panes past the visible cap, when there are any.
    overflow: Option<usize>,
}

impl PipLayout {
    /// The widest strip that fits `max_width`. The visible dot count shrinks
    /// until it does — panes past it fold into the "+N" overflow — so a narrow
    /// panel loses dots rather than pushing the strip under the context name.
    fn measure(dots: &PaneDots, max_width: f32) -> Option<Self> {
        let mut cap = dots.count.min(PANE_DOT_MAX);
        loop {
            match Self::at_cap(dots, cap) {
                Some(layout) if layout.width <= max_width => return Some(layout),
                _ if cap == 0 => return None,
                _ => cap -= 1,
            }
        }
    }

    fn at_cap(dots: &PaneDots, capped: usize) -> Option<Self> {
        if dots.count == 0 {
            return None;
        }
        // A context always reports its spatial windows; a caller that supplies
        // none still gets one capsule, so there is exactly one layout path.
        let mut visible: Vec<usize> = (0..capped).collect();
        if let Some(route) = dots.route_idx.filter(|&i| i < dots.count) {
            if capped == 0 {
                return None;
            }
            if !visible.contains(&route) {
                visible.pop();
                visible.push(route);
                visible.sort_unstable();
            }
        }
        let ranges: Vec<(Vec<usize>, bool, bool)> = if dots.windows.is_empty() {
            vec![(visible, false, false)]
        } else {
            dots.windows
                .iter()
                .filter_map(|window| {
                    let indices: Vec<_> = visible
                        .iter()
                        .copied()
                        .filter(|i| (*i >= window.start) && (*i < window.start + window.count))
                        .collect();
                    (!indices.is_empty()).then_some((
                        indices,
                        window.is_return_target,
                        window.is_active,
                    ))
                })
                .collect()
        };
        let mut groups = Vec::new();
        let mut x = 0.0;
        for (indices, is_return_target, is_active) in ranges {
            if indices.is_empty() {
                continue;
            }
            if !groups.is_empty() {
                x += WINDOW_GROUP_GAP;
            }
            let width = indices.len().saturating_sub(1) as f32 * PANE_DOT_SPACING
                + PANE_DOT_RADIUS * 2.0
                + WINDOW_GROUP_PAD_X * 2.0;
            groups.push(PipGroup {
                indices,
                is_return_target,
                is_active,
                x,
                width,
            });
            x += width;
        }

        let overflow = (dots.count > capped).then(|| dots.count - capped);
        if overflow.is_some() {
            if !groups.is_empty() {
                x += PIP_TEXT_GAP;
            }
            x += PIP_OVERFLOW_W;
        }

        Some(Self {
            width: x,
            height: PIP_STRIP_H,
            groups,
            overflow,
        })
    }

    /// Center x of dot `idx`, in strip-local coordinates.
    fn dot_center_x(&self, idx: usize) -> Option<f32> {
        self.groups
            .iter()
            .find(|group| group.indices.contains(&idx))
            .map(|group| {
                group.x
                    + WINDOW_GROUP_PAD_X
                    + PANE_DOT_RADIUS
                    + group.indices.iter().position(|&i| i == idx).unwrap_or(0) as f32
                        * PANE_DOT_SPACING
            })
    }
}

/// One measured breadcrumb label and hit target.
struct BreadcrumbGeometry {
    index: usize,
    rect: Rect,
    galley: std::sync::Arc<egui::Galley>,
}

/// Every row slot, measured locally and translated together for paint and input.
struct RowGeometry {
    connectors: Vec<[Pos2; 4]>,
    breadcrumbs: Vec<BreadcrumbGeometry>,
    levels: Vec<(Pos2, Option<PipLayout>)>,
    rect: Rect,
    /// Index-number cell. Its center y is the title's center y, so the number
    /// shares the name's optical baseline instead of the whole row's.
    gutter: Rect,
    title: Rect,
    title_galley: std::sync::Arc<egui::Galley>,
    /// Close action, pinned to the identity tier's right edge.
    close: Option<Rect>,
    /// Strip origin (left edge, vertical center) plus its measured layout.
    pips: Option<(Pos2, PipLayout)>,
    /// Badge pill and its centered count text.
    badge: Option<(Rect, std::sync::Arc<egui::Galley>)>,
    /// Root path, right-aligned in whatever the pane-state tier has left.
    path: Option<(Rect, std::sync::Arc<egui::Galley>)>,
}

impl RowGeometry {
    fn measure(ui: &egui::Ui, row: &SidebarRow, width: f32) -> Self {
        let content_left = ROW_INDENT + GUTTER_W;
        let content_right = width - ROW_PAD_RIGHT;

        // ── Identity tier: gutter, name, close ────────────────────────────
        // The close action is the only thing that shares this line, so the
        // name's budget is one subtraction and does not vary with pane state.
        let close_left = row.action_enabled.then_some(content_right - CLOSE_SLOT_W);
        let title_max = (close_left.unwrap_or(content_right) - content_left).max(0.0);
        let title_galley = crate::ui::text::elided_galley(
            ui,
            &row.ctx_name,
            egui::FontId::proportional(style::TEXT_SIDEBAR_TITLE),
            title_max,
            crate::ui::text::Side::Trailing,
        );
        // The close slot is a hit target, not a text line: it is centered on
        // the title and allowed to overhang into the row's padding rather than
        // stretching the tier and bulking up every row.
        let identity_h = title_galley.size().y;
        let identity_top = ROW_PAD_V;
        let identity_center_y = identity_top + identity_h / 2.0;

        // ── Pane-state tier: pips, badge, path ────────────────────────────
        // Laid out left to right with fixed reservations, so the path is the
        // only elastic element and no two of them can ever collide.
        let lane = (content_right - content_left).max(0.0);
        let badge_galley = (row.badge_count > 0).then(|| {
            let label = crate::ui::text::compact_count(row.badge_count);
            crate::ui::badge::badge_galley(ui, &label, Color32::PLACEHOLDER)
        });
        let badge_size = badge_galley
            .as_ref()
            .map(|galley| crate::ui::badge::badge_size(galley.size()));
        let badge_reserved = badge_size.map_or(0.0, |size| size.x + PIP_BADGE_GAP);

        let pips = row
            .pane_dots
            .as_ref()
            .and_then(|dots| PipLayout::measure(dots, lane - badge_reserved));
        let mut state_x = content_left + pips.as_ref().map_or(0.0, |layout| layout.width);
        let badge_left = badge_size.map(|size| {
            let left = if pips.is_some() {
                state_x + PIP_BADGE_GAP
            } else {
                state_x
            };
            state_x = left + size.x;
            left
        });

        let path_avail = (content_right - state_x - PATH_GAP).max(0.0);
        let path_galley = row
            .subtitle
            .as_ref()
            .filter(|_| path_avail >= PATH_MIN_W)
            .map(|path| {
                crate::ui::text::elided_galley(
                    ui,
                    &abbreviate_home(path),
                    egui::FontId::proportional(style::TEXT_META),
                    path_avail,
                    crate::ui::text::Side::Leading,
                )
            });

        // The pane-state tier always reserves PIP_STRIP_H, whether or not
        // this row has pips to paint in it, so a row without panes measures
        // identically to one with them.
        let state_h = PIP_STRIP_H
            .max(pips.as_ref().map_or(0.0, |layout| layout.height))
            .max(badge_size.map_or(0.0, |size| size.y))
            .max(path_galley.as_ref().map_or(0.0, |g| g.size().y));
        let mut breadcrumbs = Vec::new();
        let mut breadcrumb_h = 0.0_f32;
        if !row.ancestry.is_empty() {
            // Wrap the path above the strips. Every ancestor remains a real hit
            // target even at narrow widths; the current name gets a full line
            // when necessary rather than disappearing behind ancestor overflow.
            let font = egui::FontId::proportional(style::TEXT_META);
            let mut x = content_left;
            let mut y = identity_top + identity_h + TIER_GAP;
            let mut line_h = 0.0_f32;
            for (index, level) in row.ancestry.iter().enumerate() {
                let label = if index == 0 {
                    level.name.clone()
                } else {
                    format!("› {}", level.name)
                };
                let galley = crate::ui::text::elided_galley(
                    ui,
                    &label,
                    font.clone(),
                    lane,
                    crate::ui::text::Side::Trailing,
                );
                if x > content_left && x + galley.size().x > content_right {
                    y += line_h + style::SPACE_XS;
                    x = content_left;
                    line_h = 0.0;
                }
                let rect = Rect::from_min_size(Pos2::new(x, y), galley.size());
                x += rect.width() + style::SPACE_SM;
                line_h = line_h.max(rect.height());
                breadcrumbs.push(BreadcrumbGeometry {
                    index,
                    rect,
                    galley,
                });
            }
            breadcrumb_h = y + line_h + TIER_GAP - (identity_top + identity_h + TIER_GAP);
        }
        let state_top = identity_top + identity_h + TIER_GAP + breadcrumb_h;
        let state_center_y = state_top + state_h / 2.0;
        let levels: Vec<_> = row
            .ancestry
            .iter()
            .enumerate()
            .skip(1)
            .map(|(index, level)| {
                (
                    Pos2::new(
                        content_left,
                        state_center_y + index as f32 * (PIP_STRIP_H + TIER_GAP),
                    ),
                    level
                        .dots
                        .as_ref()
                        .and_then(|dots| PipLayout::measure(dots, lane)),
                )
            })
            .collect();
        let mut connectors = Vec::new();
        for (index, (origin, _)) in levels.iter().enumerate() {
            let parent = if index == 0 {
                pips.as_ref().map(|layout| (Pos2::new(content_left, state_center_y), layout, row.pane_dots.as_ref()))
            } else {
                levels[index - 1].1.as_ref().map(|layout| (levels[index - 1].0, layout, row.ancestry[index].dots.as_ref()))
            };
            if let Some((parent_origin, layout, Some(dots))) = parent {
                if let Some(x) = dots.route_idx.and_then(|idx| layout.dot_center_x(idx)) {
                    let start = Pos2::new(parent_origin.x + x, parent_origin.y + PANE_DOT_RADIUS);
                    let elbow_y = origin.y - PIP_STRIP_H / 2.0 - TIER_GAP / 2.0;
                    let end_x = origin.x + WINDOW_GROUP_PAD_X + PANE_DOT_RADIUS;
                    connectors.push([start, Pos2::new(start.x, elbow_y), Pos2::new(end_x, elbow_y), Pos2::new(end_x, origin.y - PIP_STRIP_H / 2.0)]);
                }
            }
        }
        let height =
            state_top + state_h + ROW_PAD_V + levels.len() as f32 * (PIP_STRIP_H + TIER_GAP);

        let centered = |left: f32, size: Vec2| {
            Rect::from_min_size(Pos2::new(left, state_center_y - size.y / 2.0), size)
        };

        Self {
            connectors,
            breadcrumbs,
            levels,
            rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height)),
            gutter: Rect::from_min_size(
                Pos2::new(ROW_INDENT, identity_top),
                Vec2::new(GUTTER_W, identity_h),
            ),
            title: Rect::from_min_size(
                Pos2::new(content_left, identity_center_y - identity_h / 2.0),
                title_galley.size(),
            ),
            title_galley,
            close: close_left.map(|left| {
                Rect::from_center_size(
                    Pos2::new(left + CLOSE_SLOT_W / 2.0, identity_center_y),
                    Vec2::splat(CLOSE_SLOT_W),
                )
            }),
            pips: pips.map(|layout| (Pos2::new(content_left, state_center_y), layout)),
            badge: badge_galley
                .zip(badge_left)
                .zip(badge_size)
                .map(|((galley, left), size)| (centered(left, size), galley)),
            path: path_galley.map(|galley| {
                let size = galley.size();
                (centered(content_right - size.x, size), galley)
            }),
        }
    }

    fn translated(self, offset: Vec2) -> Self {
        Self {
            connectors: self.connectors.into_iter().map(|points| points.map(|p| p + offset)).collect(),
            breadcrumbs: self
                .breadcrumbs
                .into_iter()
                .map(|crumb| BreadcrumbGeometry {
                    rect: crumb.rect.translate(offset),
                    ..crumb
                })
                .collect(),
            levels: self
                .levels
                .into_iter()
                .map(|(origin, layout)| (origin + offset, layout))
                .collect(),
            rect: self.rect.translate(offset),
            gutter: self.gutter.translate(offset),
            title: self.title.translate(offset),
            title_galley: self.title_galley,
            close: self.close.map(|rect| rect.translate(offset)),
            pips: self.pips.map(|(origin, layout)| (origin + offset, layout)),
            badge: self
                .badge
                .map(|(rect, galley)| (rect.translate(offset), galley)),
            path: self
                .path
                .map(|(rect, galley)| (rect.translate(offset), galley)),
        }
    }
}

/// Paint the pip strip: one capsule per spatial window, the dots inside them,
/// the return-target pin, and the overflow count.
fn paint_pips(
    ui: &egui::Ui,
    dots: &PaneDots,
    origin: Pos2,
    layout: &PipLayout,
    colors: &Colors,
    row_alpha: f32,
    is_dragging: bool,
) {
    let t = ui.input(|i| i.time);
    let painter = ui.painter();
    let ppp = painter.pixels_per_point();
    let cy = origin.y.round_to_pixel_center(ppp);

    for group in &layout.groups {
        let group_rect = Rect::from_min_size(
            Pos2::new(origin.x + group.x, cy - layout.height / 2.0),
            Vec2::new(group.width, layout.height),
        )
        .round_to_pixels(ppp);
        let fill = if group.is_active {
            with_alpha(colors.accent, 0.16 * row_alpha)
        } else {
            // Keep group fill darker than a hovered row, so hover remains a
            // row-level wash instead of erasing window boundaries.
            with_alpha(colors.bg_darkest, 0.3 * row_alpha)
        };
        let stroke = if group.is_active {
            Stroke::new(GROUP_STROKE_W, with_alpha(colors.accent, row_alpha))
        } else if group.is_return_target {
            // `border` is the theme's quiet structural outline; a
            // high-contrast text color made this capsule compete with the
            // context name and the activity dots.
            Stroke::new(GROUP_STROKE_W_RETURN, with_alpha(colors.border, row_alpha))
        } else {
            Stroke::new(
                GROUP_STROKE_W,
                with_alpha(colors.text_dim, 0.72 * row_alpha),
            )
        };
        painter.rect_filled(group_rect, WINDOW_GROUP_RADIUS, fill);
        painter.rect_stroke(group_rect, WINDOW_GROUP_RADIUS, stroke, StrokeKind::Inside);

        for (position, &dot_i) in group.indices.iter().enumerate() {
            let cx = origin.x
                + group.x
                + WINDOW_GROUP_PAD_X
                + PANE_DOT_RADIUS
                + position as f32 * PANE_DOT_SPACING;
            let agent_state = dots.activities.get(dot_i).and_then(|s| s.as_ref());
            let focused = dots.focused_idx == Some(dot_i);
            let mut color = crate::ui::activity::pip_color(agent_state, focused, colors, t, dot_i)
                .gamma_multiply(row_alpha);
            if is_dragging && agent_state.is_none() && !focused {
                color = color.gamma_multiply(0.4);
            }
            let center = Pos2::new(cx, cy).round_to_pixel_center(ppp);
            let glyph_state = agent_state.filter(|_| !dots.static_health_pips.contains(&dot_i));
            crate::ui::activity::paint_pip(
                ui.painter(),
                center,
                PANE_DOT_RADIUS,
                glyph_state,
                color,
            );
        }

        // The pin is intentionally neutral: dot color describes agent activity,
        // while this direction marker describes where a context will return.
        // Its base sits on the capsule's inner top edge — the stroke is drawn
        // inside the rect, so that edge is `min.y + stroke.width` — and both are
        // on the same pixel grid, leaving no seam.
        if group.is_return_target {
            let Some(focused_idx) = dots.focused_idx else {
                continue;
            };
            // A focused pane past the visible cap has no dot; the overflow
            // label carries the highlight instead.
            let Some(local_cx) = layout
                .dot_center_x(focused_idx)
                .filter(|_| group.indices.contains(&focused_idx))
            else {
                continue;
            };
            let cx = (origin.x + local_cx).round_to_pixel_center(ppp);
            let base_y = (group_rect.min.y + stroke.width).round_to_pixels(ppp);
            let pin_color = with_alpha(
                colors.text_primary,
                if group.is_active {
                    row_alpha
                } else {
                    0.78 * row_alpha
                },
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(cx - PIN_HALF_W, base_y),
                    Pos2::new(cx + PIN_HALF_W, base_y),
                    Pos2::new(cx, base_y + PIN_H),
                ],
                pin_color,
                Stroke::NONE,
            ));
        }
    }

    if let Some(hidden) = layout.overflow {
        // The overflow count stands in for dots, so it is painted in a dot's
        // own color — never the accent the notification badge owns, which is
        // what made a collapsed pip strip read as a badge. A focused pane with
        // no dot of its own is the one this count represents, so it takes the
        // focused dot color.
        let collapsed_is_focused = dots
            .focused_idx
            .is_some_and(|idx| layout.dot_center_x(idx).is_none());
        let overflow_color =
            crate::ui::activity::pip_color(None, collapsed_is_focused, colors, t, 0)
                .gamma_multiply(row_alpha);
        crate::ui::snap::text_snapped(
            painter,
            Pos2::new(origin.x + layout.width - PIP_OVERFLOW_W, cy),
            egui::Align2::LEFT_CENTER,
            format!("+{hidden}"),
            egui::FontId::proportional(style::TEXT_META),
            overflow_color,
        );
    }
}

/// Result of sensing one pip strip.
#[derive(Default)]
struct PipInput {
    clicked: Option<u64>,
    hovered: bool,
}

/// Sense a click per visible pip. The overflow counter is never sensed.
/// Registered after the row's own response, so a pip wins the pointer over it.
fn sense_pips(
    ui: &egui::Ui,
    id: Id,
    dots: &PaneDots,
    origin: Pos2,
    layout: &PipLayout,
) -> PipInput {
    let mut input = PipInput::default();
    for group in &layout.groups {
        for &dot_i in &group.indices {
            let (Some(pane), Some(local_cx)) = (dots.panes.get(dot_i), layout.dot_center_x(dot_i))
            else {
                continue;
            };
            let rect = Rect::from_center_size(
                Pos2::new(origin.x + local_cx, origin.y),
                Vec2::new(PANE_DOT_SPACING, layout.height),
            );
            // layout-raw: src/ui/sidebar_row.rs: Pips are painted at computed positions inside the row, so each needs its own sensed cell. The fixture clicks pips by label and covers the overflow counter.
            let hit = ui.interact(rect, id.with(("pip", pane.id)), Sense::click());
            hit.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    true,
                    format!("Go to pane {}", pane.name),
                )
            });
            let hit = hit.on_hover_text(&pane.name);
            input.hovered |= hit.hovered();
            if hit.clicked() {
                input.clicked = Some(pane.id);
            }
        }
    }
    input
}

impl SidebarRow {
    pub fn show(
        self,
        ui: &mut egui::Ui,
        id: Id,
        colors: &Colors,
    ) -> (SidebarAction, egui::Response) {
        let row_alpha = if self.is_dragging { 0.4_f32 } else { 1.0_f32 };

        // The row claims exactly the width it was offered, never more: egui
        // stores a panel's content rect as the panel's size and reads it back
        // as the width next frame, so an overflowing row ramps the sidebar to
        // its `size_range` maximum and swallows user resizes (stint 0715).
        let width = ui.available_width();
        let geom = RowGeometry::measure(ui, &self, width);
        let (rect, _) = ui.allocate_exact_size(geom.rect.size(), Sense::hover());
        let geom = geom.translated(rect.min.to_vec2());

        let response = ui.interact(rect, id, Sense::click_and_drag());
        // The row paints its own text, so nothing else puts the context name
        // into the accessibility tree that scene `assert_label` and
        // `host_has_label` read. The full name is reported even when the
        // painted title is elided.
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::Button,
                true,
                self.is_active,
                &self.ctx_name,
            )
        });
        let mut pip_input = PipInput::default();
        for (index, (origin, layout)) in geom.levels.iter().enumerate() {
            if let (Some(dots), Some(layout)) = (&self.ancestry[index + 1].dots, layout) {
                let input = sense_pips(ui, id.with(("level", index)), dots, *origin, layout);
                pip_input.hovered |= input.hovered;
                pip_input.clicked = pip_input.clicked.or(input.clicked);
            }
        }
        if let (Some(dots), Some((origin, layout))) = (&self.pane_dots, &geom.pips) {
            let input = sense_pips(ui, id, dots, *origin, layout);
            pip_input.hovered |= input.hovered;
            pip_input.clicked = pip_input.clicked.or(input.clicked);
        }
        let hovered = response.hovered() || pip_input.hovered;

        // --- Background ---------------------------------------------------
        // A 4pt horizontal inset gives the pill breathing room from the
        // sidebar edges, matching the visual weight of palette rows.
        let card = Rect::from_min_max(
            Pos2::new(rect.min.x + style::SPACE_XS, rect.min.y),
            Pos2::new(rect.max.x - style::SPACE_XS, rect.max.y),
        );
        if self.is_active {
            if row_alpha < 1.0 {
                // Dragging: a dim solid fill inside the rounded card, no outline.
                ui.painter().rect_filled(
                    selection_inset(card),
                    style::RADIUS_SM,
                    with_alpha(colors.bg_active, row_alpha),
                );
            } else {
                paint_selection(ui.painter(), card, colors);
            }
        } else if hovered && !self.is_dragging {
            ui.painter().rect_filled(
                selection_inset(card),
                style::RADIUS_SM,
                with_alpha(colors.bg_hover, row_alpha),
            );
        }

        if self.pane_dots.as_ref().is_some_and(|dots| {
            dots.activities
                .iter()
                .any(|s| matches!(s, Some(plexi_protocol::AgentState::NeedsYou)))
        }) {
            let visual = crate::ui::activity::attention(ui.ctx());
            if visual.alpha > 0.0 {
                ui.painter().rect_filled(
                    selection_inset(card),
                    style::RADIUS_SM,
                    colors.state_needs_you.gamma_multiply(0.16 * visual.alpha),
                );
            }
        }

        // --- Index gutter ---------------------------------------------------
        if let Some(idx) = self.ctx_index.filter(|idx| *idx < 9) {
            paint_text_centered(
                ui,
                format!("{}", idx + 1),
                egui::FontId::proportional(style::TEXT_HINT),
                with_alpha(colors.text_dim, row_alpha),
                geom.gutter.center(),
            );
        }

        // --- Title + path ---------------------------------------------------
        // Context names are primary labels: inactive rows read constantly, so
        // they get the contrast-floored secondary tone, not raw `text_dim`
        // (stint 0528).
        let title_color = with_alpha(
            if self.is_active {
                colors.text_primary
            } else {
                colors.text_secondary(colors.bg_sidebar)
            },
            row_alpha,
        );
        crate::ui::snap::galley_snapped(
            ui.painter(),
            geom.title.min,
            geom.title_galley.clone(),
            title_color,
        );

        let mut ancestor_action = None;
        let mut breadcrumb_hovered = false;
        for crumb in &geom.breadcrumbs {
            let level = &self.ancestry[crumb.index];
            let current = crumb.index + 1 == self.ancestry.len();
            crate::ui::snap::galley_snapped(
                ui.painter(),
                crumb.rect.min,
                crumb.galley.clone(),
                if current {
                    colors.text_primary
                } else {
                    colors.text_secondary(colors.bg_sidebar)
                },
            );
            let hit = ui.interact(
                crumb.rect,
                id.with(("ancestor", level.context_id)),
                Sense::click(),
            );
            breadcrumb_hovered |= hit.hovered() && !current;
            hit.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::Button, true, current, &level.name)
            });
            if hit.clone().on_hover_text(&level.name).clicked() && !current {
                ancestor_action = self.ancestry.last().map(|source| SidebarAction::Ancestor {
                    source: source.context_id,
                    target: level.context_id,
                });
            }
        }
        if let Some((origin, _)) = geom.levels.last() {
            let highlight = Rect::from_min_size(
                Pos2::new(origin.x, origin.y - PIP_STRIP_H / 2.0),
                Vec2::new(
                    (geom.rect.right() - ROW_PAD_RIGHT - origin.x).max(0.0),
                    PIP_STRIP_H,
                ),
            );
            ui.painter()
                .rect_filled(highlight, style::RADIUS_SMALL, colors.bg_active);
        }
        for (index, (origin, layout)) in geom.levels.iter().enumerate() {
            if let (Some(dots), Some(layout)) = (&self.ancestry[index + 1].dots, layout) {
                paint_pips(
                    ui,
                    dots,
                    *origin,
                    layout,
                    colors,
                    row_alpha,
                    self.is_dragging,
                );
            }
        }
        for points in &geom.connectors {
            ui.painter().add(egui::Shape::line(points.to_vec(), Stroke::new(GROUP_STROKE_W, colors.border)));
        }

        // --- Pips -------------------------------------------------------------
        if let (Some(dots), Some((origin, layout))) = (&self.pane_dots, &geom.pips) {
            paint_pips(
                ui,
                dots,
                *origin,
                layout,
                colors,
                row_alpha,
                self.is_dragging,
            );
        }

        // --- Badge ------------------------------------------------------------
        // A filled accent pill: taller than a pip, a different shape, and a
        // different color family, so a notification count can never be
        // mistaken for a collapsed pip strip sitting next to it.
        if let Some((badge_rect, galley)) = &geom.badge {
            crate::ui::badge::paint_badge(
                ui.painter(),
                *badge_rect,
                galley.clone(),
                with_alpha(colors.accent, row_alpha),
                with_alpha(colors.text_on(colors.accent), row_alpha),
                if self.is_active {
                    colors.bg_sidebar.blend(if row_alpha < 1.0 { with_alpha(colors.bg_active, row_alpha) } else { colors.accent.gamma_multiply(0.14) })
                } else if hovered && !self.is_dragging { colors.bg_hover } else { colors.bg_sidebar },
            );
        }

        // --- Path ---------------------------------------------------------
        if let Some((path_rect, galley)) = &geom.path {
            crate::ui::snap::galley_snapped(
                ui.painter(),
                path_rect.min,
                galley.clone(),
                with_alpha(colors.text_dim, row_alpha),
            );
        }

        // --- Close ------------------------------------------------------------
        // The glyph is centered in the same rect the pointer is tested against,
        // so the target is exactly where the X appears.
        let in_close = geom
            .close
            .is_some_and(|close| ui.rect_contains_pointer(close));
        if let Some(close) = geom.close {
            if hovered && !self.is_dragging {
                paint_text_centered(
                    ui,
                    "\u{2715}",
                    egui::FontId::proportional(CLOSE_GLYPH_SIZE),
                    with_alpha(
                        if in_close {
                            colors.text_primary
                        } else {
                            colors.text_dim
                        },
                        row_alpha,
                    ),
                    close.center(),
                );
            }
        }

        if in_close {
            response.clone().on_hover_text("Delete context");
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        } else if breadcrumb_hovered || pip_input.hovered {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        } else {
            let content = Rect::from_min_max(
                rect.min,
                Pos2::new(geom.close.map_or(rect.max.x, |c| c.left()), rect.max.y),
            );
            if ui.rect_contains_pointer(content) || self.is_dragging {
                ui.ctx().set_cursor_icon(if self.draggable {
                    if self.any_dragging {
                        CursorIcon::Grabbing
                    } else {
                        CursorIcon::Grab
                    }
                } else {
                    CursorIcon::PointingHand
                });
            }
        }

        let action = if let Some(action) = ancestor_action {
            action
        } else if let Some(pane) = pip_input.clicked {
            SidebarAction::PaneJump(pane)
        } else if self.draggable && response.double_clicked() {
            SidebarAction::Rename
        } else if self.draggable && response.drag_started() {
            SidebarAction::DragStart
        } else if self.draggable && response.drag_stopped() {
            SidebarAction::DragEnd
        } else if response.clicked() && in_close && hovered {
            SidebarAction::Delete
        } else if response.clicked() {
            SidebarAction::Activate
        } else {
            SidebarAction::None
        };

        (action, response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestry_rows_share_left_edge_and_breadcrumbs_stay_bounded() {
        for width in [140.0, 220.0, 320.0] {
            in_frame(width, |ui| {
                let mut item = row(true, 3, 20);
                item.ancestry = (0..7).map(|index| AncestryLevel {
                    context_id: index,
                    name: format!("A long ancestor name {index}"),
                    dots: Some(test_dots(20, one_window(20))),
                }).collect();
                item.pane_dots.as_mut().unwrap().route_idx = Some(19);
                let geom = RowGeometry::measure(ui, &item, width);
                let left = geom.pips.as_ref().unwrap().0.x;
                assert_eq!(geom.levels.len(), 6);
                assert_eq!(geom.connectors.len(), 1, "missing route portals create no connector");
                let (parent, layout) = geom.pips.as_ref().unwrap();
                assert_eq!(geom.connectors[0][0].x, parent.x + layout.dot_center_x(19).unwrap());
                assert_eq!(geom.connectors[0][3].x, geom.levels[0].0.x + WINDOW_GROUP_PAD_X + PANE_DOT_RADIUS);
                assert_eq!(geom.connectors[0][3].y, geom.levels[0].0.y - PIP_STRIP_H / 2.0);
                for (origin, layout) in &geom.levels {
                    assert_eq!(origin.x, left);
                    assert!(origin.x + layout.as_ref().unwrap().width <= width);
                }
                for crumb in &geom.breadcrumbs {
                    assert!(crumb.rect.right() <= width);
                    assert!(crumb.rect.bottom() < geom.pips.as_ref().unwrap().0.y);
                }
            });
        }
    }

    #[test]
    fn ancestry_portal_survives_overflow() {
        let mut dots = test_dots(20, one_window(20));
        dots.route_idx = Some(19);
        for width in [80.0, 140.0, 220.0] {
            let layout = PipLayout::measure(&dots, width).unwrap();
            assert!(layout.width <= width);
            assert!(layout.dot_center_x(19).is_some());
        }
    }

    fn test_dots(pane_count: usize, windows: Vec<PaneDotWindow>) -> PaneDots {
        PaneDots {
            panes: Vec::new(),
            route_idx: None,
            count: pane_count,
            focused_idx: Some(0),
            activities: vec![None; pane_count],
            static_health_pips: Default::default(),
            windows,
        }
    }

    fn one_window(pane_count: usize) -> Vec<PaneDotWindow> {
        vec![PaneDotWindow {
            start: 0,
            count: pane_count,
            is_return_target: true,
            is_active: true,
        }]
    }

    fn row(action_enabled: bool, badge_count: usize, pane_count: usize) -> SidebarRow {
        SidebarRow {
            ancestry: Vec::new(),
            is_active: true,
            is_dragging: false,
            any_dragging: false,
            action_enabled,
            ctx_name: "Default".to_string(),
            ctx_index: Some(0),
            badge_count,
            subtitle: Some("/Users/someone/code/project".to_string()),
            pane_dots: (pane_count > 0).then(|| test_dots(pane_count, one_window(pane_count))),
            draggable: true,
        }
    }

    /// Run `f` inside a real egui frame at `panel_w` points wide.
    fn in_frame<R>(panel_w: f32, f: impl FnOnce(&mut egui::Ui) -> R) -> R {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(panel_w, 600.0))),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut f = Some(f);
        let mut out = None;
        let _ = ctx.run_ui(input, |ui| {
            if let Some(f) = f.take() {
                out = Some(f(ui));
            }
        });
        out.expect("frame body ran")
    }

    /// Lay one context row out in a `panel_w`-wide viewport and return the
    /// width the row actually claimed.
    fn measure_row(
        panel_w: f32,
        action_enabled: bool,
        badge_count: usize,
        pane_count: usize,
    ) -> f32 {
        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        in_frame(panel_w, |ui| {
            row(action_enabled, badge_count, pane_count)
                .show(ui, Id::new("row"), &colors)
                .1
                .rect
                .width()
        })
    }

    /// Stint 0715: a row wider than the space it was given inflates the
    /// enclosing panel, because egui stores a panel's content rect as the
    /// panel's size and reads it back as the width on the next frame. No
    /// combination of badge, pips, and close zone may exceed the budget.
    #[test]
    fn context_row_never_exceeds_available_width() {
        for &panel_w in &[style::SIDEBAR_MIN_W, 160.0_f32, 220.0, 320.0, 400.0] {
            for &action_enabled in &[false, true] {
                for &badge_count in &[0_usize, 3, 42] {
                    for &pane_count in &[0_usize, 1, PANE_DOT_MAX + 3] {
                        let row_w = measure_row(panel_w, action_enabled, badge_count, pane_count);
                        assert!(
                            row_w <= panel_w,
                            "row overflowed: panel_w={panel_w} row_w={row_w} \
                             action_enabled={action_enabled} badge={badge_count} panes={pane_count}"
                        );
                    }
                }
            }
        }
    }

    /// The two tiers each hold their own things and nothing crosses between
    /// them: the close action owns the identity tier's right edge, and the
    /// pane-state tier lays pips, badge, and path out left to right without
    /// any pair ever overlapping, at every panel width.
    #[test]
    fn tiers_never_overlap_at_any_width() {
        for &panel_w in &[140.0_f32, 180.0, 220.0, 320.0, 480.0] {
            for &action_enabled in &[false, true] {
                for &badge_count in &[0_usize, 4, 42] {
                    for &pane_count in &[0_usize, 1, 5, PANE_DOT_MAX + 3] {
                        in_frame(panel_w, |ui| {
                            let item = row(action_enabled, badge_count, pane_count);
                            let geom = RowGeometry::measure(ui, &item, panel_w);
                            let label = format!(
                                "panel_w={panel_w} action={action_enabled} \
                                 badge={badge_count} panes={pane_count}"
                            );

                            // Identity tier.
                            if let Some(close) = geom.close {
                                assert!(
                                    geom.title.right() <= close.left() + f32::EPSILON,
                                    "name runs into the close action ({label})"
                                );
                                assert!(
                                    close.right() <= geom.rect.right(),
                                    "close escapes the row ({label})"
                                );
                                assert!(
                                    close.center().y < geom.rect.center().y,
                                    "close must sit on the identity tier ({label})"
                                );
                            }

                            // Pane-state tier, left to right.
                            let mut cursor = geom.gutter.right();
                            for (name, rect) in [
                                (
                                    "pips",
                                    geom.pips.as_ref().map(|(origin, layout)| {
                                        Rect::from_min_size(
                                            Pos2::new(origin.x, origin.y - layout.height / 2.0),
                                            Vec2::new(layout.width, layout.height),
                                        )
                                    }),
                                ),
                                ("badge", geom.badge.as_ref().map(|(rect, _)| *rect)),
                                ("path", geom.path.as_ref().map(|(rect, _)| *rect)),
                            ] {
                                let Some(rect) = rect else { continue };
                                assert!(
                                    rect.left() >= cursor - f32::EPSILON,
                                    "{name} overlaps what precedes it ({label})"
                                );
                                assert!(
                                    rect.right() <= geom.rect.right() + f32::EPSILON,
                                    "{name} escapes the row ({label})"
                                );
                                assert!(
                                    rect.center().y > geom.title.bottom(),
                                    "{name} must sit below the identity tier ({label})"
                                );
                                cursor = rect.right();
                            }
                        });
                    }
                }
            }
        }
    }

    /// Stint 0732: a row with a pane pip and one with no panes at all must
    /// measure exactly the same height — the pane-state tier reserves its
    /// box regardless of whether there is anything to paint inside it.
    #[test]
    fn row_height_is_identical_with_and_without_pips() {
        in_frame(220.0, |ui| {
            let with_pips = row(true, 0, 1);
            let without_pips = row(true, 0, 0);
            let geom_with = RowGeometry::measure(ui, &with_pips, 220.0);
            let geom_without = RowGeometry::measure(ui, &without_pips, 220.0);
            assert!(
                geom_with.pips.is_some(),
                "setup: this row must actually carry a pip"
            );
            assert!(
                geom_without.pips.is_none(),
                "setup: this row must actually carry no pips"
            );
            assert_eq!(
                geom_with.rect.height(),
                geom_without.rect.height(),
                "row height must not depend on whether pips are present"
            );
        });
    }

    /// The index number shares the title's optical center, not the whole
    /// row's — with a pane-state tier underneath, row-centering reads as the
    /// number sitting low beside the name.
    #[test]
    fn index_gutter_is_centered_on_the_title_line() {
        in_frame(220.0, |ui| {
            let item = row(true, 3, 4);
            let geom = RowGeometry::measure(ui, &item, 220.0);
            assert!(
                geom.pips.is_some(),
                "setup: this row has a pane-state tier below the title"
            );
            assert!(
                (geom.gutter.center().y - geom.title.center().y).abs() < 0.01,
                "gutter center {} must match title center {}",
                geom.gutter.center().y,
                geom.title.center().y
            );
            assert!(
                geom.gutter.center().y < geom.rect.center().y,
                "a two-tier row's title sits above the row center, so the \
                 number must too"
            );
        });
    }

    /// The badge cannot be mistaken for a collapsed pip strip: it is a taller
    /// filled pill, and it is separated from the pips by a visible gap rather
    /// than butted against them.
    #[test]
    fn badge_is_visually_distinct_from_collapsed_pips() {
        in_frame(220.0, |ui| {
            let item = row(true, 4, PANE_DOT_MAX + 3);
            let geom = RowGeometry::measure(ui, &item, 220.0);
            let (pip_origin, layout) = geom.pips.as_ref().expect("many panes render pips");
            let (badge, _) = geom.badge.as_ref().expect("a badge count renders a badge");
            assert!(
                layout.overflow.is_some(),
                "setup: this many panes must collapse into an overflow count"
            );
            assert!(
                badge.left() - (pip_origin.x + layout.width) >= PIP_BADGE_GAP - 0.01,
                "the badge must not read as glued to the pip strip"
            );
            assert!(
                badge.height() > PANE_DOT_RADIUS * 2.0 + 1.0,
                "the badge pill must be taller than a pip so the two never \
                 read as the same kind of thing"
            );
        });
    }

    /// The pip strip's width is measured once and reused: the budget the tier
    /// is laid out against is the same number the capsules are painted with.
    #[test]
    fn pip_strip_width_is_measured_once() {
        in_frame(320.0, |ui| {
            let item = row(true, 0, 5);
            let geom = RowGeometry::measure(ui, &item, 320.0);
            let (origin, layout) = geom.pips.as_ref().expect("five panes render pips");
            let last = layout.groups.last().expect("one capsule per window");
            assert!(
                (last.x + last.width - layout.width).abs() < 0.01,
                "capsules must fill exactly the width the strip reserved"
            );
            assert!(
                (origin.x - geom.gutter.right()).abs() < 0.01,
                "the strip must start at the content lane, under the name"
            );
        });
    }

    /// Regression: session restore can leave focus on a pane past PANE_DOT_MAX
    /// (the strip caps at 8 dots, focused_idx == 8). The pin must be skipped,
    /// not index out of bounds.
    #[test]
    fn pips_focused_pane_past_dot_cap_does_not_panic() {
        let dots = PaneDots {
            focused_idx: Some(PANE_DOT_MAX),
            ..test_dots(PANE_DOT_MAX + 1, one_window(PANE_DOT_MAX + 1))
        };
        let layout = PipLayout::measure(&dots, 400.0).expect("nine panes render pips");
        assert_eq!(layout.overflow, Some(1));
        assert!(layout.dot_center_x(PANE_DOT_MAX).is_none());

        let colors = Colors::from_config(&crate::config::ThemeConfig::default());
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show_inside(ui, |ui| {
                paint_pips(
                    ui,
                    &dots,
                    Pos2::new(10.0, 20.0),
                    &layout,
                    &colors,
                    1.0,
                    false,
                );
            });
        });
    }

    /// Multi-window contexts get one capsule per window, in order, separated by
    /// a visible gap — the boundary is what tells a user which panes will come
    /// back together.
    #[test]
    fn each_spatial_window_gets_its_own_capsule() {
        let dots = test_dots(
            5,
            vec![
                PaneDotWindow {
                    start: 0,
                    count: 2,
                    is_return_target: true,
                    is_active: true,
                },
                PaneDotWindow {
                    start: 2,
                    count: 3,
                    is_return_target: false,
                    is_active: false,
                },
            ],
        );
        let layout = PipLayout::measure(&dots, 200.0).expect("five panes render pips");
        assert_eq!(layout.groups.len(), 2);
        assert!(
            (layout.groups[1].x - (layout.groups[0].x + layout.groups[0].width))
                >= WINDOW_GROUP_GAP - 0.01,
            "capsules must be separated by the window gap"
        );
        for idx in 0..5 {
            assert!(
                layout.dot_center_x(idx).is_some(),
                "every visible dot belongs to a capsule"
            );
        }
    }
}
