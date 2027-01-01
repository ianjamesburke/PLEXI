//! The environment the host's children get, held as data (stint 2066).
//!
//! A GUI launch inherits a minimal environment, so a host asks the user's
//! login shell for its PATH and env. The answer is never written into the
//! process environment: it is merged with the launcher's env into one
//! [`HostEnv`], and every subprocess and every read of a variable the login
//! shell can supply goes through this module (`env_guard_tests` enforces
//! it). The probe runs on background threads from the moment a host launch
//! is claimed, so it overlaps window and GPU setup; a reader that needs the
//! value before it is ready waits, and the wait is logged with its caller.
//!
//! Without a probe (every CLI command, and tests that inject nothing) the
//! accessors read the live process environment, which is the user's
//! terminal env.

#[cfg(test)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use plexi_distribution::bounded::Helper;

/// A login shell that has not answered by now is hung in the user's profile
/// chain (a prompt, a network call, a `sudo`); the host goes on without it.
pub(crate) const LOGIN_SHELL_PROBE_LIMIT: Duration = Duration::from_secs(15);

/// Past the probe limit a reader still allows the helper's drain and kill
/// time before it stops waiting and takes the fallback.
const PROBE_WAIT_MARGIN: Duration = Duration::from_secs(5);

/// Color-suppression vars that describe the *launcher's* output, not a pane's.
///
/// `NO_COLOR` / `FORCE_COLOR=0` exported by whatever started the host (a
/// sandbox session, CI wrapper, agent harness) would reach every child, and
/// chalk/supports-color/Node's `getColorDepth` put them ahead of `COLORTERM`,
/// so a pane advertising truecolor still renders monochrome. A user who wants
/// them in panes sets them in their shell rc, which the pane's login shell
/// sources.
const LAUNCHER_COLOR_OVERRIDES: &[&str] = &["NO_COLOR", "FORCE_COLOR"];

/// Never adopted from the login shell: either already correct in the
/// launcher's env or set explicitly for each child (`build_env`). PATH is
/// handled by its own probe. A raw process-env read of any of these except
/// PATH sees the same value the host env holds.
pub(crate) const SKIP: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "COLORTERM",
    "NO_COLOR",
    "FORCE_COLOR",
    "TERMINFO",
    "SHLVL",
    "OLDPWD",
    "PWD",
    "_",
    "PS1",
    "PS2",
    "XPC_FLAGS",
    "XPC_SERVICE_NAME",
    "APPLE_SECURITY_ASSESSMENT",
    "COMMAND_MODE",
    "SECURITYSESSIONID",
    "SSH_AUTH_SOCK",
];

/// The launcher env minus its color overrides, plus the login PATH (or the
/// fallback PATH), plus login-shell vars the launcher lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostEnv {
    vars: HashMap<String, String>,
}

impl HostEnv {
    /// Merge a launcher env with what the login shell answered. `None` for a
    /// probe means it failed or timed out: the fallback PATH, nothing
    /// adopted. The launcher wins every conflict except PATH. Production
    /// merges through [`start_login_probe`]; tests build one here.
    #[cfg(test)]
    pub(crate) fn resolve(
        launcher: impl IntoIterator<Item = (OsString, OsString)>,
        login_path: Option<String>,
        login_env: Option<HashMap<String, String>>,
    ) -> Self {
        Self::merge(launcher_vars(launcher), login_path, login_env)
    }

    fn merge(
        mut vars: HashMap<String, String>,
        login_path: Option<String>,
        login_env: Option<HashMap<String, String>>,
    ) -> Self {
        let path = match login_path {
            Some(path) => {
                log::info!("host_env: login-shell PATH: {path}");
                Some(path)
            }
            None => {
                let fallback =
                    fallback_path_with_homebrew(vars.get("PATH").map(String::as_str).unwrap_or(""));
                if let Some(path) = &fallback {
                    log::info!("host_env: login-shell PATH unavailable, fallback PATH: {path}");
                }
                fallback
            }
        };
        if let Some(path) = path {
            vars.insert("PATH".into(), path);
        }
        let mut adopted: Vec<String> = Vec::new();
        for (k, v) in login_env.unwrap_or_default() {
            if SKIP.contains(&k.as_str()) || vars.contains_key(&k) {
                continue;
            }
            adopted.push(k.clone());
            vars.insert(k, v);
        }
        if !adopted.is_empty() {
            adopted.sort();
            log::info!(
                "host_env: adopted {} env vars from login shell: [{}]",
                adopted.len(),
                adopted.join(", ")
            );
        }
        Self { vars }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    pub(crate) fn vars(&self) -> &HashMap<String, String> {
        &self.vars
    }
}

/// The launcher env as UTF-8 pairs without its color overrides. A non-UTF-8
/// name or value cannot be carried and is dropped, logged by name only.
fn launcher_vars(
    launcher: impl IntoIterator<Item = (OsString, OsString)>,
) -> HashMap<String, String> {
    let mut vars = HashMap::new();
    let mut scrubbed = Vec::new();
    for (name, value) in launcher {
        match (name.into_string(), value.into_string()) {
            (Ok(name), Ok(value)) => {
                if LAUNCHER_COLOR_OVERRIDES.contains(&name.as_str()) {
                    scrubbed.push(format!("{name}={value}"));
                } else if cfg!(windows) && name.eq_ignore_ascii_case("PATH") {
                    // Windows spells it `Path`; every reader here asks for `PATH`.
                    vars.insert("PATH".into(), value);
                } else {
                    vars.insert(name, value);
                }
            }
            (Ok(name), Err(_)) => {
                log::info!("host_env: dropped launcher var {name}: value is not UTF-8");
            }
            (Err(name), _) => log::info!(
                "host_env: dropped launcher var {}: name is not UTF-8",
                name.to_string_lossy()
            ),
        }
    }
    if !scrubbed.is_empty() {
        scrubbed.sort();
        log::info!(
            "host_env: scrubbed launcher color overrides from child env: [{}]",
            scrubbed.join(", ")
        );
    }
    vars
}

fn fallback_path_with_homebrew(current: &str) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let extras = [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
    ];
    let missing: Vec<&str> = extras
        .into_iter()
        .filter(|p| !current.split(':').any(|seg| seg == *p))
        .collect();
    if missing.is_empty() {
        return None;
    }
    let prefix = missing.join(":");
    if current.is_empty() {
        Some(prefix)
    } else {
        Some(format!("{prefix}:{current}"))
    }
}

/// The running host's probe: started once, answered once.
struct Probe {
    started: Instant,
    /// What a reader gets when the probe never answers.
    fallback: Arc<HostEnv>,
    result: Mutex<Option<Arc<HostEnv>>>,
    ready: Condvar,
}

static PROBE: OnceLock<Probe> = OnceLock::new();

impl Probe {
    fn finish(&self, env: Arc<HostEnv>) {
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(env);
        self.ready.notify_all();
    }

    fn wait(&self, caller: &Location<'_>) -> Arc<HostEnv> {
        let result = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(env) = result.as_ref() {
            return Arc::clone(env);
        }
        let waited = Instant::now();
        let remaining =
            (LOGIN_SHELL_PROBE_LIMIT + PROBE_WAIT_MARGIN).saturating_sub(self.started.elapsed());
        let (result, _) = self
            .ready
            .wait_timeout_while(result, remaining, |r| r.is_none())
            .unwrap_or_else(|e| e.into_inner());
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        match result.as_ref() {
            Some(env) => {
                log::info!(
                    "host_env: {caller} on thread {thread} waited {}ms for the login-shell probe",
                    waited.elapsed().as_millis()
                );
                Arc::clone(env)
            }
            None => {
                log::warn!(
                    "host_env: {caller} on thread {thread} gave up on the login-shell probe after {}ms; using the launcher env and fallback PATH",
                    waited.elapsed().as_millis()
                );
                Arc::clone(&self.fallback)
            }
        }
    }
}

/// Start the login-shell probes for a claimed host launch. Both probes run
/// concurrently on their own threads, in `cwd` when the launch adopted a
/// workspace (version managers resolve PATH per directory). The probe shell
/// gets the launcher env minus its color overrides.
pub(crate) fn start_login_probe(cwd: Option<PathBuf>) {
    let base = launcher_vars(std::env::vars_os());
    let fallback = Arc::new(HostEnv::merge(base.clone(), None, None));
    let probe = Probe {
        started: Instant::now(),
        fallback,
        result: Mutex::new(None),
        ready: Condvar::new(),
    };
    if PROBE.set(probe).is_err() {
        log::warn!("host_env: login-shell probe already started; ignoring a second start");
        return;
    }
    // Windows has no login shell to ask; it keeps the account's variables.
    if cfg!(windows) {
        let account = account_vars().map(|mut account| {
            // Names there ignore case, so `Path` must not join `PATH`.
            account.retain(|name, _| !base.keys().any(|kept| kept.eq_ignore_ascii_case(name)));
            account
        });
        if let Some(probe) = PROBE.get() {
            probe.finish(Arc::new(HostEnv::merge(base, None, account)));
        }
        return;
    }
    log::info!("host_env: login-shell probe started");
    let shell = crate::host::shell::detect_shell();
    let spawned = std::thread::Builder::new()
        .name("login-env-probe".into())
        .spawn(move || run_probes(shell, base, cwd));
    if let Err(error) = spawned {
        log::error!("host_env: could not start the login-shell probe thread: {error}");
        if let Some(probe) = PROBE.get() {
            probe.finish(Arc::clone(&probe.fallback));
        }
    }
}

/// What a new Windows session of this account starts with: the variables set
/// for the machine and for the user.
#[cfg(windows)]
fn account_vars() -> Option<HashMap<String, String>> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
    use windows_sys::Win32::System::Environment::{
        CreateEnvironmentBlock, DestroyEnvironmentBlock,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = std::ptr::null_mut();
    let mut block: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: both calls write to live locals, and the token is closed once.
    let made = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut token) == 0 {
            false
        } else {
            let made = CreateEnvironmentBlock(&mut block, token, 0) != 0;
            CloseHandle(token);
            made
        }
    };
    if !made {
        let error = std::io::Error::last_os_error();
        log::warn!("host_env: could not read the account's variables: {error}");
        return None;
    }
    let mut vars = HashMap::new();
    let mut next = block.cast::<u16>().cast_const();
    loop {
        // SAFETY: the block is NUL-ended UTF-16 strings, and an empty one ends it.
        let text = unsafe {
            let len = (0..).take_while(|&at| *next.add(at) != 0).count();
            let text = std::slice::from_raw_parts(next, len);
            next = next.add(len + 1);
            text
        };
        if text.is_empty() {
            break;
        }
        let text = String::from_utf16_lossy(text);
        // Names such as `=C:` hold a drive's folder, not a variable.
        if let Some((name, value)) = text.split_once('=').filter(|(name, _)| !name.is_empty()) {
            vars.insert(name.to_string(), value.to_string());
        }
    }
    // SAFETY: the block came from CreateEnvironmentBlock and is not used again.
    unsafe { DestroyEnvironmentBlock(block) };
    Some(vars)
}

#[cfg(not(windows))]
fn account_vars() -> Option<HashMap<String, String>> {
    None
}

fn run_probes(shell: String, base: HashMap<String, String>, cwd: Option<PathBuf>) {
    let Some(probe) = PROBE.get() else {
        return;
    };
    let pairs: Vec<(String, String)> = base.clone().into_iter().collect();
    let path_probe = {
        let (shell, pairs, cwd) = (shell.clone(), pairs.clone(), cwd.clone());
        std::thread::Builder::new()
            .name("login-path-probe".into())
            .spawn(move || probe_login_shell_path(&shell, &pairs, cwd.as_deref()))
    };
    let login_env = probe_login_shell_env(&shell, &pairs, cwd.as_deref());
    let login_path = match path_probe {
        Ok(handle) => handle.join().unwrap_or_else(|_| {
            log::error!("host_env: the login-shell PATH probe thread panicked");
            None
        }),
        Err(error) => {
            log::warn!("host_env: PATH probe thread failed to start ({error}); probing in turn");
            probe_login_shell_path(&shell, &pairs, cwd.as_deref())
        }
    };
    let outcome = format!(
        "path={} env={}",
        if login_path.is_some() { "ok" } else { "failed" },
        if login_env.is_some() { "ok" } else { "failed" },
    );
    probe.finish(Arc::new(HostEnv::merge(base, login_path, login_env)));
    log::info!(
        "host_env: login-shell probe finished in {}ms ({outcome})",
        probe.started.elapsed().as_millis()
    );
}

/// Run a one-shot login-shell probe fully isolated from the launching session.
///
/// Plexi may be launched attached to a terminal. A login/interactive shell
/// spawned to read the user's env or PATH otherwise inherits that
/// controlling terminal, so anything the profile chain touches (job control,
/// `sudo`, `tput`) can steal the user's keystrokes or write onto their
/// prompt.
///
/// `plexi_distribution::bounded::Helper` gives the probe its own session with
/// no controlling terminal, a null stdin and file-captured output, and kills
/// the probe and its descendants at `limit` and when it exits: a background
/// job the profile starts dies with the probe. Output past the capture limit,
/// a non-zero exit or a timeout is None, so nothing partial is adopted.
/// Captured stderr is routed to the channel log, never silently discarded.
/// The shell gets exactly `env`, in `cwd` when given.
pub(crate) fn run_login_shell_probe(
    shell: &str,
    args: &[&str],
    limit: Duration,
    env: &[(String, String)],
    cwd: Option<&Path>,
) -> Option<plexi_distribution::bounded::Output> {
    let what = format!("login-shell probe `{shell} {}`", args.join(" "));
    let mut helper = Helper::new(shell);
    helper.args(args).env_clear();
    for (k, v) in env {
        helper.env(k, v);
    }
    if let Some(cwd) = cwd {
        helper.current_dir(cwd);
    }
    let output = match helper.run(&what, limit) {
        Ok(output) => output,
        Err(error) => {
            log::warn!("Login-shell probe failed: {error}");
            return None;
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        log::warn!("{what} wrote to stderr: {stderr}");
    }
    Some(output)
}

fn probe_login_shell_env(
    shell: &str,
    env: &[(String, String)],
    cwd: Option<&Path>,
) -> Option<HashMap<String, String>> {
    // `-i -l`: interactive + login. Login alone loads `~/.zprofile` /
    // `~/.zlogin` but NOT `~/.zshrc`, so secrets sourced from `.zshrc` (e.g.
    // `~/.zsh_secrets`) are invisible. Interactive forces `.zshrc` to load.
    let output = run_login_shell_probe(
        shell,
        &["-i", "-l", "-c", "env"],
        LOGIN_SHELL_PROBE_LIMIT,
        env,
        cwd,
    )?;
    let text = String::from_utf8(output.stdout).ok()?;
    let mut map = HashMap::new();
    for line in text.lines() {
        // Only parse lines that look like KEY=value; skip shell functions and
        // multiline continuations from the previous key.
        if let Some((k, v)) = line.split_once('=') {
            if !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_') {
                map.insert(k.to_string(), v.to_string());
            }
        }
    }
    Some(map)
}

fn probe_login_shell_path(
    shell: &str,
    env: &[(String, String)],
    cwd: Option<&Path>,
) -> Option<String> {
    let output = run_login_shell_probe(
        shell,
        &["-l", "-c", "printf %s \"$PATH\""],
        LOGIN_SHELL_PROBE_LIMIT,
        env,
        cwd,
    )?;
    let path = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if path.is_empty() {
        return None;
    }
    Some(path)
}

#[cfg(test)]
thread_local! {
    /// Test-only host env for this thread; see [`set_test_env`].
    static TEST_ENV: RefCell<Option<Arc<HostEnv>>> = const { RefCell::new(None) };
}

/// The empty home a test's shells start in, so none runs the developer's own
/// startup files (stint 2283).
#[cfg(test)]
static TEST_SHELL_HOME: std::sync::LazyLock<tempfile::TempDir> =
    std::sync::LazyLock::new(|| tempfile::tempdir().expect("create the test shell home"));

/// Make this test thread behave as a host whose probe answered `env`, until
/// the guard drops.
#[cfg(test)]
pub(crate) fn set_test_env(env: HostEnv) -> TestEnvGuard {
    let previous = TEST_ENV.with(|slot| slot.replace(Some(Arc::new(env))));
    TestEnvGuard { previous }
}

#[cfg(test)]
pub(crate) struct TestEnvGuard {
    previous: Option<Arc<HostEnv>>,
}

#[cfg(test)]
impl Drop for TestEnvGuard {
    fn drop(&mut self) {
        TEST_ENV.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

/// The host env, waiting for the probe if it has not answered; `None` when
/// this process runs no probe.
#[track_caller]
fn host_env() -> Option<Arc<HostEnv>> {
    #[cfg(test)]
    if let Some(env) = TEST_ENV.with(|slot| slot.borrow().clone()) {
        return Some(env);
    }
    PROBE.get().map(|probe| probe.wait(Location::caller()))
}

/// A variable as a child of this process would see it.
#[track_caller]
pub(crate) fn var(name: &str) -> Option<String> {
    match host_env() {
        Some(env) => env.get(name).map(str::to_owned),
        None => std::env::var(name).ok(),
    }
}

/// The whole environment a child of this process gets.
#[track_caller]
pub(crate) fn vars() -> Vec<(String, String)> {
    match host_env() {
        Some(env) => env
            .vars()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        None => {
            let live = std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
            #[cfg(test)]
            let live = live
                .filter(|(k, _)| !["HOME", "ZDOTDIR", "PLEXI_ORIG_ZDOTDIR"].contains(&k.as_str()))
                .chain([(
                    "HOME".to_string(),
                    TEST_SHELL_HOME.path().to_string_lossy().into_owned(),
                )]);
            live.collect()
        }
    }
}

/// The one door for a bounded helper: it starts with exactly the host env
/// (the process env when no probe runs). A program without a slash is found
/// on that env's PATH.
#[track_caller]
pub(crate) fn helper(program: impl AsRef<OsStr>) -> Helper {
    let mut helper = Helper::new(program);
    if let Some(env) = host_env() {
        helper.env_clear();
        for (k, v) in env.vars() {
            helper.env(k, v);
        }
    }
    helper
}

/// As [`helper`], for a launch whose lifetime or stdio the caller owns.
#[track_caller]
pub(crate) fn command(program: impl AsRef<OsStr>) -> std::process::Command {
    #[expect(
        clippy::disallowed_methods,
        reason = "host env: the one unbounded launch door; callers own lifetime and stdio"
    )]
    let mut command = std::process::Command::new(program);
    if let Some(env) = host_env() {
        command.env_clear().envs(env.vars());
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    fn login(pairs: &[(&str, &str)]) -> Option<HashMap<String, String>> {
        Some(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn login_vars_are_adopted_and_the_launcher_wins() {
        let env = HostEnv::resolve(
            os(&[("PATH", "/usr/bin:/bin"), ("SHARED", "launcher")]),
            Some("/login/bin:/usr/bin".into()),
            login(&[("API_KEY", "secret"), ("SHARED", "login")]),
        );
        assert_eq!(env.get("PATH"), Some("/login/bin:/usr/bin"));
        assert_eq!(env.get("API_KEY"), Some("secret"));
        assert_eq!(env.get("SHARED"), Some("launcher"));
    }

    #[test]
    fn the_skip_list_is_never_adopted() {
        let env = HostEnv::resolve(
            os(&[]),
            Some("/login/bin".into()),
            login(&[
                ("HOME", "/login/home"),
                ("SHELL", "/login/shell"),
                ("PATH", "/env/path"),
                ("SSH_AUTH_SOCK", "/login/sock"),
            ]),
        );
        assert_eq!(env.get("HOME"), None);
        assert_eq!(env.get("SHELL"), None);
        assert_eq!(env.get("SSH_AUTH_SOCK"), None);
        assert_eq!(env.get("PATH"), Some("/login/bin"));
    }

    #[test]
    fn launcher_color_overrides_reach_no_child_and_are_not_re_adopted() {
        let env = HostEnv::resolve(
            os(&[("NO_COLOR", "1"), ("FORCE_COLOR", "0"), ("KEEP", "1")]),
            None,
            login(&[("NO_COLOR", "1"), ("FORCE_COLOR", "0")]),
        );
        assert_eq!(env.get("NO_COLOR"), None);
        assert_eq!(env.get("FORCE_COLOR"), None);
        assert_eq!(env.get("KEEP"), Some("1"));
    }

    #[test]
    fn a_failed_probe_yields_the_fallback_path_and_adopts_nothing() {
        let env = HostEnv::resolve(os(&[("PATH", "/usr/bin:/bin")]), None, None);
        let expected =
            fallback_path_with_homebrew("/usr/bin:/bin").unwrap_or("/usr/bin:/bin".into());
        assert_eq!(env.get("PATH"), Some(expected.as_str()));
        assert_eq!(env.vars().len(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_fallback_path_prepends_missing_homebrew_dirs() {
        assert_eq!(
            fallback_path_with_homebrew("/usr/bin:/opt/homebrew/bin").as_deref(),
            Some("/opt/homebrew/sbin:/usr/local/bin:/usr/local/sbin:/usr/bin:/opt/homebrew/bin")
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_launcher_values_are_dropped() {
        use std::os::unix::ffi::OsStringExt;
        let env = HostEnv::resolve(
            vec![
                (OsString::from("BAD"), OsString::from_vec(vec![0xff, 0xfe])),
                (OsString::from("GOOD"), OsString::from("1")),
            ],
            Some("/p".into()),
            None,
        );
        assert_eq!(env.get("BAD"), None);
        assert_eq!(env.get("GOOD"), Some("1"));
    }

    /// A hung or failing login shell is a `None` probe: `resolve` then takes
    /// the fallback (`a_failed_probe_yields_the_fallback_path_and_adopts_nothing`).
    #[test]
    fn a_hung_login_shell_probe_is_stopped_at_its_limit() {
        let started = Instant::now();
        let out = run_login_shell_probe(
            "/bin/sh",
            &["-c", "sleep 600"],
            Duration::from_millis(500),
            &[],
            None,
        );
        assert!(out.is_none(), "a hung probe must not report output");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            probe_login_shell_env("/bin/false", &[], None),
            None,
            "a failing shell adopts nothing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_probe_shell_gets_exactly_the_given_env_and_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_login_shell_probe(
            "/bin/sh",
            &[
                "-c",
                "printf '%s|%s|%s' \"$ONLY\" \"${CARGO_MANIFEST_DIR:-unset}\" \"$(pwd -P)\"",
            ],
            LOGIN_SHELL_PROBE_LIMIT,
            &[("ONLY".into(), "given".into())],
            Some(dir.path()),
        )
        .unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("given|unset|{}", cwd.display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn login_shell_probe_captures_stderr_not_inherited() {
        // Regression (stint 0443): stderr is captured into `Output`, never
        // inherited onto the launching session's fds.
        let out = run_login_shell_probe(
            "/bin/sh",
            &["-c", "printf out; printf err 1>&2"],
            LOGIN_SHELL_PROBE_LIMIT,
            &[],
            None,
        )
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "err");
    }

    #[cfg(unix)]
    #[test]
    fn login_shell_probe_stdin_is_null_no_hang() {
        // Regression (stint 0443): stdin is /dev/null, so a probe shell that
        // reads stdin hits EOF instead of stealing the launcher's keystrokes.
        let out = run_login_shell_probe(
            "/bin/sh",
            &["-c", "cat; printf done"],
            LOGIN_SHELL_PROBE_LIMIT,
            &[],
            None,
        )
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done");
    }

    /// Stint 1610 (ruling 3): a background job the profile starts during
    /// the probe dies when the probe ends.
    #[cfg(unix)]
    #[test]
    fn a_background_job_started_by_the_profile_dies_with_the_probe() {
        let out = run_login_shell_probe(
            "/bin/sh",
            &["-l", "-c", "/bin/sleep 600 & echo $!"],
            LOGIN_SHELL_PROBE_LIMIT,
            &[],
            None,
        )
        .unwrap();
        let sleeper: libc::pid_t = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        // SAFETY: signal 0 only checks whether the pid exists.
        let exists = || unsafe { libc::kill(sleeper, 0) } == 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survived = exists();
        // SAFETY: test cleanup of a process this test started.
        unsafe { libc::kill(sleeper, libc::SIGKILL) };
        assert!(!survived, "profile job {sleeper} outlived the probe");
    }

    /// Stint 1610: a profile that prints past the capture limit yields no
    /// environment, so nothing partial is adopted.
    #[cfg(unix)]
    #[test]
    fn an_oversized_env_probe_adopts_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("noisy-shell");
        std::fs::write(
            &shell,
            format!(
                "#!/bin/sh\n/usr/bin/head -c {} /dev/zero | /usr/bin/tr '\\0' x\necho\necho FOO=bar\n",
                plexi_distribution::bounded::CAPTURE_LIMIT
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            probe_login_shell_env(shell.to_str().unwrap(), &[], None),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_injected_env_is_what_helpers_and_reads_see() {
        let dir = tempfile::tempdir().unwrap();
        let _env = set_test_env(HostEnv::resolve(
            os(&[("LAUNCHER_ONLY", "l")]),
            Some(format!("{}:/usr/bin:/bin", dir.path().display())),
            login(&[("ADOPTED", "a")]),
        ));
        assert_eq!(var("ADOPTED").as_deref(), Some("a"));
        // The test process's own env (cargo sets CARGO_MANIFEST_DIR) is gone.
        assert_eq!(var("CARGO_MANIFEST_DIR"), None);
        let out = helper("/bin/sh")
            .args(["-c", "printf '%s|%s|%s' \"$ADOPTED\" \"$LAUNCHER_ONLY\" \"${CARGO_MANIFEST_DIR:-unset}\""])
            .run("env probe", Duration::from_secs(10))
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "a|l|unset");
    }

    #[cfg(unix)]
    #[test]
    fn a_program_without_a_slash_is_found_on_the_host_env_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("plexi-2066-login-only-tool");
        std::fs::write(&tool, "#!/bin/sh\nprintf found\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _env = set_test_env(HostEnv::resolve(
            os(&[("PATH", "/usr/bin:/bin")]),
            Some(format!("{}:/usr/bin:/bin", dir.path().display())),
            None,
        ));
        let out = helper("plexi-2066-login-only-tool")
            .run("login-only tool", Duration::from_secs(10))
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "found");
        let status = command("plexi-2066-login-only-tool")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn a_reader_waits_for_the_probe_and_takes_the_fallback_when_it_never_answers() {
        let fallback = Arc::new(HostEnv::resolve(os(&[("PATH", "/f")]), None, None));
        let answered = Arc::new(HostEnv::resolve(os(&[]), Some("/answered".into()), None));
        let probe = Arc::new(Probe {
            started: Instant::now(),
            fallback: Arc::clone(&fallback),
            result: Mutex::new(None),
            ready: Condvar::new(),
        });
        let finisher = {
            let (probe, answered) = (Arc::clone(&probe), Arc::clone(&answered));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                probe.finish(answered);
            })
        };
        assert_eq!(probe.wait(Location::caller()), answered);
        finisher.join().unwrap();

        let expired = Probe {
            started: Instant::now() - LOGIN_SHELL_PROBE_LIMIT - PROBE_WAIT_MARGIN,
            fallback: Arc::clone(&fallback),
            result: Mutex::new(None),
            ready: Condvar::new(),
        };
        assert_eq!(expired.wait(Location::caller()), fallback);
    }
}
