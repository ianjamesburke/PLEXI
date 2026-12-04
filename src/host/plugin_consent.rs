//! A plugin's consent card (stint 2034): one ask for everything its manifest
//! declares. It covers loading the plugin in this profile (per package) and
//! running each declared CLI operation in one workspace (per workspace). The
//! broker files and decides it ([`PermissionMonitor::admit_plugin_card`]);
//! this module says what is on it.

use std::path::{Path, PathBuf};

use crate::app::cli_operation::OperationMode;
use crate::broker::gate::{AdmitRequest, CardAdmission, PermissionMonitor, PluginCard};
use crate::broker::principal::Principal;
use crate::broker::{ActorScope, TargetType};
use crate::host::cli_ops::{exec, service};
use crate::host::guest_text::shown;

/// One declared operation as the card binds it.
struct Line {
    id: String,
    mode: OperationMode,
    /// The program and argv template the person reads.
    command: String,
    /// `None` when the program cannot be found now: the line is shown and not
    /// granted, and a call fails before admission.
    bound: Option<Bound>,
}

struct Bound {
    tool: &'static str,
    binding: String,
    input: String,
}

/// How each line stands against what was allowed before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    /// Allowed now.
    Allowed,
    /// Allowed before against the same program and definition; only the
    /// plugin's other files changed.
    Unchanged,
    /// Allowed before, and its program or definition is different now.
    Changed,
    New,
}

/// What a card is about: a plugin in `plugin_dir`, run in `workspace`. With
/// `load`, the card also covers loading it from the profile folder
/// `profile_plugins`.
pub(crate) struct Subject<'a> {
    pub plugin_id: &'a str,
    pub plugin_dir: &'a Path,
    pub workspace: &'a Path,
    pub load: Option<&'a Path>,
    /// The pane that waits on the card, or 0 before the plugin runs. Closing
    /// that pane retires the card.
    pub pane: u64,
}

/// File (or join) the plugin's card for `subject`, or report it allowed or
/// denied. An unreadable package files no card: its operations fail at call.
pub(crate) fn admit(
    monitor: &PermissionMonitor,
    subject: &Subject<'_>,
    search_dirs: &[PathBuf],
) -> Result<CardAdmission, String> {
    let manifest = service::read_package(subject.plugin_id, subject.plugin_dir)
        .map_err(|(_, message)| message)?;
    let package_digest = crate::app::package::content_digest(subject.plugin_dir)
        .map_err(|error| format!("cannot read {}: {error}", subject.plugin_dir.display()))?;
    let workspace = crate::platform::path::canonical_or_self(subject.workspace);
    let lines: Vec<Line> = manifest
        .cli_operations
        .iter()
        .map(|decl| {
            let resolved = exec::resolve(&decl.executable, search_dirs);
            let program = resolved
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| decl.executable.clone());
            let command = std::iter::once(program.as_str())
                .chain(decl.argv.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            let bound = resolved
                .and_then(|path| exec::open_and_identify(&path))
                .map(|opened| {
                    let binding =
                        service::op_binding(&package_digest, &workspace, decl, &opened.identity);
                    Bound {
                        tool: service::op_tool(decl.authority.mode),
                        input: service::op_input(&decl.id, &binding, &serde_json::json!({})),
                        binding,
                    }
                })
                .inspect_err(|error| {
                    log::info!(
                        "plugin_card: plugin={} operation={} not on the grant: {error}",
                        subject.plugin_id,
                        decl.id
                    );
                })
                .ok();
            Line {
                id: decl.id.clone(),
                mode: decl.authority.mode,
                command,
                bound,
            }
        })
        .collect();
    let load_principal = Principal::plugin(subject.plugin_id.to_string(), None);
    let op_principal = Principal::plugin_in_pane(subject.plugin_id, subject.pane);
    let mut requests = Vec::new();
    if let Some(profile_plugins) = subject.load {
        requests.push(AdmitRequest {
            call_id: "",
            tool: crate::host::plugin_admission::LOAD_INSTALLED_TOOL,
            input_json: "{}",
            principal: &load_principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: profile_plugins,
            context_id: 0,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::Package,
        });
    }
    for line in &lines {
        let Some(bound) = &line.bound else { continue };
        requests.push(AdmitRequest {
            call_id: "",
            tool: bound.tool,
            input_json: &bound.input,
            principal: &op_principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: &workspace,
            context_id: 0,
            package_id: &package_digest,
            instance_id: subject.pane,
            target_type: TargetType::CliOperation,
        });
    }
    let marks = marks(monitor, subject.plugin_id, &lines);
    let summary = text(subject, &manifest, &workspace, &lines, &marks);
    let admission = monitor.admit_plugin_card(PluginCard {
        plugin_id: subject.plugin_id,
        requests,
        summary,
    });
    if let CardAdmission::Waiting { pending_request_id } = &admission {
        let count = |mode| lines.iter().filter(|line| line.mode == mode).count();
        let changed: Vec<&str> = lines
            .iter()
            .zip(&marks)
            .filter(|(_, mark)| matches!(mark, Mark::Changed | Mark::New))
            .map(|(line, _)| line.id.as_str())
            .collect();
        log::info!(
            "plugin_card: plugin={} card={pending_request_id} load={} read_ops={} mutate_ops={} new_or_changed={changed:?}",
            subject.plugin_id,
            subject.load.is_some(),
            count(OperationMode::Read),
            count(OperationMode::Mutate),
        );
    }
    Ok(admission)
}

/// Each line's mark, from the plugin's standing allows.
fn marks(monitor: &PermissionMonitor, plugin_id: &str, lines: &[Line]) -> Vec<Mark> {
    // Every allow the plugin was given, live or lapsed: "before" is history.
    let allows: Vec<String> = monitor
        .grant_store()
        .records()
        .iter()
        .filter(|row| {
            row.actor.id() == plugin_id
                && row.decision == crate::broker::Decision::Allow
                && row.target_type == TargetType::CliOperation
        })
        .filter_map(|row| row.resource_id.clone())
        .collect();
    lines
        .iter()
        .map(|line| {
            let Some(bound) = &line.bound else {
                return Mark::New;
            };
            let exact = format!("{}#{}", line.id, bound.binding);
            let own = bound.binding.split('.').next().unwrap_or_default();
            let own = format!("{}#{own}.", line.id);
            let before = format!("{}#", line.id);
            if allows.iter().any(|id| *id == exact) {
                Mark::Allowed
            } else if allows.iter().any(|id| id.starts_with(&own)) {
                Mark::Unchanged
            } else if allows.iter().any(|id| id.starts_with(&before)) {
                Mark::Changed
            } else {
                Mark::New
            }
        })
        .collect()
}

/// The words on the card.
fn text(
    subject: &Subject<'_>,
    manifest: &crate::app::registry::PluginManifest,
    workspace: &Path,
    lines: &[Line],
    marks: &[Mark],
) -> String {
    let mut out = format!(
        "\"{}\" ({}; the name is self-declared), a {} plugin installed in {}.",
        shown(&manifest.plugin.name),
        shown(subject.plugin_id),
        match manifest.runtime.kind {
            crate::app::registry::ManifestType::Python => "Python",
            _ => "WebAssembly",
        },
        subject.plugin_dir.display()
    );
    let again = marks
        .iter()
        .any(|mark| matches!(mark, Mark::Unchanged | Mark::Changed));
    if again {
        let changed: Vec<&str> = lines
            .iter()
            .zip(marks)
            .filter(|(_, mark)| matches!(mark, Mark::Changed | Mark::New))
            .map(|(line, _)| line.id.as_str())
            .collect();
        out.push_str(&if changed.is_empty() {
            "\nAsked again: the plugin's files changed.".to_string()
        } else {
            format!("\nAsked again: {} changed.", changed.join(", "))
        });
    }
    if subject.load.is_some() {
        out.push_str("\nAllowing lets Plexi load it in this profile.");
    }
    let capabilities = &manifest.plugin.capabilities.capabilities;
    if !capabilities.is_empty() {
        out.push_str(&format!("\nCapabilities: {}", capabilities.join(", ")));
        let at_use: Vec<&str> = capabilities
            .iter()
            .map(String::as_str)
            .filter(|id| crate::host::wasm_python::is_consent_capability(id))
            .collect();
        if !at_use.is_empty() {
            out.push_str(&format!(
                "\nAsks when used: {} (each names the host, file or pane it is for).",
                at_use.join(", ")
            ));
        }
    }
    for (mode, heading) in [
        (OperationMode::Read, "Programs it runs to read"),
        (OperationMode::Mutate, "Programs it runs that change things"),
    ] {
        let rows: Vec<String> = lines
            .iter()
            .zip(marks)
            .filter(|(line, _)| line.mode == mode)
            .map(|(line, mark)| {
                let note = match (mark, &line.bound) {
                    (_, None) => " (program not found)",
                    (Mark::Changed, _) => " (changed)",
                    (Mark::New, _) if again => " (new)",
                    (Mark::Unchanged, _) => " (allowed before, unchanged)",
                    _ => "",
                };
                format!("\n  {}: {}{note}", shown(&line.id), shown(&line.command))
            })
            .collect();
        if !rows.is_empty() {
            out.push_str(&format!("\n{heading} in {}:", workspace.display()));
            out.extend(rows);
        }
    }
    if !lines.is_empty() {
        out.push_str(
            "\nEach program runs with your account's full authority. Plexi does not confine it.",
        );
    }
    out
}
