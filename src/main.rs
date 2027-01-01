#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Ship-time panic-path protection. `todo!()` / `unimplemented!()` compile clean
// but panic at runtime.
#![deny(clippy::todo, clippy::unimplemented)]
// Single-authority input ownership (stint 0429): egui focus is a projection
// of the host-derived InputOwner. Direct focus calls are banned everywhere
// except the reconciler (src/app/input_owner.rs) — see clippy.toml.
#![deny(clippy::disallowed_methods)]

mod app;
mod cli;
mod config;
mod distribution;
mod host;
mod overlays;
mod pane_ops;
mod platform;
mod render;
mod rpc;
mod spatial;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod ui_tests;
mod ui;
mod workspace;

use clap::{CommandFactory, FromArgMatches};

fn main() -> eframe::Result {
    let process_start = std::time::Instant::now();
    config::profile_home_or_exit();
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();

    // The installer asks with exactly one of these flags, before there is a
    // profile.
    if let [_, flag] = args.as_slice() {
        if flag == "--distribution-check" {
            if let Err(error) = distribution::check_runtime() {
                eprintln!("package runtime check: {error}");
                cli::exit(1);
            }
        }
        if flag == "--distribution-check" || flag == "--build-info" {
            #[cfg(unix)]
            configure_cli_sigpipe();
            println!("{}", distribution::build_info());
            cli::exit(0);
        }
    }

    let bin = cli::invoked_bin_name(args.first().and_then(|arg| arg.to_str()));
    let grammar = cli::args::Cli::command().bin_name(bin.clone());
    let parsed = grammar
        .try_get_matches_from(&args)
        .and_then(|matches| cli::args::Cli::from_arg_matches(&matches))
        .unwrap_or_else(|error| error.exit());

    // Clap lets a later global option win over an earlier one. Stopping the
    // wrong Plexi is not worth that, so say it once.
    let named = |arg: &std::ffi::OsString| {
        arg.to_str()
            .is_some_and(|arg| arg == "--profile" || arg.starts_with("--profile="))
    };
    if matches!(parsed.command, Some(cli::args::Commands::Host { .. }))
        && args.iter().filter(|arg| named(arg)).count() > 1
    {
        eprintln!("error: --profile was given more than once");
        cli::exit(2);
    }

    let selection = match parsed.profile.as_deref() {
        Some(name) => config::ProfileSelection::parse(name).unwrap_or_else(|error| {
            eprintln!("error: --profile: {error}");
            cli::exit(2)
        }),
        None => config::ProfileSelection::Default,
    };
    // Commands that touch no profile work from any build.
    let needs_profile = !matches!(parsed.command, Some(cli::args::Commands::Completions { .. }));
    if needs_profile {
        if let Err(error) = config::require_source_profile(&selection) {
            eprintln!("error: {error}");
            cli::exit(1);
        }
    }
    config::set_profile(selection);

    if parsed.command.is_some() {
        run_command(parsed, &bin);
    }
    let folder = parsed.folder.as_deref().map(|path| {
        folder_operand(path).unwrap_or_else(|error| {
            eprintln!("error: {error}");
            cli::exit(2)
        })
    });
    if std::env::var("PLEXI_RUNNING").is_ok_and(|running| running == "1") {
        // Inside a pane there is already a window: a folder opens in it, and a
        // bare `plexi` shows what the command can do.
        if let Some(folder) = folder {
            let open = cli::args::ContextCmd::Open {
                path: Some(folder.to_string_lossy().into_owned()),
            };
            let command = Some(cli::args::Commands::Context { cmd: open });
            run_command(cli::args::Cli { command, ..parsed }, &bin);
        }
        let _ = cli::args::Cli::command().bin_name(bin).print_help();
        cli::exit(0);
    }
    if let Some(folder) = folder {
        config::set_adopted_context_path(folder);
    }
    run_host(process_start)
}

/// Run a CLI command and exit.
fn run_command(parsed: cli::args::Cli, bin: &str) -> ! {
    #[cfg(unix)]
    configure_cli_sigpipe();
    let lifecycle = parsed
        .command
        .as_ref()
        .is_some_and(cli::host::addresses_profile_host);
    let lifecycle_socket = lifecycle.then(|| match cli::host::host_target() {
        Ok(target) => target.socket(),
        Err(error) => {
            eprintln!("error: {error}");
            cli::exit(1)
        }
    });
    let dropped = cli::settle_caller_identity(parsed.socket.as_deref(), lifecycle_socket.as_deref());
    start_logging(true);
    if !dropped.is_empty() {
        log::info!("cli: dropped another host's identity variables {dropped:?}");
    }
    install_panic_hook(platform::logging::log_path());
    if let Some(socket) = parsed.socket.clone() {
        cli::set_command_socket_override(socket);
    }
    cli::exit(cli::run(parsed, bin))
}

fn start_logging(cli_mode: bool) {
    let log = config::PlexiConfig::read(&config::config_path())
        .0
        .log
        .unwrap_or_default();
    platform::logging::init(
        log.level_filter().unwrap_or(log::LevelFilter::Info),
        log.retention_days.unwrap_or(30),
        cli_mode,
    );
}

/// The folder in `plexi <folder>`.
fn folder_operand(path: &str) -> Result<std::path::PathBuf, String> {
    let folder = platform::path::canonicalize(std::path::Path::new(path))
        .map_err(|_| format!("{path:?} is neither a command nor a folder; try `plexi --help`"))?;
    if folder.is_dir() {
        Ok(folder)
    } else {
        Err(format!("{} is not a folder", folder.display()))
    }
}

/// Become this profile's host and open the window, or hand over to the host
/// that is already running.
fn run_host(process_start: std::time::Instant) -> eframe::Result {
    let boot_state = workspace::consume_host_boot_state();
    let background = boot_state.is_background();
    let show_window = app::startup_error::shows_window(true, background);
    let lock = config::lock_profile_for_host_launch().unwrap_or_else(|error| {
        app::startup_error::exit_on_profile_init_failure(&error, show_window)
    });
    start_logging(false);
    log::info!(
        "startup: logger ready {}ms after main entry",
        process_start.elapsed().as_millis()
    );

    // One host per profile. It claims `host.lock` while it holds the
    // initialization lock, and only then prepares the profile. Held until the
    // process exits.
    let forward = config::adopted_context_path();
    let instance = match app::host_instance::claim(
        &config::config_dir(),
        &platform::ipc::endpoint_path(),
        forward.as_deref(),
    ) {
        Ok(app::host_instance::Launch::Host(instance)) => instance,
        Ok(app::host_instance::Launch::HandedOff(line)) => {
            println!("{line}");
            cli::exit(0)
        }
        Err(refusal) if refusal.is_another_host() => {
            log::info!("host_startup: refused second host: {refusal}");
            eprintln!("{}", refusal.launch_diagnostic(forward.as_deref()));
            cli::exit(app::host_instance::ALREADY_RUNNING_EXIT)
        }
        Err(failure) => {
            // Not across the error window, which waits for dismissal.
            drop(lock);
            app::startup_error::exit_with_startup_error(
                app::startup_error::StartupErrorView::host_lock_failure(
                    &failure.to_string(),
                    &platform::logging::log_path(),
                ),
                show_window,
            )
        }
    };
    // The login shell's environment for this host's panes, read in the
    // background.
    host::env::start_login_probe(None);
    if let Err(error) = config::initialize_claimed_profile(&lock) {
        app::startup_error::report_claimed_profile_init_failure(
            &error,
            show_window,
            (lock, instance),
        );
    }
    // Hold this build's package while the receipt still names it, so an
    // update cannot remove it from under us. A failure is already logged.
    let _ = distribution::resources();
    drop(lock);
    let _host_instance = instance;

    let frame_tick = platform::logging::new_frame_tick();
    install_panic_hook(platform::logging::log_path());
    rpc::sweep_stale(&config::config_dir());
    if let Err(error) = cli::setup::ensure_local_shim() {
        log::warn!("host_startup: could not ensure local CLI shim: {error}");
    }

    platform::attention::let_shells_take_ctrl_c();

    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/app-icon.png"))
        .expect("the app icon is a PNG");

    // Start the heartbeat now so it only monitors eframe operation, not
    // pre-startup work (#588).
    let heartbeat_ctx = platform::logging::new_heartbeat_ctx_slot();
    let ui_phase = platform::logging::new_ui_phase_tracker();
    platform::logging::spawn_heartbeat(
        frame_tick.clone(),
        heartbeat_ctx.clone(),
        ui_phase.clone(),
    );

    log::info!("ui_stack: egui=0.34.3 renderer=wgpu");

    #[cfg(target_os = "macos")]
    let activation_policy = if background {
        "accessory"
    } else {
        "bundle-default"
    };
    #[cfg(not(target_os = "macos"))]
    let activation_policy = "platform-default";
    #[cfg(target_os = "macos")]
    let activate_ignoring_other_apps = if background {
        "false"
    } else {
        "bundle-default"
    };
    #[cfg(not(target_os = "macos"))]
    let activate_ignoring_other_apps = "not-applicable";
    log::info!(
        "host_startup: background={background} activation_policy={activation_policy} \
         activate_ignoring_other_apps={activate_ignoring_other_apps}"
    );

    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([1400.0, 900.0])
        .with_min_inner_size([400.0, 300.0])
        .with_title(env!("PLEXI_APP_TITLE"))
        .with_icon(icon)
        .with_fullsize_content_view(true)
        .with_titlebar_shown(false)
        .with_title_shown(false);
    #[cfg(target_os = "macos")]
    log::info!("titlebar: native title hidden; toolbar renders measured window title");
    #[cfg(target_os = "linux")]
    let viewport = viewport.with_app_id(config::current_exe_basename());
    let native_options = eframe::NativeOptions {
        // eframe 0.34 split root close into CloseRequested followed by Exit.
        // On macOS its run-on-demand loop can stall between those events after
        // destroying the window, leaving a headless process behind.
        run_and_return: false,
        viewport,
        // Windows would place a window this big partly off a small screen.
        centered: cfg!(windows),
        ..Default::default()
    };

    #[cfg(target_os = "macos")]
    let native_options = if background {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};

        let mut options = native_options;
        options.event_loop_builder = Some(Box::new(|builder| {
            builder
                .with_activation_policy(ActivationPolicy::Accessory)
                .with_activate_ignoring_other_apps(false);
        }));
        options
    } else {
        native_options
    };

    eframe::run_native(
        env!("CARGO_PKG_NAME"),
        native_options,
        Box::new(move |cc| {
            log::info!(
                "startup: window created {}ms after main entry",
                process_start.elapsed().as_millis()
            );
            let app = app::PlexiApp::new(cc, frame_tick, heartbeat_ctx, ui_phase);
            log::info!(
                "startup: app ready {}ms after main entry",
                process_start.elapsed().as_millis()
            );
            Ok(Box::new(app))
        }),
    )
}

/// Rust ignores SIGPIPE by default, so println! panics on a closed pipe.
/// Restore Unix pipeline behavior before any CLI output, including early
/// help/build-info paths. Never change the long-lived host's disposition.
#[cfg(unix)]
fn configure_cli_sigpipe() {
    // SAFETY: SIG_DFL is a valid disposition, no Rust signal handler is
    // installed, and this runs before any other thread exists.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
}

/// Best-effort stderr output with the CLI's stdout SIGPIPE policy left intact.
fn write_stderr_diagnostic(message: std::fmt::Arguments<'_>) {
    use std::io::Write;

    let line = format!("{message}\n");
    let mut stderr = std::io::stderr().lock();
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;

        // Darwin sys/fcntl.h. The locked libc does not export these yet.
        const F_SETNOSIGPIPE: libc::c_int = 73;
        const F_GETNOSIGPIPE: libc::c_int = 74;
        let fd = stderr.as_raw_fd();
        // SAFETY: fcntl operates on stderr and takes integer arguments here.
        // Darwin can deliver write-generated SIGPIPE to the process, so
        // suppress it on the descriptor. Restore the flag for any aliases.
        unsafe {
            let previous = libc::fcntl(fd, F_GETNOSIGPIPE);
            if previous < 0 || (previous == 0 && libc::fcntl(fd, F_SETNOSIGPIPE, 1) < 0) {
                return;
            }
            let _ = stderr.write_all(line.as_bytes());
            if previous == 0 {
                let _ = libc::fcntl(fd, F_SETNOSIGPIPE, 0);
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // SAFETY: signal sets are initialized before use, and the mask applies
        // to this thread only. A zero timeout consumes a pending SIGPIPE from
        // our write without waiting. Keep any caller-blocked signal pending.
        unsafe {
            let mut set = std::mem::zeroed();
            let mut previous = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGPIPE);
            if libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous) != 0 {
                return;
            }
            if let Err(error) = stderr.write_all(line.as_bytes()) {
                if error.kind() == std::io::ErrorKind::BrokenPipe
                    && libc::sigismember(&previous, libc::SIGPIPE) == 0
                {
                    let zero = libc::timespec {
                        tv_sec: 0,
                        tv_nsec: 0,
                    };
                    while libc::sigtimedwait(&set, std::ptr::null_mut(), &zero) < 0
                        && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                    {
                    }
                }
            }
            let _ = libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
        }
    }
    #[cfg(not(unix))]
    let _ = stderr.write_all(line.as_bytes());
}

fn install_panic_hook(panic_log: std::path::PathBuf) {
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;

        let msg = info.to_string();
        // Best-effort append to the log file directly (logger may be dead).
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&panic_log)
        {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = writeln!(f, "[{now}] [ERROR] [plexi::panic] PANIC: {msg}");
        }
        // Also print to stderr so crash logs / Console.plugin capture it.
        write_stderr_diagnostic(format_args!("PLEXI PANIC: {msg}"));
    }));
}

#[cfg(test)]
mod cli_tests {
    #[cfg(unix)]
    use std::fs;

    #[cfg(unix)]
    fn wait_for_cli_child(mut child: std::process::Child) -> std::process::Output {
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + crate::testing::load_aware_timeout(Duration::from_secs(30));
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                let output = child.wait_with_output().unwrap();
                panic!("CLI child hung: {output:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        child.wait_with_output().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn panic_hook_logs_first_panic_with_closed_stderr() {
        use std::process::{Command, Stdio};

        const LOG_PATH: &str = "PLEXI_PANIC_TEST_LOG_PATH";
        const FIRST_PANIC: &str = "intentional first panic";
        if let Some(path) = std::env::var_os(LOG_PATH) {
            super::install_panic_hook(path.into());
            // libtest ignores SIGPIPE. The closed pipe returns EPIPE even
            // during the hook, where another panic would abort the process.
            assert!(std::panic::catch_unwind(|| panic!("{FIRST_PANIC}")).is_err());
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("panic.log");
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli_tests::panic_hook_logs_first_panic_with_closed_stderr",
                "--nocapture",
            ])
            .env_clear()
            .env(LOG_PATH, &path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(writer)
            .spawn()
            .unwrap();
        let output = wait_for_cli_child(child);
        let log = fs::read_to_string(path).unwrap();
        assert!(output.status.success(), "{output:?}: {log}");
        assert_eq!(log.matches("PANIC:").count(), 1, "{log}");
        assert!(log.contains(FIRST_PANIC), "{log}");
    }

    #[test]
    fn a_folder_operand_must_be_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "").unwrap();
        assert!(super::folder_operand(dir.path().to_str().unwrap()).is_ok());
        assert!(super::folder_operand(file.to_str().unwrap()).is_err());
        let error = super::folder_operand("pnae").unwrap_err();
        assert!(error.contains("neither a command nor a folder"), "{error}");
    }
}
