use crate::app::view_trait::{KeyDisposition, View, ViewRenderContext};
use crate::broker::secret_folder::ApprovedFolder;
use crate::host::guest_text;
use crate::ui::button::{self, ButtonKind};
use crate::ui::hints::{HintBar, HintGroup};
use crate::ui::{labels, row, style};
use crate::workspace::secrets::manager::{self, Mutation, SecretEntry, SecretTarget};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

const HELD_WAITING: &str =
    "Workspace secrets are held back from this folder. Allow or deny it in Needs you (Cmd+I).";
const HELD_UNASKED: &str =
    "Workspace secrets are held back from this folder. Press r to be asked about it.";
const HELD_APPROVED: &str = "Allowed. Reopen terminals already open in this folder.";

struct PendingImport {
    target: SecretTarget,
    receiver: mpsc::Receiver<crate::host::services::FilePickOutcome>,
    ready: Arc<AtomicBool>,
}

struct FolderRow {
    approved: ApprovedFolder,
    /// Whether the folder was there when the list was read.
    present: bool,
}

/// A whole path, made safe to paint: two folders must not read the same.
fn shown_folder(folder: &Path) -> String {
    guest_text::bound_line(&folder.display().to_string(), guest_text::MAX_LINE_CHARS).0
}

pub struct SecretsView {
    entries: Vec<SecretEntry>,
    selected: usize,
    scroll_to_selected: bool,
    cwd: PathBuf,
    target: SecretTarget,
    editing: bool,
    form_open: bool,
    new_key: String,
    new_value: zeroize::Zeroizing<String>,
    focus_value: bool,
    pending_delete: bool,
    pick_requested: bool,
    copy_pending: bool,
    pending_import: Option<PendingImport>,
    picker: Arc<dyn crate::host::services::PickerService>,
    terminal_inject: Vec<String>,
    /// Folders that may use saved secrets, listed after the secrets. `selected`
    /// counts through both.
    folders: Vec<FolderRow>,
    /// The workspace whose secrets are held back from this folder.
    held: Option<SecretTarget>,
    status_msg: String,
}

impl SecretsView {
    pub fn new(cwd: PathBuf) -> Self {
        let mut app = Self {
            entries: Vec::new(),
            selected: 0,
            scroll_to_selected: false,
            target: SecretTarget::Global,
            cwd,
            editing: false,
            form_open: false,
            new_key: String::new(),
            new_value: zeroize::Zeroizing::new(String::new()),
            focus_value: false,
            pending_delete: false,
            pick_requested: false,
            copy_pending: false,
            pending_import: None,
            picker: crate::host::services::default_picker_service(),
            terminal_inject: Vec::new(),
            folders: Vec::new(),
            held: None,
            status_msg: String::new(),
        };
        app.refresh_asking();
        app.target = app.default_target();
        log::info!(
            "secrets_manager: opened cwd={} count={}",
            app.cwd.display(),
            app.entries.len()
        );
        app
    }

    fn report_error(&mut self, error: String) {
        log::warn!("secrets_manager: {error}");
        self.status_msg = error;
    }

    /// The workspace, when its secrets may be changed here, else global.
    fn default_target(&mut self) -> SecretTarget {
        match manager::workspace_target(&self.cwd) {
            Ok(Some(target)) if self.held.is_none() => return target,
            Ok(_) => {}
            Err(error) => self.report_error(error),
        }
        SecretTarget::Global
    }

    fn refresh(&mut self) {
        self.refresh_with(false);
    }

    /// The person opened or refreshed this view: a held folder is put to them
    /// again even after a Deny.
    fn refresh_asking(&mut self) {
        self.refresh_with(true);
    }

    fn refresh_with(&mut self, asked: bool) {
        // A confirmation is for the row it named.
        self.pending_delete = false;
        self.held = None;
        match manager::secret_inventory(&self.cwd, false) {
            Ok(entries) => self.entries = entries,
            Err(error) => self.report_error(error),
        }
        self.terminal_inject.clear();
        match manager::workspace_target(&self.cwd) {
            Ok(Some(target)) => match manager::folder_held(&target, asked) {
                Ok(true) => self.held = Some(target),
                Ok(false) => self.load_terminal_inject(&target),
                Err(error) => self.report_error(error),
            },
            Ok(None) => {}
            Err(error) => self.report_error(error),
        }
        self.load_folders();
        // Workspace edits stay off until the folder is approved.
        if self.held.is_some()
            && !self.form_open
            && matches!(self.target, SecretTarget::Workspace { .. })
        {
            self.target = SecretTarget::Global;
        }
        self.selected = self.selected.min(self.last_row());
    }

    fn last_row(&self) -> usize {
        (self.entries.len() + self.folders.len()).saturating_sub(1)
    }

    fn selected_folder(&self) -> Option<&ApprovedFolder> {
        let index = self.selected.checked_sub(self.entries.len())?;
        self.folders.get(index).map(|row| &row.approved)
    }

    fn load_folders(&mut self) {
        match crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir()) {
            Ok(monitor) => {
                self.folders = monitor
                    .approved_secret_folders()
                    .into_iter()
                    .map(|approved| FolderRow {
                        present: approved.folder.is_dir(),
                        approved,
                    })
                    .collect();
            }
            Err(error) => self.report_error(error.to_string()),
        }
    }

    /// Take the selected folder off the list. Files no ask: its next use does.
    fn remove_folder(&mut self, removed: ApprovedFolder) {
        let result =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .map_err(|error| error.to_string())
                .and_then(|monitor| monitor.remove_secret_folder(&removed.folder, &removed.id));
        self.load_folders();
        if let Err(error) = result {
            return self.report_error(error);
        }
        let target = SecretTarget::Workspace {
            id: removed.id,
            root: removed.folder.clone(),
        };
        if matches!(manager::workspace_target(&self.cwd), Ok(Some(here)) if here == target) {
            self.entries.retain(|entry| entry.target != target);
            self.terminal_inject.clear();
            if self.target == target {
                self.target = SecretTarget::Global;
            }
            self.held = Some(target);
        }
        self.selected = self.selected.min(self.last_row());
        self.status_msg = format!(
            "Removed {}. Terminals already open in it keep what they have.",
            shown_folder(&removed.folder)
        );
    }

    fn held_notice(&self) -> Option<&'static str> {
        let Some(SecretTarget::Workspace { id, root }) = &self.held else {
            return None;
        };
        let waiting = crate::broker::gate::PermissionMonitor::loaded(&crate::config::config_dir())
            .is_some_and(|monitor| monitor.secret_folder_waiting(root, id));
        Some(if waiting { HELD_WAITING } else { HELD_UNASKED })
    }

    fn approved_since_held(&self) -> bool {
        let Some(SecretTarget::Workspace { id, root }) = &self.held else {
            return false;
        };
        crate::broker::gate::PermissionMonitor::loaded(&crate::config::config_dir())
            .is_some_and(|monitor| monitor.secret_folders(id).contains(root))
    }

    /// Names this folder's terminals receive: those `secrets.toml` lists on
    /// the terms the sealed policy holds (stint 1288).
    fn load_terminal_inject(&mut self, target: &SecretTarget) {
        let SecretTarget::Workspace { id, root } = target else {
            return;
        };
        let router = match crate::workspace::secrets::WorkspaceSecrets::load(root) {
            Ok(Some(router)) => router,
            Ok(None) => return,
            Err(error) => return self.report_error(error),
        };
        let sealed = crate::broker::gate::PermissionMonitor::loaded(&crate::config::config_dir())
            .map(|monitor| monitor.sealed_policy())
            .unwrap_or_default();
        let folder = crate::platform::path::canonical_or_self(root);
        self.terminal_inject = router
            .terminal
            .env
            .inject
            .iter()
            .filter(|name| {
                sealed.injection(id, &folder, name).is_some_and(|terms| {
                    terms.route.as_deref() == router.route_for("terminal", name)
                })
            })
            .cloned()
            .collect();
    }

    fn begin_add(&mut self) {
        self.new_key.clear();
        self.new_value.clear();
        self.editing = false;
        self.form_open = true;
        self.focus_value = false;
        self.pending_delete = false;
        self.status_msg.clear();
    }

    fn begin_edit(&mut self) {
        if let Some(entry) = self.entries.get(self.selected) {
            self.target = entry.target.clone();
            self.new_key = entry.name.clone();
            self.new_value.clear();
            self.editing = true;
            self.form_open = true;
            self.focus_value = true;
            self.pending_delete = false;
            self.status_msg = "Enter a replacement value. The stored value stays hidden.".into();
        }
    }

    fn close_form(&mut self) {
        self.form_open = false;
        self.new_value.clear();
    }

    fn store() -> Result<&'static dyn crate::workspace::secrets::SecretStore, String> {
        let host = crate::broker::custody::host_process()?;
        Ok(crate::workspace::secrets::system_store(&host))
    }

    fn validate_name(&mut self, name: &str) -> bool {
        let valid = manager::valid_env_name(name);
        if !valid {
            self.report_error(
                "Use an environment variable name (letters, digits and underscores).".into(),
            );
        }
        valid
    }

    fn commit_add(&mut self) {
        let name = self.new_key.trim().to_string();
        if !self.validate_name(&name) {
            return;
        }
        let monitor =
            match crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
            {
                Ok(monitor) => monitor,
                Err(error) => {
                    self.report_error(error.to_string());
                    return;
                }
            };
        let result = Self::store().and_then(|store| {
            manager::mutate_secret(
                store,
                &monitor,
                &self.target,
                &name,
                Mutation::Set(&self.new_value),
            )
        });
        match result {
            Ok(()) => {
                self.close_form();
                self.refresh();
                self.selected = self
                    .entries
                    .iter()
                    .position(|entry| entry.name == name && entry.target == self.target)
                    .unwrap_or(0);
                self.status_msg = format!("Saved {name}.");
            }
            Err(error) => self.report_error(error),
        }
    }

    fn delete_selected(&mut self) {
        self.pending_delete = false;
        if let Some(folder) = self.selected_folder().cloned() {
            return self.remove_folder(folder);
        }
        let Some(entry) = self.entries.get(self.selected).cloned() else {
            return;
        };
        if !self.validate_name(&entry.name) {
            return;
        }
        let monitor =
            match crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
            {
                Ok(monitor) => monitor,
                Err(error) => {
                    self.report_error(error.to_string());
                    return;
                }
            };
        match Self::store().and_then(|store| {
            manager::mutate_secret(
                store,
                &monitor,
                &entry.target,
                &entry.name,
                Mutation::Delete,
            )
        }) {
            Ok(()) => {
                self.refresh();
                self.status_msg = format!("Deleted {}.", entry.name);
            }
            Err(error) => self.report_error(error),
        }
    }

    fn copy_selected(&mut self, context: &egui::Context) {
        self.copy_pending = false;
        let Some(entry) = self.entries.get(self.selected).cloned() else {
            return;
        };
        let store = match Self::store() {
            Ok(store) => store,
            Err(error) => {
                self.report_error(error);
                return;
            }
        };
        let result =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .map_err(|error| error.to_string())
                .and_then(|monitor| entry.target.account(&monitor, store, &entry.name))
                .and_then(|account| store.get(&account).map_err(|error| error.to_string()));
        match result {
            Ok(Some(value)) => {
                context.copy_text((*value).clone());
                self.status_msg = format!("Copied {} to clipboard.", entry.name);
                log::info!(
                    "secrets_manager: copied name={} scope={}",
                    entry.name,
                    entry.scope
                );
            }
            Ok(None) => self.status_msg = "Secret could not be read. Refresh and try again.".into(),
            Err(error) => self.report_error(error),
        }
    }

    fn import_selected(&mut self, target: &SecretTarget, path: &Path) {
        let monitor =
            match crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
            {
                Ok(monitor) => monitor,
                Err(error) => {
                    self.report_error(error.to_string());
                    return;
                }
            };
        let result =
            Self::store().and_then(|store| manager::import_env(store, &monitor, target, path));
        self.refresh();
        match result {
            Ok(count) => {
                self.status_msg =
                    format!("Imported {count} secrets. The .env file was not changed.")
            }
            Err(error) => self.report_error(error),
        }
    }

    fn start_picker(&mut self, context: &egui::Context) {
        self.pick_requested = false;
        if self.pending_import.is_some() {
            return;
        }
        let service = self.picker.clone();
        let (sender, receiver) = mpsc::channel();
        let ready = Arc::new(AtomicBool::new(false));
        let completed = ready.clone();
        let wake = context.clone();
        let result = std::thread::Builder::new()
            .name("secrets-import-picker".into())
            .spawn(move || {
                let result = service.pick(&crate::host::services::FilePickRequest {
                    filter: Vec::new(),
                    multiple: false,
                    mode: plexi_protocol::FilePickerMode::Open,
                });
                if sender.send(result).is_ok() {
                    completed.store(true, Ordering::Release);
                    wake.request_repaint();
                }
            });
        match result {
            Ok(_) => {
                self.pending_import = Some(PendingImport {
                    target: self.target.clone(),
                    receiver,
                    ready,
                });
                self.status_msg = "Choose a .env file to import into the selected scope.".into();
            }
            Err(error) => self.report_error(format!("Could not start file picker: {error}")),
        }
    }

    fn scope_picker(&mut self, ui: &mut egui::Ui, colors: &crate::ui::theme::Colors) {
        labels::description_label(ui, "Scope", colors);
        ui.add_enabled_ui(!self.editing && self.pending_import.is_none(), |ui| {
            let label = match self.target {
                SecretTarget::Global => "Global",
                SecretTarget::Workspace { .. } => "Workspace",
            };
            let cwd = self.cwd.clone();
            let held = self.held.is_some();
            crate::ui::dropdown::select_value(
                ui,
                "secret_scope",
                label,
                &mut self.target,
                || {
                    let mut options = vec![(SecretTarget::Global, "Global")];
                    if let Some(target) = (!held)
                        .then(|| manager::workspace_target(&cwd).ok().flatten())
                        .flatten()
                    {
                        options.push((target, "Workspace"));
                    }
                    options
                },
                colors,
            );
        });
        labels::description_label(ui, &self.target.label(), colors);
    }

    fn form(&mut self, ui: &mut egui::Ui, ctx: &ViewRenderContext<'_>) {
        let colors = ctx.colors;
        labels::section_header(
            ui,
            if self.editing {
                "Edit Secret"
            } else {
                "New Secret"
            },
            colors,
        );
        self.scope_picker(ui, colors);
        let key_id = ui.make_persistent_id("secrets_new_key");
        let value_id = ui.make_persistent_id("secrets_new_value");
        labels::description_label(ui, "Name", colors);
        ui.add_enabled_ui(!self.editing, |ui| {
            let response = crate::ui::text_field::TextField::singleline(
                key_id,
                "e.g. OPENAI_API_KEY",
            )
            .show(ui, &mut self.new_key, colors);
            crate::ui::focus::register_text_surface(
                ui.ctx(),
                crate::ui::focus::SurfaceKey::Pane(ctx.pane_id),
                key_id,
            );
            if response.has_focus() {
                self.focus_value = false;
            }
            if response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Tab)) {
                self.focus_value = true;
            }
        });
        labels::description_label(ui, "Value (hidden)", colors);
        let response = crate::ui::text_field::TextField::singleline(value_id, "secret value")
            .password(true)
            .show(ui, &mut self.new_value, colors);
        crate::ui::focus::register_text_surface(
            ui.ctx(),
            crate::ui::focus::SurfaceKey::Pane(ctx.pane_id),
            value_id,
        );
        if response.has_focus() {
            self.focus_value = true;
        }
        let save = response.has_focus()
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        crate::ui::focus::claim_text_surface(
            ui.ctx(),
            crate::ui::focus::SurfaceKey::Pane(ctx.pane_id),
            if self.focus_value { value_id } else { key_id },
        );
        ui.add_space(style::SPACE_SM);
        ui.horizontal(|ui| {
            if ui
                .add(
                    button::KitButton::new("Save", colors)
                        .kind(ButtonKind::Primary)
                        .min_width(64.0),
                )
                .clicked()
                || save
            {
                self.commit_add();
            }
            if ui
                .add(
                    button::KitButton::new("Cancel", colors)
                        .kind(ButtonKind::Secondary)
                        .min_width(64.0),
                )
                .clicked()
            {
                self.close_form();
            }
        });
        HintBar::new(&[
            HintGroup::new(&["Tab"], "next field"),
            HintGroup::new(&["Enter"], "save"),
            HintGroup::new(&["Esc"], "cancel"),
        ])
        .show(ui, colors);
    }

    /// A desktop click seals the change. Injected input may turn a name off,
    /// but turning one on files a request the person approves in the window.
    fn toggle_terminal_env(&mut self, name: &str, id: &str, root: &Path, synthetic: bool) {
        use crate::broker::gate::{PermissionMonitor, PolicyRequest, ResolveSurface};
        self.refresh();
        if let Some(notice) = self.held_notice() {
            return self.report_error(notice.into());
        }
        let monitor = match PermissionMonitor::for_profile(&crate::config::config_dir()) {
            Ok(monitor) => monitor,
            Err(error) => return self.report_error(error.to_string()),
        };
        let enabled = !self.terminal_inject.iter().any(|key| key == name);
        let folder = crate::platform::path::canonical_or_self(root);
        let surface = if synthetic {
            ResolveSurface::Socket
        } else {
            ResolveSurface::Desktop
        };
        let actor = crate::broker::principal::RecordOwner::Host("secrets_view".into());
        let slot = |router: &crate::workspace::secrets::WorkspaceSecrets| {
            crate::workspace::secrets::injection_terms(router, id, &folder, name)
        };
        let outcome = if enabled {
            // The line only narrows; the sealed policy is what injects.
            if let Err(error) =
                crate::workspace::secrets::write_terminal_env_inject(root, name, true)
            {
                return self.report_error(error);
            }
            let router = match crate::workspace::secrets::WorkspaceSecrets::load(root) {
                Ok(Some(router)) => router,
                Ok(None) => {
                    return self.report_error(format!("{} has no secrets.toml", root.display()))
                }
                Err(error) => return self.report_error(error),
            };
            monitor.request_injection(slot(&router), true, surface, actor)
        } else {
            let row = crate::broker::host_policy::Injection {
                workspace_id: id.to_string(),
                folder: folder.clone(),
                name: name.to_string(),
                route: None,
                fallback: false,
            };
            let outcome = monitor.request_injection(row, false, surface, actor);
            if let Err(error) =
                crate::workspace::secrets::write_terminal_env_inject(root, name, false)
            {
                return self.report_error(error);
            }
            outcome
        };
        log::info!(
            "secrets_manager: terminal env {name} on={enabled} synthetic={synthetic} outcome={outcome:?}"
        );
        self.refresh();
        match outcome {
            PolicyRequest::Applied => {
                self.status_msg = format!(
                    "{name}: export to my terminals {}. Agent panes do not receive injected env secrets.",
                    if enabled { "on" } else { "off" }
                );
            }
            PolicyRequest::NeedsYou(_) => {
                self.status_msg = "Request filed. Approve it in the Plexi window.".into();
            }
            PolicyRequest::Failed(error) => self.report_error(error),
        }
    }
}

impl View for SecretsView {
    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn type_id(&self) -> &'static str {
        "secrets_manager"
    }
    fn display_name(&self) -> String {
        "Secrets".into()
    }
    fn sync_cwd(&mut self, cwd: &Path) {
        if self.cwd != cwd {
            self.cwd = cwd.into();
            self.refresh();
            if !self.form_open && self.pending_import.is_none() {
                self.target = self.default_target();
            }
        }
    }
    fn background_tick(&mut self) {
        let Some(pending) = self.pending_import.as_ref() else {
            return;
        };
        match pending.receiver.try_recv() {
            Ok(outcome) => {
                let target = pending.target.clone();
                self.pending_import = None;
                match outcome {
                    crate::host::services::FilePickOutcome::Picked(paths) => {
                        if let Some(path) = paths.first() {
                            self.import_selected(&target, path);
                        }
                    }
                    crate::host::services::FilePickOutcome::Cancelled => {
                        self.status_msg = "Import cancelled.".into()
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending_import = None;
                self.report_error("File picker stopped before returning a file.".into());
            }
        }
    }
    fn needs_background_tick(&self) -> bool {
        self.pending_import
            .as_ref()
            .is_some_and(|pending| pending.ready.load(Ordering::Acquire))
    }
    fn submit_on_focused_text_input_enter(&self) -> bool {
        self.form_open
    }
    fn handle_key(&mut self, input: &crate::app::input_router::PlexiInput) -> KeyDisposition {
        if self.form_open {
            if input.modifiers().is_none() && input.key_pressed(egui::Key::Enter) {
                self.commit_add();
                return KeyDisposition::Consumed;
            }
            if input.key_pressed(egui::Key::Escape) {
                self.close_form();
                return KeyDisposition::Consumed;
            }
            return KeyDisposition::Passthrough;
        }
        if input.modifiers().command || input.modifiers().alt {
            return KeyDisposition::Passthrough;
        }
        let pressed = |key, character: &str| {
            input.key_pressed(key)
                || input
                    .events()
                    .iter()
                    .any(|event| matches!(event, egui::Event::Text(text) if text == character))
        };
        if pressed(egui::Key::J, "j")
            || pressed(egui::Key::K, "k")
            || input.key_pressed(egui::Key::ArrowDown)
            || input.key_pressed(egui::Key::ArrowUp)
        {
            self.scroll_to_selected = true;
        }
        if input.key_pressed(egui::Key::Escape) && self.pending_delete {
            self.pending_delete = false;
            return KeyDisposition::Consumed;
        }
        if pressed(egui::Key::J, "j") || input.key_pressed(egui::Key::ArrowDown) {
            self.selected = (self.selected + 1).min(self.last_row());
            self.pending_delete = false;
        } else if pressed(egui::Key::K, "k") || input.key_pressed(egui::Key::ArrowUp) {
            self.selected = self.selected.saturating_sub(1);
            self.pending_delete = false;
        } else if pressed(egui::Key::A, "a") || pressed(egui::Key::N, "n") {
            self.begin_add();
        } else if input.key_pressed(egui::Key::Enter) {
            self.begin_edit();
        } else if pressed(egui::Key::D, "d")
            && !(self.entries.is_empty() && self.folders.is_empty())
        {
            if self.pending_delete {
                self.delete_selected();
            } else {
                self.pending_delete = true;
            }
        } else if pressed(egui::Key::Y, "y") && self.pending_delete {
            self.delete_selected();
        } else if pressed(egui::Key::I, "i") && self.entries.is_empty() {
            self.pick_requested = true;
        } else if pressed(egui::Key::C, "c") {
            self.copy_pending = true;
        } else if pressed(egui::Key::R, "r") {
            self.refresh_asking();
            self.pending_delete = false;
        } else {
            return KeyDisposition::Passthrough;
        }
        KeyDisposition::Consumed
    }
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &ViewRenderContext<'_>) {
        let colors = ctx.colors;
        ui.painter()
            .rect_filled(ui.max_rect(), 0.0, colors.terminal_bg);
        if self.pick_requested {
            self.start_picker(ui.ctx());
        }
        if self.approved_since_held() {
            self.refresh();
            self.status_msg = HELD_APPROVED.into();
        }
        if self.copy_pending {
            self.copy_selected(ui.ctx());
        }
        egui::Frame::NONE.inner_margin(egui::Margin::same(style::SPACE_MD as i8)).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.heading("Secrets");
                // One strongest button per view: Save or Delete takes it while open.
                let add_kind = if self.form_open || self.pending_delete { ButtonKind::Secondary } else { ButtonKind::Primary };
                if ui.add(button::KitButton::new("Add", colors).kind(add_kind).min_width(64.0)).clicked() { self.begin_add(); }
                if ui.add(button::KitButton::new("Refresh", colors).kind(ButtonKind::Secondary).min_width(80.0)).clicked() { self.refresh_asking(); }
            });
            if !self.form_open {
                HintBar::new(&[HintGroup::new(&["j", "k"], "select"), HintGroup::new(&["Enter"], "edit"), HintGroup::new(&["a"], "add"), HintGroup::new(&["d"], "delete"), HintGroup::new(&["c"], "copy")]).show(ui, colors);
            }
            // Fixed status space keeps async import completion from moving rows.
            labels::description_label(ui, if self.status_msg.is_empty() { "Values stay hidden. Permissions apply per caller." } else { &self.status_msg }, colors);
            if let Some(notice) = self.held_notice() {
                labels::description_label(ui, notice, colors);
            }
            ui.separator();
            egui::ScrollArea::vertical().id_salt("secrets_body").show(ui, |ui| {
                if self.form_open { self.form(ui, ctx); return; }
                if self.pending_delete {
                    let confirm = if let Some(folder) = self.selected_folder() {
                        ui.label(format!("Remove {} from approved folders? It gets no saved secrets until you allow it again.", shown_folder(&folder.folder)));
                        "Remove"
                    } else {
                        if let Some(entry) = self.entries.get(self.selected) { ui.label(format!("Delete {} from {}?", entry.name, entry.scope)); }
                        "Delete"
                    };
                    ui.horizontal(|ui| {
                        if ui
                            .add(button::KitButton::new(confirm, colors).kind(ButtonKind::Danger).min_width(80.0))
                            .clicked()
                        {
                            self.delete_selected();
                        }
                        if ui
                            .add(button::KitButton::new("Cancel", colors).kind(ButtonKind::Secondary).min_width(80.0))
                            .clicked()
                        {
                            self.pending_delete = false;
                        }
                    });
                    HintBar::new(&[HintGroup::new(&["d", "y"], "confirm"), HintGroup::new(&["Esc"], "cancel")]).show(ui, colors);
                }
                if self.entries.is_empty() {
                    labels::section_header(ui, "No secrets stored", colors);
                    labels::description_label(ui, "Add a secret, or import literal NAME=value entries from a .env file.", colors);
                    self.scope_picker(ui, colors);
                    labels::description_label(ui, "The source file is never changed. Import replaces matching names in this scope.", colors);
                    ui.add_enabled_ui(self.pending_import.is_none(), |ui| {
                        if ui
                            .add(button::KitButton::new("Import .env…", colors).kind(ButtonKind::Secondary).min_width(128.0))
                            .clicked()
                        {
                            self.pick_requested = true;
                        }
                    });
                    HintBar::new(&[HintGroup::new(&["i"], "import .env")]).show(ui, colors);
                }
                let mut select = None;
                let mut edit = false;
                let mut toggle = None;
                for (index, entry) in self.entries.iter().enumerate() {
                    let (response, ()) = row::selectable_row(ui, index == self.selected, colors, |ui| {
                        ui.label(&entry.name);
                        labels::description_label(ui, &entry.scope, colors);
                        let last = entry.last_used.and_then(|t| chrono::DateTime::from_timestamp(t as i64, 0)).map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_else(|| "unknown".into());
                        labels::description_label(ui, &format!("Last used: {last}"), colors);
                        let grant = if entry.grant.is_empty() { "No resource-specific grants".into() } else { entry.grant.join("; ") };
                        labels::description_label(ui, &format!("Grants: {grant}"), colors);
                        if let SecretTarget::Workspace { id, root } = &entry.target {
                            let enabled = self.terminal_inject.contains(&entry.name);
                            let label = if enabled { "Export to my terminals: on" } else { "Export to my terminals: off" };
                            if ui
                                .add(button::KitButton::new(label, colors).kind(ButtonKind::Secondary).selected(enabled).min_width(180.0))
                                .clicked()
                            {
                                toggle = Some((entry.name.clone(), id.clone(), root.clone()));
                            }
                            labels::description_label(ui, "Terminals you open get this as an env var. Agent panes do not.", colors);
                        }
                    });
                    if index == self.selected && self.scroll_to_selected { response.scroll_to_me(Some(egui::Align::Center)); }
                    if response.clicked() { select = Some(index); }
                    if response.double_clicked() { select = Some(index); edit = true; }
                }
                if !self.folders.is_empty() {
                    ui.add_space(style::SPACE_MD);
                    labels::section_header(ui, "Approved folders", colors);
                    labels::description_label(ui, "These folders may use their workspace's saved secrets. Press d to remove the selected one.", colors);
                    for (index, FolderRow { approved, present }) in self.folders.iter().enumerate() {
                        let index = self.entries.len() + index;
                        let (response, ()) = row::selectable_row(ui, index == self.selected, colors, |ui| {
                            ui.label(shown_folder(&approved.folder));
                            let gone = if *present { "" } else { ". Not there now" };
                            labels::description_label(ui, &format!("Workspace id: {}{gone}", guest_text::shown(&approved.id)), colors);
                        });
                        if index == self.selected && self.scroll_to_selected { response.scroll_to_me(Some(egui::Align::Center)); }
                        if response.clicked() { select = Some(index); }
                    }
                }
                self.scroll_to_selected = false;
                if let Some(index) = select { self.selected = index; self.pending_delete = false; }
                if edit { self.begin_edit(); }
                if let Some((name, id, root)) = toggle { self.toggle_terminal_env(&name, &id, &root, ctx.synthetic_input); }
            });
        });
    }
    fn serialize_state(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({"selected": self.selected}))
    }
    fn restore_state(&mut self, state: &serde_json::Value) {
        if let Some(selected) = state.get("selected").and_then(|v| v.as_u64()) {
            self.selected = (selected as usize).min(self.last_row());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stint 1288: injected input on the toggle files a request; only a
    /// desktop approval seals the name, and injected input may turn it off.
    #[test]
    fn injected_toggle_files_a_request_and_a_desktop_approval_seals_it() {
        use crate::broker::gate::{
            NeedsYouKind, NeedsYouResolveError, PermissionMonitor, ResolveSurface,
        };
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().into());
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::workspace::secrets::init_workspace(
            root.path(),
            &crate::config::workspace_channel_dir(),
        )
        .unwrap();
        monitor.allow_secret_folder_for_test(root.path(), &cfg.id);
        let mut view = SecretsView::new(root.path().into());

        view.toggle_terminal_env("TOGGLE_1288", &cfg.id, root.path(), true);
        assert!(
            view.status_msg.contains("Request filed"),
            "{}",
            view.status_msg
        );
        assert!(view.terminal_inject.is_empty());
        let item = monitor
            .host_records()
            .open()
            .into_iter()
            .find(|row| row.kind == NeedsYouKind::PolicyChange)
            .expect("a policy request");
        assert_eq!(
            monitor.resolve_needs_you_from(&item.id, true, ResolveSurface::Socket),
            Err(NeedsYouResolveError::Refused)
        );
        monitor
            .resolve_needs_you_from(&item.id, true, ResolveSurface::Desktop)
            .unwrap();
        view.refresh();
        assert_eq!(view.terminal_inject, ["TOGGLE_1288"]);

        view.toggle_terminal_env("TOGGLE_1288", &cfg.id, root.path(), true);
        assert!(
            view.terminal_inject.is_empty(),
            "turning off applies at once"
        );
        view.toggle_terminal_env("TOGGLE_1288", &cfg.id, root.path(), false);
        assert_eq!(
            view.terminal_inject,
            ["TOGGLE_1288"],
            "a desktop click seals at once"
        );
    }

    /// Stint 1878: a held folder shows one notice, offers no workspace edit,
    /// and recovers when the ask is allowed.
    #[cfg(target_os = "macos")]
    #[test]
    fn screenshot_held_folder_notice_disables_workspace_edits() {
        use egui_kittest::kittest::Queryable;

        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().into());
        let mut h = crate::ui_tests::PlexiUiHarness::new_sized(1000.0, 700.0);
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::workspace::secrets::init_workspace(
            root.path(),
            &crate::config::workspace_channel_dir(),
        )
        .unwrap();
        let account =
            crate::workspace::secrets::workspace_account_for_test(&cfg.id, "HELD_VIEW_1878");
        crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
            .set(&account, "held-view-canary")
            .unwrap();
        let mut view = SecretsView::new(root.path().into());
        assert_eq!(view.target, SecretTarget::Global);
        assert!(view.held.is_some());
        assert!(view.entries.iter().all(|entry| entry.name != "HELD_VIEW_1878"));
        view.begin_add();
        view.target = manager::workspace_target(root.path()).unwrap().unwrap();
        view.new_key = "NEW_1878".into();
        *view.new_value = "x".into();
        view.commit_add();
        assert!(view.status_msg.contains("held back"), "{}", view.status_msg);
        view.close_form();
        view.toggle_terminal_env("HELD_VIEW_1878", &cfg.id, root.path(), false);
        assert!(view.terminal_inject.is_empty());
        view.status_msg.clear();
        // Other tests share the process-wide store.
        view.entries.clear();
        h.with_app_mut(|app| {
            app.sidebar_visible = false;
            app.open_builtin_view_pane(
                Box::new(view),
                crate::app::permissions::PluginPermissions::builtin(),
                root.path().into(),
                None,
                None,
                None,
            );
        });
        h.run_steps(4);
        assert!(h.host_has_label(HELD_WAITING));
        h.save_screenshot(&crate::ui_tests::evidence_png!()).unwrap();
        h.harness()
            .get_by_role(egui::accesskit::Role::ComboBox)
            .click();
        h.run_steps(3);
        assert!(h.harness().query_by_label("Workspace").is_none());
        crate::workspace::secrets::approve_workspace_for_test(root.path());
        h.run_steps(4);
        assert!(!h.host_has_label(HELD_WAITING));
        assert!(h.host_has_label(HELD_APPROVED), "open terminals keep their old environment");
    }

    /// Stint 1887: approved folders are listed after the secrets, and the
    /// keys that delete a secret remove one.
    #[cfg(target_os = "macos")]
    #[test]
    fn screenshot_approved_folders_are_listed_and_removed() {
        use crate::broker::gate::PermissionMonitor;

        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().into());
        let mut h = crate::ui_tests::PlexiUiHarness::new_sized(1000.0, 700.0);
        let root = tempfile::tempdir().unwrap();
        let here = crate::platform::path::canonical_or_self(root.path());
        let cfg = crate::workspace::secrets::init_workspace(
            root.path(),
            &crate::config::workspace_channel_dir(),
        )
        .unwrap();
        let monitor = PermissionMonitor::for_profile(&crate::config::config_dir()).unwrap();
        let account = crate::workspace::secrets::workspace_account_for_test(&cfg.id, "LISTED_1887");
        let store = crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST);
        store.set(&account, "listed-view-canary").unwrap();
        crate::workspace::secrets::approve_workspace_for_test(root.path());
        let other = Path::new("/nonexistent-1887/old project");
        monitor.allow_secret_folder_for_test(other, "3f0c2f0e-0000-4000-8000-000000001887");

        let mut view = SecretsView::new(root.path().into());
        // Other tests share the process-wide store.
        view.entries.retain(|entry| entry.name == "LISTED_1887");
        assert_eq!(view.entries.len(), 1);
        assert_eq!(view.folders.len(), 2);
        h.with_app_mut(|app| {
            app.sidebar_visible = false;
            app.open_builtin_view_pane(
                Box::new(view),
                crate::app::permissions::PluginPermissions::builtin(),
                root.path().into(),
                None,
                None,
                None,
            );
        });
        h.run_steps(4);
        assert!(h.host_has_label("Approved folders"));
        let press = |h: &mut crate::ui_tests::PlexiUiHarness, key: &str| {
            h.harness().input_mut().events.push(egui::Event::Text(key.into()));
            h.run_steps(3);
        };
        press(&mut h, "j");
        press(&mut h, "j");
        h.save_screenshot(&crate::ui_tests::evidence_png!()).unwrap();
        h.harness().set_size(egui::vec2(520.0, 650.0));
        h.run_steps(3);
        h.save_screenshot(&crate::ui_tests::evidence_png!("_narrow")).unwrap();
        h.harness().set_size(egui::vec2(1000.0, 700.0));
        h.run_steps(3);
        press(&mut h, "d");
        assert!(h.host_has_label("Remove"));
        assert_eq!(monitor.approved_secret_folders().len(), 2, "not before the confirmation");
        h.save_screenshot(&crate::ui_tests::evidence_png!("_confirm")).unwrap();
        press(&mut h, "d");
        let left = monitor.approved_secret_folders();
        assert_eq!(left.len(), 1);
        // Whichever was listed second is gone; now the other one.
        press(&mut h, "d");
        press(&mut h, "y");
        assert!(monitor.approved_secret_folders().is_empty());
        assert!(!h.host_has_label("Approved folders"));
        assert!(!h.host_has_label("LISTED_1887"), "this folder's names are held back again");
        assert!(h.host_has_label(HELD_UNASKED));
        assert!(
            monitor.host_records().pending().is_empty(),
            "removing files no ask"
        );
        h.save_screenshot(&crate::ui_tests::evidence_png!("_removed"))
            .unwrap();
        assert!(
            store.get(&account).unwrap().is_some(),
            "no saved value is touched"
        );
        press(&mut h, "r");
        assert_eq!(monitor.host_records().pending().len(), 1, "the next use asks");
        assert_eq!(
            monitor.secret_folder_decision(&here, &cfg.id),
            crate::broker::Decision::Ask
        );
        store.delete(&account).unwrap();
    }

    /// After a Deny the notice never points at a request that is not there:
    /// refreshing or opening the view asks again, passing work does not.
    #[test]
    fn a_denied_folder_is_asked_again_only_when_the_person_asks() {
        use crate::broker::gate::{ApprovalChoice, PermissionMonitor};
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().into());
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::workspace::secrets::init_workspace(
            root.path(),
            &crate::config::workspace_channel_dir(),
        )
        .unwrap();
        crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
            .set(
                &crate::workspace::secrets::workspace_account_for_test(&cfg.id, "DENIED_1878"),
                "denied-view-canary",
            )
            .unwrap();
        let monitor = PermissionMonitor::for_profile(profile.path()).unwrap();
        let deny = || {
            let pending = monitor.host_records().pending();
            assert_eq!(pending.len(), 1, "{pending:?}");
            monitor
                .approve_pending(&pending[0].pending_request_id, ApprovalChoice::Deny)
                .unwrap();
        };
        let mut view = SecretsView::new(root.path().into());
        assert_eq!(view.held_notice(), Some(HELD_WAITING));
        deny();
        assert_eq!(view.held_notice(), Some(HELD_UNASKED));
        view.refresh();
        assert_eq!(view.held_notice(), Some(HELD_UNASKED), "passing work does not ask");
        assert!(monitor.host_records().pending().is_empty());

        let r = crate::app::input_router::PlexiInput::synthetic(
            vec![egui::Event::Text("r".into())],
            egui::Modifiers::NONE,
        );
        view.handle_key(&r);
        assert_eq!(view.held_notice(), Some(HELD_WAITING));
        deny();
        let reopened = SecretsView::new(root.path().into());
        assert_eq!(reopened.held_notice(), Some(HELD_WAITING));
        assert_eq!(view.held_notice(), Some(HELD_WAITING), "the ask is shared");
        for notice in [HELD_WAITING, HELD_UNASKED] {
            assert!(!notice.contains("elet"), "the view suggests deleting nothing");
        }
    }

    // layout-surface: src/ui/dropdown.rs
    #[cfg(target_os = "macos")]
    #[test]
    fn screenshot_scope_popup_rows_stay_fixed_on_hover() {
        use egui_kittest::kittest::Queryable;

        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().into());
        for theme in ["plexi-dusk", "plexi-dawn"] {
            let mut h = crate::ui_tests::PlexiUiHarness::new_sized(1000.0, 700.0);
            let root = tempfile::tempdir().unwrap();
            crate::workspace::secrets::init_workspace(
                root.path(),
                &crate::config::workspace_channel_dir(),
            )
            .unwrap();
            assert!(matches!(
                manager::workspace_target(root.path()).unwrap(),
                Some(SecretTarget::Workspace { .. })
            ));
            // The in-memory system store is process-wide and sibling tests put
            // global secrets in it. The Scope selector is only drawn in the empty
            // state, so start from an empty inventory.
            let mut secrets = SecretsView::new(root.path().into());
            secrets.entries.clear();
            h.with_app_mut(|app| {
                let secrets_view = secrets;
                let cfg = crate::ui::theme::preset_colors(theme).unwrap();
                app.colors = crate::ui::theme::Colors::from_config(&cfg);
                app.theme = crate::ui::theme::terminal_theme(
                    &cfg,
                    crate::config::DEFAULT_TERMINAL_MINIMUM_CONTRAST,
                );
                crate::ui::theme::setup_style(&app.ctx, &app.colors);
                app.sidebar_visible = false;
                app.open_builtin_view_pane(
                    Box::new(secrets_view),
                    crate::app::permissions::PluginPermissions::builtin(),
                    root.path().into(),
                    None,
                    None,
                    None,
                );
            });
            h.run_steps(4);
            h.save_screenshot(&crate::ui_tests::evidence_png!(format!("_{theme}_before")))
                .unwrap();
            h.harness()
                .get_by_role(egui::accesskit::Role::ComboBox)
                .click();
            h.run_steps(3);
            let global = h.harness().get_by_label("Global").rect();
            let workspace = h
                .harness()
                .get_all_by_label("Workspace")
                .map(|node| node.rect())
                .max_by(|a, b| a.top().total_cmp(&b.top()))
                .expect("workspace option");
            assert_eq!(global.height(), style::LIST_ROW_DENSE_H);
            assert_eq!(workspace.height(), style::LIST_ROW_DENSE_H);
            h.harness()
                .input_mut()
                .events
                .push(egui::Event::PointerMoved(egui::pos2(700.0, 460.0)));
            h.run_steps(3);
            assert_eq!(h.harness().get_by_label("Global").rect(), global);
            h.save_screenshot(&crate::ui_tests::evidence_png!(format!("_{theme}_open")))
                .unwrap();
            for (name, rect) in [("global", global), ("workspace", workspace)] {
                h.harness()
                    .input_mut()
                    .events
                    .push(egui::Event::PointerMoved(rect.center()));
                h.run_steps(3);
                assert_eq!(h.harness().get_by_label("Global").rect(), global);
                let current_workspace = h
                    .harness()
                    .get_all_by_label("Workspace")
                    .map(|node| node.rect())
                    .max_by(|a, b| a.top().total_cmp(&b.top()))
                    .unwrap();
                assert_eq!(current_workspace, workspace);
                h.save_screenshot(&crate::ui_tests::evidence_png!(format!("_{theme}_{name}")))
                    .unwrap();
            }
            h.harness().get_by_label("Global").click();
            h.run_steps(3);
            h.harness()
                .get_by_role(egui::accesskit::Role::ComboBox)
                .click();
            h.run_steps(3);
            assert_eq!(
                h.harness().get_by_label("Global").rect(),
                global,
                "selected global"
            );
            let selected_workspace = h
                .harness()
                .get_all_by_label("Workspace")
                .map(|node| node.rect())
                .max_by(|a, b| a.top().total_cmp(&b.top()))
                .unwrap();
            assert_eq!(selected_workspace, workspace, "unselected workspace");
        }
    }

    #[test]
    fn secrets_plugin_mutations_use_shared_audited_handlers() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().into());
        let cwd = tempfile::tempdir().unwrap();
        let cfg = crate::workspace::secrets::init_workspace(
            cwd.path(),
            &crate::config::workspace_channel_dir(),
        )
        .unwrap();
        let mut app = SecretsView::new(cwd.path().into());
        for invalid in ["vendor.prod", "vendor-prod"] {
            app.begin_add();
            app.new_key = invalid.into();
            *app.new_value = "fixture".into();
            app.commit_add();
            assert!(app.form_open && app.status_msg.contains("environment variable name"));
        }
        // A global entry sorts first, so a lost selection would land on it.
        let decoy = crate::workspace::secrets::keychain_user_name("APP_TEST_DECOY");
        let store = crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST);
        store.set(&decoy, "fixture").unwrap();
        app.begin_add();
        app.new_key = "APP_TEST_TOKEN".into();
        *app.new_value = "canary-app-first".into();
        app.commit_add();
        assert!(!app.form_open, "{}", app.status_msg);
        assert_eq!(
            app.entries[app.selected].name, "APP_TEST_TOKEN",
            "the saved secret stays selected for edit and delete"
        );
        app.begin_edit();
        assert!(
            app.new_value.is_empty(),
            "edit must not fetch the stored value"
        );
        *app.new_value = "canary-app-second".into();
        app.commit_add();
        let account = crate::workspace::secrets::workspace_account_for_test(&cfg.id, "APP_TEST_TOKEN");
        assert_eq!(
            crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
                .get(&account)
                .unwrap()
                .unwrap()
                .as_str(),
            "canary-app-second"
        );
        app.delete_selected();
        assert!(store.get(&account).unwrap().is_none());
        assert!(store.get(&decoy).unwrap().is_some());
        store.delete(&decoy).unwrap();
        let fixture = cwd.path().join("fixture.env");
        let bytes = b"IMPORTED_APP_TOKEN=canary-app-import\n";
        std::fs::write(&fixture, bytes).unwrap();
        app.import_selected(&app.target.clone(), &fixture);
        assert_eq!(std::fs::read(&fixture).unwrap(), bytes);
        let monitor = crate::broker::gate::PermissionMonitor::for_profile(profile.path()).unwrap();
        let rows = monitor.host_records().audit();
        assert_eq!(
            rows.iter()
                .filter(|r| r.kind == "secret_mutation" && r.decision == "ok")
                .count(),
            4
        );
        let audit = std::fs::read_to_string(profile.path().join("permission-audit.jsonl")).unwrap();
        assert!(audit.contains("APP_TEST_TOKEN"));
        assert!(!audit.contains("canary-app-"));
    }

    #[test]
    fn picker_import_keeps_chosen_scope_and_does_not_change_source() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().into());
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::workspace::secrets::init_workspace(
            root.path(),
            &crate::config::workspace_channel_dir(),
        )
        .unwrap();
        let fixture = root.path().join("fixture.env");
        let bytes = b"PICKER_0858_TOKEN=picker-secret-canary\n";
        std::fs::write(&fixture, bytes).unwrap();
        let mut app = SecretsView::new(root.path().into());
        app.picker = Arc::new(crate::host::services::ScriptedPickerService::from_outcomes(
            vec![crate::host::services::FilePickOutcome::Picked(vec![
                fixture.clone(),
            ])],
        ));
        app.start_picker(&egui::Context::default());
        app.target = SecretTarget::Global;
        let deadline = std::time::Instant::now()
            + crate::testing::load_aware_timeout(std::time::Duration::from_secs(5));
        while app.pending_import.is_some() && std::time::Instant::now() < deadline {
            app.background_tick();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(app.pending_import.is_none());
        assert!(
            app.status_msg.starts_with("Imported 1"),
            "{}",
            app.status_msg
        );
        assert_eq!(std::fs::read(&fixture).unwrap(), bytes);
        let account =
            crate::workspace::secrets::workspace_account_for_test(&cfg.id, "PICKER_0858_TOKEN");
        assert_eq!(
            crate::workspace::secrets::system_store(crate::broker::custody::TEST_HOST)
                .get(&account)
                .unwrap()
                .unwrap()
                .as_str(),
            "picker-secret-canary"
        );
    }

    #[test]
    fn screenshot_secrets_scoped_inventory() {
        use crate::app::permissions::PluginPermissions;
        let mut h = crate::ui_tests::PlexiUiHarness::new_sized_ppp(1000.0, 700.0, 1.0);
        let root = tempfile::tempdir().unwrap();
        let cfg = crate::workspace::secrets::init_workspace(
            root.path(),
            &crate::config::workspace_channel_dir(),
        )
        .unwrap();
        let monitor =
            crate::broker::gate::PermissionMonitor::for_profile(&crate::config::config_dir())
                .unwrap();
        let global = SecretTarget::Global;
        let workspace = SecretTarget::Workspace {
            id: cfg.id,
            root: crate::platform::path::canonical_or_self(root.path()),
        };
        for (name, target) in [
            ("OPENAI_0858_SHOT_KEY", &global),
            ("GITHUB_TOKEN", &workspace),
        ] {
            manager::mutate_secret(
                SecretsView::store().unwrap(),
                &monitor,
                target,
                name,
                Mutation::Set("screenshot-canary-value"),
            )
            .unwrap();
        }
        let actor = crate::workspace::secrets::SecretActor::app("assistant");
        let read = || {
            crate::workspace::secrets::read_pane_secret(
                &monitor,
                SecretsView::store().unwrap(),
                &actor,
                "OPENAI_0858_SHOT_KEY",
                &crate::workspace::secrets::SecretScope::Global,
                root.path(),
            )
            .unwrap()
        };
        let crate::workspace::secrets::ReadResult::PermissionRequired { pending_id } = read()
        else {
            panic!("fixture read must ask")
        };
        monitor
            .approve_pending(&pending_id, crate::broker::gate::ApprovalChoice::Session)
            .unwrap();
        assert!(matches!(
            read(),
            crate::workspace::secrets::ReadResult::Value(_)
        ));
        h.with_app_mut(|app| {
            app.sidebar_visible = false;
            app.open_builtin_view_pane(
                Box::new(crate::file_browser::FileBrowserView::new(
                    root.path().into(),
                )),
                PluginPermissions::builtin(),
                root.path().into(),
                None,
                None,
                None,
            );
        });
        h.run_steps(3);
        h.harness().key_press_modifiers(
            egui::Modifiers {
                command: true,
                mac_cmd: true,
                shift: true,
                ..Default::default()
            },
            egui::Key::S,
        );
        h.run_steps(3);
        h.with_app_mut(|app| {
            let secrets = app.windows[app.active_window]
                .panes
                .values_mut()
                .find_map(|pane| {
                    let crate::host::pane::ViewRuntime::Builtin(builtin) =
                        &mut pane.as_view_mut()?.runtime
                    else {
                        return None;
                    };
                    builtin.as_any_mut().downcast_mut::<SecretsView>()
                })
                .expect("hotkey opens Secrets");
            assert!(secrets
                .entries
                .iter()
                .any(|entry| entry.name == "OPENAI_0858_SHOT_KEY" && entry.target == global));
            assert!(secrets
                .entries
                .iter()
                .any(|entry| entry.name == "GITHUB_TOKEN" && entry.target == workspace));
            secrets.entries.retain(|entry| {
                (entry.name == "OPENAI_0858_SHOT_KEY" && entry.target == global)
                    || (entry.name == "GITHUB_TOKEN" && entry.target == workspace)
            });
            secrets.selected = 0;
        });
        h.run_steps(2);
        h.save_screenshot(&crate::ui_tests::evidence_png!())
            .unwrap();
        h.harness().set_size(egui::vec2(520.0, 650.0));
        h.run_steps(3);
        h.save_screenshot(&crate::ui_tests::evidence_png!("_narrow"))
            .unwrap();
        {
            h.harness()
                .input_mut()
                .events
                .push(egui::Event::Text("j".into()));
            h.run_steps(2);
        }
        h.harness().key_press(egui::Key::Enter);
        h.run_steps(3);
        h.save_screenshot(&crate::ui_tests::evidence_png!("_edit"))
            .unwrap();
        for (name, target) in [
            ("OPENAI_0858_SHOT_KEY", &global),
            ("GITHUB_TOKEN", &workspace),
        ] {
            manager::mutate_secret(
                SecretsView::store().unwrap(),
                &monitor,
                target,
                name,
                Mutation::Delete,
            )
            .unwrap();
        }
    }
}
