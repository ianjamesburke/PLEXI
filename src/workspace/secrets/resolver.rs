//! The workspace TOML config model (`workspace.toml`, `secrets.toml`) and the
//! canonical-name resolver every consumer shares: PGAP `secrets.get`,
//! `plexi run`, terminal PTY env injection, and host integrations.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use zeroize::Zeroizing;

use super::reconcile::canonical_friendly;
use super::store::{NonDestructiveStore, SecretError};
use super::{keychain_user_name, keychain_workspace_name, BoundWorkspace, FolderAccess, HeldFolder};
use crate::broker::gate::PermissionMonitor;
use crate::broker::host_policy::{Injection, Sealed};

#[derive(Deserialize, Debug, Clone)]
pub struct WorkspaceConfig {
    pub id: String,
    /// Optional `[context]` section — default name/description for the root
    /// context when this workspace is first opened. User overrides always win.
    #[serde(default)]
    pub context: Option<WorkspaceContextConfig>,
}

/// `[context]` section in workspace.toml. Provides default name and
/// description for the anchor's root context. Both fields are optional.
#[derive(Deserialize, Debug, Clone)]
pub struct WorkspaceContextConfig {
    pub name: Option<String>,
    pub description: Option<String>,
}

impl WorkspaceConfig {
    /// Read `<root>/<channel_dir>/workspace.toml`. Returns `None` if the file does
    /// not exist; returns `Err` only on a present-but-invalid file.
    pub fn load(workspace_root: &Path) -> Result<Option<Self>, String> {
        let path = workspace_root
            .join(crate::config::workspace_channel_dir())
            .join("workspace.toml");
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(format!("read {}: {e}", path.display()));
            }
        };
        toml::from_str::<WorkspaceConfig>(&raw)
            .map(Some)
            .map_err(|e| format!("parse {}: {e}", path.display()))
    }
}

// ── secrets.toml (router) ────────────────────────────────────────────────────

/// Parsed `<workspace_root>/.plexi/secrets.toml`. The `fallback` field has
/// **no** serde default — a missing-fallback file is rejected loudly so
/// users have to declare their stance explicitly.
#[derive(Deserialize, Debug, Clone)]
pub struct WorkspaceSecrets {
    pub fallback: bool,
    // Permanent workspace router spelling: preserve existing explicit routes.
    #[serde(default, rename = "apps")]
    pub plugins: HashMap<String, HashMap<String, String>>,
    #[serde(default)]
    pub default: HashMap<String, String>,
    #[serde(default)]
    pub terminal: TerminalSecrets,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct TerminalSecrets {
    #[serde(default)]
    pub env: TerminalEnvSecrets,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct TerminalEnvSecrets {
    #[serde(default)]
    pub inject: Vec<String>,
}

impl WorkspaceSecrets {
    pub fn parse(raw: &str) -> Result<Self, String> {
        toml::from_str::<Self>(raw).map_err(|e| format!("parse secrets.toml: {e}"))
    }

    /// Read `<root>/<channel_dir>/secrets.toml`. Returns `None` if the file does
    /// not exist; returns `Err` if it exists but is malformed (incl. missing
    /// `fallback`).
    pub fn load(workspace_root: &Path) -> Result<Option<Self>, String> {
        let path = workspace_root
            .join(crate::config::workspace_channel_dir())
            .join("secrets.toml");
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        Self::parse(&raw)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Look up a route for `(plugin_id, canonical_name)`. Returns the friendly
    /// Keychain name when an explicit `[apps.<plugin_id>]` stored route exists, or a
    /// `[default]` route otherwise. `None` means no route is defined.
    pub fn route_for(&self, plugin_id: &str, canonical_name: &str) -> Option<&str> {
        if let Some(plugin_routes) = self.plugins.get(plugin_id) {
            if let Some(friendly) = plugin_routes.get(canonical_name) {
                return Some(friendly.as_str());
            }
        }
        self.default.get(canonical_name).map(|s| s.as_str())
    }
}

// ── Resolution result ────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum ResolveOutcome {
    /// Found a value via plugin/default route or user-scope fallback.
    Found(Zeroizing<String>),
    /// `fallback = false` and no route defined — surface as a hard in-pane
    /// error. The host should NOT show a "create new" modal.
    HardMissing { reason: String },
    /// Route defined but no Keychain entry, OR no route + `fallback = true`
    /// + no user-scope entry. Show the missing-secret prompt modal.
    PromptUser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedSecretSource {
    WorkspaceRoute,
    WorkspaceCanonical,
    GlobalCanonical,
}

#[derive(Debug)]
pub struct ResolvedSecret {
    pub value: Zeroizing<String>,
    pub source: ResolvedSecretSource,
}

/// 4-step runtime resolution. Pure function — no I/O beyond the `SecretStore`
/// trait calls. Tests use `InMemoryKeychain`; production uses `MacKeychain`.
#[cfg(test)]
fn resolve(
    workspace_id: &str,
    plugin_id: &str,
    canonical_name: &str,
    router: &WorkspaceSecrets,
    store: &dyn NonDestructiveStore,
) -> ResolveOutcome {
    let workspace = BoundWorkspace::for_test(workspace_id, Path::new("/"));
    resolve_with_source(Some(&workspace), plugin_id, canonical_name, router, store)
        .expect("test store read")
        .into()
}

#[derive(Debug)]
pub enum ResolveWithSourceOutcome {
    Found(ResolvedSecret),
    HardMissing { reason: String },
    PromptUser,
}

impl From<ResolveWithSourceOutcome> for ResolveOutcome {
    fn from(outcome: ResolveWithSourceOutcome) -> Self {
        match outcome {
            ResolveWithSourceOutcome::Found(found) => Self::Found(found.value),
            ResolveWithSourceOutcome::HardMissing { reason } => Self::HardMissing { reason },
            ResolveWithSourceOutcome::PromptUser => Self::PromptUser,
        }
    }
}

/// Canonical-name resolver used by PGAP, `plexi run`, PTY env injection, and
/// host integrations. An explicit route remains an alias override; without a
/// route, the canonical env var name is the workspace Keychain suffix. With no
/// workspace, no workspace account exists to read. A store error, such as a
/// keychain refusal, ends the lookup: it is never read as a missing secret.
pub fn resolve_with_source(
    workspace: Option<&BoundWorkspace>,
    plugin_id: &str,
    canonical_name: &str,
    router: &WorkspaceSecrets,
    store: &dyn NonDestructiveStore,
) -> Result<ResolveWithSourceOutcome, SecretError> {
    resolve_using(workspace, plugin_id, canonical_name, router, |account| {
        store.get(account)
    })
}

/// A failed account read ends an admitted lookup, including alias and global fallback.
pub(crate) fn resolve_interactive(
    workspace: &BoundWorkspace,
    plugin_id: &str,
    canonical_name: &str,
    router: &WorkspaceSecrets,
    store: &dyn NonDestructiveStore,
) -> Result<ResolveOutcome, SecretError> {
    resolve_using(Some(workspace), plugin_id, canonical_name, router, |account| {
        store.get_interactive(account)
    })
    .map(ResolveOutcome::from)
}

fn resolve_using<E>(
    workspace: Option<&BoundWorkspace>,
    plugin_id: &str,
    canonical_name: &str,
    router: &WorkspaceSecrets,
    read: impl Fn(&str) -> Result<Option<Zeroizing<String>>, E>,
) -> Result<ResolveWithSourceOutcome, E> {
    let read_workspace = |friendly: &str| match workspace {
        Some(workspace) => read(&keychain_workspace_name(workspace, friendly)),
        None => Ok(None),
    };
    if let Some(workspace_id) = workspace
        .map(BoundWorkspace::id)
        .filter(|id| crate::workspace::secrets::workspace_id_is_reserved(id))
    {
        log::info!(
            "workspace_secrets: refused reserved namespace workspace_id={workspace_id} secret={canonical_name}"
        );
        return Ok(ResolveWithSourceOutcome::HardMissing {
            reason: crate::workspace::secrets::reserved_secret_error(workspace_id),
        });
    }
    // Step 1+2: workspace route (plugins.<id> first, then [default]).
    if let Some(friendly) = router.route_for(plugin_id, canonical_name) {
        if let Some(value) = read_workspace(friendly)? {
            return Ok(ResolveWithSourceOutcome::Found(ResolvedSecret {
                value,
                source: ResolvedSecretSource::WorkspaceRoute,
            }));
        }
        // The route value is a persisted friendly name that reconcile cannot
        // rewrite (secrets.toml lives per-workspace; reconcile is
        // workspace-blind). If it is a legacy spelling whose keychain account
        // was renamed to canonical, honor the route through the same alias
        // table that renamed it — loudly, until the file is fixed.
        if let Some(canonical) = canonical_friendly(friendly) {
            if let Some(value) = read_workspace(canonical)? {
                log::warn!(
                    "workspace_secrets: route for '{canonical_name}' (plugin '{plugin_id}') points at \
                     legacy spelling '{friendly}' but the keychain account is now '{canonical}' — \
                     resolving anyway; update the route value in .plexi/secrets.toml to '{canonical}'"
                );
                return Ok(ResolveWithSourceOutcome::Found(ResolvedSecret {
                    value,
                    source: ResolvedSecretSource::WorkspaceRoute,
                }));
            }
        }
        // Route declared but Keychain is empty — prompt the user (don't
        // silently fall through to user-scope; the route was explicit).
        return Ok(ResolveWithSourceOutcome::PromptUser);
    }

    // Step 2.5: no alias route means the canonical name is the workspace key.
    if let Some(value) = read_workspace(canonical_name)? {
        return Ok(ResolveWithSourceOutcome::Found(ResolvedSecret {
            value,
            source: ResolvedSecretSource::WorkspaceCanonical,
        }));
    }

    // Step 3: user-scope fallback when allowed.
    if router.fallback {
        let user_account = keychain_user_name(canonical_name);
        if let Some(value) = read(&user_account)? {
            return Ok(ResolveWithSourceOutcome::Found(ResolvedSecret {
                value,
                source: ResolvedSecretSource::GlobalCanonical,
            }));
        }
        return Ok(ResolveWithSourceOutcome::PromptUser);
    }

    // Step 4: no route + fallback disabled → hard error.
    Ok(ResolveWithSourceOutcome::HardMissing {
        reason: format!(
            "no workspace or route value in .plexi/secrets.toml for plugin '{plugin_id}' / secret \
             '{canonical_name}', and fallback = false"
        ),
    })
}

#[derive(Debug)]
pub enum TerminalEnv {
    Resolved(HashMap<String, Zeroizing<String>>),
    /// The folder is not approved, so its allowlist does not count: no
    /// workspace value, and no global one either.
    Held(HeldFolder),
}

/// Resolve the terminal allowlist at this root. An unconfigured root has
/// no terminal allowlist. Files no ask.
pub fn resolve_terminal_env(
    monitor: &PermissionMonitor,
    workspace_root: &Path,
    store: &dyn NonDestructiveStore,
) -> Result<TerminalEnv, String> {
    let nothing = || Ok(TerminalEnv::Resolved(HashMap::new()));
    let Some(cfg) = WorkspaceConfig::load(workspace_root)? else {
        return nothing();
    };
    let Some(router) = WorkspaceSecrets::load(workspace_root)? else {
        return nothing();
    };
    if router.terminal.env.inject.is_empty() {
        return nothing();
    }
    match super::bind_workspace(monitor, store, &cfg.id, workspace_root, 0)? {
        FolderAccess::Bound(workspace) => {
            Ok(TerminalEnv::Resolved(terminal_env(monitor, &workspace, &router, store)))
        }
        FolderAccess::Held(held) => Ok(TerminalEnv::Held(held)),
        // The allowlist was emptied between the two reads of it.
        FolderAccess::Empty { .. } => nothing(),
    }
}

/// The terms `router` gives `name` in terminals of the folder approved for
/// `workspace_id`: the injection a desktop click on its toggle seals.
pub(crate) fn injection_terms(
    router: &WorkspaceSecrets,
    workspace_id: &str,
    folder: &Path,
    name: &str,
) -> Injection {
    Injection {
        workspace_id: workspace_id.to_string(),
        folder: folder.to_path_buf(),
        name: name.to_string(),
        route: router.route_for("terminal", name).map(str::to_string),
        fallback: router.fallback,
    }
}

/// Names the `secrets.toml` of an approved folder injects that the sealed
/// policy does not hold, on the terms the file gives them. A folder whose
/// `workspace.toml` names another id is not bound, so it lists nothing.
pub(crate) fn unsealed_injections(
    folder: &Path,
    workspace_id: &str,
    sealed: &Sealed,
) -> Vec<Injection> {
    match WorkspaceConfig::load(folder) {
        Ok(Some(cfg)) if cfg.id == workspace_id => {}
        _ => return Vec::new(),
    }
    let Ok(Some(router)) = WorkspaceSecrets::load(folder) else {
        return Vec::new();
    };
    router
        .terminal
        .env
        .inject
        .iter()
        .filter(|name| sealed.injection(workspace_id, folder, name).is_none())
        .map(|name| injection_terms(&router, workspace_id, folder, name))
        .collect()
}

/// The allowlist is the sealed policy (stint 1288). `secrets.toml` narrows
/// it: a name it drops is not injected, but a name, route or global
/// fallback it adds is refused.
fn terminal_env(
    monitor: &PermissionMonitor,
    workspace: &BoundWorkspace,
    router: &WorkspaceSecrets,
    store: &dyn NonDestructiveStore,
) -> HashMap<String, Zeroizing<String>> {
    let mut env = HashMap::new();
    let sealed = monitor.sealed_policy();
    for canonical_name in &router.terminal.env.inject {
        let Some(terms) = sealed.injection(workspace.id(), workspace.root(), canonical_name) else {
            log::info!(
                "workspace_secrets: terminal env refused {canonical_name}: not in the sealed allowlist for {}",
                workspace.root().display()
            );
            continue;
        };
        let route = router.route_for("terminal", canonical_name);
        if route != terms.route.as_deref() {
            log::info!(
                "workspace_secrets: terminal env refused {canonical_name}: secrets.toml route {route:?} is not the approved {:?}",
                terms.route
            );
            continue;
        }
        let narrowed;
        let router = if router.fallback && !terms.fallback {
            log::info!(
                "workspace_secrets: terminal env {canonical_name} refused the global fallback secrets.toml adds"
            );
            narrowed = WorkspaceSecrets {
                fallback: false,
                ..router.clone()
            };
            &narrowed
        } else {
            router
        };
        match resolve_with_source(Some(workspace), "terminal", canonical_name, router, store) {
            Err(error) => {
                log::warn!("workspace_secrets: terminal env skipped {canonical_name}: {error}");
            }
            Ok(ResolveWithSourceOutcome::Found(found)) => {
                log::info!(
                    "workspace_secrets: terminal env injecting {canonical_name} source={:?}",
                    found.source
                );
                env.insert(canonical_name.clone(), found.value);
            }
            Ok(ResolveWithSourceOutcome::PromptUser) => {
                log::info!(
                    "workspace_secrets: terminal env skipped missing allowlisted secret {canonical_name}"
                );
            }
            Ok(ResolveWithSourceOutcome::HardMissing { reason }) => {
                log::warn!("workspace_secrets: terminal env skipped {canonical_name}: {reason}");
            }
        }
    }
    env
}

/// Seal every name `root`'s `secrets.toml` injects, on the file's terms, as
/// desktop clicks on its toggles would.
#[cfg(test)]
pub(crate) fn seal_terminal_env_for_test(monitor: &PermissionMonitor, root: &Path) {
    use crate::broker::gate::{PolicyRequest, ResolveSurface};
    let cfg = WorkspaceConfig::load(root)
        .unwrap()
        .expect("workspace.toml");
    let router = WorkspaceSecrets::load(root).unwrap().expect("secrets.toml");
    let folder = crate::platform::path::canonical_or_self(root);
    for name in &router.terminal.env.inject {
        let row = injection_terms(&router, &cfg.id, &folder, name);
        let outcome = monitor.request_injection(
            row,
            true,
            ResolveSurface::Desktop,
            crate::broker::principal::RecordOwner::Host("test".into()),
        );
        assert_eq!(outcome, PolicyRequest::Applied);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::secrets::reconcile::reconcile;
    use crate::workspace::secrets::{accounts, InMemoryKeychain, SecretStore};

    /// The terminal environment of a folder the person approved.
    fn resolve_terminal_env(
        root: &Path,
        store: &dyn NonDestructiveStore,
    ) -> Result<HashMap<String, Zeroizing<String>>, String> {
        let profile = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
        let cfg = WorkspaceConfig::load(root)?.expect("workspace.toml");
        monitor.allow_secret_folder_for_test(root, &cfg.id);
        seal_terminal_env_for_test(&monitor, root);
        resolved(&monitor, root, store)
    }

    fn resolved(
        monitor: &PermissionMonitor,
        root: &Path,
        store: &dyn NonDestructiveStore,
    ) -> Result<HashMap<String, Zeroizing<String>>, String> {
        match super::resolve_terminal_env(monitor, root, store)? {
            TerminalEnv::Resolved(env) => Ok(env),
            TerminalEnv::Held(held) => panic!("approved folder held: {held:?}"),
        }
    }

    fn resolve_with_source(
        workspace_id: &str,
        plugin_id: &str,
        canonical_name: &str,
        router: &WorkspaceSecrets,
        store: &dyn NonDestructiveStore,
    ) -> ResolveWithSourceOutcome {
        let workspace = BoundWorkspace::for_test(workspace_id, Path::new("/"));
        super::resolve_with_source(Some(&workspace), plugin_id, canonical_name, router, store)
            .expect("test store read")
    }

    fn router(toml_src: &str) -> WorkspaceSecrets {
        WorkspaceSecrets::parse(toml_src).expect("router parses")
    }

    fn write_terminal_env_workspace(root: &Path, workspace_id: &str) {
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(root.join(&channel_dir)).unwrap();
        std::fs::write(
            root.join(&channel_dir).join("workspace.toml"),
            format!("id = \"{workspace_id}\"\n"),
        )
        .unwrap();
        std::fs::write(
            root.join(&channel_dir).join("secrets.toml"),
            "fallback = true\n\n[terminal.env]\ninject = [\"OPENROUTER_API_KEY\"]\n",
        )
        .unwrap();
    }

    #[test]
    fn routed_workspace_still_resolves_after_reconcile_renames_the_account() {
        // `secret set --alias openrouter-api-key` writes a route whose value
        // is the legacy friendly name. Reconcile renames the keychain account
        // to canonical but cannot rewrite per-workspace secrets.toml — the
        // resolver must honor the routed legacy spelling through the alias
        // table, or the secret silently vanishes from PTY env injection,
        // PGAP, and `plexi run` (found live by tester-6 on PR 2503).
        let store = InMemoryKeychain::new();
        store
            .set("plexi:ws-1:openrouter-api-key", "sk-routed")
            .unwrap();
        let scanned = accounts(&["plexi:ws-1:openrouter-api-key"]);
        let report = reconcile(&scanned, &[], &store);
        assert_eq!(report.renamed.len(), 1, "{report:?}");
        assert!(
            store
                .get("plexi:ws-1:openrouter-api-key")
                .unwrap()
                .is_none(),
            "precondition: the legacy account was renamed"
        );

        let router =
            router("fallback = false\n\n[default]\nOPENROUTER_API_KEY = \"openrouter-api-key\"\n");
        let outcome =
            resolve_with_source("ws-1", "terminal", "OPENROUTER_API_KEY", &router, &store);
        match outcome {
            ResolveWithSourceOutcome::Found(found) => {
                assert_eq!(found.value.to_string(), "sk-routed");
                assert!(matches!(found.source, ResolvedSecretSource::WorkspaceRoute));
            }
            other => panic!("routed secret must survive the rename, got {other:?}"),
        }
    }

    #[test]
    fn parse_rejects_missing_fallback() {
        let err = WorkspaceSecrets::parse("[apps.foo]\nX = \"y\"\n")
            .expect_err("missing fallback should error");
        assert!(
            err.contains("fallback") || err.contains("missing field"),
            "expected fallback-related error, got: {err}"
        );
    }

    #[test]
    fn layer_1_plugin_route_returns_workspace_namespaced_value() {
        let store = InMemoryKeychain::new();
        store.set("plexi:ws-1:openai_prod", "sk-abc").unwrap();
        let r = router("fallback = false\n[apps.claude-code]\nOPENAI_API_KEY = \"openai_prod\"\n");
        match resolve("ws-1", "claude-code", "OPENAI_API_KEY", &r, &store) {
            ResolveOutcome::Found(v) => assert_eq!(v.as_str(), "sk-abc"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn layer_2_default_route_used_when_no_plugin_route() {
        let store = InMemoryKeychain::new();
        store.set("plexi:ws-1:gh_team", "ghp-team").unwrap();
        let r = router("fallback = false\n[default]\nGITHUB_TOKEN = \"gh_team\"\n");
        match resolve("ws-1", "any-app", "GITHUB_TOKEN", &r, &store) {
            ResolveOutcome::Found(v) => assert_eq!(v.as_str(), "ghp-team"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn fallback_false_with_no_route_is_hard_missing() {
        let store = InMemoryKeychain::new();
        // Even with a user-scope value present, fallback=false must NOT use it.
        store.set("plexi:user:OPENAI_API_KEY", "sk-user").unwrap();
        let r = router("fallback = false\n");
        match resolve("ws-1", "claude-code", "OPENAI_API_KEY", &r, &store) {
            ResolveOutcome::HardMissing { reason } => {
                assert!(reason.contains("fallback = false"), "reason: {reason}");
            }
            other => panic!("expected HardMissing, got {other:?}"),
        }
    }

    #[test]
    fn fallback_true_reads_user_scope_when_no_route() {
        let store = InMemoryKeychain::new();
        store.set("plexi:user:GITHUB_TOKEN", "ghp-user").unwrap();
        let r = router("fallback = true\n");
        match resolve("ws-1", "claude-code", "GITHUB_TOKEN", &r, &store) {
            ResolveOutcome::Found(v) => assert_eq!(v.as_str(), "ghp-user"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn canonical_workspace_name_resolves_without_alias_route() {
        let store = InMemoryKeychain::new();
        store
            .set("plexi:ws-1:OPENROUTER_API_KEY", "sk-workspace")
            .unwrap();
        let r = router("fallback = true\n");
        match resolve("ws-1", "terminal", "OPENROUTER_API_KEY", &r, &store) {
            ResolveOutcome::Found(v) => assert_eq!(v.as_str(), "sk-workspace"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn workspace_canonical_value_overrides_global_fallback() {
        let store = InMemoryKeychain::new();
        store
            .set("plexi:ws-1:OPENAI_API_KEY", "sk-workspace")
            .unwrap();
        store.set("plexi:user:OPENAI_API_KEY", "sk-global").unwrap();
        let r = router("fallback = true\n");
        match resolve("ws-1", "terminal", "OPENAI_API_KEY", &r, &store) {
            ResolveOutcome::Found(v) => assert_eq!(v.as_str(), "sk-workspace"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn reserved_workspace_id_cannot_resolve_the_host_seal_account() {
        let store = InMemoryKeychain::new();
        store
            .set("plexi:host:permission-mac", "not-the-seal-key")
            .unwrap();
        let r = router("fallback = true\n");
        match resolve_with_source("host", "sample", "permission-mac", &r, &store) {
            ResolveWithSourceOutcome::HardMissing { reason } => {
                assert!(reason.contains("reserved"), "{reason}");
                assert!(reason.contains("plexi secret get"), "{reason}");
            }
            other => panic!("expected HardMissing, got {other:?}"),
        }
    }

    #[test]
    fn explicit_alias_route_takes_precedence_over_canonical_workspace_name() {
        let store = InMemoryKeychain::new();
        store
            .set("plexi:ws-1:OPENAI_API_KEY", "sk-canonical")
            .unwrap();
        store.set("plexi:ws-1:openai_personal", "sk-alias").unwrap();
        let r = router("fallback = true\n[default]\nOPENAI_API_KEY = \"openai_personal\"\n");
        match resolve_with_source("ws-1", "terminal", "OPENAI_API_KEY", &r, &store) {
            ResolveWithSourceOutcome::Found(found) => {
                assert_eq!(found.value.as_str(), "sk-alias");
                assert_eq!(found.source, ResolvedSecretSource::WorkspaceRoute);
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn terminal_env_injects_only_allowlisted_names() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        std::fs::write(
            tmp.path().join(&channel_dir).join("workspace.toml"),
            "id = \"ws-1\"\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join(&channel_dir).join("secrets.toml"),
            "fallback = true\n\n[terminal.env]\ninject = [\"OPENROUTER_API_KEY\"]\n",
        )
        .unwrap();
        let store = InMemoryKeychain::new();
        store
            .set("plexi:ws-1:OPENROUTER_API_KEY", "sk-openrouter")
            .unwrap();
        store.set("plexi:ws-1:OPENAI_API_KEY", "sk-openai").unwrap();

        let env = resolve_terminal_env(tmp.path(), &store).expect("terminal env resolves");

        assert_eq!(
            env.get("OPENROUTER_API_KEY").map(|v| v.as_str()),
            Some("sk-openrouter")
        );
        assert!(
            !env.contains_key("OPENAI_API_KEY"),
            "non-allowlisted secret must not be injected"
        );
    }

    #[test]
    fn terminal_env_uses_global_fallback_when_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        std::fs::write(
            tmp.path().join(&channel_dir).join("workspace.toml"),
            "id = \"ws-1\"\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join(&channel_dir).join("secrets.toml"),
            "fallback = true\n\n[terminal.env]\ninject = [\"OPENAI_API_KEY\"]\n",
        )
        .unwrap();
        let store = InMemoryKeychain::new();
        store.set("plexi:user:OPENAI_API_KEY", "sk-global").unwrap();

        let env = resolve_terminal_env(tmp.path(), &store).expect("terminal env resolves");

        assert_eq!(
            env.get("OPENAI_API_KEY").map(|v| v.as_str()),
            Some("sk-global")
        );
    }

    #[test]
    fn terminal_env_resolves_same_openrouter_name_per_workspace() {
        let ws_a = tempfile::tempdir().unwrap();
        let ws_b = tempfile::tempdir().unwrap();
        write_terminal_env_workspace(ws_a.path(), "ws-a");
        write_terminal_env_workspace(ws_b.path(), "ws-b");

        let store = InMemoryKeychain::new();
        store
            .set("plexi:ws-a:OPENROUTER_API_KEY", "sk-openrouter-a")
            .unwrap();
        store
            .set("plexi:ws-b:OPENROUTER_API_KEY", "sk-openrouter-b")
            .unwrap();

        let env_a = resolve_terminal_env(ws_a.path(), &store).expect("workspace A env");
        let env_b = resolve_terminal_env(ws_b.path(), &store).expect("workspace B env");

        assert_eq!(
            env_a.get("OPENROUTER_API_KEY").map(|v| v.as_str()),
            Some("sk-openrouter-a")
        );
        assert_eq!(
            env_b.get("OPENROUTER_API_KEY").map(|v| v.as_str()),
            Some("sk-openrouter-b")
        );
    }

    #[test]
    fn terminal_env_injects_nothing_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let channel_dir = crate::config::workspace_channel_dir();
        std::fs::create_dir_all(tmp.path().join(&channel_dir)).unwrap();
        std::fs::write(
            tmp.path().join(&channel_dir).join("workspace.toml"),
            "id = \"ws-1\"\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join(&channel_dir).join("secrets.toml"),
            "fallback = true\n",
        )
        .unwrap();
        let store = InMemoryKeychain::new();
        store
            .set("plexi:ws-1:OPENROUTER_API_KEY", "sk-workspace")
            .unwrap();
        store.set("plexi:user:OPENAI_API_KEY", "sk-global").unwrap();

        let env = resolve_terminal_env(tmp.path(), &store).expect("terminal env resolves");

        assert!(env.is_empty(), "terminal injection must be opt-in");
    }

    #[test]
    fn same_canonical_name_two_workspaces_returns_different_values() {
        // The whole point of workspace-scoping: same OPENAI_API_KEY in the
        // plugin, different bills downstream.
        let store = InMemoryKeychain::new();
        store.set("plexi:work:openai_prod", "sk-work").unwrap();
        store
            .set("plexi:personal:openai_personal", "sk-personal")
            .unwrap();
        let work_router =
            router("fallback = false\n[apps.claude-code]\nOPENAI_API_KEY = \"openai_prod\"\n");
        let personal_router =
            router("fallback = false\n[apps.claude-code]\nOPENAI_API_KEY = \"openai_personal\"\n");
        let work = match resolve(
            "work",
            "claude-code",
            "OPENAI_API_KEY",
            &work_router,
            &store,
        ) {
            ResolveOutcome::Found(v) => v.to_string(),
            other => panic!("work: {other:?}"),
        };
        let personal = match resolve(
            "personal",
            "claude-code",
            "OPENAI_API_KEY",
            &personal_router,
            &store,
        ) {
            ResolveOutcome::Found(v) => v.to_string(),
            other => panic!("personal: {other:?}"),
        };
        assert_eq!(work, "sk-work");
        assert_eq!(personal, "sk-personal");
        assert_ne!(work, personal);
    }

    #[test]
    fn route_declared_but_keychain_empty_prompts_user() {
        let store = InMemoryKeychain::new();
        // Router points at a friendly name but no Keychain entry was set.
        let r = router("fallback = true\n[apps.claude-code]\nOPENAI_API_KEY = \"openai_prod\"\n");
        match resolve("ws-1", "claude-code", "OPENAI_API_KEY", &r, &store) {
            ResolveOutcome::PromptUser => {}
            other => panic!("expected PromptUser, got {other:?}"),
        }
    }

    #[test]
    fn plugin_route_takes_precedence_over_default() {
        let store = InMemoryKeychain::new();
        store.set("plexi:ws-1:per_plugin", "per-app-val").unwrap();
        store.set("plexi:ws-1:default_val", "default-val").unwrap();
        let r = router(
            "fallback = false\n\
             [apps.claude-code]\n\
             OPENAI_API_KEY = \"per_plugin\"\n\
             [default]\n\
             OPENAI_API_KEY = \"default_val\"\n",
        );
        match resolve("ws-1", "claude-code", "OPENAI_API_KEY", &r, &store) {
            ResolveOutcome::Found(v) => assert_eq!(v.as_str(), "per-app-val"),
            other => panic!("{other:?}"),
        }
    }

    fn write_workspace(root: &Path, id: &str, secrets: &str) {
        let dir = root.join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace.toml"), format!("id = \"{id}\"\n")).unwrap();
        std::fs::write(dir.join("secrets.toml"), secrets).unwrap();
    }

    /// Stint 1288: the sealed policy is the allowlist. A name written into
    /// `[terminal.env] inject` by hand is not injected.
    #[test]
    fn a_hand_added_inject_name_is_not_injected() {
        let profile = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
        let root = tempfile::tempdir().unwrap();
        write_workspace(
            root.path(),
            "ws-hand",
            "fallback = false\n[terminal.env]\ninject = [\"SEALED\"]\n",
        );
        monitor.allow_secret_folder_for_test(root.path(), "ws-hand");
        seal_terminal_env_for_test(&monitor, root.path());
        let store = InMemoryKeychain::new();
        store.set("plexi:ws-hand:SEALED", "sealed-value").unwrap();
        store.set("plexi:ws-hand:BY_HAND", "hand-value").unwrap();
        crate::workspace::secrets::write_terminal_env_inject(root.path(), "BY_HAND", true).unwrap();

        let env = resolved(&monitor, root.path(), &store).unwrap();
        assert_eq!(env.get("SEALED").map(|v| v.as_str()), Some("sealed-value"));
        assert!(
            !env.contains_key("BY_HAND"),
            "a hand-written inject line widened the allowlist"
        );
    }

    /// Stint 1288: `secrets.toml` may narrow a sealed name but cannot give it
    /// a global fallback or route it to another account.
    #[test]
    fn a_secrets_toml_route_or_fallback_cannot_widen_a_sealed_name() {
        let profile = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
        let root = tempfile::tempdir().unwrap();
        let sealed_file = "fallback = false\n[terminal.env]\ninject = [\"TOKEN\"]\n";
        write_workspace(root.path(), "ws-route", sealed_file);
        monitor.allow_secret_folder_for_test(root.path(), "ws-route");
        seal_terminal_env_for_test(&monitor, root.path());
        let store = InMemoryKeychain::new();
        store.set("plexi:user:TOKEN", "global-value").unwrap();
        store
            .set("plexi:ws-route:PROD_DB", "other-account")
            .unwrap();

        write_workspace(
            root.path(),
            "ws-route",
            &sealed_file.replace("false", "true"),
        );
        let env = resolved(&monitor, root.path(), &store).unwrap();
        assert!(
            env.is_empty(),
            "a hand-set fallback reached the global value: {:?}",
            env.keys()
        );

        write_workspace(
            root.path(),
            "ws-route",
            &format!("{sealed_file}[default]\nTOKEN = \"PROD_DB\"\n"),
        );
        let env = resolved(&monitor, root.path(), &store).unwrap();
        assert!(
            env.is_empty(),
            "a hand-written route reached another account: {:?}",
            env.keys()
        );

        // Narrowing applies: the name dropped from the file is not injected.
        store
            .set("plexi:ws-route:TOKEN", "workspace-value")
            .unwrap();
        write_workspace(root.path(), "ws-route", sealed_file);
        assert!(resolved(&monitor, root.path(), &store)
            .unwrap()
            .contains_key("TOKEN"));
        write_workspace(root.path(), "ws-route", "fallback = false\n");
        assert!(resolved(&monitor, root.path(), &store).unwrap().is_empty());
    }

    /// Stint 1288: the allowlist is keyed by the approved folder and id, so
    /// editing a folder's id to another workspace's id does not reach that
    /// workspace's account, even where the folder was approved for both.
    #[test]
    fn a_workspace_id_change_does_not_reach_another_workspaces_account() {
        let profile = tempfile::tempdir().unwrap();
        let monitor = PermissionMonitor::open_profile(profile.path()).unwrap();
        let file = "fallback = false\n[terminal.env]\ninject = [\"API_KEY\"]\n";
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        write_workspace(a.path(), "ws-a", file);
        write_workspace(b.path(), "ws-b", file);
        monitor.allow_secret_folder_for_test(a.path(), "ws-a");
        monitor.allow_secret_folder_for_test(b.path(), "ws-b");
        monitor.allow_secret_folder_for_test(a.path(), "ws-b");
        seal_terminal_env_for_test(&monitor, a.path());
        seal_terminal_env_for_test(&monitor, b.path());
        let store = InMemoryKeychain::new();
        store.set("plexi:ws-a:API_KEY", "value-a").unwrap();
        store.set("plexi:ws-b:API_KEY", "value-b").unwrap();
        assert_eq!(
            resolved(&monitor, a.path(), &store)
                .unwrap()
                .get("API_KEY")
                .map(|v| v.as_str()),
            Some("value-a")
        );

        write_workspace(a.path(), "ws-b", file);
        let env = resolved(&monitor, a.path(), &store).unwrap();
        assert!(
            env.values().all(|value| value.as_str() != "value-b"),
            "an edited id reached the other workspace's account"
        );
        assert_eq!(
            resolved(&monitor, b.path(), &store)
                .unwrap()
                .get("API_KEY")
                .map(|v| v.as_str()),
            Some("value-b")
        );
    }
}
