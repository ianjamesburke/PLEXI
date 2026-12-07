use std::time::{Duration, Instant};

use crate::app::view_trait::{ViewCommand, ViewRenderContext};
use crate::broker::consent::{consent_request_key, ConsentDecision, ConsentGuard};
use crate::ui::button::{ButtonKind, KitButton};
use crate::ui::{overlay::ModalShell, style, typography};

use super::model::{FinishedToolCall, TurnRole};
use super::pi_events::{DialogAnswer, Event, Question, TurnResult};
use super::pi_runtime::PiProcess;
use super::AssistantView;

pub(super) struct Dialog {
    id: String,
    title: String,
    kind: DialogKind,
    answer: String,
    guard: ConsentGuard,
    shown: bool,
}

enum DialogKind {
    Approval(String),
    Question(Question),
}

impl AssistantView {
    pub(super) fn start_pi_turn(&mut self, turn_id: &str, prompt: String) {
        let result = self.send_pi_prompt(turn_id, prompt);
        if let Err(error) = result {
            self.finish_pi_turn(TurnResult::Failed(error));
        }
    }

    fn send_pi_prompt(&mut self, turn_id: &str, prompt: String) -> Result<(), String> {
        if !super::safe_conversation_id(&self.model.conversation_id) {
            return Err("Invalid Assistant conversation ID".into());
        }
        let pi = self.pi.as_mut().expect("Pi Assistant");
        let pane = pi.pane.ok_or("The Assistant has no pane identity")?;
        if pi.process.is_none() {
            pi.process = Some(PiProcess::start(
                &self.profile_dir,
                pi.scope.clone(),
                pane,
                &self.model.conversation_id,
                self.monitor.clone(),
                pi.wake.clone(),
            )?);
        }
        pi.process
            .as_ref()
            .expect("Pi started")
            .send_prompt(turn_id, prompt)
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
        if !self.model.streaming.in_flight && self.model.queued_user_turns > 0 {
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

    pub(super) fn apply_pi_event(&mut self, event: Event) {
        let pi = self.pi.as_mut().expect("Pi Assistant");
        match event {
            Event::TurnStarted => {}
            Event::TextDelta(text) => self.model.streaming.partial_answer.push_str(&text),
            Event::ToolStarted { id, name } => {
                self.model.tool_call_started(&name, "");
                pi.tools.insert(id, name);
            }
            Event::ToolFinished { id, error } => {
                if let Some(tool) = pi.tools.remove(&id) {
                    let effects = self.model.tool_call_finished(FinishedToolCall {
                        completed_before_turn_cancel: false,
                        tool,
                        error: error.then(|| "Pi reported a tool error".into()),
                        detail: None,
                        input_summary: None,
                        output_preview: None,
                    });
                    self.execute_effects(effects);
                }
            }
            Event::ApprovalNeeded { id, title, message } => {
                self.enqueue_pi_dialog(id, title, DialogKind::Approval(message));
            }
            Event::Question { id, title, prompt } => {
                self.enqueue_pi_dialog(id, title, DialogKind::Question(prompt));
            }
            Event::TurnResult(result) => self.finish_pi_turn(result),
            Event::Error(error) => self.finish_pi_turn(TurnResult::Failed(error)),
            Event::Exited => {
                pi.process = None;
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
        if let Some(process) = &pi.process {
            match process.answer(&dialog.id, answer) {
                Ok(()) => log::info!(
                    "assistant_pi: dialog answered pane={:?} id={}",
                    pi.pane,
                    dialog.id
                ),
                Err(error) => {
                    pi.process = None;
                    self.finish_pi_turn(TurnResult::Failed(error));
                }
            }
        }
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
        let mut answer = None;
        let colors = ctx.colors;
        let modal = ModalShell::centered((ctx.pane_id, "pi_prompt", &dialog.id))
            .title(&dialog.title)
            .width(style::MODAL_WIDTH_SM)
            .show(ui.ctx(), colors, |ui| match &dialog.kind {
                DialogKind::Approval(message) => {
                    typography::modal_body(ui, message, colors);
                    let input = dialog.guard.input(now, ctx.synthetic_input);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                input.admits(true),
                                KitButton::new("Deny", colors).kind(ButtonKind::Secondary),
                            )
                            .clicked()
                        {
                            answer = Some(DialogAnswer::Confirm(false));
                        }
                        if ui
                            .add_enabled(input.admits(false), KitButton::new("Allow once", colors))
                            .clicked()
                            && dialog
                                .guard
                                .witness(ConsentDecision {
                                    displayed: key,
                                    target: &dialog.id,
                                    choice: "allow_once",
                                    refuses: false,
                                    now,
                                    synthetic: ctx.synthetic_input,
                                })
                                .is_ok()
                        {
                            answer = Some(DialogAnswer::Confirm(true));
                        }
                    });
                }
                DialogKind::Question(prompt) => {
                    match prompt {
                        Question::Select(options) => {
                            for option in options {
                                if ui
                                    .add(KitButton::new(option, colors).kind(ButtonKind::Secondary))
                                    .clicked()
                                {
                                    answer = Some(DialogAnswer::Value(option.clone()));
                                }
                            }
                        }
                        Question::Input(placeholder) => {
                            ui.add(
                                egui::TextEdit::singleline(&mut dialog.answer)
                                    .hint_text(placeholder),
                            );
                        }
                        Question::Editor(_) => {
                            ui.text_edit_multiline(&mut dialog.answer);
                        }
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add(KitButton::new("Cancel", colors).kind(ButtonKind::Secondary))
                            .clicked()
                        {
                            answer = Some(DialogAnswer::Cancel);
                        }
                        if !matches!(prompt, Question::Select(_))
                            && ui.add(KitButton::new("Send answer", colors)).clicked()
                        {
                            answer = Some(DialogAnswer::Value(dialog.answer.clone()));
                        }
                    });
                }
            });
        if let Some(answer) = answer.or_else(|| modal.dismissed.then_some(DialogAnswer::Cancel)) {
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
        });
        self.apply_pi_event(Event::ApprovalNeeded {
            id: "fixture-approval".into(),
            title: "Allow write?".into(),
            message: "{\n  \"path\": \"notes.md\",\n  \"content\": \"# Outline\"\n}".into(),
        });
    }
}
