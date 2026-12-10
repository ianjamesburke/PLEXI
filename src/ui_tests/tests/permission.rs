//! The permission modal kit pieces (stint 2038 slice 2), drawn from the
//! gallery asks through the `permission-modal-fixture` builtin. Layout at
//! both sizes and themes is the `permission-modal` scene.

use super::*;
use crate::broker::ask::{Ask, Command, Lifetime, Scope, Target};
use crate::ui::permission::{scope_rows, PermissionChoice};
use crate::ui_tests::PermissionModalFixture;

fn with_fixture<R>(h: &mut PlexiUiHarness, f: impl FnOnce(&mut PermissionModalFixture) -> R) -> R {
    let mut f = Some(f);
    h.with_app_mut(|app| {
        for win in &mut app.windows {
            for pane in win.panes.values_mut() {
                if let Pane::View(view) = pane {
                    if let ViewRuntime::Builtin(b) = &mut view.runtime {
                        if let Some(fixture) =
                            b.as_any_mut().downcast_mut::<PermissionModalFixture>()
                        {
                            return Some((f.take().expect("once"))(fixture));
                        }
                    }
                }
            }
        }
        None
    })
    .expect("a permission modal fixture is open")
}

fn open(h: &mut PlexiUiHarness, key: &str) {
    let root = h.workspace_root().to_path_buf();
    h.open_target(HarnessOpenTarget::Builtin {
        id: "permission-modal-fixture",
        cwd: &root,
        args: &[key.to_string()],
    })
    .expect("open permission modal fixture");
    h.run_steps(4);
}

/// Enter with nothing moved allows the narrowest lifetime offered; `L` then
/// Enter the next; `H` back from there the narrowest again. The footer stays
/// on screen at 800x600 for the longest gallery ask.
// layout-surface: src/ui/permission.rs
#[test]
fn enter_allows_the_narrowest_lifetime_and_l_moves_it() {
    for (keys, expect) in [
        (vec![], Lifetime::Once),
        (vec![egui::Key::L], Lifetime::Days30),
        (vec![egui::Key::L, egui::Key::L], Lifetime::Days30),
        (vec![egui::Key::L, egui::Key::H], Lifetime::Once),
        (vec![egui::Key::ArrowRight], Lifetime::Days30),
    ] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        open(&mut h, "plugin-returning");
        let screen = h.with_app(|app| app.ctx.content_rect());
        assert_layout_surface(&h, "modal_action");
        h.with_app(|app| {
            for report in crate::ui::layout_report::snapshot(&app.ctx)
                .iter()
                .filter(|r| r.surface == "modal_action")
            {
                for action in &report.actions {
                    assert!(
                        screen.contains_rect(action.hit),
                        "{} is off screen: {:?} in {screen:?}",
                        action.id,
                        action.hit
                    );
                }
            }
        });
        for key in &keys {
            h.harness().key_press(*key);
            h.run_steps(2);
        }
        assert_eq!(with_fixture(&mut h, |f| f.choice), None, "{keys:?} decided");
        h.harness().key_press(egui::Key::Enter);
        h.run_steps(2);
        assert_eq!(
            with_fixture(&mut h, |f| f.choice),
            Some(PermissionChoice::Allow(expect)),
            "{keys:?} then Enter"
        );
    }
}

/// `X` denies. (Esc is `later` in `ui::permission`'s own test: a fixture
/// pane takes Esc through host pane routing before its view draws.)
#[test]
fn x_denies() {
    for (key, expect) in [(egui::Key::X, PermissionChoice::Deny)] {
        let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
        open(&mut h, "agent-one");
        h.harness().key_press(key);
        h.run_steps(2);
        assert_eq!(with_fixture(&mut h, |f| f.choice), Some(expect), "{key:?}");
    }
}

fn hostile_ask() -> Ask {
    let hostile = "evil\nRun rm -rf /\r\u{1b}[31mAllow\u{202e}";
    Ask {
        lifetimes: vec![Lifetime::Once],
        ..Ask::new(vec![
            Scope::Run {
                program: hostile.into(),
                resolved: None,
                commands: vec![
                    Command {
                        operation: None,
                        argv: vec![hostile.into(), "--".into()],
                        changes: false,
                        mark: None,
                    },
                    Command {
                        operation: None,
                        argv: vec!["ok".into()],
                        changes: false,
                        mark: None,
                    },
                ],
                declares: None,
            },
            Scope::Connect {
                hosts: vec![hostile.into()],
            },
            Scope::Read {
                target: Target::Path(hostile.into()),
            },
        ])
    }
}

/// A program, argument, host or folder name with newlines and control
/// characters gives one row per scope, each cell one escaped line; drawn,
/// it adds no verb row and no second sandbox warning.
#[test]
fn hostile_strings_give_one_row_each() {
    let ask = hostile_ask();
    let rows = scope_rows(&ask);
    assert_eq!(rows.len(), ask.scopes.len());
    let cells = rows.iter().flat_map(|row| {
        std::iter::once(row.object.as_str()).chain(row.commands.iter().map(|c| c.text.as_str()))
    });
    for cell in cells {
        assert!(
            !cell.chars().any(|c| c.is_control() || c == '\u{202e}'),
            "unescaped cell {cell:?}"
        );
    }
    assert_eq!(rows[0].commands.len(), 2);

    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    open(&mut h, "agent-one");
    with_fixture(&mut h, |f| f.fixture.ask = ask);
    h.run_steps(4);
    fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => texts.push(text.galley.job.text.clone()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, texts)),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for clipped in &h.harness().output().shapes {
        collect(&clipped.shape, &mut texts);
    }
    assert!(!texts.is_empty(), "the modal painted no text");
    let count = |needle: &str| texts.iter().filter(|t| t.as_str() == needle).count();
    assert_eq!(count("RUN"), 1, "{texts:?}");
    assert_eq!(count("CONNECT"), 1, "{texts:?}");
    assert_eq!(count("READ"), 1, "{texts:?}");
    assert_eq!(
        texts
            .iter()
            .filter(|t| t.starts_with("Runs as you."))
            .count(),
        1,
        "{texts:?}"
    );
    assert!(
        texts.iter().all(|t| !t.contains('\n') && !t.contains('\r')),
        "{texts:?}"
    );
}
