//! Stint 2038: every ask kind records the same grant rows as before the typed
//! ask, and its offered lifetimes are exactly the choices the broker accepts.

use std::path::Path;

use super::ask::Lifetime;
use super::gate::{Admission, AdmitRequest, ApprovalChoice, PermissionMonitor};
use super::principal::{PanePrincipal, Principal};
use super::{ActorScope, TargetType};

/// One ask kind: files a fresh pending in `monitor` for workspace `ws`.
struct Kind {
    name: &'static str,
    file: fn(&PermissionMonitor, &Path) -> String,
}

fn pending(admission: Admission) -> String {
    match admission {
        Admission::Required { pending_request_id } => pending_request_id,
        Admission::Proceed { .. } => panic!("expected an ask, got Proceed"),
        Admission::Denied { code } => panic!("expected an ask, got Denied({code})"),
    }
}

fn req<'a>(
    tool: &'a str,
    input: &'a str,
    principal: &'a Principal,
    ws: &'a Path,
    target_type: TargetType,
    trust_origin: &'a str,
) -> AdmitRequest<'a> {
    AdmitRequest {
        call_id: "call-2038",
        tool,
        input_json: input,
        principal,
        actor_scope: ActorScope::User,
        trust_origin,
        workspace_root: ws,
        context_id: 9,
        package_id: "pkg-a",
        instance_id: 4,
        target_type,
    }
}

fn kinds() -> Vec<Kind> {
    vec![
        Kind {
            name: "agent host tool",
            file: |m, ws| {
                let p = Principal::agent("agent:chess").unwrap();
                pending(m.admit(req(
                    "chess.play",
                    r#"{"game_id":"game-1"}"#,
                    &p,
                    ws,
                    TargetType::PluginConnector,
                    "host",
                )))
            },
        },
        Kind {
            name: "pane.send from a pane",
            file: |m, ws| {
                let p = Principal::Pane(PanePrincipal::for_test(7));
                pending(m.admit(req(
                    "pane.send",
                    r#"{"pane_id":42,"text_fingerprint":"hash"}"#,
                    &p,
                    ws,
                    TargetType::Capability,
                    "host",
                )))
            },
        },
        Kind {
            name: "plugin capability",
            file: |m, ws| {
                let p = Principal::plugin_in_pane("probe", 4);
                pending(m.admit_plugin_capability(
                    req(
                        "net.http",
                        r#"{"host_scope":"api.example","request":"fp-a"}"#,
                        &p,
                        ws,
                        TargetType::Capability,
                        "host",
                    ),
                    &super::ask::Ask::capability("net.http", Some("api.example")),
                ))
            },
        },
        Kind {
            name: "cli operation",
            file: |m, ws| {
                let p = Principal::plugin("board", Some(4));
                pending(m.admit_cli_operation(
                    req(
                        "cli.op.mutate",
                        r#"{"cli_operation_id":"task.set","binding":"task.set#bind-1","values":{"priority":"p1"}}"#,
                        &p,
                        ws,
                        TargetType::CliOperation,
                        "host",
                    ),
                    &super::ask::run_fixture(),
                ))
            },
        },
        Kind {
            name: "plugin load",
            file: |m, ws| {
                let p = Principal::plugin("probe", None);
                let mut r = req(
                    crate::host::plugin_admission::LOAD_INSTALLED_TOOL,
                    "{}",
                    &p,
                    ws,
                    TargetType::Package,
                    "host",
                );
                r.call_id = "";
                r.context_id = 0;
                r.instance_id = 0;
                r.package_id = "";
                let ask = super::ask::Ask::new(vec![super::ask::Scope::Load {
                    plugins: super::ask::Plugins::Id("probe".into()),
                    path: ws.to_path_buf(),
                }]);
                match m.begin_plugin_start(r, &ask) {
                    super::gate::PluginStartDecision::Required { pending_request_id } => {
                        pending_request_id
                    }
                    _ => panic!("expected a plugin load ask"),
                }
            },
        },
        Kind {
            name: "secret folder",
            file: |m, ws| {
                let ask = super::ask::Ask::new(vec![super::ask::Scope::Secret {
                    names: Vec::new(),
                    place: ws.display().to_string(),
                    env: None,
                    change: None,
                }]);
                match m.ask_secret_folder(ws, "ws-id", &ask) {
                    super::secret_folder::FolderAsk::Waiting(id) => id,
                    other => panic!("expected a folder ask, got {other:?}"),
                }
            },
        },
        Kind {
            name: "outside secret",
            file: |m, ws| {
                pending(m.admit(req(
                    "secret.get",
                    r#"{"name":"TOKEN","scope":"global","caller":"curl"}"#,
                    &Principal::External,
                    ws,
                    TargetType::Secret,
                    super::SECRET_SOCKET_ORIGIN,
                )))
            },
        },
        Kind {
            name: "secret.exec",
            file: |m, ws| {
                let p = Principal::Pane(PanePrincipal::for_test(7));
                pending(m.admit(req(
                    "secret.exec",
                    r#"{"scope":"/ws","command":"build","definition":"d1","names":["A","B"]}"#,
                    &p,
                    ws,
                    TargetType::Secret,
                    super::SECRET_SOCKET_ORIGIN,
                )))
            },
        },
        Kind {
            name: "outside dashboard read",
            file: |m, ws| {
                let input = serde_json::json!({ "workspace": ws }).to_string();
                pending(m.admit(req(
                    <super::permit::ReadDashboard as super::permit::Operation>::NAME,
                    &input,
                    &Principal::External,
                    ws,
                    TargetType::HostTool,
                    "host",
                )))
            },
        },
    ]
}

/// The grant row and audit decision one choice records, with volatile values
/// (ids, clocks) reduced to whether they are set.
fn decide(kind: &Kind, choice: ApprovalChoice) -> Result<String, String> {
    let profile = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let ws = crate::platform::path::canonical_or_self(ws.path());
    let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
    let id = (kind.file)(&monitor, &ws);
    monitor.approve_pending(&id, choice)?;
    let store = monitor.grant_store();
    let [row] = store.records() else {
        return Err(format!("expected one grant row, got {:?}", store.records()));
    };
    let decision = monitor
        .host_records()
        .audit()
        .into_iter()
        .filter(|fact| fact.kind == "grant")
        .map(|fact| fact.decision)
        .collect::<Vec<_>>()
        .join("+");
    Ok(format!(
        "{:?} {:?} {:?} unbound={} exp={} sess={} inst={:?} ctx={:?} res={:?} audit={decision}",
        row.target_type,
        row.duration,
        row.source,
        row.args_unbound,
        row.expires_at.is_some(),
        row.session_id.is_some(),
        row.instance_id,
        row.context_id,
        row.resource_id,
    ))
}

/// Rows each kind records for Once, Session and Always, captured on alpha
/// before the typed ask (stint 2038). A refused choice records its refusal.
const BASELINE: &[(&str, [&str; 3])] = &[
    (
        "agent host tool",
        [
            "PluginConnector Once Session unbound=false exp=false sess=false inst=Some(4) ctx=Some(9) res=Some(\"game-1\") audit=allow_once",
            "PluginConnector Session Session unbound=false exp=false sess=true inst=Some(4) ctx=Some(9) res=Some(\"game-1\") audit=allow_session",
            "PluginConnector Always User unbound=false exp=true sess=false inst=Some(4) ctx=Some(9) res=Some(\"game-1\") audit=allow_until",
        ],
    ),
    (
        "pane.send from a pane",
        [
            "Capability Once Session unbound=false exp=false sess=false inst=Some(4) ctx=Some(9) res=None audit=allow_once",
            "Capability Session Session unbound=true exp=false sess=true inst=Some(4) ctx=Some(9) res=None audit=allow_session",
            "refused: a pane grant lasts until this pane closes",
        ],
    ),
    (
        "plugin capability",
        [
            "Capability Once Session unbound=false exp=false sess=false inst=Some(4) ctx=Some(9) res=Some(\"api.example\") audit=allow_once",
            "Capability Session Session unbound=true exp=false sess=true inst=Some(4) ctx=Some(9) res=Some(\"api.example\") audit=allow_session",
            "Capability Always User unbound=true exp=true sess=false inst=None ctx=None res=Some(\"api.example\") audit=allow_until",
        ],
    ),
    (
        "cli operation",
        [
            "CliOperation Once Session unbound=false exp=false sess=false inst=Some(4) ctx=Some(9) res=Some(\"task.set#bind-1\") audit=allow_once",
            "CliOperation Session Session unbound=true exp=false sess=true inst=Some(4) ctx=Some(9) res=Some(\"task.set#bind-1\") audit=allow_session",
            "CliOperation Always User unbound=true exp=true sess=false inst=Some(4) ctx=Some(9) res=Some(\"task.set#bind-1\") audit=allow_until",
        ],
    ),
    (
        "plugin load",
        [
            "refused: loading a plugin is allowed or denied, never once: choose Allow or Deny",
            "refused: loading a plugin is allowed or denied, never once: choose Allow or Deny",
            "Package PackageIdentity User unbound=false exp=false sess=false inst=None ctx=None res=None audit=allow_until",
        ],
    ),
    (
        "secret folder",
        [
            "refused: a folder's use of saved secrets is allowed or denied, never once: choose Allow or Deny",
            "refused: a folder's use of saved secrets is allowed or denied, never once: choose Allow or Deny",
            "Secret Path User unbound=false exp=false sess=false inst=Some(0) ctx=Some(0) res=Some(\"ws-id\") audit=allow_until",
        ],
    ),
    (
        "outside secret",
        [
            "Secret Once Session unbound=false exp=false sess=false inst=Some(4) ctx=Some(9) res=Some(\"TOKEN@global\") audit=allow_once",
            "refused: An outside terminal needs a one-use approval for this secret.",
            "refused: an outside process can be decided once or for this session",
        ],
    ),
    (
        "secret.exec",
        [
            "Secret Once Session unbound=false exp=false sess=false inst=Some(4) ctx=Some(9) res=Some(\"exec@/ws#5de597d861bc18d21d81214dd22f21a7aa0f44cee48a22ddc10145fb0bf056de\") audit=allow_once",
            "refused: A secret environment requires a one-use decision for this invocation.",
            "refused: A secret environment requires a one-use decision for this invocation.",
        ],
    ),
    (
        "outside dashboard read",
        [
            "HostTool Once Session unbound=false exp=false sess=false inst=Some(4) ctx=Some(9) res=None audit=allow_once",
            "refused: An outside terminal needs a one-use approval to read a dashboard.",
            "refused: An outside terminal needs a one-use approval to read a dashboard.",
        ],
    ),
];

#[test]
fn every_ask_kind_records_the_same_grant_rows_as_before() {
    let mut seen = Vec::new();
    for kind in kinds() {
        let rows = [
            ApprovalChoice::Once,
            ApprovalChoice::Session,
            ApprovalChoice::Always,
        ]
        .map(|choice| decide(&kind, choice).unwrap_or_else(|error| format!("refused: {error}")));
        seen.push((kind.name, rows));
    }
    let expected: Vec<(&str, [String; 3])> = BASELINE
        .iter()
        .map(|(name, rows)| (*name, rows.map(str::to_string)))
        .collect();
    assert_eq!(seen, expected, "\n{seen:#?}");
}

fn choice_of(lifetime: Lifetime) -> ApprovalChoice {
    match lifetime {
        Lifetime::Once => ApprovalChoice::Once,
        Lifetime::Pane | Lifetime::Session => ApprovalChoice::Session,
        Lifetime::Days30 | Lifetime::Standing => ApprovalChoice::Always,
    }
}

/// The lifetimes an ask offers are exactly the lifetime choices the broker
/// accepts for it, narrowest first: the picker cannot offer a refused one or
/// hide an accepted one.
#[test]
fn offered_lifetimes_are_exactly_what_decide_pending_accepts() {
    for kind in kinds() {
        let profile = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let ws = crate::platform::path::canonical_or_self(ws.path());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let id = (kind.file)(&monitor, &ws);
        let offered = monitor
            .host_records()
            .pending_id(&id)
            .unwrap()
            .ask
            .lifetimes;
        assert!(!offered.is_empty(), "{}: nothing offered", kind.name);
        assert!(offered.is_sorted(), "{}: {offered:?}", kind.name);
        let accepted: Vec<_> = [
            ApprovalChoice::Once,
            ApprovalChoice::Session,
            ApprovalChoice::Always,
        ]
        .into_iter()
        .filter(|choice| decide(&kind, *choice).is_ok())
        .collect();
        assert_eq!(
            offered.iter().copied().map(choice_of).collect::<Vec<_>>(),
            accepted,
            "{}: offered {offered:?}",
            kind.name
        );
    }
}

/// Shown implies bound: two requests whose scopes differ never share a
/// binding, so a grant for one cannot admit what the other showed.
#[test]
fn any_shown_field_changes_the_binding() {
    let ws = tempfile::tempdir().unwrap();
    let ws = crate::platform::path::canonical_or_self(ws.path());
    let pane = Principal::Pane(PanePrincipal::for_test(7));
    let agent = Principal::agent("agent:chess").unwrap();
    let dashboard = <super::permit::ReadDashboard as super::permit::Operation>::NAME;
    let origin = super::SECRET_SOCKET_ORIGIN;
    let pairs: [(&str, &Principal, TargetType, &str, &str, &str); 6] = [
        (
            "chess.play",
            &agent,
            TargetType::PluginConnector,
            "host",
            r#"{"game_id":"game-1","move":"e2e4"}"#,
            r#"{"game_id":"game-1","move":"e2e5"}"#,
        ),
        (
            "pane.send",
            &pane,
            TargetType::Capability,
            "host",
            r#"{"pane_id":42,"text_fingerprint":"h"}"#,
            r#"{"pane_id":43,"text_fingerprint":"h"}"#,
        ),
        (
            "secret.get",
            &Principal::External,
            TargetType::Secret,
            origin,
            r#"{"name":"A","account":"plexi:user:A","caller":"x"}"#,
            r#"{"name":"A","account":"plexi:user:A","caller":"y"}"#,
        ),
        (
            "secret.set",
            &Principal::External,
            TargetType::Secret,
            origin,
            r#"{"name":"A","scope":"global","route_name":"A_ENV"}"#,
            r#"{"name":"A","scope":"global","route_name":"B_ENV"}"#,
        ),
        (
            "secret.exec",
            &pane,
            TargetType::Secret,
            origin,
            r#"{"scope":"/ws","command":"build","definition":"d","names":["A"]}"#,
            r#"{"scope":"/ws","command":"build","definition":"d","names":["B"]}"#,
        ),
        (
            dashboard,
            &Principal::External,
            TargetType::HostTool,
            "host",
            r#"{"workspace":"/a"}"#,
            r#"{"workspace":"/b"}"#,
        ),
    ];
    for (tool, principal, target, trust, a, b) in pairs {
        let monitor = PermissionMonitor::ephemeral();
        let view = |input: &str| {
            let id = pending(monitor.admit(req(tool, input, principal, &ws, target, trust)));
            monitor.host_records().pending_id(&id).unwrap()
        };
        let (a, b) = (view(a), view(b));
        assert_ne!(a.ask.scopes.len() + a.ask.facts.len(), 0, "{tool}");
        assert_ne!(
            (&a.ask.scopes, &a.ask.facts),
            (&b.ask.scopes, &b.ask.facts),
            "{tool}"
        );
        assert_ne!(
            (&a.resource_id, &a.args_fingerprint),
            (&b.resource_id, &b.args_fingerprint),
            "{tool}: a shown change left the binding unchanged"
        );
    }
    let capability = |hosts: &str| {
        let monitor = PermissionMonitor::ephemeral();
        let input = format!(r#"{{"host_scope":"{hosts}","request":"fp"}}"#);
        let p = Principal::plugin_in_pane("probe", 4);
        let ask = super::ask::Ask::capability("net.http", Some(hosts));
        let id = pending(monitor.admit_plugin_capability(
            req("net.http", &input, &p, &ws, TargetType::Capability, "host"),
            &ask,
        ));
        monitor.host_records().pending_id(&id).unwrap()
    };
    let (a, b) = (capability("a.example"), capability("b.example"));
    assert_ne!(a.ask, b.ask);
    assert_ne!(
        a.resource_id, b.resource_id,
        "the host list is the resource"
    );
}

/// `needs-you list --json` carries the scopes and lifetimes the overlay shows.
#[test]
fn needs_you_json_reports_the_scope_list() {
    let profile = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
    let id = (kinds()[3].file)(&monitor, ws.path());
    let items = serde_json::to_value(monitor.host_records().questions(true)).unwrap();
    let item = items
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id.as_str())
        .unwrap();
    assert_eq!(
        item["scopes"],
        serde_json::to_value(&super::ask::run_fixture().scopes).unwrap()
    );
    assert_eq!(item["scopes"][0]["commands"][0]["argv"][3], "task one");
    assert_eq!(
        item["lifetimes"],
        serde_json::json!(["once", "session", "days_30"])
    );
}
