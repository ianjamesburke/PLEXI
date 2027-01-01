//! Encapsulates the active-context index so it can only be mutated through
//! controlled methods. Direct field assignment (`active_context = n`) is a
//! compile error outside this module, which makes the class of "forgot to call
//! switch_workspace" bugs structurally impossible.
//!
//! Navigation → `PlexiApp::switch_workspace`
//! Structural ops (create/delete/reorder) → methods on this struct

use crate::host::context::Context;

/// Where a sidebar reorder sends a context among the unparked ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContextMove {
    Top,
    Up,
    Down,
    Bottom,
}

pub(crate) struct WorkspaceRouter {
    active: usize,
    contexts: Vec<Context>,
}

impl WorkspaceRouter {
    pub(crate) fn new(contexts: Vec<Context>, active: usize) -> Self {
        debug_assert!(
            contexts.is_empty() || active < contexts.len(),
            "Active index out of bounds"
        );
        Self { active, contexts }
    }

    // ── Read ─────────────────────────────────────────────────────────────────

    pub(crate) fn active_idx(&self) -> usize {
        self.active
    }

    pub(crate) fn active(&self) -> &Context {
        &self.contexts[self.active]
    }

    pub(crate) fn get(&self, idx: usize) -> &Context {
        &self.contexts[idx]
    }

    pub(crate) fn get_mut(&mut self, idx: usize) -> &mut Context {
        &mut self.contexts[idx]
    }

    pub(crate) fn len(&self) -> usize {
        self.contexts.len()
    }

    pub(crate) fn iter(&self) -> std::slice::Iter<'_, Context> {
        self.contexts.iter()
    }


    pub(crate) fn position<F: Fn(&Context) -> bool>(&self, f: F) -> Option<usize> {
        self.contexts.iter().position(f)
    }

    /// The unparked contexts in sidebar order. Their positions here are what
    /// Cmd+1 to Cmd+9 and next/previous context count by.
    pub(crate) fn unparked(&self) -> Vec<usize> {
        (0..self.contexts.len())
            .filter(|&i| !self.contexts[i].parked)
            .collect()
    }

    /// The context next/previous lands on, wrapping at both ends. `None` when
    /// there is nowhere else to go.
    pub(crate) fn cycle(&self, forward: bool) -> Option<usize> {
        let order = self.unparked();
        let target = if forward {
            order.iter().find(|&&i| i > self.active).or(order.first())
        } else {
            order
                .iter()
                .rev()
                .find(|&&i| i < self.active)
                .or(order.last())
        };
        target.copied().filter(|&i| i != self.active)
    }

    // ── Structural mutation (create / delete) ────────────────────────────────

    pub(crate) fn push(&mut self, ctx: Context) {
        self.contexts.push(ctx);
    }

    /// Set active to the last context (call after push for new-context flow).
    pub(crate) fn activate_last(&mut self) {
        self.active = self.contexts.len().saturating_sub(1);
    }

    /// Remove at `idx` and adjust the active index to stay coherent.
    pub(crate) fn remove_at(&mut self, idx: usize) -> Context {
        let ctx = self.contexts.remove(idx);
        if self.active >= self.contexts.len() {
            self.active = self.contexts.len().saturating_sub(1);
        } else if self.active > idx {
            self.active -= 1;
        }
        ctx
    }

    /// Raw set — used by context navigation and post-delete sync when the
    /// exact target index is known.
    /// Never call from action handlers; call `PlexiApp::switch_workspace` instead.
    pub(crate) fn set_active(&mut self, idx: usize) {
        debug_assert!(
            idx < self.contexts.len(),
            "Target active index out of bounds"
        );
        self.active = idx;
    }

    // ── Reorder ops (sidebar drag / move-to-top etc.) ────────────────────────
    // Each op maintains active coherence atomically.

    /// Move a context one slot, or to an end, among the unparked ones. Returns
    /// `false` when it is parked or already there.
    pub(crate) fn reorder(&mut self, idx: usize, mv: ContextMove) -> bool {
        let mut order = self.unparked();
        let Some(pos) = order.iter().position(|&i| i == idx) else {
            return false;
        };
        let last = order.len() - 1;
        let new_pos = match mv {
            ContextMove::Top => 0,
            ContextMove::Up => pos.saturating_sub(1),
            ContextMove::Down => (pos + 1).min(last),
            ContextMove::Bottom => last,
        };
        if new_pos == pos {
            return false;
        }
        order.remove(pos);
        order.insert(new_pos, idx);
        order.extend((0..self.contexts.len()).filter(|&i| self.contexts[i].parked));
        self.apply_order(&order);
        true
    }

    /// Reorder the entire context vec to match `new_order`, a permutation of
    /// the current indices `0..len`. The active context is tracked by identity,
    /// so its index is rewritten to wherever it lands. Used by sidebar drag-drop
    /// to commit a fully re-partitioned (active/parked) ordering atomically.
    pub(crate) fn apply_order(&mut self, new_order: &[usize]) {
        debug_assert_eq!(
            new_order.len(),
            self.contexts.len(),
            "apply_order needs a full permutation"
        );
        let active_id = self.contexts[self.active].context_id;
        let mut slots: Vec<Option<Context>> = self.contexts.drain(..).map(Some).collect();
        let mut reordered: Vec<Context> = Vec::with_capacity(slots.len());
        for &idx in new_order {
            reordered.push(
                slots[idx]
                    .take()
                    .expect("apply_order: each index referenced exactly once"),
            );
        }
        self.contexts = reordered;
        self.active = self
            .contexts
            .iter()
            .position(|c| c.context_id == active_id)
            .expect("apply_order: active context survives reorder");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn router(parked: &[bool], active: usize) -> WorkspaceRouter {
        let contexts = parked
            .iter()
            .enumerate()
            .map(|(i, &parked)| Context {
                name: format!("ctx{i}").into(),
                root: PathBuf::from("/tmp"),
                description: None,
                context_id: i as u64,
                parked,
            })
            .collect();
        WorkspaceRouter::new(contexts, active)
    }

    fn ids(router: &WorkspaceRouter) -> Vec<u64> {
        router.iter().map(|c| c.context_id).collect()
    }

    #[test]
    fn cycling_skips_parked_contexts_and_wraps() {
        let r = router(&[false, true, false], 0);
        assert_eq!(r.cycle(true), Some(2));
        assert_eq!(r.cycle(false), Some(2));
        assert_eq!(router(&[false, true], 0).cycle(true), None);
        // From a parked context the nearest unparked one is next.
        assert_eq!(router(&[false, true, false], 1).cycle(true), Some(2));
    }

    #[test]
    fn reordering_moves_past_parked_contexts_and_keeps_the_active_one() {
        let mut r = router(&[false, true, false, false], 2);
        assert!(r.reorder(2, ContextMove::Up));
        assert_eq!(ids(&r), vec![2, 0, 3, 1]);
        assert_eq!(r.active().context_id, 2);
        assert!(!r.reorder(0, ContextMove::Up), "already first");
        assert!(!r.reorder(3, ContextMove::Top), "parked");
        assert!(r.reorder(0, ContextMove::Bottom));
        assert_eq!(ids(&r), vec![0, 3, 2, 1]);
        assert_eq!(r.active().context_id, 2);
    }

    #[test]
    fn removing_a_context_keeps_the_active_one() {
        let mut r = router(&[false, false, false], 2);
        r.remove_at(0);
        assert_eq!(r.active().context_id, 2);
        r.remove_at(1);
        assert_eq!(r.active().context_id, 1);
    }
}
