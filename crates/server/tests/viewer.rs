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
