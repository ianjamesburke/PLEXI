#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use super::workspace::{global_secret_lookup, GlobalSecret};
use serde::Serialize;
use std::time::{Duration, Instant};

/// Long enough to click Approve in Needs you, short enough that an unattended run finishes.
const OPENROUTER_KEY_WAIT: Duration = Duration::from_secs(15);

#[derive(Serialize)]
struct DoctorReport {
    healthy: bool,
    installation: serde_json::Value,
    plugins: Vec<PluginReport>,
    llm_servers: Vec<LlmServerReport>,
    openrouter: OpenRouterReport,
    pi_loader: &'static str,
}

#[derive(Serialize)]
struct OpenRouterReport {
    configured: bool,
    /// Number of models returned by OpenRouter's /v1/models endpoint.
    /// None if the key is absent or the API call failed.
    model_count: Option<usize>,
    /// Human-readable status, including `timed out: ...` when the host never answered.
    status: String,
    /// The host confirmed the key is not stored (not merely unreadable).
    #[serde(skip)]
    missing: bool,
}

#[derive(Serialize)]
struct PluginReport {
    id: String,
    missing: Vec<String>,
}

#[derive(Serialize)]
struct LlmServerReport {
    name: String,
    url: String,
    models: Vec<String>,
}

/// Check whether an `OPENROUTER_API_KEY` global secret is stored and, if so,
/// validate it against the OpenRouter models endpoint.
fn check_openrouter(wait: Duration) -> OpenRouterReport {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        openrouter_report(
            global_secret_lookup("OPENROUTER_API_KEY", wait),
            probe_openrouter_key,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = wait;
        log::info!(
            "cli:doctor: openrouter check skipped -- keychain not available on this platform"
        );
        OpenRouterReport {
            configured: false,
            model_count: None,
            status: "not configured (keychain unavailable)".to_string(),
            missing: false,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn openrouter_report(
    lookup: GlobalSecret,
    probe: impl FnOnce(&str) -> Option<usize>,
) -> OpenRouterReport {
    match lookup {
        GlobalSecret::Value(key) => {
            let model_count = probe(&key);
            let status = match model_count {
                Some(count) => {
                    log::info!("cli:doctor: openrouter key valid -- {count} models");
                    format!("configured ({count} models available)")
                }
                None => {
                    log::warn!("cli:doctor: openrouter key present but API validation failed");
                    "configured (key set, API unreachable)".into()
                }
            };
            OpenRouterReport {
                configured: true,
                model_count,
                status,
                missing: false,
            }
        }
        GlobalSecret::NotSet => OpenRouterReport {
            configured: false,
            model_count: None,
            status: "not configured".into(),
            missing: true,
        },
        GlobalSecret::Unavailable(reason) => OpenRouterReport {
            configured: false,
            model_count: None,
            status: format!("not checked ({reason})"),
            missing: false,
        },
        GlobalSecret::TimedOut => {
            log::warn!("cli:doctor: openrouter key check timed out waiting for the host");
            OpenRouterReport {
                configured: false,
                model_count: None,
                status: "timed out: OpenRouter key (no answer or approval from Plexi)".into(),
                missing: false,
            }
        }
    }
}

/// Validate an OpenRouter API key by calling GET /api/v1/models.
/// Returns the number of models on success, or None if the call fails.
fn probe_openrouter_key(api_key: &str) -> Option<usize> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_millis(3000))
        .timeout(std::time::Duration::from_secs(5))
        .build();

    let resp = match agent
        .get("https://openrouter.ai/api/v1/models")
        .set("Authorization", &format!("Bearer {api_key}"))
        .call()
    {
        Ok(r) => r,
        Err(e) => {
            log::debug!("cli:doctor: openrouter probe failed: {e}");
            return None;
        }
    };

    let text = match resp.into_string() {
        Ok(t) => t,
        Err(e) => {
            log::debug!("cli:doctor: openrouter probe read error: {e}");
            return None;
        }
    };

    let body: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            log::debug!("cli:doctor: openrouter probe bad JSON: {e}");
            return None;
        }
    };

    // OpenRouter /v1/models returns {"data":[{"id":"..."},...]}
    body["data"].as_array().map(|arr| arr.len())
}

/// Probe a single LLM server endpoint.
/// Returns `Some(models)` if the server is reachable and returns a parseable model list.
fn probe_llm_server(url: &str) -> Option<Vec<String>> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_millis(1500))
        .timeout(std::time::Duration::from_secs(2))
        .build();

    let resp = match agent.get(url).call() {
        Ok(r) => r,
        Err(e) => {
            log::debug!(
                "cli:doctor: llm probe not reachable error_chars={}",
                e.to_string().chars().count()
            );
            return None;
        }
    };

    let text = match resp.into_string() {
        Ok(t) => t,
        Err(e) => {
            log::debug!("cli:doctor: llm probe read error: {e}");
            return None;
        }
    };

    let body: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            log::debug!("cli:doctor: llm probe bad JSON: {e}");
            return None;
        }
    };

    // Ollama /api/tags returns {"models":[{"name":"..."},...]}
    // OpenAI-compatible /v1/models returns {"data":[{"id":"..."},...]}
    let models: Vec<String> = if let Some(arr) = body["models"].as_array() {
        arr.iter()
            .filter_map(|m| m["name"].as_str().map(|s| s.to_string()))
            .collect()
    } else if let Some(arr) = body["data"].as_array() {
        arr.iter()
            .filter_map(|m| m["id"].as_str().map(|s| s.to_string()))
            .collect()
    } else {
        Vec::new()
    };

    Some(models)
}

/// Probe all well-known local LLM server endpoints and return discovered servers.
fn discover_llm_servers() -> Vec<LlmServerReport> {
    let candidates = [
        ("Ollama", "http://localhost:11434", "/api/tags"),
        ("LM Studio", "http://localhost:1234", "/v1/models"),
        ("llama.cpp", "http://localhost:8080", "/v1/models"),
    ];

    let mut found = Vec::new();
    for (name, base, path) in &candidates {
        let url = format!("{base}{path}");
        if let Some(models) = probe_llm_server(&url) {
            log::info!(
                "cli:doctor: found local LLM server -- name={name} url={base} models={}",
                models.len()
            );
            found.push(LlmServerReport {
                name: name.to_string(),
                url: base.to_string(),
                models,
            });
        }
    }
    found
}

/// Run one check, naming it on stderr before and after so a slow check is never silent.
/// Each check bounds its own I/O: host replies, HTTP probes and the key wait all time out.
fn check<T>(name: &str, run: impl FnOnce() -> T) -> T {
    eprintln!("doctor: checking {name}...");
    let started = Instant::now();
    let value = run();
    let elapsed = started.elapsed();
    log::info!(
        "cli:doctor: check {name} finished in {}ms",
        elapsed.as_millis()
    );
    eprintln!("doctor: {name} done ({:.1}s)", elapsed.as_secs_f32());
    value
}

pub fn doctor_cli(json: bool) -> i32 {
    log::info!("cli:doctor: starting capability audit (json={json})");

    let (installation, installation_healthy) = check("installation", installation_report);
    if !json {
        println!("Installation: {}", installation);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let registry = crate::app::registry::PluginRegistry::load(&cwd);
    let config = crate::config::PlexiConfig::load_with_workspace(
        crate::config::active_workspace_root().as_deref(),
    );

    // Probe for local LLM servers and OpenRouter before the plugin audit.
    let llm_servers = check("local LLM servers", discover_llm_servers);
    let openrouter = check("OpenRouter key", || check_openrouter(OPENROUTER_KEY_WAIT));
    let pi_loader = check("Pi loader", crate::cli::agent::pi_loader_status);

    let installed = registry.list();
    if installed.is_empty() {
        if json {
            let report = DoctorReport {
                healthy: installation_healthy,
                installation,
                plugins: Vec::new(),
                llm_servers,
                openrouter,
                pi_loader,
            };
            match serde_json::to_string_pretty(&report) {
                Ok(s) => println!("{s}"),
                Err(e) => {
                    eprintln!("error: failed to serialize doctor report: {e}");
                    return 1;
                }
            }
        } else {
            println!("No plugins installed.");
            print_shell_section(&installation["shell"]);
            print_llm_section(&llm_servers);
            print_openrouter_section(&openrouter);
            print_pi_section(pi_loader);
        }
        return if installation_healthy { 0 } else { 1 };
    }

    let total = installed.len();
    let sick_apps: Vec<PluginReport> = check("plugin capabilities", || {
        installed
            .iter()
            .filter_map(|app| {
                let missing = registry.check_config_capabilities(&app.manifest.id, &config);
                (!missing.is_empty()).then(|| PluginReport {
                    id: app.manifest.id.clone(),
                    missing,
                })
            })
            .collect()
    });

    let healthy = sick_apps.is_empty() && installation_healthy;
    let sick_count = sick_apps.len();

    if json {
        let report = DoctorReport {
            healthy,
            installation,
            plugins: sick_apps,
            llm_servers,
            openrouter,
            pi_loader,
        };
        match serde_json::to_string_pretty(&report) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("error: failed to serialize doctor report: {e}");
                return 1;
            }
        }
    } else {
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let green = if no_color { "" } else { "\x1b[32m" };
        let red = if no_color { "" } else { "\x1b[31m" };
        let dim = if no_color { "" } else { "\x1b[2m" };
        let reset = if no_color { "" } else { "\x1b[0m" };

        println!("Checking {total} installed plugin(s)...\n");

        if healthy {
            println!("  {green}\u{2713}{reset} {total} plugin(s) -- all capabilities satisfied");
        } else {
            let ok_count = total - sick_count;
            if ok_count > 0 {
                println!(
                    "  {green}\u{2713}{reset} {ok_count} plugin(s) -- all capabilities satisfied"
                );
            }
            for app in &sick_apps {
                let first = &app.missing[0];
                println!("  {red}\u{2717}{reset} {:12} -- {first}", app.id);
                for reason in app.missing.iter().skip(1) {
                    println!("  {:14} {dim}-- {reason}{reset}", "");
                }
                println!("  {:14} {dim}--> run: plexi config edit{reset}", "");
            }
            println!(
                "\n{sick_count} plugin(s) have unsatisfied capabilities. Run 'plexi config edit' to fix."
            );
        }

        print_shell_section(&installation["shell"]);
        print_llm_section(&llm_servers);
        print_openrouter_section(&openrouter);
        print_pi_section(pi_loader);
    }

    log::info!(
        "cli:doctor: audit complete -- {total} plugin(s), {sick_count} unhealthy, pi loader {pi_loader}"
    );

    if healthy {
        0
    } else {
        1
    }
}

/// Print the OpenRouter section to stdout.
fn print_openrouter_section(report: &OpenRouterReport) {
    println!("\nOpenRouter:");
    println!("  {}", report.status);
    if report.missing {
        println!("  --> run: plexi secret set OPENROUTER_API_KEY --global");
    }
}

fn print_pi_section(loader: &str) {
    println!("\nPi:");
    println!("  Plexi loader: {loader}");
    if loader != "installed" {
        println!("  --> run: plexi agent hook install --pi");
    }
}

/// Print the local LLM servers section to stdout.
fn print_llm_section(servers: &[LlmServerReport]) {
    println!("\nLocal LLM servers:");
    if servers.is_empty() {
        println!("  No local LLM servers detected");
    } else {
        for s in servers {
            let count = s.models.len();
            let model_summary = if count == 0 {
                "(no models listed)".to_string()
            } else if count <= 3 {
                s.models.join(", ")
            } else {
                format!("{}, ... ({} total)", s.models[..3].join(", "), count)
            };
            println!("  {} ({}) -- {}", s.name, s.url, model_summary);
        }
    }
}

fn print_shell_section(shell: &serde_json::Value) {
    let cli_name = shell["cli_name"].as_str().unwrap_or("plexi");
    let shim_path = shell["shim_path"].as_str().unwrap_or("~/.local/bin/plexi");
    let shim_installed = shell["shim_installed"].as_bool().unwrap_or(false);
    let in_path = shell["in_path"].as_bool().unwrap_or(false);
    let completions = shell["completions_installed"].as_bool().unwrap_or(false);
    println!("\nCLI & shell:");
    println!(
        "  shim ({cli_name}): {} ({shim_path})",
        if shim_installed {
            "installed"
        } else {
            "missing"
        }
    );
    println!(
        "  external PATH: {}",
        if in_path { "configured" } else { "not in PATH" }
    );
    println!(
        "  completions: {}",
        if completions { "installed" } else { "missing" }
    );
    if !shim_installed || !in_path || !completions {
        println!("  --> run: plexi cli setup");
    }
}

fn installation_report() -> (serde_json::Value, bool) {
    let cli = crate::distribution::build_info();
    let running = super::host::running_build_info();
    let shell = crate::cli::setup::external_shell_status();
    match crate::distribution::installed() {
        Ok(Some(receipt)) => {
            let package_error = plexi_distribution::package::Package::load(&receipt.active.path)
                .and_then(|p| p.validate())
                .err()
                .map(|e| e.to_string());
            let cli_matches = cli["build_id"].as_str() == Some(&receipt.active.build_id);
            let running_matches = running
                .as_ref()
                .and_then(|v| v["build_id"].as_str())
                .map(|id| id == receipt.active.build_id);
            let healthy = package_error.is_none() && cli_matches && running_matches != Some(false);
            (
                serde_json::json!({ "cli": cli, "installed": receipt, "running": running, "shell": shell, "cli_matches_installed": cli_matches, "running_matches_installed": running_matches, "package_error": package_error }),
                healthy,
            )
        }
        Ok(None) => (
            serde_json::json!({ "cli": cli, "running": running, "shell": shell, "managed": false }),
            true,
        ),
        Err(error) => (
            serde_json::json!({ "cli": cli, "running": running, "shell": shell, "error": error }),
            false,
        ),
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
mod tests {
    use super::*;
    use crate::cli::workspace::secret_set_tests::{with_stored_openrouter_key, BUNDLE_RESPONSE};
    use crate::workspace::secrets::take_test_store_calls;

    #[test]
    fn doctor_uses_the_host_even_when_the_key_is_stored_locally() {
        with_stored_openrouter_key(|| {
            BUNDLE_RESPONSE.set(Some(Box::new(|_| r#"{"status":"not_found"}"#.into())));
            take_test_store_calls();
            assert!(!check_openrouter(Duration::from_secs(1)).configured);
            assert_eq!(take_test_store_calls(), 0);
            assert!(BUNDLE_RESPONSE.take().is_none());
        });
    }

    #[test]
    fn openrouter_report_probes_only_a_returned_value() {
        for count in [Some(7), None] {
            let report =
                openrouter_report(GlobalSecret::Value("fixture".to_owned().into()), |key| {
                    assert_eq!(key, "fixture");
                    count
                });
            assert!(report.configured);
            assert_eq!(report.model_count, count);
            assert_eq!(
                report.status,
                if count.is_some() {
                    "configured (7 models available)"
                } else {
                    "configured (key set, API unreachable)"
                }
            );
        }
        for (lookup, status) in [
            (GlobalSecret::NotSet, "not configured"),
            (
                GlobalSecret::Unavailable("denied".into()),
                "not checked (denied)",
            ),
            (
                GlobalSecret::TimedOut,
                "timed out: OpenRouter key (no answer or approval from Plexi)",
            ),
        ] {
            let report = openrouter_report(lookup, |_| panic!("no key to probe"));
            assert!(!report.configured);
            assert_eq!(report.model_count, None);
            assert_eq!(report.status, status);
        }
    }

    /// The 2143 hang: the host parks a global secret get on a Needs you approval
    /// nobody clicks, so the reply never comes. Doctor must give up and say so.
    #[cfg(unix)]
    #[test]
    fn openrouter_check_times_out_when_the_host_never_answers() {
        let _env = crate::cli::test_env::socket_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("silent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let held = std::thread::spawn(move || listener.accept().map(|(stream, _)| stream));
        crate::cli::set_command_socket_override(socket);
        let started = Instant::now();
        let report = check_openrouter(Duration::from_millis(500));
        let elapsed = started.elapsed();
        drop(held.join().unwrap().unwrap());
        assert!(elapsed < Duration::from_secs(10), "waited {elapsed:?}");
        assert!(!report.configured);
        assert_eq!(
            report.status,
            "timed out: OpenRouter key (no answer or approval from Plexi)"
        );
    }
}
