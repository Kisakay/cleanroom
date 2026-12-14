//! "Tools" page: integrity check, folder layout, backup, devices, organization, history and export.

use std::path::{Path, PathBuf};

use anyhow::Result;
use eframe::egui::{self, RichText};
use serde_json::Value;

use super::background::{self, Background};
use super::Page;
use cleanroom_core::catalog::{merge_library, Catalog};
use cleanroom_core::sorter::{DateSuggestion, PhotoSorter, SorterOptions, LAYOUTS};
use cleanroom_core::util;
use cleanroom_core::video;
use crate::ui::tray;
use crate::ui::common::{
    accent_button, accent_button_enabled, card, card_title, long_date, human_size, int, log_dir, muted, open_path,
    page_header, pick_folder, save_file, soft_button, soft_button_enabled, text_list, theme, Answer, AppRequest,
    ProgressLog, Shared, TaskContext, TaskEvent, TaskRunner,
};

const KEY_LAYOUT: &str = "tools-reorganize";
const KEY_MERGE: &str = "tools-merge";
const KEY_PASSWORDS: &str = "tools-forget-passwords";
const KEY_DEVICE_CLEAR: &str = "tools-device-clear";
const THEMES: [&str; 2] = ["dark", "light"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Verify,
    Reorganize,
    Backup,
    Dates,
    Merge,
}

impl Job {
    fn title(self) -> &'static str {
        match self {
            Job::Verify => "Integrity check",
            Job::Reorganize => "Folder layout",
            Job::Backup => "Backup",
            Job::Dates => "Dating",
            Job::Merge => "Merge",
        }
    }
}

/// Log lines produced off the UI thread (statistics, history, export...).
type Lines = Result<Vec<String>, String>;

pub struct ToolsPage {
    runner: TaskRunner,
    log: ProgressLog,
    job: Job,
    library: Option<PathBuf>,
    config_loaded: bool,
    layout: String,
    backup_target: String,
    backup_duplicates: bool,
    last_backup: String,
    devices: bool,
    device_clear: bool,
    autostart: bool,
    auto_backup: bool,
    auto_verify: bool,
    disk_alert: bool,
    theme: String,
    ffmpeg: Option<bool>,
    pending_layout: Option<String>,
    pending_merge: Option<PathBuf>,
    suggestions: Background<Result<Vec<DateSuggestion>, String>>,
    date_dialog: Option<Vec<(bool, DateSuggestion)>>,
    quick: Background<Lines>,
    quick_title: &'static str,
}

impl Default for ToolsPage {
    fn default() -> Self {
        Self {
            runner: TaskRunner::default(),
            log: ProgressLog::default(),
            job: Job::Verify,
            library: None,
            config_loaded: false,
            layout: "month".into(),
            backup_target: String::new(),
            backup_duplicates: false,
            last_backup: String::new(),
            devices: true,
            device_clear: false,
            autostart: false,
            auto_backup: false,
            auto_verify: false,
            disk_alert: true,
            theme: "dark".into(),
            ffmpeg: None,
            pending_layout: None,
            pending_merge: None,
            suggestions: Background::default(),
            date_dialog: None,
            quick: Background::default(),
            quick_title: "",
        }
    }
}

/// Display name of a stored theme key.
fn theme_label(key: &str) -> &'static str {
    crate::ui::common::THEMES.iter().find(|(k, _)| *k == key).map_or("", |(_, label)| *label)
}

fn layout_label(key: &str) -> &'static str {
    LAYOUTS.iter().find(|(k, _)| *k == key).map_or(LAYOUTS[0].1, |(_, label)| *label)
}

/// Items of a JSON list, as text.
fn items(value: &Value, key: &str) -> Vec<String> {
    value.get(key).and_then(Value::as_array).into_iter().flatten()
        .map(|item| item.as_str().map_or_else(|| item.to_string(), str::to_string))
        .collect()
}

impl ToolsPage {
    pub fn new() -> Self {
        Self::default()
    }

    /// A backup folder is set (daily automatic backup).
    pub fn has_backup_target(&self, shared: &Shared) -> bool {
        if self.config_loaded {
            !self.backup_target.trim().is_empty()
        } else {
            !shared.config.get("backup_target").trim().is_empty()
        }
    }

    /// Backs up to the configured folder; quiet: no message if none is set (automatic backup).
    pub fn backup(&mut self, ctx: &egui::Context, shared: &mut Shared, quiet: bool) {
        self.load_config(shared);
        let target = self.backup_target.trim().to_string();
        if target.is_empty() {
            if !quiet {
                shared.dialogs.info("Backup", "Choose a backup folder first.");
            }
            return;
        }
        shared.config.set("backup_target", &target);
        let duplicates = self.backup_duplicates;
        self.run(ctx, shared, Job::Backup, move |task, library| {
            background::task_sorter(&library, &task, "normal")?.backup(Path::new(&target), duplicates)
        });
    }

    /// Integrity check (also run every week by the main window).
    pub fn verify(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        self.library = shared.library.clone();
        self.run(ctx, shared, Job::Verify, |task, library| {
            background::task_sorter(&library, &task, "normal")?.verify(true)
        });
    }

    /// Today's automatic check: rereads one thirtieth of the library (each file once a month).
    pub fn verify_rolling(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        self.library = shared.library.clone();
        self.run(ctx, shared, Job::Verify, |task, library| {
            background::task_sorter(&library, &task, "normal")?.verify_rolling(30)
        });
    }

    fn load_config(&mut self, shared: &Shared) {
        if self.config_loaded {
            return;
        }
        self.config_loaded = true;
        let config = &shared.config;
        if self.backup_target.is_empty() {
            self.backup_target = config.get("backup_target");
        }
        self.backup_duplicates = config.flag("backup_duplicates", false);
        self.devices = config.flag("devices", true);
        self.device_clear = config.flag("device_clear", false);
        self.autostart = tray::autostart_supported() && tray::autostart_enabled();
        self.auto_backup = config.flag("auto_backup", false);
        self.auto_verify = config.flag("auto_verify", false);
        self.disk_alert = config.flag("disk_alert", true);
        let theme = config.get("theme");
        self.theme = if THEMES.contains(&theme.as_str()) { theme } else { "dark".into() };
    }

    /// Rereads the library's folder layout and last backup.
    fn read_library(&mut self) {
        let Some(library) = &self.library else { return };
        let sorter = match PhotoSorter::open(library) {
            Ok(sorter) => sorter,
            Err(error) => {
                self.log.append(format!("Unreadable library settings: {error:#}"));
                return;
            }
        };
        self.layout = sorter.layout();
        let last = sorter.setting("last_backup").and_then(|text| serde_json::from_str::<Value>(&text).ok());
        self.last_backup.clear();
        if let Some(data) = last {
            let date = data["date"].as_str().unwrap_or("");
            let target = data["target"].as_str().unwrap_or("");
            self.last_backup = format!("Last backup: {} at {} to {target}", long_date(date.get(..10)),
                                       date.get(11..16).unwrap_or(""));
            if self.backup_target.trim().is_empty() {
                self.backup_target = target.to_string();
            }
        }
    }

    /// Runs a library task in a thread (one at a time, never during an import).
    fn run(&mut self, ctx: &egui::Context, shared: &mut Shared, job: Job,
           work: impl FnOnce(TaskContext, PathBuf) -> Result<Value> + Send + 'static) {
        let title = job.title();
        let Some(library) = shared.library.clone() else {
            shared.dialogs.info(title, "Choose a library first.");
            return;
        };
        if background::import_busy() {
            shared.dialogs.info(title, "An import is running: try again once it has finished.");
            return;
        }
        if self.runner.busy() {
            return;
        }
        self.library = Some(library.clone());
        self.job = job;
        self.log.reset();
        self.log.append(if job == Job::Merge { "— Library merge —".to_string() } else { format!("— {title} —") });
        self.runner.run(ctx, title, move |task| work(task, library));
    }

    fn handle_event(&mut self, shared: &mut Shared, event: TaskEvent) {
        let title = self.job.title();
        match event {
            TaskEvent::Progress { phase, current, total, message } => {
                self.log.progress(&phase, current, total, &message);
            }
            TaskEvent::Done(result) => {
                if self.job == Job::Merge {
                    self.log.finish("Merge complete", theme().success);
                    self.log.append(format!(
                        "{} new item(s), {} already present, {} favorite(s) and {} album photo(s) carried over.",
                        int(&result, "unique"), int(&result, "duplicates"), int(&result, "favourites"),
                        int(&result, "album_items")));
                } else {
                    self.log.finish(format!("{title}: done"), theme().success);
                    self.report(shared, &result);
                    self.log.errors_from(&result);
                }
                shared.request(AppRequest::LibraryChanged { review: true });
            }
            TaskEvent::Error(message) => {
                if self.job != Job::Merge {
                    self.log.set_status(message.clone(), theme().danger);
                    self.log.append(message.clone());
                }
                shared.dialogs.error(title, &message);
            }
            TaskEvent::Cancelled(message) => self.log.set_status(message, theme().danger),
        }
    }

    fn report(&mut self, shared: &mut Shared, result: &Value) {
        match self.job {
            Job::Verify => {
                self.log.append(format!("Files checked: {}", int(result, "checked")));
                if result.get("hashed").is_some() {
                    self.log.append(format!("Fully reread today: {} (others: presence checked)",
                                            int(result, "hashed")));
                }
                for (key, label) in [("corrupted", "Damaged"), ("missing", "Missing"),
                                     ("duplicates_in_dedup", "Duplicate copy in dedup")] {
                    for path in items(result, key) {
                        self.log.append(format!("✗ {label}: {path}"));
                    }
                }
                if int(result, "indexed") > 0 {
                    self.log.append(format!("Files added to the catalog: {}", int(result, "indexed")));
                }
                let corrupted = text_list(result, "corrupted").len();
                if corrupted == 0 && text_list(result, "missing").is_empty() {
                    self.log.append("✓ No damaged or missing files.");
                } else if corrupted > 0 {
                    shared.dialogs.info("Integrity check", &format!(
                        "{corrupted} damaged file(s). Restore them from a backup (see the log)."));
                }
            }
            Job::Reorganize => self.log.append(format!("Files moved: {}", int(result, "moved"))),
            Job::Backup => {
                self.log.append(format!("Files copied: {} ({})", int(result, "copied"),
                                        human_size(int(result, "bytes"))));
                self.log.append(format!("Already up to date: {}", int(result, "skipped")));
                if int(result, "extra") > 0 {
                    self.log.append(format!("{} file(s) only present in the backup (kept).",
                                            int(result, "extra")));
                }
                self.read_library();
            }
            Job::Dates => self.log.append(format!("Photos dated and filed: {}", int(result, "dated"))),
            Job::Merge => {}
        }
    }

    // ------------------------------------------------------------------ actions

    fn reorganize(&mut self, shared: &mut Shared) {
        let layout = self.layout.clone();
        shared.dialogs.confirm(KEY_LAYOUT, "Folder layout", &format!(
            "Reorganize the whole library using:\n{}?\n\nFiles are moved within dedup and \
             duplicates; favorites and albums are kept.", layout_label(&layout)));
        self.pending_layout = Some(layout);
    }

    fn merge(&mut self, shared: &mut Shared) {
        let Some(selected) = pick_folder("Choose the library to merge (folder containing dedup)", None) else {
            return;
        };
        shared.dialogs.confirm(KEY_MERGE, "Merge", &format!(
            "Import the dedup folder of\n{}\nwith its favorites, albums, ratings and tags? Its duplicates folder is \
             ignored; nothing in it is changed.", selected.display()));
        self.pending_merge = Some(selected);
    }

    fn date_undated(&mut self, ctx: &egui::Context, shared: &Shared) {
        let Some(library) = shared.library.clone() else { return };
        self.suggestions.spawn(ctx, move || {
            PhotoSorter::open(&library).and_then(|sorter| sorter.suggest_dates()).map_err(|e| format!("{e:#}"))
        });
    }

    /// Short computation whose result is appended to the log.
    fn quick(&mut self, ctx: &egui::Context, shared: &Shared, title: &'static str,
             work: impl FnOnce(&Path) -> Result<Vec<String>> + Send + 'static) {
        let Some(library) = shared.library.clone() else { return };
        if self.quick.running() {
            return;
        }
        self.quick_title = title;
        self.quick.spawn(ctx, move || work(&library).map_err(|e| format!("{e:#}")));
    }

    fn statistics(&mut self, ctx: &egui::Context, shared: &Shared) {
        self.quick(ctx, shared, "Statistics", |library| {
            let stats = Catalog::open(library)?.statistics()?;
            let join = |values: &[(String, i64)], limit: usize| {
                values.iter().take(limit).map(|(name, count)| format!("{name} ({count})")).collect::<Vec<_>>().join(", ")
            };
            let months: std::collections::HashMap<i64, i64> = stats.by_month.iter().copied().collect();
            Ok(vec![
                "— Statistics —".to_string(),
                format!("{} media files: {} photos, {} videos, {} · {} favorite(s), {} rated", stats.total, stats.photos,
                        stats.videos, human_size(stats.bytes.max(0) as u64), stats.favorites, stats.rated),
                format!("By year: {}", join(&stats.by_year, 12)),
                format!("By camera: {}", join(&stats.by_camera, 8)),
                format!("By month: {}", (1..=12).map(|m| format!("{m:02}:{}", months.get(&m).copied().unwrap_or(0)))
                    .collect::<Vec<_>>().join(" ")),
                format!("Busiest days: {}", stats.busiest_days.iter().take(5)
                    .map(|(day, count)| format!("{} ({count})", long_date(Some(day)))).collect::<Vec<_>>().join(", ")),
            ])
        });
    }

    fn show_history(&mut self, ctx: &egui::Context, shared: &Shared) {
        self.quick(ctx, shared, "Import history", |library| {
            let runs = PhotoSorter::open(library)?.import_history(30)?;
            let mut lines = vec!["— Import history —".to_string()];
            if runs.is_empty() {
                lines.push("No imports recorded yet.".into());
            }
            for run in runs {
                let started: String = run.started.unwrap_or_default().chars().take(16).collect();
                let errors = if run.errors > 0 { format!(", {} warning(s)", run.errors) } else { String::new() };
                lines.push(format!("{}  {} new, {} duplicate(s), {}{errors}  ←  {}", started.replace('T', " "),
                                   run.unique, run.duplicates, human_size(run.bytes.max(0) as u64),
                                   run.source.unwrap_or_default()));
            }
            Ok(lines)
        });
    }

    fn export_csv(&mut self, ctx: &egui::Context, shared: &Shared) {
        if shared.library.is_none() {
            return;
        }
        let Some(mut target) = save_file("Export catalog", "cleanroom-catalog.csv", &[("CSV", &["csv"])]) else {
            return;
        };
        if target.extension().is_none() {
            target.set_extension("csv");
        }
        self.quick(ctx, shared, "Export catalog", move |library| {
            let count = Catalog::open(library)?.export_csv(&target)?;
            Ok(vec![format!("Catalog exported: {count} media file(s) → {}", target.display())])
        });
    }

    fn retry_archives(&mut self, ctx: &egui::Context, shared: &Shared) {
        self.quick(ctx, shared, "Password-protected ZIP archives", |library| {
            let count = PhotoSorter::open(library)?.retry_protected_archives()?;
            Ok(vec![format!("{count} protected archive(s): the password will be asked again on the next manual \
                             import.")])
        });
    }

    fn forget_passwords(&mut self, ctx: &egui::Context, shared: &Shared) {
        // The session's list is cleared too.
        let passwords = shared.zip_passwords.clone();
        self.quick(ctx, shared, "Passwords", move |library| {
            let sorter = PhotoSorter::with_options(library, SorterOptions { zip_passwords: passwords,
                                                                            ..SorterOptions::default() })?;
            let count = sorter.forget_passwords()?;
            Ok(vec![format!("{count} password(s) forgotten.")])
        });
    }

    fn handle_answers(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        if let Some(answer) = shared.dialogs.take(KEY_DEVICE_CLEAR) {
            self.device_clear = answer == Answer::Yes;
            shared.config.set_flag("device_clear", self.device_clear);
        }
        if let Some(answer) = shared.dialogs.take(KEY_LAYOUT) {
            if let (Answer::Yes, Some(layout)) = (answer, self.pending_layout.take()) {
                self.run(ctx, shared, Job::Reorganize, move |task, library| {
                    let mut sorter = background::task_sorter(&library, &task, "normal")?;
                    sorter.set_layout(&layout)?;
                    sorter.reorganize()
                });
            }
        }
        if let Some(answer) = shared.dialogs.take(KEY_MERGE) {
            if let (Answer::Yes, Some(other)) = (answer, self.pending_merge.take()) {
                self.run(ctx, shared, Job::Merge, move |task, library| {
                    merge_library(&library, &other, task.callback.clone(), task.cancel.clone(), "normal")
                });
            }
        }
        if shared.dialogs.take(KEY_PASSWORDS) == Some(Answer::Yes) {
            self.forget_passwords(ctx, shared);
        }
        if let Some(result) = self.suggestions.poll() {
            match result {
                Ok(suggestions) if suggestions.is_empty() => {
                    shared.dialogs.info("Date photos", "No dates to suggest for the photos in unknown-date.");
                }
                Ok(suggestions) => {
                    self.date_dialog = Some(suggestions.into_iter()
                        // Dates guessed from the file's modification time are left unchecked.
                        .map(|item| (!item.origin.to_lowercase().contains("modif"), item)).collect());
                }
                Err(message) => shared.dialogs.error("Date photos", &message),
            }
        }
        if let Some(result) = self.quick.poll() {
            match result {
                Ok(lines) => {
                    for line in lines {
                        self.log.append(line);
                    }
                }
                Err(message) => {
                    self.log.append(message.clone());
                    shared.dialogs.error(self.quick_title, &message);
                }
            }
        }
    }

    /// "Date undated photos" window: list of suggested dates, with checkboxes.
    fn show_date_dialog(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        let Some(chosen) = &mut self.date_dialog else { return };
        let (mut apply, mut close) = (false, false);
        egui::Modal::new(egui::Id::new("tools-date-undated")).show(ctx, |ui| {
            ui.set_width(780.0);
            ui.label(RichText::new("Date undated photos").strong().size(17.0));
            ui.label(RichText::new(format!("{} suggested date(s). Uncheck the ones to skip.", chosen.len())).strong());
            ui.add_space(6.0);
            egui::ScrollArea::vertical().max_height(380.0).auto_shrink([false, true]).show(ui, |ui| {
                for (checked, item) in chosen.iter_mut() {
                    let name = Path::new(&item.path).file_name().map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| item.path.clone());
                    ui.checkbox(checked, format!("{name}  →  {}   ({})", long_date(Some(&item.date)), item.origin));
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                apply = accent_button(ui, "Date and file selected").clicked();
                close = soft_button(ui, "Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape));
            });
        });
        if apply {
            let selected: Vec<DateSuggestion> = chosen.iter().filter(|(checked, _)| *checked)
                .map(|(_, item)| item.clone()).collect();
            self.date_dialog = None;
            if !selected.is_empty() {
                self.run(ctx, shared, Job::Dates, move |task, library| {
                    Ok(background::task_sorter(&library, &task, "normal")?.apply_dates(&selected))
                });
            }
        } else if close {
            self.date_dialog = None;
        }
    }

    // ------------------------------------------------------------------ display

    fn left(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let ctx = ui.ctx().clone();
        let idle = !self.runner.busy();
        card(ui, |ui| {
            card_title(ui, "Check library integrity", Some(
                "Recomputes each file's hash to find damaged or missing files, and adds files copied into dedup \
                 by hand to the catalog."));
            if accent_button_enabled(ui, idle, "Check now").clicked() {
                self.verify(&ctx, shared);
            }
        });
        card(ui, |ui| {
            card_title(ui, "Folder layout", Some(
                "Layout used for new imports. \"Apply and reorganize now\" also moves the files already in the \
                 library."));
            egui::ComboBox::from_id_salt("tools-layout")
                .selected_text(layout_label(&self.layout))
                .width(380.0)
                .show_ui(ui, |ui| {
                    for (key, label) in LAYOUTS {
                        ui.selectable_value(&mut self.layout, key.to_string(), *label);
                    }
                });
            ui.add_space(4.0);
            if soft_button_enabled(ui, idle, "Apply and reorganize now").clicked() {
                self.reorganize(shared);
            }
        });
        card(ui, |ui| {
            card_title(ui, "Password-protected ZIP archives", Some(
                "Passwords that worked are remembered in the library's catalog and tried \
                 automatically."));
            ui.horizontal_wrapped(|ui| {
                if soft_button(ui, "Retry protected archives").clicked() {
                    self.retry_archives(&ctx, shared);
                }
                if soft_button(ui, "Forget passwords").clicked() && shared.library.is_some() {
                    shared.dialogs.confirm(KEY_PASSWORDS, "Passwords",
                                           "Forget all remembered archive passwords?");
                }
            });
        });
        card(ui, |ui| {
            card_title(ui, "Organization", None);
            ui.horizontal_wrapped(|ui| {
                if soft_button_enabled(ui, idle && !self.suggestions.running(), "Date undated photos...").clicked() {
                    self.date_undated(&ctx, shared);
                }
                if soft_button_enabled(ui, idle, "Merge a library...").clicked() {
                    self.merge(shared);
                }
                if soft_button(ui, "Statistics").clicked() {
                    self.statistics(&ctx, shared);
                }
                if soft_button(ui, "Open photo map").clicked() {
                    shared.request(AppRequest::OpenMap);
                }
            });
        });
    }

    fn right(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let ctx = ui.ctx().clone();
        let idle = !self.runner.busy();
        card(ui, |ui| {
            card_title(ui, "Backup", Some("Incremental, verified copy to another drive. Nothing is ever \
                                               removed from the backup."));
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 110.0).max(120.0);
                ui.add(egui::TextEdit::singleline(&mut self.backup_target).desired_width(width)
                    .margin(egui::vec2(8.0, 7.0)));
                if soft_button(ui, "Browse...").clicked() {
                    let current = PathBuf::from(self.backup_target.trim());
                    if let Some(selected) = pick_folder("Choose the backup folder", Some(&current)) {
                        self.backup_target = util::path_string(&selected);
                        shared.config.set("backup_target", &self.backup_target);
                    }
                }
            });
            if ui.checkbox(&mut self.backup_duplicates, "Include the duplicates folder").changed() {
                shared.config.set_flag("backup_duplicates", self.backup_duplicates);
            }
            if !self.last_backup.is_empty() {
                ui.label(muted(&self.last_backup).size(12.5));
            }
            if accent_button_enabled(ui, idle, "Back up now").clicked() {
                self.backup(&ctx, shared, false);
            }
        });
        card(ui, |ui| {
            card_title(ui, "Cards and devices", None);
            if ui.checkbox(&mut self.devices, "Offer to import when an SD card, USB drive or phone is plugged in")
                .changed()
            {
                shared.config.set_flag("devices", self.devices);
            }
            if ui.add_enabled(self.devices, egui::Checkbox::new(&mut self.device_clear,
                "Clear the device after import (media whose copy is verified)")).changed()
            {
                if self.device_clear {
                    // Only checked after confirmation.
                    self.device_clear = false;
                    shared.dialogs.confirm(KEY_DEVICE_CLEAR, "Clear the device after import",
                        "After each import from an SD card, USB drive or phone, Cleanroom will remove from the \
                         device the photos and videos whose identical copy has been verified (SHA-256) in the \
                         library.\n\nThis is permanent: a trash on the device wouldn't free any \
                         space. Files that weren't imported, are unreadable or changed in the meantime are always \
                         kept, as are the device's folders.\n\nTurn this option on?");
                } else {
                    shared.config.set_flag("device_clear", false);
                }
            }
            let ffmpeg = *self.ffmpeg.get_or_insert_with(video::ffmpeg_available);
            ui.label(muted(if ffmpeg { "ffmpeg found: video previews enabled." }
                           else { "ffmpeg not found: install it to get video previews." }).size(12.5));
        });
        card(ui, |ui| {
            card_title(ui, "Automation and appearance", None);
            for (text, key, value) in [
                ("Automatic daily backup (to the folder above)", "auto_backup", &mut self.auto_backup),
                ("Continuous integrity check (each file reread once a month)", "auto_verify", &mut self.auto_verify),
                ("Warn when the disk is almost full", "disk_alert", &mut self.disk_alert),
            ] {
                if ui.checkbox(value, text).changed() {
                    shared.config.set_flag(key, *value);
                }
            }
            if tray::autostart_supported()
                && ui.checkbox(&mut self.autostart, "Start Cleanroom when I log in (in the system \
                                                     tray)").changed()
            {
                if let Err(error) = tray::set_autostart(self.autostart) {
                    self.autostart = !self.autostart;
                    shared.dialogs.error("Start at login", &format!("Could not change this setting: {error}"));
                }
            }
            ui.horizontal(|ui| {
                ui.label("Theme");
                let before = self.theme.clone();
                egui::ComboBox::from_id_salt("tools-theme").selected_text(theme_label(&self.theme)).width(110.0)
                    .show_ui(ui, |ui| {
                        for name in THEMES {
                            ui.selectable_value(&mut self.theme, name.to_string(), theme_label(name));
                        }
                    });
                if self.theme != before {
                    shared.config.set("theme", &self.theme);
                    shared.dialogs.info("Theme", "The theme will apply the next time Cleanroom starts.");
                }
            });
        });
        card(ui, |ui| {
            card_title(ui, "History and export", None);
            ui.horizontal_wrapped(|ui| {
                if soft_button(ui, "Import history").clicked() {
                    self.show_history(&ctx, shared);
                }
                if soft_button(ui, "Export catalog (CSV)").clicked() {
                    self.export_csv(&ctx, shared);
                }
                if soft_button(ui, "Open log folder").clicked() {
                    if let Err(error) = open_path(&log_dir()) {
                        self.log.append(format!("Could not open the log folder: {error:#}"));
                    }
                }
            });
        });
    }
}

impl Page for ToolsPage {
    fn set_library(&mut self, _ctx: &egui::Context, shared: &mut Shared) {
        self.load_config(shared);
        self.library = shared.library.clone();
        self.read_library();
    }

    fn tick(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        self.load_config(shared);
        for event in self.runner.poll() {
            self.handle_event(shared, event);
        }
        self.handle_answers(ctx, shared);
        self.show_date_dialog(ctx, shared);
    }

    fn show(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        egui::ScrollArea::vertical().id_salt("tools-page").auto_shrink([false, false]).show(ui, |ui| {
            page_header(ui, "Tools", "Integrity check, folder layout, backup and devices.");
            ui.columns(2, |columns| {
                self.left(&mut columns[0], shared);
                self.right(&mut columns[1], shared);
            });
            self.log.show(ui, 170.0);
        });
    }

    fn busy(&self) -> bool {
        self.runner.busy()
    }

    fn cancel(&self) {
        self.runner.cancel.set();
    }
}
