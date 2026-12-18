//! The Android app's native side. Kotlin calls these functions through plain JNI (class `bzh.v.cleanroom.Native`);
//! each returns JSON, `{"ok": ...}` or `{"error": "..."}`, except `bytes` which returns the raw body or null.
//!
//! The device key (Ed25519 + SLH-DSA) lives in the app's private storage, which only the app can read and which
//! Android encrypts at rest. TLS to a server with a self-signed certificate is pinned to its fingerprint, checked
//! by the user when pairing.

use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{anyhow, bail, Context, Result};
use cleanroom_api::{Scope, SessionToken};
use cleanroom_client::keystore::KeyStore;
use cleanroom_client::{Client, Remote, Remotes};
use jni::objects::{JClass, JString};
use jni::sys::{jbyteArray, jint, jlong, jstring};
use jni::JNIEnv;
use serde_json::{json, Value};

/// The one remote of the app.
const REMOTE: &str = "server";

struct State {
    dir: PathBuf,
    client: Option<Arc<Client>>,
    session: Option<SessionToken>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State { dir: PathBuf::new(), client: None, session: None }))
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("a runtime")
    })
}

fn keys(dir: &std::path::Path) -> KeyStore {
    KeyStore::Files(dir.join("keys"))
}

fn client() -> Result<Arc<Client>> {
    state().lock().unwrap().client.clone().ok_or_else(|| anyhow!("Not paired with a server yet"))
}

/// A session from the device key, kept until the server refuses it.
async fn session(client: &Client, fresh: bool) -> Result<SessionToken> {
    if !fresh {
        if let Some(session) = state().lock().unwrap().session.clone() {
            return Ok(session);
        }
    }
    let session = client.device_session().await?;
    state().lock().unwrap().session = Some(session.clone());
    Ok(session)
}

/// An authenticated request, signing in again once if the session has expired.
async fn request(method: &str, path: &str, body: Option<Vec<u8>>) -> Result<(u16, Vec<u8>)> {
    let client = client()?;
    let first = client.raw(&session(&client, false).await?, method, path, body.clone()).await?;
    if first.0 != 401 {
        return Ok(first);
    }
    client.raw(&session(&client, true).await?, method, path, body).await
}

fn init(dir: &str) -> Result<Value> {
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    let remotes = Remotes::load(&dir)?;
    let client = match remotes.remotes.get(REMOTE) {
        Some(remote) if remote.device_id.is_some() => Some(Arc::new(Client::new(REMOTE, remote.clone(), keys(&dir))?)),
        _ => None,
    };
    let account = client.as_ref().map(|c| account_json(c.remote()));
    *state().lock().unwrap() = State { dir, client, session: None };
    Ok(account.unwrap_or(Value::Null))
}

fn account_json(remote: &Remote) -> Value {
    json!({"url": remote.url, "username": remote.username, "fingerprint": remote.fingerprint})
}

fn probe(url: &str) -> Result<Value> {
    let probe = runtime().block_on(cleanroom_client::probe(url.trim()))?;
    Ok(json!({"version": probe.health.version, "fingerprint": probe.fingerprint}))
}

fn pair(url: &str, fingerprint: &str, username: &str, password: &str, totp: &str, device: &str) -> Result<Value> {
    let dir = state().lock().unwrap().dir.clone();
    let remote = Remote {
        url: url.trim().trim_end_matches('/').to_string(),
        fingerprint: Some(fingerprint.trim()).filter(|f| !f.is_empty()).map(str::to_string),
        username: None,
        device_id: None,
    };
    let mut client = Client::new(REMOTE, remote, keys(&dir))?;
    let remote = runtime().block_on(async {
        let totp = Some(totp.trim()).filter(|t| !t.is_empty());
        let session = client.password_login(username.trim(), password, totp).await?;
        // Delete: reviewing duplicates sets one copy aside; the phone never deletes from the library otherwise.
        client.enroll(&session, device, &[Scope::Read, Scope::Upload, Scope::Organise, Scope::Delete]).await
    })?;
    let mut remotes = Remotes::load(&dir)?;
    remotes.remotes.insert(REMOTE.into(), remote.clone());
    remotes.active = Some(REMOTE.into());
    remotes.save(&dir)?;
    let client = Client::new(REMOTE, remote.clone(), keys(&dir))?;
    let mut state = state().lock().unwrap();
    state.client = Some(Arc::new(client));
    state.session = None;
    Ok(account_json(&remote))
}

/// After a change of network: a new client, so that no request waits on a connection of the network just left.
/// The session is kept (the server still knows it).
fn reset() -> Result<Value> {
    let mut state = state().lock().unwrap();
    if let Some(client) = &state.client {
        let fresh = Client::new(REMOTE, client.remote().clone(), keys(&state.dir))?;
        state.client = Some(Arc::new(fresh));
    }
    Ok(Value::Null)
}

fn sign_out() -> Result<Value> {
    let mut state = state().lock().unwrap();
    if let Some(client) = state.client.take() {
        client.forget_key();
    }
    state.session = None;
    let mut remotes = Remotes::load(&state.dir)?;
    remotes.remotes.remove(REMOTE);
    remotes.active = None;
    remotes.save(&state.dir)?;
    Ok(Value::Null)
}

fn call(method: &str, path: &str, body: &str) -> Result<Value> {
    let body = (!body.is_empty()).then(|| body.as_bytes().to_vec());
    let (status, bytes) = runtime().block_on(request(method, path, body))?;
    let parsed: Value =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
    if !(200..300).contains(&status) {
        let message = parsed.get("error").and_then(Value::as_str).map(str::to_string)
            .unwrap_or_else(|| format!("The server answered {status}"));
        bail!(message);
    }
    Ok(parsed)
}

/// A file descriptor lent by Kotlin, duplicated so that both sides close their own.
fn borrowed_file(fd: jint) -> Result<std::fs::File> {
    if fd < 0 {
        bail!("no file");
    }
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let owned: OwnedFd = borrowed.try_clone_to_owned().context("duplicating the file descriptor")?;
    Ok(std::fs::File::from(owned))
}

fn sha256(fd: jint) -> Result<Value> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek};
    let mut file = borrowed_file(fd)?;
    file.rewind()?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    let hex: String = digest.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(Value::String(hex))
}

fn upload_state(sha: &str) -> Result<Value> {
    let client = client()?;
    let status = runtime().block_on(async {
        match client.upload_state(&session(&client, false).await?, sha).await {
            Err(e) if e.to_string().contains("401") => client.upload_state(&session(&client, true).await?, sha).await,
            other => other,
        }
    })?;
    Ok(serde_json::to_value(status.state)?)
}

/// `shas`: a JSON array of SHA-256; answers an object from each to its state.
fn upload_states(shas: &str) -> Result<Value> {
    let shas: Vec<String> = serde_json::from_str(shas).context("expected a JSON array of SHA-256")?;
    let client = client()?;
    let states = runtime().block_on(async {
        match client.upload_states(&session(&client, false).await?, &shas).await {
            Err(e) if e.to_string().contains("401") => client.upload_states(&session(&client, true).await?, &shas).await,
            other => other,
        }
    })?;
    Ok(serde_json::to_value(states)?)
}

fn upload(fd: jint, sha: &str, name: &str, modified_ms: jlong) -> Result<Value> {
    use std::io::Seek;
    let client = client()?;
    let mut file = borrowed_file(fd)?;
    file.rewind()?;
    let modified = (modified_ms > 0).then_some(modified_ms);
    let status = runtime().block_on(async {
        let session = session(&client, true).await?;
        client.upload(&session, sha, name, modified, tokio::fs::File::from_std(file)).await
    })?;
    Ok(serde_json::to_value(status.state)?)
}

// --------------------------------------------------------------------------- video relay

/// Android's media player cannot trust a pinned self-signed certificate, so videos are relayed: the player reads
/// `http://127.0.0.1:<port>/<secret>/api/...` and the relay fetches it over the pinned TLS connection, ranges
/// included (seeking). Every app of the phone can reach 127.0.0.1: the random secret in the path keeps them out.
struct Relay {
    port: u16,
    secret: String,
}

fn relay() -> Result<&'static Relay> {
    static RELAY: OnceLock<Relay> = OnceLock::new();
    if let Some(relay) = RELAY.get() {
        return Ok(relay);
    }
    let mut bytes = [0u8; 24];
    std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))?;
    let secret: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let listener = runtime().block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let port = listener.local_addr()?.port();
    let accepted_secret = secret.clone();
    runtime().spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let secret = accepted_secret.clone();
            tokio::spawn(async move {
                let _ = relay_one(stream, &secret).await;
            });
        }
    });
    Ok(RELAY.get_or_init(|| Relay { port, secret }))
}

/// One request: `GET /<secret>/api/...`, forwarded with its `Range`, the answer streamed back.
async fn relay_one(mut stream: tokio::net::TcpStream, secret: &str) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 || stream.read(&mut byte).await? == 0 {
            return Ok(());
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or("").split(' ');
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let range = lines.find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("range")).map(|(_, v)| v.trim().to_string()));
    let path = target.strip_prefix('/').and_then(|t| t.strip_prefix(secret)).filter(|p| p.starts_with("/api/"));
    let Some(path) = path.filter(|_| method == "GET" || method == "HEAD") else {
        stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        return Ok(());
    };
    let client = client()?;
    let mut response = client.stream(&session(&client, false).await?, path, range.as_deref()).await?;
    if response.status().as_u16() == 401 {
        response = client.stream(&session(&client, true).await?, path, range.as_deref()).await?;
    }
    let status = response.status();
    let mut out = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), status.canonical_reason().unwrap_or(""));
    for name in ["content-type", "content-length", "content-range", "accept-ranges", "last-modified", "etag"] {
        if let Some(value) = response.headers().get(name).and_then(|v| v.to_str().ok()) {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    out.push_str("Connection: close\r\n\r\n");
    stream.write_all(out.as_bytes()).await?;
    if method == "GET" {
        while let Some(chunk) = response.chunk().await? {
            stream.write_all(&chunk).await?;
        }
    }
    stream.flush().await?;
    Ok(())
}

fn relay_url(path: &str) -> Result<Value> {
    if !path.starts_with("/api/") {
        bail!("only API paths can be relayed");
    }
    let relay = relay()?;
    Ok(Value::String(format!("http://127.0.0.1:{}/{}{path}", relay.port, relay.secret)))
}

// --------------------------------------------------------------------------- JNI

fn reply(env: &mut JNIEnv, result: Result<Value>) -> jstring {
    let text = match result {
        Ok(value) => json!({"ok": value}).to_string(),
        Err(error) => json!({"error": format!("{error:#}")}).to_string(),
    };
    env.new_string(text).map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut())
}

fn text(env: &mut JNIEnv, value: &JString) -> String {
    if value.is_null() {
        return String::new();
    }
    env.get_string(value).map(String::from).unwrap_or_default()
}

/// Runs `f`, turning a panic into an error reply rather than a crash of the app.
fn guarded(env: &mut JNIEnv, f: impl FnOnce(&mut JNIEnv) -> Result<Value>) -> jstring {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(env)))
        .unwrap_or_else(|_| Err(anyhow!("internal error")));
    reply(env, result)
}

#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_init(mut env: JNIEnv, _: JClass, dir: JString) -> jstring {
    guarded(&mut env, |env| init(&text(env, &dir)))
}

#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_probe(mut env: JNIEnv, _: JClass, url: JString) -> jstring {
    guarded(&mut env, |env| probe(&text(env, &url)))
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_bzh_v_cleanroom_Native_pair(mut env: JNIEnv, _: JClass, url: JString, fingerprint: JString,
                                                       username: JString, password: JString, totp: JString,
                                                       device: JString) -> jstring {
    guarded(&mut env, |env| {
        let (url, fingerprint, username) = (text(env, &url), text(env, &fingerprint), text(env, &username));
        let (password, totp, device) = (text(env, &password), text(env, &totp), text(env, &device));
        pair(&url, &fingerprint, &username, &password, &totp, &device)
    })
}

#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_reset(mut env: JNIEnv, _: JClass) -> jstring {
    guarded(&mut env, |_| reset())
}

#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_signOut(mut env: JNIEnv, _: JClass) -> jstring {
    guarded(&mut env, |_| sign_out())
}

#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_call(mut env: JNIEnv, _: JClass, method: JString, path: JString,
                                                       body: JString) -> jstring {
    guarded(&mut env, |env| call(&text(env, &method), &text(env, &path), &text(env, &body)))
}

/// The raw body of a GET (thumbnails, previews), or null on any error.
#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_bytes(mut env: JNIEnv, _: JClass, path: JString) -> jbyteArray {
    let path = text(&mut env, &path);
    let result = std::panic::catch_unwind(|| runtime().block_on(request("GET", &path, None)));
    match result {
        Ok(Ok((200, bytes))) => env.byte_array_from_slice(&bytes).map(|a| a.into_raw()).unwrap_or(std::ptr::null_mut()),
        _ => std::ptr::null_mut(),
    }
}

/// A local URL the media player can read `path` (an API path) from; see the video relay.
#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_relayUrl(mut env: JNIEnv, _: JClass, path: JString) -> jstring {
    guarded(&mut env, |env| relay_url(&text(env, &path)))
}

#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_sha256(mut env: JNIEnv, _: JClass, fd: jint) -> jstring {
    guarded(&mut env, |_| sha256(fd))
}

#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_uploadState(mut env: JNIEnv, _: JClass, sha: JString) -> jstring {
    guarded(&mut env, |env| upload_state(&text(env, &sha)))
}

#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_uploadStates(mut env: JNIEnv, _: JClass, shas: JString) -> jstring {
    guarded(&mut env, |env| upload_states(&text(env, &shas)))
}

#[no_mangle]
pub extern "system" fn Java_bzh_v_cleanroom_Native_upload(mut env: JNIEnv, _: JClass, fd: jint, sha: JString,
                                                         name: JString, modified: jlong) -> jstring {
    guarded(&mut env, |env| upload(fd, &text(env, &sha), &text(env, &name), modified))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_relay_answers_only_with_its_secret_and_only_for_api_paths() {
        use std::io::{Read, Write};
        let url = match relay_url("/api/v1/media/original?path=a.mp4").unwrap() {
            Value::String(url) => url,
            other => panic!("{other}"),
        };
        let relay = relay().unwrap();
        assert!(url.starts_with(&format!("http://127.0.0.1:{}/{}/api/", relay.port, relay.secret)));
        assert_eq!(relay.secret.len(), 48);
        assert!(relay_url("/etc/passwd").is_err());
        let ask = |target: &str| {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
            write!(stream, "GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer);
            answer
        };
        assert!(ask("/wrong-secret/api/v1/health").starts_with("HTTP/1.1 403"));
        assert!(ask(&format!("/{}/etc/passwd", relay.secret)).starts_with("HTTP/1.1 403"));
        assert!(ask("/api/v1/health").starts_with("HTTP/1.1 403"), "no secret");
    }

    #[test]
    fn the_hash_of_a_lent_file_is_its_sha256_and_the_lender_keeps_its_descriptor() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let path = std::env::temp_dir().join(format!("cleanroom-mobile-{}", std::process::id()));
        let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        file.write_all(b"cleanroom").unwrap();
        let expected: String = {
            use sha2::{Digest, Sha256};
            Sha256::digest(b"cleanroom").iter().map(|b| format!("{b:02x}")).collect()
        };
        assert_eq!(sha256(file.as_raw_fd()).unwrap(), Value::String(expected));
        // Still usable: only the duplicate was closed.
        file.write_all(b"!").unwrap();
        assert!(sha256(-1).is_err());
    }
}
