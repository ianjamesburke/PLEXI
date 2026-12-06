//! `plexi file open <path>` and its shorthand `plexi open <path>`.
//!
//! Both spellings build the same `HostRequest::FileOpen`: the path exactly as
//! typed and this process's working directory. The host identifies the
//! caller from the kernel, then resolves, classifies, places and answers
//! (`src/app/file_open.rs`).

use super::args::FileOpenArgs;
use super::reply::OutputMode;
use plexi_protocol::HostRequest;
use std::io::IsTerminal;

/// The request never reached Plexi, so nothing was opened. The pane `open`
/// shim then hands its arguments to the OS opener.
pub(crate) const EXIT_UNREACHABLE: i32 = 3;
/// The request reached Plexi but no answer came back. Plexi may still open
/// it, so the shim reports this instead of opening it a second time.
pub(crate) const EXIT_NO_REPLY: i32 = 5;
/// `--pane-only` found no Plexi pane for the target (`not_pane_handled`).
pub(crate) const EXIT_NOT_PANE_HANDLED: i32 = 4;
/// Set by the pane `open` shim on the `plexi open` it runs.
pub(crate) const SHIM_ENV: &str = "PLEXI_OPEN_SHIM";

/// The request both spellings send. `response_file` is filled in by the
/// transport.
fn file_open_request(
    args: &FileOpenArgs,
    from_pane_id: Option<u64>,
    cwd: Option<String>,
) -> HostRequest {
    HostRequest::FileOpen {
        path: args.path.clone(),
        cwd,
        from_pane_id,
        placement: args.placement(),
        no_focus: args.no_focus,
        create: args.create,
        pane_only: args.pane_only,
        response_file: String::new(),
    }
}

/// What to print and the exit code for one host reply.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    stdout: Option<String>,
    stderr: Option<String>,
    exit_code: i32,
}

fn outcome(reply: super::reply::HostReply, mode: OutputMode) -> Outcome {
    use super::reply::HostReply;
    let reply = match reply {
        HostReply::Payload(reply) => reply,
        HostReply::Refused(refusal) => {
            let exit_code = match refusal.code.as_deref() {
                Some("not_pane_handled") => EXIT_NOT_PANE_HANDLED,
                _ => 1,
            };
            return Outcome {
                stdout: mode.is_json().then(|| refusal.json_body().to_owned()),
                stderr: Some(refusal.stderr_line()),
                exit_code,
            };
        }
        HostReply::Transport(error) => {
            return Outcome {
                stdout: None,
                stderr: Some(format!("error: {error}")),
                exit_code: EXIT_NO_REPLY,
            }
        }
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&reply) else {
        return Outcome {
            stdout: None,
            stderr: Some(format!("error: unreadable file open reply: {reply}")),
            exit_code: 1,
        };
    };
    let printed_json = mode.is_json().then(|| value.to_string());
    let pane_id = value.get("pane_id").and_then(serde_json::Value::as_u64);
    Outcome {
        stdout: printed_json.or_else(|| pane_id.map(|id| id.to_string())),
        stderr: pane_id
            .is_none()
            .then(|| "opened with the system default application".to_string())
            .filter(|_| !mode.is_json()),
        exit_code: 0,
    }
}

pub fn file_open_cli(args: &FileOpenArgs, from_pane_id: Option<u64>, mode: OutputMode) -> i32 {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => match cwd.into_os_string().into_string() {
            Ok(cwd) => Some(cwd),
            Err(raw) => return print_outcome(&unrepresentable_cwd(&raw, mode)),
        },
        Err(error) => {
            log::warn!("file_open:cli: current directory unreadable: {error}");
            None
        }
    };
    let reply = match send_open(args, from_pane_id, cwd.clone()) {
        Ok(reply) => reply,
        Err(code) => return code,
    };
    let reply = match reply {
        super::reply::HostReply::Refused(refusal)
            if offers_create(args, &refusal, interactive())
                && confirm_create(
                    &args.path,
                    &mut std::io::stdin().lock(),
                    &mut std::io::stderr().lock(),
                ) =>
        {
            log::info!("file_open:cli: path={:?} create confirmed", args.path);
            let create = FileOpenArgs {
                create: true,
                ..args.clone()
            };
            match send_open(&create, from_pane_id, cwd) {
                Ok(reply) => reply,
                Err(code) => return code,
            }
        }
        reply => reply,
    };
    print_outcome(&outcome(reply, mode))
}

fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Whether a refusal is worth a "Create it?" question: the host said the
/// file is missing and creating it would work, a person is at the terminal,
/// `--create` was not already tried, and `--pane-only` (which never creates)
/// was not given.
fn offers_create(args: &FileOpenArgs, refusal: &super::reply::Refusal, interactive: bool) -> bool {
    interactive
        && !args.create
        && !args.pane_only
        && refusal.code.as_deref() == Some("not_found")
        && refusal.fields["can_create"] == true
}

/// Send one `file.open` request and decode the host's reply.
fn send_open(
    args: &FileOpenArgs,
    from_pane_id: Option<u64>,
    cwd: Option<String>,
) -> Result<super::reply::HostReply, i32> {
    let request = file_open_request(args, from_pane_id, cwd);
    let payload = match serde_json::to_value(&request) {
        Ok(payload) => payload,
        Err(error) => {
            eprintln!("error: internal: file open request did not serialize: {error}");
            return Err(1);
        }
    };
    log::info!(
        "file_open:cli: path={:?} from={from_pane_id:?} placement={:?} no_focus={} create={} \
         pane_only={} via_shim={}",
        args.path,
        args.placement(),
        args.no_focus,
        args.create,
        args.pane_only,
        std::env::var_os(SHIM_ENV).is_some()
    );
    // The request was not delivered (no socket, connect or write failure).
    super::request_reply(
        payload,
        "file-open-response",
        "file open",
        crate::rpc::DEFAULT_TIMEOUT,
    )
    .map_err(|_| EXIT_UNREACHABLE)
}

/// Ask whether to create the missing `path`. Enter and `y`/`yes` accept; any
/// other answer, or the input ending, declines.
fn confirm_create(
    path: &str,
    input: &mut impl std::io::BufRead,
    prompt: &mut impl std::io::Write,
) -> bool {
    if let Err(error) =
        write!(prompt, "{path} does not exist. Create it? [Y/n] ").and_then(|()| prompt.flush())
    {
        log::warn!("file_open:cli: create prompt not written: {error}");
        return false;
    }
    let mut answer = String::new();
    match input.read_line(&mut answer) {
        Ok(0) => false,
        Ok(_) => matches!(
            answer.trim().to_ascii_lowercase().as_str(),
            "" | "y" | "yes"
        ),
        Err(error) => {
            log::warn!("file_open:cli: create answer unreadable: {error}");
            false
        }
    }
}

fn print_outcome(outcome: &Outcome) -> i32 {
    if let Some(line) = &outcome.stderr {
        eprintln!("{line}");
    }
    if let Some(line) = &outcome.stdout {
        println!("{line}");
    }
    outcome.exit_code
}

/// The refusal when this process's working directory has no exact UTF-8
/// form: a lossy spelling could resolve PATH against another folder. It is
/// the host's refusal shape, so `--json` callers branch on `error_code`.
fn unrepresentable_cwd(raw: &std::ffi::OsStr, mode: OutputMode) -> Outcome {
    let error = format!(
        "the current directory {raw:?} is not valid UTF-8, so it cannot be sent exactly; \
         pass an absolute PATH from a UTF-8 directory"
    );
    let reply = serde_json::json!({"error": error, "error_code": "unrepresentable_path"});
    outcome(super::reply::HostReply::decode(Ok(reply.to_string())), mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::{Cli, Commands, FileCmd};
    use clap::Parser;

    fn parse(argv: &[&str]) -> Result<FileOpenArgs, clap::Error> {
        let cli = Cli::try_parse_from(argv)?;
        Ok(match cli.command {
            Some(Commands::Open(args))
            | Some(Commands::File {
                cmd: FileCmd::Open(args),
            }) => args,
            _ => panic!("{argv:?} is not a file open"),
        })
    }

    fn wire(args: &FileOpenArgs) -> serde_json::Value {
        serde_json::to_value(file_open_request(args, Some(7), Some("/work".into()))).unwrap()
    }

    #[test]
    fn both_spellings_send_the_same_request() {
        for flags in [
            vec![],
            vec!["--down", "--no-focus"],
            vec!["--split", "tab"],
            vec!["--window"],
        ] {
            let short: Vec<&str> = ["plexi", "open", "README.md"]
                .into_iter()
                .chain(flags.iter().copied())
                .collect();
            let long: Vec<&str> = ["plexi", "file", "open", "README.md"]
                .into_iter()
                .chain(flags.iter().copied())
                .collect();
            let (short, long) = (parse(&short).unwrap(), parse(&long).unwrap());
            assert_eq!(short, long);
            assert_eq!(wire(&short), wire(&long));
        }
        let request = wire(&parse(&["plexi", "open", "README.md", "-d"]).unwrap());
        assert_eq!(
            request,
            serde_json::json!({
                "type": "file_open",
                "path": "README.md",
                "cwd": "/work",
                "from_pane_id": 7,
                "placement": "down",
                "response_file": "",
            })
        );
    }

    #[test]
    fn create_flag_is_on_the_wire_only_when_set_and_matches_across_spellings() {
        let short = parse(&["plexi", "open", "--create", "new.md"]).unwrap();
        let long = parse(&["plexi", "file", "open", "--create", "new.md"]).unwrap();
        assert_eq!(short, long);
        assert_eq!(wire(&short), wire(&long));
        assert_eq!(wire(&short)["create"], true);
        assert!(wire(&parse(&["plexi", "open", "new.md"]).unwrap())
            .get("create")
            .is_none());
    }

    #[test]
    fn only_a_creatable_not_found_at_a_terminal_is_offered_creation() {
        use super::super::reply::HostReply;
        let refusal = |body: &str| match HostReply::decode(Ok(body.to_owned())) {
            HostReply::Refused(refusal) => refusal,
            other => panic!("{other:?}"),
        };
        let creatable = refusal(
            r#"{"error":"/w/x does not exist","error_code":"not_found","can_create":true}"#,
        );
        let missing_parent = refusal(r#"{"error":"/w/d does not exist","error_code":"not_found"}"#);
        let outside = refusal(r#"{"error":"x","error_code":"outside_authority"}"#);
        let plain = parse(&["plexi", "open", "x"]).unwrap();
        let flagged = parse(&["plexi", "open", "--create", "x"]).unwrap();
        assert!(offers_create(&plain, &creatable, true));
        assert!(!offers_create(&plain, &creatable, false), "no terminal");
        assert!(!offers_create(&flagged, &creatable, true), "already tried");
        assert!(!offers_create(&plain, &missing_parent, true));
        assert!(!offers_create(&plain, &outside, true));
        let pane_only = parse(&["plexi", "open", "--pane-only", "x"]).unwrap();
        assert!(
            !offers_create(&pane_only, &creatable, true),
            "pane-only never creates"
        );
    }

    #[test]
    fn the_create_prompt_defaults_to_yes() {
        let ask = |answer: &str| {
            let mut shown = Vec::new();
            let accepted = confirm_create("poop.md", &mut answer.as_bytes(), &mut shown);
            assert_eq!(
                String::from_utf8(shown).unwrap(),
                "poop.md does not exist. Create it? [Y/n] "
            );
            accepted
        };
        for yes in ["\n", "y\n", "Y\n", "yes\n"] {
            assert!(ask(yes), "{yes:?} accepts");
        }
        for no in ["n\n", "no\n", "maybe\n", ""] {
            assert!(!ask(no), "{no:?} declines");
        }
    }

    #[test]
    fn a_non_tty_not_found_is_not_prompted_and_not_retried() {
        use std::io::{BufRead, BufReader};
        let env = crate::cli::test_env::socket_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("open.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        env.set(&socket);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let payload: serde_json::Value = serde_json::from_str(&line).unwrap();
            crate::cli::test_env::hold_reply_stream(&payload, stream);
            let file = payload["response_file"].as_str().unwrap().to_string();
            assert!(crate::rpc::write_response(
                &file,
                br#"{"error":"/w/new.md does not exist","error_code":"not_found"}"#
            ));
            payload
        });
        let args = parse(&["plexi", "open", "new.md"]).unwrap();
        // Test stdio is piped, so there is no prompt: the refusal is final.
        assert_eq!(file_open_cli(&args, None, OutputMode::Json), 1);
        let payload = server.join().unwrap();
        assert!(payload.get("create").is_none(), "{payload}");
    }

    #[test]
    fn the_path_is_sent_literally() {
        assert_eq!(parse(&["plexi", "open", "git"]).unwrap().path, "git");
        assert_eq!(
            parse(&["plexi", "open", "--", "-notes.txt"]).unwrap().path,
            "-notes.txt"
        );
        assert!(parse(&["plexi", "open", "-notes.txt"]).is_err());
        assert!(parse(&["plexi", "open", "a", "--left", "--tab"]).is_err());
        assert!(parse(&["plexi", "open", "a", "--left", "--split", "up"]).is_err());
        assert_eq!(parse(&["plexi", "open", "a"]).unwrap().placement(), None);
    }

    #[test]
    fn plain_output_is_the_pane_id_and_json_is_the_receipt() {
        let receipt = r#"{"status":"opened","path":"/w/justfile","handler":"text-editor","matched_by":"content","context_id":4,"pane_id":27,"placement":"right","focused":true}"#;
        assert_eq!(
            outcome(
                super::super::reply::HostReply::decode(Ok(receipt.to_owned())),
                OutputMode::Text
            ),
            Outcome {
                stdout: Some("27".into()),
                stderr: None,
                exit_code: 0
            }
        );
        let json = outcome(
            super::super::reply::HostReply::decode(Ok(receipt.to_owned())),
            OutputMode::Json,
        );
        assert_eq!(json.exit_code, 0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(json.stdout.as_deref().unwrap()).unwrap(),
            serde_json::from_str::<serde_json::Value>(receipt).unwrap()
        );

        let refusal = r#"{"error":"/w/x does not exist","error_code":"not_found"}"#;
        assert_eq!(
            outcome(
                super::super::reply::HostReply::decode(Ok(refusal.to_owned())),
                OutputMode::Text
            ),
            Outcome {
                stdout: None,
                stderr: Some("error: not_found: /w/x does not exist".into()),
                exit_code: 1
            }
        );
        let json = outcome(
            super::super::reply::HostReply::decode(Ok(refusal.to_owned())),
            OutputMode::Json,
        );
        assert_eq!(json.exit_code, 1);
        assert!(json
            .stdout
            .unwrap()
            .contains("\"error_code\":\"not_found\""));
    }

    #[test]
    fn the_cli_sends_its_cwd_and_prints_the_host_receipt() {
        use std::io::{BufRead, BufReader};
        let env = crate::cli::test_env::socket_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("open.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        env.set(&socket);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let payload: serde_json::Value = serde_json::from_str(&line).unwrap();
            crate::cli::test_env::hold_reply_stream(&payload, stream);
            let file = payload["response_file"].as_str().unwrap().to_string();
            assert!(crate::rpc::write_response(
                &file,
                br#"{"status":"opened","pane_id":5}"#
            ));
            payload
        });
        let args = parse(&["plexi", "open", "notes/today.md"]).unwrap();
        assert_eq!(file_open_cli(&args, None, OutputMode::Text), 0);
        let payload = server.join().unwrap();
        assert_eq!(payload["type"], "file_open");
        assert_eq!(payload["path"], "notes/today.md");
        assert_eq!(
            payload["cwd"],
            std::env::current_dir().unwrap().display().to_string()
        );
    }

    #[test]
    fn a_non_utf8_cwd_is_a_typed_refusal_and_json_on_stdout() {
        use std::os::unix::ffi::OsStrExt;
        let raw = std::ffi::OsStr::from_bytes(b"/tmp/caf\xe9");
        let json = unrepresentable_cwd(raw, OutputMode::Json);
        assert_eq!(json.exit_code, 1);
        let reply: serde_json::Value =
            serde_json::from_str(json.stdout.as_deref().expect("json on stdout")).unwrap();
        assert_eq!(reply["error_code"], "unrepresentable_path");
        let plain = unrepresentable_cwd(raw, OutputMode::Text);
        assert_eq!((plain.stdout, plain.exit_code), (None, 1));
        assert!(plain.stderr.unwrap().contains("unrepresentable_path"));
    }

    #[test]
    fn not_pane_handled_and_unreachable_have_their_own_exit_codes() {
        use super::super::reply::HostReply;
        let declined = r#"{"error":"/w/a.pdf has no Plexi pane","error_code":"not_pane_handled"}"#;
        let declined = outcome(HostReply::decode(Ok(declined.to_owned())), OutputMode::Text);
        assert_eq!(declined.exit_code, EXIT_NOT_PANE_HANDLED);
        // Delivered but unanswered: Plexi may still open it, so no fallback.
        for error in [
            crate::rpc::PollError::Closed,
            crate::rpc::PollError::TimedOut,
        ] {
            let unanswered = outcome(HostReply::Transport(error), OutputMode::Text);
            assert_eq!(unanswered.exit_code, EXIT_NO_REPLY);
        }

        let env = crate::cli::test_env::socket_env_guard();
        let dir = tempfile::tempdir().unwrap();
        env.set(&dir.path().join("nobody-listens.sock"));
        let args = parse(&["plexi", "open", "--pane-only", "README.md"]).unwrap();
        assert!(args.pane_only);
        assert_eq!(wire(&args)["pane_only"], true);
        assert_eq!(
            file_open_cli(&args, None, OutputMode::Text),
            EXIT_UNREACHABLE
        );
    }
}
