//! `plexi plugin guide`: the plugin authoring guide this build carries.
//!
//! It holds no guide text of its own beyond the first screen. Topics are the
//! sections of `sdk/python/AUTHORING.md`, the runnable plugins in
//! `sdk/python/examples/` and the generated SDK and manifest references, all
//! embedded, so they match this build. Like help it is a front-end outcome:
//! printing it initializes no profile and contacts no host.

use std::ops::Range;
use std::sync::LazyLock;

use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};

/// AUTHORING.md as `build.rs` writes it, without the test-host paragraph.
const AUTHORING: &str = include_str!(concat!(env!("OUT_DIR"), "/plugin_guide.md"));

/// Printed verbatim, so `plugin guide http > main.py` is a working plugin.
/// `sdk/python/tests/test_guide_examples.py` runs each one.
const EXAMPLES: &[(&str, &str)] = &[
    ("http", include_str!("../../sdk/python/examples/http.py")),
    ("list", include_str!("../../sdk/python/examples/list.py")),
    ("form", include_str!("../../sdk/python/examples/form.py")),
    (
        "saved-state",
        include_str!("../../sdk/python/examples/saved_state.py"),
    ),
    (
        "layout",
        include_str!("../../sdk/python/examples/layout.py"),
    ),
];

const SDK: &str = "sdk";
const REFERENCES: &[(&str, &str, &str)] = &[
    (
        SDK,
        "Every effect, event and UI component; add a name for one, as in sdk Button",
        include_str!("../../website/src/content/docs/sdk.md"),
    ),
    (
        "plugin-manifest",
        "Capability ids and what manifest.toml accepts",
        include_str!("../../website/src/content/docs/plugin-manifest.md"),
    ),
];

const START: &str = "\
Build a Plexi plugin

A plugin is a directory with a manifest.toml and one Python file that defines
init, update and view. You edit the source; there is no build step. This guide
is part of the installed command, so it matches this build and works offline.

New plugin (run inside a workspace, or add --global)
  plexi plugin init myplugin
  cd <the directory it prints>

Existing plugin (the directory that holds manifest.toml; never init over it)
  cd <plugin directory>
  plexi plugin init --adopt
  Optional: it only writes plexi.scaffold.toml, which plugin check reads.
";

const WORK: &str = "\
From inside the plugin directory
  plexi plugin test .
      Runs tests/ without a window. Needs uv. Write the failing test first.
  plexi view render . --png --output render-output/shot.png
      Draws the plugin to a picture without a window. Look at it.
  plexi view render . --state fixtures/state.json
      Prints what it draws as JSON, starting from that state.
  plexi plugin check . --png-dir render-output/check
      The final gate: manifest, types, and a render at several sizes. It also
      fails unless a value from fixtures/state.json shows in the view, so
      change that file when main.py changes.
  plexi view open .
      Opens it in a pane beside you. Do this once, when you want to see it
      live: each save after that updates the same pane.
";

const EXAMPLES_INTRO: &str = "\
Examples, each a whole main.py: plexi plugin guide <topic>
  To use one, save it as main.py, copy the manifest.toml and fixtures/state.json
  lines from its first comment, and rewrite tests/test_plugin.py to match.
";

/// Every topic name, in listing order.
fn topic_names() -> Vec<&'static str> {
    let examples = EXAMPLES.iter().map(|(name, _)| *name);
    let sections = SECTIONS.iter().map(|section| section.name.as_str());
    let references = REFERENCES.iter().map(|(name, ..)| *name);
    examples.chain(sections).chain(references).collect()
}

/// Print the guide and return the exit code.
pub fn run(bin: &str, topic: Option<&str>, symbol: Option<&str>) -> i32 {
    use std::io::Write;
    let command = super::help::invoked_command(bin);
    let (out, code) = match page(&command, topic, symbol) {
        Ok(text) => {
            let mut stdout = std::io::stdout();
            let written = stdout
                .write_all(text.as_bytes())
                .and_then(|()| stdout.flush());
            (written, 0)
        }
        Err(message) => (writeln!(std::io::stderr(), "error: {message}"), 1),
    };
    start_log();
    log::info!("plugin_guide: topic={topic:?} symbol={symbol:?} code={code}");
    if let Err(error) = out {
        log::warn!("plugin_guide: output failed: {error}");
    }
    log::logger().flush();
    code
}

/// Trace into the profile's log when the profile exists. Loading settings the
/// usual way would create or migrate the profile, so this only reads them.
fn start_log() {
    let path = crate::config::config_path();
    if !path.is_file() {
        return;
    }
    if let Some(config) = crate::config::PlexiConfig::load_from_path(&path) {
        let log = config.log.unwrap_or_default();
        crate::platform::logging::init(
            log.level_filter().unwrap_or(log::LevelFilter::Info),
            log.retention_days.unwrap_or(30),
            true,
        );
    }
}

/// One page of the guide or why there is none, with every command spelled as
/// `command`.
fn page(command: &str, topic: Option<&str>, symbol: Option<&str>) -> Result<String, String> {
    let named = |text: String| super::help::name_commands(&text, command);
    match (topic, symbol) {
        (None, _) => Ok(first_screen()),
        (Some(SDK), Some(symbol)) => symbol_reference(symbol),
        (Some(topic), Some(_)) => Err(format!("only the sdk topic takes a symbol, not {topic}")),
        (Some(topic), None) => topic_page(topic),
    }
    .map(named)
    .map_err(named)
}

fn topic_page(topic: &str) -> Result<String, String> {
    if let Some((_, source)) = EXAMPLES.iter().find(|(name, _)| *name == topic) {
        return Ok((*source).to_string());
    }
    if let Some((.., markdown)) = REFERENCES.iter().find(|(name, ..)| *name == topic) {
        return Ok(shown(without_front_matter(markdown)));
    }
    let section = SECTIONS
        .iter()
        .find(|section| section.name == topic)
        .ok_or_else(|| {
            format!(
                "no guide topic named {topic}; topics: {}",
                topic_names().join(", ")
            )
        })?;
    Ok(format!(
        "{}\n\
         `sdk.md` is `plexi plugin guide sdk`. Other file names above are in Plexi's own source.\n\
         All topics: plexi plugin guide\n",
        shown(section.markdown)
    ))
}

fn first_screen() -> String {
    let mut out = format!("{START}\n{WORK}\n");
    out.push_str(EXAMPLES_INTRO);
    for (name, source) in EXAMPLES {
        out.push_str(&format!("  {name:<16} {}\n", summary(source)));
    }
    out.push_str("\nGuide: plexi plugin guide <topic>, starting with app-contract\n");
    for section in SECTIONS.iter() {
        out.push_str(&format!("  {}\n", section.name));
    }
    out.push_str("\nReference: plexi plugin guide <topic>\n");
    for (name, about, _) in REFERENCES {
        out.push_str(&format!("  {name:<16} {about}\n"));
    }
    out
}

/// The first line of an example's docstring.
fn summary(source: &str) -> &str {
    source.lines().next().unwrap_or_default().trim_matches('"')
}

struct Section {
    name: String,
    markdown: &'static str,
}

/// The guide's second-level sections.
static SECTIONS: LazyLock<Vec<Section>> = LazyLock::new(|| {
    let headings: Vec<Heading> = headings(AUTHORING)
        .into_iter()
        .filter(|heading| heading.level == HeadingLevel::H2)
        .collect();
    headings
        .iter()
        .enumerate()
        .map(|(n, heading)| {
            let end = headings
                .get(n + 1)
                .map_or(AUTHORING.len(), |next| next.start);
            Section {
                name: slug(&heading.text),
                markdown: &AUTHORING[heading.start..end],
            }
        })
        .collect()
});

fn slug(heading: &str) -> String {
    heading
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join("-")
}

struct Heading {
    level: HeadingLevel,
    text: String,
    start: usize,
}

fn headings(markdown: &str) -> Vec<Heading> {
    let mut found: Vec<Heading> = Vec::new();
    let mut inside = false;
    for (event, range) in Parser::new(markdown).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                inside = true;
                found.push(Heading {
                    level,
                    text: String::new(),
                    start: range.start,
                });
            }
            Event::End(TagEnd::Heading(_)) => inside = false,
            Event::Text(text) | Event::Code(text) if inside => {
                if let Some(heading) = found.last_mut() {
                    heading.text.push_str(&text);
                }
            }
            _ => {}
        }
    }
    found
}

/// The SDK reference entries for `symbol`.
fn symbol_reference(symbol: &str) -> Result<String, String> {
    let Some((.., reference)) = REFERENCES.iter().find(|(name, ..)| *name == SDK) else {
        unreachable!("the sdk reference is in REFERENCES")
    };
    let headings = headings(reference);
    let entries: Vec<&str> = headings
        .iter()
        .enumerate()
        .filter(|(_, heading)| {
            heading.level == HeadingLevel::H3 && heading.text.split('(').next() == Some(symbol)
        })
        .map(|(n, heading)| {
            let end = headings[n + 1..]
                .iter()
                .find(|next| next.level <= HeadingLevel::H3)
                .map_or(reference.len(), |next| next.start);
            &reference[heading.start..end]
        })
        .collect();
    if entries.is_empty() {
        return Err(format!(
            "the SDK reference has no entry named {symbol}; read `plexi plugin guide sdk` for the names"
        ));
    }
    Ok(shown(&entries.join("\n")))
}

fn without_front_matter(markdown: &str) -> &str {
    markdown
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map_or(markdown, |(_, body)| body)
}

/// A block that names one channel is written for people building Plexi. The
/// guide shows this build's commands in its place.
fn names_a_channel(block: &str) -> bool {
    ["PLEXI_CHANNEL", "plexi-alpha", "plexi-beta", "plexi-pr-"]
        .iter()
        .any(|name| block.contains(name))
}

/// Markdown as the terminal shows it: no HTML comments, no links into the
/// source tree, no block about another channel.
fn shown(markdown: &str) -> String {
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let mut depth = 0usize;
    let mut link: Option<(Range<usize>, String, Option<Range<usize>>)> = None;
    let mut work_shown = false;
    for (event, range) in Parser::new(markdown).into_offset_iter() {
        match &event {
            Event::Start(tag) => {
                depth += 1;
                let block = &markdown[range.clone()];
                if matches!(tag, Tag::HtmlBlock) {
                    edits.push((range, String::new()));
                } else if depth == 1 && names_a_channel(block) {
                    let text = if work_shown { "" } else { WORK };
                    work_shown = true;
                    edits.push((range, text.to_string()));
                } else if let Tag::Link { dest_url, .. } = tag {
                    if !dest_url.contains("://") {
                        link = Some((range, dest_url.to_string(), None));
                    }
                }
            }
            Event::End(tag) => {
                depth -= 1;
                if matches!(tag, TagEnd::Link) {
                    if let Some((range, dest, label)) = link.take() {
                        let label = label.map_or("", |label| &markdown[label]);
                        edits.push((range, link_text(&dest, label)));
                    }
                }
            }
            _ => {
                if let Some((.., label)) = &mut link {
                    let start = label.as_ref().map_or(range.start, |label| label.start);
                    *label = Some(start..range.end);
                }
            }
        }
    }
    let mut out = String::new();
    let mut at = 0;
    for (range, text) in edits {
        // An edit inside a replaced block went with it.
        if range.start < at {
            continue;
        }
        out.push_str(&markdown[at..range.start]);
        out.push_str(&text);
        at = range.end;
    }
    out.push_str(&markdown[at..]);
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    format!("{}\n", out.trim())
}

/// A link into the source tree reads as the topic that holds the file, or as
/// its label.
fn link_text(dest: &str, label: &str) -> String {
    let file = dest.rsplit('/').next().unwrap_or(dest);
    REFERENCES
        .iter()
        .find(|(name, ..)| file.strip_suffix(".md") == Some(*name))
        .map_or_else(
            || label.to_string(),
            |(name, ..)| format!("`plexi plugin guide {name}`"),
        )
}

#[cfg(test)]
pub(crate) use tests::{assert_only_commands_of, for_each_example};

#[cfg(test)]
#[path = "plugin_guide_tests.rs"]
mod tests;
