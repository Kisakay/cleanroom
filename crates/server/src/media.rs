//! The viewer's routes: a large preview, the original file (with ranges, so videos play and seek), a photo's details
//! with the people in it, and favourites and ratings.

use std::sync::Arc;

use anyhow::anyhow;
use axum::body::Body;
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use cleanroom_api::{MediaDetails, MediaItem, Scope, UpdateMedia};
use serde::Deserialize;
use tower::ServiceExt;

use crate::auth::Caller;
use crate::{AppState, Failure};

/// Long side of a preview.
const PREVIEW: u32 = 1600;

#[derive(Deserialize)]
pub struct PathQuery {
    path: String,
    /// A heavily blurred version (photos of labels that blur): `blur=1` or `blur=true`.
    #[serde(default)]
    blur: Option<String>,
}

/// Whether a `blur` query value asks for blurring.
pub(crate) fn wants_blur(value: Option<&str>) -> bool {
    value.is_some_and(|v| !matches!(v, "" | "0" | "false"))
}

/// A picture made unrecognisable: shrunk to 24 px on its long side, then enlarged back with smooth interpolation.
fn blur_jpeg(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let picture = image::load_from_memory(bytes)?.to_rgb8();
    let (w, h) = picture.dimensions();
    let scale = 24.0 / w.max(h).max(1) as f32;
    let tiny = image::imageops::resize(&picture, ((w as f32 * scale) as u32).max(1), ((h as f32 * scale) as u32).max(1),
                                       image::imageops::FilterType::Triangle);
    let blurred = image::imageops::resize(&tiny, w, h, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).encode_image(&blurred)?;
    Ok(out)
}

/// The blurred version of a JPEG response.
pub(crate) async fn blur_response(response: Response) -> Result<Response, Failure> {
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024 * 1024).await.map_err(|e| anyhow!("{e}"))?;
    let blurred = tokio::task::spawn_blocking(move || blur_jpeg(&bytes)).await.map_err(|e| anyhow!("{e}"))??;
    Ok(Response::from_parts(parts, Body::from(blurred)))
}

fn source(state: &AppState, path: &str) -> Result<std::path::PathBuf, Failure> {
    let source = crate::library_media(&state.library, path)
        .ok_or_else(|| Failure(StatusCode::BAD_REQUEST, "Invalid media path".into()))?;
    if !source.is_file() {
        return Err(Failure(StatusCode::NOT_FOUND, "Media not found".into()));
    }
    Ok(source)
}

/// Builds (or rereads) a photo's 1600 px preview, cached under the library's .cleanroom folder. Videos get their
/// thumbnail (the viewer plays the original).
fn preview_file(library: &std::path::Path, source: &std::path::Path) -> Option<std::path::PathBuf> {
    use cleanroom_core::imaging;
    if cleanroom_core::media::is_video(source) {
        return cleanroom_core::thumbnails::thumbnail_file(library, source);
    }
    let key = cleanroom_core::media::thumbnail_key(source).ok()?;
    let cached = library.join(".cleanroom").join("previews").join(format!("{key}.jpg"));
    if cached.is_file() {
        return Some(cached);
    }
    let orientation = if imaging::decoder_orients(source) {
        None
    } else {
        imaging::read_exif(source).and_then(|exif| exif.orientation)
    };
    let decoded = imaging::decode(source, Some((PREVIEW * 2, PREVIEW * 2))).ok()?;
    let (w, h) = imaging::fit_size(decoded.width(), decoded.height(), PREVIEW, PREVIEW);
    let resized = decoded.resize(w, h, image::imageops::FilterType::Lanczos3);
    let upright = imaging::apply_orientation(resized, orientation).to_rgb8();
    std::fs::create_dir_all(cached.parent()?).ok()?;
    imaging::save_jpeg(&upright, &cached, 85).ok()?;
    Some(cached)
}

pub async fn preview(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<PathQuery>)
                     -> Result<Response, Failure> {
    caller.require(Scope::Read)?;
    crate::albums::deny_hidden(&state, caller.user_id, &query.path).await?;
    let source = source(&state, &query.path)?;
    let library = state.library.clone();
    let file = tokio::task::spawn_blocking(move || preview_file(&library, &source))
        .await
        .map_err(|e| anyhow!("preview task: {e}"))?
        .ok_or_else(|| Failure(StatusCode::UNPROCESSABLE_ENTITY, "No preview available for this file".into()))?;
    let bytes = tokio::fs::read(&file).await.map_err(anyhow::Error::from)?;
    let response = ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, max-age=86400")], bytes)
        .into_response();
    if wants_blur(query.blur.as_deref()) { blur_response(response).await } else { Ok(response) }
}

/// The original file, as it is in the library. Ranges are honoured, so videos play and seek in the browser.
pub async fn original(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<PathQuery>,
                      request: Request) -> Result<Response, Failure> {
    caller.require(Scope::Read)?;
    crate::albums::deny_hidden(&state, caller.user_id, &query.path).await?;
    let source = source(&state, &query.path)?;
    let name = source.file_name().and_then(|n| n.to_str()).unwrap_or("media").replace('"', "");
    let mut response = tower_http::services::ServeFile::new(&source)
        .oneshot(request)
        .await
        .map_err(|e| anyhow!("{e}"))?
        .map(Body::new);
    if let Ok(value) = HeaderValue::from_str(&format!("inline; filename=\"{name}\"")) {
        response.headers_mut().insert(header::CONTENT_DISPOSITION, value);
    }
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
    Ok(response)
}

async fn item(state: &AppState, path: &str) -> Result<MediaItem, Failure> {
    state.store.media_by_paths(&[path.to_string()]).await?
        .pop()
        .ok_or_else(|| Failure(StatusCode::NOT_FOUND, "Media not found".into()))
}

pub async fn details(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<PathQuery>)
                     -> Result<Json<MediaDetails>, Failure> {
    caller.require(Scope::Read)?;
    crate::albums::deny_hidden(&state, caller.user_id, &query.path).await?;
    let item = item(&state, &query.path).await?;
    let faces = state.store.faces_in(&query.path).await?;
    Ok(Json(MediaDetails { item, faces }))
}

pub async fn update(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<UpdateMedia>)
                    -> Result<Json<MediaItem>, Failure> {
    caller.require(Scope::Organise)?;
    crate::albums::deny_hidden(&state, caller.user_id, &request.path).await?;
    if request.rating.is_some_and(|r| !(0..=5).contains(&r)) {
        return Err(Failure(StatusCode::BAD_REQUEST, "A rating goes from 0 to 5".into()));
    }
    if !state.store.update_media(&request.path, request.favorite, request.rating).await? {
        return Err(Failure(StatusCode::NOT_FOUND, "Media not found".into()));
    }
    Ok(Json(item(&state, &request.path).await?))
}
