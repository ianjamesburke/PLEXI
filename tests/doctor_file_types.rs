//! `plexi doctor` names a file type that two plugins declare and the setting
//! that picks between them (stint 2071).

mod common;

use std::path::Path;
use std::process::{Command, Stdio};

const PROFILE: &str = "t2071";

/// Run `plexi doctor` with `args` and return its stdout. A contested file type
/// is a notice, so doctor always succeeds here.
fn doctor(home: &Path, args: &[&str]) -> String {
    let mut command = Command::new(common::plexi_binary());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("PLEXI_") {
            command.env_remove(key);
        }
    }
    let output = command
        .args(["--profile", PROFILE, "doctor"])
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
fn doctor_reports_a_contested_file_type_until_file_handlers_settles_it() {
    let home = tempfile::tempdir().unwrap();
    let profile = home.path().join(format!(".plexi-{PROFILE}"));
    for id in ["beta-pdf", "alpha-pdf"] {
        let dir = profile.join("plugins").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.toml"),
            format!(
                "schema_version = 2\n\n[plugin]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"0.0.1\"\n\n\
                 [plugin.capabilities]\nfile_types = [\"pdf\"]\n\n\
                 [runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n\
                 [[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("main.py"), "").unwrap();
    }

    let text = doctor(home.path(), &[]);
    let lines: Vec<_> = text.lines().filter(|l| l.contains("alpha-pdf")).collect();
    assert_eq!(lines.len(), 1, "{text}");
    for part in [
        "'pdf'",
        "beta-pdf",
        "alpha-pdf opens it",
        "[file_handlers].pdf",
    ] {
        assert!(lines[0].contains(part), "{part} missing: {}", lines[0]);
    }
    let conflicts = || -> serde_json::Value {
        let report: serde_json::Value =
            serde_json::from_str(&doctor(home.path(), &["--json"])).unwrap();
        report["file_type_conflicts"].clone()
    };
    assert_eq!(
        conflicts(),
        serde_json::json!([{
            "file_type": "pdf",
            "winner": "alpha-pdf",
            "claimants": ["alpha-pdf", "beta-pdf"],
        }])
    );

    let config = profile.join("config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("\n[file_handlers]\npdf = \"app:beta-pdf\"\n");
    std::fs::write(&config, text).unwrap();
    assert_eq!(conflicts(), serde_json::json!([]));
}
