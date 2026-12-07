//! The key store is the commit point for permission authority. The profile
//! files and their sidecars are only candidates for the seals it names.

use super::{
    audit_lock_for, canonical_profile_dir, existing_mac_key, file_mac, key_bytes, profile_dir_hash,
    read_sealed_with_dir, verified_tip, verify_audit_unlocked, HostProcess, SealStatus,
};
use crate::broker::host_key;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const RECORD_DOMAIN: &str = "permission-authority-record";
pub(in crate::broker) const RESTART_TO_RECONCILE: &str =
    "permission seal save needs a host restart to reconcile";

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Grants,
    Permissions,
}

impl Kind {
    pub(super) fn from_path(path: &Path) -> Option<Self> {
        match path.file_name()?.to_str()? {
            "grants.toml" => Some(Self::Grants),
            "permissions.toml" => Some(Self::Permissions),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Grants => "grants.toml",
            Self::Permissions => "permissions.toml",
        }
    }

    fn sidecar(self, dir: &Path) -> PathBuf {
        dir.join(format!(".{}.pending-seal", self.name()))
    }

    fn seal(self, record: &Record) -> &Option<String> {
        match self {
            Self::Grants => &record.grants,
            Self::Permissions => &record.permissions,
        }
    }

    fn set_seal(self, record: &mut Record, mac: String) {
        match self {
            Self::Grants => record.grants = Some(mac),
            Self::Permissions => record.permissions = Some(mac),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Record {
    seq: u64,
    grants: Option<String>,
    permissions: Option<String>,
    audit_tip: Option<String>,
    minimum_host_version: Option<String>,
}

#[derive(Clone, Copy, Debug)]
enum Slot {
    A,
    B,
}

impl Slot {
    fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    fn account(self, dir: &Path) -> String {
        let letter = match self {
            Self::A => "a",
            Self::B => "b",
        };
        format!(
            "plexi:host:permission-authority:{}:{letter}",
            profile_dir_hash(dir)
        )
    }
}

#[derive(Default)]
struct Session {
    slot: Option<Slot>,
    record: Record,
    spare_occupied: bool,
    // A late keychain operation can still touch its slot. Keep it and the
    // sidecar reserved until the next host process can recover the commit.
    restart_required: bool,
}

type ProfileSession = Arc<Mutex<Option<Result<Session, String>>>>;

fn session_for(dir: &Path) -> ProfileSession {
    static SESSIONS: OnceLock<Mutex<HashMap<PathBuf, ProfileSession>>> = OnceLock::new();
    SESSIONS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(canonical_profile_dir(dir))
        .or_default()
        .clone()
}

pub(super) fn forget(dir: &Path) {
    *session_for(dir)
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
}

pub(super) fn retry_read(dir: &Path) -> Result<(), String> {
    let entry = session_for(dir);
    let mut state = entry.lock().unwrap_or_else(|error| error.into_inner());
    match state.as_ref() {
        Some(Ok(session)) if session.restart_required => Err(RESTART_TO_RECONCILE.into()),
        Some(Err(_)) => {
            *state = None;
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(super) fn accounts(dir: &Path) -> [String; 2] {
    [Slot::A.account(dir), Slot::B.account(dir)]
}

fn decode(key: &[u8], value: &str) -> Option<Record> {
    let (mac, body) = value.split_once('\n')?;
    let got = super::decode_hex(mac).ok()?;
    let expected = super::domain_mac(key, RECORD_DOMAIN, body.as_bytes());
    if !super::ct_eq(&got, &expected) {
        return None;
    }
    serde_json::from_str::<Record>(body)
        .ok()
        .filter(|record| record.seq > 0)
}

fn load(host: &HostProcess, dir: &Path) -> Result<Session, String> {
    let key = existing_mac_key(host, dir)?;
    let a = host_key::get(host, &Slot::A.account(dir))?;
    let b = host_key::get(host, &Slot::B.account(dir))?;
    let authenticated = |slot: Slot, value: Option<&str>| {
        let value = value?;
        let record = key.as_ref().and_then(|key| decode(key, value));
        if record.is_none() {
            log::info!(
                "permission_seal: ignored unauthenticated slot {slot:?} for {}",
                dir.display()
            );
        }
        record
    };
    let left = authenticated(Slot::A, a.as_deref().map(String::as_str));
    let right = authenticated(Slot::B, b.as_deref().map(String::as_str));
    let mut session = match (left, right) {
        (Some(left), Some(right)) if left.seq == right.seq => {
            return Err("permission authority slots have the same sequence".into());
        }
        (Some(left), Some(right)) if right.seq > left.seq => Session {
            slot: Some(Slot::B),
            record: right,
            spare_occupied: true,
            ..Session::default()
        },
        (Some(left), _) => Session {
            slot: Some(Slot::A),
            record: left,
            spare_occupied: b.is_some(),
            ..Session::default()
        },
        (None, Some(right)) => Session {
            slot: Some(Slot::B),
            record: right,
            spare_occupied: a.is_some(),
            ..Session::default()
        },
        (None, None) => {
            // An unauthenticated slot carries no authority. Free the first
            // slot for a fresh commit and retain knowledge of the second.
            if a.is_some() {
                host_key::delete(&Slot::A.account(dir))?;
            }
            Session {
                spare_occupied: b.is_some(),
                ..Session::default()
            }
        }
    };
    // Evaluate both kinds even if one cannot be recovered. A lower record
    // never supplies a seal, even when the current record names a missing file.
    let grants = recover(host, dir, Kind::Grants, &session.record);
    let permissions = recover(host, dir, Kind::Permissions, &session.record);
    if grants && permissions && session.slot.is_some() {
        session.clean_spare(dir);
    }
    Ok(session)
}

impl Session {
    fn clean_spare(&mut self, dir: &Path) {
        if !self.spare_occupied {
            return;
        }
        let spare = self.slot.map_or(Slot::B, Slot::other);
        match host_key::delete(&spare.account(dir)) {
            Ok(()) => self.spare_occupied = false,
            Err(error) => {
                log::info!(
                    "permission_seal: could not remove old slot for {} ({error})",
                    dir.display()
                );
                self.restart_required = host_key::outcome_unknown(&error);
            }
        }
    }

    fn commit(
        &mut self,
        host: &HostProcess,
        dir: &Path,
        record: Record,
        key: &[u8],
    ) -> Result<(), String> {
        if self.restart_required {
            return Err(RESTART_TO_RECONCILE.into());
        }
        self.clean_spare(dir);
        if self.spare_occupied {
            return Err("permission seal could not clear the spare key-store slot".into());
        }
        let slot = self.slot.map_or(Slot::A, Slot::other);
        let body = serde_json::to_string(&record).map_err(|error| error.to_string())?;
        let mac = file_mac(key, RECORD_DOMAIN, body.as_bytes());
        if let Err(error) = host_key::add_new(host, &slot.account(dir), &format!("{mac}\n{body}")) {
            if host_key::outcome_unknown(&error) {
                self.restart_required = true;
                return Err(format!("{RESTART_TO_RECONCILE}: {error}"));
            }
            return Err(error);
        }
        self.spare_occupied = self.slot.is_some();
        self.slot = Some(slot);
        self.record = record;
        Ok(())
    }
}

fn remove_sidecar(sidecar: &Path) {
    if let Err(error) = fs::remove_file(sidecar) {
        if error.kind() != std::io::ErrorKind::NotFound {
            log::info!(
                "permission_seal: could not remove {} ({error})",
                sidecar.display()
            );
        }
    }
}

fn matches(host: &HostProcess, dir: &Path, path: &Path, kind: Kind, mac: &str) -> bool {
    matches!(
        read_sealed_with_dir(host, path, dir, kind.name()),
        SealStatus::Trusted { mac: found, .. } if found == mac
    )
}

fn recover(host: &HostProcess, dir: &Path, kind: Kind, record: &Record) -> bool {
    let sidecar = kind.sidecar(dir);
    let Some(mac) = kind.seal(record).as_deref() else {
        remove_sidecar(&sidecar);
        return true;
    };
    let path = dir.join(kind.name());
    if matches(host, dir, &path, kind, mac) {
        remove_sidecar(&sidecar);
        return true;
    }
    if !matches(host, dir, &sidecar, kind, mac) {
        remove_sidecar(&sidecar);
        return false;
    }
    match publish(dir, &sidecar, &path) {
        Ok(()) => {
            log::info!(
                "permission_seal: recovered generation {} for {}",
                record.seq,
                path.display()
            );
            true
        }
        Err(error) => {
            log::info!(
                "permission_seal: could not recover {} ({error})",
                path.display()
            );
            false
        }
    }
}

fn with_session<T>(
    host: &HostProcess,
    dir: &Path,
    operation: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let entry = session_for(dir);
    #[cfg(test)]
    let _host_key = {
        let initialized = entry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some();
        (!initialized).then(host_key::TestBackendGuard::acquire_if_needed)
    };
    let mut cached = entry.lock().unwrap_or_else(|error| error.into_inner());
    match cached.get_or_insert_with(|| load(host, dir)) {
        Ok(session) => operation(session),
        Err(error) => Err(error.clone()),
    }
}

pub(super) fn audit_tip(host: &HostProcess, dir: &Path) -> Result<Option<String>, String> {
    with_session(host, dir, |session| Ok(session.record.audit_tip.clone()))
}

pub(super) fn read(host: &HostProcess, dir: &Path, path: &Path, kind: Kind) -> Option<SealStatus> {
    match with_session(host, dir, |session| {
        if session.restart_required {
            // A late commit may have superseded this record. Leave the file
            // and sidecar in place for startup to reconcile.
            log::info!(
                "permission_seal: withheld {} ({RESTART_TO_RECONCILE})",
                path.display()
            );
            return Ok(None);
        }
        let expected = kind.seal(&session.record).as_deref();
        Ok(Some(
            match read_sealed_with_dir(host, path, dir, kind.name()) {
                SealStatus::Trusted { .. } if expected.is_none() => {
                    SealStatus::Rejected("no current seal in the host key store".into())
                }
                SealStatus::Trusted { ref mac, .. } if Some(mac.as_str()) != expected => {
                    SealStatus::Rejected("valid seal, not the current copy".into())
                }
                SealStatus::Absent if expected.is_some() => {
                    SealStatus::Rejected("current sealed file is missing".into())
                }
                status => status,
            },
        ))
    }) {
        Ok(status) => status,
        Err(error) if host_key::is_key_unreadable(&error) => Some(SealStatus::KeyUnreadable(error)),
        Err(error) => Some({
            // A missing file still grants nothing if the key store is offline.
            if !path.exists() {
                SealStatus::Absent
            } else {
                SealStatus::Rejected(error)
            }
        }),
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn sync_directory(dir: &Path) -> Result<(), String> {
    #[cfg(test)]
    if FAIL_DIRECTORY_SYNC.get() {
        return Err("injected directory sync failure".into());
    }
    fs::File::open(dir)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("sync permission seal directory {}: {error}", dir.display()))
}

fn publish(dir: &Path, sidecar: &Path, path: &Path) -> Result<(), String> {
    fs::rename(sidecar, path).map_err(|error| {
        format!(
            "rename {} to {}: {error}",
            sidecar.display(),
            path.display()
        )
    })?;
    sync_directory(dir)
}

pub(super) fn write(
    host: &HostProcess,
    dir: &Path,
    kind: Kind,
    body: &[u8],
    retire_permissions: bool,
) -> Result<(), String> {
    let path = dir.join(kind.name());
    let audit = dir.join("permission-audit.jsonl");
    let audit_lock = audit_lock_for(&audit);
    let _audit = audit_lock.lock().unwrap_or_else(|error| error.into_inner());
    with_session(host, dir, |session| {
        if session.restart_required {
            return Err(RESTART_TO_RECONCILE.into());
        }
        if path.is_dir() {
            return Err(format!("rename: {} is a directory", path.display()));
        }
        let key = key_bytes(host, dir)?;
        let (bytes, mac) = super::sealed_bytes(&key, kind.name(), body);
        if kind.seal(&session.record).as_ref() == Some(&mac)
            && (!retire_permissions || session.record.permissions.is_none())
        {
            if !matches(host, dir, &path, kind, &mac) {
                crate::platform::fs::atomic_write_with_mode(&path, &bytes, 0o600)?;
            }
            // Matching bytes may be a repair whose rename succeeded but
            // whose directory sync failed.
            return sync_directory(dir);
        }

        let mut next = session.record.clone();
        next.seq = next
            .seq
            .checked_add(1)
            .ok_or("permission seal sequence exhausted")?;
        kind.set_seal(&mut next, mac);
        if retire_permissions {
            next.permissions = None;
        }
        // The log can move forward beyond the last decision. Only advance
        // the anchor along a verified chain, never from a rolled-back tip.
        if let Ok(body) = verify_audit_unlocked(host, &audit, next.audit_tip.as_deref()) {
            if let Some(tip) = verified_tip(&body) {
                next.audit_tip = Some(tip);
            }
        }
        let sidecar = kind.sidecar(dir);
        crate::platform::fs::atomic_write_with_mode(&sidecar, &bytes, 0o600)?;
        // The key-store commit can survive power loss, so its recovery
        // sidecar must be durable before committing the new seal.
        sync_directory(dir)?;
        if let Err(error) = session.commit(host, dir, next, &key) {
            if !session.restart_required {
                remove_sidecar(&sidecar);
            }
            log::info!(
                "permission_seal: commit for {} failed ({error})",
                path.display()
            );
            return Err(error);
        }
        if let Err(error) = publish(dir, &sidecar, &path) {
            session.restart_required = true;
            log::info!(
                "permission_seal: committed generation {} awaits publish ({error})",
                session.record.seq
            );
            return Err(format!("{RESTART_TO_RECONCILE}: {error}"));
        }
        session.clean_spare(dir);
        log::info!(
            "permission_seal: published generation {} for {}",
            session.record.seq,
            path.display()
        );
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::custody::TEST_HOST;
    use crate::broker::gate::PermissionMonitor;
    use crate::broker::host_key::{BlockingKeychain, ExclusiveHostKey};

    #[test]
    fn slice5_identical_repair_retries_failed_directory_sync() {
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let path = dir.join("grants.toml");
        let save = || super::super::write_sealed(TEST_HOST, &path, b"records = []\n");
        save().unwrap();
        let sealed = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();

        FAIL_DIRECTORY_SYNC.set(true);
        let first = save();
        let retry = save();
        FAIL_DIRECTORY_SYNC.set(false);
        assert_eq!(first, Err("injected directory sync failure".into()));
        assert_eq!(
            retry, first,
            "identical bytes still need the directory sync"
        );
        save().unwrap();
        assert_eq!(fs::read(&path).unwrap(), sealed);
    }

    #[test]
    fn slice5_wasm_reload_withholds_permissions_during_uncertain_commit() {
        use crate::app::permissions::{PermissionState, PermissionStore};

        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let path = dir.join("permissions.toml");
        let lookup = |store: &PermissionStore| store.get_wasm("test", dir, "fs.write");
        let mut store = PermissionStore::load_or_default(dir).unwrap();
        store.set_wasm("test", dir, "fs.write", PermissionState::Green);
        store.save();
        assert_eq!(
            lookup(&PermissionStore::load_or_default(dir).unwrap()),
            Some(PermissionState::Green)
        );
        let before = fs::read(&path).unwrap();

        let blocked = BlockingKeychain::add();
        let error = super::super::write_sealed(TEST_HOST, &path, b"[wasm_entries]\n").unwrap_err();
        assert!(error.contains(RESTART_TO_RECONCILE), "{error}");
        drop(blocked);

        let reloaded = PermissionStore::load_or_default(dir).unwrap();
        assert_eq!(lookup(&reloaded), None, "the previous Allow must not load");
        assert!(reloaded.integrity_fault().is_none());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(Kind::Permissions.sidecar(dir).is_file());
        forget(dir);
        assert_eq!(
            lookup(&PermissionStore::load_or_default(dir).unwrap()),
            None
        );
        assert!(!Kind::Permissions.sidecar(dir).exists());
    }

    #[test]
    fn slice5_committed_revoke_anchors_its_audit_row() {
        let profile = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let audit = dir.join("permission-audit.jsonl");
        let monitor = PermissionMonitor::open_profile(dir).unwrap();
        let root = folder.path().canonicalize().unwrap();
        monitor.allow_secret_folder_for_test(&root, "workspace");
        let id = monitor.grant_store().records()[0].grant_id.clone();
        assert!(monitor.revoke_grant_id(&id).unwrap());

        let verified = super::super::verified_audit(TEST_HOST, &audit).unwrap();
        assert!(verified.contains("revoked"));
        assert_eq!(audit_tip(TEST_HOST, dir).unwrap(), verified_tip(&verified));
    }

    #[test]
    fn persistence_higher_slot_refuses_older_file_when_sidecar_is_missing() {
        let _keychain = ExclusiveHostKey::acquire();
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let grants = dir.join("grants.toml");
        super::super::write_sealed(TEST_HOST, &grants, b"records = []\n").unwrap();
        let older = fs::read(&grants).unwrap();
        let blocked = BlockingKeychain::add();
        let next = b"# new generation\nrecords = []\n";
        let error = super::super::write_sealed(TEST_HOST, &grants, next).unwrap_err();
        assert!(error.contains(RESTART_TO_RECONCILE), "{error}");
        drop(blocked);
        for account in accounts(dir) {
            assert!(host_key::get(TEST_HOST, &account).unwrap().is_some());
        }
        fs::remove_file(Kind::Grants.sidecar(dir)).unwrap();
        assert_eq!(fs::read(&grants).unwrap(), older);
        let reopened = PermissionMonitor::open_profile(dir).unwrap();
        assert!(reopened.store().integrity_faults().iter().any(|fault| {
            fault.file == "grants.toml" && fault.reason == "valid seal, not the current copy"
        }));
        assert!(!grants.exists());
    }

    #[test]
    fn audit_anchor_survives_rollback_of_log_and_seal_state() {
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let path = dir.join("permission-audit.jsonl");
        let state = super::super::seal_state_path(dir);
        let append = |fact| super::super::append_audit(TEST_HOST, &path, &fact).unwrap();
        append(serde_json::json!({"kind": "before"}));
        let older_body = fs::read(&path).unwrap();
        let older_state = fs::read(&state).unwrap();
        append(serde_json::json!({"kind": "decision"}));
        super::super::write_sealed(TEST_HOST, &dir.join("grants.toml"), b"records = []\n").unwrap();

        let current_body = fs::read(&path).unwrap();
        let current_state = fs::read(&state).unwrap();
        append(serde_json::json!({"kind": "use"}));
        fs::write(&path, current_body).unwrap();
        fs::write(&state, current_state).unwrap();
        super::super::verify_audit(TEST_HOST, &path).unwrap();

        fs::write(&path, older_body).unwrap();
        fs::write(&state, older_state).unwrap();
        let reason = super::super::verify_audit(TEST_HOST, &path).unwrap_err();
        assert!(reason.contains("committed tip"), "{reason}");
        super::super::reject_untrusted_audit(TEST_HOST, &path, &reason);
        append(serde_json::json!({"kind": "after quarantine"}));
        super::super::verify_audit(TEST_HOST, &path).unwrap();
    }

    #[test]
    fn persistence_deleted_record_does_not_adopt_a_valid_sealed_file() {
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let path = dir.join("grants.toml");
        super::super::write_sealed(TEST_HOST, &path, b"records = []\n").unwrap();
        for account in accounts(dir) {
            host_key::delete(&account).unwrap();
        }
        let reopened = PermissionMonitor::open_profile(dir).unwrap();
        assert!(reopened.store().integrity_faults().iter().any(|fault| {
            fault.file == "grants.toml" && fault.reason == "no current seal in the host key store"
        }));
        assert!(!path.exists());
    }
}
