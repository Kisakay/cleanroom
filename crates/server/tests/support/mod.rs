//! HTTP helpers for the server tests.
#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

pub const OWNER: &str = "owner";
pub const PASSWORD: &str = "a long test password";

/// Sends a request, with a bearer token when given; returns the status, content type and body.
pub async fn send(router: &axum::Router, method: &str, uri: &str, token: Option<&str>, body: Option<serde_json::Value>)
                  -> (StatusCode, String, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(uri).header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    let response = router.clone().oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let kind = response.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    (status, kind, response.into_body().collect().await.unwrap().to_bytes().to_vec())
}

/// A server on a library, with its state (setup code, store, jobs).
pub async fn app(library: &Path) -> (Arc<cleanroom_server::AppState>, axum::Router) {
    let state = Arc::new(cleanroom_server::open_with_models(library, None, library.join(".cleanroom").join("test-models")).await.unwrap());
    let router = cleanroom_server::router(state.clone());
    (state, router)
}

/// Creates the owner account with the server's one-time setup code and returns its session token.
pub async fn owner_token(router: &axum::Router, state: &cleanroom_server::AppState) -> String {
    let code = state.setup_code().expect("no account yet, so a setup code");
    let request = serde_json::json!({"setup_code": code, "username": OWNER, "password": PASSWORD});
    let (status, _, body) = send(router, "POST", "/api/v1/auth/setup", None, Some(request)).await;
    assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
    let session: serde_json::Value = serde_json::from_slice(&body).unwrap();
    session["token"].as_str().unwrap().to_string()
}
