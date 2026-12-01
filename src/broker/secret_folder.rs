//! Which folders may use the secrets saved under a workspace id (stint 1878).
//!
//! A row is a standing grant for the local user: the folder's real path in
//! `workspace_root`, the workspace id in `resource_id`. The id in
//! `workspace.toml` names the stored values and opens nothing by itself, so a
//! copied folder, or one whose id was edited, has no row.
//!
//! A person's Allow writes a `user` row. The writes no click stands behind (the
//! one-time upgrade seed, the first save under a new id, and a git worktree of
//! an approved checkout) write `workspace` rows through the methods here.
//!
//! Removing a row leaves a [`FOLLOW_FOLDER_TOOL`] block behind, so the folder
//! comes back only by a click.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use super::gate::{Admission, AdmitRequest, AuditFact, PermissionMonitor};
use super::principal::{Principal, RecordOwner};
use super::staged::Persist;
use super::{
    insert_row, ActorScope, Decision, GrantDuration, GrantRecord, GrantSource, PermissionRequest,
    TargetType,
};

/// Broker tool for letting one folder use one workspace id's secrets.
pub(crate) const USE_FOLDER_TOOL: &str = "secret.use_folder";

/// A Deny row for this says the folder was removed: it is not followed as a
/// git worktree again, and its id is not new.
const FOLLOW_FOLDER_TOOL: &str = "secret.follow_folder";

/// The block that removing an approved-folder row leaves behind.
pub(super) fn removed_block(row: &GrantRecord) -> Option<GrantRecord> {
    (row.target_id == USE_FOLDER_TOOL && row.decision == Decision::Allow).then(|| GrantRecord {
        target_id: FOLLOW_FOLDER_TOOL.into(),
        decision: Decision::Deny,
        source: GrantSource::Workspace,
        grant_id: format!("grant_{}", uuid::Uuid::new_v4()),
        ..row.clone()
    })
}

/// A folder and the workspace id it may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovedFolder {
    pub(crate) folder: PathBuf,
    pub(crate) id: String,
}

fn names_folder_rule(row: &GrantRecord, id: &str) -> bool {
    matches!(row.target_id.as_str(), USE_FOLDER_TOOL | FOLLOW_FOLDER_TOOL)
        && row.resource_id.as_deref() == Some(id)
}

/// The broker's answer to a folder that is not approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FolderAsk {
    Approved,
    Denied,
    Waiting(String),
}

fn input(id: &str) -> String {
    serde_json::json!({ "workspace_id": id }).to_string()
}

fn request<'a>(folder: &'a Path, input: &'a str) -> AdmitRequest<'a> {
    AdmitRequest {
        call_id: "",
        tool: USE_FOLDER_TOOL,
        input_json: input,
        principal: &Principal::LocalUser,
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root: folder,
        context_id: 0,
        package_id: "",
        instance_id: 0,
        target_type: TargetType::Secret,
    }
}

impl PermissionMonitor {
    fn folder_binding(&self, folder: &Path, id: &str) -> Result<super::ExactBinding, String> {
        let input = input(id);
        let fingerprint = super::gate::fingerprint_args(&input)?;
        Ok(self.exact_binding(&request(folder, &input), fingerprint))
    }

    /// The stored decision for `folder` and `id`. Files nothing.
    pub(crate) fn secret_folder_decision(&self, folder: &Path, id: &str) -> Decision {
        match self.folder_binding(folder, id) {
            Ok(binding) => self
                .store()
                .evaluate(&PermissionRequest::exact(&binding), None),
            Err(_) => Decision::Deny,
        }
    }

    /// Folders approved for `id`, in no particular order.
    pub(crate) fn secret_folders(&self, id: &str) -> Vec<PathBuf> {
        self.store()
            .records()
            .iter()
            .filter(|row| row.target_id == USE_FOLDER_TOOL && row.decision == Decision::Allow)
            .filter(|row| row.resource_id.as_deref() == Some(id))
            .filter_map(|row| row.workspace_root.clone())
            .collect()
    }

    /// Every approved folder, by path.
    pub(crate) fn approved_secret_folders(&self) -> Vec<ApprovedFolder> {
        let mut folders: Vec<_> = self
            .store()
            .records()
            .iter()
            .filter(|row| row.target_id == USE_FOLDER_TOOL && row.decision == Decision::Allow)
            .filter_map(|row| {
                Some(ApprovedFolder {
                    folder: row.workspace_root.clone()?,
                    id: row.resource_id.clone()?,
                })
            })
            .collect();
        folders.sort_by(|a, b| (&a.folder, &a.id).cmp(&(&b.folder, &b.id)));
        folders.dedup();
        folders
    }

    /// Take `folder` off the list for `id`. Its secrets are withheld again and
    /// its next use asks.
    pub(crate) fn remove_secret_folder(&self, folder: &Path, id: &str) -> Result<(), String> {
        let rows: Vec<String> = self
            .store()
            .records()
            .iter()
            .filter(|row| {
                row.target_id == USE_FOLDER_TOOL
                    && row.decision == Decision::Allow
                    && row.workspace_root.as_deref() == Some(folder)
                    && row.resource_id.as_deref() == Some(id)
            })
            .map(|row| row.grant_id.clone())
            .collect();
        if rows.is_empty() {
            return Err(format!("{} is not an approved folder.", folder.display()));
        }
        for row in &rows {
            self.revoke_grant_id(row)?;
        }
        log::info!(
            "secret_folder: removed folder={} id={id}",
            folder.display()
        );
        Ok(())
    }

    /// Whether any folder was ever decided for `id`: approved, denied, or
    /// removed again.
    pub(crate) fn secret_folder_id_known(&self, id: &str) -> bool {
        self.store()
            .records()
            .iter()
            .any(|row| names_folder_rule(row, id))
    }

    /// Whether nothing was decided, removed or asked about `folder`, so a
    /// proven git worktree may be approved without a click.
    pub(crate) fn secret_folder_may_follow(&self, folder: &Path, id: &str) -> bool {
        !self.secret_folder_refused(folder, id)
            && !self.secret_folder_waiting(folder, id)
            && !self
                .store()
                .records()
                .iter()
                .any(|row| names_folder_rule(row, id) && row.workspace_root.as_deref() == Some(folder))
    }

    /// Approve `folder`, a proven git worktree of `approved`, for `id`.
    pub(crate) fn follow_secret_folder(
        &self,
        approved: &Path,
        folder: &Path,
        id: &str,
    ) -> Result<(), String> {
        let row = self.folder_row(folder, id)?;
        // The fact first: a follow nobody can look up does not happen.
        self.audit(&AuditFact {
            kind: "secret_folder_follow".into(),
            actor: RecordOwner::Host("host".into()),
            call_id: String::new(),
            grant_id: row.grant_id.clone(),
            resource_id: format!("{id}@{}", folder.display()),
            args_fingerprint: String::new(),
            operation_id: String::new(),
            decision: format!("worktree_of={}", approved.display()),
            revision_before: String::new(),
            revision_after: String::new(),
        })?;
        // Git answered without the lock held, so look again.
        let store = self.store();
        let rules = |path: &Path| -> Vec<(&str, Decision)> {
            store
                .records()
                .iter()
                .filter(|row| names_folder_rule(row, id))
                .filter(|row| row.workspace_root.as_deref() == Some(path))
                .map(|row| (row.target_id.as_str(), row.decision))
                .collect()
        };
        if !rules(folder).is_empty() {
            return Err("it was decided meanwhile".into());
        }
        let mut vouching = rules(approved);
        vouching.retain(|(tool, _)| *tool == USE_FOLDER_TOOL);
        if vouching.is_empty() || vouching.iter().any(|rule| rule.1 != Decision::Allow) {
            return Err("its checkout is no longer approved".into());
        }
        let ((), saved) = self.commit_held(store, "secret_folder_follow", Persist::Always, |rows| {
            insert_row(rows, row);
        });
        saved.map_err(|unsaved| unsaved.message("Approved"))?;
        log::info!(
            "secret_folder: followed worktree folder={} of={} id={id}",
            folder.display(),
            approved.display()
        );
        Ok(())
    }

    /// File (or reuse) the one ask for `folder` and `id`.
    pub(crate) fn ask_secret_folder(
        &self,
        folder: &Path,
        id: &str,
        disclosure: &str,
    ) -> FolderAsk {
        let input = input(id);
        match self.admit_disclosed(request(folder, &input), disclosure) {
            Admission::Proceed { .. } => FolderAsk::Approved,
            Admission::Denied { .. } => FolderAsk::Denied,
            Admission::Required { pending_request_id } => FolderAsk::Waiting(pending_request_id),
        }
    }

    /// Whether the folder's ask is waiting in Needs you.
    pub(crate) fn secret_folder_waiting(&self, folder: &Path, id: &str) -> bool {
        self.folder_binding(folder, id)
            .is_ok_and(|binding| self.is_waiting(&binding))
    }

    /// Whether the person denied this folder since the host started. Work that
    /// only wants the secrets in passing does not ask again this session.
    pub(crate) fn secret_folder_refused(&self, folder: &Path, id: &str) -> bool {
        self.refused_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(folder.to_path_buf(), id.to_string()))
    }

    /// Approve the folder making the first save under `id`. Refused once any
    /// folder holds the id.
    pub(crate) fn approve_first_save(&self, folder: &Path, id: &str) -> Result<(), String> {
        let row = self.folder_row(folder, id)?;
        let store = self.store();
        if store.records().iter().any(|row| names_folder_rule(row, id)) {
            return Err("This workspace id already belongs to a folder.".into());
        }
        let ((), saved) = self.commit_held(store, "secret_first_save", Persist::Always, |rows| {
            insert_row(rows, row);
        });
        saved.map_err(|unsaved| unsaved.message("Approved"))?;
        log::info!(
            "secret_folder: first save approved folder={} id={id}",
            folder.display()
        );
        Ok(())
    }

    /// Approve the folders that resolve their secrets today, once, at the
    /// first start of a host that keeps this list. The audit chain is the
    /// stamp: it must verify, hold history, and hold no row written by such a
    /// host. A reset or unreadable store therefore never seeds.
    pub(crate) fn seed_secret_folders(&self, folders: &[(PathBuf, String)]) -> usize {
        if !self.seed_folders_due.swap(false, Ordering::SeqCst) {
            log::info!("secret_folder: seed not due");
            return 0;
        }
        // The stamp first: a host that dies before the rows are saved asks.
        if let Err(error) = self.audit(&AuditFact {
            kind: "secret_folder_seed".into(),
            actor: RecordOwner::Host("host".into()),
            call_id: String::new(),
            grant_id: String::new(),
            resource_id: String::new(),
            args_fingerprint: String::new(),
            operation_id: String::new(),
            decision: format!("count={}", folders.len()),
            revision_before: String::new(),
            revision_after: String::new(),
        }) {
            log::error!("secret_folder: seed was not stamped, nothing seeded: {error}");
            return 0;
        }
        let rows: Result<Vec<_>, String> = folders
            .iter()
            .map(|(folder, id)| self.folder_row(folder, id))
            .collect();
        let saved = rows.and_then(|added| {
            let ((), saved) = self.commit_grants("secret_folder_seed", Persist::Always, |rows| {
                for row in added {
                    insert_row(rows, row);
                }
            });
            saved.map_err(|unsaved| unsaved.message("Approved"))
        });
        match saved {
            Ok(()) => {
                log::info!("secret_folder: seeded count={}", folders.len());
                folders.len()
            }
            Err(error) => {
                log::error!("secret_folder: seed was not saved, nothing approved: {error}");
                0
            }
        }
    }

    fn folder_row(&self, folder: &Path, id: &str) -> Result<GrantRecord, String> {
        let mut binding = self.folder_binding(folder, id)?;
        binding.session_id = None;
        Ok(GrantRecord::from_binding(
            &binding,
            Decision::Allow,
            GrantDuration::Path,
            GrantSource::Workspace,
            &format!("grant_{}", uuid::Uuid::new_v4()),
        ))
    }

    /// Approve `folder` for `id` as a click on its ask does.
    #[cfg(test)]
    pub(crate) fn allow_secret_folder_for_test(&self, folder: &Path, id: &str) {
        let folder = crate::platform::path::canonical_or_self(folder);
        if let FolderAsk::Waiting(pending) = self.ask_secret_folder(&folder, id, "test") {
            self.approve_pending(&pending, super::gate::ApprovalChoice::Always)
                .expect("allow recorded");
        }
        assert_eq!(self.secret_folder_decision(&folder, id), Decision::Allow);
    }
}

#[cfg(test)]
#[path = "secret_folder_tests.rs"]
mod tests;
