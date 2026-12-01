//! The Explorer preferences: one value the host owns, shown by every open
//! Explorer and given to every new one. It is kept in `[explorer]` of the
//! global `config.toml`, written after a debounce so quick toggles write once.

use super::PlexiApp;
use crate::file_browser::ExplorerPrefs;
use std::time::{Duration, Instant};

const PERSIST_DEBOUNCE: Duration = Duration::from_millis(500);

impl PlexiApp {
    /// Adopt a change made in one Explorer, show it in the others and
    /// schedule the write.
    pub(crate) fn set_explorer_prefs(&mut self, prefs: ExplorerPrefs) {
        if prefs == self.explorer_prefs {
            return;
        }
        self.show_explorer_prefs(prefs);
        self.explorer_prefs_persist_at = Some(Instant::now() + PERSIST_DEBOUNCE);
        self.ctx.request_repaint_after(PERSIST_DEBOUNCE);
    }

    /// Adopt `[explorer]` from a freshly loaded config. A pending local change
    /// wins so a reload cannot undo a toggle made before the debounced write.
    pub(crate) fn adopt_config_explorer_prefs(&mut self, configured: ExplorerPrefs) {
        if self.explorer_prefs_persist_at.is_some() || configured == self.explorer_prefs {
            return;
        }
        self.show_explorer_prefs(configured);
    }

    fn show_explorer_prefs(&mut self, prefs: ExplorerPrefs) {
        log::info!("explorer_prefs: {:?} -> {prefs:?}", self.explorer_prefs);
        self.explorer_prefs = prefs;
        for pane in self
            .windows
            .iter_mut()
            .flat_map(|window| window.panes.values_mut())
        {
            pane.apply_explorer_prefs(&self.explorer_prefs);
        }
    }

    /// Write the preferences to the global config once the debounce has
    /// elapsed. A failure is logged and shown; the choice holds for the session.
    pub(crate) fn flush_explorer_prefs_persist(&mut self) {
        if self
            .explorer_prefs_persist_at
            .is_some_and(|due| Instant::now() >= due)
        {
            self.flush_explorer_prefs_persist_now();
        }
    }

    /// Flush a pending debounced write immediately (e.g. at shutdown).
    pub(crate) fn flush_explorer_prefs_persist_now(&mut self) {
        if self.explorer_prefs_persist_at.take().is_none() {
            return;
        }
        let path = crate::config::config_path();
        let prefs = &self.explorer_prefs;
        match crate::config::edit::edit_config_file(&path, |doc| write_prefs(doc, prefs)) {
            Ok(()) => log::info!("explorer_prefs: persisted {prefs:?} to {}", path.display()),
            Err(error) => {
                log::warn!("explorer_prefs: could not persist: {error}");
                self.config_notice = Some((
                    format!("Explorer settings were not saved: {error}"),
                    Instant::now(),
                ));
            }
        }
    }
}

/// Set each `[explorer]` key whose value differs from what the document says,
/// so untouched keys keep their spelling and defaults stay unwritten.
fn write_prefs(doc: &mut toml_edit::DocumentMut, prefs: &ExplorerPrefs) -> Result<(), String> {
    let written = crate::config::parse_text(&doc.to_string()).explorer_prefs();
    for (key, changed, value) in [
        (
            "show_hidden",
            written.show_hidden != prefs.show_hidden,
            toml_edit::Value::from(prefs.show_hidden),
        ),
        (
            "folders_first",
            written.folders_first != prefs.folders_first,
            toml_edit::Value::from(prefs.folders_first),
        ),
        (
            "sort",
            written.sort != prefs.sort,
            toml_edit::Value::from(String::from(prefs.sort)),
        ),
        (
            "columns",
            written.columns != prefs.columns,
            toml_edit::Value::Array(prefs.columns.iter().map(|id| id.key()).collect()),
        ),
    ] {
        if changed {
            crate::config::edit::set_value(doc, &["explorer", key], value)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_browser::ColumnId;

    fn edited(text: &str, prefs: &ExplorerPrefs) -> String {
        let mut doc = text.parse().expect("toml");
        write_prefs(&mut doc, prefs).expect("write prefs");
        doc.to_string()
    }

    #[test]
    fn the_edit_keeps_comments_and_touches_only_the_explorer_table() {
        let before = "# mine\nfont_size = 15.0 # big\n\n[explorer]\n# dots\nshow_hidden = false # off\ncolumns = [\n  \"size\", # bytes\n]\n\n# theme\n[theme]\npreset = \"nord\"\n";
        let mut prefs = crate::config::parse_text(before).explorer_prefs();
        prefs.show_hidden = true;
        prefs.toggle_sort(ColumnId::Name);
        assert_eq!(
            edited(before, &prefs),
            "# mine\nfont_size = 15.0 # big\n\n[explorer]\n# dots\nshow_hidden = true # off\ncolumns = [\n  \"size\", # bytes\n]\nsort = \"name asc\"\n\n# theme\n[theme]\npreset = \"nord\"\n"
        );
    }

    #[test]
    fn every_preference_round_trips_through_the_config() {
        let mut prefs = ExplorerPrefs {
            show_hidden: true,
            folders_first: true,
            ..ExplorerPrefs::default()
        };
        prefs.toggle_sort(ColumnId::Size);
        prefs.set_column_visible(ColumnId::Kind, true);
        prefs.set_column_visible(ColumnId::Modified, false);
        let text = edited(crate::config::CONFIG_TEMPLATE, &prefs);
        assert_eq!(crate::config::parse_text(&text).explorer_prefs(), prefs);
        let back = edited(&text, &ExplorerPrefs::default());
        assert_eq!(
            crate::config::parse_text(&back).explorer_prefs(),
            ExplorerPrefs::default()
        );
        assert_eq!(
            edited(crate::config::CONFIG_TEMPLATE, &ExplorerPrefs::default()),
            crate::config::CONFIG_TEMPLATE,
            "defaults are not written"
        );
    }

    #[test]
    fn a_reload_before_the_debounced_write_keeps_the_choice_and_a_later_one_wins() {
        let mut h = crate::testing::HostHarness::new();
        let chosen = ExplorerPrefs {
            show_hidden: true,
            ..ExplorerPrefs::default()
        };
        h.app.set_explorer_prefs(chosen.clone());
        h.app.reload_config();
        assert_eq!(h.app.explorer_prefs, chosen);

        h.app.flush_explorer_prefs_persist_now();
        h.app.reload_config();
        assert_eq!(h.app.explorer_prefs, chosen);

        std::fs::write(
            h.profile_dir().join("config.toml"),
            "[explorer]\nsort = \"name asc\"\n",
        )
        .expect("write config");
        h.app.reload_config();
        assert!(!h.app.explorer_prefs.show_hidden);
        assert_eq!(h.app.explorer_prefs.sort.column, ColumnId::Name);
    }

    #[test]
    fn a_failed_write_is_shown_and_the_choice_holds() {
        let mut h = crate::testing::HostHarness::new();
        std::fs::write(h.profile_dir().join("config.toml"), "not toml [").expect("write config");
        h.app.set_explorer_prefs(ExplorerPrefs {
            show_hidden: true,
            ..ExplorerPrefs::default()
        });
        h.app.flush_explorer_prefs_persist_now();
        let notice = h.app.config_notice.as_ref().expect("a notice");
        assert!(notice.0.contains("Explorer settings were not saved"));
        assert!(h.app.explorer_prefs.show_hidden);
    }

    #[test]
    fn a_workspace_config_cannot_override_the_preferences() {
        let mut h = crate::testing::HostHarness::new();
        let root = h.workspace_root();
        let workspace = crate::config::workspace_config_path(&root);
        std::fs::create_dir_all(workspace.parent().unwrap()).expect("mkdir");
        std::fs::write(&workspace, "[explorer]\nshow_hidden = true\n").expect("write config");
        h.app.reload_config();
        assert_eq!(h.app.explorer_prefs, ExplorerPrefs::default());
    }
}
