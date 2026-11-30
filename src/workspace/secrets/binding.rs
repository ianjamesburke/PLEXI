//! Which workspace a folder may resolve secrets as (stint 1878).
//!
//! `workspace.toml`'s id is a storage label: it can be copied, edited or
//! published. The authority is the host's approved-folder list
//! (`broker::secret_folder`), matched by the folder's real path.
//! [`bind_workspace`] is the one place the two meet, and the only way to get
//! the [`BoundWorkspace`] that [`super::keychain_workspace_name`] needs.

use std::path::{Path, PathBuf};

use super::resolver::WorkspaceSecrets;
use super::store::NonDestructiveStore;
use crate::broker::gate::PermissionMonitor;
use crate::broker::secret_folder::FolderAsk;
use crate::broker::Decision;

/// A workspace id the folder it was read from may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundWorkspace {
    id: String,
    root: PathBuf,
}

impl BoundWorkspace {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether the folder is still approved.
    pub(crate) fn is_current(&self, monitor: &PermissionMonitor) -> bool {
        monitor.secret_folder_decision(&self.root, &self.id) == Decision::Allow
    }

    #[cfg(test)]
    pub(crate) fn for_test(id: &str, root: &Path) -> Self {
        Self {
            id: id.to_string(),
            root: root.to_path_buf(),
        }
    }
}

/// A folder that is not approved and has something to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldFolder {
    id: String,
    folder: PathBuf,
    /// Folders approved for the same id.
    others: Vec<PathBuf>,
    /// Values saved under the id, or `None` when the store could not say.
    saved: Option<usize>,
    /// Names the folder's own files ask for, or `None` when unreadable.
    wanted: Option<usize>,
}

#[derive(Debug)]
pub enum FolderAccess {
    Bound(BoundWorkspace),
    /// Not approved, and there is nothing to use: no value is saved under the
    /// id and the folder's files ask for none.
    Empty {
        /// No folder holds the id, so the first save approves this one.
        new_id: bool,
    },
    Held(HeldFolder),
}

/// Decide whether `root` may resolve the secrets saved under `id`. `uses` is
/// how many names the caller takes from the folder's files beyond its terminal
/// injection list. Reads account names only, and only for a folder that is not
/// approved. Files no ask.
pub fn bind_workspace(
    monitor: &PermissionMonitor,
    store: &dyn NonDestructiveStore,
    id: &str,
    root: &Path,
    uses: usize,
) -> Result<FolderAccess, String> {
    if super::workspace_id_is_reserved(id) {
        log::info!("workspace_secrets: refused reserved namespace workspace_id={id}");
        return Err(super::reserved_secret_error(id));
    }
    let folder = std::fs::canonicalize(root)
        .map_err(|error| format!("workspace folder {}: {error}", root.display()))?;
    if monitor.secret_folder_decision(&folder, id) == Decision::Allow {
        return Ok(FolderAccess::Bound(BoundWorkspace {
            id: id.to_string(),
            root: folder,
        }));
    }
    let wanted = match WorkspaceSecrets::load(&folder) {
        Ok(router) => Some(uses + router.map_or(0, |router| router.terminal.env.inject.len())),
        // A parse diagnostic quotes the file, so only the count is dropped.
        Err(_) => None,
    };
    // Not `list_with_prefix`: on macOS that reads an unsealed index file.
    let prefix = super::workspace_account(id, "");
    let saved = match store.scan_accounts() {
        Ok(accounts) => Some(accounts.iter().filter(|a| a.starts_with(&prefix)).count()),
        Err(error) => {
            log::warn!("secret_folder: account scan failed, folder held: {error}");
            None
        }
    };
    let others = monitor.secret_folders(id);
    if saved == Some(0) && wanted == Some(0) {
        return Ok(FolderAccess::Empty {
            new_id: others.is_empty(),
        });
    }
    let held = HeldFolder {
        id: id.to_string(),
        folder,
        others,
        saved,
        wanted,
    };
    log::info!(
        "secret_folder: held id={} other_folders={} saved={:?} wanted={:?}",
        held.id,
        held.others.len(),
        held.saved,
        held.wanted
    );
    Ok(FolderAccess::Held(held))
}

impl HeldFolder {
    /// A folder whose id another folder holds, with nothing saved yet: the
    /// save itself is what needs the approval.
    pub(crate) fn for_save(monitor: &PermissionMonitor, id: &str, root: &Path) -> Self {
        Self {
            id: id.to_string(),
            folder: crate::platform::path::canonical_or_self(root),
            others: monitor.secret_folders(id),
            saved: Some(0),
            wanted: Some(0),
        }
    }

    /// File the folder's ask, or reuse the one waiting.
    pub(crate) fn ask(&self, monitor: &PermissionMonitor) -> FolderAsk {
        monitor.ask_secret_folder(&self.folder, &self.id, &self.disclosure())
    }

    /// As [`Self::ask`], for work that only wants the secrets in passing: no
    /// second ask after a Deny this session.
    pub(crate) fn ask_in_passing(&self, monitor: &PermissionMonitor) {
        if !monitor.secret_folder_refused(&self.folder, &self.id) {
            self.ask(monitor);
        }
    }

    fn other(&self) -> String {
        let Some(other) = self.others.iter().find(|path| path.exists()) else {
            return match self.others.first() {
                Some(gone) => format!(
                    "It has the same workspace id as {}, which is no longer there.",
                    gone.display()
                ),
                None => "No folder is approved for its workspace id yet.".into(),
            };
        };
        format!("It has the same workspace id as {}.", other.display())
    }

    fn disclosure(&self) -> String {
        let count = |n: Option<usize>| n.map_or("an unknown number of".into(), |n| n.to_string());
        format!(
            "Let {} use saved secrets? {} Saved under that id: {}. Names its own files ask for: {}. \
             Allow only a project you put there yourself. Deny keeps them out of this folder.",
            self.folder.display(),
            self.other(),
            count(self.saved),
            count(self.wanted)
        )
    }

    /// Why nothing was used, and the two ways out.
    pub(crate) fn message(&self) -> String {
        let channel = crate::config::workspace_channel_dir();
        format!(
            "Secrets are held back from {}. {} Allow it in the Plexi window (Needs you), or give \
             this folder its own id: delete {channel}/workspace.toml and run `{} workspace init`.",
            self.folder.display(),
            self.other(),
            crate::cli::setup::cli_name()
        )
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Values held back, when the store could say.
    pub fn saved(&self) -> Option<usize> {
        self.saved
    }
}

/// Approve `root` for its own workspace id in the current test profile, as a
/// click does.
#[cfg(test)]
pub(crate) fn approve_workspace_for_test(root: &Path) -> BoundWorkspace {
    let cfg = super::WorkspaceConfig::load(root)
        .expect("workspace.toml parses")
        .expect("workspace.toml exists");
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir())
        .expect("tests run as the host");
    monitor.allow_secret_folder_for_test(root, &cfg.id);
    BoundWorkspace::for_test(&cfg.id, &crate::platform::path::canonical_or_self(root))
}

/// The account a fixture stores a value under.
#[cfg(test)]
pub(crate) fn workspace_account_for_test(id: &str, name: &str) -> String {
    super::keychain_workspace_name(&BoundWorkspace::for_test(id, Path::new("/")), name)
}
