//! Classify command-socket replies before a waiter reads its payload.

use crate::rpc::{PollError, SlotReply};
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

    pub(super) fn decode_choice(reply: Result<Vec<u8>, PollError>) -> Self {
        let reply = reply.and_then(|bytes| {
            String::from_utf8(bytes).map_err(|error| {
                PollError::Unreadable(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
            })
        });
        match reply {
            // A choice key can contain only whitespace. Zero bytes still
            // mean there is no reply body.
            Ok(key) if !key.is_empty() && key.trim().is_empty() => Self::Payload(key),
            reply => Self::decode(reply),
        }
    }

    /// A verb with a plain-text acknowledgement uses every other text as its refusal reason.
    pub(super) fn expect_text_ack(self, expected: &str) -> Self {
        match self {
            Self::Payload(text) if text.trim() != expected => Self::Refused(Refusal {
                code: None,
                reason: text.trim().to_owned(),
                timed_out: false,
                fields: Value::Null,
                body: text,
            }),
            reply => reply,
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

impl HostReply<Vec<u8>> {
    pub(crate) fn decode_slot(reply: Result<SlotReply, PollError>) -> Self {
        match reply {
            // Slot data belongs to the writer and may itself be JSON or empty.
            Ok(SlotReply::Data(bytes)) => Self::Payload(bytes),
            Ok(SlotReply::Err(bytes)) => {
                match HostReply::classify(String::from_utf8_lossy(&bytes).into_owned(), true) {
                    HostReply::Refused(refusal) => Self::Refused(refusal),
                    _ => unreachable!("the slot error frame marks a refusal"),
                }
            }
            Err(error) => Self::Transport(error),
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
        &super::resolve_command_socket()?,
        serde_json::json!({"type": "get_build_info"}),
        HOST_IDENTITY_TIMEOUT,
    )
    .inspect_err(|error| log::info!("cli: host identity unavailable: {error}"))
    .ok()
}

/// [`crate::rpc::poll_slot_reply`], with a refusal an older host sent unframed
/// recognised. A host that frames its refusals never sends one unframed, so
/// the same bytes from it are the writer's own value.
pub(super) fn poll_slot(
    response_file: &str,
    timeout: Option<std::time::Duration>,
) -> Result<SlotReply, PollError> {
    match crate::rpc::poll_slot_reply(response_file, timeout)? {
        SlotReply::Data(bytes)
            if looks_like_unframed_refusal(&bytes)
                && answering_host().is_none_or(|host| host["refusals_framed"] != true) =>
        {
            log::info!("cli: read an unframed refusal from an older host");
            Ok(SlotReply::Err(bytes))
        }
        reply => Ok(reply),
    }
}

/// The refusal hosts before framing wrote to a raw-bytes reader, matched whole.
/// These verbs have no admission refusal, and a current CLI sends no removed
/// field, so the parse refusal is the only one.
fn looks_like_unframed_refusal(bytes: &[u8]) -> bool {
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let text = |key: &str| fields.get(key).and_then(Value::as_str).unwrap_or_default();
    if fields.get("ok") != Some(&Value::Bool(false)) {
        return false;
    }
    fields.len() == 3
        && text("error_code") == "invalid_request"
        && text("error").starts_with("this Plexi host could not read the request (")
        && text("error").ends_with(
            "; the CLI and host versions differ, so use the plexi-<channel> CLI that matches this host",
        )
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

    #[test]
    fn transport_failures_are_distinct_from_host_timeouts() {
        use crate::rpc::{PollError, SlotReply};

        assert!(matches!(
            HostReply::decode(Err(PollError::TimedOut)),
            HostReply::Transport(PollError::TimedOut)
        ));
        assert!(matches!(
            HostReply::decode(Ok(String::new())),
            HostReply::Transport(PollError::Unreadable(_))
        ));
        assert!(matches!(
            HostReply::decode_slot(Ok(SlotReply::Data(Vec::new()))),
            HostReply::Payload(data) if data.is_empty()
        ));
        let body = br#"{"ok":false,"timeout":true,"error_code":"timeout"}"#;
        let HostReply::Refused(refusal) = HostReply::decode_slot(Ok(SlotReply::Err(body.to_vec())))
        else {
            panic!("expected a framed host refusal");
        };
        assert!(refusal.timed_out);
        assert_eq!(refusal.coded_reason(), "timeout");
        assert_eq!(refusal.json_body().as_bytes(), body);
    }

    #[test]
    fn choice_replies_distinguish_whitespace_from_empty_or_invalid_bodies() {
        use crate::rpc::PollError;

        assert!(matches!(
            HostReply::decode_choice(Ok(b" ".to_vec())),
            HostReply::Payload(key) if key == " "
        ));
        assert!(matches!(
            HostReply::decode_choice(Ok(Vec::new())),
            HostReply::Transport(PollError::Unreadable(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof
        ));
        assert!(matches!(
            HostReply::decode_choice(Ok(vec![0xff])),
            HostReply::Transport(PollError::Unreadable(error))
                if error.kind() == std::io::ErrorKind::InvalidData
        ));
    }

    /// Codex 3290 r4 S1: real CLI entries against a host that refuses, on
    /// the connection. Each exits nonzero; none reports the refusal as its
    /// result. `context new` used to exit 0 here.
    #[test]
    fn cli_entries_exit_nonzero_on_a_host_refusal() {
        use std::io::{BufRead as _, Write as _};
        let entries: [(&str, fn() -> i32); 4] = [
            ("context new", || {
                crate::cli::context_cli::context_new_cli(
                    Some("n"),
                    Some("/tmp"),
                    None,
                    &[],
                    "right",
                    Default::default(),
                    OutputMode::Text,
                )
            }),
            ("agent status", || {
                crate::cli::agent::agent_status_cli(false, false, false, OutputMode::Text)
            }),
            ("pane tree", || {
                crate::cli::pane::pane_tree_cli(None, false, OutputMode::Json)
            }),
            ("context list", crate::cli::context_cli::context_list_cli),
        ];
        for (name, entry) in entries {
            let env = crate::cli::test_env::socket_env_guard();
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("notify.sock");
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            env.set(&socket);
            let host = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                std::io::BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                stream
                    .write_all(
                        br#"{"ok":false,"error_code":"permission_denied","error":"refused"}"#,
                    )
                    .unwrap();
            });
            assert_eq!(entry(), 1, "{name}");
            host.join().unwrap();
        }
    }
}

#[cfg(all(test, unix))]
mod waiter_tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::process::{Command, Output};

    use super::OutputMode;
    use crate::cli::{agents_api, context_cli, notify, open, pane, plugin, workspace};

    const CHILD: &str = "cli::reply::waiter_tests::run_waiter";
    const REFUSAL: &str = r#"{"error_code":"permission_denied","error":"fixture refused the request","pane_id":42,"state":"succeeded","status":"value","value":"fixture value"}"#;
    const CODE_ONLY: &str = r#"{"error_code":"permission_denied","pane_id":42}"#;

    #[test]
    fn run_waiter() {
        let Ok(entry) = std::env::var("PLEXI_REPLY_TEST_ENTRY") else {
            return;
        };
        let _channel = crate::config::set_test_channel("reply-fixture");
        let _profile =
            crate::config::set_test_profile_dir(std::env::current_dir().unwrap().join("profile"));
        if entry.starts_with("dashboard ") {
            std::fs::create_dir_all(crate::config::workspace_channel_dir()).unwrap();
        }
        let mode = OutputMode::from(entry.ends_with(" json"));
        crate::cli::set_command_socket_override(std::env::var_os("PLEXI_SOCKET").unwrap().into());
        let spawn = open::PaneNewCliArgs {
            name: Some("fixture"),
            ..Default::default()
        };
        let boot = open::AgentBootRequest {
            entry: "fixture".to_string(),
            timeout_secs: Some(1.0),
        };
        let code = match entry.as_str() {
            "slot read" => pane::pane_slot_read_cli("result", Some(42)),
            "slot wait" => pane::pane_slot_wait_cli("result", Some(42), ".*", 1.0),
            "slot write" => {
                pane::pane_slot_write_cli("result", Some("data"), false, false, Some(42), mode)
            }
            "slot list" => pane::pane_slot_list_cli(Some(42), mode),
            "slot delete" => pane::pane_slot_delete_cli("result", Some(42), mode),
            "close" => pane::pane_close_cli(42, mode),
            "pane move" | "pane move json" => pane::pane_move_cli(42, 12, mode),
            "submit" => pane::pane_send_cli(42, "fixture", true, false),
            "slot wait long" => pane::pane_slot_wait_cli("result", Some(42), ".*", 20.0),
            "message recv" => pane::pane_message_recv_cli(Some(42), true, 1.0),
            "pane result" => pane::pane_result_read_cli(Some(42), true, 1.0, None),
            "notify choice closed" => notify::notify_cli(notify::NotifyCliArgs {
                title: "fixture",
                choices: &[crate::cli::parse_notify_choice("a:Continue").unwrap()],
                wait_for_response: true,
                wait_timeout_secs: 20,
                mode,
                ..Default::default()
            }),
            "agent wait" => crate::cli::agent::agent_wait_cli(&[42], 1.0, mode),
            "agent wait huge" => crate::cli::agent::agent_wait_cli(&[42], 1e308, mode),
            "boot" => open::pane_new_cli(open::PaneNewCliArgs {
                agent: Some(&boot),
                ..spawn
            }),
            "spawn" => open::pane_new_cli(spawn),
            "secret get" => workspace::workspace_secret_get("FIXTURE", true),
            "secret delete" => workspace::workspace_secret_delete("FIXTURE", true),
            "secret list" => workspace::workspace_secret_list(
                false,
                Some(&crate::cli::ContextTarget("fixture".into())),
                mode,
            ),
            "run declared secret" => {
                let cwd = std::env::current_dir().unwrap();
                let commands = crate::cli::ensure_commands_file(Some(&cwd));
                std::fs::write(
                    commands,
                    "[commands]\nbuild = { run = '/usr/bin/touch command-ran', secrets = ['FIXTURE'] }",
                )
                .unwrap();
                crate::cli::run::run_command("build", &[], mode)
            }
            "plugin call" => plugin::plugin_call_cli("fixture", "inspect", "{}", mode, None, true),
            "events subscribe" => crate::cli::events::events_subscribe_cli(
                "fixture",
                Some("tick"),
                false,
                "full",
                "never",
                None,
            ),
            "events declare" => {
                crate::cli::events::events_declare_cli("fixture", "tick", "{}", None, 2.0)
            }
            "pane wait" => crate::cli::events::pane_lifecycle_wait_cli(42, "idle", 1.0),
            "dashboard list" => agents_api::command_view_cli("list", mode),
            "dashboard open" => agents_api::command_view_cli("open", mode),
            "dashboard follow" => agents_api::command_view_follow_cli(),
            "context set-root" => context_cli::context_set_root_cli(None, mode),
            "host stop-speaking" => crate::cli::host::stop_speaking(mode),
            "assistant send" | "assistant voice" | "assistant poll" => plugin::assistant_send_cli(
                (entry != "assistant poll").then_some("fixture"),
                None,
                None,
                None,
                plugin::AssistantSendRoute {
                    conversation: None,
                    join_desktop: entry == "assistant voice",
                    voice: entry == "assistant voice",
                    status_for: (entry == "assistant poll").then_some("turn-1"),
                    client: None,
                    kind: None,
                },
            ),
            "notify choice" => notify::notify_cli(notify::NotifyCliArgs {
                title: "fixture",
                choices: &[crate::cli::parse_notify_choice(" :Continue").unwrap()],
                wait_for_response: true,
                wait_timeout_secs: 1,
                mode,
                ..Default::default()
            }),
            "notify dismiss" => notify::dismiss_notify_cli("fixture"),
            "pane tree json" => pane::pane_tree_cli(None, false, mode),
            "context new json" => context_cli::context_new_cli(
                Some("fixture"),
                None,
                None,
                &[],
                "right",
                Default::default(),
                mode,
            ),
            "context new child" => context_cli::context_new_cli(
                Some("fixture"),
                None,
                Some("parent"),
                &[],
                "right",
                Default::default(),
                mode,
            ),
            "dashboard cancel" | "dashboard cancel json" => {
                agents_api::command_view_cancel_cli("run_fixture", mode)
            }
            _ => panic!("unknown waiter {entry}"),
        };
        std::process::exit(code);
    }

    fn run_against_host(entry: &str, body: &str, slot_error: bool) -> (Output, serde_json::Value) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("notify.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([CHILD, "--exact", "--nocapture", "--test-threads=2"])
            .env("PLEXI_REPLY_TEST_ENTRY", entry)
            .env("PLEXI_SOCKET", &socket)
            .env("PLEXI_PANE_ID", "7")
            .env_remove("PLEXI_CALL_CREDENTIAL")
            .env_remove("PLEXI_RUN_CALL_CHAIN")
            .env_remove("PLEXI_CHANNEL")
            .env_remove("PLEXI_CONTEXT_ID")
            .current_dir(&workspace)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if child.try_wait().unwrap().is_some() || std::time::Instant::now() >= deadline
                    {
                        let _ = child.kill();
                        let output = child.wait_with_output().unwrap();
                        panic!("{entry} never connected: {output:?}");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("{entry}: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(crate::testing::load_aware_timeout(
                std::time::Duration::from_secs(2),
            )))
            .unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        if request["response_file"].is_string() {
            stream.write_all(b"\x06").unwrap();
            if slot_error {
                stream.write_all(b"\x00PLEXI_ERR:").unwrap();
            }
        }
        stream.write_all(body.as_bytes()).unwrap();
        drop(stream);
        let output = child.wait_with_output().unwrap();
        assert!(
            !workspace.join("command-ran").exists(),
            "{entry} ran the child"
        );
        (output, request)
    }

    #[test]
    fn voice_speak_only_the_initial_spoken_submit_sets_the_wire_flag() {
        let waiting = r#"{"state":"waiting_for_permission","turn_id":"turn-1"}"#;
        let (output, submit) = run_against_host("assistant voice", waiting, false);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert_eq!(submit["type"], "submit_assistant_turn");
        assert_eq!(submit["join_desktop"], true);
        assert_eq!(submit["voice"], true);
        assert!(submit["client"].is_null());
        for entry in ["assistant send", "assistant poll"] {
            let (output, message) = run_against_host(entry, r#"{"state":"succeeded"}"#, false);
            assert!(output.status.success(), "{output:?}");
            assert!(message.get("voice").is_none());
            if entry == "assistant poll" {
                assert_eq!(message["status_for"], "turn-1");
                assert_eq!(message["text"], "");
            }
        }
        let (output, stop) = run_against_host("host stop-speaking", r#"{"ok":true}"#, false);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(stop["type"], "stop_speaking");
        assert!(stop["response_file"].is_string());
    }

    fn refusal_mismatches(entry: &str, body: &str, slot_error: bool, json: bool) -> Vec<String> {
        let (output, _) = run_against_host(entry, body, slot_error);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = if body == CODE_ONLY {
            "permission_denied"
        } else {
            "permission_denied: fixture refused the request"
        };
        let stdout = stdout
            .trim()
            .strip_prefix("running 1 test")
            .unwrap_or(&stdout)
            .trim();
        if output.status.code() == Some(1)
            && stderr
                .lines()
                .any(|line| line == format!("error: {reason}"))
            && stdout == if json { body } else { "" }
        {
            Vec::new()
        } else {
            vec![format!(
                "{entry}: status={} stdout={stdout:?} stderr={stderr:?}",
                output.status
            )]
        }
    }

    #[test]
    fn slot_waiters_preserve_the_refusal_reason() {
        let failures: Vec<_> = [
            "slot wait",
            "slot read",
            "slot write",
            "slot list",
            "slot delete",
        ]
        .into_iter()
        .flat_map(|entry| {
            refusal_mismatches(
                entry,
                CODE_ONLY,
                matches!(entry, "slot wait" | "slot read"),
                false,
            )
        })
        .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// a host deadline is the branchable exit 2 on every wait verb.
    #[test]
    fn agent_wait_timeout_exits_two() {
        let (output, _) = run_against_host(
            "agent wait",
            r#"{"ok":false,"timeout":true,"error":"timed out waiting for agent panes [42]","results":[]}"#,
            false,
        );
        assert_eq!(output.status.code(), Some(2), "{output:?}");
    }

    /// 0 only when every child completed; results print either way.
    #[test]
    fn agent_wait_exits_zero_only_when_every_child_completed() {
        for (statuses, code) in [
            (&["completed"][..], 0),
            (&["completed", "completed"], 0),
            (&["failed"], 1),
            (&["exited_unreported"], 1),
            (&["completed", "failed"], 1),
            (&["exited_unreported", "completed"], 1),
        ] {
            let results: Vec<_> = statuses
                .iter()
                .map(|status| serde_json::json!({"pane_id":42,"agent":"a","status":status,"summary":"s"}))
                .collect();
            let body = serde_json::json!({"ok":true,"results":results}).to_string();
            let (output, _) = run_against_host("agent wait", &body, false);
            assert_eq!(output.status.code(), Some(code), "{statuses:?}: {output:?}");
            for status in statuses {
                assert!(stdout_of(&output).contains(status), "{output:?}");
            }
        }
    }

    /// A question and a child state each return early with their own exit code
    /// and a readable line (stints 2183, 2203).
    #[test]
    fn agent_wait_early_returns_have_their_own_exit_codes() {
        for (body, code, line) in [
            (
                r#"{"ok":true,"status":"question","questions":[{"pane_id":42,"question":"Ship it?"}]}"#,
                3,
                "#42 asks: Ship it?",
            ),
            (
                r#"{"ok":true,"status":"child_state","children":[{"pane_id":42,"state":"failed","detail":"killed by signal 9"}]}"#,
                4,
                "#42 [failed]: killed by signal 9",
            ),
        ] {
            let (output, _) = run_against_host("agent wait", body, false);
            assert_eq!(output.status.code(), Some(code), "{output:?}");
            assert!(stdout_of(&output).contains(line), "{output:?}");
        }
    }

    /// An out-of-range timeout is a usage error, not a panic.
    #[test]
    fn agent_wait_oversized_timeout_is_a_usage_error() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([CHILD, "--exact", "--nocapture", "--test-threads=2"])
            .env("PLEXI_REPLY_TEST_ENTRY", "agent wait huge")
            .env("PLEXI_SOCKET", "/nonexistent/s1130.sock")
            .env("PLEXI_PANE_ID", "7")
            .env_remove("PLEXI_CHANNEL")
            .current_dir(tempfile::tempdir().unwrap().path())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            !stderr.contains("panicked") && stderr.contains("--timeout must be"),
            "{stderr}"
        );
    }


    /// the host went away mid-wait (quit, or an older build that
    /// dropped the request). Nothing can answer any more, so the caller must
    /// not sit out its whole timeout.
    #[test]
    fn slot_wait_ends_when_the_host_closes_without_a_reply() {
        let started = std::time::Instant::now();
        let (output, _) = run_against_host("slot wait long", "", false);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "took {elapsed:?}: {output:?}"
        );
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(crate::distribution::version_text()) && stderr.contains("host status"),
            "names this CLI and the next action: {stderr}"
        );
    }

    /// Run `entry` against a host that answers each connection in turn with
    /// the next of `replies`; an empty reply closes without answering. A
    /// connection that never comes ends the host, not the test.
    fn run_against_replies(entry: &str, replies: &'static [&'static str]) -> (Output, usize) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("notify.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (done, stop) = std::sync::mpsc::channel::<()>();
        let host = std::thread::spawn(move || {
            let mut served = 0;
            while served < replies.len() {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut line = String::new();
                        BufReader::new(&stream).read_line(&mut line).unwrap();
                        assert_eq!(
                            line.contains("get_build_info"),
                            served == 1,
                            "connection {served}: {line}"
                        );
                        stream.write_all(replies[served].as_bytes()).unwrap();
                        served += 1;
                    }
                    Err(_) if stop.try_recv().is_err() => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            served
        });
        let output = Command::new(std::env::current_exe().unwrap())
            .args([CHILD, "--exact", "--nocapture", "--test-threads=2"])
            .env("PLEXI_REPLY_TEST_ENTRY", entry)
            .env("PLEXI_SOCKET", &socket)
            .env("PLEXI_PANE_ID", "7")
            .env_remove("PLEXI_CHANNEL")
            .current_dir(dir.path())
            .output()
            .unwrap();
        let _ = done.send(());
        (output, host.join().unwrap())
    }

    fn stdout_of(output: &Output) -> String {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stdout = stdout.trim();
        stdout
            .strip_prefix("running 1 test")
            .unwrap_or(stdout)
            .trim()
            .to_string()
    }

    /// A live host of another build that drops the request: both builds and
    /// the next action are named, inside the identity query's own bound.
    #[test]
    fn a_dropped_request_names_both_builds() {
        let (output, _) =
            run_against_replies("slot wait long", &["", r#"{"version_text":"0.5.2 (old1234)"}"#]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            stderr.contains(crate::distribution::version_text())
                && stderr.contains("0.5.2 (old1234)")
                && stderr.contains("check whether the request took effect"),
            "{stderr}"
        );
    }

    /// The advice never claims the request did not run and never says to just
    /// repeat it, for any host identity.
    #[test]
    fn a_closed_connection_advises_checking_before_a_rerun() {
        let cli = "0.6.4 (new1234)";
        for (host, expected) in [
            (None, "no host answered"),
            (Some(serde_json::json!({})), "did not name its build"),
            (Some(serde_json::json!({"version": "0.5.2"})), "0.5.2"),
            (Some(serde_json::json!({"version_text": cli})), cli),
        ] {
            let reason = super::closed_reason(cli, host.as_ref());
            assert!(reason.contains(cli) && reason.contains(expected), "{reason}");
            let check = reason.find("check whether the request took effect");
            assert!(check.is_some() && check < reason.find("rerun"), "{reason}");
            assert!(!reason.contains("run the command again"), "{reason}");
        }
    }

    /// A send that may have run still ends on the reconcile instruction.
    #[test]
    fn a_closed_pane_send_ends_on_reconcile() {
        let (output, _) = run_against_replies("submit", &["", "{}"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1));
        assert!(
            stderr.trim_end().lines().last().unwrap().contains("reconcile operation"),
            "{stderr}"
        );
    }

    const RAW_READERS: [&str; 4] = ["slot read", "slot wait", "message recv", "pane result"];
    const OLD_PARSE_REFUSAL: &str = r#"{"ok":false,"error_code":"invalid_request","error":"this Plexi host could not read the request (unknown field `x`); the CLI and host versions differ, so use the plexi-<channel> CLI that matches this host"}"#;

    /// A host from before framing: its refusal is an error for every reader.
    #[test]
    fn an_unframed_refusal_from_an_older_host_is_not_a_value() {
        const PARSE: &[&str] = &[OLD_PARSE_REFUSAL, r#"{"version_text":"0.5.2 (old1234)"}"#];
        const UNNAMED: &[&str] = &[OLD_PARSE_REFUSAL, "{}"];
        let mut wrong = Vec::new();
        for entry in RAW_READERS {
            for replies in [PARSE, UNNAMED] {
                let (output, _) = run_against_replies(entry, replies);
                if output.status.code() != Some(1) || !stdout_of(&output).is_empty() {
                    wrong.push(format!("{entry}: {output:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The same bytes as a genuine value, from a host that frames refusals.
    #[test]
    fn a_value_that_looks_like_a_refusal_is_read_as_the_value() {
        const FRAMES: &str = r#"{"version_text":"0.7.0 (new1234)","refusals_framed":true}"#;
        const PARSE: &[&str] = &[OLD_PARSE_REFUSAL, FRAMES];
        // A pane result comes wrapped with its turn, so it never looks like a refusal.
        for entry in RAW_READERS.into_iter().filter(|entry| *entry != "pane result") {
            let (output, served) = run_against_replies(entry, PARSE);
            assert_eq!(output.status.code(), Some(0), "{entry}: {output:?}");
            assert_eq!(served, 2, "{entry}");
            let read: serde_json::Value = serde_json::from_str(&stdout_of(&output)).unwrap();
            assert_eq!(read, serde_json::from_str::<serde_json::Value>(PARSE[0]).unwrap());
        }
    }

    /// Any other value, refusal-flavoured or not, is returned without asking.
    #[test]
    fn near_refusals_are_values_and_ask_nothing() {
        const NEAR: &[&[&str]] = &[
            &[r#"{"ok":false,"error_code":"invalid_request","error":"mine"}"#],
            &[r#"{"ok":false,"error_code":"permission_denied","error":"mine"}"#],
            &[r#"{"ok":false,"status":"denied","error_code":"x","error":"y"}"#],
        ];
        for replies in NEAR {
            let (output, _) = run_against_replies("slot read", replies);
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            assert_eq!(stdout_of(&output), replies[0]);
        }
    }

    /// A blocking choice ends with the connection, not at its own timeout.
    #[test]
    fn a_blocking_notify_choice_ends_when_the_host_closes() {
        let started = std::time::Instant::now();
        let (output, _) = run_against_replies("notify choice closed", &["\x06", "{}"]);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(stdout_of(&output), "");
    }

    /// The host's parse refusal names its build; the CLI adds its own.
    #[test]
    fn an_unreadable_request_refusal_names_the_cli_build() {
        let (output, _) = run_against_host(
            "close",
            r#"{"ok":false,"error_code":"invalid_request","error":"host (0.5.2) could not read it","host":{"version_text":"0.5.2 (old1234)"}}"#,
            false,
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1));
        assert!(
            stderr.contains(crate::distribution::version_text()) && stderr.contains("0.5.2"),
            "{stderr}"
        );
    }

    macro_rules! refusal_test {
        ($name:ident, $entry:literal, $body:ident, $json:literal) => {
            #[test]
            fn $name() {
                let failures = refusal_mismatches($entry, $body, false, $json);
                assert!(failures.is_empty(), "{}", failures.join("\n"));
            }
        };
    }

    refusal_test!(close_reports_refusal, "close", CODE_ONLY, false);
    refusal_test!(pane_move_reports_refusal, "pane move", REFUSAL, false);
    refusal_test!(pane_move_reports_refusal_json, "pane move json", REFUSAL, true);
    refusal_test!(submit_reports_refusal, "submit", CODE_ONLY, false);
    refusal_test!(boot_reports_refusal, "boot", CODE_ONLY, false);
    refusal_test!(secret_get_reports_refusal, "secret get", REFUSAL, false);
    #[test]
    fn secret_get_reports_caller_revocation() {
        let (output, _) = run_against_host(
            "secret get",
            r#"{"status":"denied","reason":"revoked"}"#,
            false,
        );
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr)
            .lines()
            .any(|line| line == "Caller revoked"));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "running 1 test"
        );
    }

    #[test]
    fn secret_get_scope_changed_prints_the_resend_sentence() {
        let body = serde_json::json!({
            "status": "denied",
            "reason": "scope_changed",
            "error": RESEND,
        });
        let (output, _) = run_against_host("secret get", &body.to_string(), false);
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.lines().any(|line| line == RESEND), "{stderr}");
    }

    const RESEND: &str =
        "pane 42's scope changed when it was republished (revision 3 -> 4). Please send the request again.";

    fn assert_scope_changed(entry: &str, request_type: &str, body: serde_json::Value) {
        let (output, request) = run_against_host(entry, &body.to_string(), false);
        assert_eq!(request["type"], request_type, "{entry}");
        assert_eq!(output.status.code(), Some(1), "{entry}: {output:?}");
        assert_eq!(stdout_of(&output), "", "{entry}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(RESEND), "{entry}: {stderr}");
        assert!(
            !stderr.contains("Review the request in Plexi"),
            "{entry}: {stderr}"
        );
    }

    #[test]
    fn run_scope_changed_prints_the_resend_sentence_without_running() {
        assert_scope_changed(
            "run declared secret",
            "run_secrets",
            serde_json::json!({"status":"denied", "reason":"scope_changed", "error":RESEND}),
        );
    }

    #[test]
    fn bundle_denial_without_host_text_keeps_legacy_diagnostics() {
        for (body, expected) in [
            (
                r#"{"status":"denied"}"#,
                "run build: request denied (permission denied). Review the request in Plexi.",
            ),
            (
                r#"{"status":"denied","reason":"revoked"}"#,
                "run build: request denied (revoked). Review the request in Plexi.",
            ),
            (
                r#"{"status":"denied","reason":"scope_changed"}"#,
                "run build: request denied (scope_changed).",
            ),
        ] {
            let (output, _) = run_against_host("run declared secret", body, false);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.trim(), expected);
        }
    }

    #[test]
    fn secret_mutation_and_inventory_scope_changed_print_the_resend_sentence() {
        assert_scope_changed(
            "secret delete",
            "secret_delete",
            serde_json::json!({"status":"error", "error":RESEND}),
        );
        assert_scope_changed(
            "secret list",
            "pane_secret_list",
            serde_json::json!({"error_code":"permission_denied", "error":RESEND}),
        );
    }

    #[test]
    fn plugin_call_scope_changed_prints_the_resend_sentence() {
        assert_scope_changed(
            "plugin call",
            "call_plugin_tool",
            serde_json::json!({"ok":false, "error":format!("scope_changed: {RESEND}"),
                "error_code":null, "pending_request_id":null}),
        );
    }

    #[test]
    fn event_stream_publish_and_pane_wait_scope_changed_print_the_resend_sentence() {
        for (entry, request_type) in [
            ("events subscribe", "events_subscribe"),
            ("events declare", "events_declare"),
            ("pane wait", "pane_lifecycle_wait"),
        ] {
            assert_scope_changed(
                entry,
                request_type,
                serde_json::json!({"type":"error", "message":RESEND}),
            );
        }
    }

    #[test]
    fn dashboard_and_context_root_scope_changed_print_the_resend_sentence() {
        for (entry, request_type) in [
            ("dashboard list", "agents_dashboard"),
            ("dashboard open", "agents_dashboard"),
        ] {
            assert_scope_changed(
                entry,
                request_type,
                serde_json::json!({"ok":false, "error_code":"permission_denied", "error":RESEND}),
            );
        }
        assert_scope_changed(
            "dashboard follow",
            "command_view_follow",
            serde_json::json!({"type":"error", "ok":false, "error_code":"permission_denied",
                "error":RESEND, "message":RESEND}),
        );
        assert_scope_changed(
            "context set-root",
            "set_context_root",
            serde_json::json!({"error":RESEND}),
        );
    }

    #[test]
    fn pane_submit_scope_changed_reports_the_unknown_outcome() {
        let message = "scope_changed: pane 42's scope changed when it was republished (revision 3 -> 4). Check whether the original submit took effect before resending.";
        let body = serde_json::json!({"error":message, "error_code":"outcome_unknown"});
        let (output, _) = run_against_host("submit", &body.to_string(), false);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(stdout_of(&output), "", "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{stderr}");
    }
    refusal_test!(
        assistant_send_reports_refusal,
        "assistant send",
        REFUSAL,
        true
    );
    refusal_test!(
        notify_dismiss_reports_refusal,
        "notify dismiss",
        REFUSAL,
        false
    );
    refusal_test!(spawn_reports_coded_refusal, "spawn", REFUSAL, false);
    refusal_test!(
        json_reader_keeps_refusal_body,
        "pane tree json",
        REFUSAL,
        true
    );
    refusal_test!(
        context_new_json_keeps_refusal_body,
        "context new json",
        REFUSAL,
        true
    );
    refusal_test!(
        context_new_child_keeps_refusal_body,
        "context new child",
        REFUSAL,
        true
    );
    refusal_test!(
        dashboard_cancel_json_keeps_refusal_body,
        "dashboard cancel json",
        REFUSAL,
        true
    );

    #[test]
    fn notify_wait_accepts_a_whitespace_choice_key() {
        let (output, request) = run_against_host("notify choice", " ", false);
        assert_eq!(request["options"][0]["value"], " ");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(
            output.stdout.strip_prefix(b"\nrunning 1 test\n"),
            Some(&b""[..]),
            "{output:?}"
        );
    }

    #[test]
    fn submit_refusal_keeps_the_observed_input_line_on_stderr() {
        let (output, _) = run_against_host(
            "submit",
            r#"{"error":"submission not confirmed","input_line":["> fixture"]}"#,
            false,
        );
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("error: submission not confirmed\n  > fixture\n"),
            "{stderr}"
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture"));
    }

    #[test]
    fn public_dashboard_cancel_sends_cancel() {
        let (output, request) = run_against_host("dashboard cancel", r#"{"ok":true}"#, false);
        assert!(output.status.success(), "{output:?}");
        let request: plexi_protocol::HostRequest = serde_json::from_value(request).unwrap();
        let plexi_protocol::HostRequest::AgentsDashboard { op, payload, .. } = request else {
            panic!("expected a dashboard request");
        };
        assert_eq!(op, "cancel");
        assert_eq!(payload["run"], "run_fixture");
        assert!(std::path::Path::new(payload["workspace"].as_str().unwrap()).ends_with("workspace"));
    }
}
