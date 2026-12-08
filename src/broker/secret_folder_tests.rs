use super::*;
use crate::broker::gate::ApprovalChoice;

fn folder(name: &str) -> PathBuf {
    PathBuf::from(format!("/nonexistent-1878/{name}"))
}

fn reopen(dir: &Path) -> std::sync::Arc<PermissionMonitor> {
    super::super::integrity::mark_clean_shutdown(dir);
    PermissionMonitor::open_profile(dir).unwrap()
}

#[test]
fn an_unreadable_seal_withholds_folder_approval() {
    let _exclusive = crate::broker::host_key::ExclusiveHostKey::acquire();
    let dir = tempfile::tempdir().unwrap();
    let monitor = reopen(dir.path());
    monitor.approve_first_save(&folder("a"), "ws").unwrap();
    drop(monitor);

    let _unreadable =
        crate::broker::host_key::UnreadableMacKey::acquire().delete_needs_prompt();
    let monitor = reopen(dir.path());
    assert_eq!(monitor.secret_folder_decision(&folder("a"), "ws"), Decision::Ask);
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
    let ask = || monitor.ask_secret_folder(&root, "ws", &crate::broker::ask::Ask::default());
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
    let FolderAsk::Waiting(pending) = monitor.ask_secret_folder(&folder("a"), "ws", &crate::broker::ask::Ask::default()) else {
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

/// Stint 1887: a removed folder is withheld until a click; a first save
/// does not bring it back.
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
    }
    assert!(again.approve_first_save(&a, "fresh").is_err(), "a new id is no way back");
    assert!(again.approve_first_save(&folder("c"), "fresh").is_ok(), "that folder only");
    again.remove_secret_folder(&folder("c"), "fresh").unwrap();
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
    assert!(monitor.approve_first_save(&a, "ws").is_err());
}

/// A folder revoke whose audit row cannot be written still withholds the
/// folder's secrets, now and after a restart (stint 1288).
#[test]
fn a_folder_revoke_with_a_failed_audit_withholds_secrets_from_new_terminals() {
    use crate::workspace::secrets::{
        resolve_terminal_env, InMemoryKeychain, SecretStore, TerminalEnv,
    };

    let profile = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    let config = root.join(crate::config::workspace_channel_dir());
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("workspace.toml"), "id = \"ws\"\n").unwrap();
    std::fs::write(
        config.join("secrets.toml"),
        "fallback = true\n[terminal.env]\ninject = [\"TEST_SECRET\"]\n",
    )
    .unwrap();
    let secrets = InMemoryKeychain::new();
    secrets.set("plexi:ws:TEST_SECRET", "fixture").unwrap();
    let monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
    monitor.allow_secret_folder_for_test(&root, "ws");
    crate::workspace::secrets::seal_terminal_env_for_test(&monitor, &root);

    let resolve =
        |monitor: &PermissionMonitor| resolve_terminal_env(monitor, &root, &secrets).unwrap();
    assert!(
        matches!(resolve(&monitor), TerminalEnv::Resolved(env) if env.contains_key("TEST_SECRET"))
    );

    monitor.fail_audit(true);
    let warning = monitor.remove_secret_folder(&root, "ws").unwrap_err();
    assert!(
        warning.contains("Revoked now") && warning.contains("audit write failed"),
        "{warning}"
    );
    assert!(
        matches!(resolve(&monitor), TerminalEnv::Held(_)),
        "revoked folder still receives secrets"
    );
    assert!(monitor.approved_secret_folders().is_empty());
    assert!(!monitor.first_save_approves(&root, "ws"));

    monitor.fail_audit(false);
    crate::broker::integrity::mark_clean_shutdown(profile.path());
    let restarted = PermissionMonitor::reload_for_test(profile.path());
    assert!(restarted.approved_secret_folders().is_empty());
    assert!(matches!(resolve(&restarted), TerminalEnv::Held(_)));
}
