//! Pictogram geometry shared by every surface that draws the same object:
//! the file browser's rows and the picker scope icons both place a folder and
//! a document from these rectangles. Geometry only; each caller owns its fill
//! and stroke.

use egui::{Pos2, Rect, pos2, vec2};

/// A folder: the tab and the body, in `rect`.
pub(crate) fn folder(rect: Rect) -> (Rect, Rect) {
    let tab = Rect::from_min_size(
        pos2(rect.left() + 1.0, rect.top() + 2.0),
        vec2(rect.width() * 0.45, rect.height() * 0.3),
    );
    let body = Rect::from_min_size(
        pos2(rect.left() + 1.0, rect.top() + rect.height() * 0.25),
        vec2(rect.width() - 2.0, rect.height() * 0.7),
    );
    (tab, body)
}

/// A document sheet inset in `rect`, with its folded corner. The fold is the
/// triangle at the sheet's top right, sized to the sheet and clamped between
/// `fold_min` and `fold_max`.
pub(crate) fn sheet(rect: Rect, fold_min: f32, fold_max: f32) -> (Rect, [Pos2; 3]) {
    let sheet = rect.shrink(1.0);
    let fold = (sheet.width().min(sheet.height()) * 0.30).clamp(fold_min, fold_max);
    let corner = [
        pos2(sheet.right() - fold, sheet.top()),
        pos2(sheet.right(), sheet.top()),
        pos2(sheet.right(), sheet.top() + fold),
    ];
    (sheet, corner)
}
