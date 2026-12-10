use super::*;
use crate::host::pane::{Pane, PortalPane};
use crate::ui::list::ListRowPips;
use plexi_host_model::picker::PickerState;

fn test_command_entry(
    action: PaletteCommand,
    name: &str,
    description: &str,
    search_text: &str,
    chip: &'static str,
) -> PaletteEntry {
    PaletteEntry::Command(
        DiscoveredCommand {
            action,
            name: name.to_string().into(),
            description: description.to_string().into(),
            search_text: search_text.to_string().into(),
            chord: None,
            unavailable: None,
            menu_name: None,
            group: None,
            mark: None,
            on_selection: false,
            fields: Vec::new(),
        },
        vec![chip],
    )
}

fn test_app_entry(id: &str, name: &str, description: &str, search_text: &str) -> PaletteEntry {
    let CommandRowId::Command(action) = test_app_row_id(id) else {
        unreachable!("app fixture must be a registered command");
    };
    test_command_entry(action, name, description, search_text, "view")
}

mod config_tests;
mod execute_tests;
mod host_step_tests;
mod row_tests;
mod session_tests;
mod user_command_tests;

use execute_tests::test_window;
use row_tests::{click_row, test_pane};
