//! Cleanroom server: an HTTP API in front of one library.
//!
//! Until authentication exists (roadmap phase 1), the server only accepts a loopback address: it is reachable
//! from this computer and nowhere else.

pub mod auth;
pub mod jobs;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use auth::{AuthState, Caller};
use cleanroom_api::{ApiError, Health, Job, JobKind, JobRequest, LibraryStats, MediaPage, MediaQuery, Scope};
use cleanroom_store::Store;
use jobs::Jobs;
use serde::Deserialize;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};

/// Default address: loopback only.
pub const DEFAULT_BIND: &str = "127.0.0.1:8740";

pub struct AppState {
    pub library: PathBuf,
    pub store: Store,
    pub jobs: Arc<Jobs>,
    pub auth: AuthState,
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
    let jobs = Jobs::start(library.clone(), store.clone()).await?;
    let auth = AuthState::load(&store).await?;
    Ok(AppState { library, store, jobs, auth })
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/media", get(media))
        .route("/api/v1/thumbnail", get(thumbnail))
        .route("/api/v1/jobs", get(list_jobs).post(submit_job))
        .route("/api/v1/jobs/{id}", get(job))
        .route("/api/v1/jobs/{id}/cancel", post(cancel_job))
        .route("/api/v1/jobs/{id}/pause", post(pause_job))
        .route("/api/v1/jobs/{id}/resume", post(resume_job))
        .route("/api/v1/events", get(events))
        .route("/api/v1/auth/setup", post(auth::setup))
        .route("/api/v1/auth/login", post(auth::login))
        .route("/api/v1/auth/logout", post(auth::logout))
        .route("/api/v1/auth/me", get(auth::me))
        .route("/api/v1/auth/totp/setup", post(auth::totp_setup))
        .route("/api/v1/auth/totp/enable", post(auth::totp_enable))
        .route("/api/v1/auth/totp/disable", post(auth::totp_disable))
        .route("/api/v1/auth/devices", get(auth::devices).post(auth::enroll))
        .route("/api/v1/auth/devices/{id}", delete(auth::revoke))
        .route("/api/v1/auth/challenge", post(auth::challenge))
        .route("/api/v1/auth/device-login", post(auth::device_login))
        .route("/api/v1/auth/audit", get(auth::audit_log))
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

pub struct Failure(pub StatusCode, pub String);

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

async fn stats(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<LibraryStats>, Failure> {
    caller.require(Scope::Read)?;
    Ok(Json(state.store.stats().await?))
}

async fn media(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<MediaQuery>)
               -> Result<Json<MediaPage>, Failure> {
    caller.require(Scope::Read)?;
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

async fn thumbnail(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<ThumbnailQuery>)
                   -> Result<Response, Failure> {
    caller.require(Scope::Read)?;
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

// ------------------------------------------------------------------ jobs and events

#[derive(Deserialize)]
struct JobsQuery {
    limit: Option<i64>,
}

fn not_found() -> Failure {
    Failure(StatusCode::NOT_FOUND, "Job not found".into())
}

async fn list_jobs(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<JobsQuery>)
                   -> Result<Json<Vec<Job>>, Failure> {
    caller.require(Scope::Read)?;
    Ok(Json(state.jobs.list(query.limit.unwrap_or(50)).await?))
}

async fn submit_job(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<JobRequest>)
                    -> Result<(StatusCode, Json<Job>), Failure> {
    caller.require(match request.kind {
        JobKind::Import | JobKind::Simulate => Scope::Upload,
        JobKind::Verify => Scope::Organise,
    })?;
    let job = state.jobs.submit(request).await.map_err(|message| Failure(StatusCode::BAD_REQUEST, message))?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

async fn job(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>) -> Result<Json<Job>, Failure> {
    caller.require(Scope::Read)?;
    state.jobs.get(id).await?.map(Json).ok_or_else(not_found)
}

async fn cancel_job(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                    -> Result<Json<Job>, Failure> {
    caller.require(Scope::Organise)?;
    state.jobs.cancel(id).await?.map(Json).ok_or_else(not_found)
}

async fn pause_job(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                   -> Result<Json<Job>, Failure> {
    caller.require(Scope::Organise)?;
    state.jobs.pause(id, true).map(Json).ok_or_else(|| Failure(StatusCode::CONFLICT, "Only the running job can be paused".into()))
}

async fn resume_job(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                    -> Result<Json<Job>, Failure> {
    caller.require(Scope::Organise)?;
    state.jobs.pause(id, false).map(Json).ok_or_else(|| Failure(StatusCode::CONFLICT, "Only the running job can be resumed".into()))
}

/// Live events (Server-Sent Events). A client that falls too far behind is told to reload.
async fn events(State(state): State<Arc<AppState>>, caller: Caller)
                -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, Failure> {
    caller.require(Scope::Read)?;
    let stream = BroadcastStream::new(state.jobs.subscribe()).map(|event| {
        Ok(match event {
            Ok(event) => SseEvent::default().json_data(&event).unwrap_or_else(|_| SseEvent::default().comment("skipped")),
            Err(_) => SseEvent::default().event("lagged").data("reload"),
        })
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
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
