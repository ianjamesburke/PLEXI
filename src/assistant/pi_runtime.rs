use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{mpsc, Arc};

use serde_json::{json, Value};

use crate::app::ui_mailbox::UiWake;
use crate::broker::gate::PermissionMonitor;
use crate::broker::pane_authority::{
    CredentialScope, Delegation, GrantRequest, GrantSource, LivePaneAuthority, PaneAuthority,
};
use crate::pane_ops::construct::PaneCredentials;
use crate::platform::process::{process_info, ProcStart};
use crate::plexi_ai::pi_proxy;

use super::pi_events::{dialog_response, DialogAnswer, Event, Translator};
use crate::config::AssistantToolMode;

fn rank(mode: AssistantToolMode) -> u8 {
    match mode {
        AssistantToolMode::Ask => 0,
        AssistantToolMode::TrustContext => 1,
        AssistantToolMode::FullAuto => 2,
    }
}

/// Whether the `path` a Pi tool call names (its prompt message is the call's
/// JSON input) resolves inside `root`. A call with no path, such as bash,
/// passes: Trust this context is a relevance boundary, not a sandbox.
fn stays_in_context(root: &Path, message: &str) -> bool {
    let Ok(input) = serde_json::from_str::<Value>(message) else {
        return false;
    };
    let Some(path) = input.get("path") else {
        return input.is_object();
    };
    // Pi expands `~`, `@` and `file:` spellings itself; those ask.
    let Some(path) = path.as_str().filter(|path| {
        !path.is_empty() && !path.starts_with(['~', '@']) && !path.starts_with("file:")
    }) else {
        return false;
    };
    let target = root.join(path);
    if target
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return false;
    }
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    // A new file has no real path yet; its nearest existing folder decides.
    target
        .ancestors()
        .find_map(|ancestor| ancestor.canonicalize().ok())
        .is_some_and(|real| real.starts_with(root))
}

pub(super) enum SessionRequest<'a> {
    New,
    Switch(&'a Path),
    State,
    Name(&'a str),
    Compact(&'a str),
}

/// The request id of a `/model` switch; its refusal surfaces as an error.
pub(super) const MODEL_REQUEST_ID: &str = "plexi-model";

fn sessions_dir(profile: &Path, context_id: u64) -> PathBuf {
    profile
        .join("assistant-pi")
        .join("sessions")
        .join(context_id.to_string())
}

pub(super) struct PiProcess {
    child: Child,
    start: ProcStart,
    credentials: PaneCredentials,
    route: pi_proxy::RouteBinding,
    input: mpsc::Sender<(&'static str, Value)>,
    pub(super) events: mpsc::Receiver<Event>,
    /// The folder Pi started in; a re-rooted context leaves it behind.
    root: PathBuf,
}

impl PiProcess {
    pub(super) fn start(
        profile: &Path,
        scope: CredentialScope,
        pane: u64,
        session: &str,
        monitor: Arc<PermissionMonitor>,
        wake: Option<Arc<dyn UiWake>>,
        target: &crate::config::PiTarget,
    ) -> Result<Self, String> {
        let agent_dir = profile.join("assistant-pi");
        let sessions_dir = sessions_dir(profile, scope.context_id);
        std::fs::create_dir_all(&sessions_dir)
            .map_err(|err| format!("Cannot create the Assistant's Pi session directory: {err}"))?;
        let package = crate::cli::agent::provision_pi_package(profile)?;
        let root = scope.workspace_root.clone();
        let context = scope.context_id;
        let mut grant = PaneAuthority::admit(
            profile,
            GrantRequest {
                pane_id: pane,
                source: GrantSource::PluginInstance { pane_id: pane },
                parent: None,
                role: None,
                scope,
                workspace_secret_root: None,
                agent_command: true,
                spawned_by: "system".into(),
            },
        );
        grant.can_call = Delegation::none();
        grant.can_handoff = Delegation::none();
        let authority = LivePaneAuthority::admitted(grant);
        // Pi owns provider configuration in its agent directory. Pass no
        // inherited workspace secrets, provider keys, or parent-pane identity.
        let mut env: HashMap<_, _> = [
            "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "LC_ALL",
        ]
        .into_iter()
        .filter_map(|name| crate::host::env::var(name).map(|value| (name.to_owned(), value)))
        .collect();
        env.insert("PLEXI_PANE_ID".into(), pane.to_string());
        env.insert("PLEXI_CONTEXT_ID".into(), context.to_string());
        // A bare `plexi` in Pi's bash routes to this channel as it does from
        // a pane shell; otherwise the stable launcher runs another build.
        env.insert("PLEXI_RUNNING".into(), "1".into());
        if let Some(channel) = crate::config::build_channel() {
            env.insert("PLEXI_CHANNEL".into(), channel);
        }
        let cli = std::env::current_exe()
            .map_err(|err| format!("Cannot locate the Plexi binary for Pi tools: {err}"))?;
        let credentials =
            PaneCredentials::issue_assistant_call(authority.clone(), monitor, &mut env);
        pi_proxy::scrub_provider_env(&mut env);
        pi_proxy::configure_pane_env(&mut env, true);
        let route = pi_proxy::bind_route(
            &mut env,
            credentials
                .call_token()
                .ok_or("The Assistant has no call credential")?,
            target,
        )?;
        let mut command = crate::host::env::command("pi");
        command
            .env_clear()
            .envs(env)
            .env("PLEXI_CLI_BIN", cli)
            .env(
                "PLEXI_SOCKET",
                plexi_distribution::host_presence::endpoint_in(profile),
            )
            .env("PLEXI_CONTEXT_ROOT", &root)
            .current_dir(&root)
            .args(["--mode", "rpc", "--no-approve", "--agent-dir"])
            .arg(&agent_dir)
            .args(["--no-extensions", "-e"])
            .arg(package)
            // Pi's own read-only tools; pi-plexi waives their prompt inside the workspace.
            .args(["--tools", "+ls,+grep,+find"])
            .args(target.launch_args())
            .arg("--session-dir")
            .arg(sessions_dir)
            .args(["--session-id", session])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound && root.is_dir() {
                "pi_not_installed: Install Pi with npm install -g @earendil-works/pi-coding-agent and put pi on PATH.".into()
            } else {
                format!("Could not start Pi in {}: {err}", root.display())
            }
        })?;
        let pid = child.id();
        let Some(start) = process_info(pid).map(|info| info.start) else {
            stop(&mut child);
            return Err("Could not establish the Pi process identity".into());
        };
        let mut stdin = child.stdin.take().expect("piped Pi stdin");
        let stdout = child.stdout.take().expect("piped Pi stdout");
        let (input, outgoing) = mpsc::channel::<(&str, Value)>();
        let (incoming, events) = mpsc::sync_channel(256);
        let writer_events = incoming.clone();
        let writer_wake = wake.clone();
        std::thread::spawn(move || {
            for (method, command) in outgoing {
                if let Err(error) = writeln!(stdin, "{command}") {
                    log::warn!("assistant_pi: write failed pid={pid}: {error}");
                    let _ =
                        writer_events.send(Event::Error(format!("Pi RPC write failed: {error}")));
                    if let Some(wake) = &writer_wake {
                        wake.wake("assistant_pi");
                    }
                    break;
                }
                log::info!("assistant_pi: command sent pid={pid} method={method}");
            }
        });
        std::thread::spawn(move || {
            let publish = |event| {
                incoming.send(event)?;
                if let Some(wake) = &wake {
                    wake.wake("assistant_pi");
                }
                Ok::<_, mpsc::SendError<Event>>(())
            };
            let mut translator = Translator::default();
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => match translator.translate(&line) {
                        Ok(Some(event)) => {
                            if publish(event).is_err() {
                                return;
                            }
                        }
                        Err(error) => log::warn!("assistant_pi: malformed RPC pid={pid}: {error}"),
                        _ => {}
                    },
                    Err(error) => {
                        log::warn!("assistant_pi: read failed pid={pid}: {error}");
                        break;
                    }
                }
            }
            let _ = publish(Event::Exited);
        });
        authority.mark_live();
        log::info!(
            "assistant_pi: spawned pid={pid} pane={pane} agent_dir={} context={context} cwd={}",
            agent_dir.display(),
            root.display()
        );
        Ok(Self {
            child,
            start,
            credentials,
            route,
            input,
            events,
            root,
        })
    }

    #[cfg(test)]
    pub(super) fn call_token(&self) -> Option<&str> {
        self.credentials.call_token()
    }

    pub(super) fn binding(&self) -> (u32, ProcStart, &Arc<LivePaneAuthority>) {
        (self.child.id(), self.start, self.credentials.authority())
    }

    pub(super) fn send_prompt(&self, id: &str, prompt: String) -> Result<(), String> {
        self.send("prompt", json!({"type":"prompt","id":id,"message":prompt}))
    }

    pub(super) fn abort(&self) -> Result<(), String> {
        self.send("abort", json!({"type":"abort"}))
    }

    pub(super) fn answer(&self, id: &str, answer: DialogAnswer) -> Result<(), String> {
        self.send("extension_ui_response", dialog_response(id, answer))
    }

    /// Whether `target` can replace the running model over RPC. Pi's proxy
    /// route is fixed for the process, and pi-plexi registers only the launch
    /// model under `openai-compatible`, so any other switch restarts Pi.
    pub(super) fn switches_in_place(&self, target: &crate::config::PiTarget) -> bool {
        *self.route.route() == crate::config::ModelRoute::OpenRouter
            && target.route() == Ok(crate::config::ModelRoute::OpenRouter)
    }

    /// Switch the running Pi to `target` (Pi RPC `set_model` and
    /// `set_thinking_level`).
    pub(super) fn set_model(&self, target: &crate::config::PiTarget) -> Result<(), String> {
        self.send(
            "set_model",
            json!({"type":"set_model","id":MODEL_REQUEST_ID,"provider":target.provider,"modelId":target.model}),
        )?;
        self.send(
            "set_thinking_level",
            json!({"type":"set_thinking_level","id":MODEL_REQUEST_ID,"level":target.thinking}),
        )
    }

    pub(super) fn session_command(&self, request: SessionRequest<'_>) -> Result<(), String> {
        let (method, mut data) = match request {
            SessionRequest::New => ("new_session", json!({})),
            SessionRequest::Switch(path) => ("switch_session", json!({"sessionPath":path})),
            SessionRequest::State => ("get_state", json!({})),
            SessionRequest::Name(name) => ("set_session_name", json!({"name":name})),
            SessionRequest::Compact("") => ("compact", json!({})),
            SessionRequest::Compact(hint) => ("compact", json!({"customInstructions":hint})),
        };
        data["type"] = json!(method);
        data["id"] = json!("plexi-session");
        self.send(method, data)
    }

    fn send(&self, method: &'static str, command: Value) -> Result<(), String> {
        self.input
            .send((method, command))
            .map_err(|_| "Pi RPC input closed".to_string())
    }
}

impl Drop for PiProcess {
    fn drop(&mut self) {
        self.credentials.revoke();
        stop(&mut self.child);
    }
}

fn stop(child: &mut Child) {
    let pid = child.id();
    // The unreaped leader still owns this process group, so the ID cannot
    // have been recycled. This also stops descendants of a Pi tool.
    #[cfg(unix)]
    let result = unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
    #[cfg(unix)]
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            log::warn!("assistant_pi: kill failed pid={pid}: {error}");
        }
    }
    // No process group to signal on Windows: a Pi tool's children outlive it.
    #[cfg(windows)]
    if let Err(error) = child.kill() {
        log::warn!("assistant_pi: kill failed pid={pid}: {error}");
    }
    match child.wait() {
        Ok(status) => log::info!("assistant_pi: exited pid={pid} {status}"),
        Err(error) => log::warn!("assistant_pi: wait failed pid={pid}: {error}"),
    }
}

pub(super) struct PiSession {
    pub(super) pane: Option<u64>,
    pub(super) scope: CredentialScope,
    pub(super) process: Option<PiProcess>,
    pub(super) wake: Option<Arc<dyn UiWake>>,
    /// Running tool calls by Pi call id: tool name and its `args` JSON.
    pub(super) tools: HashMap<String, (String, String)>,
    pub(super) dialogs: std::collections::VecDeque<super::pi_ui::Dialog>,
    pub(super) context_consent_guard: crate::broker::consent::ConsentGuard,
    pub(super) pending: Option<super::pi_ui::PendingSessionCommand>,
    /// The waiting approval mirrored into Needs you: its owner and summary.
    pub(super) filed_approval: Option<(crate::broker::principal::PanePrincipal, String)>,
    /// The tool mode chosen for this context once the host has shown it;
    /// the inner `None` means none is chosen yet.
    pub(super) context_mode: Option<Option<AssistantToolMode>>,
    /// A mode chosen in this pane that the host has not shown back yet.
    pub(super) requested_mode: Option<AssistantToolMode>,
    /// A header gesture, consumed by the body in the same paint pass
    /// before any modal can return early. Never used to authorize a tool.
    pub(super) header_choice: Option<AssistantToolMode>,
    /// `[permissions] assistant_mode`, for a context with no mode chosen.
    pub(super) default_mode: AssistantToolMode,
    pub(super) trust_offer_guard: crate::broker::consent::ConsentGuard,
    pub(super) trust_offer_shown: bool,
}

impl PiSession {
    pub(super) fn new(context_id: u64, workspace_root: PathBuf) -> Self {
        Self {
            pane: None,
            scope: CredentialScope {
                context_id,
                workspace_root,
            },
            process: None,
            wake: None,
            tools: HashMap::new(),
            dialogs: Default::default(),
            context_consent_guard: Default::default(),
            pending: None,
            filed_approval: None,
            context_mode: None,
            requested_mode: None,
            header_choice: None,
            default_mode: crate::config::PlexiConfig::load().assistant_tool_mode(),
            trust_offer_guard: Default::default(),
            trust_offer_shown: false,
        }
    }

    pub(super) fn tool_mode(&self) -> AssistantToolMode {
        self.requested_mode
            .or(self.context_mode.flatten())
            .unwrap_or(self.default_mode)
    }

    /// The first open in a context with no mode chosen, under the Ask default.
    pub(super) fn trust_offer_due(&self) -> bool {
        self.requested_mode.is_none()
            && self.context_mode == Some(None)
            && self.default_mode == AssistantToolMode::Ask
    }

    /// Whether the current mode answers this Pi tool prompt without asking.
    /// Only the host-kept mode waives; a choice the host has not taken yet
    /// can only tighten it.
    pub(super) fn waives(&self, message: &str) -> bool {
        if self
            .process
            .as_ref()
            .is_some_and(|process| process.root != self.scope.workspace_root)
        {
            return false;
        }
        let kept = self.context_mode.flatten().unwrap_or(self.default_mode);
        let mode = match self.requested_mode {
            Some(requested) if rank(requested) < rank(kept) => requested,
            _ => kept,
        };
        match mode {
            AssistantToolMode::Ask => false,
            AssistantToolMode::TrustContext => {
                stays_in_context(&self.scope.workspace_root, message)
            }
            AssistantToolMode::FullAuto => true,
        }
    }

    pub(super) fn saved_sessions(
        &self,
        profile: &Path,
    ) -> Result<HashMap<String, PathBuf>, String> {
        let dir = sessions_dir(profile, self.scope.context_id);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(err) => {
                return Err(format!(
                    "Could not list Pi sessions in {}: {err}",
                    dir.display()
                ))
            }
        };
        let mut sessions = HashMap::new();
        let workspace = self
            .scope
            .workspace_root
            .canonicalize()
            .map_err(|err| format!("Could not resolve the Pi workspace root: {err}"))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("Could not list Pi sessions: {err}"))?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let file_type = entry
                .file_type()
                .map_err(|err| format!("Could not inspect Pi session {}: {err}", path.display()))?;
            if !file_type.is_file() {
                continue;
            }
            // Pi's switch_session requires a path. Match the session header
            // by ID and workspace as Pi's --session-id does on relaunch.
            let header = (|| -> Result<Value, String> {
                let file = fs::File::open(&path).map_err(|err| err.to_string())?;
                let mut line = String::new();
                BufReader::new(file)
                    .read_line(&mut line)
                    .map_err(|err| err.to_string())?;
                serde_json::from_str(&line).map_err(|err| err.to_string())
            })();
            let header = match header {
                Ok(header) => header,
                Err(err) => {
                    log::warn!("assistant_pi: unreadable session {}: {err}", path.display());
                    continue;
                }
            };
            let Some(id) = header["id"]
                .as_str()
                .filter(|id| super::safe_conversation_id(id))
            else {
                continue;
            };
            let same_workspace = header["cwd"]
                .as_str()
                .and_then(|cwd| Path::new(cwd).canonicalize().ok())
                .is_some_and(|cwd| cwd == workspace);
            if header["type"] == "session"
                && same_workspace
                && sessions.insert(id.into(), path).is_some()
            {
                return Err(format!("Duplicate Pi session ID `{id}`."));
            }
        }
        Ok(sessions)
    }
}

#[cfg(test)]
mod tests {
    use super::stays_in_context;

    #[test]
    fn trust_this_context_asks_for_paths_outside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ctx");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("out")).unwrap();
        let inside = |message: &str| stays_in_context(&root, message);
        assert!(inside(r#"{"command":"cargo test"}"#));
        assert!(inside(r#"{"path":"src/new.rs","content":"x"}"#));
        assert!(inside(&format!(r#"{{"path":"{}/src"}}"#, root.display())));
        assert!(!inside(r#"{"path":"../secret"}"#));
        assert!(!inside(r#"{"path":"/etc/hosts"}"#));
        assert!(!inside(r#"{"path":"out/elsewhere.txt"}"#));
        assert!(!inside(r#"{"path":"~/notes"}"#));
        assert!(!inside(r#"{"path":7}"#));
        assert!(!inside("not json"));
    }
}
