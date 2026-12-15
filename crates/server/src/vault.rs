//! A library kept in an encrypted vault (crates/vault/PROTOCOL.md). The server starts sealed: it serves the
//! dashboard and an unlock route, nothing else, until someone gives the 24 words or the passphrase. The plaintext
//! library is then mounted in RAM, under `$XDG_RUNTIME_DIR`, and served as usual. Locking unmounts it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{any, get, post};
use axum::{Json, Router};
use cleanroom_api::Scope;
use cleanroom_vault::daemon::{Daemon, Request};
use cleanroom_vault::Vault;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::auth::Caller;
use crate::{AppState, Failure};

/// Where plaintext may live: the per-user runtime directory, a tmpfs.
fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })))
        .join("cleanroom")
}

/// The mount point of a vault.
pub fn mountpoint(root: &Path) -> Result<PathBuf> {
    let fingerprint = cleanroom_vault::public_key_fingerprint(root).context("reading the vault header")?;
    Ok(runtime_dir().join(format!("vault-{}", &fingerprint[..16])))
}

/// Temporary files (video frames for thumbnails) go here rather than to `/tmp`, which may be on disk.
pub fn temp_dir() -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = runtime_dir().join("tmp");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// A locked vault waiting for its key.
pub struct Sealed {
    root: PathBuf,
    mountpoint: PathBuf,
    mounted: Mutex<Option<Daemon>>,
    /// Signalled once the vault is mounted.
    pub unlocked: Notify,
    /// One attempt at a time, each wrong one followed by a pause.
    attempts: tokio::sync::Mutex<()>,
}

impl Sealed {
    pub fn new(root: &Path) -> Result<Arc<Sealed>> {
        if !Vault::is_vault(root) {
            anyhow::bail!("{} is not a Cleanroom vault (create one with `cleanroom vault create`)", root.display());
        }
        Ok(Arc::new(Sealed {
            root: root.to_path_buf(),
            mountpoint: mountpoint(root)?,
            mounted: Mutex::new(None),
            unlocked: Notify::new(),
            attempts: tokio::sync::Mutex::new(()),
        }))
    }

    /// The mounted vault, once unlocked.
    pub fn take(&self) -> Option<Daemon> {
        self.mounted.lock().unwrap().take()
    }
}

#[derive(Deserialize)]
pub struct Unlock {
    #[serde(default)]
    words: Option<String>,
    #[serde(default)]
    passphrase: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct VaultStatus {
    /// The library is kept in a vault.
    pub vault: bool,
    pub locked: bool,
    /// A passphrase slot exists, besides the 24 words.
    pub passphrase: bool,
}

#[derive(Serialize)]
struct Unlocked {
    /// Files sealed while the vault was locked, now in the library.
    imported: usize,
    /// Sealed files set aside (their destination left the library, or they did not open).
    rejected: usize,
}

async fn sealed_status(State(sealed): State<Arc<Sealed>>) -> Json<VaultStatus> {
    let passphrase = Vault::has_passphrase(&sealed.root).unwrap_or(false);
    Json(VaultStatus { vault: true, locked: true, passphrase })
}

async fn unlock(State(sealed): State<Arc<Sealed>>, Json(request): Json<Unlock>) -> Result<Json<Unlocked>, Failure> {
    let _turn = sealed.attempts.lock().await;
    if sealed.mounted.lock().unwrap().is_some() {
        return Err(Failure(StatusCode::CONFLICT, "The vault is already unlocked".into()));
    }
    let job = sealed.clone();
    let result = tokio::task::spawn_blocking(move || {
        let request = match (request.words.filter(|w| !w.trim().is_empty()), request.passphrase.filter(|p| !p.is_empty())) {
            (Some(words), _) => Request::Words(words),
            (None, Some(passphrase)) => Request::Passphrase(passphrase),
            (None, None) => return Err(cleanroom_vault::Error::Invalid("Give the 24 words or the passphrase".into())),
        };
        // The keys and the mount live in a daemon of their own (see cleanroom_vault::daemon for why).
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command.arg("--vault").arg(&job.root).arg("--vault-daemon").arg("--mountpoint").arg(&job.mountpoint);
        Daemon::start(command, &job.mountpoint, request)
    })
    .await
    .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    match result {
        Ok((mounted, report)) => {
            log::info!("Vault unlocked and mounted at {}", mounted.mountpoint().display());
            *sealed.mounted.lock().unwrap() = Some(mounted);
            sealed.unlocked.notify_one();
            Ok(Json(Unlocked { imported: report.imported, rejected: report.rejected }))
        }
        Err(e @ (cleanroom_vault::Error::WrongKey | cleanroom_vault::Error::Words(_))) => {
            log::warn!("Failed vault unlock: {e}");
            tokio::time::sleep(Duration::from_secs(2)).await;
            let message = match e {
                cleanroom_vault::Error::Words(_) => e.to_string(),
                _ => "Wrong master key or passphrase".to_string(),
            };
            Err(Failure(StatusCode::UNAUTHORIZED, message))
        }
        Err(cleanroom_vault::Error::Invalid(message)) => Err(Failure(StatusCode::BAD_REQUEST, message)),
        Err(e) => {
            log::error!("Vault unlock failed: {e}");
            Err(Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
    }
}

async fn locked() -> Failure {
    Failure(StatusCode::SERVICE_UNAVAILABLE, "The library is locked: unlock its vault first".into())
}

/// The routes of a sealed server.
pub fn sealed_router(sealed: Arc<Sealed>, web: Option<PathBuf>) -> Router {
    let api = Router::new()
        .route("/api/v1/vault/status", get(sealed_status))
        .route("/api/v1/vault/unlock", post(unlock))
        .route("/api/v1/{*rest}", any(locked));
    let app = match web {
        Some(root) => api.fallback_service(
            tower_http::services::ServeDir::new(&root)
                .fallback(tower_http::services::ServeFile::new(root.join("index.html"))),
        ),
        None => api,
    };
    app.layer(axum::middleware::map_response(crate::security_headers)).with_state(sealed)
}

/// `GET /api/v1/vault/status` on an unlocked (or plain) library.
pub async fn status(State(state): State<Arc<AppState>>) -> Json<VaultStatus> {
    Json(VaultStatus { vault: state.vault_lock.is_some(), locked: false, passphrase: false })
}

/// `POST /api/v1/vault/lock`: unmounts the library; the server goes back to its sealed state.
pub async fn lock(State(state): State<Arc<AppState>>, caller: Caller) -> Result<StatusCode, Failure> {
    caller.require(Scope::Admin)?;
    let Some(lock) = &state.vault_lock else {
        return Err(Failure(StatusCode::BAD_REQUEST, "This library is not in a vault".into()));
    };
    log::info!("Vault lock asked by {}", caller.username);
    lock.notify_one();
    Ok(StatusCode::ACCEPTED)
}
