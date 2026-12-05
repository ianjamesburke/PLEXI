//! Stint 1995: a plugin `Markdown` node is inert. Guest text reaches a rich
//! renderer, so every image and link form must leave the host without a
//! loader request (the path every file read and network fetch goes through)
//! and without an open-URL command, however the text is clicked.

use std::sync::{Arc, Mutex};

use egui::load::{
    BytesLoadResult, BytesLoader, LoadError, SizeHint, TextureLoadResult, TextureLoader,
};

use super::*;
use crate::ui::theme::{preset_colors, setup_fonts, setup_style};

/// Every image and link form CommonMark and GFM accept, plus raw HTML that
/// names a URL. The labels are the text a user would click.
const PAYLOAD: &str = "\
## Images

![relative image](assets/shot.png)
![absolute image](/etc/hosts)
![file image](file:///etc/hosts)
![https image](https://example.invalid/pixel.png)
![http image](http://example.invalid/pixel.png)
![data image](data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==)
![reference image][pic]

## Links

[web link](https://example.invalid/page)
[file link](file:///etc/hosts)
[custom link](plexi://pane/close)
[relative link](notes/todo.md)
<https://autolink.invalid/x>
<someone@example.invalid>
[reference link][ref]

<a href=\"https://html.invalid/\">html anchor</a>

<img src=\"file:///etc/hosts\" alt=\"html image\">

[pic]: file:///etc/passwd
[ref]: https://ref.invalid/
";

/// The text a user can click on, one per link form above.
const LINK_TEXT: &[&str] = &[
    "web link",
    "file link",
    "custom link",
    "relative link",
    "https://autolink.invalid/x",
    "someone@example.invalid",
    "reference link",
    "html anchor",
];

/// Records every URI egui is asked to load. Added after the host's own
/// loaders, so egui asks it first for every bytes and texture request.
#[derive(Default)]
struct RecordingLoader(Mutex<Vec<String>>);

impl RecordingLoader {
    fn record(&self, uri: &str) {
        self.0.lock().unwrap().push(uri.to_owned());
    }
}

impl BytesLoader for RecordingLoader {
    fn id(&self) -> &str {
        "plexi.test.recording_bytes"
    }
    fn load(&self, _ctx: &egui::Context, uri: &str) -> BytesLoadResult {
        self.record(uri);
        Err(LoadError::NotSupported)
    }
    fn forget(&self, _uri: &str) {}
    fn forget_all(&self) {}
    fn byte_size(&self) -> usize {
        0
    }
}

impl TextureLoader for RecordingLoader {
    fn id(&self) -> &str {
        "plexi.test.recording_texture"
    }
    fn load(
        &self,
        _ctx: &egui::Context,
        uri: &str,
        _options: egui::TextureOptions,
        _size_hint: SizeHint,
    ) -> TextureLoadResult {
        self.record(uri);
        Err(LoadError::NotSupported)
    }
    fn forget(&self, _uri: &str) {}
    fn forget_all(&self) {}
    fn byte_size(&self) -> usize {
        0
    }
}

fn markdown_tree(text: &str) -> UiTree {
    crate::host::wasm_python::decode_ui_tree(
        &serde_json::json!({"root": 0, "nodes": [
            {"id": 0, "key": "root", "data": {"type": "Column", "children": [1]}},
            {"id": 1, "key": "body", "data": {"type": "markdown", "text": text}},
        ]})
        .to_string(),
    )
    .unwrap()
}

#[test]
fn markdown_images_and_links_never_load_or_open_anything() {
    let colors = Colors::from_config(&preset_colors("plexi-night").unwrap());
    let ctx = egui::Context::default();
    setup_fonts(&ctx);
    setup_style(&ctx, &colors);
    // The live host has egui_extras' file and image loaders installed (the
    // assistant's markdown installs them), so a regression would reach them.
    egui_extras::install_image_loaders(&ctx);
    let recorder = Arc::new(RecordingLoader::default());
    ctx.add_bytes_loader(recorder.clone());
    ctx.add_texture_loader(recorder.clone());

    let tree = markdown_tree(PAYLOAD);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 1200.0));
    let mut commands = Vec::new();
    let mut actions = 0;
    let mut frame = |events: Vec<egui::Event>| {
        let mut result = None;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                result = Some(render_ui_tree_with_surface(
                    ui, &tree, &colors, None, None, 0,
                ))
            },
        );
        let result = result.unwrap();
        actions +=
            result.actions.len() + result.named_actions.len() + result.targeted_actions.len();
        commands.extend(output.platform_output.commands.clone());
        output.shapes
    };
    let _ = frame(Vec::new());
    let shapes = frame(Vec::new());
    let center = |label: &str| {
        shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.job.text == label => {
                    Some(t.pos + t.galley.size() / 2.0)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("{label:?} must still be drawn as plain text"))
    };
    for alt in [
        "relative image",
        "file image",
        "https image",
        "data image",
        "reference image",
    ] {
        center(alt);
    }
    let targets: Vec<_> = LINK_TEXT
        .iter()
        .map(|label| (*label, center(label)))
        .collect();
    for (_, pos) in &targets {
        for button in [egui::PointerButton::Primary, egui::PointerButton::Middle] {
            let press = |pressed| egui::Event::PointerButton {
                pos: *pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = frame(vec![egui::Event::PointerMoved(*pos)]);
            let _ = frame(vec![press(true)]);
            let _ = frame(vec![press(false)]);
        }
    }
    let _ = frame(Vec::new());

    let opened: Vec<_> = commands
        .iter()
        .filter(|c| matches!(c, egui::OutputCommand::OpenUrl(_)))
        .collect();
    let requested = recorder.0.lock().unwrap().clone();
    assert!(
        opened.is_empty() && requested.is_empty(),
        "markdown opened URLs {opened:#?} and asked a loader for {requested:#?}"
    );
    assert_eq!(
        actions, 0,
        "clicking markdown text must not reach the plugin"
    );
}

/// `inert()` holds for the option, not one method: every viewer entry point
/// honours it, so none installs an image loader or asks one for a URI.
#[test]
fn every_inert_viewer_entry_point_installs_no_loader_and_requests_nothing() {
    use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
    let colors = Colors::from_config(&preset_colors("plexi-night").unwrap());
    let ctx = egui::Context::default();
    setup_fonts(&ctx);
    setup_style(&ctx, &colors);
    let recorder = Arc::new(RecordingLoader::default());
    ctx.add_bytes_loader(recorder.clone());
    ctx.add_texture_loader(recorder.clone());
    let loaders = |ctx: &egui::Context| {
        let loaders = ctx.loaders();
        let bytes = loaders.bytes.lock().len();
        let image = loaders.image.lock().len();
        let texture = loaders.texture.lock().len();
        (bytes, image, texture)
    };
    let before = loaders(&ctx);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 1200.0));
    let entry_points: [(&str, &dyn Fn(&mut egui::Ui, &mut CommonMarkCache)); 3] = [
        ("show", &|ui, cache| {
            CommonMarkViewer::new().inert().show(ui, cache, PAYLOAD);
        }),
        ("show_mut", &|ui, cache| {
            let mut text = PAYLOAD.to_owned();
            CommonMarkViewer::new().inert().show_mut(ui, cache, &mut text);
        }),
        ("show_scrollable", &|ui, cache| {
            CommonMarkViewer::new()
                .inert()
                .show_scrollable("inert-scrollable", ui, cache, PAYLOAD);
        }),
    ];
    for (name, show) in entry_points {
        let mut cache = CommonMarkCache::default();
        for _ in 0..2 {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| show(ui, &mut cache),
            );
        }
        assert_eq!(loaders(&ctx), before, "{name} installed a loader");
        let requested = recorder.0.lock().unwrap().clone();
        assert!(requested.is_empty(), "{name} requested {requested:?}");
    }
}
