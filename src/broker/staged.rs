//! Staged grant-store writes (stint 1716).
//!
//! Every typed monitor mutation that can touch a durable row commits here, so
//! a failed save never leaves the host admitting more than it has sealed:
//! what the live rows admit stays within the last sealed durable rows plus
//! the ephemeral grants in force.
//!
//! A change that could admit more than the live rows do is sealed before it
//! is published. Any other change is published at once and then sealed; if
//! that seal fails the change stays live and the store remembers that its
//! durable rows are not on disk.

use super::{gate, Decision, GrantRecord, GrantStore, TargetType};

/// Whether a commit that does not widen durable authority writes the file.
/// A widening always does, before it is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Persist {
    /// A durable decision.
    Always,
    /// A decision that lives in memory.
    WhenWidening,
}

impl Persist {
    pub(super) fn for_rows(rows: &[GrantRecord]) -> Self {
        if rows.iter().any(GrantRecord::is_durable) {
            Self::Always
        } else {
            Self::WhenWidening
        }
    }
}

/// The live durable rows differ from what the caller asked to be sealed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Unsaved {
    /// A widening. Nothing changed.
    NotApplied(String),
    /// A narrowing is in effect, and the disk still holds what it removed.
    Live(String),
}

impl Unsaved {
    /// What the person is told. `done` is the past tense of what they asked
    /// for, used when it is in effect now.
    pub(super) fn message(self, done: &str) -> String {
        match self {
            Self::NotApplied(error) => gate::grant_not_saved(&error),
            Self::Live(error) => format!(
                "{done} now, but the change could not be saved, so the earlier permission may come back after a restart: {error}"
            ),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DurableChange {
    None,
    Narrows,
    Widens,
}

impl DurableChange {
    /// Rows are compared whole, so a rewritten row is one removed and one
    /// added. Unsure means widening.
    fn between(live: &[GrantRecord], staged: &[GrantRecord]) -> Self {
        let only_in = |rows: &[GrantRecord], other: &[GrantRecord]| -> Vec<GrantRecord> {
            rows.iter()
                .filter(|row| row.is_durable() && !other.contains(row))
                .cloned()
                .collect()
        };
        let added = only_in(staged, live);
        let removed = only_in(live, staged);
        if added.is_empty() && removed.is_empty() {
            return Self::None;
        }
        let unblocks = |row: &GrantRecord| {
            row.decision != Decision::Allow
                && !staged
                    .iter()
                    .any(|kept| kept.is_durable() && still_blocks(kept, row))
        };
        if added.iter().any(|row| row.decision == Decision::Allow) || removed.iter().any(unblocks) {
            Self::Widens
        } else {
            Self::Narrows
        }
    }
}

/// Whether `new` blocks every request `old` blocked, at least as firmly and
/// for at least as long.
fn still_blocks(new: &GrantRecord, old: &GrantRecord) -> bool {
    if new.decision.permissiveness() > old.decision.permissiveness()
        || new
            .expires_at
            .is_some_and(|ends| old.expires_at.is_none_or(|had| had > ends))
    {
        return false;
    }
    // A coarse capability denial answers every request for that capability.
    let coarse_denial = new.decision == Decision::Deny
        && new.binding_schema < 1
        && new.target_type == TargetType::Capability
        && new.bound_run().is_none()
        && new.run_requester_pane.is_none()
        && new.actor == old.actor
        && new.target_type == old.target_type
        && new.target_id == old.target_id
        && new.workspace_root == old.workspace_root;
    let same_scope = GrantRecord {
        decision: new.decision,
        expires_at: new.expires_at,
        source: new.source,
        kind: new.kind,
        created_at: new.created_at,
        grant_id: new.grant_id.clone(),
        ..old.clone()
    } == *new;
    coarse_denial || same_scope
}

impl GrantStore {
    /// Apply `change` to a copy of the live rows, then publish and seal it in
    /// the order its effect on durable authority requires.
    pub(super) fn commit_rows<T>(
        &mut self,
        mutation: &'static str,
        persist: Persist,
        change: impl FnOnce(&mut Vec<GrantRecord>) -> T,
    ) -> (T, Result<(), Unsaved>) {
        let mut staged = self.records().to_vec();
        let out = change(&mut staged);
        (out, self.publish(mutation, persist, staged))
    }

    fn publish(
        &mut self,
        mutation: &'static str,
        persist: Persist,
        staged: Vec<GrantRecord>,
    ) -> Result<(), Unsaved> {
        let effect = DurableChange::between(self.records(), &staged);
        if effect == DurableChange::Widens {
            if let Err(error) = self.seal_rows(&staged) {
                log::warn!("grant_store: {mutation} was not saved and changed nothing: {error}");
                return Err(Unsaved::NotApplied(error));
            }
            *self.records_mut() = staged;
            self.note_sealed(mutation);
            return Ok(());
        }
        *self.records_mut() = staged;
        self.unsaved |= effect == DurableChange::Narrows;
        if persist == Persist::WhenWidening {
            return Ok(());
        }
        match self.seal_rows(self.records()) {
            Ok(()) => {
                self.note_sealed(mutation);
                Ok(())
            }
            Err(error) if self.unsaved => {
                log::warn!(
                    "grant_store: {mutation} is live but was not saved; the next save writes it: {error}"
                );
                Err(Unsaved::Live(error))
            }
            // Only ephemeral rows changed, and the disk never holds those.
            Err(error) => {
                log::warn!(
                    "grant_store: save after {mutation} failed, no durable row changed: {error}"
                );
                Ok(())
            }
        }
    }

    /// The live durable rows are the sealed ones.
    pub(super) fn note_sealed(&mut self, mutation: &str) {
        if std::mem::take(&mut self.unsaved) {
            log::info!("grant_store: {mutation} saved every row that was live but unsaved");
        }
    }
}

#[cfg(test)]
#[path = "staged_tests.rs"]
mod tests;
