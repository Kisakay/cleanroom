//! The Android app, published by the server so that phones update themselves without a cable.
//!
//! The release APK and a `version.json` (`{"version_code": 42, "version_name": "3.0.0 (42)"}`) sit in
//! `$CLEANROOM_ANDROID_DIR`, or in the `android` folder next to the dashboard's. `android/build.sh` writes both
//! there when `CLEANROOM_PUBLISH_DIR` is set.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use cleanroom_api::Scope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::auth::Caller;
use crate::{AppState, Failure};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AndroidRelease {
    pub version_code: i64,
    pub version_name: String,
    pub size: u64,
    /// SHA-256 of the APK, which the app checks before installing it.
    pub sha256: String,
}

fn folder(state: &AppState) -> Option<PathBuf> {
    std::env::var_os("CLEANROOM_ANDROID_DIR").map(PathBuf::from)
        .or_else(|| state.web_root.as_ref().and_then(|web| web.parent()).map(|p| p.join("android")))
}

fn not_published() -> Failure {
    Failure(StatusCode::NOT_FOUND, "No Android app is published on this server".into())
}

#[derive(Deserialize)]
struct VersionFile {
    version_code: i64,
    version_name: String,
}

/// `GET /api/v1/apps/android`: the published version, its size and its SHA-256.
pub async fn android(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<AndroidRelease>, Failure> {
    caller.require(Scope::Read)?;
    let dir = folder(&state).ok_or_else(not_published)?;
    let version: VersionFile = serde_json::from_slice(&tokio::fs::read(dir.join("version.json")).await.map_err(|_| not_published())?)
        .map_err(|_| Failure(StatusCode::INTERNAL_SERVER_ERROR, "version.json is not valid".into()))?;
    let apk = dir.join("cleanroom.apk");
    let (size, sha256) = tokio::task::spawn_blocking(move || -> std::io::Result<(u64, String)> {
        let bytes = std::fs::read(apk)?;
        Ok((bytes.len() as u64, Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect()))
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?
    .map_err(|_| not_published())?;
    Ok(Json(AndroidRelease { version_code: version.version_code, version_name: version.version_name, size, sha256 }))
}

/// `GET /api/v1/apps/android/apk`: the APK itself.
pub async fn android_apk(State(state): State<Arc<AppState>>, caller: Caller, request: Request) -> Result<Response, Failure> {
    caller.require(Scope::Read)?;
    let apk = folder(&state).ok_or_else(not_published)?.join("cleanroom.apk");
    if !apk.is_file() {
        return Err(not_published());
    }
    let mut response = tower_http::services::ServeFile::new(&apk)
        .oneshot(request)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/vnd.android.package-archive"));
    Ok(response)
}
