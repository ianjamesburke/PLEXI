//! `plexi profile reset --data`: the typed reset a profile-format refusal names.

pub fn profile_reset_data_cli(json: bool) -> i32 {
    match crate::config::profile_format::reset_data() {
        Ok(report) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"ok": true, "format": report.format, "removed": report.removed})
                );
            } else if report.removed.is_empty() {
                println!(
                    "No saved data to reset; profile stamped at format {}.",
                    report.format
                );
            } else {
                println!(
                    "Reset saved data ({}); profile stamped at format {}. Config and secrets were kept.",
                    report.removed.join(", "),
                    report.format
                );
            }
            0
        }
        Err(error) => {
            log::error!("profile_reset: {error}");
            eprintln!("error: {error}");
            1
        }
    }
}
