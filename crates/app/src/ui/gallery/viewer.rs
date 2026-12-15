//! Viewer: a separate window with zoom, rotation, slideshow, details, rating and favorite.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Key, Modifiers, RichText, Sense, Vec2};

use cleanroom_core::catalog::{exif_details, MediaItem};
use cleanroom_core::{media, util};
use crate::ui::common::{self, theme, ImageLoader, Shared};

const SLIDE: Duration = Duration::from_secs(4);
/// Longest side of the image loaded for display (100% zoom is computed from the original size).
const DISPLAY_SIDE: u32 = 4096;
const CANVAS_BG: Color32 = Color32::from_rgb(0x09, 0x0c, 0x10);

/// "key: value" rows of the details panel.
type Details = Vec<(String, String)>;

/// Request from the viewer to the gallery (which owns the index and the sorter).
pub(super) enum ViewerCommand {
    ToggleFavorite(String),
    Rate(String, i64),
    AddToAlbum(String, i64),
    NewAlbum(String),
    ChangeDate(String),
    Delete(String),
    SaveRotation(String),
}

pub(super) struct Viewer {
    items: Vec<MediaItem>,
    index: usize,
    library: PathBuf,
    loader: ImageLoader,
    texture: Option<egui::TextureHandle>,
    failed: bool,
    needs_load: bool,
    zoom: f32,
    fit: bool,
    quarter_turns: u8,
    pan: Vec2,
    fullscreen: bool,
    next_slide: Option<Instant>,
    details_visible: bool,
    details: Details,
    details_receiver: Option<Receiver<(String, Details)>>,
    commands: Vec<ViewerCommand>,
    pub open: bool,
    sensitive: common::SensitiveSet,
}

impl Viewer {
    pub fn new(items: Vec<MediaItem>, index: usize, library: PathBuf, sensitive: common::SensitiveSet) -> Self {
        Self {
            items,
            index,
            library,
            loader: ImageLoader::default(),
            texture: None,
            failed: false,
            needs_load: true,
            zoom: 1.0,
            fit: true,
            quarter_turns: 0,
            pan: Vec2::ZERO,
            fullscreen: false,
            next_slide: None,
            details_visible: false,
            details: Vec::new(),
            details_receiver: None,
            commands: Vec::new(),
            open: true,
            sensitive,
        }
    }

    fn item(&self) -> &MediaItem {
        &self.items[self.index]
    }

    fn path(&self) -> PathBuf {
        util::join_posix(&self.library, &self.item().path)
    }

    pub fn find(&self, path: &str) -> Option<&MediaItem> {
        self.items.iter().find(|item| item.path == path)
    }

    pub fn update(&mut self, path: &str, change: &dyn Fn(&mut MediaItem)) {
        for item in self.items.iter_mut().filter(|item| item.path == path) {
            change(item);
        }
    }

    /// The file changed on disk (rotation saved): reload it if it is the one shown.
    pub fn reload(&mut self, path: &str) {
        if self.item().path == path {
            self.needs_load = true;
        }
    }

    /// The media item was moved (new date).
    pub fn rename(&mut self, old: &str, new: &str) {
        let current = self.item().path == old;
        self.update(old, &|item| item.path = new.to_string());
        if current {
            self.needs_load = true;
        }
    }

    /// The media item was deleted; the viewer closes if none are left.
    pub fn remove(&mut self, path: &str) {
        let before = self.items.len();
        self.items.retain(|item| item.path != path);
        if self.items.len() == before {
            return;
        }
        if self.items.is_empty() {
            self.open = false;
            return;
        }
        self.index %= self.items.len();
        self.needs_load = true;
    }

    fn load(&mut self, ctx: &egui::Context) {
        self.needs_load = false;
        self.texture = None;
        self.failed = false;
        self.quarter_turns = 0;
        self.fit = true;
        self.pan = Vec2::ZERO;
        self.loader.reset();
        self.loader.request(ctx, &self.path(), DISPLAY_SIDE);
        self.details.clear();
        self.details_receiver = None;
        if self.details_visible {
            self.request_details(ctx);
        }
    }

    /// Detailed information (EXIF) is read off the UI thread.
    fn request_details(&mut self, ctx: &egui::Context) {
        let (item, path, ctx) = (self.item().clone(), self.path(), ctx.clone());
        let (sender, receiver) = mpsc::channel();
        self.details_receiver = Some(receiver);
        std::thread::spawn(move || {
            let rows = detail_rows(&item, &path);
            let _ = sender.send((item.path, rows));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some((path, image)) = self.loader.poll() {
            if path == self.path() {
                match image {
                    Some(image) => {
                        let hidden = self.sensitive.read().map(|s| s.hidden(&path)).unwrap_or(false);
                        let image = if hidden { common::obscure_color(&image) } else { image };
                        self.texture = Some(ctx.load_texture("cleanroom-viewer", image, egui::TextureOptions::LINEAR));
                    }
                    None => self.failed = true,
                }
            }
        }
        if let Some(receiver) = &self.details_receiver {
            if let Ok((path, rows)) = receiver.try_recv() {
                if path == self.item().path {
                    self.details = rows;
                }
                self.details_receiver = None;
            }
        }
    }

    fn previous(&mut self) {
        self.index = (self.index + self.items.len() - 1) % self.items.len();
        self.needs_load = true;
    }

    fn next(&mut self) {
        self.index = (self.index + 1) % self.items.len();
        self.needs_load = true;
    }

    fn change_zoom(&mut self, factor: f32) {
        if self.texture.is_none() {
            return;
        }
        self.fit = false;
        self.zoom = (self.zoom * factor).clamp(0.05, 8.0);
    }

    fn actual_size(&mut self) {
        self.fit = false;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
    }

    fn toggle_slideshow(&mut self) {
        self.next_slide = match self.next_slide {
            Some(_) => None,
            None => Some(Instant::now() + SLIDE),
        };
    }

    fn toggle_details(&mut self, ctx: &egui::Context) {
        self.details_visible = !self.details_visible;
        if self.details_visible {
            self.request_details(ctx);
        }
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    fn rate(&mut self, rating: i64) {
        let path = self.item().path.clone();
        self.items[self.index].rating = (rating > 0).then_some(rating);
        self.commands.push(ViewerCommand::Rate(path, rating));
    }

    fn title(&self) -> String {
        format!("{} — Cleanroom", util::posix_name(&self.item().path))
    }

    /// Shows the window; returns the requests addressed to the gallery.
    pub fn show(&mut self, ctx: &egui::Context, shared: &mut Shared, albums: &[(i64, String, i64)],
                show_dialogs: bool) -> Vec<ViewerCommand> {
        // A sensitive photo stays obscured until asked for.
        let current = self.path();
        if self.sensitive.read().map(|s| s.hidden(&current)).unwrap_or(false) {
            egui::Area::new(egui::Id::new("cleanroom-viewer-reveal"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -72.0))
                .show(ctx, |ui| {
                    if ui.button("Show this sensitive photo").clicked() {
                        if let Ok(mut sensitive) = self.sensitive.write() {
                            sensitive.revealed.insert(current.clone());
                        }
                        self.needs_load = true;
                    }
                });
        }
        if self.items.is_empty() {
            self.open = false;
            return Vec::new();
        }
        self.index = self.index.min(self.items.len() - 1);
        let builder = egui::ViewportBuilder::default()
            .with_title(self.title())
            .with_inner_size([1200.0, 820.0])
            .with_min_inner_size([760.0, 500.0]);
        ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("cleanroom-viewer"), builder, |ctx, class| {
            if class == egui::ViewportClass::Embedded {
                // No multiple windows (rare): the viewer opens inside the main window.
                let mut open = true;
                egui::Window::new(self.title()).id(egui::Id::new("cleanroom-viewer-window")).open(&mut open)
                    .default_size([1000.0, 700.0]).show(ctx, |ui| self.ui(ui, shared, albums));
                self.open &= open;
                return;
            }
            if ctx.input(|i| i.viewport().close_requested()) {
                self.open = false;
            }
            egui::CentralPanel::default().frame(egui::Frame::new().fill(theme().bg))
                .show(ctx, |ui| self.ui(ui, shared, albums));
            if show_dialogs {
                shared.dialogs.show(ctx);
            }
        });
        std::mem::take(&mut self.commands)
    }

    fn ui(&mut self, ui: &mut egui::Ui, shared: &mut Shared, albums: &[(i64, String, i64)]) {
        let ctx = ui.ctx().clone();
        if self.needs_load {
            self.load(&ctx);
        }
        self.poll(&ctx);
        if !shared.dialogs.is_open() {
            self.keys(ui);
            if !self.open {
                return;
            }
        }
        if let Some(at) = self.next_slide {
            let now = Instant::now();
            if now >= at {
                self.next();
                self.next_slide = Some(now + SLIDE);
            }
            ctx.request_repaint_after(self.next_slide.map_or(SLIDE, |at| at.saturating_duration_since(now)));
        }
        if self.needs_load {
            self.load(&ctx);
        }
        let t = theme();
        egui::TopBottomPanel::top("viewer-toolbar")
            .frame(egui::Frame::new().fill(t.panel).inner_margin(egui::Margin::symmetric(10, 8)))
            .show_inside(ui, |ui| self.toolbar(ui, shared, albums));
        egui::TopBottomPanel::top("viewer-info")
            .frame(egui::Frame::new().fill(t.panel).inner_margin(egui::Margin::symmetric(16, 5)))
            .show_inside(ui, |ui| {
                ui.label(RichText::new(self.info_line()).size(12.0).color(t.muted));
            });
        if self.details_visible {
            egui::SidePanel::right("viewer-details")
                .exact_width(270.0)
                .resizable(false)
                .frame(egui::Frame::new().fill(t.panel).inner_margin(egui::Margin::symmetric(14, 12)))
                .show_inside(ui, |ui| self.details_panel(ui));
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(CANVAS_BG))
            .show_inside(ui, |ui| self.canvas(ui, shared));
    }

    fn keys(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let none = Modifiers::NONE;
        let pressed = |key: Key| ui.input_mut(|i| i.consume_key(none, key));
        if pressed(Key::Escape) {
            self.open = false;
            return;
        }
        if pressed(Key::ArrowLeft) {
            self.previous();
        }
        if pressed(Key::ArrowRight) {
            self.next();
        }
        if pressed(Key::F11) {
            self.toggle_fullscreen(&ctx);
        }
        if pressed(Key::F) {
            self.commands.push(ViewerCommand::ToggleFavorite(self.item().path.clone()));
        }
        if pressed(Key::I) {
            self.toggle_details(&ctx);
        }
        if pressed(Key::Space) {
            self.toggle_slideshow();
        }
        if pressed(Key::Delete) {
            self.commands.push(ViewerCommand::Delete(self.item().path.clone()));
        }
        for (rating, key) in [Key::Num0, Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5].into_iter().enumerate() {
            if pressed(key) {
                self.rate(rating as i64);
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, shared: &mut Shared, albums: &[(i64, String, i64)]) {
        let t = theme();
        let ctx = ui.ctx().clone();
        let button = |ui: &mut egui::Ui, text: RichText| {
            ui.add(egui::Button::new(text).fill(t.panel_2).min_size(egui::vec2(34.0, 30.0)))
        };
        let plain = |text: &str| RichText::new(text);
        let path = self.item().path.clone();
        ui.horizontal_wrapped(|ui| {
            if button(ui, plain("‹")).on_hover_text("Previous (←)").clicked() {
                self.previous();
            }
            if button(ui, plain("›")).on_hover_text("Next (→)").clicked() {
                self.next();
            }
            if button(ui, plain("Fit")).clicked() {
                self.fit = true;
                self.pan = Vec2::ZERO;
            }
            if button(ui, plain("100%")).clicked() {
                self.actual_size();
            }
            if button(ui, plain("−")).clicked() {
                self.change_zoom(0.8);
            }
            if button(ui, plain("+")).clicked() {
                self.change_zoom(1.25);
            }
            if button(ui, plain("↻")).on_hover_text("Rotate view").clicked() && self.texture.is_some() {
                self.quarter_turns = (self.quarter_turns + 1) % 4;
            }
            let favorite = self.item().favorite != 0;
            let star = RichText::new(if favorite { "★" } else { "☆" }).color(if favorite { t.gold } else { t.text });
            if button(ui, star).on_hover_text("Favorite (F)").clicked() {
                self.commands.push(ViewerCommand::ToggleFavorite(path.clone()));
            }
            ui.menu_button("Album…", |ui| {
                for (album, name, _) in albums {
                    if ui.button(name).clicked() {
                        self.commands.push(ViewerCommand::AddToAlbum(path.clone(), *album));
                        ui.close_menu();
                    }
                }
                if !albums.is_empty() {
                    ui.separator();
                }
                if ui.button("New album…").clicked() {
                    self.commands.push(ViewerCommand::NewAlbum(path.clone()));
                    ui.close_menu();
                }
            });
            if button(ui, plain("Date…")).clicked() {
                self.commands.push(ViewerCommand::ChangeDate(path.clone()));
            }
            if button(ui, plain("Folder")).clicked() {
                if let Err(error) = common::reveal(&self.path()) {
                    shared.dialogs.error("Folder", &error.to_string());
                }
            }
            if button(ui, plain("Open with…")).clicked() {
                open_external(shared, &self.path());
            }
            let slide = if self.next_slide.is_some() { "⏸ Pause" } else { "▶ Slideshow" };
            if button(ui, plain(slide)).on_hover_text("Space").clicked() {
                self.toggle_slideshow();
            }
            if button(ui, plain("ℹ")).on_hover_text("Details (I)").clicked() {
                self.toggle_details(&ctx);
            }
            if button(ui, plain("Delete")).on_hover_text("Del").clicked() {
                self.commands.push(ViewerCommand::Delete(path.clone()));
            }
            if button(ui, plain("⟳ Save")).on_hover_text("Rotate the file a quarter turn, losslessly (JPEG)")
                .clicked()
            {
                self.commands.push(ViewerCommand::SaveRotation(path.clone()));
            }
        });
    }

    fn info_line(&self) -> String {
        let item = self.item();
        let mut date = common::long_date(item.date.as_deref());
        if let Some(time) = item.taken.as_deref().filter(|t| t.len() > 10).and_then(|t| t.get(11..16)) {
            date += &format!(" at {time}");
        }
        let mut parts = vec![format!("{} / {}", self.index + 1, self.items.len()), date];
        if let (Some(width), Some(height)) = (item.width.filter(|w| *w > 0), item.height) {
            parts.push(format!("{width} × {height}"));
        }
        parts.push(common::human_size(item.size.unwrap_or(0).max(0) as u64));
        if let Some(camera) = item.camera.as_deref().filter(|c| !c.is_empty()) {
            parts.push(camera.to_string());
        }
        if let (Some(lat), Some(lon)) = (item.lat, item.lon) {
            parts.push(format!("GPS {lat:.5}, {lon:.5}"));
        }
        if let Some(rating) = item.rating.filter(|r| *r > 0) {
            parts.push("★".repeat(rating.clamp(0, 5) as usize));
        }
        if let Some(caption) = item.caption.as_deref().filter(|c| !c.is_empty()) {
            parts.push(format!("\"{caption}\""));
        }
        parts.join("   •   ")
    }

    fn details_panel(&mut self, ui: &mut egui::Ui) {
        let t = theme();
        ui.label(RichText::new("Details").strong().size(15.0));
        ui.add_space(8.0);
        if self.details_receiver.is_some() && self.details.is_empty() {
            ui.spinner();
            return;
        }
        egui::ScrollArea::vertical().id_salt("viewer-details-scroll").show(ui, |ui| {
            for (key, value) in &self.details {
                ui.label(RichText::new(key.to_uppercase()).strong().size(10.0).color(t.muted));
                ui.add(egui::Label::new(RichText::new(value).size(12.5)).wrap());
                ui.add_space(4.0);
            }
        });
    }

    fn canvas(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let t = theme();
        let rect = ui.max_rect();
        let response = ui.allocate_rect(rect, Sense::click_and_drag());
        let video = self.item().is_video() || media::is_video(&self.path());
        if let Some(texture) = &self.texture {
            let natural = self.natural_size(texture.size_vec2());
            let turned = if self.quarter_turns % 2 == 1 { egui::vec2(natural.y, natural.x) } else { natural };
            if self.fit {
                let width = (rect.width() - 40.0).max(100.0);
                let height = (rect.height() - 40.0).max(100.0);
                self.zoom = (width / turned.x).min(height / turned.y).min(1.0);
                self.pan = Vec2::ZERO;
            } else if response.dragged() {
                self.pan += response.drag_delta();
            }
            let target = egui::Rect::from_center_size(rect.center() + self.pan, natural * self.zoom);
            egui::Image::from_texture(egui::load::SizedTexture::from_handle(texture))
                .rotate(f32::from(self.quarter_turns) * std::f32::consts::FRAC_PI_2, Vec2::splat(0.5))
                .paint_at(ui, target);
        } else if self.failed {
            let painter = ui.painter();
            if video {
                painter.text(rect.center() - egui::vec2(0.0, 25.0), egui::Align2::CENTER_CENTER, "▶",
                             egui::FontId::proportional(54.0), t.accent);
                painter.text(rect.center() + egui::vec2(0.0, 45.0), egui::Align2::CENTER_CENTER,
                             "Video — click \"Open with…\"", egui::FontId::proportional(16.0), t.text);
            } else {
                painter.text(rect.center(), egui::Align2::CENTER_CENTER, "Preview unavailable",
                             egui::FontId::proportional(16.0), t.text);
            }
        } else {
            ui.put(egui::Rect::from_center_size(rect.center(), egui::vec2(32.0, 32.0)), egui::Spinner::new().size(32.0));
        }
        if video {
            let place = egui::Rect::from_center_size(rect.center_bottom() - egui::vec2(0.0, 50.0), egui::vec2(260.0, 40.0));
            let button = egui::Button::new(RichText::new("▶  Play in video player").strong()).fill(t.panel_2);
            if ui.put(place, button).clicked() {
                open_external(shared, &self.path());
            }
        }
        if response.hovered() {
            let (scroll, zoom) = ui.input(|i| (i.raw_scroll_delta.y, i.zoom_delta()));
            if zoom != 1.0 {
                self.change_zoom(zoom);
            } else if scroll != 0.0 {
                // One mouse-wheel notch (≈ 50 points) zooms in by 12%.
                self.change_zoom(1.12f32.powf(scroll / 50.0));
            }
        }
    }

    /// Original size of the displayed image (the texture is downscaled to DISPLAY_SIDE when needed).
    fn natural_size(&self, texture: Vec2) -> Vec2 {
        let item = self.item();
        let original = item.width.unwrap_or(0).max(item.height.unwrap_or(0)) as f32;
        let loaded = texture.x.max(texture.y);
        if loaded > 0.0 && original > loaded {
            texture * (original / loaded)
        } else {
            texture
        }
    }
}

fn open_external(shared: &mut Shared, path: &Path) {
    if let Err(error) = common::open_path(path) {
        shared.dialogs.error("Open with…", &error.to_string());
    }
}

/// Rows of the details panel, in display order.
fn detail_rows(item: &MediaItem, path: &Path) -> Details {
    let mut rows = vec![
        ("File".to_string(), util::file_name(path)),
        ("Date".to_string(), common::long_date(item.date.as_deref())),
        ("Size".to_string(), common::human_size(item.size.unwrap_or(0).max(0) as u64)),
    ];
    if let Some(time) = item.taken.as_deref().filter(|t| t.len() > 10).and_then(|t| t.get(11..16)) {
        rows.push(("Time".into(), time.to_string()));
    }
    if !media::is_video(path) {
        rows.extend(exif_details(path));
    }
    if let (Some(lat), Some(lon)) = (item.lat, item.lon) {
        rows.push(("Location".into(), format!("{lat:.5}, {lon:.5}")));
    }
    rows.push(("Folder".into(), util::posix_parent(&item.path)));
    rows
}
