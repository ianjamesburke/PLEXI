//! The `plexi` command: a thin client that asks the running app to do things.

pub mod args;
pub mod completions;
pub mod config_cli;
mod context;
pub mod host;
pub mod install;
mod pane;
pub mod release_resolver;
pub(crate) mod reply;
pub mod setup;
#[cfg(test)]
pub mod test_env;
mod transport;
pub mod updater;

pub(crate) use reply::OutputMode;
pub(crate) use transport::{caller_relation, settle_caller_identity, CallerRelation};
pub(crate) use transport::set_command_socket_override;
use transport::{poll_reply, request, request_reply, request_with, send_line_to_socket};

use args::{Cli, Commands, ConfigCmd, HostCmd};
use serde_json::{json, Value};

/// End a command: flush the log, then exit with `code`.
pub(crate) fn exit(code: i32) -> ! {
    log::logger().flush();
    std::process::exit(code)
}

/// The name this binary was run as, without `.exe`.
pub fn invoked_bin_name(arg0: Option<&str>) -> String {
    arg0.and_then(|arg0| arg0.rsplit(['/', '\\']).next())
        .map(|base| {
            base.strip_suffix(".exe")
                .or_else(|| base.strip_suffix(".EXE"))
                .unwrap_or(base)
        })
        .filter(|name| !name.is_empty())
        .unwrap_or("plexi")
        .to_string()
}

/// Print a reply: indented JSON, or plain text as it is.
fn print_json(content: &str) -> i32 {
    match serde_json::from_str::<Value>(content) {
        Ok(value) => println!("{value:#}"),
        Err(_) => print!("{content}"),
    }
    0
}

/// A request whose only answer is that it worked.
fn act(payload: Value, label: &str, mode: OutputMode) -> i32 {
    match request(payload, label, label, mode) {
        Ok(content) => {
            if mode.is_json() {
                print_json(&content);
            }
            0
        }
        Err(code) => code,
    }
}

/// Find the pane or context a person named. `list` asks for the candidates,
/// and each has its number under `id` and its name under `name`.
fn resolve_target(
    kind: &str,
    target: &str,
    list: Value,
    id: &str,
    name: &str,
    mode: OutputMode,
) -> Result<u64, i32> {
    if let Ok(number) = target.trim().parse() {
        return Ok(number);
    }
    let content = request(list, "target", kind, mode)?;
    let entries: Vec<Value> = serde_json::from_str(&content).map_err(|error| {
        eprintln!("error: could not read the list of {kind}s: {error}");
        1
    })?;
    let candidates: Vec<(u64, String)> = entries
        .iter()
        .filter_map(|entry| {
            Some((entry[id].as_u64()?, entry[name].as_str().unwrap_or("").to_string()))
        })
        .collect();
    args::resolve_target_from_candidates(kind, target, &candidates).map_err(|error| {
        eprintln!("error: {error}");
        1
    })
}

/// An explicit target, else the one named by this pane's environment.
fn target_or_env(
    kind: &str,
    target: Option<&str>,
    variable: &str,
    resolve: impl FnOnce(&str) -> Result<u64, i32>,
) -> Result<u64, i32> {
    if let Some(target) = target {
        return resolve(target);
    }
    crate::host::env::var(variable)
        .and_then(|raw| raw.trim().parse().ok())
        .ok_or_else(|| {
            eprintln!("error: which {kind}? Name one, or run this inside a Plexi pane.");
            1
        })
}

/// A folder argument as the host needs it: absolute, and checked here where
/// the person can see the mistake.
fn folder(path: Option<&str>) -> Result<std::path::PathBuf, i32> {
    let path = std::path::Path::new(path.unwrap_or("."));
    match crate::platform::path::canonicalize(path) {
        Ok(path) if path.is_dir() => Ok(path),
        Ok(path) => {
            eprintln!("error: {} is not a folder", path.display());
            Err(1)
        }
        Err(error) => {
            eprintln!("error: {}: {error}", path.display());
            Err(1)
        }
    }
}

/// Run one command and return its exit code.
pub fn run(cli: Cli, bin: &str) -> i32 {
    let Some(command) = cli.command else {
        return 0;
    };
    let mode = OutputMode::from(cli.json);
    match command {
        Commands::Pane { cmd } => pane::run(cmd, mode),
        Commands::Context { cmd } => context::run(cmd, mode),
        Commands::Host { cmd } => match cmd {
            HostCmd::Start {
                timeout_secs,
                ephemeral,
                background,
            } => host::host_start_cli(timeout_secs, ephemeral, background),
            HostCmd::Stop => host::host_stop_cli(),
            HostCmd::Restart { yes, after_pid } => {
                host::host_restart_cli(yes, cli.json, after_pid)
            }
            HostCmd::Status => host::host_status_cli(cli.json),
            HostCmd::Key { key } => host::host_key_cli(&key, mode),
            HostCmd::Screenshot { pane, output } => {
                let pane = match pane.as_deref().map(|pane| pane::resolve(pane, mode)) {
                    Some(Err(code)) => return code,
                    Some(Ok(pane)) => Some(pane),
                    None => None,
                };
                host::host_screenshot_cli(pane, output.as_deref(), mode)
            }
            HostCmd::Log { message, source } => host::host_log_cli(&source, &message),
        },
        Commands::Config { cmd } => match cmd {
            ConfigCmd::Check => config_cli::config_check(),
            ConfigCmd::Edit => config_cli::config_edit(),
            ConfigCmd::Get { key } => config_cli::config_get(&key, cli.json),
            ConfigCmd::Set { pairs } => config_cli::config_set(&pairs),
            ConfigCmd::List => config_cli::config_list(cli.json),
            ConfigCmd::Reset => config_cli::config_reset(),
            ConfigCmd::Reload => act(json!({"type": "reload_config"}), "config reload", mode),
        },
        Commands::Setup { no_modify_path } => setup::run_cli_setup(!no_modify_path, cli.json),
        Commands::Completions { shell } => completions::completions_cli(&shell, bin),
        Commands::Update { rollback } => install::self_update_cli(rollback),
        Commands::Uninstall {
            keep_data,
            delete_data,
            yes,
        } => install::plexi_uninstall_cli(keep_data, delete_data, yes),
    }
}
