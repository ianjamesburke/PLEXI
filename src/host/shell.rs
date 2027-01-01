#[cfg(test)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};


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
    #[cfg(test)]
    if let Some(shell) = TEST_SHELL_OVERRIDE.with(|override_slot| override_slot.borrow().clone()) {
        return shell;
    }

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

/// A terminal's complete environment: the host env (`crate::host::env`) plus
/// the terminal settings below. The pane starts from exactly this map.
#[track_caller]
pub(crate) fn build_env() -> HashMap<String, String> {
    let mut env: HashMap<String, String> = crate::host::env::vars().into_iter().collect();

    env.insert("TERM".into(), "xterm-256color".into());
    log::info!("shell::build_env: TERM=xterm-256color");
    env.insert("COLORTERM".into(), "truecolor".into());
    env.insert("PLEXI_RUNNING".into(), "1".into());
    if let Some(channel) = crate::config::build_channel() {
        log::info!("shell::build_env: PLEXI_CHANNEL={channel}");
        env.insert("PLEXI_CHANNEL".into(), channel);
    }
    env.insert(
        "PLEXI_CONFIG_DIR".into(),
        crate::config::config_dir().display().to_string(),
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

    let shell = detect_shell();
    if shell_name(&shell) == "cmd" {
        let prompt = super::reported_cwd::cmd_prompt(env.get("PROMPT").map(String::as_str));
        env.insert("PROMPT".into(), prompt);
    }

    // ZDOTDIR injection for zsh shell integration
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
    #[cfg(windows)]
    {
        windows_child_count(pid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = pid;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// Children from one snapshot of every process. A console's own helper,
/// `conhost.exe`, is not something the user started.
#[cfg(windows)]
fn windows_child_count(pid: u32) -> std::io::Result<usize> {
    use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    if pid == 0 {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    // SAFETY: plain flags; the handle is checked and owned below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the handle is live and owned nowhere else.
    let _owned = unsafe { OwnedHandle::from_raw_handle(snapshot.cast()) };
    // SAFETY: an all-zero entry is valid; the size field is what Windows reads.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: the snapshot is live and `entry` is writable, here and below.
    if unsafe { Process32FirstW(snapshot, &mut entry) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut count = 0;
    loop {
        if entry.th32ParentProcessID == pid {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if !name.eq_ignore_ascii_case("conhost.exe") {
                count += 1;
            }
        }
        if unsafe { Process32NextW(snapshot, &mut entry) } == 0 {
            return Ok(count);
        }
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


fn augmented_pane_path_from(current: Option<&str>) -> Option<String> {
    let existing: Vec<PathBuf> = std::env::split_paths(current.unwrap_or_default()).collect();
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

    let zprofile = r#"# Plexi shell integration — automatically managed, do not edit
fpath=("${ZDOTDIR}/completions" $fpath)
__plexi_orig="${PLEXI_ORIG_ZDOTDIR:-$HOME}"
__plexi_orig_trimmed="${__plexi_orig%/}"
if [[ "$__plexi_orig_trimmed" != "${ZDOTDIR%/}" && "$__plexi_orig_trimmed" != */shell-integration/zsh ]]; then
    [[ -f "$__plexi_orig_trimmed/.zprofile" ]] && source "$__plexi_orig_trimmed/.zprofile"
fi
unset __plexi_orig __plexi_orig_trimmed
"#;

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

# Emit OSC 7 after each prompt so Plexi can track cwd for split inheritance
__plexi_precmd() {{
    printf '\e]7;file://%s%s\a' "$HOST" "$PWD"
}}
precmd_functions+=(__plexi_precmd)
"#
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

/// The shell's name without its folder or `.exe`, in lower case.
pub(crate) fn shell_name(shell: &str) -> String {
    Path::new(shell)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub(crate) fn default_shell_args(shell: &str) -> Vec<String> {
    match shell_name(shell).as_str() {
        "powershell" | "pwsh" => {
            return ["-NoLogo", "-NoExit", "-Command", super::reported_cwd::POWERSHELL_PROMPT]
                .map(String::from)
                .to_vec();
        }
        "cmd" => return Vec::new(),
        "bash" if cfg!(unix) => {
            if let Ok(bashrc) = ensure_bash_shell_integration() {
                return vec![
                    "--rcfile".to_string(),
                    bashrc.to_string_lossy().into_owned(),
                    "-i".to_string(),
                ];
            }
        }
        _ => {}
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
    if cfg!(windows) {
        return windows_shell_join(args, shell_name(&detect_shell()) == "cmd");
    }
    args.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`shell_join`] for cmd, or else PowerShell.
fn windows_shell_join(args: &[String], cmd: bool) -> String {
    let plain = |arg: &str| {
        !arg.is_empty()
            && arg
                .chars()
                .all(|c| c.is_alphanumeric() || r"\:/._-+=~".contains(c))
    };
    let quoted = args.iter().map(|arg| {
        if plain(arg) {
            arg.clone()
        } else if cmd {
            format!("\"{arg}\"")
        } else {
            format!("'{}'", arg.replace('\'', "''"))
        }
    });
    let line = quoted.collect::<Vec<_>>().join(" ");
    // PowerShell prints a quoted first word; `&` runs it.
    if line.starts_with('\'') {
        format!("& {line}")
    } else {
        line
    }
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

    #[cfg(unix)]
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
    fn windows_shell_join_runs_a_quoted_program() {
        let args = [r"C:\Program Files\x.exe", "it's", "$HOME", r"C:\a"].map(String::from);
        assert_eq!(
            windows_shell_join(&args, false),
            r"& 'C:\Program Files\x.exe' 'it''s' '$HOME' C:\a"
        );
        assert_eq!(
            windows_shell_join(&args[..2], true),
            r#""C:\Program Files\x.exe" "it's""#
        );
    }

    #[test]
    fn shell_join_plain_args_no_quoting() {
        let args = vec!["claude".to_string(), "--version".to_string()];
        assert_eq!(shell_join(&args), "claude --version");
    }

    #[cfg(unix)]
    #[test]
    fn shell_join_multi_word_arg_single_quoted() {
        // Regression: args.join(" ") on ["c", "ship something useful"] → "c ship something useful"
        // zsh re-tokenizes this to 4 words. shell_join must produce "c 'ship something useful'".
        let args = vec!["c".to_string(), "ship something useful".to_string()];
        assert_eq!(shell_join(&args), "c 'ship something useful'");
    }

    #[cfg(unix)]
    #[test]
    fn shell_join_single_quote_in_arg_escaped() {
        let args = vec!["echo".to_string(), "it's alive".to_string()];
        assert_eq!(shell_join(&args), r"echo 'it'\''s alive'");
    }

    #[cfg(unix)]
    #[test]
    fn shell_join_empty_arg_quoted() {
        let args = vec!["echo".to_string(), String::new()];
        assert_eq!(shell_join(&args), "echo ''");
    }

    #[cfg(unix)]
    #[test]
    fn shell_join_special_chars_quoted() {
        let args = vec!["echo".to_string(), "$HOME".to_string()];
        assert_eq!(shell_join(&args), "echo '$HOME'");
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(windows)]
    #[test]
    fn pid_child_count_sees_real_children() {
        let mut leaf = std::process::Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >NUL"])
            .spawn()
            .expect("spawn cmd");
        assert!(pid_child_count(std::process::id()).expect("count children") > 0);
        let _ = leaf.kill();
        let _ = leaf.wait();
        assert!(pid_child_count(0).is_err(), "an unknown shell is not idle");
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

}
