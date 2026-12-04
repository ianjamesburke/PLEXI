//! A plugin's consent card (stint 2034): one ask for everything its manifest
//! declares. It covers loading the plugin in this profile (per package) and
//! running each declared CLI operation in one workspace (per workspace). The
//! broker files and decides it ([`PermissionMonitor::admit_plugin_card`]);
//! this module says what is on it.

use std::path::{Path, PathBuf};

use crate::app::cli_operation::OperationMode;
use crate::broker::gate::{AdmitRequest, CardAdmission, CardWaiter, PermissionMonitor, PluginCard};
use crate::broker::principal::Principal;
use crate::broker::{ActorScope, TargetType};
use crate::host::cli_ops::{exec, service};

use crate::host::wasm_python::consent_grant_resource;

/// The longest value the card shows. A longer one is never shown cut short:
/// the card names it and offers only Deny.
const MAX_SHOWN_CHARS: usize = 512;

fn fits(text: &str) -> bool {
    text.chars().count() <= MAX_SHOWN_CHARS
}

/// A guest- or filesystem-supplied value as the card shows it: whole, with
/// every control character visible, so it never makes a line of its own.
fn esc(text: &str) -> String {
    if fits(text) {
        crate::host::guest_text::escape_untrusted(text, false)
    } else {
        "(too long to show)".to_string()
    }
}

/// One argv argument, quoted only when its boundaries would not show.
fn arg(text: &str) -> String {
    if text.is_empty()
        || text
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '\'')
    {
        esc(&serde_json::Value::String(text.to_string()).to_string())
    } else {
        esc(text)
    }
}

/// What the card cannot show in full, by the name it shows for it.
fn too_long(
    subject: &Subject<'_>,
    manifest: &crate::app::registry::PluginManifest,
    workspace: &Path,
    lines: &[Line],
    access: &[Access],
) -> Vec<String> {
    let mut found = Vec::new();
    if !fits(&manifest.plugin.name) || !fits(subject.plugin_id) {
        found.push("the plugin's name".to_string());
    }
    if !fits(&subject.plugin_dir.display().to_string()) {
        found.push("the install path".to_string());
    }
    if !fits(&workspace.display().to_string()) {
        found.push("the workspace path".to_string());
    }
    for line in lines {
        if !line.raw.iter().all(|value| fits(value)) {
            found.push(if fits(&line.id) {
                esc(&line.id)
            } else {
                "an operation".to_string()
            });
        }
    }
    for line in access {
        if !line.resource.as_deref().is_none_or(fits) {
            found.push(esc(&line.capability));
        }
    }
    found
}

/// One declared operation as the card binds it.
struct Line {
    /// Every value of the declaration the card shows, as declared.
    raw: Vec<String>,
    id: String,
    mode: OperationMode,
    /// The program's full path, or its declared name when it is not found.
    program: String,
    /// The argv template, each argument quoted on its own.
    argv: String,
    /// The filesystem and network scopes it declares, as read.
    scopes: String,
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
    /// Allowed before for exactly this binding: that allow ended (it
    /// expired or was revoked) or covers it still.
    Same,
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
    /// The pane that waits on the card, or 0 before the plugin runs.
    pub pane: u64,
    /// Who waits on the card if it asks; it ends when the last one leaves.
    pub waiter: CardWaiter,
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
                program: program.clone(),
                raw: std::iter::once(&decl.id)
                    .chain(std::iter::once(&program))
                    .chain(&decl.argv)
                    .chain(&decl.authority.fs_read)
                    .chain(&decl.authority.fs_write)
                    .chain(&decl.authority.net_hosts)
                    .cloned()
                    .collect(),
                argv: decl
                    .argv
                    .iter()
                    .map(|value| arg(value))
                    .collect::<Vec<_>>()
                    .join(" "),
                scopes: [
                    ("reads", &decl.authority.fs_read),
                    ("writes", &decl.authority.fs_write),
                    ("network", &decl.authority.net_hosts),
                ]
                .iter()
                .filter(|(_, scope)| !scope.is_empty())
                .map(|(what, scope)| {
                    let scope: Vec<String> = scope.iter().map(|item| esc(item)).collect();
                    format!("; {what} {}", scope.join(", "))
                })
                .collect(),
                bound,
            }
        })
        .collect();
    let load_principal = Principal::plugin(subject.plugin_id.to_string(), None);
    let op_principal = Principal::plugin_in_pane(subject.plugin_id, subject.pane);
    let access = access_lines(&manifest);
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
    for line in &access {
        requests.push(AdmitRequest {
            call_id: "",
            tool: &line.capability,
            input_json: &line.input,
            principal: &op_principal,
            actor_scope: ActorScope::User,
            trust_origin: "host",
            workspace_root: &workspace,
            context_id: 0,
            package_id: "",
            instance_id: subject.pane,
            target_type: TargetType::Capability,
        });
    }
    let marks = marks(monitor, subject.plugin_id, &workspace, &lines);
    let access_marks = access_marks(monitor, subject.plugin_id, &workspace, &access);
    let unshown = too_long(subject, &manifest, &workspace, &lines, &access);
    let summary = text(
        subject,
        &manifest,
        &workspace,
        (&lines, &marks),
        (&access, &access_marks),
        &unshown,
    );
    let admission = monitor.admit_plugin_card(PluginCard {
        plugin_id: subject.plugin_id,
        workspace: &workspace,
        requests,
        summary,
        deny_only: !unshown.is_empty(),
        waiter: subject.waiter.clone(),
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
            "plugin_card: plugin={} card={pending_request_id} load={} capabilities={} read_ops={} mutate_ops={} new_or_changed={changed:?}",
            subject.plugin_id,
            subject.load.is_some(),
            access.len(),
            count(OperationMode::Read),
            count(OperationMode::Mutate),
        );
    }
    Ok(admission)
}

/// A declared sensitive capability the card grants.
struct Access {
    capability: String,
    /// The request the broker binds: its resource is what "Always allow" on
    /// the capability's own ask stores ([`consent_grant_resource`]).
    input: String,
    /// The resource its grant binds: net.http's host scope, else none.
    resource: Option<String>,
    /// What the person reads.
    shown: String,
}

/// The Python plugin's declared consent capabilities. Each one's remembered
/// grant is a plain per-capability row (net.http binds the declared host
/// list, nothing a call picks), so the card grants it like an operation.
fn access_lines(manifest: &crate::app::registry::PluginManifest) -> Vec<Access> {
    if manifest.runtime.kind != crate::app::registry::ManifestType::Python {
        return Vec::new();
    }
    let declared = &manifest.plugin.capabilities;
    declared
        .capabilities
        .iter()
        .filter_map(|id| {
            let resource = consent_grant_resource(id, &declared.allowed_hosts)?;
            let what = crate::app::permissions::Capability::try_from(id.as_str())
                .map(|known| known.description().to_string())
                .unwrap_or_default();
            let mut input = serde_json::json!({ "request": "plugin-card" });
            let mut label = format!("{}: {what}", esc(id));
            if let Some(scope) = &resource {
                label.push_str(&if scope == "*" {
                    " (any host: the manifest lists none)".to_string()
                } else {
                    let hosts: Vec<String> = scope.split(',').map(esc).collect();
                    format!(" ({} and their subdomains)", hosts.join(", "))
                });
                input["host_scope"] = serde_json::Value::String(scope.clone());
            }
            Some(Access {
                capability: id.clone(),
                input: input.to_string(),
                resource,
                shown: label,
            })
        })
        .collect()
}

/// Each capability line's mark, from the plugin's earlier allows of it in
/// this workspace, live or lapsed. Its grant binds no package content, so one
/// allowed with the same resource is unchanged.
fn access_marks(
    monitor: &PermissionMonitor,
    plugin_id: &str,
    workspace: &Path,
    access: &[Access],
) -> Vec<Mark> {
    let store = monitor.grant_store();
    let allows: Vec<(&str, Option<&str>)> = store
        .records()
        .iter()
        .filter(|row| prior_allow(row, plugin_id, workspace, TargetType::Capability))
        .map(|row| (row.target_id.as_str(), row.resource_id.as_deref()))
        .collect();
    access
        .iter()
        .map(|line| {
            let mut same = allows
                .iter()
                .filter(|(capability, _)| *capability == line.capability);
            if same
                .clone()
                .any(|(_, resource)| *resource == line.resource.as_deref())
            {
                Mark::Unchanged
            } else if same.next().is_some() {
                Mark::Changed
            } else {
                Mark::New
            }
        })
        .collect()
}

/// An allow the plugin was given in `workspace`, live or lapsed: "before" is
/// history, not current coverage.
fn prior_allow(
    row: &crate::broker::GrantRecord,
    plugin_id: &str,
    workspace: &Path,
    target: TargetType,
) -> bool {
    row.actor.id() == plugin_id
        && row.decision == crate::broker::Decision::Allow
        && row.target_type == target
        && row.workspace_root.as_deref() == Some(workspace)
}

/// Each operation line's mark against the plugin's earlier allows in this
/// workspace: the exact binding (only time passed), the same program and
/// definition (other files changed), the operation with another binding
/// (changed), or none (new).
fn marks(
    monitor: &PermissionMonitor,
    plugin_id: &str,
    workspace: &Path,
    lines: &[Line],
) -> Vec<Mark> {
    let allows: Vec<String> = monitor
        .grant_store()
        .records()
        .iter()
        .filter(|row| prior_allow(row, plugin_id, workspace, TargetType::CliOperation))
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
            if allows.contains(&exact) {
                Mark::Same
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

/// The card's last sentence on any plugin that runs programs. The overlay
/// pins it outside the scrolling body so it is never below the fold.
pub(crate) const AUTHORITY_WARNING: &str =
    "Each program runs with your account's full authority. Plexi does not confine it.";

/// The words on the card: who, then capabilities, reads, changes and the
/// programs they run, each section headed and set apart, the warning last.
/// Every value is whole and escaped; none starts a line of its own.
fn text(
    subject: &Subject<'_>,
    manifest: &crate::app::registry::PluginManifest,
    workspace: &Path,
    (lines, marks): (&[Line], &[Mark]),
    (access, access_marks): (&[Access], &[Mark]),
    unshown: &[String],
) -> String {
    let mut sections: Vec<String> = Vec::new();
    let mut who = format!(
        "\"{}\" ({}; the name is self-declared)\n{} plugin installed in {}",
        esc(&manifest.plugin.name),
        esc(subject.plugin_id),
        match manifest.runtime.kind {
            crate::app::registry::ManifestType::Python => "Python",
            _ => "WebAssembly",
        },
        esc(&subject.plugin_dir.display().to_string())
    );
    who.push_str(&format!(
        "\nIn workspace {}",
        esc(&workspace.display().to_string())
    ));
    if unshown.is_empty() {
        who.push_str("\nThe first choice covers this plugin in this workspace until Plexi quits.");
    } else {
        who.push_str(&format!(
            "\n{} {} too long to show in full, so this card offers only Deny.",
            unshown.join(", "),
            if unshown.len() == 1 { "is" } else { "are" }
        ));
    }
    if subject.load.is_some() {
        who.push_str("\nAllowing also lets Plexi load it in this profile.");
    }
    let again = marks
        .iter()
        .chain(access_marks)
        .any(|mark| matches!(mark, Mark::Same | Mark::Unchanged | Mark::Changed));
    // On a returning card every line says how it stands against before.
    let lead = |mark: &Mark| match mark {
        Mark::Changed => "(changed) ",
        Mark::New if again => "(new) ",
        Mark::Same | Mark::Unchanged => "(allowed before, unchanged) ",
        Mark::New => "",
    };
    if again {
        let changed: Vec<String> = access
            .iter()
            .map(|line| &line.capability)
            .zip(access_marks)
            .chain(lines.iter().map(|line| &line.id).zip(marks))
            .filter(|(_, mark)| matches!(mark, Mark::Changed | Mark::New))
            .map(|(id, _)| esc(id))
            .collect();
        who.push_str(&if !changed.is_empty() {
            format!("\nAsked again: {} changed.", changed.join(", "))
        } else if marks.contains(&Mark::Unchanged) {
            "\nAsked again: the plugin's files changed.".to_string()
        } else {
            "\nAsked again: the earlier allow ended.".to_string()
        });
        who.push_str("\nAllowing grants every line below for the time you choose.");
    }
    sections.push(who);

    let others: Vec<String> = manifest
        .plugin
        .capabilities
        .capabilities
        .iter()
        .filter(|id| !access.iter().any(|line| &line.capability == *id))
        .map(|id| esc(id))
        .collect();
    if !access.is_empty() || !others.is_empty() {
        let mut section = String::from("Capabilities");
        for (line, mark) in access.iter().zip(access_marks) {
            section.push_str(&format!("\n{}{}", lead(mark), line.shown));
        }
        if !others.is_empty() {
            section.push_str(&format!("\nAlso declares: {}", others.join(", ")));
        }
        sections.push(section);
    }

    let file_name = |program: &str| {
        Path::new(program).file_name().map_or_else(
            || program.to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
    };
    for (mode, heading) in [
        (OperationMode::Read, "Reads"),
        (OperationMode::Mutate, "Changes things"),
    ] {
        let rows: Vec<String> = lines
            .iter()
            .zip(marks)
            .filter(|(line, _)| line.mode == mode)
            .map(|(line, mark)| {
                let lead = match line.bound {
                    None => "(program not found) ",
                    Some(_) => lead(mark),
                };
                format!(
                    "{lead}{}  {} {}{}",
                    esc(&line.id),
                    esc(&file_name(&line.program)),
                    line.argv,
                    line.scopes
                )
            })
            .collect();
        if !rows.is_empty() {
            sections.push(format!("{heading}\n{}", rows.join("\n")));
        }
    }

    if !lines.is_empty() {
        let mut programs: Vec<&str> = Vec::new();
        for line in lines {
            if !programs.contains(&line.program.as_str()) {
                programs.push(&line.program);
            }
        }
        let rows: Vec<String> = programs
            .iter()
            .map(|program| format!("{}  {}", esc(&file_name(program)), esc(program)))
            .collect();
        sections.push(format!("Programs\n{}", rows.join("\n")));
        sections.push(AUTHORITY_WARNING.to_string());
    }
    sections.join("\n\n")
}
