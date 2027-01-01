//! `plexi host start/stop/status` — CLI-driven host launch with declarative
//! boot state (stint 0342).
//!
//! Unlike every other command in `src/cli/`, `host start/stop/status` run
//! *outside* a Plexi pane by definition — there is no running instance yet
//! to own `PLEXI_SOCKET`. All three talk to the channel's `notify.sock`
//! directly (same socket `src/app/mod.rs` binds and `nudge_running_instance`
//! connects to), never through the `PLEXI_SOCKET` env-var path used by every
//! in-pane CLI command.
//!
//! `host start` seeds panes via the same spawn-queue directory `plexi open`
//! and `plexi pane new` use outside a pane (`<profile>/spawn-queue`),
//! so no new host-side boot protocol is introduced — `drain_spawn_queue()`
//! picks the seeded panes up on the launched plugin's first frame.
//!
//! All profile-scoped paths here go through [`host_target`], not
//! `crate::config::config_dir()` — the latter lets the bare `plexi` binary
//! adopt an inherited `PLEXI_CHANNEL`, which would let `host start/stop/status`
//! silently target the wrong channel's profile when invoked from inside a pane.

use super::reply::OutputMode;
#[cfg(windows)]
mod windows_launch;

use super::reply::HostReply;

use crate::platform::ipc::{self, IpcStream};
use plexi_distribution::host_presence::{self, endpoint_in, Presence};
use serde::Deserialize;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One declarative pane to seed on `host start`, either parsed from a
/// `--pane` flag (`parse_pane_flag`) or a `[[pane]]` table in a `--layout`
/// TOML file (`LayoutFile`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct PaneSpec {
    pub cwd: Option<String>,
    pub cmd: Option<String>,
    pub placement: Option<String>,
}

/// `--layout <file.toml>` wrapper: one or more `[[pane]]` tables.
///
/// Not to be confused with the `[[steps]]` scene format under `src/testing/`
/// — that is an unrelated format for the in-process headless test harness.
#[derive(Debug, Deserialize)]
pub struct LayoutFile {
    #[serde(default)]
    pub pane: Vec<PaneSpec>,
}

/// Parse a `--pane 'cwd=<dir>[,cmd=<command>][,tab|window]'` flag.
///
/// Comma-separated `key=value` pairs (`cwd`, `cmd`) plus bare `tab`/`window`
/// placement tokens. `cwd` is required. Omitting a placement token maps to a
/// plain split (`"split_h"`) at seed time — see `placement_to_layout`.
///
/// Known limitation: this format has no escaping, so a `cmd` value that
/// itself contains a comma will be split incorrectly. Accepted as a
/// consequence of the flag format specified for this task; commands needing
/// commas should go through `--layout` instead, where TOML string values are
/// unambiguous.
pub fn parse_pane_flag(s: &str) -> Result<PaneSpec, String> {
    let mut spec = PaneSpec::default();
    let mut have_cwd = false;
    for segment in s.split(',') {
        let segment = segment.trim();
        if segment.is_empty() {
            return Err(format!("malformed --pane spec {s:?}: empty segment"));
        }
        if let Some((key, value)) = segment.split_once('=') {
            match key.trim() {
                "cwd" => {
                    if have_cwd {
                        return Err(format!("malformed --pane spec {s:?}: duplicate cwd"));
                    }
                    spec.cwd = Some(value.to_string());
                    have_cwd = true;
                }
                "cmd" => {
                    if spec.cmd.is_some() {
                        return Err(format!("malformed --pane spec {s:?}: duplicate cmd"));
                    }
                    spec.cmd = Some(value.to_string());
                }
                other => {
                    return Err(format!(
                        "malformed --pane spec {s:?}: unknown key {other:?} (expected cwd or cmd)"
                    ));
                }
            }
        } else {
            match segment {
                "tab" | "window" => {
                    if spec.placement.is_some() {
                        return Err(format!(
                            "malformed --pane spec {s:?}: duplicate placement token"
                        ));
                    }
                    spec.placement = Some(segment.to_string());
                }
                other => {
                    return Err(format!(
                        "malformed --pane spec {s:?}: unrecognized token {other:?} \
                         (expected key=value or tab/window)"
                    ));
                }
            }
        }
    }
    if !have_cwd {
        return Err(format!(
            "malformed --pane spec {s:?}: cwd=<dir> is required"
        ));
    }
    Ok(spec)
}

/// Maps `PaneSpec.placement` to the `"layout"` field values already
/// understood by `drain_spawn_queue`/`PaneLaunchSpec::from_spawn_pane`.
fn placement_to_layout(spec: &PaneSpec) -> Result<&'static str, String> {
    match spec.placement.as_deref() {
        None => Ok("split_h"),
        Some("tab") => Ok("tab"),
        Some("window") => Ok("new_window"),
        Some(other) => Err(format!(
            "invalid pane placement {other:?}: expected \"tab\" or \"window\" (omit for default split)"
        )),
    }
}

/// The only names a launched host takes from the environment it was launched
/// in. The launcher may be a pane, whose environment carries its injected
/// secrets and its Plexi identity, and every pane the new host opens inherits
/// the host's environment. The rest of the user's environment comes from the
/// login shell (`crate::host::env`), as it does for a Dock launch.
///
/// Names whose value in a pane is Plexi's and not the person's stay off this
/// list, or the login shell's own value is never adopted: the zsh integration
/// `ZDOTDIR`, the `LANG` and `LC_ALL` defaults of `build_env`, and the old
/// host's `XPC_SERVICE_NAME` and `__CFBundleIdentifier`.
const LAUNCH_ENV: &[&str] = &[
    // Account and session.
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "TMPDIR",
    "SSH_AUTH_SOCK",
    "XPC_FLAGS",
    "COMMAND_MODE",
    "__CF_USER_TEXT_ENCODING",
    // Locale.
    "LC_CTYPE",
    "LC_COLLATE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
    // Read by the host itself.
    "RUST_BACKTRACE",
    "WGPU_BACKEND",
    "XDG_DATA_HOME",
    "PLEXI_DISTRIBUTION_HOME",
    "PLEXI_SDK_PATH",
    crate::host::wasm_python::CPYTHON_BUNDLE_CACHE_ENV,
    "PLEXI_QUIT_GRACE_MS",
    "PLEXI_DEBUG_CARD_GALLERY",
    "PLEXI_UI_LAYOUT_REPORT",
    "PLEXI_UI_PROFILE",
    "PLEXI_VIDEO",
    "PLEXI_VIDEO_WIDTH",
    "PLEXI_VIDEO_HEIGHT",
    "PLEXI_VIDEO_FPS",
    "PLEXI_VIDEO_DURATION_MS",
];

/// What a Windows process needs from its launcher besides [`LAUNCH_ENV`]:
/// system folders, the account's folders and the command interpreter. No login
/// shell can supply them later. Secrets and Plexi identity stay off this list
/// for the same reason as above.
const WINDOWS_LAUNCH_ENV: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "COMPUTERNAME",
    "ComSpec",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "PUBLIC",
    "SystemDrive",
    "SystemRoot",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "windir",
];

/// Whether a launched host takes `name`. Windows names are case-insensitive:
/// the same variable arrives as `Path` or `PATH`.
fn is_launch_env(name: &str) -> bool {
    if cfg!(windows) {
        LAUNCH_ENV
            .iter()
            .chain(WINDOWS_LAUNCH_ENV)
            .any(|kept| kept.eq_ignore_ascii_case(name))
    } else {
        LAUNCH_ENV.contains(&name)
    }
}

type HostEnv = Vec<(OsString, OsString)>;

/// Pure env-filter used to build the launched child's environment. Takes the
/// parent env as a plain `Vec` (rather than reading `std::env::vars_os()`
/// directly) so it is deterministically testable without mutating real
/// process env. `PLEXI_CHANNEL` is never inherited, only set from `channel`.
pub(crate) fn filter_child_env(parent_env: HostEnv, channel: Option<&str>) -> HostEnv {
    let test_channel = crate::config::is_test_channel(channel);
    let mut env: HostEnv = parent_env
        .into_iter()
        .filter(|(key, _)| {
            key.to_str().is_some_and(|name| {
                is_launch_env(name)
                    || (test_channel
                        && (name == crate::plexi_ai::broker::TEST_CHANNEL_API_KEY_ENV
                            || crate::config::test_hooks::is_hook(name)))
            })
        })
        .collect();
    if let Some(c) = channel {
        env.push(("PLEXI_CHANNEL".into(), c.into()));
    }
    env
}

/// The names `child` did not take from `parent`, for the launch trace. Never
/// values.
fn dropped_names(parent: &HostEnv, child: &HostEnv) -> Vec<String> {
    let mut names: Vec<String> = parent
        .iter()
        .filter(|(name, _)| !child.iter().any(|(kept, _)| kept == name))
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    names.sort_unstable();
    names
}

/// Constructs launch env from explicit boot flags after stripping all
/// inherited Plexi routing and boot-mode state.
pub(crate) fn host_child_env(
    parent_env: HostEnv,
    channel: Option<&str>,
    ephemeral: bool,
    background: bool,
) -> HostEnv {
    let mut env = filter_child_env(parent_env, channel);
    if ephemeral {
        env.push((
            crate::workspace::EPHEMERAL_SESSION_ENV.into(),
            "1".into(),
        ));
    }
    if background {
        env.push((
            crate::workspace::BACKGROUND_SESSION_ENV.into(),
            "1".into(),
        ));
    }
    env
}

/// The host a `plexi host` command addresses: one profile dir and its socket,
/// shared by start, stop, restart, status, log and the uninstall shutdown.
///
/// An explicit `--profile <name>` names `~/.plexi-<name>`; otherwise the
/// binary's own channel names its profile (`None` → `~/.plexi`,
/// `Some("alpha")` → `~/.plexi-alpha`). Environment never redirects it:
/// unlike `crate::config::config_dir()`, the bare `plexi` binary does not
/// adopt an inherited `PLEXI_CHANNEL`, so a command run from inside a pane
/// (an agent driving a nested test host) cannot silently address the calling
/// pane's host.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HostTarget {
    /// The binary's channel, stamped as a launched host's `PLEXI_CHANNEL`.
    channel: Option<String>,
    /// An explicit `--profile`, forwarded to every `plexi` child this command
    /// launches so the child addresses the same host.
    profile: Option<String>,
    /// The profile dir (`~/.plexi<-suffix>`).
    dir: PathBuf,
}

impl HostTarget {
    fn for_invocation() -> Result<Self, String> {
        Ok(Self::resolve(
            crate::config::build_channel(),
            crate::config::explicit_profile().map(str::to_owned),
            &crate::config::profile_home()?,
        ))
    }

    pub(super) fn resolve(channel: Option<String>, profile: Option<String>, home: &Path) -> Self {
        let dir_name = match profile.as_deref() {
            Some(profile) => crate::config::named_profile_dir_name(profile),
            None => host_presence::profile_dir_name(channel.as_deref().unwrap_or("stable")),
        };
        Self {
            channel,
            profile,
            dir: home.join(dir_name),
        }
    }

    /// The single validation step: the profile dir, its `host/` dir and its
    /// endpoint must be this profile's own, never links into another one.
    fn validated(self) -> Result<Self, String> {
        ensure_real_profile_dir(&self.dir)?;
        Ok(self)
    }

    pub(crate) fn socket(&self) -> PathBuf {
        endpoint_in(&self.dir)
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// True when an explicit `--profile` named this target.
    pub(crate) fn is_named(&self) -> bool {
        self.profile.is_some()
    }

    /// The dir `host start` seeds panes into, covered by [`Self::validated`].
    fn spawn_queue(&self) -> PathBuf {
        self.dir.join(SPAWN_QUEUE_DIR)
    }

    /// The command a user runs to repeat `subcommand` against this host,
    /// naming the invoking binary and any explicit profile.
    fn command_line(&self, exe: &str, subcommand: &str) -> String {
        let profile = self
            .profile
            .as_deref()
            .map(|profile| format!(" --profile {profile}"))
            .unwrap_or_default();
        format!("{exe}{profile} {subcommand}")
    }

    /// `--profile <name>` for a child `plexi`, or nothing without one.
    fn profile_args(&self) -> Vec<String> {
        self.profile
            .iter()
            .flat_map(|profile| ["--profile".to_string(), profile.clone()])
            .collect()
    }
}

/// True for the commands that address their profile's host through
/// [`host_target`] rather than the command socket: the host lifecycle verbs
/// and uninstall.
pub(crate) fn addresses_profile_host(command: &crate::cli::args::Commands) -> bool {
    use crate::cli::args::{Commands, HostCmd};
    match command {
        Commands::Uninstall { .. } => true,
        Commands::Host { cmd } => matches!(
            cmd,
            HostCmd::Start { .. }
                | HostCmd::Stop
                | HostCmd::Restart { .. }
                | HostCmd::Status
                | HostCmd::Log { .. }
        ),
        _ => false,
    }
}

/// The profile's spawn-queue dir, which the host drains on its first frame.
const SPAWN_QUEUE_DIR: &str = "spawn-queue";

/// Resolve and validate the [`HostTarget`] for this invocation from
/// `--profile` and the binary's channel. Every lifecycle path (status, start,
/// stop, restart, log, uninstall) and its trace use only a target returned
/// here, so nothing connects, traces or signals through a linked profile.
pub(crate) fn host_target() -> Result<HostTarget, String> {
    let target = HostTarget::for_invocation()?.validated()?;
    log::info!(
        "host: target profile={:?} channel={:?} dir={:?} socket={:?}",
        target.profile,
        target.channel,
        target.dir,
        target.socket()
    );
    Ok(target)
}

/// [`host_target`] for a `plexi host` verb: a refused target is reported and
/// becomes the exit code.
fn cli_host_target() -> Result<HostTarget, i32> {
    host_target().map_err(|error| {
        log::error!("host: {error}");
        eprintln!("error: {error}");
        1
    })
}

/// Refuse a profile dir (or its `host` or `spawn-queue` dir) that is a
/// symlink or not a dir, and a host endpoint that is a symlink or has more
/// than one link: resolving a host socket, seed, lock or
/// integrity account through one would reach another profile. Interior data
/// symlinks are unlinked by `remove_dir_all`. A missing entry is fine.
pub(crate) fn ensure_real_profile_dir(profile: &Path) -> Result<(), String> {
    let home = crate::config::profile_home()?;
    // Unit-test profiles are injected tempdirs outside the account home.
    #[cfg(test)]
    let home = if profile.starts_with(&home) {
        home
    } else {
        profile.parent().unwrap_or(profile).to_owned()
    };
    ensure_real_profile_below(&home, profile).inspect_err(|error| log::warn!("host: {error}"))
}

/// Walk from the home down before inspecting the endpoint. Canonicalizing the
/// profile first would erase the link we need to refuse.
fn ensure_real_profile_below(home: &Path, profile: &Path) -> Result<(), String> {
    let relative = profile.strip_prefix(home).map_err(|_| {
        format!(
            "refusing to address a host outside {} at {}. Select a profile under your home directory.",
            home.display(),
            profile.display()
        )
    })?;
    let mut path = home.to_owned();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(format!(
                "refusing to address a host through {}. Select a profile under your home directory.",
                profile.display()
            ));
        };
        path.push(name);
        ensure_real_directory(&path)?;
    }
    ensure_real_directory(&profile.join("host"))?;
    ensure_real_directory(&profile.join(SPAWN_QUEUE_DIR))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let endpoint = endpoint_in(profile);
        match std::fs::symlink_metadata(&endpoint) {
            // A hard link names another profile's listening socket too.
            Ok(meta) if meta.file_type().is_symlink() || meta.nlink() != 1 => {
                return Err(format!(
                    "refusing to address a host through linked host endpoint {}",
                    endpoint.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("inspect {}: {error}", endpoint.display())),
        }
    }
    Ok(())
}

fn ensure_real_directory(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = std::fs::read_link(path)
                .map_err(|error| format!("cannot read symlink {}: {error}", path.display()))?;
            Err(format!(
                "refusing to address a host through symlink {} -> {}; replace the link with a real directory and retry",
                path.display(),
                target.display()
            ))
        }
        Ok(meta) if !meta.is_dir() => Err(format!(
            "refusing to address a host through non-directory profile path {}; replace it with a directory and retry",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot inspect {} ({error}). Check its permissions and retry.",
            path.display()
        )),
    }
}

/// Resolve the canonical installed target, falling back only to this executable
/// for an unpacked package or development build.
fn resolve_channel_paths() -> (PathBuf, PathBuf) {
    let binary = match crate::distribution::installed() {
        Ok(Some(receipt)) => receipt.active.executable(),
        Ok(None) => std::env::current_exe().unwrap_or_default(),
        Err(error) => {
            log::error!("host: installation record failed: {error}");
            PathBuf::new()
        }
    };
    let bundle = binary
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(Path::to_path_buf)
        .unwrap_or_else(|| binary.clone());
    log::info!("host: resolved bundle={bundle:?} binary={binary:?}");
    (bundle, binary)
}

/// Best-effort PID lookup from the host lock or the Windows pipe owner.
#[cfg(windows)]
fn detect_pid(socket_path: &Path) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    let stream = ipc::connect_timeout(socket_path, Duration::from_millis(100)).ok()?;
    let mut pid = 0;
    // SAFETY: a live client pipe handle and a writable PID out-parameter.
    if unsafe { GetNamedPipeServerProcessId(stream.as_raw_handle().cast(), &mut pid) } == 0 {
        log::warn!(
            "host: pipe owner lookup failed for {socket_path:?}: {}",
            std::io::Error::last_os_error()
        );
        None
    } else {
        Some(pid)
    }
}

#[cfg(unix)]
fn detect_pid(socket_path: &Path) -> Option<u32> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // The fallback PID is signalled, so it comes only from this profile's own
    // lock, read through one no-follow open: a regular file with one link,
    // held by a live host. A missing lock means no fallback PID.
    let lock = socket_path.parent()?.join(host_presence::LOCK_FILE);
    let file = match std::fs::OpenOptions::new()
        .read(true)
        // O_NONBLOCK: a FIFO here must not hang the open before the type
        // check below refuses it.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            log::warn!("host: PID lookup failed for {lock:?}: {error}");
            return None;
        }
    };
    match file.metadata() {
        Ok(meta) if meta.file_type().is_file() && meta.nlink() == 1 => {}
        Ok(meta) => {
            log::error!(
                "host: ignoring PID from {lock:?}: not this profile's own lock (links={})",
                meta.nlink()
            );
            return None;
        }
        Err(error) => {
            log::warn!("host: PID lookup failed for {lock:?}: {error}");
            return None;
        }
    }
    match file.try_lock_shared() {
        // Held by a live host: Unix advisory locks allow the read.
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut text = String::new();
            (&file).read_to_string(&mut text).ok()?;
            text.trim().parse().ok()
        }
        Ok(()) => None,
        Err(std::fs::TryLockError::Error(error)) => {
            log::warn!("host: PID lookup failed for {lock:?}: {error}");
            None
        }
    }
}

pub(crate) enum RunningState {
    Running,
    NotRunning,
}

/// Probe the endpoint without consulting the lock held by the host guard.
pub(crate) fn probe_notify_socket(socket_path: &Path, timeout: Duration) -> RunningState {
    match host_presence::endpoint_presence(socket_path, Instant::now() + timeout) {
        Presence::Running { .. } => RunningState::Running,
        Presence::NotRunning => RunningState::NotRunning,
        Presence::Unknown(reason) => {
            log::warn!("host: endpoint probe failed: {reason}");
            // An uncertain endpoint must not permit a second host to start.
            RunningState::Running
        }
    }
}

/// Readiness is an application-dispatched ListPanes round trip, not just an
/// open pipe. Every phase spends the same deadline; late replies cannot turn
/// a timed-out startup into success.
fn query_ready_status(socket_path: &Path, profile_dir: &Path, deadline: Instant) -> Option<usize> {
    if Instant::now() >= deadline {
        return None;
    }
    let response_file = crate::rpc::response_file_in(profile_dir, "host-status", "json");
    let request = plexi_protocol::HostRequest::ListPanes {
        response_file: response_file.clone(),
        context_id: None,
    };
    let line = format!("{}\n", serde_json::to_string(&request).ok()?);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }
    if let Err(e) = super::send_line_to_socket(socket_path, line.as_bytes(), remaining) {
        log::debug!("host: readiness transport failed for {socket_path:?}: {e:?}");
        return None;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let content = match super::poll_reply(&response_file, Some(remaining)) {
        HostReply::Payload(content) => content,
        HostReply::Refused(refusal) => {
            log::debug!("host: readiness refused for {socket_path:?}: {}", refusal.coded_reason());
            return None;
        }
        HostReply::Transport(e) => {
            log::debug!("host: readiness response failed for {socket_path:?}: {e}");
            return None;
        }
    };
    if Instant::now() >= deadline {
        return None;
    }
    serde_json::from_str::<Vec<serde_json::Value>>(&content)
        .ok()
        .map(|v| v.len())
}

/// A host is live when it answers an application-dispatched round trip on
/// `socket_path` within `timeout`. A connect alone is not enough: a quitting
/// host keeps its socket bound (connects land in the backlog) until its
/// cleanup ends, and nothing answers. Never removes the socket (stint 1543).
pub(crate) fn host_answers(socket_path: &Path, profile_dir: &Path, timeout: Duration) -> bool {
    query_ready_status(socket_path, profile_dir, Instant::now() + timeout).is_some()
}

/// Ask exactly this host to open a context or show its window for a no-root
/// relaunch, and wait up to `timeout` for its answer. Errors name the cause.
pub(crate) fn forward_host_launch(
    socket_path: &Path,
    profile_dir: &Path,
    root: Option<&Path>,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let response_file = crate::rpc::response_file_in(profile_dir, "launch-open", "json");
    let request = match root {
        Some(root) => plexi_protocol::HostRequest::FocusContext {
            root: root.to_path_buf(),
            response_file: Some(response_file.clone()),
        },
        None => plexi_protocol::HostRequest::ShowHost {
            response_file: response_file.clone(),
        },
    };
    let line = serde_json::to_string(&request)
        .map(|json| format!("{json}\n"))
        .map_err(|e| format!("encode launch request: {e}"))?;
    super::send_line_to_socket(socket_path, line.as_bytes(), timeout)
        .map_err(|e| format!("send to {}: {e:?}", socket_path.display()))?;
    log::info!(
        "host_startup: sent {} request to live host at {}",
        if root.is_some() {
            "focus_context"
        } else {
            "show_host"
        },
        socket_path.display()
    );
    let remaining = deadline.saturating_duration_since(Instant::now());
    let content = match super::poll_reply(&response_file, Some(remaining)) {
        HostReply::Payload(content) => content,
        HostReply::Refused(refusal) => return Err(refusal.coded_reason()),
        HostReply::Transport(error) => {
            return Err(format!("no answer from {}: {error}", socket_path.display()));
        }
    };
    match serde_json::from_str::<serde_json::Value>(&content) {
        Ok(reply) if root.is_none() && !super::reply::acknowledged(&reply) => {
            Err("live host did not acknowledge show_host".to_string())
        }
        Ok(_) => Ok(()),
        Err(e) => Err(format!("unreadable answer: {e}")),
    }
}

/// The host process `host start` launched, watched for an early exit while
/// the readiness poll runs (stint 1487). Unix keeps the child handle; Windows
/// launches through `windows_launch` and has only the pid, so there the poll
/// still ends at the deadline.
pub(crate) struct LaunchedHost {
    pid: u32,
    #[cfg(unix)]
    child: std::process::Child,
}

impl LaunchedHost {
    #[cfg(unix)]
    fn from_child(child: std::process::Child) -> Self {
        Self {
            pid: child.id(),
            child,
        }
    }

    /// The host's exit status once it has exited, else `None`.
    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        #[cfg(unix)]
        {
            match self.child.try_wait() {
                Ok(status) => status,
                Err(error) => {
                    log::warn!("host_start: could not poll host pid={}: {error}", self.pid);
                    None
                }
            }
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// A stand-in for a launched host that is still running, for readiness tests.
/// Unix: a sleeping child, killed when the test drops it.
#[cfg(test)]
impl LaunchedHost {
    fn running_for_test() -> Self {
        #[cfg(unix)]
        {
            Self::from_child(
                std::process::Command::new("/bin/sleep")
                    .arg("60")
                    .spawn()
                    .expect("spawn stand-in host"),
            )
        }
        #[cfg(not(unix))]
        {
            Self {
                pid: std::process::id(),
            }
        }
    }
}

#[cfg(all(test, unix))]
impl Drop for LaunchedHost {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Why a host exited before it was ready. Exit `ALREADY_RUNNING_EXIT` is the
/// one-host guard refusing because another host holds this profile.
fn early_exit_message(status: std::process::ExitStatus, profile_dir: &Path) -> String {
    if status.code() == Some(crate::app::host_instance::ALREADY_RUNNING_EXIT) {
        format!(
            "a Plexi host is already running on this profile ({}); the new host refused to start. \
             Use the running host, or stop it first with `plexi host stop`.",
            profile_dir.display()
        )
    } else {
        format!(
            "the Plexi host exited ({status}) before it became ready; see {}",
            crate::platform::logging::log_path().display()
        )
    }
}

fn wait_for_ready(
    socket_path: &Path,
    timeout: Duration,
    profile_dir: &Path,
    host: &mut LaunchedHost,
) -> Result<usize, String> {
    let start = Instant::now();
    let deadline = start + timeout;
    log::info!("host_start: readiness poll start socket={socket_path:?} timeout={timeout:?}");
    while Instant::now() < deadline {
        if let Some(status) = host.exited() {
            log::info!(
                "host_start: host pid={} exited {status} after {:?} before ready",
                host.pid,
                start.elapsed()
            );
            return Err(early_exit_message(status, profile_dir));
        }
        let probe_deadline = deadline.min(Instant::now() + crate::rpc::DEFAULT_TIMEOUT);
        if let Some(count) = query_ready_status(socket_path, profile_dir, probe_deadline) {
            log::info!(
                "host_start: ready in {:?}, pane_count={count}",
                start.elapsed()
            );
            return Ok(count);
        }
        std::thread::sleep(
            Duration::from_millis(200).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    log::error!("host_start: readiness timeout after {:?}", start.elapsed());
    Err(format!(
        "timed out after {timeout:?} waiting for Plexi host to become ready"
    ))
}

/// Write one spawn-queue JSON file for `spec`, matching the schema
/// `open.rs`'s fallback (no-`PLEXI_SOCKET`) spawn path writes and
/// `drain_spawn_queue` reads: `type_id`, `args`, `layout`, `cwd`.
fn seed_pane(queue_dir: &Path, index: usize, spec: &PaneSpec) -> Result<PathBuf, String> {
    let layout = placement_to_layout(spec)?;
    let args: Vec<String> = spec.cmd.clone().into_iter().collect();
    let payload = serde_json::json!({
        "type_id": "terminal",
        "args": args,
        "layout": layout,
        "cwd": spec.cwd,
        "origin": "host start",
        "queued_at_ms": crate::cli::spawn_queued_at_ms(),
    });
    let id = crate::platform::clock::now_nanos();
    let file = queue_dir.join(format!("{id}-{index}.json"));
    std::fs::write(&file, payload.to_string())
        .map_err(|e| format!("could not write spawn-queue file {file:?}: {e}"))?;
    log::info!(
        "host_start: seeded pane index={index} type_id=terminal cwd={:?} cmd_present={} placement={layout}",
        spec.cwd,
        spec.cmd.is_some()
    );
    Ok(file)
}

/// Collect the ordered pane list from `--layout <file>` (its `[[pane]]`
/// tables first) followed by repeated `--pane` flags in the order given on
/// the command line.
fn collect_pane_specs(
    layout_file: Option<&str>,
    panes: &[String],
) -> Result<Vec<PaneSpec>, String> {
    let mut specs = Vec::new();
    if let Some(path) = layout_file {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("could not read layout file {path:?}: {e}"))?;
        let layout: LayoutFile = toml::from_str(&content)
            .map_err(|e| format!("could not parse layout file {path:?}: {e}"))?;
        specs.extend(layout.pane);
    }
    for raw in panes {
        specs.push(parse_pane_flag(raw)?);
    }
    Ok(specs)
}

/// Launches this channel's plugin bundle detached (survives the CLI process
/// exiting), seeds any declared panes via the spawn-queue before launch, and
/// blocks until a `notify.sock` round trip confirms the host is ready (or the
/// timeout elapses). Errors non-zero if a host for this channel is already
/// running.
pub fn host_start_cli(
    layout_file: Option<&str>,
    panes: &[String],
    timeout_secs: Option<u64>,
    ephemeral: bool,
    background: bool,
) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.unwrap_or(15));
    let specs = match collect_pane_specs(layout_file, panes) {
        Ok(s) => s,
        Err(e) => {
            log::error!("host_start: {e}");
            eprintln!("error: {e}");
            return 1;
        }
    };
    // Validate every spec's placement before writing anything to the
    // spawn-queue. Codex review (attempt 1 fix) flagged that writing specs
    // one at a time let an earlier valid pane's JSON file survive a later
    // spec's validation failure — the next unrelated `host start` (or any
    // `plexi` launch) would then drain and open that stale, half-seeded
    // layout. Fail the whole batch atomically instead.
    for spec in &specs {
        if let Err(e) = placement_to_layout(spec) {
            log::error!("host_start: {e}");
            eprintln!("error: {e}");
            return 1;
        }
    }

    let target = match cli_host_target() {
        Ok(target) => target,
        Err(code) => return code,
    };
    let (bundle_path, binary_path) = resolve_channel_paths();
    let socket_path = target.socket();
    log::info!(
        "host_start: socket={socket_path:?} pane_count={}",
        specs.len()
    );

    if matches!(
        probe_notify_socket(
            &socket_path,
            deadline.saturating_duration_since(Instant::now())
        ),
        RunningState::Running
    ) {
        log::warn!("host_start: endpoint already held socket={socket_path:?}");
        eprintln!(
            "error: a Plexi host for this channel is already running or busy (socket {})",
            socket_path.display()
        );
        let running = running_build_info_in(&target.dir);
        let installed = installed_identity();
        for line in host_identity_lines(
            running.as_ref(),
            installed.as_ref().map(|(t, b)| (t.as_str(), b.as_str())),
            &restart_hint(&target),
        ) {
            eprintln!("{line}");
        }
        return 1;
    }

    // The host refuses the same profile at launch; checking here names the
    // reset on this terminal instead of an early-exit notice.
    if let Err(refusal) = crate::config::profile_format::check(&target.dir) {
        log::info!("host_start: refused, profile format: {refusal}");
        eprintln!("error: {refusal}");
        return 1;
    }
    if !bundle_path.exists() {
        log::error!("host_start: bundle not found at {bundle_path:?}");
        eprintln!(
            "error: Plexi is not installed for this channel (expected {})",
            bundle_path.display()
        );
        return 1;
    }
    if !binary_path.exists() {
        log::error!("host_start: binary not found at {binary_path:?}");
        eprintln!(
            "error: Plexi binary missing inside bundle (expected {})",
            binary_path.display()
        );
        return 1;
    }

    let queue_dir = target.spawn_queue();
    if let Err(e) = std::fs::create_dir_all(&queue_dir) {
        log::error!("host_start: could not create spawn-queue dir {queue_dir:?}: {e}");
        eprintln!("error: could not create spawn queue: {e}");
        return 1;
    }
    let mut seeded_files = Vec::with_capacity(specs.len());
    for (i, spec) in specs.iter().enumerate() {
        match seed_pane(&queue_dir, i, spec) {
            Ok(file) => seeded_files.push(file),
            Err(e) => {
                log::error!(
                    "host_start: {e} — removing {} already-seeded file(s)",
                    seeded_files.len()
                );
                for f in &seeded_files {
                    let _ = std::fs::remove_file(f);
                }
                eprintln!("error: {e}");
                return 1;
            }
        }
    }

    let parent_env: HostEnv = crate::host::env::vars()
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    let child_env = host_child_env(
        parent_env.clone(),
        target.channel.as_deref(),
        ephemeral,
        background,
    );
    let dropped = dropped_names(&parent_env, &child_env);
    log::info!(
        "host_start: child env constructed — {} vars retained, {} dropped {dropped:?}, PLEXI_CHANNEL={:?}, profile={:?}, ephemeral={ephemeral}, background={background}",
        child_env.len(),
        dropped.len(),
        target.channel,
        target.profile
    );

    if Instant::now() >= deadline {
        eprintln!("error: host start deadline expired before launch");
        return 1;
    }
    let mut host = match spawn_detached_host(&binary_path, &target.profile_args(), &child_env) {
        Ok(host) => host,
        Err(e) => {
            log::error!("host_start: spawn failed for {binary_path:?}: {e}");
            eprintln!("error: could not launch Plexi: {e}");
            return 1;
        }
    };
    log::info!("host_start: process spawned pid={} detached=true", host.pid);
    let timeout = deadline.saturating_duration_since(Instant::now());
    match wait_for_ready(&socket_path, timeout, &target.dir, &mut host) {
        Ok(count) => {
            println!(
                "Plexi host started (pid {}), {count} pane(s) ready.",
                host.pid
            );
            0
        }
        Err(e) => {
            log::error!("host_start: {e}");
            eprintln!("error: {e}");
            1
        }
    }
}

/// Detach the spawned host from this terminal so closing the terminal — or
/// Ctrl-C in it — does not take the host down with it.
///
/// Unix: `setsid()` between fork and exec puts the child in its own session,
/// with no controlling terminal.
#[cfg(unix)]
fn detach_from_terminal(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: the pre_exec closure only calls libc::setsid(), an
    // async-signal-safe syscall, between fork and exec — no allocation, no
    // locking, no access to the parent's heap state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Detach a restart coordinator twice and report the grandchild PID before it
/// execs. The first child creates a new session, then exits after forking the
/// process that will actually exec the coordinator.
#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "detached: the restart coordinator must outlive this CLI"
)]
fn detach_restart_coordinator(cmd: &mut std::process::Command, report_fd: libc::c_int) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: this runs after fork and before exec. `setsid`, `fork`, `write`,
    // `close`, and `_exit` are async-signal-safe POSIX calls and work on macOS
    // as well as Linux. The grandchild retains the exec path supplied by Command.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => {
                    let pid = (libc::getpid() as u32).to_ne_bytes();
                    if libc::write(report_fd, pid.as_ptr().cast(), pid.len())
                        != pid.len() as libc::ssize_t
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    libc::close(report_fd);
                    Ok(())
                }
                _ => {
                    libc::close(report_fd);
                    libc::_exit(0)
                }
            }
        });
    }
}

/// Spawn the coordinator through the same setsid-plus-double-fork path used
/// by caller-host restarts. The pipe reports the grandchild PID and lets this
/// process reap the short-lived intermediate child.
#[cfg(unix)]
pub(crate) fn spawn_restart_coordinator(
    command: &mut std::process::Command,
) -> std::io::Result<u32> {
    let mut fds = [0; 2];
    // SAFETY: `fds` is valid writable storage for the two pipe descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let read_fd = fds[0];
    let write_fd = fds[1];
    detach_restart_coordinator(command, write_fd);
    let mut intermediate = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            // SAFETY: these descriptors were created by this function.
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
            return Err(error);
        }
    };
    // The child has its own descriptor after fork; close this copy before
    // waiting so a failure cannot make the read appear permanently open.
    // SAFETY: this descriptor belongs to this process.
    unsafe {
        libc::close(write_fd);
    }
    let mut pid = [0_u8; std::mem::size_of::<u32>()];
    // SAFETY: `pid` is writable for exactly the requested byte count.
    let read = unsafe { libc::read(read_fd, pid.as_mut_ptr().cast(), pid.len()) };
    // SAFETY: this descriptor belongs to this process.
    unsafe {
        libc::close(read_fd);
    }
    intermediate.wait()?;
    if read != pid.len() as libc::ssize_t {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "restart coordinator did not report its grandchild pid",
        ));
    }
    Ok(u32::from_ne_bytes(pid))
}

#[cfg(windows)]
pub(crate) fn spawn_restart_coordinator(
    command: &mut std::process::Command,
) -> std::io::Result<u32> {
    command.spawn().map(|child| child.id())
}

#[cfg(unix)]
fn spawn_detached_host(
    binary: &Path,
    args: &[String],
    child_env: &[(OsString, OsString)],
) -> std::io::Result<LaunchedHost> {
    let mut cmd = crate::host::env::command(binary);
    cmd.args(args)
        .env_clear()
        .envs(child_env.iter().cloned())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    detach_from_terminal(&mut cmd);
    cmd.spawn().map(LaunchedHost::from_child)
}

#[cfg(windows)]
fn spawn_detached_host(
    binary: &Path,
    args: &[String],
    child_env: &[(OsString, OsString)],
) -> std::io::Result<LaunchedHost> {
    windows_launch::spawn(binary, args, child_env).map(|pid| LaunchedHost { pid })
}

fn shutdown_complete(pid: Option<u32>, socket_path: &Path) -> bool {
    if let Some(pid) = pid {
        // A restart can bind the same endpoint before this caller polls again.
        // Confirm this process's exit without unlinking its replacement's socket.
        return !plexi_distribution::transaction::process_alive(pid);
    }
    #[cfg(unix)]
    if std::fs::symlink_metadata(socket_path)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        // An absent socket is stopped even when its path exceeds sockaddr_un's
        // length limit (connect would report InvalidInput instead of NotFound).
        return true;
    }
    matches!(
        super::send_line_to_socket(socket_path, b"", Duration::from_millis(100)),
        Err(super::SocketTransportError::Connect(error))
            if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused)
    )
}

/// Uninstall must not delete a profile while a host can still write to it.
/// `target` is validated, so the shutdown cannot route into another profile.
pub(crate) fn stop_for_uninstall(target: &HostTarget) -> Result<(), String> {
    let socket = target.socket();
    let pid = running_build_info_in(&target.dir)
        .as_ref()
        .and_then(reported_pid)
        .or_else(|| detect_pid(&socket));
    if shutdown_complete(pid, &socket) {
        return Ok(());
    }
    let outcome = host_stop_in(&target.dir, target.channel.clone());
    if let Some(warning) = uninstall_stop_step(&outcome)? {
        log::warn!("uninstall: {warning}");
        eprintln!("warning: {warning}");
    }
    let deadline = Instant::now() + Duration::from_secs(35);
    while !shutdown_complete(pid, &socket) {
        if Instant::now() >= deadline {
            return Err("channel host has not exited; no uninstall data was removed".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Uninstall needs the host gone, not a clean exit: a host that stopped
/// unclean continues with a warning; only a host that did not stop aborts.
fn uninstall_stop_step(outcome: &StopOutcome) -> Result<Option<String>, String> {
    match outcome {
        StopOutcome::Failed(why) => Err(format!(
            "could not stop the channel host before uninstall: {why}"
        )),
        StopOutcome::StoppedUnclean(why) => {
            Ok(Some(format!("the channel host stopped, but {why}")))
        }
        StopOutcome::TerminationSent(_) => Ok(Some(
            "the channel host did not answer; a termination signal was sent but it may still be running"
                .to_string(),
        )),
        StopOutcome::TerminationRequested(_) => Ok(Some(
            "the channel host did not answer and was terminated; its workspace may not have been saved"
                .to_string(),
        )),
        _ => Ok(None),
    }
}

#[cfg(test)]
#[test]
fn uninstall_continues_when_the_host_stopped_unclean() {
    let unclean = StopOutcome::StoppedUnclean("the workspace was not saved".into());
    assert_eq!(
        uninstall_stop_step(&unclean),
        Ok(Some(
            "the channel host stopped, but the workspace was not saved".to_string()
        ))
    );
    assert_eq!(uninstall_stop_step(&StopOutcome::Clean), Ok(None));
    assert!(uninstall_stop_step(&StopOutcome::Failed("no".into())).is_err());
}

#[cfg(all(test, unix))]
#[test]
fn uninstall_accepts_absent_socket_beyond_unix_path_limit() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("x".repeat(120)).join("notify.sock");
    assert!(shutdown_complete(None, &socket));
}

/// Build the independently reparented restart coordinator with precisely the
/// environment a normal `host start` would inherit. In particular, it cannot
/// carry the old host's cleanup marker or a pane identity into the quit sweep.
pub(crate) fn restart_coordinator_env(parent_env: HostEnv, channel: Option<&str>) -> HostEnv {
    filter_child_env(parent_env, channel)
}

fn restart_coordinator_command(
    exe: &Path,
    parent_env: HostEnv,
    target: &HostTarget,
    old_pid: u32,
    stop: IpcStream,
) -> std::process::Command {
    let mut command = crate::host::env::command(exe);
    command
        .args(["host", "restart", "--after-pid"])
        .arg(old_pid.to_string())
        .args(target.profile_args())
        .env_clear()
        .envs(restart_coordinator_env(
            parent_env,
            target.channel.as_deref(),
        ))
        .stdin(ipc::into_child_stdin(stop))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
}

pub fn host_restart_cli(yes: bool, json: bool, after_pid: Option<NonZeroU32>) -> i32 {
    let target = match cli_host_target() {
        Ok(target) => target,
        Err(code) => return code,
    };
    if let Some(pid) = after_pid {
        let stop = match ipc::inherited_stdin() {
            Ok(stop) => Some(stop),
            Err(error) => {
                log::warn!(
                    "host_restart: no stop connection, a cancelled stop goes unseen: {error}"
                );
                None
            }
        };
        return restart_after_stop(
            &target.socket(),
            Some(pid.get()),
            stop,
            RESTART_EXIT_LIMIT,
            || start_restarted_host(&target, json),
        );
    }
    let socket = target.socket();
    // Settled once at startup against this target's endpoint identity.
    let own_host = match super::caller_relation() {
        Some(super::CallerRelation::Same) => true,
        Some(super::CallerRelation::Unknown) => {
            log::error!("host_restart: refused, caller pane's host is unknown socket={socket:?}");
            eprintln!(
                "error: cannot tell whether this pane belongs to the host at {}; restart it from outside a Plexi pane",
                socket.display()
            );
            return 1;
        }
        Some(super::CallerRelation::Different) | None => false,
    };
    if own_host && !yes {
        eprintln!(
            "error: restarting this host will close this pane. Run `{}` to confirm.",
            target.command_line(&crate::config::current_exe_basename(), "host restart --yes")
        );
        return 1;
    }
    if own_host {
        match restart_from_pane(
            || {
                crate::rpc::open_request_stream(
                    &target.dir,
                    serde_json::json!({"type": "shutdown_for_restart"}),
                    "host-restart",
                    crate::rpc::DEFAULT_TIMEOUT,
                )
            },
            |old_pid, stop| {
                let exe = std::env::current_exe()?;
                let parent_env: HostEnv = crate::host::env::vars()
                    .into_iter()
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect();
                let dropped = dropped_names(
                    &parent_env,
                    &restart_coordinator_env(parent_env.clone(), target.channel.as_deref()),
                );
                log::info!(
                    "host_restart: coordinator env constructed — {} dropped {dropped:?}",
                    dropped.len()
                );
                let mut child = restart_coordinator_command(
                    &exe,
                    parent_env,
                    &target,
                    old_pid,
                    stop,
                );
                spawn_restart_coordinator(&mut child)
            },
        ) {
            Ok(coordinator_pid) => {
                log::info!(
                    "host_restart: detached coordinator pid={} caller pane will close",
                    coordinator_pid
                );
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"restarting": true, "coordinator_pid": coordinator_pid})
                    );
                } else {
                    println!("Restarting; this pane will close. The saved workspace will restore.");
                }
                return 0;
            }
            Err(error) => {
                log::error!("host_restart: restart handoff failed: {error}");
                eprintln!("error: {error}");
                return 1;
            }
        }
    }
    let pid = running_build_info_in(&target.dir)
        .as_ref()
        .and_then(reported_pid)
        .or_else(|| detect_pid(&socket));
    if !shutdown_complete(pid, &socket) {
        let stopped = stop_host(
            &target.dir,
            target.channel.clone(),
            &socket,
            pid,
            HOST_STOP_REPLY_TIMEOUT,
        );
        match restart_stop_step(&stopped) {
            Ok(Some(warning)) => {
                log::warn!("host_restart: old host stop reported: {warning}");
                eprintln!("warning: {warning}");
            }
            Ok(None) => {}
            Err(refusal) => {
                log::info!("host_restart: old host stop failed: {refusal}");
                eprintln!("error: {refusal}");
                return 1;
            }
        }
        return restart_after_stop(&socket, pid, None, RESTART_EXIT_LIMIT, || {
            start_restarted_host(&target, json)
        });
    }
    if !json {
        println!("not running; starting");
    }
    start_restarted_host(&target, json)
}

/// How long a restart waits for the old host to exit.
const RESTART_EXIT_LIMIT: Duration = Duration::from_secs(35);

/// Run `relaunch` once the old host exits. `stop` is the connection on which
/// the host accepted the stop; a cancellation on it ends the restart, so the
/// relaunch cannot follow a later, unrelated exit.
pub(crate) fn restart_after_stop(
    socket: &Path,
    pid: Option<u32>,
    mut stop: Option<IpcStream>,
    limit: Duration,
    relaunch: impl FnOnce() -> i32,
) -> i32 {
    let started = Instant::now();
    log::info!("host_restart: waiting old_pid={pid:?}");
    if let Some(Err(error)) = stop
        .as_ref()
        .map(|stop| stop.set_read_timeout(Some(Duration::from_millis(10))))
    {
        // macOS rejects this once the host has closed; reads then end at once.
        log::debug!("host_restart: could not set stop connection timeout: {error}");
    }
    loop {
        // Sampled before the read: an exited host can send nothing more.
        let exited = shutdown_complete(pid, socket);
        if stop_cancelled(&mut stop) {
            log::info!(
                "host_restart: the host cancelled the stop; not relaunching old_pid={pid:?}"
            );
            eprintln!("error: the host cancelled the stop; restart aborted");
            return 1;
        }
        if exited {
            break;
        }
        if started.elapsed() >= limit {
            log::error!("host_restart: old host did not exit before deadline old_pid={pid:?}");
            eprintln!("error: previous host has not exited; restart aborted");
            return 1;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    log::info!(
        "host_restart: old host exited after {}ms old_pid={pid:?}",
        started.elapsed().as_millis()
    );
    relaunch()
}

/// Whether the host has cancelled the stop it accepted. A connection that ends
/// or fails is dropped from `stop`: the old host's exit decides from there.
fn stop_cancelled(stop: &mut Option<IpcStream>) -> bool {
    let Some(stream) = stop else {
        return false;
    };
    let mut byte = [0];
    match stream.read(&mut byte) {
        Ok(1) if byte == crate::rpc::RESTART_CANCELLED => return true,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::Interrupted
            ) => {}
        Ok(0) => {
            log::info!("host_restart: stop connection closed; waiting for the old host to exit");
            *stop = None;
        }
        Ok(_) => {
            log::warn!("host_restart: unexpected byte {byte:?} on the stop connection");
            *stop = None;
        }
        Err(error) => {
            log::warn!("host_restart: stop connection failed: {error}");
            *stop = None;
        }
    }
    false
}

fn start_restarted_host(target: &HostTarget, json: bool) -> i32 {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            eprintln!("error: locate restart executable: {error}");
            return 1;
        }
    };
    // Reuse the public start handler without seed panes; capture its human output for JSON callers.
    log::info!("host_restart: starting");
    match run_host_step(&exe, "start", target, HOST_STEP_LIMIT) {
        Ok(exited) if exited.status.success() => {
            let new_pid = running_build_info_in(&target.dir)
                .as_ref()
                .and_then(reported_pid);
            log::info!("host_restart: started new_pid={new_pid:?}");
            host_status_cli(json)
        }
        Ok(exited) => {
            log::error!(
                "host_restart: start failed status={} stderr={}",
                exited.status,
                String::from_utf8_lossy(&exited.output.stderr).trim()
            );
            eprintln!("{}", String::from_utf8_lossy(&exited.output.stderr));
            1
        }
        Err(error) => {
            log::error!("host_restart: start failed: {error}");
            eprintln!("error: host start: {error}");
            1
        }
    }
}

fn restart_from_pane(
    request_stop: impl FnOnce() -> std::io::Result<IpcStream>,
    spawn: impl FnOnce(u32, IpcStream) -> std::io::Result<u32>,
) -> std::io::Result<u32> {
    let stream = request_stop()?;
    // macOS can reject this on a peer that has already sent its refusal and closed.
    if let Err(error) = stream.set_read_timeout(Some(crate::rpc::DEFAULT_TIMEOUT)) {
        log::debug!("host_restart: could not set acceptance reply timeout: {error}");
    }
    let mut stream = BufReader::new(stream);
    let mut reply = String::new();
    stream.read_line(&mut reply)?;
    let reply = match HostReply::decode(Ok(reply)) {
        HostReply::Payload(reply) => reply,
        HostReply::Refused(refusal) => {
            return Err(std::io::Error::other(format!(
                "the host refused to stop: {}", refusal.coded_reason()
            )));
        }
        HostReply::Transport(error) => {
            return Err(std::io::Error::other(format!(
                "could not get restart acceptance: {error}. Run host restart from outside this pane"
            )));
        }
    };
    let old_pid = serde_json::from_str::<serde_json::Value>(&reply)
        .ok()
        .filter(super::reply::acknowledged)
        .and_then(|reply| reported_pid(&reply))
        .ok_or_else(|| std::io::Error::other("the host did not acknowledge the restart stop"))?;
    // Anything after the acceptance would be lost to the coordinator.
    if !stream.buffer().is_empty() {
        return Err(std::io::Error::other("the host cancelled the restart stop"));
    }
    let mut stream = stream.into_inner();
    let coordinator_pid = spawn(old_pid, stream.try_clone()?)?;
    stream.write_all(&crate::rpc::RESTART_READY)?;
    stream.flush()?;
    Ok(coordinator_pid)
}

#[cfg(all(test, unix))]
#[test]
fn pane_restart_returns_stop_refusal_before_detaching() {
    let (client, mut host) = IpcStream::pair().unwrap();
    host.write_all(br#"{"ok":false,"error_code":"unsaved_editor_changes","error":"Save or discard the changes in the editor for draft.md before stopping the host"}"#)
        .unwrap();
    drop(host);
    let error = restart_from_pane(|| Ok(client), |_, _| Ok(123))
        .expect_err("dirty editor must prevent a detached restart");
    assert!(error.to_string().contains("Save or discard"), "{error}");
    assert!(error.to_string().contains("draft.md"), "{error}");
}

/// Stint 1789: the coordinator holds the connection the stop was accepted on,
/// so a cancellation reaches it after the restarting CLI has gone.
#[cfg(all(test, unix))]
#[test]
fn a_detached_coordinator_hears_the_host_cancel_after_the_cli_exits() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("coordinator");
    let heard = dir.path().join("heard");
    let script = format!(
        "#!/bin/sh\n/usr/bin/head -c 1 > '{0}.tmp'\n/bin/mv '{0}.tmp' '{0}'\n",
        heard.display()
    );
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let target = HostTarget::resolve(None, None, dir.path());
    let (client, mut host) = IpcStream::pair().unwrap();
    host.write_all(b"{\"ok\":true,\"pid\":42}\n").unwrap();
    restart_from_pane(
        || Ok(client),
        |old_pid, stop| {
            let mut command = restart_coordinator_command(&exe, Vec::new(), &target, old_pid, stop);
            spawn_restart_coordinator(&mut command)
        },
    )
    .unwrap();
    let mut ready = [0];
    host.read_exact(&mut ready).unwrap();
    assert_eq!(ready, crate::rpc::RESTART_READY);

    host.write_all(&crate::rpc::RESTART_CANCELLED).unwrap();
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
    while !heard.exists() {
        assert!(Instant::now() < deadline, "the coordinator heard nothing");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        std::fs::read(&heard).unwrap(),
        crate::rpc::RESTART_CANCELLED
    );
}

#[cfg(all(test, unix))]
#[test]
fn a_stop_cancelled_before_detaching_spawns_no_coordinator() {
    let (client, mut host) = IpcStream::pair().unwrap();
    host.write_all(b"{\"ok\":true,\"pid\":42}\n").unwrap();
    host.write_all(&crate::rpc::RESTART_CANCELLED).unwrap();
    drop(host);
    let error = restart_from_pane(|| Ok(client), |_, _| panic!("must not detach"))
        .expect_err("a cancelled stop must not restart");
    assert!(error.to_string().contains("cancelled"), "{error}");
}

/// Outer deadline for the start helper, beyond its readiness wait.
const HOST_STEP_LIMIT: Duration = Duration::from_secs(60);

/// Run `exe host <step>` against `target` as a restart step, bounded by
/// `limit`. Any exit code is Ok: the caller reads it.
fn run_host_step(
    exe: &Path,
    step: &str,
    target: &HostTarget,
    limit: Duration,
) -> Result<plexi_distribution::bounded::Exited, plexi_distribution::bounded::RunError> {
    crate::host::env::helper(exe)
        .args(["host", step])
        .args(target.profile_args())
        .run_any_exit(&format!("host {step}"), limit)
}

fn restart_stop_step(outcome: &StopOutcome) -> Result<Option<String>, &str> {
    match outcome {
        StopOutcome::Failed(why) => Err(why),
        StopOutcome::StoppedUnclean(_)
        | StopOutcome::TerminationRequested(_)
        | StopOutcome::TerminationSent(_) => Ok(Some(outcome.message())),
        StopOutcome::Clean | StopOutcome::StoppedUnknown | StopOutcome::NotRunning => Ok(None),
    }
}

#[cfg(test)]
#[test]
fn restart_reports_an_unclean_stop_as_a_warning() {
    let outcome = StopOutcome::StoppedUnclean("the workspace was not saved".into());
    let warning = restart_stop_step(&outcome).unwrap().expect("an unclean stop warns");
    assert!(warning.starts_with("Plexi host stopped, but"), "{warning}");
    assert_eq!(restart_stop_step(&StopOutcome::Clean), Ok(None));
}

/// Stint 1610: a restart step that hangs is stopped at its limit and reported
/// as an error, so `host restart` never waits on it forever.
#[cfg(all(test, unix))]
#[test]
fn a_hung_restart_step_is_stopped_at_its_limit() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("hung-plexi");
    std::fs::write(&exe, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let started = Instant::now();
    let target = HostTarget::resolve(None, None, dir.path());
    let error = run_host_step(&exe, "start", &target, Duration::from_millis(300)).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10), "{error}");
    assert!(
        matches!(
            error,
            plexi_distribution::bounded::RunError::TimedOut { .. }
        ),
        "{error}"
    );
}

/// `plexi host stop` — clean shutdown request over `notify.sock` first
/// (`HostRequest::Shutdown`), falling back to `kill -TERM <pid>` (pid via
/// host lock) if the socket does not confirm exit within a short timeout.
pub fn host_stop_cli() -> i32 {
    let target = match cli_host_target() {
        Ok(target) => target,
        Err(code) => return code,
    };
    host_stop_cli_in(&target.dir, target.channel)
}

fn host_stop_cli_in(profile: &Path, channel: Option<String>) -> i32 {
    let outcome = host_stop_in(profile, channel);
    outcome.emit();
    outcome.exit_code()
}

/// What stopping a host came to (stint 1430). Callers that only need the host
/// gone (`host restart`, uninstall) treat an unclean stop as a warning; only
/// `host stop` itself turns it into a non-zero status.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    /// The host answered status 0 and exited.
    Clean,
    /// The host exited but said why it was not clean.
    StoppedUnclean(String),
    /// The host exited without answering (a build from before the reply).
    StoppedUnknown,
    /// No answer and still running: the host was terminated and seen gone,
    /// so whatever it had not saved is lost. Never a success (stint 1540).
    TerminationRequested(u32),
    /// No answer; termination signals were sent but the process was not
    /// seen to end within `TERMINATION_WAIT`. It may still be running.
    TerminationSent(u32),
    /// No host was running for this channel.
    NotRunning,
    /// The host could not be stopped.
    Failed(String),
}

impl StopOutcome {
    fn exit_code(&self) -> i32 {
        match self {
            Self::Clean | Self::StoppedUnknown => 0,
            Self::StoppedUnclean(_)
            | Self::TerminationRequested(_)
            | Self::TerminationSent(_)
            | Self::NotRunning
            | Self::Failed(_) => 1,
        }
    }

    /// The line `host stop` prints for this outcome.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Clean => "Plexi host stopped (clean shutdown).".to_string(),
            Self::StoppedUnclean(why) => format!("Plexi host stopped, but {why}."),
            Self::StoppedUnknown => "Plexi host stopped (exit status unknown).".to_string(),
            Self::TerminationRequested(pid) => format!(
                "Plexi host (pid {pid}) did not answer and was terminated; \
                 its workspace may not have been saved."
            ),
            Self::TerminationSent(pid) => format!(
                "Plexi host (pid {pid}) did not answer; a termination signal was sent \
                 but the process may still be running."
            ),
            Self::NotRunning => "no Plexi host is running for this channel".to_string(),
            Self::Failed(why) => why.clone(),
        }
    }

    fn emit(&self) {
        if self.exit_code() == 0 {
            host_stop_stdout(&self.message());
        } else {
            log::error!("host_stop: {}", self.message());
            eprintln!("error: {}", self.message());
        }
    }
}

pub(crate) fn host_stop_in(profile: &Path, channel: Option<String>) -> StopOutcome {
    host_stop_waiting(profile, channel, HOST_STOP_REPLY_TIMEOUT)
}

/// `host_stop_in` with the reply wait named, so a test can use a short one.
fn host_stop_waiting(
    profile: &Path,
    channel: Option<String>,
    reply_timeout: Duration,
) -> StopOutcome {
    let socket_path = endpoint_in(profile);
    let pid = running_build_info_in(profile)
        .as_ref()
        .and_then(reported_pid)
        .or_else(|| detect_pid(&socket_path));
    stop_host(profile, channel, &socket_path, pid, reply_timeout)
}

fn stop_host(
    profile: &Path,
    channel: Option<String>,
    socket_path: &Path,
    pid: Option<u32>,
    reply_timeout: Duration,
) -> StopOutcome {
    log::info!("host_stop: channel={channel:?} socket={socket_path:?} pid={pid:?}");

    // The host answers on this connection just before it exits, with its
    // real outcome (stint 1430). A host from before that change closes the
    // connection without a word when it exits. An explicit refusal ends the
    // request before the process fallback.
    let grace = match crate::rpc::request_on_stream(
        profile,
        serde_json::json!({ "type": "shutdown" }),
        "host-stop",
        reply_timeout,
    ) {
        Ok(crate::rpc::StreamReply::Json(value)) => {
            match HostReply::decode(Ok(value.to_string())) {
                HostReply::Payload(_) if super::reply::acknowledged(&value) => {
                    log::info!("host_stop: host replied {value}");
                    wait_for_shutdown(pid, socket_path, Duration::from_secs(5));
                    return stop_outcome_from_reply(&value);
                }
                HostReply::Refused(refusal) => {
                    return StopOutcome::Failed(format!(
                        "the host refused to stop: {}", refusal.coded_reason()
                    ));
                }
                _ => Duration::ZERO,
            }
        }
        Ok(crate::rpc::StreamReply::Closed) => {
            log::info!("host_stop: host closed the connection without a reply");
            Duration::from_secs(5)
        }
        Err(e) => {
            log::warn!("host_stop: no shutdown reply from {socket_path:?}: {e}");
            Duration::ZERO
        }
    };
    if pid.is_some() && wait_for_shutdown(pid, socket_path, grace) {
        log::info!("host_stop: original pid={pid:?} stopped without a reply");
        return StopOutcome::StoppedUnknown;
    }

    let Some(pid) = pid else {
        log::error!("host_stop: no host running for this channel (no pid, socket {socket_path:?})");
        return StopOutcome::NotRunning;
    };
    if shutdown_complete(Some(pid), socket_path) {
        return StopOutcome::StoppedUnknown;
    }
    clean_panes_after_socket_failure(profile, pid);
    match terminate_host_process(pid) {
        Ok(Termination::Gone) => {
            log::info!("host_stop: terminated pid={pid}");
            StopOutcome::TerminationRequested(pid)
        }
        Ok(Termination::StillRunning) => {
            log::error!(
                "host_stop: pid={pid} was signalled but not seen to end within {}ms",
                TERMINATION_WAIT.as_millis()
            );
            StopOutcome::TerminationSent(pid)
        }
        Err(e) => {
            log::error!("host_stop: could not terminate pid={pid}: {e}");
            StopOutcome::Failed(format!("could not terminate process {pid}: {e}"))
        }
    }
}

/// How long `host stop` waits for the host's exit reply: the quit flow's
/// final save plus the pane grace (`ExitReason::HostStop`, 2s).
const HOST_STOP_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// Poll until the host process and its socket are gone, up to `limit`.
fn wait_for_shutdown(pid: Option<u32>, socket_path: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if shutdown_complete(pid, socket_path) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The outcome a host's exit reply describes (`stop_reply` in
/// `src/app/quit.rs`). Status 0 is clean; anything else names what was not.
fn stop_outcome_from_reply(reply: &serde_json::Value) -> StopOutcome {
    let status = reply
        .get("status")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(-1);
    if status == 0 {
        return StopOutcome::Clean;
    }
    let mut problems = Vec::new();
    if reply.get("workspace").and_then(serde_json::Value::as_str) == Some("unsaved") {
        problems.push(
            "the workspace was not saved; the existing workspace file was left as it was"
                .to_string(),
        );
    }
    match reply
        .get("remaining_processes")
        .and_then(serde_json::Value::as_u64)
    {
        Some(0) | None => {}
        Some(n) => problems.push(format!("{n} pane process(es) were still running")),
    }
    if reply
        .get("socket_released")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
    {
        problems.push("its command socket could not be released".to_string());
    }
    if problems.is_empty() {
        problems.push(format!("it exited with status {status}"));
    }
    StopOutcome::StoppedUnclean(problems.join("; "))
}

fn host_stop_stdout(message: &str) {
    if let Err(error) = writeln!(std::io::stdout(), "{message}") {
        log::debug!("host_stop: could not write status to stdout: {error}");
    }
}

/// Holds ignored HUP and TERM dispositions only while the socket-failure
/// cleanup can signal the caller's marked pane shell.  The dispositions are
/// restored before `host stop` returns, including on every early error path.
#[cfg(unix)]
struct FallbackSignalGuard {
    previous: Vec<(libc::c_int, libc::sighandler_t)>,
}

#[cfg(unix)]
impl FallbackSignalGuard {
    fn ignore_hup_and_term() -> Self {
        let mut previous = Vec::new();
        for signal in [libc::SIGHUP, libc::SIGTERM] {
            // SAFETY: changing this CLI process's temporary disposition keeps
            // a marked parent shell from terminating its foreground job.
            let old = unsafe { libc::signal(signal, libc::SIG_IGN) };
            if old == libc::SIG_ERR {
                log::warn!(
                    "host_stop: could not ignore signal={signal}: {}",
                    std::io::Error::last_os_error()
                );
            } else {
                previous.push((signal, old));
            }
        }
        Self { previous }
    }
}

#[cfg(unix)]
impl Drop for FallbackSignalGuard {
    fn drop(&mut self) {
        for (signal, previous) in self.previous.drain(..) {
            // SAFETY: restores the disposition this CLI had immediately
            // before the bounded socket-failure cleanup.
            if unsafe { libc::signal(signal, previous) } == libc::SIG_ERR {
                log::warn!(
                    "host_stop: could not restore signal={signal}: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    }
}

#[cfg(not(unix))]
struct FallbackSignalGuard;

#[cfg(not(unix))]
impl FallbackSignalGuard {
    fn ignore_hup_and_term() -> Self {
        Self
    }
}

fn clean_panes_after_socket_failure(profile: &Path, pid: u32) {
    // A caller in one of this host's panes is itself downstream of the marker
    // sweep. Its shell can forward HUP/TERM to this foreground CLI, so keep it
    // alive long enough for the caller to reach `terminate_host_process`.
    let _fallback_signals = FallbackSignalGuard::ignore_hup_and_term();
    if let Some(marker) = crate::host::process_cleanup::recorded_session_marker(profile, pid) {
        let restored_roots = crate::host::process_cleanup::restore_pane_roots(profile, &marker);
        let report = crate::host::process_cleanup::stop_pane_processes_for_marker(
            &marker,
            Duration::from_secs(2),
        );
        log::info!(
            "host_stop: socket fallback restored_roots={restored_roots} cleaned groups={} escalated={} tmux_ms={} total_ms={}",
            report.groups,
            report.escalated,
            report.tmux.as_millis(),
            (report.scan + report.signal + report.grace_waited + report.kill + report.tmux).as_millis()
        );
    } else {
        log::warn!(
            "host_stop: no matching pane session marker for pid={pid}; skipping pane cleanup"
        );
    }
}

#[cfg(unix)]
fn terminate_host_process(pid: u32) -> std::io::Result<Termination> {
    signal_host_process(pid, libc::SIGTERM)?;
    if wait_for_pid_exit(pid, Duration::from_millis(250)) {
        return Ok(Termination::Gone);
    }
    signal_host_process(pid, libc::SIGKILL)?;
    if wait_for_pid_exit(pid, TERMINATION_WAIT) {
        Ok(Termination::Gone)
    } else {
        Ok(Termination::StillRunning)
    }
}

/// Whether `pid` ended within `bound`. The pid's start identity is not
/// checked here (a reused pid reads as still running); stint 1550 owns that.
#[cfg(unix)]
fn wait_for_pid_exit(pid: u32, bound: Duration) -> bool {
    let deadline = Instant::now() + bound;
    loop {
        if !host_pid_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn host_pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 observes only the exact, previously identified host pid.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return true;
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) | Some(libc::EPERM) => {
            log::debug!("host_stop: probe pid={pid} unavailable: {error}");
        }
        _ => log::warn!("host_stop: probe pid={pid} failed: {error}"),
    }
    false
}

#[cfg(unix)]
fn signal_host_process(pid: u32, signal: i32) -> std::io::Result<()> {
    // SAFETY: pid came from this channel's socket owner and is never a group.
    if unsafe { libc::kill(pid as libc::pid_t, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        // Already gone: the wait that follows sees that.
        Some(libc::ESRCH) => {
            log::debug!("host_stop: signal={signal} pid={pid} already gone: {error}");
            Ok(())
        }
        // Refused is a failure to stop, never a termination (stint 1540).
        _ => Err(error),
    }
}

#[cfg(windows)]
fn terminate_host_process(pid: u32) -> std::io::Result<Termination> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: scalar inputs and checked handle; only the recorded host is targeted.
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: OpenProcess returned a distinct owned handle, closed on every path.
    let _owned = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };
    // SAFETY: the owned handle remains valid for the operation.
    if unsafe { TerminateProcess(handle, 1) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        // Termination was initiated; its end is not observed here.
        Ok(Termination::StillRunning)
    }
}

/// What terminating an unanswering host achieved (stint 1540).
enum Termination {
    /// The process was seen to end.
    Gone,
    /// Signals were sent but the process was not seen to end in time.
    StillRunning,
}

/// How long `host stop` watches for a SIGKILLed host to end.
const TERMINATION_WAIT: Duration = Duration::from_secs(1);

fn reported_pid(info: &serde_json::Value) -> Option<u32> {
    let pid = u32::try_from(info.get("pid")?.as_u64()?).ok()?;
    (pid != 0).then_some(pid)
}

/// Query the running host independently of its profile markers or installed package.
pub(crate) fn running_build_info() -> Option<serde_json::Value> {
    match host_target() {
        Ok(target) => running_build_info_in(&target.dir),
        Err(error) => {
            log::warn!("host: build info not queried: {error}");
            None
        }
    }
}

/// [`running_build_info`] for the host of `profile`.
fn running_build_info_in(profile: &Path) -> Option<serde_json::Value> {
    let socket = endpoint_in(profile);
    let response_file = crate::rpc::response_file_in(profile, "host-build", "json");
    let request = plexi_protocol::HostRequest::GetBuildInfo {
        response_file: response_file.clone(),
    };
    let line = serde_json::to_string(&request).ok()?;
    super::send_line_to_socket(
        &socket,
        format!("{line}\n").as_bytes(),
        crate::rpc::DEFAULT_TIMEOUT,
    )
    .ok()?;
    let content = match super::poll_reply(&response_file, Some(crate::rpc::DEFAULT_TIMEOUT)) {
        HostReply::Payload(content) => content,
        HostReply::Refused(refusal) => {
            log::info!("host: build info refused: {}", refusal.coded_reason());
            return None;
        }
        HostReply::Transport(error) => {
            log::debug!("host: build info unavailable: {error}");
            return None;
        }
    };
    serde_json::from_str(&content).ok()
}

/// Human-readable running-vs-installed identity for `host status` and the
/// `host start` already-running path. Versions come from each binary's own
/// build info (version text, short commit, build id), never from profile
/// markers. Unavailable running identity is reported as unverified and an
/// unavailable installation separately. When the running build differs from
/// the installed package, the last line is the restart prompt. Never restarts
/// anything on its own.
pub(crate) fn host_identity_lines(
    running: Option<&serde_json::Value>,
    installed: Option<(&str, &str)>,
    stop_start: &str,
) -> Vec<String> {
    let field = |name: &str| {
        running
            .and_then(|r| r.get(name))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    };
    let running_build = field("build_id");
    let running_line = match running_build {
        Some(build) => {
            // Hosts older than `version_text` report only their tag.
            let text = field("version_text")
                .map(str::to_string)
                .unwrap_or_else(|| {
                    crate::distribution::generation_version_text(field("tag").unwrap_or(""), build)
                });
            format!("Running host: {text}, build {build}")
        }
        None => {
            log::info!("host_status: running build identity unverified");
            "Running host: unverified (build identity unavailable)".into()
        }
    };
    let installed_line = match installed {
        Some((tag, build)) => format!(
            "Installed:    {}, build {build}",
            crate::distribution::generation_version_text(tag, build)
        ),
        None => "Installed:    unavailable or unmanaged".into(),
    };
    let mut lines = vec![running_line, installed_line];
    if matches!((running_build, installed), (Some(running), Some((_, installed))) if running != installed)
    {
        lines.push(format!("The running host differs from the installed build. Restart it to use the installed build: {stop_start}"));
    }
    lines
}

fn installed_identity() -> Option<(String, String)> {
    let receipt = crate::distribution::installed().ok().flatten()?;
    Some((receipt.active.tag, receipt.active.build_id))
}

pub(crate) fn restart_hint(target: &HostTarget) -> String {
    target.command_line(&crate::config::current_exe_basename(), "host restart")
}

fn not_ready_host_message(pid: Option<u32>, socket_exists: bool, socket: &Path) -> String {
    if pid.is_some() || socket_exists {
        format!(
            "Plexi host readiness and running identity are unverified (pid {}, socket {})",
            pid.map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".into()),
            socket.display()
        )
    } else {
        format!("Plexi host is not running (socket {})", socket.display())
    }
}

/// CLI discovery follows the running host, or the next startup config when stopped.
pub(crate) fn plugin_mode_core_only() -> bool {
    running_build_info()
        .and_then(|v| v.get("core_only").and_then(serde_json::Value::as_bool))
        .unwrap_or_else(|| {
            crate::config::PlexiConfig::load()
                .core_only
                .unwrap_or(false)
        })
}

/// `plexi host status [--json]` — ready/not-ready, pane count, pid, socket path.
pub fn host_status_cli(json: bool) -> i32 {
    let target = match cli_host_target() {
        Ok(target) => target,
        Err(code) => return code,
    };
    let channel = &target.channel;
    let socket_path = target.socket();
    let pane_count = query_ready_status(
        &socket_path,
        &target.dir,
        Instant::now() + crate::rpc::DEFAULT_TIMEOUT,
    );
    let running = running_build_info_in(&target.dir);
    let pid = running
        .as_ref()
        .and_then(reported_pid)
        .or_else(|| detect_pid(&socket_path));
    let ready = pane_count.is_some();
    log::info!(
        "host_status: channel={channel:?} pid={pid:?} socket={socket_path:?} ready={ready} pane_count={pane_count:?}"
    );

    if json {
        let payload = serde_json::json!({
            "ready": ready,
            "cli": crate::distribution::build_info(),
            "core_only": running.as_ref().and_then(|v| v.get("core_only")).cloned(),
            "running": running,
            "installed": crate::distribution::installed().ok().flatten(),
            "pane_count": pane_count,
            "pid": pid,
            "socket": socket_path.to_string_lossy(),
        });
        println!("{payload}");
    } else if ready {
        println!(
            "Plexi host is running (pid {}), {} pane(s), socket {}",
            pid.map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            pane_count.unwrap_or(0),
            socket_path.display()
        );
        for line in host_identity_lines(
            running.as_ref(),
            installed_identity()
                .as_ref()
                .map(|(t, b)| (t.as_str(), b.as_str())),
            &restart_hint(&target),
        ) {
            println!("{line}");
        }
    } else {
        println!(
            "{}",
            not_ready_host_message(pid, socket_path.exists(), &socket_path)
        );
    }
    0
}

/// `plexi host log --source <tool> <message>` — write one info-level marker
/// line into the running host's channel log via `HostRequest::LogMarker`.
///
/// Like every `host` subcommand it talks to the channel's `notify.sock`
/// directly (derived from the running binary's own channel, see the module
/// doc) — never through `PLEXI_SOCKET`, which is absent when a release gate
/// runs from a plain terminal. Waits for the host's `{"ok":true}` ack so a
/// nonzero exit reliably means the marker did not land.
pub fn host_log_cli(source: &str, message: &str) -> i32 {
    let target = match cli_host_target() {
        Ok(target) => target,
        Err(code) => return code,
    };
    let channel = &target.channel;
    let profile_dir = target.dir.clone();
    let socket_path = endpoint_in(&profile_dir);
    let response_file = crate::rpc::response_file_in(&profile_dir, "host-log-response", "json");
    log::info!(
        "host_log:cli: channel={channel:?} source={source} message_chars={}",
        message.chars().count()
    );

    let payload = serde_json::json!({
        "type": "log_marker",
        "source": source,
        "message": message,
        "response_file": response_file,
    });
    let mut stream = match IpcStream::connect(&socket_path) {
        Ok(stream) => stream,
        Err(e) => {
            log::error!("host_log: could not connect to {socket_path:?}: {e}");
            eprintln!(
                "error: no Plexi host is running for this channel (socket {}): {e}",
                socket_path.display()
            );
            return 1;
        }
    };
    if let Err(e) = stream.write_all(format!("{payload}\n").as_bytes()) {
        log::error!("host_log: could not send marker over {socket_path:?}: {e}");
        eprintln!("error: could not send log marker: {e}");
        return 1;
    }
    crate::rpc::register_client_stream(response_file.clone(), stream);

    super::poll_reply(&response_file, Some(crate::rpc::DEFAULT_TIMEOUT))
        .payload_or_report("host log", OutputMode::Text)
        .map_or_else(|code| code, |_| 0)
}

/// `plexi host key <key>` — inject a synthetic key into the host-level input
/// path. This deliberately targets the host rather than a pane, so a chord
/// such as `cmd+1` exercises numbered context switching without writing bytes
/// into a focused terminal's PTY.
pub fn host_key_cli(key: &str, mode: OutputMode) -> i32 {
    log::info!(
        "host_key:cli: key={key:?} key_chars={}",
        key.chars().count()
    );
    // The host replies once a UI pass takes the key, or with its own error at
    // `HOST_KEY_DEADLINE` from receipt, past which it can no longer deliver it.
    let reply = match super::request_reply(
        serde_json::json!({
            "type": "host_key",
            "key": key,
        }),
        "host-key-response",
        "host key",
        crate::rpc::DEFAULT_TIMEOUT,
    ) {
        Ok(reply) => reply,
        Err(code) => return code,
    };
    if matches!(
        reply,
        super::reply::HostReply::Transport(crate::rpc::PollError::TimedOut)
    ) {
        log::warn!("host_key:cli: key={key:?} timed out: the host ran no pass to take or expire it");
        eprintln!(
            "error: host key {key:?} not delivered: the host ran no pass within {}s; past its {}s deadline from receipt it will not run it",
            crate::rpc::DEFAULT_TIMEOUT.as_secs(),
            crate::app::pending_input::HOST_KEY_DEADLINE.as_secs()
        );
        return 1;
    }
    let content = match reply.payload_or_report("host key", mode) {
        Ok(content) => content,
        Err(code) => return code,
    };
    match serde_json::from_str::<serde_json::Value>(&content) {
        Ok(_) => 0,
        Err(error) => {
            eprintln!("error: malformed host key response: {error}");
            1
        }
    }
}

/// `plexi host screenshot [--pane <id>] [--output <path>]` — capture the
/// live host window (optionally cropped to one pane) through the real
/// render pipeline. Prints the written PNG path on success.
pub fn host_screenshot_cli(pane: Option<u64>, output: Option<&str>, mode: OutputMode) -> i32 {
    let output_path = match output {
        Some(path) => path.to_string(),
        None => {
            let stamp = crate::platform::clock::now_secs();
            crate::config::config_dir()
                .join("screenshots")
                .join(format!("host-{stamp}.png"))
                .to_string_lossy()
                .into_owned()
        }
    };
    log::info!("host_screenshot:cli: pane={pane:?} output_path={output_path}");

    // The capture round-trips through the GPU (request frame -> readback ->
    // next frame's input), so allow a little longer than plain state reads.
    let content = match super::request_with(
        serde_json::json!({
            "type": "screenshot",
            "pane_id": pane,
            "output_path": output_path,
        }),
        "screenshot-response",
        "screenshot",
        Duration::from_secs(10),
        mode,
    ) {
        Ok(content) => content,
        Err(code) => return code,
    };
    match serde_json::from_str::<serde_json::Value>(&content) {
        Ok(v) => {
            println!(
                "{} ({}x{})",
                v["path"].as_str().unwrap_or(&output_path),
                v["width"],
                v["height"]
            );
            0
        }
        Err(e) => {
            eprintln!("error: malformed screenshot response: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {

    /// Stint 1487 (d): a host the one-host guard refused exits with
    /// `ALREADY_RUNNING_EXIT` within moments; `host start` must report that at
    /// once, not wait out its deadline for a socket that never comes.
    #[cfg(unix)]
    #[test]
    fn host_start_reports_a_refused_host_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("notify.sock");
        let refused = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                &format!("exit {}", crate::app::host_instance::ALREADY_RUNNING_EXIT),
            ])
            .spawn()
            .unwrap();
        let mut host = LaunchedHost::from_child(refused);
        let started = Instant::now();
        let error =
            wait_for_ready(&socket, Duration::from_secs(3), dir.path(), &mut host).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "waited {:?} for a host that had already refused",
            started.elapsed()
        );
        assert!(error.contains("already running on this profile"), "{error}");
    }
    #[cfg(unix)]
    #[test]
    fn fallback_cleanup_guard_keeps_the_calling_cli_alive() {
        let _guard = super::FallbackSignalGuard::ignore_hup_and_term();
        // This is the disposition a marked parent shell can effectively
        // deliver to its foreground CLI when pane cleanup closes the shell.
        assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
    }

    #[cfg(unix)]
    #[test]
    fn host_stop_socket_failure_cleanup_stops_marked_group() {
        use std::os::unix::process::CommandExt;
        let profile = tempfile::tempdir().unwrap();
        let marker = uuid::Uuid::new_v4().to_string();
        std::fs::write(
            profile.path().join("pane-session"),
            format!("{}\n{marker}\n", std::process::id()),
        )
        .unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                "trap '' HUP TERM; : > \"$READY\"; while :; do sleep 600; done",
            ])
            .env("READY", profile.path().join("ready"))
            .env(crate::host::process_cleanup::SESSION_ENV, &marker);
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = command.spawn().unwrap();
        // Signals sent before the shell installs its trap would just kill it.
        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !profile.path().join("ready").exists() {
            assert!(
                std::time::Instant::now() < ready_deadline,
                "fixture never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _registration = crate::host::process_cleanup::PaneProcessGroup::record_for_profile(
            child.id(),
            &marker,
            profile.path(),
        );
        // The fallback runs in a different CLI process, which has no in-host
        // root registry. Keep only the durable registration for this seam.
        crate::host::process_cleanup::forget_pane_root_for_test(child.id());
        super::clean_panes_after_socket_failure(profile.path(), std::process::id());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            // Cleanup reaps its pane roots, so ECHILD means it already exited.
            match child.try_wait() {
                Ok(None) => {}
                Ok(Some(_)) => return,
                Err(error) if error.raw_os_error() == Some(libc::ECHILD) => return,
                Err(error) => panic!("wait on marked group: {error}"),
            }
            if std::time::Instant::now() >= deadline {
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                panic!("marked group survived host stop socket fallback");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn socket_failure_cleanup_rejects_mismatched_session_record_pid() {
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(
            profile.path().join("pane-session"),
            format!("{}\nmarker\n", std::process::id().saturating_add(1)),
        )
        .unwrap();
        assert!(crate::host::process_cleanup::recorded_session_marker(
            profile.path(),
            std::process::id()
        )
        .is_none());
    }

    #[test]
    fn identity_lines_prompt_restart_when_running_build_is_older() {
        let old = "1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hash";
        let new = "2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hash";
        let running = serde_json::json!({"tag": "v0.1.16", "build_id": old});
        let lines =
            super::host_identity_lines(Some(&running), Some(("v0.2.0", new)), "plexi host restart");
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("0.1.16 (1111111)") && lines[0].contains(old));
        assert!(lines[1].contains("0.2.0 (2222222)") && lines[1].contains(new));
        assert!(lines[2].contains("plexi host restart"));
        let running = serde_json::json!({"tag": "v9.9.9", "version_text": "0.4.2 (abc1234)", "build_id": old});
        assert!(
            super::host_identity_lines(Some(&running), None, "r")[0].contains("0.4.2 (abc1234)")
        );
    }

    #[test]
    fn unresponsive_socket_reports_unverified_host() {
        let message = super::not_ready_host_message(None, true, std::path::Path::new("/socket"));
        assert!(message.contains("unverified"));
        assert!(!message.contains("not running"));
        assert!(
            super::not_ready_host_message(None, false, std::path::Path::new("/socket"))
                .contains("not running")
        );
    }

    #[test]
    fn identity_lines_have_no_prompt_when_builds_match() {
        let running = serde_json::json!({"tag": "v0.2.0", "build_id": "same"});
        let lines = super::host_identity_lines(Some(&running), Some(("v0.2.0", "same")), "restart");
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn identity_lines_report_unverified_or_unavailable_identity() {
        let running = serde_json::json!({"tag": "v0.2.0", "build_id": "x"});
        assert!(super::host_identity_lines(Some(&running), None, "r")
            .join(" ")
            .contains("Installed:    unavailable"));
        assert!(super::host_identity_lines(None, None, "r")
            .join(" ")
            .contains("unverified"));
        assert!(super::host_identity_lines(None, Some(("v1", "x")), "r")
            .join(" ")
            .contains("unverified"));
        assert!(
            super::host_identity_lines(Some(&serde_json::json!({})), Some(("v1", "x")), "r")
                .join(" ")
                .contains("unverified")
        );
    }

    #[cfg(unix)]
    #[test]
    fn detect_pid_uses_only_a_live_host_lock() {
        let profile = tempfile::tempdir().unwrap();
        let endpoint = endpoint_in(profile.path());
        assert_eq!(detect_pid(&endpoint), None, "missing lock");
        let lock = profile
            .path()
            .join(plexi_distribution::host_presence::LOCK_FILE);
        std::fs::write(&lock, "4242\n").unwrap();
        assert_eq!(detect_pid(&endpoint), None, "stale lock");
        let held = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&lock)
            .unwrap();
        held.try_lock().unwrap();
        assert_eq!(detect_pid(&endpoint), Some(4242), "live host lock");
    }

    /// Round 6: the fallback PID is signalled, so a lock linked to another
    /// profile's held lock (symlink or hard link) yields no PID.
    #[cfg(unix)]
    #[test]
    fn detect_pid_ignores_a_lock_linked_to_another_profile() {
        let home = tempfile::tempdir().unwrap();
        let other = home.path().join(".plexi-other");
        let profile = home.path().join(".plexi-t1655");
        std::fs::create_dir(&other).unwrap();
        std::fs::create_dir(&profile).unwrap();
        let other_lock = other.join(plexi_distribution::host_presence::LOCK_FILE);
        std::fs::write(&other_lock, "4242\n").unwrap();
        let held = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&other_lock)
            .unwrap();
        held.try_lock().unwrap();
        let lock = profile.join(plexi_distribution::host_presence::LOCK_FILE);
        let endpoint = endpoint_in(&profile);
        std::os::unix::fs::symlink(&other_lock, &lock).unwrap();
        assert_eq!(detect_pid(&endpoint), None, "symlinked lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::hard_link(&other_lock, &lock).unwrap();
        assert_eq!(detect_pid(&endpoint), None, "hard-linked lock");
    }

    /// Round 8: a FIFO at host.lock is refused promptly with no PID instead
    /// of hanging every lifecycle verb on its open.
    #[cfg(unix)]
    #[test]
    fn detect_pid_returns_promptly_for_a_fifo_lock() {
        let profile = tempfile::tempdir().unwrap();
        let lock = profile
            .path()
            .join(plexi_distribution::host_presence::LOCK_FILE);
        let c = std::ffi::CString::new(lock.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: c is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let endpoint = endpoint_in(profile.path());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(detect_pid(&endpoint)));
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(pid) => assert_eq!(pid, None),
            Err(_) => {
                // Unblock the hung open so the thread can finish.
                let _ = std::fs::OpenOptions::new().write(true).open(&lock);
                panic!("detect_pid hung on a FIFO host.lock");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn distribution_shutdown_confirms_original_exit_with_replacement_socket_live() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("notify.sock");
        let _replacement = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let mut original = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = original.id();
        original.kill().unwrap();
        original.wait().unwrap();
        assert!(super::shutdown_complete(Some(pid), &socket));
        assert!(socket.exists(), "the replacement endpoint must be retained");
        assert!(!super::shutdown_complete(Some(std::process::id()), &socket));
    }

    #[test]
    fn readiness_rejects_reply_after_start_deadline() {
        use crate::platform::ipc::IpcListener;
        use std::io::{BufRead, BufReader};
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = dir.path().join("late.sock");
        #[cfg(windows)]
        let endpoint = PathBuf::from(format!(r"\\.\pipe\plexi-late-{}", uuid::Uuid::new_v4()));
        let listener = IpcListener::bind(&endpoint).unwrap();
        let server = std::thread::spawn(move || {
            let stream = listener.incoming().next().unwrap().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            crate::cli::test_env::hold_reply_stream(&request, stream);
            std::thread::sleep(Duration::from_millis(200));
            let response = request["response_file"].as_str().unwrap();
            crate::rpc::write_json_response(response, serde_json::json!([{"id": 1}]));
        });
        let result = wait_for_ready(
            &endpoint,
            Duration::from_millis(40),
            dir.path(),
            &mut LaunchedHost::running_for_test(),
        );
        server.join().unwrap();
        assert!(
            result.is_err(),
            "a reply after the startup deadline must not mean ready"
        );
    }

    use super::*;

    /// Stint 1430: `host stop` against a blocked host (its workspace never
    /// restored) reports the unsaved exit, says the file on disk was left as
    /// it was, and fails; a clean stop still says clean shutdown. The replies
    /// are built by the host's own `stop_reply`.
    #[test]
    fn host_stop_reports_an_unsaved_exit_and_fails() {
        use crate::app::quit::{stop_reply, SocketRelease, WorkspaceDurability};
        let unsaved = stop_outcome_from_reply(&stop_reply(
            1,
            0,
            &SocketRelease::Removed,
            WorkspaceDurability::Unsaved,
        ));
        assert_eq!(unsaved.exit_code(), 1);
        assert_eq!(
            unsaved.message(),
            "Plexi host stopped, but the workspace was not saved; the existing \
             workspace file was left as it was."
        );

        let clean = stop_outcome_from_reply(&stop_reply(
            0,
            0,
            &SocketRelease::Removed,
            WorkspaceDurability::Saved,
        ));
        assert_eq!(clean, StopOutcome::Clean);
        assert_eq!(clean.exit_code(), 0);
        assert_eq!(clean.message(), "Plexi host stopped (clean shutdown).");

        let leftovers = stop_outcome_from_reply(&serde_json::json!({
            "ok": true, "status": 1, "workspace": "saved",
            "remaining_processes": 3, "socket_released": true,
        }));
        assert!(
            leftovers.message().contains("3 pane process(es)"),
            "{}",
            leftovers.message()
        );
    }

    /// A silent stand-in "host" bound to `profile`'s socket: it takes every
    /// connection, reads it and never answers. Returns its pid once ready.
    /// `detached`: the stand-in is reparented away from this test (as a real
    /// host is never the CLI's child), so its death is seen at once; otherwise
    /// it stays this test's child and, once signalled, a zombie the test has
    /// not reaped, which still reads as a live pid.
    #[cfg(unix)]
    fn spawn_silent_host(profile: &Path, detached: bool) -> (u32, Option<std::process::Child>) {
        let socket = endpoint_in(profile);
        let script = "import fcntl,socket,sys,os\n\
lock=open(os.path.join(os.path.dirname(sys.argv[1]), 'host.lock'), 'w')\n\
fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)\n\
lock.write(str(os.getpid()));lock.flush()\n\
s=socket.socket(socket.AF_UNIX);s.bind(sys.argv[1]);s.listen(4)\n\
print('ready', os.getpid(), flush=True)\n\
held=[]\n\
while True:\n    c,_=s.accept();c.recv(65536);held.append(c)\n";
        let mut command = if detached {
            let mut sh = std::process::Command::new("/bin/sh");
            sh.args(["-c", "python3 -c \"$0\" \"$1\" &", script])
                .arg(&socket);
            sh
        } else {
            let mut py = std::process::Command::new("python3");
            py.args(["-c", script]).arg(&socket);
            py
        };
        let mut child = command
            .stdout(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn the silent stand-in host");
        let mut ready = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().unwrap()),
            &mut ready,
        )
        .unwrap();
        let mut words = ready.split_whitespace();
        assert_eq!(words.next(), Some("ready"), "{ready:?}");
        let pid: u32 = words
            .next()
            .and_then(|p| p.parse().ok())
            .expect("stand-in pid");
        if detached {
            let _ = child.wait();
            (pid, None)
        } else {
            (pid, Some(child))
        }
    }

    /// Stint 1501, with stint 1540's wording: a host that takes the shutdown
    /// request and never answers is signalled once the reply timeout passes;
    /// it is seen to end, so `host stop` reports it terminated, never as a
    /// success. The stand-in is detached from this test, as a real host is.
    #[cfg(unix)]
    #[test]
    fn a_host_that_never_replies_is_terminated_and_reported() {
        let profile = tempfile::tempdir().unwrap();
        let (pid, _) = spawn_silent_host(profile.path(), true);
        let started = Instant::now();
        let reply_timeout = Duration::from_millis(500);
        let outcome = host_stop_waiting(profile.path(), None, reply_timeout);
        if host_pid_alive(pid) {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        assert_eq!(outcome, StopOutcome::TerminationRequested(pid));
        assert_eq!(
            outcome.message(),
            format!(
                "Plexi host (pid {pid}) did not answer and was terminated; \
                 its workspace may not have been saved."
            )
        );
        assert_ne!(outcome.exit_code(), 0);
        assert!(
            started.elapsed() >= reply_timeout,
            "signalled only after the reply timeout, took {:?}",
            started.elapsed()
        );
    }

    /// Stint 1540: when the signalled host is not seen to end (here a child
    /// of this test left unreaped, so its pid still answers), `host stop` does
    /// not claim it was terminated: it says a signal was sent and the process
    /// may still be running, and exits non-zero.
    #[cfg(unix)]
    #[test]
    fn a_host_not_seen_to_end_is_not_reported_terminated() {
        let profile = tempfile::tempdir().unwrap();
        let (pid, child) = spawn_silent_host(profile.path(), false);
        let mut child = child.expect("the stand-in is this test's child");
        let outcome = host_stop_waiting(profile.path(), None, Duration::from_millis(500));
        let status = child.wait().unwrap();
        assert_eq!(outcome, StopOutcome::TerminationSent(pid));
        assert_eq!(
            outcome.message(),
            format!(
                "Plexi host (pid {pid}) did not answer; a termination signal was sent \
                 but the process may still be running."
            )
        );
        assert_ne!(outcome.exit_code(), 0);
        use std::os::unix::process::ExitStatusExt;
        assert!(status.signal().is_some(), "{status:?}");
    }

    /// The hint printed when an older host is running must not leave the user
    /// with no host when `host stop` reports an unclean exit.
    #[test]
    fn restart_hint_is_one_command() {
        let target = HostTarget::resolve(None, None, Path::new("/home"));
        let hint = super::restart_hint(&target);
        assert!(hint.ends_with(" host restart"), "{hint}");
        assert!(!hint.contains("--profile"), "{hint}");
        assert!(!hint.contains("&&"), "{hint}");
    }

    /// Stint 1655: recovery commands name the explicit profile they address.
    #[test]
    fn restart_hint_names_the_explicit_profile() {
        let target = HostTarget::resolve(
            Some("pr-1655".to_string()),
            Some("t1655".to_string()),
            Path::new("/home"),
        );
        assert_eq!(
            target.command_line("plexi-pr-1655", "host restart"),
            "plexi-pr-1655 --profile t1655 host restart"
        );
        assert!(super::restart_hint(&target).ends_with(" --profile t1655 host restart"));
    }

    /// Stint 1655: a lifecycle target refuses a symlinked profile before any
    /// connection, which would otherwise reach the linked profile's host.
    #[cfg(unix)]
    #[test]
    fn a_lifecycle_target_refuses_a_symlinked_profile() {
        let home = tempfile::tempdir().unwrap();
        let linked = home.path().join("linked");
        std::fs::create_dir(&linked).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(endpoint_in(&linked)).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::os::unix::fs::symlink(&linked, home.path().join(".plexi-t1655")).unwrap();
        let target = HostTarget::resolve(None, Some("t1655".to_string()), home.path());

        let error = target.validated().unwrap_err();

        assert!(error.contains("symlink"), "{error}");
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "validation contacted the linked profile's host"
        );
    }

    #[cfg(unix)]
    #[test]
    fn anchors_intermediate_profile_symlink_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let link = home.path().join("channel");
        std::os::unix::fs::symlink(home.path(), &link).unwrap();
        let error = ensure_real_profile_below(home.path(), &link.join("nested")).unwrap_err();
        assert!(
            error.contains(&link.display().to_string()) && error.contains("symlink"),
            "{error}"
        );
    }

    /// Round 2: a linked `notify.sock` inside a real profile dir would route
    /// any lifecycle request into the linked profile's host.
    #[cfg(unix)]
    #[test]
    fn a_lifecycle_target_refuses_a_linked_endpoint() {
        let home = tempfile::tempdir().unwrap();
        let other = home.path().join(".plexi-other");
        std::fs::create_dir(&other).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(endpoint_in(&other)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let profile = home.path().join(".plexi-t1655");
        std::fs::create_dir(&profile).unwrap();
        std::os::unix::fs::symlink(endpoint_in(&other), endpoint_in(&profile)).unwrap();
        let target = HostTarget::resolve(None, Some("t1655".to_string()), home.path());

        let error = target.validated().unwrap_err();

        assert!(error.contains("linked host endpoint"), "{error}");
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "validation contacted the linked profile's host"
        );
    }

    /// Round 7: a hard-linked `notify.sock` names another profile's
    /// listening socket and is refused like a symlink.
    #[cfg(unix)]
    #[test]
    fn a_lifecycle_target_refuses_a_hard_linked_endpoint() {
        let home = tempfile::tempdir().unwrap();
        let other = home.path().join(".plexi-other");
        std::fs::create_dir(&other).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(endpoint_in(&other)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let profile = home.path().join(".plexi-t1655");
        std::fs::create_dir(&profile).unwrap();
        std::fs::hard_link(endpoint_in(&other), endpoint_in(&profile)).unwrap();
        let target = HostTarget::resolve(None, Some("t1655".to_string()), home.path());

        let error = target.validated().unwrap_err();

        assert!(error.contains("linked host endpoint"), "{error}");
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "validation contacted the linked profile's host"
        );
    }

    /// Round 7: `host start` seeds panes only into the selected profile's own
    /// spawn-queue, never one linked to another profile's queue.
    #[cfg(unix)]
    #[test]
    fn a_lifecycle_target_refuses_a_linked_spawn_queue() {
        let home = tempfile::tempdir().unwrap();
        let other_queue = home.path().join(".plexi-other/spawn-queue");
        std::fs::create_dir_all(&other_queue).unwrap();
        let profile = home.path().join(".plexi-t1655");
        std::fs::create_dir(&profile).unwrap();
        std::os::unix::fs::symlink(&other_queue, profile.join("spawn-queue")).unwrap();
        let target = HostTarget::resolve(None, Some("t1655".to_string()), home.path());

        let error = target.validated().unwrap_err();

        assert!(error.contains("spawn-queue"), "{error}");
    }

    /// A host that answers `ok: false` is still running: the reply is not an
    /// exit report and must not end `host stop` (stint 1430 critic item 4).
    #[cfg(unix)]
    #[test]
    fn a_refused_shutdown_reply_is_not_an_exit_report() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("notify.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            use std::io::{BufRead, Write};
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let mut stream = stream;
            stream
                .write_all(br#"{"ok":false,"error":"request_removed"}"#)
                .unwrap();
            line
        });
        let reply = crate::rpc::request_on_stream(
            dir.path(),
            serde_json::json!({"type": "shutdown"}),
            "host-stop",
            Duration::from_secs(5),
        )
        .unwrap();
        let frame: serde_json::Value = serde_json::from_str(&server.join().unwrap()).unwrap();
        // Stint 1655: the token lives in the addressed profile, never the
        // process's own config dir, and no response file is created.
        let token = Path::new(frame["response_file"].as_str().unwrap());
        assert!(
            token.starts_with(dir.path().join("rpc")),
            "token outside the target profile: {token:?}"
        );
        assert!(!token.exists());
        assert_ne!(crate::config::config_dir(), dir.path());
        let crate::rpc::StreamReply::Json(reply) = reply else {
            panic!("expected the JSON reply");
        };
        assert_eq!(reply["ok"], false);
        assert!(
            !crate::cli::reply::acknowledged(&reply),
            "an ok:false reply is not an exit report"
        );
    }

    /// A host from before the reply closes the connection without a word
    /// when it exits; the CLI learns that at once, not after the full reply
    /// timeout (critic item 5).
    #[cfg(unix)]
    #[test]
    fn a_silent_close_returns_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("notify.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            use std::io::BufRead;
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(stream)
                .read_line(&mut line)
                .unwrap();
            // Drop: close without answering.
        });
        let started = Instant::now();
        let reply = crate::rpc::request_on_stream(
            dir.path(),
            serde_json::json!({"type": "shutdown"}),
            "host-stop",
            Duration::from_secs(10),
        )
        .unwrap();
        server.join().unwrap();
        assert!(
            matches!(reply, crate::rpc::StreamReply::Closed),
            "{reply:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
    }

    #[cfg(windows)]
    #[test]
    fn status_pid_is_the_named_pipe_server() {
        let endpoint = PathBuf::from(format!(r"\\.\pipe\plexi-owner-{}", uuid::Uuid::new_v4()));
        let _listener = crate::platform::ipc::IpcListener::bind(&endpoint).unwrap();
        assert_eq!(detect_pid(&endpoint), Some(std::process::id()));
    }

    #[test]
    fn readiness_zero_budget_does_not_connect() {
        let dir = tempfile::tempdir().unwrap();
        assert!(wait_for_ready(
            &dir.path().join("absent"),
            Duration::ZERO,
            dir.path(),
            &mut LaunchedHost::running_for_test()
        )
        .is_err());
        assert!(!dir.path().join("rpc").exists());
    }

    /// Actual framed IPC -> HostHarness application dispatch -> response file.
    /// Complements pane-lifecycle.toml: repeated fresh transports must survive
    /// readiness, spawn, focus, list, close and list, without a paint pass.
    #[test]
    fn readiness_then_pane_new_focus_close_burst() {
        use crate::platform::ipc::IpcListener;
        use std::io::{BufRead, BufReader};
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = dir.path().join("burst.sock");
        #[cfg(windows)]
        let endpoint = PathBuf::from(format!(r"\\.\pipe\plexi-burst-{}", uuid::Uuid::new_v4()));
        let listener = IpcListener::bind(&endpoint).unwrap();
        let server = std::thread::spawn(move || {
            let mut host = crate::testing::HostHarness::new();
            host.add_test_pane();
            loop {
                let stream = listener.incoming().next().unwrap().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                if line.trim() == "stop" {
                    break;
                }
                crate::cli::test_env::hold_reply_stream(
                    &serde_json::from_str(&line).unwrap(),
                    stream,
                );
                let request: plexi_protocol::HostRequest =
                    serde_json::from_str(&line).unwrap();
                host.inject_in_process(request);
                host.hidden_frame();
            }
        });
        let timeout = crate::testing::load_aware_timeout(Duration::from_secs(5));
        wait_for_ready(
            &endpoint,
            timeout,
            dir.path(),
            &mut LaunchedHost::running_for_test(),
        )
        .expect("application ready");
        let send = |request: serde_json::Value| {
            super::super::send_line_to_socket(
                &endpoint,
                format!("{request}\n").as_bytes(),
                timeout,
            )
            .unwrap();
        };
        let list = || {
            let response = crate::rpc::response_file_in(dir.path(), "list", "json");
            send(serde_json::json!({"type":"list_panes", "response_file": response}));
            serde_json::from_str::<Vec<serde_json::Value>>(
                &crate::rpc::poll_string(&response, Some(timeout))
                    .unwrap_or_else(|e| panic!("{e}")),
            )
            .unwrap()
        };
        for cycle in 0..20 {
            let response = crate::rpc::response_file_in(dir.path(), "spawn", "json");
            send(
                serde_json::json!({"type":"spawn_pane", "type_id":"file_browser",
                "name": format!("host01-{cycle}"), "response_file": response}),
            );
            let reply =
                crate::rpc::poll_string(&response, Some(timeout)).unwrap_or_else(|e| panic!("{e}"));
            let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
            let id = reply["pane_id"].as_u64().expect("spawn pane id");
            send(serde_json::json!({"type":"focus_pane", "pane_id":id}));
            assert!(list().iter().any(|p| p["id"] == id && p["focused"] == true));
            send(serde_json::json!({"type":"close_pane", "pane_id":id}));
            assert!(list().iter().all(|p| p["id"] != id));
        }
        super::super::send_line_to_socket(&endpoint, b"stop\n", timeout).unwrap();
        server.join().unwrap();
    }

    // ── parse_pane_flag ─────────────────────────────────────────────────

    #[test]
    fn parse_pane_flag_cwd_only() {
        let spec = parse_pane_flag("cwd=/tmp").expect("valid spec");
        assert_eq!(
            spec,
            PaneSpec {
                cwd: Some("/tmp".to_string()),
                cmd: None,
                placement: None,
            }
        );
    }

    #[test]
    fn parse_pane_flag_cwd_and_cmd() {
        let spec = parse_pane_flag("cwd=/tmp,cmd=htop").expect("valid spec");
        assert_eq!(spec.cwd, Some("/tmp".to_string()));
        assert_eq!(spec.cmd, Some("htop".to_string()));
        assert_eq!(spec.placement, None);
    }

    #[test]
    fn parse_pane_flag_tab_placement() {
        let spec = parse_pane_flag("cwd=/tmp,tab").expect("valid spec");
        assert_eq!(spec.placement, Some("tab".to_string()));
    }

    #[test]
    fn parse_pane_flag_window_placement() {
        let spec = parse_pane_flag("cwd=/tmp,cmd=top,window").expect("valid spec");
        assert_eq!(spec.placement, Some("window".to_string()));
        assert_eq!(spec.cmd, Some("top".to_string()));
    }

    #[test]
    fn parse_pane_flag_errors_on_missing_cwd() {
        let err = parse_pane_flag("cmd=htop").unwrap_err();
        assert!(
            err.contains("cwd"),
            "error should mention missing cwd: {err}"
        );
    }

    #[test]
    fn parse_pane_flag_errors_on_unknown_key() {
        let err = parse_pane_flag("cwd=/tmp,bogus=1").unwrap_err();
        assert!(
            err.contains("bogus"),
            "error should name the bad key: {err}"
        );
    }

    #[test]
    fn parse_pane_flag_errors_on_unrecognized_token() {
        let err = parse_pane_flag("cwd=/tmp,overlay").unwrap_err();
        assert!(
            err.contains("overlay"),
            "error should name the bad token: {err}"
        );
    }

    #[test]
    fn parse_pane_flag_errors_on_empty_string() {
        assert!(parse_pane_flag("").is_err());
    }

    #[test]
    fn parse_pane_flag_errors_on_duplicate_cwd() {
        assert!(parse_pane_flag("cwd=/tmp,cwd=/other").is_err());
    }

    // ── PaneSpec / LayoutFile TOML deserialization ─────────────────────

    #[test]
    fn layout_file_parses_multiple_pane_tables() {
        let toml_src = r#"
            [[pane]]
            cwd = "/tmp"
            cmd = "htop"

            [[pane]]
            cwd = "/tmp/two"
            placement = "tab"
        "#;
        let layout: LayoutFile = toml::from_str(toml_src).expect("valid layout toml");
        assert_eq!(layout.pane.len(), 2);
        assert_eq!(layout.pane[0].cwd, Some("/tmp".to_string()));
        assert_eq!(layout.pane[0].cmd, Some("htop".to_string()));
        assert_eq!(layout.pane[1].placement, Some("tab".to_string()));
    }

    #[test]
    fn layout_file_defaults_to_empty_pane_list() {
        let layout: LayoutFile = toml::from_str("").expect("empty layout toml is valid");
        assert!(layout.pane.is_empty());
    }

    #[test]
    fn pane_spec_placement_omitted_is_none() {
        let toml_src = r#"cwd = "/tmp""#;
        let spec: PaneSpec = toml::from_str(toml_src).expect("valid pane toml");
        assert_eq!(spec.placement, None);
    }

    // ── placement_to_layout ─────────────────────────────────────────────

    #[test]
    fn placement_to_layout_defaults_to_split_h() {
        let spec = PaneSpec::default();
        assert_eq!(placement_to_layout(&spec).unwrap(), "split_h");
    }

    #[test]
    fn placement_to_layout_maps_tab_and_window() {
        let tab = PaneSpec {
            placement: Some("tab".to_string()),
            ..Default::default()
        };
        let window = PaneSpec {
            placement: Some("window".to_string()),
            ..Default::default()
        };
        assert_eq!(placement_to_layout(&tab).unwrap(), "tab");
        assert_eq!(placement_to_layout(&window).unwrap(), "new_window");
    }

    #[test]
    fn placement_to_layout_rejects_unknown_value() {
        let spec = PaneSpec {
            placement: Some("overlay".to_string()),
            ..Default::default()
        };
        assert!(placement_to_layout(&spec).is_err());
    }

    #[test]
    fn anchors_release_child_env_strips_test_overrides() {
        let parent = test_hook_env();
        // Even a value that cannot be decoded must be discarded by name.
        #[cfg(unix)]
        let parent = {
            use std::os::unix::ffi::OsStringExt;
            let mut parent = parent;
            parent[0].1 = OsString::from_vec(vec![0xff]);
            parent
        };
        let child = filter_child_env(parent, Some("alpha"));
        assert_eq!(child, [("PLEXI_CHANNEL".into(), "alpha".into())]);
    }

    fn test_hook_env() -> HostEnv {
        crate::config::test_hooks::TEST_HOOKS
            .iter()
            .map(|hook| (hook.name.into(), "fixture".into()))
            .collect()
    }

    #[cfg(plexi_test_channel)]
    #[test]
    fn anchors_matching_pr_child_env_preserves_test_overrides() {
        let channel = env!("PLEXI_BUILD_TEST_CHANNEL");
        let mut parent = test_hook_env();
        parent.push((
            crate::plexi_ai::broker::TEST_CHANNEL_API_KEY_ENV.into(),
            "mock".into(),
        ));
        let child = filter_child_env(parent.clone(), Some(channel));
        assert!(parent.iter().all(|entry| child.contains(entry)));
    }

    // ── filter_child_env ─────────────────────────────────────────────────

    fn pane_env_with_secrets() -> HostEnv {
        [
            ("STRIPE_KEY", "sentinel"),
            ("PLEXI_TERMINAL_ENV_NAMES", "STRIPE_KEY"),
            ("PLEXI_TERMINAL_ENV_VALUE_STRIPE_KEY", "sentinel"),
            ("PLEXI_STRIPE_KEY", "sentinel"),
            ("HOME", "/Users/someone"),
            ("PATH", "/usr/bin"),
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("PLEXI_SDK_PATH", "/sdk"),
        ]
        .map(|(key, value)| (key.into(), value.into()))
        .into()
    }

    fn assert_no_pane_secrets(env: HostEnv) {
        let mut names: Vec<_> = env.iter().filter_map(|(key, _)| key.to_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            ["HOME", "PATH", "PLEXI_CHANNEL", "PLEXI_SDK_PATH", "SSH_AUTH_SOCK"]
        );
    }

    #[test]
    fn host_child_env_drops_the_launching_panes_secrets() {
        assert_no_pane_secrets(host_child_env(
            pane_env_with_secrets(),
            Some("alpha"),
            false,
            false,
        ));
    }

    #[test]
    fn launch_trace_names_what_was_dropped_and_no_value() {
        let parent = pane_env_with_secrets();
        let child = host_child_env(parent.clone(), Some("alpha"), false, false);
        assert_eq!(
            dropped_names(&parent, &child),
            [
                "PLEXI_STRIPE_KEY",
                "PLEXI_TERMINAL_ENV_NAMES",
                "PLEXI_TERMINAL_ENV_VALUE_STRIPE_KEY",
                "STRIPE_KEY",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn launch_env_drops_undecodable_and_prefix_matching_names() {
        use std::os::unix::ffi::OsStringExt;
        let parent = vec![
            (OsString::from_vec(b"HOME\xff".to_vec()), "x".into()),
            ("LC_PAPER".into(), "x".into()),
            ("PLEXI_VIDEO_KEY".into(), "x".into()),
            ("NO_COLOR".into(), "1".into()),
        ];
        assert!(filter_child_env(parent, None).is_empty());
    }

    #[test]
    fn test_api_key_never_crosses_to_a_release_channel() {
        let parent: HostEnv = vec![(
            crate::plexi_ai::broker::TEST_CHANNEL_API_KEY_ENV.into(),
            "mock".into(),
        )];
        for channel in [None, Some("alpha"), Some("beta")] {
            assert!(!filter_child_env(parent.clone(), channel).contains(&parent[0]));
        }
    }

    #[test]
    fn restart_coordinator_command_drops_the_launching_panes_secrets() {
        let target = HostTarget::resolve(Some("alpha".into()), None, Path::new("/home"));
        let (stop, _host) = IpcStream::pair().unwrap();
        let command = restart_coordinator_command(
            Path::new("/bin/true"),
            pane_env_with_secrets(),
            &target,
            42,
            stop,
        );
        assert_no_pane_secrets(
            command
                .get_envs()
                .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
                .collect(),
        );
    }

    #[test]
    fn filter_child_env_strips_pane_scoped_vars_and_sets_channel() {
        let parent = vec![
            ("PLEXI_SOCKET".into(), "/tmp/x.sock".into()),
            ("PLEXI_PANE_ID".into(), "7".into()),
            (
                crate::host::process_cleanup::SESSION_ENV.into(),
                "parent-host".into(),
            ),
            ("PLEXI_CONTEXT_ID".into(), "3".into()),
            ("PLEXI_CONTEXT_NAME".into(), "work".into()),
            (
                "PLEXI_CONTEXT_DESCRIPTION".into(),
                "work context".into(),
            ),
            ("PLEXI_CONTEXT_ROOT".into(), "/tmp".into()),
            ("PLEXI_CONTEXT_DEPTH".into(), "1".into()),
            ("PLEXI_RUNNING".into(), "1".into()),
            ("PLEXI_CALL_CREDENTIAL".into(), "secret".into()),
            ("PLEXI_AGENT_SPAWNED".into(), "1".into()),
            ("PLEXI_AGENT_HARNESS".into(), "codex".into()),
            ("PLEXI_AGENT_ROLE".into(), "worker".into()),
            ("PLEXI_PARENT_PANE".into(), "6".into()),
            ("PLEXI_EPHEMERAL".into(), "1".into()),
            ("PLEXI_HOST_MCP_PORT".into(), "9999".into()),
            ("PLEXI_HOST_MCP_TOKEN".into(), "secret".into()),
            ("PLEXI_CHANNEL".into(), "beta".into()), // must be overridden, not inherited
            (
                crate::workspace::EPHEMERAL_SESSION_ENV.into(),
                "1".into(), // must not cascade into later host starts
            ),
            (
                crate::workspace::BACKGROUND_SESSION_ENV.into(),
                "1".into(), // must not cascade into later host starts
            ),
            ("PATH".into(), "/usr/bin".into()),
        ];
        let env = filter_child_env(parent, Some("alpha"));
        let map: std::collections::HashMap<_, _> = env
            .iter()
            .map(|(key, value)| (key.to_str().unwrap(), value.to_str().unwrap()))
            .collect();
        assert_eq!(map.get(crate::workspace::EPHEMERAL_SESSION_ENV), None);
        assert_eq!(map.get(crate::workspace::BACKGROUND_SESSION_ENV), None);
        assert_eq!(map.get("PLEXI_SOCKET"), None);
        assert_eq!(map.get("PLEXI_PANE_ID"), None);
        assert_eq!(map.get(crate::host::process_cleanup::SESSION_ENV), None);
        assert_eq!(map.get("PLEXI_CONTEXT_ID"), None);
        assert_eq!(map.get("PLEXI_CONTEXT_NAME"), None);
        assert_eq!(map.get("PLEXI_CONTEXT_DESCRIPTION"), None);
        assert_eq!(map.get("PLEXI_CONTEXT_ROOT"), None);
        assert_eq!(map.get("PLEXI_CONTEXT_DEPTH"), None);
        assert_eq!(map.get("PLEXI_RUNNING"), None);
        assert_eq!(map.get("PLEXI_CALL_CREDENTIAL"), None);
        assert_eq!(map.get("PLEXI_AGENT_SPAWNED"), None);
        assert_eq!(map.get("PLEXI_AGENT_HARNESS"), None);
        assert_eq!(map.get("PLEXI_AGENT_ROLE"), None);
        assert_eq!(map.get("PLEXI_PARENT_PANE"), None);
        assert_eq!(map.get("PLEXI_EPHEMERAL"), None);
        assert_eq!(map.get("PLEXI_HOST_MCP_PORT"), None);
        assert_eq!(map.get("PLEXI_HOST_MCP_TOKEN"), None);
        assert_eq!(map.get("PLEXI_CHANNEL"), Some(&"alpha"));
        assert_eq!(map.get("PATH"), Some(&"/usr/bin"));
    }

    #[test]
    fn filter_child_env_leaves_channel_unset_for_main() {
        let parent = vec![("PLEXI_CHANNEL".into(), "beta".into())];
        let env = filter_child_env(parent, None);
        assert!(
            env.iter().all(|(k, _)| k != "PLEXI_CHANNEL"),
            "main channel must never inherit a stale PLEXI_CHANNEL: {env:?}"
        );
    }

    #[test]
    fn restart_coordinator_command_scrubs_host_marker_and_pane_identity() {
        let parent = vec![
            (
                crate::host::process_cleanup::SESSION_ENV.into(),
                "old-host".into(),
            ),
            ("PLEXI_SOCKET".into(), "/tmp/notify.sock".into()),
            ("PLEXI_PANE_ID".into(), "7".into()),
            ("PLEXI_CONTEXT_ROOT".into(), "/work".into()),
            ("PLEXI_AGENT_SPAWNED".into(), "1".into()),
            ("PLEXI_CALL_CREDENTIAL".into(), "secret".into()),
            ("PLEXI_CHANNEL".into(), "beta".into()),
            ("PATH".into(), "/usr/bin".into()),
        ];
        let target = HostTarget::resolve(Some("alpha".into()), None, Path::new("/home"));
        let (stop, _host) = IpcStream::pair().unwrap();
        let command =
            restart_coordinator_command(Path::new("/bin/true"), parent, &target, 42, stop);
        let env: std::collections::HashMap<_, _> = command
            .get_envs()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect();
        for key in [
            crate::host::process_cleanup::SESSION_ENV,
            "PLEXI_SOCKET",
            "PLEXI_PANE_ID",
            "PLEXI_CONTEXT_ROOT",
            "PLEXI_AGENT_SPAWNED",
            "PLEXI_CALL_CREDENTIAL",
        ] {
            assert!(!env.contains_key(std::ffi::OsStr::new(key)), "leaked {key}");
        }
        assert_eq!(
            env.get(std::ffi::OsStr::new("PLEXI_CHANNEL")),
            Some(&std::ffi::OsStr::new("alpha"))
        );
        assert_eq!(
            env.get(std::ffi::OsStr::new("PATH")),
            Some(&std::ffi::OsStr::new("/usr/bin"))
        );
    }

    #[test]
    fn child_env_adds_background_only_when_explicit() {
        let inherited = vec![(
            crate::workspace::BACKGROUND_SESSION_ENV.into(),
            "1".into(),
        )];
        let foreground = host_child_env(inherited.clone(), Some("alpha"), false, false);
        assert!(foreground
            .iter()
            .all(|(key, _)| key != crate::workspace::BACKGROUND_SESSION_ENV));

        let background = host_child_env(inherited, Some("alpha"), false, true);
        assert_eq!(
            background
                .iter()
                .filter(|(key, value)| {
                    key == crate::workspace::BACKGROUND_SESSION_ENV && value == "1"
                })
                .count(),
            1
        );
    }

    // ── HostTarget ──────────────────────────────────────────────────────

    #[test]
    fn launcher_and_cli_resolve_the_same_profile() {
        // Check release addresses before validation would inspect a real profile.
        #[cfg(unix)]
        if let Ok(channel) = std::env::var("PLEXI_1288_TEST_CHANNEL") {
            let _channel = crate::config::set_test_channel(&channel);
            crate::config::set_profile(crate::config::ProfileSelection::parse("review").unwrap());
            let home = dirs::home_dir().unwrap();
            let (target, expected_home) = if crate::config::profile_home::honors_home() {
                (host_target().unwrap(), home)
            } else {
                let account = crate::config::profile_home::login_home_dir().unwrap();
                assert_ne!(account, home);
                (HostTarget::for_invocation().unwrap(), account)
            };
            assert_eq!(target.dir(), expected_home.join(".plexi-review"));
            assert_eq!(crate::cli::resolve_command_socket(), Some(target.socket()));
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let env = tmp.path().to_path_buf();
        let account = tmp.path().join("account");
        #[cfg(unix)]
        for channel in ["alpha", option_env!("PLEXI_BUILD_TEST_CHANNEL").unwrap_or("pr-1288")] {
            const TEST_NAME: &str = "cli::host::tests::launcher_and_cli_resolve_the_same_profile";
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME])
                .env("PLEXI_1288_TEST_CHANNEL", channel)
                .env("HOME", &env)
                .env_remove("PLEXI_SOCKET")
                .status()
                .unwrap();
            assert!(status.success(), "profile resolution failed for {channel}");
        }
        for (test_channel, expected) in [(true, &env), (false, &account)] {
            let home = crate::config::profile_home::profile_home_from(
                test_channel, Some(env.clone()), Some(account.clone()),
            ).unwrap();
            let target = HostTarget::resolve(Some("pr-1288".into()), None, &home);
            let cli = crate::cli::resolve_command_socket_from(None, Some("pr-1288"), None, None, || home);
            assert_eq!(target.dir(), expected.join(".plexi-pr-1288"));
            assert_eq!(cli, Some(target.socket()));
        }
    }

    #[test]
    fn host_target_depends_only_on_its_arguments() {
        // Regression for a P1 found in Codex review of stint 0342: host
        // start/stop/status must resolve their profile dir from the binary
        // channel (or an explicit `--profile`), never from an inherited
        // PLEXI_CHANNEL env var. `HostTarget::resolve` reads no environment
        // or global state, so concurrent test threads always agree.
        let home = Path::new("/home");
        let alpha = HostTarget::resolve(Some("alpha".to_string()), None, home);
        assert_eq!(
            alpha,
            HostTarget::resolve(Some("alpha".to_string()), None, home)
        );
        assert_eq!(alpha.dir, home.join(".plexi-alpha"));
        assert!(alpha.profile_args().is_empty());
    }

    #[test]
    fn host_target_main_channel_has_no_suffix() {
        let target = HostTarget::resolve(None, None, Path::new("/home"));
        assert_eq!(target.dir, Path::new("/home/.plexi"));
    }

    /// Stint 1655: an explicit `--profile` names the profile dir and socket in
    /// place of the binary channel, and every child `plexi` carries it.
    #[test]
    fn explicit_profile_outranks_the_binary_channel() {
        let home = Path::new("/home");
        let target =
            HostTarget::resolve(Some("pr-1655".to_string()), Some("t1655".to_string()), home);
        assert_eq!(target.dir, home.join(".plexi-t1655"));
        assert_eq!(target.socket(), endpoint_in(&home.join(".plexi-t1655")));
        assert_eq!(target.channel.as_deref(), Some("pr-1655"));
        assert_eq!(target.profile_args(), ["--profile", "t1655"]);
        // A profile named like the main channel is still its own profile dir,
        // matching where `config::config_dir()` puts that profile's host.
        let main = HostTarget::resolve(None, Some("main".to_string()), home);
        assert_eq!(main.dir, home.join(".plexi-main"));
    }

    #[test]
    fn restart_children_carry_the_explicit_profile() {
        let target = HostTarget::resolve(
            Some("pr-1655".to_string()),
            Some("t1655".to_string()),
            Path::new("/home"),
        );
        let (stop, _host) = IpcStream::pair().unwrap();
        let command =
            restart_coordinator_command(Path::new("/bin/true"), Vec::new(), &target, 42, stop);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, ["host", "restart", "--after-pid", "42", "--profile", "t1655"]);
    }

    // ── collect_pane_specs ordering ───────────────────────────────────────

    #[test]
    fn collect_pane_specs_layout_file_before_cli_panes() {
        let dir = std::env::temp_dir().join(format!("plexi-host-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let layout_path = dir.join("layout.toml");
        std::fs::write(&layout_path, "[[pane]]\ncwd = \"/from/layout\"\n").unwrap();

        let panes = vec!["cwd=/from/flag".to_string()];
        let specs = collect_pane_specs(Some(layout_path.to_str().unwrap()), &panes)
            .expect("valid combined specs");

        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].cwd, Some("/from/layout".to_string()));
        assert_eq!(specs[1].cwd, Some("/from/flag".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_pane_specs_errors_on_malformed_layout_toml() {
        let dir = std::env::temp_dir().join(format!("plexi-host-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let layout_path = dir.join("bad.toml");
        std::fs::write(&layout_path, "not valid toml [[[").unwrap();

        let err = collect_pane_specs(Some(layout_path.to_str().unwrap()), &[]).unwrap_err();
        assert!(err.contains("could not parse layout file"), "got: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
