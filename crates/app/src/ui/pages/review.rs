//! "Deduplicate" page: scan, review, apply — without re-sorting everything.

use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText};
use serde_json::{json, Value};

use super::background::{self, Background};
use super::Page;
use cleanroom_core::sorter::{Pair, PhotoSorter};
use cleanroom_core::util;
use crate::ui::common::{
    accent_button_enabled, capitalize, human_size, int, muted, open_path, page_header, soft_button_enabled, text_list,
    theme, Answer, AppRequest, ImageLoader, Shared, TaskEvent, TaskRunner,
};

const KEY_UNDO: &str = "review-undo";
const KEY_CONFIRM_ALL: &str = "review-confirm-all";
/// Maximum preview height (the width follows the column).
const PREVIEW_HEIGHT: f32 = 390.0;
const PREVIEW_SIDE: u32 = 1040;

/// Background job in progress, so we know what to do with its result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Scan,
    Resolve { index: usize },
    Undo,
    ConfirmAll,
}

/// Preview of one side of the comparison, loaded in the background.
#[derive(Default)]
struct Preview {
    path: Option<PathBuf>,
    loader: ImageLoader,
    texture: Option<egui::TextureHandle>,
    failed: bool,
}

impl Preview {
    fn clear(&mut self) {
        self.path = None;
        self.loader.reset();
        self.texture = None;
        self.failed = false;
    }

    fn request(&mut self, ctx: &egui::Context, path: PathBuf) {
        if self.path.as_ref() == Some(&path) {
            return;
        }
        self.texture = None;
        self.failed = false;
        self.loader.request(ctx, &path, PREVIEW_SIDE);
        self.path = Some(path);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some((path, image)) = self.loader.poll() {
            if self.path.as_ref() != Some(&path) {
                return;
            }
            match image {
                Some(image) => {
                    self.texture = Some(ctx.load_texture(format!("review-{}", util::path_string(&path)), image,
                                                         egui::TextureOptions::LINEAR));
                }
                None => self.failed = true,
            }
        }
    }
}

/// Deduplicate an existing library: scan, review, apply — without re-sorting everything.
pub struct ReviewPage {
    runner: TaskRunner,
    job: Job,
    ctx: Option<egui::Context>,
    library: Option<PathBuf>,
    pairs: Vec<Pair>,
    selected: Option<usize>,
    summary: String,
    status: String,
    loading: Background<Result<Vec<Pair>, String>>,
    reload_again: bool,
    select_after: Option<usize>,
    scan_sensitivity: String,
    previews: [Preview; 2],
}

impl Default for ReviewPage {
    fn default() -> Self {
        Self {
            runner: TaskRunner::default(),
            job: Job::Scan,
            ctx: None,
            library: None,
            pairs: Vec::new(),
            selected: None,
            summary: "Start a scan: Cleanroom also keeps track of photos you moved by hand.".into(),
            status: String::new(),
            loading: Background::default(),
            reload_again: false,
            select_after: None,
            scan_sensitivity: "normal".into(),
            previews: Default::default(),
        }
    }
}

/// Path of a library file (relative, with "/" separators).
fn library_file(library: &Path, relative: &str) -> PathBuf {
    if Path::new(relative).is_absolute() { PathBuf::from(relative) } else { library.join(relative) }
}

impl ReviewPage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reloads the pairs to review (off the UI thread: dimensions may require reading the files).
    pub fn reload(&mut self, shared: &mut Shared) {
        self.library = shared.library.clone();
        let (Some(library), Some(ctx)) = (self.library.clone(), self.ctx.clone()) else { return };
        if self.loading.running() {
            self.reload_again = true;
            return;
        }
        self.loading.spawn(&ctx, move || {
            PhotoSorter::open(&library).and_then(|sorter| sorter.pending_pairs()).map_err(|e| format!("{e:#}"))
        });
    }

    fn loaded(&mut self, shared: &mut Shared, pairs: Vec<Pair>) {
        self.pairs = pairs;
        let pending = self.pairs.iter().filter(|p| p.status == "pending").count();
        self.status = format!("2. {} pair(s) to review — \"=\" identical, ● near-duplicates found ({pending} in total), \
                               ○ set aside at import", self.pairs.len());
        let wanted = self.select_after.take().unwrap_or(0);
        self.selected = (!self.pairs.is_empty()).then(|| wanted.min(self.pairs.len() - 1));
        if self.selected.is_none() {
            for preview in &mut self.previews {
                preview.clear();
            }
        }
        if self.reload_again {
            self.reload_again = false;
            self.reload(shared);
        }
    }

    fn run(&mut self, ctx: &egui::Context, job: Job, name: &str,
           work: impl FnOnce(&mut PhotoSorter) -> anyhow::Result<Value> + Send + 'static) {
        let Some(library) = self.library.clone() else { return };
        self.job = job;
        let sensitivity = if job == Job::Scan { self.scan_sensitivity.clone() } else { "normal".to_string() };
        self.runner.run(ctx, name, move |task| {
            let mut sorter = background::task_sorter(&library, &task, &sensitivity)?;
            work(&mut sorter)
        });
    }

    fn resolve(&mut self, ctx: &egui::Context, action: &'static str) {
        let Some(index) = self.selected else { return };
        let Some(pair) = self.pairs.get(index) else { return };
        let id = pair.id;
        self.run(ctx, Job::Resolve { index }, "duplicate review", move |sorter| sorter.resolve_pair(id, action));
    }

    fn confirm_all(&mut self, ctx: &egui::Context) {
        let ids: Vec<i64> = self.pairs.iter().map(|p| p.id).collect();
        self.run(ctx, Job::ConfirmAll, "confirming duplicates", move |sorter| {
            // One batch for the whole confirmation: "Undo last deduplication" reverts it in one go.
            sorter.set_batch(Some(util::now()));
            let outcome = ids.iter().try_for_each(|id| sorter.resolve_pair(*id, "confirm").map(|_| ()));
            sorter.set_batch(None);
            outcome.map(|_| json!({"confirmed": ids.len()}))
        });
    }

    fn scan(&mut self, ctx: &egui::Context, shared: &Shared) {
        let mut sensitivity = background::sensitivity(shared);
        if sensitivity == "exact" {
            sensitivity = "normal".into();
        }
        self.scan_sensitivity = sensitivity;
        self.run(ctx, Job::Scan, "duplicate scan", |sorter| sorter.dedup_library(false));
    }

    fn handle_event(&mut self, shared: &mut Shared, event: TaskEvent) {
        match event {
            TaskEvent::Progress { current, total, .. } => {
                if self.job == Job::Scan {
                    self.status = format!("Scanning… {current}/{total}");
                }
            }
            TaskEvent::Done(result) => {
                match self.job {
                    Job::Scan => self.scanned(&result),
                    Job::Resolve { index } => self.select_after = Some(index),
                    Job::Undo => {
                        let restored = int(&result, "restored");
                        shared.dialogs.info("Undo", &if restored > 0 {
                            format!("{restored} pair(s) restored.")
                        } else {
                            "No deduplication to undo.".to_string()
                        });
                    }
                    Job::ConfirmAll => {}
                }
                self.after_change(shared);
            }
            TaskEvent::Error(message) => {
                let title = match self.job {
                    Job::Scan => "Scan",
                    Job::Undo => "Undo",
                    Job::Resolve { .. } | Job::ConfirmAll => "Duplicates",
                };
                shared.dialogs.error(title, &message);
                if let Job::Resolve { index } = self.job {
                    self.select_after = Some(index);
                }
                if self.job != Job::Scan {
                    self.after_change(shared);
                }
            }
            TaskEvent::Cancelled(message) => {
                self.status = message;
                self.after_change(shared);
            }
        }
    }

    fn after_change(&mut self, shared: &mut Shared) {
        self.reload(shared);
        shared.request(AppRequest::LibraryChanged { review: false });
    }

    fn scanned(&mut self, result: &Value) {
        let mut text = format!("Scan complete: {} identical copy(ies) and {} near-duplicate(s) in dedup — {} to free up \
                                by moving them to the duplicates folder.", int(result, "identical"), int(result, "similar"),
                               human_size(int(result, "bytes")));
        let mut extra = Vec::new();
        if int(result, "moved_detected") > 0 {
            extra.push(format!("{} photo(s) moved by hand recognized", int(result, "moved_detected")));
        }
        if int(result, "indexed") > 0 {
            extra.push(format!("{} photo(s) added to the catalog", int(result, "indexed")));
        }
        let missing = text_list(result, "missing").len();
        if missing > 0 {
            extra.push(format!("{missing} file(s) not found"));
        }
        if !extra.is_empty() {
            text += &format!("\n{}", extra.join(" · "));
        }
        self.summary = text;
    }

    // ------------------------------------------------------------------ display

    fn toolbar(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let ctx = ui.ctx().clone();
        let idle = !self.runner.busy() && self.library.is_some();
        ui.horizontal(|ui| {
            if accent_button_enabled(ui, idle, "1. Scan the library").clicked() {
                self.scan(&ctx, shared);
            }
            if soft_button_enabled(ui, idle, "Refresh").clicked() {
                self.reload(shared);
            }
            if soft_button_enabled(ui, idle, "Undo last deduplication").clicked() {
                shared.dialogs.confirm(KEY_UNDO, "Undo",
                                       "Move every file from the last deduplication back to where it was?");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let enabled = idle && !self.pairs.is_empty();
                if accent_button_enabled(ui, enabled, "3. Apply all (keep the left version)").clicked() {
                    shared.dialogs.confirm(KEY_CONFIRM_ALL, "Apply all", &format!(
                        "Keep the left version for all {} pairs?\nThe other versions will be moved to the \
                         duplicates folder.", self.pairs.len()));
                }
                ui.add(egui::Label::new(muted(&self.status)).truncate());
            });
        });
    }

    fn listing(&mut self, ui: &mut egui::Ui) {
        egui::Frame::new().fill(theme().panel).corner_radius(8.0).inner_margin(8.0).show(ui, |ui| {
            ui.set_width(284.0);
            ui.set_min_height(ui.available_height());
            egui::ScrollArea::vertical().id_salt("review-pairs").auto_shrink([false, false]).show(ui, |ui| {
                for (index, pair) in self.pairs.iter().enumerate() {
                    let marker = if pair.reason == "identical" { "=" } else if pair.status == "pending" { "●" } else { "○" };
                    let name = Path::new(&pair.other_path).file_name().map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| pair.other_path.clone());
                    let selected = self.selected == Some(index);
                    let label = egui::SelectableLabel::new(selected, format!("{marker} {name}"));
                    if ui.add_sized(egui::vec2(ui.available_width(), 26.0), label).clicked() {
                        self.selected = Some(index);
                    }
                }
            });
        });
    }

    fn preview_area(ui: &mut egui::Ui, preview: &Preview, path: &Path) {
        let width = ui.available_width();
        let size = egui::vec2(width, PREVIEW_HEIGHT.min(width * 0.75).max(160.0));
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        ui.painter().rect_filled(rect, 4.0, egui::Color32::from_rgb(0x0b, 0x0f, 0x14));
        if let Some(texture) = &preview.texture {
            let image_size = texture.size_vec2();
            let scale = (rect.width() / image_size.x).min(rect.height() / image_size.y).min(1.0);
            let shown = egui::Rect::from_center_size(rect.center(), image_size * scale);
            ui.painter().image(texture.id(), shown, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                               egui::Color32::WHITE);
        } else {
            let text = if preview.failed { "Preview unavailable" } else { "Loading…" };
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(13.0),
                              theme().muted);
        }
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        if response.clicked() {
            let _ = open_path(path);
        }
    }

    fn compare(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some((index, library)) = self.selected.zip(self.library.clone()) else {
            ui.label(RichText::new(if self.library.is_some() { "No duplicates to review" } else { "" }).strong().size(16.0));
            return;
        };
        let Some(pair) = self.pairs.get(index).cloned() else { return };
        let origin = if pair.status == "pending" { "found in the library" } else { "set aside automatically at import" };
        ui.label(RichText::new(format!("{} — {origin}", capitalize(&pair.label))).strong().size(16.0));
        ui.add_space(4.0);
        let score = |dims: (u32, u32), size: u64| (u64::from(dims.0) * u64::from(dims.1), size);
        let keep_best = score(pair.keep_dims, pair.keep_size) >= score(pair.other_dims, pair.other_size);
        let sides = [
            ("Kept version", &pair.keep_path, pair.keep_dims, pair.keep_size, keep_best, "confirm"),
            ("Other version", &pair.other_path, pair.other_dims, pair.other_size, !keep_best, "swap"),
        ];
        for (preview, (_, relative, ..)) in self.previews.iter_mut().zip(sides.iter()) {
            preview.request(&ctx, library_file(&library, relative));
        }
        let idle = !self.runner.busy();
        let mut action: Option<&'static str> = None;
        ui.columns(2, |columns| {
            for (column, (preview, (title, relative, dims, size, best, side_action))) in
                columns.iter_mut().zip(self.previews.iter().zip(sides.iter()))
            {
                egui::Frame::new().fill(theme().panel).corner_radius(8.0).inner_margin(12.0).show(column, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(*title).strong().color(theme().muted).size(12.5));
                    let path = library_file(&library, relative);
                    Self::preview_area(ui, preview, &path);
                    let (width, height) = *dims;
                    let mut line = format!("{width} × {height}   •   {}", human_size(*size));
                    if *best && width > 0 {
                        line += "   •   higher resolution";
                    }
                    ui.add(egui::Label::new(RichText::new(relative.as_str()).size(12.5)).wrap());
                    ui.label(RichText::new(line).size(12.5));
                    ui.add_space(6.0);
                    if accent_button_enabled(ui, idle, "Keep this one").clicked() {
                        action = Some(side_action);
                    }
                });
            }
        });
        ui.add_space(8.0);
        if soft_button_enabled(ui, idle, "Keep both (not duplicates)").clicked() {
            action = Some("both");
        }
        if let Some(action) = action {
            self.resolve(&ctx, action);
        }
    }
}

impl Page for ReviewPage {
    fn set_library(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        self.ctx = Some(ctx.clone());
        self.pairs.clear();
        self.selected = None;
        for preview in &mut self.previews {
            preview.clear();
        }
        self.reload(shared);
    }

    fn tick(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        if self.ctx.is_none() {
            self.ctx = Some(ctx.clone());
        }
        for event in self.runner.poll() {
            self.handle_event(shared, event);
        }
        if let Some(result) = self.loading.poll() {
            match result {
                Ok(pairs) => self.loaded(shared, pairs),
                Err(message) => self.status = message,
            }
        }
        for preview in &mut self.previews {
            preview.poll(ctx);
        }
        if shared.dialogs.take(KEY_UNDO) == Some(Answer::Yes) && self.library.is_some() {
            self.run(ctx, Job::Undo, "undoing deduplication", |sorter| sorter.undo_dedup(None));
        }
        if shared.dialogs.take(KEY_CONFIRM_ALL) == Some(Answer::Yes) && !self.pairs.is_empty() {
            self.confirm_all(ctx);
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        page_header(ui, "Deduplicate my library",
                    "1. Scan  →  2. Review the results  →  3. Apply. Your photos are not re-sorted and nothing is \
                     deleted: every discarded duplicate is moved to the duplicates folder.");
        self.toolbar(ui, shared);
        ui.add_space(4.0);
        egui::Frame::new().fill(theme().panel).corner_radius(6.0).inner_margin(egui::Margin::symmetric(16, 10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(&self.summary);
        });
        ui.add_space(10.0);
        let height = ui.available_height();
        ui.horizontal_top(|ui| {
            ui.set_min_height(height);
            self.listing(ui);
            ui.add_space(6.0);
            ui.vertical(|ui| {
                egui::ScrollArea::vertical().id_salt("review-compare").auto_shrink([false, false])
                    .show(ui, |ui| self.compare(ui));
            });
        });
    }

    fn busy(&self) -> bool {
        self.runner.busy()
    }

    fn cancel(&self) {
        self.runner.cancel.set();
    }
}
