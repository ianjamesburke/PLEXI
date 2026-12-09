//! Installed-build checks for the private keychain override.
#![cfg(target_os = "macos")]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use security_framework::os::macos::keychain::{CreateOptions, SecKeychain};

const PROFILE: &str = "t1635";
const PASSWORD: &str = "t1635-throwaway-keychain";
const NAME: &str = "T1635_SECRET";
const LIMIT: Duration = Duration::from_secs(60);
const CARGO_BINARY: &str = env!("CARGO_BIN_EXE_plexi");
const BUILD_HINT: &str =
    "build a PLEXI_BUILD_TEST_CHANNEL=pr-<N> release build and install it as plexi-pr-<N>";
const HOOK_NAMES: [&str; 5] = [
    "PLEXI_KEYCHAIN_PATH",
    "PLEXI_KEYCHAIN_PASSWORD",
    "PLEXI_OPENROUTER_BASE_URL",
    "PLEXI_PICKER_SCRIPT",
    "PLEXI_ACCOUNT_URL",
];

fn check_test_hook_binary(path: &Path) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    for name in HOOK_NAMES {
        // Mach-O images contain arbitrary bytes around these ASCII literals.
        let pattern = regex::bytes::Regex::new(name).expect("literal hook name");
        if !pattern.is_match(&bytes) {
            return Err(format!("missing {name}"));
        }
    }
    Ok(())
}

/// The channel compiled into `binary`, read from its own `--build-info` with
/// every inherited `PLEXI_*` variable removed. Hooks are enabled only when
/// this equals the executable's basename, so a copy of another PR's build
/// named for this one is refused before any keychain step.
fn check_compiled_channel(binary: &Path, channel: &str) -> Result<(), String> {
    let output = Command::new(binary)
        .arg("--build-info")
        .env_clear()
        .output()
        .map_err(|error| format!("could not run --build-info: {error}"))?;
    let info: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("could not read --build-info: {error}"))?;
    match info["test_channel"].as_str() {
        Some(compiled) if compiled == channel => Ok(()),
        other => Err(format!(
            "compiled test channel {other:?} does not match {channel}"
        )),
    }
}

fn verified_cargo_channel() -> &'static str {
    // The integration cases run in parallel against the same Cargo artifact.
    static CHECK: std::sync::OnceLock<Result<&str, String>> = std::sync::OnceLock::new();
    CHECK.get_or_init(|| {
        check_test_hook_binary(Path::new(CARGO_BINARY))?;
        option_env!("PLEXI_BUILD_TEST_CHANNEL")
            .filter(|_| cfg!(plexi_test_channel))
            .ok_or_else(|| "missing compiled PR channel".to_string())
    })
    .as_ref()
    .unwrap_or_else(|reason| panic!("Refused {CARGO_BINARY}: {reason}; {BUILD_HINT}."))
}

#[test]
fn mismatched_channel_copy_is_refused_before_any_keychain_step() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let binary = temp.path().join("plexi-pr-1");
    std::fs::write(
        &binary,
        "#!/bin/sh\necho '{\"test_channel\":\"pr-2\"}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = check_compiled_channel(&binary, "pr-1").unwrap_err();
    assert!(error.contains("pr-2") && error.contains("pr-1"), "{error}");
    std::fs::write(
        &binary,
        "#!/bin/sh\necho '{\"test_channel\":\"pr-1\"}'\n",
    )
    .unwrap();
    assert_eq!(check_compiled_channel(&binary, "pr-1"), Ok(()));
}

#[test]
fn binary_check_requires_every_hook_name() {
    let temp = tempfile::tempdir().unwrap();
    let binary = temp.path().join("plexi");
    assert!(check_test_hook_binary(&binary).is_err());
    for missing in HOOK_NAMES {
        let names: Vec<_> = HOOK_NAMES
            .into_iter()
            .filter(|name| *name != missing)
            .collect();
        std::fs::write(&binary, names.join("\0")).unwrap();
        assert_eq!(
            check_test_hook_binary(&binary),
            Err(format!("missing {missing}"))
        );
    }
    let mut bytes = vec![0xff, 0];
    bytes.extend(HOOK_NAMES.join("\0").bytes());
    std::fs::write(&binary, bytes).unwrap();
    assert_eq!(check_test_hook_binary(&binary), Ok(()));
}

/// Interaction stays off for this whole test process.
fn interaction_off() {
    static OFF: std::sync::Once = std::sync::Once::new();
    OFF.call_once(|| {
        let lock = SecKeychain::disable_user_interaction().expect("disable Keychain UI");
        std::mem::forget(lock);
    });
}

struct Sandbox {
    root: tempfile::TempDir,
    binary: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let channel = verified_cargo_channel();
        let root = tempfile::tempdir().unwrap();
        // Cargo names its output "plexi". The runtime enables hooks only
        // under the matching compiled PR basename, even with --profile.
        let binary = root.path().join(format!("plexi-{channel}"));
        std::fs::copy(CARGO_BINARY, &binary).unwrap();
        // Before any keychain step: judge the copy, not the test runner.
        if let Err(reason) = check_compiled_channel(&binary, channel) {
            panic!("Refused {}: {reason}; {BUILD_HINT}.", binary.display());
        }
        interaction_off();
        Self { root, binary }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// A valid, unlocked, empty private keychain file.
    fn keychain(&self, name: &str) -> SecKeychain {
        let path = self.file(name);
        let mut keychain = if path.exists() {
            SecKeychain::open(&path).unwrap()
        } else {
            CreateOptions::new()
                .password(PASSWORD)
                .prompt_user(false)
                .create(&path)
                .unwrap()
        };
        keychain.unlock(Some(PASSWORD)).unwrap();
        keychain
    }

    /// Attributes-only: both password outputs null. An empty account matches any.
    fn find(&self, keychain: &str, service: &str, account: &str) -> bool {
        use core_foundation::base::TCFType;
        let keychain = self.keychain(keychain);
        let mut item = std::ptr::null_mut();
        let status = unsafe {
            security_framework_sys::keychain::SecKeychainFindGenericPassword(
                keychain.as_CFTypeRef(),
                service.len() as u32,
                service.as_ptr().cast(),
                account.len() as u32,
                if account.is_empty() {
                    std::ptr::null()
                } else {
                    account.as_ptr().cast()
                },
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut item,
            )
        };
        if !item.is_null() {
            unsafe { core_foundation::base::CFRelease(item.cast()) };
        }
        match status {
            0 => true,
            -25300 => false,
            other => panic!("attribute lookup failed: {other}"),
        }
    }

    fn profile(&self) -> PathBuf {
        self.root
            .path()
            .join("home")
            .join(format!(".plexi-{PROFILE}"))
    }

    fn log_since(&self, offset: usize) -> String {
        let log = std::fs::read(self.profile().join("plexi.log")).unwrap_or_default();
        String::from_utf8_lossy(log.get(offset..).unwrap_or_default()).into_owned()
    }

    fn log_len(&self) -> usize {
        std::fs::metadata(self.profile().join("plexi.log")).map_or(0, |meta| meta.len() as usize)
    }

    /// Runs the binary with `keychain` as its whole domain, killed if it does
    /// not finish within [`LIMIT`]. Returns this command's slice of
    /// `plexi.log`; a missing log fails the test.
    fn run(&self, keychain: &str, args: &[&str]) -> (Output, String) {
        self.run_with(keychain, &[], args)
    }

    fn run_with(&self, keychain: &str, env: &[(&str, &str)], args: &[&str]) -> (Output, String) {
        let before = self.log_len();
        let output = bounded(self.command(keychain, env, args));
        let log = std::fs::read(self.profile().join("plexi.log"))
            .unwrap_or_else(|error| panic!("plexi.log missing after {args:?}: {error}"));
        assert!(log.len() > before, "{args:?} wrote nothing to plexi.log");
        (output, String::from_utf8_lossy(&log[before..]).into_owned())
    }

    fn command(&self, keychain: &str, env: &[(&str, &str)], args: &[&str]) -> Command {
        let home = self.root.path().join("home");
        let path = self.file(keychain);
        assert!(
            path.starts_with(self.root.path()),
            "{path:?} escapes the sandbox"
        );
        let mut command = Command::new(&self.binary);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("PLEXI_") {
                command.env_remove(key);
            }
        }
        command
            .args(["--profile", PROFILE])
            .args(args)
            .current_dir(self.root.path())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("PLEXI_KEYCHAIN_PATH", &path)
            .env("PLEXI_KEYCHAIN_PASSWORD", PASSWORD)
            .env(NAME, "t1635-value")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

fn bounded(mut command: Command) -> Output {
    let mut child = command.spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let err = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > LIMIT {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("plexi did not finish within {LIMIT:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Output {
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Stops the host when dropped, so a failed assert cannot leave it running.
struct HostGuard<'a> {
    sandbox: &'a Sandbox,
    keychain: &'a str,
}

impl Drop for HostGuard<'_> {
    fn drop(&mut self) {
        let _ = bounded(self.sandbox.command(self.keychain, &[], &["host", "stop"]));
    }
}

/// Stint 1948: a host started with `PLEXI_KEYCHAIN_PATH` naming a file that
/// does not exist yet creates and unlocks it through the user-secret store's
/// opener and keeps the seal key there. Before the fix the seal opened the
/// path without creating it, so filing and deciding an approval failed with
/// `key unreadable`. The decision here is the host's own deny when the
/// waiting client goes away; an Allow needs a real click in the window
/// (synthetic input is refused), so the installed-build check covers it.
#[test]
#[ignore = "needs a PLEXI_BUILD_TEST_CHANNEL=pr-<N> build; run with --ignored"]
fn host_seal_creates_a_missing_override_keychain() {
    const PARKED: &str = "secret.set: parked pending=";
    const DENIED: &str = "permission_monitor: denied pending";
    let sandbox = Sandbox::new();
    let fresh = "seal.keychain-db";
    assert!(!sandbox.file(fresh).exists());
    let before = sandbox.log_len();
    let wait_for = |line: &str| {
        let started = Instant::now();
        loop {
            let log = sandbox.log_since(before);
            if log.contains(line) {
                break;
            }
            assert!(started.elapsed() < LIMIT, "no {line:?} line: {log}");
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let host = HostGuard {
        sandbox: &sandbox,
        keychain: fresh,
    };
    let (start, log) = sandbox.run(fresh, &["host", "start", "--ephemeral"]);
    assert!(start.status.success(), "{}\n{log}", text(&start.stderr));
    let set = &["secret", "set", NAME, "--global", "--from-env"];
    let mut client = sandbox.command(fresh, &[], set).spawn().unwrap();
    wait_for(PARKED);
    client.kill().unwrap();
    client.wait().unwrap();
    wait_for(DENIED);
    drop(host);
    let log = sandbox.log_since(before);
    assert!(!log.contains("key unreadable"), "{log}");
    // The binary, not this process, created the file and stored the seal key.
    assert!(sandbox.file(fresh).is_file(), "{log}");
    assert!(sandbox.find(fresh, "plexi-host-seal", ""), "{log}");
}
