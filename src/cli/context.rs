//! `plexi context`: named workspaces, each with its own folder and panes.

use super::args::ContextCmd;
use super::{act, folder, print_json, request, resolve_target, target_or_env, OutputMode};
use serde_json::{json, Value};

pub(super) fn resolve(target: &str, mode: OutputMode) -> Result<u64, i32> {
    resolve_target(
        "context",
        target,
        json!({"type": "list_contexts"}),
        "context_id",
        "name",
        mode,
    )
}

fn this_or(target: Option<&str>, mode: OutputMode) -> Result<u64, i32> {
    target_or_env("context", target, "PLEXI_CONTEXT_ID", |target| {
        resolve(target, mode)
    })
}

pub(super) fn run(cmd: ContextCmd, mode: OutputMode) -> i32 {
    try_run(cmd, mode).unwrap_or_else(|code| code)
}

fn list(mode: OutputMode) -> Result<Vec<Value>, i32> {
    let content = request(
        json!({"type": "list_contexts"}),
        "context-list",
        "context list",
        mode,
    )?;
    serde_json::from_str(&content).map_err(|error| {
        eprintln!("error: could not read the list of contexts: {error}");
        1
    })
}

fn try_run(cmd: ContextCmd, mode: OutputMode) -> Result<i32, i32> {
    match cmd {
        ContextCmd::List => {
            let contexts = list(mode)?;
            if mode.is_json() {
                println!("{:#}", json!(contexts));
            } else {
                contexts.iter().for_each(|ctx| println!("{}", list_line(ctx)));
            }
            Ok(0)
        }
        ContextCmd::Current => {
            let id = this_or(None, mode)?;
            let contexts = list(mode)?;
            let Some(current) = contexts.iter().find(|ctx| ctx["context_id"] == id) else {
                eprintln!("error: context {id} is not open");
                return Err(1);
            };
            if mode.is_json() {
                println!("{current:#}");
            } else {
                println!("{}", list_line(current));
            }
            Ok(0)
        }
        ContextCmd::New {
            name,
            path,
            run,
            focus,
        } => {
            let content = request(
                json!({
                    "type": "create_context",
                    "name": name,
                    "root": folder(path.as_deref())?,
                    "windows": run,
                    "focus": focus,
                }),
                "context-new",
                "context new",
                mode,
            )?;
            let id = serde_json::from_str::<Value>(&content)
                .ok()
                .and_then(|reply| reply["context_id"].as_u64());
            match id {
                Some(id) if !mode.is_json() => println!("{id}"),
                _ => {
                    print_json(&content);
                }
            }
            Ok(0)
        }
        ContextCmd::Open { path } => Ok(act(
            json!({"type": "focus_context", "root": folder(path.as_deref())?}),
            "context open",
            mode,
        )),
        ContextCmd::SetRoot { path, context } => Ok(act(
            json!({
                "type": "set_context_root",
                "root": folder(path.as_deref())?,
                "context_id": this_or(context.as_deref(), mode)?,
            }),
            "context set-root",
            mode,
        )),
        ContextCmd::Describe { text, context } => Ok(act(
            json!({
                "type": "set_context_description",
                "description": text,
                "context_id": this_or(context.as_deref(), mode)?,
            }),
            "context describe",
            mode,
        )),
        ContextCmd::Rename { name, context } => Ok(act(
            json!({
                "type": "context_rename",
                "name": name,
                "context_id": this_or(context.as_deref(), mode)?,
            }),
            "context rename",
            mode,
        )),
        ContextCmd::Close { context } => Ok(act(
            json!({"type": "context_close", "context_id": this_or(context.as_deref(), mode)?}),
            "context close",
            mode,
        )),
        ContextCmd::Park { context } => park(this_or(context.as_deref(), mode)?, true, mode),
        ContextCmd::Unpark { context } => park(resolve(&context, mode)?, false, mode),
    }
}

fn park(context: u64, parked: bool, mode: OutputMode) -> Result<i32, i32> {
    Ok(act(
        json!({"type": "context_park", "context_id": context, "parked": parked}),
        if parked { "context park" } else { "context unpark" },
        mode,
    ))
}

fn list_line(ctx: &Value) -> String {
    format!(
        "{}{}\t{}\t{}{}",
        if ctx["is_active"] == true { "*" } else { " " },
        ctx["context_id"],
        ctx["name"].as_str().unwrap_or(""),
        ctx["root"].as_str().unwrap_or(""),
        if ctx["parked"] == true { "\t(parked)" } else { "" },
    )
}
