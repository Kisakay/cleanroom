//! Accounts, sign-in and permissions.
//!
//! Every route except `/api/v1/health` needs a session token (`Authorization: Bearer …`). A session comes from a
//! password sign-in (plus a TOTP code when two-factor authentication is on), or from a device sign-in: the device
//! signs a one-time challenge with its hybrid Ed25519 + SLH-DSA key. Each session carries scopes, checked route by
//! route.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{FromRequestParts, Path as UrlPath, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::AppendHeaders;
use axum::Json;
use cleanroom_api::{
    AuthUser, Challenge, ChallengeRequest, ChangePassword, CreateUser, DeviceInfo, DeviceLogin, EnrollDevice,
    LoginRequest, Me, Scope, SessionToken, SetupRequest, TotpCode, TotpSetup, UserInfo,
};
use cleanroom_auth::DevicePublicKey;
use cleanroom_store::auth::{DeviceRecord, UserRecord};
use cleanroom_store::Store;

use crate::{AppState, Failure};

/// Lifetime of a password session (desktop app, web dashboard).
const PASSWORD_SESSION: chrono::Duration = chrono::Duration::hours(12);
/// Lifetime of a device session: short, a device signs in again silently.
const DEVICE_SESSION: chrono::Duration = chrono::Duration::hours(1);
const CHALLENGE_LIFETIME: chrono::Duration = chrono::Duration::seconds(60);
/// Failed sign-ins allowed before a lockout, and its length. Failures older than a lockout are forgotten.
const MAX_FAILURES: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(15 * 60);
/// Failures allowed from one network address, whatever the account: trying one password on many accounts
/// (password spraying) is stopped too. Loopback is exempt: whoever is on this computer has the library anyway.
const MAX_ADDRESS_FAILURES: u32 = 20;
/// Entries kept in the failure table, so that a flood of made-up names cannot fill the memory.
const MAX_ENTRIES: usize = 10_000;

pub fn utc(offset: chrono::Duration) -> String {
    (chrono::Utc::now() + offset).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn now() -> String {
    utc(chrono::Duration::zero())
}

/// Scopes granted by a role.
fn role_scopes(role: &str) -> Vec<Scope> {
    match role {
        "owner" | "admin" => Scope::ALL.to_vec(),
        "member" => vec![Scope::Read, Scope::Upload, Scope::Organise],
        _ => vec![Scope::Read],
    }
}

fn auth_user(user: &UserRecord) -> AuthUser {
    AuthUser { id: user.id, username: user.username.clone(), role: user.role.clone(), totp_enabled: user.totp_enabled != 0 }
}

// --------------------------------------------------------------------------- server state

/// Identity of this server (signed into every device sign-in) and the sign-in throttle.
pub struct AuthState {
    pub server_id: String,
    /// Per key: failures, end of the lockout if any, time of the last failure.
    failures: Mutex<HashMap<String, (u32, Option<Instant>, Instant)>>,
    /// Hash of a random password, checked when the account does not exist, at the same cost as a real check.
    dummy_hash: String,
}

impl AuthState {
    pub async fn load(store: &Store) -> anyhow::Result<Self> {
        let server_id = match store.setting("server_id").await? {
            Some(id) => id,
            None => {
                let id = data_encoding_hex(&cleanroom_auth::random_bytes::<16>());
                store.set_setting("server_id", &id).await?;
                id
            }
        };
        let dummy_hash = cleanroom_auth::hash_password(&cleanroom_auth::new_token())?;
        Ok(Self { server_id, failures: Mutex::default(), dummy_hash })
    }

    /// True while `key`, or the caller's address, is locked out.
    pub(crate) fn locked(&self, key: &str, from: ClientAddr) -> bool {
        let mut failures = self.failures.lock().unwrap();
        let now = Instant::now();
        let mut check = |key: &str| match failures.get(key) {
            Some((_, Some(until), _)) if now < *until => true,
            Some((_, Some(_), _)) => {
                failures.remove(key); // lockout over
                false
            }
            _ => false,
        };
        check(key) || from.key().is_some_and(|address| check(&address))
    }

    pub(crate) fn failed(&self, key: &str, from: ClientAddr) {
        let mut failures = self.failures.lock().unwrap();
        let now = Instant::now();
        if failures.len() >= MAX_ENTRIES {
            // Forget what is neither locked nor recent; if that is not enough, everything but the lockouts.
            failures.retain(|_, (_, until, last)| until.is_some_and(|u| now < u) || now.duration_since(*last) < LOCKOUT);
            if failures.len() >= MAX_ENTRIES {
                failures.retain(|_, (_, until, _)| until.is_some_and(|u| now < u));
            }
        }
        let mut bump = |key: String, limit: u32| {
            let entry = failures.entry(key).or_insert((0, None, now));
            if now.duration_since(entry.2) >= LOCKOUT {
                entry.0 = 0; // old failures are forgotten
            }
            entry.0 += 1;
            entry.2 = now;
            if entry.0 >= limit {
                entry.1 = Some(now + LOCKOUT);
            }
        };
        bump(key.to_string(), MAX_FAILURES);
        if let Some(address) = from.key() {
            bump(address, MAX_ADDRESS_FAILURES);
        }
    }

    pub(crate) fn succeeded(&self, key: &str) {
        self.failures.lock().unwrap().remove(key);
    }
}

fn data_encoding_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The network address a request came from, when the server knows it (not in tests that call the router
/// directly).
#[derive(Clone, Copy, Debug, Default)]
pub struct ClientAddr(pub Option<std::net::IpAddr>);

impl ClientAddr {
    /// The throttle key of this address; none for loopback or an unknown address.
    fn key(self) -> Option<String> {
        self.0.filter(|ip| !ip.is_loopback()).map(|ip| format!("ip:{ip}"))
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ClientAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, _: &S) -> Result<Self, Self::Rejection> {
        let info = parts.extensions.get::<axum::extract::ConnectInfo<std::net::SocketAddr>>();
        Ok(ClientAddr(info.map(|info| info.0.ip())))
    }
}

// --------------------------------------------------------------------------- request authentication

/// The authenticated caller of a request.
pub struct Caller {
    pub user_id: i64,
    pub username: String,
    pub role: String,
    pub scopes: Vec<Scope>,
    pub device_id: Option<i64>,
    pub token_hash: String,
    pub expires: String,
}

impl Caller {
    pub fn require(&self, scope: Scope) -> Result<(), Failure> {
        if self.scopes.contains(&scope) {
            Ok(())
        } else {
            Err(Failure(StatusCode::FORBIDDEN, format!("This session lacks the \"{}\" permission", scope.as_str())))
        }
    }

    /// Account management needs a password session, not a device one.
    fn require_password_session(&self) -> Result<(), Failure> {
        self.require(Scope::Admin)?;
        if self.device_id.is_some() {
            return Err(Failure(StatusCode::FORBIDDEN, "Sign in with your password to change this".into()));
        }
        Ok(())
    }
}

impl FromRequestParts<Arc<AppState>> for Caller {
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<AppState>) -> Result<Self, Failure> {
        let unauthorized = || Failure(StatusCode::UNAUTHORIZED, "Sign in first".into());
        let bearer = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::to_string);
        let token = match bearer {
            Some(token) => token,
            None => {
                let token = session_cookie(&parts.headers).ok_or_else(unauthorized)?;
                // A cookie is sent by the browser on its own: a change made with it must carry a header that a page
                // from another site cannot add (it would need a CORS preflight, which this server never grants).
                let safe = matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS);
                if !safe && !is_web_client(&parts.headers) {
                    return Err(Failure(StatusCode::FORBIDDEN, "Cross-site request refused".into()));
                }
                token
            }
        };
        let token_hash = cleanroom_auth::token_hash(token.trim());
        let session = state.store.session(&token_hash, &now()).await?.ok_or_else(unauthorized)?;
        Ok(Caller {
            user_id: session.user_id,
            username: session.username,
            role: session.role,
            scopes: Scope::split(&session.scopes),
            device_id: session.device_id,
            token_hash,
            expires: session.expires,
        })
    }
}

/// Name of the browser session cookie.
const COOKIE: &str = "cleanroom_session";
/// Header sent by the web dashboard on every request.
pub const WEB_HEADER: &str = "x-cleanroom-web";

fn is_web_client(headers: &HeaderMap) -> bool {
    headers.get(WEB_HEADER).is_some_and(|value| value == "1")
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|value| value.to_str().ok()).flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE).and_then(|rest| rest.strip_prefix('=')).map(str::to_string))
        .filter(|token| !token.is_empty())
}

/// For the web dashboard, the session lives in an HttpOnly cookie that page scripts cannot read, and the token is
/// left out of the response body. Other clients keep the token from the body.
fn deliver(headers: &HeaderMap, mut session: SessionToken, lifetime: chrono::Duration)
           -> (AppendHeaders<Vec<(header::HeaderName, HeaderValue)>>, Json<SessionToken>) {
    let mut set = Vec::new();
    if is_web_client(headers) {
        let cookie = format!("{COOKIE}={}; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age={}", session.token,
                             lifetime.num_seconds());
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            set.push((header::SET_COOKIE, value));
        }
        session.token = String::new();
    }
    (AppendHeaders(set), Json(session))
}

async fn audit(state: &AppState, user_id: Option<i64>, action: &str, detail: &str) {
    if let Err(error) = state.store.audit(&now(), user_id, action, Some(detail)).await {
        log::error!("Audit log: {error:#}");
    }
}

async fn open_session(state: &AppState, user: &UserRecord, device_id: Option<i64>, scopes: Vec<Scope>,
                      lifetime: chrono::Duration) -> Result<SessionToken, Failure> {
    let token = cleanroom_auth::new_token();
    let expires = utc(lifetime);
    state.store
        .create_session(&cleanroom_auth::token_hash(&token), user.id, device_id, &Scope::join(&scopes), &now(), &expires)
        .await?;
    Ok(SessionToken { token, expires, scopes, user: auth_user(user) })
}

fn valid_username(username: &str) -> bool {
    (1..=64).contains(&username.chars().count())
        && username.chars().all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c))
}

// --------------------------------------------------------------------------- handlers

pub async fn setup(State(state): State<Arc<AppState>>, headers: HeaderMap, Json(request): Json<SetupRequest>)
                   -> Result<impl axum::response::IntoResponse, Failure> {
    if state.store.user_count().await? > 0 {
        return Err(Failure(StatusCode::CONFLICT, "This server already has an owner".into()));
    }
    if !valid_username(&request.username) {
        return Err(Failure(StatusCode::BAD_REQUEST, "Use 1 to 64 letters, digits or . _ - @ for the username".into()));
    }
    cleanroom_auth::check_password_strength(&request.password)
        .map_err(|error| Failure(StatusCode::BAD_REQUEST, error.to_string()))?;
    // Checked last, so that a request refused for another reason does not use up the one-time code.
    if !state.take_setup_code(request.setup_code.trim()) {
        audit(&state, None, "setup_refused", "wrong setup code").await;
        return Err(Failure(StatusCode::FORBIDDEN, "Wrong setup code: use the one shown in the server console".into()));
    }
    let password = request.password.clone();
    let hash = tokio::task::spawn_blocking(move || cleanroom_auth::hash_password(&password))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))??;
    let id = state.store.create_user(&request.username, &hash, "owner", &now()).await?;
    let user = state.store.user(id).await?.ok_or_else(|| anyhow::anyhow!("new account vanished"))?;
    audit(&state, Some(id), "setup", &format!("owner account {}", request.username)).await;
    let session = open_session(&state, &user, None, role_scopes("owner"), PASSWORD_SESSION).await?;
    Ok((StatusCode::CREATED, deliver(&headers, session, PASSWORD_SESSION)))
}

pub async fn login(State(state): State<Arc<AppState>>, from: ClientAddr, headers: HeaderMap,
                   Json(request): Json<LoginRequest>)
                   -> Result<impl axum::response::IntoResponse, Failure> {
    let key = format!("user:{}", request.username.to_lowercase());
    if state.auth.locked(&key, from) {
        return Err(Failure(StatusCode::TOO_MANY_REQUESTS, "Too many failed attempts: try again in 15 minutes".into()));
    }
    let wrong = || Failure(StatusCode::UNAUTHORIZED, "Wrong username or password".into());
    let user = state.store.user_by_name(&request.username).await?;
    // Hash even for an unknown user, so that response times do not reveal which accounts exist.
    let stored = user.as_ref().map_or_else(|| state.auth.dummy_hash.clone(), |u| u.password_hash.clone());
    let password = request.password.clone();
    let matches = tokio::task::spawn_blocking(move || cleanroom_auth::verify_password(&password, &stored))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let Some(user) = user.filter(|u| matches && u.disabled == 0) else {
        state.auth.failed(&key, from);
        audit(&state, None, "login_failed", &format!("password, {}", request.username)).await;
        return Err(wrong());
    };
    if user.totp_enabled != 0 {
        let secret = user.totp_secret.clone().unwrap_or_default();
        let Some(code) = request.totp.as_deref() else {
            return Err(Failure(StatusCode::UNAUTHORIZED, "Two-factor code required".into()));
        };
        let step = cleanroom_auth::verify_totp(&secret, code, chrono::Utc::now().timestamp() as u64);
        let fresh = match step {
            Some(step) => state.store.use_totp_step(user.id, step as i64).await?,
            None => false,
        };
        if !fresh {
            state.auth.failed(&key, from);
            audit(&state, Some(user.id), "login_failed", "two-factor code").await;
            return Err(Failure(StatusCode::UNAUTHORIZED, "Wrong or already used two-factor code".into()));
        }
    }
    state.auth.succeeded(&key);
    audit(&state, Some(user.id), "login", "password").await;
    let session = open_session(&state, &user, None, role_scopes(&user.role), PASSWORD_SESSION).await?;
    Ok(deliver(&headers, session, PASSWORD_SESSION))
}

pub async fn logout(State(state): State<Arc<AppState>>, caller: Caller)
                    -> Result<(StatusCode, AppendHeaders<[(header::HeaderName, &'static str); 1]>), Failure> {
    state.store.delete_session(&caller.token_hash).await?;
    let clear = "cleanroom_session=; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=0";
    Ok((StatusCode::NO_CONTENT, AppendHeaders([(header::SET_COOKIE, clear)])))
}

pub async fn me(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<Me>, Failure> {
    let user = state.store.user(caller.user_id).await?.ok_or_else(|| anyhow::anyhow!("account vanished"))?;
    Ok(Json(Me { user: auth_user(&user), scopes: caller.scopes, device_id: caller.device_id, expires: caller.expires }))
}

pub async fn totp_setup(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<TotpSetup>, Failure> {
    caller.require_password_session()?;
    let user = state.store.user(caller.user_id).await?.ok_or_else(|| anyhow::anyhow!("account vanished"))?;
    if user.totp_enabled != 0 {
        return Err(Failure(StatusCode::CONFLICT, "Two-factor authentication is already on".into()));
    }
    let secret = cleanroom_auth::new_totp_secret();
    state.store.set_totp(user.id, Some(&secret), false).await?;
    Ok(Json(TotpSetup { uri: cleanroom_auth::totp_uri(&secret, &user.username), secret }))
}

/// Checks a TOTP code of the caller's secret, once.
async fn check_code(state: &AppState, user: &UserRecord, code: &str) -> Result<(), Failure> {
    let secret = user.totp_secret.clone().ok_or_else(|| Failure(StatusCode::CONFLICT, "Set up two-factor first".into()))?;
    let step = cleanroom_auth::verify_totp(&secret, code, chrono::Utc::now().timestamp() as u64);
    let fresh = match step {
        Some(step) => state.store.use_totp_step(user.id, step as i64).await?,
        None => false,
    };
    if fresh { Ok(()) } else { Err(Failure(StatusCode::BAD_REQUEST, "Wrong or already used code".into())) }
}

pub async fn totp_enable(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<TotpCode>)
                         -> Result<Json<AuthUser>, Failure> {
    caller.require_password_session()?;
    let user = state.store.user(caller.user_id).await?.ok_or_else(|| anyhow::anyhow!("account vanished"))?;
    if user.totp_enabled != 0 {
        return Err(Failure(StatusCode::CONFLICT, "Two-factor authentication is already on".into()));
    }
    check_code(&state, &user, &request.code).await?; // records the code as used
    state.store.enable_totp(user.id).await?;
    audit(&state, Some(user.id), "totp_enabled", "").await;
    let user = state.store.user(user.id).await?.ok_or_else(|| anyhow::anyhow!("account vanished"))?;
    Ok(Json(auth_user(&user)))
}

pub async fn totp_disable(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<TotpCode>)
                          -> Result<Json<AuthUser>, Failure> {
    caller.require_password_session()?;
    let user = state.store.user(caller.user_id).await?.ok_or_else(|| anyhow::anyhow!("account vanished"))?;
    if user.totp_enabled == 0 {
        return Err(Failure(StatusCode::CONFLICT, "Two-factor authentication is off".into()));
    }
    check_code(&state, &user, &request.code).await?;
    state.store.set_totp(user.id, None, false).await?;
    audit(&state, Some(user.id), "totp_disabled", "").await;
    let user = state.store.user(user.id).await?.ok_or_else(|| anyhow::anyhow!("account vanished"))?;
    Ok(Json(auth_user(&user)))
}

fn device_info(device: &DeviceRecord) -> DeviceInfo {
    DeviceInfo {
        id: device.id,
        name: device.name.clone(),
        fingerprint: DevicePublicKey::decode(&device.public_key).map(|k| k.fingerprint()).unwrap_or_default(),
        scopes: Scope::split(&device.scopes),
        created: device.created.clone(),
        last_used: device.last_used.clone(),
        revoked: device.revoked.clone(),
    }
}

pub async fn devices(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<Vec<DeviceInfo>>, Failure> {
    caller.require(Scope::Admin)?;
    Ok(Json(state.store.devices(caller.user_id).await?.iter().map(device_info).collect()))
}

pub async fn enroll(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<EnrollDevice>)
                    -> Result<(StatusCode, Json<DeviceInfo>), Failure> {
    caller.require_password_session()?;
    let name = request.name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(Failure(StatusCode::BAD_REQUEST, "Give the device a name (80 characters at most)".into()));
    }
    if request.scopes.is_empty() || request.scopes.iter().any(|scope| !caller.scopes.contains(scope)) {
        return Err(Failure(StatusCode::BAD_REQUEST, "A device needs at least one scope, all held by this session".into()));
    }
    let key = DevicePublicKey::decode(&request.public_key)
        .map_err(|error| Failure(StatusCode::BAD_REQUEST, format!("Invalid device key: {error}")))?;
    let id = state.store
        .create_device(caller.user_id, name, &key.encode(), &Scope::join(&request.scopes), &now())
        .await?;
    audit(&state, Some(caller.user_id), "device_enrolled", &format!("{id} {name} {}", key.fingerprint())).await;
    let device = state.store.device(id).await?.ok_or_else(|| anyhow::anyhow!("new device vanished"))?;
    Ok((StatusCode::CREATED, Json(device_info(&device))))
}

pub async fn revoke(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                    -> Result<StatusCode, Failure> {
    caller.require(Scope::Admin)?;
    if !state.store.revoke_device(id, caller.user_id, &now()).await? {
        return Err(Failure(StatusCode::NOT_FOUND, "Device not found".into()));
    }
    audit(&state, Some(caller.user_id), "device_revoked", &id.to_string()).await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn challenge(State(state): State<Arc<AppState>>, Json(request): Json<ChallengeRequest>)
                       -> Result<Json<Challenge>, Failure> {
    let device = state.store.device(request.device_id).await?;
    if device.is_none_or(|d| d.revoked.is_some()) {
        return Err(Failure(StatusCode::UNAUTHORIZED, "Unknown or revoked device".into()));
    }
    let nonce = cleanroom_auth::new_nonce();
    let expires = utc(CHALLENGE_LIFETIME);
    state.store.create_challenge(&nonce, request.device_id, &expires, &now()).await?;
    Ok(Json(Challenge { nonce, server_id: state.auth.server_id.clone(), expires }))
}

pub async fn device_login(State(state): State<Arc<AppState>>, from: ClientAddr, Json(request): Json<DeviceLogin>)
                          -> Result<Json<SessionToken>, Failure> {
    let key = format!("device:{}", request.device_id);
    if state.auth.locked(&key, from) {
        return Err(Failure(StatusCode::TOO_MANY_REQUESTS, "Too many failed attempts: try again in 15 minutes".into()));
    }
    let refused = || Failure(StatusCode::UNAUTHORIZED, "Device sign-in refused".into());
    // The challenge is consumed first: a nonce is never accepted twice, whatever the outcome.
    if !state.store.take_challenge(&request.nonce, request.device_id, &now()).await? {
        state.auth.failed(&key, from);
        return Err(refused());
    }
    let device = state.store.device(request.device_id).await?.filter(|d| d.revoked.is_none()).ok_or_else(refused)?;
    let user = state.store.user(device.user_id).await?.filter(|u| u.disabled == 0).ok_or_else(refused)?;
    let public = DevicePublicKey::decode(&device.public_key).map_err(|_| refused())?;
    let nonce = cleanroom_auth::decode_nonce(&request.nonce).map_err(|_| refused())?;
    let (server_id, signature) = (state.auth.server_id.clone(), request.signature.clone());
    let valid = tokio::task::spawn_blocking(move || public.verify_login(&server_id, &nonce, &signature))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if !valid {
        state.auth.failed(&key, from);
        audit(&state, Some(user.id), "login_failed", &format!("device {}", device.id)).await;
        return Err(refused());
    }
    state.auth.succeeded(&key);
    state.store.touch_device(device.id, &now()).await?;
    audit(&state, Some(user.id), "login", &format!("device {} {}", device.id, device.name)).await;
    // A device never gets more than its account's role allows.
    let allowed = role_scopes(&user.role);
    let scopes: Vec<Scope> = Scope::split(&device.scopes).into_iter().filter(|s| allowed.contains(s)).collect();
    Ok(Json(open_session(&state, &user, Some(device.id), scopes, DEVICE_SESSION).await?))
}

// --------------------------------------------------------------------------- accounts

fn user_info(user: &UserRecord) -> UserInfo {
    UserInfo { user: auth_user(user), disabled: user.disabled != 0 }
}

pub async fn users(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<Vec<UserInfo>>, Failure> {
    caller.require(Scope::Admin)?;
    Ok(Json(state.store.users().await?.iter().map(user_info).collect()))
}

pub async fn create_user(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<CreateUser>)
                         -> Result<(StatusCode, Json<UserInfo>), Failure> {
    caller.require_password_session()?;
    if !["admin", "member", "guest"].contains(&request.role.as_str()) {
        return Err(Failure(StatusCode::BAD_REQUEST, "The role must be admin, member or guest".into()));
    }
    if request.role == "admin" && caller.role != "owner" {
        return Err(Failure(StatusCode::FORBIDDEN, "Only the owner can create administrators".into()));
    }
    if !valid_username(&request.username) {
        return Err(Failure(StatusCode::BAD_REQUEST, "Use 1 to 64 letters, digits or . _ - @ for the username".into()));
    }
    cleanroom_auth::check_password_strength(&request.password)
        .map_err(|error| Failure(StatusCode::BAD_REQUEST, error.to_string()))?;
    if state.store.user_by_name(&request.username).await?.is_some() {
        return Err(Failure(StatusCode::CONFLICT, "This username is taken".into()));
    }
    let password = request.password.clone();
    let hash = tokio::task::spawn_blocking(move || cleanroom_auth::hash_password(&password))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))??;
    let id = state.store.create_user(&request.username, &hash, &request.role, &now()).await?;
    audit(&state, Some(caller.user_id), "user_created", &format!("{id} {} {}", request.username, request.role)).await;
    let user = state.store.user(id).await?.ok_or_else(|| anyhow::anyhow!("new account vanished"))?;
    Ok((StatusCode::CREATED, Json(user_info(&user))))
}

async fn set_disabled(state: &AppState, caller: &Caller, id: i64, disabled: bool) -> Result<Json<UserInfo>, Failure> {
    caller.require_password_session()?;
    if id == caller.user_id {
        return Err(Failure(StatusCode::BAD_REQUEST, "You cannot disable your own account".into()));
    }
    let target = state.store.user(id).await?.ok_or_else(|| Failure(StatusCode::NOT_FOUND, "Account not found".into()))?;
    if target.role == "admin" && caller.role != "owner" {
        return Err(Failure(StatusCode::FORBIDDEN, "Only the owner can change administrators".into()));
    }
    if !state.store.set_user_disabled(id, disabled).await? {
        return Err(Failure(StatusCode::FORBIDDEN, "The owner account cannot be disabled".into()));
    }
    audit(state, Some(caller.user_id), if disabled { "user_disabled" } else { "user_enabled" }, &id.to_string()).await;
    let user = state.store.user(id).await?.ok_or_else(|| anyhow::anyhow!("account vanished"))?;
    Ok(Json(user_info(&user)))
}

pub async fn disable_user(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                          -> Result<Json<UserInfo>, Failure> {
    set_disabled(&state, &caller, id, true).await
}

pub async fn enable_user(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                         -> Result<Json<UserInfo>, Failure> {
    set_disabled(&state, &caller, id, false).await
}

/// Changes the caller's password (password sessions only) and ends their other sessions.
pub async fn change_password(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<ChangePassword>)
                             -> Result<StatusCode, Failure> {
    if caller.device_id.is_some() {
        return Err(Failure(StatusCode::FORBIDDEN, "Sign in with your password to change it".into()));
    }
    let user = state.store.user(caller.user_id).await?.ok_or_else(|| anyhow::anyhow!("account vanished"))?;
    let (current, stored) = (request.current.clone(), user.password_hash.clone());
    let matches = tokio::task::spawn_blocking(move || cleanroom_auth::verify_password(&current, &stored))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if !matches {
        audit(&state, Some(user.id), "password_change_refused", "wrong current password").await;
        return Err(Failure(StatusCode::FORBIDDEN, "Wrong current password".into()));
    }
    cleanroom_auth::check_password_strength(&request.new)
        .map_err(|error| Failure(StatusCode::BAD_REQUEST, error.to_string()))?;
    let new = request.new.clone();
    let hash = tokio::task::spawn_blocking(move || cleanroom_auth::hash_password(&new))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))??;
    state.store.set_password(user.id, &hash).await?;
    state.store.delete_other_sessions(user.id, &caller.token_hash).await?;
    audit(&state, Some(user.id), "password_changed", "other sessions ended").await;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn audit_log(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<Vec<cleanroom_api::AuditEntry>>, Failure> {
    caller.require(Scope::Admin)?;
    let entries = state.store.audit_log(200).await?;
    Ok(Json(entries.into_iter().map(|e| cleanroom_api::AuditEntry { id: e.id, at: e.at, user_id: e.user_id, action: e.action, detail: e.detail }).collect()))
}

#[cfg(test)]
mod throttle_tests {
    use super::*;

    fn throttle() -> AuthState {
        AuthState { server_id: String::new(), failures: Mutex::default(), dummy_hash: String::new() }
    }

    fn from(ip: &str) -> ClientAddr {
        ClientAddr(Some(ip.parse().unwrap()))
    }

    #[test]
    fn one_address_trying_many_accounts_is_locked_out() {
        let auth = throttle();
        let attacker = from("203.0.113.7");
        for n in 0..MAX_ADDRESS_FAILURES {
            assert!(!auth.locked(&format!("user:victim{n}"), attacker));
            auth.failed(&format!("user:victim{n}"), attacker);
        }
        // Every account is now refused from that address, even one never tried; other addresses are not.
        assert!(auth.locked("user:someone-else", attacker));
        assert!(!auth.locked("user:someone-else", from("198.51.100.1")));
    }

    #[test]
    fn an_account_is_locked_after_a_few_failures_and_loopback_is_never_locked_as_an_address() {
        let auth = throttle();
        let home = from("127.0.0.1");
        for _ in 0..MAX_FAILURES {
            auth.failed("user:me", home);
        }
        assert!(auth.locked("user:me", home));
        assert!(!auth.locked("user:other", home));
    }

    #[test]
    fn old_failures_are_forgotten() {
        let auth = throttle();
        let address = from("192.0.2.4");
        for _ in 0..MAX_FAILURES - 1 {
            auth.failed("user:me", address);
        }
        // Pretend the last failure happened longer ago than a lockout.
        auth.failures.lock().unwrap().get_mut("user:me").unwrap().2 = Instant::now() - LOCKOUT - Duration::from_secs(1);
        auth.failed("user:me", address);
        assert!(!auth.locked("user:me", address));
    }

    #[test]
    fn the_table_does_not_grow_without_bound() {
        let auth = throttle();
        for n in 0..MAX_ENTRIES + 500 {
            auth.failed(&format!("user:made-up-{n}"), ClientAddr::default());
        }
        assert!(auth.failures.lock().unwrap().len() <= MAX_ENTRIES);
    }
}
