//! Two photos side by side with their details.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use eframe::egui::{self, Color32, RichText};

use cleanroom_core::catalog::{exif_details, MediaItem};
use cleanroom_core::util;
use crate::ui::common::{self, theme, ImageLoader};

const PICTURE_BG: Color32 = Color32::from_rgb(0x0b, 0x0f, 0x14);

struct Panel {
    item: MediaItem,
    path: PathBuf,
    loader: ImageLoader,
    texture: Option<egui::TextureHandle>,
    failed: bool,
    details: Option<Vec<(String, String)>>,
    receiver: Option<Receiver<Vec<(String, String)>>>,
}

impl Panel {
    fn new(ctx: &egui::Context, library: &Path, item: MediaItem) -> Self {
        let path = util::join_posix(library, &item.path);
        let mut loader = ImageLoader::default();
        loader.request(ctx, &path, 1300);
        let (sender, receiver) = mpsc::channel();
        let (source, repaint) = (path.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = sender.send(exif_details(&source));
            repaint.request_repaint();
        });
        Self { item, path, loader, texture: None, failed: false, details: None, receiver: Some(receiver) }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some((_, image)) = self.loader.poll() {
            match image {
                Some(image) => self.texture = Some(ctx.load_texture("cleanroom-compare", image,
                                                                    egui::TextureOptions::LINEAR)),
                None => self.failed = true,
            }
        }
        if let Some(receiver) = &self.receiver {
            if let Ok(details) = receiver.try_recv() {
                self.details = Some(details);
                self.receiver = None;
            }
        }
    }

    fn lines(&self) -> Vec<String> {
        let details = self.details.as_deref().unwrap_or_default();
        let size = if self.failed {
            "preview unavailable".to_string()
        } else {
            details.iter().find(|(key, _)| key == "Dimensions").map(|(_, value)| value.clone())
                .or_else(|| self.item.width.zip(self.item.height).map(|(w, h)| format!("{w} × {h}")))
                .unwrap_or_default()
        };
        let mut lines = vec![
            util::file_name(&self.path),
            format!("{} · {size} · {}", common::long_date(self.item.date.as_deref()),
                    common::human_size(self.item.size.unwrap_or(0).max(0) as u64)),
        ];
        lines.extend(details.iter().filter(|(key, _)| key != "Dimensions").take(6)
            .map(|(key, value)| format!("{key}: {value}")));
        lines
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let t = theme();
        egui::Frame::new().fill(t.panel).inner_margin(10.0).corner_radius(6.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let lines = self.lines();
            let text_height = lines.len() as f32 * 18.0 + 12.0;
            let picture_height = (ui.available_height() - text_height).max(120.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), picture_height), egui::Sense::hover());
            ui.painter().rect_filled(rect, 4.0, PICTURE_BG);
            match &self.texture {
                Some(texture) => {
                    let size = texture.size_vec2();
                    let scale = (rect.width() / size.x).min(rect.height() / size.y).min(1.0);
                    let shown = egui::Rect::from_center_size(rect.center(), size * scale);
                    ui.painter().image(texture.id(), shown,
                                       egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), Color32::WHITE);
                }
                None if self.failed => {
                    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "Preview unavailable",
                                      egui::FontId::proportional(15.0), t.muted);
                }
                None => {
                    ui.put(egui::Rect::from_center_size(rect.center(), egui::vec2(28.0, 28.0)), egui::Spinner::new());
                }
            }
            ui.add_space(8.0);
            for line in lines {
                ui.label(RichText::new(line).size(12.5));
            }
        });
    }
}

pub(super) struct Compare {
    panels: Vec<Panel>,
    pub open: bool,
}

impl Compare {
    pub fn new(ctx: &egui::Context, library: &Path, items: Vec<MediaItem>) -> Self {
        Self { panels: items.into_iter().map(|item| Panel::new(ctx, library, item)).collect(), open: true }
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        let builder = egui::ViewportBuilder::default()
            .with_title("Compare — Cleanroom")
            .with_inner_size([1400.0, 820.0])
            .with_min_inner_size([700.0, 420.0]);
        ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("cleanroom-compare"), builder, |ctx, class| {
            for panel in &mut self.panels {
                panel.poll(ctx);
            }
            if class == egui::ViewportClass::Embedded {
                let mut open = true;
                egui::Window::new("Compare").id(egui::Id::new("cleanroom-compare-window")).open(&mut open)
                    .default_size([1100.0, 650.0]).show(ctx, |ui| self.ui(ui));
                self.open &= open;
                return;
            }
            if ctx.input(|i| i.viewport().close_requested() || i.key_pressed(egui::Key::Escape)) {
                self.open = false;
            }
            egui::CentralPanel::default().frame(egui::Frame::new().fill(theme().bg).inner_margin(6.0))
                .show(ctx, |ui| self.ui(ui));
        });
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let count = self.panels.len().max(1);
        ui.columns(count, |columns| {
            for (panel, column) in self.panels.iter_mut().zip(columns.iter_mut()) {
                panel.ui(column);
            }
        });
    }
}
