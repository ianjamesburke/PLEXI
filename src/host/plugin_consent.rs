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

/// The longest value the card shows. A longer one is never shown cut short:
/// the card names it and offers only Deny.
const MAX_SHOWN_CHARS: usize = 512;

/// The most text one card discloses. A longer card offers only Deny.
const MAX_CARD_CHARS: usize = 16 * 1024;

/// The card's text, built once: every value is escaped as it is shown, and
/// anything that cannot be shown whole is named here, so Deny-only follows
/// from exactly what the person sees.
#[derive(Default)]
struct Render {
    unshown: Vec<String>,
}

impl Render {
    /// `value` as shown, for `owner`: whole and escaped so it never makes a
    /// line of its own, or a marker and `owner` named as unshown.
    fn value(&mut self, owner: &str, value: &str) -> String {
        self.fit(
            owner,
            crate::host::guest_text::escape_untrusted(value, false),
        )
    }

    /// One argv argument. Quoted when its boundaries would not show; inside
    /// quotes, every whitespace character but a lone space is escaped, so
    /// wrapping cannot merge or hide it.
    fn arg(&mut self, owner: &str, arg: &str) -> String {
        let needs_quotes = arg.is_empty()
            || arg
                .chars()
                .any(|c| c.is_whitespace() || c == '"' || c == '\'' || c == '\\');
        if !needs_quotes {
            return self.value(owner, arg);
        }
        let quoted = serde_json::Value::String(arg.to_string()).to_string();
        let mut shown = String::with_capacity(quoted.len());
        let chars: Vec<char> = quoted.chars().collect();
        for (i, c) in chars.iter().enumerate() {
            let lone_space = *c == ' '
                && i > 0
                && chars[i - 1] != ' '
                && chars.get(i + 1).is_some_and(|next| *next != ' ');
            if c.is_whitespace() && !lone_space {
                shown.push_str(&format!("\\u{{{:x}}}", u32::from(*c)));
            } else {
                shown.push(*c);
            }
        }
        self.fit(
            owner,
            crate::host::guest_text::escape_untrusted(&shown, false),
        )
    }

    fn fit(&mut self, owner: &str, shown: String) -> String {
        if shown.chars().count() <= MAX_SHOWN_CHARS {
            return shown;
        }
        if !self.unshown.iter().any(|named| named == owner) {
            self.unshown.push(owner.to_string());
        }
        "(too long to show)".to_string()
    }
}

/// One declared operation as the card binds it.
struct Line {
    id: String,
    mode: OperationMode,
    /// The program's full path.
    program: PathBuf,
    decl: crate::app::cli_operation::CliOperationDecl,
    bound: Bound,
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
/// denied. A package, path or program that cannot be read or shown refuses
/// the open: no card is filed and nothing starts.
pub(crate) fn admit(
    monitor: &PermissionMonitor,
    subject: &Subject<'_>,
    search_dirs: &[PathBuf],
) -> Result<CardAdmission, String> {
    let manifest = service::read_package(subject.plugin_id, subject.plugin_dir)
        .map_err(|(_, message)| message)?;
    let workspace = crate::platform::path::canonical_or_self(subject.workspace);
    // The card shows and hashes these paths as text.
    for (what, path) in [
        ("install path", subject.plugin_dir),
        ("workspace", &workspace),
    ] {
        if path.to_str().is_none() {
            return Err(format!("its {what} is not valid UTF-8: {}", path.display()));
        }
    }
    let package_digest = crate::app::package::content_digest(subject.plugin_dir)
        .map_err(|error| format!("cannot read {}: {error}", subject.plugin_dir.display()))?;
    let lines = manifest
        .cli_operations
        .iter()
        .map(|decl| {
            let path = exec::resolve(&decl.executable, search_dirs)
                .map_err(|error| format!("operation {}: {error}", decl.id))?;
            let opened = exec::open_and_identify(&path)
                .map_err(|error| format!("operation {}: {error}", decl.id))?;
            let binding = service::op_binding(&package_digest, &workspace, decl, &opened.identity);
            Ok(Line {
                id: decl.id.clone(),
                mode: decl.authority.mode,
                program: path,
                decl: decl.clone(),
                bound: Bound {
                    tool: service::op_tool(decl.authority.mode),
                    input: service::op_input(&decl.id, &binding, &serde_json::json!({})),
                    binding,
                },
            })
        })
        .collect::<Result<Vec<Line>, String>>()
        .inspect_err(|error| {
            log::info!("plugin_card: plugin={} refused: {error}", subject.plugin_id);
        })?;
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
        requests.push(AdmitRequest {
            call_id: "",
            tool: line.bound.tool,
            input_json: &line.bound.input,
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
    let marks = marks(monitor, subject.plugin_id, &workspace, &lines);
    let (summary, unshown) = text(subject, &manifest, &workspace, &lines, &marks);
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
            "plugin_card: plugin={} card={pending_request_id} load={} read_ops={} mutate_ops={} new_or_changed={changed:?} deny_only={unshown:?}",
            subject.plugin_id,
            subject.load.is_some(),
            count(OperationMode::Read),
            count(OperationMode::Mutate),
        );
    }
    Ok(admission)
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
            let bound = &line.bound;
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

/// How a slot's value is limited, as the card says it.
fn slot_text(
    slot: &crate::app::cli_operation::SlotDecl,
    render: &mut Render,
    owner: &str,
) -> String {
    use crate::app::cli_operation::SlotDecl;
    match slot {
        SlotDecl::String { max_len } => format!("text up to {max_len} characters"),
        SlotDecl::Int { min, max } => format!("a whole number from {min} to {max}"),
        SlotDecl::Bool => "yes or no".to_string(),
        SlotDecl::Enum { values } => {
            let values: Vec<String> = values.iter().map(|v| render.arg(owner, v)).collect();
            format!("one of {}", values.join(", "))
        }
    }
}

/// The words on the card, and what it could not show whole: who, then reads,
/// changes and the programs they run, then the capabilities that still ask
/// when used, each section headed and set apart, the warning last.
fn text(
    subject: &Subject<'_>,
    manifest: &crate::app::registry::PluginManifest,
    workspace: &Path,
    lines: &[Line],
    marks: &[Mark],
) -> (String, Vec<String>) {
    let mut render = Render::default();
    let mut sections: Vec<String> = Vec::new();
    let mut who = format!(
        "\"{}\" ({}; the name is self-declared)\n{} plugin installed in {}\nIn workspace {}",
        render.value("the plugin's name", &manifest.plugin.name),
        render.value("the plugin's id", subject.plugin_id),
        match manifest.runtime.kind {
            crate::app::registry::ManifestType::Python => "Python",
            _ => "WebAssembly",
        },
        render.value(
            "the install path",
            &subject.plugin_dir.display().to_string()
        ),
        render.value("the workspace path", &workspace.display().to_string()),
    );
    if subject.load.is_some() {
        who.push_str("\nAllowing also lets Plexi load it in this profile.");
    }
    let again = marks
        .iter()
        .any(|mark| matches!(mark, Mark::Same | Mark::Unchanged | Mark::Changed));
    // On a returning card every line says how it stands against before.
    let lead = |mark: &Mark| match mark {
        Mark::Changed => "(changed) ",
        Mark::New if again => "(new) ",
        Mark::Same | Mark::Unchanged => "(allowed before, unchanged) ",
        Mark::New => "",
    };
    if again {
        let changed: Vec<String> = lines
            .iter()
            .zip(marks)
            .filter(|(_, mark)| matches!(mark, Mark::Changed | Mark::New))
            .map(|(line, _)| render.value(&line.id, &line.id))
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

    // Declared capabilities are not granted here: each asks when used.
    let declared = &manifest.plugin.capabilities;
    if !declared.capabilities.is_empty() {
        let rows: Vec<String> = declared
            .capabilities
            .iter()
            .map(|id| {
                let what = crate::app::permissions::Capability::try_from(id.as_str())
                    .map(|known| format!(": {}", known.description()))
                    .unwrap_or_default();
                let mut row = format!("{}{what}", render.value(id, id));
                if id == "net.http" && !declared.allowed_hosts.is_empty() {
                    let hosts: Vec<String> = declared
                        .allowed_hosts
                        .iter()
                        .map(|host| render.value(id, host))
                        .collect();
                    row.push_str(&format!(" ({})", hosts.join(", ")));
                }
                row
            })
            .collect();
        sections.push(format!("Asks when used\n{}", rows.join("\n")));
    }

    let file_name = |program: &Path| {
        program.file_name().map_or_else(
            || program.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
    };
    for (mode, heading) in [
        (OperationMode::Read, "Reads"),
        (OperationMode::Mutate, "Changes things"),
    ] {
        let mut rows: Vec<String> = Vec::new();
        for (line, mark) in lines
            .iter()
            .zip(marks)
            .filter(|(line, _)| line.mode == mode)
        {
            let owner = line.id.clone();
            let argv: Vec<String> = line
                .decl
                .argv
                .iter()
                .map(|arg| render.arg(&owner, arg))
                .collect();
            let mut row = format!(
                "{}{}  {} {}",
                lead(mark),
                render.value(&owner, &line.id),
                render.value(&owner, &file_name(&line.program)),
                argv.join(" ")
            );
            for (what, scope) in [
                ("reads", &line.decl.authority.fs_read),
                ("writes", &line.decl.authority.fs_write),
                ("network", &line.decl.authority.net_hosts),
            ] {
                if !scope.is_empty() {
                    let scope: Vec<String> = scope
                        .iter()
                        .map(|item| render.value(&owner, item))
                        .collect();
                    row.push_str(&format!("; {what} {}", scope.join(", ")));
                }
            }
            for (name, slot) in &line.decl.slots {
                row.push_str(&format!(
                    "; {{{}}} is {}",
                    render.value(&owner, name),
                    slot_text(slot, &mut render, &owner)
                ));
            }
            rows.push(row);
        }
        if !rows.is_empty() {
            sections.push(format!("{heading}\n{}", rows.join("\n")));
        }
    }
    if !lines.is_empty() {
        let mut programs: Vec<&Path> = Vec::new();
        for line in lines {
            if !programs.contains(&line.program.as_path()) {
                programs.push(&line.program);
            }
        }
        let rows: Vec<String> = programs
            .iter()
            .map(|program| {
                let name = file_name(program);
                format!(
                    "{}  {}",
                    render.value(&name, &name),
                    render.value(&name, &program.display().to_string())
                )
            })
            .collect();
        sections.push(format!("Programs\n{}", rows.join("\n")));
    }

    let mut body = sections.join("\n\n");
    if body.chars().count() > MAX_CARD_CHARS {
        render.unshown.push("this card".to_string());
        body = String::new();
    }
    if render.unshown.is_empty() {
        who.push_str("\nThe first choice covers this plugin in this workspace until Plexi quits.");
    } else {
        who.push_str(&format!(
            "\n{} {} too long to show in full, so this card offers only Deny.",
            render.unshown.join(", "),
            if render.unshown.len() == 1 {
                "is"
            } else {
                "are"
            }
        ));
    }
    let mut text = who;
    if !body.is_empty() {
        text.push_str("\n\n");
        text.push_str(&body);
    }
    if !lines.is_empty() {
        text.push_str("\n\n");
        text.push_str(AUTHORITY_WARNING);
    }
    (text, render.unshown)
}
