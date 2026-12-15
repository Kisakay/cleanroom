//! Uploads from devices: asked by SHA-256, sent once, checked, imported, then reported as stored.

mod support;

use axum::http::StatusCode;
use cleanroom_api::{UploadState, UploadStatus};
use cleanroom_testkit::*;
use sha2::{Digest, Sha256};
use support::*;

async fn status(router: &axum::Router, token: &str, sha: &str) -> UploadState {
    let (code, _, body) = send(router, "GET", &format!("/api/v1/uploads/{sha}"), Some(token), None).await;
    assert_eq!(code, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice::<UploadStatus>(&body).unwrap().state
}

async fn put(router: &axum::Router, token: &str, sha: &str, name: &str, bytes: Vec<u8>) -> (StatusCode, Vec<u8>) {
    let request = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/api/v1/uploads/{sha}?name={name}&modified=1700000000000"))
        .header("authorization", format!("Bearer {token}"))
        .body(axum::body::Body::from(bytes))
        .unwrap();
    let response = tower::ServiceExt::oneshot(router.clone(), request).await.unwrap();
    let code = response.status();
    let body = http_body_util::BodyExt::collect(response.into_body()).await.unwrap().to_bytes().to_vec();
    (code, body)
}

fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() { stack.push(path) } else { out.push(path) }
        }
    }
    out
}

#[tokio::test]
async fn a_photo_is_sent_once_checked_imported_and_then_stored() {
    let env = Env::new();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let photo_path = env.source.join("phone.jpg");
    save_jpeg(&scene(31), &photo_path, 90, Some(&exif("2025:06:01 09:00:00")));
    let photo = std::fs::read(&photo_path).unwrap();
    let sha: String = Sha256::digest(&photo).iter().map(|b| format!("{b:02x}")).collect();

    assert_eq!(send(&router, "GET", &format!("/api/v1/uploads/{sha}"), None, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(send(&router, "GET", "/api/v1/uploads/nothex", Some(&token), None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(status(&router, &token, &sha).await, UploadState::Missing);

    // A body that does not match its hash is refused and leaves nothing behind.
    let mut damaged = photo.clone();
    damaged[200] ^= 1;
    assert_eq!(put(&router, &token, &sha, "phone.jpg", damaged).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(status(&router, &token, &sha).await, UploadState::Missing);

    // The real file: received, then imported by a job of its own.
    let (code, body) = put(&router, &token, &sha, "..%2F..%2Fphone.jpg", photo.clone()).await;
    assert_eq!(code, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let mut now = serde_json::from_slice::<UploadStatus>(&body).unwrap().state;
    assert!(matches!(now, UploadState::Pending | UploadState::Stored));
    for _ in 0..300 {
        if now == UploadState::Stored {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        now = status(&router, &token, &sha).await;
    }
    assert_eq!(now, UploadState::Stored, "imported");
    let filed = files_under(&env.library.join("dedup"));
    assert!(filed.iter().any(|p| std::fs::read(p).is_ok_and(|b| b == photo)), "the very same bytes in dedup");
    // The uploaded copy is gone once its copy in the library is verified, and the name stayed a name.
    let uploads = env.library.join("uploads");
    for _ in 0..50 {
        if files_under(&uploads).is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(files_under(&uploads).is_empty(), "{:?}", files_under(&uploads));
    assert!(!env.library.join("phone.jpg").exists() && !env.tmp.path().join("phone.jpg").exists());

    // Many at once: the stored one, an unknown one, and a malformed one refused.
    let unknown = "0".repeat(64);
    let body = serde_json::json!({"sha256": [sha.clone(), unknown.clone()]});
    let (code, _, bytes) = send(&router, "POST", "/api/v1/uploads/states", Some(&token), Some(body)).await;
    assert_eq!(code, StatusCode::OK);
    let states: std::collections::BTreeMap<String, UploadState> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!((states[&sha], states[&unknown]), (UploadState::Stored, UploadState::Missing));
    let bad = serde_json::json!({"sha256": ["nothex"]});
    assert_eq!(send(&router, "POST", "/api/v1/uploads/states", Some(&token), Some(bad)).await.0, StatusCode::BAD_REQUEST);

    // Sending it again changes nothing.
    let (code, body) = put(&router, &token, &sha, "phone.jpg", photo).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<UploadStatus>(&body).unwrap().state, UploadState::Stored);
    assert!(files_under(&uploads).is_empty());
}
