//! The one terminal constructor (stint 1632).
//!
//! Every terminal pane is built by [`PlexiApp::construct_terminal`] from an
//! owned [`TerminalLaunch`] carrying an admitted (or validated restored)
//! grant's live handle, in this order:
//!
//! 1. the handle exists for the pane's real id before anything can
//!    authenticate;
//! 2. bind the working directory exactly as the launch states it;
//! 3. build the permitted environment, resolving only the secret classes the
//!    grant is eligible for, each from its admitted root;
//! 4. issue the call credential and the host-MCP bearer from the handle,
//!    last, and start the backend.
//!
//! Both credentials carry the handle, so every authenticator resolves the
//! grant and the current scope revision from the credential itself. A sealed
//! grant gets neither credential. The returned pane owns its credentials;
//! dropping a pane that was never installed (or closing an installed one)
//! revokes the handle and both credentials. Placement receives a finished
//! pane; it never chooses a directory, a secret class, or an authority.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::app::PlexiApp;
use crate::broker::gate::{PermissionMonitor, ASSISTANT_AI_LEDGER_ID};
use crate::broker::pane_authority::LivePaneAuthority;
use crate::host::pane::{TerminalPane, TerminalSpawnError};
use crate::host::shell;

use super::create::PaneContextEnv;

/// The command a terminal starts with instead of an interactive shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaunchCommand {
    pub(crate) command: String,
    pub(crate) close_on_exit: bool,
}

/// The host-MCP bearer a pane receives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum McpBearer {
    /// A bearer registered for this pane's binding.
    Pane,
    /// A team worker's agent run token. No pane bearer is minted under it.
    RunToken(String),
}

/// Everything a terminal is constructed from, decided before construction.
/// Who the pane is comes only from `authority`.
#[derive(Clone, Debug)]
pub(crate) struct TerminalLaunch {
    pub(crate) authority: Arc<LivePaneAuthority>,
    pub(crate) context: PaneContextEnv,
    /// Exactly the directory the shell starts in; `None` is the backend
    /// default.
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) command: Option<LaunchCommand>,
    /// The pane closes when its shell exits, with or without a command.
    pub(crate) ephemeral: bool,
    /// Worker metadata (`PLEXI_AGENT_*`, `PLEXI_PARENT_PANE`, ...).
    pub(crate) env: Vec<(String, String)>,
    pub(crate) mcp: McpBearer,
    pub(crate) profile_dir: PathBuf,
}

impl TerminalLaunch {
    /// The pane id the grant was admitted for.
    pub(crate) fn pane_id(&self) -> u64 {
        self.authority.pane_id()
    }
}

/// The credentials issued for one pane and the binding they were issued
/// from. Owned by the pane: each credential is held by its exact handle, so
/// revoking them can never touch another pane's, even one that reuses this
/// pane id. They are revoked when the pane is logically removed
/// ([`Self::revoke`]), and at the latest when they drop.
pub(crate) struct PaneCredentials {
    call: Option<(Arc<PermissionMonitor>, String)>,
    /// This pane's own host-MCP registration, or the run token whose
    /// association with this pane it holds. `None` with no MCP server.
    mcp: Option<String>,
    authority: Arc<LivePaneAuthority>,
}

impl std::fmt::Debug for PaneCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneCredentials")
            .field("pane_id", &self.authority.pane_id())
            .field("incarnation", &self.authority.incarnation())
            .field("call", &self.call.is_some())
            .field("mcp", &self.mcp.is_some())
            .finish()
    }
}

impl PaneCredentials {
    /// Issue the pane's credentials from its installed binding and publish
    /// them into `env`. This is the first instant either can authenticate.
    fn issue(
        authority: Arc<LivePaneAuthority>,
        profile_dir: &std::path::Path,
        mcp: &McpBearer,
        env: &mut HashMap<String, String>,
    ) -> Self {
        let binding = authority.clone();
        let pane_id = binding.pane_id();
        env.remove("PLEXI_CALL_CREDENTIAL");
        crate::plexi_ai::pi_proxy::configure_pane_env(env, false);
        if binding.grant().posture().is_err() {
            log::info!("pane_env: pane {pane_id} is sealed; no credential issued");
            let credentials = Self {
                call: None,
                mcp: None,
                authority,
            };
            #[cfg(test)]
            probes::published(&credentials, env);
            return credentials;
        }
        let call = match PermissionMonitor::for_profile(profile_dir) {
            Ok(monitor) => {
                let token = monitor.issue_pane_credential(&binding);
                env.insert("PLEXI_CALL_CREDENTIAL".into(), token.clone());
                Some((monitor, token))
            }
            Err(error) => {
                log::error!("pane_env: no call credential for pane {pane_id}: {error}");
                None
            }
        };
        let mcp = match mcp {
            McpBearer::Pane => {
                crate::app::host_mcp::register_pane_bearer(&binding).map(|(port, token)| {
                    env.insert("PLEXI_HOST_MCP_PORT".into(), port.to_string());
                    env.insert("PLEXI_HOST_MCP_TOKEN".into(), token.clone());
                    token
                })
            }
            McpBearer::RunToken(token) => {
                if let Some(port) = crate::app::host_mcp::bound_port() {
                    env.insert("PLEXI_HOST_MCP_PORT".into(), port.to_string());
                }
                env.insert("PLEXI_HOST_MCP_TOKEN".into(), token.clone());
                // The run acts for this pane too: requests under its token
                // are bounded by the run's limits and this pane's ceiling.
                crate::app::host_mcp::associate_run_token(token, &binding);
                Some(token.clone())
            }
        };
        let credentials = Self {
            call,
            mcp,
            authority,
        };
        #[cfg(test)]
        probes::published(&credentials, env);
        credentials
    }

    pub(crate) fn issue_assistant_call(
        authority: Arc<LivePaneAuthority>,
        monitor: Arc<PermissionMonitor>,
        env: &mut HashMap<String, String>,
    ) -> Self {
        let token = monitor.issue_pane_credential_for(&authority, ASSISTANT_AI_LEDGER_ID);
        env.insert("PLEXI_CALL_CREDENTIAL".into(), token.clone());
        Self {
            call: Some((monitor, token)),
            mcp: None,
            authority,
        }
    }

    pub(crate) fn authority(&self) -> &Arc<LivePaneAuthority> {
        &self.authority
    }

    /// Revoke the handle, retire its decisions, and release both credentials.
    pub(crate) fn revoke(&mut self) {
        let was_revoked = self.authority.is_revoked();
        self.authority.revoke();
        let call = self.call.take();
        let mcp = self.mcp.take();
        if was_revoked && call.is_none() && mcp.is_none() {
            return;
        }
        let monitor = if let Some((monitor, token)) = call {
            monitor.revoke_credential(&token);
            Some(monitor)
        } else {
            PermissionMonitor::loaded(&self.authority.grant().profile)
        };
        if let Some(monitor) = monitor {
            monitor.retire_pane(&self.authority.principal());
        }
        if let Some(token) = mcp {
            crate::app::host_mcp::revoke_pane_bearer(&token);
        }
        log::info!(
            "pane_credentials: revoked pane={} incarnation={}",
            self.authority.pane_id(),
            self.authority.incarnation()
        );
    }

    /// A holder of `authority` with no credential issued (tests).
    #[cfg(test)]
    pub(crate) fn without_tokens(authority: Arc<LivePaneAuthority>) -> Self {
        Self {
            call: None,
            mcp: None,
            authority,
        }
    }

    #[cfg(test)]
    pub(crate) fn mcp_token(&self) -> Option<&str> {
        self.mcp.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn call_token(&self) -> Option<&str> {
        self.call.as_ref().map(|(_, token)| token.as_str())
    }
}

impl Drop for PaneCredentials {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl PlexiApp {
    /// Construct one terminal pane from `launch`. See the module docs for
    /// the order. The pane is not installed anywhere; dropping it on a
    /// failed placement releases everything construction acquired.
    pub(crate) fn construct_terminal(
        &self,
        launch: TerminalLaunch,
    ) -> Result<TerminalPane, TerminalSpawnError> {
        Self::construct_terminal_in(
            &self.ctx,
            &self.pty_event_tx,
            &self.colors,
            self.default_font_size,
            self.config.terminal_open_in_plexi(),
            launch,
        )
    }

    /// [`Self::construct_terminal`] for a caller that has no `PlexiApp` yet
    /// (workspace restore).
    pub(crate) fn construct_terminal_in(
        ctx: &egui::Context,
        pty_event_tx: &std::sync::mpsc::Sender<(u64, egui_term::PtyEvent)>,
        colors: &crate::ui::theme::Colors,
        default_font_size: f32,
        open_in_plexi: bool,
        launch: TerminalLaunch,
    ) -> Result<TerminalPane, TerminalSpawnError> {
        let TerminalLaunch {
            authority,
            context,
            cwd,
            command,
            ephemeral,
            env: worker_env,
            mcp,
            profile_dir,
        } = launch;
        // 1. The handle for the real id exists before anything can
        // authenticate.
        let grant = authority.grant();
        let pane_id = grant.pane_id;
        let agent_pane = !grant.is_desktop();
        let secrets = grant.secrets.workspace_terminal_env;
        log::info!(
            "construct_terminal: pane_id={pane_id} context_id={} cwd={cwd:?} workspace_secrets={secrets} agent_pane={agent_pane}",
            context.context_id,
        );
        let mut env = shell::build_env_with_secrets(
            grant.secrets.workspace_root.as_deref(),
            secrets,
            Some(context.context_id),
        );
        for name in [
            "PLEXI_PARENT_PANE",
            "PLEXI_EPHEMERAL",
            "PLEXI_AGENT_HARNESS",
            "PLEXI_AGENT_ROLE",
            "PLEXI_AGENT_ID",
            "PLEXI_AGENT_SPAWNED",
        ] {
            env.remove(name);
        }
        env.insert("PLEXI_PANE_ID".into(), pane_id.to_string());
        env.insert("PLEXI_SOCKET".into(), crate::platform::ipc::endpoint());
        env.insert("PLEXI_CONTEXT_ID".into(), context.context_id.to_string());
        env.insert("PLEXI_CONTEXT_NAME".into(), context.name.clone());
        env.insert(
            "PLEXI_CONTEXT_DESCRIPTION".into(),
            context.description.clone(),
        );
        if let Some(root) = &context.root {
            env.insert(
                "PLEXI_CONTEXT_ROOT".into(),
                root.to_string_lossy().into_owned(),
            );
        }
        env.insert("PLEXI_CONTEXT_DEPTH".into(), context.depth.to_string());
        if agent_pane {
            env.insert("PLEXI_AGENT_SPAWNED".into(), "1".into());
        }
        crate::broker::seal::scrub_pane_env(&mut env, agent_pane);
        // Only a desktop pane keeps the profile-scoped shell integration that
        // holds the shim first on PATH; a restricted pane's env drops profile
        // paths, so its `open` stays the plain macOS command.
        let open_shim = open_in_plexi && !agent_pane;
        if open_shim {
            shell::prepend_open_shim(&mut env);
        }
        log::info!(
            "construct_terminal: pane_id={pane_id} open_in_plexi={open_in_plexi} open_shim={open_shim}"
        );
        env.extend(worker_env);
        if env
            .get("PLEXI_AGENT_HARNESS")
            .is_some_and(|harness| harness == "pi")
        {
            crate::plexi_ai::pi_proxy::scrub_provider_env(&mut env);
        }
        let shell_path = shell::detect_shell();
        let args = shell::default_shell_args(&shell_path, agent_pane);
        let mut settings = egui_term::BackendSettings {
            shell: shell_path,
            args,
            env,
            dynamic_colors: crate::ui::theme::terminal_dynamic_colors(colors),
            working_directory: cwd,
            byte_tap: None,
        };
        if let Some(command) = &command {
            super::apply_initial_cmd(&mut settings, &command.command, command.close_on_exit);
        }

        // 4. Credentials last, from the installed binding; then the backend.
        let credentials = PaneCredentials::issue(authority, &profile_dir, &mcp, &mut settings.env);
        let mut pane = TerminalPane::start(
            pane_id,
            ctx.clone(),
            pty_event_tx.clone(),
            settings,
            default_font_size,
            credentials,
        )?;
        pane.ephemeral |= ephemeral;
        Ok(pane)
    }
}

/// Test probes at the two instants construction order is about: credential
/// publication and backend entry.
#[cfg(test)]
pub(crate) mod probes {
    use std::cell::RefCell;
    use std::collections::HashMap;

    type Published = Box<dyn FnMut(u64, &HashMap<String, String>)>;
    type BackendEntry = Box<dyn FnMut(&egui_term::BackendSettings) -> Result<(), String>>;

    thread_local! {
        static PUBLISHED: RefCell<Option<Published>> = RefCell::new(None);
        static BACKEND_ENTRY: RefCell<Option<BackendEntry>> = RefCell::new(None);
    }

    /// Run `probe` with the pane id and environment at the instant the pane's
    /// credentials are published, on this thread, until the guard drops.
    pub(crate) fn on_publish(probe: impl FnMut(u64, &HashMap<String, String>) + 'static) -> Guard {
        PUBLISHED.with(|p| *p.borrow_mut() = Some(Box::new(probe)));
        Guard(Slot::Published)
    }

    /// Run `probe` with the backend settings just before the backend starts;
    /// an `Err` fails the start.
    pub(crate) fn on_backend_entry(
        probe: impl FnMut(&egui_term::BackendSettings) -> Result<(), String> + 'static,
    ) -> Guard {
        BACKEND_ENTRY.with(|p| *p.borrow_mut() = Some(Box::new(probe)));
        Guard(Slot::BackendEntry)
    }

    enum Slot {
        Published,
        BackendEntry,
    }

    /// Removes its probe when dropped.
    pub(crate) struct Guard(Slot);

    impl Drop for Guard {
        fn drop(&mut self) {
            match self.0 {
                Slot::Published => PUBLISHED.with(|p| *p.borrow_mut() = None),
                Slot::BackendEntry => BACKEND_ENTRY.with(|p| *p.borrow_mut() = None),
            }
        }
    }

    pub(super) fn published(credentials: &super::PaneCredentials, env: &HashMap<String, String>) {
        let pane_id = credentials.authority().pane_id();
        PUBLISHED.with(|p| {
            if let Some(probe) = p.borrow_mut().as_mut() {
                probe(pane_id, env);
            }
        });
    }

    /// The environment `launch` would start its backend with, stopping at
    /// backend entry so no process starts.
    pub(crate) fn env_at_backend_entry(launch: super::TerminalLaunch) -> HashMap<String, String> {
        env_at_backend_entry_with(launch, true)
    }

    /// [`env_at_backend_entry`] with `[terminal] open_in_plexi` set to `open_in_plexi`.
    pub(crate) fn env_at_backend_entry_with(
        launch: super::TerminalLaunch,
        open_in_plexi: bool,
    ) -> HashMap<String, String> {
        let seen = std::rc::Rc::new(RefCell::new(None));
        let record = seen.clone();
        let _entry = on_backend_entry(move |settings| {
            *record.borrow_mut() = Some(settings.env.clone());
            Err("stopped at backend entry".into())
        });
        let (tx, _rx) = std::sync::mpsc::channel();
        let colors = crate::ui::theme::Colors::from_config(&crate::config::ThemeConfig::default());
        let started = crate::app::PlexiApp::construct_terminal_in(
            &egui::Context::default(),
            &tx,
            &colors,
            14.0,
            open_in_plexi,
            launch,
        );
        assert!(
            started.is_err(),
            "the probe stops construction at backend entry"
        );
        let env = seen.borrow_mut().take();
        env.expect("construction reached backend entry")
    }

    pub(crate) fn backend_entry(settings: &egui_term::BackendSettings) -> Result<(), String> {
        BACKEND_ENTRY.with(|p| match p.borrow_mut().as_mut() {
            Some(probe) => probe(settings),
            None => Ok(()),
        })
    }
}
