use plexi_protocol::ConfigScope;
use std::path::PathBuf;

/// Static registry of all known config keys: (dotted_key, type_name, description).
pub const CONFIG_KEYS: &[(&str, &str, &str)] = &[
    ("core_only", "bool", "Disable all plugins; global profile only, restart required (default false)"),
    (
        "config_version",
        "integer",
        "Config schema version (managed automatically)",
    ),
    ("font_size", "float", "UI font size in points"),
    ("ui_scale", "float", "App-wide UI scale, 0.6-2.0 (default 1.0)"),
    (
        "pane_gap",
        "float",
        "Inter-pane gap width in pixels (clamped 0–20, default 4)",
    ),
    ("pane_corner_radius", "integer", "Pane corner radius in points (0–255, default 6)"),
    (
        "pane_title_font_size",
        "float",
        "Pane title bar font size (clamped 6–32, default 11)",
    ),
    (
        "osc_pane_title",
        "bool",
        "Apply OSC 0/1/2 title sequences as pane names (default true)",
    ),
    (
        "theme_preset",
        "string",
        "Active theme preset name (e.g. dracula, nord, solarized-dark)",
    ),
    (
        "confirm_quit",
        "bool",
        "Triple-press quit confirmation before quitting (default true)",
    ),
    (
        "confirm_close",
        "bool",
        "Confirmation dialog before closing a pane (default true)",
    ),
    (
        "confirm_context_close",
        "bool",
        "Confirmation dialog before closing a context (default true)",
    ),
    (
        "focus_history_depth",
        "integer",
        "Number of focus history entries to retain",
    ),
    ("attention.style", "string", "Attention style: off, subtle, normal (default), loud"),
    ("attention.intensity", "float", "Attention halo and border intensity, 0 to 1 (default 1)"),
    ("attention.dock", "string", "Dock mode: none, badge (default), bounce-once, bounce-until-focused"),
    ("theme.state_preset", "string", "Agent states: default, okabe-ito, high-contrast, mono (default: okabe-ito)"),
    ("theme.state_working", "string", "Agent working color (#rrggbb)"),
    ("theme.state_waiting", "string", "Agent waiting color (#rrggbb)"),
    ("theme.state_blocked", "string", "Agent blocked color (#rrggbb)"),
    ("theme.state_needs_you", "string", "Agent needs you color (#rrggbb)"),
    ("theme.state_interrupted", "string", "Agent interrupted color (#rrggbb)"),
    ("theme.state_error", "string", "Agent error color (#rrggbb)"),
    // theme.*
    (
        "theme.preset",
        "string",
        "Theme preset applied first; individual color fields override",
    ),
    (
        "theme.bg_darkest",
        "string",
        "Darkest background color (#rrggbb)",
    ),
    ("theme.bg_sidebar", "string", "Sidebar background color"),
    ("theme.bg_toolbar", "string", "Toolbar background color"),
    (
        "theme.terminal_bg",
        "string",
        "Terminal pane background color",
    ),
    ("theme.bg_hover", "string", "Hover state background color"),
    (
        "theme.bg_sidebar_hover",
        "string",
        "Sidebar hover background color",
    ),
    (
        "theme.bg_active",
        "string",
        "Active/selected element background color",
    ),
    ("theme.text_primary", "string", "Primary text color"),
    ("theme.text_dim", "string", "Dimmed text color"),
    ("theme.text_section", "string", "Section header text color"),
    ("theme.accent", "string", "Accent/highlight color"),
    ("theme.border", "string", "Border color"),
    (
        "theme.foreground",
        "string",
        "Terminal foreground (ANSI default)",
    ),
    (
        "theme.background",
        "string",
        "Terminal background (ANSI default)",
    ),
    ("theme.black", "string", "ANSI black"),
    ("theme.red", "string", "ANSI red"),
    ("theme.green", "string", "ANSI green"),
    ("theme.yellow", "string", "ANSI yellow"),
    ("theme.blue", "string", "ANSI blue"),
    ("theme.magenta", "string", "ANSI magenta"),
    ("theme.cyan", "string", "ANSI cyan"),
    ("theme.white", "string", "ANSI white"),
    ("theme.bright_black", "string", "ANSI bright black"),
    ("theme.bright_red", "string", "ANSI bright red"),
    ("theme.bright_green", "string", "ANSI bright green"),
    ("theme.bright_yellow", "string", "ANSI bright yellow"),
    ("theme.bright_blue", "string", "ANSI bright blue"),
    ("theme.bright_magenta", "string", "ANSI bright magenta"),
    ("theme.bright_cyan", "string", "ANSI bright cyan"),
    ("theme.bright_white", "string", "ANSI bright white"),
    (
        "theme.bright_foreground",
        "string",
        "ANSI bright foreground",
    ),
    (
        "theme.pip_working",
        "string",
        "Activity pip color when working",
    ),
    ("theme.pip_idle", "string", "Activity pip color when idle"),
    (
        "theme.pip_blocked",
        "string",
        "Activity pip color when blocked",
    ),
    (
        "theme.pip_dim",
        "float",
        "Opacity multiplier for unfocused pips (default 0.45)",
    ),
    // effects.*
    ("effects.crt", "bool", "CRT scanline overlay effect"),
    ("effects.ghost", "bool", "Ghost (unfocused pane dim) effect"),
    (
        "effects.ghost_opacity",
        "float",
        "Opacity for unfocused panes when ghost enabled (0–1, default 0.75)",
    ),
    // terminal.*
    (
        "terminal.minimum_contrast",
        "float",
        "Minimum text contrast ratio 1.0–21.0; lifts low-contrast plugin colors, 1.0 = off (default 3.0)",
    ),
    (
        "terminal.open_in_plexi",
        "bool",
        "Plain `open PATH` in a new pane shows PATH in a Plexi pane when Plexi has a view for it (default true)",
    ),
    // log.*
    ("log.level", "string", "Log level: error, warn, info, debug"),
    (
        "log.retention_days",
        "integer",
        "How many days to retain log files",
    ),
    (
        "cloud.retain_local_history",
        "bool",
        "Also delete local ledger rows and assistant conversations older than 30 days (default false)",
    ),
    // notifications.*
    (
        "notifications.enabled",
        "bool",
        "Master notification switch (default true)",
    ),
    (
        "notifications.focus_mode",
        "bool",
        "Suppress all notification auto-open when true (default false)",
    ),
    // ai.*
    (
        "ai.per_app_daily_usd",
        "float",
        "Per-plugin daily spend cap in USD (default 1.00)",
    ),
    (
        "ai.global_daily_usd",
        "float",
        "Global daily spend cap in USD (default 10.00)",
    ),
    // cli.*
    (
        "cli.tips",
        "bool",
        "Print contextual tips after CLI commands (default true)",
    ),
    // marketplace.*
    (
        "explorer.show_hidden",
        "bool",
        "Show names that start with a dot in the Explorer (default false)",
    ),
    (
        "explorer.folders_first",
        "bool",
        "List folders above files in the Explorer (default false)",
    ),
    (
        "explorer.sort",
        "string",
        "Explorer sort: a column and asc or desc (default \"modified desc\")",
    ),
    (
        "explorer.columns",
        "list",
        "Columns shown beside the name in the Explorer, comma-separated (default size,modified)",
    ),
    (
        "marketplace.registry_url",
        "string",
        "Override catalog index URL",
    ),
    (
        "marketplace.cdn_url",
        "string",
        "Override package CDN base URL",
    ),
    (
        "marketplace.submit_url",
        "string",
        "Publisher submission endpoint",
    ),
    (
        "marketplace.account_backend",
        "string",
        "Account/auth backend selector (\"plexi\" to enable)",
    ),
    (
        "marketplace.account_url",
        "string",
        "Accounts service base URL (default plexiapp.com)",
    ),
    (
        "marketplace.account_email",
        "string",
        "Default email for plexi account login",
    ),
];

fn count_config_keybindings(path: &std::path::Path) -> usize {
    let Ok(data) = std::fs::read_to_string(path) else {
        return 0;
    };
    let Ok(value) = toml::from_str::<toml::Value>(&data) else {
        return 0;
    };
    let Some(table) = value.as_table() else {
        return 0;
    };
    let keys_count = table
        .get("keys")
        .and_then(|v| v.as_table())
        .map_or(0, |t| t.len());
    let kb_count = table
        .get("keybindings")
        .and_then(|v| v.as_table())
        .map_or(0, |t| t.len());
    keys_count + kb_count
}

fn count_commands_entries(path: &std::path::Path) -> usize {
    let Ok(data) = std::fs::read_to_string(path) else {
        return 0;
    };
    let Ok(value) = toml::from_str::<toml::Value>(&data) else {
        return 0;
    };
    value
        .as_table()
        .and_then(|t| t.get("commands"))
        .and_then(|v| v.as_table())
        .map_or(0, |t| t.len())
}

pub fn config_check_report(
    scope: ConfigScope,
    workspace_root: Option<&std::path::Path>,
) -> Result<(String, i32), String> {
    let global_cfg = crate::config::config_path();
    let global_cmds = crate::cli::global_commands_path();

    let mut targets: Vec<(PathBuf, PathBuf, &'static str)> = Vec::new();
    match scope {
        ConfigScope::Global => {
            targets.push((global_cfg, global_cmds, "global"));
        }
        ConfigScope::Workspace => {
            let root = workspace_root.ok_or_else(|| "not inside a Plexi workspace".to_string())?;
            let ws_cfg = crate::config::workspace_config_path(root);
            let ws_cmds = root.join(crate::cli::commands_file());
            targets.push((ws_cfg, ws_cmds, "workspace"));
        }
        ConfigScope::Effective => {
            if let Some(root) = workspace_root {
                let ws_cfg = crate::config::workspace_config_path(root);
                let ws_cmds = root.join(crate::cli::commands_file());
                if ws_cfg != global_cfg {
                    targets.push((ws_cfg, ws_cmds, "workspace"));
                }
            }
            targets.push((global_cfg, global_cmds, "global"));
        }
    }

    let mut diags = Vec::new();
    if !matches!(scope, ConfigScope::Workspace) {
        let legacy = crate::config::config_dir().join("relay.toml");
        if legacy.exists() {
            diags.push(crate::config::ConfigDiagnostic::InvalidValue {
                path: legacy.display().to_string(),
                key: "relay".into(),
                error: "was removed; delete this file".into(),
            });
        }
    }
    let mut file_lines = Vec::new();
    let mut total_files = 0usize;
    let mut total_commands = 0usize;
    let mut total_keybindings = 0usize;

    for (cfg_path, cmds_path, scope_label) in &targets {
        total_files += 2;
        if *scope_label == "workspace" {
            diags.extend(crate::config::validate_workspace_from_path(
                &crate::config::config_path(),
                cfg_path,
            ));
            if let Ok(data) = std::fs::read_to_string(cfg_path) {
                if let Ok(table) = toml::from_str::<toml::Table>(&data) {
                    for key in [
                        "focus_history_depth",
                        "cli",
                        "explorer",
                        "file_handlers",
                        "config_version",
                    ] {
                        if table.contains_key(key) {
                            diags.push(crate::config::ConfigDiagnostic::WorkspaceGlobalOnly {
                                path: cfg_path.display().to_string(),
                                key: key.to_owned(),
                            });
                        }
                    }
                    if table
                        .get("permissions")
                        .and_then(|permissions| permissions.get("assistant_mode"))
                        .is_some()
                    {
                        diags.push(crate::config::ConfigDiagnostic::WorkspaceGlobalOnly {
                            path: cfg_path.display().to_string(),
                            key: "permissions.assistant_mode".to_owned(),
                        });
                    }
                }
            }
        } else {
            diags.extend(crate::config::validate_from_path(cfg_path));
        }
        diags.extend(crate::config::validate_commands_from_path(cmds_path));

        let kb_count = count_config_keybindings(cfg_path);
        let cmd_count = count_commands_entries(cmds_path);
        total_keybindings += kb_count;
        total_commands += cmd_count;

        let cfg_status = if cfg_path.exists() {
            "valid"
        } else {
            "not present (defaults)"
        };
        let cmds_status = if cmds_path.exists() {
            "valid"
        } else {
            "not present"
        };
        file_lines.push(format!(
            "✓ {} ({scope_label}): {cfg_status} ({kb_count} keybindings)",
            cfg_path.display()
        ));
        file_lines.push(format!(
            "✓ {} ({scope_label}): {cmds_status} ({cmd_count} commands)",
            cmds_path.display()
        ));
    }

    if let [(workspace, _, "workspace"), (global, _, "global")] = targets.as_slice() {
        diags.extend(crate::config::validate_merged_key_bindings(
            global, workspace,
        ));
    }

    if diags.is_empty() {
        let mut out = file_lines.join("\n");
        out.push('\n');
        out.push_str(&format!(
            "OK: {total_files} files checked, {total_commands} commands, {total_keybindings} keybindings\n"
        ));
        return Ok((out, 0));
    }

    let has_errors = diags.iter().any(|d| d.is_error());
    let mut out = String::new();
    for d in &diags {
        if d.is_error() {
            out.push_str(&format!("✗ {d}\n"));
        } else {
            out.push_str(&format!("⚠ {d}\n"));
        }
    }
    if !has_errors {
        out.push_str(&format!(
            "OK (with warnings): {total_files} files checked, {total_commands} commands, {total_keybindings} keybindings\n"
        ));
    }

    Ok((out, if has_errors { 1 } else { 0 }))
}

pub fn config_check(scope: ConfigScope) -> i32 {
    log::info!("config_check: validating config files scope={scope:?}");
    let ws_root = crate::config::active_workspace_root();
    match config_check_report(scope, ws_root.as_deref()) {
        Ok((report, code)) => {
            if code == 0 {
                print!("{report}");
            } else {
                eprint!("{report}");
            }
            code
        }
        Err(msg) => {
            eprintln!("error: {msg}");
            1
        }
    }
}

pub fn config_edit(scope: ConfigScope) -> i32 {
    // In a pane the host opens it in Plexi's editor, as Cmd+, does. A host
    // that refuses or never answers is the error: no second editor appears.
    if std::env::var_os("PLEXI_PANE_ID").is_some() && super::command_socket_available() {
        log::info!("config_edit: opening in the Plexi editor scope={scope:?}");
        let request = plexi_protocol::HostRequest::ConfigOpen {
            scope,
            response_file: String::new(),
        };
        let payload = match serde_json::to_value(&request) {
            Ok(payload) => payload,
            Err(error) => {
                eprintln!("error: internal: config open request did not serialize: {error}");
                return 1;
            }
        };
        return match super::request(
            payload,
            "config-open",
            "config open",
            super::OutputMode::Text,
        ) {
            Ok(receipt) => {
                println!("{receipt}");
                0
            }
            Err(code) => code,
        };
    }
    let path = match writable_config_path(scope) {
        Ok(path) => path,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 1;
        }
    };
    log::info!(
        "config_edit: opening {} in editor scope={scope:?}",
        path.display()
    );

    if let Some(editor_env) = crate::host::env::var("EDITOR") {
        if editor_env.trim().is_empty() {
            log::warn!("config_edit: EDITOR is set but empty, falling through to system default");
        } else {
            let mut parts = editor_env.split_whitespace();
            if let Some(editor_bin) = parts.next() {
                let args: Vec<&str> = parts.collect();
                match crate::host::env::command(editor_bin)
                    .args(&args)
                    .arg(&path)
                    .status()
                {
                    Ok(status) if status.success() => return 0,
                    Ok(status) => {
                        eprintln!(
                            "error: editor {editor_bin:?} exited with status {}",
                            status.code().unwrap_or(1)
                        );
                        return status.code().unwrap_or(1);
                    }
                    Err(e) => {
                        eprintln!("error: could not launch editor {editor_bin:?}: {e}");
                        return 1;
                    }
                }
            }
        }
    }

    // No $EDITOR set — use the fallback chain: VS Code → system default → TextEdit
    if crate::config::open_file_with_fallback(&path) {
        0
    } else {
        eprintln!("error: could not open {:?} — install VS Code, set $EDITOR, or ensure a default text editor is configured", path);
        1
    }
}

pub fn config_get(key: &str, scope: ConfigScope, json: bool) -> i32 {
    log::info!("config_get: resolving key={key} scope={scope:?} json={json}");

    // Load the selected config as a raw TOML value and walk the dot-separated key.
    let paths = match config_paths_for_scope(scope, false) {
        Ok(paths) => paths,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 1;
        }
    };
    config_get_from_paths_with_json(key, &paths, json)
}

#[cfg(test)]
fn config_get_from_paths(key: &str, paths: &[PathBuf]) -> i32 {
    config_get_from_paths_with_json(key, paths, false)
}

fn config_get_from_paths_with_json(key: &str, paths: &[PathBuf], json: bool) -> i32 {
    if json && key == "agents" {
        match resolved_agents_json(paths) {
            Ok(value) => {
                println!("{value}");
                return 0;
            }
            Err(error) => {
                eprintln!("error: {error}");
                return 1;
            }
        }
    }
    let mut root = toml::Value::Table(toml::map::Map::new());
    for path in paths {
        match std::fs::read_to_string(path) {
            Ok(data) => match toml::from_str::<toml::Value>(&data) {
                Ok(val) => toml_merge(&mut root, val),
                Err(e) => {
                    eprintln!("error: could not parse {}: {e}", path.display());
                    return 1;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!("error: could not read {}: {e}", path.display());
                return 1;
            }
        }
    }

    let current = match resolve_dotted_key(&root, key) {
        Ok(value) => value,
        Err(DottedKeyError::Missing(segment)) => {
            eprintln!(
                "error: config key {key:?} not set (no value at {segment:?} in the current config)"
            );
            return 1;
        }
        Err(DottedKeyError::NotATable) => {
            eprintln!("error: config key {key:?} not found (path traverses a non-table value)");
            return 1;
        }
    };

    println!("{}", toml_value_to_string(current));
    0
}

/// The valid `[agents.<name>]` entries after the global + workspace merge.
fn resolved_agents_json(paths: &[PathBuf]) -> Result<String, String> {
    let mut config = crate::config::PlexiConfig::default();
    for path in paths {
        match crate::config::PlexiConfig::load_from_path_for_cli(path) {
            Ok(Some(next)) => config.overlay_for_cli(next),
            Ok(None) => {}
            Err(error) => return Err(format!("could not parse {}: {error}", path.display())),
        }
    }
    serde_json::to_string(&config.agent_entries())
        .map_err(|error| format!("could not serialize resolved agents: {error}"))
}

/// Recursively merge `src` on top of `dst` — table keys in `src` override `dst`;
/// non-table values replace outright.
fn toml_merge(dst: &mut toml::Value, src: toml::Value) {
    match (dst, src) {
        (toml::Value::Table(dst_table), toml::Value::Table(src_table)) => {
            for (k, v) in src_table {
                let entry = dst_table
                    .entry(k)
                    .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
                toml_merge(entry, v);
            }
        }
        (dst, src) => *dst = src,
    }
}

/// Format a TOML value as a plain string for CLI output.
fn toml_value_to_string(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => f.to_string(),
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::Datetime(dt) => dt.to_string(),
        toml::Value::Array(_) | toml::Value::Table(_) => v.to_string(),
    }
}

pub fn config_reset(scope: ConfigScope) -> i32 {
    let path = match writable_config_path(scope) {
        Ok(path) => path,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 1;
        }
    };
    config_reset_at_path(&path, scope)
}

fn config_reset_at_path(path: &std::path::Path, scope: ConfigScope) -> i32 {
    log::info!(
        "config_reset: writing default config to {} scope={scope:?}",
        path.display()
    );
    match write_default_config(path) {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("error: {msg}");
            1
        }
    }
}

fn writable_config_path(scope: ConfigScope) -> Result<PathBuf, String> {
    config_path_for_scope(scope, crate::config::active_workspace_root().as_deref())
}

fn config_paths_for_scope(
    scope: ConfigScope,
    _include_missing_workspace: bool,
) -> Result<Vec<PathBuf>, String> {
    let workspace = crate::config::active_workspace_root();
    match scope {
        ConfigScope::Global => Ok(vec![crate::config::config_path()]),
        ConfigScope::Workspace => Ok(vec![config_path_for_scope(scope, workspace.as_deref())?]),
        // Machine-readable reads match the host's field-level global + workspace
        // merge, so `config get --json agents` is safe for pi-plexi in a workspace.
        ConfigScope::Effective => Ok(match workspace {
            Some(root) => vec![
                crate::config::config_path(),
                crate::config::workspace_config_path(&root),
            ],
            None => vec![crate::config::config_path()],
        }),
    }
}

/// Resolve the one config file selected by a config command. With no explicit
/// scope flag, every config verb targets the active workspace when there is
/// one and the channel-global config otherwise.
fn config_path_for_scope(
    scope: ConfigScope,
    workspace_root: Option<&std::path::Path>,
) -> Result<PathBuf, String> {
    match scope {
        ConfigScope::Global => Ok(crate::config::config_path()),
        ConfigScope::Workspace => {
            let root = workspace_root.ok_or_else(|| "not inside a Plexi workspace".to_string())?;
            Ok(crate::config::workspace_config_path(root))
        }
        ConfigScope::Effective => Ok(workspace_root.map_or_else(
            crate::config::config_path,
            crate::config::workspace_config_path,
        )),
    }
}

fn write_default_config(path: &std::path::Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Err(format!(
                "could not create config dir {}: {e}",
                parent.display()
            ));
        }
    }
    if path.exists() {
        let bak = path.with_extension("toml.bak");
        if let Err(e) = std::fs::copy(path, &bak) {
            return Err(format!(
                "could not back up config to {}: {e}",
                bak.display()
            ));
        }
        eprintln!("backed up existing config to {}", bak.display());
    }
    match std::fs::write(path, crate::config::CONFIG_TEMPLATE) {
        Ok(()) => {
            eprintln!("✓ wrote default config to {}", path.display());
            Ok(())
        }
        Err(e) => Err(format!("could not write config: {e}")),
    }
}

pub fn config_list(scope: ConfigScope, json: bool) -> i32 {
    log::info!("config_list: scope={scope:?} json={json}");
    let paths = match config_paths_for_scope(scope, false) {
        Ok(paths) => paths,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 1;
        }
    };
    let mut root = toml::Value::Table(toml::map::Map::new());
    for path in paths {
        match std::fs::read_to_string(&path) {
            Ok(data) => match toml::from_str::<toml::Value>(&data) {
                Ok(val) => toml_merge(&mut root, val),
                Err(e) => {
                    eprintln!("error: could not parse {}: {e}", path.display());
                    return 1;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!("error: could not read {}: {e}", path.display());
                return 1;
            }
        }
    }

    if json {
        let mut arr = Vec::new();
        for (key, type_name, description) in CONFIG_KEYS {
            let value = resolve_dotted_key(&root, key)
                .ok()
                .map(toml_value_to_string)
                .unwrap_or_default();
            arr.push(serde_json::json!({
                "key": key,
                "type": type_name,
                "value": value,
                "description": description,
            }));
        }
        match serde_json::to_string_pretty(&arr) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("error: could not serialize JSON: {e}");
                return 1;
            }
        }
    } else {
        for (key, type_name, description) in CONFIG_KEYS {
            let value = resolve_dotted_key(&root, key)
                .ok()
                .map(toml_value_to_string)
                .unwrap_or_default();
            println!("{key}\t{type_name}\t{value}\t{description}");
        }
    }
    0
}

pub fn config_set(pairs: &[String], scope: ConfigScope) -> i32 {
    log::info!("config_set: {} pair(s) scope={scope:?}", pairs.len());

    let path = match writable_config_path(scope) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("error: {msg}");
            return 1;
        }
    };

    config_set_at_path(pairs, &path)
}

fn config_set_at_path(pairs: &[String], path: &std::path::Path) -> i32 {
    let creating = !path.exists();
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::config::CONFIG_TEMPLATE.to_string()
        }
        Err(e) => {
            eprintln!("error: could not read {}: {e}", path.display());
            return 1;
        }
    };

    let mut doc: toml_edit::DocumentMut = match raw.parse() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: could not parse {}: {e}", path.display());
            return 1;
        }
    };

    for pair in pairs {
        let (key, raw_value) = match pair.split_once('=') {
            Some(kv) => kv,
            None => {
                eprintln!("error: argument {pair:?} is not in KEY=VALUE form");
                return 1;
            }
        };

        // Look up the expected type from the registry.
        let type_name = CONFIG_KEYS
            .iter()
            .find(|(k, _, _)| *k == key)
            .map(|(_, t, _)| *t);

        let toml_val = match parse_value_for_type(raw_value, type_name) {
            Ok(v) => v,
            Err(msg) => {
                eprintln!("error: {key}: {msg}");
                return 1;
            }
        };

        let segments: Vec<&str> = key.split('.').collect();
        if let Err(msg) = crate::config::edit::set_value(&mut doc, &segments, toml_val) {
            eprintln!("error: {key}: {msg}");
            return 1;
        }
        log::info!(
            "config_set: key={key} value_chars={}",
            raw_value.chars().count()
        );
    }

    let edited = doc.to_string();
    for diag in crate::config::validate_text(&edited, path) {
        if let crate::config::ConfigDiagnostic::InvalidValue { key, error, .. } = &diag {
            if pairs
                .iter()
                .any(|p| p.split_once('=').is_some_and(|(k, _)| k == key))
            {
                eprintln!("error: {key}: {error}");
                return 1;
            }
        }
    }

    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!(
                "error: could not create config dir {}: {e}",
                parent.display()
            );
            return 1;
        }
    }
    if let Err(e) = std::fs::write(path, edited) {
        eprintln!("error: could not write {}: {e}", path.display());
        return 1;
    }
    if creating {
        eprintln!(
            "warning: created default config at {} and wrote the requested setting(s)",
            path.display()
        );
    } else {
        eprintln!("✓ wrote {}", path.display());
    }
    0
}

/// Why a dotted key path did not resolve, carrying the segment that failed.
enum DottedKeyError<'a> {
    /// The enclosing table has no entry under this segment.
    Missing(&'a str),
    /// The walk hit a value that is not a table before reaching the leaf.
    NotATable,
}

/// Walk a dotted key path in a TOML value tree, returning a reference to the
/// leaf or the segment at which the walk failed.
fn resolve_dotted_key<'a, 'k>(
    root: &'a toml::Value,
    key: &'k str,
) -> Result<&'a toml::Value, DottedKeyError<'k>> {
    let mut current = root;
    for segment in key.split('.') {
        match current {
            toml::Value::Table(t) => {
                current = t.get(segment).ok_or(DottedKeyError::Missing(segment))?
            }
            _ => return Err(DottedKeyError::NotATable),
        }
    }
    Ok(current)
}

/// Parse a string value into the correct TOML edit value based on the key's declared type.
fn parse_value_for_type(raw: &str, type_name: Option<&str>) -> Result<toml_edit::Value, String> {
    match type_name {
        Some("bool") => raw
            .parse::<bool>()
            .map(toml_edit::Value::from)
            .map_err(|_| format!("expected bool (true/false), got {raw:?}")),
        Some("integer") => raw
            .parse::<i64>()
            .map(toml_edit::Value::from)
            .map_err(|_| format!("expected integer, got {raw:?}")),
        Some("float") => raw
            .parse::<f64>()
            .map(toml_edit::Value::from)
            .map_err(|_| format!("expected float, got {raw:?}")),
        Some("list") => Ok(toml_edit::Value::Array(
            raw.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect(),
        )),
        // string or unknown key: store as string
        _ => Ok(toml_edit::Value::from(raw)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake `$EDITOR` that records the path it was given, and the host env
    /// that names it. `config_edit` reads `EDITOR` through that env.
    fn recording_editor() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        crate::host::env::TestEnvGuard,
    ) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("editor-ran");
        let editor = dir.path().join("editor");
        std::fs::write(
            &editor,
            format!("#!/bin/sh\nprintf %s \"$1\" > '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o700)).unwrap();
        let env = crate::host::env::set_test_env(crate::host::env::HostEnv::resolve(
            [("EDITOR".into(), editor.into_os_string())],
            Some("/usr/bin:/bin".into()),
            None,
        ));
        (dir, marker, env)
    }

    /// A host on `PLEXI_SOCKET` that answers one request with `reply`
    /// (`None`: closes without answering) and hands back what it was sent.
    fn fake_host(
        env: &crate::cli::test_env::SocketEnvGuard,
        dir: &std::path::Path,
        reply: Option<&'static str>,
    ) -> std::thread::JoinHandle<serde_json::Value> {
        use std::io::{BufRead, BufReader};
        let socket = dir.join("host.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        env.set(&socket);
        env.set_pane_id("7");
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            // Bounded, so a CLI that never connects fails the test instead of hanging it.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() > deadline {
                            return serde_json::Value::Null;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(e) => panic!("fake host accept: {e}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let payload: serde_json::Value = serde_json::from_str(&line).unwrap();
            if let Some(reply) = reply {
                crate::cli::test_env::hold_reply_stream(&payload, stream);
                let file = payload["response_file"].as_str().unwrap();
                assert!(crate::rpc::write_response(file, reply.as_bytes()));
            }
            payload
        })
    }

    #[test]
    fn config_edit_in_a_pane_asks_the_host_and_never_runs_editor() {
        let env = crate::cli::test_env::socket_env_guard();
        let (dir, marker, _editor) = recording_editor();
        for (scope, wire) in [
            (ConfigScope::Workspace, "workspace"),
            (ConfigScope::Global, "global"),
            (ConfigScope::Effective, "effective"),
        ] {
            let host = fake_host(
                &env,
                dir.path(),
                Some(r#"{"status":"opened","path":"/w/config.toml","pane_id":9}"#),
            );
            assert_eq!(config_edit(scope), 0, "{wire}");
            let sent = host.join().unwrap();
            assert_eq!(sent["type"], "config_open", "{sent}");
            assert_eq!(sent["scope"], wire, "{sent}");
            assert!(sent.get("path").is_none(), "no path on the wire: {sent}");
            std::fs::remove_file(dir.path().join("host.sock")).unwrap();
        }
        assert!(!marker.exists(), "$EDITOR must not run in a pane");
    }

    #[test]
    fn a_refused_or_unanswered_config_open_fails_without_editor() {
        let env = crate::cli::test_env::socket_env_guard();
        let (dir, marker, _editor) = recording_editor();
        let host = fake_host(
            &env,
            dir.path(),
            Some(r#"{"error":"not inside a Plexi workspace","error_code":"not_in_workspace"}"#),
        );
        assert_eq!(config_edit(ConfigScope::Workspace), 1);
        host.join().unwrap();
        std::fs::remove_file(dir.path().join("host.sock")).unwrap();

        let host = fake_host(&env, dir.path(), None);
        assert_ne!(config_edit(ConfigScope::Global), 0, "no answer is an error");
        host.join().unwrap();
        assert!(
            !marker.exists(),
            "no $EDITOR fallback after the host was asked"
        );
    }

    #[test]
    fn config_edit_outside_a_pane_runs_editor() {
        let _env = crate::cli::test_env::socket_env_guard();
        let (_dir, marker, _editor) = recording_editor();
        assert_eq!(config_edit(ConfigScope::Global), 0);
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            crate::config::config_path().display().to_string()
        );
    }

    #[test]
    fn core_only_config_cli_writes_boolean_and_rejects_invalid_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(config_set_at_path(&["core_only=true".into()], &path), 0);
        let raw = std::fs::read_to_string(&path).unwrap();
        let config: crate::config::PlexiConfig = toml::from_str(&raw).unwrap();
        assert_eq!(config.core_only, Some(true));
        assert_eq!(config_set_at_path(&["core_only=typo".into()], &path), 1);
        assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
    }

    #[test]
    fn config_set_rejects_out_of_range_terminal_minimum_contrast() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for bad in ["0.5", "22", "-3"] {
            assert_eq!(
                config_set_at_path(&[format!("terminal.minimum_contrast={bad}")], &path),
                1,
                "{bad} must be rejected"
            );
            assert!(!path.exists(), "nothing may be written for {bad}");
        }
        assert_eq!(
            config_set_at_path(&["terminal.minimum_contrast=1.0".to_string()], &path),
            0
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("minimum_contrast = 1"), "{text}");
    }

    #[test]
    fn config_set_marketplace_urls_keeps_default_config_parseable() {
        let profile = tempfile::tempdir().unwrap();
        let _profile_guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let pairs = vec![
            "marketplace.registry_url=http://127.0.0.1:8765/registry/v1/index.json".to_string(),
            "marketplace.cdn_url=http://127.0.0.1:8765/registry/v1/packages".to_string(),
        ];

        assert_eq!(config_set(&pairs, ConfigScope::Global), 0);

        let path = profile.path().join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        toml::from_str::<toml::Value>(&text).expect("config set must leave valid TOML");
        let diags = crate::config::validate_from_path(&path);
        assert!(diags.is_empty(), "expected no diagnostics, got: {diags:?}");
        assert!(text.contains("[marketplace]"));
        assert!(text.contains("registry_url = \"http://127.0.0.1:8765/registry/v1/index.json\""));
        assert!(text.contains("cdn_url = \"http://127.0.0.1:8765/registry/v1/packages\""));
    }

    #[test]
    fn config_set_writes_explorer_preferences_and_refuses_bad_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let set = |pair: &str| config_set_at_path(&[pair.to_string()], &path);
        for pair in [
            "explorer.show_hidden=true",
            "explorer.sort=name asc",
            "explorer.columns=kind, size",
        ] {
            assert_eq!(set(pair), 0, "{pair}");
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let prefs = crate::config::parse_text(&text).explorer_prefs();
        assert!(prefs.show_hidden);
        assert_eq!(String::from(prefs.sort), "name asc");
        assert!(text.contains(r#"columns = ["kind", "size"]"#), "{text}");
        for pair in ["explorer.sort=sideways", "explorer.columns=kind,tags"] {
            assert_eq!(set(pair), 1, "{pair}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn config_default_scope_keeps_set_get_and_reset_in_workspace() {
        let profile = tempfile::tempdir().unwrap();
        let _profile_guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = crate::config::workspace_config_path(workspace.path());
        let global_path = crate::config::config_path();

        assert_eq!(
            config_path_for_scope(ConfigScope::Effective, Some(workspace.path())).unwrap(),
            workspace_path,
            "default set/get/reset scope must select the workspace config"
        );
        assert_eq!(
            config_path_for_scope(ConfigScope::Global, Some(workspace.path())).unwrap(),
            global_path,
            "--global must select the global config"
        );

        assert_eq!(
            config_set_at_path(&["theme.preset=dracula".to_string()], &workspace_path),
            0
        );
        assert_eq!(
            config_get_from_paths("theme.preset", &[workspace_path.clone()]),
            0
        );
        assert_eq!(
            config_reset_at_path(&workspace_path, ConfigScope::Effective),
            0
        );
        assert!(workspace_path.exists());
        assert!(
            !global_path.exists(),
            "default workspace operations must not touch global config"
        );
    }

    #[test]
    fn config_get_json_agents_returns_merged_entries_and_refuses_retired_keys() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("config.toml");
        let workspace = dir.path().join("workspace/.plexi/config.toml");
        std::fs::create_dir_all(workspace.parent().unwrap()).unwrap();
        std::fs::write(&global, "[agents]\nrestore_mode = \"lazy\"\n[agents.default]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"global/fast\"\nthinking = \"low\"\n[agents.claude]\ncommand = \"claude\"\n").unwrap();
        std::fs::write(
            &workspace,
            "[agents.default]\nharness = \"pi\"\nprovider = \"openrouter\"\nmodel = \"workspace/deep\"\nthinking = \"high\"\n",
        )
        .unwrap();

        let value: serde_json::Value = serde_json::from_str(
            &resolved_agents_json(&[global.clone(), workspace.clone()]).unwrap(),
        )
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "claude": {"command": "claude"},
                "default": {"harness": "pi", "provider": "openrouter", "model": "workspace/deep", "thinking": "high"},
            })
        );

        std::fs::write(&workspace, "[models.fast]\nmodel = \"x\"\n").unwrap();
        let err = resolved_agents_json(&[global, workspace]).unwrap_err();
        assert!(err.contains("models was removed"), "{err}");
    }

    #[test]
    fn config_set_refuses_an_unknown_theme_preset_and_accepts_every_known_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "config_version = 1\n[theme]\npreset = \"dracula\"\n").unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            config_set_at_path(&["theme.preset=plexi-bogus".to_string()], &path),
            1,
            "an unknown preset must be refused"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "refused set must not write"
        );
        for name in ["plexi-night", "plexi-dusk", "plexi-dawn", "plexi-day"] {
            assert_eq!(
                config_set_at_path(&[format!("theme.preset={name}")], &path),
                0,
                "{name}"
            );
        }
    }

    #[test]
    fn config_check_reports_removed_relay_without_disabling_other_experiments() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        std::fs::write(
            crate::config::config_path(),
            "[experiments]\nrelay = true\nledger = true\n",
        )
        .unwrap();
        std::fs::write(
            profile.path().join("relay.toml"),
            "enabled = true\nurl = 'wss://example.com'\n",
        )
        .unwrap();
        let (report, code) = config_check_report(ConfigScope::Global, None).unwrap();
        assert_eq!(code, 1);
        assert!(report.contains("experiments.relay was removed"), "{report}");
        assert!(
            report.contains("relay.toml") && report.contains("was removed"),
            "{report}"
        );
        let enabled = crate::config::load_global_experiments().unwrap();
        assert!(enabled.contains(&crate::release::ReleaseFeature::Ledger));
    }

    #[test]
    fn config_check_flags_an_unknown_theme_preset() {
        let profile = tempfile::tempdir().unwrap();
        let _profile_guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let cfg = crate::config::config_path();
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &cfg,
            "config_version = 1\n[theme]\npreset = \"plexi-bogus\"\n",
        )
        .unwrap();
        let (report, code) = config_check_report(ConfigScope::Global, None).unwrap();
        assert_eq!(code, 1, "{report}");
        assert!(
            report.contains("theme.preset") && report.contains("plexi-dusk"),
            "{report}"
        );
    }

    #[test]
    fn config_check_warns_for_workspace_global_only_keys() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let workspace = tempfile::tempdir().unwrap();
        let path = crate::config::workspace_config_path(workspace.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            "config_version = 1\nfocus_history_depth = 10\n[cli]\n[file_handlers]\n",
        )
        .unwrap();
        let (report, code) =
            config_check_report(ConfigScope::Workspace, Some(workspace.path())).unwrap();
        assert_eq!(code, 0, "{report}");
        for key in [
            "config_version",
            "focus_history_depth",
            "cli",
            "file_handlers",
        ] {
            assert!(
                report.contains(&format!("`{key}` is global-only")),
                "{report}"
            );
        }
    }

    #[test]
    fn config_check_reports_ok_summary_and_flags_misplaced_commands_and_config_tables() {
        let profile = tempfile::tempdir().unwrap();
        let _profile_guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let workspace = tempfile::tempdir().unwrap();
        let ws_cfg = crate::config::workspace_config_path(workspace.path());
        let ws_cmds = workspace.path().join(crate::cli::commands_file());
        std::fs::create_dir_all(ws_cfg.parent().unwrap()).unwrap();

        std::fs::write(&ws_cfg, "[keys]\n\"cmd+shift+p\" = \"run:gs\"\n").unwrap();
        std::fs::write(
            &ws_cmds,
            "[commands]\ngs = \"git status -sb\"\nbuild = \"cargo build\"\n",
        )
        .unwrap();

        let (report, code) =
            config_check_report(ConfigScope::Effective, Some(workspace.path())).unwrap();
        assert_eq!(code, 0, "clean config + commands must exit 0:\n{report}");
        assert!(
            report.contains("OK: 4 files checked, 2 commands, 1 keybindings"),
            "clean config check must include OK summary with file, command, and keybinding counts:\n{report}"
        );
        assert!(
            report.contains("(workspace)") && report.contains("(global)"),
            "summary must list scopes:\n{report}"
        );

        // Misplaced `[commands]` in config.toml must warn naming commands.toml (exit 0 for warnings).
        std::fs::write(
            &ws_cfg,
            "config_version = 1\n\n[commands]\ngs = \"git status\"\n",
        )
        .unwrap();
        let (bad_cfg_report, bad_cfg_code) =
            config_check_report(ConfigScope::Workspace, Some(workspace.path())).unwrap();
        assert_eq!(bad_cfg_code, 0, "warnings exit 0:\n{bad_cfg_report}");
        assert!(
            bad_cfg_report.contains("[commands] is ignored in config.toml; put it in")
                && bad_cfg_report.contains("commands.toml"),
            "misplaced [commands] in config.toml must point to commands.toml:\n{bad_cfg_report}"
        );

        // Restore clean config.toml and put misplaced `[theme]` + `[keys]` in workspace commands.toml.
        std::fs::write(&ws_cfg, "config_version = 1\n").unwrap();
        std::fs::write(
            &ws_cmds,
            "[commands]\ngs = \"git status\"\n\n[theme]\npreset = \"dracula\"\n\n[keys]\n\"cmd+shift+p\" = \"run:gs\"\n",
        )
        .unwrap();
        let (bad_cmds_report, bad_cmds_code) =
            config_check_report(ConfigScope::Workspace, Some(workspace.path())).unwrap();
        assert_eq!(bad_cmds_code, 0, "warnings exit 0:\n{bad_cmds_report}");
        assert!(
            bad_cmds_report.contains(&format!(
                "[theme] is ignored in commands.toml; put it in {}",
                ws_cfg.display()
            )) && bad_cmds_report.contains(&format!(
                "[keys] is ignored in commands.toml; put it in {}",
                ws_cfg.display()
            )),
            "misplaced config tables in workspace commands.toml must point to workspace config.toml:\n{bad_cmds_report}"
        );

        // Global commands.toml with misplaced `[keys]` points to `~/.plexi-<channel>/config.toml`.
        let global_cmds = crate::cli::global_commands_path();
        std::fs::write(
            &global_cmds,
            "[commands]\nhi = \"echo hi\"\n\n[keys]\n\"cmd+shift+y\" = \"run:hi\"\n",
        )
        .unwrap();
        let (global_report, global_code) =
            config_check_report(ConfigScope::Global, Some(workspace.path())).unwrap();
        assert_eq!(global_code, 0);
        let expected_global_cfg =
            format!("~/{}/config.toml", crate::config::workspace_channel_dir());
        assert!(
            global_report.contains(&format!(
                "[keys] is ignored in commands.toml; put it in {expected_global_cfg}"
            )),
            "misplaced [keys] in global commands.toml must point to {expected_global_cfg}:\n{global_report}"
        );
    }

    fn check_global_and_workspace(global: &str, workspace_text: &str) -> (String, i32) {
        let profile = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let workspace = tempfile::tempdir().unwrap();
        let ws_cfg = crate::config::workspace_config_path(workspace.path());
        std::fs::create_dir_all(ws_cfg.parent().unwrap()).unwrap();
        std::fs::write(crate::config::config_path(), global).unwrap();
        std::fs::write(&ws_cfg, workspace_text).unwrap();
        for scope in [ConfigScope::Global, ConfigScope::Workspace] {
            let (report, code) = config_check_report(scope, Some(workspace.path())).unwrap();
            assert_eq!(code, 0, "each file must be valid alone:\n{report}");
        }
        config_check_report(ConfigScope::Effective, Some(workspace.path())).unwrap()
    }

    #[test]
    fn config_check_rejects_shortcut_collisions_across_global_and_workspace() {
        for (global, workspace, expected) in [
            (
                "[keybindings]\nquit = \"cmd+y\"\n",
                "[keybindings]\nopen_changelog = \"cmd+y\"\n",
                "'open_changelog' and 'quit' share the same key combo",
            ),
            (
                "[keys]\n\"cmd+y\" = \"run:gs\"\n",
                "[keybindings]\nopen_changelog = \"cmd+y\"\n",
                "[keys] `cmd+y` (\"run:gs\") conflicts with reserved shortcut `open_changelog`",
            ),
        ] {
            let (report, code) = check_global_and_workspace(global, workspace);
            assert_eq!(code, 1, "{report}");
            assert_eq!(report.matches(expected).count(), 1, "{report}");
        }
    }

    #[test]
    fn config_check_passes_when_the_workspace_overrides_without_colliding() {
        let (report, code) = check_global_and_workspace(
            "[keybindings]\nquit = \"cmd+y\"\n[keys]\n\"cmd+shift+y\" = \"run:gs\"\n",
            "[keybindings]\nquit = \"cmd+alt+y\"\nopen_changelog = \"cmd+y\"\n[keys]\n\"cmd+shift+y\" = \"run:build\"\n",
        );
        assert_eq!(code, 0, "{report}");
        assert!(report.contains("OK: 4 files checked"), "{report}");
    }

    #[test]
    fn config_check_accepts_a_workspace_chord_the_global_config_freed() {
        let (report, code) = check_global_and_workspace(
            "[keybindings]\nquit = \"cmd+alt+y\"\n",
            "[keybindings]\nopen_changelog = \"cmd+q\"\n",
        );
        assert_eq!(code, 0, "{report}");
    }

    #[test]
    fn config_check_reports_a_workspace_collision_the_global_config_leaves_in_place_once() {
        let profile = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let workspace = tempfile::tempdir().unwrap();
        let ws_cfg = crate::config::workspace_config_path(workspace.path());
        std::fs::create_dir_all(ws_cfg.parent().unwrap()).unwrap();
        std::fs::write(crate::config::config_path(), "font_size = 14.0\n").unwrap();
        std::fs::write(&ws_cfg, "[keybindings]\nopen_changelog = \"cmd+q\"\n").unwrap();
        for scope in [ConfigScope::Workspace, ConfigScope::Effective] {
            let (report, code) = config_check_report(scope, Some(workspace.path())).unwrap();
            assert_eq!(code, 1, "{report}");
            let expected = format!(
                "{}: 'open_changelog' and 'quit' share the same key combo",
                ws_cfg.display()
            );
            assert_eq!(report.matches(&expected).count(), 1, "{report}");
        }
    }
}
