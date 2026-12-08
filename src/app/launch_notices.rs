//! One-time launch checks: is this binary the channel's installed build, are
//! old copies of the plugin lying around, did the saved workspace fail to
//! restore, and does the profile still hold a data shape Plexi no longer
//! converts? Each is reported, never acted on.
use super::{ui_mailbox, PlexiApp};

/// Everything the stray scan reads, owned so it can move to the scan thread.
pub(crate) struct StrayScanRequest {
    pub(crate) channel: String,
    pub(crate) home: std::path::PathBuf,
    pub(crate) receipt: Option<plexi_distribution::transaction::Receipt>,
    pub(crate) dirs: Vec<std::path::PathBuf>,
}

/// A finished stray scan, delivered to the UI thread through a mailbox.
pub(crate) struct StrayScan {
    pub(crate) channel: String,
    pub(crate) found: Vec<std::path::PathBuf>,
    pub(crate) elapsed_ms: u128,
}

/// Starts the stray scan off the UI thread; headless hosts record instead.
pub(crate) type StrayScanLauncher =
    fn(StrayScanRequest, ui_mailbox::UiMailbox<StrayScan>) -> std::io::Result<()>;

/// Production launcher: the scan reads every bundle's Info.plist and spawns
/// `plutil` per binary plist, so it never runs on the UI thread.
pub(crate) fn spawn_stray_scan(
    request: StrayScanRequest,
    mailbox: ui_mailbox::UiMailbox<StrayScan>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("stray-scan".into())
        .spawn(move || {
            let started = std::time::Instant::now();
            let found = plexi_distribution::strays::find_for_installation(
                &request.channel,
                &request.home,
                request.receipt.as_ref(),
                &request.dirs,
            );
            let scan = StrayScan {
                channel: request.channel,
                found,
                elapsed_ms: started.elapsed().as_millis(),
            };
            if mailbox.send(scan).is_err() {
                log::warn!(
                    "launch identity: host stopped listening before the stray scan finished"
                );
            }
        })
        .map(|_| ())
}

impl PlexiApp {
    /// Log and notify once at startup. Build identity is compared by build id,
    /// so the managed Applications copy counts as the installed build.
    pub(crate) fn surface_launch_notices(&mut self) {
        let receipt = crate::distribution::installed().unwrap_or_else(|error| {
            log::warn!("launch identity: cannot read installation: {error}");
            None
        });
        match &receipt {
            Some(receipt) => match crate::distribution::installation_mismatch(
                env!("PLEXI_BUILD_ID"),
                crate::distribution::version_text(),
                receipt,
            ) {
                Some(notice) => {
                    log::warn!(
                        "launch identity: running build={} installed build={}: {notice}",
                        env!("PLEXI_BUILD_ID"),
                        receipt.active.build_id
                    );
                    self.queue_launch_notice("Plexi build mismatch", notice);
                }
                None => log::info!(
                    "launch identity: running {} is the installed build",
                    crate::distribution::version_text()
                ),
            },
            None => log::info!(
                "launch identity: running {} without a managed installation",
                crate::distribution::version_text()
            ),
        }
        #[cfg(target_os = "macos")]
        self.surface_stray_bundles(receipt.as_ref());
        self.surface_workspace_load_failure();
        self.surface_retired_data_notices();
        self.refresh_integrity_notice(
            "claude-hook-registration",
            "Claude Code hooks need an update",
            crate::cli::agent::claude_hook_registration_notice(),
        );
    }

    /// A saved workspace that could not be restored is reported once, with
    /// the file and the reason. The session's saves are already refused. A
    /// retired version 2 layout (stint 1312) arrives here too.
    pub(crate) fn surface_workspace_load_failure(&mut self) {
        let block = self.workspace_save_block();
        if let Some(block) = &block {
            log::error!("workspace_load: surfacing restore failure to the user: {block}");
        }
        self.refresh_integrity_notice("workspace-load", "Workspace not restored", block);
    }

    /// Notes and ledger shapes whose converters were deleted (stint 1312): a
    /// pre-tier notes folder and an `agent-ledger.jsonl` ledger. Each is
    /// reported with the file and the fix and never touched, so it is
    /// reported again on every launch until the user moves it.
    pub(crate) fn surface_retired_data_notices(&mut self) {
        let checks = [
            (
                "retired-notes",
                "Old notes folder found",
                crate::notes::pre_tier_notes_error(
                    self.workspace_load_failure
                        .as_ref()
                        .is_some_and(crate::workspace::WorkspaceLoadError::is_retired_version),
                ),
            ),
            (
                "retired-ledger",
                "Old AI ledger found",
                crate::plexi_ai::ledger::retired_ledger_error(),
            ),
            (
                "agent-load-failures",
                "Agent not loaded",
                agent_load_failures_notice(),
            ),
        ];
        let mut reported = 0usize;
        for (condition, title, error) in checks {
            if let Some(error) = &error {
                log::error!("retired data: {error}");
                reported += 1;
            }
            self.refresh_integrity_notice(condition, title, error);
        }
        log::info!("retired data: launch check reported={reported}");
    }

    /// A notice about the user's own data. It ignores the notifications
    /// master switch and stays until acknowledged. The condition is standing,
    /// so it has one identity across launches: a notice restored from an
    /// earlier launch is replaced, never duplicated, and is cleared once the
    /// condition (`body` is `None`) no longer holds.
    fn refresh_integrity_notice(&mut self, condition: &str, title: &str, body: Option<String>) {
        let notify_id = crate::app::notifications::condition_notify_id(condition);
        let before = self.pending_notifications.len();
        self.pending_notifications
            .retain(|notification| notification.notify_id != notify_id);
        let replaced = before - self.pending_notifications.len();
        let Some(body) = body else {
            if replaced > 0 {
                log::info!("launch notice: {title:?} cleared, its condition no longer holds");
                self.save_notifications();
                self.sync_attention_queue();
            }
            return;
        };
        log::info!("launch notice: {title:?} replaced={replaced}");
        let queued = self.enqueue_notification(
            crate::app::notifications::NotifySource::HostIntegrity,
            crate::app::notifications::PendingNotification {
                notify_id,
                title: title.to_string(),
                body,
                // Profile data belongs to the whole host, not one context.
                scope: plexi_protocol::NotifyScope::Global,
                required: true,
                ..Default::default()
            },
        );
        if !queued {
            log::error!("launch notice: {title:?} was not queued");
        }
    }

    /// Only the Applications folders are scanned here: Downloads and Desktop
    /// are privacy-protected and reading them at launch would prompt. The
    /// installer scans every candidate directory.
    #[cfg(target_os = "macos")]
    fn surface_stray_bundles(
        &mut self,
        receipt: Option<&plexi_distribution::transaction::Receipt>,
    ) {
        use plexi_distribution::release;
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let channel = crate::config::build_channel().unwrap_or_else(|| "stable".into());
        let channel = release::normalized_channel(&channel).to_string();
        let dirs = vec![
            std::path::PathBuf::from("/Applications"),
            home.join("Applications"),
        ];
        let (mailbox, rx) =
            ui_mailbox::UiMailbox::channel(std::sync::Arc::clone(&self.ui_wake), "stray_scan");
        let request = StrayScanRequest {
            channel,
            home,
            receipt: receipt.cloned(),
            dirs,
        };
        match (self.stray_scan_launcher)(request, mailbox) {
            Ok(()) => self.stray_rx = Some(rx),
            Err(error) => log::error!("launch identity: could not start the stray scan: {error}"),
        }
    }

    /// Apply the finished stray scan: the same notice the launch used to
    /// queue inline, arriving after first paint.
    pub(crate) fn drain_stray_scan(&mut self) {
        let Some(rx) = &self.stray_rx else {
            return;
        };
        let scan = match rx.try_recv() {
            Ok(scan) => scan,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                log::warn!("launch identity: stray scan thread ended without a result");
                self.stray_rx = None;
                return;
            }
        };
        self.stray_rx = None;
        let StrayScan {
            channel,
            found,
            elapsed_ms,
        } = scan;
        if found.is_empty() {
            log::info!("launch identity: no stray {channel} bundles (scan {elapsed_ms}ms)");
            return;
        }
        log::warn!(
            "launch identity: {} stray {channel} bundles in {elapsed_ms}ms: {found:?}",
            found.len()
        );
        let list = found
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        self.queue_launch_notice(
            "Old Plexi copies found",
            format!("These copies are not the managed installation and may launch an old build:\n{list}"),
        );
    }

    fn queue_launch_notice(&mut self, title: &str, body: String) {
        self.enqueue_notification(
            crate::app::notifications::NotifySource::HostInternal,
            crate::app::notifications::PendingNotification {
                notify_id: crate::app::notifications::new_notify_id("launch-identity"),
                title: title.to_string(),
                body,
                // Build identity is a property of the host, not of one context.
                scope: plexi_protocol::NotifyScope::Global,
                ..Default::default()
            },
        );
    }
}

/// Agent definitions in the global and active workspace tiers that do not load
/// (stint 2153), each with its path, the reason and the fix. Never rewritten.
fn agent_load_failures_notice() -> Option<String> {
    let workspace = crate::config::active_workspace_root();
    let registry = crate::agent::AgentRegistry::load_with_optional_workspace(
        &crate::config::config_dir(),
        workspace.as_deref(),
    );
    let failures = registry.load_failures();
    log::info!(
        "launch notice: agent definitions not loaded={}",
        failures.len()
    );
    (!failures.is_empty()).then(|| {
        failures
            .iter()
            // The agent name and reason lead: the queue row shows only the first line.
            .map(|failure| {
                let name = failure.path.file_name().unwrap_or_default();
                let text = failure.issue.describe();
                let (reason, fix) = text.split_once('\n').unwrap_or((&text, ""));
                format!(
                    "{}: {reason}\n{}\n{fix}",
                    name.to_string_lossy(),
                    failure.path.display()
                )
                .trim_end()
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    })
}

#[cfg(test)]
pub(crate) mod test_launcher {
    //! Headless launcher: runs no scan, records the mailbox on this thread so
    //! a test can deliver a result through the real drain path.
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static LAUNCHED: RefCell<Vec<ui_mailbox::UiMailbox<StrayScan>>> =
            const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn record(
        _request: StrayScanRequest,
        mailbox: ui_mailbox::UiMailbox<StrayScan>,
    ) -> std::io::Result<()> {
        LAUNCHED.with(|launched| launched.borrow_mut().push(mailbox));
        Ok(())
    }

    pub(crate) fn take() -> Vec<ui_mailbox::UiMailbox<StrayScan>> {
        LAUNCHED.with(|launched| std::mem::take(&mut *launched.borrow_mut()))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    fn titles(h: &crate::testing::HostHarness) -> Vec<String> {
        h.app
            .pending_notifications
            .iter()
            .map(|n| n.title.clone())
            .collect()
    }

    #[test]
    fn stray_scan_launch_does_not_scan_or_notify_on_the_calling_thread() {
        let mut h = crate::testing::HostHarness::new();
        test_launcher::take();
        h.app.surface_stray_bundles(None);
        assert_eq!(
            test_launcher::take().len(),
            1,
            "scan handed to the launcher"
        );
        assert!(h.app.stray_rx.is_some());
        assert!(!titles(&h).iter().any(|t| t == "Old Plexi copies found"));
    }

    #[test]
    fn stray_scan_result_queues_the_notice_with_paths() {
        let mut h = crate::testing::HostHarness::new();
        h.app.notifications_enabled = true;
        test_launcher::take();
        h.app.surface_stray_bundles(None);
        let mailbox = test_launcher::take().remove(0);
        mailbox
            .send(StrayScan {
                channel: "alpha".into(),
                found: vec!["/Applications/Plexi Old.app".into()],
                elapsed_ms: 12,
            })
            .unwrap();
        h.app.drain_stray_scan();
        let notice = h
            .app
            .pending_notifications
            .iter()
            .find(|n| n.title == "Old Plexi copies found")
            .expect("a stray result queues the notice");
        assert!(notice.body.contains("/Applications/Plexi Old.app"));
        assert!(h.app.stray_rx.is_none());
    }

    #[test]
    fn stray_scan_empty_result_queues_nothing() {
        let mut h = crate::testing::HostHarness::new();
        test_launcher::take();
        h.app.surface_stray_bundles(None);
        let mailbox = test_launcher::take().remove(0);
        mailbox
            .send(StrayScan {
                channel: "alpha".into(),
                found: Vec::new(),
                elapsed_ms: 3,
            })
            .unwrap();
        h.app.drain_stray_scan();
        assert!(!titles(&h).iter().any(|t| t == "Old Plexi copies found"));
        assert!(h.app.stray_rx.is_none());
    }

    #[test]
    fn stray_scan_launch_failure_is_logged_not_fatal() {
        fn failing(
            _: StrayScanRequest,
            _: ui_mailbox::UiMailbox<StrayScan>,
        ) -> std::io::Result<()> {
            Err(std::io::Error::other("no threads"))
        }
        let mut h = crate::testing::HostHarness::new();
        h.app.stray_scan_launcher = failing;
        h.app.surface_stray_bundles(None);
        assert!(h.app.stray_rx.is_none());
    }
}
