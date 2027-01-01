use std::ffi::OsString;
use std::process::Stdio;

const HOST_ROLE: &str = "PLEXI_TEST_1682_HOST_ROLE";





/// A zsh pane's `ZDOTDIR` and locale are Plexi's. A host launched from one
/// still probes the person's own startup files, as a Dock launch does.
#[test]
fn host_launched_from_a_zsh_pane_adopts_the_persons_startup_files() {
    const TEST: &str = "testing::host_launch_env_tests::host_launched_from_a_zsh_pane_adopts_the_persons_startup_files";
    const ADOPTED: [&str; 4] = ["FROM_ZSHENV", "FROM_ZSHRC", "ZDOTDIR", "LANG"];
    if let Some(out) = std::env::var_os(HOST_ROLE) {
        crate::host::env::start_login_probe(None);
        let adopted = ADOPTED.map(|name| crate::host::env::var(name).unwrap_or_default());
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






