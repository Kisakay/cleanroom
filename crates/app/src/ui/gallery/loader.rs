//! Reads the gallery index off the UI thread.
//!
//! On a very large library, a search or computing the counters (bursts, periods...) can take a while:
//! the UI sends a request and shows the result when it arrives, without ever freezing.
//! If several requests pile up (typing in the search box), only the latest one is handled.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui;

use cleanroom_core::catalog::{Catalog, CollectionCounts, MediaItem, Query};

pub enum Request {
    Items { id: u64, query: Box<Query>, keep_scroll: bool },
    Sidebar,
}

pub struct SidebarData {
    pub counts: CollectionCounts,
    pub tags: Vec<(String, i64)>,
    pub albums: Vec<(i64, String, i64)>,
    /// Saved searches: shown, but nothing is added to them by hand.
    pub smart_albums: Vec<(i64, String, i64)>,
    pub periods: Vec<(String, i64)>,
    pub cameras: Vec<String>,
}

pub enum Response {
    Items { id: u64, keep_scroll: bool, items: Vec<MediaItem> },
    Sidebar(Box<SidebarData>),
}

pub struct Loader {
    requests: Sender<Request>,
    responses: Receiver<Response>,
}

impl Loader {
    /// Reader thread with its own catalog connection (a SQLite connection can't be shared between threads).
    pub fn start(ctx: &egui::Context, library: PathBuf) -> Self {
        let (requests, inbox) = mpsc::channel::<Request>();
        let (outbox, responses) = mpsc::channel();
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new().name("cleanroom-gallery".into()).spawn(move || {
            let catalog = match Catalog::open(&library) {
                Ok(catalog) => catalog,
                Err(error) => {
                    log::error!("Gallery index unusable: {error:#}");
                    return;
                }
            };
            while let Ok(first) = inbox.recv() {
                // Coalesce pending requests: only the latest search matters.
                let mut sidebar = false;
                let mut items = None;
                for request in std::iter::once(first).chain(inbox.try_iter()) {
                    match request {
                        Request::Sidebar => sidebar = true,
                        request @ Request::Items { .. } => items = Some(request),
                    }
                }
                if sidebar {
                    let data = SidebarData {
                        counts: catalog.collection_counts().unwrap_or_else(|error| {
                            log::warn!("Could not read collection counts: {error:#}");
                            CollectionCounts::default()
                        }),
                        tags: catalog.all_tags().unwrap_or_default(),
                        albums: catalog.albums().unwrap_or_default(),
                        smart_albums: catalog.smart_albums().unwrap_or_default(),
                        periods: catalog.periods().unwrap_or_default(),
                        cameras: catalog.cameras().unwrap_or_default(),
                    };
                    if outbox.send(Response::Sidebar(Box::new(data))).is_err() {
                        return;
                    }
                }
                if let Some(Request::Items { id, query, keep_scroll }) = items {
                    let items = catalog.query(&query).unwrap_or_else(|error| {
                        log::error!("Could not read the index: {error:#}");
                        Vec::new()
                    });
                    if outbox.send(Response::Items { id, keep_scroll, items }).is_err() {
                        return;
                    }
                }
                ctx.request_repaint();
            }
        });
        Self { requests, responses }
    }

    pub fn send(&self, request: Request) {
        let _ = self.requests.send(request);
    }

    pub fn poll(&self) -> Vec<Response> {
        self.responses.try_iter().collect()
    }
}
