use sha2::{Digest, Sha256};
use std::process::Command;

#[expect(clippy::disallowed_methods, reason = "build: the build script reads git metadata once per compile")]
fn git(args: &[&str]) -> String {
    Command::new("git").args(args).output().ok().filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}
fn main() {
    // Windows gives the main thread 1 MiB of stack, which parsing the command
    // line of a debug build overflows. Reserve the 8 MiB that macOS gives it.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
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
    // same commit must not claim to be the same build.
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
