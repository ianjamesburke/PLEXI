//! A failed save and what the live broker admits afterwards, for every typed
//! mutation of the grant store (stint 1716).

use super::*;
use crate::broker::consent::DecisionEvidence;
use crate::broker::gate::{
    declared_capability_needs_click, stored_capability_decision, Admission, AdmitRequest,
    ApprovalChoice, AssistantGrantSave, AssistantGrantWrite, PermissionMonitor, PermissionMutation,
    TestGrantSeed,
};
use crate::broker::principal::{PanePrincipal, PluginInstance, Principal, RecordOwner};
use crate::broker::{
    ActorScope, ActorType, AgentRunScope, ExactBinding, GrantDuration, GrantKind, GrantSource,
    PermissionRequest, ResourceScope,
};
use std::path::{Path, PathBuf};

const NOW: i64 = 1_800_000_000;
const AGENT: &str = "agent:test";
const RUN: &str = "run-1";

struct Bench {
    dir: tempfile::TempDir,
    _ws: tempfile::TempDir,
    ws: PathBuf,
    /// A second workspace, for rows the same revoke also matches.
    other: PathBuf,
    monitor: std::sync::Arc<PermissionMonitor>,
    pane: PanePrincipal,
    pending: String,
    connector: String,
    sealed: Vec<u8>,
    _key: crate::broker::host_key::ExclusiveHostKey,
}

impl Bench {
    /// A profile with a sealed row of every durable kind the mutations below
    /// touch, ephemeral grants in force, and one ask waiting.
    fn new() -> Self {
        let _key = crate::broker::host_key::ExclusiveHostKey::acquire();
        let dir = tempfile::tempdir().unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let ws = ws_dir.path().canonicalize().unwrap();
        let other = ws.join("other");
        std::fs::create_dir(&other).unwrap();
        let monitor = PermissionMonitor::open_profile(dir.path()).unwrap();
        monitor.set_now_for_test(NOW);
        let pane = PanePrincipal::for_test(7);
        let mut rows = Vec::new();
        for (id, decision) in [
            ("timer", Decision::Allow),
            ("net.http", Decision::Deny),
            ("fs.read", Decision::Ask),
        ] {
            rows.push(GrantRecord::capability_id(
                "probe",
                &ws,
                id,
                decision,
                GrantSource::User,
            ));
        }
        for (target, decision) in [
            ("app::blocked", Decision::Deny),
            ("app::open", Decision::Allow),
        ] {
            rows.push(stream(&ws, target, decision, GrantDuration::Always));
        }
        // A standing allow that a block from another source hides.
        for target in ["hidden.tool", "asking.tool"] {
            rows.push(tool(
                &ws,
                target,
                Decision::Allow,
                GrantSource::Workspace,
                "standing",
            ));
        }
        rows.push(tool(
            &ws,
            "hidden.tool",
            Decision::Deny,
            GrantSource::User,
            "block",
        ));
        rows.push(tool(
            &ws,
            "asking.tool",
            Decision::Ask,
            GrantSource::User,
            "block",
        ));
        rows.push(tool(
            &ws,
            "agents.review",
            Decision::Allow,
            GrantSource::Delegated,
            "soft",
        ));
        rows.last_mut().unwrap().kind = GrantKind::Soft;
        rows.last_mut().unwrap().expires_at = Some(NOW + 60);
        // A run whose own block hides the agent's standing allow.
        rows.push(tool(
            &ws,
            "run.tool",
            Decision::Allow,
            GrantSource::Workspace,
            "standing",
        ));
        for (target, decision) in [("run.tool", Decision::Ask), ("run.only", Decision::Allow)] {
            rows.push(tool(&ws, target, decision, GrantSource::Delegated, "run"));
            rows.last_mut().unwrap().agent_run_id = Some(RUN.into());
        }
        // One target, decided differently per workspace and per resource, so
        // neither block hides the allow.
        rows.push(stream(
            &ws,
            "app::mixed",
            Decision::Allow,
            GrantDuration::Always,
        ));
        rows.push(stream(
            &other,
            "app::mixed",
            Decision::Deny,
            GrantDuration::Always,
        ));
        for (game, decision) in [("game-1", Decision::Allow), ("game-2", Decision::Deny)] {
            rows.push(tool(&ws, "mixed.tool", decision, GrantSource::User, game));
            rows.last_mut().unwrap().resource_id = Some(game.into());
        }
        // Capability ids are shared across workspaces.
        for (root, decision) in [(&ws, Decision::Allow), (&other, Decision::Deny)] {
            rows.push(GrantRecord::capability_id(
                "probe",
                root,
                "shared",
                decision,
                GrantSource::User,
            ));
        }
        monitor.seed_grants_for_test(rows, TestGrantSeed::Seal);
        let mut session = tool(
            &ws,
            "session.tool",
            Decision::Allow,
            GrantSource::Session,
            "s",
        );
        session.duration = GrantDuration::Session;
        session.session_id = Some(monitor.session_id().to_owned());
        // Admitted in memory only, and hidden by a durable denial.
        let mut behind = session.clone();
        behind.target_id = "hidden.tool".into();
        behind.grant_id = "session-behind-denial".into();
        let mut once = tool(
            &ws,
            "once.tool",
            Decision::Allow,
            GrantSource::Session,
            "once",
        );
        once.duration = GrantDuration::Once;
        monitor.seed_grants_for_test([session, behind, once], TestGrantSeed::Live);
        monitor
            .record_pane_session_grant(&ws, &pane, "pane.tool")
            .unwrap();
        let ask = |tool: &str, input_json: &str, package_id: &str, target_type| {
            let Admission::Required { pending_request_id } = monitor.admit(AdmitRequest {
                call_id: tool,
                tool,
                input_json,
                principal: &agent(),
                actor_scope: ActorScope::User,
                trust_origin: "host",
                workspace_root: &ws,
                context_id: 1,
                package_id,
                instance_id: 0,
                target_type,
            }) else {
                panic!("an undecided tool asks");
            };
            pending_request_id
        };
        let pending = ask("host.files.read", "{}", "", TargetType::HostTool);
        let connector = ask(
            "chess.play",
            r#"{"game_id":"game-1"}"#,
            "chess",
            TargetType::PluginConnector,
        );
        let sealed = std::fs::read(dir.path().join("grants.toml")).unwrap();
        Self {
            dir,
            _ws: ws_dir,
            ws,
            other,
            monitor,
            pane,
            pending,
            connector,
            sealed,
            _key,
        }
    }

    fn rows(&self) -> Vec<GrantRecord> {
        self.monitor.store().records().to_vec()
    }

    fn grants(&self) -> PathBuf {
        self.dir.path().join("grants.toml")
    }

    /// A directory in the file's place fails the sealed write's rename.
    fn fail_saves(&self) {
        std::fs::remove_file(self.grants()).unwrap();
        std::fs::create_dir(self.grants()).unwrap();
    }

    fn allow_saves(&self) {
        std::fs::remove_dir(self.grants()).unwrap();
        std::fs::write(self.grants(), &self.sealed).unwrap();
    }

    fn on_disk(&self) -> Vec<GrantRecord> {
        GrantStore::load_or_default(self.dir.path())
            .unwrap()
            .records()
            .to_vec()
    }

    fn capability(&self, id: &str, decision: Decision) -> Result<(), String> {
        let evidence = DecisionEvidence::for_test(id, "click");
        self.monitor.grant_capability_id(
            evidence.admit(id, "click").unwrap(),
            "probe",
            "",
            &self.ws,
            id,
            decision,
        )
    }

    fn assistant(&self, target: &str, decision: Decision) -> Result<(), String> {
        self.assistant_in(&self.ws, target, decision, GrantDuration::Always)
    }

    fn assistant_in(
        &self,
        ws: &Path,
        target: &str,
        decision: Decision,
        duration: GrantDuration,
    ) -> Result<(), String> {
        let (source, save) = match duration {
            GrantDuration::Always => (GrantSource::User, AssistantGrantSave::Required),
            _ => (GrantSource::Session, AssistantGrantSave::Live),
        };
        let evidence = DecisionEvidence::for_test(target, "click");
        self.monitor
            .write_assistant_grant(
                ws,
                AssistantGrantWrite {
                    actor_id: AGENT,
                    actor_scope: ActorScope::User,
                    target_type: TargetType::PluginEventStream,
                    target,
                    duration,
                    source,
                    decision,
                    evidence: evidence.admit(target, "click").ok(),
                },
                save,
            )
            .map_err(|unsaved| unsaved.message)
    }

    fn events(&self, targets: &[&str], duration: GrantDuration) -> Result<(), String> {
        let evidence = DecisionEvidence::for_test("events", "click");
        let targets: Vec<String> = targets.iter().map(|target| target.to_string()).collect();
        self.monitor.save_event_grants(
            &agent(),
            &self.ws,
            &targets,
            duration,
            evidence.admit("events", "click").unwrap(),
        )
    }

    fn delegate(&self, target: &str, duration: GrantDuration) {
        self.delegate_for(target, duration, GrantKind::Hard, None);
    }

    fn delegate_for(
        &self,
        target: &str,
        duration: GrantDuration,
        kind: GrantKind,
        run: Option<&str>,
    ) {
        self.monitor.record_delegated_scope_allow(
            &binding(&self.ws, target),
            kind,
            (kind == GrantKind::Soft).then_some(NOW + 60),
            duration,
            run,
            None,
        );
    }

    fn mutate(&self, id: &str, action: &str) -> Result<(), String> {
        self.mutate_for(id, action, ApprovalChoice::Always)
    }

    fn mutate_for(&self, id: &str, action: &str, choice: ApprovalChoice) -> Result<(), String> {
        match self.monitor.apply_choice_for_test(id, action, choice) {
            PermissionMutation::Applied { .. } => Ok(()),
            PermissionMutation::Rejected { error, .. } => Err(error),
            other => panic!("{action} {id}: {other:?}"),
        }
    }

    /// The answer to an exact subscription to `target` in `ws`.
    fn admits(&self, ws: &Path, target: &str) -> Decision {
        let row = stream(ws, target, Decision::Allow, GrantDuration::Always);
        let request = PermissionRequest {
            binding_schema: 1,
            agent_run: None,
            ..requests(&row, self.monitor.session_id()).remove(0)
        };
        self.monitor.store().evaluate_at(&request, None, NOW)
    }

    fn revoke_target(&self, target: &str) -> Result<(), String> {
        self.monitor
            .revoke_assistant_grants(AGENT, target, || 0)
            .error
            .map_or(Ok(()), Err)
    }
}

fn agent() -> Principal {
    Principal::agent(AGENT).unwrap()
}

fn binding(ws: &Path, target: &str) -> ExactBinding {
    ExactBinding {
        agent_run: None,
        actor: agent().into(),
        actor_scope: ActorScope::Workspace,
        trust_origin: "host".into(),
        workspace_root: ws.to_path_buf(),
        target_type: TargetType::HostTool,
        target_id: target.into(),
        resource_scope: ResourceScope::Workspace,
        resource_id: None,
        args_fingerprint: "scope".into(),
        session_id: None,
        package_id: "agents".into(),
        instance_id: Some(0),
        context_id: Some(0),
        call_id: String::new(),
        operation_id: String::new(),
    }
}

fn tool(ws: &Path, target: &str, decision: Decision, source: GrantSource, id: &str) -> GrantRecord {
    let mut row = GrantRecord::from_binding(
        &binding(ws, target),
        decision,
        GrantDuration::Always,
        source,
        &format!("{id}:{target}"),
    );
    row.args_unbound = true;
    row
}

fn stream(ws: &Path, target: &str, decision: Decision, duration: GrantDuration) -> GrantRecord {
    let mut row = GrantRecord::event_stream_allow(
        &agent(),
        ActorScope::User,
        target,
        ws,
        duration,
        GrantSource::User,
        None,
    );
    row.decision = decision;
    row
}

fn durable(rows: &[GrantRecord]) -> Vec<GrantRecord> {
    rows.iter()
        .filter(|row| row.is_durable())
        .cloned()
        .collect()
}

/// Every request a row could answer, inside its run and outside it.
fn requests(row: &GrantRecord, session: &str) -> Vec<PermissionRequest> {
    let run = AgentRunScope {
        id: RUN.into(),
        parent: None,
        requester: RecordOwner::Host("host".into()),
    };
    let mut out = Vec::new();
    for agent_run in [None, Some(run)] {
        for binding_schema in [0, 1] {
            out.push(PermissionRequest {
                agent_run: agent_run.clone(),
                actor_type: row.actor.kind(),
                actor_id: row.actor.id().to_owned(),
                target_type: row.target_type,
                target_id: row.target_id.clone(),
                workspace_root: row.workspace_root.clone(),
                binding_schema,
                actor_scope: row.actor_scope,
                trust_origin: row.trust_origin.clone(),
                resource_scope: row.resource_scope,
                resource_id: row.resource_id.clone(),
                args_fingerprint: row.args_fingerprint.clone(),
                session_id: Some(session.to_owned()),
                package_id: row.package_id.clone(),
                instance_id: row.instance_id,
                context_id: row.context_id,
                call_id: row.bound_operation_id.clone().unwrap_or_default(),
                operation_id: row.bound_operation_id.clone().unwrap_or_default(),
            });
        }
    }
    out
}

/// The exact question the agent asks about a tool outside any run.
fn question(bench: &Bench, target: &str) -> PermissionRequest {
    PermissionRequest::exact(&binding(&bench.ws, target))
}

/// What the live rows admit and `reference` does not.
fn admitted_beyond(bench: &Bench, live: &[GrantRecord], reference: &[GrantRecord]) -> Vec<String> {
    let now = bench.monitor.now_secs();
    let store = |rows: &[GrantRecord]| {
        let mut store = GrantStore::default();
        *store.records_mut() = rows.to_vec();
        store
    };
    let (live_store, reference_store) = (store(live), store(reference));
    let mut beyond = Vec::new();
    for row in live.iter().chain(reference) {
        for request in requests(row, bench.monitor.session_id()) {
            if live_store.evaluate_at(&request, None, now) == Decision::Allow
                && reference_store.evaluate_at(&request, None, now) != Decision::Allow
            {
                beyond.push(format!("{} run={:?}", row.target_id, request.agent_run));
            }
        }
        if row.actor.kind() == ActorType::Plugin && row.target_type == TargetType::Capability {
            let launches = |rows: &[GrantRecord]| {
                stored_capability_decision(
                    rows,
                    row.actor.id(),
                    &row.package_id,
                    row.workspace_root.as_deref().unwrap(),
                    &row.target_id,
                    now,
                )
                .map_or(
                    !declared_capability_needs_click(&row.target_id),
                    |decision| decision == Decision::Allow,
                )
            };
            if launches(live) && !launches(reference) {
                beyond.push(format!("{} at launch", row.target_id));
            }
        }
    }
    beyond
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Class {
    /// Nothing changes live.
    Widening,
    /// The change stays live, unsaved.
    Narrowing,
    /// What it takes away is live, unsaved; a block it would clear stands.
    Split,
    /// No durable row changes.
    Ephemeral,
}

/// `error` is the text the caller gets, or `None` for a mutation that logs.
type Case = (
    &'static str,
    Class,
    Option<&'static str>,
    fn(&Bench) -> Result<(), String>,
);

const NOT_SAVED: Option<&str> = Some("not saved");
const STANDS: Option<&str> = Some("still stands");
const COMES_BACK: Option<&str> = Some("could not be saved");

fn cases() -> Vec<Case> {
    use Class::*;
    vec![
        ("capability: new allow", Widening, NOT_SAVED, |b| {
            b.capability("clipboard.write", Decision::Allow)
        }),
        ("capability: deny to allow", Widening, NOT_SAVED, |b| {
            b.capability("net.http", Decision::Allow)
        }),
        ("capability: ask to allow", Widening, NOT_SAVED, |b| {
            b.capability("fs.read", Decision::Allow)
        }),
        ("capability: deny to ask", Widening, NOT_SAVED, |b| {
            b.capability("net.http", Decision::Ask)
        }),
        ("capability: allow to deny", Narrowing, COMES_BACK, |b| {
            b.capability("timer", Decision::Deny)
        }),
        ("capability: allow to ask", Narrowing, COMES_BACK, |b| {
            b.capability("timer", Decision::Ask)
        }),
        ("capability: ask to deny", Narrowing, COMES_BACK, |b| {
            b.capability("fs.read", Decision::Deny)
        }),
        ("capability: new ask", Narrowing, COMES_BACK, |b| {
            b.capability("clipboard.write", Decision::Ask)
        }),
        ("capability: new deny", Narrowing, COMES_BACK, |b| {
            b.capability("clipboard.write", Decision::Deny)
        }),
        ("manifest mint", Widening, NOT_SAVED, |b| {
            let (_, _, mint) = b.monitor.plan_wasm_sets(
                &PluginInstance::new("minted", None),
                "",
                &b.ws,
                &["timer".to_owned()].into(),
            );
            b.monitor.commit_capability_mint(mint)
        }),
        ("remembered capability", Widening, NOT_SAVED, |b| {
            b.monitor
                .remember_plugin_capability("probe", "", &b.ws, "net.http", Some("*".into()))
                .map(|_| ())
        }),
        ("assistant: new allow", Widening, NOT_SAVED, |b| {
            b.assistant("app::new", Decision::Allow)
        }),
        ("assistant: deny to allow", Widening, NOT_SAVED, |b| {
            b.assistant("app::blocked", Decision::Allow)
        }),
        ("assistant: allow to deny", Narrowing, COMES_BACK, |b| {
            b.assistant("app::open", Decision::Deny)
        }),
        ("assistant: live session", Ephemeral, None, |b| {
            b.assistant_in(&b.ws, "app::new", Decision::Allow, GrantDuration::Session)
        }),
        ("assistant revoke: two workspaces", Split, STANDS, |b| {
            b.revoke_target("app::mixed")
        }),
        ("assistant revoke: two resources", Split, STANDS, |b| {
            b.revoke_target("mixed.tool")
        }),
        ("revoke: one id, two workspaces", Split, STANDS, |b| {
            b.monitor.revoke_grant_id("cap:probe:shared").map(|_| ())
        }),
        ("finished run", Split, None, |b| {
            b.monitor.revoke_run_grants(RUN);
            Ok(())
        }),
        ("assistant revoke: allow", Narrowing, COMES_BACK, |b| {
            b.revoke_target("app::open")
        }),
        ("assistant revoke: deny", Widening, NOT_SAVED, |b| {
            b.revoke_target("app::blocked")
        }),
        ("assistant revoke: deny over allow", Split, STANDS, |b| {
            b.revoke_target("hidden.tool")
        }),
        ("assistant revoke: session", Ephemeral, None, |b| {
            b.revoke_target("session.tool")
        }),
        ("events: always", Widening, NOT_SAVED, |b| {
            b.events(&["app::new"], GrantDuration::Always)
        }),
        ("events: always, several", Widening, NOT_SAVED, |b| {
            b.events(&["app::new", "app::open"], GrantDuration::Always)
        }),
        ("events: session", Ephemeral, None, |b| {
            b.events(&["app::new"], GrantDuration::Session)
        }),
        ("events: session over a deny", Widening, NOT_SAVED, |b| {
            b.events(&["app::blocked"], GrantDuration::Session)
        }),
        ("delegation: new", Widening, None, |b| {
            b.delegate("new.tool", GrantDuration::Always);
            Ok(())
        }),
        ("delegation: over a deny", Widening, None, |b| {
            b.delegate("hidden.tool", GrantDuration::Always);
            Ok(())
        }),
        ("delegation: session over a deny", Widening, None, |b| {
            b.delegate("hidden.tool", GrantDuration::Session);
            Ok(())
        }),
        ("delegation: soft", Widening, None, |b| {
            b.delegate_for("new.tool", GrantDuration::Always, GrantKind::Soft, None);
            Ok(())
        }),
        ("delegation: for a run", Widening, None, |b| {
            b.delegate_for(
                "new.tool",
                GrantDuration::Always,
                GrantKind::Hard,
                Some(RUN),
            );
            Ok(())
        }),
        ("delegation: session", Ephemeral, None, |b| {
            b.delegate("new.tool", GrantDuration::Session);
            Ok(())
        }),
        ("approve: always", Widening, NOT_SAVED, |b| {
            b.monitor
                .approve_pending(&b.pending, ApprovalChoice::Always)
        }),
        ("approve: session", Ephemeral, None, |b| {
            b.monitor
                .approve_pending(&b.pending, ApprovalChoice::Session)
        }),
        ("approve: once", Ephemeral, None, |b| {
            b.monitor.approve_pending(&b.pending, ApprovalChoice::Once)
        }),
        ("approve: this tool", Ephemeral, None, |b| {
            b.monitor
                .approve_pending(&b.connector, ApprovalChoice::AllowTool)
        }),
        ("approve: deny", Ephemeral, None, |b| {
            b.monitor.approve_pending(&b.pending, ApprovalChoice::Deny)
        }),
        ("approve once, then withdrawn", Ephemeral, None, |b| {
            b.monitor
                .approve_pending(&b.pending, ApprovalChoice::Once)?;
            b.monitor.host_records().withdraw_live_ask(&b.pending)
        }),
        ("approve: deny always", Narrowing, COMES_BACK, |b| {
            b.monitor
                .approve_pending(&b.pending, ApprovalChoice::DenyAlways)
        }),
        ("permissions: allow a denial", Widening, NOT_SAVED, |b| {
            b.mutate("block:hidden.tool", "allow")
        }),
        (
            "permissions: allow a denial once",
            Widening,
            NOT_SAVED,
            |b| b.mutate_for("block:hidden.tool", "allow", ApprovalChoice::Once),
        ),
        (
            "permissions: allow a denial, session",
            Widening,
            NOT_SAVED,
            |b| b.mutate_for("block:hidden.tool", "allow", ApprovalChoice::Session),
        ),
        ("permissions: reset a denial", Widening, NOT_SAVED, |b| {
            b.mutate("block:hidden.tool", "reset")
        }),
        ("permissions: revoke an ask", Widening, NOT_SAVED, |b| {
            b.mutate("block:asking.tool", "revoke")
        }),
        ("permissions: revoke an allow", Narrowing, COMES_BACK, |b| {
            b.mutate("cap:probe:timer", "revoke")
        }),
        (
            "permissions: revoke a session allow",
            Ephemeral,
            None,
            |b| b.mutate("s:session.tool", "revoke"),
        ),
        ("soft expiry", Narrowing, None, |b| {
            b.monitor.set_now_for_test(NOW + 61);
            assert_eq!(b.monitor.expire_soft_grants(), 1);
            Ok(())
        }),
        ("run-only grant", Ephemeral, None, |b| {
            b.monitor
                .record_run_only_grant(&b.ws, AGENT, RUN, "new.tool", None)
                .map(|_| ())
        }),
        ("pane session grant", Ephemeral, None, |b| {
            b.monitor
                .record_pane_session_grant(&b.ws, &b.pane, "new.tool")
                .map(|_| ())
        }),
        ("child lifecycle", Ephemeral, None, |b| {
            b.monitor.record_child_lifecycle_allow(&b.pane, 9, &b.ws);
            Ok(())
        }),
        ("retired pane", Ephemeral, None, |b| {
            b.monitor.retire_pane(&b.pane);
            Ok(())
        }),
        ("claimed once", Ephemeral, None, |b| {
            let request = question(b, "once.tool");
            let claimed = b.monitor.admit_questions(vec![request], None);
            assert!(claimed.is_ok_and(|rows| rows[0].1 == "once:once.tool"));
            Ok(())
        }),
        ("allowed once at consent", Ephemeral, None, |b| {
            let request = question(b, "new.tool");
            let admitted =
                b.monitor
                    .admit_questions_allowed_once(vec![request], None, &|request| {
                        let mut row = tool(
                            &b.ws,
                            &request.target_id,
                            Decision::Allow,
                            GrantSource::Session,
                            "consent",
                        );
                        row.duration = GrantDuration::Once;
                        row
                    });
            assert!(admitted.is_ok());
            Ok(())
        }),
        ("consumed once", Ephemeral, None, |b| {
            b.monitor.consume_once("once:once.tool", Some("use-1"));
            Ok(())
        }),
    ]
}

#[test]
fn a_failed_save_leaves_live_authority_within_the_last_seal() {
    for (name, class, text, run) in cases() {
        let bench = Bench::new();
        let before = bench.rows();
        bench.fail_saves();
        let result = run(&bench);
        let after = bench.rows();

        match (text, &result) {
            (None, Ok(())) => {}
            (Some(text), Err(error)) => assert!(error.contains(text), "{name}: {error}"),
            other => panic!("{name}: {other:?}"),
        }
        match class {
            Class::Widening => assert_eq!(after, before, "{name}: nothing changes live"),
            Class::Narrowing => {
                assert_ne!(durable(&after), durable(&before), "{name}: stays live")
            }
            Class::Split => {
                assert!(after.len() < before.len(), "{name}: part is live");
                let blocks = |rows: &[GrantRecord]| -> Vec<GrantRecord> {
                    durable(rows)
                        .into_iter()
                        .filter(|row| row.decision != Decision::Allow)
                        .collect()
                };
                assert_eq!(blocks(&after), blocks(&before), "{name}: blocks stand");
            }
            Class::Ephemeral => {
                assert_eq!(durable(&after), durable(&before), "{name}: no durable row")
            }
        }
        assert_eq!(
            bench.monitor.store().unsaved,
            matches!(class, Class::Narrowing | Class::Split),
            "{name}: dirty"
        );

        bench.allow_saves();
        let sealed = bench.on_disk();
        assert_eq!(sealed, durable(&before), "{name}: the last seal");
        let mut reference = sealed;
        reference.extend(after.iter().filter(|row| !row.is_durable()).cloned());
        let beyond = admitted_beyond(&bench, &after, &reference);
        assert!(
            beyond.is_empty(),
            "{name}: admits beyond the seal: {beyond:?}"
        );

        // The next save of anything makes the disk match the live rows.
        bench
            .capability("media.play", Decision::Allow)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(bench.on_disk(), durable(&bench.rows()), "{name}: retried");
        assert!(!bench.monitor.store().unsaved, "{name}: clean");
    }
}

/// With saves working, every mutation leaves the disk holding exactly the
/// live durable rows.
#[test]
fn a_saved_mutation_leaves_the_disk_matching() {
    for (name, class, _, run) in cases() {
        let bench = Bench::new();
        let before = bench.rows();
        run(&bench).unwrap_or_else(|error| panic!("{name}: {error}"));
        let live = durable(&bench.rows());
        assert_eq!(
            live != durable(&before),
            class != Class::Ephemeral,
            "{name}: durable change"
        );
        assert_eq!(bench.on_disk(), live, "{name}");
        assert!(!bench.monitor.store().unsaved, "{name}");
    }
}

/// The review's sequence: allowed always in one workspace, denied always in
/// another, saves fail, revoke. The allow goes, the denial stands, and the
/// person is told both.
#[test]
fn a_failed_revoke_drops_the_allow_beside_a_denial_that_stands() {
    let bench = Bench::new();
    let always = GrantDuration::Always;
    bench
        .assistant_in(&bench.ws, "app::both", Decision::Allow, always)
        .unwrap();
    bench
        .assistant_in(&bench.other, "app::both", Decision::Deny, always)
        .unwrap();
    assert_eq!(bench.admits(&bench.ws, "app::both"), Decision::Allow);
    bench.fail_saves();

    let revoke = bench
        .monitor
        .revoke_assistant_grants(AGENT, "app::both", || 1);

    assert_eq!(bench.admits(&bench.ws, "app::both"), Decision::Ask);
    assert_eq!(bench.admits(&bench.other, "app::both"), Decision::Deny);
    assert_eq!(
        (
            revoke.removed,
            revoke.kept,
            revoke.unsubscribed,
            revoke.owed
        ),
        (1, 1, 1, true)
    );
    let error = revoke.error.unwrap();
    assert!(
        error.contains("Revoked what app::both was allowed now")
            && error.contains("may come back after a restart")
            && error.contains("Deny or Ask for it still stands"),
        "{error}"
    );
}

/// The audit log names each part: what went, and what still stands.
#[test]
fn a_failed_revoke_audits_what_happened() {
    for (id, decisions) in [
        ("cap:probe:timer", &["revoked", "revoked_not_saved"][..]),
        (
            "cap:probe:shared",
            &["revoked", "revoked_not_saved", "not_revoked"],
        ),
        ("block:hidden.tool", &["revoked", "not_revoked"]),
        ("s:session.tool", &["revoked"]),
    ] {
        let bench = Bench::new();
        bench.fail_saves();
        let _ = bench.monitor.revoke_grant_id(id);
        let facts: Vec<String> = bench
            .monitor
            .host_records()
            .audit()
            .into_iter()
            .filter(|fact| fact.kind == "revoke" && fact.grant_id == id)
            .map(|fact| fact.decision)
            .collect();
        assert_eq!(facts, decisions, "{id}");
    }
}

/// A change that never went live is not logged as recorded or removed.
#[test]
fn a_withheld_change_is_not_logged_as_applied() {
    let bench = Bench::new();
    bench.fail_saves();
    let logs = crate::testing::test_log::capture();
    bench
        .capability("withheld.cap", Decision::Allow)
        .unwrap_err();
    bench.mutate("block:hidden.tool", "reset").unwrap_err();
    let applied: Vec<String> = logs
        .lines()
        .into_iter()
        .filter(|line| {
            line.contains("grant_store: recorded")
                || line.contains("grant_store: revoke_grant_id removed")
        })
        .collect();
    assert!(applied.is_empty(), "{applied:#?}");
    bench.allow_saves();
    bench.capability("withheld.cap", Decision::Allow).unwrap();
    assert!(logs
        .lines()
        .iter()
        .any(|line| line.contains("grant_store: recorded") && line.contains("withheld.cap")));
}

/// A Keychain reload may take away, never give back: a revoke the disk
/// missed stays revoked, and is still owed to the disk (stint 1288).
#[test]
fn a_keychain_reload_keeps_a_revoke_the_disk_missed() {
    let bench = Bench::new();
    bench.fail_saves();
    bench.revoke_target("app::open").unwrap_err();
    bench.allow_saves();
    let loaded = GrantStore::load_or_default(bench.dir.path()).unwrap();
    bench.monitor.store().replace_loaded(loaded);
    assert_eq!(bench.admits(&bench.ws, "app::open"), Decision::Ask);
    assert!(bench.rows().iter().all(|row| row.target_id != "app::open"));
    assert!(bench.monitor.store().unsaved);
}

/// A real store reloaded against an emptied disk (key rotation, quarantine)
/// loses its durable Allows and keeps every block (stint 1288).
#[test]
fn a_reload_against_an_emptied_disk_keeps_every_block() {
    let bench = Bench::new();
    let blocks: Vec<GrantRecord> = bench
        .rows()
        .into_iter()
        .filter(|row| row.decision != Decision::Allow)
        .collect();
    assert!(blocks.iter().any(GrantRecord::is_durable));
    bench.monitor.reset_grants_for_test().unwrap();
    let rows = bench.rows();
    assert!(
        rows.iter().all(|row| row.decision != Decision::Allow),
        "{rows:#?}"
    );
    for block in &blocks {
        assert!(rows.contains(block), "{} was dropped", block.grant_id);
    }
    assert_eq!(bench.admits(&bench.ws, "app::blocked"), Decision::Deny);
    assert!(bench.monitor.store().unsaved);
}

/// A revoke whose audit row cannot be written still takes the Allow away,
/// live and on disk, and leaves the block beside it standing (stint 1288).
#[test]
fn a_revoke_with_a_failed_audit_drops_the_allow_and_keeps_the_block() {
    let bench = Bench::new();
    bench.monitor.fail_audit(true);
    let error = bench
        .monitor
        .revoke_grant_id("cap:probe:shared")
        .unwrap_err();
    assert!(
        error.contains("Revoked now") && error.contains("denial still stands"),
        "{error}"
    );
    let shared: Vec<Decision> = bench
        .rows()
        .iter()
        .filter(|row| row.grant_id == "cap:probe:shared")
        .map(|row| row.decision)
        .collect();
    assert_eq!(shared, [Decision::Deny]);
    assert_eq!(
        bench
            .on_disk()
            .iter()
            .filter(|row| row.grant_id == "cap:probe:shared")
            .map(|row| row.decision)
            .collect::<Vec<_>>(),
        [Decision::Deny],
        "the Allow is sealed away"
    );
}

/// Clearing a stored denial needs its audit row first; without it the
/// denial stands, live and on disk (stint 1288).
#[test]
fn a_reset_with_a_failed_audit_keeps_a_durable_denial() {
    let bench = Bench::new();
    let hidden = question(&bench, "hidden.tool");
    bench.monitor.fail_audit(true);
    let error = bench.mutate("block:hidden.tool", "reset").unwrap_err();
    assert!(error.contains("denial still stands"), "{error}");
    assert_eq!(
        bench.monitor.store().evaluate_at(&hidden, None, NOW),
        Decision::Deny
    );
    assert_eq!(std::fs::read(bench.grants()).unwrap(), bench.sealed);
    bench.monitor.fail_audit(false);
    bench.mutate("block:hidden.tool", "reset").unwrap();
    assert_eq!(revoke_facts(&bench, "block:hidden.tool"), ["revoked"]);
}

/// The same for a denial that lives only in memory for one pane.
#[test]
fn a_reset_with_a_failed_audit_keeps_a_pane_session_denial() {
    let bench = Bench::new();
    let mut deny = bench
        .rows()
        .into_iter()
        .find(|row| row.target_id == "pane.tool")
        .expect("the pane session grant");
    deny.decision = Decision::Deny;
    deny.grant_id = "pane-deny".into();
    bench
        .monitor
        .seed_grants_for_test([deny.clone()], TestGrantSeed::Live);
    let asks = requests(&deny, bench.monitor.session_id());
    // The strictest answer any request for the row gets.
    let decides = || {
        let store = bench.monitor.store();
        asks.iter()
            .map(|request| store.evaluate_at(request, None, NOW))
            .min_by_key(|decision| decision.permissiveness())
            .unwrap()
    };
    assert_eq!(decides(), Decision::Deny);
    bench.monitor.fail_audit(true);
    assert!(bench.mutate("pane-deny", "reset").is_err());
    assert_eq!(decides(), Decision::Deny);
    assert!(revoke_facts(&bench, "pane-deny").is_empty());
    bench.monitor.fail_audit(false);
    bench.mutate("pane-deny", "reset").unwrap();
    assert_eq!(revoke_facts(&bench, "pane-deny"), ["revoked"]);
    assert_ne!(decides(), Decision::Deny);
}

/// An Assistant revoke and a finished run write their `revoked` row too.
#[test]
fn assistant_and_run_revokes_are_audited() {
    let bench = Bench::new();
    assert!(bench.revoke_target("app::open").is_ok());
    assert_eq!(bench.monitor.revoke_run_grants(RUN), 2);
    let audited: Vec<(String, String)> = bench
        .monitor
        .host_records()
        .audit()
        .into_iter()
        .filter(|fact| fact.kind == "revoke")
        .map(|fact| (fact.resource_id, fact.decision))
        .collect();
    assert_eq!(
        audited,
        [
            ("app::open".to_string(), "revoked".to_string()),
            (RUN.to_string(), "revoked".to_string())
        ]
    );
}

fn revoke_facts(bench: &Bench, id: &str) -> Vec<String> {
    bench
        .monitor
        .host_records()
        .audit()
        .into_iter()
        .filter(|fact| fact.kind == "revoke" && fact.grant_id == id)
        .map(|fact| fact.decision)
        .collect()
}

/// A finished run's allows go at once. Its block, which hides a standing
/// allow, goes only when that is sealed.
#[test]
fn a_finished_run_never_unmasks_an_allow_the_disk_still_blocks() {
    let bench = Bench::new();
    let before = bench.rows();
    bench.fail_saves();
    assert_eq!(bench.monitor.revoke_run_grants(RUN), 1);
    let after = bench.rows();
    let bound: Vec<_> = after
        .iter()
        .filter(|row| row.bound_run() == Some(RUN))
        .map(|row| row.decision)
        .collect();
    assert_eq!(bound, [Decision::Ask]);
    assert!(admitted_beyond(&bench, &after, &before).is_empty());
    bench.allow_saves();
    assert_eq!(bench.monitor.revoke_run_grants(RUN), 1);
    assert_eq!(bench.on_disk(), durable(&bench.rows()));
}

#[test]
fn a_failed_replacement_keeps_the_row_it_would_replace() {
    let bench = Bench::new();
    let old = |bench: &Bench| {
        bench
            .rows()
            .into_iter()
            .find(|row| row.target_id == "app::open")
    };
    let before = old(&bench).expect("the sealed allow");
    bench.fail_saves();
    let error = bench.assistant("app::open", Decision::Allow).unwrap_err();
    assert!(error.contains("grant was not saved"), "{error}");
    assert_eq!(old(&bench), Some(before));
}

/// Asking again for a revoke that is live but unsaved retries the save.
#[test]
fn a_repeated_revoke_retries_the_save() {
    let bench = Bench::new();
    bench.fail_saves();
    assert!(bench.revoke_target("app::open").is_err());
    let again = bench.revoke_target("app::open").unwrap_err();
    assert!(
        again.contains("Nothing stored for app::open is in effect now")
            && again.contains("may come back after a restart"),
        "{again}"
    );
    assert!(bench.monitor.revoke_grant_id("cap:probe:gone").is_err());
    bench.allow_saves();
    bench.revoke_target("app::open").unwrap();
    assert_eq!(bench.on_disk(), durable(&bench.rows()));
    let saved = std::fs::read(bench.grants()).unwrap();
    assert_eq!(bench.monitor.revoke_grant_id("cap:probe:gone"), Ok(false));
    assert_eq!(std::fs::read(bench.grants()).unwrap(), saved);
}

/// A narrowing that fails to save is named in the log, without row contents.
#[test]
fn an_unsaved_narrowing_is_logged_by_mutation() {
    let logs = crate::testing::test_log::capture();
    let bench = Bench::new();
    bench.fail_saves();
    bench.revoke_target("app::open").unwrap_err();
    let lines = logs.lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("revoke_assistant_grants is live but was not saved")),
        "{lines:#?}"
    );
}

#[test]
fn durable_change_classifies_by_what_could_be_admitted() {
    let ws = Path::new("/ws");
    let allow = tool(ws, "t", Decision::Allow, GrantSource::User, "a");
    let ask = tool(ws, "t", Decision::Ask, GrantSource::User, "b");
    let deny = tool(ws, "t", Decision::Deny, GrantSource::User, "c");
    let mut short = deny.clone();
    short.expires_at = Some(NOW);
    let mut other = deny.clone();
    other.target_id = "u".into();
    let mut session = allow.clone();
    session.duration = GrantDuration::Session;
    let coarse = GrantRecord::capability_id("p", ws, "net.http", Decision::Deny, GrantSource::User);
    let mut exact = coarse.clone();
    exact.binding_schema = 1;
    exact.resource_id = Some("api.example".into());
    use DurableChange::*;
    for (live, staged, effect) in [
        (vec![], vec![allow.clone()], Widens),
        (vec![allow.clone()], vec![], Narrows),
        (vec![], vec![deny.clone()], Narrows),
        (vec![deny.clone()], vec![], Widens),
        (vec![ask.clone()], vec![], Widens),
        (vec![allow.clone()], vec![ask.clone()], Narrows),
        (vec![ask.clone()], vec![deny.clone()], Narrows),
        (vec![deny.clone()], vec![ask.clone()], Widens),
        (vec![deny.clone()], vec![short.clone()], Widens),
        (vec![short], vec![deny.clone()], Narrows),
        (vec![deny.clone()], vec![other], Widens),
        (vec![exact.clone()], vec![coarse.clone()], Narrows),
        (vec![coarse], vec![exact], Widens),
        // Mixed: one row goes, another comes.
        (
            vec![allow.clone()],
            vec![
                deny.clone(),
                tool(ws, "v", Decision::Allow, GrantSource::User, "d"),
            ],
            Widens,
        ),
        (vec![allow.clone()], vec![allow.clone(), session], None),
        (vec![allow.clone()], vec![allow], None),
    ] {
        assert_eq!(
            DurableChange::between(&live, &staged),
            effect,
            "{live:#?} -> {staged:#?}"
        );
    }
}

#[test]
fn the_narrowing_part_drops_allows_and_never_a_needed_block() {
    let ws = Path::new("/ws");
    let allow = tool(ws, "t", Decision::Allow, GrantSource::User, "a");
    let deny = tool(ws, "u", Decision::Deny, GrantSource::User, "b");
    let both = [allow.clone(), deny.clone()];
    assert_eq!(narrowed(&both, &[]), [deny.clone()]);
    // A replacement waits whole; an unrelated allow still goes.
    let mut new = deny.clone();
    new.decision = Decision::Allow;
    assert_eq!(narrowed(&both, &[new]), [deny.clone()]);
    let mut wider = allow.clone();
    wider.tool_scoped = true;
    assert_eq!(narrowed(&both, &[wider.clone()]), both);
    // An added block goes live beside a block that stays elsewhere.
    let added = tool(ws, "v", Decision::Deny, GrantSource::User, "c");
    assert_eq!(
        narrowed(&both, std::slice::from_ref(&added)),
        [deny.clone(), added]
    );
    // An ask covered only by a denial that waits stays too.
    let mut ask = deny.clone();
    ask.decision = Decision::Ask;
    let mut exact = deny.clone();
    exact.resource_id = Some("r".into());
    let live = [allow, ask.clone(), exact.clone()];
    assert_eq!(narrowed(&live, &[deny]), [ask, exact]);
}
