//! The folders an Explorer has visited, for Back and Forward (stint 1939).

use std::path::{Path, PathBuf};

/// The most folders Back remembers; the oldest are dropped past it.
const MAX_BACK: usize = 200;

#[derive(Default)]
pub(super) struct FolderHistory {
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
}

impl FolderHistory {
    /// The Explorer left `from` for another folder: Back returns to it, and
    /// whatever Forward held no longer follows this path.
    pub(super) fn visit(&mut self, from: PathBuf) {
        self.forward.clear();
        if self.back.last() != Some(&from) {
            self.back.push(from);
            if self.back.len() > MAX_BACK {
                self.back.remove(0);
            }
        }
    }

    /// The folder Back goes to from `current`, which Forward then returns to.
    pub(super) fn back(&mut self, current: PathBuf) -> Option<PathBuf> {
        let target = self.back.pop()?;
        self.forward.push(current);
        Some(target)
    }

    /// The folder Forward goes to from `current`, which Back then returns to.
    pub(super) fn forward(&mut self, current: PathBuf) -> Option<PathBuf> {
        let target = self.forward.pop()?;
        self.back.push(current);
        Some(target)
    }

    /// Drops from Back every folder that no longer `exists`, so Back lands on
    /// the nearest earlier one that does.
    pub(super) fn drop_gone_back(&mut self, exists: impl Fn(&Path) -> bool) {
        retain_existing(&mut self.back, exists);
    }

    /// Drops from Forward every folder that no longer `exists`.
    pub(super) fn drop_gone_forward(&mut self, exists: impl Fn(&Path) -> bool) {
        retain_existing(&mut self.forward, exists);
    }

    pub(super) fn can_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub(super) fn can_forward(&self) -> bool {
        !self.forward.is_empty()
    }
}

fn retain_existing(stack: &mut Vec<PathBuf>, exists: impl Fn(&Path) -> bool) {
    stack.retain(|folder| {
        let present = exists(folder);
        if !present {
            log::info!(
                "file_browser: history drops '{}', which no longer exists",
                folder.display()
            );
        }
        present
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visit_clears_forward_and_ignores_a_repeat_of_the_last_folder() {
        let mut history = FolderHistory::default();
        history.visit("/a".into());
        history.visit("/a".into());
        assert_eq!(history.back("/b".into()), Some("/a".into()));
        assert!(!history.can_back());
        assert!(history.can_forward());
        history.visit("/c".into());
        assert!(!history.can_forward());
    }

    #[test]
    fn back_and_forward_swap_the_current_folder_between_the_stacks() {
        let mut history = FolderHistory::default();
        history.visit("/a".into());
        history.visit("/b".into());
        assert_eq!(history.back("/c".into()), Some("/b".into()));
        assert_eq!(history.back("/b".into()), Some("/a".into()));
        assert_eq!(history.back("/a".into()), None);
        assert_eq!(history.forward("/a".into()), Some("/b".into()));
        assert_eq!(history.forward("/b".into()), Some("/c".into()));
        assert_eq!(history.forward("/c".into()), None);
    }

    #[test]
    fn dropping_gone_folders_leaves_the_nearest_existing_one_next() {
        let mut history = FolderHistory::default();
        for folder in ["/a", "/gone", "/b", "/gone/2"] {
            history.visit(folder.into());
        }
        let exists = |path: &Path| !path.starts_with("/gone");
        history.drop_gone_back(exists);
        assert_eq!(history.back("/c".into()), Some("/b".into()));
        assert_eq!(history.back("/b".into()), Some("/a".into()));
        history.drop_gone_forward(|_| false);
        assert!(!history.can_forward());
    }

    #[test]
    fn back_keeps_only_the_newest_folders() {
        let mut history = FolderHistory::default();
        for n in 0..MAX_BACK + 5 {
            history.visit(format!("/{n}").into());
        }
        assert_eq!(history.back.len(), MAX_BACK);
        assert_eq!(history.back.first(), Some(&PathBuf::from("/5")));
    }
}
