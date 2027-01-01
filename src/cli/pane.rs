//! `plexi pane`: open, read, type into and arrange panes.

use super::args::PaneCmd;
use super::{act, print_json, request, resolve_target, target_or_env, transport, OutputMode};
use serde_json::{json, Value};

pub(super) fn resolve(target: &str, mode: OutputMode) -> Result<u64, i32> {
    resolve_target("pane", target, json!({"type": "list_panes"}), "id", "title", mode)
}

/// The named pane, or the one this command runs in.
fn this_or(target: Option<&str>, mode: OutputMode) -> Result<u64, i32> {
    target_or_env("pane", target, "PLEXI_PANE_ID", |target| resolve(target, mode))
}

pub(super) fn run(cmd: PaneCmd, mode: OutputMode) -> i32 {
    try_run(cmd, mode).unwrap_or_else(|code| code)
}

fn show(payload: Value, label: &str, mode: OutputMode) -> Result<i32, i32> {
    Ok(print_json(&request(payload, label, label, mode)?))
}

fn try_run(cmd: PaneCmd, mode: OutputMode) -> Result<i32, i32> {
    match cmd {
        PaneCmd::New {
            right: _,
            left,
            up,
            down,
            tab,
            page,
            from,
            context,
            name,
            cwd,
            ephemeral,
            no_focus,
            command,
        } => {
            let layout = [
                (left, "split_left"),
                (up, "split_above"),
                (down, "split_below"),
                (tab, "tab"),
                (page, "new_window"),
            ]
            .into_iter()
            .find_map(|(chosen, layout)| chosen.then_some(layout))
            .unwrap_or("split_right");
            let from = match from {
                Some(from) => Some(resolve(&from, mode)?),
                // A split opens beside the caller, whatever has focus now.
                None if context.is_none() => this_pane(),
                None => None,
            };
            let cwd = match cwd {
                Some(cwd) => Some(super::folder(Some(&cwd))?),
                None => None,
            };
            let content = request(
                json!({
                    "type": "spawn_pane",
                    "layout": layout,
                    "args": command,
                    "from_pane_id": from,
                    "context_name": context,
                    "name": name,
                    "cwd": cwd,
                    "ephemeral": ephemeral,
                    "no_focus": no_focus,
                }),
                "pane-new",
                "pane new",
                mode,
            )?;
            let id = serde_json::from_str::<Value>(&content)
                .ok()
                .and_then(|reply| reply["pane_id"].as_u64());
            match id {
                Some(id) if !mode.is_json() => println!("{id}"),
                _ => {
                    print_json(&content);
                }
            }
            Ok(0)
        }
        PaneCmd::List { context } => {
            let context = match context {
                Some(context) => Some(super::context::resolve(&context, mode)?),
                None => None,
            };
            let content = request(
                json!({"type": "list_panes", "context_id": context}),
                "pane-list",
                "pane list",
                mode,
            )?;
            if mode.is_json() {
                return Ok(print_json(&content));
            }
            for pane in serde_json::from_str::<Vec<Value>>(&content).unwrap_or_default() {
                println!("{}", list_line(&pane));
            }
            Ok(0)
        }
        PaneCmd::Info { pane, previous } => match previous {
            Some(steps) => show(
                json!({"type": "get_previous_pane_info", "steps": steps}),
                "pane info",
                mode,
            ),
            None => show(
                json!({"type": "get_pane_info", "pane_id": this_or(pane.as_deref(), mode)?}),
                "pane info",
                mode,
            ),
        },
        PaneCmd::State { pane, lines } => show(
            json!({
                "type": "get_pane_state",
                "pane_id": this_or(pane.as_deref(), mode)?,
                "capture_lines": lines,
            }),
            "pane state",
            mode,
        ),
        PaneCmd::Capture {
            pane,
            lines,
            since,
            full,
        } => {
            let content = request(
                json!({
                    "type": "capture_pane",
                    "pane_id": this_or(pane.as_deref(), mode)?,
                    "lines": lines,
                    "from_cursor": since,
                    "full_output": full,
                }),
                "pane-capture",
                "pane capture",
                mode,
            )?;
            if mode.is_json() {
                return Ok(print_json(&content));
            }
            let reply: Value = serde_json::from_str(&content).unwrap_or_default();
            for line in reply["lines"].as_array().into_iter().flatten() {
                println!("{}", line.as_str().unwrap_or(""));
            }
            Ok(0)
        }
        PaneCmd::Send { pane, text, submit } => {
            let pane = resolve(&pane, mode)?;
            log::info!(
                "cli: pane send pane_id={pane} chars={} submit={submit}",
                text.chars().count()
            );
            // The host holds the reply to a submit until the program reacts.
            let content = super::request_with(
                json!({"type": "send_to_pane", "pane_id": pane, "text": text, "submit": submit}),
                "pane-send",
                "pane send",
                crate::app::submit::REPLY_LIMIT,
                mode,
            )?;
            if mode.is_json() {
                print_json(&content);
            }
            Ok(0)
        }
        PaneCmd::Key { pane, key } => {
            let pane = resolve(&pane, mode)?;
            Ok(act(
                json!({"type": "key_pane", "pane_id": pane, "key": key}),
                "pane key",
                mode,
            ))
        }
        PaneCmd::Focus {
            pane,
            back: _,
            forward,
        } => match pane {
            Some(pane) => Ok(transport::send(
                json!({"type": "focus_pane", "pane_id": resolve(&pane, mode)?}),
            )),
            None => Ok(act(
                json!({"type": "focus_history", "forward": forward}),
                "pane focus",
                mode,
            )),
        },
        PaneCmd::Close { pane } => Ok(act(
            json!({"type": "close_pane", "pane_id": this_or(pane.as_deref(), mode)?}),
            "pane close",
            mode,
        )),
        PaneCmd::Name { name, pane } => Ok(transport::send(json!({
            "type": "set_pane_title",
            "pane_id": this_or(pane.as_deref(), mode)?,
            "name": name,
        }))),
        PaneCmd::Zoom { pane } => Ok(act(
            json!({"type": "pane_zoom", "pane_id": this_or(pane.as_deref(), mode)?}),
            "pane zoom",
            mode,
        )),
        PaneCmd::Swap { direction, pane } => Ok(act(
            json!({
                "type": "pane_swap",
                "pane_id": this_or(pane.as_deref(), mode)?,
                "direction": direction,
            }),
            "pane swap",
            mode,
        )),
        PaneCmd::Layout => show(json!({"type": "workspace_snapshot"}), "pane layout", mode),
    }
}

/// The pane this command runs in, when it runs in one.
fn this_pane() -> Option<u64> {
    std::env::var("PLEXI_PANE_ID").ok()?.trim().parse().ok()
}

fn list_line(pane: &Value) -> String {
    format!(
        "{}{}\t{}\t{}",
        if pane["focused"] == true { "*" } else { " " },
        pane["id"],
        pane["title"].as_str().unwrap_or(""),
        pane["cwd"].as_str().unwrap_or(""),
    )
}
