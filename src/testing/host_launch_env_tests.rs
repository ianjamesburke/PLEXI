//! A host launched from a pane never hands that pane's environment to the
//! panes it opens (stint 1682). Asserted on real child environments.
use super::HostHarness;
use plexi_protocol::HostRequest;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

const HOST_ROLE: &str = "PLEXI_TEST_1682_HOST_ROLE";
const SECRET: &str = "STRIPE_KEY_1682";

/// A shell that records its whole environment at `<out>/<label>`.
fn recording_shell(
    out: &Path,
    label: &str,
) -> (PathBuf, crate::host::shell::TestShellOverrideGuard) {
    use std::os::unix::fs::PermissionsExt as _;
    let script = out.join(format!("{label}-shell.sh"));
    let record = out.join(label);
    let path = record.display();
    std::fs::write(
        &script,
        format!("#!/bin/sh\n/usr/bin/env > '{path}.tmp' && /bin/mv '{path}.tmp' '{path}'\nexec /bin/cat > /dev/null\n"),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let guard = crate::host::shell::set_test_shell_override(script.to_string_lossy());
    (record, guard)
}

fn wait_for(h: &mut HostHarness, record: &Path) {
    let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(20));
    while !record.exists() {
        assert!(Instant::now() < deadline, "no environment at {record:?}");
        h.run_frames(1);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The nested host: opens a terminal in another context and an agent pane.
fn play_host(out: &Path) {
    let mut h = HostHarness::new();
    h.add_test_pane();

    let (terminal, shell) = recording_shell(out, "terminal");
    h.app
        .new_context(crate::broker::pane_authority::GrantSource::DesktopInput);
    wait_for(&mut h, &terminal);
    drop(shell);

    let (agent, _shell) = recording_shell(out, "agent");
    h.inject_ipc(HostRequest::SpawnPane {
        type_id: "terminal".into(),
        layout: Some("split_h".into()),
        args: vec![],
        from_pane_id: None,
        request_id: None,
        response_file: None,
        ephemeral: false,
        cwd: Some(out.to_string_lossy().into_owned()),
        no_focus: false,
        path: None,
        workspace_root: None,
        target_context: None,
        context_name: None,
        name: Some("agent".into()),
        agent_cmd: Some("sleep 30".into()),
        boot_timeout_secs: None,
        worktree: None,
        result_schema: None,
    });
    wait_for(&mut h, &agent);
}

/// This process plays pane A. It launches this test again as the new host,
/// with the environment `host start` and an in-pane `host restart` build.
#[test]
#[ignore = "requires-pty"]
fn host_launched_from_a_pane_gives_its_panes_none_of_that_panes_secrets() {
    const TEST: &str = "testing::host_launch_env_tests::host_launched_from_a_pane_gives_its_panes_none_of_that_panes_secrets";
    if let Some(out) = std::env::var_os(HOST_ROLE) {
        return play_host(Path::new(&out));
    }

    let value = format!("sentinel-{}", uuid::Uuid::new_v4().simple());
    let home = tempfile::tempdir().unwrap();
    let mut pane: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(key, _)| key != "HOME")
        .collect();
    pane.push(("HOME".into(), home.path().into()));
    for (key, value) in [
        (SECRET.to_string(), value.clone()),
        ("PLEXI_UNKNOWN_1682".to_string(), value.clone()),
        ("PLEXI_TERMINAL_ENV_NAMES".to_string(), SECRET.to_string()),
        (format!("PLEXI_TERMINAL_ENV_VALUE_{SECRET}"), value.clone()),
    ] {
        pane.push((key.into(), value.into()));
    }

    let mut leaked = Vec::new();
    for route in ["start", "restart"] {
        let launching = match route {
            "start" => pane.clone(),
            _ => crate::cli::host::restart_coordinator_env(pane.clone(), None),
        };
        let host_env = crate::cli::host::host_child_env(launching, None, false, false);
        let out = tempfile::tempdir().unwrap();
        let log = out.path().join("host.log");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                TEST,
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env_clear()
            .envs(host_env)
            .env(HOST_ROLE, out.path())
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(&log).unwrap())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "host {route}: {}",
            std::fs::read_to_string(&log).unwrap()
        );
        for label in ["terminal", "agent"] {
            let env = std::fs::read_to_string(out.path().join(label)).unwrap();
            assert!(env.contains("\nPLEXI_PANE_ID="), "{label} recorded no pane");
            // Names only: a failure must not print an environment.
            leaked.extend(
                env.lines()
                    .filter(|line| line.contains(&value) || line.contains(SECRET))
                    .filter_map(|line| line.split('=').next())
                    .map(|name| format!("{route}/{label}: {name}")),
            );
        }
    }
    assert!(leaked.is_empty(), "{leaked:#?}");
}

/// A zsh pane's `ZDOTDIR` and locale are Plexi's. A host launched from one
/// still probes the person's own startup files, as a Dock launch does.
#[test]
fn host_launched_from_a_zsh_pane_adopts_the_persons_startup_files() {
    const TEST: &str = "testing::host_launch_env_tests::host_launched_from_a_zsh_pane_adopts_the_persons_startup_files";
    const ADOPTED: [&str; 4] = ["FROM_ZSHENV", "FROM_ZSHRC", "ZDOTDIR", "LANG"];
    if let Some(out) = std::env::var_os(HOST_ROLE) {
        crate::host::shell::install_login_shell_env();
        let adopted = ADOPTED.map(|name| std::env::var(name).unwrap_or_default());
        return std::fs::write(out, adopted.join("\n")).unwrap();
    }

    let profile = tempfile::tempdir().unwrap();
    let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
    let integration = crate::host::shell::ensure_shell_integration().unwrap();
    let mut wrong = Vec::new();
    for custom_zdotdir in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let mut zshenv = "export FROM_ZSHENV=1 LANG=de_DE.UTF-8\n".to_string();
        let (rc_dir, zdotdir) = if custom_zdotdir {
            zshenv.push_str("export ZDOTDIR=\"$HOME/.config/zsh\"\n");
            let dir = home.path().join(".config/zsh");
            (dir.clone(), dir.display().to_string())
        } else {
            (home.path().to_path_buf(), String::new())
        };
        std::fs::create_dir_all(&rc_dir).unwrap();
        std::fs::write(home.path().join(".zshenv"), zshenv).unwrap();
        std::fs::write(rc_dir.join(".zshrc"), "export FROM_ZSHRC=1\n").unwrap();
        let pane: Vec<(OsString, OsString)> = [
            ("HOME", home.path().as_os_str()),
            ("PATH", "/usr/bin:/bin".as_ref()),
            ("SHELL", "/bin/zsh".as_ref()),
            ("ZDOTDIR", integration.as_os_str()),
            ("PLEXI_ORIG_ZDOTDIR", rc_dir.as_os_str()),
            ("LANG", "en_US.UTF-8".as_ref()),
            ("LC_ALL", "en_US.UTF-8".as_ref()),
        ]
        .map(|(key, value)| (key.into(), value.into()))
        .into();

        for route in ["start", "restart"] {
            let launching = match route {
                "start" => pane.clone(),
                _ => crate::cli::host::restart_coordinator_env(pane.clone(), None),
            };
            let record = home.path().join(route);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture", "--test-threads", "1"])
                .env_clear()
                .envs(crate::cli::host::host_child_env(
                    launching, None, false, false,
                ))
                .env(HOST_ROLE, &record)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            let adopted = std::fs::read_to_string(&record).unwrap();
            let expected = ["1", "1", &zdotdir, "de_DE.UTF-8"].join("\n");
            if adopted != expected {
                wrong.push(format!(
                    "{route}, custom_zdotdir={custom_zdotdir}: {ADOPTED:?} = {:?}",
                    adopted.lines().collect::<Vec<_>>()
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
