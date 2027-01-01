//! `plexi config`: read and change `config.toml`.

use crate::config::{PlexiConfig,  CONFIG_TEMPLATE, SETTINGS};
use std::path::Path;

/// Report what went wrong and turn the result into an exit code.
fn finish(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(error) => {
            log::warn!("cli: config: {error}");
            eprintln!("error: {error}");
            1
        }
    }
}

pub fn config_check() -> i32 {
    let path = crate::config::config_path();
    let (_, problems) = PlexiConfig::read(&path);
    for problem in &problems {
        let mark = if problem.is_error() { "error" } else { "note" };
        eprintln!("{mark}: {problem}");
    }
    if problems.iter().any(|problem| problem.is_error()) {
        return 1;
    }
    println!("{} is fine", path.display());
    0
}

pub fn config_edit() -> i32 {
    let path = crate::config::ensure_config_file();
    if let Some(editor) = crate::host::env::var("EDITOR").filter(|e| !e.trim().is_empty()) {
        let mut words = editor.split_whitespace();
        let program = words.next().unwrap_or_default();
        return match crate::host::env::command(program)
            .args(words)
            .arg(&path)
            .status()
        {
            Ok(status) => status.code().unwrap_or(1),
            Err(e) => finish(Err(format!("could not start {program}: {e}"))),
        };
    }
    if crate::config::open_file_with_fallback(&path) {
        0
    } else {
        finish(Err(format!(
            "no editor opened {}; set $EDITOR",
            path.display()
        )))
    }
}

/// The file as it is written, without defaults.
fn read_table(path: &Path) -> Result<toml::Table, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn lookup<'a>(table: &'a toml::Table, key: &str) -> Option<&'a toml::Value> {
    match key.split_once('.') {
        Some((section, rest)) => lookup(table.get(section)?.as_table()?, rest),
        None => table.get(key),
    }
}

fn plain(value: &toml::Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string)
}

pub fn config_get(key: &str, json: bool) -> i32 {
    finish(read_table(&crate::config::config_path()).and_then(|table| {
        let value = lookup(&table, key).ok_or_else(|| format!("{key} is not set"))?;
        if json {
            println!("{}", serde_json::json!(value));
        } else {
            println!("{}", plain(value));
        }
        Ok(())
    }))
}

pub fn config_list(json: bool) -> i32 {
    finish(read_table(&crate::config::config_path()).map(|table| {
        if json {
            let all: Vec<_> = SETTINGS
                .iter()
                .map(|(key, kind, about)| {
                    serde_json::json!({
                        "key": key,
                        "type": kind,
                        "value": lookup(&table, key),
                        "description": about,
                    })
                })
                .collect();
            println!("{:#}", serde_json::json!(all));
            return;
        }
        for (key, kind, about) in SETTINGS {
            let value = lookup(&table, key).map(plain).unwrap_or_default();
            println!("{key}\t{kind}\t{value}\t{about}");
        }
    }))
}

pub fn config_set(pairs: &[String]) -> i32 {
    let path = crate::config::config_path();
    let result = set_in(&path, pairs);
    if result.is_ok() {
        eprintln!("wrote {}", path.display());
    }
    finish(result)
}

fn set_in(path: &Path, pairs: &[String]) -> Result<(), String> {
    crate::config::edit::edit_config_file(path, |doc| {
        for pair in pairs {
            let (key, raw) = pair
                .split_once('=')
                .ok_or_else(|| format!("{pair:?} is not KEY=VALUE"))?;
            let kind = match SETTINGS.iter().find(|(known, ..)| *known == key) {
                Some((_, kind, _)) => kind,
                None if key.starts_with("keybindings.") => "string",
                None => return Err(format!("{key} is not a setting; see `plexi config list`")),
            };
            let value = parse(raw, kind).map_err(|error| format!("{key}: {error}"))?;
            let segments: Vec<&str> = key.split('.').collect();
            crate::config::edit::set_value(doc, &segments, value)?;
        }
        // Refuse what the app would refuse. Old mistakes elsewhere in the
        // file do not stop a good change.
        let before = match std::fs::read_to_string(path) {
            Ok(text) => PlexiConfig::parse(&text).1,
            Err(_) => Vec::new(),
        };
        match PlexiConfig::parse(&doc.to_string())
            .1
            .into_iter()
            .find(|problem| !before.contains(problem))
        {
            Some(problem) => Err(problem.message),
            None => Ok(()),
        }
    })
}

fn parse(raw: &str, kind: &str) -> Result<toml_edit::Value, String> {
    let wrong = |what: &str| format!("expected {what}, got {raw:?}");
    match kind {
        "bool" => raw
            .parse::<bool>()
            .map(Into::into)
            .map_err(|_| wrong("true or false")),
        "integer" => raw
            .parse::<i64>()
            .map(Into::into)
            .map_err(|_| wrong("a whole number")),
        "float" => raw
            .parse::<f64>()
            .map(Into::into)
            .map_err(|_| wrong("a number")),
        _ => Ok(raw.into()),
    }
}

pub fn config_reset() -> i32 {
    finish(reset_at(&crate::config::config_path()))
}

fn reset_at(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    if path.exists() {
        let backup = path.with_extension("toml.bak");
        std::fs::copy(path, &backup).map_err(|e| format!("{}: {e}", backup.display()))?;
        eprintln!("your old settings are in {}", backup.display());
    }
    std::fs::write(path, CONFIG_TEMPLATE).map_err(|e| format!("{}: {e}", path.display()))?;
    eprintln!("wrote {}", path.display());
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    fn set(path: &Path, pairs: &[&str]) -> Result<(), String> {
        set_in(path, &pairs.iter().map(|p| p.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn set_keeps_comments_and_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# mine\nfont_size = 12.0 # small\nconfirm_quit = true\n").unwrap();
        set(&path, &["font_size=16", "theme.preset=nord"]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# mine\nfont_size = 16.0 # small\nconfirm_quit = true\n"), "{text}");
        assert!(text.contains("[theme]\npreset = \"nord\""), "{text}");
    }

    #[test]
    fn set_refuses_what_the_app_would_refuse_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let before = "font_size = 12.0\n";
        std::fs::write(&path, before).unwrap();
        for bad in ["theme.preset=nope", "font_size=big", "fnt_size=3", "font_size"] {
            assert!(set(&path, &[bad]).is_err(), "{bad}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn reset_keeps_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "font_size = 12.0\n").unwrap();
        reset_at(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), CONFIG_TEMPLATE);
        let backup = std::fs::read_to_string(dir.path().join("config.toml.bak")).unwrap();
        assert_eq!(backup, "font_size = 12.0\n");
    }
}
