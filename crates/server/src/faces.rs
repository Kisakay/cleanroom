//! Face recognition: the scanning job, grouping faces into people, and the people routes.
//!
//! Faces are biometric data: scanning only starts when someone runs the job, faces never leave the server, an
//! administrator can erase every face and person at once (`DELETE /api/v1/faces`), and that erasure is audited.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use cleanroom_ai::FindFaces;
use cleanroom_api::{FaceStatus, MediaPage, MergePeople, Person, Scope, UpdatePerson};
use cleanroom_core::util::{Callback, Cancelled, Flag};
use cleanroom_store::people::NewFace;
use cleanroom_store::Store;
use serde::Deserialize;

use crate::ai::Ai;
use crate::auth::{utc, Caller};
use crate::{AppState, Failure};

/// Cosine similarity from which two faces are taken for the same person (OpenCV's threshold for SFace).
const SAME_PERSON: f32 = 0.363;
/// Long side of the picture faces are looked for in.
const LONG_SIDE: f32 = 960.0;
const BATCH: usize = 16;
/// People with fewer faces are not listed by default (strangers in the background).
const DEFAULT_MIN_FACES: i64 = 3;

/// The face finder, loaded on first use (or set by tests).
#[derive(Default)]
pub struct FaceFinder {
    finder: Mutex<Option<Box<dyn FindFaces>>>,
}

impl FaceFinder {
    pub fn set(&self, finder: Box<dyn FindFaces>) {
        *self.finder.lock().unwrap() = Some(finder);
    }

    fn with<R>(&self, ai: &Ai, work: impl FnOnce(&mut dyn FindFaces) -> Result<R>) -> Result<R> {
        let mut slot = self.finder.lock().unwrap();
        if slot.is_none() {
            *slot = Some(load(ai)?);
        }
        work(slot.as_mut().expect("loaded above").as_mut())
    }

    pub fn model(&self) -> String {
        self.finder.lock().unwrap().as_ref().map_or_else(|| default_model().to_string(), |f| f.model().to_string())
    }

    pub fn installed(&self, ai: &Ai) -> bool {
        self.finder.lock().unwrap().is_some() || installed(ai)
    }
}

#[cfg(feature = "onnx")]
fn default_model() -> &'static str {
    cleanroom_ai::faces::FACE_MODELS.id
}

#[cfg(not(feature = "onnx"))]
fn default_model() -> &'static str {
    "faces-yunet-sface"
}

#[cfg(feature = "onnx")]
fn installed(ai: &Ai) -> bool {
    cleanroom_ai::faces::FACE_MODELS.installed(&ai.models)
}

#[cfg(not(feature = "onnx"))]
fn installed(_ai: &Ai) -> bool {
    false
}

#[cfg(feature = "onnx")]
fn load(ai: &Ai) -> Result<Box<dyn FindFaces>> {
    if !installed(ai) {
        bail!("The face models are not installed yet: install them from the dashboard (administrators)");
    }
    Ok(Box::new(cleanroom_ai::faces::FaceModels::load(&ai.models, ai.threads)?))
}

#[cfg(not(feature = "onnx"))]
fn load(_ai: &Ai) -> Result<Box<dyn FindFaces>> {
    bail!("This server was built without the AI runtime")
}

/// A photo upright, long side at most 960 px (the size faces are found and shown at). Read-only.
fn upright(library: &Path, path: &str) -> Option<image::RgbImage> {
    use cleanroom_core::imaging;
    let source = crate::library_media(library, path)?;
    let orientation = if imaging::decoder_orients(&source) {
        None
    } else {
        imaging::read_exif(&source).and_then(|exif| exif.orientation)
    };
    let decoded = imaging::decode(&source, Some((1280, 1280))).ok()?;
    let (w, h) = (decoded.width(), decoded.height());
    let scale = LONG_SIDE / w.max(h).max(1) as f32;
    let reduced = if scale < 1.0 {
        decoded.resize((w as f32 * scale) as u32, (h as f32 * scale) as u32, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    Some(imaging::apply_orientation(reduced, orientation).to_rgb8())
}

// ------------------------------------------------------------------ jobs (blocking, on the job worker's thread)

pub fn install(ai: &Ai, runtime: &tokio::runtime::Handle, callback: Callback, cancel: Flag) -> Result<String> {
    #[cfg(feature = "onnx")]
    {
        let spec = cleanroom_ai::faces::FACE_MODELS;
        let total = spec.size();
        let result = runtime.block_on(cleanroom_ai::install(&ai.models, &spec, |done, _| {
            callback("download", (done / 1_000_000) as usize, (total / 1_000_000) as usize, "Downloading the face models");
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

/// Attaches every unassigned face to the closest person (by their faces' mean vector), or to a new person.
async fn group(store: &Store, model: &str) -> Result<(usize, usize)> {
    let mut sums: std::collections::HashMap<i64, Vec<f32>> = std::collections::HashMap::new();
    for (person, bytes) in store.assigned_faces(model).await? {
        let vector = cleanroom_ai::from_bytes(&bytes);
        let sum = sums.entry(person).or_insert_with(|| vec![0.0; vector.len()]);
        sum.iter_mut().zip(&vector).for_each(|(s, v)| *s += v);
    }
    let mut centroids: Vec<(i64, Vec<f32>, Vec<f32>)> =
        sums.into_iter().map(|(person, sum)| (person, cleanroom_ai::normalise(sum.clone()), sum)).collect();
    let (mut attached, mut created) = (0, 0);
    for (face, bytes) in store.unassigned_faces(model).await? {
        let vector = cleanroom_ai::from_bytes(&bytes);
        let best = centroids
            .iter_mut()
            .map(|entry| (cleanroom_ai::similarity(&entry.1, &vector), entry))
            .max_by(|a, b| a.0.total_cmp(&b.0));
        match best {
            Some((score, entry)) if score >= SAME_PERSON => {
                store.assign_face(face, entry.0).await?;
                entry.2.iter_mut().zip(&vector).for_each(|(s, v)| *s += v);
                entry.1 = cleanroom_ai::normalise(entry.2.clone());
                attached += 1;
            }
            _ => {
                let person = store.create_person(&cleanroom_core::util::now()).await?;
                store.assign_face(face, person).await?;
                centroids.push((person, vector.clone(), vector));
                created += 1;
            }
        }
    }
    Ok((attached, created))
}

/// Finds faces in every photo not scanned yet (decoded from the original), then groups them into people.
pub fn scan(library: &Path, store: &Store, ai: &Ai, runtime: &tokio::runtime::Handle, callback: Callback,
            cancel: Flag, pause: Flag) -> Result<String> {
    ai.faces.with(ai, |_| Ok(()))?;
    let model = ai.faces.model();
    let (already, images) = runtime.block_on(store.face_progress(&model))?;
    let (mut scanned, mut found, mut unreadable) = (0usize, 0usize, 0usize);
    loop {
        while pause.is_set() && !cancel.is_set() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if cancel.is_set() {
            return Err(Cancelled("cancelled".into()).into());
        }
        let batch = runtime.block_on(store.unscanned_faces(&model, BATCH as i64))?;
        if batch.is_empty() {
            break;
        }
        let pictures: Vec<(String, Option<image::RgbImage>)> = std::thread::scope(|scope| {
            let decoding: Vec<_> = batch
                .into_iter()
                .map(|path| scope.spawn(move || { let picture = upright(library, &path); (path, picture) }))
                .collect();
            decoding.into_iter().filter_map(|thread| thread.join().ok()).collect()
        });
        for (path, picture) in pictures {
            let faces = match picture {
                Some(picture) => ai.faces.with(ai, |finder| finder.faces(&picture))?,
                None => {
                    unreadable += 1;
                    Vec::new()
                }
            };
            found += faces.len();
            let rows: Vec<NewFace> = faces
                .into_iter()
                .map(|face| NewFace {
                    area: face.area.map(f64::from),
                    score: f64::from(face.score),
                    vector: cleanroom_ai::to_bytes(&face.vector),
                })
                .collect();
            runtime.block_on(store.add_faces(&model, &path, &rows, &cleanroom_core::util::now()))?;
            scanned += 1;
        }
        callback("faces", already as usize + scanned, images as usize, "Looking for faces");
    }
    let (attached, people) = runtime.block_on(group(store, &model))?;
    runtime.block_on(store.prune_faces())?;
    Ok(serde_json::json!({
        "scanned": scanned, "faces": found, "unreadable": unreadable, "attached": attached, "new_people": people,
    })
    .to_string())
}

// ------------------------------------------------------------------ routes

pub async fn status(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<FaceStatus>, Failure> {
    caller.require(Scope::Read)?;
    let (scanned, images) = state.store.face_progress(&state.ai.faces.model()).await?;
    let people = state.store.people(DEFAULT_MIN_FACES, false).await?.len() as i64;
    #[cfg(feature = "onnx")]
    let spec = cleanroom_ai::faces::FACE_MODELS;
    #[cfg(feature = "onnx")]
    let (label, licence, size) = (spec.label.to_string(), spec.licence.to_string(), spec.size());
    #[cfg(not(feature = "onnx"))]
    let (label, licence, size) = (String::new(), String::new(), 0);
    Ok(Json(FaceStatus {
        available: Ai::available(),
        installed: state.ai.faces.installed(&state.ai),
        label,
        licence,
        size,
        scanned,
        images,
        people,
    }))
}

#[derive(Deserialize)]
pub struct PeopleQuery {
    min: Option<i64>,
    #[serde(default)]
    hidden: bool,
}

pub async fn people(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<PeopleQuery>)
                    -> Result<Json<Vec<Person>>, Failure> {
    caller.require(Scope::Read)?;
    Ok(Json(state.store.people(query.min.unwrap_or(DEFAULT_MIN_FACES).max(1), query.hidden).await?))
}

fn no_person() -> Failure {
    Failure(StatusCode::NOT_FOUND, "Person not found".into())
}

#[derive(Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    offset: i64,
    limit: Option<i64>,
}

pub async fn photos(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                    Query(query): Query<PageQuery>) -> Result<Json<MediaPage>, Failure> {
    caller.require(Scope::Read)?;
    state.store.person(id).await?.ok_or_else(no_person)?;
    let hidden = crate::albums::hidden_albums(&state, caller.user_id).await?;
    Ok(Json(state.store.person_photos(id, query.offset, query.limit.unwrap_or(cleanroom_api::DEFAULT_PAGE), &hidden).await?))
}

pub async fn update(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                    Json(request): Json<UpdatePerson>) -> Result<Json<Person>, Failure> {
    caller.require(Scope::Organise)?;
    state.store.person(id).await?.ok_or_else(no_person)?;
    let name = request.name.as_deref().map(str::trim);
    if name.is_some_and(|n| n.is_empty() || n.chars().count() > 80) {
        return Err(Failure(StatusCode::BAD_REQUEST, "A name has 1 to 80 characters".into()));
    }
    state.store.update_person(id, name, request.hidden).await?;
    Ok(Json(state.store.person(id).await?.ok_or_else(no_person)?))
}

pub async fn merge(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                   Json(request): Json<MergePeople>) -> Result<Json<Person>, Failure> {
    caller.require(Scope::Organise)?;
    if id == request.into {
        return Err(Failure(StatusCode::BAD_REQUEST, "A person cannot be merged into themselves".into()));
    }
    state.store.person(id).await?.ok_or_else(no_person)?;
    state.store.person(request.into).await?.ok_or_else(no_person)?;
    state.store.merge_people(id, request.into).await?;
    Ok(Json(state.store.person(request.into).await?.ok_or_else(no_person)?))
}

/// A face cropped from its photo with some margin, 160 px square, JPEG.
pub async fn thumbnail(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                       -> Result<Response, Failure> {
    caller.require(Scope::Read)?;
    let (path, area) = state.store.face(id).await?.ok_or_else(|| Failure(StatusCode::NOT_FOUND, "Face not found".into()))?;
    crate::albums::deny_hidden(&state, caller.user_id, &path).await?;
    let library = state.library.clone();
    let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let picture = upright(&library, &path).ok_or_else(|| anyhow!("the photo cannot be read"))?;
        let (w, h) = (picture.width() as f64, picture.height() as f64);
        let side = (area[2] * w).max(area[3] * h) * 1.6;
        let (cx, cy) = ((area[0] + area[2] / 2.0) * w, (area[1] + area[3] / 2.0) * h);
        let x = (cx - side / 2.0).clamp(0.0, (w - 1.0).max(0.0)) as u32;
        let y = (cy - side / 2.0).clamp(0.0, (h - 1.0).max(0.0)) as u32;
        let side = (side as u32).min(picture.width() - x).min(picture.height() - y).max(1);
        let crop = image::imageops::crop_imm(&picture, x, y, side, side).to_image();
        let small = image::imageops::resize(&crop, 160, 160, image::imageops::FilterType::Triangle);
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&small)?;
        Ok(out)
    })
    .await
    .map_err(|e| anyhow!("{e}"))??;
    Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, max-age=3600")], bytes).into_response())
}

/// Erases every face and person (administrators). The photos are untouched; a later scan starts over.
pub async fn erase(State(state): State<Arc<AppState>>, caller: Caller) -> Result<StatusCode, Failure> {
    caller.require(Scope::Admin)?;
    state.store.erase_faces().await?;
    let _ = state.store
        .audit(&utc(chrono::Duration::zero()), Some(caller.user_id), "faces_erased", Some("every face and person"))
        .await;
    Ok(StatusCode::NO_CONTENT)
}
