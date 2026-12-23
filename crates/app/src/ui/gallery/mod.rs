//! Chronological gallery, filters, favorites, albums, map and viewer.

mod compare;
mod content;
mod grid;
mod loader;
mod viewer;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui::{self, RichText};
use serde_json::json;

use super::common::{self, theme, AppRequest, Answer, Shared, TaskEvent, TaskRunner, Thumbnails};
use super::pages::Page;
use cleanroom_core::catalog::{self, Catalog, ExportOptions, MediaItem, Query};
use cleanroom_core::sorter::PhotoSorter;
use cleanroom_core::{util, video};

use compare::Compare;
use grid::GridLayout;
use loader::{Loader, Request, Response, SidebarData};
use viewer::{Viewer, ViewerCommand};

const KINDS: [(&str, Option<&str>); 3] = [("Photos and videos", None), ("Photos", Some("image")), ("Videos", Some("video"))];
const SORTS: [(&str, bool); 2] = [("Newest first", false), ("Oldest first", true)];
const RATINGS: [(&str, i64); 6] = [
    ("All ratings", 0), ("★ 1 and up", 1), ("★★ 2 and up", 2), ("★★★ 3 and up", 3), ("★★★★ 4 and up", 4),
    ("★★★★★", 5),
];
const ALL_CAMERAS: &str = "All cameras";
const THUMB_MIN: f32 = 100.0;
const THUMB_MAX: f32 = 320.0;
const THUMB_DEFAULT: f32 = 160.0;
const JPEG: [&str; 3] = [".jpg", ".jpeg", ".jpe"];
const SEARCH_DELAY: Duration = Duration::from_millis(300);
const IMPORT_RETRY: Duration = Duration::from_secs(10);

// Keys of the dialogs opened by the gallery (answers read in `tick`).
const KEY_TAGS: &str = "gallery-tags";
const KEY_CAPTION: &str = "gallery-caption";
const KEY_DATE: &str = "gallery-date";
const KEY_DELETE: &str = "gallery-delete";
const KEY_NEW_ALBUM: &str = "gallery-new-album";
const KEY_RENAME_ALBUM: &str = "gallery-rename-album";
const KEY_DELETE_ALBUM: &str = "gallery-delete-album";
const KEY_EXPORT_MODE: &str = "gallery-export-mode";
const KEY_EXPORT_TARGET: &str = "gallery-export-target";
const KEY_MAP: &str = "gallery-map";
const DIALOG_KEYS: [&str; 10] = [KEY_TAGS, KEY_CAPTION, KEY_DATE, KEY_DELETE, KEY_NEW_ALBUM, KEY_RENAME_ALBUM,
                                 KEY_DELETE_ALBUM, KEY_EXPORT_MODE, KEY_EXPORT_TARGET, KEY_MAP];

/// Collection chosen in the sidebar.
#[derive(Clone, Debug, Default, PartialEq)]
enum Collection {
    #[default]
    All,
    Favorites,
    Videos,
    Gps,
    Recent,
    Memories,
    Blurry,
    Screenshots,
    Bursts,
    Small,
    Unreadable,
    Undated,
    Big,
    Tag(String),
    Album(i64),
    Period(String),
}

impl Collection {
    fn apply(&self, query: &mut Query) {
        match self {
            Self::All => {}
            Self::Favorites => query.favorites = true,
            Self::Videos => {
                if query.kind.is_none() {
                    query.kind = Some("video".into());
                }
            }
            Self::Gps => query.gps = true,
            Self::Recent => query.recent = true,
            Self::Memories => query.memories = true,
            Self::Blurry => query.blurry = true,
            Self::Screenshots => query.screenshots = true,
            Self::Bursts => query.bursts = true,
            Self::Small => query.small = true,
            Self::Unreadable => query.unreadable = true,
            Self::Undated => query.undated = true,
            Self::Big => query.big = true,
            Self::Tag(tag) => query.tag = Some(tag.clone()),
            Self::Album(album) => query.album = Some(*album),
            Self::Period(period) => query.period = Some(period.clone()),
        }
    }
}

/// Sidebar row; `collection` is None for a section header.
struct SidebarEntry {
    label: String,
    title: String,
    count: Option<i64>,
    collection: Option<Collection>,
}

impl SidebarEntry {
    fn new(label: String, count: Option<i64>, collection: Collection) -> Self {
        // "★  Favorites  (12)" → "Favorites"
        let title = label.trim().trim_start_matches(|c: char| !c.is_alphanumeric() && c != '_')
            .split("  (").next().unwrap_or_default().to_string();
        Self { label, title, count, collection: Some(collection) }
    }

    fn header(label: &str) -> Self {
        Self { label: label.into(), title: String::new(), count: None, collection: None }
    }
}

/// Context menu action for a thumbnail (or the selection).
#[derive(Clone, Debug)]
enum MenuAction {
    SetFavorite(bool),
    AddToAlbum(i64),
    NewAlbum,
    RemoveFromAlbum,
    Rate(i64),
    AddTags,
    RemoveTag(String),
    Caption,
    ChangeDate,
    Rotate(bool),
    Rename,
    Compare,
    Export,
    CopyPath,
    Reveal,
    Open,
    Delete,
}

/// Context of a dialog waiting for an answer.
#[derive(Default)]
struct Pending {
    targets: Vec<String>,
    album: Option<i64>,
    from_viewer: bool,
    export: Option<ExportOptions>,
}

/// File change handed to the sorter (library lock), run in the background.
#[derive(Clone)]
enum Edit {
    Rotate { paths: Vec<String>, clockwise: bool, from_viewer: bool },
    Rename { paths: Vec<String> },
    SetDate { path: String, value: String, write_exif: bool, from_viewer: bool },
    Delete { paths: Vec<String>, from_viewer: bool },
}

impl Edit {
    fn title(&self) -> &'static str {
        match self {
            Self::Rotate { .. } => "Rotate",
            Self::Rename { .. } => "Rename",
            Self::SetDate { .. } => "Change date",
            Self::Delete { .. } => "Delete",
        }
    }
}

/// Background job outside the sorter: export or map.
enum Job {
    Export { target: PathBuf, zip: bool },
    Map,
}

pub struct Gallery {
    library: Option<PathBuf>,
    catalog: Option<Catalog>,
    thumbs: Option<Thumbnails>,
    /// Index reads (grid, sidebar) done off the UI thread.
    loader: Option<Loader>,
    /// Number of the latest grid request: an older response is ignored.
    items_request: u64,
    items: Vec<MediaItem>,
    /// Incremented on every reload: the grid layout is then recomputed.
    generation: u64,
    layout: GridLayout,
    sidebar: Vec<SidebarEntry>,
    albums: Vec<(i64, String, i64)>,
    cameras: Vec<String>,
    collection: Collection,
    title: String,
    // filters
    search: String,
    search_edited: Option<Instant>,
    focus_search: bool,
    /// The search field describes what photos show (AI) instead of matching names and cameras.
    by_content: bool,
    /// Photos found by the last search by content, best first.
    ranked: Option<Vec<String>>,
    content: content::ContentSearch,
    kind: usize,
    camera: Option<String>,
    oldest_first: bool,
    min_rating: i64,
    thumb_width: f32,
    thumb_save: Option<Instant>,
    settings_loaded: bool,
    // selection
    selected: HashSet<String>,
    anchor: Option<usize>,
    scroll_to_top: bool,
    /// Text shown instead of the counter (indexing, export...) until the next update.
    status: Option<String>,
    // background tasks
    indexer: TaskRunner,
    refresh_wanted: bool,
    refresh_retry: Option<Instant>,
    reload_after_index: bool,
    index_reloads: bool,
    edits: TaskRunner,
    edit: Option<Edit>,
    jobs: TaskRunner,
    job: Option<Job>,
    pending: HashMap<&'static str, Pending>,
    // windows
    viewer: Option<Viewer>,
    viewer_dialogs: bool,
    compare: Option<Compare>,
    ffmpeg: bool,
}

impl Default for Gallery {
    fn default() -> Self {
        Self::new()
    }
}

impl Gallery {
    pub fn new() -> Self {
        Self {
            library: None,
            catalog: None,
            thumbs: None,
            loader: None,
            items_request: 0,
            items: Vec::new(),
            generation: 0,
            layout: GridLayout::default(),
            sidebar: Vec::new(),
            albums: Vec::new(),
            cameras: Vec::new(),
            collection: Collection::All,
            title: "No folder selected".into(),
            search: String::new(),
            search_edited: None,
            focus_search: false,
            by_content: false,
            ranked: None,
            content: content::ContentSearch::default(),
            kind: 0,
            camera: None,
            oldest_first: false,
            min_rating: 0,
            thumb_width: THUMB_DEFAULT,
            thumb_save: None,
            settings_loaded: false,
            selected: HashSet::new(),
            anchor: None,
            scroll_to_top: false,
            status: None,
            indexer: TaskRunner::default(),
            refresh_wanted: false,
            refresh_retry: None,
            reload_after_index: false,
            index_reloads: false,
            edits: TaskRunner::default(),
            edit: None,
            jobs: TaskRunner::default(),
            job: None,
            pending: HashMap::new(),
            viewer: None,
            viewer_dialogs: false,
            compare: None,
            ffmpeg: video::ffmpeg_available(),
        }
    }

    /// Reindexes dedup (after an import, a sort...) then reloads the grid.
    pub fn refresh(&mut self, _shared: &mut Shared) {
        self.refresh_wanted = true;
    }

    /// Stops the thumbnail threads (application shutdown).
    pub fn shutdown(&mut self) {
        self.indexer.cancel.set();
        if let Some(thumbs) = &self.thumbs {
            thumbs.shutdown();
        }
    }

    fn load_settings(&mut self, config: &common::Config) {
        self.settings_loaded = true;
        let sort = config.get("sort");
        self.oldest_first = SORTS.iter().find(|(label, _)| *label == sort).is_some_and(|(_, oldest)| *oldest);
        let size = config.get("thumb_size");
        self.thumb_width = size.parse::<f32>().ok()
            .unwrap_or(THUMB_DEFAULT)
            .clamp(THUMB_MIN, THUMB_MAX);
    }

    fn absolute(&self, relative: &str) -> Option<PathBuf> {
        self.library.as_deref().map(|library| util::join_posix(library, relative))
    }

    fn item(&self, path: &str) -> Option<&MediaItem> {
        self.items.iter().find(|item| item.path == path)
    }

    /// Paths of the selected grid items, in grid order.
    fn selection_paths(&self) -> Vec<String> {
        self.items.iter().filter(|item| self.selected.contains(&item.path)).map(|item| item.path.clone()).collect()
    }

    /// Updates an item in the grid and in the viewer.
    fn update_item(&mut self, path: &str, change: impl Fn(&mut MediaItem)) {
        for item in self.items.iter_mut().filter(|item| item.path == path) {
            change(item);
        }
        if let Some(viewer) = &mut self.viewer {
            viewer.update(path, &change);
        }
    }

    // ------------------------------------------------------------------ index and grid

    /// Asks the reader thread for the sidebar (counters, tags, albums, periods).
    fn build_sidebar(&mut self) {
        if let Some(loader) = &self.loader {
            loader.send(Request::Sidebar);
        }
    }

    fn apply_sidebar(&mut self, data: SidebarData) {
        let SidebarData { counts, tags, albums, smart_albums, periods, cameras } = data;
        let mut entries = vec![
            SidebarEntry::new("All photos".into(), None, Collection::All),
            SidebarEntry::new("★  Favorites".into(), None, Collection::Favorites),
            SidebarEntry::new("▶  Videos".into(), None, Collection::Videos),
            SidebarEntry::new("⌖  With GPS location".into(), None, Collection::Gps),
        ];
        for (label, count, collection) in [
            ("✨  Recently added", counts.recent, Collection::Recent),
            ("☀  On this day", counts.memories, Collection::Memories),
            ("◌  Possibly blurry", counts.blurry, Collection::Blurry),
            ("▭  Screenshots", counts.screenshots, Collection::Screenshots),
            ("🗐  Bursts", counts.bursts, Collection::Bursts),
            ("▫  Small images", counts.small, Collection::Small),
            ("⚠  Unreadable", counts.unreadable, Collection::Unreadable),
            ("?  Undated", counts.undated, Collection::Undated),
        ] {
            if count > 0 {
                entries.push(SidebarEntry::new(format!("{label}  ({count})"), None, collection));
            }
        }
        entries.push(SidebarEntry::new("⬛  Large files".into(), None, Collection::Big));
        if !tags.is_empty() {
            entries.push(SidebarEntry::header("TAGS"));
            for (tag, count) in tags.into_iter().take(40) {
                entries.push(SidebarEntry::new(format!("#  {tag}  ({count})"), None, Collection::Tag(tag)));
            }
        }
        self.albums = albums;
        if !self.albums.is_empty() || !smart_albums.is_empty() {
            entries.push(SidebarEntry::header("ALBUMS"));
            for (album, name, count) in &self.albums {
                entries.push(SidebarEntry::new(format!("▤  {name}  ({count})"), None, Collection::Album(*album)));
            }
            for (album, name, count) in &smart_albums {
                entries.push(SidebarEntry::new(format!("✦  {name}  ({count})"), None, Collection::Album(*album)));
            }
        }
        if !periods.is_empty() {
            entries.push(SidebarEntry::header("PERIODS"));
            for (period, count) in periods {
                entries.push(SidebarEntry::new(common::period_label(&period), Some(count), Collection::Period(period)));
            }
        }
        self.sidebar = entries;
        self.cameras = cameras;
        if self.camera.as_ref().is_some_and(|camera| !self.cameras.contains(camera)) {
            self.camera = None;
        }
        self.update_title();
    }

    fn update_title(&mut self) {
        self.title = self.sidebar.iter()
            .find(|entry| entry.collection.as_ref() == Some(&self.collection))
            .map(|entry| entry.title.clone())
            .unwrap_or_else(|| "All photos".into());
    }

    /// Reloads the grid from the index; `keep_scroll` keeps the position (after a change).
    fn reload(&mut self, keep_scroll: bool) {
        self.search_edited = None;
        // Which photos to obscure (sensitive): read again with each reload, cheap.
        if let (Some(thumbs), Some(library)) = (self.thumbs.as_ref(), self.library.as_ref()) {
            let blurred = common::Sensitive::load(library);
            if let Ok(mut sensitive) = thumbs.sensitive.write() {
                sensitive.blurred = blurred;
            }
        }
        let Some(loader) = &self.loader else { return };
        // `ocr:"word"` tags look in the text read in the photos, in both modes.
        let parsed = cleanroom_core::query::parse(self.search.trim());
        let mut query = Query {
            // Searching by content, the text is a description: the photos found are listed instead.
            text: if self.by_content { String::new() } else { parsed.rest.clone() },
            ranked: if self.by_content { self.ranked.clone() } else { None },
            ocr: parsed.ocr,
            kind: KINDS[self.kind].1.map(str::to_string),
            camera: self.camera.clone(),
            oldest_first: self.oldest_first,
            min_rating: self.min_rating,
            ..Query::default()
        };
        self.collection.apply(&mut query);
        self.items_request += 1;
        loader.send(Request::Items { id: self.items_request, query: Box::new(query), keep_scroll });
    }

    /// Searches the library for what the search field describes (see `content`).
    fn search_content(&mut self, ctx: &egui::Context) {
        // The description without its `ocr:` tags, which filter the results (see reload).
        let text = cleanroom_core::query::parse(self.search.trim()).rest;
        let Some(library) = self.library.clone() else { return };
        if text.is_empty() {
            self.ranked = None;
            self.reload(false);
            return;
        }
        self.status = Some("Searching by content…".into());
        self.content.start(ctx, library, text);
    }

    /// Responses from the reader thread (every frame).
    fn poll_loader(&mut self) {
        let Some(loader) = &self.loader else { return };
        for response in loader.poll() {
            match response {
                Response::Sidebar(data) => self.apply_sidebar(*data),
                Response::Items { id, keep_scroll, items } if id == self.items_request => {
                    self.apply_items(items, keep_scroll)
                }
                Response::Items { .. } => {} // response superseded by a newer search
            }
        }
    }

    fn apply_items(&mut self, items: Vec<MediaItem>, keep_scroll: bool) {
        self.items = items;
        let present: HashSet<&str> = self.items.iter().map(|item| item.path.as_str()).collect();
        self.selected.retain(|path| present.contains(path.as_str()));
        if self.anchor.is_some_and(|anchor| anchor >= self.items.len()) {
            self.anchor = None;
        }
        self.update_title();
        self.generation += 1;
        if let Some(thumbs) = &mut self.thumbs {
            thumbs.clear_queue();
        }
        if !keep_scroll {
            self.scroll_to_top = true;
        }
        self.status = None;
    }

    fn counter_text(&self) -> String {
        if let Some(status) = &self.status {
            return status.clone();
        }
        let count = self.items.len();
        let selection = if self.selected.is_empty() {
            String::new()
        } else {
            format!("   ·   {} selected — right-click for actions, Esc to clear", self.selected.len())
        };
        let suffix = if self.ffmpeg { "" } else { "   (install ffmpeg for video previews)" };
        format!("{count} item{}{selection}{suffix}", if count != 1 { "s" } else { "" })
    }

    fn set_thumb_width(&mut self, width: f32) {
        let width = width.clamp(THUMB_MIN, THUMB_MAX).round();
        if width != self.thumb_width {
            self.thumb_width = width;
            self.thumb_save = Some(Instant::now());
        }
    }

    /// A sorter operation (import...) holds the library lock.
    fn import_running(&self) -> bool {
        let Some(library) = &self.library else { return false };
        util::library_busy(library)
    }

    fn maybe_start_indexing(&mut self, ctx: &egui::Context) {
        if !self.refresh_wanted || self.indexer.busy() {
            return;
        }
        let Some(library) = self.library.clone() else {
            self.refresh_wanted = false;
            return;
        };
        let now = Instant::now();
        if let Some(retry) = self.refresh_retry {
            if now < retry {
                ctx.request_repaint_after(retry - now);
                return;
            }
        }
        if self.import_running() {
            // No indexing during an import: try again a bit later.
            self.refresh_retry = Some(now + IMPORT_RETRY);
            ctx.request_repaint_after(IMPORT_RETRY);
            return;
        }
        self.refresh_retry = None;
        self.refresh_wanted = false;
        self.index_reloads = std::mem::take(&mut self.reload_after_index);
        self.indexer.run(ctx, "Gallery indexing", move |task| {
            let mut catalog = Catalog::open(&library)?;
            let callback = task.callback.clone();
            let progress = move |done: usize, total: usize| callback("index", done, total, "");
            let changed = catalog.refresh(Some(&progress), None, Some(&task.cancel))?;
            Ok(json!(changed))
        });
    }

    fn poll_indexer(&mut self) {
        for event in self.indexer.poll() {
            match event {
                TaskEvent::Progress { current, total, .. } => {
                    self.status = Some(format!("Indexing… {current}/{total}"));
                }
                TaskEvent::Done(changed) => {
                    self.status = None;
                    if changed.as_u64().unwrap_or(0) > 0 || std::mem::take(&mut self.index_reloads) {
                        self.build_sidebar();
                        self.reload(true);
                    }
                }
                TaskEvent::Error(message) => self.status = Some(message),
                TaskEvent::Cancelled(_) => self.status = None,
            }
        }
    }

    /// After a file change: re-reads the index in the background, then the grid.
    fn reindex(&mut self) {
        self.refresh_wanted = true;
        self.reload_after_index = true;
    }

    // ------------------------------------------------------------------ selection

    fn click(&mut self, index: usize, modifiers: egui::Modifiers) {
        let Some(path) = self.items.get(index).map(|item| item.path.clone()) else { return };
        if modifiers.command {
            // Ctrl: add / remove
            if !self.selected.remove(&path) {
                self.selected.insert(path);
            }
            self.anchor = Some(index);
        } else if let (true, Some(anchor)) = (modifiers.shift, self.anchor) {
            // Shift: range
            let (low, high) = (anchor.min(index), anchor.max(index).min(self.items.len() - 1));
            self.selected.extend(self.items[low..=high].iter().map(|item| item.path.clone()));
        } else {
            self.selected.clear();
            self.selected.insert(path);
            self.anchor = Some(index);
        }
        self.status = None;
    }

    fn select_all(&mut self) {
        self.selected = self.items.iter().map(|item| item.path.clone()).collect();
        self.status = None;
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
        self.status = None;
    }

    fn open_media(&mut self, shared: &mut Shared, index: usize) {
        let Some(item) = self.items.get(index) else { return };
        let Some(path) = self.absolute(&item.path) else { return };
        if item.is_video() || cleanroom_core::media::is_video(&path) {
            if let Err(error) = common::open_path(&path) {
                shared.dialogs.error("Open", &format!("Could not open the video: {error}"));
            }
        } else {
            self.open_viewer(index);
        }
    }

    fn open_viewer(&mut self, index: usize) {
        let Some(library) = self.library.clone() else { return };
        if !self.items.is_empty() {
            let sensitive = self.thumbs.as_ref().map(|t| t.sensitive.clone()).unwrap_or_default();
            self.viewer = Some(Viewer::new(self.items.clone(), index.min(self.items.len() - 1), library, sensitive));
        }
    }

    fn surprise(&mut self) {
        if !self.items.is_empty() {
            self.open_viewer(fastrand::usize(..self.items.len()));
        }
    }

    // ------------------------------------------------------------------ actions

    fn menu_action(&mut self, ctx: &egui::Context, shared: &mut Shared, action: MenuAction, targets: Vec<String>) {
        let Some(first) = targets.first().cloned() else { return };
        match action {
            MenuAction::SetFavorite(favorite) => self.set_favorites(shared, &targets, favorite),
            MenuAction::AddToAlbum(album) => self.add_to_album(shared, album, &targets),
            MenuAction::NewAlbum => self.ask_new_album(shared, targets, false),
            MenuAction::RemoveFromAlbum => {
                if let (Collection::Album(album), Some(catalog)) = (&self.collection, &self.catalog) {
                    let result = catalog.remove_from_album(*album, &targets);
                    if report(shared, "Album", result).is_some() {
                        self.build_sidebar();
                        self.reload(true);
                    }
                }
            }
            MenuAction::Rate(rating) => self.rate(shared, &targets, rating),
            MenuAction::AddTags => {
                shared.dialogs.ask_text(KEY_TAGS, "Tags", "Tags to add (comma-separated):", "");
                self.pending.insert(KEY_TAGS, Pending { targets, ..Pending::default() });
            }
            MenuAction::RemoveTag(tag) => {
                if let Some(catalog) = &self.catalog {
                    if report(shared, "Tags", catalog.remove_tags(&targets, &[tag])).is_some() {
                        self.build_sidebar();
                        self.reload(true);
                    }
                }
            }
            MenuAction::Caption => {
                let caption = self.item(&first).and_then(|item| item.caption.clone()).unwrap_or_default();
                shared.dialogs.ask_text(KEY_CAPTION, "Caption", "Photo caption:", &caption);
                self.pending.insert(KEY_CAPTION, Pending { targets, ..Pending::default() });
            }
            MenuAction::ChangeDate => self.ask_date(shared, &first, false),
            MenuAction::Rotate(clockwise) => {
                self.start_edit(ctx, shared, Edit::Rotate { paths: targets, clockwise, from_viewer: false })
            }
            MenuAction::Rename => self.start_edit(ctx, shared, Edit::Rename { paths: targets }),
            MenuAction::Compare => self.open_compare(ctx, &targets),
            MenuAction::Export => self.ask_export(shared, targets),
            MenuAction::CopyPath => {
                if let Some(path) = self.absolute(&first) {
                    ctx.copy_text(util::path_string(&path));
                    self.status = Some("Path copied to clipboard".into());
                }
            }
            MenuAction::Reveal => {
                if let Some(path) = self.absolute(&first) {
                    if let Err(error) = common::reveal(&path) {
                        shared.dialogs.error("Show in folder", &error.to_string());
                    }
                }
            }
            MenuAction::Open => {
                if let Some(path) = self.absolute(&first) {
                    if let Err(error) = common::open_path(&path) {
                        shared.dialogs.error("Open with…", &error.to_string());
                    }
                }
            }
            MenuAction::Delete => self.request_delete(shared, targets, false),
        }
    }

    fn rate(&mut self, shared: &mut Shared, paths: &[String], rating: i64) {
        let Some(catalog) = &self.catalog else { return };
        if report(shared, "Rating", catalog.set_rating(paths, rating)).is_some() {
            for path in paths {
                self.update_item(path, |item| item.rating = (rating > 0).then_some(rating));
            }
            self.reload(true);
        }
    }

    fn set_favorites(&mut self, shared: &mut Shared, paths: &[String], favorite: bool) {
        for path in paths {
            if self.item(path).is_some_and(|item| (item.favorite != 0) != favorite) {
                self.toggle_favorite(shared, path);
            }
        }
    }

    fn toggle_favorite(&mut self, shared: &mut Shared, path: &str) {
        let Some(catalog) = &self.catalog else { return };
        let favorite = match self.item(path) {
            Some(item) => item.favorite == 0,
            None => !catalog.is_favorite(path),
        };
        if report(shared, "Favorites", catalog.set_favorite(path, favorite)).is_none() {
            return;
        }
        self.update_item(path, |item| item.favorite = i64::from(favorite));
        if self.collection == Collection::Favorites && !favorite {
            self.reload(true);
        }
    }

    fn add_to_album(&mut self, shared: &mut Shared, album: i64, paths: &[String]) {
        let Some(catalog) = &self.catalog else { return };
        if report(shared, "Album", catalog.add_to_album(album, paths)).is_some() {
            self.build_sidebar();
        }
    }

    fn ask_new_album(&mut self, shared: &mut Shared, targets: Vec<String>, from_viewer: bool) {
        shared.dialogs.ask_text(KEY_NEW_ALBUM, "New album", "Album name:", "");
        self.pending.insert(KEY_NEW_ALBUM, Pending { targets, from_viewer, ..Pending::default() });
    }

    fn ask_date(&mut self, shared: &mut Shared, path: &str, from_viewer: bool) {
        let item = self.item(path).cloned()
            .or_else(|| self.viewer.as_ref().and_then(|viewer| viewer.find(path).cloned()));
        let Some(item) = item else { return };
        let initial = item.taken.as_deref().filter(|t| !t.is_empty()).or(item.date.as_deref());
        shared.dialogs.ask_date(KEY_DATE, initial, is_jpeg(path));
        self.pending.insert(KEY_DATE, Pending { targets: vec![path.to_string()], from_viewer, ..Pending::default() });
    }

    /// Moves photos to the trash (after confirmation); they won't be imported again.
    fn request_delete(&mut self, shared: &mut Shared, targets: Vec<String>, from_viewer: bool) {
        if targets.is_empty() {
            return;
        }
        if self.import_running() {
            shared.dialogs.info("Delete", "Wait for the current import to finish.");
            return;
        }
        let mut names = targets.iter().take(3).map(|path| util::posix_name(path)).collect::<Vec<_>>().join(", ");
        if targets.len() > 3 {
            names.push_str(" …");
        }
        shared.dialogs.confirm(KEY_DELETE, "Delete", &format!(
            "Move {} item(s) to the trash?\n{names}\n\nTheir copies in the duplicates folder go too, and this content \
             won't be imported again (reversible in Storage → Deleted photos).", targets.len()));
        self.pending.insert(KEY_DELETE, Pending { targets, from_viewer, ..Pending::default() });
    }

    fn ask_export(&mut self, shared: &mut Shared, targets: Vec<String>) {
        shared.dialogs.choose(KEY_EXPORT_MODE, "Export", &format!(
            "Export {} item(s).\n\nDownsize photos for sharing (2048 px, no metadata or GPS location)?",
            targets.len()), &["Yes: downsized photos", "No: original files",
                              "Original files, HEIC converted to JPEG"]);
        self.pending.insert(KEY_EXPORT_MODE, Pending { targets, ..Pending::default() });
    }

    fn open_compare(&mut self, ctx: &egui::Context, targets: &[String]) {
        let Some(library) = self.library.clone() else { return };
        let items: Vec<MediaItem> = targets.iter().filter_map(|path| self.item(path).cloned()).collect();
        if items.len() == 2 {
            self.compare = Some(Compare::new(ctx, &library, items));
        }
    }

    /// Map of geotagged photos, opened in the browser.
    pub fn open_map(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        let Some(catalog) = &self.catalog else { return };
        let Some(rows) = report(shared, "Map", catalog.locations()) else { return };
        if rows.is_empty() {
            shared.dialogs.info("Map", "No photo in the library has a GPS location.");
            return;
        }
        if shared.config.get("map_consent") != "1" {
            shared.dialogs.confirm(KEY_MAP, "Photo map",
                "The map opens in your browser. Your photos stay on this computer, but the map tiles are \
                 downloaded from OpenStreetMap, which can therefore see the areas shown.\n\nContinue?");
            return;
        }
        self.start_map(ctx, shared, rows);
    }

    fn start_map(&mut self, ctx: &egui::Context, shared: &mut Shared, rows: Vec<MediaItem>) {
        let Some(library) = self.library.clone() else { return };
        if self.jobs.busy() {
            shared.dialogs.info("Map", "An export is already running; try again when it has finished.");
            return;
        }
        self.status = Some(format!("Preparing the map ({} items)…", rows.len()));
        self.job = Some(Job::Map);
        self.jobs.run(ctx, "Photo map", move |_task| {
            let thumbnail = |path: &Path| common::thumbnail_file(&library, path);
            let page = catalog::write_map(&library, &rows, Some(&thumbnail))?;
            Ok(json!(util::path_string(&page)))
        });
    }

    fn start_export(&mut self, ctx: &egui::Context, shared: &mut Shared, paths: Vec<String>, target: PathBuf,
                    options: ExportOptions) {
        let Some(library) = self.library.clone() else { return };
        if self.jobs.busy() {
            shared.dialogs.info("Export", "An export is already running; try again when it has finished.");
            return;
        }
        let files: Vec<PathBuf> = paths.iter().map(|path| util::join_posix(&library, path)).collect();
        self.status = Some(format!("Exporting {} item(s)…", files.len()));
        self.job = Some(Job::Export { target: target.clone(), zip: options.as_zip });
        self.jobs.run(ctx, "Export", move |task| {
            let callback = task.callback.clone();
            let progress = move |done: usize, total: usize| callback("export", done, total, "");
            catalog::export_files(&files, &target, &options, Some(&progress))
        });
    }

    fn poll_jobs(&mut self, shared: &mut Shared) {
        for event in self.jobs.poll() {
            let job = match event {
                TaskEvent::Progress { current, total, .. } => {
                    if matches!(self.job, Some(Job::Export { .. })) {
                        self.status = Some(format!("Exporting… {current}/{total}"));
                    }
                    continue;
                }
                event => (event, self.job.take()),
            };
            self.status = None;
            match job {
                (TaskEvent::Done(result), Some(Job::Export { target, zip })) => {
                    shared.dialogs.info("Export", &format!("{} item(s) exported ({}).", common::int(&result, "exported"),
                                                             common::human_size(common::int(&result, "bytes"))));
                    let opened = if zip { common::reveal(&target) } else { common::open_path(&target) };
                    if let Err(error) = opened {
                        log::warn!("Could not open the export: {error}");
                    }
                }
                (TaskEvent::Done(result), Some(Job::Map)) => {
                    if let Some(page) = result.as_str() {
                        if let Err(error) = common::open_path(Path::new(page)) {
                            shared.dialogs.error("Map", &format!("Could not open the browser: {error}"));
                        }
                    }
                }
                (TaskEvent::Error(message), Some(Job::Map)) => shared.dialogs.error("Map", &message),
                (TaskEvent::Error(message), _) => shared.dialogs.error("Export", &message),
                _ => {}
            }
        }
    }

    /// Starts a file change (sorter) in the background.
    fn start_edit(&mut self, ctx: &egui::Context, shared: &mut Shared, edit: Edit) {
        let Some(library) = self.library.clone() else { return };
        if self.import_running() {
            shared.dialogs.info(edit.title(), "Wait for the current import to finish.");
            return;
        }
        if self.edits.busy() {
            shared.dialogs.info(edit.title(), "A change is already in progress; try again in a moment.");
            return;
        }
        let job = edit.clone();
        self.edit = Some(edit);
        self.edits.run(ctx, job.title(), move |_task| {
            let mut sorter = PhotoSorter::open(&library)?;
            match job {
                Edit::Rotate { paths, clockwise, .. } => {
                    for path in &paths {
                        sorter.rotate(path, clockwise)?;
                    }
                    Ok(json!(true))
                }
                Edit::Rename { paths } => sorter.rename_by_date(&paths),
                Edit::SetDate { path, value, write_exif, .. } => Ok(json!(sorter.set_date(&path, &value, write_exif)?)),
                Edit::Delete { paths, .. } => sorter.delete_media(&paths, false),
            }
        });
    }

    fn poll_edits(&mut self, shared: &mut Shared) {
        for event in self.edits.poll() {
            let result = match event {
                TaskEvent::Progress { .. } => continue,
                TaskEvent::Done(result) => Ok(result),
                TaskEvent::Error(message) | TaskEvent::Cancelled(message) => Err(message),
            };
            let Some(edit) = self.edit.take() else { continue };
            let result = match result {
                Ok(result) => result,
                Err(message) => {
                    shared.dialogs.error(edit.title(), &message);
                    continue;
                }
            };
            match edit {
                Edit::Rotate { paths, from_viewer, .. } => {
                    for path in &paths {
                        self.forget_thumbnail(path);
                        if from_viewer {
                            if let Some(viewer) = &mut self.viewer {
                                viewer.reload(path);
                            }
                        }
                    }
                }
                Edit::Rename { paths } => {
                    for path in &paths {
                        self.forget_thumbnail(path);
                    }
                    let renamed = result["renamed"].as_object().map_or(0, |renamed| renamed.len());
                    let skipped = result["skipped"].as_array().map_or(0, Vec::len);
                    let mut message = format!("{renamed} file(s) renamed.");
                    if skipped > 0 {
                        message += &format!("\n{skipped} without a capture date: unchanged.");
                    }
                    shared.dialogs.info("Rename", &message);
                }
                Edit::SetDate { path, from_viewer, .. } => {
                    self.forget_thumbnail(&path);
                    if let (true, Some(new), Some(viewer)) = (from_viewer, result.as_str(), self.viewer.as_mut()) {
                        viewer.rename(&path, new);
                    }
                }
                Edit::Delete { paths, from_viewer } => {
                    let errors = common::text_list(&result, "errors");
                    if !errors.is_empty() {
                        shared.dialogs.error("Delete", &errors.iter().take(10).cloned().collect::<Vec<_>>().join("\n"));
                    }
                    for path in &paths {
                        self.selected.remove(path);
                        self.forget_thumbnail(path);
                    }
                    if from_viewer && common::int(&result, "deleted") > 0 {
                        if let Some(viewer) = &mut self.viewer {
                            for path in &paths {
                                viewer.remove(path);
                            }
                        }
                    }
                }
            }
            self.reindex();
        }
    }

    fn forget_thumbnail(&mut self, relative: &str) {
        // The on-disk thumbnail depends on the modification time: only the in-memory texture needs forgetting.
        if let (Some(path), Some(thumbs)) = (self.absolute(relative), self.thumbs.as_mut()) {
            thumbs.forget(&path);
        }
    }

    fn handle_answers(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        for key in DIALOG_KEYS {
            if let Some(answer) = shared.dialogs.take(key) {
                let pending = self.pending.remove(key).unwrap_or_default();
                self.answer(ctx, shared, key, answer, pending);
            }
        }
        if self.viewer_dialogs && !shared.dialogs.is_open() {
            self.viewer_dialogs = false;
        }
    }

    fn answer(&mut self, ctx: &egui::Context, shared: &mut Shared, key: &str, answer: Answer, pending: Pending) {
        let first = pending.targets.first().cloned().unwrap_or_default();
        match (key, answer) {
            (KEY_TAGS, Answer::Text(tags)) if !tags.is_empty() => {
                if let Some(catalog) = &self.catalog {
                    if report(shared, "Tags", catalog.add_tags(&pending.targets, &[tags])).is_some() {
                        self.build_sidebar();
                        self.reload(true);
                    }
                }
            }
            (KEY_CAPTION, Answer::Text(caption)) => {
                if let Some(catalog) = &self.catalog {
                    if report(shared, "Caption", catalog.set_caption(&first, &caption)).is_some() {
                        let caption = (!caption.is_empty()).then_some(caption);
                        self.update_item(&first, |item| item.caption = caption.clone());
                        self.reload(true);
                    }
                }
            }
            (KEY_DATE, Answer::Date(value, write_exif)) => {
                let edit = Edit::SetDate { path: first, value, write_exif, from_viewer: pending.from_viewer };
                self.start_edit(ctx, shared, edit);
            }
            (KEY_DELETE, Answer::Yes) => {
                self.start_edit(ctx, shared, Edit::Delete { paths: pending.targets, from_viewer: pending.from_viewer });
            }
            (KEY_NEW_ALBUM, Answer::Text(name)) if !name.is_empty() => {
                let Some(catalog) = &self.catalog else { return };
                if let Some(album) = report(shared, "New album", catalog.create_album(&name)) {
                    if pending.targets.is_empty() {
                        self.build_sidebar();
                    } else {
                        self.add_to_album(shared, album, &pending.targets);
                    }
                }
            }
            (KEY_RENAME_ALBUM, Answer::Text(name)) if !name.is_empty() => {
                if let (Some(album), Some(catalog)) = (pending.album, &self.catalog) {
                    if report(shared, "Rename album", catalog.rename_album(album, &name)).is_some() {
                        self.build_sidebar();
                    }
                }
            }
            (KEY_DELETE_ALBUM, Answer::Yes) => {
                if let (Some(album), Some(catalog)) = (pending.album, &self.catalog) {
                    if report(shared, "Delete album", catalog.delete_album(album)).is_some() {
                        if self.collection == Collection::Album(album) {
                            self.collection = Collection::All;
                        }
                        self.build_sidebar();
                        self.reload(false);
                    }
                }
            }
            (KEY_EXPORT_MODE, Answer::Choice(choice)) => {
                let options = match choice {
                    0 => ExportOptions { max_side: Some(2048), strip_metadata: true, ..ExportOptions::default() },
                    1 => ExportOptions::default(),
                    _ => ExportOptions { convert_heic: true, ..ExportOptions::default() },
                };
                shared.dialogs.choose(KEY_EXPORT_TARGET, "Export", "Where should the export be saved?",
                                      &["To a folder…", "To a ZIP archive…"]);
                self.pending.insert(KEY_EXPORT_TARGET, Pending { targets: pending.targets, export: Some(options),
                                                                 ..Pending::default() });
            }
            (KEY_EXPORT_TARGET, Answer::Choice(choice)) => {
                let mut options = pending.export.unwrap_or_default();
                let target = if choice == 0 {
                    common::pick_folder("Export to…", None)
                } else {
                    options.as_zip = true;
                    common::save_file("Export to…", "photos.zip", &[("ZIP archive", &["zip"])]).map(|path| {
                        if util::suffix_lower(&path) == ".zip" { path } else { util::with_added_suffix(&path, ".zip") }
                    })
                };
                if let Some(target) = target {
                    self.start_export(ctx, shared, pending.targets, target, options);
                }
            }
            (KEY_MAP, Answer::Yes) => {
                shared.config.set("map_consent", "1");
                if let Some(rows) = self.catalog.as_ref().map(|catalog| catalog.locations()) {
                    if let Some(rows) = report(shared, "Map", rows) {
                        self.start_map(ctx, shared, rows);
                    }
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------ windows

    fn show_windows(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        if let Some(mut viewer) = self.viewer.take() {
            let commands = viewer.show(ctx, shared, &self.albums, self.viewer_dialogs);
            if viewer.open {
                self.viewer = Some(viewer);
                for command in commands {
                    self.viewer_command(ctx, shared, command);
                }
            }
        }
        if let Some(compare) = &mut self.compare {
            compare.show(ctx);
            if !compare.open {
                self.compare = None;
            }
        }
    }

    fn viewer_command(&mut self, ctx: &egui::Context, shared: &mut Shared, command: ViewerCommand) {
        let dialogs_before = shared.dialogs.is_open();
        match command {
            ViewerCommand::ToggleFavorite(path) => self.toggle_favorite(shared, &path),
            ViewerCommand::Rate(path, rating) => self.rate(shared, &[path], rating),
            ViewerCommand::AddToAlbum(path, album) => self.add_to_album(shared, album, &[path]),
            ViewerCommand::NewAlbum(path) => self.ask_new_album(shared, vec![path], true),
            ViewerCommand::ChangeDate(path) => self.ask_date(shared, &path, true),
            ViewerCommand::Delete(path) => self.request_delete(shared, vec![path], true),
            ViewerCommand::SaveRotation(path) => {
                if is_jpeg(&path) {
                    self.start_edit(ctx, shared, Edit::Rotate { paths: vec![path], clockwise: true, from_viewer: true });
                } else {
                    shared.dialogs.error("Rotate", "Lossless rotation is only possible for JPEG files.");
                }
            }
        }
        // Dialogs opened from the viewer are also shown in its window.
        if shared.dialogs.is_open() && !dialogs_before {
            self.viewer_dialogs = true;
        }
    }

    // ------------------------------------------------------------------ display

    fn header(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Your photo library").strong().size(28.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if common::accent_button(ui, "Choose a folder").clicked() {
                    if let Some(selected) = common::pick_folder("Choose the folder that contains dedup",
                                                                self.library.as_deref()) {
                        let library = if util::file_name(&selected).to_lowercase() == "dedup" {
                            selected.parent().map(Path::to_path_buf).unwrap_or(selected)
                        } else {
                            selected
                        };
                        shared.request(AppRequest::SetLibrary(library));
                    }
                }
                if common::soft_button(ui, "Refresh").on_hover_text("F5").clicked() {
                    self.refresh_wanted = true;
                }
                if common::soft_button(ui, "Map").clicked() {
                    let ctx = ui.ctx().clone();
                    self.open_map(&ctx, shared);
                }
                if common::soft_button(ui, "Surprise me").clicked() {
                    self.surprise();
                }
            });
        });
        ui.add_space(6.0);
    }

    fn filters(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let t = theme();
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            let search_id = egui::Id::new("gallery-search");
            let hint = if self.by_content { "🔍  Describe a photo, then Enter" } else { "🔍  Name, camera, ocr:\"text\"" };
            let response = ui.add(egui::TextEdit::singleline(&mut self.search).id(search_id).desired_width(230.0)
                .hint_text(hint).margin(egui::vec2(10.0, 8.0)));
            if response.changed() {
                if !self.by_content {
                    self.search_edited = Some(Instant::now());
                } else if self.search.trim().is_empty() && self.ranked.is_some() {
                    self.ranked = None;
                    changed = true;
                }
            }
            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                if self.by_content {
                    self.search_content(ui.ctx());
                } else {
                    changed = true;
                }
            }
            if self.content.busy() {
                ui.spinner();
            }
            if std::mem::take(&mut self.focus_search) {
                response.request_focus();
                if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), search_id) {
                    let end = egui::text::CCursor::new(self.search.chars().count());
                    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), end)));
                    state.store(ui.ctx(), search_id);
                }
            }
            egui::ComboBox::from_id_salt("gallery-kind").width(140.0).selected_text(KINDS[self.kind].0)
                .show_ui(ui, |ui| {
                    for (index, (label, _)) in KINDS.iter().enumerate() {
                        changed |= ui.selectable_value(&mut self.kind, index, *label).changed();
                    }
                });
            egui::ComboBox::from_id_salt("gallery-camera").width(190.0)
                .selected_text(self.camera.as_deref().unwrap_or(ALL_CAMERAS))
                .show_ui(ui, |ui| {
                    changed |= ui.selectable_value(&mut self.camera, None, ALL_CAMERAS).changed();
                    for camera in &self.cameras {
                        changed |= ui.selectable_value(&mut self.camera, Some(camera.clone()), camera).changed();
                    }
                });
            let sort_label = SORTS.iter().find(|(_, oldest)| *oldest == self.oldest_first).map_or(SORTS[0].0, |s| s.0);
            egui::ComboBox::from_id_salt("gallery-sort").width(130.0).selected_text(sort_label).show_ui(ui, |ui| {
                for (label, oldest) in SORTS {
                    if ui.selectable_value(&mut self.oldest_first, oldest, label).changed() {
                        shared.config.set("sort", label);
                        changed = true;
                    }
                }
            });
            let rating_label = RATINGS.iter().find(|(_, value)| *value == self.min_rating).map_or(RATINGS[0].0, |r| r.0);
            egui::ComboBox::from_id_salt("gallery-rating").width(140.0).selected_text(rating_label).show_ui(ui, |ui| {
                for (label, value) in RATINGS {
                    changed |= ui.selectable_value(&mut self.min_rating, value, label).changed();
                }
            });
        });
        // A slim second row: what the search looks at, thumbnail size, and the count on the right.
        ui.horizontal(|ui| {
            ui.spacing_mut().interact_size.y = 18.0;
            ui.label(RichText::new("Search by").color(t.muted));
            // Name and camera, or what the photo shows (searched with the AI model when Enter is pressed).
            let mut by_content = self.by_content;
            ui.selectable_value(&mut by_content, false, "Name").on_hover_text("File name, camera, tag or date");
            ui.selectable_value(&mut by_content, true, "Content")
                .on_hover_text("What the photo shows, in any language: \"dog on a beach at sunset\"");
            if by_content != self.by_content {
                self.by_content = by_content;
                self.ranked = None;
                changed = true;
                if by_content && !self.search.trim().is_empty() {
                    self.search_content(ui.ctx());
                }
            }
            ui.add_space(16.0);
            ui.spacing_mut().slider_width = 140.0;
            let mut width = self.thumb_width;
            let slider = ui.add(egui::Slider::new(&mut width, THUMB_MIN..=THUMB_MAX).show_value(false).text("Thumbnails"))
                .on_hover_text("Thumbnail size (also Ctrl + mouse wheel)");
            if slider.changed() {
                self.set_thumb_width(width);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(self.counter_text()).color(t.muted));
                if self.indexer.busy() || self.jobs.busy() || self.edits.busy() {
                    ui.spinner();
                }
            });
        });
        if changed {
            self.reload(false);
        }
        ui.add_space(8.0);
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let t = theme();
        ui.label(RichText::new("COLLECTIONS").strong().size(12.0).color(t.muted));
        ui.add_space(4.0);
        let mut chosen: Option<Collection> = None;
        let mut rename: Option<(i64, String)> = None;
        let mut delete: Option<i64> = None;
        egui::ScrollArea::vertical()
            .id_salt("gallery-sidebar")
            .auto_shrink([false, false])
            .max_height((ui.available_height() - 46.0).max(60.0))
            .show(ui, |ui| {
                for entry in &self.sidebar {
                    let Some(collection) = &entry.collection else {
                        ui.add_space(8.0);
                        ui.label(RichText::new(&entry.label).strong().size(11.5).color(t.muted));
                        continue;
                    };
                    let selected = *collection == self.collection;
                    let response = sidebar_row(ui, &entry.label, entry.count, selected);
                    if response.clicked() {
                        chosen = Some(collection.clone());
                    }
                    if let Collection::Album(album) = collection {
                        let name = entry.title.clone();
                        response.context_menu(|ui| {
                            if ui.button("Rename album…").clicked() {
                                rename = Some((*album, name));
                                ui.close_menu();
                            }
                            if ui.button("Delete album (photos are kept)").clicked() {
                                delete = Some(*album);
                                ui.close_menu();
                            }
                        });
                    }
                }
            });
        ui.add_space(6.0);
        let button = egui::Button::new("+ New album").fill(t.panel_2).min_size(egui::vec2(ui.available_width(), 32.0));
        if ui.add(button).clicked() {
            self.ask_new_album(shared, Vec::new(), false);
        }
        if let Some(collection) = chosen {
            self.collection = collection;
            self.reload(false);
        }
        if let Some((album, name)) = rename {
            let current = self.albums.iter().find(|(id, _, _)| *id == album).map_or(name, |(_, n, _)| n.clone());
            shared.dialogs.ask_text(KEY_RENAME_ALBUM, "Rename album", "New name:", &current);
            self.pending.insert(KEY_RENAME_ALBUM, Pending { album: Some(album), ..Pending::default() });
        }
        if let Some(album) = delete {
            shared.dialogs.confirm(KEY_DELETE_ALBUM, "Delete album",
                                   "Delete this album?\nIts photos stay in the library.");
            self.pending.insert(KEY_DELETE_ALBUM, Pending { album: Some(album), ..Pending::default() });
        }
    }

    /// Gallery keyboard shortcuts (main window).
    fn shortcuts(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        if shared.dialogs.is_open() {
            return;
        }
        let ctx = ui.ctx().clone();
        let typing = ctx.memory(|m| m.focused())
            .is_some_and(|id| egui::TextEdit::load_state(&ctx, id).is_some());
        let command = egui::Modifiers::COMMAND;
        let (find, refresh) = ui.input_mut(|i| {
            (i.consume_key(command, egui::Key::F), i.consume_key(egui::Modifiers::NONE, egui::Key::F5))
        });
        if find {
            self.focus_search = true;
        }
        if refresh {
            self.refresh_wanted = true;
        }
        if typing {
            return;
        }
        let (delete, all, escape) = ui.input_mut(|i| {
            (i.consume_key(egui::Modifiers::NONE, egui::Key::Delete), i.consume_key(command, egui::Key::A),
             i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        });
        if delete {
            let targets = self.selection_paths();
            self.request_delete(shared, targets, false);
        }
        if all {
            self.select_all();
        }
        if escape {
            self.clear_selection();
        }
    }
}

impl Page for Gallery {
    fn set_library(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        if !self.settings_loaded {
            self.load_settings(&shared.config);
        }
        self.indexer.cancel.set();
        if let Some(thumbs) = self.thumbs.take() {
            thumbs.shutdown();
        }
        self.viewer = None;
        self.loader = None;
        self.compare = None;
        self.catalog = None;
        self.library = None;
        self.items.clear();
        self.sidebar.clear();
        self.selected.clear();
        self.anchor = None;
        self.pending.clear();
        self.collection = Collection::All;
        self.generation += 1;
        let Some(library) = shared.library.clone() else { return };
        let catalog = match Catalog::open(&library) {
            Ok(catalog) => catalog,
            Err(error) => {
                shared.dialogs.error("Gallery", &format!("Gallery index unusable: {error:#}"));
                return;
            }
        };
        let library = catalog.library.clone();
        self.thumbs = Some(Thumbnails::new(ctx, &library));
        self.loader = Some(Loader::start(ctx, library.clone()));
        self.library = Some(library);
        self.catalog = Some(catalog);
        self.build_sidebar();
        self.reload(false);
        self.refresh_wanted = true;
    }

    fn tick(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        if !self.settings_loaded {
            self.load_settings(&shared.config);
        }
        if let Some(thumbs) = &mut self.thumbs {
            thumbs.poll(ctx);
        }
        self.poll_loader();
        self.poll_indexer();
        self.poll_edits(shared);
        self.poll_jobs(shared);
        self.maybe_start_indexing(ctx);
        self.handle_answers(ctx, shared);
        match self.content.poll() {
            Some(Ok(paths)) => {
                self.status = Some(format!("{} photos match", paths.len()));
                self.ranked = Some(paths);
                self.reload(false);
            }
            Some(Err(message)) => {
                self.status = None;
                shared.dialogs.error("Search by content", &message);
            }
            None => {}
        }
        if let Some(edited) = self.search_edited {
            if edited.elapsed() >= SEARCH_DELAY {
                self.reload(false);
            } else {
                ctx.request_repaint_after(SEARCH_DELAY.saturating_sub(edited.elapsed()));
            }
        }
        if let Some(changed) = self.thumb_save {
            if changed.elapsed() >= Duration::from_millis(600) {
                self.thumb_save = None;
                shared.config.set("thumb_size", self.thumb_width);
            } else {
                ctx.request_repaint_after(Duration::from_millis(600));
            }
        }
        self.show_windows(ctx, shared);
    }

    fn show(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let t = theme();
        self.shortcuts(ui, shared);
        egui::TopBottomPanel::top("gallery-top")
            .frame(egui::Frame::new())
            .show_separator_line(false)
            .show_inside(ui, |ui| {
                self.header(ui, shared);
                self.filters(ui, shared);
            });
        egui::SidePanel::left("gallery-sidebar-panel")
            .exact_width(230.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(t.panel).corner_radius(common::CARD_RADIUS).inner_margin(egui::Margin::symmetric(10, 14))
                .outer_margin(egui::Margin { right: 14, ..Default::default() }))
            .show_inside(ui, |ui| self.sidebar(ui, shared));
        egui::CentralPanel::default().frame(egui::Frame::new()).show_inside(ui, |ui| {
            ui.label(RichText::new(&self.title).strong().size(19.0));
            ui.add_space(4.0);
            if self.catalog.is_none() {
                ui.add_space(80.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("Choose your photo library folder to get started.")
                        .size(15.0).color(t.muted));
                });
            } else if self.items.is_empty() {
                ui.add_space(80.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("No items in this collection").size(15.0).color(t.muted));
                });
            } else {
                self.show_grid(ui, shared);
            }
        });
    }

    fn busy(&self) -> bool {
        self.indexer.busy()
    }

    fn cancel(&self) {
        self.indexer.cancel.set();
    }
}

/// Clickable sidebar row (left-aligned text, subtle counter on the right).
fn sidebar_row(ui: &mut egui::Ui, label: &str, count: Option<i64>, selected: bool) -> egui::Response {
    let t = theme();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 32.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        if selected {
            painter.rect_filled(rect, 9.0, t.accent.gamma_multiply(if t.dark { 0.2 } else { 0.13 }));
        } else if response.hovered() {
            painter.rect_filled(rect, 9.0, t.panel_2);
        }
        let color = if selected { t.accent } else { t.text };
        let font = egui::FontId::proportional(14.0);
        painter.text(rect.left_center() + egui::vec2(8.0, 0.0), egui::Align2::LEFT_CENTER, label, font.clone(), color);
        if let Some(count) = count {
            let muted = if selected { color } else { t.muted };
            painter.text(rect.right_center() - egui::vec2(8.0, 0.0), egui::Align2::RIGHT_CENTER, count.to_string(),
                         egui::FontId::proportional(12.0), muted);
        }
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn is_jpeg(path: &str) -> bool {
    let lower = path.to_lowercase();
    JPEG.iter().any(|suffix| lower.ends_with(suffix))
}

/// Shows the error of an index operation; None on failure.
fn report<T>(shared: &mut Shared, title: &str, result: Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            shared.dialogs.error(title, &format!("{error:#}"));
            None
        }
    }
}
