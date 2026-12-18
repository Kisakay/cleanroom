//! Uploads from phones and other devices.
//!
//! A device asks where a file stands by its SHA-256 (`GET /api/v1/uploads/{sha256}`) and sends only what the
//! server does not have (`PUT /api/v1/uploads/{sha256}?name=`). The server checks the hash while it writes, keeps
//! the file in `<library>/uploads/<sha256>/<name>` (inside the library, so inside the vault when there is one), and
//! queues an import of that folder; the import files the photo and removes the uploaded copy once its copy in the
//! library is verified. A device frees its own copy only when the state is `stored`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use cleanroom_api::{JobKind, JobRequest, JobState, Scope, UploadState, UploadStatus};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_stream::StreamExt;

use crate::auth::Caller;
use crate::{AppState, Failure};

/// The folder uploads land in, inside the library.
pub fn folder(library: &Path) -> PathBuf {
    library.join("uploads")
}

fn valid_sha(sha: &str) -> Result<String, Failure> {
    let sha = sha.to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Failure(StatusCode::BAD_REQUEST, "Give the file's SHA-256 as 64 hexadecimal digits".into()));
    }
    Ok(sha)
}

/// A file name a device may give: its last component, without control characters, at most 180 bytes.
fn safe_name(name: Option<&str>) -> String {
    let name = name.unwrap_or("").rsplit(['/', '\\']).next().unwrap_or("");
    let mut clean: String = name.chars().filter(|c| !c.is_control()).collect();
    while clean.len() > 180 {
        clean.pop();
    }
    let clean = clean.trim().trim_start_matches('.').to_string();
    if clean.is_empty() { "upload".into() } else { clean }
}

async fn state_of(state: &AppState, sha: &str) -> Result<UploadState, Failure> {
    Ok(match state.store.file_known(sha).await? {
        Some(true) => UploadState::Stored,
        Some(false) => UploadState::Rejected,
        None if folder(&state.library).join(sha).is_dir() => UploadState::Pending,
        None => UploadState::Missing,
    })
}

/// `GET /api/v1/uploads/{sha256}`
pub async fn status(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(sha): UrlPath<String>)
                    -> Result<Json<UploadStatus>, Failure> {
    caller.require(Scope::Upload)?;
    let sha = valid_sha(&sha)?;
    let state = state_of(&state, &sha).await?;
    Ok(Json(UploadStatus { sha256: sha, state }))
}

/// At most this many files per `POST /api/v1/uploads/states`.
const MAX_STATES: usize = 5000;

/// `POST /api/v1/uploads/states`: one answer for many files, by SHA-256.
pub async fn states(State(state): State<Arc<AppState>>, caller: Caller,
                    Json(request): Json<cleanroom_api::UploadStatesRequest>)
                    -> Result<Json<std::collections::BTreeMap<String, UploadState>>, Failure> {
    caller.require(Scope::Upload)?;
    if request.sha256.len() > MAX_STATES {
        return Err(Failure(StatusCode::BAD_REQUEST, format!("At most {MAX_STATES} files at a time")));
    }
    let mut out = std::collections::BTreeMap::new();
    for sha in &request.sha256 {
        let sha = valid_sha(sha)?;
        let current = state_of(&state, &sha).await?;
        out.insert(sha, current);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct UploadQuery {
    name: Option<String>,
    /// Modification time of the original, in milliseconds since 1970, kept on the uploaded file.
    modified: Option<i64>,
}

/// Space always left free on the library's disk (default 2 GiB; `CLEANROOM_MIN_FREE_BYTES` to change it): a
/// full disk can damage the catalogue, and the import needs room to work.
fn reserve() -> u64 {
    std::env::var("CLEANROOM_MIN_FREE_BYTES").ok().and_then(|v| v.parse().ok()).unwrap_or(2 << 30)
}

fn disk_full() -> Failure {
    Failure(StatusCode::INSUFFICIENT_STORAGE, "The server's disk is almost full: free some space on it first".into())
}

/// True when `needed` bytes fit on the disk of `path` with the reserve left free. Unknown space is no reason to
/// refuse.
fn room_for(path: &Path, needed: u64) -> bool {
    fs4::available_space(path).map_or(true, |free| free >= needed.saturating_add(reserve()))
}

/// The upload stopped because the disk filled up.
#[derive(Debug)]
struct DiskFull;

impl std::fmt::Display for DiskFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the disk is almost full")
    }
}

impl std::error::Error for DiskFull {}

/// `PUT /api/v1/uploads/{sha256}?name=&modified=`, the file as the body.
pub async fn upload(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(sha): UrlPath<String>,
                    Query(query): Query<UploadQuery>, headers: axum::http::HeaderMap, body: Body)
                    -> Result<Json<UploadStatus>, Failure> {
    caller.require(Scope::Upload)?;
    let sha = valid_sha(&sha)?;
    let current = state_of(&state, &sha).await?;
    if current != UploadState::Missing {
        return Ok(Json(UploadStatus { sha256: sha, state: current }));
    }
    // A size announced that cannot fit is refused before anything is received: twice the file, since the import
    // copies it into the library before deleting the upload.
    let announced = headers.get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    if !room_for(&state.library, announced.saturating_mul(2)) {
        log::warn!("Upload of {announced} bytes refused: the disk is almost full");
        return Err(disk_full());
    }
    let uploads = folder(&state.library);
    let partial_dir = uploads.join(".partial");
    tokio::fs::create_dir_all(&partial_dir).await.map_err(anyhow::Error::from)?;
    let partial = partial_dir.join(format!("{sha}.{}", unique()));
    let (digest, size) = match receive(body, &partial).await {
        Ok(result) => result,
        Err(e) => {
            let _ = tokio::fs::remove_file(&partial).await;
            if e.is::<DiskFull>() {
                log::warn!("Upload stopped: the disk is almost full");
                return Err(disk_full());
            }
            return Err(Failure(StatusCode::BAD_REQUEST, format!("Upload interrupted: {e}")));
        }
    };
    if digest != sha {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(Failure(StatusCode::UNPROCESSABLE_ENTITY,
                           "The file received does not match its SHA-256: send it again".into()));
    }
    let dir = uploads.join(&sha);
    tokio::fs::create_dir_all(&dir).await.map_err(anyhow::Error::from)?;
    let target = dir.join(safe_name(query.name.as_deref()));
    tokio::fs::rename(&partial, &target).await.map_err(anyhow::Error::from)?;
    if let Some(ms) = query.modified.filter(|ms| *ms > 0) {
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms as u64);
        if let Ok(file) = std::fs::File::options().write(true).open(&target) {
            let _ = file.set_modified(time);
        }
    }
    log::info!("Upload of {size} bytes from {} ({})", caller.username, &sha[..12]);
    queue_import(&state).await;
    Ok(Json(UploadStatus { sha256: sha, state: UploadState::Pending }))
}

/// A suffix no two concurrent uploads share.
fn unique() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Writes the body to `path`, returning its SHA-256 and size. Stops with [`DiskFull`] when the disk fills up
/// (checked every 64 MiB, for bodies of unknown size).
async fn receive(body: Body, path: &Path) -> anyhow::Result<(String, u64)> {
    const CHECK_EVERY: u64 = 64 << 20;
    let mut file = tokio::fs::File::create(path).await?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        digest.update(&chunk);
        if size / CHECK_EVERY != (size + chunk.len() as u64) / CHECK_EVERY && !room_for(path, size) {
            return Err(DiskFull.into());
        }
        size += chunk.len() as u64;
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    Ok((digest.finalize().iter().map(|b| format!("{b:02x}")).collect(), size))
}

/// Queues an import of the uploads folder, unless one is already waiting to start.
async fn queue_import(state: &AppState) {
    let source = folder(&state.library).display().to_string();
    let waiting = state.jobs.list(50).await.unwrap_or_default().into_iter().any(|job| {
        job.kind == JobKind::Import && job.state == JobState::Queued && job.source.as_deref() == Some(source.as_str())
    });
    if waiting {
        return;
    }
    // Ahead of the queue: a phone waits for its photos to be filed before it frees its space, and an AI job
    // (indexing, a sensitive scan) can take hours.
    let request = JobRequest { kind: JobKind::Import, source: Some(source), sensitivity: None, priority: 10 };
    if let Err(error) = state.jobs.submit(request).await {
        log::warn!("Could not queue the import of uploads: {error}");
    }
}

/// After an import of the uploads folder: removes the empty folders it left (the files themselves are removed by
/// the import once their copy in the library is verified) and partial files older than a day.
pub fn tidy(library: &Path) {
    let uploads = folder(library);
    let Ok(entries) = std::fs::read_dir(&uploads) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == ".partial") {
            for partial in std::fs::read_dir(&path).into_iter().flatten().flatten() {
                let old = partial.metadata().and_then(|m| m.modified()).ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(86_400));
                if old {
                    let _ = std::fs::remove_file(partial.path());
                }
            }
        } else if path.is_dir() {
            let _ = std::fs::remove_dir(&path); // only when empty
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_stay_inside_their_folder() {
        assert_eq!(safe_name(Some("IMG_0001.JPG")), "IMG_0001.JPG");
        assert_eq!(safe_name(Some("../../etc/passwd")), "passwd");
        assert_eq!(safe_name(Some("C:\\photos\\a.jpg")), "a.jpg");
        assert_eq!(safe_name(Some("..")), "upload");
        assert_eq!(safe_name(Some(".hidden")), "hidden");
        assert_eq!(safe_name(Some("a\nb.jpg")), "ab.jpg");
        assert_eq!(safe_name(None), "upload");
        assert!(safe_name(Some(&"é".repeat(200))).len() <= 180);
    }
}
