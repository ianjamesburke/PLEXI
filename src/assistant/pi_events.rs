use serde_json::{json, Value};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
    TurnStarted,
    TextDelta(String),
    ToolStarted {
        id: String,
        name: String,
        /// Pi's `args` object as JSON text.
        input: String,
    },
    ToolFinished {
        id: String,
        error: bool,
        /// The text blocks of Pi's `result.content`, joined by newlines.
        output: String,
    },
    ApprovalNeeded {
        id: String,
        title: String,
        message: String,
    },
    Question {
        id: String,
        title: String,
        prompt: Question,
    },
    Session(Result<SessionReply, String>),
    TurnResult(TurnResult),
    Error(String),
    Exited,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SessionReply {
    Switched,
    State { id: String, name: Option<String> },
    Named,
    Compacted,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Question {
    Select(Vec<String>),
    Input(String),
    Editor(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TurnResult {
    Completed,
    Aborted,
    Failed(String),
}

#[derive(Default)]
pub(super) struct Translator {
    final_error: Option<String>,
}

pub(super) enum DialogAnswer {
    Confirm(bool),
    Value(String),
    Cancel,
}

impl Translator {
    pub(super) fn translate(&mut self, line: &str) -> Result<Option<Event>, serde_json::Error> {
        let record: Value = serde_json::from_str(line)?;
        let event = match record["type"].as_str() {
            Some("agent_start") => {
                self.final_error = None;
                Some(Event::TurnStarted)
            }
            Some("message_update") => {
                let update = &record["assistantMessageEvent"];
                (update["type"] == "text_delta")
                    .then(|| update["delta"].as_str())
                    .flatten()
                    .map(|text| Event::TextDelta(text.into()))
            }
            Some("tool_execution_start") => {
                match (record["toolCallId"].as_str(), record["toolName"].as_str()) {
                    (Some(id), Some(name)) => Some(Event::ToolStarted {
                        id: id.into(),
                        name: name.into(),
                        input: record["args"].to_string(),
                    }),
                    _ => None,
                }
            }
            Some("tool_execution_end") => {
                record["toolCallId"].as_str().map(|id| Event::ToolFinished {
                    id: id.into(),
                    error: record["isError"].as_bool().unwrap_or(false),
                    output: record["result"]["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|block| block["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                })
            }
            Some("extension_ui_request") => Self::dialog(&record),
            Some("response") if record["command"] == "prompt" && record["success"] == false => {
                let message = record["error"].as_str().unwrap_or("Pi rejected the prompt");
                Some(Event::Error(message.into()))
            }
            Some("response")
                if record["command"] == "prompt" && record["data"]["disposition"] == "handled" =>
            {
                Some(Event::TurnResult(TurnResult::Completed))
            }
            Some("response")
                if record["id"] == super::pi_runtime::MODEL_REQUEST_ID
                    && record["success"] == false =>
            {
                let message = record["error"].as_str().unwrap_or("Pi refused the model");
                Some(Event::Error(format!(
                    "Pi could not switch the model: {message}"
                )))
            }
            Some("response") if record["id"] == "plexi-session" => {
                Some(Event::Session(Self::session_reply(&record)))
            }
            Some("message_end") if record["message"]["role"] == "assistant" => {
                let message = &record["message"];
                self.final_error = (message["stopReason"] == "error").then(|| {
                    message["errorMessage"]
                        .as_str()
                        .unwrap_or("Pi turn failed")
                        .into()
                });
                None
            }
            Some("agent_settled") => {
                let error = self.final_error.take();
                let result = if record["aborted"] == true {
                    TurnResult::Aborted
                } else {
                    error.map_or(TurnResult::Completed, TurnResult::Failed)
                };
                Some(Event::TurnResult(result))
            }
            _ => None,
        };
        Ok(event)
    }

    fn session_reply(record: &Value) -> Result<SessionReply, String> {
        let command = record["command"].as_str().unwrap_or("session command");
        if record["success"] != true {
            let error = record["error"]
                .as_str()
                .unwrap_or("Pi rejected the command");
            return Err(format!("Pi {command}: {error}"));
        }
        let data = &record["data"];
        match command {
            "new_session" | "switch_session" if data["cancelled"] == false => {
                Ok(SessionReply::Switched)
            }
            "new_session" | "switch_session" if data["cancelled"] == true => {
                Err("Pi cancelled the session switch.".into())
            }
            "get_state" => {
                let id = data["sessionId"]
                    .as_str()
                    .filter(|id| super::safe_conversation_id(id))
                    .ok_or("Pi did not report a valid session ID.")?;
                Ok(SessionReply::State {
                    id: id.into(),
                    name: data["sessionName"].as_str().map(str::to_owned),
                })
            }
            "set_session_name" => Ok(SessionReply::Named),
            "compact" => Ok(SessionReply::Compacted),
            _ => Err(format!("Invalid Pi response to {command}")),
        }
    }

    fn dialog(record: &Value) -> Option<Event> {
        let method = record["method"].as_str()?;
        if !matches!(method, "confirm" | "select" | "input" | "editor") {
            log::info!("assistant_pi: ignored extension UI method={method}");
            return None;
        }
        let id = record["id"].as_str()?.to_owned();
        let title = record["title"].as_str()?.to_owned();
        let prompt = match method {
            "confirm" => {
                return Some(Event::ApprovalNeeded {
                    id,
                    title,
                    message: record["message"].as_str().unwrap_or_default().into(),
                });
            }
            "select" => Question::Select(
                record["options"]
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            ),
            "input" => Question::Input(record["placeholder"].as_str().unwrap_or_default().into()),
            _ => Question::Editor(record["prefill"].as_str().unwrap_or_default().into()),
        };
        Some(Event::Question { id, title, prompt })
    }
}

pub(super) fn dialog_response(id: &str, answer: DialogAnswer) -> Value {
    let mut reply = json!({"type":"extension_ui_response","id":id});
    match answer {
        DialogAnswer::Confirm(confirmed) => reply["confirmed"] = json!(confirmed),
        DialogAnswer::Value(value) => reply["value"] = json!(value),
        DialogAnswer::Cancel => reply["cancelled"] = json!(true),
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded() -> Vec<&'static str> {
        include_str!("../../tests/fixtures/pi-rpc-events.jsonl")
            .lines()
            .collect()
    }

    #[test]
    fn recorded_pi_events_translate_with_dialog_round_trips() {
        let mut translator = Translator::default();
        let mut events = Vec::new();
        let records = recorded();
        for (index, line) in records.iter().enumerate() {
            let Some(event) = translator.translate(line).unwrap() else {
                continue;
            };
            let answer = match &event {
                Event::ApprovalNeeded { id, title, message } => {
                    assert_eq!(title, "Run the fixture tool?");
                    assert_eq!(message, "RPC proof only");
                    Some(dialog_response(id, DialogAnswer::Confirm(false)))
                }
                Event::Question { id, title, prompt } => {
                    assert_eq!(title, "Choose a fixture color");
                    assert_eq!(
                        prompt,
                        &Question::Select(vec!["Blue".into(), "Green".into()])
                    );
                    Some(dialog_response(id, DialogAnswer::Value("Green".into())))
                }
                _ => None,
            };
            if let Some(answer) = answer {
                assert_eq!(
                    answer,
                    serde_json::from_str::<Value>(records[index + 1]).unwrap()
                );
            }
            events.push(event);
        }
        assert!(
            matches!(
                events.as_slice(),
                [
                    Event::TurnStarted,
                    Event::TextDelta(text),
                    Event::TurnResult(TurnResult::Aborted),
                    Event::ToolStarted { .. },
                    Event::ApprovalNeeded { .. },
                    Event::ToolFinished { error: true, .. },
                    Event::ToolStarted { .. },
                    Event::Question { .. },
                    Event::ToolFinished { error: false, .. },
                ] if text == "Pi RPC fixture reply."
            ),
            "{events:#?}"
        );
    }

    #[test]
    fn recorded_pi_tool_calls_carry_input_and_output() {
        let mut translator = Translator::default();
        let events: Vec<Event> = include_str!("../../tests/fixtures/pi-rpc-tool-trace.jsonl")
            .lines()
            .filter_map(|line| translator.translate(line).unwrap())
            .collect();
        assert!(
            matches!(
                events.as_slice(),
                [
                    Event::ToolStarted { name, input, .. },
                    Event::ToolFinished { error: false, output, .. },
                    Event::ToolStarted { input: missing, .. },
                    Event::ToolFinished { error: true, output: failure, .. },
                ] if name == "read"
                    && input == r#"{"path":"notes.txt"}"#
                    && output == "alpha\nbeta\n"
                    && missing == r#"{"path":"missing.txt"}"#
                    && failure.starts_with("ENOENT: no such file or directory")
            ),
            "{events:#?}"
        );
    }

    #[test]
    fn final_turn_is_emitted_only_after_pi_settles() {
        let mut translator = Translator::default();
        assert_eq!(
            translator
                .translate(r#"{"type":"agent_end","willRetry":true}"#)
                .unwrap(),
            None
        );
        assert_eq!(
            translator
                .translate(r#"{"type":"agent_end","willRetry":false}"#)
                .unwrap(),
            None
        );
        assert_eq!(
            translator
                .translate(r#"{"type":"agent_settled","aborted":false}"#)
                .unwrap(),
            Some(Event::TurnResult(TurnResult::Completed))
        );
    }
}
