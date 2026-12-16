use super::*;

/// The attention chip in the path bar keeps its own slot: at every UI
/// scale and window width it stays inside the viewport and never
/// intersects the toolbar controls, version label, or the pane header's
/// provenance icon, however long the pending ask is.
#[test]
fn attention_chip_never_overlaps_chrome_at_any_scale_or_width() {
    for scale in [0.6_f32, 1.0, 2.0] {
        for width in [700.0_f32, 1400.0] {
            let mut h = PlexiUiHarness::new_sized_scaled(width, 900.0, scale);
            h.step();
            let pane_id = h.with_app_mut(|app| {
                app.sidebar_visible = false;
                let workspace_root = app.router.active().root.clone();
                let id = app.host.alloc_pane_id();
                let mut terminal = crate::host::pane::TerminalPane::fixture(
                    id,
                    app.ctx.clone(),
                    app.pty_event_tx.clone(),
                    egui_term::BackendSettings {
                        shell: "/bin/sh".into(),
                        working_directory: Some(workspace_root),
                        ..Default::default()
                    },
                    14.0,
                )
                .expect("spawn terminal pane");
                terminal.spawned_by = Some("agent:researcher".to_string());
                let win = &mut app.windows[app.active_window];
                win.panes.insert(id, Pane::Terminal(Box::new(terminal))).unwrap();
                let tile = win.tree.tiles.insert_pane(id);
                win.tree.root = Some(tile);
                win.focused_pane = Some(tile);
                app.enqueue_ask(
                    "ask-chip",
                    id,
                    "permission: Allow flash: cargo test --workspace --all-features -- --nocapture --test-threads=1",
                    1_000,
                    Vec::new(),
                );
                id
            });
            h.run_steps(4);
            let (screen, chip, siblings) = h.with_app(|app| {
                let get = |id: egui::Id| app.ctx.data(|d| d.get_temp::<egui::Rect>(id));
                let chip = get(egui::Id::new("attention_chip_rect")).expect("chip rect");
                let mut siblings = Vec::new();
                for name in ["help", "version"] {
                    siblings.push((
                        name,
                        get(egui::Id::new(("toolbar_ctl_rect", name))).expect("toolbar rect"),
                    ));
                }
                siblings.push((
                    "provenance",
                    get(egui::Id::new(("provenance_icon_rect", pane_id)))
                        .expect("provenance icon rect"),
                ));
                (app.ctx.content_rect(), chip, siblings)
            });
            let what = format!("scale {scale} width {width}");
            assert_inside("attention chip", scale, chip, screen);
            for (name, rect) in &siblings {
                assert!(
                    !chip.intersects(*rect),
                    "{what}: chip {chip:?} overlaps {name} {rect:?}"
                );
            }
            for (i, (an, a)) in siblings.iter().enumerate() {
                for (bn, b) in &siblings[i + 1..] {
                    assert!(!a.intersects(*b), "{what}: {an} {a:?} overlaps {bn} {b:?}");
                }
            }
        }
    }
}

#[test]
fn decision_overlay_shows_no_scrollbar_or_scroll_state_when_content_fits() {
    for scale in [1.0_f32, 2.0] {
        let mut h = PlexiUiHarness::new_sized_scaled(1440.0, 900.0, scale);
        let pane_id = add_focused_pane(&mut h);
        h.with_app_mut(|app| {
            app.enqueue_ask(
                "ask-no-scroll",
                pane_id,
                "cargo test --bin plexi -- --test-threads=4",
                1_000,
                Vec::new(),
            );
            assert!(app.open_decision_overlay_for_ask("ask-no-scroll"));
        });
        h.run_steps(4);

        let (
            content_size,
            avail_size,
            card_inner_size,
            scroll_id,
            has_scroll_state,
            button_widths,
            modal_w,
        ) = h.with_app_mut(|app| {
            let (content_size, avail_size, card_inner_size, scroll_id): (
                egui::Vec2,
                egui::Vec2,
                egui::Vec2,
                egui::Id,
            ) = app
                .ctx
                .data(|d| d.get_temp(egui::Id::new("decision_overlay_scroll_metrics")))
                .expect("decision overlay scroll metrics");
            let has_scroll_state =
                egui::scroll_area::State::load(&app.ctx, scroll_id).is_some();
            let button_widths: Vec<f32> = app
                .approval_buttons
                .iter()
                .map(|b| b.bounds[2] - b.bounds[0])
                .collect();
            let screen = app.ctx.content_rect();
            let modal_w = crate::ui::style::DECISION_MODAL_W
                .min(screen.width() - 32.0)
                .max(300.0);
            (
                content_size,
                avail_size,
                card_inner_size,
                scroll_id,
                has_scroll_state,
                button_widths,
                modal_w,
            )
        });

        assert_eq!(button_widths.len(), 3, "scale {scale}: expected 3 options");
        assert!(
            content_size.y <= avail_size.y,
            "scale {scale}: content height {} must fit within available {}",
            content_size.y,
            avail_size.y
        );
        assert!(
            (content_size.y - card_inner_size.y).abs() <= 1.0,
            "scale {scale}: card inner height {} must shrink to content height {}",
            card_inner_size.y,
            content_size.y
        );
        assert!(
            !has_scroll_state,
            "scale {scale}: no ScrollArea offset state ({scroll_id:?}) should persist when content fits"
        );
        for (idx, w) in button_widths.iter().enumerate() {
            assert!(
                (w - modal_w).abs() <= 1.0,
                "scale {scale}: option {idx} width {w} must equal modal_w {modal_w} (no scrollbar gutter)"
            );
        }
    }
}

#[test]
fn pane_secret_list_discloses_global_inventory_with_a_long_workspace_path() {
    use crate::broker::gate::{AdmitRequest, PermissionMonitor, UseDecision};
    use crate::broker::principal::Principal;
    use crate::broker::{ActorScope, TargetType};

    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    add_focused_pane(&mut h);
    h.step();
    let (principal, context_id) = h.with_app_mut(|app| {
        let pane = app.split_focused(true, None, false, false, None).unwrap();
        (
            Principal::Pane(app.pane_principal(pane).unwrap()),
            app.router.active().context_id,
        )
    });
    let root = std::path::PathBuf::from(format!(
        "/workspaces{}1",
        "/customer-inventory-and-reconciliation-fixtures".repeat(4)
    ));
    assert_eq!(root.as_os_str().len(), 200);
    let input = serde_json::json!({
        "name": "secret names and usage metadata",
        "path": root,
        "scope": format!("global, workspace: {}", root.display()),
    });
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let UseDecision::Required { pending_request_id } = monitor.admit_for_use(
        AdmitRequest {
            call_id: "inventory-disclosure",
            tool: "secret.list",
            input_json: &input.to_string(),
            principal: &principal,
            actor_scope: ActorScope::User,
            trust_origin: "plexi-cli",
            workspace_root: &root,
            context_id,
            package_id: "",
            instance_id: 0,
            target_type: TargetType::Secret,
        },
        None,
    ) else {
        panic!("pane inventory must ask");
    };
    h.with_app_mut(|app| {
        assert!(app.open_decision_overlay_for_ask(&pending_request_id));
    });
    h.run_steps(4);
    let texts = painted_texts(&mut h);
    painted_rect(&texts, "global, workspace:");
    painted_rect(&texts, "secret names and usage metadata");
    h.save_screenshot(&evidence_png!()).unwrap();
}

/// Stint 1878: the ask for a copied folder names the approved folder and counts
/// the names, never lists them, says what it is, and starts on Deny.
#[test]
fn unapproved_secret_folder_ask_names_the_other_folder_and_counts() {
    use crate::broker::gate::PermissionMonitor;
    use crate::workspace::secrets::{
        bind_workspace, FolderAccess, InMemoryKeychain, SecretStore,
    };

    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    add_focused_pane(&mut h);
    h.step();
    let parent = tempfile::tempdir().unwrap();
    let (project, copy) = (parent.path().join("project"), parent.path().join("project copy"));
    for root in [&project, &copy] {
        let channel = root.join(crate::config::workspace_channel_dir());
        std::fs::create_dir_all(&channel).unwrap();
        std::fs::write(channel.join("workspace.toml"), "id = \"ws-ask-1878\"\n").unwrap();
        std::fs::write(
            channel.join("secrets.toml"),
            "fallback = true\n[terminal.env]\ninject = [\"STRIPE_KEY\"]\n",
        )
        .unwrap();
    }
    let store = InMemoryKeychain::new();
    for name in ["STRIPE_KEY", "DATABASE_URL", "SENTRY_DSN"] {
        store.set(&format!("plexi:ws-ask-1878:{name}"), "ask-canary").unwrap();
    }
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    monitor.allow_secret_folder_for_test(&project, "ws-ask-1878");
    let FolderAccess::Held(held) =
        bind_workspace(&monitor, &store, "ws-ask-1878", &copy, 0).unwrap()
    else {
        panic!("a copy is held");
    };
    let crate::broker::secret_folder::FolderAsk::Waiting(pending) = held.ask(&monitor) else {
        panic!("a held folder asks");
    };
    h.with_app_mut(|app| assert!(app.open_decision_overlay_for_ask(&pending)));
    h.run_steps(4);
    let texts = painted_texts(&mut h);
    // The card wraps the sentence, so compare it unwrapped.
    let painted: Vec<String> = texts
        .iter()
        .map(|(_, text)| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    let root = crate::platform::path::canonical_or_self(&project);
    for shown in [
        "Let this folder use saved secrets?".to_string(),
        "Saved secrets (workspace)".to_string(),
        format!("Same workspace id as {}.", root.display()),
        "Shares 3 saved secrets.".to_string(),
        "Its own files ask for 1 secret by name".to_string(),
        "Reopen terminals already open in it".to_string(),
    ] {
        assert!(painted.iter().any(|text| text.contains(&shown)), "{shown}: {painted:?}");
    }
    let (options, selected) = h.with_app_mut(|app| {
        let overlay = app.attention_queue.decision_overlay.as_ref().unwrap();
        let labels: Vec<_> = overlay.options.iter().map(|option| option.label.clone()).collect();
        let selected = labels[overlay.selected_idx].clone();
        (labels, selected)
    });
    assert_eq!(options, ["Deny", "Allow", "Always deny"]);
    assert_eq!(selected, "Deny", "a reflexive Enter hands nothing over");
    for (_, text) in &texts {
        for hidden in ["STRIPE_KEY", "DATABASE_URL", "SENTRY_DSN", "ask-canary"] {
            assert!(!text.contains(hidden), "the ask shows {hidden}: {text}");
        }
    }
    h.save_screenshot(&evidence_png!()).unwrap();
}

#[test]
fn needs_you_failed_audit_error_is_visible_in_decision_overlay() {
    let mut h = PlexiUiHarness::new_sized(1100.0, 760.0);
    let pane_id = add_focused_pane(&mut h);
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
            .unwrap();
    let id = monitor
        .file_needs_you_with_details(
            crate::broker::gate::NeedsYouFile {
                kind: crate::broker::gate::NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::Host("codex".into()),
                resource: format!("pane:{pane_id}"),
                summary: "Ready to continue the attention-cue repair on Alpha".into(),
                expires_at: None,
                run_tag: Some(format!("pane:{pane_id}")),
            },
            Some(crate::broker::gate::NeedsYouDetails {
                choices: vec!["Continue".to_string()],
                ..Default::default()
            }),
        )
        .unwrap();
    h.with_app_mut(|app| {
        assert!(app.open_decision_overlay_for_ask(&id));
        app.arm_decision_overlay_for_test();
    });
    monitor.fail_audit(true);
    h.with_app_mut(|app| {
        assert!(!app.pick_decision_overlay_option(0));
    });
    h.run_steps(3);
    let message = format!(
        "Decision failed: Could not complete decision overlay: needs-you item {id} could not be audited"
    );
    assert!(
        h.host_has_label(&message),
        "audit error must be painted in the retained overlay"
    );
    h.save_screenshot(&crate::ui_tests::evidence_png!())
        .unwrap();
    monitor.fail_audit(false);
}

/// Stint 1735: a real press during the arm delay is told to wait; only a
/// synthetic press hears "only the person at the desktop".
#[test]
fn decision_overlay_refusal_names_the_arm_delay_or_synthetic_input() {
    let mut h = PlexiUiHarness::new_sized(1100.0, 760.0);
    let pane_id = add_focused_pane(&mut h);
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let id = monitor
        .file_needs_you_with_details(
            crate::broker::gate::NeedsYouFile {
                kind: crate::broker::gate::NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::Host("codex".into()),
                resource: format!("pane:{pane_id}"),
                summary: "Ready to continue the release check".into(),
                expires_at: None,
                run_tag: Some(format!("pane:{pane_id}")),
            },
            Some(crate::broker::gate::NeedsYouDetails {
                choices: vec!["Continue".to_string()],
                ..Default::default()
            }),
        )
        .unwrap();
    let refusal = |h: &mut PlexiUiHarness, synthetic: bool| {
        h.with_app_mut(|app| {
            app.synthetic_input_frame = synthetic;
            assert!(
                !app.pick_decision_overlay_option(0),
                "the press was refused"
            );
            app.synthetic_input_frame = false;
            app.decision_overlay_error_for_test()
                .expect("a refusal is shown")
        })
    };
    // The host raised it: an injected frame opens it, so the delay stands.
    let opened = std::time::Instant::now();
    let armed = opened + crate::broker::consent::ARM_DELAY;
    h.with_app_mut(|app| {
        app.attention_queue.decision_time_for_test = Some(opened);
        app.synthetic_input_frame = true;
        assert!(app.open_decision_overlay_for_ask(&id));
        app.synthetic_input_frame = false;
        let guard = &app.attention_queue.decision_guard;
        assert!(!guard.input(opened, false).armed);
        assert!(guard.input(armed, false).armed);
    });
    h.run_steps(3);
    h.save_screenshot(&crate::ui_tests::evidence_png!("_unarmed"))
        .unwrap();
    let waiting = refusal(&mut h, false);
    assert_eq!(waiting, "Wait a moment, then press again.");
    h.run_steps(3);
    assert!(h.host_has_label(&waiting), "the wait wording is painted");
    assert!(
        !h.host_has_label(&format!("Decision failed: {waiting}")),
        "waiting out the delay is not a failed decision"
    );
    h.save_screenshot(&crate::ui_tests::evidence_png!())
        .unwrap();
    h.with_app_mut(|app| app.attention_queue.decision_time_for_test = Some(armed));
    h.run_steps(3);
    h.save_screenshot(&crate::ui_tests::evidence_png!("_armed"))
        .unwrap();
    assert_eq!(
        refusal(&mut h, true),
        "Ignored: only the person at the desktop can do this.",
        "synthetic input keeps its refusal once armed"
    );
}

/// Review of #3579: each plugin ask names what Allow covers, the folder's
/// every plugin or the installed id with its reinstalls, as alpha's did.
#[test]
fn plugin_load_asks_name_what_allow_covers() {
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    add_focused_pane(&mut h);
    h.step();
    let write = |parent: &std::path::Path, id: &str| {
        let dir = parent.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.toml"),
            format!("schema_version = 2\n\n[plugin]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"0.0.1\"\n\n[runtime]\nkind = \"python\"\nentry = \"main.py\"\n\n[[contributes.views]]\nid = \"{id}.main\"\ndefault = true\n"),
        )
        .unwrap();
        std::fs::write(dir.join("main.py"), "print('hi')\n").unwrap();
        dir
    };
    let monitor = crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let pending = |tool: &str| {
        monitor
            .host_records()
            .pending()
            .into_iter()
            .find(|pending| pending.tool == tool)
            .unwrap_or_else(|| panic!("no {tool} ask"))
            .pending_request_id
    };
    let painted = |h: &mut PlexiUiHarness, request: &str| {
        h.with_app_mut(|app| assert!(app.open_decision_overlay_for_ask(request)));
        h.run_steps(4);
        painted_texts(h)
            .iter()
            .map(|(_, text)| text.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let outside = tempfile::tempdir().unwrap();
    let dir = write(outside.path(), "probe");
    let error = h
        .with_app_mut(|app| app.launch_view_by_path_with_layout(&dir.to_string_lossy(), None, None, &[]))
        .unwrap_err();
    assert!(error.contains("are not trusted"), "{error}");
    let folder = crate::platform::path::canonical_or_self(outside.path());
    let text = painted(&mut h, &pending(crate::host::plugin_admission::TRUST_FOLDER_TOOL));
    for shown in [
        format!("Load every plugin in {}, including later changes", folder.display()),
        "probe (name is self-declared) asked to load from there.".to_string(),
    ] {
        assert!(text.contains(&shown), "{shown}: {text}");
    }
    h.save_screenshot(&evidence_png!("_folder_trust")).unwrap();
    h.with_app_mut(|app| app.attention_queue.decision_overlay = None);

    let plugins = crate::config::config_dir().join("plugins");
    write(&plugins, "installed-probe");
    h.with_app_mut(|app| {
        app.registries = crate::app::registry_views::RegistryViews::new_with_global(&plugins);
        app.launch_view_by_id_with_layout("installed-probe", None, &[], None)
    })
    .unwrap_err();
    let text = painted(&mut h, &pending(crate::host::plugin_admission::LOAD_INSTALLED_TOOL));
    assert!(
        text.contains("Load plugin installed-probe from") && text.contains("including later edits or reinstalls of it"),
        "{text}"
    );
    h.save_screenshot(&evidence_png!("_installed")).unwrap();
}

#[test]
fn screenshot_claude_question_decision_overlay() {
    use crate::broker::gate::{
        NeedsYouChoice, NeedsYouDetails, NeedsYouFile, NeedsYouKind, NeedsYouQuestion,
        PermissionMonitor,
    };
    let mut h = PlexiUiHarness::new_sized(1100.0, 760.0);
    let focused = add_focused_pane(&mut h);
    h.run_steps(2);
    let pane_id = h.with_app_mut(|app| {
        app.router.get_mut(0).name = "Release planning".into();
        let id = app.split_focused(true, None, false, false, None).unwrap();
        let terminal = app.windows[app.active_window]
            .panes
            .get_mut(&id)
            .and_then(Pane::as_terminal_mut)
            .unwrap();
        terminal.name = Some("Research agent".into());
        terminal.name_locked = true;
        id
    });
    h.focus_pane(focused).unwrap();
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let question = "Which color do you pick?";
    let id = monitor
        .file_needs_you_with_details(
            NeedsYouFile {
                kind: NeedsYouKind::Question,
                actor: crate::broker::principal::RecordOwner::Host("Claude Code".into()),
                resource: format!("pane:{pane_id}"),
                summary: question.into(),
                expires_at: None,
                run_tag: None,
            },
            Some(NeedsYouDetails {
                claude_questions: vec![NeedsYouQuestion {
                    question: question.into(),
                    header: "Color".into(),
                    multi_select: true,
                    options: vec![
                        NeedsYouChoice {
                            label: "Red".into(),
                            description: "Match the warm palette".into(),
                        },
                        NeedsYouChoice {
                            label: "Blue".into(),
                            description: "Match the cool palette".into(),
                        },
                    ],
                }],
                pane_id: Some(pane_id),
                ..Default::default()
            }),
        )
        .unwrap();
    h.with_app_mut(|app| {
        app.summon_decision_overlay();
        assert_eq!(app.active_focused_pane_id(), Some(focused));
        assert_eq!(
            app.attention_queue.decision_overlay.as_ref().unwrap().ask_id,
            id
        );
    });
    h.run_steps(3);
    assert!(h.host_has_label("· Research agent (Release planning)"));
    assert!(h.host_has_label(question));
    assert!(h.host_has_label("Match the warm palette"));
    assert!(h.host_has_label("Match the cool palette"));
    h.with_app_mut(|app| {
        assert!(!app.pick_decision_overlay_option(0));
        assert!(!app.pick_decision_overlay_option(2));
    });
    h.run_steps(3);
    assert!(h.host_has_label("Submit answers"));
    h.with_app_mut(|app| {
        assert!(app
            .ctx
            .memory(|memory| memory.has_focus(egui::Id::new("decision_overlay_other"))));
    });
    h.harness().key_press(egui::Key::Escape);
    h.run_steps(2);
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::I);
    h.step();
    assert!(h.with_app(|app| app.attention_queue.open));
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    h.with_app(|app| {
        assert_eq!(app.active_focused_pane_id(), Some(focused));
        let overlay = app.attention_queue.decision_overlay.as_ref().unwrap();
        assert_eq!(overlay.ask_id, id);
    });
    assert!(h.host_has_label("· Research agent (Release planning)"));
    assert!(h.host_has_label(question));
    assert!(h.host_has_label("Match the warm palette"));
    assert!(h.host_has_label("Match the cool palette"));
    h.save_screenshot(&crate::ui_tests::evidence_png!("_from_queue"))
        .unwrap();
}

#[test]
fn screenshot_attention_queue_all_states_themes() {
    use crate::app::attention_queue::{QueueBar, QueueCategory, QueueSource};
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    h.with_app_mut(|app| {
        app.attention_queue.synthetic_items = [
            QueueCategory::Ask,
            QueueCategory::Failed,
            QueueCategory::Done,
            QueueCategory::Notice,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, category)| QueueBar {
            ask: None,
            id: format!("fixture-{i}"),
            category,
            pane_id: i as u64 + 1,
            pane_name: format!("Agent {category:?}"),
            context_id: 0,
            context_path: "workspace / agent".into(),
            summary: format!(
                "{category:?}: Review the latest agent result and decide what to do next"
            ),
            command_text: String::new(),
            options: vec![],
            created_at_ms: i as u64,
            locked: false,
            source: QueueSource::Synthetic {
                id: format!("fixture-{i}"),
            },
        })
        .collect();
        app.sync_attention_queue();
        app.attention_queue.open = true;
        app.sync_attention_queue_layer();
    });
    for theme in ["plexi-night", "plexi-dusk", "plexi-dawn", "plexi-day"] {
        h.with_app_mut(|app| {
            let cfg = crate::ui::theme::preset_colors(theme).unwrap();
            app.colors = crate::ui::theme::Colors::from_config(&cfg);
            app.theme = crate::ui::theme::terminal_theme(
                &cfg,
                crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
            );
            crate::ui::theme::setup_style(&app.ctx, &app.colors);
        });
        for selected in 0..4 {
            h.with_app_mut(|app| {
                app.attention_queue.selected_bar_id = Some(format!("fixture-{selected}"));
            });
            h.run_steps(4);
            h.with_app(|app| assert_eq!(app.attention_queue.items.len(), 4));
            h.save_screenshot(&evidence_png!(&format!("_{theme}_{selected}")))
                .unwrap();
        }
    }
}

/// Stint 2043: the ask body's command text is readable in light and dark presets.
#[test]
fn screenshot_permission_ask_body_light_and_dark() {
    for theme in ["catppuccin-latte", "plexi-night"] {
        let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
        let pane_id = add_focused_pane(&mut h);
        h.with_app_mut(|app| {
            let cfg = crate::ui::theme::preset_colors(theme).unwrap();
            app.colors = crate::ui::theme::Colors::from_config(&cfg);
            app.theme = crate::ui::theme::terminal_theme(
                &cfg,
                crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
            );
            crate::ui::theme::setup_style(&app.ctx, &app.colors);
            app.enqueue_ask(
                "ask-theme",
                pane_id,
                "rm -rf ./target && cargo build --release",
                1_000,
                Vec::new(),
            );
            assert!(app.open_decision_overlay_for_ask("ask-theme"));
        });
        h.run_steps(4);
        h.save_screenshot(&evidence_png!(&format!("_{theme}")))
            .unwrap();
    }
}

#[test]
fn screenshot_attention_queue_realistic_asks_and_results() {
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    let monitor =
        crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
            .unwrap();
    monitor
        .file_needs_you(crate::broker::gate::NeedsYouFile {
            kind: crate::broker::gate::NeedsYouKind::Question,
            actor: crate::broker::principal::RecordOwner::requester(
                &crate::broker::principal::Principal::agent("agent:coder").unwrap(),
            ),
            resource: "src/app/attention_queue/mod.rs".to_string(),
            summary: "Should we return to parent conversation on Enter?".to_string(),
            expires_at: None,
            run_tag: None,
        })
        .unwrap();

    h.with_app_mut(|app| {
        app.record_child_agent_result(
            None,
            crate::workspace::QueuedChildResult {
                child_pane_id: 1042,
                child_agent: "researcher".to_string(),
                status: "completed".to_string(),
                summary: Some(
                    "Analyzed parent-first navigation patterns across codebase".to_string(),
                ),
                result_json: "{}".to_string(),
                finished_at_epoch_secs: 1000,
            },
        );
        app.sync_attention_queue();
        app.attention_queue.open = true;
        app.sync_attention_queue_layer();
    });

    h.run_steps(4);
    // The open queue lists both the agent's question and the finished
    // child's result, each with its own summary.
    let texts = painted_texts(&mut h);
    painted_rect(&texts, "Should we return to parent");
    painted_rect(&texts, "Analyzed parent-first");
    h.save_screenshot(&evidence_png!())
        .expect("render attention queue screenshot");
}

fn add_attention_result_terminal(
    app: &mut PlexiApp,
    agent: Option<(&str, &str)>,
    parent_pane_id: Option<PaneId>,
    spawned_by: Option<&str>,
) -> PaneId {
    let pane_id = app.host.alloc_pane_id();
    let mut terminal = TerminalPane::fixture(
        pane_id,
        app.ctx.clone(),
        app.pty_event_tx.clone(),
        egui_term::BackendSettings {
            shell: "/bin/sh".into(),
            ..Default::default()
        },
        14.0,
    )
    .expect("create attention-result terminal");
    if let Some((harness, role)) = agent {
        terminal.agent_harness = Some(harness.into());
        terminal.agent_role = Some(role.into());
        terminal.agent = Some(plexi_protocol::PaneAgentState {
            pane_id,
            state: plexi_protocol::AgentState::Idle,
            agent: harness.into(),
            detail: None,
            session_id: None,
        });
    }
    terminal.parent_pane_id = parent_pane_id;
    terminal.spawned_by = spawned_by.map(str::to_owned);
    let active_window = app.active_window;
    let window = &mut app.windows[active_window];
    window
        .panes
        .insert(pane_id, Pane::Terminal(Box::new(terminal)))
        .unwrap();
    let tile = window.tree.tiles.insert_pane(pane_id);
    if window.tree.root().is_none() {
        window.tree.root = Some(tile);
        window.focused_pane = Some(tile);
    }
    pane_id
}

/// Stint 2205: a live lead hears its worker; Ian sees only what needs him.
/// A dead lead's worker result and a live lead's worker permission ask are
/// rows named with their tree.
#[test]
fn screenshot_attention_queue_rows_name_their_agent_tree() {
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    h.step();
    h.with_app_mut(|app| {
        fn agent(
            app: &mut PlexiApp,
            name: &str,
            parent: Option<PaneId>,
            state: plexi_protocol::AgentState,
        ) -> PaneId {
            let id = add_attention_result_terminal(
                app,
                Some(("claude", name)),
                parent,
                parent.map(|p| format!("pane:{p}")).as_deref(),
            );
            set_attention_agent_state(app, id, state);
            if let Some(term) = app
                .windows
                .iter_mut()
                .find_map(|w| w.panes.get_mut(&id))
                .and_then(|p| p.as_terminal_mut())
            {
                term.name = Some(name.into());
            }
            id
        }
        use plexi_protocol::AgentState::{Failed, Idle, NeedsYou, Working};
        let dead_lead = agent(app, "stint-lead", None, Failed);
        let orphan = agent(app, "stint-worker", Some(dead_lead), Working);
        let live_lead = agent(app, "chief", None, Idle);
        let heard = agent(app, "tester", Some(live_lead), Working);
        let asker = agent(app, "reviewer", Some(live_lead), NeedsYou);
        // Every pane in the tree, so the frame keeps them all.
        let window = &mut app.windows[app.active_window];
        let tiles = [dead_lead, orphan, live_lead, heard, asker]
            .iter()
            .filter_map(|id| window.tree.tiles.find_pane(id))
            .collect();
        window.tree.root = Some(window.tree.tiles.insert_horizontal_tile(tiles));
        for (child, parent, summary) in [
            (orphan, dead_lead, "Opened the PR; lead was gone"),
            (heard, live_lead, "Tests pass; told the chief"),
        ] {
            app.record_child_agent_result(
                Some(parent),
                crate::workspace::QueuedChildResult {
                    child_pane_id: child,
                    child_agent: "stint-worker".to_string(),
                    status: "completed".to_string(),
                    summary: Some(summary.to_string()),
                    result_json: "{}".to_string(),
                    finished_at_epoch_secs: 1_000,
                },
            );
        }
        app.sync_attention_queue();
        app.windows[app.active_window].focused_pane = None;
        app.attention_queue.open = true;
        app.sync_attention_queue_layer();
    });
    h.run_steps(4);
    let texts = painted_texts(&mut h);
    painted_rect(&texts, "stint-lead › stint-worker");
    painted_rect(&texts, "chief › reviewer");
    assert!(
        !texts
            .iter()
            .any(|(_, text)| text.contains("told the chief")),
        "a live lead's worker result is the lead's, not a row"
    );
    h.save_screenshot(&evidence_png!())
        .expect("render agent tree rows screenshot");
}

fn set_attention_agent_state(
    app: &mut PlexiApp,
    pane_id: PaneId,
    state: plexi_protocol::AgentState,
) {
    app.windows
        .iter_mut()
        .find_map(|w| w.panes.get_mut(&pane_id))
        .and_then(|p| p.as_terminal_mut())
        .and_then(|t| t.agent.as_mut())
        .expect("agent terminal")
        .state = state;
}

/// Stint 1890: a question with nothing to pick shows Dismiss on `x`, with or
/// without its pane; a question with choices does not.
#[test]
fn screenshot_typed_question_rows_show_dismiss_key() {
    use crate::broker::gate::{NeedsYouDetails, NeedsYouFile, NeedsYouKind, PermissionMonitor};
    use crate::broker::principal::RecordOwner;

    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    add_focused_pane(&mut h);
    h.step();
    let (live, closing) = h.with_app_mut(|app| {
        let mut terminal = || app.split_focused(true, None, false, false, None).unwrap();
        (terminal(), terminal())
    });
    let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
    let file = |pane: u64, summary: &str, choices: &[&str]| {
        let owner = h.with_app(|app| app.pane_principal(pane).unwrap());
        monitor
            .file_needs_you_with_details(
                NeedsYouFile {
                    kind: NeedsYouKind::Question,
                    actor: RecordOwner::Pane(owner),
                    resource: "workspace".into(),
                    summary: summary.into(),
                    expires_at: None,
                    run_tag: None,
                },
                Some(NeedsYouDetails {
                    choices: choices.iter().map(|c| c.to_string()).collect(),
                    pane_id: Some(pane),
                    explicit_ask: true,
                    ..Default::default()
                }),
            )
            .unwrap()
    };
    let open_pane = file(live, "Which branch should I use?", &[]);
    let gone_pane = file(closing, "What should the release be called?", &[]);
    let choice = file(live, "Tea or coffee?", &["tea", "coffee"]);
    h.with_app_mut(|app| {
        app.close_pane_by_id(closing);
        app.toggle_attention_queue_list();
    });
    h.run_steps(4);
    let texts = painted_texts(&mut h);
    let dismiss = texts.iter().filter(|(_, text)| text.contains("Dismiss")).count();
    assert_eq!(dismiss, 2, "{texts:?}");
    h.save_screenshot(&evidence_png!()).unwrap();

    for id in [&open_pane, &gone_pane] {
        h.with_app_mut(|app| {
            app.attention_queue.selected_bar_id = Some(id.clone());
        });
        h.harness().key_press(egui::Key::X);
        h.run_steps(2);
    }
    let open: Vec<String> =
        monitor.host_records().open().into_iter().map(|row| row.id).collect();
    assert_eq!(open, [choice]);
}

#[test]
fn queue_selection_withdrawal_paints_a_hint() {
    let mut h = PlexiUiHarness::new_sized(520.0, 700.0);
    h.with_app_mut(|app| {
        app.enqueue_ask("selected", 0, "Withdrawn question", 1, Vec::new());
        app.enqueue_ask("remaining", 0, "Remaining question", 2, Vec::new());
        app.toggle_attention_queue_list();
    });
    h.run_steps(2);
    painted_rect(&painted_texts(&mut h), "Withdrawn question");

    h.with_app_mut(|app| {
        app.attention_queue
            .synthetic_items
            .retain(|bar| bar.id != "selected");
    });
    h.harness().key_press(egui::Key::X);
    h.run_steps(2);

    let texts = painted_texts(&mut h);
    let hint = painted_rect(&texts, "Selected item is no longer in the queue");
    let title = painted_rect(&texts, "Attention Queue");
    painted_rect(&texts, "Remaining question");
    assert!(
        hint.top() >= title.bottom(),
        "{hint:?} must be below the queue header {title:?}"
    );
    h.with_app(|app| {
        let panel = app
            .ctx
            .memory(|memory| memory.area_rect(egui::Id::new("attention_queue_panel")))
            .expect("rendered attention queue panel");
        assert!(
            panel.contains_rect(hint),
            "{hint:?} outside queue {panel:?}"
        );
        assert!(app.ctx.content_rect().contains_rect(hint));
    });
    h.save_screenshot(&crate::ui_tests::evidence_png!()).unwrap();
}

#[test]
fn attention_result_enter_and_click_use_live_parent_activation_paths() {
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    h.step();
    let (parent, child) = h.with_app_mut(|app| {
        let parent = add_attention_result_terminal(app, Some(("claude", "lead")), None, None);
        // A live lead hears its worker; a failed one leaves the result to Ian (stint 2205).
        set_attention_agent_state(app, parent, plexi_protocol::AgentState::Failed);
        let child = add_attention_result_terminal(
            app,
            Some(("claude", "result-worker")),
            Some(parent),
            Some("agent:lead"),
        );
        app.record_child_agent_result(
            Some(parent),
            crate::workspace::QueuedChildResult {
                child_pane_id: child,
                child_agent: "result-worker".to_string(),
                status: "completed".to_string(),
                summary: Some("Finished the parent-first navigation review".to_string()),
                result_json: "{}".to_string(),
                finished_at_epoch_secs: 1_000,
            },
        );
        app.close_pane_by_id(child);
        app.sync_attention_queue();
        app.windows[app.active_window].focused_pane = None;
        app.toggle_attention_queue_list();
        (parent, child)
    });

    // Keyboard Enter uses the host input path and resolves to the live parent.
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    h.with_app(|app| {
        assert_eq!(app.active_focused_pane_id(), Some(parent));
        assert!(
            app.attention_queue
                .items
                .iter()
                .any(|bar| bar.pane_id == child),
            "Enter must leave the child result reachable"
        );
    });

    // Clear focus, then click the rendered queue row through kittest's pointer path.
    h.with_app_mut(|app| {
        app.windows[app.active_window].focused_pane = None;
        app.toggle_attention_queue_list();
    });
    h.run_steps(2);
    let row_click = h.with_app(|app| {
        let panel = app
            .ctx
            .memory(|memory| memory.area_rect(egui::Id::new("attention_queue_panel")))
            .expect("rendered attention queue panel");
        egui::pos2(panel.center().x, panel.max.y - 28.0)
    });
    h.harness().input_mut().events.extend([
        egui::Event::PointerMoved(row_click),
        egui::Event::PointerButton {
            pos: row_click,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: row_click,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    h.run_steps(2);
    h.with_app(|app| {
        assert_eq!(app.active_focused_pane_id(), Some(parent));
        assert!(
            app.attention_queue
                .items
                .iter()
                .any(|bar| bar.pane_id == child),
            "click must leave the child result reachable"
        );
    });
}

#[test]
fn attention_mailbox_states_and_absence_of_second_queue_bar() {
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    h.step();

    let path_bar_shape_count = |h: &mut PlexiUiHarness| {
        let path_bar = egui::Rect::from_min_size(
            egui::pos2(0.0, crate::ui::style::TOOLBAR_H + 1.0),
            egui::vec2(
                h.with_app(|app| app.ctx.content_rect().width()),
                crate::ui::style::PATH_BAR_H,
            ),
        );
        h.harness()
            .output()
            .shapes
            .iter()
            .filter(|shape| {
                let painted = shape.shape.visual_bounding_rect();
                painted.is_positive() && path_bar.contains_rect(painted)
            })
            .count()
    };

    // 1. Empty state
    h.run_steps(4);
    let empty_path_bar_shape_count = path_bar_shape_count(&mut h);
    h.with_app(|app| {
        let mailbox_rect = app
            .ctx
            .data(|d| d.get_temp::<egui::Rect>(egui::Id::new("attention_mailbox_rect")))
            .expect("mailbox rect rendered in empty state");
        assert!(mailbox_rect.width() > 0.0 && mailbox_rect.height() > 0.0);
    });

    // 2. Asks-present state
    let pane_id = h.with_app_mut(|app| {
        let pid = app.host.alloc_pane_id();
        app.enqueue_ask(
            "ask-mb-1",
            pid,
            "permission: allow cargo test",
            1_000,
            Vec::new(),
        );
        pid
    });
    h.run_steps(4);
    assert_eq!(
        path_bar_shape_count(&mut h),
        empty_path_bar_shape_count,
        "the path bar paint must not gain a second attention queue affordance when asks arrive"
    );
    h.with_app(|app| {
        let mailbox_rect = app
            .ctx
            .data(|d| d.get_temp::<egui::Rect>(egui::Id::new("attention_mailbox_rect")))
            .expect("mailbox rect rendered in asks state");
        assert!(mailbox_rect.width() > 0.0);
        assert_eq!(app.attention_queue.ask_count(), 1);
    });

    // 3. Failure/result state
    h.with_app_mut(|app| {
        app.attention_queue.synthetic_items.clear();
        app.attention_queue
            .answered_ask_ids
            .insert("ask-mb-1".to_string());
        app.record_child_agent_result(
            None,
            crate::workspace::QueuedChildResult {
                child_pane_id: pane_id,
                child_agent: "worker".to_string(),
                status: "failed".to_string(),
                summary: Some("Build failed with compilation error".to_string()),
                result_json: "{}".to_string(),
                finished_at_epoch_secs: 1000,
            },
        );
        app.sync_attention_queue();
    });
    h.run_steps(4);
    assert_eq!(
        path_bar_shape_count(&mut h),
        empty_path_bar_shape_count,
        "the path bar paint must not gain a second attention queue affordance for failures"
    );
    h.with_app(|app| {
        let mailbox_rect = app
            .ctx
            .data(|d| d.get_temp::<egui::Rect>(egui::Id::new("attention_mailbox_rect")))
            .expect("mailbox rect rendered in failure state");
        assert!(mailbox_rect.width() > 0.0);
        assert_eq!(app.attention_queue.ask_count(), 0);
        assert!(app.attention_queue.failed_count() > 0);
        assert_eq!(
            app.ctx.data(|d| {
                d.get_temp::<egui::Color32>(egui::Id::new("attention_mailbox_color"))
            }),
            Some(app.colors.zoom_failed),
            "failed attention mailbox must use the zoom_failed color"
        );
    });
}

#[test]
fn attention_mailbox_pointer_and_keyboard_activation_preserve_decision_and_parent_first_semantics(
) {
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    h.step();

    // Initially closed
    h.with_app(|app| assert!(!app.attention_queue.open));

    let mb_rect = h.with_app(|app| {
        app.ctx
            .data(|d| d.get_temp::<egui::Rect>(egui::Id::new("attention_mailbox_rect")))
            .expect("mailbox rect")
    });

    // Guard/mutation test: click somewhere else (not the mailbox)
    let miss_pos = egui::pos2(10.0, 10.0);
    h.harness().input_mut().events.extend([
        egui::Event::PointerMoved(miss_pos),
        egui::Event::PointerButton {
            pos: miss_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: miss_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    h.step();
    h.with_app(|app| {
        assert!(
            !app.attention_queue.open,
            "clicking outside mailbox must not open queue list"
        );
    });

    // Pointer click on mailbox opens the queue list
    let click_pos = mb_rect.center();
    h.harness().input_mut().events.extend([
        egui::Event::PointerMoved(click_pos),
        egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    h.step();
    h.with_app(|app| {
        assert!(
            app.attention_queue.open,
            "pointer click on mailbox must open attention queue list"
        );
    });

    // Click again toggles it closed
    h.harness().input_mut().events.extend([
        egui::Event::PointerMoved(click_pos),
        egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    h.step();
    h.with_app(|app| {
        assert!(
            !app.attention_queue.open,
            "second click on mailbox must close attention queue list"
        );
    });

    // Keyboard Cmd+I toggles it open
    h.harness()
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::I);
    h.step();
    h.with_app(|app| {
        assert!(
            app.attention_queue.open,
            "Cmd+I must open attention queue list"
        );
    });

    // Close list with Esc
    h.harness().key_press(egui::Key::Escape);
    h.step();
    h.with_app(|app| {
        assert!(
            !app.attention_queue.open,
            "Esc must close attention queue list"
        );
    });

    // Verify decision actions: an open ask can be opened in Decision Overlay via Enter
    let ask_pane = add_focused_pane(&mut h);
    h.with_app_mut(|app| {
        app.enqueue_ask(
            "ask-decision-test",
            ask_pane,
            "permission: allow rm -rf",
            1_000,
            Vec::new(),
        );
        app.toggle_attention_queue_list();
    });
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    h.with_app(|app| {
        assert!(
            app.attention_queue.decision_overlay.is_some(),
            "Enter on an ask bar must open Decision Overlay"
        );
    });

    // Close overlay with Esc
    h.harness().key_press(egui::Key::Escape);
    h.run_steps(2);
    h.with_app_mut(|app| {
        app.attention_queue
            .answered_ask_ids
            .insert("ask-decision-test".to_string());
        app.attention_queue
            .synthetic_items
            .retain(|b| b.id != "ask-decision-test");
        app.close_pane_by_id(ask_pane);
        app.sync_attention_queue();
    });

    // Verify parent-first result navigation is preserved (stint 0962)
    let (parent, child) = h.with_app_mut(|app| {
        let parent = add_attention_result_terminal(app, Some(("claude", "lead")), None, None);
        // A live lead hears its worker; a failed one leaves the result to Ian (stint 2205).
        set_attention_agent_state(app, parent, plexi_protocol::AgentState::Failed);
        let child = add_attention_result_terminal(
            app,
            Some(("claude", "worker")),
            Some(parent),
            Some("agent:lead"),
        );
        app.record_child_agent_result(
            Some(parent),
            crate::workspace::QueuedChildResult {
                child_pane_id: child,
                child_agent: "worker".to_string(),
                status: "completed".to_string(),
                summary: Some("Task finished".to_string()),
                result_json: "{}".to_string(),
                finished_at_epoch_secs: 1_000,
            },
        );
        app.close_pane_by_id(child);
        app.sync_attention_queue();
        app.windows[app.active_window].focused_pane = None;
        app.toggle_attention_queue_list();
        (parent, child)
    });
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(2);
    h.with_app(|app| {
        assert_eq!(
            app.active_focused_pane_id(),
            Some(parent),
            "parent-first navigation must activate parent pane"
        );
        assert!(
            app.attention_queue
                .items
                .iter()
                .any(|bar| bar.pane_id == child),
            "child result remains reachable"
        );
    });
}

#[test]
fn screenshot_attention_mailbox_empty_asks_results_narrow_and_scaled() {
    // 1. Empty state
    {
        let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
        h.run_steps(4);
        let shot = evidence_png!("_empty");
        h.save_screenshot(&shot)
            .expect("render empty mailbox screenshot");
        assert!(std::path::Path::new(&shot).exists());
        let png_bytes = std::fs::read(&shot).expect("read screenshot");
        assert!(!png_bytes.is_empty());
        let _ = std::fs::remove_file(&shot);
    }

    // 2. Asks-present state
    {
        let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
        h.with_app_mut(|app| {
            let pid = app.host.alloc_pane_id();
            app.enqueue_ask(
                "ask-shot",
                pid,
                "permission: Allow flash: cargo test --workspace",
                1_000,
                Vec::new(),
            );
        });
        h.run_steps(4);
        let shot = evidence_png!("_asks");
        h.save_screenshot(&shot)
            .expect("render asks mailbox screenshot");
        assert!(std::path::Path::new(&shot).exists());
        let png_bytes = std::fs::read(&shot).expect("read screenshot");
        assert!(!png_bytes.is_empty());
        let _ = std::fs::remove_file(&shot);
    }

    // 3. Failed state
    {
        let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
        h.with_app_mut(|app| {
            app.record_child_agent_result(
                None,
                crate::workspace::QueuedChildResult {
                    child_pane_id: 1041,
                    child_agent: "builder".to_string(),
                    status: "failed".to_string(),
                    summary: Some("Build failed with a compiler error".to_string()),
                    result_json: "{}".to_string(),
                    finished_at_epoch_secs: 1000,
                },
            );
            app.sync_attention_queue();
        });
        h.run_steps(4);
        let shot = evidence_png!("_failed");
        h.save_screenshot(&shot)
            .expect("render failed mailbox screenshot");
        assert!(std::path::Path::new(&shot).exists());
        let png_bytes = std::fs::read(&shot).expect("read screenshot");
        assert!(!png_bytes.is_empty());
        let _ = std::fs::remove_file(&shot);
    }

    // 4. Completed-result state
    {
        let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
        h.with_app_mut(|app| {
            app.record_child_agent_result(
                None,
                crate::workspace::QueuedChildResult {
                    child_pane_id: 1042,
                    child_agent: "researcher".to_string(),
                    status: "completed".to_string(),
                    summary: Some("Analyzed navigation patterns".to_string()),
                    result_json: "{}".to_string(),
                    finished_at_epoch_secs: 1000,
                },
            );
            app.sync_attention_queue();
        });
        h.run_steps(4);
        let shot = evidence_png!("_results");
        h.save_screenshot(&shot)
            .expect("render results mailbox screenshot");
        assert!(std::path::Path::new(&shot).exists());
        let png_bytes = std::fs::read(&shot).expect("read screenshot");
        assert!(!png_bytes.is_empty());
        let _ = std::fs::remove_file(&shot);
    }

    // 5. Narrow width (700.0)
    {
        let mut h = PlexiUiHarness::new_sized(700.0, 800.0);
        h.with_app_mut(|app| {
            let pid = app.host.alloc_pane_id();
            app.enqueue_ask(
                "ask-narrow",
                pid,
                "permission: Allow narrow layout",
                1_000,
                Vec::new(),
            );
        });
        h.run_steps(4);
        let shot = evidence_png!("_narrow");
        h.save_screenshot(&shot)
            .expect("render narrow mailbox screenshot");
        assert!(std::path::Path::new(&shot).exists());
        let png_bytes = std::fs::read(&shot).expect("read screenshot");
        assert!(!png_bytes.is_empty());
        let _ = std::fs::remove_file(&shot);
    }

    // 6. High UI scale (1.5x)
    {
        let mut h = PlexiUiHarness::new_sized_scaled(1280.0, 800.0, 1.5);
        h.with_app_mut(|app| {
            let pid = app.host.alloc_pane_id();
            app.enqueue_ask(
                "ask-scaled",
                pid,
                "permission: Allow high scale layout",
                1_000,
                Vec::new(),
            );
        });
        h.run_steps(4);
        let shot = evidence_png!("_scaled");
        h.save_screenshot(&shot)
            .expect("render scaled mailbox screenshot");
        assert!(std::path::Path::new(&shot).exists());
        let png_bytes = std::fs::read(&shot).expect("read screenshot");
        assert!(!png_bytes.is_empty());
        let _ = std::fs::remove_file(&shot);
    }
}

/// Stint 2153: a global agent definition that no longer loads reaches the
/// attention queue as the launch notice, naming the agent directory.
#[test]
fn screenshot_attention_queue_agent_not_loaded() {
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    let agent = crate::config::config_dir()
        .join("agents")
        .join("chess-opponent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(agent.join("AGENT.md"), "prompt").unwrap();
    std::fs::write(
        agent.join("settings.toml"),
        "[agent]\nid = \"chess-opponent\"\ndisplay_name = \"Chess\"\ndefault_tier = \"medium\"\n",
    )
    .unwrap();

    h.with_app_mut(|app| {
        app.surface_retired_data_notices();
        app.sync_attention_queue();
        app.open_attention_queue_list();
    });
    for theme in ["plexi-dusk", "plexi-dawn"] {
        h.with_app_mut(|app| {
            let cfg = crate::ui::theme::preset_colors(theme).unwrap();
            app.colors = crate::ui::theme::Colors::from_config(&cfg);
            app.theme = crate::ui::theme::terminal_theme(
                &cfg,
                crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
            );
            crate::ui::theme::setup_style(&app.ctx, &app.colors);
        });
        h.run_steps(4);
        let texts = painted_texts(&mut h);
        painted_rect(&texts, "Agent not loaded");
        painted_rect(&texts, "Host: agent definitions");
        h.save_screenshot(&evidence_png!(&format!("_{theme}")))
            .expect("render attention queue screenshot");
    }
    // Enter opens the whole fix, with Acknowledge.
    h.harness().key_press(egui::Key::Enter);
    h.run_steps(4);
    let texts = painted_texts(&mut h);
    painted_rect(&texts, "Acknowledge");
    h.save_screenshot(&evidence_png!("_overlay"))
        .expect("render acknowledge overlay screenshot");
}

/// Stint 2182: a queue longer than the window scrolls to the selected row.
#[test]
fn screenshot_attention_queue_long_list_scrolled() {
    use crate::app::attention_queue::{QueueBar, QueueCategory, QueueSource};
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    h.with_app_mut(|app| {
        app.attention_queue.synthetic_items = (0..40)
            .map(|i| QueueBar {
                ask: None,
                id: format!("fixture-{i}"),
                category: QueueCategory::Done,
                pane_id: 0,
                pane_name: format!("worker {}", i + 1),
                context_id: 0,
                context_path: "workspace / agent".into(),
                summary: "Finished: review the result".into(),
                command_text: String::new(),
                options: vec![],
                created_at_ms: i as u64,
                locked: false,
                source: QueueSource::Synthetic {
                    id: format!("fixture-{i}"),
                },
            })
            .collect();
        app.toggle_attention_queue_list();
    });
    h.run_steps(4);
    for _ in 0..29 {
        h.harness().key_press(egui::Key::J);
        h.run_steps(2);
    }
    h.with_app(|app| {
        assert_eq!(
            app.attention_queue.selected_bar_id.as_deref(),
            Some("fixture-29")
        );
        let row = app
            .ctx
            .read_response(egui::Id::new((
                "queue_bar_activate",
                &"fixture-29".to_string(),
            )))
            .expect("selected row laid out");
        assert!(row.interact_rect.height() >= row.rect.height() - 0.5);
    });
    for theme in ["plexi-dusk", "plexi-dawn"] {
        h.with_app_mut(|app| {
            let cfg = crate::ui::theme::preset_colors(theme).unwrap();
            app.colors = crate::ui::theme::Colors::from_config(&cfg);
            app.theme = crate::ui::theme::terminal_theme(
                &cfg,
                crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
            );
            crate::ui::theme::setup_style(&app.ctx, &app.colors);
        });
        h.run_steps(4);
        h.save_screenshot(&evidence_png!(&format!("_{theme}")))
            .unwrap();
    }
}

/// Stint 2201: the bundled Follow the work plugin, through its real Python
/// runtime and consent prompt, shows a three-level live agent tree with the
/// person's decision; Enter focuses the selected live agent in this context.
fn follow_work_pane(
    app: &mut PlexiApp,
    pane: PaneId,
) -> Option<&mut crate::host::wasm_python::LivePythonPane> {
    let window = app.active_window;
    match &mut app.windows[window]
        .panes
        .get_mut(&pane)?
        .as_view_mut()?
        .runtime
    {
        ViewRuntime::Python(p) => Some(p),
        _ => None,
    }
}

fn follow_work_labels(h: &mut PlexiUiHarness, pane: PaneId) -> Vec<String> {
    h.with_app_mut(|app| {
        follow_work_pane(app, pane)
            .map(|p| {
                p.semantic_state()
                    .nodes
                    .into_iter()
                    .filter_map(|n| n.label)
                    .collect()
            })
            .unwrap_or_default()
    })
}

fn wait_for_follow_work(h: &mut PlexiUiHarness, pane: PaneId, want: impl Fn(&[String]) -> bool) {
    let start = Instant::now();
    loop {
        let labels = follow_work_labels(h, pane);
        if want(&labels) {
            return;
        }
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(60)),
            "follow-work never showed the expected rows: {labels:?}"
        );
        h.step();
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn grant_follow_once(h: &mut PlexiUiHarness, pane: PaneId) {
    let start = Instant::now();
    while !h.with_app_mut(|app| {
        follow_work_pane(app, pane).is_some_and(|p| p.has_pending_capability_prompt())
    }) {
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(60)),
            "no agents.follow prompt"
        );
        h.step();
        std::thread::sleep(Duration::from_millis(25));
    }
    // Waiting in the broker can precede the first paint of a new prompt.
    // Present this request before advancing the test-only arming clock.
    h.run_steps(4);
    h.harness().get_by_label("Grant once");
    h.with_app_mut(|app| {
        if let Some(p) = follow_work_pane(app, pane) {
            p.backdate_capability_guard(crate::broker::consent::ARM_DELAY);
        }
    });
    h.run_steps(5);
    h.harness().get_by_label("Grant once").click();
}

/// Seeds lead › reviewer › worker, the worker asking the person, and opens
/// the plugin after granting `agents.follow` through the real prompt.
fn open_follow_work(h: &mut PlexiUiHarness) -> (PaneId, [PaneId; 3]) {
    let agents = h.with_app_mut(|app| {
        fn agent(
            app: &mut PlexiApp,
            name: &str,
            parent: Option<PaneId>,
            state: plexi_protocol::AgentState,
        ) -> PaneId {
            let id = add_attention_result_terminal(
                app,
                Some(("claude", name)),
                parent,
                parent.map(|p| format!("pane:{p}")).as_deref(),
            );
            set_attention_agent_state(app, id, state);
            if let Some(term) = app
                .windows
                .iter_mut()
                .find_map(|w| w.panes.get_mut(&id))
                .and_then(|p| p.as_terminal_mut())
            {
                term.name = Some(name.into());
            }
            id
        }
        use plexi_protocol::AgentState::{NeedsYou, Working};
        let lead = agent(app, "chief", None, Working);
        let reviewer = agent(app, "reviewer", Some(lead), Working);
        let worker = agent(app, "worker", Some(reviewer), NeedsYou);
        let window = &mut app.windows[app.active_window];
        let tiles = [lead, reviewer, worker]
            .iter()
            .filter_map(|id| window.tree.tiles.find_pane(id))
            .collect();
        window.tree.root = Some(window.tree.tiles.insert_horizontal_tile(tiles));
        window.focused_pane = window.tree.tiles.find_pane(&lead);
        app.sync_attention_queue();
        [lead, reviewer, worker]
    });
    h.run_steps(2);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/follow-work");
    let pane = h
        .with_app_mut(|app| {
            crate::testing::open_bundled_view(app, "follow-work", &[], dir)
        })
        .expect("open follow-work");
    grant_follow_once(h, pane);
    wait_for_follow_work(h, pane, |l| {
        l.iter()
            .any(|s| s.contains("chief  ›  reviewer  ›  worker"))
            && l.iter().any(|s| s.contains("Check agent pane"))
    });
    (pane, agents)
}

// layout-surface: src/ui/dialog.rs
#[test]
fn screenshot_follow_work_shows_the_live_tree_and_decision() {
    let _on = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::FollowWork]);
    for theme in ["plexi-dawn", "plexi-dusk"] {
        for (width, height) in [(1280.0, 800.0), (420.0, 600.0)] {
            let mut h = PlexiUiHarness::new_sized(width, height);
            apply_fixture_theme(&mut h, theme);
            h.step();
            let (pane, _) = open_follow_work(&mut h);
            let labels = follow_work_labels(&mut h, pane);
            assert!(
                labels
                    .iter()
                    .any(|s| s == "Open the agent pane to see what it needs."),
                "{labels:?}"
            );
            h.run_steps(3);
            h.save_screenshot(&evidence_png!(&format!("_{theme}_{width}x{height}")))
                .expect("follow-work screenshot");
        }
    }
}

#[test]
fn follow_work_esc_closes_back() {
    let _on = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::FollowWork]);
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    h.step();
    let (pane, [lead, ..]) = open_follow_work(&mut h);
    h.focus_pane(pane).expect("plugin owns input");
    h.run_steps(2);
    h.harness().key_press(egui::Key::Escape);
    let start = Instant::now();
    while h.with_app(|app| app.windows.iter().any(|w| w.panes.contains_key(&pane))) {
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(30)),
            "Esc did not close follow-work"
        );
        h.step();
        std::thread::sleep(Duration::from_millis(25));
    }
    let focused = h.with_app(|app| app.active_focused_pane_id());
    assert_eq!(focused, Some(lead), "Esc returns to the invoking pane");
}

#[test]
fn follow_work_enter_focuses_the_selected_agent() {
    let _on = crate::release::set_test_experiments(&[crate::release::ReleaseFeature::FollowWork]);
    let mut h = PlexiUiHarness::new_sized(1280.0, 800.0);
    h.step();
    let (pane, [_, _, worker]) = open_follow_work(&mut h);
    h.focus_pane(pane).expect("plugin owns input");
    h.run_steps(2);
    h.harness().key_press(egui::Key::Enter);
    // A one-time watch grant does not authorize a later focus.
    grant_follow_once(&mut h, pane);
    h.run_steps(6);
    let start = Instant::now();
    loop {
        let focused = h.with_app(|app| app.active_focused_pane_id());
        if focused == Some(worker) {
            break;
        }
        assert!(
            start.elapsed() < crate::testing::load_aware_timeout(Duration::from_secs(30)),
            "Enter did not focus the worker: {focused:?}"
        );
        h.step();
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn follow_work_off_by_default_refuses_to_open() {
    let _off = crate::release::set_test_experiments(&[]);
    let mut h = PlexiUiHarness::new_sized(800.0, 600.0);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/follow-work");
    let opened =
        h.with_app_mut(|app| crate::testing::open_bundled_view(app, "follow-work", &[], dir));
    assert!(
        opened.is_err(),
        "follow_work off must refuse the launch: {opened:?}"
    );
}
