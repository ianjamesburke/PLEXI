//! The one permission modal (stint 2038): who asks, one row per typed scope,
//! and a lifetime picker beside Allow with the narrowest lifetime picked, so
//! Enter allows the least. A thin layer over [`ActionModal`]: the consent
//! guard, key freshness and the pinned footer are the kit's. The caller maps
//! the [`PermissionChoice`] to its own sink.

use crate::broker::ask::{Ask, Lifetime, Mark, Plugins, Scope};
use crate::broker::consent::ConsentInput;
use crate::host::guest_text::escape_untrusted;

use super::button::ButtonKind;
use super::dialog::{ActionModal, DialogAction, DialogShortcut, Leading};
use super::hints::{HintBar, HintGroup};
use super::segmented::Segmented;
use super::{style, theme::Colors, typography};

/// Who is asking, all host-derived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequesterKind {
    Plugin,
    Agent,
    /// A process outside any pane.
    Outside,
    /// Plexi itself, on the person's behalf (a folder they opened).
    Host,
}

impl RequesterKind {
    fn label(self) -> &'static str {
        match self {
            Self::Plugin => "Plugin",
            Self::Agent => "Agent",
            Self::Outside => "Outside Plexi",
            Self::Host => "Asked for you by Plexi",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Requester {
    pub(crate) kind: RequesterKind,
    pub(crate) name: String,
    /// Workspace, pane or working folder.
    pub(crate) place: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PermissionChoice {
    Allow(Lifetime),
    Deny,
    DenyAlways,
    /// Closed without deciding; the request stays under the bell.
    Later,
}

/// One drawn scope: the amber dot, the host verb, the escaped object, and
/// for a Run of several commands one escaped line each.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ScopeRow {
    pub(crate) alters: bool,
    pub(crate) verb: &'static str,
    pub(crate) object: String,
    pub(crate) commands: Vec<CommandLine>,
    /// Tags on a row that is one command: "changes", "changed".
    pub(crate) tags: Vec<&'static str>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CommandLine {
    pub(crate) text: String,
    pub(crate) tags: Vec<&'static str>,
}

fn command_tags(command: &crate::broker::ask::Command) -> Vec<&'static str> {
    let mut tags = Vec::new();
    if command.changes {
        tags.push("changes");
    }
    if command.mark == Some(Mark::Changed) {
        tags.push("changed");
    }
    tags
}

/// The rows the modal draws, one per scope: every requester string is
/// escaped onto its own cell, so none can add a row, a mark or a warning.
pub(crate) fn scope_rows(ask: &Ask) -> Vec<ScopeRow> {
    ask.scopes
        .iter()
        .map(|scope| {
            let (commands, tags) = match scope {
                Scope::Run {
                    program, commands, ..
                } if commands.len() > 1 => (
                    commands
                        .iter()
                        .map(|command| CommandLine {
                            text: format!(
                                "{} {}",
                                escape_untrusted(program, false),
                                crate::broker::ask::argv(&command.argv)
                            ),
                            tags: command_tags(command),
                        })
                        .collect(),
                    Vec::new(),
                ),
                Scope::Run { commands, .. } => (
                    Vec::new(),
                    commands.first().map(command_tags).unwrap_or_default(),
                ),
                _ => (Vec::new(), Vec::new()),
            };
            ScopeRow {
                alters: scope.alters(),
                verb: scope.verb(),
                object: match scope {
                    // The commands follow, one line each.
                    Scope::Run {
                        program, commands, ..
                    } if commands.len() > 1 => escape_untrusted(program, false),
                    _ => scope.object(),
                },
                commands,
                tags,
            }
        })
        .collect()
}

/// The standing advice a scope carries, as alpha's prose did.
fn advice(scope: &Scope) -> Option<&'static str> {
    match scope {
        Scope::Load {
            plugins: Plugins::Id(_),
            ..
        } => Some("Allow only a plugin you wrote or trust."),
        Scope::Load {
            plugins: Plugins::Every,
            ..
        } => Some("Trust only a folder you control."),
        Scope::Secret { names, .. } if names.is_empty() => {
            Some("Allow only a project you put there yourself.")
        }
        _ => None,
    }
}

fn lifetime_label(lifetime: Lifetime) -> &'static str {
    match lifetime {
        Lifetime::Once => "Once",
        Lifetime::Pane => "This pane",
        Lifetime::Session => "This session",
        Lifetime::Days30 => "30 days",
        Lifetime::Standing => "Always",
    }
}

/// The only lifetime, said as a sentence where there is nothing to pick.
fn lifetime_sentence(lifetime: Lifetime) -> &'static str {
    match lifetime {
        Lifetime::Once => "Allows once",
        Lifetime::Pane => "Lasts until this pane closes",
        Lifetime::Session => "Lasts until Plexi quits",
        Lifetime::Days30 => "Lasts 30 days",
        Lifetime::Standing => "Lasts until you revoke it",
    }
}

pub(crate) struct PermissionModal<'a> {
    id: &'a str,
    requester: &'a Requester,
    reason: Option<&'a str>,
    ask: &'a Ask,
    consent: ConsentInput,
    capability: bool,
    error: Option<&'a str>,
}

impl<'a> PermissionModal<'a> {
    pub(crate) fn new(
        id: &'a str,
        requester: &'a Requester,
        reason: Option<&'a str>,
        ask: &'a Ask,
        consent: ConsentInput,
    ) -> Self {
        Self {
            id,
            requester,
            reason,
            ask,
            consent,
            capability: false,
            error: None,
        }
    }

    /// A plugin capability can also be blocked until explicitly revoked.
    pub(crate) fn capability(mut self, error: Option<&'a str>) -> Self {
        self.capability = true;
        self.error = error;
        self
    }

    /// Draw the modal. `picked` indexes `ask.lifetimes` and starts at 0, the
    /// narrowest; H/L and Left/Right move it, Enter allows at it.
    pub(crate) fn show(
        self,
        ctx: &egui::Context,
        colors: &Colors,
        picked: &mut usize,
    ) -> Option<PermissionChoice> {
        let lifetimes = &self.ask.lifetimes;
        let labels: Vec<&str> = match lifetimes.as_slice() {
            [one] => vec![lifetime_sentence(*one)],
            many => many.iter().map(|l| lifetime_label(*l)).collect(),
        };
        let segmented = Segmented::new((self.id, "lifetime"), &labels);
        *picked = (*picked).min(lifetimes.len().saturating_sub(1));
        let mut later = false;
        // An injected picker click must not widen a subsequent desktop grant.
        let original = *picked;
        // The first decision ends this request's input batch. Leave that
        // shortcut for ActionModal to check against ownership and focus.
        let mut decided_at = None;
        if self.consent.admits() {
            ctx.input_mut(|input| {
                input.events.retain(|event| {
                    let egui::Event::Key {
                        key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } = event
                    else {
                        return true;
                    };
                    let deny_always = self.capability
                        && *key == egui::Key::X
                        && *modifiers == egui::Modifiers::SHIFT;
                    if !modifiers.is_none() && !deny_always {
                        return true;
                    }
                    if decided_at.is_some() {
                        return !matches!(
                            key,
                            egui::Key::H
                                | egui::Key::L
                                | egui::Key::ArrowLeft
                                | egui::Key::ArrowRight
                                | egui::Key::Escape
                                | egui::Key::Enter
                                | egui::Key::X
                        );
                    }
                    match key {
                        egui::Key::Enter | egui::Key::X => {
                            decided_at = Some(*picked);
                            return true;
                        }
                        egui::Key::H | egui::Key::ArrowLeft => {
                            *picked = segmented.step(*picked, -1)
                        }
                        egui::Key::L | egui::Key::ArrowRight => {
                            *picked = segmented.step(*picked, 1)
                        }
                        egui::Key::Escape => {
                            decided_at = Some(*picked);
                            later = true;
                        }
                        _ => return true,
                    }
                    false
                });
            });
        }

        let mut actions = Vec::new();
        if !lifetimes.is_empty() {
            actions.push(
                DialogAction::new("allow", "Allow", ButtonKind::Primary).shortcut(
                    DialogShortcut::new(&["Enter"], egui::Modifiers::NONE, egui::Key::Enter),
                ),
            );
        } else {
            log::info!(
                "permission_modal: {} offers no lifetime; Allow is not drawn",
                self.id
            );
        }
        actions.push(
            DialogAction::new("deny", "Deny", ButtonKind::Secondary)
                .shortcut(DialogShortcut::new(
                    &["X"],
                    egui::Modifiers::NONE,
                    egui::Key::X,
                ))
                .refuses(),
        );

        if self.capability {
            actions.push(
                DialogAction::new("deny_always", "Always deny", ButtonKind::Ghost)
                    .shortcut(DialogShortcut::new(
                        &["Shift", "X"],
                        egui::Modifiers::SHIFT,
                        egui::Key::X,
                    ))
                    .refuses(),
            );
        }

        let programs: Vec<String> = self
            .ask
            .scopes
            .iter()
            .filter_map(|scope| match scope {
                Scope::Run { program, .. } => Some(escape_untrusted(program, false)),
                _ => None,
            })
            .collect();
        let many = lifetimes.len() > 1;
        let mut footer = |ui: &mut egui::Ui| {
            if !programs.is_empty() {
                typography::caption_strong(
                    ui,
                    format!(
                        "Runs as you. Plexi does not sandbox {}.",
                        programs.join(" or ")
                    ),
                    colors,
                );
                ui.add_space(style::SPACE_SM);
            }
            let hints = [
                HintGroup::new(&["H", "L"], "how long"),
                HintGroup::new(&["Esc"], "later"),
            ];
            HintBar::new(if many { &hints } else { &hints[1..] }).show(ui, colors);
        };
        let measure = |ui: &egui::Ui| segmented.natural_width(ui, colors);
        let mut draw_picker = |ui: &mut egui::Ui| {
            Segmented::new((self.id, "lifetime"), &labels).show(ui, picked, colors)
        };
        let title = escape_untrusted(&self.requester.name, false);
        let mut modal = ActionModal::new(self.id, &title, &actions)
            .width(style::MODAL_WIDTH_MD)
            .consent_input(self.consent)
            .footer(&mut footer)
            .leading(Leading {
                measure: &measure,
                draw: &mut draw_picker,
            });
        if self.capability {
            modal = modal.focus_surface(super::focus::SurfaceKey::Overlay(
                crate::app::input_owner::OverlaySurface::Layer(
                    crate::app::FocusKind::CapabilityModal,
                ),
            ));
        }
        let response = modal.show(ctx, colors, |ui| self.body(ui, colors));
        if !self.consent.admits() {
            *picked = original;
            return None;
        }

        let choice = match response.selected {
            _ if later => Some(PermissionChoice::Later),
            Some("allow") => lifetimes
                .get(decided_at.unwrap_or(*picked))
                .copied()
                .map(PermissionChoice::Allow),
            Some("deny") => Some(PermissionChoice::Deny),
            Some("deny_always") => Some(PermissionChoice::DenyAlways),
            _ if response.dismissed => Some(PermissionChoice::Later),
            _ => None,
        };
        if let Some(choice) = choice {
            log::info!("permission_modal: {} decided {choice:?}", self.id);
        }
        choice
    }

    fn body(&self, ui: &mut egui::Ui, colors: &Colors) {
        let kind = self.requester.kind.label();
        let place = escape_untrusted(&self.requester.place, false);
        let byline = if place.is_empty() {
            kind.to_string()
        } else {
            format!("{kind} · {place}")
        };
        typography::caption(ui, byline, colors);
        if let Some(reason) = self.reason {
            ui.add_space(style::SPACE_SM);
            typography::body(
                ui,
                format!(
                    "Says, in its own words: “{}”",
                    escape_untrusted(reason, false)
                ),
                colors,
            );
        }
        for fact in &self.ask.facts {
            typography::caption(ui, fact.line(), colors);
        }
        ui.add_space(style::SPACE_MD);
        egui::Grid::new((self.id, "scopes"))
            .num_columns(3)
            .min_col_width(0.0)
            .spacing([style::SPACE_SM, style::SPACE_SM])
            .show(ui, |ui| {
                for row in scope_rows(self.ask) {
                    // Top-aligned: a Run of several commands is several lines.
                    let mark = if row.alters { "●" } else { "" };
                    let cell = |ui: &mut egui::Ui, text: egui::RichText| {
                        ui.vertical(|ui| ui.add(egui::Label::new(text).extend()));
                    };
                    cell(
                        ui,
                        egui::RichText::new(mark)
                            .size(style::TEXT_HINT)
                            .color(colors.warning),
                    );
                    cell(
                        ui,
                        egui::RichText::new(row.verb.to_uppercase())
                            .size(style::TEXT_HINT)
                            .color(colors.text_dim),
                    );
                    ui.vertical(|ui| {
                        object_line(ui, &row.object, &row.tags, colors);
                        for command in &row.commands {
                            object_line(ui, &command.text, &command.tags, colors);
                        }
                    });
                    ui.end_row();
                }
            });
        if self.capability && self.ask.scopes.iter().any(|scope| {
            matches!(scope, Scope::Connect { hosts } if !hosts.iter().any(|host| host == "*"))
        }) {
            typography::caption(ui, "Includes subdomains of the listed hosts.", colors);
        }
        if let Some(error) = self.error {
            typography::body(
                ui,
                format!(
                    "Your choice was not saved: {}",
                    escape_untrusted(error, false)
                ),
                colors,
            );
        }
        for advice in self.ask.scopes.iter().filter_map(advice) {
            ui.add_space(style::SPACE_SM);
            typography::caption(ui, advice, colors);
        }
    }
}

/// One object cell: wrapped monospace text, then its tags.
fn object_line(ui: &mut egui::Ui, text: &str, tags: &[&str], colors: &Colors) {
    // layout-raw: src/ui/permission.rs: A scope's object cell: wrapped monospace text with its badge tags after it on the same flow. The permission-modal scene asserts layout_valid at both sizes and themes.
    ui.horizontal_wrapped(|ui| {
        ui.add(
            egui::Label::new(
                egui::RichText::new(text)
                    .monospace()
                    .size(style::TEXT_HINT)
                    .color(colors.text_primary),
            )
            .wrap(),
        );
        for tag in tags {
            let fill = if *tag == "changed" {
                colors.warning
            } else {
                colors.border
            };
            super::badge::badge(ui, tag, fill, colors);
        }
    });
}

/// The six asks of the approved mockup, for the Host UI gallery and the
/// layout scenes. Not wired to any live ask.
pub(crate) struct GalleryAsk {
    pub(crate) key: &'static str,
    pub(crate) label: &'static str,
    pub(crate) requester: Requester,
    pub(crate) reason: Option<&'static str>,
    pub(crate) ask: Ask,
}

pub(crate) fn gallery_asks() -> Vec<GalleryAsk> {
    use crate::broker::ask::{Command, Fact, Resolved, Target};
    let workspace = "~/Documents/GitHub/PLEXI";
    let command = |argv: &[&str], changes: bool, mark: Option<Mark>| Command {
        operation: None,
        argv: argv.iter().map(|a| a.to_string()).collect(),
        changes,
        mark,
    };
    let stint = |commands| Scope::Run {
        program: "stint".into(),
        resolved: Some(Resolved {
            path: "/Users/you/.cargo/bin/stint".into(),
            sha256: "9f2c".into(),
        }),
        commands,
        declares: None,
    };
    let ask = |scopes, lifetimes: &[Lifetime]| Ask {
        lifetimes: lifetimes.to_vec(),
        ..Ask::new(scopes)
    };
    let requester = |kind, name: &str, place: &str| Requester {
        kind,
        name: name.into(),
        place: place.into(),
    };
    vec![
        GalleryAsk {
            key: "plugin-first-open",
            label: "Plugin, first open",
            requester: requester(RequesterKind::Plugin, "Stint Board", workspace),
            reason: None,
            ask: ask(
                vec![
                    stint(vec![
                        command(
                            &[
                                "set",
                                "--json",
                                "--priority={priority}",
                                "--expect-priority={expected}",
                                "--",
                                "{task}",
                            ],
                            true,
                            None,
                        ),
                        command(&["--version"], false, None),
                        command(&["list", "--json"], false, None),
                        command(&["show", "--json", "--", "{task}"], false, None),
                    ]),
                    Scope::Timer,
                ],
                &[Lifetime::Once, Lifetime::Days30],
            ),
        },
        GalleryAsk {
            key: "agent-one",
            label: "Agent, one thing",
            requester: requester(
                RequesterKind::Agent,
                "Claude",
                "pane 3 · ~/Documents/GitHub/PLEXI",
            ),
            reason: Some("Push the consent-card branch so PR 3504 updates."),
            ask: ask(
                vec![Scope::Run {
                    program: "git".into(),
                    resolved: None,
                    commands: vec![command(
                        &["push", "origin", "feature/stint-2034-plugin-consent-card"],
                        true,
                        None,
                    )],
                    declares: None,
                }],
                &[Lifetime::Once, Lifetime::Pane, Lifetime::Days30],
            ),
        },
        GalleryAsk {
            key: "agent-set",
            label: "Agent, a set (fixture)",
            requester: requester(
                RequesterKind::Agent,
                "Codex",
                "pane 5 · ~/Documents/GitHub/PLEXI",
            ),
            reason: Some("Label the open issues named in the failing test log."),
            ask: ask(
                vec![
                    Scope::Secret {
                        names: vec!["GITHUB_TOKEN".into()],
                        place: workspace.into(),
                        env: None,
                        change: None,
                    },
                    Scope::Connect {
                        hosts: vec!["api.github.com".into()],
                    },
                    Scope::Read {
                        target: Target::Pane(2),
                    },
                    Scope::Type { pane: 2 },
                ],
                &[Lifetime::Once, Lifetime::Pane],
            ),
        },
        GalleryAsk {
            key: "plugin-sensitive",
            label: "Plugin, sensitive",
            requester: requester(RequesterKind::Plugin, "Issue Triage", workspace),
            reason: None,
            ask: ask(
                vec![
                    Scope::Connect {
                        hosts: vec!["api.github.com".into()],
                    },
                    Scope::Read {
                        target: Target::Workspace,
                    },
                    Scope::Ai,
                    Scope::Run {
                        program: "gh".into(),
                        resolved: None,
                        commands: vec![
                            command(
                                &["issue", "edit", "{number}", "--add-label", "{label}"],
                                true,
                                None,
                            ),
                            command(
                                &["issue", "list", "--json", "number,title,labels"],
                                false,
                                None,
                            ),
                        ],
                        declares: None,
                    },
                ],
                &[Lifetime::Once, Lifetime::Standing],
            ),
        },
        GalleryAsk {
            key: "plugin-returning",
            label: "Plugin, came back",
            requester: requester(RequesterKind::Plugin, "Stint Board", workspace),
            reason: None,
            ask: ask(
                vec![
                    stint(vec![
                        command(&["claim", "--", "{task}"], true, Some(Mark::Changed)),
                        command(&["list", "--json", "--all"], false, Some(Mark::Changed)),
                        command(
                            &[
                                "set",
                                "--json",
                                "--priority={priority}",
                                "--expect-priority={expected}",
                                "--",
                                "{task}",
                            ],
                            true,
                            None,
                        ),
                        command(&["--version"], false, None),
                        command(&["show", "--json", "--", "{task}"], false, None),
                    ]),
                    Scope::Timer,
                ],
                &[Lifetime::Once, Lifetime::Days30],
            ),
        },
        GalleryAsk {
            key: "outside-secret",
            label: "Terminal, a secret",
            requester: requester(RequesterKind::Outside, "Terminal", workspace),
            reason: None,
            ask: Ask {
                facts: vec![Fact::Caller {
                    label: "plexi secret get (zsh, pid 4121)".into(),
                }],
                ..ask(
                    vec![Scope::Secret {
                        names: vec!["STRIPE_KEY".into()],
                        place: workspace.into(),
                        env: None,
                        change: None,
                    }],
                    &[Lifetime::Once],
                )
            },
        },
        // Not in the mockup: the folder-trust ask you file by opening a
        // folder, the header and the advice its old prose carried.
        GalleryAsk {
            key: "folder-trust",
            label: "You, a plugin folder",
            requester: requester(RequesterKind::Host, "Plugin folder", "~/Code/my-plugins"),
            reason: None,
            ask: Ask {
                facts: vec![Fact::AskedToLoad {
                    plugin: "issue-triage".into(),
                }],
                ..ask(
                    vec![Scope::Load {
                        plugins: Plugins::Every,
                        path: "~/Code/my-plugins".into(),
                    }],
                    &[Lifetime::Standing],
                )
            },
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(keys: &[egui::Key], synthetic: bool) -> (Option<PermissionChoice>, usize) {
        let colors = Colors::from_config(&crate::ui::theme::preset_colors("plexi-dusk").unwrap());
        let fixture = gallery_asks().remove(0);
        let ctx = egui::Context::default();
        crate::ui::theme::setup_fonts(&ctx);
        let mut picked = 0;
        let mut frame = |keys: &[egui::Key]| {
            let mut choice = None;
            let events = keys
                .iter()
                .copied()
                .map(|key| egui::Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                })
                .collect();
            let _ = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    choice = PermissionModal::new(
                        "permission_test",
                        &fixture.requester,
                        fixture.reason,
                        &fixture.ask,
                        ConsentInput {
                            opening: false,
                            synthetic,
                        },
                    )
                    .show(ui.ctx(), &colors, &mut picked);
                },
            );
            choice
        };
        frame(&[]);
        frame(&[]);
        (frame(keys), picked)
    }

    #[test]
    fn a_later_key_cannot_change_an_earlier_permission_decision() {
        use egui::Key::{Enter, Escape, L, X};
        for (keys, expected) in [
            ([Enter, L], PermissionChoice::Allow(Lifetime::Once)),
            ([Escape, Enter], PermissionChoice::Later),
            ([X, Enter], PermissionChoice::Deny),
            ([L, Enter], PermissionChoice::Allow(Lifetime::Days30)),
        ] {
            assert_eq!(decision(&keys, false).0, Some(expected), "{keys:?}");
        }
    }

    /// Esc closes for later from real input and decides nothing on an
    /// injected frame; H/L never move the pick on one either.
    #[test]
    fn escape_is_later_and_injected_keys_do_nothing() {
        for synthetic in [false, true] {
            let (choice, picked) = decision(&[egui::Key::L, egui::Key::Escape], synthetic);
            assert_eq!(choice, (!synthetic).then_some(PermissionChoice::Later));
            assert_eq!(picked, usize::from(!synthetic));
        }
    }
}
