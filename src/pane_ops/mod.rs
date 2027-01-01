//! What can be done to panes, as methods on `PlexiApp`: [`create`] starts
//! terminals, [`layout`] splits, tabs, moves and closes them, and
//! [`workspace`] handles contexts, windows and saving.

pub(crate) mod create;
mod layout;
mod workspace;

pub(crate) use layout::{ SwapResult};

/// Make the shell in `settings` run `cmd` first. With `close_on_exit` the pane
/// ends with the command; otherwise it goes on as an ordinary shell.
pub(super) fn apply_initial_cmd(
    settings: &mut egui_term::BackendSettings,
    cmd: &str,
    close_on_exit: bool,
) {
    let shell = settings.shell.clone();
    let name = crate::host::shell::shell_name(&shell);
    let args: Vec<String> = match name.as_str() {
        "powershell" | "pwsh" => {
            if close_on_exit {
                ["-NoLogo", "-Command", cmd].map(String::from).to_vec()
            } else {
                // The prompt hook first: the command may never return.
                let hook = crate::host::reported_cwd::POWERSHELL_PROMPT;
                ["-NoLogo", "-NoExit", "-Command", &format!("{hook}; {cmd}")]
                    .map(String::from)
                    .to_vec()
            }
        }
        "cmd" => vec![if close_on_exit { "/C" } else { "/K" }.into(), cmd.into()],
        _ => {
            let login = match name.as_str() {
                "zsh" | "bash" => &["-i", "-l", "-c"][..],
                "fish" => &["--login", "-c"],
                _ => &["-l", "-c"],
            };
            let script = if close_on_exit {
                cmd.to_string()
            } else {
                let again = match name.as_str() {
                    "fish" => format!("exec \"{shell}\" --login -i"),
                    "bash" => match crate::host::shell::ensure_bash_shell_integration() {
                        Ok(rc) => format!("exec \"{shell}\" --rcfile \"{}\" -i", rc.display()),
                        Err(_) => format!("exec \"{shell}\" -i -l"),
                    },
                    _ => format!("exec \"{shell}\" -i -l"),
                };
                // A command ending in `&` or a comment still needs the shell
                // after it, so it starts on a line of its own.
                format!("{}\n{again}", cmd.trim())
            };
            login
                .iter()
                .map(|arg| arg.to_string())
                .chain([script])
                .collect()
        }
    };
    settings.args = args;
}
