use std::path::PathBuf;

use crate::app::view_trait::{View, ViewRenderContext};
use crate::ui::{
    button::{self, ButtonKind},
    style,
    view_chrome::ViewChrome,
};

pub struct ImageViewerView {
    path: PathBuf,
    watch: Option<crate::host::path_watch::PathWatch>,
    reload_pending: bool,
    texture: Option<egui::TextureHandle>,
    image_size: Option<[usize; 2]>,
    error: Option<String>,
    zoom: f32,
    fit_to_view: bool,
}

impl ImageViewerView {
    pub fn new(path: PathBuf) -> Self {
        log::info!(
            "ImageViewerView: launch plugin_id=image-viewer path={}",
            path.display()
        );
        Self {
            path,
            watch: None,
            reload_pending: true,
            texture: None,
            image_size: None,
            error: None,
            zoom: 1.0,
            fit_to_view: true,
        }
    }

    fn filename(&self) -> String {
        self.path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Image")
            .to_string()
    }

    fn load_texture(&mut self, ctx: &egui::Context) {
        if !std::mem::take(&mut self.reload_pending) {
            return;
        }
        match image::open(&self.path) {
            Ok(decoded) => {
                let rgba = decoded.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                self.texture = Some(ctx.load_texture(
                    format!("image-viewer:{}", self.path.display()),
                    color,
                    egui::TextureOptions::LINEAR,
                ));
                self.image_size = Some(size);
                self.error = None;
                log::info!(
                    "ImageViewerView: decoded path={} size={}x{}",
                    self.path.display(),
                    size[0],
                    size[1]
                );
            }
            Err(err) => {
                let msg = format!("Unable to load image: {err}");
                log::warn!("ImageViewerView: {} path={}", msg, self.path.display());
                self.error = Some(msg);
            }
        }
    }
}

impl View for ImageViewerView {
    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn type_id(&self) -> &'static str {
        "image-viewer"
    }

    fn display_name(&self) -> String {
        format!("Image - {}", self.filename())
    }

    fn service_external(
        &mut self,
        wake: &std::sync::Arc<dyn crate::app::ui_mailbox::UiWake>,
    ) -> bool {
        if let Some(watch) = &self.watch {
            if !watch.take_changed() {
                return false;
            }
        } else {
            let (Some(parent), Some(name)) = (self.path.parent(), self.path.file_name()) else {
                return false;
            };
            let parent = if parent.as_os_str().is_empty() {
                std::path::Path::new(".")
            } else {
                parent
            };
            if !parent.is_dir() {
                return false;
            }
            match crate::host::path_watch::PathWatch::new(
                parent,
                Some(name.to_owned()),
                std::sync::Arc::clone(wake),
                "image_viewer",
            ) {
                Ok(watch) => self.watch = Some(watch),
                Err(err) => {
                    log::warn!("ImageViewerView: cannot watch {}: {err}", self.path.display());
                    return false;
                }
            }
        }
        // Also refresh on arm to cover a write between first paint and setup.
        // Inactive tabs coalesce writes until their next texture upload.
        self.reload_pending = true;
        true
    }

    fn ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &ViewRenderContext<'_>,
    ) {
        self.load_texture(ui.ctx());
        let colors = ctx.colors;
        let subtitle = self
            .image_size
            .map(|[w, h]| format!("{w}×{h}"))
            .unwrap_or_default();
        ViewChrome::new(colors).paint_view_bar(ui, &self.filename(), &subtitle);

        ui.add_space(style::SPACE_SM);
        ui.horizontal(|ui| {
            ui.add_space(style::SPACE_MD);
            if ui.add(button::KitButton::new("Fit", colors).kind(ButtonKind::Secondary).selected(self.fit_to_view).min_width(48.0))
                .clicked()
            {
                self.fit_to_view = true;
            }
            ui.add_space(style::SPACE_XS);
            let one_to_one = !self.fit_to_view && (self.zoom - 1.0).abs() < f32::EPSILON;
            if ui.add(button::KitButton::new("100%", colors).kind(ButtonKind::Secondary).selected(one_to_one).min_width(52.0))
                .clicked()
            {
                self.fit_to_view = false;
                self.zoom = 1.0;
            }
            ui.add_space(style::SPACE_SM);
            let zoom_response = ui.add(
                egui::Slider::new(&mut self.zoom, 0.1..=8.0)
                    .logarithmic(true)
                    .text("Zoom"),
            );
            if zoom_response.changed() {
                self.fit_to_view = false;
            }
        });
        ui.add_space(style::SPACE_SM);

        ui.separator();
        if let Some(error) = &self.error {
            ui.add_space(style::SPACE_SM);
            ui.horizontal(|ui| {
                ui.add_space(style::SPACE_MD);
                ui.label(
                    egui::RichText::new(error)
                        .size(style::TEXT_CAPTION)
                        .color(colors.danger),
                );
            });
            if self.texture.is_none() {
                return;
            }
        }
        let Some(texture) = &self.texture else {
            ui.add_space(style::SPACE_SM);
            ui.horizontal(|ui| {
                ui.add_space(style::SPACE_MD);
                ui.label(
                    egui::RichText::new("Loading image...")
                        .size(style::TEXT_CAPTION)
                        .color(colors.text_dim),
                );
            });
            return;
        };
        let tex_size = texture.size_vec2();
        let available = ui.available_size().max(egui::vec2(1.0, 1.0));
        let scale = if self.fit_to_view {
            (available.x / tex_size.x)
                .min(available.y / tex_size.y)
                .min(1.0)
        } else {
            self.zoom
        };
        let display_size = tex_size * scale.max(0.1);
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let response = ui.add(egui::Image::new((texture.id(), display_size)));
                if response.hovered() {
                    let zoom_delta = ui.input(|i| i.zoom_delta());
                    if (zoom_delta - 1.0).abs() > f32::EPSILON {
                        self.fit_to_view = false;
                        self.zoom = (self.zoom * zoom_delta).clamp(0.1, 8.0);
                    }
                }
            });
    }

    fn serialize_state(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "path": self.path.display().to_string(),
            "zoom": self.zoom,
            "fit_to_view": self.fit_to_view,
        }))
    }
}

#[cfg(test)]
impl ImageViewerView {
    pub(crate) fn reload_pending(&self) -> bool {
        self.reload_pending
    }

    pub(crate) fn set_manual_zoom(&mut self, zoom: f32) {
        self.zoom = zoom;
        self.fit_to_view = false;
    }

    pub(crate) fn loaded_image(&self) -> (Option<[usize; 2]>, Option<egui::TextureId>, bool) {
        (
            self.image_size,
            self.texture.as_ref().map(|t| t.id()),
            self.error.is_some(),
        )
    }
}
