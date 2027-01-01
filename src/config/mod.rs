//! Settings, and the profile folder they and the saved workspace live in.

pub mod edit;
pub(crate) mod profile_format;
pub(crate) mod profile_home;
mod profile_name;
mod settings;
pub mod watcher;

pub(crate) use profile_home::{profile_home, profile_home_or_exit};
pub(crate) use profile_name::require_source_profile;
pub use profile_name::{ProfileName, ProfileSelection};
pub use settings::*;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static PROFILE_OVERRIDE: OnceLock<Option<ProfileName>> = OnceLock::new();

/// Install the invocation's validated profile selection. Called once from
/// `main` with the selection the CLI front end validated. `Default` falls
/// through to binary-name detection; `Named` uses `.plexi-<name>`.
pub fn set_profile(selection: ProfileSelection) {
    let name = selection.into_name();
    log::info!("config: profile selection {name:?}");
    if PROFILE_OVERRIDE.set(name).is_err() {
        log::error!("config: profile selection was already installed; keeping the first");
    }
}

/// The profile named by an explicit `--profile <name>`, if any. It is target
/// routing that outranks the binary's channel and every environment variable:
/// the profile dir, the host endpoint and child host processes all follow it.
pub fn explicit_profile() -> Option<&'static str> {
    PROFILE_OVERRIDE
        .get()
        .and_then(|profile| profile.as_ref())
        .map(ProfileName::as_str)
}

/// The profile dir name for a profile named by `--profile <name>`.
pub fn named_profile_dir_name(profile: &str) -> String {
    format!(".plexi-{profile}")
}

/// Why profile initialization stopped before the host could start.
#[derive(Debug)]
pub enum ProfileInitError {
    UnsafeProfile(String),
    Format(profile_format::FormatRefusal),
    Other(String),
}

impl std::fmt::Display for ProfileInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Format(refusal) => refusal.fmt(f),
            Self::UnsafeProfile(message) | Self::Other(message) => f.write_str(message),
        }
    }
}

impl From<String> for ProfileInitError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Exclusive hold on the profile's `initialization.lock`.
#[derive(Debug)]
pub struct ProfileInitLock {
    /// The OS releases the lock when this file closes.
    _file: std::fs::File,
}

// Fresh-profile seeding took 1.8–3.6 seconds in stint 1567 (PR #3226).
const PROFILE_INITIALIZATION_LOCK_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(120);
const PROFILE_INITIALIZATION_WAIT_NOTICE: std::time::Duration = std::time::Duration::from_secs(2);
/// Host launches take the lock before claiming `host.lock`, so two launches at
/// once cannot both prepare the profile.
pub fn lock_profile_for_host_launch() -> Result<ProfileInitLock, ProfileInitError> {
    let dir = config_dir();
    crate::cli::host::ensure_real_profile_dir(&dir).map_err(ProfileInitError::UnsafeProfile)?;
    open_initialization_lock(&dir, PROFILE_INITIALIZATION_LOCK_TIMEOUT)
}

/// Refuse a profile whose saved-data format this build does not read; stamp a
/// fresh one. Only the claimed host calls this, still holding the lock it
/// claimed under.
pub fn initialize_claimed_profile(
    _claimed_under: &ProfileInitLock,
) -> Result<(), ProfileInitError> {
    profile_format::gate_host_start(&config_dir())
}

fn open_initialization_lock(
    dir: &Path,
    timeout: std::time::Duration,
) -> Result<ProfileInitLock, ProfileInitError> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let path = dir.join("initialization.lock");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let start = std::time::Instant::now();
    let mut notified = false;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(ProfileInitLock { _file: lock }),
            Err(std::fs::TryLockError::WouldBlock) => {
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    return Err(format!(
                        "timed out waiting for profile initialization lock {}; another Plexi process is initializing this profile; wait for it to finish, then retry",
                        path.display()
                    ).into());
                }
                if !notified && elapsed >= PROFILE_INITIALIZATION_WAIT_NOTICE {
                    eprintln!(
                        "Waiting for another Plexi process to initialize this profile ({}).",
                        path.display()
                    );
                    notified = true;
                }
                let mut remaining = timeout.saturating_sub(elapsed);
                if !notified {
                    remaining =
                        remaining.min(PROFILE_INITIALIZATION_WAIT_NOTICE.saturating_sub(elapsed));
                }
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(50)));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("lock {}: {error}", path.display()).into());
            }
        }
    }
}

/// Returns the build channel for this binary: the suffix after `plexi-`, or `None` for the bare `plexi` binary (main channel).
pub fn build_channel() -> Option<String> {
    #[cfg(test)]
    if let Some(channel) = test_channel_override() {
        return Some(channel);
    }
    channel_from_basename(&current_exe_basename()).map(str::to_string)
}

/// True when this binary was compiled for, and is currently running as, the
/// same disposable per-PR test channel (`pr-<N>`).
///
/// This is the *only* sanctioned way to ask "is this a throwaway test build?".
/// Runtime naming alone is not trusted: renaming a production binary to
/// `plexi-pr-1` must not unlock test-only behavior. `scripts/install.sh` embeds
/// the marker only while building an all-digit PR channel.
pub fn is_test_channel(channel: Option<&str>) -> bool {
    is_matching_test_channel(option_env!("PLEXI_BUILD_TEST_CHANNEL"), channel)
}

fn is_matching_test_channel(compiled: Option<&str>, runtime: Option<&str>) -> bool {
    let Some(compiled) = compiled else {
        return false;
    };
    compiled == runtime.unwrap_or_default()
        && compiled
            .strip_prefix("pr-")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Strip the Windows executable suffix before deriving a Plexi channel.
///
/// `current_exe()` includes `.exe` on Windows. Channel names are part of
/// persistent profile and named-pipe identities, so `plexi-alpha.exe` must
/// name the same channel as the Unix/macOS `plexi-alpha` binary. Accept the
/// suffix on every platform so this pure naming rule stays testable without a
/// Windows-only test build.
fn channel_binary_basename(basename: &str) -> &str {
    basename
        .strip_suffix(".exe")
        .or_else(|| basename.strip_suffix(".EXE"))
        .unwrap_or(basename)
}

/// Maps a binary basename to its config directory name.
/// A bare binary and the stable channel aliases use the unsuffixed directory.
fn channel_suffix_from_basename(basename: &str) -> String {
    let channel = channel_from_basename(basename).unwrap_or("stable");
    plexi_distribution::host_presence::profile_dir_name(channel)
}

/// The channel named by the running binary itself, if any: `plexi-alpha` →
/// `Some("alpha")`, `plexi` → `None`.
pub(crate) fn channel_from_basename(basename: &str) -> Option<&str> {
    channel_binary_basename(basename)
        .strip_prefix("plexi-")
        .filter(|s| !s.is_empty())
}

/// Resolve the profile dir name (`.plexi`, `.plexi-alpha`, …) from the running
/// binary's basename and the ambient `PLEXI_CHANNEL`.
///
/// A channel-named binary is an *explicit address*: `plexi-alpha` always means
/// the alpha profile, even when invoked from inside a pane of another channel,
/// whose `PLEXI_CHANNEL` is inherited through the environment. Only the bare
/// `plexi` binary carries no channel of its own, so it adopts the surrounding
/// pane's `PLEXI_CHANNEL` when one is set (#2109) and falls back to `.plexi`
/// outside any pane.
///
/// See `src/cli/AGENTS.md` ("Environment classification (`self-identity` vs
/// `target-routing`)") for the canonical precedence table. Self-identity env
/// vars (`PLEXI_PANE_ID`, `PLEXI_CONTEXT_*`, `PLEXI_RUNNING`) are never
/// consulted here.
pub(crate) fn resolve_channel_dir(basename: &str, env_channel: Option<&str>) -> String {
    if channel_from_basename(basename).is_some() {
        return channel_suffix_from_basename(basename);
    }
    match env_channel.filter(|c| !c.is_empty()) {
        Some(channel) => format!(".plexi-{channel}"),
        None => channel_suffix_from_basename(basename),
    }
}

/// Basename of the running binary, defaulting to `plexi` when it cannot be read.
/// The single source for "what am I called?" — every channel, profile, and
/// self-update decision derives from this, never from its own `current_exe()`
/// call.
pub fn current_exe_basename() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "plexi".to_string())
}


/// The profile dir name for this process, resolved once and cached: both inputs
/// (binary basename, `PLEXI_CHANNEL`) are fixed for the process lifetime.
#[cfg(not(test))]
fn process_channel_dir() -> String {
    static CHANNEL_DIR: OnceLock<String> = OnceLock::new();
    CHANNEL_DIR
        .get_or_init(|| {
            let basename = current_exe_basename();
            let env = std::env::var("PLEXI_CHANNEL").ok();
            let dir = resolve_channel_dir(&basename, env.as_deref());
            log::info!("channel dir resolved to {dir} (binary {basename}, PLEXI_CHANNEL={env:?})");
            dir
        })
        .clone()
}

#[cfg(test)]
thread_local! {
    /// Per-thread channel override for tests. Tests must use `set_test_channel`
    /// instead of mutating PLEXI_CHANNEL — env mutation races with parallel
    /// tests that read channel dirs.
    static TEST_CHANNEL_OVERRIDE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_channel_override() -> Option<String> {
    TEST_CHANNEL_OVERRIDE.with(|c| c.borrow().clone())
}

/// RAII guard that clears the per-thread test channel override on drop.
#[cfg(test)]
pub struct TestChannelGuard;

#[cfg(test)]
impl Drop for TestChannelGuard {
    fn drop(&mut self) {
        TEST_CHANNEL_OVERRIDE.with(|c| *c.borrow_mut() = None);
    }
}

/// Override the channel for the current test thread. Hold the returned guard
/// for the duration of the test.
#[cfg(test)]
pub fn set_test_channel(channel: &str) -> TestChannelGuard {
    TEST_CHANNEL_OVERRIDE.with(|c| *c.borrow_mut() = Some(channel.to_string()));
    TestChannelGuard
}

#[cfg(test)]
static NEXT_TEST_DIR_GUARD_TOKEN: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

#[cfg(test)]
thread_local! {
    static TEST_PROFILE_DIR_OVERRIDE: std::cell::RefCell<Vec<(u64, std::path::PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// RAII guard that removes its per-thread test profile dir override on drop.
#[cfg(test)]
pub struct TestProfileDirGuard {
    token: u64,
}

#[cfg(test)]
impl Drop for TestProfileDirGuard {
    fn drop(&mut self) {
        let token = self.token;
        TEST_PROFILE_DIR_OVERRIDE.with(|c| c.borrow_mut().retain(|(t, _)| *t != token));
    }
}

/// Override the full profile directory for the current test thread. The returned
/// guard must be held for the duration of the test; dropping it removes this
/// guard's override while preserving any outer or sibling live guard on the thread.
///
/// Prefer this over `set_test_channel` for new tests — it redirects `config_dir()`
/// and `config_path()` to a fully isolated tempdir rather than a subdir of $HOME.
#[cfg(test)]
pub fn set_test_profile_dir(path: std::path::PathBuf) -> TestProfileDirGuard {
    let token = NEXT_TEST_DIR_GUARD_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TEST_PROFILE_DIR_OVERRIDE.with(|c| c.borrow_mut().push((token, path)));
    TestProfileDirGuard { token }
}

/// The isolated profile directory installed by [`set_test_profile_dir`], if any.
///
/// Notes-index persistence consults this instead of `config_dir()` so a test
/// that never installed an override cannot read or write a real channel profile
/// (`config_dir()` asserts when the channel dir is a real profile name).
#[cfg(test)]
pub(crate) fn test_profile_dir_override() -> Option<std::path::PathBuf> {
    TEST_PROFILE_DIR_OVERRIDE.with(|c| c.borrow().last().map(|(_, dir)| dir.clone()))
}

/// The profile's directory name: the one `--profile` names, else this binary's.
#[cfg(not(test))]
fn config_dir_name() -> String {
    explicit_profile().map_or_else(process_channel_dir, named_profile_dir_name)
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn config_dir() -> PathBuf {
    #[cfg(test)]
    {
        if let Some(dir) = test_profile_dir_override() {
            return dir;
        }
        #[cfg(unix)]
        let base = PathBuf::from("/tmp");
        #[cfg(not(unix))]
        let base = std::env::temp_dir();
        let fallback = base.join(format!("plexi-t-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&fallback);
        return fallback;
    }
    #[cfg(not(test))]
    {
        profile_home_or_exit().join(config_dir_name())
    }
}

static ADOPTED_CONTEXT_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Store a directory path for context-only opening (no workspace).
/// Called from `parse_workspace_path_arg` when the target dir has no `.plexi/`.
pub fn set_adopted_context_path(path: PathBuf) {
    if let Ok(mut guard) = ADOPTED_CONTEXT_PATH.lock() {
        *guard = Some(path);
    }
}

/// The adopted context path, without consuming it.
pub fn adopted_context_path() -> Option<PathBuf> {
    ADOPTED_CONTEXT_PATH
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

/// Consume the adopted context path. Returns `Some` at most once.
pub fn take_adopted_context_path() -> Option<PathBuf> {
    ADOPTED_CONTEXT_PATH
        .lock()
        .ok()
        .and_then(|mut guard| guard.take())
}

/// Opens `path` with a fallback chain: VS Code → system default → TextEdit.
/// Returns `true` if any opener succeeded. Used by `plexi config edit` when
/// `$EDITOR` is unset; the in-host config entry points use the Plexi editor.
#[cfg(target_os = "macos")]
pub fn open_file_with_fallback(path: &std::path::Path) -> bool {
    let candidates: &[&[&str]] = &[&["-a", "Visual Studio Code"], &["-t"], &["-a", "TextEdit"]];
    // `open` hands the file to LaunchServices and returns; the editor is not
    // its descendant, so the helper's session ending does not touch it.
    const OPEN_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
    for args in candidates {
        let opened = crate::host::env::helper("open")
            .args(*args)
            .arg(path)
            .run("`open`", OPEN_LIMIT);
        if let Err(error) = &opened {
            log::info!("open_file_with_fallback: `open {args:?}` failed: {error}");
            // A next opener is tried only when this one refused; after a hang
            // or an `open` that could not be stopped, a second could open the
            // file twice.
            if !error.is_tool_failure() {
                return false;
            }
        }
        if opened.is_ok() {
            log::info!(
                "open_file_with_fallback: opened {} (args: {:?})",
                path.display(),
                args
            );
            return true;
        }
        let opener_desc = if args.is_empty() {
            "system default".to_string()
        } else {
            format!("{:?}", args)
        };
        log::warn!(
            "open_file_with_fallback: opener {} failed for {}, trying next",
            opener_desc,
            path.display()
        );
    }
    false
}

/// Linux opener chain: VS Code → the XDG default handler. `xdg-open` is the
/// desktop-agnostic entry point every Linux DE honours, so there is no third
/// candidate worth adding — a machine with no XDG handler has no configured
/// editor to fall back to, and the caller reports that honestly.
#[cfg(target_os = "linux")]
pub fn open_file_with_fallback(path: &std::path::Path) -> bool {
    for opener in ["code", "xdg-open"] {
        let mut command = crate::host::env::command(opener);
        match command
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {
                log::info!(
                    "open_file_with_fallback: opened {} with {opener}",
                    path.display()
                );
                return true;
            }
            Ok(status) => log::warn!(
                "open_file_with_fallback: {opener} exited {status:?} for {}, trying next",
                path.display()
            ),
            Err(e) => log::warn!(
                "open_file_with_fallback: {opener} unavailable ({e}) for {}, trying next",
                path.display()
            ),
        }
    }
    log::warn!(
        "open_file_with_fallback: no opener succeeded for {}",
        path.display()
    );
    false
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn open_file_with_fallback(path: &std::path::Path) -> bool {
    log::warn!(
        "open_file_with_fallback: no platform implementation for {}",
        path.display()
    );
    false
}


#[cfg(test)]
mod tests {
    use super::*;

    /// A `plexi-alpha` run inside a beta pane still means alpha; only the bare
    /// `plexi` follows the pane it was typed in.
    #[test]
    fn the_binary_name_picks_the_profile_before_the_pane_does() {
        for (binary, pane, dir) in [
            ("plexi-alpha", Some("beta"), ".plexi-alpha"),
            ("plexi-alpha.exe", Some("beta"), ".plexi-alpha"),
            ("plexi-pr-42", Some("beta"), ".plexi-pr-42"),
            ("plexi-alpha", None, ".plexi-alpha"),
            ("plexi", Some("beta"), ".plexi-beta"),
            ("plexi", Some(""), ".plexi"),
            ("plexi", None, ".plexi"),
            ("plexi.exe", None, ".plexi"),
        ] {
            assert_eq!(resolve_channel_dir(binary, pane), dir, "{binary} in {pane:?}");
        }
    }

    #[test]
    fn only_numbered_pr_channels_are_test_channels() {
        assert!(is_matching_test_channel(Some("pr-1"), Some("pr-1")));
        for (compiled, runtime) in [
            (None, Some("pr-1")),
            (Some("pr-1"), None),
            (Some("pr-1"), Some("alpha")),
            (Some("pr-1"), Some("pr-2")),
            (Some("pr-"), Some("pr-")),
            (Some("pr-12a"), Some("pr-12a")),
        ] {
            assert!(
                !is_matching_test_channel(compiled, runtime),
                "{compiled:?} running as {runtime:?}"
            );
        }
    }
}
