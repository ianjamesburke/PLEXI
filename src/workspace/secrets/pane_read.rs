//! Admitted workspace and global reads on the host command socket.
//!
//! Any process in a pane may be an agent, so `plexi secret get` from a pane
//! does not read the store itself. It asks the host, which admits tool
//! `secret.get` for the host-stamped pane identity. Without a grant the read
//! waits for a desktop decision on the original connection. Logs and audit
//! rows carry the name and scope.

use std::path::{Path, PathBuf};

use super::store::NonDestructiveStore;
use crate::broker::gate::{AdmitRequest, PermissionMonitor, UseDecision};
use crate::broker::{ActorScope, ActorType, TargetType};
use zeroize::Zeroizing;

/// Tool name the permission monitor admits for a pane's workspace or global read.
pub const SECRET_GET_TOOL: &str = "secret.get";

/// Account selection and grant scope for a command-socket read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretScope {
    Workspace { id: String, root: PathBuf },
    Global,
}

impl SecretScope {
    /// Arguments covered by a standing grant. The broker binds Once to the call ID.
    pub(crate) fn input(&self, name: &str, outside: Option<&str>) -> serde_json::Value {
        // The account names the workspace id, so a grant for one id never
        // answers for another at the same folder. The folder is for the
        // person reading the ask.
        let mut input = serde_json::json!({"name": name, "account": self.account(name)});
        if let Self::Workspace { root, .. } = self {
            input["folder"] = root.to_string_lossy().into_owned().into();
        }
        if let Some(caller) = outside {
            input["caller"] = caller.into();
        }
        input
    }

    /// The keychain account a read of `name` resolves in this scope, and the
    /// grant's resource (stint 1288). A workspace read may still fall back to
    /// the global value under the same grant.
    pub(crate) fn account(&self, name: &str) -> String {
        match self {
            Self::Workspace { id, .. } => super::workspace_account(id, name),
            Self::Global => super::keychain_user_name(name),
        }
    }

    /// Where the read happens, for logs and the release permit.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Workspace { root, .. } => root.to_string_lossy().into_owned(),
            Self::Global => "global".to_string(),
        }
    }
}

/// The secret a read names: its name, scope, and the profile root used when
/// the scope is global.
#[derive(Clone, Copy)]
pub struct ReadTarget<'a> {
    pub name: &'a str,
    pub scope: &'a SecretScope,
    pub global_root: &'a Path,
}

/// Admit `secret.get` for `actor`, then read `name` the way `plexi secret get`
/// does: the workspace account first, then `plexi:user:<name>`.
#[cfg(test)]
pub fn read_pane_secret(
    monitor: &PermissionMonitor,
    store: &dyn NonDestructiveStore,
    actor: &SecretActor,
    name: &str,
    scope: &SecretScope,
    global_root: &Path,
) -> Result<ReadResult, String> {
    read_pane_secret_with(
        monitor,
        store,
        actor,
        ReadTarget {
            name,
            scope,
            global_root,
        },
        None,
        |req| Some(monitor.admit_for_use(req, None)),
    )
    .map(|read| read.expect("synchronous admission").result)
}

/// As [`read_pane_secret`], evaluating the immutable posture carried by the
/// requesting worker pane, and returning the grant that admitted the read.
pub fn read_pane_secret_with(
    monitor: &PermissionMonitor,
    store: &dyn NonDestructiveStore,
    actor: &SecretActor,
    target: ReadTarget<'_>,
    outside: Option<&str>,
    admit: impl FnOnce(AdmitRequest) -> Option<UseDecision>,
) -> Result<Option<GrantedRead>, String> {
    let ReadTarget {
        name,
        scope,
        global_root,
    } = target;
    let mut bound = None;
    let accounts = match scope {
        SecretScope::Workspace { id, root } => {
            let workspace = match super::bind_workspace(monitor, store, id, root, 0)? {
                super::FolderAccess::Bound(workspace) => workspace,
                super::FolderAccess::Held(held) => return Err(held.message(monitor)),
                super::FolderAccess::Empty { .. } => {
                    return Err(super::HeldFolder::for_save(monitor, id, root).message(monitor))
                }
            };
            let accounts = vec![
                super::keychain_workspace_name(&workspace, name),
                super::keychain_user_name(name),
            ];
            bound = Some(workspace);
            accounts
        }
        // One admitted read resolves the canonical spelling, then any legacy one.
        SecretScope::Global => std::iter::once(name)
            .chain(super::reconcile::legacy_friendly_names(name))
            .map(super::keychain_user_name)
            .collect(),
    };
    let label = scope.label();
    let tool = SECRET_GET_TOOL;
    let input = scope.input(name, outside);
    let workspace_root = match scope {
        SecretScope::Workspace { root, .. } => root.as_path(),
        SecretScope::Global => global_root,
    };
    admitted_read_with(
        monitor,
        actor,
        tool,
        &input.to_string(),
        workspace_root,
        &format!("name={name} scope={label}"),
        |req| {
            let decision = admit(req);
            // The folder's approval can be withdrawn while the read's own ask
            // waits.
            if bound.as_ref().is_some_and(|bound| !bound.is_current(monitor))
                && matches!(decision, Some(UseDecision::Allowed { .. }))
            {
                log::info!("secret.get: folder approval withdrawn scope={label}");
                return Some(UseDecision::Denied);
            }
            decision
        },
        || {
            for account in &accounts {
                if let Some(value) = store.get_interactive(account)? {
                    return Ok(Some(value));
                }
            }
            Ok(None)
        },
    )
}

#[derive(Debug, Clone)]
pub struct SecretActor {
    pub kind: ActorType,
    pub id: String,
}

impl SecretActor {
    #[cfg(test)]
    pub fn agent(id: &str) -> Self {
        Self {
            kind: ActorType::Agent,
            id: prefixed(id, "agent"),
        }
    }

    #[cfg(test)]
    pub fn app(id: &str) -> Self {
        Self {
            kind: ActorType::Plugin,
            id: prefixed(id, "app"),
        }
    }
}

#[cfg(test)]
fn prefixed(id: &str, prefix: &str) -> String {
    let tag = format!("{prefix}:");
    if id.starts_with(&tag) {
        id.to_string()
    } else {
        format!("{tag}{id}")
    }
}

#[derive(Debug)]
pub enum ReadResult {
    Value(Zeroizing<String>),
    PermissionRequired {
        // Tests use the id to decide this exact read through the monitor.
        #[cfg(test)]
        pending_id: String,
    },
    Denied,
    NotFound,
}

/// A read and the broker's approval of it, when one admitted it. The value
/// is released only under a permit carrying that approval (stint 1716).
#[derive(Debug)]
pub struct GrantedRead {
    pub result: ReadResult,
    pub(crate) approved: Option<crate::broker::gate::Approved>,
}

impl From<ReadResult> for GrantedRead {
    fn from(result: ReadResult) -> Self {
        Self {
            result,
            approved: None,
        }
    }
}

/// Admit before fetching. A live caller that already received its terminal
/// verdict returns None and never opens the store.
#[allow(clippy::too_many_arguments)]
fn admitted_read_with(
    monitor: &PermissionMonitor,
    actor: &SecretActor,
    tool: &str,
    input: &str,
    workspace_root: &Path,
    label: &str,
    admit: impl FnOnce(AdmitRequest) -> Option<UseDecision>,
    fetch: impl FnOnce() -> Result<Option<Zeroizing<String>>, super::store::SecretError>,
) -> Result<Option<GrantedRead>, String> {
    let Some(principal) =
        crate::broker::principal::Principal::from_actor(actor.kind, &actor.id, None)
    else {
        log::info!(
            "secrets: {tool} denied {label} actor={}: not a requesting principal",
            actor.id
        );
        return Ok(Some(ReadResult::Denied.into()));
    };
    let call_id = format!("secret-read-{}", uuid::Uuid::new_v4());
    let Some(admission) = admit(AdmitRequest {
        call_id: &call_id,
        tool,
        input_json: input,
        principal: &principal,
        actor_scope: ActorScope::User,
        trust_origin: "host",
        workspace_root,
        context_id: 0,
        package_id: "",
        instance_id: 0,
        target_type: TargetType::Secret,
    }) else {
        return Ok(None);
    };
    Ok(Some(match admission {
        UseDecision::Required { pending_request_id } => GrantedRead::from({
            log::info!(
                "secrets: {tool} permission_required {label} actor={} pending={pending_request_id}",
                actor.id
            );
            ReadResult::PermissionRequired {
                #[cfg(test)]
                pending_id: pending_request_id,
            }
        }),
        UseDecision::Denied => GrantedRead::from({
            log::info!("secrets: {tool} denied {label} actor={}", actor.id);
            ReadResult::Denied
        }),
        UseDecision::Allowed {
            approved,
            grant_id,
            fingerprint,
            resource_id: resource,
        } => {
            if monitor
                .note_use(
                    &crate::broker::principal::RecordOwner::requester(&principal),
                    &call_id,
                    &grant_id,
                    &fingerprint,
                    &resource,
                    "",
                )
                .is_err()
            {
                log::info!(
                    "secrets: {tool} blocked before fetch {label} actor={}",
                    actor.id
                );
                return Ok(Some(ReadResult::Denied.into()));
            }
            // A once grant was claimed by the admission: a missing or failed
            // read still spends it. No lock is held across the fetch.
            let value = fetch();
            let outcome = match &value {
                Ok(Some(_)) => "ok",
                Ok(None) => "missing",
                Err(error) => error.outcome(),
            };
            if monitor
                .note_outcome(
                    None,
                    &crate::broker::principal::RecordOwner::requester(&principal),
                    &call_id,
                    &grant_id,
                    &fingerprint,
                    &resource,
                    "",
                    outcome,
                    "",
                    "",
                )
                .is_err()
            {
                log::info!("secrets: {tool} audit failed after fetch; withholding {label}");
                return Ok(Some(ReadResult::Denied.into()));
            }
            log::info!(
                "secrets: {tool} allowed {label} actor={} grant={grant_id} outcome={outcome}",
                actor.id
            );
            let result = match value {
                Ok(Some(value)) => ReadResult::Value(value),
                Ok(None) => ReadResult::NotFound,
                // A failed approved read is terminal. Never re-admit it or
                // mint a second pending request in an authentication retry.
                Err(error) => return Err(error.to_string()),
            };
            GrantedRead {
                result,
                approved: Some(*approved),
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::gate::ApprovalChoice;
    use crate::workspace::secrets::{InMemoryKeychain, ReadResult, SecretStore};

    /// Stint 1288: a read's grant names the keychain account it resolves,
    /// never the folder path.
    #[test]
    fn the_grant_resource_is_the_resolved_account() {
        let store = InMemoryKeychain::new();
        let monitor = PermissionMonitor::ephemeral();
        let actor = SecretActor {
            kind: crate::broker::ActorType::Pane,
            id: crate::broker::principal::PanePrincipal::for_test(5)
                .actor_id()
                .to_owned(),
        };
        let root = tempfile::tempdir().unwrap();
        monitor.allow_secret_folder_for_test(root.path(), "ws-res");
        let workspace = SecretScope::Workspace {
            id: "ws-res".to_string(),
            root: root.path().to_path_buf(),
        };
        for (scope, account) in [
            (workspace, "plexi:ws-res:RES_1288"),
            (SecretScope::Global, "plexi:user:RES_1288"),
        ] {
            let read = read_pane_secret(&monitor, &store, &actor, "RES_1288", &scope, root.path())
                .unwrap();
            assert!(
                matches!(read, ReadResult::PermissionRequired { .. }),
                "{read:?}"
            );
            let pending = monitor.host_records().pending();
            assert!(
                pending.iter().any(|row| row.tool == SECRET_GET_TOOL
                    && row.resource_id.as_deref() == Some(account)),
                "{pending:?}"
            );
        }
    }

    #[test]
    fn global_fallback_needs_the_same_click() {
        let store = InMemoryKeychain::new();
        store.set("plexi:user:SHARED_0788", "global-canary-0788").unwrap();
        let monitor = PermissionMonitor::ephemeral();
        let actor = SecretActor {
            kind: crate::broker::ActorType::Pane,
            id: crate::broker::principal::PanePrincipal::for_test(3)
                .actor_id()
                .to_owned(),
        };
        let root = tempfile::tempdir().unwrap();
        let scope = SecretScope::Workspace {
            id: "ws-0788".to_string(),
            root: root.path().to_path_buf(),
        };
        monitor.allow_secret_folder_for_test(root.path(), "ws-0788");
        let read = read_pane_secret_with(
            &monitor,
            &store,
            &actor,
            ReadTarget {
                name: "SHARED_0788",
                scope: &scope,
                global_root: root.path(),
            },
            None,
            |req| {
                let UseDecision::Required { pending_request_id } = monitor.admit_for_use(req, None)
                else {
                    panic!("expected a pending approval")
                };
                monitor
                    .approve_pending(&pending_request_id, ApprovalChoice::Once)
                    .unwrap();
                Some(monitor.admit_for_use_if(req, None, Some(&|| true)))
            },
        )
        .unwrap()
        .unwrap();
        assert!(
            matches!(read.result, ReadResult::Value(ref value) if value.as_str() == "global-canary-0788")
        );
    }

    #[test]
    fn a_global_read_resolves_the_legacy_spelling_in_one_admission() {
        let store = InMemoryKeychain::new();
        store.set("plexi:user:openrouter-api-key", "legacy-canary").unwrap();
        let monitor = PermissionMonitor::ephemeral();
        let actor = SecretActor {
            kind: crate::broker::ActorType::Pane,
            id: crate::broker::principal::PanePrincipal::for_test(3)
                .actor_id()
                .to_owned(),
        };
        let root = tempfile::tempdir().unwrap();
        let mut admissions = 0;
        let read = read_pane_secret_with(
            &monitor,
            &store,
            &actor,
            ReadTarget {
                name: "OPENROUTER_API_KEY",
                scope: &SecretScope::Global,
                global_root: root.path(),
            },
            None,
            |req| {
                admissions += 1;
                let UseDecision::Required { pending_request_id } = monitor.admit_for_use(req, None)
                else {
                    panic!("expected a pending approval")
                };
                monitor
                    .approve_pending(&pending_request_id, ApprovalChoice::Once)
                    .unwrap();
                Some(monitor.admit_for_use_if(req, None, Some(&|| true)))
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(admissions, 1);
        assert!(
            matches!(read.result, ReadResult::Value(ref value) if value.as_str() == "legacy-canary")
        );
    }

    #[test]
    fn reserved_workspace_id_is_refused_before_the_gate() {
        let store = InMemoryKeychain::new();
        let monitor = PermissionMonitor::ephemeral();
        let actor = SecretActor {
            kind: crate::broker::ActorType::Pane,
            id: crate::broker::principal::PanePrincipal::for_test(3)
                .actor_id()
                .to_owned(),
        };
        let scope = SecretScope::Workspace {
            id: "host".to_string(),
            root: PathBuf::from("/tmp"),
        };
        assert!(read_pane_secret(
            &monitor,
            &store,
            &actor,
            "permission-mac",
            &scope,
            Path::new("/tmp")
        )
        .is_err());
        assert!(monitor.host_records().pending().is_empty());
    }
}
