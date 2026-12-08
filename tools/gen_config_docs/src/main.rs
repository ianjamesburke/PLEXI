//! Generates website/src/content/docs/config.md from serde config structs.
//! From the workspace root: cargo run -p gen_config_docs > website/src/content/docs/config.md

use std::collections::HashMap;
use std::fs;
use syn::{Fields, File, Item, ItemStruct, Type};

#[path = "../../../src/host/command_registry.rs"]
mod command_registry;

macro_rules! emit_keybindings {
    ($($id:ident [$($alias:literal),*]: $mode:ident $default:tt => $action:expr, $context:ident, $exact:literal, $no_repeat:literal;
        $visibility:ident($($spec:tt)*);)*) => {
        println!("| Command ID | Description |");
        println!("|---|---|");
        $(println!("| `{}` | {} |", stringify!($id), emit_keybindings!(@desc $visibility($($spec)*)));)*
        println!();
    };
    (@desc Show($label:literal, $description:literal, $($other:tt)*)) => { $description };
    (@desc Except($label:literal, $reason:literal)) => { $label };
}

#[derive(Clone)]
struct FieldInfo {
    name: String,
    ty: String,
    default: String,
    doc: String,
    /// `#[serde(flatten)]` — the field has no key of its own on disk; the
    /// referenced struct's keys sit directly in this table.
    flatten: bool,
}

#[derive(Clone)]
struct StructInfo {
    name: String,
    fields: Vec<FieldInfo>,
}

fn main() -> Result<(), String> {
    let config_src = "src/config/mod.rs";
    let source = read_input(config_src)?;
    let default_toml = read_input("scripts/default-config.toml")?;
    let file: File =
        syn::parse_str(&source).map_err(|error| format!("parse {config_src}: {error}"))?;

    let mut structs: HashMap<String, StructInfo> = file
        .items
        .iter()
        .filter_map(|item| {
            if let Item::Struct(s) = item {
                if derives_deserialize(s) {
                    let info = extract_struct(s);
                    Some((info.name.clone(), info))
                } else {
                    None
                }
            } else {
                None
            }
        })
        .collect();

    expand_flattened(&mut structs);

    emit_doc(&structs, &default_toml);
    Ok(())
}

fn read_input(path: &str) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| {
        format!("read {path}: {error}. Run gen_config_docs from the Plexi workspace root.")
    })
}

fn derives_deserialize(s: &ItemStruct) -> bool {
    s.attrs.iter().any(|attr| {
        if attr.path().is_ident("derive") {
            if let syn::Meta::List(list) = &attr.meta {
                list.tokens.to_string().contains("Deserialize")
            } else {
                false
            }
        } else {
            false
        }
    })
}

fn extract_struct(s: &ItemStruct) -> StructInfo {
    let fields = if let Fields::Named(named) = &s.fields {
        named
            .named
            .iter()
            .map(|f| {
                let name = f.ident.as_ref().unwrap().to_string();
                let ty = simplify_type(&f.ty);
                let doc = extract_doc(&f.attrs);
                let default = extract_default(&doc);
                FieldInfo {
                    name,
                    ty,
                    default,
                    doc,
                    flatten: has_serde_flatten(&f.attrs),
                }
            })
            .collect()
    } else {
        vec![]
    };

    StructInfo {
        name: s.ident.to_string(),
        fields,
    }
}

fn has_serde_flatten(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("serde")
            && matches!(&attr.meta, syn::Meta::List(list) if list.tokens.to_string().contains("flatten"))
    })
}

/// Replace every `#[serde(flatten)]` field with the referenced struct's own
/// fields, in place. Flattened keys live directly in the parent table on disk,
/// so the docs must list them there too.
fn expand_flattened(structs: &mut HashMap<String, StructInfo>) {
    // Bounded so a flatten cycle cannot hang the generator.
    for _ in 0..8 {
        let snapshot = structs.clone();
        let mut changed = false;
        for info in structs.values_mut() {
            if !info.fields.iter().any(|f| f.flatten) {
                continue;
            }
            let mut expanded = Vec::with_capacity(info.fields.len());
            for field in info.fields.drain(..) {
                match field.flatten.then(|| snapshot.get(&field.ty)).flatten() {
                    Some(target) => {
                        changed = true;
                        expanded.extend(target.fields.iter().cloned());
                    }
                    None => expanded.push(field),
                }
            }
            info.fields = expanded;
        }
        if !changed {
            return;
        }
    }
    panic!("serde(flatten) expansion did not settle — check for a flatten cycle");
}

fn extract_doc(attrs: &[syn::Attribute]) -> String {
    attrs
        .iter()
        .filter_map(|attr| {
            if attr.path().is_ident("doc") {
                if let syn::Meta::NameValue(nv) = &attr.meta {
                    if let syn::Expr::Lit(lit) = &nv.value {
                        if let syn::Lit::Str(s) = &lit.lit {
                            let v = s.value();
                            let trimmed = v.trim().to_string();
                            if !trimmed.is_empty() {
                                return Some(trimmed);
                            }
                        }
                    }
                }
            }
            None
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn simplify_type(ty: &Type) -> String {
    match ty {
        Type::Path(p) => {
            let Some(seg) = p.path.segments.last() else {
                return "—".to_string();
            };
            let name = seg.ident.to_string();
            if name == "Option" {
                if let syn::PathArguments::AngleBracketed(args) = &seg.arguments {
                    if let Some(syn::GenericArgument::Type(inner)) = args.args.first() {
                        return simplify_type(inner);
                    }
                }
            }
            match name.as_str() {
                "bool" => "bool".to_string(),
                "String" => "string".to_string(),
                "f32" | "f64" => "float".to_string(),
                "u32" | "u64" | "usize" => "integer".to_string(),
                "HashMap" => "table".to_string(),
                "BTreeSet" => "list".to_string(),
                "SortDescriptor" => "string".to_string(),
                _ => name,
            }
        }
        _ => "—".to_string(),
    }
}

fn extract_default(doc: &str) -> String {
    if doc.is_empty() {
        return "—".to_string();
    }
    let lower = doc.to_lowercase();
    let prefixes = ["default: ", "defaults to ", "; default ", ". default "];
    for prefix in &prefixes {
        if let Some(pos) = lower.find(prefix) {
            let after = &doc[pos + prefix.len()..];
            let val = cut_value(after);
            if !val.is_empty() {
                return val;
            }
        }
    }
    // "(default: X)"
    const PAREN_DEFAULT: &str = "(default: ";
    if let Some(pos) = lower.find(PAREN_DEFAULT) {
        let after = &doc[pos + PAREN_DEFAULT.len()..];
        let val = cut_value(after);
        if !val.is_empty() {
            return val;
        }
    }
    "—".to_string()
}

fn cut_value(after: &str) -> String {
    // Stop at the first sentence-ending or clause-starting punctuation.
    let mut end = after.len();
    for stop in [" (", " —"] {
        if let Some(p) = after.find(stop) {
            end = end.min(p);
        }
    }
    for c in [';', ')', '\n'] {
        if let Some(p) = after.find(c) {
            end = end.min(p);
        }
    }
    // Stop at '.' only when NOT a decimal point (digit follows).
    let bytes = after.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if i >= end {
            break;
        }
        if b == b'.' && !matches!(bytes.get(i + 1), Some(b'0'..=b'9')) {
            end = end.min(i);
            break;
        }
    }
    after[..end].trim().to_string()
}

fn emit_table(fields: &[FieldInfo]) {
    println!("| Field | Type | Default | Description |");
    println!("|---|---|---|---|");
    for f in fields {
        let doc = if f.doc.is_empty() { "—" } else { &f.doc };
        println!("| `{}` | {} | {} | {} |", f.name, f.ty, f.default, doc);
    }
    println!();
}

fn emit_doc(structs: &HashMap<String, StructInfo>, default_toml: &str) {
    // ── Frontmatter ─────────────────────────────────────────────────────────
    print!(
        r#"---
title: Configuration
description: Edit config.toml, choose a theme, wire AI models, and override shortcuts.
order: 2
---

Plexi reads `config.toml` from the active channel profile. Alpha uses `~/.plexi-alpha/config.toml`, beta uses `~/.plexi-beta/config.toml`, main uses `~/.plexi/config.toml`, and PR builds use `~/.plexi-pr-<N>/config.toml`.

Changes take effect on the next launch unless a command says otherwise.

## Channel discipline

Existing configuration is preserved on every channel when Plexi is installed or upgraded. A fresh channel starts with the built-in template.

Beta is the staging channel for testing migrations and settings before promoting a release.

PR builds are isolated. A PR build reads `~/.plexi-pr-<N>/config.toml`; use the `plexi-pr-<N>` binary when checking a PR-specific config behavior.

## Commands

```sh
plexi config edit
plexi config check
plexi config reset
```

`config edit` opens the active channel config. `config check` validates known keys and TOML syntax. `config reset` backs up the current file to `config.toml.bak`, then writes the built-in default template.

A key with a wrong value type, a retired key, or an unknown key never discards the rest of the file: Plexi logs an error naming the file and key to `plexi.log`, skips that key, and loads every other setting. `config check`, and the Config Error notification shown when a saved config reloads, list the same keys. Only a TOML syntax error ignores the whole file.

## Reference

### Top-level (`config.toml`)

"#
    );

    // Top-level scalar fields (skip subsection keys)
    const SKIP_TOPLEVEL: &[&str] = &[
        "theme",
        "effects",
        "terminal",
        "log",
        "notifications",
        "ai",
        "keybindings",
        "keys",
        "agents",
        "cli",
        "explorer",
        "permissions",
        "marketplace",
        "file_handlers",
        "views",
    ];
    if let Some(s) = structs.get("PlexiConfig") {
        let scalar: Vec<&FieldInfo> = s
            .fields
            .iter()
            .filter(|f| !SKIP_TOPLEVEL.contains(&f.name.as_str()))
            .collect();
        emit_table_refs(&scalar);
    }

    // ── Theme ────────────────────────────────────────────────────────────────
    print!(
        r#"### Theme (`[theme]`)

Pick a preset and optionally override individual colors. Individual color fields override preset values when both are set.

Available presets: `catppuccin-mocha`, `catppuccin-latte`, `dracula`, `tokyo-night`, `tokyo-day`, `gruvbox-dark`, `gruvbox-light`, `nord`, `solarized-dark`, `solarized-light`, `matrix`, `bios`, `plexi-night`, `plexi-dusk`, `plexi-dawn`, `plexi-day`.

"#
    );
    if let Some(s) = structs.get("ThemeConfig") {
        emit_table(&s.fields);
    }

    // ── Effects ──────────────────────────────────────────────────────────────
    println!("### Effects (`[effects]`)\n");
    if let Some(s) = structs.get("EffectsConfig") {
        emit_table(&s.fields);
    }

    // ── Terminal ─────────────────────────────────────────────────────────────
    print!(
        r#"### Terminal (`[terminal]`)

`minimum_contrast` keeps text readable on every theme. Each text cell's foreground is checked against its background and, when the WCAG contrast ratio is below the minimum, moved toward black or white by the smallest amount that reaches it. Hidden text stays hidden, and emoji and images are untouched. Applies live on config reload.

`open_in_plexi` makes plain `open PATH` in a terminal pane show PATH in a Plexi pane when Plexi has a view for it: text, media and folders. Flags (`open -a`), URLs, several paths, apps and anything Plexi has no view for go to macOS `open` unchanged. Turning it off leaves `open` as the plain macOS command in panes opened afterwards.

"#
    );
    if let Some(s) = structs.get("TerminalConfig") {
        emit_table(&s.fields);
    }

    // ── Log ──────────────────────────────────────────────────────────────────
    print!(
        r#"### Log (`[log]`)

`level` accepts `error`, `warn`, `info`, or `debug`. Applies live on config save — no restart required.

"#
    );
    if let Some(s) = structs.get("LogConfig") {
        emit_table(&s.fields);
    }

    // ── Notifications ────────────────────────────────────────────────────────
    print!(
        r#"### Notifications (`[notifications]`)

Visible notifications open the modal unless `focus_mode` is enabled. There is one notification level.

"#
    );
    if let Some(s) = structs.get("NotificationsConfig") {
        emit_table(&s.fields);
    }

    // ── AI ───────────────────────────────────────────────────────────────────
    print!(
        r#"### AI (`[ai]`)

API keys are NOT stored in `config.toml`. Export `OPENROUTER_API_KEY` in your shell profile (`~/.zshrc`, `~/.zprofile`, etc.), or store it in the Plexi secret store:

```sh
plexi secret set openrouter-api-key --global
```

"#
    );
    if let Some(s) = structs.get("AiConfig") {
        let scalar: Vec<&FieldInfo> = s
            .fields
            .iter()
            .filter(|f| f.name != "openrouter" && f.name != "ollama" && f.name != "local")
            .collect();
        emit_table_refs(&scalar);
    }

    // ── Agents ───────────────────────────────────────────────────────────────
    print!(
        r#"### Agents (`[agents]`)

Agent pane settings:

"#
    );
    if let Some(s) = structs.get("AgentsConfig") {
        let settings: Vec<&FieldInfo> = s.fields.iter().filter(|f| f.name != "entries").collect();
        emit_table_refs(&settings);
    }
    print!(
        r#"### Agent entries (`[agents.<name>]`)

Each named entry is one way to run an agent. The entry named `default` is used by the Assistant, by plugin AI, and by `plexi pane new --agent` when no name is given. An agent definition picks another with `agent = "<name>"` under `[agent]`, and the Assistant switches with `/model <name>`.

A Pi entry sets `harness = "pi"` with `provider`, `model` and `thinking`; Plexi launches Pi with them and routes its provider key through the host secret store and spend caps. Any other entry sets only `command`, the shell command `pane new --agent <name>` runs; Plexi stores no model for it.

```toml
[agents.default]
harness = "pi"
provider = "openrouter"
model = "deepseek/deepseek-v4.1-flash"
thinking = "low"

[agents.claude]
command = "claude"
```

`plexi config get --json agents` prints the merged entries. A missing `[agents.default]`, an unknown name, or an invalid entry is an error naming the key and file. `[models.fast]`, `[models.slow]` and `[agents] low` / `medium` / `high` were removed and are rejected.

"#
    );
    if let Some(s) = structs.get("AgentEntryConfig") {
        emit_table(&s.fields);
    }

    // ── Keybindings ──────────────────────────────────────────────────────────
    print!(
        r#"### Keybindings (`[keybindings]`)

Omitted keys keep their defaults. `plexi config check` reports chord conflicts. The legacy name `force_reload_plugin` still maps to `force_reload_view`.

In the command palette, open a result's Actions menu and choose **Assign shortcut in config**. The editor shows the command ID to set under `[keybindings]`. The same IDs work in workspace config.

Modifier keys: `cmd` (alias: `command`), `shift`, `ctrl` (alias: `control`), `alt` (aliases: `opt`, `option`).

Key names: `a`–`z`, `0`–`9`, `enter`, `escape`, `tab`, `space`, `backspace`, `delete`, `up`, `down`, `left`, `right`, `open_bracket`, `close_bracket`, `backslash`, `slash`, `comma`, `period`, `equals`, `minus`.

Each value is a string like `"cmd+p"` or `"cmd+shift+w"`.

"#
    );
    command_registry::commands!(emit_keybindings);

    // ── User command shortcuts ───────────────────────────────────────────────
    print!(
        r#"### User command shortcuts (`[keys]`)

Bind chords to user commands defined in `~/.plexi-<channel>/commands.toml` or `<repo>/.plexi-<channel>/commands.toml` (`~/.plexi/commands.toml` and `<repo>/.plexi/commands.toml` on stable) using `"<chord>" = "run:<name>"` (for example `"cmd+shift+p" = "run:play"`). Keybindings resolve the workspace from the adopted/host workspace root, falling back to the active context root (`run_user_command_by_name`), with precedence workspace `commands.toml` > global `commands.toml` > global `scripts/`, and re-read `commands.toml` on every invocation without a restart. A chord on a command that takes arguments (`args`, or `$1`..`$N` in its steps) opens the command palette on that command's fields, acting for the pane the chord was pressed in; Enter runs it there, Esc closes and runs nothing, and a pane closed in between refuses instead of running anywhere else. Reserved Plexi shortcuts are rejected by `plexi config check`.

"#
    );

    // ── CLI ──────────────────────────────────────────────────────────────────
    println!("### CLI (`[cli]`)\n");
    if let Some(s) = structs.get("CliConfig") {
        emit_table(&s.fields);
    }

    // ── Explorer ─────────────────────────────────────────────────────────────
    print!(
        r#"### Explorer (`[explorer]`)

What every Explorer shows. Changing one of these in an Explorer writes it to the global config; a workspace config cannot override them. Applies live on config reload.

"#
    );
    if let Some(s) = structs.get("ExplorerConfig") {
        emit_table(&s.fields);
    }

    // ── Views ────────────────────────────────────────────────────────────────
    print!(
        r#"### Built-in views (`[views.<id>]`)

Settings for one built-in view, keyed by its id, such as `text-editor`, `assistant` or `file_browser`; `plexi config check` reports an id that is not a built-in view. A placement applies when the caller names none. Notes and the scratchpad open in `text-editor`, so `[views.text-editor]` sets both.

"#
    );
    if let Some(s) = structs.get("ViewConfig") {
        emit_table(&s.fields);
    }

    // ── Permissions ──────────────────────────────────────────────────────────
    println!("### Permissions (`[permissions]`)\n");
    if let Some(s) = structs.get("PermissionsConfig") {
        emit_table(&s.fields);
    }

    // ── File handlers ────────────────────────────────────────────────────────
    print!(
        r#"### File handlers (`[file_handlers]`)

Choose which view opens each file type from the File Explorer. Keys are bare lowercase extensions (e.g. `md`, not `.md`). Values are handler specs:

| Value | Behavior |
|---|---|
| `app:<id>` | Stored config spelling: open a plugin default view by its registry id (e.g. `app:text-editor`) |
| `os` | Hand to the OS default opener (`open` / `xdg-open`) |

Any other value, including `cmd:<command>`, is reported as an invalid setting and ignored. A handler here overrides a plugin's own `file_types` association. Unmapped extensions fall through to manifest associations, then builtin media players, then the OS default.

"#
    );

    // ── Marketplace ──────────────────────────────────────────────────────────
    print!(
        r#"### Marketplace (`[marketplace]`)

Marketplace configuration is beta-gated and is not part of stable v1. Use it only in a beta or explicit worktree channel while testing publishing flows. All fields are optional.

"#
    );
    if let Some(s) = structs.get("MarketplaceConfig") {
        emit_table(&s.fields);
    }

    // ── Default config.toml ──────────────────────────────────────────────────
    println!("## Default config.toml\n");
    println!(
        "This is the built-in template Plexi writes when it creates or resets the active channel config.\n"
    );
    println!("```toml");
    print!("{default_toml}");
    if !default_toml.ends_with('\n') {
        println!();
    }
    println!("```");
}

fn emit_table_refs(fields: &[&FieldInfo]) {
    println!("| Field | Type | Default | Description |");
    println!("|---|---|---|---|");
    for f in fields {
        let doc = if f.doc.is_empty() { "—" } else { &f.doc };
        println!("| `{}` | {} | {} | {} |", f.name, f.ty, f.default, doc);
    }
    println!();
}
