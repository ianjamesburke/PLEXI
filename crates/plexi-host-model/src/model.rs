/// A pane's handle: unique within one running host, allocated only by
/// [`HostModel::alloc_pane_id`].
pub type PaneId = u64;

pub struct HostModel {
    next_pane_id: PaneId,
}

impl Default for HostModel {
    fn default() -> Self {
        Self::new()
    }
}

impl HostModel {
    pub fn new() -> Self {
        Self {
            next_pane_id: 1,
        }
    }

    /// Allocate a new pane ID. `HostModel` is the sole ID allocator: every
    /// pane ID in `PlexiApp.windows.panes` must be obtained here. The pane
    /// registry itself (the `Pane` structs) lives in `PlexiApp.windows.panes`.
    pub fn alloc_pane_id(&mut self) -> PaneId {
        let id = self.next_pane_id;
        self.next_pane_id += 1;
        id
    }

    /// Next pane ID that `alloc_pane_id` will return. Used by workspace restore
    /// to persist and resume the allocation counter without double-allocating.
    pub fn next_pane_id(&self) -> PaneId {
        self.next_pane_id
    }

    /// Seed the counter from a persisted workspace. Only safe to call before
    /// any panes have been opened, because lowering the counter would collide
    /// with existing IDs. A warning is logged if the caller asks for a value
    /// below the current high-water mark.
    pub fn seed_next_pane_id(&mut self, id: PaneId) {
        if id < self.next_pane_id {
            log::warn!(
                "HostModel::seed_next_pane_id({id}) below current {}; clamping",
                self.next_pane_id
            );
            return;
        }
        self.next_pane_id = id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── HostModel pane id invariants ──────────────────────────────────────────

    #[test]
    fn new_model_reserves_bootstrap_pane_id() {
        let model = HostModel::new();
        assert_eq!(
            model.next_pane_id(),
            1,
            "HostModel::new() reserves pane id 0 for the bootstrap pane"
        );
    }

    #[test]
    fn alloc_pane_id_is_monotone_and_advances_counter() {
        let mut model = HostModel::new();
        let a = model.alloc_pane_id();
        let b = model.alloc_pane_id();
        let c = model.alloc_pane_id();
        assert!(
            a < b && b < c,
            "alloc_pane_id must return strictly increasing IDs"
        );
        assert_eq!(model.next_pane_id(), c + 1);
    }

    #[test]
    fn seed_next_pane_id_positions_allocations_above_restored_ids() {
        let mut model = HostModel::new();
        let max_restored = 99u64;
        model.seed_next_pane_id(max_restored + 1);
        assert_eq!(model.next_pane_id(), max_restored + 1);
        for _ in 0..5 {
            let id = model.alloc_pane_id();
            assert!(
                id > max_restored,
                "post-seed allocation id={id} must exceed max restored id={max_restored}"
            );
        }
    }
}
