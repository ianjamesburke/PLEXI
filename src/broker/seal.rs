//! Integrity for permission files.
//!
//! A profile key authenticates each file under its own domain. A two-slot
//! key-store record names the current grants and permissions seals and pins
//! the audit tip at authority commits. Disk-only seals carry no authority
//! across an upgrade. Unsigned and superseded decisions are quarantined.
//!
//! If an existing key is unreadable, recovery rotates it and resets the
//! decisions that cannot be verified.
//! If rotation requires keychain access, the host leaves the files in place,
//! withholds their grants, and files a Keychain Needs-you item.

use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use zeroize::Zeroizing;

use super::custody::HostProcess;

#[path = "seal_record.rs"]
mod record;
pub(super) use record::RESTART_TO_RECONCILE;

/// Line prefix on a sealed TOML file. The HMAC covers every byte before it.
const MAC_PREFIX: &str = "# plexi-mac:";
/// Create-only secret-store account. Never written into a pane environment.
pub(crate) const KEY_ACCOUNT: &str = "plexi:host:permission-mac";
const AUDIT_TIP_PREFIX: &str = "plexi:host:permission-audit-tip:";
const SEAL_MARKER_PREFIX: &str = "plexi:host:permission-seal:";
const GENESIS: &str = "genesis";
const AUDIT_DOMAIN: &str = "permission-audit.jsonl";
const SEAL_STATE_DOMAIN: &str = "seal-state.json";
const UNAUTHENTICATED_AUDIT: &str = "audit log has no authenticated tip";

const SEAL_STATE_SCHEMA: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, PartialEq, Eq)]
struct SealState {
    schema: u32,
    sealed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audit_tip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audit_restart_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    needs_you_tip: Option<String>,
}

enum SealStateStatus {
    Absent,
    Trusted(SealState),
    KeyUnreadable(String),
    Untrusted(String),
}

/// A grant, deny, or audit file the host refused to trust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityFault {
    pub file: String,
    pub reason: String,
}

/// Faults seen by a loader that ran before [`crate::broker::gate::PermissionMonitor`]
/// existed. That loader quarantines the file, so the monitor's own read finds
/// nothing and would otherwise file no Needs you.
fn noted_faults() -> &'static Mutex<Vec<(PathBuf, IntegrityFault)>> {
    static NOTED: OnceLock<Mutex<Vec<(PathBuf, IntegrityFault)>>> = OnceLock::new();
    NOTED.get_or_init(|| Mutex::new(Vec::new()))
}

pub(crate) fn note_integrity_fault(dir: &Path, fault: IntegrityFault) {
    let key = canonical_profile_dir(dir);
    log::info!(
        "permission_seal: noted integrity fault {} ({})",
        fault.file,
        fault.reason
    );
    noted_faults()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((key, fault));
}

/// Faults noted for `dir` since the last take. The monitor raises each one.
pub(crate) fn take_integrity_faults(dir: &Path) -> Vec<IntegrityFault> {
    let key = canonical_profile_dir(dir);
    let mut guard = noted_faults()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut kept = Vec::new();
    let mut mine = Vec::new();
    for (noted_dir, fault) in guard.drain(..) {
        if noted_dir == key {
            mine.push(fault);
        } else {
            kept.push((noted_dir, fault));
        }
    }
    *guard = kept;
    mine
}

pub enum SealStatus {
    /// No file. A first run, not a tamper.
    Absent,
    /// MAC matched. `body` is the exact bytes the MAC covers.
    Trusted { body: String, mac: String },
    /// The MAC key could not be read. The file stays. This is not tampering.
    KeyUnreadable(String),
    /// Missing or bad MAC. Fail closed and quarantine.
    Rejected(String),
}

#[derive(Debug)]
pub enum SealError {
    Untrusted(String),
    Io(String),
}

impl std::fmt::Display for SealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Untrusted(message) | Self::Io(message) => f.write_str(message),
        }
    }
}

pub struct LoadedToml<T> {
    pub data: T,
    pub fault: Option<IntegrityFault>,
    /// True when a signed file parsed. Absent and rejected files are false.
    pub trusted: bool,
    /// The MAC key could not be read. The file was not moved.
    pub key_unreadable: bool,
}

fn profile_dir_for_path(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => crate::config::config_dir(),
    }
}

/// Check a sealed TOML file without moving it. `None` defers the read to restart.
fn read_sealed(host: &HostProcess, path: &Path) -> Option<SealStatus> {
    let dir = profile_dir_for_path(path);
    match record::Kind::from_path(path) {
        Some(kind) => record::read(host, &dir, path, kind),
        None => Some(SealStatus::Rejected("unknown permission authority file".into())),
    }
}

fn read_sealed_with_dir(host: &HostProcess, path: &Path, dir: &Path, domain: &str) -> SealStatus {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            return SealStatus::Rejected("not a regular file".into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return SealStatus::Absent,
        Err(error) => return SealStatus::Rejected(format!("unreadable: {error}")),
        Ok(_) => {}
    }
    let raw = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return SealStatus::Absent,
        Err(error) => return SealStatus::Rejected(format!("unreadable: {error}")),
    };
    if raw.is_empty() {
        return SealStatus::Rejected("empty file".to_string());
    }
    let text = match String::from_utf8(raw) {
        Ok(text) => text,
        Err(_) => return SealStatus::Rejected("not utf-8".to_string()),
    };
    let Some(idx) = text.rfind(MAC_PREFIX) else {
        if let Err(error) = existing_mac_key(host, dir) {
            if super::host_key::is_key_unreadable(&error) {
                return SealStatus::KeyUnreadable(error);
            }
        }
        return SealStatus::Rejected("missing mac".to_string());
    };
    if idx > 0 && text.as_bytes()[idx - 1] != b'\n' {
        return SealStatus::Rejected("mac is not on its own line".to_string());
    }
    let mac_line = text[idx..].lines().next().unwrap_or("");
    let mac_hex = mac_line.trim_start_matches(MAC_PREFIX).trim();
    let body = &text[..idx];
    let key = match existing_mac_key(host, dir) {
        Ok(Some(key)) => key,
        Ok(None) => return SealStatus::Rejected("profile MAC key is missing".into()),
        Err(error) if super::host_key::is_key_unreadable(&error) => {
            return SealStatus::KeyUnreadable(error);
        }
        Err(error) => return SealStatus::Rejected(error),
    };
    let expected = domain_mac(key.as_slice(), domain, body.as_bytes());
    let Ok(got) = decode_hex(mac_hex) else {
        return SealStatus::Rejected("mac is not hex".to_string());
    };
    if !ct_eq(&expected, &got) {
        return SealStatus::Rejected("bad mac".to_string());
    }
    SealStatus::Trusted {
        body: body.to_string(),
        mac: hex_encode(&expected),
    }
}

pub fn load_toml<T: DeserializeOwned + Default>(host: &HostProcess, path: &Path) -> LoadedToml<T> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    match read_sealed(host, path).unwrap_or(SealStatus::Absent) {
        SealStatus::Absent => LoadedToml {
            data: T::default(),
            fault: None,
            trusted: false,
            key_unreadable: false,
        },
        SealStatus::KeyUnreadable(reason) => {
            log::info!("permission_seal: key unreadable; left {file_name} in place ({reason})");
            LoadedToml {
                data: T::default(),
                fault: None,
                trusted: false,
                key_unreadable: true,
            }
        }
        SealStatus::Trusted { body, .. } => {
            if let Some(dir) = path.parent() {
                if !dir.as_os_str().is_empty() {
                    match read_seal_state(host, dir) {
                        SealStateStatus::KeyUnreadable(reason) => {
                            log::info!(
                                "permission_seal: key unreadable while verifying seal state for {file_name}; left in place ({reason})"
                            );
                            return LoadedToml {
                                data: T::default(),
                                fault: None,
                                trusted: false,
                                key_unreadable: true,
                            };
                        }
                        SealStateStatus::Untrusted(reason) => {
                            log::info!("permission_seal: rejected {file_name} ({reason})");
                            quarantine(path);
                            return LoadedToml {
                                data: T::default(),
                                fault: Some(IntegrityFault {
                                    file: file_name,
                                    reason,
                                }),
                                trusted: false,
                                key_unreadable: false,
                            };
                        }
                        SealStateStatus::Trusted(_) | SealStateStatus::Absent => {
                            if let Err(error) = mark_profile_sealed(host, dir) {
                                log::error!(
                                    "permission_seal: could not record seal marker for {}: {error}",
                                    dir.display()
                                );
                            }
                        }
                    }
                }
            }
            match toml::from_str::<T>(&body) {
                Ok(data) => LoadedToml {
                    data,
                    fault: None,
                    trusted: true,
                    key_unreadable: false,
                },
                Err(error) => {
                    backup_corrupt(path, &error.to_string());
                    LoadedToml {
                        data: T::default(),
                        fault: None,
                        trusted: false,
                        key_unreadable: false,
                    }
                }
            }
        }
        SealStatus::Rejected(reason) => {
            log::info!("permission_seal: rejected {file_name} ({reason})");
            quarantine(path);
            LoadedToml {
                data: T::default(),
                fault: Some(IntegrityFault {
                    file: file_name,
                    reason,
                }),
                trusted: false,
                key_unreadable: false,
            }
        }
    }
}

/// Seal the legacy `permissions.toml`, the one sealed TOML file host code
/// writes itself. The general writers stay inside the broker, so nothing
/// outside it can write `grants.toml` (stint 1716).
pub(crate) fn write_permissions_toml<T: Serialize>(
    host: &HostProcess,
    path: &Path,
    label: &str,
    data: &T,
) -> Result<(), String> {
    if path
        .file_name()
        .is_some_and(|name| name != "permissions.toml")
    {
        return Err(format!(
            "refused to seal {}: host code writes only permissions.toml",
            path.display()
        ));
    }
    write_toml(host, path, label, data)
}

pub(super) fn write_toml<T: Serialize>(
    host: &HostProcess,
    path: &Path,
    label: &str,
    data: &T,
) -> Result<(), String> {
    write_authority_toml(host, path, label, data, false)
}

pub(super) fn write_authority_toml<T: Serialize>(
    host: &HostProcess,
    path: &Path,
    label: &str,
    data: &T,
    retire_permissions: bool,
) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let body = toml::to_string_pretty(data).map_err(|error| error.to_string())?;
    commit_authority(host, path, body.as_bytes(), retire_permissions)?;
    log::info!("{label}: saved {}", path.display());
    Ok(())
}

pub(super) fn write_sealed(host: &HostProcess, path: &Path, body: &[u8]) -> Result<(), String> {
    commit_authority(host, path, body, false)
}

fn commit_authority(
    host: &HostProcess,
    path: &Path,
    body: &[u8],
    retire_permissions: bool,
) -> Result<(), String> {
    let dir = profile_dir_for_path(path);
    // A fresh or healthy profile gets its state before the file exists. A
    // faulted state is left exactly as found until the write succeeds, so a
    // failed save never turns a detectable fault into a clean-looking state.
    let faulted = matches!(read_seal_state(host, &dir), SealStateStatus::Untrusted(_));
    if !faulted {
        require_sealed_profile(host, &dir)?;
    }
    let kind = record::Kind::from_path(path)
        .ok_or_else(|| format!("rename: unknown authority file {}", path.display()))?;
    record::write(host, &dir, kind, body, retire_permissions)?;
    if faulted {
        mark_profile_sealed(host, &dir)?;
    }
    Ok(())
}

fn sealed_bytes(key: &[u8], domain: &str, body: &[u8]) -> (Vec<u8>, String) {
    let mut bytes = body.to_vec();
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    let mac = file_mac(key, domain, &bytes);
    bytes.extend(format!("{MAC_PREFIX}{mac}\n").into_bytes());
    (bytes, mac)
}

fn file_mac(key: &[u8], domain: &str, body: &[u8]) -> String {
    hex_encode(&domain_mac(key, domain, body))
}

pub(super) fn domain_mac(key: &[u8], domain: &str, body: &[u8]) -> [u8; 32] {
    let mut input = Vec::with_capacity(domain.len() + 1 + body.len());
    input.extend_from_slice(domain.as_bytes());
    input.push(0);
    input.extend_from_slice(body);
    hmac_sha256(key, &input)
}

pub(super) fn prime_authority(host: &HostProcess, dir: &Path) -> Result<(), String> {
    record::audit_tip(host, dir).map(drop)
}

pub(super) fn forget_authority(dir: &Path) {
    record::forget(dir);
}

pub(super) fn retry_authority_read(dir: &Path) -> Result<(), String> {
    record::retry_read(dir)
}

/// Append one fact. Verifies the chain first. A bad chain is quarantined and
/// the tip is cleared before this returns [`SealError::Untrusted`].
pub fn append_audit(
    host: &HostProcess,
    path: &Path,
    fact: &impl Serialize,
) -> Result<(), SealError> {
    // The append writes the log line and then the authenticated tip. A
    // concurrent verifier (or appender) between those two writes would see a
    // tip that trails the log and quarantine a healthy chain.
    let audit_lock = audit_lock_for(path);
    let _audit_guard = audit_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = profile_dir_for_path(path);
    let anchor = audit_anchor(host, &dir, path).map_err(SealError::Io)?;
    let verified = match verify_audit_unlocked(host, path, anchor.as_deref()) {
        Ok(verified) => verified,
        Err(reason) if super::host_key::is_key_unreadable(&reason) => {
            return Err(SealError::Io(reason));
        }
        Err(reason) => {
            reject_audit(host, path, &reason, anchor.as_deref());
            return Err(SealError::Untrusted(reason));
        }
    };
    let key = key_bytes(host, &dir).map_err(SealError::Io)?;
    let (seq, prev) = next_link(&verified, anchor.as_deref());
    let fact_json = serde_json::to_string(fact).map_err(|error| SealError::Io(error.to_string()))?;
    let mac = file_mac(key.as_slice(), AUDIT_DOMAIN, &payload(seq, &prev, &fact_json));
    let line = serde_json::to_string(&AuditEnvelope {
        seq,
        prev,
        fact: fact_json,
        mac,
    })
    .map_err(|error| SealError::Io(error.to_string()))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| SealError::Io(error.to_string()))?;
    }
    require_sealed_profile(host, &dir).map_err(SealError::Io)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| SealError::Io(error.to_string()))?;
    use std::io::Write;
    writeln!(file, "{line}").map_err(|error| SealError::Io(error.to_string()))?;
    file.sync_all()
        .map_err(|error| SealError::Io(error.to_string()))?;
    let tip = format!("{seq}:{}", sha256_hex(line.as_bytes()));
    store_tip(host, path, &tip).map_err(SealError::Io)
}

/// Walk the chain and compare the authenticated tip. Does not move the file.
pub fn verify_audit(host: &HostProcess, path: &Path) -> Result<(), String> {
    verified_audit(host, path).map(drop)
}

/// Return exactly the bytes whose chain and tip were authenticated.
pub(super) fn verified_audit(host: &HostProcess, path: &Path) -> Result<String, String> {
    let audit_lock = audit_lock_for(path);
    let _audit_guard = audit_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let anchor = audit_anchor(host, &profile_dir_for_path(path), path)?;
    verify_audit_unlocked(host, path, anchor.as_deref())
}

/// One lock per audit log, so appends and verifications of the same log are
/// serialized within this process without a stalled keychain read for one
/// profile blocking every other profile.
fn audit_lock_for(path: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<PathBuf, std::sync::Arc<std::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = canonical_profile_dir(&profile_dir_for_path(path));
    let key = dir.join(path.file_name().unwrap_or_default());
    locks.entry(key).or_default().clone()
}

fn audit_anchor(host: &HostProcess, dir: &Path, path: &Path) -> Result<Option<String>, String> {
    match record::audit_tip(host, dir) {
        Ok(anchor) => Ok(anchor),
        Err(error) if !path.exists() && !super::host_key::is_key_unreadable(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn verify_audit_unlocked(
    host: &HostProcess,
    path: &Path,
    anchor: Option<&str>,
) -> Result<String, String> {
    let dir = profile_dir_for_path(path);
    let state = audit_state(host, &dir)?;
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.to_string()),
    };
    let lines = content_lines(&raw);
    if lines.is_empty() {
        return if state.audit_tip.is_some() || anchor != state.audit_restart_from.as_deref() {
            Err("audit log deleted or emptied".to_string())
        } else {
            Ok(String::new())
        };
    }
    let Some(tip) = state.audit_tip else {
        return Err(UNAUTHENTICATED_AUDIT.to_string());
    };
    let key = key_bytes(host, &dir)?;
    let mut prev = String::new();
    let mut anchored = anchor.is_none();
    let mut checked_tip = String::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.is_empty() {
            return Err("blank audit line".to_string());
        }
        let envelope: AuditEnvelope = serde_json::from_str(line)
            .map_err(|_| format!("audit line {} is not sealed", idx + 1))?;
        if idx == 0 {
            // After quarantine the next authenticated chain cites the last
            // committed tip as its predecessor.
            prev.clone_from(&envelope.prev);
            anchored |= anchor == Some(prev.as_str());
        }
        let expected_seq = (idx as u64) + 1;
        if envelope.seq != expected_seq {
            return Err(format!(
                "audit seq {} does not match position {expected_seq}",
                envelope.seq
            ));
        }
        if envelope.prev != prev {
            return Err(format!("audit prev mismatch at seq {}", envelope.seq));
        }
        let expected = domain_mac(
            key.as_slice(),
            AUDIT_DOMAIN,
            &payload(envelope.seq, &envelope.prev, &envelope.fact),
        );
        let got = decode_hex(&envelope.mac)
            .map_err(|_| format!("audit mac is not hex at seq {}", envelope.seq))?;
        if !ct_eq(&expected, &got) {
            return Err(format!("audit mac mismatch at seq {}", envelope.seq));
        }
        prev = sha256_hex(line.as_bytes());
        checked_tip = format!("{}:{prev}", envelope.seq);
        anchored |= anchor == Some(checked_tip.as_str());
    }
    if tip != checked_tip {
        return Err("audit tip mismatch".to_string());
    }
    if !anchored {
        return Err("audit log does not contain the committed tip".into());
    }
    Ok(raw)
}

pub fn reject_untrusted_audit(host: &HostProcess, path: &Path, reason: &str) {
    let audit_lock = audit_lock_for(path);
    let _audit = audit_lock.lock().unwrap_or_else(|error| error.into_inner());
    match audit_anchor(host, &profile_dir_for_path(path), path) {
        Ok(anchor) => reject_audit(host, path, reason, anchor.as_deref()),
        Err(error) => log::info!("permission_seal: left {} in place ({error})", path.display()),
    }
}

fn reject_audit(host: &HostProcess, path: &Path, reason: &str, anchor: Option<&str>) {
    log::info!(
        "permission_seal: audit rejected {} ({reason})",
        path.display()
    );
    if path.exists() {
        quarantine(path);
    }
    clear_audit_tip(host, path, anchor);
}

/// Drop the MAC key from every pane. Agent panes also lose any value that
/// contains the profile directory, including the Unix command socket.
pub fn scrub_pane_env(env: &mut HashMap<String, String>, agent_pane: bool) {
    let profile = crate::config::config_dir();
    // Read a key that already exists. Creating one here opens the macOS
    // keychain while the first pane is being built, before `host start` can
    // report ready.
    // Only the host holds the key. Any other process never read it, so there
    // is no key value to strip; names and profile paths are still stripped.
    let key = match super::custody::host_process() {
        Ok(host) => existing_mac_key(&host, &profile),
        Err(error) => Err(error.to_string()),
    };
    let key_hex = match key {
        Ok(Some(bytes)) => Some(Zeroizing::new(hex_encode(bytes.as_slice()))),
        Ok(None) => None,
        Err(error) => {
            if has_any_profile_seal_files(&profile) {
                log::error!("permission_seal: pane env scrub could not read the mac key: {error}");
            } else {
                log::debug!(
                    "permission_seal: pane env scrub skipped mac key lookup on unsealed profile ({error})"
                );
            }
            None
        }
    };
    let profile_text = profile.display().to_string();
    let pi_package = crate::cli::agent::pi_package_dir(&profile)
        .display()
        .to_string();
    let canonical = canonical_profile_dir(&profile);
    let canonical_text = canonical.display().to_string();
    let mut removed = Vec::new();
    env.retain(|name, value| {
        let key_hit = name == KEY_ACCOUNT
            || name.starts_with(super::host_key::MAC_ACCOUNT_PREFIX)
            || name == "PLEXI_PERMISSION_MAC"
            || key_hex
                .as_ref()
                .is_some_and(|key| value.contains(key.as_str()) || name.contains(key.as_str()));
        // `PLEXI_SOCKET` is the host's command endpoint, which lives inside the
        // profile. An agent needs it for `plexi agent done/report/spawn`; the
        // host authenticates callers by kernel peer identity, not by knowing
        // the path. `PLEXI_PI_PACKAGE`, only as this host's own package path,
        // reveals nothing more and is what the global Pi loader needs.
        let profile_hit = agent_pane
            && name != "PLEXI_SOCKET"
            && !(name == "PLEXI_PI_PACKAGE" && *value == pi_package)
            && (name == "PLEXI_PROFILE"
                || name == "PLEXI_CONFIG_DIR"
                || value_has_profile(value, &profile_text)
                || value_has_profile(value, &canonical_text));
        if key_hit || profile_hit {
            removed.push(name.clone());
            false
        } else {
            true
        }
    });
    if removed.is_empty() {
        return;
    }
    let key_text = key_hex.as_ref().map(|key| key.as_str()).unwrap_or("");
    let safe: Vec<&str> = removed
        .iter()
        .map(String::as_str)
        .filter(|name| key_text.is_empty() || !name.contains(key_text))
        .collect();
    log::info!(
        "permission_seal: redacted pane env {safe:?} agent_pane={agent_pane} count={}",
        removed.len()
    );
}

fn value_has_profile(value: &str, profile: &str) -> bool {
    profile_is_specific(profile) && value.contains(profile)
}

fn profile_is_specific(profile: &str) -> bool {
    let trimmed = profile.trim_end_matches('/');
    trimmed.len() > 1 && trimmed != "."
}

#[derive(Serialize, serde::Deserialize)]
pub(super) struct AuditEnvelope {
    pub(super) seq: u64,
    prev: String,
    pub(super) fact: String,
    mac: String,
}

fn payload(seq: u64, prev: &str, fact: &str) -> Vec<u8> {
    format!("{seq}\n{prev}\n{fact}").into_bytes()
}

fn content_lines(raw: &str) -> Vec<&str> {
    let mut text = raw;
    if let Some(stripped) = text.strip_suffix('\n') {
        text = stripped;
    }
    if let Some(stripped) = text.strip_suffix('\r') {
        text = stripped;
    }
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    }
}

fn next_link(verified: &str, anchor: Option<&str>) -> (u64, String) {
    let lines = content_lines(verified);
    match lines.last() {
        Some(last) => (lines.len() as u64 + 1, sha256_hex(last.as_bytes())),
        None => (1, anchor.unwrap_or(GENESIS).to_owned()),
    }
}

fn verified_tip(verified: &str) -> Option<String> {
    let lines = content_lines(verified);
    lines.last().map(|last| format!("{}:{}", lines.len(), sha256_hex(last.as_bytes())))
}

/// Delete this profile's integrity anchors and per-profile signing key, never
/// another profile's key or the legacy shared key.
/// Resolve the accounts before removing the profile directory.
pub(crate) fn remove_profile_credentials(dir: &Path) -> Result<(), String> {
    for account in record::accounts(dir).into_iter().chain([
        mac_account(dir),
        marker_account(dir),
        tip_account(&dir.join("permission-audit.jsonl")),
        super::needs_you_store::tip_account(dir),
    ]) {
        super::host_key::delete(&account)
            .map_err(|error| format!("remove profile credential {account}: {error}"))?;
    }
    log::info!(
        "uninstall: removed integrity credentials for {}",
        dir.display()
    );
    Ok(())
}

pub(crate) fn canonical_profile_dir(dir: &Path) -> PathBuf {
    if dir.as_os_str().is_empty() {
        return crate::platform::path::canonical_or_self(&crate::config::config_dir());
    }
    if let Ok(canon) = std::fs::canonicalize(dir) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
        if !parent.as_os_str().is_empty() {
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                return canon_parent.join(name);
            }
        }
    }
    crate::platform::path::canonical_or_self(dir)
}

fn profile_dir_hash(dir: &Path) -> String {
    let canon = canonical_profile_dir(dir);
    sha256_hex(canon.to_string_lossy().as_bytes())
}

/// Per-profile MAC key account (`plexi:host:permission-mac:<sha256(canonical_profile_dir)>`).
pub(crate) fn mac_account(dir: &Path) -> String {
    format!(
        "{}{}",
        super::host_key::MAC_ACCOUNT_PREFIX,
        profile_dir_hash(dir)
    )
}

fn tip_account(path: &Path) -> String {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    format!("{AUDIT_TIP_PREFIX}{}", profile_dir_hash(dir))
}

fn marker_account(dir: &Path) -> String {
    format!("{SEAL_MARKER_PREFIX}{}", profile_dir_hash(dir))
}

fn seal_state_path(dir: &Path) -> PathBuf {
    dir.join("host").join("seal-state.json")
}

fn ensure_host_state_dir(dir: &Path) -> Result<PathBuf, String> {
    let host = dir.join("host");
    if std::fs::symlink_metadata(&host).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!("host directory {} is a symlink", host.display()));
    }
    std::fs::create_dir_all(&host)
        .map_err(|error| format!("create {}: {error}", host.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("chmod 700 {}: {error}", host.display()))?;
    }
    Ok(host)
}

/// True when `dir` has any permission, audit, queue, or seal file on disk.
/// A completely fresh profile with none of these files has nothing to verify
/// or rotate on startup.
pub(crate) fn has_any_profile_seal_files(dir: &Path) -> bool {
    let host = dir.join("host");
    dir.join("grants.toml").exists()
        || dir.join("permissions.toml").exists()
        || dir.join("permission-audit.jsonl").exists()
        || host.join("seal-state.json").exists()
        || host.join("needs-you.json").exists()
        || host.join("continuations.json").exists()
}

fn has_sealed_files_on_disk(dir: &Path) -> bool {
    let grants = dir.join("grants.toml");
    if std::fs::read_to_string(&grants).is_ok_and(|text| text.rfind(MAC_PREFIX).is_some()) {
        return true;
    }
    let audit = dir.join("permission-audit.jsonl");
    if std::fs::read_to_string(&audit).is_ok_and(|text| text.contains("\"mac\":")) {
        return true;
    }
    let needs_you = dir.join("host").join("needs-you.json");
    std::fs::read_to_string(&needs_you).is_ok_and(|text| text.contains("\n#mac "))
}

fn write_seal_state(host: &HostProcess, dir: &Path, state: &SealState) -> Result<(), String> {
    let host_dir = ensure_host_state_dir(dir)?;
    let path = host_dir.join("seal-state.json");
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!("{} is a symlink", path.display()));
    }
    let mut normalized = state.clone();
    normalized.schema = SEAL_STATE_SCHEMA;
    let body = serde_json::to_string_pretty(&normalized).map_err(|error| error.to_string())?;
    let key = key_bytes(host, dir)?;
    let (bytes, _) = sealed_bytes(&key, SEAL_STATE_DOMAIN, body.as_bytes());
    crate::platform::fs::atomic_write_with_mode(&path, &bytes, 0o600)
}

fn read_seal_state(host: &HostProcess, dir: &Path) -> SealStateStatus {
    let path = seal_state_path(dir);
    // Writers publish state first. Check for sealed files before the state read
    // so first use cannot pair an earlier missing state with a later sealed file.
    let state_expected = match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return SealStateStatus::Untrusted("seal-state.json is a symlink".to_string());
        }
        Ok(_) => true,
        Err(_) => has_sealed_files_on_disk(dir),
    };
    match read_sealed_with_dir(host, &path, dir, SEAL_STATE_DOMAIN) {
        SealStatus::Absent if !state_expected => SealStateStatus::Absent,
        SealStatus::Absent => {
            if let Err(error) = existing_mac_key(host, dir) {
                if super::host_key::is_key_unreadable(&error) {
                    return SealStateStatus::KeyUnreadable(error);
                }
                return SealStateStatus::Untrusted(error);
            }
            SealStateStatus::Untrusted("seal-state.json is missing".to_string())
        }
        SealStatus::KeyUnreadable(reason) => SealStateStatus::KeyUnreadable(reason),
        SealStatus::Rejected(reason) => {
            SealStateStatus::Untrusted(format!("seal-state.json: {reason}"))
        }
        SealStatus::Trusted { body, .. } => match serde_json::from_str::<SealState>(&body) {
            Ok(state) if state.schema == SEAL_STATE_SCHEMA => SealStateStatus::Trusted(state),
            Ok(state) => SealStateStatus::Untrusted(format!(
                "seal-state.json schema {} is not {SEAL_STATE_SCHEMA}",
                state.schema
            )),
            Err(error) => {
                SealStateStatus::Untrusted(format!("seal-state.json is corrupt: {error}"))
            }
        },
    }
}

/// How an update treats a seal state that is missing or untrusted while sealed
/// files exist. Private: ordinary writers reach only [`require_sealed_profile`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum UntrustedState {
    /// Return the fault and change nothing, so the next verification still sees it.
    Refuse,
    /// Quarantine it and start a fresh state (recovery paths that already
    /// surfaced the fault, and key rotation).
    Replace,
}

fn update_seal_state(
    host: &HostProcess,
    dir: &Path,
    mutate: impl FnOnce(&mut SealState),
) -> Result<(), String> {
    update_seal_state_with(host, dir, UntrustedState::Replace, mutate)
}

fn update_seal_state_with(
    host: &HostProcess,
    dir: &Path,
    untrusted: UntrustedState,
    mutate: impl FnOnce(&mut SealState),
) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    // Audit and Needs-you tips share this signed file.  Serialize the whole
    // read/mutate/write transaction so one tip update cannot erase the other.
    let state_lock = seal_state_lock_for(dir);
    let _state_guard = state_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut state = match read_seal_state(host, dir) {
        SealStateStatus::Trusted(state) => state,
        SealStateStatus::Absent => SealState {
            audit_restart_from: None,
            schema: SEAL_STATE_SCHEMA,
            sealed: false,
            audit_tip: None,
            needs_you_tip: None,
        },
        SealStateStatus::KeyUnreadable(error) => return Err(error),
        SealStateStatus::Untrusted(reason) if untrusted == UntrustedState::Refuse => {
            return Err(reason);
        }
        SealStateStatus::Untrusted(reason) => {
            let path = seal_state_path(dir);
            if path.exists() {
                quarantine(&path);
            }
            log::warn!(
                "permission_seal: replacing untrusted {} ({reason})",
                path.display()
            );
            SealState {
                audit_restart_from: None,
                schema: SEAL_STATE_SCHEMA,
                sealed: false,
                audit_tip: None,
                needs_you_tip: None,
            }
        }
    };
    let before = state.clone();
    mutate(&mut state);
    if state == before && seal_state_path(dir).is_file() {
        return Ok(());
    }
    write_seal_state(host, dir, &state)
}

fn seal_state_lock_for(dir: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<PathBuf, std::sync::Arc<std::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks.entry(canonical_profile_dir(dir)).or_default().clone()
}

fn audit_state(host: &HostProcess, dir: &Path) -> Result<SealState, String> {
    match read_seal_state(host, dir) {
        SealStateStatus::Absent => Ok(SealState::default()),
        SealStateStatus::Trusted(state) => Ok(state),
        SealStateStatus::KeyUnreadable(error) | SealStateStatus::Untrusted(error) => Err(error),
    }
}

#[cfg(test)]
fn tip_lookup(host: &HostProcess, path: &Path) -> Result<Option<String>, String> {
    Ok(audit_state(host, &profile_dir_for_path(path))?.audit_tip)
}

pub(crate) fn needs_you_tip_lookup(
    host: &HostProcess,
    dir: &Path,
) -> Result<Option<String>, String> {
    match read_seal_state(host, dir) {
        SealStateStatus::Absent => Ok(None),
        SealStateStatus::Trusted(state) => Ok(state.needs_you_tip),
        SealStateStatus::KeyUnreadable(error) | SealStateStatus::Untrusted(error) => Err(error),
    }
}

pub(crate) fn store_needs_you_tip(
    host: &HostProcess,
    dir: &Path,
    tip: Option<&str>,
) -> Result<(), String> {
    update_seal_state(host, dir, |state| {
        state.sealed = true;
        state.needs_you_tip = tip.map(ToOwned::to_owned);
    })
}

/// Make sure the seal state exists before a sealed file is written. A fresh
/// profile gets one; a profile whose state is missing or untrusted while
/// sealed files exist is an integrity fault and is returned unchanged.
pub(crate) fn require_sealed_profile(host: &HostProcess, dir: &Path) -> Result<(), String> {
    update_seal_state_with(host, dir, UntrustedState::Refuse, |state| {
        state.sealed = true;
    })
}

fn mark_profile_sealed(host: &HostProcess, dir: &Path) -> Result<(), String> {
    update_seal_state(host, dir, |state| {
        state.sealed = true;
    })
}

fn store_tip(host: &HostProcess, path: &Path, tip: &str) -> Result<(), String> {
    let dir = profile_dir_for_path(path);
    update_seal_state(host, &dir, |state| {
        state.sealed = true;
        state.audit_tip = Some(tip.to_string());
        state.audit_restart_from = None;
    })
}

fn clear_audit_tip(host: &HostProcess, path: &Path, anchor: Option<&str>) {
    let dir = profile_dir_for_path(path);
    if let Err(error) = update_seal_state(host, &dir, |state| {
        state.audit_tip = None;
        state.audit_restart_from = anchor.map(ToOwned::to_owned);
    }) {
        log::error!(
            "permission_seal: could not clear audit tip for {}: {error}",
            path.display()
        );
    } else {
        log::info!("permission_seal: cleared audit tip for {}", path.display());
    }
}

fn quarantine(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_string_lossy();
    let dest = path.with_file_name(format!(
        "{name}.untrusted-{}-{}",
        crate::platform::clock::now_secs(),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    match std::fs::rename(path, &dest) {
        Ok(()) => {
            log::info!(
                "permission_seal: quarantined {} to {}",
                path.display(),
                dest.display()
            );
            Some(dest)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            log::error!(
                "permission_seal: could not quarantine {}: {error}",
                path.display()
            );
            None
        }
    }
}

fn backup_corrupt(path: &Path, error: &str) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let dest = path.with_file_name(format!(
        "{name}.corrupt-{}",
        crate::platform::clock::now_secs()
    ));
    log::error!(
        "permission_seal: signed {} did not parse ({error}); backing up to {}",
        path.display(),
        dest.display()
    );
    if let Err(rename_error) = std::fs::rename(path, &dest) {
        log::error!(
            "permission_seal: could not rename corrupt file to {}: {rename_error}",
            dest.display()
        );
    }
}

/// Permission MAC for `dir` if the host seal store already has one. Does not create a key.
pub(crate) fn existing_mac_key(
    host: &HostProcess,
    dir: &Path,
) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    let account = mac_account(dir);
    if let Some(existing) = super::host_key::get(host, &account)? {
        return Ok(Some(Zeroizing::new(decode_hex(existing.trim())?)));
    }
    Ok(None)
}

/// What startup did with an unreadable permission MAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MacRecovery {
    /// The key was readable, or there was no key yet.
    Ready,
    /// The old item could not be read. It was deleted and a new key was stored.
    Rotated,
}

/// Delete an unreadable permission MAC for `dir` and store a new one.
///
/// A readable key is left in place. A missing key is not created here.
/// Deletion does not read the secret. When that delete needs a keychain
/// prompt, this returns the unreadable error and the caller files Needs you.
pub(crate) fn rotate_unreadable_mac_key(
    host: &HostProcess,
    dir: &Path,
) -> Result<MacRecovery, String> {
    match existing_mac_key(host, dir) {
        Ok(Some(_)) => return Ok(MacRecovery::Ready),
        Ok(None) => return Ok(MacRecovery::Ready),
        Err(error) if !super::host_key::is_key_unreadable(&error) => return Err(error),
        Err(_) => {}
    }
    let account = mac_account(dir);
    super::host_key::delete(&account)?;
    let hex = fresh_key_hex();
    super::host_key::add_new(host, &account, &hex)?;
    log::info!(
        "permission_seal: rotated unreadable permission mac key for {}",
        dir.display()
    );
    Ok(MacRecovery::Rotated)
}

/// Make the permission MAC readable for `dir`.
///
/// An auth failure rotates the key and resets grants that cannot be verified.
/// A delete that still needs a prompt returns that error so startup can file
/// Needs you without blocking on a dialog. Even a profile without seal files
/// may have an existing, unreadable key from an earlier run.
pub(crate) fn ensure_readable_mac_key(
    host: &HostProcess,
    dir: &Path,
) -> Result<MacRecovery, String> {
    // A fresh Linux profile can start without Secret Service. macOS must probe
    // for an existing Keychain item even when no profile files exist.
    if !cfg!(target_os = "macos") && !has_any_profile_seal_files(dir) {
        return Ok(MacRecovery::Ready);
    }
    match existing_mac_key(host, dir) {
        Ok(_) => Ok(MacRecovery::Ready),
        Err(error) if super::host_key::is_key_unreadable(&error) => {
            let recovery = rotate_unreadable_mac_key(host, dir)?;
            if recovery == MacRecovery::Rotated {
                reset_unverified_profile(host, dir)?;
                log::info!(
                    "permission_seal: seal key rotated for {}; unverified grants were reset and loaded",
                    dir.display()
                );
            }
            Ok(recovery)
        }
        Err(error) => Err(error),
    }
}

/// Replace grant, audit, and needs-you files that were sealed with a key we could not read.
///
/// The previous bytes are copied aside. The new files are sealed with the
/// current key and are not an integrity failure.
pub(super) fn reset_unverified_profile(host: &HostProcess, dir: &Path) -> Result<(), String> {
    for account in record::accounts(dir) {
        super::host_key::delete(&account)?;
    }
    forget_authority(dir);
    let seal_state = seal_state_path(dir);
    if seal_state.is_file() {
        copy_aside(&seal_state, "seal-state.json.before-key-rotation");
        std::fs::remove_file(&seal_state).map_err(|error| error.to_string())?;
    }

    let grants = dir.join("grants.toml");
    if grants.is_file() {
        copy_aside(&grants, "grants.toml.before-key-rotation");
    }
    write_sealed(host, &grants, b"records = []\n")?;
    let audit = dir.join("permission-audit.jsonl");
    if audit.is_file() {
        copy_aside(&audit, "permission-audit.jsonl.before-key-rotation");
        std::fs::remove_file(&audit).map_err(|error| error.to_string())?;
    }
    clear_audit_tip(host, &audit, None);
    let fact = serde_json::json!({
        "kind": "key_rotation",
        "actor": "host",
        "decision": "grants_reset",
        "summary": "previous grants could not be verified after the seal key was rotated",
    });
    match append_audit(host, &audit, &fact) {
        Ok(()) => {}
        Err(error) => {
            log::error!(
                "permission_seal: rotated the seal key but could not start a new audit in {}: {error}",
                dir.display()
            );
            return Err(error.to_string());
        }
    }
    super::needs_you_store::reset_after_key_rotation(host, dir)?;
    crate::broker::integrity::note_saved_file(&grants);
    crate::broker::integrity::note_saved_file(&audit);
    log::info!(
        "permission_seal: reset unverified grants and needs-you queue in {} after seal-key rotation",
        dir.display()
    );
    Ok(())
}

pub(crate) fn copy_aside(path: &Path, name: &str) {
    let dest = path.with_file_name(name);
    if let Err(error) = std::fs::copy(path, &dest) {
        log::error!(
            "permission_seal: could not copy {} to {} before key rotation: {error}",
            path.display(),
            dest.display()
        );
    }
}

/// Permission MAC for `dir`, creating it in the host seal store when this is the first use.
pub(crate) fn mac_key_bytes(host: &HostProcess, dir: &Path) -> Result<Zeroizing<Vec<u8>>, String> {
    let hex = key_hex(host, dir)?;
    let bytes = decode_hex(hex.as_str())?;
    Ok(Zeroizing::new(bytes))
}

fn key_hex(host: &HostProcess, dir: &Path) -> Result<Zeroizing<String>, String> {
    if let Some(existing) = existing_mac_key(host, dir)? {
        return Ok(Zeroizing::new(hex_encode(&existing)));
    }
    let account = mac_account(dir);
    let hex = fresh_key_hex();
    match super::host_key::add_new(host, &account, &hex) {
        Ok(()) => {
            log::info!(
                "permission_seal: created host permission mac key for {}",
                dir.display()
            );
            Ok(Zeroizing::new(hex))
        }
        Err(error) => match existing_mac_key(host, dir)? {
            Some(existing) => Ok(Zeroizing::new(hex_encode(&existing))),
            None => Err(error),
        },
    }
}

fn key_bytes(host: &HostProcess, dir: &Path) -> Result<Zeroizing<Vec<u8>>, String> {
    mac_key_bytes(host, dir)
}

fn fresh_key_hex() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    key_block.fill(0);
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();
    ipad.fill(0);
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    opad.fill(0);
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err("odd hex length".to_string());
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_val(bytes[i])?;
        let lo = hex_val(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

fn hex_val(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err("mac is not hex".to_string()),
    }
}

fn ct_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    const TEST_HOST: &crate::broker::custody::HostProcess =
        &crate::broker::custody::HostProcess::for_test();
    use super::*;

    #[test]
    fn slice5_workspace_restore_does_not_seed_folder_from_old_audit() {
        let profile = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let channel = root.join(crate::config::workspace_channel_dir());
        std::fs::create_dir(&channel).unwrap();
        std::fs::write(channel.join("workspace.toml"), "id = 'old-workspace'\n").unwrap();

        // A valid historical audit row predating folder approvals.
        let dir = profile.path();
        let audit = dir.join(AUDIT_DOMAIN);
        let fact = r#"{"kind":"deny","actor":"host","decision":"deny"}"#;
        let key = key_bytes(TEST_HOST, dir).unwrap();
        let mac = file_mac(&key, AUDIT_DOMAIN, &payload(1, GENESIS, fact));
        let row = serde_json::to_string(&AuditEnvelope {
            seq: 1,
            prev: GENESIS.into(),
            fact: fact.into(),
            mac,
        })
        .unwrap();
        std::fs::write(&audit, format!("{row}\n")).unwrap();
        store_tip(TEST_HOST, &audit, &format!("1:{}", sha256_hex(row.as_bytes()))).unwrap();
        verify_audit(TEST_HOST, &audit).unwrap();
        // The older host quit cleanly, so no dirty-shutdown fault can mask a seed.
        crate::broker::integrity::mark_clean_shutdown(dir);

        let layout = crate::workspace::WorkspaceFile {
            assistant_tool_modes: Default::default(),
            version: 3,
            active_context: 0,
            sidebar_visible: false,
            next_pane_id: 1,
            contexts: vec![crate::host::context::Context {
                name: crate::host::context::ContextName::custom("Old workspace"),
                root: root.clone(),
                description: None,
                context_id: 1,
                parent_id: None,
                depth: 0,
                parked: false,
            }],
            windows: Vec::new(),
            strips: Default::default(),
            conjoined_contexts: Default::default(),
            context_active_window: Default::default(),
        };
        let config = crate::config::PlexiConfig::default();
        let wake: std::sync::Arc<dyn crate::app::ui_mailbox::UiWake> = std::sync::Arc::new(
            crate::app::ui_mailbox::EguiWake::new(egui::Context::default()),
        );
        let (mut hot_reload, _) = crate::host::hot_reload::HotReloadWatcher::new(wake.clone());
        let (mut state_watch, _) = crate::host::state_watch::StateWatcher::new(wake);
        crate::app::restore_workspace(
            layout,
            &config,
            crate::app::WorkspaceRestoreCollaborators {
                profile_dir: dir,
                colors: &crate::ui::theme::colors_from_config(&config),
                hot_reload: &mut hot_reload,
                state_watch: &mut state_watch,
                terminal_spawner: None,
            },
        );

        let monitor = crate::broker::gate::PermissionMonitor::for_profile(dir).unwrap();
        assert_eq!(
            monitor.secret_folder_decision(&root, "old-workspace"),
            crate::broker::Decision::Ask
        );
    }

    #[test]
    fn uninstall_credentials_preserves_other_profiles_and_shared_mac() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let root = tempfile::tempdir().unwrap();
        let alpha = root.path().join("alpha");
        let beta = root.path().join("beta");
        let accounts = |dir: &std::path::Path| {
            [
                super::mac_account(dir),
                super::marker_account(dir),
                super::tip_account(&dir.join("permission-audit.jsonl")),
                crate::broker::needs_you_store::tip_account(dir),
            ]
        };
        let shared = crate::broker::host_key::get(TEST_HOST, "permission-mac").unwrap();
        for account in accounts(&alpha).into_iter().chain(accounts(&beta)) {
            crate::broker::host_key::set(&account, "fixture").unwrap();
        }
        super::remove_profile_credentials(&alpha).unwrap();
        super::remove_profile_credentials(&alpha).unwrap();
        for account in accounts(&alpha) {
            assert!(crate::broker::host_key::get(TEST_HOST, &account)
                .unwrap()
                .is_none());
        }
        for account in accounts(&beta) {
            assert_eq!(
                crate::broker::host_key::get(TEST_HOST, &account)
                    .unwrap()
                    .unwrap()
                    .as_str(),
                "fixture"
            );
            crate::broker::host_key::delete(&account).unwrap();
        }
        assert_eq!(
            crate::broker::host_key::get(TEST_HOST, "permission-mac").unwrap(),
            shared
        );
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_case_1() {
        let key = [0x0bu8; 20];
        let mac = hmac_sha256(&key, b"Hi There");
        assert_eq!(
            hex_encode(&mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn scrub_removes_mac_key_and_agent_profile_path() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::config::set_test_profile_dir(dir.path().to_path_buf());
        let key = key_hex(TEST_HOST, dir.path()).unwrap();
        let mut env = HashMap::new();
        env.insert(
            "PLEXI_SOCKET".into(),
            format!("{}/notify.sock", dir.path().display()),
        );
        env.insert("LEAK".into(), key.to_string());
        env.insert("PLEXI_PROFILE".into(), dir.path().display().to_string());
        env.insert("PLEXI_CHANNEL".into(), "pr-test".into());
        env.insert("OK".into(), "fine".into());
        let package = crate::cli::agent::pi_package_dir(dir.path())
            .display()
            .to_string();
        env.insert("PLEXI_PI_PACKAGE".into(), package.clone());
        scrub_pane_env(&mut env, true);
        assert_eq!(
            env.get("PLEXI_PI_PACKAGE"),
            Some(&package),
            "Pi in an agent pane loads its channel's pi-plexi through the global loader"
        );
        for tampered in [
            format!("{package}/../grants.toml"),
            format!("{package}x"),
            dir.path().display().to_string(),
        ] {
            let mut env = HashMap::from([("PLEXI_PI_PACKAGE".to_string(), tampered)]);
            scrub_pane_env(&mut env, true);
            assert!(env.is_empty(), "{env:?}");
        }
        assert_eq!(
            env.get("PLEXI_SOCKET").map(String::as_str),
            Some(format!("{}/notify.sock", dir.path().display()).as_str()),
            "agent panes keep the command socket so `agent done` works without a manual export"
        );
        assert!(!env.contains_key("PLEXI_PROFILE"));
        assert!(!env.contains_key("LEAK"));
        assert_eq!(
            env.get("PLEXI_CHANNEL").map(String::as_str),
            Some("pr-test")
        );
        assert_eq!(env.get("OK").map(String::as_str), Some("fine"));
        for value in env.values() {
            assert!(!value.contains(key.as_str()));
        }

        let mut human = HashMap::new();
        human.insert(
            "PLEXI_SOCKET".into(),
            format!("{}/notify.sock", dir.path().display()),
        );
        human.insert("LEAK".into(), key.to_string());
        scrub_pane_env(&mut human, false);
        assert!(human.contains_key("PLEXI_SOCKET"));
        assert!(!human.contains_key("LEAK"));
    }

    #[test]
    fn first_creation_never_exposes_sealed_files_without_seal_state() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Barrier;

        fn check_writer(name: &str, write: impl Fn(&Path) -> Result<(), String>) {
            for iteration in 0..25 {
                let dir = tempfile::tempdir().unwrap();
                let profile = dir.path();
                let audit = profile.join("permission-audit.jsonl");
                let ready = Barrier::new(2);
                let finished = AtomicBool::new(false);
                std::thread::scope(|scope| {
                    let reader = scope.spawn(|| {
                        ready.wait();
                        loop {
                            needs_you_tip_lookup(TEST_HOST, profile)?;
                            tip_lookup(TEST_HOST, &audit)?;
                            if finished.load(Ordering::Acquire) {
                                return Ok::<(), String>(());
                            }
                        }
                    });
                    ready.wait();
                    let result = write(profile);
                    finished.store(true, Ordering::Release);
                    reader.join().unwrap().unwrap_or_else(|error| {
                        panic!("{name}, iteration {iteration}: reader saw {error}")
                    });
                    result.unwrap();
                });
            }
        }

        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        check_writer("grants.toml", |dir| {
            write_sealed(TEST_HOST, &dir.join("grants.toml"), b"records = []\n")
        });
        check_writer("permission-audit.jsonl", |dir| {
            append_audit(
                TEST_HOST,
                &dir.join("permission-audit.jsonl"),
                &serde_json::json!({"kind": "seed"}),
            )
            .map_err(|error| error.to_string())
        });
        check_writer("needs-you.json", |dir| {
            crate::broker::needs_you_store::save(TEST_HOST, dir, &[])
        });
    }

    #[test]
    fn first_sealed_write_creates_seal_state_before_rename_fails() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let grants = dir.path().join("grants.toml");
        std::fs::create_dir(&grants).unwrap();
        std::fs::write(grants.join("keep"), b"occupied").unwrap();

        let error = write_sealed(TEST_HOST, &grants, b"records = []\n").unwrap_err();
        assert!(error.contains("rename"), "{error}");
        assert!(seal_state_path(dir.path()).is_file());
    }

    #[test]
    fn a_save_never_erases_a_missing_seal_state_fault() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("permission-audit.jsonl");
        write_sealed(
            TEST_HOST,
            &dir.path().join("grants.toml"),
            b"records = []\n",
        )
        .unwrap();
        append_audit(TEST_HOST, &audit, &serde_json::json!({"kind": "seed"})).unwrap();
        std::fs::remove_file(&audit).unwrap();
        std::fs::remove_file(seal_state_path(dir.path())).unwrap();

        let error = crate::broker::needs_you_store::save(TEST_HOST, dir.path(), &[]).unwrap_err();
        assert!(error.contains("seal-state.json is missing"), "{error}");
        assert!(
            !seal_state_path(dir.path()).exists(),
            "the fault was erased"
        );
        assert!(needs_you_tip_lookup(TEST_HOST, dir.path()).is_err());
        assert!(append_audit(TEST_HOST, &audit, &serde_json::json!({"kind": "x"})).is_err());
        assert!(
            !audit.exists(),
            "a deleted audit log must not restart quietly"
        );
    }

    #[test]
    fn a_failed_grants_save_never_erases_a_missing_seal_state_fault() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("permission-audit.jsonl");
        let grants = dir.path().join("grants.toml");
        write_sealed(TEST_HOST, &grants, b"records = []\n").unwrap();
        append_audit(TEST_HOST, &audit, &serde_json::json!({"kind": "seed"})).unwrap();
        std::fs::remove_file(&audit).unwrap();
        std::fs::remove_file(seal_state_path(dir.path())).unwrap();
        // The next save cannot land: its target is now an occupied directory.
        let target = dir.path().join("other.toml");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), b"occupied").unwrap();

        let error = write_sealed(TEST_HOST, &target, b"records = []\n").unwrap_err();
        assert!(error.contains("rename"), "{error}");
        assert!(
            !seal_state_path(dir.path()).exists(),
            "the fault was erased"
        );
        assert!(verify_audit(TEST_HOST, &audit).is_err());
    }

    #[test]
    fn key_rotation_reset_still_recovers_a_missing_seal_state() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("permission-audit.jsonl");
        write_sealed(
            TEST_HOST,
            &dir.path().join("grants.toml"),
            b"records = []\n",
        )
        .unwrap();
        append_audit(TEST_HOST, &audit, &serde_json::json!({"kind": "seed"})).unwrap();
        std::fs::remove_file(seal_state_path(dir.path())).unwrap();

        reset_unverified_profile(TEST_HOST, dir.path()).unwrap();
        verify_audit(TEST_HOST, &audit).unwrap();
        assert!(needs_you_tip_lookup(TEST_HOST, dir.path()).is_ok());
        append_audit(TEST_HOST, &audit, &serde_json::json!({"kind": "after"})).unwrap();
    }

    #[test]
    fn concurrent_audit_appends_and_verifies_never_see_a_stale_tip() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let path = profile.join("permission-audit.jsonl");
        append_audit(TEST_HOST, &path, &serde_json::json!({"kind": "seed"})).unwrap();

        std::thread::scope(|scope| {
            for worker in 0..4 {
                let path = path.clone();
                scope.spawn(move || {
                    for n in 0..15 {
                        append_audit(
                            TEST_HOST,
                            &path,
                            &serde_json::json!({"worker": worker, "n": n}),
                        )
                        .expect("append must not race the tip");
                        verify_audit(TEST_HOST, &path).expect("log and tip must stay in step");
                    }
                });
            }
        });
        verify_audit(TEST_HOST, &path).unwrap();
        let lines = std::fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(lines, 61);
    }

    #[test]
    fn concurrent_audit_and_needs_you_tip_updates_preserve_both_tips() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("permission-audit.jsonl");
        append_audit(TEST_HOST, &audit, &serde_json::json!({"kind": "seed"})).unwrap();

        std::thread::scope(|scope| {
            let audit = &audit;
            scope.spawn(|| {
                for n in 0..40 {
                    append_audit(
                        TEST_HOST,
                        audit,
                        &serde_json::json!({"kind": "audit", "n": n}),
                    )
                    .unwrap();
                }
            });
            scope.spawn(|| {
                for n in 0..40 {
                    store_needs_you_tip(TEST_HOST, dir.path(), Some(&format!("needs-{n}")))
                        .unwrap();
                }
            });
        });

        verify_audit(TEST_HOST, &audit).unwrap();
        assert!(needs_you_tip_lookup(TEST_HOST, dir.path())
            .unwrap()
            .is_some());
    }

    #[test]
    fn rotating_mac_key_in_profile_a_preserves_profile_b() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let root = tempfile::tempdir().unwrap();
        let profile_a = root.path().join("profile-a");
        let profile_b = root.path().join("profile-b");
        std::fs::create_dir_all(&profile_a).unwrap();
        std::fs::create_dir_all(&profile_b).unwrap();

        write_sealed(TEST_HOST, &profile_a.join("grants.toml"), b"records = []\n").unwrap();
        append_audit(
            TEST_HOST,
            &profile_a.join("permission-audit.jsonl"),
            &serde_json::json!({"kind": "seed", "actor": "a"}),
        )
        .unwrap();

        write_sealed(TEST_HOST, &profile_b.join("grants.toml"), b"records = []\n").unwrap();
        append_audit(
            TEST_HOST,
            &profile_b.join("permission-audit.jsonl"),
            &serde_json::json!({"kind": "seed", "actor": "b"}),
        )
        .unwrap();

        let key_b_before = existing_mac_key(TEST_HOST, &profile_b).unwrap().unwrap();
        crate::broker::host_key::mark_profile_mac_unreadable(&profile_a);
        assert_eq!(
            ensure_readable_mac_key(TEST_HOST, &profile_a).unwrap(),
            MacRecovery::Rotated
        );

        let key_b_after = existing_mac_key(TEST_HOST, &profile_b).unwrap().unwrap();
        assert_eq!(key_b_before.as_slice(), key_b_after.as_slice());
        assert!(load_toml::<toml::Table>(TEST_HOST, &profile_b.join("grants.toml")).trusted);
        assert!(verify_audit(TEST_HOST, &profile_b.join("permission-audit.jsonl")).is_ok());
    }

    #[test]
    fn seal_state_file_detects_tampering_and_deletion() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let grants = dir.path().join("grants.toml");
        write_sealed(TEST_HOST, &grants, b"records = []\n").unwrap();
        let state_file = seal_state_path(dir.path());
        assert!(state_file.is_file());

        // Tamper with seal-state.json -> load_toml rejects and quarantines grants.toml.
        std::fs::write(
            &state_file,
            b"{\"schema\":1,\"sealed\":false}\n# plexi-mac:00\n",
        )
        .unwrap();
        let loaded: LoadedToml<toml::Table> = load_toml(TEST_HOST, &grants);
        assert!(!loaded.trusted);
        assert!(loaded
            .fault
            .as_ref()
            .is_some_and(|fault| fault.reason.contains("seal-state.json")));

        // Rewrite clean state, then delete seal-state.json -> missing state is rejected.
        write_sealed(TEST_HOST, &grants, b"records = []\n").unwrap();
        std::fs::remove_file(&state_file).unwrap();
        let loaded_missing: LoadedToml<toml::Table> = load_toml(TEST_HOST, &grants);
        assert!(!loaded_missing.trusted);
        assert!(loaded_missing
            .fault
            .as_ref()
            .is_some_and(|fault| fault.reason.contains("seal-state.json is missing")));
    }

    #[test]
    fn pr_channel_writes_host_seal_to_profile_instead_of_keychain() {
        let _lock = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let _profile_guard = crate::config::set_test_profile_dir(dir.path().to_path_buf());
        crate::broker::host_key::reset_backend_get_calls();

        crate::broker::host_key::with_pr_channel_seal_isolation(dir.path(), "pr-9999", || {
            write_sealed(
                TEST_HOST,
                &dir.path().join("grants.toml"),
                b"records = []\n",
            )
            .unwrap();
            append_audit(
                TEST_HOST,
                &dir.path().join("permission-audit.jsonl"),
                &serde_json::json!({"kind": "pr_test"}),
            )
            .unwrap();
            assert_eq!(crate::broker::host_key::backend_get_calls(), 0);
        });

        let pr_seal_file = dir.path().join("host").join("pr-host-seal.json");
        assert!(
            pr_seal_file.is_file(),
            "expected pr-host-seal.json at {}",
            pr_seal_file.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&pr_seal_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        // The underlying shared Keychain backend was never written with this profile's MAC key.
        crate::broker::host_key::clear_session_mac_for_test();
        assert!(
            crate::broker::host_key::get(TEST_HOST, &mac_account(dir.path()))
                .unwrap()
                .is_none()
        );
    }
}
