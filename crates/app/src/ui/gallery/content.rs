//! Search by content in the gallery ("dog on a beach", in any language), on this computer: the text is turned into
//! a vector by the search model (the one the server installs, in `~/.local/share/cleanroom/models`) and compared
//! with the photos' vectors the server stored in the library's catalogue. Nothing is sent anywhere.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

use cleanroom_ai::{Embed, MULTILINGUAL_CLIP};

/// Results kept at most, best first.
const MAX_RESULTS: usize = 300;

type Embedder = Arc<Mutex<Option<Box<dyn Embed>>>>;

/// A search by content, run off the UI thread. The model is loaded on the first search and then kept.
#[derive(Default)]
pub struct ContentSearch {
    embedder: Embedder,
    pending: Option<Receiver<Result<Vec<String>, String>>>,
}

impl ContentSearch {
    /// Starts searching `library` for `text`; a search still running is forgotten.
    pub fn start(&mut self, ctx: &eframe::egui::Context, library: PathBuf, text: String) {
        let (send, receive) = mpsc::channel();
        let (embedder, ctx) = (self.embedder.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = send.send(search(&embedder, &library, &text));
            ctx.request_repaint();
        });
        self.pending = Some(receive);
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// The media paths found, best match first, once the search is done.
    pub fn poll(&mut self) -> Option<Result<Vec<String>, String>> {
        let receiver = self.pending.as_ref()?;
        match receiver.try_recv() {
            Ok(result) => {
                self.pending = None;
                Some(result)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                Some(Err("The search stopped unexpectedly".into()))
            }
        }
    }
}

fn search(embedder: &Embedder, library: &Path, text: &str) -> Result<Vec<String>, String> {
    let query = {
        let mut slot = embedder.lock().unwrap();
        if slot.is_none() {
            *slot = Some(load()?);
        }
        slot.as_mut().expect("loaded above").text(text).map_err(|e| format!("The search model failed: {e:#}"))?
    };
    let vectors = vectors(library).map_err(|e| format!("Could not read the photos' search index: {e}"))?;
    if vectors.is_empty() {
        return Err("No photo is indexed for search yet: the server indexes them (Tools > AI on the dashboard)".into());
    }
    let mut scored: Vec<(f32, String)> = vectors
        .into_iter()
        .map(|(path, vector)| (cleanroom_ai::similarity(&query, &cleanroom_ai::from_bytes(&vector)), path))
        .collect();
    cleanroom_ai::keep_clear_matches(&mut scored);
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(scored.into_iter().take(MAX_RESULTS).map(|(_, path)| path).collect())
}

fn load() -> Result<Box<dyn Embed>, String> {
    let models = cleanroom_ai::models_dir();
    if !MULTILINGUAL_CLIP.installed(&models) {
        return Err("The search model is not installed: install it from the dashboard (Tools > AI)".into());
    }
    let embedder = cleanroom_ai::OnnxEmbedder::load(&models, 4).map_err(|e| format!("Could not load the search model: {e:#}"))?;
    Ok(Box::new(embedder))
}

/// Every photo's vector for the installed model, from the library's catalogue (read only).
fn vectors(library: &Path) -> rusqlite::Result<Vec<(String, Vec<u8>)>> {
    let db = rusqlite::Connection::open_with_flags(library.join(".cleanroom").join("catalogue.sqlite"),
                                                   rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'embeddings')", [], |r| r.get(0))?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT e.path, e.vector FROM embeddings e JOIN media m ON m.path = e.path
         WHERE e.model = ?1 AND length(e.vector) > 0")?;
    let rows = statement.query_map([MULTILINGUAL_CLIP.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    /// `CLEANROOM_CONTENT_LIBRARY=<library> cargo test -p cleanroom content -- --ignored --nocapture`: a real search,
    /// with the installed model and the library's index (read only).
    #[test]
    #[ignore = "needs the installed search model and an indexed library"]
    fn a_real_search_finds_photos() {
        let Some(library) = std::env::var_os("CLEANROOM_CONTENT_LIBRARY") else { return };
        let embedder = super::Embedder::default();
        for text in ["a cat", "un chat", "a beach at sunset"] {
            let start = std::time::Instant::now();
            let found = super::search(&embedder, std::path::Path::new(&library), text).unwrap();
            eprintln!("{text:>20}: {} results in {:?}", found.len(), start.elapsed());
            assert!(!found.is_empty(), "{text}");
        }
    }
}
