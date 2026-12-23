//! Queue building: enqueue, origin resolution and the per-frame sync.

use super::*;

impl crate::workspace::QueuedChildResult {
    /// Completion is enough for waiters. A person needs a summary or payload.
    pub(in crate::app) fn display_content(&self) -> Option<&str> {
        if let Some(summary) = self.summary.as_deref().filter(|s| !s.trim().is_empty()) {
            return Some(summary);
        }
        // Producers serialize validated JSON compactly. A schema may also
        // admit scalars, including false and zero, which are real answers.
        match self.result_json.trim() {
            "" | "{}" | "[]" | "null" => None,
            s if s.starts_with('"')
                && serde_json::from_str::<String>(s).is_ok_and(|v| v.trim().is_empty()) =>
            {
                None
            }
            s => Some(s),
        }
    }
}

impl PlexiApp {
    pub(in crate::app) fn has_completion_content(
        &self,
        pane_id: u64,
        detail: Option<&str>,
    ) -> bool {
        // Fleet refreshes can report Completed without forwarding the pane's detail.
        let detail = detail.or_else(|| {
            self.terminal_incarnation(pane_id)?
                .agent
                .as_ref()?
                .detail
                .as_deref()
        });
        detail.is_some_and(|s| !s.trim().is_empty())
            || self
                .child_result_events
                .get(&pane_id)
                .is_some_and(|ev| ev.display_content().is_some())
    }

    /// Returns the currently focused pane ID at the active context/window.
    pub fn active_focused_pane_id(&self) -> Option<u64> {
        let win = self.windows.get(self.active_window)?;
        let tile = win.focused_pane?;
        let pane_tile = match win.tree.tiles.get(tile) {
            Some(egui_tiles::Tile::Pane(_)) => Some(tile),
            Some(egui_tiles::Tile::Container(_)) => win.find_first_pane_in(tile),
            None => None,
        }?;
        match win.tree.tiles.get(pane_tile) {
            Some(egui_tiles::Tile::Pane(pid)) => Some(*pid),
            _ => None,
        }
    }

    /// Inject a synthetic or test bar into the attention queue and recompute order.
    /// Never opens the decision overlay automatically (R39).
    #[allow(dead_code)]
    pub fn enqueue_attention_bar(&mut self, mut bar: QueueBar) {
        if self.attention_queue.answered_ask_ids.contains(&bar.id)
            || self.attention_queue.dismissed_ids.contains(&bar.id)
        {
            return;
        }
        // Coalesce identical unresolved asks from the same pane.
        if bar.category == QueueCategory::Ask {
            if let Some(existing) = self.attention_queue.synthetic_items.iter_mut().find(|b| {
                b.id == bar.id
                    || (b.category == QueueCategory::Ask
                        && b.pane_id == bar.pane_id
                        && !bar.command_text.is_empty()
                        && b.command_text == bar.command_text
                        && b.summary == bar.summary)
            }) {
                existing.summary = bar.summary;
                return;
            }
        } else if self
            .attention_queue
            .synthetic_items
            .iter()
            .any(|b| b.id == bar.id)
        {
            return;
        }
        if bar.options.is_empty() {
            if bar.category == QueueCategory::Ask {
                bar.options = default_ask_options();
            } else if bar.category == QueueCategory::Notice {
                bar.options = acknowledge_options();
            }
        }
        bar.locked = false;
        self.attention_queue.synthetic_items.push(bar);
        self.sync_attention_queue();
    }

    /// Convenience helper for tests/callers to inject an Ask for a pane.
    #[allow(dead_code)]
    pub fn enqueue_ask(
        &mut self,
        id: impl Into<String>,
        pane_id: u64,
        command_text: impl Into<String>,
        created_at_ms: u64,
        options: Vec<QueueOption>,
    ) {
        let id = id.into();
        let command_text = command_text.into();
        let (context_id, pane_name, context_path) = self.describe_pane_for_queue(pane_id);
        self.enqueue_attention_bar(QueueBar {
            ask: None,
            id: id.clone(),
            category: QueueCategory::Ask,
            pane_id,
            pane_name,
            context_id,
            context_path,
            summary: command_text.clone(),
            command_text,
            options,
            created_at_ms,
            locked: false,
            source: QueueSource::Synthetic { id },
        });
    }

    /// Convenience helper for tests/callers to inject any queue category bar.
    #[allow(dead_code)]
    pub fn enqueue_queue_item(
        &mut self,
        id: impl Into<String>,
        category: QueueCategory,
        pane_id: u64,
        summary: impl Into<String>,
        created_at_ms: u64,
    ) {
        let id = id.into();
        let summary = summary.into();
        let (context_id, pane_name, context_path) = self.describe_pane_for_queue(pane_id);
        self.enqueue_attention_bar(QueueBar {
            ask: None,
            id: id.clone(),
            category,
            pane_id,
            pane_name,
            context_id,
            context_path,
            summary: summary.clone(),
            command_text: summary,
            options: if category == QueueCategory::Ask {
                default_ask_options()
            } else if category == QueueCategory::Notice {
                acknowledge_options()
            } else {
                Vec::new()
            },
            created_at_ms,
            locked: false,
            source: QueueSource::Synthetic { id },
        });
    }

    /// A desktop history row stays visible when its source terminal has gone.
    /// Only the same lifetime can supply a live destination or a pane title.
    pub(crate) fn record_source_pane(
        &self,
        owner: &crate::broker::principal::RecordOwner,
        hint: Option<u64>,
    ) -> Option<u64> {
        use crate::broker::principal::RecordOwner;
        match owner {
            RecordOwner::Pane(pane) => self
                .pane_principal(pane.number())
                .filter(|current| current == pane)
                .map(|current| current.number()),
            RecordOwner::Legacy(_) => None,
            RecordOwner::Actor { .. } | RecordOwner::Host(_) => hint,
        }
    }

    /// Resolve `(context_id, pane_id, pane_name, context_path)` for a queue item
    /// from its optional pane and context bindings, without drifting with the
    /// currently focused window when either binding is known.
    pub(crate) fn resolve_queue_item_origin(
        &self,
        explicit_pane_id: Option<u64>,
        explicit_context_id: Option<u64>,
    ) -> (u64, u64, String, String) {
        let valid_ctx = explicit_context_id
            .filter(|&cid| cid != 0 && self.router.as_slice().iter().any(|c| c.context_id == cid));
        let valid_pane = explicit_pane_id.filter(|&pid| pid != 0);

        if let Some(pid) = valid_pane {
            if let Some((win_idx, _)) = self.find_pane_in_any_window(pid) {
                let win = &self.windows[win_idx];
                let ctx_id = win.context_id;
                let pane_name = win
                    .panes
                    .get(&pid)
                    .and_then(|p| {
                        p.as_terminal()
                            .and_then(|t| t.name.as_deref())
                            .or_else(|| p.as_view().map(|a| a.name.as_str()))
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| format!("pane-{pid}"));
                let ctx_path = self.context_breadcrumb_string(ctx_id);
                return (ctx_id, pid, pane_name, ctx_path);
            }
            let ctx_id = valid_ctx.unwrap_or(0);
            let ctx_path = self.context_breadcrumb_string(ctx_id);
            return (ctx_id, pid, format!("pane-{pid}"), ctx_path);
        }

        let ctx_id = valid_ctx.unwrap_or(0);
        (
            ctx_id,
            0,
            "Unknown source".to_string(),
            self.context_breadcrumb_string(ctx_id),
        )
    }

    pub(crate) fn describe_pane_for_queue(&self, pane_id: u64) -> (u64, String, String) {
        let (ctx_id, _, pane_name, ctx_path) = self.resolve_queue_item_origin(Some(pane_id), None);
        (ctx_id, pane_name, ctx_path)
    }

    /// "<top agent> › … › <name>" for a pane inside an agent tree; `name`
    /// alone for a pane nobody spawned (stint 2205).
    fn queue_tree_label(&self, pane_id: u64, name: &str) -> String {
        let mut chain = vec![name.to_string()];
        let mut cur = pane_id;
        // The guard stops a corrupt parent cycle.
        while let Some(parent) = self.find_parent_pane_id(cur).filter(|_| chain.len() < 16) {
            let (_, _, live_name, _) = self.resolve_queue_item_origin(Some(parent), None);
            let name = if self.find_pane_in_any_window(parent).is_some() {
                live_name
            } else {
                self.fleet_history
                    .borrow()
                    .iter()
                    .rev()
                    .find(|r| r.pane_id == parent)
                    .and_then(|r| r.pane_name.clone())
                    .unwrap_or(live_name)
            };
            chain.push(name);
            cur = parent;
        }
        chain.reverse();
        chain.join(" › ")
    }

    pub fn context_breadcrumb_string(&self, context_id: u64) -> String {
        let mut chain = Vec::new();
        let mut cur = Some(context_id);
        let mut guard = 0;
        while let Some(cid) = cur {
            guard += 1;
            if guard > 32 {
                break;
            }
            if let Some(ctx) = self.router.as_slice().iter().find(|c| c.context_id == cid) {
                chain.push(ctx.name.displayed().to_string());
                cur = ctx.parent_id;
            } else {
                break;
            }
        }
        chain.reverse();
        if chain.is_empty() {
            "workspace".to_string()
        } else {
            chain.join(" › ")
        }
    }

    /// Recomputes `self.attention_queue.items` from all live sources, applying:
    /// 1. Category ordering: `Ask` -> `Failed` -> `Result` -> `Done`, oldest first within each.
    /// 2. Focus-lock rule (R38): focused pane's unresolved ask stays at index 0 with `locked = true`.
    /// 3. Stale overlay check: if the open Decision Overlay's ask or pane disappeared, closes/marks it.
    pub fn sync_attention_queue(&mut self) {
        let live_context_ids: HashSet<u64> = self
            .router
            .as_slice()
            .iter()
            .map(|c| c.context_id)
            .collect();

        // Prune synthetic items whose context was dissolved.
        self.attention_queue
            .synthetic_items
            .retain(|b| b.context_id == 0 || live_context_ids.contains(&b.context_id));

        let mut bars: Vec<QueueBar> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        // Child results and state a live parent agent hears: not the person's.
        let mut routed: Vec<(String, u64)> = Vec::new();

        // 1. Synthetic / explicitly queued items.
        for item in &self.attention_queue.synthetic_items {
            if self.attention_queue.answered_ask_ids.contains(&item.id)
                || self.attention_queue.dismissed_ids.contains(&item.id)
            {
                continue;
            }
            let mut b = item.clone();
            if b.context_id == 0 || !live_context_ids.contains(&b.context_id) {
                let (ctx_id, pane_id, pane_name, _) =
                    self.resolve_queue_item_origin((b.pane_id != 0).then_some(b.pane_id), None);
                b.context_id = ctx_id;
                b.pane_id = pane_id;
                if b.pane_name.is_empty() {
                    b.pane_name = pane_name;
                }
            }
            b.context_path = self.context_breadcrumb_string(b.context_id);
            b.locked = false;
            seen_ids.insert(b.id.clone());
            bars.push(b);
        }

        for review in &self.pending_raw_wasm_launches {
            let id = format!("raw-wasm-review:{}", review.request_id);
            seen_ids.insert(id.clone());
            bars.push(QueueBar {
                id,
                category: QueueCategory::Ask,
                pane_id: 0,
                pane_name: crate::host::guest_text::shown(&review.plugin_id),
                context_id: 0,
                context_path: crate::host::guest_text::shown(
                    &review.workspace_root.to_string_lossy(),
                ),
                summary: "Review WASM host imports".into(),
                command_text: String::new(),
                options: Vec::new(),
                created_at_ms: review.request_id,
                locked: false,
                source: QueueSource::RawWasmReview {
                    request_id: review.request_id,
                },
                ask: None,
            });
        }

        for win in &self.windows {
            for (pane_id, pane) in win.panes.iter() {
                let Some((request_id, pending_id)) = Self::capability_review(pane) else {
                    continue;
                };
                let id = pending_id
                    .unwrap_or_else(|| format!("capability-review:{pane_id}:{request_id}"));
                if !seen_ids.insert(id.clone()) {
                    continue;
                }
                let (context_id, pane_name, context_path) = self.describe_pane_for_queue(*pane_id);
                bars.push(QueueBar {
                    id,
                    category: QueueCategory::Ask,
                    pane_id: *pane_id,
                    pane_name,
                    context_id,
                    context_path,
                    summary: "Review capability request".into(),
                    command_text: String::new(),
                    options: Vec::new(),
                    created_at_ms: request_id,
                    locked: false,
                    source: QueueSource::CapabilityReview { request_id },
                    ask: None,
                });
            }
        }

        // Keep the live reply in the subscription service's original request.
        // The bell holds only its identity and the facts needed for a decision.
        for consent in &self.pending_event_consents {
            if consent.is_cancelled() {
                continue;
            }
            let id = consent.queue_id();
            let owner = crate::broker::principal::RecordOwner::requester(&consent.principal);
            let hint = match &consent.principal {
                crate::broker::principal::Principal::Plugin(plugin) => plugin.instance_id,
                _ => None,
            };
            let (context_id, pane_id, mut pane_name, context_path) = self
                .resolve_queue_item_origin(
                    self.record_source_pane(&owner, hint),
                    Some(consent.subscriber_context_id),
                );
            let actor = crate::host::guest_text::escape_untrusted(
                &self.approval_actor_label(&owner),
                false,
            );
            if pane_id == 0 {
                pane_name = actor.clone();
            }
            let ask = consent.ask();
            let summary = format!("{actor} wants to {}", consent.description());
            let options = consent
                .choices()
                .into_iter()
                .map(|(choice, label)| QueueOption {
                    key: choice.decision_key().into(),
                    label: label.into(),
                    recommended: choice
                        == crate::host::event_subscriptions::ConsentChoice::AllowOnce,
                })
                .collect();
            seen_ids.insert(id.clone());
            bars.push(QueueBar {
                id,
                category: QueueCategory::Ask,
                pane_id,
                pane_name,
                context_id,
                context_path,
                summary,
                command_text: ask.lines().join("\n"),
                options,
                created_at_ms: consent.request_id,
                locked: false,
                source: QueueSource::EventConsent {
                    request_id: consent.request_id,
                },
                ask: Some(ask),
            });
        }

        // 2. PermissionMonitor pending requests & open_needs_you items.
        // Display only. Outside the host there are no broker items to show.
        let monitor =
            PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap_or_else(|error| {
                log::error!("attention: no permission monitor in this process: {error}");
                PermissionMonitor::ephemeral()
            });
        for (p_idx, pending) in monitor.host_records().pending().into_iter().enumerate() {
            let req_id = pending.pending_request_id.clone();
            if self.attention_queue.answered_ask_ids.contains(&req_id) || seen_ids.contains(&req_id)
            {
                continue;
            }
            let explicit_ctx = pending
                .context_id
                .filter(|&id| id != 0 && live_context_ids.contains(&id));
            let hint = pending
                .resource_id
                .as_deref()
                .and_then(|s| s.strip_prefix("pane:"))
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| {
                    pending.instance_id.filter(|&pid| {
                        pid != 0
                            && self.find_pane_in_any_window(pid).is_some_and(|(wi, _)| {
                                explicit_ctx.is_none_or(|cid| self.windows[wi].context_id == cid)
                            })
                    })
                });
            let explicit_pane = self.record_source_pane(&pending.owner, hint);
            let (context_id, pane_id, pane_name, context_path) =
                self.resolve_queue_item_origin(explicit_pane, explicit_ctx);
            let created_ms = 500_000 + p_idx as u64;
            // These host requests precede the pane they would open.
            let pane_name = match pending.tool.as_str() {
                crate::broker::secret_folder::USE_FOLDER_TOOL => "Saved secrets".to_string(),
                crate::host::plugin_admission::LOAD_INSTALLED_TOOL => "Installed plugin".to_string(),
                crate::host::plugin_admission::TRUST_FOLDER_TOOL => "Plugin folder".to_string(),
                _ => pane_name,
            };
            let is_cli_operation = pending
                .tool
                .starts_with(crate::broker::gate::CLI_OPERATION_TOOL_PREFIX);
            let is_plugin_admission = matches!(
                pending.tool.as_str(),
                crate::host::plugin_admission::LOAD_INSTALLED_TOOL
                    | crate::host::plugin_admission::TRUST_FOLDER_TOOL
            );
            let is_secret_folder = pending.tool == crate::broker::secret_folder::USE_FOLDER_TOOL;
            let is_secret = crate::broker::command_secret_tool(&pending.tool)
                && (pending.actor_id == crate::broker::principal::EXTERNAL_ID
                    || pending.tool == "secret.exec");
            let is_outside_dashboard_read = pending.tool
                == <crate::broker::permit::ReadDashboard as crate::broker::permit::Operation>::NAME
                && pending.actor_id == crate::broker::principal::EXTERNAL_ID;
            // Who asks and where, host-derived, then the scopes. The person's
            // own asks (a folder's secrets) need no header.
            let actor_type = match &pending.owner {
                crate::broker::principal::RecordOwner::Actor { actor_type, .. } => {
                    Some(*actor_type)
                }
                _ => None,
            };
            let plugin = actor_type == Some(crate::broker::ActorType::Plugin);
            let header = (actor_type != Some(crate::broker::ActorType::User)).then(|| {
                // The load scope already gives the name and full package path.
                if pending.tool == crate::host::plugin_admission::LOAD_INSTALLED_TOOL {
                    return "The plugin name is self-declared.".to_string();
                }
                format!(
                    "{}{} in {}",
                    self.approval_actor_label(&pending.owner),
                    if plugin {
                        " (plugin name is self-declared)"
                    } else {
                        ""
                    },
                    crate::host::guest_text::escape_untrusted(
                        &pending.workspace_root.display().to_string(),
                        false
                    ),
                )
            });
            let cmd_text = header
                .into_iter()
                .chain(pending.ask.lines())
                .collect::<Vec<_>>()
                .join("\n");
            seen_ids.insert(req_id.clone());
            bars.push(QueueBar {
                id: req_id.clone(),
                category: QueueCategory::Ask,
                pane_id,
                pane_name,
                context_id,
                context_path,
                summary: if monitor
                    .host_records()
                    .run(&req_id)
                    .is_some_and(|record| record.run_outcome.as_deref() == Some("retry_required"))
                {
                    format!(
                        "{} stopped waiting. Approve, then retry {}.",
                        self.approval_actor_label(&pending.owner),
                        pending.tool.replace("__", " / ")
                    )
                } else if let Some(send) = self
                    .pending_send_approvals
                    .iter()
                    .find(|send| send.pending_request_id == req_id)
                {
                    let action = if send.submit {
                        "send and submit text"
                    } else {
                        "send text"
                    };
                    format!(
                        "{} wants to {action} to pane {}",
                        self.approval_actor_label(&pending.owner),
                        send.pane_id
                    )
                } else if is_secret {
                    format!(
                        "{} wants: {}",
                        pending.ask.caller().map_or_else(
                            || self.approval_actor_label(&pending.owner),
                            |caller| crate::host::guest_text::escape_untrusted(caller, false)
                        ),
                        pending.ask.summary()
                    )
                } else if is_cli_operation {
                    format!(
                        "{} wants to run a program on this computer",
                        self.approval_actor_label(&pending.owner)
                    )
                } else if pending.tool == crate::host::plugin_admission::TRUST_FOLDER_TOOL {
                    "A plugin folder wants to load in Plexi".to_string()
                } else if is_secret_folder {
                    "A folder wants to use saved secrets".to_string()
                } else if is_plugin_admission {
                    format!(
                        "Plugin {} is not bundled with Plexi and wants to load",
                        crate::host::guest_text::shown(&pending.actor_id)
                    )
                } else {
                    format!(
                        "{} wants to use {}",
                        self.approval_actor_label(&pending.owner),
                        pending.tool.replace("__", " / ")
                    )
                },
                command_text: cmd_text,
                options: {
                    let options = if is_outside_dashboard_read {
                        outside_dashboard_ask_options()
                    } else if pending.tool == "pane.send" {
                        pane_send_ask_options()
                    } else if is_cli_operation {
                        cli_operation_ask_options()
                    } else if is_secret_folder {
                        secret_folder_ask_options()
                    } else if is_plugin_admission {
                        plugin_admission_ask_options()
                    } else {
                        default_ask_options()
                    };
                    options
                        .into_iter()
                        .filter_map(|mut option| {
                            if option.key == "allow_always" {
                                if is_secret {
                                    return None;
                                }
                                if !ApprovalChoice::Always.allowed_for(&pending.owner) {
                                    pending.owner.pane()?;
                                    option.key = "allow_session".to_string();
                                    option.label = if pending.tool == "pane.send" {
                                        "Allow any text to any pane until this pane closes"
                                    } else {
                                        "Allow until this pane closes"
                                    }
                                    .to_string();
                                }
                            }
                            Some(option)
                        })
                        .chain(
                            ApprovalChoice::DenyAlways
                                .allowed_for(&pending.owner)
                                .then(|| QueueOption {
                                    key: "deny_always".to_string(),
                                    label: "Always deny".to_string(),
                                    recommended: false,
                                }),
                        )
                        .collect()
                },
                created_at_ms: created_ms,
                locked: false,
                source: QueueSource::BrokerPending { request_id: req_id },
                ask: Some(pending.ask),
            });
        }

        let open_items = monitor.host_records().open();
        for item in &open_items {
            if item.kind == NeedsYouKind::BlockedRun
                && item.summary == super::claude_question::TOOL
                && open_items.iter().any(|question| {
                    question.is_claude_question()
                        && question.actor == item.actor
                        && question
                            .details
                            .as_ref()
                            .and_then(|d| d.session_id.as_ref())
                            == item.details.as_ref().and_then(|d| d.session_id.as_ref())
                })
            {
                continue;
            }
            if self.attention_queue.answered_ask_ids.contains(&item.id)
                || self.attention_queue.dismissed_ids.contains(&item.id)
                || seen_ids.contains(&item.id)
            {
                continue;
            }
            let explicit_pane = item
                .details
                .as_ref()
                .and_then(|d| d.pane_id)
                .filter(|&id| id != 0)
                .or_else(|| item.actor.pane().map(|owner| owner.number()))
                .or_else(|| {
                    item.resource
                        .strip_prefix("pane:")
                        .and_then(|s| s.parse::<u64>().ok())
                })
                .or_else(|| {
                    item.run_tag
                        .as_deref()
                        .and_then(|s| s.strip_prefix("pane:"))
                        .and_then(|s| s.parse::<u64>().ok())
                });
            let explicit_pane = self.record_source_pane(&item.actor, explicit_pane);
            let explicit_ctx = item
                .details
                .as_ref()
                .and_then(|d| d.context_id)
                .filter(|&id| id != 0);
            let (context_id, mut pane_id, pane_name, context_path) =
                self.resolve_queue_item_origin(explicit_pane, explicit_ctx);
            let category = if item.kind == NeedsYouKind::AgentDone {
                QueueCategory::Done
            } else if item.kind == NeedsYouKind::Integrity {
                // One notice per (kind, resource), however many restarts filed it.
                let key = format!("notice:{}", item.resource);
                if !seen_ids.insert(key) {
                    continue;
                }
                QueueCategory::Notice
            } else {
                QueueCategory::Ask
            };
            let choices = item
                .details
                .as_ref()
                .map(|d| match d.claude_questions.first() {
                    Some(question) => question
                        .options
                        .iter()
                        .map(|opt| crate::host::guest_text::shown(&opt.label))
                        .collect(),
                    None => d.choices.clone(),
                })
                .unwrap_or_default();
            let recommend = item.details.as_ref().and_then(|d| d.recommend.clone());
            let is_question =
                matches!(item.kind, NeedsYouKind::Question | NeedsYouKind::BlockedRun);
            let options = if is_question && !choices.is_empty() {
                choices
                    .into_iter()
                    .enumerate()
                    .map(|(idx, c)| {
                        let recommended = match recommend.as_deref() {
                            Some(r) => c == r,
                            None => c.contains("(Recommended)") || c.contains('★') || idx == 0,
                        };
                        QueueOption {
                            key: format!("choice_{}", idx + 1),
                            label: c,
                            recommended,
                        }
                    })
                    .collect()
            } else if matches!(
                item.kind,
                NeedsYouKind::ApprovalClick
                    | NeedsYouKind::PermissionChange
                    | NeedsYouKind::PolicyChange
                    | NeedsYouKind::PermissionRequest
                    | NeedsYouKind::Keychain
            ) {
                vec![
                    QueueOption {
                        key: "approve".into(),
                        label: "Approve".into(),
                        recommended: false,
                    },
                    QueueOption {
                        key: "deny".into(),
                        label: "Deny".into(),
                        recommended: false,
                    },
                ]
            } else if category == QueueCategory::Notice {
                acknowledge_options()
            } else {
                Vec::new()
            };
            if options.is_empty() && explicit_pane.is_none() {
                pane_id = 0;
            }
            seen_ids.insert(item.id.clone());
            bars.push(QueueBar {
                ask: None,
                id: item.id.clone(),
                category,
                pane_id,
                pane_name,
                context_id,
                context_path,
                summary: item.summary.clone(),
                command_text: if item.resource.is_empty() {
                    item.summary.clone()
                } else {
                    format!("{} — {}", item.resource, item.summary)
                },
                options,
                created_at_ms: (item.created_at.max(0) as u64).saturating_mul(1000),
                locked: false,
                source: QueueSource::NeedsYou {
                    request_id: item.id.clone(),
                    is_question: is_question
                        && item.details.as_ref().is_some_and(|d| {
                            !d.choices.is_empty() || !d.claude_questions.is_empty()
                        }),
                    dismissible: item.is_typed_question(),
                },
            });
        }

        // 3. Former notifications (`self.pending_notifications`) -> fed into Attention Queue (R41).
        for (n_idx, notif) in self.pending_notifications.iter().enumerate() {
            if self.notification_is_snoozed(notif) {
                continue;
            }
            let bar_id = format!("notify-{}", notif.notify_id);
            if self.attention_queue.answered_ask_ids.contains(&bar_id)
                || self.attention_queue.dismissed_ids.contains(&bar_id)
                || seen_ids.contains(&bar_id)
            {
                continue;
            }
            let src_pane = notif.agent_source_pane();
            if src_pane != 0
                && notif.body == super::claude_question::TOOL
                && open_items.iter().any(|item| {
                    item.is_claude_question()
                        && item
                            .actor
                            .pane()
                            .is_some_and(|owner| owner.number() == src_pane)
                })
            {
                continue;
            }
            let explicit_pane = (src_pane != 0).then_some(src_pane);
            let explicit_ctx = (notif.source_context_id != 0).then_some(notif.source_context_id);
            let (context_id, mut pane_id, mut pane_name, context_path) =
                self.resolve_queue_item_origin(explicit_pane, explicit_ctx);
            let is_ask = notif.required
                || !notif.options.is_empty()
                || notif.input_prompt.is_some()
                || !matches!(notif.kind, plexi_protocol::NotifyKind::Message);
            let plugin_receiver = !notif.tombstoned
                && self
                    .windows
                    .iter()
                    .find_map(|win| win.panes.get(&notif.sender_pane_id))
                    .and_then(|pane| pane.as_view())
                    .is_some_and(|app| app.runtime.supports_notify_action());
            let response_receiver = notif.response_file.is_some();
            let uncertain = notif.delivery_unknown;
            let option_indices: Vec<usize> = notif
                .options
                .iter()
                .enumerate()
                .filter_map(|(idx, option)| {
                    let host_receiver = option
                        .host_action
                        .as_deref()
                        .and_then(|action| action.strip_prefix("pane_focus:"))
                        .and_then(|id| id.parse::<u64>().ok())
                        .is_some_and(|id| self.find_pane_in_any_window(id).is_some());
                    (!uncertain && (plugin_receiver || response_receiver || host_receiver))
                        .then_some(idx)
                })
                .collect();
            let options = if !option_indices.is_empty() {
                option_indices
                    .iter()
                    .enumerate()
                    .map(|(idx, source_idx)| {
                        let c = &notif.options[*source_idx];
                        QueueOption {
                            key: if c.value.is_empty() {
                                c.label.clone()
                            } else {
                                c.value.clone()
                            },
                            label: c.label.clone(),
                            recommended: idx == 0,
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            // A row is an ask only while the person has a route to answer it:
            // a live choice, or a pane to open. Anything else can be dismissed.
            let live_pane =
                explicit_pane.is_some_and(|id| self.find_pane_in_any_window(id).is_some());
            if is_ask && options.is_empty() && !live_pane {
                pane_id = 0;
            }
            let (category, options) = if notif.host_integrity {
                pane_name = notif.host_source_label().to_string();
                (QueueCategory::Notice, acknowledge_options())
            } else if is_ask && (!options.is_empty() || live_pane) {
                (QueueCategory::Ask, options)
            } else {
                (QueueCategory::Result, options)
            };
            let summary = if notif.body.is_empty() {
                notif.title.clone()
            } else {
                format!("{}: {}", notif.title, notif.body)
            };
            let summary = if uncertain {
                format!("Outcome unknown — {summary}")
            } else {
                summary
            };
            seen_ids.insert(bar_id.clone());
            bars.push(QueueBar {
                ask: None,
                id: bar_id,
                category,
                pane_id,
                pane_name,
                context_id,
                context_path,
                summary: summary.clone(),
                command_text: summary,
                options,
                created_at_ms: 800_000 + n_idx as u64,
                locked: false,
                source: QueueSource::Notification {
                    notify_id: notif.notify_id.clone(),
                    option_indices,
                },
            });
        }

        // 4. Child result events -> QueueCategory::Result / Failed.
        for (&res_pane_id, ev) in &self.child_result_events {
            if ev.display_content().is_none() {
                continue;
            }
            let bar_id = format!("child-result-{res_pane_id}");
            if self.attention_queue.dismissed_ids.contains(&bar_id) || seen_ids.contains(&bar_id) {
                continue;
            }
            if let Some(parent) = self.live_agent_parent(res_pane_id) {
                routed.push((bar_id, parent));
                continue;
            }
            let (context_id, pane_name, context_path) = self.describe_pane_for_queue(res_pane_id);
            let category = if ev.status.eq_ignore_ascii_case("failed")
                || ev.status.eq_ignore_ascii_case("error")
            {
                QueueCategory::Failed
            } else {
                QueueCategory::Result
            };
            let summary = ev
                .summary
                .clone()
                .unwrap_or_else(|| format!("{} ({})", ev.child_agent, ev.status));
            seen_ids.insert(bar_id.clone());
            bars.push(QueueBar {
                ask: None,
                id: bar_id,
                category,
                pane_id: res_pane_id,
                pane_name: if ev.child_agent.is_empty() {
                    pane_name
                } else {
                    ev.child_agent.clone()
                },
                context_id,
                context_path,
                summary: summary.clone(),
                command_text: summary,
                options: Vec::new(),
                created_at_ms: ev.finished_at_epoch_secs.saturating_mul(1000),
                locked: false,
                source: QueueSource::ChildResult {
                    pane_id: res_pane_id,
                },
            });
        }

        // 5. Live pane agent states not already represented above.
        let mut agent_entries: Vec<(u64, u64, String, plexi_protocol::PaneAgentState)> = Vec::new();
        for win in &self.windows {
            for (&pid, pane) in win.panes.iter() {
                if let Some(ag) = pane.agent().cloned() {
                    let pname = pane
                        .as_terminal()
                        .and_then(|t| t.name.as_deref())
                        .or_else(|| pane.as_view().map(|a| a.name.as_str()))
                        .map(str::to_string)
                        .unwrap_or_else(|| ag.agent.clone());
                    agent_entries.push((win.context_id, pid, pname, ag));
                }
            }
        }
        for (ctx_id, pid, pname, ag) in agent_entries {
            if !self.attention_queue.dismissed_ids.is_empty()
                && !matches!(
                    ag.state,
                    plexi_protocol::AgentState::Failed
                        | plexi_protocol::AgentState::Blocked
                        | plexi_protocol::AgentState::ExitedUnreported
                )
            {
                self.attention_queue
                    .dismissed_ids
                    .remove(&format!("agent-failed-{pid}"));
            }
            let (cat, prefix) = match ag.state {
                plexi_protocol::AgentState::NeedsYou => {
                    if bars
                        .iter()
                        .any(|b| b.category == QueueCategory::Ask && b.pane_id == pid)
                    {
                        continue;
                    }
                    (QueueCategory::Ask, "agent-ask")
                }
                plexi_protocol::AgentState::Failed
                | plexi_protocol::AgentState::Blocked
                | plexi_protocol::AgentState::ExitedUnreported => {
                    if bars.iter().any(|b| {
                        b.pane_id == pid
                            && (b.category == QueueCategory::Failed
                                || (ag.state == plexi_protocol::AgentState::Blocked
                                    && b.category == QueueCategory::Ask))
                    }) {
                        continue;
                    }
                    (QueueCategory::Failed, "agent-failed")
                }
                plexi_protocol::AgentState::Completed => {
                    if bars.iter().any(|b| b.pane_id == pid)
                        || !self.has_completion_content(pid, ag.detail.as_deref())
                    {
                        continue;
                    }
                    (QueueCategory::Done, "agent-done")
                }
                _ => continue,
            };
            let bar_id = format!("{prefix}-{pid}");
            // A permission prompt needs the person; a child's state is its parent's.
            if cat != QueueCategory::Ask {
                if let Some(parent) = self.live_agent_parent(pid) {
                    routed.push((bar_id, parent));
                    continue;
                }
            }
            if self.attention_queue.answered_ask_ids.contains(&bar_id)
                || self.attention_queue.dismissed_ids.contains(&bar_id)
                || seen_ids.contains(&bar_id)
            {
                continue;
            }
            let context_path = self.context_breadcrumb_string(ctx_id);
            let summary = ag
                .detail
                .clone()
                .unwrap_or_else(|| format!("{} {}", ag.agent, cat.label()));
            seen_ids.insert(bar_id.clone());
            bars.push(QueueBar {
                ask: None,
                id: bar_id,
                category: cat,
                pane_id: pid,
                pane_name: pname,
                context_id: ctx_id,
                context_path,
                summary: summary.clone(),
                command_text: summary,
                options: Vec::new(),
                created_at_ms: 2_000_000 + pid,
                locked: false,
                source: QueueSource::AgentState { pane_id: pid },
            });
        }

        let mut routed_ids = HashSet::new();
        for (id, parent) in routed {
            if !self.attention_queue.routed_to_parent.contains(&id) {
                log::info!("attention: {id} routed to parent_pane={parent}, not the queue");
            }
            routed_ids.insert(id);
        }
        self.attention_queue.routed_to_parent = routed_ids;

        // A row from inside an agent tree names the tree it comes from.
        for bar in &mut bars {
            if bar.pane_id != 0 {
                bar.pane_name = self.queue_tree_label(bar.pane_id, &bar.pane_name);
            }
        }

        // Sort by (category, created_at_ms) — oldest first within each category (R37).
        bars.sort_by(|a, b| {
            a.category
                .cmp(&b.category)
                .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
        });

        // Apply the Focus-Lock Rule (R38):
        // When the focused pane has an unresolved ask, that ask is item 0 with a lock mark
        // and stays item 0 under any arrivals until answered or focus leaves the pane.
        let focused_pane = self.active_focused_pane_id();
        if let Some((locked_pane, ref locked_id)) = self.attention_queue.locked_ask {
            let still_valid = Some(locked_pane) == focused_pane
                && bars.iter().any(|b| {
                    b.category == QueueCategory::Ask
                        && b.pane_id == locked_pane
                        && &b.id == locked_id
                });
            if !still_valid {
                self.attention_queue.locked_ask = None;
            }
        }
        if self.attention_queue.locked_ask.is_none() {
            if let Some(fp) = focused_pane {
                if let Some(first_for_fp) = bars
                    .iter()
                    .find(|b| b.category == QueueCategory::Ask && b.pane_id == fp)
                {
                    self.attention_queue.locked_ask = Some((fp, first_for_fp.id.clone()));
                }
            }
        }
        if let Some((locked_pane, ref locked_id)) = self.attention_queue.locked_ask {
            if let Some(pos) = bars.iter().position(|b| {
                b.category == QueueCategory::Ask && b.pane_id == locked_pane && &b.id == locked_id
            }) {
                let mut locked_bar = bars.remove(pos);
                locked_bar.locked = true;
                bars.insert(0, locked_bar);
            }
        }

        self.attention_queue.items = bars;

        self.clear_seen_notices();

        // Check if an open Decision Overlay's target pane died or ask resolved externally.
        if let Some(ref overlay) = self.attention_queue.decision_overlay {
            let is_notice = self
                .attention_queue
                .items
                .iter()
                .any(|b| b.id == overlay.ask_id && b.category == QueueCategory::Notice);
            let independent_notification_route =
                matches!(overlay.source, QueueSource::Notification { .. })
                    && self
                        .attention_queue
                        .items
                        .iter()
                        .any(|bar| bar.id == overlay.ask_id && !bar.options.is_empty());
            let unbound_host_decision = overlay.pane_id == 0
                && matches!(
                    overlay.source,
                    QueueSource::BrokerPending { .. }
                        | QueueSource::EventConsent { .. }
                        | QueueSource::NeedsYou { .. }
                )
                && self
                    .attention_queue
                    .items
                    .iter()
                    .any(|bar| bar.id == overlay.ask_id && !bar.options.is_empty());
            let uncertain_notification = match &overlay.source {
                QueueSource::Notification { notify_id, .. } => self
                    .pending_notifications
                    .iter()
                    .any(|n| &n.notify_id == notify_id && n.delivery_unknown),
                _ => false,
            };
            let pane_alive = is_notice
                || independent_notification_route
                || unbound_host_decision
                || uncertain_notification
                || self.find_pane_in_any_window(overlay.pane_id).is_some();
            let withdrawn = (overlay.grouped.is_some()
                || matches!(
                    overlay.source,
                    QueueSource::EventConsent { .. } | QueueSource::BrokerPending { .. }
                ))
                && !self
                    .attention_queue
                    .items
                    .iter()
                    .any(|bar| bar.id == overlay.ask_id);
            if withdrawn {
                self.attention_queue.decision_overlay = None;
                self.sync_attention_queue_layer();
            } else if !pane_alive {
                log::info!(
                    "decision_overlay: closing because target pane {} died",
                    overlay.pane_id
                );
                self.attention_queue.decision_overlay = None;
                self.sync_attention_queue_layer();
                self.attention_queue.transient_hint =
                    Some(("No longer needed (pane closed)".to_string(), Instant::now()));
            }
        }
    }
}
