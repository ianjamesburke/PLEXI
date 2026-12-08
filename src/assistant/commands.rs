//! Slash command parsing for the host Assistant.
//!
//! Commands are recognized only when `/` is the first non-whitespace
//! character in the composer (spec: docs/assistant-host-plugin.md). The
//! parser is a pure function — no model or store access — so it is unit
//! tested in isolation.

/// One parsed slash command: the bare name (no leading `/`) plus the raw
/// argument string after the name (trimmed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    pub name: String,
    pub args: String,
}

/// The built-in command table: `(name, purpose)`. Every entry maps to a real
/// handler in `AssistantModel::execute_command`; unimplemented ideas live in
/// stint tasks and `docs/assistant-host-plugin.md`, never in this surface.
pub const BUILT_IN_COMMANDS: &[(&str, &str)] = &[
    ("help", "List the built-in commands."),
    ("clear", "Start a new conversation in the same workspace."),
    (
        "new",
        "Create a new named conversation without deleting the current one.",
    ),
    (
        "tools",
        "Show plugin connector tools and event streams with their broker decisions.",
    ),
    (
        "plugins",
        "Show plugin connectors available in the workspace.",
    ),
    ("skills", "Show installed user and workspace skills."),
    (
        "context",
        "Show token use, instructions, active context, and enabled tools.",
    ),
    ("hooks", "Show active lifecycle hooks and their source."),
    (
        "permissions",
        "Show persisted grants for the assistant actor.",
    ),
    ("revoke", "Revoke a persisted grant by target id."),
    (
        "audit",
        "Show recent Assistant tool calls, grants, plugin writes, and denied attempts.",
    ),
    (
        "thoughts",
        "Show or hide the model's reasoning for every turn.",
    ),
    ("model", "Show or change the model tier for this session."),
    (
        "agent",
        "List, inspect, create, edit, or switch Assistant agents.",
    ),
    (
        "effort",
        "Show or change reasoning effort for this session.",
    ),
    (
        "settings",
        "Show resolved Assistant settings and their sources.",
    ),
    ("config", "Show Assistant settings (alias for /settings)."),
    ("resume", "List or resume a prior workspace conversation."),
    (
        "history",
        "Show turns, checkpoints, compactions, and interruptions.",
    ),
    (
        "rewind",
        "Rewind conversation context to an explicit turn or checkpoint.",
    ),
    (
        "compact",
        "Compact older context while preserving raw history.",
    ),
    ("export", "Export the transcript and Assistant audit log."),
];

/// Parse `input` as a slash command. Returns `None` when the input is not a
/// command: empty, `/` not the first non-whitespace character, or a bare `/`
/// with no name.
pub fn parse_slash_command(input: &str) -> Option<ParsedCommand> {
    let trimmed = input.trim_start();
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    if name.is_empty() {
        return None;
    }
    let args = parts.next().unwrap_or("").trim().to_string();
    Some(ParsedCommand {
        name: name.to_string(),
        args,
    })
}

/// True while the composer should show the command picker: `/` is the first
/// non-whitespace character and the user is still typing the command name
/// (no whitespace after it yet).
pub fn picker_active(input: &str) -> bool {
    let trimmed = input.trim_start();
    match trimmed.strip_prefix('/') {
        Some(rest) => !rest.contains(char::is_whitespace),
        None => false,
    }
}

/// Filter the built-in command table by a picker query (the text typed after
/// `/`). Empty query returns the full table.
pub(super) fn filter_commands(query: &str, pi_mode: bool) -> Vec<(&'static str, &'static str)> {
    let q = query.to_lowercase();
    BUILT_IN_COMMANDS
        .iter()
        .filter(|(name, _)| name.contains(&q) && available(name, pi_mode))
        .copied()
        .collect()
}

pub(super) fn available(name: &str, pi_mode: bool) -> bool {
    // The old rewind selectors are Plexi transcript offsets and checkpoints,
    // which cannot address Pi's session tree.
    !pi_mode || name != "rewind"
}

/// Render the `/help` listing as markdown (the transcript renders assistant
/// rows through CommonMark).
pub(super) fn help_text(pi_mode: bool) -> String {
    let mut out = String::from("**Built-in commands:**\n\n");
    for (name, purpose) in filter_commands("", pi_mode) {
        out.push_str(&format!("- `/{name}` — {purpose}\n"));
    }
    if pi_mode {
        out.push_str("\nThe context is a relevance boundary. Pi’s built-in shell and file tools still run with your permissions.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_command_with_args() {
        let cmd = parse_slash_command("/new project notes").unwrap();
        assert_eq!(cmd.name, "new");
        assert_eq!(cmd.args, "project notes");
    }

    #[test]
    fn parses_command_without_args() {
        let cmd = parse_slash_command("/clear").unwrap();
        assert_eq!(cmd.name, "clear");
        assert_eq!(cmd.args, "");
    }

    #[test]
    fn leading_whitespace_is_allowed() {
        let cmd = parse_slash_command("   /help").unwrap();
        assert_eq!(cmd.name, "help");
    }

    #[test]
    fn slash_mid_text_is_not_a_command() {
        assert_eq!(parse_slash_command("look at /etc/hosts"), None);
        assert_eq!(parse_slash_command("a/b"), None);
    }

    #[test]
    fn bare_slash_is_not_a_command() {
        assert_eq!(parse_slash_command("/"), None);
        assert_eq!(parse_slash_command("  / "), None);
    }

    #[test]
    fn empty_input_is_not_a_command() {
        assert_eq!(parse_slash_command(""), None);
        assert_eq!(parse_slash_command("   "), None);
    }

    #[test]
    fn unrecognized_name_still_parses() {
        let cmd = parse_slash_command("/frobnicate now").unwrap();
        assert_eq!(cmd.name, "frobnicate");
        assert!(!BUILT_IN_COMMANDS.iter().any(|(n, _)| *n == cmd.name));
    }

    #[test]
    fn picker_opens_on_slash_and_closes_after_name() {
        assert!(picker_active("/"));
        assert!(picker_active("/cl"));
        assert!(picker_active("  /he"));
        assert!(!picker_active("/clear "));
        assert!(!picker_active("hello /"));
        assert!(!picker_active(""));
    }

    #[test]
    fn filter_matches_substring() {
        let all = filter_commands("", false);
        assert_eq!(all.len(), BUILT_IN_COMMANDS.len());
        let hits = filter_commands("perm", false);
        assert_eq!(
            hits,
            vec![BUILT_IN_COMMANDS
                .iter()
                .copied()
                .find(|(n, _)| *n == "permissions")
                .unwrap()]
        );
        assert!(filter_commands("zzz", false).is_empty());
    }

    #[test]
    fn help_lists_every_builtin_and_marks_none_unimplemented() {
        let help = help_text(false);
        for (name, _) in BUILT_IN_COMMANDS {
            assert!(
                help.contains(&format!("/{name}")),
                "{name} missing from /help"
            );
        }
        assert!(
            !help.contains("not yet implemented"),
            "no built-in should advertise itself as unimplemented"
        );
    }

    #[test]
    fn settings_and_model_handlers_are_exposed_in_help_and_picker() {
        let names: Vec<&str> = BUILT_IN_COMMANDS.iter().map(|(name, _)| *name).collect();

        assert!(names.contains(&"model"));
        assert!(names.contains(&"settings"));
        assert!(names.contains(&"config"));
        assert!(help_text(false).contains("/model"));
        assert_eq!(
            filter_commands("config", false)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            vec!["config"]
        );
    }

    #[test]
    fn conversation_history_commands_are_discoverable() {
        let names: Vec<&str> = BUILT_IN_COMMANDS.iter().map(|(name, _)| *name).collect();
        for expected in ["resume", "history", "rewind", "compact", "export"] {
            assert!(names.contains(&expected), "missing /{expected}");
            assert!(help_text(false).contains(&format!("/{expected}")));
        }
    }
}
