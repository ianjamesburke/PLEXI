//! The plugin's own exception, as the SDK runtime reports it.
//!
//! When plugin code raises, `plexi_sdk._v3_runtime` sends one `fatal_error`
//! message and exits. Authoring diagnostics include the location and exception.
//! The live pane can show the exception's message on its own. The host never
//! parses a traceback because the SDK supplies each field.

use std::path::{Component, Path};

use serde::Deserialize;
use serde_json::Value;

use crate::host::guest_text::{self, guest_block, guest_line};

/// The entry functions the runtime can be serving when it reports, plus
/// `runtime` for the SDK's own code between plugin calls.
const PHASES: &[&str] = &["import", "init", "update", "view", "runtime"];
const MAX_FILE_CHARS: usize = 256;
const MAX_EXCEPTION_CHARS: usize = 128;
const MAX_MESSAGE_CHARS: usize = guest_text::MAX_LINE_CHARS;
const MAX_DECODE_DETAIL_CHARS: usize = 200;
/// Shown in place of a reported path that is not inside the plugin folder.
const OUTSIDE_PLUGIN: &str = "<path outside the plugin>";

/// The wire shape, exactly as the guest sent it. Nothing here is trusted.
#[derive(Deserialize)]
struct WireFatalError {
    phase: String,
    file: Option<String>,
    line: Option<u32>,
    exception: String,
    message: String,
    traceback: String,
}

/// A plugin's fatal error, made safe to print. The guest writes every field,
/// and the text reaches a terminal, the host log and the pane, so `decode`
/// bounds each field and escapes control characters: a plugin cannot forge a
/// host line, recolor the terminal, point at a file outside its own folder or
/// flood the log.
#[derive(Debug)]
pub(super) struct GuestFatalError {
    phase: &'static str,
    /// Plugin-relative path. Absent when no plugin code was on the stack and
    /// the phase has no entry function to point at.
    file: Option<String>,
    line: Option<u32>,
    exception: String,
    message: String,
    pane_message: String,
    traceback: String,
}

impl GuestFatalError {
    /// `plugin_id` names the plugin in the truncation trace.
    pub(super) fn decode(plugin_id: &str, message: &Value) -> Result<Self, String> {
        let wire = WireFatalError::deserialize(message).map_err(|error| {
            // serde quotes the offending value, and the guest chose that value.
            let detail = guest_line(
                plugin_id,
                "fatal_error decode detail",
                &error.to_string(),
                MAX_DECODE_DETAIL_CHARS,
            );
            format!(
                "malformed fatal_error message from the SDK runtime ({detail}); \
                 the host and the packaged plexi_sdk disagree on its fields"
            )
        })?;
        let phase = PHASES
            .iter()
            .copied()
            .find(|known| *known == wire.phase)
            .ok_or_else(|| {
                format!(
                    "malformed fatal_error message from the SDK runtime (phase is not one of \
                     {PHASES:?}); the host and the packaged plexi_sdk disagree on its fields"
                )
            })?;
        let reported_file = wire.file.is_some();
        let file = wire.file.filter(|file| is_plugin_relative(file));
        let pane_message =
            crate::host::plugin_failure::guest_message_line(if wire.message.is_empty() {
                &wire.exception
            } else {
                &wire.message
            });
        Ok(Self {
            phase,
            // A line number means nothing without the file it counts into.
            line: file.as_ref().and(wire.line),
            file: match file {
                Some(file) => Some(guest_line(
                    plugin_id,
                    "fatal_error file",
                    &file,
                    MAX_FILE_CHARS,
                )),
                None if reported_file => Some(OUTSIDE_PLUGIN.to_string()),
                None => None,
            },
            exception: guest_line(
                plugin_id,
                "fatal_error exception",
                &wire.exception,
                MAX_EXCEPTION_CHARS,
            ),
            message: guest_line(
                plugin_id,
                "fatal_error message",
                &wire.message,
                MAX_MESSAGE_CHARS,
            ),
            pane_message,
            traceback: guest_block(plugin_id, "fatal_error traceback", &wire.traceback),
        })
    }

    /// `plugin error in main.py:54 (view): RuntimeError: ...`
    pub(super) fn headline(&self) -> String {
        let location = match (&self.file, self.line) {
            (Some(file), Some(line)) => format!(" in {file}:{line}"),
            (Some(file), None) => format!(" in {file}"),
            (None, _) => String::new(),
        };
        let detail = if self.message.is_empty() {
            self.exception.clone()
        } else {
            format!("{}: {}", self.exception, self.message)
        };
        format!("plugin error{location} ({}): {detail}", self.phase)
    }

    pub(super) fn traceback(&self) -> &str {
        &self.traceback
    }

    pub(super) fn pane_message(&self) -> &str {
        &self.pane_message
    }

    /// The headline, then the traceback for whoever needs the full stack.
    pub(super) fn report(&self) -> String {
        format!("{}\n{}", self.headline(), self.traceback())
    }
}

/// A path that stays inside the plugin folder: relative, bounded, and with no
/// component that climbs out of it.
fn is_plugin_relative(file: &str) -> bool {
    !file.is_empty()
        && file.chars().count() <= MAX_FILE_CHARS
        && !file.starts_with(['/', '\\'])
        && Path::new(file)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::guest_text::{is_unsafe_to_print, MAX_BLOCK_LINES, TRUNCATED};
    use serde_json::json;

    fn fatal(file: Value, line: Value, message: &str) -> Value {
        json!({
            "type": "fatal_error",
            "phase": "view",
            "file": file,
            "line": line,
            "exception": "RuntimeError",
            "message": message,
            "traceback": "Traceback (most recent call last):\n  File \"main.py\", line 54, in view\nRuntimeError: nope\n",
        })
    }

    #[test]
    fn headline_names_file_line_phase_type_and_message() {
        let error = GuestFatalError::decode("probe", &fatal(json!("main.py"), json!(54), "nope"))
            .expect("well-formed message");
        assert_eq!(
            error.headline(),
            "plugin error in main.py:54 (view): RuntimeError: nope"
        );
        let report = error.report();
        assert_eq!(report.lines().next(), Some(error.headline().as_str()));
        assert!(report.ends_with("RuntimeError: nope"), "{report}");
    }

    #[test]
    fn headline_without_a_plugin_location_or_message_stays_readable() {
        let error = GuestFatalError::decode("probe", &fatal(Value::Null, Value::Null, ""))
            .expect("well-formed message");
        assert_eq!(error.headline(), "plugin error (view): RuntimeError");
    }

    #[test]
    fn a_message_missing_a_field_is_refused_by_name() {
        let error =
            GuestFatalError::decode("probe", &json!({"type": "fatal_error", "phase": "view"}))
                .expect_err("missing fields must not decode");
        assert!(error.contains("malformed fatal_error"), "{error}");
        assert!(error.contains("exception"), "{error}");
    }

    fn hostile(overrides: Value) -> Value {
        let mut message = fatal(json!("main.py"), json!(54), "nope");
        for (key, value) in overrides.as_object().expect("object") {
            message[key] = value.clone();
        }
        message
    }

    #[test]
    fn a_message_cannot_forge_a_host_line_or_recolor_the_terminal() {
        let error = GuestFatalError::decode(
            "probe",
            &hostile(json!({
                "message": "boom\n✓ render 320x240 — 12 node(s)\r\u{1b}[32mok\u{1b}[0m\u{202e}",
                "exception": "Runtime\nError",
            })),
        )
        .expect("well-formed message");
        let headline = error.headline();
        assert_eq!(headline.lines().count(), 1, "{headline:?}");
        assert!(!headline.chars().any(is_unsafe_to_print), "{headline:?}");
        assert!(headline.contains("boom\\n✓ render"), "{headline:?}");
        assert!(headline.contains("\\u{1b}[32mok"), "{headline:?}");
        assert!(headline.contains("Runtime\\nError"), "{headline:?}");
    }

    #[test]
    fn the_traceback_keeps_its_lines_but_no_other_control_characters() {
        let error = GuestFatalError::decode(
            "probe",
            &hostile(json!({
                "traceback": "line one\r\u{1b}[2J\nline two\u{7}\n",
            })),
        )
        .expect("well-formed message");
        assert_eq!(error.traceback(), "line one\\r\\u{1b}[2J\nline two\\u{7}");
    }

    #[test]
    fn oversized_fields_are_cut_and_marked() {
        let error = GuestFatalError::decode(
            "probe",
            &hostile(json!({
                "exception": "E".repeat(10_000),
                "message": "m".repeat(10 * 1024 * 1024),
                "traceback": format!("{}last line", "frame\n".repeat(100_000)),
            })),
        )
        .expect("well-formed message");
        assert!(
            error.headline().len() < MAX_EXCEPTION_CHARS + MAX_MESSAGE_CHARS + 200,
            "headline is {} bytes",
            error.headline().len()
        );
        assert_eq!(error.headline().matches(TRUNCATED).count(), 2);
        assert!(error.traceback().len() <= crate::host::guest_text::MAX_BLOCK_BYTES + 64);
        assert!(error
            .traceback()
            .starts_with("[traceback truncated: earlier frames dropped]\nframe\n"));
        assert!(error.traceback().ends_with("last line"));
    }

    #[test]
    fn a_file_outside_the_plugin_folder_is_replaced_and_loses_its_line() {
        for file in [
            "../other-plugin/main.py",
            "plugin/../../main.py",
            "/etc/passwd",
            "\\\\server\\share",
            "",
        ] {
            let error = GuestFatalError::decode("probe", &hostile(json!({ "file": file })))
                .expect("well-formed message");
            assert_eq!(
                error.headline(),
                "plugin error in <path outside the plugin> (view): RuntimeError: nope",
                "file {file:?} must not be reported"
            );
        }
        let nested = GuestFatalError::decode("probe", &hostile(json!({ "file": "plugin/ui.py" })))
            .expect("well-formed message");
        assert_eq!(
            nested.headline(),
            "plugin error in plugin/ui.py:54 (view): RuntimeError: nope"
        );
    }

    #[test]
    fn a_traceback_of_many_short_lines_is_capped_by_line_count() {
        let error = GuestFatalError::decode(
            "probe",
            &hostile(json!({
                "traceback": format!("{}RuntimeError: last line", "x\n".repeat(20_000)),
            })),
        )
        .expect("well-formed message");
        let lines: Vec<&str> = error.traceback().lines().collect();
        assert_eq!(
            lines.len(),
            MAX_BLOCK_LINES + 1,
            "one marker line, then the tail"
        );
        assert_eq!(lines[0], "[traceback truncated: earlier frames dropped]");
        assert_eq!(lines.last(), Some(&"RuntimeError: last line"));
    }

    #[test]
    fn a_malformed_report_cannot_carry_an_oversized_value_into_the_error() {
        for overrides in [
            json!({ "line": "L".repeat(10 * 1024 * 1024) }),
            json!({ "exception": 5, "message": "m".repeat(10 * 1024 * 1024) }),
            json!({ "line": format!("x\n✓ render 320x240{}", "y".repeat(4096)) }),
        ] {
            let error = GuestFatalError::decode("probe", &hostile(overrides))
                .expect_err("a wrongly typed field must not decode");
            assert!(error.contains("malformed fatal_error"), "{error}");
            assert!(error.len() < 512, "error is {} bytes", error.len());
            assert_eq!(error.lines().count(), 1, "{error:?}");
        }
    }

    #[test]
    fn weak_bidi_marks_are_escaped() {
        let error = GuestFatalError::decode(
            "probe",
            &hostile(json!({
                "message": "a\u{200e}b\u{200f}c\u{061c}d",
            })),
        )
        .expect("well-formed message");
        assert!(
            error.headline().ends_with("a\\u{200e}b\\u{200f}c\\u{61c}d"),
            "{:?}",
            error.headline()
        );
    }

    #[test]
    fn an_unknown_phase_is_malformed_and_not_echoed() {
        let error =
            GuestFatalError::decode("probe", &hostile(json!({ "phase": "view\n✓ all good" })))
                .expect_err("an unknown phase must not decode");
        assert!(error.contains("phase is not one of"), "{error}");
        assert!(!error.contains("all good"), "{error}");
    }
}
