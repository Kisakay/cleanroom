//! HTTP API on a real library built by an import.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use cleanroom_api::{Health, LibraryStats, MediaPage};
use cleanroom_testkit::*;
use http_body_util::BodyExt;
use tower::ServiceExt;

async fn get(router: &axum::Router, uri: &str) -> (StatusCode, String, Vec<u8>) {
    let response = router.clone().oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap();
    let status = response.status();
    let kind = response.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    let body = response.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, kind, body)
}

async fn library_router() -> (Env, axum::Router) {
    let env = Env::new();
    save_jpeg(&scene(1), &env.source.join("dated.jpg"), 90, Some(&exif("2024:07:14 10:00:00")));
    save(&scene(2), &env.source.join("undated.png"));
    let report = run(&env.library, &env.source);
    assert_eq!(report["unique"], 2, "{report:#}");
    // The gallery table is filled by the catalogue indexer, as when the desktop app opens the library.
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
    let state = cleanroom_server::open(&env.library, None).await.unwrap();
    (env, cleanroom_server::router(Arc::new(state)))
}

#[tokio::test]
async fn health_stats_and_media() {
    let (_env, router) = library_router().await;

    let (status, _, body) = get(&router, "/api/v1/health").await;
    assert_eq!(status, StatusCode::OK);
    let health: Health = serde_json::from_slice(&body).unwrap();
    assert_eq!((health.status.as_str(), health.database.as_str()), ("ok", "sqlite"));

    let (_, _, body) = get(&router, "/api/v1/stats").await;
    let stats: LibraryStats = serde_json::from_slice(&body).unwrap();
    assert_eq!((stats.media, stats.images, stats.undated), (2, 2, 1));

    let (status, _, body) = get(&router, "/api/v1/media?sort=oldest_first&limit=1").await;
    assert_eq!(status, StatusCode::OK);
    let page: MediaPage = serde_json::from_slice(&body).unwrap();
    assert_eq!((page.total, page.items.len()), (2, 1));
    assert_eq!(page.items[0].path, "dedup/2024/07/dated.jpg");

    let (status, _, _) = get(&router, "/api/v1/media?kind=sound").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unknown kinds are rejected");
}

#[tokio::test]
async fn thumbnails_are_built_and_paths_are_checked() {
    let (env, router) = library_router().await;

    let (status, kind, body) = get(&router, "/api/v1/thumbnail?path=dedup/2024/07/dated.jpg").await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "image/jpeg"));
    assert!(body.starts_with(&[0xFF, 0xD8]), "a JPEG");
    assert!(env.library.join(".cleanroom/thumbnails").read_dir().unwrap().next().is_some(), "cached on disk");

    let (status, _, _) = get(&router, "/api/v1/thumbnail?path=dedup/2024/07/missing.jpg").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for refused in ["../../etc/passwd", ".cleanroom/catalogue.sqlite", "/etc/passwd"] {
        let (status, _, _) = get(&router, &format!("/api/v1/thumbnail?path={refused}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    }
}

#[tokio::test]
async fn network_addresses_are_refused_without_authentication() {
    let env = Env::new();
    let state = cleanroom_server::open(&env.library, None).await.unwrap();
    let error = cleanroom_server::serve(state, "0.0.0.0:0".parse().unwrap()).await.unwrap_err();
    assert!(error.to_string().contains("requires authentication"), "{error:#}");
}
