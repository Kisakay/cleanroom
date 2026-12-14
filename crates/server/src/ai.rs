//! AI search: the model, the indexing job, and the search and "more like this" routes.
//!
//! The model is loaded on first use and kept; inference runs on blocking threads, bounded to a few cores. Search
//! compares the query with every stored vector in memory (a few milliseconds for tens of thousands of photos); the
//! vectors are cached and reloaded after an indexing run.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{anyhow, bail, Result};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use cleanroom_ai::{Embed, MULTILINGUAL_CLIP};
use cleanroom_api::{AiStatus, LabelCount, Scope, SearchHit, SearchResults};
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
/// Results keep photos scoring at least this many standard deviations above the query's mean...
const CUT_SPREADS: f32 = 2.0;
/// ...unless that would leave fewer than this many.
const MIN_RESULTS: usize = 12;

type Vectors = Arc<Vec<(String, Vec<f32>)>>;
/// For each label, its photos best first: (standing, cosine similarity, path).
type Classes = Arc<Vec<Vec<(f32, f32, String)>>>;

pub struct Ai {
    pub models: PathBuf,
    pub threads: usize,
    embedder: Mutex<Option<Box<dyn Embed>>>,
    vectors: RwLock<Option<Vectors>>,
    classes: RwLock<Option<Classes>>,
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

    /// Each label's vector: the mean of its phrasings' vectors. Blocking.
    fn label_vectors(&self) -> Result<Vec<Vec<f32>>> {
        self.with_embedder(|embedder| {
            LABELS
                .iter()
                .map(|label| {
                    let mut sum = vec![0f32; 0];
                    for prompt in label.prompts {
                        let vector = embedder.text(prompt)?;
                        if sum.is_empty() {
                            sum = vec![0.0; vector.len()];
                        }
                        sum.iter_mut().zip(&vector).for_each(|(s, v)| *s += v);
                    }
                    Ok(cleanroom_ai::normalise(sum))
                })
                .collect()
        })
    }

    async fn vectors(&self, store: &Store) -> Result<Vectors> {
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
fn picture(library: &Path, path: &str) -> Option<image::RgbImage> {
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
pub fn index(library: &Path, store: &Store, ai: &Ai, runtime: &tokio::runtime::Handle, callback: Callback,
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

/// Scores of this model do not tell "nothing matches" from a match (on a real library a nonsense query scored as high
/// as a real one), so the cut is relative to the query: photos well above its average over the library, unless that
/// leaves fewer than [`MIN_RESULTS`].
fn relative_cut<T>(scored: &mut Vec<(f32, T)>) {
    if scored.is_empty() {
        return;
    }
    let n = scored.len() as f32;
    let mean = scored.iter().map(|(score, _)| score).sum::<f32>() / n;
    let spread = (scored.iter().map(|(score, _)| (score - mean).powi(2)).sum::<f32>() / n).sqrt();
    let floor = mean + CUT_SPREADS * spread;
    if scored.iter().filter(|(score, _)| *score >= floor).count() >= MIN_RESULTS {
        scored.retain(|(score, _)| *score >= floor);
    }
}

async fn rank(state: &AppState, query: Vec<f32>, limit: usize, skip: Option<&str>) -> Result<SearchResults, Failure> {
    let vectors = state.ai.vectors(&state.store).await?;
    let mut scored: Vec<(f32, &String)> = vectors
        .iter()
        .filter(|(path, _)| Some(path.as_str()) != skip)
        .map(|(path, vector)| (cleanroom_ai::similarity(&query, vector), path))
        .collect();
    relative_cut(&mut scored);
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
    let worker = state.clone();
    let vector = tokio::task::spawn_blocking(move || worker.ai.with_embedder(|embedder| embedder.text(&text)))
        .await
        .map_err(|e| anyhow!("{e}"))?
        .map_err(not_ready)?;
    Ok(Json(rank(&state, vector, query.limit.unwrap_or(60), None).await?))
}

#[derive(Deserialize)]
pub struct SimilarQuery {
    path: String,
    limit: Option<usize>,
}

pub async fn similar(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<SimilarQuery>)
                     -> Result<Json<SearchResults>, Failure> {
    caller.require(Scope::Read)?;
    let vectors = state.ai.vectors(&state.store).await?;
    let Some((_, vector)) = vectors.iter().find(|(path, _)| *path == query.path) else {
        return Err(Failure(StatusCode::NOT_FOUND, "This photo is not indexed yet".into()));
    };
    let vector = vector.clone();
    Ok(Json(rank(&state, vector, query.limit.unwrap_or(60), Some(&query.path)).await?))
}

// ------------------------------------------------------------------ content labels

/// A content filter: a name, and phrasings whose mean vector describes it (the text encoder understands any
/// language, so English phrasings serve every user).
pub struct Label {
    pub id: &'static str,
    pub name: &'static str,
    pub prompts: &'static [&'static str],
}

pub const LABELS: &[Label] = &[
    Label { id: "people", name: "People", prompts: &["a photo of people", "a portrait of a person", "a group of friends"] },
    Label { id: "selfies", name: "Selfies", prompts: &["a selfie", "a selfie taken with a phone at arm's length"] },
    Label { id: "pets", name: "Pets", prompts: &["a photo of a cat", "a photo of a dog", "a pet animal"] },
    Label { id: "food", name: "Food", prompts: &["a plate of food", "a meal on a table", "a dish at a restaurant"] },
    Label { id: "landscapes", name: "Landscapes", prompts: &["a landscape", "a view of mountains", "a view of the sea"] },
    Label { id: "nature", name: "Nature", prompts: &["trees and plants in nature", "flowers", "a forest"] },
    Label { id: "beach", name: "Beach", prompts: &["a beach", "people at the seaside"] },
    Label { id: "snow", name: "Snow", prompts: &["snow", "a snowy landscape in winter"] },
    Label { id: "city", name: "City", prompts: &["a city street", "buildings in a town"] },
    Label { id: "night", name: "Night", prompts: &["a photo taken at night", "city lights at night"] },
    Label { id: "cars", name: "Cars", prompts: &["a car", "cars on a road"] },
    Label { id: "documents", name: "Documents", prompts: &["a document", "a sheet of paper with printed text"] },
    Label { id: "receipts", name: "Receipts", prompts: &["a shop receipt", "a bill with prices"] },
    Label { id: "screenshots", name: "Screenshots", prompts: &["a screenshot of a phone screen", "a screenshot of an app"] },
    Label { id: "memes", name: "Memes", prompts: &["a meme with a funny caption", "an image with text on top"] },
];

/// How far above a label's average over the library a photo must stand, in standard deviations, to carry it.
const LABEL_SPREADS: f32 = 2.0;

/// For each label, the photos that carry it, best first, from `scores[photo][label]`. A photo carries at most one
/// label: the one it stands out most for, compared with the rest of the library, and only when it clearly does;
/// so a label nothing matches stays empty instead of offering the least bad photos.
fn classify(scores: &[Vec<f32>], labels: usize) -> Vec<Vec<(f32, usize)>> {
    let mut out = vec![Vec::new(); labels];
    if scores.is_empty() {
        return out;
    }
    let n = scores.len() as f32;
    let mean: Vec<f32> = (0..labels).map(|l| scores.iter().map(|s| s[l]).sum::<f32>() / n).collect();
    let spread: Vec<f32> = (0..labels)
        .map(|l| (scores.iter().map(|s| (s[l] - mean[l]).powi(2)).sum::<f32>() / n).sqrt().max(1e-6))
        .collect();
    for (photo, row) in scores.iter().enumerate() {
        let best = (0..labels).map(|l| (l, (row[l] - mean[l]) / spread[l])).max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((label, standing)) = best.filter(|(_, standing)| *standing >= LABEL_SPREADS) {
            out[label].push((standing, photo));
        }
    }
    for list in &mut out {
        list.sort_by(|a, b| b.0.total_cmp(&a.0));
    }
    out
}

async fn classes(state: &Arc<AppState>) -> Result<Classes, Failure> {
    if let Some(classes) = state.ai.classes.read().unwrap().clone() {
        return Ok(classes);
    }
    let vectors = state.ai.vectors(&state.store).await?;
    let worker = state.clone();
    let labels = tokio::task::spawn_blocking(move || worker.ai.label_vectors())
        .await
        .map_err(|e| anyhow!("{e}"))?
        .map_err(not_ready)?;
    let scores: Vec<Vec<f32>> = vectors
        .iter()
        .map(|(_, vector)| labels.iter().map(|label| cleanroom_ai::similarity(label, vector)).collect())
        .collect();
    let classes: Classes = Arc::new(
        classify(&scores, labels.len())
            .into_iter()
            .enumerate()
            .map(|(label, list)| {
                list.into_iter().map(|(standing, photo)| (standing, scores[photo][label], vectors[photo].0.clone())).collect()
            })
            .collect(),
    );
    *state.ai.classes.write().unwrap() = Some(classes.clone());
    Ok(classes)
}

pub async fn labels(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<Vec<LabelCount>>, Failure> {
    caller.require(Scope::Read)?;
    let classes = classes(&state).await?;
    Ok(Json(LABELS
        .iter()
        .zip(classes.iter())
        .map(|(label, list)| LabelCount { id: label.id.into(), name: label.name.into(), count: list.len() as i64 })
        .collect()))
}

#[derive(Deserialize)]
pub struct LabelQuery {
    limit: Option<usize>,
}

pub async fn label(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<String>,
                   Query(query): Query<LabelQuery>) -> Result<Json<SearchResults>, Failure> {
    caller.require(Scope::Read)?;
    let Some(index) = LABELS.iter().position(|label| label.id == id) else {
        return Err(Failure(StatusCode::NOT_FOUND, "Unknown label".into()));
    };
    let classes = classes(&state).await?;
    let chosen: Vec<&(f32, f32, String)> = classes[index].iter().take(query.limit.unwrap_or(120).clamp(1, 1000)).collect();
    let paths: Vec<String> = chosen.iter().map(|(_, _, path)| path.clone()).collect();
    let cosine: std::collections::HashMap<&String, f32> = chosen.iter().map(|(_, score, path)| (path, *score)).collect();
    let hits = state.store.media_by_paths(&paths).await?
        .into_iter()
        .map(|item| SearchHit { score: cosine[&item.path], item })
        .collect();
    let (indexed, images) = state.store.index_progress(&state.ai.model()).await?;
    Ok(Json(SearchResults { hits, indexed, images }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_photo_carries_the_label_it_stands_out_for_and_empty_labels_stay_empty() {
        // 100 photos and three labels: photos 0-4 stand out for label 0, 5-9 for label 1, nothing for label 2.
        let scores: Vec<Vec<f32>> = (0..100)
            .map(|i| match i {
                0..=4 => vec![0.30, 0.20, 0.20],
                5..=9 => vec![0.20, 0.31, 0.20],
                _ => vec![0.20 + (i % 3) as f32 * 0.002, 0.20, 0.20 + (i % 2) as f32 * 0.002],
            })
            .collect();
        let classes = classify(&scores, 3);
        assert_eq!(classes[0].iter().map(|(_, p)| *p).collect::<Vec<_>>().len(), 5);
        assert!(classes[0].iter().all(|(_, p)| *p < 5));
        assert!(classes[1].iter().all(|(_, p)| (5..10).contains(p)) && classes[1].len() == 5);
        assert!(classes[2].is_empty(), "no photo stands out for it");
        assert!(classify(&[], 3).iter().all(Vec::is_empty));
    }

    #[test]
    fn results_keep_the_clear_matches_but_never_too_few() {
        // 1,000 ordinary photos around 0.20 and 20 clear matches at 0.30.
        let mut scored: Vec<(f32, usize)> = (0..1000).map(|i| (0.19 + (i % 3) as f32 * 0.01, i)).collect();
        scored.extend((0..20).map(|i| (0.30, 1000 + i)));
        relative_cut(&mut scored);
        assert_eq!(scored.len(), 20);
        // With only 5 clear matches, the ranking is kept as it is (the caller trims to its limit).
        let mut few: Vec<(f32, usize)> = (0..1000).map(|i| (0.19 + (i % 3) as f32 * 0.01, i)).collect();
        few.extend((0..5).map(|i| (0.30, 1000 + i)));
        relative_cut(&mut few);
        assert_eq!(few.len(), 1005);
    }
}
