use std::time::{Duration, Instant};

use crate::app::view_trait::{ViewCommand, ViewRenderContext};
use crate::broker::consent::{consent_request_key, ConsentDecision, ConsentGuard, ConsentInput};
use crate::broker::gate::{ApprovalChoice, ASSISTANT_CROSS_CONTEXT_TOOL};
use crate::broker::principal::Principal;
use crate::ui::button::ButtonKind;
use crate::ui::dialog::{ActionModal, DialogAction, DialogField, DialogShortcut};
use crate::ui::focus::SurfaceKey;
use crate::ui::text_field::OpenSession;
use crate::ui::{style, typography};

use super::commands::ParsedCommand;
use super::model::{FinishedToolCall, TurnRole};
use super::pi_events::{DialogAnswer, Event, Question, SessionReply, TurnResult};
use super::pi_runtime::{PiProcess, SessionRequest};
use super::AssistantView;
use crate::config::AssistantToolMode;

pub(super) struct Dialog {
    id: String,
    title: String,
    kind: DialogKind,
    answer: String,
    guard: ConsentGuard,
    shown: bool,
    session: OpenSession,
}

impl Dialog {
    pub(super) fn is_approval(&self) -> bool {
        matches!(self.kind, DialogKind::Approval(_))
    }
}

enum DialogKind {
    Approval(String),
    Question(Question),
}

pub(super) enum PendingSessionCommand {
    New(String),
    Resume(String),
    Name { id: String, name: String },
    Compact,
}

impl AssistantView {
    pub(super) fn start_pi_turn(&mut self, turn_id: &str, prompt: String) {
        self.pending_commands.push(ViewCommand::AssistantTurnStarted {
            pane_id: None,
            turn_id: turn_id.to_string(),
        });
        let result = self.send_pi_prompt(turn_id, prompt);
        if let Err(error) = result {
            self.finish_pi_turn(TurnResult::Failed(error));
        }
    }

    fn send_pi_prompt(&mut self, turn_id: &str, prompt: String) -> Result<(), String> {
        if self.pi_session_command_pending() {
            return Err("Wait for the Pi session command to finish before sending.".into());
        }
        self.pi_process()?.send_prompt(turn_id, prompt)
    }

    fn pi_process(&mut self) -> Result<&PiProcess, String> {
        if !super::safe_conversation_id(&self.model.conversation_id) {
            return Err("Invalid Assistant conversation ID".into());
        }
        let pi = self.pi.as_ref().expect("Pi Assistant");
        let pane = pi.pane.ok_or("The Assistant has no pane identity")?;
        if pi.process.is_none() {
            let target = self.session_pi_target()?;
            log::info!(
                "assistant_pi: starting on {}/{} thinking={}",
                target.provider,
                target.model,
                target.thinking
            );
            let pi = self.pi.as_mut().expect("Pi Assistant");
            pi.process = Some(PiProcess::start(
                &self.profile_dir,
                pi.scope.clone(),
                pane,
                &self.model.conversation_id,
                self.monitor.clone(),
                pi.wake.clone(),
                &target,
            )?);
        }
        Ok(self
            .pi
            .as_ref()
            .and_then(|pi| pi.process.as_ref())
            .expect("Pi started"))
    }

    pub(super) fn pi_session_command_pending(&self) -> bool {
        self.pi.as_ref().is_some_and(|pi| pi.pending.is_some())
    }

    pub(super) fn run_pi_session_command(&mut self, command: ParsedCommand) {
        if let Err(error) = self.send_pi_session_command(command) {
            let effects = self.model.push_error(error);
            self.execute_effects(effects);
        }
    }

    fn send_pi_session_command(&mut self, command: ParsedCommand) -> Result<(), String> {
        if self.model.streaming.in_flight || self.pi_session_command_pending() {
            return Err(
                "Wait for the current Pi operation to finish before changing the session.".into(),
            );
        }
        let pending = match command.name.as_str() {
            "new" | "clear" => {
                self.pi_process()?.session_command(SessionRequest::New)?;
                PendingSessionCommand::New(if command.name == "new" {
                    command.args
                } else {
                    String::new()
                })
            }
            "resume" => {
                let id = self.resolve_conversation(&command.args)?;
                let path = self
                    .pi
                    .as_ref()
                    .expect("Pi Assistant")
                    .saved_sessions(&self.profile_dir)?
                    .remove(&id)
                    .ok_or("The Pi session is no longer available.")?;
                self.pi_process()?
                    .session_command(SessionRequest::Switch(&path))?;
                PendingSessionCommand::Resume(id)
            }
            "compact" => {
                self.pi_process()?
                    .session_command(SessionRequest::Compact(&command.args))?;
                self.model.begin_compaction();
                PendingSessionCommand::Compact
            }
            _ => {
                return Err(format!(
                    "/{} is unavailable in the Pi Assistant.",
                    command.name
                ))
            }
        };
        self.pi.as_mut().expect("Pi Assistant").pending = Some(pending);
        Ok(())
    }

    fn apply_pi_session_reply(&mut self, reply: Result<SessionReply, String>) {
        use PendingSessionCommand::{Compact, Name, New, Resume};

        let pi = self.pi.as_mut().expect("Pi Assistant");
        let Some(pending) = pi.pending.take() else {
            return;
        };
        let compaction = matches!(pending, Compact);
        let result = match (pending, reply) {
            (_, Err(error)) => Err(error),
            (command @ (New(_) | Resume(_)), Ok(SessionReply::Switched)) => {
                self.continue_pi_switch(command, SessionRequest::State)
            }
            (New(name), Ok(SessionReply::State { id, .. })) if id != self.model.conversation_id => {
                if name.is_empty() {
                    self.complete_pi_switch(id, None, Vec::new());
                    Ok(())
                } else {
                    self.continue_pi_switch(
                        Name {
                            id,
                            name: name.clone(),
                        },
                        SessionRequest::Name(&name),
                    )
                }
            }
            (Name { id, name }, Ok(SessionReply::Named)) => {
                self.complete_pi_switch(id, Some(name), Vec::new());
                Ok(())
            }
            (Resume(expected), Ok(SessionReply::State { id, name })) if expected == id => {
                let turns = self.store.load_turns(&id);
                let name = self
                    .store
                    .load_history(&id)
                    .map(|history| history.name.or(name));
                name.map(|name| self.complete_pi_switch(id, name, turns))
            }
            (Compact, Ok(SessionReply::Compacted)) => {
                let effects = self
                    .model
                    .push_local_note("Pi compacted the conversation context.");
                self.execute_effects(effects);
                Ok(())
            }
            _ => Err("Pi did not confirm the requested session operation.".into()),
        };
        if compaction {
            self.model.clear_compaction();
        }
        if let Err(error) = result {
            if !compaction {
                // A partial switch may have changed Pi's session. The next
                // send must reopen the session that Plexi still displays.
                self.pi.as_mut().expect("Pi Assistant").process = None;
            }
            log::warn!("assistant_pi: session command failed: {error}");
            let effects = self.model.push_error(error);
            self.execute_effects(effects);
        }
    }

    fn continue_pi_switch(
        &mut self,
        pending: PendingSessionCommand,
        request: SessionRequest<'_>,
    ) -> Result<(), String> {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        pi.process
            .as_ref()
            .ok_or("Pi exited during the session switch.")?
            .session_command(request)?;
        pi.pending = Some(pending);
        Ok(())
    }

    fn complete_pi_switch(
        &mut self,
        id: String,
        name: Option<String>,
        turns: Vec<super::model::Turn>,
    ) {
        // Session commands only start when idle and hold submissions until
        // they resolve, so this never produces a turn-cancellation effect.
        let draft = std::mem::take(&mut self.model.composer);
        let effects = self.model.switch_conversation(id, turns);
        self.model.composer = draft;
        self.model.session_name = name;
        self.execute_effects(effects);
        self.session_write();
        log::info!(
            "assistant_pi: switched to session {}",
            self.model.conversation_id
        );
    }

    pub(super) fn abort_pi(&mut self) {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        pi.dialogs.clear();
        if let Some(Err(error)) = pi.process.as_ref().map(PiProcess::abort) {
            pi.process = None;
            self.finish_pi_turn(TurnResult::Failed(error));
        }
    }

    pub(super) fn pump_pi(&mut self) -> bool {
        // Cap one frame's work if the producer is streaming quickly.
        let mut changed = false;
        for _ in 0..256 {
            let event = self
                .pi
                .as_ref()
                .and_then(|pi| pi.process.as_ref())
                .and_then(|process| process.events.try_recv().ok());
            let Some(event) = event else { break };
            self.apply_pi_event(event);
            changed = true;
        }
        self.sync_pi_needs_you();
        if !self.pi_session_command_pending()
            && !self.model.streaming.in_flight
            && self.model.queued_user_turns > 0
        {
            let count = std::mem::take(&mut self.model.queued_user_turns);
            let mut messages: Vec<_> = self
                .model
                .turns
                .iter()
                .rev()
                .filter(|row| row.role == TurnRole::User)
                .take(count)
                .map(|row| row.text.as_str())
                .collect();
            messages.reverse();
            let prompt = messages.join("\n\n");
            let turn_id = self.claim_followup_turn_id();
            self.model.active_turn_id = Some(turn_id.clone());
            self.model.streaming.in_flight = true;
            self.start_pi_turn(&turn_id, prompt);
            changed = true;
        }
        changed
    }

    /// Mirror the waiting Pi approval into Needs you, as a terminal agent's
    /// permission prompt is. The row grants nothing: only the click in this
    /// pane answers Pi.
    pub(super) fn sync_pi_needs_you(&mut self) {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        let waiting = pi
            .dialogs
            .iter()
            .find(|dialog| matches!(dialog.kind, DialogKind::Approval(_)))
            .map(|dialog| dialog.title.clone());
        if pi.filed_approval.as_ref().map(|(_, summary)| summary) == waiting.as_ref() {
            return;
        }
        if let Some((owner, _)) = pi.filed_approval.take() {
            let withdrawn = self.monitor.withdraw_agent_needs_you(
                &owner,
                crate::broker::gate::AgentQuestionEnd::StateReport,
                &[],
            );
            log::info!(
                "assistant_pi: approval left Needs you pane={:?} withdrawn={withdrawn:?}",
                pi.pane
            );
        }
        let (Some(summary), Some(pane), Some(process)) = (waiting, pi.pane, &pi.process) else {
            return;
        };
        let owner = process.binding().2.principal();
        // Failure is logged by the filer; remembering it stops a retry every frame.
        let _ = crate::app::attention_queue::file_pane_needs_you(
            &self.monitor,
            owner.clone(),
            pane,
            crate::broker::gate::NeedsYouKind::Question,
            summary.clone(),
            None,
            false,
        );
        pi.filed_approval = Some((owner, summary));
    }

    pub(super) fn apply_pi_event(&mut self, event: Event) {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        match event {
            Event::TurnStarted => {}
            Event::TextDelta(text) => self.model.streaming.partial_answer.push_str(&text),
            Event::ToolStarted { id, name, input } => {
                self.model
                    .tool_call_started(&name, &super::summarize_input(&input));
                pi.tools.insert(id, (name, input));
            }
            Event::ToolFinished { id, error, output } => {
                if let Some((tool, input)) = pi.tools.remove(&id) {
                    let effects = self.model.tool_call_finished(FinishedToolCall {
                        completed_before_turn_cancel: false,
                        tool,
                        error: error.then(|| "Pi reported a tool error".into()),
                        detail: None,
                        // Pi sends `{}` for a call without arguments; nothing to show.
                        input_summary: (input != "{}").then(|| super::tool_input_detail(&input)),
                        output_preview: (!output.trim().is_empty()).then(|| {
                            crate::platform::text::head_tail(
                                output.trim_end(),
                                super::TOOL_OUTPUT_PREVIEW_BUDGET,
                                crate::platform::text::Style::Block,
                            )
                        }),
                    });
                    self.execute_effects(effects);
                }
            }
            Event::ApprovalNeeded { id, title, message } if pi.waives(&message) => {
                log::info!(
                    "assistant_pi: tool call allowed without a prompt pane={:?} mode={:?} title={title:?}",
                    pi.pane,
                    pi.tool_mode()
                );
                self.send_pi_answer(&id, DialogAnswer::Confirm(true));
            }
            Event::ApprovalNeeded { id, title, message } => {
                self.enqueue_pi_dialog(id, title, DialogKind::Approval(message));
            }
            Event::Question { id, title, prompt } => {
                self.enqueue_pi_dialog(id, title, DialogKind::Question(prompt));
            }
            Event::Session(reply) => self.apply_pi_session_reply(reply),
            Event::TurnResult(result) => self.finish_pi_turn(result),
            Event::Error(error) if pi.pending.is_some() => {
                pi.process = None;
                self.apply_pi_session_reply(Err(error));
            }
            Event::Error(error) => self.finish_pi_turn(TurnResult::Failed(error)),
            Event::Exited => {
                pi.process = None;
                self.apply_pi_session_reply(Err("Pi exited during the session command.".into()));
                self.finish_pi_turn(TurnResult::Failed(
                    "Pi RPC exited before the turn settled".into(),
                ));
            }
        }
    }

    fn finish_pi_turn(&mut self, result: TurnResult) {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        pi.dialogs.clear();
        pi.tools.clear();
        let Some(turn_id) = self.model.active_turn_id.clone() else {
            return;
        };
        let mut text = self.model.streaming.committed_answer.clone();
        text.push_str(&self.model.streaming.partial_answer);
        let (status, outcome) = match result {
            TurnResult::Completed => ("completed", Ok(text)),
            TurnResult::Aborted => ("aborted", Err("Pi turn interrupted".into())),
            TurnResult::Failed(reason) => ("failed", Err(reason)),
        };
        let body = match &outcome {
            Ok(text) => serde_json::json!({"status": status, "text": text}),
            Err(reason) => serde_json::json!({"status": status, "error": reason}),
        };
        self.pending_commands
            .push(ViewCommand::AssistantTurnResult {
                pane_id: None,
                turn_id: turn_id.clone(),
                body,
            });
        let conversation = self.model.conversation_id.clone();
        self.deliver_external_turn(&turn_id, Some(&conversation), &outcome);
        let effects = self.model.finish_turn(&conversation, outcome);
        self.execute_effects(effects);
        log::info!(
            "assistant_pi: turn finished pane={:?} turn_id={turn_id} status={status}",
            self.pi.as_ref().and_then(|pi| pi.pane)
        );
    }

    fn enqueue_pi_dialog(&mut self, id: String, title: String, kind: DialogKind) {
        let answer = match &kind {
            DialogKind::Question(Question::Editor(prefill)) => prefill.clone(),
            _ => String::new(),
        };
        let pi = self.pi.as_mut().expect("Pi Assistant");
        let approval = matches!(&kind, DialogKind::Approval(_));
        pi.dialogs.push_back(Dialog {
            id,
            title,
            kind,
            answer,
            guard: Default::default(),
            shown: false,
            session: OpenSession::new(),
        });
        if let Some(turn_id) = self.model.active_turn_id.clone().filter(|_| approval) {
            self.release_external_waiters_for_turn(&turn_id);
        }
    }

    pub(super) fn answer_pi_dialog(&mut self, answer: DialogAnswer) {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        let Some(dialog) = pi.dialogs.pop_front() else {
            return;
        };
        self.send_pi_answer(&dialog.id, answer);
    }

    fn send_pi_answer(&mut self, id: &str, answer: DialogAnswer) {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        if let Some(process) = &pi.process {
            match process.answer(id, answer) {
                Ok(()) => log::info!("assistant_pi: dialog answered pane={:?} id={id}", pi.pane),
                Err(error) => {
                    pi.process = None;
                    self.finish_pi_turn(TurnResult::Failed(error));
                }
            }
        }
    }

    /// Record the tool mode a person chose for this context. Shown at once;
    /// the host keeps it per context and shows it back.
    pub(super) fn choose_tool_mode(&mut self, mode: AssistantToolMode) {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        let from = pi.tool_mode();
        pi.requested_mode = Some(mode);
        self.pending_commands
            .push(ViewCommand::SetAssistantToolMode {
                pane_id: None,
                mode,
            });
        let context = pi.scope.context_id;
        log::info!("assistant_pi: mode chosen context={context} from={from:?} to={mode:?}");
        if mode == AssistantToolMode::TrustContext && from != mode {
            log::info!("assistant_pi: trust granted context={context}");
        } else if mode == AssistantToolMode::Ask && from != mode {
            log::info!("assistant_pi: trust revoked context={context} from={from:?}");
        }
    }

    /// The first open in a context offers Trust this context once. Returns
    /// whether the offer is up.
    pub(super) fn draw_trust_offer(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &ViewRenderContext<'_>,
    ) -> bool {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        if !pi.trust_offer_due() {
            return false;
        }
        let context = pi.scope.context_id;
        if !pi.trust_offer_shown {
            pi.trust_offer_shown = true;
            log::info!("assistant_pi: trust offered context={context}");
        }
        let id = format!("pi-trust-offer-{context}");
        let key = consent_request_key(&id);
        let now = Instant::now();
        let guard = &mut pi.trust_offer_guard;
        guard.present(key, ui.ctx().cumulative_pass_nr(), now);
        let input = guard.input(now, ctx.synthetic_input);
        if !input.armed {
            ui.ctx().request_repaint_after(guard.remaining(now));
        }
        let body = format!(
            "Pi's tools, file edits and shell commands in {} will run without asking. \
             A file tool aimed outside this folder still asks.\n\n\
             Shell commands are not sandboxed: trust decides what Pi works on, not what a \
             command can reach. Secrets, other contexts and sensitive plugin permissions still ask.\n\n\
             Change this any time from Tool calls below the message box.",
            pi.scope.workspace_root.display()
        );
        let actions = [
            DialogAction::new("keep", "Keep asking", ButtonKind::Secondary).refuses(),
            DialogAction::new("trust", "Trust this context", ButtonKind::Primary),
        ];
        let response = ActionModal::new(&id, "Trust this context?", &actions)
            .width(style::MODAL_WIDTH_SM)
            .focus_surface(SurfaceKey::Pane(ctx.pane_id))
            .consent_input(input)
            .show(ui.ctx(), ctx.colors, |ui| {
                typography::modal_body(ui, &body, ctx.colors);
            });
        let choice = match response.selected {
            Some("trust") => guard
                .witness(ConsentDecision {
                    displayed: key,
                    target: &id,
                    choice: "trust",
                    refuses: false,
                    now,
                    synthetic: ctx.synthetic_input,
                })
                .ok()
                .map(|_| AssistantToolMode::TrustContext),
            Some(_) => Some(AssistantToolMode::Ask),
            None => response.dismissed.then_some(AssistantToolMode::Ask),
        };
        if let Some(mode) = choice {
            self.choose_tool_mode(mode);
        }
        true
    }

    pub(super) fn draw_context_consent(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &ViewRenderContext<'_>,
    ) -> bool {
        let Some(pi) = self.pi.as_mut() else {
            return false;
        };
        let Some(process) = &pi.process else {
            return false;
        };
        let (_, _, authority) = process.binding();
        let workspace = authority.scope().workspace_root;
        let principal = Principal::Pane(authority.principal());
        let Some(pending) = self
            .monitor
            .records_for(&principal)
            .pending_in_workspace(&workspace)
            .into_iter()
            .find(|pending| pending.tool == ASSISTANT_CROSS_CONTEXT_TOOL)
        else {
            return false;
        };

        let id = &pending.pending_request_id;
        let key = consent_request_key(id);
        let now = Instant::now();
        let guard = &mut pi.context_consent_guard;
        guard.present(key, ui.ctx().cumulative_pass_nr(), now);
        let input = guard.input(now, ctx.synthetic_input);
        if !input.armed {
            ui.ctx().request_repaint_after(guard.remaining(now));
        }
        let actions = [
            DialogAction::new("deny", "Deny", ButtonKind::Secondary).refuses(),
            DialogAction::new("once", "Allow once", ButtonKind::Secondary),
            DialogAction::new("pane", "Allow until this pane closes", ButtonKind::Primary),
        ];
        let response = ActionModal::new(id, "Allow access to another context?", &actions)
            .width(style::MODAL_WIDTH_SM)
            .focus_surface(SurfaceKey::Pane(ctx.pane_id))
            .consent_input(input)
            .show(ui.ctx(), ctx.colors, |ui| {
                typography::modal_body(ui, &pending.ask.lines().join("\n"), ctx.colors);
            });
        let choice = match response.selected {
            Some("once") => Some(ApprovalChoice::Once),
            Some("pane") => Some(ApprovalChoice::Session),
            Some("deny") => Some(ApprovalChoice::Deny),
            _ => response.dismissed.then_some(ApprovalChoice::Deny),
        };
        if let Some(choice) = choice {
            let result = guard
                .witness(ConsentDecision {
                    displayed: key,
                    target: id,
                    choice: &format!("{choice:?}"),
                    refuses: choice == ApprovalChoice::Deny,
                    now,
                    synthetic: ctx.synthetic_input,
                })
                .map_err(|error| error.to_string())
                .and_then(|evidence| self.monitor.decide_pending(&evidence, id, choice));
            if let Err(error) = result {
                log::warn!("assistant_socket: could not decide {id}: {error}");
                let effects = self.model.push_error(error);
                self.execute_effects(effects);
            }
        }
        true
    }

    pub(super) fn draw_pi_prompt(&mut self, ui: &mut egui::Ui, ctx: &ViewRenderContext<'_>) {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        let Some(dialog) = pi.dialogs.front_mut() else {
            return;
        };
        let now = Instant::now();
        let key = consent_request_key(&dialog.id);
        if !dialog.shown {
            dialog.shown = true;
            log::info!(
                "assistant_pi: dialog shown pane={:?} id={}",
                pi.pane,
                dialog.id
            );
        }
        dialog
            .guard
            .present(key, ui.ctx().cumulative_pass_nr(), now);
        let colors = ctx.colors;
        let surface = SurfaceKey::Pane(ctx.pane_id);
        let modal_id = format!("pi-prompt-{}-{}", ctx.pane_id, dialog.id);
        let options = match &dialog.kind {
            DialogKind::Question(Question::Select(options)) => options.as_slice(),
            _ => &[],
        };
        let ids: Vec<_> = (0..options.len()).map(|index| index.to_string()).collect();
        let cancel = DialogAction::new("cancel", "Cancel", ButtonKind::Secondary).refuses();
        let actions = match &dialog.kind {
            // Stint 2038's keys: Enter allows, X denies, Esc leaves the ask pending.
            DialogKind::Approval(_) => vec![
                DialogAction::new("deny", "Deny", ButtonKind::Secondary)
                    .refuses()
                    .shortcut(DialogShortcut::new(
                        &["X"],
                        egui::Modifiers::NONE,
                        egui::Key::X,
                    )),
                DialogAction::new("allow_once", "Allow once", ButtonKind::Primary).shortcut(
                    DialogShortcut::new(&["Enter"], egui::Modifiers::NONE, egui::Key::Enter),
                ),
            ],
            DialogKind::Question(Question::Select(_)) => ids
                .iter()
                .zip(options)
                .map(|(id, label)| DialogAction::new(id, label, ButtonKind::Secondary))
                .chain(std::iter::once(cancel))
                .collect(),
            DialogKind::Question(_) => vec![
                cancel,
                DialogAction::new("send", "Send answer", ButtonKind::Primary),
            ],
        };
        let input = if matches!(dialog.kind, DialogKind::Approval(_)) {
            dialog.guard.input(now, ctx.synthetic_input)
        } else {
            ConsentInput {
                armed: true,
                synthetic: ctx.synthetic_input,
            }
        };
        let modal = ActionModal::new(&modal_id, &dialog.title, &actions)
            .width(style::MODAL_WIDTH_SM)
            .focus_surface(surface)
            .consent_input(input);
        let field_id = egui::Id::new((&modal_id, "answer"));
        let response = match &dialog.kind {
            DialogKind::Approval(message) => modal.show(ui.ctx(), colors, |ui| {
                typography::modal_body(ui, message, colors);
            }),
            DialogKind::Question(Question::Select(_)) => modal.show(ui.ctx(), colors, |_| {}),
            DialogKind::Question(Question::Input(placeholder)) => {
                modal.default_action("send").show_field(
                    ui.ctx(),
                    colors,
                    DialogField::singleline(
                        field_id,
                        placeholder,
                        surface,
                        dialog.session,
                        &mut dialog.answer,
                    ),
                )
            }
            DialogKind::Question(Question::Editor(_)) => modal.show_field(
                ui.ctx(),
                colors,
                DialogField::multiline(
                    field_id,
                    "",
                    surface,
                    dialog.session,
                    6,
                    &mut dialog.answer,
                ),
            ),
        };
        let answer = match response.selected {
            Some("deny") => Some(DialogAnswer::Confirm(false)),
            Some("allow_once") => dialog
                .guard
                .witness(ConsentDecision {
                    displayed: key,
                    target: &dialog.id,
                    choice: "allow_once",
                    refuses: false,
                    now,
                    synthetic: ctx.synthetic_input,
                })
                .ok()
                .map(|_| DialogAnswer::Confirm(true)),
            Some("send") => Some(DialogAnswer::Value(dialog.answer.clone())),
            Some("cancel") => Some(DialogAnswer::Cancel),
            Some(id) => id
                .parse::<usize>()
                .ok()
                .and_then(|index| options.get(index))
                .map(|value| DialogAnswer::Value(value.clone())),
            None => response.dismissed.then_some(DialogAnswer::Cancel),
        };
        if let Some(answer) = answer {
            self.answer_pi_dialog(answer);
        }
        ui.ctx().request_repaint_after(Duration::from_millis(50));
    }
}

#[cfg(test)]
impl AssistantView {
    pub(crate) fn seed_pi_approval(&mut self) {
        self.model.turns.push(super::model::Turn::now(
            TurnRole::User,
            "Write a quick outline to notes.md.",
        ));
        self.model.streaming.in_flight = true;
        self.apply_pi_event(Event::TextDelta(
            "I’ll put the outline in a new file.".into(),
        ));
        self.apply_pi_event(Event::ToolStarted {
            id: "fixture-tool".into(),
            name: "write".into(),
            input: r#"{"path":"notes.md"}"#.into(),
        });
        self.apply_pi_event(Event::ApprovalNeeded {
            id: "fixture-approval".into(),
            title: "Allow write?".into(),
            message: "{\n  \"path\": \"notes.md\",\n  \"content\": \"# Outline\"\n}".into(),
        });
    }

    /// Replays the recorded Pi `read` calls (one success, one failure) into
    /// the transcript.
    pub(crate) fn seed_pi_tool_traces(&mut self) {
        self.model
            .turns
            .push(super::model::Turn::now(TurnRole::User, "Read notes.txt."));
        self.model.streaming.in_flight = true;
        let mut translator = super::pi_events::Translator::default();
        for line in include_str!("../../tests/fixtures/pi-rpc-tool-trace.jsonl").lines() {
            if let Some(event) = translator.translate(line).unwrap() {
                self.apply_pi_event(event);
            }
        }
    }
}
