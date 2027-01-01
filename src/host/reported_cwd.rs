//! The folder a shell says it is in.
//!
//! PowerShell's `cd` does not move the process, and Windows offers no way to
//! ask another process for its folder. So on Windows the prompt reports it with
//! `OSC 9;9;<path>`, the sequence Windows Terminal and ConEmu read, and a pane
//! reads it here.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const REPORT: &[u8] = b"\x1b]9;9;";
/// Longer than any path Windows accepts, so an unended report cannot grow.
const LIMIT: usize = 128 * 1024;

/// Wraps the prompt the user's profile set up. It runs after the profile. No
/// double quotes: the text is one command-line argument.
pub(crate) const POWERSHELL_PROMPT: &str = "$global:PlexiPrompt = $function:prompt; \
function global:prompt { \
$text = [string](& $global:PlexiPrompt | Select-Object -First 1); \
if ($text -eq '') { $text = 'PS>' }; \
$dir = (Get-Location -PSProvider FileSystem).ProviderPath; \
[string][char]27 + ']9;9;' + $dir + [string][char]7 + $text }";

/// The same report for cmd, put before `prompt`.
pub(crate) fn cmd_prompt(prompt: Option<&str>) -> String {
    format!("$e]9;9;$P$e\\{}", prompt.unwrap_or("$P$G"))
}

#[derive(Clone, Default)]
pub(crate) struct ReportedCwd(Arc<Mutex<Option<PathBuf>>>);

impl ReportedCwd {
    /// The last folder reported, while it still exists.
    pub(crate) fn get(&self) -> Option<PathBuf> {
        let path = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
        path.is_dir().then_some(path)
    }

    /// Reads the pane's output and keeps this up to date.
    pub(crate) fn tap(&self) -> egui_term::ByteTapHandle {
        egui_term::ByteTapHandle::new(Tap {
            cwd: self.clone(),
            pending: Vec::new(),
        })
    }
}

struct Tap {
    cwd: ReportedCwd,
    /// What may be a report so far; a read can end anywhere inside one.
    pending: Vec<u8>,
}

impl egui_term::PtyByteTap for Tap {
    fn on_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        for &byte in bytes {
            if self.pending.len() < REPORT.len() {
                if byte != REPORT[self.pending.len()] {
                    self.pending.clear();
                }
                if byte == REPORT[self.pending.len()] {
                    self.pending.push(byte);
                }
                continue;
            }
            // BEL ends a report, and so does ESC `\`.
            if byte == 0x07 || byte == 0x1b {
                let path = String::from_utf8_lossy(&self.pending[REPORT.len()..]).into_owned();
                let path = path.trim_matches('"');
                if !path.is_empty() {
                    *self.cwd.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.into());
                }
                self.pending.clear();
                if byte == 0x1b {
                    self.pending.push(byte);
                }
            } else if self.pending.len() == LIMIT {
                self.pending.clear();
            } else {
                self.pending.push(byte);
            }
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_term::PtyByteTap;

    fn reported(chunks: &[&[u8]]) -> Option<PathBuf> {
        let cwd = ReportedCwd::default();
        let mut tap = Tap { cwd: cwd.clone(), pending: Vec::new() };
        for chunk in chunks {
            assert!(tap.on_bytes(chunk).is_empty());
        }
        let path = cwd.0.lock().unwrap().clone();
        path
    }

    #[test]
    fn reads_a_report_split_anywhere() {
        let text = b"hi\x1b\x1b]9;9;C:\\Users\\A B\x07PS C:\\> ";
        for at in 0..text.len() {
            let (a, b) = text.split_at(at);
            assert_eq!(reported(&[a, b]), Some("C:\\Users\\A B".into()), "split at {at}");
        }
    }

    #[test]
    fn the_last_report_wins_with_either_ending() {
        let text = b"\x1b]9;9;\"C:\\one\"\x07\x1b]9;9;C:\\two\x1b\\\x1b]9;9;C:\\three\x1b\\";
        assert_eq!(reported(&[text]), Some("C:\\three".into()));
    }

    #[test]
    fn other_sequences_are_not_reports() {
        assert_eq!(reported(&[b"\x1b]9;hello\x07\x1b]0;title\x07\x1b[9;9H"]), None);
    }

    #[test]
    fn a_folder_that_is_gone_is_not_used() {
        let cwd = ReportedCwd::default();
        *cwd.0.lock().unwrap() = Some("/nonexistent/plexi".into());
        assert_eq!(cwd.get(), None);
    }

    #[test]
    fn the_powershell_hook_survives_a_command_line() {
        assert!(!POWERSHELL_PROMPT.contains('"') && !POWERSHELL_PROMPT.contains('\n'));
    }
}
