//! "Storage" page: where the space goes, and how to get it back without losing anything.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use serde_json::Value;

use super::background::{self, bar, ImporterAction};
use super::Page;
use cleanroom_core::sorter::PhotoSorter;
use crate::ui::common::{
    accent_button_enabled, card, card_title, human_size, int, muted, page_header, soft_button_enabled, theme, Answer,
    Shared, TaskEvent, TaskRunner,
};

const KEY_COMPACT: &str = "storage-compact";
const KEY_REJECTED: &str = "storage-forget-rejected";
/// Coming back to the page within this delay doesn't rerun the analysis.
const REFRESH_AFTER: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Stats,
    Compact,
    CleanCache,
}

impl Job {
    fn title(self) -> &'static str {
        match self {
            Job::Stats => "Analyzing space",
            Job::Compact => "Compacting",
            Job::CleanCache => "Cleaning the cache",
        }
    }
}

pub struct StoragePage {
    runner: TaskRunner,
    job: Job,
    ctx: Option<egui::Context>,
    library: Option<PathBuf>,
    stats: Option<Value>,
    message: String,
    status: String,
    analysed: Option<Instant>,
    pending_refresh: bool,
}

impl Default for StoragePage {
    fn default() -> Self {
        Self {
            runner: TaskRunner::default(),
            job: Job::Stats,
            ctx: None,
            library: None,
            stats: None,
            message: "Click \"Analyze space\".".into(),
            status: String::new(),
            analysed: None,
            pending_refresh: false,
        }
    }
}

impl StoragePage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Page shown: disk usage is analyzed unless it is recent.
    pub fn on_show(&mut self, shared: &mut Shared) {
        self.library = shared.library.clone();
        let recent = self.analysed.is_some_and(|at| at.elapsed() < REFRESH_AFTER);
        if !recent && self.library.is_some() && !self.runner.busy() && !background::import_busy() {
            if let Some(ctx) = self.ctx.clone() {
                self.run(&ctx, shared, Job::Stats);
            }
        }
    }

    fn run(&mut self, ctx: &egui::Context, shared: &mut Shared, job: Job) {
        let title = job.title();
        let Some(library) = self.library.clone() else {
            shared.dialogs.info(title, "Choose the library first.");
            return;
        };
        if background::import_busy() {
            shared.dialogs.info(title, "Wait for the current import to finish.");
            return;
        }
        self.job = job;
        self.status = format!("{title}…");
        self.runner.run(ctx, title, move |task| {
            let mut sorter = background::task_sorter(&library, &task, "normal")?;
            match job {
                Job::Stats => sorter.storage_stats(20),
                Job::Compact => sorter.compact_duplicates(),
                Job::CleanCache => sorter.clean_cache(),
            }
        });
    }

    fn handle_event(&mut self, ctx: &egui::Context, shared: &mut Shared, event: TaskEvent) {
        let title = self.job.title();
        match event {
            TaskEvent::Progress { current, total, .. } => self.status = format!("{title}… {current}/{total}"),
            TaskEvent::Done(result) => {
                self.status.clear();
                match self.job {
                    Job::Stats => {
                        self.stats = Some(result);
                        self.analysed = Some(Instant::now());
                    }
                    Job::Compact => {
                        shared.dialogs.info("Compacting", &format!("{} duplicate(s) compacted: {} reclaimed.",
                                                                  int(&result, "linked"),
                                                                  human_size(int(&result, "saved_bytes"))));
                        self.refresh_after_task(ctx);
                    }
                    Job::CleanCache => {
                        let details: Vec<String> = result.get("removed").and_then(Value::as_object).into_iter().flatten()
                            .map(|(name, count)| format!("{} {name}", count.as_u64().unwrap_or(0)))
                            .collect();
                        let details = if details.is_empty() { "nothing to clean".to_string() } else { details.join(", ") };
                        shared.dialogs.info("Cleaning the cache", &format!("{} freed ({details}).",
                                                                          human_size(int(&result, "freed_bytes"))));
                        self.refresh_after_task(ctx);
                    }
                }
            }
            TaskEvent::Error(message) => {
                self.status.clear();
                shared.dialogs.error(title, &message);
            }
            TaskEvent::Cancelled(message) => self.status = message,
        }
    }

    /// Reruns the analysis on the next frame (the previous task must release the thread first).
    fn refresh_after_task(&mut self, ctx: &egui::Context) {
        self.analysed = None;
        self.pending_refresh = true;
        ctx.request_repaint();
    }

    fn forget_rejected(&mut self, shared: &mut Shared) {
        let Some(library) = &self.library else { return };
        let rejected = match PhotoSorter::open(library).and_then(|sorter| sorter.rejected_list()) {
            Ok(rejected) => rejected,
            Err(error) => {
                shared.dialogs.error("Deleted photos", &format!("{error:#}"));
                return;
            }
        };
        if rejected.is_empty() {
            shared.dialogs.info("Deleted photos", "No deleted photos are being blocked.");
            return;
        }
        let names: Vec<String> = rejected.iter().take(15)
            .map(|(_, name, _)| format!("• {}", name.as_deref().unwrap_or("?"))).collect();
        let more = if rejected.len() > 15 { format!("\n… and {} more", rejected.len() - 15) } else { String::new() };
        shared.dialogs.confirm(KEY_REJECTED, "Deleted photos", &format!(
            "{} deleted photo(s) are skipped on import:\n{}{more}\n\nAllow them again?",
            rejected.len(), names.join("\n")));
    }

    // ------------------------------------------------------------------ display

    fn section(ui: &mut egui::Ui, title: &str) {
        ui.add_space(8.0);
        ui.label(RichText::new(title).strong().size(12.5).color(theme().accent));
    }

    fn report(&self, ui: &mut egui::Ui) {
        let Some(stats) = &self.stats else {
            ui.label(muted(&self.message));
            return;
        };
        let t = theme();
        let size_cell = |ui: &mut egui::Ui, bytes: u64| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(human_size(bytes)).monospace());
            });
        };
        Self::section(ui, "LIBRARY");
        egui::Grid::new("storage-folders").num_columns(3).spacing([18.0, 4.0]).show(ui, |ui| {
            for name in ["dedup", "duplicates"] {
                let info = &stats["folders"][name];
                ui.label(RichText::new(name).monospace());
                ui.label(RichText::new(format!("{} files", int(info, "count"))).monospace());
                size_cell(ui, int(info, "real_bytes"));
                ui.end_row();
            }
        });
        if int(stats, "linked_duplicates") > 0 {
            ui.label(muted(format!("(including {} duplicate(s) stored as hard links, using no extra space)",
                                   int(stats, "linked_duplicates"))).size(12.0));
        }

        let entries = |key: &str| -> Vec<(String, u64)> {
            stats.get(key).and_then(Value::as_object).into_iter().flatten()
                .map(|(name, size)| (name.clone(), size.as_u64().unwrap_or(0))).collect()
        };
        for (title, key) in [("INTERNAL CACHE", "cache"), ("BY TYPE", "kinds")] {
            Self::section(ui, title);
            egui::Grid::new(("storage", key)).num_columns(2).spacing([18.0, 4.0]).show(ui, |ui| {
                for (name, size) in entries(key) {
                    ui.label(RichText::new(name).monospace());
                    size_cell(ui, size);
                    ui.end_row();
                }
            });
        }

        Self::section(ui, "BY YEAR");
        let mut years = entries("years");
        years.sort_by(|a, b| b.0.cmp(&a.0));
        let largest = years.iter().map(|(_, size)| *size).max().unwrap_or(1).max(1);
        egui::Grid::new("storage-years").num_columns(3).spacing([18.0, 4.0]).show(ui, |ui| {
            for (year, size) in years {
                ui.label(RichText::new(year).monospace());
                size_cell(ui, size);
                bar(ui, size as f32 / largest as f32, 220.0, t.accent);
                ui.end_row();
            }
        });

        Self::section(ui, "LARGEST FILES");
        egui::Grid::new("storage-biggest").num_columns(2).spacing([18.0, 4.0]).show(ui, |ui| {
            for item in stats["biggest"].as_array().into_iter().flatten().take(12) {
                size_cell(ui, int(item, "bytes"));
                ui.add(egui::Label::new(RichText::new(item["path"].as_str().unwrap_or("")).monospace().size(12.0))
                    .truncate());
                ui.end_row();
            }
        });

        let reclaim = &stats["reclaimable"];
        Self::section(ui, "RECLAIMABLE");
        ui.label(format!("duplicates {} · extractions {} · thumbnails {}", human_size(int(reclaim, "duplicates")),
                         human_size(int(reclaim, "extractions")), human_size(int(reclaim, "thumbnails"))));

        let (free, total) = (int(&stats["disk"], "free"), int(&stats["disk"], "total"));
        Self::section(ui, "DISK");
        ui.label(format!("{} free of {}", human_size(free), human_size(total)));
        if total > 0 {
            let used = 1.0 - free as f32 / total as f32;
            let color = if used > 0.95 { t.danger } else if used > 0.85 { t.gold } else { t.success };
            bar(ui, used, ui.available_width().min(420.0), color);
        }
    }

    fn actions(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let ctx = ui.ctx().clone();
        let idle = !self.runner.busy() && self.library.is_some();
        let importing = background::import_busy();
        let items: [(&str, &str, bool); 5] = [
            ("Compact duplicates", "Replaces each identical duplicate with a hard link to the original: the files \
              stay visible and the space is reclaimed.", idle),
            ("Empty duplicates", "Moves copies in the duplicates folder whose original is in dedup to the trash.",
             !importing),
            ("Clean the cache", "Orphaned thumbnails, finished extractions, temporary files, empty folders, \
              catalog compaction.", idle),
            ("Clean the source", "Moves source files that were already imported and verified to the trash.", !importing),
            ("Deleted photos", "Photos deleted from the gallery are no longer imported. Allow them again here.",
             self.library.is_some()),
        ];
        for (index, (title, text, enabled)) in items.into_iter().enumerate() {
            let mut clicked = false;
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(title).strong().size(15.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        clicked = soft_button_enabled(ui, enabled, "Run").clicked();
                    });
                });
                ui.label(muted(text).size(12.5));
            });
            if !clicked {
                continue;
            }
            match index {
                0 => shared.dialogs.confirm(KEY_COMPACT, "Compact duplicates",
                    "Replace identical duplicates in the duplicates folder with hard links?\n\n\
                     Each file is verified (SHA-256) first; nothing in dedup is deleted or modified."),
                1 => background::request_importer(ImporterAction::ClearDuplicates),
                2 => self.run(&ctx, shared, Job::CleanCache),
                3 => background::request_importer(ImporterAction::CleanSource),
                _ => self.forget_rejected(shared),
            }
        }
    }
}

impl Page for StoragePage {
    fn set_library(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        self.ctx = Some(ctx.clone());
        self.library = shared.library.clone();
        self.stats = None;
        self.analysed = None;
        self.message = "Click \"Analyze space\".".into();
    }

    fn tick(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        if self.ctx.is_none() {
            self.ctx = Some(ctx.clone());
        }
        for event in self.runner.poll() {
            self.handle_event(ctx, shared, event);
        }
        if self.pending_refresh && !self.runner.busy() {
            self.pending_refresh = false;
            self.run(ctx, shared, Job::Stats);
        }
        if shared.dialogs.take(KEY_COMPACT) == Some(Answer::Yes) {
            self.run(ctx, shared, Job::Compact);
        }
        if shared.dialogs.take(KEY_REJECTED) == Some(Answer::Yes) {
            if let Some(library) = &self.library {
                if let Err(error) = PhotoSorter::open(library).and_then(|sorter| sorter.forget_rejected()) {
                    shared.dialogs.error("Deleted photos", &format!("{error:#}"));
                }
            }
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        self.library = shared.library.clone();
        page_header(ui, "Storage and cleanup", "Where the space goes, and how to get it back without losing anything.");
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            let idle = !self.runner.busy() && self.library.is_some();
            if accent_button_enabled(ui, idle, "Analyze space").clicked() {
                self.run(&ctx, shared, Job::Stats);
            }
            ui.label(muted(&self.status));
        });
        ui.add_space(8.0);
        let height = ui.available_height();
        ui.columns(2, |columns| {
            egui::ScrollArea::vertical().id_salt("storage-report").max_height(height).auto_shrink([false, false])
                .show(&mut columns[0], |ui| {
                    card(ui, |ui| {
                        card_title(ui, "Disk usage", None);
                        self.report(ui);
                    });
                });
            egui::ScrollArea::vertical().id_salt("storage-actions").max_height(height).auto_shrink([false, false])
                .show(&mut columns[1], |ui| self.actions(ui, shared));
        });
    }

    fn busy(&self) -> bool {
        self.runner.busy()
    }

    fn cancel(&self) {
        self.runner.cancel.set();
    }
}
