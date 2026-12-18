//! `cleanroomd --vault`: sealed start, unlock, the library served from the mount, lock. Runs the real binary
//! (the mount lives in a daemon process of its own); skipped where FUSE is not available.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn fuse() -> bool {
    Path::new("/dev/fuse").exists()
        && std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("fusermount3").exists()))
}

/// A minimal HTTP/1.1 client: (status, body), or status 0 when nothing listens (the server switches between its
/// sealed and unlocked modes).
fn http(port: u16, method: &str, path: &str, body: Option<&str>, token: Option<&str>) -> (u16, String) {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else { return (0, String::new()) };
    stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let body = body.unwrap_or("");
    let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    let request = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                           Content-Type: application/json\r\n{auth}Content-Length: {}\r\n\r\n{body}", body.len());
    let mut response = String::new();
    if stream.write_all(request.as_bytes()).is_err() || stream.read_to_string(&mut response).is_err() {
        // Cut while the server changes mode.
        return (0, String::new());
    }
    let status = response.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let body = response.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    // Chunked bodies: keep the JSON between the first '{' and the last '}'.
    let json = match (body.find('{'), body.rfind('}')) {
        (Some(a), Some(b)) if a <= b => body[a..=b].to_string(),
        _ => body,
    };
    (status, json)
}

fn wait_until(port: u16, mut ready: impl FnMut(&str) -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        let (status, body) = http(port, "GET", "/api/v1/vault/status", None, None);
        if status == 200 && ready(&body) {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("the server never got ready");
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0.id() as i32, libc::SIGINT) };
        let _ = self.0.wait();
    }
}

fn no_plaintext_under(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            let path = entry.path();
            assert!(!path.to_string_lossy().contains("SECRET"), "{}", path.display());
            if path.is_dir() {
                stack.push(path);
            } else {
                let raw = std::fs::read(&path).unwrap();
                assert!(!String::from_utf8_lossy(&raw).contains("sealed while locked"), "{}", path.display());
                assert!(!raw.starts_with(b"SQLite format 3"), "{}", path.display());
            }
        }
    }
}

#[test]
fn a_vault_library_starts_sealed_and_is_served_once_unlocked() {
    if !fuse() {
        eprintln!("FUSE is not available here: skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let runtime = dir.path().join("runtime");
    std::fs::create_dir(&runtime).unwrap();
    let (vault, words) = cleanroom_vault::Vault::create(&root, None).unwrap();
    drop(vault);
    cleanroom_vault::seal_into_inbox(&root, "sealed/IMG_SECRET.png", &mut &b"sealed while locked"[..]).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let console = dir.path().join("console.txt");
    let server = Server(
        Command::new(env!("CARGO_BIN_EXE_cleanroomd"))
            .args(["--vault", root.to_str().unwrap(), "--bind", &format!("127.0.0.1:{port}")])
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("CLEANROOM_VAULT_ANCHORS", dir.path().join("anchors"))
            .env("CLEANROOM_VAULT_LEASE_SETTLE_MS", "50")
            .env("CLEANROOM_MODELS_DIR", dir.path().join("models"))
            .stdout(std::fs::File::create(&console).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until(port, |body| body.contains("\"locked\":true"));

    // Sealed: the library is out of reach, and a wrong key is refused.
    assert_eq!(http(port, "GET", "/api/v1/media", None, None).0, 503);
    let wrong = serde_json::json!({"passphrase": "no passphrase here"}).to_string();
    assert_eq!(http(port, "POST", "/api/v1/vault/unlock", Some(&wrong), None).0, 401);

    let right = serde_json::json!({"words": words.as_str()}).to_string();
    let (code, body) = http(port, "POST", "/api/v1/vault/unlock", Some(&right), None);
    assert_eq!(code, 200, "{body}");
    assert!(body.contains("\"imported\":1"), "{body}");
    wait_until(port, |body| body.contains("\"locked\":false"));
    assert_eq!(http(port, "GET", "/api/v1/health", None, None).0, 200);

    // The library lives in the mount, under the runtime directory; the vault directory holds no plaintext.
    let mount: PathBuf = std::fs::read_dir(runtime.join("cleanroom")).unwrap().filter_map(|e| e.ok())
        .map(|e| e.path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("vault-")).unwrap();
    assert_eq!(std::fs::read(mount.join("sealed/IMG_SECRET.png")).unwrap(), b"sealed while locked");
    assert!(mount.join(".cleanroom/catalogue.sqlite").exists());
    no_plaintext_under(&root);

    // Locking takes an administrator; it unmounts and the server is sealed again.
    assert_eq!(http(port, "POST", "/api/v1/vault/lock", None, None).0, 401);
    let printed = std::fs::read_to_string(&console).unwrap();
    let setup_code = printed.lines().find_map(|l| l.split("setup code: ").nth(1)).unwrap().trim().to_string();
    let setup = serde_json::json!({"setup_code": setup_code, "username": "owner",
                                   "password": "correct horse battery staple 42"}).to_string();
    let (code, body) = http(port, "POST", "/api/v1/auth/setup", Some(&setup), None);
    assert_eq!(code, 201, "{body}");
    let token = serde_json::from_str::<serde_json::Value>(&body).unwrap()["token"].as_str().unwrap().to_string();
    assert_eq!(http(port, "POST", "/api/v1/vault/lock", None, Some(&token)).0, 202);
    wait_until(port, |body| body.contains("\"locked\":true"));
    assert!(!mount.join(".cleanroom").exists(), "unmounted");
    assert_eq!(http(port, "GET", "/api/v1/auth/me", None, Some(&token)).0, 503, "nothing is served while locked");
    no_plaintext_under(&root);

    // Unlocked again, the account is still there.
    assert_eq!(http(port, "POST", "/api/v1/vault/unlock", Some(&right), None).0, 200);
    wait_until(port, |body| body.contains("\"locked\":false"));
    assert_eq!(http(port, "GET", "/api/v1/auth/me", None, Some(&token)).0, 200);
    drop(server);
    assert!(!mount.join(".cleanroom").exists(), "unmounted on exit");
}
