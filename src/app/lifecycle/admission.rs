//! Caller authority checks and the focus/attention side effects shared by handlers.

use crate::app::PlexiApp;
use crate::rpc::write_json_response;

impl PlexiApp {
    /// Point focus at the window and tile that own `from_pane_id` so a
    /// spawn lands beside its caller, returning `(target_window,
    /// focused_pane_before_redirect)`. The caller restores that saved pane
    /// through `restore_window_focused_pane` once the launch settles.
    /// `kind` only names the caller in the log line. No `from_pane_id`, or
    /// one that names no live pane, leaves focus alone and reports
    /// `fallback_win`.
    pub(super) fn redirect_focus_to_spawn_origin(
        &mut self,
        from_pane_id: Option<plexi_host_model::model::PaneId>,
        kind: &str,
        fallback_win: usize,
    ) -> (usize, Option<egui_tiles::TileId>) {
        let Some(from_id) = from_pane_id else {
            return (fallback_win, self.windows[fallback_win].focused_pane);
        };
        match self.find_pane_in_any_window(from_id) {
            Some((fw, ft)) => {
                log::info!(
                    "pane_ipc: spawn_pane {kind}: targeting from_pane_id={from_id} win_idx={fw}"
                );
                let saved = self.windows[fw].focused_pane;
                self.active_window = fw;
                self.set_window_focused_pane(fw, ft);
                (fw, saved)
            }
            None => {
                log::warn!(
                    "pane_ipc: spawn_pane {kind}: from_pane_id={from_id} not found, using focused pane"
                );
                (fallback_win, self.windows[fallback_win].focused_pane)
            }
        }
    }

    /// The agents-API caller for `origin`, from the host's classification
    /// only (stint 1285). A pane is scoped to its live context root; the
    /// requested workspace or working directory outside it is denied.
    /// A placement anchor is authorized apart from who the caller is
    /// (stint 1285): a pane may place beside a pane of its own context, an
    /// outside process and host code beside any pane they name, a plugin
    /// beside none. It never changes whose grants the worker runs under.
    pub(super) fn authorize_agent_anchor(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        anchor: Option<u64>,
    ) -> Result<(), String> {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        let Some(anchor) = anchor else {
            return Ok(());
        };
        let (anchor_window, _) = self
            .find_pane_in_any_window(anchor)
            .ok_or_else(|| format!("anchor pane {anchor} not found"))?;
        match origin {
            RequestOrigin::Socket(SocketCaller::Pane(pane)) => {
                if self.windows[anchor_window].context_id == pane.context_id {
                    Ok(())
                } else {
                    Err(format!(
                        "anchor pane {anchor} is outside the caller's context"
                    ))
                }
            }
            RequestOrigin::Socket(SocketCaller::External(_))
            | RequestOrigin::HostUi
            | RequestOrigin::HostSystem => Ok(()),
            RequestOrigin::Socket(SocketCaller::Unidentified(_))
            | RequestOrigin::InjectedInput(_)
            | RequestOrigin::SpawnQueue
            | RequestOrigin::PluginGuest(_) => Err(format!(
                "this caller cannot place a worker beside pane {anchor}"
            )),
        }
    }

    pub(crate) fn agents_caller(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        payload: &serde_json::Value,
    ) -> Result<crate::agent::runs::AgentsCaller, String> {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        let socket = match origin {
            RequestOrigin::Socket(caller) => caller,
            other => return Err(format!("the agents API is not served to {}", other.class())),
        };
        let principal = socket
            .principal()
            .ok_or_else(|| "the caller could not be identified".to_string())?;
        let SocketCaller::Pane(pane) = socket else {
            return Ok(crate::agent::runs::AgentsCaller::Principal {
                principal,
                acting_for: None,
                agent: None,
                context_root: None,
                context_denied: false,
            });
        };
        let pane_id = pane.terminal_pane;
        if self.pane_principal(pane_id).as_ref() != Some(&pane.authority.principal()) {
            return Err("the pane requester has expired".into());
        }
        let context_root = self.pane_context_authority_root(pane_id);
        let path_of = |key: &str| {
            payload
                .get(key)
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
        };
        let context_denied = path_of("execution_cwd")
            .or_else(|| path_of("workspace"))
            .is_some_and(|p| {
                context_root.as_ref() != Some(&crate::platform::path::canonical_or_self(&p))
                    || !self.pane_may_access_context_root(pane_id, &p)
            })
            || path_of("caller_cwd")
                .is_some_and(|p| !self.pane_may_access_context_root(pane_id, &p));
        let agent = self.team_member_for_pane(pane_id);
        log::info!(
            "agents_api: caller pane={pane_id} agent={agent:?} context_root={context_root:?} context_denied={context_denied}"
        );
        Ok(crate::agent::runs::AgentsCaller::Principal {
            principal,
            acting_for: None,
            agent,
            context_root,
            context_denied,
        })
    }

    /// Why `origin` may not report for `target` (stint 1285): a socket
    /// caller reports only for its own pane, by its terminal or the view
    /// covering it. Host code reports for any pane.
    pub(super) fn foreign_report(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        target: plexi_host_model::model::PaneId,
    ) -> Option<String> {
        use crate::broker::caller::SocketCaller;
        match origin.socket_caller()? {
            SocketCaller::Pane(pane)
                if (pane.visible_pane == target || pane.terminal_pane == target)
                    && self.pane_principal(pane.terminal_pane).as_ref()
                        == Some(&pane.authority.principal()) =>
            {
                None
            }
            SocketCaller::Pane(pane) => Some(format!(
                "pane {} cannot act as pane {target}",
                pane.terminal_pane
            )),
            caller => Some(format!(
                "a {} caller cannot act as pane {target}",
                caller.class()
            )),
        }
    }

    /// [`crate::app::attention_queue::file_pane_needs_you`] as the live pane `pane_id`.
    pub(super) fn file_pane_needs_you(
        &self,
        pane_id: plexi_host_model::model::PaneId,
        kind: crate::broker::gate::NeedsYouKind,
        summary: String,
        session_id: Option<String>,
        explicit_ask: bool,
    ) -> Result<String, String> {
        let owner = self
            .pane_principal(pane_id)
            .ok_or("pane has no live authority")?;
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .map_err(|error| {
                    log::info!("needs_you: could not file for pane {pane_id}: {error}");
                    error.to_string()
                })?;
        crate::app::attention_queue::file_pane_needs_you(
            &monitor,
            owner,
            pane_id,
            kind,
            summary,
            session_id,
            explicit_ask,
        )
    }

    pub(super) fn withdraw_exited_agent_attention(&mut self, pane_id: u64) {
        self.forget_prompts(pane_id);
        self.withdraw_agent_attention_items(
            pane_id,
            crate::broker::gate::AgentQuestionEnd::AgentExited,
        );
    }

    /// Admit `caller` to read the agents dashboard of `workspace`: a pane
    /// within its own context scope, an outside process once approved for
    /// this workspace. The permit is what list, open and follow commit
    /// against; anything else is refused (stints 1285, 1716).
    pub(crate) fn admit_dashboard_workspace(
        &self,
        caller: &crate::broker::caller::SocketCaller,
        workspace: &str,
    ) -> Result<
        crate::broker::permit::Permit<crate::broker::permit::ReadDashboard>,
        crate::app::socket_policy::Refusal,
    > {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        let refuse = |message: String| {
            log::info!(
                "command_view: refused workspace={workspace} caller={}: {message}",
                caller.class()
            );
            crate::app::socket_policy::Refusal {
                code: "permission_denied",
                message,
            }
        };
        let dashboard = crate::release::ReleaseFeature::AgentsDashboard;
        if !crate::release::feature_enabled(dashboard) {
            let refusal = refuse(crate::release::feature_unavailable_text(dashboard));
            return Err(crate::app::socket_policy::Refusal {
                code: "experiment_disabled",
                ..refusal
            });
        }
        // Resolved once: containment, approval and every read use this path.
        let canonical =
            crate::broker::permit::ReadDashboard::canonical(std::path::Path::new(workspace));
        let path = canonical.as_path();
        if let SocketCaller::Pane(pane) = caller {
            if !self.pane_may_access_context_root(pane.terminal_pane, path) {
                return Err(refuse(format!(
                    "{workspace} is outside pane {}'s context",
                    pane.terminal_pane
                )));
            }
        }
        crate::app::agent_tools::UseSubject::from_origin(&RequestOrigin::Socket(caller.clone()))
            .and_then(|subject| subject.admit_dashboard_read(path))
            .map_err(refuse)
    }

    /// The permit a dashboard `list` or `open` of `workspace` commits against.
    /// Desktop and host code read as themselves and hold none (`Ok(None)`);
    /// a socket caller is bound to the workspace it named, and any other
    /// origin is not served.
    pub(super) fn dashboard_read_permit(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        workspace: &std::path::Path,
    ) -> Result<
        Option<crate::broker::permit::Permit<crate::broker::permit::ReadDashboard>>,
        crate::app::socket_policy::Refusal,
    > {
        use crate::broker::caller::RequestOrigin;
        match origin {
            RequestOrigin::HostUi | RequestOrigin::HostSystem => Ok(None),
            RequestOrigin::Socket(caller) => self
                .admit_dashboard_workspace(caller, &workspace.to_string_lossy())
                .map(Some),
            RequestOrigin::InjectedInput(_)
            | RequestOrigin::PluginGuest(_)
            | RequestOrigin::SpawnQueue => Err(crate::app::socket_policy::Refusal {
                code: "permission_denied",
                message: format!("the agents dashboard is not served to {}", origin.class()),
            }),
        }
    }

    /// The context a `set_context_root` request may name: a pane caller's
    /// own context (a different `context_id` is refused), an explicit one
    /// for an outside process, and the named or active one for host code.
    pub(super) fn set_root_context_for(
        &self,
        origin: &crate::broker::caller::RequestOrigin,
        requested: Option<u64>,
    ) -> Result<Option<u64>, String> {
        use crate::broker::caller::{RequestOrigin, SocketCaller};
        match origin {
            RequestOrigin::Socket(SocketCaller::Pane(pane)) => match requested {
                Some(id) if id != pane.context_id => Err(format!(
                    "permission_denied: pane {} may set only its own context's root, not context {id}",
                    pane.terminal_pane
                )),
                _ => Ok(Some(pane.context_id)),
            },
            RequestOrigin::Socket(SocketCaller::External(_)) => requested.map(Some).ok_or_else(|| {
                "permission_denied: a process outside Plexi names no context; set the root from a pane in that context or from the Plexi window".to_string()
            }),
            RequestOrigin::Socket(SocketCaller::Unidentified(reason)) => Err(format!(
                "permission_denied: caller identity could not be established: {reason}"
            )),
            RequestOrigin::InjectedInput(_)
            | RequestOrigin::PluginGuest(_)
            | RequestOrigin::SpawnQueue => Err(format!(
                "permission_denied: set_context_root is not served to {}",
                origin.class()
            )),
            RequestOrigin::HostUi | RequestOrigin::HostSystem => Ok(requested),
        }
    }

    pub(super) fn refuse_cross_pane(
        &self,
        kind: &str,
        error: &str,
        claimed: u64,
        response_file: &str,
    ) {
        log::info!("pane_ipc: kind={kind} refused: {error}");
        write_json_response(
            response_file,
            serde_json::json!({
                "ok": false,
                "pane_id": claimed,
                "error_code": "permission_denied",
                "error": error,
            }),
        );
    }
}
