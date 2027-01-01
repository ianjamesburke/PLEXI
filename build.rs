use sha2::{Digest, Sha256};
use std::process::Command;

#[expect(clippy::disallowed_methods, reason = "build: the build script reads git metadata once per compile")]
fn git(args: &[&str]) -> String {
    Command::new("git").args(args).output().ok().filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}
/// One libtest test per `tests/scenes/*.toml`, so libtest schedules scenes in
/// parallel and a new scene file is a new test with no hand edit.
fn generate_suite_scene_tests() {
    println!("cargo:rerun-if-changed=tests/scenes");
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let dir = std::path::Path::new(&manifest).join("tests").join("scenes");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|e| e.unwrap_or_else(|e| panic!("read entry in {}: {e}", dir.display())).path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("toml"))
        .map(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .expect("UTF8 scene file name")
                .to_string()
        })
        .collect();
    names.sort();
    let mut seen = std::collections::BTreeMap::new();
    let mut out = String::new();
    for name in &names {
        let stem = name.trim_end_matches(".toml");
        let ident: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
        if let Some(other) = seen.insert(ident.clone(), name.clone()) {
            panic!("scene files {other} and {name} map to the same test name scene_suite_{ident}; rename one");
        }
        out.push_str(&format!("#[test]\nfn scene_suite_{ident}() {{ run_suite_scene({name:?}); }}\n"));
    }
    out.push_str(&format!("const SUITE_SCENE_FILES: &[&str] = &{names:?};\n"));
    let target = std::path::Path::new(&std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("suite_scenes.rs");
    std::fs::write(&target, out).unwrap_or_else(|e| panic!("write {}: {e}", target.display()));
}
/// How the one AUTHORING.md paragraph about driving a test host opens. It names
/// a hook that no release build reads, so a release binary must not carry it.
const TEST_HOST_PASSAGE: &str = "Production shows a native dialog, which no test can click.";

/// The authoring guide `plexi plugin guide` embeds: AUTHORING.md without the
/// test-host paragraph. Fails the build when that paragraph is not there once.
fn generate_plugin_guide() {
    const SOURCE: &str = "sdk/python/AUTHORING.md";
    println!("cargo:rerun-if-changed={SOURCE}");
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let source = std::path::Path::new(&manifest).join(SOURCE);
    let text = std::fs::read_to_string(&source)
        .unwrap_or_else(|e| panic!("read {}: {e}", source.display()));
    let (kept, dropped): (Vec<&str>, Vec<&str>) =
        text.split("\n\n").partition(|paragraph| !paragraph.starts_with(TEST_HOST_PASSAGE));
    assert_eq!(
        dropped.len(),
        1,
        "{SOURCE} must have one paragraph that opens with {TEST_HOST_PASSAGE:?}; update build.rs to match it"
    );
    let target = std::path::Path::new(&std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("plugin_guide.md");
    std::fs::write(&target, kept.join("\n\n")).unwrap_or_else(|e| panic!("write {}: {e}", target.display()));
}
fn main() {
    generate_suite_scene_tests();
    generate_plugin_guide();
    // Windows gives the main thread 1 MiB of stack, which parsing the command
    // line of a debug build overflows. Reserve the 8 MiB that macOS gives it.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
    for tree in ["extensions", "src", "skills", "prompts"] {
        println!("cargo:rerun-if-changed=packages/pi-plexi/{tree}");
    }
    println!("cargo:rustc-check-cfg=cfg(plexi_test_channel)");
    println!("cargo:rerun-if-env-changed=PLEXI_BUILD_TEST_CHANNEL");
    if std::env::var("PLEXI_BUILD_TEST_CHANNEL")
        .ok()
        .as_deref()
        .and_then(|value| value.strip_prefix("pr-"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        println!("cargo:rustc-cfg=plexi_test_channel");
    }
    let channel = std::fs::read_to_string(".channel").unwrap_or_default();
    let title = match channel.trim() { "alpha" => "Plexi Alpha", "beta" => "Plexi Beta", _ => "Plexi" };
    println!("cargo:rustc-env=PLEXI_APP_TITLE={title}");
    // Managed invocations supply a fresh fingerprint before Cargo checks its
    // cache. A missing file cannot be watched without rebuilding every time.
    println!("cargo:rerun-if-env-changed=PLEXI_BUILD_CHANNEL_ROOT");
    println!("cargo:rerun-if-env-changed=PLEXI_BUILD_CHANNEL_INPUT");
    let managed_root = std::env::var_os("PLEXI_BUILD_CHANNEL_ROOT").map(std::path::PathBuf::from);
    let manifest_root = std::env::var_os("CARGO_MANIFEST_DIR")
        .and_then(|path| std::fs::canonicalize(path).ok());
    let managed = managed_root.is_some()
        && managed_root == manifest_root
        && std::env::var_os("PLEXI_BUILD_CHANNEL_INPUT").is_some();
    if !managed {
        // Raw Cargo retains conservative creation/change/removal detection.
        println!("cargo:rerun-if-changed=.channel");
    }
    println!("cargo:rerun-if-env-changed=PLEXI_BUILD_TAG");
    let commit = git(&["rev-parse", "HEAD"]);
    let short_commit = commit.get(..7).unwrap_or("unknown");
    for name in ["HEAD", &git(&["symbolic-ref", "-q", "HEAD"])] {
        if !name.is_empty() { println!("cargo:rerun-if-changed={}", git(&["rev-parse", "--git-path", name])); }
    }
    let tag = std::env::var("PLEXI_BUILD_TAG").unwrap_or_else(|_| git(&["describe", "--tags", "--exact-match", "HEAD"]));
    let mut hash = Sha256::new();
    // Include unstaged and newly added sources: two dogfood builds from the
    // same commit must not claim to contain the same SDK or core apps.
    #[expect(clippy::disallowed_methods, reason = "build: the build identity hashes the git file list")]
    let output = Command::new("git").args(["ls-files", "--cached", "--others", "--exclude-standard", "-z"]).output().expect("git ls-files for build identity");
    assert!(output.status.success(), "git ls-files for build identity failed");
    let mut files: Vec<_> = output.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()).collect();
    files.sort_unstable(); files.dedup();
    for file in files {
        let path = std::str::from_utf8(file).expect("UTF8 source path");
        println!("cargo:rerun-if-changed={path}");
        hash.update(file); hash.update([0]);
        if let Ok(bytes) = std::fs::read(path) { hash.update(bytes); }
        hash.update([0]);
    }
    let build_id = format!("{commit}-{:x}", hash.finalize());
    println!("cargo:rustc-env=PLEXI_SOURCE_COMMIT={commit}");
    println!("cargo:rustc-env=PLEXI_BUILD_ID={build_id}");
    println!("cargo:rustc-env=PLEXI_BUILD_TAG={tag}");
    // The one human-readable identity of this binary: compiled tag (or crate
    // version) plus short commit. Never derived from profile markers.
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let shown = Some(tag.trim_start_matches('v')).filter(|t| !t.is_empty()).unwrap_or(&version);
    println!("cargo:rustc-env=PLEXI_SHORT_COMMIT={short_commit}");
    println!("cargo:rustc-env=PLEXI_VERSION_TEXT={shown} ({short_commit})");
}
