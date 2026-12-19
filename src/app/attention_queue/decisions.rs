//! Decision Overlay verdicts: guarded requests and option picks.

use super::*;

impl PlexiApp {
    /// Single entry for every host-owned decision intent (digit, Enter, click).
    /// Injected input (pane send/key/click/drag, host key) shares a frame flag
    /// that is never set for desktop events; such a frame can never decide.
    pub(super) fn request_decision_overlay_option(&mut self, option_idx: usize) {
        let Some(overlay) = self.attention_queue.decision_overlay.as_ref() else {
            return;
        };
        if self.synthetic_input_frame {
            log::info!(
                "decision_overlay: rejected synthetic decision ask_id={}",
                overlay.ask_id
            );
            return;
        }
        if matches!(overlay.source, QueueSource::Notification { .. }) {
            if self.attention_queue.pending_notification_decision.is_none() {
                self.attention_queue.pending_notification_decision =
                    Some((overlay.ask_id.clone(), option_idx));
                self.ctx.request_repaint();
            }
        } else {
            self.pick_decision_overlay_option(option_idx);
        }
    }

    pub(crate) fn service_pending_notification_decision(&mut self) -> bool {
        let Some((ask_id, option_idx)) = self.attention_queue.pending_notification_decision.take()
        else {
            return false;
        };
        if self
            .attention_queue
            .decision_overlay
            .as_ref()
            .is_some_and(|overlay| overlay.ask_id == ask_id)
        {
            self.pick_decision_overlay_option(option_idx);
        } else {
            log::info!(
                "attention_queue: queued notification decision no longer active id={ask_id}"
            );
        }
        true
    }

    /// Test hook: the overlay has been on screen past the arm delay.
    #[cfg(test)]
    pub(crate) fn arm_decision_overlay_for_test(&mut self) {
        self.attention_queue
            .decision_guard
            .backdate(crate::broker::consent::ARM_DELAY * 2);
    }

    /// Test hook: the refusal or failure the overlay is showing.
    #[cfg(test)]
    pub(crate) fn decision_overlay_error_for_test(&self) -> Option<String> {
        self.attention_queue
            .decision_error
            .as_ref()
            .map(|(_, error)| error.to_string())
    }

    /// Evidence from the overlay's guard for one decision on the ask it shows.
    fn witness_overlay_decision(
        &self,
        ask_id: &str,
        target: &str,
        choice: &str,
        refuses: bool,
    ) -> Result<crate::broker::consent::DecisionEvidence, crate::broker::consent::ConsentRefusal>
    {
        self.attention_queue
            .decision_guard
            .witness(crate::broker::consent::ConsentDecision {
                displayed: crate::broker::consent::consent_request_key(ask_id),
                target,
                choice,
                refuses,
                now: self.attention_queue.decision_time(),
                synthetic: self.synthetic_input_frame,
            })
    }

    fn pick_grouped_question_option(&mut self, option_idx: usize) -> bool {
        let Some(overlay) = self.attention_queue.decision_overlay.as_mut() else {
            return false;
        };
        let Some(group) = &mut overlay.grouped else {
            return false;
        };
        let Some(option) = overlay.options.get(option_idx) else {
            return false;
        };
        let question = &group.questions[group.current];
        let draft = &mut group.drafts[group.current];
        match option.key.as_str() {
            "other" => {
                if question.multi_select && draft.other.is_some() {
                    draft.other = None;
                } else {
                    draft.other.get_or_insert_with(String::new);
                    if !question.multi_select {
                        draft.selected.clear();
                    }
                }
                overlay.show_grouped_question();
                return false;
            }
            "submit" => {}
            _ if option_idx < question.options.len() => {
                if question.multi_select {
                    if !draft.selected.insert(option_idx) {
                        draft.selected.remove(&option_idx);
                    }
                    overlay.selected_idx = option_idx;
                    return false;
                }
                draft.other = None;
                draft.selected.clear();
                draft.selected.insert(option_idx);
            }
            _ => return false,
        }
        if draft.answer(question).is_none() {
            overlay.hint = Some(("Choose an answer before continuing.".into(), Instant::now()));
            return false;
        }
        if group.current + 1 < group.questions.len() {
            group.current += 1;
            overlay.hint = None;
            overlay.show_grouped_question();
            return false;
        }
        let Some(answers) = group
            .questions
            .iter()
            .zip(&group.drafts)
            .map(|(q, draft)| draft.answer(q).map(|answer| (&q.question, answer)))
            .collect::<Option<std::collections::BTreeMap<_, _>>>()
        else {
            return false;
        };
        let answer = serde_json::json!(answers).to_string();
        let id = overlay.ask_id.clone();
        let result = self
            .witness_overlay_decision(&id, &id, &answer, false)
            .map_err(DecisionFailure::from)
            .and_then(|evidence| {
                self.answer_from_desktop(evidence, &id, &answer, "decision overlay")
                    .map_err(DecisionFailure::from)
            });
        match result {
            Ok(()) => {
                self.attention_queue.decision_error = None;
                self.attention_queue.answered_ask_ids.insert(id);
                self.attention_queue.decision_overlay = None;
                self.sync_attention_queue_layer();
                self.sync_attention_queue();
                true
            }
            Err(error) => {
                self.attention_queue.decision_error = Some((id, error));
                false
            }
        }
    }

    /// Pick option `option_idx` in the open Decision Overlay.
    /// Sends at most one verdict, closes the overlay, and keeps focus on the pane.
    pub fn pick_decision_overlay_option(&mut self, option_idx: usize) -> bool {
        if self
            .attention_queue
            .decision_overlay
            .as_ref()
            .is_some_and(|overlay| overlay.grouped.is_some())
        {
            if self.synthetic_input_frame {
                return false;
            }
            return self.pick_grouped_question_option(option_idx);
        }
        let Some(overlay) = self.attention_queue.decision_overlay.clone() else {
            return false;
        };
        let Some(option) = overlay.options.get(option_idx).cloned() else {
            return false;
        };
        if let QueueSource::BrokerPending { request_id } = &overlay.source {
            if self.send_requester_gone(request_id) {
                self.service_pending_send_approvals(&self.ctx.clone());
                self.sync_attention_queue();
                return false;
            }
        }
        if !self
            .attention_queue
            .answered_ask_ids
            .insert(overlay.ask_id.clone())
        {
            self.attention_queue.decision_overlay = None;
            self.sync_attention_queue_layer();
            return false;
        }

        // Remove from synthetic items if present.
        self.attention_queue
            .synthetic_items
            .retain(|b| b.id != overlay.ask_id);

        // Dispatch through the underlying host approval / notification channel.
        match &overlay.source {
            QueueSource::EventConsent { request_id } => {
                use crate::host::event_subscriptions::ConsentChoice;
                let Some((index, choice)) = self
                    .pending_event_consents
                    .iter()
                    .enumerate()
                    .find(|(_, c)| c.request_id == *request_id && !c.is_cancelled())
                    .and_then(|(index, c)| {
                        c.choices()
                            .into_iter()
                            .find(|(choice, _)| choice.decision_key() == option.key)
                            .map(|(choice, _)| (index, choice))
                    })
                else {
                    self.attention_queue
                        .answered_ask_ids
                        .remove(&overlay.ask_id);
                    self.sync_attention_queue();
                    return false;
                };
                let evidence = match self.witness_overlay_decision(
                    &overlay.ask_id,
                    &request_id.to_string(),
                    choice.decision_key(),
                    choice == ConsentChoice::Deny,
                ) {
                    Ok(evidence) => evidence,
                    Err(error) => {
                        self.attention_queue
                            .answered_ask_ids
                            .remove(&overlay.ask_id);
                        self.attention_queue.decision_error = Some((overlay.ask_id, error.into()));
                        return false;
                    }
                };
                let consent = self
                    .pending_event_consents
                    .remove(index)
                    .expect("matched live consent");
                self.host_subscriptions
                    .resolve_consent_decided(consent, choice, Some(evidence));
                self.attention_queue.decision_error = None;
            }
            QueueSource::BrokerPending { request_id } => {
                let monitor = match PermissionMonitor::for_profile(&crate::config::config_dir()) {
                    Ok(monitor) => monitor,
                    Err(error) => {
                        log::error!("decision_overlay: {error}");
                        self.attention_queue.decision_error =
                            Some((request_id.clone(), error.to_string().into()));
                        return false;
                    }
                };
                let choice = match option.key.as_str() {
                    "allow_always" => ApprovalChoice::Always,
                    "allow_session" => ApprovalChoice::Session,
                    "deny" => ApprovalChoice::Deny,
                    "deny_always" => ApprovalChoice::DenyAlways,
                    _ => ApprovalChoice::Once,
                };
                let decided = self
                    .witness_overlay_decision(
                        &overlay.ask_id,
                        request_id,
                        &format!("{choice:?}"),
                        matches!(choice, ApprovalChoice::Deny | ApprovalChoice::DenyAlways),
                    )
                    .map_err(DecisionFailure::from)
                    .and_then(|evidence| {
                        monitor
                            .decide_pending(&evidence, request_id, choice)
                            .map_err(DecisionFailure::from)
                    });
                match decided {
                    Ok(()) => self.attention_queue.decision_error = None,
                    Err(error) => {
                        // #2886: a failed decision must be visible and retryable.
                        // Keep the overlay open and show the error inside it.
                        log::warn!(
                            "decision_overlay: decide {request_id} option={} failed: {error}",
                            option.key
                        );
                        self.attention_queue.decision_error = Some((request_id.clone(), error));
                        self.attention_queue
                            .answered_ask_ids
                            .remove(&overlay.ask_id);
                        return false;
                    }
                }
            }
            QueueSource::NeedsYou {
                request_id,
                is_question,
                ..
            } => {
                if option.key == "acknowledge" {
                    self.acknowledge_notice(request_id);
                } else {
                    let result = if *is_question {
                        self.witness_overlay_decision(
                            &overlay.ask_id,
                            request_id,
                            &option.label,
                            false,
                        )
                        .map_err(DecisionFailure::from)
                        .and_then(|evidence| {
                            self.answer_from_desktop(
                                evidence,
                                request_id,
                                &option.label,
                                "decision overlay",
                            )
                            .map_err(DecisionFailure::from)
                        })
                    } else if option.key != "deny"
                        && !option.label.eq_ignore_ascii_case("deny")
                        && !option.label.eq_ignore_ascii_case("dismiss")
                    {
                        self.witness_overlay_decision(&overlay.ask_id, request_id, "approve", false)
                            .map_err(DecisionFailure::from)
                            .and_then(|evidence| {
                                self.approve_from_desktop(evidence, request_id, "decision overlay")
                                    .map_err(DecisionFailure::from)
                            })
                    } else {
                        self.refuse_from_desktop(request_id, "decision overlay")
                            .map_err(DecisionFailure::from)
                    };
                    match result {
                        Ok(()) => self.attention_queue.decision_error = None,
                        Err(error) => {
                            log::info!(
                                "decision_overlay: needs_you decision failed id={request_id}; retaining overlay for review: {error}"
                            );
                            self.attention_queue.decision_error = Some((request_id.clone(), error));
                            self.attention_queue
                                .answered_ask_ids
                                .remove(&overlay.ask_id);
                            return false;
                        }
                    }
                }
            }
            // The host's own notice has no producer to answer: its one option
            // is the queue's Acknowledge, which no `option_indices` entry backs.
            QueueSource::Notification { option_indices, .. }
                if option_indices.is_empty() && option.key == "acknowledge" =>
            {
                self.acknowledge_notice(&overlay.ask_id);
            }
            QueueSource::Notification {
                notify_id,
                option_indices,
            } => {
                if self
                    .pending_notifications
                    .iter()
                    .any(|n| &n.notify_id == notify_id && n.delivery_unknown)
                {
                    self.attention_queue
                        .answered_ask_ids
                        .remove(&overlay.ask_id);
                    self.attention_queue.decision_error = Some((overlay.ask_id.clone(), "The action may already have happened. Check the recipient before taking further action.".into()));
                    return false;
                }
                if let Some(pos) = self
                    .pending_notifications
                    .iter()
                    .position(|n| &n.notify_id == notify_id)
                {
                    self.pending_notifications[pos].delivery_unknown = true;
                    if let Err(error) = self.try_save_notifications() {
                        self.pending_notifications[pos].delivery_unknown = false;
                        self.attention_queue
                            .answered_ask_ids
                            .remove(&overlay.ask_id);
                        self.attention_queue.decision_error = Some((
                            overlay.ask_id.clone(),
                            format!("Could not record this decision; no action was sent: {error}")
                                .into(),
                        ));
                        log::warn!("decision_overlay: notification attempt not recorded id={notify_id}: {error}", notify_id = crate::host::guest_text::shown(notify_id));
                        return false;
                    }
                    let n = self.pending_notifications.remove(pos);
                    let host_action = n
                        .options
                        .get(
                            option_indices
                                .get(option_idx)
                                .copied()
                                .unwrap_or(usize::MAX),
                        )
                        .and_then(|o| o.host_action.clone());
                    let delivered = self.deliver_notify_action(
                        n.sender_pane_id,
                        n.notify_id.clone(),
                        option.label.clone(),
                        Some(option.key.clone()),
                        n.response_file.clone(),
                        host_action,
                    );
                    if delivered != crate::app::notifications::NotifyDelivery::Delivered {
                        self.pending_notifications.insert(pos, n);
                        self.attention_queue
                            .answered_ask_ids
                            .remove(&overlay.ask_id);
                        let message = match delivered {
                            crate::app::notifications::NotifyDelivery::Unavailable => {
                                self.pending_notifications[pos].delivery_unknown = false;
                                if let Err(error) = self.try_save_notifications() {
                                    self.pending_notifications[pos].delivery_unknown = true;
                                    log::warn!("decision_overlay: could not persist unavailable outcome id={notify_id}: {error}", notify_id = crate::host::guest_text::shown(notify_id));
                                    "The outcome could not be saved. Check the recipient before taking further action."
                                } else {
                                    "The recipient is no longer available."
                                }
                            },
                            crate::app::notifications::NotifyDelivery::OutcomeUnknown => {
                                "The action may already have happened. Check the recipient before taking further action."
                            },
                            crate::app::notifications::NotifyDelivery::Delivered => "The response was delivered.",
                        };
                        self.attention_queue.decision_error =
                            Some((overlay.ask_id.clone(), message.into()));
                        log::warn!("decision_overlay: notification response failed id={notify_id}; outcome={delivered:?}", notify_id = crate::host::guest_text::shown(notify_id));
                        return false;
                    }
                    self.save_notifications();
                } else {
                    self.attention_queue
                        .answered_ask_ids
                        .remove(&overlay.ask_id);
                    self.attention_queue.decision_error = Some((
                        overlay.ask_id.clone(),
                        "This request is no longer available.".into(),
                    ));
                    log::info!(
                        "decision_overlay: notification no longer available id={notify_id}",
                        notify_id = crate::host::guest_text::shown(notify_id)
                    );
                    return false;
                }
            }
            QueueSource::RawWasmReview { .. } | QueueSource::CapabilityReview { .. } => {
                self.attention_queue.answered_ask_ids.remove(&overlay.ask_id);
                return false;
            }
            QueueSource::AgentState { pane_id } => {
                log::warn!(
                    "decision_overlay: agent state has no response endpoint pane_id={pane_id}"
                );
                self.attention_queue
                    .answered_ask_ids
                    .remove(&overlay.ask_id);
                return false;
            }
            QueueSource::ChildResult { .. } | QueueSource::Synthetic { .. } => {
                if option.key == "acknowledge" {
                    self.acknowledge_notice(&overlay.ask_id);
                }
            }
        }

        // The broker already logs the Needs You outcome without the answer.
        if !matches!(overlay.source, QueueSource::NeedsYou { .. }) {
            log::info!(
                "decision_overlay: host decision recorded ask_id={} pane_id={} option={}:{}",
                overlay.ask_id,
                overlay.pane_id,
                option_idx,
                option.key
            );
        }
        self.record_agent_interaction(overlay.pane_id, "answer");
        self.attention_queue.decision_overlay = None;
        self.sync_attention_queue_layer();
        self.sync_attention_queue();
        true
    }
}
