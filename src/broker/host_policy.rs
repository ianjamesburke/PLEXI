//! Host-sealed policy (stint 1288): which experiments are on.
//!
//! The set lives in `host-policy.toml`, a third authority kind of the
//! permission record (`seal_record.rs`), so it shares the profile key, the
//! two-slot generation and the rollback check. Only the host writes it. A
//! line in `config.toml`, a workspace file or a socket caller cannot turn an
//! experiment on: a socket `enable` files a Needs-you item that a click in the
//! Plexi window approves. Turning one off narrows and applies at once.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

use serde::{Deserialize, Serialize};

use super::custody::HostProcess;
use super::seal::IntegrityFault;
use crate::release::ReleaseFeature;

pub(crate) const FILE: &str = "host-policy.toml";
const LABEL: &str = "host_policy";
/// Run tag of a filed enable: this prefix, then the comma-separated keys.
pub(crate) const ENABLE_TAG: &str = "policy:experiments:enable:";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostPolicy {
    #[serde(default)]
    experiments: BTreeSet<String>,
}

fn live() -> &'static RwLock<HashMap<PathBuf, BTreeSet<ReleaseFeature>>> {
    static LIVE: OnceLock<RwLock<HashMap<PathBuf, BTreeSet<ReleaseFeature>>>> = OnceLock::new();
    LIVE.get_or_init(Default::default)
}

/// Serializes read-modify-write of the sealed file.
fn write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(Default::default)
}

fn publish(dir: &Path, set: BTreeSet<ReleaseFeature>) {
    live()
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .insert(dir.to_path_buf(), set);
}

/// True when the sealed policy loaded for `dir` turns `feature` on. A profile
/// whose policy was never loaded in this process has every experiment off.
pub(crate) fn enabled(dir: &Path, feature: ReleaseFeature) -> bool {
    live()
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .get(dir)
        .is_some_and(|set| set.contains(&feature))
}

pub(crate) fn experiments(dir: &Path) -> BTreeSet<ReleaseFeature> {
    live()
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .get(dir)
        .cloned()
        .unwrap_or_default()
}

/// Load and verify the sealed set for `dir`. A rejected file is quarantined
/// and returned as a fault; the set is then empty.
pub(crate) fn load(host: &HostProcess, dir: &Path) -> Option<IntegrityFault> {
    let loaded = super::seal::load_toml::<HostPolicy>(host, &dir.join(FILE));
    let mut set = BTreeSet::new();
    for key in &loaded.data.experiments {
        match ReleaseFeature::from_key(key) {
            Some(feature) => {
                set.insert(feature);
            }
            None => log::info!("host_policy: ignored unknown experiment {key:?} in {FILE}"),
        }
    }
    log::info!(
        "host_policy: loaded {} trusted={} experiments={:?}",
        dir.display(),
        loaded.trusted,
        set.iter().map(|f| f.key()).collect::<Vec<_>>()
    );
    publish(dir, set);
    loaded.fault
}

/// Seal `dir`'s set with `change` applied. Callers decide whether the change
/// may apply now (narrowing) or only after a desktop approval (widening).
pub(crate) fn apply(
    host: &HostProcess,
    dir: &Path,
    change: impl FnOnce(&mut BTreeSet<ReleaseFeature>),
) -> Result<(), String> {
    let _guard = write_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut set = experiments(dir);
    change(&mut set);
    let policy = HostPolicy {
        experiments: set.iter().map(|f| f.key().to_string()).collect(),
    };
    super::seal::write_toml(host, &dir.join(FILE), LABEL, &policy)?;
    log::info!(
        "host_policy: sealed experiments={:?} for {}",
        policy.experiments,
        dir.display()
    );
    publish(dir, set);
    Ok(())
}

/// Seal `features` on for a test profile, as an approved request would.
#[cfg(test)]
pub(crate) fn enable_for_test(dir: &Path, features: &[ReleaseFeature]) {
    apply(super::custody::TEST_HOST, dir, |set| {
        set.extend(features.iter().copied())
    })
    .unwrap();
}

/// Seal every experiment off for a test profile.
#[cfg(test)]
pub(crate) fn disable_for_test(dir: &Path) {
    apply(super::custody::TEST_HOST, dir, BTreeSet::clear).unwrap();
}

/// Keys named by an enable run tag.
pub(crate) fn parse_enable_tag(tag: &str) -> Option<Vec<ReleaseFeature>> {
    let keys = tag.strip_prefix(ENABLE_TAG)?;
    keys.split(',').map(ReleaseFeature::from_key).collect()
}

pub(crate) fn enable_tag(features: &BTreeSet<ReleaseFeature>) -> String {
    let keys: Vec<&str> = features.iter().map(|f| f.key()).collect();
    format!("{ENABLE_TAG}{}", keys.join(","))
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
        apply(TEST_HOST, dir, |set| {
            set.insert(ReleaseFeature::Ledger);
        })
        .unwrap();
        let older = std::fs::read(&path).unwrap();
        apply(TEST_HOST, dir, |set| set.clear()).unwrap();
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
}
