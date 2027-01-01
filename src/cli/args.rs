use clap::{
    builder::styling::{AnsiColor, Effects, Styles},
    builder::ValueHint,
    ArgGroup, Parser, Subcommand,
};

fn plexi_styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::Green.on_default() | Effects::BOLD)
        .usage(AnsiColor::Green.on_default() | Effects::BOLD)
        .literal(AnsiColor::Cyan.on_default() | Effects::BOLD)
        .placeholder(AnsiColor::Yellow.on_default() | Effects::DIMMED)
        .error(AnsiColor::Red.on_default() | Effects::BOLD)
        .valid(AnsiColor::Green.on_default())
        .invalid(AnsiColor::Red.on_default())
}

fn format_candidate_list(candidates: &[(u64, String)]) -> String {
    candidates
        .iter()
        .map(|(id, name)| format!("{name} ({id})"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

/// Shared target resolver for context and pane targets.
///
/// Order: numeric id → exact name match → unique prefix match → on ambiguity,
/// error listing candidates (`name (id)`); on no match, error listing nearby names.
pub fn resolve_target_from_candidates(
    kind: &str,
    raw: &str,
    candidates: &[(u64, String)],
) -> Result<u64, String> {
    let query = raw.trim();
    if let Ok(id) = query.parse::<u64>() {
        return Ok(id);
    }

    let exact: Vec<(u64, String)> = candidates
        .iter()
        .filter(|(_, name)| name == query)
        .cloned()
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].0);
    }
    if exact.len() > 1 {
        return Err(format!(
            "ambiguous {kind} '{query}': matches {}",
            format_candidate_list(&exact)
        ));
    }

    let prefix: Vec<(u64, String)> = candidates
        .iter()
        .filter(|(_, name)| name.starts_with(query))
        .cloned()
        .collect();
    if prefix.len() == 1 {
        return Ok(prefix[0].0);
    }
    if prefix.len() > 1 {
        return Err(format!(
            "ambiguous {kind} '{query}': matches {}",
            format_candidate_list(&prefix)
        ));
    }

    if candidates.is_empty() {
        return Err(format!("unknown {kind} '{query}' (no {kind}s open)"));
    }

    let query_lower = query.to_ascii_lowercase();
    let mut ranked: Vec<(u64, String)> = candidates.to_vec();
    ranked.sort_by_key(|(id, name)| {
        let name_lower = name.to_ascii_lowercase();
        let is_substr = name_lower.contains(&query_lower) || query_lower.contains(&name_lower);
        let dist = edit_distance(&query_lower, &name_lower);
        (!is_substr, dist, *id)
    });
    ranked.truncate(5);
    Err(format!(
        "unknown {kind} '{query}' (nearby: {})",
        format_candidate_list(&ranked)
    ))
}


/// A pane: its number, its name, or an unambiguous start of its name.
pub type PaneTarget = String;
/// A context: its number, its name, or an unambiguous start of its name.
pub type ContextTarget = String;

#[derive(Parser)]
#[command(
    name = "plexi",
    about = "Plexi, a terminal that keeps your work where you left it",
    version = env!("PLEXI_VERSION_TEXT"),
    after_help = "Run `plexi` to open the window, or `plexi <folder>` to open a folder in it.",
    styles = plexi_styles(),
)]
pub struct Cli {
    /// Talk to the host at this socket.
    #[arg(long, global = true, value_hint = ValueHint::FilePath)]
    pub socket: Option<std::path::PathBuf>,

    /// Use a separate set of settings and saved workspaces.
    #[arg(long, global = true, value_name = "NAME")]
    pub profile: Option<String>,

    /// Print JSON.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Folder to open.
    #[arg(value_hint = ValueHint::DirPath)]
    pub folder: Option<String>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Open, read, type into and arrange panes.
    Pane {
        #[command(subcommand)]
        cmd: PaneCmd,
    },
    /// Manage contexts: named workspaces, each with its own folder and panes.
    Context {
        #[command(subcommand)]
        cmd: ContextCmd,
    },
    /// Start, stop and inspect the running app.
    Host {
        #[command(subcommand)]
        cmd: HostCmd,
    },
    /// Read and change settings.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Put the `plexi` command and its completions in your shell.
    Setup {
        /// Leave shell startup files alone.
        #[arg(long)]
        no_modify_path: bool,
    },
    /// Print a shell completion script.
    Completions {
        /// zsh, bash, fish or powershell
        shell: String,
    },
    /// Install the newest release, or go back to the previous one.
    Update {
        #[arg(long)]
        rollback: bool,
    },
    /// Remove Plexi.
    Uninstall {
        /// Keep settings and saved workspaces without asking.
        #[arg(long, conflicts_with = "delete_data")]
        keep_data: bool,
        /// Also delete settings and saved workspaces.
        #[arg(long)]
        delete_data: bool,
        #[arg(long, short)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum PaneCmd {
    /// Open a terminal pane and print its number.
    #[command(group(ArgGroup::new("place").args(["right", "left", "up", "down", "tab", "page"])))]
    New {
        /// Split to the right (the default).
        #[arg(long)]
        right: bool,
        /// Split to the left
        #[arg(long)]
        left: bool,
        /// Split above
        #[arg(long)]
        up: bool,
        /// Split below
        #[arg(long)]
        down: bool,
        /// Open as a tab.
        #[arg(long)]
        tab: bool,
        /// Open on a new page of the context.
        #[arg(long)]
        page: bool,
        /// Open beside this pane instead of the one you are in.
        #[arg(long)]
        from: Option<PaneTarget>,
        /// Open in this context.
        #[arg(long)]
        context: Option<String>,
        /// Name the pane
        #[arg(long)]
        name: Option<String>,
        /// Start in this folder
        #[arg(long, value_hint = ValueHint::DirPath)]
        cwd: Option<String>,
        /// Close the pane when its command ends.
        #[arg(long)]
        ephemeral: bool,
        /// Leave focus where it is.
        #[arg(long)]
        no_focus: bool,
        /// The command to run; a shell when left out.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// List panes.
    List {
        #[arg(long)]
        context: Option<ContextTarget>,
    },
    /// Show one pane, by default the one you are in.
    Info {
        pane: Option<PaneTarget>,
        /// The pane focused before this one, or N steps back.
        #[arg(long, value_name = "N", num_args = 0..=1, default_missing_value = "1", conflicts_with = "pane")]
        previous: Option<u64>,
    },
    /// Show what a pane is doing.
    State {
        pane: Option<PaneTarget>,
        /// Include the last lines of its output.
        #[arg(long, value_name = "N")]
        lines: Option<usize>,
    },
    /// Read a pane's output.
    Capture {
        pane: Option<PaneTarget>,
        #[arg(long, default_value_t = 50)]
        lines: usize,
        /// Only what came after this cursor.
        #[arg(long, value_name = "CURSOR")]
        since: Option<u64>,
        /// Keep blank lines at the end.
        #[arg(long)]
        full: bool,
    },
    /// Type text into a pane.
    Send {
        pane: PaneTarget,
        text: String,
        /// Press Enter afterwards and wait for the program to react.
        #[arg(long)]
        submit: bool,
    },
    /// Press a key in a pane, such as `enter` or `ctrl+c`.
    Key { pane: PaneTarget, key: String },
    /// Move focus to a pane, or through the focus history.
    Focus {
        #[arg(required_unless_present_any = ["back", "forward"])]
        pane: Option<PaneTarget>,
        #[arg(long, conflicts_with_all = ["pane", "forward"])]
        back: bool,
        #[arg(long, conflicts_with = "pane")]
        forward: bool,
    },
    /// Close a pane, by default the one you are in.
    Close { pane: Option<PaneTarget> },
    /// Name a pane. An empty name goes back to the automatic title.
    Name {
        name: String,
        #[arg(long)]
        pane: Option<PaneTarget>,
    },
    /// Fill the page with a pane, or put it back.
    Zoom { pane: Option<PaneTarget> },
    /// Swap a pane with its neighbour.
    Swap {
        #[arg(value_parser = ["left", "right", "up", "down"])]
        direction: String,
        #[arg(long)]
        pane: Option<PaneTarget>,
    },
    /// Print how the panes are laid out, as JSON.
    Layout,
}

#[derive(Subcommand)]
pub enum ContextCmd {
    /// List contexts.
    List,
    /// Show the context you are in.
    Current,
    /// Create a context.
    New {
        name: Option<String>,
        /// Its folder; the current one when left out.
        #[arg(long, value_hint = ValueHint::DirPath)]
        path: Option<String>,
        /// A command to run in its own page; repeat for more.
        #[arg(long = "run", value_name = "COMMAND")]
        run: Vec<String>,
        /// Switch to it.
        #[arg(long)]
        focus: bool,
    },
    /// Switch to the context for a folder, creating it if needed.
    Open {
        #[arg(value_hint = ValueHint::DirPath)]
        path: Option<String>,
    },
    /// Change a context's folder.
    SetRoot {
        #[arg(value_hint = ValueHint::DirPath)]
        path: Option<String>,
        #[arg(long)]
        context: Option<ContextTarget>,
    },
    /// Describe a context.
    Describe {
        text: String,
        #[arg(long)]
        context: Option<ContextTarget>,
    },
    Rename {
        name: String,
        #[arg(long)]
        context: Option<ContextTarget>,
    },
    /// Close a context and its panes.
    Close { context: Option<ContextTarget> },
    /// Hide a context without closing it.
    Park { context: Option<ContextTarget> },
    /// Show a parked context again.
    Unpark { context: ContextTarget },
}

#[derive(Subcommand)]
pub enum HostCmd {
    /// Start the app and wait until it is ready.
    Start {
        #[arg(long, value_name = "SECONDS")]
        timeout_secs: Option<u64>,
        /// Do not restore or save the workspace.
        #[arg(long)]
        ephemeral: bool,
        /// Start without taking focus.
        #[arg(long)]
        background: bool,
    },
    /// Save everything and quit the app.
    Stop,
    /// Stop the app and start it again.
    Restart {
        #[arg(long, short)]
        yes: bool,
        #[arg(long, hide = true)]
        after_pid: Option<std::num::NonZeroU32>,
    },
    /// Whether the app is running, and which version.
    Status,
    /// Press a key in the app itself, such as `cmd+1`.
    Key { key: String },
    /// Save a picture of the window, or of one pane.
    Screenshot {
        #[arg(long)]
        pane: Option<PaneTarget>,
        #[arg(long, short, value_hint = ValueHint::FilePath)]
        output: Option<String>,
    },
    /// Write a line to the app's log.
    Log {
        message: String,
        #[arg(long, default_value = "cli")]
        source: String,
    },
}

#[derive(Subcommand)]
pub enum ConfigCmd {
    /// Check the settings file for mistakes.
    Check,
    /// Open the settings file in your editor.
    Edit,
    /// Print one setting.
    Get { key: String },
    /// Change settings: `plexi config set font_size=14`.
    Set {
        #[arg(required = true, value_name = "KEY=VALUE")]
        pairs: Vec<String>,
    },
    /// List every setting.
    List,
    /// Put the settings file back to its defaults.
    Reset,
    /// Make the running app read its settings again.
    Reload,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn named(names: &[(u64, &str)]) -> Vec<(u64, String)> {
        names.iter().map(|(id, n)| (*id, n.to_string())).collect()
    }

    #[test]
    fn the_grammar_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn a_word_that_is_not_a_command_is_a_folder() {
        let cli = Cli::try_parse_from(["plexi", "some-folder"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.folder.as_deref(), Some("some-folder"));
    }

    #[test]
    fn a_pane_command_keeps_its_own_flags() {
        let cli = Cli::try_parse_from(["plexi", "pane", "new", "--down", "--", "ls", "-la"]);
        let Some(Commands::Pane {
            cmd: PaneCmd::New { down, command, .. },
        }) = cli.unwrap().command
        else {
            panic!("expected pane new");
        };
        assert!(down);
        assert_eq!(command, ["ls", "-la"]);
    }

    #[test]
    fn targets_resolve_by_number_then_name_then_unique_start() {
        let panes = named(&[(1, "server"), (2, "server-logs"), (3, "tests")]);
        let find = |query| resolve_target_from_candidates("pane", query, &panes);
        assert_eq!(find("9"), Ok(9));
        assert_eq!(find("server"), Ok(1));
        assert_eq!(find("te"), Ok(3));
        assert!(find("serv").unwrap_err().contains("ambiguous"));
        assert!(find("nope").unwrap_err().contains("nearby"));
    }
}
