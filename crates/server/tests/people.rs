//! Faces and people over HTTP with a small deterministic face finder (one "face" per picture, described by the
//! picture's mean colour), so that scanning, grouping, naming, merging and erasing are tested without real faces.

mod support;

use std::time::Duration;

use axum::http::StatusCode;
use cleanroom_ai::{normalise, FindFaces, FoundFace};
use cleanroom_api::{FaceStatus, Job, JobState, MediaPage, Person};
use cleanroom_testkit::*;
use image::{Rgb, RgbImage};
use serde_json::json;
use support::*;

struct ColourFaces;

impl FindFaces for ColourFaces {
    fn model(&self) -> &str {
        "test-colour-faces"
    }

    fn faces(&mut self, picture: &RgbImage) -> anyhow::Result<Vec<FoundFace>> {
        let mut sum = [0f32; 3];
        for pixel in picture.pixels() {
            for c in 0..3 {
                sum[c] += pixel[c] as f32;
            }
        }
        Ok(vec![FoundFace { area: [0.25, 0.25, 0.5, 0.5], score: 0.99, vector: normalise(sum.to_vec()) }])
    }
}

fn colour(rgb: [u8; 3], seed: u64) -> RgbImage {
    let base = scene(seed);
    RgbImage::from_fn(640, 480, |x, y| {
        let noise = base.get_pixel(x % base.width(), y % base.height())[0] / 16;
        Rgb([rgb[0].saturating_add(noise), rgb[1].saturating_add(noise), rgb[2].saturating_add(noise)])
    })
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

async fn scan(router: &axum::Router, state: &cleanroom_server::AppState, token: &str) -> serde_json::Value {
    let (code, _, body) = send(router, "POST", "/api/v1/jobs", Some(token), Some(json!({"kind": "faces"}))).await;
    assert_eq!(code, StatusCode::ACCEPTED);
    let job = finished(state, serde_json::from_slice::<Job>(&body).unwrap().id).await;
    assert_eq!(job.state, JobState::Done, "{:?}", job.error);
    serde_json::from_str(job.report.as_deref().unwrap()).unwrap()
}

async fn people(router: &axum::Router, token: &str, query: &str) -> Vec<Person> {
    let (_, _, body) = send(router, "GET", &format!("/api/v1/people{query}"), Some(token), None).await;
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn faces_are_grouped_into_people_who_can_be_named_merged_and_erased() {
    let env = Env::new();
    let pictures = [("red1", [200, 10, 10], 1), ("red2", [205, 15, 12], 2), ("red3", [195, 8, 14], 3),
                    ("crimson", [180, 20, 40], 4), ("green1", [10, 200, 10], 5), ("green2", [12, 205, 15], 6),
                    ("green3", [8, 195, 12], 7), ("blue", [10, 10, 200], 8)];
    for (name, rgb, seed) in pictures {
        save_jpeg(&colour(rgb, seed), &env.source.join(format!("{name}.jpg")), 90, Some(&exif("2024:06:01 10:00:00")));
    }
    assert_eq!(run(&env.library, &env.source)["unique"], 8);
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let t = token.as_str();

    let (_, _, body) = send(&router, "GET", "/api/v1/faces", Some(t), None).await;
    let status: FaceStatus = serde_json::from_slice(&body).unwrap();
    assert_eq!((status.scanned, status.images, status.people), (0, 8, 0));

    state.ai.faces.set(Box::new(ColourFaces));
    let report = scan(&router, &state, t).await;
    assert_eq!((report["scanned"].as_u64(), report["faces"].as_u64()), (Some(8), Some(8)));
    assert_eq!(scan(&router, &state, t).await["scanned"], 0, "nothing left to scan");

    // Reds and crimson are one person, greens another; the single blue face is not listed by default.
    let listed = people(&router, t, "").await;
    assert_eq!(listed.iter().map(|p| p.faces).collect::<Vec<_>>(), [4, 3]);
    assert_eq!(people(&router, t, "?min=1").await.len(), 3);
    let (reds, greens) = (listed[0].id, listed[1].id);

    let (code, _, body) = send(&router, "PATCH", &format!("/api/v1/people/{greens}"), Some(t), Some(json!({"name": "Alice"}))).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Person>(&body).unwrap().name.as_deref(), Some("Alice"));
    assert_eq!(send(&router, "PATCH", &format!("/api/v1/people/{greens}"), Some(t), Some(json!({"name": " "}))).await.0,
               StatusCode::BAD_REQUEST);

    let (_, kind, bytes) = send(&router, "GET", &format!("/api/v1/faces/{}/thumbnail", listed[0].cover_face.unwrap()), Some(t), None).await;
    assert_eq!(kind, "image/jpeg");
    assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 160);

    // The same person seen as two: merge.
    let (_, _, body) = send(&router, "POST", &format!("/api/v1/people/{reds}/merge"), Some(t), Some(json!({"into": greens}))).await;
    let merged: Person = serde_json::from_slice(&body).unwrap();
    assert_eq!((merged.faces, merged.photos, merged.name.as_deref()), (7, 7, Some("Alice")));
    let (_, _, body) = send(&router, "GET", &format!("/api/v1/people/{greens}/photos"), Some(t), None).await;
    assert_eq!(serde_json::from_slice::<MediaPage>(&body).unwrap().total, 7);
    assert_eq!(send(&router, "GET", &format!("/api/v1/people/{reds}/photos"), Some(t), None).await.0, StatusCode::NOT_FOUND);

    // Hidden people leave the list.
    send(&router, "PATCH", &format!("/api/v1/people/{greens}"), Some(t), Some(json!({"hidden": true}))).await;
    assert!(people(&router, t, "").await.is_empty());
    assert_eq!(people(&router, t, "?hidden=true").await.len(), 1);

    // Only administrators erase face data; afterwards everything is gone and can be scanned again.
    send(&router, "POST", "/api/v1/auth/users", Some(t),
         Some(json!({"username": "member", "password": "member password!", "role": "member"}))).await;
    let (_, _, body) = send(&router, "POST", "/api/v1/auth/login", None,
                            Some(json!({"username": "member", "password": "member password!"}))).await;
    let member: cleanroom_api::SessionToken = serde_json::from_slice(&body).unwrap();
    assert_eq!(send(&router, "DELETE", "/api/v1/faces", Some(&member.token), None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(send(&router, "DELETE", "/api/v1/faces", Some(t), None).await.0, StatusCode::NO_CONTENT);
    assert!(people(&router, t, "?min=1&hidden=true").await.is_empty());
    assert_eq!(scan(&router, &state, t).await["scanned"], 8);
}
