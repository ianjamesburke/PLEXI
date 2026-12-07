use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Pi {
    child: Child,
    input: ChildStdin,
    output: Receiver<Value>,
}

impl Pi {
    fn start(root: &Path, extension: &Path, session: Option<&Path>) -> Self {
        let mut command = Command::new("pi");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
            .env("HOME", root)
            .env("PI_OFFLINE", "1")
            .current_dir(root)
            .args(["--mode", "rpc", "--agent-dir"])
            .arg(root.join("agent"))
            .args(["--no-extensions", "-e"])
            .arg(extension)
            .args([
                "--provider",
                "rpc-proof",
                "--model",
                "fixture",
                "--no-builtin-tools",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(session) = session {
            command.arg("--session").arg(session);
        }
        let mut child = command.spawn().expect("start installed Pi 1.7");
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.expect("read Pi RPC stdout");
                let record = serde_json::from_str(&line).expect("Pi stdout is JSONL");
                if sender.send(record).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            output,
        }
    }

    fn send(&mut self, record: Value) {
        eprintln!("pi-rpc stdin {record}");
        writeln!(self.input, "{record}").expect("send Pi RPC command");
    }

    fn wait_for(&self, description: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(10));
        loop {
            let record = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("waiting for Pi {description}: {error}"));
            eprintln!("pi-rpc {record}");
            if matches(&record) {
                return record;
            }
        }
    }

    fn response(&self, id: &str) -> Value {
        let record = self.wait_for(id, |line| line["type"] == "response" && line["id"] == id);
        assert_eq!(record["success"], true, "{record}");
        record["data"].clone()
    }

    fn delta(&self, text: &str) {
        self.wait_for("text_delta", |line| {
            line["type"] == "message_update"
                && line["assistantMessageEvent"]["type"] == "text_delta"
                && line["assistantMessageEvent"]["delta"] == text
        });
    }
}

impl Drop for Pi {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires installed Pi 1.7 on PATH; uses an isolated offline fixture model"]
fn installed_pi_rpc_prompt_stream_abort_resume() {
    let root = tempfile::tempdir().unwrap();
    let extension = root.path().join("proof.ts");
    std::fs::write(
        &extension,
        include_str!("../../tests/fixtures/pi-rpc-provider.ts"),
    )
    .unwrap();
    let mut pi = Pi::start(root.path(), &extension, None);

    pi.send(json!({"id":"prompt","type":"prompt","message":"Remember this first turn"}));
    assert_eq!(pi.response("prompt")["disposition"], "started");
    pi.delta("Pi RPC fixture reply.");
    let completed = pi.wait_for("settled", |line| line["type"] == "agent_settled");
    assert_eq!(completed["aborted"], false);
    pi.send(json!({"id":"state","type":"get_state"}));
    let state = pi.response("state");
    let session = Path::new(state["sessionFile"].as_str().unwrap());
    assert!(session.starts_with(root.path()) && session.is_file());

    pi.send(json!({"id":"interrupted","type":"prompt","message":"wait for abort"}));
    assert_eq!(pi.response("interrupted")["disposition"], "started");
    pi.delta("Waiting for abort.");
    pi.send(json!({"id":"abort","type":"abort"}));
    let mut aborted = false;
    let mut acknowledged = false;
    while !aborted || !acknowledged {
        let line = pi.wait_for("abort completion", |line| {
            line["id"] == "abort" || line["type"] == "agent_settled"
        });
        if line["id"] == "abort" {
            assert_eq!(line["success"], true, "{line}");
            acknowledged = true;
        } else {
            assert_eq!(line["aborted"], true, "{line}");
            aborted = true;
        }
    }
    drop(pi);

    let mut resumed = Pi::start(root.path(), &extension, Some(session));
    resumed.send(json!({"id":"resumed-state","type":"get_state"}));
    let resumed_state = resumed.response("resumed-state");
    assert_eq!(resumed_state["sessionId"], state["sessionId"]);
    assert_eq!(resumed_state["sessionFile"], state["sessionFile"]);
    resumed.send(json!({"id":"history","type":"get_messages"}));
    let messages = resumed.response("history");
    let history = messages["messages"].to_string();
    assert!(history.contains("Remember this first turn"), "{history}");
    assert!(history.contains("Pi RPC fixture reply."), "{history}");

    resumed.send(json!({"id":"confirm","type":"prompt","message":"show confirm"}));
    assert_eq!(resumed.response("confirm")["disposition"], "started");
    let confirm = resumed.wait_for("confirm dialog", |line| {
        line["type"] == "extension_ui_request" && line["method"] == "confirm"
    });
    assert_eq!(confirm["title"], "Run the fixture tool?");
    resumed.send(json!({"type":"extension_ui_response","id":confirm["id"],"confirmed":false}));
    let blocked = resumed.wait_for("refused fixture tool", |line| {
        line["type"] == "tool_execution_end"
    });
    assert_eq!(blocked["isError"], true);
    resumed.wait_for("settled", |line| line["type"] == "agent_settled");

    resumed.send(json!({"id":"select","type":"prompt","message":"show select"}));
    assert_eq!(resumed.response("select")["disposition"], "started");
    let select = resumed.wait_for("select dialog", |line| {
        line["type"] == "extension_ui_request" && line["method"] == "select"
    });
    assert_eq!(select["options"], json!(["Blue", "Green"]));
    resumed.send(json!({"type":"extension_ui_response","id":select["id"],"value":"Green"}));
    let selected = resumed.wait_for("selection result", |line| {
        line["type"] == "tool_execution_end"
    });
    assert_eq!(selected["result"]["content"][0]["text"], "Green");
    resumed.wait_for("settled", |line| line["type"] == "agent_settled");
}

#[test]
fn default_assistant_overlay_uses_the_covered_terminals_authority_slot() {
    let _experiments =
        crate::release::set_test_experiments(&[crate::release::ReleaseFeature::Assistant]);
    let mut harness = crate::testing::HostHarness::new();
    let terminal = harness.add_focused_terminal();
    let authority = harness
        .app
        .pane_authority(terminal)
        .expect("terminal grant");
    harness.app.open_assistant_pane();

    let context_id = harness.app.windows[0].context_id;
    let (assistant, _) = harness
        .app
        .find_view_pane_by_type("assistant", Some(context_id))
        .expect("opened the Assistant");
    assert_eq!(assistant, terminal);
    let lookup = harness
        .app
        .pane_authority(assistant)
        .expect("grant at overlay's id");
    assert!(std::sync::Arc::ptr_eq(&authority, &lookup));
}
