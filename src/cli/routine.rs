use super::open::{pane_new_cli, PaneNewCliArgs};
use crate::host::scheduler::{parse_schedule, routines_file, RoutinesConfig};
use std::path::{Path, PathBuf};

/// Accepted `--schedule` grammar, printed whenever a schedule fails to parse.
/// Mirrors `crate::host::scheduler::parse_schedule` — the same parser the
/// scheduler fires on, so a written schedule can never be silently dropped.
const SCHEDULE_FORMS_HELP: &str = "Accepted schedule forms:
  every N seconds|minutes|hours    (every 30s / every 5 minutes / every 2 hours)
  every minute / every hour
  daily at HH:MM                   (daily at 09:00 / daily at 9am)
  weekdays at HH:MM                (weekdays at 09:00)
  weekends at HH:MM                (weekends at 10:30am)
  weekly on <day> at HH:MM         (weekly on monday at 09:00)
  monthly on N at HH:MM            (monthly on 1 at 08:00)
  5-field cron: m h dom mon dow    (0 9 * * 1-5)";

/// A failure while reading or mutating `routines.toml`. Wrapped by the CLI
/// verbs into user-facing messages; kept typed so tests can assert the cause.
#[derive(Debug)]
enum RoutineFileError {
    /// The schedule string is not accepted by `parse_schedule`.
    BadSchedule(String),
    /// `routine add` with a name that already exists in the file.
    DuplicateName(String),
    /// A mutating verb named a routine that is not in the file.
    UnknownName { name: String, available: Vec<String> },
    /// I/O or parse failure — message names the path and the operation.
    Io(String),
}

impl std::fmt::Display for RoutineFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RoutineFileError::BadSchedule(s) => {
                write!(f, "schedule '{s}' is not a recognized format")
            }
            RoutineFileError::DuplicateName(name) => {
                write!(f, "a routine named '{name}' already exists")
            }
            RoutineFileError::UnknownName { name, available } => {
                if available.is_empty() {
                    write!(f, "routine '{name}' not found (no routines defined)")
                } else {
                    write!(
                        f,
                        "routine '{name}' not found. Available routines: {}",
                        available.join(", ")
                    )
                }
            }
            RoutineFileError::Io(msg) => write!(f, "{msg}"),
        }
    }
}

/// Resolve the workspace root that owns `routines.toml`, walking up from the
/// current directory like every other workspace-scoped CLI resolution
/// (stint 0574). `None` means no workspace was found.
fn workspace_root() -> Option<PathBuf> {
    crate::config::active_workspace_root()
}

fn print_no_workspace_error() {
    eprintln!("error: no workspace found from the current directory");
    eprintln!("Run `plexi workspace init` in your project root first.");
}

/// Parse `routines.toml` at `path` into the scheduler-owned config type.
fn load_config(path: &Path) -> Result<RoutinesConfig, String> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    toml::from_str(&contents).map_err(|e| format!("failed to parse {}: {e}", path.display()))
}

pub fn routine_list() -> i32 {
    log::info!("cli: routine list");
    let rf = routines_file();
    let Some(root) = workspace_root() else {
        println!("No workspace found — routines live in {rf} at a workspace root.");
        println!("Run `plexi workspace init` in your project root first.");
        return 0;
    };
    let config_path = root.join(&rf);
    let config = match std::fs::read_to_string(&config_path) {
        Ok(contents) => match toml::from_str::<RoutinesConfig>(&contents) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: failed to parse {}: {e}", config_path.display());
                return 1;
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("No routines configured.");
            println!();
            println!(
                "To set up routines, run `plexi routine add`, or create {} in workspace {}:",
                rf,
                root.display()
            );
            println!("  [[routine]]");
            println!("  name = \"morning-sync\"");
            println!("  command = \"./scripts/morning.sh\"");
            println!("  schedule = \"weekdays at 9am\"");
            println!("  context = \"work\"");
            return 0;
        }
        Err(e) => {
            eprintln!("error: could not read {}: {e}", config_path.display());
            return 1;
        }
    };
    if config.routine.is_empty() {
        println!("No routines defined in {rf}.");
        return 0;
    }
    println!("Routines:");
    for r in &config.routine {
        let next = match parse_schedule(&r.schedule) {
            Some(s) => crate::host::scheduler::next_fire_description(&s, None),
            None => "invalid schedule".to_string(),
        };
        let ctx_label = if r.context.is_empty() {
            "(active context)".to_string()
        } else {
            r.context.clone()
        };
        let ephemeral_label = if r.ephemeral { " [ephemeral]" } else { "" };
        let disabled_label = if r.enabled { "" } else { " [disabled]" };
        println!(
            "  {:20} {:<30} next: {}  context: {}{}{}",
            r.name, r.schedule, next, ctx_label, ephemeral_label, disabled_label
        );
    }
    0
}

/// `plexi routine run <name>` — manually fire a routine
pub fn routine_run(name: &str, force: bool) -> i32 {
    log::info!("cli: routine run '{name}' force={force}");
    // Core-only mode promises nothing but the core runs; a manual run is a
    // routine firing too, so it gets the same refusal as the scheduler.
    if super::host::plugin_mode_core_only() {
        log::info!("cli: routine run '{name}' refused: core-only mode is on");
        eprintln!("error: {}", crate::app::core_only::routines_suspended());
        return 1;
    }
    let rf = routines_file();
    let Some(root) = workspace_root() else {
        print_no_workspace_error();
        return 1;
    };
    let config_path = root.join(&rf);
    let config = match load_config(&config_path) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 1;
        }
    };
    let routine = match config.routine.iter().find(|r| r.name == name) {
        Some(r) => r,
        None => {
            eprintln!("error: routine '{name}' not found in {rf}");
            if !config.routine.is_empty() {
                let names: Vec<&str> = config.routine.iter().map(|r| r.name.as_str()).collect();
                eprintln!("Available routines: {}", names.join(", "));
            }
            return 1;
        }
    };
    if !routine.enabled && !force {
        eprintln!(
            "error: routine '{name}' is disabled — run `plexi routine enable {name}` first, or pass --force to fire it anyway"
        );
        return 1;
    }

    // Spawn via socket (when inside a Plexi pane) with spawn-queue fallback.
    // pane_new_cli implements the socket-first pattern used by all other spawn
    // paths. A named context is passed through so the host fires the routine
    // into it — the same targeting the scheduler's fire path uses (stint 0574);
    // the host errors back when the context does not exist.
    let context = Some(routine.context.as_str()).filter(|c| !c.is_empty());
    log::info!(
        "cli: routine run '{name}' command_chars={} context={context:?}",
        routine.command.chars().count()
    );
    pane_new_cli(PaneNewCliArgs {
        cmd: Some(&routine.command),
        name: Some(name),
        layout: Some("split_h"),
        ephemeral: routine.ephemeral,
        context_name: context,
        ..Default::default()
    })
}

/// `plexi routine add` — append a `[[routine]]` table to routines.toml.
pub fn routine_add(
    name: &str,
    command: &str,
    schedule: &str,
    context: Option<&str>,
    ephemeral: bool,
) -> i32 {
    let Some(root) = workspace_root() else {
        print_no_workspace_error();
        return 1;
    };
    let channel_dir = root.join(crate::config::workspace_channel_dir());
    if !channel_dir.is_dir() {
        eprintln!(
            "error: workspace channel directory {} does not exist",
            channel_dir.display()
        );
        eprintln!("Run `plexi workspace init` in {} first.", root.display());
        return 1;
    }
    let path = root.join(routines_file());
    match add_routine_to_file(&root, &path, name, command, schedule, context, ephemeral) {
        Ok(()) => {
            log::info!("cli: routine add '{name}' -> {}", path.display());
            println!("Added routine '{name}' ({schedule}) to {}", path.display());
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            if matches!(e, RoutineFileError::BadSchedule(_)) {
                eprintln!("{SCHEDULE_FORMS_HELP}");
            }
            1
        }
    }
}

/// `plexi routine remove <name>` — delete the entry from routines.toml.
pub fn routine_remove(name: &str) -> i32 {
    let Some(root) = workspace_root() else {
        print_no_workspace_error();
        return 1;
    };
    let path = root.join(routines_file());
    match remove_routine_from_file(&root, &path, name) {
        Ok(()) => {
            log::info!("cli: routine remove '{name}' -> {}", path.display());
            println!("Removed routine '{name}' from {}", path.display());
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// `plexi routine enable <name>` / `plexi routine disable <name>`.
pub fn routine_set_enabled(name: &str, enabled: bool) -> i32 {
    let verb = if enabled { "enable" } else { "disable" };
    let Some(root) = workspace_root() else {
        print_no_workspace_error();
        return 1;
    };
    let path = root.join(routines_file());
    match set_routine_enabled_in_file(&root, &path, name, enabled) {
        Ok(()) => {
            log::info!("cli: routine {verb} '{name}' -> {}", path.display());
            println!("Routine '{name}' {verb}d.");
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

// ── format-preserving file mutations (toml_edit) ─────────────────────────────
//
// All writes round-trip through `toml_edit` so hand-written comments and key
// ordering survive untouched, and land atomically (temp file in the same
// directory, then rename) so a crash mid-write can never truncate the file.
// Every verb reads and writes the file `write_destination` names, so a
// symlinked routines.toml keeps its link (stint 1992).

/// The file an edit of the routines.toml at `path` reads and writes. A plain
/// file is itself. A symlink is written through, so the link survives, but
/// only when its fully resolved target is a regular file inside the workspace
/// `root`: a link a repository plants must not carry a workspace edit into a
/// file with wider reach. A plain file is bounded the same way by the folder
/// that holds it, so a linked channel folder cannot carry the write out either
/// (stint 2006). Anything else is refused before a byte is written.
fn write_destination(root: &Path, path: &Path) -> Result<PathBuf, RoutineFileError> {
    let refuse = |target: &dyn std::fmt::Display, message: String| {
        log::info!(
            "cli: routine edit refused link={} target={target}: {message}",
            path.display()
        );
        RoutineFileError::Io(message)
    };
    let target = match crate::platform::fs::symlink_target(path) {
        Ok(None) => return plain_file_destination(root, path),
        Ok(Some(target)) => target,
        Err(e) => {
            return Err(refuse(
                &"<unresolved>",
                format!("{e}. Nothing was written; fix or remove the link."),
            ))
        }
    };
    let canonical_root = canonical_root(root)?;
    // `Path::starts_with` compares whole components: `/ws/root-evil` is not
    // inside `/ws/root`.
    if !target.starts_with(&canonical_root) {
        return Err(refuse(
            &target.display(),
            format!(
                "{} is a link to {}, outside workspace {}; routine edits only write \
                 inside this workspace. Nothing was written: edit {} directly, or \
                 replace the link with a regular file.",
                path.display(),
                target.display(),
                canonical_root.display(),
                target.display()
            ),
        ));
    }
    let metadata = std::fs::metadata(&target).map_err(|e| {
        RoutineFileError::Io(format!(
            "could not read {} (target of link {}): {e}",
            target.display(),
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(refuse(
            &target.display(),
            format!(
                "{} is a link to {}, which is not a regular file. Nothing was written; \
                 point the link at a routines file or replace it with one.",
                path.display(),
                target.display()
            ),
        ));
    }
    log::info!(
        "cli: routine edit writes through link={} target={}",
        path.display(),
        target.display()
    );
    Ok(target)
}

fn canonical_root(root: &Path) -> Result<PathBuf, RoutineFileError> {
    std::fs::canonicalize(root).map_err(|e| {
        RoutineFileError::Io(format!(
            "could not resolve workspace root {}: {e}",
            root.display()
        ))
    })
}

/// A plain (or not yet created) routines.toml is written in place, but only
/// when the folder holding it resolves inside the workspace `root`.
fn plain_file_destination(root: &Path, path: &Path) -> Result<PathBuf, RoutineFileError> {
    let folder = path
        .parent()
        .ok_or_else(|| RoutineFileError::Io(format!("{} has no parent folder", path.display())))?;
    let canonical_root = canonical_root(root)?;
    let resolved = crate::host::state_scope::resolve_existing_prefix(folder).map_err(|e| {
        RoutineFileError::Io(format!("could not resolve {}: {e}", folder.display()))
    })?;
    if !resolved.starts_with(&canonical_root) {
        log::info!(
            "cli: routine edit refused folder={} resolved={}",
            folder.display(),
            resolved.display()
        );
        return Err(RoutineFileError::Io(format!(
            "{} resolves to {}, outside workspace {}; routine edits only write inside \
             this workspace. Nothing was written: edit {} directly, or replace the \
             linked folder with a regular folder.",
            folder.display(),
            resolved.display(),
            canonical_root.display(),
            resolved
                .join(path.file_name().unwrap_or_default())
                .display()
        )));
    }
    Ok(path.to_path_buf())
}

/// Write `content` to `path` atomically via `platform::fs::atomic_write`:
/// uuid-named temp file in the same directory, then rename over the
/// destination, so two concurrent CLI invocations can never clobber each
/// other's staged content.
fn atomic_write(path: &Path, content: &str) -> Result<(), RoutineFileError> {
    crate::platform::fs::atomic_write(path, content.as_bytes())
        .map_err(|e| RoutineFileError::Io(format!("could not write {}: {e}", path.display())))
}

/// Parse an existing routines.toml into an editable document. `missing_ok`
/// controls whether an absent file yields an empty document (`routine add`)
/// or an error (every other verb).
fn read_doc(path: &Path, missing_ok: bool) -> Result<toml_edit::DocumentMut, RoutineFileError> {
    match std::fs::read_to_string(path) {
        Ok(contents) => contents.parse().map_err(|e| {
            RoutineFileError::Io(format!("failed to parse {}: {e}", path.display()))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && missing_ok => {
            Ok(toml_edit::DocumentMut::new())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(RoutineFileError::Io(format!(
            "no {} found — nothing to modify. Run `plexi routine add` first.",
            path.display()
        ))),
        Err(e) => Err(RoutineFileError::Io(format!(
            "could not read {}: {e}",
            path.display()
        ))),
    }
}

/// The `[[routine]]` array of tables in `doc`, or an error naming the problem.
fn routine_tables_mut<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    path: &Path,
) -> Result<&'a mut toml_edit::ArrayOfTables, RoutineFileError> {
    doc.entry("routine")
        .or_insert(toml_edit::Item::ArrayOfTables(
            toml_edit::ArrayOfTables::new(),
        ))
        .as_array_of_tables_mut()
        .ok_or_else(|| {
            RoutineFileError::Io(format!(
                "'routine' in {} is not an array of tables ([[routine]])",
                path.display()
            ))
        })
}

fn table_name(table: &toml_edit::Table) -> Option<&str> {
    table.get("name").and_then(|v| v.as_str())
}

fn names_of(tables: &toml_edit::ArrayOfTables) -> Vec<String> {
    tables
        .iter()
        .filter_map(|t| table_name(t).map(str::to_string))
        .collect()
}

fn add_routine_to_file(
    root: &Path,
    path: &Path,
    name: &str,
    command: &str,
    schedule: &str,
    context: Option<&str>,
    ephemeral: bool,
) -> Result<(), RoutineFileError> {
    // Validate through the same parser the scheduler fires on — never write a
    // routine the scheduler would silently drop (stint 0572).
    if parse_schedule(schedule).is_none() {
        return Err(RoutineFileError::BadSchedule(schedule.to_string()));
    }
    let path = &write_destination(root, path)?;
    let mut doc = read_doc(path, true)?;
    let tables = routine_tables_mut(&mut doc, path)?;
    if tables.iter().any(|t| table_name(t) == Some(name)) {
        return Err(RoutineFileError::DuplicateName(name.to_string()));
    }
    let mut table = toml_edit::Table::new();
    table["name"] = toml_edit::value(name);
    table["command"] = toml_edit::value(command);
    table["schedule"] = toml_edit::value(schedule);
    if let Some(ctx) = context.filter(|c| !c.is_empty()) {
        table["context"] = toml_edit::value(ctx);
    }
    if ephemeral {
        table["ephemeral"] = toml_edit::value(true);
    }
    tables.push(table);
    atomic_write(path, &doc.to_string())
}

fn remove_routine_from_file(root: &Path, path: &Path, name: &str) -> Result<(), RoutineFileError> {
    let path = &write_destination(root, path)?;
    let mut doc = read_doc(path, false)?;
    let tables = routine_tables_mut(&mut doc, path)?;
    let Some(idx) = tables.iter().position(|t| table_name(t) == Some(name)) else {
        return Err(RoutineFileError::UnknownName {
            name: name.to_string(),
            available: names_of(tables),
        });
    };
    tables.remove(idx);
    atomic_write(path, &doc.to_string())
}

fn set_routine_enabled_in_file(
    root: &Path,
    path: &Path,
    name: &str,
    enabled: bool,
) -> Result<(), RoutineFileError> {
    let path = &write_destination(root, path)?;
    let mut doc = read_doc(path, false)?;
    let tables = routine_tables_mut(&mut doc, path)?;
    let Some(table) = tables.iter_mut().find(|t| table_name(t) == Some(name)) else {
        return Err(RoutineFileError::UnknownName {
            name: name.to_string(),
            available: names_of(tables),
        });
    };
    if enabled {
        // Enabled is the default — drop the key so the file returns to its
        // untouched shape rather than accumulating `enabled = true` lines.
        table.remove("enabled");
    } else {
        table["enabled"] = toml_edit::value(false);
    }
    atomic_write(path, &doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routines_path(dir: &Path) -> PathBuf {
        dir.join("routines.toml")
    }

    #[test]
    fn add_writes_a_file_the_scheduler_parses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = routines_path(tmp.path());
        add_routine_to_file(
            tmp.path(),
            &path,
            "sync",
            "./sync.sh",
            "daily at 09:00",
            Some("work"),
            true,
        )
        .expect("add succeeds");

        // Host and CLI read the same struct — the written file must parse
        // through the scheduler-owned RoutinesConfig (stint 0574).
        let config: RoutinesConfig =
            toml::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parses");
        assert_eq!(config.routine.len(), 1);
        let r = &config.routine[0];
        assert_eq!(r.name, "sync");
        assert_eq!(r.command, "./sync.sh");
        assert_eq!(r.schedule, "daily at 09:00");
        assert_eq!(r.context, "work");
        assert!(r.ephemeral);
        assert!(r.enabled, "enabled defaults to true");
    }

    #[test]
    fn add_rejects_duplicate_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = routines_path(tmp.path());
        add_routine_to_file(
            tmp.path(),
            &path,
            "sync",
            "true",
            "every 2 hours",
            None,
            false,
        )
        .expect("first add succeeds");
        let err = add_routine_to_file(
            tmp.path(),
            &path,
            "sync",
            "false",
            "every 1 hour",
            None,
            false,
        )
        .expect_err("duplicate must be rejected");
        assert!(matches!(err, RoutineFileError::DuplicateName(_)), "{err}");
        assert!(err.to_string().contains("sync"), "{err}");
    }

    #[test]
    fn add_rejects_unparseable_schedule() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = routines_path(tmp.path());
        let err = add_routine_to_file(
            tmp.path(),
            &path,
            "sync",
            "true",
            "every fortnight",
            None,
            false,
        )
        .expect_err("bad schedule must be rejected");
        assert!(matches!(err, RoutineFileError::BadSchedule(_)), "{err}");
        assert!(!path.exists(), "no file may be written on rejection");
    }

    #[test]
    fn disable_then_scheduler_load_skips_the_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let dir = root.join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&dir).expect("create channel dir");
        let path = dir.join("routines.toml");
        add_routine_to_file(
            tmp.path(),
            &path,
            "sync",
            "true",
            "every 2 hours",
            None,
            false,
        )
        .expect("add succeeds");

        let mut s = crate::host::scheduler::Scheduler::new();
        s.load_from_root(root);
        assert_eq!(s.entries.len(), 1, "enabled routine loads");

        set_routine_enabled_in_file(tmp.path(), &path, "sync", false).expect("disable succeeds");
        let mut s = crate::host::scheduler::Scheduler::new();
        assert!(
            s.load_from_root(root).is_empty(),
            "a disabled routine is not a load failure"
        );
        assert!(
            s.entries.is_empty(),
            "disabled routine must never become a SchedulerEntry"
        );

        set_routine_enabled_in_file(tmp.path(), &path, "sync", true).expect("enable succeeds");
        let mut s = crate::host::scheduler::Scheduler::new();
        s.load_from_root(root);
        assert_eq!(s.entries.len(), 1, "re-enabled routine loads again");
    }

    #[test]
    fn comments_survive_disable_round_trip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = routines_path(tmp.path());
        let original = "# my routines — do not touch\n\n[[routine]]\n# fires every morning\nname = \"sync\" # the important one\ncommand = \"./sync.sh\"\nschedule = \"daily at 09:00\"\n";
        std::fs::write(&path, original).expect("write");

        set_routine_enabled_in_file(tmp.path(), &path, "sync", false).expect("disable succeeds");
        let disabled = std::fs::read_to_string(&path).expect("read");
        assert_eq!(
            disabled,
            format!("{original}enabled = false\n"),
            "disable must only add the enabled key"
        );

        set_routine_enabled_in_file(tmp.path(), &path, "sync", true).expect("enable succeeds");
        let enabled = std::fs::read_to_string(&path).expect("read");
        assert_eq!(
            enabled, original,
            "enable must restore the file byte-for-byte"
        );
    }

    #[test]
    fn remove_unknown_name_lists_available() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = routines_path(tmp.path());
        add_routine_to_file(
            tmp.path(),
            &path,
            "sync",
            "true",
            "every 2 hours",
            None,
            false,
        )
        .expect("add succeeds");
        let err =
            remove_routine_from_file(tmp.path(), &path, "ghost").expect_err("unknown name errors");
        match &err {
            RoutineFileError::UnknownName { available, .. } => {
                assert_eq!(available, &vec!["sync".to_string()]);
            }
            other => panic!("expected UnknownName, got {other:?}"),
        }
        assert!(err.to_string().contains("sync"), "{err}");
    }

    #[test]
    fn remove_deletes_only_the_named_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = routines_path(tmp.path());
        add_routine_to_file(tmp.path(), &path, "a", "true", "every 2 hours", None, false)
            .expect("add a");
        add_routine_to_file(tmp.path(), &path, "b", "true", "every 1 hour", None, false)
            .expect("add b");
        remove_routine_from_file(tmp.path(), &path, "a").expect("remove a");
        let config: RoutinesConfig =
            toml::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parses");
        assert_eq!(config.routine.len(), 1);
        assert_eq!(config.routine[0].name, "b");
    }

    #[test]
    fn workspace_resolution_walks_up_from_subdirectory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join(crate::config::workspace_channel_dir()))
            .expect("create channel dir");
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).expect("create nested dirs");
        let resolved = crate::app::registry::resolve_workspace_root(&nested)
            .expect("nested subdirectory must resolve to the workspace root");
        assert_eq!(resolved, root);
    }

    // ── symlinked routines.toml (stint 1992) ─────────────────────────────────

    const SEED: &str = "# kept by hand\n";

    /// A workspace root at `<tmp>/<name>` with its channel dir, and the path
    /// where its routines.toml lives.
    fn workspace(tmp: &Path, name: &str) -> (PathBuf, PathBuf) {
        let root = tmp.join(name);
        let channel = root.join("channel");
        std::fs::create_dir_all(&channel).expect("create channel dir");
        let path = channel.join("routines.toml");
        (root, path)
    }

    fn seed(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).expect("create target dir");
        std::fs::write(path, SEED).expect("seed target");
    }

    fn add_sync(root: &Path, path: &Path) -> Result<(), RoutineFileError> {
        add_routine_to_file(root, path, "sync", "true", "every 2 hours", None, false)
    }

    fn assert_has_sync(path: &Path) {
        let body = std::fs::read_to_string(path).expect("read target");
        assert!(body.contains(SEED), "hand-written text kept: {body}");
        let config: RoutinesConfig = toml::from_str(&body).expect("target parses");
        assert_eq!(config.routine.len(), 1, "{body}");
        assert_eq!(config.routine[0].name, "sync");
    }

    fn assert_no_temp_in(dir: &Path) {
        let residue: Vec<_> = std::fs::read_dir(dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(residue.is_empty(), "temp residue: {residue:?}");
    }

    /// Refused: the link still points where it did and the target is untouched.
    fn assert_refused(
        result: Result<(), RoutineFileError>,
        link: &Path,
        link_dest: &Path,
        target: &Path,
        target_before: Option<&[u8]>,
    ) -> String {
        let err = result.expect_err("write must be refused").to_string();
        assert!(err.contains(&link.display().to_string()), "{err}");
        assert!(link.is_symlink(), "link replaced by a regular file");
        assert_eq!(std::fs::read_link(link).unwrap(), link_dest);
        assert_eq!(std::fs::read(target).ok().as_deref(), target_before);
        err
    }

    #[test]
    fn add_through_a_link_inside_the_workspace_writes_the_target_and_keeps_the_link() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, link) = workspace(tmp.path(), "ws");
        let target = root.join("shared").join("routines.toml");
        seed(&target);
        let dest = Path::new("../shared/routines.toml");
        std::os::unix::fs::symlink(dest, &link).unwrap();

        add_sync(&root, &link).expect("write through");

        assert_eq!(std::fs::read_link(&link).unwrap(), dest);
        assert_has_sync(&target);
        assert_no_temp_in(target.parent().unwrap());
        assert_no_temp_in(link.parent().unwrap());

        // Every verb writes through, not only add.
        set_routine_enabled_in_file(&root, &link, "sync", false).expect("disable");
        remove_routine_from_file(&root, &link, "sync").expect("remove");
        assert_eq!(std::fs::read_link(&link).unwrap(), dest);
        let body = std::fs::read_to_string(&target).unwrap();
        assert!(body.contains(SEED), "{body}");
        let config: RoutinesConfig = toml::from_str(&body).expect("target parses");
        assert!(config.routine.is_empty(), "{body}");
    }

    #[test]
    fn a_chain_of_links_that_stays_inside_the_workspace_is_written_through() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, link) = workspace(tmp.path(), "ws");
        let target = root.join("shared").join("routines.toml");
        seed(&target);
        let middle = root.join("middle.toml");
        std::os::unix::fs::symlink(&target, &middle).unwrap();
        std::os::unix::fs::symlink(&middle, &link).unwrap();

        add_sync(&root, &link).expect("write through");

        assert_eq!(std::fs::read_link(&link).unwrap(), middle);
        assert_eq!(std::fs::read_link(&middle).unwrap(), target);
        assert_has_sync(&target);
    }

    #[test]
    fn a_link_out_of_the_workspace_is_refused_and_nothing_is_written() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, link) = workspace(tmp.path(), "ws");
        let outside = tmp.path().join("dotfiles").join("routines.toml");
        seed(&outside);
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let err = assert_refused(
            add_sync(&root, &link),
            &link,
            &outside,
            &outside,
            Some(SEED.as_bytes()),
        );
        let resolved = std::fs::canonicalize(&outside).unwrap();
        assert!(err.contains(&resolved.display().to_string()), "{err}");
        assert!(err.contains("inside this workspace"), "{err}");
        for verb in [
            set_routine_enabled_in_file(&root, &link, "sync", false),
            remove_routine_from_file(&root, &link, "sync"),
        ] {
            assert_refused(verb, &link, &outside, &outside, Some(SEED.as_bytes()));
        }
        assert_no_temp_in(outside.parent().unwrap());
        assert_no_temp_in(link.parent().unwrap());
    }

    #[test]
    fn a_chain_that_escapes_on_the_second_hop_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, link) = workspace(tmp.path(), "ws");
        let outside = tmp.path().join("elsewhere").join("routines.toml");
        seed(&outside);
        let middle = root.join("middle.toml");
        std::os::unix::fs::symlink(&outside, &middle).unwrap();
        std::os::unix::fs::symlink(&middle, &link).unwrap();

        assert_refused(
            add_sync(&root, &link),
            &link,
            &middle,
            &outside,
            Some(SEED.as_bytes()),
        );
        assert_eq!(std::fs::read_link(&middle).unwrap(), outside);
    }

    #[test]
    fn a_sibling_directory_sharing_the_root_name_prefix_is_outside() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, link) = workspace(tmp.path(), "root");
        let evil = tmp.path().join("root-evil").join("routines.toml");
        seed(&evil);
        std::os::unix::fs::symlink(&evil, &link).unwrap();

        assert_refused(
            add_sync(&root, &link),
            &link,
            &evil,
            &evil,
            Some(SEED.as_bytes()),
        );
    }

    #[test]
    fn a_dangling_link_errors_naming_the_path_and_writes_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, link) = workspace(tmp.path(), "ws");
        let missing = root.join("gone").join("routines.toml");
        std::os::unix::fs::symlink(&missing, &link).unwrap();

        assert_refused(add_sync(&root, &link), &link, &missing, &missing, None);
        assert!(!missing.parent().unwrap().exists(), "no target dir created");
        assert_no_temp_in(link.parent().unwrap());
    }

    #[test]
    fn a_link_loop_errors_naming_the_path_and_writes_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, link) = workspace(tmp.path(), "ws");
        let other = root.join("other.toml");
        std::os::unix::fs::symlink(&link, &other).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();

        assert_refused(add_sync(&root, &link), &link, &other, &other, None);
        assert_eq!(std::fs::read_link(&other).unwrap(), link);
    }

    #[test]
    fn a_link_to_a_directory_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, link) = workspace(tmp.path(), "ws");
        let dir = root.join("shared");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&dir, &link).unwrap();

        let err = add_sync(&root, &link).expect_err("directory target refused");
        assert!(
            err.to_string().contains(&link.display().to_string()),
            "{err}"
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), dir);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    /// A channel folder that links out of the workspace (stint 2006).
    #[test]
    fn a_channel_folder_linked_out_of_the_workspace_is_refused_and_nothing_is_written() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let outside = tmp.path().join("dotfiles");
        let outside_file = outside.join("routines.toml");
        seed(&outside_file);
        let channel = root.join("channel");
        std::os::unix::fs::symlink(&outside, &channel).unwrap();
        let path = channel.join("routines.toml");

        let err = add_sync(&root, &path)
            .expect_err("write must be refused")
            .to_string();
        assert!(err.contains(&channel.display().to_string()), "{err}");
        let resolved = std::fs::canonicalize(&outside).unwrap();
        assert!(err.contains(&resolved.display().to_string()), "{err}");
        assert!(err.contains("inside this workspace"), "{err}");
        for verb in [
            set_routine_enabled_in_file(&root, &path, "sync", false),
            remove_routine_from_file(&root, &path, "sync"),
        ] {
            verb.expect_err("every verb refused");
        }
        assert_eq!(std::fs::read_link(&channel).unwrap(), outside);
        assert_eq!(std::fs::read(&outside_file).unwrap(), SEED.as_bytes());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn a_channel_folder_linked_inside_the_workspace_is_written_through() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("ws");
        let shared = root.join("shared");
        let target = shared.join("routines.toml");
        seed(&target);
        let channel = root.join("channel");
        std::os::unix::fs::symlink(&shared, &channel).unwrap();
        let path = channel.join("routines.toml");

        add_sync(&root, &path).expect("write through");

        assert_eq!(std::fs::read_link(&channel).unwrap(), shared);
        assert_has_sync(&target);
        assert_no_temp_in(&shared);
    }

    #[test]
    fn a_plain_routines_file_stays_a_plain_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (root, path) = workspace(tmp.path(), "ws");
        seed(&path);

        add_sync(&root, &path).expect("plain write");

        assert!(!path.is_symlink());
        assert_has_sync(&path);
        assert_no_temp_in(path.parent().unwrap());
    }
}
