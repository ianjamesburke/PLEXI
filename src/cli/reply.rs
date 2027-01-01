//! Classify command-socket replies before a waiter reads its payload.

use crate::rpc::PollError;
use serde_json::Value;
use std::io::Write;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OutputMode {
    #[default]
    Text,
    Json,
}

impl OutputMode {
    pub(crate) fn is_json(self) -> bool {
        self == Self::Json
    }
}

impl From<bool> for OutputMode {
    fn from(json: bool) -> Self {
        if json {
            Self::Json
        } else {
            Self::Text
        }
    }
}

#[derive(Debug)]
pub(crate) enum HostReply<T = String> {
    Payload(T),
    Refused(Refusal),
    Transport(PollError),
}

#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) code: Option<String>,
    pub(crate) reason: String,
    pub(crate) timed_out: bool,
    pub(crate) fields: Value,
    body: String,
}

impl Refusal {
    pub(super) fn host_message(&self) -> Option<&str> {
        host_error_message(&self.fields)
    }

    pub(crate) fn coded_reason(&self) -> String {
        match self.code.as_deref() {
            Some(code) if !self.reason.contains(code) => format!("{code}: {}", self.reason),
            _ => self.reason.clone(),
        }
    }

    pub(crate) fn stderr_line(&self) -> String {
        log::info!(
            "cli: host refused code={:?} timeout={}",
            self.code,
            self.timed_out
        );
        if self.fields["status"] == "denied" {
            if let Some(message) = self.host_message() {
                return message.to_owned();
            }
        }
        let reason = self.coded_reason();
        // Only the socket listener's parse refusal names the host build.
        match self.fields["host"]["version_text"].as_str() {
            Some(_) => format!(
                "error: {reason}; this CLI is {}",
                crate::distribution::version_text()
            ),
            None => format!("error: {reason}"),
        }
    }

    pub(crate) fn json_body(&self) -> &str {
        self.body.trim()
    }

    pub(crate) fn report(&self, mode: OutputMode) -> i32 {
        self.report_with(mode, |body| println!("{body}"))
    }

    fn report_with(&self, mode: OutputMode, print_body: impl FnOnce(&str)) -> i32 {
        let code = self.write_stderr(&mut std::io::stderr().lock());
        if mode.is_json() {
            print_body(self.json_body());
        }
        code
    }

    pub(super) fn write_stderr(&self, errors: &mut impl Write) -> i32 {
        report_error(&self.stderr_line(), errors)
    }
}

pub(super) fn report_error(message: &str, errors: &mut impl Write) -> i32 {
    let _ = writeln!(errors, "{message}");
    1
}

fn host_error_message(fields: &Value) -> Option<&str> {
    fields["error"]
        .as_str()
        .or_else(|| {
            if fields["type"] == "error" {
                fields["message"].as_str()
            } else {
                None
            }
        })
        .filter(|message| !message.is_empty())
}

impl HostReply {
    pub(crate) fn decode(reply: Result<String, PollError>) -> Self {
        match reply {
            Ok(body) => Self::classify(body, false),
            Err(error) => Self::Transport(error),
        }
    }

    fn classify(body: String, framed_refusal: bool) -> Self {
        let fields = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
        let event_error = fields["type"] == "error";
        let error = host_error_message(&fields);
        let status = fields["status"].as_str();
        let code = fields["error_code"]
            .as_str()
            .filter(|code| !code.is_empty())
            .or_else(|| (status == Some("denied")).then_some("permission_denied"));
        if framed_refusal
            || event_error
            || error.is_some()
            || code.is_some()
            || fields["ok"] == false
        {
            Self::Refused(Refusal {
                code: code.map(str::to_owned),
                reason: error
                    .or(code)
                    .unwrap_or("the host refused the request")
                    .to_owned(),
                timed_out: fields["timeout"] == true,
                fields,
                body,
            })
        } else if body.trim().is_empty() {
            Self::Transport(PollError::Unreadable(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "empty host reply",
            )))
        } else {
            Self::Payload(body)
        }
    }
}

impl<T> HostReply<T> {
    pub(crate) fn payload_or_report(self, label: &str, mode: OutputMode) -> Result<T, i32> {
        match self {
            Self::Payload(payload) => Ok(payload),
            Self::Refused(refusal) => Err(refusal.report(mode)),
            Self::Transport(PollError::TimedOut) => {
                eprintln!("error: timed out waiting for {label} response");
                Err(1)
            }
            Self::Transport(error) => {
                log::warn!("{label}:cli: {error}");
                eprintln!("error: {}", transport_reason(&error));
                Err(1)
            }
        }
    }
}

/// A transport failure as the caller reads it. A host that closed without
/// answering is asked once which build it is.
pub(super) fn transport_reason(error: &PollError) -> String {
    if !matches!(error, PollError::Closed) {
        return error.to_string();
    }
    let host = answering_host();
    log::info!("cli: reply connection closed; host_answered={}", host.is_some());
    closed_reason(crate::distribution::version_text(), host.as_ref())
}

/// The closed connection says nothing about whether the request ran, so the
/// advice is to check before any rerun.
fn closed_reason(cli: &str, host: Option<&Value>) -> String {
    let closed = PollError::Closed;
    let Some(host) = host else {
        return format!(
            "{closed}; this CLI is {cli} and no host answered. Check `plexi host status`; if \
             Plexi restarted, check whether the request took effect, then rerun"
        );
    };
    let host = match host["version_text"].as_str().or(host["version"].as_str()) {
        Some(build) => format!("the host now running is {build}"),
        None => "a host answered but did not name its build".to_string(),
    };
    format!(
        "{closed}; this CLI is {cli} and {host}. If Plexi restarted, check whether the request \
         took effect, then rerun; otherwise use the matching CLI"
    )
}

/// The build info of the host on the command socket, if one answers.
fn answering_host() -> Option<Value> {
    crate::rpc::request_json(
        &super::transport::resolve_command_socket(),
        serde_json::json!({"type": "get_build_info"}),
        HOST_IDENTITY_TIMEOUT,
    )
    .inspect_err(|error| log::info!("cli: host identity unavailable: {error}"))
    .ok()
}

/// How long [`answering_host`] waits for the host to name its build.
const HOST_IDENTITY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Some acknowledgement-only commands require an explicit success marker.
pub(super) fn acknowledged(value: &Value) -> bool {
    value["ok"] == true
}

#[cfg(test)]
mod tests {
    use super::{HostReply, OutputMode};

    #[test]
    fn refusal_stdout_mode_is_independent_of_call_order() {
        let body = r#"{"error_code":"permission_denied","error":"fixture refused"}"#;
        let HostReply::Refused(refusal) = HostReply::decode(Ok(body.to_owned())) else {
            panic!("expected a refusal");
        };

        for modes in [
            [OutputMode::Text, OutputMode::Json],
            [OutputMode::Json, OutputMode::Text],
        ] {
            for mode in modes {
                let mut stdout = Vec::new();
                assert_eq!(
                    refusal.report_with(mode, |body| stdout.push(body.to_owned())),
                    1
                );
                match mode {
                    OutputMode::Text => assert!(stdout.is_empty()),
                    OutputMode::Json => assert_eq!(stdout, [body]),
                }
            }
        }
    }

    #[test]
    fn a_refusal_is_never_a_payload() {
        for body in [
            r#"{"ok":false,"error_code":"scope_unresolvable","error":"no context"}"#,
            r#"{"error":"pane 4 not found"}"#,
            r#"{"error_code":"permission_denied"}"#,
            r#"{"ok":false}"#,
        ] {
            assert!(
                matches!(
                    HostReply::decode(Ok(body.to_string())),
                    HostReply::Refused(_)
                ),
                "{body}"
            );
            assert_eq!(
                HostReply::decode(Ok(body.to_string())).payload_or_report("test", OutputMode::Json),
                Err(1),
                "{body}"
            );
        }
        for body in [
            "yes",
            "[1,2]",
            r#"{"ok":true,"pane_id":3}"#,
            r#"{"panes":[]}"#,
        ] {
            assert!(
                matches!(HostReply::decode(Ok(body.to_string())), HostReply::Payload(payload) if payload == body)
            );
        }
    }


}

