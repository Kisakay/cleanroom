//! AI search: the model, the indexing job, and the search and "more like this" routes.
//!
//! The model is loaded on first use and kept; inference runs on blocking threads, bounded to a few cores. Search
//! compares the query with every stored vector in memory (a few milliseconds for tens of thousands of photos); the
//! vectors are cached and reloaded after an indexing run.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{anyhow, bail, Result};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use cleanroom_ai::{Embed, MULTILINGUAL_CLIP};
use cleanroom_api::{AiStatus, Scope, SearchHit, SearchResults};
use cleanroom_core::util::{Callback, Cancelled, Flag};
use cleanroom_store::Store;
use serde::Deserialize;

use crate::auth::Caller;
use crate::{AppState, Failure};

/// Cores an inference may use, so that indexing leaves the machine usable.
pub const DEFAULT_THREADS: usize = 4;
/// Photos embedded per model call.
const BATCH: usize = 16;
const MAX_RESULTS: usize = 200;

type Vectors = Arc<Vec<(String, Vec<f32>)>>;

pub struct Ai {
    pub models: PathBuf,
    pub threads: usize,
    embedder: Mutex<Option<Box<dyn Embed>>>,
    vectors: RwLock<Option<Vectors>>,
    pub(crate) classes: RwLock<Option<crate::rules::Classes>>,
    /// The sensitive picture detector.
    pub sensitive: crate::rules::SensitiveRater,
    /// Face detection and recognition (same models folder and thread budget).
    pub faces: crate::faces::FaceFinder,
}

impl Ai {
    pub fn new(models: PathBuf) -> Self {
        Self {
            models,
            threads: DEFAULT_THREADS,
            embedder: Mutex::new(None),
            vectors: RwLock::new(None),
            classes: RwLock::new(None),
            faces: Default::default(),
            sensitive: Default::default(),
        }
    }

    /// Uses this embedder instead of loading the installed model (tests, other models).
    pub fn set_embedder(&self, embedder: Box<dyn Embed>) {
        *self.embedder.lock().unwrap() = Some(embedder);
        self.invalidate();
    }

    pub fn available() -> bool {
        cfg!(feature = "onnx")
    }

    /// Runs `work` with the embedder, loading the installed model first if needed. Blocking.
    pub fn with_embedder<R>(&self, work: impl FnOnce(&mut dyn Embed) -> Result<R>) -> Result<R> {
        let mut slot = self.embedder.lock().unwrap();
        if slot.is_none() {
            *slot = Some(self.load()?);
        }
        work(slot.as_mut().expect("loaded above").as_mut())
    }

    #[cfg(feature = "onnx")]
    fn load(&self) -> Result<Box<dyn Embed>> {
        if !MULTILINGUAL_CLIP.installed(&self.models) {
            bail!("The search model is not installed yet: install it from the dashboard (administrators)");
        }
        Ok(Box::new(cleanroom_ai::OnnxEmbedder::load(&self.models, self.threads)?))
    }

    #[cfg(not(feature = "onnx"))]
    fn load(&self) -> Result<Box<dyn Embed>> {
        bail!("This server was built without the AI runtime")
    }

    /// The model searches and the index use: the loaded one, else the default.
    pub fn model(&self) -> String {
        self.embedder.lock().unwrap().as_ref().map_or_else(|| MULTILINGUAL_CLIP.id.to_string(), |e| e.model().to_string())
    }

    pub fn installed(&self) -> bool {
        self.embedder.lock().unwrap().is_some() || MULTILINGUAL_CLIP.installed(&self.models)
    }

    pub fn invalidate(&self) {
        *self.vectors.write().unwrap() = None;
        *self.classes.write().unwrap() = None;
    }


    pub(crate) async fn vectors(&self, store: &Store) -> Result<Vectors> {
        if let Some(vectors) = self.vectors.read().unwrap().clone() {
            return Ok(vectors);
        }
        let rows = store.embeddings(&self.model()).await?;
        let vectors: Vectors = Arc::new(rows.into_iter().map(|(path, bytes)| (path, cleanroom_ai::from_bytes(&bytes))).collect());
        *self.vectors.write().unwrap() = Some(vectors.clone());
        Ok(vectors)
    }
}

// ------------------------------------------------------------------ jobs (blocking, on the job worker's thread)

fn waiting(cancel: &Flag, pause: &Flag) -> Result<()> {
    while pause.is_set() && !cancel.is_set() {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    if cancel.is_set() {
        return Err(Cancelled("cancelled".into()).into());
    }
    Ok(())
}

/// Downloads the default model, reporting progress in megabytes.
pub fn install(ai: &Ai, runtime: &tokio::runtime::Handle, callback: Callback, cancel: Flag) -> Result<String> {
    let total = MULTILINGUAL_CLIP.size();
    let last = Mutex::new(u64::MAX);
    let result = runtime.block_on(cleanroom_ai::install(&ai.models, &MULTILINGUAL_CLIP, |done, _| {
        let megabytes = done / 1_000_000;
        let mut last = last.lock().unwrap();
        if *last != megabytes {
            *last = megabytes;
            callback("download", megabytes as usize, (total / 1_000_000) as usize, "Downloading the search model");
        }
        !cancel.is_set()
    }));
    match result {
        Err(_) if cancel.is_set() => Err(Cancelled("cancelled".into()).into()),
        other => other.map(|()| serde_json::json!({"model": MULTILINGUAL_CLIP.id, "bytes": total}).to_string()),
    }
}

/// The picture the model sees: the original, decoded at reduced size, turned upright, shortest side 336 px. Cached
/// thumbnails are not used: they are letterboxed to 320 × 240, which leaves portrait photos and screenshots small
/// (on a real library, searching from originals found visually related photos twice as often).
pub(crate) fn picture(library: &Path, path: &str) -> Option<image::RgbImage> {
    use cleanroom_core::imaging;
    let source = crate::library_media(library, path)?;
    let orientation = if imaging::decoder_orients(&source) {
        None
    } else {
        imaging::read_exif(&source).and_then(|exif| exif.orientation)
    };
    let decoded = imaging::decode(&source, Some((448, 448))).ok()?;
    let (w, h) = (decoded.width(), decoded.height());
    let scale = 336.0 / w.min(h).max(1) as f32;
    let reduced = if scale < 1.0 {
        decoded.resize((w as f32 * scale) as u32, (h as f32 * scale) as u32, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    Some(imaging::apply_orientation(reduced, orientation).to_rgb8())
}

/// Embeds every photo that has no vector yet, decoded from the original, in batches; pausable and cancellable.
pub fn index(library: &Path, store: &Store, ai: &Arc<Ai>, runtime: &tokio::runtime::Handle, callback: Callback,
             cancel: Flag, pause: Flag) -> Result<String> {
    ai.with_embedder(|_| Ok(()))?;
    let model = ai.model();
    let (already, images) = runtime.block_on(store.index_progress(&model))?;
    let (mut indexed, mut unreadable) = (0usize, 0usize);
    loop {
        waiting(&cancel, &pause)?;
        let batch = runtime.block_on(store.unindexed_images(&model, BATCH as i64))?;
        if batch.is_empty() {
            break;
        }
        let pictures: Vec<(String, Option<image::RgbImage>)> =
            std::thread::scope(|scope| {
                let decoding: Vec<_> = batch
                    .into_iter()
                    .map(|path| scope.spawn(move || { let decoded = picture(library, &path); (path, decoded) }))
                    .collect();
                decoding.into_iter().filter_map(|thread| thread.join().ok()).collect()
            });
        let readable: Vec<image::RgbImage> = pictures.iter().filter_map(|(_, p)| p.clone()).collect();
        let mut vectors = ai.with_embedder(|embedder| embedder.images(&readable))?.into_iter();
        let rows: Vec<(String, Vec<u8>)> = pictures
            .iter()
            .map(|(path, picture)| match picture {
                Some(_) => (path.clone(), cleanroom_ai::to_bytes(&vectors.next().unwrap_or_default())),
                None => (path.clone(), Vec::new()),
            })
            .collect();
        unreadable += pictures.iter().filter(|(_, p)| p.is_none()).count();
        indexed += readable.len();
        runtime.block_on(store.put_embeddings(&model, &rows, &cleanroom_core::util::now()))?;
        callback("index", already as usize + indexed, images as usize, "Indexing photos for search");
    }
    let pruned = runtime.block_on(store.prune_embeddings())?;
    ai.invalidate();
    if let Err(error) = runtime.block_on(crate::rules::apply(store, ai)) {
        log::warn!("Applying the content rules after indexing: {error:#}");
    }
    Ok(serde_json::json!({"indexed": indexed, "unreadable": unreadable, "pruned": pruned, "model": model}).to_string())
}

// ------------------------------------------------------------------ routes

pub async fn status(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<AiStatus>, Failure> {
    caller.require(Scope::Read)?;
    let model = state.ai.model();
    let (indexed, images) = state.store.index_progress(&model).await?;
    Ok(Json(AiStatus {
        available: Ai::available(),
        model,
        label: MULTILINGUAL_CLIP.label.into(),
        licence: MULTILINGUAL_CLIP.licence.into(),
        size: MULTILINGUAL_CLIP.size(),
        installed: state.ai.installed(),
        indexed,
        images,
    }))
}

fn not_ready(error: anyhow::Error) -> Failure {
    Failure(StatusCode::SERVICE_UNAVAILABLE, format!("{error:#}"))
}


async fn rank(state: &AppState, query: Vec<f32>, limit: usize, skip: Option<&str>, user: i64)
              -> Result<SearchResults, Failure> {
    let vectors = state.ai.vectors(&state.store).await?;
    let hidden = crate::albums::hidden_photos(state, user).await?;
    let mut scored: Vec<(f32, &String)> = vectors
        .iter()
        .filter(|(path, _)| Some(path.as_str()) != skip && !hidden.contains(path))
        .map(|(path, vector)| (cleanroom_ai::similarity(&query, vector), path))
        .collect();
    cleanroom_ai::keep_clear_matches(&mut scored);
    let keep = limit.clamp(1, MAX_RESULTS).min(scored.len());
    if keep < scored.len() {
        scored.select_nth_unstable_by(keep, |a, b| b.0.total_cmp(&a.0));
        scored.truncate(keep);
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let paths: Vec<String> = scored.iter().map(|(_, path)| (*path).clone()).collect();
    let items = state.store.media_by_paths(&paths).await?;
    let scores: std::collections::HashMap<&String, f32> = scored.iter().map(|(score, path)| (*path, *score)).collect();
    let hits = items.into_iter().map(|item| SearchHit { score: scores[&item.path], item }).collect();
    let (indexed, images) = state.store.index_progress(&state.ai.model()).await?;
    Ok(SearchResults { hits, indexed, images })
}

#[derive(Deserialize)]
pub struct SearchQuery {
    q: String,
    limit: Option<usize>,
}

pub async fn search(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<SearchQuery>)
                    -> Result<Json<SearchResults>, Failure> {
    caller.require(Scope::Read)?;
    let text = query.q.trim().to_string();
    if text.is_empty() || text.chars().count() > 300 {
        return Err(Failure(StatusCode::BAD_REQUEST, "Type a search of 1 to 300 characters".into()));
    }
    // `ocr:"word"` looks in the text read in the photos (see crate::ocr).
    let parsed = cleanroom_core::query::parse(&text);
    if !parsed.ocr.is_empty() {
        return Ok(Json(text_search(&state, &parsed, query.limit.unwrap_or(MAX_RESULTS), caller.user_id).await?));
    }
    let worker = state.clone();
    let vector = tokio::task::spawn_blocking(move || worker.ai.with_embedder(|embedder| embedder.text(&text)))
        .await
        .map_err(|e| anyhow!("{e}"))?
        .map_err(not_ready)?;
    Ok(Json(rank(&state, vector, query.limit.unwrap_or(60), None, caller.user_id).await?))
}

/// Photos whose text contains every `ocr:` term, newest first; with words besides the tags, ordered by how well
/// they match those words instead (when the search model is there).
async fn text_search(state: &Arc<AppState>, parsed: &cleanroom_core::query::Parsed, limit: usize, user: i64)
                     -> Result<SearchResults, Failure> {
    let hidden = crate::albums::hidden_photos(state, user).await?;
    let mut paths: Vec<String> = state.store.ocr_matches(&parsed.ocr, 5_000).await?;
    paths.retain(|path| !hidden.contains(path));
    let mut scores: std::collections::HashMap<String, f32> = std::collections::HashMap::new();
    if !parsed.rest.is_empty() && state.ai.installed() {
        let worker = state.clone();
        let words = parsed.rest.clone();
        let vector = tokio::task::spawn_blocking(move || worker.ai.with_embedder(|embedder| embedder.text(&words))).await;
        if let Ok(Ok(vector)) = vector {
            let wanted: std::collections::HashSet<&String> = paths.iter().collect();
            for (path, photo) in state.ai.vectors(&state.store).await?.iter() {
                if wanted.contains(path) {
                    scores.insert(path.clone(), cleanroom_ai::similarity(&vector, photo));
                }
            }
            // Stable: photos without a vector keep their date order, after the scored ones.
            paths.sort_by(|a, b| scores.get(b).unwrap_or(&f32::MIN).total_cmp(scores.get(a).unwrap_or(&f32::MIN)));
        }
    }
    paths.truncate(limit.clamp(1, MAX_RESULTS));
    let items = state.store.media_by_paths(&paths).await?;
    let hits = items.into_iter().map(|item| SearchHit { score: scores.get(&item.path).copied().unwrap_or(1.0), item }).collect();
    let (indexed, images) = state.store.index_progress(&state.ai.model()).await?;
    Ok(SearchResults { hits, indexed, images })
}

#[derive(Deserialize)]
pub struct SimilarQuery {
    path: String,
    limit: Option<usize>,
}

pub async fn similar(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<SimilarQuery>)
                     -> Result<Json<SearchResults>, Failure> {
    caller.require(Scope::Read)?;
    crate::albums::deny_hidden(&state, caller.user_id, &query.path).await?;
    let vectors = state.ai.vectors(&state.store).await?;
    let Some((_, vector)) = vectors.iter().find(|(path, _)| *path == query.path) else {
        return Err(Failure(StatusCode::NOT_FOUND, "This photo is not indexed yet".into()));
    };
    let vector = vector.clone();
    Ok(Json(rank(&state, vector, query.limit.unwrap_or(60), Some(&query.path), caller.user_id).await?))
}
