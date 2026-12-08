#[cfg(test)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const TERMINAL_ENV_NAMES_VAR: &str = "PLEXI_TERMINAL_ENV_NAMES";
const TERMINAL_ENV_VALUE_PREFIX: &str = "PLEXI_TERMINAL_ENV_VALUE_";

#[cfg(test)]
thread_local! {
    /// Test-only shell selection used to make the real terminal creation path
    /// fail deterministically without mutating process-wide environment state.
    static TEST_SHELL_OVERRIDE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Temporarily force [`detect_shell`] on this test thread.
///
/// Production shell selection never observes this hook. It exists so pane
/// creation tests can exercise a real spawn failure without racing other tests
/// through the process environment.
#[cfg(test)]
pub(crate) fn set_test_shell_override(shell: impl Into<String>) -> TestShellOverrideGuard {
    let previous =
        TEST_SHELL_OVERRIDE.with(|override_slot| override_slot.replace(Some(shell.into())));
    TestShellOverrideGuard { previous }
}

#[cfg(test)]
pub(crate) struct TestShellOverrideGuard {
    previous: Option<String>,
}

#[cfg(test)]
impl Drop for TestShellOverrideGuard {
    fn drop(&mut self) {
        TEST_SHELL_OVERRIDE.with(|override_slot| {
            override_slot.replace(self.previous.take());
        });
    }
}

#[cfg(unix)]
pub fn detect_shell() -> String {
    #[cfg(test)]
    if let Some(shell) = TEST_SHELL_OVERRIDE.with(|override_slot| override_slot.borrow().clone()) {
        return shell;
    }

    if let Ok(shell) = std::env::var("SHELL") {
        if Path::new(&shell).exists() {
            return shell;
        }
    }

    for shell in [
        "/bin/zsh",
        "/usr/bin/zsh",
        "/bin/bash",
        "/usr/bin/bash",
        "/bin/sh",
    ] {
        if Path::new(shell).exists() {
            return shell.to_string();
        }
    }

    "/bin/sh".to_string()
}

/// Windows has no `$SHELL` convention, so the order is: an explicit `$SHELL`
/// override (set by a user who wants git-bash or similar), then PowerShell 7
/// (`pwsh`), then Windows PowerShell (`powershell`), then `%ComSpec%`.
///
/// `pwsh` outranks `powershell` deliberately: it is the version still shipping
/// updates, and it is what a developer who installed it expects to get.
#[cfg(windows)]
pub fn detect_shell() -> String {
    if let Ok(shell) = std::env::var("SHELL") {
        if !shell.is_empty() && Path::new(&shell).exists() {
            log::info!("detect_shell: using $SHELL override -> {shell}");
            return shell;
        }
    }
    for candidate in ["pwsh.exe", "powershell.exe"] {
        if let Some(path) = which_on_path(candidate) {
            log::info!("detect_shell: found {candidate} on PATH -> {path}");
            return path;
        }
    }
    if let Some(comspec) = crate::host::env::var("ComSpec") {
        if Path::new(&comspec).exists() {
            log::info!("detect_shell: falling back to %ComSpec% -> {comspec}");
            return comspec;
        }
    }
    log::warn!("detect_shell: no pwsh/powershell/ComSpec found, returning bare \"cmd.exe\"");
    "cmd.exe".to_string()
}

/// First `name` found on `PATH`. Windows has no `which(1)`, and shelling out
/// to `where.exe` would cost a subprocess on every pane spawn.
#[cfg(windows)]
fn which_on_path(name: &str) -> Option<String> {
    let path_env = crate::host::env::var("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

/// Resolve the user's startup-file directory without accepting Plexi's own
/// shell integration directory as a source. A nested host can inherit another
/// channel's `ZDOTDIR`; sourcing that directory would recurse into its managed
/// `.zprofile` and `.zshrc`.
pub(crate) fn resolve_orig_zdotdir(
    plexi_orig: Option<&str>,
    zdotdir: Option<&str>,
    home: &str,
) -> String {
    plexi_orig
        .into_iter()
        .chain(zdotdir)
        .find(|candidate| !is_plexi_zsh_integration_dir(candidate))
        .unwrap_or(home)
        .to_string()
}

fn is_plexi_zsh_integration_dir(candidate: &str) -> bool {
    let trimmed = candidate.trim_end_matches('/');
    if trimmed.ends_with("shell-integration/zsh") {
        return true;
    }
    let components: Vec<_> = trimmed.split('/').collect();
    components.windows(3).any(|parts| {
        parts[0].starts_with(".plexi") && parts[1] == "shell-integration" && parts[2] == "zsh"
    })
}

/// A terminal's complete environment: the host env (`crate::host::env`)
/// plus the terminal settings below, with workspace values only for a
/// terminal eligible to receive them. The pane starts from exactly this map.
#[track_caller]
pub(crate) fn build_env_with_secrets(
    workspace_root: Option<&Path>,
    inject_workspace_secrets: bool,
    context_id: Option<u64>,
) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = crate::host::env::vars().into_iter().collect();

    env.insert("TERM".into(), "xterm-256color".into());
    log::info!("shell::build_env: TERM=xterm-256color");
    env.insert("COLORTERM".into(), "truecolor".into());
    env.insert("PLEXI_RUNNING".into(), "1".into());
    if let Some(channel) = crate::config::build_channel() {
        log::info!("shell::build_env: PLEXI_CHANNEL={channel}");
        env.insert("PLEXI_CHANNEL".into(), channel);
    }
    // The same profile directory `plexi run` gives its commands, so a saved
    // command typed into a pane reads `$PLEXI_CONFIG_DIR` either way. Agent
    // panes drop it in `scrub_pane_env`.
    env.insert(
        "PLEXI_CONFIG_DIR".into(),
        crate::config::config_dir().display().to_string(),
    );
    // The global Pi loader (`agent hook install --pi`) loads this channel's package.
    env.insert(
        "PLEXI_PI_PACKAGE".into(),
        crate::cli::agent::pi_package_dir(&crate::config::config_dir())
            .display()
            .to_string(),
    );

    env.entry("LANG".into())
        .or_insert_with(|| "en_US.UTF-8".into());
    env.entry("LC_ALL".into())
        .or_insert_with(|| "en_US.UTF-8".into());

    // PATH: inherit the resolved login-shell PATH and ensure the Plexi CLI bin
    // directory (~/.local/bin or managed receipt bin_dir) is prepended inside
    // every Plexi pane, even when user dotfiles (.zshrc/.bashrc) were not edited.
    if let Some(pane_path) = augmented_pane_path_from(env.get("PATH").map(String::as_str)) {
        env.insert("PATH".into(), pane_path);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let terminal_root = workspace_root.filter(|_| inject_workspace_secrets);

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let host = terminal_root.and_then(|_| match crate::broker::custody::host_process() {
        Ok(host) => Some(host),
        Err(error) => {
            log::warn!("shell::build_env: secret injection withheld: {error}");
            None
        }
    });

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        let mut names = Vec::new();
        let status = match (terminal_root, host.as_ref()) {
            (Some(root), Some(host)) if crate::app::registry::is_workspace_root_candidate(root) => {
                #[cfg(test)]
                secret_reads::record("terminal", root);
                let store = crate::workspace::secrets::system_store(host);
                let resolved =
                    crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                        .map_err(|error| error.to_string())
                        .and_then(|monitor| {
                            let resolved = crate::workspace::secrets::resolve_terminal_env(
                                &monitor, root, store,
                            )?;
                            if let crate::workspace::secrets::TerminalEnv::Held(held) = &resolved {
                                held.ask_in_passing(&monitor);
                            }
                            Ok(resolved)
                        });
                match resolved {
                    Ok(crate::workspace::secrets::TerminalEnv::Held(_)) => {
                        "withheld_unapproved_root"
                    }
                    Ok(crate::workspace::secrets::TerminalEnv::Resolved(resolved)) => {
                        for (key, value) in resolved {
                            if !is_shell_env_name(&key) {
                                log::warn!(
                                    "shell::build_env: skipped invalid terminal env secret name {key}"
                                );
                                continue;
                            }
                            names.push(key.clone());
                            env.insert(preserved_terminal_env_name(&key), value.to_string());
                            env.insert(key, value.to_string());
                        }
                        "resolved"
                    }
                    // TOML parse errors can include source text from the file.
                    Err(_) => "invalid_or_unreadable_config",
                }
            }
            (Some(_), _) => "refused",
            (None, _) if inject_workspace_secrets => "no_context_root",
            (None, _) => "withheld",
        };
        if let Some(context_id) = context_id {
            log::info!(
                "shell::build_env: terminal secrets context_id={context_id} count={} status={status}",
                names.len()
            );
        }
        if !names.is_empty() {
            env.insert(TERMINAL_ENV_NAMES_VAR.into(), names.join(":"));
        }
    }

    // ZDOTDIR injection for zsh shell integration
    let shell = detect_shell();
    if shell.ends_with("/zsh") || shell.ends_with("/zsh-5") {
        match ensure_shell_integration() {
            Ok(zdotdir) => {
                let home = env.get("HOME").cloned().unwrap_or_default();
                let orig = resolve_orig_zdotdir(
                    env.get("PLEXI_ORIG_ZDOTDIR").map(String::as_str),
                    env.get("ZDOTDIR").map(String::as_str),
                    &home,
                );
                env.insert("PLEXI_ORIG_ZDOTDIR".into(), orig);
                env.insert("ZDOTDIR".into(), zdotdir.to_string_lossy().into());
            }
            Err(e) => {
                log::warn!("Failed to set up shell integration: {e}");
            }
        }
    }

    env
}

/// Every secret-value resolution this thread performed, as `(class, path)`,
/// so tests can assert which directory each resolver was given (stint 1632).
#[cfg(test)]
pub(crate) mod secret_reads {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    thread_local! {
        static READS: RefCell<Vec<(&'static str, PathBuf)>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn record(class: &'static str, path: &Path) {
        READS.with(|r| r.borrow_mut().push((class, path.to_path_buf())));
    }

    /// The reads recorded since the last call.
    pub(crate) fn take() -> Vec<(&'static str, PathBuf)> {
        READS.with(|r| std::mem::take(&mut *r.borrow_mut()))
    }
}

fn preserved_terminal_env_name(name: &str) -> String {
    format!("{TERMINAL_ENV_VALUE_PREFIX}{name}")
}

fn is_shell_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return false;
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

static CWD_CACHE: LazyLock<Mutex<HashMap<u32, (PathBuf, Instant)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
const CWD_CACHE_TTL: Duration = Duration::from_millis(300);

pub fn get_pid_cwd(pid: u32) -> Option<PathBuf> {
    // Check cache first — lsof is expensive and called every frame on macOS.
    if let Ok(cache) = CWD_CACHE.lock() {
        if let Some((path, ts)) = cache.get(&pid) {
            if ts.elapsed() < CWD_CACHE_TTL {
                return Some(path.clone());
            }
        }
    }

    get_pid_cwd_fresh(pid)
}

/// Probe the current directory at an explicit user action boundary, bypassing
/// the short render-loop cache while refreshing it for subsequent readers.
pub(crate) fn get_pid_cwd_fresh(pid: u32) -> Option<PathBuf> {
    let result = get_pid_cwd_uncached(pid);

    if let Some(ref path) = result {
        if let Ok(mut cache) = CWD_CACHE.lock() {
            cache.insert(pid, (path.clone(), Instant::now()));
        }
    }

    result
}

/// Invoked-command name for `pid` — the basename of the path the process was
/// exec'd as. This is the name the agent detector must match on: it is the
/// command word the shell's PATH lookup resolved, which survives symlinked
/// installs.
///
/// On macOS every kernel-owned name (`proc_name`, `p_comm`, `proc_pidpath`)
/// carries the RESOLVED target of a symlink: the Homebrew codex cask installs
/// `codex -> codex-aarch64-apple-darwin`, and exec through that symlink names
/// the process `codex-aarch64-apple-darwin` (verified live on codex 0.145.0).
/// Only `KERN_PROCARGS2`'s saved exec path preserves the string actually
/// passed to `execve` (`/opt/homebrew/bin/codex`), so its basename is the
/// primary source; `proc_name` is the fallback for processes whose args block
/// is unreadable (other-uid, zombies). Shebang scripts are named after their
/// interpreter in every source including the args block — script-distributed
/// agents (pi) stay hook-covered at boot instead.
pub fn get_pid_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        invoked_exec_basename(pid).or_else(|| {
            let mut buf = [0u8; 64];
            let n = unsafe {
                libc::proc_name(
                    pid as libc::c_int,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len() as u32,
                )
            };
            (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
        })
    }
    #[cfg(target_os = "linux")]
    {
        // Linux `comm` is set from the basename of the path as passed to
        // execve — symlinks are NOT resolved — so it already is the invoked
        // name (truncated to 15 bytes, which covers every known agent).
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// Basename of the as-invoked exec path from `sysctl(KERN_PROCARGS2)`.
/// Readable for same-uid processes only; `None` on any failure.
#[cfg(target_os = "macos")]
fn invoked_exec_basename(pid: u32) -> Option<String> {
    let mut argmax: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            &mut argmax as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || argmax <= 0 {
        log::warn!("invoked_exec_basename: KERN_ARGMAX sysctl failed (rc={rc})");
        return None;
    }
    // Layout: [c_int argc][exec path NUL][NUL padding][argv[0] NUL]...
    let mut buf = vec![0u8; argmax as usize];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len <= std::mem::size_of::<libc::c_int>() {
        return None;
    }
    let path = &buf[std::mem::size_of::<libc::c_int>()..len];
    let end = path.iter().position(|&b| b == 0)?;
    let path = std::str::from_utf8(&path[..end]).ok()?;
    let base = path.rsplit('/').next()?;
    (!base.is_empty()).then(|| base.to_string())
}

/// Map a foreground process name to the canonical agent name the lifecycle
/// hooks report (`PLEXI_AGENT_NAME`). This is the identity half of the shared
/// agent detector: hooks are authoritative once they fire, but not every
/// agent CLI emits a hook at boot (Codex defers `session_start` to the first
/// prompt submission), so the host also recognizes the agent by its process
/// name. Interpreter-launched agents are resolved by [`get_pid_agent_probe`],
/// which applies this same table to their script argv.
pub fn known_agent_process(name: &str) -> Option<&'static str> {
    match name {
        "claude" => Some("claude-code"),
        "codex" => Some("codex"),
        "pi" => Some("pi"),
        "agy" | "antigravity" => Some("agy"),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum AgentProcessProbe {
    Known(&'static str),
    UnsupportedInterpreter {
        interpreter: String,
        script: Option<String>,
    },
    Unknown,
}

pub fn get_pid_agent_probe(pid: u32) -> AgentProcessProbe {
    let Some(process_name) = get_pid_name(pid) else {
        return AgentProcessProbe::Unknown;
    };
    if let Some(agent) = known_agent_process(&process_name) {
        return AgentProcessProbe::Known(agent);
    }
    if !known_agent_interpreter(&process_name) {
        return AgentProcessProbe::Unknown;
    }
    let args = get_pid_argv(pid).unwrap_or_default();
    let script = args
        .iter()
        .find(|arg| {
            let base = std::path::Path::new(arg)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(arg);
            !arg.starts_with('-')
                && base != process_name
                && !known_agent_interpreter(base)
                && base != "env"
        })
        .cloned();
    if let Some(agent) = script.as_deref().and_then(known_agent_script) {
        return AgentProcessProbe::Known(agent);
    }
    AgentProcessProbe::UnsupportedInterpreter {
        interpreter: process_name,
        script,
    }
}

fn known_agent_interpreter(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "node" | "nodejs" | "python" | "python3")
        || name
            .strip_prefix("python")
            .is_some_and(|suffix| suffix.starts_with(|c: char| c.is_ascii_digit()))
}

fn known_agent_script(script: &str) -> Option<&'static str> {
    let path = std::path::Path::new(script);
    let base = path.file_stem()?.to_str()?;
    if let Some(agent) = known_agent_process(base) {
        return Some(agent);
    }
    let normalized = script.replace('\\', "/");
    if normalized.contains("/pi-coding-agent/") {
        Some("pi")
    } else if normalized.contains("/claude-code/") || normalized.contains("/@anthropic-ai/") {
        Some("claude-code")
    } else if normalized.contains("/@openai/codex/") {
        Some("codex")
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn get_pid_argv(pid: u32) -> Option<Vec<String>> {
    let mut argmax: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            &mut argmax as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || argmax <= 0
    {
        return None;
    }
    let mut buf = vec![0u8; argmax as usize];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || len <= std::mem::size_of::<libc::c_int>()
    {
        return None;
    }
    let argc =
        libc::c_int::from_ne_bytes(buf[..std::mem::size_of::<libc::c_int>()].try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    let bytes = &buf[std::mem::size_of::<libc::c_int>()..len];
    let exec_end = bytes.iter().position(|byte| *byte == 0)?;
    let mut cursor = exec_end + 1;
    while cursor < bytes.len() && bytes[cursor] == 0 {
        cursor += 1;
    }
    let mut args = Vec::with_capacity(argc as usize);
    while args.len() < argc as usize && cursor < bytes.len() {
        let end = bytes[cursor..].iter().position(|byte| *byte == 0)? + cursor;
        args.push(String::from_utf8_lossy(&bytes[cursor..end]).into_owned());
        cursor = end + 1;
    }
    Some(args)
}

#[cfg(target_os = "linux")]
pub(crate) fn get_pid_argv(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        bytes
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn get_pid_argv(pid: u32) -> Option<Vec<String>> {
    let _ = pid;
    None
}

/// Number of live children of `pid`, or why they could not be counted. An
/// error never means "no children": callers that act on absence must treat it
/// as unknown. One of the two terminal-activity signals (alongside the PTY
/// foreground pgid): a shell with children is running something.
///
/// macOS uses `proc_listpids(PROC_PPID_ONLY)` (`<sys/proc_info.h>`), not
/// `proc_listchildpids` (root `AGENTS.md` trap: `EFAULT` on Sonoma).
pub fn pid_child_count(pid: u32) -> std::io::Result<usize> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0i32; 64];
        list_child_pids_into(
            pid,
            buf.as_mut_ptr() as *mut libc::c_void,
            std::mem::size_of_val(&buf) as libc::c_int,
        )
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
            .map(|s| s.split_whitespace().count())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// `proc_listpids(PROC_PPID_ONLY, pid)` into `buf`, as a child count. Apple's
/// libproc wrapper turns a failed syscall into a `0` return with `errno` set
/// (xnu `libsyscall/wrappers/libproc/libproc.c`), the same value as "no
/// children", so `errno` is cleared first and read back to tell them apart.
#[cfg(target_os = "macos")]
fn list_child_pids_into(
    pid: u32,
    buf: *mut libc::c_void,
    size: libc::c_int,
) -> std::io::Result<usize> {
    const PROC_PPID_ONLY: u32 = 6;
    // SAFETY: `__error` returns this thread's errno slot.
    unsafe { *libc::__error() = 0 };
    // SAFETY: the kernel validates `buf`/`size` and fails with EFAULT, never
    // writing outside the range it was given.
    let bytes = unsafe { libc::proc_listpids(PROC_PPID_ONLY, pid, buf, size) };
    let error = std::io::Error::last_os_error();
    if bytes < 0 || (bytes == 0 && error.raw_os_error().is_some_and(|code| code != 0)) {
        return Err(error);
    }
    Ok(bytes as usize / std::mem::size_of::<i32>())
}

fn get_pid_cwd_uncached(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        static LOG_BACKEND_ONCE: LazyLock<()> = LazyLock::new(|| {
            log::info!(
                "pid_cwd: using in-process {} backend",
                pid_cwd_backend_name()
            );
        });
        LazyLock::force(&LOG_BACKEND_ONCE);

        let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
        let info_size = std::mem::size_of::<libc::proc_vnodepathinfo>();
        // SAFETY: `info` points to writable storage of exactly the size
        // requested from libproc. A short result is rejected before init.
        let bytes = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                info.as_mut_ptr().cast(),
                info_size as libc::c_int,
            )
        };
        if bytes as usize != info_size {
            return None;
        }

        // SAFETY: libproc reported that it initialized the full struct.
        let info = unsafe { info.assume_init() };
        let path_ptr = info.pvi_cdir.vip_path.as_ptr().cast::<libc::c_char>();
        // SAFETY: the slice is bounded to the in-struct MAXPATHLEN array;
        // unlike CStr::from_ptr this cannot scan beyond it if the kernel ever
        // returns a malformed record without a trailing NUL.
        let path_bytes = unsafe {
            std::slice::from_raw_parts(
                path_ptr.cast::<u8>(),
                std::mem::size_of_val(&info.pvi_cdir.vip_path),
            )
        };
        let path_len = path_bytes.iter().position(|byte| *byte == 0)?;
        if path_len == 0 {
            return None;
        }
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(&path_bytes[..path_len]));
        // PROC_PIDVNODEPATHINFO's current-directory vnode already guarantees
        // this is a directory; avoid a filesystem stat on the UI thread.
        Some(path)
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{}/cwd", pid)).ok()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "macos")]
fn pid_cwd_backend_name() -> &'static str {
    "libproc"
}

/// The host env's PATH with the Plexi CLI bin directories prepended.
#[track_caller]
pub(crate) fn augmented_pane_path() -> Option<String> {
    augmented_pane_path_from(crate::host::env::var("PATH").as_deref())
}

fn augmented_pane_path_from(current: Option<&str>) -> Option<String> {
    let existing: Vec<PathBuf> = std::env::split_paths(current.unwrap_or_default())
        .filter(|dir| !is_open_shim_dir(dir))
        .collect();
    let mut prepend: Vec<PathBuf> = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dir.as_os_str().is_empty()
            && !existing.iter().any(|p| p == &dir)
            && !prepend.iter().any(|p| p == &dir)
        {
            prepend.push(dir);
        }
    };
    if let Ok(Some(receipt)) = crate::distribution::installed() {
        push_unique(receipt.bin_dir);
    }
    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
    {
        push_unique(home.join(".local/bin"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let cli = crate::cli::setup::cli_name();
            if parent.join(&cli).is_file() {
                push_unique(parent.to_path_buf());
            }
        }
    }
    prepend.extend(existing);
    std::env::join_paths(prepend)
        .ok()
        .map(|s| s.to_string_lossy().into_owned())
}

/// The directory holding the pane `open` shim ([`ensure_open_shim`]).
pub(crate) fn open_shim_dir() -> PathBuf {
    crate::config::config_dir()
        .join("shell-integration")
        .join("bin")
}

/// The pane `open`: one existing path with no flags goes to
/// `<cli> open --pane-only`; anything else, and a path Plexi has no pane for
/// or cannot reach, goes to `/usr/bin/open` with the original arguments.
pub(crate) fn open_shim_script(cli: &str) -> String {
    use crate::cli::file_open::{EXIT_NOT_PANE_HANDLED, EXIT_UNREACHABLE, SHIM_ENV};
    let cli = shell_quote(cli);
    format!(
        r#"#!/bin/sh
# Plexi pane `open` - automatically managed, do not edit.
# Plain `open PATH` shows PATH in a Plexi pane when Plexi has a view for it.
# Everything else is macOS open with the same arguments.
# An inherited errexit or nounset (SHELLOPTS) must not stop it before the fallback.
set +eu
if [ "$#" -eq 1 ] && [ -n "${{PLEXI_SOCKET:-}}" ] && [ -n "${{PLEXI_PANE_ID:-}}" ] && [ -e "$1" ]; then
    case "$1" in
        -* | *://*) ;;
        *)
            if err=$({SHIM_ENV}=1 {cli} open --pane-only -- "$1" 2>&1 >/dev/null); then
                status=0
            else
                status=$?
            fi
            # {EXIT_UNREACHABLE}: never reached Plexi. {EXIT_NOT_PANE_HANDLED}: no Plexi pane for it.
            # 2: an operand the CLI cannot carry (not UTF-8). 127: no CLI.
            case "$status" in
                2 | {EXIT_UNREACHABLE} | {EXIT_NOT_PANE_HANDLED} | 127) ;;
                *)
                    [ -n "$err" ] && printf '%s\n' "$err" >&2
                    exit "$status"
                    ;;
            esac
            ;;
    esac
fi
exec /usr/bin/open "$@"
"#
    )
}

/// Write the pane `open` shim for this channel's CLI, replacing it only
/// when its content changed. A pane may run it while it is replaced, so the
/// new file is staged and renamed into place.
pub(crate) fn ensure_open_shim() -> io::Result<PathBuf> {
    use std::io::Write as _;
    let dir = open_shim_dir();
    let path = dir.join("open");
    let script = open_shim_script(&crate::cli::setup::cli_name());
    if std::fs::read(&path).is_ok_and(|current| current == script.as_bytes()) {
        return Ok(path);
    }
    std::fs::create_dir_all(&dir)?;
    let mut staged = tempfile::NamedTempFile::new_in(&dir)?;
    staged.write_all(script.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        staged
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    staged.persist(&path).map_err(|error| error.error)?;
    log::info!("open_shim: wrote {}", path.display());
    Ok(path)
}

/// Whether `dir` is a Plexi `open` shim directory: this profile's, or any
/// channel's `.plexi*/shell-integration/bin` inherited from another pane.
fn is_open_shim_dir(dir: &Path) -> bool {
    if dir == open_shim_dir() {
        return true;
    }
    let mut parts = dir.components().rev().map(|c| c.as_os_str());
    parts.next() == Some("bin".as_ref())
        && parts.next() == Some("shell-integration".as_ref())
        && parts
            .next()
            .and_then(|profile| profile.to_str())
            .is_some_and(crate::config::is_profile_dir_name)
}

/// `path` without any Plexi `open` shim directory. A host started from an
/// enabled pane inherits one; whether a pane gets the shim is decided per
/// pane ([`prepend_open_shim`]), never inherited.
pub(crate) fn without_open_shim_dirs(path: &str) -> String {
    let kept = std::env::split_paths(path).filter(|dir| !is_open_shim_dir(dir));
    std::env::join_paths(kept)
        .map(|joined| joined.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

/// Put the `open` shim directory first on a pane's PATH.
pub(crate) fn prepend_open_shim(env: &mut HashMap<String, String>) {
    let dir = open_shim_dir();
    let rest: Vec<PathBuf> = env
        .get("PATH")
        .map(|path| {
            std::env::split_paths(path)
                .filter(|entry| !is_open_shim_dir(entry))
                .collect()
        })
        .unwrap_or_default();
    match std::env::join_paths(std::iter::once(dir).chain(rest)) {
        Ok(path) => {
            env.insert("PATH".into(), path.to_string_lossy().into_owned());
        }
        Err(error) => log::warn!("open_shim: PATH left unchanged: {error}"),
    }
}

pub(crate) fn ensure_shell_integration() -> io::Result<PathBuf> {
    let zsh_dir = crate::config::config_dir()
        .join("shell-integration")
        .join("zsh");
    let completions_dir = zsh_dir.join("completions");

    std::fs::create_dir_all(&completions_dir)?;

    let cli = crate::cli::setup::cli_name();
    let stamp_path = completions_dir.join(".build_id");
    let current_build = env!("PLEXI_BUILD_ID");
    let main_comp_path = completions_dir.join(format!("_{cli}"));
    let needs_regen = !main_comp_path.is_file()
        || std::fs::read_to_string(&stamp_path).ok().as_deref() != Some(current_build);
    if needs_regen {
        if let Ok(bytes) = crate::cli::completions::render_completions("zsh", &cli) {
            let _ = std::fs::write(&main_comp_path, bytes);
        }
        if cli != "plexi" {
            let bare_comp_path = completions_dir.join("_plexi");
            if let Ok(bytes) = crate::cli::completions::render_completions("zsh", "plexi") {
                let _ = std::fs::write(&bare_comp_path, bytes);
            }
        }
        let _ = std::fs::write(&stamp_path, current_build);
    }

    // macOS path_helper (/etc/zprofile) and user startup files can move
    // /usr/bin ahead of the `open` shim; put it back first when the pane has it.
    let open_shim_first = format!(
        r#"
__plexi_open_dir={}
if (( ${{path[(Ie)$__plexi_open_dir]}} )); then
    path=("$__plexi_open_dir" ${{path:#$__plexi_open_dir}})
fi
unset __plexi_open_dir
"#,
        shell_quote(&open_shim_dir().to_string_lossy())
    );

    let zprofile = format!(
        r#"# Plexi shell integration — automatically managed, do not edit
fpath=("${{ZDOTDIR}}/completions" $fpath)
__plexi_orig="${{PLEXI_ORIG_ZDOTDIR:-$HOME}}"
__plexi_orig_trimmed="${{__plexi_orig%/}}"
if [[ "$__plexi_orig_trimmed" != "${{ZDOTDIR%/}}" && "$__plexi_orig_trimmed" != */shell-integration/zsh ]]; then
    [[ -f "$__plexi_orig_trimmed/.zprofile" ]] && source "$__plexi_orig_trimmed/.zprofile"
fi
unset __plexi_orig __plexi_orig_trimmed
{open_shim_first}"#
    );

    let zshrc = format!(
        r#"# Plexi shell integration — automatically managed, do not edit
fpath=("${{ZDOTDIR}}/completions" $fpath)
__plexi_orig="${{PLEXI_ORIG_ZDOTDIR:-$HOME}}"
__plexi_orig_trimmed="${{__plexi_orig%/}}"
if [[ "$__plexi_orig_trimmed" != "${{ZDOTDIR%/}}" && "$__plexi_orig_trimmed" != */shell-integration/zsh ]]; then
    [[ -f "$__plexi_orig_trimmed/.zshrc" ]] && source "$__plexi_orig_trimmed/.zshrc"
fi
unset __plexi_orig __plexi_orig_trimmed

if [[ -d "$HOME/.local/bin" && ":$PATH:" != *":$HOME/.local/bin:"* ]]; then
    export PATH="$HOME/.local/bin:$PATH"
fi

if ! command -v plexi >/dev/null 2>&1 && command -v {cli} >/dev/null 2>&1; then
    plexi() {{ {cli} "$@"; }}
fi

if ! (( $+functions[compdef] )); then
    autoload -Uz compinit && compinit -i -d "${{ZDOTDIR}}/.zcompdump-${{ZSH_VERSION}}" >/dev/null 2>&1
fi
if (( $+functions[compdef] )); then
    [[ -r "${{ZDOTDIR}}/completions/_{cli}" ]] && source "${{ZDOTDIR}}/completions/_{cli}"
    [[ -r "${{ZDOTDIR}}/completions/_plexi" ]] && source "${{ZDOTDIR}}/completions/_plexi"
fi

# Re-apply workspace terminal env after user startup files so workspace-scoped
# secrets win over global exports in .zshrc/.zprofile.
if [[ -n "${{PLEXI_TERMINAL_ENV_NAMES:-}}" ]]; then
    for __plexi_env_name in ${{(s.:.)PLEXI_TERMINAL_ENV_NAMES}}; do
        __plexi_value_var="PLEXI_TERMINAL_ENV_VALUE_${{__plexi_env_name}}"
        if [[ -n "${{(P)__plexi_value_var+x}}" ]]; then
            export "${{__plexi_env_name}}=${{(P)__plexi_value_var}}"
            unset "$__plexi_value_var"
        fi
    done
    unset PLEXI_TERMINAL_ENV_NAMES __plexi_env_name __plexi_value_var
fi

# Emit OSC 7 after each prompt so Plexi can track cwd for split inheritance
__plexi_precmd() {{
    printf '\e]7;file://%s%s\a' "$HOST" "$PWD"
}}
precmd_functions+=(__plexi_precmd)
{open_shim_first}"#
    );

    std::fs::write(zsh_dir.join(".zprofile"), zprofile)?;
    std::fs::write(zsh_dir.join(".zshrc"), zshrc)?;

    Ok(zsh_dir)
}

pub(crate) fn ensure_bash_shell_integration() -> io::Result<PathBuf> {
    let bash_dir = crate::config::config_dir()
        .join("shell-integration")
        .join("bash");
    let completions_dir = bash_dir.join("completions");
    std::fs::create_dir_all(&completions_dir)?;

    let cli = crate::cli::setup::cli_name();
    let stamp_path = completions_dir.join(".build_id");
    let current_build = env!("PLEXI_BUILD_ID");
    let main_comp_path = completions_dir.join(&cli);
    let needs_regen = !main_comp_path.is_file()
        || std::fs::read_to_string(&stamp_path).ok().as_deref() != Some(current_build);
    if needs_regen {
        if let Ok(bytes) = crate::cli::completions::render_completions("bash", &cli) {
            let _ = std::fs::write(&main_comp_path, bytes);
        }
        if cli != "plexi" {
            let bare_comp_path = completions_dir.join("plexi");
            if let Ok(bytes) = crate::cli::completions::render_completions("bash", "plexi") {
                let _ = std::fs::write(&bare_comp_path, bytes);
            }
        }
        let _ = std::fs::write(&stamp_path, current_build);
    }

    let comp_dir_str = completions_dir.to_string_lossy();
    let bashrc_path = bash_dir.join(".bashrc");
    let bashrc = format!(
        r#"# Plexi bash shell integration — automatically managed, do not edit
if [ -f /etc/profile ]; then
    . /etc/profile
fi
if [ -f "$HOME/.bash_profile" ]; then
    . "$HOME/.bash_profile"
elif [ -f "$HOME/.bash_login" ]; then
    . "$HOME/.bash_login"
elif [ -f "$HOME/.profile" ]; then
    . "$HOME/.profile"
elif [ -f "$HOME/.bashrc" ]; then
    . "$HOME/.bashrc"
fi

if [ -d "$HOME/.local/bin" ] && case ":$PATH:" in *":$HOME/.local/bin:"*) false ;; *) true ;; esac; then
    export PATH="$HOME/.local/bin:$PATH"
fi

if ! command -v plexi >/dev/null 2>&1 && command -v {cli} >/dev/null 2>&1; then
    plexi() {{ {cli} "$@"; }}
fi

[ -r "{comp_dir_str}/{cli}" ] && . "{comp_dir_str}/{cli}"
[ -r "{comp_dir_str}/plexi" ] && . "{comp_dir_str}/plexi"
"#
    );
    std::fs::write(&bashrc_path, bashrc)?;
    Ok(bashrc_path)
}

pub(crate) fn default_shell_args(shell: &str, agent_pane: bool) -> Vec<String> {
    if !agent_pane && (shell.ends_with("/bash") || shell == "bash") {
        if let Ok(bashrc) = ensure_bash_shell_integration() {
            return vec![
                "--rcfile".to_string(),
                bashrc.to_string_lossy().into_owned(),
                "-i".to_string(),
            ];
        }
    }
    vec!["-l".to_string()]
}

/// Join args into a single shell-safe string for passing to `sh -c` / `zsh -c`.
///
/// Plain `args.join(" ")` loses quote structure — `["c", "ship it"]` becomes
/// `"c ship it"` which zsh re-tokenizes into three words. This function wraps
/// any arg containing whitespace or shell metacharacters in single quotes,
/// with inner `'` escaped as `'\''`.
pub fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn shell_quote(s: &str) -> String {
    let needs_quoting = s.is_empty()
        || s.chars().any(|c| {
            matches!(
                c,
                ' ' | '\t'
                    | '\n'
                    | '"'
                    | '\''
                    | '\\'
                    | '!'
                    | '#'
                    | '$'
                    | '&'
                    | '('
                    | ')'
                    | '*'
                    | ';'
                    | '<'
                    | '>'
                    | '?'
                    | '['
                    | ']'
                    | '^'
                    | '{'
                    | '|'
                    | '}'
                    | '~'
                    | '`'
            )
        });
    if !needs_quoting {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_cwd_fresh_bypasses_recent_cached_directory() {
        let root = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .current_dir(root.path())
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        CWD_CACHE
            .lock()
            .unwrap()
            .insert(pid, (PathBuf::from("/stale-cwd"), Instant::now()));
        let current = get_pid_cwd_fresh(pid);
        child.kill().unwrap();
        child.wait().unwrap();
        CWD_CACHE.lock().unwrap().remove(&pid);
        assert_eq!(
            current.unwrap().canonicalize().unwrap(),
            root.path().canonicalize().unwrap()
        );
        assert!(get_pid_cwd_fresh(pid).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pid_cwd_uses_in_process_libproc_backend() {
        assert_eq!(pid_cwd_backend_name(), "libproc");
        assert_eq!(
            get_pid_cwd_uncached(std::process::id()),
            std::env::current_dir().ok()
        );
    }

    #[test]
    fn shell_join_plain_args_no_quoting() {
        let args = vec!["claude".to_string(), "--version".to_string()];
        assert_eq!(shell_join(&args), "claude --version");
    }

    #[test]
    fn shell_join_multi_word_arg_single_quoted() {
        // Regression: args.join(" ") on ["c", "ship something useful"] → "c ship something useful"
        // zsh re-tokenizes this to 4 words. shell_join must produce "c 'ship something useful'".
        let args = vec!["c".to_string(), "ship something useful".to_string()];
        assert_eq!(shell_join(&args), "c 'ship something useful'");
    }

    #[test]
    fn shell_join_single_quote_in_arg_escaped() {
        let args = vec!["echo".to_string(), "it's alive".to_string()];
        assert_eq!(shell_join(&args), r"echo 'it'\''s alive'");
    }

    #[test]
    fn shell_join_empty_arg_quoted() {
        let args = vec!["echo".to_string(), String::new()];
        assert_eq!(shell_join(&args), "echo ''");
    }

    #[test]
    fn shell_join_special_chars_quoted() {
        let args = vec!["echo".to_string(), "$HOME".to_string()];
        assert_eq!(shell_join(&args), "echo '$HOME'");
    }

    #[test]
    fn shell_env_name_validation_accepts_posix_names() {
        assert!(is_shell_env_name("OPENROUTER_API_KEY"));
        assert!(is_shell_env_name("_PLEXI_TEST"));
        assert!(is_shell_env_name("A1"));
    }

    #[test]
    fn shell_env_name_validation_rejects_unsafe_names() {
        assert!(!is_shell_env_name(""));
        assert!(!is_shell_env_name("1PASSWORD"));
        assert!(!is_shell_env_name("BAD-NAME"));
        assert!(!is_shell_env_name("BAD:NAME"));
        assert!(!is_shell_env_name("BAD NAME"));
    }

    #[test]
    fn known_agent_process_maps_canonical_names() {
        assert_eq!(known_agent_process("codex"), Some("codex"));
        assert_eq!(known_agent_process("claude"), Some("claude-code"));
        assert_eq!(known_agent_process("pi"), Some("pi"));
        assert_eq!(known_agent_process("zsh"), None);
        assert_eq!(known_agent_process("vim"), None);
        // Exact match on the INVOKED name only — `get_pid_name` owns
        // normalizing a symlinked install back to its invoked basename, so
        // a resolved payload name must never reach (or match) this table.
        assert_eq!(known_agent_process("codex-aarch64-apple-darwin"), None);
    }

    #[cfg(unix)]
    #[test]
    fn interpreter_script_argv_identifies_agent_through_shebang_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "plexi-interpreter-agent-{}-{}",
            std::process::id(),
            crate::platform::clock::now_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let script = dir.join("cli.py");
        std::fs::write(
            &script,
            "#!/usr/bin/env python3\nimport time\ntime.sleep(30)\n",
        )
        .expect("write script");
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let alias = dir.join("pi");
        std::os::unix::fs::symlink(&script, &alias).expect("symlink");

        let mut child = std::process::Command::new(&alias)
            .spawn()
            .expect("spawn interpreter-shaped agent");
        std::thread::sleep(std::time::Duration::from_millis(100));
        let probe = get_pid_agent_probe(child.id());
        let process_name = get_pid_name(child.id());
        let argv = get_pid_argv(child.id());
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(
            probe,
            AgentProcessProbe::Known("pi"),
            "process_name={process_name:?} argv={argv:?}"
        );
    }

    /// A fork keeps the parent's `comm` until `execve`. On a busy runner that
    /// window is visible: Linux then reports the test thread's name, truncated
    /// to 15 bytes (`host::shell::te`), instead of the invoked basename.
    fn wait_for_pid_name(pid: u32, expected: &str) -> Option<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let name = get_pid_name(pid);
            if name.as_deref() == Some(expected) || std::time::Instant::now() >= deadline {
                return name;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn get_pid_name_reports_the_exec_basename() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
        let name = wait_for_pid_name(child.id(), "sleep");
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(name.as_deref(), Some("sleep"));
    }

    /// The Homebrew codex cask is a symlink (`codex ->
    /// codex-aarch64-apple-darwin`), and macOS names a process exec'd through
    /// a symlink after the RESOLVED target — so identity must come from the
    /// as-invoked path, not `proc_name`. This pins the exact failure that
    /// made a booted Codex invisible to the agent detector (PR #2510 round 2).
    #[cfg(unix)]
    #[test]
    fn get_pid_name_reports_the_invoked_name_through_a_symlink() {
        let dir = std::env::temp_dir().join(format!("plexi-symlink-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let link = dir.join("codex");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/bin/sleep", &link).expect("symlink");
        let mut child = std::process::Command::new(&link)
            .arg("30")
            .spawn()
            .expect("spawn through symlink");
        let name = wait_for_pid_name(child.id(), "codex");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(name.as_deref(), Some("codex"));
    }

    #[test]
    fn get_pid_name_none_for_dead_pid() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("0")
            .spawn()
            .expect("spawn sleep");
        let _ = child.wait();
        assert_eq!(get_pid_name(child.id()), None);
    }

    #[test]
    fn resolve_orig_zdotdir_rejects_plexi_integration_directories() {
        let home = "/Users/tester";
        assert_eq!(resolve_orig_zdotdir(None, None, home), home);
        assert_eq!(
            resolve_orig_zdotdir(Some("/Users/tester/.config/zsh"), None, home),
            "/Users/tester/.config/zsh"
        );
        assert_eq!(
            resolve_orig_zdotdir(
                Some("/Users/tester/.plexi-alpha/shell-integration/zsh"),
                None,
                home
            ),
            home
        );
        assert_eq!(
            resolve_orig_zdotdir(
                None,
                Some("/Users/tester/.plexi-beta/shell-integration/zsh/"),
                home
            ),
            home
        );
        assert_eq!(
            resolve_orig_zdotdir(
                Some("/Users/tester/.plexi-pr-42/shell-integration/zsh"),
                Some("/Users/tester/.config/zsh"),
                home,
            ),
            "/Users/tester/.config/zsh"
        );
    }

    #[test]
    fn zsh_integration_scripts_guard_against_self_sourcing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _profile_guard = crate::config::set_test_profile_dir(tmp.path().join("profile"));
        let zsh_dir = ensure_shell_integration().expect("shell integration");
        for script in [".zprofile", ".zshrc"] {
            let text = std::fs::read_to_string(zsh_dir.join(script)).expect("generated script");
            assert!(text.contains("!= \"${ZDOTDIR%/}\""));
            assert!(text.contains("!= */shell-integration/zsh"));
        }
    }

    /// Stint 1396: a real grandchild is counted, a process with none counts
    /// zero, and both are `Ok` (never an error read as absence).
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn pid_child_count_sees_real_children() {
        let mut parent = std::process::Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 30 & wait"])
            .spawn()
            .expect("spawn sh");
        let mut leaf = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let count = loop {
            let count = pid_child_count(parent.id()).expect("count children");
            if count > 0 || std::time::Instant::now() > deadline {
                break count;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(count, 1, "the sh's sleep child is seen");
        assert_eq!(pid_child_count(leaf.id()).expect("count children"), 0);
        let _ = parent.kill();
        let _ = leaf.kill();
        let _ = parent.wait();
        let _ = leaf.wait();
    }

    /// Stint 1396: Apple's wrapper reports a failed listing as `0`, the same
    /// as "no children". With a real child present, a buffer the kernel cannot
    /// write fails with EFAULT, and the count must be an error, not `Ok(0)`.
    #[cfg(target_os = "macos")]
    #[test]
    fn child_count_failure_is_an_error_not_zero() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let unwritable = 8usize as *mut libc::c_void;
        let result = list_child_pids_into(std::process::id(), unwritable, 256);
        let _ = child.kill();
        let _ = child.wait();
        let error = result.expect_err("a failed listing is an error");
        assert_eq!(error.raw_os_error(), Some(libc::EFAULT), "{error}");
    }

    /// One run of the generated `open` shim: a stub CLI that records its
    /// arguments and exits `cli_exit`, and a stub in place of `/usr/bin/open`.
    struct ShimRun {
        cli: Option<String>,
        os: Option<String>,
        status: i32,
        stderr: String,
    }

    fn run_open_shim(args: &[&str], cli_exit: i32, in_pane: bool) -> ShimRun {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join("Foo.app")).unwrap();
        for name in ["file.md", "paper.pdf", "run.command"] {
            std::fs::write(work.join(name), "x").unwrap();
        }
        let cli_log = dir.path().join("cli.log");
        let os_log = dir.path().join("os.log");
        let stub = |name: &str, log: &Path, exit: i32| {
            let path = dir.path().join(name);
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\nprintf '%s|' \"${{PLEXI_OPEN_SHIM:-}}\" \"$@\" > '{}'\n\
                     [ {exit} -eq 0 ] || echo 'error: refused' >&2\nexit {exit}\n",
                    log.display()
                ),
            )
            .unwrap();
            path
        };
        let cli = stub("plexi-stub", &cli_log, cli_exit);
        let os = stub("os-open", &os_log, 0);
        let script = open_shim_script(&cli.to_string_lossy());
        assert_eq!(script.matches("/usr/bin/open").count(), 1, "{script}");
        let shim = dir.path().join("open");
        std::fs::write(
            &shim,
            script.replace("/usr/bin/open", &os.to_string_lossy()),
        )
        .unwrap();
        for path in [&shim, &cli, &os] {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut command = std::process::Command::new(&shim);
        command
            .args(args)
            .current_dir(&work)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            // Every run inherits errexit and nounset: the shim must still decide.
            .env("SHELLOPTS", "errexit:nounset");
        if in_pane {
            command
                .env("PLEXI_SOCKET", "/tmp/x.sock")
                .env("PLEXI_PANE_ID", "7");
        }
        let output = command.output().unwrap();
        ShimRun {
            cli: std::fs::read_to_string(&cli_log).ok(),
            os: std::fs::read_to_string(&os_log).ok(),
            status: output.status.code().unwrap(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    #[test]
    fn open_shim_sends_one_existing_path_to_plexi_open() {
        let run = run_open_shim(&["file.md"], 0, true);
        assert_eq!(run.cli.as_deref(), Some("1|open|--pane-only|--|file.md|"));
        assert_eq!((run.os, run.status), (None, 0));
    }

    #[test]
    fn open_shim_passes_flags_urls_and_several_paths_to_the_os_unchanged() {
        for args in [
            &["-a", "Safari", "file.md"][..],
            &["-R", "file.md"],
            &["https://example.com"],
            &["file.md", "paper.pdf"],
            &["missing.md"],
            &[],
        ] {
            let run = run_open_shim(args, 0, true);
            assert_eq!(run.cli, None, "{args:?} must not reach plexi");
            let expected: String = args.iter().map(|a| format!("{a}|")).collect();
            assert_eq!(
                run.os.as_deref(),
                Some(format!("|{expected}").as_str()),
                "{args:?}"
            );
        }
    }

    #[test]
    fn open_shim_falls_back_to_the_os_only_for_no_pane_or_unreachable() {
        use crate::cli::file_open::{EXIT_NOT_PANE_HANDLED, EXIT_UNREACHABLE};
        // An app, a PDF and a Terminal script have no Plexi pane.
        for target in ["Foo.app", "paper.pdf", "run.command"] {
            let run = run_open_shim(&[target], EXIT_NOT_PANE_HANDLED, true);
            assert!(run.cli.is_some(), "{target}");
            assert_eq!(run.os, Some(format!("|{target}|")), "{target}");
            assert_eq!(run.stderr, "", "the decline is not an error: {target}");
        }
        let run = run_open_shim(&["file.md"], EXIT_UNREACHABLE, true);
        assert_eq!(run.os.as_deref(), Some("|file.md|"));
        let run = run_open_shim(&["file.md"], 0, false);
        assert_eq!(run.cli, None, "outside a pane plexi is never asked");
        assert_eq!(run.os.as_deref(), Some("|file.md|"));
    }

    #[test]
    fn open_shim_reports_a_refusal_and_never_calls_the_os() {
        use crate::cli::file_open::EXIT_NO_REPLY;
        // A refusal, and a request Plexi got but did not answer (it may still
        // open it): reported, never opened a second time by the OS.
        for code in [1, EXIT_NO_REPLY] {
            let run = run_open_shim(&["file.md"], code, true);
            assert!(run.cli.is_some());
            assert_eq!(run.os, None, "exit {code}");
            assert_eq!(run.status, code);
            assert_eq!(run.stderr, "error: refused\n");
        }
    }

    /// The CLI rejects an operand it cannot carry (a non-UTF-8 name) as a
    /// usage error before any request: macOS opens it instead.
    #[test]
    fn open_shim_hands_an_operand_the_cli_rejects_to_the_os() {
        let run = run_open_shim(&["file.md"], 2, true);
        assert!(run.cli.is_some());
        assert_eq!(run.os.as_deref(), Some("|file.md|"));
    }

    #[test]
    fn open_shim_dir_is_first_on_the_pane_path_once() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let dir = open_shim_dir().display().to_string();
        let mut env = HashMap::from([("PATH".to_string(), format!("/usr/bin:{dir}:/bin"))]);
        prepend_open_shim(&mut env);
        assert_eq!(env["PATH"], format!("{dir}:/usr/bin:/bin"));
        let beta = "/Users/x/.plexi-beta/shell-integration/bin";
        assert_eq!(
            without_open_shim_dirs(&format!("{beta}:{dir}:/usr/bin:/x/shell-integration/bin")),
            "/usr/bin:/x/shell-integration/bin",
            "every channel's shim dir goes; a look-alike outside a profile stays"
        );
        assert_eq!(
            without_open_shim_dirs(
                "/p/.plexiglass/shell-integration/bin:/p/.plexi/shell-integration/bin"
            ),
            "/p/.plexiglass/shell-integration/bin"
        );
        let written = ensure_open_shim().unwrap();
        assert_eq!(written, open_shim_dir().join("open"));
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&written).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    /// path_helper in /etc/zprofile and user dotfiles put /usr/bin first; the
    /// zsh integration moves the shim back to the front, only when present.
    #[test]
    fn zsh_integration_moves_the_open_shim_back_to_the_front() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let zdotdir = ensure_shell_integration().unwrap();
        let user = tempfile::tempdir().unwrap();
        let shim = open_shim_dir().display().to_string();
        for (file, start, expected) in [
            (
                ".zprofile",
                format!("/usr/bin:/bin:{shim}"),
                format!("{shim}:/usr/bin:/bin"),
            ),
            (
                ".zshrc",
                format!("/usr/bin:{shim}:/bin"),
                format!("{shim}:/usr/bin:/bin"),
            ),
            (
                ".zprofile",
                "/usr/bin:/bin".to_string(),
                "/usr/bin:/bin".to_string(),
            ),
        ] {
            let output = std::process::Command::new("/bin/zsh")
                .args(["-f", "-c", &format!("source {file:?}; print -r -- $PATH")])
                .current_dir(&zdotdir)
                .env_clear()
                .env("PATH", &start)
                .env("HOME", user.path())
                .env("ZDOTDIR", &zdotdir)
                .env("PLEXI_ORIG_ZDOTDIR", user.path())
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                expected,
                "{file} {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
