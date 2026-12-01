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
/// approved. Approves a proven git worktree of an approved checkout. Files no
/// ask.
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
    if monitor.secret_folder_decision(&folder, id) == Decision::Allow
        || follows_worktree(monitor, &folder, id)
    {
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
            new_id: !monitor.secret_folder_id_known(id),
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

/// Approve `folder` when it is a git worktree of a checkout approved for `id`
/// and no person has decided about it. Anything unproven asks instead.
fn follows_worktree(monitor: &PermissionMonitor, folder: &Path, id: &str) -> bool {
    if !monitor.secret_folder_may_follow(folder, id) {
        return false;
    }
    let Some(approved) = monitor
        .secret_folders(id)
        .into_iter()
        .filter(|approved| monitor.secret_folder_decision(approved, id) == Decision::Allow)
        .find(|approved| super::worktree::is_worktree_of(approved, folder))
    else {
        return false;
    };
    match monitor.follow_secret_folder(&approved, folder, id) {
        Ok(()) => true,
        Err(error) => {
            log::warn!(
                "secret_folder: worktree {} not followed: {error}",
                folder.display()
            );
            false
        }
    }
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

    /// An approved folder with the same id that is still there, which makes
    /// this one a copy.
    fn original(&self) -> Option<&PathBuf> {
        self.others.iter().find(|path| path.exists())
    }

    fn other(&self) -> String {
        let Some(other) = self.original() else {
            return match self.others.first() {
                Some(gone) => format!(
                    "It has the same workspace id as {}, which is no longer there.",
                    gone.display()
                ),
                None => "No folder is approved for its workspace id.".into(),
            };
        };
        format!("It has the same workspace id as {}.", other.display())
    }

    fn disclosure(&self) -> String {
        let shared = match self.saved {
            Some(0) => "No secrets are saved under that id.".into(),
            Some(1) => "1 saved secret would be shared with it.".into(),
            Some(n) => format!("{n} saved secrets would be shared with it."),
            None => "Plexi could not count the saved secrets it would share.".into(),
        };
        let wanted = match self.wanted {
            Some(0) => String::new(),
            Some(n) => format!(
                " Its own files ask for {n} secret{} by name, which can include global ones.",
                if n == 1 { "" } else { "s" }
            ),
            None => " Plexi could not read which secrets its own files ask for.".into(),
        };
        format!(
            "{}\n{} {shared}{wanted} Allow only a project you put there yourself, then reopen \
             terminals already open in it.",
            self.folder.display(),
            self.other(),
        )
    }

    /// Why nothing was used, and the ways out that work now.
    pub(crate) fn message(&self, monitor: &PermissionMonitor) -> String {
        let answer = if monitor.secret_folder_waiting(&self.folder, &self.id) {
            "Answer the request in the Plexi window (Needs you)"
        } else {
            "To be asked, open Secrets in that folder in the Plexi window"
        };
        let rest = if self.original().is_some() {
            format!(
                "Or give the folder its own id: run `{} workspace init --new-id` in it.",
                crate::cli::setup::cli_name()
            )
        } else if self.saved == Some(0) {
            "It is waiting for Allow.".into()
        } else {
            // A moved or not yet approved project: a new id would strand its values.
            "Its saved secrets are kept and waiting for Allow. A new workspace id would cut the \
             folder off from them."
                .into()
        };
        format!(
            "Secrets are held back from {}. {} {answer}. {rest}",
            self.folder.display(),
            self.other(),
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

/// Run git in a fixture, with no configuration but the fixture's own.
#[cfg(test)]
pub(crate) fn git_for_test(dir: &Path, args: &[&str]) {
    let output = plexi_distribution::bounded::git()
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .run(
            "fixture git",
            crate::testing::load_aware_timeout(std::time::Duration::from_secs(20)),
        );
    assert!(output.is_ok(), "git {args:?}: {output:?}");
}

/// The account a fixture stores a value under.
#[cfg(test)]
pub(crate) fn workspace_account_for_test(id: &str, name: &str) -> String {
    super::keychain_workspace_name(&BoundWorkspace::for_test(id, Path::new("/")), name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::secrets::{InMemoryKeychain, SecretStore};

    /// Only a copy of a folder that is still there is told how to take its own
    /// id. Anything else could cut itself off from its only saved values.
    #[test]
    fn only_a_copy_is_told_to_take_its_own_id() {
        let parent = tempfile::tempdir().unwrap();
        let (original, folder) = (parent.path().join("original"), parent.path().join("folder"));
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let store = InMemoryKeychain::new();
        store.set("plexi:ws-advice:NAME", "canary").unwrap();
        let texts = |monitor: &PermissionMonitor| {
            let Ok(FolderAccess::Held(held)) =
                bind_workspace(monitor, &store, "ws-advice", &folder, 0)
            else {
                panic!("held");
            };
            let unasked = held.message(monitor);
            held.ask(monitor);
            ([unasked, held.message(monitor)], held.disclosure())
        };
        let keeps_values = |(messages, ask): ([String; 2], String)| {
            for message in messages {
                assert!(message.contains("saved secrets are kept and waiting for Allow"), "{message}");
                assert!(message.contains("A new workspace id would cut"), "{message}");
                for advice in ["delete ", "secrets.toml", "--new-id", "own id"] {
                    assert!(!message.contains(advice), "{advice}: {message}");
                }
            }
            assert!(!ask.contains(".toml"), "{ask}");
        };

        // Closed at the upgrade: no folder is approved for the id.
        let monitor = PermissionMonitor::ephemeral();
        keeps_values(texts(&monitor));

        // A copy: the approved folder is still there.
        monitor.allow_secret_folder_for_test(&original, "ws-advice");
        let (messages, ask) = texts(&monitor);
        for message in messages {
            assert!(message.contains("workspace init --new-id"), "{message}");
            assert!(!message.contains("would cut"), "{message}");
        }
        assert!(!ask.contains(".toml"), "{ask}");

        // Moved or renamed: the approved folder is gone.
        std::fs::remove_dir(&original).unwrap();
        keeps_values(texts(&monitor));
    }

    /// Matching is by the folder's real path: every spelling of an approved
    /// folder is that folder, and a link that now leads elsewhere is not.
    #[test]
    fn a_folder_is_matched_by_its_real_path() {
        let parent = tempfile::tempdir().unwrap();
        let (approved, other) = (parent.path().join("approved"), parent.path().join("other"));
        std::fs::create_dir_all(approved.join("sub")).unwrap();
        std::fs::create_dir(&other).unwrap();
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&approved, &link).unwrap();
        let store = InMemoryKeychain::new();
        store.set("plexi:ws-link:NAME", "canary").unwrap();
        let monitor = PermissionMonitor::ephemeral();
        let access = |path: &Path| bind_workspace(&monitor, &store, "ws-link", path, 0);

        monitor.allow_secret_folder_for_test(&link, "ws-link");
        for spelling in [
            approved.clone(),
            link.clone(),
            approved.join("sub/.."),
            PathBuf::from(format!("{}/", link.display())),
        ] {
            let Ok(FolderAccess::Bound(bound)) = access(&spelling) else {
                panic!("{spelling:?} is the approved folder");
            };
            assert_eq!(bound.root, std::fs::canonicalize(&approved).unwrap());
        }
        for path in [other.clone(), approved.join("sub"), parent.path().into()] {
            assert!(matches!(access(&path), Ok(FolderAccess::Held(_))), "{path:?}");
        }

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert!(matches!(access(&link), Ok(FolderAccess::Held(_))), "retargeted");
        std::fs::remove_file(&link).unwrap();
        assert!(access(&link).is_err(), "gone");
        // The approved folder replaced by a link is the folder it leads to.
        std::fs::remove_dir_all(&approved).unwrap();
        std::os::unix::fs::symlink(&other, &approved).unwrap();
        assert!(matches!(access(&approved), Ok(FolderAccess::Held(_))), "replaced");
    }
}
