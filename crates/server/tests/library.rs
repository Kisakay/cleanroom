//! Storage breakdown, the near-duplicate scan job and the review of its pairs, over HTTP.

mod support;

use std::time::Duration;

use axum::http::StatusCode;
use cleanroom_api::{DuplicatePair, Job, Storage};
use cleanroom_testkit::*;
use serde_json::json;
use support::*;

/// A library imported in strict mode: a photo and its resized copy both stayed in `dedup/`.
fn library_with_old_duplicates(env: &Env) {
    let image = scene(4);
    save_jpeg(&image, &env.source.join("P_original.jpg"), 95, Some(&exif("2024:07:01 12:00:00").subsec("10")));
    save_jpeg(&resize(&image, 800, 600), &env.source.join("P_whatsapp.jpg"), 55, None);
    save_jpeg(&scene(5), &env.source.join("Q.jpg"), 90, None);
    run_with(&env.library, &env.source, sensitivity("exact"));
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
}

async fn finished(state: &cleanroom_server::AppState, id: i64) -> Job {
    for _ in 0..600 {
        let job = state.jobs.get(id).await.unwrap().unwrap();
        if job.state.is_final() {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("job {id} did not finish");
}

#[tokio::test]
async fn storage_is_broken_down_by_kind_year_and_camera() {
    let env = Env::new();
    library_with_old_duplicates(&env);
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let (status, _, body) = send(&router, "GET", "/api/v1/storage", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let storage: Storage = serde_json::from_slice(&body).unwrap();
    assert_eq!(storage.by_kind.len(), 1);
    assert_eq!((storage.by_kind[0].label.as_str(), storage.by_kind[0].count), ("image", 3));
    let total: i64 = storage.by_year.iter().map(|line| line.count).sum();
    assert_eq!(total, 3);
    assert!(storage.by_year.iter().any(|line| line.label == "2024"));
    assert_eq!(storage.by_kind[0].bytes, storage.by_year.iter().map(|line| line.bytes).sum::<i64>());
    assert_eq!(send(&router, "GET", "/api/v1/storage", None, None).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_scan_finds_pairs_to_review_and_a_decision_moves_the_copy_aside() {
    let env = Env::new();
    library_with_old_duplicates(&env);
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let t = Some(token.as_str());

    let (status, _, _) = send(&router, "POST", "/api/v1/jobs", t, Some(json!({"kind": "scan", "sensitivity": "exact"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an exact scan cannot find near-duplicates");
    let (status, _, body) = send(&router, "POST", "/api/v1/jobs", t, Some(json!({"kind": "scan"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job: Job = serde_json::from_slice(&body).unwrap();
    let job = finished(&state, job.id).await;
    assert_eq!(job.state, cleanroom_api::JobState::Done, "{:?}", job.error);

    let (_, _, body) = send(&router, "GET", "/api/v1/duplicates", t, None).await;
    let pairs: Vec<DuplicatePair> = serde_json::from_slice(&body).unwrap();
    assert_eq!(pairs.len(), 1);
    let pair = &pairs[0];
    assert!(pair.keep_path.ends_with("P_original.jpg") && pair.other_path.ends_with("P_whatsapp.jpg"));
    assert_eq!((pair.keep_dims, pair.other_dims), ((1600, 1200), (800, 600)));
    let (status, kind, _) = send(&router, "GET", &format!("/api/v1/thumbnail?path={}", pair.other_path), t, None).await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "image/jpeg"), "both sides can be looked at");

    // Someone who may only look cannot decide.
    send(&router, "POST", "/api/v1/auth/users", t,
         Some(json!({"username": "guest", "password": "guest password!", "role": "guest"}))).await;
    let (_, _, body) = send(&router, "POST", "/api/v1/auth/login", None,
                            Some(json!({"username": "guest", "password": "guest password!"}))).await;
    let guest: cleanroom_api::SessionToken = serde_json::from_slice(&body).unwrap();
    let uri = format!("/api/v1/duplicates/{}", pair.id);
    assert_eq!(send(&router, "POST", &uri, Some(&guest.token), Some(json!({"action": "confirm"}))).await.0,
               StatusCode::FORBIDDEN);
    assert_eq!(send(&router, "POST", "/api/v1/duplicates/999", t, Some(json!({"action": "confirm"}))).await.0,
               StatusCode::NOT_FOUND);

    assert_eq!(send(&router, "POST", &uri, t, Some(json!({"action": "confirm"}))).await.0, StatusCode::NO_CONTENT);
    let (_, _, body) = send(&router, "GET", "/api/v1/duplicates", t, None).await;
    assert!(serde_json::from_slice::<Vec<DuplicatePair>>(&body).unwrap().is_empty());
    assert_eq!(files(&env.library.join("duplicates")).len(), 1, "the copy is set aside, not deleted");
    let (_, _, body) = send(&router, "GET", "/api/v1/stats", t, None).await;
    assert_eq!(serde_json::from_slice::<cleanroom_api::LibraryStats>(&body).unwrap().media, 2);
}
