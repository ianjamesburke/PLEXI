//! Only an admitted Speak can reach the shared output. Cancellation releases
//! this guest's own use and never asks for or grants new access.
use super::{consent, manifest_declares, LivePythonPane};
use crate::app::permissions::Capability;
use crate::host::voice;
use serde_json::{json, Value};

impl LivePythonPane {
    pub(super) fn refuse_speech(&mut self, reason: &str) {
        log::info!("voice_speak: plugin request refused reason={reason}");
        self.send_to_runtime(&json!({
            "type":"capability_decision","capability":Capability::VoiceSpeak.as_str(),"granted":false
        }));
    }

    pub(super) fn handle_speech(&mut self, message: &Value) {
        let cap = Capability::VoiceSpeak;
        if !voice::enabled() {
            self.refuse_speech("experiment disabled");
            return;
        }
        let keys = message.as_object().map_or(0, |object| object.len());
        match message["type"].as_str() {
            Some("speak")
                if keys == 2 && message["text"].as_str().is_some_and(voice::valid_text) =>
            {
                self.consent_then_run(cap, message);
            }
            Some("stop_speaking")
                if keys == 1
                    && self.pane_owner.is_some()
                    && manifest_declares(&self.config.declared_capabilities, cap.as_str()) =>
            {
                self.voice.stop();
                self.retire_stopped_speech();
                log::info!("voice_speak: plugin released own speech");
            }
            _ => self.refuse_speech("invalid or undeclared effect"),
        }
    }

    pub(super) fn run_speech(
        &mut self,
        message: &Value,
        admitted: consent::Admitted,
    ) -> Result<(), consent::Refusal> {
        let admitted = admitted.held();
        drop(admitted.commit()?);
        if let Err(reason) = self
            .voice
            .ticket()
            .plugin(message["text"].as_str().unwrap_or_default(), admitted)
        {
            self.refuse_speech(reason);
        }
        Ok(())
    }

    /// A grant arriving after a stop must not restart stale speech. Retire
    /// only asks this instance parked for playback.
    pub(super) fn retire_stopped_speech(&mut self) {
        let mut ids = Vec::new();
        self.consent.waiting.retain(|entry| {
            if entry.voice.as_ref().is_some_and(|ticket| !ticket.current()) {
                ids.extend(entry.pending_id.iter().cloned());
                return false;
            }
            true
        });
        if !ids.is_empty() {
            if let Some(monitor) = &self.consent.monitor {
                monitor.records_for(&self.principal()).retire_pending(&ids);
            }
        }
    }
}
