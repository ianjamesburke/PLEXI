//! Host-sealed policy (stint 1288): which experiments are on, and which
//! secrets each approved workspace folder injects into terminals.
//!
//! The policy lives in `host-policy.toml`, a third authority kind of the
//! permission record (`seal_record.rs`), so it shares the profile key, the
//! two-slot generation and the rollback check. Only the host writes it. A
//! line in `config.toml` or `secrets.toml`, or a socket caller, cannot widen
//! it: a socket request files a Needs-you item that a click in the Plexi
//! window approves. Narrowing applies at once.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

use serde::{Deserialize, Serialize};

use super::custody::HostProcess;
use super::seal::IntegrityFault;
use crate::release::ReleaseFeature;

pub(crate) const FILE: &str = "host-policy.toml";
const LABEL: &str = "host_policy";
/// Run tag of a filed widening: this prefix, then the [`PolicyAsk`] as JSON.
const ASK_TAG: &str = "policy:enable:";

/// One secret an approved workspace folder puts into the terminals it opens.
/// The key is the folder binding (`broker::secret_folder`): the folder's real
/// path and the workspace id it was approved for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Injection {
    pub(crate) workspace_id: String,
    pub(crate) folder: PathBuf,
    pub(crate) name: String,
    /// The `secrets.toml` route the person approved. Another route is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) route: Option<String>,
    /// Whether a global value may stand in for a missing workspace one.
    pub(crate) fallback: bool,
}

impl Injection {
    fn same_slot(&self, workspace_id: &str, folder: &Path, name: &str) -> bool {
        self.workspace_id == workspace_id && self.folder == folder && self.name == name
    }

    fn describe(&self) -> String {
        let mut text = format!("{} in {}", self.name, self.folder.display());
        if let Some(route) = &self.route {
            text.push_str(&format!(" (stored as {route})"));
        }
        if self.fallback {
            text.push_str(" (global value if none saved)");
        }
        text
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostPolicy {
    #[serde(default)]
    experiments: BTreeSet<String>,
    #[serde(default)]
    inject: BTreeSet<Injection>,
}

/// The verified policy of one profile.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sealed {
    pub(crate) experiments: BTreeSet<ReleaseFeature>,
    inject: BTreeSet<Injection>,
}

impl Sealed {
    pub(crate) fn injection(
        &self,
        workspace_id: &str,
        folder: &Path,
        name: &str,
    ) -> Option<&Injection> {
        self.inject
            .iter()
            .find(|row| row.same_slot(workspace_id, folder, name))
    }

    /// Seal `row`, replacing what its folder, id and name held.
    pub(crate) fn allow_injection(&mut self, row: Injection) {
        self.drop_injection(&row.workspace_id, &row.folder, &row.name);
        self.inject.insert(row);
    }

    pub(crate) fn drop_injection(&mut self, workspace_id: &str, folder: &Path, name: &str) {
        self.inject
            .retain(|row| !row.same_slot(workspace_id, folder, name));
    }
}

/// A widening waiting for a desktop approval: experiments to turn on and
/// injections to seal. It travels in the Needs-you item's run tag.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PolicyAsk {
    pub(crate) experiments: BTreeSet<ReleaseFeature>,
    pub(crate) inject: BTreeSet<Injection>,
}

/// [`PolicyAsk`] as the run tag carries it: experiments by key.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AskTag {
    #[serde(default)]
    experiments: BTreeSet<String>,
    #[serde(default)]
    inject: BTreeSet<Injection>,
}

impl PolicyAsk {
    pub(crate) fn is_empty(&self) -> bool {
        self.experiments.is_empty() && self.inject.is_empty()
    }

    pub(crate) fn covers(&self, other: &Self) -> bool {
        self.experiments.is_superset(&other.experiments) && self.inject.is_superset(&other.inject)
    }

    pub(crate) fn tag(&self) -> String {
        let wire = AskTag {
            experiments: self
                .experiments
                .iter()
                .map(|f| f.key().to_string())
                .collect(),
            inject: self.inject.clone(),
        };
        // Strings, sets and UTF-8 paths serialize without error.
        format!(
            "{ASK_TAG}{}",
            serde_json::to_string(&wire).unwrap_or_default()
        )
    }

    /// The ask a run tag names. An unknown experiment rejects the whole tag.
    pub(crate) fn parse_tag(tag: &str) -> Option<Self> {
        let wire: AskTag = serde_json::from_str(tag.strip_prefix(ASK_TAG)?).ok()?;
        Some(Self {
            experiments: wire
                .experiments
                .iter()
                .map(|key| ReleaseFeature::from_key(key))
                .collect::<Option<_>>()?,
            inject: wire.inject,
        })
    }

    pub(crate) fn apply_to(self, sealed: &mut Sealed) {
        sealed.experiments.extend(self.experiments);
        for row in self.inject {
            sealed.allow_injection(row);
        }
    }

    /// What approving turns on, for the Needs-you summary.
    pub(crate) fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.experiments.is_empty() {
            let keys: Vec<&str> = self.experiments.iter().map(|f| f.key()).collect();
            parts.push(format!("experiments {}", keys.join(", ")));
        }
        if !self.inject.is_empty() {
            let rows: Vec<String> = self.inject.iter().map(Injection::describe).collect();
            parts.push(format!("terminal secrets {}", rows.join("; ")));
        }
        parts.join(" and ")
    }
}

fn live() -> &'static RwLock<HashMap<PathBuf, Sealed>> {
    static LIVE: OnceLock<RwLock<HashMap<PathBuf, Sealed>>> = OnceLock::new();
    LIVE.get_or_init(Default::default)
}

/// Serializes read-modify-write of the sealed file.
fn write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(Default::default)
}

fn publish(dir: &Path, sealed: Sealed) {
    live()
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .insert(dir.to_path_buf(), sealed);
}

/// The sealed policy loaded for `dir`. A profile whose policy was never
/// loaded in this process has every experiment off and injects nothing.
pub(crate) fn sealed(dir: &Path) -> Sealed {
    live()
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .get(dir)
        .cloned()
        .unwrap_or_default()
}

/// True when the sealed policy loaded for `dir` turns `feature` on.
pub(crate) fn enabled(dir: &Path, feature: ReleaseFeature) -> bool {
    live()
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .get(dir)
        .is_some_and(|sealed| sealed.experiments.contains(&feature))
}

/// Load and verify the sealed policy for `dir`. A rejected file is
/// quarantined and returned as a fault; the policy is then empty.
pub(crate) fn load(host: &HostProcess, dir: &Path) -> Option<IntegrityFault> {
    let loaded = super::seal::load_toml::<HostPolicy>(host, &dir.join(FILE));
    let mut sealed = Sealed {
        inject: loaded.data.inject,
        ..Sealed::default()
    };
    for key in &loaded.data.experiments {
        match ReleaseFeature::from_key(key) {
            Some(feature) => {
                sealed.experiments.insert(feature);
            }
            None => log::info!("host_policy: ignored unknown experiment {key:?} in {FILE}"),
        }
    }
    log::info!(
        "host_policy: loaded {} trusted={} experiments={:?} injections={}",
        dir.display(),
        loaded.trusted,
        sealed
            .experiments
            .iter()
            .map(|f| f.key())
            .collect::<Vec<_>>(),
        sealed.inject.len()
    );
    publish(dir, sealed);
    loaded.fault
}

/// Seal `dir`'s policy with `change` applied. Callers decide whether the
/// change may apply now (narrowing, or a desktop click) or only after a
/// desktop approval (widening from anywhere else).
pub(crate) fn apply(
    host: &HostProcess,
    dir: &Path,
    change: impl FnOnce(&mut Sealed),
) -> Result<(), String> {
    let _guard = write_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut next = sealed(dir);
    change(&mut next);
    let policy = HostPolicy {
        experiments: next
            .experiments
            .iter()
            .map(|f| f.key().to_string())
            .collect(),
        inject: next.inject.clone(),
    };
    super::seal::write_toml(host, &dir.join(FILE), LABEL, &policy)?;
    log::info!(
        "host_policy: sealed experiments={:?} injections={} for {}",
        policy.experiments,
        policy.inject.len(),
        dir.display()
    );
    publish(dir, next);
    Ok(())
}

/// Seal `features` on for a test profile, as an approved request would.
#[cfg(test)]
pub(crate) fn enable_for_test(dir: &Path, features: &[ReleaseFeature]) {
    apply(super::custody::TEST_HOST, dir, |sealed| {
        sealed.experiments.extend(features.iter().copied())
    })
    .unwrap();
}

/// Seal every experiment off for a test profile.
#[cfg(test)]
pub(crate) fn disable_for_test(dir: &Path) {
    apply(super::custody::TEST_HOST, dir, |sealed| {
        sealed.experiments.clear()
    })
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::custody::TEST_HOST;
    use crate::broker::gate::{
        NeedsYouKind, NeedsYouResolveError, PermissionMonitor, PolicyRequest, ResolveSurface,
    };
    use crate::broker::host_key::ExclusiveHostKey;
    use crate::broker::principal::RecordOwner;

    fn open_policy_items(monitor: &PermissionMonitor) -> Vec<crate::broker::gate::NeedsYouRecord> {
        monitor
            .host_records()
            .open()
            .into_iter()
            .filter(|row| row.kind == NeedsYouKind::PolicyChange)
            .collect()
    }

    /// A hand-written experiment line is ignored and filed as one request.
    #[test]
    fn config_line_does_not_enable_an_experiment() {
        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let _profile = crate::config::set_test_profile_dir(dir.to_path_buf());
        std::fs::write(
            dir.join("config.toml"),
            "[experiments]\nassistant = true\nledger = true\n",
        )
        .unwrap();
        let monitor = PermissionMonitor::open_profile(dir).unwrap();
        assert!(!crate::release::feature_enabled(ReleaseFeature::Assistant));
        let items = open_policy_items(&monitor);
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(
            items[0].summary.contains("assistant, ledger"),
            "{}",
            items[0].summary
        );

        monitor
            .resolve_needs_you_from(&items[0].id, true, ResolveSurface::Desktop)
            .unwrap();
        assert!(crate::release::feature_enabled(ReleaseFeature::Assistant));
        assert!(crate::release::feature_enabled(ReleaseFeature::Ledger));
        // Approved names are sealed, so the next start files nothing.
        let reopened = PermissionMonitor::open_profile(dir).unwrap();
        assert!(open_policy_items(&reopened).is_empty());
        assert!(enabled(dir, ReleaseFeature::Ledger));
    }

    /// Restarting with the same config line keeps one open item, never a pile.
    #[test]
    fn config_item_is_filed_once_across_restarts() {
        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let _profile = crate::config::set_test_profile_dir(dir.to_path_buf());
        std::fs::write(dir.join("config.toml"), "[experiments]\nledger = true\n").unwrap();
        let first = PermissionMonitor::open_profile(dir).unwrap();
        // A socket request for the same name is already covered too.
        let PolicyRequest::NeedsYou(again) = first.request_experiment(
            ReleaseFeature::Ledger,
            true,
            RecordOwner::Host("pane-3".into()),
        ) else {
            panic!("enable must file or reuse a request");
        };
        assert_eq!(open_policy_items(&first).len(), 1);
        assert_eq!(open_policy_items(&first)[0].id, again);
        drop(first);
        for _ in 0..2 {
            let reopened = PermissionMonitor::open_profile(dir).unwrap();
            let items = open_policy_items(&reopened);
            assert_eq!(items.len(), 1, "{items:?}");
        }
    }

    /// A request filed before a disable cannot turn the feature back on.
    #[test]
    fn stale_request_cannot_undo_a_later_disable() {
        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let monitor = PermissionMonitor::open_profile(dir).unwrap();
        let PolicyRequest::NeedsYou(id) = monitor.request_experiment(
            ReleaseFeature::Ledger,
            true,
            RecordOwner::Host("pane-1".into()),
        ) else {
            panic!("enable must file a request");
        };
        enable_for_test(dir, &[ReleaseFeature::Ledger]);
        assert_eq!(
            monitor.request_experiment(
                ReleaseFeature::Ledger,
                false,
                RecordOwner::Host("x".into())
            ),
            PolicyRequest::Applied
        );
        let _ = monitor.resolve_needs_you_from(&id, true, ResolveSurface::Desktop);
        assert!(!enabled(dir, ReleaseFeature::Ledger));
        assert!(open_policy_items(&monitor).is_empty());
    }

    /// A socket caller files a request; only a desktop approval seals it.
    #[test]
    fn socket_enable_needs_a_desktop_approval() {
        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let monitor = PermissionMonitor::open_profile(dir).unwrap();
        let actor = RecordOwner::Host("pane-7".into());
        let PolicyRequest::NeedsYou(id) =
            monitor.request_experiment(ReleaseFeature::Ledger, true, actor)
        else {
            panic!("enable must file a request");
        };
        assert!(!enabled(dir, ReleaseFeature::Ledger));
        assert_eq!(
            monitor.resolve_needs_you_from(&id, true, ResolveSurface::Socket),
            Err(NeedsYouResolveError::Refused)
        );
        assert!(!enabled(dir, ReleaseFeature::Ledger));
        monitor
            .resolve_needs_you_from(&id, true, ResolveSurface::Desktop)
            .unwrap();
        assert!(enabled(dir, ReleaseFeature::Ledger));

        // Off narrows and applies at once.
        assert_eq!(
            monitor.request_experiment(
                ReleaseFeature::Ledger,
                false,
                RecordOwner::Host("x".into())
            ),
            PolicyRequest::Applied
        );
        assert!(!enabled(dir, ReleaseFeature::Ledger));
    }

    /// Restoring an older sealed copy is rejected and filed as Integrity.
    #[test]
    fn older_sealed_policy_is_rejected() {
        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let path = dir.join(FILE);
        apply(TEST_HOST, dir, |sealed| {
            sealed.experiments.insert(ReleaseFeature::Ledger);
        })
        .unwrap();
        let older = std::fs::read(&path).unwrap();
        apply(TEST_HOST, dir, |sealed| sealed.experiments.clear()).unwrap();
        std::fs::write(&path, older).unwrap();

        let reopened = PermissionMonitor::open_profile(dir).unwrap();
        assert!(!enabled(dir, ReleaseFeature::Ledger));
        assert!(reopened
            .host_records()
            .open()
            .iter()
            .any(|row| row.kind == NeedsYouKind::Integrity && row.resource == FILE));
        assert!(!path.exists(), "the rejected copy is quarantined");
    }

    /// A hand-written unsealed policy file turns nothing on.
    #[test]
    fn unsigned_policy_file_is_quarantined() {
        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        PermissionMonitor::open_profile(dir).unwrap();
        std::fs::write(dir.join(FILE), "experiments = [\"ledger\"]\n").unwrap();
        PermissionMonitor::open_profile(dir).unwrap();
        assert!(!enabled(dir, ReleaseFeature::Ledger));
        assert!(!dir.join(FILE).exists());
    }

    fn injection(folder: &Path, name: &str) -> Injection {
        Injection {
            workspace_id: "ws-policy".into(),
            folder: folder.to_path_buf(),
            name: name.into(),
            route: None,
            fallback: false,
        }
    }

    /// A socket caller files a terminal secret; only a desktop approval seals
    /// it, and turning it off from anywhere applies at once.
    #[test]
    fn socket_injection_needs_a_desktop_approval() {
        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let monitor = PermissionMonitor::open_profile(dir).unwrap();
        let row = injection(Path::new("/w"), "TOKEN");
        let sealed_row = || {
            sealed(dir)
                .injection("ws-policy", Path::new("/w"), "TOKEN")
                .cloned()
        };
        let actor = RecordOwner::Host("pane-7".into());
        let PolicyRequest::NeedsYou(id) =
            monitor.request_injection(row.clone(), true, ResolveSurface::Socket, actor.clone())
        else {
            panic!("a socket toggle must file a request");
        };
        assert_eq!(sealed_row(), None);
        assert_eq!(
            monitor.request_injection(row.clone(), true, ResolveSurface::Socket, actor.clone()),
            PolicyRequest::NeedsYou(id.clone()),
            "a repeat reuses the open request"
        );
        assert_eq!(
            monitor.resolve_needs_you_from(&id, true, ResolveSurface::Socket),
            Err(NeedsYouResolveError::Refused)
        );
        assert_eq!(sealed_row(), None);
        monitor
            .resolve_needs_you_from(&id, true, ResolveSurface::Desktop)
            .unwrap();
        assert_eq!(sealed_row(), Some(row.clone()));

        assert_eq!(
            monitor.request_injection(row, false, ResolveSurface::Socket, actor),
            PolicyRequest::Applied
        );
        assert_eq!(sealed_row(), None);
        // Sealed on disk: a restart keeps it off.
        PermissionMonitor::open_profile(dir).unwrap();
        assert_eq!(sealed_row(), None);
    }

    /// Inject lines of an approved folder that the policy lacks join the one
    /// startup item with the config experiments; approving seals both.
    #[test]
    fn unsealed_inject_lines_join_the_startup_item() {
        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let _profile = crate::config::set_test_profile_dir(dir.to_path_buf());
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().canonicalize().unwrap();
        let channel = folder.join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&channel).unwrap();
        std::fs::write(channel.join("workspace.toml"), "id = \"ws-policy\"\n").unwrap();
        std::fs::write(
            channel.join("secrets.toml"),
            "fallback = true\n[terminal.env]\ninject = [\"BY_HAND\"]\n",
        )
        .unwrap();
        PermissionMonitor::open_profile(dir)
            .unwrap()
            .allow_secret_folder_for_test(&folder, "ws-policy");
        std::fs::write(dir.join("config.toml"), "[experiments]\nledger = true\n").unwrap();

        let monitor = PermissionMonitor::open_profile(dir).unwrap();
        let items = open_policy_items(&monitor);
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(items[0].summary.contains("ledger"), "{}", items[0].summary);
        assert!(items[0].summary.contains("BY_HAND"), "{}", items[0].summary);
        assert!(sealed(dir)
            .injection("ws-policy", &folder, "BY_HAND")
            .is_none());

        monitor
            .resolve_needs_you_from(&items[0].id, true, ResolveSurface::Desktop)
            .unwrap();
        let row = sealed(dir)
            .injection("ws-policy", &folder, "BY_HAND")
            .cloned();
        assert_eq!(row.map(|row| row.fallback), Some(true));
        assert!(enabled(dir, ReleaseFeature::Ledger));
        let reopened = PermissionMonitor::open_profile(dir).unwrap();
        assert!(open_policy_items(&reopened).is_empty());
    }
}
