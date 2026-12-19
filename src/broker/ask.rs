//! The typed ask (stint 2038): what a pending approval would allow, as data.
//!
//! A filer builds the [`Ask`] from the same typed values it binds, so every
//! field a scope shows is part of the binding. The exceptions are claims and
//! host observations, typed as such: [`Command::changes`], [`Scope::Run`]'s
//! `declares`, [`Command::mark`] and [`Fact`]. Strings are kept raw; escaping
//! happens only when they are drawn ([`Scope::object`]).

use std::path::PathBuf;

use serde::Serialize;

use crate::host::guest_text::escape_untrusted;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Ask {
    pub scopes: Vec<Scope>,
    /// What the broker accepts, narrowest first; `lifetimes[0]` is the
    /// default. Filled by the monitor when the ask is filed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lifetimes: Vec<Lifetime>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<Fact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "verb", rename_all = "snake_case")]
pub enum Scope {
    Run {
        program: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        resolved: Option<Resolved>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        commands: Vec<Command>,
        /// What the program says it touches. Plexi does not enforce it.
        #[serde(skip_serializing_if = "Option::is_none")]
        declares: Option<Declared>,
    },
    Read {
        target: Target,
    },
    Write {
        target: Target,
    },
    /// `*` is any host.
    Connect {
        hosts: Vec<String>,
    },
    /// No names: every secret saved for `place`.
    Secret {
        #[serde(skip_serializing_if = "Vec::is_empty")]
        names: Vec<String>,
        place: String,
        /// The environment variable the value is handed over as.
        #[serde(skip_serializing_if = "Option::is_none")]
        env: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        change: Option<SecretChange>,
    },
    Type {
        pane: u64,
    },
    /// Prompts go to the AI backend, which is remote: OpenRouter is the only
    /// one Plexi has.
    Ai,
    Timer,
    Load {
        plugins: Plugins,
        path: PathBuf,
    },
    /// A tool none of the other verbs describes, with each argument as data.
    Use {
        tool: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        args: Vec<(String, String)>,
    },
}

/// Which plugins a load allow covers: the grant, not the plugin that asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Plugins {
    /// This installed plugin, bound to its captured image.
    Id(String),
    /// Every plugin in the folder, including later changes.
    Every,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Resolved {
    pub path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Command {
    /// The plugin's operation id this command runs, when it runs one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// Arguments after the program, one element each, exactly as run.
    pub argv: Vec<String>,
    /// The definition says it changes data. A claim.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub changes: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark: Option<Mark>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    /// Approved before, and the program, package or definition differs now.
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Declared {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fs_read: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fs_write: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub net_hosts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Target {
    Workspace,
    Path(PathBuf),
    Pane(u64),
    Context(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretChange {
    Set,
    Delete,
}

/// What the host observed or knows about the grant when it filed the ask.
/// Not part of the binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "fact", rename_all = "snake_case")]
pub enum Fact {
    /// Who the host found behind an outside connection.
    Caller { label: String },
    /// How many saved secrets the decision shares; `None` when unreadable.
    SavedSecrets { count: Option<usize> },
    /// How many secrets the folder's own files ask for by name.
    FilesAskFor { count: Option<usize> },
    /// An approved folder holds the same workspace id.
    SameIdAs { folder: PathBuf, present: bool },
    /// The plugin whose load filed the ask. Its id is self-declared.
    AskedToLoad { plugin: String },
    /// Distinguishes pending starts of different contents in the same folder.
    PluginImage { fingerprint: String },
    /// Terminals open in the folder before the allow do not get its secrets.
    ReopenTerminals,
    /// The name of the context the target is in.
    InContext { id: u64, name: String },
}

/// How long an allow lasts, narrowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifetime {
    Once,
    /// Until the asking pane closes.
    Pane,
    /// Until this host session ends.
    Session,
    #[serde(rename = "days_30")]
    Days30,
    /// Until revoked: an installed image or a folder.
    Standing,
}

impl Ask {
    pub fn new(scopes: Vec<Scope>) -> Self {
        Self {
            scopes,
            ..Self::default()
        }
    }

    /// A plugin consent capability. The match is exhaustive, so a new
    /// capability cannot ship without a scope.
    pub fn capability(capability: &str, host_scope: Option<&str>) -> Self {
        use crate::app::permissions::Capability as C;
        let scope = match C::try_from(capability) {
            Ok(C::FsRead) => Scope::Read {
                target: Target::Workspace,
            },
            Ok(C::FsWrite) => Scope::Write {
                target: Target::Workspace,
            },
            Ok(C::NetHttp) => Scope::Connect {
                hosts: host_scope
                    .unwrap_or("*")
                    .split(',')
                    .map(str::to_string)
                    .collect(),
            },
            Ok(C::Timer) => Scope::Timer,
            Ok(C::AiQuery) => Scope::Ai,
            Ok(
                C::SecretsGet
                | C::PipeOpen
                | C::SpawnView
                | C::AudioRecord
                | C::AudioPlayback
                | C::GpuRender
                | C::VideoPlayback
                | C::MidiIn
                | C::MidiOut
                | C::TerminalBindings
                | C::FsPick
                | C::PanesSpawn
                | C::PanesRead
                | C::PanesControl
                | C::PermissionsManage
                | C::LogsRead
                | C::McpClient
                | C::CliOperations
                | C::AgentsFollow,
            )
            | Err(_) => Scope::Use {
                tool: capability.to_string(),
                args: Vec::new(),
            },
        };
        Self::new(vec![scope])
    }

    /// The ask for a request whose filer passed none, read from the request
    /// it binds: every field shown comes from `input_json`, which the
    /// fingerprint covers.
    pub fn from_request(tool: &str, input_json: &str) -> Self {
        let input: serde_json::Value = serde_json::from_str(input_json).unwrap_or_default();
        let text = |key: &str| input[key].as_str().map(str::to_string);
        if super::command_secret_tool(tool) {
            // Single-name requests bind the keychain account and a workspace's
            // folder (stint 1288); command requests still name `scope`.
            let global = crate::workspace::secrets::keychain_user_name("");
            let place = text("scope")
                .or_else(|| text("folder"))
                .or_else(|| {
                    text("account")
                        .filter(|account| account.starts_with(&global))
                        .map(|_| "global".to_string())
                })
                .unwrap_or_default();
            let names = match input["names"].as_array() {
                Some(names) => names
                    .iter()
                    .map(|name| {
                        name.as_str()
                            .map_or_else(|| name.to_string(), str::to_string)
                    })
                    .collect(),
                None => text("name").into_iter().collect(),
            };
            let secret = Scope::Secret {
                names,
                place,
                env: text("route_name"),
                change: match tool {
                    "secret.set" => Some(SecretChange::Set),
                    "secret.delete" => Some(SecretChange::Delete),
                    _ => None,
                },
            };
            let mut scopes = vec![secret];
            if let Some(command) = text("command") {
                scopes.push(Scope::Run {
                    program: command,
                    resolved: None,
                    commands: Vec::new(),
                    declares: None,
                });
            }
            let mut ask = Self::new(scopes);
            if let Some(label) = text("caller") {
                ask.facts.push(Fact::Caller { label });
            }
            return ask;
        }
        if tool == "pane.send" {
            if let Some(pane) = input["pane_id"].as_u64() {
                return Self::new(vec![Scope::Type { pane }]);
            }
        }
        if tool == <super::permit::ReadDashboard as super::permit::Operation>::NAME {
            if let Some(workspace) = text("workspace") {
                return Self::new(vec![Scope::Read {
                    target: Target::Path(workspace.into()),
                }]);
            }
        }
        let args = input
            .as_object()
            .map(|object| {
                object
                    .iter()
                    .map(|(key, value)| {
                        let value = value
                            .as_str()
                            .map_or_else(|| value.to_string(), str::to_string);
                        (key.clone(), value)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self::new(vec![Scope::Use {
            tool: tool.to_string(),
            args,
        }])
    }

    /// One line for a bell row, a record summary or a log.
    /// Who the host found behind an outside connection, when it recorded one.
    pub fn caller(&self) -> Option<&str> {
        self.facts.iter().find_map(|fact| match fact {
            Fact::Caller { label } => Some(label.as_str()),
            _ => None,
        })
    }

    pub fn summary(&self) -> String {
        self.scopes
            .iter()
            .map(Scope::line)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Count of scopes by verb, for traces: `run=1 connect=1`.
    pub fn verb_counts(&self) -> String {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for scope in &self.scopes {
            match counts.iter_mut().find(|(verb, _)| *verb == scope.key()) {
                Some((_, n)) => *n += 1,
                None => counts.push((scope.key(), 1)),
            }
        }
        counts
            .iter()
            .map(|(verb, n)| format!("{verb}={n}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The full text the decision overlay draws until the scope modal lands:
    /// one line per scope, command and fact, each value escaped onto its line.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for scope in &self.scopes {
            let Scope::Run {
                program,
                resolved,
                commands,
                declares,
            } = scope
            else {
                lines.push(scope.line());
                continue;
            };
            lines.push(format!("Run {}", cell(program)));
            if let Some(resolved) = resolved {
                lines.push(format!(
                    "  {} (sha256 {})",
                    cell(&resolved.path.display().to_string()),
                    resolved.sha256
                ));
            }
            for command in commands {
                let mut line = format!("  {}", argv(&command.argv));
                if let Some(operation) = &command.operation {
                    line.push_str(&format!("  (operation {})", cell(operation)));
                }
                if command.changes {
                    line.push_str("  [changes data]");
                }
                if command.mark == Some(Mark::Changed) {
                    line.push_str("  [CHANGED SINCE YOU APPROVED THIS]");
                }
                lines.push(line);
            }
            if let Some(declares) = declares {
                let list = |items: &[String]| {
                    if items.is_empty() {
                        "none".to_string()
                    } else {
                        items
                            .iter()
                            .map(|item| cell(item))
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                };
                lines.push(format!(
                    "  declares, not enforced: read {}; write {}; network {}",
                    list(&declares.fs_read),
                    list(&declares.fs_write),
                    list(&declares.net_hosts)
                ));
            }
        }
        for fact in &self.facts {
            lines.push(fact.line());
        }
        for scope in &self.scopes {
            if let Scope::Run { program, .. } = scope {
                lines.push(format!(
                    "Runs as you. Plexi does not sandbox {}.",
                    cell(program)
                ));
            }
        }
        lines
    }
}

impl Scope {
    /// The fixed host word drawn for this scope.
    pub fn verb(&self) -> &'static str {
        match self {
            Self::Run { .. } => "Run",
            Self::Read { .. } => "Read",
            Self::Write { .. } => "Write",
            Self::Connect { .. } => "Connect",
            Self::Secret { .. } => "Secret",
            Self::Type { .. } => "Type",
            Self::Ai => "AI",
            Self::Timer => "Timer",
            Self::Load { .. } => "Load",
            Self::Use { .. } => "Use",
        }
    }

    fn key(&self) -> &'static str {
        match self {
            Self::Run { .. } => "run",
            Self::Read { .. } => "read",
            Self::Write { .. } => "write",
            Self::Connect { .. } => "connect",
            Self::Secret { .. } => "secret",
            Self::Type { .. } => "type",
            Self::Ai => "ai",
            Self::Timer => "timer",
            Self::Load { .. } => "load",
            Self::Use { .. } => "use",
        }
    }

    /// The exact object, in full, as one line: requester and filesystem
    /// strings are escaped so they cannot add a line, a mark or a warning.
    pub fn object(&self) -> String {
        match self {
            Self::Run {
                program, commands, ..
            } => match commands.as_slice() {
                [] => cell(program),
                [one] => format!("{} {}", cell(program), argv(&one.argv)),
                many => format!("{} ({} commands)", cell(program), many.len()),
            },
            Self::Read { target } | Self::Write { target } => target.object(),
            Self::Connect { hosts } => hosts
                .iter()
                .map(|host| {
                    if host == "*" {
                        "any host".into()
                    } else {
                        cell(host)
                    }
                })
                .collect::<Vec<_>>()
                .join(", "),
            Self::Secret {
                names,
                place,
                env,
                change,
            } => {
                let mut text = match change {
                    Some(SecretChange::Set) => "set ".to_string(),
                    Some(SecretChange::Delete) => "delete ".to_string(),
                    None => String::new(),
                };
                if names.is_empty() {
                    text.push_str("every saved secret");
                } else {
                    text.push_str(
                        &names
                            .iter()
                            .map(|name| cell(name))
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                }
                text.push_str(&format!(" in {}", cell(place)));
                if let Some(env) = env {
                    text.push_str(&format!(" as {}", cell(env)));
                }
                text
            }
            Self::Type { pane } => format!("text into pane {pane}"),
            Self::Ai => "prompts leave this computer".to_string(),
            Self::Timer => "wake itself later".to_string(),
            Self::Load { plugins, path } => {
                let path = cell(&path.display().to_string());
                match plugins {
                    Plugins::Id(id) => format!(
                        "plugin {} from {path} with these contents only",
                        cell(id)
                    ),
                    Plugins::Every => {
                        format!("every plugin in {path}, including later changes")
                    }
                }
            }
            Self::Use { tool, args } => {
                let mut text = cell(tool);
                for (key, value) in args {
                    text.push_str(&format!(" {}={}", cell(key), arg(value)));
                }
                text
            }
        }
    }

    pub fn line(&self) -> String {
        format!("{} {}", self.verb(), self.object())
    }

    /// Whether allowing it can change something or send something off this
    /// computer: the modal's amber dot. A tool no verb describes counts.
    pub fn alters(&self) -> bool {
        !matches!(self, Self::Read { .. } | Self::Timer)
    }
}

impl Target {
    fn object(&self) -> String {
        match self {
            Self::Workspace => "this workspace".to_string(),
            Self::Path(path) => cell(&path.display().to_string()),
            Self::Pane(id) => format!("pane {id}"),
            Self::Context(id) => format!("context {id}"),
        }
    }
}

impl Fact {
    pub fn line(&self) -> String {
        let count = |count: &Option<usize>, one: &str, many: &str| match count {
            Some(1) => format!("1 {one}"),
            Some(n) => format!("{n} {many}"),
            None => format!("an unknown number of {many}"),
        };
        match self {
            Self::Caller { label } => format!("Asked by {}.", cell(label)),
            Self::SavedSecrets { count: n } => {
                format!("Shares {}.", count(n, "saved secret", "saved secrets"))
            }
            Self::FilesAskFor { count: n } => format!(
                "Its own files ask for {}, which can include global ones.",
                count(n, "secret by name", "secrets by name")
            ),
            Self::SameIdAs { folder, present } => format!(
                "Same workspace id as {}{}.",
                cell(&folder.display().to_string()),
                if *present {
                    ""
                } else {
                    ", which is no longer there"
                }
            ),
            Self::AskedToLoad { plugin } => format!(
                "{} (name is self-declared) asked to load from there.",
                cell(plugin)
            ),
            Self::PluginImage { fingerprint } => {
                format!("Package {}. Changes require a new approval.", cell(fingerprint))
            }
            Self::ReopenTerminals => {
                "Reopen terminals already open in it to give them the secrets.".to_string()
            }
            Self::InContext { id, name } => format!("In context {} (#{id}).", cell(name)),
        }
    }
}

/// A requester or filesystem string as one line of data.
fn cell(text: &str) -> String {
    escape_untrusted(text, false)
}

/// One argument, quoted when its bounds would otherwise be unclear.
fn arg(text: &str) -> String {
    let escaped = cell(text);
    if escaped.is_empty() || escaped.contains(|c: char| c.is_whitespace() || c == '"') {
        format!("\"{}\"", escaped.replace('"', "\\\""))
    } else {
        escaped
    }
}

/// Arguments as one line, each escaped and quoted when its bounds would
/// otherwise be unclear.
pub fn argv(argv: &[String]) -> String {
    argv.iter()
        .map(|item| arg(item))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The fixture card of the stint's first test: one Run of four commands, one
/// Connect and one Timer.
#[cfg(test)]
pub(crate) fn run_fixture() -> Ask {
    let command = |argv: &[&str], changes: bool| Command {
        operation: None,
        argv: argv.iter().map(|arg| arg.to_string()).collect(),
        changes,
        mark: None,
    };
    Ask::new(vec![
        Scope::Run {
            program: "stint".into(),
            resolved: None,
            commands: vec![
                command(&["set", "--priority=p1", "--", "task one"], true),
                command(&["show", "2038"], false),
                command(&["list", "--json"], false),
                command(&["--version"], false),
            ],
            declares: None,
        },
        Scope::Connect {
            hosts: vec!["api.github.com".into()],
        },
        Scope::Timer,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_strings_stay_one_escaped_object_cell() {
        let hostile = "a\nRun rm -rf /\u{1b}[31m\rAllow\u{202e}";
        let scopes = [
            Scope::Run {
                program: hostile.into(),
                resolved: None,
                commands: vec![],
                declares: None,
            },
            Scope::Run {
                program: "git".into(),
                resolved: None,
                commands: vec![Command {
                    operation: None,
                    argv: vec![hostile.into()],
                    changes: false,
                    mark: None,
                }],
                declares: None,
            },
            Scope::Connect {
                hosts: vec![hostile.into()],
            },
            Scope::Load {
                plugins: Plugins::Id("probe".into()),
                path: PathBuf::from(format!("/tmp/{hostile}")),
            },
        ];
        for scope in scopes {
            let object = scope.object();
            assert!(
                !object.contains(['\n', '\r', '\u{1b}', '\u{202e}']),
                "{object:?}"
            );
            assert!(
                object.contains("\\n") && object.contains("\\u{1b}"),
                "{object:?}"
            );
            let ask = Ask::new(vec![scope.clone()]);
            let lines = ask.lines();
            // A Run adds only its own warning line; nothing else appears.
            let expected = if matches!(scope, Scope::Run { ref commands, .. } if commands.is_empty())
            {
                2
            } else if matches!(scope, Scope::Run { .. }) {
                3
            } else {
                1
            };
            assert_eq!(lines.len(), expected, "{lines:#?}");
            assert!(
                lines.iter().all(|line| !line.contains(['\n', '\r'])),
                "{lines:#?}"
            );
            assert_eq!(ask.summary().lines().count(), 1);
        }
    }

    #[test]
    fn json_keys_are_additive_and_omitted_when_empty() {
        let mut ask = Ask::new(vec![
            Scope::Run {
                program: "stint".into(),
                resolved: Some(Resolved {
                    path: "/bin/stint".into(),
                    sha256: "ab".into(),
                }),
                commands: vec![Command {
                    operation: None,
                    argv: vec!["set".into(), "--json".into()],
                    changes: true,
                    mark: None,
                }],
                declares: None,
            },
            Scope::Connect {
                hosts: vec!["api.github.com".into()],
            },
            Scope::Timer,
        ]);
        ask.lifetimes = vec![Lifetime::Once, Lifetime::Days30];
        assert_eq!(
            serde_json::to_value(&ask).unwrap(),
            serde_json::json!({
                "scopes": [
                    {"verb":"run","program":"stint",
                     "resolved":{"path":"/bin/stint","sha256":"ab"},
                     "commands":[{"argv":["set","--json"],"changes":true}]},
                    {"verb":"connect","hosts":["api.github.com"]},
                    {"verb":"timer"},
                ],
                "lifetimes": ["once", "days_30"],
            })
        );
        assert_eq!(ask.verb_counts(), "run=1 connect=1 timer=1");
    }
}
