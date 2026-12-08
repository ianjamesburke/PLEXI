mod agent_children_tests;
mod agent_status_truth_tests;
mod context_tests;
mod focus_tests;
mod misc_tests;
mod navigation_tests;
mod notification_tests;
mod pane_invariant_tests;
mod pane_lifecycle_consumers;
mod root_permit_tests;
mod shortcut_tests;

mod cli_parity_tests;
mod strip_regression_tests;
mod zoom_tests;

mod move_tests;
mod wrap_tests;

mod close_confirm_target_tests;
mod close_selection_tests;

mod core_only_tests;

pub(crate) mod consent_input_guard_tests;

mod terminal_key_release_tests;
mod terminal_ctrl_enter_tests;
mod terminal_page_scroll_tests;
mod command_palette_input_tests;
mod command_palette_oracle_tests;

#[cfg(unix)]
mod pane_close_tests;
