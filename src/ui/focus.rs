// layout-gap: no layout-report matrix yet
//! Per-frame text-surface registry (stint 0429).
//!
//! Text widgets never call `request_focus`/`surrender_focus` themselves.
//! Instead they register their egui id against the pane or overlay that owns
//! them, and the post-frame reconciler
//! (`crate::app::input_owner::PlexiApp::reconcile_egui_focus`) projects the
//! host's single `InputOwner` onto egui focus: the owner's surface gets
//! focus, every other registered surface surrenders it. Stale focus is
//! structurally impossible because focus is re-derived from host state every
//! frame instead of being hand-managed by each widget.

use crate::app::input_owner::OverlaySurface;
use plexi_host_model::model::PaneId;
use egui::Id;

pub(crate) const TEXT_SURFACE_REGISTRY_ID: &str = "plexi_text_surface_registry";

/// Which host entity a text surface belongs to. Mirrors the two
/// focus-bearing variants of [`crate::app::input_owner::InputOwner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SurfaceKey {
    Overlay(OverlaySurface),
    Pane(PaneId),
}

/// One frame's worth of surface registrations and claims.
#[derive(Clone, Default)]
pub(crate) struct SurfaceRegistry {
    /// `(key, id, is_default)` in registration order.
    pub(crate) surfaces: Vec<(SurfaceKey, Id, bool)>,
    /// Declarative action buttons share pane focus ownership with text fields.
    pub(crate) actions: Vec<(SurfaceKey, Id)>,
    pub(crate) list_rows: Vec<(SurfaceKey, Id)>,
    /// (List widget, action widget) pairs for actions that also select a row.
    pub(crate) list_item_actions: Vec<(Id, Id)>,
    pub(crate) list_defaults: Vec<(SurfaceKey, Id)>,
    /// Explicit focus claims; the last claim whose key matches the frame's
    /// input owner wins.
    pub(crate) claims: Vec<(SurfaceKey, Id)>,
    /// Modal focus traps (stint 1493): while `key` owns input, keyboard focus
    /// stays on these ids, in Tab order.
    pub(crate) traps: Vec<(SurfaceKey, Vec<Id>)>,
}

impl SurfaceRegistry {
    /// True if `id` is registered (under any key).
    pub(crate) fn contains(&self, id: Id) -> bool {
        self.surfaces.iter().any(|(_, sid, _)| *sid == id)
            || self.actions.iter().any(|(_, sid)| *sid == id)
            || self.list_rows.iter().any(|(_, sid)| *sid == id)
    }

    /// True if `id` is registered under `key`.
    pub(crate) fn is_surface_of(&self, key: SurfaceKey, id: Id) -> bool {
        self.is_text_surface_of(key, id) || self.actions.contains(&(key, id))
            || self.list_rows.contains(&(key, id))
    }

    pub(crate) fn is_text_surface_of(&self, key: SurfaceKey, id: Id) -> bool {
        self.surfaces
            .iter()
            .any(|(skey, sid, _)| *skey == key && *sid == id)
    }

    /// The first surface registered as a default for `key`, if any.
    pub(crate) fn default_for(&self, key: SurfaceKey) -> Option<Id> {
        self.surfaces
            .iter()
            .find(|(skey, _, is_default)| *skey == key && *is_default)
            .map(|(_, sid, _)| *sid)
    }

    /// The focus trap registered for `key`, if any.
    pub(crate) fn trap_for(&self, key: SurfaceKey) -> Option<&[Id]> {
        self.traps
            .iter()
            .rev()
            .find(|(tkey, _)| *tkey == key)
            .map(|(_, ids)| ids.as_slice())
    }

    /// The last claim registered for `key`, if any.
    pub(crate) fn claim_for(&self, key: SurfaceKey) -> Option<Id> {
        self.claims
            .iter()
            .rev()
            .find(|(ckey, _)| *ckey == key)
            .map(|(_, cid)| *cid)
    }
}

fn with_registry(ctx: &egui::Context, f: impl FnOnce(&mut SurfaceRegistry)) {
    let registry_id = Id::new(TEXT_SURFACE_REGISTRY_ID);
    ctx.memory_mut(|memory| f(memory.data.get_temp_mut_or_default(registry_id)));
}

/// Register a text surface for this frame. The reconciler surrenders it when
/// its key is not the frame's input owner. A registered surface is never
/// auto-granted focus — use [`register_default_text_surface`] or
/// [`claim_text_surface`] for that.
pub(crate) fn register_text_surface(ctx: &egui::Context, key: SurfaceKey, id: Id) {
    register(ctx, key, id, false);
}

/// Register a text surface as its owner's default: when the owner holds no
/// focused surface, focus is granted here at once (so a widget registered
/// before it draws reads this frame's keys) and again by the reconciler at
/// frame end. The first default registered for a key wins.
pub(crate) fn register_default_text_surface(ctx: &egui::Context, key: SurfaceKey, id: Id) {
    register(ctx, key, id, true);
}

pub(crate) fn register_action_surface(ctx: &egui::Context, key: SurfaceKey, id: Id) {
    with_registry(ctx, |registry| registry.actions.push((key, id)));
}

pub(crate) fn register_list_item_action(ctx: &egui::Context, list: Id, action: Id) {
    with_registry(ctx, |registry| registry.list_item_actions.push((list, action)));
}

pub(crate) fn register_list_surfaces(
    ctx: &egui::Context,
    key: SurfaceKey,
    rows: impl IntoIterator<Item = Id>,
    actions: impl IntoIterator<Item = Id>,
    default: Id,
    claim: Option<Id>,
) {
    with_registry(ctx, |registry| {
        registry.list_rows.extend(rows.into_iter().map(|id| (key, id)));
        registry.actions.extend(actions.into_iter().map(|id| (key, id)));
        registry.list_defaults.push((key, default));
        if let Some(id) = claim {
            registry.claims.push((key, id));
        }
    });
}

fn register(ctx: &egui::Context, key: SurfaceKey, id: Id, is_default: bool) {
    with_registry(ctx, |registry| {
        match registry
            .surfaces
            .iter_mut()
            .find(|(skey, sid, _)| *skey == key && *sid == id)
        {
            Some((_, _, existing_default)) => *existing_default |= is_default,
            None => registry.surfaces.push((key, id, is_default)),
        }
    });
    if is_default {
        crate::app::input_owner::grant_on_register(ctx, key, id);
    }
}

/// Claim focus for a surface this frame. Also registers it. Granted at once
/// and by the reconciler only when `key` is the frame's input owner; a claim
/// from a non-owner is dropped.
pub(crate) fn claim_text_surface(ctx: &egui::Context, key: SurfaceKey, id: Id) {
    with_registry(ctx, |registry| {
        if !registry
            .surfaces
            .iter()
            .any(|(skey, sid, _)| *skey == key && *sid == id)
        {
            registry.surfaces.push((key, id, false));
        }
        registry.claims.push((key, id));
    });
    crate::app::input_owner::grant_on_register(ctx, key, id);
}

/// Trap keyboard focus inside a modal's controls this frame (stint 1493):
/// while `key` owns input, Tab and Shift+Tab cycle `ids` in order and focus
/// never lands on a widget behind the modal. The ids are registered as
/// surfaces of `key`. Nothing is focused until the first Tab.
pub(crate) fn register_focus_trap(ctx: &egui::Context, key: SurfaceKey, ids: &[Id]) {
    with_registry(ctx, |registry| {
        for id in ids {
            if !registry
                .surfaces
                .iter()
                .any(|(skey, sid, _)| *skey == key && sid == id)
            {
                registry.surfaces.push((key, *id, false));
            }
        }
        registry.traps.push((key, ids.to_vec()));
    });
}

/// Where Tab or Shift+Tab moves focus in a trap, from the trap member that
/// held focus last frame (`last`). With none, both enter at the first member,
/// the dialog's safe action (stint 1505); inside, they step and wrap.
pub(crate) fn trap_step(trap: &[Id], last: Option<Id>, backwards: bool) -> Option<Id> {
    let len = trap.len();
    if len == 0 {
        return None;
    }
    let index = match last.and_then(|id| trap.iter().position(|t| *t == id)) {
        Some(i) if backwards => (i + len - 1) % len,
        Some(i) => (i + 1) % len,
        None => 0,
    };
    Some(trap[index])
}

/// Take this frame's registry, leaving it empty for the next frame. Called
/// once per frame by the reconciler.
pub(crate) fn drain_text_surfaces(ctx: &egui::Context) -> SurfaceRegistry {
    let registry_id = Id::new(TEXT_SURFACE_REGISTRY_ID);
    ctx.memory_mut(|memory| {
        let registry = memory.data.get_temp(registry_id).unwrap_or_default();
        memory.data.remove::<SurfaceRegistry>(registry_id);
        registry
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::input_owner::OverlaySurface;
    use crate::app::FocusKind;

    #[test]
    fn registry_dedupes_and_keeps_first_default() {
        let ctx = egui::Context::default();
        let key = SurfaceKey::Pane(7);
        let editor = Id::new("editor");
        let find = Id::new("find");

        register_default_text_surface(&ctx, key, editor);
        register_default_text_surface(&ctx, key, editor);
        register_text_surface(&ctx, key, find);

        let registry = drain_text_surfaces(&ctx);
        assert_eq!(registry.surfaces.len(), 2);
        assert_eq!(registry.default_for(key), Some(editor));
        assert!(registry.is_surface_of(key, find));
        assert!(drain_text_surfaces(&ctx).surfaces.is_empty());
    }

    #[test]
    fn claim_registers_and_last_claim_wins() {
        let ctx = egui::Context::default();
        let key = SurfaceKey::Overlay(OverlaySurface::Layer(FocusKind::CommandPalette));
        let first = Id::new("first");
        let second = Id::new("second");

        claim_text_surface(&ctx, key, first);
        claim_text_surface(&ctx, key, second);

        let registry = drain_text_surfaces(&ctx);
        assert_eq!(registry.claim_for(key), Some(second));
        assert!(registry.contains(first));
        assert_eq!(registry.claim_for(SurfaceKey::Pane(1)), None);
    }

    /// Stint 1493: Tab and Shift+Tab step through a trap and wrap.
    #[test]
    fn trap_step_cycles_and_wraps() {
        let [a, b, c] = [Id::new("a"), Id::new("b"), Id::new("c")];
        let trap = [a, b, c];
        assert_eq!(trap_step(&trap, None, false), Some(a), "Tab enters first");
        assert_eq!(
            trap_step(&trap, None, true),
            Some(a),
            "Shift+Tab also enters at the first, safe member (stint 1505)"
        );
        assert_eq!(trap_step(&trap, Some(a), false), Some(b));
        assert_eq!(trap_step(&trap, Some(c), false), Some(a), "wraps forward");
        assert_eq!(trap_step(&trap, Some(a), true), Some(c), "wraps back");
        assert_eq!(trap_step(&[], None, false), None);
    }

    #[test]
    fn register_then_default_upgrades_in_place() {
        let ctx = egui::Context::default();
        let key = SurfaceKey::Pane(3);
        let id = Id::new("field");

        register_text_surface(&ctx, key, id);
        register_default_text_surface(&ctx, key, id);

        let registry = drain_text_surfaces(&ctx);
        assert_eq!(registry.surfaces.len(), 1);
        assert_eq!(registry.default_for(key), Some(id));
    }
}
