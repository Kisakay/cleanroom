//! Cleanroom server: an HTTP API in front of one library.
//!
//! Plain HTTP is only served on a loopback address (this computer). Any other address needs TLS (`tls` module):
//! TLS 1.3 with the hybrid post-quantum key exchange X25519MLKEM768.

pub mod ai;
pub mod albums;
pub mod apps;
pub mod housekeeping;
pub mod ocr;
pub mod tiles;
pub mod faces;
pub mod media;
pub mod places;
pub mod rules;
pub mod auth;
pub mod library;
pub mod jobs;
pub mod tls;
pub mod uploads;
pub mod vault;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{header, HeaderName, HeaderValue, StatusCode};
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
    /// AI search: the model (loaded on first use) and the cached vectors.
    pub ai: Arc<ai::Ai>,
    /// Albums unlocked with their password, per user.
    pub(crate) unlocks: albums::Unlocks,
    /// Set when the library is a mounted vault: signalled to lock it again.
    pub vault_lock: Option<Arc<tokio::sync::Notify>>,
    /// Folder of the built web dashboard, served at `/` when set.
    pub web_root: Option<PathBuf>,
    /// Result of the last integrity check of the catalogue (see `housekeeping`): true when sound.
    pub(crate) catalogue_sound: Mutex<Option<bool>>,
    /// One-time code required to create the owner account, shown in the server console while no account exists:
    /// on a network, the first person to reach the server must not become its owner.
    setup_code: Mutex<Option<String>>,
}

impl AppState {
    pub fn setup_code(&self) -> Option<String> {
        self.setup_code.lock().unwrap().clone()
    }

    /// Consumes the setup code if `code` matches it (constant time).
    pub(crate) fn take_setup_code(&self, code: &str) -> bool {
        let mut stored = self.setup_code.lock().unwrap();
        let matches = stored.as_deref().is_some_and(|expected| {
            expected.len() == code.len()
                && expected.bytes().zip(code.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
        });
        if matches {
            *stored = None;
        }
        matches
    }
}

/// Opens a library for serving: the engine upgrades it first (folder names, legacy schema), exactly as the
/// desktop app does, then the store connects and applies its own migrations.
pub async fn open(library: &Path, database_url: Option<&str>) -> Result<AppState> {
    open_with_models(library, database_url, cleanroom_ai::models_dir()).await
}

/// [`open`] with the AI models kept in `models` instead of the user's models folder (tests, several servers).
pub async fn open_with_models(library: &Path, database_url: Option<&str>, models: PathBuf) -> Result<AppState> {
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
    rules::seed(&store).await?;
    let ai = Arc::new(ai::Ai::new(models));
    let jobs = Jobs::start(library.clone(), store.clone(), ai.clone()).await?;
    let auth = AuthState::load(&store).await?;
    let setup_code = (store.user_count().await? == 0).then(cleanroom_auth::new_token);
    Ok(AppState {
        library,
        store,
        jobs,
        auth,
        ai,
        unlocks: Default::default(),
        vault_lock: None,
        web_root: None,
        catalogue_sound: Mutex::new(None),
        setup_code: Mutex::new(setup_code),
    })
}

pub fn router(state: Arc<AppState>) -> Router {
    let web = state.web_root.clone();
    let api = Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/uploads/states", post(uploads::states))
        .route("/api/v1/uploads/{sha}", get(uploads::status).put(uploads::upload)
            .layer(axum::extract::DefaultBodyLimit::disable()))
        .route("/api/v1/places", get(places::places))
        .route("/api/v1/places/photos", get(places::photos))
        .route("/api/v1/vault/status", get(vault::status))
        .route("/api/v1/vault/lock", post(vault::lock))
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/media", get(media))
        .route("/api/v1/thumbnail", get(thumbnail))
        .route("/api/v1/media/preview", get(media::preview))
        .route("/api/v1/media/original", get(media::original))
        .route("/api/v1/apps/android", get(apps::android))
        .route("/api/v1/tiles/{z}/{x}/{y}", get(tiles::tile))
        .route("/api/v1/apps/android/apk", get(apps::android_apk))
        .route("/api/v1/media/details", get(media::details))
        .route("/api/v1/media/update", post(media::update))
        .route("/api/v1/storage", get(library::storage))
        .route("/api/v1/ai", get(ai::status))
        .route("/api/v1/search", get(ai::search))
        .route("/api/v1/similar", get(ai::similar))
        .route("/api/v1/labels", get(rules::labels).post(rules::create))
        .route("/api/v1/labels/{id}", get(rules::label).patch(rules::update).delete(rules::remove))
        .route("/api/v1/sensitive", get(rules::blurred_photos))
        .route("/api/v1/ocr/status", get(ocr::status))
        .route("/api/v1/sensitive/status", get(rules::status))
        .route("/api/v1/faces", get(faces::status).delete(faces::erase))
        .route("/api/v1/faces/{id}/thumbnail", get(faces::thumbnail))
        .route("/api/v1/people", get(faces::people))
        .route("/api/v1/people/{id}", axum::routing::patch(faces::update))
        .route("/api/v1/people/{id}/photos", get(faces::photos))
        .route("/api/v1/people/{id}/merge", post(faces::merge))
        .route("/api/v1/duplicates", get(library::duplicates))
        .route("/api/v1/duplicates/{id}", post(library::resolve))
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
        .route("/api/v1/auth/users", get(auth::users).post(auth::create_user))
        .route("/api/v1/auth/users/{id}/disable", post(auth::disable_user))
        .route("/api/v1/auth/users/{id}/enable", post(auth::enable_user))
        .route("/api/v1/auth/password", post(auth::change_password))
        .route("/api/v1/albums", get(albums::list).post(albums::create))
        .route("/api/v1/albums/{id}", get(albums::get).patch(albums::update).delete(albums::remove))
        .route("/api/v1/albums/{id}/items", get(albums::items).post(albums::add_items))
        .route("/api/v1/albums/{id}/items/remove", post(albums::remove_items))
        .route("/api/v1/albums/{id}/order", post(albums::reorder))
        .route("/api/v1/albums/{id}/shares", get(albums::shares).post(albums::create_share))
        .route("/api/v1/shares/{id}/revoke", post(albums::revoke_share))
        .route("/api/v1/albums/{id}/password", post(albums::set_password))
        .route("/api/v1/albums/{id}/unlock", post(albums::unlock))
        .route("/api/v1/albums/{id}/lock", post(albums::lock))
        .route("/api/v1/suggestions/events", get(albums::event_suggestions))
        .route("/api/v1/suggestions/events/accept", post(albums::accept_event))
        .route("/api/v1/suggestions/events/ignore", post(albums::ignore_event))
        .route("/api/v1/shared/{token}", get(albums::shared))
        .route("/api/v1/shared/{token}/thumbnail", get(albums::shared_thumbnail));
    let app = match web {
        // The dashboard is a single-page app: unknown paths get index.html, the app routes them itself.
        Some(root) => api.fallback_service(
            tower_http::services::ServeDir::new(&root)
                .fallback(tower_http::services::ServeFile::new(root.join("index.html"))),
        ),
        None => api,
    };
    app.layer(compression())
        .layer(tower_http::catch_panic::CatchPanicLayer::custom(panicked))
        .layer(axum::middleware::map_response(security_headers))
        .with_state(state)
}

/// gzip or Brotli for what compresses (JSON, the dashboard's code and styles), when the client asks for it.
/// Pictures, videos, archives and live events are sent as they are: already compressed, or read in ranges, or
/// streamed.
fn compression() -> tower_http::compression::CompressionLayer<impl tower_http::compression::Predicate> {
    use tower_http::compression::predicate::{NotForContentType, Predicate};
    let predicate = tower_http::compression::DefaultPredicate::new()
        .and(NotForContentType::const_new("video/"))
        .and(NotForContentType::const_new("application/vnd.android.package-archive"))
        .and(NotForContentType::const_new("application/zip"))
        .and(NotForContentType::const_new("application/octet-stream"));
    tower_http::compression::CompressionLayer::new().compress_when(predicate)
}

/// A request whose handler panicked gets a 500 with an error in the usual form, and the panic is logged; the
/// server goes on serving the others.
fn panicked(error: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let detail = error.downcast_ref::<String>().map(String::as_str)
        .or_else(|| error.downcast_ref::<&str>().copied())
        .unwrap_or("unknown");
    log::error!("A request handler panicked: {detail}");
    Failure(StatusCode::INTERNAL_SERVER_ERROR, "Internal error: the server logged it".into()).into_response()
}

/// Headers sent with every response.
pub(crate) async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for (name, value) in [
        (header::STRICT_TRANSPORT_SECURITY, "max-age=31536000"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        // No camera, microphone, location or payment for the dashboard or anything it might load.
        (HeaderName::from_static("permissions-policy"),
         "camera=(), microphone=(), geolocation=(), payment=(), usb=(), interest-cohort=()"),
        // Another site's window cannot keep a handle on the dashboard's, nor embed its pictures.
        (HeaderName::from_static("cross-origin-opener-policy"), "same-origin"),
        (HeaderName::from_static("cross-origin-resource-policy"), "same-origin"),
        // The dashboard loads only its own files; WebAssembly needs 'wasm-unsafe-eval', and the loader trunk
        // writes into index.html is an inline module script.
        (header::CONTENT_SECURITY_POLICY,
         "default-src 'self'; script-src 'self' 'wasm-unsafe-eval' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; \
          img-src 'self' data: blob:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// Serves until `shutdown` completes. Plain HTTP is refused on any address other than loopback.
pub async fn serve(state: AppState, bind: SocketAddr, tls: Option<tls::Tls>,
                   shutdown: impl Future<Output = ()> + Send + 'static) -> Result<()> {
    let library = state.library.display().to_string();
    let state = Arc::new(state);
    housekeeping::start(state.clone());
    serve_router(router(state), &library, bind, tls, shutdown).await
}

/// Like [`serve`], also serving HTTPS on a second address (for example a VPN's, while `bind` stays a loopback
/// address for this computer's browser).
pub async fn serve_also(state: AppState, bind: SocketAddr, tls: Option<tls::Tls>, extra: Option<(SocketAddr, tls::Tls)>,
                        shutdown: impl Future<Output = ()> + Send + 'static) -> Result<()> {
    let library = state.library.display().to_string();
    let state = Arc::new(state);
    housekeeping::start(state.clone());
    serve_router_also(router(state), &library, bind, tls, extra, shutdown).await
}

/// Like [`serve_router`], also serving HTTPS on `extra`. That address may not exist yet (a VPN not up when the
/// server starts) or may go away: the second listener waits for it and comes back, without stopping the first.
pub async fn serve_router_also(app: Router, library: &str, bind: SocketAddr, tls: Option<tls::Tls>,
                               extra: Option<(SocketAddr, tls::Tls)>,
                               shutdown: impl Future<Output = ()> + Send + 'static) -> Result<()> {
    let (stop, _) = tokio::sync::watch::channel(false);
    if let Some((address, extra_tls)) = extra {
        let (app, library, mut stopped) = (app.clone(), library.to_string(), stop.subscribe());
        tokio::spawn(async move {
            let mut warned = false;
            loop {
                match std::net::TcpListener::bind(address) {
                    Ok(probe) => {
                        drop(probe);
                        warned = false;
                        let mut watch = stopped.clone();
                        let until = async move {
                            let _ = watch.changed().await;
                        };
                        if let Err(error) = serve_router(app.clone(), &library, address, Some(extra_tls.clone()), until).await {
                            log::warn!("HTTPS on {address} stopped: {error:#}");
                        }
                    }
                    Err(error) if !warned => {
                        log::warn!("Cannot listen on {address} yet ({error}); trying again every 15 seconds");
                        warned = true;
                    }
                    Err(_) => {}
                }
                if *stopped.borrow() {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                    _ = stopped.changed() => return,
                }
            }
        });
    }
    serve_router(app, library, bind, tls, async move {
        shutdown.await;
        let _ = stop.send(true);
    })
    .await
}

/// Serves any router (the library's, or a sealed vault's) until `shutdown` completes.
pub async fn serve_router(app: Router, library: &str, bind: SocketAddr, tls: Option<tls::Tls>,
                          shutdown: impl Future<Output = ()> + Send + 'static) -> Result<()> {
    match tls {
        None => {
            if !bind.ip().is_loopback() {
                return Err(anyhow!(
                    "Refusing to listen on {bind} without TLS: network access requires TLS \
                     (--tls-self-signed, or --tls-cert and --tls-key). Plain HTTP is only served on a loopback \
                     address such as {DEFAULT_BIND}."
                ));
            }
            let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("listening on {bind}"))?;
            log::info!("Serving {library} on http://{bind}");
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(shutdown)
                .await?;
        }
        Some(tls) => {
            let handle = axum_server::Handle::new();
            let stopper = handle.clone();
            tokio::spawn(async move {
                shutdown.await;
                stopper.graceful_shutdown(Some(Duration::from_secs(10)));
            });
            log::info!("Serving {library} on https://{bind} (certificate SHA-256 {})", tls.fingerprint);
            let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(
                axum_server::tls_rustls::RustlsConfig::from_config(tls.config),
            )
            .acceptor(tls::RedirectPlainHttp);
            axum_server::bind(bind)
                .acceptor(acceptor)
                .handle(handle)
                .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .with_context(|| format!("serving https on {bind}"))?;
        }
    }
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
        catalogue: state.catalogue_sound.lock().unwrap().map(|sound| if sound { "ok" } else { "damaged" }.into()),
    })
}

async fn stats(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<LibraryStats>, Failure> {
    caller.require(Scope::Read)?;
    Ok(Json(state.store.stats().await?))
}

async fn media(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<MediaQuery>)
               -> Result<Json<MediaPage>, Failure> {
    caller.require(Scope::Read)?;
    let hidden = albums::hidden_albums(&state, caller.user_id).await?;
    Ok(Json(state.store.media_page_hiding(&query, &hidden).await?))
}

#[derive(Deserialize)]
struct ThumbnailQuery {
    path: String,
    /// A heavily blurred version (photos of labels that blur): `blur=1` or `blur=true`.
    #[serde(default)]
    blur: Option<String>,
}

/// Media path of the library, refused unless it is a plain relative path under dedup or duplicates.
pub(crate) fn library_media(library: &Path, relative: &str) -> Option<PathBuf> {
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
    albums::deny_hidden(&state, caller.user_id, &query.path).await?;
    let response = serve_thumbnail(&state, &query.path).await?;
    if media::wants_blur(query.blur.as_deref()) { media::blur_response(response).await } else { Ok(response) }
}

/// The cached thumbnail of a library media file, built on first request.
pub(crate) async fn serve_thumbnail(state: &AppState, path: &str) -> Result<Response, Failure> {
    let Some(source) = library_media(&state.library, path) else {
        return Err(Failure(StatusCode::BAD_REQUEST, "Invalid media path".into()));
    };
    if !source.is_file() {
        return Err(Failure(StatusCode::NOT_FOUND, "Media not found".into()));
    }
    let library = state.library.clone();
    let file = media::decode(move || cleanroom_core::thumbnails::thumbnail_file(&library, &source))
        .await?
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
        JobKind::Verify | JobKind::Scan | JobKind::Index | JobKind::Faces | JobKind::Sensitive | JobKind::Ocr => {
            Scope::Organise
        }
        JobKind::InstallModel | JobKind::InstallFaceModels | JobKind::InstallSensitiveModel | JobKind::InstallOcrModel => {
            Scope::Admin
        }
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

#[cfg(test)]
mod panic_tests {
    #[test]
    fn a_panic_becomes_a_500_with_an_error() {
        let response = super::panicked(Box::new("boom"));
        assert_eq!(response.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        let response = super::panicked(Box::new(String::from("boom")));
        assert_eq!(response.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }
}
