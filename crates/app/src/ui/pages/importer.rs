//! "Import" page: library, source, options, manual or automatic import (watching the source folder).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use serde_json::Value;

use super::background::{self, Background, ImporterAction};
use super::Page;
use cleanroom_core::media::{self, Extensions};
use cleanroom_core::sorter::{PasswordProvider, PhotoSorter, SorterOptions, SENSITIVITY_LABELS};
use cleanroom_core::util;
use crate::ui::common::{
    accent_button_enabled, card, human_size, int, muted, open_path, page_header, pick_folder, soft_button,
    soft_button_enabled, theme, Answer, AppRequest, ProgressLog, Shared, TaskEvent, TaskRunner,
};

/// State (path, size, date) of the source's media.
type Snapshot = Vec<(String, u64, i64)>;

/// Interval between two snapshots of the source (two identical snapshots in a row = the source is stable).
// Scanning the whole source costs disk reads: every 30 s is enough (import ~1 min after files are added).
const MONITOR_PERIOD: Duration = Duration::from_secs(30);

const KEY_LIBRARY: &str = "importer-library";
const KEY_DELETE: &str = "importer-delete-sources";
const KEY_CLEAN: &str = "importer-clean-source";
const KEY_DUPLICATES: &str = "importer-clear-duplicates";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Import,
    Simulate,
    Clean,
    Duplicates,
}

impl Mode {
    fn header(self) -> &'static str {
        match self {
            Mode::Import => "— Import —",
            Mode::Simulate => "— Simulation (nothing is copied) —",
            Mode::Clean => "— Source cleanup —",
            Mode::Duplicates => "— Emptying duplicates —",
        }
    }

    fn task_name(self) -> &'static str {
        match self {
            Mode::Import => "import",
            Mode::Simulate => "simulation",
            Mode::Clean => "source cleanup",
            Mode::Duplicates => "emptying duplicates",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    /// Watch snapshot: an import starts once the source is stable.
    Watch,
    /// Snapshot taken after a task: watching waits for a real change.
    Processed,
}

/// What an import may remove from its source once the copies are verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cleanup {
    /// Nothing is removed (device import without "Clear the device after import").
    Keep,
    /// According to the page's settings: sources and archives moved to the trash.
    Settings,
    /// Plugged-in device (SD card, phone): imported and verified media are removed permanently (a trash on
    /// the device wouldn't free any space), and its folders (DCIM/Camera...) are left in place.
    Device,
}

/// Start put on hold pending a confirmation ("Use this folder as the library?").
struct PendingStart {
    mode: Mode,
    source: Option<PathBuf>,
    cleanup: Cleanup,
}

pub struct Importer {
    log: ProgressLog,
    runner: TaskRunner,
    question: String,
    question_seen: bool,
    // settings from ~/.cleanroom.json
    auto: bool,
    delete_sources: bool,
    delete_zips: bool,
    sensitivity: String,
    library_text: String,
    source_text: String,
    // library-specific settings (shared with the command line)
    hardlinks: bool,
    skip_identical: bool,
    rename: bool,
    exclude: String,
    min_kb: String,
    photos: bool,
    videos: bool,
    raw: bool,
    // running task
    mode: Mode,
    auto_run: bool,
    last_percent: Option<u32>,
    cancel_requested: bool,
    pending_library: Option<PathBuf>,
    pending_start: Option<PendingStart>,
    duplicates_count: Background<(usize, u64)>,
    // automatic watching
    last_snapshot: Option<Snapshot>,
    last_processed: Option<Snapshot>,
    stable_rounds: u32,
    snapshot_job: Background<(Purpose, Option<Snapshot>)>,
    pending_processed: bool,
    next_monitor: Instant,
}

impl Importer {
    pub fn new(shared: &mut Shared) -> Self {
        let config = &shared.config;
        let sensitivity = background::sensitivity(shared);
        Self {
            log: ProgressLog::default(),
            runner: TaskRunner::default(),
            question: String::new(),
            question_seen: false,
            auto: config.flag("automatic", true),
            delete_sources: config.flag("delete_sources", false),
            delete_zips: config.flag("delete_zips", true),
            sensitivity,
            library_text: String::new(),
            source_text: config.get("source"),
            hardlinks: true,
            skip_identical: false,
            rename: false,
            exclude: String::new(),
            min_kb: String::new(),
            photos: true,
            videos: true,
            raw: true,
            mode: Mode::Import,
            auto_run: false,
            last_percent: None,
            cancel_requested: false,
            pending_library: None,
            pending_start: None,
            duplicates_count: Background::default(),
            last_snapshot: None,
            last_processed: None,
            stable_rounds: 0,
            snapshot_job: Background::default(),
            pending_processed: false,
            next_monitor: Instant::now() + Duration::from_secs(3),
        }
    }

    /// State of "Automatic watching" (checkbox in the tray menu).
    pub fn auto_enabled(&self) -> bool {
        self.auto
    }

    /// Changes watching from the tray (the icon is updated by the window).
    pub fn set_auto(&mut self, shared: &mut Shared, enabled: bool) {
        self.toggle_auto(shared, enabled);
    }

    /// Starts an import: the given source (device) or the configured source folder. With Cleanup::Keep, nothing
    /// is ever removed from the source.
    pub fn start(&mut self, ctx: &egui::Context, shared: &mut Shared, source: Option<PathBuf>, cleanup: Cleanup,
                 automatic: bool) {
        self.start_mode(ctx, shared, Mode::Import, source, cleanup, automatic, true);
    }

    pub fn log_status(&mut self, text: &str, color: Color32) {
        self.log.set_status(text, color);
    }

    // ------------------------------------------------------------------ settings

    fn reset_watch(&mut self) {
        self.last_snapshot = None;
        self.last_processed = None;
        self.stable_rounds = 0;
    }

    fn toggle_auto(&mut self, shared: &mut Shared, enabled: bool) {
        self.auto = enabled;
        shared.config.set_flag("automatic", enabled);
        self.reset_watch();
        if enabled {
            self.log.set_status("Automatic watching on", theme().success);
            self.log.append("Watching on: waiting for files to stay unchanged for 10 seconds.");
        } else {
            self.log.set_status("Automatic watching stopped", theme().text);
            self.log.append("Automatic watching turned off.");
        }
    }

    /// Saves a typed or pasted path (Enter or leaving the field). false if a confirmation is pending.
    fn commit_paths(&mut self, shared: &mut Shared) -> bool {
        let mut ready = true;
        let library = self.library_text.trim().to_string();
        if !library.is_empty() {
            let path = PathBuf::from(&library);
            let changed = shared.library.as_deref().is_none_or(|current| util::resolve(&path) != current);
            if path.is_dir() && changed {
                if path.join("dedup").is_dir() {
                    shared.request(AppRequest::SetLibrary(path));
                } else {
                    ready = false;
                    if !shared.dialogs.pending(KEY_LIBRARY) {
                        shared.dialogs.confirm(KEY_LIBRARY, "Library", &format!(
                            "Use\n{library}\nas the library? The dedup, duplicates and .cleanroom folders will be \
                             created in it."));
                        self.pending_library = Some(path);
                    }
                }
            }
        }
        let source = self.source_text.trim().to_string();
        if !source.is_empty() && source != shared.config.get("source") {
            shared.config.set("source", &source);
        }
        ready
    }

    fn library_setting(&mut self, shared: &Shared, key: &str, value: bool) {
        let Some(library) = &shared.library else { return };
        let outcome = PhotoSorter::open(library).and_then(|sorter| sorter.set_setting(key, if value { "1" } else { "0" }));
        if let Err(error) = outcome {
            self.log.append(format!("Setting not saved: {error:#}"));
        }
    }

    fn save_filters(&mut self, shared: &Shared) {
        let Some(library) = &shared.library else { return };
        let minimum = self.min_kb.trim();
        let minimum = if !minimum.is_empty() && minimum.chars().all(|c| c.is_ascii_digit()) { minimum } else { "0" };
        let outcome = PhotoSorter::open(library).and_then(|sorter| {
            sorter.set_setting("exclude_patterns", &self.exclude)?;
            sorter.set_setting("min_kb", minimum)?;
            for (key, value) in [("import_photos", self.photos), ("import_videos", self.videos), ("import_raw", self.raw)] {
                sorter.set_setting(key, if value { "1" } else { "0" })?;
            }
            Ok(())
        });
        match outcome {
            Ok(()) => self.log.append("Import filters saved."),
            Err(error) => self.log.append(format!("Filters not saved: {error:#}")),
        }
    }

    fn choose_library(&mut self, shared: &mut Shared) {
        if let Some(selected) = pick_folder("Choose the library", shared.library.as_deref()) {
            shared.request(AppRequest::SetLibrary(selected));
        }
    }

    fn choose_source(&mut self, shared: &mut Shared) {
        let current = PathBuf::from(self.source_text.trim());
        if let Some(selected) = pick_folder("Choose the source folder", Some(&current)) {
            self.source_text = util::path_string(&selected);
            shared.config.set("source", &self.source_text);
            self.reset_watch();
        }
    }

    fn toggle_delete(&mut self, shared: &mut Shared) {
        if self.delete_sources {
            // Only checked after confirmation.
            self.delete_sources = false;
            shared.dialogs.confirm(KEY_DELETE, "Move sources to trash after import",
                "After each import, Cleanroom will move to the trash the files in the source folder whose identical \
                 copy has been verified (SHA-256) in the library.\n\n\
                 Files that weren't imported, are unreadable or encrypted are always kept. Imports from an \
                 SD card or a phone don't follow this setting (see Tools → \"Clear the device after import\").\n\nTurn this option on?");
        } else {
            shared.config.set_flag("delete_sources", false);
        }
    }

    fn open_dedup(&mut self) {
        let library = self.library_text.trim();
        if library.is_empty() {
            return;
        }
        let path = Path::new(library).join("dedup");
        if let Err(error) = std::fs::create_dir_all(&path).map_err(anyhow::Error::from).and_then(|_| open_path(&path)) {
            self.log.append(format!("Could not open dedup: {error:#}"));
        }
    }

    // ------------------------------------------------------------------ actions

    /// "Clean source" (button on the Storage page).
    fn clean_source(&mut self, shared: &mut Shared) {
        let source = self.source_text.trim().to_string();
        if source.is_empty() {
            shared.dialogs.info("Missing folder", "Choose a source folder first.");
            return;
        }
        shared.dialogs.confirm(KEY_CLEAN, "Clean source", &format!(
            "Move to the trash the files in\n{source}\nthat are already imported and verified in the library?\n\n\
             Files that weren't imported are kept."));
    }

    /// "Empty duplicates": first counts the duplicates folder (off the UI thread).
    fn clear_duplicates(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        let library = self.library_text.trim().to_string();
        if library.is_empty() {
            shared.dialogs.info("Missing library", "Choose a library first.");
            return;
        }
        let duplicates = Path::new(&library).join("duplicates");
        self.duplicates_count.spawn(ctx, move || {
            let files = media::iter_media(&duplicates, &[], Extensions::Media);
            let sizes: Vec<u64> = files.iter().filter_map(|path| util::stat(path).ok()).map(|s| s.size).collect();
            (sizes.len(), sizes.iter().sum())
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn start_mode(&mut self, ctx: &egui::Context, shared: &mut Shared, mode: Mode, source: Option<PathBuf>,
                  cleanup: Cleanup, automatic: bool, commit: bool) -> bool {
        if self.runner.busy() {
            return false;
        }
        if !automatic && commit && !self.commit_paths(shared) {
            self.pending_start = Some(PendingStart { mode, source, cleanup });
            return false;
        }
        let typed = |text: &str| Some(text.trim()).filter(|t| !t.is_empty()).map(PathBuf::from);
        // An automatic start uses the saved paths, never a path still being typed.
        let library = if automatic { shared.library.clone().or_else(|| typed(&self.library_text)) }
                      else { typed(&self.library_text) };
        let source = source.or_else(|| if automatic { typed(&shared.config.get("source")) } else { typed(&self.source_text) });
        let Some(library) = library else {
            if !automatic {
                shared.dialogs.info("Missing folders", "Choose the library and the source folder.");
            }
            return false;
        };
        if mode != Mode::Duplicates {
            match &source {
                None => {
                    if !automatic {
                        shared.dialogs.info("Missing folders", "Choose the library and the source folder.");
                    }
                    return false;
                }
                Some(path) if !path.is_dir() => {
                    if !automatic {
                        shared.dialogs.error("Folder not found", "The source folder doesn't exist.");
                    }
                    return false;
                }
                Some(_) => {}
            }
        }
        if let Err(error) = std::fs::create_dir_all(&library) {
            if !automatic {
                shared.dialogs.error("Library", &format!("This folder can't be used: {error}"));
            }
            return false;
        }
        self.auto_run = automatic;
        self.mode = mode;
        self.last_percent = None;
        self.cancel_requested = false;
        let (delete_sources, delete_zips, permanent) = match cleanup {
            Cleanup::Keep => (false, false, false),
            Cleanup::Settings => (self.delete_sources, self.delete_zips, false),
            Cleanup::Device => (true, false, true),
        };
        let keep_folders = cleanup == Cleanup::Device;
        self.log.reset();
        self.log.set_status("Preparing...", theme().text);
        self.log.append(mode.header());
        self.log.append(format!("Library: {}", library.display()));
        let source = source.unwrap_or_default();
        if mode != Mode::Duplicates {
            self.log.append(format!("Source: {}", source.display()));
        }
        if mode == Mode::Import && cleanup == Cleanup::Device {
            self.log.append("Imported and verified media will be removed from the device.");
        }
        let sensitivity = self.sensitivity.clone();
        let zip_passwords = shared.zip_passwords.clone();
        let started = self.runner.run(ctx, mode.task_name(), move |task| {
            // Automatic import: no questions, protected archives wait for a manual import.
            let password_provider: Option<PasswordProvider> = if automatic {
                None
            } else {
                let asker = task.asker.clone();
                Some(Arc::new(move |archive: &Path, retry: bool| {
                    let prompt = if retry {
                        "Wrong password. Try again:".to_string()
                    } else {
                        format!("The archive \"{}\" is password-protected.\nPassword:", util::file_name(archive))
                    };
                    asker.ask("Protected archive", &prompt, true)
                }))
            };
            let mut sorter = PhotoSorter::with_options(&library, SorterOptions {
                callback: task.callback.clone(),
                cancel: task.cancel.clone(),
                pause: task.pause.clone(),
                sensitivity,
                password_provider,
                zip_passwords,
                // Automatic import: a large archive (a 50 GB Takeout...) is never read unless asked for.
                max_archive_bytes: automatic.then_some(2_000_000_000),
                keep_folders,
                ..SorterOptions::default()
            })?;
            match mode {
                Mode::Clean => sorter.clean_sources(&source, false),
                Mode::Duplicates => sorter.clear_duplicates(false),
                Mode::Simulate => sorter.simulate(&source),
                Mode::Import => sorter.process(&source, delete_sources, permanent, delete_zips, false),
            }
        });
        if !started {
            self.log.set_status("Could not start the task", theme().danger);
        }
        started
    }

    fn toggle_pause(&mut self) {
        if self.runner.pause.is_set() {
            self.runner.pause.clear();
            self.log.set_status("Resuming...", theme().text);
        } else {
            self.runner.pause.set();
            self.log.set_status("Paused: nothing is lost, click \"Resume\"", theme().danger);
        }
    }

    fn cancel_now(&mut self) {
        self.runner.pause.clear();
        self.runner.cancel.set();
        self.cancel_requested = true;
        self.log.set_status("Stopping after the current file...", theme().danger);
    }

    // ------------------------------------------------------------------ results

    fn handle_event(&mut self, ctx: &egui::Context, shared: &mut Shared, event: TaskEvent) {
        match event {
            TaskEvent::Progress { phase, current, total, message } => {
                let percent = self.log.progress(&phase, current, total, &message);
                if self.last_percent != Some(percent) {
                    self.last_percent = Some(percent);
                    shared.set_tray_status(format!("Cleanroom — {percent}% · {message}"), true);
                }
            }
            TaskEvent::Done(payload) => {
                match self.mode {
                    Mode::Simulate => self.show_simulation(shared, &payload),
                    Mode::Clean | Mode::Duplicates => self.show_cleanup(shared, &payload),
                    Mode::Import => self.show_import(shared, &payload),
                }
                self.finished(ctx, shared);
            }
            TaskEvent::Error(message) => {
                self.log.set_status("An error occurred", theme().danger);
                self.log.append(message.clone());
                if !shared.window_visible {
                    shared.notify("Cleanroom error", &message);
                } else if !self.auto_run {
                    shared.dialogs.error("Error", &message);
                }
                self.finished(ctx, shared);
            }
            TaskEvent::Cancelled(message) => {
                self.log.set_status("Task stopped cleanly", theme().danger);
                self.log.append(message);
                self.finished(ctx, shared);
            }
        }
    }

    fn show_import(&mut self, shared: &mut Shared, payload: &Value) {
        self.log.finish("Import complete", theme().success);
        let (unique, duplicates, bytes) = (int(payload, "unique"), int(payload, "duplicates"), int(payload, "bytes"));
        self.log.append(format!("New items: {unique}"));
        self.log.append(format!("Duplicates: {duplicates}"));
        if let Some(reasons) = payload.get("reasons").and_then(Value::as_object) {
            for (reason, count) in reasons {
                self.log.append(format!("   • {reason}: {}", number(count)));
            }
        }
        if int(payload, "ignored") > 0 {
            self.log.append(format!("Skipped by import filters: {}", int(payload, "ignored")));
        }
        if int(payload, "rejected") > 0 {
            self.log.append(format!("Previously deleted photos, skipped: {}", int(payload, "rejected")));
        }
        if int(payload, "promoted") > 0 {
            self.log.append(format!("Better versions placed in dedup: {} (the old copy was moved to \
                                     duplicates)", int(payload, "promoted")));
        }
        self.log.append(format!("Data copied: {}", human_size(bytes)));
        if int(payload, "archives_done") > 0 {
            let deleted = int(payload, "archives_deleted");
            let extra = if deleted > 0 {
                format!(" (including {deleted} archive(s) moved to the trash, {})", human_size(int(payload, "archives_bytes")))
            } else {
                String::new()
            };
            self.log.append(format!("Archives fully imported: {}{extra}", int(payload, "archives_done")));
        }
        if payload.get("deleted").is_some() {
            self.log.append(format!("Sources moved to the trash: {} ({})", int(payload, "deleted"),
                                    human_size(int(payload, "deleted_bytes"))));
        }
        self.log.errors_from(payload);
        let errors = payload.get("errors").and_then(Value::as_array).map_or(0, Vec::len);
        shared.request(AppRequest::LibraryChanged { review: true });
        let summary = format!("{unique} new unique items\n{duplicates} duplicates\n{} copied", human_size(bytes));
        if !shared.window_visible {
            if unique > 0 || duplicates > 0 || errors > 0 {
                shared.notify("Import complete", &summary.replace('\n', " · "));
            }
        } else if !self.auto_run {
            let warning = if errors > 0 { format!("\n\n{errors} warning(s): see the log.") } else { String::new() };
            shared.dialogs.info("Import complete", &(summary + &warning));
        }
    }

    fn show_simulation(&mut self, shared: &mut Shared, payload: &Value) {
        self.log.finish("Simulation complete: nothing was copied", theme().success);
        let mut lines = vec![format!("New items: {}", int(payload, "unique")),
                             format!("Duplicates: {}", int(payload, "duplicates"))];
        if let Some(reasons) = payload.get("reasons").and_then(Value::as_object) {
            lines.extend(reasons.iter().map(|(reason, count)| format!("   • {reason}: {}", number(count))));
        }
        if int(payload, "rejected") > 0 {
            lines.push(format!("Previously deleted photos (skipped): {}", int(payload, "rejected")));
        }
        lines.push(format!("Space needed: {} (free: {})", human_size(int(payload, "needed_bytes")),
                           human_size(int(payload, "free_bytes"))));
        if int(payload, "saved_bytes") > 0 {
            lines.push(format!("Saved thanks to hard links: {}", human_size(int(payload, "saved_bytes"))));
        }
        for line in &lines {
            self.log.append(line.clone());
        }
        self.log.errors_from(payload);
        if shared.window_visible {
            shared.dialogs.info("Simulation", &lines.join("\n"));
        }
    }

    fn show_cleanup(&mut self, shared: &mut Shared, payload: &Value) {
        let freed = human_size(int(payload, "deleted_bytes"));
        let (title, mut text) = if self.mode == Mode::Duplicates {
            ("Duplicates removed", format!("{} duplicate(s) moved to the trash ({freed})", int(payload, "deleted")))
        } else {
            ("Source cleaned", format!("{} file(s) moved to the trash ({freed})", int(payload, "deleted")))
        };
        if self.mode == Mode::Duplicates && int(payload, "kept") > 0 {
            text += &format!("\n{} kept: original not found in dedup", int(payload, "kept"));
        }
        if self.mode == Mode::Clean && int(payload, "kept_sources") > 0 {
            text += &format!("\n{} file(s) not imported, kept", int(payload, "kept_sources"));
        }
        self.log.finish(title, theme().success);
        for line in text.lines() {
            self.log.append(line.to_string());
        }
        self.log.errors_from(payload);
        shared.request(AppRequest::LibraryChanged { review: true });
        if shared.window_visible {
            shared.dialogs.info(title, &text);
        } else {
            shared.notify(title, &text.replace('\n', " · "));
        }
    }

    /// Even after an error or a cancellation, watching waits for a real change.
    fn finished(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        self.snapshot_async(ctx, shared, Purpose::Processed);
        self.runner.pause.clear();
        self.cancel_requested = false;
        shared.set_tray_status("Cleanroom — ready", false);
    }

    // ------------------------------------------------------------------ dialogs

    fn handle_answers(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        if let Some(answer) = shared.dialogs.take(KEY_LIBRARY) {
            if let Some(path) = self.pending_library.take() {
                if answer == Answer::Yes {
                    shared.request(AppRequest::SetLibrary(path));
                } else {
                    self.library_text = shared.library.as_deref().map(util::path_string).unwrap_or_default();
                }
            }
            if let Some(pending) = self.pending_start.take() {
                self.start_mode(ctx, shared, pending.mode, pending.source, pending.cleanup, false, false);
            }
        }
        if let Some(answer) = shared.dialogs.take(KEY_DELETE) {
            self.delete_sources = answer == Answer::Yes;
            shared.config.set_flag("delete_sources", self.delete_sources);
        }
        if shared.dialogs.take(KEY_CLEAN) == Some(Answer::Yes) {
            self.start_mode(ctx, shared, Mode::Clean, None, Cleanup::Settings, false, true);
        }
        if shared.dialogs.take(KEY_DUPLICATES) == Some(Answer::Yes) {
            self.start_mode(ctx, shared, Mode::Duplicates, None, Cleanup::Settings, false, true);
        }
        if let Some((count, size)) = self.duplicates_count.poll() {
            if count == 0 {
                shared.dialogs.info("Empty duplicates", "The duplicates folder is already empty.");
            } else {
                shared.dialogs.confirm(KEY_DUPLICATES, "Empty duplicates", &format!(
                    "Move {count} duplicate(s) ({}) from the duplicates folder to the trash?\n\n\
                     The originals in dedup are always kept: a duplicate is only removed if its original \
                     is really there. Sources already processed won't be imported again.\n\n\
                     Remember to empty the trash to free up the space.", human_size(size)));
            }
        }
    }

    // ------------------------------------------------------------------ watching

    /// Scanning a large source can take several seconds: never on the UI thread.
    fn snapshot_async(&mut self, ctx: &egui::Context, shared: &Shared, purpose: Purpose) {
        if self.snapshot_job.running() {
            if purpose == Purpose::Processed {
                self.pending_processed = true;
            }
            return;
        }
        let source = PathBuf::from(shared.config.get("source"));
        let library = shared.library.clone();
        self.snapshot_job.spawn(ctx, move || {
            let snapshot = std::panic::catch_unwind(|| media::source_snapshot(&source, library.as_deref()))
                .ok()
                .flatten()
                .filter(|entries| !entries.is_empty());
            (purpose, snapshot)
        });
    }

    fn evaluate(&mut self, ctx: &egui::Context, shared: &mut Shared, snapshot: Option<Snapshot>) {
        if snapshot.is_none() || snapshot == self.last_processed {
            self.last_snapshot = snapshot;
            self.stable_rounds = 0;
            return;
        }
        if snapshot == self.last_snapshot {
            self.stable_rounds += 1;
        } else {
            self.last_snapshot = snapshot;
            self.stable_rounds = 0;
            self.log.set_status("New files detected: waiting for the copy to finish...", theme().text);
        }
        if self.stable_rounds >= 2 {
            self.stable_rounds = 0;
            self.log.append("Files are stable: starting the import automatically.");
            self.start_mode(ctx, shared, Mode::Import, None, Cleanup::Settings, true, false);
        }
    }

    fn monitor(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        if let Some((purpose, snapshot)) = self.snapshot_job.poll() {
            match purpose {
                Purpose::Processed => self.last_processed = snapshot,
                Purpose::Watch if self.auto && !self.runner.busy() => self.evaluate(ctx, shared, snapshot),
                Purpose::Watch => {}
            }
        }
        if Instant::now() < self.next_monitor {
            return;
        }
        self.next_monitor = Instant::now() + MONITOR_PERIOD;
        if self.pending_processed {
            self.pending_processed = false;
            self.snapshot_async(ctx, shared, Purpose::Processed);
        } else if self.auto && !self.runner.busy() && shared.library.as_deref().is_some_and(Path::is_dir) {
            self.snapshot_async(ctx, shared, Purpose::Watch);
        }
    }

    // ------------------------------------------------------------------ display

    fn folder_row(ui: &mut egui::Ui, title: &str, help: &str, text: &mut String) -> (bool, bool) {
        let (mut committed, mut browse) = (false, false);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width(210.0);
                ui.label(RichText::new(title).strong().size(15.0));
                ui.label(muted(help).size(11.0));
            });
            let width = (ui.available_width() - 110.0).max(160.0);
            let field = ui.add(egui::TextEdit::singleline(text).desired_width(width).margin(egui::vec2(8.0, 8.0)));
            committed = field.lost_focus();
            browse = soft_button(ui, "Browse...").clicked();
        });
        (committed, browse)
    }

    fn show_form(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let ctx = ui.ctx().clone();
        let busy = self.runner.busy();
        let (committed, browse) = Self::folder_row(ui, "Library", "Folder containing dedup, duplicates and .cleanroom",
                                                   &mut self.library_text);
        if committed {
            self.commit_paths(shared);
        }
        if browse {
            self.choose_library(shared);
        }
        let (committed, browse) = Self::folder_row(ui, "Source folder",
                                                   "Tip: use a dated subfolder in inbox",
                                                   &mut self.source_text);
        if committed {
            self.commit_paths(shared);
        }
        if browse {
            self.choose_source(shared);
        }
        ui.add_space(12.0);

        ui.horizontal_wrapped(|ui| {
            if accent_button_enabled(ui, !busy, "Scan and sort").clicked() {
                self.start_mode(&ctx, shared, Mode::Import, None, Cleanup::Settings, false, true);
            }
            if soft_button_enabled(ui, !busy, "Simulate").clicked() {
                self.start_mode(&ctx, shared, Mode::Simulate, None, Cleanup::Settings, false, true);
            }
            if soft_button_enabled(ui, busy && !self.cancel_requested, "Cancel after current file").clicked() {
                self.cancel_now();
            }
            let pause_text = if busy && self.runner.pause.is_set() { "Resume" } else { "Pause" };
            if soft_button_enabled(ui, busy, pause_text).clicked() {
                self.toggle_pause();
            }
            ui.add_space(6.0);
            let mut auto = self.auto;
            if ui.checkbox(&mut auto, "Automatic watching").changed() {
                self.toggle_auto(shared, auto);
                shared.request(AppRequest::AutoChanged(auto));
            }
            ui.add_space(6.0);
            if soft_button(ui, "Open dedup").clicked() {
                self.open_dedup();
            }
        });
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            ui.label("Duplicate detection");
            let current = SENSITIVITY_LABELS.iter().find(|(key, _)| *key == self.sensitivity)
                .map_or("", |(_, label)| *label);
            egui::ComboBox::from_id_salt("importer-sensitivity")
                .selected_text(current)
                .width(470.0)
                .show_ui(ui, |ui| {
                    for (key, label) in SENSITIVITY_LABELS {
                        if ui.selectable_label(self.sensitivity == *key, *label).clicked() && self.sensitivity != *key {
                            self.sensitivity = key.to_string();
                            shared.config.set("sensitivity", key);
                        }
                    }
                });
        });

        ui.horizontal_wrapped(|ui| {
            let mut delete = self.delete_sources;
            if ui.checkbox(&mut delete, "Move sources to trash after import").changed() {
                self.delete_sources = delete;
                self.toggle_delete(shared);
            }
            ui.add_space(10.0);
            if ui.checkbox(&mut self.delete_zips, "Move archives (ZIP, TGZ) to trash once imported").changed() {
                shared.config.set_flag("delete_zips", self.delete_zips);
            }
        });

        ui.horizontal_wrapped(|ui| {
            let mut changes = Vec::new();
            for (text, key, value) in [
                ("Store identical duplicates as hard links (no extra space)", "hardlinks", &mut self.hardlinks),
                ("Don't copy identical duplicates", "skip_identical", &mut self.skip_identical),
                ("Rename by date (2024-07-14_18-30-05.jpg)", "rename", &mut self.rename),
            ] {
                if ui.checkbox(value, text).changed() {
                    changes.push((key, *value));
                }
                ui.add_space(8.0);
            }
            for (key, value) in changes {
                self.library_setting(shared, key, value);
            }
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let mut save = false;
            ui.label("Skip folders/files");
            ui.add(egui::TextEdit::singleline(&mut self.exclude).desired_width(230.0));
            ui.label("images smaller than");
            ui.add(egui::TextEdit::singleline(&mut self.min_kb).desired_width(50.0));
            ui.label("KB");
            ui.add_space(8.0);
            save |= ui.checkbox(&mut self.photos, "Photos").changed();
            save |= ui.checkbox(&mut self.videos, "Videos").changed();
            save |= ui.checkbox(&mut self.raw, "RAW").changed();
            ui.add_space(8.0);
            save |= soft_button(ui, "Save filters").clicked();
            if save {
                self.save_filters(shared);
            }
        });
    }
}

/// A number from a JSON report, as is.
fn number(value: &Value) -> String {
    value.as_u64().map_or_else(|| value.to_string(), |n| n.to_string())
}

impl Page for Importer {
    fn set_library(&mut self, _ctx: &egui::Context, shared: &mut Shared) {
        let Some(path) = shared.library.clone() else { return };
        match PhotoSorter::open(&path) {
            Ok(sorter) => {
                self.hardlinks = sorter.hardlinks();
                self.skip_identical = sorter.skip_identical();
                self.rename = sorter.rename();
                let filters = sorter.import_filters();
                self.exclude = filters.patterns.join("; ");
                self.min_kb = if filters.min_kb > 0 { filters.min_kb.to_string() } else { String::new() };
                self.photos = filters.photos;
                self.videos = filters.videos;
                self.raw = filters.raw;
            }
            Err(error) => self.log.append(format!("Unreadable library settings: {error:#}")),
        }
        let previous = self.library_text.trim().to_string();
        let previous_default = if previous.is_empty() { String::new() }
                               else { util::path_string(&Path::new(&previous).join("inbox")) };
        self.library_text = util::path_string(&path);
        let source = self.source_text.trim();
        if source.is_empty() || source == previous_default {
            self.source_text = util::path_string(&path.join("inbox"));
            shared.config.set("source", &self.source_text);
        }
    }

    fn tick(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        for event in self.runner.poll() {
            self.handle_event(ctx, shared, event);
        }
        background::set_import_busy(self.runner.busy());
        for action in background::take_importer_actions() {
            match action {
                ImporterAction::ClearDuplicates => self.clear_duplicates(ctx, shared),
                ImporterAction::CleanSource => self.clean_source(shared),
            }
        }
        self.handle_answers(ctx, shared);
        // Archive password requested by the import: show the window first.
        if self.runner.pending_question.is_some() {
            if !self.question_seen {
                self.question_seen = true;
                shared.request(AppRequest::ShowWindow);
            }
        } else {
            self.question_seen = false;
        }
        self.runner.show_question(ctx, &mut self.question);
        self.monitor(ctx, shared);
    }

    fn show(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        egui::ScrollArea::vertical().id_salt("importer-page").auto_shrink([false, false]).show(ui, |ui| {
            page_header(ui, "Import and sort", "Cleanroom creates sorted copies in the library. \
                                                  Sources are only removed when you ask.");
            card(ui, |ui| self.show_form(ui, shared));
            self.log.show(ui, 260.0);
            ui.label(muted("Watching works as long as Cleanroom is open, including when minimized to the system \
                            tray.").size(11.5));
        });
    }

    fn busy(&self) -> bool {
        self.runner.busy()
    }

    fn cancel(&self) {
        self.runner.pause.clear();
        self.runner.cancel.set();
    }
}
