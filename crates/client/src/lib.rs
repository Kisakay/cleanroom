//! Cleanroom client, shared by the command line and the desktop app.
//!
//! Servers are **named remotes**, the way `git` works: `local`, `home`, `nas`… kept in `remotes.json` in the
//! Cleanroom configuration folder, with the pinned certificate fingerprint of each. A device signs in to a remote
//! once with a password (and a TOTP code when two-factor authentication is on); it then enrolls a hybrid
//! Ed25519 + SLH-DSA key, kept in the system keyring, and every later session comes from signing a one-time
//! challenge with that key. No password and no session token is ever written to disk.

pub mod keystore;
pub mod tls;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use cleanroom_api::{
    Album, Challenge, DeviceInfo, Health, Job, JobRequest, LabelCount, LibraryStats, MediaItem, MediaPage, MediaQuery,
    Person, Scope, SearchResults, SessionToken,
};
use cleanroom_auth::DeviceKey;
use keystore::KeyStore;
use serde::{Deserialize, Serialize};

// --------------------------------------------------------------------------- remotes

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub url: String,
    /// SHA-256 of a pinned self-signed certificate; `None` when the certificate comes from a public authority (or
    /// for plain HTTP on this computer).
    pub fingerprint: Option<String>,
    pub username: Option<String>,
    /// Device enrolled on this remote, once signed in.
    pub device_id: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remotes {
    pub active: Option<String>,
    pub remotes: BTreeMap<String, Remote>,
}

/// Cleanroom configuration folder (`CLEANROOM_CONFIG_DIR`, else `~/.config/cleanroom` or `%APPDATA%\Cleanroom`).
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLEANROOM_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("Cleanroom");
        }
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(std::env::temp_dir)
        .join("cleanroom")
}

impl Remotes {
    pub fn path(folder: &Path) -> PathBuf {
        folder.join("remotes.json")
    }

    pub fn load(folder: &Path) -> Result<Self> {
        match std::fs::read_to_string(Self::path(folder)) {
            Ok(text) => serde_json::from_str(&text).context("remotes.json is not valid"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    /// Saves atomically (temporary file, then rename).
    pub fn save(&self, folder: &Path) -> Result<()> {
        std::fs::create_dir_all(folder)?;
        let path = Self::path(folder);
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(temporary, path)?;
        Ok(())
    }

    /// The remote to use: the one named, or the active one.
    pub fn pick(&self, name: Option<&str>) -> Result<(String, Remote)> {
        let name = name.map(str::to_string).or_else(|| self.active.clone())
            .ok_or_else(|| anyhow!("No remote chosen: add one with `cleanroom remote add NAME URL`"))?;
        let remote = self.remotes.get(&name).cloned().ok_or_else(|| anyhow!("Unknown remote: {name}"))?;
        Ok((name, remote))
    }
}

/// Name of the device key of a remote in the key store.
pub fn key_account(name: &str, remote: &Remote) -> String {
    format!("device:{name}:{}", remote.url)
}

fn validate_url(url: &str) -> Result<()> {
    if let Some(rest) = url.strip_prefix("http://") {
        let host = rest.split(['/', ':']).next().unwrap_or_default();
        if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
            bail!("Plain http:// is only allowed for this computer (127.0.0.1); use https:// for {url}");
        }
        return Ok(());
    }
    if !url.starts_with("https://") {
        bail!("The URL must start with https:// (or http://127.0.0.1 for this computer)");
    }
    Ok(())
}

/// What a client learns before trusting a server: its health answer and certificate.
pub struct Probe {
    pub health: Health,
    /// Fingerprint of the certificate when it is *not* trusted by a public authority (to show and pin).
    pub fingerprint: Option<String>,
}

/// First contact with a server: tries public authorities, else records the self-signed certificate fingerprint.
pub async fn probe(url: &str) -> Result<Probe> {
    validate_url(url)?;
    let url = url.trim_end_matches('/');
    if url.starts_with("http://") {
        let health = http(None)?.get(format!("{url}/api/v1/health")).send().await?.error_for_status()?.json().await?;
        return Ok(Probe { health, fingerprint: None });
    }
    if let Ok(response) = http(Some(tls::public_roots()))?.get(format!("{url}/api/v1/health")).send().await {
        return Ok(Probe { health: response.error_for_status()?.json().await?, fingerprint: None });
    }
    let seen = Arc::new(Mutex::new(None));
    let health = http(Some(tls::probe(seen.clone())))?
        .get(format!("{url}/api/v1/health"))
        .send()
        .await
        .with_context(|| format!("cannot reach {url}"))?
        .error_for_status()?
        .json()
        .await?;
    let fingerprint = seen.lock().unwrap().clone();
    Ok(Probe { health, fingerprint })
}

fn http(tls: Option<rustls::ClientConfig>) -> Result<reqwest::Client> {
    // Always our own TLS configuration (aws-lc-rs, TLS 1.3, ML-KEM), even for plain http:// where it stays unused:
    // reqwest has no crypto provider of its own here.
    let tls = tls.unwrap_or_else(tls::public_roots);
    // A dead link (VPN down, Wi-Fi left for mobile data) shows within seconds instead of hanging a request: a
    // bounded connect, TCP keepalives and HTTP/2 pings, and idle connections dropped rather than reused stale.
    // No overall timeout: uploads and video streams may take long.
    Ok(reqwest::Client::builder()
        .user_agent(concat!("cleanroom/", env!("CARGO_PKG_VERSION")))
        .use_preconfigured_tls(tls)
        .connect_timeout(std::time::Duration::from_secs(10))
        .tcp_keepalive(std::time::Duration::from_secs(20))
        .pool_idle_timeout(std::time::Duration::from_secs(60))
        .http2_keep_alive_interval(std::time::Duration::from_secs(20))
        .http2_keep_alive_timeout(std::time::Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        .build()?)
}

// --------------------------------------------------------------------------- client

pub struct Client {
    name: String,
    remote: Remote,
    base: String,
    http: reqwest::Client,
    keys: KeyStore,
}

impl Client {
    pub fn new(name: &str, remote: Remote, keys: KeyStore) -> Result<Self> {
        validate_url(&remote.url)?;
        let tls = if remote.url.starts_with("http://") {
            None
        } else {
            Some(remote.fingerprint.as_deref().map_or_else(tls::public_roots, tls::pinned))
        };
        Ok(Self { name: name.into(), base: remote.url.trim_end_matches('/').to_string(), remote, http: http(tls)?, keys })
    }

    pub fn remote(&self) -> &Remote {
        &self.remote
    }

    async fn call<T: for<'de> Deserialize<'de>>(&self, request: reqwest::RequestBuilder) -> Result<T> {
        let response = request.send().await.with_context(|| format!("cannot reach {}", self.base))?;
        let status = response.status();
        if !status.is_success() {
            let message = response.json::<cleanroom_api::ApiError>().await.map(|e| e.error).unwrap_or_default();
            bail!("{} ({status})", if message.is_empty() { "Request refused".into() } else { message });
        }
        Ok(response.json().await?)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub async fn health(&self) -> Result<Health> {
        self.call(self.http.get(self.url("/api/v1/health"))).await
    }

    /// Creates the owner account with the one-time code printed by the server.
    pub async fn setup(&self, setup_code: &str, username: &str, password: &str) -> Result<SessionToken> {
        let body = serde_json::json!({"setup_code": setup_code, "username": username, "password": password});
        self.call(self.http.post(self.url("/api/v1/auth/setup")).json(&body)).await
    }

    pub async fn password_login(&self, username: &str, password: &str, totp: Option<&str>) -> Result<SessionToken> {
        let body = serde_json::json!({"username": username, "password": password, "totp": totp});
        self.call(self.http.post(self.url("/api/v1/auth/login")).json(&body)).await
    }

    /// Enrolls this device with a new key, using a password session; returns the updated remote to save.
    pub async fn enroll(&mut self, session: &SessionToken, device_name: &str, scopes: &[Scope]) -> Result<Remote> {
        let key = DeviceKey::generate();
        let body = serde_json::json!({"name": device_name, "public_key": key.public_key().encode(), "scopes": scopes});
        let device: DeviceInfo =
            self.call(self.http.post(self.url("/api/v1/auth/devices")).bearer_auth(&session.token).json(&body)).await?;
        self.keys.save(&key_account(&self.name, &self.remote), &key.to_bytes())?;
        self.remote.device_id = Some(device.id);
        self.remote.username = Some(session.user.username.clone());
        Ok(self.remote.clone())
    }

    /// A fresh session from the device key: one challenge, one hybrid signature.
    pub async fn device_session(&self) -> Result<SessionToken> {
        let device_id = self.remote.device_id
            .ok_or_else(|| anyhow!("Not signed in to {}: run `cleanroom login`", self.name))?;
        let key = DeviceKey::from_bytes(&self.keys.load(&key_account(&self.name, &self.remote))?)?;
        let challenge: Challenge = self
            .call(self.http.post(self.url("/api/v1/auth/challenge")).json(&serde_json::json!({"device_id": device_id})))
            .await?;
        let nonce = cleanroom_auth::decode_nonce(&challenge.nonce)?;
        let server_id = challenge.server_id.clone();
        // About 130 ms of SLH-DSA signing: off the async threads.
        let signature = tokio::task::spawn_blocking(move || key.sign_login(&server_id, &nonce)).await??;
        let body = serde_json::json!({"device_id": device_id, "nonce": challenge.nonce, "signature": signature});
        self.call(self.http.post(self.url("/api/v1/auth/device-login")).json(&body)).await
    }

    /// Any authenticated request: (status, body). For clients that speak the API themselves (the Android app).
    pub async fn raw(&self, session: &SessionToken, method: &str, path: &str, body: Option<Vec<u8>>)
                     -> Result<(u16, Vec<u8>)> {
        let method = reqwest::Method::from_bytes(method.as_bytes()).context("bad HTTP method")?;
        if !path.starts_with("/api/") {
            bail!("only API paths can be requested");
        }
        let mut request = self.http.request(method, self.url(path)).bearer_auth(&session.token);
        if let Some(body) = body {
            request = request.header(reqwest::header::CONTENT_TYPE, "application/json").body(body);
        }
        let response = request.send().await.with_context(|| format!("cannot reach {}", self.base))?;
        Ok((response.status().as_u16(), response.bytes().await?.to_vec()))
    }

    /// A GET whose body the caller reads as it comes, with an optional `Range` passed through (video playback).
    pub async fn stream(&self, session: &SessionToken, path: &str, range: Option<&str>) -> Result<reqwest::Response> {
        if !path.starts_with("/api/") {
            bail!("only API paths can be requested");
        }
        let mut request = self.http.get(self.url(path)).bearer_auth(&session.token);
        if let Some(range) = range {
            request = request.header(reqwest::header::RANGE, range);
        }
        request.send().await.with_context(|| format!("cannot reach {}", self.base))
    }

    /// Where many files stand on the server, in one request.
    pub async fn upload_states(&self, session: &SessionToken, sha256: &[String])
                               -> Result<std::collections::BTreeMap<String, cleanroom_api::UploadState>> {
        let body = cleanroom_api::UploadStatesRequest { sha256: sha256.to_vec() };
        self.call(self.http.post(self.url("/api/v1/uploads/states")).bearer_auth(&session.token).json(&body)).await
    }

    /// Where a file stands on the server, by its SHA-256.
    pub async fn upload_state(&self, session: &SessionToken, sha256: &str) -> Result<cleanroom_api::UploadStatus> {
        self.call(self.http.get(self.url(&format!("/api/v1/uploads/{sha256}"))).bearer_auth(&session.token)).await
    }

    /// Sends a file, streamed from disk; the server checks it against `sha256`.
    pub async fn upload(&self, session: &SessionToken, sha256: &str, name: &str, modified_ms: Option<i64>,
                        file: tokio::fs::File) -> Result<cleanroom_api::UploadStatus> {
        let size = file.metadata().await?.len();
        let mut query = vec![("name", name.to_string())];
        if let Some(ms) = modified_ms {
            query.push(("modified", ms.to_string()));
        }
        let request = self.http.put(self.url(&format!("/api/v1/uploads/{sha256}")))
            .bearer_auth(&session.token)
            .query(&query)
            .header(reqwest::header::CONTENT_LENGTH, size)
            .body(reqwest::Body::from(file));
        self.call(request).await
    }

    /// Forgets the device key of this remote on this computer.
    pub fn forget_key(&self) {
        self.keys.forget(&key_account(&self.name, &self.remote));
    }

    pub async fn stats(&self, session: &SessionToken) -> Result<LibraryStats> {
        self.call(self.http.get(self.url("/api/v1/stats")).bearer_auth(&session.token)).await
    }

    pub async fn media(&self, session: &SessionToken, query: &MediaQuery) -> Result<MediaPage> {
        self.call(self.http.get(self.url("/api/v1/media")).bearer_auth(&session.token).query(query)).await
    }

    pub async fn jobs(&self, session: &SessionToken) -> Result<Vec<Job>> {
        self.call(self.http.get(self.url("/api/v1/jobs")).bearer_auth(&session.token)).await
    }

    pub async fn submit(&self, session: &SessionToken, request: &JobRequest) -> Result<Job> {
        self.call(self.http.post(self.url("/api/v1/jobs")).bearer_auth(&session.token).json(request)).await
    }

    pub async fn job(&self, session: &SessionToken, id: i64) -> Result<Job> {
        self.call(self.http.get(self.url(&format!("/api/v1/jobs/{id}"))).bearer_auth(&session.token)).await
    }

    // ------------------------------------------------------------------ browsing the server's library

    async fn bytes(&self, request: reqwest::RequestBuilder) -> Result<Vec<u8>> {
        let response = request.send().await.with_context(|| format!("cannot reach {}", self.base))?;
        let status = response.status();
        if !status.is_success() {
            let message = response.json::<cleanroom_api::ApiError>().await.map(|e| e.error).unwrap_or_default();
            bail!("{} ({status})", if message.is_empty() { "Request refused".into() } else { message });
        }
        Ok(response.bytes().await?.to_vec())
    }

    /// A media file's 320 x 240 JPEG thumbnail.
    pub async fn thumbnail(&self, session: &SessionToken, path: &str) -> Result<Vec<u8>> {
        self.bytes(self.http.get(self.url("/api/v1/thumbnail")).bearer_auth(&session.token).query(&[("path", path)])).await
    }

    /// A photo's 1600 px JPEG preview.
    pub async fn preview(&self, session: &SessionToken, path: &str) -> Result<Vec<u8>> {
        self.bytes(self.http.get(self.url("/api/v1/media/preview")).bearer_auth(&session.token).query(&[("path", path)])).await
    }

    pub async fn face_thumbnail(&self, session: &SessionToken, face: i64) -> Result<Vec<u8>> {
        self.bytes(self.http.get(self.url(&format!("/api/v1/faces/{face}/thumbnail"))).bearer_auth(&session.token)).await
    }

    pub async fn search(&self, session: &SessionToken, text: &str, limit: usize) -> Result<SearchResults> {
        let limit = limit.to_string();
        self.call(self.http.get(self.url("/api/v1/search")).bearer_auth(&session.token)
            .query(&[("q", text), ("limit", limit.as_str())])).await
    }

    pub async fn similar(&self, session: &SessionToken, path: &str, limit: usize) -> Result<SearchResults> {
        let limit = limit.to_string();
        self.call(self.http.get(self.url("/api/v1/similar")).bearer_auth(&session.token)
            .query(&[("path", path), ("limit", limit.as_str())])).await
    }

    pub async fn labels(&self, session: &SessionToken) -> Result<Vec<LabelCount>> {
        self.call(self.http.get(self.url("/api/v1/labels")).bearer_auth(&session.token)).await
    }

    pub async fn label(&self, session: &SessionToken, id: &str, limit: usize) -> Result<SearchResults> {
        self.call(self.http.get(self.url(&format!("/api/v1/labels/{id}"))).bearer_auth(&session.token)
            .query(&[("limit", limit)])).await
    }

    pub async fn albums(&self, session: &SessionToken) -> Result<Vec<Album>> {
        self.call(self.http.get(self.url("/api/v1/albums")).bearer_auth(&session.token)).await
    }

    pub async fn album_items(&self, session: &SessionToken, id: i64, offset: i64, limit: i64) -> Result<MediaPage> {
        self.call(self.http.get(self.url(&format!("/api/v1/albums/{id}/items"))).bearer_auth(&session.token)
            .query(&[("offset", offset), ("limit", limit)])).await
    }

    pub async fn people(&self, session: &SessionToken) -> Result<Vec<Person>> {
        self.call(self.http.get(self.url("/api/v1/people")).bearer_auth(&session.token)).await
    }

    pub async fn person_photos(&self, session: &SessionToken, id: i64, offset: i64, limit: i64) -> Result<MediaPage> {
        self.call(self.http.get(self.url(&format!("/api/v1/people/{id}/photos"))).bearer_auth(&session.token)
            .query(&[("offset", offset), ("limit", limit)])).await
    }

    /// Marks a photo as a favourite and/or rates it (0 to 5).
    pub async fn update_media(&self, session: &SessionToken, path: &str, favorite: Option<bool>, rating: Option<i64>)
                              -> Result<MediaItem> {
        let body = serde_json::json!({"path": path, "favorite": favorite, "rating": rating});
        self.call(self.http.post(self.url("/api/v1/media/update")).bearer_auth(&session.token).json(&body)).await
    }
}
