//! `plexi events` — subscribe to plugin event streams from a terminal pane.
//!
//! The lowest-common-denominator agent transport: any process that can read
//! subprocess stdout can subscribe. Both subcommands open the host socket,
//! send one control line, and stream newline-delimited JSON back:
//!
//! - `subscribe` keeps the connection open and prints a `subscribed` ack line
//!   followed by one line per delivered event, until interrupted.
//! - `list` prints the plugins' declared streams once and exits.
//!
//! `declare` and `emit` are the publish side: they send one control line and
//! read a single `ok`/`error` reply. A first-time publish under a plugin-id
//! namespace the caller does not own prompts for host consent (broker `Ask`).
//!
//! The host identifies the caller from the socket; there is deliberately no
//! flag or field for the subscriber/emitter identity.

use super::reply::{HostReply, OutputMode};
use crate::platform::ipc::{self, IpcStream};
use crate::rpc::PollError;
use std::io::{BufRead, BufReader, Write};

/// Connect to the running host's command socket. Mirrors the connect/cleanup
/// behaviour of `send_to_socket`, but returns the live stream so the caller can
/// stream NDJSON responses back.
fn connect_socket() -> Result<IpcStream, i32> {
    let socket_path = match super::resolve_command_socket() {
        Some(path) => path,
        None => {
            eprintln!("{}", super::NO_COMMAND_SOCKET);
            return Err(1);
        }
    };
    match IpcStream::connect(&socket_path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            ipc::remove_stale_endpoint(&socket_path);
            eprintln!("error: Plexi is not responding (stale socket removed). Is Plexi running?");
            Err(1)
        }
        Err(e) => {
            eprintln!("error: could not connect to PLEXI_SOCKET {socket_path:?}: {e}");
            Err(1)
        }
    }
}

/// Connect to the host socket and write one control line + flush, logging the
/// sent type. Returns the live stream so the caller can read its reply (a
/// single line for publish, an open NDJSON stream for subscribe). Shared
/// prologue for [`stream_control_line`] and [`read_publish_reply`].
fn connect_and_send(payload: &serde_json::Value) -> Result<IpcStream, i32> {
    let mut stream = connect_socket()?;
    let line = format!("{payload}\n");
    if let Err(e) = stream.write_all(line.as_bytes()) {
        eprintln!("error: could not write to socket: {e}");
        return Err(1);
    }
    let _ = stream.flush();
    log::info!("events: sent control line type={}", payload["type"]);
    Ok(stream)
}

/// Send one control line and stream every NDJSON line the host returns to
/// stdout until the connection closes. Returns the process exit code.
pub(crate) fn stream_control_line(payload: serde_json::Value, mode: OutputMode) -> i32 {
    let stream = match connect_and_send(&payload) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let reader = BufReader::new(stream);
    let stdout = std::io::stdout();
    for line in reader.lines() {
        let reply = HostReply::decode(line.map_err(PollError::Unreadable));
        let line = match reply.payload_or_report("event stream", mode) {
            Ok(line) => line,
            Err(code) => return code,
        };
        let mut out = stdout.lock();
        if writeln!(out, "{line}").is_err() {
            return 0; // downstream consumer went away
        }
        let _ = out.flush();
    }
    0
}

/// `plexi events subscribe <plugin_id> <stream>` — stream deliveries as NDJSON.
pub fn events_subscribe_cli(
    plugin_id: &str,
    stream: Option<&str>,
    all: bool,
    payload: &str,
    trigger: &str,
    resource: Option<&str>,
) -> i32 {
    let event_names: Vec<String> = match (all, stream) {
        (true, _) => vec![],
        (false, Some(s)) => vec![s.to_string()],
        (false, None) => {
            eprintln!(
                "error: specify a stream name (e.g. `plexi events subscribe {plugin_id} probe.tick`) \
                 or pass --all to subscribe to every stream"
            );
            return 2;
        }
    };
    let payload_mode = payload_mode_json(payload);
    let trigger_mode = trigger_mode_json(trigger);
    let req = serde_json::json!({
        "type": "events_subscribe",
        "plugin_id": plugin_id,
        "event_names": event_names,
        "payload_mode": payload_mode,
        "trigger_mode": trigger_mode,
        "resource_id": resource,
    });
    stream_control_line(req, OutputMode::Text)
}

/// How long a publish reply may take before `declare` tells the caller it is
/// waiting on a consent prompt. Pre-granted publishes answer well inside it.
const CONSENT_NOTICE_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// A publish that may block on the host consent modal: after `notice_after`
/// without a reply, stderr names `what` is waiting and where to answer; after
/// `timeout` the CLI gives up with exit 2.
struct ConsentWait<'a> {
    what: &'a str,
    notice_after: std::time::Duration,
    timeout: std::time::Duration,
}

/// Read exactly one JSON reply line for a one-shot publish (`declare`,
/// `emit`), print a human-readable result, and return the exit code: 0 ok,
/// 1 host error or plumbing failure, 2 when `consent` is set and its timeout
/// passes with no answer.
fn read_publish_reply<W: Write, E: Write>(
    conn: IpcStream,
    consent: Option<ConsentWait<'_>>,
    out: &mut W,
    errors: &mut E,
) -> i32 {
    let first_wait = consent
        .as_ref()
        .map(|wait| wait.notice_after.min(wait.timeout));
    if let Err(e) = conn.set_read_timeout(first_wait) {
        let _ = writeln!(errors, "error: setting the publish reply deadline: {e}");
        return 1;
    }
    let started = std::time::Instant::now();
    let mut reader = BufReader::new(conn);
    let mut reply = String::new();
    let mut noticed = false;
    loop {
        match reader.read_line(&mut reply) {
            Ok(_) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                let Some(wait) = consent.as_ref() else {
                    let _ = writeln!(errors, "error: reading reply: {e}");
                    return 1;
                };
                let elapsed = started.elapsed();
                if elapsed >= wait.timeout {
                    log::info!(
                        "events: {} got no consent answer within {:?}",
                        wait.what,
                        wait.timeout
                    );
                    let _ = writeln!(
                        errors,
                        "error: no answer to the consent prompt for {} within {:.1}s (--timeout). \
                         The host keeps the prompt open; answering it later can still apply the request.",
                        wait.what,
                        wait.timeout.as_secs_f64()
                    );
                    return 2;
                }
                let remaining = wait.timeout - elapsed;
                if !noticed {
                    noticed = true;
                    log::info!(
                        "events: {} waiting on host consent, remaining={remaining:?}",
                        wait.what
                    );
                    let _ = writeln!(
                        errors,
                        "waiting: the host is asking whether to allow {}. Answer the consent \
                         prompt in the Plexi window; giving up in {:.0}s (--timeout).",
                        wait.what,
                        remaining.as_secs_f64().ceil()
                    );
                    let _ = errors.flush();
                }
                if let Err(e) = reader.get_ref().set_read_timeout(Some(remaining)) {
                    let _ = writeln!(errors, "error: setting the publish reply deadline: {e}");
                    return 1;
                }
            }
            Err(e) => {
                let _ = writeln!(errors, "error: reading reply: {e}");
                return 1;
            }
        }
    }
    let reply = match HostReply::decode(Ok(reply)) {
        HostReply::Payload(reply) => reply,
        HostReply::Refused(refusal) => {
            let _ = writeln!(errors, "{}", refusal.stderr_line());
            return 1;
        }
        HostReply::Transport(error) => {
            let _ = writeln!(errors, "error: {error}");
            return 1;
        }
    };
    match serde_json::from_str::<serde_json::Value>(&reply) {
        Ok(val) => {
            let _ = writeln!(out, "{}", val["detail"].as_str().unwrap_or(reply.trim()));
            0
        }
        Err(_) => {
            let _ = writeln!(errors, "error: host reply was not valid JSON: {reply}");
            1
        }
    }
}

/// `plexi events declare <plugin_id> <stream>` — register a stream schema.
///
/// A first declare under a namespace the caller does not own waits for the
/// host consent modal; `timeout_secs` bounds that wait (exit 2).
pub fn events_declare_cli(
    plugin_id: &str,
    stream: &str,
    schema: &str,
    description: Option<&str>,
    timeout_secs: f64,
) -> i32 {
    let Some(timeout) = std::time::Duration::try_from_secs_f64(timeout_secs)
        .ok()
        .filter(|timeout| !timeout.is_zero())
    else {
        eprintln!("error: --timeout must be a finite, positive number of seconds");
        return 1;
    };
    let schema_json: serde_json::Value = match serde_json::from_str(schema) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: --schema is not valid JSON: {e}");
            return 1;
        }
    };
    let mut decl = serde_json::json!({ "name": stream, "schema": schema_json });
    if let Some(d) = description {
        decl["description"] = serde_json::Value::String(d.to_string());
    }
    let req = serde_json::json!({
        "type": "events_declare",
        "plugin_id": plugin_id,
        "streams": [decl],
    });
    let conn = match connect_and_send(&req) {
        Ok(conn) => conn,
        Err(code) => return code,
    };
    let what = format!("declare stream {plugin_id}/{stream}");
    read_publish_reply(
        conn,
        Some(ConsentWait {
            what: &what,
            notice_after: CONSENT_NOTICE_AFTER,
            timeout,
        }),
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}

/// Arguments for `plexi events emit`, mirroring the `EventsCmd::Emit` fields.
pub struct EmitArgs<'a> {
    pub plugin_id: &'a str,
    pub event: &'a str,
    pub summary: &'a str,
    pub resource: &'a str,
    pub revision_after: &'a str,
    pub actor: &'a str,
    pub resource_scope: Option<&'a str>,
    pub payload: Option<&'a str>,
    pub state_ref: Option<&'a str>,
    pub revision_before: Option<&'a str>,
    pub rollback_token: Option<&'a str>,
    pub changed_resources: &'a [String],
}

/// `plexi events emit <plugin_id> <event>` — record + fan out one event.
pub fn events_emit_cli(args: EmitArgs) -> i32 {
    let payload_json = match args.payload {
        Some(p) => match serde_json::from_str::<serde_json::Value>(p) {
            Ok(v) => Some(v),
            Err(e) => {
                eprintln!("error: --payload is not valid JSON: {e}");
                return 2;
            }
        },
        None => None,
    };
    let req = serde_json::json!({
        "type": "events_emit",
        "plugin_id": args.plugin_id,
        "event": args.event,
        "actor": args.actor,
        "summary": args.summary,
        "resource_id": args.resource,
        "resource_scope": args.resource_scope,
        "revision_after": args.revision_after,
        "payload": payload_json,
        "state_ref": args.state_ref,
        "revision_before": args.revision_before,
        "rollback_token": args.rollback_token,
        "changed_resources": args.changed_resources,
    });
    let conn = match connect_and_send(&req) {
        Ok(conn) => conn,
        Err(code) => return code,
    };
    read_publish_reply(
        conn,
        None,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}

/// `plexi events list` — print declared streams once and exit.
pub fn events_list_cli(mode: OutputMode) -> i32 {
    let req = serde_json::json!({
        "type": "events_list",
        "json": mode.is_json(),
    });
    stream_control_line(req, mode)
}

/// `plexi events mcp-config` — print the host MCP server config block.
pub fn events_mcp_config_cli() -> i32 {
    match mcp_config_output(
        crate::release::feature_enabled(crate::release::ReleaseFeature::McpClient),
        std::env::var("PLEXI_HOST_MCP_PORT").ok(),
        std::env::var("PLEXI_HOST_MCP_TOKEN").ok(),
    ) {
        Ok(config) => {
            println!("{config}");
            log::info!("events: printed host MCP config");
            0
        }
        Err(message) => {
            eprintln!("error: {message}");
            1
        }
    }
}

/// Build the host MCP client config, or the error to print.
///
/// Fails closed on `mcp_client_enabled == false` *before* the port/token are
/// inspected, so the endpoint and bearer token can never appear in either
/// output stream on a channel without the MCP client feature.
fn mcp_config_output(
    mcp_client_enabled: bool,
    port: Option<String>,
    token: Option<String>,
) -> Result<String, String> {
    if !mcp_client_enabled {
        return Err(crate::release::feature_unavailable_message(
            crate::release::ReleaseFeature::McpClient,
        ));
    }
    let (port, token) = match (port, token) {
        (Some(p), Some(t)) if !p.is_empty() && !t.is_empty() => (p, t),
        _ => {
            return Err(
                "PLEXI_HOST_MCP_PORT / PLEXI_HOST_MCP_TOKEN not set — run this inside a \
                 Plexi terminal pane on a build with the host MCP server"
                    .to_string(),
            );
        }
    };
    let config = serde_json::json!({
        "mcpServers": {
            "plexi-host": {
                "type": "http",
                "url": format!("http://127.0.0.1:{port}/mcp"),
                "headers": { "Authorization": format!("Bearer {token}") }
            }
        }
    });
    serde_json::to_string_pretty(&config)
        .map_err(|e| format!("could not serialize MCP config: {e}"))
}

/// Map the CLI `--payload` value to the wire `PayloadMode` (snake_case serde).
fn payload_mode_json(s: &str) -> &'static str {
    match s {
        "off" => "off",
        "summary" => "summary",
        "state-ref" => "state_ref",
        _ => "full",
    }
}

/// Map the CLI `--trigger` value to the wire `TriggerMode` (snake_case serde).
fn trigger_mode_json(s: &str) -> &'static str {
    match s {
        "never" => "never",
        "ambient" => "ambient",
        "ask" => "ask",
        _ => "conversation",
    }
}

/// Consume lifecycle records without leaking subscription acks to stdout.
fn consume_lifecycle<R: BufRead, W: Write, E: Write>(
    reader: R,
    output: &mut W,
    errors: &mut E,
    wait: bool,
) -> i32 {
    for line in reader.lines() {
        let line = match HostReply::decode(line.map_err(PollError::Unreadable)) {
            HostReply::Payload(line) => line,
            HostReply::Refused(refusal) => {
                let _ = writeln!(errors, "{}", refusal.stderr_line());
                return 1;
            }
            HostReply::Transport(error) => {
                let _ = writeln!(errors, "error: {error}");
                return 1;
            }
        };
        let value: serde_json::Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(error) => {
                let _ = writeln!(errors, "error: invalid lifecycle reply: {error}");
                return 1;
            }
        };
        match value["type"].as_str() {
            Some("subscribed") if !wait => {}
            Some("event") => {
                if let Err(error) = writeln!(output, "{value}").and_then(|()| output.flush()) {
                    let _ = writeln!(errors, "error: writing lifecycle output: {error}");
                    return 1;
                }
                if wait {
                    return 0;
                }
            }
            Some("timeout") if wait => {
                let _ = writeln!(errors, "pane wait timed out");
                return 2;
            }
            _ => {
                let _ = writeln!(errors, "error: unexpected lifecycle reply");
                return 1;
            }
        }
    }
    let _ = writeln!(errors, "error: host closed the lifecycle connection");
    1
}

pub fn pane_lifecycle_wait_cli(pane: u64, predicate: &str, timeout: f64) -> i32 {
    if !matches!(predicate, "idle" | "blocked" | "exited") || !timeout.is_finite() || timeout <= 0.0
    {
        eprintln!(
            "error: --until must be idle, blocked, or exited; --timeout must be finite and positive"
        );
        return 1;
    }
    let Some(client_timeout) = std::time::Duration::try_from_secs_f64(timeout)
        .ok()
        .and_then(|value| value.checked_add(std::time::Duration::from_secs(5)))
    else {
        eprintln!("error: timeout is too large");
        return 1;
    };
    lifecycle_request(
        serde_json::json!({"type":"pane_lifecycle_wait", "pane_id":pane,
        "until":predicate, "timeout":timeout}),
        Some(client_timeout),
    )
}

pub fn pane_lifecycle_follow_cli(pane: Option<u64>) -> i32 {
    lifecycle_request(
        serde_json::json!({"type":"pane_lifecycle_follow", "pane_id":pane}),
        None,
    )
}

fn lifecycle_request(request: serde_json::Value, timeout: Option<std::time::Duration>) -> i32 {
    let stream = match connect_and_send(&request) {
        Ok(stream) => stream,
        Err(code) => return code,
    };
    if let Err(error) = stream.set_read_timeout(timeout) {
        eprintln!("error: setting lifecycle response deadline: {error}");
        return 1;
    }
    // SIGINT exits the CLI and closes this socket. The host's connection owner
    // also observes EOF on cancellation and cleans up an idle subscription.
    consume_lifecycle(
        BufReader::new(stream),
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
        timeout.is_some(),
    )
}

#[cfg(test)]
mod declare_consent_wait_tests {
    use super::{read_publish_reply, ConsentWait};
    use crate::platform::ipc::{IpcListener, IpcStream};
    use std::io::{BufRead, BufReader, Write};
    use std::time::{Duration, Instant};

    /// A fake host that accepts one connection, reads the control line, writes
    /// `reply` (if any), then holds the connection open until released, the
    /// way the real host holds it while its consent modal is unanswered.
    struct FakeHost {
        conn: IpcStream,
        release: std::sync::mpsc::Sender<()>,
        host: std::thread::JoinHandle<()>,
        _dir: tempfile::TempDir,
    }

    fn fake_host(reply: Option<&'static str>) -> FakeHost {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        let endpoint = dir.path().join("consent.sock");
        #[cfg(windows)]
        let endpoint = std::path::PathBuf::from(format!(
            r"\\.\pipe\plexi-consent-test-{}",
            uuid::Uuid::new_v4()
        ));
        let listener = IpcListener::bind(&endpoint).expect("bind fake host");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let host = std::thread::spawn(move || {
            let stream = listener
                .incoming()
                .next()
                .expect("one connection")
                .expect("accept");
            let mut writer = stream.try_clone().expect("clone");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("read control line");
            if let Some(reply) = reply {
                writeln!(writer, "{reply}").expect("write reply");
                writer.flush().expect("flush reply");
            }
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        let mut conn = IpcStream::connect(&endpoint).expect("connect to fake host");
        conn.write_all(b"{\"type\":\"events_declare\"}\n")
            .expect("send control line");
        conn.flush().expect("flush control line");
        FakeHost {
            conn,
            release: release_tx,
            host,
            _dir: dir,
        }
    }

    /// Stint 1124: an unanswered consent prompt must not block `declare`
    /// forever. It says on stderr what it waits for and where to answer, then
    /// exits 2 once `--timeout` passes.
    #[test]
    fn declare_unanswered_consent_exits_2_within_timeout_and_says_why() {
        let FakeHost {
            conn,
            release,
            host,
            _dir,
        } = fake_host(None);
        let timeout = Duration::from_millis(400);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let started = Instant::now();
        let code = read_publish_reply(
            conn,
            Some(ConsentWait {
                what: "stream probe/task.done",
                notice_after: Duration::from_millis(100),
                timeout,
            }),
            &mut out,
            &mut err,
        );
        let elapsed = started.elapsed();
        let _ = release.send(());
        host.join().expect("fake host");

        let err = String::from_utf8(err).expect("utf8 stderr");
        assert_eq!(code, 2, "unanswered consent must exit 2; stderr={err}");
        assert!(
            elapsed >= timeout && elapsed < Duration::from_secs(5),
            "must give up at --timeout, took {elapsed:?}"
        );
        assert!(
            err.contains("stream probe/task.done")
                && err.contains("consent prompt")
                && err.contains("Plexi window")
                && err.contains("--timeout"),
            "stderr must name what it waits for and where to answer: {err}"
        );
        assert!(out.is_empty(), "stdout carries only the payload");
    }

    /// A prompt answer prints the host's detail and exits 0 with no waiting
    /// notice, so pre-granted declares stay quiet.
    #[test]
    fn declare_prompt_reply_prints_detail_without_waiting_notice() {
        let FakeHost {
            conn,
            release,
            host,
            _dir,
        } = fake_host(Some(r#"{"type":"ok","detail":"declared"}"#));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = read_publish_reply(
            conn,
            Some(ConsentWait {
                what: "stream probe/task.done",
                notice_after: Duration::from_secs(2),
                timeout: Duration::from_secs(5),
            }),
            &mut out,
            &mut err,
        );
        let _ = release.send(());
        host.join().expect("fake host");

        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(out).expect("utf8"), "declared\n");
        assert!(err.is_empty(), "no notice for a prompt answer");
    }
}

#[cfg(test)]
mod pane_consumer_output_tests {
    use super::consume_lifecycle;
    #[test]
    fn pane_consumer_broken_stdout_exits_with_plumbing_error() {
        struct Broken;
        impl std::io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut errors = Vec::new();
        assert_eq!(
            consume_lifecycle(
                b"{\"type\":\"event\"}\n".as_slice(),
                &mut Broken,
                &mut errors,
                false
            ),
            1
        );
        assert!(String::from_utf8(errors)
            .unwrap()
            .contains("writing lifecycle output"));
    }

    #[test]
    fn lifecycle_stream_reports_a_coded_refusal() {
        let reply = br#"{"error_code":"permission_denied","error":"pane inaccessible"}"#;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        assert_eq!(
            consume_lifecycle(&reply[..], &mut stdout, &mut stderr, true),
            1
        );
        assert!(stdout.is_empty());
        assert_eq!(stderr, b"error: permission_denied: pane inaccessible\n");
    }

    #[test]
    fn pane_consumer_exit_codes_and_stdout_are_branchable() {
        for (input, wait, expected, stdout) in [
            ("{\"type\":\"timeout\"}\n", true, 2, false),
            (
                "{\"type\":\"error\",\"message\":\"denied\"}\n",
                true,
                1,
                false,
            ),
            (
                "{\"type\":\"event\",\"payload\":{\"kind\":\"exited\",\"status\":\"unknown\"}}\n",
                true,
                0,
                true,
            ),
            ("{\"type\":\"subscribed\"}\n", false, 1, false),
            ("bad json\n", true, 1, false),
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(
                consume_lifecycle(input.as_bytes(), &mut out, &mut err, wait),
                expected
            );
            assert_eq!(!out.is_empty(), stdout);
        }
    }

    #[test]
    fn mcp_config_never_leaks_endpoint_or_token_off_channel() {
        use super::mcp_config_output;
        // McpClient is off by default on every channel.
        for channel in [None, Some("main"), Some("rc-010"), Some("client")] {
            let _channel = channel.map(crate::config::set_test_channel);
            let enabled =
                crate::release::feature_enabled(crate::release::ReleaseFeature::McpClient);
            let err = mcp_config_output(enabled, Some("54321".into()), Some("s3cret-token".into()))
                .expect_err("gate must refuse");
            assert!(!err.contains("http://"), "{channel:?}: {err}");
            assert!(!err.contains("Bearer"), "{channel:?}: {err}");
            assert!(!err.contains("54321"), "{channel:?}: {err}");
            assert!(!err.contains("s3cret-token"), "{channel:?}: {err}");
        }
    }

    #[test]
    fn mcp_config_gate_fires_before_env_is_inspected() {
        use super::mcp_config_output;
        // Missing env on a gated channel reports the gate, not "not set".
        let err = mcp_config_output(false, None, None).unwrap_err();
        assert!(err.contains("mcp_client is an experiment"), "{err}");
        assert!(!err.contains("PLEXI_HOST_MCP_PORT"), "{err}");
    }

    #[test]
    fn mcp_config_prints_when_the_experiment_is_on() {
        use super::mcp_config_output;
        use crate::release::ReleaseFeature;
        let _on = crate::release::set_test_experiments(&[ReleaseFeature::McpClient]);
        for channel in [Some("alpha"), Some("beta"), Some("pr-2259"), None] {
            let _channel = channel.map(crate::config::set_test_channel);
            let enabled = crate::release::feature_enabled(ReleaseFeature::McpClient);
            let out = mcp_config_output(enabled, Some("54321".into()), Some("tok".into()))
                .expect("enabled channel prints config");
            assert!(out.contains("http://127.0.0.1:54321/mcp"));
            assert!(out.contains("Bearer tok"));
        }
        assert!(mcp_config_output(true, None, Some("tok".into())).is_err());
    }
}

#[cfg(test)]
mod outside_refusal_tests {
    use super::consume_lifecycle;

    /// Stint 1840: the host's one refusal frame for an outside caller prints
    /// its message and exits 1, for wait and follow alike.
    #[test]
    fn the_refusal_frame_prints_its_message_and_exits_1() {
        let frame = "{\"type\":\"error\",\"message\":\"pane wait and pane events are for callers inside a Plexi pane\"}\n";
        for wait in [true, false] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = consume_lifecycle(frame.as_bytes(), &mut out, &mut err, wait);
            assert_eq!(code, 1);
            assert!(out.is_empty());
            let err = String::from_utf8(err).unwrap();
            assert!(err.contains("inside a Plexi pane"), "{err}");
        }
    }
}
