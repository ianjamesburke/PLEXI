//! `plexi plugin state get/set` — the sanctioned surface for reading and writing
//! a file-backed plugin's state.
//!
//! An agent could write the state file directly; the
//! file is on disk. These verbs exist to make that *correct*: they resolve the
//! plugin's declared state path so no caller ever hardcodes one, they validate the
//! document in the plugin's declared format before it reaches disk, they write
//! through the same atomic path the plugin's own writes use, and every attempt is
//! traced. Direct file writes stay possible and stay unsupported.
//!
//! File access is disk-direct. Inside a pane the host supplies its current root;
//! outside a pane the nearest `.plexi` ancestor of cwd supplies file scope.
//! A running plugin picks writes up through its state watcher.
//!
//! Entitlement here is structural, not checked: there is no path argument and
//! no `--context` flag, so the only reachable files are the calling context's
//! own state files for a plugin that declared `[state]`.

use super::reply::OutputMode;
use crate::host::plugin_state::{decode, PluginState, Revision, Snapshot};
use crate::host::state_scope::{StateFormat, StateScope};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Who is driving. Only used for the log line — a caller that exports neither
/// pane nor context identity is `external`, which is a normal case (a plain
/// shell outside any pane), not an error.
fn caller_label() -> String {
    let pane = std::env::var("PLEXI_PANE_ID")
        .ok()
        .filter(|v| !v.is_empty());
    let context = std::env::var("PLEXI_CONTEXT_ID")
        .ok()
        .filter(|v| !v.is_empty());
    match (pane, context) {
        (Some(pane), Some(context)) => format!("pane={pane} context={context}"),
        (Some(pane), None) => format!("pane={pane}"),
        (None, Some(context)) => format!("context={context}"),
        (None, None) => "external".to_string(),
    }
}

/// Resolve current scope from the host in a pane, or the filesystem outside one.
fn cli_context_root(mode: OutputMode) -> Result<PathBuf, String> {
    let root = match std::env::var_os("PLEXI_PANE_ID") {
        Some(pane) => {
            let pane_id = pane
                .to_str()
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or_else(|| "PLEXI_PANE_ID is not a valid pane id".to_string())?;
            let content = super::request(
                serde_json::json!({"type":"get_pane_info", "pane_id":pane_id}),
                "app-state-scope",
                "plugin state scope",
                mode,
            )
            .map_err(|code| {
                format!("cannot query current scope for pane {pane_id} (exit {code})")
            })?;
            let reply: serde_json::Value = serde_json::from_str(&content)
                .map_err(|error| format!("invalid plugin state scope reply: {error}"))?;
            let root = reply
                .get("context_root")
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "host reply has no current context_root".to_string())?;
            log::info!("app_state: scope pane={pane_id} current_root={root}");
            PathBuf::from(root)
        }
        None => {
            let cwd =
                std::env::current_dir().map_err(|error| format!("plugin state cwd: {error}"))?;
            file_context_root(&cwd)?
        }
    };
    if !root.is_dir() {
        return Err(format!(
            "context root {} does not exist — refusing to create it",
            root.display()
        ));
    }
    Ok(root)
}

fn file_context_root(cwd: &Path) -> Result<PathBuf, String> {
    let root = crate::notes::anchored_root_for(cwd).ok_or_else(|| {
        "no context file scope: run beneath a directory containing .plexi".to_string()
    })?;
    log::info!(
        "app_state: file scope cwd={} root={}",
        cwd.display(),
        root.display()
    );
    Ok(root)
}

fn cli_registry(mode: OutputMode) -> Result<crate::app::registry::PluginRegistry, String> {
    let root = if std::env::var_os("PLEXI_PANE_ID").is_some() {
        cli_context_root(mode)?
    } else {
        std::env::current_dir().map_err(|error| format!("plugin state cwd: {error}"))?
    };
    Ok(crate::app::registry::PluginRegistry::load(&root))
}

/// Resolve `plugin_id` + an optional `--scope` to a concrete state file.
///
/// Rejects, each with a named reason: an unknown plugin, a plugin that declared no
/// `[state]` section, a scope the plugin did not declare, a plugin id that is not a
/// safe file stem, and a resolved path whose parent is not really the scope's
/// state directory (a symlinked `.plexi/` or `app_states/`).
fn resolve(
    plugin_id: &str,
    scope_raw: Option<&str>,
    registry: &crate::app::registry::PluginRegistry,
    mode: OutputMode,
) -> Result<PluginState, String> {
    let installed = registry
        .get(plugin_id)
        .ok_or_else(|| super::plugin::plugin_lookup_error(registry, plugin_id))?;
    if !installed.state_declared {
        return Err(format!(
            "plugin '{plugin_id}' declares no [state] section — it has no file-backed state to address"
        ));
    }
    let declared = &installed.state_scopes;
    let scope = match scope_raw {
        Some(raw) => {
            let requested = StateScope::parse(raw)?;
            if !declared.contains(&requested) {
                return Err(format!(
                    "plugin '{plugin_id}' does not declare the '{}' scope — it declares: {}",
                    requested.as_str(),
                    declared
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            requested
        }
        // No flag reaches us as absent (src/cli/AGENTS.md) — the default is the
        // plugin's own first declared scope, never a CLI-side constant.
        None => *declared
            .first()
            .ok_or_else(|| format!("plugin '{plugin_id}' declares an empty scope list"))?,
    };
    let format = installed.state_format;
    let context_root = match scope {
        StateScope::Context => cli_context_root(mode)?,
        StateScope::Global => PathBuf::new(),
    };
    PluginState::resolve(scope, plugin_id, format, &context_root)
}

/// The document a plugin with no state file yet should read as. A missing file is
/// first launch, not an error — the same rule the host's loader follows.
fn empty_document(format: StateFormat) -> &'static str {
    match format {
        StateFormat::Json => "{}\n",
        StateFormat::Markdown => "",
    }
}

/// `plexi plugin state get <plugin> [--scope ...] [--json]`
pub fn get(plugin_id: &str, scope: Option<&str>, mode: OutputMode) -> i32 {
    let registry = match cli_registry(mode) {
        Ok(registry) => registry,
        Err(error) => {
            log::info!("app_state: registry rejected: {error}");
            eprintln!("error: {error}");
            return 1;
        }
    };
    let resolved = match resolve(plugin_id, scope, &registry, mode) {
        Ok(resolved) => resolved,
        Err(error) => {
            log::info!(
                "app_state: get plugin={plugin_id} caller={} rejected — {error}",
                caller_label()
            );
            eprintln!("error: {error}");
            return 1;
        }
    };
    match read_document(&resolved) {
        Ok((document, revision)) => {
            log::info!(
                "app_state: get plugin={plugin_id} scope={} caller={} path={} accepted bytes={}",
                resolved.scope.as_str(),
                caller_label(),
                resolved.path.display(),
                document.len()
            );
            if mode.is_json() {
                println!(
                    "{}",
                    serde_json::json!({"document": document, "revision": revision.to_string()})
                );
            } else {
                print!("{document}");
            }
            0
        }
        Err(error) => {
            log::info!(
                "app_state: get plugin={plugin_id} scope={} caller={} path={} rejected — {error}",
                resolved.scope.as_str(),
                caller_label(),
                resolved.path.display()
            );
            eprintln!("error: {error}");
            1
        }
    }
}

fn read_document(resource: &PluginState) -> Result<(String, Revision), String> {
    let Snapshot { revision, bytes } = resource.read()?;
    let Some(bytes) = bytes else {
        return Ok((empty_document(resource.format).into(), revision));
    };
    decode(&bytes, resource.format).map_err(|error| {
        format!(
            "state file {} is not valid {}: {error}",
            resource.path.display(),
            resource.format.as_str()
        )
    })?;
    let document = String::from_utf8(bytes).map_err(|error| error.to_string())?;
    Ok((document, revision))
}

/// `plexi plugin state set <plugin> [FILE] [--scope ...] [--expected-revision ...]`
///
/// Replaces the document wholesale. Reads `FILE` when given, else stdin. There
/// is deliberately no partial/merge update — get/set proves the capability, and
/// the right merge semantics are clearer once something real is using it.
pub fn set(
    plugin_id: &str,
    file: Option<&Path>,
    scope: Option<&str>,
    expected_revision: Option<&str>,
    mode: OutputMode,
) -> i32 {
    let registry = match cli_registry(mode) {
        Ok(registry) => registry,
        Err(error) => {
            log::info!("app_state: registry rejected: {error}");
            eprintln!("error: {error}");
            return 1;
        }
    };
    let open_input = || -> Result<Box<dyn Read>, String> {
        match file {
            Some(path) => {
                let file = std::fs::File::open(path)
                    .map_err(|error| format!("open {}: {error}", path.display()))?;
                Ok(Box::new(file))
            }
            None => Ok(Box::new(std::io::stdin())),
        }
    };
    set_from(plugin_id, open_input, scope, expected_revision, &registry, mode)
}

/// `set` with its input factored out so tests can drive it without a real stdin.
fn set_from<R: Read>(
    plugin_id: &str,
    open_input: impl FnOnce() -> Result<R, String>,
    scope: Option<&str>,
    expected_revision: Option<&str>,
    registry: &crate::app::registry::PluginRegistry,
    mode: OutputMode,
) -> i32 {
    let resolved = match resolve(plugin_id, scope, registry, mode) {
        Ok(resolved) => resolved,
        Err(error) => {
            log::info!(
                "app_state: set plugin={plugin_id} caller={} rejected — {error}",
                caller_label()
            );
            eprintln!("error: {error}");
            return 1;
        }
    };
    match replace_document(&resolved, expected_revision, open_input) {
        Ok(bytes) => {
            log::info!(
                "app_state: set plugin={plugin_id} scope={} format={} caller={} path={} accepted bytes={bytes}",
                resolved.scope.as_str(),
                resolved.format.as_str(),
                caller_label(),
                resolved.path.display()
            );
            0
        }
        Err(error) => {
            log::info!(
                "app_state: set plugin={plugin_id} scope={} caller={} path={} rejected — {error}",
                resolved.scope.as_str(),
                caller_label(),
                resolved.path.display()
            );
            eprintln!("error: write {}: {error}", resolved.path.display());
            1
        }
    }
}

fn replace_document<R: Read>(
    resource: &PluginState,
    expected_revision: Option<&str>,
    open_input: impl FnOnce() -> Result<R, String>,
) -> Result<usize, String> {
    let expected = match expected_revision {
        Some(token) => token.parse()?,
        // Capture the current revision before opening or consuming input.
        None => resource.read()?.revision,
    };
    let mut bytes = Vec::new();
    open_input()?
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read input: {error}"))?;
    resource
        .commit(expected, &bytes)
        .map_err(|error| error.to_string())?;
    Ok(bytes.len())
}

#[cfg(test)]
mod tests {
    #[test]
    fn resolve_reports_skip_reason() {
        let (plugins, _) = install_plugin(None);
        let manifest = plugins.path().join("test.state/manifest.toml");
        let text = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(
            &manifest,
            text.replace("[plugin]", "[plugin]\nwatch = true"),
        )
        .unwrap();
        let bare = tempfile::tempdir().unwrap();
        let registry =
            crate::app::registry::PluginRegistry::load_with_global(bare.path(), plugins.path());
        let reason = &registry
            .skipped_reason("test.state")
            .expect("fixture skipped")
            .error;
        let error = match super::resolve("test.state", None, &registry, OutputMode::Text) {
            Err(error) => error,
            Ok(_) => panic!("skipped plugin must fail resolution"),
        };
        assert!(error.contains(reason), "{error}");
        assert!(!error.contains("not found"), "{error}");
    }
    use super::*;
    use crate::cli::test_env::socket_env_guard;
    use tempfile::tempdir;

    /// Install a minimal plugin into a staged global plugins dir and return a registry
    /// that sees it. Same hermetic seam `src/app/registry.rs`'s own tests use —
    /// no chdir, which is process-global and would race the rest of the suite.
    fn install_plugin(
        state_section: Option<&str>,
    ) -> (tempfile::TempDir, crate::app::registry::PluginRegistry) {
        let plugins = tempdir().expect("plugins dir");
        let plugin_dir = plugins.path().join("test.state");
        std::fs::create_dir_all(&plugin_dir).expect("plugin dir");
        std::fs::write(plugin_dir.join("run.sh"), "#!/bin/sh\nexit 0\n").expect("entry");
        let manifest = format!(
            "schema_version = 2\n\n[plugin]\nid = \"test.state\"\n\
             name = \"State Test\"\nversion = \"0.0.1\"\n[runtime]\nkind = \"python\"\nentry = \"run.sh\"\n[[contributes.views]]\nid = \"test.state.main\"\n{}",
            state_section.unwrap_or("")
        );
        std::fs::write(plugin_dir.join("manifest.toml"), manifest).expect("manifest");
        let bare = tempdir().expect("bare cwd");
        let registry =
            crate::app::registry::PluginRegistry::load_with_global(bare.path(), plugins.path());
        (plugins, registry)
    }

    fn read_scope_request(stream: &std::os::unix::net::UnixStream) -> serde_json::Value {
        use std::io::BufRead;
        // BSD inherits O_NONBLOCK from the polling listener; requests may arrive later.
        stream.set_nonblocking(false).unwrap();
        let mut line = String::new();
        std::io::BufReader::new(stream)
            .read_line(&mut line)
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn scope_server_waits_for_request_after_accept() {
        use std::io::Write;
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::mpsc;

        let dir = tempdir().unwrap();
        let socket = dir.path().join("delayed.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut client = UnixStream::connect(&socket).unwrap();
        let (stream, _) = listener.accept().unwrap();
        // Also exercise BSD's inherited mode when this test runs on Linux.
        #[cfg(not(target_os = "macos"))]
        stream.set_nonblocking(true).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let request = read_scope_request(&stream);
            done_tx.send(request).unwrap();
        });
        let timeout = crate::testing::load_aware_timeout(std::time::Duration::from_secs(2));
        started_rx.recv_timeout(timeout).unwrap();
        let early = done_rx.recv_timeout(crate::testing::load_aware_timeout(
            std::time::Duration::from_millis(50),
        ));
        let written = client.write_all(b"{\"type\":\"get_pane_info\"}\n");
        server.join().unwrap();
        written.unwrap();
        assert!(matches!(early, Err(mpsc::RecvTimeoutError::Timeout)));
        assert_eq!(
            done_rx.recv_timeout(timeout).unwrap()["type"],
            "get_pane_info"
        );
    }

    /// Exercise the production host-query resolver using a bounded mock endpoint,
    /// as pane 42, under the shared env guard.
    fn with_context_root<T>(root: &Path, body: impl FnOnce() -> T) -> T {
        use std::io::Write;
        use std::os::unix::net::UnixListener;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let dir = tempdir().unwrap();
        let socket = dir.path().join("state.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let root = root.to_path_buf();
        let server = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_scope_request(&stream);
                        assert_eq!(request["type"], "get_pane_info");
                        stream
                            .write_all(
                                serde_json::json!({"context_root":root})
                                    .to_string()
                                    .as_bytes(),
                            )
                            .unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5))
                    }
                    Err(error) => panic!("state scope server: {error}"),
                }
            }
        });
        let env = socket_env_guard();
        env.set_pane_id("42");
        env.set(&socket);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        drop(env);
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        match result {
            Ok(value) => value,
            Err(error) => std::panic::resume_unwind(error),
        }
    }

    #[test]
    fn context_targets_external_state_uses_nearest_file_anchor() {
        let root = tempdir().unwrap();
        let nested = root.path().join("nested");
        std::fs::create_dir_all(nested.join(".plexi")).unwrap();
        std::fs::create_dir_all(root.path().join(".plexi")).unwrap();
        assert_eq!(file_context_root(&nested).unwrap(), nested);
        assert_eq!(file_context_root(root.path()).unwrap(), root.path());
    }

    #[test]
    fn context_targets_stale_root_never_substitutes_for_unreachable_host() {
        let root = tempdir().unwrap();
        let env = socket_env_guard();
        env.set_pane_id("18446744073709551615");
        env.set_context_root(root.path());
        let result = cli_context_root(OutputMode::Text);
        drop(env);
        assert!(
            result.is_err(),
            "a pane must ask its host, never use a stale env root: {result:?}"
        );
    }

    #[test]
    fn context_targets_plugin_state_after_set_root_ignores_stale_environment() {
        use std::io::Write;
        use std::os::unix::net::UnixListener;
        let mut h = crate::testing::HostHarness::new();
        let pane = h.add_test_pane();
        let stale = h.app.router.active().root.clone();
        let current = tempdir().unwrap();
        h.app.set_context_root(current.path().to_path_buf(), None);
        let reply_path = crate::testing::reply::expect("pane-scope");
        h.inject_ipc(plexi_protocol::HostRequest::GetPaneInfo {
            pane_id: pane,
            response_file: reply_path.clone(),
        });
        h.hidden_frame();
        let reply = crate::testing::reply::text(&reply_path).into_bytes();
        let socket = h.profile_dir().join("scope.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now()
                + crate::testing::load_aware_timeout(std::time::Duration::from_secs(2));
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_scope_request(&stream);
                        assert_eq!(request["type"], "get_pane_info");
                        assert_eq!(request["pane_id"], pane);
                        stream.write_all(&reply).unwrap();
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(e) => panic!("scope socket: {e}"),
                }
            }
        });
        let env = socket_env_guard();
        env.set_pane_id(&pane.to_string());
        env.set(&socket);
        env.set_context_root(&stale);
        let actual = cli_context_root(OutputMode::Text);
        drop(env);
        server.join().unwrap();
        assert_eq!(actual.unwrap(), current.path());
    }

    const CONTEXT_ONLY: &str = "\n[state]\nscopes = [\"context\"]\n";

    fn assert_set_rejects_a_change_since_get(replacement: Option<&[u8]>) {
        use crate::cli::args::{Commands, PluginCmd, PluginStateCmd};
        use crate::cli::front::{parse, Outcome};

        let (_plugins, registry) = install_plugin(Some(CONTEXT_ONLY));
        let root = tempdir().unwrap();
        with_context_root(root.path(), || {
            let resource = resolve("test.state", None, &registry, OutputMode::Text).unwrap();
            std::fs::create_dir_all(resource.path.parent().unwrap()).unwrap();
            let seed = r#"{"version":1}"#;
            std::fs::write(&resource.path, seed).unwrap();
            let (document, revision) = read_document(&resource).unwrap();
            let token = revision.to_string();
            assert_eq!(document, seed);
            if let Some(replacement) = replacement {
                std::fs::write(&resource.path, replacement).unwrap();
            } else {
                std::fs::remove_file(&resource.path).unwrap();
            }

            let args = [
                "plexi",
                "plugin",
                "state",
                "set",
                "test.state",
                "--expected-revision",
                &token,
            ]
            .map(std::ffi::OsString::from);
            let Outcome::Run(run) = parse(&args).outcome else {
                panic!("plugin state set must accept --expected-revision");
            };
            let Some(Commands::Plugin {
                cmd: PluginCmd::State {
                    cmd: PluginStateCmd::Set {
                        expected_revision, ..
                    },
                },
            }) = run.cli.command
            else {
                panic!("expected a plugin state set command");
            };
            assert_eq!(expected_revision.as_deref(), Some(token.as_str()));

            let result = replace_document(&resource, expected_revision.as_deref(), || {
                Ok(&br#"{"version":3}"#[..])
            });
            let error = result.expect_err("set must refuse the stale revision returned by get");
            assert!(error.contains("state changed since it was read"), "{error}");
            assert_eq!(resource.read().unwrap().bytes.as_deref(), replacement);

            let (_, current) = read_document(&resource).unwrap();
            let next = br#"{"version":4}"#;
            replace_document(&resource, Some(&current.to_string()), || Ok(&next[..])).unwrap();
            assert_eq!(resource.read().unwrap().bytes.unwrap(), next);
        });
    }

    #[test]
    fn set_rejects_a_revision_changed_since_get() {
        assert_set_rejects_a_change_since_get(Some(br#"{"version":2}"#));
    }

    #[test]
    fn set_rejects_a_revision_deleted_since_get() {
        assert_set_rejects_a_change_since_get(None);
    }

    #[test]
    fn set_reports_a_revision_changed_while_reading_input() {
        let (_apps, registry) = install_plugin(Some(CONTEXT_ONLY));
        let root = tempdir().expect("context root");
        let path = root.path().join(".plexi/app_states/test.state.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let initial = br#"{"version":1}"#;
        let winner = br#"{"version":2}"#;
        std::fs::write(&path, initial).unwrap();

        struct ConcurrentInput<F>(Option<F>);
        impl<F: FnOnce()> Read for ConcurrentInput<F> {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                let Some(change) = self.0.take() else {
                    return Ok(0);
                };
                change();
                (&br#"{"version":3}"#[..]).read(output)
            }
        }

        with_context_root(root.path(), || {
            let resource = resolve("test.state", None, &registry, OutputMode::Text).unwrap();
            let input = ConcurrentInput(Some(|| std::fs::write(&path, winner).unwrap()));
            let error = replace_document(&resource, None, || Ok(input)).unwrap_err();
            assert!(error.contains("state changed since it was read"), "{error}");
        });
        assert_eq!(std::fs::read(&path).unwrap(), winner);
    }

    fn launch_python_state_view(
        app: &Path,
        root: &Path,
        observe_only: bool,
    ) -> crate::host::wasm_python::LivePythonPane {
        use crate::host::wasm_python::{LivePythonPane, PythonLaunchConfig};

        let entry = app.join("main.py");
        std::fs::write(
            &entry,
            "from plexi_sdk import state\n\
             from plexi_sdk.effects import PersistState, SetTitle\n\
             from plexi_sdk.events import KeyEvent, StateChanged\n\
             from plexi_sdk.ui import Text\n\
             observe_only = False\n\
             def init(size, args):\n\
             \x20   global observe_only\n\
             \x20   observe_only = bool(args)\n\
             \x20   return [SetTitle(str(state.get('count')))]\n\
             def update(event):\n\
             \x20   if isinstance(event, StateChanged):\n\
             \x20       if observe_only:\n\
             \x20           return [SetTitle(f'{event.source}:{event.save_id}:{state.get(\"count\")}')]\n\
             \x20       if event.source == 'external':\n\
             \x20           return [PersistState({'seen_by_python': state.get('count')})]\n\
             \x20   if isinstance(event, KeyEvent) and event.pressed:\n\
             \x20       return [PersistState({'count': state.get('count') + 1})]\n\
             def view(): return Text('state')\n",
        )
        .unwrap();
        LivePythonPane::launch_for_test(PythonLaunchConfig {
            plugin_id: "test.state".into(),
            plugin_dir: app.to_path_buf(),
            entry,
            module_name: "main".into(),
            launch_args: observe_only.then(|| "observe".into()).into_iter().collect(),
            workspace_root: app.to_path_buf(),
            capabilities: Vec::new(),
            declared_capabilities: Vec::new(),
            allowed_hosts: Vec::new(),
            theme: Default::default(),
            state_scopes: vec![StateScope::Context],
            state_format: StateFormat::Json,
            context_root: root.to_path_buf(),
        })
        .unwrap()
    }

    fn wait_for_python_state(
        pane: &mut crate::host::wasm_python::LivePythonPane,
        timeout_secs: u64,
        mut observed: impl FnMut(&crate::host::wasm_python::LivePythonPane) -> bool,
    ) {
        use std::time::{Duration, Instant};
        let deadline =
            Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(timeout_secs));
        loop {
            pane.background_tick();
            if observed(pane) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "last pane title: {}",
                pane.display_name()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn seed_python_state(root: &Path) -> PluginState {
        let (_plugins, registry) = install_plugin(Some(CONTEXT_ONLY));
        let resource = with_context_root(root, || {
            resolve("test.state", None, &registry, OutputMode::Text).unwrap()
        });
        std::fs::create_dir_all(resource.path.parent().unwrap()).unwrap();
        let seed = r#"{"count":1}"#;
        std::fs::write(&resource.path, seed).unwrap();
        assert_eq!(read_document(&resource).unwrap().0, seed);
        resource
    }

    #[test]
    fn cli_and_python_view_observe_each_others_commits() {
        let root = tempdir().unwrap();
        let app = tempdir().unwrap();
        let resource = seed_python_state(root.path());
        let mut pane = launch_python_state_view(app.path(), root.path(), false);
        wait_for_python_state(&mut pane, 60, |pane| pane.display_name() == "1");

        assert_eq!(
            pane.state_paths(),
            vec![(StateScope::Context, resource.path.clone())]
        );
        let sibling = resource.path.with_file_name("other.plugin.json");
        let sibling_state = br#"{"count":999}"#;
        std::fs::write(&sibling, sibling_state).unwrap();
        replace_document(&resource, None, || Ok(&br#"{"count":2}"#[..])).unwrap();
        // Exercise the host's notice handler separately from OS event delivery.
        pane.apply_external_state(StateScope::Context);
        wait_for_python_state(&mut pane, 10, |_| {
            let values: serde_json::Value =
                serde_json::from_str(&read_document(&resource).unwrap().0).unwrap();
            values == serde_json::json!({"count":2, "seen_by_python":2})
        });
        assert_eq!(std::fs::read(&sibling).unwrap(), sibling_state);
    }

    #[test]
    fn cli_and_native_wasm_store_observe_each_others_commits() {
        use crate::host::wasm_state::StateStore;
        let root = tempdir().unwrap();
        let resource = seed_python_state(root.path());
        let mut store = StateStore::open("test.state", StateScope::Context, root.path()).unwrap();
        assert_eq!(store.get("count").as_deref(), Some(&b"1"[..]));
        let sibling = resource.path.with_file_name("other.plugin.json");
        let sibling_state = br#"{"count":999}"#;
        std::fs::write(&sibling, sibling_state).unwrap();

        replace_document(&resource, None, || Ok(&br#"{"count":2}"#[..])).unwrap();
        let error = store.set("count".into(), b"9".to_vec()).unwrap_err();
        assert!(error.contains("state changed since it was read"), "{error}");
        assert_eq!(store.get("count").as_deref(), Some(&b"2"[..]));

        let (_, before) = read_document(&resource).unwrap();
        store.set("count".into(), b"3".to_vec()).unwrap();
        let values: serde_json::Value =
            serde_json::from_str(&read_document(&resource).unwrap().0).unwrap();
        assert_eq!(values, serde_json::json!({"count":3}));
        // The CLI's pre-commit revision is now stale.
        let stale = replace_document(&resource, Some(&before.to_string()), || Ok(&b"{}"[..]));
        assert!(stale.unwrap_err().contains("state changed since it was read"));
        assert_eq!(std::fs::read(&sibling).unwrap(), sibling_state);
    }

    #[test]
    fn first_python_edit_after_reload_saves_after_a_cli_commit() {
        use crate::app::input_router::PlexiInput;
        let root = tempdir().unwrap();
        let app = tempdir().unwrap();
        let resource = seed_python_state(root.path());
        let mut pane = launch_python_state_view(app.path(), root.path(), false);
        wait_for_python_state(&mut pane, 60, |pane| pane.display_name() == "1");
        replace_document(&resource, None, || Ok(&br#"{"count":2}"#[..])).unwrap();
        pane.apply_external_state(StateScope::Context);
        wait_for_python_state(&mut pane, 10, |_| {
            read_document(&resource).unwrap().0.contains("seen_by_python")
        });
        pane.relaunch_for_test().unwrap();
        wait_for_python_state(&mut pane, 60, |pane| pane.display_name() == "2");
        // Keys reach a reloaded guest only once its first view replaces the kept one.
        wait_for_python_state(&mut pane, 10, |pane| pane.lifecycle().0 == "running");

        pane.handle_key(&PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        ));
        wait_for_python_state(&mut pane, 3, |_| {
            let values: serde_json::Value =
                serde_json::from_str(&read_document(&resource).unwrap().0).unwrap();
            values["count"] == 3
        });
    }

    #[test]
    fn python_init_observes_a_cli_commit_before_watch_registration() {
        use crate::app::ui_mailbox::RecordingWake;
        use crate::host::state_watch::StateWatcher;
        let root = tempdir().unwrap();
        let app = tempdir().unwrap();
        let resource = seed_python_state(root.path());
        let mut pane = launch_python_state_view(app.path(), root.path(), false);
        replace_document(&resource, None, || Ok(&br#"{"count":2}"#[..])).unwrap();
        let (mut watcher, _notices) = StateWatcher::new(std::sync::Arc::new(RecordingWake::new()));
        watcher.watch(1, &pane.state_paths());
        wait_for_python_state(&mut pane, 60, |pane| pane.display_name() != "test.state");
        assert_eq!(pane.display_name(), "2");
    }

    #[test]
    fn cli_state_set_in_child() {
        let Some(root) = std::env::var_os("PLEXI_TEST_CLI_STATE_ROOT") else {
            return;
        };
        let revision = std::env::var("PLEXI_TEST_CLI_STATE_REVISION").unwrap();
        let (_plugins, registry) = install_plugin(Some(CONTEXT_ONLY));
        with_context_root(Path::new(&root), || {
            assert_eq!(
                set_from(
                    "test.state",
                    || Ok(std::io::stdin()),
                    None,
                    Some(&revision),
                    &registry,
                    OutputMode::Text
                ),
                0
            );
        });
    }

    #[test]
    fn independent_cli_and_python_pane_contend_on_the_same_revision() {
        use crate::app::input_router::PlexiInput;
        use crate::app::ui_mailbox::RecordingWake;
        use crate::host::state_watch::StateWatcher;
        use std::io::Write;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let root = tempdir().unwrap();
        let app = tempdir().unwrap();
        let resource = seed_python_state(root.path());
        let revision = resource.read().unwrap().revision.to_string();
        let mut pane = launch_python_state_view(app.path(), root.path(), true);
        let (mut watcher, notices) = StateWatcher::new(std::sync::Arc::new(RecordingWake::new()));
        watcher.watch(1, &pane.state_paths());
        wait_for_python_state(&mut pane, 60, |pane| pane.display_name() == "1");

        let mut cli = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::plugin_state::tests::cli_state_set_in_child",
                "--nocapture",
            ])
            .env("PLEXI_TEST_CLI_STATE_ROOT", root.path())
            .env("PLEXI_TEST_CLI_STATE_REVISION", &revision)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        pane.handle_key(&PlexiInput::synthetic(
            vec![egui::Event::Key {
                key: egui::Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            egui::Modifiers::NONE,
        ));
        // Capture the guest's request before letting CLI stdin reach EOF.
        // Both replacements now name the same base, regardless of delivery order.
        let save = pane.take_state_save_for_test();
        assert_eq!(save["expected_revision"], revision);
        assert_eq!(save["payload"], serde_json::json!({"count":2}));

        let winner = br#"{"count":99}"#;
        cli.stdin.take().unwrap().write_all(winner).unwrap();
        let result = cli.wait_with_output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );

        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(5));
        let notice = loop {
            if let Ok(notice) = notices.try_recv() {
                break notice;
            }
            assert!(
                Instant::now() < deadline,
                "the OS watcher missed the CLI rename"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(notice.pane_id, 1);
        assert_eq!(notice.scope, StateScope::Context);
        pane.apply_external_state(notice.scope);
        wait_for_python_state(&mut pane, 10, |pane| {
            pane.display_name() == "external:None:99"
        });

        let id = save["save_id"].as_u64().unwrap();
        pane.submit_state_save_for_test(save);
        wait_for_python_state(&mut pane, 10, |pane| {
            pane.display_name() == format!("conflict:{id}:99")
        });
        assert_eq!(std::fs::read(&resource.path).unwrap(), winner);
    }

    #[test]
    fn set_writes_the_document_to_the_apps_declared_state_file() {
        let (_apps, registry) = install_plugin(Some(CONTEXT_ONLY));
        let root = tempdir().expect("context root");
        with_context_root(root.path(), || {
            assert_eq!(
                set_from(
                    "test.state",
                    || Ok(&br#"{"items":["buy milk"]}"#[..]),
                    None,
                    None,
                    &registry,
                    OutputMode::Text
                ),
                0,
                "a valid document must be accepted"
            );
        });
        let written =
            std::fs::read_to_string(root.path().join(".plexi/app_states/test.state.json"))
                .expect("state file written");
        assert!(written.contains("buy milk"));
    }

    #[test]
    fn an_plugin_without_a_state_section_is_not_addressable() {
        let (_apps, registry) = install_plugin(None);
        let root = tempdir().expect("context root");
        with_context_root(root.path(), || {
            assert_eq!(
                set_from(
                    "test.state",
                    || Ok(&b"{}"[..]),
                    None,
                    None,
                    &registry,
                    OutputMode::Text
                ),
                1,
                "a plugin that declared no [state] must be refused"
            );
            let error = resolve("test.state", None, &registry, OutputMode::Text)
                .expect_err("must be refused");
            assert!(
                error.contains("declares no [state] section"),
                "the refusal must name the reason, got: {error}"
            );
        });
    }

    #[test]
    fn an_undeclared_scope_is_refused_rather_than_silently_redirected() {
        let (_apps, registry) = install_plugin(Some(CONTEXT_ONLY));
        let root = tempdir().expect("context root");
        with_context_root(root.path(), || {
            let error = resolve("test.state", Some("global"), &registry, OutputMode::Text)
                .expect_err("must be refused");
            assert!(
                error.contains("does not declare the 'global' scope"),
                "the refusal must name the declared set, got: {error}"
            );
            assert_eq!(
                set_from(
                    "test.state",
                    || Ok(&b"{}"[..]),
                    Some("global"),
                    None,
                    &registry,
                    OutputMode::Text
                ),
                1
            );
        });
    }

    #[test]
    fn a_malformed_document_never_reaches_disk() {
        let (_apps, registry) = install_plugin(Some(CONTEXT_ONLY));
        let root = tempdir().expect("context root");
        with_context_root(root.path(), || {
            assert_eq!(
                set_from(
                    "test.state",
                    || Ok(&b"not json at all"[..]),
                    None,
                    None,
                    &registry,
                    OutputMode::Text
                ),
                1
            );
            // A JSON array parses, but a state document is an object.
            assert_eq!(
                set_from(
                    "test.state",
                    || Ok(&b"[1,2,3]"[..]),
                    None,
                    None,
                    &registry,
                    OutputMode::Text
                ),
                1
            );
        });
        assert!(
            !root
                .path()
                .join(".plexi/app_states/test.state.json")
                .exists(),
            "a rejected document must leave no file behind"
        );
    }

    #[test]
    fn a_traversal_or_absolute_plugin_id_cannot_address_a_file_outside_the_scope() {
        let (_apps, registry) = install_plugin(Some(CONTEXT_ONLY));
        let root = tempdir().expect("context root");
        with_context_root(root.path(), || {
            assert_eq!(
                set_from(
                    "../../etc/passwd",
                    || Ok(&b"{}"[..]),
                    None,
                    None,
                    &registry,
                    OutputMode::Text
                ),
                1,
                "a traversal plugin id must never be writable"
            );
        });
        // The id gate is the load-bearing part: even for a declared plugin, such an
        // id never resolves to a path at all.
        for hostile in ["../../etc/passwd", "/etc/passwd", "a/b"] {
            assert!(
                crate::host::state_scope::state_file(
                    StateScope::Context,
                    hostile,
                    StateFormat::Json,
                    root.path()
                )
                .is_err(),
                "plugin id {hostile:?} must never resolve to a state path"
            );
        }
    }

    #[test]
    fn a_missing_context_root_errors_instead_of_being_created() {
        let (_apps, registry) = install_plugin(Some(CONTEXT_ONLY));
        let root = tempdir().expect("context root");
        let missing = root.path().join("no-such-context");
        with_context_root(&missing, || {
            assert_eq!(
                set_from(
                    "test.state",
                    || Ok(&b"{}"[..]),
                    None,
                    None,
                    &registry,
                    OutputMode::Text
                ),
                1
            );
        });
        assert!(
            !missing.exists(),
            "a context root that does not exist must never be conjured by a state write"
        );
    }

    #[test]
    fn markdown_state_passes_through_verbatim() {
        let (_apps, registry) = install_plugin(Some(
            "\n[state]\nscopes = [\"context\"]\nformat = \"markdown\"\n",
        ));
        let root = tempdir().expect("context root");
        let document = "- [ ] buy milk\n- [x] ship 0645\n";
        with_context_root(root.path(), || {
            assert_eq!(
                set_from(
                    "test.state",
                    || Ok(document.as_bytes()),
                    None,
                    None,
                    &registry,
                    OutputMode::Text
                ),
                0
            );
        });
        let written = std::fs::read_to_string(root.path().join(".plexi/app_states/test.state.md"))
            .expect("markdown state file");
        assert_eq!(
            written, document,
            "markdown state must reach disk byte-for-byte — the host is format-blind"
        );
    }

    #[test]
    fn a_symlinked_plugin_states_dir_is_refused() {
        let (_apps, registry) = install_plugin(Some(CONTEXT_ONLY));
        let root = tempdir().expect("context root");
        let elsewhere = tempdir().expect("escape target");
        let plexi_dir = root.path().join(".plexi");
        std::fs::create_dir_all(&plexi_dir).expect("plexi dir");
        std::os::unix::fs::symlink(elsewhere.path(), plexi_dir.join("app_states"))
            .expect("symlink app_states");
        with_context_root(root.path(), || {
            assert_eq!(
                set_from(
                    "test.state",
                    || Ok(&b"{}"[..]),
                    None,
                    None,
                    &registry,
                    OutputMode::Text
                ),
                1,
                "a redirected app_states directory must be refused, not followed"
            );
        });
        assert!(
            !elsewhere.path().join("test.state.json").exists(),
            "nothing may be written through the symlink"
        );
    }

    #[test]
    fn get_on_an_plugin_with_no_state_file_yet_prints_the_empty_document() {
        let (_apps, registry) = install_plugin(Some(CONTEXT_ONLY));
        let root = tempdir().expect("context root");
        with_context_root(root.path(), || {
            let resolved =
                resolve("test.state", None, &registry, OutputMode::Text).expect("resolves");
            assert!(!resolved.path.exists(), "fixture starts with no state file");
            assert_eq!(empty_document(resolved.format), "{}\n");
        });
    }
}
