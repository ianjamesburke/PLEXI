use super::*;

#[test]
fn context_1041_parked_rename_releases_input() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1041, tmp.path());
    h.app.sidebar_visible = true;
    h.app.open_context_rename(1);
    h.run_frames(2);
    h.app.park_context(1);
    h.run_frames(2);
    assert!(
        h.app.context_rename.is_none(),
        "parking hides the editor and must cancel rename"
    );
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_direct_router_navigation_releases_rename_input() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    push_secondary_context(&mut h, 900_1044, tmp.path());
    h.app.open_context_rename(0);
    h.run_frames(2);
    h.app.router.set_active(1);
    h.run_frames(1);
    assert!(
        h.app.context_rename.is_none(),
        "direct navigation must cancel rename before routing input"
    );
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_pane_rename_cannot_replace_context_draft() {
    let mut h = HostHarness::new();
    let pane = h.add_test_pane();
    h.focus_pane(pane);
    h.app.open_context_rename(0);
    h.app.context_rename.as_mut().unwrap().buffer = "context draft".into();
    h.app.open_rename_for_focused();
    assert_ne!(h.app.rename_buffer, "context draft");
    h.app.commit_context_rename();
    assert_eq!(h.app.router.get(0).name.to_string(), "context draft");
}

#[test]
fn context_1041_target_identity_survives_reorder_and_missing_target_cancels() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1045, tmp.path());
    h.app.open_context_rename(1);
    h.app.context_rename.as_mut().unwrap().buffer = "target".into();
    h.app.router.apply_order(&[1, 0]);
    h.app.commit_context_rename();
    let target = h.app.router.position(|c| c.context_id == 900_1045).unwrap();
    assert_eq!(h.app.router.get(target).name.to_string(), "target");
    h.app.open_context_rename(target);
    h.app.router.remove_at(target);
    h.run_frames(1);
    assert!(h.app.context_rename.is_none());
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_unpark_cancels_rename_and_returns_input() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1046, tmp.path());
    h.app.park_context(1);
    h.app.open_context_rename(0);
    h.app.unpark_context(1);
    h.run_frames(1);
    assert!(h.app.context_rename.is_none());
    assert!(!h.app.input_captured_by_overlay());
}


#[test]
fn context_1041_rename_switch_cancel_commit_and_remove() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1043, tmp.path());
    h.app.sidebar_visible = true;
    h.app.open_context_rename(1);
    h.run_frames(2);
    assert_eq!(
        h.app.focus_stack.top().as_ref(),
        Some(&crate::app::FocusKind::ContextRename)
    );
    h.app.switch_workspace(1);
    assert!(h.app.context_rename.is_none());
    assert!(!h.app.input_captured_by_overlay());
    h.app.open_context_rename(1);
    h.app.context_rename.as_mut().unwrap().buffer = "changed".into();
    h.run_frames(2);
    frame_with_events(
        &mut h,
        vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_ne!(h.app.router.get(1).name.to_string(), "changed");
    h.app.open_context_rename(1);
    h.app.context_rename.as_mut().unwrap().buffer = "changed".into();
    h.run_frames(2);
    frame_with_events(
        &mut h,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_eq!(h.app.router.get(1).name.to_string(), "changed");
    h.app.open_context_rename(1);
    h.app.delete_context(1);
    assert!(h.app.context_rename.is_none());
    assert!(!h.app.input_captured_by_overlay());
}

#[test]
fn context_1041_backspace_does_not_delete_blank_context() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = HostHarness::new();
    push_secondary_context(&mut h, 900_1042, tmp.path());
    h.app.switch_workspace(1);
    h.run_frames(2);
    for _ in 0..3 {
        frame_with_events(
            &mut h,
            vec![egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        frame_with_events(
            &mut h,
            vec![egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
    }
    assert_eq!(h.app.router.len(), 2, "backspace must not remove a context");
}










