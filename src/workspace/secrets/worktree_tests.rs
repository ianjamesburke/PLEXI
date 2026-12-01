use super::*;
use crate::broker::gate::PermissionMonitor;
use crate::broker::Decision;
use crate::workspace::secrets::{
    bind_workspace, git_for_test as git, BoundWorkspace, FolderAccess, InMemoryKeychain,
    NonDestructiveStore, SecretStore,
};

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
    main: PathBuf,
    tree: PathBuf,
}

/// A checkout at `main` with one worktree at `tree`.
fn repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (main, tree) = (root.join("main"), root.join("tree"));
    std::fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "x"]);
    git(&main, &["worktree", "add", "-q", tree.to_str().unwrap()]);
    Repo {
        _dir: dir,
        root,
        main,
        tree,
    }
}

impl Repo {
    fn record(&self) -> PathBuf {
        self.main.join(".git/worktrees/tree")
    }
}

fn hostile(repo: &Repo, name: &str, dot_git: &str) -> PathBuf {
    let folder = repo.root.join(name);
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join(".git"), dot_git).unwrap();
    folder
}

#[test]
fn a_worktree_is_proven_from_the_main_checkout_and_from_a_sibling() {
    let repo = repo();
    let sibling = repo.root.join("sibling");
    git(
        &repo.main,
        &["worktree", "add", "-q", sibling.to_str().unwrap()],
    );
    assert!(is_worktree_of(&repo.main, &repo.tree));
    assert!(is_worktree_of(&repo.tree, &sibling));
    assert!(
        !is_worktree_of(&repo.tree, &repo.main),
        "a main checkout asks"
    );
    assert!(!is_worktree_of(&repo.main, &repo.main));

    let relative = repo.root.join("relative");
    git(
        &repo.main,
        &[
            "worktree",
            "add",
            "-q",
            "--relative-paths",
            relative.to_str().unwrap(),
        ],
    );
    assert!(is_worktree_of(&repo.main, &relative));
}

/// A `.git` file is written by whoever made the folder.
#[test]
fn a_folder_that_only_claims_to_be_a_worktree_is_not() {
    let repo = repo();
    let record = repo.record();
    let claim = format!("gitdir: {}\n", record.display());
    let copy = hostile(&repo, "copy", &claim);
    assert!(
        !is_worktree_of(&repo.main, &copy),
        "the record names another folder"
    );

    // A whole record of its own, naming the approved repository.
    let own = hostile(&repo, "own", "");
    let fake = own.join("worktrees/x");
    std::fs::create_dir_all(&fake).unwrap();
    std::fs::write(own.join(".git"), format!("gitdir: {}\n", fake.display())).unwrap();
    std::fs::write(
        fake.join("gitdir"),
        format!("{}\n", own.join(".git").display()),
    )
    .unwrap();
    std::fs::write(
        fake.join("commondir"),
        format!("{}\n", repo.main.join(".git").display()),
    )
    .unwrap();
    assert!(!is_worktree_of(&repo.main, &own));

    // A path that leaves the repository's records again.
    let escape = hostile(&repo, "escape", "");
    std::fs::write(
        escape.join(".git"),
        format!("gitdir: {}/../../../../own/worktrees/x\n", record.display()),
    )
    .unwrap();
    assert!(!is_worktree_of(&repo.main, &escape));

    let clone = repo.root.join("clone");
    git(
        &repo.root,
        &[
            "clone",
            "-q",
            repo.main.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    assert!(
        !is_worktree_of(&repo.main, &clone),
        "a clone has its own repository"
    );
    let inside = repo.main.join("vendor");
    std::fs::create_dir(&inside).unwrap();
    assert!(
        !is_worktree_of(&repo.main, &inside),
        "a folder inside is not one"
    );
    for odd in [
        "",
        "gitdir: \n",
        "gitdir: /\n",
        "gitdir: .\n",
        &"x".repeat(9000),
    ] {
        std::fs::write(copy.join(".git"), odd).unwrap();
        assert!(
            !is_worktree_of(&repo.main, &copy),
            "{:?}",
            &odd[..odd.len().min(20)]
        );
    }
}

#[test]
fn a_link_anywhere_on_the_way_is_not_proven() {
    use std::os::unix::fs::symlink;
    let repo = repo();
    // The folder's own .git is a link to the real one.
    let linked_file = repo.root.join("linked-file");
    std::fs::create_dir(&linked_file).unwrap();
    symlink(repo.tree.join(".git"), linked_file.join(".git")).unwrap();
    assert!(!is_worktree_of(&repo.main, &linked_file));

    // The record is a link out of the repository.
    let record = repo.record();
    let moved = repo.root.join("moved-record");
    std::fs::rename(&record, &moved).unwrap();
    symlink(&moved, &record).unwrap();
    assert!(!is_worktree_of(&repo.main, &repo.tree));
    std::fs::remove_file(&record).unwrap();
    std::fs::rename(&moved, &record).unwrap();
    assert!(is_worktree_of(&repo.main, &repo.tree), "restored");

    // The approved folder's repository is a link.
    let (dot_git, elsewhere) = (repo.main.join(".git"), repo.root.join("elsewhere"));
    std::fs::rename(&dot_git, &elsewhere).unwrap();
    symlink(&elsewhere, &dot_git).unwrap();
    assert!(!is_worktree_of(&repo.main, &repo.tree));
}

/// Both directions have to agree, so either one alone is not enough.
#[test]
fn each_direction_is_needed() {
    let repo = repo();
    let gitdir = repo.record().join("gitdir");
    let back = std::fs::read(&gitdir).unwrap();
    std::fs::write(
        &gitdir,
        format!("{}/.git\n", repo.root.join("other").display()),
    )
    .unwrap();
    assert!(
        !is_worktree_of(&repo.main, &repo.tree),
        "the record names another"
    );
    std::fs::write(&gitdir, back).unwrap();

    let dot_git = repo.tree.join(".git");
    let forth = std::fs::read(&dot_git).unwrap();
    std::fs::write(&dot_git, "gitdir: /nowhere/worktrees/tree\n").unwrap();
    assert!(
        !is_worktree_of(&repo.main, &repo.tree),
        "the folder names another"
    );
    std::fs::write(&dot_git, forth).unwrap();
    assert!(is_worktree_of(&repo.main, &repo.tree));

    git(
        &repo.main,
        &["worktree", "remove", "--force", repo.tree.to_str().unwrap()],
    );
    std::fs::create_dir(&repo.tree).unwrap();
    std::fs::write(&dot_git, format!("gitdir: {}\n", repo.record().display())).unwrap();
    assert!(
        !is_worktree_of(&repo.main, &repo.tree),
        "removed from the repository"
    );
}

/// Git runs in the approved folder only, and not at all for a folder that
/// does not already agree with the approved repository's own record.
#[test]
fn git_runs_only_in_the_approved_folder() {
    let repo = repo();
    let (fake, calls) = (repo.root.join("fake-git"), repo.root.join("calls"));
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$PWD\" \"$*\" \"$GIT_DIR\" >> '{}'\n\
             printf 'worktree {}\\0\\0worktree {}\\0\\0'\n",
            calls.display(),
            repo.main.display(),
            repo.tree.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let copy = hostile(
        &repo,
        "copy",
        &format!("gitdir: {}\n", repo.record().display()),
    );
    assert!(!is_worktree_of_with(fake.as_os_str(), &repo.main, &copy));
    assert!(
        !calls.exists(),
        "git was not started for an unproven folder"
    );

    assert!(is_worktree_of_with(
        fake.as_os_str(),
        &repo.main,
        &repo.tree
    ));
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap(),
        format!(
            "{}|-c core.fsmonitor=false worktree list --porcelain -z|\n",
            repo.main.display()
        )
    );
    assert!(
        !is_worktree_of_with(OsStr::new("/nonexistent/git"), &repo.main, &repo.tree),
        "no git, no proof"
    );
    std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
    assert!(
        !is_worktree_of_with(fake.as_os_str(), &repo.main, &repo.tree),
        "git has to list it"
    );
}

fn access(monitor: &PermissionMonitor, store: &InMemoryKeychain, root: &Path) -> FolderAccess {
    bind_workspace(monitor, store, "ws-tree", root, 0).unwrap()
}

fn bound(access: FolderAccess) -> Option<BoundWorkspace> {
    match access {
        FolderAccess::Bound(workspace) => Some(workspace),
        _ => None,
    }
}

/// The follow is a row of its own, for that folder and id only.
#[test]
fn a_followed_worktree_is_its_own_approved_row() {
    let repo = repo();
    let store = InMemoryKeychain::new();
    store.set("plexi:ws-tree:NAME", "canary").unwrap();
    let monitor = PermissionMonitor::ephemeral();
    assert!(
        bound(access(&monitor, &store, &repo.tree)).is_none(),
        "nothing is approved"
    );
    monitor.allow_secret_folder_for_test(&repo.main, "other-id");
    assert!(
        bound(access(&monitor, &store, &repo.tree)).is_none(),
        "another id's checkout vouches for nothing"
    );

    monitor.allow_secret_folder_for_test(&repo.main, "ws-tree");
    assert!(bound(access(&monitor, &store, &repo.tree)).is_some());
    assert!(monitor.host_records().pending().is_empty());
    assert_eq!(
        monitor.secret_folder_decision(&repo.tree, "other-id"),
        Decision::Ask
    );
    let mut folders = monitor.secret_folders("ws-tree");
    folders.sort();
    assert_eq!(folders, [repo.main.clone(), repo.tree.clone()]);
    let audit = monitor.host_records().audit();
    let follows: Vec<_> = audit
        .iter()
        .filter(|row| row.kind == "secret_folder_follow")
        .collect();
    assert_eq!(follows.len(), 1);
    assert!(follows[0].resource_id.contains("tree"));

    // Approved now in its own right, until it is removed.
    std::fs::rename(repo.main.join(".git"), repo.root.join("gone")).unwrap();
    assert!(bound(access(&monitor, &store, &repo.tree)).is_some());
}

/// A person's answer about the folder outranks the follow.
#[test]
fn a_waiting_denied_or_removed_worktree_does_not_follow() {
    use crate::broker::gate::ApprovalChoice;
    for choice in [
        None,
        Some(ApprovalChoice::Deny),
        Some(ApprovalChoice::DenyAlways),
    ] {
        let repo = repo();
        let store = InMemoryKeychain::new();
        store.set("plexi:ws-tree:NAME", "canary").unwrap();
        let monitor = PermissionMonitor::ephemeral();
        let FolderAccess::Held(held) = access(&monitor, &store, &repo.tree) else {
            panic!("held");
        };
        held.ask(&monitor);
        if let Some(choice) = choice {
            let id = monitor.host_records().pending()[0]
                .pending_request_id
                .clone();
            monitor.approve_pending(&id, choice).unwrap();
        }
        monitor.allow_secret_folder_for_test(&repo.main, "ws-tree");
        assert!(
            bound(access(&monitor, &store, &repo.tree)).is_none(),
            "{choice:?}"
        );
    }

    let repo = repo();
    let store = InMemoryKeychain::new();
    let monitor = PermissionMonitor::ephemeral();
    monitor.allow_secret_folder_for_test(&repo.main, "ws-tree");
    assert!(bound(access(&monitor, &store, &repo.tree)).is_some());
    monitor.remove_secret_folder(&repo.tree, "ws-tree").unwrap();
    store.set("plexi:ws-tree:NAME", "canary").unwrap();
    let FolderAccess::Held(held) = access(&monitor, &store, &repo.tree) else {
        panic!("a removed worktree is withheld and not followed again");
    };
    held.ask(&monitor);
    assert_eq!(monitor.host_records().pending().len(), 1);
    monitor.allow_secret_folder_for_test(&repo.tree, "ws-tree");
    assert!(
        bound(access(&monitor, &store, &repo.tree)).is_some(),
        "a click still allows it"
    );
}

/// A follow the audit or the store cannot keep is no follow.
#[test]
fn a_follow_that_cannot_be_recorded_is_withheld() {
    let repo = repo();
    let store = InMemoryKeychain::new();
    store.set("plexi:ws-tree:NAME", "canary").unwrap();
    let monitor = PermissionMonitor::ephemeral();
    monitor.allow_secret_folder_for_test(&repo.main, "ws-tree");
    monitor.fail_audit(true);
    assert!(bound(access(&monitor, &store, &repo.tree)).is_none());
    monitor.fail_audit(false);
    assert!(bound(access(&monitor, &store, &repo.tree)).is_some());
}

/// A folder that only claims to be a worktree reads nothing, changes nothing
/// and is asked about.
#[test]
fn a_false_worktree_cannot_read_set_or_delete() {
    use crate::workspace::secrets::manager::{mutate_secret, Mutation, SecretTarget};
    let repo = repo();
    let store = InMemoryKeychain::new();
    store.set("plexi:ws-tree:NAME", "canary").unwrap();
    let monitor = PermissionMonitor::ephemeral();
    monitor.allow_secret_folder_for_test(&repo.main, "ws-tree");
    let copy = hostile(
        &repo,
        "copy",
        &format!("gitdir: {}\n", repo.record().display()),
    );
    let FolderAccess::Held(held) = access(&monitor, &store, &copy) else {
        panic!("held");
    };
    held.ask(&monitor);
    assert_eq!(monitor.host_records().pending().len(), 1);
    let target = SecretTarget::Workspace {
        id: "ws-tree".into(),
        root: copy.clone(),
    };
    for mutation in [Mutation::Set("overwritten"), Mutation::Delete] {
        assert!(mutate_secret(&store, &monitor, &target, "NAME", mutation).is_err());
    }
    assert_eq!(store.get("plexi:ws-tree:NAME").unwrap().as_str(), "canary");
    assert_eq!(monitor.secret_folders("ws-tree"), [repo.main.clone()]);
}
