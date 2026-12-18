//! The viewer's routes: preview, original (with ranges), details, favourites and ratings, and their permissions.

mod support;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use cleanroom_api::{MediaDetails, MediaItem};
use cleanroom_testkit::*;
use http_body_util::BodyExt;
use serde_json::json;
use support::*;
use tower::ServiceExt;

const PHOTO: &str = "dedup/2024/06/big.jpg";

#[tokio::test]
async fn photos_open_large_play_by_ranges_and_take_marks() {
    let env = Env::new();
    save_jpeg(&scene_sized(21, (3000, 2000)), &env.source.join("big.jpg"), 90, Some(&exif("2024:06:01 10:00:00")));
    assert_eq!(run(&env.library, &env.source)["unique"], 1);
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let t = Some(token.as_str());

    let (status, kind, bytes) = send(&router, "GET", &format!("/api/v1/media/preview?path={PHOTO}"), t, None).await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "image/jpeg"));
    let preview = image::load_from_memory(&bytes).unwrap();
    assert_eq!((preview.width(), preview.height()), (1600, 1067), "long side 1600, proportions kept");
    assert!(env.library.join(".cleanroom/previews").read_dir().unwrap().next().is_some(), "cached");

    let original = std::fs::read(env.library.join(PHOTO)).unwrap();
    let (status, _, bytes) = send(&router, "GET", &format!("/api/v1/media/original?path={PHOTO}"), t, None).await;
    assert_eq!((status, bytes.len()), (StatusCode::OK, original.len()));
    let request = Request::get(format!("/api/v1/media/original?path={PHOTO}"))
        .header("authorization", format!("Bearer {token}"))
        .header(header::RANGE, "bytes=0-99")
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT, "videos seek by ranges");
    assert_eq!(response.into_body().collect().await.unwrap().to_bytes().as_ref(), &original[..100]);

    let (_, _, body) = send(&router, "GET", &format!("/api/v1/media/details?path={PHOTO}"), t, None).await;
    let details: MediaDetails = serde_json::from_slice(&body).unwrap();
    assert_eq!((details.item.path.as_str(), details.faces.len()), (PHOTO, 0));

    let (status, _, body) = send(&router, "POST", "/api/v1/media/update", t,
                                 Some(json!({"path": PHOTO, "favorite": true, "rating": 4}))).await;
    assert_eq!(status, StatusCode::OK);
    let item: MediaItem = serde_json::from_slice(&body).unwrap();
    assert_eq!((item.favorite, item.rating), (true, Some(4)));
    let (_, _, body) = send(&router, "POST", "/api/v1/media/update", t, Some(json!({"path": PHOTO, "favorite": false}))).await;
    let item: MediaItem = serde_json::from_slice(&body).unwrap();
    assert_eq!((item.favorite, item.rating), (false, Some(4)), "only what is given changes");
    assert_eq!(send(&router, "POST", "/api/v1/media/update", t, Some(json!({"path": PHOTO, "rating": 9}))).await.0,
               StatusCode::BAD_REQUEST);
    assert_eq!(send(&router, "POST", "/api/v1/media/update", t, Some(json!({"path": "dedup/none.jpg", "rating": 1}))).await.0,
               StatusCode::NOT_FOUND);

    assert_eq!(send(&router, "GET", "/api/v1/media/original?path=../../etc/passwd", t, None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send(&router, "GET", &format!("/api/v1/media/original?path={PHOTO}"), None, None).await.0,
               StatusCode::UNAUTHORIZED);

    // Guests look; they do not mark.
    send(&router, "POST", "/api/v1/auth/users", t,
         Some(json!({"username": "guest", "password": "guest password!", "role": "guest"}))).await;
    let (_, _, body) = send(&router, "POST", "/api/v1/auth/login", None,
                            Some(json!({"username": "guest", "password": "guest password!"}))).await;
    let guest: cleanroom_api::SessionToken = serde_json::from_slice(&body).unwrap();
    let g = Some(guest.token.as_str());
    assert_eq!(send(&router, "GET", &format!("/api/v1/media/preview?path={PHOTO}"), g, None).await.0, StatusCode::OK);
    assert_eq!(send(&router, "POST", "/api/v1/media/update", g, Some(json!({"path": PHOTO, "favorite": true}))).await.0,
               StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_android_app_is_published_with_its_hash() {
    let env = Env::new();
    let dir = env.tmp.path().join("android");
    std::env::set_var("CLEANROOM_ANDROID_DIR", &dir);
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    assert_eq!(send(&router, "GET", "/api/v1/apps/android", Some(&token), None).await.0, StatusCode::NOT_FOUND);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cleanroom.apk"), b"not really an apk").unwrap();
    std::fs::write(dir.join("version.json"), br#"{"version_code": 42, "version_name": "3.0.0 (42)"}"#).unwrap();
    let (code, _, body) = send(&router, "GET", "/api/v1/apps/android", Some(&token), None).await;
    assert_eq!(code, StatusCode::OK);
    let release: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(release["version_code"], 42);
    assert_eq!(release["size"], 17);
    use sha2::Digest;
    let sha: String = sha2::Sha256::digest(b"not really an apk").iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(release["sha256"], sha);
    let (code, content_type, body) = send(&router, "GET", "/api/v1/apps/android/apk", Some(&token), None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body, b"not really an apk");
    assert_eq!(content_type, "application/vnd.android.package-archive");
    assert_eq!(send(&router, "GET", "/api/v1/apps/android/apk", None, None).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn map_tiles_come_through_the_server_and_are_kept() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    // A tile server that counts its visitors.
    let visits = Arc::new(AtomicUsize::new(0));
    let counter = visits.clone();
    let upstream = axum::Router::new().route("/{z}/{x}/{y}", axum::routing::get(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            b"\x89PNG not really".to_vec()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    std::env::set_var("CLEANROOM_MAP_TILES", format!("http://127.0.0.1:{port}/{{z}}/{{x}}/{{y}}.png"));

    let env = Env::new();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let (code, content_type, body) = send(&router, "GET", "/api/v1/tiles/3/4/2.png", Some(&token), None).await;
    assert_eq!((code, content_type.as_str(), body.as_slice()), (StatusCode::OK, "image/png", &b"\x89PNG not really"[..]));
    assert!(env.library.join(".cleanroom/tiles/3/4/2.png").is_file());
    // Asked again: from the disk.
    assert_eq!(send(&router, "GET", "/api/v1/tiles/3/4/2", Some(&token), None).await.0, StatusCode::OK);
    assert_eq!(visits.load(Ordering::SeqCst), 1);
    // Outside the world, or without a session: refused before any fetch.
    assert_eq!(send(&router, "GET", "/api/v1/tiles/3/8/0", Some(&token), None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send(&router, "GET", "/api/v1/tiles/3/1/1", None, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(visits.load(Ordering::SeqCst), 1);
    // The tile server out of reach: a tile never fetched is a 502.
    std::env::set_var("CLEANROOM_MAP_TILES", "http://127.0.0.1:9/{z}/{x}/{y}.png");
    assert_eq!(send(&router, "GET", "/api/v1/tiles/3/1/1", Some(&token), None).await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(send(&router, "GET", "/api/v1/tiles/3/4/2", Some(&token), None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn answers_are_compressed_when_asked_and_carry_the_security_headers() {
    let env = Env::new();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let get = |path: &str, encoding: Option<&str>| {
        let mut request = Request::builder().uri(path).header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(encoding) = encoding {
            request = request.header(header::ACCEPT_ENCODING, encoding);
        }
        router.clone().oneshot(request.body(Body::empty()).unwrap())
    };
    let response = get("/api/v1/media?limit=100", Some("gzip")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
    for name in ["permissions-policy", "cross-origin-opener-policy", "cross-origin-resource-policy",
                 "content-security-policy", "x-content-type-options"] {
        assert!(response.headers().contains_key(name), "{name}");
    }
    // Without Accept-Encoding: plain JSON.
    let plain = get("/api/v1/media?limit=100", None).await.unwrap();
    assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
    let body = plain.into_body().collect().await.unwrap().to_bytes();
    assert!(serde_json::from_slice::<serde_json::Value>(&body).is_ok());
}
