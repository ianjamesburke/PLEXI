//! Staged grant-store writes (stint 1716).
//!
//! Every typed monitor mutation that can touch a durable row commits here, so
//! a failed save never leaves the host admitting more than it has sealed:
//! what the live rows admit stays within the last sealed durable rows plus
//! the ephemeral grants in force.
//!
//! A mutation is taken apart. What it takes away goes live at once and is
//! then sealed; if that seal fails it stays live, and the store remembers
//! that its durable rows are not on disk. What it adds or unblocks is sealed
//! before it goes live; if that seal fails it never does. A replacement that
//! does both to one row waits as a whole.

use super::{gate, Decision, GrantRecord, GrantStore, TargetType};

/// Whether a commit that does not widen durable authority writes the file.
/// A widening always does, before it is published.
pub(super) enum Persist<'a> {
    /// A durable decision.
    Always,
    /// A decision that lives in memory.
    WhenWidening,
    /// Append an audit row after applying any narrowing and before sealing.
    AfterAudit(&'a mut dyn FnMut() -> Result<(), String>),
}

impl Persist<'_> {
    pub(super) fn for_rows(rows: &[GrantRecord]) -> Self {
        if rows.iter().any(GrantRecord::is_durable) {
            Self::Always
        } else {
            Self::WhenWidening
        }
    }

    fn append_audit(&mut self) -> Result<(), String> {
        if let Self::AfterAudit(append) = self {
            return append();
        }
        Ok(())
    }
}

/// A mutation is not fully live and sealed.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Unsaved {
    error: String,
    /// The part that takes away, or all of the mutation, is in effect.
    pub(super) live: bool,
    /// Rows that part took out of the live store.
    pub(super) removed: usize,
    /// A part that adds or unblocks is not in effect.
    pub(super) withheld: bool,
    /// The disk still admits something the live rows do not.
    pub(super) owed: bool,
}

impl Unsaved {
    /// What the person is told. `done` is the past tense of what they asked
    /// for, used for what is in effect now.
    pub(super) fn message(&self, done: &str) -> String {
        let error = &self.error;
        match (self.live, self.withheld) {
            (false, _) => gate::grant_not_saved(error),
            (true, false) => format!(
                "{done} now, but the change could not be saved, so the earlier permission may come back after a restart: {error}"
            ),
            (true, true) => format!(
                "{done} only in part: what this takes away is gone now{}, and the rest could not be saved and is not in effect: {error}",
                self.comes_back()
            ),
        }
    }

    /// What the person is told about revoking `name`.
    pub(super) fn revoke_message(&self, name: &str) -> String {
        let error = &self.error;
        match (self.live, self.withheld) {
            (false, _) => {
                format!("revoke of {name} was not saved: {error}. The grant still stands.")
            }
            (true, false) if self.removed == 0 => format!(
                "Nothing stored for {name} is in effect now, but an earlier change could not be saved and may come back after a restart: {error}"
            ),
            (true, false) if !self.owed => {
                format!("Revoked now, but the change could not be saved: {error}")
            }
            (true, false) => self.message("Revoked"),
            (true, true) => format!(
                "Revoked what {name} was allowed now{}. A stored Deny or Ask for it still stands, because clearing it could not be saved: {error}",
                self.comes_back()
            ),
        }
    }

    fn comes_back(&self) -> &'static str {
        if self.owed {
            ", but that could not be saved and may come back after a restart"
        } else {
            ""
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
        if added.iter().any(|row| row.decision == Decision::Allow)
            || removed.iter().any(|row| unblocks(row, staged))
        {
            Self::Widens
        } else {
            Self::Narrows
        }
    }
}

/// Whether dropping `row` in favour of `staged` lets through what it blocked.
fn unblocks(row: &GrantRecord, staged: &[GrantRecord]) -> bool {
    row.is_durable()
        && row.decision != Decision::Allow
        && !staged
            .iter()
            .any(|kept| kept.is_durable() && still_blocks(kept, row))
}

/// Whether one row can replace the other.
fn same_row(a: &GrantRecord, b: &GrantRecord) -> bool {
    a.actor == b.actor && a.target_id == b.target_id && a.workspace_root == b.workspace_root
}

/// The part of `live -> staged` that takes away: every removed row goes
/// except a block whose removal admits more and a row an added Allow
/// replaces; every added block comes except one replacing a block that stays.
fn narrowed(live: &[GrantRecord], staged: &[GrantRecord]) -> Vec<GrantRecord> {
    let allows: Vec<&GrantRecord> = staged
        .iter()
        .filter(|row| row.decision == Decision::Allow && !live.contains(row))
        .collect();
    let blocks: Vec<&GrantRecord> = live
        .iter()
        .filter(|row| !staged.contains(row) && unblocks(row, staged))
        .collect();
    let stays = |row: &GrantRecord| {
        staged.contains(row)
            || blocks.contains(&row)
            || allows.iter().any(|added| same_row(added, row))
    };
    let comes = |row: &GrantRecord| {
        row.decision != Decision::Allow
            && !live.contains(row)
            && !blocks.iter().any(|kept| same_row(kept, row))
    };
    let part: Vec<GrantRecord> = live
        .iter()
        .filter(|row| stays(row))
        .chain(staged.iter().filter(|row| comes(row)))
        .cloned()
        .collect();
    if DurableChange::between(live, &part) != DurableChange::Widens {
        return part;
    }
    // A block that goes is covered only by one that waits, so every durable
    // block stays.
    live.iter()
        .filter(|row| stays(row) || (row.is_durable() && row.decision != Decision::Allow))
        .cloned()
        .collect()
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
        persist: Persist<'_>,
        change: impl FnOnce(&mut Vec<GrantRecord>) -> T,
    ) -> (T, Result<(), Unsaved>) {
        let mut staged = self.records().to_vec();
        let out = change(&mut staged);
        (out, self.publish(mutation, persist, staged))
    }

    fn publish(
        &mut self,
        mutation: &'static str,
        mut persist: Persist<'_>,
        staged: Vec<GrantRecord>,
    ) -> Result<(), Unsaved> {
        if DurableChange::between(self.records(), &staged) == DurableChange::Widens {
            let part = narrowed(self.records(), &staged);
            let live = part != self.records();
            let removed = self.go_live(mutation, part);
            return match persist.append_audit().and_then(|()| self.seal_rows(&staged)) {
                Ok(()) => {
                    self.go_live(mutation, staged);
                    self.note_sealed(mutation);
                    Ok(())
                }
                Err(error) => {
                    log::warn!(
                        "grant_store: {mutation} was not saved; {removed} row(s) removed live, nothing added or unblocked: {error}"
                    );
                    Err(Unsaved {
                        error,
                        live,
                        removed,
                        withheld: true,
                        owed: live && self.unsaved,
                    })
                }
            };
        }
        let removed = self.go_live(mutation, staged);
        if matches!(persist, Persist::WhenWidening) {
            return Ok(());
        }
        let audit = persist.append_audit();
        let audit_failed = audit.is_err();
        match audit.and_then(|()| self.seal_rows(self.records())) {
            Ok(()) => {
                self.note_sealed(mutation);
                Ok(())
            }
            Err(error) if self.unsaved || audit_failed => {
                log::warn!(
                    "grant_store: {mutation} is live but was not saved: {error}"
                );
                Err(Unsaved {
                    error,
                    live: true,
                    removed,
                    withheld: false,
                    owed: self.unsaved,
                })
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

    /// Publish `rows`, which never widen on what is sealed. Returns how many
    /// rows went.
    fn go_live(&mut self, mutation: &str, rows: Vec<GrantRecord>) -> usize {
        let live = std::mem::replace(self.records_mut(), rows);
        let rows = self.records();
        let removed = live.iter().filter(|row| !rows.contains(row)).count();
        for row in rows.iter().filter(|row| !live.contains(row)) {
            row.log_recorded();
        }
        if removed > 0 {
            log::info!("grant_store: {mutation} removed {removed} row(s)");
        }
        self.unsaved |= DurableChange::between(&live, self.records()) == DurableChange::Narrows;
        removed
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
