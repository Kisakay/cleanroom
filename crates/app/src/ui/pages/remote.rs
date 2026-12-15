//! "Remote" page: the library of the server in use (chosen on the Servers page), browsed from the desktop: timeline,
//! AI search, content filters, albums and people, with a viewer that marks favourites and ratings.
//!
//! Network calls and image decoding run on a worker thread with its own async runtime; the window only receives
//! decoded pictures. Thumbnails are requested for the rows on screen only, and the next page of the timeline loads
//! as it is scrolled to.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use cleanroom_api::{Album, LabelCount, MediaItem, MediaPage, Person, SearchResults, SessionToken};
use cleanroom_client::keystore::KeyStore;
use cleanroom_client::{config_dir, Client, Remotes};
use eframe::egui::{self, RichText};

use super::Page;
use crate::ui::common::{card, muted, page_header, soft_button_enabled, theme, Shared};

const PAGE: i64 = 240;
const CELL: egui::Vec2 = egui::vec2(168.0, 126.0);
/// Thumbnails kept in memory before the oldest are dropped.
const MAX_TEXTURES: usize = 3000;

/// What the grid shows.
#[derive(Clone, Debug, PartialEq)]
enum View {
    Timeline,
    Favourites,
    Search(String),
    Label(String, String),
    Similar(String),
    Album(i64, String),
    Person(i64, String),
    Albums,
    People,
}

impl View {
    fn title(&self) -> String {
        match self {
            View::Timeline => "All photos".into(),
            View::Favourites => "Favourites".into(),
            View::Search(text) => format!("“{text}”"),
            View::Label(_, name) => name.clone(),
            View::Similar(_) => "More like this".into(),
            View::Album(_, name) => format!("Album: {name}"),
            View::Person(_, name) => name.clone(),
            View::Albums => "Albums".into(),
            View::People => "People".into(),
        }
    }

    fn pages(&self) -> bool {
        matches!(self, View::Timeline | View::Favourites | View::Album(..) | View::Person(..))
    }
}

enum Command {
    Connect,
    Load { view: View, offset: i64, generation: u64 },
    Lists,
    /// A thumbnail, obscured when `true` (a sensitive photo not revealed).
    Thumbnail(String, bool),
    Face(i64),
    Preview(String, bool),
    Mark { path: String, favorite: Option<bool>, rating: Option<i64> },
    /// Who is in a photo.
    Details(String),
    /// Adds a photo to an album, or (`album: None`) to a new album called `name`.
    AddToAlbum { album: Option<i64>, name: String, path: String },
    Unlock { id: i64, name: String, password: String },
}

enum Reply {
    Connected(Result<String, String>),
    Items { generation: u64, items: Vec<MediaItem>, total: i64, replace: bool },
    Lists { labels: Vec<LabelCount>, albums: Vec<Album>, people: Vec<Person>, blurred: HashSet<String> },
    Thumbnail(String, Option<egui::ColorImage>),
    Face(i64, Option<egui::ColorImage>),
    Preview(String, Option<egui::ColorImage>),
    Marked(MediaItem),
    People(String, Vec<String>),
    Done(String),
    Unlocked(i64, String),
    Failed(String),
}

/// A path or name for a query string.
fn encode(value: &str) -> String {
    value.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

fn decode(bytes: &[u8]) -> Option<egui::ColorImage> {
    decode_obscured(bytes, false)
}

/// Decodes a picture, made unrecognisable when `obscure` (the same way the server blurs).
fn decode_obscured(bytes: &[u8], obscure: bool) -> Option<egui::ColorImage> {
    let picture = image::load_from_memory(bytes).ok()?.to_rgba8();
    let picture = if obscure { cleanroom_core::imaging::obscure(&picture) } else { picture };
    let size = [picture.width() as usize, picture.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(size, picture.as_raw()))
}

/// The worker: one client, one session (renewed with the device key when it lapses).
struct Worker {
    client: Option<Arc<Client>>,
    session: Arc<tokio::sync::Mutex<Option<SessionToken>>>,
}

async fn session(client: &Client, slot: &tokio::sync::Mutex<Option<SessionToken>>, renew: bool) -> Result<SessionToken> {
    let mut slot = slot.lock().await;
    if renew || slot.is_none() {
        *slot = Some(client.device_session().await?);
    }
    Ok(slot.clone().expect("set above"))
}

/// Runs a call with the current session, renewing it once if the server refused it.
macro_rules! with_session {
    ($client:expr, $slot:expr, |$s:ident| $call:expr) => {{
        let first = { let $s = session(&$client, &$slot, false).await?; $call.await };
        match first {
            Err(error) if error.to_string().contains("401") => {
                let $s = session(&$client, &$slot, true).await?;
                $call.await
            }
            other => other,
        }
    }};
}

async fn load(client: &Client, slot: &tokio::sync::Mutex<Option<SessionToken>>, view: &View, offset: i64)
              -> Result<(Vec<MediaItem>, i64)> {
    let from_results = |results: SearchResults| {
        let total = results.hits.len() as i64;
        (results.hits.into_iter().map(|hit| hit.item).collect(), total)
    };
    Ok(match view {
        View::Timeline => {
            let query = cleanroom_api::MediaQuery { offset, limit: Some(PAGE), ..Default::default() };
            let page: MediaPage = with_session!(client, slot, |s| client.media(&s, &query))?;
            (page.items, page.total)
        }
        View::Favourites => {
            let query = cleanroom_api::MediaQuery { favorite: Some(true), offset, limit: Some(PAGE), ..Default::default() };
            let page: MediaPage = with_session!(client, slot, |s| client.media(&s, &query))?;
            (page.items, page.total)
        }
        View::Album(id, _) => {
            let page = with_session!(client, slot, |s| client.album_items(&s, *id, offset, PAGE))?;
            (page.items, page.total)
        }
        View::Person(id, _) => {
            let page = with_session!(client, slot, |s| client.person_photos(&s, *id, offset, PAGE))?;
            (page.items, page.total)
        }
        View::Search(text) => from_results(with_session!(client, slot, |s| client.search(&s, text, 200))?),
        View::Label(id, _) => from_results(with_session!(client, slot, |s| client.label(&s, id, 400))?),
        View::Similar(path) => from_results(with_session!(client, slot, |s| client.similar(&s, path, 120))?),
        View::Albums | View::People => (Vec::new(), 0),
    })
}

impl Worker {
    fn start(ctx: egui::Context, replies: Sender<Reply>) -> tokio::sync::mpsc::UnboundedSender<Command> {
        let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel::<Command>();
        let _ = std::thread::Builder::new().name("cleanroom-remote-library".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = replies.send(Reply::Failed(error.to_string()));
                    return;
                }
            };
            let thumbnails = Arc::new(tokio::sync::Semaphore::new(8));
            runtime.block_on(async move {
                let mut worker = Worker { client: None, session: Arc::new(tokio::sync::Mutex::new(None)) };
                while let Some(command) = commands.recv().await {
                    if let Command::Connect = command {
                        let result = Worker::connect().await;
                        let reply = match result {
                            Ok((client, name, token)) => {
                                worker.client = Some(Arc::new(client));
                                *worker.session.lock().await = Some(token);
                                Reply::Connected(Ok(name))
                            }
                            Err(error) => Reply::Connected(Err(format!("{error:#}"))),
                        };
                        let _ = replies.send(reply);
                        ctx.request_repaint();
                        continue;
                    }
                    let Some(client) = worker.client.clone() else { continue };
                    let (slot, replies, ctx, gate) = (worker.session.clone(), replies.clone(), ctx.clone(), thumbnails.clone());
                    tokio::spawn(async move {
                        let reply = match command {
                            Command::Connect => return,
                            Command::Load { view, offset, generation } => match load(&client, &slot, &view, offset).await {
                                Ok((items, total)) => Reply::Items { generation, items, total, replace: offset == 0 },
                                Err(error) => Reply::Failed(format!("{error:#}")),
                            },
                            Command::Lists => {
                                let lists: Result<(Vec<LabelCount>, Vec<Album>, Vec<Person>, HashSet<String>)> = async {
                                    let labels = with_session!(client, slot, |s| client.labels(&s)).unwrap_or_default();
                                    let albums = with_session!(client, slot, |s| client.albums(&s)).unwrap_or_default();
                                    let people = with_session!(client, slot, |s| client.people(&s)).unwrap_or_default();
                                    // The photos the server's content rules blur.
                                    let blurred = with_session!(client, slot, |s| client.raw(&s, "GET", "/api/v1/sensitive", None))
                                        .ok()
                                        .filter(|(status, _)| *status == 200)
                                        .and_then(|(_, body)| serde_json::from_slice::<Vec<String>>(&body).ok())
                                        .unwrap_or_default()
                                        .into_iter()
                                        .collect();
                                    Ok((labels, albums, people, blurred))
                                }.await;
                                match lists {
                                    Ok((labels, albums, people, blurred)) => Reply::Lists {
                                        labels: labels.into_iter().filter(|l| l.count > 0).collect(),
                                        albums,
                                        people,
                                        blurred,
                                    },
                                    Err(error) => Reply::Failed(format!("{error:#}")),
                                }
                            }
                            Command::Thumbnail(path, obscure) => {
                                let _permit = gate.acquire().await;
                                let bytes: Result<Vec<u8>> = async { with_session!(client, slot, |s| client.thumbnail(&s, &path)) }.await;
                                let picture = bytes.ok().and_then(|b| tokio::task::block_in_place(|| decode_obscured(&b, obscure)));
                                Reply::Thumbnail(path, picture)
                            }
                            Command::Face(id) => {
                                let _permit = gate.acquire().await;
                                let bytes: Result<Vec<u8>> = async { with_session!(client, slot, |s| client.face_thumbnail(&s, id)) }.await;
                                Reply::Face(id, bytes.ok().and_then(|b| tokio::task::block_in_place(|| decode(&b))))
                            }
                            Command::Preview(path, obscure) => {
                                let bytes: Result<Vec<u8>> = async { with_session!(client, slot, |s| client.preview(&s, &path)) }.await;
                                let picture = bytes.ok().and_then(|b| tokio::task::block_in_place(|| decode_obscured(&b, obscure)));
                                Reply::Preview(path, picture)
                            }
                            Command::Details(path) => {
                                let url = format!("/api/v1/media/details?path={}", encode(&path));
                                let answer: Result<(u16, Vec<u8>)> =
                                    async { with_session!(client, slot, |s| client.raw(&s, "GET", &url, None)) }.await;
                                let people = answer.ok().filter(|(status, _)| *status == 200)
                                    .and_then(|(_, body)| serde_json::from_slice::<cleanroom_api::MediaDetails>(&body).ok())
                                    .map(|d| d.faces.into_iter().map(|f| f.name.unwrap_or_else(|| "Someone".into())).collect())
                                    .unwrap_or_default();
                                Reply::People(path, people)
                            }
                            Command::AddToAlbum { album, name, path } => {
                                let result: Result<String> = async {
                                    let id = match album {
                                        Some(id) => id,
                                        None => {
                                            let body = serde_json::to_vec(&serde_json::json!({"name": name}))?;
                                            let (status, bytes) = with_session!(client, slot, |s| client.raw(&s, "POST", "/api/v1/albums", Some(body.clone())))?;
                                            if !(200..300).contains(&status) {
                                                return Err(anyhow!("The album could not be created ({status})"));
                                            }
                                            serde_json::from_slice::<Album>(&bytes)?.id
                                        }
                                    };
                                    let body = serde_json::to_vec(&serde_json::json!({"paths": [path]}))?;
                                    let url = format!("/api/v1/albums/{id}/items");
                                    let (status, _) = with_session!(client, slot, |s| client.raw(&s, "POST", &url, Some(body.clone())))?;
                                    if !(200..300).contains(&status) {
                                        return Err(anyhow!("Not added ({status})"));
                                    }
                                    Ok(format!("Added to “{name}”."))
                                }.await;
                                match result {
                                    Ok(message) => Reply::Done(message),
                                    Err(error) => Reply::Failed(format!("{error:#}")),
                                }
                            }
                            Command::Unlock { id, name, password } => {
                                let body = serde_json::to_vec(&serde_json::json!({"password": password})).unwrap_or_default();
                                let url = format!("/api/v1/albums/{id}/unlock");
                                let answer: Result<(u16, Vec<u8>)> =
                                    async { with_session!(client, slot, |s| client.raw(&s, "POST", &url, Some(body.clone()))) }.await;
                                match answer {
                                    Ok((status, _)) if (200..300).contains(&status) => Reply::Unlocked(id, name),
                                    Ok((401, _)) => Reply::Failed("Wrong password".into()),
                                    Ok((status, _)) => Reply::Failed(format!("The album stays locked ({status})")),
                                    Err(error) => Reply::Failed(format!("{error:#}")),
                                }
                            }
                            Command::Mark { path, favorite, rating } => {
                                let marked: Result<MediaItem> =
                                    async { with_session!(client, slot, |s| client.update_media(&s, &path, favorite, rating)) }.await;
                                match marked {
                                    Ok(item) => Reply::Marked(item),
                                    Err(error) => Reply::Failed(format!("{error:#}")),
                                }
                            }
                        };
                        let _ = replies.send(reply);
                        ctx.request_repaint();
                    });
                }
            });
        });
        sender
    }

    /// The server in use and a session with this computer's key.
    async fn connect() -> Result<(Client, String, SessionToken)> {
        let remotes = Remotes::load(&config_dir())?;
        let name = remotes.active.clone().ok_or_else(|| anyhow!("Choose a server on the Servers page first"))?;
        let remote = remotes.remotes.get(&name).cloned().ok_or_else(|| anyhow!("Unknown server {name}"))?;
        if remote.device_id.is_none() {
            return Err(anyhow!("Sign in to {name} on the Servers page first"));
        }
        let client = Client::new(&name, remote, KeyStore::from_env(&config_dir()))?;
        let token = client.device_session().await?;
        Ok((client, name, token))
    }
}

pub struct RemotePage {
    commands: Option<tokio::sync::mpsc::UnboundedSender<Command>>,
    replies: (Sender<Reply>, Receiver<Reply>),
    server: Option<String>,
    status: String,
    view: View,
    generation: u64,
    items: Vec<MediaItem>,
    total: i64,
    loading: bool,
    query: String,
    labels: Vec<LabelCount>,
    albums: Vec<Album>,
    people: Vec<Person>,
    thumbnails: HashMap<String, egui::TextureHandle>,
    faces: HashMap<i64, egui::TextureHandle>,
    requested: HashSet<String>,
    viewer: Option<usize>,
    preview: Option<(String, egui::TextureHandle)>,
    /// Sensitive photos, obscured until revealed.
    blurred: HashSet<String>,
    revealed: HashSet<String>,
    /// People in the photo shown in the viewer.
    people_in: Option<(String, Vec<String>)>,
    new_album: String,
    note: Option<String>,
    /// A locked album asking for its password: (id, name, typed password).
    unlocking: Option<(i64, String, String)>,
}

impl Default for RemotePage {
    fn default() -> Self {
        Self {
            commands: None,
            replies: mpsc::channel(),
            server: None,
            status: String::new(),
            view: View::Timeline,
            generation: 0,
            items: Vec::new(),
            total: 0,
            loading: false,
            query: String::new(),
            labels: Vec::new(),
            albums: Vec::new(),
            people: Vec::new(),
            thumbnails: HashMap::new(),
            faces: HashMap::new(),
            requested: HashSet::new(),
            viewer: None,
            preview: None,
            blurred: HashSet::new(),
            revealed: HashSet::new(),
            people_in: None,
            new_album: String::new(),
            note: None,
            unlocking: None,
        }
    }
}

impl RemotePage {
    pub fn new() -> Self {
        Self::default()
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(command);
        }
    }

    fn connect(&mut self, ctx: &egui::Context) {
        if self.commands.is_none() {
            self.commands = Some(Worker::start(ctx.clone(), self.replies.0.clone()));
        }
        self.status = "Connecting…".into();
        self.server = None;
        self.send(Command::Connect);
    }

    fn open(&mut self, view: View) {
        self.view = view.clone();
        self.generation += 1;
        self.items.clear();
        self.total = 0;
        self.viewer = None;
        if matches!(view, View::Albums | View::People) {
            self.send(Command::Lists);
            return;
        }
        self.loading = true;
        self.send(Command::Load { view, offset: 0, generation: self.generation });
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(reply) = self.replies.1.try_recv() {
            match reply {
                Reply::Connected(Ok(name)) => {
                    self.status = String::new();
                    self.server = Some(name);
                    self.send(Command::Lists);
                    self.open(View::Timeline);
                }
                Reply::Connected(Err(error)) => self.status = error,
                Reply::Items { generation, items, total, replace } if generation == self.generation => {
                    if replace {
                        self.items = items;
                    } else {
                        self.items.extend(items);
                    }
                    self.total = total;
                    self.loading = false;
                }
                Reply::Items { .. } => {}
                Reply::Lists { labels, albums, people, blurred } => {
                    if blurred != self.blurred {
                        // Thumbnails already shown may have to be obscured (or no longer).
                        self.thumbnails.clear();
                        self.requested.clear();
                    }
                    self.blurred = blurred;
                    self.labels = labels;
                    self.albums = albums;
                    self.people = people;
                }
                Reply::Thumbnail(path, picture) => {
                    if let Some(picture) = picture {
                        if self.thumbnails.len() >= MAX_TEXTURES {
                            self.thumbnails.clear();
                            self.requested.clear();
                        }
                        let texture = ctx.load_texture(&path, picture, egui::TextureOptions::LINEAR);
                        self.thumbnails.insert(path, texture);
                    }
                }
                Reply::Face(id, picture) => {
                    if let Some(picture) = picture {
                        self.faces.insert(id, ctx.load_texture(format!("face-{id}"), picture, egui::TextureOptions::LINEAR));
                    }
                }
                Reply::Preview(path, picture) => {
                    if let Some(picture) = picture {
                        self.preview = Some((path.clone(), ctx.load_texture(format!("preview-{path}"), picture, egui::TextureOptions::LINEAR)));
                    }
                }
                Reply::People(path, people) => self.people_in = Some((path, people)),
                Reply::Done(message) => {
                    self.note = Some(message);
                    self.send(Command::Lists);
                }
                Reply::Unlocked(id, name) => {
                    self.unlocking = None;
                    self.send(Command::Lists);
                    self.open(View::Album(id, name));
                }
                Reply::Marked(item) => {
                    if let Some(slot) = self.items.iter_mut().find(|m| m.path == item.path) {
                        *slot = item;
                    }
                }
                Reply::Failed(error) => {
                    self.loading = false;
                    // A wrong album password is said in the password window, not as a connection problem.
                    if self.unlocking.is_some() || self.viewer.is_some() {
                        self.note = Some(error);
                    } else {
                        self.status = error;
                    }
                }
            }
        }
    }

    fn hidden(&self, path: &str) -> bool {
        self.blurred.contains(path) && !self.revealed.contains(path)
    }

    fn thumbnail(&mut self, path: &str) -> Option<egui::TextureHandle> {
        if let Some(texture) = self.thumbnails.get(path) {
            return Some(texture.clone());
        }
        if self.requested.insert(path.to_string()) {
            self.send(Command::Thumbnail(path.to_string(), self.hidden(path)));
        }
        None
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            for (label, view) in [("All photos", View::Timeline), ("Favourites", View::Favourites), ("Albums", View::Albums),
                                  ("People", View::People)] {
                if ui.selectable_label(self.view == view, label).clicked() {
                    self.open(view);
                }
            }
            ui.separator();
            let field = ui.add(egui::TextEdit::singleline(&mut self.query)
                .hint_text("Search by what photos show, in any language").desired_width(320.0));
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (enter || ui.button("Search").clicked()) && !self.query.trim().is_empty() {
                let text = self.query.trim().to_string();
                self.open(View::Search(text));
            }
        });
        if !self.labels.is_empty() {
            ui.horizontal_wrapped(|ui| {
                let labels = self.labels.clone();
                for label in labels {
                    let view = View::Label(label.id.clone(), label.name.clone());
                    if ui.selectable_label(self.view == view, format!("{} ({})", label.name, label.count)).clicked() {
                        self.open(view);
                    }
                }
            });
        }
    }

    fn grid(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width();
        let columns = ((width / (CELL.x + 8.0)).floor() as usize).max(1);
        let rows = self.items.len().div_ceil(columns);
        let mut clicked = None;
        let mut near_end = false;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, CELL.y + 8.0, rows, |ui, range| {
            near_end = range.end + 4 >= rows;
            for row in range {
                ui.horizontal(|ui| {
                    for index in row * columns..((row + 1) * columns).min(self.items.len()) {
                        let path = self.items[index].path.clone();
                        let texture = self.thumbnail(&path);
                        let (rect, response) = ui.allocate_exact_size(CELL, egui::Sense::click());
                        let t = theme();
                        ui.painter().rect_filled(rect, 10.0, t.panel);
                        if let Some(texture) = texture {
                            let size = texture.size_vec2();
                            let scale = (CELL.x / size.x).max(CELL.y / size.y);
                            // Fill the cell (cropped), rounded like the other cards.
                            let uv = egui::Rect::from_center_size(egui::pos2(0.5, 0.5),
                                                                  egui::vec2(CELL.x / (size.x * scale), CELL.y / (size.y * scale)));
                            egui::Image::from_texture(&texture).uv(uv).corner_radius(10.0).paint_at(ui, rect);
                        }
                        if response.hovered() {
                            ui.painter().rect_stroke(rect, 10.0, egui::Stroke::new(2.0_f32, t.accent), egui::StrokeKind::Inside);
                        }
                        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if response.clicked() {
                            clicked = Some(index);
                        }
                    }
                });
            }
        });
        if near_end && self.view.pages() && !self.loading && (self.items.len() as i64) < self.total {
            self.loading = true;
            self.send(Command::Load { view: self.view.clone(), offset: self.items.len() as i64, generation: self.generation });
        }
        if let Some(index) = clicked {
            self.viewer = Some(index);
            self.preview = None;
            let path = self.items[index].path.clone();
            self.send(Command::Preview(path.clone(), self.hidden(&path)));
        }
    }

    fn lists(&mut self, ui: &mut egui::Ui) {
        let mut chosen = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if self.view == View::People {
                    let people = self.people.clone();
                    for person in people {
                        let name = person.name.clone().unwrap_or_else(|| "Unnamed".into());
                        ui.vertical(|ui| {
                            ui.set_width(CELL.y);
                            let face = person.cover_face.and_then(|id| {
                                if !self.faces.contains_key(&id) && self.requested.insert(format!("face-{id}")) {
                                    self.send(Command::Face(id));
                                }
                                self.faces.get(&id).cloned()
                            });
                            let response = match face {
                                Some(texture) => ui.add(egui::Image::from_texture(&texture).corner_radius(CELL.y / 2.0)
                                    .fit_to_exact_size(egui::vec2(CELL.y, CELL.y)).sense(egui::Sense::click())),
                                None => {
                                    let (rect, response) = ui.allocate_exact_size(egui::vec2(CELL.y, CELL.y), egui::Sense::click());
                                    ui.painter().circle_filled(rect.center(), CELL.y / 2.0, theme().panel);
                                    response
                                }
                            };
                            let named = ui.add(egui::Label::new(RichText::new(&name).strong()).sense(egui::Sense::click()));
                            ui.label(muted(format!("{} photos", person.photos)));
                            if response.clicked() || named.clicked() {
                                chosen = Some(View::Person(person.id, name));
                            }
                        });
                    }
                } else {
                    let albums = self.albums.clone();
                    for album in albums {
                        ui.vertical(|ui| {
                            ui.set_width(CELL.x);
                            let cover = album.cover.clone().and_then(|path| self.thumbnail(&path));
                            let response = match cover.filter(|_| !album.locked) {
                                Some(texture) => ui.add(egui::Image::from_texture(&texture).corner_radius(10.0)
                                    .fit_to_exact_size(CELL).sense(egui::Sense::click())),
                                None => {
                                    let (rect, response) = ui.allocate_exact_size(CELL, egui::Sense::click());
                                    ui.painter().rect_filled(rect, 10.0, theme().panel);
                                    if album.locked {
                                        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "🔒",
                                                          egui::FontId::proportional(28.0), theme().muted);
                                    }
                                    response
                                }
                            };
                            let named = ui.add(egui::Label::new(RichText::new(&album.name).strong()).sense(egui::Sense::click()));
                            ui.label(muted(format!("{} items", album.count)));
                            if response.clicked() || named.clicked() {
                                if album.locked {
                                    self.unlocking = Some((album.id, album.name.clone(), String::new()));
                                } else {
                                    chosen = Some(View::Album(album.id, album.name.clone()));
                                }
                            }
                        });
                    }
                }
            });
        });
        if let Some(view) = chosen {
            self.open(view);
        }
    }

    fn mark(&self, favorite: Option<bool>, rating: Option<i64>) {
        if let Some(item) = self.viewer.and_then(|i| self.items.get(i)) {
            self.send(Command::Mark { path: item.path.clone(), favorite, rating });
        }
    }

    fn step(&mut self, delta: i64) {
        let Some(index) = self.viewer else { return };
        let next = index as i64 + delta;
        if (0..self.items.len() as i64).contains(&next) {
            self.viewer = Some(next as usize);
            self.preview = None;
            let path = self.items[next as usize].path.clone();
            self.send(Command::Preview(path.clone(), self.hidden(&path)));
        }
    }

    fn viewer(&mut self, ui: &mut egui::Ui) {
        let Some(index) = self.viewer else { return };
        let Some(item) = self.items.get(index).cloned() else { return };
        let (left, right, escape, favorite_key) = ui.input(|i| (
            i.key_pressed(egui::Key::ArrowLeft),
            i.key_pressed(egui::Key::ArrowRight),
            i.key_pressed(egui::Key::Escape),
            i.key_pressed(egui::Key::F),
        ));
        if escape {
            self.viewer = None;
            return;
        }
        if left {
            self.step(-1);
        }
        if right {
            self.step(1);
        }
        if favorite_key {
            self.mark(Some(!item.favorite), None);
        }
        egui::SidePanel::right("remote-viewer-info").resizable(false).exact_width(260.0).show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(muted(format!("{} / {}", index + 1, self.items.len())));
                if ui.button("✕ Close").clicked() {
                    self.viewer = None;
                }
            });
            ui.label(RichText::new(item.path.rsplit('/').next().unwrap_or_default()).strong());
            ui.label(item.date.clone().unwrap_or_else(|| "Unknown date".into()));
            if let Some(camera) = &item.camera {
                ui.label(muted(camera));
            }
            if let (Some(w), Some(h)) = (item.width, item.height) {
                ui.label(muted(format!("{w} × {h}")));
            }
            ui.add_space(8.0);
            let heart = if item.favorite { "♥ Favourite" } else { "♡ Favourite" };
            if ui.button(heart).clicked() {
                self.mark(Some(!item.favorite), None);
            }
            ui.horizontal(|ui| {
                let rating = item.rating.unwrap_or(0);
                for star in 1..=5 {
                    if ui.button(if star <= rating { "★" } else { "☆" }).clicked() {
                        self.mark(None, Some(if star == rating { 0 } else { star }));
                    }
                }
            });
            if self.hidden(&item.path) && ui.button("Show this sensitive photo").clicked() {
                self.revealed.insert(item.path.clone());
                self.thumbnails.remove(&item.path);
                self.requested.remove(&item.path);
                self.preview = None;
                self.send(Command::Preview(item.path.clone(), false));
            }
            if ui.button("More like this").clicked() {
                let path = item.path.clone();
                self.open(View::Similar(path));
            }
            if self.people_in.as_ref().map(|(p, _)| p != &item.path).unwrap_or(true) {
                self.people_in = Some((item.path.clone(), Vec::new()));
                self.send(Command::Details(item.path.clone()));
            }
            if let Some((_, people)) = &self.people_in {
                if !people.is_empty() {
                    ui.add_space(6.0);
                    ui.label(muted(format!("With {}", people.join(", "))));
                }
            }
            ui.add_space(8.0);
            ui.label(RichText::new("Add to an album").strong());
            let albums: Vec<(i64, String)> = self.albums.iter().filter(|a| !a.locked).map(|a| (a.id, a.name.clone())).collect();
            ui.horizontal_wrapped(|ui| {
                for (id, name) in albums {
                    if ui.small_button(&name).clicked() {
                        self.send(Command::AddToAlbum { album: Some(id), name, path: item.path.clone() });
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.new_album).hint_text("New album").desired_width(150.0));
                if ui.add_enabled(!self.new_album.trim().is_empty(), egui::Button::new("Create")).clicked() {
                    let name = self.new_album.trim().to_string();
                    self.new_album.clear();
                    self.send(Command::AddToAlbum { album: None, name, path: item.path.clone() });
                }
            });
            if let Some(note) = &self.note {
                ui.label(muted(note));
            }
            ui.add_space(8.0);
            ui.label(muted("← → browse · F favourite · Esc close"));
        });
        egui::CentralPanel::default().frame(egui::Frame::new().fill(egui::Color32::from_rgb(8, 12, 11))).show_inside(ui, |ui| {
            match self.preview.as_ref().filter(|(path, _)| *path == item.path) {
                Some((_, texture)) => {
                    ui.centered_and_justified(|ui| {
                        ui.add(egui::Image::from_texture(texture).shrink_to_fit());
                    });
                }
                None => {
                    ui.centered_and_justified(|ui| ui.spinner());
                }
            }
        });
    }
}

impl Page for RemotePage {
    fn set_library(&mut self, _ctx: &egui::Context, _shared: &mut Shared) {}

    fn tick(&mut self, ctx: &egui::Context, _shared: &mut Shared) {
        self.receive(ctx);
    }

    fn show(&mut self, ui: &mut egui::Ui, _shared: &mut Shared) {
        if self.commands.is_none() {
            self.connect(&ui.ctx().clone());
        }
        let subtitle = match &self.server {
            Some(name) => format!("The library of {name}, browsed from here."),
            None => "The library of the server in use (see the Servers page).".into(),
        };
        page_header(ui, "Remote library", &subtitle);
        if !self.status.is_empty() {
            ui.horizontal(|ui| {
                ui.colored_label(theme().danger, &self.status);
                if soft_button_enabled(ui, true, "Retry").clicked() {
                    let ctx = ui.ctx().clone();
                    self.connect(&ctx);
                }
            });
        }
        if self.server.is_none() {
            return;
        }
        if self.viewer.is_some() {
            self.viewer(ui);
            return;
        }
        if let Some((id, name, mut password)) = self.unlocking.take() {
            let mut open = true;
            let mut submit = false;
            egui::Window::new(format!("🔒 {name}")).collapsible(false).resizable(false).open(&mut open)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0)).show(ui.ctx(), |ui| {
                    ui.label("This album is locked: its password");
                    let field = ui.add(egui::TextEdit::singleline(&mut password).password(true).desired_width(240.0));
                    submit = (field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                        || crate::ui::common::accent_button(ui, "Unlock").clicked();
                    if let Some(note) = &self.note {
                        ui.label(muted(note));
                    }
                });
            if submit && !password.is_empty() {
                self.send(Command::Unlock { id, name: name.clone(), password: password.clone() });
            }
            if open {
                self.unlocking = Some((id, name, password));
            }
        }
        self.toolbar(ui);
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.label(RichText::new(self.view.title()).strong());
            if self.view.pages() {
                ui.label(muted(format!("{} of {}", self.items.len(), self.total)));
            } else if !matches!(self.view, View::Albums | View::People) {
                ui.label(muted(format!("{} results", self.items.len())));
            }
        });
        if self.loading && self.items.is_empty() {
            ui.spinner();
        }
        match self.view {
            View::Albums | View::People => self.lists(ui),
            _ => self.grid(ui),
        }
    }

    fn busy(&self) -> bool {
        false
    }

    fn cancel(&self) {}
}
