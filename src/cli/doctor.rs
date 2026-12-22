use crate::app::registry::FileTypeConflict;
use serde::Serialize;
use std::time::Instant;

#[derive(Serialize)]
struct DoctorReport {
    healthy: bool,
    installation: serde_json::Value,
    plugins: Vec<PluginReport>,
    llm_servers: Vec<LlmServerReport>,
    openrouter: OpenRouterReport,
    pi_loader: &'static str,
    /// `[agents.<name>]` entries the loader refuses, each naming the field to fix.
    agent_entries: Vec<String>,
    /// File types that need a `[file_handlers]` entry to pick the plugin. A
    /// notice: they do not affect `healthy`.
    file_type_conflicts: Vec<FileTypeConflict>,
}

#[derive(Serialize)]
struct OpenRouterReport {
    configured: bool,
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

/// Ask the host whether `OPENROUTER_API_KEY` is stored: names only, like `ai doctor`,
/// so doctor reads no value and files no Needs-you approval.
fn check_openrouter() -> OpenRouterReport {
    let configured = super::ai::check_openrouter_configured();
    OpenRouterReport {
        configured: configured == Some(true),
        status: match configured {
            Some(true) => "configured",
            Some(false) => "not configured",
            None => "not checked (Plexi host unavailable)",
        }
        .into(),
        missing: configured == Some(false),
    }
}

/// The `[agents.<name>]` errors in the global and workspace config, e.g. an
/// `api_key_secret` on an `openai-compatible` entry. Reads config files only,
/// never a secret store.
fn agent_entry_errors(workspace: Option<&std::path::Path>) -> Vec<String> {
    use crate::config::ConfigDiagnostic;
    let global = crate::config::config_path();
    let mut diags = crate::config::validate_from_path(&global);
    if let Some(root) = workspace {
        let path = crate::config::workspace_config_path(root);
        diags.extend(crate::config::validate_workspace_from_path(&global, &path));
    }
    let errors: Vec<String> = diags
        .iter()
        .filter(|diag| {
            matches!(diag, ConfigDiagnostic::InvalidValue { key, .. } if key.starts_with("agents."))
        })
        .map(ToString::to_string)
        .collect();
    log::info!("cli:doctor: agent entry errors={}", errors.len());
    errors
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
/// Each check bounds its own I/O: host replies and HTTP probes all time out.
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
    let workspace = crate::config::active_workspace_root();
    let config = crate::config::PlexiConfig::load_with_workspace(workspace.as_deref());
    let agent_entries = check("agent entries", || agent_entry_errors(workspace.as_deref()));
    let installation_healthy = installation_healthy && agent_entries.is_empty();

    // Probe for local LLM servers and OpenRouter before the plugin audit.
    let llm_servers = check("local LLM servers", discover_llm_servers);
    let openrouter = check("OpenRouter key", check_openrouter);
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
                agent_entries,
                file_type_conflicts: Vec::new(),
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
            print_agent_entries_section(&agent_entries);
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

    let file_type_conflicts = registry.file_type_conflicts(config.file_handlers.as_ref());
    log::info!(
        "cli:doctor: file type conflicts={}",
        file_type_conflicts.len()
    );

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
            agent_entries,
            file_type_conflicts,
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
        print_agent_entries_section(&agent_entries);
        print_file_types_section(&file_type_conflicts);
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

fn print_agent_entries_section(errors: &[String]) {
    if errors.is_empty() {
        return;
    }
    println!("\nAgent entries:");
    for error in errors {
        println!("  {error}");
    }
    println!("  --> run: plexi config edit");
}

fn print_file_types_section(conflicts: &[FileTypeConflict]) {
    if conflicts.is_empty() {
        return;
    }
    println!("\nFile types:");
    for conflict in conflicts {
        println!("  {conflict}");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::workspace::secret_set_tests::BUNDLE_RESPONSE;
    use crate::workspace::secrets::take_test_store_calls;
    use std::time::Duration;

    /// Stint 2150: doctor asks the host only whether the key is stored, the
    /// names-only status `ai doctor` uses, so it never sends the secret get
    /// that files a Needs-you approval.
    #[cfg(unix)]
    #[test]
    fn openrouter_check_is_names_only_and_never_asks_for_the_value() {
        use std::io::{BufRead, BufReader, Write};
        let _env = crate::cli::test_env::socket_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("host.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        crate::cli::set_command_socket_override(socket);
        for (configured, status, missing) in
            [(true, "configured", false), (false, "not configured", true)]
        {
            BUNDLE_RESPONSE.set(Some(Box::new(|_| r#"{"status":"not_found"}"#.into())));
            let listener = listener.try_clone().unwrap();
            let host = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                writeln!(
                    stream,
                    "{}",
                    serde_json::json!({ "configured": configured })
                )
                .unwrap();
                request["type"].as_str().unwrap().to_owned()
            });
            take_test_store_calls();
            let report = check_openrouter();
            assert_eq!(take_test_store_calls(), 0);
            assert!(
                BUNDLE_RESPONSE.take().is_some(),
                "doctor sent a secret get, which files a Needs-you approval"
            );
            assert_eq!(host.join().unwrap(), "openrouter_secret_status");
            assert_eq!(report.configured, configured);
            assert_eq!(report.status, status);
            assert_eq!(report.missing, missing);
        }
    }

    /// Stint 2119: doctor names the refused `api_key_secret` of an
    /// `openai-compatible` entry from the config alone: a throwaway profile, no
    /// secret store read.
    #[test]
    fn doctor_names_a_refused_api_key_secret_without_reading_a_store() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_owned());
        std::fs::write(
            crate::config::config_path(),
            "[agents.local]\nharness = \"pi\"\nprovider = \"openai-compatible\"\nmodel = \"m\"\nthinking = \"off\"\nbase_url = \"http://localhost:11434/v1\"\napi_key_secret = \"my-endpoint-key\"\n\
             [agents.keyless]\nharness = \"pi\"\nprovider = \"openai-compatible\"\nmodel = \"m\"\nthinking = \"off\"\nbase_url = \"http://localhost:1234/v1\"\n",
        )
        .unwrap();
        take_test_store_calls();
        let errors = agent_entry_errors(None);
        assert_eq!(take_test_store_calls(), 0);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("agents.local.api_key_secret"),
            "{errors:?}"
        );
        assert!(
            errors[0].contains("sends a provider key only to OpenRouter"),
            "{errors:?}"
        );
    }

    /// The 2143 hang: a host that never answers. Doctor gives up and says so.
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
        let report = check_openrouter();
        let elapsed = started.elapsed();
        drop(held.join().unwrap().unwrap());
        assert!(elapsed < Duration::from_secs(10), "waited {elapsed:?}");
        assert!(!report.configured);
        assert_eq!(report.status, "not checked (Plexi host unavailable)");
    }
}
