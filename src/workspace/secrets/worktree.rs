//! Whether a folder is a git worktree of an approved checkout (stint 1887).
//!
//! A folder can write anything into its own `.git` file, so nothing it says is
//! believed alone. The proof is git's own two-way link: the folder's `.git`
//! file names a worktree record inside the approved repository, and that
//! record names the folder back. A record can only be written inside the
//! approved repository. Git itself is then asked for its list, inside the
//! approved folder; it is never started in the folder being proven, whose
//! configuration could run code.
//!
//! Anything unexpected (a link, a relative oddity, a git that fails) is "not
//! proven", and the folder asks. Layout:
//! <https://git-scm.com/docs/gitrepository-layout>.

use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use plexi_distribution::bounded;

/// A terminal may be waiting on this.
const GIT_LIMIT: Duration = Duration::from_secs(3);
/// A git link file holds one path.
const LINK_LIMIT: u64 = 8 * 1024;

/// Whether `folder` is a linked worktree of the checkout at `approved`. Both
/// are real paths. Only a linked worktree follows, never a main checkout.
pub(super) fn is_worktree_of(approved: &Path, folder: &Path) -> bool {
    is_worktree_of_with(OsStr::new("git"), approved, folder)
}

fn is_worktree_of_with(git: &OsStr, approved: &Path, folder: &Path) -> bool {
    // Most folders are not worktrees, and end here.
    if folder == approved || !is_plain(&folder.join(".git"), false) {
        return false;
    }
    let Some(common) = common_dir(approved) else {
        return false;
    };
    if !linked(&common, folder) {
        log::info!(
            "secret_folder: not a proven worktree folder={} approved={}",
            folder.display(),
            approved.display()
        );
        return false;
    }
    listed(git, approved, folder)
}

/// The repository `approved` is the top folder of.
fn common_dir(approved: &Path) -> Option<PathBuf> {
    let dot_git = approved.join(".git");
    if is_plain(&dot_git, true) {
        return real(&dot_git);
    }
    // A linked worktree: `<common>/worktrees/<name>`.
    let record = link(&dot_git, Some("gitdir: "))?;
    let worktrees = record.parent()?;
    let common = worktrees.parent()?.to_path_buf();
    (worktrees.file_name() == Some(OsStr::new("worktrees")) && linked(&common, approved))
        .then_some(common)
}

/// Whether `folder`'s `.git` file and one worktree record in `common` name
/// each other, with no link on either path.
fn linked(common: &Path, folder: &Path) -> bool {
    let dot_git = folder.join(".git");
    let Some(record) = link(&dot_git, Some("gitdir: ")) else {
        return false;
    };
    // Before anything the folder named is opened.
    if record.parent() != Some(common.join("worktrees").as_path()) || !is_plain(&record, true) {
        return false;
    }
    link(&record.join("gitdir"), None).as_deref() == Some(dot_git.as_path())
        && link(&record.join("commondir"), None).as_deref() == Some(common)
}

/// The path a git link file holds, when it is a real path: absolute, or
/// relative to the file's own folder, and reached through no link.
fn link(file: &Path, prefix: Option<&str>) -> Option<PathBuf> {
    let mut bytes = Vec::new();
    std::fs::OpenOptions::new()
        .read(true)
        // O_NONBLOCK: a FIFO must not hang the open before it is refused.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
        .ok()
        .filter(|file| file.metadata().is_ok_and(|meta| meta.is_file()))?
        .take(LINK_LIMIT)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 == LINK_LIMIT {
        return None;
    }
    let text = bytes.strip_prefix(prefix.unwrap_or_default().as_bytes())?;
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    real(&file.parent()?.join(OsStr::from_bytes(text)))
}

/// `path` without its `.` and `..`, when no part of it is a link.
fn real(path: &Path) -> Option<PathBuf> {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                plain.pop();
            }
            std::path::Component::CurDir => {}
            part => plain.push(part),
        }
    }
    (std::fs::canonicalize(&plain).ok()? == plain).then_some(plain)
}

fn is_plain(path: &Path, dir: bool) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(
        |meta| {
            if dir {
                meta.is_dir()
            } else {
                meta.is_file()
            }
        },
    )
}

/// Whether git, run in `approved`, lists both folders as its worktrees.
fn listed(git: &OsStr, approved: &Path, folder: &Path) -> bool {
    let mut helper = bounded::git_at(git);
    // A host started from a git hook or a pane can carry another repository.
    for (name, _) in std::env::vars_os() {
        if name.as_bytes().starts_with(b"GIT_")
            && name != "GIT_TERMINAL_PROMPT"
            && name != "GIT_ASKPASS"
        {
            helper.env_remove(name);
        }
    }
    // Never a repository above the approved folder.
    if let Some(parent) = approved.parent() {
        helper.env("GIT_CEILING_DIRECTORIES", parent);
    }
    let output = helper
        .current_dir(approved)
        .args([
            "-c",
            "core.fsmonitor=false",
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ])
        .run("git worktree list", GIT_LIMIT);
    let output = match output {
        Ok(output) => output.stdout,
        Err(error) => {
            log::warn!(
                "secret_folder: git worktree list in {} failed, worktree not proven: {error}",
                approved.display()
            );
            return false;
        }
    };
    let has = |path: &Path| {
        output
            .split(|byte| *byte == 0)
            .filter_map(|field| field.strip_prefix(b"worktree "))
            .any(|listed| listed == path.as_os_str().as_bytes())
    };
    has(approved) && has(folder)
}

#[cfg(test)]
#[path = "worktree_tests.rs"]
mod tests;
