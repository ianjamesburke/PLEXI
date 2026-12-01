use std::time::{Duration, Instant};

use super::guest_text;

pub(super) const REPEAT_SUMMARY_INTERVAL: Duration = Duration::from_secs(2);
const MAX_NOTICE_CHARS: usize = 256;

/// The latest failure and its accumulated count. The log retains the history.
#[derive(Default)]
pub(crate) struct PluginFailures {
    pub(crate) latest: Option<PluginFailure>,
    /// The plugin's own errors since the last reload began. Unlike a refusal,
    /// these are still news when the reload ends.
    raised: Option<PluginFailure>,
    pub(crate) reload_requested: bool,
    pub(crate) reloading: bool,
    plugin_name: Option<String>,
    burst: Option<FailureBurst>,
}

#[derive(Clone)]
pub(crate) struct PluginFailure {
    pub(crate) reason: String,
    pub(crate) guest_message: Option<String>,
    pub(crate) text: String,
    pub(crate) count: u32,
    pub(crate) at: Instant,
}

struct FailureBurst {
    text: String,
    last_at: Instant,
    summary_at: Instant,
    repeats: u32,
}

impl FailureBurst {
    fn summarize(&mut self, now: Instant) {
        if self.repeats > 0 {
            log::info!("{} ({} identical repeats)", self.text, self.repeats);
            self.repeats = 0;
            self.summary_at = now + REPEAT_SUMMARY_INTERVAL;
        }
    }
}

impl PluginFailures {
    pub(crate) fn notice_revision(&self) -> (bool, Option<(Instant, u32)>) {
        (
            self.reloading,
            self.latest
                .as_ref()
                .map(|failure| (failure.at, failure.count)),
        )
    }

    pub(crate) fn set_plugin_name(&mut self, name: &str) {
        self.plugin_name = Some(chrome_line(name, guest_text::MAX_TITLE_CHARS));
    }

    pub(crate) fn plugin_name<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.plugin_name.as_deref().unwrap_or(fallback)
    }

    pub(crate) fn begin_reload(&mut self) {
        self.dismiss();
        self.reloading = true;
    }

    /// The first frame of the new guest: a refusal made while it was not
    /// ready is over.
    pub(super) fn finish_reload(&mut self) {
        self.latest = self.raised.take();
        self.reloading = false;
    }

    pub(crate) fn dismiss(&mut self) {
        self.latest = None;
        self.raised = None;
    }

    pub(crate) fn summarize_due(&mut self, now: Instant) -> Option<Instant> {
        let burst = self.burst.as_mut()?;
        if now >= burst.summary_at {
            burst.summarize(now);
        }
        (burst.repeats > 0).then_some(burst.summary_at)
    }

    pub(crate) fn flush_repeat_summary(&mut self) {
        if let Some(burst) = &mut self.burst {
            burst.summarize(Instant::now());
        }
    }

    pub(crate) fn record(&mut self, plugin_id: &str, reason: &str, detail: &str) {
        self.record_with_message(plugin_id, reason, detail, None);
    }

    /// Record an exception the plugin raised and outlived.
    pub(super) fn record_raised(
        &mut self,
        plugin_id: &str,
        reason: &str,
        detail: &str,
        message: &str,
    ) {
        self.record_with_message(plugin_id, reason, detail, Some(message));
        let count = self
            .raised
            .as_ref()
            .map_or(1, |failure| failure.count.saturating_add(1));
        self.raised = self
            .latest
            .clone()
            .map(|latest| PluginFailure { count, ..latest });
    }

    pub(super) fn record_with_message(
        &mut self,
        plugin_id: &str,
        reason: &str,
        detail: &str,
        message: Option<&str>,
    ) {
        let plugin_id = guest_text::shown(plugin_id);
        let logged_reason = guest_text::bound_line(reason, guest_text::MAX_LINE_CHARS).0;
        let detail = guest_text::bound_line(detail, guest_text::MAX_LINE_CHARS).0;
        let text = format!("plugin::{plugin_id}: {logged_reason} — {detail}");
        let now = Instant::now();
        if let Some(burst) = self.burst.as_mut().filter(|burst| {
            burst.text == text && now.duration_since(burst.last_at) < REPEAT_SUMMARY_INTERVAL
        }) {
            burst.last_at = now;
            burst.repeats = burst.repeats.saturating_add(1);
            self.summarize_due(now);
        } else {
            if let Some(burst) = &mut self.burst {
                burst.summarize(now);
            }
            log::warn!("{text}");
            self.burst = Some(FailureBurst {
                text: text.clone(),
                last_at: now,
                summary_at: now + REPEAT_SUMMARY_INTERVAL,
                repeats: 0,
            });
        }
        let count = self
            .latest
            .as_ref()
            .map_or(1, |failure| failure.count.saturating_add(1));
        if let Some(latest) = self.latest.as_mut().filter(|latest| latest.text == text) {
            latest.count = count;
            return;
        }
        self.latest = Some(PluginFailure {
            reason: chrome_line(reason, MAX_NOTICE_CHARS),
            guest_message: message.map(guest_message_line),
            text,
            count,
            at: now,
        });
    }
}

impl Drop for PluginFailures {
    fn drop(&mut self) {
        self.flush_repeat_summary();
    }
}

pub(super) fn guest_message_line(text: &str) -> String {
    chrome_line(text, MAX_NOTICE_CHARS)
}

fn chrome_line(text: &str, limit: usize) -> String {
    let mut chars = text.chars().filter(|&c| !guest_text::is_unsafe_to_print(c));
    let mut line: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        line.pop();
        line.push('…');
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_failures_keep_one_latest_notice_and_log_each_occurrence() {
        let logs = crate::testing::test_log::capture();
        let mut failures = PluginFailures::default();
        for n in 1..=10 {
            failures.record("probe", "View update refused", &format!("detail {n}"));
        }
        let failure = failures.latest.as_ref().expect("one notice");
        let lines = logs.lines();
        assert_eq!(failure.count, 10);
        assert_eq!(lines.len(), 10);
        assert_eq!(lines.last(), Some(&failure.text));
        assert!(failure.text.ends_with("detail 10"));
    }

    #[test]
    fn guest_notice_is_single_line_and_elided() {
        let untrusted = format!("Plexi:\n\u{1b}\u{202e} {}", "x".repeat(300));
        let line = chrome_line(&untrusted, MAX_NOTICE_CHARS);
        assert!(line.starts_with("Plexi: "));
        assert!(!line.chars().any(guest_text::is_unsafe_to_print));
        assert_eq!(line.chars().count(), MAX_NOTICE_CHARS);
        assert!(line.ends_with('…'));
    }

    #[test]
    fn repeated_failures_summarize_the_count_at_a_fixed_interval() {
        let logs = crate::testing::test_log::capture();
        let mut failures = PluginFailures::default();
        for _ in 0..10 {
            failures.record("probe", "View update refused", "detail");
        }
        let text = &failures.latest.as_ref().unwrap().text;
        assert_eq!(logs.lines(), std::slice::from_ref(text));
        assert_eq!(
            failures.summarize_due(Instant::now() + REPEAT_SUMMARY_INTERVAL),
            None
        );
        assert_eq!(
            logs.lines().last().unwrap(),
            "plugin::probe: View update refused — detail (9 identical repeats)"
        );
    }
}
