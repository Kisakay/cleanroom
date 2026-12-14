//! Cleanroom server: an HTTP API in front of one library.
//!
//! Until authentication exists (roadmap phase 1), the server only accepts a loopback address: it is reachable
//! from this computer and nowhere else.

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use cleanroom_api::{ApiError, Health, LibraryStats, MediaPage, MediaQuery};
use cleanroom_store::Store;
use serde::Deserialize;

/// Default address: loopback only.
pub const DEFAULT_BIND: &str = "127.0.0.1:8740";

pub struct AppState {
    pub library: PathBuf,
    pub store: Store,
}

/// Opens a library for serving: the engine upgrades it first (folder names, legacy schema), exactly as the
/// desktop app does, then the store connects and applies its own migrations.
pub async fn open(library: &Path, database_url: Option<&str>) -> Result<AppState> {
    let library = library.to_path_buf();
    let path = library.clone();
    tokio::task::spawn_blocking(move || cleanroom_core::sorter::PhotoSorter::open(&path).map(drop))
        .await
        .context("library upgrade task")??;
    let store = match database_url {
        Some(url) => Store::connect(url).await?,
        None => Store::open_library(&library).await?,
    };
    store.migrate().await?;
    Ok(AppState { library, store })
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/media", get(media))
        .route("/api/v1/thumbnail", get(thumbnail))
        .with_state(state)
}

/// Serves until Ctrl+C. Refuses any address other than loopback while authentication does not exist.
pub async fn serve(state: AppState, bind: SocketAddr) -> Result<()> {
    if !bind.ip().is_loopback() {
        return Err(anyhow!(
            "Refusing to listen on {bind}: network access requires authentication, which is not available yet. \
             Use a loopback address such as {DEFAULT_BIND}."
        ));
    }
    let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("listening on {bind}"))?;
    log::info!("Serving {} on http://{bind}", state.library.display());
    axum::serve(listener, router(Arc::new(state)))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

// ------------------------------------------------------------------ handlers

struct Failure(StatusCode, String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        log::error!("Request failed: {error:#}");
        Failure(StatusCode::INTERNAL_SERVER_ERROR, "Internal error (see the server log)".into())
    }
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Health> {
    Json(Health {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        database: state.store.backend().as_str().into(),
    })
}

async fn stats(State(state): State<Arc<AppState>>) -> Result<Json<LibraryStats>, Failure> {
    Ok(Json(state.store.stats().await?))
}

async fn media(State(state): State<Arc<AppState>>, Query(query): Query<MediaQuery>) -> Result<Json<MediaPage>, Failure> {
    Ok(Json(state.store.media_page(&query).await?))
}

#[derive(Deserialize)]
struct ThumbnailQuery {
    path: String,
}

/// Media path of the library, refused unless it is a plain relative path under dedup or duplicates.
fn library_media(library: &Path, relative: &str) -> Option<PathBuf> {
    let path = Path::new(relative);
    let mut components = path.components();
    let first = components.next()?;
    let allowed = matches!(first, Component::Normal(name) if name == "dedup" || name == "duplicates");
    let plain = path.components().all(|c| matches!(c, Component::Normal(_)));
    (allowed && plain).then(|| library.join(path))
}

async fn thumbnail(State(state): State<Arc<AppState>>, Query(query): Query<ThumbnailQuery>) -> Result<Response, Failure> {
    let Some(source) = library_media(&state.library, &query.path) else {
        return Err(Failure(StatusCode::BAD_REQUEST, "Invalid media path".into()));
    };
    if !source.is_file() {
        return Err(Failure(StatusCode::NOT_FOUND, "Media not found".into()));
    }
    let library = state.library.clone();
    let file = tokio::task::spawn_blocking(move || cleanroom_core::thumbnails::thumbnail_file(&library, &source))
        .await
        .map_err(|error| anyhow!("thumbnail task: {error}"))?
        .ok_or_else(|| Failure(StatusCode::UNPROCESSABLE_ENTITY, "No preview available for this file".into()))?;
    let bytes = tokio::fs::read(&file).await.map_err(anyhow::Error::from)?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, max-age=86400")], bytes)
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::library_media;
    use std::path::Path;

    #[test]
    fn only_plain_paths_under_dedup_or_duplicates_are_served() {
        let library = Path::new("/library");
        assert!(library_media(library, "dedup/2024/07/a.jpg").is_some());
        assert!(library_media(library, "duplicates/a.jpg").is_some());
        for refused in ["../etc/passwd", "dedup/../../etc/passwd", "/etc/passwd", ".cleanroom/catalogue.sqlite",
                        "inbox/a.jpg", ""] {
            assert!(library_media(library, refused).is_none(), "{refused}");
        }
    }
}
