//! A profile still in the pre-0.5 plugin layout is refused, never converted
//! (stint 1314): the command names the folder and the fix, and no user file is
//! moved, rewritten or deleted.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const PROFILE: &str = "t1314";
const MANIFEST: &str = "schema_version = 1\n[app]\nid = 'notes'\nname = 'Notes'\ntype = 'app'\nentry = 'main.py'\nversion = '0.4.6'\n";

fn run(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(common::plexi_binary());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("PLEXI_") {
            command.env_remove(key);
        }
    }
    command
        .args(["--profile", PROFILE])
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// A profile as Plexi 0.4 left it.
fn pre_rename_profile(home: &Path) -> PathBuf {
    let profile = home.join(format!(".plexi-{PROFILE}"));
    std::fs::create_dir_all(profile.join("apps/notes")).unwrap();
    std::fs::write(profile.join("apps/.core_build"), "0.4.6-build").unwrap();
    std::fs::write(profile.join("apps/notes/manifest.toml"), MANIFEST).unwrap();
    std::fs::write(
        profile.join("apps/notes/main.py"),
        "from plexi_sdk.ui import AppBar\n",
    )
    .unwrap();
    std::fs::write(profile.join("apps.toml"), "schema_version = 1\n").unwrap();
    profile
}

/// Every file under `dir` with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else {
                files.insert(entry.path(), std::fs::read(entry.path()).unwrap());
            }
        }
    }
    files
}

#[test]
fn a_pre_rename_profile_is_refused_with_the_path_and_the_fix() {
    let home = tempfile::tempdir().unwrap();
    let profile = pre_rename_profile(home.path());
    let before = snapshot(&profile);
    let apps = profile.join("apps").display().to_string();

    for args in [["plugin", "list"], ["pane", "list"]] {
        let output = run(home.path(), &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&apps),
            "{args:?} names the folder: {stderr}"
        );
        assert!(
            stderr.contains("fix: ") && stderr.contains("Plexi 0.5.2"),
            "{args:?} names the fix: {stderr}"
        );
    }

    let after = snapshot(&profile);
    for (path, bytes) in &before {
        assert_eq!(after.get(path), Some(bytes), "{} changed", path.display());
    }
    assert!(
        !profile.join("plugins").exists(),
        "a new plugins folder would block the fix"
    );
    assert!(!profile.join("migration-plugin-v2").exists());
}
