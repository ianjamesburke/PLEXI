//! `config.toml`: what it may say, and how it is read.
//!
//! One bad setting never costs the person the others: it is reported and
//! skipped. Settings of features this version does not have are reported as
//! unused and left in the file.

use serde::{Deserialize, Serialize};
use std::path::Path;

pub const CONFIG_TEMPLATE: &str = include_str!("../../scripts/default-config.toml");

/// Every setting outside `[keybindings]`: its key, type and meaning.
pub const SETTINGS: &[(&str, &str, &str)] = &[
    ("config_version", "integer", "Written by Plexi"),
    ("font_size", "float", "Text size in points (default 14)"),
    ("ui_scale", "float", "Size of the whole app, 0.6 to 2.0 (default 1.0)"),
    ("pane_gap", "float", "Space between panes in points, 0 to 20 (default 4)"),
    ("pane_corner_radius", "integer", "Pane corner radius in points (default 6)"),
    ("pane_title_font_size", "float", "Pane title size in points, 6 to 32 (default 12)"),
    ("osc_pane_title", "bool", "Let programs set their pane's title (default true)"),
    ("confirm_quit", "bool", "Press the quit shortcut three times to quit (default true)"),
    ("confirm_close", "bool", "Ask before closing any pane (default false)"),
    ("confirm_context_close", "bool", "Ask before closing a context (default true)"),
    ("focus_history_depth", "integer", "How many focus steps to remember (default 100)"),
    ("effects.ghost", "bool", "Dim panes without focus (default true)"),
    ("effects.ghost_opacity", "float", "How visible a dimmed pane stays, 0 to 1 (default 0.75)"),
    ("terminal.minimum_contrast", "float", "Lowest text contrast, 1 to 21; 1 is off (default 3.0)"),
    ("log.level", "string", "error, warn, info or debug (default info)"),
    ("log.retention_days", "integer", "Days to keep old logs (default 30)"),
    ("theme.preset", "string", "Theme name (default plexi-dusk)"),
    ("theme.bg_darkest", "string", "Window background"),
    ("theme.bg_sidebar", "string", "Sidebar background"),
    ("theme.bg_toolbar", "string", "Toolbar background"),
    ("theme.terminal_bg", "string", "Terminal pane background"),
    ("theme.bg_hover", "string", "Hover background"),
    ("theme.bg_sidebar_hover", "string", "Sidebar hover background"),
    ("theme.bg_active", "string", "Active item background"),
    ("theme.text_primary", "string", "Main text"),
    ("theme.text_dim", "string", "Quiet text"),
    ("theme.text_section", "string", "Section headings"),
    ("theme.accent", "string", "Accent"),
    ("theme.border", "string", "Borders"),
    ("theme.foreground", "string", "Terminal text"),
    ("theme.background", "string", "Terminal default background"),
    ("theme.black", "string", "Terminal black"),
    ("theme.red", "string", "Terminal red"),
    ("theme.green", "string", "Terminal green"),
    ("theme.yellow", "string", "Terminal yellow"),
    ("theme.blue", "string", "Terminal blue"),
    ("theme.magenta", "string", "Terminal magenta"),
    ("theme.cyan", "string", "Terminal cyan"),
    ("theme.white", "string", "Terminal white"),
    ("theme.bright_black", "string", "Terminal bright black"),
    ("theme.bright_red", "string", "Terminal bright red"),
    ("theme.bright_green", "string", "Terminal bright green"),
    ("theme.bright_yellow", "string", "Terminal bright yellow"),
    ("theme.bright_blue", "string", "Terminal bright blue"),
    ("theme.bright_magenta", "string", "Terminal bright magenta"),
    ("theme.bright_cyan", "string", "Terminal bright cyan"),
    ("theme.bright_white", "string", "Terminal bright white"),
    ("theme.bright_foreground", "string", "Terminal bright foreground"),
];

/// Older spelling of `[theme] preset`, still read.
const LEGACY_THEME: &str = "theme_preset";

/// Something wrong in a config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub severity: Severity,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// The setting does nothing here.
    Unused,
    /// The setting was skipped and its default applies.
    Skipped,
    /// The file as a whole cannot be used: a reload keeps what is running.
    Unusable,
}

impl Problem {
    pub fn is_error(&self) -> bool {
        self.severity != Severity::Unused
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

macro_rules! keybindings_config {
    ($($id:ident [$($alias:literal),*]: $mode:ident $default:tt $(/ $elsewhere:tt)? => $action:expr, $context:ident, $exact:literal, $no_repeat:literal;
        $visibility:ident($($spec:tt)*);)*) => {
        const KEYBINDING_IDS: &[&str] = &[$(stringify!($id), $($alias,)*)*];
        const KEYBINDING_ALIASES: &[(&str, &str)] = &[$($((stringify!($id), $alias),)*)*];

        /// Optional chord overrides by stable command ID.
        #[derive(Serialize, Deserialize, Default, Clone)]
        pub struct KeybindingsConfig {
            $(
                $(#[serde(alias = $alias)])*
                pub $id: Option<String>,
            )*
        }
    };
}
crate::host::keys::commands!(keybindings_config);

#[derive(Deserialize, Default, Clone)]
pub struct PlexiConfig {
    pub font_size: Option<f32>,
    pub ui_scale: Option<f32>,
    pub pane_gap: Option<f32>,
    pub pane_corner_radius: Option<u8>,
    pub pane_title_font_size: Option<f32>,
    pub osc_pane_title: Option<bool>,
    pub theme_preset: Option<String>,
    pub theme: Option<ThemeConfig>,
    pub effects: Option<EffectsConfig>,
    pub terminal: Option<TerminalConfig>,
    pub log: Option<LogConfig>,
    pub confirm_quit: Option<bool>,
    pub confirm_close: Option<bool>,
    pub confirm_context_close: Option<bool>,
    pub keybindings: Option<KeybindingsConfig>,
    pub focus_history_depth: Option<usize>,
}

#[derive(Deserialize, Default, Clone)]
pub struct LogConfig {
    #[serde(default, deserialize_with = "log_level")]
    pub level: Option<String>,
    pub retention_days: Option<u32>,
}

fn log_level<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(d)?;
    match value.as_deref() {
        None | Some("error" | "warn" | "info" | "debug") => Ok(value),
        Some(_) => Err(serde::de::Error::custom("use error, warn, info or debug")),
    }
}

impl LogConfig {
    pub fn level_filter(&self) -> Option<log::LevelFilter> {
        self.level.as_deref()?.parse().ok()
    }
}

#[derive(Deserialize, Default, Clone)]
pub struct EffectsConfig {
    pub ghost: Option<bool>,
    pub ghost_opacity: Option<f32>,
}

impl EffectsConfig {
    /// How opaque a pane without focus is drawn; `None` when it is not dimmed.
    pub fn unfocused_opacity(&self) -> Option<f32> {
        (self.ghost != Some(false)).then(|| self.ghost_opacity.unwrap_or(0.75).clamp(0.0, 1.0))
    }
}

/// 3.0 is the WCAG floor for large text, which Ghostty's `minimum-contrast`
/// documents as the floor for readable terminal text.
pub const DEFAULT_TERMINAL_MINIMUM_CONTRAST: f32 = 3.0;

#[derive(Deserialize, Default, Clone)]
pub struct TerminalConfig {
    #[serde(default, deserialize_with = "terminal_minimum_contrast")]
    pub minimum_contrast: Option<f32>,
}

fn terminal_minimum_contrast<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<f32>, D::Error> {
    let value = Option::<f32>::deserialize(d)?;
    let (lo, hi) = (egui_term::MIN_CONTRAST_OFF, egui_term::MIN_CONTRAST_MAX);
    if value.is_some_and(|v| !v.is_finite() || !(lo..=hi).contains(&v)) {
        return Err(serde::de::Error::custom(format!("use {lo} to {hi}")));
    }
    Ok(value)
}

fn theme_preset<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(d)?;
    if value
        .as_deref()
        .is_some_and(|v| crate::ui::theme::preset_colors(v).is_none())
    {
        return Err(serde::de::Error::custom(format!(
            "no such theme; themes: {}",
            crate::ui::theme::preset_names().join(", ")
        )));
    }
    Ok(value)
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct ThemeConfig {
    /// Theme preset name. Applied first; individual color fields override the preset.
    #[serde(default, deserialize_with = "theme_preset")]
    pub preset: Option<String>,

    // UI chrome
    pub bg_darkest: Option<String>,
    pub bg_sidebar: Option<String>,
    pub bg_toolbar: Option<String>,
    pub terminal_bg: Option<String>,
    pub bg_hover: Option<String>,
    pub bg_sidebar_hover: Option<String>,
    pub bg_active: Option<String>,
    pub text_primary: Option<String>,
    pub text_dim: Option<String>,
    pub text_section: Option<String>,
    pub accent: Option<String>,
    pub border: Option<String>,
    // Terminal ANSI palette
    pub foreground: Option<String>,
    pub background: Option<String>,
    pub black: Option<String>,
    pub red: Option<String>,
    pub green: Option<String>,
    pub yellow: Option<String>,
    pub blue: Option<String>,
    pub magenta: Option<String>,
    pub cyan: Option<String>,
    pub white: Option<String>,
    pub bright_black: Option<String>,
    pub bright_red: Option<String>,
    pub bright_green: Option<String>,
    pub bright_yellow: Option<String>,
    pub bright_blue: Option<String>,
    pub bright_magenta: Option<String>,
    pub bright_cyan: Option<String>,
    pub bright_white: Option<String>,
    pub bright_foreground: Option<String>,
}

impl PlexiConfig {
    /// The person's settings. Writes the commented default file the first
    /// time.
    pub fn load() -> Self {
        let path = super::config_path();
        ensure_config_file();
        let (config, problems) = Self::read(&path);
        log::info!("config: loaded {} problems={}", path.display(), problems.len());
        for problem in &problems {
            if problem.is_error() {
                log::error!("config: {problem}");
            } else {
                log::info!("config: {problem}");
            }
        }
        config
    }

    /// Read a file, keeping every setting that is right. A missing file is
    /// all defaults.
    pub fn read(path: &Path) -> (Self, Vec<Problem>) {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => (Self::default(), vec![unusable(format!("could not read it: {e}"))]),
        }
    }

    pub fn parse(text: &str) -> (Self, Vec<Problem>) {
        let mut table: toml::Table = match toml::from_str(text) {
            Ok(table) => table,
            Err(e) => return (Self::default(), vec![unusable(e.to_string())]),
        };
        let mut problems = unused(&table);
        // A file that names a shortcut by both its old and new name means the
        // new one; serde would call it a duplicate.
        if let Some(bindings) = table
            .get_mut("keybindings")
            .and_then(toml::Value::as_table_mut)
        {
            for (id, alias) in KEYBINDING_ALIASES {
                if bindings.contains_key(*id) {
                    bindings.remove(*alias);
                }
            }
        }
        // Each pass drops one setting, so this ends.
        let config = loop {
            match table.clone().try_into::<Self>() {
                Ok(config) => break config,
                Err(error) => match find_invalid(&table, &[]) {
                    Some((key, why)) => {
                        remove(&mut table, &key);
                        problems.push(Problem {
                            severity: Severity::Skipped,
                            message: format!("{} was skipped: {why}", key.join(".")),
                        });
                    }
                    None => {
                        problems.push(unusable(error.to_string()));
                        break Self::default();
                    }
                },
            }
        };
        let bindings = crate::host::keys::build_key_bindings(config.keybindings.as_ref());
        problems.extend(bindings.conflicts().into_iter().map(unusable));
        (config, problems)
    }

    pub fn osc_pane_title_enabled(&self) -> bool {
        self.osc_pane_title.unwrap_or(true)
    }

    pub fn terminal_minimum_contrast(&self) -> f32 {
        self.terminal
            .as_ref()
            .and_then(|t| t.minimum_contrast)
            .unwrap_or(DEFAULT_TERMINAL_MINIMUM_CONTRAST)
    }
}

fn unusable(message: String) -> Problem {
    Problem {
        severity: Severity::Unusable,
        message,
    }
}

fn is_setting(key: &str) -> bool {
    key == LEGACY_THEME
        || SETTINGS.iter().any(|(known, ..)| *known == key)
        || key
            .strip_prefix("keybindings.")
            .is_some_and(|id| KEYBINDING_IDS.contains(&id))
}

/// The settings this version has no use for: one line per key, or per section
/// when it knows nothing in it.
fn unused(table: &toml::Table) -> Vec<Problem> {
    let mut keys = Vec::new();
    for (key, value) in table {
        match value {
            toml::Value::Table(section)
                if key == "keybindings"
                    || SETTINGS.iter().any(|(known, ..)| {
                        known.strip_prefix(key.as_str()).is_some_and(|rest| rest.starts_with('.'))
                    }) =>
            {
                keys.extend(
                    section
                        .keys()
                        .map(|inner| format!("{key}.{inner}"))
                        .filter(|key| !is_setting(key)),
                );
            }
            toml::Value::Table(_) => keys.push(format!("[{key}]")),
            _ if !is_setting(key) => keys.push(key.clone()),
            _ => {}
        }
    }
    keys.into_iter()
        .map(|key| Problem {
            severity: Severity::Unused,
            message: format!("{key} is not a setting of this version"),
        })
        .collect()
}

/// The deepest key whose value is wrong on its own.
fn find_invalid(table: &toml::Table, prefix: &[String]) -> Option<(Vec<String>, String)> {
    for (key, value) in table {
        let mut path = prefix.to_vec();
        path.push(key.clone());
        let mut alone = value.clone();
        for segment in path.iter().rev() {
            alone = toml::Value::Table(toml::Table::from_iter([(segment.clone(), alone)]));
        }
        let Err(error) = alone.try_into::<PlexiConfig>() else {
            continue;
        };
        return value
            .as_table()
            .and_then(|inner| find_invalid(inner, &path))
            .or_else(|| Some((path, error.message().trim().to_string())));
    }
    None
}

fn remove(table: &mut toml::Table, path: &[String]) {
    match path {
        [] => {}
        [leaf] => {
            table.remove(leaf);
        }
        [head, rest @ ..] => {
            if let Some(inner) = table.get_mut(head).and_then(toml::Value::as_table_mut) {
                remove(inner, rest);
            }
        }
    }
}

/// The config path, with the commented default file written on first use.
pub fn ensure_config_file() -> std::path::PathBuf {
    let path = super::config_path();
    if path.exists() {
        return path;
    }
    let written = (|| {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        std::io::Write::write_all(&mut file, CONFIG_TEMPLATE.as_bytes())
    })();
    match written {
        Ok(()) => log::info!("config: wrote the default file to {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => log::error!("config: could not write {}: {e}", path.display()),
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(problems: &[Problem]) -> Vec<&str> {
        problems.iter().map(|p| p.message.as_str()).collect()
    }

    #[test]
    fn the_default_file_has_no_problems() {
        let (config, problems) = PlexiConfig::parse(CONFIG_TEMPLATE);
        assert_eq!(messages(&problems), [""; 0]);
        assert_eq!(config.font_size, Some(14.0));
    }

    #[test]
    fn every_setting_in_the_default_file_works_uncommented() {
        let mut section = String::new();
        let mut seen = 0;
        for line in CONFIG_TEMPLATE.lines() {
            let line = line.trim_start_matches("# ");
            if line.starts_with('[') {
                section = line.to_string();
            } else if line.split_once(" = ").is_some_and(|(key, _)| {
                key.trim().chars().all(|c| c.is_ascii_lowercase() || c == '_')
            }) {
                let (_, problems) = PlexiConfig::parse(&format!("{section}\n{line}"));
                assert_eq!(messages(&problems), [""; 0], "{section} {line}");
                seen += 1;
            }
        }
        assert!(seen > 10, "{seen}");
    }

    #[test]
    fn one_bad_value_keeps_the_rest() {
        let (config, problems) = PlexiConfig::parse(
            "font_size = 18.0\nconfirm_quit = \"yes\"\n[terminal]\nminimum_contrast = 99.0\n",
        );
        assert_eq!(config.font_size, Some(18.0));
        assert_eq!(config.confirm_quit, None);
        assert_eq!(config.terminal_minimum_contrast(), DEFAULT_TERMINAL_MINIMUM_CONTRAST);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems.iter().all(|p| p.severity == Severity::Skipped));
    }

    #[test]
    fn settings_of_the_full_version_are_unused_not_errors() {
        let (config, problems) = PlexiConfig::parse(
            "font_size = 18.0\ncore_only = true\n[agents.default]\nharness = \"pi\"\n[effects]\ncrt = true\n",
        );
        assert_eq!(config.font_size, Some(18.0));
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems.iter().all(|p| !p.is_error()));
    }

    #[test]
    fn broken_toml_is_unusable() {
        let (_, problems) = PlexiConfig::parse("font_size = ");
        assert_eq!(problems[0].severity, Severity::Unusable);
    }

    #[test]
    fn a_shortcut_used_twice_is_unusable() {
        let (_, problems) =
            PlexiConfig::parse("[keybindings]\nquit = \"cmd+y\"\nopen_config = \"cmd+y\"\n");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].severity, Severity::Unusable);
    }
}
