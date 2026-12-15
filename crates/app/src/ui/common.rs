//! Shared UI building blocks: theme, settings, thumbnails, background tasks, dialogs, widgets.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use eframe::egui::{self, Color32, RichText};
use serde_json::Value;

use cleanroom_core::media;
use cleanroom_core::util::{self, Callback, Flag, DECODE_SLOTS};
use cleanroom_core::{imaging, logging, video};

// --------------------------------------------------------------------------- theme

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub bg: Color32,
    pub panel: Color32,
    pub panel_2: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_active: Color32,
    pub success: Color32,
    pub danger: Color32,
    pub gold: Color32,
    pub log_bg: Color32,
    pub dark: bool,
}

const fn hex(value: u32) -> Color32 {
    Color32::from_rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
}

// The dashboard's and the website's teal, so the desktop app, the web and the phone look like one product.
pub const DARK: Theme = Theme {
    bg: hex(0x0e1413), panel: hex(0x151d1c), panel_2: hex(0x1f2a28), text: hex(0xe9f2ef), muted: hex(0x93a6a1),
    accent: hex(0x4cc7ab), accent_active: hex(0x6fd8bf), success: hex(0x65d49a), danger: hex(0xff7b86),
    gold: hex(0xffc857), log_bg: hex(0x0b100f), dark: true,
};
pub const LIGHT: Theme = Theme {
    bg: hex(0xf2f5f4), panel: hex(0xffffff), panel_2: hex(0xe3ebe8), text: hex(0x14201d), muted: hex(0x5a6b66),
    accent: hex(0x0f6b5c), accent_active: hex(0x14806e), success: hex(0x1d8f55), danger: hex(0xcc3b4a),
    gold: hex(0xb67d00), log_bg: hex(0xedf2f0), dark: false,
};

/// Corner radius of buttons and fields; cards and windows are rounder.
pub const RADIUS: u8 = 10;
pub const CARD_RADIUS: u8 = 16;

/// Text on an accent fill.
pub fn on_accent() -> Color32 {
    if theme().dark { hex(0x05211b) } else { Color32::WHITE }
}

/// The theme is read at startup; a change takes effect on the next launch.
pub fn theme() -> &'static Theme {
    static THEME: std::sync::OnceLock<Theme> = std::sync::OnceLock::new();
    THEME.get_or_init(|| if Config::load().get("theme") == "light" { LIGHT } else { DARK })
}

pub const THEMES: &[(&str, &str)] = &[("dark", "Dark"), ("light", "Light")];

pub fn apply_style(ctx: &egui::Context) {
    let t = theme();
    let mut visuals = if t.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    visuals.panel_fill = t.bg;
    visuals.window_fill = t.panel;
    visuals.extreme_bg_color = t.panel_2;
    visuals.faint_bg_color = t.panel;
    visuals.override_text_color = Some(t.text);
    visuals.hyperlink_color = t.accent;
    visuals.selection.bg_fill = t.accent.gamma_multiply(0.6);
    visuals.widgets.noninteractive.bg_fill = t.panel;
    visuals.widgets.inactive.bg_fill = t.panel_2;
    visuals.widgets.inactive.weak_bg_fill = t.panel_2;
    visuals.widgets.hovered.weak_bg_fill = t.panel_2.gamma_multiply(1.3);
    visuals.widgets.active.weak_bg_fill = t.accent.gamma_multiply(0.5);
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, t.accent);
    // Rounded everywhere, without hard outlines: shape comes from fills, a hovered widget gets a soft accent edge.
    for widget in [&mut visuals.widgets.noninteractive, &mut visuals.widgets.inactive, &mut visuals.widgets.hovered,
                   &mut visuals.widgets.active, &mut visuals.widgets.open] {
        // Fields and check boxes: gently rounded (a check box with the buttons' radius would turn into a dot).
        widget.corner_radius = egui::CornerRadius::same(6);
    }
    visuals.widgets.inactive.bg_stroke = egui::Stroke::NONE;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, t.accent.gamma_multiply(0.55));
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, t.accent);
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, t.panel_2);
    visuals.window_corner_radius = egui::CornerRadius::same(CARD_RADIUS);
    visuals.menu_corner_radius = egui::CornerRadius::same(12);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, t.panel_2);
    visuals.window_shadow = egui::epaint::Shadow { offset: [0, 10], blur: 32, spread: 0, color: Color32::from_black_alpha(90) };
    visuals.popup_shadow = egui::epaint::Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(70) };
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(10.0, 9.0);
        style.spacing.button_padding = egui::vec2(16.0, 8.0);
        style.spacing.interact_size.y = 34.0;
        style.spacing.icon_width = 18.0;
        style.spacing.icon_width_inner = 10.0;
        style.spacing.window_margin = egui::Margin::same(18);
        style.spacing.menu_margin = egui::Margin::same(10);
        style.spacing.scroll = egui::style::ScrollStyle::floating();
        style.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(14.5));
        style.text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
        style.text_styles.insert(egui::TextStyle::Heading, egui::FontId::proportional(26.0));
        style.text_styles.insert(egui::TextStyle::Small, egui::FontId::proportional(11.5));
    });
}

// --------------------------------------------------------------------------- text

pub const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August",
                                "September", "October", "November", "December"];
pub const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

pub fn human_size(size: u64) -> String {
    util::size_text(size)
}

pub fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
}

/// "2023-05-14" -> "Sunday, May 14, 2023"; "2023-05" -> "May 2023".
pub fn long_date(value: Option<&str>) -> String {
    use chrono::Datelike;
    let Some(value) = value.filter(|v| !v.is_empty()) else { return "Unknown date".into() };
    if value.len() >= 10 {
        if let Ok(day) = chrono::NaiveDate::parse_from_str(&value[..10], "%Y-%m-%d") {
            return format!("{}, {} {}, {}", capitalize(DAYS[day.weekday().num_days_from_monday() as usize]),
                           MONTHS[day.month0() as usize], day.day(), day.year());
        }
    }
    if value.len() >= 7 {
        if let Ok(month) = value[5..7].parse::<usize>() {
            if (1..=12).contains(&month) {
                return format!("{} {}", capitalize(MONTHS[month - 1]), &value[..4]);
            }
        }
    }
    value.to_string()
}

pub fn period_label(period: &str) -> String {
    if period == "unknown" {
        return "Unknown date".into();
    }
    if period.len() == 7 {
        if let Ok(month) = period[5..7].parse::<usize>() {
            if (1..=12).contains(&month) {
                return format!("   {} {}", capitalize(MONTHS[month - 1]), &period[..4]);
            }
        }
    }
    period.to_string()
}

/// Opens a file with the system's program for it (xdg-open, gio... on Linux).
pub fn open_path(path: &Path) -> Result<()> {
    if !path.exists() {
        anyhow::bail!("{} is not there any more", path.display());
    }
    match open::that_detached(path) {
        Ok(()) => Ok(()),
        // The file is there: what is missing is the program that opens files.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
            "no program to open it was found (xdg-open is not in the PATH Cleanroom was started with)"
        ),
        Err(error) => Err(error.into()),
    }
}

/// Opens the folder containing the file (selecting it when possible).
pub fn reveal(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        open::that_detached(path.parent().unwrap_or(path))?;
        Ok(())
    }
}

// --------------------------------------------------------------------------- settings

/// Settings stored in ~/.cleanroom.json.
///
/// Atomic write (temporary file, then replace) with a backup copy, and merging: only the changed setting is
/// rewritten, so another process can no longer erase your choices.
#[derive(Clone)]
pub struct Config {
    path: PathBuf,
    backup: PathBuf,
    data: serde_json::Map<String, Value>,
}

impl Config {
    pub fn load() -> Self {
        let home = util::home_dir().unwrap_or_else(std::env::temp_dir);
        let path = home.join(".cleanroom.json");
        let backup = home.join(".cleanroom.json.bak");
        // Former name (PhotoClair): the settings are carried over once, the old file is left intact.
        if !path.exists() && !backup.exists() {
            for (old, new) in [(".photoclair.json", &path), (".photoclair.json.bak", &backup)] {
                if home.join(old).is_file() {
                    let _ = std::fs::copy(home.join(old), new);
                }
            }
        }
        let mut config = Self { data: serde_json::Map::new(), path, backup };
        config.data = config.read();
        // A source pointing at a library's former a_traiter folder now points at its inbox.
        if let Some(Value::String(source)) = config.data.get("source").cloned() {
            let path = std::path::Path::new(&source);
            if path.file_name().is_some_and(|n| n == "a_traiter") && !path.exists() {
                if let Some(inbox) = path.parent().map(|p| p.join("inbox")).filter(|p| p.is_dir()) {
                    config.data.insert("source".into(), Value::String(util::path_string(&inbox)));
                }
            }
        }
        // Keys and values written by PhotoClair.
        for (old, new) in cleanroom_core::migrate::SETTING_KEYS {
            if !config.data.contains_key(*new) {
                if let Some(value) = config.data.get(*old).cloned() {
                    config.data.insert((*new).into(), value);
                }
            }
        }
        for (key, old, new) in cleanroom_core::migrate::SETTING_VALUES {
            if config.data.get(*key).and_then(Value::as_str) == Some(old) {
                config.data.insert((*key).into(), Value::String((*new).into()));
            }
        }
        if !config.data.contains_key("sensitivity") {
            if let Some(similar) = config.data.get("similar").and_then(Value::as_str) {
                let value = if similar == "1" { "normal" } else { "exact" };
                config.data.insert("sensitivity".into(), Value::String(value.into()));
            }
        }
        config
    }

    fn read(&self) -> serde_json::Map<String, Value> {
        for (index, candidate) in [&self.path, &self.backup].into_iter().enumerate() {
            match std::fs::read_to_string(candidate) {
                Ok(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(Value::Object(data)) => {
                        if index == 1 {
                            log::warn!("Unreadable settings: backup copy used");
                        }
                        return data;
                    }
                    _ => log::warn!("Unreadable settings: {}", candidate.display()),
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => log::warn!("Unreadable settings: {}", candidate.display()),
            }
        }
        serde_json::Map::new()
    }

    pub fn get(&self, key: &str) -> String {
        self.get_or(key, "")
    }

    pub fn get_or(&self, key: &str, default: &str) -> String {
        match self.data.get(key) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Null) | None => default.to_string(),
            Some(other) => other.to_string(),
        }
    }

    pub fn flag(&self, key: &str, default: bool) -> bool {
        self.get_or(key, if default { "1" } else { "0" }) == "1"
    }

    pub fn set(&mut self, key: &str, value: impl ToString) {
        // Start from the current file: settings written in the meantime by another process are kept.
        let mut current = if self.path.exists() { self.read() } else { self.data.clone() };
        current.insert(key.to_string(), Value::String(value.to_string()));
        self.data = current;
        let temporary = self.path.with_file_name(format!(".cleanroom.json.{}.tmp", std::process::id()));
        let outcome = (|| -> std::io::Result<()> {
            std::fs::write(&temporary, serde_json::to_string_pretty(&self.data).unwrap_or_default())?;
            if self.path.exists() {
                let _ = std::fs::copy(&self.path, &self.backup); // backup copy of the previous state
            }
            std::fs::rename(&temporary, &self.path)
        })();
        if let Err(error) = outcome {
            log::error!("Settings not saved: {error}");
        }
    }

    pub fn set_flag(&mut self, key: &str, value: bool) {
        self.set(key, if value { "1" } else { "0" });
    }
}

// --------------------------------------------------------------------------- background tasks

pub enum TaskEvent {
    Progress { phase: String, current: usize, total: usize, message: String },
    Done(Value),
    Error(String),
    Cancelled(String),
}

/// Question asked by the worker thread (archive password...); the answer is sent back through `reply`.
pub struct Question {
    pub title: String,
    pub text: String,
    pub secret: bool,
    reply: Sender<Option<String>>,
}

impl Question {
    pub fn answer(self, value: Option<String>) {
        let _ = self.reply.send(value);
    }
}

/// Lets the worker thread ask the UI a question and wait for the answer.
#[derive(Clone)]
pub struct Asker {
    sender: Sender<Question>,
    ctx: egui::Context,
}

impl Asker {
    pub fn ask(&self, title: &str, text: &str, secret: bool) -> Option<String> {
        let (reply, answer) = mpsc::channel();
        self.sender.send(Question { title: title.into(), text: text.into(), secret, reply }).ok()?;
        self.ctx.request_repaint();
        answer.recv().ok().flatten()
    }
}

/// Context given to a task: progress, cancellation, pause, questions.
pub struct TaskContext {
    pub callback: Callback,
    pub cancel: Flag,
    pub pause: Flag,
    pub asker: Asker,
}

/// Runs a long operation in a thread and relays its events to the UI.
pub struct TaskRunner {
    events: Option<Receiver<TaskEvent>>,
    questions: Option<Receiver<Question>>,
    pub cancel: Flag,
    pub pause: Flag,
    running: Arc<Flag>,
    pub pending_question: Option<Question>,
}

impl Default for TaskRunner {
    fn default() -> Self {
        Self { events: None, questions: None, cancel: Flag::new(), pause: Flag::new(), running: Arc::new(Flag::new()),
               pending_question: None }
    }
}

impl TaskRunner {
    pub fn busy(&self) -> bool {
        self.running.is_set() || self.events.is_some()
    }

    /// func(context) -> JSON result, run off the UI thread. false if a task is already running.
    pub fn run<F>(&mut self, ctx: &egui::Context, name: &str, func: F) -> bool
    where
        F: FnOnce(TaskContext) -> Result<Value> + Send + 'static,
    {
        if self.busy() {
            return false;
        }
        self.cancel.clear();
        self.pause.clear();
        let (sender, receiver) = mpsc::channel();
        let (question_sender, questions) = mpsc::channel();
        self.events = Some(receiver);
        self.questions = Some(questions);
        let running = self.running.clone();
        running.set();
        let progress_sender = sender.clone();
        let repaint = ctx.clone();
        let callback: Callback = Arc::new(move |phase, current, total, message| {
            let _ = progress_sender.send(TaskEvent::Progress {
                phase: phase.into(), current, total, message: message.into(),
            });
            repaint.request_repaint();
        });
        let context = TaskContext {
            callback,
            cancel: self.cancel.clone(),
            pause: self.pause.clone(),
            asker: Asker { sender: question_sender, ctx: ctx.clone() },
        };
        let name = name.to_string();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new().name("cleanroom-task".into()).spawn(move || {
            log::info!("Start: {name} (memory {} MB)", util::memory_mb());
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| func(context)));
            let event = match outcome {
                Ok(Ok(value)) => {
                    log::info!("End: {name} (memory {} MB)", util::memory_mb());
                    TaskEvent::Done(value)
                }
                Ok(Err(error)) if util::is_cancelled(&error) => {
                    log::info!("Cancelled: {name}");
                    TaskEvent::Cancelled(error.to_string())
                }
                Ok(Err(error)) => {
                    log::error!("Failed: {name}: {error:#}");
                    TaskEvent::Error(format!("{error:#}"))
                }
                Err(_) => TaskEvent::Error("internal error (see the log)".into()),
            };
            util::release_memory();
            let _ = sender.send(event);
            running.clear();
            repaint.request_repaint();
        });
        if spawned.is_err() {
            self.running.clear();
            self.events = None;
            return false;
        }
        true
    }

    /// Events received since the last call (call every frame).
    pub fn poll(&mut self) -> Vec<TaskEvent> {
        let mut events = Vec::new();
        if self.pending_question.is_none() {
            if let Some(questions) = &self.questions {
                if let Ok(question) = questions.try_recv() {
                    self.pending_question = Some(question);
                }
            }
        }
        let Some(receiver) = &self.events else { return events };
        let mut finished = false;
        while let Ok(event) = receiver.try_recv() {
            finished |= !matches!(event, TaskEvent::Progress { .. });
            events.push(event);
        }
        if finished {
            self.events = None;
            self.questions = None;
        }
        events
    }

    /// Shows the pending question (password...); call every frame.
    pub fn show_question(&mut self, ctx: &egui::Context, buffer: &mut String) {
        let Some(question) = &self.pending_question else { return };
        let mut answer: Option<Option<String>> = None;
        egui::Modal::new(egui::Id::new("task-question")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(&question.title);
            ui.label(&question.text);
            let field = ui.add(egui::TextEdit::singleline(buffer).password(question.secret).desired_width(f32::INFINITY));
            field.request_focus();
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if accent_button(ui, "OK").clicked() || enter {
                    answer = Some(Some(buffer.clone()));
                }
                if soft_button(ui, "Skip").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    answer = Some(None);
                }
            });
        });
        if let Some(answer) = answer {
            buffer.clear();
            if let Some(question) = self.pending_question.take() {
                question.answer(answer.filter(|a| !a.is_empty()));
            }
        }
    }
}

// --------------------------------------------------------------------------- progress log

/// Status, progress bar and log.
pub struct ProgressLog {
    pub status: String,
    pub color: Color32,
    pub fraction: f32,
    pub percent_text: String,
    pub lines: VecDeque<String>,
    phase: String,
    phase_start: Instant,
}

impl Default for ProgressLog {
    fn default() -> Self {
        Self { status: "Ready".into(), color: theme().text, fraction: 0.0, percent_text: String::new(),
               lines: VecDeque::new(), phase: String::new(), phase_start: Instant::now() }
    }
}

impl ProgressLog {
    pub fn append(&mut self, message: impl Into<String>) {
        self.lines.push_back(message.into());
        while self.lines.len() > 2000 {
            self.lines.pop_front();
        }
    }

    pub fn set_status(&mut self, text: impl Into<String>, color: Color32) {
        self.status = text.into();
        self.color = color;
    }

    pub fn remaining(seconds: f64) -> String {
        if seconds < 60.0 {
            "less than a minute".into()
        } else if seconds < 3600.0 {
            format!("~{} min", (seconds / 60.0).round())
        } else {
            format!("~{} h {:02}", (seconds / 3600.0) as u64, ((seconds % 3600.0) / 60.0).round() as u64)
        }
    }

    pub fn progress(&mut self, phase: &str, current: usize, total: usize, message: &str) -> u32 {
        let percent = (current * 100).checked_div(total).unwrap_or(0) as u32;
        if phase != self.phase || current <= 1 {
            self.phase = phase.into();
            self.phase_start = Instant::now();
        }
        let elapsed = self.phase_start.elapsed().as_secs_f64();
        let mut eta = String::new();
        if total > 0 && current > 5 && current < total && elapsed > 3.0 {
            eta = format!("  ·  {} left", Self::remaining(elapsed / current as f64 * (total - current) as f64));
        }
        self.fraction = percent as f32 / 100.0;
        self.percent_text = format!("{percent}%{eta}");
        self.set_status(message, theme().text);
        if current == 1 || current == total || current.is_multiple_of(25) {
            self.append(message);
        }
        percent
    }

    pub fn reset(&mut self) {
        self.fraction = 0.0;
        self.percent_text.clear();
    }

    pub fn finish(&mut self, text: impl Into<String>, color: Color32) {
        self.fraction = 1.0;
        self.percent_text = "100%".into();
        self.set_status(text, color);
    }

    pub fn errors(&mut self, errors: &[String], limit: usize) {
        for error in errors.iter().take(limit) {
            self.append(format!("⚠ {error}"));
        }
        if errors.len() > limit {
            self.append(format!("⚠ ... {} more warnings", errors.len() - limit));
        }
    }

    pub fn errors_from(&mut self, result: &Value) {
        let errors: Vec<String> = result["errors"].as_array().into_iter().flatten()
            .filter_map(|e| e.as_str().map(str::to_string)).collect();
        self.errors(&errors, 30);
    }

    pub fn show(&self, ui: &mut egui::Ui, log_height: f32) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&self.status).strong().size(16.0).color(self.color));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(&self.percent_text).color(theme().muted));
                });
            });
            ui.add(egui::ProgressBar::new(self.fraction).desired_height(8.0).fill(theme().accent));
            egui::Frame::new().fill(theme().log_bg).inner_margin(10.0).corner_radius(4.0).show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("progress-log")
                    .max_height(log_height)
                    .auto_shrink([false, true])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &self.lines {
                            ui.label(RichText::new(line).monospace().size(12.0).color(theme().muted));
                        }
                    });
            });
        });
    }
}

// --------------------------------------------------------------------------- dialogs

enum DialogKind {
    Message { error: bool },
    Confirm,
    Text { initial: String, multiline: bool },
    Date { can_write_exif: bool },
    Choice { options: Vec<String> },
}

struct Dialog {
    key: String,
    title: String,
    text: String,
    kind: DialogKind,
}

/// A dialog's answer, collected by the page with `Dialogs::take(key)`.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Ok,
    Yes,
    No,
    Text(String),
    /// (value, write EXIF)
    Date(String, bool),
    Choice(usize),
    Cancel,
}

/// Queue of modal dialogs. Pages ask a question with a key, then read the answer later.
#[derive(Default)]
pub struct Dialogs {
    queue: VecDeque<Dialog>,
    answers: HashMap<String, Answer>,
    buffer: String,
    flag: bool,
}

impl Dialogs {
    pub fn info(&mut self, title: &str, text: &str) {
        self.push("", title, text, DialogKind::Message { error: false });
    }

    pub fn error(&mut self, title: &str, text: &str) {
        self.push("", title, text, DialogKind::Message { error: true });
    }

    /// Yes/no question; answer Answer::Yes or Answer::No.
    pub fn confirm(&mut self, key: &str, title: &str, text: &str) {
        self.push(key, title, text, DialogKind::Confirm);
    }

    /// Text input; answer Answer::Text or Answer::Cancel.
    pub fn ask_text(&mut self, key: &str, title: &str, text: &str, initial: &str) {
        self.push(key, title, text, DialogKind::Text { initial: initial.into(), multiline: false });
    }

    pub fn ask_long_text(&mut self, key: &str, title: &str, text: &str, initial: &str) {
        self.push(key, title, text, DialogKind::Text { initial: initial.into(), multiline: true });
    }

    /// "Change date"; answer Answer::Date(value, write_exif) or Answer::Cancel.
    pub fn ask_date(&mut self, key: &str, initial: Option<&str>, can_write_exif: bool) {
        let initial: String = initial.map(str::to_string)
            .unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string()).chars().take(16).collect();
        self.push(key, "Change date", &initial, DialogKind::Date { can_write_exif });
    }

    /// Choice among several options; answer Answer::Choice(index) or Answer::Cancel.
    pub fn choose(&mut self, key: &str, title: &str, text: &str, options: &[&str]) {
        self.push(key, title, text, DialogKind::Choice { options: options.iter().map(|o| o.to_string()).collect() });
    }

    fn push(&mut self, key: &str, title: &str, text: &str, kind: DialogKind) {
        self.queue.push_back(Dialog { key: key.into(), title: title.into(), text: text.into(), kind });
    }

    /// Answer to dialog `key`, if it has been closed.
    pub fn take(&mut self, key: &str) -> Option<Answer> {
        self.answers.remove(key)
    }

    /// Removes a question still on screen (answered elsewhere, from a notification...).
    pub fn dismiss(&mut self, key: &str) {
        self.queue.retain(|d| d.key != key);
        self.answers.remove(key);
    }

    pub fn is_open(&self) -> bool {
        !self.queue.is_empty()
    }

    pub fn pending(&self, key: &str) -> bool {
        self.queue.iter().any(|d| d.key == key) || self.answers.contains_key(key)
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.queue.front() else { return };
        let t = theme();
        let mut result: Option<Answer> = None;
        if self.buffer.is_empty() && !self.flag {
            match &dialog.kind {
                DialogKind::Text { initial, .. } => self.buffer = initial.clone(),
                DialogKind::Date { .. } => self.buffer = dialog.text.clone(),
                _ => {}
            }
            self.flag = true;
        }
        let mut write_exif = false;
        egui::Modal::new(egui::Id::new(("dialog", self.queue.len(), &dialog.key, &dialog.title))).show(ctx, |ui| {
            ui.set_max_width(520.0);
            ui.label(RichText::new(&dialog.title).strong().size(17.0));
            ui.add_space(4.0);
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            let escape = ui.input(|i| i.key_pressed(egui::Key::Escape));
            match &dialog.kind {
                DialogKind::Message { error } => {
                    ui.label(RichText::new(&dialog.text).color(if *error { t.danger } else { t.text }));
                    ui.add_space(8.0);
                    if accent_button(ui, "OK").clicked() || enter || escape {
                        result = Some(Answer::Ok);
                    }
                }
                DialogKind::Confirm => {
                    ui.label(&dialog.text);
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        // Enter doesn't mean "Yes": a question may announce a deletion.
                        if accent_button(ui, "Yes").clicked() {
                            result = Some(Answer::Yes);
                        }
                        if soft_button(ui, "No").clicked() || escape {
                            result = Some(Answer::No);
                        }
                    });
                }
                DialogKind::Text { multiline, .. } => {
                    ui.label(&dialog.text);
                    let response = if *multiline {
                        ui.add(egui::TextEdit::multiline(&mut self.buffer).desired_width(480.0).desired_rows(4))
                    } else {
                        ui.add(egui::TextEdit::singleline(&mut self.buffer).desired_width(480.0))
                    };
                    if !response.has_focus() && !response.lost_focus() {
                        response.request_focus();
                    }
                    ui.horizontal(|ui| {
                        if accent_button(ui, "Save").clicked() || (enter && !*multiline) {
                            result = Some(Answer::Text(self.buffer.trim().to_string()));
                        }
                        if soft_button(ui, "Cancel").clicked() || escape {
                            result = Some(Answer::Cancel);
                        }
                    });
                }
                DialogKind::Date { can_write_exif } => {
                    ui.label(RichText::new("Date taken").strong());
                    ui.label(RichText::new("Format: YYYY-MM-DD or YYYY-MM-DD HH:MM").color(t.muted).small());
                    let response = ui.add(egui::TextEdit::singleline(&mut self.buffer).desired_width(260.0));
                    if !response.has_focus() && !response.lost_focus() {
                        response.request_focus();
                    }
                    if *can_write_exif {
                        let id = egui::Id::new("dialog-write-exif");
                        let mut value = ui.data(|d| d.get_temp::<bool>(id).unwrap_or(false));
                        ui.checkbox(&mut value, "Also write the date into the file (JPEG, no quality loss)");
                        ui.data_mut(|d| d.insert_temp(id, value));
                        write_exif = value;
                    }
                    ui.horizontal(|ui| {
                        if accent_button(ui, "Save").clicked() || enter {
                            result = Some(Answer::Date(self.buffer.trim().to_string(), write_exif));
                        }
                        if soft_button(ui, "Cancel").clicked() || escape {
                            result = Some(Answer::Cancel);
                        }
                    });
                }
                DialogKind::Choice { options } => {
                    ui.label(&dialog.text);
                    ui.add_space(6.0);
                    for (index, option) in options.iter().enumerate() {
                        if soft_button(ui, option).clicked() {
                            result = Some(Answer::Choice(index));
                        }
                    }
                    if soft_button(ui, "Cancel").clicked() || escape {
                        result = Some(Answer::Cancel);
                    }
                }
            }
        });
        if let Some(answer) = result {
            let dialog = self.queue.pop_front().unwrap();
            self.buffer.clear();
            self.flag = false;
            ctx.data_mut(|d| d.remove::<bool>(egui::Id::new("dialog-write-exif")));
            if !dialog.key.is_empty() {
                self.answers.insert(dialog.key, answer);
            }
        }
    }
}

// --------------------------------------------------------------------------- widgets

pub fn accent_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    accent_button_enabled(ui, true, text)
}

pub fn accent_button_enabled(ui: &mut egui::Ui, enabled: bool, text: &str) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(RichText::new(text).strong().color(on_accent())).fill(theme().accent)
        .corner_radius(RADIUS).min_size(egui::vec2(0.0, 36.0)))
}

pub fn soft_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    soft_button_enabled(ui, true, text)
}

pub fn soft_button_enabled(ui: &mut egui::Ui, enabled: bool, text: &str) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(text).fill(theme().panel_2).corner_radius(RADIUS)
        .min_size(egui::vec2(0.0, 36.0)))
}

pub fn danger_button(ui: &mut egui::Ui, enabled: bool, text: &str) -> egui::Response {
    let fill = if theme().dark { hex(0x4a2a30) } else { hex(0xf6d5d9) };
    ui.add_enabled(enabled, egui::Button::new(text).fill(fill).corner_radius(RADIUS).min_size(egui::vec2(0.0, 36.0)))
}

/// Page card: a rounded panel with a hairline edge and a soft shadow.
pub fn card<R>(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let t = theme();
    let response = egui::Frame::new()
        .fill(t.panel)
        .stroke(egui::Stroke::new(1.0_f32, t.panel_2))
        .inner_margin(egui::Margin::symmetric(24, 20))
        .corner_radius(CARD_RADIUS)
        .shadow(egui::epaint::Shadow { offset: [0, 4], blur: 16, spread: 0,
                                       color: Color32::from_black_alpha(if t.dark { 60 } else { 18 }) })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui)
        });
    ui.add_space(12.0);
    response.inner
}

pub fn card_title(ui: &mut egui::Ui, title: &str, subtitle: Option<&str>) {
    ui.label(RichText::new(title).strong().size(16.0));
    if let Some(subtitle) = subtitle {
        ui.label(RichText::new(subtitle).color(theme().muted).size(12.5));
        ui.add_space(6.0);
    }
}

pub fn page_header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.add_space(8.0);
    ui.label(RichText::new(title).strong().size(28.0));
    ui.label(RichText::new(subtitle).color(theme().muted));
    ui.add_space(14.0);
}

pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).color(theme().muted)
}

/// Picks a folder (system dialog).
pub fn pick_folder(title: &str, start: Option<&Path>) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(start) = start.filter(|p| p.is_dir()) {
        dialog = dialog.set_directory(start);
    }
    dialog.pick_folder()
}

pub fn pick_file(title: &str, filters: &[(&str, &[&str])]) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    for (name, extensions) in filters {
        dialog = dialog.add_filter(*name, extensions);
    }
    dialog.pick_file()
}

pub fn save_file(title: &str, name: &str, filters: &[(&str, &[&str])]) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(title).set_file_name(name);
    for (filter, extensions) in filters {
        dialog = dialog.add_filter(*filter, extensions);
    }
    dialog.save_file()
}

// --------------------------------------------------------------------------- thumbnails

pub use cleanroom_core::thumbnails::{thumbnail_file, THUMB_SIZE};

fn color_image(image: &image::RgbaImage) -> egui::ColorImage {
    egui::ColorImage::from_rgba_unmultiplied([image.width() as usize, image.height() as usize], image.as_raw())
}

enum ThumbState {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

/// Gallery thumbnails: loaded in the background, kept in memory (~600 at most).
/// Sensitive photos of the local library: shown obscured until revealed (absolute paths).
#[derive(Default)]
pub struct Sensitive {
    pub blurred: HashSet<PathBuf>,
    pub revealed: HashSet<PathBuf>,
}

impl Sensitive {
    pub fn hidden(&self, path: &Path) -> bool {
        self.blurred.contains(path) && !self.revealed.contains(path)
    }

    /// Reads which photos to blur from the catalogue (the detector's ratings and the Sensitive rule).
    pub fn load(library: &Path) -> HashSet<PathBuf> {
        cleanroom_core::catalog::sensitive_paths(library, 0.8).into_iter().map(|p| library.join(p)).collect()
    }
}

pub type SensitiveSet = Arc<std::sync::RwLock<Sensitive>>;

/// An egui image made unrecognisable.
pub fn obscure_color(image: &egui::ColorImage) -> egui::ColorImage {
    let [w, h] = image.size;
    match image::RgbaImage::from_raw(w as u32, h as u32, image.as_raw().to_vec()) {
        Some(rgba) => color_image(&imaging::obscure(&rgba)),
        None => image.clone(),
    }
}

pub struct Thumbnails {
    pub library: PathBuf,
    pub sensitive: SensitiveSet,
    states: HashMap<PathBuf, ThumbState>,
    order: VecDeque<PathBuf>,
    queue: Arc<Mutex<VecDeque<PathBuf>>>,
    results: Receiver<(PathBuf, Option<egui::ColorImage>)>,
    sender: Sender<(PathBuf, Option<egui::ColorImage>)>,
    workers: usize,
    started: usize,
    stop: Flag,
    ctx: egui::Context,
}

const THUMB_CACHE: usize = 600;

impl Thumbnails {
    pub fn new(ctx: &egui::Context, library: &Path) -> Self {
        let (sender, results) = mpsc::channel();
        Self {
            library: library.to_path_buf(), sensitive: SensitiveSet::default(), states: HashMap::new(), order: VecDeque::new(),
            queue: Arc::new(Mutex::new(VecDeque::new())), results, sender, workers: 3, started: 0,
            stop: Flag::new(), ctx: ctx.clone(),
        }
    }

    fn start_workers(&mut self) {
        while self.started < self.workers {
            self.started += 1;
            let (queue, sender, stop, library, ctx, sensitive) = (self.queue.clone(), self.sender.clone(), self.stop.clone(),
                                                                  self.library.clone(), self.ctx.clone(), self.sensitive.clone());
            let _ = std::thread::Builder::new().name("cleanroom-thumbs".into()).spawn(move || loop {
                if stop.is_set() {
                    break;
                }
                let next = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_back();
                let Some(path) = next else {
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    continue;
                };
                let image = std::panic::catch_unwind(|| {
                    let file = thumbnail_file(&library, &path)?;
                    let image = image::open(file).ok()?.to_rgba8();
                    let hidden = sensitive.read().map(|s| s.hidden(&path)).unwrap_or(false);
                    Some(color_image(&if hidden { imaging::obscure(&image) } else { image }))
                })
                .ok()
                .flatten();
                if sender.send((path, image)).is_err() {
                    break;
                }
                ctx.request_repaint();
            });
        }
    }

    /// The thumbnail's texture if it's ready; otherwise requests it (most recent requests first).
    pub fn get(&mut self, path: &Path) -> Option<egui::TextureHandle> {
        match self.states.get(path) {
            Some(ThumbState::Ready(texture)) => return Some(texture.clone()),
            Some(ThumbState::Loading) => {
                // Bump the request: the thumbnail is visible now.
                let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(index) = queue.iter().position(|p| p == path) {
                    let item = queue.remove(index).unwrap();
                    queue.push_back(item);
                }
                return None;
            }
            Some(ThumbState::Failed) => return None,
            None => {}
        }
        self.start_workers();
        self.states.insert(path.to_path_buf(), ThumbState::Loading);
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push_back(path.to_path_buf());
        None
    }

    pub fn failed(&self, path: &Path) -> bool {
        matches!(self.states.get(path), Some(ThumbState::Failed))
    }

    /// Stores finished thumbnails (call every frame).
    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok((path, image)) = self.results.try_recv() {
            let state = match image {
                Some(image) => ThumbState::Ready(ctx.load_texture(util::path_string(&path), image,
                                                                  egui::TextureOptions::LINEAR)),
                None => ThumbState::Failed,
            };
            self.states.insert(path.clone(), state);
            self.order.push_back(path);
        }
        while self.order.len() > THUMB_CACHE {
            if let Some(old) = self.order.pop_front() {
                self.states.remove(&old);
            }
        }
    }

    /// Drops pending requests (filter change: other thumbnails become visible).
    pub fn clear_queue(&mut self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        for path in queue.drain(..) {
            self.states.remove(&path);
        }
    }

    /// Forgets a thumbnail (file modified, rotated...).
    pub fn forget(&mut self, path: &Path) {
        self.states.remove(path);
        self.order.retain(|p| p != path);
    }

    pub fn shutdown(&self) {
        self.stop.set();
    }
}

impl Drop for Thumbnails {
    fn drop(&mut self) {
        self.stop.set();
    }
}

/// Full (upright) image scaled down for display, ready to become a texture.
pub fn load_display_image(path: &Path, max_side: u32) -> Option<egui::ColorImage> {
    let _slot = DECODE_SLOTS.acquire();
    let source_frame;
    let source: &Path = if media::is_video(path) {
        source_frame = tempfile::Builder::new().prefix("cleanroom-").suffix(".jpg").tempfile().ok()?;
        if !video::video_frame(path, source_frame.path(), 1280) {
            return None;
        }
        source_frame.path()
    } else {
        path
    };
    let orientation = if imaging::decoder_orients(source) { None }
                      else { imaging::read_exif(source).and_then(|e| e.orientation) };
    let decoded = imaging::decode(source, Some((max_side, max_side))).ok()?;
    let (w, h) = imaging::fit_size(decoded.width(), decoded.height(), max_side, max_side);
    let reduced = if (w, h) != (decoded.width(), decoded.height()) {
        decoded.resize(w, h, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    Some(color_image(&imaging::apply_orientation(reduced, orientation).to_rgba8()))
}

/// Loads a display image in the background.
#[derive(Default)]
pub struct ImageLoader {
    receiver: Option<Receiver<(PathBuf, Option<egui::ColorImage>)>>,
    pub path: Option<PathBuf>,
}

impl ImageLoader {
    pub fn request(&mut self, ctx: &egui::Context, path: &Path, max_side: u32) {
        if self.path.as_deref() == Some(path) {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        self.path = Some(path.to_path_buf());
        let (path, ctx) = (path.to_path_buf(), ctx.clone());
        std::thread::spawn(move || {
            let image = std::panic::catch_unwind(|| load_display_image(&path, max_side)).ok().flatten();
            let _ = sender.send((path, image));
            ctx.request_repaint();
        });
    }

    /// Some(result) exactly once, when the image is ready.
    pub fn poll(&mut self) -> Option<(PathBuf, Option<egui::ColorImage>)> {
        let result = self.receiver.as_ref()?.try_recv().ok()?;
        self.receiver = None;
        Some(result)
    }

    pub fn loading(&self) -> bool {
        self.receiver.is_some()
    }

    pub fn reset(&mut self) {
        self.receiver = None;
        self.path = None;
    }
}

// --------------------------------------------------------------------------- state shared between pages

/// Requests from a page to the main window, handled after drawing.
#[derive(Clone, Debug)]
pub enum AppRequest {
    ShowPage(usize),
    /// After an import, a cleanup or a reorganization: refreshes the affected views.
    LibraryChanged { review: bool },
    SetLibrary(PathBuf),
    /// Shows the main window (device detected, "Import now" button...).
    ShowWindow,
    Notify { title: String, message: String },
    /// Watch mode changed (for the tray icon).
    AutoChanged(bool),
    /// Opens the map of geotagged photos (Tools page).
    OpenMap,
}

/// What all pages share.
pub struct Shared {
    pub config: Config,
    pub library: Option<PathBuf>,
    pub dialogs: Dialogs,
    pub requests: Vec<AppRequest>,
    /// Archive passwords entered during the session (in memory only).
    pub zip_passwords: Arc<Mutex<Vec<String>>>,
    /// Status shown in the tray icon's tooltip: (text, busy).
    pub tray_status: Option<(String, bool)>,
    /// The window is shown (otherwise: hidden in the system tray or minimized).
    pub window_visible: bool,
}

impl Shared {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            library: None,
            dialogs: Dialogs::default(),
            requests: Vec::new(),
            zip_passwords: Arc::new(Mutex::new(Vec::new())),
            tray_status: None,
            window_visible: true,
        }
    }

    pub fn request(&mut self, request: AppRequest) {
        self.requests.push(request);
    }

    pub fn notify(&mut self, title: &str, message: &str) {
        self.requests.push(AppRequest::Notify { title: title.into(), message: message.into() });
    }

    pub fn set_tray_status(&mut self, text: impl Into<String>, busy: bool) {
        self.tray_status = Some((text.into(), busy));
    }
}

/// The selected paths of a list, without duplicates, in order.
pub fn unique_paths(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    paths.into_iter().filter(|p| seen.insert(p.clone())).collect()
}

pub fn log_dir() -> PathBuf {
    logging::log_dir()
}

/// Integer from a JSON report (0 if missing).
pub fn int(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

pub fn text_list(value: &Value, key: &str) -> Vec<String> {
    value.get(key).and_then(Value::as_array).into_iter().flatten()
        .filter_map(|v| v.as_str().map(str::to_string)).collect()
}

/// A sidebar entry: a rounded pill, tinted with the accent when selected, softly lit when hovered.
pub fn nav_pill(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let t = theme();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 40.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if selected {
            painter.rect_filled(rect, 12.0, t.accent.gamma_multiply(if t.dark { 0.18 } else { 0.12 }));
            let bar = egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 10.0), egui::vec2(3.0, rect.height() - 20.0));
            painter.rect_filled(bar, 2.0, t.accent);
        } else if response.hovered() {
            painter.rect_filled(rect, 12.0, t.panel_2);
        }
        let color = if selected { t.accent } else { t.text };
        let font = egui::FontId::proportional(15.0);
        painter.text(rect.left_center() + egui::vec2(14.0, 0.0), egui::Align2::LEFT_CENTER, label, font, color);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}
