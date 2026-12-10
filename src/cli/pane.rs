use super::reply::{HostReply, OutputMode};
use super::{print_json_output, print_tip, send_to_socket};

pub fn pane_set_title_cli(pane_id: Option<u64>, name: &str) -> i32 {
    let resolved_pane_id = match current_pane_id(pane_id, "pane name") {
        Ok(id) => id,
        Err(code) => return code,
    };
    log::info!(
        "pane_set_title:cli: pane_id={resolved_pane_id} name_chars={}",
        name.chars().count()
    );
    send_to_socket(serde_json::json!({
        "type": "set_pane_title",
        "pane_id": resolved_pane_id,
        "name": name,
    }))
}

const PANE_ID_FIX_HINT: &str =
    "Run this inside a Plexi pane or pass a pane id (see 'plexi pane list').";

/// The one current-pane rule: an explicit id wins, else `PLEXI_PANE_ID`, else an
/// error naming the variable and the fix. Never falls back to the focused pane.
/// `env` is the raw value of `PLEXI_PANE_ID` (`None` when unset).
pub(crate) fn pick_current_pane(explicit: Option<u64>, env: Option<&str>) -> Result<u64, String> {
    if let Some(id) = explicit {
        return Ok(id);
    }
    match env {
        None => Err(format!(
            "no pane id given and PLEXI_PANE_ID is not set. {PANE_ID_FIX_HINT}"
        )),
        Some(raw) => raw.trim().parse::<u64>().map_err(|_| {
            format!("PLEXI_PANE_ID is not a valid pane id: {raw:?}. {PANE_ID_FIX_HINT}")
        }),
    }
}

/// Resolve the pane a self-targeting command acts on (see [`pick_current_pane`]).
/// `command` is only used for the info log when the id came from the environment.
pub fn current_pane_id(explicit: Option<u64>, command: &str) -> Result<u64, i32> {
    let env = std::env::var_os("PLEXI_PANE_ID").map(|v| v.to_string_lossy().into_owned());
    match pick_current_pane(explicit, env.as_deref()) {
        Ok(id) => {
            if explicit.is_none() {
                log::info!("{command}:cli: pane id defaulted from PLEXI_PANE_ID pane_id={id}");
            }
            Ok(id)
        }
        Err(message) => {
            log::warn!("{command}:cli: {message}");
            eprintln!("error: {message}");
            Err(1)
        }
    }
}

/// Terse success ack for `pane slot write`, printed to stdout with other CLI payloads.
fn slot_write_ack(name: &str, bytes: usize, append: bool) -> String {
    let verb = if append { "+<-" } else { "<-" };
    format!("slot {name:?} {verb} {bytes} bytes")
}

/// `plexi pane slot write <name> [content] [pane_id]`
pub fn pane_slot_write_cli(
    name: &str,
    content: Option<&str>,
    append: bool,
    replace: bool,
    pane_id: Option<u64>,
    mode: OutputMode,
) -> i32 {
    if name.trim().is_empty() {
        eprintln!("error: slot name empty");
        return 1;
    }
    let resolved_pane_id = match current_pane_id(pane_id, "pane slot write") {
        Ok(id) => id,
        Err(code) => return code,
    };
    let mut bytes = Vec::new();
    if let Some(content) = content {
        bytes.extend_from_slice(content.as_bytes());
    } else {
        use std::io::Read as _;
        if let Err(e) = std::io::stdin().read_to_end(&mut bytes) {
            eprintln!("error: could not read stdin: {e}");
            return 1;
        }
    }
    log::info!(
        "pane_slot_write:cli: pane_id={resolved_pane_id} slot={name:?} bytes={} append={append} replace={replace}",
        bytes.len()
    );
    if let Err(code) = super::request(
        serde_json::json!({
            "type": "slot_write",
            "pane_id": resolved_pane_id,
            "slot_name": name,
            "content": bytes,
            "append": append,
            "replace": replace,
        }),
        "pane-slot-write-response",
        "pane slot write",
        mode,
    ) {
        return code;
    }
    println!("{}", slot_write_ack(name, bytes.len(), append));
    0
}

/// `plexi pane slot read <name> [pane_id]`
pub fn pane_slot_read_cli(name: &str, pane_id: Option<u64>) -> i32 {
    let resolved_pane_id = match current_pane_id(pane_id, "pane slot read") {
        Ok(id) => id,
        Err(code) => return code,
    };
    log::info!("pane_slot_read:cli: pane_id={resolved_pane_id} slot={name:?}");
    let response_file = match super::send_request(
        serde_json::json!({
            "type": "slot_read",
            "pane_id": resolved_pane_id,
            "slot_name": name,
        }),
        "pane-slot-read-response",
        "pane slot read",
    ) {
        Ok(response_file) => response_file,
        Err(code) => return code,
    };
    let reply = HostReply::decode_slot(super::reply::poll_slot(
        &response_file,
        Some(crate::rpc::DEFAULT_TIMEOUT),
    ));
    let content = match reply.payload_or_report("pane slot read", OutputMode::Text) {
        Ok(content) => content,
        Err(code) => return code,
    };
    use std::io::Write as _;
    if let Err(e) = std::io::stdout().write_all(&content) {
        eprintln!("error: could not write stdout: {e}");
        return 1;
    }
    0
}

/// Margin the CLI adds to the caller's `--timeout` before giving up on the
/// response file. The host expires the wait at exactly `--timeout` and writes
/// a typed reply, so this window only has to outlast that write — the caller
/// then branches on the host's reason, never on a client-side stall.
const SLOT_WAIT_REPLY_MARGIN: std::time::Duration = std::time::Duration::from_secs(5);

fn slot_wait_payload(
    reply: Result<crate::rpc::SlotReply, crate::rpc::PollError>,
    label: &str,
) -> Result<Vec<u8>, i32> {
    match HostReply::decode_slot(reply) {
        HostReply::Refused(refusal) if refusal.timed_out => {
            refusal.report(OutputMode::Text);
            Err(2)
        }
        outcome => outcome.payload_or_report(label, OutputMode::Text),
    }
}

/// `plexi pane slot wait <name> [pane_id] --until <PATTERN> [--timeout <SECS>]`
pub fn pane_slot_wait_cli(name: &str, pane_id: Option<u64>, until: &str, timeout: f64) -> i32 {
    if !timeout.is_finite()
        || !(0.0..=crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS).contains(&timeout)
    {
        eprintln!(
            "error: --timeout must be a non-negative number of seconds at most {}, got {timeout}",
            crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS
        );
        return 1;
    }
    let resolved_pane_id = match current_pane_id(pane_id, "pane slot wait") {
        Ok(id) => id,
        Err(code) => return code,
    };
    log::info!(
        "pane_slot_wait:cli: pane_id={resolved_pane_id} slot={name:?} until={until:?} timeout={timeout}"
    );
    let response_file = match super::send_request(
        serde_json::json!({
            "type": "slot_wait",
            "pane_id": resolved_pane_id,
            "slot_name": name,
            "pattern": until,
            "timeout_secs": timeout,
        }),
        "pane-slot-wait-response",
        "pane slot wait",
    ) {
        Ok(response_file) => response_file,
        Err(code) => return code,
    };
    let deadline = std::time::Duration::from_secs_f64(timeout) + SLOT_WAIT_REPLY_MARGIN;
    let content = match slot_wait_payload(
        super::reply::poll_slot(&response_file, Some(deadline)),
        "pane slot wait",
    ) {
        Ok(content) => content,
        Err(code) => return code,
    };
    use std::io::Write as _;
    if let Err(e) = std::io::stdout().write_all(&content) {
        eprintln!("error: could not write stdout: {e}");
        return 1;
    }
    0
}

/// `plexi pane slot list [pane_id]`
pub fn pane_slot_list_cli(pane_id: Option<u64>, mode: OutputMode) -> i32 {
    let resolved_pane_id = match current_pane_id(pane_id, "pane slot list") {
        Ok(id) => id,
        Err(code) => return code,
    };
    log::info!("pane_slot_list:cli: pane_id={resolved_pane_id}");
    let content = match super::request(
        serde_json::json!({
            "type": "slot_list",
            "pane_id": resolved_pane_id,
        }),
        "pane-slot-list-response",
        "pane slot list",
        mode,
    ) {
        Ok(content) => content,
        Err(code) => return code,
    };
    print_json_output(&content)
}

/// `plexi pane slot delete <name> [pane_id]`
pub fn pane_slot_delete_cli(name: &str, pane_id: Option<u64>, mode: OutputMode) -> i32 {
    let resolved_pane_id = match current_pane_id(pane_id, "pane slot delete") {
        Ok(id) => id,
        Err(code) => return code,
    };
    log::info!("pane_slot_delete:cli: pane_id={resolved_pane_id} slot={name:?}");
    if let Err(code) = super::request(
        serde_json::json!({
            "type": "slot_delete",
            "pane_id": resolved_pane_id,
            "slot_name": name,
        }),
        "pane-slot-delete-response",
        "pane slot delete",
        mode,
    ) {
        return code;
    }
    0
}

/// `plexi pane message send <pane_id> <payload> [--submit]`
pub fn pane_message_send_cli(pane_id: u64, payload: &str, submit: bool, mode: OutputMode) -> i32 {
    log::info!(
        "pane_message_send:cli: pane_id={pane_id} bytes={} submit={submit}",
        payload.len()
    );
    match super::request(
        serde_json::json!({
            "type": "pane_message_send",
            "pane_id": pane_id,
            "payload": payload,
            "submit": submit,
        }),
        "pane-message-send-response",
        "pane message send",
        mode,
    ) {
        Ok(content) => print_json_output(&content),
        Err(code) => code,
    }
}

/// `plexi pane message recv [pane_id] [--wait] [--timeout <SECS>]`
pub fn pane_message_recv_cli(pane_id: Option<u64>, wait: bool, timeout: f64) -> i32 {
    if !timeout.is_finite()
        || !(0.0..=crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS).contains(&timeout)
    {
        eprintln!(
            "error: --timeout must be a non-negative number of seconds at most {}, got {timeout}",
            crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS
        );
        return 1;
    }
    let resolved_pane_id = match current_pane_id(pane_id, "pane message recv") {
        Ok(id) => id,
        Err(code) => return code,
    };
    log::info!("pane_message_recv:cli: pane_id={resolved_pane_id} wait={wait} timeout={timeout}");
    let response_file = match super::send_request(
        serde_json::json!({
            "type": "pane_message_recv",
            "pane_id": resolved_pane_id,
            "wait": wait,
            "timeout_secs": timeout,
        }),
        "pane-message-recv-response",
        "pane message recv",
    ) {
        Ok(response_file) => response_file,
        Err(code) => return code,
    };
    let deadline = if wait {
        std::time::Duration::from_secs_f64(timeout) + SLOT_WAIT_REPLY_MARGIN
    } else {
        crate::rpc::DEFAULT_TIMEOUT
    };
    match slot_wait_payload(
        super::reply::poll_slot(&response_file, Some(deadline)),
        "pane message recv",
    ) {
        Ok(content) => print_json_output(&String::from_utf8_lossy(&content)),
        Err(code) => code,
    }
}

/// Outcome of `plexi pane result <id>` / `plexi pane result read <id>`.
///
/// Distinguishes:
/// - `Validated`: committed JSON object (exit 0, printed to stdout) and its turn
/// - `NoResultYet`: no result written yet or `--wait` timed out (exit 2, empty stdout)
/// - `InvalidResult`: last write was rejected as malformed/schema-violating and not yet corrected (exit 1, empty stdout)
/// - `Failed`: plumbing or usage error (exit 1, empty stdout)
#[derive(Debug, PartialEq)]
pub enum PaneResultReadOutcome {
    Validated { turn: u64, result: serde_json::Value },
    NoResultYet { error_code: String, message: String },
    InvalidResult { error_code: String, message: String },
    Failed(String),
}

impl PaneResultReadOutcome {
    pub fn exit_code(&self) -> i32 {
        match self {
            PaneResultReadOutcome::Validated { .. } => 0,
            PaneResultReadOutcome::NoResultYet { .. } => 2,
            PaneResultReadOutcome::InvalidResult { .. } | PaneResultReadOutcome::Failed(_) => 1,
        }
    }
}

/// Pure mapper for `pane_result_read` replies.
pub fn pane_result_read_outcome(
    reply: Result<crate::rpc::SlotReply, crate::rpc::PollError>,
) -> PaneResultReadOutcome {
    match HostReply::decode_slot(reply) {
        HostReply::Payload(content) => {
            match serde_json::from_slice::<serde_json::Value>(&content) {
                Ok(reply) if reply["turn"].is_u64() && reply.get("result").is_some() => {
                    PaneResultReadOutcome::Validated {
                        turn: reply["turn"].as_u64().unwrap_or_default(),
                        result: reply["result"].clone(),
                    }
                }
                _ => PaneResultReadOutcome::Failed(format!(
                    "host sent a pane result reply without turn and result: {}",
                    String::from_utf8_lossy(&content)
                )),
            }
        }
        HostReply::Refused(refusal) => {
            let formatted = refusal.coded_reason();
            let error_code = refusal.code.as_deref().unwrap_or("");
            let timed_out = refusal.timed_out;
            if error_code == "no_result_yet" || error_code == "timeout" || timed_out {
                let code = if !error_code.is_empty() {
                    error_code.to_string()
                } else {
                    "timeout".to_string()
                };
                PaneResultReadOutcome::NoResultYet {
                    error_code: code,
                    message: formatted,
                }
            } else if error_code == "invalid_result" {
                PaneResultReadOutcome::InvalidResult {
                    error_code: "invalid_result".to_string(),
                    message: formatted,
                }
            } else if let Some(output) = refusal.fields["unvalidated_output"]
                .as_object()
                .and_then(|output| output.get("unvalidated_text").or_else(|| output.get("text")))
                .and_then(serde_json::Value::as_str)
            {
                // Diagnostics for the person or agent reading the failure; stdout stays empty.
                PaneResultReadOutcome::Failed(format!(
                    "{formatted}\nfinal output (unvalidated):\n{output}"
                ))
            } else {
                PaneResultReadOutcome::Failed(formatted)
            }
        }
        HostReply::Transport(crate::rpc::PollError::TimedOut) => PaneResultReadOutcome::Failed(
            "no response from host within the pane result wait window — the host may not be running"
                .to_string(),
        ),
        HostReply::Transport(e) => {
            PaneResultReadOutcome::Failed(super::reply::transport_reason(&e))
        }
    }
}

/// `plexi pane result [pane_id] [--wait] [--timeout <SECS>] [--turn <N>]`
pub fn pane_result_read_cli(
    pane_id: Option<u64>,
    wait: bool,
    timeout: f64,
    turn: Option<usize>,
) -> i32 {
    if !timeout.is_finite()
        || !(0.0..=crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS).contains(&timeout)
    {
        eprintln!(
            "error: --timeout must be a non-negative number of seconds at most {}, got {timeout}",
            crate::app::pane_wait::MAX_WAIT_TIMEOUT_SECS
        );
        return 1;
    }
    let resolved_pane_id = match current_pane_id(pane_id, "pane result") {
        Ok(id) => id,
        Err(code) => return code,
    };
    log::info!(
        "pane_result_read:cli: pane_id={resolved_pane_id} wait={wait} timeout={timeout} turn={turn:?}"
    );
    let response_file = match super::send_request(
        serde_json::json!({
            "type": "pane_result_read",
            "pane_id": resolved_pane_id,
            "wait": wait,
            "timeout_secs": timeout,
            "turn": turn,
        }),
        "pane-result-read-response",
        "pane result",
    ) {
        Ok(response_file) => response_file,
        Err(code) => return code,
    };
    let deadline = if wait {
        std::time::Duration::from_secs_f64(timeout) + SLOT_WAIT_REPLY_MARGIN
    } else {
        crate::rpc::DEFAULT_TIMEOUT
    };
    let outcome =
        pane_result_read_outcome(super::reply::poll_slot(&response_file, Some(deadline)));
    match &outcome {
        PaneResultReadOutcome::Validated { turn, result } => {
            eprintln!("turn {turn}");
            return print_json_output(&result.to_string());
        }
        PaneResultReadOutcome::NoResultYet { message, .. }
        | PaneResultReadOutcome::InvalidResult { message, .. }
        | PaneResultReadOutcome::Failed(message) => {
            eprintln!("error: {message}");
        }
    }
    outcome.exit_code()
}

/// `plexi pane list`
///
/// Sends a `list_panes` command to PLEXI_SOCKET. The host writes a JSON array
/// to a response file; this function polls for it and prints it to stdout.
/// Returns 0 on success, 1 on error.
pub fn pane_layout_cli(mode: OutputMode) -> i32 {
    log::info!("pane_layout:cli: requesting workspace snapshot");
    match super::request(
        serde_json::json!({"type":"workspace_snapshot"}),
        "pane-layout-response",
        "pane layout",
        mode,
    ) {
        Ok(content) => print_json_output(&content),
        Err(code) => code,
    }
}

pub fn pane_list_cli(context: Option<u64>, current: bool) -> i32 {
    let context_id: Option<u64> = if current {
        let raw = match std::env::var("PLEXI_CONTEXT_ID") {
            Ok(v) => v,
            Err(_) => {
                eprintln!(
                    "error: PLEXI_CONTEXT_ID is not set — run this inside a Plexi terminal pane"
                );
                return 1;
            }
        };
        match raw.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => {
                eprintln!("error: PLEXI_CONTEXT_ID is not a valid number: {raw}");
                return 1;
            }
        }
    } else {
        context
    };

    let mut payload = serde_json::json!({
        "type": "list_panes",
    });
    if let Some(cid) = context_id {
        payload["context_id"] = serde_json::json!(cid);
    }

    log::info!("pane_list:cli: sending via socket context_id={context_id:?}");

    match super::request(payload, "pane-list-response", "pane list", OutputMode::Json) {
        Ok(content) => print_json_output(&content),
        Err(code) => code,
    }
}

/// Format a flat `list_panes` JSON array as a `pstree` / `ps --forest` parent-child session
/// provenance tree (or nested JSON forest when `json == true`).
pub fn format_pane_tree(panes: &[serde_json::Value], json: bool) -> String {
    let known_ids: std::collections::HashSet<u64> = panes
        .iter()
        .filter_map(|p| p.get("id").and_then(|v| v.as_u64()))
        .collect();
    let mut children_by_parent: std::collections::BTreeMap<u64, Vec<&serde_json::Value>> =
        std::collections::BTreeMap::new();
    let mut roots: Vec<&serde_json::Value> = Vec::new();
    for p in panes {
        let parent_id = p
            .get("parent_pane_id")
            .and_then(|v| v.as_u64())
            .filter(|pid| known_ids.contains(pid));
        if let Some(pid) = parent_id {
            children_by_parent.entry(pid).or_default().push(p);
        } else {
            roots.push(p);
        }
    }

    if json {
        fn build_node(
            pane: &serde_json::Value,
            children_by_parent: &std::collections::BTreeMap<u64, Vec<&serde_json::Value>>,
        ) -> serde_json::Value {
            let id = pane.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            let kids = children_by_parent
                .get(&id)
                .map(|list| {
                    list.iter()
                        .map(|c| build_node(c, children_by_parent))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let mut obj = pane.clone();
            if let Some(map) = obj.as_object_mut() {
                map.insert("children".to_string(), serde_json::Value::Array(kids));
            }
            obj
        }
        let forest: Vec<serde_json::Value> = roots
            .iter()
            .map(|r| build_node(r, &children_by_parent))
            .collect();
        return serde_json::to_string_pretty(&forest).unwrap_or_else(|_| "[]".to_string());
    }

    fn format_node_line(pane: &serde_json::Value) -> String {
        let id = pane.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        let name = pane
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                pane.get("title")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("pane");
        let role = pane
            .get("agent_role")
            .and_then(|v| v.as_str())
            .or_else(|| pane.get("agent").and_then(|v| v.as_str()));
        let state = pane.get("agent_state").and_then(|v| v.as_str());
        let spawned_by = pane
            .get("spawned_by")
            .and_then(|v| v.as_str())
            .unwrap_or("human");
        let waiting = pane
            .get("pending_child_results_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let role_part = match (role, state) {
            (Some(r), Some(s)) => format!("agent:{r} [{s}] "),
            (Some(r), None) => format!("agent:{r} "),
            (None, Some(s)) => format!("[{s}] "),
            (None, None) => String::new(),
        };
        let waiting_part = if waiting == 1 {
            " · 1 result waiting".to_string()
        } else if waiting > 1 {
            format!(" · {waiting} results waiting")
        } else {
            String::new()
        };
        format!("#{id} {role_part}\"{name}\" (spawned by {spawned_by}){waiting_part}")
    }

    fn walk(
        pane: &serde_json::Value,
        prefix: &str,
        branch: &str,
        children_by_parent: &std::collections::BTreeMap<u64, Vec<&serde_json::Value>>,
        lines: &mut Vec<String>,
    ) {
        let id = pane.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        lines.push(format!("{prefix}{branch}{}", format_node_line(pane)));
        if let Some(kids) = children_by_parent.get(&id) {
            let child_prefix = if branch.is_empty() {
                String::new()
            } else if branch == "├── " {
                format!("{prefix}│   ")
            } else {
                format!("{prefix}    ")
            };
            for (idx, child) in kids.iter().enumerate() {
                let is_last = idx + 1 == kids.len();
                let child_branch = if is_last { "└── " } else { "├── " };
                walk(
                    child,
                    &child_prefix,
                    child_branch,
                    children_by_parent,
                    lines,
                );
            }
        }
    }

    let mut lines = Vec::new();
    for root in roots {
        walk(root, "", "", &children_by_parent, &mut lines);
    }
    lines.join("\n")
}

/// `plexi pane tree [--context [ID]] [--json]`
pub fn pane_tree_cli(context: Option<u64>, current: bool, mode: OutputMode) -> i32 {
    let context_id: Option<u64> = if current {
        let raw = match std::env::var("PLEXI_CONTEXT_ID") {
            Ok(v) => v,
            Err(_) => {
                eprintln!(
                    "error: PLEXI_CONTEXT_ID is not set — run this inside a Plexi terminal pane"
                );
                return 1;
            }
        };
        match raw.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => {
                eprintln!("error: PLEXI_CONTEXT_ID is not a valid number: {raw}");
                return 1;
            }
        }
    } else {
        context
    };

    let mut payload = serde_json::json!({
        "type": "list_panes",
    });
    if let Some(cid) = context_id {
        payload["context_id"] = serde_json::json!(cid);
    }

    let content = match super::request(payload, "pane-tree-response", "pane tree", mode) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let panes: Vec<serde_json::Value> = match serde_json::from_str(&content) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: invalid pane list response: {e}");
            return 1;
        }
    };
    println!("{}", format_pane_tree(&panes, mode.is_json()));
    0
}

/// `plexi pane self`
///
/// Prints the current pane ID (just the number) to stdout. Reads PLEXI_PANE_ID.
/// No JSON, no socket round-trip — pure env-var lookup for agent callers.
pub fn pane_self_cli() -> i32 {
    let pane_id_str = match std::env::var("PLEXI_PANE_ID") {
        Ok(v) => v,
        Err(_) => {
            eprintln!("error: PLEXI_PANE_ID is not set — run this inside a Plexi terminal pane");
            return 1;
        }
    };
    match pane_id_str.parse::<u64>() {
        Ok(id) => {
            log::info!("pane_self:cli: pane_id={id}");
            println!("{id}");
            0
        }
        Err(_) => {
            eprintln!("error: PLEXI_PANE_ID is not a valid number: {pane_id_str}");
            1
        }
    }
}

/// `plexi pane info [--previous [N]]`
///
/// Sends a `get_pane_info` or `get_previous_pane_info` command to PLEXI_SOCKET.
/// When `steps` is `Some(n)`, walks back N steps in focus history.
/// Merges in client-side fields (socket, channel) and pretty-prints the result
/// as JSON. Returns 0 on success, 1 on error.
pub fn pane_info_cli(pane_id: Option<u64>, previous: Option<u64>, mode: OutputMode) -> i32 {
    let socket_path = match super::resolve_command_socket() {
        Some(path) => path,
        None => {
            eprintln!("{}", super::NO_COMMAND_SOCKET);
            return 1;
        }
    };

    let payload = if let Some(steps) = previous {
        log::info!("pane_info:cli: previous steps={steps}");
        serde_json::json!({
            "type": "get_previous_pane_info",
            "steps": steps,
        })
    } else {
        let pane_id = match current_pane_id(pane_id, "pane info") {
            Ok(id) => id,
            Err(code) => return code,
        };
        log::info!("pane_info:cli: pane_id={pane_id}");
        serde_json::json!({
            "type": "get_pane_info",
            "pane_id": pane_id,
        })
    };

    let content = match super::request(payload, "pane-info-response", "pane info", mode) {
        Ok(content) => content,
        Err(code) => return code,
    };
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&content) {
        let mut obj = v;
        obj["socket"] = serde_json::Value::String(socket_path.to_string_lossy().into_owned());
        let channel = crate::config::build_channel().unwrap_or_else(|| "main".to_string());
        obj["channel"] = serde_json::Value::String(channel);
        match serde_json::to_string(&obj) {
            Ok(json_str) => print_json_output(&json_str),
            Err(e) => {
                eprintln!("error: could not serialize response: {e}");
                1
            }
        }
    } else {
        eprintln!("error: invalid JSON from host: {content}");
        1
    }
}

/// `plexi pane focus <pane_id>`
///
/// Sends a `focus_pane` command to PLEXI_SOCKET. Fire-and-forget.
/// Returns 0 on success, 1 on error.
pub fn pane_focus_cli(pane_id: u64) -> i32 {
    send_to_socket(serde_json::json!({
        "type": "focus_pane",
        "pane_id": pane_id,
    }))
}

/// Map a host `close_pane` JSON reply onto `(stdout_line, stderr_line, exit_code)`.
///
/// When the closed pane owned a `--worktree` checkout that was dirty or ahead,
/// the host retains the worktree and includes `"worktree": {"action": "retained", "path": "...", "reason": "..."}`
/// in the reply; the CLI surfaces the retained path on stdout.
pub fn close_pane_outcome(response: &str) -> (Option<String>, Option<String>, i32) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(response) else {
        return (
            None,
            Some(format!("error: invalid JSON from host: {response}")),
            1,
        );
    };
    if let Some(wt) = v.get("worktree") {
        if wt.get("action").and_then(|a| a.as_str()) == Some("retained") {
            let path = wt.get("path").and_then(|p| p.as_str()).unwrap_or("");
            let reason = wt
                .get("reason")
                .and_then(|r| r.as_str())
                .unwrap_or("dirty_or_ahead");
            return (
                Some(format!("retained worktree: {path} ({reason})")),
                None,
                0,
            );
        }
    }
    (None, None, 0)
}

/// The text and exit code for the host's `move_pane_into_context` reply.
fn pane_move_outcome(content: &str, mode: OutputMode) -> (String, i32) {
    if mode.is_json() {
        return (content.trim().to_string(), 0);
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(content) else {
        return (format!("error: invalid JSON from host: {content}"), 1);
    };
    (
        format!(
            "moved pane {} into context {} ({})",
            v["pane_id"],
            v["context"].as_str().unwrap_or("?"),
            v["context_id"]
        ),
        0,
    )
}

/// `plexi pane move <pane_id> --into <context_id>`
///
/// Moves one existing pane into an existing direct child context. The host
/// answers with the destination, or a refusal naming what is wrong.
pub fn pane_move_cli(pane_id: u64, context_id: u64, mode: OutputMode) -> i32 {
    log::info!("pane_move:cli: pane_id={pane_id} context_id={context_id}");
    let payload = serde_json::json!({
        "type": "move_pane_into_context",
        "pane_id": pane_id,
        "context_id": context_id,
    });
    let content = match super::request(payload, "move-pane-response", "pane move", mode) {
        Ok(content) => content,
        Err(code) => return code,
    };
    let (text, code) = pane_move_outcome(&content, mode);
    if code == 0 {
        println!("{text}");
    } else {
        eprintln!("{text}");
    }
    code
}

/// `plexi pane close <pane_id>`
///
/// Sends a `close_pane` command to PLEXI_SOCKET. When closing another pane,
/// waits for the host's response so any retained `--worktree` path is reported
/// on stdout. When a pane closes itself (`PLEXI_PANE_ID == pane_id`), sends
/// fire-and-forget so the CLI exits cleanly before the PTY receives SIGHUP
/// (the host still reclaims or retains the worktree on close).
pub fn pane_close_cli(pane_id: u64, mode: OutputMode) -> i32 {
    let self_pane = std::env::var("PLEXI_PANE_ID")
        .ok()
        .and_then(|s| s.parse::<u64>().ok());
    if self_pane == Some(pane_id) {
        return send_to_socket(serde_json::json!({
            "type": "close_pane",
            "pane_id": pane_id,
        }));
    }
    let payload = serde_json::json!({
        "type": "close_pane",
        "pane_id": pane_id,
    });
    let content = match super::request(payload, "close-pane-response", "pane close", mode) {
        Ok(content) => content,
        Err(code) => return code,
    };
    let (stdout, stderr, code) = close_pane_outcome(&content);
    if let Some(err) = stderr {
        eprintln!("{err}");
    }
    if let Some(out) = stdout {
        println!("{out}");
    }
    code
}

/// `plexi pane send <pane_id> <text>`
///
/// Writes text to a terminal pane's PTY stdin, or focuses a view pane and
/// injects one egui text-input event through the production render path.
/// Polls a response file to surface errors (e.g. pane not found) to the caller.
/// Returns 0 on success, 1 on error.
pub fn pane_send_cli(pane_id: u64, text: &str, submit: bool, paste: bool) -> i32 {
    pane_send_with_operation_cli(pane_id, text, submit, paste, None)
}

pub fn pane_send_with_operation_cli(
    pane_id: u64,
    text: &str,
    submit: bool,
    paste: bool,
    operation_id: Option<&str>,
) -> i32 {
    let generated_operation_id = operation_id.is_none();
    let operation_id = operation_id
        .map(str::to_owned)
        .unwrap_or_else(|| format!("pane-send-{}", uuid::Uuid::new_v4()));
    log::info!(
        "pane_send:cli: pane_id={pane_id} len={} submit={submit} paste={paste}",
        text.len()
    );
    let payload = serde_json::json!({
        "type": "send_to_pane",
        "pane_id": pane_id,
        "text": text,
        "submit": submit,
        "paste": paste,
        "operation_id": operation_id,
        "generated_operation_id": generated_operation_id,
    });
    let reply = match super::request_reply(
        payload,
        "send-to-pane-response",
        "pane send",
        SUBMIT_REPLY_WINDOW,
    ) {
        Ok(reply) => reply,
        Err(code) => {
            eprintln!(
                "pane send outcome unknown; reconcile operation {operation_id} before retrying"
            );
            return code;
        }
    };
    if let HostReply::Refused(refusal) = reply {
        let code = refusal.report(OutputMode::Text);
        if submit {
            for line in refusal.fields["input_line"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
            {
                eprintln!("  {line}");
            }
        }
        return code;
    }
    let transport_failed = matches!(reply, HostReply::Transport(_));
    let content = match reply.payload_or_report("pane send", OutputMode::Text) {
        Ok(content) => content,
        Err(code) => {
            if transport_failed {
                eprintln!(
                    "pane send outcome unknown; reconcile operation {operation_id} before retrying"
                );
            }
            return code;
        }
    };
    if submit {
        return report_submit(&content);
    }
    report_duplicate_pane_send(&content);
    0
}

fn report_duplicate_pane_send(content: &str) {
    if serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .and_then(|value| value.get("duplicate").and_then(serde_json::Value::as_bool))
        == Some(true)
    {
        eprintln!("pane send: this operation was already completed; no text was sent");
    }
}

pub fn pane_heartbeat_cli(
    pane_id: u64,
    every: Option<&str>,
    text: Option<&str>,
    while_idle_only: Option<bool>,
    off: bool,
    mode: OutputMode,
) -> i32 {
    let every_ms = match every.map(parse_heartbeat_duration) {
        Some(Ok(duration)) => Some(duration.as_millis() as u64),
        Some(Err(error)) => {
            eprintln!("error: invalid --every: {error}");
            return 1;
        }
        None => None,
    };
    match super::request(
        serde_json::json!({"type":"pane_heartbeat", "pane_id":pane_id, "every_ms":every_ms, "text":text, "while_idle_only":while_idle_only, "off":off}),
        "pane-heartbeat-response",
        "pane heartbeat",
        mode,
    ) {
        Ok(content) => print_json_output(&content),
        Err(code) => code,
    }
}

fn parse_heartbeat_duration(value: &str) -> Result<std::time::Duration, String> {
    let (number, suffix) = value
        .trim()
        .chars()
        .position(|c| !c.is_ascii_digit())
        .map_or((value.trim(), "s"), |index| value.trim().split_at(index));
    let number: u64 = number
        .parse()
        .map_err(|_| "expected a positive integer followed by ms, s, m, or h".to_string())?;
    let duration = match suffix {
        "ms" => std::time::Duration::from_millis(number),
        "s" => std::time::Duration::from_secs(number),
        "m" => std::time::Duration::from_secs(number.saturating_mul(60)),
        "h" => std::time::Duration::from_secs(number.saturating_mul(3600)),
        _ => return Err("expected ms, s, m, or h".to_string()),
    };
    (!duration.is_zero())
        .then_some(duration)
        .ok_or_else(|| "must be greater than zero".to_string())
}

/// Client-side poll window for `pane send --submit`. Strictly above the host's
/// own settle + confirm + retry-confirm ceiling.
// The host can spend 20 seconds on approval and then up to 15 seconds on
// submit confirmation. Leave room for the typed host result to arrive.
const SUBMIT_REPLY_WINDOW: std::time::Duration = std::time::Duration::from_secs(40);

fn report_submit(content: &str) -> i32 {
    report_duplicate_pane_send(content);
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(content) {
        if super::reply::acknowledged(&value) {
            if value["retried"] == true {
                print_tip(
                    "the prompt was still parked as a collapsed paste; a second Enter submitted it",
                );
            }
            return 0;
        }
    }
    eprintln!("error: submission not confirmed");
    1
}

/// `plexi pane key <pane_id> <key>`
///
/// Sends `key_pane` command to PLEXI_SOCKET. Waits for response.
/// Returns 0 on success, 1 on error.
pub fn pane_key_cli(pane_id: u64, key: &str, mode: OutputMode) -> i32 {
    log::info!(
        "pane_key:cli: pane_id={pane_id} key={key:?} key_chars={}",
        key.chars().count()
    );
    let content = match super::request(
        serde_json::json!({
            "type": "key_pane",
            "pane_id": pane_id,
            "key": key,
        }),
        "pane-key-response",
        "pane key",
        mode,
    ) {
        Ok(content) => content,
        Err(code) => return code,
    };
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&content) {
        if super::reply::acknowledged(&v) {
            // Native view panes report whether the plugin's key handler consumed
            // the key — surface a miss so driving agents don't assume the
            // key acted.
            if let Some(d) = v.get("disposition").and_then(|v| v.as_str()) {
                match d {
                    "consumed" => {}
                    // Routed into the focused text surface's real input
                    // queue; egui applies it next frame, so consumption is
                    // not knowable here — but this is the success path, not
                    // a miss.
                    "text_input" | "text_input_escape" => eprintln!(
                        "note: key routed to the pane's focused text \
                         surface (applied next frame)"
                    ),
                    _ => eprintln!(
                        "note: key delivered but not consumed by the plugin \
                         (disposition: {d})"
                    ),
                }
            }
            return 0;
        }
    }
    0
}

pub fn pane_drop_cli(pane_id: u64, path_or_url: &str, mode: OutputMode) -> i32 {
    let content = match super::request(
        serde_json::json!({
            "type": "drop_file",
            "pane_id": pane_id,
            "path_or_url": path_or_url,
        }),
        "pane-drop-response",
        "pane drop",
        mode,
    ) {
        Ok(content) => content,
        Err(code) => return code,
    };
    print_json_output(&content)
}

/// Send a `click_pane`/`click_pane_node` request and report the host's answer,
/// shared by the pixel, node-targeted, and drag `plexi pane click` variants.
/// Returns 0 on success, 1 on error.
fn click_request(payload: serde_json::Value, prefix: &str, mode: OutputMode) -> i32 {
    super::request(payload, prefix, "pane click", mode).map_or_else(|code| code, |_| 0)
}

/// `plexi pane click <pane_id> <x> <y> [--button left]`
///
/// Sends `click_pane` command to PLEXI_SOCKET. Waits for response.
/// Returns 0 on success, 1 on error.
pub fn pane_click_cli(pane_id: u64, x: f32, y: f32, button: &str, mode: OutputMode) -> i32 {
    log::info!("pane_click:cli: pane_id={pane_id} x={x} y={y} button={button}");
    click_request(
        serde_json::json!({
            "type": "click_pane",
            "pane_id": pane_id,
            "x": x,
            "y": y,
            "button": button,
        }),
        "pane-click-response",
        mode,
    )
}

/// `plexi pane click <pane_id> --node <ref>`
///
/// Sends `click_pane_node` command to PLEXI_SOCKET. Waits for response.
/// Returns 0 once the host delivered the activation, 1 on any refusal.
pub fn pane_click_node_cli(pane_id: u64, node_ref: &str, mode: OutputMode) -> i32 {
    log::info!("pane_click_node:cli: pane_id={pane_id} node_ref={node_ref}");
    click_request(
        serde_json::json!({
            "type": "click_pane_node",
            "pane_id": pane_id,
            "node_ref": node_ref,
        }),
        "pane-click-node-response",
        mode,
    )
}

/// Parse a `"x,y"` pane-pixel coordinate pair from a CLI flag value.
fn parse_pane_coords(flag: &str, value: &str) -> Result<[f32; 2], String> {
    let parts: Vec<&str> = value.split(',').map(str::trim).collect();
    let [x, y] = parts.as_slice() else {
        return Err(format!("--{flag} must be \"x,y\" (got {value:?})"));
    };
    match (x.parse::<f32>(), y.parse::<f32>()) {
        (Ok(x), Ok(y)) => Ok([x, y]),
        _ => Err(format!("--{flag} must be numeric \"x,y\" (got {value:?})")),
    }
}

pub(crate) struct PaneDragEndpoint<'a> {
    pub coords: Option<&'a str>,
    pub node: Option<&'a str>,
}

/// `plexi pane drag <pane_id> --from x,y --to x,y [--steps N] [--button left]`
/// (or `--from-node`/`--to-node` with node refs from `plexi pane state`).
///
/// Sends `drag_pane` to PLEXI_SOCKET; the host queues a press → moves →
/// release schedule through the production input path and acks once queued.
/// Returns 0 on success, 1 on error.
pub fn pane_drag_cli(
    pane_id: u64,
    from: PaneDragEndpoint<'_>,
    to: PaneDragEndpoint<'_>,
    steps: u32,
    button: &str,
    mode: OutputMode,
) -> i32 {
    let parse = |flag: &str, value: Option<&str>| -> Result<Option<[f32; 2]>, String> {
        value.map(|v| parse_pane_coords(flag, v)).transpose()
    };
    let (from_node, to_node) = (from.node, to.node);
    let (from, to) = match (parse("from", from.coords), parse("to", to.coords)) {
        (Ok(f), Ok(t)) => (f, t),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if from.is_none() && from_node.is_none() {
        eprintln!("error: pane drag requires --from x,y or --from-node <ref>");
        return 2;
    }
    if to.is_none() && to_node.is_none() {
        eprintln!("error: pane drag requires --to x,y or --to-node <ref>");
        return 2;
    }
    log::info!(
        "pane_drag:cli: pane_id={pane_id} from={from:?} from_node={from_node:?} to={to:?} \
         to_node={to_node:?} steps={steps} button={button}"
    );
    click_request(
        serde_json::json!({
            "type": "drag_pane",
            "pane_id": pane_id,
            "from": from,
            "from_node": from_node,
            "to": to,
            "to_node": to_node,
            "steps": steps,
            "button": button,
        }),
        "pane-drag-response",
        mode,
    )
}

/// `plexi pane capture [--lines N] [pane_id]`
///
/// Reads the last N lines from a pane's PTY scrollback buffer and prints a JSON array
/// of strings to stdout. If `pane_id` is omitted, defaults to PLEXI_PANE_ID.
/// Returns 0 on success, 1 on error.
pub fn pane_capture_cli(
    pane_id: Option<u64>,
    lines: usize,
    full_output: bool,
    from_cursor: Option<u64>,
    plain: bool,
    mode: OutputMode,
) -> i32 {
    let resolved_pane_id = match current_pane_id(pane_id, "pane capture") {
        Ok(id) => id,
        Err(code) => return code,
    };

    log::info!(
        "pane_capture:cli: pane_id={resolved_pane_id} lines={lines} full_output={full_output} from_cursor={from_cursor:?} plain={plain}"
    );

    let mut req = serde_json::json!({
        "type": "capture_pane",
        "pane_id": resolved_pane_id,
        "lines": lines,
        "full_output": full_output,
    });
    if let Some(cursor) = from_cursor {
        req["from_cursor"] = serde_json::Value::Number(serde_json::Number::from(cursor));
    }

    let content = match super::request(req, "pane-capture-response", "pane capture", mode) {
        Ok(content) => content,
        Err(code) => return code,
    };
    let parsed = match parse_capture_reply(&content) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("error: {error}");
            return 1;
        }
    };
    // The cursor is metadata, so it always stays off stdout. In `--plain`
    // mode stdout is exactly the raw line stream; default JSON is unchanged.
    eprintln!("cursor={}", parsed.cursor);
    if plain {
        print!("{}", plain_capture_body(&parsed.lines));
        return 0;
    }
    print_json_output(&content)
}

#[derive(serde::Deserialize)]
struct CaptureReply {
    lines: Vec<String>,
    cursor: u64,
}

fn parse_capture_reply(content: &str) -> Result<CaptureReply, String> {
    let value: serde_json::Value = serde_json::from_str(content)
        .map_err(|error| format!("invalid pane capture response: {error}"))?;
    serde_json::from_value(value).map_err(|error| format!("invalid pane capture response: {error}"))
}

fn plain_capture_body(lines: &[String]) -> String {
    let mut body = String::new();
    for line in lines {
        body.push_str(line);
        body.push('\n');
    }
    body
}

/// `plexi pane status <id>`
pub fn pane_status_cli(pane_id: u64, mode: OutputMode) -> i32 {
    log::info!("pane_status:cli: pane_id={pane_id}");
    let content = match super::request(
        serde_json::json!({
            "type": "pane_status",
            "pane_id": pane_id,
        }),
        "pane-status-response",
        "pane status",
        mode,
    ) {
        Ok(content) => content,
        Err(code) => return code,
    };
    if let Err(error) = validate_status_reply(&content) {
        eprintln!("error: {error}");
        return 1;
    }
    print_json_output(&content)
}

fn validate_status_reply(content: &str) -> Result<(), String> {
    let value: serde_json::Value = serde_json::from_str(content)
        .map_err(|error| format!("invalid pane status response: {error}"))?;
    for field in [
        "verdict",
        "confidence",
        "agent_state",
        "status_bar",
        "status_bar_truncated",
        "last_buffer_line",
    ] {
        if value.get(field).is_none() {
            return Err(format!("invalid pane status response: missing {field}"));
        }
    }
    Ok(())
}

/// `plexi pane state <id> [--stale-after <secs>]`
///
/// Sends a `get_pane_state` command to PLEXI_SOCKET. For view panes, the host
/// writes a JSON object containing a versioned normalized `semantic` tree.
/// Process plugins also retain the compatible `frame` RenderCommand array.
/// For terminal panes, returns a simple status object. Every response also
/// carries `claimed_state` (the pane's agent-authored `status` slot) and
/// `observed_state` (host-derived liveness), always together — see
/// `HostRequest::GetPaneState`. Returns 0 on success, 1 on error.
pub fn pane_state_cli(
    pane_id: u64,
    stale_after_secs: Option<u64>,
    capture_lines: Option<usize>,
    mode: OutputMode,
) -> i32 {
    log::info!("pane_state:cli: pane_id={pane_id} stale_after_secs={stale_after_secs:?} capture_lines={capture_lines:?}");

    let mut payload = serde_json::json!({
        "type": "get_pane_state",
        "pane_id": pane_id,
        "stale_after_secs": stale_after_secs,
    });
    if let Some(lines) = capture_lines {
        payload["capture_lines"] = lines.into();
    }
    let content = match super::request(
        payload,
        "pane-state-response",
        "pane state",
        mode,
    ) {
        Ok(content) => content,
        Err(code) => return code,
    };
    print_json_output(&content)
}

/// `plexi open <type_id> [args...] [--layout=X]`
///
/// When called from inside a Plexi pane (PLEXI_SOCKET is set), sends a
/// spawn_pane command directly via the socket — channel-agnostic, works on
/// alpha, beta, main, and PR builds without caring which binary is on PATH.
///
/// `plexi open github:owner/repo` — clone and run ephemerally, without installing.
///
/// Clones to a channel-scoped cache dir and sends a path-based spawn_pane,
/// passing the user's workspace root so plugin state is scoped correctly.
pub(super) fn open_github_ephemeral(
    source: &str,
    layout: Option<&str>,
    from_pane_id: Option<u64>,
    cwd: Option<&str>,
) -> i32 {
    let rest = source.strip_prefix("github:").unwrap_or(source);
    let parts: Vec<&str> = rest.splitn(2, '/').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        eprintln!("error: invalid github source '{source}'; expected 'github:owner/repo'");
        return 1;
    }
    let owner = parts[0];
    let repo = parts[1].trim_end_matches(".git");
    // Third-party installs are off (stint 1398): refuse before any cache is
    // created, reused or cloned.
    if let Err(refusal) = crate::host::plugin_admission::admit_install_source(
        crate::host::plugin_admission::InstallSource::Git(source),
    ) {
        eprintln!("error: {refusal}");
        return 1;
    }

    let cache_dir = crate::config::config_dir()
        .join("github-cache")
        .join(owner)
        .join(repo);

    // Ensure the parent directory exists before cloning.
    if let Some(parent) = cache_dir.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!(
                "error: could not create cache directory {}: {e}",
                parent.display()
            );
            return 1;
        }
    }

    if !cache_dir.exists() {
        let url = format!("https://github.com/{owner}/{repo}.git");
        log::info!(
            "open_github_ephemeral: cloning {url} → {}",
            cache_dir.display()
        );
        eprintln!("Cloning github:{owner}/{repo}...");
        // A network clone; the limit only stops a hung one.
        const CLONE_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);
        if let Err(error) = plexi_distribution::bounded::git(crate::host::env::helper("git"))
            .args(["clone", "--depth=1"])
            .arg(&url)
            .arg(&cache_dir)
            .run(&format!("git clone {url}"), CLONE_LIMIT)
        {
            let message = plexi_distribution::bounded::git_error(&error);
            log::warn!("open_github_ephemeral: {message}");
            eprintln!("error: {message}");
            return 1;
        }
    } else {
        log::info!(
            "open_github_ephemeral: reusing cache at {}",
            cache_dir.display()
        );
    }

    // Resolve workspace root from the provided cwd, falling back to current_dir.
    let start_dir = cwd
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let workspace_root: Option<String> = start_dir
        .as_deref()
        .and_then(crate::app::registry::resolve_workspace_root)
        .map(|p| p.to_string_lossy().into_owned());

    let abs_path = cache_dir.to_string_lossy().into_owned();
    log::info!(
        "open_github_ephemeral: launching from {abs_path} workspace_root={workspace_root:?}"
    );

    if super::command_socket_available() {
        let mut payload = serde_json::json!({
            "type": "spawn_pane",
            "type_id": "",
            "path": abs_path,
            "layout": layout,
        });
        if let Some(pid) = from_pane_id {
            payload["from_pane_id"] = serde_json::Value::Number(pid.into());
        }
        if let Some(ref ws) = workspace_root {
            payload["workspace_root"] = serde_json::Value::String(ws.clone());
        }
        if let Some(cwd_str) = cwd {
            payload["cwd"] = serde_json::Value::String(cwd_str.to_string());
        }
        log::info!("open_github_ephemeral: sending via socket");
        let response_file = match super::send_request(payload, "spawn-pane-response", "pane") {
            Ok(response_file) => response_file,
            Err(code) => return code,
        };
        return super::open::wait_for_response(&response_file);
    }

    // Fallback: spawn-queue (outside a Plexi pane). Only queue when a host is
    // actually servicing this channel — never park a spawn into the void
    // (stint 0532).
    if let Err(code) = crate::cli::require_spawn_servicing_host("open github") {
        return code;
    }
    let mut queue_payload = serde_json::json!({
        "type_id": "",
        "path": abs_path,
        "layout": layout,
    });
    if let Some(ref ws) = workspace_root {
        queue_payload["workspace_root"] = serde_json::Value::String(ws.clone());
    }
    if let Some(cwd_str) = cwd {
        queue_payload["cwd"] = serde_json::Value::String(cwd_str.to_string());
    }
    log::info!("open_github_ephemeral: queued path={abs_path}");
    match crate::cli::queue_spawn(
        queue_payload,
        "open github",
        &format!("open github:{owner}/{repo}"),
    ) {
        Ok(_) => 0,
        Err(code) => code,
    }
}

#[cfg(test)]
mod github_open_tests {
    use super::*;

    /// Stint 1398: third-party off covers `plexi open github:owner/repo`.
    /// The source is refused before any cache is created, reused or cloned.
    #[test]
    fn github_open_is_refused_before_any_cache_or_clone() {
        // No inherited host socket: a regression must not reach a real host.
        let _env = crate::cli::test_env::socket_env_guard();
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        // A cache already present would be reused without a clone; it must
        // not be reused either.
        let cached = profile.path().join("github-cache/someone/cached");
        std::fs::create_dir_all(&cached).unwrap();
        let logs = crate::testing::test_log::capture();
        assert_eq!(
            open_github_ephemeral("github:someone/cached", None, None, None),
            1
        );
        let lines = logs.records();
        assert!(
            !lines.iter().any(|(_, line)| line.contains("reusing cache")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|(_, line)| line.contains("install refused")),
            "{lines:?}"
        );

        assert_eq!(
            open_github_ephemeral("github:someone/fresh", None, None, None),
            1
        );
        assert!(
            !profile.path().join("github-cache/someone/fresh").exists(),
            "no cache directory is created"
        );
    }
}

#[cfg(test)]
mod slot_write_tests {
    use super::*;

    #[test]
    fn ack_replace_reports_byte_count() {
        assert_eq!(
            slot_write_ack("status", 4, false),
            "slot \"status\" <- 4 bytes"
        );
    }

    #[test]
    fn ack_append_uses_append_arrow() {
        assert_eq!(
            slot_write_ack("status", 12, true),
            "slot \"status\" +<- 12 bytes"
        );
    }

    #[test]
    fn empty_slot_name_exits_nonzero() {
        // Must fail before any socket contact — no PLEXI_PANE_ID needed.
        assert_eq!(
            pane_slot_write_cli("", Some("x"), false, true, Some(7), OutputMode::Text),
            1
        );
        assert_eq!(
            pane_slot_write_cli("   ", Some("x"), false, true, Some(7), OutputMode::Text),
            1
        );
    }
}

#[cfg(test)]
mod capture_and_status_tests {
    use super::*;
    use crate::cli::test_env::socket_env_guard;
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::net::UnixListener;

    fn capture_payload_and_answer(
        response: serde_json::Value,
        run_cli: impl FnOnce() -> i32,
    ) -> (i32, serde_json::Value) {
        let env = socket_env_guard();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("notify.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind socket");
        env.set(&socket_path);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut line = String::new();
            BufReader::new(&stream)
                .read_line(&mut line)
                .expect("read payload");
            let payload: serde_json::Value = serde_json::from_str(&line).expect("payload json");
            crate::cli::test_env::hold_reply_stream(&payload, stream);
            crate::rpc::write_json_response(
                payload["response_file"].as_str().expect("response_file"),
                response,
            );
            tx.send(payload).ok();
        });
        let code = run_cli();
        let payload = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("listener never received payload");
        handle.join().expect("listener thread");
        (code, payload)
    }

    #[test]
    fn plain_body_is_only_raw_lines() {
        let lines = vec!["alpha".to_string(), String::new(), "{not json}".to_string()];
        assert_eq!(plain_capture_body(&lines), "alpha\n\n{not json}\n");
        assert!(!plain_capture_body(&lines).contains(r#""lines""#));
    }

    #[test]
    fn capture_plain_composes_with_from_cursor_in_one_request() {
        let (code, payload) = capture_payload_and_answer(
            serde_json::json!({
                "lines": ["delta-one", "delta-two"],
                "cursor": 44,
                "missed": false,
            }),
            || pane_capture_cli(Some(42), 50, false, Some(39), true, OutputMode::Text),
        );
        assert_eq!(code, 0);
        assert_eq!(payload["type"], "capture_pane");
        assert_eq!(payload["pane_id"], 42);
        assert_eq!(payload["from_cursor"], 39);
        assert_eq!(payload["full_output"], false);
    }

    #[test]
    fn capture_host_error_exits_one() {
        let (code, _) =
            capture_payload_and_answer(serde_json::json!({"error": "pane 42 not found"}), || {
                pane_capture_cli(Some(42), 50, false, None, true, OutputMode::Text)
            });
        assert_eq!(code, 1);
    }

    #[test]
    fn status_payload_and_success_shape_match_contract() {
        let (code, payload) = capture_payload_and_answer(
            serde_json::json!({
                "verdict": "working",
                "confidence": "high",
                "agent_state": "working",
                "detail": null,
                "status_bar": "esc to interrupt",
                "status_bar_truncated": false,
                "last_buffer_line": "⏺ Bash(cargo test)",
            }),
            || pane_status_cli(42, OutputMode::Text),
        );
        assert_eq!(code, 0);
        assert_eq!(payload["type"], "pane_status");
        assert_eq!(payload["pane_id"], 42);
    }

    #[test]
    fn status_host_and_malformed_errors_exit_one() {
        let (host_error, _) =
            capture_payload_and_answer(serde_json::json!({"error": "pane 42 not found"}), || {
                pane_status_cli(42, OutputMode::Text)
            });
        assert_eq!(host_error, 1);
        assert!(validate_status_reply("{}")
            .expect_err("missing fields")
            .contains("missing verdict"));
    }
}

/// `pane slot wait`'s exit codes are its contract: a caller branches on 0 /
/// 2 / 1 alone, so every reply shape is pinned to one of them here.
#[cfg(test)]
mod slot_wait_tests {
    use super::*;
    use crate::rpc::{PollError, SlotReply};

    #[test]
    fn oversized_timeout_exits_one_before_socket_contact() {
        // Finite values beyond Duration's range would panic in
        // Duration::from_secs_f64 — the bound check must fire first.
        assert_eq!(pane_slot_wait_cli("status", Some(7), "ready", 1e308), 1);
    }

    #[test]
    fn raw_slot_bytes_are_opaque() {
        let data = br#"{"ok":false,"error":"user slot data"}"#.to_vec();
        assert_eq!(
            slot_wait_payload(Ok(SlotReply::Data(data.clone())), "slot wait"),
            Ok(data)
        );
    }

    #[test]
    fn only_host_timeout_exits_two() {
        let body = br#"{"ok":false,"timeout":true,"error":"timed out waiting for slot"}"#;
        assert_eq!(
            slot_wait_payload(Ok(SlotReply::Err(body.to_vec())), "slot wait"),
            Err(2)
        );
        assert_eq!(
            slot_wait_payload(Err(PollError::TimedOut), "slot wait"),
            Err(1)
        );
    }

    #[test]
    fn negative_timeout_exits_one_before_any_socket_contact() {
        assert_eq!(pane_slot_wait_cli("status", Some(7), "ready", -1.0), 1);
        assert_eq!(pane_slot_wait_cli("status", Some(7), "ready", f64::NAN), 1);
    }
}

/// `pane send --submit`'s exit code is its contract: a caller branches on
/// 0 (typed and confirmed) versus non-zero (typed, unconfirmed) alone, so every
/// reply shape the host can produce is pinned to one of them here.
#[cfg(test)]
mod submit_tests {
    use super::*;
    use crate::cli::test_env::socket_env_guard;
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::net::UnixListener;

    #[test]
    fn submit_requires_an_explicit_acknowledgement() {
        assert_eq!(report_submit(r#"{"ok":true,"retried":false}"#), 0);
        assert_eq!(report_submit(r#"{"ok":true,"retried":true}"#), 0);
        assert_eq!(report_submit("not json"), 1);
        assert_eq!(report_submit("{}"), 1);
    }

    /// The flag has to reach the host, and the plain verb has to keep sending
    /// the absence of it — the host branches on this field alone.
    #[test]
    fn submit_flag_lands_in_the_host_payload() {
        for (submit, paste, operation_id) in [
            (true, false, None),
            (false, false, None),
            (false, true, None),
            (false, false, Some("explicit-id")),
        ] {
            let env = socket_env_guard();
            let dir = tempfile::tempdir().expect("tempdir");
            let socket_path = dir.path().join("notify.sock");
            let listener = UnixListener::bind(&socket_path).expect("bind socket");
            env.set(&socket_path);

            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let (stream, _) = listener.accept().expect("accept");
                let mut line = String::new();
                BufReader::new(&stream)
                    .read_line(&mut line)
                    .expect("read payload");
                let payload: serde_json::Value = serde_json::from_str(&line).expect("payload json");
                crate::cli::test_env::hold_reply_stream(&payload, stream);
                // Answer as the host would, so the CLI does not sit on its poll
                // window: this test is about the request, not the wait.
                crate::rpc::write_json_response(
                    payload["response_file"].as_str().expect("response_file"),
                    serde_json::json!({ "ok": true, "retried": false }),
                );
                tx.send(payload).ok();
            });

            let code = pane_send_with_operation_cli(42, "hello", submit, paste, operation_id);
            let payload = rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("host listener never received the send payload");
            handle.join().expect("listener thread");

            assert_eq!(code, 0, "submit={submit}");
            assert_eq!(payload["type"], "send_to_pane");
            assert_eq!(payload["submit"], submit, "payload was {payload}");
            assert_eq!(payload["paste"], paste, "payload was {payload}");
            assert_eq!(payload["generated_operation_id"], operation_id.is_none());
            if let Some(id) = operation_id {
                assert_eq!(payload["operation_id"], id);
            } else {
                assert!(
                    payload["operation_id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("pane-send-")),
                    "payload was {payload}"
                );
            }
        }
    }
}

#[cfg(test)]
mod pane_message_tests {
    use super::*;
    use crate::cli::test_env::socket_env_guard;
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::net::UnixListener;

    #[test]
    fn send_payload_omits_self_reported_sender_and_forwards_submit() {
        for submit in [false, true] {
            let env = socket_env_guard();
            let dir = tempfile::tempdir().expect("tempdir");
            let socket_path = dir.path().join("notify.sock");
            let listener = UnixListener::bind(&socket_path).expect("bind socket");
            env.set(&socket_path);

            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let (stream, _) = listener.accept().expect("accept");
                let mut line = String::new();
                BufReader::new(&stream)
                    .read_line(&mut line)
                    .expect("read payload");
                let payload: serde_json::Value = serde_json::from_str(&line).expect("payload json");
                crate::cli::test_env::hold_reply_stream(&payload, stream);
                crate::rpc::write_json_response(
                    payload["response_file"].as_str().expect("response_file"),
                    serde_json::json!({
                        "ok": true,
                        "status": if submit { "delivered" } else { "queued" },
                        "state": if submit { "delivered" } else { "queued" },
                        "pane_id": 42,
                        "from_pane_id": 7,
                        "sender_pane_id": 7,
                        "message_id": 1,
                        "queue_len": 1,
                        "woke": submit,
                    }),
                );
                tx.send(payload).ok();
            });

            let code = pane_message_send_cli(42, "hello mailbox", submit, OutputMode::Text);
            let payload = rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("host listener never received the message send payload");
            handle.join().expect("listener thread");

            assert_eq!(code, 0, "submit={submit}");
            assert_eq!(payload["type"], "pane_message_send");
            assert_eq!(payload["pane_id"], 42);
            assert_eq!(payload["payload"], "hello mailbox");
            assert_eq!(payload["submit"], submit);
            assert!(
                payload.get("from_pane_id").is_none()
                    && payload.get("sender_pane_id").is_none()
                    && payload.get("peer_ancestry").is_none(),
                "sender identity must never be self-reported by the CLI: {payload}"
            );
        }
    }

    #[test]
    fn recv_invalid_timeout_exits_one_before_socket_contact() {
        assert_eq!(pane_message_recv_cli(Some(7), true, -1.0), 1);
        assert_eq!(pane_message_recv_cli(Some(7), true, f64::NAN), 1);
        assert_eq!(pane_message_recv_cli(Some(7), true, 1e308), 1);
    }

    #[test]
    fn recv_timeout_sidecar_exits_two() {
        let env = socket_env_guard();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("notify.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind socket");
        env.set(&socket_path);

        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut line = String::new();
            BufReader::new(&stream)
                .read_line(&mut line)
                .expect("read payload");
            let payload: serde_json::Value = serde_json::from_str(&line).expect("payload json");
            crate::cli::test_env::hold_reply_stream(&payload, stream);
            let rf = payload["response_file"].as_str().expect("response_file");
            crate::rpc::write_json_response(
                &format!("{rf}.err"),
                serde_json::json!({
                    "ok": false,
                    "timeout": true,
                    "error": "timed out waiting for message on pane 7",
                }),
            );
        });

        let code = pane_message_recv_cli(Some(7), true, 0.1);
        handle.join().expect("listener thread");
        assert_eq!(code, 2);
    }

    #[test]
    fn close_pane_outcome_formats_retained_and_reclaimed_worktrees() {
        let (out, err, code) = close_pane_outcome(
            r#"{"ok":true,"pane_id":9,"worktree":{"branch":"feature/x","path":"/tmp/wt/feature/x","action":"retained","reason":"dirty"}}"#,
        );
        assert_eq!(code, 0);
        assert!(err.is_none());
        assert_eq!(
            out.as_deref(),
            Some("retained worktree: /tmp/wt/feature/x (dirty)")
        );

        let (out2, err2, code2) = close_pane_outcome(
            r#"{"ok":true,"pane_id":9,"worktree":{"branch":"feature/x","path":"/tmp/wt/feature/x","action":"reclaimed","reason":"clean_and_unmoved"}}"#,
        );
        assert_eq!(code2, 0);
        assert!(err2.is_none());
        assert!(out2.is_none());

        let (out3, err3, code3) = close_pane_outcome("not JSON");
        assert_eq!(code3, 1);
        assert!(out3.is_none());
        assert_eq!(
            err3.as_deref(),
            Some("error: invalid JSON from host: not JSON")
        );
    }
}

#[cfg(test)]
mod pane_result_tests {
    use super::*;
    use crate::cli::test_env::socket_env_guard;
    use crate::rpc::{PollError, SlotReply};
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::net::UnixListener;

    #[test]
    fn read_outcome_distinguishes_validated_no_result_yet_and_invalid_result() {
        let valid = pane_result_read_outcome(Ok(SlotReply::Data(
            br#"{"turn":2,"result":{"status":"pass","pr":42}}"#.to_vec(),
        )));
        assert_eq!(valid.exit_code(), 0);
        assert_eq!(
            valid,
            PaneResultReadOutcome::Validated {
                turn: 2,
                result: serde_json::json!({"status":"pass","pr":42}),
            }
        );

        let no_result = pane_result_read_outcome(Ok(SlotReply::Err(
            br#"{"ok":false,"pane_id":7,"error_code":"no_result_yet","error":"pane 7 has not written a result yet"}"#
                .to_vec(),
        )));
        assert_eq!(
            no_result.exit_code(),
            2,
            "no_result_yet must exit 2 so callers can distinguish it from invalid_result"
        );
        assert_eq!(
            no_result,
            PaneResultReadOutcome::NoResultYet {
                error_code: "no_result_yet".to_string(),
                message: "no_result_yet: pane 7 has not written a result yet".to_string(),
            }
        );

        let invalid = pane_result_read_outcome(Ok(SlotReply::Err(
            br#"{"ok":false,"pane_id":7,"error_code":"invalid_result","error":"$: missing required property \"status\""}"#
                .to_vec(),
        )));
        assert_eq!(
            invalid.exit_code(),
            1,
            "invalid_result must exit 1 so callers can distinguish it from no_result_yet"
        );
        assert_eq!(
            invalid,
            PaneResultReadOutcome::InvalidResult {
                error_code: "invalid_result".to_string(),
                message: "invalid_result: $: missing required property \"status\"".to_string(),
            }
        );

        let timeout = pane_result_read_outcome(Ok(SlotReply::Err(
            br#"{"ok":false,"timeout":true,"pane_id":7,"error_code":"timeout","error":"timed out waiting for valid result on pane 7"}"#
                .to_vec(),
        )));
        assert_eq!(timeout.exit_code(), 2);

        let unreported = pane_result_read_outcome(Ok(SlotReply::Err(
            br#"{"ok":false,"error_code":"exited_unreported","error":"no result","unvalidated_output":{"unvalidated":true,"text":"last words"}}"#.to_vec(),
        )));
        assert_eq!(unreported.exit_code(), 1);
        assert!(
            matches!(&unreported, PaneResultReadOutcome::Failed(message) if message.contains("last words")),
            "{unreported:?}"
        );

        let plumbing = pane_result_read_outcome(Err(PollError::TimedOut));
        assert_eq!(plumbing.exit_code(), 1);
    }

    #[test]
    fn move_outcome_prints_the_destination_and_json_carries_the_ids() {
        let reply = r#"{"ok":true,"pane_id":7,"context_id":12,"context":"research"}"#;
        assert_eq!(
            pane_move_outcome(reply, OutputMode::Text),
            ("moved pane 7 into context research (12)".to_string(), 0)
        );
        let (json, code) = pane_move_outcome(reply, OutputMode::Json);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            (
                v["ok"].clone(),
                v["pane_id"].clone(),
                v["context_id"].clone()
            ),
            (true.into(), 7.into(), 12.into())
        );
        assert_eq!(pane_move_outcome("not JSON", OutputMode::Text).1, 1);
    }

    #[test]
    fn move_cli_exits_zero_on_success_and_nonzero_on_a_refusal() {
        let env = socket_env_guard();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("notify.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind socket");
        env.set(&socket_path);

        let handle = std::thread::spawn(move || {
            for reply in [
                serde_json::json!({"ok": true, "pane_id": 7, "context_id": 12, "context": "research"}),
                serde_json::json!({"error": "context 13 (other) is not a direct child of context 1, which holds pane 7"}),
            ] {
                let (stream, _) = listener.accept().expect("accept");
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).expect("read");
                let payload: serde_json::Value = serde_json::from_str(&line).expect("json");
                crate::cli::test_env::hold_reply_stream(&payload, stream);
                assert_eq!(payload["type"], "move_pane_into_context");
                assert_eq!(payload["pane_id"], 7);
                crate::rpc::write_json_response(payload["response_file"].as_str().unwrap(), reply);
            }
        });

        assert_eq!(pane_move_cli(7, 12, OutputMode::Text), 0);
        assert_eq!(pane_move_cli(7, 13, OutputMode::Text), 1);
        handle.join().expect("listener thread");
    }

    #[test]
    fn read_cli_roundtrip_over_socket() {
        let env = socket_env_guard();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("notify.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind socket");
        env.set(&socket_path);

        let handle = std::thread::spawn(move || {
            // 2. Read while last write is invalid -> sidecar .err with invalid_result (exit 1)
            let (stream, _) = listener.accept().expect("accept 2");
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).expect("read 2");
            let p2: serde_json::Value = serde_json::from_str(&line).expect("json 2");
            crate::cli::test_env::hold_reply_stream(&p2, stream);
            assert_eq!(p2["type"], "pane_result_read");
            let rf2 = p2["response_file"].as_str().unwrap();
            crate::rpc::write_json_response(
                &format!("{rf2}.err"),
                serde_json::json!({
                    "ok": false,
                    "pane_id": 7,
                    "error_code": "invalid_result",
                    "error": "$: missing required property \"status\"",
                }),
            );

            // 3. Read when no result yet -> sidecar .err with no_result_yet (exit 2)
            let (stream, _) = listener.accept().expect("accept 3");
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).expect("read 3");
            let p3: serde_json::Value = serde_json::from_str(&line).expect("json 3");
            crate::cli::test_env::hold_reply_stream(&p3, stream);
            let rf3 = p3["response_file"].as_str().unwrap();
            crate::rpc::write_json_response(
                &format!("{rf3}.err"),
                serde_json::json!({
                    "ok": false,
                    "pane_id": 8,
                    "error_code": "no_result_yet",
                    "error": "pane 8 has not written a result yet",
                }),
            );

            // 5. Read committed result (exit 0)
            let (stream, _) = listener.accept().expect("accept 5");
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).expect("read 5");
            let p5: serde_json::Value = serde_json::from_str(&line).expect("json 5");
            crate::cli::test_env::hold_reply_stream(&p5, stream);
            let rf5 = p5["response_file"].as_str().unwrap();
            crate::rpc::write_json_response(
                rf5,
                serde_json::json!({ "turn": 1, "result": { "status": "pass" } }),
            );
        });

        assert_eq!(pane_result_read_cli(Some(7), false, 300.0, None), 1);
        assert_eq!(pane_result_read_cli(Some(8), false, 300.0, None), 2);
        assert_eq!(pane_result_read_cli(Some(7), false, 300.0, None), 0);

        handle.join().expect("listener thread");
    }

    #[test]
    fn context_and_pane_target_resolve_and_commands_over_socket() {
        use crate::cli::{
            host_action_cli, pane_focus_cli, resolve_opt_context_target, ContextTarget, PaneTarget,
        };

        let env = socket_env_guard();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("notify.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind socket");
        env.set(&socket_path);

        // Numeric targets resolve without any socket connection.
        assert_eq!(ContextTarget::from("42").resolve(OutputMode::Text), Ok(42));
        assert_eq!(PaneTarget::from("99").resolve(OutputMode::Text), Ok(99));

        let handle = std::thread::spawn(move || {
            for step in 0..10 {
                let (stream, _) = listener.accept().expect("accept");
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).expect("read");
                let payload: serde_json::Value = serde_json::from_str(&line).expect("json");
                crate::cli::test_env::hold_reply_stream(&payload, stream);
                let ty = payload["type"].as_str().unwrap_or("");
                match ty {
                    "list_contexts" => {
                        let rf = payload["response_file"].as_str().unwrap();
                        crate::rpc::write_json_response(
                            rf,
                            serde_json::json!([
                                { "context_id": 1, "name": { "auto": "main" }, "parked": false },
                                { "context_id": 2, "name": { "custom": "sprint-alpha" }, "parked": true },
                                { "context_id": 3, "name": "sprint-beta", "parked": false },
                            ]),
                        );
                    }
                    "list_panes" => {
                        let rf = payload["response_file"].as_str().unwrap();
                        crate::rpc::write_json_response(
                            rf,
                            serde_json::json!([
                                { "id": 10, "title": "worker-0890" },
                                { "id": 11, "title": "worker-0891" },
                                { "id": 12, "title": "tester-lane" },
                            ]),
                        );
                    }
                    "context_park" => {
                        assert_eq!(payload["context_id"], 2, "step={step}");
                        assert_eq!(payload["parked"], false, "step={step}");
                        let rf = payload["response_file"].as_str().unwrap();
                        crate::rpc::write_json_response(rf, serde_json::json!({ "ok": true }));
                    }
                    "focus_pane" => {
                        assert_eq!(payload["pane_id"], 12, "step={step}");
                        if let Some(rf) = payload["response_file"].as_str() {
                            crate::rpc::write_json_response(rf, serde_json::json!({ "ok": true }));
                        }
                    }
                    other => panic!("unexpected request type at step {step}: {other}"),
                }
            }
        });

        // ContextTarget over socket: exact, unique prefix, ambiguous prefix, unknown name
        assert_eq!(
            ContextTarget::from("sprint-alpha").resolve(OutputMode::Text),
            Ok(2)
        );
        assert_eq!(ContextTarget::from("ma").resolve(OutputMode::Text), Ok(1));
        assert_eq!(
            ContextTarget::from("sprint-").resolve(OutputMode::Text),
            Err(1)
        );
        assert_eq!(
            ContextTarget::from("no-such-ctx").resolve(OutputMode::Text),
            Err(1)
        );

        // PaneTarget over socket: exact, unique prefix, ambiguous prefix
        assert_eq!(
            PaneTarget::from("worker-0890").resolve(OutputMode::Text),
            Ok(10)
        );
        assert_eq!(
            PaneTarget::from("worker-").resolve(OutputMode::Text),
            Err(1)
        );

        // End-to-end `plexi context unpark <name>` (via unique prefix "sprint-a" -> context 2)
        let unpark_ctx =
            resolve_opt_context_target(Some(&ContextTarget::from("sprint-a")), OutputMode::Text)
                .expect("resolve sprint-a");
        assert_eq!(unpark_ctx, Some(2));
        assert_eq!(
            host_action_cli(
                serde_json::json!({ "type": "context_park", "parked": false }),
                Some(("context_id", unpark_ctx, "PLEXI_CONTEXT_ID")),
                OutputMode::Text,
            ),
            0
        );

        // End-to-end `plexi pane focus <name>` (via unique prefix "tester" -> pane 12)
        let focus_pane = PaneTarget::from("tester")
            .resolve(OutputMode::Text)
            .expect("resolve tester");
        assert_eq!(focus_pane, 12);
        assert_eq!(pane_focus_cli(focus_pane), 0);

        handle.join().expect("listener thread");
    }
}

#[cfg(test)]
mod current_pane_tests {
    use super::pick_current_pane;

    #[test]
    fn explicit_id_wins_over_env() {
        assert_eq!(pick_current_pane(Some(3), Some("9")), Ok(3));
        assert_eq!(pick_current_pane(Some(3), None), Ok(3));
    }

    #[test]
    fn env_is_the_default() {
        assert_eq!(pick_current_pane(None, Some("42")), Ok(42));
    }

    #[test]
    fn unset_names_variable_and_fix() {
        let err = pick_current_pane(None, None).unwrap_err();
        assert!(err.contains("PLEXI_PANE_ID is not set"), "{err}");
        assert!(err.contains("plexi pane list"), "{err}");
    }

    #[test]
    fn empty_or_non_numeric_names_variable_and_value() {
        for raw in ["", "abc", "-1", "4x"] {
            let err = pick_current_pane(None, Some(raw)).unwrap_err();
            assert!(err.contains("PLEXI_PANE_ID"), "{err}");
            assert!(err.contains(&format!("{raw:?}")), "{err}");
            assert!(err.contains("plexi pane list"), "{err}");
        }
    }
}
