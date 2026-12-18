//! Uploads stop before they fill the disk. A test binary of its own: it changes the reserve for the process.

mod support;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use cleanroom_testkit::*;
use support::*;
use tower::ServiceExt;

#[tokio::test]
async fn an_upload_that_would_fill_the_disk_is_refused() {
    // SAFETY: the only test of this binary, before any other thread reads the variable.
    unsafe { std::env::set_var("CLEANROOM_MIN_FREE_BYTES", (u64::MAX / 4).to_string()) };
    let env = Env::new();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let body = b"some photo".to_vec();
    let sha: String = <sha2::Sha256 as sha2::Digest>::digest(&body).iter().map(|b| format!("{b:02x}")).collect();
    let request = Request::builder().method("PUT").uri(format!("/api/v1/uploads/{sha}?name=a.jpg"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_LENGTH, body.len())
        .body(Body::from(body)).unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
    // Nothing was kept, and no import was queued.
    assert!(!env.library.join("uploads").join(&sha).exists());
    assert!(state.jobs.list(10).await.unwrap().is_empty());
}
