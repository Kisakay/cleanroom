//! Cleanroom's main window: navigation, system tray, devices, scheduled jobs.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDateTime};
use eframe::egui::{self, RichText};

use super::common::{self, theme, AppRequest, Answer, Config, Shared};
use super::gallery::Gallery;
use super::pages::{Cleanup, Importer, Page, RemotePage, ReviewPage, ServersPage, StoragePage, ToolsPage};
use super::tray::{self, InstanceServer, Tray, TrayEvent};
use cleanroom_core::catalog::{find_dcim, mount_candidates, mount_phones};
use cleanroom_core::util::{self, Flag};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// A mount without DCIM is rescanned at this interval (a phone that hasn't allowed file transfer yet).
const EMPTY_MOUNT_RESCAN: Duration = Duration::from_secs(30);

/// Device scan: current mounts, and the DCIM folders found on those that needed (re)scanning.
struct DeviceScan {
    mounts: Vec<PathBuf>,
    scanned: Vec<(PathBuf, Vec<PathBuf>)>,
}
const PAGES: [&str; 7] = ["🖼  Gallery", "➕  Import", "🗐  Deduplicate", "💾  Storage", "⚙  Tools", "🌐  Servers", "☁  Remote"];

pub struct Cleanroom {
    shared: Shared,
    page: usize,
    gallery: Gallery,
    importer: Importer,
    review: ReviewPage,
    storage: StoragePage,
    tools: ToolsPage,
    servers: ServersPage,
    remote: RemotePage,
    tray: Tray,
    instance: Option<InstanceServer>,
    visible: bool,
    hidden_flag: Arc<Flag>,
    close_to_tray: bool,
    devices_seen: std::collections::HashSet<PathBuf>,
    /// DCIM search result per mount point, and when it was obtained.
    mount_cache: std::collections::HashMap<PathBuf, (Vec<PathBuf>, Instant)>,
    device_scan: Option<Receiver<DeviceScan>>,
    next_device_scan: Instant,
    next_schedule: Instant,
    first_frame: bool,
    first_setup_pending: bool,
    minimized_start: bool,
    started: Instant,
    pending_device: Option<PathBuf>,
    /// Answers given from the "Device detected" notification: (DCIM, import?).
    device_answers: (mpsc::Sender<(PathBuf, bool)>, Receiver<(PathBuf, bool)>),
}

impl Cleanroom {
    pub fn new(cc: &eframe::CreationContext<'_>, minimized: bool) -> Self {
        common::apply_style(&cc.egui_ctx);
        let config = Config::load();
        let close_to_tray = config.flag("close_to_tray", true);
        let mut shared = Shared::new(config);
        let page = shared.config.get_or("page", "0").parse::<usize>().ok().filter(|p| *p < PAGES.len()).unwrap_or(0);
        let importer = Importer::new(&mut shared);
        let mut tray = Tray::new();
        let ctx = cc.egui_ctx.clone();
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
        tray.start(importer.auto_enabled(), repaint.clone());
        let sender = tray.sender();
        let wake = repaint.clone();
        let instance = InstanceServer::start(move || {
            let _ = sender.send(TrayEvent::Open);
            wake();
        });
        let hidden_flag = Arc::new(Flag::new());
        {
            // While the window is hidden, keep requesting frames: watching, tray icon, timers.
            let (flag, ctx) = (hidden_flag.clone(), cc.egui_ctx.clone());
            let _ = std::thread::Builder::new().name("cleanroom-keepalive".into()).spawn(move || loop {
                std::thread::sleep(Duration::from_secs(1));
                if flag.is_set() {
                    ctx.request_repaint();
                }
            });
        }
        let mut app = Self {
            shared,
            page,
            gallery: Gallery::new(),
            importer,
            review: ReviewPage::new(),
            storage: StoragePage::new(),
            tools: ToolsPage::new(),
            servers: ServersPage::new(),
            remote: RemotePage::new(),
            tray,
            instance,
            visible: true,
            hidden_flag,
            close_to_tray,
            devices_seen: Default::default(),
            mount_cache: Default::default(),
            device_scan: None,
            next_device_scan: Instant::now() + Duration::from_secs(4),
            next_schedule: Instant::now() + Duration::from_secs(60),
            first_frame: true,
            first_setup_pending: false,
            minimized_start: minimized,
            started: Instant::now(),
            pending_device: None,
            device_answers: mpsc::channel(),
        };
        let configured = app.shared.config.get("library");
        if !configured.is_empty() && Path::new(&configured).is_dir() {
            app.set_library(&cc.egui_ctx, PathBuf::from(configured));
        } else {
            app.first_setup_pending = true;
        }
        app
    }

    fn pages_mut(&mut self) -> [&mut dyn Page; 7] {
        [&mut self.gallery, &mut self.importer, &mut self.review, &mut self.storage, &mut self.tools, &mut self.servers,
         &mut self.remote]
    }

    fn show_page(&mut self, index: usize) {
        self.page = index.min(PAGES.len() - 1);
        self.shared.config.set("page", self.page);
        if self.page == 2 && self.shared.library.is_some() {
            self.review.reload(&mut self.shared);
        }
        if self.page == 3 && self.shared.library.is_some() {
            self.storage.on_show(&mut self.shared);
        }
    }

    // ------------------------------------------------------------------ library

    fn set_library(&mut self, ctx: &egui::Context, path: PathBuf) {
        let path = util::resolve(&path);
        // A library created by PhotoClair is upgraded before its folders are checked.
        if let Err(error) = cleanroom_core::migrate::library(&path) {
            self.shared.dialogs.error("Library", &format!("Could not upgrade the library: {error:#}"));
            return;
        }
        let created = std::fs::create_dir_all(&path).and_then(|_| {
            for name in ["inbox", "dedup", "duplicates", ".cleanroom"] {
                let folder = path.join(name);
                if !folder.exists() {
                    std::fs::create_dir(&folder)?;
                }
            }
            Ok(())
        });
        if let Err(error) = created {
            self.shared.dialogs.error("Library", &format!("This folder can't be used: {error}"));
            return;
        }
        self.shared.library = Some(path.clone());
        self.shared.config.set("library", util::path_string(&path));
        let shared = &mut self.shared;
        for page in [&mut self.importer as &mut dyn Page, &mut self.gallery, &mut self.review, &mut self.storage,
                     &mut self.tools, &mut self.servers, &mut self.remote] {
            page.set_library(ctx, shared);
        }
    }

    fn library_changed(&mut self, review: bool) {
        self.gallery.refresh(&mut self.shared);
        if review && self.page == 2 {
            self.review.reload(&mut self.shared);
        }
    }

    fn first_setup(&mut self, ctx: &egui::Context) {
        self.show_window(ctx);
        self.shared.dialogs.confirm(
            "first-setup",
            "Welcome to Cleanroom",
            "Choose a main folder for your photo library.\n\nCleanroom will create these folders in it:\n\
             • inbox\n• dedup\n• duplicates\n\nChoose the folder now?",
        );
    }

    // ------------------------------------------------------------------ scheduled jobs

    fn due(&self, key: &str, period: chrono::Duration) -> bool {
        match NaiveDateTime::parse_from_str(&self.shared.config.get(key), "%Y-%m-%dT%H:%M:%S") {
            Ok(last) => Local::now().naive_local() - last >= period,
            Err(_) => true,
        }
    }

    /// Every 30 min: daily backup, daily rolling integrity check, low disk space alert.
    fn scheduler(&mut self, ctx: &egui::Context) {
        let idle = self.shared.library.is_some() && !self.importer.busy() && !self.tools.busy();
        let now = util::now();
        if idle && self.shared.config.get("auto_backup") == "1" && self.tools.has_backup_target(&self.shared)
            && self.due("last_auto_backup", chrono::Duration::days(1))
        {
            self.shared.config.set("last_auto_backup", &now);
            self.tools.backup(ctx, &mut self.shared, true);
        } else if idle && self.shared.config.get("auto_verify") == "1"
            && self.due("last_auto_verify", chrono::Duration::days(1))
        {
            self.shared.config.set("last_auto_verify", &now);
            // One thirtieth of the library per day, instead of rereading everything at once every week.
            self.tools.verify_rolling(ctx, &mut self.shared);
        }
        if let Some(library) = self.shared.library.clone() {
            if self.shared.config.get_or("disk_alert", "1") == "1" && self.due("last_disk_alert", chrono::Duration::days(1)) {
                let usage = util::disk_usage(&library);
                if usage.total > 0 && (usage.free as f64) < (5e9f64).max(usage.total as f64 * 0.05) {
                    self.shared.config.set("last_disk_alert", &now);
                    self.tray.notify("Disk almost full", &format!(
                        "{:.1} GB left. Open Storage to free up space.", usage.free as f64 / 1e9));
                }
            }
        }
    }

    // ------------------------------------------------------------------ devices

    fn watch_devices(&mut self, ctx: &egui::Context) {
        if let Some(receiver) = &self.device_scan {
            if let Ok(scan) = receiver.try_recv() {
                self.device_scan = None;
                let now = Instant::now();
                self.mount_cache.retain(|mount, _| scan.mounts.contains(mount)); // unplugged devices
                for (mount, found) in scan.scanned {
                    self.mount_cache.insert(mount, (found, now));
                }
                let found = self.mount_cache.values().flat_map(|(found, _)| found.iter().cloned()).collect();
                self.handle_devices(ctx, found);
            }
        }
        let enabled = self.shared.config.get_or("devices", "1") == "1" && self.shared.library.is_some();
        if enabled && self.device_scan.is_none() && Instant::now() >= self.next_device_scan {
            self.next_device_scan = Instant::now() + Duration::from_secs(5);
            // Phones (MTP) can be slow to respond: the scan runs off the UI thread.
            // Only new mounts, or mounts still without DCIM after 30 s, are scanned: a plugged-in phone
            // isn't reread every 5 s.
            let (sender, receiver) = mpsc::channel();
            self.device_scan = Some(receiver);
            let known: Vec<(PathBuf, bool)> = self.mount_cache.iter()
                .map(|(mount, (found, at))| (mount.clone(), !found.is_empty() || at.elapsed() < EMPTY_MOUNT_RESCAN))
                .collect();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                // A phone plugged in is not always mounted by the desktop: mount it, as a file manager would.
                mount_phones();
                let mounts = mount_candidates();
                let scanned = mounts.iter()
                    .filter(|mount| !known.iter().any(|(known, fresh)| known == *mount && *fresh))
                    .map(|mount| (mount.clone(), find_dcim(Some(vec![mount.clone()]), 2)))
                    .collect();
                let _ = sender.send(DeviceScan { mounts, scanned });
                ctx.request_repaint();
            });
        }
    }

    fn handle_devices(&mut self, ctx: &egui::Context, found: Vec<PathBuf>) {
        let current: std::collections::HashSet<PathBuf> = found.into_iter().collect();
        self.devices_seen.retain(|d| current.contains(d)); // an unplugged device can be offered again
        let mut fresh: Vec<PathBuf> = current.difference(&self.devices_seen).cloned().collect();
        fresh.sort();
        for dcim in fresh {
            if self.importer.busy() || self.pending_device.is_some() {
                return; // ask again on the next pass
            }
            self.devices_seen.insert(dcim.clone());
            let device = dcim.parent().map(util::file_name).filter(|n| !n.is_empty())
                .unwrap_or_else(|| util::path_string(&dcim));
            let clear = self.shared.config.flag("device_clear", false);
            let message = format!("Photos found on \"{device}\". Import them into the library?{}",
                                  if clear { " They will then be deleted from the device." } else { "" });
            let (sender, wake, answered) = (self.device_answers.0.clone(), ctx.clone(), dcim.clone());
            let with_buttons = tray::notify_with_actions("Device detected", &message,
                &[("import", "Import"), ("ignore", "Ignore")], move |action| {
                    if let Some(action) = action {
                        let _ = sender.send((answered, action != "ignore"));
                        wake.request_repaint();
                    }
                });
            if !with_buttons {
                self.tray.notify("Device detected", &format!("Photos found on \"{device}\""));
            }
            self.show_window(ctx);
            let note = if self.shared.config.flag("device_clear", false) {
                "(imported and verified media will then be deleted from the device)"
            } else {
                "(nothing is deleted from the device)"
            };
            self.shared.dialogs.confirm("device-import", "Device detected", &format!(
                "Photos were found on \"{device}\":\n{}\n\nImport them into the library?\n{note}",
                dcim.display()));
            self.pending_device = Some(dcim);
        }
    }

    // ------------------------------------------------------------------ window and system tray

    fn is_wayland() -> bool {
        cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some()
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.visible = true;
        self.shared.window_visible = true;
        self.hidden_flag.clear();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        self.remember_geometry(ctx);
        self.visible = false;
        self.hidden_flag.set();
        self.shared.window_visible = false;
        if Self::is_wayland() {
            // Wayland doesn't allow hiding a window: minimize it instead.
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        if self.shared.config.get("tray_hint") != "1" {
            self.shared.config.set("tray_hint", "1");
            self.tray.notify("Cleanroom is still running", "Watching continues in the background. Click the \
                                                        Cleanroom icon to reopen or quit.");
        }
    }

    fn remember_geometry(&mut self, ctx: &egui::Context) {
        let rect = ctx.input(|i| i.viewport().inner_rect);
        if let Some(rect) = rect {
            if rect.width() > 200.0 && rect.height() > 200.0 {
                self.shared.config.set("geometry", format!("{}x{}", rect.width().round(), rect.height().round()));
            }
        }
    }

    fn busy_runners(&self) -> usize {
        [self.gallery.busy(), self.importer.busy(), self.review.busy(), self.storage.busy(), self.tools.busy()]
            .iter()
            .filter(|b| **b)
            .count()
    }

    /// Really quits Cleanroom, even while a task is running.
    ///
    /// An interrupted import resumes cleanly on the next launch (atomic copies, "planned" rows).
    /// The question is only asked when the window is visible and the close button was used.
    fn quit_app(&mut self, ctx: &egui::Context, ask: bool) {
        let busy = self.busy_runners();
        if busy > 0 && ask && self.visible {
            self.shared.dialogs.confirm("quit", "Task in progress",
                "A task is running. Quitting now will interrupt it; an import will resume cleanly on the \
                 next launch.\n\nQuit anyway?");
            return;
        }
        self.force_quit(ctx, busy);
    }

    fn force_quit(&mut self, ctx: &egui::Context, busy: usize) {
        for page in self.pages_mut() {
            page.cancel();
        }
        if self.visible {
            self.remember_geometry(ctx);
        }
        log::info!("Quit requested ({busy} task(s) interrupted)");
        self.tray.stop();
        if let Some(instance) = &self.instance {
            instance.stop();
        }
        self.gallery.shutdown();
        log::logger().flush();
        // Worker threads (hashing a multi-GB video...) must not keep the process, and therefore the
        // instance lock, alive once the window is closed.
        std::process::exit(0);
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        self.tray.pump();
        while let Ok(event) = self.tray.events.try_recv() {
            match event {
                TrayEvent::Open => self.show_window(ctx),
                TrayEvent::Import => {
                    let automatic = !self.visible;
                    self.importer.start(ctx, &mut self.shared, None, Cleanup::Settings, automatic);
                }
                TrayEvent::Auto => {
                    let enabled = !self.importer.auto_enabled();
                    self.importer.set_auto(&mut self.shared, enabled);
                    self.tray.set_auto(enabled);
                }
                TrayEvent::Quit => {
                    // "Quit" from the menu: quit without asking
                    self.force_quit(ctx, self.busy_runners());
                }
            }
        }
    }

    fn handle_answers(&mut self, ctx: &egui::Context) {
        if let Some(answer) = self.shared.dialogs.take("first-setup") {
            if answer == Answer::Yes {
                if let Some(selected) = common::pick_folder("Choose the main photo library folder", None) {
                    self.set_library(ctx, selected);
                    self.show_page(1);
                    self.importer.log_status("Folders created: drop your media into inbox", theme().success);
                }
            }
        }
        if let Some(answer) = self.shared.dialogs.take("quit") {
            if answer == Answer::Yes {
                self.force_quit(ctx, self.busy_runners());
            }
        }
        // Answer from the notification: the same question, still open in the window, is dismissed.
        let mut answer = self.shared.dialogs.take("device-import");
        while let Ok((dcim, import)) = self.device_answers.1.try_recv() {
            if self.pending_device.as_ref() == Some(&dcim) {
                self.shared.dialogs.dismiss("device-import");
                answer = Some(if import { Answer::Yes } else { Answer::No });
            }
        }
        if let Some(answer) = answer {
            if let Some(dcim) = self.pending_device.take() {
                if answer == Answer::Yes {
                    let cleanup = if self.shared.config.flag("device_clear", false) { Cleanup::Device }
                                  else { Cleanup::Keep };
                    self.show_page(1);
                    self.importer.start(ctx, &mut self.shared, Some(dcim), cleanup, false);
                }
            }
        }
    }

    fn handle_requests(&mut self, ctx: &egui::Context) {
        let requests = std::mem::take(&mut self.shared.requests);
        for request in requests {
            match request {
                AppRequest::ShowPage(index) => self.show_page(index),
                AppRequest::LibraryChanged { review } => self.library_changed(review),
                AppRequest::SetLibrary(path) => self.set_library(ctx, path),
                AppRequest::ShowWindow => self.show_window(ctx),
                AppRequest::Notify { title, message } => self.tray.notify(&title, &message),
                AppRequest::AutoChanged(enabled) => self.tray.set_auto(enabled),
                AppRequest::OpenMap => self.gallery.open_map(ctx, &mut self.shared),
            }
        }
        if let Some((text, busy)) = self.shared.tray_status.take() {
            self.tray.set_status(&text, busy);
        }
    }

    fn navigation(&mut self, ctx: &egui::Context) {
        let t = theme();
        egui::SidePanel::left("navigation")
            .exact_width(210.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(t.panel).inner_margin(egui::Margin::symmetric(14, 20)))
            .show(ctx, |ui| {
                ui.label(RichText::new("Cleanroom").strong().size(24.0));
                ui.label(RichText::new("LOCAL PHOTOS").strong().size(10.0).color(t.accent));
                ui.add_space(14.0);
                for (index, label) in PAGES.iter().enumerate() {
                    let selected = index == self.page;
                    let text = RichText::new(*label).size(15.0).color(if selected { t.accent } else { t.text });
                    let button = egui::Button::new(text)
                        .fill(if selected { t.panel_2 } else { t.panel })
                        .min_size(egui::vec2(ui.available_width(), 42.0))
                        .stroke(egui::Stroke::NONE);
                    if ui.add(button).clicked() {
                        self.show_page(index);
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.label(common::muted(format!("Version {VERSION}\nNothing is deleted unless you ask")).size(11.0));
                    ui.add_space(6.0);
                    if ui.checkbox(&mut self.close_to_tray, RichText::new("Close to system tray").size(11.5))
                        .changed()
                    {
                        self.shared.config.set_flag("close_to_tray", self.close_to_tray);
                    }
                });
            });
    }
}

impl eframe::App for Cleanroom {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.first_frame {
            self.first_frame = false;
            if self.minimized_start && !self.first_setup_pending {
                self.hide_window(ctx);
            }
        }
        // Without a working system tray, don't stay invisible.
        if !self.visible && !self.tray.ready.is_set() && self.started.elapsed() > Duration::from_secs(5) {
            self.show_window(ctx);
        }
        if self.first_setup_pending && self.started.elapsed() > Duration::from_millis(350) {
            self.first_setup_pending = false;
            self.first_setup(ctx);
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.tray.ready.is_set() && self.close_to_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.hide_window(ctx);
            } else if self.busy_runners() > 0 {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.quit_app(ctx, true);
            } else {
                self.force_quit(ctx, 0);
            }
        }
        self.poll_tray(ctx);
        self.watch_devices(ctx);
        if Instant::now() >= self.next_schedule {
            self.next_schedule = Instant::now() + Duration::from_secs(30 * 60);
            self.scheduler(ctx);
        }
        {
            let shared = &mut self.shared;
            for page in [&mut self.gallery as &mut dyn Page, &mut self.importer, &mut self.review, &mut self.storage,
                         &mut self.tools, &mut self.servers, &mut self.remote] {
                page.tick(ctx, shared);
            }
        }
        // Window hidden or minimized (system tray): timers keep running, but the UI (gallery,
        // thumbnails...) isn't redrawn for nothing.
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        if (!self.visible && !Self::is_wayland()) || minimized {
            self.handle_answers(ctx);
            self.handle_requests(ctx);
            ctx.request_repaint_after(Duration::from_secs(1));
            return;
        }
        self.navigation(ctx);
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme().bg).inner_margin(egui::Margin::symmetric(22, 16)))
            .show(ctx, |ui| {
                let shared = &mut self.shared;
                match self.page {
                    0 => self.gallery.show(ui, shared),
                    1 => self.importer.show(ui, shared),
                    2 => self.review.show(ui, shared),
                    3 => self.storage.show(ui, shared),
                    4 => self.tools.show(ui, shared),
                    5 => self.servers.show(ui, shared),
                    _ => self.remote.show(ui, shared),
                }
            });
        self.shared.dialogs.show(ctx);
        self.handle_answers(ctx);
        self.handle_requests(ctx);
        // Timers (watching, devices) keep advancing even without interaction.
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

/// Starts the graphical interface.
pub fn run(minimized: bool) -> eframe::Result<()> {
    let config = Config::load();
    let (width, height) = config
        .get("geometry")
        .split(['x', '+'])
        .take(2)
        .map(|v| v.parse::<f32>().ok())
        .collect::<Option<Vec<f32>>>()
        .filter(|v| v.len() == 2 && v[0] >= 1000.0 && v[1] >= 660.0)
        .map(|v| (v[0], v[1]))
        .unwrap_or((1320.0, 840.0));
    let icon = tray::tray_image(false, 64);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("Cleanroom {VERSION}"))
            .with_app_id("cleanroom")
            .with_inner_size([width, height])
            .with_min_inner_size([1000.0, 660.0])
            .with_icon(egui::IconData { rgba: icon.into_raw(), width: 64, height: 64 }),
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native("Cleanroom", options, Box::new(move |cc| Ok(Box::new(Cleanroom::new(cc, minimized)))))
}
