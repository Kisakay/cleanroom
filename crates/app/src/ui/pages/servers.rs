//! "Servers" page: the Cleanroom servers this computer knows (the same list as `cleanroom remote`), which one is in
//! use, signing in (the computer is then enrolled with its own device key), and the chosen server's library and jobs.
//!
//! Network calls run on a short-lived thread each; answers come back through a channel and wake the window.

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use cleanroom_api::{Health, Job, JobKind, JobRequest, LibraryStats, Scope};
use cleanroom_client::keystore::KeyStore;
use cleanroom_client::{config_dir, probe, Client, Remote, Remotes};
use eframe::egui::{self, RichText};

use super::Page;
use crate::ui::common::{
    accent_button_enabled, card, card_title, danger_button, human_size, muted, page_header, soft_button_enabled, theme,
    Shared,
};

/// While the page is on screen, the server's state is refreshed at this pace.
const REFRESH_EVERY: Duration = Duration::from_secs(10);

/// What a signed-in computer may do on its own: everything but deleting and administration, which need a password.
const DEVICE_SCOPES: [Scope; 3] = [Scope::Read, Scope::Upload, Scope::Organise];

struct ServerState {
    health: Health,
    stats: LibraryStats,
    jobs: Vec<Job>,
}

enum Reply {
    Probed { name: String, url: String, result: Result<(Health, Option<String>), String> },
    SignedIn { name: String, result: Result<Remote, String> },
    Status { name: String, result: Result<ServerState, String> },
    Submitted { result: Result<Job, String> },
}

/// A server found but not saved yet, whose self-signed certificate must be confirmed.
struct PendingTrust {
    name: String,
    url: String,
    fingerprint: String,
    health: Health,
}

pub struct ServersPage {
    remotes: Remotes,
    load_error: Option<String>,
    sender: Sender<Reply>,
    receiver: Receiver<Reply>,
    ctx: Option<egui::Context>,
    working: usize,
    new_name: String,
    new_url: String,
    trust: Option<PendingTrust>,
    username: String,
    password: String,
    totp: String,
    needs_totp: bool,
    folder: String,
    state: Option<(String, ServerState)>,
    message: Option<(String, bool)>,
    shown: Option<Instant>,
    refreshed: Option<Instant>,
}

fn keys() -> KeyStore {
    KeyStore::from_env(&config_dir())
}

fn text(error: anyhow::Error) -> String {
    format!("{error:#}")
}

/// Name this computer is enrolled under.
fn device_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|h| h.trim().to_string()))
        .filter(|name| !name.is_empty())
        .map(|name| format!("{name} (desktop app)"))
        .unwrap_or_else(|| "Desktop app".into())
}

impl Default for ServersPage {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        let (remotes, load_error) = match Remotes::load(&config_dir()) {
            Ok(remotes) => (remotes, None),
            Err(error) => (Remotes::default(), Some(text(error))),
        };
        Self {
            remotes,
            load_error,
            sender,
            receiver,
            ctx: None,
            working: 0,
            new_name: String::new(),
            new_url: "https://".into(),
            trust: None,
            username: String::new(),
            password: String::new(),
            totp: String::new(),
            needs_totp: false,
            folder: String::new(),
            state: None,
            message: None,
            shown: None,
            refreshed: None,
        }
    }
}

impl ServersPage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `work` on its own thread with a small async runtime; its answer arrives in `tick`.
    fn spawn<F, Fut>(&mut self, work: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Reply>,
    {
        self.working += 1;
        let (sender, ctx) = (self.sender.clone(), self.ctx.clone());
        let _ = std::thread::Builder::new().name("cleanroom-remote".into()).spawn(move || {
            let reply = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(work()),
                Err(error) => Reply::Submitted { result: Err(error.to_string()) },
            };
            let _ = sender.send(reply);
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    fn save(&mut self) {
        if let Err(error) = self.remotes.save(&config_dir()) {
            self.message = Some((format!("Could not save the server list: {}", text(error)), true));
        }
    }

    fn active(&self) -> Option<(String, Remote)> {
        let name = self.remotes.active.clone()?;
        self.remotes.remotes.get(&name).cloned().map(|remote| (name, remote))
    }

    fn add(&mut self) {
        let (name, url) = (self.new_name.trim().to_string(), self.new_url.trim().trim_end_matches('/').to_string());
        if name.is_empty() || self.remotes.remotes.contains_key(&name) {
            self.message = Some(("Give the server a name that is not used yet.".into(), true));
            return;
        }
        self.message = Some((format!("Contacting {url}…"), false));
        self.spawn(move || async move {
            let result = probe(&url).await.map(|p| (p.health, p.fingerprint)).map_err(text);
            Reply::Probed { name, url, result }
        });
    }

    fn insert(&mut self, name: String, url: String, fingerprint: Option<String>, health: &Health) {
        self.remotes.remotes.insert(name.clone(), Remote { url, fingerprint, ..Remote::default() });
        if self.remotes.active.is_none() {
            self.remotes.active = Some(name.clone());
        }
        self.save();
        self.new_name.clear();
        self.new_url = "https://".into();
        self.message = Some((format!("Added {name} (Cleanroom {}, {} database). Sign in to use it.", health.version,
                                     health.database), false));
    }

    fn sign_in(&mut self) {
        let Some((name, remote)) = self.active() else { return };
        let (username, password) = (self.username.trim().to_string(), self.password.clone());
        let totp = Some(self.totp.trim().to_string()).filter(|code| !code.is_empty());
        self.message = Some((format!("Signing in to {name}…"), false));
        self.spawn(move || async move {
            let result = async {
                let mut client = Client::new(&name, remote, keys())?;
                let session = client.password_login(&username, &password, totp.as_deref()).await?;
                client.enroll(&session, &device_name(), &DEVICE_SCOPES).await
            }
            .await
            .map_err(text);
            Reply::SignedIn { name, result }
        });
    }

    fn sign_out(&mut self, name: &str) {
        if let Some(remote) = self.remotes.remotes.get(name).cloned() {
            if let Ok(client) = Client::new(name, remote.clone(), keys()) {
                client.forget_key();
            }
            self.remotes.remotes.insert(name.to_string(), Remote { device_id: None, username: None, ..remote });
            self.save();
            self.state = None;
            self.message = Some((format!("Signed out of {name}. Its owner can also revoke this computer from the \
                                          server's administration page."), false));
        }
    }

    fn remove(&mut self, name: &str) {
        if let Some(remote) = self.remotes.remotes.remove(name) {
            keys().forget(&cleanroom_client::key_account(name, &remote));
            if self.remotes.active.as_deref() == Some(name) {
                self.remotes.active = None;
                self.state = None;
            }
            self.save();
        }
    }

    fn refresh(&mut self) {
        let Some((name, remote)) = self.active() else { return };
        if remote.device_id.is_none() {
            return;
        }
        self.refreshed = Some(Instant::now());
        self.spawn(move || async move {
            let result = async {
                let client = Client::new(&name, remote, keys())?;
                let session = client.device_session().await?;
                let (health, stats, jobs) = (client.health().await?, client.stats(&session).await?, client.jobs(&session).await?);
                Ok(ServerState { health, stats, jobs })
            }
            .await
            .map_err(text);
            Reply::Status { name, result }
        });
    }

    fn submit(&mut self, kind: JobKind, source: Option<String>) {
        let Some((name, remote)) = self.active() else { return };
        let request = JobRequest { kind, source, sensitivity: None, priority: 0 };
        self.spawn(move || async move {
            let result = async {
                let client = Client::new(&name, remote, keys())?;
                let session = client.device_session().await?;
                client.submit(&session, &request).await
            }
            .await
            .map_err(text);
            Reply::Submitted { result }
        });
    }

    fn receive(&mut self, reply: Reply) {
        self.working = self.working.saturating_sub(1);
        match reply {
            Reply::Probed { name, url, result } => match result {
                Ok((health, Some(fingerprint))) => {
                    self.message = None;
                    self.trust = Some(PendingTrust { name, url, fingerprint, health });
                }
                Ok((health, None)) => self.insert(name, url, None, &health),
                Err(error) => self.message = Some((error, true)),
            },
            Reply::SignedIn { name, result } => match result {
                Ok(remote) => {
                    let user = remote.username.clone().unwrap_or_default();
                    self.remotes.remotes.insert(name.clone(), remote);
                    self.save();
                    self.password.clear();
                    self.totp.clear();
                    self.needs_totp = false;
                    self.message = Some((format!("Signed in to {name} as {user}; this computer is enrolled."), false));
                    self.refresh();
                }
                Err(error) => {
                    if error.contains("Two-factor code required") {
                        self.needs_totp = true;
                        self.message = Some(("Type the code from your authenticator app.".into(), false));
                    } else {
                        self.message = Some((error, true));
                    }
                }
            },
            Reply::Status { name, result } => match result {
                Ok(state) if self.remotes.active.as_deref() == Some(&name) => self.state = Some((name, state)),
                Ok(_) => {}
                Err(error) => self.message = Some((format!("{name}: {error}"), true)),
            },
            Reply::Submitted { result } => match result {
                Ok(job) => {
                    self.message = Some((format!("Job #{} queued on the server.", job.id), false));
                    self.refresh();
                }
                Err(error) => self.message = Some((error, true)),
            },
        }
    }

    // ------------------------------------------------------------------ drawing

    fn server_list(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            card_title(ui, "Servers", Some("The same list as the cleanroom remote command"));
            if self.remotes.remotes.is_empty() {
                ui.label(muted("No server yet. A server is started with cleanroomd; add it below."));
            }
            let mut chosen = None;
            let mut removed = None;
            for (name, remote) in &self.remotes.remotes {
                ui.horizontal(|ui| {
                    let active = self.remotes.active.as_deref() == Some(name.as_str());
                    if ui.radio(active, RichText::new(name).strong()).clicked() && !active {
                        chosen = Some(name.clone());
                    }
                    ui.label(muted(&remote.url));
                    ui.label(match &remote.username {
                        Some(user) => RichText::new(format!("as {user}")).color(theme().success),
                        None => muted("not signed in"),
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if danger_button(ui, true, "Remove").clicked() {
                            removed = Some(name.clone());
                        }
                    });
                });
            }
            if let Some(name) = chosen {
                self.remotes.active = Some(name);
                self.state = None;
                self.needs_totp = false;
                self.save();
                self.refresh();
            }
            if let Some(name) = removed {
                self.remove(&name);
            }
            ui.separator();
            ui.label(RichText::new("Add a server").strong());
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.new_name).hint_text("name, e.g. home").desired_width(120.0));
                ui.add(egui::TextEdit::singleline(&mut self.new_url).hint_text("https://server:8740").desired_width(240.0));
                let ready = self.trust.is_none() && !self.new_name.trim().is_empty() && self.new_url.len() > "https://".len();
                if accent_button_enabled(ui, ready, "Add").clicked() {
                    self.add();
                }
            });
            if let Some(pending) = &self.trust {
                let mut decision = None;
                ui.add_space(6.0);
                ui.label(format!("{} uses a self-signed certificate. Compare its fingerprint with the one the server \
                                  printed when it started:", pending.url));
                ui.label(RichText::new(&pending.fingerprint).monospace());
                ui.horizontal(|ui| {
                    if accent_button_enabled(ui, true, "They match: trust it").clicked() {
                        decision = Some(true);
                    }
                    if soft_button_enabled(ui, true, "Cancel").clicked() {
                        decision = Some(false);
                    }
                });
                if let Some(trusted) = decision {
                    let pending = self.trust.take().expect("shown above");
                    if trusted {
                        self.insert(pending.name, pending.url, Some(pending.fingerprint), &pending.health);
                    } else {
                        self.message = Some(("Not added.".into(), false));
                    }
                }
            }
        });
    }

    fn sign_in_form(&mut self, ui: &mut egui::Ui, name: &str) {
        card(ui, |ui| {
            card_title(ui, &format!("Sign in to {name}"), Some("Once, with your password: this computer then signs in \
                                                                  with its own key"));
            egui::Grid::new("remote-sign-in").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                ui.label("Username");
                ui.add(egui::TextEdit::singleline(&mut self.username).desired_width(220.0));
                ui.end_row();
                ui.label("Password");
                ui.add(egui::TextEdit::singleline(&mut self.password).password(true).desired_width(220.0));
                ui.end_row();
                if self.needs_totp {
                    ui.label("Two-factor code");
                    ui.add(egui::TextEdit::singleline(&mut self.totp).desired_width(100.0));
                    ui.end_row();
                }
            });
            let ready = self.working == 0 && !self.username.trim().is_empty() && !self.password.is_empty();
            if accent_button_enabled(ui, ready, "Sign in").clicked() {
                self.sign_in();
            }
        });
    }

    fn server_view(&mut self, ui: &mut egui::Ui, name: &str, remote: &Remote) {
        card(ui, |ui| {
            card_title(ui, name, Some(&remote.url));
            match self.state.as_ref().filter(|(shown, _)| shown == name) {
                None => {
                    ui.label(muted("Loading…"));
                }
                Some((_, state)) => {
                    let s = &state.stats;
                    ui.label(format!("Cleanroom {} · {} database", state.health.version, state.health.database));
                    ui.label(format!("{} photos, {} videos · {} · {} undated · {} albums · {} pairs to review",
                                     s.images, s.videos, human_size(s.bytes.max(0) as u64), s.undated, s.albums,
                                     s.pending_review));
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let idle = self.working == 0;
                if soft_button_enabled(ui, idle, "Refresh").clicked() {
                    self.refresh();
                }
                if soft_button_enabled(ui, idle, "Check integrity").clicked() {
                    self.submit(JobKind::Verify, None);
                }
                if soft_button_enabled(ui, idle, "Find near-duplicates").clicked() {
                    self.submit(JobKind::Scan, None);
                }
                if soft_button_enabled(ui, true, "Open the web dashboard").clicked() {
                    if let Err(error) = open::that(&remote.url) {
                        self.message = Some((error.to_string(), true));
                    }
                }
                if soft_button_enabled(ui, true, "Sign out").clicked() {
                    let name = name.to_string();
                    self.sign_out(&name);
                }
            });
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.folder)
                    .hint_text("folder on the server, e.g. /photos/to-sort").desired_width(320.0));
                let ready = self.working == 0 && self.folder.trim().starts_with('/');
                if accent_button_enabled(ui, ready, "Import on the server").clicked() {
                    let folder = self.folder.trim().to_string();
                    self.submit(JobKind::Import, Some(folder));
                }
            });
            ui.label(muted("Sources are kept: the server never deletes what it imports."));
        });
        if let Some((_, state)) = self.state.as_ref().filter(|(shown, _)| shown == name) {
            card(ui, |ui| {
                card_title(ui, "Recent jobs", None);
                if state.jobs.is_empty() {
                    ui.label(muted("None yet."));
                }
                egui::Grid::new("remote-jobs").num_columns(4).striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                    for job in state.jobs.iter().take(12) {
                        ui.label(format!("#{}", job.id));
                        ui.label(job.kind.as_str());
                        ui.label(format!("{:?}", job.state).to_lowercase());
                        ui.label(muted(job.source.clone().unwrap_or_default()));
                        ui.end_row();
                    }
                });
            });
        }
    }
}

impl Page for ServersPage {
    fn set_library(&mut self, ctx: &egui::Context, _shared: &mut Shared) {
        self.ctx = Some(ctx.clone());
    }

    fn tick(&mut self, ctx: &egui::Context, _shared: &mut Shared) {
        if self.ctx.is_none() {
            self.ctx = Some(ctx.clone());
        }
        while let Ok(reply) = self.receiver.try_recv() {
            self.receive(reply);
        }
        let visible = self.shown.is_some_and(|at| at.elapsed() < Duration::from_secs(2));
        let due = self.refreshed.is_none_or(|at| at.elapsed() > REFRESH_EVERY);
        if visible && due && self.working == 0 {
            self.refresh();
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, _shared: &mut Shared) {
        self.shown = Some(Instant::now());
        if self.ctx.is_none() {
            self.ctx = Some(ui.ctx().clone());
        }
        page_header(ui, "Servers", "Use a Cleanroom server: a library kept on another computer, reached safely.");
        if let Some(error) = &self.load_error {
            ui.colored_label(theme().danger, format!("The server list could not be read: {error}"));
        }
        if let Some((message, is_error)) = &self.message {
            ui.colored_label(if *is_error { theme().danger } else { theme().muted }, message);
        }
        ui.add_space(6.0);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            self.server_list(ui);
            ui.add_space(10.0);
            match self.active() {
                Some((name, remote)) if remote.device_id.is_some() => self.server_view(ui, &name, &remote),
                Some((name, _)) => self.sign_in_form(ui, &name),
                None => {}
            }
        });
    }

    fn busy(&self) -> bool {
        false
    }

    fn cancel(&self) {}
}
