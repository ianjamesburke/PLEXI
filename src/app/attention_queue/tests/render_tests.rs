use super::*;

fn option_row_heights(recommend_first: bool) -> Vec<f32> {
    let mut h = HostHarness::new();
    let id = "ask-rows";
    let pane = h.add_test_pane();
    h.app.enqueue_ask(id, pane, "cargo test", 1_000, Vec::new());
    assert!(h.app.open_decision_overlay_for_ask(id));
    let overlay = h.app.attention_queue.decision_overlay.as_mut().unwrap();
    overlay.options = default_ask_options();
    overlay.options[0].recommended = recommend_first;
    overlay.options[1].label =
        "A very long option label that cannot possibly fit on a single line of the card, \
             and keeps going well past the modal width"
            .to_string();
    h.run_frames(3);
    h.app
        .approval_buttons
        .iter()
        .map(|b| b.bounds[3] - b.bounds[1])
        .collect()
}

#[test]
fn decision_overlay_option_rows_have_equal_height() {
    for recommend_first in [true, false] {
        let heights = option_row_heights(recommend_first);
        assert_eq!(heights.len(), 3, "three option rows");
        assert!(
            heights.iter().all(|h| (h - heights[0]).abs() < 0.5),
            "rows differ (recommended={recommend_first}): {heights:?}"
        );
    }
    let with = option_row_heights(true);
    let without = option_row_heights(false);
    assert!(
        (with[0] - without[0]).abs() < 0.5,
        "tag must not inflate the row"
    );
}

#[test]
fn attention_queue_header_never_duplicate_counts() {
    // total == 0
    let h_zero = format_attention_queue_header_count(0, 0);
    assert_eq!(h_zero, "0 items");

    // asks == 0, total > 0
    let h_no_asks = format_attention_queue_header_count(0, 3);
    assert_eq!(h_no_asks, "3 items");
    assert!(
        !h_no_asks.contains('0'),
        "asks==0 must not print ◆0: {h_no_asks}"
    );

    // asks == total (must show the number 3 only once!)
    let h_all_asks = format_attention_queue_header_count(3, 3);
    assert_eq!(h_all_asks, "◆3 items");
    assert_eq!(
        h_all_asks.matches('3').count(),
        1,
        "asks==total must print the count once: {h_all_asks}"
    );

    // singular asks == total == 1
    assert_eq!(format_attention_queue_header_count(1, 1), "◆1 item");

    // 0 < asks < total
    let h_mixed = format_attention_queue_header_count(2, 5);
    assert_eq!(h_mixed, "◆2 · 5 items");
}

#[test]
fn attention_mailbox_formatting_states() {
    // Empty state: lowered flag, 0 count, Empty visual state
    let (icon, count, state) = format_attention_mailbox(0, 0, 0);
    assert_eq!(icon, "\u{1F4ED}");
    assert_eq!(count, "0");
    assert_eq!(state, AttentionMailboxVisualState::Empty);

    // Asks present: raised flag, asks count, AsksPresent state
    let (icon, count, state) = format_attention_mailbox(1, 0, 1);
    assert_eq!(icon, "\u{1F4EC}");
    assert_eq!(count, "1");
    assert_eq!(state, AttentionMailboxVisualState::AsksPresent);

    // Asks present with additional non-ask items: asks · total
    let (icon, count, state) = format_attention_mailbox(2, 1, 5);
    assert_eq!(icon, "\u{1F4EC}");
    assert_eq!(count, "2 · 5");
    assert_eq!(state, AttentionMailboxVisualState::AsksPresent);

    // Failure state: 0 asks, failed > 0: raised flag, total count, Failed state
    let (icon, count, state) = format_attention_mailbox(0, 2, 3);
    assert_eq!(icon, "\u{1F4EC}");
    assert_eq!(count, "3");
    assert_eq!(state, AttentionMailboxVisualState::Failed);

    // Result/notice state: 0 asks, 0 failed, total > 0: raised flag, total count, ResultOrNotice state
    let (icon, count, state) = format_attention_mailbox(0, 0, 4);
    assert_eq!(icon, "\u{1F4EC}");
    assert_eq!(count, "4");
    assert_eq!(state, AttentionMailboxVisualState::ResultOrNotice);
}
