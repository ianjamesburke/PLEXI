//! Git worktree isolation for panes (`plexi pane new --worktree <branch>`).
//!
//! Creates a worktree through `wtp` (repo policy forbids raw `git worktree`)
//! and reclaims it on pane close when nothing changed (clean working tree and
//! HEAD still at the base commit). When the worktree is dirty or has moved
//! ahead/away from its base commit, close retains the worktree and reports the
//! retained path.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use plexi_distribution::bounded::{self, Helper, RunError};
use serde::{Deserialize, Serialize};

/// How long one `wtp` call gets. `wtp add` checks out a whole tree and runs
/// the repo's post-create hooks; pane creation waits on it.
const WTP_LIMIT: Duration = Duration::from_secs(60);
/// How long one git query (`show-ref`, `rev-parse`, `update-index`,
/// `status`) gets.
const GIT_LIMIT: Duration = Duration::from_secs(15);

/// Host-tracked metadata for a worktree created via `plexi pane new --worktree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedWorktree {
    /// Branch name passed to `--worktree <branch>`.
    pub branch: String,
    /// Worktree directory created by `wtp add`.
    pub path: PathBuf,
    /// Primary repository checkout path (`wtp cd`), used as cwd when running
    /// `wtp remove` so removal succeeds even after the pane's own directory is
    /// being torn down.
    pub repo_root: PathBuf,
    /// Commit SHA (`git rev-parse HEAD`) of the worktree immediately after creation.
    pub base_head: String,
    /// True when `wtp add -b <branch>` created a fresh local branch (so clean
    /// reclamation should also pass `--with-branch`); false when the branch
    /// already existed before the pane was spawned.
    pub created_branch: bool,
}

/// Outcome of closing a pane that owned a [`ManagedWorktree`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCloseReport {
    /// `"reclaimed"` when the worktree was clean and unmoved and `wtp remove`
    /// succeeded; `"retained"` when the worktree was kept on disk.
    pub action: String,
    pub branch: String,
    pub path: PathBuf,
    /// Human-readable reason when retained (`"dirty"`, `"ahead"`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Which `wtp` command runner to use.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WtpBackend {
    /// Default runtime behavior: invokes `"wtp"` in production; in `#[cfg(test)]`
    /// uses `"wtp"` when installed on `PATH`, otherwise falls back to the
    /// self-contained test shim.
    Default,
    #[cfg(test)]
    /// Explicitly force the self-contained test shim even on machines where
    /// `wtp` is installed, so unit tests always cover the shim path.
    TestShim,
    #[cfg(test)]
    /// A test's fake `wtp` at this path.
    Program(PathBuf),
}

/// The helpers worktree code runs, and their limits. Production uses
/// `Tools::system`; tests swap in the wtp shim, a fake git or short limits.
struct Tools {
    wtp: WtpBackend,
    git: OsString,
    wtp_limit: Duration,
    git_limit: Duration,
}

impl Tools {
    fn system() -> Self {
        Self {
            wtp: WtpBackend::Default,
            git: "git".into(),
            wtp_limit: WTP_LIMIT,
            git_limit: GIT_LIMIT,
        }
    }

    fn wtp(&self) -> Helper {
        #[cfg(not(test))]
        {
            let _ = self.wtp;
            crate::host::env::helper("wtp")
        }
        #[cfg(test)]
        {
            match &self.wtp {
                WtpBackend::Default if system_wtp_available() => Helper::new("wtp"),
                WtpBackend::Default | WtpBackend::TestShim => {
                    let mut helper = Helper::new("python3");
                    helper.arg(test_wtp_shim_script());
                    helper
                }
                WtpBackend::Program(path) => Helper::new(path),
            }
        }
    }

    /// `git -C <dir>`, never prompting.
    fn git(&self, dir: &Path) -> Helper {
        let mut helper = bounded::git(crate::host::env::helper(&self.git));
        helper.arg("-C").arg(dir);
        helper
    }
}

/// A failed helper's detail: its stderr, else its stdout, else the error.
/// Why git would refuse `name` as a branch (`git check-ref-format --branch`),
/// or `None` when it is a valid one.
fn branch_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("it is empty");
    }
    if name.starts_with('-') {
        return Some("it starts with '-'");
    }
    if name == "HEAD" || name == "@" {
        return Some("git reserves that name");
    }
    if let Some(c) = name.chars().find(|c| {
        c.is_ascii_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return Some(match c {
            ' ' => "it contains a space",
            c if c.is_ascii_control() => "it contains a control character",
            _ => "it contains one of ~ ^ : ? * [ \\",
        });
    }
    if name.contains("..") {
        return Some("it contains '..'");
    }
    if name.contains("@{") {
        return Some("it contains '@{'");
    }
    if name.starts_with('/') || name.ends_with('/') || name.contains("//") {
        return Some("it has an empty path component");
    }
    if name.ends_with('.') {
        return Some("it ends with '.'");
    }
    for component in name.split('/') {
        if component.starts_with('.') {
            return Some("a path component starts with '.'");
        }
        if component.ends_with(".lock") {
            return Some("a path component ends with '.lock'");
        }
    }
    None
}

/// The first non-empty line of a tool's failure output: an error reason is
/// one sentence, and the full output goes to the log.
fn first_line(detail: &str) -> &str {
    detail
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

fn detail(exited: &bounded::Exited) -> String {
    let stderr = String::from_utf8_lossy(&exited.output.stderr);
    let stdout = String::from_utf8_lossy(&exited.output.stdout);
    if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else {
        stdout.trim().to_string()
    }
}

#[cfg(test)]
fn system_wtp_available() -> bool {
    use std::sync::OnceLock;
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Helper::new("wtp")
            .arg("--version")
            .run("wtp --version", Duration::from_secs(10))
            .is_ok()
    })
}

#[cfg(test)]
fn test_wtp_shim_script() -> &'static Path {
    use std::sync::OnceLock;
    static SHIM_PATH: OnceLock<PathBuf> = OnceLock::new();
    SHIM_PATH
        .get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("plexi-wtp-shim-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create wtp shim dir");
            let script_path = dir.join("wtp_shim.py");
            std::fs::write(&script_path, TEST_WTP_SHIM_PY).expect("write wtp shim script");
            script_path
        })
        .as_path()
}

#[cfg(test)]
const TEST_WTP_SHIM_PY: &str = r#"import os
import shutil
import subprocess
import sys

def run_git(cwd, args, check=True):
    return subprocess.run(
        ["git", "-C", cwd] + list(args),
        capture_output=True,
        text=True,
        check=check,
    )

def resolve_repo_root(cwd):
    res = run_git(cwd, ["rev-parse", "--show-toplevel"], check=False)
    if res.returncode != 0:
        sys.stderr.write(res.stderr or "not a git repository\n")
        sys.exit(1)
    toplevel = res.stdout.strip()
    marker = os.path.join(toplevel, ".git", "plexi-wtp-root")
    if os.path.isfile(marker):
        with open(marker, "r", encoding="utf-8") as f:
            root = f.read().strip()
            if root:
                return root
    return toplevel

def main():
    argv = sys.argv[1:]
    if not argv:
        sys.stderr.write("usage: wtp <cd|add|remove>\n")
        sys.exit(1)

    sub = argv[0]
    rest = argv[1:]
    cwd = os.getcwd()

    if sub == "cd":
        repo_root = resolve_repo_root(cwd)
        if not rest:
            print(repo_root)
            sys.exit(0)
        branch = rest[-1]
        wt_path = os.path.join(repo_root, "worktrees", branch)
        if os.path.isdir(wt_path):
            print(wt_path)
            sys.exit(0)
        sys.stderr.write(f"worktree not found for branch '{branch}'\n")
        sys.exit(1)

    if sub == "add":
        create_branch = False
        branch = None
        i = 0
        while i < len(rest):
            arg = rest[i]
            if arg in ("--quiet", "-q"):
                i += 1
                continue
            if arg == "-b":
                create_branch = True
                i += 1
                if i >= len(rest):
                    sys.stderr.write("missing branch name after -b\n")
                    sys.exit(1)
                branch = rest[i]
                i += 1
                continue
            if arg.startswith("-"):
                sys.stderr.write(f"unknown flag: {arg}\n")
                sys.exit(1)
            branch = arg
            i += 1

        if not branch:
            sys.stderr.write("missing branch name\n")
            sys.exit(1)

        repo_root = resolve_repo_root(cwd)
        if create_branch:
            br = run_git(repo_root, ["branch", branch, "HEAD"], check=False)
            if br.returncode != 0:
                sys.stderr.write(br.stderr)
                sys.exit(1)
        else:
            verify = run_git(
                repo_root,
                ["show-ref", "--verify", "--quiet", f"refs/heads/{branch}"],
                check=False,
            )
            if verify.returncode != 0:
                sys.stderr.write(f"branch '{branch}' does not exist\n")
                sys.exit(1)

        wt_path = os.path.join(repo_root, "worktrees", branch)
        if os.path.exists(wt_path):
            sys.stderr.write(f"worktree path '{wt_path}' already exists\n")
            sys.exit(1)
        os.makedirs(os.path.dirname(wt_path), exist_ok=True)

        cl = subprocess.run(
            ["git", "clone", "--quiet", "--local", repo_root, wt_path],
            capture_output=True,
            text=True,
        )
        if cl.returncode != 0:
            sys.stderr.write(cl.stderr)
            sys.exit(1)

        for key, fallback in (("user.email", "test@plexiapp.com"), ("user.name", "Plexi Test")):
            cfg = run_git(repo_root, ["config", "--get", key], check=False)
            val = cfg.stdout.strip() if cfg.returncode == 0 and cfg.stdout.strip() else fallback
            run_git(wt_path, ["config", key, val], check=False)

        target_ref = "HEAD" if create_branch else f"refs/remotes/origin/{branch}"
        co = run_git(wt_path, ["checkout", "-q", "-B", branch, target_ref], check=False)
        if co.returncode != 0:
            sys.stderr.write(co.stderr)
            sys.exit(1)

        marker = os.path.join(wt_path, ".git", "plexi-wtp-root")
        with open(marker, "w", encoding="utf-8") as f:
            f.write(repo_root + "\n")

        print(wt_path)
        sys.exit(0)

    if sub in ("remove", "rm"):
        with_branch = False
        branch = None
        for arg in rest:
            if arg == "--with-branch":
                with_branch = True
            elif not arg.startswith("-"):
                branch = arg
        if not branch:
            sys.stderr.write("missing branch name for remove\n")
            sys.exit(1)
        repo_root = resolve_repo_root(cwd)
        wt_path = os.path.join(repo_root, "worktrees", branch)
        if not os.path.exists(wt_path):
            sys.stderr.write(f"worktree '{wt_path}' does not exist\n")
            sys.exit(1)
        # Like real `wtp remove`, leave the now-empty parent folders behind.
        shutil.rmtree(wt_path)
        if with_branch:
            br = run_git(repo_root, ["branch", "-D", branch], check=False)
            if br.returncode != 0:
                sys.stderr.write(br.stderr)
                sys.exit(1)
        sys.exit(0)

    sys.stderr.write(f"unsupported subcommand: {sub}\n")
    sys.exit(1)

if __name__ == "__main__":
    main()
"#;

/// Provision a git worktree for `branch` via `wtp`, anchored at `anchor_dir`.
///
/// Validates `branch`, resolves the main worktree root via `wtp cd`, checks
/// whether `refs/heads/<branch>` already exists, invokes `wtp add` (`-b` when
/// new), and records the initial `HEAD` commit so close-time reclamation can
/// tell whether any commits were made.
pub fn create_worktree(anchor_dir: &Path, branch: &str) -> Result<ManagedWorktree, String> {
    create_worktree_with(anchor_dir, branch, &Tools::system())
}

fn create_worktree_with(
    anchor_dir: &Path,
    branch: &str,
    tools: &Tools,
) -> Result<ManagedWorktree, String> {
    let branch = branch.trim();
    if let Some(why) = branch_name_problem(branch) {
        log::info!("pane_worktree: refused branch name {branch:?}: {why}");
        return Err(format!("'{branch}' is not a valid branch name: {why}."));
    }

    if !anchor_dir.exists() {
        return Err(format!(
            "cannot create worktree: base directory '{}' does not exist",
            anchor_dir.display()
        ));
    }

    // Resolve the main worktree root through `wtp cd` (with no args, `wtp cd`
    // prints the main worktree path). This also verifies `wtp` is installed and
    // `anchor_dir` is inside a git repository.
    let wtp_cd_out = tools
        .wtp()
        .arg("cd")
        .current_dir(anchor_dir)
        .run_any_exit("wtp cd", tools.wtp_limit)
        .map_err(|e| format!("failed to run `wtp cd` in '{}': {e}", anchor_dir.display()))?;
    if !wtp_cd_out.status.success() {
        let detail = detail(&wtp_cd_out);
        log::warn!(
            "pane_worktree: `wtp cd` failed in {}: {detail}",
            anchor_dir.display()
        );
        let detail = first_line(&detail);
        return Err(if detail.is_empty() {
            format!(
                "`wtp cd` failed in '{}' (not a git repository?)",
                anchor_dir.display()
            )
        } else {
            format!("`wtp cd` failed in '{}': {detail}", anchor_dir.display())
        });
    }
    let repo_root_str = String::from_utf8_lossy(&wtp_cd_out.output.stdout)
        .lines()
        .last()
        .unwrap_or("")
        .trim()
        .to_string();
    let repo_root = if repo_root_str.is_empty() {
        anchor_dir.to_path_buf()
    } else {
        PathBuf::from(repo_root_str)
    };

    // Check whether the local branch already exists so we know whether to pass
    // `-b` to `wtp add` and whether clean reclamation should delete the branch.
    // Exit 1 means no such branch; a git that could not answer fails the
    // create, since guessing "absent" would create the branch anew.
    let branch_exists = tools
        .git(&repo_root)
        .args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .run_any_exit("git show-ref", tools.git_limit)
        .map_err(|e| format!("could not check whether branch '{branch}' exists: {e}"))?
        .status
        .success();

    let mut add_cmd = tools.wtp();
    add_cmd.arg("add");
    if !branch_exists {
        add_cmd.arg("-b").arg(branch);
    } else {
        add_cmd.arg(branch);
    }
    add_cmd.arg("--quiet").current_dir(anchor_dir);

    log::info!(
        "pane_worktree: creating worktree branch={branch:?} created_branch={} anchor={} repo_root={}",
        !branch_exists,
        anchor_dir.display(),
        repo_root.display()
    );

    let add_out = add_cmd
        .run_any_exit("wtp add", tools.wtp_limit)
        .map_err(|e| format!("failed to run `wtp add` for branch '{branch}': {e}"))?;
    if !add_out.status.success() {
        let detail = detail(&add_out);
        log::warn!("pane_worktree: `wtp add` failed for branch={branch:?}: {detail}");
        return Err(format!(
            "`wtp add` failed for branch '{branch}': {}",
            first_line(&detail)
        ));
    }

    // Resolve the created path via `wtp cd <branch>`, falling back to the last
    // non-empty stdout line of `wtp add --quiet` only when wtp answered no.
    let resolved = resolve_worktree_path(&repo_root, branch, tools)
        .map_err(|e| format!("`wtp add` ran for '{branch}', but resolving its path failed: {e}"))?;
    let worktree_path = resolved.or_else(|| {
        String::from_utf8_lossy(&add_out.output.stdout)
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(PathBuf::from)
    });

    let Some(path) = worktree_path.filter(|p| p.is_dir()) else {
        return Err(format!(
            "`wtp add` succeeded for '{branch}', but worktree path could not be resolved"
        ));
    };

    let base_head = git_head_sha(&path, tools).map_err(|e| {
        format!(
            "worktree created at '{}', but `git rev-parse HEAD` failed: {e}",
            path.display()
        )
    })?;

    log::info!(
        "pane_worktree: created branch={branch:?} path={} base_head={base_head} created_branch={}",
        path.display(),
        !branch_exists
    );

    Ok(ManagedWorktree {
        branch: branch.to_string(),
        path,
        repo_root,
        base_head,
        created_branch: !branch_exists,
    })
}

/// Inspect `wt` on pane close: reclaim via `wtp remove` when clean and unmoved,
/// or retain on disk and report why when dirty or ahead/moved.
pub fn reclaim_or_retain_worktree(wt: &ManagedWorktree) -> WorktreeCloseReport {
    reclaim_or_retain_worktree_with(wt, &Tools::system())
}

fn reclaim_or_retain_worktree_with(wt: &ManagedWorktree, tools: &Tools) -> WorktreeCloseReport {
    if !wt.path.exists() {
        log::info!(
            "pane_worktree: close branch={:?} path={} already absent; treating as reclaimed",
            wt.branch,
            wt.path.display()
        );
        return WorktreeCloseReport {
            action: "reclaimed".to_string(),
            branch: wt.branch.clone(),
            path: wt.path.clone(),
            reason: None,
        };
    }

    let mut retain_reasons: Vec<&'static str> = Vec::new();

    match is_worktree_dirty(&wt.path, tools) {
        Ok(true) => retain_reasons.push("dirty"),
        Ok(false) => {}
        Err(err) => {
            log::warn!(
                "pane_worktree: could not check git status in {}: {err}; retaining",
                wt.path.display()
            );
            retain_reasons.push("status_unknown");
        }
    }

    match git_head_sha(&wt.path, tools) {
        Ok(current_head) => {
            if current_head != wt.base_head {
                retain_reasons.push("ahead");
            }
        }
        Err(err) => {
            log::warn!(
                "pane_worktree: could not read HEAD in {}: {err}; retaining",
                wt.path.display()
            );
            retain_reasons.push("head_unknown");
        }
    }

    if !retain_reasons.is_empty() {
        let reason = retain_reasons.join(",");
        log::info!(
            "pane_worktree: retaining worktree branch={:?} path={} reason={reason}",
            wt.branch,
            wt.path.display()
        );
        return WorktreeCloseReport {
            action: "retained".to_string(),
            branch: wt.branch.clone(),
            path: wt.path.clone(),
            reason: Some(reason),
        };
    }

    // Clean and unmoved: reclaim via `wtp remove`. Run from `repo_root` so
    // `wtp` never complains about running inside the worktree being removed.
    let mut rm_cmd = tools.wtp();
    rm_cmd.arg("remove");
    if wt.created_branch {
        rm_cmd.arg("--with-branch");
    }
    rm_cmd.arg(&wt.branch);
    if wt.repo_root.is_dir() {
        rm_cmd.current_dir(&wt.repo_root);
    }

    match rm_cmd.run_any_exit("wtp remove", tools.wtp_limit) {
        Ok(out) if out.status.success() => {
            log::info!(
                "pane_worktree: reclaimed clean worktree branch={:?} path={} with_branch={}",
                wt.branch,
                wt.path.display(),
                wt.created_branch
            );
            remove_empty_parents(&wt.path);
            WorktreeCloseReport {
                action: "reclaimed".to_string(),
                branch: wt.branch.clone(),
                path: wt.path.clone(),
                reason: None,
            }
        }
        Ok(out) => {
            log::warn!(
                "pane_worktree: `wtp remove` failed for branch={:?} path={}: {}; retaining",
                wt.branch,
                wt.path.display(),
                detail(&out)
            );
            WorktreeCloseReport {
                action: "retained".to_string(),
                branch: wt.branch.clone(),
                path: wt.path.clone(),
                reason: Some("remove_failed".to_string()),
            }
        }
        Err(err) => {
            log::warn!(
                "pane_worktree: failed to execute `wtp remove` for branch={:?} path={}: {err}; retaining",
                wt.branch,
                wt.path.display()
            );
            WorktreeCloseReport {
                action: "retained".to_string(),
                branch: wt.branch.clone(),
                path: wt.path.clone(),
                reason: Some("remove_failed".to_string()),
            }
        }
    }
}

/// Remove the empty folders `wtp remove` leaves between a reclaimed worktree
/// and the `worktrees/` folder holding it (`worktrees/feature/` after
/// `feature/x`). Never removes `worktrees/` itself, a non-empty folder, or
/// anything outside a `worktrees/` ancestor.
fn remove_empty_parents(removed: &Path) {
    if !removed
        .ancestors()
        .any(|a| a.file_name().is_some_and(|n| n == "worktrees"))
    {
        return;
    }
    let mut dir = removed.parent();
    while let Some(d) = dir {
        if d.file_name().is_some_and(|n| n == "worktrees") {
            return;
        }
        // `remove_dir` refuses a non-empty folder, which ends the walk.
        match std::fs::remove_dir(d) {
            Ok(()) => log::info!("pane_worktree: removed empty parent {}", d.display()),
            Err(err) => {
                if err.kind() != std::io::ErrorKind::NotFound {
                    log::debug!("pane_worktree: kept parent {}: {err}", d.display());
                }
                return;
            }
        }
        dir = d.parent();
    }
}

/// The path `wtp cd <branch>` reports. `Ok(None)` only when wtp answered
/// and said no (or printed nothing); a wtp that could not answer is an error,
/// never a reason to trust another source.
fn resolve_worktree_path(
    repo_root: &Path,
    branch: &str,
    tools: &Tools,
) -> Result<Option<PathBuf>, RunError> {
    let out = match tools
        .wtp()
        .args(["cd", branch])
        .current_dir(repo_root)
        .run("wtp cd <branch>", tools.wtp_limit)
    {
        Ok(out) => out,
        Err(e) if e.is_tool_failure() => {
            log::warn!("pane_worktree: wtp could not resolve worktree for {branch:?}: {e}");
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from))
}

fn git_head_sha(worktree_path: &Path, tools: &Tools) -> Result<String, RunError> {
    let out = tools
        .git(worktree_path)
        .args(["rev-parse", "HEAD"])
        .run("git rev-parse HEAD", tools.git_limit)?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        return Err(RunError::Io {
            what: "git rev-parse HEAD".to_string(),
            action: "read HEAD",
            source: std::io::Error::other("git printed no commit"),
        });
    }
    Ok(sha)
}

/// Whether the worktree has changes. The index refresh only updates cached
/// stat data, so git refusing it is ignored; a refresh that hung or could
/// not be stopped leaves the answer unknown.
fn is_worktree_dirty(worktree_path: &Path, tools: &Tools) -> Result<bool, String> {
    let refreshed = tools
        .git(worktree_path)
        .args(["update-index", "-q", "--refresh"])
        .run("git update-index --refresh", tools.git_limit);
    if let Err(error) = refreshed {
        if !error.is_tool_failure() {
            return Err(error.to_string());
        }
    }
    let out = tools
        .git(worktree_path)
        .args(["status", "--porcelain"])
        .run("git status --porcelain", tools.git_limit)
        .map_err(|e| e.to_string())?;
    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stint 1957: the branch-name check agrees with
    /// `git check-ref-format --branch` on every name in the table, and a
    /// refusal is one sentence that names the bad name.
    #[test]
    fn branch_name_check_agrees_with_git() {
        let names = [
            "feature/x",
            "pee poo",
            "a..b",
            "foo.lock",
            "foo.lockx",
            "-x",
            "",
            "a/.b",
            ".a",
            "a/",
            "/a",
            "a//b",
            "a.",
            "a@{b",
            "a@b",
            "a~b",
            "a^b",
            "a:b",
            "a?b",
            "a*b",
            "a[b",
            "a\\b",
            "a\tb",
            "HEAD",
            "a.lock/b",
            "a/b.lock",
            "x-",
            "a/./b",
            "caf\u{e9}",
        ];
        for name in names {
            let git = std::process::Command::new("git")
                .args(["check-ref-format", "--branch", name])
                .output()
                .expect("git runs")
                .status
                .success();
            assert_eq!(
                branch_name_problem(name).is_none(),
                git,
                "{name:?}: ours {:?}, git accepts={git}",
                branch_name_problem(name)
            );
        }
        let error = create_worktree_with(Path::new("/nonexistent"), "pee poo", &Tools::system())
            .expect_err("refused");
        assert_eq!(
            error,
            "'pee poo' is not a valid branch name: it contains a space."
        );
    }

    #[test]
    fn a_tool_failure_reason_is_its_first_line() {
        assert_eq!(
            first_line("\n  fatal: bad name\nhint: try again\n"),
            "fatal: bad name"
        );
        assert_eq!(first_line(""), "");
    }
    use std::process::Command;

    impl Tools {
        fn shim() -> Self {
            Self {
                wtp: WtpBackend::TestShim,
                ..Self::system()
            }
        }
    }

    /// Stint 1626 (Codex round 1): a `wtp cd <branch>` that times out after
    /// `wtp add` fails the create; the path printed by `wtp add` is trusted
    /// only when wtp answered no.
    #[cfg(unix)]
    #[test]
    fn a_hung_wtp_cd_after_add_fails_create_worktree() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, repo) = init_temp_git_repo();
        let fake = tmp.path().join("wtp");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nif [ \"$1\" = cd ] && [ -n \"$2\" ]; then sleep 10; fi\nexec python3 '{}' \"$@\"\n",
                test_wtp_shim_script().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            wtp: WtpBackend::Program(fake),
            wtp_limit: Duration::from_secs(3),
            ..Tools::system()
        };
        let started = std::time::Instant::now();
        let result = create_worktree_with(&repo, "feature/hung-cd", &tools);
        let elapsed = started.elapsed();
        let error = result.expect_err("an unresolved path must fail the create");
        assert!(error.contains("resolving its path failed"), "{error}");
        assert!(error.contains("did not finish"), "{error}");
        assert!(elapsed < Duration::from_secs(9), "held for {elapsed:?}");
    }

    /// When `wtp cd <branch>` answers no, the path `wtp add` printed is used.
    #[cfg(unix)]
    #[test]
    fn a_refused_wtp_cd_falls_back_to_the_add_output() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, repo) = init_temp_git_repo();
        let fake = tmp.path().join("wtp");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nif [ \"$1\" = cd ] && [ -n \"$2\" ]; then exit 1; fi\nexec python3 '{}' \"$@\"\n",
                test_wtp_shim_script().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            wtp: WtpBackend::Program(fake),
            ..Tools::system()
        };
        let wt = create_worktree_with(&repo, "feature/refused-cd", &tools).unwrap();
        assert!(wt.path.is_dir());
    }

    /// Stint 1626: a git that hangs under `create_worktree` is stopped at its
    /// limit and the create fails, rather than holding pane creation (and
    /// the host loop) until git returns.
    #[cfg(unix)]
    #[test]
    fn a_hung_git_fails_create_worktree_at_its_limit() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, repo) = init_temp_git_repo();
        let fake = tmp.path().join("git");
        std::fs::write(&fake, "#!/bin/sh\nsleep 10\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            git: fake.into(),
            git_limit: Duration::from_millis(300),
            ..Tools::shim()
        };
        let started = std::time::Instant::now();
        let result = create_worktree_with(&repo, "feature/hung-git", &tools);
        let elapsed = started.elapsed();
        let error = result.expect_err("a hung git must fail the create");
        assert!(error.contains("did not finish"), "{error}");
        assert!(elapsed < Duration::from_secs(8), "held for {elapsed:?}");
        assert!(
            !repo.join("worktrees/feature/hung-git").exists(),
            "no worktree is created after git could not answer"
        );
    }

    fn init_temp_git_repo() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");

        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.email", "test@plexiapp.com"]);
        run(&["config", "user.name", "Plexi Test"]);
        std::fs::write(repo.join("README.md"), "hello\n").expect("write readme");
        run(&["add", "README.md"]);
        run(&["commit", "-m", "initial"]);

        (tmp, repo)
    }

    #[test]
    fn clean_unmoved_worktree_is_reclaimed_on_close() {
        let (_tmp, repo) = init_temp_git_repo();
        let wt = create_worktree(&repo, "feature/clean-test").expect("create worktree");
        assert!(wt.path.is_dir(), "worktree directory must exist");
        assert!(wt.created_branch);

        let report = reclaim_or_retain_worktree(&wt);
        assert_eq!(report.action, "reclaimed");
        assert_eq!(report.branch, "feature/clean-test");
        assert_eq!(report.path, wt.path);
        assert!(report.reason.is_none());
        assert!(
            !wt.path.exists(),
            "reclaimed worktree directory must be removed"
        );

        let branch_check = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/feature/clean-test",
            ])
            .status()
            .expect("check branch");
        assert!(
            !branch_check.success(),
            "freshly created branch must also be removed when worktree is reclaimed"
        );
    }

    #[test]
    fn dirty_worktree_is_retained_and_reports_path() {
        let (_tmp, repo) = init_temp_git_repo();
        let wt = create_worktree(&repo, "feature/dirty-test").expect("create worktree");
        std::fs::write(wt.path.join("untracked.txt"), "work in progress\n")
            .expect("write untracked file");

        let report = reclaim_or_retain_worktree(&wt);
        assert_eq!(report.action, "retained");
        assert_eq!(report.branch, "feature/dirty-test");
        assert_eq!(report.path, wt.path);
        assert_eq!(report.reason.as_deref(), Some("dirty"));
        assert!(
            wt.path.is_dir(),
            "dirty worktree must remain on disk at reported path"
        );
    }

    #[test]
    fn ahead_worktree_is_retained_and_reports_path() {
        let (_tmp, repo) = init_temp_git_repo();
        let wt = create_worktree(&repo, "feature/ahead-test").expect("create worktree");

        let status = Command::new("git")
            .arg("-C")
            .arg(&wt.path)
            .args(["commit", "--allow-empty", "-m", "new work"])
            .status()
            .expect("commit in worktree");
        assert!(status.success());

        let report = reclaim_or_retain_worktree(&wt);
        assert_eq!(report.action, "retained");
        assert_eq!(report.branch, "feature/ahead-test");
        assert_eq!(report.path, wt.path);
        assert_eq!(report.reason.as_deref(), Some("ahead"));
        assert!(
            wt.path.is_dir(),
            "worktree with new commits must remain on disk at reported path"
        );
    }

    #[test]
    fn reclaiming_a_nested_branch_removes_its_empty_parent_folders() {
        let (_tmp, repo) = init_temp_git_repo();
        let tools = Tools::shim();
        let wt = create_worktree_with(&repo, "feature/deep/x", &tools).expect("create");
        let report = reclaim_or_retain_worktree_with(&wt, &tools);
        assert_eq!(report.action, "reclaimed");
        let root = repo.join("worktrees");
        assert!(!root.join("feature").exists(), "empty parents must go");
        assert!(root.is_dir(), "worktrees/ itself must stay");
    }

    #[test]
    fn reclaiming_keeps_a_parent_folder_that_still_has_content() {
        let (_tmp, repo) = init_temp_git_repo();
        let tools = Tools::shim();
        let wt = create_worktree_with(&repo, "feature/x", &tools).expect("create");
        let sibling = repo.join("worktrees/feature/sibling");
        std::fs::create_dir_all(&sibling).unwrap();
        reclaim_or_retain_worktree_with(&wt, &tools);
        assert!(sibling.is_dir(), "a non-empty parent must stay");
    }

    #[test]
    fn empty_parent_removal_never_leaves_worktrees_or_its_surroundings() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("plain/a/b");
        std::fs::create_dir_all(&outside).unwrap();
        remove_empty_parents(&outside.join("gone"));
        assert!(outside.is_dir(), "no worktrees/ ancestor: touch nothing");
    }

    #[test]
    fn rejects_empty_or_flag_like_branch_names() {
        let (_tmp, repo) = init_temp_git_repo();
        assert!(create_worktree(&repo, "").is_err());
        assert!(create_worktree(&repo, "   ").is_err());
        assert!(create_worktree(&repo, "--help").is_err());
    }

    #[test]
    fn shim_fallback_exercises_create_reclaim_and_retain_without_system_wtp() {
        let (_tmp, repo) = init_temp_git_repo();

        // 1. Clean + unmoved -> reclaimed and branch removed.
        let clean_wt = create_worktree_with(&repo, "feature/shim-clean", &Tools::shim())
            .expect("create clean worktree via shim");
        assert!(clean_wt.path.is_dir());
        assert!(clean_wt.created_branch);
        let clean_report = reclaim_or_retain_worktree_with(&clean_wt, &Tools::shim());
        assert_eq!(clean_report.action, "reclaimed");
        assert!(clean_report.reason.is_none());
        assert!(!clean_wt.path.exists());

        // 2. Dirty -> retained with path and reason="dirty".
        let dirty_wt = create_worktree_with(&repo, "feature/shim-dirty", &Tools::shim())
            .expect("create dirty worktree via shim");
        std::fs::write(dirty_wt.path.join("wip.txt"), "dirty\n").expect("write dirty file");
        let dirty_report = reclaim_or_retain_worktree_with(&dirty_wt, &Tools::shim());
        assert_eq!(dirty_report.action, "retained");
        assert_eq!(dirty_report.reason.as_deref(), Some("dirty"));
        assert_eq!(dirty_report.path, dirty_wt.path);
        assert!(dirty_wt.path.is_dir());

        // 3. Ahead -> retained with path and reason="ahead".
        let ahead_wt = create_worktree_with(&repo, "feature/shim-ahead", &Tools::shim())
            .expect("create ahead worktree via shim");
        let status = Command::new("git")
            .arg("-C")
            .arg(&ahead_wt.path)
            .args(["commit", "--allow-empty", "-m", "shim commit"])
            .status()
            .expect("commit in shim worktree");
        assert!(status.success());
        let ahead_report = reclaim_or_retain_worktree_with(&ahead_wt, &Tools::shim());
        assert_eq!(ahead_report.action, "retained");
        assert_eq!(ahead_report.reason.as_deref(), Some("ahead"));
        assert_eq!(ahead_report.path, ahead_wt.path);
        assert!(ahead_wt.path.is_dir());
    }
}
