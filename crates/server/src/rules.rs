//! Content labels and rules. A label is either described by phrases (the search model groups the photos that stand
//! out for it) or backed by the sensitive picture detector (an absolute probability). Any label can blur its photos
//! wherever they are shown, and send its photos to an album, including photos imported later; a photo taken out of
//! that album by hand is not sent back.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use cleanroom_ai::RateSensitive;
use cleanroom_api::{LabelCount, SaveLabel, Scope, SearchHit, SearchResults, SensitiveStatus};
use cleanroom_core::util::{Callback, Cancelled, Flag};
use cleanroom_store::rules::LabelRow;
use cleanroom_store::Store;
use serde::Deserialize;

use crate::ai::Ai;
use crate::auth::Caller;
use crate::{AppState, Failure};

/// For each label id, its photos best first: (standing or probability, score, path).
pub type Classes = Arc<HashMap<i64, Vec<(f32, f32, String)>>>;

/// From this probability the detector's verdict counts as sensitive.
pub const SENSITIVE: f32 = 0.8;
const BATCH: usize = 8;
const SEARCH: &str = "search";
const DETECTOR: &str = "sensitive";

/// Labels a library starts with (edited freely afterwards). English phrasings serve every language.
const DEFAULT_LABELS: &[(&str, &[&str])] = &[
    ("People", &["a photo of people", "a portrait of a person", "a group of friends"]),
    ("Selfies", &["a selfie", "a selfie taken with a phone at arm's length"]),
    ("Pets", &["a photo of a cat", "a photo of a dog", "a pet animal"]),
    ("Food", &["a plate of food", "a meal on a table", "a dish at a restaurant"]),
    ("Landscapes", &["a landscape", "a view of mountains", "a view of the sea"]),
    ("Nature", &["trees and plants in nature", "flowers", "a forest"]),
    ("Beach", &["a beach", "people at the seaside"]),
    ("Snow", &["snow", "a snowy landscape in winter"]),
    ("City", &["a city street", "buildings in a town"]),
    ("Night", &["a photo taken at night", "city lights at night"]),
    ("Cars", &["a car", "cars on a road"]),
    ("Documents", &["a document", "a sheet of paper with printed text"]),
    ("Receipts", &["a shop receipt", "a bill with prices"]),
    ("Screenshots", &["a screenshot of a phone screen", "a screenshot of an app"]),
    ("Memes", &["a meme with a funny caption", "an image with text on top"]),
];

/// How far above a label's average over the library a photo must stand, in standard deviations, to carry it.
const LABEL_SPREADS: f32 = 2.0;

/// Gives a library its starting labels, once.
pub async fn seed(store: &Store) -> Result<()> {
    if !store.labels().await?.is_empty() {
        return Ok(());
    }
    let now = cleanroom_core::util::now();
    for (position, (name, prompts)) in DEFAULT_LABELS.iter().enumerate() {
        let prompts: Vec<String> = prompts.iter().map(|p| p.to_string()).collect();
        store.create_label(name, SEARCH, &prompts, false, None, position as i64, &now).await?;
    }
    store.create_label("Sensitive", DETECTOR, &[], true, None, DEFAULT_LABELS.len() as i64, &now).await?;
    Ok(())
}

// ------------------------------------------------------------------ the sensitive picture detector

/// The detector, loaded on first use (or set by tests).
#[derive(Default)]
pub struct SensitiveRater {
    rater: Mutex<Option<Box<dyn RateSensitive>>>,
}

impl SensitiveRater {
    pub fn set(&self, rater: Box<dyn RateSensitive>) {
        *self.rater.lock().unwrap() = Some(rater);
    }

    fn with<R>(&self, ai: &Ai, work: impl FnOnce(&mut dyn RateSensitive) -> Result<R>) -> Result<R> {
        let mut slot = self.rater.lock().unwrap();
        if slot.is_none() {
            *slot = Some(load(ai)?);
        }
        work(slot.as_mut().expect("loaded above").as_mut())
    }

    pub fn model(&self) -> String {
        self.rater.lock().unwrap().as_ref().map_or_else(|| default_model().to_string(), |r| r.model().to_string())
    }

    pub fn installed(&self, ai: &Ai) -> bool {
        self.rater.lock().unwrap().is_some() || installed(ai)
    }
}

#[cfg(feature = "onnx")]
fn default_model() -> &'static str {
    cleanroom_ai::nsfw::NSFW_MODEL.id
}

#[cfg(not(feature = "onnx"))]
fn default_model() -> &'static str {
    "nsfw-vit-base-384"
}

#[cfg(feature = "onnx")]
fn installed(ai: &Ai) -> bool {
    cleanroom_ai::nsfw::NSFW_MODEL.installed(&ai.models)
}

#[cfg(not(feature = "onnx"))]
fn installed(_ai: &Ai) -> bool {
    false
}

#[cfg(feature = "onnx")]
fn load(ai: &Ai) -> Result<Box<dyn RateSensitive>> {
    if !installed(ai) {
        bail!("The sensitive picture model is not installed yet: install it from the dashboard (administrators)");
    }
    Ok(Box::new(cleanroom_ai::nsfw::NsfwDetector::load(&ai.models, ai.threads)?))
}

#[cfg(not(feature = "onnx"))]
fn load(_ai: &Ai) -> Result<Box<dyn RateSensitive>> {
    bail!("This server was built without the AI runtime")
}

pub fn install(ai: &Ai, runtime: &tokio::runtime::Handle, callback: Callback, cancel: Flag) -> Result<String> {
    #[cfg(feature = "onnx")]
    {
        let spec = cleanroom_ai::nsfw::NSFW_MODEL;
        let total = spec.size();
        let result = runtime.block_on(cleanroom_ai::install(&ai.models, &spec, |done, _| {
            callback("download", (done / 1_000_000) as usize, (total / 1_000_000) as usize, "Downloading the model");
            !cancel.is_set()
        }));
        match result {
            Err(_) if cancel.is_set() => Err(Cancelled("cancelled".into()).into()),
            other => other.map(|()| serde_json::json!({"model": spec.id, "bytes": total}).to_string()),
        }
    }
    #[cfg(not(feature = "onnx"))]
    {
        let _ = (ai, runtime, callback, cancel);
        bail!("This server was built without the AI runtime")
    }
}

/// Rates every photo not rated yet (decoded from the original), then applies the rules. Pausable, cancellable.
pub fn scan(library: &Path, store: &Store, ai: &Arc<Ai>, runtime: &tokio::runtime::Handle, callback: Callback,
            cancel: Flag, pause: Flag) -> Result<String> {
    ai.sensitive.with(ai, |_| Ok(()))?;
    let model = ai.sensitive.model();
    let (already, images, _) = runtime.block_on(store.sensitivity_progress(&model, f64::from(SENSITIVE)))?;
    let (mut rated, mut unreadable) = (0usize, 0usize);
    loop {
        while pause.is_set() && !cancel.is_set() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if cancel.is_set() {
            return Err(Cancelled("cancelled".into()).into());
        }
        let batch = runtime.block_on(store.unscored_sensitivity(&model, BATCH as i64))?;
        if batch.is_empty() {
            break;
        }
        let pictures: Vec<(String, Option<image::RgbImage>)> = std::thread::scope(|scope| {
            let decoding: Vec<_> = batch
                .into_iter()
                .map(|path| scope.spawn(move || { let picture = crate::ai::picture(library, &path); (path, picture) }))
                .collect();
            decoding.into_iter().filter_map(|thread| thread.join().ok()).collect()
        });
        let readable: Vec<image::RgbImage> = pictures.iter().filter_map(|(_, p)| p.clone()).collect();
        let mut scores = ai.sensitive.with(ai, |rater| rater.scores(&readable))?.into_iter();
        let rows: Vec<(String, f64)> = pictures
            .iter()
            .map(|(path, picture)| match picture {
                Some(_) => (path.clone(), f64::from(scores.next().unwrap_or(0.0))),
                None => (path.clone(), -1.0),
            })
            .collect();
        unreadable += pictures.iter().filter(|(_, p)| p.is_none()).count();
        rated += readable.len();
        runtime.block_on(store.put_sensitivity(&model, &rows, &cleanroom_core::util::now()))?;
        callback("sensitive", already as usize + rated + unreadable, images as usize, "Looking for sensitive pictures");
    }
    ai.invalidate();
    let (_, _, flagged) = runtime.block_on(store.sensitivity_progress(&model, f64::from(SENSITIVE)))?;
    let sent = runtime.block_on(apply(store, ai)).unwrap_or(0);
    Ok(serde_json::json!({"rated": rated, "unreadable": unreadable, "sensitive": flagged, "sent_to_albums": sent}).to_string())
}

// ------------------------------------------------------------------ classification

/// For each label, the photos that carry it, best first, from `scores[photo][label]`. Labels are independent: a
/// photo carries every label it clearly stands out for, compared with the rest of the library (a car selfie can be
/// both), so a label of one's own never has to compete with the others; and a label nothing matches stays empty
/// instead of offering the least bad photos.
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
        for (label, list) in out.iter_mut().enumerate() {
            let standing = (row[label] - mean[label]) / spread[label];
            if standing >= LABEL_SPREADS {
                list.push((standing, photo));
            }
        }
    }
    for list in &mut out {
        list.sort_by(|a, b| b.0.total_cmp(&a.0));
    }
    out
}

/// Each described label's vector: the mean of its phrases' vectors. Blocking.
fn label_vectors(ai: &Ai, labels: &[LabelRow]) -> Result<Vec<Vec<f32>>> {
    ai.with_embedder(|embedder| {
        labels
            .iter()
            .map(|label| {
                let mut sum: Vec<f32> = Vec::new();
                for prompt in &label.prompts {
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

/// Every label's photos, cached until the index, the ratings or the labels change.
pub(crate) async fn classes(store: &Store, ai: &Arc<Ai>) -> Result<Classes> {
    if let Some(classes) = ai.classes.read().unwrap().clone() {
        return Ok(classes);
    }
    let labels = store.labels().await?;
    let mut classes: HashMap<i64, Vec<(f32, f32, String)>> = HashMap::new();
    let described: Vec<LabelRow> = labels.iter().filter(|l| l.kind == SEARCH && !l.prompts.is_empty()).cloned().collect();
    if !described.is_empty() && ai.installed() {
        let vectors = ai.vectors(store).await?;
        let (worker, rows) = (ai.clone(), described.clone());
        let label_vectors = tokio::task::spawn_blocking(move || label_vectors(&worker, &rows))
            .await
            .map_err(|e| anyhow!("{e}"))??;
        let scores: Vec<Vec<f32>> = vectors
            .iter()
            .map(|(_, vector)| label_vectors.iter().map(|label| cleanroom_ai::similarity(label, vector)).collect())
            .collect();
        for (index, list) in classify(&scores, described.len()).into_iter().enumerate() {
            let photos = list.into_iter().map(|(standing, photo)| (standing, scores[photo][index], vectors[photo].0.clone()));
            classes.insert(described[index].id, photos.collect());
        }
    }
    let flagged = store.sensitive_photos(&ai.sensitive.model(), f64::from(SENSITIVE)).await?;
    for label in labels.iter().filter(|l| l.kind == DETECTOR) {
        classes.insert(label.id, flagged.iter().map(|(path, score)| (*score as f32, *score as f32, path.clone())).collect());
    }
    let classes: Classes = Arc::new(classes);
    *ai.classes.write().unwrap() = Some(classes.clone());
    Ok(classes)
}

/// Sends each rule's new photos to its album (manual and event albums only); returns how many were sent.
pub(crate) async fn apply(store: &Store, ai: &Arc<Ai>) -> Result<usize> {
    let classes = classes(store, ai).await?;
    let mut sent = 0;
    for label in store.labels().await? {
        let Some(album) = label.album_id else { continue };
        if store.album(album).await?.is_none_or(|a| a.kind == "smart") {
            continue;
        }
        let already = store.rule_matches(label.id).await?;
        let fresh: Vec<String> = classes
            .get(&label.id)
            .map(|list| list.iter().map(|(_, _, path)| path.clone()).filter(|path| !already.contains(path)).collect())
            .unwrap_or_default();
        if fresh.is_empty() {
            continue;
        }
        sent += store.add_to_album(album, &fresh).await? as usize;
        store.record_rule_matches(label.id, &fresh).await?;
    }
    Ok(sent)
}

/// Photos to blur: those of every label that blurs.
pub(crate) async fn blurred(store: &Store, ai: &Arc<Ai>) -> Result<std::collections::HashSet<String>> {
    let classes = classes(store, ai).await?;
    Ok(store
        .labels()
        .await?
        .into_iter()
        .filter(|label| label.blur)
        .flat_map(|label| classes.get(&label.id).cloned().unwrap_or_default())
        .map(|(_, _, path)| path)
        .collect())
}

// ------------------------------------------------------------------ routes

fn count(label: &LabelRow, classes: &Classes) -> LabelCount {
    LabelCount {
        id: label.id.to_string(),
        name: label.name.clone(),
        count: classes.get(&label.id).map_or(0, |list| list.len() as i64),
        kind: label.kind.clone(),
        prompts: label.prompts.clone(),
        blur: label.blur,
        album_id: label.album_id,
    }
}

fn unknown() -> Failure {
    Failure(StatusCode::NOT_FOUND, "Unknown label".into())
}

pub async fn labels(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<Vec<LabelCount>>, Failure> {
    caller.require(Scope::Read)?;
    let classes = classes(&state.store, &state.ai).await?;
    Ok(Json(state.store.labels().await?.iter().map(|label| count(label, &classes)).collect()))
}

#[derive(Deserialize)]
pub struct LabelQuery {
    limit: Option<usize>,
}

pub async fn label(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                   Query(query): Query<LabelQuery>) -> Result<Json<SearchResults>, Failure> {
    caller.require(Scope::Read)?;
    if !state.store.labels().await?.iter().any(|l| l.id == id) {
        return Err(unknown());
    }
    let classes = classes(&state.store, &state.ai).await?;
    let hidden = crate::albums::hidden_photos(&state, caller.user_id).await?;
    let mut list = classes.get(&id).cloned().unwrap_or_default();
    list.retain(|(_, _, path)| !hidden.contains(path));
    let chosen: Vec<&(f32, f32, String)> = list.iter().take(query.limit.unwrap_or(120).clamp(1, 1000)).collect();
    let paths: Vec<String> = chosen.iter().map(|(_, _, path)| path.clone()).collect();
    let scores: HashMap<&String, f32> = chosen.iter().map(|(_, score, path)| (path, *score)).collect();
    let hits = state.store.media_by_paths(&paths).await?
        .into_iter()
        .map(|item| SearchHit { score: scores[&item.path], item })
        .collect();
    let (indexed, images) = state.store.index_progress(&state.ai.model()).await?;
    Ok(Json(SearchResults { hits, indexed, images }))
}

/// Checks a label's name and phrases.
fn checked(request: &SaveLabel) -> Result<(), Failure> {
    let bad = |message: &str| Err(Failure(StatusCode::BAD_REQUEST, message.into()));
    if request.name.as_deref().is_some_and(|n| n.trim().is_empty() || n.chars().count() > 60) {
        return bad("A label's name has 1 to 60 characters");
    }
    if let Some(prompts) = &request.prompts {
        let prompts: Vec<&String> = prompts.iter().filter(|p| !p.trim().is_empty()).collect();
        if prompts.is_empty() || prompts.len() > 10 || prompts.iter().any(|p| p.chars().count() > 200) {
            return bad("Describe the label with 1 to 10 phrases of at most 200 characters");
        }
    }
    Ok(())
}

async fn destination(state: &AppState, album: Option<i64>) -> Result<Option<Option<i64>>, Failure> {
    match album {
        None => Ok(None),
        Some(0) => Ok(Some(None)),
        Some(id) => match state.store.album(id).await? {
            Some(album) if album.kind != "smart" => Ok(Some(Some(id))),
            Some(_) => Err(Failure(StatusCode::BAD_REQUEST, "A smart album follows its own search: choose another".into())),
            None => Err(Failure(StatusCode::NOT_FOUND, "Album not found".into())),
        },
    }
}

/// Applies the rules in the background after a change, so that the answer does not wait for them.
fn reapply(state: &Arc<AppState>) {
    state.ai.invalidate();
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(error) = apply(&state.store, &state.ai).await {
            log::warn!("Applying the content rules: {error:#}");
        }
    });
}

pub async fn create(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<SaveLabel>)
                    -> Result<(StatusCode, Json<LabelCount>), Failure> {
    caller.require(Scope::Organise)?;
    checked(&request)?;
    let name = request.name.as_deref().map(str::trim).filter(|n| !n.is_empty())
        .ok_or_else(|| Failure(StatusCode::BAD_REQUEST, "Give the label a name".into()))?;
    let prompts: Vec<String> = request.prompts.clone().unwrap_or_default().into_iter()
        .map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect();
    if prompts.is_empty() {
        return Err(Failure(StatusCode::BAD_REQUEST, "Describe the label with at least one phrase".into()));
    }
    let album = destination(&state, request.album_id).await?.flatten();
    let position = state.store.labels().await?.iter().map(|l| l.position + 1).max().unwrap_or(0);
    let id = state.store
        .create_label(name, SEARCH, &prompts, request.blur.unwrap_or(false), album, position, &cleanroom_core::util::now())
        .await?;
    reapply(&state);
    let classes = classes(&state.store, &state.ai).await?;
    let label = state.store.labels().await?.into_iter().find(|l| l.id == id).ok_or_else(unknown)?;
    Ok((StatusCode::CREATED, Json(count(&label, &classes))))
}

pub async fn update(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                    Json(request): Json<SaveLabel>) -> Result<Json<LabelCount>, Failure> {
    caller.require(Scope::Organise)?;
    checked(&request)?;
    let label = state.store.labels().await?.into_iter().find(|l| l.id == id).ok_or_else(unknown)?;
    let prompts: Option<Vec<String>> = request.prompts.as_ref().map(|p| {
        p.iter().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()
    });
    if label.kind == DETECTOR && prompts.is_some() {
        return Err(Failure(StatusCode::BAD_REQUEST, "This label comes from the detector: it has no phrases".into()));
    }
    let album = destination(&state, request.album_id).await?;
    let name = request.name.as_deref().map(str::trim);
    state.store.update_label(id, name, prompts.as_deref(), request.blur, album).await?;
    reapply(&state);
    let classes = classes(&state.store, &state.ai).await?;
    let label = state.store.labels().await?.into_iter().find(|l| l.id == id).ok_or_else(unknown)?;
    Ok(Json(count(&label, &classes)))
}

pub async fn remove(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                    -> Result<StatusCode, Failure> {
    caller.require(Scope::Organise)?;
    if !state.store.remove_label(id).await? {
        return Err(unknown());
    }
    state.ai.invalidate();
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/v1/sensitive`: the photos to blur.
pub async fn blurred_photos(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<Vec<String>>, Failure> {
    caller.require(Scope::Read)?;
    let hidden = crate::albums::hidden_photos(&state, caller.user_id).await?;
    let mut paths: Vec<String> =
        blurred(&state.store, &state.ai).await?.into_iter().filter(|path| !hidden.contains(path)).collect();
    paths.sort();
    Ok(Json(paths))
}

pub async fn status(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<SensitiveStatus>, Failure> {
    caller.require(Scope::Read)?;
    let (scanned, images, flagged) =
        state.store.sensitivity_progress(&state.ai.sensitive.model(), f64::from(SENSITIVE)).await?;
    #[cfg(feature = "onnx")]
    let spec = cleanroom_ai::nsfw::NSFW_MODEL;
    #[cfg(feature = "onnx")]
    let (label, licence, size) = (spec.label.to_string(), spec.licence.to_string(), spec.size());
    #[cfg(not(feature = "onnx"))]
    let (label, licence, size) = (String::new(), String::new(), 0);
    Ok(Json(SensitiveStatus {
        available: Ai::available(),
        installed: state.ai.sensitive.installed(&state.ai),
        label,
        licence,
        size,
        scanned,
        images,
        sensitive: flagged,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photos_carry_every_label_they_stand_out_for_and_empty_labels_stay_empty() {
        // 100 photos and three labels: photos 0-4 stand out for label 0, 5-9 for label 1, photo 10 for both, and
        // nothing for label 2.
        let scores: Vec<Vec<f32>> = (0..100)
            .map(|i| match i {
                0..=4 => vec![0.30, 0.20, 0.20],
                5..=9 => vec![0.20, 0.31, 0.20],
                10 => vec![0.30, 0.31, 0.20],
                _ => vec![0.20 + (i % 3) as f32 * 0.002, 0.20, 0.20 + (i % 2) as f32 * 0.002],
            })
            .collect();
        let classes = classify(&scores, 3);
        assert_eq!(classes[0].iter().map(|(_, p)| *p).collect::<std::collections::BTreeSet<_>>(), [0, 1, 2, 3, 4, 10].into());
        assert_eq!(classes[1].iter().map(|(_, p)| *p).collect::<std::collections::BTreeSet<_>>(), [5, 6, 7, 8, 9, 10].into());
        assert!(classes[2].is_empty(), "no photo stands out for it");
        assert!(classify(&[], 3).iter().all(Vec::is_empty));
    }
}
