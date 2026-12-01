use super::*;
use crate::cli::front::{self, Outcome};
use clap::CommandFactory;

/// Two installed channels, and a bare binary that adopted one.
const COMMANDS: &[&str] = &[
    "plexi-pr-7",
    "plexi-beta",
    "plexi",
    "PLEXI_CHANNEL=alpha plexi",
];

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || "`'\"()[],;/~$".contains(c))
        .filter(|word| !word.is_empty())
}

/// Fails on a command or profile of any channel but the one `command` names.
pub(crate) fn assert_only_commands_of(command: &str, text: &str) {
    let mut rest = text.replace(command, "");
    // `--profile lab` keeps its logs in `.plexi-lab`.
    if let Some((_, profile)) = command.split_once(" --profile ") {
        rest = rest.replace(&format!(".plexi-{profile}"), "");
    }
    // How the SDK reference writes whichever profile this is.
    rest = rest.replace(".plexi-<channel>", "");
    let own_dir = format!(".{}", command.split(' ').next().unwrap());
    for word in words(&rest) {
        let word = word.trim_end_matches(['.', ':']);
        assert!(
            !word.starts_with("plexi-") && (!word.starts_with(".plexi-") || word == own_dir),
            "{command}: names {word}"
        );
        assert!(
            !word.contains("PLEXI_CHANNEL") && !word.contains("PLEXI_SOCKET"),
            "{command}: {word}"
        );
        assert!(
            word != "plexi" || command.ends_with("plexi"),
            "{command}: a bare plexi command"
        );
    }
}

fn pages(command: &str) -> Vec<(&'static str, String)> {
    std::iter::once(("", page(command, None, None).unwrap()))
        .chain(
            topic_names()
                .into_iter()
                .map(|topic| (topic, page(command, Some(topic), None).unwrap())),
        )
        .collect()
}

fn parse(line: &str) -> Outcome {
    let argv: Vec<std::ffi::OsString> = line.split_whitespace().map(Into::into).collect();
    front::parse(&argv).outcome
}

#[test]
fn the_front_end_answers_the_guide_itself() {
    for (line, topic, symbol) in [
        ("plexi-pr-7 plugin guide", None, None),
        ("plexi-pr-7 plugin guide http", Some("http"), None),
        (
            "plexi-pr-7 plugin guide sdk Button",
            Some("sdk"),
            Some("Button"),
        ),
    ] {
        let Outcome::Guide {
            topic: got_topic,
            symbol: got_symbol,
            ..
        } = parse(line)
        else {
            panic!("{line}: not a display outcome, so it would reach the profile and the host")
        };
        assert_eq!(
            (got_topic.as_deref(), got_symbol.as_deref()),
            (topic, symbol)
        );
    }
    assert!(matches!(
        parse("plexi plugin guide --help"),
        Outcome::Help(_)
    ));
    assert!(matches!(
        parse("plexi plugin guide sdk Button extra"),
        Outcome::UsageError(_)
    ));
}

#[test]
fn root_and_plugin_help_lead_to_the_guide_in_the_invoked_name() {
    for bin in ["plexi-pr-7", "plexi-beta"] {
        let root = crate::cli::help::public_command(bin);
        let mut plugin = root.find_subcommand("plugin").unwrap().clone();
        let pointer = format!("{bin} plugin guide");
        for (text, what) in [
            (crate::cli::help::grouped_help(&root, bin, true), "root"),
            (plugin.render_help().to_string(), "plugin"),
            (
                plugin
                    .find_subcommand_mut("init")
                    .unwrap()
                    .render_long_help()
                    .to_string(),
                "plugin init",
            ),
            (
                plugin
                    .find_subcommand_mut("check")
                    .unwrap()
                    .render_long_help()
                    .to_string(),
                "plugin check",
            ),
        ] {
            assert!(text.contains(&pointer), "{what} help of {bin}: {text}");
            if what != "root" {
                assert_only_commands_of(bin, &text);
            }
        }
    }
}

#[test]
fn every_page_names_only_the_commands_of_the_build_that_printed_it() {
    for command in COMMANDS {
        for (topic, text) in pages(command) {
            assert!(!text.is_empty(), "{topic}");
            assert_only_commands_of(command, &text);
        }
        let first = page(command, None, None).unwrap();
        assert!(first.contains(&format!("  {command} plugin init myplugin\n")));
    }
}

/// The blocks of AUTHORING.md the guide leaves out, by how they open. A new
/// one fails here: write its commands as `plexi ...` instead.
#[test]
fn the_guide_leaves_out_only_the_known_channel_blocks() {
    let mut left_out = Vec::new();
    for section in SECTIONS.iter() {
        let mut depth = 0;
        for (event, range) in Parser::new(section.markdown).into_offset_iter() {
            match event {
                Event::Start(_) => {
                    depth += 1;
                    let block = &section.markdown[range];
                    if depth == 1 && names_a_channel(block) {
                        left_out
                            .push((section.name.as_str(), block.lines().take(2).last().unwrap()));
                    }
                }
                Event::End(_) => depth -= 1,
                _ => {}
            }
        }
    }
    assert_eq!(
        left_out,
        [
            (
                "scaffold-never-hand-write",
                "plexi plugin init myapp          # or plexi-pr-<N> plugin init myapp on a PR build"
            ),
            ("dev-test-loop", "tooling:"),
            (
                "dev-test-loop",
                "PLEXI_CHANNEL=alpha plexi plugin check . --png-dir render-output/check"
            ),
            ("dev-test-loop", "socket explicitly:"),
        ]
    );
    for topic in ["scaffold-never-hand-write", "dev-test-loop"] {
        let text = page("plexi-pr-7", Some(topic), None).unwrap();
        assert_eq!(
            text.matches("plexi-pr-7 plugin test .").count(),
            1 + usize::from(topic == "dev-test-loop"),
            "{text}"
        );
        assert!(text.contains("plexi-pr-7 view render . --png"), "{text}");
    }
}

/// The commands on the first screen run as printed.
#[test]
fn every_first_screen_command_is_accepted_by_this_build() {
    let mut seen = Vec::new();
    for line in page("plexi-pr-7", None, None).unwrap().lines() {
        let Some(command) = line
            .strip_prefix("  ")
            .filter(|l| l.starts_with("plexi-pr-7 "))
        else {
            continue;
        };
        match parse(command) {
            Outcome::Run(run) => seen.push(run.surface.path.join(" ")),
            Outcome::UsageError(_) => panic!("{command}"),
            _ => panic!("{command}: does not run"),
        }
    }
    assert_eq!(
        seen,
        [
            "plugin init",
            "plugin init",
            "plugin test",
            "view render",
            "view render",
            "plugin check",
            "view open"
        ]
    );
}

/// Every `plexi ...` command written anywhere in the guide is one this build
/// shows in its help.
#[test]
fn every_command_the_guide_mentions_exists() {
    let mut root =
        crate::cli::help::gate_command(crate::cli::args::Cli::command(), |_| true, "plexi");
    root.build();
    let mut checked = 0;
    for section in SECTIONS.iter() {
        for (event, _) in Parser::new(section.markdown).into_offset_iter() {
            let (Event::Code(text) | Event::Text(text)) = event else {
                continue;
            };
            for line in text.lines() {
                let line = line.trim();
                let line = line.split(" plexi ").last().unwrap_or(line);
                let Some(rest) = line.strip_prefix("plexi ") else {
                    continue;
                };
                // The guide names this one to say it does not exist.
                if rest.starts_with("plugin build") {
                    continue;
                }
                let mut node = &root;
                let mut named = 0;
                for word in rest.split_whitespace() {
                    let Some(sub) = node.find_subcommand(word) else {
                        break;
                    };
                    assert!(!sub.is_hide_set(), "`plexi {rest}` is hidden");
                    node = sub;
                    named += 1;
                }
                assert!(
                    named > 0 && !(node.is_subcommand_required_set() && node.has_subcommands()),
                    "`plexi {rest}` ({}) is not a command of this build",
                    section.name
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 10, "found only {checked} commands");
}

#[test]
fn a_page_shows_no_comment_and_no_link_into_the_source_tree() {
    for (topic, text) in pages("plexi-pr-7") {
        assert!(!text.contains("<!--"), "{topic}: {text}");
        for (event, _) in Parser::new(&text).into_offset_iter() {
            if let Event::Start(Tag::Link { dest_url, .. }) = event {
                assert!(dest_url.contains("://"), "{topic}: {dest_url}");
            }
        }
    }
    let manifest = page("plexi-pr-7", Some("manifest"), None).unwrap();
    assert!(
        manifest.contains("`plexi-pr-7 plugin guide plugin-manifest`"),
        "{manifest}"
    );
}

#[test]
fn topic_names_are_unique_and_the_first_screen_lists_each() {
    let names = topic_names();
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len(), "{names:?}");
    let first = page("plexi", None, None).unwrap();
    for name in names {
        assert!(
            first
                .lines()
                .any(|line| line.trim_start().split(' ').next() == Some(name)),
            "{name} is not listed: {first}"
        );
    }
}

#[test]
fn the_sdk_topic_looks_up_one_symbol() {
    let entry = page("plexi", Some(SDK), Some("HttpFetch")).unwrap();
    assert!(entry.starts_with("### `HttpFetch`"), "{entry}");
    assert_eq!(entry.matches("### ").count(), 1, "{entry}");
    assert!(page("plexi", Some(SDK), Some("read_bytes"))
        .unwrap()
        .starts_with("### `read_bytes("));

    let error = page("plexi-pr-7", Some(SDK), Some("HttpRequest")).unwrap_err();
    assert!(error.contains("HttpRequest"), "{error}");
    assert!(error.contains("plexi-pr-7 plugin guide sdk"), "{error}");
    assert_only_commands_of("plexi-pr-7", &error);
    let error = page("plexi", Some("http"), Some("Button")).unwrap_err();
    assert!(error.contains("only the sdk topic"), "{error}");
    let error = page("plexi", Some("nope"), None).unwrap_err();
    assert!(
        error.contains("nope") && error.contains("app-contract"),
        "{error}"
    );
}

/// Every effect, event and component an example imports is in the reference
/// the same build prints.
#[test]
fn every_symbol_an_example_imports_is_in_the_sdk_reference() {
    let mut checked = 0;
    for (name, source) in EXAMPLES {
        for line in source.lines() {
            let Some((module, symbols)) = line
                .strip_prefix("from plexi_sdk.")
                .and_then(|rest| rest.split_once(" import "))
            else {
                continue;
            };
            for symbol in symbols.split(',').map(str::trim) {
                // The reference lists the effects, events and components; the
                // tree base class is described in the guide itself.
                if symbol == "Component" {
                    continue;
                }
                symbol_reference(symbol)
                    .unwrap_or_else(|error| panic!("{name} imports {module}.{symbol}: {error}"));
                checked += 1;
            }
        }
    }
    assert!(checked > 20, "found only {checked} imports");
}

/// What an example's docstring gives under `heading`.
fn docstring_block(source: &str, heading: &str) -> Option<String> {
    let (_, rest) = source.split_once(&format!("\n{heading}:\n"))?;
    let lines: Vec<&str> = rest
        .lines()
        .take_while(|line| line.starts_with("    "))
        .map(|line| &line[4..])
        .collect();
    Some(lines.join("\n"))
}

/// Build each example the way the first screen says to: a new scaffold, with
/// the printed `main.py` and the manifest and fixture lines it gives.
pub(crate) fn for_each_example(check: impl Fn(&str, &std::path::Path)) {
    let mut with_manifest_lines = Vec::new();
    for (name, _) in EXAMPLES {
        let dir = tempfile::tempdir().unwrap();
        let plugin = dir.path().join("example");
        std::fs::create_dir(&plugin).unwrap();
        crate::cli::plugin::scaffold_python_plugin(&plugin, "example", "plexi-pr-7").unwrap();
        let source = page("plexi-pr-7", Some(name), None).unwrap();
        if let Some(lines) = docstring_block(&source, "Manifest") {
            let path = plugin.join("manifest.toml");
            let mut manifest: toml::Table =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            merge(&mut manifest, toml::from_str(&lines).unwrap());
            std::fs::write(&path, toml::to_string(&manifest).unwrap()).unwrap();
            with_manifest_lines.push(*name);
        }
        let fixture = docstring_block(&source, "fixtures/state.json")
            .unwrap_or_else(|| panic!("{name} gives no fixtures/state.json"));
        std::fs::write(plugin.join("fixtures/state.json"), fixture).unwrap();
        std::fs::write(plugin.join("main.py"), source).unwrap();
        check(name, &plugin);
    }
    assert_eq!(with_manifest_lines, ["http", "saved-state"]);
}

fn merge(into: &mut toml::Table, from: toml::Table) {
    for (key, value) in from {
        match (into.get_mut(&key), value) {
            (Some(toml::Value::Table(old)), toml::Value::Table(new)) => merge(old, new),
            (_, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// Every example on disk is a topic, so none is tested but never shown.
#[test]
fn every_example_file_is_a_topic() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sdk/python/examples");
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "py"))
        .map(|path| {
            path.file_stem()
                .unwrap()
                .to_string_lossy()
                .replace('_', "-")
        })
        .collect();
    files.sort();
    let mut topics: Vec<&str> = EXAMPLES.iter().map(|(name, _)| *name).collect();
    topics.sort_unstable();
    assert_eq!(files, topics);
}

/// The existing-plugin path is the one the first screen warns about: `init`
/// refuses a directory that holds a plugin and leaves its files alone.
#[test]
fn adopting_an_existing_plugin_changes_none_of_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("mine");
    std::fs::create_dir(&plugin).unwrap();
    crate::cli::plugin::scaffold_python_plugin(&plugin, "mine", "plexi-pr-7").unwrap();
    std::fs::write(
        plugin.join("main.py"),
        page("plexi", Some("list"), None).unwrap(),
    )
    .unwrap();
    std::fs::remove_file(plugin.join("plexi.scaffold.toml")).unwrap();
    let read = |dir: &std::path::Path| {
        [
            "main.py",
            "manifest.toml",
            "AGENTS.md",
            "tests/test_plugin.py",
        ]
        .map(|file| std::fs::read_to_string(dir.join(file)).unwrap())
    };
    let before = read(&plugin);
    assert_eq!(crate::cli::plugin_adopt(plugin.to_str().unwrap()), 0);
    assert_eq!(read(&plugin), before);
    assert!(plugin.join("plexi.scaffold.toml").is_file());
}

/// The names `scripts/require_test_hook_binary.py` refuses in a release binary.
fn test_hook_names() -> Vec<String> {
    let scripts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts");
    let out = std::process::Command::new("python3")
        .arg("-B")
        .arg("-c")
        .arg("import require_test_hook_binary as guard; print(*[n.decode() for n in guard.HOOK_NAMES], sep='\\n')")
        .env("PYTHONPATH", scripts)
        .output()
        .expect("python3 reads the guard script");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

/// A release install refuses a binary that holds a test hook's name, and a
/// person on a release build cannot use one, so no embedded text may name one.
#[test]
fn no_embedded_guide_text_names_a_test_hook() {
    let names = test_hook_names();
    assert!(
        names.contains(&"PLEXI_PICKER_SCRIPT".to_string()),
        "{names:?}"
    );
    let texts = [
        ("AUTHORING.md", AUTHORING),
        ("start", START),
        ("work", WORK),
    ]
    .into_iter()
    .chain(EXAMPLES.iter().copied())
    .chain(REFERENCES.iter().map(|(name, _, text)| (*name, *text)));
    let mut found = Vec::new();
    for (text_name, text) in texts {
        for name in &names {
            if text.contains(name.as_str()) {
                found.push(format!("{text_name} names {name}"));
            }
        }
    }
    assert!(found.is_empty(), "{found:?}");
}

/// The embedded guide is AUTHORING.md minus exactly this passage.
#[test]
fn the_embedded_guide_drops_only_the_test_host_passage() {
    let source = include_str!("../../sdk/python/AUTHORING.md");
    let dropped = "\
Production shows a native dialog, which no test can click. Headless drivers
script the picker instead: launch the host with `PLEXI_PICKER_SCRIPT`
pointing at a JSON array of `{\"paths\": [...]}` / `{\"cancel\": true}` outcomes
(consumed in order, per pane), or use a scene's `picker_script` key
(`tests/scenes/file-picker.toml`).

";
    assert_eq!(source.matches(dropped).count(), 1);
    assert_eq!(AUTHORING, source.replacen(dropped, "", 1));
}
