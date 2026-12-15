//! AI search over HTTP with a small deterministic model (a picture's mean colour; the words red, green and blue), so
//! that indexing, search, "more like this" and permissions are tested without the 894 MB real model.

mod support;

use std::time::Duration;

use axum::http::StatusCode;
use cleanroom_ai::{normalise, Embed};
use cleanroom_api::{AiStatus, Job, JobState, SearchResults};
use cleanroom_testkit::*;
use image::{Rgb, RgbImage};
use serde_json::json;
use support::*;

struct Colours;

impl Embed for Colours {
    fn model(&self) -> &str {
        "test-colours"
    }

    fn images(&mut self, images: &[RgbImage]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(images
            .iter()
            .map(|image| {
                let mut sum = [0f32; 3];
                for pixel in image.pixels() {
                    for c in 0..3 {
                        sum[c] += pixel[c] as f32;
                    }
                }
                normalise(sum.to_vec())
            })
            .collect())
    }

    fn text(&mut self, text: &str) -> anyhow::Result<Vec<f32>> {
        let has = |word: &str| if text.contains(word) { 1.0 } else { 0.0 };
        Ok(normalise(vec![has("red"), has("green"), has("blue")]))
    }
}

fn colour(rgb: [u8; 3], seed: u64) -> RgbImage {
    // Mostly one colour, with a little texture so that each picture is distinct.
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

#[tokio::test]
async fn photos_are_indexed_then_found_by_words_and_by_likeness() {
    let env = Env::new();
    for (name, rgb, seed) in [("red", [200, 10, 10], 1), ("green", [10, 200, 10], 2), ("blue", [10, 10, 200], 3),
                              ("crimson", [180, 20, 40], 4)] {
        save_jpeg(&colour(rgb, seed), &env.source.join(format!("{name}.jpg")), 90, Some(&exif("2024:06:01 10:00:00")));
    }
    assert_eq!(run(&env.library, &env.source)["unique"], 4);
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let t = Some(token.as_str());

    // Without a model, search says so instead of failing obscurely.
    let (status, _, _) = send(&router, "GET", "/api/v1/search?q=red", t, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    state.ai.set_embedder(Box::new(Colours));
    let (_, _, body) = send(&router, "GET", "/api/v1/ai", t, None).await;
    let status: AiStatus = serde_json::from_slice(&body).unwrap();
    assert_eq!((status.installed, status.model.as_str(), status.indexed, status.images), (true, "test-colours", 0, 4));

    let (code, _, body) = send(&router, "POST", "/api/v1/jobs", t, Some(json!({"kind": "index"}))).await;
    assert_eq!(code, StatusCode::ACCEPTED);
    let job = finished(&state, serde_json::from_slice::<Job>(&body).unwrap().id).await;
    assert_eq!(job.state, JobState::Done, "{:?}", job.error);
    let report: serde_json::Value = serde_json::from_str(job.report.as_deref().unwrap()).unwrap();
    assert_eq!((report["indexed"].as_u64(), report["unreadable"].as_u64()), (Some(4), Some(0)));

    let (_, _, body) = send(&router, "GET", "/api/v1/search?q=something%20red&limit=2", t, None).await;
    let results: SearchResults = serde_json::from_slice(&body).unwrap();
    assert_eq!((results.indexed, results.images), (4, 4));
    let names: Vec<&str> = results.hits.iter().map(|h| h.item.path.rsplit('/').next().unwrap()).collect();
    assert_eq!(names, ["red.jpg", "crimson.jpg"], "the two reddest, best first");
    assert!(results.hits[0].score >= results.hits[1].score);

    let red = results.hits[0].item.path.clone();
    let (_, _, body) = send(&router, "GET", &format!("/api/v1/similar?path={red}&limit=1"), t, None).await;
    let results: SearchResults = serde_json::from_slice(&body).unwrap();
    assert_eq!(results.hits.len(), 1);
    assert!(results.hits[0].item.path.ends_with("crimson.jpg"), "more like this, itself left out");

    // A second run has nothing left to do.
    let (_, _, body) = send(&router, "POST", "/api/v1/jobs", t, Some(json!({"kind": "index"}))).await;
    let job = finished(&state, serde_json::from_slice::<Job>(&body).unwrap().id).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(job.report.as_deref().unwrap()).unwrap()["indexed"], 0);

    // An import queues the indexing of its new photos by itself.
    save_jpeg(&colour([20, 200, 200], 5), &env.source.join("cyan.jpg"), 90, Some(&exif("2024:06:02 10:00:00")));
    let request = json!({"kind": "import", "source": env.source.display().to_string()});
    let (_, _, body) = send(&router, "POST", "/api/v1/jobs", t, Some(request)).await;
    let import = finished(&state, serde_json::from_slice::<Job>(&body).unwrap().id).await;
    assert_eq!(import.state, JobState::Done, "{:?}", import.error);
    let mut indexed = 0;
    for _ in 0..200 {
        let (_, _, body) = send(&router, "GET", "/api/v1/ai", t, None).await;
        indexed = serde_json::from_slice::<AiStatus>(&body).unwrap().indexed;
        if indexed == 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(indexed, 5, "the new photo was indexed after its import");

    // Content filters: every label is listed; none of these test pictures stands out for one.
    let (_, _, body) = send(&router, "GET", "/api/v1/labels", t, None).await;
    let labels: Vec<cleanroom_api::LabelCount> = serde_json::from_slice(&body).unwrap();
    let pets = labels.iter().find(|l| l.name == "Pets").expect("a library starts with its labels");
    assert!(labels.len() >= 10 && labels.iter().any(|l| l.kind == "sensitive" && l.blur));
    assert_eq!(send(&router, "GET", &format!("/api/v1/labels/{}", pets.id), t, None).await.0, StatusCode::OK);
    assert_eq!(send(&router, "GET", "/api/v1/labels/999999", t, None).await.0, StatusCode::NOT_FOUND);

    assert_eq!(send(&router, "GET", "/api/v1/search?q=%20", t, None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send(&router, "GET", "/api/v1/similar?path=dedup/none.jpg", t, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&router, "GET", "/api/v1/search?q=red", None, None).await.0, StatusCode::UNAUTHORIZED);

    // Guests search; only administrators download models.
    send(&router, "POST", "/api/v1/auth/users", t,
         Some(json!({"username": "guest", "password": "guest password!", "role": "guest"}))).await;
    let (_, _, body) = send(&router, "POST", "/api/v1/auth/login", None,
                            Some(json!({"username": "guest", "password": "guest password!"}))).await;
    let guest: cleanroom_api::SessionToken = serde_json::from_slice(&body).unwrap();
    let g = Some(guest.token.as_str());
    assert_eq!(send(&router, "GET", "/api/v1/search?q=blue", g, None).await.0, StatusCode::OK);
    assert_eq!(send(&router, "POST", "/api/v1/jobs", g, Some(json!({"kind": "install_model"}))).await.0,
               StatusCode::FORBIDDEN);
}
