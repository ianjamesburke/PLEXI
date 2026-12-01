use super::*;
use crate::broker::gate::ApprovalChoice;
use crate::broker::seal::as_older_host;

fn older_profile() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    as_older_host(|| {
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        monitor.note_denial(&RecordOwner::Host("host".into()), "c", "r", "", "deny");
    });
    super::super::integrity::mark_clean_shutdown(dir.path());
    dir
}

fn folder(name: &str) -> PathBuf {
    PathBuf::from(format!("/nonexistent-1878/{name}"))
}

fn reopen(dir: &Path) -> std::sync::Arc<PermissionMonitor> {
    super::super::integrity::mark_clean_shutdown(dir);
    PermissionMonitor::open_profile(dir).unwrap()
}

/// The first host that keeps the list approves what resolves today, copies
/// included, and never does it again.
#[test]
fn the_upgrade_seed_runs_once_and_covers_every_open_folder() {
    let dir = older_profile();
    let monitor = reopen(dir.path());
    let (a, b, c) = (folder("a"), folder("a copy"), folder("c"));
    assert_eq!(
        monitor.seed_secret_folders(&[(a.clone(), "ws".into()), (b.clone(), "ws".into())]),
        2
    );
    for path in [&a, &b] {
        assert_eq!(monitor.secret_folder_decision(path, "ws"), Decision::Allow);
    }
    assert!(monitor
        .grant_store()
        .records()
        .iter()
        .filter(|row| row.target_id == USE_FOLDER_TOOL)
        .all(|row| row.source == GrantSource::Workspace && row.expires_at.is_none()));
    assert_eq!(monitor.seed_secret_folders(&[(c.clone(), "ws2".into())]), 0);
    drop(monitor);

    let again = reopen(dir.path());
    assert_eq!(again.secret_folder_decision(&a, "ws"), Decision::Allow, "kept");
    assert_eq!(again.seed_secret_folders(&[(c.clone(), "ws2".into())]), 0);
    assert_eq!(again.secret_folder_decision(&c, "ws2"), Decision::Ask);
}

/// An older build between two new ones does not make the seed due again.
#[test]
fn an_older_host_in_between_does_not_reseed() {
    let dir = older_profile();
    assert_eq!(reopen(dir.path()).seed_secret_folders(&[]), 0);
    as_older_host(|| {
        reopen(dir.path()).note_denial(&RecordOwner::Host("host".into()), "c2", "r", "", "deny")
    });
    let monitor = reopen(dir.path());
    assert_eq!(monitor.seed_secret_folders(&[(folder("a"), "ws".into())]), 0);
    assert_eq!(monitor.secret_folder_decision(&folder("a"), "ws"), Decision::Ask);
}

#[test]
fn a_fresh_profile_is_never_seeded() {
    let dir = tempfile::tempdir().unwrap();
    let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
    assert_eq!(monitor.seed_secret_folders(&[(folder("a"), "ws".into())]), 0);
    assert_eq!(monitor.secret_folder_decision(&folder("a"), "ws"), Decision::Ask);
}

/// No way of losing the sealed state makes the seed due: each case withholds.
#[test]
fn a_reset_or_tampered_store_does_not_reseed() {
    let candidate = || vec![(folder("a"), "ws".to_string())];
    type Lose = fn(&Path);
    let cases: [(&str, Lose); 5] = [
        ("grants edited", |dir| {
            let path = dir.join("grants.toml");
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(path, text.replace("ws", "xs")).unwrap();
        }),
        ("grants removed", |dir| {
            std::fs::remove_file(dir.join("grants.toml")).unwrap()
        }),
        ("audit removed", |dir| {
            std::fs::remove_file(dir.join("permission-audit.jsonl")).unwrap()
        }),
        ("state removed", |dir| {
            std::fs::remove_file(dir.join("host").join("seal-state.json")).unwrap()
        }),
        ("everything removed", |dir| {
            for name in ["grants.toml", "permission-audit.jsonl", "host/seal-state.json"] {
                std::fs::remove_file(dir.join(name)).unwrap();
            }
        }),
    ];
    for (case, lose) in cases {
        let dir = older_profile();
        assert_eq!(reopen(dir.path()).seed_secret_folders(&candidate()), 1, "{case}");
        lose(dir.path());
        for start in ["first", "second"] {
            let monitor = reopen(dir.path());
            assert_eq!(monitor.seed_secret_folders(&candidate()), 0, "{case} {start}");
            if case != "audit removed" {
                assert_eq!(
                    monitor.secret_folder_decision(&folder("a"), "ws"),
                    Decision::Ask,
                    "{case} {start}"
                );
            }
        }
    }
    // A key rotation resets the grants and the audit together.
    let dir = older_profile();
    let monitor = reopen(dir.path());
    assert_eq!(monitor.seed_secret_folders(&candidate()), 1);
    monitor.reset_grants_for_test().unwrap();
    let monitor = reopen(dir.path());
    assert_eq!(monitor.seed_secret_folders(&candidate()), 0);
    assert_eq!(monitor.secret_folder_decision(&folder("a"), "ws"), Decision::Ask);
}

/// A faulted store at the upgrade itself seeds nothing.
#[test]
fn a_fault_at_the_upgrade_start_seeds_nothing() {
    let dir = older_profile();
    std::fs::write(dir.path().join("grants.toml"), "records = []\n").unwrap();
    let monitor = reopen(dir.path());
    assert_eq!(monitor.seed_secret_folders(&[(folder("a"), "ws".into())]), 0);
    assert_eq!(monitor.secret_folder_decision(&folder("a"), "ws"), Decision::Ask);
}

/// With the stamp unwritable, or the key unreadable, nothing is approved.
#[test]
fn a_seal_failure_withholds() {
    let dir = older_profile();
    let monitor = reopen(dir.path());
    monitor.fail_audit(true);
    assert_eq!(monitor.seed_secret_folders(&[(folder("a"), "ws".into())]), 0);
    assert_eq!(monitor.secret_folder_decision(&folder("a"), "ws"), Decision::Ask);
    drop(monitor);

    let dir = older_profile();
    assert_eq!(
        reopen(dir.path()).seed_secret_folders(&[(folder("a"), "ws".into())]),
        1
    );
    let _unreadable =
        crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
    let monitor = reopen(dir.path());
    assert_eq!(
        monitor.secret_folder_decision(&folder("a"), "ws"),
        Decision::Ask,
        "no loaded rows is not an allow"
    );
    assert!(monitor.approve_first_save(&folder("b"), "new").is_err());
    assert_eq!(monitor.secret_folder_decision(&folder("b"), "new"), Decision::Ask);
}

/// A row answers for its exact folder and id, not a parent, a child or another id.
#[test]
fn a_row_is_the_exact_folder_and_id() {
    let monitor = PermissionMonitor::ephemeral();
    let root = folder("project");
    monitor.approve_first_save(&root, "ws").unwrap();
    assert_eq!(monitor.secret_folder_decision(&root, "ws"), Decision::Allow);
    for (path, id) in [
        (root.join("node_modules/dep"), "ws"),
        (root.parent().unwrap().to_path_buf(), "ws"),
        (root.clone(), "other"),
    ] {
        assert_eq!(monitor.secret_folder_decision(&path, id), Decision::Ask, "{path:?} {id}");
    }
    assert!(monitor.approve_first_save(&folder("copy"), "ws").is_err(), "the id is held");
}

/// Allow or Deny, never once. Allow stands until revoked and survives a
/// restart; Deny stores nothing and quiets passing asks for the session.
#[test]
fn the_ask_is_allow_or_deny_and_allow_does_not_expire() {
    let dir = tempfile::tempdir().unwrap();
    let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
    let root = folder("copy");
    let ask = || monitor.ask_secret_folder(&root, "ws", "Let it?");
    let FolderAsk::Waiting(pending) = ask() else { panic!("asks") };
    assert_eq!(ask(), FolderAsk::Waiting(pending.clone()), "one ask per folder and id");
    for choice in [ApprovalChoice::Once, ApprovalChoice::Session] {
        assert!(monitor.approve_pending(&pending, choice).unwrap_err().contains("never once"));
    }
    monitor.approve_pending(&pending, ApprovalChoice::Deny).unwrap();
    assert_eq!(monitor.secret_folder_decision(&root, "ws"), Decision::Ask);
    assert!(monitor.secret_folder_refused(&root, "ws"));
    assert!(!monitor.secret_folder_refused(&root, "other"));

    let FolderAsk::Waiting(pending) = ask() else { panic!("asks again") };
    monitor.approve_pending(&pending, ApprovalChoice::Always).unwrap();
    let row = monitor
        .grant_store()
        .records()
        .iter()
        .find(|row| row.target_id == USE_FOLDER_TOOL)
        .cloned()
        .unwrap();
    assert_eq!((row.source, row.expires_at), (GrantSource::User, None));
    drop(monitor);
    let again = reopen(dir.path());
    assert_eq!(again.secret_folder_decision(&root, "ws"), Decision::Allow);
    assert!(again.revoke_grant_id(&row.grant_id).unwrap());
    assert_eq!(again.secret_folder_decision(&root, "ws"), Decision::Ask);
}

/// A stopped wait or a revoke narrows without the person, so it is no refusal.
#[test]
fn a_cancelled_ask_is_not_a_refusal() {
    let monitor = PermissionMonitor::ephemeral();
    let FolderAsk::Waiting(pending) = monitor.ask_secret_folder(&folder("a"), "ws", "x") else {
        panic!("asks")
    };
    monitor.cancel_pending(&pending).unwrap();
    assert!(!monitor.secret_folder_refused(&folder("a"), "ws"));
}

/// A grants file from before this tool loads, and a folder row uses only
/// values such a build already parses.
#[test]
fn an_older_grants_file_loads_and_folder_rows_use_its_values() {
    let dir = tempfile::tempdir().unwrap();
    let older = r#"
[[records]]
actor_type = "user"
actor_id = "user:local"
actor_scope = "user"
workspace_root = "/nonexistent-1878/plugins"
target_type = "package"
target_id = "plugin.trust_folder"
resource_scope = "workspace"
decision = "allow"
duration = "package_identity"
source = "user"
created_at = 1
binding_schema = 1
grant_id = "grant_older"
"#;
    super::super::seal::write_sealed(
        &super::super::custody::HostProcess::for_test(),
        &dir.path().join("grants.toml"),
        older.as_bytes(),
    )
    .unwrap();
    let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
    monitor.approve_first_save(&folder("a"), "ws").unwrap();
    drop(monitor);
    let saved = std::fs::read_to_string(dir.path().join("grants.toml")).unwrap();
    let saved: toml::Value = toml::from_str(&saved).unwrap();
    let rows = saved["records"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["grant_id"].as_str() == Some("grant_older")));
    let row = rows
        .iter()
        .find(|row| row["target_id"].as_str() == Some(USE_FOLDER_TOOL))
        .unwrap();
    for (field, value) in [
        ("actor_type", "user"),
        ("actor_scope", "user"),
        ("target_type", "secret"),
        ("resource_scope", "path"),
        ("resource_id", "ws"),
        ("duration", "path"),
        ("source", "workspace"),
        ("decision", "allow"),
    ] {
        assert_eq!(row[field].as_str(), Some(value), "{field}");
    }
    assert!(row.get("expires_at").is_none());
    assert_eq!(
        reopen(dir.path()).secret_folder_decision(&folder("a"), "ws"),
        Decision::Allow
    );
}

/// Stint 1887: a removed folder is withheld until a click, and neither a
/// first save nor a worktree follow brings it back.
#[test]
fn a_removed_folder_comes_back_only_by_a_click() {
    let dir = tempfile::tempdir().unwrap();
    let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
    let (a, b) = (folder("a"), folder("b"));
    monitor.approve_first_save(&a, "ws").unwrap();
    monitor.allow_secret_folder_for_test(&b, "ws");
    assert!(monitor.remove_secret_folder(&a, "other").is_err(), "not that id");
    monitor.remove_secret_folder(&a, "ws").unwrap();
    assert_eq!(monitor.secret_folder_decision(&a, "ws"), Decision::Ask);
    assert_eq!(monitor.secret_folder_decision(&b, "ws"), Decision::Allow, "only that one");
    assert!(monitor.remove_secret_folder(&a, "ws").is_err(), "not listed");
    assert!(monitor.follow_secret_folder(&b, &a, "ws").is_err());
    monitor.remove_secret_folder(&b, "ws").unwrap();
    assert!(monitor.approved_secret_folders().is_empty());
    let revokes = monitor.host_records().audit();
    assert_eq!(
        revokes.iter().filter(|row| row.kind == "revoke" && row.decision == "revoked").count(),
        2
    );
    drop(monitor);

    let again = reopen(dir.path());
    for path in [&a, &b] {
        assert_eq!(again.secret_folder_decision(path, "ws"), Decision::Ask, "kept");
        assert!(again.approve_first_save(path, "ws").is_err(), "the id is not new");
        assert!(!again.secret_folder_may_follow(path, "ws"));
    }
    assert!(again.secret_folder_may_follow(&a, "fresh"), "one id only");
    again.allow_secret_folder_for_test(&a, "ws");
    assert_eq!(again.approved_secret_folders(), [ApprovedFolder { folder: a, id: "ws".into() }]);
}

/// Revoking the row in Permissions is the same removal.
#[test]
fn a_revoke_in_permissions_removes_the_folder_for_good() {
    let monitor = PermissionMonitor::ephemeral();
    let a = folder("a");
    monitor.approve_first_save(&a, "ws").unwrap();
    let id = monitor.grant_store().records()[0].grant_id.clone();
    assert_eq!(monitor.revoke_grant_id(&id), Ok(true));
    assert!(!monitor.secret_folder_may_follow(&a, "ws"));
    assert!(monitor.approve_first_save(&a, "ws").is_err());
}

/// A follow needs a checkout that is approved at that moment.
#[test]
fn a_follow_needs_a_standing_approval() {
    let monitor = PermissionMonitor::ephemeral();
    let (a, b) = (folder("a"), folder("b"));
    assert!(monitor.follow_secret_folder(&a, &b, "ws").is_err());
    monitor.allow_secret_folder_for_test(&a, "ws");
    assert!(monitor.follow_secret_folder(&a, &b, "other").is_err());
    assert_eq!(monitor.follow_secret_folder(&a, &b, "ws"), Ok(()));
    assert!(monitor.follow_secret_folder(&a, &b, "ws").is_err(), "already decided");
    monitor.remove_secret_folder(&a, "ws").unwrap();
    assert_eq!(monitor.secret_folder_decision(&b, "ws"), Decision::Allow, "its own row");
    assert!(monitor.follow_secret_folder(&a, &folder("c"), "ws").is_err());
}
