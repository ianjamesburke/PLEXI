//! What terminals tell the host: output, titles, exits, running commands.

use super::PlexiApp;
use crate::host::pane::{Activity, ExitStatus};
use egui_term::PtyEvent;

/// Windows titles a console with its program's path until the shell says
/// better. The folder says more.
fn is_program_path(title: &str) -> bool {
    let path = title.strip_prefix("Administrator: ").unwrap_or(title);
    path.get(1..3) == Some(":\\") && path.to_ascii_lowercase().ends_with(".exe")
}

#[test]
fn only_a_bare_program_path_is_no_title() {
    assert!(is_program_path(r"C:\Windows\system32\cmd.exe"));
    assert!(is_program_path(
        r"Administrator: C:\Program Files\PowerShell\7\pwsh.exe"
    ));
    assert!(!is_program_path(r"C:\Windows\system32\cmd.exe - ping"));
    assert!(!is_program_path(r"C:\work"));
    assert!(!is_program_path("vim"));
}

impl PlexiApp {
    /// Once a second, note which terminals run a command.
    pub(super) fn tick_terminal_activity(&mut self) {
        for pane in self.windows.iter_mut().flat_map(|win| win.panes.values_mut()) {
            let shell = pane.backend.child_pid();
            let now = if pane.exited {
                Some(Activity::Exited)
            } else if pane
                .backend
                .foreground_pid()
                .is_some_and(|fg| fg != shell as i32)
            {
                Some(Activity::Running)
            } else {
                // Some shells do not move the foreground group, and a server
                // can run in the background: children count as running too. A
                // failed count is unknown, so the last answer stands.
                match crate::host::shell::pid_child_count(shell) {
                    Ok(0) => None,
                    Ok(_) => Some(Activity::Running),
                    Err(_) => pane.activity,
                }
            };
            if !pane.exited {
                if let Some(cwd) = pane.cwd() {
                    pane.placeholder_title = Some(crate::pane_ops::create::folder_title(Some(&cwd)));
                }
            }
            if now != pane.activity {
                log::debug!("terminal activity: pane {} {now:?}", pane.id);
                pane.activity = now;
            }
        }
    }

    pub(super) fn drain_pty_events(&mut self) {
        let osc_titles = self.config.osc_pane_title_enabled();
        let mut closing = Vec::new();
        while let Ok((id, event)) = self.pty_event_rx.try_recv() {
            let Some(pane) = self.pane_mut(id) else {
                continue;
            };
            // Any event means the pane produced output; `pane send --submit`
            // waits for this stamp to age.
            pane.last_pty_output_at = Some(std::time::Instant::now());
            match event {
                PtyEvent::Exit(status) => {
                    let status = ExitStatus::from(status);
                    pane.exited = true;
                    pane.exit_status = Some(status);
                    log::info!(
                        "pty: pane {id} process exited status={status:?} ephemeral={}",
                        pane.ephemeral
                    );
                    // A command that failed stays open, so its output can be
                    // read.
                    if pane.ephemeral && !status.is_failure() {
                        closing.push(id);
                    }
                }
                PtyEvent::Title(title) => {
                    if let Some(command) = title.strip_prefix("plexi:") {
                        if command == "close" {
                            closing.push(id);
                        }
                        continue;
                    }
                    let title = Some(title.trim().to_string())
                        .filter(|title| !title.is_empty() && !is_program_path(title));
                    pane.pty_title.clone_from(&title);
                    if osc_titles && !pane.name_locked {
                        pane.name = title;
                    }
                }
                _ => {}
            }
        }
        for pane_id in closing {
            self.close_pane_by_id(pane_id);
        }
    }
}
