//! `plexi completions`: shell completion scripts.

use clap::CommandFactory;
use clap_complete::{generate, Shell};

pub fn render_completions(shell: &str, binary_name: &str) -> Result<Vec<u8>, String> {
    let shell: Shell = shell
        .parse()
        .map_err(|_| format!("no completions for {shell:?}; try zsh, bash, fish or powershell"))?;
    let mut script = Vec::new();
    generate(
        shell,
        &mut super::args::Cli::command(),
        binary_name,
        &mut script,
    );
    if shell == Shell::Zsh {
        let text = String::from_utf8_lossy(&script);
        script = fix_zsh_folder_conflict(&text).into_bytes();
    }
    Ok(script)
}

pub fn completions_cli(shell: &str, binary_name: &str) -> i32 {
    match render_completions(shell, binary_name) {
        Ok(script) => {
            use std::io::Write;
            let _ = std::io::stdout().write_all(&script);
            0
        }
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    }
}

/// clap_complete emits `folder` as a positional spec before the
/// subcommand slot. When the user types `plexi pane <Tab>`, zsh assigns
/// "pane" to that spec (position 1) instead of the subcommand slot
/// (position 2), so `$line[2]` is empty and no subcommand case matches.
///
/// Fix: strip the conflicting folder spec and reindex the outer
/// dispatch from `$line[2]` to `$line[1]`. All nested subcommand blocks
/// already use `$line[1]`, so a global `$line[2]` → `$line[1]` substitution
/// only affects the outer dispatch.
fn fix_zsh_folder_conflict(script: &str) -> String {
    let without_spec: String = script
        .lines()
        .filter(|line| !line.contains("::folder"))
        .flat_map(|line| [line, "\n"])
        .collect();
    without_spec.replace("$line[2]", "$line[1]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_shell_gets_a_script_for_this_binary() {
        for shell in ["zsh", "bash", "fish", "powershell"] {
            let script = String::from_utf8(render_completions(shell, "plexi-alpha").unwrap());
            assert!(script.unwrap().contains("plexi-alpha"), "{shell}");
        }
        assert!(render_completions("tcsh", "plexi").is_err());
    }
}
